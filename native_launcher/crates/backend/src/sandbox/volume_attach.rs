//! Volume attach: one of a chat's named volumes mounted into another stack's service or a lone
//! container of the SAME chat, read-only or read-write (`sandbox_volume_attach` /
//! `sandbox_volume_detach`, the Volumes page's Attach and Detach).
//!
//! The record lives with the volume ([`Volumes::attach`]); the target is then recreated so its
//! mounts match the index ([`Targets::apply`]). Every later recreate reads the index again (a
//! stack's `sandbox_stack_up` check, a saved container's replace), and stop/start keeps the
//! container, so an attach outlives both. A failed recreate puts the record back as it was.
//! Writers: the running containers that mount the volume (`backup::VolumeIo::writers`, the
//! backup's own check), less the target and the targets attached read-only.

use serde_json::{json, Value};

use super::{Attach, Mode, Volume, Volumes};

/// Where an attach goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A service of one of the chat's stacks (the stack's own name, as `sandbox_stack_up` took it).
    Service { stack: String, service: String },
    /// A lone saved container of the chat (`sandbox_container_create`'s name).
    Container { name: String },
}

fn ident_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 63 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

impl Target {
    /// `<stack>/<service>`, or a container's name (`container:<name>` too).
    pub fn parse(text: &str) -> Result<Target, String> {
        let text = text.trim();
        let bad = || format!("target is <stack>/<service> or a container of this chat (container:<name>), not {text:?}");
        if let Some(name) = text.strip_prefix("container:") {
            return if ident_ok(name) { Ok(Target::Container { name: name.into() }) } else { Err(bad()) };
        }
        match text.split_once('/') {
            Some((stack, service)) if ident_ok(stack) && ident_ok(service) => Ok(Target::Service { stack: stack.into(), service: service.into() }),
            None if ident_ok(text) => Ok(Target::Container { name: text.into() }),
            _ => Err(bad()),
        }
    }

    /// The id an attach is recorded under.
    pub fn id(&self) -> String {
        match self {
            Target::Service { stack, service } => format!("{stack}/{service}"),
            Target::Container { name } => format!("container:{name}"),
        }
    }
}

/// The chat's targets on the engine; a fake in tests.
pub trait Targets {
    /// Whether `target` is the asking chat's: a stack that is up with that service, or a saved
    /// container. Another chat's reads as missing.
    fn exists(&self, target: &Target) -> bool;
    /// Running containers that mount `engine`, by name.
    fn running(&self, engine: &str) -> Result<Vec<String>, String>;
    /// Whether the running container `container` is one of `target`'s.
    fn runs_as(&self, target: &Target, container: &str) -> bool;
    /// Recreate `target` so its mounts match the index now.
    fn apply(&self, target: &Target) -> Result<(), String>;
}

/// Where an attach appears in the target when no path is given.
pub fn default_path(v: &Volume) -> String {
    format!("/mnt/{}/{}", v.key.project, v.key.name)
}

fn refused(code: &str, error: String) -> Value {
    json!({"ok": false, "code": code, "error": error})
}

/// A volume's attaches as the tool and the Volumes page show them.
pub fn attached_rows(v: &Volume) -> Vec<Value> {
    v.attached_to.iter().map(|(target, how)| json!({"target": target, "mode": how.mode.word(), "path": how.path})).collect()
}

fn done(v: &Volume, target: &Target, extra: Value) -> Value {
    let mut out = json!({"ok": true, "volume": format!("{}/{}", v.key.project, v.key.name), "id": v.engine, "target": target.id(), "attached_to": attached_rows(v)});
    if let (Some(out), Some(extra)) = (out.as_object_mut(), extra.as_object()) {
        out.extend(extra.clone());
    }
    out
}

/// `sandbox_volume_attach(volume, target, mode, path)` for `chat`.
#[allow(clippy::too_many_arguments)]
pub fn attach(store: &Volumes, targets: &dyn Targets, chat: &str, volume: &str, target: &str, mode: &str, path: &str, now: u64) -> Value {
    let mode = match Mode::parse(mode) {
        Ok(mode) => mode,
        Err(why) => return refused("invalid", why),
    };
    let v = match store.own(chat, volume) {
        Ok(v) => v,
        Err(why) => return refused("not_found", why),
    };
    let target = match Target::parse(target) {
        Ok(t) => t,
        Err(why) => return refused("invalid", why),
    };
    if !targets.exists(&target) {
        return refused("not_found", format!("No stack service or container '{}' in this chat; nothing was attached.", target.id()));
    }
    let path = Some(path.trim()).filter(|p| !p.is_empty()).map_or_else(|| default_path(&v), String::from);
    let how = Attach { mode, path };
    let before = v.attached_to.get(&target.id()).cloned();
    if before.as_ref() == Some(&how) {
        return done(&v, &target, json!({"mode": mode.word(), "path": how.path, "changed": false}));
    }
    let writers = if mode == Mode::Rw {
        let readers: Vec<Target> = v.attached_to.iter().filter(|(_, a)| a.mode == Mode::Ro).filter_map(|(t, _)| Target::parse(t).ok()).collect();
        match targets.running(&v.engine) {
            Ok(running) => running.into_iter().filter(|c| !targets.runs_as(&target, c) && !readers.iter().any(|r| targets.runs_as(r, c))).collect(),
            Err(why) => return refused("disconnected", format!("Could not see who mounts {}/{}: {why}; nothing was attached.", v.key.project, v.key.name)),
        }
    } else {
        Vec::new()
    };
    let saved = match store.attach(chat, &v.engine, &target.id(), how.clone(), &writers, now) {
        Ok(saved) => saved,
        Err(why) => return refused("conflict", why),
    };
    if let Err(why) = targets.apply(&target) {
        let _ = store.restore_attach(&v.engine, &target.id(), before);
        return refused("failed", format!("{} could not be recreated with the volume ({why}); the attach was undone.", target.id()));
    }
    done(&saved, &target, json!({"mode": mode.word(), "path": how.path, "changed": true}))
}

/// `sandbox_volume_detach(volume, target)` for `chat`: the target is recreated without the
/// volume; the volume and its data stay.
pub fn detach(store: &Volumes, targets: &dyn Targets, chat: &str, volume: &str, target: &str, now: u64) -> Value {
    let target = match Target::parse(target) {
        Ok(t) => t,
        Err(why) => return refused("invalid", why),
    };
    let (v, had) = match store.detach(chat, volume, &target.id(), now) {
        Ok(it) => it,
        Err(why) => return refused("not_found", why),
    };
    let Some(had) = had else {
        return done(&v, &target, json!({"detached": false, "note": format!("{}/{} was not attached to {}.", v.key.project, v.key.name, target.id())}));
    };
    // A target that is gone (its stack went down) has nothing to recreate.
    if targets.exists(&target) {
        if let Err(why) = targets.apply(&target) {
            let _ = store.restore_attach(&v.engine, &target.id(), Some(had));
            return refused("failed", format!("{} could not be recreated without the volume ({why}); it is still attached.", target.id()));
        }
    }
    done(&v, &target, json!({"detached": true, "kept": "The volume and its data stay."}))
}

#[cfg(test)]
mod tests {
    use super::super::Kind;
    use super::*;
    use std::cell::RefCell;

    const CHAT: &str = "chat-1";

    #[derive(Default)]
    struct Fake {
        running: Vec<String>,
        applied: RefCell<Vec<String>>,
        fail: bool,
    }

    impl Targets for Fake {
        fn exists(&self, target: &Target) -> bool {
            matches!(target.id().as_str(), "blog/api" | "blog/web" | "container:tool")
        }
        fn running(&self, _engine: &str) -> Result<Vec<String>, String> {
            Ok(self.running.clone())
        }
        fn runs_as(&self, target: &Target, container: &str) -> bool {
            container.starts_with(&target.id().replace(['/', ':'], "-"))
        }
        fn apply(&self, target: &Target) -> Result<(), String> {
            self.applied.borrow_mut().push(target.id());
            if self.fail { Err("compose up failed".into()) } else { Ok(()) }
        }
    }

    fn store() -> Volumes {
        let vols = Volumes::in_memory();
        vols.declare(CHAT, "shop", Kind::Volume, &json!({"db": null}), 1).unwrap();
        vols
    }

    #[test]
    fn targets_parse_to_one_id() {
        assert_eq!(Target::parse("blog/api").unwrap(), Target::Service { stack: "blog".into(), service: "api".into() });
        assert_eq!(Target::parse("tool").unwrap().id(), "container:tool");
        assert_eq!(Target::parse("container:tool").unwrap().id(), "container:tool");
        for bad in ["", "a/b/c", "../x", "Blog/api", "container:", "/api"] {
            assert!(Target::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn attach_applies_the_target_and_detach_recreates_it_without() {
        let (vols, fake) = (store(), Fake::default());
        let out = attach(&vols, &fake, CHAT, "shop/db", "blog/api", "", "", 2);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!((out["mode"].as_str(), out["path"].as_str()), (Some("ro"), Some("/mnt/shop/db")));
        assert_eq!(*fake.applied.borrow(), ["blog/api"]);
        let same = attach(&vols, &fake, CHAT, "shop/db", "blog/api", "ro", "/mnt/shop/db", 3);
        assert_eq!(same["changed"], false);
        assert_eq!(fake.applied.borrow().len(), 1, "nothing to recreate");
        let gone = detach(&vols, &fake, CHAT, "shop/db", "blog/api", 4);
        assert_eq!((gone["ok"].as_bool(), gone["detached"].as_bool()), (Some(true), Some(true)), "{gone}");
        assert_eq!(fake.applied.borrow().len(), 2);
        assert_eq!(detach(&vols, &fake, CHAT, "shop/db", "blog/api", 5)["detached"], false);
        assert!(vols.own(CHAT, "shop/db").is_ok(), "the volume stays");
    }

    #[test]
    fn writers_readers_and_unknown_targets() {
        // The owner's db runs (a writer), and blog/web reads it.
        let vols = store();
        let fake = Fake { running: vec!["shop-db-1".into(), "blog-web-1".into()], ..Fake::default() };
        assert_eq!(attach(&vols, &fake, CHAT, "shop/db", "blog/web", "ro", "", 2)["ok"], true);
        let out = attach(&vols, &fake, CHAT, "shop/db", "blog/api", "rw", "", 3);
        assert_eq!(out["code"], "conflict");
        let error = out["error"].as_str().unwrap();
        assert!(error.contains("stop the writers first") && error.contains("shop-db-1") && !error.contains("blog-web-1"), "a reader is no writer: {error}");
        // With the owner's db stopped: one writer, and a second is refused.
        let fake = Fake { running: vec!["blog-web-1".into()], ..Fake::default() };
        assert_eq!(attach(&vols, &fake, CHAT, "shop/db", "blog/api", "rw", "", 4)["ok"], true);
        assert_eq!(attach(&vols, &fake, CHAT, "shop/db", "container:tool", "rw", "", 5)["code"], "conflict");
        assert_eq!(attach(&vols, &fake, CHAT, "shop/db", "container:tool", "ro", "/data", 6)["ok"], true);
        assert_eq!(attach(&vols, &fake, CHAT, "shop/db", "blog/nope", "ro", "", 7)["code"], "not_found");
        assert_eq!(attach(&vols, &fake, CHAT, "shop/db", "blog/api", "wx", "", 7)["code"], "invalid");
        let foreign = attach(&vols, &fake, "chat-2", "shop/db", "blog/api", "ro", "", 8);
        assert_eq!(foreign["code"], "not_found");
        assert!(!foreign.to_string().contains(CHAT), "{foreign}");
    }

    #[test]
    fn a_failed_recreate_undoes_the_record() {
        let vols = store();
        let fake = Fake { fail: true, ..Fake::default() };
        let out = attach(&vols, &fake, CHAT, "shop/db", "blog/api", "rw", "", 2);
        assert_eq!(out["code"], "failed", "{out}");
        assert!(vols.attachments(CHAT).is_empty(), "undone");
        let ok = Fake::default();
        attach(&vols, &ok, CHAT, "shop/db", "blog/api", "rw", "", 3);
        let out = detach(&vols, &fake, CHAT, "shop/db", "blog/api", 4);
        assert_eq!(out["code"], "failed");
        assert_eq!(vols.attachments(CHAT).len(), 1, "still attached");
    }
}
