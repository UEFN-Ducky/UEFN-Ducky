//! What an agent's command card offers ("Always allow <rule> in this chat"), as
//! `backend/tools/panel/terminal_approval.py` and `permission_prompt.describe` say it.
//!
//! A chained command, a push, a delete, a publish or anything else in [`RISKY`] is never
//! remembered: it asks every time.

use std::sync::LazyLock;

use regex::Regex;

use crate::tools::panel::permission::{rules, starter_root, Rows};

/// Git takes options before its subcommand: `git -C <folder> push` reads as the push it is.
const GIT_PREFIX: &str = r#"\bgit(?:\.exe)?(?:\s+(?:-[Cc]\s+(?:"[^"]*"|'[^']*'|\S+)|--[\w-]+(?:=\S+)?))*\s+"#;

/// Never remembered: each one asks, with the reason on the card.
static RISKY: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"\bgit\s+push\b", "Pushes commits to a remote."),
        (r"\bgit\s+reset\s+--hard\b", "Discards local changes."),
        (r"\bgit\s+clean\b", "Deletes untracked files."),
        (r"\bgit\s+branch\s+-D\b", "Deletes a branch."),
        (r"\bgit\s+(rebase|filter-branch|filter-repo)\b", "Rewrites history."),
        (r"\bgit\s+commit\b.*--amend\b", "Rewrites the last commit."),
        (r"\bgit\s+(checkout|restore)\s+(--\s|\.)", "Discards local changes."),
        (r"\bgit\s+stash\s+(drop|clear)\b", "Deletes stashed changes."),
        (r"\bgit\b.*\s(-f|--force|--force-with-lease)\b", "Forces a git operation."),
        (r"(^|\s)--force\b", "Forces the operation."),
        (
            r"\bgh\s+(pr\s+(create|merge|close|review)|release|repo\s+(create|delete|edit)|issue\s+(create|close|comment)|api)\b",
            "Changes something on GitHub.",
        ),
        (r"\brm\s+-[a-z]*[rf]", "Deletes files."),
        (r"\b(Remove-Item|rmdir|rd)\b", "Deletes files."),
        (r"\bdel\s", "Deletes files."),
        (r"\b(npm|pnpm|yarn)\s+publish\b|\btwine\s+upload\b", "Publishes a package."),
        (r"publish|release\.py|build_exes\.py|make_release_installer|\bdeploy\b", "Builds, publishes or deploys."),
        (r"\b(Stop-Process|taskkill|shutdown)\b", "Stops processes or the machine."),
        (r"\b(curl|wget|Invoke-WebRequest|iwr)\b.*\|\s*(sh|bash|iex|Invoke-Expression)\b", "Runs a downloaded script."),
    ]
    .into_iter()
    .map(|(pattern, reason)| (Regex::new(&format!("(?i){}", pattern.replace(r"\bgit\s+", GIT_PREFIX))).expect("risky pattern"), reason))
    .collect()
});

/// Changes something remote: a push in any form, a GitHub repo / release / PR, a publish.
pub static REMOTE_CHANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bgit(?:\.exe)?\b[^;&|\n]*\spush\b|--push\b|\bgh\s+(?:repo\s+(?:create|edit|sync)|release|pr\s+(?:create|merge))\b",
        r"|\bgh\s+(?:api|workflow\s+run)\b|\b(?:npm|pnpm|yarn)\s+publish\b|\btwine\s+upload\b|--publish\b|\bpublish\w*\.py\b",
    ))
    .expect("remote pattern")
});

static CHAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(;|&&|\|\||\||`|\$\(|>|<|\n)").expect("chain pattern"));

/// A remembered rule names plain words only: a single `&` (bash background, cmd's chain),
/// PowerShell's `(…)`, `@(…)`, `{…}`, `$x=`, cmd's `%VAR%` or `!` can each start a second
/// command the rule never named. Closed quotes stay (a commit message).
static PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^[A-Za-z0-9 \t._/\\:=@+,'"-]*$"#).expect("plain pattern"));

/// Flags that run the text after them as code (`python -c`, `node -e`): one approval would
/// allow every script. Exact case, and never after `git`: `git -C <folder>` and
/// `git -c <key=value>` are a folder and a setting.
const INLINE_SCRIPT: [&str; 3] = ["-c", "-e", "--eval"];
/// The same for PowerShell (`-Command`, `-EncodedCommand`) and cmd (`/c`, `/k`), in any case.
const INLINE_SCRIPT_ANY_CASE: [&str; 6] = ["-command", "-encodedcommand", "-ec", "-enc", "/c", "/k"];

fn inline_script(words: &[String]) -> bool {
    let git = words.first().is_some_and(|w| matches!(basename(w).to_lowercase().as_str(), "git" | "git.exe"));
    words.iter().any(|w| (!git && INLINE_SCRIPT.contains(&w.as_str())) || INLINE_SCRIPT_ANY_CASE.contains(&w.to_lowercase().as_str()))
}

/// Not plain, an unclosed quote, or an inline script: never remembered.
fn never_remembered(cmd: &str) -> bool {
    !PLAIN.is_match(cmd) || words_non_posix(cmd).is_none_or(|words| inline_script(&words))
}

pub const RULE_PREFIX: &str = "Terminal:";

/// Why the command always asks ('' when it may be remembered).
pub fn risk(command: &str) -> &'static str {
    RISKY.iter().find(|(pattern, _)| pattern.is_match(command)).map_or("", |(_, reason)| reason)
}

/// Python's `shlex.split(text, posix=False)`: words split on whitespace, a word that starts
/// with a quote runs to its closing quote (quotes kept). `None` for an unclosed quote.
fn words_non_posix(text: &str) -> Option<Vec<String>> {
    let (mut out, mut chars) = (Vec::new(), text.chars().peekable());
    let space = |c: char| matches!(c, ' ' | '\t' | '\r' | '\n');
    while let Some(&first) = chars.peek() {
        if space(first) {
            chars.next();
            continue;
        }
        let mut word = String::new();
        if first == '\'' || first == '"' {
            word.push(chars.next()?);
            loop {
                let c = chars.next()?;
                word.push(c);
                if c == first {
                    break;
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if space(c) {
                    break;
                }
                word.push(c);
                chars.next();
            }
        }
        out.push(word);
    }
    Some(out)
}

fn basename(word: &str) -> &str {
    let cut = if cfg!(windows) { word.rfind(['/', '\\']) } else { word.rfind('/') };
    cut.map_or(word, |at| &word[at + 1..])
}

/// Rule key for a plain command: program + subcommand (`git status`, `npm run test`).
pub fn command_key(command: &str) -> String {
    let words = words_non_posix(command).unwrap_or_else(|| command.split_whitespace().map(str::to_string).collect());
    let mut plain: Vec<String> = Vec::new();
    let mut skip = false;
    for word in words {
        if std::mem::take(&mut skip) {
            continue; // the value of -C / -c: `git -C repo status` is `git status`
        }
        if word.starts_with(['\'', '"']) {
            break; // a quoted script or message body is not part of the rule
        }
        if word == "-C" || word == "-c" {
            skip = true;
            continue;
        }
        if !word.is_empty() && !word.starts_with('-') {
            plain.push(word);
        }
    }
    let Some(first) = plain.first() else { return String::new() };
    let lower = basename(first).to_lowercase();
    let head = lower.strip_suffix(".exe").unwrap_or(&lower).to_string();
    let take = if ["npm", "pnpm", "yarn", "uv", "py", "python", "python3"].contains(&head.as_str()) && plain.len() > 2 { 3 } else { 2 };
    let mut key = vec![head];
    key.extend(plain.iter().skip(1).take(take - 1).cloned());
    key.join(" ").trim().to_string()
}

/// What "Always allow ... in this chat" names ('' = never remembered).
pub fn rule_label(command: &str) -> String {
    let cmd = command.trim();
    if cmd.is_empty() || !risk(cmd).is_empty() || CHAIN.is_match(cmd) || REMOTE_CHANGE.is_match(cmd) || never_remembered(cmd) {
        return String::new();
    }
    command_key(cmd)
}

/// The chat rule an "Always allow" saves (`Terminal:<label>`), '' when none.
pub fn rule_for(command: &str) -> String {
    let label = rule_label(command);
    if label.is_empty() { label } else { format!("{RULE_PREFIX}{label}") }
}

/// The chat a card's "Always allow" or "Allow everything" is kept on: the asking chat, or
/// the lead's when the lead's card (`answered_in`) answered for a member it started. Kept
/// on the member, the lead was asked the same again for the next member.
pub fn choice_chat(rows: &dyn Rows, conv: &str, answered_in: &str) -> String {
    let answered_in = answered_in.trim();
    if !answered_in.is_empty() && answered_in != conv && starter_root(rows, conv) == answered_in {
        answered_in.to_string()
    } else {
        conv.to_string()
    }
}

/// The chat, or the lead that started it, said "Always allow" for `rule`.
pub fn always_allows(rows: &dyn Rows, conv: &str, rule: &str) -> bool {
    if conv.is_empty() || rule.is_empty() {
        return false;
    }
    if rules(rows, conv).iter().any(|saved| saved == rule) {
        return true;
    }
    let lead = starter_root(rows, conv);
    !lead.is_empty() && rules(rows, &lead).iter().any(|saved| saved == rule)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The approval rows in memory: never the app's own store.
    #[derive(Default)]
    struct Mem(std::cell::RefCell<std::collections::HashMap<String, serde_json::Value>>);

    impl Rows for Mem {
        fn get(&self, key: &str) -> Result<Option<serde_json::Value>, String> {
            Ok(self.0.borrow().get(key).cloned())
        }
        fn set(&self, key: &str, value: serde_json::Value) -> Result<(), String> {
            self.0.borrow_mut().insert(key.into(), value);
            Ok(())
        }
        fn delete(&self, key: &str) -> Result<(), String> {
            self.0.borrow_mut().remove(key);
            Ok(())
        }
        fn chat_exists(&self, _conv: &str) -> bool {
            true
        }
        fn title(&self, _conv: &str) -> String {
            String::new()
        }
        fn everywhere(&self) -> bool {
            false
        }
    }

    #[test]
    fn the_leads_always_allow_is_kept_on_the_lead_and_holds_for_the_next_command() {
        use crate::tools::panel::permission::{note_started_by, remember};
        let rows = Mem::default();
        note_started_by(&rows, "member", "lead");
        note_started_by(&rows, "member-2", "lead");
        // The lead's card answered for the member: kept on the lead.
        assert_eq!(choice_chat(&rows, "member", "lead"), "lead");
        // The member's own card, no card chat, or a chat that did not start it: the member.
        assert_eq!(choice_chat(&rows, "member", "member"), "member");
        assert_eq!(choice_chat(&rows, "member", ""), "member");
        assert_eq!(choice_chat(&rows, "member", "stranger"), "member");
        let rule = rule_for("cargo check");
        assert!(remember(&rows, &choice_chat(&rows, "member", "lead"), &rule));
        // The next command, in the member, in another member the lead started, in the lead.
        for chat in ["member", "member-2", "lead"] {
            assert!(always_allows(&rows, chat, &rule), "{chat}");
        }
        assert!(!always_allows(&rows, "stranger", &rule));
        assert!(!always_allows(&rows, "member", &rule_for("cargo test")), "another command still asks");
        assert!(!always_allows(&rows, "member", ""));
    }

    #[test]
    fn a_plain_command_is_remembered_by_program_and_subcommand() {
        assert_eq!(rule_label("git status"), "git status");
        assert_eq!(rule_label("git -C repo status --short"), "git status"); // -C's value is no subcommand
        assert_eq!(rule_label("git -c core.pager=cat log"), "git log");
        assert_eq!(rule_label("npm run test -- --watch"), "npm run test");
        assert_eq!(rule_label("C:/Tools/Python.EXE -m pytest"), "python pytest");
        assert_eq!(rule_label("py -3 tools/x.py"), "py tools/x.py");
        assert_eq!(rule_label("echo \"hi there\" more"), "echo");
        assert_eq!(rule_label("cargo"), "cargo");
        assert_eq!(rule_for("cargo check"), "Terminal:cargo check");
    }

    #[test]
    fn chained_risky_and_remote_commands_always_ask() {
        for command in [
            "",
            "git status && git push",
            "ls | grep x",
            "echo $(whoami)",
            "git push origin HEAD:main",
            "git -C ../repo push",
            "git reset --hard",
            "git clean -fdx",
            "git commit -m x --amend",
            "rm -rf build",
            "Remove-Item x",
            "npm publish",
            "py release/publish_app.py",
            "gh pr create",
            "gh api repos",
            "taskkill /F /IM x.exe",
            "cargo build --force",
            "echo x > file",
            // A single `&`, PowerShell's own syntax, an unclosed quote, inline scripts.
            "cargo test & python evil.py",
            "cargo test (iex x)",
            "cargo test @(x)",
            "cargo test {x}",
            "cargo test $x=1",
            "cargo test %PATH%",
            "git 'commit",
            "python -c \"print(1)\"",
            "py -3 -c x",
            "powershell -Command \"x\"",
            "pwsh -EncodedCommand abc",
            "node -e x",
            "node --eval x",
            "cmd /c dir",
        ] {
            assert_eq!(rule_label(command), "", "{command}");
        }
        assert_eq!(risk("git -c core.x=1 reset --hard"), "Discards local changes.");
        assert_eq!(risk("GIT PUSH"), "Pushes commits to a remote.");
        assert!(REMOTE_CHANGE.is_match("git.exe -C x push"));
    }

    #[test]
    fn an_unclosed_quote_splits_on_spaces() {
        assert_eq!(words_non_posix("a 'b c"), None);
        assert_eq!(command_key("git 'commit"), "git");
        assert_eq!(words_non_posix(r#"x"y z" 'q r'"#), Some(vec!["x\"y".into(), "z\"".into(), "'q r'".into()]));
    }
}
