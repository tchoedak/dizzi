//! The terminal's mode while a turn runs: no echo and no line buffering,
//! signals still on. What the human types then waits in the terminal's
//! queue, unseen, and reaches the prompt's editor when the turn ends; it
//! never lands in the middle of the live box. Ctrl-C still raises SIGINT.

use std::io;
use std::sync::{Arc, Mutex};

use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions, Termios};

#[derive(Clone, Default)]
pub struct Tty(Arc<Mutex<Option<Termios>>>);

impl Tty {
    /// Turns echo and line buffering off, keeping the mode to restore.
    pub fn hush(&self) -> io::Result<()> {
        let stdin = io::stdin();
        let mut saved = self.0.lock().map_err(|_| io::Error::other("tty lock"))?;
        if saved.is_some() {
            return Ok(());
        }
        let before = tcgetattr(&stdin)?;
        let mut quiet = before.clone();
        quiet
            .local_modes
            .remove(LocalModes::ECHO | LocalModes::ICANON);
        tcsetattr(&stdin, OptionalActions::Now, &quiet)?;
        *saved = Some(before);
        Ok(())
    }

    /// Puts back the mode `hush` changed, and the cursor.
    pub fn restore(&self) -> io::Result<()> {
        let mut saved = self.0.lock().map_err(|_| io::Error::other("tty lock"))?;
        if let Some(before) = saved.take() {
            tcsetattr(io::stdin(), OptionalActions::Now, &before)?;
        }
        use io::Write;
        let mut out = io::stdout();
        out.write_all(b"\x1b[?25h")?;
        out.flush()
    }
}
