//! What this backend's memory is, for `ducky_memory_report`: the heap's own numbers and the
//! size of each long-lived store. Dec 27 2026: it held 1.1 GB after three days, and the report
//! said only the total.
//!
//! `heap.free_mb` is what the heap holds and nobody uses: large beside `used_mb`, the heap is
//! broken up; small, something really holds the memory. `unnamed_mb` is what no store here
//! owns, so a new holder shows as that number growing.
//!
//! ponytail: a store's size is counted from its texts and structures, not asked of the
//! allocator (a few percent low); a store that is always small is not listed.

use std::mem::size_of;

use serde_json::{json, Value};

use super::super::Api;

const MB: f64 = 1024.0 * 1024.0;

fn mb(bytes: usize) -> f64 {
    (bytes as f64 / MB * 10.0).round() / 10.0
}

/// What an object of `entries` entries takes beside its texts and values: a list of them, and a
/// hash table of their places. Both have room for 3, 7, 14, 28 … entries, so an object of four
/// takes as much as one of seven.
fn object(entries: usize) -> usize {
    let slots = match entries {
        0 => return 0,
        1..=3 => 4,
        4..=7 => 8,
        more => (more * 8 / 7).next_power_of_two(),
    };
    let room = if slots <= 8 { slots - 1 } else { slots / 8 * 7 };
    // An entry with its hash; a place and its control byte, and the 16 more that a table ends with.
    room * size_of::<(usize, String, Value)>() + slots * (size_of::<usize>() + 1) + 16
}

/// About how many bytes of heap `value` holds: its texts, and 100-odd bytes for each entry of
/// an object, which is why a parsed answer takes several times its JSON text.
pub fn held(value: &Value) -> usize {
    match value {
        Value::String(text) => text.capacity(),
        Value::Array(items) => items.capacity() * size_of::<Value>() + items.iter().map(held).sum::<usize>(),
        Value::Object(map) => object(map.len()) + map.iter().map(|(key, item)| key.capacity() + held(item)).sum::<usize>(),
        _ => 0,
    }
}

/// `(used, committed)` bytes over every heap of this process; `None` where the OS doesn't say.
#[cfg(windows)]
fn heaps() -> Option<(usize, usize)> {
    use std::ffi::c_void;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows_sys::Win32::System::Memory::GetProcessHeaps;

    /// `HEAP_SUMMARY` (heapapi.h).
    #[repr(C)]
    struct Summary {
        cb: u32,
        allocated: usize,
        committed: usize,
        reserved: usize,
        max_reserve: usize,
    }
    type HeapSummary = unsafe extern "system" fn(*mut c_void, u32, *mut Summary) -> i32;
    // Asked by name: the import libraries of older toolchains don't have it.
    // SAFETY: both names end in a zero, and kernel32 is loaded in every process.
    let found = unsafe { GetProcAddress(GetModuleHandleA(c"kernel32.dll".as_ptr().cast()), c"HeapSummary".as_ptr().cast()) }?;
    // SAFETY: the documented signature of that export.
    let summary: HeapSummary = unsafe { std::mem::transmute(found) };
    let mut all = [std::ptr::null_mut::<c_void>(); 256];
    // SAFETY: the buffer holds as many handles as it is said to.
    let count = unsafe { GetProcessHeaps(all.len() as u32, all.as_mut_ptr().cast()) } as usize;
    let (mut used, mut committed) = (0, 0);
    for heap in all.iter().take(count) {
        let mut told = Summary { cb: size_of::<Summary>() as u32, allocated: 0, committed: 0, reserved: 0, max_reserve: 0 };
        // SAFETY: a heap of this process, and a struct of the size it says.
        if unsafe { summary(*heap, 0, &mut told) } != 0 {
            used += told.allocated;
            committed += told.committed;
        }
    }
    (used > 0).then_some((used, committed))
}

/// glibc's count over all its arenas and the blocks it mapped on their own.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn heaps() -> Option<(usize, usize)> {
    /// `struct mallinfo2` (malloc.h).
    #[repr(C)]
    struct Info {
        arenas: usize,
        _free_chunks: usize,
        _fast_chunks: usize,
        _mapped_blocks: usize,
        mapped: usize,
        _unused: usize,
        _fast: usize,
        used: usize,
        _free: usize,
        _top: usize,
    }
    type MallInfo2 = unsafe extern "C" fn() -> Info;
    // Asked by name: a glibc before 2.33 doesn't have it, and linking it would require that one.
    // SAFETY: the name ends in a zero; an unknown one gives null.
    let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"mallinfo2".as_ptr()) };
    if found.is_null() {
        return None;
    }
    // SAFETY: the documented signature of that function.
    let ask: MallInfo2 = unsafe { std::mem::transmute(found) };
    // SAFETY: it reads the allocator's own counters under its locks; any thread may call it.
    let told = unsafe { ask() };
    Some((told.used + told.mapped, told.arenas + told.mapped))
}

/// The sum over every malloc zone.
#[cfg(target_os = "macos")]
fn heaps() -> Option<(usize, usize)> {
    /// `malloc_statistics_t` (malloc/malloc.h).
    #[repr(C)]
    struct Statistics {
        _blocks: u32,
        used: usize,
        _most: usize,
        held: usize,
    }
    unsafe extern "C" {
        fn malloc_zone_statistics(zone: *mut std::ffi::c_void, stats: *mut Statistics);
    }
    let mut told = Statistics { _blocks: 0, used: 0, _most: 0, held: 0 };
    // SAFETY: no zone means all of them; the struct is the one it fills.
    unsafe { malloc_zone_statistics(std::ptr::null_mut(), &mut told) };
    (told.used > 0).then_some((told.used, told.held.max(told.used)))
}

#[cfg(not(any(windows, target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
fn heaps() -> Option<(usize, usize)> {
    None
}

/// Every store that can grow, with its bytes.
fn stores(api: Option<&Api>) -> Vec<(&'static str, usize)> {
    let values = |rows: &[Value]| rows.iter().map(held).sum::<usize>();
    // SAFETY: a counter SQLite reads under its own lock.
    let sqlite = unsafe { rusqlite::ffi::sqlite3_memory_used() };
    let mut out = vec![
        ("the database (pages and statements)", usize::try_from(sqlite).unwrap_or(0)),
        ("opened chat messages", crate::store::messages::opened_bytes()),
        ("files read for the Verse editor", crate::verse_editor::agent_sync::held()),
        ("the search model", crate::search::embedder::held()),
        ("the search index's vectors", crate::search::query::held()),
        ("the project's file list", crate::api::project_files::disk::held()),
        ("context meters and changed files", crate::api::port_more::context::held()),
        ("nested servers' tool lists", crate::mcp::dispatch::held()),
        ("plugins' tool lists", crate::plugins::pool().map_or(0, |pool| values(&pool.shared.cached_tools()))),
        ("the built-in tools' contract", crate::tools::CONTRACT.iter().map(|(name, row)| name.capacity() + held(row)).sum()),
        ("performance rows", super::perf::held()),
        ("a day of workflow runs", crate::workflows::runner::live_runs::held()),
    ];
    if let Some(api) = api {
        out.push(("events for the windows", api.push.held()));
        out.push(("answers kept for a resend", api.held_answers()));
    }
    out.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
    out
}

fn report(heap: Option<(usize, usize)>, stores: &[(&'static str, usize)]) -> Value {
    let named: usize = stores.iter().map(|(_, bytes)| bytes).sum();
    let rows: Vec<Value> = stores.iter().filter(|(_, bytes)| *bytes > 0).map(|(name, bytes)| json!({"name": name, "mb": mb(*bytes)})).collect();
    json!({
        "heap": heap.map(|(used, committed)| json!({
            "used_mb": mb(used), "free_mb": mb(committed.saturating_sub(used)), "committed_mb": mb(committed),
            "unnamed_mb": mb(used.saturating_sub(named)),
        })),
        "stores": rows,
    })
}

/// `{heap: {used_mb, free_mb, committed_mb, unnamed_mb} | null, stores: [{name, mb}]}`. Blocking.
pub fn read(api: Option<&Api>) -> Value {
    // Windows still counts as committed what the heap already gave back: 301 MB in a process
    // of 107 (Dec 27 2026), and glibc what a trim did. It can never hold more than the process does.
    let private = crate::proc::table().get(&i64::from(std::process::id())).map_or(usize::MAX, |row| row.private as usize);
    report(heaps().map(|(used, committed)| (used, committed.min(private).max(used))), &stores(api))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_counts_its_texts_and_its_structure() {
        assert_eq!(held(&json!(12.5)), 0);
        assert_eq!(held(&Value::String("abc".into())), 3);
        let text = "x".repeat(1_000_000);
        let one = held(&json!({ "path": text }));
        assert!((1_000_000..1_000_400).contains(&one), "{one}");
        // Room for seven from the fourth on, for fourteen from the eighth on.
        assert!(object(3) < object(4) && object(4) == object(7) && object(7) < object(8) && object(8) == object(14) && object(14) < object(15));
        assert_eq!(object(7), 7 * (8 + size_of::<String>() + size_of::<Value>()) + 8 * 9 + 16);
        // Many small entries weigh far more than their text.
        let small = json!((0..1000).map(|n| json!({"a": n, "b": n})).collect::<Vec<_>>());
        assert!(held(&small) > 3 * small.to_string().len(), "{} for {}", held(&small), small.to_string().len());
    }

    #[test]
    fn the_report_names_the_biggest_store_first_and_what_no_store_owns() {
        let m = 1024 * 1024;
        let out = report(Some((610 * m, 650 * m)), &[("plans", 210 * m), ("chats", 15 * m), ("empty", 0)]);
        assert_eq!(out["heap"], json!({"used_mb": 610.0, "free_mb": 40.0, "committed_mb": 650.0, "unnamed_mb": 385.0}));
        assert_eq!(out["stores"], json!([{"name": "plans", "mb": 210.0}, {"name": "chats", "mb": 15.0}]));
        assert_eq!(report(None, &[])["heap"], Value::Null);
    }

    #[test]
    fn a_store_of_more_than_five_megabytes_is_named_and_the_heap_sees_it() {
        let before = heaps();
        crate::verse_editor::agent_sync::seed_cache("Z:/heap/report.verse", &"v".repeat(8 * 1024 * 1024));
        let out = read(None);
        let row = out["stores"].as_array().unwrap().iter().find(|row| row["name"] == "files read for the Verse editor").cloned().unwrap_or_default();
        assert!(row["mb"].as_f64().unwrap_or(0.0) >= 8.0, "{out}");
        let sizes: Vec<f64> = out["stores"].as_array().unwrap().iter().filter_map(|row| row["mb"].as_f64()).collect();
        assert!(sizes.is_sorted_by(|a, b| a >= b), "{sizes:?}");
        let (Some((used, held)), Some(now)) = (before, out["heap"]["used_mb"].as_f64()) else { panic!("no word about the heap: {out}") };
        assert!(0 < used && used <= held && now >= 8.0, "{used} of {held} before, {out}");
    }
}
