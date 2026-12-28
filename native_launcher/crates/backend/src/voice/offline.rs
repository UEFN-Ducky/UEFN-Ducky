//! Which engine dictates offline, chosen here for each phrase (`offline_engine.py`):
//! Parakeet Ultra ([`super::parakeet`]) for its 25 languages when it is installed, Whisper
//! ([`super::whisper`]) for every other language and for whoever has only Whisper.

use serde_json::{json, Value};

use super::{parakeet, whisper};

/// The languages Parakeet Ultra knows, by code.
const PARAKEET_LANGUAGES: [&str; 25] = [
    "bg", "cs", "da", "de", "el", "en", "es", "et", "fi", "fr", "hr", "hu", "it", "lt", "lv", "mt", "nl", "pl", "pt", "ro", "ru", "sk", "sl", "sv", "uk",
];

const WHISPER: &str = "whisper";
const PARAKEET: &str = "parakeet";

/// What this PC has.
#[derive(Clone, Default)]
struct Here {
    whisper: bool,
    parakeet: bool,
    /// The processor can run Parakeet Ultra.
    runs_parakeet: bool,
    /// The languages Windows is set to: its display language and its region's.
    system: Vec<String>,
}

fn known(lang: &str) -> bool {
    let code = lang.trim().to_lowercase();
    PARAKEET_LANGUAGES.contains(&code.split(['-', '_']).next().unwrap_or_default())
}

impl Here {
    /// The engine that fits `lang` best, installed or not. Auto-detect goes by the system's
    /// languages: Parakeet Ultra gives no error for a language it doesn't know, only wrong words.
    fn fitting(&self, lang: &str) -> &'static str {
        let lang = lang.trim();
        let speaks = if lang.is_empty() || lang.eq_ignore_ascii_case("auto") {
            !self.system.is_empty() && self.system.iter().all(|system| known(system))
        } else {
            known(lang)
        };
        if self.runs_parakeet && speaks { PARAKEET } else { WHISPER }
    }

    /// The installed engine that takes a phrase in `lang`, "" for none.
    fn chosen(&self, lang: &str) -> &'static str {
        if self.parakeet && self.fitting(lang) == PARAKEET {
            PARAKEET
        } else if self.whisper {
            WHISPER
        } else {
            ""
        }
    }

    fn status(&self, lang: &str) -> Value {
        let (engine, fitting) = (self.chosen(lang), self.fitting(lang));
        let list = |whisper: bool, parakeet: bool| -> Vec<&str> { [(whisper, WHISPER), (parakeet, PARAKEET)].into_iter().filter(|(there, _)| *there).map(|(_, name)| name).collect() };
        json!({
            "ready": !engine.is_empty(),
            "engine": engine,
            "offer": if engine == fitting || !cfg!(windows) { "" } else { fitting },
            "installed": list(self.whisper, self.parakeet && self.runs_parakeet),
            "available": list(cfg!(windows), self.runs_parakeet),
        })
    }
}

async fn here() -> Here {
    let (whisper, parakeet) = tokio::join!(whisper::installed(), parakeet::installed());
    Here { whisper, parakeet, runs_parakeet: parakeet::runs_here(), system: system_languages() }
}

#[cfg(windows)]
fn system_languages() -> Vec<String> {
    const LONGEST: usize = 85; // LOCALE_NAME_MAX_LENGTH
    #[link(name = "kernel32")]
    extern "system" {
        fn GetUserDefaultLocaleName(name: *mut u16, size: i32) -> i32;
        fn GetUserDefaultUILanguage() -> u16;
        fn LCIDToLocaleName(id: u32, name: *mut u16, size: i32, flags: u32) -> i32;
    }
    let read = |ask: &dyn Fn(*mut u16, i32) -> i32| {
        let mut name = [0u16; LONGEST];
        let size = usize::try_from(ask(name.as_mut_ptr(), LONGEST as i32)).unwrap_or(0);
        String::from_utf16_lossy(&name[..size.saturating_sub(1).min(LONGEST)])
    };
    // SAFETY: each call writes at most LONGEST characters into a buffer of that size and gives
    // the count with the closing zero, 0 on failure.
    let names = [read(&|name, size| unsafe { GetUserDefaultLocaleName(name, size) }), read(&|name, size| unsafe { LCIDToLocaleName(u32::from(GetUserDefaultUILanguage()), name, size, 0) })];
    names.into_iter().filter(|name| !name.is_empty()).collect()
}

#[cfg(not(windows))]
fn system_languages() -> Vec<String> {
    Vec::new()
}

/// `{ready, engine, offer, installed, available}` for `lang` (empty = detect). Loads nothing.
pub async fn status(lang: &str) -> Value {
    here().await.status(lang)
}

/// Install `engine`; empty = the one that fits Auto-detect here.
pub async fn install(engine: &str) -> Value {
    let engine = match engine.trim() {
        "" => here().await.fitting(""),
        named => named,
    };
    match engine {
        PARAKEET => parakeet::install().await,
        WHISPER => whisper::install().await,
        _ => json!({"ok": false, "error": "Unknown dictation engine."}),
    }
}

/// `{ok, text, language}`: `lang` empty = detect, `prompt` = the words said before this phrase.
/// Dictation begins with an empty `encoded`: it only loads the model of the engine for `lang`.
pub async fn transcribe(encoded: &str, lang: &str, prompt: &str) -> Value {
    match here().await.chosen(lang) {
        PARAKEET => parakeet::transcribe(encoded, lang).await,
        // Whisper says itself when it isn't installed.
        _ => whisper::transcribe(encoded, lang, prompt).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pc(whisper: bool, parakeet: bool, system: &str) -> Here {
        Here { whisper, parakeet, runs_parakeet: true, system: vec![system.into()] }
    }

    #[test]
    fn a_picked_language_goes_to_the_engine_that_knows_it() {
        let both = pc(true, true, "en-US");
        assert_eq!(both.chosen("ja"), WHISPER);
        assert_eq!(both.chosen("fr"), PARAKEET);
        assert_eq!(both.chosen("no"), WHISPER);
        assert_eq!(both.chosen("spanish"), WHISPER, "a name Whisper detected stays with Whisper");
        assert_eq!(PARAKEET_LANGUAGES.iter().filter(|code| both.chosen(code) == PARAKEET).count(), 25);
    }

    #[test]
    fn auto_detect_goes_by_the_systems_language() {
        assert_eq!(pc(true, true, "fr-FR").chosen(""), PARAKEET);
        assert_eq!(pc(true, true, "ja-JP").chosen(""), WHISPER);
        assert_eq!(pc(true, true, "ja-JP").chosen("auto"), WHISPER);
        let mixed = Here { system: vec!["en-US".into(), "ja-JP".into()], ..pc(true, true, "") };
        assert_eq!(mixed.chosen(""), WHISPER, "an English Windows in Japan");
        assert_eq!(Here { system: vec![], ..mixed }.chosen(""), WHISPER);
    }

    #[test]
    fn whoever_has_only_whisper_goes_on_with_it() {
        let whisper = pc(true, false, "fr-FR");
        for lang in ["", "fr", "ja"] {
            assert_eq!(whisper.chosen(lang), WHISPER, "{lang}");
        }
    }

    #[test]
    fn only_the_new_engine_there_takes_only_its_languages() {
        let parakeet = pc(false, true, "fr-FR");
        assert_eq!((parakeet.chosen(""), parakeet.chosen("de"), parakeet.chosen("ja")), (PARAKEET, PARAKEET, ""));
        assert_eq!(parakeet.fitting("ja"), WHISPER);
    }

    #[test]
    fn an_older_processor_or_arm_stays_with_whisper() {
        let old = Here { runs_parakeet: false, ..pc(true, true, "fr-FR") };
        assert_eq!((old.chosen("fr"), old.chosen(""), old.fitting("fr")), (WHISPER, WHISPER, WHISPER));
        assert_eq!(Here { whisper: false, ..old }.chosen("fr"), "");
    }

    #[test]
    fn the_status_says_who_dictates_and_what_to_offer() {
        let offer = |name: &'static str| if cfg!(windows) { name } else { "" };
        let french = pc(true, false, "fr-FR").status("");
        assert_eq!((&french["ready"], &french["engine"], &french["offer"]), (&json!(true), &json!(WHISPER), &json!(offer(PARAKEET))));
        assert_eq!(french["installed"], json!([WHISPER]));
        let empty = pc(false, false, "fr-FR");
        assert_eq!(empty.status("ja")["offer"], offer(WHISPER));
        assert_eq!(empty.status("")["offer"], offer(PARAKEET));
        assert_eq!(empty.status("")["ready"], false);
        assert_eq!(pc(true, true, "fr-FR").status("")["offer"], "");
    }

    #[cfg(windows)]
    #[test]
    fn windows_names_its_languages() {
        let names = system_languages();
        assert!(!names.is_empty() && names.iter().all(|name| name.len() >= 2 && !name.contains('\0')), "{names:?}");
    }
}
