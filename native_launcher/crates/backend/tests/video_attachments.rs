//! A video sent in chat, end to end: staged over HTTP (bigger than axum's 2 MB), saved in the
//! chat's folder, shown again by `load_messages`, and handed to the model by path. One test:
//! it points this process's app data at its own folder.
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use backend::api::{self, Api};
use backend::store;
use base64::Engine;
use serde_json::{json, Map, Value};

const CONV: &str = "video-chat";

fn local() -> HeaderMap {
    HeaderMap::from_iter([(axum::http::header::HOST, "127.0.0.1:4199".parse().unwrap())])
}

async fn call(api: &Arc<Api>, method: &str, args: Value) -> Value {
    let body = Bytes::from(json!({"args": args}).to_string());
    let (_, Json(reply)) = api::router::call(State(Arc::clone(api)), Path(method.to_string()), local(), body).await;
    reply
}

/// A model that keeps each request it is sent and answers "ok".
async fn fake_model() -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&seen);
    let app = Router::new().route(
        "/",
        post(move |body: String| async move {
            kept.lock().unwrap().push(body);
            "{\"type\":\"text\",\"text\":\"ok\"}\n{\"type\":\"done\"}\n"
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, seen)
}

#[tokio::test]
async fn a_sent_video_is_saved_shown_and_reaches_the_ai() {
    let tmp = std::env::temp_dir().join(format!("ducky-video-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    for name in ["LOCALAPPDATA", "XDG_DATA_HOME", "HOME"] {
        std::env::set_var(name, &tmp);
    }
    std::env::set_var("DUCKY_TESTS_ISOLATED_APPDATA", "1");

    // 1. Staged over HTTP: 3 MB of video as base64 is over axum's own 2 MB body cap.
    let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/__panel_api/stage_video_attachment", http.local_addr().unwrap());
    let router = backend::router(tmp.join("http-db"));
    tokio::spawn(async move { axum::serve(http, router).await });
    let video = vec![7u8; 3 * 1024 * 1024];
    let b64 = base64::engine::general_purpose::STANDARD.encode(&video);
    let body = json!({"args": {"name": "clip.mp4", "mime": "video/mp4", "data_base64": b64}}).to_string();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let reply = client.post(&url).header("content-type", "application/json").body(body).send().await.unwrap();
    assert_eq!(reply.status(), reqwest::StatusCode::OK);
    let staged: Value = serde_json::from_slice(&reply.bytes().await.unwrap()).unwrap();
    let staged = &staged["result"];
    assert_eq!(staged["ok"], json!(true), "{staged}");
    assert_eq!(staged["size_bytes"], json!(video.len()), "{staged}");
    let staged_id = staged["staged_id"].as_str().unwrap().to_string();

    // 2. Sent with a picture to a direct-API chat.
    let api = Api::new(Arc::new(store::http::Repos::new(tmp.join("db"))), api::methods());
    let (who, chats) = (api.repos.who().await.unwrap(), api.repos.chats().await.unwrap());
    let doc = json!({"id": CONV, "title": "video", "folder_id": "", "created": 1.0, "updated": 2.0, "model": "m", "provider": "fake"});
    let save = store::chat_messages::Save { project_id: "_no_project".into(), doc: doc.as_object().cloned().unwrap(), messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
    chats.conv_save(who, save).await.unwrap();
    let (model_url, seen) = fake_model().await;
    backend::panel_chats::send::set_fake_provider(&model_url);
    let dot = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nnot-really");
    let attachments = json!([
        {"kind": "video", "name": "clip.mp4", "mime": "video/mp4", "staged_id": staged_id},
        {"kind": "image", "name": "dot.png", "mime": "image/png", "data_base64": dot},
    ]);
    let sent = call(&api, "send_message", json!({"conv_id": CONV, "text": "What happens in it?", "mode": "agent", "model": "m", "attachments": attachments})).await;
    assert!(sent["result"]["run_id"].as_str().is_some_and(|id| !id.is_empty()), "{sent}");
    let idle = call(&api, "wait_for_agent_idle", json!({"conv_id": CONV, "timeout": 30.0})).await;
    assert_eq!(idle["result"], json!(true), "{idle}");

    // Copied into the chat's own attachments folder.
    let folder = backend::files::media::conversations_dir().join(CONV).join("attachments");
    let copied = std::fs::read_dir(&folder).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with("_clip.mp4")).expect("the video in the chat's folder");
    assert_eq!(std::fs::metadata(&copied).unwrap().len(), video.len() as u64, "{}", copied.display());

    // The model got the video by path and the picture as data.
    let request: Value = serde_json::from_str(seen.lock().unwrap().first().expect("the model was asked")).unwrap();
    // The person's message: the live context (role user too) follows it.
    let theirs = |m: &&Value| m["content"].as_str().is_some_and(|text| text.starts_with("What happens in it?"));
    let user = request["messages"].as_array().unwrap().iter().rev().find(theirs).cloned().unwrap_or_else(|| panic!("{request}"));
    let atts = user["attachments"].as_array().unwrap();
    let by_kind = |kind: &str| atts.iter().find(|a| a["kind"] == kind).cloned().unwrap_or_else(|| panic!("no {kind}: {user}"));
    assert_eq!(PathBuf::from(by_kind("video")["file_path"].as_str().unwrap()).file_name(), copied.file_name(), "{user}");
    assert_eq!(by_kind("image")["data_base64"], json!(dot), "{user}");

    // Saved on the user row, shown again with its media link and path.
    let rows = call(&api, "load_messages", json!({"conv_id": CONV})).await;
    let row = rows["result"].as_array().unwrap().iter().find(|r| r["role"] == "user").cloned().expect("the user row");
    let shown = row["attachments"].as_array().unwrap().iter().find(|a| a["kind"] == "video").cloned().unwrap_or_else(|| panic!("{row}"));
    assert!(shown["media_url"].as_str().is_some_and(|u| u.contains("clip.mp4")), "{shown}");
    assert_eq!(PathBuf::from(shown["abs_path"].as_str().unwrap()).file_name(), copied.file_name(), "{shown}");

    // A coding agent gets the video's path in its text.
    let fields = Map::new();
    let again = json!([{"kind": "video", "name": "clip.mp4", "mime": "video/mp4", "staged_id": staged_id}]);
    let room = backend::agent::turn::chat::FileRoom::default();
    let (_, text, _) = backend::agent::turn::chat::person_turn(CONV, "Look", again.as_array().unwrap(), &fields, room, true).await.unwrap();
    assert!(text.contains("Video file:") && text.contains("clip"), "{text}");

    // 3. An expired upload says so, and the turn never starts.
    let events = api.push.poll(0, Duration::ZERO).await.cursor;
    let gone = json!([{"kind": "video", "name": "old.mp4", "mime": "video/mp4", "staged_id": "0123456789abcdef0123456789abcdef.mp4"}]);
    let asked = seen.lock().unwrap().len();
    call(&api, "send_message", json!({"conv_id": CONV, "text": "And this one?", "mode": "agent", "model": "m", "attachments": gone})).await;
    call(&api, "wait_for_agent_idle", json!({"conv_id": CONV, "timeout": 30.0})).await;
    let page = api.push.poll(events, Duration::from_secs(5)).await;
    let error = page.events.iter().find(|e| e["type"] == "error" && e["conv_id"] == CONV).cloned();
    assert!(error.as_ref().is_some_and(|e| e["text"].as_str().unwrap_or_default().contains("expired")), "{:?}", page.events);
    assert_eq!(seen.lock().unwrap().len(), asked, "the model was not asked again");

    backend::panel_chats::send::set_fake_provider("");
    let _ = std::fs::remove_dir_all(&tmp);
}
