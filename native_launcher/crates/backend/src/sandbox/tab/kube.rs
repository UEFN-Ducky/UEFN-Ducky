//! The tab's Clusters page: the asking chat's cluster, its pods, its buttons and its Helm releases.

use std::sync::Arc;

use serde_json::{json, Value};

use super::Fields;
use crate::api::Api;
use crate::sandbox::inventory::{Inventory, Row};
use crate::sandbox::panel::{arg, asking_chat, find_row, pick, refusal, unsupported};

/// The panel methods [`answer`] serves.
pub const SERVED: &[&str] = &["sandbox_pods", "sandbox_kube_action", "sandbox_kube_overview", "sandbox_helm"];

pub async fn answer(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    use crate::sandbox::inventory;
    match name {
        "sandbox_pods" => pods_answer(inventory::shared(), &arg(&args, "row_id")).await,
        // The Clusters page's buttons for the chat it names (`chat_id`, in the call or in its
        // `args`): the agent tools' own code and checks (`tools::tab_kube_action`).
        "sandbox_kube_action" => {
            let chat = asking_chat(&args);
            if chat.is_empty() {
                refusal("invalid", "sandbox_kube_action needs the chat whose cluster it acts on (chat_id); nothing ran.".into(), None)
            } else {
                let page = args.get("args").cloned().unwrap_or(Value::Null);
                crate::sandbox::tools::tab_kube_action(&chat, &pick(&args, "action"), &page).await
            }
        }
        "sandbox_kube_overview" => kube_overview_answer(&asking_chat(&args)).await,
        "sandbox_helm" => crate::sandbox::helm_view::tab(api, name, args).await,
        _ => unsupported(name),
    }
}

/// `sandbox_pods(row_id)`: a cluster row's pods, heaviest first. Starts nothing: a stopped
/// cluster answers its state and no pods.
async fn pods_answer(inv: Option<Arc<Inventory>>, row_id: &str) -> Value {
    use crate::sandbox::vm::{cluster, kind, pod_stats};
    let Some(inv) = inv else { return unsupported("sandbox_pods") };
    let row = find_row(&inv, row_id);
    if row.as_ref().is_some_and(|r| r.kind == "cluster" && r.state == "running") {
        // A running cluster needed kubectl, so this finds it and downloads nothing.
        let tools = kind::ensure_tools().await;
        return tokio::task::spawn_blocking(move || {
            pods_reply(row, |name| {
                let tools = tools?;
                pod_stats::pods(&tools.kubectl, &cluster::MACHINE.kubeconfig(name), name).map_err(|e| e.to_string())
            })
        })
        .await
        .unwrap_or_else(|error| refusal("unknown", error.to_string(), None));
    }
    pods_reply(row, |_| Ok(Vec::new()))
}

/// The pods answer for `row`; `list` runs only for a running cluster.
fn pods_reply(row: Option<Row>, list: impl FnOnce(&str) -> Result<Vec<crate::sandbox::vm::pod_stats::Pod>, String>) -> Value {
    let Some(row) = row.filter(|r| r.kind == "cluster") else {
        return refusal("not_found", "No cluster with that id in the Sandbox tab.".into(), None);
    };
    let mut out = json!({"ok": true, "row_id": row.id, "name": row.name, "state": row.state, "pods": []});
    if row.state == "running" {
        match list(&row.name) {
            Ok(pods) => out["pods"] = json!(pods),
            Err(error) => out["error"] = error.into(),
        }
    }
    out
}

/// `sandbox_kube_overview`: the asking chat's cluster (`vm::cluster::ClusterMachine::overview`).
/// Reads only. On Linux no container runs: an empty overview that says why.
async fn kube_overview_answer(chat: &str) -> Value {
    if chat.is_empty() {
        return refusal("invalid", "'sandbox_kube_overview' needs the asking chat (chat_id); nothing ran.".into(), None);
    }
    if let Some(why) = crate::sandbox::vm::refusal_here(crate::sandbox::vm::Later::Cluster) {
        return json!({"ok": true, "state": "unsupported", "reason": why, "cluster": null, "workloads": [], "claims": []});
    }
    crate::sandbox::tools::overview_while_starting(chat, crate::sandbox::vm::cluster::MACHINE.overview(chat).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::panel::tests::{api, fields};
    use crate::sandbox::panel::{call, call_in, find, Access, Caller, Services, UNSERVED};
    use crate::sandbox::tab::compose::service_change;

    fn cluster_row(state: &str) -> Row {
        Row { id: "ducky-a-1".into(), kind: "cluster".into(), name: "ducky-a-1".into(), owner_chat: "chat-a".into(), state: state.into(), ..Default::default() }
    }

    fn pod(name: &str, memory_mb: u64) -> crate::sandbox::vm::pod_stats::Pod {
        crate::sandbox::vm::pod_stats::Pod { namespace: "default".into(), name: name.into(), cpu_percent: 1.0, memory_mb }
    }

    #[test]
    fn pods_are_read_for_a_cluster_row() {
        let out = pods_reply(Some(cluster_row("running")), |name| {
            assert_eq!(name, "ducky-a-1");
            Ok(vec![pod("shop-api-1", 480), pod("coredns-1", 12)])
        });
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["pods"][0]["name"], "shop-api-1");
        assert_eq!(out["pods"][1]["memory_mb"], 12);
        let not_a_cluster = Row { kind: "container".into(), ..cluster_row("running") };
        assert_eq!(pods_reply(Some(not_a_cluster), |_| panic!("only a cluster is asked"))["code"], "not_found");
    }

    #[tokio::test]
    async fn helm_answers_for_itself_and_never_a_remote_caller() {
        let args = || fields(&[("action", json!("nope")), ("args", json!({})), ("chat_id", json!("panel-no-cluster-chat"))]);
        let out = call(api(), "sandbox_helm", args(), Caller::Local).await;
        assert!(out["ok"] == false && crate::sandbox::platform_notice::on_this_pc::answered(&out), "{out}");
        assert_eq!(call(api(), "sandbox_helm", args(), Caller::Remote).await["code"], "forbidden");
    }

    #[test]
    fn a_stopped_cluster_starts_nothing() {
        let out = pods_reply(Some(cluster_row("stopped")), |_| panic!("a stopped cluster runs no kubectl"));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["state"], "stopped");
        assert_eq!(out["pods"], json!([]));
    }

    #[tokio::test]
    async fn the_kube_overview_is_served_and_a_chat_without_a_cluster_gets_an_empty_one() {
        assert!(SERVED.contains(&"sandbox_kube_overview") && !UNSERVED.iter().any(|(n, _)| *n == "sandbox_kube_overview"));
        assert_eq!(find("sandbox_kube_overview").map(|m| m.access), Some(Access::Read));
        let none = call(api(), "sandbox_kube_overview", Fields::new(), Caller::Local).await;
        assert_eq!(none["code"], "invalid", "no chat: {none}");
        let out = call(api(), "sandbox_kube_overview", fields(&[("chat_id", json!("panel-kube-overview-chat"))]), Caller::Local).await;
        assert_eq!((&out["ok"], &out["workloads"]), (&json!(true), &json!([])), "{out}");
        let want = if crate::sandbox::vm::refusal_here(crate::sandbox::vm::Later::Cluster).is_some() { "unsupported" } else { "none" };
        assert_eq!(out["state"], want, "{out}");
    }

    #[tokio::test]
    async fn the_clusters_page_names_its_chat_and_an_action_the_page_sends() {
        // The tab's own arguments, positional as the router binds them: `chat_id` is the fourth.
        assert_eq!(find("sandbox_kube_action").map(|m| m.params), Some(&["action", "args", "generation", "chat_id=''"][..]));
        for name in ["sandbox_kube_overview", "sandbox_service_action", "sandbox_processes"] {
            assert!(find(name).is_some_and(|m| m.params.contains(&"chat_id=''")), "{name} takes chat_id");
        }
        let no_chat = call_in(&Services::builtin(), api(), "sandbox_kube_action", fields(&[("action", json!("apply")), ("args", json!({"manifest": "work/a.yaml"}))]), Caller::Local).await;
        assert_eq!(no_chat["code"], "invalid", "{no_chat}");
        let out = call_in(&Services::builtin(), api(), "sandbox_kube_action", fields(&[("action", json!("explode")), ("args", json!({"chat_id": "chat-a"}))]), Caller::Local).await;
        assert_eq!(out["code"], "unsupported", "the chat may ride in the page's args: {out}");
        assert!(service_change("sandbox_kube_action", &fields(&[("action", json!("start")), ("chat_id", json!("chat-a"))])).is_err(), "kube actions no longer go through service_change");
    }
}
