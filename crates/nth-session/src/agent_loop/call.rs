//! Running one tool call: its arguments parsed and repaired, its output
//! streamed, and its result or why it failed.

use std::time::Duration;

use nth_protocol::{
    Event, INTERRUPTED, Message, OutputSink, Tool, ToolCall, ToolContext, ToolResult, timed_out,
    tool_names::UNTIMED,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{emit, repair::repair};

/// How long a call that heeds the cancel (`ToolContext::cancel`) has to
/// answer for itself once the turn is cancelled, before it is dropped as
/// any other is. bash needs a moment to kill its command and take what is
/// left in the pipe.
const GRACE: Duration = Duration::from_secs(2);

/// Runs `call` on `tool`, announcing it with [`Event::ToolStarted`] and
/// [`Event::ToolFinished`] and streaming its output in between, and answers
/// it: the tool's text, or why it failed, with the images it showed. No
/// `tool` means the model named one that does not exist. Cancelling
/// `cancel` stops the tool and fails the call with [`INTERRUPTED`],
/// finished event included, so a front-end that keeps up sees every started
/// call end; one whose channel is full misses it (see [`emit`]). A tool
/// that awaits the cancel itself (`ToolContext::cancel`) answers instead,
/// given up to [`GRACE`] to do so, as bash does with what its command
/// printed. A call still running after `ctx.tool_timeout` is stopped the
/// same way and fails as [`timed_out`], unless the tool is one of
/// [`UNTIMED`].
pub(crate) async fn run_call(
    tool: Option<&dyn Tool>,
    ctx: &ToolContext,
    call: &ToolCall,
    events: &mpsc::Sender<Event>,
    cancel: &CancellationToken,
) -> Message {
    emit(events, cancel, Event::ToolStarted(call.clone())).await;
    // Where an earlier step moved the session, to tell whether this call
    // moves it again.
    let moved = ctx.workdir.moved_to();
    let ceiling = ctx
        .tool_timeout
        .filter(|_| !UNTIMED.contains(&call.name.as_str()));
    // Output goes straight onto the event channel from inside this future,
    // so it is dropped with the call and always lands before ToolFinished.
    let ctx = ctx.for_call(
        call.id.clone(),
        OutputSink::new(events.clone(), call.id.clone()),
        cancel,
    );
    let run = async {
        match tool {
            None => Err(format!("unknown tool: {}", call.name)),
            Some(tool) => match parse_arguments(&call.arguments) {
                Ok(args) => tool.call(repair(args, &tool.spec().parameters), &ctx).await,
                Err(e) => Err(e),
            },
        }
    };
    tokio::pin!(run);
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => settle(run, &ctx).await,
        result = &mut run => result,
        // After the tool, so a result ready as the ceiling passes is kept.
        ceiling = deadline(ceiling) => Err(timed_out(ceiling)),
    };
    // This call moved it: the front-ends follow at once, not when the turn
    // ends.
    if let Some(cwd) = ctx
        .workdir
        .moved_to()
        .filter(|cwd| moved.as_ref() != Some(cwd))
    {
        emit(events, cancel, Event::Moved(cwd)).await;
    }
    emit(
        events,
        cancel,
        Event::ToolFinished {
            call: call.clone(),
            result: result.clone(),
        },
    )
    .await;
    match result {
        Ok(content) => Message::ToolResult {
            call_id: call.id.clone(),
            content,
            images: ctx.attachments.take(),
            is_error: false,
        },
        // A failed call's images are dropped with its result.
        Err(reason) => Message::tool_failed(call.id.clone(), &reason),
    }
}

/// Answers `calls` without running them, each failed for `reason`, as a
/// guard of the loop does. Each is announced started and finished as a call
/// [`run_call`] runs is, so a front-end that sees only events (`nth run`)
/// shows the same rows a replay of the saved session draws.
pub(crate) async fn answer_unrun(
    calls: &[ToolCall],
    reason: &str,
    events: &mpsc::Sender<Event>,
    cancel: &CancellationToken,
) -> Vec<Message> {
    for call in calls {
        emit(events, cancel, Event::ToolStarted(call.clone())).await;
        emit(
            events,
            cancel,
            Event::ToolFinished {
                call: call.clone(),
                result: Err(reason.to_string()),
            },
        )
        .await;
    }
    calls
        .iter()
        .map(|call| Message::tool_failed(call.id.clone(), reason))
        .collect()
}

/// What a call cancelled while `run` was under way answers: the tool's own
/// result when it heeds the cancel and settles within [`GRACE`], else
/// [`INTERRUPTED`]. Dropping the tool's future stops it; bash kills its
/// process group.
async fn settle(run: impl Future<Output = ToolResult>, ctx: &ToolContext) -> ToolResult {
    if !ctx.cancel.heeded() {
        return Err(INTERRUPTED.to_string());
    }
    tokio::time::timeout(GRACE, run)
        .await
        .unwrap_or_else(|_| Err(INTERRUPTED.to_string()))
}

/// Resolves with `ceiling` once it has passed; never without one.
async fn deadline(ceiling: Option<Duration>) -> Duration {
    match ceiling {
        Some(ceiling) => {
            tokio::time::sleep(ceiling).await;
            ceiling
        }
        None => std::future::pending().await,
    }
}

fn parse_arguments(raw: &str) -> Result<serde_json::Value, String> {
    // Some models send an empty string for a call without arguments.
    if raw.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(raw).map_err(|e| format!("arguments are not valid JSON: {e}"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::{FutureExt, future::BoxFuture};
    use nth_protocol::{
        Answer, Asker, Event, Message, Question, Reply, StreamEvent, Tool, ToolContext, ToolResult,
        ToolSpec, parse_args,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::agent_loop::{Error, Turn, tests::*};

    /// Cancels the turn from inside the tool, then never finishes.
    struct Stall(CancellationToken);

    impl Tool for Stall {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "stall",
                description: String::new(),
                parameters: serde_json::json!({}),
            }
        }

        fn call<'a>(
            &'a self,
            _: serde_json::Value,
            _: &'a ToolContext,
        ) -> BoxFuture<'a, ToolResult> {
            self.0.cancel();
            std::future::pending().boxed()
        }
    }

    /// Never finishes, nor cancels anything.
    struct Hang;

    impl Tool for Hang {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "hang",
                description: String::new(),
                parameters: serde_json::json!({}),
            }
        }

        fn call<'a>(
            &'a self,
            _: serde_json::Value,
            _: &'a ToolContext,
        ) -> BoxFuture<'a, ToolResult> {
            std::future::pending().boxed()
        }
    }

    /// Streams a line, then waits for the cancel and answers with what it
    /// streamed, as bash does; or, as `stubborn`, keeps working past it.
    struct Heeds {
        stubborn: bool,
    }

    impl Tool for Heeds {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "heeds",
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
                ctx.output.send("one\n".into()).await;
                ctx.cancel.requested().await;
                if self.stubborn {
                    std::future::pending::<()>().await;
                }
                Err(format!("{INTERRUPTED}\n\none\n"))
            }
            .boxed()
        }
    }

    /// Runs `tool`'s call `1` and cancels it once it has streamed output.
    async fn cancelled_once_it_streams(tool: &dyn Tool) -> Message {
        let raw = call("1", tool.spec().name, "");
        let (tx, mut rx) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let ctx = ToolContext::new(".".into());
        let run = run_call(Some(tool), &ctx, &raw, &tx, &cancel);
        let interrupt = async {
            while let Some(event) = rx.recv().await {
                if matches!(event, Event::ToolOutput { .. }) {
                    cancel.cancel();
                    break;
                }
            }
            // Keeps the channel drained while the call settles.
            while rx.recv().await.is_some() {}
        };
        tokio::select! {
            answer = run => answer,
            () = interrupt => unreachable!("the call holds the sender"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_tool_that_heeds_the_cancel_answers_for_itself() {
        let answer = cancelled_once_it_streams(&Heeds { stubborn: false }).await;
        assert_eq!(
            answer,
            Message::tool_failed("1", &format!("{INTERRUPTED}\n\none\n"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_tool_that_does_not_settle_in_the_grace_is_dropped() {
        let started = tokio::time::Instant::now();
        let answer = cancelled_once_it_streams(&Heeds { stubborn: true }).await;
        assert_eq!(answer, Message::tool_failed("1", INTERRUPTED));
        assert_eq!(started.elapsed(), GRACE);
    }

    /// Asks one question and returns the first label you picked, under the
    /// question tool's name.
    struct Pick;

    impl Tool for Pick {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "question",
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
                let question = Question {
                    question: "Which?".into(),
                    header: "Which".into(),
                    multiple: false,
                    options: Vec::new(),
                };
                match ctx.asker.ask(vec![question]).await {
                    Some(Reply::Answered(answers)) => Ok(answers[0].picked[0].clone()),
                    _ => Err("no answer".into()),
                }
            }
            .boxed()
        }
    }

    /// Takes an integer `limit`, as read does, and returns it.
    struct Limit;

    impl Tool for Limit {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "limit",
                description: String::new(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "limit": { "type": "integer" } },
                    "required": ["limit"],
                }),
            }
        }

        fn call<'a>(
            &'a self,
            args: serde_json::Value,
            _: &'a ToolContext,
        ) -> BoxFuture<'a, ToolResult> {
            async move {
                #[derive(serde::Deserialize)]
                struct Args {
                    limit: u64,
                }
                let Args { limit } = parse_args(args)?;
                Ok(limit.to_string())
            }
            .boxed()
        }
    }

    #[tokio::test]
    async fn tools_get_their_arguments_repaired() {
        let raw = call("1", "limit", r#"{"limit":"20"}"#);
        let (tx, mut rx) = mpsc::channel(16);
        let ctx = ToolContext::new(".".into());

        let answer = run_call(Some(&Limit), &ctx, &raw, &tx, &CancellationToken::new()).await;

        assert_eq!(answer, Message::tool_result("1", "20"));
        // What the model sent is what the front-ends show.
        match rx.recv().await {
            Some(Event::ToolStarted(started)) => assert_eq!(started, raw),
            other => panic!("expected the call to start, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn tools_ask_under_their_own_call_id() {
        let provider = Scripted::new(vec![
            vec![StreamEvent::ToolCall(call("7", "question", ""))],
            vec![StreamEvent::TextDelta("done".into())],
        ]);
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Pick)];
        let (asks, mut asked) = mpsc::channel(1);
        let ctx = ToolContext {
            asker: Asker::new(asks),
            ..ToolContext::new(".".into())
        };
        let (tx, _rx) = mpsc::channel(16);
        let mut messages = vec![Message::User("go".into())];
        let answering = tokio::spawn(async move {
            let ask = asked.recv().await.expect("asks");
            let answer = Answer {
                picked: vec![format!("for {}", ask.call_id)],
                typed: None,
            };
            ask.reply
                .send(Reply::Answered(vec![answer]))
                .expect("tool waits");
        });

        let mut last_usage = None;
        Turn {
            provider: &provider,
            route: ROUTE,
            tools: &tools,
            ctx: &ctx,
            inbox: &crate::Inbox::default(),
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
        answering.await.expect("answers");

        assert_eq!(messages[2], Message::tool_result("7", "for 7"));
    }

    #[tokio::test]
    async fn a_tool_past_the_ceiling_is_answered_as_timed_out() {
        let raw = call("1", "hang", "");
        let (tx, mut rx) = mpsc::channel(16);
        let ceiling = Duration::from_millis(10);
        let ctx = ToolContext {
            tool_timeout: Some(ceiling),
            ..ToolContext::new(".".into())
        };

        let answer = tokio::time::timeout(
            Duration::from_secs(5),
            run_call(Some(&Hang), &ctx, &raw, &tx, &CancellationToken::new()),
        )
        .await
        .expect("the ceiling stops the call");

        assert_eq!(answer, Message::tool_failed("1", &timed_out(ceiling)));
        drop(tx);
        let mut finished = None;
        while let Some(event) = rx.recv().await {
            if let Event::ToolFinished { result, .. } = event {
                finished = Some(result);
            }
        }
        assert_eq!(finished, Some(Err(timed_out(ceiling))));
    }

    #[tokio::test]
    async fn a_question_is_never_timed() {
        let raw = call("1", "question", "");
        let (asks, mut asked) = mpsc::channel(1);
        let ctx = ToolContext {
            asker: Asker::new(asks),
            tool_timeout: Some(Duration::from_millis(10)),
            ..ToolContext::new(".".into())
        };
        let (tx, _rx) = mpsc::channel(16);
        // Answered well past the ceiling, as a person would be.
        let answering = tokio::spawn(async move {
            let ask = asked.recv().await.expect("asks");
            tokio::time::sleep(Duration::from_millis(100)).await;
            let answer = Answer {
                picked: vec!["this one".into()],
                typed: None,
            };
            ask.reply
                .send(Reply::Answered(vec![answer]))
                .expect("tool waits");
        });

        let answer = run_call(Some(&Pick), &ctx, &raw, &tx, &CancellationToken::new()).await;
        answering.await.expect("answers");

        assert_eq!(answer, Message::tool_result("1", "this one"));
    }

    #[tokio::test]
    async fn interrupting_tools_answers_every_call() {
        let provider = Scripted::new(vec![vec![
            StreamEvent::ToolCall(call("1", "stall", "")),
            StreamEvent::ToolCall(call("2", "echo", r#"{"say":"hi"}"#)),
        ]]);
        let cancel = CancellationToken::new();
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Stall(cancel.clone())), Arc::new(Echo)];
        let ctx = ToolContext::new(".".into());
        let (tx, mut rx) = mpsc::channel(16);
        let mut messages = vec![Message::User("go".into())];

        let mut last_usage = None;
        let result = Turn {
            provider: &provider,
            route: ROUTE,
            tools: &tools,
            ctx: &ctx,
            inbox: &crate::Inbox::default(),
            receipts: None,
            subagents: None,
            messages: &mut messages,
            spend: &mut spend(),
            last_usage: &mut last_usage,
            events: &tx,
            cancel: &cancel,
        }
        .run()
        .await;

        assert!(matches!(result, Err(Error::Interrupted)));
        assert_eq!(
            messages[2..],
            ["1", "2"].map(|id| Message::tool_failed(id, INTERRUPTED))
        );
        // A front-end that only sees events, like `nth run`, sees each call
        // end too, with the same result the history has.
        drop(tx);
        let mut seen = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                Event::ToolStarted(call) => seen.push(format!("started {}", call.id)),
                Event::ToolFinished { call, result } => {
                    seen.push(format!("finished {} {result:?}", call.id))
                }
                _ => {}
            }
        }
        // The calls run in parallel, so only the set of endings is fixed.
        seen.sort();
        let interrupted = Err::<String, _>(INTERRUPTED.to_string());
        assert_eq!(
            seen,
            [
                format!("finished 1 {interrupted:?}"),
                format!("finished 2 {interrupted:?}"),
                "started 1".to_string(),
                "started 2".to_string(),
            ]
        );
    }
}
