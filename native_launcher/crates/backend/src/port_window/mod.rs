//! The window, its focus windows and their tabs (`panel_api_window.py`, `tab_registry.py`,
//! `focus_windows.py`, `window_view.text_focus`).
//!
//! Rust keeps which window owns a tab ([`tabs`]) and the focus windows' tab groups
//! ([`focus`]). What only the window can do is asked of it with an event
//! ([`crate::launcher_event`]): it draws the focus windows and the Show me on another
//! program's window ([`show_ui`]), shows the file dialogs ([`pick`]) and ends Ducky
//! ([`exit_all`]). There is no other process that owns a window.
//!
//! Open/raise/adopt a focus window are `Reach::Window`: never served over HTTP, only to
//! the launcher's own pages over its pipe.

pub mod caret;
pub mod focus;
pub mod pick;
pub mod tabs;
pub mod views;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use crate::tools::panel::takeover;
use crate::tools::panel::ui as show_ui;

type Fields = Map<String, Value>;

/// `window_text_focus(hwnd)`: that window's thread shows a text caret.
pub async fn window_text_focus(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let hwnd = caret::as_hwnd(args.get("hwnd").unwrap_or(&Value::Null));
    Ok(tokio::task::spawn_blocking(move || caret::text_focus(hwnd)).await.unwrap_or(false).into())
}

/// Settings > General > Exit, and Force close on an update that got stuck: Ducky ends the way
/// the tray's "Exit all" ends it, with the backend's own orderly stop.
pub async fn exit_all(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    crate::launcher_event("exit", json!({}));
    Ok(true.into())
}

/// This area's panel methods.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($module:ident :: $name:ident => $reach:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($module::$name(api, args)), reach: Reach::$reach }),)*])
        };
    }
    table! {
        tabs::claim_tab => Anyone,
        tabs::get_tab_owner => Anyone,
        tabs::focus_tab => Anyone,
        self::window_text_focus => Anyone,
        self::exit_all => Anyone,
        show_ui::window_spotlight_replay => Anyone,
        takeover::screen_glow => Anyone,
        views::list_window_views => Anyone,
        focus::open_focus_window => Window,
        focus::open_focus_window_at_point => Window,
        focus::open_focus_window_group => Window,
        focus::adopt_tab_into_this_focus_window => Window,
        focus::raise_focus_window => Window,
        focus::prepare_focus_window => Window,
        focus::focus_window_ready => Anyone,
        focus::dock_focus_window_beside_main => Anyone,
        focus::list_focus_tab_ids => Anyone,
        focus::notify_focus_tab_active => Anyone,
        focus::report_focus_window_layout => Anyone,
        focus::return_tab_to_main => Anyone,
        focus::close_focus_window => Anyone,
        focus::close_all_focus_windows => Anyone,
        focus::restore_focus_windows => Anyone,
        focus::close_this_window => Anyone,
        focus::is_focus_window => Anyone,
        pick::pick_project_path => Window,
    }
}

/// Parity test route: `POST /__rs/port_window/{what}` ([`tabs::probe`]).
pub fn routes(_api: Arc<Api>) -> Router {
    let probe = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(tabs::probe(&what, &body)) };
    Router::new().route("/__rs/port_window/{what}", post(probe))
}
