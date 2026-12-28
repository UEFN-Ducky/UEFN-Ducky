//! A search question read before it is asked (`web_question.py`): its operators (`site:`,
//! `-word`, `"a phrase"`), the words that carry it, and whether a result row fits it. Engines
//! answer a program with rows for the first word alone, so no row is handed on unread.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use super::text::{split, unquote};

/// Words that say nothing about the subject, and the parts of a web address.
const SMALL: &str = "a an the and or not for of in on at to by as is are was were be been do does did has have had how what when where which who whom whose why with from into over under about than that this these those it its i you your we our they their he she can could should would will may might must if then there here any all some most more very just also please tell show find me my last latest current today der die das den dem des ein eine einen und oder ist sind wie wer wo wann warum welche welcher mit von für auf im zu le la les un une du et est sont pour dans sur avec quel quelle que qui comment el los las una y es para con por del como cual qué cuál cómo www http https html htm php com org net edu gov io co";

static PARTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(-?)(?:([A-Za-z]+):)?(?:"([^"]*)"|([^\s"]+))"#).expect("question parts"));
static SMALL_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| SMALL.split(' ').collect());

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Question {
    /// `site:` hosts, with a path when one was given; a row must be in one of them.
    pub sites: Vec<String>,
    pub not_sites: Vec<String>,
    /// `-word` and `-"a phrase"`, as tokens joined by a space.
    pub minus: Vec<String>,
    /// Quoted phrases, as tokens joined by a space.
    pub phrases: Vec<String>,
    /// The same phrases as they were written.
    pub quoted: Vec<String>,
    /// The words that carry the question.
    pub words: Vec<String>,
}

/// How well a row fits; the higher `score`, the better.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    /// A quoted phrase is in neither its title, snippet nor link.
    pub loose: bool,
    pub score: usize,
}

/// `tokens`: the runs of letters and digits, lowercased.
pub fn tokens(text: &str) -> Vec<String> {
    text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()).map(str::to_string).collect()
}

/// A script written without spaces between its words.
fn unspaced(word: &str) -> bool {
    word.chars().any(|c| matches!(c as u32, 0x3040..=0x30FF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF))
}

/// `word_in`: `word` is in `joined` (tokens joined by a space, one at each end).
pub fn word_in(word: &str, joined: &str) -> bool {
    let len = word.chars().count();
    if unspaced(word) {
        return joined.contains(word);
    }
    if len < 4 {
        return joined.contains(&format!(" {word} "));
    }
    let stem = if len > 4 { word.strip_suffix('s').unwrap_or(word) } else { word };
    // A long word may end a compound ("Hochspannungsleitung"); a short one must start a word.
    joined.contains(&format!(" {stem}")) || (len >= 7 && joined.contains(stem))
}

/// `joined`: tokens with a space at each end, for [`word_in`] and phrases.
pub fn joined(text: &str) -> String {
    format!(" {} ", tokens(text).join(" "))
}

fn site_value(raw: &str) -> String {
    let value = raw.trim().to_lowercase();
    let value = value.split_once("://").map_or(value.as_str(), |(_, rest)| rest);
    value.trim_start_matches("*.").trim_start_matches("www.").trim_matches(['.', '/', ',', ')']).to_string()
}

/// `add_words`: the words of `text` that carry it, each once; pairs of signs where a script has no spaces.
fn add_words(out: &mut Vec<String>, text: &str, all: bool) {
    for token in tokens(text) {
        let pieces: Vec<String> = if unspaced(&token) {
            let signs: Vec<char> = token.chars().collect();
            if signs.len() < 3 { vec![token] } else { signs.windows(2).map(|w| w.iter().collect()).collect() }
        } else {
            vec![token]
        };
        for piece in pieces {
            let carries = all || unspaced(&piece) || (piece.chars().count() >= 2 && !SMALL_WORDS.contains(piece.as_str()));
            if carries && !out.contains(&piece) {
                out.push(piece);
            }
        }
    }
}

/// `carrying`: the words of `text` that say what it is about, each once.
pub fn carrying(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    add_words(&mut out, text, false);
    out
}

impl Question {
    /// `read_question`.
    pub fn read(query: &str) -> Question {
        let mut q = Question::default();
        let mut plain: Vec<&str> = Vec::new();
        for part in PARTS.captures_iter(query) {
            let quoted = part.get(3).map(|m| m.as_str());
            let value = quoted.or(part.get(4).map(|m| m.as_str())).unwrap_or_default();
            let operator = part.get(2).map(|m| m.as_str().to_lowercase()).unwrap_or_default();
            // "-5 degrees" is a number, not a word to leave out.
            let minus = &part[1] == "-" && !value.starts_with(|c: char| c.is_ascii_digit());
            match operator.as_str() {
                "site" => {
                    let site = site_value(value);
                    if !site.is_empty() {
                        if minus { q.not_sites.push(site) } else { q.sites.push(site) }
                    }
                    continue;
                }
                "filetype" | "ext" | "lang" | "loc" | "before" | "after" => continue,
                "" | "intitle" | "inurl" | "intext" => {}
                // "Verse:persistence" is two words, not an operator.
                _ if !minus && quoted.is_none() => plain.push(part.get(2).map_or("", |m| m.as_str())),
                _ => {}
            }
            let phrase = tokens(value).join(" ");
            if phrase.is_empty() {
                continue;
            }
            if minus {
                q.minus.push(phrase);
            } else if quoted.is_some() {
                q.phrases.push(phrase);
                q.quoted.push(value.trim().to_string());
            } else {
                plain.push(value);
            }
        }
        let plain = plain.join(" ");
        add_words(&mut q.words, &plain, false);
        if q.words.is_empty() && q.phrases.is_empty() {
            add_words(&mut q.words, &plain, true); // only small words: then they are the question
        }
        q
    }

    /// `site_fits`: the link is inside a `site:` of the question, and in none it leaves out.
    pub fn site_fits(&self, url: &str) -> bool {
        let parts = split(url);
        let host = parts.hostname();
        let inside = |site: &String| {
            let (want, path) = site.split_once('/').unwrap_or((site, ""));
            (host == want || host.ends_with(&format!(".{want}"))) && (path.is_empty() || parts.path.to_lowercase().trim_start_matches('/').starts_with(path))
        };
        (self.sites.is_empty() || self.sites.iter().any(inside)) && !self.not_sites.iter().any(inside)
    }

    /// `row_fit`: None for a row that doesn't fit. Every quoted phrase, or `loose`; without
    /// all of them, at least half of the words.
    pub fn fit(&self, title: &str, snippet: &str, url: &str) -> Option<Fit> {
        if !self.site_fits(url) {
            return None;
        }
        let link = url.split_once("://").map_or(url, |(_, rest)| rest);
        let head = joined(title);
        let blob = joined(&format!("{title} {snippet} {}", unquote(link)));
        if self.minus.iter().any(|m| blob.contains(&format!(" {m} "))) {
            return None;
        }
        let loose = self.phrases.iter().any(|p| !blob.contains(&format!(" {p} ")));
        let mut wanted = self.words.clone();
        if loose {
            for phrase in &self.phrases {
                add_words(&mut wanted, phrase, false);
            }
        }
        let hits = wanted.iter().filter(|w| word_in(w, &blob)).count();
        if (loose || self.phrases.is_empty()) && hits * 2 < wanted.len() {
            return None;
        }
        let in_title = wanted.iter().filter(|w| word_in(w, &head)).count();
        Some(Fit { loose, score: hits * 10 + in_title * 3 })
    }

    /// `looser`: a wider question to try when nothing fits, or "".
    pub fn looser(&self, query: &str) -> String {
        if !self.phrases.is_empty() {
            return query.replace('"', "").split_whitespace().collect::<Vec<_>>().join(" ");
        }
        if !self.sites.is_empty() {
            return self.words.join(" ");
        }
        if self.words.len() > 4 {
            return self.words[..4].join(" ");
        }
        String::new()
    }
}

/// `market`: the language and market an engine is asked with, from the question itself.
pub fn market(query: &str) -> (&'static str, &'static str) {
    let has = |lo: u32, hi: u32| query.chars().any(|c| (lo..=hi).contains(&(c as u32)));
    if has(0x3040, 0x30FF) {
        return ("ja", "ja-JP");
    }
    if has(0xAC00, 0xD7AF) {
        return ("ko", "ko-KR");
    }
    if has(0x4E00, 0x9FFF) {
        return ("zh-hans", "zh-CN");
    }
    if has(0x0400, 0x04FF) {
        return ("ru", "ru-RU");
    }
    let words = tokens(query);
    let count = |list: &str| list.split(' ').filter(|w| words.iter().any(|t| t == w)).count();
    if query.contains('ß') || count("der die das und ist wie wer für nicht wo wann ein eine welche von mit auf zum zur") >= 2 {
        return ("de", "de-DE");
    }
    if count("le la les des est pour quel quelle comment où dans sur avec une du") >= 2 {
        return ("fr", "fr-FR");
    }
    if count("el los las qué cómo para cuál dónde del una por con es") >= 2 {
        return ("es", "es-ES");
    }
    ("en", "en-US")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn operators_and_address_parts_are_never_words() {
        let q = Question::read(r#"site:dev.epicgames.com "Stormwing" "Spawner""#);
        assert_eq!((q.sites.clone(), q.phrases.clone(), q.words.clone()), (list(&["dev.epicgames.com"]), list(&["stormwing", "spawner"]), vec![]));
        let q = Question::read("site:https://www.epri.com/research -login -site:x.com what is the EPRI weights www.epri.com filetype:pdf");
        assert_eq!((q.sites, q.not_sites, q.minus, q.words), (list(&["epri.com/research"]), list(&["x.com"]), list(&["login"]), list(&["epri", "weights"])));
    }

    #[test]
    fn a_site_question_only_takes_rows_of_that_site() {
        let q = Question::read(r#"site:dev.epicgames.com "Stormwing" "Spawner""#);
        assert_eq!(q.fit("Stormwing Spawner", "", "https://zhihu.com/stormwing"), None);
        assert_eq!(q.fit("iCloud", "Sign in to iCloud", "https://www.icloud.com/"), None);
        assert!(!q.fit("Stormwing Spawner devices", "", "https://dev.epicgames.com/a").unwrap().loose);
        assert!(q.fit("Spawner devices", "", "https://dev.epicgames.com/a").unwrap().loose);
        assert_eq!(q.fit("Fortnite docs", "", "https://dev.epicgames.com/a"), None);
        assert_eq!(q.fit("Stormwing Spawner", "", "https://notdev.epicgames.com.evil.example/"), None);
    }

    #[test]
    fn a_row_needs_half_of_the_words() {
        let q = Question::read("who won the last Formula 1 race");
        assert_eq!(q.words, list(&["won", "formula", "race"]));
        assert_eq!(q.fit("South Korean won - Wikipedia", "", "https://en.wikipedia.org/wiki/South_Korean_won"), None);
        assert!(q.fit("F1 results", "Norris won the race", "https://f1.example/").is_some());
        let q = Question::read("minimum clearance 230 kV over freeway metres");
        assert_eq!(q.fit("MINIMUM Definition & Meaning", "", "https://www.merriam-webster.com/dictionary/minimum"), None);
    }

    #[test]
    fn left_out_words_and_phrases_drop_a_row() {
        let q = Question::read(r#"jaguar speed -car -"for sale""#);
        assert!(q.fit("Jaguar top speed", "The cat runs", "https://a.example/").is_some());
        assert_eq!(q.fit("Jaguar car speed", "", "https://a.example/"), None);
        assert_eq!(q.fit("Jaguar speed", "Now for sale", "https://a.example/"), None);
        assert!(Question::read("water at -5 degrees").minus.is_empty());
    }

    #[test]
    fn a_wider_question_drops_the_quotes_first_then_the_site() {
        let wider = |query: &str| Question::read(query).looser(query);
        assert_eq!(wider(r#"site:a.com "Storm wing""#), "site:a.com Storm wing");
        assert_eq!(wider("site:a.com storm wing"), "storm wing");
        assert_eq!(wider("one two three four five six"), "one two three four");
        assert_eq!(wider("storm wing"), "");
    }

    #[test]
    fn the_market_follows_the_questions_language() {
        assert_eq!(market("wie hoch ist der Abstand").1, "de-DE");
        assert_eq!(market("how do you die in the game").1, "en-US");
        assert_eq!(market("フォートナイト").1, "ja-JP");
        assert_eq!(Question::read("送電線の高さ").words.len(), 5);
    }
}
