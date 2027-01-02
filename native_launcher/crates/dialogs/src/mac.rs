//! macOS: the system's own pickers through `osascript` (`choose file`, `choose folder`,
//! `choose file name`), with no Cocoa bindings to ship. The starting folder, the file name and
//! the file types go in as the script's arguments, never as script text, so no quote in a
//! folder name can change what runs. `activate` brings the picker in front of Ducky.
//!
//! Blocking: it waits for the person. Run it off any window's thread.

use std::process::{Command, Stdio};

use crate::{DialogKind, DialogRequest};

/// AppleScript's "User canceled." error number.
const CANCELLED: &str = "(-128)";

/// The extensions the open box allows; empty when any file goes (`*.*`, `*`, or no filter).
pub fn file_types(req: &DialogRequest) -> Vec<String> {
    let mut types = Vec::new();
    for spec in req.filters.iter().flat_map(|f| f.spec.split(';')) {
        let spec = spec.trim();
        match spec.strip_prefix("*.") {
            Some(ext) if !ext.is_empty() && ext != "*" && !ext.contains('.') => {
                if !types.iter().any(|t: &String| t.eq_ignore_ascii_case(ext)) {
                    types.push(ext.to_string());
                }
            }
            _ => return Vec::new(),
        }
    }
    types
}

/// The script, one `-e` line each. Its words never come from the request: only which
/// clauses it has depends on it.
pub fn script(req: &DialogRequest) -> Vec<&'static str> {
    let at = !req.directory.is_empty();
    let mut lines = vec!["on run argv", "activate"];
    match req.kind {
        DialogKind::Open => {
            let typed = !file_types(req).is_empty();
            lines.push(match (at, typed, req.allow_multiple) {
                (false, false, false) => "set picked to choose file",
                (false, false, true) => "set picked to choose file with multiple selections allowed",
                (false, true, false) => "set picked to choose file of type (items 2 thru -1 of argv)",
                (false, true, true) => "set picked to choose file of type (items 2 thru -1 of argv) with multiple selections allowed",
                (true, false, false) => "set picked to choose file default location (POSIX file (item 1 of argv))",
                (true, false, true) => "set picked to choose file default location (POSIX file (item 1 of argv)) with multiple selections allowed",
                (true, true, false) => "set picked to choose file default location (POSIX file (item 1 of argv)) of type (items 2 thru -1 of argv)",
                (true, true, true) => "set picked to choose file default location (POSIX file (item 1 of argv)) of type (items 2 thru -1 of argv) with multiple selections allowed",
            });
        }
        DialogKind::Folder => lines.push(if at { "set picked to choose folder default location (POSIX file (item 1 of argv))" } else { "set picked to choose folder" }),
        DialogKind::Save => lines.push(match (at, !req.save_filename.is_empty()) {
            (false, false) => "set picked to choose file name",
            (false, true) => "set picked to choose file name default name (item 2 of argv)",
            (true, false) => "set picked to choose file name default location (POSIX file (item 1 of argv))",
            (true, true) => "set picked to choose file name default location (POSIX file (item 1 of argv)) default name (item 2 of argv)",
        }),
    }
    lines.extend([
        "if class of picked is not list then set picked to {picked}",
        "set out to {}",
        "repeat with p in picked",
        "set end of out to POSIX path of p",
        "end repeat",
        "set AppleScript's text item delimiters to linefeed",
        "return out as text",
        "end run",
    ]);
    lines
}

/// `osascript`'s arguments: the script, then argv (the folder first, always, so the
/// script's item numbers never move; then the file name or the types).
pub fn osascript_args(req: &DialogRequest) -> Vec<String> {
    let mut args = Vec::new();
    for line in script(req) {
        args.push("-e".to_string());
        args.push(line.to_string());
    }
    args.push(req.directory.clone());
    match req.kind {
        DialogKind::Open => args.extend(file_types(req)),
        DialogKind::Save => args.push(req.save_filename.clone()),
        DialogKind::Folder => {}
    }
    args
}

/// The picked paths from osascript's answer, one per line; `Ok(None)` when the person
/// cancelled.
pub fn parse_answer(kind: DialogKind, success: bool, stdout: &str, stderr: &str) -> Result<Option<Vec<String>>, String> {
    if !success {
        return if stderr.contains(CANCELLED) { Ok(None) } else { Err(format!("osascript: {}", stderr.trim())) };
    }
    let paths: Vec<String> = stdout
        .lines()
        .filter(|line| !line.is_empty())
        // A folder's POSIX path ends in `/`; the project path never does.
        .map(|line| if kind == DialogKind::Folder && line.len() > 1 { line.trim_end_matches('/') } else { line })
        .map(String::from)
        .collect();
    Ok(Some(paths).filter(|paths| !paths.is_empty()))
}

pub fn show(req: &DialogRequest) -> Result<Option<Vec<String>>, String> {
    let out = Command::new("osascript").args(osascript_args(req)).stdin(Stdio::null()).output().map_err(|e| format!("osascript: {e}"))?;
    parse_answer(req.kind, out.status.success(), &String::from_utf8_lossy(&out.stdout), &String::from_utf8_lossy(&out.stderr))
}

/// A message box's `osascript` arguments: the text, then the title, as argv. `ask`: Yes and No.
pub fn message_args(title: &str, text: &str, ask: bool) -> Vec<String> {
    let show = if ask {
        "display dialog (item 1 of argv) with title (item 2 of argv) buttons {\"No\", \"Yes\"} default button 2"
    } else {
        "display dialog (item 1 of argv) with title (item 2 of argv) buttons {\"OK\"} default button 1"
    };
    ["-e", "on run argv", "-e", "activate", "-e", show, "-e", "end run", text, title].map(String::from).to_vec()
}

/// Show `text` and wait for the person; true when they chose Yes.
pub fn message(title: &str, text: &str, ask: bool) -> bool {
    let out = Command::new("osascript").args(message_args(title, text, ask)).stdin(Stdio::null()).output();
    out.is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("button returned:Yes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_message_goes_in_as_arguments_never_as_script() {
        let args = message_args("UEFN Ducky", "it's \"gone\"", false);
        assert_eq!(args[8..], ["it's \"gone\"", "UEFN Ducky"]);
        assert!(args[..8].iter().all(|word| !word.contains("gone")) && !args[5].contains("Yes"));
        assert!(message_args("t", "q", true)[5].contains("\"Yes\""));
    }

    const FOLDER: &str = "/Users/me/Projects/Café \"Q\" it's";

    fn request(args: serde_json::Value) -> DialogRequest {
        DialogRequest::from_args(&args).unwrap()
    }

    /// The argv osascript gets after its script.
    fn argv(req: &DialogRequest) -> Vec<String> {
        let args = osascript_args(req);
        let lines = script(req).len();
        assert!(args[..lines * 2].chunks(2).all(|pair| pair[0] == "-e"));
        args[lines * 2..].to_vec()
    }

    #[test]
    fn open_passes_the_folder_and_types_as_arguments() {
        let req = request(json!([10, FOLDER, true, null, ["Audio (*.mp3;*.WAV)", "Music (*.mp3)"]]));
        assert_eq!(argv(&req), [FOLDER, "mp3", "WAV"]);
        assert!(script(&req).contains(&"set picked to choose file default location (POSIX file (item 1 of argv)) of type (items 2 thru -1 of argv) with multiple selections allowed"));
        // Any file goes: no type clause, no types.
        let any = request(json!([10, "", false, null, ["All files (*.*)"]]));
        assert_eq!(argv(&any), [""]);
        assert!(script(&any).contains(&"set picked to choose file"));
    }

    #[test]
    fn folder_and_save_pass_their_words_as_arguments() {
        let folder = request(json!([20, FOLDER]));
        assert_eq!(argv(&folder), [FOLDER]);
        assert!(script(&folder).contains(&"set picked to choose folder default location (POSIX file (item 1 of argv))"));
        let save = request(json!({"dialog_type": 30, "directory": FOLDER, "save_filename": "Résumé \"final\".txt"}));
        assert_eq!(argv(&save), [FOLDER, "Résumé \"final\".txt"]);
        assert!(script(&save).contains(&"set picked to choose file name default location (POSIX file (item 1 of argv)) default name (item 2 of argv)"));
        let bare = request(json!([30]));
        assert_eq!(argv(&bare), ["", ""]);
        assert!(script(&bare).contains(&"set picked to choose file name"));
    }

    #[test]
    fn the_script_never_holds_the_persons_words() {
        let req = request(json!([30, FOLDER, false, "a\" & do shell script \"x"]));
        assert!(script(&req).iter().all(|line| !line.contains("Café") && !line.contains("shell")));
        assert_eq!(script(&req).first(), Some(&"on run argv"));
        assert!(script(&req).contains(&"activate"), "the picker comes in front");
    }

    #[test]
    fn two_lines_give_two_paths_and_cancel_gives_nothing() {
        let picked = parse_answer(DialogKind::Open, true, "/Users/me/a.mp3\n/Users/me/Café b.wav\n", "").unwrap();
        assert_eq!(picked, Some(vec!["/Users/me/a.mp3".to_string(), "/Users/me/Café b.wav".to_string()]));
        assert_eq!(parse_answer(DialogKind::Folder, true, "/Users/me/Projects/\n", "").unwrap(), Some(vec!["/Users/me/Projects".to_string()]));
        assert_eq!(parse_answer(DialogKind::Folder, true, "/\n", "").unwrap(), Some(vec!["/".to_string()]));
        assert_eq!(parse_answer(DialogKind::Open, false, "", "0:52: execution error: User canceled. (-128)\n").unwrap(), None);
        assert_eq!(parse_answer(DialogKind::Open, true, "\n", "").unwrap(), None);
        assert!(parse_answer(DialogKind::Save, false, "", "execution error: Not allowed (-1743)").is_err());
    }
}
