//! Which owner pulled which image into the VM: one claim per owner and image, kept in
//! Ducky's app data so reading it never wakes the machine.
//!
//! Images in the machine are shared (two sandboxes that pull `busybox` hold one image), so
//! ownership is the claim, not the image: each owner lists and deletes its own claim, and the
//! image itself goes only with the last claim on it.
//!
//! Every call reads or writes a small file: callers are blocking (`Vm`'s jobs and reads).
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{json, Value};

use super::contracts::{Generation, OwnerKey, ResourceRef, VmError, VmResult};

/// `podman pull` flags that take their value as the next argument.
const VALUE_FLAGS: [&str; 10] = ["--arch", "--authfile", "--cert-dir", "--creds", "--decryption-key", "--os", "--platform", "--variant", "--retry", "--retry-delay"];

/// The images a `podman pull …` / `podman image pull …` job names; empty for any other job.
// ponytail: pulls only. Images made by `build`, `load`, `import` or `tag` jobs are not claimed
// here; add them when a caller creates images that way through a raw job.
pub fn pulled(args: &[String]) -> Vec<String> {
    let rest = match args {
        [first, rest @ ..] if first == "pull" => rest,
        [first, second, rest @ ..] if first == "image" && second == "pull" => rest,
        _ => return Vec::new(),
    };
    let (mut images, mut skip) = (Vec::new(), false);
    for arg in rest {
        if std::mem::take(&mut skip) {
            continue;
        }
        if arg.starts_with('-') {
            skip = VALUE_FLAGS.contains(&arg.as_str());
        } else {
            images.push(arg.clone());
        }
    }
    images
}

/// One owner's claim on one image. `name` is the claim's own name (owner and image), so two
/// owners of the same image never share a row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Claim {
    owner: OwnerKey,
    image: String,
    generation: u64,
}

impl Claim {
    fn name(&self) -> String {
        format!("{}/{}/{}", self.owner.chat, self.owner.sandbox, self.image)
    }
    fn resource(&self) -> ResourceRef {
        ResourceRef { owner: self.owner.clone(), name: self.name(), generation: Generation(self.generation) }
    }
}

#[derive(Default)]
struct Rows {
    /// The last generation handed out; every new or renewed claim gets the next.
    last: u64,
    claims: Vec<Claim>,
}

/// The claims, loaded on first use. `file` None: memory only (tests).
pub struct Claims {
    file: Option<PathBuf>,
    rows: Mutex<Option<Rows>>,
}

impl Claims {
    pub fn in_memory() -> Self {
        Self { file: None, rows: Mutex::new(None) }
    }

    pub fn at(file: PathBuf) -> Self {
        Self { file: Some(file), rows: Mutex::new(None) }
    }

    /// A missing file is no claims. A damaged one is an error: nothing is listed, removed or
    /// written over it.
    fn load(&self) -> Result<Rows, String> {
        let Some(file) = &self.file else { return Ok(Rows::default()) };
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Rows::default()),
            Err(e) => return Err(format!("the VM's image owners are unreadable: {e}")),
        };
        let damaged = || "the VM's image owners file is damaged".to_string();
        let v: Value = serde_json::from_str(&text).map_err(|_| damaged())?;
        let claims = v["claims"].as_array().ok_or_else(damaged)?;
        let claims = claims
            .iter()
            .map(|c| {
                Some(Claim {
                    owner: OwnerKey::new(c["chat"].as_str()?, c["sandbox"].as_str()?),
                    image: c["image"].as_str()?.to_string(),
                    generation: c["generation"].as_u64()?,
                })
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(damaged)?;
        Ok(Rows { last: v["last"].as_u64().ok_or_else(damaged)?, claims })
    }

    /// Write-then-rename, so a crash leaves the old file or the new one.
    fn save(&self, rows: &Rows) -> Result<(), String> {
        let Some(file) = &self.file else { return Ok(()) };
        let claims: Vec<Value> = rows
            .claims
            .iter()
            .map(|c| json!({"chat": c.owner.chat, "sandbox": c.owner.sandbox, "image": c.image, "generation": c.generation}))
            .collect();
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = file.with_extension("json.tmp");
        std::fs::write(&tmp, json!({"last": rows.last, "claims": claims}).to_string()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, file).map_err(|e| e.to_string())
    }

    fn with<T>(&self, work: impl FnOnce(&mut Rows) -> VmResult<T>) -> VmResult<T> {
        let mut held = self.rows.lock().unwrap_or_else(|p| p.into_inner());
        if held.is_none() {
            *held = Some(self.load().map_err(refused)?);
        }
        work(held.as_mut().expect("just loaded"))
    }

    /// Every claim, each as its owner's resource.
    pub fn list(&self) -> VmResult<Vec<ResourceRef>> {
        self.with(|rows| Ok(rows.claims.iter().map(Claim::resource).collect()))
    }

    /// `owner` pulled `image`: a new claim, or its claim renewed with a new generation.
    pub fn record(&self, owner: &OwnerKey, image: &str) -> VmResult<()> {
        self.with(|rows| {
            rows.last += 1;
            let generation = rows.last;
            match rows.claims.iter_mut().find(|c| c.owner == *owner && c.image == image) {
                Some(claim) => claim.generation = generation,
                None => rows.claims.push(Claim { owner: owner.clone(), image: image.into(), generation }),
            }
            self.save(rows).map_err(refused)
        })
    }

    /// Give up `owner`'s claim `name` at `expected`. `remove_image` runs first when this is the
    /// last claim on the image; if it fails the claim stays. No such claim: NotFound; another
    /// owner's: NotOwner; another generation: RevisionConflict. Those three touch nothing.
    pub fn release(&self, owner: &OwnerKey, name: &str, expected: Generation, remove_image: impl FnOnce(&str) -> VmResult<()>) -> VmResult<()> {
        self.with(|rows| {
            let at = rows.claims.iter().position(|c| c.name() == name).ok_or_else(|| VmError::NotFound { name: name.into() })?;
            let claim = rows.claims[at].clone();
            if claim.owner != *owner {
                return Err(VmError::NotOwner);
            }
            if claim.generation != expected.0 {
                return Err(VmError::RevisionConflict { expected, actual: Generation(claim.generation) });
            }
            if !rows.claims.iter().any(|c| c.image == claim.image && c.owner != claim.owner) {
                remove_image(&claim.image)?;
            }
            rows.claims.remove(at);
            self.save(rows).map_err(refused)
        })
    }
}

fn refused(reason: String) -> VmError {
    VmError::Refused { reason, fix: "Try again; if it stays, remove the sandbox VM in the Sandbox tab and set it up again.".into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder in the OS temp folder, removed when dropped.
    struct Tmp(PathBuf);

    impl Tmp {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ducky-vm-claims-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Tmp(dir)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn only_a_pull_names_images_and_flag_values_are_not_images() {
        assert_eq!(pulled(&words(&["pull", "docker.io/library/busybox:latest"])), ["docker.io/library/busybox:latest"]);
        assert_eq!(pulled(&words(&["image", "pull", "-q", "--arch", "arm64", "--tls-verify=false", "a", "b"])), ["a", "b"]);
        for other in [&["run", "--rm", "busybox", "pull"][..], &["images"], &["image", "ls"], &[]] {
            assert!(pulled(&words(other)).is_empty(), "{other:?}");
        }
    }

    #[test]
    fn each_owner_lists_and_releases_its_own_claim_and_the_image_goes_with_the_last_one() {
        let dir = Tmp::new("owners");
        let file = dir.0.join("owners.json");
        let (ours, theirs) = (OwnerKey::new("chat", "a"), OwnerKey::new("chat", "b"));
        let claims = Claims::at(file.clone());
        claims.record(&ours, "busybox").unwrap();
        claims.record(&theirs, "busybox").unwrap();
        // Kept across a restart: a new reader of the same file sees both owners' claims.
        let claims = Claims::at(file);
        let listed = claims.list().unwrap();
        let mine = listed.iter().find(|r| r.owner == ours).unwrap().clone();
        let other = listed.iter().find(|r| r.owner == theirs).unwrap().clone();
        assert_ne!((&mine.name, mine.generation), (&other.name, other.generation));

        let removed = std::cell::RefCell::new(Vec::new());
        let rmi = |image: &str| {
            removed.borrow_mut().push(image.to_string());
            Ok(())
        };
        assert_eq!(claims.release(&theirs, &mine.name, mine.generation, rmi), Err(VmError::NotOwner));
        let stale = Generation(mine.generation.0 + 7);
        assert_eq!(claims.release(&ours, &mine.name, stale, rmi), Err(VmError::RevisionConflict { expected: stale, actual: mine.generation }));
        assert_eq!(claims.list().unwrap().len(), 2, "a refused release changes nothing");

        claims.release(&ours, &mine.name, mine.generation, rmi).unwrap();
        assert!(removed.borrow().is_empty(), "another owner still holds the image");
        assert_eq!(claims.list().unwrap(), std::slice::from_ref(&other));
        assert!(matches!(claims.release(&ours, &mine.name, mine.generation, rmi), Err(VmError::NotFound { .. })));

        // The last claim: the image is removed first, and a failed removal keeps the claim.
        let failing = |_: &str| Err(VmError::Refused { reason: "image is in use".into(), fix: "stop it".into() });
        assert!(matches!(claims.release(&theirs, &other.name, other.generation, failing), Err(VmError::Refused { .. })));
        assert_eq!(claims.list().unwrap(), std::slice::from_ref(&other));
        claims.release(&theirs, &other.name, other.generation, rmi).unwrap();
        assert_eq!(*removed.borrow(), ["busybox"]);
        assert!(claims.list().unwrap().is_empty());
    }

    #[test]
    fn a_second_pull_renews_the_claim_and_a_damaged_file_is_never_written_over() {
        let claims = Claims::in_memory();
        let owner = OwnerKey::new("chat", "a");
        claims.record(&owner, "busybox").unwrap();
        let first = claims.list().unwrap()[0].generation;
        claims.record(&owner, "busybox").unwrap();
        let listed = claims.list().unwrap();
        assert!(listed.len() == 1 && listed[0].generation > first);

        let dir = Tmp::new("damaged");
        let file = dir.0.join("owners.json");
        std::fs::write(&file, "{not json").unwrap();
        let damaged = Claims::at(file.clone());
        assert!(matches!(damaged.list(), Err(VmError::Refused { .. })));
        assert!(matches!(damaged.record(&owner, "busybox"), Err(VmError::Refused { .. })));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{not json");
    }
}
