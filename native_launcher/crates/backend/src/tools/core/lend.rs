//! A file tool's full path outside the person's Ducky projects (the last step of
//! `bridge.client.resolve_workspace_path`): the person is asked once whether the chat may
//! use that folder, before the tool runs. "Allow once" lends it for two minutes, "Always
//! allow this folder" for every ducky, and "Allow everything" needs no card. A folder Ducky
//! never lends (system, app data, hidden, the whole user folder) is answered at once.
//!
//! [`Access`](super::Access) holds the folders a chat may use, so search, find, read and
//! write agree on them; a relative path never leaves its project and costs nothing here.

use std::path::Path;

use serde_json::Value;

use super::Access;
use crate::files::writer::{outside_refusal, OUTSIDE};
use crate::store::pyjson::pystr;

/// The arguments of the file tools that name a file or folder.
const PATH_ARGS: [&str; 5] = ["path", "relative_path", "paths", "source", "destination"];

/// The tools whose paths go through [`Access`].
pub fn is_file_tool(name: &str) -> bool {
    name.starts_with("workspace_") || name.starts_with("code_") || name == "view_image"
}

fn is_full(path: &str) -> bool {
    let p = path.trim();
    !p.is_empty() && (Path::new(p).is_absolute() || (p.len() > 2 && p.as_bytes()[1] == b':'))
}

/// The full paths a call names, once each.
pub fn named_paths(args: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in PATH_ARGS {
        let named: Vec<String> = match &args[key] {
            Value::String(one) => vec![one.clone()],
            Value::Array(many) => many.iter().filter(|item| item.is_string()).map(pystr).collect(),
            _ => Vec::new(),
        };
        for path in named.iter().map(|path| path.trim()).filter(|path| is_full(path)) {
            if !out.iter().any(|seen| seen == path) {
                out.push(path.to_string());
            }
        }
    }
    out
}

/// Whether a call has to be looked at before it runs: a file tool that names a full path.
pub fn asks(name: &str, args: &Value) -> bool {
    is_file_tool(name) && !named_paths(args).is_empty()
}

/// `path` is in no folder the caller may use, by the rule the tools refuse it with. A chat's
/// own attachments and Ducky's own pictures are opened where they are.
fn is_outside(access: &Access, tool: &str, path: &str) -> bool {
    if !matches!(access.chat_file(path), Ok(None)) {
        return false;
    }
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if tool == "view_image" && crate::tools_window::view_image::is_own_picture(path, &access.conv_id) {
        return false;
    }
    let _ = tool;
    access.resolve(path).is_err_and(|refusal| refusal.starts_with(OUTSIDE))
}

/// Before a file tool runs: each full path it names is in a folder its chat may use, or the
/// person is asked to lend that folder. Err: what the agent hears instead of the tool's answer.
pub async fn before(name: &str, args: &Value, identity: &Value) -> Result<(), String> {
    let access = Access::of(identity).await?;
    let (named, tool) = (named_paths(args), name.to_string());
    let look = move || {
        let outside: Vec<String> = named.into_iter().filter(|path| is_outside(&access, &tool, path)).collect();
        (outside, access.writer.reach())
    };
    let (outside, reach) = tokio::task::spawn_blocking(look).await.map_err(|stopped| stopped.to_string())?;
    for path in outside {
        let answer = crate::tools::panel::ask::lend_outside_folder(identity, &path);
        if let Err(why) = crate::bridge::stuck_watch::while_the_person_decides(answer).await {
            return Err(outside_refusal(&path, &why, &reach));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_a_file_tool_naming_a_full_path_is_looked_at() {
        let (full, other) = if cfg!(windows) { ("D:\\Work\\Repo\\a.py", "D:/Work/b.py") } else { ("/srv/work/a.py", "/srv/b.py") };
        assert!(asks("workspace_read_file", &json!({"path": full})));
        assert!(asks("workspace_move_file", &json!({"source": "Verse/a.verse", "destination": full})));
        assert!(asks("view_image", &json!({"path": full})) && asks("code_list_errors", &json!({"path": full})));
        // A path inside the project is relative: nothing to ask, and nothing is read for it.
        assert!(!asks("workspace_read_file", &json!({"relative_path": "Verse/a.verse", "path": ""})));
        assert!(!asks("workspace_write_file", &json!({"relative_path": "notes.txt", "content": full})), "a file's text is no path");
        // Other tools take a folder for their own reasons (picking a project, a terminal).
        assert!(!asks("ducky_set_project", &json!({"path": full})) && !asks("ducky_terminal_open", &json!({"cwd": full})));
        let many = json!({"paths": [full, "rel/c.py", other, full, 7], "path": other});
        assert_eq!(named_paths(&many), vec![other.to_string(), full.to_string()]);
        assert!(named_paths(&json!({"path": 3, "paths": "x"})).is_empty());
    }

    #[test]
    fn the_refusal_names_the_path_the_reason_and_what_the_tools_reach() {
        let said = outside_refusal("D:\\Work\\a.py", "The person said no to D:\\Work. Don't retry it; ask them what to do instead.", "C:\\Islands\\One; C:\\Islands\\Two");
        assert!(said.starts_with(OUTSIDE));
        assert_eq!(
            said,
            "Path is outside allowed workspace folders: 'D:\\\\Work\\\\a.py'. The person said no to D:\\Work. Don't retry it; ask them what to do instead. \
             Ducky's file tools reach: C:\\Islands\\One; C:\\Islands\\Two. Do not retry this path in any spelling."
        );
        // The failed-call count files a person's no as a rule, and any other answer under the
        // folder reason, as it did the old words.
        let kind = |why: &str| crate::api::usage_events::no_kind(&format!("Error executing tool workspace_read_file: {}", outside_refusal("D:\\Work\\a.py", why, "C:\\Islands\\One")));
        assert_eq!(kind("The person said no to D:\\Work. Don't retry it; ask them what to do instead."), "rule");
        assert_eq!(kind("Tell the person their folder is outside their Ducky projects."), "folder");
        assert_eq!(kind("Ducky never opens system, app-data, hidden or whole-user folders."), "folder");
    }
}
