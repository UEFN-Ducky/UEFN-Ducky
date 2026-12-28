//! A file looked at before UEFN imports it. A model that is cut off or damaged can take the
//! whole editor down, and a web page saved as `car.glb` only answers "nothing imported".
//! The look happens here and not in UEFN: there the editor stands still while a file is read.
//!
//! Only a file that is really broken is refused. A big one goes through with a warning.

use std::borrow::Cow;
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::ZlibDecoder;
use serde_json::Value;

use crate::workflows::nodes::glb;

/// Bigger files are only measured: reading them whole would cost this PC's memory twice.
const DEEP_LIMIT: u64 = 512 * 1024 * 1024;
const MANY_TRIANGLES: u64 = 500_000;
const AGAIN: &str = "Export or download it again.";
const OUTSIDE: &str = "points at data that isn't in the file";
const NO_NUMBERS: &str = "has points that are not numbers";
const NO_SUCH_POINT: &str = "uses points it doesn't have";

/// What to say about the file an `import_asset` names, or why it must not run.
pub async fn before(params: &Value) -> Result<Vec<String>, String> {
    let Some(source) = params["source_file"].as_str().filter(|s| !s.is_empty()).map(PathBuf::from) else { return Ok(Vec::new()) };
    // A fault of this check never stops an import.
    tokio::task::spawn_blocking(move || importable(&source)).await.unwrap_or_else(|_| Ok(Vec::new()))
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// A 3D file [`check`] looks into.
pub fn is_model(path: &Path) -> bool {
    matches!(extension(path).as_str(), "glb" | "gltf" | "fbx")
}

/// Why UEFN can't import this kind of file; `None` when it may. Looks at the name only.
pub fn no_importer(path: &Path) -> Option<String> {
    let (name, ext) = (file_name(path), extension(path));
    match ext.as_str() {
        "blend" => Some(format!("UEFN can't read Blender files. Export {name} as FBX or GLB first.")),
        "zip" | "rar" | "7z" | "tar" | "gz" => Some(format!("{name} is an archive. Unpack it and import the file inside.")),
        "stl" | "ply" | "dae" | "3ds" | "max" | "c4d" | "lwo" | "ma" | "mb" => Some(format!("UEFN can't import .{ext} files. Turn {name} into FBX or GLB first.")),
        "exe" | "dll" | "html" | "htm" => Some(format!("{name} is no model, picture or sound.")),
        _ => None,
    }
}

/// [`check`], and a clear word for the kinds UEFN has no importer for.
fn importable(path: &Path) -> Result<Vec<String>, String> {
    no_importer(path).map_or_else(|| check(path), Err)
}

/// Warnings about a file, or why it is broken. Reads the file: call it where blocking is fine.
#[allow(clippy::disallowed_methods)]
pub fn check(path: &Path) -> Result<Vec<String>, String> {
    let name = file_name(path);
    let size = match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => meta.len(),
        _ => return Err(format!("Source file not found: {}", path.display())),
    };
    if size == 0 {
        return Err(format!("{name} is empty (0 bytes). {AGAIN}"));
    }
    let unread = |e: std::io::Error| format!("{name} can't be read: {e}");
    let mut head = Vec::new();
    std::fs::File::open(path).map_err(unread)?.take(1024).read_to_end(&mut head).map_err(unread)?;
    if is_web_page(&head) {
        return Err(format!("{name} is a web page, not the file: the download got a page (a sign-in or an error) instead. Download it again."));
    }
    let whole = head.get(8..12).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as u64);
    if head.starts_with(b"glTF") && whole > size {
        return Err(cut_off(&name, size, whole));
    }
    if !is_model(path) || size > DEEP_LIMIT {
        return Ok(Vec::new());
    }
    let data = std::fs::read(path).map_err(unread)?;
    let folder = path.parent().unwrap_or(Path::new(""));
    match extension(path).as_str() {
        "glb" => {
            let (gltf, binary) = glb::parse(&data, &name).map_err(|why| format!("{why} {AGAIN}"))?;
            model(&name, &gltf, Some(binary), folder)
        }
        "gltf" => {
            let gltf = serde_json::from_slice(&data).map_err(|e| format!("{name} is broken ({e}). {AGAIN}"))?;
            model(&name, &gltf, None, folder)
        }
        _ => fbx(&name, &data),
    }
}

fn is_web_page(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head).trim_start_matches(['\u{feff}', ' ', '\r', '\n', '\t']).to_lowercase();
    text.starts_with("<!doctype html") || text.starts_with("<html")
}

fn cut_off(name: &str, have: u64, whole: u64) -> String {
    let said = |n: u64| if n < 100_000 { format!("{n} bytes") } else { format!("{:.1} MB", n as f64 / 1e6) };
    format!("{name} is cut off: only {} of {} are there. {AGAIN}", said(have), said(whole))
}

fn many_triangles(triangles: u64) -> Vec<String> {
    if triangles < MANY_TRIANGLES {
        return Vec::new();
    }
    let said = if triangles < 1_000_000 { format!("{triangles}") } else { format!("{:.1} million", triangles as f64 / 1e6) };
    vec![format!("{said} triangles: the import can take minutes, and so much detail is heavy in the game.")]
}

// --------------------------------------------------------------------------- glTF and GLB

type Buffers<'a> = Vec<Option<Cow<'a, [u8]>>>;

/// An accessor's items: `count` of `width` bytes, one each `stride`.
struct Items<'a> {
    data: &'a [u8],
    start: usize,
    stride: usize,
    width: usize,
    count: usize,
}

impl<'a> Items<'a> {
    fn iter(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
        let data = self.data;
        (0..self.count).map(move |i| &data[self.start + i * self.stride..][..self.width])
    }
}

fn size_of(value: &Value) -> usize {
    value.as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0)
}

/// `Ok(None)`: nothing to look at (compressed, or kept in a way only UEFN unpacks).
fn items<'a>(gltf: &Value, buffers: &'a Buffers, accessor: &Value, width: usize) -> Result<Option<Items<'a>>, ()> {
    if accessor["bufferView"].is_null() {
        return Ok(None);
    }
    let view = &gltf["bufferViews"][size_of(&accessor["bufferView"])];
    if !view.is_object() {
        return Err(());
    }
    let Some(data) = buffers.get(size_of(&view["buffer"])).ok_or(())? else { return Ok(None) };
    let start = size_of(&view["byteOffset"]).saturating_add(size_of(&accessor["byteOffset"]));
    let stride = Some(size_of(&view["byteStride"])).filter(|s| *s > 0).unwrap_or(width);
    let count = size_of(&accessor["count"]);
    let end = count.checked_sub(1).map_or(start, |last| last.saturating_mul(stride).saturating_add(start).saturating_add(width));
    (end <= data.len()).then_some(Some(Items { data, start, stride, width, count })).ok_or(())
}

/// The file a glTF names beside it; `None` for a name that leads elsewhere (never opened).
#[allow(clippy::disallowed_methods)] // `check`'s thread
fn beside(folder: &Path, uri: &str) -> Option<PathBuf> {
    let plain = crate::tools_web::text::unquote(uri);
    let outside = plain.contains(':') || plain.starts_with(['/', '\\']);
    (!outside).then(|| folder.join(plain))
}

#[allow(clippy::disallowed_methods)] // `check`'s thread
fn model(name: &str, gltf: &Value, binary: Option<&[u8]>, folder: &Path) -> Result<Vec<String>, String> {
    let list = |key: &str| gltf[key].as_array().map(Vec::as_slice).unwrap_or_default();
    let names = |key: &str, wanted: &str| list(key).iter().any(|e| e == wanted);
    if ["EXT_meshopt_compression", "KHR_meshopt_compression"].iter().any(|ext| names("extensionsRequired", ext)) {
        return Err(format!("{name} is packed with meshopt compression, which UEFN can't read. Export it without that."));
    }
    let mut warnings = Vec::new();
    let mut buffers: Buffers = Vec::new();
    for (at, buffer) in list("buffers").iter().enumerate() {
        let data = match buffer["uri"].as_str() {
            None => binary.filter(|_| at == 0).map(Cow::Borrowed),
            Some(uri) if uri.starts_with("data:") => None,
            Some(uri) => match beside(folder, uri) {
                None => None,
                Some(file) => Some(Cow::Owned(std::fs::read(file).map_err(|_| format!("{name} needs the file {uri} beside it, and it isn't there."))?)),
            },
        };
        let whole = size_of(&buffer["byteLength"]);
        if let Some(data) = data.as_ref().filter(|data| data.len() < whole) {
            return Err(cut_off(buffer["uri"].as_str().unwrap_or(name), data.len() as u64, whole as u64));
        }
        buffers.push(data);
    }
    let mut triangles = 0;
    for (at, mesh) in list("meshes").iter().enumerate() {
        let part = mesh["name"].as_str().filter(|n| !n.is_empty()).map_or_else(|| format!("part {}", at + 1), |n| format!("the part \"{n}\""));
        let broken = |what: &str| format!("{name} is broken: {part} {what}. {AGAIN}");
        for piece in mesh["primitives"].as_array().into_iter().flatten() {
            let accessor = |index: &Value| index.as_u64().map(|i| list("accessors").get(i as usize).ok_or_else(|| broken(OUTSIDE))).transpose();
            let Some(points) = accessor(&piece["attributes"]["POSITION"])? else { continue };
            let count = size_of(&points["count"]);
            let corners = accessor(&piece["indices"])?;
            if piece["mode"].as_u64().unwrap_or(4) == 4 {
                triangles += corners.map_or(count, |c| size_of(&c["count"])) as u64 / 3;
            }
            if piece["extensions"]["KHR_draco_mesh_compression"].is_object() {
                continue;
            }
            // 5126: a float. Anything else is a whole number and always fine.
            if points["componentType"] == 5126 && points["sparse"].is_null() {
                if let Some(points) = items(gltf, &buffers, points, 12).map_err(|()| broken(OUTSIDE))? {
                    if points.iter().any(|p| p.as_chunks::<4>().0.iter().any(|n| !f32::from_le_bytes(*n).is_finite())) {
                        return Err(broken(NO_NUMBERS));
                    }
                }
            }
            if let Some(corners) = corners.filter(|c| c["sparse"].is_null()) {
                let width = match corners["componentType"].as_u64() {
                    Some(5121) => 1,
                    Some(5123) => 2,
                    Some(5125) => 4,
                    _ => return Err(broken(NO_SUCH_POINT)),
                };
                if let Some(corners) = items(gltf, &buffers, corners, width).map_err(|()| broken(OUTSIDE))? {
                    if corners.iter().any(|c| c.iter().rev().fold(0usize, |n, b| n << 8 | *b as usize) >= count) {
                        return Err(broken(NO_SUCH_POINT));
                    }
                }
            }
        }
    }
    if goes_in_circles(list("nodes")) {
        return Err(format!("{name} is broken: its parts hold each other in a circle. {AGAIN}"));
    }
    let missing: Vec<&str> = list("images").iter().filter_map(|i| i["uri"].as_str()).filter(|uri| !uri.starts_with("data:") && beside(folder, uri).is_some_and(|f| !f.is_file())).collect();
    if !missing.is_empty() {
        warnings.push(format!("{} of its pictures are missing beside it ({}): those surfaces stay blank.", missing.len(), missing[0]));
    }
    for (ext, kind) in [("EXT_texture_webp", "WebP"), ("KHR_texture_basisu", "KTX2")] {
        if names("extensionsUsed", ext) || names("extensionsRequired", ext) {
            warnings.push(format!("Its pictures are {kind}, which UEFN may leave out. Export with PNG or JPEG if surfaces stay blank."));
        }
    }
    warnings.extend(many_triangles(triangles));
    Ok(warnings)
}

/// A node inside itself, over any number of steps: an importer walking down never ends.
fn goes_in_circles(nodes: &[Value]) -> bool {
    let children = |at: usize| nodes[at]["children"].as_array().map(Vec::as_slice).unwrap_or_default();
    // 0 not seen, 1 on the way down, 2 done.
    let mut seen = vec![0u8; nodes.len()];
    for start in 0..nodes.len() {
        let mut path = vec![(start, 0)];
        while let Some((at, next)) = path.pop() {
            if next == 0 {
                if seen[at] == 2 {
                    continue;
                }
                seen[at] = 1;
            }
            let Some(child) = children(at).get(next) else {
                seen[at] = 2;
                continue;
            };
            path.push((at, next + 1));
            let child = child.as_u64().map_or(usize::MAX, |c| c as usize);
            match seen.get(child) {
                Some(1) => return true,
                Some(0) => path.push((child, 0)),
                _ => {}
            }
        }
    }
    false
}

// --------------------------------------------------------------------------- FBX

const FBX_BINARY: &[u8] = b"Kaydara FBX Binary  \0";

/// A binary FBX: a list of records, each with its end, its properties and its own records.
struct Fbx<'a> {
    data: &'a [u8],
    /// Version 7500 and later count in 64 bits.
    wide: bool,
}

struct Record<'a> {
    name: &'a [u8],
    values: usize,
    inner: usize,
    end: usize,
}

impl<'a> Fbx<'a> {
    fn number(&self, at: usize, width: usize) -> Result<usize, ()> {
        let bytes = self.data.get(at..at.checked_add(width).ok_or(())?).ok_or(())?;
        usize::try_from(bytes.iter().rev().fold(0u64, |n, b| n << 8 | *b as u64)).map_err(|_| ())
    }

    /// The record at `at`; `None`: the list ends here. An error: it runs past `limit`.
    fn record(&self, at: usize, limit: usize) -> Result<Option<Record<'a>>, ()> {
        let width = if self.wide { 8 } else { 4 };
        let end = self.number(at, width)?;
        let length = self.number(at + 2 * width, width)?;
        let named = self.number(at + 3 * width, 1)?;
        if end == 0 {
            return Ok(None);
        }
        let values = at + 3 * width + 1 + named;
        let name = self.data.get(values - named..values).ok_or(())?;
        let inner = values.checked_add(length).ok_or(())?;
        (end <= limit && inner <= end).then_some(Some(Record { name, values, inner, end })).ok_or(())
    }

    fn inside(&self, parent: &Record) -> Result<Vec<Record<'a>>, ()> {
        let (mut at, mut out) = (parent.inner, Vec::new());
        while at < parent.end {
            let Some(record) = self.record(at, parent.end)? else { break };
            at = record.end;
            out.push(record);
        }
        Ok(out)
    }

    /// A record's list of numbers: its kind (`d` `f` `l` `i`) and bytes, unpacked. `None`: no list.
    fn numbers(&self, record: &Record) -> Result<Option<(u8, Vec<u8>)>, ()> {
        let Some(kind) = self.data.get(record.values).copied().filter(|_| record.values < record.inner) else { return Ok(None) };
        let width = match kind {
            b'd' | b'l' => 8,
            b'f' | b'i' => 4,
            _ => return Ok(None),
        };
        let at = record.values + 1;
        let whole = self.number(at, 4)?.checked_mul(width).ok_or(())?;
        let (packed, length) = (self.number(at + 4, 4)?, self.number(at + 8, 4)?);
        let raw = self.data[..record.inner].get(at + 12..(at + 12).checked_add(length).ok_or(())?).ok_or(())?;
        let bytes = if packed == 1 {
            let mut out = Vec::new();
            ZlibDecoder::new(raw).take(whole as u64 + 1).read_to_end(&mut out).map_err(|_| ())?;
            out
        } else {
            raw.to_vec()
        };
        (bytes.len() == whole).then_some(Some((kind, bytes))).ok_or(())
    }

    /// The name in a geometry's values: its number, then `name\0\x01Geometry`.
    fn label(&self, record: &Record) -> String {
        let at = record.values + 9;
        let text = (self.data.get(at) == Some(&b'S')).then(|| self.number(at + 1, 4).ok()).flatten().and_then(|n| self.data[..record.inner].get(at + 5..at + 5 + n)).unwrap_or_default();
        let name = String::from_utf8_lossy(text.split(|b| *b == 0).next().unwrap_or_default()).into_owned();
        if name.is_empty() { "a part".into() } else { format!("the part \"{name}\"") }
    }

    /// A geometry's triangles, or what is wrong with it.
    fn triangles(&self, geometry: &Record) -> Result<u64, &'static str> {
        let damaged = |()| "is damaged";
        let (mut points, mut corners) = (None, None);
        for record in self.inside(geometry).map_err(damaged)? {
            match record.name {
                b"Vertices" => points = self.numbers(&record).map_err(damaged)?,
                b"PolygonVertexIndex" => corners = self.numbers(&record).map_err(damaged)?,
                _ => {}
            }
        }
        let Some((kind, points)) = points else { return Ok(0) };
        let (wrong, width) = match kind {
            b'd' => (points.as_chunks::<8>().0.iter().any(|n| !f64::from_le_bytes(*n).is_finite()), 8),
            b'f' => (points.as_chunks::<4>().0.iter().any(|n| !f32::from_le_bytes(*n).is_finite()), 4),
            _ => return Err(NO_NUMBERS),
        };
        if wrong {
            return Err(NO_NUMBERS);
        }
        let Some((b'i', corners)) = corners else { return Ok(0) };
        let count = points.len() / width / 3;
        // A face's last corner is stored as its bitwise opposite.
        let (mut all, mut faces) = (0u64, 0u64);
        for corner in corners.as_chunks::<4>().0.iter().map(|n| i32::from_le_bytes(*n)) {
            let last = corner < 0;
            if (if last { !corner } else { corner }) as usize >= count {
                return Err(NO_SUCH_POINT);
            }
            all += 1;
            faces += last as u64;
        }
        Ok(all.saturating_sub(2 * faces))
    }
}

fn fbx(name: &str, data: &[u8]) -> Result<Vec<String>, String> {
    let half = || format!("{name} is cut off: its end is missing. {AGAIN}");
    if !data.starts_with(FBX_BINARY) {
        let head = String::from_utf8_lossy(&data[..data.len().min(4096)]);
        if !head.contains("FBXHeaderExtension") && !head.contains("; FBX") {
            return Err(format!("{name} isn't an FBX file. {AGAIN}"));
        }
        // The text kind ends with the closing bracket of its last block, then comments at most.
        let last = data.rsplit(|b| *b == b'\n').map(<[u8]>::trim_ascii).find(|line| !line.is_empty() && !line.starts_with(b";"));
        return if last.is_some_and(|line| line.ends_with(b"}")) { Ok(Vec::new()) } else { Err(half()) };
    }
    let file = Fbx { data, wide: false };
    let file = Fbx { wide: file.number(23, 4).map_err(|()| half())? >= 7500, ..file };
    let (mut at, mut triangles) = (27, 0);
    while let Some(record) = file.record(at, data.len()).map_err(|()| half())? {
        at = record.end;
        if record.name != b"Objects" {
            continue;
        }
        for part in file.inside(&record).map_err(|()| format!("{name} is damaged. {AGAIN}"))? {
            if part.name == b"Geometry" {
                triangles += file.triangles(&part).map_err(|what| format!("{name} is broken: {} {what}. {AGAIN}", file.label(&part)))?;
            }
        }
    }
    Ok(many_triangles(triangles))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use serde_json::json;

    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Folder {
            let dir = std::env::temp_dir().join(format!("import-check-{}", crate::api::uuid4()));
            std::fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }

        fn check(&self, name: &str, data: &[u8]) -> Result<Vec<String>, String> {
            let path = self.0.join(name);
            std::fs::write(&path, data).unwrap();
            importable(&path)
        }

        /// A GLB of this document and binary, written by the same code the workflow steps use.
        fn glb(&self, mut gltf: Value, binary: &[u8]) -> Vec<u8> {
            let path = self.0.join("made.glb");
            glb::write(&mut gltf, binary, &path).unwrap();
            std::fs::read(path).unwrap()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn floats(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    /// One triangle: three points, then three corners of two bytes.
    fn triangle(points: [f32; 9], corners: [u16; 3]) -> (Value, Vec<u8>) {
        let mut binary = floats(&points);
        binary.extend(corners.iter().flat_map(|c| c.to_le_bytes()));
        let gltf = json!({
            "asset": {"version": "2.0"}, "scenes": [{"nodes": [0]}], "nodes": [{"mesh": 0}],
            "meshes": [{"name": "Door", "primitives": [{"attributes": {"POSITION": 0}, "indices": 1}]}],
            "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"}, {"bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"}],
            "bufferViews": [{"buffer": 0, "byteLength": 36}, {"buffer": 0, "byteOffset": 36, "byteLength": 6}], "buffers": [{"byteLength": 42}],
        });
        (gltf, binary)
    }

    const POINTS: [f32; 9] = [0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 4.0, 6.0];

    #[test]
    fn a_good_glb_passes_and_a_broken_one_says_what_is_wrong() {
        let at = Folder::new();
        let (gltf, binary) = triangle(POINTS, [0, 1, 2]);
        let good = at.glb(gltf.clone(), &binary);
        assert_eq!(at.check("good.glb", &good), Ok(vec![]));
        let said = at.check("half.glb", &good[..good.len() - 20]).unwrap_err();
        assert!(said.starts_with("half.glb is cut off: only ") && said.ends_with("Export or download it again."), "{said}");
        assert_eq!(at.check("empty.glb", b"").unwrap_err(), "empty.glb is empty (0 bytes). Export or download it again.");
        assert!(at.check("page.glb", b"\n <!DOCTYPE html><html>Sign in</html>").unwrap_err().contains("is a web page"));
        assert!(at.check("other.glb", b"this is some other kind of file").unwrap_err().contains("isn't a GLB file"));

        let (gltf, binary) = triangle([f32::NAN; 9], [0, 1, 2]);
        assert_eq!(at.check("nan.glb", &at.glb(gltf, &binary)).unwrap_err(), "nan.glb is broken: the part \"Door\" has points that are not numbers. Export or download it again.");
        let (gltf, binary) = triangle(POINTS, [0, 1, 7]);
        assert!(at.check("corner.glb", &at.glb(gltf, &binary)).unwrap_err().contains("uses points it doesn't have"));
        let (mut gltf, binary) = triangle(POINTS, [0, 1, 2]);
        gltf["accessors"][0]["count"] = json!(3000);
        assert!(at.check("outside.glb", &at.glb(gltf, &binary)).unwrap_err().contains("points at data that isn't in the file"));
        let (mut gltf, binary) = triangle(POINTS, [0, 1, 2]);
        gltf["nodes"] = json!([{"mesh": 0, "children": [1]}, {"children": [2]}, {"children": [0]}]);
        assert!(at.check("circle.glb", &at.glb(gltf, &binary)).unwrap_err().contains("in a circle"));
    }

    #[test]
    fn compression_uefn_reads_passes_and_the_one_it_can_not_is_named() {
        let at = Folder::new();
        let (mut gltf, binary) = triangle(POINTS, [0, 1, 2]);
        // Draco: the numbers sit in its own block, the accessors only count.
        gltf["extensionsRequired"] = json!(["KHR_draco_mesh_compression"]);
        gltf["meshes"][0]["primitives"][0]["extensions"] = json!({"KHR_draco_mesh_compression": {"bufferView": 0}});
        gltf["accessors"] = json!([{"componentType": 5126, "count": 9000, "type": "VEC3"}, {"componentType": 5125, "count": 7_800_000, "type": "SCALAR"}]);
        let said = at.check("draco.glb", &at.glb(gltf, &binary)).unwrap();
        assert_eq!(said, ["2.6 million triangles: the import can take minutes, and so much detail is heavy in the game."]);
        let (mut gltf, binary) = triangle(POINTS, [0, 1, 2]);
        gltf["extensionsRequired"] = json!(["EXT_meshopt_compression"]);
        assert!(at.check("packed.glb", &at.glb(gltf, &binary)).unwrap_err().contains("meshopt"));
    }

    /// A character of 300 bones, deeper than any recursion likes, is no reason to refuse.
    #[test]
    fn a_character_with_300_bones_passes() {
        let at = Folder::new();
        let (mut gltf, binary) = triangle(POINTS, [0, 1, 2]);
        let mut nodes = vec![json!({"mesh": 0, "skin": 0})];
        nodes.extend((1..=300).map(|i| if i < 300 { json!({"name": format!("bone{i}"), "children": [i + 1]}) } else { json!({}) }));
        gltf["nodes"] = json!(nodes);
        gltf["skins"] = json!([{"joints": (1..=300).collect::<Vec<_>>()}]);
        assert_eq!(at.check("hero.glb", &at.glb(gltf, &binary)), Ok(vec![]));
    }

    #[test]
    fn a_gltf_needs_its_files_beside_it() {
        let at = Folder::new();
        let (mut gltf, binary) = triangle(POINTS, [0, 1, 2]);
        gltf["buffers"][0]["uri"] = json!("my%20car.bin");
        gltf["images"] = json!([{"uri": "paint.png"}]);
        let text = gltf.to_string();
        assert_eq!(at.check("car.gltf", text.as_bytes()).unwrap_err(), "car.gltf needs the file my%20car.bin beside it, and it isn't there.");
        std::fs::write(at.0.join("my car.bin"), &binary).unwrap();
        let said = at.check("car.gltf", text.as_bytes()).unwrap();
        assert!(said.len() == 1 && said[0].contains("paint.png"), "{said:?}");
        std::fs::write(at.0.join("my car.bin"), &binary[..10]).unwrap();
        assert!(at.check("car.gltf", text.as_bytes()).unwrap_err().contains("is cut off: only 10 bytes of 42 bytes"));
        assert!(at.check("text.gltf", b"{\"asset\": ").unwrap_err().starts_with("text.gltf is broken"));
        assert_eq!(beside(&at.0, r"\\server\share\x.bin"), None, "a file never sends this PC to another one");
        assert_eq!(beside(&at.0, "file:///C:/x.bin"), None);
    }

    /// `values` as they stand in the file, then the records inside.
    struct Made(&'static str, Vec<u8>, Vec<Made>);

    fn write_record(out: &mut Vec<u8>, made: &Made, wide: bool) {
        let at = out.len();
        let width = if wide { 8 } else { 4 };
        out.resize(at + 3 * width, 0);
        out.push(made.0.len() as u8);
        out.extend(made.0.as_bytes());
        out.extend(&made.1);
        for inner in &made.2 {
            write_record(out, inner, wide);
        }
        if !made.2.is_empty() {
            out.resize(out.len() + 3 * width + 1, 0);
        }
        let end = out.len() as u64;
        out[at..at + width].copy_from_slice(&end.to_le_bytes()[..width]);
        out[at + 2 * width..at + 3 * width].copy_from_slice(&(made.1.len() as u64).to_le_bytes()[..width]);
    }

    fn numbers(kind: u8, count: usize, bytes: &[u8], packed: bool) -> Vec<u8> {
        let body = if packed {
            let mut zip = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            zip.write_all(bytes).unwrap();
            zip.finish().unwrap()
        } else {
            bytes.to_vec()
        };
        let mut out = vec![kind];
        for n in [count, packed as usize, body.len()] {
            out.extend((n as u32).to_le_bytes());
        }
        out.extend(body);
        out
    }

    fn part(name: &str, points: &[f64], corners: &[i32], packed: bool) -> Made {
        let label = format!("{name}\0\u{1}Geometry");
        let mut values = vec![b'L'];
        values.extend(7u64.to_le_bytes());
        values.push(b'S');
        values.extend((label.len() as u32).to_le_bytes());
        values.extend(label.as_bytes());
        let points: Vec<u8> = points.iter().flat_map(|v| v.to_le_bytes()).collect();
        let corners_raw: Vec<u8> = corners.iter().flat_map(|v| v.to_le_bytes()).collect();
        Made("Geometry", values, vec![Made("Vertices", numbers(b'd', points.len() / 8, &points, packed), vec![]), Made("PolygonVertexIndex", numbers(b'i', corners.len(), &corners_raw, packed), vec![])])
    }

    fn fbx_file(parts: Vec<Made>, version: u32) -> Vec<u8> {
        let mut out = FBX_BINARY.to_vec();
        out.extend([0x1a, 0]);
        out.extend(version.to_le_bytes());
        let wide = version >= 7500;
        for made in [Made("FBXHeaderExtension", vec![], vec![]), Made("Objects", vec![], parts)] {
            write_record(&mut out, &made, wide);
        }
        out.resize(out.len() + if wide { 25 } else { 13 }, 0);
        out
    }

    const SQUARE: [f64; 12] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0];

    #[test]
    fn a_good_fbx_passes_in_every_form() {
        let at = Folder::new();
        for (version, packed) in [(7400, false), (7400, true), (7700, true)] {
            let file = fbx_file((0..154).map(|_| part("Wheel", &SQUARE, &[0, 1, 2, -4], packed)).collect(), version);
            assert_eq!(at.check("car.fbx", &file), Ok(vec![]), "{version} {packed}");
            let parts = Fbx { data: &file, wide: version >= 7500 };
            let objects = parts.record(parts.record(27, file.len()).unwrap().unwrap().end, file.len()).unwrap().unwrap();
            let first = &parts.inside(&objects).unwrap()[0];
            assert_eq!((parts.triangles(first), parts.label(first)), (Ok(2), "the part \"Wheel\"".to_string()));
        }
        assert_eq!(at.check("椅子.fbx", &fbx_file(vec![part("椅子", &SQUARE, &[0, 1, 2, -4], true)], 7400)), Ok(vec![]));
        assert_eq!(at.check("text.fbx", b"; FBX 7.4.0 project file\nFBXHeaderExtension:  {\n}\nTakes:  {\n}\n; end\n"), Ok(vec![]));
    }

    #[test]
    fn a_broken_fbx_says_what_is_wrong() {
        let at = Folder::new();
        let good = fbx_file(vec![part("Wheel", &SQUARE, &[0, 1, 2, -4], true)], 7400);
        for left in [25, 40, good.len() / 2, good.len() - 13] {
            assert_eq!(at.check("half.fbx", &good[..left]).unwrap_err(), "half.fbx is cut off: its end is missing. Export or download it again.", "{left}");
        }
        assert!(at.check("half.fbx", b"; FBX 7.4.0 project file\nObjects:  {\n\tVertices: *12 {\n\t\ta: 0,0,1").unwrap_err().contains("is cut off"));
        assert!(at.check("not.fbx", b"MZ something else").unwrap_err().contains("isn't an FBX file"));
        let mut points = SQUARE;
        points[4] = f64::INFINITY;
        assert_eq!(at.check("nan.fbx", &fbx_file(vec![part("Wheel", &points, &[0, 1, 2, -4], true)], 7400)).unwrap_err(), "nan.fbx is broken: the part \"Wheel\" has points that are not numbers. Export or download it again.");
        for corners in [[0, 1, 9, -4], [0, 1, 2, -5]] {
            assert!(at.check("corner.fbx", &fbx_file(vec![part("Wheel", &SQUARE, &corners, false)], 7700)).unwrap_err().contains("uses points it doesn't have"));
        }
        let mut damaged = part("Wheel", &SQUARE, &[0, 1, 2, -4], true);
        let zip = damaged.2[0].1.len() - 8;
        damaged.2[0].1[zip] ^= 0xff;
        assert!(at.check("bits.fbx", &fbx_file(vec![damaged], 7400)).unwrap_err().contains("is damaged"));
    }

    #[test]
    fn other_files_are_only_looked_at_from_outside() {
        let at = Folder::new();
        assert_eq!(at.check("a.png", b"not really a picture"), Ok(vec![]));
        assert!(at.check("a.png", b"").unwrap_err().contains("0 bytes"));
        assert!(at.check("a.blend", b"BLENDER").unwrap_err().contains("FBX or GLB"));
        assert!(at.check("a.zip", b"PK").unwrap_err().contains("Unpack it"));
        assert_eq!(at.check("car.STL", b"solid").unwrap_err(), "UEFN can't import .stl files. Turn car.STL into FBX or GLB first.");
        // Kinds UEFN reads, and ones nobody listed: UEFN decides.
        for name in ["a.obj", "a.usdz", "a.wav", "a.exr", "a.new", "noend"] {
            assert_eq!(no_importer(Path::new(name)), None, "{name}");
        }
        assert!(importable(&at.0.join("gone.fbx")).unwrap_err().starts_with("Source file not found: "));
        assert!(importable(&at.0).unwrap_err().starts_with("Source file not found: "), "a folder is no file");
    }

    #[tokio::test]
    async fn an_import_with_no_file_name_is_left_to_uefn() {
        assert_eq!(before(&json!({})).await, Ok(vec![]));
        assert!(before(&json!({"source_file": "/nowhere/at all.fbx"})).await.is_err());
    }
}
