//! State shared between the call backend and the window.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Starting,
    Connecting,
    Listening,
    Speaking,
    Reconnecting(String),
    Error(String),
    Ended,
}

/// Screen sharing, independent of the call itself.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ScreenState {
    #[default]
    Off,
    /// Waiting for the person to pick a screen in the desktop's pop-up.
    Asking,
    On,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Who {
    User,
    Assistant,
    Info,
}

#[derive(Debug, Clone)]
pub struct Line {
    pub who: Who,
    pub text: String,
}

const MAX_LINES: usize = 200;

#[derive(Default)]
pub struct Shared {
    status: Mutex<Option<Status>>,
    lines: Mutex<Vec<Line>>,
    pub muted: AtomicBool,
    pub hangup: AtomicBool,
    screen: Mutex<ScreenState>,
    /// Set by the "Share my screen" button; the call picks it up.
    pub reshare: AtomicBool,
    repaint: Mutex<Option<eframe::egui::Context>>,
}

pub type SharedRef = Arc<Shared>;

impl Shared {
    pub fn new() -> SharedRef {
        Arc::new(Self::default())
    }

    pub fn set_repaint_ctx(&self, ctx: eframe::egui::Context) {
        *self.repaint.lock().unwrap() = Some(ctx);
    }

    fn repaint(&self) {
        if let Some(ctx) = self.repaint.lock().unwrap().as_ref() {
            ctx.request_repaint();
        }
    }

    pub fn set_status(&self, s: Status) {
        let mut cur = self.status.lock().unwrap();
        if cur.as_ref() != Some(&s) {
            log::info!("status: {s:?}");
            *cur = Some(s);
            drop(cur);
            self.repaint();
        }
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone().unwrap_or(Status::Starting)
    }

    /// Append streaming transcript text. Consecutive text from the same speaker
    /// is merged into one line.
    pub fn push_text(&self, who: Who, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut lines = self.lines.lock().unwrap();
        match lines.last_mut() {
            Some(last) if last.who == who && who != Who::Info => last.text.push_str(text),
            _ => lines.push(Line {
                who,
                text: text.trim_start().to_string(),
            }),
        }
        let len = lines.len();
        if len > MAX_LINES {
            lines.drain(..len - MAX_LINES);
        }
        drop(lines);
        self.repaint();
    }

    /// Start a new line for the next piece of text (e.g. at turn boundaries).
    pub fn end_turn(&self) {
        let mut lines = self.lines.lock().unwrap();
        if lines.last().is_some_and(|l| l.who != Who::Info && !l.text.is_empty()) {
            lines.push(Line {
                who: Who::Info,
                text: String::new(),
            });
        }
    }

    pub fn info(&self, text: impl Into<String>) {
        let text = text.into();
        log::info!("{text}");
        self.lines.lock().unwrap().push(Line {
            who: Who::Info,
            text,
        });
        self.repaint();
    }

    pub fn lines(&self) -> Vec<Line> {
        self.lines
            .lock()
            .unwrap()
            .iter()
            .filter(|l| !l.text.trim().is_empty())
            .cloned()
            .collect()
    }

    pub fn set_screen(&self, s: ScreenState) {
        let mut cur = self.screen.lock().unwrap();
        if *cur != s {
            log::info!("screen: {s:?}");
            *cur = s;
            drop(cur);
            self.repaint();
        }
    }

    pub fn screen(&self) -> ScreenState {
        *self.screen.lock().unwrap()
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn hung_up(&self) -> bool {
        self.hangup.load(Ordering::Relaxed)
    }
}
