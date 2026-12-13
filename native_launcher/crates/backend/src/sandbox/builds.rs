//! `sandbox_image_build(context, tag, dockerfile="", timeout_s=1800)` (S7.2): the request is
//! checked against the calling chat's sandbox here, then `vm::build` runs `podman build` in
//! Ducky's Linux VM. `podman build` reads the context on the PC, outside the walls, so a
//! context holding a link or junction that leads out of the sandbox is refused by name.
//!
//! Interfaces handed in by their owners: the engine and owner (S6.4), `to_box` (the path
//! the VM sees, `vm::mcp_session::box_path`) and `bases_ok` (S7.18, permitted base images).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use super::paths;
use super::vm::build::{self as vm_build, DEFAULT_TIMEOUT};
use super::vm::{Engine, OwnerKey, MAX_JOB_TIMEOUT};

pub const TOOL: &str = "sandbox_image_build";
pub const MAX_ENTRIES: usize = 50_000;
pub const TOO_BIG: &str = "The build context is too big.";
pub const NO_VM: &str = "Building images needs Ducky's Linux VM, and it isn't set up on this PC.";

/// The Allow card's line.
pub fn allow_card(context: &str) -> String {
    format!("Build a Docker image from {context}")
}

#[derive(Debug, PartialEq)]
pub struct Request {
    pub context: PathBuf,
    pub tag: String,
    pub dockerfile: Option<PathBuf>,
    pub timeout: Duration,
}

/// A path the caller gave: relative to the chat's sandbox folder, and inside it (links resolved).
fn inside(sandbox: &Path, conv_id: &str, given: &str, what: &str) -> Result<PathBuf, String> {
    let path = Path::new(given);
    let path = if path.is_absolute() { path.to_path_buf() } else { sandbox.join(path) };
    if !paths::is_sandbox_path(&path, conv_id) {
        return Err(format!("The {what} '{given}' is outside this chat's sandbox."));
    }
    Ok(path)
}

/// Reads and checks the tool's arguments; nothing runs.
pub fn parse(args: &Value, sandbox: &Path, conv_id: &str) -> Result<Request, String> {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (context, tag, dockerfile) = (text("context"), text("tag"), text("dockerfile"));
    if context.is_empty() {
        return Err("context is required: the folder to build, inside this sandbox.".into());
    }
    if !vm_build::tag_ok(&tag) {
        return Err(format!("'{tag}' is not an image tag: lowercase letters, digits, '.', '_' and '-', then an optional ':version'."));
    }
    let context = inside(sandbox, conv_id, &context, "context")?;
    if !context.is_dir() {
        return Err(format!("The context '{}' is not a folder.", context.display()));
    }
    let dockerfile = if dockerfile.is_empty() {
        None
    } else {
        let file = inside(sandbox, conv_id, &dockerfile, "dockerfile")?;
        if !file.is_file() {
            return Err(format!("The dockerfile '{}' is not a file.", file.display()));
        }
        Some(file)
    };
    let seconds = args.get("timeout_s").and_then(Value::as_f64).unwrap_or(DEFAULT_TIMEOUT.as_secs_f64());
    if !(seconds > 0.0 && seconds <= MAX_JOB_TIMEOUT.as_secs_f64()) {
        return Err(format!("timeout_s must be above 0 and at most {}.", MAX_JOB_TIMEOUT.as_secs()));
    }
    Ok(Request { context, tag, dockerfile, timeout: Duration::from_secs_f64(seconds) })
}

/// Walks the context without following links; a link or junction whose target is outside
/// this chat's sandbox is refused by name. Stops at `MAX_ENTRIES`.
pub fn links_stay_inside(context: &Path, conv_id: &str) -> Result<(), String> {
    walk(context, conv_id, MAX_ENTRIES)
}

fn walk(context: &Path, conv_id: &str, cap: usize) -> Result<(), String> {
    let (mut seen, mut folders) = (0usize, vec![context.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        let entries = std::fs::read_dir(&folder).map_err(|error| format!("Can't read '{}': {error}", folder.display()))?;
        for entry in entries.flatten() {
            seen += 1;
            if seen > cap {
                return Err(TOO_BIG.into());
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            // Rust reports Windows junctions as links too.
            if meta.file_type().is_symlink() {
                // The resolved link, and its written target for one that points nowhere yet.
                let written = std::fs::read_link(&path).map(|target| folder.join(target));
                let leaves = !paths::is_sandbox_path(&path, conv_id) || written.is_ok_and(|target| !paths::is_sandbox_path(&target, conv_id));
                if leaves {
                    let rel = path.strip_prefix(context).unwrap_or(&path);
                    return Err(format!("The build context holds a link that leads out of the sandbox: {}", rel.display()));
                }
            } else if meta.is_dir() {
                folders.push(path);
            }
        }
    }
    Ok(())
}

/// The Dockerfile podman will read: the one given, else the context's Containerfile or Dockerfile.
pub fn dockerfile_text(req: &Request) -> String {
    let candidates = match &req.dockerfile {
        Some(file) => vec![file.clone()],
        None => vec![req.context.join("Containerfile"), req.context.join("Dockerfile")],
    };
    candidates.iter().find_map(|file| std::fs::read_to_string(file).ok()).unwrap_or_default()
}

/// The whole tool: checks, permitted bases (S7.18), then the build. Answers
/// `{image, output, seconds}`.
pub fn image_build(
    engine: Option<&dyn Engine>,
    owner: &OwnerKey,
    conv_id: &str,
    args: &Value,
    to_box: &dyn Fn(&Path) -> Option<String>,
    bases_ok: &dyn Fn(&[String]) -> Result<(), String>,
) -> Result<Value, String> {
    let sandbox = paths::sandbox_dir(conv_id, false)?;
    let req = parse(args, &sandbox, conv_id)?;
    links_stay_inside(&req.context, conv_id)?;
    bases_ok(&vm_build::base_images(&dockerfile_text(&req)))?;
    let engine = engine.ok_or(NO_VM)?;
    let in_vm = |path: &Path| to_box(path).ok_or_else(|| format!("Ducky's Linux VM can't see '{}'.", path.display()));
    let context = in_vm(&req.context)?;
    let dockerfile = req.dockerfile.as_deref().map(in_vm).transpose()?;
    let built = vm_build::build(engine, owner, &req.tag, dockerfile.as_deref(), &context, req.timeout)?;
    Ok(json!({"image": built.image, "output": built.output, "seconds": built.seconds}))
}

#[cfg(test)]
mod tests {
    use super::super::vm::FakeEngine;
    use super::*;
    use std::cell::RefCell;

    /// A sandbox under the real root whose id starts with `b2e65e88`; removed on drop.
    struct Sbx {
        id: String,
        app: PathBuf,
    }

    impl Sbx {
        fn new() -> Self {
            let id = format!("b2e65e88-build-{}", crate::api::uuid4());
            let app = paths::root().join(&id).join("work").join("app");
            std::fs::create_dir_all(&app).unwrap();
            std::fs::write(app.join("Dockerfile"), "FROM alpine:3.20\nCOPY . /app\n").unwrap();
            Self { id, app }
        }
        fn owner(&self) -> OwnerKey {
            OwnerKey::new(self.id.clone(), self.id.clone())
        }
    }

    impl Drop for Sbx {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(paths::root().join(&self.id));
        }
    }

    fn to_box(path: &Path) -> Option<String> {
        Some(path.to_string_lossy().into_owned())
    }

    fn allow_all(_: &[String]) -> Result<(), String> {
        Ok(())
    }

    fn link(link: &Path, target: &Path) {
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(link).arg(target).output().unwrap().status.success());
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    fn unlink(link: &Path) {
        let _ = std::fs::remove_dir(link);
        let _ = std::fs::remove_file(link);
    }

    #[test]
    fn a_built_image_is_named_after_its_chat() {
        let sbx = Sbx::new();
        let fake = FakeEngine::ready();
        let bases = RefCell::new(Vec::new());
        let note = |names: &[String]| {
            bases.borrow_mut().extend_from_slice(names);
            Ok(())
        };
        let got = image_build(Some(&fake), &sbx.owner(), &sbx.id, &json!({"context": "work/app", "tag": "app:dev"}), &to_box, &note).unwrap();
        assert_eq!(got["image"], "ducky-b2e65e88/app:dev");
        let output = got["output"].as_str().unwrap();
        assert!(output.starts_with("build --pull=never -t ducky-b2e65e88/app:dev "), "{output}");
        assert!(got["seconds"].as_f64().is_some());
        assert_eq!(*bases.borrow(), ["alpine:3.20"], "permitted bases are checked before the build");
        assert_eq!(fake.executions(), 1);
        assert_eq!(allow_card("work/app"), "Build a Docker image from work/app");
    }

    #[test]
    fn a_context_outside_the_sandbox_is_refused() {
        let sbx = Sbx::new();
        let other = Sbx::new();
        let fake = FakeEngine::ready();
        for context in [std::env::temp_dir().to_string_lossy().into_owned(), other.app.to_string_lossy().into_owned(), "../../elsewhere".into()] {
            let err = image_build(Some(&fake), &sbx.owner(), &sbx.id, &json!({"context": context, "tag": "app"}), &to_box, &allow_all).unwrap_err();
            assert!(err.contains("outside this chat's sandbox"), "{context}: {err}");
        }
        let outside_file = std::env::temp_dir().join("Dockerfile").to_string_lossy().into_owned();
        let err = image_build(Some(&fake), &sbx.owner(), &sbx.id, &json!({"context": "work/app", "tag": "app", "dockerfile": outside_file}), &to_box, &allow_all).unwrap_err();
        assert!(err.contains("dockerfile"), "{err}");
        assert_eq!(fake.executions(), 0);
    }

    #[test]
    fn a_context_holding_a_link_that_leaves_the_sandbox_is_refused() {
        let sbx = Sbx::new();
        let outside = std::env::temp_dir().join(format!("ducky-build-outside-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&outside).unwrap();
        let nested = sbx.app.join("src");
        std::fs::create_dir_all(&nested).unwrap();
        let out = nested.join("secrets");
        link(&out, &outside);
        // A link that stays inside the sandbox is fine.
        let lib = sbx.app.join("lib");
        std::fs::create_dir_all(sbx.app.parent().unwrap().join("shared")).unwrap();
        link(&lib, &sbx.app.parent().unwrap().join("shared"));

        let err = links_stay_inside(&sbx.app, &sbx.id).unwrap_err();
        assert!(err.contains("leads out of the sandbox") && err.contains("secrets"), "{err}");
        let fake = FakeEngine::ready();
        assert!(image_build(Some(&fake), &sbx.owner(), &sbx.id, &json!({"context": "work/app", "tag": "app"}), &to_box, &allow_all).is_err());
        assert_eq!(fake.executions(), 0);

        unlink(&out);
        assert_eq!(links_stay_inside(&sbx.app, &sbx.id), Ok(()));
        unlink(&lib);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_bad_tag_is_refused() {
        let sbx = Sbx::new();
        let fake = FakeEngine::ready();
        for tag in ["", "App:dev", "--pull=always", "a/b"] {
            let err = image_build(Some(&fake), &sbx.owner(), &sbx.id, &json!({"context": "work/app", "tag": tag}), &to_box, &allow_all).unwrap_err();
            assert!(err.contains("is not an image tag"), "{tag}: {err}");
        }
        assert_eq!(fake.executions(), 0);
    }

    #[test]
    fn a_refused_base_image_or_a_missing_vm_builds_nothing() {
        let sbx = Sbx::new();
        let fake = FakeEngine::ready();
        let args = json!({"context": "work/app", "tag": "app"});
        let refuse = |names: &[String]| Err(format!("{} is not permitted", names.join(", ")));
        assert_eq!(image_build(Some(&fake), &sbx.owner(), &sbx.id, &args, &to_box, &refuse).unwrap_err(), "alpine:3.20 is not permitted");
        assert_eq!(image_build(None, &sbx.owner(), &sbx.id, &args, &to_box, &allow_all).unwrap_err(), NO_VM);
        assert!(parse(&json!({"context": "work/app", "tag": "app", "timeout_s": 0}), &paths::root().join(&sbx.id), &sbx.id).is_err());
        assert_eq!(fake.executions(), 0);
    }

    #[test]
    fn a_context_too_big_is_refused() {
        let sbx = Sbx::new();
        let many = sbx.app.join("many");
        std::fs::create_dir_all(&many).unwrap();
        for i in 0..10 {
            std::fs::write(many.join(i.to_string()), "").unwrap();
        }
        // app holds Dockerfile and many/ (2) plus 10 files: 12 entries.
        assert_eq!(walk(&sbx.app, &sbx.id, 11).unwrap_err(), TOO_BIG);
        assert_eq!(walk(&sbx.app, &sbx.id, 12), Ok(()));
    }
}
