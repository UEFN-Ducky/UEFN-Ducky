//! Terminal output to the window, paced (`frontend/ui_web/lag/output_pacer.py`): a shown
//! terminal gets its output batched to at most `fps` frames a second; a hidden one only a
//! small status frame a second, and showing it again resets the screen and replays the
//! session's kept history.
//!
//! Pure: the caller passes the clock and sends the frames each call returns, in order.
//! Python's `PacerHub` thread is the caller's timer here ([`Pacer::next_due`]).

use serde_json::{json, Value};

pub const VISIBLE_FPS: f64 = 30.0;
pub const HIDDEN_GAP_SEC: f64 = 1.0;
/// xterm "full reset": the replay that follows redraws the whole history once.
pub const RESET_SEQ: &str = "\x1bc";

/// What to send: terminal output, or a status frame's fields.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Output(String),
    Status(Value),
}

#[derive(Debug)]
pub struct Pacer {
    frame_gap: f64,
    hidden_gap: f64,
    visible: bool,
    buf: String,
    hidden_chars: usize,
    /// Output went by while hidden: replay when shown.
    missed: bool,
    last_frame: f64,
    last_summary: f64,
}

impl Default for Pacer {
    fn default() -> Self {
        Self::new(VISIBLE_FPS, HIDDEN_GAP_SEC)
    }
}

impl Pacer {
    pub fn new(fps: f64, hidden_gap_s: f64) -> Self {
        Pacer { frame_gap: 1.0 / fps, hidden_gap: hidden_gap_s, visible: true, buf: String::new(), hidden_chars: 0, missed: false, last_frame: f64::NEG_INFINITY, last_summary: f64::NEG_INFINITY }
    }

    pub fn visible(&self) -> bool {
        self.visible
    }

    /// New output; sent at once when nothing was sent lately (typing echo stays instant).
    pub fn push(&mut self, text: &str, now: f64) -> Vec<Frame> {
        if text.is_empty() {
            return Vec::new();
        }
        if self.visible {
            self.buf.push_str(text);
        } else {
            self.hidden_chars += text.chars().count();
            self.missed = true;
        }
        match self.next_due() {
            Some(due) if due <= now => self.tick(now),
            _ => Vec::new(),
        }
    }

    /// What is due now.
    pub fn tick(&mut self, now: f64) -> Vec<Frame> {
        let mut out = Vec::new();
        if self.visible && !self.buf.is_empty() && now - self.last_frame >= self.frame_gap {
            out.push(Frame::Output(std::mem::take(&mut self.buf)));
            self.last_frame = now;
        }
        if !self.visible && self.hidden_chars > 0 && now - self.last_summary >= self.hidden_gap {
            out.push(Frame::Status(json!({"hidden_output_chars": self.hidden_chars})));
            self.hidden_chars = 0;
            self.last_summary = now;
        }
        out
    }

    /// Shown or hidden; shown after missed output: the reset and `replay()`.
    pub fn set_visible(&mut self, visible: bool, now: f64, replay: impl FnOnce() -> String) -> Vec<Frame> {
        if visible == self.visible {
            return Vec::new();
        }
        self.visible = visible;
        if !visible {
            if !self.buf.is_empty() {
                // Never sent: the replay brings it back.
                self.missed = true;
                self.buf.clear();
            }
            return Vec::new();
        }
        if !self.missed {
            return Vec::new();
        }
        self.missed = false;
        self.hidden_chars = 0;
        self.last_frame = now;
        vec![Frame::Output(format!("{RESET_SEQ}{}", replay()))]
    }

    /// Buffered output now (before the exit frame), whatever the frame gap.
    pub fn flush(&mut self, now: f64) -> Vec<Frame> {
        self.last_frame = f64::NEG_INFINITY;
        self.tick(now)
    }

    /// A client just attached and got the whole history: nothing buffered is news to it.
    pub fn drop_pending(&mut self) {
        self.buf.clear();
        self.missed = false;
        self.hidden_chars = 0;
    }

    /// When the next frame is due; None when nothing waits.
    pub fn next_due(&self) -> Option<f64> {
        if self.visible && !self.buf.is_empty() {
            return Some(self.last_frame + self.frame_gap);
        }
        if !self.visible && self.hidden_chars > 0 {
            return Some(self.last_summary + self.hidden_gap);
        }
        None
    }
}

fn frame_json(frame: &Frame) -> Value {
    match frame {
        Frame::Output(data) => json!({"output": data}),
        Frame::Status(status) => json!({"status": status}),
    }
}

/// Parity probe: `ops` run on one pacer, each answering `{sent, due}` (`due` null when none
/// or not finite). Ops: `{op: push, text, now}`, `{op: tick, now}`, `{op: visible, value,
/// now}`, `{op: flush, now}`, `{op: drop}`; `replay` is the history a reveal sends.
pub fn probe(body: &Value) -> Value {
    let mut pacer = Pacer::new(body["fps"].as_f64().unwrap_or(VISIBLE_FPS), body["hidden_gap_s"].as_f64().unwrap_or(HIDDEN_GAP_SEC));
    let replay = body["replay"].as_str().unwrap_or_default().to_string();
    let mut out = Vec::new();
    for op in body["ops"].as_array().into_iter().flatten() {
        let now = op["now"].as_f64().unwrap_or_default();
        let sent = match op["op"].as_str().unwrap_or_default() {
            "push" => pacer.push(op["text"].as_str().unwrap_or_default(), now),
            "tick" => pacer.tick(now),
            "visible" => pacer.set_visible(op["value"].as_bool().unwrap_or(true), now, || replay.clone()),
            "flush" => pacer.flush(now),
            "drop" => {
                pacer.drop_pending();
                Vec::new()
            }
            other => return json!({"error": format!("unknown op {other}")}),
        };
        let due = pacer.next_due().filter(|due| due.is_finite());
        out.push(json!({"sent": sent.iter().map(frame_json).collect::<Vec<_>>(), "due": due}));
    }
    Value::Array(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_output_is_a_status_a_second_then_one_replay() {
        let mut pacer = Pacer::default();
        assert!(pacer.set_visible(false, 0.0, String::new).is_empty());
        assert_eq!(pacer.push("abc", 0.0), vec![Frame::Status(json!({"hidden_output_chars": 3}))]);
        assert!(pacer.push("de", 0.5).is_empty());
        assert_eq!(pacer.next_due(), Some(1.0));
        assert_eq!(pacer.tick(1.0), vec![Frame::Status(json!({"hidden_output_chars": 2}))]);
        assert_eq!(pacer.set_visible(true, 1.1, || "abcde".into()), vec![Frame::Output(format!("{RESET_SEQ}abcde"))]);
    }

    #[test]
    fn shown_output_is_batched_and_flush_ignores_the_gap() {
        let mut pacer = Pacer::default();
        assert_eq!(pacer.push("a", 0.0), vec![Frame::Output("a".into())]);
        assert!(pacer.push("b", 0.01).is_empty());
        assert!(pacer.push("c", 0.02).is_empty());
        assert_eq!(pacer.flush(0.02), vec![Frame::Output("bc".into())]);
        pacer.push("d", 0.03);
        pacer.drop_pending();
        assert_eq!(pacer.next_due(), None);
    }
}
