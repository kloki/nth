//! ctrl+z: back to the shell, as ctrl+z does for any program there, and
//! `fg` brings nth back where it was, whatever panel was open. While nth is
//! stopped nothing of it runs, a turn included; it carries on after `fg`.

use super::App;
use crate::terminal::Screen;

impl App {
    /// Asks the loop to stop nth after this step; it owns the terminal and
    /// the key stream that go back to the shell meanwhile.
    pub(super) fn ask_suspend(&mut self) {
        self.pending_suspend = true;
    }

    /// Gives the terminal and `input` back as they were before nth started,
    /// stops nth, and takes both back once the shell continues it; the next
    /// draw repaints everything. A screen that will not let go is a hint.
    pub(super) fn suspend<S: Screen>(
        &mut self,
        screen: &mut S,
        input: &mut Option<S::Input>,
    ) -> anyhow::Result<()> {
        if !std::mem::take(&mut self.pending_suspend) {
            return Ok(());
        }
        if let Err(e) = screen.suspend(input) {
            self.hint = Some(format!("cannot suspend: {e}").into());
            return Ok(());
        }
        let stopped = (self.stop)();
        // Taken back even when the signal failed, since `suspend` already
        // gave the terminal away.
        *input = Some(screen.resume()?);
        if let Err(e) = stopped {
            self.hint = Some(format!("cannot suspend: {e}").into());
        }
        Ok(())
    }
}
