//! Contact-only readiness while durable preference history is being applied.

use std::sync::Mutex;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct ReplayState {
    generation: u64,
    dispatch_revision: u64,
    ready: bool,
    remaining: usize,
    failed: bool,
}

/// A replay generation cannot reopen readiness after a newer invalidation.
#[derive(Default)]
pub(crate) struct ContactReadiness {
    state: Mutex<ReplayState>,
    applied: Notify,
}

impl ContactReadiness {
    pub(crate) fn is_ready(&self) -> bool {
        self.state.lock().unwrap().ready
    }

    pub(crate) fn dispatch_revision(&self) -> Option<u64> {
        let state = self.state.lock().unwrap();
        state.ready.then_some(state.dispatch_revision)
    }

    pub(crate) fn dispatch_revision_matches(&self, revision: u64) -> bool {
        self.dispatch_revision() == Some(revision)
    }

    pub(crate) async fn check_dispatch<E>(
        &self,
        check: impl std::future::Future<Output = Result<bool, E>>,
    ) -> Result<bool, E> {
        let Some(revision) = self.dispatch_revision() else {
            return Ok(false);
        };
        Ok(check.await? && self.dispatch_revision_matches(revision))
    }

    pub(crate) fn invalidate(&self) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.generation = state.generation.wrapping_add(1);
        state.dispatch_revision = state
            .dispatch_revision
            .checked_add(1)
            .expect("contact dispatch revision exhausted");
        state.ready = false;
        state.remaining = 0;
        state.failed = false;
        let generation = state.generation;
        drop(state);
        metrics::gauge!("push_contact_replay_ready").set(0.0);
        self.applied.notify_waiters();
        generation
    }

    pub(crate) fn pause(&self, generation: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.generation != generation {
            return false;
        }
        state.dispatch_revision = state
            .dispatch_revision
            .checked_add(1)
            .expect("contact dispatch revision exhausted");
        state.ready = false;
        drop(state);
        metrics::gauge!("push_contact_replay_ready").set(0.0);
        true
    }

    pub(crate) fn begin_batch(&self, generation: u64, count: usize) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.generation != generation || state.remaining != 0 {
            return false;
        }
        state.remaining = count;
        state.failed = false;
        true
    }

    pub(crate) fn applied(&self, generation: u64, success: bool) {
        let mut state = self.state.lock().unwrap();
        if state.generation == generation && state.remaining > 0 {
            state.remaining -= 1;
            state.failed |= !success;
            if state.remaining == 0 {
                self.applied.notify_waiters();
            }
        }
    }

    pub(crate) async fn wait_batch(&self, generation: u64, cancel: &CancellationToken) -> bool {
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            let notified = self.applied.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.state.lock().unwrap();
                if state.generation != generation {
                    return false;
                }
                if state.remaining == 0 {
                    return !state.failed;
                }
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return false,
                _ = notified => {}
            }
        }
    }

    pub(crate) async fn wait_invalidated(&self, generation: u64) {
        loop {
            let notified = self.applied.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().unwrap().generation != generation {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn complete(&self, generation: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.generation != generation || state.remaining != 0 || state.failed {
            return false;
        }
        state.ready = true;
        drop(state);
        metrics::gauge!("push_contact_replay_ready").set(1.0);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn readiness_waits_for_successful_application_and_can_retry() {
        let readiness = ContactReadiness::default();
        let first = readiness.invalidate();
        assert!(readiness.begin_batch(first, 2));
        assert!(!readiness.complete(first));
        readiness.applied(first, true);
        readiness.applied(first, false);
        assert!(!readiness.wait_batch(first, &CancellationToken::new()).await);
        assert!(!readiness.complete(first));
        let retry = readiness.invalidate();
        assert!(readiness.begin_batch(retry, 1));
        readiness.applied(retry, true);
        assert!(readiness.wait_batch(retry, &CancellationToken::new()).await);
        assert!(readiness.complete(retry));
        assert!(readiness.is_ready());
    }

    #[tokio::test]
    async fn obsolete_application_or_completion_cannot_reopen_readiness() {
        let readiness = ContactReadiness::default();
        let old = readiness.invalidate();
        assert!(readiness.begin_batch(old, 1));
        let current = readiness.invalidate();
        readiness.applied(old, true);
        assert!(!readiness.complete(old));
        assert!(!readiness.wait_batch(old, &CancellationToken::new()).await);
        assert!(!readiness.is_ready());
        assert!(readiness.complete(current));
        assert!(readiness.is_ready());
    }
    #[tokio::test]
    async fn a_ready_pause_ready_cycle_invalidates_an_in_flight_positive_check() {
        let readiness = ContactReadiness::default();
        let generation = readiness.invalidate();
        assert!(readiness.complete(generation));
        let revision = readiness.dispatch_revision();
        assert!(revision.is_some());
        assert!(readiness.pause(generation));
        assert!(readiness.begin_batch(generation, 1));
        readiness.applied(generation, true);
        assert!(readiness.complete(generation));
        assert!(!readiness.dispatch_revision_matches(revision.unwrap()));
    }
}
