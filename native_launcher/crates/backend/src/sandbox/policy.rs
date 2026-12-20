//! What a sandbox never runs (`backend/sandbox/policy.py`).
//!
//! A sandbox is a tidy workspace, not a jail: the commands that change the whole PC,
//! outlive the sandbox or ship something are refused outright, whatever the chat allowed.
//! The Allow card (`ask_to_run`) is asked in the agent's own chat, before the call gets here.

use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};

/// The lazy DFA's cache per regex and per thread using it. The regex crate's default is
/// 2 MiB, and each new command line adds states until it is reached: a long-running backend
/// grew for hours. A full cache is cleared and reused (matching stays right, only slower).
const SMALL_DFA_CACHE: usize = 64 * 1024;

/// A regex for short inputs (one command line, an id, a tag) whose match cache stays small.
pub(crate) fn small_regex(pattern: &str) -> Regex {
    RegexBuilder::new(pattern).dfa_size_limit(SMALL_DFA_CACHE).build().expect("small regex")
}

static REFUSED: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    let rule = |pattern: &str, why: &'static str| (small_regex(&format!("(?i){pattern}")), why);
    vec![
        rule(r"\b(runas|sudo|gsudo)\b|-Verb\s+RunAs", "Admin rights are never used in a sandbox."),
        rule(
            r"\bmsiexec\b|\bwinget\b|\bchoco(latey)?\b|\.msi\b|\bAdd-AppxPackage\b",
            "System installers change the whole PC. Install portably instead: sandbox_setup, pip or npm inside the sandbox, or a zip into its work folder.",
        ),
        rule(r"\breg(\.exe)?\s+(add|delete|import|copy)\b|\bNew-ItemProperty\b.*HK|\bSet-ItemProperty\b.*HK", "Registry changes outlive the sandbox."),
        rule(r"\bsetx\b|SetEnvironmentVariable", "PATH and environment changes outlive the sandbox (it already has its own environment)."),
        rule(r"\bschtasks\b|Register-ScheduledTask|\bNew-Service\b|\bsc(\.exe)?\s+(create|config)\b", "Scheduled tasks and services outlive the sandbox."),
        rule(r"Set-ExecutionPolicy|\bbcdedit\b|\bdiskpart\b|\bformat\s+[a-z]:|\bshutdown\b|\bRestart-Computer\b", "System settings are never changed from a sandbox."),
        rule(
            concat!(
                r"publish_app\.py|\brelease\.py\b[^\n]*--publish|\brelease\.sh\b|\bdeploy\.sh\b|deploy[/\\]prod",
                r"|\bnpm\s+publish\b|\bgh\s+release\b|\btwine\s+upload\b|\bcargo\s+publish\b",
                r"|\bfly(ctl)?\s+deploy\b|\bvercel\b[^\n]*--prod|marketplace_upload|uds_app_release",
            ),
            "A sandbox ends at commit and push: releasing, publishing and deploying are the owner's.",
        ),
        rule(r"\bgit\s+push\b", PUSH),
        // Only where a program stands (start, or after ; && || | ( or a line break, past
        // NAME=value words): `cat docker-compose.yml` and `npm i dockerode` still run.
        rule(
            concat!(
                r#"(?:^|[;&|(\n])\s*(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*["']?"#,
                r#"(?:docker-compose|docker|podman|nerdctl|kubectl|helm|kind|minikube)(?:\.exe)?["']?(?:\s|$|[;&|)])"#,
            ),
            CONTAINERS,
        ),
    ]
});

pub const CONTAINERS: &str =
    "Ducky runs containers for you, walled: sandbox_run(image=…), sandbox_image_build, sandbox_stack_up, sandbox_kube_apply or sandbox_k8s.";

pub const PUSH: &str =
    "Push from the project: run git push origin <commit>:<branch> in the project folder. A worktree's commits are already in the project's repo.";

pub const LOGIN_HINT: &str = "Logins are not available inside the walls: fetch and push from the project.";

static LOGIN_FAILURE: LazyLock<Regex> =
    LazyLock::new(|| small_regex(r"(?i)could not read Username|Authentication failed|Permission denied \(publickey\)"));

/// Why `command` never runs in a sandbox, or ''.
pub fn refusal(command: &str) -> &'static str {
    REFUSED.iter().find(|(pattern, _)| pattern.is_match(command)).map_or("", |(_, why)| why)
}

/// [`LOGIN_HINT`] when a walled git's `output` failed on a login, else ''.
pub fn login_hint(output: &str) -> &'static str {
    if LOGIN_FAILURE.is_match(output) {
        LOGIN_HINT
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use super::{login_hint, refusal, LOGIN_HINT};

    /// Thousands of different command lines overflow the small match cache many times over:
    /// every answer stays the one a fresh regex gives.
    #[test]
    fn a_full_match_cache_still_answers_right() {
        for n in 0..4000 {
            let noise = format!("echo {n} {} && ls dir{n}/sub{} | wc -l", "x".repeat(n % 97), n * 7919);
            assert_eq!(refusal(&noise), "", "{noise} refused");
            assert_eq!(refusal(&format!("{noise}; docker ps")), super::CONTAINERS);
            assert_eq!(refusal(&format!("{noise} && git push origin main")), super::PUSH);
            assert!(!refusal(&format!("{noise} && winget install z{n}")).is_empty());
        }
        assert_eq!(login_hint("fatal: Authentication failed for x"), LOGIN_HINT);
        assert_eq!(login_hint("Everything up-to-date"), "");
    }

    // test_sandbox.py: test_system_changes_releases_and_pushes_are_refused
    #[test]
    fn system_changes_releases_and_pushes_are_refused() {
        for command in [
            "runas /user:admin cmd",
            "winget install git",
            "msiexec /i x.msi",
            "reg add HKLM\\Software\\X",
            "setx PATH c:\\x",
            "schtasks /create /tn x",
            "py release/publish_app.py --phase upload",
            "bash deploy/prod/deploy.sh",
            "npm publish",
            "gh release create v1",
            "git push origin main",
            "python scripts/release.py --publish",
        ] {
            assert!(!refusal(command).is_empty(), "{command} ran");
        }
    }

    // test_sandbox.py: test_ordinary_work_is_allowed
    #[test]
    fn ordinary_work_is_allowed() {
        for command in ["npm ci", "python -m http.server 8000", "git clone https://x/y.git", "uv pip install requests", "git commit -m test"] {
            assert_eq!(refusal(command), "", "{command} refused");
        }
    }

    #[test]
    fn container_tools_are_refused_with_the_tool_to_use() {
        for command in [
            "docker run alpine",
            "docker compose up",
            "docker-compose up",
            "podman ps",
            "kubectl get pods",
            "helm install x",
            "kind create cluster",
            "cd x && docker build .",
            "DOCKER_HOST=x docker ps",
            "docker.exe ps",
            "\"docker\" \"ps\"",
            "(minikube start)",
            "echo x | nerdctl ps",
        ] {
            assert_eq!(refusal(command), super::CONTAINERS, "{command}");
        }
    }

    #[test]
    fn words_that_only_mention_docker_are_allowed() {
        for command in ["echo docker", "cat docker-compose.yml", "npm i dockerode", "./docker-like-tool", "git commit -m \"add kubectl docs\"", "docker-like-tool"] {
            assert_eq!(refusal(command), "", "{command} refused");
        }
    }

    #[test]
    fn a_push_names_the_command_to_run_in_the_project() {
        assert_eq!(
            refusal("git push"),
            "Push from the project: run git push origin <commit>:<branch> in the project folder. A worktree's commits are already in the project's repo."
        );
        assert_eq!(refusal("GIT  PUSH --force"), refusal("git push"));
    }

    #[test]
    fn a_login_failure_inside_the_walls_gets_the_hint() {
        for output in [
            "fatal: could not read Username for 'https://github.com': No such device or address",
            "remote: Invalid username or password.\nfatal: Authentication failed for 'https://x/y.git/'",
            "git@github.com: Permission denied (publickey).",
        ] {
            assert_eq!(super::login_hint(output), super::LOGIN_HINT, "{output}");
        }
        assert_eq!(super::login_hint("Everything up-to-date"), "");
    }
}
