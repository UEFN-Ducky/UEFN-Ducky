//! The tab's calls for logs, files, container states, the run form, volumes and images.
//!
//! Each arm hands the call to its feature's file; the checks and the words are the feature's.
//! A remote caller never gets here (`panel::call_in` refuses it first).

use std::sync::Arc;

use serde_json::Value;

use super::Fields;
use crate::api::Api;
use crate::sandbox::panel::unsupported;
use crate::sandbox::{all_logs, container_life, containers, file_edit, image_detail, inventory, logs, run_line, volume_tools, volumes};

/// The panel methods [`answer`] serves.
pub const SERVED: &[&str] = &[
    "sandbox_all_logs",
    "sandbox_log_save",
    "sandbox_file_write",
    "sandbox_file_delete",
    "sandbox_file_mkdir",
    "sandbox_folder_copy",
    "sandbox_file_changes",
    "sandbox_container_state",
    "sandbox_container_rename",
    "sandbox_container_save_image",
    "sandbox_container_edit",
    "sandbox_run_line",
    "sandbox_env_file",
    "sandbox_volume_create",
    "sandbox_volume_clone",
    "sandbox_volume_empty",
    "sandbox_volume_files",
    "sandbox_volume_export",
    "sandbox_volume_import",
    "sandbox_image_detail",
    "sandbox_image_tag",
];

pub async fn answer(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    match name {
        "sandbox_all_logs" => all_logs::tab(api, name, args).await,
        // The tab names no chat here: the person may save any row's log.
        "sandbox_log_save" => {
            let row_id = args.get("row_id").and_then(Value::as_str).unwrap_or_default();
            logs::save(inventory::shared(), "", row_id, args.get("options").unwrap_or(&Value::Null)).await
        }
        "sandbox_file_write" | "sandbox_file_delete" | "sandbox_file_mkdir" | "sandbox_folder_copy" | "sandbox_file_changes" => file_edit::tab(api, name, args).await,
        "sandbox_container_state" | "sandbox_container_rename" | "sandbox_container_save_image" => container_life::tab(api, name, args).await,
        "sandbox_container_edit" => containers::tab(api, name, args).await,
        "sandbox_run_line" | "sandbox_env_file" => run_line::tab(api, name, args).await,
        "sandbox_volume_create" => volumes::tab(api, name, args).await,
        "sandbox_volume_clone" | "sandbox_volume_empty" | "sandbox_volume_files" | "sandbox_volume_export" | "sandbox_volume_import" => volume_tools::tab(api, name, args).await,
        "sandbox_image_detail" | "sandbox_image_tag" => image_detail::tab(api, name, args).await,
        _ => unsupported(name),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use super::*;
    use crate::api::Reach;
    use crate::sandbox::panel::{self, Access, Caller};

    fn api() -> Arc<Api> {
        let base = std::env::temp_dir().join(format!("ducky-tab-more-a-{}", crate::api::uuid4()));
        Api::new(Arc::new(crate::store::http::Repos::new(base)), HashMap::new())
    }

    /// Arguments that name nothing that exists.
    fn nothing() -> Fields {
        let args = json!({
            "row_id": "none", "path": "/x", "text": "", "direction": "out", "host_path": "", "guest_path": "", "action": "nope", "name": "",
            "tag": "", "line": "", "volume_id": "none", "identity": "", "image": "none",
        });
        args.as_object().unwrap().clone()
    }

    #[tokio::test]
    async fn one_call_per_method_answers_with_a_reason() {
        for name in SERVED {
            let out = answer(api(), name, nothing()).await;
            assert!(out["ok"].is_boolean(), "{name}: {out}");
            if out["ok"] == false {
                assert!(out["code"].is_string() && out["error"].as_str().is_some_and(|e| !e.trim().is_empty()), "{name}: {out}");
            }
        }
    }

    #[tokio::test]
    async fn a_remote_caller_is_refused_for_each() {
        let methods = panel::methods();
        for name in SERVED {
            assert!(methods[name].reach == Reach::ThisPc, "{name}");
            let out = panel::call(api(), name, nothing(), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
    }

    #[test]
    fn what_only_reads_is_a_read_and_the_rest_are_writes() {
        const READS: [&str; 6] = ["sandbox_all_logs", "sandbox_file_changes", "sandbox_run_line", "sandbox_env_file", "sandbox_volume_files", "sandbox_image_detail"];
        for name in SERVED {
            let method = panel::find(name).unwrap_or_else(|| panic!("{name} is not in the catalog"));
            assert_eq!(method.access == Access::Read, READS.contains(name), "{name}");
        }
    }
}
