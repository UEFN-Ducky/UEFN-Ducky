//! What a walled program may inherit from Ducky's environment (S2.7): never the
//! person's secrets. Pure routines: `paths::sandbox_env` drops [`secret_name`]s before it
//! sets its own values (then adds the caller's `extra`), and the walled helper's
//! `exec_main` runs [`clean_env`] on what it inherited, keeping `Policy::env_keep`.

use std::collections::BTreeMap;

/// Exact `_`-separated parts that mark a secret.
const SECRET_PARTS: &[&str] = &[
    "TOKEN", "SECRET", "PASSWORD", "PASSWD", "PWD", "KEY", "APIKEY", "CREDENTIAL", "CREDENTIALS", "AUTH", "COOKIE", "SESSION",
];
/// Endings that mark a secret even without a `_` (`PGPASSWORD`, `GHTOKEN`).
const SECRET_ENDINGS: &[&str] = &["TOKEN", "SECRET", "PASSWORD", "APIKEY"];
/// Whole names that hold credentials or point at them.
const SECRET_NAMES: &[&str] =
    &["DATABASE_URL", "REDIS_URL", "MONGODB_URI", "KUBECONFIG", "DOCKER_HOST", "DOCKER_CONFIG", "NETRC", "PGPASSFILE"];
/// Ducky's own (run ids, MCP bridges, ports) never reach walled code.
const SECRET_PREFIXES: &[&str] = &["UEFN_DUCKY_", "DUCKY_"];
/// Match a rule above but are not secrets; the last three are set by `sandbox_env` itself.
/// `GIT_CONFIG_KEY_0` is a git setting's name (`core.longpaths`): dropped alone, git stops
/// with "missing config key GIT_CONFIG_KEY_0" because its count and value stay.
const NEVER_SECRET: &[&str] = &["PWD", "OLDPWD", "DUCKY_SANDBOX", "DUCKY_SKIP_CLI_UPDATE", "GIT_CONFIG_KEY_0"];

/// Whether an environment variable's name looks like it holds a secret (any case).
pub fn secret_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    if NEVER_SECRET.contains(&name.as_str()) {
        return false;
    }
    name.split('_').any(|part| SECRET_PARTS.contains(&part))
        || SECRET_ENDINGS.iter().any(|end| name.ends_with(end))
        || SECRET_NAMES.contains(&name.as_str())
        || SECRET_PREFIXES.iter().any(|pre| name.starts_with(pre))
}

/// `env` without its secret names, except those the caller named in `keep` (any case,
/// as Windows treats names).
pub fn clean_env<I>(env: I, keep: &[String]) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    env.into_iter()
        .filter(|(name, _)| !secret_name(name) || keep.iter().any(|k| k.eq_ignore_ascii_case(name)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn tokens_keys_and_passwords_are_secret_names() {
        for name in [
            "GITHUB_TOKEN",
            "OPENAI_API_KEY",
            "AWS_ACCESS_KEY_ID",
            "PGPASSWORD",
            "MYSQL_PWD",
            "SSH_AUTH_SOCK",
            "DATABASE_URL",
            "DUCKY_RUN_ID",
            "DUCKY_CONV_ID",
            "UEFN_DUCKY_MCP_BRIDGE",
            "UEFN_DUCKY_SHARED_MCP",
            "github_token",
        ] {
            assert!(secret_name(name), "{name} should be secret");
        }
    }

    #[test]
    fn ordinary_names_are_kept() {
        for name in ["PATH", "PWD", "OLDPWD", "HOME", "KEYBOARD_LAYOUT", "MONKEY", "XAUTHORITY", "DUCKY_SANDBOX", "DUCKY_SKIP_CLI_UPDATE"] {
            assert!(!secret_name(name), "{name} should be kept");
        }
    }

    /// `sandbox_env`'s order: inherited minus secrets, then its own values, then `extra`.
    #[test]
    fn a_sandbox_environment_drops_secret_names_and_keeps_the_callers() {
        let inherited = vars(&[("PATH", "/usr/bin"), ("OPENAI_API_KEY", "sk-host"), ("DUCKY_RUN_ID", "r1"), ("HOME", "/home/p")]);
        let mut env = clean_env(inherited, &[]);
        env.insert("DUCKY_SANDBOX".into(), "/sbx".into());
        env.extend(vars(&[("STRIPE_SECRET", "sk-test"), ("PORT", "8080")])); // sandbox_launch(env=…, ports)
        assert!(!env.contains_key("OPENAI_API_KEY"));
        assert!(!env.contains_key("DUCKY_RUN_ID"));
        assert_eq!(env["STRIPE_SECRET"], "sk-test");
        assert_eq!(env["PORT"], "8080");
        assert_eq!(env["DUCKY_SANDBOX"], "/sbx");
        assert_eq!(env["PATH"], "/usr/bin");
    }

    #[test]
    fn the_sandbox_git_setting_passes_whole() {
        let inherited = vars(&[("GIT_CONFIG_COUNT", "1"), ("GIT_CONFIG_KEY_0", "core.longpaths"), ("GIT_CONFIG_VALUE_0", "true"), ("SSH_KEY_0", "k")]);
        let env = clean_env(inherited, &[]);
        assert_eq!(env.keys().collect::<Vec<_>>(), ["GIT_CONFIG_COUNT", "GIT_CONFIG_KEY_0", "GIT_CONFIG_VALUE_0"], "never a count without its key");
    }

    #[test]
    fn the_helper_cleans_what_it_inherited_and_keeps_the_callers_names() {
        let inherited = vars(&[("PATH", "/usr/bin"), ("GITHUB_TOKEN", "ghp"), ("STRIPE_SECRET", "sk-test"), ("NPM_TOKEN", "npm")]);
        let env = clean_env(inherited, &["stripe_secret".into(), "PATH".into()]);
        assert_eq!(env.keys().collect::<Vec<_>>(), ["PATH", "STRIPE_SECRET"]);
    }
}
