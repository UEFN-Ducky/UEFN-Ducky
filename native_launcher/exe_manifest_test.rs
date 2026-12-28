// `include!`d by a test of each crate that builds one of Ducky's EXEs.

/// The linked EXE itself holds the manifest of `win_resources.rs`, once. A dev PC without windres
/// builds EXEs without any.
#[cfg(windows)]
#[allow(clippy::disallowed_methods)] // blocking reads in a test are fine
fn asks_for_the_segment_heap_once(exe: &str) {
    let word = b">SegmentHeap</heapType>";
    let found = std::fs::read(exe).unwrap().windows(word.len()).filter(|part| part == word).count();
    if found == 0 && std::env::var_os("GITHUB_ACTIONS").is_none() {
        eprintln!("not checked: {exe} was built without windres");
        return;
    }
    assert_eq!(found, 1, "{exe}");
}
