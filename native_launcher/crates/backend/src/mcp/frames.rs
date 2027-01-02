//! The app's own channel for agents' relays (`Ducky-Backend mcp`): the length-prefixed JSON
//! frames the Python tool server speaks ([`super::passthrough`]), on 127.0.0.1. Not HTTP: an
//! antivirus that scans web traffic (AVG, Dec 2026) rewrote the answers of `/mcp` between
//! Ducky's own programs, and no agent could read one.
//!
//! A link starts with `{"op": "hello", "token", "identity"}` and is one agent's session. Its
//! calls run side by side and answer by their id, and the session's notifications go down the
//! same link. A closed link ends the session and drops what still runs for it.

use std::io;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

use super::passthrough::{frame_bytes, megabytes, read_frame_within, write_frame};

/// The biggest frame either side takes: an answer full of pictures passes, a broken length
/// never asks for all of the PC's memory.
pub const MAX: usize = 512 * 1024 * 1024;
/// A caller that has not shown the token yet gets this much, and this long.
const HELLO_MAX: usize = 1024 * 1024;
const HELLO_WAIT: Duration = Duration::from_secs(10);

/// One agent's session: a message in, its answer out (None for a notification).
pub type Handle = Arc<dyn Fn(Value) -> BoxFuture<'static, Option<Value>> + Send + Sync>;
/// Opens a session for an identity; its notifications go to the sender.
pub type Open = Arc<dyn Fn(Value, mpsc::UnboundedSender<Value>) -> BoxFuture<'static, Option<Handle>> + Send + Sync>;

/// Take links on a free port of this PC only: the port, and the task that holds it and every
/// link. `known` says whether a hello's token is right.
pub async fn listen(known: fn(&str) -> bool, open: Open, max: usize) -> io::Result<(u16, JoinHandle<()>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let held = tokio::spawn(async move {
        let mut links = JoinSet::new();
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    links.spawn(serve(stream, known, Arc::clone(&open), max));
                }
                // The PC is out of sockets for a moment: the port stays.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
            while links.try_join_next().is_some() {}
        }
    });
    Ok((port, held))
}

/// One link, until it closes or says `bye`. A wrong token hears nothing.
async fn serve(stream: TcpStream, known: fn(&str) -> bool, open: Open, max: usize) {
    let _ = stream.set_nodelay(true);
    let (mut read, mut write) = stream.into_split();
    let Ok(Ok(hello)) = tokio::time::timeout(HELLO_WAIT, read_frame_within(&mut read, HELLO_MAX)).await else { return };
    if hello["op"] != "hello" || !known(hello["token"].as_str().unwrap_or_default()) {
        return;
    }
    // Before the session: opening it can wait for the Python tool server as long as the
    // relay waits for this.
    if write_frame(&mut write, &json!({"op": "hello_ok"})).await.is_err() {
        return;
    }
    let (out, mut waiting) = mpsc::unbounded_channel::<Value>();
    // Dropped with this function: the writer and every call still running end with the link.
    let mut running = JoinSet::new();
    running.spawn(async move {
        while let Some(msg) = waiting.recv().await {
            if write.write_all(&framed(msg, max)).await.is_err() {
                return;
            }
        }
    });
    let identity = hello.get("identity").filter(|who| who.is_object()).cloned().unwrap_or_else(|| json!({}));
    let Some(handle) = open(identity, out.clone()).await else { return };
    while let Ok(frame) = read_frame_within(&mut read, max).await {
        while running.try_join_next().is_some() {}
        let msg = match frame["op"].as_str() {
            Some("mcp") => frame,
            Some("cancel") => json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": frame["id"]}}),
            Some("bye") => return,
            _ => continue,
        };
        let (id, work, out) = (msg["id"].clone(), handle(msg), out.clone());
        running.spawn(async move {
            // A call that breaks still answers: its agent would wait for ever.
            let answer = AssertUnwindSafe(work).catch_unwind().await.unwrap_or_else(|_| Some(failed(&id, "Ducky hit an error while this call ran, so it may not have finished. Check whether it took effect.")));
            if let Some(answer) = answer {
                let _ = out.send(answer);
            }
        });
    }
}

fn failed(id: &Value, why: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": why}})
}

/// `msg` as a frame. One the other side would refuse, closing the link for every call on it,
/// goes as an error for its own call.
fn framed(msg: Value, max: usize) -> Vec<u8> {
    let wrapped = |mut msg: Value, max: usize| {
        msg["op"] = json!("mcp");
        frame_bytes(&msg, max)
    };
    let id = msg["id"].clone();
    wrapped(msg, max).unwrap_or_else(|size| {
        let why = format!("This call ran, but its answer is {}, more than the {} Ducky hands an agent at once. Ask for less.", megabytes(size), megabytes(max));
        wrapped(failed(&id, &why), usize::MAX).unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::super::passthrough::{read_frame, Gone, Upstream};
    use super::*;

    fn known(token: &str) -> bool {
        token == "right"
    }

    /// An app whose calls do what their `name` says.
    fn open() -> Open {
        let three = Arc::new(tokio::sync::Barrier::new(3));
        Arc::new(move |identity, notify| {
            let three = Arc::clone(&three);
            async move {
                let handle: Handle = Arc::new(move |msg: Value| {
                    let (identity, notify, three) = (identity.clone(), notify.clone(), Arc::clone(&three));
                    async move {
                        let id = msg.get("id")?.clone();
                        let result = match msg["params"]["name"].as_str().unwrap_or_default() {
                            "who" => identity,
                            // Answers once three of these run at the same time.
                            "meet" => {
                                three.wait().await;
                                json!("met")
                            }
                            "slow" => {
                                tokio::time::sleep(Duration::from_millis(400)).await;
                                json!("slow")
                            }
                            "big" => json!("x".repeat(20 * 1024 * 1024)),
                            "note" => {
                                let _ = notify.send(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
                                json!("noted")
                            }
                            "broken" => panic!("a call that breaks"),
                            _ => json!("quick"),
                        };
                        Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
                    }
                    .boxed()
                });
                Some(handle)
            }
            .boxed()
        })
    }

    fn hello(token: &str) -> Value {
        json!({"op": "hello", "token": token, "identity": {"conv_id": "c1"}})
    }

    async fn call(link: &Upstream, id: u64, name: &str) -> Value {
        link.request(&json!(id), "tools/call", &json!({"name": name})).await.unwrap()
    }

    #[tokio::test]
    async fn calls_run_side_by_side_and_answer_by_their_id() {
        let (port, _held) = listen(known, open(), MAX).await.unwrap();
        let link = Upstream::join("127.0.0.1", port, hello("right"), MAX).await.unwrap();
        assert_eq!(call(&link, 1, "who").await["result"], json!({"conv_id": "c1"}));
        // No clock: a busy machine is slow, not wrong. One after the other, none of these ends.
        let all = async {
            tokio::join!(call(&link, 2, "meet"), call(&link, 3, "meet"), async {
                let quick = call(&link, 4, "quick").await;
                (quick, call(&link, 5, "meet").await)
            })
        };
        let (one, two, (quick, three)) = tokio::time::timeout(Duration::from_secs(60), all).await.expect("side by side, the quick one not behind the others");
        assert_eq!((&one["id"], &two["id"], &three["id"]), (&json!(2), &json!(3), &json!(5)));
        assert_eq!((&one["result"], &quick["result"]), (&json!("met"), &json!("quick")));
    }

    #[tokio::test]
    async fn a_20_mb_answer_arrives_and_one_too_big_ends_only_its_own_call() {
        let (port, _held) = listen(known, open(), MAX).await.unwrap();
        let link = Upstream::join("127.0.0.1", port, hello("right"), MAX).await.unwrap();
        assert_eq!(call(&link, 1, "big").await["result"].as_str().unwrap().len(), 20 * 1024 * 1024);

        let small = 1024 * 1024;
        let (port, _held) = listen(known, open(), small).await.unwrap();
        let link = Upstream::join("127.0.0.1", port, hello("right"), small).await.unwrap();
        let (slow, big) = tokio::join!(call(&link, 1, "slow"), call(&link, 2, "big"));
        let why = big["error"]["message"].as_str().unwrap();
        assert!(why.contains("This call ran") && why.contains("20.0 MB") && why.contains("1.0 MB"), "{why}");
        assert_eq!(slow["result"], "slow", "the other call on the link still answers");
        let sent = link.request(&json!(3), "tools/call", &json!({"name": "x".repeat(small)})).await.unwrap();
        assert!(sent["error"]["message"].as_str().unwrap().contains("did not run"), "{sent}");
        assert_eq!(call(&link, 4, "quick").await["result"], "quick");
    }

    #[tokio::test]
    async fn a_wrong_token_and_a_web_page_hear_nothing() {
        let (port, _held) = listen(known, open(), MAX).await.unwrap();
        assert!(Upstream::join("127.0.0.1", port, hello("wrong"), MAX).await.is_err());
        for said in [frame_bytes(&hello("wrong"), MAX).unwrap(), frame_bytes(&json!({"op": "mcp", "id": 1, "method": "ping"}), MAX).unwrap(), b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_vec()] {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            stream.write_all(&said).await.unwrap();
            let heard = tokio::time::timeout(Duration::from_secs(3), read_frame(&mut stream)).await.expect("closed at once");
            assert!(heard.is_err(), "{heard:?}");
        }
    }

    #[tokio::test]
    async fn a_note_comes_down_the_link_and_a_broken_call_answers() {
        let (port, held) = listen(known, open(), MAX).await.unwrap();
        let link = Upstream::join("127.0.0.1", port, hello("right"), MAX).await.unwrap();
        let mut notes = link.notes.subscribe();
        assert_eq!(call(&link, 1, "note").await["result"], "noted");
        assert_eq!(notes.recv().await.unwrap()["method"], "notifications/tools/list_changed");
        assert!(call(&link, 2, "broken").await["error"]["message"].as_str().unwrap().contains("may not have finished"));

        // The app goes away: the call it ran is cut, the next one is never sent.
        let (slow, params) = (json!(3), json!({"name": "slow"}));
        let (cut, ()) = tokio::join!(link.request(&slow, "tools/call", &params), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            held.abort();
        });
        assert_eq!(cut, Err(Gone::Cut));
        assert_eq!(link.request(&json!(4), "ping", &json!({})).await, Err(Gone::Unsent));
    }
}
