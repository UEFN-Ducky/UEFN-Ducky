//! How many services and published ports one file may have. Measured on Ducky's VM
//! (Dec 24 2026): 50 small services with 50 ports are up in about 10 s and hold 353 MB;
//! more was not tried. The memory budget is the real brake, so the preview says when the
//! caps of a file add up to more than it.

use serde_json::Value;

use super::{scale, Ctx};
use crate::sandbox::resource_control;

const MAX_SERVICES: usize = 50;
const MAX_PORTS: usize = 50;

pub fn check(model: &mut Value, _ctx: &Ctx, notes: &mut Vec<String>) -> Result<(), String> {
    counted(model)?;
    // Only a file with caps asks for the budget.
    if let Some(mb) = caps_mb(model) {
        notes.extend(over(mb, resource_control::budgets().containers.memory_mb));
    }
    Ok(())
}

/// Each copy of a service is a container with ports of its own.
fn counted(model: &Value) -> Result<(), String> {
    let (mut containers, mut ports) = (0, 0);
    for service in model.get("services").and_then(Value::as_object).into_iter().flat_map(|all| all.values()) {
        let copies = scale::copies(service) as usize;
        containers += copies;
        ports += copies * service.get("ports").and_then(Value::as_array).map_or(0, Vec::len);
    }
    if containers > MAX_SERVICES {
        return Err(format!("too many services: {containers} (at most {MAX_SERVICES})"));
    }
    if ports > MAX_PORTS {
        return Err(format!("too many published ports: {ports} (at most {MAX_PORTS})"));
    }
    Ok(())
}

/// The caps of every copy together; None when no service has one.
fn caps_mb(model: &Value) -> Option<u64> {
    let all = model.get("services")?.as_object()?.values();
    all.filter_map(|service| Some(scale::mem_mb(service.get("mem_limit")?)? * scale::copies(service))).reduce(|sum, mb| sum + mb)
}

/// `budget_mb` 0 = none is known.
fn over(caps_mb: u64, budget_mb: u64) -> Option<String> {
    (budget_mb > 0 && caps_mb > budget_mb)
        .then(|| format!("The memory limits of this file add up to {caps_mb} MB, and all containers together have {budget_mb} MB: not every service can use its limit at the same time."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map};

    fn stack(services: usize, each: Value) -> Value {
        json!({"services": (0..services).map(|n| (format!("s{n}"), each.clone())).collect::<Map<_, _>>()})
    }

    #[test]
    fn thirty_services_pass() {
        assert_eq!(counted(&stack(30, json!({"image": "a", "ports": [{"target": 80}]}))), Ok(()));
        assert_eq!(counted(&stack(50, json!({"image": "a", "ports": [{"target": 80}]}))), Ok(()));
    }

    #[test]
    fn over_the_limit_names_the_number() {
        assert_eq!(counted(&stack(51, json!({}))).unwrap_err(), "too many services: 51 (at most 50)");
        assert_eq!(counted(&stack(17, json!({"ports": [{}, {}, {}]}))).unwrap_err(), "too many published ports: 51 (at most 50)");
        // Copies are containers too.
        assert_eq!(counted(&stack(11, json!({"scale": 5}))).unwrap_err(), "too many services: 55 (at most 50)");
    }

    #[test]
    fn caps_over_the_budget_are_said_not_refused() {
        let caps = caps_mb(&stack(3, json!({"mem_limit": "536870912", "scale": 2})));
        assert_eq!(caps, Some(3072));
        assert!(over(3072, 2048).unwrap().contains("3072 MB") && over(2048, 2048).is_none() && over(9, 0).is_none());
        assert_eq!(caps_mb(&stack(3, json!({"image": "a"}))), None);
    }
}
