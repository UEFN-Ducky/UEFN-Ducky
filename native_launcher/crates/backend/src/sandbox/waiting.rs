//! Too much at once: an agent's next program waits for room instead of pushing the budget over
//! and getting one stopped that is nearly done.
//!
//! An agent's `sandbox_launch` or background `sandbox_run` goes through [`enter`]. While the
//! sandboxes use more than [`SHARE`] percent of the apps budget it gets a place in the line and
//! an answer at once; `mod.rs`' `when_room` asks [`turn`] every [`LOOK`] and starts it when its
//! turn comes, first come first served, or gives up after [`GIVE_UP`]. A program the budget
//! stopped [`STOPS`] times within [`STOPS_IN`] waits until the others hold under
//! [`CAREFUL_SHARE`] percent. A foreground command and a person's click never come here.
//!
//! The numbers are the watchdog's last look; the rules are pure ([`Room`]).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::vm::exit::{gb, listed};

const SHARE: u64 = 75;
const CAREFUL_SHARE: u64 = 50;
const GIVE_UP: Duration = Duration::from_secs(30 * 60);
const STOPS: usize = 3;
const STOPS_IN: Duration = Duration::from_secs(30 * 60);
/// A program just started has not grown yet: the next in line waits this long after it.
const APART: Duration = Duration::from_secs(30);
/// How often a waiting start asks for its turn (the watchdog's own tick).
pub const LOOK: Duration = Duration::from_secs(5);

/// What the sandboxes' programs use now, by name, and their budget. In MB.
#[derive(Clone, Debug, Default)]
pub struct Use {
    pub rows: Vec<(String, u64)>,
    pub budget_mb: u64,
}

impl Use {
    fn used(&self) -> u64 {
        self.rows.iter().map(|(_, mb)| mb).sum()
    }

    fn above(&self, percent: u64) -> bool {
        self.budget_mb > 0 && self.used() * 100 > self.budget_mb * percent
    }

    /// `the sandboxes use 7.4 of 8 GB (Motion 2.2, Garage 2.0)`.
    fn text(&self) -> String {
        let names = listed(&self.rows);
        format!("the sandboxes use {} of {} GB{}", gb(self.used()), gb(self.budget_mb), if names.is_empty() { names } else { format!(" ({names})") })
    }
}

struct Ticket {
    id: String,
    key: String,
    since: Instant,
}

/// What a waiting start does now.
#[derive(Debug, PartialEq, Eq)]
pub enum Turn {
    Wait,
    Go,
    /// It waited [`GIVE_UP`] and never started: why.
    GaveUp(String),
    /// Taken out of the line ([`leave`]).
    Gone,
}

#[derive(Default)]
struct Room {
    line: Vec<Ticket>,
    next: u64,
    /// When the last one from the line was let go.
    let_go: Option<Instant>,
    /// When the budget stopped a program, by its key.
    stops: HashMap<String, Vec<Instant>>,
    /// The watchdog row a started program runs as, and its key: a background run's row is its
    /// terminal, a new one each time.
    keys: HashMap<String, String>,
}

impl Room {
    /// Stopped for memory too often lately.
    fn careful(&self, key: &str, now: Instant) -> bool {
        self.stops.get(key).is_some_and(|at| at.iter().filter(|at| now.saturating_duration_since(**at) < STOPS_IN).count() >= STOPS)
    }

    fn full(&self, key: &str, used: &Use, now: Instant) -> bool {
        used.above(if self.careful(key, now) { CAREFUL_SHARE } else { SHARE })
    }

    /// Those `line` holds that come before `key`. A careful one waits for more room than the
    /// others need, so it holds back only its like.
    fn behind(&self, line: &[Ticket], key: &str, now: Instant) -> bool {
        line.iter().any(|t| self.careful(key, now) || !self.careful(&t.key, now))
    }

    /// Its place in the line (and whether it is new), or None: start it now.
    fn enter(&mut self, key: &str, used: &Use, now: Instant) -> Option<(String, bool)> {
        if let Some(t) = self.line.iter().find(|t| t.key == key) {
            return Some((t.id.clone(), false));
        }
        if !self.full(key, used, now) && !self.behind(&self.line, key, now) {
            return None;
        }
        self.next += 1;
        let id = format!("wait-{}", self.next);
        self.line.push(Ticket { id: id.clone(), key: key.to_string(), since: now });
        Some((id, true))
    }

    fn turn(&mut self, id: &str, used: &Use, now: Instant) -> Turn {
        let Some(at) = self.line.iter().position(|t| t.id == id) else { return Turn::Gone };
        let ticket = &self.line[at];
        if now.saturating_duration_since(ticket.since) >= GIVE_UP {
            self.line.remove(at);
            return Turn::GaveUp(format!("It waited {} minutes for memory and never started: {}. Stop something with sandbox_stop, or start it again later.", GIVE_UP.as_secs() / 60, used.text()));
        }
        let just_let_go = self.let_go.is_some_and(|at| now.saturating_duration_since(at) < APART);
        if just_let_go || self.full(&ticket.key, used, now) || self.behind(&self.line[..at], &ticket.key, now) {
            return Turn::Wait;
        }
        self.line.remove(at);
        self.let_go = Some(now);
        Turn::Go
    }

    fn leave(&mut self, id: &str) -> bool {
        let before = self.line.len();
        self.line.retain(|t| t.id != id);
        self.line.len() < before
    }

    fn stopped(&mut self, row: &str, now: Instant) {
        let key = self.keys.get(row).cloned().unwrap_or_else(|| row.to_string());
        self.stops.retain(|_, at| {
            at.retain(|at| now.saturating_duration_since(*at) < STOPS_IN);
            !at.is_empty()
        });
        self.stops.entry(key).or_default().push(now);
    }

    /// What a waiting start tells its agent.
    fn says(&self, id: &str, used: &Use, now: Instant) -> Option<String> {
        let at = self.line.iter().position(|t| t.id == id)?;
        let key = &self.line[at].key;
        let mut said = format!("Waiting: {}. It starts by itself", used.text());
        if self.careful(key, now) {
            said.push_str(&format!(" once the others use less than half: the memory budget stopped it {STOPS} times within {} minutes", STOPS_IN.as_secs() / 60));
        }
        if at > 0 {
            said.push_str(&format!(" ({at} ahead of it)"));
        }
        said.push('.');
        Some(said)
    }
}

static ROOM: LazyLock<Mutex<Room>> = LazyLock::new(Mutex::default);

fn with<T>(f: impl FnOnce(&mut Room) -> T) -> T {
    f(&mut ROOM.lock().unwrap_or_else(|p| p.into_inner()))
}

fn used_now() -> Use {
    Use { rows: super::watchdog::apps_use(), budget_mb: super::resource_control::budgets().apps.memory_mb }
}

/// A start that has to wait.
pub struct Place {
    pub id: String,
    /// The sentence its agent gets.
    pub said: String,
    /// False: the same program already waits, and this is its place.
    pub new: bool,
}

/// The place in the line of the program `key` (`<chat>/<name>`), or None: start it now.
pub fn enter(key: &str) -> Option<Place> {
    let (used, now) = (used_now(), Instant::now());
    with(|room| {
        let (id, new) = room.enter(key, &used, now)?;
        let said = room.says(&id, &used, now).unwrap_or_default();
        Some(Place { id, said, new })
    })
}

pub fn turn(id: &str) -> Turn {
    let used = used_now();
    with(|room| room.turn(id, &used, Instant::now()))
}

/// Out of the line; false when it was not in it.
pub fn leave(id: &str) -> bool {
    with(|room| room.leave(id))
}

/// Why `id` still waits; None when it doesn't.
pub fn says(id: &str) -> Option<String> {
    let used = used_now();
    with(|room| room.says(id, &used, Instant::now()))
}

/// The program `key` runs as the watchdog's `row` now.
pub fn runs_as(row: String, key: &str) {
    with(|room| {
        // ponytail: rows that ended stay until there are 500; then the count starts over.
        if room.keys.len() >= 500 {
            room.keys.clear();
        }
        room.keys.insert(row, key.to_string());
    });
}

/// The memory budget stopped the watchdog's `row`.
pub fn stopped(row: &str) {
    with(|room| room.stopped(row, Instant::now()));
}

/// The note on a start whose own cap is above what all sandboxes have together.
pub fn above_budget(asked_mb: i64) -> Option<String> {
    above(asked_mb, super::resource_control::budgets().apps.memory_mb)
}

fn above(asked_mb: i64, budget_mb: u64) -> Option<String> {
    let asked = u64::try_from(asked_mb).ok().filter(|mb| budget_mb > 0 && *mb > budget_mb)?;
    Some(format!("You asked for {} GB, all sandboxes together have {} GB: it can be stopped above that.", gb(asked), gb(budget_mb)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used(rows: &[(&str, u64)]) -> Use {
        Use { rows: rows.iter().map(|(name, mb)| (name.to_string(), *mb)).collect(), budget_mb: 8192 }
    }

    fn at(t0: Instant, secs: u64) -> Instant {
        t0 + Duration::from_secs(secs)
    }

    #[test]
    fn a_start_with_room_does_not_wait() {
        let mut room = Room::default();
        let t0 = Instant::now();
        assert_eq!(room.enter("c/a", &used(&[]), t0), None);
        assert_eq!(room.enter("c/a", &used(&[("x", 6144)]), t0), None, "75 percent is not more than 75 percent");
        assert_eq!(room.enter("c/a", &used(&[("x", 6200)]), t0), Some(("wait-1".into(), true)));
        assert_eq!(room.enter("c/a", &used(&[("x", 6200)]), t0), Some(("wait-1".into(), false)), "asked twice, one place");
    }

    #[test]
    fn a_waiting_start_says_who_uses_how_much() {
        let mut room = Room::default();
        let t0 = Instant::now();
        let full = used(&[("Garage", 2048), ("Motion", 2253), ("Rig", 2048), ("Damage", 1229)]);
        let (id, _) = room.enter("c/Doors", &full, t0).unwrap();
        assert_eq!(room.says(&id, &full, t0).unwrap(), "Waiting: the sandboxes use 7.4 of 8 GB (Motion 2.2, Garage 2.0, Rig 2.0, Damage 1.2). It starts by itself.");
        let (second, _) = room.enter("c/Wheels", &full, t0).unwrap();
        assert!(room.says(&second, &full, t0).unwrap().ends_with("It starts by itself (1 ahead of it)."));
        assert_eq!(room.says("wait-99", &full, t0), None);
    }

    #[test]
    fn the_line_is_first_come_first_served() {
        let mut room = Room::default();
        let t0 = Instant::now();
        let (full, free) = (used(&[("x", 7600)]), used(&[("x", 3000)]));
        let (a, _) = room.enter("c/a", &full, t0).unwrap();
        let (b, _) = room.enter("c/b", &full, at(t0, 1)).unwrap();
        assert_eq!(room.turn(&a, &full, at(t0, 5)), Turn::Wait);
        assert_eq!(room.turn(&b, &free, at(t0, 6)), Turn::Wait, "the first one goes first");
        assert!(room.enter("c/late", &free, at(t0, 6)).is_some(), "nobody passes the line");
        assert_eq!(room.turn(&a, &free, at(t0, 7)), Turn::Go);
        assert_eq!(room.turn(&a, &free, at(t0, 8)), Turn::Gone);
        assert_eq!(room.turn(&b, &free, at(t0, 12)), Turn::Wait, "the first one has not grown yet");
        assert_eq!(room.turn(&b, &free, at(t0, 37)), Turn::Go);
    }

    #[test]
    fn a_start_gives_up_after_half_an_hour_and_one_stopped_is_gone() {
        let mut room = Room::default();
        let t0 = Instant::now();
        let full = used(&[("x", 7600)]);
        let (a, _) = room.enter("c/a", &full, t0).unwrap();
        let (b, _) = room.enter("c/b", &full, t0).unwrap();
        assert!(room.leave(&b) && !room.leave(&b));
        assert_eq!(room.turn(&b, &full, at(t0, 5)), Turn::Gone);
        assert_eq!(room.turn(&a, &full, at(t0, 1799)), Turn::Wait);
        let Turn::GaveUp(why) = room.turn(&a, &full, at(t0, 1800)) else { panic!("it gives up") };
        assert!(why.starts_with("It waited 30 minutes for memory and never started: the sandboxes use 7.4 of 8 GB (x 7.4)."), "{why}");
        assert!(room.line.is_empty());
    }

    #[test]
    fn three_stops_wait_for_half_and_hold_nobody_back() {
        let mut room = Room::default();
        let t0 = Instant::now();
        let some = used(&[("x", 5000)]);
        room.keys.insert("c/terminal-1".into(), "c/car".into());
        room.stopped("c/terminal-1", t0);
        room.stopped("c/car", at(t0, 60));
        assert_eq!(room.enter("c/car", &some, at(t0, 90)), None, "two stops");
        room.stopped("c/car", at(t0, 120));
        let (car, _) = room.enter("c/car", &some, at(t0, 130)).expect("5 of 8 GB is over half");
        assert!(room.says(&car, &some, at(t0, 130)).unwrap().contains("once the others use less than half: the memory budget stopped it 3 times"));
        assert_eq!(room.enter("c/other", &some, at(t0, 131)), None, "the others pass it");
        assert_eq!(room.turn(&car, &some, at(t0, 200)), Turn::Wait);
        assert_eq!(room.turn(&car, &used(&[("x", 4000)]), at(t0, 205)), Turn::Go);
        // Half an hour after the first of them it is two stops again.
        assert_eq!(room.enter("c/car", &some, at(t0, 1801)), None);
    }

    #[test]
    fn a_cap_above_the_whole_budget_is_said() {
        assert_eq!(above(10240, 8192).unwrap(), "You asked for 10 GB, all sandboxes together have 8 GB: it can be stopped above that.");
        assert_eq!((above(8192, 8192), above(4096, 8192), above(-1, 8192), above(4096, 0)), (None, None, None, None));
    }
}
