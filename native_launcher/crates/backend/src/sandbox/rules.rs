//! A traced run's rules (S3.9): the same walls, still blocking, plus a denial report in the
//! sandbox's `logs`. MXC never runs in `mode: "allow"` or `--audit` here: both switch the
//! walls off. The helper (`sandbox-exec`) passes [`DENIALS_ENV`] to MXC as the
//! `captureDenials` report file, with `retainEtl` false.

use super::walls::denials::report_in;
use super::walls::{Os, Policy};
use std::path::{Path, PathBuf};

/// The variable that tells the walled helper where to write the denial report.
pub const DENIALS_ENV: &str = "DUCKY_WALLS_DENIALS";

/// A traced run: its rules, its report file and the variable that carries the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Traced {
    pub policy: Policy,
    pub report: PathBuf,
    pub env: (String, String),
}

/// Only Windows' native walls (MXC `captureDenials`) can record denials.
pub fn can_trace(os: Option<Os>, native: bool) -> bool {
    os == Some(Os::Windows) && native
}

/// `policy` with `trace` on and its report at `<sandbox>/logs/denials-<ms>.json`. `logs` is
/// never writable inside the walls: MXC writes the report from outside, so a grant there is
/// turned read-only.
pub fn traced(policy: &Policy, sandbox: &Path, ms: u64) -> Traced {
    let report = report_in(sandbox, ms);
    let logs = sandbox.join("logs");
    let mut policy = policy.clone();
    policy.trace = true;
    let (inside, rw): (Vec<_>, Vec<_>) = policy.rw.drain(..).partition(|p| p.starts_with(&logs));
    policy.rw = rw;
    policy.ro.extend(inside.into_iter().filter(|p| !policy.ro.contains(p)));
    let env = (DENIALS_ENV.to_string(), report.display().to_string());
    Traced { policy, report, env }
}

#[cfg(test)]
mod tests {
    use super::super::walls::fixtures::policy;
    use super::*;

    #[test]
    fn a_trace_sets_block_mode_and_a_report_in_logs() {
        let sbx = Path::new("/sbx");
        let base = Policy { rw: vec!["/sbx/work".into(), "/sbx/logs".into()], ..policy() };
        let t = traced(&base, sbx, 1234);

        assert!(t.policy.trace);
        assert_eq!(t.report, PathBuf::from("/sbx/logs/denials-1234.json"));
        assert_eq!(t.env, (DENIALS_ENV.to_string(), t.report.display().to_string()));
        assert!(!t.policy.rw.iter().any(|p| p.starts_with("/sbx/logs")), "logs stay read-only inside the walls");
        assert!(t.policy.ro.contains(&PathBuf::from("/sbx/logs")));
        assert_eq!(Policy { trace: false, rw: base.rw.clone(), ro: base.ro.clone(), ..t.policy.clone() }, base, "nothing else loosens");

        let json = serde_json::to_string(&t.policy).unwrap().to_lowercase();
        assert!(!json.contains("\"allow\"") && !json.contains("audit"), "the walls keep blocking");
    }

    #[test]
    fn only_native_windows_walls_trace() {
        assert!(can_trace(Some(Os::Windows), true));
        assert!(!can_trace(Some(Os::Windows), false));
        assert!(!can_trace(Some(Os::Linux), true));
        assert!(!can_trace(Some(Os::Mac), true));
        assert!(!can_trace(None, true));
    }
}
