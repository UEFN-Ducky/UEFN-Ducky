//! A lead's urgent word to a member that works (`ducky_agent_send(urgent=true)`).
//!
//! It is mail like any other, so a restart or a turn's end never loses it, and it is held for
//! the running turn as well (`steer::Inbox::post_lead`): the agent reads it at its next step
//! as a message of its own. An agent that can't take one, or did not get to it within
//! [`READ_LIMIT`], is stopped and starts again with it. The word is also put on top of the
//! member's sub plan, which every later turn and fresh session starts from. The lead hears
//! once what became of it: in the call's answer, or as a notice when that took longer.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::broker::{self, Envelope, Send};
use super::orchestrator::Teams;
use super::{deliver, seats, tools};
use crate::agent::plans::rules::{self, NodeEdit};
use crate::agent::plans::store::{cap_notes, edit_step, load_plan, push_plan_updated};
use crate::agent::plans::team::chat;
use crate::agent::plans::tree::{flatten, id as node_id, new_id, nodes_of, s};
use crate::agent::turn::agents::{chat_meta, sender_label};
use crate::agent::turn::keeper::{full_body, work_by_member, FULL_NOTES};
use crate::agent::turn::state::RUNS;
use crate::api::Api;
use crate::panel_chats::steer::STEER;
use crate::store::now;
use crate::store::pyjson::truthy;

pub const NOT_THE_LEAD: &str = "Not sent: urgent is for a group leader writing to a member of its own team. Leave urgent out, \
or, on a team plan, end your turn with one line: BLOCKED: <what your lead must know>.";
/// How long the lead's call waits to say the member has read it.
const ANSWER_WAIT: Duration = Duration::from_secs(20);
/// A member that has not read it by then is stopped and starts again with it.
const READ_LIMIT: Duration = Duration::from_secs(180);
/// ponytail: past this nobody follows it any more; the mail itself still waits for the chat.
const GIVE_UP: Duration = Duration::from_secs(1800);
const POLL: Duration = Duration::from_millis(500);

/// What became of the word.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Heard {
    /// The member has it: read while it worked, or the start of its next turn.
    Read,
    /// Its turn was stopped for it, and the next one starts with it.
    Restarted,
    /// The person (or `ducky_agent_stop`) stopped the member before it read it.
    Dropped,
    Waits,
}

fn steer() -> std::sync::MutexGuard<'static, crate::panel_chats::steer::Inbox> {
    STEER.lock().unwrap_or_else(|e| e.into_inner())
}

/// `ducky_agent_send(urgent=true)`: `me` (the lead) to its member `target`. `who` is the calling
/// chat's own identity: no chat speaks as a lead it is not.
pub(super) async fn send(api: &Arc<Api>, teams: &Teams, me: &str, target: &str, text: &str, who: &Value, root: &str) -> tools::Out {
    let caller = tools::caller(who);
    if !teams.leads_receiver(me, target) || (!caller.is_empty() && caller != me) {
        return Ok(json!({"status": "not_sent", "sender": me, "reason": NOT_THE_LEAD}));
    }
    let mail = broker::shared(api).await?;
    let id = new_id(12);
    let words = words(api, me, target, text).await;
    // Held before it is mailed: a turn that ends in between finds only the mail.
    let working = RUNS.is_running(target) && !RUNS.is_stopping(target);
    if working {
        steer().post_lead(target, &id, &words, now());
    }
    let msg = Send { sender: me, receiver: target, body: text, expect_reply: false, response_id: "", id: &id, urgent: true };
    let sent = mail.send(teams, msg, now()).await;
    let refused = match &sent {
        Ok(out) => truthy(&out["not_sent"]),
        Err(_) => true,
    };
    if refused {
        steer().post(target, &id, "", true, now()); // out of the queue again
        let mut out = sent?;
        out["status"] = json!("not_sent");
        out["sender"] = json!(me);
        return Ok(out);
    }
    if working {
        crate::panel_chats::send::past_the_helpers(target).await;
    } else {
        // Its turn starts with the mail, before the plan's change below could start one.
        deliver::deliver(api, target).await;
    }
    // A failed note never fails the send.
    let _ = seats::post(api, me, target, text).await;
    let kept = keep_in_plan(api, me, target, text, root).await;

    let (told, answer) = tokio::sync::oneshot::channel();
    let (api2, lead, member) = (Arc::clone(api), me.to_string(), target.to_string());
    tokio::spawn(async move {
        let heard = follow(&api2, &member, &id, &words, READ_LIMIT).await;
        // The call has answered without it: the lead hears it on its own.
        if let Err(heard) = told.send(heard) {
            tell_lead(&api2, &lead, &member, heard).await;
        }
    });
    let heard = tokio::time::timeout(ANSWER_WAIT, answer).await.ok().and_then(Result::ok);
    let mut out = json!({"status": "sent", "sender": me, "queued_for": target, "read": matches!(heard, Some(Heard::Read | Heard::Restarted)), "kept_in_plan": kept.is_ok_and(|step| step)});
    out["note"] = json!(match heard {
        Some(Heard::Read) => "It has your message and changes course now. Nothing more to send.",
        Some(Heard::Restarted) => "Its turn was stopped and starts again with your message. Nothing more to send.",
        Some(Heard::Dropped) => DROPPED,
        Some(Heard::Waits) | None => "It reads your message at its next step. Ducky tells you once it has; unread for 3 minutes, it is stopped and starts again with it. Don't send it again.",
    });
    Ok(out)
}

const DROPPED: &str = "It was stopped before it read it. On a team plan its sub plan holds your message: change one of its points to start it again.";

/// The message as the member reads it.
async fn words(api: &Api, me: &str, target: &str, text: &str) -> String {
    let (title, agent) = chat_meta(api, me).await;
    let e = Envelope {
        id: String::new(), sender_conv_id: me.into(), receiver_conv_id: target.into(), body: text.into(), response_id: String::new(),
        is_notice: false, enqueued_at: 0.0, is_report: false, fyi: false, redelivery: false, urgent: true,
    };
    deliver::format_envelope(&e, &title, &agent, true)
}

/// Until the member has the word: read, or its mail taken by the turn it starts.
async fn follow(api: &Arc<Api>, member: &str, id: &str, words: &str, limit: Duration) -> Heard {
    let Ok(mail) = broker::shared(api).await else { return Heard::Waits };
    let (start, mut stopped) = (Instant::now(), false);
    while start.elapsed() < GIVE_UP {
        let waits = mail.pending(member).await.iter().any(|e| e.id == id);
        if steer().was_delivered(member, id) {
            if waits {
                let _ = mail.ack(member, &[id.to_string()]).await;
            }
            return if stopped { Heard::Restarted } else { Heard::Read };
        }
        if !waits {
            return Heard::Dropped;
        }
        if !RUNS.is_running(member) {
            deliver::kick(member);
        } else if RUNS.is_stopping(member) {
            stopped = true;
        } else if start.elapsed() >= limit && !stopped {
            stopped = RUNS.cancel(member, false);
        } else {
            // Also for a turn something else started meanwhile.
            steer().post_lead(member, id, words, now());
        }
        tokio::time::sleep(POLL).await;
    }
    Heard::Waits
}

async fn tell_lead(api: &Api, lead: &str, member: &str, heard: Heard) {
    let (title, agent) = chat_meta(api, member).await;
    let who = sender_label(member, &title, &agent);
    let said = match heard {
        Heard::Read => "has read your urgent message and changes course now. Nothing to do.".to_string(),
        Heard::Restarted => "did not get to your urgent message, so its turn was stopped and starts again with it. Nothing to do.".to_string(),
        Heard::Dropped => format!("does not have your urgent message. {DROPPED}"),
        Heard::Waits => return,
    };
    if let Ok(mail) = broker::shared(api).await {
        let _ = mail.notice(member, lead, &format!("[ducky:agent-notice] {who} {said}"), now()).await;
    }
}

/// The word on top of the member's open sub plan. Ok(false): the lead has no plan with one.
async fn keep_in_plan(api: &Arc<Api>, lead: &str, member: &str, text: &str, root: &str) -> Result<bool, String> {
    let Some(plan) = load_plan(api, lead, root).await?.map(Value::Object) else { return Ok(false) };
    if matches!(s(&plan["status"]).as_str(), "archived" | "finished" | "completed") {
        return Ok(false);
    }
    let mut section = None;
    for (owner, work) in work_by_member(&plan) {
        // A group's sub plan is its leader's work.
        if owner == member || chat(api, &owner).await.is_some_and(|c| truthy(&c["is_group"]) && s(&c["leader_conv_id"]) == member) {
            section = work.section.as_ref().map(node_id);
            break;
        }
    }
    let Some(step) = section else { return Ok(false) };
    let note = lead_note(text, now());
    let (api2, id2, root2) = (Arc::clone(api), step.clone(), root.to_string());
    let plan = edit_step(api, lead, &step, "", root, move |mut doc, actor| async move {
        let node = flatten(nodes_of(&Value::Object(doc.clone()))).into_iter().find(|n| node_id(n) == id2).cloned().ok_or("node not found")?;
        let held = s(&node["body_markdown"]).trim().to_string();
        let root3 = root2.clone();
        let whole = tokio::task::spawn_blocking(move || full_body(&node, &root3)).await.map_err(|e| e.to_string())?;
        let text = format!("{note}\n\n{whole}").trim().to_string();
        // Notes cut to a file that can't be read here stay as they are, under the note.
        let body = if whole == held && held.contains(FULL_NOTES) { text } else { cap_notes(&api2, &doc, &id2, &text, &root2).await? };
        rules::update_node(&mut doc, &id2, &NodeEdit { body_markdown: Some(body), ..NodeEdit::default() }, &actor, false, now())?;
        Ok(doc)
    })
    .await?;
    push_plan_updated(api, &plan);
    Ok(true)
}

fn lead_note(text: &str, at: f64) -> String {
    format!("**From your lead, {} UTC (where it differs from the text below, this counts):** {}", crate::tools::panel::plans::utc_minute(at), text.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn team() -> Teams {
        Teams::from_chats(&[
            json!({"id": "g", "is_group": true, "leader_conv_id": "lead", "group_members": [{"member_conv_id": "lead"}, {"member_conv_id": "m"}, {"member_conv_id": "m2"}]}),
            json!({"id": "lead"}),
            json!({"id": "m"}),
            json!({"id": "m2"}),
        ])
    }

    fn api() -> (Arc<Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-urgent-{}", crate::api::uuid4()));
        (Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new()), dir)
    }

    #[tokio::test]
    async fn only_the_members_own_lead_sends_urgent() {
        let (api, dir) = api();
        let none = json!({});
        for (me, to, who) in [("m2", "m", &none), ("m", "lead", &none), ("lead", "m", &json!({"conv_id": "m2"}))] {
            let out = send(&api, &team(), me, to, "do it my way", who, "").await.unwrap();
            assert_eq!((&out["status"], &out["reason"]), (&json!("not_sent"), &json!(NOT_THE_LEAD)), "{me} to {to}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_member_that_reads_it_is_never_stopped_and_one_that_does_not_is() {
        let (api, dir) = api();
        let mail = broker::shared(&api).await.unwrap();
        for (reads, want) in [(true, Heard::Read), (false, Heard::Restarted)] {
            let conv = format!("urgent-{}", crate::api::uuid4());
            assert!(RUNS.start(&conv, "r1", |cancel| async move { cancel.wait().await }).is_ok());
            let msg = Send { sender: "lead", receiver: &conv, body: "use B", expect_reply: false, response_id: "", id: "", urgent: true };
            mail.send(&Teams::default(), msg, now()).await.unwrap();
            let id = mail.pending(&conv).await[0].id.clone();
            let (api2, conv2, id2) = (Arc::clone(&api), conv.clone(), id.clone());
            let following = tokio::spawn(async move { follow(&api2, &conv2, &id2, "use B", if reads { READ_LIMIT } else { Duration::ZERO }).await });
            if reads {
                while !steer().has_queued(&conv, now()) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert!(RUNS.is_running(&conv) && !RUNS.is_stopping(&conv));
            } else {
                assert!(RUNS.wait_for_idle(&conv, Duration::from_secs(10)).await, "its turn was stopped");
            }
            // The agent's own `user_steered`, or the turn its mail starts (`deliver::unread`).
            steer().arrived(&conv, &id);
            assert_eq!(following.await.unwrap(), want);
            assert!(mail.pending(&conv).await.is_empty(), "read: no turn of its own later");
            RUNS.cancel(&conv, false);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_note_says_who_when_and_what_counts() {
        let note = lead_note(" use B ", 1_766_620_800.0);
        assert!(note.starts_with("**From your lead, 2025-12-25 00:00 UTC (where it differs") && note.ends_with(":** use B"), "{note}");
    }
}
