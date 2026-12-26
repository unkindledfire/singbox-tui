use std::{
    cell::RefCell,
    io::{self, Write},
    rc::Rc,
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use crossterm::{
    cursor::Show,
    event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::layout::Rect;
use tokio::sync::mpsc;

pub struct Output {
    pub(super) frames: mpsc::Sender<Vec<u8>>,
    size: mpsc::Receiver<Rect>,
    completion: Option<mpsc::Receiver<Result<()>>>,
}

impl Output {
    pub fn start() -> Result<Self> {
        let (frames, frame_rx) = mpsc::channel(1);
        let (size_tx, size) = mpsc::channel(1);
        let (complete, completion) = mpsc::channel(1);
        thread::Builder::new()
            .name("boxtui-terminal".into())
            .spawn(move || {
                let result = write_frames(size_tx, frame_rx);
                let _ = complete.blocking_send(result);
            })
            .context("starting terminal output thread")?;
        Ok(Self {
            frames,
            size,
            completion: Some(completion),
        })
    }

    pub(super) async fn initial_size(&mut self) -> Result<Rect> {
        match self.size.recv().await {
            Some(size) => Ok(size),
            None => self.stopped().await,
        }
    }

    pub(super) async fn stopped<T>(&mut self) -> Result<T> {
        if let Some(completion) = &mut self.completion {
            let result = wait_for_thread(completion).await;
            self.completion = None;
            result?;
        }
        anyhow::bail!("terminal output ended")
    }

    pub async fn finish(self) -> Result<()> {
        drop(self.frames);
        let Some(mut completion) = self.completion else {
            return Ok(());
        };
        match tokio::time::timeout(Duration::from_secs(1), wait_for_thread(&mut completion)).await {
            Ok(result) => result,
            Err(_) => {
                let _ = terminal::disable_raw_mode();
                Ok(())
            }
        }
    }
}

async fn wait_for_thread(completion: &mut mpsc::Receiver<Result<()>>) -> Result<()> {
    completion
        .recv()
        .await
        .context("terminal output thread ended unexpectedly")?
}

fn write_frames(size: mpsc::Sender<Rect>, mut frames: mpsc::Receiver<Vec<u8>>) -> Result<()> {
    if frames.is_closed() {
        return Ok(());
    }
    let mut screen = Screen::enter()?;
    let result = (|| -> Result<()> {
        let (width, height) = terminal::size().context("reading terminal size")?;
        if size.blocking_send(Rect::new(0, 0, width, height)).is_err() {
            return Ok(());
        }
        while let Some(frame) = frames.blocking_recv() {
            if frames.is_closed() {
                break;
            }
            screen
                .stdout
                .write_all(&frame)
                .context("writing terminal frame")?;
            screen.stdout.flush().context("flushing terminal frame")?;
        }
        Ok(())
    })();
    let restoration = screen.restore();
    result.and(restoration)
}

pub(super) fn clipboard_sequence(mut frame: impl Write, selection: &str) -> io::Result<()> {
    use base64::{Engine, engine::general_purpose::STANDARD};

    // OSC 52 sends encoded text through the same differential frame queue as screen output.
    write!(frame, "\x1b]52;c;{}\x07", STANDARD.encode(selection))
}

struct Screen {
    stdout: io::Stdout,
    active: bool,
}

impl Screen {
    fn enter() -> Result<Self> {
        #[cfg(windows)]
        anyhow::ensure!(
            crossterm::ansi_support::supports_ansi(),
            "terminal must support virtual terminal sequences"
        );
        terminal::enable_raw_mode().context("enabling raw terminal mode")?;
        let mut screen = Self {
            stdout: io::stdout(),
            active: true,
        };
        execute!(
            screen.stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )
        .context("entering alternate terminal screen")?;
        Ok(screen)
    }

    fn restore(&mut self) -> Result<()> {
        self.active = false;
        let raw = terminal::disable_raw_mode().context("restoring terminal input mode");
        let screen = execute!(
            self.stdout,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show
        )
        .context("restoring terminal screen and cursor");
        raw.and(screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if self.active {
            let _ = self.restore();
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct FrameBytes(Rc<RefCell<Vec<u8>>>);

impl FrameBytes {
    pub(super) fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.borrow_mut())
    }
}

impl Write for FrameBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine, engine::general_purpose::STANDARD};

    use super::*;

    #[test]
    fn osc_clipboard_contains_only_encoded_selection() {
        let mut frame = Vec::new();
        let text = "日志\n\x1b]52;c;bad\x07";
        clipboard_sequence(&mut frame, text).unwrap();
        let frame = std::str::from_utf8(&frame).unwrap();
        let payload = frame
            .strip_prefix("\x1b]52;c;")
            .unwrap()
            .strip_suffix('\x07')
            .unwrap();
        assert_eq!(STANDARD.decode(payload).unwrap(), text.as_bytes());
        assert!(!payload.contains(['\x1b', '\x07']));
    }
}
