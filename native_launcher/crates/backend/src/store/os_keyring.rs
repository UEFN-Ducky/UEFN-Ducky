//! One password in the OS key store: the Keychain on macOS (`keyring`), Secret Service on Linux
//! (GNOME Keyring, KDE Wallet, KeePassXC). Every call blocks.
//!
//! Linux takes the `keyring` project's own Secret Service store, on a zbus that stays connected
//! when a message has a header field it doesn't know (RUSTSEC-2026-0724; `keyring` 3 is bound
//! to an older one).

#[cfg(target_os = "macos")]
pub use keyring::{Entry, Error};
#[cfg(not(target_os = "macos"))]
pub use {keyring_core::Error, linux::Entry};

#[cfg(not(target_os = "macos"))]
mod linux {
    use std::collections::HashMap;
    use std::sync::Arc;

    use keyring_core::api::CredentialStoreApi;
    use keyring_core::{Entry as Found, Error, Result};
    use zbus_secret_service_keyring_store::Store;

    /// The label `keyring` 3 gave everything Ducky saved until version 1.2.554, and new entries
    /// still get.
    const OURS: (&str, &str) = ("target", "default");

    pub struct Entry {
        store: Arc<Store>,
        service: String,
        user: String,
    }

    impl Entry {
        /// Connects: an error here means there is no keyring at all. Later ones come from a
        /// keyring that is there; one that is locked and stays so is `NoStorageAccess`.
        pub fn new(service: &str, user: &str) -> Result<Entry> {
            Ok(Entry { store: Store::new()?, service: service.into(), user: user.into() })
        }

        fn ours(&self) -> Result<Found> {
            self.store.build(&self.service, &self.user, Some(&HashMap::from([OURS])))
        }

        /// `work` on the entry with our label, else on one without it (Python's `keyring` writes
        /// none). In this order, as `keyring` 3 looked: asked without the label, the store finds
        /// both and answers "ambiguous". For the master key that would read as "no keyring", and
        /// Ducky would make a new key that opens nothing sealed before.
        pub(super) fn on_existing<T>(&self, work: impl Fn(&Found) -> Result<T>) -> Result<T> {
            match work(&self.ours()?) {
                Err(Error::NoEntry) => work(&self.store.build(&self.service, &self.user, None)?),
                done => done,
            }
        }

        pub fn get_password(&self) -> Result<String> {
            self.on_existing(Found::get_password)
        }

        /// Changes the entry that is there, else makes one with our label.
        pub fn set_password(&self, password: &str) -> Result<()> {
            match self.on_existing(Found::get_credential) {
                Ok(found) => found.set_password(password),
                Err(Error::NoEntry) => self.ours()?.set_password(password),
                Err(error) => Err(error),
            }
        }

        pub fn delete_credential(&self) -> Result<()> {
            self.on_existing(Found::delete_credential)
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(super) mod tests {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::io::Write;
    use std::process::{Command, Stdio};

    use keyring_core::api::CredentialStoreApi;
    use zbus_secret_service_keyring_store::Store;

    use super::{Entry, Error};

    /// The keyring tests lock the keyring and end its daemon, so they never run on the person's
    /// own. With `XDG_DATA_HOME` and `XDG_RUNTIME_DIR` set to empty folders and `DISPLAY` unset:
    /// `DUCKY_KEYRING_TEST_BUS=1 dbus-run-session -- sh -c 'printf test | gnome-keyring-daemon --unlock --components=secrets && cargo test ... -- --ignored --test-threads=1 keyring'`
    pub(in crate::store) fn own_bus() {
        assert!(std::env::var_os("DUCKY_KEYRING_TEST_BUS").is_some(), "only on a session bus of its own: see own_bus");
    }

    fn busctl(args: &[&str]) -> String {
        let out = Command::new("busctl").args(["--user", "call"]).args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    pub(in crate::store) fn lock() {
        busctl(&["org.freedesktop.secrets", "/org/freedesktop/secrets", "org.freedesktop.Secret.Service", "Lock", "ao", "1", "/org/freedesktop/secrets/collection/login"]);
    }

    pub(in crate::store) fn unlock() {
        let mut daemon = Command::new("gnome-keyring-daemon").args(["--replace", "--unlock", "--components=secrets"]).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
        daemon.stdin.take().unwrap().write_all(b"test").unwrap();
        assert!(daemon.wait().unwrap().success());
        std::thread::sleep(std::time::Duration::from_secs(1)); // until it has the name on the bus
    }

    fn end_daemon() {
        let pid = busctl(&["org.freedesktop.DBus", "/", "org.freedesktop.DBus", "GetConnectionUnixProcessID", "s", "org.freedesktop.secrets"]);
        assert!(Command::new("kill").args(["-9", pid.trim().trim_start_matches("u ")]).status().unwrap().success());
    }

    /// How many entries a service has, with and without our label.
    pub(in crate::store) fn count(service: &str) -> usize {
        Store::new().unwrap().search(&HashMap::from([("service", service)])).unwrap().len()
    }

    /// An entry that is there never reads as "none", not even when the daemon goes away after
    /// the first look: `NoEntry` would make a new master key.
    #[test]
    #[ignore = "needs a session bus of its own with a Secret Service"]
    fn a_keyring_that_goes_away_between_the_two_looks_is_an_error() {
        own_bus();
        let store = Store::new().unwrap();
        store.build("Ducky test gone", "master-key", None).unwrap().set_password("python").unwrap();
        let entry = Entry::new("Ducky test gone", "master-key").unwrap();
        let looks = Cell::new(0);
        let read = entry.on_existing(|found| {
            let read = found.get_password();
            looks.set(looks.get() + 1);
            if looks.get() == 1 {
                assert!(matches!(read, Err(Error::NoEntry)));
                end_daemon();
            }
            read
        });
        println!("after the daemon went away: {read:?}");
        assert!(looks.get() == 2 && !matches!(read, Ok(_) | Err(Error::NoEntry)), "{read:?}");
        unlock();
        let again = Entry::new("Ducky test gone", "master-key").unwrap();
        assert_eq!(again.get_password().unwrap(), "python");
        again.delete_credential().unwrap();
    }

    #[test]
    #[ignore = "needs a session bus of its own with a Secret Service"]
    fn what_an_older_ducky_or_python_saved_is_read_changed_and_removed() {
        own_bus();
        let store = Store::new().unwrap();
        let made = |service: &str, ours: bool, password: &str| {
            let label = HashMap::from([("target", "default")]);
            store.build(service, "master-key", ours.then_some(&label)).unwrap().set_password(password).unwrap();
        };
        let entry = |service: &str| Entry::new(service, "master-key").unwrap();

        // Python's alone, then an older Ducky's beside it: ours counts, never "ambiguous".
        let both = entry("Ducky test both");
        assert!(matches!(both.get_password(), Err(Error::NoEntry)));
        made("Ducky test both", false, "python");
        assert_eq!(both.get_password().unwrap(), "python");
        made("Ducky test both", true, "ducky");
        assert_eq!(both.get_password().unwrap(), "ducky");
        both.set_password("changed").unwrap();
        assert_eq!(both.get_password().unwrap(), "changed");
        both.delete_credential().unwrap();
        assert_eq!(both.get_password().unwrap(), "python", "only ours changed and went");
        // A change goes to the entry that is there: no second one appears beside it.
        both.set_password("new").unwrap();
        both.delete_credential().unwrap();
        assert!(matches!(both.get_password(), Err(Error::NoEntry)));

        // A new one has our label, so an older Ducky finds it at its first look.
        let fresh = entry("Ducky test fresh");
        fresh.set_password("héllo").unwrap();
        let found = store.search(&HashMap::from([("service", "Ducky test fresh"), ("target", "default")])).unwrap();
        assert_eq!(found.iter().map(|one| one.get_password().unwrap()).collect::<Vec<_>>(), ["héllo"]);
        fresh.delete_credential().unwrap();
        assert!(matches!(fresh.delete_credential(), Err(Error::NoEntry)));
    }
}
