//! The window, its focus windows and their tabs (`panel_api_window.py`, `tab_registry.py`,
//! `focus_windows.py`, `window_view.text_focus`).
//!
//! Rust keeps what is only state: which window owns a tab ([`tabs`]), and answers what
//! needs no window object (a window's text caret). Everything that closes, restores or
//! lists a live pywebview window is the desktop shell's: those calls go to the shell over
//! its own `/__panel_api` port ([`shell::forward`]), with the same method name and
//! arguments the page sent.
//!
//! Not here, and staying in the shell: the window's own calls (Python's `REMOTE_DENY`:
//! bounds, move/resize, maximise, minimise, hide, devtools, open/raise/adopt a focus
//! window, the native-chrome flag). They are never served over HTTP (`Reach::Window` is
//! refused by the router), only through pywebview's own bridge, so a Rust copy could never
//! be called. `bind_window` and `bind_tk_root` take the shell's window objects at start-up.

pub mod shell;
pub mod tabs;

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
    };
    let forwarded = shell! {
        window_spotlight_replay => Anyone,
        set_sidebar_only_layout => Anyone,
        get_sidebar_only_saved_bounds => Anyone,
        dock_focus_window_beside_main => Anyone,
        list_focus_tab_ids => Anyone,
        notify_focus_tab_active => Anyone,
        report_focus_window_layout => Anyone,
        return_tab_to_main => Anyone,
        close_focus_window => Anyone,
        close_all_focus_windows => Anyone,
        restore_focus_windows => Anyone,
        close_this_window => Anyone,
        is_focus_window => Anyone,
        list_window_views => Anyone,
        exit_all => Anyone,
    };
    own.into_iter().chain(forwarded).collect()
}

/// Parity test route: `POST /__rs/port_window/{what}` ([`tabs::probe`]).
pub fn routes(_api: Arc<Api>) -> Router {
    let probe = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(tabs::probe(&what, &body)) };
    Router::new().route("/__rs/port_window/{what}", post(probe))
}
