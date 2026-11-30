//! The Island menu's UEFN buttons (`window_view.launch_uefn`, `launch_uefn_project`,
//! `close_uefn`, `restart_uefn_project`): the selected island, no wait for the listener.

use std::path::Path;
use std::sync::Arc;

use serde_json::json;

use super::{Fields, Out};
use crate::api::Api;
use crate::panel_rest::editor_tools as editor;

/// `launch_uefn`: the editor hub, no island on its command line.
pub async fn launch_uefn(_api: Arc<Api>, _args: Fields) -> Out {
    if let Some(away) = editor::uefn_on_pc() {
        return Ok(away);
    }
    tokio::task::spawn_blocking(|| {
        let (exe, extra) = editor::editor_launch()?;
        start(editor::launch_argv(&exe, None, &extra));
        Ok(json!({"ok": true, "exe": exe, "path": ""}))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// `launch_uefn_project`: UEFN on the selected island.
pub async fn launch_uefn_project(api: Arc<Api>, _args: Fields) -> Out {
    editor::launch_uefn_project(&api, None).await
}

pub async fn close_uefn(_api: Arc<Api>, _args: Fields) -> Out {
    Ok(editor::close_uefn().await)
}

/// `restart_uefn_project()`: close, then open the selected island; the panel's button does
/// not wait for the listener (the tool's `ducky_restart_uefn` does).
pub async fn restart_uefn_project(api: Arc<Api>, _args: Fields) -> Out {
    if let Some(away) = editor::uefn_on_pc() {
        return Ok(away);
    }
    let closed = editor::close_uefn().await;
    let mut out = editor::launch_uefn_project(&api, None).await?;
    out["killed"] = json!(closed["killed"] == true);
    out["graceful"] = json!(closed["graceful"] == true);
    Ok(out)
}

/// `_start_uefn`: detached, in the exe's folder; under the tests only recorded.
/// ponytail: `editor_tools::start` is private to its module; same ten lines here.
fn start(argv: Vec<String>) -> bool {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() {
        return crate::panel_rest::os::launch(argv, None);
    }
    let Some((exe, rest)) = argv.split_first() else { return false };
    let mut command = std::process::Command::new(exe);
    command.args(rest).current_dir(Path::new(exe).parent().unwrap_or(Path::new(".")));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[allow(clippy::disallowed_methods)] // a spawn that is never waited on
    let started = command.spawn().is_ok();
    started
}
