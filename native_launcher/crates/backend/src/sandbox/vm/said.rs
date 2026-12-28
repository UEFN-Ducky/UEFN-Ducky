//! What a failed tool said, the telling part first. Go programs (kind, kubeadm, kubectl, helm)
//! print their error and then a stack trace, so a cut that kept the tail kept only the trace:
//! every Mac cluster start answered `runtime/asm_amd64.s:1771`, kubeadm's own reason gone.

/// `cmd/kubeadm/app/cmd/init.go:112` or `runtime/asm_amd64.s:1771`, with or without ` +0x1d`.
fn is_location(line: &str) -> bool {
    let line = line.trim();
    let line = line.split_once(" +0x").map_or(line, |(at, _)| at);
    let Some((path, number)) = line.rsplit_once(':') else { return false };
    !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()) && !path.contains(' ') && (path.ends_with(".go") || path.ends_with(".s"))
}

/// Line `i` is part of a Go stack trace: a location, the frame above one (a symbol with no
/// spaces), or a goroutine header.
fn is_trace(lines: &[&str], i: usize) -> bool {
    let line = lines[i].trim();
    if is_location(line) || (line.starts_with("goroutine ") && line.ends_with(':')) {
        return true;
    }
    !line.is_empty() && !line.contains(char::is_whitespace) && line.contains('.') && lines.get(i + 1).is_some_and(|next| is_location(next))
}

/// klog's `I1220 10:41:46.123456  234 file.go:56] …`: its level letter, when the line is one.
fn klog_level(line: &str) -> Option<char> {
    let mut chars = line.chars();
    let level = chars.next().filter(|c| "IWEF".contains(*c))?;
    let date: String = chars.by_ref().take(4).collect();
    (date.len() == 4 && date.chars().all(|c| c.is_ascii_digit()) && chars.next() == Some(' ')).then_some(level)
}

/// How much a line says about what failed: 2 the error itself, 1 a line that reports a
/// failure, 0 the rest (progress, klog's info lines).
fn weight(line: &str) -> u8 {
    let low = line.to_ascii_lowercase();
    if let Some(level) = klog_level(line) {
        return u8::from(matches!(level, 'E' | 'F'));
    }
    let starts = ["error", "[error", "fatal", "panic:"].iter().any(|w| low.starts_with(w));
    if starts || line.contains("ERROR:") || line.contains("[ERROR") || low.contains("error execution phase") {
        2
    } else if ["error", "failed", "fatal"].iter().any(|w| low.contains(w)) {
        1
    } else {
        0
    }
}

/// WSL's warning that a folder of the PC's PATH has no name in Linux: `wsl: Failed to translate
/// 'C:\Program Files\X'`. It comes with any `wsl.exe` call, is never why one failed, and shows a
/// folder of the PC. In another language only its shape is known: `wsl:`, words, one quoted
/// folder, at most words after it. A line with more to tell (a disk file, a drive, a code) stays.
fn is_path_warning(line: &str) -> bool {
    const QUOTES: [char; 14] = ['\'', '"', '„', '“', '”', '‚', '‘', '’', '«', '»', '‹', '›', '「', '」'];
    const FILES: [&str; 9] = [".vhdx", ".vhd", ".img", ".tar", ".gz", ".wslconfig", ".conf", ".ini", ".exe"];
    let Some(said) = line.get(..4).filter(|start| start.eq_ignore_ascii_case("wsl:")).map(|_| line[4..].trim()) else { return false };
    if said.to_ascii_lowercase().starts_with("failed to translate") {
        return true;
    }
    let Some((_, quoted)) = said.split_once(QUOTES) else { return false };
    let quoted = quoted.trim_start_matches(|c: char| c.is_whitespace() || QUOTES.contains(&c));
    let Some((path, after)) = quoted.split_once(QUOTES) else { return false };
    let path = path.trim_end().to_ascii_lowercase();
    let folder = path.len() > 3 && path.starts_with(|c: char| c.is_ascii_alphabetic()) && path[1..].starts_with(":\\") && !FILES.iter().any(|end| path.ends_with(end));
    folder && !after.contains(|c: char| c == ':' || c.is_ascii_digit())
}

/// The message lines of `text` (no stack trace, no [`is_path_warning`]), trimmed, with each one's
/// [`weight`], and how many trace lines were left out.
fn message(text: &str) -> (Vec<(u8, &str)>, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let (mut kept, mut trace) = (Vec::new(), 0);
    for (i, line) in lines.iter().enumerate() {
        let shown = line.trim();
        if shown.is_empty() || is_path_warning(shown) {
            continue;
        }
        if is_trace(&lines, i) {
            trace += 1;
        } else {
            kept.push((weight(shown), shown));
        }
    }
    (kept, trace)
}

/// `text` in at most `cap` characters: the error lines first, then the lines that report a
/// failure, then the rest, each group in its own order. A Go stack trace is left out and
/// counted at the end.
pub fn telling(text: &str, cap: usize) -> String {
    let (kept, trace) = message(text);
    let mut lines: Vec<&str> = Vec::new();
    for want in [2, 1, 0] {
        lines.extend(kept.iter().filter(|(w, _)| *w == want).map(|(_, l)| *l));
    }
    let mut out = lines.join("\n");
    if trace > 0 {
        out.push_str(&format!("\n(and a Go stack trace of {trace} lines)"));
    }
    out.chars().take(cap).collect()
}

/// The last `cap` characters of what `text` says, in its own order.
pub fn in_order(text: &str, cap: usize) -> String {
    let said = message(text).0.into_iter().map(|(_, line)| line).collect::<Vec<_>>().join("\n");
    said.chars().skip(said.chars().count().saturating_sub(cap)).collect()
}

/// `said`, or how `command` ended when it said nothing: a failure is never an empty message.
pub fn or_exit_code(said: String, command: &str, code: Option<i32>) -> String {
    if !said.trim().is_empty() {
        return said;
    }
    match code {
        Some(code) => format!("{command} ended with exit code {code}"),
        None => format!("{command} was ended"),
    }
}

/// The one line that says what failed: the last error line, else the last message line (a
/// stack trace's own last line never is one).
pub fn telling_line(text: &str) -> Option<&str> {
    let (kept, _) = message(text);
    kept.iter().rev().find(|(w, _)| *w == 2).or_else(|| kept.last()).map(|(_, l)| *l)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// kind's answer for a kubeadm init that failed, as the Mac's cluster VM gave it: kind's
    /// error, kubeadm's verbose output (klog), its reason, then the Go stack trace.
    fn kubeadm_failed() -> String {
        let mut text = String::from(
            "ERROR: failed to create cluster: failed to init node with kubeadm: command \"podman exec --privileged ducky-abc-control-plane kubeadm init --skip-phases=preflight --config=/kind/kubeadm.conf --skip-token-print --v=6\" failed with error: exit status 1\n\
             Command Output: I1220 10:12:01.123456     234 initconfiguration.go:255] loading configuration from \"/kind/kubeadm.conf\"\n\
             [init] Using Kubernetes version: v1.31.0\n\
             [kubelet-check] Waiting for a healthy kubelet at http://127.0.0.1:10248/healthz. This can take up to 4m0s\n\
             I1220 10:16:01.987654     234 round_trippers.go:553] GET https://ducky-abc-control-plane:6443/healthz?timeout=10s  in 0 milliseconds\n\
             [kubelet-check] The kubelet is not healthy after 4m0.000474925s\n\
             error execution phase wait-control-plane: could not initialize a Kubernetes cluster\n",
        );
        for n in 0..40 {
            text.push_str(&format!(
                "k8s.io/kubernetes/cmd/kubeadm/app/cmd/phases/workflow.(*Runner).Run.func{n}\n\tcmd/kubeadm/app/cmd/phases/workflow/runner.go:{}\n",
                200 + n
            ));
        }
        text.push_str("k8s.io/kubernetes/cmd/kubeadm/app/cmd.newCmdInit.func1\n\tcmd/kubeadm/app/cmd/init.go:112\ngithub.com/spf13/cobra.(*Command).execute\n\tvendor/github.com/spf13/cobra/command.go:985\nruntime.goexit\n\truntime/asm_amd64.s:1771\n");
        text
    }

    #[test]
    fn a_failed_kubeadm_init_keeps_its_reason_and_drops_the_stack_trace() {
        let said = kubeadm_failed();
        assert!(said.chars().count() > 600 * 3, "the trace alone is longer than the cap");
        let kept = telling(&said, 600);
        assert!(kept.chars().count() <= 600, "{kept}");
        assert!(kept.starts_with("ERROR: failed to create cluster"), "{kept}");
        assert!(kept.contains("error execution phase wait-control-plane: could not initialize a Kubernetes cluster"), "{kept}");
        assert!(!kept.contains("asm_amd64.s") && !kept.contains("runner.go:") && !kept.contains("cobra"), "no stack trace: {kept}");
        // The old cut (the last 600 characters) kept nothing but the trace.
        let tail: String = said.chars().skip(said.chars().count() - 600).collect();
        assert!(!tail.contains("error execution phase") && tail.contains("asm_amd64.s:1771"));
        // The one line a job's detail shows: kubeadm's own, never `runtime/asm_amd64.s:1771`.
        assert_eq!(telling_line(&said), Some("error execution phase wait-control-plane: could not initialize a Kubernetes cluster"));
        // With room to spare, the rest of what it said follows, and the trace is counted.
        let all = telling(&said, 100_000);
        assert!(all.contains("The kubelet is not healthy after 4m0.000474925s") && all.ends_with("(and a Go stack trace of 86 lines)"), "{all}");
    }

    #[test]
    fn wsls_warning_about_a_path_is_never_the_reason() {
        let warning = r"wsl: Failed to translate 'C:\Program Files\X'";
        let real = "The disk is still in use by another Linux system.";
        let both = format!("{warning}\r\n{warning}\r\n{real}\r\n");
        assert_eq!((telling(&both, 600).as_str(), in_order(&both, 600).as_str(), telling_line(&both)), (real, real, Some(real)));
        // Nothing else said: how it ended, never the warning and never nothing.
        assert_eq!((telling(warning, 600).as_str(), telling_line(warning)), ("", None));
        assert_eq!(or_exit_code(in_order(warning, 600), "wsl --export", Some(1)), "wsl --export ended with exit code 1");
        assert_eq!(or_exit_code(String::new(), "wsl --export", None), "wsl --export was ended");
        assert_eq!(or_exit_code(real.into(), "wsl --export", Some(1)), real);
        // Windows in another language.
        for line in [
            r"wsl: Fehler beim Übersetzen von „C:\Program Files\X“",
            r#"wsl: Fehler beim Übersetzen von "C:\Program Files (x86)\X\"."#,
            r"wsl: „C:\Program Files\X“ konnte nicht übersetzt werden.",
            "wsl: Échec de la traduction de « C:\\Program Files\\X »",
            r"wsl: 'C:\Program Files\X' を変換できませんでした",
        ] {
            assert_eq!(telling(line, 600), "", "{line}");
        }
        // What WSL really complains about stays.
        for line in [
            r"wsl: Failed to mount 'C:\', see dmesg for more details.",
            r"wsl: Failed to attach disk 'C:\Users\me\ext4.vhdx' to WSL2: 0x80070020",
            r"wsl: Der Datenträger „C:\vm\ext4.vhdx“ wird verwendet.",
            r"wsl: 'C:\Users\me' : Access is denied",
            "wsl: Failed to start the systemd user session for 'root'. See journalctl for more details.",
            "wsl: A localhost proxy configuration was detected but not mirrored into WSL.",
            r"Failed to open 'C:\Program Files\X'",
        ] {
            assert_eq!(telling(line, 600), line);
        }
        assert_eq!(in_order("one\ntwo\nerror: three", 600), "one\ntwo\nerror: three");
        assert_eq!(in_order("one\ntwo", 3), "two");
    }

    #[test]
    fn plain_output_keeps_its_order_and_its_last_line() {
        let said = "Creating cluster \"ducky-abc\" ...\nEnsuring node image\nnode image is not on this machine";
        assert_eq!(telling(said, 600), said);
        assert_eq!(telling_line(said), Some("node image is not on this machine"));
        assert_eq!(telling_line("\n  \n"), None);
        // Podman's own last words stay the line a job shows.
        assert_eq!(telling_line("Trying to pull docker.io/library/x...\nError: initializing source docker://x: reading manifest latest: manifest unknown"), Some("Error: initializing source docker://x: reading manifest latest: manifest unknown"));
        // klog's info lines with a file:line inside are message, not trace; only E/F lines report a failure.
        assert_eq!(weight("I1220 10:12:01.123456     234 round_trippers.go:553] GET failed"), 0);
        assert_eq!(weight("E1220 10:12:01.123456     234 kubelet.go:12] failed to run Kubelet"), 1);
        assert!(!is_location("I1220 10:12:01.123456     234 round_trippers.go:553] GET"));
        assert!(is_location("\truntime/asm_amd64.s:1771") && is_location("\t/usr/local/go/src/runtime/proc.go:271 +0x29d"));
    }
}
