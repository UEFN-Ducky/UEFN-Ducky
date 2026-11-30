//! The line diff (`paths.line_delta`): how many lines a change added and removed.
//!
//! The counts show in the UI, so this is Python's `difflib.SequenceMatcher(None, a, b)`
//! (autojunk on), not another diff: every gap between its matching blocks is a replace,
//! delete or insert, so added = |b| - matched and removed = |a| - matched.

use std::collections::HashMap;

/// Python's `str.splitlines()`: every line break it knows, no empty last line.
pub fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let breaks = matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}');
        if !breaks {
            continue;
        }
        lines.push(&text[start..i]);
        start = i + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
            chars.next();
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// The total size of `SequenceMatcher(None, a, b).get_matching_blocks()`.
fn matched(a: &[u32], b: &[u32], ids: usize) -> usize {
    let (la, lb) = (a.len(), b.len());
    let mut b2j: Vec<Vec<usize>> = vec![Vec::new(); ids];
    for (j, &line) in b.iter().enumerate() {
        b2j[line as usize].push(j);
    }
    // autojunk: in 200+ lines, a line seen more than 1% of the time is only matched by
    // extending a match next to it.
    if lb >= 200 {
        let most = lb / 100 + 1;
        for spots in b2j.iter_mut().filter(|spots| spots.len() > most) {
            spots.clear();
        }
    }
    let (mut j2len, mut next) = (vec![0usize; lb + 1], vec![0usize; lb + 1]);
    let (mut old_touched, mut new_touched): (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
    let mut longest = |alo: usize, ahi: usize, blo: usize, bhi: usize| {
        let (mut besti, mut bestj, mut best) = (alo, blo, 0);
        for i in alo..ahi {
            for &j in &b2j[a[i] as usize] {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                // Slot j + 1 holds the run ending at j.
                let k = j2len[j] + 1;
                next[j + 1] = k;
                new_touched.push(j + 1);
                if k > best {
                    (besti, bestj, best) = (i + 1 - k, j + 1 - k, k);
                }
            }
            for &slot in &old_touched {
                j2len[slot] = 0;
            }
            std::mem::swap(&mut j2len, &mut next);
            std::mem::swap(&mut old_touched, &mut new_touched);
            new_touched.clear();
        }
        for &slot in &old_touched {
            j2len[slot] = 0;
        }
        old_touched.clear();
        while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
            (besti, bestj, best) = (besti - 1, bestj - 1, best + 1);
        }
        while besti + best < ahi && bestj + best < bhi && a[besti + best] == b[bestj + best] {
            best += 1;
        }
        (besti, bestj, best)
    };
    let mut total = 0;
    let mut queue = vec![(0, la, 0, lb)];
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = longest(alo, ahi, blo, bhi);
        if k == 0 {
            continue;
        }
        total += k;
        if alo < i && blo < j {
            queue.push((alo, i, blo, j));
        }
        if i + k < ahi && j + k < bhi {
            queue.push((i + k, ahi, j + k, bhi));
        }
    }
    total
}

/// `line_delta`: (lines added, lines removed) between two texts.
pub fn line_delta(before: &str, after: &str) -> (usize, usize) {
    if before == after {
        return (0, 0);
    }
    let (a, b) = (splitlines(before), splitlines(after));
    let mut ids: HashMap<&str, u32> = HashMap::new();
    let (mut a_ids, mut b_ids) = (Vec::with_capacity(a.len()), Vec::with_capacity(b.len()));
    for (lines, out) in [(&a, &mut a_ids), (&b, &mut b_ids)] {
        for &line in lines {
            let next = ids.len() as u32;
            out.push(*ids.entry(line).or_insert(next));
        }
    }
    let (a, b): (Vec<u32>, Vec<u32>) = (a_ids, b_ids);
    let same = matched(&a, &b, ids.len());
    (b.len() - same, a.len() - same)
}

/// `line_delta` off the async workers: a 40,000-line file takes a while.
pub async fn line_delta_async(before: String, after: String) -> (usize, usize) {
    tokio::task::spawn_blocking(move || line_delta(&before, &after)).await.unwrap_or((0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_as_python_splits_them() {
        assert_eq!(splitlines("a\r\nb\rc\nd"), vec!["a", "b", "c", "d"]);
        assert_eq!(splitlines("a\n"), vec!["a"]);
        assert_eq!(splitlines("a\n\n"), vec!["a", ""]);
        assert_eq!(splitlines(""), Vec::<&str>::new());
        assert_eq!(splitlines("x\u{2028}y\x0cz"), vec!["x", "y", "z"]);
    }

    #[test]
    fn small_changes_count_as_difflib_counts_them() {
        assert_eq!(line_delta("", ""), (0, 0));
        assert_eq!(line_delta("", "a\nb\n"), (2, 0));
        assert_eq!(line_delta("a\nb\n", ""), (0, 2));
        assert_eq!(line_delta("a\nb\nc\n", "a\nB\nc\n"), (1, 1));
        assert_eq!(line_delta("a\nb\nc\n", "a\nc\nb\n"), (1, 1));
        assert_eq!(line_delta("a\r\nb", "a\nb\n"), (0, 0));
    }

    /// `n` distinct lines; every `every`th one changed in the second text.
    fn fixture(n: usize, every: usize) -> (String, String) {
        let before: String = (0..n).map(|i| format!("let value_{i} := {i}\n")).collect();
        let after: String = (0..n).map(|i| if i % every == 0 { format!("let value_{i} := {}\n", i + 1) } else { format!("let value_{i} := {i}\n") }).collect();
        (before, after)
    }

    #[test]
    fn large_and_binary_looking_texts_count_as_difflib_counts_them() {
        let (a, b) = fixture(2_000, 50);
        assert_eq!(line_delta(&a, &b), (40, 40));
        let (a, b) = fixture(40_000, 100);
        assert_eq!(line_delta(&a, &b), (400, 400));
        // NUL and form feed: form feed is a line break to splitlines().
        assert_eq!(line_delta("a\0b\x0cc", "a\0b\x0cd"), (1, 1));
        assert_eq!(line_delta("\u{fffd}\u{fffd}\0", "\u{fffd}\u{fffd}\0"), (0, 0));
    }

    /// Python takes 131 ms on this; the budget is 20 ms in a release build (a debug build
    /// is tens of times slower and shares the CPU with the other tests, so it only guards
    /// against a blow-up).
    #[test]
    fn forty_thousand_lines_diff_in_budget() {
        let (a, b) = fixture(40_000, 100);
        let budget = std::time::Duration::from_millis(if cfg!(debug_assertions) { 3_000 } else { 20 });
        let started = std::time::Instant::now();
        assert_eq!(line_delta(&a, &b), (400, 400));
        assert!(started.elapsed() < budget, "{:?}", started.elapsed());
    }

    #[test]
    fn popular_lines_are_matched_only_next_to_a_match() {
        // 300 lines, a third blank: difflib's autojunk drops the blank line from its index.
        let before: String = (0..300).map(|i| if i % 3 == 0 { "\n".to_string() } else { format!("line {i}\n") }).collect();
        let after = before.replace("line 7\n", "line seven\n");
        assert_eq!(line_delta(&before, &after), (1, 1));
        assert_eq!(line_delta(&before, &before), (0, 0));
    }
}
