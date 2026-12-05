//! Running shell commands so that everything they start can be killed:
//! shared by bash and the worktree setup script, which wait for their
//! command (`run_to_exit`, keeping the `Ends` of what it printed), and
//! monitor, which leaves its command running. What a command put in the
//! background outlives it only when it succeeded (`end_group`).

use std::{
    collections::VecDeque,
    io,
    path::Path,
    pin::Pin,
    process::{ExitStatus, Stdio},
    time::Duration,
};

pub(crate) use nth_protocol::reject_old_timeout;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
};

use crate::command_output::Cleaner;

/// The shortest timeout bash and monitor accept from the model. A `0` is
/// a mistake, not a wish to kill the command before it starts.
pub(crate) const MIN_TIMEOUT_MS: u64 = 1_000;

/// How long to keep reading after the command exits, for output still in
/// its pipes.
pub(crate) const DRAIN: Duration = Duration::from_millis(100);

/// How long what a failed command left running has to end on `SIGTERM`
/// before it is killed.
const TERM_GRACE: Duration = Duration::from_secs(3);

/// How often `end_group` looks whether the group has ended.
const TERM_POLL: Duration = Duration::from_millis(20);

/// `bash -c script` in `cwd`, with no stdin, in its own process group so a
/// timeout or a stop can kill everything the script started, not just bash.
///
/// `session` is the id of the session the command runs for, and goes out
/// as `AGENT_BROWSER_SESSION`: the agent-browser CLI the `browser` skill
/// drives keeps one browser per session name, so every command of a
/// session reaches the same browser, the user's `!` commands included,
/// while parallel sessions and subagents, each with an id of its own,
/// never share one. Nothing is set outside a session.
pub(crate) fn shell(script: &str, cwd: &Path, session: &str) -> Command {
    let mut command = Command::new("bash");
    command
        .arg("-c")
        .arg(script)
        .current_dir(cwd)
        .env("AGENT", "1")
        .env("AI_AGENT", "nth")
        .stdin(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    if !session.is_empty() {
        command.env("AGENT_BROWSER_SESSION", format!("nth-{session}"));
    }
    command
}

/// Kills the command's whole group when dropped while armed: a bash call
/// dropped mid-run, as when a front-end quits during a turn, or a monitor
/// that ends any way but by its command exiting. `kill_on_drop` alone
/// reaches only bash, not what it started. `run_to_exit` and monitor
/// disarm it (set it to `None`) once the command has exited and been
/// reaped, so processes a command that succeeded put in the background
/// live on; after a failure, only once `end_group` is done with them.
#[derive(Debug)]
pub(crate) struct KillGroupOnDrop(pub(crate) Option<u32>);

impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            kill_pid_group(pid);
        }
    }
}

pub(crate) fn kill_group(child: &Child) {
    if let Some(pid) = child.id() {
        kill_pid_group(pid);
    }
}

fn kill_pid_group(pid: u32) {
    signal_group(pid, libc::SIGKILL);
}

/// Sends `signal` to the group led by our child `pid` (`0` only asks
/// whether it still has members); `false` when it has none.
///
/// The group id is the pid of our own child. While the child is unreaped
/// that pid is ours. Once it is reaped, the kernel still keeps the number
/// from any new process for as long as the group has members, so a signal
/// can only reach what the command left behind; once the group is empty
/// the signal finds nobody and the caller stops.
fn signal_group(pid: u32, signal: libc::c_int) -> bool {
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: kill has no memory-safety preconditions; which processes the
    // group id can reach is argued above.
    unsafe { libc::kill(-pgid, signal) == 0 }
}

/// Ends what a command that failed left running in its group, which bash
/// and monitor reaped as `pid`: `SIGTERM`, then `SIGKILL` to whatever is
/// still there `TERM_GRACE` later. A failed build or test run must not
/// leave a server or a watcher it started holding a port or a lock; what
/// a command that succeeded put in the background is meant to stay.
pub(crate) async fn end_group(pid: u32) {
    if !signal_group(pid, libc::SIGTERM) {
        return;
    }
    let ended = tokio::time::timeout(TERM_GRACE, async {
        while signal_group(pid, 0) {
            tokio::time::sleep(TERM_POLL).await;
        }
    })
    .await;
    if ended.is_err() {
        signal_group(pid, libc::SIGKILL);
    }
}

/// How much of a command's output one read takes.
const CHUNK: usize = 64 * 1024;

/// The start and the end of a command's output, all the model is shown
/// of it, about half each: a compiler's first error is at the start, the
/// summary at the end. Kept as it arrives and cleaned of escapes on the
/// way in, so a chatty command holds at most `max_chars` characters in
/// memory, not everything it printed between them.
pub(crate) struct Ends {
    cleaner: Cleaner,
    /// The first characters, whole: the cleaner only emits whole ones.
    head: Vec<u8>,
    head_chars: usize,
    head_max: usize,
    /// The last characters, after `head`.
    tail: VecDeque<u8>,
    tail_chars: usize,
    tail_max: usize,
    /// Characters dropped between the two.
    cut: u64,
    /// Whether the last character dropped was a line end, so `tail`
    /// starts on a whole line.
    on_line: bool,
}

impl Ends {
    pub(crate) fn new(max_chars: usize) -> Self {
        let tail_max = max_chars / 2;
        Self {
            cleaner: Cleaner::default(),
            head: Vec::new(),
            head_chars: 0,
            head_max: max_chars - tail_max,
            tail: VecDeque::new(),
            tail_chars: 0,
            tail_max,
            cut: 0,
            on_line: false,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) {
        let clean = self.cleaner.push(bytes);
        self.push_clean(&clean);
    }

    /// Keeps output already through a `Cleaner`, for a caller that cleans
    /// it for something else too.
    pub(crate) fn push_clean(&mut self, clean: &[u8]) {
        let mut rest = clean;
        if self.head_chars < self.head_max {
            let room = self.head_max - self.head_chars;
            let taken = skip_chars(rest.iter(), room);
            self.head_chars += chars(&rest[..taken]);
            self.head.extend_from_slice(&rest[..taken]);
            rest = &rest[taken..];
        }
        if rest.is_empty() {
            return;
        }
        let count = chars(rest);
        // More than the whole tail replaces it: copying what would only be
        // pushed straight out again is wasted work.
        if count >= self.tail_max {
            let over = count - self.tail_max;
            let skip = skip_chars(rest.iter(), over);
            self.on_line = match skip {
                0 => self.tail.back() == Some(&b'\n'),
                _ => rest[skip - 1] == b'\n',
            };
            self.cut += (self.tail_chars + over) as u64;
            self.tail.clear();
            self.tail.extend(&rest[skip..]);
            self.tail_chars = self.tail_max;
            return;
        }
        self.tail.extend(rest);
        self.tail_chars += count;
        let over = self.tail_chars.saturating_sub(self.tail_max);
        if over > 0 {
            let bytes = skip_chars(self.tail.iter(), over);
            self.on_line = self.tail[bytes - 1] == b'\n';
            self.tail.drain(..bytes);
            self.tail_chars -= over;
            self.cut += over as u64;
        }
    }

    /// Bytes held.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.head.len() + self.tail.len()
    }

    /// What the model is shown: all the output when it fits, or else its
    /// start and end with a marker saying how much was cut between them.
    pub(crate) fn text(&mut self) -> String {
        let head = String::from_utf8_lossy(&self.head);
        let tail = String::from_utf8_lossy(self.tail.make_contiguous());
        if self.cut == 0 {
            return format!("{head}{tail}");
        }
        // Each end is cut back to a whole line, unless that would lose
        // more than half of it, as one long line would.
        let shown_head = match head.rfind('\n') {
            Some(newline) if newline + 1 > head.len() / 2 => &head[..=newline],
            _ => &head[..],
        };
        let shown_tail = match tail.find('\n') {
            Some(newline) if !self.on_line && newline + 1 < tail.len() / 2 => &tail[newline + 1..],
            _ => &tail[..],
        };
        let cut = self.cut
            + (head.chars().count() - shown_head.chars().count()) as u64
            + (tail.chars().count() - shown_tail.chars().count()) as u64;
        let gap = if shown_head.is_empty() || shown_head.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        format!("{shown_head}{gap}[… {cut} chars cut …]\n{shown_tail}")
    }
}

/// Characters in `bytes`, valid UTF-8.
fn chars(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| !is_continuation(b)).count()
}

/// How many bytes the first `n` characters of valid UTF-8 take.
fn skip_chars<'a>(bytes: impl Iterator<Item = &'a u8>, n: usize) -> usize {
    let mut starts = 0;
    let mut len = 0;
    for &b in bytes {
        if !is_continuation(b) {
            if starts == n {
                return len;
            }
            starts += 1;
        }
        len += 1;
    }
    len
}

fn is_continuation(byte: u8) -> bool {
    byte & 0xC0 == 0x80
}

/// What `run_to_exit` hands a command's output to as it arrives. A trait
/// rather than an async closure, whose future the compiler cannot prove
/// `Send` for every lifetime of the bytes it borrows.
pub(crate) trait Receiver {
    fn receive(&mut self, bytes: &[u8]) -> impl Future<Output = ()> + Send;
}

impl Receiver for Ends {
    fn receive(&mut self, bytes: &[u8]) -> impl Future<Output = ()> + Send {
        self.push(bytes);
        std::future::ready(())
    }
}

/// How a command `run_to_exit` waited for ended.
#[derive(Debug)]
pub(crate) enum Outcome {
    Exited(ExitStatus),
    TimedOut,
    /// Its `stop` resolved first: you stopped the turn.
    Stopped,
    /// Reading its output or waiting for it failed.
    Failed(io::Error),
}

/// What `run_or_release` hands back.
#[derive(Debug)]
pub(crate) enum Released {
    /// It ended before its timeout, as `run_to_exit` would have it.
    Ended(Outcome),
    /// Its timeout came while it ran: it is left running, its output still
    /// in the pipe for the caller to go on reading, and the guard, armed,
    /// kills its group when dropped.
    Running(KillGroupOnDrop),
}

/// Hands the command's output to `receiver` until bash itself exits, rather
/// than until stdout closes, which processes it put in the background can
/// delay forever; within `timeout` when there is one, and until `stop`
/// resolves. Anything but `Exited` kills the command's whole group, and so
/// does dropping the future; an exit that failed ends what is left in it
/// (`end_group`).
pub(crate) async fn run_to_exit(
    child: &mut Child,
    stdout: &mut (impl AsyncRead + Unpin),
    timeout: Option<Duration>,
    stop: impl Future<Output = ()>,
    receiver: &mut impl Receiver,
) -> Outcome {
    let guard = KillGroupOnDrop(child.id());
    let mut chunk = vec![0; CHUNK];
    tokio::pin!(stop);
    let waited = wait(child, stdout, timeout, stop.as_mut(), receiver, &mut chunk).await;
    finish(child, stdout, guard, waited, stop, receiver, &mut chunk).await
}

/// As `run_to_exit`, except that a command still running at `timeout` is
/// not killed but handed back running, for a caller that moves it to the
/// background rather than lose the work done so far.
pub(crate) async fn run_or_release(
    child: &mut Child,
    stdout: &mut (impl AsyncRead + Unpin),
    timeout: Duration,
    stop: impl Future<Output = ()>,
    receiver: &mut impl Receiver,
) -> Released {
    let guard = KillGroupOnDrop(child.id());
    let mut chunk = vec![0; CHUNK];
    tokio::pin!(stop);
    match wait(
        child,
        stdout,
        Some(timeout),
        stop.as_mut(),
        receiver,
        &mut chunk,
    )
    .await
    {
        Outcome::TimedOut => Released::Running(guard),
        waited => {
            Released::Ended(finish(child, stdout, guard, waited, stop, receiver, &mut chunk).await)
        }
    }
}

/// Reads the command's output until bash exits, its timeout or its stop.
/// The timeout is an arm of the loop rather than a wrapper around it, so
/// it never cuts a `receive` short: a command handed back running must
/// not lose output its receiver was halfway through writing down. A stop
/// does cut one short, as one waiting on a full front-end channel: the
/// command is killed then, so nothing is handed on that could miss it.
async fn wait(
    child: &mut Child,
    stdout: &mut (impl AsyncRead + Unpin),
    timeout: Option<Duration>,
    mut stop: Pin<&mut impl Future<Output = ()>>,
    receiver: &mut impl Receiver,
    chunk: &mut [u8],
) -> Outcome {
    let deadline = async {
        match timeout {
            Some(timeout) => tokio::time::sleep(timeout).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    // Once stdout closes only bash's exit is left to wait for, still within
    // the timeout: a command can close its output and go on running.
    let mut open = true;
    // Biased, with the read last: a command that never stops printing
    // would otherwise starve its stop, its timeout and its exit.
    loop {
        tokio::select! {
            biased;
            () = &mut stop => return Outcome::Stopped,
            () = &mut deadline => return Outcome::TimedOut,
            status = child.wait() => return match status {
                Ok(status) => Outcome::Exited(status),
                Err(e) => Outcome::Failed(e),
            },
            read = stdout.read(chunk), if open => match read {
                Ok(0) => open = false,
                Ok(n) => tokio::select! {
                    biased;
                    () = &mut stop => return Outcome::Stopped,
                    () = receiver.receive(&chunk[..n]) => {}
                },
                Err(e) => return Outcome::Failed(e),
            },
        }
    }
}

/// Ends what `wait` left: kills a command that is still running, ends
/// what a failed one left in its group, and takes the output still in the
/// pipe.
async fn finish(
    child: &mut Child,
    stdout: &mut (impl AsyncRead + Unpin),
    mut guard: KillGroupOnDrop,
    outcome: Outcome,
    mut stop: Pin<&mut impl Future<Output = ()>>,
    receiver: &mut impl Receiver,
    chunk: &mut [u8],
) -> Outcome {
    // `stop` is polled until the group is ended, so a caller that heeds a
    // cancel through it (bash) still listens while a failed command's group
    // ends, and the exit it already has is not thrown away.
    match &outcome {
        // Reaped: what a command that succeeded put in the background is
        // meant to live on.
        Outcome::Exited(status) if status.success() => {}
        // Armed until it is done, so a call dropped meanwhile still kills
        // what is left. A stop meanwhile kills it at once, and the exit
        // stands: the command had already ended.
        Outcome::Exited(_) => {
            if let Some(pid) = guard.0 {
                tokio::select! {
                    () = end_group(pid) => {}
                    () = &mut stop => kill_pid_group(pid),
                }
            }
        }
        // Still running: killed here, while bash is unreaped and the group
        // id surely ours.
        _ => kill_group(child),
    }
    guard.0 = None;
    // Processes the command put in the background may hold the pipe open
    // indefinitely; take what they already wrote and move on. After a kill
    // this takes up to DRAIN too, collecting what the group wrote before it.
    let _ = tokio::time::timeout(DRAIN, async {
        while let Ok(n @ 1..) = stdout.read(chunk).await {
            receiver.receive(&chunk[..n]).await;
        }
    })
    .await;
    outcome
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };

    use tokio::io::ReadBuf;

    use super::*;
    use crate::output;

    const DEADLINE: Duration = Duration::from_secs(10);

    /// Waits until `pid` has exited (or is a zombie no one reaped yet).
    pub(crate) async fn assert_process_gone(pid: &str) {
        tokio::time::timeout(DEADLINE, async {
            loop {
                let alive = std::process::Command::new("kill")
                    .args(["-0", pid.trim()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .expect("run kill")
                    .success();
                if !alive || process_is_zombie(pid.trim()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("background process survived cleanup");
    }

    #[cfg(target_os = "linux")]
    fn process_is_zombie(pid: &str) -> bool {
        let Ok(pid) = pid.parse::<u32>() else {
            return false;
        };
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                stat.rsplit_once(')')
                    .map(|(_, rest)| rest.trim().starts_with("Z "))
            })
            .unwrap_or(false)
    }

    #[cfg(not(target_os = "linux"))]
    fn process_is_zombie(_pid: &str) -> bool {
        false
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn running_process_is_not_a_zombie() {
        assert!(!process_is_zombie(&std::process::id().to_string()));
    }

    #[test]
    fn ends_keep_the_start_and_the_end_and_count_the_cut() {
        let mut ends = Ends::new(4);
        ends.push(b"abcdef");
        assert_eq!(ends.text(), "ab\n[… 2 chars cut …]\nef");
        ends.push(b"ghij");
        assert_eq!(ends.len(), 4);
        assert_eq!(ends.text(), "ab\n[… 6 chars cut …]\nij");
        // A chunk larger than the tail replaces it.
        ends.push(b"0123456789xy");
        assert_eq!(ends.len(), 4);
        assert_eq!(ends.text(), "ab\n[… 18 chars cut …]\nxy");
    }

    #[test]
    fn output_that_fits_is_kept_whole() {
        let mut ends = Ends::new(10);
        ends.push(b"abc");
        ends.push(b"defghij");
        assert_eq!(ends.text(), "abcdefghij");
    }

    #[test]
    fn ends_cut_on_characters() {
        let mut ends = Ends::new(2);
        ends.push("aé€".as_bytes());
        assert_eq!(ends.len(), 4);
        assert_eq!(ends.text(), "a\n[… 1 chars cut …]\n€");
    }

    #[test]
    fn escapes_are_dropped_before_counting() {
        // Mostly escapes: counted raw, the start would be lost.
        let mut ends = Ends::new(output::MAX_CHARS);
        ends.push("\x1b[32m€\x1b[0m\n".repeat(20_000).as_bytes());
        let half = "€\n".repeat(7_500);
        assert_eq!(ends.text(), format!("{half}[… 10000 chars cut …]\n{half}"));
    }

    #[test]
    fn a_long_plain_output_is_cut_on_whole_lines() {
        let mut ends = Ends::new(24);
        for n in 0..100 {
            ends.push(format!("line {n:03}\n").as_bytes());
        }
        assert_eq!(ends.text(), "line 000\n[… 882 chars cut …]\nline 099\n");
    }

    #[test]
    fn one_long_line_keeps_both_ends_of_it() {
        let mut ends = Ends::new(4);
        ends.push(b"abcdefgh\n");
        assert_eq!(ends.text(), "ab\n[… 5 chars cut …]\nh\n");
    }

    /// Passes the command's output on until some has arrived, then fails as
    /// a broken pipe would.
    struct FailsAfterOutput<R> {
        inner: R,
        seen: bool,
    }

    impl<R: AsyncRead + Unpin> AsyncRead for FailsAfterOutput<R> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.seen {
                return Poll::Ready(Err(io::Error::other("read failed")));
            }
            let before = buf.filled().len();
            let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
            if buf.filled().len() > before {
                self.seen = true;
            }
            polled
        }
    }

    #[tokio::test]
    async fn a_pipe_read_error_still_kills_the_group() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut child = shell("sleep 30 & echo $! > pid; echo ready; wait", dir.path(), "")
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn");
        let stdout = child.stdout.take().expect("piped");
        let mut stdout = FailsAfterOutput {
            inner: stdout,
            seen: false,
        };

        let mut ends = Ends::new(100);
        let outcome = run_to_exit(
            &mut child,
            &mut stdout,
            Some(DEADLINE),
            std::future::pending(),
            &mut ends,
        )
        .await;

        assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
        let pid = std::fs::read_to_string(dir.path().join("pid")).expect("pid file");
        assert_process_gone(&pid).await;
    }

    #[tokio::test(start_paused = true)]
    async fn what_ignores_sigterm_is_killed_after_the_grace() {
        use std::os::unix::process::ExitStatusExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let mut child = shell(
            "trap '' TERM; sleep 60 & echo $! > pid; echo ready; wait",
            dir.path(),
            "",
        )
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
        let mut stdout = child.stdout.take().expect("piped");
        let mut ready = [0; 6];
        stdout.read_exact(&mut ready).await.expect("ready");
        let pid = child.id().expect("running");

        let started = tokio::time::Instant::now();
        end_group(pid).await;

        assert!(started.elapsed() >= TERM_GRACE, "SIGTERM was ignored");
        let status = child.wait().await.expect("reaped");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        let sleep = std::fs::read_to_string(dir.path().join("pid")).expect("pid file");
        assert_process_gone(&sleep).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_while_a_failed_commands_group_ends_kills_it_and_keeps_the_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut child = shell(
            "trap '' TERM; sleep 60 & echo $! > pid; echo out; exit 3",
            dir.path(),
            "",
        )
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
        let mut stdout = child.stdout.take().expect("piped");
        let bash = libc::pid_t::try_from(child.id().expect("running")).expect("pid");
        let stop = tokio_util::sync::CancellationToken::new();
        // Stops once bash is reaped, while its group, ignoring SIGTERM,
        // waits out the grace. Spinning keeps the paused clock from
        // running through that grace first.
        let stopping = async {
            // SAFETY: signal 0 only asks whether the process exists.
            while unsafe { libc::kill(bash, 0) } == 0 {
                tokio::task::yield_now().await;
            }
            stop.cancel();
        };

        let started = tokio::time::Instant::now();
        let mut ends = Ends::new(100);
        let (outcome, ()) = tokio::join!(
            run_to_exit(&mut child, &mut stdout, None, stop.cancelled(), &mut ends),
            stopping,
        );

        assert!(
            matches!(&outcome, Outcome::Exited(status) if status.code() == Some(3)),
            "{outcome:?}"
        );
        assert_eq!(ends.text(), "out\n");
        assert!(started.elapsed() < TERM_GRACE, "killed without the grace");
        let sleep = std::fs::read_to_string(dir.path().join("pid")).expect("pid file");
        assert_process_gone(&sleep).await;
    }

    #[tokio::test]
    async fn output_that_never_stops_starves_neither_the_timeout_nor_the_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut child = shell("yes", dir.path(), "")
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn");
        let mut stdout = child.stdout.take().expect("piped");
        let mut ends = Ends::new(100);
        let timeout = Some(Duration::from_millis(300));
        let outcome = tokio::time::timeout(
            DEADLINE,
            run_to_exit(
                &mut child,
                &mut stdout,
                timeout,
                std::future::pending(),
                &mut ends,
            ),
        )
        .await
        .expect("the timeout came");
        assert!(matches!(outcome, Outcome::TimedOut), "{outcome:?}");

        // Bash exits while what it left behind keeps the pipe full.
        let mut child = shell("yes & echo $! > pid; exit 0", dir.path(), "")
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn");
        let group = child.id().expect("running");
        let mut stdout = child.stdout.take().expect("piped");
        let outcome = tokio::time::timeout(
            DEADLINE,
            run_to_exit(
                &mut child,
                &mut stdout,
                None,
                std::future::pending(),
                &mut ends,
            ),
        )
        .await;
        // A success leaves its background running: ours to end.
        signal_group(group, libc::SIGKILL);
        let outcome = outcome.expect("the exit came");
        assert!(
            matches!(&outcome, Outcome::Exited(status) if status.success()),
            "{outcome:?}"
        );
        let yes = std::fs::read_to_string(dir.path().join("pid")).expect("pid file");
        assert_process_gone(&yes).await;
    }

    /// Takes the first output, then blocks as a full front-end channel does.
    struct Blocks(std::sync::Arc<tokio::sync::Notify>);

    impl Receiver for Blocks {
        fn receive(&mut self, _: &[u8]) -> impl Future<Output = ()> + Send {
            self.0.notify_one();
            std::future::pending()
        }
    }

    #[tokio::test]
    async fn a_stop_cuts_a_blocked_receive_short() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut child = shell("sleep 30 & echo $! > pid; echo hi; wait", dir.path(), "")
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn");
        let mut stdout = child.stdout.take().expect("piped");
        let received = std::sync::Arc::new(tokio::sync::Notify::new());
        let stop = {
            let received = received.clone();
            async move { received.notified().await }
        };
        let mut blocks = Blocks(received);
        let outcome = tokio::time::timeout(
            DEADLINE,
            run_to_exit(&mut child, &mut stdout, None, stop, &mut blocks),
        )
        .await
        .expect("the stop came through");
        assert!(matches!(outcome, Outcome::Stopped), "{outcome:?}");
        let pid = std::fs::read_to_string(dir.path().join("pid")).expect("pid file");
        assert_process_gone(&pid).await;
    }

    #[tokio::test]
    async fn commands_receive_agent_and_session_environment() {
        let output = shell(
            "printf '%s %s %s' \"$AGENT\" \"$AI_AGENT\" \"$AGENT_BROWSER_SESSION\"",
            Path::new("."),
            "abc",
        )
        .output()
        .await
        .unwrap();
        assert_eq!(output.stdout, b"1 nth nth-abc");
    }

    #[tokio::test]
    async fn tools_reject_old_timeout_names_even_with_new_name() {
        use std::sync::Arc;

        use nth_protocol::{Tool, ToolContext};
        use serde_json::json;
        let ctx = ToolContext::new(Path::new(".").to_path_buf());
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(crate::bash::Bash::default()),
            Arc::new(crate::webfetch::WebFetch),
            Arc::new(crate::monitor::Monitor),
        ];
        for tool in tools {
            for old in ["timeout", "timeout_secs"] {
                let mut args = json!({"command":"true", "description":"test", "url":"http://localhost", "timeout_ms":1000});
                args[old] = json!(1);
                let err = tool.call(args, &ctx).await.unwrap_err();
                assert!(err.contains("use timeout_ms"), "{err}");
            }
        }
    }
}
