//! A container's output for the tab's Logs pane (S8.14): `podman logs` runs inside Ducky's
//! Linux VM through the engine, never from walled code. The container comes from the chat's
//! own rows (`chat_rows`), never from the caller's text, and a stopped VM is never woken
//! just to read logs.

use std::time::Duration;

use super::{Engine, EngineState, JobSpec, OperationKey, OwnerKey};

pub const TAIL_LINES: &str = "500";
pub const TIMEOUT: Duration = Duration::from_secs(10);
pub const STOPPED: &str = "The sandbox VM is stopped.";

/// One container a chat owns, as `chat_rows` lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContainerRow {
    pub conv_id: String,
    /// `container`, `stack`, `cluster`, …
    pub kind: String,
    /// The name the tab shows.
    pub name: String,
    /// A stack's service ("" for a lone container).
    pub service: String,
    /// The engine's container name.
    pub container: String,
    pub running: bool,
}

/// The chat's own row for `name` (a stack's needs `service`); another chat's is never found.
pub fn find<'a>(rows: &'a [ContainerRow], conv_id: &str, kind: &str, name: &str, service: &str) -> Result<&'a ContainerRow, String> {
    if kind == "stack" && service.is_empty() {
        return Err(format!("Which service of the stack '{name}'? Pass service."));
    }
    rows.iter()
        .find(|row| row.conv_id == conv_id && row.kind == kind && row.name == name && row.service == service)
        .ok_or_else(|| if service.is_empty() { format!("No {kind} '{name}' in this chat.") } else { format!("No service '{service}' in the {kind} '{name}' of this chat.") })
}

/// What one read gave: the text and the `since` to pass next.
#[derive(Debug, PartialEq, Eq)]
pub struct Read {
    pub text: String,
    pub since: String,
}

/// `podman logs --tail 500 [--since <since>] <container>` in the VM, 10 s at most. `now` is
/// taken before the read, so the next read's `since` misses nothing (it may repeat a line).
pub fn read(engine: Option<&dyn Engine>, owner: &OwnerKey, container: &str, since: &str, now: f64) -> Result<Read, String> {
    let Some(engine) = engine else { return Err(STOPPED.into()) };
    match engine.state() {
        EngineState::Ready | EngineState::Starting => {}
        EngineState::Refused { reason, fix } => return Err(format!("The sandbox VM can't run here: {reason}. Fix: {fix}.")),
        EngineState::Stale => return Err("The sandbox VM is out of date: update it in Settings.".into()),
        EngineState::Absent | EngineState::Sleeping | EngineState::Stopping => return Err(STOPPED.into()),
    }
    // A caller's `since` is a time we answered before: digits and one dot, never an option.
    if !since.is_empty() && (!since.chars().all(|c| c.is_ascii_digit() || c == '.') || since.matches('.').count() > 1) {
        return Err(format!("since must be the time a previous read answered, not '{since}'."));
    }
    let mut args = vec!["logs".to_string(), "--tail".into(), TAIL_LINES.into()];
    if !since.is_empty() {
        args.extend(["--since".to_string(), since.to_string()]);
    }
    args.push(container.to_string());
    let job = JobSpec { program: "podman".into(), args, cwd: None, env: Vec::new(), timeout: TIMEOUT };
    let op = OperationKey(format!("logs-{}", crate::api::uuid4()));
    let out = engine.run(&op, owner, &job).map_err(|error| error.to_string())?;
    // ponytail: stdout then stderr, so their lines don't interleave; `--timestamps` + a merge if order matters.
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok(Read { text, since: format!("{now:.3}") })
}

#[cfg(test)]
mod tests {
    use super::super::FakeEngine;
    use super::*;

    fn row(conv: &str) -> ContainerRow {
        ContainerRow { conv_id: conv.into(), kind: "container".into(), name: "web".into(), container: "box-chat-a-web".into(), running: true, ..Default::default() }
    }

    #[test]
    fn a_stopped_vm_is_named_and_not_started() {
        let fake = FakeEngine::sleeping();
        let err = read(Some(&fake), &OwnerKey::new("chat-a", "chat-a"), "box-chat-a-web", "", 1.0).unwrap_err();
        assert_eq!(err, STOPPED);
        assert_eq!(fake.starts(), 0);
        assert_eq!(read(None, &OwnerKey::new("chat-a", "chat-a"), "x", "", 1.0).unwrap_err(), STOPPED);
    }

    #[test]
    fn a_since_that_is_no_time_is_refused() {
        let fake = FakeEngine::ready();
        assert!(read(Some(&fake), &OwnerKey::new("c", "c"), "x", "--all", 1.0).is_err());
        assert_eq!(fake.executions(), 0);
    }

    #[test]
    fn a_stack_needs_its_service() {
        let rows = [ContainerRow { kind: "stack".into(), service: "db".into(), ..row("chat-a") }];
        assert!(find(&rows, "chat-a", "stack", "web", "").is_err());
        assert_eq!(find(&rows, "chat-a", "stack", "web", "db").unwrap().container, "box-chat-a-web");
    }
}
