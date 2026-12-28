//! Which version a project asks for (`.nvmrc`, `engines`, `.python-version`, `go.mod`,
//! `global.json`) and which of ours answers it. Versions compare as numbers: 9 is older than 24.
#![allow(clippy::disallowed_methods)] // called in spawn_blocking

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// What a project file says, and the range it means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asked {
    pub file: &'static str,
    pub says: String,
    pub range: String,
}

/// The numbers a version starts with: `v22.1` is 22, 1; `go1.26rc1` is 1, 26; `22.x` is 22.
pub fn numbers(text: &str) -> Option<Vec<u64>> {
    let text = text.trim().trim_start_matches(|c: char| !c.is_ascii_digit());
    let mut out = Vec::new();
    for part in text.split('.') {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        let Ok(number) = digits.parse() else { break };
        out.push(number);
        if digits.len() < part.len() {
            break;
        }
    }
    (!out.is_empty()).then_some(out)
}

fn order(a: &[u64], b: &[u64]) -> Ordering {
    let at = |list: &[u64], i: usize| list.get(i).copied().unwrap_or(0);
    (0..a.len().max(b.len())).map(|i| at(a, i).cmp(&at(b, i))).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
}

/// Older, same or newer, part by part.
pub fn compare(a: &str, b: &str) -> Ordering {
    order(&numbers(a).unwrap_or_default(), &numbers(b).unwrap_or_default())
}

const OPERATORS: &str = "<>=^~!";

/// `>= 20 <25` as `>=20` and `<25`; `18 - 20` as `>=18` and `<=20`.
fn comparators(all: &str) -> Vec<String> {
    if let Some((from, to)) = all.split_once(" - ") {
        return vec![format!(">={}", from.trim()), format!("<={}", to.trim())];
    }
    let (mut out, mut operator) = (Vec::new(), String::new());
    for word in all.split([' ', '\t', ',']).filter(|word| !word.is_empty()) {
        if word.chars().all(|c| OPERATORS.contains(c)) {
            operator = word.to_string();
        } else {
            out.push(format!("{operator}{word}"));
            operator.clear();
        }
    }
    out
}

fn meets(have: &[u64], comparator: &str) -> bool {
    let at = comparator.find(|c| !OPERATORS.contains(c)).unwrap_or(comparator.len());
    let (operator, rest) = comparator.split_at(at);
    if matches!(rest, "*" | "x" | "X") {
        return true;
    }
    let Some(want) = numbers(rest) else { return false };
    let head = |n: usize| &have[..n.min(have.len())];
    match operator {
        ">=" => order(have, &want).is_ge(),
        // `>22` starts at 23, `<=22` still takes 22.24.
        ">" => order(head(want.len()), &want).is_gt(),
        "<=" => order(head(want.len()), &want).is_le(),
        "<" => order(have, &want).is_lt(),
        "^" => {
            let same = want.iter().position(|n| *n != 0).map_or(want.len(), |i| i + 1);
            head(same) == &want[..same] && order(have, &want).is_ge()
        }
        "~" => {
            let same = want.len().min(2);
            head(same) == &want[..same] && order(have, &want).is_ge()
        }
        "!=" => head(want.len()) != want.as_slice(),
        _ => head(want.len()) == want.as_slice(),
    }
}

/// Is `have` inside `range` (npm's spelling: `22`, `^22.1`, `>=20 <25`, `20 || 22`, `18 - 20`)?
pub fn fits(have: &str, range: &str) -> bool {
    let Some(have) = numbers(have) else { return false };
    range.split("||").any(|all| {
        let all = comparators(all.trim());
        !all.is_empty() && all.iter().all(|one| meets(&have, one))
    })
}

/// The place in `versions` (the default first) that answers `range`, and whether it truly fits.
/// The default when it fits, else the newest that does. None fits: the nearest one, by the
/// longest shared start (22.1 is answered by 22.24), then the next newer, then the newest.
pub fn choose(versions: &[&str], range: &str) -> Option<(usize, bool)> {
    let newest = |list: Vec<usize>| list.into_iter().max_by(|a, b| compare(versions[*a], versions[*b]));
    let fitting: Vec<usize> = (0..versions.len()).filter(|i| fits(versions[*i], range)).collect();
    if fitting.first() == Some(&0) {
        return Some((0, true));
    }
    if let Some(at) = newest(fitting) {
        return Some((at, true));
    }
    let want = numbers(range).unwrap_or_default();
    let shared = |i: &usize| numbers(versions[*i]).unwrap_or_default().iter().zip(&want).take_while(|(a, b)| a == b).count();
    let most = (0..versions.len()).map(|i| shared(&i)).max()?;
    let close: Vec<usize> = (0..versions.len()).filter(|i| shared(i) == most).collect();
    let above = close.iter().copied().filter(|i| order(&numbers(versions[*i]).unwrap_or_default(), &want).is_ge()).min_by(|a, b| compare(versions[*a], versions[*b]));
    above.or_else(|| newest(close)).map(|at| (at, false))
}

/// A small text file of the project, never through a link: the sandbox's programs write here,
/// and a link could point at a file the walls keep from them.
fn read(file: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(file).ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    std::fs::read_to_string(file).ok().map(|text| text.trim_start_matches('\u{feff}').to_string())
}

fn first_line(text: &str) -> Option<String> {
    text.lines().map(|line| line.split('#').next().unwrap_or_default().trim()).find(|line| !line.is_empty()).map(String::from)
}

/// nvm's names: `lts/jod` is Node 22, `lts/*` and `node` leave the choice to Ducky.
fn node_range(says: &str) -> String {
    let name = says.to_lowercase();
    match name.trim_start_matches("lts/").trim_start_matches("lts-") {
        "*" | "node" | "stable" | "current" | "latest" | "lts" => "*".into(),
        "hydrogen" => "18".into(),
        "iron" => "20".into(),
        "jod" => "22".into(),
        "krypton" => "24".into(),
        "lithium" => "26".into(),
        _ => says.into(),
    }
}

fn engine(dir: &Path, name: &str) -> Option<String> {
    let package: Value = serde_json::from_str(&read(&dir.join("package.json"))?).ok()?;
    package["engines"][name].as_str().map(|says| says.trim().to_string()).filter(|says| !says.is_empty())
}

/// `global.json`'s SDK: .NET itself takes only the same feature band (10.0.1xx) unless the file
/// lets it roll further.
fn dotnet_range(sdk: &Value) -> Option<(String, String)> {
    let says = sdk["version"].as_str()?.trim().to_string();
    let want = numbers(&says)?;
    let [major, minor, patch] = [0, 1, 2].map(|i| want.get(i).copied().unwrap_or(0));
    let roll = sdk["rollForward"].as_str().unwrap_or("latestPatch").to_lowercase();
    let range = match roll.trim_start_matches("latest") {
        "major" => format!(">={says}"),
        "minor" => format!("^{says}"),
        "feature" => format!("~{says}"),
        "disable" => says.clone(),
        _ => format!(">={says} <{major}.{minor}.{}", (patch / 100 + 1) * 100),
    };
    Some((says, range))
}

/// What the files in `dir` ask of `language`; None when none of them names a version.
pub fn asked(language: &str, dir: &Path) -> Option<Asked> {
    let found = |file: &'static str, says: String, range: String| {
        let shown: String = says.chars().take(40).collect();
        (range == "*" || range.split("||").any(|part| numbers(part).is_some())).then_some(Asked { file, says: shown, range })
    };
    let line_of = |file: &str| read(&dir.join(file)).and_then(|text| first_line(&text));
    match language {
        "node" => {
            for file in [".nvmrc", ".node-version"] {
                if let Some(says) = line_of(file) {
                    let range = node_range(&says);
                    return found(file, says, range);
                }
            }
            engine(dir, "node").and_then(|says| found("package.json", says.clone(), says))
        }
        "bun" | "deno" => engine(dir, language).and_then(|says| found("package.json", says.clone(), says)),
        "python" => line_of(".python-version").filter(|says| !says.starts_with("pypy")).and_then(|says| {
            let range = numbers(&says)?.iter().map(u64::to_string).collect::<Vec<_>>().join(".");
            found(".python-version", says, range)
        }),
        "go" => {
            // The `go` line is the oldest Go that builds the module.
            let text = read(&dir.join("go.mod"))?;
            let says = text.lines().find_map(|line| line.trim().strip_prefix("go "))?.split("//").next()?.trim().to_string();
            let range = format!(">={says}");
            found("go.mod", says, range)
        }
        "dotnet" => {
            let (says, range) = dotnet_range(&serde_json::from_str::<Value>(&read(&dir.join("global.json"))?).ok()?["sdk"])?;
            found("global.json", says, range)
        }
        _ => None,
    }
}

/// What the sandbox's projects ask: its work folder, then each folder in it by name.
pub fn asked_in(language: &str, sandbox: &Path) -> Option<Asked> {
    let work = sandbox.join("work");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&work)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    dirs.sort();
    std::iter::once(work).chain(dirs).find_map(|dir| asked(language, &dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-versions-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const NODES: [&str; 3] = ["24.21.0", "22.24.0", "26.15.1"];

    #[test]
    fn nine_is_older_than_twenty_four() {
        assert_eq!(compare("9.11.2", "24.21.0"), Ordering::Less);
        assert_eq!(compare("node-24", "node-9"), Ordering::Greater);
        assert_eq!(compare("1.26", "1.26.0"), Ordering::Equal);
        assert_eq!(compare("25.0.5.1+2", "25.0.5"), Ordering::Greater);
        assert!(!fits("9.0.0", ">=20") && fits("24.21.0", ">=9"));
    }

    #[test]
    fn ranges_read_as_npm_writes_them() {
        for (have, range, yes) in [
            ("22.24.0", "22", true),
            ("22.24.0", "v22.1.0", false),
            ("22.24.0", "22.x", true),
            ("22.24.0", "^22.1", true),
            ("24.21.0", "^22.1", false),
            ("24.21.0", ">=20 <25", true),
            ("26.15.1", ">= 20 < 25", false),
            ("22.24.0", "20 || 22", true),
            ("22.24.0", "18 - 22", true),
            ("22.24.0", ">22", false),
            ("22.24.0", "~22.3", false),
            ("24.21.0", "*", true),
            ("24.21.0", "", false),
            ("24.21.0", "banana", false),
        ] {
            assert_eq!(fits(have, range), yes, "{have} in {range:?}");
        }
    }

    #[test]
    fn the_default_wins_when_it_fits_and_the_nearest_answers_when_none_does() {
        assert_eq!(choose(&NODES, "*"), Some((0, true)));
        assert_eq!(choose(&NODES, ">=20"), Some((0, true)));
        assert_eq!(choose(&NODES, "22"), Some((1, true)));
        assert_eq!(choose(&NODES, ">=25"), Some((2, true)));
        // Not ours: 22.1 is nearest to 22.24, 23 to the next newer, 30 to the newest.
        assert_eq!(choose(&NODES, "22.1.0"), Some((1, false)));
        assert_eq!(choose(&NODES, "23"), Some((0, false)));
        assert_eq!(choose(&NODES, "30"), Some((2, false)));
        assert_eq!(choose(&["1.27.5", "1.26.12"], "1.25"), Some((1, false)));
        assert_eq!(choose(&[], "1"), None);
    }

    #[test]
    fn nvmrc_picks_its_version() {
        let dir = scratch();
        let app = dir.join("work/app");
        std::fs::create_dir_all(&app).unwrap();
        assert_eq!(asked_in("node", &dir), None);
        std::fs::write(app.join("package.json"), r#"{"engines": {"node": ">=26"}}"#).unwrap();
        assert_eq!(asked_in("node", &dir).unwrap().file, "package.json");
        // .nvmrc goes before `engines`.
        std::fs::write(app.join(".nvmrc"), "# ours\n22\n").unwrap();
        let asked = asked_in("node", &dir).unwrap();
        assert_eq!((asked.file, asked.says.as_str()), (".nvmrc", "22"));
        assert_eq!(choose(&NODES, &asked.range), Some((1, true)));
        std::fs::write(app.join(".nvmrc"), "lts/krypton").unwrap();
        assert_eq!(asked_in("node", &dir).unwrap().range, "24");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn each_languages_own_file_is_read() {
        let dir = scratch();
        std::fs::write(dir.join(".python-version"), "3.13\n").unwrap();
        std::fs::write(dir.join("go.mod"), "module x\n\ngo 1.26.1 // oldest\n\ntoolchain go1.27.0\n").unwrap();
        std::fs::write(dir.join("global.json"), r#"{"sdk": {"version": "10.0.100"}}"#).unwrap();
        assert_eq!(asked("python", &dir).unwrap().range, "3.13");
        assert_eq!(asked("go", &dir).unwrap().range, ">=1.26.1");
        // 10.0.405 is another feature band: .NET refuses it for this file.
        let dotnet = asked("dotnet", &dir).unwrap();
        assert_eq!(choose(&["10.0.405", "11.0.101"], &dotnet.range), Some((0, false)));
        std::fs::write(dir.join("global.json"), r#"{"sdk": {"version": "10.0.100", "rollForward": "latestFeature"}}"#).unwrap();
        assert_eq!(choose(&["10.0.405", "11.0.101"], &asked("dotnet", &dir).unwrap().range), Some((0, true)));
        assert_eq!(asked("java", &dir), None);
        std::fs::write(dir.join(".python-version"), "not a version").unwrap();
        assert_eq!(asked("python", &dir), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_sandbox_is_not_read() {
        let dir = scratch();
        std::fs::write(dir.join("secret"), "22").unwrap();
        std::fs::create_dir_all(dir.join("work")).unwrap();
        std::os::unix::fs::symlink(dir.join("secret"), dir.join("work/.nvmrc")).unwrap();
        assert_eq!(asked_in("node", &dir), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
