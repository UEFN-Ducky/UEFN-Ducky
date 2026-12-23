//! UEFN under Proton or Wine on Linux (`backend/tools/uefn/proton.py`): the prefix it runs
//! in, paths as that prefix sees them, and the command that runs one of its programs
//! (`lore.exe`) there. First hit wins: Heroic (native, then Flatpak config) with its
//! per-game Wine or Proton, then Steam `compatdata` prefixes that hold an Epic
//! `Fortnite_Studio` manifest. An Epic manifest whose editor is on a drive the prefix
//! does not map stops the lookup with that refusal, as Python's `ValueError` does.

#![allow(clippy::disallowed_methods)] // sync file work only: async callers wrap it in spawn_blocking

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::api::project_paths::text;
use crate::store::pyjson::truthy;

const HEROIC_APPS: [&str; 2] = ["Fortnite_Studio", "Fortnite"];
/// The editor under a Fortnite install folder, shipping first.
const EDITORS: [&str; 2] = ["FortniteGame/Binaries/Win64/UnrealEditorFortnite-Win64-Shipping.exe", "Engine/Binaries/Win64/UnrealEditorFortnite.exe"];
const MANIFESTS: &str = "drive_c/ProgramData/Epic/EpicGamesLauncher/Data/Manifests";
const NOT_FOUND: &str = "Unreal Editor for Fortnite not found in a Heroic or Steam/Proton prefix. \
    Install Fortnite (UEFN) through Heroic, or add the Epic Games Launcher to Steam with Proton.";

/// `UefnPrefix`: where UEFN runs and what runs it.
pub struct Prefix {
    /// The Wine prefix (it has `drive_c`).
    pub pfx: PathBuf,
    /// `proton` or `wine`.
    pub runner: &'static str,
    /// The proton script or the wine program.
    pub bin: String,
    /// The editor, as a Linux path.
    pub exe: PathBuf,
    pub extra: Vec<String>,
    /// `STEAM_COMPAT_DATA_PATH` under Proton.
    pub compat: Option<PathBuf>,
    /// `heroic` or `steam`.
    pub source: &'static str,
}

impl Prefix {
    fn json(&self) -> Value {
        json!({"pfx": text(&self.pfx), "runner": self.runner, "bin": self.bin, "exe": text(&self.exe), "extra": self.extra,
               "compat": self.compat.as_deref().map(text), "source": self.source})
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").filter(|home| !home.is_empty()).map(PathBuf::from).unwrap_or_default()
}

/// `base` joined with `rest`'s parts, as `pathlib` spells it: no empty or `.` parts.
fn joined(base: PathBuf, rest: &str) -> PathBuf {
    rest.split('/').filter(|part| !part.is_empty() && *part != ".").fold(base, |path, part| path.join(part))
}

/// `C:\Program Files\X` is `<pfx>/drive_c/Program Files/X`, `Z:\home` is `/home`: through
/// the prefix's `dosdevices` links, as `winepath` reads them.
pub fn to_unix(pfx: &Path, windows: &str) -> Result<PathBuf, String> {
    let path = windows.replace('\\', "/");
    let mut chars = path.chars();
    let (Some(letter), Some(':')) = (chars.next(), chars.next()) else {
        return Ok(PathBuf::from(path));
    };
    let letter = letter.to_ascii_lowercase();
    // One part, not `.join("c:")`: on Windows a lone `c:` part is a drive and replaces the path.
    let link = pfx.join(format!("dosdevices/{letter}:"));
    let base = if link.exists() {
        link.canonicalize().unwrap_or(link)
    } else if letter == 'c' {
        pfx.join("drive_c")
    } else if letter == 'z' {
        PathBuf::from("/")
    } else {
        return Err(format!("drive {}: is not mapped in {}", letter.to_ascii_uppercase(), text(pfx)));
    };
    Ok(joined(base, chars.as_str()))
}

/// A Linux path as UEFN inside the prefix sees it: `C:` inside `drive_c`, else `Z:`.
pub fn to_windows(pfx: &Path, unix: &str) -> String {
    let parts = |path: &str| -> (bool, Vec<String>) {
        let path = path.replace('\\', "/");
        (path.starts_with('/'), path.split('/').filter(|part| !part.is_empty() && *part != ".").map(String::from).collect())
    };
    let (absolute, path) = parts(unix);
    let (drive_absolute, mut drive_c) = parts(&text(pfx));
    drive_c.push("drive_c".into());
    if absolute == drive_absolute && path.starts_with(&drive_c) {
        return format!("C:\\{}", path[drive_c.len()..].join("\\"));
    }
    format!("Z:{}{}", if absolute { "\\" } else { "" }, path.join("\\"))
}

fn read_json(path: &Path) -> Value {
    std::fs::read_to_string(path).ok().and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default()
}

/// `a or b`.
fn either<'a>(first: &'a Value, second: &'a Value) -> &'a Value {
    if truthy(first) { first } else { second }
}

/// The names in `folder` a `*` glob matches (no dot names), sorted.
fn listed(folder: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path())
        .filter(|path| path.file_name().is_some_and(|name| !name.to_string_lossy().starts_with('.'))).collect();
    found.sort();
    found
}

fn editor_on_root(root: &Path) -> Option<PathBuf> {
    EDITORS.iter().map(|rel| joined(root.to_path_buf(), rel)).find(|exe| exe.is_file())
}

fn heroic_dirs(home: &Path) -> Vec<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()).map_or_else(|| home.join(".config"), PathBuf::from);
    [config.join("heroic"), home.join(".var/app/com.heroicgameslauncher.hgl/config/heroic")].into_iter().filter(|dir| dir.is_dir()).collect()
}

fn heroic_prefix(heroic: &Path) -> Option<Prefix> {
    let installed = read_json(&heroic.join("legendaryConfig/legendary/installed.json"));
    let defaults = read_json(&heroic.join("config.json"))["defaultSettings"].clone();
    for app in HEROIC_APPS {
        let game = &installed[app];
        if !game.is_object() {
            continue;
        }
        let Some(exe) = editor_on_root(Path::new(game["install_path"].as_str().unwrap_or_default())) else {
            continue;
        };
        let config = read_json(&heroic.join("GamesConfig").join(format!("{app}.json")))[app].clone();
        let wine = either(&config["wineVersion"], &defaults["wineVersion"]);
        let prefix = either(&config["winePrefix"], &defaults["winePrefix"]).as_str().unwrap_or_default();
        let Some(bin) = wine["bin"].as_str().filter(|bin| !bin.is_empty() && !prefix.is_empty()) else {
            continue;
        };
        let proton = wine["type"].as_str() == Some("proton");
        // Heroic's Proton prefix is a compatdata folder; the Wine prefix is its pfx/.
        let compat = PathBuf::from(prefix);
        let pfx = if proton { compat.join("pfx") } else { compat.clone() };
        return Some(Prefix { pfx, runner: if proton { "proton" } else { "wine" }, bin: bin.into(), exe, extra: vec![], compat: proton.then_some(compat), source: "heroic" });
    }
    None
}

fn steam_roots(home: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![];
    for root in [home.join(".steam/steam"), home.join(".local/share/Steam"), home.join(".var/app/com.valvesoftware.Steam/data/Steam")] {
        let real = root.canonicalize().ok();
        if root.is_dir() && !out.iter().any(|seen| seen.canonicalize().ok() == real) {
            out.push(root);
        }
    }
    out
}

/// The Proton this compatdata was made by (`config_info`), else the newest installed.
fn proton_for(compat: &Path, steam: &Path) -> Option<String> {
    let made_by = std::fs::read_to_string(compat.join("config_info")).unwrap_or_default();
    let named = made_by.lines().filter_map(|line| line.split_once("/files/")).map(|(install, _)| Path::new(install).join("proton")).find(|proton| proton.is_file());
    if let Some(proton) = named {
        return Some(text(&proton));
    }
    let common = listed(&steam.join("steamapps/common")).into_iter().filter(|dir| dir.file_name().is_some_and(|name| name.to_string_lossy().starts_with("Proton")));
    let mut found: Vec<PathBuf> = common.chain(listed(&steam.join("compatibilitytools.d"))).map(|dir| dir.join("proton")).filter(|proton| proton.exists()).collect();
    found.sort_by_key(|proton| proton.parent().and_then(Path::file_name).map(|name| name.to_string_lossy().into_owned()));
    found.last().map(|proton| text(proton))
}

/// `fortnite_studio_launch_from_item`: Fortnite Studio's editor and arguments in one
/// Epic `.item`, never the game client's.
fn launch_item(raw: &str) -> Option<(String, Vec<String>)> {
    let item: Value = serde_json::from_str(raw).ok()?;
    let app = item["AppName"].as_str().unwrap_or_default();
    let display = item["DisplayName"].as_str().unwrap_or_default().to_lowercase();
    if app != "Fortnite_Studio" && !display.contains("unreal editor for fortnite") {
        return None;
    }
    let (place, exe) = (item["InstallLocation"].as_str().unwrap_or_default().trim(), item["LaunchExecutable"].as_str().unwrap_or_default().trim());
    if place.is_empty() || exe.is_empty() {
        return None;
    }
    Some((format!("{place}/{exe}"), split_args(item["LaunchCommand"].as_str().unwrap_or_default())))
}

/// `shlex.split(line, posix=False)`: words split at white space; a word that starts with a
/// quote runs to the closing quote, both kept.
fn split_args(line: &str) -> Vec<String> {
    let space = |ch: &char| matches!(ch, ' ' | '\t' | '\r' | '\n');
    let (mut out, mut chars) = (vec![], line.chars().peekable());
    loop {
        while chars.next_if(space).is_some() {}
        let Some(first) = chars.next() else { return out };
        let mut word = String::from(first);
        if first == '"' || first == '\'' {
            for ch in chars.by_ref() {
                word.push(ch);
                if ch == first {
                    break;
                }
            }
        } else {
            while let Some(ch) = chars.next_if(|ch| !space(ch)) {
                word.push(ch);
            }
        }
        out.push(word);
    }
}

fn steam_prefix(steam: &Path) -> Result<Option<Prefix>, String> {
    for pfx in listed(&steam.join("steamapps/compatdata")).into_iter().map(|dir| dir.join("pfx")).filter(|pfx| pfx.exists()) {
        let items = listed(&pfx.join(MANIFESTS)).into_iter().filter(|item| item.extension().is_some_and(|ext| ext == "item"));
        for (exe, extra) in items.filter_map(|item| launch_item(&std::fs::read_to_string(item).ok()?)) {
            let exe = to_unix(&pfx, &exe)?;
            let compat = pfx.parent().map(Path::to_path_buf).unwrap_or_default();
            if let Some(proton) = proton_for(&compat, steam).filter(|_| exe.is_file()) {
                return Ok(Some(Prefix { pfx, runner: "proton", bin: proton, exe, extra, compat: Some(compat), source: "steam" }));
            }
        }
    }
    Ok(None)
}

/// The prefix UEFN is installed in, for this `HOME`.
pub fn find_prefix(home: &Path) -> Result<Prefix, String> {
    if let Some(found) = heroic_dirs(home).iter().find_map(|heroic| heroic_prefix(heroic)) {
        return Ok(found);
    }
    for steam in steam_roots(home) {
        if let Some(found) = steam_prefix(&steam)? {
            return Ok(found);
        }
    }
    Err(NOT_FOUND.into())
}

/// A program UEFN ships beside its editor (`lore.exe`, `urc.exe`).
pub fn prefix_tool(pre: &Prefix, name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = pre.exe.parent().map(Path::to_path_buf).into_iter().collect();
    if let Some(install) = pre.exe.ancestors().nth(4).filter(|_| pre.exe.ancestors().count() > 4) {
        dirs.push(install.join("FortniteGame/Binaries/Win64"));
    }
    dirs.into_iter().map(|dir| dir.join(name)).find(|tool| tool.is_file())
}

/// The command line and the extra environment that run one Windows program in the prefix.
pub fn wine_command(pre: &Prefix, exe: &Path, args: Vec<String>) -> (Vec<String>, Vec<(String, String)>) {
    let mut command = vec![pre.bin.clone()];
    if pre.runner == "wine" {
        command.push(text(exe));
        command.extend(args);
        return (command, vec![("WINEPREFIX".into(), text(&pre.pfx))]);
    }
    command.extend(["run".to_string(), text(exe)]);
    command.extend(args);
    let compat = pre.compat.clone().or_else(|| pre.pfx.parent().map(Path::to_path_buf)).unwrap_or_default();
    let mut env = vec![("STEAM_COMPAT_DATA_PATH".to_string(), text(&compat))];
    if let Some(steam) = steam_roots(&home()).first() {
        env.push(("STEAM_COMPAT_CLIENT_INSTALL_PATH".into(), text(steam)));
    }
    (command, env)
}

/// `launch_command`: the editor started in its prefix, Epic's own arguments first, then
/// `-ValkyrieProject=` with the island as the prefix sees it.
pub fn launch_command(pre: &Prefix, project: Option<&Path>) -> (Vec<String>, Vec<(String, String)>) {
    let mut args: Vec<String> = pre.extra.iter().filter(|arg| !arg.trim().is_empty()).cloned().collect();
    if let Some(project) = project {
        args.push(format!("-ValkyrieProject={}", to_windows(&pre.pfx, &text(project))));
    }
    wine_command(pre, &pre.exe, args)
}

/// The editor's names as Wine shows them (argv[0] is the Windows program).
const EDITOR_NAMES: [&str; 2] = ["unrealeditorfortnite-win64-shipping.exe", "unrealeditorfortnite.exe"];

/// `uefn_pids`: the processes under `proc` whose argv[0] is the editor, never the proton or
/// wine wrapper that started it.
pub fn uefn_pids(proc: &Path) -> Vec<i32> {
    let mut pids: Vec<i32> = std::fs::read_dir(proc).into_iter().flatten().flatten()
        .filter_map(|entry| {
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
            let argv0 = String::from_utf8_lossy(cmdline.split(|byte| *byte == 0).next().unwrap_or_default()).replace('\\', "/");
            let name = argv0.rsplit('/').next().unwrap_or_default().to_lowercase();
            EDITOR_NAMES.contains(&name.as_str()).then_some(pid)
        })
        .collect();
    pids.sort_unstable();
    pids
}

/// `lore_wine_command`: `lore.exe -P --repository <root> <args>` in UEFN's prefix, the
/// island as the prefix sees it. `LORE_CLI_LOCATION` names another `lore.exe`.
pub fn lore_command(root: &str, args: &[&str]) -> Result<(Vec<String>, Vec<(String, String)>), String> {
    let pre = find_prefix(&home())?;
    let named = std::env::var("LORE_CLI_LOCATION").unwrap_or_default();
    let named = Some(PathBuf::from(named.trim())).filter(|named| !named.as_os_str().is_empty() && named.is_file());
    let exe = named.or_else(|| prefix_tool(&pre, "lore.exe")).ok_or_else(|| format!("lore.exe not found beside {} — set LORE_CLI_LOCATION", text(&pre.exe)))?;
    let island = to_windows(&pre.pfx, root);
    let full = ["-P", "--repository", island.as_str()].iter().chain(args).map(|arg| arg.to_string()).collect();
    Ok(wine_command(&pre, &exe, full))
}

/// For the tests that compare these with Python's: `find` (the prefix for `HOME`) and
/// `lore_command` (`{root, args}`).
pub fn probe(what: &str, body: &Value) -> Value {
    match what {
        "find" => find_prefix(&home()).map_or_else(|error| json!({"error": error}), |pre| pre.json()),
        "lore_command" => {
            let args: Vec<&str> = body["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            match lore_command(body["root"].as_str().unwrap_or_default(), &args) {
                Ok((command, env)) => json!({"command": command, "env": env.into_iter().map(|(key, value)| (key, Value::String(value))).collect::<serde_json::Map<String, Value>>()}),
                Err(error) => json!({"error": error}),
            }
        }
        _ => json!({"error": format!("no proton probe {what}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_map_both_ways_through_the_prefix() {
        let pfx = Path::new("/h/pfx");
        assert_eq!(to_windows(pfx, "/h/pfx/drive_c/Users/x"), "C:\\Users\\x");
        assert_eq!(to_windows(pfx, "/home/a//b/"), "Z:\\home\\a\\b");
        assert_eq!(to_unix(pfx, "C:\\Program Files\\X").unwrap(), PathBuf::from("/h/pfx/drive_c/Program Files/X"));
        assert_eq!(to_unix(pfx, "Z:\\home\\a").unwrap(), PathBuf::from("/home/a"));
        assert!(to_unix(pfx, "D:\\x").unwrap_err().starts_with("drive D: is not mapped"));
        assert_eq!(to_unix(pfx, "rel/x").unwrap(), PathBuf::from("rel/x"));
    }

    #[test]
    fn the_editor_starts_in_its_prefix_on_the_island_as_the_old_app_started_it() {
        let pre = Prefix {
            pfx: PathBuf::from("/h/compat/pfx"),
            runner: "proton",
            bin: "/s/Proton 9/proton".into(),
            exe: PathBuf::from("/h/compat/pfx/drive_c/Epic/Fortnite/FortniteGame/Binaries/Win64/UnrealEditorFortnite-Win64-Shipping.exe"),
            extra: vec!["-epicapp=Fortnite_Studio".into(), " ".into()],
            compat: Some(PathBuf::from("/h/compat")),
            source: "steam",
        };
        let (command, env) = launch_command(&pre, Some(Path::new("/home/me/Islands/Isle/Isle.uefnproject")));
        let exe = text(&pre.exe);
        assert_eq!(command, ["/s/Proton 9/proton", "run", exe.as_str(), "-epicapp=Fortnite_Studio", "-ValkyrieProject=Z:\\home\\me\\Islands\\Isle\\Isle.uefnproject"]);
        assert_eq!(env[0], ("STEAM_COMPAT_DATA_PATH".to_string(), "/h/compat".to_string()));
        // An island inside the prefix is on its C: drive.
        let (command, _) = launch_command(&pre, Some(Path::new("/h/compat/pfx/drive_c/users/me/Isle.uefnproject")));
        assert_eq!(command.last().unwrap(), "-ValkyrieProject=C:\\users\\me\\Isle.uefnproject");
        // No island: the editor alone.
        assert_eq!(launch_command(&pre, None).0, ["/s/Proton 9/proton", "run", exe.as_str(), "-epicapp=Fortnite_Studio"]);
    }

    #[test]
    fn no_prefix_says_what_is_missing() {
        let home = std::env::temp_dir().join(format!("proton-none-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(find_prefix(&home).err().as_deref(), Some(NOT_FOUND));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn only_the_editor_counts_as_running_never_its_wrapper() {
        let proc = std::env::temp_dir().join(format!("proton-proc-{}", std::process::id()));
        let task = |pid: &str, cmdline: &[u8]| {
            std::fs::create_dir_all(proc.join(pid)).unwrap();
            std::fs::write(proc.join(pid).join("cmdline"), cmdline).unwrap();
        };
        task("40", b"Z:\\h\\FortniteGame\\Binaries\\Win64\\UnrealEditorFortnite-Win64-Shipping.exe\0-ValkyrieProject=x\0");
        task("7", b"C:\\E\\Engine\\Binaries\\Win64\\UnrealEditorFortnite.exe\0");
        task("12", b"/s/proton\0run\0UnrealEditorFortnite.exe\0");
        task("self", b"UnrealEditorFortnite.exe\0");
        assert_eq!(uefn_pids(&proc), [7, 40]);
        let _ = std::fs::remove_dir_all(&proc);
        assert!(uefn_pids(&proc).is_empty());
    }

    #[test]
    fn launch_arguments_split_like_shlex_without_posix() {
        assert_eq!(split_args(r#" -a  "b c"d  'e' "#), ["-a", "\"b c\"", "d", "'e'"]);
        assert!(split_args("").is_empty());
    }

    #[test]
    fn a_manifest_names_the_studio_editor_only() {
        let item = json!({"AppName": "Fortnite_Studio", "InstallLocation": "C:\\E\\Fortnite", "LaunchExecutable": "FortniteGame/x.exe", "LaunchCommand": "-a"});
        assert_eq!(launch_item(&item.to_string()), Some(("C:\\E\\Fortnite/FortniteGame/x.exe".into(), vec!["-a".into()])));
        assert_eq!(launch_item(&json!({"AppName": "Fortnite", "InstallLocation": "C:\\x", "LaunchExecutable": "y"}).to_string()), None);
    }

    #[test]
    fn a_heroic_wine_prefix_runs_a_program_with_its_prefix_named() {
        let home = std::env::temp_dir().join(format!("proton-test-{}", std::process::id()));
        let heroic = home.join(".config/heroic");
        let install = home.join("Games/Fortnite");
        let editor = install.join(EDITORS[1]);
        std::fs::create_dir_all(editor.parent().unwrap()).unwrap();
        std::fs::write(&editor, "").unwrap();
        std::fs::create_dir_all(heroic.join("legendaryConfig/legendary")).unwrap();
        std::fs::write(heroic.join("legendaryConfig/legendary/installed.json"), json!({"Fortnite": {"install_path": text(&install)}}).to_string()).unwrap();
        std::fs::write(heroic.join("config.json"), json!({"defaultSettings": {"wineVersion": {"bin": "/w/wine", "type": "wine"}, "winePrefix": "/w/pfx"}}).to_string()).unwrap();
        let found = heroic_prefix(&heroic).expect("the Heroic prefix");
        assert_eq!((found.runner, found.bin.as_str(), found.exe.clone(), found.source), ("wine", "/w/wine", editor, "heroic"));
        let (command, env) = wine_command(&found, Path::new("/x/lore.exe"), vec!["-P".into()]);
        assert_eq!((command, env), (vec!["/w/wine".to_string(), "/x/lore.exe".into(), "-P".into()], vec![("WINEPREFIX".to_string(), "/w/pfx".to_string())]));
        let _ = std::fs::remove_dir_all(&home);
    }
}
