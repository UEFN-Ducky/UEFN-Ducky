//! The volumes a file defines at its top.

use serde_json::Value;

use super::{default_name, keys, labels, object_or_none, project, Ctx};

/// `driver_opts` stays out: it can mount any folder of the PC.
const VOLUME_DEF: &[&str] = &["name", "labels", "driver", "external"];

pub fn check(model: &mut Value, ctx: &Ctx, _notes: &mut Vec<String>) -> Result<(), String> {
    let project = project(model);
    for (key, def) in model.get("volumes").and_then(Value::as_object).into_iter().flatten() {
        let at = format!("volumes.{key}.");
        object_or_none(Some(def), &at)?;
        keys(def, VOLUME_DEF, &at)?;
        labels(def.get("labels"), &at)?;
        // `local` is what every volume here is anyway.
        if def.get("driver").is_some_and(|d| !d.is_null() && d != "local") {
            return Err(format!("compose key not allowed: {at}driver"));
        }
        match def.get("external") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => default_name(def, &project, key, &at)?,
            Some(external) => {
                // The chat's own volumes, matched exactly: a prefix is not enough.
                let name = def.get("name").and_then(Value::as_str).unwrap_or(key);
                if external != true || !ctx.volumes.iter().any(|own| own == name) {
                    return Err(format!("external volume not allowed: {name}"));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(def: Value, own: &[&str]) -> Result<Value, String> {
        let root = std::env::temp_dir();
        let own: Vec<String> = own.iter().map(|name| name.to_string()).collect();
        let mut model = json!({"name": "shop", "services": {}, "volumes": {"data": def}});
        check(&mut model, &Ctx { root: &root, joined: &[], volumes: &own }, &mut Vec::new())?;
        Ok(model["volumes"]["data"].clone())
    }

    #[test]
    fn an_own_external_volume_passes() {
        let def = json!({"external": true, "name": "shop-db"});
        assert_eq!(run(def.clone(), &["other", "shop-db"]), Ok(def), "unchanged");
        // Without a name the key is the volume's name, as in Compose.
        assert!(run(json!({"external": true}), &["data"]).is_ok());
    }

    #[test]
    fn another_chats_volume_is_refused() {
        let def = json!({"external": true, "name": "shop-db"});
        for own in ["", "shop", "shop-db-2", "data"] {
            assert_eq!(run(def.clone(), &[own]).unwrap_err(), "external volume not allowed: shop-db", "{own:?}");
        }
        // The old long form, and a text: never read as 'not external'.
        for odd in [json!({"name": "shop-db"}), json!("true")] {
            assert!(run(json!({"external": odd}), &["data"]).unwrap_err().starts_with("external volume not allowed"));
        }
    }

    #[test]
    fn driver_opts_stay_refused() {
        assert!(run(json!({"driver": "local"}), &[]).is_ok());
        assert_eq!(run(json!({"driver": "nfs"}), &[]).unwrap_err(), "compose key not allowed: volumes.data.driver");
        let bind = json!({"type": "none", "o": "bind", "device": "/etc"});
        for def in [json!({"driver": "local", "driver_opts": bind}), json!({"external": true, "name": "mine", "driver_opts": bind})] {
            assert_eq!(run(def, &["mine"]).unwrap_err(), "compose key not allowed: volumes.data.driver_opts");
        }
    }
}
