//! Downloads under a publisher's own terms, which using them accepts. Before the first one on
//! this PC the person sees one sentence with the link and says yes; the yes is kept for the PC,
//! so nothing asks again. An agent can't give it: its card is the person's alone
//! (`person_only`) and never goes by "Allow everything", and the download itself refuses until
//! the yes is there.
//!
//! Kept in one file under `app_data_dir()`, which the walls deny to every sandbox.
#![allow(clippy::disallowed_methods)] // called in spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Map, Value};

use super::panel::refusal;

/// The question on an agent's card.
const QUESTION: &str = "sandbox_terms";

#[derive(Debug)]
pub struct Terms {
    /// Its name in the file.
    id: &'static str,
    /// What is downloaded.
    what: &'static str,
    /// What stands before the link.
    lead: &'static str,
    pub url: &'static str,
    /// What to do instead of, or for, the yes.
    fix: &'static str,
}

/// Only the builds for Windows: Microsoft gives those for Linux and macOS under the MIT license.
pub static DOTNET: Terms = Terms {
    id: "dotnet-sdk",
    what: "Microsoft's .NET SDK",
    lead: "Its terms",
    url: "https://dotnet.microsoft.com/dotnet_library_license.htm",
    fix: "Add .NET under Languages in the Sandbox tab: Ducky asks there.",
};

/// The CUDA libraries in llama.cpp's image for NVIDIA GPUs.
pub static NVIDIA: Terms = Terms {
    id: "nvidia-cuda",
    what: "llama.cpp with NVIDIA's CUDA libraries",
    lead: "Its terms, which only an adult may accept",
    url: "https://docs.nvidia.com/cuda/eula/",
    fix: "Start the model on the Models page of the Sandbox tab: Ducky asks there. With the GPU off, Ducky's models run on the processor and need no yes.",
};

pub fn file() -> PathBuf {
    crate::app_data_dir().join("sandbox-terms.json")
}

/// The saved yeses; a missing or damaged file is none.
fn agreed_all(file: &Path) -> Map<String, Value> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    serde_json::from_str::<Value>(&text).ok().and_then(|all| all["agreed"].as_object().cloned()).unwrap_or_default()
}

impl Terms {
    /// The sentence up to its link.
    fn text(&self) -> String {
        format!("This downloads {}. {}:", self.what, self.lead)
    }

    pub fn sentence(&self) -> String {
        format!("{} {}", self.text(), self.url)
    }

    pub fn agreed_in(&self, file: &Path) -> bool {
        agreed_all(file).get(self.id).is_some_and(Value::is_number)
    }

    pub fn agree_in(&self, file: &Path) -> Result<(), String> {
        static ONE_WRITER: Mutex<()> = Mutex::new(());
        let _one = ONE_WRITER.lock().unwrap_or_else(|poison| poison.into_inner());
        let failed = |error: std::io::Error| format!("Your yes could not be saved: {error}");
        let mut agreed = agreed_all(file);
        agreed.insert(self.id.into(), json!(crate::store::now()));
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(failed)?;
        }
        let part = file.with_extension("json.part");
        std::fs::write(&part, json!({"v": 1, "agreed": agreed}).to_string()).and_then(|()| std::fs::rename(&part, file)).map_err(failed)
    }

    pub async fn agreed(&'static self) -> bool {
        tokio::task::spawn_blocking(move || self.agreed_in(&file())).await.unwrap_or(false)
    }

    /// The person said yes: on an agent's card or in the tab.
    pub async fn agree(&'static self) -> Result<(), String> {
        tokio::task::spawn_blocking(move || self.agree_in(&file())).await.map_err(|error| error.to_string())?
    }

    /// The tab's yes, answered.
    pub async fn agree_tab(&'static self) -> Value {
        match self.agree().await {
            Ok(()) => json!({"ok": true}),
            Err(why) => refusal("failed", why, None),
        }
    }

    /// Why nothing was downloaded, in one line (a kit's step shows its last line only).
    pub fn why(&self) -> String {
        format!("Nothing was downloaded: the person has not agreed to the terms yet. {}", self.sentence())
    }

    /// The download's answer until the person agreed. `terms` is what the tab's question shows.
    pub fn refusal(&self) -> Value {
        let mut out = refusal("confirm", self.why(), Some(self.fix));
        out["terms"] = json!({"text": self.text(), "url": self.url});
        out
    }

    /// An agent's card; `what` is what the agent asked for.
    pub fn card(&self, what: &str) -> Value {
        json!([{
            "id": QUESTION,
            "prompt": format!("{} Do you agree?", self.sentence()),
            "detail": what,
            "person_only": true,
            "allow_free_text": false,
            "options": [
                {"id": "agree", "label": "Agree and download", "description": "Kept for this PC: Ducky doesn't ask again."},
                {"id": "deny", "label": "Don't download", "description": "Nothing is downloaded."},
            ],
        }])
    }
}

/// The card was answered with a yes: only its own button counts.
pub fn said_yes(out: &Value) -> bool {
    out["answers"][QUESTION]["selected"].as_array().is_some_and(|picked| picked.iter().any(|id| id == "agree"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_yes_is_kept_for_the_pc_and_a_damaged_file_is_none() {
        let dir = std::env::temp_dir().join(format!("ducky-terms-{}", crate::api::uuid4()));
        let at = dir.join("terms.json");
        assert!(!DOTNET.agreed_in(&at) && !NVIDIA.agreed_in(&at));
        DOTNET.agree_in(&at).unwrap();
        assert!(DOTNET.agreed_in(&at) && !NVIDIA.agreed_in(&at), "each has a yes of its own");
        NVIDIA.agree_in(&at).unwrap();
        assert!(DOTNET.agreed_in(&at) && NVIDIA.agreed_in(&at));
        for damaged in ["", "[]", "{\"agreed\": \"dotnet-sdk\"}", "{\"agreed\": {\"dotnet-sdk\": null}}"] {
            std::fs::write(&at, damaged).unwrap();
            assert!(!DOTNET.agreed_in(&at), "{damaged}");
        }
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(file().parent(), Some(crate::app_data_dir().as_path()), "the folder the walls deny");
    }

    #[test]
    fn each_sentence_names_the_publisher_and_its_link() {
        assert_eq!(DOTNET.sentence(), "This downloads Microsoft's .NET SDK. Its terms: https://dotnet.microsoft.com/dotnet_library_license.htm");
        assert_eq!(NVIDIA.sentence(), "This downloads llama.cpp with NVIDIA's CUDA libraries. Its terms, which only an adult may accept: https://docs.nvidia.com/cuda/eula/");
        for terms in [&DOTNET, &NVIDIA] {
            let no = terms.refusal();
            assert_eq!((no["ok"].as_bool(), no["code"].as_str(), no["terms"]["url"].as_str()), (Some(false), Some("confirm"), Some(terms.url)));
            let why = no["error"].as_str().unwrap();
            assert!(why.contains("has not agreed") && why.ends_with(&terms.sentence()), "{why}");
            assert!(why.len() < 300 && !why.contains('\n'), "a kit's step shows 300 characters of one line");
        }
    }
}
