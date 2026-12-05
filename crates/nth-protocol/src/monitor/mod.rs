//! Background monitors: commands the model leaves running whose output
//! comes back to it through the model's inbox, between steps or as a turn
//! of their own. The types here are what a monitor says; `registry` keeps
//! the running ones and passes what they say to the front-end, which owns
//! the inbox.

mod registry;

use std::{fmt, path::PathBuf};

pub use registry::{InputRefused, Monitors, RunningMonitor};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Numbered from 1 for as long as the front-end runs, so a monitor keeps its
/// number across sessions.
pub type MonitorId = u32;

/// What a monitor reports to the front-end, for its tab.
#[derive(Debug, Clone, PartialEq)]
pub enum MonitorEvent {
    Started {
        id: MonitorId,
        description: String,
        command: String,
        log: PathBuf,
        /// It sends no `Output`, only its end: a bash command moved to the
        /// background, whose output goes to the log alone.
        quiet: bool,
    },
    /// One line of output, or of what the model wrote to its stdin. Only
    /// stdout lines are events for the model.
    Output {
        id: MonitorId,
        line: String,
        stream: Stream,
    },
    Ended {
        id: MonitorId,
        end: MonitorEnd,
        /// How many stdout lines it produced.
        events: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
    /// What the model wrote with `monitor_input`, echoed for the tab and
    /// the log, so they show it between the output it answers.
    Stdin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorEnd {
    /// The command exited by itself; `None` when its status was not to be
    /// had.
    Exited(Option<i32>),
    /// A signal killed the command: one it sent itself, or one from outside
    /// nth, since a monitor nth stops ends as [`MonitorEnd::Stopped`].
    Killed(i32),
    TimedOut {
        after_ms: u64,
    },
    /// It printed more than the model could take in.
    Flooded,
    /// A bash command moved to the background still ran this long after
    /// the move, and was killed.
    Expired {
        after_ms: u64,
    },
    Stopped(StoppedBy),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoppedBy {
    Model,
    User,
    /// nth quit, or the session it ran for was left.
    Exit,
}

impl MonitorEnd {
    /// Whether it ended the way a finished command should.
    pub fn is_success(self) -> bool {
        self == MonitorEnd::Exited(Some(0))
    }
}

impl fmt::Display for MonitorEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MonitorEnd::Exited(Some(code)) => write!(f, "exited with code {code}"),
            MonitorEnd::Exited(None) => write!(f, "ended with no exit status"),
            MonitorEnd::Killed(signal) => write!(f, "killed by signal {signal}"),
            MonitorEnd::TimedOut { after_ms } => {
                write!(
                    f,
                    "timed out after {}s, start it again to keep watching",
                    after_ms / 1000
                )
            }
            MonitorEnd::Flooded => {
                write!(
                    f,
                    "stopped: too many events, start it again with a tighter filter"
                )
            }
            MonitorEnd::Expired { after_ms } => match after_ms % 60_000 {
                0 => write!(
                    f,
                    "expired: killed {} min after it moved to the background",
                    after_ms / 60_000
                ),
                _ => write!(
                    f,
                    "expired: killed {}s after it moved to the background",
                    after_ms / 1000
                ),
            },
            MonitorEnd::Stopped(StoppedBy::Model) => write!(f, "stopped with monitor_stop"),
            MonitorEnd::Stopped(StoppedBy::User) => write!(f, "stopped by the user"),
            MonitorEnd::Stopped(StoppedBy::Exit) => write!(f, "stopped: nth exited"),
        }
    }
}

/// Text the model writes to a monitor's stdin, for the task that owns the
/// pipe.
#[derive(Debug)]
pub struct StdinWrite {
    /// Written as it is: the model ends a line with `\n` itself, as a
    /// terminal user presses Enter.
    pub text: String,
    /// Closes stdin after `text`, so the command reads end-of-input.
    pub close: bool,
    /// Answered once `text` is written, or with why it could not be.
    pub done: oneshot::Sender<Result<(), String>>,
}

/// What the monitor tool gets for a new monitor.
#[derive(Debug)]
pub struct Registered {
    pub id: MonitorId,
    /// Cancelled when someone stops it; the monitor then asks
    /// [`Monitors::stopped_by`] who.
    pub stop: CancellationToken,
    /// Where it writes every line it reads, stdout and stderr.
    pub log: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_expiry_reads_in_minutes_when_whole() {
        let expired = |after_ms| MonitorEnd::Expired { after_ms }.to_string();
        assert_eq!(
            expired(1_800_000),
            "expired: killed 30 min after it moved to the background"
        );
        assert_eq!(
            expired(90_000),
            "expired: killed 90s after it moved to the background"
        );
    }
}
