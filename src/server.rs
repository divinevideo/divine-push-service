//! HTTP server exposing health and Prometheus metrics.

use async_trait::async_trait;
use axum::{
    extract::{DefaultBodyLimit, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use metrics_exporter_prometheus::PrometheusHandle;
use nostr_sdk::{EventId, PublicKey};
use serde::Deserialize;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::error::{Result, ServiceError};
use crate::event_handler;
use crate::health::{CriticalTask, TaskHealth};
use crate::state::AppState;

#[async_trait]
trait DirectMessageDelivery: Send + Sync {
    #[allow(
        clippy::double_must_use,
        reason = "async_trait adds must_use to the generated future-returning method"
    )]
    async fn deliver(
        &self,
        event_id: EventId,
        recipient: PublicKey,
        kind: event_handler::DirectMessageKind,
    ) -> Result<()>;
}

struct AppDirectMessageDelivery {
    app_state: Arc<AppState>,
    token: CancellationToken,
}

#[async_trait]
impl DirectMessageDelivery for AppDirectMessageDelivery {
    async fn deliver(
        &self,
        event_id: EventId,
        recipient: PublicKey,
        kind: event_handler::DirectMessageKind,
    ) -> Result<()> {
        event_handler::send_direct_message_notification(
            &self.app_state,
            event_id,
            &recipient,
            kind,
            self.token.clone(),
        )
        .await
    }
}

/// Router state: the health endpoint reports both service identity and the
/// liveness of the delivery tasks.
#[derive(Clone)]
pub struct ServerState {
    service_pubkey: Option<String>,
    health: Arc<TaskHealth>,
    metrics: PrometheusHandle,
    internal_api_token: Option<String>,
    relay_notify_token: Option<String>,
    direct_message_delivery: Arc<dyn DirectMessageDelivery>,
    milestones: Option<Arc<AppState>>,
    activity_pool: Option<crate::redis_store::RedisPool>,
    presence_ttl_secs: u64,
}

impl ServerState {
    pub fn new(
        app_state: Arc<AppState>,
        health: Arc<TaskHealth>,
        metrics: PrometheusHandle,
        token: CancellationToken,
    ) -> Self {
        Self {
            service_pubkey: app_state.service_pubkey_hex(),
            health,
            metrics,
            internal_api_token: app_state.settings.server.internal_api_token.clone(),
            relay_notify_token: app_state.settings.server.relay_notify_token.clone(),
            milestones: Some(app_state.clone()),
            activity_pool: Some(app_state.redis_pool.clone()),
            presence_ttl_secs: app_state.settings.service.delivery.presence_ttl_secs,
            direct_message_delivery: Arc::new(AppDirectMessageDelivery { app_state, token }),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DirectMessageRequest {
    event_id: String,
    recipient_pubkey: String,
    message_type: DirectMessageType,
    /// Required for `direct_message`, rejected for every other type.
    #[serde(default)]
    ticket: Option<RedactedTicket>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DirectMessageType {
    ModerationNotice,
    ReportOutcome,
    CreatorRecap,
    DirectMessage,
}

impl DirectMessageType {
    fn label(self) -> &'static str {
        match self {
            Self::ModerationNotice => "moderation_notice",
            Self::ReportOutcome => "report_outcome",
            Self::CreatorRecap => "creator_recap",
            Self::DirectMessage => "direct_message",
        }
    }
}

/// The raw ticket string, kept out of `Debug` output.
///
/// Any JSON value is accepted here and a non-string one is kept as `None`, so
/// it gets the same static `400` as a malformed string rather than a body
/// rejection that would quote the value.
struct RedactedTicket(Option<String>);

impl<'de> Deserialize<'de> for RedactedTicket {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(Self(match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::String(ticket) => Some(ticket),
            _ => None,
        }))
    }
}

impl std::fmt::Debug for RedactedTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Pairs the message type with its ticket. Error messages never echo a value.
fn direct_message_kind(
    message_type: DirectMessageType,
    ticket: Option<RedactedTicket>,
) -> std::result::Result<event_handler::DirectMessageKind, &'static str> {
    use event_handler::DirectMessageKind;
    match (message_type, ticket) {
        (DirectMessageType::ModerationNotice, None) => Ok(DirectMessageKind::ModerationNotice),
        (DirectMessageType::ReportOutcome, None) => Ok(DirectMessageKind::ReportOutcome),
        (DirectMessageType::CreatorRecap, None) => Ok(DirectMessageKind::CreatorRecap),
        (DirectMessageType::DirectMessage, Some(ticket)) => ticket
            .0
            .as_deref()
            .and_then(crate::dm_ticket::PushTicket::parse)
            .map(DirectMessageKind::Contact)
            .ok_or("Invalid ticket"),
        (DirectMessageType::DirectMessage, None) => Err("direct_message requires a ticket"),
        (
            DirectMessageType::ModerationNotice
            | DirectMessageType::ReportOutcome
            | DirectMessageType::CreatorRecap,
            Some(_),
        ) => Err("Only direct_message accepts a ticket"),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ActivityRequest {
    recipient_pubkey: String,
    session_id: uuid::Uuid,
    sequence: u32,
    visit: u32,
    state: crate::activity::ActivityState,
}

async fn activity(
    State(state): State<ServerState>,
    Json(request): Json<ActivityRequest>,
) -> Response {
    let recipient = match PublicKey::from_hex(&request.recipient_pubkey) {
        Ok(recipient) => recipient,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "Invalid recipientPubkey"),
    };
    let update = crate::activity::ActivityUpdate {
        session_id: request.session_id,
        sequence: request.sequence,
        visit: request.visit,
        state: request.state,
    };
    if !update.is_valid() {
        return error_response(StatusCode::BAD_REQUEST, "Invalid activity sequence");
    }
    let Some(pool) = state.activity_pool.as_ref() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Activity authority unavailable",
        );
    };
    match crate::activity::record_activity_with_ttl(
        pool,
        &recipient,
        &update,
        state.presence_ttl_secs,
    )
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(ServiceError::ActivitySessionLimit) => error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many retained activity sessions",
        ),
        Err(error) => {
            tracing::error!(error=%error,"Activity update failed");
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Activity authority unavailable",
            )
        }
    }
}

async fn require_activity_token(
    State(state): State<ServerState>,
    request: Request,
    next: Next,
) -> Response {
    let Some(expected_token) = state.internal_api_token.as_deref() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Internal push endpoint is not configured",
        );
    };
    if !has_bearer_token(request.headers(), expected_token) {
        return error_response(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    next.run(request).await
}

async fn activity_no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-store".parse().expect("static header"),
    );
    response
}

/// Reports `503` when any critical task has died, so a pod whose delivery
/// pipeline is dead fails its probes instead of serving `200` forever.
///
/// Both the liveness and readiness probes point here, so a dead pipeline is
/// restarted rather than silently retained behind a healthy-looking pod.
async fn health_check(State(state): State<ServerState>) -> (StatusCode, Json<serde_json::Value>) {
    let tasks: serde_json::Map<String, serde_json::Value> = CriticalTask::ALL
        .iter()
        .map(|task| {
            (
                task.name().to_string(),
                serde_json::Value::Bool(state.health.is_alive(*task)),
            )
        })
        .collect();

    let healthy = state.health.all_alive();

    (
        if healthy {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(serde_json::json!({
            "status": if healthy { "ok" } else { "degraded" },
            "pubkey": state.service_pubkey,
            "tasks": tasks,
        })),
    )
}

async fn metrics(
    State(state): State<ServerState>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    (
        [(header::CACHE_CONTROL, "no-store")],
        state.metrics.render(),
    )
}

async fn direct_message(
    State(state): State<ServerState>,
    Extension(caller): Extension<DirectMessageCaller>,
    Json(request): Json<DirectMessageRequest>,
) -> Response {
    let message_type = request.message_type.label();
    // The relay token is scoped to contact alerts. Any other parsed type is
    // refused before its fields are validated, with the same response as a
    // wrong token. A body that does not parse was already rejected.
    if caller == DirectMessageCaller::Relay
        && !matches!(request.message_type, DirectMessageType::DirectMessage)
    {
        crate::metrics::internal_dm_request("unauthorized", message_type);
        return error_response(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    let invalid = |message| {
        crate::metrics::internal_dm_request("invalid", message_type);
        error_response(StatusCode::BAD_REQUEST, message)
    };
    let event_id = match EventId::from_hex(&request.event_id) {
        Ok(event_id) => event_id,
        Err(_) => return invalid("Invalid eventId"),
    };
    let recipient = match PublicKey::from_hex(&request.recipient_pubkey) {
        Ok(recipient) => recipient,
        Err(_) => return invalid("Invalid recipientPubkey"),
    };
    let kind = match direct_message_kind(request.message_type, request.ticket) {
        Ok(kind) => kind,
        Err(message) => return invalid(message),
    };

    tracing::info!(
        event_id = %event_id,
        recipient = %recipient,
        message_type,
        "Processing trusted direct-message push request"
    );

    match state
        .direct_message_delivery
        .deliver(event_id, recipient, kind)
        .await
    {
        Ok(()) => {
            crate::metrics::internal_dm_request("processed", message_type);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            tracing::error!(event_id = %event_id, error = %error, "Direct-message push request failed");
            let (status, outcome) = match error {
                ServiceError::Cancelled | ServiceError::RetryableDelivery(_) => {
                    (StatusCode::SERVICE_UNAVAILABLE, "retryable_failure")
                }
                _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal_failure"),
            };
            crate::metrics::internal_dm_request(outcome, message_type);
            error_response(status, "Direct-message push request failed")
        }
    }
}

/// Which credential authenticated a direct-message request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectMessageCaller {
    /// `server.internal_api_token`: every message type.
    Internal,
    /// `server.relay_notify_token`: `direct_message` only.
    Relay,
}

async fn require_internal_api_token(
    State(state): State<ServerState>,
    mut request: Request,
    next: Next,
) -> Response {
    let internal = state.internal_api_token.as_deref();
    let relay = state.relay_notify_token.as_deref();
    if internal.is_none() && relay.is_none() {
        crate::metrics::internal_dm_request("disabled", "unknown");
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Internal push endpoint is not configured",
        );
    }

    let headers = request.headers();
    let caller = if internal.is_some_and(|token| has_bearer_token(headers, token)) {
        DirectMessageCaller::Internal
    } else if relay.is_some_and(|token| has_bearer_token(headers, token)) {
        DirectMessageCaller::Relay
    } else {
        crate::metrics::internal_dm_request("unauthorized", "unknown");
        return error_response(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    request.extensions_mut().insert(caller);

    next.run(request).await
}

fn has_bearer_token(headers: &HeaderMap, expected_token: &str) -> bool {
    let Some((scheme, provided_token)) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
    else {
        return false;
    };

    if !scheme.eq_ignore_ascii_case("Bearer") || provided_token.is_empty() {
        return false;
    }

    // blake3::Hash compares in constant time.
    blake3::hash(provided_token.as_bytes()) == blake3::hash(expected_token.as_bytes())
}

fn error_response(status: StatusCode, message: &'static str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FirstPostMilestone {
    recipient_pubkey: String,
    posted_at: i64,
}

async fn first_post_milestone(
    State(state): State<ServerState>,
    Json(body): Json<FirstPostMilestone>,
) -> StatusCode {
    let Some(app) = state.milestones else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let Ok(key) = PublicKey::from_hex(&body.recipient_pubkey) else {
        return StatusCode::BAD_REQUEST;
    };
    let now = chrono::Utc::now().timestamp();
    if !(now - 86400..=now).contains(&body.posted_at) {
        return StatusCode::BAD_REQUEST;
    }
    if crate::campaign_delivery::first_post(&app, key, body.posted_at, now).await {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

pub fn router(state: ServerState) -> Router {
    Router::new()
        .route("/health", get(health_check))
        .route("/metrics", get(metrics))
        .route(
            "/internal/v1/first-post-milestone",
            post(first_post_milestone)
                .layer(DefaultBodyLimit::max(512))
                .route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    require_activity_token,
                ))
                .layer(middleware::from_fn(activity_no_store)),
        )
        .route(
            "/internal/v1/activity",
            post(activity)
                .layer(DefaultBodyLimit::max(4096))
                .route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    require_activity_token,
                ))
                .layer(middleware::from_fn(activity_no_store)),
        )
        .route(
            "/internal/v1/direct-message",
            post(direct_message).route_layer(middleware::from_fn_with_state(
                state.clone(),
                require_internal_api_token,
            )),
        )
        .with_state(state)
}

pub async fn run_server(
    app_state: Arc<AppState>,
    health: Arc<TaskHealth>,
    metrics: PrometheusHandle,
    token: CancellationToken,
) {
    let app = router(ServerState::new(
        Arc::clone(&app_state),
        health,
        metrics,
        token.clone(),
    ));

    // Failure paths below deliberately just return. Cancelling the token here
    // would make this look like an ordinary shutdown to the supervising
    // `TaskExitGuard`, which would then skip flagging an unexpected exit and let
    // the process exit 0 on what is really a startup failure. Returning lets the
    // guard classify it and cancel on our behalf.
    let listen_addr_str = &app_state.settings.server.listen_addr;
    let addr: SocketAddr = match listen_addr_str.parse() {
        Ok(addr) => addr,
        Err(e) => {
            tracing::error!(
                "Invalid server.listen_addr '{}': {}. Exiting server task.",
                listen_addr_str,
                e
            );
            return;
        }
    };

    tracing::info!("HTTP server listening on {}", addr);

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(e) => {
            tracing::error!("Failed to bind HTTP server: {}", e);
            return;
        }
    };

    let shutdown_token = token.clone();
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_token.cancelled().await;
            tracing::info!("HTTP server shutting down.");
        })
        .await
    {
        tracing::error!("HTTP server error: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use metrics_exporter_prometheus::PrometheusBuilder;
    use nostr_sdk::Client;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    #[derive(Default)]
    struct MockDelivery {
        calls: AtomicUsize,
        kinds: std::sync::Mutex<Vec<&'static str>>,
    }

    #[async_trait]
    impl DirectMessageDelivery for MockDelivery {
        async fn deliver(
            &self,
            _event_id: EventId,
            _recipient: PublicKey,
            kind: event_handler::DirectMessageKind,
        ) -> Result<()> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.kinds.lock().unwrap().push(match kind {
                event_handler::DirectMessageKind::ModerationNotice => "moderation_notice",
                event_handler::DirectMessageKind::ReportOutcome => "report_outcome",
                event_handler::DirectMessageKind::CreatorRecap => "creator_recap",
                event_handler::DirectMessageKind::Contact(_) => "direct_message",
            });
            Ok(())
        }
    }

    struct FailingDelivery(ServiceError);

    #[async_trait]
    impl DirectMessageDelivery for FailingDelivery {
        async fn deliver(
            &self,
            _event_id: EventId,
            _recipient: PublicKey,
            _kind: event_handler::DirectMessageKind,
        ) -> Result<()> {
            Err(match &self.0 {
                ServiceError::Cancelled => ServiceError::Cancelled,
                ServiceError::Internal(message) => ServiceError::Internal(message.clone()),
                _ => unreachable!("test only uses supported errors"),
            })
        }
    }

    fn server_state(health: Arc<TaskHealth>) -> ServerState {
        let metrics = PrometheusBuilder::new().build_recorder().handle();
        ServerState {
            service_pubkey: Some("pubkey-hex".to_string()),
            health,
            metrics,
            internal_api_token: Some("test-token".to_string()),
            relay_notify_token: None,
            milestones: None,
            activity_pool: None,
            presence_ttl_secs: crate::activity::PRESENCE_TTL_SECS,
            direct_message_delivery: Arc::new(MockDelivery::default()),
        }
    }

    #[tokio::test]
    async fn milestone_requires_the_activity_credential_before_body_parsing() {
        let response = router(server_state(Arc::new(TaskHealth::new())))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/v1/first-post-milestone")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }

    #[tokio::test]
    async fn activity_endpoint_requires_the_internal_bearer() {
        let response = router(server_state(Arc::new(TaskHealth::new())))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/v1/activity")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }

    #[tokio::test]
    async fn authenticated_activity_applies_once_and_acks_duplicate_messages() {
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".into());
        let pool = crate::redis_store::create_pool(&url, 2).await.unwrap();
        let owner = nostr_sdk::Keys::generate().public_key();
        crate::redis_store::add_or_update_token(
            &pool,
            &owner,
            &format!("synthetic-activity-endpoint-{}", owner.to_hex()),
        )
        .await
        .unwrap();
        let session = uuid::Uuid::new_v4();
        let mut state = server_state(Arc::new(TaskHealth::new()));
        state.activity_pool = Some(pool.clone());
        let app = router(state);
        let mut first_generation = None;
        for (sequence, presence) in [
            (1, "foreground"),
            (1, "foreground"),
            (2, "background"),
            (1, "foreground"),
        ] {
            let body = serde_json::json!({"recipientPubkey":owner.to_hex(),"sessionId":session,"sequence":sequence,"visit":1,"state":presence});
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/internal/v1/activity")
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let generation = crate::activity::current_generation(&pool, &owner)
                .await
                .unwrap();
            assert_ne!(generation, 0);
            assert_eq!(*first_generation.get_or_insert(generation), generation);
        }
        assert!(!crate::activity::is_active(&pool, &owner).await.unwrap());
    }

    #[tokio::test]
    async fn activity_endpoint_rejects_invalid_sequence_and_oversized_body() {
        let owner = nostr_sdk::Keys::generate().public_key().to_hex();
        for body in [
            serde_json::json!({"recipientPubkey":owner,"sessionId":uuid::Uuid::new_v4(),"sequence":0,"visit":1,"state":"foreground"}).to_string(),
            serde_json::json!({"recipientPubkey":owner,"sessionId":uuid::Uuid::new_v4(),"sequence":2147483648_u64,"visit":1,"state":"foreground"}).to_string(),
            serde_json::json!({"recipientPubkey":owner,"sessionId":uuid::Uuid::new_v4(),"sequence":1,"visit":1,"state":"foreground","unknown":true}).to_string(),
        ] {
            let response = router(server_state(Arc::new(TaskHealth::new())))
                .oneshot(Request::builder().method("POST").uri("/internal/v1/activity")
                    .header(header::AUTHORIZATION,"Bearer test-token")
                    .header("content-type","application/json").body(Body::from(body)).unwrap())
                .await.unwrap();
            assert!(response.status().is_client_error());
            assert_ne!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(response.headers()[header::CACHE_CONTROL],"no-store");
        }
        let response = router(server_state(Arc::new(TaskHealth::new())))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/v1/activity")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header("content-type", "application/json")
                    .body(Body::from(" ".repeat(4097)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn activity_endpoint_rejects_an_additional_session_at_the_account_cap() {
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".into());
        let pool = crate::redis_store::create_pool(&url, 2).await.unwrap();
        let owner = nostr_sdk::Keys::generate().public_key();
        crate::redis_store::add_or_update_token(
            &pool,
            &owner,
            &format!("synthetic-cap-{}", owner.to_hex()),
        )
        .await
        .unwrap();
        let mut conn = pool.get().await.unwrap();
        let (now, _): (u64, u64) = redis::cmd("TIME").query_async(&mut *conn).await.unwrap();
        for _ in 0..crate::activity::MAX_SESSIONS_PER_ACCOUNT {
            redis::cmd("ZADD")
                .arg(format!("notification_activity_sessions:{}", owner.to_hex()))
                .arg(now + 604800)
                .arg(uuid::Uuid::new_v4().to_string())
                .query_async::<()>(&mut *conn)
                .await
                .unwrap();
        }
        drop(conn);
        let mut state = server_state(Arc::new(TaskHealth::new()));
        state.activity_pool = Some(pool);
        let body = serde_json::json!({"recipientPubkey":owner.to_hex(),"sessionId":uuid::Uuid::new_v4(),"sequence":1,"visit":1,"state":"foreground"});
        let response = router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/v1/activity")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }

    #[tokio::test]
    async fn server_state_uses_the_runtime_internal_api_token() {
        let mut settings = crate::config::Settings::new().unwrap();
        settings.server.internal_api_token = Some("runtime-token".to_string());
        settings.service.delivery.presence_ttl_secs = 135;
        let redis_pool = crate::redis_store::create_pool(&settings.redis.url, 1)
            .await
            .unwrap();
        let app_state = Arc::new(AppState {
            settings,
            redis_pool,
            fcm_client: Arc::new(crate::fcm_sender::FcmClient::new_with_impl(Box::new(
                crate::fcm_sender::MockFcmSender::new(),
            ))),
            service_keys: None,
            crypto_service: None,
            nostr_client: Arc::new(Client::default()),
            profile_client: Arc::new(Client::default()),
            mention_parser_service: None,
        });

        let state = ServerState::new(
            app_state,
            Arc::new(TaskHealth::new()),
            PrometheusBuilder::new().build_recorder().handle(),
            CancellationToken::new(),
        );

        assert_eq!(state.internal_api_token.as_deref(), Some("runtime-token"));
        assert_eq!(state.presence_ttl_secs, 135);
    }

    #[tokio::test]
    async fn activity_endpoint_applies_configured_presence_ttl() {
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".into());
        let pool = crate::redis_store::create_pool(&url, 2).await.unwrap();
        let owner = nostr_sdk::Keys::generate().public_key();
        crate::redis_store::add_or_update_token(
            &pool,
            &owner,
            &format!("synthetic-activity-ttl-{}", owner.to_hex()),
        )
        .await
        .unwrap();
        let mut state = server_state(Arc::new(TaskHealth::new()));
        state.activity_pool = Some(pool.clone());
        state.presence_ttl_secs = 145;
        let body = serde_json::json!({
            "recipientPubkey": owner.to_hex(),
            "sessionId": uuid::Uuid::new_v4(),
            "sequence": 1,
            "visit": 1,
            "state": "foreground",
        });
        let response = router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/v1/activity")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let mut conn = pool.get().await.unwrap();
        let ttl: i64 = redis::cmd("TTL")
            .arg(format!(
                "{}{}",
                crate::activity::ACTIVE_PREFIX,
                owner.to_hex()
            ))
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert!(
            (140..=145).contains(&ttl),
            "configured presence_ttl_secs must set the active lease TTL, got {ttl}"
        );
    }

    async fn get_health(health: Arc<TaskHealth>) -> (StatusCode, serde_json::Value) {
        let response = router(server_state(health))
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn healthy_service_reports_ok() {
        let (status, body) = get_health(Arc::new(TaskHealth::new())).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
        assert_eq!(body["pubkey"], "pubkey-hex");
        assert_eq!(body["tasks"]["event_handler"], true);
        assert_eq!(body["tasks"]["nostr_listener"], true);
        assert_eq!(body["tasks"]["new_post_fanout"], true);
    }

    /// The probe behaviour the outage needed: a dead event handler must fail
    /// the probe so Kubernetes restarts the pod.
    #[tokio::test]
    async fn dead_event_handler_fails_the_probe() {
        let health = Arc::new(TaskHealth::new());
        health.mark_dead(CriticalTask::EventHandler);

        let (status, body) = get_health(health).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "degraded");
        assert_eq!(body["tasks"]["event_handler"], false);
        // The surviving task is still reported, so the log identifies which
        // half of the pipeline died.
        assert_eq!(body["tasks"]["nostr_listener"], true);
    }

    /// `run_server` must not cancel the token on its own failure paths. If it
    /// did, its supervising guard would read the cancelled token as an ordinary
    /// shutdown, skip flagging an unexpected exit, and let a failed bind exit 0.
    #[test]
    fn run_server_does_not_self_cancel_on_failure() {
        let source = include_str!("server.rs");
        let body = source
            .split("pub async fn run_server")
            .nth(1)
            .expect("run_server must exist")
            .split("#[cfg(test)]")
            .next()
            .expect("body before tests");

        assert!(
            !body.contains("token.cancel()"),
            "run_server must leave cancellation to its TaskExitGuard so the \
             failure is classified and the process exits non-zero"
        );
    }

    #[tokio::test]
    async fn dead_nostr_listener_fails_the_probe() {
        let health = Arc::new(TaskHealth::new());
        health.mark_dead(CriticalTask::NostrListener);

        let (status, _body) = get_health(health).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn metrics_are_rendered_without_caching() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        ::metrics::with_local_recorder(&recorder, crate::metrics::event_received);
        let response = router(ServerState {
            service_pubkey: Some("pubkey-hex".to_string()),
            health: Arc::new(TaskHealth::new()),
            metrics: handle,
            internal_api_token: Some("test-token".to_string()),
            relay_notify_token: None,
            milestones: None,
            activity_pool: None,
            presence_ttl_secs: crate::activity::PRESENCE_TTL_SECS,
            direct_message_delivery: Arc::new(MockDelivery::default()),
        })
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8(body.to_vec())
            .unwrap()
            .contains("push_events_received_total 1"));
    }

    fn direct_message_request(token: Option<&str>, body: &str) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/internal/v1/direct-message")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        builder.body(Body::from(body.to_string())).unwrap()
    }

    #[tokio::test]
    async fn direct_message_requires_the_internal_bearer_token() {
        let response = router(server_state(Arc::new(TaskHealth::new())))
            .oneshot(direct_message_request(
                Some("wrong-token"),
                r#"{"eventId":"1111111111111111111111111111111111111111111111111111111111111111","recipientPubkey":"79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798","messageType":"moderation_notice"}"#,
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn direct_message_is_unavailable_without_a_configured_token() {
        let mut state = server_state(Arc::new(TaskHealth::new()));
        state.internal_api_token = None;
        let response = router(state)
            .oneshot(direct_message_request(
                None,
                r#"{"eventId":"1111111111111111111111111111111111111111111111111111111111111111","recipientPubkey":"79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798","messageType":"moderation_notice"}"#,
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn direct_message_accepts_a_case_insensitive_bearer_scheme() {
        let response = router(server_state(Arc::new(TaskHealth::new())))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/v1/direct-message")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, "bearer test-token")
                    .body(Body::from(r#"{"eventId":"1111111111111111111111111111111111111111111111111111111111111111","recipientPubkey":"79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798","messageType":"moderation_notice"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn direct_message_authenticates_before_parsing_the_body() {
        let response = router(server_state(Arc::new(TaskHealth::new())))
            .oneshot(direct_message_request(
                Some("wrong-token"),
                r#"{"messageType":"reaction"}"#,
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn direct_message_rejects_unclassified_messages() {
        let response = router(server_state(Arc::new(TaskHealth::new())))
            .oneshot(direct_message_request(
                Some("test-token"),
                r#"{"eventId":"1111111111111111111111111111111111111111111111111111111111111111","recipientPubkey":"79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798","messageType":"reaction"}"#,
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn direct_message_delivers_a_valid_classified_request() {
        let delivery = Arc::new(MockDelivery::default());
        let state = ServerState {
            service_pubkey: Some("pubkey-hex".to_string()),
            health: Arc::new(TaskHealth::new()),
            metrics: PrometheusBuilder::new().build_recorder().handle(),
            internal_api_token: Some("test-token".to_string()),
            relay_notify_token: None,
            milestones: None,
            activity_pool: None,
            presence_ttl_secs: crate::activity::PRESENCE_TTL_SECS,
            direct_message_delivery: delivery.clone(),
        };
        for message_type in ["moderation_notice", "report_outcome", "creator_recap"] {
            let request = serde_json::json!({
                "eventId": "1".repeat(64),
                "recipientPubkey": nostr_sdk::Keys::generate().public_key().to_hex(),
                "messageType": message_type
            });
            let response = router(state.clone())
                .oneshot(direct_message_request(
                    Some("test-token"),
                    &request.to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
        }
        assert_eq!(delivery.calls.load(Ordering::Relaxed), 3);
    }

    fn contact_state(delivery: Arc<MockDelivery>) -> ServerState {
        ServerState {
            service_pubkey: Some("pubkey-hex".to_string()),
            health: Arc::new(TaskHealth::new()),
            metrics: PrometheusBuilder::new().build_recorder().handle(),
            internal_api_token: Some("test-token".to_string()),
            relay_notify_token: None,
            milestones: None,
            activity_pool: None,
            presence_ttl_secs: crate::activity::PRESENCE_TTL_SECS,
            direct_message_delivery: delivery,
        }
    }

    async fn post_classified(
        state: ServerState,
        message_type: &str,
        ticket: Option<&str>,
    ) -> (StatusCode, String) {
        let mut request = serde_json::json!({
            "eventId": "1".repeat(64),
            "recipientPubkey": nostr_sdk::Keys::generate().public_key().to_hex(),
            "messageType": message_type,
        });
        if let Some(ticket) = ticket {
            request["ticket"] = ticket.into();
        }
        post_request(state, &request).await
    }

    async fn post_request(state: ServerState, request: &serde_json::Value) -> (StatusCode, String) {
        let response = router(state)
            .oneshot(direct_message_request(
                Some("test-token"),
                &request.to_string(),
            ))
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    const RELAY_TOKEN: &str = "relay-test-token";
    const MESSAGE_TYPES: [&str; 4] = [
        "direct_message",
        "moderation_notice",
        "report_outcome",
        "creator_recap",
    ];

    fn scoped_state(delivery: Arc<MockDelivery>, relay: Option<&str>) -> ServerState {
        ServerState {
            relay_notify_token: relay.map(str::to_string),
            ..contact_state(delivery)
        }
    }

    /// Posts a valid request of `message_type` (with a ticket only where one
    /// is required) under `token`.
    async fn post_as(state: ServerState, token: &str, message_type: &str) -> (StatusCode, String) {
        let mut request = serde_json::json!({
            "eventId": "1".repeat(64),
            "recipientPubkey": nostr_sdk::Keys::generate().public_key().to_hex(),
            "messageType": message_type,
        });
        if message_type == "direct_message" {
            request["ticket"] = "ab".repeat(32).into();
        }
        let response = router(state)
            .oneshot(direct_message_request(Some(token), &request.to_string()))
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn relay_token_delivers_a_direct_message() {
        let delivery = Arc::new(MockDelivery::default());
        let (status, _) = post_as(
            scoped_state(delivery.clone(), Some(RELAY_TOKEN)),
            RELAY_TOKEN,
            "direct_message",
        )
        .await;

        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(*delivery.kinds.lock().unwrap(), ["direct_message"]);
    }

    #[tokio::test]
    async fn relay_token_is_refused_like_a_wrong_token_for_other_types() {
        let delivery = Arc::new(MockDelivery::default());
        for message_type in ["moderation_notice", "report_outcome", "creator_recap"] {
            let state = scoped_state(delivery.clone(), Some(RELAY_TOKEN));
            let relay = post_as(state.clone(), RELAY_TOKEN, message_type).await;
            let wrong = post_as(state, "wrong-token", message_type).await;
            assert_eq!(relay.0, StatusCode::UNAUTHORIZED, "{message_type}");
            assert_eq!(relay, wrong, "{message_type}");
        }
        assert_eq!(delivery.calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn relay_only_configuration_still_scopes_the_relay_token() {
        let delivery = Arc::new(MockDelivery::default());
        let mut state = scoped_state(delivery.clone(), Some(RELAY_TOKEN));
        state.internal_api_token = None;

        let (status, _) = post_as(state.clone(), RELAY_TOKEN, "direct_message").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = post_as(state, RELAY_TOKEN, "moderation_notice").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(*delivery.kinds.lock().unwrap(), ["direct_message"]);
    }

    #[tokio::test]
    async fn internal_token_works_for_every_type_alongside_a_relay_token() {
        let delivery = Arc::new(MockDelivery::default());
        for message_type in MESSAGE_TYPES {
            let (status, _) = post_as(
                scoped_state(delivery.clone(), Some(RELAY_TOKEN)),
                "test-token",
                message_type,
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{message_type}");
        }
        assert_eq!(*delivery.kinds.lock().unwrap(), MESSAGE_TYPES);
    }

    #[tokio::test]
    async fn an_unset_relay_token_changes_nothing() {
        let delivery = Arc::new(MockDelivery::default());
        for message_type in MESSAGE_TYPES {
            let state = scoped_state(delivery.clone(), None);
            let (status, _) = post_as(state.clone(), "test-token", message_type).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{message_type}");
            let (status, _) = post_as(state, RELAY_TOKEN, message_type).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{message_type}");
        }
        assert_eq!(*delivery.kinds.lock().unwrap(), MESSAGE_TYPES);
    }

    #[tokio::test]
    async fn relay_token_is_refused_on_the_activity_endpoint() {
        let response = router(scoped_state(
            Arc::new(MockDelivery::default()),
            Some(RELAY_TOKEN),
        ))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/v1/activity")
                .header("content-type", "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {RELAY_TOKEN}"))
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn direct_message_with_a_ticket_is_processed_as_a_contact_message() {
        let delivery = Arc::new(MockDelivery::default());
        let (status, _) = post_classified(
            contact_state(delivery.clone()),
            "direct_message",
            Some(&"ab".repeat(32)),
        )
        .await;

        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(*delivery.kinds.lock().unwrap(), ["direct_message"]);
    }

    #[tokio::test]
    async fn missing_ticket_on_direct_message_is_rejected() {
        let delivery = Arc::new(MockDelivery::default());
        let (status, _) =
            post_classified(contact_state(delivery.clone()), "direct_message", None).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(delivery.calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn ticket_on_moderation_notice_is_rejected() {
        let delivery = Arc::new(MockDelivery::default());
        for message_type in ["moderation_notice", "report_outcome", "creator_recap"] {
            let (status, body) = post_classified(
                contact_state(delivery.clone()),
                message_type,
                Some(&"ab".repeat(32)),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{message_type}");
            assert!(!body.contains("abab"), "{body}");
        }
        assert_eq!(delivery.calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_malformed_ticket_is_rejected_without_echoing_it() {
        let delivery = Arc::new(MockDelivery::default());
        for ticket in [
            "AB".repeat(32),
            "ab".repeat(31),
            "zz".repeat(32),
            String::new(),
        ] {
            let (status, body) = post_classified(
                contact_state(delivery.clone()),
                "direct_message",
                Some(&ticket),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(ticket.is_empty() || !body.to_lowercase().contains(&ticket.to_lowercase()));
        }
        assert_eq!(delivery.calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn internal_dm_requests_are_counted_by_their_wire_message_type() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        {
            let _local = ::metrics::set_default_local_recorder(&recorder);
            let delivery = Arc::new(MockDelivery::default());
            for (message_type, ticket) in [
                ("moderation_notice", None),
                ("report_outcome", None),
                ("creator_recap", None),
                ("direct_message", Some("ab".repeat(32))),
            ] {
                let (status, _) = post_classified(
                    contact_state(delivery.clone()),
                    message_type,
                    ticket.as_deref(),
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT, "{message_type}");
            }
        }
        handle.run_upkeep();
        let rendered = handle.render();
        for message_type in [
            "moderation_notice",
            "report_outcome",
            "creator_recap",
            "direct_message",
        ] {
            let line = format!(
                r#"push_internal_dm_requests_total{{outcome="processed",message_type="{message_type}"}} 1"#
            );
            assert!(rendered.contains(&line), "{rendered}");
        }
    }

    #[tokio::test]
    async fn a_non_string_ticket_gets_the_static_400_without_echoing_it() {
        let delivery = Arc::new(MockDelivery::default());
        for ticket in [
            serde_json::json!(12345),
            serde_json::json!(true),
            serde_json::json!(1.5),
            serde_json::json!(["ab".repeat(32)]),
            serde_json::json!({ "value": 12345 }),
        ] {
            let request = serde_json::json!({
                "eventId": "1".repeat(64),
                "recipientPubkey": nostr_sdk::Keys::generate().public_key().to_hex(),
                "messageType": "direct_message",
                "ticket": ticket,
            });
            let (status, body) = post_request(contact_state(delivery.clone()), &request).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{ticket}");
            assert!(!body.contains("12345") && !body.contains("abab"), "{body}");
        }
        assert_eq!(delivery.calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn direct_message_hides_internal_error_details() {
        let state = ServerState {
            service_pubkey: Some("pubkey-hex".to_string()),
            health: Arc::new(TaskHealth::new()),
            metrics: PrometheusBuilder::new().build_recorder().handle(),
            internal_api_token: Some("test-token".to_string()),
            relay_notify_token: None,
            milestones: None,
            activity_pool: None,
            presence_ttl_secs: crate::activity::PRESENCE_TTL_SECS,
            direct_message_delivery: Arc::new(FailingDelivery(ServiceError::Internal(
                "private Redis host".to_string(),
            ))),
        };
        let response = router(state)
            .oneshot(direct_message_request(
                Some("test-token"),
                r#"{"eventId":"1111111111111111111111111111111111111111111111111111111111111111","recipientPubkey":"79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798","messageType":"moderation_notice"}"#,
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(!body.contains("private Redis host"));
    }

    #[tokio::test]
    async fn direct_message_reports_shutdown_as_retryable() {
        let state = ServerState {
            service_pubkey: Some("pubkey-hex".to_string()),
            health: Arc::new(TaskHealth::new()),
            metrics: PrometheusBuilder::new().build_recorder().handle(),
            internal_api_token: Some("test-token".to_string()),
            relay_notify_token: None,
            milestones: None,
            activity_pool: None,
            presence_ttl_secs: crate::activity::PRESENCE_TTL_SECS,
            direct_message_delivery: Arc::new(FailingDelivery(ServiceError::Cancelled)),
        };
        let response = router(state)
            .oneshot(direct_message_request(
                Some("test-token"),
                r#"{"eventId":"1111111111111111111111111111111111111111111111111111111111111111","recipientPubkey":"79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798","messageType":"moderation_notice"}"#,
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
