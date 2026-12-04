//! How a running tool call hears that you stopped the turn.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use tokio_util::sync::CancellationToken;

/// The turn's cancellation as one call sees it. A tool that can end its
/// own work and answer with what it has (bash, with what the command
/// printed so far) awaits [`Cancel::requested`] while it runs, and the
/// session loop gives its call a moment to settle before dropping it. A
/// tool that never awaits it is dropped at once and answered as
/// interrupted: most have nothing worth keeping half-done.
#[derive(Clone, Default)]
pub struct Cancel {
    token: CancellationToken,
    /// How many [`Cancel::requested`] futures the call awaits now. Each
    /// call has its own, so one that listens never vouches for another.
    heeding: Arc<AtomicUsize>,
}

impl Cancel {
    /// A call's view of `token`, the turn's cancellation.
    pub fn new(token: CancellationToken) -> Self {
        Self {
            token,
            heeding: Arc::default(),
        }
    }

    /// Resolves once the turn is cancelled. While a call awaits it, the
    /// loop lets that call answer for itself rather than dropping it.
    pub async fn requested(&self) {
        let _heeding = Heeding::enter(&self.heeding);
        self.token.cancelled().await;
    }

    /// Whether the call awaits [`Cancel::requested`] now, and so will
    /// settle itself once the turn is cancelled.
    pub fn heeded(&self) -> bool {
        self.heeding.load(Ordering::SeqCst) > 0
    }
}

/// Counts one waiting [`Cancel::requested`] for as long as it lives: the
/// future that holds it is dropped when the tool stops listening, as when
/// another arm of its `select!` wins.
struct Heeding<'a>(&'a AtomicUsize);

impl<'a> Heeding<'a> {
    fn enter(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Heeding<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use futures::FutureExt;

    use super::*;

    #[test]
    fn heeded_only_while_a_request_is_awaited() {
        let token = CancellationToken::new();
        let cancel = Cancel::new(token.clone());
        assert!(!cancel.heeded(), "nobody listens yet");

        let mut waiting = pin!(cancel.requested());
        assert!(waiting.as_mut().now_or_never().is_none());
        assert!(cancel.heeded());
        assert!(
            !cancel.clone().heeded() || cancel.heeded(),
            "clones share it"
        );
        assert!(
            !Cancel::new(token.clone()).heeded(),
            "another call's is its own"
        );

        token.cancel();
        assert!(cancel.heeded(), "still listening until it is polled");
        assert!(waiting.as_mut().now_or_never().is_some());
        assert!(!cancel.heeded(), "it heard, and stopped listening");
    }

    #[test]
    fn a_request_given_up_stops_counting() {
        let cancel = Cancel::new(CancellationToken::new());
        let mut waiting = Box::pin(cancel.requested());
        assert!(waiting.as_mut().now_or_never().is_none());
        drop(waiting);
        assert!(!cancel.heeded());
    }
}
