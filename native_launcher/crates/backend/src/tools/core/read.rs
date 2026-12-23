//! `workspace_read_file` (`tools/core/system.py`) and `workspace_read_files`
//! (`tools/core/workspace_code.py`): lines of text files, under the AI ignore rules.
//!
//! `workspace_read_file` notes what an agent run read for the writer's concurrent-edit
//! check (`get_writer().note_read`). A read shows nothing in the editor (Python's only
//! filled the diff cache): an agent's write is shown there with its own before-text
//! (`observers::EditorSync`).

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::{answer, arg_bool, arg_int, arg_str, tool_json, Access};
use crate::files::diff::splitlines;
use crate::files::paths::pyrepr;

/// A read without a range stops here; the rest is a start_line away.
pub const READ_LINE_CAP: i64 = 2000;
/// One read never returns more text than this, whatever the line range.
pub const READ_CHAR_CAP: usize = 200_000;
/// A multi-file read answers inline up to this much text, else it spills.
pub const INLINE_RESULT_CHARS: usize = 30_000;
/// A file above this is never read whole (a 2 GB `.pak` was, then copied twice more): only a
/// line range, streamed ([`big_part`]).
pub const READ_WHOLE_BYTES: u64 = 20 * 1024 * 1024;

/// The file's size when it is over [`READ_WHOLE_BYTES`].
#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn too_big(full: &Path) -> Option<u64> {
    std::fs::metadata(full).ok().map(|m| m.len()).filter(|n| *n > READ_WHOLE_BYTES)
}

/// Lines `start..=end` of a file too big to read whole, read in 1 MB pieces: only the lines
/// asked for are kept (at most [`READ_CHAR_CAP`]), so a huge one-line binary costs no memory.
/// Without a range it says how to read a part.
#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn big_part(full: &Path, size: u64, start: i64, end: i64, numbers: bool) -> Result<Map<String, Value>, String> {
    use std::io::BufRead;
    if start <= 0 && end <= 0 {
        let search = if size <= super::search::NAMED_FILE_BYTES { ", or find the lines with workspace_search" } else { "" };
        return Err(format!(
            "This file is {} MB, too big to read whole. Read part of it with start_line and end_line (for example start_line=1, end_line=200){search}.",
            size / (1024 * 1024)
        ));
    }
    let first = start.max(1);
    let last = if end <= 0 { first + READ_LINE_CAP - 1 } else { end };
    let file = std::fs::File::open(full).map_err(|e| e.to_string())?;
    let mut reader = std::io::BufReader::with_capacity(1 << 20, file);
    let (mut n, mut chosen, mut line, mut kept, mut open, mut cut) = (1i64, Vec::<String>::new(), Vec::<u8>::new(), 0usize, false, false);
    let wanted = |n: i64| n >= first && n <= last;
    loop {
        let chunk = reader.fill_buf().map_err(|e| e.to_string())?;
        if chunk.is_empty() {
            break;
        }
        let used = chunk.len();
        for piece in chunk.split_inclusive(|b| *b == b'\n') {
            let ends = piece.last() == Some(&b'\n');
            open = !ends;
            if wanted(n) && !cut {
                let body = if ends { &piece[..piece.len() - 1] } else { piece };
                let room = READ_CHAR_CAP.saturating_sub(kept + line.len());
                line.extend_from_slice(&body[..body.len().min(room)]);
            }
            if ends {
                if wanted(n) && !cut {
                    let text = String::from_utf8_lossy(&line).trim_end_matches('\r').to_string();
                    kept += text.len() + 1;
                    chosen.push(text);
                    cut = kept >= READ_CHAR_CAP;
                }
                line.clear();
                n += 1;
            }
        }
        reader.consume(used);
    }
    let total = if open { n } else { n - 1 };
    if open && wanted(n) && !cut {
        chosen.push(String::from_utf8_lossy(&line).trim_end_matches('\r').to_string());
    }
    let shown_last = first + chosen.len() as i64 - 1;
    let body = if numbers {
        let width = shown_last.max(1).to_string().len();
        chosen.iter().zip(first..).map(|(l, n)| format!("{n:>width$}| {l}")).collect::<Vec<_>>().join("\n")
    } else {
        chosen.join("\n")
    };
    let mut out = Map::new();
    out.insert("content".into(), json!(body));
    out.insert("total_lines".into(), json!(total));
    out.insert("start_line".into(), json!(first));
    out.insert("end_line".into(), json!(shown_last.max(first - 1)));
    if shown_last < last.min(total) {
        out.insert("more".into(), json!(format!("Lines {}-{} not shown: read them with start_line={}.", shown_last + 1, last.min(total), shown_last + 1)));
    }
    Ok(out)
}

/// `start..=end` of `full` as the result dict: [`read_lines`] of the text, or [`big_part`]
/// for a file too big to read whole. `note` gets the whole text when it was read.
fn file_part(full: &Path, start: i64, end: i64, numbers: bool, note: &dyn Fn(&str)) -> Result<Map<String, Value>, String> {
    if let Some(size) = too_big(full) {
        return big_part(full, size, start, end, numbers);
    }
    let text = read_text(full).map_err(|e| e.to_string())?;
    note(&text);
    Ok(read_lines(&text, start, end, numbers))
}

/// Python's text-mode read: UTF-8 with replacement, universal newlines.
#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
pub fn read_text(full: &Path) -> std::io::Result<String> {
    let raw = std::fs::read(full)?;
    Ok(String::from_utf8_lossy(&raw).replace("\r\n", "\n").replace('\r', "\n"))
}

/// `read_lines`: lines `start_line..=end_line` (1-based) of `text`, as the result dict.
pub fn read_lines(text: &str, start_line: i64, end_line: i64, line_numbers: bool) -> Map<String, Value> {
    let lines = splitlines(text);
    let total = lines.len() as i64;
    let first = (if start_line == 0 { 1 } else { start_line }).max(1);
    let mut last = end_line;
    let mut capped = false;
    if last <= 0 {
        last = total.min(first + READ_LINE_CAP - 1);
        capped = last < total;
    }
    last = last.min(total);
    let chosen: &[&str] = if first <= total && first <= last { &lines[(first - 1) as usize..last as usize] } else { &[] };
    let mut body = if line_numbers {
        let width = (if last == 0 { 1 } else { last }).to_string().len();
        chosen.iter().zip(first..).map(|(line, n)| format!("{n:>width$}| {line}")).collect::<Vec<_>>().join("\n")
    } else if first == 1 && last >= total {
        text.to_string() // the whole file, as read
    } else {
        chosen.join("\n")
    };
    let mut long_line = false;
    if body.len() > READ_CHAR_CAP && body.chars().count() > READ_CHAR_CAP {
        let cut = body.char_indices().nth(READ_CHAR_CAP).map_or(body.len(), |(i, _)| i);
        match body[..cut].rfind('\n').filter(|keep| *keep > 0) {
            Some(keep) => {
                body.truncate(keep);
                last = first + body.matches('\n').count() as i64;
            }
            None => {
                body.truncate(cut);
                last = first;
                long_line = true;
            }
        }
        capped = true;
    }
    let mut out = Map::new();
    out.insert("content".into(), json!(body));
    out.insert("total_lines".into(), json!(total));
    if first > 1 || last < total {
        out.insert("start_line".into(), json!(first));
        out.insert("end_line".into(), json!(last));
    }
    if long_line {
        let rest = if last < total { format!(" Read on with start_line={}.", last + 1) } else { String::new() };
        out.insert("more".into(), json!(format!("Line {last} is longer than 200,000 characters and was cut.{rest}")));
    } else if capped && last < total {
        out.insert("more".into(), json!(format!("Lines {}-{total} not shown: read them with start_line={}.", last + 1, last + 1)));
    }
    out
}

/// `format_read`: a header `path  lines a-b of N`, the lines, then what is not shown.
pub fn format_read(display: &str, part: &Map<String, Value>) -> String {
    let num = |name: &str, default: i64| part.get(name).and_then(Value::as_i64).unwrap_or(default);
    let total = num("total_lines", 0);
    let (first, last) = (num("start_line", 1), num("end_line", total));
    let head = if total == 0 {
        format!("{display}  empty file")
    } else if first > total {
        format!("{display}  no lines: start_line {first} is past the end ({total} lines)")
    } else {
        format!("{display}  lines {first}-{last} of {total}")
    };
    let mut text = format!("{head}\n{}", part.get("content").and_then(Value::as_str).unwrap_or_default());
    if let Some(more) = part.get("more").and_then(Value::as_str).filter(|m| !m.is_empty()) {
        text = format!("{}\n[{more}]", text.trim_end_matches('\n'));
    }
    text
}

/// `_file_arg`: one file path from the two spellings models send.
pub fn file_arg(relative_path: &str, path: &str) -> String {
    let (rel, given) = (relative_path.trim(), path.trim());
    if matches!(rel, "" | "." | "./" | ".\\") || given.is_empty() {
        return if given.is_empty() { rel } else { given }.to_string();
    }
    if Path::new(given).is_absolute() {
        return given.to_string();
    }
    let base = |p: &str| p.rsplit(['/', '\\']).next().unwrap_or_default().to_lowercase();
    if base(rel.trim_end_matches(['\\', '/'])) == base(given) {
        return rel.to_string();
    }
    let sep = if cfg!(windows) { '\\' } else { '/' };
    if rel.ends_with(['/', '\\']) { format!("{rel}{given}") } else { format!("{rel}{sep}{given}") }
}

/// Python's `repr` of a list of names.
fn list_repr(names: &[String]) -> String {
    format!("[{}]", names.iter().map(|n| pyrepr(n)).collect::<Vec<_>>().join(", "))
}

#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn not_a_file(access: &Access, full: &Path) -> String {
    let parent = full.parent().unwrap_or(full);
    let mut hint = "Do not retry this path — use workspace_list_dir to find the real name.".to_string();
    if let Ok(entries) = std::fs::read_dir(parent) {
        let mut names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !access.writer.ignore.denied(&parent.join(n))).collect();
        names.sort();
        let more = if names.len() <= 25 { String::new() } else { format!(" (+{} more)", names.len() - 25) };
        names.truncate(25);
        hint = format!("That path does not exist. Its parent folder contains: {}{more}. Pick a real name from this list or use workspace_list_dir; do not retry the same path.", list_repr(&names));
    }
    format!("Not a file: {}. {hint}", full.to_string_lossy())
}

/// `note(rel, text)` gets each project file read in full (not a chat attachment).
fn read_one(access: &Access, args: &Value, note: &dyn Fn(&str, &str)) -> Result<String, String> {
    let rel_in = file_arg(&arg_str(args, "relative_path"), &arg_str(args, "path"));
    if rel_in.is_empty() {
        return Err("relative_path is required (path= also accepted)".into());
    }
    let (start, end) = (arg_int(args, "start_line")?, arg_int(args, "end_line")?);
    let numbers = arg_bool(args, "line_numbers");
    let json_out = args.get("format").and_then(Value::as_str).unwrap_or("text") == "json";
    let pretty = arg_bool(args, "pretty");
    let shown = |display: &str, full: &Path, part: Map<String, Value>| {
        if !json_out {
            return format_read(display, &part);
        }
        let mut payload = Map::new();
        payload.insert("path".into(), json!(full.to_string_lossy()));
        payload.extend(part);
        tool_json(&Value::Object(payload), pretty)
    };
    if let Some(attached) = access.chat_file(&rel_in)? {
        let display = attached.to_string_lossy().into_owned();
        if !attached.is_file() {
            return Err(format!("Not a file: {display}"));
        }
        let part = file_part(&attached, start, end, numbers, &|_| {})?;
        return Ok(shown(&display, &attached, part));
    }
    let full = access.resolve(&rel_in)?;
    if !full.is_file() {
        return Err(not_a_file(access, &full));
    }
    let rel = rel_in.replace('\\', "/");
    let part = file_part(&full, start, end, numbers, &|text| note(rel.trim(), text))?;
    Ok(shown(&rel, &full, part))
}

pub async fn workspace_read_file(args: Value, identity: Value) -> Value {
    let out = match Access::of(&identity).await {
        Ok(access) => {
            let noting = noting_writer(&access, &identity).await;
            let read = move || {
                let note = |rel: &str, text: &str| {
                    if let Some((writer, ctx)) = &noting {
                        writer.note_read(rel, text, Some(ctx));
                    }
                };
                read_one(&access, &args, &note)
            };
            tokio::task::spawn_blocking(read).await.unwrap_or_else(|e| Err(e.to_string()))
        }
        Err(err) => Err(err),
    };
    answer("workspace_read_file", out)
}

/// The writer with its journal and the run's ctx, for an agent run with the journal on.
async fn noting_writer(access: &Access, identity: &Value) -> Option<(crate::files::writer::Writer, crate::files::writer::Ctx)> {
    use crate::store::pyjson::truthy;
    let (conv_id, run_id) = (arg_str(identity, "conv_id").trim().to_string(), arg_str(identity, "run_id").trim().to_string());
    if run_id.is_empty() || !access.settings.get("changeset_journal_enabled").is_none_or(truthy) {
        return None;
    }
    let store = super::REPOS.store().await.ok()?.clone();
    let mut writer = access.writer.clone();
    writer.journal = Some(crate::files::journal::Ledger::new(store, tokio::runtime::Handle::current()));
    Some((writer, crate::files::writer::Ctx { run_id, ..crate::files::writer::Ctx::agent(&conv_id) }))
}

/// `_require_file`.
pub fn require_file(access: &Access, path: &str) -> Result<PathBuf, String> {
    let full = access.resolve(path)?;
    if !full.is_file() {
        return Err(format!("Not a file: {path}. Find it with workspace_find."));
    }
    Ok(full)
}

fn read_many(access: &Access, args: &Value) -> Result<String, String> {
    let paths: Vec<String> = match args.get("paths") {
        Some(Value::Array(items)) => items.iter().map(crate::store::pyjson::pystr).collect(),
        Some(Value::String(one)) if !one.is_empty() => vec![one.clone()],
        _ => Vec::new(),
    };
    if paths.is_empty() {
        return Err("paths is required: a list of file paths (project-relative or absolute)".into());
    }
    let (start, end) = (arg_int(args, "start_line")?, arg_int(args, "end_line")?);
    let numbers = arg_bool(args, "line_numbers");
    let mut files: Vec<Map<String, Value>> = Vec::new();
    for path in paths.iter().take(20) {
        let mut row = Map::new();
        match require_file(access, path).and_then(|full| file_part(&full, start, end, numbers, &|_| {}).map(|part| (full, part))) {
            Ok((full, part)) => {
                row.insert("path".into(), json!(access.shown(&full)));
                row.extend(part);
            }
            Err(err) => {
                row.insert("path".into(), json!(path));
                row.insert("error".into(), json!(err));
            }
        }
        files.push(row);
    }
    let more = if paths.len() > 20 { format!("Only the first 20 of {} paths were read.", paths.len()) } else { String::new() };
    if args.get("format").and_then(Value::as_str).unwrap_or("text").trim().to_lowercase() == "json" {
        let mut out = Map::new();
        out.insert("files".into(), Value::Array(files.into_iter().map(Value::Object).collect()));
        if !more.is_empty() {
            out.insert("more".into(), json!(more));
        }
        return Ok(tool_json(&Value::Object(out), arg_bool(args, "pretty")));
    }
    let mut blocks: Vec<String> = files
        .iter()
        .map(|f| {
            let path = f["path"].as_str().unwrap_or_default();
            match f.get("error").and_then(Value::as_str) {
                Some(err) => format!("{path}  ERROR: {err}"),
                None => format_read(path, f),
            }
        })
        .collect();
    if !more.is_empty() {
        blocks.push(format!("[{more}]"));
    }
    let text = blocks.iter().map(|b| b.trim_end_matches('\n')).collect::<Vec<_>>().join("\n\n");
    Ok(super::spill::inline_or_spill("workspace_read_files", text, INLINE_RESULT_CHARS))
}

pub async fn workspace_read_files(args: Value, identity: Value) -> Value {
    let out = match Access::of(&identity).await {
        Ok(access) => tokio::task::spawn_blocking(move || read_many(&access, &args)).await.unwrap_or_else(|e| Err(e.to_string())),
        Err(err) => Err(err),
    };
    answer("workspace_read_files", out)
}

#[cfg(test)]
mod tests {
    use super::{file_arg, format_read, read_lines};

    #[test]
    fn a_whole_file_is_its_text_and_a_range_its_lines() {
        let part = read_lines("a\nb\nc\n", 0, 0, false);
        assert_eq!(part["content"], "a\nb\nc\n");
        assert_eq!(part["total_lines"], 3);
        assert!(part.get("start_line").is_none());
        assert_eq!(format_read("x.txt", &part), "x.txt  lines 1-3 of 3\na\nb\nc\n");
        let part = read_lines("a\nb\nc\n", 2, 2, true);
        assert_eq!(part["content"], "2| b");
        assert_eq!((part["start_line"].as_i64(), part["end_line"].as_i64()), (Some(2), Some(2)));
        assert_eq!(format_read("x.txt", &part), "x.txt  lines 2-2 of 3\n2| b");
    }

    #[test]
    fn past_the_end_and_empty_say_so() {
        assert_eq!(format_read("e", &read_lines("", 0, 0, false)), "e  empty file\n");
        assert_eq!(format_read("x", &read_lines("a\n", 5, 0, false)), "x  no lines: start_line 5 is past the end (1 lines)\n");
    }

    #[test]
    fn a_long_file_stops_at_the_line_cap_with_a_note() {
        let text: String = (1..=2005).map(|n| format!("{n}\n")).collect();
        let part = read_lines(&text, 0, 0, false);
        assert_eq!(part["end_line"], 2000);
        assert_eq!(part["more"], "Lines 2001-2005 not shown: read them with start_line=2001.");
        assert!(format_read("f", &part).ends_with("2000\n[Lines 2001-2005 not shown: read them with start_line=2001.]"));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_file_too_big_to_read_whole_gives_a_hint_or_only_its_range() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("ducky-big-read-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.log");
        let mut file = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        let mut n = 0u64;
        while n * 16 <= super::READ_WHOLE_BYTES {
            n += 1;
            write!(file, "line {n:010}\r\n").unwrap(); // 17 bytes a line
        }
        drop(file);
        let size = super::too_big(&path).expect("over the whole-read limit");
        let err = super::file_part(&path, 0, 0, false, &|_| panic!("a whole read")).unwrap_err();
        assert!(err.contains("too big to read whole") && err.contains("start_line"), "{err}");
        let part = super::big_part(&path, size, 3, 4, true).unwrap();
        assert_eq!(part["content"], "3| line 0000000003\n4| line 0000000004");
        assert_eq!((part["start_line"].as_i64(), part["end_line"].as_i64(), part["total_lines"].as_u64()), (Some(3), Some(4), Some(n)));
        // One line bigger than the limit (a binary with no newline): only READ_CHAR_CAP of it is kept.
        let blob = dir.join("blob.pak");
        std::fs::write(&blob, vec![b'x'; super::READ_WHOLE_BYTES as usize + 10]).unwrap();
        let part = super::big_part(&blob, super::READ_WHOLE_BYTES + 10, 1, 1, false).unwrap();
        assert_eq!(part["content"].as_str().unwrap().len(), super::READ_CHAR_CAP);
        assert_eq!(part["total_lines"], 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn one_huge_line_is_cut_inside_it() {
        let text = "x".repeat(super::READ_CHAR_CAP + 10);
        let part = read_lines(&text, 0, 0, false);
        assert_eq!(part["content"].as_str().unwrap().len(), super::READ_CHAR_CAP);
        assert_eq!(part["more"], "Line 1 is longer than 200,000 characters and was cut.");
    }

    #[test]
    fn the_two_path_spellings_name_one_file() {
        assert_eq!(file_arg(".", "src/a.py"), "src/a.py");
        assert_eq!(file_arg("src/a.py", ""), "src/a.py");
        assert_eq!(file_arg("src/a.py", "a.py"), "src/a.py");
        let joined = file_arg("src", "a.py");
        assert!(joined == "src\\a.py" || joined == "src/a.py");
    }
}
