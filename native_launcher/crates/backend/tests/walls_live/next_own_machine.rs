//! Live: a sandbox's own Linux machine beside the shared one.
//!
//! ```text
//! cargo test -p backend --test walls_live -- --ignored next_own_machine::
//! ```

use serde_json::{json, Value};

use crate::next_containers::{container, start, BUSYBOX, CALL, READY};
use crate::services::{unique, wait_until, Reply, Sandbox};

/// The switch in the sandbox's Details, as the page calls it.
fn own_machine(sb: &Sandbox, action: &str, own: Option<bool>) -> Reply {
    sb.panel("sandbox_own_machine", json!({"action": action, "chat_id": sb.chat.conv, "own": own}), CALL)
}

#[track_caller]
fn has_own(sb: &Sandbox) -> bool {
    own_machine(sb, "get", None).done().value["own"].as_bool().expect("own: true or false")
}

#[test]
#[ignore]
fn the_switch_waits_until_the_shared_machine_holds_nothing_of_the_sandbox() {
    let Some(mut fx) = start("next-own-switch") else { return };
    let sb = fx.sandbox("switch");
    let name = unique("notes");
    let off = own_machine(&sb, "get", None).done();
    assert_eq!((&off.value["own"], &off.value["left"]), (&json!(false), &json!([])), "on without the person: {}", off.text);
    assert_eq!(off.value["text"].as_str().is_some_and(|text| text.contains("its own kernel")), !cfg!(windows), "WSL's machines share one kernel: {}", off.text);

    let id = container(&sb, &name, BUSYBOX, "exec sleep 3600", Value::Null);
    let no = own_machine(&sb, "set", Some(true)).refused();
    assert!(no.value["code"] == "conflict" && no.text.contains(&name), "{}", no.text);
    assert!(!has_own(&sb), "a refused switch changed the choice");

    sb.act_done(&id, "delete");
    wait_until("the switch once the container is gone", READY, || {
        let reply = own_machine(&sb, "set", Some(true));
        (reply.value["code"] != "conflict").then_some(reply)
    })
    .done();
    assert!(has_own(&sb));
    // Nothing ran in it yet, so there is nothing to keep it for.
    let back = own_machine(&sb, "set", Some(false)).done();
    assert_eq!(back.value["own"], false, "{}", back.text);
    assert!(!has_own(&sb));
}
