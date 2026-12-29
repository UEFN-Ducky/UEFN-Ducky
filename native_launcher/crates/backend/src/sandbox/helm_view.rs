//! Lists, upgrades and removes Helm releases.
//!
//! Every command is one line through `kind::check_command` (`ClusterMachine::command`) on the
//! chat's own cluster. A chart is a folder or archive in the chat's sandbox, or an `oci://`
//! address; a release is changed only when the cluster's own list has it.

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::panel::{refusal, unsupported};
use super::platform_notice;
use super::runtimes::{Arch, Os, Target};
use super::vm::{cluster, kind, OwnerKey};
use crate::api::Api;

type Fields = Map<String, Value>;

/// The tab's calls; `name` is the panel method. `sandbox_helm(action, args, chat_id)` with
/// `list`, `history`, `install`, `upgrade`, `rollback` or `uninstall`, and in `args` the
/// release's `namespace` and `name`, a `chart`, a `values` file and a `revision`.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if name != "sandbox_helm" {
        return unsupported(name);
    }
    if let Some(no) = platform_notice::later_here("helm_view") {
        return no;
    }
    if let Some(no) = never_here(Target::current()) {
        return no;
    }
    let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
    let (chat, action) = (text("chat_id"), text("action"));
    let given = args.get("args").cloned().unwrap_or(Value::Null);
    let listed = tokio::task::spawn_blocking(cluster::list).await.unwrap_or_default();
    let Some((_, owner, running)) = listed.into_iter().find(|(_, owner, _)| !chat.is_empty() && owner.chat == chat) else {
        return refusal("not_found", "This chat has no cluster, so it has no Helm releases.".into(), Some("Start it on the Kubernetes page first."));
    };
    if let Some(no) = asleep(&action, running) {
        return no;
    }
    let folder = match super::paths::sandbox_dir(&chat, false) {
        Ok(folder) => folder,
        Err(why) => return refusal("not_found", why, None),
    };
    run(&owner, &action, &given, &folder).await
}

/// Where no cluster can ever run there is no release to list, and nothing to start first.
fn never_here(target: Option<Target>) -> Option<Value> {
    (target == Some(Target { os: Os::Windows, arch: Arch::Arm64 })).then(|| {
        let mut out = refusal("unsupported", "Helm needs a cluster, and kind, which makes Ducky's clusters, has no build for Windows on ARM.".into(), None);
        out["unavailable"] = true.into();
        out
    })
}

/// The card lists by itself when the page opens. A command starts a cluster that nobody stopped
/// on purpose (`ClusterMachine::run_argv`), so looking at the page brought it up again.
fn asleep(action: &str, running: bool) -> Option<Value> {
    (action == "list" && !running).then(|| refusal("disconnected", "The cluster is not running, so its Helm releases can't be listed.".into(), Some("Start it on the Kubernetes page first.")))
}

/// Agents run helm with `sandbox_k8s`; this view is the tab's.
pub async fn agent(_args: Value, _who: Value) -> Value {
    refusal("unsupported", "Use sandbox_k8s with a helm command, for example `helm list -A`.".into(), None)
}

async fn run(owner: &OwnerKey, action: &str, given: &Value, folder: &Path) -> Value {
    // Everything a command is made of is checked before the cluster is asked anything.
    let line = match line_for(action, given, folder) {
        Ok(line) => line,
        Err(why) => return refusal("invalid", why, None),
    };
    if !matches!(action, "list" | "install") {
        let out = command(owner, "helm list -A -o json", folder).await;
        if out["ok"] != true {
            return out;
        }
        let (namespace, name) = (field(given, "namespace"), field(given, "name"));
        match releases(out["output"].as_str().unwrap_or_default()) {
            Ok(rows) if has(&rows, namespace, name) => {}
            Ok(_) => return refusal("not_found", format!("This cluster has no release {namespace}/{name}; nothing ran."), None),
            Err(why) => return refusal("failed", why, None),
        }
    }
    let mut out = command(owner, &line, folder).await;
    if out["ok"] != true {
        return out;
    }
    let said = out["output"].as_str().unwrap_or_default().to_string();
    let read = match action {
        "list" => releases(&said).map(|rows| ("releases", rows)),
        "history" => revisions(&said).map(|rows| ("revisions", rows)),
        _ => return out,
    };
    match read {
        Ok((key, rows)) => {
            out[key] = json!(rows);
            out
        }
        Err(why) => refusal("failed", why, None),
    }
}

/// One checked line on the chat's own cluster; helm's own words stay in `error`.
async fn command(owner: &OwnerKey, line: &str, folder: &Path) -> Value {
    let mut out = cluster::MACHINE.clicked(owner, line, folder).await;
    if out["ok"] != true && out["code"].is_null() {
        out["code"] = json!(if out["refused"] == true { "forbidden" } else { "failed" });
    }
    out
}

fn field<'a>(given: &'a Value, key: &str) -> &'a str {
    given[key].as_str().map(str::trim).unwrap_or_default()
}

/// The helm line for a click. Names are Kubernetes' own characters and paths are full ones in
/// single quotes, so nothing the page sends can become another word of the command.
fn line_for(action: &str, given: &Value, folder: &Path) -> Result<String, String> {
    if action == "list" {
        return Ok("helm list -A -o json".into());
    }
    let (name, namespace) = (field(given, "name"), field(given, "namespace"));
    let namespace = if namespace.is_empty() { "default" } else { namespace };
    // Helm allows a release name 53 characters.
    if !label(name, 53) || !label(namespace, 63) {
        return Err(format!("'{namespace}/{name}' is not a release name (lowercase letters, digits and '-')."));
    }
    let values = match field(given, "values") {
        "" => None,
        file if file.contains("://") => return Err("The values file has to be a file in this sandbox.".into()),
        file => Some(quoted(&kind::inside_sandbox(file, folder)?)?),
    };
    match action {
        "history" => Ok(format!("helm history {name} -n {namespace} -o json")),
        "uninstall" => Ok(format!("helm uninstall {name} -n {namespace}")),
        "rollback" => {
            let revision = given["revision"].as_u64().filter(|n| *n > 0).ok_or("Say which revision to go back to.")?;
            Ok(format!("helm rollback {name} {revision} -n {namespace}"))
        }
        "install" | "upgrade" => {
            let chart = quoted(&chart(field(given, "chart"), folder)?)?;
            // Without a values file an upgrade keeps the values the release has.
            let extra = match (action, values) {
                ("install", Some(file)) => format!(" --create-namespace --values {file}"),
                ("install", None) => " --create-namespace".into(),
                (_, Some(file)) => format!(" --values {file}"),
                (_, None) => " --reset-then-reuse-values".into(),
            };
            Ok(format!("helm {action} {name} {chart} -n {namespace}{extra}"))
        }
        other => Err(format!("'{other}' is not something the Helm card can do; nothing ran.")),
    }
}

/// An `oci://` address as given, or the full path of a chart in the sandbox `folder`.
fn chart(asked: &str, folder: &Path) -> Result<String, String> {
    if asked.is_empty() {
        return Err("Name a chart: a folder in this sandbox or an oci:// address.".into());
    }
    if asked.starts_with("oci://") {
        return Ok(asked.into());
    }
    if asked.contains("://") || asked == "-" {
        return Err(format!("{asked} is not a chart Ducky can use: a folder in this sandbox or an oci:// address."));
    }
    kind::inside_sandbox(asked, folder)
}

/// One word for `kind::split_command`, whose single quotes keep everything as it is.
fn quoted(word: &str) -> Result<String, String> {
    if word.contains('\'') || word.chars().any(char::is_control) {
        return Err(format!("{word:?} has a character that can't be used here."));
    }
    Ok(format!("'{word}'"))
}

fn label(text: &str, most: usize) -> bool {
    !text.is_empty()
        && text.len() <= most
        && !text.starts_with('-')
        && !text.ends_with('-')
        && text.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn has(rows: &[Value], namespace: &str, name: &str) -> bool {
    let namespace = if namespace.is_empty() { "default" } else { namespace };
    rows.iter().any(|row| row["namespace"] == namespace && row["name"] == name)
}

fn items(text: &str) -> Result<Vec<Value>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Option<Vec<Value>>>(text).map(Option::unwrap_or_default).map_err(|error| format!("helm's list could not be read: {error}"))
}

/// Helm writes a revision as text in `list` and as a number in `history`.
fn number(value: &Value) -> u64 {
    value.as_u64().or_else(|| value.as_str().and_then(|text| text.parse().ok())).unwrap_or(0)
}

/// `web-app-1.4.0` as the chart's name and version: the version starts at the first `-` that a
/// digit and a later dot follow.
fn chart_parts(chart: &str) -> (&str, &str) {
    let version_at = chart.match_indices('-').map(|(at, _)| at).find(|&at| {
        let rest = chart[at + 1..].strip_prefix('v').unwrap_or(&chart[at + 1..]);
        rest.split_once('.').is_some_and(|(major, _)| !major.is_empty() && major.bytes().all(|b| b.is_ascii_digit()))
    });
    version_at.map_or((chart, ""), |at| (&chart[..at], &chart[at + 1..]))
}

/// `helm list -o json` as the card's rows.
fn releases(text: &str) -> Result<Vec<Value>, String> {
    let rows = items(text)?.into_iter().map(|row| {
        let (chart, version) = chart_parts(row["chart"].as_str().unwrap_or_default());
        json!({
            "name": row["name"], "namespace": row["namespace"], "chart": chart, "version": version,
            "app_version": row["app_version"], "state": row["status"], "revision": number(&row["revision"]), "updated": row["updated"],
        })
    });
    Ok(rows.collect())
}

/// `helm history -o json`, newest first.
fn revisions(text: &str) -> Result<Vec<Value>, String> {
    let rows = items(text)?.into_iter().rev().map(|row| {
        let (_, version) = chart_parts(row["chart"].as_str().unwrap_or_default());
        json!({"revision": number(&row["revision"]), "state": row["status"], "version": version, "updated": row["updated"], "note": row["description"]})
    });
    Ok(rows.collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn folder() -> PathBuf {
        if cfg!(windows) { PathBuf::from(r"C:\sandboxes\chat-1\my work") } else { PathBuf::from("/sandboxes/chat-1/my work") }
    }

    #[test]
    fn a_chart_outside_the_sandbox_is_refused() {
        let outside = if cfg!(windows) { r"C:\Users\me\chart" } else { "/home/me/chart" };
        for bad in ["../other/chart", outside, "https://example.test/web.tgz", "file:///etc", "", "-"] {
            for action in ["install", "upgrade"] {
                assert!(line_for(action, &json!({"name": "web", "chart": bad}), &folder()).is_err(), "{action} {bad}");
            }
        }
        for bad in ["../values.yaml", "https://example.test/values.yaml"] {
            assert!(line_for("install", &json!({"name": "web", "chart": "chart", "values": bad}), &folder()).is_err(), "{bad}");
        }
        assert!(line_for("install", &json!({"name": "web", "chart": "it's"}), &folder()).is_err(), "a quote can't end the word");
        // What is left passes the agents' own check, spaces in the path included.
        let line = line_for("install", &json!({"name": "web", "namespace": "shop", "chart": "charts/web", "values": "v.yaml"}), &folder()).unwrap();
        let argv = kind::check_command(&line, &folder()).unwrap();
        assert_eq!(argv[..3], ["helm", "install", "web"]);
        assert_eq!(Path::new(&argv[3]), folder().join("charts/web"));
        assert_eq!(argv[4..8], ["-n", "shop", "--create-namespace", "--values"]);
        assert_eq!(Path::new(&argv[8]), folder().join("v.yaml"));
        let oci = line_for("upgrade", &json!({"name": "web", "chart": "oci://registry.example/charts/web"}), &folder()).unwrap();
        assert_eq!(kind::check_command(&oci, &folder()).unwrap()[3], "oci://registry.example/charts/web");
    }

    #[test]
    fn only_windows_on_arm_can_have_no_release() {
        let on = |os, arch| never_here(Some(Target { os, arch }));
        let no = on(Os::Windows, Arch::Arm64).unwrap();
        assert_eq!((&no["ok"], &no["code"], &no["unavailable"]), (&json!(false), &json!("unsupported"), &json!(true)));
        assert!(no["error"].as_str().unwrap().contains("kind"), "{no}");
        for (os, arch) in [(Os::Windows, Arch::X64), (Os::Macos, Arch::Arm64), (Os::Macos, Arch::X64), (Os::Linux, Arch::Arm64), (Os::Linux, Arch::X64)] {
            assert_eq!(on(os, arch), None, "{os:?} {arch:?}");
        }
        assert_eq!(never_here(None), None);
    }

    #[test]
    fn looking_at_the_page_never_starts_a_cluster() {
        assert_eq!(asleep("list", false).unwrap()["code"], "disconnected");
        assert!(asleep("list", true).is_none());
        // A click asks for something: that may start it, as before.
        for click in ["history", "install", "upgrade", "rollback", "uninstall"] {
            assert!(asleep(click, false).is_none(), "{click}");
        }
    }

    #[test]
    fn a_release_of_another_chat_is_not_found() {
        // The list comes from this chat's own cluster, so another chat's release isn't in it.
        let rows = releases(r#"[{"name":"web","namespace":"default","revision":"3","updated":"2026-12-24 10:00:00 +0000 UTC","status":"deployed","chart":"web-1.4.0","app_version":"2.1"}]"#).unwrap();
        assert!(has(&rows, "default", "web") && has(&rows, "", "web"));
        assert!(!has(&rows, "default", "other") && !has(&rows, "shop", "web"));
        assert_eq!((&rows[0]["chart"], &rows[0]["version"], &rows[0]["state"], &rows[0]["revision"]), (&json!("web"), &json!("1.4.0"), &json!("deployed"), &json!(3)));
        assert!(releases("").unwrap().is_empty() && releases("null").unwrap().is_empty());
        assert!(releases("Error: no").is_err(), "an unread list is never an empty one");
    }

    #[test]
    fn names_from_the_page_stay_one_word() {
        for bad in ["", "--all", "web x", "Web", "web;ls", "a/b", "web'"] {
            assert!(line_for("uninstall", &json!({"name": bad}), &folder()).is_err(), "{bad}");
            assert!(line_for("uninstall", &json!({"name": "web", "namespace": format!("x{bad}!")}), &folder()).is_err(), "{bad}");
        }
        assert_eq!(line_for("uninstall", &json!({"name": "web"}), &folder()).unwrap(), "helm uninstall web -n default");
        assert_eq!(line_for("rollback", &json!({"name": "web", "revision": 2}), &folder()).unwrap(), "helm rollback web 2 -n default");
        assert!(line_for("rollback", &json!({"name": "web", "revision": 0}), &folder()).is_err());
        assert!(line_for("plugin", &json!({"name": "web"}), &folder()).is_err());
    }

    #[test]
    fn a_charts_version_is_told_from_its_name() {
        for (chart, parts) in [("web-1.4.0", ("web", "1.4.0")), ("my-app-2-v0.3.1-rc.1", ("my-app-2", "v0.3.1-rc.1")), ("plain", ("plain", ""))] {
            assert_eq!(chart_parts(chart), parts, "{chart}");
        }
        let history = revisions(r#"[{"revision":1,"status":"superseded","chart":"web-1.3.0"},{"revision":2,"status":"deployed","chart":"web-1.4.0","description":"Upgrade complete"}]"#).unwrap();
        assert_eq!((&history[0]["revision"], &history[1]["version"]), (&json!(2), &json!("1.3.0")), "newest first");
    }
}
