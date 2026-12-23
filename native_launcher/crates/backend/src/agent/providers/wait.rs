//! The `Waiting… 69%` line every gateway shows (`providers/wait_status.py`) and the
//! Ollama prompt-eval progress read from its server log (`providers/ollama_progress.py`).

use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often a waiting step reads Ollama's log for the prompt's progress.
pub const OLLAMA_POLL: Duration = Duration::from_secs(1);

/// 0–1 fractions or 0–100 percentages, as 0–100; None for no number.
pub fn clamp_percent(percent: Option<f64>) -> Option<f64> {
    let value = percent?;
    if value.is_nan() {
        return None;
    }
    let value = if (0.0..=1.0).contains(&value) { value * 100.0 } else { value };
    Some(value.clamp(0.0, 100.0))
}

/// `Waiting…`, `Waiting… 69%`, `Waiting… 69% · step 1`, `Waiting… step 1`.
pub fn format_wait_status(label: &str, percent: Option<f64>, detail: &str) -> String {
    let base = label.trim().trim_end_matches(['.', '…']);
    let base = if base.is_empty() { "Waiting" } else { base };
    let pct = clamp_percent(percent);
    let mut text = format!("{base}…");
    if let Some(pct) = pct {
        // Python's round(): halves go to the even number.
        text.push_str(&format!(" {}%", pct.round_ties_even() as i64));
    }
    let detail = detail.trim();
    if !detail.is_empty() {
        text.push_str(if pct.is_some() { " · " } else { " " });
        text.push_str(detail);
    }
    text
}

/// The folder Ollama keeps its `Ollama/server.log` in; empty where there is none.
pub fn ollama_log_root() -> String {
    std::env::var("LOCALAPPDATA").unwrap_or_default()
}

fn ollama_log(local_app_data: &str) -> Option<PathBuf> {
    let local = local_app_data.trim();
    (!local.is_empty()).then(|| Path::new(local).join("Ollama").join("server.log"))
}

/// The log's length now, 0 when there is none.
pub async fn ollama_log_len(local_app_data: &str) -> u64 {
    let Some(path) = ollama_log(local_app_data) else { return 0 };
    #[allow(clippy::disallowed_methods)] // on a blocking thread
    let len = move || std::fs::metadata(path).map_or(0, |meta| meta.len());
    tokio::task::spawn_blocking(len).await.unwrap_or(0)
}

/// The last `progress=0.42` in the last 24 KiB of Ollama's `server.log` under `local_app_data`.
pub async fn ollama_prompt_eval_fraction(local_app_data: &str) -> Option<f64> {
    ollama_prompt_eval_fraction_since(local_app_data, 0).await
}

/// As `ollama_prompt_eval_fraction`, from what was written after byte `from` only, so the
/// last prompt's 100% is never read as this one's. A log shorter than `from` was started
/// again and is read from its start.
pub async fn ollama_prompt_eval_fraction_since(local_app_data: &str, from: u64) -> Option<f64> {
    let path = ollama_log(local_app_data)?;
    #[allow(clippy::disallowed_methods)] // on a blocking thread
    let read = move || -> Option<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(path).ok()?;
        let size = file.seek(SeekFrom::End(0)).ok()?;
        let from = if from > size { 0 } else { from };
        file.seek(SeekFrom::Start(size.saturating_sub(24_576).max(from))).ok()?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail).ok()?;
        Some(tail)
    };
    let tail = tokio::task::spawn_blocking(read).await.ok().flatten()?;
    last_progress(&String::from_utf8_lossy(&tail))
}

/// One step's wait for a local Ollama's first word: `Waiting… 69% · step 1` each time the
/// prompt's progress moves (`runner.py`'s step loop read it once per step).
pub struct PromptWait {
    local: String,
    from: u64,
    step: i64,
    shown: Option<i64>,
}

impl PromptWait {
    /// None where Ollama keeps no log to read.
    pub async fn start(local_app_data: &str, step: i64) -> Option<PromptWait> {
        ollama_log(local_app_data)?;
        let from = ollama_log_len(local_app_data).await;
        Some(PromptWait { local: local_app_data.trim().to_string(), from, step, shown: None })
    }

    /// `(status, percent)` when the progress moved since the last ask; None changes nothing.
    pub async fn poll(&mut self) -> Option<(String, f64)> {
        let fraction = ollama_prompt_eval_fraction_since(&self.local, self.from).await?;
        let pct = clamp_percent(Some(fraction))?;
        let whole = pct.round_ties_even() as i64;
        if self.shown == Some(whole) {
            return None;
        }
        self.shown = Some(whole);
        // The fraction, not the percent: a percent of 1 would read as a whole fraction.
        Some((format_wait_status("Waiting", Some(fraction), &format!("step {}", self.step)), pct))
    }
}

fn last_progress(text: &str) -> Option<f64> {
    static PROGRESS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = PROGRESS.get_or_init(|| regex::Regex::new(r"progress\s*=\s*(0\.\d+|1\.0+)").expect("a fixed pattern"));
    let found = pattern.captures_iter(text).last()?;
    found[1].parse::<f64>().ok().map(|value| value.clamp(0.0, 1.0))
}

/// `(status, percent)` for the chat footer while Ollama reads the prompt.
pub async fn ollama_wait_status(local_app_data: &str, step: Option<i64>) -> (String, Option<f64>) {
    let pct = clamp_percent(ollama_prompt_eval_fraction(local_app_data).await);
    let detail = step.filter(|step| *step > 0).map(|step| format!("step {step}")).unwrap_or_default();
    (format_wait_status("Waiting", pct, &detail), pct)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_lines() {
        assert_eq!(format_wait_status("Waiting", None, ""), "Waiting…");
        assert_eq!(format_wait_status("Waiting...", Some(0.69), ""), "Waiting… 69%");
        assert_eq!(format_wait_status("", Some(69.0), "21,504 tokens"), "Waiting… 69% · 21,504 tokens");
        assert_eq!(format_wait_status("Loading", None, "step 1"), "Loading… step 1");
        assert_eq!(format_wait_status("Waiting", Some(0.125), ""), "Waiting… 12%", "a half goes to even");
        assert_eq!(clamp_percent(Some(250.0)), Some(100.0));
        assert_eq!(clamp_percent(Some(f64::NAN)), None);
    }

    #[test]
    fn the_last_progress_wins() {
        assert_eq!(last_progress("progress=0.10\nx progress = 0.42 y"), Some(0.42));
        assert_eq!(last_progress("progress=1.00"), Some(1.0));
        assert_eq!(last_progress("nothing"), None);
    }

    fn log_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-ollama-log-{}", crate::api::uuid4()));
        std::fs::create_dir_all(dir.join("Ollama")).unwrap();
        dir
    }

    fn append(dir: &Path, line: &str) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("Ollama").join("server.log")).unwrap();
        writeln!(file, "{line}").unwrap();
    }

    #[tokio::test]
    async fn a_waiting_step_reads_only_the_progress_written_after_it_began() {
        let dir = log_dir();
        let local = dir.to_string_lossy().to_string();
        append(&dir, "msg=\"prompt eval\" progress=1.00");
        let mut wait = PromptWait::start(&local, 2).await.unwrap();
        assert_eq!(wait.poll().await, None, "the last prompt's 100% is not this one's");
        append(&dir, "msg=\"prompt eval\" progress=0.69");
        assert_eq!(wait.poll().await, Some(("Waiting… 69% · step 2".to_string(), 69.0)));
        assert_eq!(wait.poll().await, None, "the same percent is not sent again");
        append(&dir, "msg=\"prompt eval\" progress=0.85");
        assert_eq!(wait.poll().await.map(|(_, pct)| pct), Some(85.0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn no_log_folder_means_no_waiting_and_a_missing_log_changes_nothing() {
        assert!(PromptWait::start("  ", 1).await.is_none());
        let dir = std::env::temp_dir().join(format!("ducky-ollama-none-{}", crate::api::uuid4()));
        let mut wait = PromptWait::start(&dir.to_string_lossy(), 1).await.unwrap();
        assert_eq!(wait.poll().await, None);
    }

    #[tokio::test]
    async fn a_log_started_again_is_read_from_its_start() {
        let dir = log_dir();
        let local = dir.to_string_lossy().to_string();
        append(&dir, &"x".repeat(200));
        let mut wait = PromptWait::start(&local, 1).await.unwrap();
        std::fs::write(dir.join("Ollama").join("server.log"), "progress=0.30\n").unwrap();
        assert_eq!(wait.poll().await.map(|(_, pct)| pct), Some(30.0));
        let _ = std::fs::remove_dir_all(dir);
    }
}
