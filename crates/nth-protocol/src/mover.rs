use std::sync::{Arc, Mutex, MutexGuard};

/// The saved session a tool asked the chat to move into, and what to ask
/// there once it is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    /// The session's id.
    pub session: String,
    pub title: String,
    /// Written by the model, so never given back as something you typed.
    pub prompt: Option<String>,
}

/// Lets a tool ask the front-end to move into another session, which it
/// does once the turn has ended, since the turn holds the session until
/// then. Clones share one request. A front-end makes a new one for every
/// turn, so a request never outlives the turn it was made in. The default
/// is disabled, as in a headless run.
#[derive(Debug, Clone, Default)]
pub struct Mover(Option<Arc<Mutex<Option<Move>>>>);

impl Mover {
    pub fn new() -> Self {
        Self(Some(Arc::default()))
    }

    /// Whether a front-end will act on a request.
    pub fn enabled(&self) -> bool {
        self.0.is_some()
    }

    /// Asks for `to`, in place of an earlier request; `false` without a
    /// front-end.
    pub fn request(&self, to: Move) -> bool {
        let Some(slot) = &self.0 else { return false };
        *lock(slot) = Some(to);
        true
    }

    /// The request, and forgets it: to act on it, or to drop it because
    /// the user said something since.
    pub fn take(&self) -> Option<Move> {
        lock(self.0.as_ref()?).take()
    }
}

fn lock(slot: &Mutex<Option<Move>>) -> MutexGuard<'_, Option<Move>> {
    slot.lock().expect("move request lock poisoned")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to(session: &str) -> Move {
        Move {
            session: session.into(),
            title: "t".into(),
            prompt: None,
        }
    }

    #[test]
    fn the_last_request_is_taken_once() {
        let mover = Mover::new();
        assert!(mover.enabled());
        assert!(mover.clone().request(to("a")));
        assert!(mover.request(to("b")));
        assert_eq!(mover.take(), Some(to("b")));
        assert_eq!(mover.take(), None);
    }

    #[test]
    fn without_a_front_end_nothing_is_asked() {
        let mover = Mover::default();
        assert!(!mover.enabled());
        assert!(!mover.request(to("a")));
        assert_eq!(mover.take(), None);
    }
}
