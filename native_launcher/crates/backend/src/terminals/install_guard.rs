//! Agents only read the Ducky installed on this PC. A command that starts a Ducky Setup, or
//! copies, moves, writes, deletes or uninstalls in Setup's install folder, the versions Ducky
//! downloaded or its uninstall entry, is refused before it runs, whatever the chat allows: on
//! Dec 9 2026 an agent installed its own build over the owner's app with `/VERYSILENT`, and
//! every agent lost Ducky's tools.
//!
//! ponytail: reads the command's text, as `commit_guard` does, so a script file doing the same
//! goes unseen; an unsigned Setup also refuses a silent install over an installed Ducky by
//! itself (`release/installer/UEFN-Ducky.iss`). A line that reads the folder and writes
//! somewhere else is refused too: the agent runs the read on its own.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::commit_guard::key;

/// A Ducky Setup's file name: the release's, the web one, or Inno's engine inside them.
const SETUP: &str = r"(?:uefn-ducky[\w.-]*setup[\w.-]*|setup-engine)\.exe";
/// Setup's AppId (`release/installer/UEFN-Ducky.iss`), the name of its uninstall entry.
const APP_ID: &str = "ead694ed-e221-40b0-909b-affd7f683c9e";

static SETUP_NAMED: LazyLock<Regex> = LazyLock::new(|| Regex::new(SETUP).expect("setup"));
/// Starts a program: a part of the command begins with a Setup's path, it passes Inno's own
/// switches, or it holds something that runs other programs.
static STARTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        concat!(
            r#"(?:^|[;|\n({{]|&&)\s*(?:&\s*|\.\s+)?(?:"[^"]*{s}"|'[^']*{s}'|[^\s"';|&]*{s})"#,
            r#"|\\(?:very)?silent\b|\\suppressmsgboxes\b|\\sp-|\\dir=|\\norestart\b|\\log(?:=|\s|$|["'])|\\currentuser\b|\\allusers\b|\\tasks="#,
            r"|\bstart-process\b|\bsaps\b|\bstart\b|\binvoke-item\b|\bii\b|win32_process|process\]::start|\bcmd(?:\.exe)?\s+\\[ck]\b|\bexplorer(?:\.exe)?\b",
            r"|\brunas\b|\bpsexec|\bwmic\b|\bschtasks\b|scheduledtask|shellexecute|\bstartfile\b|\bsubprocess\b|\bos\.system\b|\bpopen\b|\binvoke-expression\b|\biex\b",
        ),
        s = SETUP
    ))
    .expect("starts")
});
/// Copies, moves, writes or deletes files: a program beginning a part of the command,
/// PowerShell's cmdlets, `reg` changing a key, or .NET's, Python's and Node's own calls.
static WRITES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:^|[;|\n({]|&&)\s*(?:sudo\s+|xargs\s+)?(?:cp|mv|rm|rmdir|del|erase|copy|move|ren|rename|md|mkdir|rd|xcopy|robocopy|mklink|ln|touch|tee|tar|unzip|7z|curl|wget|rsync",
        r"|icacls|takeown|attrib|cpi|mi|ri|rni|ni|sc|ac|clc|reg(?:\.exe)?\s+(?:add|delete|import|copy))(?:\.exe)?(?:\s|$)",
        r"|\b(?:copy|move|remove|rename|new|set|add|clear|out|expand|compress)-(?:item|itemproperty|content|file|archive)\b|\btee-object\b|\bset-acl\b|\bstart-bitstransfer\b|-outfile\b",
        r"|\[(?:system\.)?io\.(?:file|directory)\]::|\.(?:copyto|moveto|delete|writealltext|writeallbytes)\(|\bshutil\.|\bos\.(?:remove|unlink|rename|replace|makedirs|mkdir|rmdir)\b",
        r"|\.write_(?:text|bytes)\(|\bfs\.(?:write|copy|cp|rename|rm|unlink|mkdir)",
    ))
    .expect("writes")
});
/// Uninstalls: Inno's uninstaller, or the command the uninstall entry keeps.
static UNINSTALLS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"unins\d{3}\.exe|uninstallstring").expect("uninstalls"));

/// What agents only read: Setup's install folder (its uninstall entry names the person's real
/// one, to a test copy too) and the versions Ducky downloads. Reads the registry: call it on a
/// blocking thread.
pub fn folders() -> Vec<PathBuf> {
    #[cfg(windows)]
    let installed = crate::api::app_info::install::location();
    #[cfg(not(windows))]
    let installed: Option<PathBuf> = None;
    installed.into_iter().chain([crate::app_data_dir().join("versions")]).collect()
}

/// Why `command`, run in `cwd`, would change the Ducky installed on this PC ('' when it
/// doesn't). `folders`: [`folders`].
pub fn refusal(command: &str, cwd: &Path, folders: &[PathBuf]) -> String {
    let text = plain(command);
    if let Some(setup) = SETUP_NAMED.find(&text).filter(|_| STARTS.is_match(&text)) {
        return format!(
            "Refused: this starts a Ducky installer ({}), and agents never install Ducky on this PC: Setup replaces the person's app and closes every agent's tools. Ask the person to run it themselves.",
            setup.as_str()
        );
    }
    let changes = WRITES.is_match(&text) || UNINSTALLS.is_match(&text);
    let here = plain(&key(cwd));
    for folder in folders {
        let full = plain(&key(folder)).trim_end_matches('\\').to_string();
        let tail = tail(&full);
        let named = names(&text, &tail) || (!full.is_empty() && (here == full || here.starts_with(&format!("{full}\\"))));
        if named && (changes || redirects_into(&text, &tail)) {
            return refused(&folder.display().to_string());
        }
    }
    if text.contains(APP_ID) && changes {
        return refused("its uninstall entry");
    }
    String::new()
}

fn refused(what: &str) -> String {
    format!(
        "Refused: this command names the Ducky installed on this PC ({what}) and copies, moves, writes, deletes or uninstalls; agents only read it. Run a read of it as a command of its own, and ask the person to make any change there themselves."
    )
}

/// `command` as the guard reads it: lower case, `\` between folders, never `\\`.
fn plain(command: &str) -> String {
    let mut text = command.to_lowercase().replace('/', "\\");
    while text.contains("\\\\") {
        text = text.replace("\\\\", "\\");
    }
    text
}

/// The folder's last two parts (`programs\uefn ducky`): how a command names it, written out or
/// after `$env:LOCALAPPDATA`, `%LOCALAPPDATA%`, `~`, a Git Bash `/c/...` or a `Join-Path`.
fn tail(full: &str) -> String {
    let mut parts = full.rsplitn(3, '\\');
    match (parts.next().unwrap_or_default(), parts.next()) {
        (last, Some(parent)) => format!("{parent}\\{last}"),
        (last, None) => last.to_string(),
    }
}

/// `text` names the folder `tail` ends (not `...\uefn duckyland`).
fn names(text: &str, tail: &str) -> bool {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || "_-.".contains(c));
    !tail.is_empty() && text.match_indices(tail).any(|(at, _)| !word(text[..at].chars().next_back()) && !word(text[at + tail.len()..].chars().next()))
}

/// A `>` in a part of the command sends its output into the folder.
fn redirects_into(text: &str, tail: &str) -> bool {
    text.split([';', '|', '&', '\n']).any(|part| part.find('>').is_some_and(|at| names(&part[at..], tail)))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::refusal;

    fn folders() -> Vec<PathBuf> {
        [r"X:\Profiles\person\AppData\Local\Programs\UEFN Ducky\", r"X:\Profiles\person\AppData\Local\UEFN-Ducky\versions"].map(PathBuf::from).to_vec()
    }

    fn check(command: &str) -> String {
        refusal(command, Path::new(r"X:\src\repo"), &folders())
    }

    #[test]
    fn starting_a_ducky_setup_is_refused_naming_one_is_not() {
        for command in [
            // Dec 9 2026: the agent's install, then its retry outside the terminal.
            r#"Start-Process -FilePath "X:\src\_wt\dist\UEFN-Ducky-Setup-1.2.544.exe" -ArgumentList "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART""#,
            r#"$cmd = "`"X:\src\_wt\dist\UEFN-Ducky-Setup-1.2.544.exe`" /VERYSILENT"; Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CommandLine=$cmd}"#,
            r#"& "X:\My Builds\UEFN-Ducky-Setup.exe""#,
            r".\dist\UEFN-Ducky-Setup-1.2.3.exe",
            "./dist/UEFN-Ducky-Setup-1.2.3.exe /SILENT",
            r#"cmd /c start "" dist\Setup-engine.exe"#,
        ] {
            assert!(check(command).starts_with("Refused: this starts a Ducky installer"), "{command}");
        }
        for command in [
            r"Get-AuthenticodeSignature dist\UEFN-Ducky-Setup-1.2.544.exe",
            "py build/upgrade_proof/serve_update_feed.py dist/UEFN-Ducky-Setup-1.2.545.exe --pack p.zip --version 1.2.545 --port 8791",
            r"(Get-Item dist\log\UEFN-Ducky-Setup-1.2.3.exe).Length",
        ] {
            assert_eq!(check(command), "", "{command}");
        }
    }

    #[test]
    fn changing_the_install_or_its_versions_is_refused_reading_them_is_not() {
        for command in [
            r#"Copy-Item X:\src\dist\UEFN-Ducky-1.2.3\Ducky-Backend.exe "$env:LOCALAPPDATA\Programs\UEFN Ducky\host\""#,
            r#"cp Ducky-Backend.exe "/x/Profiles/person/AppData/Local/Programs/UEFN Ducky/host/""#,
            r#"robocopy dist\UEFN-Ducky-1.2.3 "%LOCALAPPDATA%\Programs\UEFN Ducky" /E"#,
            r#"$d = Join-Path $env:LOCALAPPDATA 'Programs\UEFN Ducky\host'; [IO.File]::Copy('x.exe', "$d\x.exe", $true)"#,
            r#"Get-ChildItem "~/AppData/Local/Programs/UEFN Ducky/host" | Remove-Item -Recurse"#,
            r#"echo {} > "$env:LOCALAPPDATA\UEFN-Ducky\versions\current.json""#,
            r#"& "$env:LOCALAPPDATA\Programs\UEFN Ducky\unins000.exe" /VERYSILENT"#,
            r"$u = (Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{EAD694ED-E221-40B0-909B-AFFD7F683C9E}_is1').QuietUninstallString; cmd /c $u",
            r"reg delete HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\{EAD694ED-E221-40B0-909B-AFFD7F683C9E}_is1 /f",
        ] {
            assert!(check(command).starts_with("Refused: this command names the Ducky installed"), "{command}");
        }
        let host = Path::new(r"X:\Profiles\person\AppData\Local\Programs\UEFN Ducky\host");
        assert!(!refusal(r"Copy-Item X:\x.exe .\", host, &folders()).is_empty(), "a terminal opened in it");
        for command in [
            r#"Get-ChildItem "$env:LOCALAPPDATA\Programs\UEFN Ducky" -Recurse 2>$null"#,
            r#"(Get-Item "$env:LOCALAPPDATA\Programs\UEFN Ducky\UEFN-Ducky.exe").VersionInfo.FileVersion"#,
            r#"Get-Content "$env:LOCALAPPDATA\UEFN-Ducky\versions\current.json" > X:\tmp\current.txt"#,
            r"reg query HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\{EAD694ED-E221-40B0-909B-AFFD7F683C9E}_is1",
            r#"Copy-Item a.txt "X:\Games\Programs\UEFN Duckyland\b.txt""#,
            r#"Copy-Item a.txt "X:\Programs\UEFN Ducky-old\b.txt""#,
        ] {
            assert_eq!(check(command), "", "{command}");
        }
        assert_eq!(refusal(r#"Copy-Item x "$env:LOCALAPPDATA\Programs\UEFN Ducky\""#, Path::new(""), &[]), "", "nothing installed");
    }
}
