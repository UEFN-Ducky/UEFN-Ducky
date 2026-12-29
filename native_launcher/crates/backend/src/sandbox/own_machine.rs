//! Which sandboxes have a Linux machine of their own (off until turned on).
//!
//! The choice is a file in the machine's own folder (`<Ducky's data>/machines/<chat>/chosen`),
//! which the walls deny to every sandbox. So the folder says it all: a machine left over by a
//! crash or a deleted chat is found again by it, and one that is removed takes its choice along.

#![allow(clippy::disallowed_methods)] // sync code only: async callers wrap it in spawn_blocking

use std::path::Path;

use super::vm::Machine;

/// In a machine's folder: the person chose it for its chat.
const CHOSEN: &str = "chosen";

/// The person chose a machine of its own for `chat`. One look for a file.
pub fn chosen(chat: &str) -> bool {
    chosen_in(&crate::app_data_dir(), chat)
}

fn chosen_in(app_data: &Path, chat: &str) -> bool {
    Machine::own(chat).is_some_and(|machine| machine.root(app_data).join(CHOSEN).is_file())
}

/// Keeps or drops the choice; the machine itself stays as it is.
fn choose_in(app_data: &Path, chat: &str, own: bool) -> Result<(), String> {
    let machine = Machine::own(chat).ok_or_else(|| format!("'{chat}' is not a sandbox's id."))?;
    let (root, failed) = (machine.root(app_data), |e: std::io::Error| format!("The choice could not be saved: {e}"));
    if own {
        std::fs::create_dir_all(&root).map_err(failed)?;
        return std::fs::write(root.join(CHOSEN), "").map_err(failed);
    }
    match std::fs::remove_file(root.join(CHOSEN)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(failed(e)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ducky-own-machine-{name}-{}", crate::api::uuid4()))
    }

    #[test]
    fn a_chat_has_the_shared_machine_until_the_person_chooses() {
        let data = scratch("choice");
        assert!(!chosen_in(&data, "chat-a") && !data.exists(), "a look writes nothing");
        choose_in(&data, "chat-a", true).unwrap();
        assert!(chosen_in(&data, "chat-a") && !chosen_in(&data, "chat-b"));
        choose_in(&data, "chat-a", false).unwrap();
        choose_in(&data, "chat-a", false).unwrap();
        assert!(!chosen_in(&data, "chat-a"));
        for bad in ["", "..", "a/b"] {
            assert!(!chosen_in(&data, bad) && choose_in(&data, bad, true).is_err(), "{bad:?}");
        }
        let _ = std::fs::remove_dir_all(&data);
    }
}
