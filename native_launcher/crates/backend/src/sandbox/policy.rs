//! What a sandbox never runs (`backend/sandbox/policy.py`).
//!
//! A sandbox is a tidy workspace, not a jail: the commands that change the whole PC,
//! outlive the sandbox or ship something are refused outright, whatever the chat allowed.
//! The Allow card (`ask_to_run`) is asked in the agent's own chat, before the call gets here.

use std::sync::LazyLock;

use regex::Regex;

static REFUSED: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    let rule = |pattern: &str, why: &'static str| (Regex::new(&format!("(?i){pattern}")).expect("sandbox refusal"), why);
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
        rule(r"\bgit\s+push\b", "Push from the project (its git), never from a sandbox copy."),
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

/// Why `command` never runs in a sandbox, or ''.
pub fn refusal(command: &str) -> &'static str {
    REFUSED.iter().find(|(pattern, _)| pattern.is_match(command)).map_or("", |(_, why)| why)
}

#[cfg(test)]
mod tests {
    use super::refusal;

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
    fn a_push_gets_the_same_message() {
        assert_eq!(refusal("git push"), "Push from the project (its git), never from a sandbox copy.");
        assert_eq!(refusal("GIT  PUSH --force"), refusal("git push"));
    }
}
