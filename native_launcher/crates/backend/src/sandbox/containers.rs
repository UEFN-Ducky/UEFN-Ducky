//! Containers for a chat's sandbox (S7.1): the agent-facing side of image runs. Turns
//! `sandbox_run(command, image=…)` into a [`vm::run_image`] request and its answer into the
//! usual `output` / `exit_code` reply, and adds `images` / `images_why` to `sandbox_open`
//! and `sandbox_status`. Podman itself is only ever reached through the VM engine.

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::vm::run_image::{self, Outcome, Request, Resolver};
use super::vm::{Engine, OwnerKey};

/// The memory cap of one image run when the caller names none.
// ponytail: fixed half of the VM's 2 GB; the containers budget (S8.26) replaces it once wired.
pub const DEFAULT_MEMORY_MB: u64 = 1024;
const MIN_MEMORY_MB: u64 = 64;

/// `images` and `images_why` for `sandbox_open` / `sandbox_status`. Reads state only.
pub fn add_images(out: &mut Value, engine: Option<&dyn Engine>) {
    let (images, why) = run_image::availability(engine);
    out["images"] = json!(images);
    out["images_why"] = json!(why);
}

/// `sandbox_run` with `image`: blocking, call from `spawn_blocking`. `work` is the chat's
/// own sandbox work folder; `memory_mb` is the cap the budget allows.
pub fn run(conv_id: &str, work: &Path, args: &Map<String, Value>, memory_mb: u64, engine: Option<&dyn Engine>, resolver: &dyn Resolver) -> Value {
    let text = |name: &str| args.get(name).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let (image, command) = (text("image"), args.get("command").and_then(Value::as_str).unwrap_or_default().to_string());
    if command.trim().is_empty() {
        return json!({"ok": false, "error": "Pass the command to run in the image."});
    }
    let timeout_s = args.get("timeout_s").and_then(Value::as_f64).unwrap_or(600.0).clamp(5.0, 3600.0);
    let owner = OwnerKey::new(conv_id, conv_id);
    let req = Request { owner: &owner, image: &image, command: &command, work, memory_mb: memory_mb.max(MIN_MEMORY_MB), timeout: Duration::from_secs_f64(timeout_s) };
    reply(&image, run_image::run(engine, resolver, &req))
}

/// The usual sandbox_run answer.
pub fn reply(image: &str, result: Result<Outcome, String>) -> Value {
    match result {
        Err(error) => json!({"ok": false, "image": image, "error": error}),
        Ok(out) => {
            let mut reply = json!({"ok": out.error.is_none(), "image": image, "image_id": out.image_id, "container": out.container,
                "output": out.output, "exit_code": out.exit_code});
            if let Some(error) = out.error {
                reply["error"] = json!(error);
                reply["hint"] = json!("It timed out, so its container was removed. A first pull counts against timeout_s: pass a longer one.");
            }
            reply
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::vm::run_image::tests::{Recorder, Registry};
    use super::super::vm::{EngineState, FakeEngine};
    use super::*;

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn the_tool_answers_output_and_exit_code() {
        let engine = Recorder::new(EngineState::Ready);
        let out = run("chat-1", Path::new("/s/chat-1/work"), &args(json!({"command": "uname -m", "image": "alpine:latest"})), 512, Some(&engine), &Registry::public());
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["output"], "x86_64\n");
        assert_eq!(out["exit_code"], 0);
        assert!(engine.jobs()[0].args.contains(&"512m".to_string()));
    }

    #[test]
    fn the_cap_has_a_floor_and_the_timeout_is_clamped() {
        let engine = Recorder::new(EngineState::Ready);
        run("c", Path::new("/w"), &args(json!({"command": "ls", "image": "alpine", "timeout_s": 999999})), 0, Some(&engine), &Registry::public());
        let job = &engine.jobs()[0];
        assert!(job.args.contains(&"64m".to_string()));
        assert!(job.timeout <= Duration::from_secs(3600));
    }

    #[test]
    fn errors_and_timeouts_come_back_as_the_usual_reply() {
        let engine = Recorder::new(EngineState::Ready);
        let bad = run("c", Path::new("/w"), &args(json!({"command": "ls", "image": "-it"})), 512, Some(&engine), &Registry::public());
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["error"], "Not an image name: -it");
        let empty = run("c", Path::new("/w"), &args(json!({"image": "alpine"})), 512, Some(&engine), &Registry::public());
        assert_eq!(empty["ok"], false);
        let mut slow = Recorder::new(EngineState::Ready);
        slow.time_out = true;
        let out = run("c", Path::new("/w"), &args(json!({"command": "sleep 9", "image": "alpine"})), 512, Some(&slow), &Registry::public());
        assert_eq!(out["error"], run_image::TIMED_OUT);
        assert!(out["exit_code"].is_null());
        assert_eq!(slow.jobs().last().unwrap().args[..2], ["rm", "-f"]);
    }

    #[test]
    fn open_and_status_say_whether_images_run() {
        let mut out = json!({"ok": true});
        add_images(&mut out, None);
        assert_eq!(out["images"], false);
        assert!(!out["images_why"].as_str().unwrap().is_empty());
        let ready = FakeEngine::ready();
        add_images(&mut out, Some(&ready));
        assert_eq!((out["images"].clone(), out["images_why"].clone()), (json!(true), json!("")));
    }
}
