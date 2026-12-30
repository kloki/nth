//! The task tool: starts a subagent on a prompt, or continues one by its
//! `task_id`. With a front-end the call returns at once and the answer
//! comes back as a notice; headless it waits and returns the answer.

use std::{sync::Arc, time::Duration};

use futures::{FutureExt, future::BoxFuture};
use nth_protocol::{Provider, Tool, ToolContext, ToolResult, ToolSpec};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{
    Done, Job, PLANNING, SubagentId, Subagents, TaskNotice, TaskOutcome,
    spawn::{Spawner, find_agent, validate_name},
};
use crate::{Error, Inbox, work::ORCHESTRATOR_TOOLS};

/// Tools a subagent never gets: another task would nest without end, the
/// work plan is its parent's to run, and the rest need the front-end,
/// which belongs to the parent.
pub(super) const WITHHELD: [&str; 17] = [
    nth_protocol::tool_names::SCHEDULE_WAKEUP,
    nth_protocol::tool_names::RESUME_SESSION,
    "curio_publish",
    "curio_read",
    "curio_reply",
    "task",
    "task_stop",
    "question",
    "panel",
    "show_user",
    "monitor",
    "monitor_input",
    "monitor_stop",
    ORCHESTRATOR_TOOLS[0],
    ORCHESTRATOR_TOOLS[1],
    ORCHESTRATOR_TOOLS[2],
    ORCHESTRATOR_TOOLS[3],
];

/// Tools a subagent gets only when its agent's own tool list names them:
/// the worktree tools, for an agent such as the experimenter that works in
/// a worktree of its own. Each turn moves only its own session, so its
/// parent stays where it is.
pub(super) const OPT_IN: [&str; 2] = ["enter_worktree", "exit_worktree"];

pub struct Task {
    spawner: Spawner,
    /// Where an answer waits for the model: the front-end's, or none
    /// headless, when the call waits for the answer itself.
    inbox: Inbox,
}

/// What one task may spend before it fails: a child works on one
/// delegated question, and a parent waiting on it should hear back.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Steps a subagent's turn may take.
    pub max_steps: usize,
    /// How long a turn the model started may run; `None` leaves it to its
    /// steps.
    pub timeout: Option<Duration>,
    /// How long it may say nothing before the model hears it stalled;
    /// `None` never.
    pub stall: Option<Duration>,
}

#[derive(Deserialize)]
struct Args {
    name: Option<String>,
    description: String,
    prompt: String,
    subagent_type: String,
    task_id: Option<TaskIdArg>,
}

/// Models send the id back as they read it, a number or a string.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum TaskIdArg {
    Number(SubagentId),
    Text(String),
}

impl TaskIdArg {
    pub(crate) fn parse(&self) -> Result<SubagentId, String> {
        match self {
            TaskIdArg::Number(id) => Ok(*id),
            TaskIdArg::Text(text) => text
                .trim()
                .parse()
                .map_err(|_| format!("task_id {text:?} is not a number")),
        }
    }
}

impl Task {
    /// `inbox` must be the one the front-end empties, or answers go to
    /// no model.
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: Vec<Arc<dyn Tool>>,
        subagents: Subagents,
        inbox: Inbox,
        limits: Limits,
    ) -> Self {
        Self {
            spawner: Spawner::new(provider, tools, subagents, limits),
            inbox,
        }
    }
}

impl Tool for Task {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "task",
            description: include_str!("task.md").into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "description": { "type": "string", "description": "A short (3-5 words) description of the task" },
                    "prompt": { "type": "string", "description": "The task for the agent to perform" },
                    "subagent_type": { "type": "string", "description": "The type of specialized agent to use for this task" },
                    "name": { "type": "string", "description": "Instance name; required on fresh spawn, optional on continuation." },
                    "task_id": { "type": "integer", "description": "Send a follow-up to an existing subagent, running or done (a running one takes it after its current prompt); omit to start a new one." }
                },
                "required": ["description", "prompt", "subagent_type"]
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: serde_json::Value,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolResult> {
        async move {
            let args: Args = nth_protocol::parse_args(args)?;
            if ctx.child.own.llm.model.is_empty() {
                return Err("this session has no model to run a subagent on".into());
            }
            let agent = find_agent(ctx, &args.subagent_type)?;
            let subagents = self.spawner.subagents();
            let limits = self.spawner.limits();
            let planning = ctx.writable.planning();
            if let Some(name) = &args.name {
                validate_name(name)?;
            }
            if args.task_id.is_none() && args.name.is_none() {
                return Err("name is required for a fresh subagent".into());
            }
            let (id, started) = match &args.task_id {
                Some(id) => {
                    let id = id.parse()?;
                    match subagents.describe(id) {
                        None => {
                            return Err(format!(
                                "no subagent with task_id {id}; leave task_id out to start a new one"
                            ));
                        }
                        Some((other, _)) if other != agent.name => {
                            return Err(format!(
                                "subagent {id} is @{other}, not @{}; leave task_id out to start a new one",
                                agent.name
                            ));
                        }
                        Some(_) => {}
                    }
                    if let Some(name) = &args.name && subagents.name(id).as_deref() != Some(name.as_str()) { return Err(format!("subagent {id} has a different name; omit name or use its original name")); }
                    self.spawner.read_only(id, planning)?;
                    (id, false)
                }
                None => (
                    self.spawner.spawn(
                        subagents.reserve(),
                        agent,
                        args.name.as_deref().ok_or("name is required for a fresh subagent")?,
                        &args.description,
                        ctx,
                        Vec::new(),
                    ),
                    true,
                ),
            };
            let name = subagents.name(id).ok_or_else(|| format!("subagent {id} has ended"))?;
            let text = match planning {
                true => format!("{}\n\n{PLANNING}", args.prompt),
                false => args.prompt,
            };
            let cancel = CancellationToken::new();
            // With an inbox the answer wakes the model as a notice. Headless
            // there is none, so the call waits for it.
            if self.inbox.reaches_model() {
                let job = Job {
                    text,
                    cancel,
                    done: Done::Notify(self.inbox.clone()),
                    timeout: limits.timeout,
                    stall: limits.stall,
                };
                // Read before the prompt goes, which the actor may start at
                // once: a follow-up to a running subagent waits its turn.
                let busy = !started && subagents.is_running(id);
                if !subagents.prompt(id, job) {
                    return Err(format!("subagent {id} has ended; leave task_id out to start a new one"));
                }
                let verb = match (started, busy) {
                    (true, _) => format!("Started subagent {id} ({name}, @{}, \"{}\")", agent.name, args.description),
                    (false, true) => format!("Queued the prompt for subagent {id} ({name}, @{}); it runs once its current prompt is done", agent.name),
                    (false, false) => format!("Sent the prompt to subagent {id} ({name}, @{})", agent.name),
                };
                return Ok(format!(
                    "{verb}. Its answer reaches you as a notice when it is done; carry on with other work or answer meanwhile. Send it follow-ups with task_id {id}."
                ));
            }
            let (reply, waiting) = oneshot::channel();
            // Dropped with this future when the parent's turn is cancelled,
            // which stops the subagent too rather than leave it running for
            // nobody.
            let _guard = cancel.clone().drop_guard();
            let job = Job {
                text,
                cancel,
                done: Done::Reply(reply),
                timeout: limits.timeout,
                // Nothing would wake the parent for a stall: it waits here.
                stall: None,
            };
            if !subagents.prompt(id, job) {
                return Err(format!("subagent {id} has ended; leave task_id out to start a new one"));
            }
            match waiting.await {
                Ok(Ok(text)) => Ok(TaskNotice {
                    id,
                    name,
                    agent: agent.name.clone(),
                    description: subagents.describe(id).map(|(_, description)| description).unwrap_or(args.description),
                    outcome: TaskOutcome::Completed(text),
                }
                .render()),
                Ok(Err(Error::Interrupted)) => Err("Task cancelled".into()),
                Ok(Err(e)) => Err(format!("Subagent failed (task_id: {id}): {e}")),
                Err(_) => Err(format!("Subagent ended unexpectedly (task_id: {id})")),
            }
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use nth_context::{Context, Paths};
    use nth_protocol::{Llm, StreamEvent, ToolSpec, Writable};
    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        agent_loop::tests::{Reply, Scripted},
        subagent::{State, SubagentEvent, tests::says},
    };

    /// Ten steps and no clock, as the tests here need.
    const LIMITS: Limits = Limits {
        max_steps: 10,
        timeout: None,
        stall: None,
    };

    /// A tool that is only a name.
    struct Named(&'static str);

    impl Tool for Named {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0,
                description: String::new(),
                parameters: json!({}),
            }
        }

        fn call<'a>(
            &'a self,
            _: serde_json::Value,
            _: &'a ToolContext,
        ) -> BoxFuture<'a, ToolResult> {
            async { Ok(String::new()) }.boxed()
        }
    }

    fn named(names: &[&'static str]) -> Vec<Arc<dyn Tool>> {
        names
            .iter()
            .map(|n| Arc::new(Named(n)) as Arc<dyn Tool>)
            .collect()
    }

    fn context() -> Arc<Context> {
        Arc::new(Context::discover(
            std::path::Path::new("/nowhere"),
            &Paths::default(),
        ))
    }

    fn ctx() -> ToolContext {
        ToolContext {
            context: context(),
            child: nth_protocol::ChildLlm {
                own: nth_protocol::ModelSettings::bare(Llm {
                    model: "glm-5.3".into(),
                    ..Llm::default()
                }),
                ..nth_protocol::ChildLlm::default()
            },
            ..ToolContext::new("/repo".into())
        }
    }

    /// A task tool whose answers wait in `inbox`.
    fn task(replies: Vec<Vec<StreamEvent>>, subagents: Subagents, inbox: Inbox) -> Task {
        Task::new(
            Arc::new(Scripted::new(replies)),
            named(&["read", "write"]),
            subagents,
            inbox,
            LIMITS,
        )
    }

    fn names(tools: &[Arc<dyn Tool>]) -> Vec<&'static str> {
        tools.iter().map(|t| t.spec().name).collect()
    }

    #[test]
    fn a_subagent_gets_its_share_of_the_tools() {
        let all = [
            "curio_read",
            "curio_publish",
            "curio_reply",
            "read",
            "write",
            "edit",
            "apply_patch",
            "grep",
            "task",
            "task_stop",
            "resume_session",
            "question",
            "panel",
            "monitor",
            "monitor_input",
            "monitor_stop",
            "work_item",
            "work_status",
            "enter_worktree",
        ];
        let task = Task::new(
            Arc::new(Scripted::new(vec![])),
            named(&all),
            Subagents::default(),
            Inbox::default(),
            LIMITS,
        );
        let agents = context();
        let general = agents.agents.get("general").unwrap();
        let explore = agents.agents.get("explore").unwrap();

        assert_eq!(
            names(&task.spawner.tools_for(general, &Writable::Any)),
            ["read", "write", "edit", "apply_patch", "grep"]
        );
        assert_eq!(
            names(
                &task
                    .spawner
                    .tools_for(general, &Writable::plan("/repo/.nth/plans/x.md".into()))
            ),
            ["read", "grep"],
            "a planning parent's child may not write"
        );
        assert_eq!(
            names(&task.spawner.tools_for(explore, &Writable::Any)),
            ["read", "grep"]
        );
        let experimenter = agents.agents.get("experimenter").unwrap();
        assert_eq!(
            names(&task.spawner.tools_for(experimenter, &Writable::Any)),
            [
                "read",
                "write",
                "edit",
                "apply_patch",
                "grep",
                "enter_worktree"
            ],
            "only an agent naming the worktree tools gets them"
        );
    }

    #[tokio::test]
    async fn headless_it_waits_and_returns_the_answer_as_a_task_element() {
        let subagents = Subagents::default();
        let task = task(
            vec![
                says("Tabs open in content.rs."),
                says("And close there too."),
            ],
            subagents.clone(),
            Inbox::default(),
        );
        let args = json!({ "description": "find tabs", "prompt": "where?", "subagent_type": "explore", "name": "scout" });

        let result = task.call(args, &ctx()).await.unwrap();

        assert_eq!(
            result,
            "<task id=\"1\" name=\"scout\" agent=\"explore\" description=\"find tabs\" state=\"completed\">\n\
             <task_result>\nTabs open in content.rs.\n</task_result>\n</task>"
        );
        let again = json!({ "description": "find tabs", "prompt": "and closing?", "subagent_type": "explore", "name": "scout", "task_id": "1" });
        let result = task.call(again, &ctx()).await.unwrap();
        assert!(
            result.starts_with("<task id=\"1\" "),
            "the same subagent: {result}"
        );
        assert!(result.contains("And close there too."), "{result}");
        assert_eq!(subagents.ids(), [1]);
    }

    #[tokio::test]
    async fn names_are_required_validated_and_stable_on_continuation() {
        let subagents = Subagents::default();
        let task = task(
            vec![says("one"), says("two")],
            subagents.clone(),
            Inbox::default(),
        );
        let base = json!({"description":"first", "prompt":"go", "subagent_type":"explore"});
        assert!(
            task.call(base.clone(), &ctx())
                .await
                .unwrap_err()
                .contains("name is required")
        );
        for name in ["", " scout", "bad\nname"] {
            let mut args = base.clone();
            args["name"] = json!(name);
            assert!(task.call(args, &ctx()).await.is_err());
        }
        let mut args = base.clone();
        args["name"] = json!("Scout");
        task.call(args, &ctx()).await.unwrap();
        assert_eq!(subagents.name(1).as_deref(), Some("Scout"));
        let mut again = base;
        again["task_id"] = json!(1);
        again["name"] = json!("Other");
        assert!(
            task.call(again.clone(), &ctx())
                .await
                .unwrap_err()
                .contains("different name")
        );
        again.as_object_mut().unwrap().remove("name");
        let result = task.call(again, &ctx()).await.unwrap();
        assert!(result.contains("name=\"Scout\""));
    }

    #[tokio::test]
    async fn a_subagent_works_in_the_directories_added_to_its_parent() {
        let provider = Arc::new(Scripted::new(vec![says("done")]));
        let task = Task::new(
            provider.clone(),
            Vec::new(),
            Subagents::default(),
            Inbox::default(),
            LIMITS,
        );
        let ctx = ToolContext {
            extra_dirs: vec!["/elsewhere".into()],
            ..ctx()
        };
        let args = json!({ "description": "d", "prompt": "p", "subagent_type": "explore", "name": "scout" });

        task.call(args, &ctx).await.unwrap();

        let systems = provider.systems.lock().expect("not poisoned");
        assert!(systems[0].contains("  - /elsewhere\n"), "{}", systems[0]);
    }

    #[tokio::test]
    async fn headless_a_task_past_its_budget_fails_and_says_so() {
        let task = Task::new(
            Arc::new(Scripted::stalled()),
            Vec::new(),
            Subagents::default(),
            Inbox::default(),
            Limits {
                timeout: Some(Duration::from_millis(20)),
                ..LIMITS
            },
        );
        let args = json!({ "description": "d", "prompt": "p", "subagent_type": "explore", "name": "scout" });

        assert_eq!(
            task.call(args, &ctx()).await.unwrap_err(),
            "Subagent failed (task_id: 1): no answer after 20ms; its task_id continues it"
        );
    }

    #[tokio::test]
    async fn unknown_agents_ids_and_a_missing_model_are_errors() {
        let task = task(vec![], Subagents::default(), Inbox::default());

        let unknown = json!({ "description": "d", "prompt": "p", "subagent_type": "nobody" });
        assert_eq!(
            task.call(unknown, &ctx()).await.unwrap_err(),
            "Agent \"nobody\" not found. Available agents: clerk, experimenter, explore, general, historian, review"
        );
        let stale = json!({ "description": "d", "prompt": "p", "subagent_type": "explore", "name": "scout", "task_id": 7 });
        assert_eq!(
            task.call(stale, &ctx()).await.unwrap_err(),
            "no subagent with task_id 7; leave task_id out to start a new one"
        );
        let fine = json!({ "description": "d", "prompt": "p", "subagent_type": "explore", "name": "scout" });
        assert_eq!(
            task.call(fine, &ToolContext::new("/repo".into()))
                .await
                .unwrap_err(),
            "this session has no model to run a subagent on"
        );
    }

    #[tokio::test]
    async fn with_an_inbox_it_returns_at_once_and_the_answer_becomes_a_notice() {
        let (tx, mut rx) = mpsc::channel(64);
        let subagents = Subagents::new(tx);
        let inbox = Inbox::new();
        let task = task(vec![says("found")], subagents, inbox.clone());
        let ctx = ctx();
        let args = json!({ "description": "find tabs", "prompt": "where?", "subagent_type": "explore", "name": "scout" });

        let result = task.call(args, &ctx).await.unwrap();

        assert_eq!(
            result,
            "Started subagent 1 (scout, @explore, \"find tabs\"). Its answer reaches you as a notice when it is done; \
             carry on with other work or answer meanwhile. Send it follow-ups with task_id 1."
        );
        while let Some(event) = rx.recv().await {
            if matches!(event, SubagentEvent::TurnEnded { .. }) {
                break;
            }
        }
        assert!(inbox.has_notices());
        assert!(
            inbox
                .take_notices()
                .unwrap()
                .contains("<task_result>\nfound\n</task_result>")
        );
    }

    #[tokio::test]
    async fn a_follow_up_to_a_running_subagent_says_it_waits_its_turn() {
        let (tx, _rx) = mpsc::channel(64);
        let subagents = Subagents::new(tx);
        let task = Task::new(
            Arc::new(Scripted::script(vec![
                Reply::Hangs(Vec::new()),
                Reply::Events(says("two")),
            ])),
            named(&["read"]),
            subagents.clone(),
            Inbox::new(),
            LIMITS,
        );
        let start = json!({ "description": "d", "prompt": "one", "subagent_type": "explore", "name": "scout" });
        let again = json!({ "description": "d", "prompt": "two", "subagent_type": "explore", "task_id": 1 });

        task.call(start, &ctx()).await.unwrap();
        let mut status = subagents.status(1).expect("spawned");
        status
            .wait_for(|s| s.state == Some(State::Running))
            .await
            .expect("runs");
        let result = task.call(again, &ctx()).await.unwrap();

        assert_eq!(
            result,
            "Queued the prompt for subagent 1 (scout, @explore); it runs once its current prompt is done. \
             Its answer reaches you as a notice when it is done; carry on with other work or answer meanwhile. \
             Send it follow-ups with task_id 1."
        );
    }

    #[test]
    fn the_spec_offers_follow_ups_and_discourages_only_proactive_checks() {
        let spec = task(Vec::new(), Subagents::default(), Inbox::default()).spec();

        assert!(
            spec.description
                .contains("proactively check on its progress")
        );
        assert!(!spec.description.contains("final and only message"));
        assert!(
            !spec
                .parameters
                .to_string()
                .contains("resume a previous task")
        );
    }

    #[tokio::test]
    async fn a_planning_parent_continues_no_writer_and_no_other_agent() {
        let subagents = Subagents::default();
        let task = task(
            vec![says("one"), says("two"), says("three")],
            subagents.clone(),
            Inbox::default(),
        );
        let start = |agent: &str| json!({ "description": "d", "prompt": "p", "subagent_type": agent, "name": "scout" });
        let again = |agent: &str| json!({ "description": "d", "prompt": "p", "subagent_type": agent, "task_id": 1 });
        let planning = ToolContext {
            writable: Writable::plan("/repo/.nth/plans/x.md".into()),
            ..ctx()
        };

        task.call(start("general"), &ctx()).await.unwrap();

        assert_eq!(
            task.call(again("explore"), &ctx()).await.unwrap_err(),
            "subagent 1 is @general, not @explore; leave task_id out to start a new one"
        );
        assert_eq!(
            task.call(again("general"), &planning).await.unwrap_err(),
            "subagent 1 can change files, which is not allowed while planning; leave task_id out to start a read-only one"
        );
        task.call(start("general"), &planning).await.unwrap();
        assert!(!subagents.writes(2), "started while planning");
        let reused = json!({ "description": "d", "prompt": "p", "subagent_type": "general", "name": "scout", "task_id": 2 });
        assert!(task.call(reused, &planning).await.is_ok());
    }
}
