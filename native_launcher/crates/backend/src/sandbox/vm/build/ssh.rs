//! An SSH key for one build's `RUN --mount=type=ssh` steps.
//!
//! The person picks a key file in the Sandbox tab; Ducky keeps its name and path, never a copy.
//! A build names the key: `secrets::stage` reads the file then, puts it into the VM's memory for
//! that build and removes it after. Never the person's agent socket or their `.ssh` folder.
//!
//! Such a build's client runs inside the VM (`Options::client_in_vm`): Podman's remote client
//! drops `--ssh` without a word.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::secrets::FOLDER;
use super::Options;
use crate::api::Api;
use crate::sandbox::panel::refusal;
use crate::sandbox::platform_notice;
use crate::sandbox::registry::Secret;

type Fields = Map<String, Value>;

/// The key's file in the build's folder in the VM.
pub(super) const FILE: &str = "ssh-key";
const MAX_KEY: u64 = 64 * 1024;
const PASSPHRASE: &str = "A key with a passphrase can't be used by the builder. Pick a key without one, such as a deploy key made for this.";

/// The arguments for `podman build`; none when nothing of this group is set. The path holds
/// [`FOLDER`] until `secrets::Staged::fill`.
pub fn args(options: &Options) -> Result<Vec<String>, String> {
    Ok(match &options.ssh {
        Some(_) => vec!["--ssh".into(), format!("default={FOLDER}/{FILE}")],
        None => Vec::new(),
    })
}

/// `text` as the builder reads it, or why it can't use it. Never repeats any of it.
fn check(text: &str) -> Result<Secret, String> {
    let text = text.replace("\r\n", "\n");
    let text = text.trim();
    if text.starts_with("PuTTY-User-Key-File") {
        return Err("This is a PuTTY key. Export it as an OpenSSH key in PuTTYgen, then pick that file.".into());
    }
    let label = text.strip_prefix("-----BEGIN ").and_then(|rest| rest.split_once("-----")).map(|(label, _)| label);
    let Some(label) = label.filter(|label| label.ends_with("PRIVATE KEY")) else {
        return Err("This file is not a private SSH key. Pick the key itself, not the .pub file.".into());
    };
    let locked = match label {
        "ENCRYPTED PRIVATE KEY" => true,
        "OPENSSH PRIVATE KEY" => openssh_cipher(text).ok_or("This SSH key can't be read; the file looks damaged.")? != "none",
        _ => text.contains("Proc-Type: 4,ENCRYPTED"),
    };
    if locked {
        return Err(PASSPHRASE.into());
    }
    Ok(Secret::new(format!("{text}\n")))
}

/// The cipher an OpenSSH key names; `none` is a key without a passphrase.
fn openssh_cipher(text: &str) -> Option<String> {
    let body: String = text.lines().filter(|line| !line.starts_with("-----")).map(str::trim).collect();
    let bytes = base64::engine::general_purpose::STANDARD.decode(body).ok()?;
    let rest = bytes.strip_prefix(b"openssh-key-v1\0")?;
    let length = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
    let cipher = rest.get(4..)?.get(..length)?;
    String::from_utf8(cipher.to_vec()).ok()
}

// ---------------------------------------------------------------- the saved ones

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Key {
    name: String,
    path: PathBuf,
}

/// The key files the person picked, by name.
pub struct Keys {
    dir: PathBuf,
}

/// One change of the list at a time.
static CHANGE: Mutex<()> = Mutex::new(());

#[allow(clippy::disallowed_methods)] // sync: async callers wrap it in spawn_blocking
impl Keys {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn this_ducky() -> Self {
        Self::new(crate::app_data_dir().join("sandbox").join("build-ssh"))
    }

    fn load(&self) -> Result<Vec<Key>, String> {
        match std::fs::read_to_string(self.dir.join("keys.json")) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("The list of SSH keys can't be read: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(format!("The list of SSH keys can't be read: {e}")),
        }
    }

    fn write(&self, keys: &[Key]) -> Result<(), String> {
        let failed = |e: std::io::Error| format!("The list of SSH keys can't be saved: {e}");
        std::fs::create_dir_all(&self.dir).map_err(failed)?;
        std::fs::write(self.dir.join("keys.json"), json!(keys).to_string()).map_err(failed)
    }

    fn read_file(path: &Path) -> Result<Secret, String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("The SSH key file can't be read: {e}"))?;
        if !meta.is_file() {
            return Err("Pick one key file, not a folder.".into());
        }
        if meta.len() > MAX_KEY {
            return Err("This file is too big for an SSH key.".into());
        }
        let bytes = std::fs::read(path).map_err(|e| format!("The SSH key file can't be read: {e}"))?;
        check(&String::from_utf8_lossy(&bytes))
    }

    /// Checks and saves the picked file; answers the name a build uses it by.
    pub fn add(&self, path: &str) -> Result<String, String> {
        let path = PathBuf::from(path.trim());
        if !path.is_absolute() {
            return Err("Pick the key file with its full path.".into());
        }
        Self::read_file(&path)?;
        let _one = CHANGE.lock().unwrap_or_else(|p| p.into_inner());
        let mut keys = self.load()?;
        if let Some(have) = keys.iter().find(|key| key.path == path) {
            return Ok(have.name.clone());
        }
        let file = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        // Two folders may both hold an `id_ed25519`.
        let name = (1..).map(|n| if n == 1 { file.clone() } else { format!("{file}-{n}") }).find(|name| keys.iter().all(|key| key.name != *name)).unwrap_or_default();
        keys.push(Key { name: name.clone(), path });
        self.write(&keys)?;
        Ok(name)
    }

    /// Forgets the key; the person's file stays.
    pub fn remove(&self, name: &str) -> Result<(), String> {
        let _one = CHANGE.lock().unwrap_or_else(|p| p.into_inner());
        let mut keys = self.load()?;
        let before = keys.len();
        keys.retain(|key| key.name != name);
        if keys.len() == before {
            return Err(unknown(name));
        }
        self.write(&keys)
    }

    pub fn names(&self) -> Result<Vec<String>, String> {
        Ok(self.load()?.into_iter().map(|key| key.name).collect())
    }

    /// The saved key's text, for one build. Only a saved name opens a file, never a path.
    pub(super) fn read(&self, name: &str) -> Result<Secret, String> {
        let keys = self.load()?;
        let key = keys.iter().find(|key| key.name == name).ok_or_else(|| unknown(name))?;
        Self::read_file(&key.path)
    }
}

fn unknown(name: &str) -> String {
    format!("There is no saved SSH key '{name}'. The person picks one in the Sandbox tab's Builds page.")
}

// ---------------------------------------------------------------- the tab

/// `sandbox_build_ssh(action, path)`: `list`, `add` (`path` is the picked file) or `remove`
/// (`path` is the saved name). Answers names, never a key. This PC's window only.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("build_ssh") {
        return later;
    }
    tokio::task::spawn_blocking(move || answer(&Keys::this_ducky(), &args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

fn answer(keys: &Keys, args: &Fields) -> Value {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
    let done = match text("action") {
        "list" => Ok(None),
        "add" => keys.add(text("path")).map(Some),
        "remove" => keys.remove(text("path")).map(|()| None),
        other => Err(format!("'{other}' is not an action: list, add or remove.")),
    };
    match done.and_then(|added| Ok((added, keys.names()?))) {
        Ok((added, names)) => {
            let mut out = json!({"ok": true, "keys": names});
            if let Some(name) = added {
                out["name"] = name.into();
            }
            out
        }
        Err(why) => refusal("invalid", why, None),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::super::fake::Podman;
    use super::super::secrets::tests::{build, Dir, FakeGuest, MemVault};
    use super::super::secrets::{files, stage_files, Saved};
    use super::*;

    /// `body` in a key file's frame. The frame is put together here, so no text in this file
    /// looks like a real key to the security check.
    fn framed(kind: &str, body: &str) -> String {
        format!("-----BEGIN {kind}-----{body}-----END {kind}-----")
    }

    /// An OpenSSH key file's outside with `cipher`; no real key in it.
    fn openssh(cipher: &str) -> String {
        let mut bytes = b"openssh-key-v1\0".to_vec();
        bytes.extend((cipher.len() as u32).to_be_bytes());
        bytes.extend(cipher.as_bytes());
        bytes.extend([7u8; 60]);
        framed("OPENSSH PRIVATE KEY", &format!("\r\n{}\r\n", base64::engine::general_purpose::STANDARD.encode(bytes))) + "\r\n"
    }

    fn with_key(dir: &Dir) -> (Keys, String) {
        let file = dir.0.join("id_ed25519");
        std::fs::write(&file, openssh("none")).unwrap();
        let keys = Keys::new(dir.0.join("saved"));
        let name = keys.add(&file.to_string_lossy()).unwrap();
        (keys, name)
    }

    fn options(name: &str) -> Options {
        Options { ssh: Some(name.into()), ..Default::default() }
    }

    fn no_secrets(dir: &Dir) -> Saved {
        Saved::new(dir.0.join("secrets"), Box::new(MemVault::default()))
    }

    #[test]
    fn the_key_is_gone_after_a_failed_build() {
        let dir = Dir::new();
        let (keys, name) = with_key(&dir);
        let guest = Arc::new(FakeGuest::default());
        let staged = stage_files(guest.clone(), files(&options(&name), &no_secrets(&dir), &keys).unwrap()).unwrap();
        assert_eq!(guest.folders.lock().unwrap().values().next().unwrap(), &["ssh-key"]);
        let args = staged.fill(args(&options(&name)).unwrap());
        assert!(args[1].starts_with("default=/run/user/1000/ducky-files-") && args[1].ends_with("/ssh-key"), "{args:?}");
        assert!(build(&Podman::with("", 1), options(&name)).error.is_some());
        drop(staged);
        assert!(guest.folders.lock().unwrap().is_empty());
        // The person's own file stays.
        assert!(dir.0.join("id_ed25519").is_file());
    }

    #[test]
    fn an_agent_can_only_use_a_key_the_person_saved() {
        let dir = Dir::new();
        let (keys, name) = with_key(&dir);
        assert_eq!(name, "id_ed25519");
        let other = dir.0.join("other");
        std::fs::write(&other, openssh("none")).unwrap();
        for asked in ["other", &*other.to_string_lossy(), &*dir.0.join("id_ed25519").to_string_lossy(), ""] {
            let why = files(&options(asked), &no_secrets(&dir), &keys).err().unwrap();
            assert!(why.contains("no saved SSH key"), "{why}");
        }
        assert!(files(&options(&name), &no_secrets(&dir), &keys).is_ok());
        keys.remove(&name).unwrap();
        assert!(files(&options(&name), &no_secrets(&dir), &keys).is_err());
    }

    #[test]
    fn a_build_with_a_key_runs_in_the_vm() {
        assert!(options("id_ed25519").client_in_vm());
        assert_eq!(args(&options("id_ed25519")).unwrap(), ["--ssh", "default=@DUCKY_BUILD_FILES@/ssh-key"]);
        assert!(args(&Options::default()).unwrap().is_empty());
    }

    #[test]
    fn a_key_with_a_passphrase_is_refused() {
        let locked = [
            openssh("aes256-ctr"),
            framed("ENCRYPTED PRIVATE KEY", "\nAAAA\n") + "\n",
            framed("RSA PRIVATE KEY", "\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,00\n\nAAAA\n") + "\n",
        ];
        for text in &locked {
            assert_eq!(check(text).unwrap_err(), PASSPHRASE);
        }
        assert!(check(&openssh("none")).is_ok_and(|key| !key.expose().contains('\r') && key.expose().ends_with("KEY-----\n")));
    }

    #[test]
    fn only_one_private_key_file_is_taken() {
        let dir = Dir::new();
        let (keys, _) = with_key(&dir);
        assert!(check("ssh-ed25519 AAAA me").unwrap_err().contains(".pub"));
        assert!(check("PuTTY-User-Key-File-3: ssh-ed25519").unwrap_err().contains("PuTTY"));
        assert!(keys.add(&dir.0.to_string_lossy()).unwrap_err().contains("not a folder"));
        assert!(keys.add("id_ed25519").is_err());
        // The same file keeps its name; one of the same name elsewhere gets its own.
        assert_eq!(keys.add(&dir.0.join("id_ed25519").to_string_lossy()).unwrap(), "id_ed25519");
        std::fs::create_dir_all(dir.0.join("work")).unwrap();
        std::fs::write(dir.0.join("work").join("id_ed25519"), openssh("none")).unwrap();
        let reply = answer(&keys, json!({"action": "add", "path": dir.0.join("work").join("id_ed25519")}).as_object().unwrap());
        assert_eq!(reply, json!({"ok": true, "name": "id_ed25519-2", "keys": ["id_ed25519", "id_ed25519-2"]}));
    }
}
