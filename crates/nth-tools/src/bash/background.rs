//! A command still running at its timeout moves to the background rather
//! than lose the work it did: a quiet monitor, which writes the command's
//! output to its log and reports only how it ends. Per-line notices would
//! not do: bash merges stderr into stdout, a build prints thousands of
//! lines, and the monitor's flood guard would stop it.

use std::{io, path::Path, time::Duration};

use nth_protocol::{MonitorEnd, MonitorEvent, MonitorId, Monitors, Registered};
use tempfile::TempPath;
use tokio::{
    fs::File,
    io::AsyncWriteExt,
    process::{Child, ChildStdout},
};

use crate::{
    command_output::Cleaner,
    monitor,
    process::{self, KillGroupOnDrop, Outcome, Receiver},
};

const MIB: u64 = 1024 * 1024;

/// How far a command moved to the background may go.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Bounds {
    /// How long it may still run after the move: as long as the longest
    /// monitor.
    pub(super) lifetime: Duration,
    /// The most of its output its log keeps, the tee's included: a runaway
    /// command must not fill the disk at its speed for half an hour.
    pub(super) log_bytes: u64,
}

pub(super) const BOUNDS: Bounds = Bounds {
    lifetime: Duration::from_millis(monitor::MAX_TIMEOUT_MS),
    log_bytes: 100 * MIB,
};

/// `100 MiB` for a whole number of them, else the bytes.
fn size(bytes: u64) -> String {
    match bytes >= MIB && bytes.is_multiple_of(MIB) {
        true => format!("{} MiB", bytes / MIB),
        false => format!("{bytes} bytes"),
    }
}

/// A command's output as it arrives, cleaned, in a file in the monitors'
/// log folder from the start of the call. When the command moves to the
/// background the file becomes its log, so the log has all of it, not only
/// the ends the model was shown; a call that ends in time drops it. In the
/// log folder rather than the system's temporary one, which may be in
/// memory: a chatty command must not hold its output in RAM after all.
pub(super) struct Tee {
    log: Log,
    path: TempPath,
}

impl Tee {
    /// `None` without a front-end, which no command can move to, or when
    /// the file cannot be made: a command then moves with the ends kept.
    pub(super) async fn create(monitors: &Monitors, log_bytes: u64) -> Option<Self> {
        let dir = monitors.log_dir()?;
        let made = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&dir)?;
            tempfile::Builder::new()
                .prefix(".bash-")
                .suffix(".log")
                .tempfile_in(&dir)
        })
        .await
        .ok()?
        .ok()?;
        let (file, path) = made.into_parts();
        Some(Self {
            log: Log::new(File::from_std(file), log_bytes),
            path,
        })
    }

    pub(super) async fn write(&mut self, clean: &[u8]) {
        self.log.write(clean).await;
    }
}

/// A backgrounded command's log: its output as it printed it, cleaned of
/// escapes, up to its cap, then how it ended. One that fails to write is
/// given up rather than ending the command.
struct Log {
    file: Option<File>,
    /// The last byte written did not end a line.
    line_open: bool,
    written: u64,
    cap: u64,
    /// The cap was reached: what follows is read, so the command never
    /// blocks on a full pipe and still reports its end, but not kept.
    cut: bool,
}

impl Log {
    fn new(file: File, cap: u64) -> Self {
        Self {
            file: Some(file),
            line_open: false,
            written: 0,
            cap,
            cut: false,
        }
    }

    /// A log that writes nothing, for one that could not be opened.
    fn none() -> Self {
        Self {
            file: None,
            line_open: false,
            written: 0,
            cap: 0,
            cut: true,
        }
    }

    async fn write(&mut self, clean: &[u8]) {
        if self.cut {
            return;
        }
        let room = usize::try_from(self.cap.saturating_sub(self.written)).unwrap_or(usize::MAX);
        if clean.len() <= room {
            self.append(clean).await;
            return;
        }
        // Back to the start of a character: the cleaner only emits whole
        // ones, so the log stays valid UTF-8.
        let mut end = room;
        while end > 0 && clean[end] & 0xC0 == 0x80 {
            end -= 1;
        }
        self.append(&clean[..end]).await;
        self.cut = true;
        let gap = if self.line_open { "\n" } else { "" };
        let marker = format!(
            "{gap}[… log cut at {}; output after this is discarded …]\n",
            size(self.cap)
        );
        self.append(marker.as_bytes()).await;
    }

    /// Writes past the cap, for the cut's marker and the end.
    async fn append(&mut self, bytes: &[u8]) {
        let Some(file) = &mut self.file else { return };
        let Some(&last) = bytes.last() else { return };
        if file.write_all(bytes).await.is_err() {
            self.file = None;
            return;
        }
        self.written += bytes.len() as u64;
        self.line_open = last != b'\n';
    }

    /// Writes how the command ended and waits for every write to land: a
    /// tokio `File` hands each to a background task, so whoever reads the
    /// log on the end notice could otherwise miss its last lines.
    async fn end(&mut self, end: MonitorEnd) {
        let gap = if self.line_open { "\n" } else { "" };
        self.append(format!("{gap}[{end}]\n").as_bytes()).await;
        if let Some(file) = &mut self.file {
            let _ = file.flush().await;
        }
    }
}

/// A command whose timeout came while it ran, as bash hands it over.
pub(super) struct Running {
    pub(super) child: Child,
    pub(super) stdout: ChildStdout,
    /// Armed: dropped, it kills the command's group.
    pub(super) guard: KillGroupOnDrop,
    /// Bash's, so an escape split across the move is still cleaned.
    pub(super) cleaner: Cleaner,
    pub(super) tee: Option<Tee>,
}

/// What the model is told of a command moved to the background.
pub(super) struct Moved {
    pub(super) id: MonitorId,
    /// Where its output goes, a sentence.
    pub(super) log_note: String,
}

/// Moves `running` to the background as a quiet monitor within `bounds`.
/// `shown` is what the model was shown of its output, for a log the tee
/// could not write. `None` when there is no front-end to hear from it any
/// more; the command is then killed.
pub(super) async fn hand_off(
    monitors: &Monitors,
    description: &str,
    command: &str,
    running: Running,
    shown: &str,
    bounds: Bounds,
) -> Option<Moved> {
    let Running {
        child,
        stdout,
        guard,
        cleaner,
        tee,
    } = running;
    let registered = monitors.register_quiet(description, command).await?;
    let path = registered.log.display().to_string();
    let cap = size(bounds.log_bytes);
    let (log, log_note) = match into_log(tee, &registered.log, shown, bounds.log_bytes).await {
        Ok((log, true)) => (
            log,
            format!("Its output from its start goes to {path}, up to {cap}."),
        ),
        Ok((log, false)) => (
            log,
            format!(
                "Its output from now on goes to {path}, up to {cap}, after the start and end of what it printed so far."
            ),
        ),
        Err(e) => (Log::none(), format!("Its output is not logged: {e}.")),
    };
    let moved = Moved {
        id: registered.id,
        log_note,
    };
    let output = Output { cleaner, log };
    tokio::spawn(watch(
        monitors.clone(),
        registered,
        child,
        stdout,
        guard,
        output,
        bounds.lifetime,
    ));
    Some(moved)
}

/// The tee renamed to the monitor's log, and `true` for a log that has the
/// whole output; or, when there is no tee to rename, a new log that starts
/// with what the model was shown.
async fn into_log(tee: Option<Tee>, log: &Path, shown: &str, cap: u64) -> io::Result<(Log, bool)> {
    if let Some(Tee { log: written, path }) = tee
        && written.file.is_some()
        && tokio::fs::rename(&path, log).await.is_ok()
    {
        // Renamed: nothing is left at the temporary name to delete.
        let _ = path.keep();
        return Ok((written, true));
    }
    let mut fresh = Log::new(monitor::open_log(log).await?, cap);
    fresh.write(shown.as_bytes()).await;
    Ok((fresh, false))
}

/// What reads a backgrounded command's output: the log, cleaned as bash
/// cleaned it before the move.
struct Output {
    cleaner: Cleaner,
    log: Log,
}

impl Receiver for Output {
    async fn receive(&mut self, bytes: &[u8]) {
        let clean = self.cleaner.push(bytes);
        self.log.write(&clean).await;
    }
}

/// Runs until the command exits, its lifetime is up or someone stops it,
/// and reports how it ended. As for any command, what one that succeeded
/// put in the background lives on, and one that failed takes it along.
async fn watch(
    monitors: Monitors,
    registered: Registered,
    mut child: Child,
    mut stdout: ChildStdout,
    mut guard: KillGroupOnDrop,
    mut output: Output,
    lifetime: Duration,
) {
    let Registered { id, stop, .. } = registered;
    let outcome = process::run_to_exit(
        &mut child,
        &mut stdout,
        Some(lifetime),
        stop.cancelled(),
        &mut output,
    )
    .await;
    // `run_to_exit` saw to the group itself, whichever way it ended.
    guard.0 = None;
    let end = match outcome {
        Outcome::Exited(status) => monitor::end_of(status),
        Outcome::TimedOut => MonitorEnd::Expired {
            after_ms: u64::try_from(lifetime.as_millis()).unwrap_or(u64::MAX),
        },
        Outcome::Stopped => MonitorEnd::Stopped(monitors.stopped_by(id)),
        Outcome::Failed(_) => MonitorEnd::Exited(None),
    };
    output.log.end(end).await;
    monitors
        .event(MonitorEvent::Ended { id, end, events: 0 })
        .await;
}

#[cfg(test)]
mod tests {
    use nth_protocol::{Cancel, StoppedBy, Tool, ToolContext};
    use serde_json::json;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        bash::{BEFORE_CEILING, Bash, BashConfig},
        monitor::MonitorStop,
        process::tests::assert_process_gone,
    };

    const DEADLINE: Duration = Duration::from_secs(10);

    struct Fixture {
        dir: tempfile::TempDir,
        ctx: ToolContext,
        events: mpsc::Receiver<MonitorEvent>,
    }

    /// A context whose monitors reach a front-end, logging in `logs`.
    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, events) = mpsc::channel(256);
        let ctx = ToolContext {
            monitors: Monitors::new(tx, dir.path().join("logs")),
            ..ToolContext::new(dir.path().to_path_buf())
        };
        Fixture { dir, ctx, events }
    }

    /// A bash whose default timeout is `ms`, under the least the model may
    /// ask for, so a test waits no longer than it must.
    fn quick(ms: u64) -> Bash {
        Bash::new(BashConfig {
            default_timeout_ms: ms,
            rtk: false,
            ..BashConfig::default()
        })
    }

    async fn call(bash: &Bash, ctx: &ToolContext, command: &str) -> Result<String, String> {
        let args = json!({ "command": command, "description": "slow thing" });
        tokio::time::timeout(DEADLINE, bash.call(args, ctx))
            .await
            .expect("the call returns")
    }

    /// Everything the monitors report until one ends.
    async fn until_ended(events: &mut mpsc::Receiver<MonitorEvent>) -> Vec<MonitorEvent> {
        let mut seen = Vec::new();
        tokio::time::timeout(DEADLINE, async {
            while let Some(event) = events.recv().await {
                let ended = matches!(event, MonitorEvent::Ended { .. });
                seen.push(event);
                if ended {
                    break;
                }
            }
        })
        .await
        .expect("the monitor ends");
        seen
    }

    fn end(seen: &[MonitorEvent]) -> MonitorEnd {
        match seen.last() {
            Some(MonitorEvent::Ended { end, events, .. }) => {
                assert_eq!(*events, 0, "a quiet monitor counts no events");
                *end
            }
            other => panic!("not ended: {other:?}"),
        }
    }

    fn log(f: &Fixture, id: MonitorId) -> String {
        std::fs::read_to_string(f.dir.path().join(format!("logs/{id}.log"))).expect("log")
    }

    /// The files in the log folder, the tee's included.
    fn logs(f: &Fixture) -> Vec<String> {
        let Ok(dir) = std::fs::read_dir(f.dir.path().join("logs")) else {
            return Vec::new();
        };
        let mut names: Vec<_> = dir
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_command_past_its_timeout_moves_to_the_background() {
        let mut f = fixture();
        let started = std::time::Instant::now();
        let out = call(&quick(300), &f.ctx, "echo start; sleep 2; echo done").await;

        let out = out.expect("moved, not failed");
        // Well past the timeout, well before the exit.
        assert!(
            started.elapsed() < Duration::from_millis(1_500),
            "it waited for the exit"
        );
        assert!(
            out.starts_with("start\n\n\nThe command was still running after 300 ms"),
            "{out}"
        );
        assert!(out.contains("as monitor 1 "), "{out}");
        assert!(out.contains("logs/1.log, up to 100 MiB"), "{out}");
        assert!(out.contains("do not sleep or poll"), "{out}");

        let seen = until_ended(&mut f.events).await;
        assert!(
            matches!(&seen[0], MonitorEvent::Started { id: 1, description, quiet: true, .. } if description == "slow thing"),
            "{seen:?}"
        );
        assert_eq!(seen.len(), 2, "no line was sent: {seen:?}");
        assert_eq!(end(&seen), MonitorEnd::Exited(Some(0)));
        assert_eq!(log(&f, 1), "start\ndone\n[exited with code 0]\n");
        assert_eq!(logs(&f), ["1.log"], "the tee became the log");
        assert_eq!(f.ctx.monitors.running(), 0);
    }

    #[tokio::test]
    async fn a_command_that_ends_in_time_leaves_no_file_behind() {
        let f = fixture();
        let out = call(&quick(5_000), &f.ctx, "echo hi").await;
        assert_eq!(out, Ok("hi\n".to_string()));
        assert!(logs(&f).is_empty(), "{:?}", logs(&f));
    }

    #[tokio::test]
    async fn a_chatty_command_in_the_background_is_no_flood() {
        let mut f = fixture();
        let out = call(&quick(300), &f.ctx, "sleep 0.6; seq 1 10000").await;
        assert!(out.is_ok_and(|out| out.contains("monitor 1")));

        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen), MonitorEnd::Exited(Some(0)));
        assert_eq!(seen.len(), 2, "no line was sent");
        let log = log(&f, 1);
        assert!(log.starts_with("1\n2\n"), "{}", &log[..20]);
        assert!(
            log.ends_with("\n10000\n[exited with code 0]\n"),
            "{}",
            &log[log.len() - 40..]
        );
    }

    #[tokio::test]
    async fn monitor_stop_kills_a_backgrounded_commands_group() {
        let mut f = fixture();
        let out = call(
            &quick(300),
            &f.ctx,
            "sleep 30 & echo $! > pid; echo ready; wait",
        )
        .await;
        assert!(out.is_ok_and(|out| out.contains("monitor 1")));
        let pid = std::fs::read_to_string(f.dir.path().join("pid")).expect("pid file");

        let stopped = MonitorStop.call(json!({ "id": 1 }), &f.ctx).await;
        assert_eq!(stopped, Ok("Stopped monitor 1.".into()));
        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen), MonitorEnd::Stopped(StoppedBy::Model));
        assert_process_gone(&pid).await;
        assert!(log(&f, 1).ends_with("ready\n[stopped with monitor_stop]\n"));
    }

    #[tokio::test]
    async fn a_backgrounded_command_that_fails_takes_its_group_along() {
        let mut f = fixture();
        let command = "sleep 30 & echo $! > pid; sleep 0.6; exit 4";
        let out = call(&quick(300), &f.ctx, command).await;
        assert!(out.is_ok_and(|out| out.contains("monitor 1")));
        let pid = std::fs::read_to_string(f.dir.path().join("pid")).expect("pid file");

        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen), MonitorEnd::Exited(Some(4)));
        assert_process_gone(&pid).await;
    }

    #[tokio::test]
    async fn a_backgrounded_command_expires() {
        let mut f = fixture();
        let bash = Bash {
            bounds: Bounds {
                lifetime: Duration::from_millis(500),
                ..BOUNDS
            },
            ..quick(300)
        };
        let out = call(&bash, &f.ctx, "sleep 30 & echo $! > pid; wait").await;
        assert!(out.is_ok_and(|out| out.contains("monitor 1")));
        let pid = std::fs::read_to_string(f.dir.path().join("pid")).expect("pid file");

        let seen = until_ended(&mut f.events).await;
        let end = end(&seen);
        assert_eq!(end, MonitorEnd::Expired { after_ms: 500 });
        assert_eq!(
            end.to_string(),
            "expired: killed 0s after it moved to the background"
        );
        assert_process_gone(&pid).await;
        assert!(log(&f, 1).ends_with("[expired: killed 0s after it moved to the background]\n"));
    }

    #[tokio::test]
    async fn a_command_past_the_tool_ceiling_moves_to_the_background() {
        let mut f = fixture();
        f.ctx.tool_timeout = Some(BEFORE_CEILING + Duration::from_secs(1));
        let args = json!({ "command": "echo early; sleep 3; echo late", "timeout_ms": 60_000, "description": "t" });
        let started = std::time::Instant::now();
        let out = tokio::time::timeout(DEADLINE, quick(60_000).call(args, &f.ctx))
            .await
            .expect("returns");

        let out = out.expect("moved, not failed");
        assert!(
            started.elapsed() < Duration::from_millis(2_000),
            "it waited for the exit"
        );
        assert!(
            out.starts_with("early\n\n\nThe command was still running after 1000 ms"),
            "{out}"
        );
        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen), MonitorEnd::Exited(Some(0)));
        assert_eq!(log(&f, 1), "early\nlate\n[exited with code 0]\n");
    }

    /// A bash whose logs keep at most `bytes`.
    fn capped(bytes: u64) -> Bash {
        Bash {
            bounds: Bounds {
                log_bytes: bytes,
                ..BOUNDS
            },
            ..quick(300)
        }
    }

    #[tokio::test]
    async fn a_log_is_cut_at_its_cap_and_the_command_still_ends() {
        let marker = "[… log cut at 20 bytes; output after this is discarded …]";
        // Cut after the move, with output still to drain.
        let mut f = fixture();
        let out = call(&capped(20), &f.ctx, "sleep 0.6; seq 1 100000").await;
        assert!(out.is_ok_and(|out| out.contains("up to 20 bytes")));
        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen), MonitorEnd::Exited(Some(0)));
        let expected = format!("1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n{marker}\n[exited with code 0]\n");
        assert_eq!(log(&f, 1), expected);

        // Cut by the tee, before the move: nothing is written after it.
        let mut f = fixture();
        let out = call(&capped(20), &f.ctx, "seq 1 100; sleep 0.6; echo late").await;
        assert!(out.is_ok_and(|out| out.contains("monitor 1")));
        let seen = until_ended(&mut f.events).await;
        assert_eq!(end(&seen), MonitorEnd::Exited(Some(0)));
        assert_eq!(log(&f, 1), expected);
    }

    #[test]
    fn a_cap_reads_in_mib_when_whole() {
        assert_eq!(size(100 * MIB), "100 MiB");
        assert_eq!(size(MIB + 1), "1048577 bytes");
    }

    #[tokio::test]
    async fn a_cut_never_splits_a_character() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cut.log");
        let file = File::create(&path).await.expect("create");
        // `€` takes bytes 2 to 4, across the cap of 3.
        let mut log = Log::new(file, 3);
        log.write("a€b".as_bytes()).await;
        log.write(b"more").await;
        log.end(MonitorEnd::Exited(Some(0))).await;
        let written = std::fs::read_to_string(&path).expect("valid UTF-8");
        assert_eq!(
            written,
            "a\n[… log cut at 3 bytes; output after this is discarded …]\n[exited with code 0]\n"
        );
    }

    /// A primary agent allowed `tools` (every one for `None`) but `denied`.
    fn agent(tools: Option<&[&str]>, denied: &[&str]) -> nth_context::Agent {
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        nth_context::Agent {
            name: "builder".into(),
            mode: nth_context::agents::Mode::Primary,
            description: None,
            prompt: None,
            tools: tools.map(names),
            denied: names(denied),
            model: None,
            clerk: false,
            hidden: false,
            path: None,
            source: nth_context::agents::Source::Builtin,
            root: None,
        }
    }

    #[test]
    fn only_an_agent_with_both_monitor_tools_can_move_a_command() {
        let mut f = fixture();
        assert!(crate::bash::can_move(&f.ctx), "no agent: every tool");
        let cases = [
            (agent(None, &[]), true),
            (agent(None, &[monitor::NAME]), false),
            (agent(None, &[monitor::STOP_NAME]), false),
            (agent(Some(&["bash", "read"]), &[]), false),
            (agent(Some(&["bash", monitor::NAME]), &[]), false),
            (
                agent(Some(&["bash", monitor::NAME, monitor::STOP_NAME]), &[]),
                true,
            ),
        ];
        for (agent, moves) in cases {
            let (tools, denied) = (agent.tools.clone(), agent.denied.clone());
            f.ctx.agent = Some(agent);
            assert_eq!(
                crate::bash::can_move(&f.ctx),
                moves,
                "{tools:?} but {denied:?}"
            );
        }
        assert!(
            !crate::bash::can_move(&ToolContext::new(f.dir.path().to_path_buf())),
            "no front-end"
        );
    }

    #[tokio::test]
    async fn an_agent_without_the_monitor_tools_has_the_command_killed() {
        let mut f = fixture();
        f.ctx.agent = Some(agent(None, &[monitor::STOP_NAME]));
        let out = call(
            &quick(300),
            &f.ctx,
            "sleep 30 & echo $! > pid; echo start; wait",
        )
        .await;

        let out = out.expect_err("killed");
        assert!(
            out.starts_with("command terminated after exceeding timeout 300 ms"),
            "{out}"
        );
        assert!(out.ends_with("\n\nstart\n"), "{out}");
        let pid = std::fs::read_to_string(f.dir.path().join("pid")).expect("pid file");
        assert_process_gone(&pid).await;
        assert!(
            f.events.try_recv().is_err(),
            "nothing moved to the background"
        );
        assert!(logs(&f).is_empty(), "{:?}", logs(&f));
    }

    #[tokio::test]
    async fn a_command_stopped_before_its_timeout_is_interrupted_with_its_output() {
        let mut f = fixture();
        let token = CancellationToken::new();
        f.ctx.cancel = Cancel::new(token.clone());
        let bash = quick(30_000);
        let call = bash.call(
            json!({ "command": "sleep 30 & echo $! > pid; echo one; wait", "description": "t" }),
            &f.ctx,
        );
        tokio::pin!(call);
        let pid_file = f.dir.path().join("pid");
        tokio::select! {
            () = async {
                while !std::fs::read_to_string(&pid_file).is_ok_and(|pid| pid.ends_with('\n')) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                // `one` is echoed after the pid is written.
                tokio::time::sleep(Duration::from_millis(100)).await;
            } => {}
            result = &mut call => panic!("exited before cancellation: {result:?}"),
        }
        token.cancel();
        let out = tokio::time::timeout(DEADLINE, call).await.expect("settles");

        assert_eq!(out, Err(format!("{}\n\none\n", nth_protocol::INTERRUPTED)));
        let pid = std::fs::read_to_string(&pid_file).expect("pid file");
        assert_process_gone(&pid).await;
        assert!(
            f.events.try_recv().is_err(),
            "nothing moved to the background"
        );
        assert!(logs(&f).is_empty(), "{:?}", logs(&f));
    }
}
