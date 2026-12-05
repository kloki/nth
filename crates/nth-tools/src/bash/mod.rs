mod background;
mod rtk;

use std::{process::Stdio, time::Duration};

use futures::{FutureExt, future::BoxFuture};
use nth_protocol::{INTERRUPTED, OutputSink, Tool, ToolContext, ToolResult, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::json;

use self::{
    background::{BOUNDS, Bounds, Running, Tee},
    rtk::Rtk,
};
use crate::{
    command_output::Cleaner,
    monitor, output,
    process::{self, Ends, MIN_TIMEOUT_MS, Outcome, Receiver, Released},
};

/// Told to the model when rtk rewrites its commands, so it can follow the
/// pointers rtk leaves in what it cut.
const RTK_NOTE: &str = "\n# rtk\n- Common commands (git, cargo, test runners, linters and more) run through rtk, which compresses their output; the result then ends with the command that actually ran. Where rtk points to the full output with `rtk recall <id>`, run that to see it.\n";

/// How long before the session's tool ceiling a command is stopped or moved
/// to the background: time for the rtk rewrite (up to 2 s) that runs
/// before bash's clock starts, and to hand over its output before the
/// ceiling drops the call.
pub(crate) const BEFORE_CEILING: Duration = Duration::from_secs(5);

/// How long a command may run.
#[derive(Debug, PartialEq)]
struct Limit {
    ms: u64,
    /// The session's tool ceiling set it, not the timeout asked for: a
    /// larger one would be cut the same.
    ceiling: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BashConfig {
    /// Used when the model gives no `timeout_ms`.
    pub default_timeout_ms: u64,
    /// Caps the `timeout_ms` the model asks for.
    pub max_timeout_ms: u64,
    /// Longer output keeps only its start and its end, half each.
    pub max_output_chars: usize,
    /// Pass the model's commands through `rtk rewrite` when rtk is on PATH,
    /// to compress their output.
    pub rtk: bool,
}

impl Default for BashConfig {
    fn default() -> Self {
        Self {
            default_timeout_ms: 120_000,
            max_timeout_ms: 600_000,
            max_output_chars: output::MAX_CHARS,
            rtk: true,
        }
    }
}

pub struct Bash {
    config: BashConfig,
    /// Runs until the command exits or the call is dropped, whatever
    /// `timeout_ms` says.
    untimed: bool,
    rtk: Option<Rtk>,
    /// How far a command moved to the background may go.
    bounds: Bounds,
}

impl Default for Bash {
    fn default() -> Self {
        Self {
            config: BashConfig::default(),
            untimed: false,
            rtk: None,
            bounds: BOUNDS,
        }
    }
}

impl Bash {
    pub fn new(config: BashConfig) -> Self {
        let rtk = config.rtk.then(Rtk::find).flatten();
        Self {
            config,
            rtk,
            ..Self::default()
        }
    }

    /// How long a command may run: what the model asked for within the
    /// configured bounds, and over before the session's tool ceiling, so
    /// this clock stops the command and the model keeps what it printed.
    fn limit(&self, asked: Option<u64>, ceiling: Option<Duration>) -> Limit {
        // The configured default is the user's to set as low as they like;
        // the model's `0` would kill the command before it ran.
        let ms = asked
            .map(|t| t.max(MIN_TIMEOUT_MS))
            .unwrap_or(self.config.default_timeout_ms)
            .min(self.config.max_timeout_ms);
        let before = ceiling.map(|ceiling| {
            u64::try_from(ceiling.saturating_sub(BEFORE_CEILING).as_millis())
                .unwrap_or(u64::MAX)
                .max(MIN_TIMEOUT_MS)
        });
        match before {
            Some(before) if before < ms => Limit {
                ms: before,
                ceiling: true,
            },
            _ => Limit { ms, ceiling: false },
        }
    }

    /// For commands the user runs: they watch it and stop it themselves,
    /// so a long build is never cut off. Never through rtk: they read the
    /// output themselves.
    pub fn untimed(config: BashConfig) -> Self {
        Self {
            config,
            untimed: true,
            ..Self::default()
        }
    }

    /// What the model is told of a command moved to the background, after
    /// the output it printed so far.
    fn moved_note(&self, limit: &Limit, moved: &background::Moved) -> String {
        include_str!("backgrounded.md")
            .trim_end()
            .replace("{ms}", &limit.ms.to_string())
            .replace("{id}", &moved.id.to_string())
            .replace("{log_note}", &moved.log_note)
            .replace(
                "{minutes}",
                &(self.bounds.lifetime.as_secs() / 60).to_string(),
            )
    }

    /// Why a command was killed at its timeout, where it could not move to
    /// the background.
    fn timed_out(limit: &Limit) -> String {
        let ms = limit.ms;
        match limit.ceiling {
            true => format!(
                "command terminated after {ms} ms, before the session's time limit for one tool call; a larger timeout would be cut the same. If it is expected to take longer, run it in the background with the monitor tool where you have it, or split it into shorter commands."
            ),
            false => format!(
                "command terminated after exceeding timeout {ms} ms. If it is expected to take longer and is not waiting for input, retry with a larger timeout."
            ),
        }
    }
}

/// Unknown arguments are refused rather than ignored: a `cwd` dropped
/// silently runs the command in the wrong directory.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: String,
    timeout_ms: Option<u64>,
    /// For the user watching, and the label of the monitor a command
    /// moved to the background becomes.
    #[serde(default)]
    description: Option<String>,
}

/// Whether a command still running at its timeout can move to the
/// background: a front-end hears from monitors, and the agent the session
/// runs as may use the monitor tools the move names, so it is never told
/// to stop one with a tool it lacks.
fn can_move(ctx: &ToolContext) -> bool {
    ctx.monitors.reaches_front_end()
        && ctx
            .agent
            .as_ref()
            .is_none_or(|agent| agent.allows(monitor::NAME) && agent.allows(monitor::STOP_NAME))
}

/// Models pass a directory to run in, which bash does not take: each
/// command starts in the working directory, so the error shows the `cd`
/// that does it.
fn reject_workdir(args: &serde_json::Value) -> Result<(), String> {
    for key in ["cwd", "workdir"] {
        if let Some(dir) = args.get(key) {
            let dir = dir.as_str().map_or("<dir>".into(), shell_quote);
            let command = args
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("<command>");
            return Err(format!(
                "bash takes no {key}; to run in another directory, make the command `cd {dir} && {command}`"
            ));
        }
    }
    Ok(())
}

/// `text` as one shell word: as it is when it needs no quoting, else in
/// single quotes.
fn shell_quote(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./~+:@%,=".contains(c));
    if plain {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        let mut description = include_str!("description.txt")
            .replace(
                "{default_timeout_ms}",
                &self.config.default_timeout_ms.to_string(),
            )
            .replace("{max_timeout_ms}", &self.config.max_timeout_ms.to_string())
            .replace(
                "{max_output_chars}",
                &self.config.max_output_chars.to_string(),
            )
            .replace(
                "{background_minutes}",
                &(self.bounds.lifetime.as_secs() / 60).to_string(),
            );
        if self.rtk.is_some() {
            description.push_str(RTK_NOTE);
        }
        ToolSpec {
            name: "bash",
            description,
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "The command to execute" },
                    "timeout_ms": { "type": "integer", "minimum": MIN_TIMEOUT_MS, "description": "Optional timeout in milliseconds" },
                    "description": { "type": "string", "description": "Clear, concise description of what this command does in 5-10 words" }
                },
                "required": ["command", "description"]
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: serde_json::Value,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolResult> {
        async move {
            crate::process::reject_old_timeout(&args)?;
            reject_workdir(&args)?;
            let args: Args = nth_protocol::parse_args(args)?;
            let limit = self.limit(args.timeout_ms, ctx.tool_timeout);
            let max_chars = self.config.max_output_chars;
            // `exec 2>&1` interleaves stderr into stdout in the order the
            // command wrote them, which two separate pipes cannot preserve.
            let rewritten = match &self.rtk {
                Some(rtk) => rtk.rewrite(&args.command, &ctx.cwd).await,
                None => None,
            };
            let command = rewritten.as_deref().unwrap_or(&args.command);
            let mut child =
                process::shell(&format!("exec 2>&1\n{command}"), &ctx.cwd, &ctx.session)
                    .stdout(Stdio::piped())
                    .spawn()
                    .map_err(|e| format!("failed to start bash: {e}"))?;
            let mut stdout = child.stdout.take().ok_or("bash stdout is not piped")?;

            // Moved to the background at its timeout where it can be;
            // killed there otherwise, as in `nth run`.
            let background = !self.untimed && can_move(ctx);
            let tee = match background {
                true => Tee::create(&ctx.monitors, self.bounds.log_bytes).await,
                false => None,
            };
            // The chat is shown all of it, the model its ends. Each chunk
            // is kept (and teed) before it is streamed: an Esc that cuts a
            // receive blocked on the chat's channel short then loses lines
            // only from the chat, never from the model's result.
            let mut shown = Shown::new(&ctx.output, max_chars, tee);
            let timeout = Duration::from_millis(limit.ms);
            // Heeding the cancel lets the session loop wait for this call
            // to answer with what the command printed before you stopped
            // it, rather than drop it with nothing.
            let stop = ctx.cancel.requested();
            let outcome = if self.untimed {
                process::run_to_exit(&mut child, &mut stdout, None, stop, &mut shown).await
            } else if background {
                match process::run_or_release(&mut child, &mut stdout, timeout, stop, &mut shown)
                    .await
                {
                    Released::Ended(outcome) => outcome,
                    Released::Running(guard) => {
                        let Shown {
                            cleaner,
                            mut streamed,
                            mut kept,
                            tee,
                        } = shown;
                        streamed.finish().await;
                        let out = kept.text();
                        let running = Running {
                            child,
                            stdout,
                            guard,
                            cleaner,
                            tee,
                        };
                        let description = args.description.as_deref().unwrap_or(&args.command);
                        let moved = background::hand_off(
                            &ctx.monitors,
                            description,
                            &args.command,
                            running,
                            &out,
                            self.bounds,
                        )
                        .await;
                        // The front-end left as it timed out: killed, as
                        // where there is none.
                        let Some(moved) = moved else {
                            return Err(failure(&Self::timed_out(&limit), &out));
                        };
                        let mut note = self.moved_note(&limit, &moved);
                        if let Some(rewritten) = &rewritten {
                            note.push_str(&format!("\n\n(ran as `{rewritten}`)"));
                        }
                        if !out.is_empty() {
                            note.insert_str(0, "\n\n");
                        }
                        streamed.send(note.as_bytes()).await;
                        return Ok(format!("{out}{note}"));
                    }
                }
            } else {
                process::run_to_exit(&mut child, &mut stdout, Some(timeout), stop, &mut shown).await
            };
            let Shown {
                mut streamed,
                mut kept,
                ..
            } = shown;
            streamed.finish().await;

            let mut out = kept.text();
            let status = match outcome {
                Outcome::Exited(status) => status,
                Outcome::TimedOut => return Err(failure(&Self::timed_out(&limit), &out)),
                Outcome::Failed(e) => return Err(failure(&format!("command killed: {e}"), &out)),
                Outcome::Stopped => return Err(failure(INTERRUPTED, &out)),
            };
            let failed = match status.code() {
                Some(0) => None,
                Some(code) => Some(format!("(exit code {code})")),
                None => Some("(killed by signal)".to_string()),
            };
            // An empty result reads as if the call went missing.
            match failed {
                Some(failed) if out.is_empty() => out = failed,
                Some(failed) => out.push_str(&format!("\n\n{failed}")),
                None if out.is_empty() => out.push_str("(no output)"),
                None => {}
            }
            if let Some(rewritten) = &rewritten {
                let note = format!("\n\n(ran as `{rewritten}`)");
                streamed.send(note.as_bytes()).await;
                out.push_str(&note);
            }
            Ok(out)
        }
        .boxed()
    }
}

/// A command that did not run to its exit: why, then what it printed, if
/// anything, after a blank line. The reason comes first because a failure's
/// first line is what the front-ends show for it, and a replay splits the
/// two there to show the output under the row again.
fn failure(reason: &str, out: &str) -> String {
    match out.is_empty() {
        true => reason.to_string(),
        false => format!("{reason}\n\n{out}"),
    }
}

/// Where a command's output goes, cleaned once for all: all of it to the
/// chat, its ends to the model, and all of it to the tee, for a command
/// that may move to the background.
struct Shown<'a> {
    cleaner: Cleaner,
    streamed: Streamed<'a>,
    kept: Ends,
    tee: Option<Tee>,
}

impl<'a> Shown<'a> {
    fn new(sink: &'a OutputSink, max_chars: usize, tee: Option<Tee>) -> Self {
        Self {
            cleaner: Cleaner::default(),
            streamed: Streamed::new(sink),
            kept: Ends::new(max_chars),
            tee,
        }
    }
}

impl Receiver for Shown<'_> {
    async fn receive(&mut self, bytes: &[u8]) {
        let clean = self.cleaner.push(bytes);
        self.kept.push_clean(&clean);
        if let Some(tee) = &mut self.tee {
            tee.write(&clean).await;
        }
        self.streamed.push(&clean).await;
    }
}

/// The most cleaned output held back waiting for a line to end: a
/// command that never prints a newline (a progress bar redrawn with `\r`)
/// still shows as it runs, and is never held whole.
const STREAM_FLUSH: usize = 8 * 1024;

/// Streams the cleaned output as it arrives, in whole lines where it can.
/// The cleaner only ever emits whole characters, so a multi-byte character
/// split across two reads is never sent in halves.
struct Streamed<'a> {
    sink: &'a OutputSink,
    /// Output not sent yet: the start of a line.
    pending: Vec<u8>,
}

impl<'a> Streamed<'a> {
    fn new(sink: &'a OutputSink) -> Self {
        Self {
            sink,
            pending: Vec::new(),
        }
    }

    /// Sends the complete lines the cleaned bytes finish. Awaiting a full
    /// channel pauses reading the command's output, which is the
    /// backpressure we want.
    async fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        let end = match self.pending.iter().rposition(|&b| b == b'\n') {
            Some(newline) => newline + 1,
            None if self.pending.len() >= STREAM_FLUSH => self.pending.len(),
            None => return,
        };
        let lines: Vec<u8> = self.pending.drain(..end).collect();
        self.send(&lines).await;
    }

    /// Sends whatever is left, once the command is done.
    async fn finish(&mut self) {
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            self.send(&rest).await;
        }
    }

    async fn send(&self, bytes: &[u8]) {
        self.sink
            .send(String::from_utf8_lossy(bytes).into_owned())
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::tests::assert_process_gone;

    async fn bash(args: serde_json::Value) -> ToolResult {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        Bash::default().call(args, &ctx).await
    }

    /// A bash whose default timeout is `ms`: the one way to time out
    /// faster than the minimum the model may ask for.
    fn quick(ms: u64) -> Bash {
        Bash::new(BashConfig {
            default_timeout_ms: ms,
            rtk: false,
            ..BashConfig::default()
        })
    }

    const DEADLINE: Duration = Duration::from_secs(10);

    async fn next_text(rx: &mut tokio::sync::mpsc::Receiver<nth_protocol::Event>) -> String {
        match tokio::time::timeout(DEADLINE, rx.recv())
            .await
            .expect("output deadline")
        {
            Some(nth_protocol::Event::ToolOutput { text, .. }) => text,
            event => panic!("expected output, got {event:?}"),
        }
    }

    #[tokio::test]
    async fn streams_lines_before_the_command_exits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let ctx = ToolContext {
            output: OutputSink::new(tx, "1".into()),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        // The shell cannot finish until the test releases it through the FIFO.
        let bash = Bash::new(BashConfig {
            rtk: false,
            ..BashConfig::default()
        });
        let call = bash.call(json!({ "command": "mkfifo gate; echo one; read -r x < gate; echo two; printf three", "description": "t" }), &ctx);
        tokio::pin!(call);
        tokio::select! {
            text = next_text(&mut rx) => assert_eq!(text, "one\n"),
            result = &mut call => panic!("exited before release: {result:?}"),
        }
        let release = tokio::fs::write(dir.path().join("gate"), b"go\n");
        let (result, released) =
            tokio::time::timeout(DEADLINE, async { tokio::join!(&mut call, release) })
                .await
                .expect("completion deadline");
        released.expect("release");
        assert_eq!(result.expect("bash"), "one\ntwo\nthree");
        let mut rest = String::new();
        while let Ok(event) = rx.try_recv() {
            if let nth_protocol::Event::ToolOutput { text, .. } = event {
                rest.push_str(&text);
            }
        }
        assert_eq!(rest, "two\nthree");
    }

    #[tokio::test]
    async fn never_splits_a_character_across_sends() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let sink = OutputSink::new(tx, "1".into());
        let mut shown = Shown::new(&sink, 100, None);
        shown.receive(&[b'a', 0xe2, 0x82]).await;
        assert!(rx.try_recv().is_err());
        shown.receive(&[0xac, b'\n', b'b']).await;
        assert_eq!(next_text(&mut rx).await, "a€\n");
        assert!(rx.try_recv().is_err());
        shown.streamed.finish().await;
        assert_eq!(next_text(&mut rx).await, "b");
        assert_eq!(shown.kept.text(), "a€\nb");
    }

    #[tokio::test]
    async fn a_line_that_never_ends_is_streamed_in_pieces() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let sink = OutputSink::new(tx, "1".into());
        let mut streamed = Streamed::new(&sink);
        streamed.push(&[b'x'; STREAM_FLUSH - 1]).await;
        assert!(rx.try_recv().is_err());
        streamed.push(b"yz").await;
        assert_eq!(next_text(&mut rx).await.len(), STREAM_FLUSH + 1);
        assert!(streamed.pending.is_empty());
    }

    #[tokio::test]
    async fn a_long_read_is_sent_up_to_its_last_line_end() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let sink = OutputSink::new(tx, "1".into());
        let mut streamed = Streamed::new(&sink);
        let lines = "line\n".repeat(2_000);
        streamed.push(format!("{lines}par").as_bytes()).await;
        assert_eq!(next_text(&mut rx).await, lines);
        assert_eq!(streamed.pending, b"par");
    }

    /// Ends that remember the most they ever held.
    struct Peak {
        kept: Ends,
        peak: usize,
    }

    impl Receiver for Peak {
        async fn receive(&mut self, bytes: &[u8]) {
            self.kept.push(bytes);
            self.peak = self.peak.max(self.kept.len());
        }
    }

    #[tokio::test]
    async fn a_chatty_command_keeps_only_its_ends_in_memory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut child = process::shell("yes | head -c 8388608", dir.path(), "")
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn");
        let mut stdout = child.stdout.take().expect("piped");
        let mut peak = Peak {
            kept: Ends::new(1_000),
            peak: 0,
        };
        let outcome = process::run_to_exit(
            &mut child,
            &mut stdout,
            Some(DEADLINE),
            std::future::pending(),
            &mut peak,
        )
        .await;
        let Peak { mut kept, peak } = peak;
        assert!(
            matches!(&outcome, Outcome::Exited(status) if status.success()),
            "{outcome:?}"
        );
        assert!(peak <= 4_000, "held {peak} bytes");
        let half = "y\n".repeat(250);
        assert_eq!(
            kept.text(),
            format!("{half}[… 8387608 chars cut …]\n{half}")
        );

        // The tool shows the model the same ends.
        let ctx = ToolContext::new(dir.path().to_path_buf());
        let bash = Bash::new(BashConfig {
            max_output_chars: 1_000,
            rtk: false,
            ..BashConfig::default()
        });
        let out = bash
            .call(
                json!({ "command": "yes | head -c 1048576", "description": "t" }),
                &ctx,
            )
            .await;
        assert_eq!(out, Ok(format!("{half}[… 1047576 chars cut …]\n{half}")));
    }

    #[tokio::test]
    async fn long_output_keeps_its_start_and_end() {
        // About 109k characters: past the cap at both ends.
        let out = bash(json!({ "command": "seq 1 20000", "description": "t" }))
            .await
            .expect("bash");
        assert!(out.starts_with("1\n2\n3\n"), "{}", &out[..20]);
        assert!(
            out.ends_with("\n19999\n20000\n"),
            "{}",
            &out[out.len() - 20..]
        );
        let marker = out
            .lines()
            .find(|line| line.starts_with("[… "))
            .expect("a cut marker");
        assert!(marker.ends_with(" chars cut …]"), "{marker}");
        assert!(out.chars().count() <= output::MAX_CHARS + marker.len() + 2);
    }

    #[tokio::test]
    async fn a_silent_success_says_there_was_no_output() {
        let out = bash(json!({ "command": "true", "description": "t" })).await;
        assert_eq!(out, Ok("(no output)".to_string()));
        // A failure says so itself.
        let out = bash(json!({ "command": "exit 2", "description": "t" })).await;
        assert_eq!(out, Ok("(exit code 2)".to_string()));
    }

    #[tokio::test]
    async fn arguments_it_does_not_take_are_refused() {
        for key in ["cwd", "workdir"] {
            let out = bash(json!({ "command": "ls", key: "/tmp", "description": "t" })).await;
            let err = out.expect_err("refused");
            assert!(err.contains("cd /tmp && ls"), "{err}");
        }
        let out = bash(json!({ "command": "ls", "cwd": "/tmp/a b's", "description": "t" })).await;
        let err = out.expect_err("refused");
        assert!(err.contains(r"`cd '/tmp/a b'\''s' && ls`"), "{err}");
        let out = bash(json!({ "command": "true", "env": {} })).await;
        assert!(out.is_err_and(|e| e.contains("env")));
        // `description` is in the schema, so it is taken.
        let out = bash(json!({ "command": "echo hi", "description": "t" })).await;
        assert_eq!(out, Ok("hi\n".to_string()));
    }

    #[tokio::test]
    async fn interleaves_stdout_and_stderr() {
        let out =
            bash(json!({ "command": "echo a; echo b >&2; echo c", "description": "t" })).await;
        assert_eq!(out, Ok("a\nb\nc\n".to_string()));
    }

    #[tokio::test]
    async fn strips_escapes_from_results_and_streamed_output() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let ctx = ToolContext {
            output: OutputSink::new(tx, "1".into()),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        let out = Bash::default().call(json!({"command": "printf '\\033[31mred\\033[0m\\t€\\n'; printf '\\033]0;title\\007error\\n' >&2"}), &ctx).await.unwrap();
        assert_eq!(out, "red\t€\nerror\n");
        let mut streamed = String::new();
        while let Ok(nth_protocol::Event::ToolOutput { text, .. }) = rx.try_recv() {
            streamed.push_str(&text);
        }
        assert_eq!(streamed, out);
    }

    #[tokio::test]
    async fn reports_exit_code() {
        let out = bash(json!({ "command": "echo no; exit 3", "description": "t" })).await;
        assert_eq!(out, Ok("no\n\n\n(exit code 3)".to_string()));
    }

    #[tokio::test]
    async fn names_the_browser_session_after_the_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let args = json!({ "command": "echo \"[$AGENT_BROWSER_SESSION]\"", "description": "t" });
        let ctx = ToolContext {
            session: "abc".into(),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        let out = Bash::default().call(args.clone(), &ctx).await;
        assert_eq!(out, Ok("[nth-abc]\n".to_string()));

        // Outside a session there is nothing to name it after.
        let empty = ToolContext {
            session: String::new(),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        let out = Bash::default().call(args, &empty).await;
        let inherited = std::env::var("AGENT_BROWSER_SESSION").unwrap_or_default();
        assert_eq!(out, Ok(format!("[{inherited}]\n")));
    }

    #[tokio::test]
    async fn uses_configured_limits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        let bash = Bash::new(BashConfig {
            default_timeout_ms: 50,
            max_output_chars: 3,
            rtk: false,
            ..BashConfig::default()
        });
        let description = bash.spec().description;
        assert!(
            description.contains("50ms if not specified"),
            "{description}"
        );
        assert!(description.contains("up to 30 min"), "{description}");
        let out = bash
            .call(
                json!({ "command": "printf abcdef", "description": "t" }),
                &ctx,
            )
            .await;
        assert_eq!(out, Ok("ab\n[… 3 chars cut …]\nf".to_string()));
        let out = bash
            .call(json!({ "command": "sleep 5", "description": "t" }), &ctx)
            .await;
        assert!(out.is_err_and(|e| e.contains("timeout 50 ms")));
    }

    #[test]
    fn the_timeout_ends_before_the_tool_ceiling() {
        let bash = Bash::new(BashConfig {
            max_timeout_ms: 3_600_000,
            rtk: false,
            ..BashConfig::default()
        });
        let ceiling = Some(Duration::from_secs(900));

        let limit = |ms, ceiling| Limit { ms, ceiling };

        assert_eq!(bash.limit(Some(1_800_000), ceiling), limit(895_000, true));
        assert_eq!(bash.limit(Some(60_000), ceiling), limit(60_000, false));
        assert_eq!(bash.limit(Some(1_800_000), None), limit(1_800_000, false));
        // Never under the minimum, however low the ceiling.
        let low = Some(Duration::from_secs(2));
        assert_eq!(bash.limit(Some(60_000), low), limit(MIN_TIMEOUT_MS, true));
    }

    #[tokio::test]
    async fn a_command_past_the_tool_ceiling_times_out_with_its_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext {
            tool_timeout: Some(BEFORE_CEILING + Duration::from_secs(1)),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        let bash = Bash::new(BashConfig {
            rtk: false,
            ..BashConfig::default()
        });

        let out = bash
            .call(
                json!({ "command": "echo early; sleep 30", "timeout_ms": 60_000, "description": "t" }),
                &ctx,
            )
            .await;

        let out = out.expect_err("the command was stopped");
        assert!(out.starts_with("command terminated after 1000 ms"), "{out}");
        assert!(out.ends_with("\n\nearly\n"), "{out}");
        assert!(out.contains("the monitor tool"), "{out}");
        assert!(!out.contains("retry with a larger timeout"), "{out}");
    }

    #[tokio::test]
    async fn runs_what_rtk_rewrites_the_command_to() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        let bash = Bash {
            rtk: Some(rtk::tests::fake(dir.path(), "echo 'echo b'")),
            ..Bash::default()
        };
        assert!(bash.spec().description.contains("rtk recall"));
        let out = bash
            .call(json!({ "command": "echo a", "description": "t" }), &ctx)
            .await;
        assert_eq!(out, Ok("b\n\n\n(ran as `echo b`)".to_string()));
    }

    #[test]
    fn rtk_is_off_when_the_config_says_so_and_for_the_user() {
        let off = Bash::new(BashConfig {
            rtk: false,
            ..BashConfig::default()
        });
        assert!(off.rtk.is_none());
        assert!(!off.spec().description.contains("rtk"));
        assert!(Bash::untimed(BashConfig::default()).rtk.is_none());
    }

    #[tokio::test]
    async fn untimed_runs_past_the_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        let bash = Bash::untimed(BashConfig {
            default_timeout_ms: 50,
            max_timeout_ms: 50,
            ..BashConfig::default()
        });
        let out = bash
            .call(json!({ "command": "sleep 0.3; echo done" }), &ctx)
            .await;
        assert_eq!(out, Ok("done\n".to_string()));
    }

    #[tokio::test]
    async fn a_too_short_timeout_is_raised_to_the_minimum() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        let out = quick(50)
            .call(
                json!({ "command": "sleep 0.2; echo hi", "timeout_ms": 0, "description": "t" }),
                &ctx,
            )
            .await;
        assert_eq!(out, Ok("hi\n".to_string()));
    }

    #[tokio::test]
    async fn timeout_keeps_output_so_far() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        let out = quick(200)
            .call(
                json!({ "command": "echo early; sleep 5", "description": "t" }),
                &ctx,
            )
            .await;
        let out = out.expect_err("timed out");
        assert!(
            out.starts_with("command terminated after exceeding timeout 200 ms"),
            "{out}"
        );
        assert!(
            out.ends_with(" retry with a larger timeout.\n\nearly\n"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn background_process_does_not_block() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        let started = std::time::Instant::now();
        let out = Bash::default()
            .call(
                json!({ "command": "sleep 30 & echo $! > pid; echo hi", "timeout_ms": 10_000, "description": "t" }),
                &ctx,
            )
            .await;
        let pid = std::fs::read_to_string(dir.path().join("pid")).expect("pid file");
        // It outlives the call, but not the test.
        let _ = std::process::Command::new("kill").arg(pid.trim()).status();
        assert_eq!(out, Ok("hi\n".to_string()));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_failed_command_leaves_nothing_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        let out = Bash::default()
            .call(
                json!({ "command": "sh -c 'sleep 60 & echo $! > pid; exit 1'", "description": "t" }),
                &ctx,
            )
            .await;
        assert_eq!(out, Ok("(exit code 1)".to_string()));
        let pid = std::fs::read_to_string(dir.path().join("pid")).expect("pid file");
        assert_process_gone(&pid).await;
    }

    #[tokio::test]
    async fn a_successful_command_leaves_its_background_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        let out = Bash::default()
            .call(
                json!({ "command": "sh -c 'sleep 60 & echo $! > pid; exit 0'", "description": "t" }),
                &ctx,
            )
            .await;
        assert_eq!(out, Ok("(no output)".to_string()));
        let pid = std::fs::read_to_string(dir.path().join("pid")).expect("pid file");
        let pid = pid.trim();
        let alive = std::process::Command::new("kill")
            .args(["-0", pid])
            .status()
            .expect("run kill")
            .success();
        // Ours to clean up either way, so no sleep outlives the test.
        let _ = std::process::Command::new("kill").arg(pid).status();
        assert!(alive, "the background sleep {pid} died with the command");
    }

    #[tokio::test]
    async fn timeout_kills_background_processes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        let out = quick(2_000)
            .call(
                json!({ "command": "sleep 30 & echo $! > pid; sleep 30", "description": "t" }),
                &ctx,
            )
            .await;
        assert!(out.is_err());
        let pid = std::fs::read_to_string(dir.path().join("pid")).expect("pid file");
        assert_process_gone(&pid).await;
    }

    #[tokio::test]
    async fn a_cancelled_call_answers_with_what_the_command_printed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let token = tokio_util::sync::CancellationToken::new();
        let ctx = ToolContext {
            output: OutputSink::new(tx, "1".into()),
            cancel: nth_protocol::Cancel::new(token.clone()),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        let bash = Bash::new(BashConfig {
            rtk: false,
            ..BashConfig::default()
        });
        let call = bash.call(
            json!({ "command": "sleep 30 & echo $! > pid; echo one; echo two; wait", "description": "t" }),
            &ctx,
        );
        tokio::pin!(call);
        let streamed = async {
            let mut streamed = String::new();
            while !streamed.ends_with("two\n") {
                streamed.push_str(&next_text(&mut rx).await);
            }
            streamed
        };
        tokio::select! {
            text = streamed => assert_eq!(text, "one\ntwo\n"),
            result = &mut call => panic!("exited before cancellation: {result:?}"),
        }
        assert!(ctx.cancel.heeded(), "the loop would wait for it");

        token.cancel();
        let out = tokio::time::timeout(DEADLINE, call)
            .await
            .expect("settles itself");

        assert_eq!(out, Err(format!("{INTERRUPTED}\n\none\ntwo\n")));
        let pid = std::fs::read_to_string(dir.path().join("pid")).expect("pid file");
        assert_process_gone(&pid).await;
    }

    #[tokio::test]
    async fn a_cancelled_call_that_printed_nothing_is_interrupted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let token = tokio_util::sync::CancellationToken::new();
        let ctx = ToolContext {
            cancel: nth_protocol::Cancel::new(token.clone()),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        let bash = Bash::new(BashConfig {
            rtk: false,
            ..BashConfig::default()
        });
        let call = bash.call(json!({ "command": "sleep 30", "description": "t" }), &ctx);
        tokio::pin!(call);
        tokio::select! {
            () = async { while !ctx.cancel.heeded() { tokio::time::sleep(Duration::from_millis(10)).await } } => {}
            result = &mut call => panic!("exited before cancellation: {result:?}"),
        }
        token.cancel();
        let out = tokio::time::timeout(DEADLINE, call).await.expect("settles");
        assert_eq!(out, Err(INTERRUPTED.to_string()));
    }

    #[tokio::test]
    async fn dropping_a_running_call_kills_its_processes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let ctx = ToolContext {
            output: OutputSink::new(tx, "1".into()),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        let bash = Bash::new(BashConfig {
            rtk: false,
            ..BashConfig::default()
        });
        {
            let call = bash.call(
                json!({ "command": "sleep 30 & echo $! > pid; echo ready; wait", "description": "t" }),
                &ctx,
            );
            tokio::pin!(call);
            tokio::select! {
                text = next_text(&mut rx) => assert_eq!(text, "ready\n"),
                result = &mut call => panic!("exited before cancellation: {result:?}"),
            }
        }
        let pid = std::fs::read_to_string(dir.path().join("pid")).expect("pid file");
        assert_process_gone(&pid).await;
    }
}
