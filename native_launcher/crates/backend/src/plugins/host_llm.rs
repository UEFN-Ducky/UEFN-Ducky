//! A plugin panel's model, voice and translate calls (`plugin_host_api.llm_*`, `tts_*`,
//! `translate_batch_*`): each starts a job and the panel polls it (`bridge_jobs`).
//!
//! The work itself runs plugin code, so it is the plugin host's: a gateway's answer is the
//! sidecar's `complete` op (`plugin_host/llm.py`), a voice is the plugin's own synthesizer
//! (`plugin_tts_work`, `plugin_tts_voices_work`) and a translate batch is the translation
//! pipeline (`plugin_translate_batch_work`). The checks, the jobs and their answers are here.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::host_cache::safe_plugin_id;
use super::panel_methods::{forward, Route};
use super::pool;
use crate::api::{Api, Method, Reach};

type Fields = Map<String, Value>;

/// A finished job nobody polled, or a cancelled one, is forgotten after this.
const JOB_GRACE: Duration = Duration::from_secs(120);
const MAX_JOBS: usize = 128;
/// `llm_complete`'s wait (`job_wait(timeout=180)`).
const COMPLETE_WAIT: Duration = Duration::from_secs(180);
/// `translation_service.PLUGIN_ID`: the one plugin a translate batch is for.
const TRANSLATION_PLUGIN: &str = "translation";

#[derive(Default)]
struct Jobs {
    /// id -> its answer once done (and when).
    running: HashMap<String, Option<(Value, Instant)>>,
    cancelled: HashMap<String, Instant>,
}

static JOBS: LazyLock<Mutex<Jobs>> = LazyLock::new(Mutex::default);

fn jobs() -> MutexGuard<'static, Jobs> {
    JOBS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `job_start`: `{ok, job_id, pending}` at once; the work runs on its own task.
pub fn job_start(work: impl std::future::Future<Output = Value> + Send + 'static) -> Value {
    start(None, work)
}

/// [`job_start`] for a job Ducky's own page waits for (`runBridgeJob`): its end is pushed as
/// `bridge_job_progress`, so the page reads the answer at once and not at its next look 5 s later.
/// Every window and connected device hears the push, so it names the job by [`short`] only:
/// the answer goes to whoever holds the whole id.
pub fn job_start_notifying(api: Arc<Api>, work: impl std::future::Future<Output = Value> + Send + 'static) -> Value {
    start(Some(api), work)
}

/// The start of a job's id: enough for its own page to know it, too little to poll with.
fn short(job_id: &str) -> &str {
    job_id.get(..8).unwrap_or(job_id)
}

fn start(notify: Option<Arc<Api>>, work: impl std::future::Future<Output = Value> + Send + 'static) -> Value {
    let job_id = crate::api::uuid4().replace('-', "");
    {
        let mut table = jobs();
        table.running.retain(|_, job| job.as_ref().is_none_or(|(_, done)| done.elapsed() < JOB_GRACE));
        table.cancelled.retain(|_, at| at.elapsed() < JOB_GRACE);
        if table.running.len() >= MAX_JOBS {
            return json!({"ok": false, "pending": false, "error": "Too many background jobs; wait for existing jobs to finish."});
        }
        table.running.insert(job_id.clone(), None);
    }
    let id = job_id.clone();
    tokio::spawn(async move {
        // On a task of its own: work that panics is a failed job, not one that never ends.
        let result = tokio::spawn(work).await.unwrap_or_else(|_| failed("job failed"));
        let state = if result["ok"] == false { "error" } else { "done" };
        // The answer first, then the push: whoever hears it finds the answer there.
        match jobs().running.get_mut(&id) {
            Some(job) => *job = Some((result, Instant::now())),
            None => return, // cancelled meanwhile
        }
        if let Some(api) = notify {
            api.publish(vec![json!({"type": "bridge_job_progress", "job_id": short(&id), "state": state, "percent": 100})]);
        }
    });
    json!({"ok": true, "job_id": job_id, "pending": true})
}

/// `job_poll`: pending, the answer (once), cancelled, or unknown.
pub fn job_poll(job_id: &str) -> Value {
    let jid = job_id.trim();
    if jid.is_empty() {
        return json!({"ok": false, "error": "job_id required"});
    }
    let mut table = jobs();
    if table.cancelled.remove(jid).is_some() {
        table.running.remove(jid);
        return json!({"ok": false, "pending": false, "cancelled": true, "error": "cancelled", "job_id": jid});
    }
    match table.running.get(jid) {
        None => json!({"ok": false, "error": "unknown or expired job"}),
        Some(None) => json!({"ok": true, "pending": true, "job_id": jid}),
        Some(Some(_)) => {
            let Some(Some((result, _))) = table.running.remove(jid) else { return json!({"ok": false, "error": "unknown or expired job"}) };
            finished(result, jid)
        }
    }
}

fn finished(result: Value, jid: &str) -> Value {
    let mut out = match result {
        Value::Object(fields) => fields,
        other => Map::from_iter([("ok".to_string(), json!(true)), ("result".to_string(), other)]),
    };
    out.insert("pending".into(), json!(false));
    out.insert("job_id".into(), json!(jid));
    Value::Object(out)
}

/// `job_cancel`: its pollers hear `cancelled`; work already running still finishes.
pub fn job_cancel(job_id: &str) -> Value {
    let jid = job_id.trim();
    if jid.is_empty() {
        return json!({"ok": false, "error": "job_id required"});
    }
    let mut table = jobs();
    if table.running.remove(jid).is_some() {
        if table.cancelled.len() >= MAX_JOBS {
            let oldest = table.cancelled.iter().min_by_key(|(_, at)| **at).map(|(id, _)| id.clone());
            if let Some(oldest) = oldest {
                table.cancelled.remove(&oldest);
            }
        }
        table.cancelled.insert(jid.to_string(), Instant::now());
    }
    json!({"ok": true, "cancelled": true, "job_id": jid})
}

fn text(args: &Fields, name: &str) -> String {
    match args.get(name) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn failed(error: impl Into<String>) -> Value {
    json!({"ok": false, "error": error.into()})
}

/// What `llm_start` checks before it starts: the plugin id and a prompt. Answers the
/// sidecar's `complete` request, or the error.
pub fn llm_request(args: &Fields) -> Result<(String, Value), Value> {
    let pid = safe_plugin_id(&text(args, "plugin_id")).map_err(failed)?;
    let user = text(args, "user");
    if user.trim().is_empty() {
        return Err(failed("user required"));
    }
    let asked = json!({"model": text(args, "model"), "system": text(args, "system"), "prompt": user, "usage_agent": "plugin", "plugin_id": pid});
    Ok((pid, asked))
}

/// `is_plugin_enabled`'s refusal for a valid id that is off or not installed (an invalid id
/// is the caller's own check to answer).
async fn refused(api: &Api, args: &Fields) -> Option<Value> {
    let pid = safe_plugin_id(&text(args, "plugin_id")).ok()?;
    (!crate::api::port_more::plugin_on(api, &pid).await).then(|| failed(format!("Plugin '{pid}' disabled")))
}

/// `llm_start`'s checks in its order: the id, the plugin switched on, then a prompt.
async fn llm_checked(api: &Api, args: &Fields) -> Result<(String, Value), Value> {
    safe_plugin_id(&text(args, "plugin_id")).map_err(failed)?;
    match refused(api, args).await {
        Some(error) => Err(error),
        None => llm_request(args),
    }
}

/// One answer from the plugin host's `complete` op (`_llm_work`: disabled plugin, model
/// resolve and the batch-model check are its).
async fn llm_work(pid: String, asked: Value) -> Value {
    let Some(pool) = pool() else { return failed("the plugin host is not running") };
    match pool.for_plugin(&pid).call("complete", asked, COMPLETE_WAIT).await {
        Ok(Value::Object(out)) => Value::Object(out),
        Ok(_) => failed("LLM complete failed"),
        Err(error) => failed(if error.is_empty() { "LLM complete failed".to_string() } else { error }),
    }
}

async fn plugin_llm_start(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(match llm_checked(&api, &args).await {
        Ok((pid, asked)) => job_start(llm_work(pid, asked)),
        Err(error) => error,
    })
}

async fn plugin_llm_poll(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(job_poll(&text(&args, "job_id")))
}

async fn plugin_llm_cancel(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(job_cancel(&text(&args, "job_id")))
}

/// `llm_complete`: the same, waited for (older callers; prefer start + poll).
async fn plugin_llm_complete(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (pid, asked) = match llm_checked(&api, &args).await {
        Ok(asked) => asked,
        Err(error) => return Ok(failed(error["error"].as_str().unwrap_or("LLM start failed"))),
    };
    Ok(match tokio::time::timeout(COMPLETE_WAIT, llm_work(pid, asked)).await {
        Ok(out) => finished(out, &crate::api::uuid4().replace('-', "")),
        Err(_) => failed(format!("Job timed out after {}s", COMPLETE_WAIT.as_secs())),
    })
}

/// `translate_batch_start`: the translation plugin's own UI batches only.
pub fn translate_check(args: &Fields) -> Result<(), Value> {
    let pid = safe_plugin_id(&text(args, "plugin_id")).map_err(failed)?;
    if pid != TRANSLATION_PLUGIN {
        return Err(failed("translate_batch is only for the translation plugin"));
    }
    Ok(())
}

async fn plugin_translate_batch_start(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    if let Err(error) = translate_check(&args) {
        return Ok(error);
    }
    if let Some(error) = refused(&api, &args).await {
        return Ok(error);
    }
    let work = Map::from_iter([
        ("plugin_id".to_string(), json!(TRANSLATION_PLUGIN)),
        ("language".to_string(), json!(text(&args, "language"))),
        ("strings".to_string(), args.get("strings").filter(|s| !s.is_null()).cloned().unwrap_or_else(|| json!({}))),
        ("model".to_string(), json!(text(&args, "model"))),
    ]);
    Ok(job_start(sidecar_work(api, "plugin_translate_batch_work", work)))
}

async fn plugin_translate_batch_poll(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(job_poll(&text(&args, "job_id")))
}

/// One panel method of the plugin's host as a job's work; a host that fails answers why.
async fn sidecar_work(api: Arc<Api>, method: &'static str, args: Fields) -> Value {
    forward(api, method, Route::Plugin, args).await.unwrap_or_else(failed)
}

async fn plugin_tts_start(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let work = Map::from_iter(["plugin_id", "text", "voice_id"].map(|name| (name.to_string(), json!(text(&args, name)))));
    Ok(job_start(sidecar_work(api, "plugin_tts_work", work)))
}

async fn plugin_tts_poll(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(job_poll(&text(&args, "job_id")))
}

async fn plugin_tts_voices_start(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let work = Map::from_iter([("plugin_id".to_string(), json!(text(&args, "plugin_id")))]);
    Ok(job_start(sidecar_work(api, "plugin_tts_voices_work", work)))
}

async fn plugin_tts_voices_poll(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(job_poll(&text(&args, "job_id")))
}

/// The panel calls answered here (they were `PanelApiStoreMixin`'s).
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: Reach::Anyone }),)*])
        };
    }
    table! {
        plugin_llm_start, plugin_llm_poll, plugin_llm_cancel, plugin_llm_complete,
        plugin_translate_batch_start, plugin_translate_batch_poll,
        plugin_tts_start, plugin_tts_poll, plugin_tts_voices_start, plugin_tts_voices_poll,
    }
}

/// For the parity tests (`/__rs/plugins/host_llm/{function}`): the checks and the job
/// table, with an answer standing in for the work.
pub async fn probe(function: &str, body: &Value) -> Value {
    let args = body.as_object().cloned().unwrap_or_default();
    match function {
        "llm_request" => llm_request(&args).map(|(_, asked)| asked).unwrap_or_else(|error| error),
        "translate_check" => translate_check(&args).map(|_| json!({"ok": true})).unwrap_or_else(|error| error),
        "job" => {
            // Start one that answers `answer`, poll it until done, poll it again; and one cancelled.
            let started = job_start(std::future::ready(body["answer"].clone()));
            let id = started["job_id"].as_str().unwrap_or_default().to_string();
            let mut done = job_poll(&id);
            while done["pending"] == true {
                tokio::time::sleep(Duration::from_millis(5)).await;
                done = job_poll(&id);
            }
            let held = job_start(std::future::pending::<Value>());
            let held_id = held["job_id"].as_str().unwrap_or_default().to_string();
            let cancel = job_cancel(&held_id);
            json!({
                "done": strip_id(done, &id), "again": job_poll(&id), "cancel": strip_id(cancel, &held_id),
                "cancelled": strip_id(job_poll(&held_id), &held_id), "empty": job_poll(" "),
            })
        }
        _ => json!({"ok": false, "error": format!("unknown function: {function}")}),
    }
}

fn strip_id(mut answer: Value, id: &str) -> Value {
    if answer["job_id"] == id {
        answer["job_id"] = json!("<id>");
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_job_answers_once_and_a_cancelled_one_says_so() {
        let started = job_start(async { json!({"ok": true, "text": "hi"}) });
        let id = started["job_id"].as_str().unwrap().to_string();
        let mut polled = job_poll(&id);
        while polled["pending"] == true {
            tokio::time::sleep(Duration::from_millis(5)).await;
            polled = job_poll(&id);
        }
        assert_eq!(polled, json!({"ok": true, "text": "hi", "pending": false, "job_id": id}));
        assert_eq!(job_poll(&id), json!({"ok": false, "error": "unknown or expired job"}));
        let held = job_start(std::future::pending::<Value>());
        let held_id = held["job_id"].as_str().unwrap().to_string();
        assert_eq!(job_cancel(&held_id)["cancelled"], true);
        assert_eq!(job_poll(&held_id)["error"], "cancelled");
        assert_eq!(job_poll(""), json!({"ok": false, "error": "job_id required"}));
    }

    fn empty_api() -> (Arc<Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-host-llm-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new()), dir)
    }

    /// The push that ends `id`, and how long after `since` it came.
    async fn ended(api: &Api, id: &str, since: Instant) -> (Value, Duration) {
        let mut cursor = 0;
        loop {
            let page = api.push.poll(cursor, Duration::from_secs(10)).await;
            assert!(page.cursor > cursor, "no push for the job in 10 s");
            cursor = page.cursor;
            if let Some(event) = page.events.into_iter().find(|event| event["type"] == "bridge_job_progress" && event["job_id"] == short(id)) {
                return (event, since.elapsed());
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_page_hears_of_a_jobs_end_at_once_and_finds_its_answer() {
        let (api, dir) = empty_api();
        let (ended_tx, ended_rx) = tokio::sync::oneshot::channel();
        let started = job_start_notifying(Arc::clone(&api), async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let _ = ended_tx.send(Instant::now());
            json!({"ok": true, "text": "hello"})
        });
        let id = started["job_id"].as_str().unwrap().to_string();
        assert_eq!(job_poll(&id)["pending"], true);
        let done_at = ended_rx.await.unwrap();
        let (event, late) = ended(&api, &id, done_at).await;
        assert_eq!((&event["state"], &event["percent"]), (&json!("done"), &json!(100)));
        assert!(late < Duration::from_millis(50), "the push came {late:?} after the end");
        let heard = event["job_id"].as_str().unwrap();
        assert!(id.starts_with(heard) && job_poll(heard)["ok"] == false, "what every window hears must not fetch the answer: {heard}");
        assert_eq!(job_poll(&id), json!({"ok": true, "text": "hello", "pending": false, "job_id": id}));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_job_that_fails_or_panics_ends_too_and_a_cancelled_one_pushes_nothing() {
        let (api, dir) = empty_api();
        let refused = job_start_notifying(Arc::clone(&api), async { failed("no microphone") });
        let id = refused["job_id"].as_str().unwrap().to_string();
        assert_eq!(ended(&api, &id, Instant::now()).await.0["state"], "error");
        assert_eq!(job_poll(&id)["error"], "no microphone");

        let broken = job_start_notifying(Arc::clone(&api), async { panic!("a job's own fault") });
        let id = broken["job_id"].as_str().unwrap().to_string();
        assert_eq!(ended(&api, &id, Instant::now()).await.0["state"], "error");
        assert_eq!(job_poll(&id), json!({"ok": false, "error": "job failed", "pending": false, "job_id": id}));

        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let held = job_start_notifying(Arc::clone(&api), async move {
            let _ = wait.await;
            json!({"ok": true})
        });
        let id = held["job_id"].as_str().unwrap().to_string();
        job_cancel(&id);
        let head = api.push.head();
        go.send(()).unwrap();
        assert!(api.push.poll(head, Duration::from_millis(100)).await.events.is_empty(), "a cancelled job ended twice");
        assert_eq!(job_poll(&id)["cancelled"], true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn llm_and_translate_check_what_python_checks() {
        let args = |v: Value| v.as_object().cloned().unwrap();
        assert_eq!(llm_request(&args(json!({"plugin_id": "p", "user": " "}))).unwrap_err(), json!({"ok": false, "error": "user required"}));
        assert_eq!(llm_request(&args(json!({"plugin_id": "!", "user": "x"}))).unwrap_err(), json!({"ok": false, "error": "plugin_id required"}));
        let (pid, asked) = llm_request(&args(json!({"plugin_id": "P", "user": "x", "system": "s"}))).unwrap();
        assert_eq!((pid.as_str(), &asked["usage_agent"]), ("p", &json!("plugin")));
        assert!(translate_check(&args(json!({"plugin_id": "translation"}))).is_ok());
        assert_eq!(translate_check(&args(json!({"plugin_id": "other"}))).unwrap_err()["error"], "translate_batch is only for the translation plugin");
    }

    #[tokio::test]
    async fn a_plugin_that_is_off_or_missing_is_refused_before_any_job() {
        let dir = std::env::temp_dir().join(format!("ducky-host-llm-{}", crate::api::uuid4()));
        std::fs::create_dir_all(dir.join("uefn_plugins").join("on")).unwrap();
        std::fs::write(dir.join("uefn_plugins").join("on").join("plugin.json"), r#"{"id": "on"}"#).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let args = |v: Value| v.as_object().cloned().unwrap();
        let off = json!({"ok": false, "error": "Plugin 'ghost' disabled"});
        assert_eq!(plugin_llm_start(Arc::clone(&api), args(json!({"plugin_id": "ghost", "user": "hi"}))).await.unwrap(), off);
        assert_eq!(plugin_llm_complete(Arc::clone(&api), args(json!({"plugin_id": "ghost", "user": "hi"}))).await.unwrap(), off);
        // An installed plugin passes on to the prompt check; a bad id still answers its own error.
        assert_eq!(plugin_llm_start(Arc::clone(&api), args(json!({"plugin_id": "on", "user": " "}))).await.unwrap()["error"], "user required");
        assert_eq!(plugin_llm_start(Arc::clone(&api), args(json!({"plugin_id": "!", "user": "x"}))).await.unwrap()["error"], "plugin_id required");
        let translate = plugin_translate_batch_start(api, args(json!({"plugin_id": "translation"}))).await.unwrap();
        assert_eq!(translate["error"], "Plugin 'translation' disabled");
        let _ = std::fs::remove_dir_all(dir);
    }
}
