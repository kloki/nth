//! The agent loop: one user turn, step by step, run by [`Turn`]. Streaming
//! a reply with its retries is `stream`, running its tool calls `call`
//! (their arguments mended against the tool's schema by `repair`), the
//! guard against a model repeating one call `doom_loop`, and handing
//! the model what was sent while it worked `steer`.

mod call;
mod doom_loop;
pub(crate) mod output_limit;
mod repair;
mod steer;
mod stream;
#[cfg(test)]
pub(crate) mod tests;

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use call::answer_unrun;
pub(crate) use call::run_call;
use doom_loop::DOOM_LOOP_THRESHOLD;
use nth_protocol::{
    AssistantMessage, BoxError, ContextOverflow, Effort, Event, Message, Phase, Provider, Request,
    Tool, ToolContext, ToolSpec, Usage,
};
use stream::Streamed;
pub(crate) use stream::{Retries, Stop};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{Compaction, Inbox, Spend, Subagents, curios::Receipts, resume};

/// Guards against a model that never stops calling tools.
pub const DEFAULT_MAX_STEPS: usize = 100;

/// Guards against a tool call that never returns, which headless nobody
/// could stop.
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(900);

/// Why calls the model made on the last allowed step anyway failed.
const MAX_STEPS_REACHED: &str = "maximum steps reached; tool not run";

/// Appended to the last allowed step's request, so the model answers instead
/// of being cut off mid-tool. opencode's `max-steps.ts`, kept verbatim,
/// including its role: an assistant message.
const MAX_STEPS_PROMPT: &str = include_str!("../prompts/loop/max_steps.md");

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Provider(BoxError),
    #[error("stopped after {0} steps without a final answer")]
    TooManySteps(usize),
    #[error("interrupted")]
    Interrupted,
    /// Interrupted before anything of an answer came back: no text, and
    /// no tool call that ran. `Session::prompt` returns it only for a
    /// main session's prompt with text of yours, which
    /// `Session::take_back` can then take out of the history; it reports
    /// [`Error::Interrupted`] otherwise.
    #[error("interrupted before the model answered")]
    Unanswered,
    /// A reply with neither text nor tool calls: a content filter, a
    /// reasoning-only reply, or a stream that ended at once. Reported
    /// rather than passed off as an answer, which a subagent's parent
    /// would read as an empty result marked completed.
    #[error("the model answered nothing")]
    EmptyReply,
    /// A subagent's turn ran past the time its parent's task tool gave it.
    #[error("no answer after {0:?}; its task_id continues it")]
    TimedOut(Duration),
    #[error(
        "stopped: the model called {0} with the same input {DOOM_LOOP_THRESHOLD} times in a row"
    )]
    DoomLoop(String),
    /// A skill run as `/name` could not be filled in, so the turn never
    /// started.
    #[error("could not run the skill: {0}")]
    Skill(String),
    #[error("could not prepare session state: {0}")]
    State(#[source] std::io::Error),
    /// The conversation cannot be shrunk below the window: the summary
    /// request was refused as too long even with its oldest exchanges
    /// dropped, a step overflowed again right after a compaction, or
    /// compacting changed nothing while the session was still over.
    #[error("cannot compact: the conversation cannot be shrunk below the context window")]
    TooBigToCompact,
}

/// Where a turn's requests go: which model at what effort, on behalf of
/// which session, how many of them the turn may make, and how it keeps
/// itself inside the model's window.
#[derive(Debug, Clone, Copy)]
pub struct Route<'a> {
    pub model: &'a str,
    pub effort: Effort,
    pub session_id: &'a str,
    /// The session that started this one, for a subagent.
    pub parent_session_id: Option<&'a str>,
    pub max_steps: usize,
    /// The model's context window, when the front-end knows it; without it
    /// nothing compacts on its own.
    pub context_window: Option<u64>,
    /// The model's output limit, for the reserved buffer's default.
    pub max_output: Option<u64>,
    /// How the session compacts, from its own config.
    pub compaction: Compaction,
}

impl<'a> Route<'a> {
    /// A request on this route carrying `messages` and offering `tools`.
    pub(crate) fn request(&self, messages: &'a [Message], tools: &'a [ToolSpec]) -> Request<'a> {
        Request {
            model: self.model,
            session_id: self.session_id,
            parent_session_id: self.parent_session_id,
            effort: self.effort,
            messages,
            tools,
        }
    }
}

/// One user turn: where its requests go, what runs its tool calls, and
/// where its messages, spend and progress land. [`Turn::run`] is the agent
/// loop, and the helpers in this module's files and in compaction's
/// `turn.rs` are its methods.
pub struct Turn<'a> {
    pub provider: &'a dyn Provider,
    pub route: Route<'a>,
    pub tools: &'a [Arc<dyn Tool>],
    /// What the tool calls run with.
    pub ctx: &'a ToolContext,
    /// What waits for the model: the turn hands it over between steps, and
    /// a prompt in it pre-empts the next tool calls.
    pub inbox: &'a Inbox,
    /// Where review feedback the turn hands over is recorded; `None` for a
    /// session that records none, as a subagent.
    pub receipts: Option<Receipts<'a>>,
    /// The subagents the session started, which a compaction lists so the
    /// model keeps their ids; `None` for a session that starts none, as a
    /// subagent.
    pub subagents: Option<&'a Subagents>,
    /// The history. Everything the model and tools produce is appended to it.
    pub messages: &'a mut Vec<Message>,
    /// What the requests used, counted as they report it, so a turn that
    /// fails or is interrupted still counts what it spent.
    pub spend: &'a mut Spend,
    /// What the last finished reply reported it used, the automatic
    /// compaction's trigger: seeded from the session's own, so a resumed
    /// session compacting before its first request knows how full the
    /// window was, and written back on every exit. It is one reply's
    /// usage, not the turn's sum, whose input counts every step's whole
    /// history over again.
    pub last_usage: &'a mut Option<Usage>,
    /// Where progress goes.
    pub events: &'a mpsc::Sender<Event>,
    pub cancel: &'a CancellationToken,
}

impl Turn<'_> {
    /// Runs the turn: stream a reply, run its tool calls in parallel, feed
    /// the results back, and repeat until the model answers without tools,
    /// or with only a wakeup it set, or a move to another session it asked
    /// for, while nothing waits to wake it.
    ///
    /// Cancelling `cancel` ends the turn with [`Error::Interrupted`], leaving
    /// `messages` valid to continue from: partial text is kept, and every
    /// tool call has a result. Cancelled during its first reply, before
    /// any text and without a compaction, it ends with
    /// [`Error::Unanswered`] instead. The last reply's usage is written back
    /// whatever the outcome, so even a failed or interrupted turn leaves
    /// the session knowing how full its window was.
    pub async fn run(mut self) -> Result<(), Error> {
        // What the slot holds from here on is this turn's, never the last
        // one's read as current.
        self.ctx.context_preview.reset();
        let mut last_usage = *self.last_usage;
        let result = self.step_loop(&mut last_usage).await;
        *self.last_usage = last_usage;
        self.publish_preview(Phase::Idle, false, last_usage);
        self.ctx.context_preview.turn_ended();
        result
    }

    /// Publishes the request as it stands at a committed boundary, never a
    /// streaming fragment. Building one is O(history), so nothing is built
    /// unless a front-end subscribed or a tool asked. Instruction files are
    /// not looked at: `hand_over` delivers their changes before the next
    /// step's request, and only the idle preview shows one still pending.
    pub(crate) fn publish_preview(&self, phase: Phase, last: bool, usage: Option<Usage>) {
        if self.ctx.is_subagent || !self.ctx.context_preview.builds() {
            return;
        }
        let specs = offered_tools(self.tools, self.ctx.is_subagent, self.ctx.agent.as_ref())
            .into_iter()
            .map(|(spec, _)| spec)
            .collect::<Vec<_>>();
        let mode = if self.ctx.writable.planning() {
            nth_protocol::Mode::Plan
        } else {
            nth_protocol::Mode::Act
        };
        let preview = crate::context_preview::build(crate::context_preview::Projection {
            messages: self.messages,
            specs: &specs,
            model: self.route.model,
            effort: self.route.effort,
            mode,
            agent: self.ctx.agent.as_ref().map(|a| a.name.as_str()),
            context_window: self.route.context_window,
            max_output: self.route.max_output,
            policy: self.route.compaction,
            last_usage: usage,
            pending: self.inbox.preview(self.route.session_id),
            phase,
            last_step: last,
        });
        // A watch keeps only the newest; the tests count every boundary.
        #[cfg(test)]
        crate::context_preview::published::record(&preview);
        self.ctx.context_preview.publish(Arc::new(preview));
    }

    /// The step loop [`Turn::run`] wraps, with the usage the trigger reads.
    async fn step_loop(&mut self, last_usage: &mut Option<Usage>) -> Result<(), Error> {
        // A primary agent is offered only the tools it allows.
        let (specs, tools): (Vec<_>, Vec<_>) =
            offered_tools(self.tools, self.ctx.is_subagent, self.ctx.agent.as_ref())
                .into_iter()
                .unzip();
        // Looked up by name once per call; a spec is too costly to build for
        // every lookup.
        let by_name: HashMap<&str, &dyn Tool> = specs
            .iter()
            .zip(tools)
            .map(|(spec, tool)| (spec.name, tool))
            .collect();
        // Where this turn's messages start, so the doom-loop guard counts
        // only calls made since the user last spoke.
        let start = self.messages.len();
        let max_steps = self.route.max_steps;
        // A step is one request the model answers; compaction is
        // maintenance for the next one, so it does not use a step and the
        // last allowed step still gets its request.
        let mut step = 0;
        // One overflow per step is worth retrying under a summary; the
        // same step overflowing again will not shrink. A later step may
        // overflow afresh, as opencode's per-step recovery allows.
        let mut replayed = false;
        // Cut replies continued since the last reply that was not cut.
        let mut continued = 0;
        // A compaction rewrote the history around the prompt, so it is no
        // longer the prompt alone that a take-back would remove.
        let mut compacted = false;
        while step < max_steps {
            // A conversation that reached the usable window is compacted
            // before another request is sent — including one a resumed
            // session left over it — and one compacting cannot get under
            // the window stops the turn rather than summarizing every step.
            if self.compaction_due(*last_usage) {
                self.publish_preview(Phase::CompactionRequired, false, *last_usage);
                compacted = true;
                if !self.compact().await? {
                    return Err(Error::TooBigToCompact);
                }
                *last_usage = None;
                if self.still_over_the_window() {
                    return Err(Error::TooBigToCompact);
                }
                continue;
            }
            let last = step + 1 == max_steps;
            self.publish_preview(Phase::PendingReply, last, *last_usage);
            let Streamed { reply, cut } = match self.stream_step(last, &specs, last_usage).await {
                Ok(streamed) => streamed,
                Err(Stop::Cancelled(partial)) => {
                    // Reasoning is not an answer, as opencode has it; the
                    // calls of an unfinished reply never ran and are gone.
                    let unanswered = step == 0 && !compacted && partial.text.trim().is_empty();
                    if !partial.text.is_empty() || !partial.reasoning.is_empty() {
                        self.messages.push(Message::Assistant(partial));
                    }
                    return Err(match unanswered {
                        true => Error::Unanswered,
                        false => Error::Interrupted,
                    });
                }
                Err(Stop::Failed(error)) => {
                    // The provider refused the conversation as too long:
                    // summarize it and send the step again from the
                    // checkpoint: the summary, and the newest messages that
                    // fit as text.
                    if error.downcast_ref::<ContextOverflow>().is_some() {
                        compacted = true;
                        if replayed || !self.compact().await? {
                            return Err(Error::TooBigToCompact);
                        }
                        replayed = true;
                        *last_usage = None;
                        continue;
                    }
                    return Err(Error::Provider(error));
                }
            };
            step += 1;
            replayed = false;

            if reply.text.trim().is_empty() && reply.tool_calls.is_empty() {
                // Reasoning alone is kept, as an interrupted reply's is; an
                // assistant message with nothing in it never is.
                if !reply.reasoning.is_empty() {
                    self.messages.push(Message::Assistant(reply));
                }
                return Err(Error::EmptyReply);
            }
            let calls = reply.tool_calls.clone();
            self.messages.push(Message::Assistant(reply));
            // A reply cut at the output limit is rarely the answer the
            // model meant, so it is asked to go on, a step like any other.
            // Not on the last step, which has none left to go on in, nor
            // once cancelled, which would leave the note unanswered. What
            // waits in the inbox goes with the note, and a prompt you sent
            // takes its place, so it never waits behind a continuation.
            let go_on = !last && !self.cancel.is_cancelled();
            match cut {
                Some(cut) if go_on && continued < output_limit::MAX_CONTINUATIONS => {
                    let note = output_limit::note(cut.calls_dropped);
                    continued += 1;
                    // You spoke, so a later cut starts the count over.
                    if self.hand_over(Some(note)).await {
                        continued = 0;
                    }
                    continue;
                }
                Some(_) => {}
                None => continued = 0,
            }
            if calls.is_empty() {
                return Ok(());
            }
            self.publish_preview(Phase::PendingResults, false, *last_usage);
            // Told not to, the model called tools anyway; they don't run, and
            // every call is answered so the session stays valid.
            if last {
                let answers =
                    answer_unrun(&calls, MAX_STEPS_REACHED, self.events, self.cancel).await;
                self.messages.extend(answers);
                return Err(Error::TooManySteps(max_steps));
            }
            // The next request's `pending_reply` shows the same history, as
            // it does after a compaction.
            if self.preempt(&calls).await {
                continue;
            }
            self.check(start, &calls).await?;

            // Each call answers the cancel itself, so one that finished
            // before it keeps its result and every call started also
            // finishes.
            let (ctx, events, cancel) = (self.ctx, self.events, self.cancel);
            let answers = futures::future::join_all(calls.iter().map(|call| {
                let tool = by_name.get(call.name.as_str()).copied();
                async move {
                    let began = Instant::now();
                    let message = run_call(tool, ctx, call, events, cancel).await;
                    (call, message, began.elapsed())
                }
            }))
            .await;
            // What each call did, before the results become history.
            for (call, message, took) in &answers {
                self.spend.tool(&call.name, message, *took);
            }
            let waiting = answers.iter().all(|(call, message, _)| {
                set_wakeup(call, message) || resume::moved(call, message)
            });
            self.messages
                .extend(answers.into_iter().map(|(_, message, _)| message));
            if cancel.is_cancelled() {
                return Err(Error::Interrupted);
            }
            // A reply that only set a wakeup means the model is waiting:
            // another request would only have it wait again, step after
            // step, while the wakeup never fires. Anything that would wake
            // it keeps the turn going instead; todo ticks alone wait for
            // the next wake, as they do between turns. One that only asked
            // to move to another session is as done: the move waits for the
            // turn to end.
            if waiting && !self.inbox.wakes() {
                return Ok(());
            }
            self.hand_over(None).await;
            self.publish_preview(Phase::Ready, false, *last_usage);
        }
        Err(Error::TooManySteps(max_steps))
    }
}

/// Whether `call` set the session's wakeup: a refused one (headless, a
/// subagent, bad arguments) leaves nothing to wait for.
fn set_wakeup(call: &nth_protocol::ToolCall, result: &Message) -> bool {
    call.name == nth_protocol::tool_names::SCHEDULE_WAKEUP
        && matches!(
            result,
            Message::ToolResult {
                is_error: false,
                ..
            }
        )
}

pub(crate) fn offered_tools<'a>(
    tools: &'a [Arc<dyn Tool>],
    subagent: bool,
    agent: Option<&nth_context::Agent>,
) -> Vec<(ToolSpec, &'a dyn Tool)> {
    tools
        .iter()
        .map(|tool| (tool.spec(), tool.as_ref()))
        .filter(|(spec, _)| {
            !(subagent && nth_protocol::tool_names::CURIOS.contains(&spec.name))
                && agent.is_none_or(|agent| agent.allows(spec.name))
        })
        .collect()
}

/// The messages for the last allowed step: the history plus a prompt telling
/// the model to stop calling tools and summarize.
pub(crate) fn max_steps_messages(messages: &[Message]) -> Vec<Message> {
    let mut sent = messages.to_vec();
    sent.push(Message::Assistant(AssistantMessage {
        text: MAX_STEPS_PROMPT.to_string(),
        ..AssistantMessage::default()
    }));
    sent
}

/// Answers every call of the last reply that has no result yet as
/// interrupted, as the loop does when a turn is cancelled, for a turn that
/// was dropped instead: a call left unanswered would make the next request
/// invalid.
pub(crate) fn settle_unanswered(messages: &mut Vec<Message>) {
    let Some(at) = messages
        .iter()
        .rposition(|message| matches!(message, Message::Assistant(_)))
    else {
        return;
    };
    let Message::Assistant(reply) = &messages[at] else {
        return;
    };
    let answered: Vec<&str> = messages[at + 1..]
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    let unanswered: Vec<Message> = reply
        .tool_calls
        .iter()
        .filter(|call| !answered.contains(&call.id.as_str()))
        .map(|call| Message::tool_failed(call.id.clone(), nth_protocol::INTERRUPTED))
        .collect();
    messages.extend(unanswered);
}

/// Sends `event`, waiting for room on the channel until `cancel` fires: a
/// front-end that stopped reading must not keep a turn from answering its
/// cancel. Once cancelled the event still goes if there is room, so a
/// front-end that keeps up sees every started call end.
pub(crate) async fn emit(events: &mpsc::Sender<Event>, cancel: &CancellationToken, event: Event) {
    // No listener is fine: the turn still completes and lands in `messages`.
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = events.try_send(event);
        }
        permit = events.reserve() => {
            if let Ok(permit) = permit {
                permit.send(event);
            }
        }
    }
}
