//! Commits made in a sandbox carry the person's name.
//!
//! Only the name and the email go in, as Git's own variables: no key, no signing agent, no
//! other setting. So nothing in a sandbox can sign, and a repo that demands signatures would
//! refuse every commit there: inside they are made unsigned, and the answer says how to sign
//! them in the project.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{json, Map, Value};

use super::gitops::{self, git};
use super::panel::refusal;
use super::{paths, platform_notice, run_files};
use crate::api::Api;

type Fields = Map<String, Value>;

const GIT_S: u64 = 30;
/// What `git -c` hands to the gits it starts. Not a second `GIT_CONFIG_KEY_1`: the walls take
/// that name for a secret and drop it, and git then stops at its missing key.
const UNSIGNED: (&str, &str) = ("GIT_CONFIG_PARAMETERS", "'commit.gpgsign=false' 'tag.gpgsign=false'");

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    answer(args.get("chat_id").and_then(Value::as_str).unwrap_or_default()).await
}

/// An agent's call; `who` says which chat asks.
pub async fn agent(_args: Value, who: Value) -> Value {
    answer(who["conv_id"].as_str().unwrap_or_default()).await
}

async fn answer(chat: &str) -> Value {
    if let Some(later) = platform_notice::later_here("git_identity") {
        return later;
    }
    if let Err(why) = paths::valid_conv(chat) {
        return refusal("invalid", why, None);
    }
    let who = identity_for(chat).await;
    json!({"ok": true, "name": who.name, "email": who.email, "asks_for_signatures": who.signs})
}

#[derive(Debug, Default, PartialEq)]
struct Identity {
    name: String,
    email: String,
    /// The repo, or the PC for every repo, demands signed commits.
    signs: bool,
}

/// The variables a run, a launch and a terminal of this chat get for Git.
pub async fn for_run(chat: &str) -> Vec<(String, String)> {
    variables(&identity_for(chat).await)
}

/// The identity of the repo this chat's newest worktree comes from, else the PC's.
// ponytail: one identity per run; worktrees of two repos with different emails both commit
// with the newest one's.
async fn identity_for(chat: &str) -> Identity {
    let chat = chat.to_string();
    let repo = tokio::task::spawn_blocking(move || {
        let trees = gitops::checked_worktrees(&paths::sandbox_dir(&chat, false).ok()?);
        Some(trees.last()?.git_dir.parent()?.to_path_buf())
    })
    .await
    .ok()
    .flatten();
    identity_in(&repo.unwrap_or_else(crate::app_data_dir)).await
}

/// Read by the person's own git in the person's own folder, so includes and per-folder
/// settings count. No git or no setting: nothing, and git in the sandbox asks who it is.
async fn identity_in(folder: &Path) -> Identity {
    parse(&git(&["config", "-z", "--get-regexp", r"^(user\.(name|email)|commit\.gpgsign)$"], folder, GIT_S).await.unwrap_or_default())
}

/// `git config -z`: `key`, a line break, the value, a zero byte. The last one counts.
fn parse(out: &str) -> Identity {
    let mut who = Identity::default();
    for entry in out.split('\0') {
        match entry.split_once('\n') {
            Some(("user.name", name)) => who.name = name.trim().to_string(),
            Some(("user.email", email)) => who.email = email.trim().to_string(),
            Some(("commit.gpgsign", on)) => who.signs = !matches!(on.trim().to_ascii_lowercase().as_str(), "false" | "no" | "off" | "0" | ""),
            // A key without a value is on.
            None if entry == "commit.gpgsign" => who.signs = true,
            _ => {}
        }
    }
    who
}

fn variables(who: &Identity) -> Vec<(String, String)> {
    let named = [("GIT_AUTHOR_NAME", &who.name), ("GIT_COMMITTER_NAME", &who.name), ("GIT_AUTHOR_EMAIL", &who.email), ("GIT_COMMITTER_EMAIL", &who.email)];
    let named = named.into_iter().filter(|(_, value)| !value.is_empty()).map(|(key, value)| (key.to_string(), value.clone()));
    named.chain([(UNSIGNED.0.to_string(), UNSIGNED.1.to_string())]).collect()
}

/// For the end of a run's answer: new commits a repo wants signed, and the line that signs
/// them. Said once for each newest commit.
pub async fn hint(chat: &str) -> Option<String> {
    static SAID: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    for tree in run_files::trees(chat).await {
        let Some(text) = unsigned(&tree).await else { continue };
        if SAID.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(format!("{chat}\n{}", tree.head)) {
            return Some(text);
        }
    }
    None
}

/// A worktree's commits that are neither in the project's own branch nor on a remote, when the
/// repo demands signatures.
async fn unsigned(tree: &run_files::Tree) -> Option<String> {
    if tree.head == tree.base || !identity_in(&tree.repo).await.signs {
        return None;
    }
    let new = git(&["rev-list", "--count", &tree.head, "--not", "HEAD", "--remotes"], &tree.repo, GIT_S).await.ok()?;
    // Copies the new commits onto the project's branch, each signed with the person's key.
    (new != "0").then(|| format!("Committed unsigned: this repo asks for signatures. Sign in the project with `git cherry-pick -S HEAD..{}`.", tree.head))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::sandbox::gitops::tests::{record_rows, repo_with_worktree, run_git};
    use std::path::PathBuf;

    struct Case {
        base: PathBuf,
        repo: PathBuf,
        sandbox: PathBuf,
        tree: PathBuf,
    }

    impl Case {
        fn new(settings: &[(&str, &str)]) -> Self {
            let base = std::env::temp_dir().join(format!("ducky-who-{}", crate::api::uuid4()));
            let (repo, sandbox, tree) = repo_with_worktree(&base);
            record_rows(&sandbox, &[(&repo, &tree)]);
            for (key, value) in settings {
                run_git(&["config", key, value], &repo);
            }
            Case { base, repo, sandbox, tree }
        }

        /// A commit as a program in the sandbox makes it: an empty home, none of the PC's settings.
        async fn commit(&self) -> std::process::Output {
            let mut command = std::process::Command::new("git");
            command.args(["commit", "-q", "--allow-empty", "-m", "work"]).current_dir(&self.tree);
            command.env("HOME", &self.sandbox).env("USERPROFILE", &self.sandbox).env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", self.sandbox.join("none"));
            command.envs(variables(&identity_in(&self.repo).await)).output().unwrap()
        }
    }

    impl Drop for Case {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    const PERSON: [(&str, &str); 2] = [("user.name", "Ada L"), ("user.email", "ada@example.invalid")];

    #[tokio::test]
    async fn a_commit_has_the_persons_name() {
        let case = Case::new(&PERSON);
        let out = case.commit().await;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(run_git(&["log", "-1", "--format=%an <%ae> %cn <%ce>"], &case.tree).trim(), "Ada L <ada@example.invalid> Ada L <ada@example.invalid>");
    }

    #[tokio::test]
    async fn a_repo_that_demands_signing_still_commits() {
        // The program that would sign doesn't exist, as inside the walls.
        let case = Case::new(&[PERSON[0], PERSON[1], ("commit.gpgsign", "true"), ("gpg.program", "no-such-signer")]);
        let out = case.commit().await;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let trees = run_files::trees_in(case.sandbox.clone()).await;
        let head = run_git(&["rev-parse", "HEAD"], &case.tree).trim().to_string();
        let said = unsigned(&trees[0]).await.unwrap();
        assert!(said.starts_with("Committed unsigned: this repo asks for signatures.") && said.contains(&format!("git cherry-pick -S HEAD..{head}")), "{said}");
        // In the project's branch: nothing left to say.
        run_git(&["merge", "-q", "--ff-only", &head], &case.repo);
        assert_eq!(unsigned(&trees[0]).await, None);
    }

    #[tokio::test]
    async fn no_other_git_setting_goes_in() {
        let case = Case::new(&[PERSON[0], PERSON[1], ("user.signingkey", "SECRETKEY"), ("credential.helper", "store"), ("http.extraheader", "Authorization: x"), ("core.sshcommand", "ssh -i key")]);
        let vars = variables(&identity_in(&case.repo).await);
        let names: Vec<&str> = vars.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME", "GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL", "GIT_CONFIG_PARAMETERS"]);
        assert!(vars.iter().all(|(_, value)| ["Ada L", "ada@example.invalid", UNSIGNED.1].contains(&value.as_str())), "{vars:?}");
        assert!(names.iter().all(|name| !crate::sandbox::walls::environment::secret_name(name)), "the walls hand each one on");
    }

    #[test]
    fn a_missing_name_sets_no_empty_one() {
        assert_eq!(variables(&parse("")).len(), 1, "git's own 'Please tell me who you are' stays");
        assert_eq!(parse("user.name\nA\0user.name\nB\0commit.gpgsign"), Identity { name: "B".into(), email: String::new(), signs: true });
        assert!(!parse("commit.gpgsign\ntrue\0commit.gpgsign\nfalse\0").signs, "the repo's own setting comes last");
    }
}
