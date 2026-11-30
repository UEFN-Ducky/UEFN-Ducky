//! Single-range HTTP `Range` handling for the files the panel server streams, so a
//! video can seek (`frontend/ui_web/file_range.py`).
//!
//! ponytail: `_copy_file_range` (1 MiB chunked copy) is not here; the server that streams
//! the file copies `length` bytes from `start` with its own I/O.

/// Open-ended (`bytes=N-`) and oversized suffix ranges are capped at this, so a browser's
/// `bytes=0-` probe never loads the whole file.
pub const MAX_RANGE_CHUNK: i128 = 4 * 1024 * 1024;

/// Python's `int(text)`: surrounding whitespace, one sign, digits with single `_` between.
fn py_int(text: &str) -> Option<i128> {
    let t = text.trim();
    let (negative, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let shape = !digits.is_empty() && !digits.starts_with('_') && !digits.ends_with('_') && !digits.contains("__");
    if !shape || !digits.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    let n = digits.bytes().filter(|b| *b != b'_').fold(0i128, |n, b| n.saturating_mul(10).saturating_add(i128::from(b - b'0')));
    Some(if negative { -n } else { n })
}

/// `bytes=...`'s first range spec, stripped.
fn spec(header: &str) -> &str {
    header["bytes=".len()..].split(',').next().unwrap_or_default().trim()
}

/// `_parse_range_header`: the inclusive `(start, end)`, clamped to `size`. `Ok(None)` when
/// there is no usable Range (serve the whole body); `Err(())` when it can't be met (416).
pub fn parse_range(header: Option<&str>, size: i128) -> Result<Option<(i128, i128)>, ()> {
    let Some(header) = header.filter(|h| !h.is_empty() && size > 0 && h.starts_with("bytes=")) else {
        return Ok(None);
    };
    let Some((start_str, end_str)) = spec(header).split_once('-') else {
        return Ok(None);
    };
    let (start, end) = if start_str.is_empty() {
        // A suffix range: "bytes=-500" is the last 500 bytes.
        let Some(suffix) = Some(end_str).filter(|e| !e.is_empty()).and_then(py_int) else {
            return Ok(None);
        };
        if suffix <= 0 {
            return Err(());
        }
        ((size - suffix).max(0), size - 1)
    } else {
        let Some(start) = py_int(start_str) else { return Ok(None) };
        let end = if end_str.is_empty() {
            size - 1
        } else {
            match py_int(end_str) {
                Some(end) => end,
                None => return Ok(None),
            }
        };
        (start, end)
    };
    if start < 0 || start >= size || end < start {
        return Err(());
    }
    Ok(Some((start, end.min(size - 1))))
}

/// `_plan_file_range`: `(status, headers, start, length)` for a file of `size` bytes.
pub fn plan(size: u64, header: Option<&str>) -> (u16, Vec<(&'static str, String)>, u64, u64) {
    let whole = i128::from(size);
    let (start, mut end) = match parse_range(header, whole) {
        Err(()) => return (416, vec![("Content-Range", format!("bytes */{size}"))], 0, 0),
        Ok(None) => return (200, vec![("Accept-Ranges", "bytes".into())], 0, size),
        Ok(Some(range)) => range,
    };
    let open = header.map(spec).is_some_and(|s| s.ends_with('-') || s.starts_with('-'));
    if open && end - start + 1 > MAX_RANGE_CHUNK {
        end = start + MAX_RANGE_CHUNK - 1;
    }
    let headers = vec![("Accept-Ranges", "bytes".into()), ("Content-Range", format!("bytes {start}-{end}/{size}"))];
    (206, headers, start as u64, (end - start + 1) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_read_as_python_reads_them() {
        assert_eq!(parse_range(Some("bytes=0-9"), 100), Ok(Some((0, 9))));
        assert_eq!(parse_range(Some("bytes=-10"), 100), Ok(Some((90, 99))));
        assert_eq!(parse_range(Some("bytes=-500"), 100), Ok(Some((0, 99))));
        assert_eq!(parse_range(Some("bytes=50-"), 100), Ok(Some((50, 99))));
        assert_eq!(parse_range(Some("bytes=5-1000"), 100), Ok(Some((5, 99))));
        assert_eq!(parse_range(Some("bytes= 1_0 - 2_0 , 3-4"), 100), Ok(Some((10, 20))));
        assert_eq!(parse_range(Some("bytes=-0"), 100), Err(()));
        assert_eq!(parse_range(Some("bytes=100-"), 100), Err(()));
        assert_eq!(parse_range(Some("bytes=9-5"), 100), Err(()));
        assert_eq!(parse_range(Some("bytes=5--5"), 100), Err(()));
        for none in ["", "items=0-1", "bytes=5", "bytes=-", "bytes=a-1", "bytes=1-b", "bytes=1__0-"] {
            assert_eq!(parse_range(Some(none), 100), Ok(None), "{none}");
        }
        assert_eq!(parse_range(Some("bytes=0-1"), 0), Ok(None));
    }

    #[test]
    fn an_open_range_is_capped_and_a_closed_one_is_not() {
        let big = 10 * 1024 * 1024;
        assert_eq!(plan(big, Some("bytes=0-")).3, MAX_RANGE_CHUNK as u64);
        assert_eq!(plan(big, Some("bytes=0-9437183")).3, 9437184);
        assert_eq!(plan(big, None), (200, vec![("Accept-Ranges", "bytes".to_string())], 0, big));
        assert_eq!(plan(10, Some("bytes=20-")), (416, vec![("Content-Range", "bytes */10".to_string())], 0, 0));
    }
}
