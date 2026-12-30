//! What a turn reaches the person at the front-end through.

use nth_protocol::{Asker, ContextPreview, Monitors, Mover, Screen};

use crate::{Inbox, Subagents};

/// How a turn reaches the person at the front-end: tools ask them
/// questions, switch what they see, move them to another session and leave
/// commands running through the handles it passes on to every call; the
/// model hears what waits in the inbox between its steps; the turn
/// publishes its context preview; and a compaction lists the subagents it
/// started, so their ids outlive the summary. The default reaches nobody,
/// as in a headless run.
#[derive(Debug, Clone, Default)]
pub struct FrontEnd {
    pub wakeup: nth_protocol::Wakeup,
    pub asker: Asker,
    pub screen: Screen,
    pub mover: Mover,
    pub monitors: Monitors,
    /// Read by the turn, never by a tool: the tools that post to it hold
    /// it from construction.
    pub inbox: Inbox,
    /// The subagents the task tool starts, the same registry it holds;
    /// read by a compaction, never by a tool.
    pub subagents: Subagents,
    pub context_preview: ContextPreview,
}
