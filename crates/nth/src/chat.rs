//! `nth`: the interactive chat.

use std::{
    io::{IsTerminal, Read},
    path::PathBuf,
};

use anyhow::{Context, Result, bail};
use nth_session::{Inbox, Store, Subagents};

use crate::runtime::{Runtime, Start};

/// A new chat starts in the config's default mode. With `resume`, the last
/// session comes back as it was: its mode, model, effort and working
/// directory win over the flags and where nth was started. `prompt` is
/// sent once the chat opens, into the resumed session with `resume`.
pub async fn start(
    resume: bool,
    prompt: Option<String>,
    config_path: Option<PathBuf>,
    model: Option<String>,
) -> Result<()> {
    // Before the chat takes the terminal; a blocking read, so off the
    // runtime's workers. First of all, so a run that cannot open the chat
    // fails before preparing a runtime.
    let startup_prompt = tokio::task::spawn_blocking(move || {
        let stdin = std::io::stdin();
        let terminals = Terminals {
            stdin: stdin.is_terminal(),
            stdout: std::io::stdout().is_terminal(),
            dev_tty_keys: nth_tui::KEYS_FROM_DEV_TTY,
        };
        startup_prompt(prompt, stdin, terminals)
    })
    .await
    .context("reading the prompt from stdin")??;
    let store = Store::open()?;
    let runtime = Runtime::new(config_path, model);
    let (start, config) = if resume {
        let saved = store
            .latest()
            .await?
            .context("no saved session to continue")?;
        let start = Start::Saved(Box::new(saved));
        let config = runtime.config_for(&start)?;
        (start, config)
    } else {
        let cwd = std::env::current_dir().context("no working directory")?;
        let config = runtime.load(&cwd)?;
        let mode = config.mode.default;
        (Start::Fresh { cwd, mode }, config)
    };
    let providers = std::sync::Arc::new(runtime.providers(&config)?);
    // The subagents the task tool starts report to the chat, a tab each,
    // whichever runtime `/resume` swaps in.
    let (subagent_tx, subagent_rx) = tokio::sync::mpsc::channel(256);
    let subagents = Subagents::new(subagent_tx);
    // One for the process, like the subagents: the chat empties it whichever
    // runtime `/resume` swaps in, and every runtime's tools post to it.
    let inbox = Inbox::new();
    let prepared = runtime
        .prepare(config, providers, start, subagents.clone(), inbox.clone())
        .await?;
    let settings = nth_tui::Settings {
        startup_prompt,
        ..settings(runtime, subagents.clone(), inbox)?
    };
    nth_tui::run(prepared, subagents, subagent_rx, store, settings).await
}

/// Where the chat would run, as far as `-p` cares.
#[derive(Clone, Copy)]
struct Terminals {
    stdin: bool,
    stdout: bool,
    /// Whether the chat can read keys from `/dev/tty` once stdin is a pipe:
    /// `nth_tui::KEYS_FROM_DEV_TTY`.
    dev_tty_keys: bool,
}

/// What `-p` sends once the chat opens: its text, or with `-` what was
/// piped to stdin, invalid UTF-8 replaced (a diff of a Latin-1 file) and
/// trailing whitespace trimmed. Anything else piped is an error rather than
/// dropped unread, since the chat then reads its keys from the terminal.
fn startup_prompt(
    prompt: Option<String>,
    mut stdin: impl Read,
    terminals: Terminals,
) -> Result<Option<String>> {
    if !terminals.stdout {
        bail!(NO_TERMINAL);
    }
    match prompt.as_deref() {
        // Elsewhere crossterm cannot wait on `/dev/tty` (macOS's kqueue
        // refuses it), so the chat would die on its first key.
        Some("-") if !terminals.dev_tty_keys => {
            bail!("`-p -` needs Linux; pass the prompt as an argument")
        }
        Some("-") if terminals.stdin => {
            bail!("`-p -` reads the prompt from stdin, which is a terminal; pipe the prompt in")
        }
        Some("-") => {
            let mut bytes = Vec::new();
            stdin
                .read_to_end(&mut bytes)
                .context("reading the prompt from stdin")?;
            let text = String::from_utf8_lossy(&bytes);
            if text.trim().is_empty() {
                bail!("nothing was piped to `-p -`");
            }
            Ok(Some(text.trim_end().to_string()))
        }
        _ if !terminals.stdin && terminals.dev_tty_keys => bail!(
            "the interactive chat needs a terminal; use `-p -` to send what is piped as the prompt, or `nth run` for scripted use"
        ),
        _ if !terminals.stdin => bail!(NO_TERMINAL),
        _ => Ok(prompt),
    }
}

const NO_TERMINAL: &str = "the interactive chat needs a terminal; use `nth run` for scripted use";

/// The chat's `/connect` and `/resume` on `runtime`'s ChatGPT login, the
/// one its providers sign with. What the config says about the chat
/// itself travels with each prepared runtime.
pub(crate) fn settings(
    runtime: Runtime,
    subagents: Subagents,
    inbox: Inbox,
) -> Result<nth_tui::Settings> {
    Ok(nth_tui::Settings {
        chatgpt: runtime.chatgpt()?,
        loader: Some(runtime.reload(subagents, inbox)),
        startup_prompt: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where `nth -p -` works: a pipe on stdin, the chat drawn on a
    /// terminal, keys from `/dev/tty`.
    const PIPED: Terminals = Terminals {
        stdin: false,
        stdout: true,
        dev_tty_keys: true,
    };

    const TERMINAL: Terminals = Terminals {
        stdin: true,
        ..PIPED
    };

    #[test]
    fn a_dash_reads_the_prompt_from_a_pipe() {
        let piped = "diff --git a/x b/x\n+line\n".as_bytes();
        let prompt = startup_prompt(Some("-".into()), piped, PIPED).unwrap();
        assert_eq!(prompt.as_deref(), Some("diff --git a/x b/x\n+line"));
    }

    #[test]
    fn a_pipe_that_is_not_utf8_is_read_with_replacements() {
        let latin1: &[u8] = b"-caf\xe9\n+cafe\n";
        let prompt = startup_prompt(Some("-".into()), latin1, PIPED).unwrap();
        assert_eq!(prompt.as_deref(), Some("-caf\u{FFFD}\n+cafe"));
    }

    #[test]
    fn a_dash_on_a_terminal_is_an_error() {
        let e = startup_prompt(Some("-".into()), "unread".as_bytes(), TERMINAL).unwrap_err();
        assert!(e.to_string().contains("stdin, which is a terminal"), "{e}");
    }

    #[test]
    fn a_dash_needs_keys_from_dev_tty() {
        let elsewhere = Terminals {
            dev_tty_keys: false,
            ..PIPED
        };
        let e = startup_prompt(Some("-".into()), "piped".as_bytes(), elsewhere).unwrap_err();
        assert!(e.to_string().contains("`-p -` needs Linux"), "{e}");
        // Nor is a pipe there pointed at `-p -`.
        let e = startup_prompt(None, "piped".as_bytes(), elsewhere).unwrap_err();
        assert_eq!(e.to_string(), NO_TERMINAL);
        let terminal = Terminals {
            stdin: true,
            ..elsewhere
        };
        let prompt = startup_prompt(Some("review".into()), "unread".as_bytes(), terminal).unwrap();
        assert_eq!(prompt.as_deref(), Some("review"));
    }

    #[test]
    fn no_terminal_to_draw_on_fails_before_reading() {
        let drawn_nowhere = Terminals {
            stdout: false,
            ..PIPED
        };
        let mut piped = "unread".as_bytes();
        let e = startup_prompt(Some("-".into()), &mut piped, drawn_nowhere).unwrap_err();
        assert_eq!(e.to_string(), NO_TERMINAL);
        assert_eq!(piped, b"unread", "stdin was left alone");
    }

    #[test]
    fn an_empty_pipe_is_an_error() {
        let e = startup_prompt(Some("-".into()), " \n".as_bytes(), PIPED).unwrap_err();
        assert!(e.to_string().contains("nothing was piped"), "{e}");
    }

    #[test]
    fn a_prompt_is_sent_as_given_and_stdin_left_alone() {
        let prompt = startup_prompt(Some("review".into()), "unread".as_bytes(), TERMINAL).unwrap();
        assert_eq!(prompt.as_deref(), Some("review"));
        assert_eq!(
            startup_prompt(None, "unread".as_bytes(), TERMINAL).unwrap(),
            None
        );
    }

    #[test]
    fn a_pipe_without_a_dash_is_an_error_not_dropped() {
        for prompt in [None, Some("review".to_string())] {
            let e = startup_prompt(prompt, "piped".as_bytes(), PIPED).unwrap_err();
            assert!(e.to_string().contains("`-p -`"), "{e}");
        }
    }
}
