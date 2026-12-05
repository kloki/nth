mod stdin;

use std::{
    collections::VecDeque,
    path::Path,
    pin::Pin,
    process::Stdio,
    time::{Duration, Instant},
};

use futures::{FutureExt, future::BoxFuture};
use nth_protocol::{
    MonitorEnd, MonitorEvent, MonitorId, Monitors, Registered, StoppedBy, Stream, Tool,
    ToolContext, ToolResult, ToolSpec,
};
use serde::Deserialize;
use serde_json::json;
pub use stdin::MonitorInput;
use tokio::{
    fs::File,
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Child,
};

use self::stdin::{Echo, Input, Writer};
use crate::{
    command_output::Cleaner,
    process::{self, DRAIN, KillGroupOnDrop, MIN_TIMEOUT_MS, kill_group},
};

const DEFAULT_TIMEOUT_MS: u64 = 300_000;
/// The tool's name, and its stop's: bash moves a command to the background
/// only for an agent that may use both.
pub(crate) const NAME: &str = "monitor";
pub(crate) const STOP_NAME: &str = "monitor_stop";

/// The longest a monitor runs, and a bash command moved to the background.
pub(crate) const MAX_TIMEOUT_MS: u64 = 1_800_000;

/// More combined output lines than this within [`FLOOD_WINDOW`] stop the monitor.
const FLOOD_LINES: usize = 100;
const FLOOD_WINDOW: Duration = Duration::from_secs(10);

/// Leaves a command running in the background and hands its stdout lines to
/// the model as they come.
pub struct Monitor;

#[derive(Deserialize)]
struct Args {
    command: String,
    description: String,
    timeout_ms: Option<u64>,
    #[serde(default)]
    stdin: bool,
}

impl Tool for Monitor {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME,
            description: include_str!("description.txt").into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command or script. Each stdout line is an event; exit ends the watch." },
                    "description": { "type": "string", "description": "Short description of what you are monitoring, shown in every notice." },
                    "timeout_ms": { "type": "integer", "minimum": MIN_TIMEOUT_MS, "maximum": MAX_TIMEOUT_MS, "description": "Kill the monitor after this deadline. Default 300000." },
                    "stdin": { "type": "boolean", "description": "Keep the command's stdin open so you can write to it with monitor_input, as for a REPL or a prompt. Default false: it reads end-of-input at once." }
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
            process::reject_old_timeout(&args)?;
            let args: Args = nth_protocol::parse_args(args)?;
            if !ctx.monitors.reaches_front_end() {
                return Err("there is no front-end to deliver monitor events to in this session; use bash and wait for the command instead".into());
            }
            let timeout = Duration::from_millis(
                args.timeout_ms
                    .unwrap_or(DEFAULT_TIMEOUT_MS)
                    .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS),
            );
            let mut command = process::shell(&args.command, &ctx.cwd, &ctx.session);
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            // Only on request: a command that reads stdin would otherwise
            // wait on it forever rather than read end-of-input.
            if args.stdin {
                if let Some(refused) = stdin::refused(ctx) {
                    return Err(refused);
                }
                command.stdin(Stdio::piped());
            }
            let mut child = command
                .spawn()
                .map_err(|e| format!("failed to start bash: {e}"))?;
            // Armed before anything can fail: a command whose watch never
            // starts is killed with everything it started, where dropping
            // the child alone would reach only bash.
            let abandoned = KillGroupOnDrop(child.id());
            let (writes, input) = match args.stdin {
                true => {
                    let (writes, input) = Input::open(&mut child)?;
                    (Some(writes), Some(input))
                }
                false => (None, None),
            };
            let registered = ctx
                .monitors
                .register(&args.description, &args.command, writes)
                .await
                .ok_or("the front-end is gone")?;
            let id = registered.id;
            let (log, log_note) = match open_log(&registered.log).await {
                Ok(file) => (Some(file), format!("The full output, stderr included, is in {}, each line once it ends (a progress bar's once it ends its line or the monitor ends); read it if you need output before a notice arrives.", registered.log.display())),
                Err(e) => (None, format!("Its output is not logged: {e}.")),
            };
            tokio::spawn(watch(
                ctx.monitors.clone(),
                registered,
                child,
                abandoned,
                input,
                log,
                timeout,
            ));
            let stdin_note = match args.stdin {
                true => " Write to its stdin with monitor_input.",
                false => "",
            };
            Ok(format!(
                "Started monitor {id} (\"{}\"), for at most {}s. Each stdout line reaches you as a notice. Do not sleep or poll for it. {log_note}{stdin_note} Stop it with monitor_stop.",
                args.description,
                timeout.as_secs()
            ))
        }
        .boxed()
    }
}

pub(crate) async fn open_log(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    File::create(path).await
}

/// Runs until the command exits, the timeout, a stop, a flood or the
/// front-end leaving, and reports how it ended. Everything the command
/// started dies with it unless it exited by itself: then, as with bash,
/// what it put in the background lives on if it succeeded, and is ended
/// (`process::end_group`) if it failed. `input` is the command's stdin
/// and the model's writes to it, for a command started with it open.
async fn watch(
    monitors: Monitors,
    registered: Registered,
    mut child: Child,
    mut abandoned: KillGroupOnDrop,
    input: Option<Input>,
    log: Option<File>,
    timeout: Duration,
) {
    let Registered { id, stop, .. } = registered;
    let mut out = child.stdout.take().map(Pipe::new);
    let mut err = child.stderr.take().map(Pipe::new);
    let (writer, mut echoes, held) = match input {
        Some(input) => {
            let held = input.held();
            let (writer, echoes) = Writer::spawn(monitors.clone(), id, input);
            (Some(writer), Some(echoes), Some(held))
        }
        None => (None, None, None),
    };
    let mut watch = Watch {
        monitors: &monitors,
        id,
        log,
        started: Instant::now(),
        events: 0,
        recent: VecDeque::new(),
    };
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    let end = loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break MonitorEnd::Stopped(monitors.stopped_by(id)),
            _ = &mut deadline => break MonitorEnd::TimedOut { after_ms: timeout.as_millis() as u64 },
            // Before the output, which may answer it.
            echo = stdin::echoed(&mut echoes) => {
                if let Some(end) = watch.echo(echo).await {
                    break end;
                }
            }
            line = next_line(&mut out) => match line {
                Some(line) => {
                    if let Some(end) = watch.line(line, Stream::Stdout).await {
                        break end;
                    }
                }
                None => out = None,
            },
            line = next_line(&mut err) => match line {
                Some(line) => {
                    if let Some(end) = watch.line(line, Stream::Stderr).await {
                        break end;
                    }
                }
                None => err = None,
            },
            // Waits for bash rather than for its pipes to close, which
            // processes it put in the background can delay forever.
            status = child.wait() => {
                let failed = !status.as_ref().is_ok_and(std::process::ExitStatus::success);
                let status = status.ok().map(end_of);
                let drained = tokio::time::timeout(DRAIN, async {
                    // Written before the command's last output, which may
                    // answer it.
                    while let Some(echo) = echoes.as_mut().and_then(|echoes| echoes.try_recv().ok()) {
                        if let Some(end) = watch.echo(echo).await { return Some(end); }
                    }
                    while let Some(line) = next_line(&mut out).await {
                        if let Some(end) = watch.line(line, Stream::Stdout).await { return Some(end); }
                    }
                    while let Some(line) = next_line(&mut err).await {
                        if let Some(end) = watch.line(line, Stream::Stderr).await { return Some(end); }
                    }
                    None
                });
                let drained_end = drained.await.ok().flatten();
                // What a command that succeeded left in the background was
                // meant to outlive it; a failed one's goes, as bash's does.
                if failed && let Some(pid) = abandoned.0 {
                    process::end_group(pid).await;
                }
                abandoned.0 = None;
                break drained_end
                    .unwrap_or(status.unwrap_or(MonitorEnd::Exited(None)));
            }
        }
    };
    // The writer stops before anything else, before the command is killed:
    // a write it still waits on is cut short rather than failing on a pipe
    // the kill closed, and nothing is written or echoed after this, so the
    // drain below has a fixed end. The held handle keeps the pipe open.
    if let Some(writer) = writer {
        writer.stop().await;
    }
    if abandoned.0.is_some() {
        // Stopped, timed out or flooded: the command and all it started go.
        kill_group(&child);
        abandoned.0 = None;
    }
    // Only now may the pipe close: a command killed above never reads
    // end-of-input after a write cut short, and one that exited by itself
    // leaves what it put in the background to read it, as bash would.
    if let Some(held) = held {
        held.release();
    }
    // A line that never ended, such as the latest redraw of a bar, is the
    // last thing the command said: it goes out as the close of a pipe
    // would send it, past the flood guard, since the watch is over anyway.
    if let Some(line) = unfinished(&mut out) {
        watch.last_line(line, Stream::Stdout).await;
    }
    if let Some(line) = unfinished(&mut err) {
        watch.last_line(line, Stream::Stderr).await;
    }
    // Every write the writer answered shows in the log and the tab, also
    // one written as the command ended.
    if let Some(echoes) = &mut echoes {
        while let Some(echo) = echoes.recv().await {
            watch.echo(echo).await;
        }
    }
    let events = watch.events;
    watch.write_log(&format!("{end}")).await;
    watch.flush_log().await;
    monitors
        .event(MonitorEvent::Ended { id, end, events })
        .await;
}

/// A line longer than this is cut where it reaches it and marked, and what
/// follows starts the next line: a command that never ends a line must not
/// grow one without bound. A redraw is cut the same way, so of a redraw
/// longer than this the first `MAX_LINE_BYTES` go out as a line and the
/// rest is replaced by the next redraw.
const MAX_LINE_BYTES: usize = 4096;

/// One of the command's pipes with the start of a line that has not ended
/// yet. The line is kept here rather than in the reading future, which the
/// `select!` drops whenever another arm wins: a half-read line must survive
/// that, or stdout loses bytes every time stderr speaks first.
struct Pipe<R> {
    reader: BufReader<R>,
    partial: Vec<u8>,
    cleaner: Cleaner,
    /// The last byte read was a `\r`, held back: a `\n` next makes it a
    /// `\r\n` that ends the line, anything else a redraw.
    pending_cr: bool,
    /// The line so far was replaced by a redraw, so if nothing is left of
    /// it at its end it is no line at all.
    redrawn: bool,
}

impl<R: tokio::io::AsyncRead + Unpin> Pipe<R> {
    fn new(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
            partial: Vec::new(),
            cleaner: Cleaner::default(),
            pending_cr: false,
            redrawn: false,
        }
    }
}

/// How a reaped command ended: its exit code, or the signal that killed
/// it, which has no code.
pub(crate) fn end_of(status: std::process::ExitStatus) -> MonitorEnd {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return MonitorEnd::Killed(signal);
    }
    MonitorEnd::Exited(status.code())
}

/// The next line from a pipe, without its end; `None` once it is closed,
/// and forever after, so a closed pipe's `select!` arm sleeps. A line ends
/// at `\n` or `\r\n`. A lone `\r` is how a progress bar redraws itself: what
/// follows replaces the line so far, so a bar arrives as its latest state
/// in one line rather than as a line per redraw, which would trip the flood
/// guard and stop a monitor that only waits for the bar to finish.
async fn next_line<R: tokio::io::AsyncRead + Unpin>(pipe: &mut Option<Pipe<R>>) -> Option<String> {
    let Some(Pipe {
        reader,
        partial,
        cleaner,
        pending_cr,
        redrawn,
    }) = pipe
    else {
        return std::future::pending().await;
    };
    // `fill_buf` and `consume` rather than `read_until`, so that between
    // two awaits every byte taken from the reader is already in `partial`.
    loop {
        let available: &[u8] = match reader.fill_buf().await {
            Ok([]) | Err(_) if partial.is_empty() => return None,
            // Closed with a line still unfinished: that is the last line.
            Ok([]) | Err(_) => &[],
            Ok(available) => available,
        };
        if std::mem::take(pending_cr) {
            match available.first() {
                Some(b'\n') => {
                    Pin::new(&mut *reader).consume(1);
                    match finish_line(partial, cleaner, redrawn) {
                        Some(line) => return Some(line),
                        None => continue,
                    }
                }
                Some(_) => redraw(partial, cleaner, redrawn),
                // Closed: the latest redraw is the last line.
                None => {}
            }
        }
        let end = available.iter().position(|&b| b == b'\n' || b == b'\r');
        let content = end.unwrap_or(available.len());
        if partial.len() + content > MAX_LINE_BYTES {
            let room = MAX_LINE_BYTES - partial.len();
            partial.extend_from_slice(&available[..room]);
            Pin::new(&mut *reader).consume(room);
            // Marked after cleaning, so a cut inside an escape sequence
            // cannot swallow the mark; the cleaner keeps that sequence's
            // state, and a split character's, for the next line.
            let line = finish_line(partial, cleaner, redrawn).unwrap_or_default();
            return Some(line + "…");
        }
        let taken = match end {
            None if available.is_empty() => {
                return finish_line(partial, cleaner, redrawn);
            }
            None => {
                let taken = available.len();
                partial.extend_from_slice(available);
                Pin::new(&mut *reader).consume(taken);
                continue;
            }
            Some(i) if available[i] == b'\n' => i + 1,
            Some(i) => match available.get(i + 1) {
                Some(b'\n') => i + 2,
                Some(_) => {
                    partial.extend_from_slice(&available[..i]);
                    Pin::new(&mut *reader).consume(i + 1);
                    redraw(partial, cleaner, redrawn);
                    continue;
                }
                // Whether it is a `\r\n` or a redraw shows with the next read.
                None => {
                    partial.extend_from_slice(&available[..i]);
                    Pin::new(&mut *reader).consume(i + 1);
                    *pending_cr = true;
                    continue;
                }
            },
        };
        partial.extend_from_slice(&available[..taken]);
        Pin::new(&mut *reader).consume(taken);
        if let Some(line) = finish_line(partial, cleaner, redrawn) {
            return Some(line);
        }
    }
}

/// What a pipe holds of a line that has not ended, for a watch that ends
/// before the line does.
fn unfinished<R>(pipe: &mut Option<Pipe<R>>) -> Option<String> {
    let Pipe {
        partial,
        cleaner,
        redrawn,
        ..
    } = pipe.as_mut()?;
    if partial.is_empty() {
        return None;
    }
    finish_line(partial, cleaner, redrawn)
}

/// A `\r` replaced the line so far. Its bytes still go through the cleaner,
/// whose state must follow the whole stream.
fn redraw(partial: &mut Vec<u8>, cleaner: &mut Cleaner, redrawn: &mut bool) {
    cleaner.push(&std::mem::take(partial));
    *redrawn = true;
}

/// The line in `partial`, cleaned of escapes and its end, leaving `partial`
/// empty for the next one; `None` when redraws left nothing of it.
fn finish_line(partial: &mut Vec<u8>, cleaner: &mut Cleaner, redrawn: &mut bool) -> Option<String> {
    let mut line = cleaner.push(&std::mem::take(partial));
    if line.ends_with(b"\n") {
        line.pop();
    }
    if line.ends_with(b"\r") {
        line.pop();
    }
    if std::mem::take(redrawn) && line.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&line).into_owned())
}

struct Watch<'a> {
    monitors: &'a Monitors,
    id: MonitorId,
    log: Option<File>,
    started: Instant,
    /// Stdout lines so far.
    events: usize,
    /// When output lines within the flood window came.
    recent: VecDeque<Instant>,
}

impl Watch<'_> {
    /// Logs and reports one line; the monitor's end when it should stop.
    async fn line(&mut self, line: String, stream: Stream) -> Option<MonitorEnd> {
        if stream == Stream::Stdout {
            self.events += 1;
        }
        let now = Instant::now();
        self.recent.push_back(now);
        while self
            .recent
            .front()
            .is_some_and(|&t| now.duration_since(t) > FLOOD_WINDOW)
        {
            self.recent.pop_front();
        }
        if self.recent.len() > FLOOD_LINES {
            return Some(MonitorEnd::Flooded);
        }
        self.send(line, stream).await
    }

    /// Logs and reports a line left when the watch ended, which no flood
    /// can stop any more.
    async fn last_line(&mut self, line: String, stream: Stream) {
        if stream == Stream::Stdout {
            self.events += 1;
        }
        self.send(line, stream).await;
    }

    /// Logs and reports what the model wrote to stdin, past the flood
    /// guard: the model wrote it, so it is no flood of the command's.
    async fn echo(&mut self, echo: Echo) -> Option<MonitorEnd> {
        for line in echo {
            if let Some(end) = self.send(line, Stream::Stdin).await {
                return Some(end);
            }
        }
        None
    }

    async fn send(&mut self, line: String, stream: Stream) -> Option<MonitorEnd> {
        let prefix = match stream {
            Stream::Stdout => "",
            Stream::Stderr => "stderr: ",
            Stream::Stdin => "stdin: ",
        };
        self.write_log(&format!("{prefix}{line}")).await;
        let output = MonitorEvent::Output {
            id: self.id,
            line,
            stream,
        };
        if !self.monitors.event(output).await {
            return Some(MonitorEnd::Stopped(StoppedBy::Exit));
        }
        None
    }

    /// One line in the log, stamped with the time since the start. A log
    /// that fails to write is given up rather than ending the watch.
    async fn write_log(&mut self, text: &str) {
        let Some(log) = &mut self.log else { return };
        let elapsed = self.started.elapsed().as_secs_f64();
        let entry = format!("[{elapsed:>9.3}s] {text}\n");
        if log.write_all(entry.as_bytes()).await.is_err() {
            self.log = None;
        }
    }

    /// Waits for the log's writes to land: a tokio `File` hands each write
    /// to a background task, so without this whoever reads the log on
    /// `Ended` can miss its last lines.
    async fn flush_log(&mut self) {
        if let Some(log) = &mut self.log {
            let _ = log.flush().await;
        }
    }
}

/// Stops a monitor the model started.
pub struct MonitorStop;

#[derive(Deserialize)]
struct StopArgs {
    id: MonitorId,
}

impl Tool for MonitorStop {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: STOP_NAME,
            description: include_str!("stop.txt").into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "minimum": 1, "description": "The monitor's id, from the monitor tool's result" }
                },
                "required": ["id"]
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: serde_json::Value,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolResult> {
        async move {
            let StopArgs { id } = nth_protocol::parse_args(args)?;
            if ctx.monitors.stop(id, StoppedBy::Model) {
                Ok(format!("Stopped monitor {id}."))
            } else {
                Err(format!("there is no running monitor {id}"))
            }
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;

    pub(super) struct Fixture {
        pub(super) dir: tempfile::TempDir,
        pub(super) ctx: ToolContext,
        pub(super) events: mpsc::Receiver<MonitorEvent>,
    }

    pub(super) fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, events) = mpsc::channel(256);
        let ctx = ToolContext {
            monitors: Monitors::new(tx, dir.path().join("logs")),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        Fixture { dir, ctx, events }
    }

    pub(super) async fn start(ctx: &ToolContext, command: &str, timeout_ms: u64) -> ToolResult {
        let args = json!({ "command": command, "description": "test", "timeout_ms": timeout_ms });
        Monitor.call(args, ctx).await
    }

    /// Everything the monitor reports until it ends.
    pub(super) async fn until_ended(
        events: &mut mpsc::Receiver<MonitorEvent>,
    ) -> Vec<MonitorEvent> {
        let mut seen = Vec::new();
        while let Some(event) = events.recv().await {
            let ended = matches!(event, MonitorEvent::Ended { .. });
            seen.push(event);
            if ended {
                break;
            }
        }
        seen
    }

    pub(super) fn stdout(seen: &[MonitorEvent]) -> Vec<&str> {
        seen.iter()
            .filter_map(|e| match e {
                MonitorEvent::Output {
                    line,
                    stream: Stream::Stdout,
                    ..
                } => Some(line.as_str()),
                _ => None,
            })
            .collect()
    }

    pub(super) fn end(seen: &[MonitorEvent]) -> (MonitorEnd, usize) {
        match seen.last() {
            Some(MonitorEvent::Ended { end, events, .. }) => (*end, *events),
            other => panic!("not ended: {other:?}"),
        }
    }

    #[tokio::test]
    async fn streams_stdout_lines_until_the_command_exits() {
        let mut f = fixture();
        let result = start(&f.ctx, "echo one; echo oops >&2; echo two; exit 3", 10_000)
            .await
            .expect("starts");
        assert!(
            result.starts_with("Started monitor 1 (\"test\")"),
            "{result}"
        );
        assert!(result.contains("logs/1.log"), "{result}");

        let seen = until_ended(&mut f.events).await;
        assert!(matches!(seen[0], MonitorEvent::Started { id: 1, .. }));
        assert_eq!(stdout(&seen), ["one", "two"]);
        assert_eq!(end(&seen), (MonitorEnd::Exited(Some(3)), 2));

        let log = std::fs::read_to_string(f.dir.path().join("logs/1.log")).expect("log");
        assert!(log.contains("] one\n"), "{log}");
        assert!(log.contains("] stderr: oops\n"), "{log}");
        assert!(log.contains("] exited with code 3\n"), "{log}");
        assert_eq!(f.ctx.monitors.running(), 0);
    }

    #[tokio::test]
    async fn a_line_interrupted_by_stderr_arrives_whole() {
        let mut f = fixture();
        // Stdout starts a line, stderr wins the next `select!`, then stdout
        // finishes the line.
        let command =
            "printf par; sleep 0.1; echo oops >&2; sleep 0.1; echo tial; printf 'no newline'";
        start(&f.ctx, command, 10_000).await.expect("starts");
        let seen = until_ended(&mut f.events).await;
        assert_eq!(stdout(&seen), ["partial", "no newline"]);
        assert_eq!(end(&seen), (MonitorEnd::Exited(Some(0)), 2));
    }

    #[tokio::test]
    async fn a_progress_bar_arrives_as_its_latest_redraw() {
        let mut f = fixture();
        // A lone `\r` redraws, also when what follows comes in a later
        // read; a `\r\n` is one end, also split across reads; a line only
        // redraws emptied is none; at the close the latest redraw is the
        // last line.
        let command = [
            r"printf 'a\rb\rc\n'",
            r"printf 'd\r\ne\n'",
            r"printf 'f\r'; sleep 0.1; printf '\ng\n'",
            r"printf 'h\r'; sleep 0.1; printf 'i\n'",
            r"printf '\r\r\nj\n'",
            r"printf 'k\r'",
        ]
        .join("; ");
        start(&f.ctx, &command, 10_000).await.expect("starts");
        let seen = until_ended(&mut f.events).await;
        assert_eq!(stdout(&seen), ["c", "d", "e", "f", "g", "i", "j", "k"]);

        // A thousand redraws, far past the cap together: one line, no flood.
        let mut f = fixture();
        let command = r"for i in $(seq 1000); do printf '\r%0100d' $i; done; echo";
        start(&f.ctx, command, 10_000).await.expect("starts");
        let seen = until_ended(&mut f.events).await;
        assert_eq!(stdout(&seen), [format!("{:0100}", 1000)]);
        assert_eq!(end(&seen), (MonitorEnd::Exited(Some(0)), 1));

        let mut f = fixture();
        let command = r"head -c 10240 /dev/zero | tr '\0' x; echo; echo after";
        start(&f.ctx, command, 10_000).await.expect("starts");
        let seen = until_ended(&mut f.events).await;
        let cut = format!("{}…", "x".repeat(MAX_LINE_BYTES));
        let rest = "x".repeat(10240 - 2 * MAX_LINE_BYTES);
        assert_eq!(stdout(&seen), [&cut, &cut, &rest, "after"]);
    }

    #[tokio::test]
    async fn a_redraw_reaches_the_cleaner_even_when_replaced() {
        let mut f = fixture();
        // The cut leaves the cleaner inside the colour sequence, which the
        // replaced redraw finishes; without it, `o` would end the sequence.
        let command = r"head -c 4095 /dev/zero | tr '\0' x; printf '\033[31m\rok\n'";
        start(&f.ctx, command, 10_000).await.expect("starts");
        let seen = until_ended(&mut f.events).await;
        let cut = format!("{}…", "x".repeat(4095));
        assert_eq!(stdout(&seen), [cut.as_str(), "ok"]);
    }

    #[tokio::test]
    async fn the_latest_redraw_arrives_when_the_watch_ends_first() {
        let mut f = fixture();
        start(
            &f.ctx,
            r"printf '\rone\rtwo'; printf 'oops\r' >&2; sleep 30",
            1_000,
        )
        .await
        .expect("starts");
        let seen = until_ended(&mut f.events).await;
        assert_eq!(stdout(&seen), ["two"]);
        assert_eq!(end(&seen), (MonitorEnd::TimedOut { after_ms: 1_000 }, 1));
        let log = std::fs::read_to_string(f.dir.path().join("logs/1.log")).expect("log");
        assert!(log.contains("] two\n"), "{log}");
        assert!(log.contains("] stderr: oops\n"), "{log}");
    }

    /// Through `kill -0`, as macOS has no `/proc`.
    fn alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .status()
            .expect("run kill")
            .success()
    }

    #[tokio::test]
    async fn background_processes_outlive_a_natural_exit() {
        let mut f = fixture();
        let pid_file = f.dir.path().join("pid");
        let command = format!("sleep 30 & echo $! > {}; echo started", pid_file.display());
        start(&f.ctx, &command, 10_000).await.expect("starts");
        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen), (MonitorEnd::Exited(Some(0)), 1));

        let pid = std::fs::read_to_string(&pid_file).expect("pid");
        let pid = pid.trim();
        let alive = alive(pid);
        // Our business is over either way; the sleep must not linger past
        // the test.
        let _ = std::process::Command::new("kill").arg(pid).status();
        assert!(alive, "the background sleep {pid} died with the monitor");
    }

    #[tokio::test]
    async fn a_failed_commands_background_processes_end_with_it() {
        let mut f = fixture();
        let pid_file = f.dir.path().join("pid");
        let command = format!("sleep 30 & echo $! > {}; exit 1", pid_file.display());
        start(&f.ctx, &command, 10_000).await.expect("starts");
        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen), (MonitorEnd::Exited(Some(1)), 0));

        let pid = std::fs::read_to_string(&pid_file).expect("pid");
        crate::process::tests::assert_process_gone(&pid).await;
    }

    #[tokio::test]
    async fn times_out() {
        let mut f = fixture();
        start(&f.ctx, "sleep 30", 1_000).await.expect("starts");
        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen), (MonitorEnd::TimedOut { after_ms: 1_000 }, 0));
    }

    #[tokio::test]
    async fn a_monitor_killed_by_a_signal_says_so() {
        let mut f = fixture();
        start(&f.ctx, "echo up; kill -9 $$", 10_000)
            .await
            .expect("starts");
        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen), (MonitorEnd::Killed(9), 1));
        assert_eq!(MonitorEnd::Killed(9).to_string(), "killed by signal 9");
        let log = std::fs::read_to_string(f.dir.path().join("logs/1.log")).expect("log");
        assert!(log.contains("] killed by signal 9\n"), "{log}");
    }

    #[tokio::test]
    async fn stops_a_flood() {
        let mut f = fixture();
        start(&f.ctx, "yes", 10_000).await.expect("starts");
        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen).0, MonitorEnd::Flooded);
    }

    #[tokio::test]
    async fn stderr_and_mixed_floods_stop_the_monitor() {
        for command in [
            "while :; do echo err >&2; done",
            "while :; do echo out; echo err >&2; done",
        ] {
            let mut f = fixture();
            start(&f.ctx, command, 10_000).await.unwrap();
            let seen = tokio::time::timeout(Duration::from_secs(10), until_ended(&mut f.events))
                .await
                .unwrap();
            assert_eq!(end(&seen).0, MonitorEnd::Flooded);
            assert_eq!(
                seen.iter()
                    .filter(|e| matches!(e, MonitorEvent::Ended { .. }))
                    .count(),
                1
            );
            assert_eq!(f.ctx.monitors.running(), 0);
            assert!(f.events.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn monitor_output_and_log_are_cleaned_per_pipe() {
        let mut f = fixture();
        start(
            &f.ctx,
            "printf '\\033[31mhello\\033[0m\\t€\\n'; printf '\\033]0;title\\007oops\\n' >&2",
            10_000,
        )
        .await
        .unwrap();
        let seen = until_ended(&mut f.events).await;
        assert_eq!(stdout(&seen), ["hello\t€"]);
        let log = std::fs::read_to_string(f.dir.path().join("logs/1.log")).unwrap();
        assert!(log.contains("stderr: oops"));
        assert!(!log.contains('\x1b'));
    }

    #[tokio::test]
    async fn monitor_stop_kills_the_whole_group() {
        let mut f = fixture();
        let pid_file = f.dir.path().join("pid");
        let command = format!(
            "sleep 30 & echo $! > {}; echo started; wait",
            pid_file.display()
        );
        start(&f.ctx, &command, 10_000).await.expect("starts");
        // Started, then the first line: the child is up.
        f.events.recv().await;
        f.events.recv().await;
        let pid = std::fs::read_to_string(&pid_file).expect("pid");

        let stopped = MonitorStop.call(json!({ "id": 1 }), &f.ctx).await;
        assert_eq!(stopped, Ok("Stopped monitor 1.".into()));
        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen).0, MonitorEnd::Stopped(StoppedBy::Model));

        // Killed, it lingers until init reaps it.
        for _ in 0..50 {
            if !alive(pid.trim()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!alive(pid.trim()), "the background sleep is killed too");
        let again = MonitorStop.call(json!({ "id": 1 }), &f.ctx).await;
        assert_eq!(again, Err("there is no running monitor 1".into()));
    }

    #[tokio::test]
    async fn headless_cannot_monitor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        let out = start(&ctx, "echo hi", 1_000).await;
        assert!(out.expect_err("headless").contains("no front-end"));
    }
}
