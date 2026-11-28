//! The Store catalog (`duckyos_account.store_catalog`, `panel_api_store.duckyos_store_catalog`
//! and `_cache_store_catalog`): the site's items with what is installed here, the skill
//! packs, each build's platform badge and what the spaces provider says about private items.
//!
//! The provider and the agent-tool registry are plugin code: the sidecar answers for them
//! (`store_catalog_fields`). Without a running host every item shows as public, as
//! Python's failing provider does.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::installed::{format_version, version_parts};
use crate::api::site::{collect, Collect, Refused};
use crate::api::Api;
use crate::skills::catalog::list_skill_packs;
use crate::skills::discovery::{sorted_children, Pass};
use crate::store::pyjson::{py_eq, pystr, truthy};

type Fields = Map<String, Value>;

const CACHE_KEY: &str = "store_catalog";
/// A test bed's catalog copy is reused this long (`_store_catalog_payload`).
const TEST_COPY_AGE: Duration = Duration::from_secs(3600);

/// `str(value or "")`.
fn or_text(value: Option<&Value>) -> String {
    value.filter(|value| truthy(value)).map(pystr).unwrap_or_default()
}

/// The first of these that says something, else `fallback`.
fn first_of<const N: usize>(texts: [String; N], fallback: &str) -> String {
    texts.into_iter().find(|text| !text.is_empty()).unwrap_or_else(|| fallback.to_string())
}

fn rank(raw: &Value) -> u64 {
    let (a, b, c) = version_parts(raw);
    a * 1_000_000 + b * 1_000 + c
}

/// A failed fetch as the catalog's answer.
fn refused(error: &Refused) -> Value {
    json!({"ok": false, "error": error.message, "code": error.code, "items": []})
}

// --------------------------------------------------------------------------- the site's payload

/// `DUCKY_STORE_CACHE`: test beds only, a folder that outlives each fresh profile.
fn test_copy(account: &str) -> Option<PathBuf> {
    let root = std::env::var("DUCKY_STORE_CACHE").unwrap_or_default();
    let root = root.trim();
    let name = if account.is_empty() { "anonymous" } else { account };
    (!root.is_empty()).then(|| Path::new(root).join(format!("catalog-{name}.json")))
}

#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn read_copy(path: &Path) -> Option<Fields> {
    let age = std::fs::metadata(path).ok()?.modified().ok()?.elapsed().unwrap_or_default();
    if !path.is_file() || age >= TEST_COPY_AGE {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn write_copy(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, text)
}

/// `_store_catalog_payload`: every icon comes inline (1-2 MB), so a slow link gets a minute.
async fn payload(api: &Api, account: &str) -> Result<Fields, Refused> {
    let copy = test_copy(account);
    if let Some(path) = copy.clone() {
        if let Ok(Some(kept)) = tokio::task::spawn_blocking(move || read_copy(&path)).await {
            return Ok(kept);
        }
    }
    let ask = Collect {
        plugin: "uefn-ducky-store",
        event: "catalog",
        unavailable_code: "store_unavailable",
        error_code: "store_error",
        allow_anonymous: true,
        timeout: Duration::from_secs(60),
        retries: 0,
    };
    let got = collect(api, ask, &json!({})).await?;
    if let Some(path) = copy {
        let text = Value::Object(got.clone()).to_string();
        // A copy that can't be written only means asking again.
        let _ = tokio::task::spawn_blocking(move || write_copy(&path, &text)).await;
    }
    Ok(got)
}

/// One quiet retry on a 403 right after a large download.
async fn payload_once_more(api: &Api, account: &str) -> Result<Fields, Value> {
    match payload(api, account).await {
        Ok(got) => Ok(got),
        Err(error) if error.message.to_lowercase().contains("forbidden") || ["store_error", "forbidden"].contains(&error.code.as_str()) => {
            tokio::time::sleep(Duration::from_millis(450)).await;
            payload(api, account).await.map_err(|again| refused(&again))
        }
        Err(error) => Err(refused(&error)),
    }
}

// --------------------------------------------------------------------------- one row

/// What the plugin hosts add (`store_catalog_fields`), merged over every host.
#[derive(Default)]
pub(super) struct HostFields {
    items: Vec<Value>,
    extras: Fields,
    tool_plugins: HashSet<String>,
}

impl HostFields {
    fn from_answers(answers: Vec<Result<Value, String>>) -> HostFields {
        let mut out = HostFields::default();
        for answer in answers.into_iter().flatten() {
            if answer["has_provider"] == true && out.items.is_empty() {
                out.items = answer["items"].as_array().cloned().unwrap_or_default();
                out.extras = answer["extras"].as_object().cloned().unwrap_or_default();
            }
            out.tool_plugins.extend(answer["tool_plugins"].as_array().into_iter().flatten().map(pystr));
        }
        out
    }
}

fn any(contributes: &Value, names: &[&str]) -> bool {
    names.iter().any(|name| truthy(&contributes[*name]))
}

/// `_plugin_browse_categories`.
fn browse_categories(plug: &Value) -> Vec<String> {
    let contributes = &plug["contributes"];
    let mut out = Vec::new();
    if any(contributes, &["appearance.profiles", "appearance_profiles", "appearance.effects", "appearance_effects", "appearance.skin", "appearance_skin", "appearance.css", "appearance_css"]) {
        out.push("themes".to_string());
    }
    if any(contributes, &["llm.providers", "llm_providers", "llm.coding_agents", "llm_coding_agents"]) {
        out.push("gateways".to_string());
    }
    out
}

/// `_plugin_contributes_summary`. Blocking (its skills folder is looked at).
#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn contributes_summary(plug: &Value, tool_plugins: &HashSet<String>) -> Vec<String> {
    let contributes = &plug["contributes"];
    let labels: [(&str, &[&str]); 7] = [
        ("themes", &["appearance.profiles", "appearance_profiles"]),
        ("effects", &["appearance.effects", "appearance_effects"]),
        ("skin", &["appearance.skin", "appearance_skin", "appearance.css", "appearance_css"]),
        ("sounds", &["sounds"]),
        ("tools", &["agent.tools", "agent_tools"]),
        ("gateway", &["llm.providers", "llm_providers"]),
        ("ui", &["ui.panels", "ui_panels", "settings.tabs", "settings_tabs"]),
    ];
    let mut out: Vec<&str> = labels.iter().filter(|(_, names)| any(contributes, names)).map(|(label, _)| *label).collect();
    let skills = Path::new(&or_text(plug.get("path"))).join("skills");
    if sorted_children(&skills).iter().any(|child| child.is_dir() && child.join("SKILL.md").is_file()) {
        out.push("skills");
    }
    if tool_plugins.contains(or_text(plug.get("id")).trim()) {
        out.push("tools");
    }
    let mut seen = HashSet::new();
    out.into_iter().filter(|label| seen.insert(*label)).map(str::to_string).collect()
}

/// `_store_icon_fields_from_remote`.
fn remote_icon(raw: &Fields) -> Fields {
    let some = |name: &str| Some(or_text(raw.get(name)).trim().to_string()).filter(|text| !text.is_empty()).map_or(Value::Null, Value::from);
    let data_url = some("icon_data_url");
    let install_count = match raw.get("install_count") {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)).unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    };
    let has_icon = raw.get("has_icon").is_some_and(truthy) || !data_url.is_null();
    object(json!({"install_count": install_count, "has_icon": has_icon, "icon_mime": some("icon_mime"), "icon_data_url": data_url}))
}

fn object(value: Value) -> Fields {
    value.as_object().cloned().unwrap_or_default()
}

/// `_local_plugin_icon_fields`: the installed folder's icon, inline up to 64 KB.
#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn local_icon(plug: &Value) -> Fields {
    use base64::Engine;
    const CANDIDATES: [(&str, &str); 8] = [
        ("assets/icon.svg", "image/svg+xml"),
        ("assets/icon.png", "image/png"),
        ("assets/icon.jpg", "image/jpeg"),
        ("assets/icon.jpeg", "image/jpeg"),
        ("icon.svg", "image/svg+xml"),
        ("icon.png", "image/png"),
        ("icon.jpg", "image/jpeg"),
        ("icon.jpeg", "image/jpeg"),
    ];
    let fields = |has: bool, mime: Option<&str>, url: Option<String>| object(json!({"install_count": null, "has_icon": has, "icon_mime": mime, "icon_data_url": url}));
    let root = PathBuf::from(or_text(plug.get("path")));
    if !root.is_dir() {
        return fields(false, None, None);
    }
    for (rel, mime) in CANDIDATES {
        let path = root.join(rel);
        if !path.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read(&path) else { continue };
        if raw.is_empty() || raw.len() > 64 * 1024 {
            return fields(true, Some(mime), None); // there, but too big to embed
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
        return fields(true, Some(mime), Some(format!("data:{mime};base64,{encoded}")));
    }
    fields(false, None, None)
}

/// `_store_audience_fields`.
fn audience(raw: &Fields, extra: &Value) -> Fields {
    let id = or_text(extra.get("audience_id"));
    object(json!({
        "visibility": if raw.get("visibility") == Some(&json!("private")) { "private" } else { "public" },
        "audience_id": if id.is_empty() { Value::Null } else { id.into() },
        "audience_label": first_of([or_text(extra.get("audience_label")), or_text(raw.get("owner_team_name"))], ""),
        "mine": extra.get("mine") == Some(&Value::Bool(true)),
    }))
}

fn joined(mut row: Value, parts: [&Fields; 2]) -> Value {
    if let Some(fields) = row.as_object_mut() {
        for part in parts {
            fields.extend(part.clone());
        }
    }
    row
}

/// The texts of a list field, stripped and non-empty (`lower` for categories).
fn words(raw: &Fields, name: &str, lower: bool) -> Vec<String> {
    let list = raw.get(name).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    list.iter().map(|word| pystr(word).trim().to_string()).filter(|word| !word.is_empty()).map(|word| if lower { word.to_lowercase() } else { word }).collect()
}

// --------------------------------------------------------------------------- platforms

fn os_label(os: &str) -> String {
    match os {
        "windows" => "Windows".into(),
        "linux" => "Linux".into(),
        "macos" => "macOS".into(),
        other => other.into(),
    }
}

/// `manifest_platform.norm_arch`.
fn norm_arch(raw: &str) -> String {
    let raw = raw.trim().to_lowercase();
    match raw.as_str() {
        "amd64" | "x86_64" | "x64" => "x86_64".into(),
        "arm64" | "aarch64" => "aarch64".into(),
        _ => raw,
    }
}

/// The CPU as people on that OS call it: 'arm64' on a Mac.
fn arch_label(os: &str, arch: &str) -> String {
    let arch = norm_arch(arch);
    if os == "macos" && arch == "aarch64" { "arm64".into() } else { arch }
}

/// This machine, as `manifest_platform.host_os` / `host_arch` name it.
fn host() -> (String, String) {
    (std::env::consts::OS.to_string(), norm_arch(std::env::consts::ARCH))
}

/// `manifest_target`: the (os, arch) a compiled build is for; none for a source plugin.
fn manifest_target(manifest: &Value) -> Option<(String, String)> {
    let abi = or_text(manifest.get("python_abi")).trim().to_lowercase();
    let compiled = truthy(&manifest["compiled"]) || !abi.is_empty() || !or_text(manifest["backend"].get("compiled")).trim().is_empty();
    if !compiled {
        return None;
    }
    let target = |os: &str, arch: &str| (os.to_string(), arch.to_string());
    if abi.is_empty() {
        return Some(target("windows", "x86_64")); // builds before python_abi were all Windows
    }
    let known = [
        ("-win_amd64", "windows", "x86_64"),
        ("-win_arm64", "windows", "aarch64"),
        ("-x86_64-linux-gnu", "linux", "x86_64"),
        ("-aarch64-linux-gnu", "linux", "aarch64"),
        ("-darwin-x86_64", "macos", "x86_64"),
        ("-darwin-arm64", "macos", "aarch64"),
    ];
    Some(known.iter().find(|(tail, ..)| abi.ends_with(tail)).map_or_else(|| target("", ""), |(_, os, arch)| target(os, arch)))
}

/// `card_badge`: 'Windows only' for an installed build this machine can't load.
fn card_badge(manifest: &Value, (os, arch): &(String, String)) -> String {
    let Some((target_os, target_arch)) = manifest_target(manifest) else { return String::new() };
    if target_os == *os && target_arch == *arch {
        return String::new();
    }
    if target_os == "windows" && target_arch == "x86_64" {
        return "Windows only".into();
    }
    let os_name = if target_os.is_empty() { "Unknown".to_string() } else { os_label(&target_os) };
    format!("{os_name} {} only", arch_label(&target_os, &target_arch)).trim().to_string()
}

/// `catalog_badge`: for a catalog row whose `platforms` lack this machine's build.
fn catalog_badge(item: &Value, (os, arch): &(String, String)) -> String {
    let Some(platforms) = item["platforms"].as_array().filter(|list| !list.is_empty()) else { return String::new() };
    let names: Vec<String> = platforms.iter().map(pystr).collect();
    if names.contains(&format!("{os}-{arch}")) {
        return String::new();
    }
    if os != "windows" && names.iter().all(|name| name.starts_with("windows-")) {
        return "Windows only".into();
    }
    let label = os_label(os);
    if names.iter().any(|name| name.starts_with(&format!("{os}-"))) {
        return format!("No {label} {} build", arch_label(os, arch));
    }
    format!("No {label} build")
}

#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn manifest_of(plug: &Value) -> Value {
    let path = Path::new(&or_text(plug.get("path"))).join("plugin.json");
    std::fs::read(path).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

// --------------------------------------------------------------------------- the catalog

/// What is on this PC, read once.
pub(super) struct Local {
    pub plugins: Vec<Value>,
    pub pass: Pass,
    pub denied_packs: HashSet<String>,
}

/// `store_catalog`'s merge, after the fetch. Blocking (plugin folders are read).
pub(super) fn merge(payload: &Fields, local: &Local, hosts: &HostFields) -> Value {
    // `{id: plug}` as Python's dict keeps it: the first one's place, the last one's row.
    let mut plugins: Vec<(String, &Value)> = Vec::new();
    for plug in &local.plugins {
        let id = or_text(plug.get("id"));
        match plugins.iter_mut().find(|(seen, _)| *seen == id) {
            Some(slot) => slot.1 = plug,
            None if !id.is_empty() => plugins.push((id, plug)),
            None => {}
        }
    }
    let installed = |slug: &str| plugins.iter().find(|(id, _)| id == slug).map(|(_, plug)| *plug);
    let skills: HashMap<String, Value> = list_skill_packs(&local.pass, false).into_iter().map(|pack| (or_text(pack.get("id")), pack)).filter(|(id, _)| !id.is_empty()).collect();
    let summary = |plug: &Value| contributes_summary(plug, &hosts.tool_plugins);

    let mut items: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let raws = payload.get("items").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    for (index, raw) in raws.iter().enumerate() {
        let Some(raw) = raw.as_object() else { continue };
        let extra = hosts.items.get(index).cloned().unwrap_or_else(|| json!({}));
        let slug = or_text(raw.get("slug"));
        let category = first_of([or_text(raw.get("category")), or_text(raw.get("kind"))], "");
        let kind = first_of([or_text(raw.get("kind")), category.clone()], "skill").to_lowercase();
        let kind = match kind.as_str() {
            "plugin" | "plugins" | "feature" | "features" => "plugin".to_string(),
            "skill" | "skills" | "" => "skill".to_string(),
            _ => kind,
        };
        let mut categories = words(raw, "categories", true);
        let tags = words(raw, "tags", false);
        let latest = or_text(raw.get("latest_version")).trim().to_string();
        let remote = if latest.is_empty() { raw.get("pack_version").filter(|v| truthy(v)).cloned().unwrap_or(json!(0)) } else { Value::String(latest.clone()) };
        let (remote_rank, remote_display) = (rank(&remote), format_version(&remote));
        let latest_shown = first_of([latest.clone(), remote_display.clone()], "");
        let mut icon = remote_icon(raw);
        let audience = audience(raw, &extra);
        let (mut local_rank, mut local_display, mut enabled, mut source) = (None, Value::Null, Value::Null, Value::Null);
        if kind == "plugin" {
            let plug = installed(&slug);
            if categories.is_empty() {
                categories = plug.map_or_else(|| vec!["plugins".to_string()], browse_categories);
            }
            if let Some(plug) = plug {
                let version = plug.get("version").cloned().unwrap_or_default();
                local_rank = Some(rank(&version));
                local_display = format_version(&version).into();
                enabled = truthy(&plug["enabled"]).into();
                let from = or_text(plug.get("source"));
                source = from.clone().into();
                if !truthy(&icon["icon_data_url"]) && !truthy(&icon["has_icon"]) {
                    let found = local_icon(plug);
                    icon.insert("has_icon".into(), truthy(&found["has_icon"]).into());
                    for name in ["icon_mime", "icon_data_url"] {
                        if truthy(&found[name]) {
                            icon.insert(name.into(), found[name].clone());
                        }
                    }
                }
                if from == "local" || from == "ai" {
                    // The Store never overwrites a local or AI-made plugin: installed, no update.
                    let row = json!({
                        "slug": slug, "category": first_of([category.clone()], "plugin"), "kind": "plugin",
                        "categories": categories, "tags": tags,
                        "name": first_of([or_text(raw.get("name")), or_text(plug.get("label"))], &slug),
                        "description": first_of([or_text(raw.get("description")), or_text(plug.get("description"))], ""),
                        "latest_version": latest_shown, "pack_version": remote_rank, "installed_version": local_display,
                        "enabled": enabled, "source": source, "state": "installed", "contributes_summary": summary(plug),
                    });
                    items.push(joined(row, [&audience, &icon]));
                    seen.insert(slug);
                    continue;
                }
            }
        } else {
            // A skill shipped inside an installed plugin: its own Store row would fail to update it.
            if local.pass.plugin_owner(&slug).is_some_and(|owner| installed(&owner).is_some()) {
                continue;
            }
            if let Some(pack) = skills.get(&slug) {
                let version = pack.get("version").filter(|v| truthy(v)).cloned().unwrap_or(json!(0));
                local_rank = Some(rank(&version));
                local_display = format_version(&version).into();
                source = first_of([or_text(pack.get("source"))], "store").into();
                enabled = (!local.denied_packs.contains(&slug)).into();
            }
            if categories.is_empty() {
                categories = vec!["skills".to_string()];
            }
        }
        let state = match local_rank {
            _ if kind != "skill" && kind != "plugin" => "unsupported", // old clients still get a pill
            Some(local) if remote_rank > local => "update",
            Some(_) => "installed",
            None => "available",
        };
        let contributes = if kind == "plugin" { installed(&slug).map(summary).unwrap_or_default() } else { Vec::new() };
        let row = json!({
            "slug": slug, "category": category, "kind": kind, "categories": categories, "tags": tags,
            "name": first_of([or_text(raw.get("name"))], &slug), "description": or_text(raw.get("description")),
            "latest_version": latest_shown, "pack_version": remote_rank, "installed_version": local_display,
            "enabled": enabled, "source": source, "state": state, "contributes_summary": contributes,
        });
        let mut row = joined(row, [&audience, &icon]);
        row["platforms"] = raw.get("platforms").cloned().unwrap_or(Value::Null);
        items.push(row);
        seen.insert(slug);
    }
    // Local-only and bundled plugins the Store doesn't list.
    for (id, plug) in plugins.iter().filter(|(id, _)| !seen.contains(id)) {
        let version = plug.get("version").cloned().unwrap_or_default();
        let row = json!({
            "slug": id, "category": "plugin", "kind": "plugin", "categories": browse_categories(plug), "tags": [],
            "name": first_of([or_text(plug.get("label"))], id), "description": or_text(plug.get("description")),
            "latest_version": format_version(&version), "pack_version": rank(&version), "installed_version": format_version(&version),
            "enabled": truthy(&plug["enabled"]), "source": first_of([or_text(plug.get("source"))], "local"),
            "state": "installed", "contributes_summary": summary(plug),
        });
        items.push(joined(row, [&local_icon(plug), &Fields::new()]));
    }
    // `stamp_store_items`: each row's platform badge, and this machine's platform.
    let here = host();
    for item in &mut items {
        let badge = match installed(&pystr(&item["slug"])) {
            Some(plug) => card_badge(&manifest_of(plug), &here),
            None => catalog_badge(item, &here),
        };
        item["platform_badge"] = badge.into();
        item["host_platform"] = format!("{}-{}", here.0, here.1).into();
    }
    let extras = &hosts.extras;
    let audiences = extras.get("audiences") == Some(&Value::Bool(true));
    let notes = if audiences { extras.get("audienceNotes").and_then(Value::as_array).cloned().unwrap_or_default() } else { Vec::new() };
    let empty = extras.get("audienceEmpty").filter(|empty| audiences && empty.is_object()).cloned().unwrap_or(Value::Null);
    json!({
        "ok": true, "items": items, "audiences": audiences, "audienceNotes": notes,
        "audienceCategoryLabel": first_of([or_text(extras.get("audienceCategoryLabel"))], "Shared"), "audienceEmpty": empty,
    })
}

/// An item as the provider reads it, without the inline icon (the payload's bulk).
fn without_icon(raw: &Value) -> Value {
    let mut raw = raw.clone();
    if let Some(fields) = raw.as_object_mut() {
        fields.remove("icon_data_url");
    }
    raw
}

/// `store_catalog`: fetched as the signed-in account (its private items show), or the
/// anonymous public catalog signed out.
pub(super) async fn store_catalog(api: &Api, account: &str, local: Local) -> Value {
    let payload = match payload_once_more(api, account).await {
        Ok(payload) => payload,
        Err(answer) => return answer,
    };
    let hosts = match crate::plugins::pool() {
        Some(pool) => {
            let items: Vec<Value> = payload.get("items").and_then(Value::as_array).into_iter().flatten().map(without_icon).collect();
            let rest: Fields = payload.iter().filter(|(name, _)| *name != "items").map(|(name, value)| (name.clone(), value.clone())).collect();
            let plugins: Vec<Value> = local.plugins.iter().map(|plug| plug["id"].clone()).collect();
            let fields = json!({"items": items, "payload": rest, "plugins": plugins});
            HostFields::from_answers(pool.broadcast("store_catalog_fields", fields, Duration::from_secs(10)).await)
        }
        None => HostFields::default(),
    };
    let merged = tokio::task::spawn_blocking(move || merge(&payload, &local, &hosts)).await;
    merged.unwrap_or_else(|stopped| json!({"ok": false, "error": stopped.to_string(), "code": "error", "items": []}))
}

/// `_cache_store_catalog`: the last good catalog, kept per account, so the Store opens
/// offline; another account's copy is dropped, never served.
pub(super) async fn kept(api: &Api, mut result: Value, account: &str) -> Value {
    use crate::store::kv;
    result["account"] = account.into();
    let Ok(store) = api.repos.store().await else { return result };
    let Ok(cached) = kv::get_doc(store, "cache_docs", CACHE_KEY.into()).await else { return result };
    let catalog = cached.as_ref().map(|cached| &cached["catalog"]).filter(|catalog| catalog.is_object());
    if truthy(&result["ok"]) && truthy(&result["items"]) {
        // Every window asks every 10 minutes and nearly always gets the same catalog back.
        if !catalog.is_some_and(|catalog| py_eq(catalog, &result)) {
            let _ = kv::set_doc(store, "cache_docs", CACHE_KEY.into(), json!({"saved_at": crate::store::now(), "catalog": result})).await;
        }
        return result;
    }
    let Some(catalog) = catalog else { return result };
    if catalog["account"] != account {
        let _ = kv::delete_doc(store, "cache_docs", CACHE_KEY.into()).await;
        return result;
    }
    let mut stale = catalog.clone();
    stale["stale"] = true.into();
    stale["stale_error"] = or_text(result.get("error")).into();
    stale["saved_at"] = cached.as_ref().and_then(|cached| cached.get("saved_at")).cloned().unwrap_or(Value::Null);
    stale
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badges_read_as_pythons() {
        let linux = ("linux".to_string(), "x86_64".to_string());
        let windows = ("windows".to_string(), "x86_64".to_string());
        assert_eq!(catalog_badge(&json!({"platforms": ["windows-x86_64"]}), &linux), "Windows only");
        assert_eq!(catalog_badge(&json!({"platforms": ["windows-x86_64", "linux-aarch64"]}), &linux), "No Linux x86_64 build");
        assert_eq!(catalog_badge(&json!({"platforms": ["macos-aarch64"]}), &windows), "No Windows build");
        assert_eq!(catalog_badge(&json!({"platforms": []}), &linux), "");
        assert_eq!(card_badge(&json!({"compiled": true}), &linux), "Windows only");
        assert_eq!(card_badge(&json!({"python_abi": "cpython-313-darwin-arm64"}), &windows), "macOS arm64 only");
        assert_eq!(card_badge(&json!({"python_abi": "cp313-win_amd64"}), &windows), "");
        assert_eq!(card_badge(&json!({"python_abi": "cp313-weird"}), &windows), "Unknown  only");
        assert_eq!(card_badge(&json!({}), &linux), "");
    }

    #[test]
    fn a_remote_icon_and_its_audience() {
        let raw = object(json!({"icon_data_url": " data:x ", "install_count": "12", "visibility": "private", "owner_team_name": "Team"}));
        let icon = remote_icon(&raw);
        assert_eq!((&icon["has_icon"], &icon["icon_data_url"], &icon["install_count"], &icon["icon_mime"]), (&json!(true), &json!("data:x"), &json!(12), &Value::Null));
        assert_eq!(Value::Object(audience(&raw, &json!({"mine": 1}))), json!({"visibility": "private", "audience_id": null, "audience_label": "Team", "mine": false}));
    }

    #[test]
    fn host_answers_merge_over_every_host() {
        let answers = vec![
            Ok(json!({"has_provider": false, "items": [], "tool_plugins": ["a"]})),
            Err("down".into()),
            Ok(json!({"has_provider": true, "items": [{"mine": true}], "extras": {"audiences": true}, "tool_plugins": ["b"]})),
        ];
        let merged = HostFields::from_answers(answers);
        assert_eq!((merged.items.len(), merged.extras["audiences"].clone(), merged.tool_plugins.len()), (1, json!(true), 2));
    }
}
