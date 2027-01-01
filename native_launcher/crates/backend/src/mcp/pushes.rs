//! Epic's `PushChanges` and `StartSession`, one at a time and shared by the chats.
//!
//! A full push takes 4 to 6 minutes on a big island. With the limit of a quick call Ducky gave
//! up on it after one or two, its agent read "busy" and pushed again behind the first (Jan 1
//! 2027: 77 times in a day). Here it runs on its own task until UEFN answers
//! ([`RUN_LIMIT_S`]). Each caller waits for it at most [`WAIT`]; the same chat asking again
//! waits for the same push and sends no second one.
//!
//! A push that already runs does not hold what another chat changed since. That chat gets the
//! next push, together with everybody else who asks until it starts. A session that is already
//! starting is the one a second start gets.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::watch;

use super::nested;
use crate::bridge::gateway;

/// How long UEFN may take for one of them before its callers hear what holds it.
pub const RUN_LIMIT_S: f64 = 1200.0;
/// How long one call waits: under the 300 s of a slow editor call, so it never reads as stuck.
pub const WAIT: Duration = Duration::from_secs(285);
/// How long an answer is kept for a chat that stopped waiting for it.
const KEPT: Duration = Duration::from_secs(600);

pub type Answer = Result<String, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Push,
    Start,
}

impl Kind {
    /// Which of them an Epic call is; None: any other call.
    pub fn of(tool: &str, arguments: &Value) -> Option<Kind> {
        if tool != "call_tool" {
            return None;
        }
        let words = gateway::words(&gateway::split_epic_call(arguments).1);
        match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["push", "changes"] => Some(Kind::Push),
            ["start" | "launch", "session"] => Some(Kind::Start),
            _ => None,
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Kind::Push => "push to the play session",
            Kind::Start => "start of the play session",
        }
    }
}

/// One push or start, for every chat that waits for it.
struct Job {
    kind: Kind,
    /// The editor and the arguments: another verse-only choice is another push.
    call: String,
    /// The chats that asked and have not heard the answer.
    owed: Mutex<BTreeSet<String>>,
    started: OnceLock<Instant>,
    ended: OnceLock<Instant>,
    done: watch::Sender<Option<Answer>>,
}

impl Job {
    fn open(&self) -> bool {
        self.ended.get().is_none()
    }

    async fn answer(&self) -> Answer {
        let mut seen = self.done.subscribe();
        loop {
            let now = seen.borrow_and_update().clone();
            if let Some(answer) = now {
                return answer;
            }
            if seen.changed().await.is_err() {
                return Err(stopped(self.kind));
            }
        }
    }

    /// What a caller hears that waited its whole time.
    fn still(&self) -> String {
        let what = self.kind.noun();
        let now = match self.started.get() {
            Some(at) => format!("The {what} still runs in UEFN ({:.0} s so far, a big island takes 4 to 6 minutes). Nothing is wrong.", at.elapsed().as_secs_f64()),
            None => format!("Your {what} waits until the one before it has ended."),
        };
        let message = format!("{now} Do work that needs no UEFN, then send the same call again: it waits for this one and starts no second one.");
        json!({"ok": true, "done": false, "still_running": true, "message": message}).to_string()
    }

    /// `said` for a chat that asked while the job already ran, `ago` after its start.
    fn told_late(&self, ago: Duration, said: &str) -> String {
        let note = match self.kind {
            Kind::Push => format!("this push began {:.0} s before this call. What was changed since then is not in it: push again only for that.", ago.as_secs_f64()),
            Kind::Start => "the session was already starting: this is that start's answer.".to_string(),
        };
        format!("[Ducky: {note}]\n{said}")
    }
}

fn stopped(kind: Kind) -> String {
    format!("The {} stopped inside Ducky before UEFN answered. Look at GetSessionStatus, then send it once more.", kind.noun())
}

/// Ends its job also when the work panicked: nobody waits for it for good.
struct Ends(Arc<Job>);

impl Drop for Ends {
    fn drop(&mut self) {
        if self.0.ended.set(Instant::now()).is_ok() {
            self.0.done.send_replace(Some(Err(stopped(self.0.kind))));
        }
    }
}

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

/// The pushes and starts of one editor, in the order they were asked for.
/// ponytail: one line for every editor; a PC runs one UEFN.
#[derive(Default)]
struct Line {
    jobs: Mutex<Vec<Arc<Job>>>,
    turn: Arc<tokio::sync::Mutex<()>>,
}

static LINE: LazyLock<Line> = LazyLock::new(Line::default);

impl Line {
    /// The job `chat` waits for, and whether it is a new one: what it asked for before and never
    /// heard the end of, else one that has not started, else its own.
    fn join(&self, kind: Kind, call: String, chat: &str) -> (Arc<Job>, bool) {
        let mut jobs = locked(&self.jobs);
        jobs.retain(|job| job.ended.get().is_none_or(|at| at.elapsed() < KEPT && !locked(&job.owed).is_empty()));
        let same = |job: &&Arc<Job>| job.kind == kind && job.call == call;
        let asked_before = jobs.iter().filter(same).find(|job| locked(&job.owed).contains(chat));
        let shared = || jobs.iter().filter(same).find(|job| job.open() && (kind == Kind::Start || job.started.get().is_none()));
        if let Some(job) = asked_before.or_else(shared) {
            locked(&job.owed).insert(chat.to_string());
            return (Arc::clone(job), false);
        }
        let owed = Mutex::new(BTreeSet::from([chat.to_string()]));
        let job = Arc::new(Job { kind, call, owed, started: OnceLock::new(), ended: OnceLock::new(), done: watch::Sender::new(None) });
        jobs.push(Arc::clone(&job));
        (job, true)
    }

    /// `work`'s answer, or that of the job this chat joins instead (`work` is then never run);
    /// past `wait` that it still runs.
    async fn ask(&self, kind: Kind, call: String, chat: &str, wait: Duration, work: impl Future<Output = Answer> + Send + 'static) -> Answer {
        let (job, new) = self.join(kind, call, chat);
        if new {
            let (job, turn) = (Arc::clone(&job), Arc::clone(&self.turn));
            tokio::spawn(async move {
                let _turn = turn.lock().await;
                let ends = Ends(Arc::clone(&job));
                let _ = job.started.set(Instant::now());
                let answer = work.await;
                let _ = job.ended.set(Instant::now());
                job.done.send_replace(Some(answer));
                drop(ends);
            });
        }
        let ran_before = job.started.get().filter(|_| !new).map(Instant::elapsed);
        let Ok(answer) = tokio::time::timeout(wait, job.answer()).await else { return Ok(job.still()) };
        locked(&job.owed).remove(chat);
        match ran_before {
            Some(ago) => answer.map(|said| job.told_late(ago, &said)),
            None => answer,
        }
    }

    fn running_line(&self) -> Option<String> {
        let jobs = locked(&self.jobs);
        let (job, at) = jobs.iter().filter(|job| job.open()).find_map(|job| job.started.get().map(|at| (job, at)))?;
        Some(format!("A {} has been running in UEFN for {:.0} s and holds the editor: wait for it.", job.kind.noun(), at.elapsed().as_secs_f64()))
    }
}

/// What runs in UEFN now, for another call that got no answer meanwhile.
pub fn running_line() -> Option<String> {
    LINE.running_line()
}

/// An Epic call that is a push or a session start ([`Kind::of`]), for the calling chat.
pub async fn shared(kind: Kind, server: String, url: String, tool: String, arguments: Value) -> Answer {
    let chat = nested::current_chat();
    let call = format!("{url} {}", crate::bridge::listener::canonical(&gateway::split_epic_call(&arguments).2));
    let asker = chat.clone();
    let work = async move {
        let push = nested::pool().call_tool(&server, &url, &tool, &arguments, true, Some(RUN_LIMIT_S));
        nested::as_chat(asker, Box::pin(push)).await
    };
    LINE.ask(kind, call, &chat, WAIT, work).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    const SHORT: Duration = Duration::from_millis(60);
    const LONG: Duration = Duration::from_secs(20);

    /// A UEFN that answers a push each time the test lets one go.
    #[derive(Clone)]
    struct Uefn {
        sent: Arc<AtomicUsize>,
        go: Arc<Semaphore>,
    }

    impl Uefn {
        fn new() -> Uefn {
            Uefn { sent: Arc::default(), go: Arc::new(Semaphore::new(0)) }
        }

        fn push(&self) -> impl Future<Output = Answer> + Send + 'static {
            let own = self.clone();
            async move {
                let n = own.sent.fetch_add(1, Ordering::SeqCst) + 1;
                own.go.acquire().await.expect("open").forget();
                Ok(format!("pushed {n}"))
            }
        }

        fn sent(&self) -> usize {
            self.sent.load(Ordering::SeqCst)
        }

        async fn has(&self, n: usize) {
            while self.sent() < n {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    }

    fn ask(line: &Arc<Line>, uefn: &Uefn, kind: Kind, chat: &'static str) -> tokio::task::JoinHandle<Answer> {
        let (line, work) = (Arc::clone(line), uefn.push());
        tokio::spawn(async move { line.ask(kind, "editor {}".into(), chat, LONG, work).await })
    }

    /// Until `n` chats wait in `line`.
    async fn waiting(line: &Line, n: usize) {
        while locked(&line.jobs).iter().map(|job| locked(&job.owed).len()).sum::<usize>() < n {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[test]
    fn a_push_and_a_session_start_are_told_from_every_other_call() {
        let call = |name: &str| Kind::of("call_tool", &json!({"tool_name": name, "arguments": {}}));
        assert_eq!(call("PushChanges"), Some(Kind::Push));
        assert_eq!(call("LiveEdit.SessionToolset.PushChanges"), Some(Kind::Push));
        assert_eq!(call("StartSession"), Some(Kind::Start));
        for other in ["GetSessionStatus", "StartGame", "EndSession", "PushVerse", "execute_python", ""] {
            assert_eq!(call(other), None, "{other}");
        }
        assert_eq!(Kind::of("describe_tools", &json!({"tool_name": "PushChanges"})), None);
        // A push is a slow call: the stuck watch and the guard behind it wait longer than we do.
        let push = json!({"tool_name": "PushChanges"});
        assert!(gateway::epic_tool_heavy("call_tool", &push));
        assert!(WAIT.as_secs_f64() < nested::epic_call_limit(true) && RUN_LIMIT_S > 600.0);
    }

    #[tokio::test]
    async fn chats_that_push_while_one_runs_share_the_next_push() {
        let (line, uefn) = (Arc::new(Line::default()), Uefn::new());
        let first = ask(&line, &uefn, Kind::Push, "a");
        uefn.has(1).await;
        let (second, third) = (ask(&line, &uefn, Kind::Push, "b"), ask(&line, &uefn, Kind::Push, "c"));
        waiting(&line, 3).await;
        assert_eq!(uefn.sent(), 1, "UEFN does one at a time");
        uefn.go.add_permits(1);
        assert_eq!(first.await.unwrap(), Ok("pushed 1".into()));
        uefn.has(2).await;
        uefn.go.add_permits(1);
        // Both hold their own changes: neither hears that something is missing.
        assert_eq!((second.await.unwrap(), third.await.unwrap()), (Ok("pushed 2".into()), Ok("pushed 2".into())));
        assert_eq!(uefn.sent(), 2, "three pushes asked for, two sent");
        assert!(line.running_line().is_none());
    }

    #[tokio::test]
    async fn a_chat_that_stopped_waiting_gets_the_same_pushs_answer_and_sends_no_second_one() {
        let (line, uefn) = (Arc::new(Line::default()), Uefn::new());
        let asked = || line.ask(Kind::Push, "editor {}".into(), "a", SHORT, uefn.push());
        let still: Value = serde_json::from_str(&asked().await.unwrap()).unwrap();
        assert_eq!((&still["ok"], &still["done"], &still["still_running"]), (&json!(true), &json!(false), &json!(true)));
        assert!(still["message"].as_str().unwrap().contains("send the same call again"), "{still}");
        assert!(line.running_line().unwrap().starts_with("A push to the play session has been running in UEFN for"));
        // It waits again, and the push ends while nobody waits.
        asked().await.unwrap();
        uefn.go.add_permits(1);
        while locked(&line.jobs)[0].open() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let said = asked().await.unwrap();
        assert!(said.ends_with("\npushed 1") && said.contains("What was changed since then is not in it"), "{said}");
        assert_eq!(uefn.sent(), 1);
        // Heard: the next one is a new push.
        asked().await.unwrap();
        assert_eq!(uefn.sent(), 2);
    }

    #[tokio::test]
    async fn a_second_session_start_gets_the_one_that_already_runs() {
        let (line, uefn) = (Arc::new(Line::default()), Uefn::new());
        let first = ask(&line, &uefn, Kind::Start, "a");
        uefn.has(1).await;
        let second = ask(&line, &uefn, Kind::Start, "b");
        waiting(&line, 2).await;
        uefn.go.add_permits(1);
        assert_eq!(first.await.unwrap(), Ok("pushed 1".into()));
        assert!(second.await.unwrap().unwrap().contains("already starting"));
        assert_eq!(uefn.sent(), 1);
    }

    #[tokio::test]
    async fn work_that_breaks_ends_for_everyone_and_the_next_push_runs() {
        let line = Arc::new(Line::default());
        let broken = line.ask(Kind::Push, "editor {}".into(), "a", LONG, async { panic!("a broken push") }).await;
        assert!(broken.unwrap_err().contains("stopped inside Ducky"));
        assert_eq!(line.ask(Kind::Push, "editor {}".into(), "a", LONG, async { Ok("pushed".into()) }).await, Ok("pushed".into()));
    }
}
