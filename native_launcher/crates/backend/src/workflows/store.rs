//! Saved workflows (`backend/automations/store.py`, `owned.py`, `versions.py`), database
//! mode: each workflow is one sealed doc of the host data service under the reserved
//! plugin id `ducky.automations`, the owner's folder list one more doc (`_folders`); the
//! run log, last run and "Run on this PC" are per-PC rows (`store::workflows`), saved
//! versions are `workflow_versions` rows (`store::automations`).
//!
//! The doc is stored exactly as Python stores it (`_DOC_FIELDS`, canonical JSON), so a
//! workflow saved by either backend opens in the other with every node and wire.
//! Owners are Local and every shared space this PC keeps a copy of ([`owners`]). Every
//! read and write happens here. A write to a space's copy is queued to push (`dirty`) and
//! goes through the team engine's checks around it ([`team_write`]): the plugin host holds
//! the space's locks, write groups, presence and sync, so with no host a space's workflows
//! can't change (its reads still work). The old `automations`
//! table is claimed by the first unlocked account ([`claim_legacy`]); while the account is
//! locked it is refused ([`LEGACY`]).
//! ponytail: `DUCKY_STORE_BACKEND=files` (the old JSON folder) is not read here.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::ser::{Formatter, Serializer};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::catalog::{plugins, trigger_types};
use super::graph::{folder_of, keep_runs, moved_path, normalize_folder, normalize_graph, signature_of, sort_folders, stripped, text, trigger_of};
use crate::api::settings::failed;
use crate::api::{uuid4, Api};
use crate::plugins::scopes::{valid_space_id, SHARED_SEAL_OVERHEAD};
use crate::plugins::spaces::shared_scope_from;
use crate::store::account::{self, LOCAL as SIGNED_OUT, LOCKED};
use crate::store::pyjson::{dumps, float, float_repr, sorted, truthy};
use crate::store::{automations, now, plugin_data, seal, workflows as runtime, Store};

type Doc = Map<String, Value>;
type Fields = Map<String, Value>;

pub const DOC_PLUGIN: &str = "ducky.automations";
pub const LOCAL: &str = "local";
const PERSONAL: &str = "personal";
pub const FOLDERS_KEY: &str = "_folders";
const FOLDERS_MAX: usize = 2000;
const DOC_MAX_BYTES: usize = 1024 * 1024;
const DOC_FIELDS: [&str; 8] = ["id", "name", "description", "enabled", "folder", "graph", "updated", "created_by"];
pub const CODE_TYPE: &str = "code.js";
const LOCKED_REASON: &str = "Waiting for your account's data key. Read-only until you're back online.";
pub const NO_PERMISSION: &str = "This account can't change these workflows.";
pub const SHARED_REFUSAL: &str = "Custom code runs in Local workflows for now.";
const AMBIGUOUS: &str = "More than one shared space on this PC has a workflow with this id, so it isn't clear which one you mean.";
const SPLIT_NOW: &str = "This PC's Local copy of this workflow now has its own id, so it is no longer mixed up with the shared space's copy. Choose the one you meant and try again.";
const NO_HOST: &str = "The plugin host is not running, so shared spaces can't change right now.";
/// Space states whose workflows are locked on this PC (not listed, never run).
const UNLISTED: [&str; 2] = ["unavailable", "lost"];
const STALE: &str = "This workflow was changed somewhere else (an agent or another window) after this copy was opened, so this change was not saved over it.";
const BAD_ID: &str = "Workflow ids use lowercase letters, digits, '.', '_' and '-'.";
pub const NOT_FOUND: &str = "workflow not found";
pub const LEGACY: &str = "Older workflows on this PC are still being moved into this account.";
/// One save at a time (`_SAVE_LOCK`): a read-merge-write never interleaves with another.
pub(super) static SAVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// --------------------------------------------------------------------------- ids

/// `scopes.valid_doc_key`: `[a-z0-9._-]{1,128}`, no leading dot, never `..`.
pub fn valid_doc_key(key: &str) -> bool {
    (1..=128).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)) && !key.starts_with('.') && !key.contains("..")
}

/// `json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True)`: the
/// bytes a doc is hashed and stored as (`scopes.encode_doc`).
pub fn encode_doc(value: &Value) -> Vec<u8> {
    struct Canonical;
    impl Formatter for Canonical {
        fn write_f64<W: ?Sized + std::io::Write>(&mut self, w: &mut W, value: f64) -> std::io::Result<()> {
            w.write_all(float_repr(value).as_bytes())
        }
    }
    let mut out = Vec::new();
    let _ = serde::Serialize::serialize(&sorted(value), &mut Serializer::with_formatter(&mut out, Canonical));
    out
}

fn sha256_hex(raw: &[u8]) -> String {
    Sha256::digest(raw).iter().map(|b| format!("{b:02x}")).collect()
}

// --------------------------------------------------------------------------- owner

/// One owner of the account's workflows: who it is, the secret its docs are sealed with
/// (None while its data key is not on this PC: nothing opens, nothing is written), the
/// scope its docs live in (`personal`, or a space id) and how the list shows it.
pub struct Scope {
    pub account: String,
    entropy: Option<Vec<u8>>,
    id: String,
    view: Value,
}

impl Scope {
    fn local(account: String, entropy: Option<Vec<u8>>) -> Scope {
        let locked = entropy.is_none();
        let view = json!({"id": LOCAL, "kind": LOCAL, "label": "Local", "state": if locked { "locked" } else { "ok" }, "readOnly": locked, "reason": if locked { LOCKED_REASON } else { "" }});
        Scope { account, entropy, id: PERSONAL.into(), view }
    }

    fn item(&self, key: &str) -> plugin_data::Item {
        plugin_data::Item { account: self.account.clone(), scope: self.id.clone(), plugin: DOC_PLUGIN.into(), kind: "doc".into(), key: key.into() }
    }

    fn shared(&self) -> bool {
        self.id != PERSONAL
    }

    /// `_is_owner`: this owner's key (a space id; `local` or `personal` for Local).
    fn is(&self, key: &str) -> bool {
        let key = key.trim();
        if self.shared() { self.id == key } else { key == LOCAL || key == PERSONAL }
    }

    /// `owner_view`.
    pub fn owner(&self) -> Value {
        self.view.clone()
    }

    /// `writable`: refused while the owner is read-only here (the view says why).
    fn writable(&self) -> Result<&[u8], String> {
        let reason = text(self.view.get("reason"));
        if !reason.is_empty() {
            return Err(reason);
        }
        self.entropy.as_deref().ok_or_else(|| LOCKED_REASON.to_string())
    }

    /// Sealed for this account. Whether the owner may change is the caller's check
    /// ([`allowed`]): this PC's run log of a read-only space's workflow is still sealed.
    fn seal(&self, value: &str) -> Result<String, String> {
        seal::seal_text(value, self.entropy.as_deref().ok_or(LOCKED_REASON)?).map_err(failed)
    }

    /// `_max_bytes`: a shared copy's limit is what still fits once sealed for the server.
    fn max_bytes(&self) -> usize {
        DOC_MAX_BYTES - if self.shared() { SHARED_SEAL_OVERHEAD } else { 0 }
    }

    fn too_big(&self) -> &'static str {
        if self.shared() { "too big to share" } else { "over 1 MB" }
    }

    /// A sealed JSON value of this account (None: locked, or not one of its own).
    fn open(&self, stored: &str) -> Option<Value> {
        serde_json::from_str(&seal::open_text(stored, self.entropy.as_deref()?).ok()?).ok()
    }
}

pub async fn store(api: &Api) -> Result<&Store, String> {
    api.repos.store().await.map_err(failed)
}

/// The account signed in now and its Local scope (`owned.account()` + `personal_scope`).
pub async fn scope(api: &Api) -> Result<Scope, String> {
    let s = store(api).await?;
    let scope = match account::entropy(s, api.repos.data_dir()).await {
        Ok((who, entropy)) => Scope::local(who.id, Some(entropy)),
        Err(err) if err.0 == LOCKED => Scope::local(account::current(s).await.map_err(failed)?.id, None),
        Err(err) => return Err(err.0),
    };
    if automations::has_legacy(s).await.map_err(failed)? {
        if scope.entropy.is_none() {
            return Err(LEGACY.into());
        }
        let _one = CLAIM.lock().await;
        claim_legacy(s, &scope).await?;
    }
    Ok(scope)
}

/// One claim at a time; a second caller finds the table empty when it gets the lock.
static CLAIM: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `owned._claim_legacy`: rows of the old shared `automations` table join the account
/// that opens workflows first, sealed for it (runs, last run and saved versions too).
async fn claim_legacy(s: &Store, scope: &Scope) -> Result<(), String> {
    for row in automations::list_all(s).await.map_err(failed)? {
        let old_id = text(row.get("id"));
        let wid = if valid_doc_key(&old_id) && old_id != FOLDERS_KEY { old_id.clone() } else { uuid4() };
        let mut doc = row.as_object().cloned().unwrap_or_default();
        doc.insert("id".into(), Value::String(wid.clone()));
        write(s, scope, &doc, &[]).await?;
        let all = row["runs"].as_array().cloned().unwrap_or_default();
        let kept = &all[all.len().saturating_sub(super::graph::RUN_CAP as usize)..];
        let runs = if kept.is_empty() { String::new() } else { scope.seal(&dumps(&Value::Array(kept.to_vec())))? };
        put_runtime(s, scope, &wid, json!({"runs": runs, "last_run": float(&row["last_run"]).unwrap_or(0.0)})).await?;
        let mut converted = Vec::new();
        for (version_id, stored) in automations::version_rows(s, old_id.clone()).await.map_err(failed)? {
            if seal::is_sealed(&stored) {
                continue;
            }
            if let Ok(plain) = serde_json::from_str::<Value>(&stored) {
                converted.push((version_id, scope.seal(&dumps(&plain))?));
            }
        }
        automations::reseal_versions(s, old_id.clone(), wid, converted).await.map_err(failed)?;
        automations::delete(s, old_id).await.map_err(failed)?;
    }
    Ok(())
}

/// `owned._space_scopes`: every shared space this account keeps a copy of, and whether
/// the list shows it (a space whose access was lost, or that isn't available now, is left
/// out: its workflows stay locked here until it is back or the copy goes).
async fn space_scopes(s: &Store, local: &Scope) -> Result<Vec<(Scope, bool)>, String> {
    if local.account == SIGNED_OUT {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for space in runtime::synced_spaces(s, local.account.clone()).await.map_err(failed)? {
        if !valid_space_id(&space) {
            continue;
        }
        let sync = plugin_data::sync_get(s, local.account.clone(), space.clone()).await.map_err(failed)?;
        let scope = shared_scope_from(&local.account, &space, &sync, local.entropy.is_none(), true, None);
        let (state, label, why) = (text(scope.get("state")), text(scope.get("label")), text(scope.get("reason")));
        let reason = match state.as_str() {
            "lost" => format!("You no longer have access to {label}. Its workflows on this PC are locked."),
            "unavailable" => format!("{label} isn't available right now{}. Its workflows can't change until it's back.", if why.is_empty() { String::new() } else { format!(" ({why})") }),
            "locked" => LOCKED_REASON.into(),
            "waiting" => format!("Waiting for {label}'s data. Read-only until it arrives."),
            "reset" => format!("{label}'s data was reset on the server. Read-only until you choose what to do with this PC's copy."),
            _ => String::new(),
        };
        // ponytail: the provider's own refusal text stays in the plugin host (its writes say it).
        let reason = if reason.is_empty() && !runtime::workflows_writable(s, local.account.clone(), space.clone()).await.map_err(failed)? { NO_PERMISSION.to_string() } else { reason };
        let listed = !UNLISTED.contains(&state.as_str());
        let view = json!({"id": space, "kind": "shared", "label": label, "state": state, "readOnly": !reason.is_empty(), "reason": reason, "kindLabel": "space"});
        out.push((Scope { account: local.account.clone(), entropy: local.entropy.clone(), id: space, view }, listed));
    }
    Ok(out)
}

/// `owned.owner_scopes`: Local first, then every listed shared space.
pub async fn owners(api: &Api) -> Result<Vec<Scope>, String> {
    let (s, local) = (store(api).await?, scope(api).await?);
    let spaces = space_scopes(s, &local).await?;
    split_forks_once(&api.repos.data_dir().to_string_lossy(), s, &local, &spaces).await;
    Ok(std::iter::once(local).chain(spaces.into_iter().filter(|(_, listed)| *listed).map(|(scope, _)| scope)).collect())
}

/// Data folder and account whose forked ids were split in this process.
static SPLIT: tokio::sync::Mutex<std::collections::BTreeSet<String>> = tokio::sync::Mutex::const_new(std::collections::BTreeSet::new());

/// [`split_forks`] once per process per account, before anything lists workflows. While
/// the account is locked nothing can be sealed, so the next call tries again; a split that
/// fails is tried again too, and never keeps the list from opening.
async fn split_forks_once(place: &str, s: &Store, local: &Scope, spaces: &[(Scope, bool)]) {
    if local.entropy.is_none() {
        return;
    }
    let key = format!("{place}\n{}", local.account);
    let mut done = SPLIT.lock().await;
    if done.contains(&key) {
        return;
    }
    let spaces: Vec<&Scope> = spaces.iter().map(|(scope, _)| scope).collect();
    match split_forks(s, local, &spaces).await {
        Ok(_) => {
            done.insert(key);
        }
        Err(why) => eprintln!("giving this PC's copies of shared workflows their own ids failed: {why}"),
    }
}

/// `owned._split_forks`: older builds saved a space's workflow into Local under the
/// space's id, so one id named two workflows and Delete or a move by id was refused for
/// good. Each such Local copy gets a fresh id (the space's copy keeps its own). The new ids.
async fn split_forks(s: &Store, local: &Scope, spaces: &[&Scope]) -> Result<Vec<String>, String> {
    let mut made = Vec::new();
    if spaces.is_empty() || local.entropy.is_none() {
        return Ok(made);
    }
    for row in plugin_data::rows(s, local.item(""), false).await.map_err(failed)? {
        let wid = text(row.get("key"));
        if wid == FOLDERS_KEY || row.get("deleted").is_some_and(truthy) {
            continue;
        }
        let mut in_a_space = false;
        for space in spaces {
            in_a_space |= plugin_data::get(s, space.item(&wid)).await.map_err(failed)?.is_some_and(|r| !r.get("deleted").is_some_and(truthy));
        }
        if in_a_space {
            made.extend(split(s, local, &wid).await?);
        }
    }
    Ok(made)
}

/// `owned._split`: this PC's Local copy of `workflow_id` under a new id. Its saved
/// versions, run log, last run, "Run on this PC" and Custom code approvals come along.
async fn split(s: &Store, local: &Scope, workflow_id: &str) -> Result<Option<String>, String> {
    let Some(mut doc) = find(s, local, workflow_id).await? else { return Ok(None) };
    let new_id = uuid4();
    doc.insert("id".into(), json!(new_id));
    let raw = encode_doc(&body(&doc));
    let sha256 = sha256_hex(&raw);
    let plain = String::from_utf8(raw).map_err(|e| e.to_string())?;
    let landed = plugin_data::Write { value: Some(local.seal(&plain)?), size: plain.len() as i64, sha256, ..Default::default() };
    let (old_item, new_item, old_id, made) = (local.item(workflow_id), local.item(&new_id), workflow_id.to_string(), new_id.clone());
    // One write: a split that fails leaves the copy as it was, never both or neither.
    s.writer
        .write("workflows::split_fork", move |conn| {
            plugin_data::upsert_in(conn, &new_item, &landed)?;
            plugin_data::delete_row_in(conn, &old_item)?;
            automations::copy_versions_in(conn, &old_id, &made)
        })
        .await
        .map_err(failed)?;
    // The run log is kept per id on this PC, so both copies keep what ran.
    let old = runtime::runtime_get(s, local.account.clone(), workflow_id.to_string()).await.map_err(failed)?;
    let (runs, last_run, run_here) = (text(old.get("runs")), float(&old["last_run"]).unwrap_or(0.0), truthy(&old["run_here"]));
    if !runs.is_empty() || last_run != 0.0 || run_here {
        put_runtime(s, local, &new_id, json!({"runs": runs, "last_run": last_run, "run_here": run_here})).await?;
    }
    if let Some(approved) = crate::store::kv::get_doc(s, APPROVALS, format!("code_approval:{workflow_id}")).await.map_err(failed)? {
        crate::store::kv::set_doc(s, APPROVALS, format!("code_approval:{new_id}"), approved).await.map_err(failed)?;
    }
    eprintln!("workflow {workflow_id}: this PC's Local copy of a space's workflow now has its own id, {new_id}");
    Ok(Some(new_id))
}

/// An action by an id that more than one owner holds: a Local copy among them gets its
/// own id at once and the windows relist, so choosing it again reaches the copy meant.
async fn untangle(api: &Api, s: &Store, owners: &[Scope]) -> String {
    let spaces: Vec<&Scope> = owners.iter().filter(|o| o.shared()).collect();
    match split_forks(s, &owners[0], &spaces).await {
        Ok(made) if !made.is_empty() => {
            announce(api);
            SPLIT_NOW.to_string()
        }
        Ok(_) => AMBIGUOUS.to_string(),
        Err(why) => why,
    }
}

/// `owned.held_unlisted`: why a left-out space that still holds this id refuses a save
/// (a Local copy under its id would shadow the space's copy once it is back).
async fn held_unlisted(s: &Store, local: &Scope, workflow_id: &str) -> Result<Option<String>, String> {
    for (scope, listed) in space_scopes(s, local).await? {
        if !listed && plugin_data::get(s, scope.item(workflow_id)).await.map_err(failed)?.is_some_and(|row| !row.get("deleted").is_some_and(truthy)) {
            return Ok(Some(text(scope.view.get("reason"))));
        }
    }
    Ok(None)
}

/// `scope_for`'s first question: is `owner` Local (`local`, `personal`, none)? A space id
/// is not; anything else is no owner.
pub fn is_local(owner: &str) -> Result<bool, String> {
    let key = owner.trim();
    if key.is_empty() || key == LOCAL || key == PERSONAL {
        Ok(true)
    } else if valid_space_id(key) {
        Ok(false)
    } else {
        Err(format!("unknown workflow owner: {key}"))
    }
}

pub(super) fn scope_for(owner: &str) -> Result<(), String> {
    is_local(owner).map(|_| ())
}

/// `owned.scope_for`: the index in `owners` of `owner` (Local first). A space this PC
/// keeps a copy of that the list leaves out refuses with why; any other id is no owner.
async fn owner_index(s: &Store, owners: &[Scope], owner: &str) -> Result<usize, String> {
    let key = owner_arg(owner);
    if is_local(&key)? {
        return Ok(0);
    }
    if let Some(i) = owners.iter().position(|o| o.is(&key)) {
        return Ok(i);
    }
    match space_scopes(s, &owners[0]).await?.into_iter().find(|(scope, _)| scope.id == key) {
        Some((scope, _)) => Err(text(scope.view.get("reason"))),
        None => Err(format!("unknown workflow owner: {key}")),
    }
}

/// `owned.writable`: refused while the owner is read-only here. A member who may not
/// change a space's workflows reads the provider's own reason.
async fn allowed(scope: &Scope) -> Result<(), String> {
    match scope.writable() {
        Err(why) if why == NO_PERMISSION && scope.shared() => {
            let told = host_call("workflow_spaces", json!({})).await.ok().map(|out| text(out["refusals"].get(scope.id.as_str())));
            Err(told.filter(|t| !t.is_empty()).unwrap_or(why))
        }
        other => other.map(|_| ()),
    }
}

/// One method of the plugin host (`panel_methods.py`): it holds the spaces provider and
/// the team engine. `{ok: false, error}` comes back as the error.
pub(crate) async fn host_call(method: &str, args: Value) -> Result<Value, String> {
    let pool = crate::plugins::pool().ok_or_else(|| NO_HOST.to_string())?;
    let out = pool.shared.call("panel_method", json!({"method": method, "args": args}), crate::plugins::PANEL_LIMIT).await?;
    if out.get("ok") == Some(&Value::Bool(false)) {
        return Err(Some(text(out.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "Not allowed".into()));
    }
    Ok(out)
}

tokio::task_local! {
    /// Who writes inside [`as_agent`]: (`agent`, the ducky's name).
    static WRITER: (String, String);
}

/// Writes made inside `run` are an agent's in a space's history and presence (`ducky`: its
/// name); any other write is the person's (a panel call).
pub async fn as_agent<F: std::future::Future>(ducky: String, run: F) -> F::Output {
    WRITER.scope(("agent".into(), ducky), run).await
}

fn writer() -> (String, String) {
    WRITER.try_with(Clone::clone).unwrap_or_else(|_| ("user".into(), String::new()))
}

/// `owned._team_write`: a write to a space's copy goes through the team engine's checks
/// (refused while someone else holds the item's lock or the space is paused), in one
/// write group whose id the row keeps, and presence says who edits it. A Local write is
/// just `write` (no group).
async fn team_write<T, F, Fut>(scope: &Scope, key: &str, message: &str, write: F) -> Result<T, String>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    if !scope.shared() {
        return write(String::new()).await;
    }
    let (actor, ducky) = writer();
    let item = json!({"space_id": scope.id, "plugin": DOC_PLUGIN, "kind": "doc", "key": key, "actor": actor, "ducky": ducky});
    let mut asked = item.clone();
    asked["message"] = json!(message.chars().take(200).collect::<String>());
    let group = host_call("space_write_begin", asked).await?["group"].clone();
    let out = write(group.as_str().unwrap_or_default().to_string()).await;
    let mut done = item;
    (done["group"], done["wrote"]) = (group, json!(out.is_ok()));
    if let Err(why) = host_call("space_write_end", done).await {
        // ponytail: the engine closes groups left open; the write itself landed or failed above.
        eprintln!("finishing the write of {key} in {} failed: {why}", scope.id);
    }
    out
}

/// `owned.holders`: the owners holding a workflow under this id (more than one only for a
/// duplicate id, which a delete or move by id alone must not guess at).
async fn holders(s: &Store, owners: &[Scope], workflow_id: &str) -> Result<Vec<usize>, String> {
    let mut out = Vec::new();
    for (i, scope) in owners.iter().enumerate() {
        if find(s, scope, workflow_id).await?.is_some() {
            out.push(i);
        }
    }
    Ok(out)
}

pub fn owner_key(wf: &Value) -> String {
    Some(text(wf.get("owner").and_then(|o| o.get("id")))).filter(|k| !k.is_empty()).unwrap_or_else(|| LOCAL.into())
}

/// Refuses an owner that isn't Local or a space on this PC's list, as `owner_index` does.
pub(super) async fn check_owner(api: &Api, owner: &str) -> Result<(), String> {
    let (s, owners) = (store(api).await?, owners(api).await?);
    owner_index(s, &owners, owner).await.map(|_| ())
}

pub(super) fn owner_arg(owner: &str) -> String {
    Some(owner.trim().to_string()).filter(|o| !o.is_empty()).unwrap_or_else(|| LOCAL.into())
}

pub fn announce(api: &Api) {
    api.publish(vec![json!({"type": "graphs_changed"})]);
}

/// `shared._round`: one sync round of each space now (the plugin host's sync, for the
/// account signed in there). Whether anything changed, and each failure.
pub async fn sync_rounds(spaces: &[String], force: bool) -> (bool, Vec<String>) {
    let (mut changed, mut errors) = (false, Vec::new());
    for space in spaces {
        match host_call("space_sync_round", json!({"space_id": space, "force": force})).await {
            Ok(out) => {
                changed |= truthy(&out["changed"]) || !truthy(&out["skipped"]);
                errors.extend(Some(text(out.get("error"))).filter(|e| !e.is_empty()));
            }
            Err(why) => errors.push(why),
        }
    }
    (changed, errors)
}

// --------------------------------------------------------------------------- docs

fn doc_of(row: Option<Doc>, scope: &Scope) -> Option<Doc> {
    let row = row?;
    if row.get("deleted").is_some_and(truthy) {
        return None;
    }
    let mut doc = scope.open(row.get("value")?.as_str()?)?.as_object()?.clone();
    doc.insert("id".into(), row.get("key")?.clone());
    Some(doc)
}

async fn docs(s: &Store, scope: &Scope) -> Result<Vec<Doc>, String> {
    let rows = plugin_data::rows(s, scope.item(""), true).await.map_err(failed)?;
    Ok(rows.into_iter().filter(|r| r.get("key").and_then(Value::as_str) != Some(FOLDERS_KEY)).filter_map(|r| doc_of(Some(r), scope)).collect())
}

/// One owner's copy of a workflow.
async fn find(s: &Store, scope: &Scope, workflow_id: &str) -> Result<Option<Doc>, String> {
    let wid = workflow_id.trim();
    if !valid_doc_key(wid) || wid == FOLDERS_KEY {
        return Ok(None);
    }
    Ok(doc_of(plugin_data::get(s, scope.item(wid)).await.map_err(failed)?, scope))
}

/// `owned.find`: the owner holding a workflow, and its copy. An id held by more than one
/// owner resolves to the first space's copy (this PC follows the team's), `owner`'s copy
/// first when it holds one.
async fn find_in(s: &Store, owners: &[Scope], workflow_id: &str, owner: &str) -> Result<Option<(usize, Doc)>, String> {
    let mut order: Vec<usize> = (0..owners.len()).collect();
    order.sort_by_key(|&i| !owners[i].shared());
    if !owner.trim().is_empty() {
        order.sort_by_key(|&i| !owners[i].is(owner));
    }
    for i in order {
        if let Some(doc) = find(s, &owners[i], workflow_id).await? {
            return Ok(Some((i, doc)));
        }
    }
    Ok(None)
}

/// [`find_in`] over the account's owners now.
async fn locate(api: &Api, workflow_id: &str) -> Result<Option<(Scope, Doc)>, String> {
    let (s, mut owners) = (store(api).await?, owners(api).await?);
    Ok(find_in(s, &owners, workflow_id, "").await?.map(|(i, doc)| (owners.swap_remove(i), doc)))
}

/// `_body`: the synced part of a workflow (`created_by` only when set).
fn body(doc: &Doc) -> Value {
    let mut out = Doc::new();
    for key in DOC_FIELDS {
        if key != "created_by" || doc.get(key).is_some_and(truthy) {
            out.insert(key.into(), doc.get(key).cloned().unwrap_or(Value::Null));
        }
    }
    Value::Object(out)
}

/// `versions.snapshot` (+ its note).
fn snapshot(doc: &Doc) -> Value {
    let mut out: Doc = ["id", "name", "description", "enabled", "folder", "graph", "updated"].iter().map(|k| (k.to_string(), doc.get(*k).cloned().unwrap_or(Value::Null))).collect();
    if doc.get("note").is_some_and(truthy) {
        out.insert("note".into(), doc["note"].clone());
    }
    Value::Object(out)
}

/// `owned.write`: the doc's synced part, and the saved copies in `versions`, in one write.
async fn write(s: &Store, scope: &Scope, doc: &Doc, versions: &[&Doc]) -> Result<(), String> {
    let raw = encode_doc(&body(doc));
    if raw.len() > scope.max_bytes() {
        return Err(format!("This workflow is {}. Split it into smaller workflows.", scope.too_big()));
    }
    let wid = text(doc.get("id"));
    let message = format!("Workflow {}", Some(text(doc.get("name"))).filter(|n| !n.is_empty()).unwrap_or_else(|| wid.clone()));
    put_doc(s, scope, &wid, raw, versions.iter().map(|v| (float(v.get("updated").unwrap_or(&Value::Null)).unwrap_or(0.0), dumps(&snapshot(v)))).collect(), &message).await
}

/// One doc (and saved copies) written, unless it is unchanged; a space's copy is queued
/// to push in its write group ([`team_write`]).
async fn put_doc(s: &Store, scope: &Scope, key: &str, raw: Vec<u8>, versions: Vec<(f64, String)>, message: &str) -> Result<(), String> {
    let sha = sha256_hex(&raw);
    let item = scope.item(key);
    let old = plugin_data::get(s, item.clone()).await.map_err(failed)?;
    let unchanged = old.is_some_and(|o| !o.get("deleted").is_some_and(truthy) && o.get("sha256").and_then(Value::as_str) == Some(sha.as_str()));
    let plain = String::from_utf8(raw).map_err(|e| e.to_string())?;
    let sealed = if unchanged { None } else { Some(scope.seal(&plain)?) };
    let snaps: Vec<(f64, String)> = versions.into_iter().map(|(at, snap)| Ok((at, scope.seal(&snap)?))).collect::<Result<_, String>>()?;
    let (wid, size, dirty, changes) = (key.to_string(), plain.len() as i64, scope.shared(), sealed.is_some());
    let put = |group_id: String| async move {
        s.writer
            .write("workflows::write", move |conn| {
                for (at, snap) in &snaps {
                    automations::archive_in(conn, &wid, *at, snap)?;
                }
                match sealed {
                    Some(value) => plugin_data::upsert_in(conn, &item, &plugin_data::Write { value: Some(value), size, sha256: sha, dirty, group_id, ..Default::default() }),
                    None => Ok(()),
                }
            })
            .await
            .map_err(failed)
    };
    if !changes {
        return put(String::new()).await;
    }
    team_write(scope, key, message, put).await
}

/// `owned.remove`: false when the owner holds no live copy. Always a tombstone in a
/// space's copy: the server may hold it even at rev 0 (a push in flight, a lost answer),
/// and a delete of an item it never had is harmless.
async fn remove_doc(s: &Store, scope: &Scope, key: &str) -> Result<bool, String> {
    let item = scope.item(key);
    if !plugin_data::get(s, item.clone()).await.map_err(failed)?.is_some_and(|o| !o.get("deleted").is_some_and(truthy)) {
        return Ok(false);
    }
    let tombstone = scope.shared();
    team_write(scope, key, &format!("Deleted workflow {key}"), |group| async move { plugin_data::remove(s, item, tombstone, None, group).await.map_err(failed) }).await?;
    Ok(true)
}

async fn state(s: &Store, scope: &Scope, workflow_id: &str) -> Result<Value, String> {
    let row = runtime::runtime_get(s, scope.account.clone(), workflow_id.into()).await.map_err(failed)?;
    Ok(json!({"last_run": row["last_run"], "run_here": row["run_here"]}))
}

async fn runs(s: &Store, scope: &Scope, workflow_id: &str) -> Result<Vec<Value>, String> {
    let row = runtime::runtime_get(s, scope.account.clone(), workflow_id.into()).await.map_err(failed)?;
    let stored = text(row.get("runs"));
    Ok(if stored.is_empty() { Vec::new() } else { scope.open(&stored).and_then(|v| v.as_array().cloned()).unwrap_or_default() })
}

async fn put_runtime(s: &Store, scope: &Scope, workflow_id: &str, fields: Value) -> Result<(), String> {
    let fields = fields.as_object().cloned().unwrap_or_default();
    runtime::runtime_put(s, scope.account.clone(), workflow_id.into(), fields).await.map_err(failed)
}

// --------------------------------------------------------------------------- views

/// `_view`: a workflow as the editor reads it.
pub fn view(doc: &Doc, owner: &Value, state: &Value, runs: Vec<Value>) -> Value {
    let mut out = json!({
        "id": text(doc.get("id")),
        "name": text(doc.get("name")),
        "description": text(doc.get("description")),
        "enabled": !matches!(doc.get("enabled"), Some(enabled) if !truthy(enabled)),
        "folder": normalize_folder(doc.get("folder")),
        "graph": normalize_graph(doc.get("graph").unwrap_or(&Value::Null)),
        "updated": float(doc.get("updated").unwrap_or(&Value::Null)).unwrap_or(0.0),
        "keep_runs": keep_runs(Some(&Value::Object(doc.clone()))),
        "runs": runs,
        "last_run": float(&state["last_run"]).unwrap_or(0.0),
        "run_here": truthy(&state["run_here"]),
        "owner": owner,
    });
    if let Some(made) = doc.get("created_by").filter(|c| c.is_object()) {
        out["created_by"] = made.clone();
    }
    out
}

/// `_summary`: one row of the list.
pub fn summary(wf: &Value, triggers: &HashSet<String>) -> Value {
    let nodes = wf["graph"]["nodes"].as_array().cloned().unwrap_or_default();
    json!({
        "id": wf["id"],
        "name": text(wf.get("name")),
        "description": text(wf.get("description")),
        "enabled": truthy(&wf["enabled"]),
        "folder": normalize_folder(wf.get("folder")),
        "updated": float(&wf["updated"]).unwrap_or(0.0),
        "last_run": float(&wf["last_run"]).unwrap_or(0.0),
        "node_count": nodes.len(),
        "owner": wf["owner"],
        "run_here": truthy(&wf["run_here"]),
        "trigger": trigger_of(&nodes, triggers),
        "signature": signature_of(&nodes),
    })
}

/// `all_workflows`: every workflow of the account (no run logs), newest first.
pub async fn all_workflows(api: &Api) -> Result<Vec<Value>, String> {
    let (s, owners) = (store(api).await?, owners(api).await?);
    let mut out = Vec::new();
    for scope in &owners {
        let owner = scope.owner();
        for doc in docs(s, scope).await? {
            out.push(view(&doc, &owner, &state(s, scope, &text(doc.get("id"))).await?, Vec::new()));
        }
    }
    out.sort_by(|a, b| {
        let (ua, ub) = (a["updated"].as_f64().unwrap_or(0.0), b["updated"].as_f64().unwrap_or(0.0));
        ub.total_cmp(&ua).then_with(|| text(a.get("name")).cmp(&text(b.get("name"))))
    });
    Ok(out)
}

/// `get_workflow`: one workflow with its run log, None when this account has none by that id.
pub async fn get_workflow(api: &Api, workflow_id: &str) -> Result<Option<Value>, String> {
    let wid = workflow_id.trim();
    if wid.is_empty() {
        return Ok(None);
    }
    let s = store(api).await?;
    let Some((scope, doc)) = locate(api, wid).await? else { return Ok(None) };
    Ok(Some(view(&doc, &scope.owner(), &state(s, &scope, wid).await?, runs(s, &scope, wid).await?)))
}

// --------------------------------------------------------------------------- saving

pub fn has_code(graph: &Value) -> bool {
    graph["nodes"].as_array().is_some_and(|nodes| nodes.iter().any(|n| n["type"] == CODE_TYPE))
}

/// `_with_code`: Custom code nodes checked and filled in (V8 checks the syntax, so it runs
/// on a blocking thread); a graph without them is stored as it is. A shared workflow
/// holds no code.
async fn with_code(graph: Value, before: Value, shared: bool) -> Result<Value, String> {
    if !has_code(&graph) {
        return Ok(graph);
    }
    if shared {
        return Err(SHARED_REFUSAL.into());
    }
    tokio::task::spawn_blocking(move || super::code_check::with_code(graph, &before)).await.map_err(|e| e.to_string())?
}

/// `_merge`: the fields a save sends, over the stored copy.
async fn merge(out: &mut Doc, doc: &Doc, shared: bool) -> Result<(), String> {
    if doc.contains_key("name") {
        let name = stripped(doc.get("name"));
        if !name.is_empty() {
            out.insert("name".into(), json!(name));
        }
    }
    if doc.contains_key("description") {
        out.insert("description".into(), json!(text(doc.get("description"))));
    }
    if doc.contains_key("enabled") {
        out.insert("enabled".into(), json!(truthy(&doc["enabled"])));
    }
    if doc.contains_key("folder") {
        out.insert("folder".into(), json!(normalize_folder(doc.get("folder"))));
    }
    if doc.contains_key("keep_runs") {
        out.insert("keep_runs".into(), json!(keep_runs(Some(&Value::Object(doc.clone())))));
    }
    if let Some(made) = doc.get("created_by").and_then(Value::as_object) {
        if !out.get("created_by").is_some_and(truthy) {
            out.insert("created_by".into(), json!({"conv_id": text(made.get("conv_id")), "name": text(made.get("name"))}));
        }
    }
    if doc.contains_key("graph") {
        let before = out.get("graph").cloned().unwrap_or(Value::Null);
        out.insert("graph".into(), with_code(normalize_graph(&doc["graph"]), before, shared).await?);
    }
    Ok(())
}

/// `empty_workflow`.
fn empty_workflow(name: &str) -> Doc {
    let name = Some(name.trim().to_string()).filter(|n| !n.is_empty()).unwrap_or_else(|| "Untitled".into());
    let out = json!({"id": uuid4(), "name": name, "description": "", "enabled": true, "folder": "", "graph": {"nodes": [], "edges": []}, "updated": now()});
    out.as_object().cloned().unwrap_or_default()
}

/// `_db_save`: create or update, in the doc's owner (a new one in `owner`, Local or a
/// shared space). A new shared workflow runs on the PC of the member who made it.
pub(super) async fn db_save(api: &Api, doc: &Doc, owner: &str, archive: bool) -> Result<Value, String> {
    let (s, mut owners) = (store(api).await?, owners(api).await?);
    let wid = stripped(doc.get("id"));
    let hit = if wid.is_empty() { None } else { find_in(s, &owners, &wid, owner).await? };
    let (existing, scope) = match hit {
        Some((i, found)) => (Some(found), owners.swap_remove(i)),
        None => {
            if !wid.is_empty() {
                if let Some(why) = held_unlisted(s, &owners[0], &wid).await? {
                    return Err(why);
                }
            }
            let i = owner_index(s, &owners, owner).await?;
            (None, owners.swap_remove(i))
        }
    };
    if existing.is_none() && !wid.is_empty() && (!valid_doc_key(&wid) || wid == FOLDERS_KEY) {
        return Err(BAD_ID.into());
    }
    allowed(&scope).await?;
    let mut out = existing.clone().unwrap_or_else(|| empty_workflow(&Some(text(doc.get("name"))).filter(|n| !n.is_empty()).unwrap_or_else(|| "Untitled".into())));
    if !wid.is_empty() {
        out.insert("id".into(), json!(wid));
    }
    merge(&mut out, doc, scope.shared()).await?;
    if archive {
        let before = existing.as_ref().and_then(|e| float(e.get("updated").unwrap_or(&Value::Null))).unwrap_or(0.0);
        out.insert("updated".into(), json!(now().max(before + 1e-6)));
    }
    let wid = text(out.get("id"));
    let mut first = None;
    if let Some(e) = existing.as_ref().filter(|_| archive) {
        if !automations::has_versions(s, wid.clone()).await.map_err(failed)? {
            first = Some(e);
        }
    }
    let versions: Vec<&Doc> = if archive { first.into_iter().chain([&out]).collect() } else { Vec::new() };
    write(s, &scope, &out, &versions).await?;
    if existing.is_none() && scope.shared() {
        put_runtime(s, &scope, &wid, json!({"run_here": true})).await?;
    }
    Ok(view(&out, &scope.owner(), &state(s, &scope, &wid).await?, runs(s, &scope, &wid).await?))
}

/// `save_workflow`, as the panel calls it: `doc` and any other field sent beside it.
pub async fn save_workflow(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let mut payload = args.get("doc").and_then(Value::as_object).cloned().unwrap_or_default();
    for (key, value) in &args {
        if key != "doc" && key != "owner" {
            payload.insert(key.clone(), value.clone());
        }
    }
    let owner = text(args.get("owner"));
    let base = payload.remove("base_updated");
    let saved = {
        let _one = SAVE.lock().await;
        let wid = stripped(payload.get("id"));
        if let Some(base) = base.filter(|b| !b.is_null() && b != "") {
            if !wid.is_empty() {
                let Some(base) = float(&base) else { return refused(format!("could not convert string to float: {}", crate::store::pyjson::repr(&base))) };
                let current = match get_workflow(&api, &wid).await {
                    Ok(current) => current,
                    Err(why) => return refused(why),
                };
                if let Some(current) = current {
                    if float(&current["updated"]).unwrap_or(0.0) > base {
                        return Ok(json!({"ok": false, "conflict": true, "error": STALE, "workflow": current}));
                    }
                }
            }
        }
        match db_save(&api, &payload, &owner, true).await {
            Ok(saved) => saved,
            Err(why) => return refused(why),
        }
    };
    announce(&api);
    Ok(json!({"ok": true, "workflow": saved}))
}

pub fn refused(why: String) -> Result<Value, String> {
    Ok(json!({"ok": false, "error": if why.is_empty() { "Not allowed".into() } else { why }}))
}

fn found(wf: Option<Value>) -> Value {
    match wf {
        Some(wf) => json!({"ok": true, "workflow": wf}),
        None => json!({"ok": false, "error": NOT_FOUND}),
    }
}

pub async fn list_workflows(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let triggers = trigger_types(&plugins(&api).await);
    let rows = match all_workflows(&api).await {
        Ok(rows) => rows,
        Err(why) => return refused(why),
    };
    Ok(json!({"ok": true, "workflows": rows.iter().map(|wf| summary(wf, &triggers)).collect::<Vec<_>>()}))
}

/// `get_workflow`, with a fresh media link on every picked file and run output (`refresh_links`).
pub async fn get_workflow_call(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    match get_workflow(&api, &text(args.get("workflow_id"))).await {
        Ok(Some(wf)) => {
            let data_dir = api.repos.data_dir().to_path_buf();
            let wf = tokio::task::spawn_blocking(move || super::nodes::files::refresh_links(&data_dir, wf)).await.map_err(|e| e.to_string())?;
            Ok(found(Some(wf)))
        }
        Ok(None) => Ok(found(None)),
        Err(why) => refused(why),
    }
}

pub async fn delete_workflow(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let wid = stripped(args.get("workflow_id"));
    if wid.is_empty() {
        return Ok(json!({"ok": false, "error": NOT_FOUND}));
    }
    let outcome = async {
        let (s, owners) = (store(&api).await?, owners(&api).await?);
        let held = holders(s, &owners, &wid).await?;
        if held.len() > 1 {
            return Err(untangle(&api, s, &owners).await);
        }
        let Some(&i) = held.first() else { return Ok(false) };
        let scope = &owners[i];
        allowed(scope).await?;
        let ok = remove_doc(s, scope, &wid).await?;
        runtime::runtime_delete(s, scope.account.clone(), vec![wid.clone()]).await.map_err(failed)?;
        Ok::<bool, String>(ok)
    }
    .await;
    match outcome {
        // ponytail: Python also forgets the workflow's Custom code approvals; they move with R6.2.
        Ok(true) => {
            announce(&api);
            Ok(json!({"ok": true}))
        }
        Ok(false) => Ok(json!({"ok": false, "error": NOT_FOUND})),
        Err(why) => refused(why),
    }
}

/// `bundles._discard`: undo one workflow an unfinished import wrote.
pub(super) async fn discard(api: &Api, workflow_id: &str) {
    if let (Ok(s), Ok(Some((scope, _)))) = (store(api).await, locate(api, workflow_id).await) {
        let _ = remove_doc(s, &scope, workflow_id).await;
    }
}

/// `copy_workflow`: a copy (new id) or a move (same id) to Local or a shared space. A
/// copy's Custom code may run on its own only where the original's could; a shared
/// workflow holds no code.
pub async fn copy_workflow(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (wid, owner, moving) = (stripped(args.get("workflow_id")), text(args.get("owner")), args.get("move").is_some_and(truthy));
    let outcome = async {
        let _one = SAVE.lock().await;
        let (s, owners) = (store(&api).await?, owners(&api).await?);
        let held = holders(s, &owners, &wid).await?;
        if moving && held.len() > 1 {
            return Err(untangle(&api, s, &owners).await);
        }
        let Some((src, doc)) = find_in(s, &owners, &wid, "").await? else { return Ok(None) };
        let dst = owner_index(s, &owners, &owner).await?;
        allowed(&owners[dst]).await?;
        if owners[dst].shared() && doc.get("graph").is_some_and(has_code) {
            return Err(SHARED_REFUSAL.to_string());
        }
        if moving {
            allowed(&owners[src]).await?;
            if src == dst {
                return Ok(Some(get_workflow(&api, &wid).await?.unwrap_or_else(|| json!({}))));
            }
        }
        let mut out = doc.clone();
        out.insert("id".into(), json!(if moving { text(doc.get("id")) } else { uuid4() }));
        out.insert("updated".into(), json!(now()));
        let new_id = text(out.get("id"));
        write(s, &owners[dst], &out, &[&out]).await?;
        if moving {
            remove_doc(s, &owners[src], &new_id).await?;
        }
        if owners[dst].shared() {
            put_runtime(s, &owners[dst], &new_id, json!({"run_here": true})).await?;
        }
        if !moving {
            // `carry_approvals`: the copy's code runs on its own where the same node's same code could.
            for node in doc.get("graph").and_then(|g| g["nodes"].as_array()).into_iter().flatten().filter(|n| n["type"] == CODE_TYPE) {
                let (nid, sha) = (text(node.get("id")), text(node["config"].get("code_sha")));
                if !sha.is_empty() && code_approved(&api, &wid, &nid, &sha).await {
                    approve_code_held(s, &new_id, &nid, &sha, "copy").await?;
                }
            }
        }
        Ok(Some(get_workflow(&api, &new_id).await?.unwrap_or_else(|| json!({}))))
    }
    .await;
    match outcome {
        Ok(Some(wf)) => {
            announce(&api);
            Ok(json!({"ok": true, "workflow": wf}))
        }
        Ok(None) => Ok(json!({"ok": false, "error": NOT_FOUND})),
        Err(why) => refused(why),
    }
}

// --------------------------------------------------------------------------- folders

pub(super) async fn listed_folders(api: &Api, owner: &str) -> Result<Vec<String>, String> {
    let key = owner_arg(owner);
    let (s, owners) = (store(api).await?, owners(api).await?);
    let Some(scope) = owners.iter().find(|o| o.is(&key)) else { return Ok(Vec::new()) };
    let doc = doc_of(plugin_data::get(s, scope.item(FOLDERS_KEY)).await.map_err(failed)?, scope).unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    for path in doc.get("folders").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        let path = folder_of(path);
        if !path.is_empty() && !out.contains(&path) {
            out.push(path);
        }
    }
    Ok(out)
}

/// `_put_folders`: store the owner's folder list; false when it already was that.
pub(super) async fn put_folders(api: &Api, owner: &str, paths: Vec<String>) -> Result<bool, String> {
    let mut clean: Vec<String> = Vec::new();
    for path in paths.iter().map(|p| folder_of(p)) {
        if !path.is_empty() && !clean.contains(&path) {
            clean.push(path);
        }
    }
    if clean == listed_folders(api, owner).await? {
        return Ok(false);
    }
    let (s, owners) = (store(api).await?, owners(api).await?);
    let scope = &owners[owner_index(s, &owners, owner).await?];
    allowed(scope).await?;
    clean.truncate(FOLDERS_MAX);
    let raw = encode_doc(&json!({"folders": clean}));
    if raw.len() > scope.max_bytes() {
        return Err(format!("The folder list is {}. Use fewer or shorter folder names.", scope.too_big()));
    }
    put_doc(s, scope, FOLDERS_KEY, raw, Vec::new(), "Workflow folders").await?;
    Ok(true)
}

/// `bundles._move_tree`: folder `src_path`'s tree (`bundle`, as exported) moved to another
/// owner with the same ids, so calls from outside keep working. The whole tree lands in
/// `dst_key`/`parent` first (undone if any of it fails), then the source goes.
pub(super) async fn move_tree(api: &Api, bundle: &Value, src_key: &str, src_path: &str, dst_key: &str, parent: &str) -> Result<Value, String> {
    use super::bundles::{calls_of, free_folder, join, workflow_fields};
    let rows = bundle["workflows"].as_array().cloned().unwrap_or_default();
    let (s, owners) = (store(api).await?, owners(api).await?);
    let (src, dst) = (owner_index(s, &owners, src_key).await?, owner_index(s, &owners, dst_key).await?);
    let (src, dst) = (&owners[src], &owners[dst]);
    allowed(src).await?;
    allowed(dst).await?;
    if dst.shared() && rows.iter().any(|row| has_code(&row["graph"])) {
        return Err(SHARED_REFUSAL.into());
    }
    let fields = workflow_fields(api).await;
    let ids: HashSet<String> = rows.iter().map(|row| text(row.get("key"))).collect();
    let outside: std::collections::BTreeSet<String> = rows.iter().flat_map(|row| calls_of(&row["graph"], &fields)).filter(|r| !ids.contains(r)).collect();
    let (root, moved) = {
        let _one = SAVE.lock().await;
        let root = free_folder(api, dst_key, parent, &text(bundle.get("root"))).await?;
        let before = listed_folders(api, dst_key).await?;
        let wanted: Vec<String> = std::iter::once(root.clone()).chain(bundle["folders"].as_array().into_iter().flatten().map(|f| join(&root, &text(Some(f))))).collect();
        remember_folders(api, dst_key, &wanted).await?;
        let mut written: Vec<String> = Vec::new();
        for row in &rows {
            let wid = text(row.get("key"));
            let doc = json!({"id": wid, "name": row["name"], "description": row["description"], "enabled": row["enabled"], "folder": join(&root, &text(row.get("folder"))), "graph": row["graph"], "updated": now()});
            let doc = doc.as_object().cloned().unwrap_or_default();
            if let Err(why) = write(s, dst, &doc, &[&doc]).await {
                for wid in &written {
                    let _ = remove_doc(s, dst, wid).await;
                }
                let _ = put_folders(api, dst_key, before).await;
                return Err(why);
            }
            written.push(wid);
        }
        for wid in written.iter().filter(|_| dst.shared()) {
            put_runtime(s, dst, wid, json!({"run_here": true})).await?;
        }
        for wid in &written {
            remove_doc(s, src, wid).await?;
        }
        drop_folders(api, src_key, src_path).await?;
        (root, written.len())
    };
    announce(api);
    let made: Vec<Value> = rows.iter().map(|row| json!({"key": row["key"], "id": row["key"], "name": row["name"]})).collect();
    Ok(json!({"folder": root, "owner": owner_arg(dst_key), "outside": outside, "moved": moved, "workflows": made}))
}

/// `drop_folders`: forget a folder and everything under it in the owner's folder list
/// (its workflows are not touched). False when nothing was listed there.
pub(super) async fn drop_folders(api: &Api, owner: &str, path: &str) -> Result<bool, String> {
    let src = folder_of(path);
    let listed = listed_folders(api, owner).await?;
    let kept: Vec<String> = if src.is_empty() { Vec::new() } else { listed.iter().filter(|f| moved_path(f, &src, &src).is_none()).cloned().collect() };
    Ok(kept != listed && put_folders(api, owner, kept).await?)
}

pub(super) async fn remember_folders(api: &Api, owner: &str, paths: &[String]) -> Result<bool, String> {
    let listed = listed_folders(api, owner).await?;
    let new: Vec<String> = paths.iter().map(|p| folder_of(p)).filter(|p| !p.is_empty() && !listed.contains(p)).collect();
    if new.is_empty() {
        return Ok(false);
    }
    put_folders(api, owner, listed.into_iter().chain(new).collect()).await
}

/// `folders_of`: the folder list and every folder a workflow is filed in, with the
/// folders around them, sorted.
pub async fn folders_of(api: &Api, owner: &str, rows: &[Value]) -> Result<Vec<String>, String> {
    let key = owner_arg(owner);
    let mut paths: HashSet<String> = listed_folders(api, &key).await?.into_iter().collect();
    paths.extend(rows.iter().filter(|wf| owner_key(wf) == key).map(|wf| normalize_folder(wf.get("folder"))));
    let mut out: HashSet<String> = HashSet::new();
    for path in paths.iter().filter(|p| !p.is_empty()) {
        let parts: Vec<&str> = path.split('/').collect();
        out.extend((1..=parts.len()).map(|i| parts[..i].join("/")));
    }
    let mut out: Vec<String> = out.into_iter().collect();
    sort_folders(&mut out);
    Ok(out)
}

pub async fn add_workflow_folder(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let outcome = async {
        let clean = normalize_folder(args.get("path"));
        if clean.is_empty() {
            return Err("Name the folder".to_string());
        }
        let key = owner_arg(&text(args.get("owner")));
        let changed = {
            let _one = SAVE.lock().await;
            remember_folders(&api, &key, &[clean]).await?
        };
        if changed {
            announce(&api);
        }
        folders_of(&api, &key, &all_workflows(&api).await?).await
    }
    .await;
    match outcome {
        Ok(folders) => Ok(json!({"ok": true, "folders": folders})),
        Err(why) => refused(why),
    }
}

/// `set_folder`: file one workflow in a folder of its owner (no saved version).
pub async fn set_workflow_folder(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let wid = stripped(args.get("workflow_id"));
    let outcome = async {
        let Some(wf) = get_workflow(&api, &wid).await? else { return Ok(None) };
        let doc = json!({"id": wid, "folder": normalize_folder(args.get("folder"))}).as_object().cloned().unwrap_or_default();
        let key = owner_key(&wf);
        let out = {
            let _one = SAVE.lock().await;
            let out = db_save(&api, &doc, &key, false).await?;
            let old = normalize_folder(wf.get("folder"));
            if !old.is_empty() && old != text(out.get("folder")) {
                remember_folders(&api, &key, &[old]).await?;
            }
            out
        };
        announce(&api);
        Ok(Some(out))
    }
    .await;
    match outcome {
        Ok(wf) => Ok(found(wf)),
        Err(why) => refused(why),
    }
}

/// `move_folder`: rename or move a folder and its subfolders inside one owner; moving
/// it into its parent deletes it, keeping the workflows.
pub async fn move_workflow_folder(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let outcome = async {
        let (src, dst) = (normalize_folder(args.get("path")), normalize_folder(args.get("new_path")));
        if src.is_empty() {
            return Err("Choose a folder to move".to_string());
        }
        if dst == src || dst.starts_with(&format!("{src}/")) {
            return if dst != src { Err("A folder can't move inside itself".into()) } else { Ok(0) };
        }
        let key = owner_arg(&text(args.get("owner")));
        let mut moved = 0;
        let changed = {
            let _one = SAVE.lock().await;
            for wf in all_workflows(&api).await? {
                if owner_key(&wf) != key {
                    continue;
                }
                let Some(folder) = moved_path(&normalize_folder(wf.get("folder")), &src, &dst) else { continue };
                let doc = json!({"id": wf["id"], "folder": folder}).as_object().cloned().unwrap_or_default();
                db_save(&api, &doc, &key, false).await?;
                moved += 1;
            }
            let listed = listed_folders(&api, &key).await?;
            let relisted: Vec<String> = listed.iter().map(|f| moved_path(f, &src, &dst).unwrap_or_else(|| f.clone())).collect();
            relisted != listed && put_folders(&api, &key, relisted).await?
        };
        if moved > 0 || changed {
            announce(&api);
        }
        Ok(moved)
    }
    .await;
    match outcome {
        Ok(moved) => Ok(json!({"ok": true, "moved": moved})),
        Err(why) => refused(why),
    }
}

// --------------------------------------------------------------------------- per-PC state

pub async fn set_workflow_run_here(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let wid = text(args.get("workflow_id"));
    let outcome = async {
        let s = store(&api).await?;
        let Some((scope, _)) = locate(&api, &wid).await? else { return Ok(None) };
        put_runtime(s, &scope, wid.trim(), json!({"run_here": args.get("on").is_some_and(truthy)})).await?;
        announce(&api);
        get_workflow(&api, &wid).await
    }
    .await;
    match outcome {
        Ok(wf) => Ok(found(wf)),
        Err(why) => refused(why),
    }
}

/// `files._safe`: a run or workflow id as one folder name.
fn safe(raw: &str) -> String {
    let cleaned: String = raw.trim().chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(80).collect();
    if cleaned.is_empty() { "run".into() } else { cleaned }
}

/// The files of runs the log no longer keeps (`files.drop_run_folders`).
pub async fn drop_run_folders(data_dir: PathBuf, workflow_id: &str, runs: &[Value]) {
    let folder = data_dir.join("workflow_media").join(safe(workflow_id));
    let ids: Vec<String> = runs.iter().map(|r| text(r.get("run"))).filter(|r| !r.is_empty()).collect();
    let _ = tokio::task::spawn_blocking(move || {
        for id in ids {
            #[allow(clippy::disallowed_methods)] // on a blocking thread
            let _ = std::fs::remove_dir_all(folder.join(safe(&id)));
        }
    })
    .await;
}

pub async fn clear_workflow_runs(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let wid = text(args.get("workflow_id"));
    let outcome = async {
        let s = store(&api).await?;
        let Some((scope, doc)) = locate(&api, &wid).await? else { return Ok(false) };
        let id = text(doc.get("id"));
        let dropped = runs(s, &scope, &id).await?;
        put_runtime(s, &scope, &id, json!({"runs": ""})).await?;
        drop_run_folders(api.repos.data_dir().to_path_buf(), &wid, &dropped).await;
        Ok::<bool, String>(true)
    }
    .await;
    match outcome {
        Ok(true) => Ok(json!({"ok": true})),
        Ok(false) => Ok(json!({"ok": false, "error": NOT_FOUND})),
        Err(why) => refused(why),
    }
}


/// `owned._for_log`: a step keeps what the log shows (its values stay once, in the run's
/// `node_outputs`), and its raw result only when it failed.
fn for_log(run: &Value) -> Value {
    fn steps(rows: &Value) -> Value {
        Value::Array(
            rows.as_array()
                .into_iter()
                .flatten()
                .map(|row| match row.as_object() {
                    Some(fields) => {
                        let failed = fields.get("ok") == Some(&Value::Bool(false));
                        let mut kept: Fields = fields.iter().filter(|(k, _)| *k != "outputs" && (*k != "result" || failed)).map(|(k, v)| (k.clone(), v.clone())).collect();
                        if let Some(sub) = kept.get("substeps").map(steps) {
                            kept.insert("substeps".into(), sub);
                        }
                        Value::Object(kept)
                    }
                    None => row.clone(),
                })
                .collect(),
        )
    }
    let mut out = run.clone();
    if let Some(fields) = out.as_object_mut() {
        if let Some(rows) = fields.get("steps").filter(|s| s.is_array()).map(steps) {
            fields.insert("steps".into(), rows);
        }
    }
    out
}

/// `store.append_run`: add a run to this PC's log, keep the newest `keep_runs`, and drop
/// the files of the runs that went. A workflow this account has no copy of logs nothing.
pub async fn append_run(api: &Api, workflow_id: &str, run: Value) -> Result<(), String> {
    let s = store(api).await?;
    let Some((scope, doc)) = locate(api, workflow_id).await? else { return Ok(()) };
    let id = text(doc.get("id"));
    let at = float(run.get("ended").unwrap_or(&Value::Null)).or_else(|| float(run.get("started").unwrap_or(&Value::Null))).unwrap_or_else(now);
    let mut every: Vec<Value> = runs(s, &scope, &id).await?.iter().map(for_log).collect();
    every.push(for_log(&run));
    let cut = every.len().saturating_sub(keep_runs(Some(&Value::Object(doc))).max(1) as usize);
    let sealed = scope.seal(&dumps(&Value::Array(every[cut..].to_vec())))?;
    put_runtime(s, &scope, &id, json!({"runs": sealed, "last_run": at})).await?;
    drop_run_folders(api.repos.data_dir().to_path_buf(), &id, &every[..cut]).await;
    Ok(())
}

/// `get_workflow` for the runner: the doc's view with its run log, else None.
pub async fn runnable(api: &Api, workflow_id: &str) -> Option<Value> {
    get_workflow(api, workflow_id).await.ok().flatten()
}

// --------------------------------------------------------------------------- code approvals

const APPROVALS: &str = "workspace_state";
const KEEP_APPROVALS: usize = 8;

/// `code_approval.is_approved`: this exact code of this node may run on its own here.
pub async fn code_approved(api: &Api, workflow_id: &str, node_id: &str, sha: &str) -> bool {
    let Ok(s) = store(api).await else { return false };
    let doc = crate::store::kv::get_doc(s, APPROVALS, format!("code_approval:{}", workflow_id.trim())).await.ok().flatten();
    !sha.is_empty() && doc.as_ref().and_then(|d| d.get(node_id.trim())).and_then(|n| n.get(sha)).is_some()
}

/// `code_approval.approve`: remember it (the newest 8 versions of each node).
pub async fn approve_code(api: &Api, workflow_id: &str, node_id: &str, sha: &str, by: &str) -> Result<(), String> {
    let _one = SAVE.lock().await;
    approve_code_held(store(api).await?, workflow_id, node_id, sha, by).await
}

/// [`approve_code`] for a caller that already holds [`SAVE`].
async fn approve_code_held(s: &Store, workflow_id: &str, node_id: &str, sha: &str, by: &str) -> Result<(), String> {
    let (wid, nid) = (workflow_id.trim(), node_id.trim());
    if wid.is_empty() || nid.is_empty() || sha.is_empty() {
        return Ok(());
    }
    let key = format!("code_approval:{wid}");
    let mut doc = crate::store::kv::get_doc(s, APPROVALS, key.clone()).await.map_err(failed)?.and_then(|d| d.as_object().cloned()).unwrap_or_default();
    let mut node = doc.get(nid).and_then(Value::as_object).cloned().unwrap_or_default();
    node.insert(sha.into(), json!({"by": if by == "person" { "person" } else { "chat" }, "at": now()}));
    let mut newest: Vec<(String, Value)> = node.into_iter().collect();
    newest.sort_by(|a, b| float(&a.1["at"]).unwrap_or(0.0).total_cmp(&float(&b.1["at"]).unwrap_or(0.0)));
    let keep = newest.split_off(newest.len().saturating_sub(KEEP_APPROVALS));
    doc.insert(nid.into(), Value::Object(keep.into_iter().collect()));
    crate::store::kv::set_doc(s, APPROVALS, key, Value::Object(doc)).await.map_err(failed)
}
// --------------------------------------------------------------------------- saved versions

/// A saved copy this account may read: sealed for it, or legacy plaintext.
fn open_version(stored: &str, scope: &Scope) -> Option<Doc> {
    let doc = if seal::is_sealed(stored) { scope.open(stored)? } else { serde_json::from_str(stored).ok()? };
    doc.as_object().cloned()
}

pub async fn list_workflow_versions(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let wid = text(args.get("workflow_id"));
    let outcome = async {
        let (s, scope) = (store(&api).await?, scope(&api).await?);
        let rows = automations::version_rows(s, wid).await.map_err(failed)?;
        Ok::<Vec<Value>, String>(
            rows.iter()
                .filter_map(|(id, stored)| {
                    let doc = open_version(stored, &scope)?;
                    let nodes = doc.get("graph").and_then(|g| g.get("nodes")).and_then(Value::as_array).map_or(0, Vec::len);
                    Some(json!({"id": id, "name": doc.get("name").cloned().unwrap_or(json!("")), "saved_at": doc.get("updated").cloned().unwrap_or(json!(0)), "node_count": nodes, "note": text(doc.get("note"))}))
                })
                .collect(),
        )
    }
    .await;
    match outcome {
        Ok(versions) => Ok(json!({"ok": true, "versions": versions})),
        Err(why) => refused(why),
    }
}

pub async fn get_workflow_version(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (wid, vid) = (text(args.get("workflow_id")), text(args.get("version_id")));
    let outcome = async {
        let (s, scope) = (store(&api).await?, scope(&api).await?);
        let stored = automations::version_row(s, wid, vid).await.map_err(failed)?;
        Ok::<Option<Doc>, String>(stored.and_then(|stored| open_version(&stored, &scope)))
    }
    .await;
    match outcome {
        Ok(Some(doc)) => Ok(json!({"ok": true, "workflow": doc})),
        Ok(None) => Ok(json!({"ok": false, "error": "Version not found"})),
        Err(why) => refused(why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A doc as a pull lands it: stored as [`write`] stores it, with no team checks.
    async fn plant(s: &Store, scope: &Scope, doc: &Doc) {
        let raw = encode_doc(&body(doc));
        let plain = String::from_utf8(raw.clone()).unwrap();
        let landed = plugin_data::Write { value: Some(scope.seal(&plain).unwrap()), size: raw.len() as i64, sha256: sha256_hex(&raw), ..Default::default() };
        plugin_data::put(s, scope.item(&text(doc.get("id"))), landed).await.unwrap();
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn old_workflows_move_into_the_account() {
        let dir = std::env::temp_dir().join(format!("ducky-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("ducky.db");
        crate::store::migrate::ensure(&db).unwrap();
        let s = Store::open(&db).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let log: Vec<Value> = (0..25).map(|n| json!({"n": n})).collect();
            automations::put(&s, json!({"id": "Old Flow", "name": "Old", "graph": {"nodes": [], "edges": []}, "runs": log, "last_run": 5.0})).await.unwrap();
            automations::put(&s, json!({"id": "keep.me", "name": "Kept"})).await.unwrap();
            automations::archive(&s, "Old Flow".into(), 1.0, r#"{"name":"Old v1"}"#.into()).await.unwrap();
            let scope = Scope::local("acc".into(), Some(b"adk:test".to_vec()));
            claim_legacy(&s, &scope).await.unwrap();
            assert!(!automations::has_legacy(&s).await.unwrap());
            let all = docs(&s, &scope).await.unwrap();
            assert_eq!(all.len(), 2);
            assert!(find(&s, &scope, "keep.me").await.unwrap().is_some());
            let moved = all.iter().find(|d| d["name"] == "Old").unwrap();
            let wid = text(moved.get("id"));
            assert_ne!(wid, "Old Flow");
            let kept = runs(&s, &scope, &wid).await.unwrap();
            assert_eq!((kept.len(), kept[0]["n"].clone()), (20, json!(5)));
            assert_eq!(state(&s, &scope, &wid).await.unwrap()["last_run"], 5.0);
            let versions = automations::version_rows(&s, wid).await.unwrap();
            assert_eq!(versions.len(), 1);
            assert_eq!(scope.open(&versions[0].1).unwrap()["name"], "Old v1");
        });
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn shared_spaces_are_owners_and_their_copy_wins() {
        let dir = std::env::temp_dir().join(format!("ducky-spaces-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("ducky.db");
        crate::store::migrate::ensure(&db).unwrap();
        let s = Store::open(&db).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let sync = |label: &str, state: &str, at: f64| json!({"label": label, "state": state, "synced_at": at}).as_object().cloned().unwrap();
            plugin_data::sync_put(&s, "acc".into(), "team1".into(), sync("Team", "ok", 5.0)).await.unwrap();
            plugin_data::sync_put(&s, "acc".into(), "gone1".into(), sync("Gone", "lost", 5.0)).await.unwrap();
            plugin_data::sync_put(&s, "acc".into(), "new1".into(), sync("New", "ok", 0.0)).await.unwrap();
            runtime::meta_put(&s, "acc".into(), "team1".into(), true, String::new()).await.unwrap();
            let local = Scope::local("acc".into(), Some(b"adk:test".to_vec()));
            let spaces = space_scopes(&s, &local).await.unwrap();
            let by = |id: &str| spaces.iter().find(|(scope, _)| scope.id == id).unwrap();
            assert_eq!((by("team1").1, by("gone1").1, by("new1").1), (true, false, true));
            assert_eq!(by("team1").0.owner()["readOnly"], false);
            assert_eq!(by("new1").0.owner()["reason"], "Waiting for New's data. Read-only until it arrives.");
            let doc = |name: &str| json!({"id": "wf1", "name": name}).as_object().cloned().unwrap();
            write(&s, &local, &doc("Mine"), &[]).await.unwrap();
            // A space's copies as its sync lands them (a write there needs the plugin host).
            plant(&s, &by("team1").0, &doc("Team's")).await;
            plant(&s, &by("gone1").0, &json!({"id": "wf2"}).as_object().cloned().unwrap()).await;
            let owners: Vec<Scope> = std::iter::once(local).chain(spaces.into_iter().filter(|(_, listed)| *listed).map(|(scope, _)| scope)).collect();
            let (i, found) = find_in(&s, &owners, "wf1", "").await.unwrap().unwrap();
            assert_eq!((owners[i].id.as_str(), found["name"].clone()), ("team1", json!("Team's")));
            let (i, found) = find_in(&s, &owners, "wf1", "local").await.unwrap().unwrap();
            assert_eq!((owners[i].id.as_str(), found["name"].clone()), ("personal", json!("Mine")));
            assert!(find_in(&s, &owners, "wf2", "").await.unwrap().is_none());
            let held = held_unlisted(&s, &owners[0], "wf2").await.unwrap().unwrap();
            assert_eq!(held, "You no longer have access to Gone. Its workflows on this PC are locked.");
        });
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(is_local(" local ").unwrap());
        assert!(!is_local("team1").unwrap());
        assert!(is_local("a/b").is_err());
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_space_write_needs_the_team_checks_and_keeps_its_rules() {
        let dir = std::env::temp_dir().join(format!("ducky-space-writes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("ducky.db");
        crate::store::migrate::ensure(&db).unwrap();
        let s = Store::open(&db).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let sync = |label: &str, state: &str| json!({"label": label, "state": state, "synced_at": 5.0}).as_object().cloned().unwrap();
            plugin_data::sync_put(&s, "acc".into(), "team1".into(), sync("Team", "ok")).await.unwrap();
            plugin_data::sync_put(&s, "acc".into(), "view1".into(), sync("Viewers", "ok")).await.unwrap();
            plugin_data::sync_put(&s, "acc".into(), "gone1".into(), sync("Gone", "lost")).await.unwrap();
            runtime::meta_put(&s, "acc".into(), "team1".into(), true, String::new()).await.unwrap();
            let local = Scope::local("acc".into(), Some(b"adk:test".to_vec()));
            let owners: Vec<Scope> = std::iter::once(local).chain(space_scopes(&s, &Scope::local("acc".into(), Some(b"adk:test".to_vec()))).await.unwrap().into_iter().filter(|(_, listed)| *listed).map(|(scope, _)| scope)).collect();
            let at = |key: &'static str| owner_index(&s, &owners, key);
            let (team, viewers) = (&owners[at("team1").await.unwrap()], &owners[at("view1").await.unwrap()]);
            assert_eq!(at("local").await.unwrap(), 0);
            assert_eq!(at("gone1").await.unwrap_err(), "You no longer have access to Gone. Its workflows on this PC are locked.");
            assert_eq!(at("nope1").await.unwrap_err(), "unknown workflow owner: nope1");
            // A member who may not change them is refused (the provider's text needs the host).
            assert_eq!(allowed(viewers).await.unwrap_err(), NO_PERMISSION);
            assert!(allowed(team).await.is_ok());
            // This PC's run log of a read-only space's workflow is still sealed.
            assert!(viewers.seal("[]").is_ok());

            // No plugin host here: a space's write is refused before anything lands.
            let doc = json!({"id": "wf1", "name": "Team flow"}).as_object().cloned().unwrap();
            assert_eq!(write(&s, team, &doc, &[&doc]).await.unwrap_err(), NO_HOST);
            assert!(plugin_data::get(&s, team.item("wf1")).await.unwrap().is_none());
            assert!(!automations::has_versions(&s, "wf1".into()).await.unwrap());
            // An unchanged doc writes nothing, so it asks for no team checks.
            plant(&s, team, &doc).await;
            write(&s, team, &doc, &[]).await.unwrap();
            assert_eq!(find(&s, team, "wf1").await.unwrap().unwrap()["name"], "Team flow");
            // A delete there needs them too; a Local delete just removes the row.
            assert_eq!(remove_doc(&s, team, "wf1").await.unwrap_err(), NO_HOST);
            assert!(find(&s, team, "wf1").await.unwrap().is_some());
            write(&s, &owners[0], &doc, &[]).await.unwrap();
            assert!(remove_doc(&s, &owners[0], "wf1").await.unwrap());
            assert!(plugin_data::get(&s, owners[0].item("wf1")).await.unwrap().is_none());
            assert!(!remove_doc(&s, &owners[0], "wf1").await.unwrap());
            assert_eq!(holders(&s, &owners, "wf1").await.unwrap(), [1]);

            // What a shared copy holds: less than 1 MB once sealed, and no Custom code.
            assert_eq!((owners[0].max_bytes() - team.max_bytes(), team.too_big()), (SHARED_SEAL_OVERHEAD, "too big to share"));
            let big = json!({"id": "big1", "description": "x".repeat(DOC_MAX_BYTES - 110)}).as_object().cloned().unwrap();
            // 99 bytes of the rest of the body: under 1 MB, over what a shared copy holds.
            assert!((team.max_bytes()..=DOC_MAX_BYTES).contains(&encode_doc(&body(&big)).len()));
            assert_eq!(write(&s, team, &big, &[]).await.unwrap_err(), "This workflow is too big to share. Split it into smaller workflows.");
            let code = json!({"nodes": [{"id": "c", "type": CODE_TYPE, "config": {}}], "edges": []});
            assert!(has_code(&code) && !has_code(&json!({"nodes": []})));
            assert_eq!(with_code(code, Value::Null, true).await.unwrap_err(), SHARED_REFUSAL);
        });
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_local_copy_under_a_space_id_gets_its_own_id_and_deletes_alone() {
        let dir = std::env::temp_dir().join(format!("ducky-forks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("ducky.db");
        crate::store::migrate::ensure(&db).unwrap();
        let s = Store::open(&db).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let sync = json!({"label": "Team", "state": "ok", "synced_at": 5.0}).as_object().cloned().unwrap();
            plugin_data::sync_put(&s, "acc".into(), "team1".into(), sync).await.unwrap();
            runtime::meta_put(&s, "acc".into(), "team1".into(), true, String::new()).await.unwrap();
            let local = Scope::local("acc".into(), Some(b"adk:test".to_vec()));
            let spaces = space_scopes(&s, &local).await.unwrap();
            let doc = |name: &str| json!({"id": "wf1", "name": name}).as_object().cloned().unwrap();
            // An older build saved the space's workflow into Local under the space's id.
            let mine = doc("Mine");
            write(&s, &local, &mine, &[&mine]).await.unwrap();
            plant(&s, &spaces[0].0, &doc("Team's")).await;
            let log = local.seal(&dumps(&json!([{"run": "r1"}]))).unwrap();
            put_runtime(&s, &local, "wf1", json!({"runs": log, "last_run": 5.0, "run_here": true})).await.unwrap();
            approve_code_held(&s, "wf1", "c", "sha1", "person").await.unwrap();

            split_forks_once("forks-test", &s, &local, &spaces).await;
            let owners: Vec<Scope> = std::iter::once(local).chain(spaces.into_iter().map(|(scope, _)| scope)).collect();
            // Listed as two workflows, each under its own id.
            let (mine, theirs) = (docs(&s, &owners[0]).await.unwrap(), docs(&s, &owners[1]).await.unwrap());
            assert_eq!((mine.len(), theirs.len()), (1, 1));
            let new_id = text(mine[0].get("id"));
            assert!(new_id != "wf1" && valid_doc_key(&new_id));
            assert_eq!((mine[0]["name"].clone(), theirs[0]["id"].clone()), (json!("Mine"), json!("wf1")));
            assert_eq!(holders(&s, &owners, "wf1").await.unwrap(), [1]);
            assert_eq!(holders(&s, &owners, &new_id).await.unwrap(), [0]);
            // Its History, run log and code approvals came along; the space's copy keeps its own.
            assert_eq!(automations::version_rows(&s, new_id.clone()).await.unwrap().len(), 1);
            assert_eq!(automations::version_rows(&s, "wf1".into()).await.unwrap().len(), 1);
            assert_eq!(runs(&s, &owners[0], &new_id).await.unwrap(), [json!({"run": "r1"})]);
            let st = state(&s, &owners[0], &new_id).await.unwrap();
            assert_eq!((float(&st["last_run"]), truthy(&st["run_here"])), (Some(5.0), true));
            let approved = crate::store::kv::get_doc(&s, APPROVALS, format!("code_approval:{new_id}")).await.unwrap();
            assert!(approved.is_some_and(|d| d["c"].get("sha1").is_some()));
            // The Local copy deletes alone; the space's stays.
            assert!(remove_doc(&s, &owners[0], &new_id).await.unwrap());
            assert_eq!(find(&s, &owners[1], "wf1").await.unwrap().unwrap()["name"], "Team's");
            assert_eq!(holders(&s, &owners, "wf1").await.unwrap(), [1]);

            // Pulled into both since: once per process, so only an action by that id splits it now.
            write(&s, &owners[0], &doc("Pulled"), &[]).await.unwrap();
            split_forks_once("forks-test", &s, &owners[0], &[]).await;
            assert_eq!(holders(&s, &owners, "wf1").await.unwrap(), [0, 1]);
            let shared: Vec<&Scope> = owners.iter().filter(|o| o.shared()).collect();
            assert_eq!(split_forks(&s, &owners[0], &shared).await.unwrap().len(), 1);
            assert_eq!(holders(&s, &owners, "wf1").await.unwrap(), [1]);
            assert!(split_forks(&s, &owners[0], &shared).await.unwrap().is_empty());
        });
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tool_call_writes_as_its_agent() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        assert_eq!(writer(), ("user".to_string(), String::new()));
        assert_eq!(rt.block_on(as_agent("Dev".into(), async { writer() })), ("agent".to_string(), "Dev".to_string()));
    }

    #[test]
    fn a_doc_is_encoded_as_python_encodes_it() {
        let doc = json!({"name": "Ö", "id": "a", "updated": 1e-7, "graph": {"nodes": [], "edges": []}, "n": 2});
        assert_eq!(String::from_utf8(encode_doc(&doc)).unwrap(), r#"{"graph":{"edges":[],"nodes":[]},"id":"a","n":2,"name":"Ö","updated":1e-07}"#);
    }

    #[test]
    fn ids_are_checked_as_python_checks_them() {
        assert!(valid_doc_key("3f2a-b.c_d"));
        assert!(!valid_doc_key("Upper"));
        assert!(!valid_doc_key(".hidden"));
        assert!(!valid_doc_key("a..b"));
        assert!(!valid_doc_key(""));
        assert_eq!(safe(" a/b "), "a_b");
        assert_eq!(safe(""), "run");
    }

    #[test]
    fn the_body_keeps_only_synced_fields() {
        let doc = json!({"id": "a", "name": "n", "keep_runs": 5, "extra": 1, "created_by": {}}).as_object().cloned().unwrap();
        let body = body(&doc);
        assert_eq!(body.as_object().unwrap().keys().collect::<Vec<_>>(), ["id", "name", "description", "enabled", "folder", "graph", "updated"]);
        assert_eq!(body["description"], Value::Null);
    }

    #[test]
    fn a_view_reads_missing_fields_as_python_does() {
        let doc = json!({"id": "a", "graph": {"nodes": [{"id": "s", "type": "start.chat"}]}}).as_object().cloned().unwrap();
        let wf = view(&doc, &json!({"id": "local"}), &json!({"last_run": 0.0, "run_here": false}), Vec::new());
        assert_eq!(wf["enabled"], true);
        assert_eq!(wf["keep_runs"], 20);
        let row = summary(&wf, &HashSet::new());
        assert_eq!(row["trigger"], json!({"kind": "chat", "label": "Chat"}));
        assert_eq!(row["signature"], Value::Null);
        let saved = super::super::code_check::with_code(json!({"nodes": [{"id": "c", "type": CODE_TYPE, "config": {}}], "edges": []}), &Value::Null).unwrap_or_default();
        assert_eq!(saved["nodes"][0]["config"]["code"], super::super::code_check::BLANK_CODE);
        assert_eq!(saved["nodes"][0]["config"]["pins"]["inputs"][0]["id"], "text");
    }
}
