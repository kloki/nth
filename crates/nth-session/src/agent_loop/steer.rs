//! What you send while a turn works reaches the model at its next step:
//! a prompt sent while the reply streamed pre-empts the reply's tool
//! calls, and what monitors said and you sent while the tools ran
//! follows their results, after any instruction file that changed.

use nth_protocol::{Event, INTERRUPTED, Message, ToolCall, ToolContext};

use super::{Turn, answer_unrun, emit};
use crate::inbox::instructions_notice;

/// Appended to a prompt that pre-empted a reply's tool calls, so the model
/// knows why they did not run and may run them itself. Appended, never
/// alone, so the transcript shows only what you typed.
const INTERRUPTED_REMINDER: &str = "\n\n<system-reminder>\nThe user interrupted before the tool calls above ran; they were skipped and their results are placeholders. Run any you still need yourself.\n</system-reminder>";

impl Turn<'_> {
    /// When a prompt waits, answers every one of `calls` as interrupted
    /// without running it, and gives the model the prompt: `true` means the
    /// turn goes on with it rather than with the calls.
    pub(super) async fn preempt(&mut self, calls: &[ToolCall]) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        let Some(prompts) = self.inbox.take_prompts() else {
            return false;
        };
        let answers = answer_unrun(calls, INTERRUPTED, self.events, self.cancel).await;
        self.messages.extend(answers);
        // The reminder hidden from the transcript, as the mention is.
        let text = steered(&prompts, self.ctx) + INTERRUPTED_REMINDER;
        self.messages.push(Message::User(text));
        emit(self.events, self.cancel, Event::Notice(prompts)).await;
        true
    }

    /// What monitors said and you sent while the tools ran, so a model busy
    /// on a long turn hears it at its next step rather than when the turn
    /// ends: the notices first, so the transcript reads them back, then the
    /// prompts, as a turn's own prompt follows its notices.
    ///
    /// `continuation`, the note asking the model to go on after a reply cut
    /// at the output limit, follows the notices in the same message, so
    /// the history never holds two user messages in a row. A prompt that
    /// waits takes its place: what you typed supersedes going on with the
    /// old work. `true` when a prompt was handed over.
    pub(super) async fn hand_over(&mut self, continuation: Option<&str>) -> bool {
        let loaded = self
            .ctx
            .instructions
            .lock()
            .expect("loaded instructions lock poisoned")
            .clone();
        let changed = instructions_notice(&self.ctx.watch.changes(loaded).await);
        // Cancelled while the files were looked at: no step follows to
        // answer a note or a prompt, so the inbox keeps what waits for the
        // next turn. A change already read is the watch's only copy, so it
        // still goes in, alone, and the next prompt joins its message.
        if self.cancel.is_cancelled() {
            if let Some(changed) = changed {
                self.messages.push(Message::User(changed.clone()));
                emit(self.events, self.cancel, Event::Notice(changed)).await;
            }
            return false;
        }
        let curios = self.take_curios();
        let notices = [changed, curios, self.inbox.take_notices()]
            .into_iter()
            .flatten();
        let notices = Some(notices.collect::<Vec<_>>().join("\n")).filter(|n| !n.is_empty());
        let prompts = self.inbox.take_prompts();
        let prompted = prompts.is_some();
        // You said something since the calls before this step were made,
        // and a move they asked for would leave it behind.
        if prompted {
            self.ctx.mover.take();
        }
        let continuation = continuation.filter(|_| !prompted).map(str::to_string);
        let shown = [notices.clone(), prompts.clone(), continuation.clone()];
        let shown = shown.into_iter().flatten().collect::<Vec<_>>().join("\n");
        let sent = [
            notices,
            prompts.map(|prompts| steered(&prompts, self.ctx)),
            continuation,
        ];
        let sent = sent.into_iter().flatten().collect::<Vec<_>>().join("\n");
        if !sent.is_empty() {
            self.messages.push(Message::User(sent));
            emit(self.events, self.cancel, Event::Notice(shown)).await;
        }
        prompted
    }

    /// The review feedback sent while the tools ran, recorded, as notices
    /// for [`Self::hand_over`] to put in its message.
    fn take_curios(&mut self) -> Option<String> {
        if self.cancel.is_cancelled() {
            return None;
        }
        let notices = self.inbox.take_curios(&self.ctx.session);
        let notices = notices
            .into_iter()
            .filter(|notice| {
                self.receipts
                    .as_mut()
                    .is_some_and(|receipts| receipts.record(notice))
            })
            .map(|notice| notice.render())
            .collect::<Vec<_>>();
        (!notices.is_empty()).then(|| notices.join("\n"))
    }
}

/// Prompts sent mid-turn as `Session::prompt` would send them: the agents
/// they mention told of. What the transcript shows is `prompts` alone.
fn steered(prompts: &str, ctx: &ToolContext) -> String {
    let mention = crate::subagent::resolve(prompts, &ctx.context.agents, &ctx.cwd);
    format!("{prompts}{}", mention.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::{FutureExt, future::BoxFuture};
    use nth_protocol::{
        AssistantMessage, Event, Message, StreamEvent, Tool, ToolContext, ToolResult, ToolSpec,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        Inbox,
        agent_loop::{Turn, tests::*},
    };

    /// A cancel that lands while `hand_over` looks at the instruction files
    /// is read after that await; with no files watched the await is
    /// immediate, so a token cancelled up front stands in for one that
    /// fires inside it, which no test can time.
    #[tokio::test]
    async fn a_cancelled_hand_over_takes_nothing_from_the_inbox() {
        let provider = Scripted::new(Vec::new());
        let ctx = ToolContext::new(".".into());
        let inbox = Inbox::new();
        inbox.post_prompt("do the other thing".into());
        inbox.monitor_line(1, "ci", std::path::Path::new("/l/1.log"), "failed".into());
        let (tx, mut rx) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut messages = vec![Message::User("go".into())];

        let mut last_usage = None;
        let prompted = Turn {
            provider: &provider,
            route: ROUTE,
            tools: &[],
            ctx: &ctx,
            inbox: &inbox,
            receipts: None,
            subagents: None,
            messages: &mut messages,
            spend: &mut spend(),
            last_usage: &mut last_usage,
            events: &tx,
            cancel: &cancel,
        }
        .hand_over(Some("go on"))
        .await;

        assert!(!prompted);
        assert_eq!(
            messages,
            [Message::User("go".into())],
            "no note or prompt that no step would answer"
        );
        assert!(rx.try_recv().is_err(), "nothing shown");
        assert_eq!(inbox.take_prompts().as_deref(), Some("do the other thing"));
        assert!(inbox.take_notices().is_some(), "the notice waits too");
    }

    /// Starts a monitor that says one line straight away, which the
    /// front-end puts in the inbox while the tools still run.
    struct Watch(Inbox);

    impl Tool for Watch {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "watch",
                description: String::new(),
                parameters: serde_json::json!({}),
            }
        }

        fn call<'a>(
            &'a self,
            _: serde_json::Value,
            _: &'a ToolContext,
        ) -> BoxFuture<'a, ToolResult> {
            async move {
                let log = std::path::Path::new("/logs/1.log");
                self.0.monitor_line(1, "ci", log, "build failed".into());
                Ok("started".into())
            }
            .boxed()
        }
    }

    #[tokio::test]
    async fn monitor_notices_reach_the_model_at_its_next_step() {
        let provider = Scripted::new(vec![
            vec![StreamEvent::ToolCall(call("1", "watch", ""))],
            vec![StreamEvent::TextDelta("on it".into())],
        ]);
        let inbox = Inbox::new();
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Watch(inbox.clone()))];
        let ctx = ToolContext::new(".".into());
        let (tx, mut rx) = mpsc::channel(16);
        let mut messages = vec![Message::User("go".into())];

        let mut last_usage = None;
        Turn {
            provider: &provider,
            route: ROUTE,
            tools: &tools,
            ctx: &ctx,
            inbox: &inbox,
            receipts: None,
            subagents: None,
            messages: &mut messages,
            spend: &mut spend(),
            last_usage: &mut last_usage,
            events: &tx,
            cancel: &CancellationToken::new(),
        }
        .run()
        .await
        .expect("turn completes");

        let notice =
            "<monitor id=\"1\" description=\"ci\" log=\"/logs/1.log\">\nbuild failed\n</monitor>";
        assert_eq!(
            messages[3],
            Message::User(notice.into()),
            "after the result"
        );
        assert!(matches!(messages[4], Message::Assistant(_)));
        drop(tx);
        let mut shown = false;
        while let Some(event) = rx.recv().await {
            shown |= event == Event::Notice(notice.into());
        }
        assert!(shown);
    }

    /// Sends a review and a prompt while it runs, as the front-end would.
    struct Review(Inbox);

    impl Tool for Review {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "review",
                description: String::new(),
                parameters: serde_json::json!({}),
            }
        }

        fn call<'a>(
            &'a self,
            _: serde_json::Value,
            ctx: &'a ToolContext,
        ) -> BoxFuture<'a, ToolResult> {
            async move {
                self.0.post_curio(crate::curios::CurioNotice {
                    batch: nth_curios::Batch {
                        id: "batch".into(),
                        session_id: ctx.session.clone(),
                        curio_id: "curio".into(),
                        revision: 1,
                        messages: vec![],
                        recorded: false,
                    },
                });
                self.0.post_prompt("and the title".into());
                Ok("reviewed".into())
            }
            .boxed()
        }
    }

    #[tokio::test]
    async fn feedback_sent_while_tools_run_goes_in_the_one_message_after_them() {
        let provider = Scripted::new(vec![
            vec![StreamEvent::ToolCall(call("1", "review", ""))],
            vec![StreamEvent::TextDelta("on it".into())],
        ]);
        let inbox = Inbox::new();
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Review(inbox.clone()))];
        let mut recorded = std::collections::BTreeSet::new();
        let ctx = ToolContext {
            session: "s1".into(),
            ..ToolContext::new(".".into())
        };
        let (tx, _rx) = mpsc::channel(16);
        let mut messages = vec![Message::User("go".into())];

        let mut last_usage = None;
        Turn {
            provider: &provider,
            route: ROUTE,
            tools: &tools,
            ctx: &ctx,
            inbox: &inbox,
            receipts: Some(crate::curios::Receipts::new("s1", &mut recorded)),
            subagents: None,
            messages: &mut messages,
            spend: &mut spend(),
            last_usage: &mut last_usage,
            events: &tx,
            cancel: &CancellationToken::new(),
        }
        .run()
        .await
        .expect("turn completes");
        assert!(recorded.contains("batch"));

        let Message::User(text) = &messages[3] else {
            panic!("{:#?}", messages[3]);
        };
        let (notices, rest) = crate::inbox::split_notices(text);
        assert_eq!(notices.len(), 1);
        assert_eq!(rest, "and the title");
        assert!(matches!(messages[4], Message::Assistant(_)));
    }

    #[tokio::test]
    async fn a_prompt_preempts_the_replys_tool_calls() {
        let provider = Scripted::new(vec![
            vec![StreamEvent::ToolCall(call("1", "echo", r#"{"say":"hi"}"#))],
            vec![StreamEvent::TextDelta("changed plans".into())],
        ]);
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Echo)];
        let inbox = Inbox::new();
        let ctx = ToolContext::new(".".into());
        let (tx, mut rx) = mpsc::channel(16);
        let mut messages = vec![Message::User("go".into())];
        assert!(inbox.post_prompt("never mind, just wave".into()));

        let mut last_usage = None;
        Turn {
            provider: &provider,
            route: ROUTE,
            tools: &tools,
            ctx: &ctx,
            inbox: &inbox,
            receipts: None,
            subagents: None,
            messages: &mut messages,
            spend: &mut spend(),
            last_usage: &mut last_usage,
            events: &tx,
            cancel: &CancellationToken::new(),
        }
        .run()
        .await
        .expect("turn completes");

        assert_eq!(
            messages[1..],
            [
                Message::Assistant(AssistantMessage {
                    tool_calls: vec![call("1", "echo", r#"{"say":"hi"}"#)],
                    ..AssistantMessage::default()
                }),
                Message::tool_failed("1", INTERRUPTED),
                Message::User(format!("never mind, just wave{INTERRUPTED_REMINDER}")),
                Message::Assistant(AssistantMessage {
                    text: "changed plans".into(),
                    ..AssistantMessage::default()
                }),
            ],
            "the call is answered as interrupted and the model hears the prompt"
        );
        assert_eq!(
            *provider.routes.lock().expect("not poisoned"),
            vec![("glm-5.3".to_string(), "s1".to_string()); 2]
        );
        // What a front-end sees live: the call start and fail as an Esc'd
        // one does, then the prompt as it reached the model.
        drop(tx);
        let interrupted = Err::<String, String>(INTERRUPTED.to_string());
        let mut seen = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                Event::ToolStarted(c) => seen.push(format!("started {}", c.id)),
                Event::ToolFinished { call, result } => {
                    seen.push(format!("finished {} {result:?}", call.id))
                }
                Event::Notice(text) => seen.push(format!("notice {text}")),
                _ => {}
            }
        }
        assert_eq!(
            seen,
            [
                "started 1".to_string(),
                format!("finished 1 {interrupted:?}"),
                "notice never mind, just wave".to_string(),
            ]
        );
    }

    /// Posts a prompt from inside the tool, as you would while it runs.
    struct Shout(&'static str, Inbox);

    impl Tool for Shout {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "shout",
                description: String::new(),
                parameters: serde_json::json!({}),
            }
        }

        fn call<'a>(
            &'a self,
            _: serde_json::Value,
            _: &'a ToolContext,
        ) -> BoxFuture<'a, ToolResult> {
            async move {
                self.1.post_prompt(self.0.into());
                Ok("done".into())
            }
            .boxed()
        }
    }

    #[tokio::test]
    async fn wakeup_survives_what_is_handed_over_mid_turn() {
        use std::time::Duration;

        let wakeup = nth_protocol::Wakeup::new();
        let ctx = ToolContext {
            wakeup: wakeup.clone(),
            ..ToolContext::new(".".into())
        };
        let inbox = Inbox::new();
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Echo)];
        wakeup.schedule(Duration::from_secs(60)).unwrap();
        let provider = Scripted::new(vec![
            vec![StreamEvent::ToolCall(call("1", "echo", r#"{"say":"hi"}"#))],
            vec![StreamEvent::TextDelta("done".into())],
        ]);
        let mut messages = vec![Message::User("go".into())];
        turn_with(&provider, &tools, &ctx, &inbox, &mut messages)
            .await
            .0
            .expect("turn completes");
        assert!(wakeup.subscribe().unwrap().borrow().is_some());

        let provider = Scripted::new(vec![
            vec![StreamEvent::ToolCall(call("2", "shout", ""))],
            vec![StreamEvent::TextDelta("done".into())],
        ]);
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Shout("news", inbox.clone()))];
        turn_with(&provider, &tools, &ctx, &inbox, &mut messages)
            .await
            .0
            .expect("turn completes");
        // The model was awake to read it; only the next turn cancels it.
        assert!(wakeup.subscribe().unwrap().borrow().is_some());
    }

    #[tokio::test]
    async fn a_prompt_sent_while_tools_run_follows_their_results() {
        let provider = Scripted::new(vec![
            vec![StreamEvent::ToolCall(call("1", "shout", ""))],
            vec![StreamEvent::TextDelta("ok".into())],
        ]);
        let inbox = Inbox::new();
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Shout("meanwhile", inbox.clone()))];
        let ctx = ToolContext::new(".".into());
        let mut messages = vec![Message::User("go".into())];

        turn_with(&provider, &tools, &ctx, &inbox, &mut messages)
            .await
            .0
            .expect("turn completes");

        assert_eq!(
            messages[3],
            Message::User("meanwhile".into()),
            "plain, through the notices: the calls above it ran"
        );
    }

    #[tokio::test]
    async fn a_prompt_sent_while_tools_run_resolves_the_agents_it_mentions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let context = nth_context::Context::discover(dir.path(), &nth_context::Paths::default());
        let provider = Scripted::new(vec![
            vec![StreamEvent::ToolCall(call("1", "shout", ""))],
            vec![StreamEvent::TextDelta("ok".into())],
        ]);
        let inbox = Inbox::new();
        let tools: Vec<Arc<dyn Tool>> =
            vec![Arc::new(Shout("@explore find the tabs", inbox.clone()))];
        let ctx = ToolContext {
            context: std::sync::Arc::new(context),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        let (tx, mut rx) = mpsc::channel(16);
        let mut messages = vec![Message::User("go".into())];

        let mut last_usage = None;
        Turn {
            provider: &provider,
            route: ROUTE,
            tools: &tools,
            ctx: &ctx,
            inbox: &inbox,
            receipts: None,
            subagents: None,
            messages: &mut messages,
            spend: &mut spend(),
            last_usage: &mut last_usage,
            events: &tx,
            cancel: &CancellationToken::new(),
        }
        .run()
        .await
        .expect("turn completes");

        let Message::User(sent) = &messages[3] else {
            panic!("the prompt followed the results: {:?}", messages[3]);
        };
        assert!(sent.starts_with("@explore find the tabs"), "{sent}");
        assert!(
            sent.contains("call the task tool with subagent: explore"),
            "{sent}"
        );
        drop(tx);
        let mut shown = None;
        while let Some(event) = rx.recv().await {
            if let Event::Notice(text) = event {
                shown = Some(text);
            }
        }
        assert_eq!(
            shown.as_deref(),
            Some("@explore find the tabs"),
            "the chat shows what you typed"
        );
    }

    #[tokio::test]
    async fn a_prompt_preempting_calls_resolves_the_agents_it_mentions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let context = nth_context::Context::discover(dir.path(), &nth_context::Paths::default());
        let provider = Scripted::new(vec![
            vec![StreamEvent::ToolCall(call("1", "echo", r#"{"say":"hi"}"#))],
            vec![StreamEvent::TextDelta("done".into())],
        ]);
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Echo)];
        let inbox = Inbox::new();
        assert!(inbox.post_prompt("@explore find the tabs".into()));
        let ctx = ToolContext {
            context: std::sync::Arc::new(context),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        let mut messages = vec![Message::User("go".into())];

        turn_with(&provider, &tools, &ctx, &inbox, &mut messages)
            .await
            .0
            .expect("turn completes");

        let Message::User(steered) = &messages[3] else {
            panic!("the prompt was steered in: {:?}", messages[3]);
        };
        assert!(
            steered.starts_with("@explore find the tabs\n\n<system-reminder>\n"),
            "{steered}"
        );
        assert!(
            steered.contains("call the task tool with subagent: explore"),
            "{steered}"
        );
    }
}
