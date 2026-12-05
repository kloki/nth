//! A monitor's tab: the command the model left running, how it is doing,
//! and the lines it printed, following the newest unless scrolled up.

use std::{collections::VecDeque, path::PathBuf, time::Instant};

use nth_protocol::Stream;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
};

use crate::{pager::Pager, theme};

/// The most lines a tab keeps; the log has all of them.
const KEPT_LINES: usize = 2000;
/// The most characters of the description a tab's label shows.
const LABEL_CHARS: usize = 20;

#[derive(Debug)]
pub struct MonitorView {
    pub description: String,
    pub command: String,
    pub log: PathBuf,
    /// A bash command moved to the background: it prints to its log only,
    /// so the tab has no lines to show.
    quiet: bool,
    started: Instant,
    /// Stdout lines so far, which are the model's events.
    events: usize,
    lines: VecDeque<(Stream, String)>,
    /// Lines dropped from the front to keep at most [`KEPT_LINES`].
    dropped: usize,
    /// Keeps the newest line in view as lines come.
    pub pager: Pager,
}

impl MonitorView {
    pub fn new(description: String, command: String, log: PathBuf, quiet: bool) -> Self {
        Self {
            description,
            command,
            log,
            quiet,
            started: Instant::now(),
            events: 0,
            lines: VecDeque::new(),
            dropped: 0,
            pager: Pager::following(),
        }
    }

    pub fn push(&mut self, stream: Stream, line: String) {
        if stream == Stream::Stdout {
            self.events += 1;
        }
        if self.lines.len() == KEPT_LINES {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back((stream, line));
    }

    /// The tab's name in the header: its description, cut short.
    pub fn label(&self) -> String {
        let mut description: String = self.description.chars().take(LABEL_CHARS).collect();
        if self.description.chars().count() > LABEL_CHARS {
            description.push('…');
        }
        description
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect, home: Option<&str>) {
        let lines = self.render(home);
        self.pager.render(frame, area, lines);
    }

    fn render(&self, home: Option<&str>) -> Vec<Line<'static>> {
        let dim = theme::dim();
        // The tab closes once the process stops, so it is always running.
        let elapsed = self.started.elapsed();
        let events = match (self.quiet, self.events) {
            (true, _) => "output in the log".to_string(),
            (false, 1) => "1 event".to_string(),
            (false, n) => format!("{n} events"),
        };
        let mut log = self.log.display().to_string();
        if let Some(rest) = home.and_then(|home| log.strip_prefix(home)) {
            log = format!("~{rest}");
        }
        let mut lines = vec![
            Line::from(vec![
                Span::styled(
                    format!("{} ", nth_icons::icons().tab.monitor),
                    Style::new().fg(Color::Cyan),
                ),
                Span::raw(self.command.clone()),
            ]),
            Line::from(vec![
                Span::styled("running", Style::new().fg(Color::Yellow)),
                Span::styled(format!(" · {}s · {events} · {log}", elapsed.as_secs()), dim),
            ]),
            Line::default(),
        ];
        if self.quiet {
            lines.push(Line::styled(
                "moved here from bash at its time limit; the model hears only how it ends",
                dim,
            ));
        }
        if self.dropped > 0 {
            lines.push(Line::styled(
                format!("… {} earlier lines in the log", self.dropped),
                dim,
            ));
        }
        lines.extend(self.lines.iter().map(|(stream, text)| match stream {
            Stream::Stdout => Line::raw(text.clone()),
            Stream::Stderr => Line::styled(text.clone(), dim),
            // What the model typed, between the output it answers.
            Stream::Stdin => Line::styled(
                format!("{} {text}", nth_icons::icons().stdin),
                Style::new().fg(Color::Cyan),
            ),
        }));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> MonitorView {
        MonitorView::new(
            "errors in the deploy log".into(),
            "tail -f".into(),
            "/l/1.log".into(),
            false,
        )
    }

    #[test]
    fn the_label_is_the_description_cut_short() {
        assert_eq!(view().label(), "errors in the deploy…");
    }

    #[test]
    fn what_the_model_wrote_is_cyan_and_no_event() {
        let mut view = view();
        view.push(Stream::Stdin, "1+1".into());
        assert_eq!(view.events, 0);
        let lines = view.render(None);
        let typed = lines.last().expect("a line");
        assert_eq!(typed.to_string(), "> 1+1");
        assert_eq!(typed.style.fg, Some(Color::Cyan));
    }

    #[test]
    fn a_quiet_monitor_points_to_its_log_and_counts_no_events() {
        let view = MonitorView::new("tests".into(), "cargo test".into(), "/l/2.log".into(), true);
        let lines: Vec<String> = view.render(None).iter().map(Line::to_string).collect();
        assert!(
            lines[1].starts_with("running · 0s · output in the log · /l/2.log"),
            "{lines:?}"
        );
        assert!(lines[3].starts_with("moved here from bash"), "{lines:?}");
    }

    #[test]
    fn keeps_the_newest_lines() {
        let mut view = view();
        for i in 0..KEPT_LINES + 2 {
            view.push(Stream::Stdout, i.to_string());
        }
        view.push(Stream::Stderr, "oops".into());
        assert_eq!(view.events, KEPT_LINES + 2);
        assert_eq!(view.dropped, 3);
        assert_eq!(view.lines.front().map(|(_, l)| l.as_str()), Some("3"));
    }
}
