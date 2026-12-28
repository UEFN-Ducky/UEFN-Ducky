//! AI models a file names at its top (`models`), served by Ducky's local models.
//!
//! Compose would start Docker's own model program for them; here the keys never reach it.
//! [`check`] takes them out and says in the preview what each service gets; [`apply`], after
//! the person confirmed that preview, links the project to Ducky's models (`sandbox::models`)
//! and writes their address, the model's name and the key into the service's variables. Compose's own answer leaves the top `models` out,
//! so `jobs::resolve` puts it back from the file. Of the `runtime_flags` only numbers and
//! yes/no of a short list go on ([`Settings`]): no text of a file reaches a command line.

use serde_json::{json, Map, Value};

use super::{keys, Ctx};
use crate::sandbox::models::{self, Linked};

const MODEL: &[&str] = &["model", "context_size", "runtime_flags", "name"];
const LINK: &[&str] = &["endpoint_var", "model_var"];
const MOST_CONTEXT: u64 = 1 << 20;

/// What a file may set for a model.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub context_size: Option<u64>,
    pub temperature: Option<f64>,
    pub top_k: Option<u64>,
    pub top_p: Option<f64>,
    pub embeddings: bool,
}

impl Settings {
    /// What the file asks for, as the person reads it; "" for nothing.
    fn in_words(&self) -> String {
        let parts = [
            self.context_size.map(|n| format!("context {n}")),
            self.temperature.map(|n| format!("temperature {n}")),
            self.top_k.map(|n| format!("top-k {n}")),
            self.top_p.map(|n| format!("top-p {n}")),
            self.embeddings.then(|| "embeddings".to_string()),
        ];
        parts.into_iter().flatten().collect::<Vec<_>>().join(", ")
    }
}

/// Ducky's local models; a fake in tests.
trait Local {
    /// The downloaded model `name` means and its size in MB. Starts nothing.
    fn downloaded(&self, name: &str) -> Option<(String, u64)>;
    /// Links the chat's project: the address its containers reach, and the project's key.
    fn link(&self, chat: &str, project: &str) -> Result<Linked, String>;
}

struct Ducky;

impl Local for Ducky {
    fn downloaded(&self, name: &str) -> Option<(String, u64)> {
        models::downloaded(name)
    }
    fn link(&self, chat: &str, project: &str) -> Result<Linked, String> {
        models::link(chat, project)
    }
}

// ---------------------------------------------------------------- reading the file

/// One link of a service to a model.
#[derive(Debug, PartialEq)]
struct Link {
    service: String,
    /// The model as the file calls it (`llm`) and as it is known (`ai/smollm2`).
    name: String,
    model: String,
    settings: Settings,
    url_var: String,
    model_var: String,
    key_var: String,
}

fn var_ok(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `ai-model` → `AI_MODEL`, as Compose makes its variable names.
fn prefix(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect()
}

/// The flags the file gives as settings, and the names of those left out.
fn flags(value: Option<&Value>) -> (Settings, Vec<String>) {
    let (mut out, mut dropped) = (Settings::default(), Vec::new());
    // `--temp 0.7` may stand in one text, in two, or as `--temp=0.7`.
    let words: Vec<String> = value.and_then(Value::as_array).into_iter().flatten().map(|v| v.as_str().map_or_else(|| v.to_string(), String::from)).flat_map(|line| line.split([' ', '=']).filter(|w| !w.is_empty()).map(String::from).collect::<Vec<_>>()).collect();
    let mut words = words.into_iter().peekable();
    while let Some(flag) = words.next() {
        let given = words.next_if(|next| !next.starts_with("--")).unwrap_or_default();
        let number = |low: f64, high: f64| given.parse::<f64>().ok().filter(|n| (low..=high).contains(n));
        let known = match flag.as_str() {
            "--temp" | "--temperature" => {
                out.temperature = number(0.0, 5.0);
                out.temperature.is_some()
            }
            "--top-k" => {
                out.top_k = given.parse().ok().filter(|k| *k <= 1_000);
                out.top_k.is_some()
            }
            "--top-p" => {
                out.top_p = number(0.0, 1.0);
                out.top_p.is_some()
            }
            "--embeddings" | "--embedding" => {
                out.embeddings = !matches!(given.as_str(), "false" | "0");
                true
            }
            _ => false,
        };
        if !known {
            // Its name only, as plain letters: the value may be anything.
            dropped.push(flag.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(40).collect());
        }
    }
    (out, dropped)
}

/// Every link of a resolved file with `models` still in it, and what was left out.
fn links(given: &Value) -> Result<(Vec<Link>, Vec<String>), String> {
    let (mut out, mut notes) = (Vec::new(), Vec::new());
    let none = Map::new();
    let defs = match given.get("models") {
        None | Some(Value::Null) => &none,
        Some(Value::Object(defs)) => defs,
        Some(_) => return Err("models must be a list of names, each with its settings".into()),
    };
    let mut known = Map::new();
    for (name, def) in defs {
        let at = format!("models.{name}.");
        keys(def, MODEL, &at)?;
        let model = def.get("model").and_then(Value::as_str).map(str::trim).unwrap_or_default();
        if model.is_empty() || model.len() > 200 || model.starts_with('-') || !model.chars().all(|c| c.is_ascii_alphanumeric() || "._-/:@".contains(c)) {
            return Err(format!("{at}model is not a model's name"));
        }
        if let Some(size) = def.get("context_size").filter(|v| !v.is_null()) {
            if !size.as_u64().is_some_and(|n| (1..=MOST_CONTEXT).contains(&n)) {
                return Err(format!("{at}context_size must be a number from 1 to {MOST_CONTEXT}"));
            }
        }
        for flag in flags(def.get("runtime_flags")).1 {
            notes.push(format!("Model {name}: the setting {flag} is left out."));
        }
        known.insert(name.clone(), def.clone());
    }
    for (service, def) in given.get("services").and_then(Value::as_object).into_iter().flatten() {
        let wanted: Vec<(String, Value)> = match def.get("models") {
            None | Some(Value::Null) => continue,
            Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).map(|name| (name.to_string(), Value::Null)).collect(),
            Some(Value::Object(map)) => map.iter().map(|(name, how)| (name.clone(), how.clone())).collect(),
            Some(_) => return Err(format!("models of {service} must be a list")),
        };
        for (name, how) in wanted {
            keys(&how, LINK, &format!("services.{service}.models.{name}."))?;
            let model = known.get(&name).ok_or_else(|| format!("{service} uses the model {name}, which the file doesn't name under models"))?;
            let var = |key: &str, usual: String| -> Result<String, String> {
                let own = how.get(key).and_then(Value::as_str).unwrap_or_default();
                let var = if own.is_empty() { usual } else { own.to_string() };
                if var_ok(&var) { Ok(var) } else { Err(format!("services.{service}.models.{name}.{key} is not a variable's name")) }
            };
            let start = prefix(&name);
            out.push(Link {
                url_var: var("endpoint_var", format!("{start}_URL"))?,
                model_var: var("model_var", format!("{start}_MODEL"))?,
                key_var: var("", format!("{start}_API_KEY"))?,
                model: model["model"].as_str().unwrap_or_default().trim().to_string(),
                settings: Settings { context_size: model["context_size"].as_u64(), ..flags(model.get("runtime_flags")).0 },
                service: service.clone(),
                name,
            });
        }
    }
    Ok((out, notes))
}

// ---------------------------------------------------------------- the check and the start

fn missing(link: &Link) -> String {
    format!("{} needs the model {}, which isn't downloaded. Get one on the Models page (its size stands there before the download) and write its name from there in the file.", link.service, link.model)
}

/// The preview's sentence for one link: what the service gets, or what is missing.
fn told(link: &Link, local: &dyn Local) -> String {
    let Some((model, mb)) = local.downloaded(&link.model) else { return missing(link) };
    let asked = link.settings.in_words();
    let asked = if asked.is_empty() { String::new() } else { format!(" The file asks for {asked}: choose it on the Models page.") };
    format!("{} uses the local model {model} ({mb} MB) as {} and {}.{asked}", link.service, link.url_var, link.model_var)
}

/// Takes `models` out of the model: Compose never sees the key.
pub fn check(model: &mut Value, _ctx: &Ctx, notes: &mut Vec<String>) -> Result<(), String> {
    take_out(&Ducky, model, notes)
}

fn take_out(local: &dyn Local, model: &mut Value, notes: &mut Vec<String>) -> Result<(), String> {
    let (links, dropped) = links(model)?;
    notes.extend(links.iter().map(|link| told(link, local)));
    notes.extend(dropped);
    if let Some(top) = model.as_object_mut() {
        top.remove("models");
    }
    for service in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flat_map(|all| all.values_mut()) {
        if let Some(service) = service.as_object_mut() {
            service.remove("models");
        }
    }
    Ok(())
}

/// Right before a stack starts: the address and name of each linked model as variables of its
/// service in the checked `model`. `given` is the file as resolved, `models` still in it.
pub fn apply(chat: &str, given: &Value, model: &mut Value) -> Result<Vec<String>, String> {
    apply_with(&Ducky, chat, given, model)
}

/// The name the person knows a project by: `ducky-7d4f8670-shop` is `shop`, the name a link
/// is kept under.
fn project_of(name: &str) -> &str {
    let own = |rest: &str| rest.split_once('-').is_some_and(|(chat, name)| chat.len() == 8 && chat.bytes().all(|b| b.is_ascii_hexdigit()) && !name.is_empty());
    name.strip_prefix("ducky-").filter(|rest| own(rest)).map_or(name, |rest| &rest[9..])
}

fn apply_with(local: &dyn Local, chat: &str, given: &Value, model: &mut Value) -> Result<Vec<String>, String> {
    let (links, _) = links(given)?;
    // Every model is there before the project is linked.
    let mut found = Vec::new();
    for link in links {
        let (name, _) = local.downloaded(&link.model).ok_or_else(|| missing(&link))?;
        found.push((link, name));
    }
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let served = local.link(chat, project_of(given["name"].as_str().unwrap_or_default()))?;
    let mut notes = Vec::new();
    for (link, name) in found {
        let service = model.get_mut("services").and_then(|all| all.get_mut(&link.service)).ok_or_else(|| format!("the checked file has no service {}", link.service))?;
        if !service["environment"].is_object() {
            service["environment"] = json!({});
        }
        for (var, value) in [(&link.url_var, &served.url), (&link.model_var, &name), (&link.key_var, &served.key)] {
            // A value the person wrote into the file stays theirs.
            if service["environment"].get(var).is_none_or(Value::is_null) {
                service["environment"][var] = json!(value);
            }
        }
        notes.push(format!("{} reaches {name} as {} while it runs; start it on the Models page.", link.service, link.name));
    }
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// One downloaded model, by the name a file gives it, and the links that were made.
    #[derive(Default)]
    struct Page {
        linked: Mutex<Vec<(String, String)>>,
    }

    const FILE: &str = "bartowski/SmolLM2-1.7B-Instruct-GGUF/SmolLM2-1.7B-Instruct-Q4_K_M.gguf";

    impl Local for Page {
        fn downloaded(&self, name: &str) -> Option<(String, u64)> {
            (name == "ai/smollm2").then(|| (FILE.to_string(), 1_100))
        }
        fn link(&self, chat: &str, project: &str) -> Result<Linked, String> {
            self.linked.lock().unwrap().push((chat.into(), project.into()));
            Ok(Linked { url: "http://ducky-models:8080/v1".into(), key: "k-1".into() })
        }
    }

    fn file(link: Value, def: Value) -> Value {
        json!({"name": "ducky-7d4f8670-shop", "services": {"web": {"image": "w", "environment": {"A": "1"}, "models": link}}, "models": {"llm": def}})
    }

    /// The checked copy after the check, then its start: the service's variables.
    fn started(given: &Value, page: &Page) -> Result<Value, String> {
        let mut model = given.clone();
        take_out(page, &mut model, &mut Vec::new())?;
        assert!(model.get("models").is_none() && model["services"]["web"].get("models").is_none(), "Compose never sees the key");
        assert!(page.linked.lock().unwrap().is_empty(), "a preview links nothing");
        apply_with(page, "chat-a", given, &mut model)?;
        Ok(model["services"]["web"]["environment"].take())
    }

    #[test]
    fn the_short_form_gives_two_variables() {
        // As the file writes it, and as the pinned Compose answers it.
        for link in [json!(["llm"]), json!({"llm": null})] {
            let page = Page::default();
            let env = started(&file(link, json!({"model": "ai/smollm2"})), &page).unwrap();
            assert_eq!(env, json!({"A": "1", "LLM_URL": "http://ducky-models:8080/v1", "LLM_MODEL": FILE, "LLM_API_KEY": "k-1"}));
            assert_eq!(*page.linked.lock().unwrap(), [("chat-a".to_string(), "shop".to_string())], "by the name the person knows");
        }
        assert_eq!(prefix("ai-model"), "AI_MODEL");
        assert_eq!((project_of("shop"), project_of("ducky-tail-x")), ("shop", "ducky-tail-x"));
    }

    #[test]
    fn own_variable_names_are_used() {
        let env = started(&file(json!({"llm": {"endpoint_var": "AI_URL", "model_var": "AI_NAME"}}), json!({"model": "ai/smollm2"})), &Page::default()).unwrap();
        assert_eq!((&env["AI_URL"], &env["AI_NAME"]), (&json!("http://ducky-models:8080/v1"), &json!(FILE)));
        assert!(env.get("LLM_URL").is_none());
        assert!(started(&file(json!({"llm": {"endpoint_var": "A=B"}}), json!({"model": "ai/smollm2"})), &Page::default()).unwrap_err().contains("not a variable's name"));
        // A value of the file's own is kept.
        let mut given = file(json!(["llm"]), json!({"model": "ai/smollm2"}));
        given["services"]["web"]["environment"]["LLM_URL"] = json!("http://mine");
        assert_eq!(started(&given, &Page::default()).unwrap()["LLM_URL"], "http://mine");
    }

    #[test]
    fn an_unknown_flag_is_dropped_by_name() {
        let given = file(json!(["llm"]), json!({"model": "ai/smollm2", "context_size": 4096, "runtime_flags": ["--temp", "0.7", "--top-k=40", "--top-p 0.9", "--embeddings", "--rpc", "evil:1", "--log-file=/etc/x", "--temp", "$(rm)"]}));
        let (found, dropped) = links(&given).unwrap();
        let settings = &found[0].settings;
        assert_eq!((settings.context_size, settings.top_k, settings.top_p, settings.embeddings), (Some(4096), Some(40), Some(0.9), true));
        assert_eq!(settings.temperature, None, "a value that is no number is not taken");
        assert_eq!(dropped, ["Model llm: the setting --rpc is left out.", "Model llm: the setting --log-file is left out.", "Model llm: the setting --temp is left out."]);
        let mut notes = Vec::new();
        take_out(&Page::default(), &mut given.clone(), &mut notes).unwrap();
        assert!(notes[0].ends_with("The file asks for context 4096, top-k 40, top-p 0.9, embeddings: choose it on the Models page."), "{}", notes[0]);
        assert!(!notes.join(" ").contains("evil") && !notes.join(" ").contains("rm"), "no value of the file is repeated");
        assert!(links(&file(json!(["llm"]), json!({"model": "--help"}))).is_err());
        assert!(links(&file(json!(["llm"]), json!({"model": "a", "context_size": "big"}))).is_err());
    }

    #[test]
    fn a_missing_model_is_named_not_downloaded() {
        let page = Page::default();
        let given = file(json!(["llm"]), json!({"model": "ai/qwen3"}));
        let mut notes = Vec::new();
        take_out(&page, &mut given.clone(), &mut notes).unwrap();
        assert!(notes[0].starts_with("web needs the model ai/qwen3, which isn't downloaded."), "{}", notes[0]);
        assert_eq!(started(&given, &page).unwrap_err(), notes[0]);
        assert!(page.linked.lock().unwrap().is_empty());
        assert!(links(&json!({"services": {"web": {"models": ["other"]}}})).unwrap_err().contains("doesn't name"));
    }

    #[test]
    fn a_file_without_models_stays_as_it_is() {
        let page = Page::default();
        let mut model = json!({"services": {"web": {"image": "w"}}});
        let given = model.clone();
        assert_eq!(apply_with(&page, "c", &given, &mut model), Ok(Vec::new()));
        assert_eq!(model, given);
        assert!(page.linked.lock().unwrap().is_empty());
    }
}
