//! What stands under a reply: the media its tools made this turn, and every video, picture or
//! sound its words name, wherever it was made (a command, the chat's sandbox, another agent of
//! its team). Each shows once per chat; written as a picture, `![name](path)`, it shows again.
//!
//! Dec 31 2026: a film made with ffmpeg came as a link the person could not play, and a video
//! its tools checked on five times came five times.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::generated_media::{attachment_of, kept_as, media_kind, note_media_file, resolve, turn_attachments};
use crate::api::Api;
use crate::tools::panel::permission::{starter_root, Kv};
use crate::tools_web::text::unquote;

/// The most files one reply's words bring in.
const MOST: usize = 12;
/// A bigger file stays a link: it is copied whole into Ducky's folder.
const MAX_BYTES: u64 = 512 * 1024 * 1024;

/// A picture or link's target, a code span, or a full path in the text.
static SPAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(!?)\[[^\]\n]*\]\(\s*(?:<([^>\n]+)>|([^()\n]*(?:\([^()\n]*\)[^()\n]*)*))\s*\)",
        r"|`([^`\n]+)`",
        r#"|((?:[A-Za-z]:[\\/]|~?/)[^\s`"'<>|*?()\[\]]+)"#,
    ))
    .expect("a fixed pattern")
});

#[derive(Debug, PartialEq)]
struct Named {
    text: String,
    /// Written as a picture: shown also when this chat had it before.
    again: bool,
}

impl Named {
    fn is_media(&self) -> bool {
        let name = self.text.rsplit(['/', '\\']).next().unwrap_or_default().to_lowercase();
        !matches!(media_kind(&name), "" | "motion") || name.ends_with(".motion.html")
    }

    fn is_bare(&self) -> bool {
        !self.text.contains(['/', '\\'])
    }
}

/// Everything a message says: what it said between its tool calls, and its own text.
pub fn words(content: &str, blocks: &[Value]) -> String {
    let between = blocks.iter().filter(|block| block["type"] == "text").filter_map(|block| block["text"].as_str());
    between.chain(Some(content)).collect::<Vec<_>>().join("\n\n")
}

/// The paths and names in `said`, code blocks left out (a command's files are not its result).
fn named(said: &str) -> Vec<Named> {
    let mut fenced = false;
    let mut found: Vec<Named> = Vec::new();
    for line in said.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        for span in SPAN.captures_iter(line) {
            let bare = span.get(5);
            // Inside a word or a web address (`https://…`): no path of this PC.
            if bare.is_some_and(|m| line[..m.start()].chars().next_back().is_some_and(char::is_alphanumeric)) {
                continue;
            }
            let Some(raw) = (2..=5).find_map(|at| span.get(at)) else { continue };
            let text = raw.as_str().trim().trim_matches('"');
            let text = if bare.is_some() { text.trim_end_matches(['.', ',', ';', ':', '!']) } else { text };
            let text = match text.strip_prefix("file:///").map(unquote) {
                Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest,
                Some(rest) => format!("/{rest}"),
                None if text.contains("://") => continue,
                None => text.to_string(),
            };
            let again = span.get(1).is_some_and(|mark| mark.as_str() == "!");
            match found.iter_mut().find(|known| known.text == text) {
                Some(known) => known.again |= again,
                None if !text.is_empty() => found.push(Named { text, again }),
                None => {}
            }
        }
    }
    found
}

/// `text` as a place on this PC that is `right`, tried in `roots` when it is no full path.
/// Never a network address: only looking at one sends the person's login there.
#[allow(clippy::disallowed_methods)] // run by spawn_blocking
fn find(text: &str, roots: &[PathBuf], right: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let tries = |text: String| -> Vec<PathBuf> {
        if text.starts_with("//") || text.starts_with("\\\\") || text.starts_with("/\\") || text.starts_with("\\/") {
            return Vec::new();
        }
        match text.strip_prefix("~/") {
            Some(rest) => vec![home().join(rest)],
            None if Path::new(&text).is_absolute() => vec![PathBuf::from(text)],
            None => roots.iter().map(|root| root.join(&text)).collect(),
        }
    };
    [text.to_string(), unquote(text)].into_iter().flat_map(tries).find(|path| right(path))
}

fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default()
}

/// Keep what `spans` name for this chat; the kept names to show although the chat had them.
#[allow(clippy::disallowed_methods)] // run by spawn_blocking
fn keep(conv: &str, spans: &[Named], roots: &[PathBuf], mate: &dyn Fn(&str) -> bool) -> Vec<String> {
    // "`film.mp4` in your `Videos/Island Media Kit` folder": the folders it names count too.
    let mut places = roots.to_vec();
    places.extend(spans.iter().filter(|s| !s.is_media() && !s.is_bare()).filter_map(|s| find(&s.text, roots, Path::is_dir)));
    let small = |path: &Path| std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= MAX_BYTES);
    let mut again = Vec::new();
    for span in spans.iter().filter(|s| s.is_media()).take(MOST) {
        let name = match find(&span.text, &places, small) {
            Some(path) => note_media_file(&path, conv, "reply", "").filter(|row| row["ok"] == true).and_then(|row| row["name"].as_str().map(str::to_string)),
            None if span.is_bare() => of_team(conv, &span.text, mate),
            None => None,
        };
        again.extend(name.filter(|_| span.again));
    }
    again
}

/// The file called `title` this chat has, or a copy of the one an agent of its team made.
fn of_team(conv: &str, title: &str, mate: &dyn Fn(&str) -> bool) -> Option<String> {
    let kept = kept_as(title);
    if let Some((_, name)) = kept.iter().find(|(chat, _)| chat == conv) {
        return Some(name.clone());
    }
    let (_, name) = kept.iter().find(|(chat, _)| !chat.is_empty() && mate(chat))?;
    let made = attachment_of(name).and_then(|att| att["source"].as_str().map(PathBuf::from)).filter(|path| path.is_file());
    let path = made.or_else(|| resolve(name).ok())?;
    note_media_file(&path, conv, "reply", "")?["name"].as_str().map(str::to_string)
}

fn shown(conv: &str, since: f64, again: &[String]) -> Vec<Value> {
    let mut all = turn_attachments(conv, since);
    for name in again {
        if !all.iter().any(|att| att["generated"] == *name) {
            all.extend(attachment_of(name));
        }
    }
    all
}

/// The attachments of the reply that says `said`, in the chat `conv`, whose turn began at `since`.
pub async fn of_turn(api: &Api, conv: &str, since: f64, said: &str) -> Vec<Value> {
    if conv.is_empty() {
        return Vec::new();
    }
    let spans = named(said);
    let media = spans.iter().any(Named::is_media);
    let mut roots = Vec::new();
    if media {
        let project = crate::api::port_more::project_root(api).await;
        roots.extend(Some(project.trim()).filter(|root| !root.is_empty()).map(PathBuf::from));
        roots.extend(crate::sandbox::paths::sandbox_dir(conv, false).ok().map(|dir| dir.join("work")));
        roots.push(home());
    }
    let team = if spans.iter().any(|s| s.is_media() && s.is_bare()) { Some(Kv::open().await) } else { None };
    let conv = conv.to_string();
    let work = move || {
        let mate = |chat: &str| team.as_ref().is_some_and(|kv| starter_root(kv, chat) == conv);
        let again = if media { keep(&conv, &spans, &roots, &mate) } else { Vec::new() };
        shown(&conv, since, &again)
    };
    tokio::task::spawn_blocking(work).await.unwrap_or_default()
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // temp files of the test's own
mod tests {
    use super::*;
    use serde_json::json;

    fn found(said: &str) -> Vec<(String, bool)> {
        named(said).into_iter().filter(Named::is_media).map(|n| (n.text, n.again)).collect()
    }

    #[test]
    fn the_files_a_reply_names_are_read_from_its_words() {
        let one = |text: &str| vec![(text.to_string(), false)];
        assert_eq!(found("Here: [the film](<file:///C:/Users/me/My Videos/film.mp4>)."), one("C:/Users/me/My Videos/film.mp4"));
        assert_eq!(found("[film](file:///C:/a%20b/film%20(2).mp4)"), one("C:/a b/film (2).mp4"));
        assert_eq!(found("It is `out/song.mp3`, done."), one("out/song.mp3"));
        assert_eq!(found("Saved to C:\\work\\cat.png."), one("C:\\work\\cat.png"));
        assert_eq!(found("Saved to /home/me/cat.png, good"), one("/home/me/cat.png"));
        assert_eq!(found("![again](/home/me/cat.png)"), vec![("/home/me/cat.png".into(), true)]);
        assert_eq!(found("`scene.motion.html` and `report.html` and `main.rs`"), one("scene.motion.html"));
        // A web address, a command's files and a name inside a word are none.
        for none in ["https://x.dev/a/film.mp4", "[x](https://x.dev/film.mp4)", "```\nffmpeg -i /a/in.mp4 /a/out.mp4\n```", "and/or.png"] {
            assert_eq!(found(none), vec![], "{none}");
        }
    }

    #[test]
    fn a_network_address_is_never_looked_at() {
        let looked = std::cell::RefCell::new(Vec::new());
        for text in ["//evil/share/a.mp4", "\\\\evil\\share\\a.mp4", "%5C%5Cevil%5Cshare%5Ca.mp4"] {
            find(text, &[], |path| {
                looked.borrow_mut().push(path.to_path_buf());
                false
            });
        }
        assert_eq!(looked.into_inner(), Vec::<PathBuf>::new());
    }

    /// A folder and a chat no other test uses.
    fn place(what: &str) -> (PathBuf, String) {
        let id = format!("{what}-{}", crate::api::uuid4());
        let dir = std::env::temp_dir().join(format!("ducky-reply-{id}"));
        std::fs::create_dir_all(dir.join("out")).unwrap();
        (dir, id)
    }

    fn reply(conv: &str, since: f64, said: &str, roots: &[PathBuf], mate: &dyn Fn(&str) -> bool) -> Vec<String> {
        let again = keep(conv, &named(said), roots, mate);
        shown(conv, since, &again).iter().map(|att| att["title"].as_str().unwrap_or_default().to_string()).collect()
    }

    #[test]
    fn a_named_file_shows_once_per_chat_and_again_only_when_written_as_a_picture() {
        let (dir, conv) = place("once");
        let film = dir.join("out").join("My film.mp4");
        std::fs::write(&film, format!("film {conv}")).unwrap();
        let path = film.to_string_lossy().into_owned();
        let nobody = |_: &str| false;
        let started = crate::store::now() - 1.0;
        assert_eq!(reply(&conv, started, &format!("Done: `{path}`, see [it](<{path}>)."), &[], &nobody), ["My film.mp4"]);
        let later = crate::store::now() + 1.0;
        assert_eq!(reply(&conv, later, &format!("As I said, `{path}`."), &[], &nobody), Vec::<String>::new(), "it had it");
        assert_eq!(reply(&conv, later, &format!("![film](<{path}>)"), &[], &nobody), ["My film.mp4"]);
        assert_eq!(reply(&conv, later, "![film](<My film.mp4>)", &[], &nobody), ["My film.mp4"], "by its name");
        assert_eq!(reply(&conv, started, "`gone.mp4` is not there", &[], &nobody), ["My film.mp4"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_name_is_looked_for_in_the_project_and_the_folder_the_reply_names() {
        let (dir, conv) = place("where");
        std::fs::write(dir.join("out").join("song.mp3"), format!("song {conv}")).unwrap();
        std::fs::write(dir.join("out").join("cat.png"), format!("cat {conv}")).unwrap();
        let nobody = |_: &str| false;
        let roots = [dir.clone()];
        assert_eq!(reply(&conv, 0.0, "`out/song.mp3`", &roots, &nobody), ["song.mp3"]);
        assert_eq!(reply(&conv, 0.0, &format!("`cat.png` in `{}`", dir.join("out").display()), &[], &nobody), ["song.mp3", "cat.png"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn what_a_team_member_made_shows_in_the_leads_reply_and_a_strangers_does_not() {
        let (dir, lead) = place("lead");
        let (member, stranger) = (format!("{lead}-m"), format!("{lead}-x"));
        let title = format!("{lead}.mp4");
        std::fs::write(dir.join(&title), &lead).unwrap();
        note_media_file(&dir.join(&title), &stranger, "test", "").unwrap();
        let mate = |chat: &str| chat == member;
        let said = format!("The film is ready: `{title}`");
        assert_eq!(reply(&lead, 0.0, &said, &[], &mate), Vec::<String>::new());
        note_media_file(&dir.join(&title), &member, "test", "").unwrap();
        assert_eq!(reply(&lead, 0.0, &said, &[], &mate), [title]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_message_says_its_text_and_what_it_said_between_its_calls() {
        let blocks = [json!({"type": "text", "text": "`a.mp4`"}), json!({"type": "tool_call", "name": "x"}), json!({"type": "thinking", "text": "`b.mp4`"})];
        assert_eq!(words("Done.", &blocks), "`a.mp4`\n\nDone.");
    }
}
