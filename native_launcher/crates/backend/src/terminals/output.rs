//! A terminal's output: the kept history (a capped ring), bytes decoded without ever
//! failing, and what an agent reads of it (`session.py`'s `_keep_output`,
//! `read_output_tail`, `plain_terminal_text`, `agent_command_output`).

use std::collections::VecDeque;
use std::sync::LazyLock;

use regex::Regex;

/// Output kept to redraw a terminal: the last ~512 K characters, in chunks merged up to 8 K
/// so a stream of tiny writes can't push the history out.
pub const RING_CHARS: usize = 512 * 1024;
const CHUNK_CHARS: usize = 8 * 1024;
const AGENT_OUTPUT_CHARS: usize = 8000;

/// Taskbar progress codes (OSC 9;4): never shown, kept out of the history.
static PROGRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\]9;4;[0-9;]*(?:\x07|\x1b\\)").expect("progress"));
/// Sequences that ask the terminal to reply: replayed, xterm.js would answer them again.
static QUERY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[?>=]?[0-9;]*[cn]|\x1b\[(?:1[4689]|2[01])(?:;[0-9;]*)?t").expect("query"));
static ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]").expect("escape"));
/// Both markers carry the run's tag; Windows exit codes can be negative.
pub static DONE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"__DUCKY_DONE_([0-9a-f]+)__(-?\d+)__").expect("done"));
static BEGIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"__DUCKY_BEGIN_([0-9a-f]+)__").expect("begin"));

/// The last `n` characters of `text`.
pub fn tail_chars(text: &str, n: usize) -> &str {
    match text.char_indices().rev().nth(n.saturating_sub(1)) {
        Some((at, _)) if n > 0 => &text[at..],
        _ if n == 0 => "",
        _ => text,
    }
}

/// UTF-8 decoded as it arrives: a character split across two reads is whole again, and
/// bytes that are no UTF-8 at all become U+FFFD (Python's `errors="replace"`).
#[derive(Default)]
pub struct Decoder {
    pending: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        let mut rest: &[u8] = &self.pending;
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    out.push_str(text);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (good, after) = rest.split_at(error.valid_up_to());
                    out.push_str(std::str::from_utf8(good).unwrap_or_default());
                    match error.error_len() {
                        Some(bad) => {
                            out.push('\u{FFFD}');
                            rest = &after[bad..];
                        }
                        None => {
                            rest = after; // the start of a character the next read ends
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        out
    }
}

/// The kept history.
#[derive(Default)]
pub struct Ring {
    chunks: VecDeque<(String, usize)>,
    chars: usize,
}

impl Ring {
    pub fn keep(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let count = text.chars().count();
        match self.chunks.back_mut() {
            Some((last, n)) if *n + count <= CHUNK_CHARS => {
                // A progress code split across two reads is whole again once merged.
                let mut merged = format!("{last}{text}");
                if merged.contains("\x1b]9;4;") {
                    merged = PROGRESS.replace_all(&merged, "").into_owned();
                }
                let now = merged.chars().count();
                self.chars = self.chars + now - *n;
                *last = merged;
                *n = now;
            }
            _ => {
                self.chunks.push_back((text.to_string(), count));
                self.chars += count;
            }
        }
        while self.chars > RING_CHARS && self.chunks.len() > 1 {
            if let Some((_, n)) = self.chunks.pop_front() {
                self.chars -= n;
            }
        }
    }

    /// The history without replies-asking or progress codes, its last `max_chars`.
    pub fn tail(&self, max_chars: usize) -> String {
        let text: String = self.chunks.iter().map(|(chunk, _)| chunk.as_str()).collect();
        let text = PROGRESS.replace_all(&QUERY.replace_all(&text, ""), "").into_owned();
        tail_chars(&text, max_chars).to_string()
    }

    pub fn chars(&self) -> usize {
        self.chars
    }
}

/// Terminal bytes as an agent reads them: no escape codes, redraws resolved.
pub fn plain_terminal_text(raw: &str) -> String {
    let text = ESCAPE.replace_all(raw, "").replace("\r\n", "\n");
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| {
            let shown = if line.contains('\r') { line.split('\r').rev().find(|part| !part.is_empty()).unwrap_or("") } else { line };
            let kept: String = shown.chars().filter(|c| *c == '\t' || *c >= ' ').collect();
            kept.trim_end().to_string()
        })
        .collect();
    lines.join("\n")
}

/// The command's own output between its begin and done markers (the run `tag`'s, else the
/// latest run's), else the plain tail.
pub fn agent_command_output(raw: &str, tag: &str) -> String {
    let mut text = plain_terminal_text(raw);
    let begin = BEGIN.captures_iter(&text).filter(|m| tag.is_empty() || &m[1] == tag).last().map(|m| (m.get(0).map_or(0, |all| all.end()), m[1].to_string()));
    let done_at = if let Some((end, begin_tag)) = begin {
        text = text[end..].to_string();
        DONE.captures_iter(&text).find(|m| m[1] == begin_tag).and_then(|m| m.get(0)).map(|all| all.start())
    } else {
        DONE.find_iter(&text).last().map(|m| m.start())
    };
    if let Some(at) = done_at {
        text.truncate(at);
    }
    tail_chars(text.trim_matches('\n'), AGENT_OUTPUT_CHARS).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_that_are_no_utf8_never_fail_and_a_split_character_is_whole() {
        let mut decoder = Decoder::default();
        let e_acute = "é".as_bytes();
        assert_eq!(decoder.push(&[b'a', e_acute[0]]), "a");
        assert_eq!(decoder.push(&[e_acute[1], 0xff, b'b']), "é\u{FFFD}b");
        assert_eq!(decoder.push(&[0xf0, 0x9f]), "");
        assert_eq!(decoder.push(&[0x98, 0x80]), "😀");
    }

    #[test]
    fn the_history_stays_under_its_cap_however_much_is_printed() {
        let mut ring = Ring::default();
        let line = "x".repeat(1000) + "\n";
        for _ in 0..20_000 {
            ring.keep(&line); // 20 MB printed, 40 times the cap
        }
        assert!(ring.chars() <= RING_CHARS && ring.chars() > RING_CHARS - 2 * CHUNK_CHARS, "{}", ring.chars());
        assert_eq!(ring.tail(5), "xxxx\n");
        let mut ring = Ring::default();
        ring.keep("a\x1b]9;4;1");
        ring.keep(";50\x07b\x1b[6n");
        assert_eq!(ring.tail(100), "ab");
    }

    #[test]
    fn an_agent_reads_only_its_runs_output() {
        let raw = "$ printf ...\r\n__DUCKY_BEGIN_ab12__\r\n\x1b[32mok\x1b[0m\r\nprogress 10%\rprogress 99%\r\n__DUCKY_DONE_ab12__0__\r\n$ ";
        assert_eq!(agent_command_output(raw, "ab12"), "ok\nprogress 99%");
        assert_eq!(agent_command_output(raw, ""), "ok\nprogress 99%");
        // A timed-out run has no done marker; another run's never ends it.
        let late = "__DUCKY_BEGIN_aa__\nfirst\n__DUCKY_DONE_bb__1__\nmore";
        assert_eq!(agent_command_output(late, "aa"), "first\n__DUCKY_DONE_bb__1__\nmore");
        assert_eq!(agent_command_output("plain\n__DUCKY_DONE_cc__-1__\n", "zz"), "plain");
        assert_eq!(plain_terminal_text("a\tb  \r\nc\x07d"), "a\tb\ncd");
        assert_eq!(tail_chars("héllo", 4), "éllo");
        assert_eq!(tail_chars("hi", 9), "hi");
        assert_eq!(tail_chars("hi", 0), "");
    }
}
