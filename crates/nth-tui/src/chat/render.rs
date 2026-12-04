//! Wraps transcript entries into styled lines for the current width, and
//! caches them so only what changed is wrapped again.

use hoodrich::Change;
use nth_icons::icons;
use nth_protocol::ToolCall;
use nth_session::inbox::NoticeSummary;
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use super::transcript::{Entry, OUTPUT_LINES, ToolState, Transcript, Wrapped};
use crate::{
    rich::{self, Link, Markdown},
    settings::ChatSettings,
    theme::{BAR, BAR_WIDTH, INDENT, dim},
};

impl Transcript {
    /// Wraps whatever changed for `width` and returns the total line count.
    pub fn layout(&mut self, width: u16, settings: ChatSettings) -> usize {
        if width != self.width || settings != self.settings {
            self.width = width;
            self.settings = settings;
            self.items.iter_mut().for_each(|item| item.lines = None);
            self.revision = self.revision.wrapping_add(1);
        }
        let mut previous: Option<&Entry> = None;
        let mut total = 0;
        for item in &mut self.items {
            if item.lines.is_none() || is_live(&item.entry) {
                let mut wrapped = Wrapped {
                    lines: Vec::new(),
                    links: Vec::new(),
                };
                // Every entry stands apart from the one before it.
                if previous.is_some() {
                    wrapped.lines.push(Line::default());
                }
                wrapped.extend(render(&item.entry, &self.cwd, width, settings));
                item.lines = Some(wrapped);
            }
            total += item.lines.as_ref().map_or(0, |w| w.lines.len());
            previous = Some(&item.entry);
        }
        total
    }

    /// The lines in `top..top + height`, as wrapped by the last `layout`.
    pub fn visible(&self, top: usize, height: usize) -> Vec<Line<'static>> {
        self.items
            .iter()
            .flat_map(|item| item.lines.iter().flat_map(|w| &w.lines))
            .skip(top)
            .take(height)
            .cloned()
            .collect()
    }
}

impl Transcript {
    pub fn search_revision(&self) -> u64 {
        self.revision
    }

    pub fn search_rows(&self) -> Vec<crate::search::Row> {
        crate::search::rows(
            self.items
                .iter()
                .flat_map(|item| item.lines.iter().flat_map(|w| &w.lines)),
            0,
        )
    }
}

impl Wrapped {
    /// Appends `more` below what is there, its links' rows moved down.
    fn extend(&mut self, more: Wrapped) {
        let below = self.lines.len();
        self.lines.extend(more.lines);
        self.links.extend(more.links.into_iter().map(|link| Link {
            row: link.row + below,
            ..link
        }));
    }

    fn plain(lines: Vec<Line<'static>>) -> Self {
        Self {
            lines,
            links: Vec::new(),
        }
    }

    /// `prefix` columns put in front of every row.
    fn indented(self, prefix: usize) -> Self {
        Self {
            lines: self.lines,
            links: self
                .links
                .into_iter()
                .map(|link| link.shifted(prefix))
                .collect(),
        }
    }
}

impl From<Markdown> for Wrapped {
    fn from(markdown: Markdown) -> Self {
        Self {
            lines: markdown.lines,
            links: markdown.links,
        }
    }
}

/// An entry whose line changes without an event, so it is redrawn each frame.
fn is_live(entry: &Entry) -> bool {
    matches!(entry, Entry::Reasoning { took: None, .. })
}

fn render(entry: &Entry, cwd: &std::path::Path, width: u16, settings: ChatSettings) -> Wrapped {
    let dim = dim();
    let lines = match entry {
        Entry::User(text) => return barred_markdown(text, width, Style::new().fg(Color::Green)),
        Entry::Compacted(summary) => {
            // The first line with something on it: a model may open with a
            // blank, and a summary that says nothing is not shown as empty.
            let first = summary
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or_default();
            let said = match first.is_empty() {
                true => "compacted".to_string(),
                false => format!("compacted · {first}"),
            };
            vec![Line::from(vec![
                Span::raw(INDENT),
                Span::styled(
                    format!("{} ", icons().context),
                    Style::new().fg(Color::Magenta),
                ),
                Span::styled(said, dim),
            ])]
        }
        Entry::PlanEdits(edits) => vec![Line::from(vec![
            Span::raw(INDENT),
            Span::styled(
                format!("{} ", icons().plan_edits),
                Style::new().fg(Color::Magenta),
            ),
            Span::styled(
                format!("plan edits · +{} -{}", edits.added, edits.removed),
                dim,
            ),
        ])],
        Entry::Notice(NoticeSummary::Wakeup) => {
            vec![Line::styled(format!("{INDENT}scheduled wakeup"), dim)]
        }
        Entry::Notice(NoticeSummary::OutputLimit) => vec![Line::from(vec![
            Span::raw(INDENT),
            Span::styled(
                format!("{} ", icons().retry),
                Style::new().fg(Color::Yellow),
            ),
            Span::styled("continued after the output token limit", dim),
        ])],
        Entry::Notice(NoticeSummary::Monitor {
            id,
            description,
            lines,
            ended,
        }) => {
            let said = match (ended, lines) {
                (Some(ended), _) => ended.clone(),
                (None, 1) => "1 line".to_string(),
                (None, n) => format!("{n} lines"),
            };
            vec![Line::from(vec![
                Span::raw(INDENT),
                Span::styled(
                    format!("{} ", icons().tool.monitor),
                    Style::new().fg(Color::Magenta),
                ),
                Span::styled(format!("monitor {id} · {description} · {said}"), dim),
            ])]
        }
        Entry::Notice(NoticeSummary::Task {
            id,
            name,
            agent,
            state,
            ..
        }) => vec![Line::from(vec![
            Span::raw(INDENT),
            Span::styled(
                format!("{} ", icons().subagent),
                Style::new().fg(Color::Magenta),
            ),
            Span::styled(
                match name {
                    Some(name) => format!("subagent {name} #{id} · {agent} · {state}"),
                    None => format!("subagent {id} · {agent} · {state}"),
                },
                dim,
            ),
        ])],
        Entry::Notice(NoticeSummary::Work {
            cycle,
            item,
            task,
            name,
            agent,
            state,
            outcome,
            progress,
        }) => {
            let mut said = format!("work {cycle}/{item} · {state}");
            if let Some(outcome) = outcome {
                said.push_str(&format!(" {outcome}"));
            }
            if let Some((done, total)) = progress {
                said.push_str(&format!(" {done}/{total}"));
            }
            if let Some(name) = name {
                said.push_str(&format!(" · {name}"));
            }
            said.push_str(&format!(" · @{agent} #{task}"));
            vec![Line::from(vec![
                Span::raw(INDENT),
                Span::styled(
                    format!("{} ", icons().tab.work),
                    Style::new().fg(Color::Magenta),
                ),
                Span::styled(said, dim),
            ])]
        }
        Entry::Notice(NoticeSummary::Instructions { path, change }) => {
            let name = path.rsplit('/').next().unwrap_or(path);
            vec![Line::from(vec![
                Span::raw(INDENT),
                Span::styled(
                    format!("{} ", icons().instructions),
                    Style::new().fg(Color::Magenta),
                ),
                Span::styled(format!("{name} {change}"), dim),
            ])]
        }
        Entry::Notice(NoticeSummary::Curio {
            curio, revision, ..
        }) => vec![Line::styled(
            format!(
                "{INDENT}{} review feedback · {curio} · r{revision}",
                icons().curio
            ),
            dim,
        )],
        Entry::Answer(text) => {
            return barred_markdown(text, width, Style::new().fg(Color::Blue));
        }
        Entry::Retry {
            attempt,
            delay,
            unreachable,
        } => vec![Line::from(vec![
            Span::raw(INDENT),
            Span::styled(
                format!("{} ", icons().retry),
                Style::new().fg(Color::Yellow),
            ),
            Span::styled(
                nth_protocol::retry_label(*attempt, *delay, unreachable.as_deref()),
                dim,
            ),
        ])],
        Entry::TurnError(e) => {
            let red = Style::new().fg(Color::Red);
            barred(&format!("{} {e}", icons().fail), width, red, red)
        }
        Entry::Reasoning {
            started,
            took,
            text,
        } => {
            let timing = match took {
                None => format!("thinking · {:.1}s", started.elapsed().as_secs_f64()),
                // A resumed session's reasoning; how long it took isn't saved.
                Some(took) if took.is_zero() => "thought".to_string(),
                Some(took) => format!("thought · {:.1}s", took.as_secs_f64()),
            };
            let mut lines = vec![Line::styled(
                format!("{INDENT}{} {timing}", icons().thinking),
                dim,
            )];
            if !settings.thinking {
                return Wrapped::plain(lines);
            }
            // Plain text rather than markdown: reasoning is raw prose, often
            // with half-written markup.
            let body = dim.add_modifier(Modifier::ITALIC);
            lines.extend(prefixed(text, width, Span::raw(INDENT), body));
            lines
        }
        Entry::Tool {
            call,
            state,
            output,
            notes,
        } => {
            let output: &[String] = if settings.tool_output { output } else { &[] };
            return tool(call, state, output, notes, cwd, width);
        }
        Entry::TurnDone {
            model,
            tool_calls,
            elapsed,
        } => {
            let calls = match tool_calls {
                0 => String::new(),
                1 => " · 1 tool call".to_string(),
                n => format!(" · {n} tool calls"),
            };
            vec![Line::from(vec![
                Span::raw(INDENT),
                // Closes the turn as the thinking icon opens its thinking.
                Span::styled(
                    format!(
                        "{} {model}{calls} · {:.1}s",
                        icons().done,
                        elapsed.as_secs_f64()
                    ),
                    dim,
                ),
            ])]
        }
        Entry::Interrupted { elapsed } => vec![Line::from(vec![
            Span::raw(INDENT),
            Span::styled(
                format!("{} ", icons().interrupted),
                Style::new().fg(Color::Yellow),
            ),
            Span::styled(format!("interrupted · {:.1}s", elapsed.as_secs_f64()), dim),
        ])],
    };
    Wrapped::plain(lines)
}

/// A call as a row naming it, then its output and notes under one bar, so
/// they read as one block.
fn tool(
    call: &ToolCall,
    state: &ToolState,
    output: &[String],
    notes: &[super::after_write::Note],
    cwd: &std::path::Path,
    width: u16,
) -> Wrapped {
    let dim = dim();
    // A call is told apart by its tool's icon, not by a success mark: only
    // a failure stands out, in red.
    let name_style = match state {
        ToolState::Failed(_) => Style::new().fg(Color::Red),
        ToolState::Running | ToolState::Done => Style::new().fg(Color::Cyan),
    };
    let icon_style = match state {
        ToolState::Running => dim,
        ToolState::Done | ToolState::Failed(_) => name_style,
    };
    let bar = Style::new().fg(Color::Cyan);
    // `ToolCall::summary` already names a subagent's `task`/`work_assign`.
    let summary = call.summary(cwd);
    let mut spans = vec![
        Span::styled(BAR, bar),
        Span::styled(icons().tool_icon(&call.name), icon_style),
        Span::raw(" "),
        Span::styled(format!("{:<6} ", call.name), name_style),
        Span::styled(summary, dim),
    ];
    if let ToolState::Failed(e) = state {
        spans.push(Span::styled(format!("  {e}"), Style::new().fg(Color::Red)));
    }
    let mut wrapped = Wrapped::plain(vec![Line::from(spans)]);
    let room = usize::from(width.saturating_sub(BAR_WIDTH)).saturating_sub(INDENT.len());
    let mut shown =
        output_lines(call, output, room).indented(usize::from(BAR_WIDTH) + INDENT.len());
    for line in &mut shown.lines {
        let mut spans = vec![Span::styled(BAR, bar), Span::raw(INDENT)];
        spans.append(&mut line.spans);
        line.spans = spans;
    }
    wrapped.extend(shown);
    wrapped.lines.extend(notes.iter().map(|note| {
        Line::from(vec![
            Span::styled(BAR, bar),
            Span::raw(INDENT),
            note.span(cwd),
        ])
    }));
    wrapped
}

/// What a call produced, as fits its tool: files highlighted by their
/// language, an edit as a diff, a fetched page as markdown, anything else
/// as it came. Lines are not wrapped, except a page's prose: a row shows
/// the start of each.
fn output_lines(call: &ToolCall, output: &[String], room: usize) -> Wrapped {
    let args = serde_json::from_str::<serde_json::Value>(&call.arguments).unwrap_or_default();
    let arg = |key: &str| args[key].as_str().unwrap_or_default();
    let lines = match call.name.as_str() {
        "read" => read_lines(output, arg("filePath"), room),
        "write" => rich::code(&output.join("\n"), arg("filePath"), room),
        "edit" => edit_lines(arg("oldString"), arg("newString"), arg("filePath"), room),
        "webfetch" if matches!(arg("format"), "" | "markdown") => {
            let mut page = Wrapped::from(rich::markdown(&output.join("\n"), room));
            page.lines.truncate(OUTPUT_LINES);
            page.links.retain(|link| link.row < OUTPUT_LINES);
            return page;
        }
        _ => plain(output),
    };
    Wrapped::plain(lines)
}

fn plain(output: &[String]) -> Vec<Line<'static>> {
    output
        .iter()
        .map(|text| Line::styled(text.clone(), Style::new().fg(Color::Gray)))
        .collect()
}

/// The file's numbered lines highlighted behind a dim gutter of their
/// numbers. What is not a numbered line, a directory listing or the note
/// on where to read on, shows as it came.
fn read_lines(output: &[String], path: &str, room: usize) -> Vec<Line<'static>> {
    let numbered: Vec<(&str, &str)> = output
        .iter()
        .map_while(|line| {
            let (number, text) = line.split_once(": ").unwrap_or((line, ""));
            let numbered = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
            numbered.then_some((number, text))
        })
        .collect();
    let digits = numbered.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
    let source: Vec<&str> = numbered.iter().map(|(_, text)| *text).collect();
    let code = rich::code(&source.join("\n"), path, room.saturating_sub(digits + 1));
    let mut lines: Vec<Line<'static>> = numbered
        .iter()
        .zip(code)
        .map(|((number, _), line)| {
            let mut spans = vec![Span::styled(format!("{number:>digits$} "), dim())];
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect();
    lines.extend(plain(&output[numbered.len()..]));
    lines
}

/// The edit as a diff of what it replaced, behind a `+` or `-` gutter.
fn edit_lines(old: &str, new: &str, path: &str, room: usize) -> Vec<Line<'static>> {
    rich::code_diff(old, new, path, room.saturating_sub(GUTTER.len()))
        .into_iter()
        .take(OUTPUT_LINES)
        .map(|(change, line)| {
            let (mark, style) = match change {
                Change::Same => (GUTTER, Style::new()),
                Change::Added => ("+ ", Style::new().fg(Color::Green)),
                Change::Removed => ("- ", Style::new().fg(Color::Red)),
            };
            let mut spans = vec![Span::styled(mark, style)];
            spans.extend(line.spans.into_iter().map(|span| span.patch_style(style)));
            Line::from(spans)
        })
        .collect()
}

/// The gutter in front of an unchanged line of a diff.
const GUTTER: &str = "  ";

/// Markdown beside the message bar, wrapped to fit, the bar repeated on
/// every row, blank ones too, so a block reads as one.
fn barred_markdown(text: &str, width: u16, bar: Style) -> Wrapped {
    let room = usize::from(width.saturating_sub(BAR_WIDTH).max(1));
    let mut wrapped =
        Wrapped::from(rich::markdown(text.trim_matches('\n'), room)).indented(BAR_WIDTH.into());
    for line in &mut wrapped.lines {
        let mut spans = vec![Span::styled(BAR, bar)];
        spans.append(&mut line.spans);
        line.spans = spans;
    }
    wrapped
}

/// Wraps `text` to fit beside the message bar, repeating the bar on every
/// line. Blank lines inside the text keep the bar so a block reads as one.
fn barred(text: &str, width: u16, bar: Style, body: Style) -> Vec<Line<'static>> {
    prefixed(text, width, Span::styled(BAR, bar), body)
}

/// Wraps `text` to fit after `prefix`, repeating it on every line, blank
/// ones too.
fn prefixed(text: &str, width: u16, prefix: Span<'static>, body: Style) -> Vec<Line<'static>> {
    let room = usize::from(width).saturating_sub(prefix.width()).max(1);
    let text = text.trim_matches('\n').replace('\t', "    ");
    let mut lines = Vec::new();
    if text.is_empty() {
        return lines;
    }
    for raw in text.split('\n') {
        let raw = raw.trim_end();
        if raw.is_empty() {
            lines.push(Line::from(prefix.clone()));
            continue;
        }
        // Indented lines (code, nested lists) wrap under their own indent.
        let content = raw.trim_start();
        let indent = &raw[..raw.len() - content.len()];
        let indent = if indent.len() < room { indent } else { "" };
        let options = textwrap::Options::new(room)
            .initial_indent(indent)
            .subsequent_indent(indent);
        for piece in textwrap::wrap(content, options) {
            lines.push(Line::from(vec![
                prefix.clone(),
                Span::styled(piece.into_owned(), body),
            ]));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use nth_protocol::Event;
    use ratatui::style::{Color, Modifier};

    use crate::{
        chat::transcript::tests::{call, text, transcript},
        settings::ChatSettings,
    };

    #[test]
    fn a_compaction_is_a_one_line_divider() {
        let mut t = transcript();
        t.push_user("go".into());
        t.apply(&Event::Compacted {
            summary: "Objective: ship\n\n## Details".into(),
        });

        let total = t.layout(60, ChatSettings::default());
        let lines = t.visible(0, total);

        assert_eq!(
            text(&lines),
            ["▎ go", "", "  ◘ compacted · Objective: ship"],
            "one line, the summary's first"
        );
        let divider = &lines[2];
        assert_eq!(divider.spans[1].style.fg, Some(Color::Magenta), "the icon");
        assert!(
            divider.spans[2].style.add_modifier.contains(Modifier::DIM),
            "the words stay dim, like the other dividers"
        );
    }

    #[test]
    fn a_compaction_with_nothing_to_say_says_just_compacted() {
        // A model may lead with a blank; the first real line shows instead.
        let mut blank = transcript();
        blank.apply(&Event::Compacted {
            summary: "\n\n# Objective\nrest".into(),
        });
        let total = blank.layout(60, ChatSettings::default());
        assert_eq!(
            text(&blank.visible(0, total)),
            ["  ◘ compacted · # Objective"]
        );

        let mut empty = transcript();
        empty.apply(&Event::Compacted {
            summary: " \n".into(),
        });
        let total = empty.layout(60, ChatSettings::default());
        assert_eq!(text(&empty.visible(0, total)), ["  ◘ compacted"]);
    }

    #[test]
    fn a_long_compaction_summary_stays_one_row() {
        let mut t = transcript();
        t.apply(&Event::Compacted {
            summary: "Objective: ship everything and more\nsecond line".into(),
        });

        // The first line is clipped by the pane, not wrapped: a divider.
        let total = t.layout(20, ChatSettings::default());
        assert_eq!(total, 1, "one row whatever the summary says");
    }

    #[test]
    fn wraps_under_the_bar_and_separates_blocks() {
        let mut t = transcript();
        t.push_user("one two three".into());
        t.apply(&Event::ToolStarted(call("1")));
        t.apply(&Event::ToolStarted(call("2")));
        t.apply(&Event::TextDelta("ok\n\n*leaning* tower".into()));

        let total = t.layout(10, ChatSettings::default());

        assert_eq!(
            text(&t.visible(0, total)),
            [
                "▎ one two",
                "▎ three",
                "",
                "▎ ≡ read   src/a.rs",
                "",
                "▎ ≡ read   src/a.rs",
                "",
                "▎ ok",
                "▎ ",
                "▎ leaning",
                "▎ tower",
            ]
        );
        let lines = t.visible(0, total);
        assert!(
            lines[9].spans[1]
                .style
                .add_modifier
                .contains(Modifier::ITALIC)
        );
        assert_eq!(
            text(&t.visible(3, 3)),
            ["▎ ≡ read   src/a.rs", "", "▎ ≡ read   src/a.rs"]
        );
    }

    #[test]
    fn a_work_notice_is_one_dim_row() {
        let notices = "<work_item cycle=\"01-a\" item=\"store\" task=\"3\" agent=\"general\" state=\"todo\" done=\"1\" total=\"2\">\n\
                    - [x] one\n- [ ] two\n</work_item>\n\
                    <work_item cycle=\"01-a\" item=\"store\" task=\"3\" agent=\"general\" state=\"stalled\" quiet=\"2m0s\"/>";
        let mut t = crate::chat::transcript::Transcript::replay(
            "/repo".into(),
            &[nth_protocol::Message::User(notices.into())],
        );

        let total = t.layout(60, ChatSettings::default());

        let lines = t.visible(0, total);
        assert_eq!(
            text(&lines),
            [
                "  ⊞ work 01-a/store · todo 1/2 · @general #3",
                "",
                "  ⊞ work 01-a/store · stalled · @general #3",
            ]
        );
        assert_eq!(lines[0].spans[1].style.fg, Some(Color::Magenta));
    }

    #[test]
    fn scheduled_wakeup_replays_as_a_notice_beside_user_text() {
        let mut t = crate::chat::transcript::Transcript::replay(
            "/repo".into(),
            &[nth_protocol::Message::User(
                "<wakeup type=\"scheduled\">\nScheduled wakeup.\n</wakeup>\n\ncontinue".into(),
            )],
        );
        let total = t.layout(60, ChatSettings::default());
        let lines = t.visible(0, total);
        assert_eq!(text(&lines), ["  scheduled wakeup", "", "▎ continue"]);
        assert!(lines[0].style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn the_note_after_a_cut_reply_is_a_notice_row() {
        let note = nth_session::output_limit_note(true);
        let mut t = transcript();
        t.apply(&Event::Notice(note.into()));
        // A notice that waited goes in front of it, in the same message.
        t.apply(&Event::Notice(format!(
            "<monitor id=\"1\" description=\"ci\" log=\"/l/1.log\">\nfailed\n</monitor>\n{note}"
        )));
        let total = t.layout(60, ChatSettings::default());
        let lines = t.visible(0, total);
        let continued = format!(
            "  {} continued after the output token limit",
            nth_icons::icons().retry
        );
        assert_eq!(
            text(&lines),
            [
                continued.as_str(),
                "",
                &format!(
                    "  {} monitor 1 · ci · 1 line",
                    nth_icons::icons().tool.monitor
                ),
                "",
                continued.as_str(),
            ]
        );
        assert_eq!(lines[0].spans[1].style.fg, Some(Color::Yellow));
    }

    #[test]
    fn reasoning_wraps_in_italics_under_its_timing() {
        let mut t = transcript();
        t.apply(&Event::ReasoningDelta("look at the".into()));
        t.apply(&Event::ReasoningDelta(" file\n\nthen".into()));
        t.apply(&Event::TextDelta("ok".into()));

        let total = t.layout(12, ChatSettings::default());

        let lines = t.visible(0, total);
        assert!(text(&lines)[0].starts_with("  ∴ thought · "));
        assert_eq!(
            text(&lines)[1..],
            ["  look at", "  the file", "  ", "  then", "", "▎ ok"]
        );
        assert!(
            lines[1].spans[1]
                .style
                .add_modifier
                .contains(Modifier::ITALIC)
        );
    }

    #[test]
    fn the_turn_footer_sits_apart_from_the_turn() {
        let mut t = transcript();
        t.push_user("go".into());
        t.apply(&Event::ToolStarted(call("1")));
        t.finish_turn(Ok(()), "glm", std::time::Duration::from_secs(2));

        let total = t.layout(40, ChatSettings::default());

        assert_eq!(
            text(&t.visible(0, total)),
            [
                "▎ go",
                "",
                "▎ ≡ read   src/a.rs",
                "",
                "  ∎ glm · 1 tool call · 2.0s",
            ]
        );
    }

    #[test]
    fn tool_output_sits_under_its_row() {
        let mut t = transcript();
        t.apply(&Event::ToolStarted(call("1")));
        t.apply(&Event::ToolOutput {
            call_id: "1".into(),
            text: "fn main() {}\n".into(),
        });
        t.apply(&Event::ToolStarted(call("2")));

        let total = t.layout(40, ChatSettings::default());

        assert_eq!(
            text(&t.visible(0, total)),
            [
                "▎ ≡ read   src/a.rs",
                "▎   fn main() {}",
                "",
                "▎ ≡ read   src/a.rs",
            ]
        );
    }

    #[test]
    fn settings_hide_thinking_and_tool_output() {
        let mut t = transcript();
        t.apply(&Event::ReasoningDelta("look at the file".into()));
        t.apply(&Event::ToolStarted(call("1")));
        t.apply(&Event::ToolOutput {
            call_id: "1".into(),
            text: "fn main() {}\n".into(),
        });
        let hidden = ChatSettings {
            thinking: false,
            tool_output: false,
        };

        let total = t.layout(40, hidden);
        let shown = text(&t.visible(0, total));
        assert!(shown[0].starts_with("  ∴ thought · "));
        assert_eq!(shown[1..], ["", "▎ ≡ read   src/a.rs"]);

        let total = t.layout(40, ChatSettings::default());
        let shown = text(&t.visible(0, total));
        assert_eq!(shown[1], "  look at the file", "shown again once on");
        assert_eq!(shown[4], "▎   fn main() {}");
    }

    #[test]
    fn a_loaded_skill_is_one_row() {
        let mut t = transcript();
        let skill = nth_protocol::ToolCall {
            id: "1".into(),
            name: "skill".into(),
            arguments: r#"{"name":"research-opencode"}"#.into(),
        };
        t.apply(&Event::ToolStarted(skill.clone()));
        t.apply(&Event::ToolFinished {
            call: skill,
            result: Ok("<skill_content name=\"research-opencode\">\nlots of body\n".into()),
        });

        let total = t.layout(40, ChatSettings::default());

        assert_eq!(text(&t.visible(0, total)), ["▎ ✦ skill  research-opencode"]);
    }

    #[test]
    fn a_task_row_names_the_subagent_once() {
        let mut t = transcript();
        let task = nth_protocol::ToolCall {
            id: "1".into(),
            name: "task".into(),
            arguments: r#"{"name":"Cedar","description":"find tabs","prompt":"go","subagent_type":"explore"}"#
                .into(),
        };
        t.apply(&Event::ToolStarted(task));

        let total = t.layout(60, ChatSettings::default());

        assert_eq!(text(&t.visible(0, total)), ["▎ ↳ task   Cedar · find tabs"]);
    }

    #[test]
    fn a_work_assign_row_names_the_subagent_once() {
        let mut t = transcript();
        let assign = nth_protocol::ToolCall {
            id: "1".into(),
            name: "work_assign".into(),
            arguments: r#"{"name":"Finch","cycle":1,"item":"ui","subagent_type":"general"}"#.into(),
        };
        t.apply(&Event::ToolStarted(assign));

        let total = t.layout(60, ChatSettings::default());

        assert_eq!(text(&t.visible(0, total)), ["▎ ⊞ work_assign Finch · ui"]);
    }

    #[test]
    fn a_write_shows_its_format_note_and_errors() {
        let mut t = transcript();
        let write = nth_protocol::ToolCall {
            id: "1".into(),
            name: "write".into(),
            arguments: r#"{"filePath":"/repo/src/a.rs","content":"fn main() {\n    let x: u8 = \"no\";\n}"}"#
                .into(),
        };
        t.apply(&Event::ToolStarted(write.clone()));
        t.apply(&Event::ToolFinished {
            call: write,
            result: Ok("Wrote file: /repo/src/a.rs\n\n\
                Formatted with rustfmt.\n\n\
                LSP errors detected in this file, please fix:\n\
                <diagnostics file=\"/repo/src/a.rs\">\n\
                ERROR [2:18] mismatched types\n\
                </diagnostics>"
                .into()),
        });

        let total = t.layout(60, ChatSettings::default());
        let lines = t.visible(0, total);

        assert_eq!(
            trimmed(&lines),
            [
                "▎ > write  src/a.rs",
                "▎   fn main() {",
                "▎       let x: u8 = \"no\";",
                "▎   }",
                "▎   Formatted with rustfmt.",
                "▎   src/a.rs",
                "▎     ERROR [2:18] mismatched types",
            ]
        );
        assert!(
            lines[1]
                .spans
                .iter()
                .any(|s| s.content == "fn" && matches!(s.style.fg, Some(Color::Rgb(..)))),
            "highlighted"
        );
        let note = lines[4].spans.last().expect("note");
        assert!(note.style.add_modifier.contains(Modifier::DIM), "dim");
        for line in &lines[5..] {
            let fg = line.spans.last().expect("span").style.fg;
            assert_eq!(fg, Some(Color::Red), "{line}");
        }
    }

    #[test]
    fn an_answered_question_is_one_row() {
        let mut t = transcript();
        let question = nth_protocol::ToolCall {
            id: "1".into(),
            name: "question".into(),
            arguments: r#"{"questions":[{"header":"Auth"}]}"#.into(),
        };
        t.apply(&Event::ToolStarted(question.clone()));
        t.apply(&Event::ToolFinished {
            call: question,
            result: Ok("The user answered:\n\"Which auth?\" = OAuth".into()),
        });

        let total = t.layout(40, ChatSettings::default());

        assert_eq!(text(&t.visible(0, total)), ["▎ ? question Auth"]);
    }

    fn trimmed(lines: &[ratatui::text::Line]) -> Vec<String> {
        text(lines)
            .iter()
            .map(|l| l.trim_end().to_string())
            .collect()
    }

    #[test]
    fn a_message_renders_its_markdown() {
        let mut t = transcript();
        t.push_user("make it **bold**".into());

        let total = t.layout(40, ChatSettings::default());
        let lines = t.visible(0, total);

        assert_eq!(text(&lines), ["▎ make it bold"]);
        let bold = lines[0]
            .spans
            .iter()
            .find(|s| s.content == "bold")
            .expect("bold");
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn a_read_is_highlighted_behind_its_line_numbers() {
        let mut t = transcript();
        t.apply(&Event::ToolStarted(call("1")));
        t.apply(&Event::ToolOutput {
            call_id: "1".into(),
            text: "9: fn a() {}\n10: fn b() {}\n\n(Showing lines 9-10 of 20.)".into(),
        });

        let total = t.layout(40, ChatSettings::default());
        let lines = t.visible(0, total);

        assert_eq!(
            trimmed(&lines),
            [
                "▎ ≡ read   src/a.rs",
                "▎    9 fn a() {}",
                "▎   10 fn b() {}",
                "▎",
                "▎   (Showing lines 9-10 of 20.)",
            ]
        );
        assert!(lines[1].spans[2].style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn an_edit_shows_what_it_changed() {
        let mut t = transcript();
        let edit = nth_protocol::ToolCall {
            id: "1".into(),
            name: "edit".into(),
            arguments: r#"{"filePath":"/repo/src/a.rs","oldString":"let a = 1;\nlet b = 2;","newString":"let a = 1;\nlet b = 3;"}"#
                .into(),
        };
        t.apply(&Event::ToolStarted(edit));

        let total = t.layout(40, ChatSettings::default());
        let lines = t.visible(0, total);

        assert_eq!(
            trimmed(&lines),
            [
                "▎ ± edit   src/a.rs",
                "▎     let a = 1;",
                "▎   - let b = 2;",
                "▎   + let b = 3;",
            ]
        );
        assert_eq!(lines[2].spans[2].style.fg, Some(Color::Red));
        assert_eq!(lines[3].spans[3].style.fg, Some(Color::Green));
    }

    #[test]
    fn a_fetched_page_shows_as_markdown() {
        let mut t = transcript();
        let fetch = nth_protocol::ToolCall {
            id: "1".into(),
            name: "webfetch".into(),
            arguments: r#"{"url":"https://example.com"}"#.into(),
        };
        t.apply(&Event::ToolStarted(fetch.clone()));
        t.apply(&Event::ToolFinished {
            call: fetch,
            result: Ok("# Example\n\nSome text.".into()),
        });

        let total = t.layout(40, ChatSettings::default());

        assert_eq!(
            trimmed(&t.visible(0, total)),
            [
                "▎ ↓ webfetch https://example.com",
                "▎   Example",
                "▎",
                "▎   Some text.",
            ]
        );
    }

    #[test]
    fn rewraps_when_the_width_changes() {
        let mut t = transcript();
        t.push_user("one two three".into());

        assert_eq!(t.layout(10, ChatSettings::default()), 2);
        assert_eq!(t.layout(40, ChatSettings::default()), 1);
    }
}
