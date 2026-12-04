//! The questions a tool asks you, in the input panel one batch at a time.

use nth_protocol::{Ask, Reply};

use super::{App, input::Input, keys::Action};
use crate::question::QuestionPanel;

impl App {
    /// A key while questions are open.
    pub(super) fn key_question(&mut self, action: Action) {
        let Input::Question(panel) = &mut self.input else {
            return;
        };
        let editing = panel.editing();
        let answers = match action {
            Action::SelectNext => {
                panel.next();
                None
            }
            Action::SelectPrev => {
                panel.prev();
                None
            }
            Action::NextTab => {
                panel.next_tab();
                None
            }
            Action::PrevTab => {
                panel.prev_tab();
                None
            }
            Action::Insert(c) => panel.insert(c),
            Action::Submit => panel.enter(),
            // Esc declines the questions; the turn runs on, and a
            // second Esc at the prompt cancels it as usual.
            Action::Interrupt | Action::ClearOrQuit => {
                self.reply(Reply::Declined);
                return;
            }
            // ←→ edit the open field while it is highlighted, and move
            // between questions anywhere else.
            Action::Right if !editing => {
                panel.next_tab();
                None
            }
            Action::Left if !editing => {
                panel.prev_tab();
                None
            }
            action => {
                if let Some(open) = panel.open_mut() {
                    match action {
                        Action::Backspace => open.backspace(),
                        Action::Delete => open.delete(),
                        Action::Left => open.left(),
                        Action::Right => open.right(),
                        _ => {}
                    }
                }
                None
            }
        };
        if let Some(answers) = answers {
            self.reply(Reply::Answered(answers));
        }
    }

    /// Shows a tool's questions in the prompt's place, or queues them:
    /// behind the ones showing, since calls run in parallel and several can
    /// ask at once, and behind any other panel you have open, whose next
    /// keys are meant for it, not for answering.
    pub(super) fn on_ask(&mut self, ask: Ask) {
        self.asks.push_back(ask);
        self.show_waiting_ask();
    }

    /// Shows the first questions waiting once the prompt is back, as after
    /// a reply or when the panel they waited behind closes.
    pub(super) fn show_waiting_ask(&mut self) {
        if !matches!(self.input, Input::Prompt) {
            return;
        }
        if let Some(ask) = self.asks.pop_front() {
            // The prompt keeps its text underneath, as with any panel.
            self.completion = None;
            self.input = Input::Question(QuestionPanel::new(ask));
        }
    }

    /// Whether questions show or wait behind another panel.
    pub(super) fn asking(&self) -> bool {
        matches!(self.input, Input::Question(_)) || !self.asks.is_empty()
    }

    /// Answers the questions showing, then shows the next ones waiting.
    pub(super) fn reply(&mut self, reply: Reply) {
        if let Input::Question(panel) = std::mem::replace(&mut self.input, Input::Prompt) {
            panel.reply(reply);
        }
        self.show_waiting_ask();
    }

    /// Closes the question panel when its turn ends: the tools that asked
    /// are gone, so there is nobody left to answer.
    pub(super) fn drop_asks(&mut self) {
        self.asks.clear();
        while self.channels.asks.rx.try_recv().is_ok() {}
        if matches!(self.input, Input::Question(_)) {
            self.input = Input::Prompt;
        }
    }
}

#[cfg(test)]
mod tests {
    use nth_protocol::{Answer, Question};
    use ratatui::style::Color;

    use super::*;
    use crate::{
        app::{
            keys::Action,
            tests::{rows, tab_colour, test_app},
        },
        question::tests::question,
    };

    /// An ask for `questions`, and where its reply lands.
    fn ask(questions: Vec<Question>) -> (Ask, tokio::sync::oneshot::Receiver<Reply>) {
        let (reply, replied) = tokio::sync::oneshot::channel();
        let ask = Ask {
            call_id: "1".into(),
            questions,
            reply,
        };
        (ask, replied)
    }

    #[test]
    fn a_question_turns_the_chat_tab_magenta() {
        let mut app = test_app();
        assert_eq!(tab_colour(&mut app, "› Chat"), Color::Reset);
        let (ask, _replied) = ask(vec![question("auth", false, &["oauth", "key"])]);
        app.on_ask(ask);
        assert_eq!(tab_colour(&mut app, "› Chat"), Color::Magenta);
    }

    #[test]
    fn a_question_takes_the_prompts_place_and_answers_the_tool() {
        let mut app = test_app();
        app.prompt.insert_str("half typed");
        let (ask, mut replied) = ask(vec![question("auth", false, &["oauth", "key"])]);
        app.on_ask(ask);
        let asking = rows(&mut app);

        assert_eq!(
            crate::app::tests::status_row(&asking, 0).trim_end(),
            " /repo 0m",
            "the status bar stays"
        );
        let panel: Vec<&str> = asking[8..13].iter().map(|r| r.trim_end()).collect();
        assert_eq!(
            panel,
            [
                " ▎ question      ↑↓ · 1-2 · enter · esc",
                " ▎ Which auth?",
                " ▎ → 1. oauth",
                " ▎   2. key",
                " ▎   3. Type your own answer…",
            ]
        );

        app.apply(Action::SelectNext);
        app.apply(Action::Submit);

        assert!(matches!(app.input, Input::Prompt));
        assert_eq!(app.prompt.text(), "half typed", "the prompt kept its text");
        assert_eq!(
            replied.try_recv(),
            Ok(Reply::Answered(vec![Answer {
                picked: vec!["key".into()],
                typed: None,
            }]))
        );
    }

    #[test]
    fn esc_declines_and_the_next_question_follows() {
        let mut app = test_app();
        let (first, mut declined) = ask(vec![question("auth", false, &["a", "b"])]);
        let (second, _) = ask(vec![question("checks", true, &["a", "b"])]);
        app.on_ask(first);
        app.on_ask(second);

        app.apply(Action::Interrupt);

        assert_eq!(declined.try_recv(), Ok(Reply::Declined));
        match &app.input {
            Input::Question(panel) => assert_eq!(panel.questions()[0].header, "checks"),
            _ => panic!("the queued question shows"),
        }

        app.drop_asks();
        assert!(matches!(app.input, Input::Prompt), "gone with the turn");
    }

    #[test]
    fn a_question_waits_until_the_open_panel_closes() {
        let mut app = test_app();
        app.open_settings();
        let (ask, mut replied) = ask(vec![question("auth", false, &["oauth", "key"])]);
        app.on_ask(ask);
        app.settle();

        let open = rows(&mut app);
        assert_eq!(
            open[10].trim_end(),
            " ▎ settings",
            "the settings panel stays"
        );
        assert_eq!(
            tab_colour(&mut app, "› Chat"),
            Color::Magenta,
            "the chat tab still says a question waits"
        );
        app.apply(Action::SelectNext);
        app.apply(Action::Submit);
        assert!(
            matches!(app.input, Input::Settings(_)),
            "keys go to settings"
        );
        assert!(replied.try_recv().is_err(), "nothing answered the question");

        app.apply(Action::Interrupt);
        app.settle();

        let asking = rows(&mut app);
        assert_eq!(asking[9].trim_end(), " ▎ Which auth?", "the question shows");
        app.apply(Action::Submit);
        assert_eq!(
            replied.try_recv(),
            Ok(Reply::Answered(vec![Answer {
                picked: vec!["oauth".into()],
                typed: None,
            }]))
        );
    }
}
