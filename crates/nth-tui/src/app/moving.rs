//! The model moving the chat to another saved session: resume_session asks
//! during a turn, and once that turn has ended well the session is read as
//! `/resume` reads one and the chat switches to it. Whatever you do in the
//! meantime wins: the move is dropped, and its prompt with it.

use nth_notify::Event;
use nth_protocol::{Mode, Move};
use tokio::task::JoinError;
use uuid::Uuid;

use super::{App, session_picker::Loaded, turn::Queued};
use crate::job::Job;

/// How much of a session's title the status bar's word on a move shows.
const TITLE_CHARS: usize = 40;

/// The session being read for a move, and what to ask it. They travel
/// together, so a dropped move never leaves its prompt behind.
pub(super) struct Arrival {
    loaded: anyhow::Result<Loaded>,
    to: Move,
}

impl App {
    /// Why the move asked for in the turn that just ended is not made, when
    /// it is not: `queued` says something you sent waits, `saved` whether
    /// the session being left was.
    pub(super) fn keeps_here(&self, queued: bool, saved: bool) -> Option<&'static str> {
        if queued {
            Some("you sent something")
        } else if !saved {
            Some("this session was not saved")
        } else {
            self.occupied()
        }
    }

    /// What leaving the session now would cut off or lose: its background,
    /// or what your editor has open.
    fn occupied(&self) -> Option<&'static str> {
        if let Some(background) = self.background() {
            Some(background)
        } else if self.is_editing() {
            Some("your editor is open")
        } else {
            None
        }
    }

    /// What of the background still has something to say to this session's
    /// model. What runs is asked first: a subagent's answer is in the inbox
    /// before it stops counting as running, so one that finishes between
    /// the two is seen by the second. A monitor's end the app has not heard
    /// yet counts too: it reaches the inbox only once heard.
    ///
    /// A pending wakeup is no part of it, though it may be set to check on
    /// something outside nth, such as a CI run: a move drops it on purpose,
    /// as `/resume` does, rather than be kept here by it.
    pub(super) fn background(&self) -> Option<&'static str> {
        if self.subagents.running() > 0 || self.monitors.running() > 0 || self.awaits_monitor_ends()
        {
            Some("background work is running")
        } else if self.inbox.wakes() {
            Some("background news came in")
        } else {
            None
        }
    }

    pub(super) fn stay(&mut self, why: &str) {
        self.hint = Some(format!("not moved: {why}").into());
    }

    /// Reads the session `to` names in the background; `moved` switches to
    /// it.
    pub(super) fn start_move(&mut self, to: Move) {
        // The end of the turn that asked started the next one.
        if self.is_busy() {
            return self.stay("another turn came first");
        }
        // One you picked yourself is on its way.
        if self.session_loading.is_running() {
            return self.stay("you picked a session");
        }
        let Some(load) = Uuid::try_parse(&to.session)
            .ok()
            .and_then(|id| self.load_session(id))
        else {
            return self.stay("sessions are not being saved");
        };
        self.hint = Some(format!("moving to {}", clipped(&to.title)).into());
        self.moving.start(|_| {
            tokio::spawn(async move {
                Arrival {
                    loaded: load.await,
                    to,
                }
            })
        });
    }

    /// Drops the move being made, for something you or the background did
    /// since.
    pub(super) fn drop_move(&mut self, why: &str) {
        if self.moving.is_running() {
            self.moving = Job::default();
            self.stay(why);
        }
    }

    pub(super) fn moved(&mut self, arrival: Result<Arrival, JoinError>) {
        let Arrival { loaded, to } = match arrival {
            Ok(arrival) => arrival,
            Err(e) => {
                let failed = self.job_failed("loading the session", e);
                return self.move_failed(failed);
            }
        };
        let mut loaded = match loaded {
            Ok(loaded) => loaded,
            Err(e) => {
                let failed = format!("{e:#}");
                self.session_loaded(Err(e));
                return self.move_failed(failed);
            }
        };
        if self.is_busy() {
            return self.stay("another turn came first");
        }
        if let Some(why) = self.occupied() {
            return self.stay(why);
        }
        // Whatever the session was saved in, the model must not lift the
        // limits you put on it by moving there.
        let planning = self.limited();
        if planning {
            let session = loaded.session();
            session.mode = Mode::Plan;
            session.set_agent(None);
        }
        self.hint = None;
        self.session_loaded(Ok(loaded));
        let mut said = format!("moved to {}", clipped(&to.title));
        if planning {
            said.push_str(" in plan mode");
        }
        if let Some(hint) = self.hint.take() {
            said = format!("{said} · {}", &*hint);
        }
        self.hint = Some(said.into());
        match to.prompt {
            Some(prompt) => self.start(Queued::Carried(prompt)),
            // The turn that asked said nothing of being done, since this
            // was still to come.
            None => {
                let cx = self.notify_context(Default::default());
                self.notify(Event::Done, &cx);
            }
        }
    }

    fn move_failed(&self, error: String) {
        let cx = self.notify_context(Default::default());
        self.notify(Event::Failed(format!("could not resume: {error}")), &cx);
    }

    /// Whether you have the model limited now: in plan mode, or running as
    /// an agent that may not change files or run commands.
    fn limited(&self) -> bool {
        let agent = self
            .selection
            .agent
            .as_deref()
            .and_then(|name| self.context.agents.primary(name));
        self.selection.mode == Mode::Plan
            || agent.is_some_and(|agent| {
                ["write", "edit", "apply_patch", "bash"]
                    .iter()
                    .any(|tool| !agent.allows(tool))
            })
    }
}

fn clipped(title: &str) -> String {
    match title.char_indices().nth(TITLE_CHARS) {
        Some((end, _)) => format!("{}…", &title[..end]),
        None => title.to_string(),
    }
}

#[cfg(test)]
mod tests;
