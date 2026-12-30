//! Names of nth's tools that more than one crate decides something on: agent
//! permissions, plan mode, the session loop and the TUI all have to agree on
//! which tools change files, which touch the work plan and which may wait
//! without end.

/// Tools that change files: kept from a subagent while its parent plans,
/// covered by opencode's `edit` permission, and followed by format notes and
/// language server errors in their results.
pub const WRITERS: [&str; 5] = [
    "write",
    "edit",
    "apply_patch",
    "curio_publish",
    "curio_reply",
];

/// Tools the session loop never times out: they wait for a person, or for
/// a subagent that has a budget of its own.
pub const UNTIMED: [&str; 3] = ["question", "task", "work_assign"];

pub const CURIOS: [&str; 3] = ["curio_publish", "curio_read", "curio_reply"];

/// The tool a subagent on a work item ticks its todo with.
pub const WORK_TODO: &str = "work_todo";

/// The tool the main session sets its wakeup with: a reply that calls only
/// it ends the turn, since the model is waiting.
pub const SCHEDULE_WAKEUP: &str = "schedule_wakeup";

/// The tool the main session finds saved sessions with and moves the chat
/// into one: a reply that only asks for a move ends the turn.
pub const RESUME_SESSION: &str = "resume_session";

/// Whether the tool `name` changes files.
pub fn writes_files(name: &str) -> bool {
    WRITERS.contains(&name)
}

/// Whether the tool `name` reads or changes the work plan.
pub fn touches_work(name: &str) -> bool {
    name.starts_with("work_")
}
