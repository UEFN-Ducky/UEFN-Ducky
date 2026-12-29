//! The company certificates the VM and its containers trust.
//!
//! A company's proxy that opens HTTPS signs with the company's own root. The PC trusts it, the
//! Linux VM doesn't, and each pull, `npm` and `pip` fails. Here the person sees the extra roots
//! this PC trusts (and any added from a file) and switches on the ones to use. Nothing is ever
//! used by itself, and only certificates are taken: a file with a private key is refused.

#![allow(clippy::disallowed_methods)] // files, the certificate store and the VM: only inside spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::panel::{refusal, unsupported};
use super::proxy::{into_each, vm_sh, RESTART_ENGINE};
use crate::api::Api;

type Fields = Map<String, Value>;

const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const END: &str = "-----END CERTIFICATE-----";
const MAX_FILE: u64 = 1024 * 1024;
/// The VM's whole list (its own roots and the ones switched on), for containers.
const VM_BUNDLE: &str = "/etc/ducky/ca-bundle.pem";
/// What common programs read instead of their own list. Each takes a whole list.
const VARIABLES: [&str; 6] = ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "PIP_CERT", "CURL_CA_BUNDLE", "NODE_EXTRA_CA_CERTS", "GIT_SSL_CAINFO"];

// ---------------------------------------------------------------- one certificate

#[derive(Clone, Debug, PartialEq, Eq)]
struct Cert {
    /// SHA-256 of the certificate, in hex.
    id: String,
    name: String,
    /// The last day, `2031-05-01`.
    until: String,
    der: Vec<u8>,
}

/// One DER element: its tag, its content and what follows it.
fn element(der: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = der.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = if first < 0x80 {
        (first as usize, rest)
    } else {
        let count = (first & 0x7F) as usize;
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        (rest[..count].iter().fold(0usize, |sum, byte| (sum << 8) | *byte as usize), &rest[count..])
    };
    (rest.len() >= len).then(|| (tag, &rest[..len], &rest[len..]))
}

/// The common name of an X.509 name, else its organisation's.
fn common_name(mut name: &[u8]) -> Option<String> {
    let (mut common, mut firm) = (None, None);
    while let Some((_, mut set, rest)) = element(name) {
        name = rest;
        while let Some((_, pair, more)) = element(set) {
            set = more;
            let Some((6, oid, value)) = element(pair) else { continue };
            let Some((kind, text, _)) = element(value) else { continue };
            let text = if kind == 0x1E {
                String::from_utf16_lossy(&text.chunks(2).filter(|two| two.len() == 2).map(|two| u16::from_be_bytes([two[0], two[1]])).collect::<Vec<_>>())
            } else {
                String::from_utf8_lossy(text).into_owned()
            };
            match oid {
                [0x55, 4, 3] => common = Some(text),
                [0x55, 4, 10] => firm = Some(text),
                _ => {}
            }
        }
    }
    common.or(firm).map(|text| text.chars().filter(|c| !c.is_control()).take(120).collect())
}

/// `310501…Z` (two-digit years) or `20310501…Z` as `2031-05-01`.
fn day(kind: u8, text: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(text).ok().filter(|text| text.is_ascii())?;
    let full = match kind {
        0x17 => format!("{}{text}", if text.get(..2)?.parse::<u32>().ok()? < 50 { "20" } else { "19" }),
        _ => text.to_string(),
    };
    Some(format!("{}-{}-{}", full.get(..4)?, full.get(4..6)?, full.get(6..8)?))
}

/// "Basic constraints" (2.5.29.19) with its CA word true. The word before it only says that the
/// extension is critical, which a website's certificate has too.
fn says_authority(cert: &[u8]) -> bool {
    let ca = |after: &[u8]| {
        let (mut tag, mut content, rest) = element(after)?;
        if tag == 1 {
            (tag, content, _) = element(rest)?;
        }
        if tag != 4 {
            return None;
        }
        let (0x30, limits, _) = element(content)? else { return None };
        let (1, [0xFF], _) = element(limits)? else { return None };
        Some(())
    };
    cert.windows(3).enumerate().any(|(at, three)| three == [0x55, 0x1D, 0x13] && ca(&cert[at + 3..]).is_some())
}

impl Cert {
    /// Reads what the list shows; None: no certificate of an authority.
    fn read(der: &[u8]) -> Option<Cert> {
        let (0x30, whole, after) = element(der)? else { return None };
        // Exactly one certificate, nothing behind it.
        if !after.is_empty() {
            return None;
        }
        let (0x30, mut rest, _) = element(whole)? else { return None };
        if let Some((0xA0, _, more)) = element(rest) {
            rest = more; // the version
        }
        let (_, _, rest) = element(rest)?; // the serial number
        let (_, _, rest) = element(rest)?; // the signature's kind
        let (_, issuer, rest) = element(rest)?;
        let (_, validity, rest) = element(rest)?;
        let (_, subject, _) = element(rest)?;
        let (_, _, until) = element(validity)?;
        let (kind, until, _) = element(until)?;
        // An authority says so, or is the old kind that signed itself.
        if !says_authority(whole) && issuer != subject {
            return None;
        }
        Some(Cert {
            id: Sha256::digest(der).iter().map(|byte| format!("{byte:02x}")).collect(),
            name: common_name(subject).filter(|name| !name.trim().is_empty()).unwrap_or_else(|| "Unnamed certificate".into()),
            until: day(kind, until)?,
            der: der.to_vec(),
        })
    }

    fn pem(&self) -> String {
        let body = base64::engine::general_purpose::STANDARD.encode(&self.der);
        let lines: Vec<&str> = body.as_bytes().chunks(64).filter_map(|line| std::str::from_utf8(line).ok()).collect();
        format!("{BEGIN}\n{}\n{END}\n", lines.join("\n"))
    }
}

/// The certificates of a file (PEM, one or many, or one DER). Never a private key.
fn read_file(bytes: &[u8]) -> Result<Vec<Cert>, String> {
    let text = String::from_utf8_lossy(bytes);
    if text.contains("PRIVATE KEY") {
        return Err("This file holds a private key. Ducky takes only certificates: export the certificate without its key.".into());
    }
    let none = || "No certificate of an authority is in this file. Ducky reads .pem, .crt and .cer files.".to_string();
    if !text.contains(BEGIN) {
        return Cert::read(bytes).map(|cert| vec![cert]).ok_or_else(none);
    }
    let certs: Vec<Cert> = pem_ders(&text).iter().filter_map(|der| Cert::read(der)).collect();
    if certs.is_empty() { Err(none()) } else { Ok(certs) }
}

fn pem_ders(text: &str) -> Vec<Vec<u8>> {
    text.split(BEGIN)
        .skip(1)
        .filter_map(|part| part.split_once(END))
        .filter_map(|(body, _)| base64::engine::general_purpose::STANDARD.decode(body.split_whitespace().collect::<String>()).ok())
        .collect()
}

// ---------------------------------------------------------------- this PC's extra roots

/// Every certificate of one of this account's stores (Windows adds the PC's and the
/// company policy's to it).
#[cfg(windows)]
fn windows_store(name: &str) -> Vec<Vec<u8>> {
    use windows_sys::Win32::Security::Cryptography::{CertCloseStore, CertEnumCertificatesInStore, CertOpenSystemStoreW};
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let mut all = Vec::new();
    unsafe {
        let store = CertOpenSystemStoreW(0, wide.as_ptr());
        if store.is_null() {
            return all;
        }
        let mut at = std::ptr::null_mut();
        loop {
            // Frees the one before it.
            at = CertEnumCertificatesInStore(store, at);
            if at.is_null() {
                break;
            }
            all.push(std::slice::from_raw_parts((*at).pbCertEncoded, (*at).cbCertEncoded as usize).to_vec());
        }
        CertCloseStore(store, 0);
    }
    all
}

/// The roots somebody added to this PC: not the ones Windows or the distribution ships.
#[cfg(windows)]
fn pc_extra() -> Vec<Cert> {
    // Windows keeps the public authorities it ships in AuthRoot, and its own few in Root.
    let shipped = windows_store("AuthRoot");
    let certs = windows_store("ROOT").into_iter().filter(|der| !shipped.contains(der)).filter_map(|der| Cert::read(&der));
    certs.filter(|cert| !cert.name.contains("Microsoft")).collect()
}

/// The keychains hold what was added to a Mac (by hand or by the company's profile); Apple's own
/// roots are in a store of their own. No keychain named: this account's list, the login one and
/// the system's. Only certificates are read, which asks for no password.
#[cfg(target_os = "macos")]
fn pc_extra() -> Vec<Cert> {
    let mut command = std::process::Command::new("/usr/bin/security");
    command.args(["find-certificate", "-a", "-p"]);
    let said = super::vm::engine::run_limited(command, Duration::from_secs(20)).map(|ran| ran.stdout).unwrap_or_default();
    mac_roots(&said)
}

/// The authorities in `security find-certificate -a -p`, each once, without the ones macOS puts
/// there itself (`com.apple.systemdefault`, Apple's developer authorities).
#[cfg(any(target_os = "macos", test))]
fn mac_roots(pems: &str) -> Vec<Cert> {
    let mut roots: Vec<Cert> = Vec::new();
    for cert in pem_ders(pems).iter().filter_map(|der| Cert::read(der)) {
        let apples = cert.name.starts_with("com.apple.") || cert.name.starts_with("Apple ") || cert.name.starts_with("Developer ID Certification");
        if !apples && !roots.iter().any(|known| known.id == cert.id) {
            roots.push(cert);
        }
    }
    roots
}

/// Where distributions keep the roots an administrator added.
#[cfg(not(any(windows, target_os = "macos")))]
fn pc_extra() -> Vec<Cert> {
    let folders = ["/usr/local/share/ca-certificates", "/etc/pki/ca-trust/source/anchors", "/etc/ca-certificates/trust-source/anchors"];
    let mut files: Vec<PathBuf> = Vec::new();
    for folder in folders {
        // One folder deep, as Debian's tool looks.
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(std::fs::read_dir(&path).into_iter().flatten().flatten().map(|inner| inner.path()));
            } else {
                files.push(path);
            }
        }
    }
    files.iter().filter_map(|file| std::fs::read(file).ok()).filter_map(|bytes| read_file(&bytes).ok()).flatten().collect()
}

/// This PC's whole list as PEM, for walled programs that read a file.
#[cfg(windows)]
fn pc_all() -> String {
    let ders: std::collections::BTreeSet<Vec<u8>> = windows_store("ROOT").into_iter().chain(windows_store("AuthRoot")).collect();
    ders.iter().filter_map(|der| Cert::read(der)).map(|cert| cert.pem()).collect()
}

#[cfg(not(windows))]
fn pc_all() -> String {
    ["/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"].iter().find_map(|file| std::fs::read_to_string(file).ok()).unwrap_or_default()
}

// ---------------------------------------------------------------- what is switched on

fn folder() -> PathBuf {
    crate::app_data_dir().join("sandbox").join("certs")
}

/// Added from a file: one `<id>.pem` each.
fn added(dir: &Path) -> Vec<Cert> {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|path| path.extension().is_some_and(|ext| ext == "pem"));
    files.filter_map(|path| std::fs::read(path).ok()).filter_map(|bytes| read_file(&bytes).ok()).flatten().collect()
}

fn switched_on(dir: &Path) -> Vec<String> {
    std::fs::read(dir.join("on.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

fn switch(dir: &Path, id: &str, on: bool) -> Result<(), String> {
    let mut ids = switched_on(dir);
    ids.retain(|other| other != id);
    if on {
        ids.push(id.to_string());
    }
    std::fs::create_dir_all(dir).and_then(|()| std::fs::write(dir.join("on.json"), json!(ids).to_string())).map_err(|error| error.to_string())
}

/// The PC's and the added ones, each once: (certificate, added from a file, on).
fn listed(dir: &Path, pc: Vec<Cert>) -> Vec<(Cert, bool, bool)> {
    let on = switched_on(dir);
    let mut all: Vec<(Cert, bool, bool)> = Vec::new();
    for (cert, from_file) in added(dir).into_iter().map(|cert| (cert, true)).chain(pc.into_iter().map(|cert| (cert, false))) {
        if !all.iter().any(|(other, _, _)| other.id == cert.id) {
            let on = on.contains(&cert.id);
            all.push((cert, from_file, on));
        }
    }
    all.sort_by(|a, b| (a.0.name.to_lowercase(), &a.0.id).cmp(&(b.0.name.to_lowercase(), &b.0.id)));
    all
}

/// Only what the person switched on and is still there. Reads no store while nothing is on.
fn in_use(dir: &Path, pc: impl FnOnce() -> Vec<Cert>) -> Vec<Cert> {
    if switched_on(dir).is_empty() {
        return Vec::new();
    }
    listed(dir, pc()).into_iter().filter(|(_, _, on)| *on).map(|(cert, _, _)| cert).collect()
}

/// For Ducky's own downloads: a root from a file is not in the PC's store.
pub async fn extra_roots() -> Vec<Vec<u8>> {
    tokio::task::spawn_blocking(|| in_use(&folder(), pc_extra).into_iter().map(|cert| cert.der).collect()).await.unwrap_or_default()
}

// ---------------------------------------------------------------- where they go

/// Root script: the certificates on stdin (none: take them out) become the VM's own trusted
/// ones, and the VM's whole list is copied for containers. The copy stays when the last one goes
/// out, as the plain list: containers made before still name it.
fn vm_script() -> String {
    format!(
        "set -e; if [ -d /etc/pki/ca-trust/source/anchors ]; then d=/etc/pki/ca-trust/source/anchors; up='update-ca-trust extract'; all=/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem; \
         elif [ -d /usr/local/share/ca-certificates ]; then d=/usr/local/share/ca-certificates; up=update-ca-certificates; all=/etc/ssl/certs/ca-certificates.crt; \
         else echo 'no list of trusted certificates was found' >&2; exit 3; fi; \
         umask 022; mkdir -p /etc/ducky; t=/etc/ducky/company.new; cat > \"$t\"; touch /etc/ducky/company.pem; \
         if cmp -s \"$t\" /etc/ducky/company.pem; then rm -f \"$t\"; exit 0; fi; \
         rm -f \"$d\"/ducky-company-*.crt; \
         awk -v d=\"$d\" '/{BEGIN}/ {{ n++ }} n {{ print > (d \"/ducky-company-\" n \".crt\") }}' \"$t\"; \
         $up >/dev/null; cp \"$all\" {VM_BUNDLE}; mv -f \"$t\" /etc/ducky/company.pem; echo ducky-certs-changed"
    )
}

/// The switched-on certificates into `machine` (or out of it). It is up. Blocks.
pub(super) fn put_into(machine: &super::vm::Machine) -> Result<(), String> {
    let pems: String = in_use(&folder(), pc_extra).iter().map(Cert::pem).collect();
    let said = vm_sh(machine, true, &vm_script(), pems.into_bytes(), Duration::from_secs(120))?;
    if said.contains("ducky-certs-changed") {
        // Podman reads the list once, at its start.
        vm_sh(machine, false, RESTART_ENGINE, Vec::new(), Duration::from_secs(60))?;
    }
    Ok(())
}

/// [`put_into`] every machine that is up. Ok(false): none is, and the next start does it
/// (`proxy::at_vm_start`).
pub async fn apply_to_vm() -> Result<bool, String> {
    tokio::task::spawn_blocking(|| into_each(put_into)).await.map_err(|error| error.to_string())?
}

fn variables(file: &str) -> Vec<(String, String)> {
    VARIABLES.iter().map(|name| (name.to_string(), file.to_string())).collect()
}

/// Extra words for `podman run` and `create` (boxes too): the list, read only, and the variables
/// that name it. Empty while nothing is on. Blocks.
pub fn run_flags() -> Vec<String> {
    run_flags_for(!in_use(&folder(), pc_extra).is_empty())
}

fn run_flags_for(any: bool) -> Vec<String> {
    if !any {
        return Vec::new();
    }
    let mut flags = vec![format!("--volume={VM_BUNDLE}:{VM_BUNDLE}:ro")];
    flags.extend(variables(VM_BUNDLE).into_iter().map(|(name, value)| format!("--env={name}={value}")));
    flags
}

/// The same for `podman build`. The variables are taken out of the image again: somewhere else
/// the file they name isn't there.
pub fn build_flags() -> Vec<String> {
    build_flags_for(!in_use(&folder(), pc_extra).is_empty())
}

fn build_flags_for(any: bool) -> Vec<String> {
    let mut flags = run_flags_for(any);
    if any {
        flags.extend(VARIABLES.iter().map(|name| format!("--unsetenv={name}")));
    }
    flags
}

/// The variables for a walled program on this PC, whose list is written into its sandbox.
/// Empty while nothing is on. Blocks.
pub fn walled_env(sandbox: &Path) -> Vec<(String, String)> {
    walled_env_for(sandbox, &in_use(&folder(), pc_extra), pc_all)
}

fn walled_env_for(sandbox: &Path, on: &[Cert], all: impl FnOnce() -> String) -> Vec<(String, String)> {
    let file = sandbox.join("home").join(".ducky-ca.pem");
    if on.is_empty() {
        let _ = std::fs::remove_file(&file);
        return Vec::new();
    }
    let text = format!("{}\n{}", all().trim_end(), on.iter().map(Cert::pem).collect::<String>());
    match std::fs::create_dir_all(sandbox.join("home")).and_then(|()| std::fs::write(&file, text)) {
        Ok(()) => variables(&file.to_string_lossy()),
        Err(_) => Vec::new(),
    }
}

// ---------------------------------------------------------------- the tab

fn answer(list: &[(Cert, bool, bool)], today: &str) -> Value {
    let certs: Vec<Value> = list
        .iter()
        .map(|(cert, from_file, on)| json!({"id": cert.id, "name": cert.name, "until": cert.until, "expired": cert.until.as_str() < today, "from_file": from_file, "on": on}))
        .collect();
    json!({"ok": true, "certs": certs})
}

/// Today as `2026-12-24` (UTC), by the usual days-to-date sum.
fn today() -> String {
    let days = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() / 86_400) as i64 + 719_468;
    let era = days / 146_097;
    let doe = days % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{month:02}-{:02}", yoe + era * 400 + i64::from(month <= 2), doy - (153 * mp + 2) / 5 + 1)
}

/// `add` (a file), `on`, `off` or `remove` (an added one). Ok(true): the VM's list changes.
fn change(dir: &Path, pc: Vec<Cert>, action: &str, id: &str) -> Result<bool, String> {
    if action == "add" {
        let size = std::fs::metadata(id).map_err(|error| format!("The file can't be read: {error}"))?.len();
        if size > MAX_FILE {
            return Err("This file is over 1 MB: that is not a certificate.".into());
        }
        let certs = read_file(&std::fs::read(id).map_err(|error| format!("The file can't be read: {error}"))?)?;
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        for cert in certs {
            // Written again from what was read: nothing else of the file is kept. Off, until switched on.
            std::fs::write(dir.join(format!("{}.pem", cert.id)), cert.pem()).map_err(|error| error.to_string())?;
        }
        return Ok(false);
    }
    let list = listed(dir, pc);
    let Some((cert, from_file, was_on)) = list.iter().find(|(cert, _, _)| cert.id == id) else {
        return Err("This certificate is no longer on this PC.".into());
    };
    match action {
        "remove" if !from_file => return Err("This certificate belongs to the PC. Switch it off instead.".into()),
        "remove" => std::fs::remove_file(dir.join(format!("{}.pem", cert.id))).map_err(|error| error.to_string())?,
        _ => {}
    }
    switch(dir, id, action == "on")?;
    Ok(*was_on != (action == "on"))
}

/// The tab's calls; `name` is the panel method. `action`: `list`, `add` (`id` is the picked
/// file's path), `on`, `off`, `remove`.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    let word = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let (action, id) = (word("action"), word("id"));
    if !matches!(action.as_str(), "list" | "add" | "on" | "off" | "remove") {
        return unsupported(name);
    }
    let changed = if action == "list" {
        Ok(Ok(false))
    } else {
        tokio::task::spawn_blocking(move || change(&folder(), pc_extra(), &action, &id)).await
    };
    let applied = match changed {
        Ok(Ok(true)) => apply_to_vm().await,
        Ok(Ok(false)) => Ok(true),
        Ok(Err(why)) => return refusal("invalid", why, None),
        Err(error) => return refusal("unknown", error.to_string(), None),
    };
    let mut out = tokio::task::spawn_blocking(|| answer(&listed(&folder(), pc_extra()), &today())).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None));
    match applied {
        Ok(true) => {}
        Ok(false) => out["note"] = json!("The Linux VM is off: it gets this at its next start."),
        Err(why) => out["note"] = json!(format!("Saved, but the Linux VM did not take it: {why}")),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
        let body = parts.concat();
        let mut out = vec![tag];
        if body.len() < 0x80 {
            out.push(body.len() as u8);
        } else {
            out.extend([0x82, (body.len() >> 8) as u8, body.len() as u8]);
        }
        out.extend(body);
        out
    }

    fn name(text: &str) -> Vec<u8> {
        der(0x30, &[&der(0x31, &[&der(0x30, &[&der(6, &[&[0x55, 4, 3]]), &der(0x0C, &[text.as_bytes()])])])])
    }

    /// A certificate's outline: enough for what the list reads. No real key or signature.
    fn cert(subject: &str, issuer: &str, ca: bool) -> Vec<u8> {
        let days = der(0x30, &[&der(0x17, &[b"210501000000Z"]), &der(0x17, &[b"310501000000Z"])]);
        // Critical either way; only an authority's holds the word.
        let word = if ca { der(1, &[&[0xFF]]) } else { Vec::new() };
        let limits = der(0x30, &[&der(6, &[&[0x55, 0x1D, 0x13]]), &der(1, &[&[0xFF]]), &der(4, &[&der(0x30, &[&word])])]);
        let extra = der(0xA3, &[&der(0x30, &[&limits])]);
        let inner = der(0x30, &[&der(0xA0, &[&der(2, &[&[2]])]), &der(2, &[&[7]]), &der(0x30, &[]), &name(issuer), &days, &name(subject), &der(0x30, &[]), &extra]);
        der(0x30, &[&inner, &der(0x30, &[]), &der(3, &[&[0]])])
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-certs-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_certificate_is_listed_with_its_name_and_end() {
        let read = Cert::read(&cert("Firm Root CA", "Firm Root CA", true)).unwrap();
        assert_eq!((read.name.as_str(), read.until.as_str(), read.id.len()), ("Firm Root CA", "2031-05-01", 64));
        assert!(Cert::read(&cert("Proxy CA", "Firm Root CA", true)).is_some(), "an authority below the root");
        assert!(Cert::read(&cert("www.firm", "Firm Root CA", false)).is_none(), "one website's certificate is no authority");
        for bad in [&b""[..], b"hello", &[0x30, 0x84, 0xFF, 0xFF, 0xFF, 0xFF], &[0x30, 0x03, 0x30, 0x7F, 0x00]] {
            assert!(Cert::read(bad).is_none());
        }
        assert_eq!(pem_ders(&read.pem()), std::slice::from_ref(&read.der));
    }

    #[test]
    fn a_macs_keychains_give_the_added_authorities_once() {
        let pem = |subject: &str, ca: bool| {
            let der = cert(subject, if ca { subject } else { "Somebody" }, ca);
            format!("{BEGIN}\n{}\n{END}\n", base64::engine::general_purpose::STANDARD.encode(der))
        };
        // The login keychain and the system's can both hold the company's.
        let said = [
            pem("Firm Root CA", true),
            pem("com.apple.systemdefault", true),
            pem("Apple Worldwide Developer Relations Certification Authority", true),
            pem("Developer ID Certification Authority", true),
            pem("me@firm", false),
            pem("Firm Root CA", true),
        ];
        assert_eq!(mac_roots(&said.concat()).iter().map(|cert| cert.name.as_str()).collect::<Vec<_>>(), ["Firm Root CA"]);
        assert!(mac_roots("").is_empty() && mac_roots("SecKeychainSearchCopyNext: The specified item could not be found.").is_empty());
    }

    #[test]
    fn a_file_with_a_private_key_is_refused() {
        let pem = Cert::read(&cert("Firm Root CA", "Firm Root CA", true)).unwrap().pem();
        for key in ["PRIVATE KEY", "RSA PRIVATE KEY", "ENCRYPTED PRIVATE KEY"] {
            let both = format!("{pem}-----BEGIN {key}-----\nAAAA\n-----END {key}-----\n");
            assert!(read_file(both.as_bytes()).unwrap_err().contains("private key"));
            let dir = scratch();
            let file = dir.join("both.txt");
            std::fs::write(&file, both).unwrap();
            assert!(change(&dir, Vec::new(), "add", &file.to_string_lossy()).is_err());
            assert!(added(&dir).is_empty(), "nothing of it is kept");
            let _ = std::fs::remove_dir_all(dir);
        }
        assert!(read_file(b"PK\x03\x04").is_err());
    }

    #[test]
    fn off_means_nothing_is_added() {
        let dir = scratch();
        let pc = || vec![Cert::read(&cert("Firm Root CA", "Firm Root CA", true)).unwrap()];
        let list = listed(&dir, pc());
        assert_eq!((list.len(), list[0].2), (1, false), "listed, and off");
        assert!(in_use(&dir, || panic!("no store is read while nothing is on")).is_empty());
        assert!(run_flags_for(false).is_empty() && build_flags_for(false).is_empty());
        assert!(walled_env_for(&dir, &[], || panic!("nothing is written")).is_empty());

        // From a file: kept, still off.
        let file = dir.join("firm.crt");
        std::fs::write(&file, cert("Other CA", "Other CA", true)).unwrap();
        assert_eq!(change(&dir, pc(), "add", &file.to_string_lossy()), Ok(false));
        let other = listed(&dir, pc()).into_iter().find(|(cert, _, _)| cert.name == "Other CA").unwrap();
        assert!(other.1 && !other.2 && in_use(&dir, pc).is_empty());

        // On, off, and out again.
        assert_eq!(change(&dir, pc(), "on", &other.0.id), Ok(true));
        assert_eq!(in_use(&dir, pc).len(), 1);
        assert_eq!(change(&dir, pc(), "off", &other.0.id), Ok(true));
        assert!(in_use(&dir, pc).is_empty());
        assert_eq!(change(&dir, pc(), "remove", &other.0.id), Ok(false));
        assert_eq!(listed(&dir, pc()).len(), 1);
        assert!(change(&dir, pc(), "remove", &pc()[0].id).unwrap_err().contains("belongs to the PC"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_switched_on_one_reaches_containers_builds_and_walled_programs() {
        let flags = run_flags_for(true);
        assert!(flags.contains(&format!("--volume={VM_BUNDLE}:{VM_BUNDLE}:ro")));
        assert!(flags.contains(&format!("--env=NODE_EXTRA_CA_CERTS={VM_BUNDLE}")));
        assert!(build_flags_for(true).contains(&"--unsetenv=SSL_CERT_FILE".to_string()));
        let (dir, one) = (scratch(), Cert::read(&cert("Firm Root CA", "Firm Root CA", true)).unwrap());
        let env = walled_env_for(&dir, std::slice::from_ref(&one), || "PC LIST\n".into());
        let file = &env.iter().find(|(name, _)| name == "PIP_CERT").unwrap().1;
        let text = std::fs::read_to_string(file).unwrap();
        assert!(text.starts_with("PC LIST\n-----BEGIN") && text.contains(&one.pem()), "the whole list, then the company's");
        assert!(walled_env_for(&dir, &[], String::new).is_empty() && !Path::new(file).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_vm_script_takes_the_certificates_on_stdin() {
        let script = vm_script();
        assert!(script.contains("awk -v d=\"$d\" '/-----BEGIN CERTIFICATE-----/ { n++ } n { print >"), "{script}");
        assert!(script.contains("rm -f \"$d\"/ducky-company-*.crt"), "the old ones go first");
        let day = today();
        assert!(day.len() == 10 && day.as_str() > "2026-01-01", "{day}");
    }
}
