//! On-demand offline Parakeet Ultra dictation for the Windows desktop (`local_parakeet.py`):
//! fast, in 25 languages. [`super::offline`] says which phrases come here.
//!
//! The engine is transcribe.cpp (ggml), linked in. It ends its own process on an internal
//! error and can hang, so it never runs in the backend: Ducky's program starts itself once
//! more as `dictate-offline <model>` ([`child`]). That helper keeps the model loaded between
//! phrases, one JSON line in (`{audio, lang}`) and one out (`{ok, text, language}`), and ends
//! with the backend or after [`IDLE`] without a phrase.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{watch, Mutex};

use super::whisper::{check_once, check_wav, download, is_noise, language_arg, Checked, IDLE};

const MODEL_DIR: &str = "ultra-q4km";
const MODEL: &str = "parakeet-ultra-Q4_K_M.gguf";
const MODEL_URL: &str = "https://huggingface.co/handy-computer/parakeet-ultra-gguf/resolve/a1539be1b849ea7463b88343e5277b373d0c4ea9/parakeet-ultra-Q4_K_M.gguf";
const MODEL_SHA: &str = "c69b7a5f9071a7afd8a1818ef7ae542c386c4b01ed0cac380c19a99947646bf9";
const MODEL_BYTES: u64 = 486_280_096;

/// The helper's command word.
pub const WORD: &str = "dictate-offline";
/// The most one phrase may take, loading the model included.
const PHRASE_LIMIT: Duration = Duration::from_secs(90);
const STOPPED: &str = "the speech program stopped";

/// What the engine is built with (`.cargo/config.toml`, and what Microsoft's compiler adds to
/// its AVX2 builds). A processor without one of these can't run it.
const NEEDED: [&str; 6] = ["avx2", "fma", "f16c", "bmi1", "bmi2", "lzcnt"];

static INSTALL_LOCK: Mutex<()> = Mutex::const_new(());
static CHECKED: Checked = Checked::const_new(false);
static HOST: LazyLock<Host> = LazyLock::new(|| Host::new(PHRASE_LIMIT));

#[cfg(target_arch = "x86_64")]
fn has(feature: &str) -> bool {
    match feature {
        "avx2" => is_x86_feature_detected!("avx2"),
        "fma" => is_x86_feature_detected!("fma"),
        "f16c" => is_x86_feature_detected!("f16c"),
        "bmi1" => is_x86_feature_detected!("bmi1"),
        "bmi2" => is_x86_feature_detected!("bmi2"),
        "lzcnt" => is_x86_feature_detected!("lzcnt"),
        _ => false,
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn has(_feature: &str) -> bool {
    false
}

fn can_run(linked: bool, has: impl Fn(&str) -> bool) -> bool {
    linked && NEEDED.into_iter().all(has)
}

/// Whether this PC can run the engine: it is in this build ([`engine::LINKED`]) and the
/// processor has all of [`NEEDED`]. Asked before any of the engine's code runs.
pub fn runs_here() -> bool {
    can_run(engine::LINKED, has)
}

fn folder() -> PathBuf {
    crate::app_data_dir().join("tools").join("parakeet").join(MODEL_DIR)
}

#[allow(clippy::disallowed_methods)]
fn installed_at(root: &Path) -> bool {
    std::fs::metadata(root.join(MODEL)).is_ok_and(|meta| meta.len() == MODEL_BYTES)
}

pub async fn installed() -> bool {
    let root = folder();
    tokio::task::spawn_blocking(move || installed_at(&root)).await.unwrap_or(false)
}

/// Publish the verified model atomically. An installed Whisper stays: it speaks the other languages.
#[allow(clippy::disallowed_methods)]
fn publish(stage: &Path, root: &Path) -> Result<(), String> {
    std::fs::rename(stage.join(MODEL), root.join(MODEL)).map_err(|error| error.to_string())
}

#[allow(clippy::disallowed_methods)]
async fn install_into(root: PathBuf) -> Result<(), String> {
    let stage = root.parent().ok_or("no tools folder")?.join(format!(".stage-{}", crate::api::uuid4()));
    let (made_root, made_stage) = (root.clone(), stage.clone());
    tokio::task::spawn_blocking(move || std::fs::create_dir_all(&made_root).and_then(|()| std::fs::create_dir_all(&made_stage)))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let client = reqwest::Client::builder().connect_timeout(Duration::from_secs(45)).build().map_err(|error| error.to_string())?;
    let done = async {
        download(&client, MODEL_URL, stage.join(MODEL), MODEL_BYTES, MODEL_SHA).await?;
        let (stage, root) = (stage.clone(), root.clone());
        tokio::task::spawn_blocking(move || publish(&stage, &root)).await.map_err(|error| error.to_string())?
    }
    .await;
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(stage)).await;
    done
}

pub async fn install() -> Value {
    if !cfg!(windows) {
        return json!({"ok": false, "error": "Offline dictation installation requires Windows."});
    }
    if !runs_here() {
        return json!({"ok": false, "error": "Parakeet Ultra can't run on this PC. Whisper can."});
    }
    let _held = INSTALL_LOCK.lock().await;
    if installed().await {
        return json!({"ok": true});
    }
    // A helper holds the old model file open.
    HOST.end();
    match install_into(folder()).await {
        Ok(()) => json!({"ok": true}),
        Err(error) => json!({"ok": false, "error": format!("Offline dictation installation failed: {error}")}),
    }
}

// ── the backend's side ──────────────────────────────────────────────────────

/// A running helper; dropping it ends the process.
struct Helper {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    lines: tokio::io::Split<BufReader<tokio::process::ChildStdout>>,
}

impl Helper {
    fn start(mut command: Command) -> Result<Helper, String> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command.spawn().map_err(|error| error.to_string())?;
        crate::agent::cli::exec::die_with_backend(&child);
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(STOPPED.into());
        };
        Ok(Helper { child, stdin, lines: BufReader::new(stdout).split(b'\n') })
    }

    fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn ask(&mut self, phrase: &Value) -> Result<Value, String> {
        self.stdin.write_all(format!("{phrase}\n").as_bytes()).await.map_err(|_| STOPPED)?;
        self.stdin.flush().await.map_err(|_| STOPPED)?;
        // Anything the engine itself prints is no answer.
        while let Ok(Some(line)) = self.lines.next_segment().await {
            if let Ok(answer) = serde_json::from_slice::<Value>(&line) {
                if answer["ok"].is_boolean() {
                    return Ok(answer);
                }
            }
        }
        Err(STOPPED.into())
    }
}

/// The one helper, kept between phrases. Only a helper that answered is kept: one that died,
/// hung or was ended goes, and the next phrase starts a new one.
struct Host {
    helper: Mutex<Option<Helper>>,
    ended: watch::Sender<u64>,
    limit: Duration,
}

impl Host {
    fn new(limit: Duration) -> Host {
        Host { helper: Mutex::new(None), ended: watch::Sender::new(0), limit }
    }

    /// End the helper now, in the middle of a phrase too. Never waits: a running [`Host::ask`]
    /// holds the helper, hears this and drops it.
    fn end(&self) {
        self.ended.send_modify(|times| *times += 1);
        if let Ok(mut helper) = self.helper.try_lock() {
            *helper = None;
        }
    }

    /// Start the helper, so the first phrase doesn't wait for the model.
    fn warm(&self, command: Command) {
        if let Ok(mut kept) = self.helper.try_lock() {
            if !kept.as_mut().is_some_and(Helper::running) {
                *kept = Helper::start(command).ok();
            }
        }
    }

    async fn ask(&self, command: Command, phrase: &Value) -> Result<Value, String> {
        let mut ended = self.ended.subscribe();
        let work = async {
            let mut kept = self.helper.lock().await;
            let mut helper = match kept.take().and_then(|mut helper| helper.running().then_some(helper)) {
                Some(helper) => helper,
                None => Helper::start(command)?,
            };
            let answer = tokio::time::timeout(self.limit, helper.ask(phrase)).await.map_err(|_| "it took too long")??;
            *kept = Some(helper);
            Ok(answer)
        };
        tokio::select! {
            answer = work => answer,
            _ = ended.changed() => Err(STOPPED.into()),
        }
    }
}

fn command() -> Result<Command, String> {
    let mut command = Command::new(std::env::current_exe().map_err(|error| error.to_string())?);
    command.arg(WORD).arg(folder().join(MODEL));
    Ok(command)
}

/// `{ok, text, language}`: `lang` empty = detect. The engine takes no earlier words.
/// An empty `encoded` only starts loading the model.
pub async fn transcribe(encoded: &str, lang: &str) -> Value {
    match run(encoded, lang).await {
        Ok(answer) => answer,
        Err(error) => json!({"ok": false, "error": format!("Local dictation failed: {error}")}),
    }
}

async fn run(encoded: &str, lang: &str) -> Result<Value, String> {
    if encoded.len() > 2_000_000 {
        return Err("Dictation segment is too long.".into());
    }
    let nothing = json!({"ok": true, "text": "", "language": ""});
    if !encoded.is_empty() {
        let audio = base64::engine::general_purpose::STANDARD.decode(encoded).map_err(|error| error.to_string())?;
        if wav_to_f32(&audio)?.is_empty() {
            return Ok(nothing);
        }
    }
    check_once(&CHECKED, vec![(folder().join(MODEL), MODEL_SHA)]).await?;
    if encoded.is_empty() {
        HOST.warm(command()?);
        return Ok(nothing);
    }
    let answer = HOST.ask(command()?, &json!({"audio": encoded, "lang": language_arg(lang)})).await?;
    match answer["error"].as_str() {
        Some(error) => Err(error.to_string()),
        None => Ok(answer),
    }
}

/// Check a mono 16-bit 16 kHz PCM WAV and decode its `data` chunk to `[-1, 1]` f32 samples.
fn wav_to_f32(audio: &[u8]) -> Result<Vec<f32>, String> {
    check_wav(audio)?;
    let mut at = 12;
    while at + 8 <= audio.len() {
        let len = u32::from_le_bytes([audio[at + 4], audio[at + 5], audio[at + 6], audio[at + 7]]) as usize;
        let start = at + 8;
        if &audio[at..at + 4] == b"data" {
            let samples = &audio[start..start.saturating_add(len).min(audio.len())];
            return Ok(samples.as_chunks::<2>().0.iter().map(|sample| f32::from(i16::from_le_bytes(*sample)) / 32768.0).collect());
        }
        at = start.saturating_add(len).saturating_add(len & 1);
    }
    Err("fmt chunk and/or data chunk missing".into())
}

// ── the helper's side ───────────────────────────────────────────────────────

/// Windows on Intel and AMD, built with Microsoft's toolchain as the releases are (Cargo.toml).
#[cfg(all(windows, target_arch = "x86_64", target_env = "msvc"))]
mod engine {
    use std::path::Path;

    use transcribe_cpp::{Backend, Model, ModelOptions, RunOptions, Session, SessionOptions, TimestampKind};

    pub const LINKED: bool = true;

    pub struct Loaded(Session);

    impl Loaded {
        pub fn open(model: &Path) -> Result<Loaded, String> {
            transcribe_cpp::disable_logging();
            let opts = ModelOptions { backend: Backend::Cpu, ..Default::default() };
            let model = Model::load_with(model, &opts).map_err(|error| error.to_string())?;
            let threads = std::thread::available_parallelism().map_or(4, |n| n.get() / 2).clamp(2, 8) as i32;
            let session = model.session_with(&SessionOptions { n_threads: threads, ..Default::default() }).map_err(|error| error.to_string())?;
            Ok(Loaded(session))
        }

        /// The words and the language the engine names, if it does.
        pub fn read(&mut self, pcm: &[f32], lang: &str) -> Result<(String, String), String> {
            let language = Some(lang.to_string()).filter(|lang| !lang.is_empty() && lang != "auto");
            let opts = RunOptions { timestamps: TimestampKind::None, language, ..Default::default() };
            let result = self.0.run(pcm, &opts).map_err(|error| error.to_string())?;
            Ok((result.text, result.language.unwrap_or_default()))
        }
    }

    /// The engine ends its process when it fails: no Windows error box then.
    pub fn no_error_boxes() {
        #[link(name = "kernel32")]
        extern "system" {
            fn SetErrorMode(mode: u32) -> u32;
        }
        // SAFETY: sets a flag of this process. SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX.
        unsafe { SetErrorMode(0x0001 | 0x0002) };
    }
}

/// Every other build: never started there ([`runs_here`]).
#[cfg(not(all(windows, target_arch = "x86_64", target_env = "msvc")))]
mod engine {
    pub const LINKED: bool = false;

    pub struct Loaded;

    impl Loaded {
        pub fn open(_model: &std::path::Path) -> Result<Loaded, String> {
            Err("Offline dictation requires Windows.".into())
        }

        pub fn read(&mut self, _pcm: &[f32], _lang: &str) -> Result<(String, String), String> {
            Err("Offline dictation requires Windows.".into())
        }
    }

    pub fn no_error_boxes() {}
}

/// One phrase line, answered. The model is loaded when it isn't yet.
fn answer(loaded: &mut Option<engine::Loaded>, model: &Path, line: &str) -> Result<Value, String> {
    let phrase: Value = serde_json::from_str(line).map_err(|error| error.to_string())?;
    let audio = base64::engine::general_purpose::STANDARD.decode(phrase["audio"].as_str().unwrap_or_default()).map_err(|error| error.to_string())?;
    let pcm = wav_to_f32(&audio)?;
    if loaded.is_none() {
        *loaded = Some(engine::Loaded::open(model)?);
    }
    let engine = loaded.as_mut().ok_or(STOPPED)?;
    let (text, language) = engine.read(&pcm, phrase["lang"].as_str().unwrap_or_default())?;
    let text = if is_noise(&text) { "" } else { text.trim() };
    Ok(json!({"ok": true, "text": text, "language": language}))
}

/// Answer phrase after phrase until the backend closes the pipe or none came for `idle`.
fn serve(idle: Duration, mut answer: impl FnMut(&str) -> Value) {
    let (lines, inbox) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    while let Ok(line) = inbox.recv_timeout(idle) {
        if writeln!(std::io::stdout().lock(), "{}", answer(&line)).is_err() {
            break;
        }
    }
}

/// `dictate-offline <model>`: the helper's whole life.
pub fn child(model: &str) -> u8 {
    if !runs_here() {
        return 1;
    }
    engine::no_error_boxes();
    let model = Path::new(model);
    // Before the first phrase asks; a failure is told with that phrase, which tries again.
    let mut loaded = engine::Loaded::open(model).ok();
    serve(IDLE, |line| answer(&mut loaded, model, line).unwrap_or_else(|error| json!({"ok": false, "error": error})));
    0
}

#[cfg(test)]
pub(super) mod tests {
    use std::time::Instant;

    use super::*;

    fn wav(samples: &[i16]) -> Vec<u8> {
        let data_bytes = (samples.len() * 2) as u32;
        let mut out = b"RIFF".to_vec();
        out.extend((36 + data_bytes).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend(16u32.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(16_000u32.to_le_bytes());
        out.extend(32_000u32.to_le_bytes());
        out.extend(2u16.to_le_bytes());
        out.extend(16u16.to_le_bytes());
        out.extend(b"data");
        out.extend(data_bytes.to_le_bytes());
        for sample in samples {
            out.extend(sample.to_le_bytes());
        }
        out
    }

    #[test]
    fn wav_pcm_decodes_to_normalized_f32() {
        assert_eq!(wav_to_f32(&wav(&[0, 16384, -32768])).unwrap(), [0.0, 0.5, -1.0]);
        assert_eq!(wav_to_f32(&wav(&[])).unwrap(), Vec::<f32>::new());
        assert!(wav_to_f32(b"not audio").is_err());
    }

    #[test]
    fn half_installed_is_not_installed() {
        let dir = std::env::temp_dir().join(format!("ducky-parakeet-{}", crate::api::uuid4()));
        assert!(!installed_at(&dir));
    }

    #[test]
    fn the_engine_runs_only_where_every_instruction_is_there() {
        assert!(can_run(true, |_| true));
        for missing in NEEDED {
            assert!(!can_run(true, |feature| feature != missing), "{missing}");
        }
        assert!(!can_run(false, |_| true), "Windows ARM, Linux, Mac: not in the build");
        if cfg!(any(not(windows), target_arch = "aarch64")) {
            assert!(!runs_here());
        }
    }

    /// The engine must never be built for the build machine's own processor.
    #[test]
    fn the_build_options_are_fixed() {
        let config = include_str!("../../../../.cargo/config.toml");
        let line = config.lines().find(|line| line.starts_with("TRANSCRIBE_CMAKE_ARGS")).unwrap();
        for option in ["-DGGML_NATIVE=OFF", "-DGGML_AVX2=ON", "-DGGML_AVX512=OFF", "force = true"] {
            assert!(line.contains(option), "{option}");
        }
    }

    #[test]
    fn the_word_is_a_backend_command() {
        // The launcher is the backend too: it takes the word for a launch unless it is listed.
        assert!(crate::cli::is_command(WORD));
    }

    const ROLE: &str = "DUCKY_TEST_DICTATION_HELPER";

    /// Not a test of its own: the helper of the tests below, this program started once more.
    /// It answers with its process id; "die" ends it and "hang" keeps it silent. [`ROLE`] says
    /// after how many quiet milliseconds it ends.
    #[test]
    fn stand_in() {
        let Some(idle) = std::env::var(ROLE).ok().and_then(|idle| idle.parse().ok()) else { return };
        println!(); // the test runner has begun a line of its own
        serve(Duration::from_millis(idle), |line| {
            let phrase: Value = serde_json::from_str(line).unwrap();
            match phrase["audio"].as_str() {
                Some("die") => std::process::abort(),
                Some("hang") => std::thread::sleep(Duration::from_secs(600)),
                _ => {}
            }
            json!({"ok": true, "text": std::process::id().to_string(), "language": ""})
        });
        std::process::exit(0);
    }

    fn helper_for(idle_ms: u32) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "voice::parakeet::tests::stand_in", "--nocapture"]).env(ROLE, idle_ms.to_string());
        command
    }

    pub fn helper() -> Command {
        helper_for(600_000)
    }

    async fn say(host: &Host, what: &str) -> Result<String, String> {
        host.ask(helper(), &json!({"audio": what})).await.map(|answer| answer["text"].as_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn one_helper_takes_phrase_after_phrase() {
        let host = Host::new(Duration::from_secs(30));
        host.warm(helper());
        let first = say(&host, "hi").await.unwrap();
        assert_eq!(say(&host, "hi").await.unwrap(), first);
        assert_ne!(first, std::process::id().to_string(), "the engine never runs in the backend");
    }

    #[tokio::test]
    async fn a_helper_without_phrases_ends_and_the_next_phrase_starts_one() {
        let host = Host::new(Duration::from_secs(30));
        let hi = json!({"audio": "hi"});
        let first = host.ask(helper_for(300), &hi).await.unwrap();
        let quiet = Instant::now();
        while host.helper.lock().await.as_mut().is_some_and(Helper::running) {
            assert!(quiet.elapsed() < Duration::from_secs(20), "still running");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_ne!(host.ask(helper(), &hi).await.unwrap(), first);
    }

    #[tokio::test]
    async fn a_helper_that_dies_costs_only_its_phrase() {
        let host = Host::new(Duration::from_secs(30));
        let first = say(&host, "hi").await.unwrap();
        assert_eq!(say(&host, "die").await.unwrap_err(), STOPPED);
        assert_ne!(say(&host, "hi").await.unwrap(), first);
    }

    #[tokio::test]
    async fn a_helper_that_hangs_is_ended_and_replaced() {
        let host = Host::new(Duration::from_secs(5));
        let first = say(&host, "hi").await.unwrap();
        assert_eq!(say(&host, "hang").await.unwrap_err(), "it took too long");
        assert_ne!(say(&host, "hi").await.unwrap(), first);
    }

    #[tokio::test]
    async fn ending_never_waits_for_a_phrase() {
        let host = Host::new(Duration::from_secs(60));
        let first = say(&host, "hi").await.unwrap();
        let started = Instant::now();
        // The second phrase waits its turn behind the hanging one; both hear the end.
        let (hung, queued, ()) = tokio::join!(say(&host, "hang"), say(&host, "hi"), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            host.end();
        });
        assert_eq!((hung.unwrap_err().as_str(), queued.unwrap_err().as_str()), (STOPPED, STOPPED));
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_ne!(say(&host, "hi").await.unwrap(), first);
    }

    #[test]
    #[ignore = "requires local parakeet-ultra-Q4_K_M.gguf via DUCKY_TEST_PARAKEET_MODEL and DUCKY_TEST_WAV"]
    fn real_parakeet_model_transcribes_fast() {
        let path = |name: &str| PathBuf::from(std::env::var(name).unwrap_or_else(|_| panic!("{name}")));
        let pcm = wav_to_f32(&std::fs::read(path("DUCKY_TEST_WAV")).expect("read wav")).expect("decode wav");
        let started = Instant::now();
        let mut loaded = engine::Loaded::open(&path("DUCKY_TEST_PARAKEET_MODEL")).expect("load");
        let load = started.elapsed();
        for lang in ["fr", "auto"] {
            let started = Instant::now();
            let (text, language) = loaded.read(&pcm, lang).expect("transcribe");
            println!("audio={:.2}s load={load:?} {lang}={:?} language={language:?} text={text:?}", pcm.len() as f64 / 16_000.0, started.elapsed());
            assert!(!text.is_empty(), "expected non-empty transcript");
        }
    }
}
