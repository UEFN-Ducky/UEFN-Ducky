//! One image for several platforms.
//!
//! Podman puts several platforms in a manifest list: `--manifest <list>` in place of `-t`.
//! With more than one platform ([`is_list`]) a build therefore goes like this:
//! 1. `emulation::ensure(&options.platforms, host)`; its error stops the build. This and
//!    `Registry::pull_platforms` for each base image are also needed for ONE platform that
//!    isn't the VM's: `--pull=never` finds only what was fetched for that platform.
//! 2. [`list_args`] on the finished arguments ([`args`] and `recorded_args` included); it
//!    hands back the names that can't be given to Podman now.
//! 3. [`forget`] the staging name: Podman adds to a list that exists.
//! 4. After a good build [`promote`] in place of `super::promote`, with those names.
//! 5. After a failed one [`forget`] again.
//!
//! [`hints`] are notes for before the build. With one platform or none, [`args`] is all.
//!
//! `podman untag` and `podman save` read a list as this PC's image in it, so neither is used
//! on one here.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{image_id, quick, rollback_name, Options};
use crate::sandbox::vm::{Engine, OwnerKey};

/// What a build may be for, in the order Podman gets them.
pub const ALLOWED: [&str; 2] = ["linux/amd64", "linux/arm64"];

/// The chosen platforms, each once, in [`ALLOWED`]'s order.
fn chosen(options: &Options) -> Result<Vec<&'static str>, String> {
    if let Some(other) = options.platforms.iter().find(|p| !ALLOWED.contains(&p.as_str())) {
        return Err(format!("Ducky builds for {}, not for '{other}'.", ALLOWED.join(" and ")));
    }
    Ok(ALLOWED.into_iter().filter(|p| options.platforms.iter().any(|wanted| wanted == p)).collect())
}

/// The arguments for `podman build`; none when nothing of this group is set.
pub fn args(options: &Options) -> Result<Vec<String>, String> {
    let chosen = chosen(options)?;
    Ok(if chosen.is_empty() { Vec::new() } else { vec!["--platform".into(), chosen.join(",")] })
}

/// More than one platform: the image is a manifest list.
pub fn is_list(options: &Options) -> bool {
    chosen(options).is_ok_and(|chosen| chosen.len() > 1)
}

/// `args` with the first `-t <name>` made `--manifest <name>`, and the names of the other
/// `-t`s, which [`promote`] gives the finished list (with `-t` they would land on one
/// platform's image). The arguments as they are when the build is for one platform.
pub fn list_args(args: Vec<String>, options: &Options) -> (Vec<String>, Vec<String>) {
    if !is_list(options) {
        return (args, Vec::new());
    }
    let (mut out, mut names, mut listed) = (Vec::with_capacity(args.len()), Vec::new(), false);
    let mut words = args.into_iter();
    while let Some(word) = words.next() {
        if word != "-t" && word != "--tag" {
            out.push(word);
            continue;
        }
        let Some(name) = words.next() else { break };
        if listed {
            names.push(name);
        } else {
            out.extend(["--manifest".to_string(), name]);
            listed = true;
        }
    }
    (out, names)
}

/// The name as Podman stores it. Without the `localhost/`, `manifest inspect` asks Docker Hub
/// for a name it doesn't find here.
fn local(name: &str) -> String {
    if name.starts_with("localhost/") { name.to_string() } else { format!("localhost/{name}") }
}

/// Drops the list `name` (only that name when it has others); fine when there is none.
pub fn forget(engine: &dyn Engine, owner: &OwnerKey, name: &str) {
    let _ = quick(engine, owner, &["manifest", "rm", &local(name)]);
}

/// Platform -> image digest of the list `name`; None when it is no list, or not there.
pub fn listed(engine: &dyn Engine, owner: &OwnerKey, name: &str) -> Option<BTreeMap<String, String>> {
    let name = local(name);
    quick(engine, owner, &["manifest", "exists", &name]).ok()?;
    Some(read(&quick(engine, owner, &["manifest", "inspect", &name]).ok()?))
}

/// Platform (`linux/arm64`, no variant) -> digest, from `podman manifest inspect`.
pub fn read(inspected: &str) -> BTreeMap<String, String> {
    let list: Value = serde_json::from_str(inspected).unwrap_or_default();
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let images = list["manifests"].as_array().cloned().unwrap_or_default();
    images.iter().map(|m| (format!("{}/{}", text(&m["platform"]["os"]), text(&m["platform"]["architecture"])), text(&m["digest"]))).collect()
}

/// `super::promote` for a list: the chat's tag and `names` move to it only when it holds every
/// chosen platform; what the tag named before keeps `-rollback`. Answers the id of this PC's
/// image in the list and the rollback tag.
pub fn promote(engine: &dyn Engine, owner: &OwnerKey, staging: &str, image: &str, names: &[String], options: &Options) -> Result<(String, Option<String>), String> {
    let done = moved(engine, owner, staging, image, names, options);
    // The staging name goes either way; after a move the list lives on under the others.
    forget(engine, owner, staging);
    done
}

fn moved(engine: &dyn Engine, owner: &OwnerKey, staging: &str, image: &str, names: &[String], options: &Options) -> Result<(String, Option<String>), String> {
    const KEPT: &str = "the previous image keeps its tag";
    let new = listed(engine, owner, staging).ok_or_else(|| format!("The new image could not be verified; {KEPT}."))?;
    if let Some(missing) = chosen(options)?.into_iter().find(|p| !new.contains_key(*p)) {
        return Err(format!("The new image has no {missing} part; {KEPT}."));
    }
    let id = image_id(engine, owner, staging).ok_or_else(|| format!("The new image could not be verified; {KEPT}."))?;
    let before = listed(engine, owner, image);
    let mut rollback = None;
    if before.as_ref() != Some(&new) && (before.is_some() || image_id(engine, owner, image).is_some()) {
        let name = rollback_name(image);
        // By name, not by id: an id is one platform's image, and the rollback would lose the rest.
        quick(engine, owner, &["tag", image, &name]).map_err(|error| format!("Couldn't keep the previous image ({error}); {KEPT}."))?;
        rollback = Some(name);
    }
    quick(engine, owner, &["tag", staging, image]).map_err(|error| format!("Couldn't tag the new image ({error}); {KEPT}."))?;
    if listed(engine, owner, image).as_ref() != Some(&new) {
        return Err(format!("{image} doesn't point at the new image after tagging."));
    }
    for name in names {
        quick(engine, owner, &["tag", staging, name]).map_err(|error| format!("{image} is built, but it couldn't be tagged {name} ({error})."))?;
    }
    Ok((id, rollback))
}

struct Stage<'a> {
    line: usize,
    from: &'a str,
    /// Its steps run on this PC's own CPU for every platform.
    native: bool,
    runs: bool,
}

/// For a build that emulates (a platform other than the VM's `host`): each stage whose `RUN`
/// steps run emulated, with the line that makes it fast.
pub fn hints(dockerfile: &str, options: &Options, host: &str) -> Vec<String> {
    let emulated: Vec<&str> = chosen(options).unwrap_or_default().into_iter().filter(|p| *p != host).collect();
    if emulated.is_empty() {
        return Vec::new();
    }
    let mut stages: Vec<Stage> = Vec::new();
    let mut native_names: Vec<String> = Vec::new();
    for (index, line) in dockerfile.lines().enumerate() {
        let line = line.trim();
        let mut words = line.split_whitespace();
        let first = words.next().unwrap_or_default();
        if first.eq_ignore_ascii_case("RUN") {
            if let Some(stage) = stages.last_mut() {
                stage.runs = true;
            }
        } else if first.eq_ignore_ascii_case("FROM") {
            let words: Vec<&str> = words.collect();
            let platform = words.iter().find_map(|w| w.strip_prefix("--platform="));
            let names: Vec<&&str> = words.iter().filter(|w| !w.starts_with("--")).collect();
            let base = names.first().map(|w| w.to_lowercase()).unwrap_or_default();
            // A stage built on a native one is native too.
            let native = platform.map_or_else(|| native_names.contains(&base), |p| matches!(p, "$BUILDPLATFORM" | "${BUILDPLATFORM}") || p == host);
            if let ([_, _, name, ..], true) = (names.as_slice(), native) {
                native_names.push(name.to_lowercase());
            }
            stages.push(Stage { line: index + 1, from: line, native, runs: false });
        }
    }
    let last = stages.len().saturating_sub(1);
    stages
        .iter()
        .enumerate()
        .filter(|(_, stage)| stage.runs && !stage.native)
        .map(|(index, stage)| {
            let slow = format!("Line {}, '{}': its RUN steps are emulated for {} and several times slower.", stage.line, stage.from, emulated.join(" and "));
            if index == last {
                // The last stage is the image itself: on the build platform it would hold the wrong programs.
                return format!("{slow} Put the slow ones in an earlier stage that starts with FROM --platform=$BUILDPLATFORM and copy the result over.");
            }
            let rest: Vec<&str> = stage.from.split_whitespace().skip(1).filter(|w| !w.starts_with("--platform=")).collect();
            format!("{slow} Write 'FROM --platform=$BUILDPLATFORM {}' to run it at full speed, and compile for $TARGETARCH.", rest.join(" "))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{build_args, marked_args};
    use super::*;
    use crate::sandbox::vm::{Capacity, Commands, EngineState, Health, Installer, JobResult, JobSpec, OperationKey, Recovery, Services, Storage, VmResult};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Mutex;

    const HOST: &str = "linux/amd64";
    const IMAGE: &str = "ducky-b2e65e88/shop:1";
    const STAGING: &str = "ducky-b2e65e88/staging-7";

    fn owner() -> OwnerKey {
        OwnerKey::new("b2e65e88-ecd9", "b2e65e88-ecd9")
    }

    fn options(platforms: &[&str]) -> Options {
        Options { platforms: platforms.iter().map(|p| p.to_string()).collect(), ..Options::default() }
    }

    fn both() -> Options {
        options(&["linux/amd64", "linux/arm64"])
    }

    /// Podman's store of lists: name -> (platform, digest) pairs. As the real one, `inspect` of
    /// a list answers this PC's image in it, `tag` takes the whole list and `manifest rm` drops
    /// one name.
    #[derive(Default)]
    struct Podman {
        lists: Mutex<HashMap<String, Vec<(String, String)>>>,
    }

    impl Podman {
        fn put(&self, name: &str, images: &[(&str, &str)]) {
            self.lists.lock().unwrap().insert(local(name), images.iter().map(|(p, d)| (p.to_string(), d.to_string())).collect());
        }
        fn digests(&self, name: &str) -> Vec<String> {
            self.lists.lock().unwrap().get(&local(name)).map(|l| l.iter().map(|(_, d)| d.clone()).collect()).unwrap_or_default()
        }
    }

    impl Commands for Podman {
        fn run(&self, _: &OperationKey, _: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            let mut lists = self.lists.lock().unwrap();
            let args: Vec<&str> = job.args.iter().map(String::as_str).collect();
            let out = match args.as_slice() {
                ["manifest", "exists", name] => lists.contains_key(*name).then(String::new),
                ["manifest", "inspect", name] => lists.get(*name).map(|images| {
                    let rows: Vec<Value> = images
                        .iter()
                        .map(|(p, digest)| {
                            let (os, arch) = p.split_once('/').unwrap();
                            json!({"digest": digest, "platform": {"os": os, "architecture": arch, "variant": "v8"}})
                        })
                        .collect();
                    json!({"schemaVersion": 2, "manifests": rows}).to_string()
                }),
                ["manifest", "rm", name] => lists.remove(*name).map(|_| String::new()),
                ["image", "inspect", _, _, name] => lists.get(&local(name)).and_then(|l| l.iter().find(|(p, _)| p == HOST)).map(|(_, d)| format!("id-{d}")),
                ["tag", from, to] => lists.get(&local(from)).cloned().map(|list| {
                    lists.insert(local(to), list);
                    String::new()
                }),
                other => panic!("unexpected podman call {other:?}"),
            };
            Ok(JobResult { exit_code: i32::from(out.is_none()), stdout: out.unwrap_or_default().into_bytes(), stderr: Vec::new() })
        }
    }
    impl Health for Podman {
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
    }
    impl Storage for Podman {}
    impl Capacity for Podman {}
    impl Services for Podman {}
    impl Recovery for Podman {}
    impl Installer for Podman {}

    #[test]
    fn two_platforms_use_a_manifest() {
        // Chosen twice and the other way round: Podman gets each once.
        assert_eq!(args(&options(&["linux/arm64", "linux/amd64", "linux/arm64"])).unwrap(), ["--platform", "linux/amd64,linux/arm64"]);
        let mut built = marked_args(build_args(STAGING, Some("/sbx/work/app/Dockerfile"), "/sbx/work/app", false), "ducky-build-b2e65e88-7");
        let context = built.len() - 1;
        built.splice(context..context, ["--label", "ducky.token=t1", "-t", "ducky-image-b2e65e88-t1"].map(String::from));
        let (argv, names) = list_args(built.clone(), &both());
        assert_eq!(
            argv,
            ["build", "--add-host=ducky-build-b2e65e88-7:127.0.0.9", "--pull=never", "--manifest", STAGING, "-f", "/sbx/work/app/Dockerfile", "--label", "ducky.token=t1", "/sbx/work/app"]
        );
        assert_eq!(names, ["ducky-image-b2e65e88-t1"], "the record's name waits for the finished list");

        let podman = Podman::default();
        podman.put(STAGING, &[("linux/amd64", "sha256:x1"), ("linux/arm64", "sha256:a1")]);
        let (id, rollback) = promote(&podman, &owner(), STAGING, IMAGE, &names, &both()).unwrap();
        assert_eq!((id.as_str(), rollback), ("id-sha256:x1", None));
        assert_eq!(podman.digests(IMAGE), ["sha256:x1", "sha256:a1"], "shop:1 names both");
        assert_eq!(podman.digests("ducky-image-b2e65e88-t1"), ["sha256:x1", "sha256:a1"], "cleanup finds the list by its record");
        assert!(podman.digests(STAGING).is_empty());
    }

    #[test]
    fn one_platform_or_none_changes_nothing_else() {
        assert_eq!(args(&Options::default()).unwrap(), Vec::<String>::new());
        assert_eq!(args(&options(&["linux/arm64"])).unwrap(), ["--platform", "linux/arm64"]);
        let plain = build_args(STAGING, None, "/sbx/work/app", false);
        assert_eq!(list_args(plain.clone(), &options(&["linux/arm64"])), (plain, Vec::new()));
        for bad in ["linux/riscv64", "windows/amd64", "", "linux/arm64,linux/386", "--privileged"] {
            assert!(args(&options(&[bad])).unwrap_err().contains("Ducky builds for linux/amd64 and linux/arm64"), "{bad}");
        }
    }

    #[test]
    fn one_missing_platform_keeps_the_old_tag() {
        let podman = Podman::default();
        podman.put(IMAGE, &[("linux/amd64", "sha256:x1"), ("linux/arm64", "sha256:a1")]);
        podman.put(STAGING, &[("linux/amd64", "sha256:x2")]);
        let why = promote(&podman, &owner(), STAGING, IMAGE, &[], &both()).unwrap_err();
        assert!(why.contains("no linux/arm64 part") && why.contains("keeps its tag"), "{why}");
        assert_eq!(podman.digests(IMAGE), ["sha256:x1", "sha256:a1"]);
        assert!(podman.digests(STAGING).is_empty(), "the half list is gone");
        assert!(podman.digests(&rollback_name(IMAGE)).is_empty());
    }

    #[test]
    fn a_replaced_list_is_kept_whole_as_rollback() {
        let podman = Podman::default();
        podman.put(IMAGE, &[("linux/amd64", "sha256:x1"), ("linux/arm64", "sha256:a1")]);
        // Only the ARM part changed: this PC's image has the same id as before.
        podman.put(STAGING, &[("linux/amd64", "sha256:x1"), ("linux/arm64", "sha256:a2")]);
        let (_, rollback) = promote(&podman, &owner(), STAGING, IMAGE, &[], &both()).unwrap();
        assert_eq!(podman.digests(&rollback.expect("a rollback")), ["sha256:x1", "sha256:a1"]);
        assert_eq!(podman.digests(IMAGE), ["sha256:x1", "sha256:a2"]);
        // The same list again replaces nothing.
        podman.put(STAGING, &[("linux/amd64", "sha256:x1"), ("linux/arm64", "sha256:a2")]);
        assert_eq!(promote(&podman, &owner(), STAGING, IMAGE, &[], &both()).unwrap().1, None);
    }

    #[test]
    fn an_emulated_stage_gets_the_hint() {
        let file = "# app\nFROM rust:1.85 AS build\nRUN cargo build\nFROM alpine\nCOPY --from=build /app /app\n";
        let notes = hints(file, &both(), HOST);
        assert_eq!(notes.len(), 1, "the last stage runs nothing: {notes:?}");
        assert!(notes[0].starts_with("Line 2, 'FROM rust:1.85 AS build'") && notes[0].contains("'FROM --platform=$BUILDPLATFORM rust:1.85 AS build'"), "{}", notes[0]);
        // The image's own stage must stay on its platform: another advice.
        let last = hints("FROM alpine\nRUN apk add curl\n", &both(), HOST);
        assert!(last[0].contains("earlier stage") && !last[0].contains("Write 'FROM"), "{last:?}");
        assert!(hints(file, &options(&[HOST]), HOST).is_empty(), "nothing is emulated");
        assert!(hints(file, &Options::default(), HOST).is_empty());
    }

    #[test]
    fn a_build_platform_stage_gets_none() {
        for platform in ["$BUILDPLATFORM", "${BUILDPLATFORM}", HOST] {
            let file = format!("FROM --platform={platform} rust:1.85 AS base\nRUN rustup target add x\nfrom base as build\nrun cargo build\nFROM scratch\nCOPY --from=build /app /app\n");
            assert_eq!(hints(&file, &both(), HOST), Vec::<String>::new(), "{platform}, and the stage built on it");
        }
        assert_eq!(hints("FROM --platform=$TARGETPLATFORM rust AS build\nRUN cargo build\nFROM scratch\n", &both(), HOST).len(), 1);
    }
}
