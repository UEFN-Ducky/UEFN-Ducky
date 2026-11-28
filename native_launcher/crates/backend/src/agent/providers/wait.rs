//! The `Waiting… 69%` line every gateway shows (`providers/wait_status.py`) and the
//! Ollama prompt-eval progress read from its server log (`providers/ollama_progress.py`).

use std::path::Path;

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

/// The last `progress=0.42` in the last 24 KiB of Ollama's `server.log` under `local_app_data`.
pub async fn ollama_prompt_eval_fraction(local_app_data: &str) -> Option<f64> {
    let local = local_app_data.trim();
    if local.is_empty() {
        return None;
    }
    let path = Path::new(local).join("Ollama").join("server.log");
    #[allow(clippy::disallowed_methods)] // on a blocking thread
    let read = move || -> Option<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(path).ok()?;
        let size = file.seek(SeekFrom::End(0)).ok()?;
        file.seek(SeekFrom::Start(size.saturating_sub(24_576))).ok()?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail).ok()?;
        Some(tail)
    };
    let tail = tokio::task::spawn_blocking(read).await.ok().flatten()?;
    last_progress(&String::from_utf8_lossy(&tail))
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
}
