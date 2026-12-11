//! The person's AI file denials (`backend/workspace/ai_ignore.py`), checked before any
//! byte is read or any disk change. No negation rules: an AI never unignores a path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use serde_json::{Map, Value};

use super::paths::{abs_path, normcase, real_path};

pub const BUILTIN_RULES: [&str; 2] = [".env", ".env.*"];
pub const DENIED: &str = "AI_FILE_IGNORED: access denied by the user's AI ignore list.";
pub const POLICY_UNAVAILABLE: &str = "AI_FILE_POLICY_UNAVAILABLE: access refused.";
pub const PROTECTED: &str = "AI_FILE_PROTECTION: AI cannot modify its installed enforcement code or app data.";

/// `normalize_rules`: the person's rules, checked and deduplicated.
pub fn normalize_rules(value: &Value) -> Result<Vec<String>, String> {
    let list = value.as_array().filter(|items| items.iter().all(Value::is_string)).ok_or("AI ignore rules must be a list of paths or patterns.")?;
    if list.len() > 500 {
        return Err("At most 500 AI ignore rules are allowed.".into());
    }
    let mut out: Vec<String> = Vec::new();
    for raw in list.iter().filter_map(Value::as_str) {
        let rule = raw.trim().replace('\\', "/");
        if rule.is_empty() || rule.starts_with('#') {
            continue;
        }
        if rule.chars().count() > 2048 || rule.contains(['\0', '\n', '\r']) {
            return Err("Invalid AI ignore rule.".into());
        }
        if rule.starts_with('!') {
            return Err("AI ignore rules cannot use ! to allow access.".into());
        }
        if rule.split('/').any(|part| part == "..") {
            return Err("AI ignore rules cannot contain parent traversal.".into());
        }
        if !out.contains(&rule) {
            out.push(rule);
        }
    }
    Ok(out)
}

/// Windows names are case-insensitive, and trailing dots and spaces alias the same name.
fn normal(path: &str) -> String {
    path.replace('\\', "/").split('/').map(|part| caseless::default_case_fold_str(part.trim_end_matches([' ', '.']))).collect::<Vec<_>>().join("/")
}

/// Each pattern's regex, compiled once (`lanes::compile_glob` keeps its globs the same way),
/// shared through an `Arc`: a cloned `Regex` starts an empty match-cache pool of its own.
/// Dec 10 2026: compiled again for every path part of every check, a load of three long
/// chats allocated 6.6 GB here (each row's attachments are checked).
/// ponytail: emptied whole past [`COMPILED_MAX`]; the rules are 500 at most, 3 forms each.
static COMPILED: LazyLock<Mutex<HashMap<String, Option<Arc<Regex>>>>> = LazyLock::new(Default::default);
const COMPILED_MAX: usize = 4096;

/// `fnmatch.fnmatchcase`: `name` against `pattern` (see [`translate`]).
fn fnmatch(name: &str, pattern: &str) -> bool {
    let kept = COMPILED.lock().unwrap_or_else(|e| e.into_inner()).get(pattern).cloned();
    let re = kept.unwrap_or_else(|| {
        let re = Regex::new(&translate(pattern)).ok().map(Arc::new);
        let mut compiled = COMPILED.lock().unwrap_or_else(|e| e.into_inner());
        if compiled.len() >= COMPILED_MAX {
            compiled.clear();
        }
        compiled.insert(pattern.to_string(), re.clone());
        re
    });
    re.is_some_and(|re| re.is_match(name))
}

/// `fnmatch.translate`: `*` and `?` cross `/` here, `[...]` / `[!...]` are sets.
fn translate(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::from("(?s)^");
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            '[' => {
                let mut j = i;
                if j < chars.len() && chars[j] == '!' {
                    j += 1;
                }
                if j < chars.len() && chars[j] == ']' {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j >= chars.len() {
                    out.push_str("\\[");
                    continue;
                }
                let body: String = chars[i..j].iter().collect();
                i = j + 1;
                let (negate, body) = match body.strip_prefix('!') {
                    Some(rest) => (true, rest.to_string()),
                    None => (false, body),
                };
                let body = body.replace('\\', "\\\\").replace('[', "\\[").replace('&', "\\&").replace('~', "\\~").replace('|', "\\|");
                out.push('[');
                if negate {
                    out.push('^');
                } else if body.starts_with('^') {
                    out.push('\\');
                }
                out.push_str(&body);
                out.push(']');
            }
            other => out.push_str(&regex::escape(&other.to_string())),
        }
    }
    out.push('$');
    out
}

fn matches(path: &str, rule: &str) -> bool {
    let (path, rule) = (normal(path), normal(rule).trim_end_matches('/').to_string());
    let parts: Vec<&str> = path.split('/').collect();
    if !rule.contains('/') {
        return parts.iter().any(|part| fnmatch(part, &rule));
    }
    let mut variants = vec![rule.clone(), rule.replace("/**/", "/")];
    if let Some(rest) = rule.strip_prefix("**/") {
        variants.push(rest.to_string());
    }
    (1..=parts.len()).map(|n| parts[..n].join("/")).any(|prefix| variants.iter().any(|v| fnmatch(&prefix, v)))
}

/// `path` relative to `root` when inside it (both absolute), else None.
fn inside(path: &str, root: &str) -> Option<String> {
    let sep = std::path::MAIN_SEPARATOR;
    let (folded, base) = (normcase(path), normcase(root).trim_end_matches(['\\', '/']).to_string());
    if folded == base {
        return Some(".".into());
    }
    folded.starts_with(&format!("{base}{sep}")).then(|| path[base.len() + 1..].to_string())
}

/// `ntpath.splitdrive`'s tail: what follows `C:` or `\\server\share`.
fn drive_tail(path: &str) -> &str {
    let p = path.replace('/', "\\");
    if p.starts_with("\\\\") && !p.starts_with("\\\\\\") {
        let mut seps = p.match_indices('\\').map(|(i, _)| i).skip(2);
        if let (Some(_), next) = (seps.next(), seps.next()) {
            return &path[next.unwrap_or(path.len())..];
        }
    }
    if path.len() > 1 && path.as_bytes()[1] == b':' { &path[2..] } else { path }
}

/// More than one name for the same file: a hard link can hide a protected name.
#[allow(clippy::disallowed_methods)]
fn links(path: &Path) -> std::io::Result<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
        let file = std::fs::File::open(path)?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open for the call and `info` is a valid out pointer.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(u64::from(info.nNumberOfLinks))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(std::fs::metadata(path)?.nlink())
    }
}

/// The rules, the person's projects they are also read against, and strict mode.
#[derive(Clone, Debug, Default)]
pub struct IgnorePolicy {
    pub rules: Vec<String>,
    pub roots: Vec<PathBuf>,
    pub strict: bool,
    real_roots: Vec<String>,
}

impl IgnorePolicy {
    pub fn new(rules: Vec<String>, roots: Vec<PathBuf>, strict: bool) -> Self {
        let mut real_roots: Vec<String> = Vec::new();
        for root in roots.iter().filter(|root| !root.as_os_str().is_empty()) {
            let real = real_path(root).to_string_lossy().into_owned();
            if !real_roots.contains(&real) {
                real_roots.push(real);
            }
        }
        IgnorePolicy { rules, roots, strict, real_roots }
    }

    /// `current_policy`: built from the saved settings. Fails closed.
    pub fn from_settings(settings: &Map<String, Value>, roots: Vec<PathBuf>) -> Result<Self, String> {
        let patterns = settings.get("ai_ignore_patterns").cloned().unwrap_or(Value::Array(Vec::new()));
        let mut rules: Vec<String> = BUILTIN_RULES.iter().map(|rule| rule.to_string()).collect();
        rules.extend(normalize_rules(&patterns).map_err(|_| POLICY_UNAVAILABLE.to_string())?);
        // The policy's own storage is never an AI's to edit.
        let data = crate::app_data_dir();
        rules.push(data.join("panel_settings.json").to_string_lossy().replace('\\', "/"));
        rules.push(format!("{}*", data.join("ducky.db").to_string_lossy().replace('\\', "/")));
        let strict = settings.get("ai_ignore_strict").and_then(Value::as_bool).unwrap_or(false);
        let mut all_roots: Vec<PathBuf> = settings.get("uefn_project_root").and_then(Value::as_str).filter(|root| !root.is_empty()).map(PathBuf::from).into_iter().collect();
        all_roots.extend(roots);
        Ok(IgnorePolicy::new(rules, all_roots, strict))
    }

    /// A rule names the path, by itself or relative to a project.
    fn named(&self, lexical: &str, canonical: &str) -> bool {
        let mut candidates = vec![lexical.to_string(), canonical.to_string()];
        for root in &self.real_roots {
            for candidate in [lexical, canonical] {
                if let Some(rel) = inside(candidate, root) {
                    candidates.push(rel);
                }
            }
        }
        // Alternate data streams can alias a protected file (`.env::$DATA`).
        if candidates.iter().any(|candidate| drive_tail(candidate).contains(':')) {
            return true;
        }
        candidates.iter().any(|candidate| self.rules.iter().any(|rule| matches(candidate, rule)))
    }

    pub fn denied(&self, path: &Path) -> bool {
        let lexical = abs_path(path);
        let canonical = real_path(&lexical);
        if self.named(&lexical.to_string_lossy(), &canonical.to_string_lossy()) {
            return true;
        }
        canonical.is_file() && links(&canonical).map_or(true, |n| n > 1)
    }

    /// Attachment names may be relative to a project rather than to this process.
    pub fn denied_hint(&self, path: &str) -> bool {
        if self.denied(Path::new(path)) {
            return true;
        }
        if Path::new(path).is_absolute() {
            return false;
        }
        let bare = !path.contains(['/', '\\']);
        self.roots.iter().any(|root| {
            let joined = root.join(path);
            if bare && !root.as_os_str().is_empty() && joined.symlink_metadata().is_err() {
                self.named(&abs_path(&joined).to_string_lossy(), &real_path(root).join(path).to_string_lossy())
            } else {
                self.denied(&joined)
            }
        })
    }

    pub fn require(&self, path: &Path) -> Result<(), String> {
        if self.denied(path) { Err(DENIED.into()) } else { Ok(()) }
    }
}

/// What strict mode keeps out of an AI's reach: Ducky's installed folder and its data.
pub fn protected_roots() -> Vec<PathBuf> {
    let installed = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    installed.into_iter().chain([crate::app_data_dir()]).collect()
}

/// `require_ai_mutation`.
pub fn require_ai_mutation(policy: &IgnorePolicy, protected: &[PathBuf], path: &Path) -> Result<(), String> {
    policy.require(path)?;
    if policy.strict {
        let full = real_path(path);
        if protected.iter().any(|root| super::paths::rel_from_root(&full, root).is_some()) {
            return Err(PROTECTED.into());
        }
    }
    Ok(())
}

/// `require_ai_path_operation`: a whole folder is refused when anything in it is.
#[allow(clippy::disallowed_methods)]
pub fn require_ai_path_operation(policy: &IgnorePolicy, protected: &[PathBuf], source: &Path, destination: Option<&Path>) -> Result<(), String> {
    require_ai_mutation(policy, protected, source)?;
    if let Some(destination) = destination {
        require_ai_mutation(policy, protected, destination)?;
    }
    if !source.is_dir() {
        return Ok(());
    }
    let mut folders = vec![source.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).map_err(|_| POLICY_UNAVAILABLE.to_string())? {
            let full = entry.map_err(|_| POLICY_UNAVAILABLE.to_string())?.path();
            require_ai_mutation(policy, protected, &full)?;
            let kind = full.symlink_metadata().map_err(|_| POLICY_UNAVAILABLE.to_string())?.file_type();
            if kind.is_symlink() && full.is_dir() {
                return Err(DENIED.into());
            }
            if let Some(destination) = destination {
                let rest = full.strip_prefix(source).unwrap_or(&full);
                require_ai_mutation(policy, protected, &destination.join(rest))?;
            }
            if kind.is_dir() {
                folders.push(full);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rules_are_checked() {
        assert_eq!(normalize_rules(&json!([" a\\b ", "#x", "", "a/b"])).unwrap(), vec!["a/b"]);
        assert_eq!(normalize_rules(&json!(["!x"])).unwrap_err(), "AI ignore rules cannot use ! to allow access.");
        assert_eq!(normalize_rules(&json!(["a/../b"])).unwrap_err(), "AI ignore rules cannot contain parent traversal.");
        assert_eq!(normalize_rules(&json!("x")).unwrap_err(), "AI ignore rules must be a list of paths or patterns.");
        assert!(normalize_rules(&json!(vec!["x"; 501])).is_err());
    }

    #[test]
    fn rules_match_as_python_does() {
        assert!(matches("C:/p/.env", ".env"));
        assert!(matches("C:/p/.ENV. ", ".env"));
        assert!(matches("C:/p/.env.local", ".env.*"));
        assert!(!matches("C:/p/env", ".env"));
        assert!(matches("Content/Secret/a.verse", "Content/Secret"));
        assert!(matches("x/Content/Secret/a.verse", "**/Secret"));
        assert!(matches("Content/a/b/key.pem", "Content/**/*.pem"));
        assert!(matches("Content/key.pem", "Content/**/*.pem"));
        assert!(fnmatch("a1", "a[0-9]") && !fnmatch("ab", "a[!b]") && fnmatch("a[", "a["));
    }

    #[test]
    fn each_pattern_is_compiled_once() {
        let pattern = "once-[0-9].pem";
        for n in 0..50 {
            assert_eq!(fnmatch(&format!("once-{n}.pem"), pattern), n < 10);
        }
        let kept = COMPILED.lock().unwrap().get(pattern).cloned().flatten().expect("kept compiled");
        assert_eq!(kept.as_str(), translate(pattern));
        assert!(fnmatch("once-7.pem", pattern));
        let again = COMPILED.lock().unwrap().get(pattern).cloned().flatten().expect("still kept");
        assert!(Arc::ptr_eq(&kept, &again), "one shared regex, no copy per check");
        // A pattern that is no regex is remembered as one that matches nothing.
        assert!(!fnmatch("x", "[z-a]"));
        assert!(matches!(COMPILED.lock().unwrap().get("[z-a]"), Some(None)));
    }

    #[test]
    fn data_streams_and_rules_are_denied() {
        let root = std::env::temp_dir().join(format!("ducky-ignore-{}", std::process::id()));
        let policy = IgnorePolicy::new(BUILTIN_RULES.iter().map(|r| r.to_string()).chain(["Content/Private".into()]).collect(), vec![root.clone()], false);
        assert!(policy.denied(&root.join(".env")));
        assert!(policy.denied(&root.join("a.verse:secret")));
        assert!(policy.denied(&root.join("Content/Private/a.verse")));
        assert!(!policy.denied(&root.join("Content/a.verse")));
        assert!(policy.denied_hint("Content/Private/a.verse"));
        assert_eq!(policy.require(&root.join(".env")), Err(DENIED.into()));
    }

    #[test]
    fn strict_mode_protects_the_app_data() {
        let policy = IgnorePolicy::new(Vec::new(), Vec::new(), true);
        let data = std::env::temp_dir().join(format!("ducky-data-{}", std::process::id()));
        assert_eq!(require_ai_mutation(&policy, std::slice::from_ref(&data), &data.join("x.json")), Err(PROTECTED.into()));
        let loose = IgnorePolicy::new(Vec::new(), Vec::new(), false);
        assert_eq!(require_ai_mutation(&loose, std::slice::from_ref(&data), &data.join("x.json")), Ok(()));
    }
}
