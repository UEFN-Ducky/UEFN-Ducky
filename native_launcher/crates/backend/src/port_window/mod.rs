//! The window, its focus windows and their tabs (`panel_api_window.py`, `tab_registry.py`,
//! `focus_windows.py`, `window_view.text_focus`).
//!
//! Rust keeps which window owns a tab ([`tabs`]) and the focus windows' tab groups
//! ([`focus`]: the launcher draws them on its events), and answers what needs no window
//! object (a window's text caret). The rest that lists or lays out a live pywebview window
//! is the desktop shell's: those calls go to it over its own `/__panel_api` port
//! ([`shell::forward`]), with the same method name and arguments the page sent.
//!
//! Open/raise/adopt a focus window are `Reach::Window`: never served over HTTP, only to
//! the launcher's own pages over its pipe.

pub mod focus;
pub mod pick;
pub mod shell;
pub mod tabs;
pub mod views;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Map, Value};

use crate::api::{Api, Method, Reach};

type Fields = Map<String, Value>;

/// `window_text_focus(hwnd)`: that window's thread shows a text caret.
pub async fn window_text_focus(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let hwnd = shell::as_hwnd(args.get("hwnd").unwrap_or(&Value::Null));
    Ok(tokio::task::spawn_blocking(move || shell::text_focus(hwnd)).await.unwrap_or(false).into())
}

/// This area's panel methods.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($module:ident :: $name:ident => $reach:ident,)*) => {
            [$((stringify!($name), Method { run: |api, args| Box::pin($module::$name(api, args)), reach: Reach::$reach }),)*]
        };
    }
    // The shell's: the call goes on to it as the page made it.
    macro_rules! shell {
        ($($name:ident => $reach:ident,)*) => {
            [$((stringify!($name), Method { run: |_api, args| Box::pin(shell::forward(stringify!($name), args)), reach: Reach::$reach }),)*]
        };
    }
    let own = table! {
        tabs::claim_tab => Anyone,
        tabs::get_tab_owner => Anyone,
        tabs::focus_tab => Anyone,
        self::window_text_focus => Anyone,
        views::list_window_views => Anyone,
        focus::open_focus_window => Window,
        focus::open_focus_window_at_point => Window,
        focus::open_focus_window_group => Window,
        focus::adopt_tab_into_this_focus_window => Window,
        focus::raise_focus_window => Window,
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
    };
    let forwarded = shell! {
        window_spotlight_replay => Anyone,
        set_sidebar_only_layout => Anyone,
        get_sidebar_only_saved_bounds => Anyone,
        exit_all => Anyone,
    };
    own.into_iter().chain(forwarded).collect()
}

/// Parity test route: `POST /__rs/port_window/{what}` ([`tabs::probe`]).
pub fn routes(_api: Arc<Api>) -> Router {
    let probe = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(tabs::probe(&what, &body)) };
    Router::new().route("/__rs/port_window/{what}", post(probe))
}
