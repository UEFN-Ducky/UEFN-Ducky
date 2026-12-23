//! Installed Store plugins and skills update themselves: a pass once the plugins have
//! loaded, again early on (offline at launch, a sign-in a moment later), then every six
//! hours for as long as the app runs (`duckyos_account.start_store_update_retries`). From
//! 1.2.534 to 1.2.552 nothing started it, and a plugin's fix reached nobody who didn't
//! click Update. The pass itself is the plugin host's (`panel_methods.update_installed_plugins`),
//! which holds the Store download, its checks and the reload.

use std::future::Future;
use std::time::Duration;

use serde_json::json;

use super::{panel_methods, pool, sidecar::Sidecar};

/// The waits after the first, second and third pass.
const EARLY: [Duration; 3] = [Duration::from_secs(120), Duration::from_secs(600), Duration::from_secs(1800)];
const PERIOD: Duration = Duration::from_secs(6 * 3600);
/// A pass may download several plugins, each for up to two minutes. While its answer is
/// waited for the host reads as busy; one nobody waits for is stopped when idle, which
/// would cut an install in half.
const PASS_LIMIT: Duration = Duration::from_secs(3600);

/// `pass` now, after each of [`EARLY`], then every [`PERIOD`], until `wait` says stop.
async fn repeat<P, W>(mut pass: impl FnMut() -> P, mut wait: impl FnMut(Duration) -> W)
where
    P: Future<Output = ()>,
    W: Future<Output = bool>,
{
    let mut early = EARLY.into_iter();
    loop {
        pass().await;
        if !wait(early.next().unwrap_or(PERIOD)).await {
            return;
        }
    }
}

async fn pass(host: &Sidecar) {
    if let Err(error) = host.call("panel_method", json!({"method": "update_installed_plugins", "args": {}}), PASS_LIMIT).await {
        eprintln!("plugin updates: {error}");
    }
}

/// Start the passes; the start's own plugin load goes first.
pub fn start() {
    tokio::spawn(async {
        panel_methods::loaded().await;
        let Some(pool) = pool() else { return };
        let slept = |time| async move {
            tokio::time::sleep(time).await;
            true
        };
        repeat(|| pass(&pool.shared), slept).await;
    });
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[tokio::test]
    async fn installed_plugins_are_updated_at_start_early_on_and_every_six_hours() {
        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let host = Sidecar::new(super::super::sidecar::tests::fake_host(Arc::default(), Arc::default(), Arc::clone(&seen)), Arc::new(|_| {}));
        let waits = Mutex::new(Vec::new());
        repeat(|| pass(&host), |time| {
            let mut waits = waits.lock().unwrap();
            waits.push(time.as_secs());
            let going = waits.len() < 6; // the app quits in the sixth wait
            async move { going }
        })
        .await;
        assert_eq!(*waits.lock().unwrap(), [120, 600, 1800, 21600, 21600, 21600]);
        let asked = seen.lock().unwrap();
        assert_eq!(asked.len(), 6, "a pass before each wait, the first at once");
        assert!(asked.iter().all(|row| row["op"] == "panel_method" && row["method"] == "update_installed_plugins"), "{asked:?}");
    }
}
