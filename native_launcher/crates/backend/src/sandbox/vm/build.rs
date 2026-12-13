//! Image builds in Ducky's Linux VM (S7.2): `podman build` runs through the engine, never
//! from walled code. Every image is named after its chat (`ducky-<short>/<tag>`), so one
//! chat never sees, runs or overwrites another chat's image.
//!
//! Dockerfile `RUN` steps run in Podman's build containers: Podman walls them, not Ducky's
//! rules (a listed limit). The context is read outside the walls, which is why
//! `sandbox::builds` refuses a context holding a link that leaves the sandbox.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;

use super::{Engine, JobSpec, OperationKey, OwnerKey};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1800);
/// The answer keeps the end of the build's output, where the error is.
pub const OUTPUT_CHARS: usize = 4000;
/// Chat id characters an image name keeps (matches `resources::Owner::short`).
const SHORT: usize = 8;

static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,62}(:[A-Za-z0-9._-]{1,62})?$").expect("tag"));

pub fn tag_ok(tag: &str) -> bool {
    TAG.is_match(tag)
}

/// The chat's part of an image name: the first characters of its id, lowercase.
pub fn short(owner: &OwnerKey) -> String {
    owner.chat.chars().take(SHORT).collect::<String>().to_lowercase()
}

/// `ducky-<short>/<tag>`: the only name a chat's build gets.
pub fn image_name(owner: &OwnerKey, tag: &str) -> String {
    format!("ducky-{}/{tag}", short(owner))
}

/// What `sandbox_run(image=<tag>)` starts: the chat's own image of that tag when `owned`
/// (S6.17: recorded for this chat and present in the engine) says it has one, else the
/// name as given (a public image). A chat's own tag always wins over a public one.
pub fn run_image(owner: &OwnerKey, tag: &str, owned: impl Fn(&str) -> bool) -> String {
    let own = image_name(owner, tag);
    if tag_ok(tag) && owned(&own) {
        own
    } else {
        tag.to_string()
    }
}

/// The base images a Dockerfile names (`FROM`), in order, without `scratch` and without
/// earlier build stages (`FROM <stage>` after `... AS <stage>`). S7.18 decides which are
/// permitted before the build starts.
pub fn base_images(dockerfile: &str) -> Vec<String> {
    let (mut stages, mut out) = (Vec::<String>::new(), Vec::<String>::new());
    for line in dockerfile.lines() {
        let mut words = line.split_whitespace();
        if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("FROM")) {
            continue;
        }
        let words: Vec<&str> = words.filter(|w| !w.starts_with("--")).collect();
        let Some(image) = words.first() else { continue };
        let lower = image.to_lowercase();
        if lower != "scratch" && !stages.contains(&lower) && !out.iter().any(|seen| seen == image) {
            out.push(image.to_string());
        }
        if let [_, as_word, alias, ..] = words.as_slice() {
            if as_word.eq_ignore_ascii_case("AS") {
                stages.push(alias.to_lowercase());
            }
        }
    }
    out
}

/// `podman build --pull=never -t <image> [-f <dockerfile>] <context>`; paths as the VM sees them.
pub fn build_args(image: &str, dockerfile: Option<&str>, context: &str) -> Vec<String> {
    let mut args = vec!["build".to_string(), "--pull=never".into(), "-t".into(), image.into()];
    if let Some(file) = dockerfile {
        args.extend(["-f".to_string(), file.to_string()]);
    }
    args.push(context.to_string());
    args
}

#[derive(Debug, PartialEq)]
pub struct Built {
    pub image: String,
    /// The last `OUTPUT_CHARS` characters of stdout then stderr.
    pub output: String,
    pub seconds: f64,
}

fn tail(text: &str) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(OUTPUT_CHARS)).collect()
}

/// Runs the build in the VM. A failing build is an error carrying the output's tail.
pub fn build(engine: &dyn Engine, owner: &OwnerKey, tag: &str, dockerfile: Option<&str>, context: &str, timeout: Duration) -> Result<Built, String> {
    if !tag_ok(tag) {
        return Err(format!("'{tag}' is not an image tag: lowercase letters, digits, '.', '_' and '-', then an optional ':version'."));
    }
    let image = image_name(owner, tag);
    let job = JobSpec { program: "podman".into(), args: build_args(&image, dockerfile, context), cwd: None, env: Vec::new(), timeout };
    let op = OperationKey(format!("image-build-{}", crate::api::uuid4()));
    let started = Instant::now();
    let out = engine.run(&op, owner, &job).map_err(|error| error.to_string())?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let output = tail(&text);
    if out.exit_code != 0 {
        return Err(format!("The image build failed (exit {}):\n{output}", out.exit_code));
    }
    Ok(Built { image, output, seconds: (started.elapsed().as_secs_f64() * 10.0).round() / 10.0 })
}

#[cfg(test)]
mod tests {
    use super::super::FakeEngine;
    use super::*;

    fn owner() -> OwnerKey {
        OwnerKey::new("b2e65e88-ecd9-49b7-9e34-e0d9a5c51312", "b2e65e88-ecd9-49b7-9e34-e0d9a5c51312")
    }

    #[test]
    fn a_built_image_is_named_after_its_chat() {
        let fake = FakeEngine::ready();
        let built = build(&fake, &owner(), "app:dev", None, "/sbx/work/app", DEFAULT_TIMEOUT).unwrap();
        assert_eq!(built.image, "ducky-b2e65e88/app:dev");
        // The fake echoes its arguments: the exact podman call.
        assert_eq!(built.output, "build --pull=never -t ducky-b2e65e88/app:dev /sbx/work/app");
        let with_file = build_args("i", Some("/sbx/work/app/Dockerfile.dev"), "/sbx/work/app");
        assert_eq!(with_file, ["build", "--pull=never", "-t", "i", "-f", "/sbx/work/app/Dockerfile.dev", "/sbx/work/app"]);
    }

    #[test]
    fn a_bad_tag_is_refused() {
        for bad in ["", "App", "-app", "a/b", "app:", "app:dev:x", "a b", "--pull=always", &"a".repeat(64), &format!("a:{}", "v".repeat(63))] {
            assert!(!tag_ok(bad), "{bad:?}");
        }
        for good in ["app", "app:dev", "my-app.v2_x:1.0-RC", &"a".repeat(63)] {
            assert!(tag_ok(good), "{good:?}");
        }
        let fake = FakeEngine::ready();
        assert!(build(&fake, &owner(), "App", None, "/sbx", DEFAULT_TIMEOUT).is_err());
        assert_eq!(fake.executions(), 0);
    }

    #[test]
    fn a_chats_own_tag_wins_over_a_public_image_of_that_name() {
        let owned = |name: &str| name == "ducky-b2e65e88/alpine";
        assert_eq!(run_image(&owner(), "alpine", owned), "ducky-b2e65e88/alpine");
        assert_eq!(run_image(&owner(), "nginx", owned), "nginx", "no own image: the public one");
        let other = OwnerKey::new("ffffffff-0000", "ffffffff-0000");
        assert_eq!(run_image(&other, "alpine", owned), "alpine", "another chat's image is never its own");
    }

    #[test]
    fn base_images_skip_scratch_and_earlier_stages() {
        let file = "FROM --platform=linux/amd64 rust:1.85 AS build\nRUN cargo build\nfrom build AS test\nFROM scratch\nFROM alpine:3.20\nFROM rust:1.85\n";
        assert_eq!(base_images(file), ["rust:1.85", "alpine:3.20"]);
        assert_eq!(base_images("FROM build AS build\n"), ["build"], "a stage can't name itself");
    }

    #[test]
    fn a_failed_build_answers_the_end_of_its_output() {
        struct Failing;
        impl super::super::Commands for Failing {
            fn run(&self, _: &OperationKey, _: &OwnerKey, _: &JobSpec) -> super::super::VmResult<super::super::JobResult> {
                Ok(super::super::JobResult { exit_code: 1, stdout: "x".repeat(OUTPUT_CHARS + 10).into_bytes(), stderr: b"Error: no such image".to_vec() })
            }
        }
        impl super::super::Health for Failing {
            fn state(&self) -> super::super::EngineState {
                super::super::EngineState::Ready
            }
        }
        impl super::super::Storage for Failing {}
        impl super::super::Capacity for Failing {}
        impl super::super::Services for Failing {}
        impl super::super::Recovery for Failing {}
        impl super::super::Installer for Failing {}
        let err = build(&Failing, &owner(), "app", None, "/sbx", DEFAULT_TIMEOUT).unwrap_err();
        assert!(err.starts_with("The image build failed (exit 1):"));
        assert!(err.ends_with("Error: no such image"));
        assert_eq!(err.lines().last().unwrap().chars().count(), OUTPUT_CHARS);
    }
}
