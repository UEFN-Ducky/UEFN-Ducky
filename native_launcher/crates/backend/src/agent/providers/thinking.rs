//! A model's reasoning out of its streamed deltas (`backend/agent/providers/thinking.py`):
//! a delta's own reasoning field, or `<think>…</think>` inside the visible text.

use serde_json::Value;

const OPEN: &str = "<think>";
const CLOSE: &str = "</think>";

/// A delta's reasoning text (`reasoning`, `reasoning_content` or `thinking`), or "".
pub fn reasoning_from_delta(delta: &Value) -> &str {
    ["reasoning", "reasoning_content", "thinking"]
        .iter()
        .find_map(|key| delta.get(*key).and_then(Value::as_str).filter(|text| !text.is_empty()))
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Text,
    Think,
}

/// Splits a content stream into text and think parts as it arrives; a tail that could be
/// the start of a tag split across chunks waits for the next chunk (`ThinkSplitter`).
#[derive(Default)]
pub struct ThinkSplitter {
    in_think: bool,
    tail: String,
}

/// The longest k < len(marker) where `text` ends with marker[..k].
fn partial_suffix_len(text: &str, marker: &str) -> usize {
    (1..marker.len().min(text.len() + 1)).rev().find(|&k| text.ends_with(&marker[..k])).unwrap_or(0)
}

impl ThinkSplitter {
    fn part(&self) -> Part {
        if self.in_think {
            Part::Think
        } else {
            Part::Text
        }
    }

    pub fn feed(&mut self, chunk: &str) -> Vec<(Part, String)> {
        let mut out = Vec::new();
        if chunk.is_empty() {
            return out;
        }
        self.tail.push_str(chunk);
        loop {
            let marker = if self.in_think { CLOSE } else { OPEN };
            if let Some(at) = self.tail.find(marker) {
                if at > 0 {
                    out.push((self.part(), self.tail[..at].to_string()));
                }
                self.tail.drain(..at + marker.len());
                self.in_think = !self.in_think;
                continue;
            }
            // The markers are ASCII: what is held back starts on a character boundary.
            let keep = self.tail.len() - partial_suffix_len(&self.tail, marker);
            if keep > 0 {
                out.push((self.part(), self.tail[..keep].to_string()));
            }
            self.tail.drain(..keep);
            return out;
        }
    }

    pub fn flush(&mut self) -> Vec<(Part, String)> {
        if self.tail.is_empty() {
            return Vec::new();
        }
        vec![(self.part(), std::mem::take(&mut self.tail))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(chunks: &[&str]) -> Vec<(Part, String)> {
        let mut splitter = ThinkSplitter::default();
        let mut out: Vec<_> = chunks.iter().flat_map(|chunk| splitter.feed(chunk)).collect();
        out.extend(splitter.flush());
        out
    }

    #[test]
    fn tags_split_across_chunks_are_found() {
        let parts = run(&["Hi <th", "ink>plan é", "</thi", "nk>Answer <", "x"]);
        let want = [(Part::Text, "Hi "), (Part::Think, "plan é"), (Part::Text, "Answer "), (Part::Text, "<x")];
        assert_eq!(parts, want.map(|(part, text)| (part, text.to_string())));
        assert_eq!(run(&["<think>never closed"]), vec![(Part::Think, "never closed".to_string())]);
        assert_eq!(run(&["", "plain"]), vec![(Part::Text, "plain".to_string())]);
    }

    #[test]
    fn a_delta_names_its_reasoning() {
        assert_eq!(reasoning_from_delta(&json!({"reasoning": "", "reasoning_content": "why"})), "why");
        assert_eq!(reasoning_from_delta(&json!({"thinking": 3, "content": "x"})), "");
    }
}
