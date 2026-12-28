//! The links each chat has seen since Ducky started: results of its searches and links on
//! pages it read. `web_fetch` opens no others, but for those the person typed. In memory only
//! and never more than [`Seen`]'s limits: a chat whose links went still has its last results
//! on the chat itself (`web_fetch_urls`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

/// A longer link is no page to read on: a tracker or a page in its own address.
const MAX_LINK: usize = 2_000;

static SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(|| Mutex::new(Seen { most_chats: 40, most_links: 60_000, most_per_chat: 5_000, now: 0, chats: HashMap::new() }));

struct Seen {
    most_chats: usize,
    most_links: usize,
    most_per_chat: usize,
    /// Counts up with every use: which chat, and which link, was seen last.
    now: u64,
    chats: HashMap<String, Links>,
}

#[derive(Default)]
struct Links {
    used: u64,
    last_seen: HashMap<Arc<str>, u64>,
    /// Oldest first; an entry whose number is not the link's own any more is a leftover.
    order: VecDeque<(u64, Arc<str>)>,
}

impl Links {
    fn add(&mut self, url: &str, now: u64, most: usize) {
        let link: Arc<str> = self.last_seen.get_key_value(url).map_or_else(|| url.into(), |(link, _)| Arc::clone(link));
        self.last_seen.insert(Arc::clone(&link), now);
        self.order.push_back((now, link));
        while self.last_seen.len() > most {
            let Some((at, oldest)) = self.order.pop_front() else { break };
            if self.last_seen.get(&oldest) == Some(&at) {
                self.last_seen.remove(&oldest);
            }
        }
        if self.order.len() > 2 * most {
            let last_seen = &self.last_seen;
            self.order.retain(|(at, link)| last_seen.get(link) == Some(at));
        }
    }
}

impl Seen {
    fn add(&mut self, conv_id: &str, urls: impl IntoIterator<Item = String>) {
        let mut urls = urls.into_iter().filter(|url| url.len() <= MAX_LINK).peekable();
        if conv_id.is_empty() || urls.peek().is_none() {
            return;
        }
        let links = self.chats.entry(conv_id.to_string()).or_default();
        for url in urls {
            self.now += 1;
            links.add(&url, self.now, self.most_per_chat);
        }
        links.used = self.now;
        // The chat that read nothing for the longest time goes first, never the one reading now.
        while self.chats.len() > 1 && (self.chats.len() > self.most_chats || self.links() > self.most_links) {
            let Some(idle) = self.chats.iter().min_by_key(|(_, links)| links.used).map(|(id, _)| id.clone()) else { break };
            self.chats.remove(&idle);
        }
    }

    fn links(&self) -> usize {
        self.chats.values().map(|links| links.last_seen.len()).sum()
    }

    fn has(&mut self, conv_id: &str, url: &str) -> bool {
        self.now += 1;
        let now = self.now;
        self.chats.get_mut(conv_id).is_some_and(|links| {
            links.used = now;
            links.last_seen.contains_key(url)
        })
    }
}

fn seen() -> MutexGuard<'static, Seen> {
    SEEN.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn add(conv_id: &str, urls: impl IntoIterator<Item = String>) {
    seen().add(conv_id, urls);
}

pub fn has(conv_id: &str, url: &str) -> bool {
    seen().has(conv_id, url)
}

/// Deleted chats' links go with them.
pub fn forget(conv_ids: &[String]) {
    let mut seen = seen();
    for id in conv_ids {
        seen.chats.remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(most_chats: usize, most_links: usize, most_per_chat: usize) -> Seen {
        Seen { most_chats, most_links, most_per_chat, now: 0, chats: HashMap::new() }
    }

    fn links(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(|n| format!("https://a.example/{n}")).collect()
    }

    #[test]
    fn a_long_research_follows_its_newest_links() {
        let mut seen = store(40, 60_000, 5_000);
        seen.add("c", links(0..5_000));
        assert!(seen.has("c", "https://a.example/0"));
        seen.add("c", links(5_000..5_001));
        assert!(seen.has("c", "https://a.example/5000") && !seen.has("c", "https://a.example/0") && seen.has("c", "https://a.example/1"));
        // Seen again: the oldest is another one now.
        seen.add("c", links(1..2));
        seen.add("c", links(6_000..6_001));
        assert!(seen.has("c", "https://a.example/1") && !seen.has("c", "https://a.example/2"));
    }

    #[test]
    fn the_same_page_read_a_hundred_times_costs_its_links_once() {
        let mut seen = store(40, 60_000, 100);
        for _ in 0..100 {
            seen.add("c", links(0..100));
        }
        assert_eq!(seen.links(), 100);
        assert!(seen.chats["c"].order.len() <= 200);
    }

    #[test]
    fn the_chat_idle_longest_goes_first() {
        let mut seen = store(40, 60_000, 5_000);
        for n in 0..40 {
            seen.add(&format!("c{n}"), links(0..3));
        }
        assert!(seen.has("c0", "https://a.example/0"), "c0 reads on: c1 is the idle one now");
        seen.add("c40", links(0..3));
        assert_eq!(seen.chats.len(), 40);
        assert!(seen.has("c0", "https://a.example/0") && seen.has("c40", "https://a.example/0") && !seen.has("c1", "https://a.example/0"));
    }

    #[test]
    fn a_day_of_research_stays_small() {
        let mut seen = store(40, 60_000, 5_000);
        for chat in 0..300 {
            for page in 0..50 {
                seen.add(&format!("c{chat}"), links(page * 200..page * 200 + 200));
            }
        }
        assert!(seen.links() <= 60_000 && seen.chats.len() == 12, "{} links, {} chats", seen.links(), seen.chats.len());
        seen.add("c299", ["https://a.example/".to_string() + &"x".repeat(MAX_LINK)]);
        assert!(!seen.has("c299", &("https://a.example/".to_string() + &"x".repeat(MAX_LINK))));
    }

    #[test]
    fn a_deleted_chats_links_are_gone() {
        add("seen-deleted", links(0..2));
        add("seen-kept", links(0..2));
        forget(&["seen-deleted".to_string()]);
        assert!(!has("seen-deleted", "https://a.example/0") && has("seen-kept", "https://a.example/0"));
        forget(&["seen-kept".to_string()]);
        add("", links(0..2));
        assert!(!has("", "https://a.example/0"));
    }
}
