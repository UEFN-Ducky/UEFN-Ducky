//! 3D steps on GLB files (`automations/glbops.py`): size and info, fit to a box, set the
//! origin, rotate, take the texture maps out and put new ones on.
//!
//! GLB is read and written directly (JSON chunk + binary chunk). Moves, turns and scales
//! wrap the scene in one new root node, so the model's own data, skin and animations stay.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::files::{file_ref, path_of, with_url};
use super::Fields;
use crate::store::pyjson::repr;

const MAGIC: u32 = 0x4654_6C67;
const JSON_CHUNK: u32 = 0x4E4F_534A;
const BIN_CHUNK: u32 = 0x004E_4942;
const FLOAT: i64 = 5126;
const ORIGIN_MODES: [&str; 5] = ["keep", "min", "center", "max", "mass"];
const MAPS: [&str; 6] = ["base_color", "roughness", "metallic", "normal", "occlusion", "emissive"];
/// A texture's longest side in a model for UEFN; a bigger picture is made smaller.
const MAX_TEXTURE: u32 = 4096;

pub const TYPES: [&str; 6] = ["mesh.info", "mesh.fit_box", "mesh.set_origin", "mesh.rotate", "mesh.textures_extract", "mesh.textures_apply"];

type M4 = [f64; 16];

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

/// `read`: the glTF JSON and the binary chunk.
#[allow(clippy::disallowed_methods)] // the run's blocking thread
pub fn read(path: &Path) -> Result<(Value, Vec<u8>), String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let (gltf, binary) = parse(&data, &file_name(path))?;
    Ok((gltf, binary.to_vec()))
}

/// [`read`] of a file already in memory; `name` is for the errors.
pub fn parse<'a>(data: &'a [u8], name: &str) -> Result<(Value, &'a [u8]), String> {
    if data.len() < 20 || u32_at(data, 0) != MAGIC {
        return Err(format!("{name} isn't a GLB file."));
    }
    let version = u32_at(data, 4);
    if version != 2 {
        return Err(format!("{name} is glTF {version}; only glTF 2 is supported."));
    }
    let (mut gltf, mut binary): (_, &[u8]) = (None, &[]);
    let mut at = 12;
    while at + 8 <= data.len() {
        let (size, kind) = (u32_at(data, at) as usize, u32_at(data, at + 4));
        let chunk = &data[at + 8..(at + 8 + size).min(data.len())];
        if kind == JSON_CHUNK {
            gltf = Some(serde_json::from_slice::<Value>(chunk).map_err(|e| format!("{name} is broken: its glTF data can't be read ({e})."))?);
        } else if kind == BIN_CHUNK && binary.is_empty() {
            binary = chunk;
        }
        at += 8 + size;
    }
    let gltf = gltf.ok_or(format!("{name} has no glTF data."))?;
    Ok((gltf, binary))
}

/// `write`.
#[allow(clippy::disallowed_methods)]
pub fn write(gltf: &mut Value, binary: &[u8], path: &Path) -> Result<PathBuf, String> {
    if !binary.is_empty() {
        if !gltf["buffers"].is_array() || gltf["buffers"].as_array().is_some_and(Vec::is_empty) {
            gltf["buffers"] = json!([{}]);
        }
        let mut first = gltf["buffers"][0].as_object().cloned().unwrap_or_default();
        first.remove("uri");
        first.insert("byteLength".into(), json!(binary.len()));
        gltf["buffers"][0] = Value::Object(first);
    }
    let mut doc = serde_json::to_vec(gltf).map_err(|e| e.to_string())?;
    doc.resize(doc.len() + (4 - doc.len() % 4) % 4, b' ');
    let mut body = binary.to_vec();
    body.resize(body.len() + (4 - body.len() % 4) % 4, 0);
    let mut chunks = Vec::with_capacity(doc.len() + body.len() + 16);
    chunks.extend((doc.len() as u32).to_le_bytes());
    chunks.extend(JSON_CHUNK.to_le_bytes());
    chunks.extend(&doc);
    if !body.is_empty() {
        chunks.extend((body.len() as u32).to_le_bytes());
        chunks.extend(BIN_CHUNK.to_le_bytes());
        chunks.extend(&body);
    }
    let mut out = Vec::with_capacity(chunks.len() + 12);
    out.extend(MAGIC.to_le_bytes());
    out.extend(2u32.to_le_bytes());
    out.extend((12 + chunks.len() as u32).to_le_bytes());
    out.extend(chunks);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, out).map_err(|e| e.to_string())?;
    Ok(path.to_path_buf())
}

#[allow(clippy::disallowed_methods)]
fn open(inputs: &Fields) -> Result<(Value, Vec<u8>, PathBuf), String> {
    let path = path_of(inputs.get("mesh").unwrap_or(&Value::Null));
    if path.is_empty() {
        return Err("Nothing in 3D model: wire a model in or pick one in the details.".into());
    }
    let source = PathBuf::from(&path);
    let name = file_name(&source);
    if !source.is_file() {
        return Err(format!("3D model {name} isn't on this PC any more."));
    }
    if source.extension().map(|e| e.to_string_lossy().to_lowercase()) != Some("glb".into()) {
        return Err(format!("{name} isn't a GLB. These tools work on GLB files; turn it into one with Convert 3D model first."));
    }
    let (gltf, binary) = read(&source)?;
    Ok((gltf, binary, source))
}

fn stem(path: &Path) -> String {
    path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

fn save(gltf: &mut Value, binary: &[u8], folder: &Path, source: &Path, data_dir: &Path) -> Result<Value, String> {
    let target = write(gltf, binary, &folder.join(format!("{}.glb", stem(source))))?;
    Ok(with_url(data_dir, &file_ref(&target.to_string_lossy(), "mesh")))
}

// --------------------------------------------------------------------------- math (column-major 4x4)

fn identity() -> M4 {
    [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0]
}

fn mul(a: &M4, b: &M4) -> M4 {
    let mut out = [0.0; 16];
    for col in 0..4 {
        for row in 0..4 {
            out[col * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[col * 4 + k]).sum();
        }
    }
    out
}

fn nums(raw: &Value, fallback: &[f64]) -> Vec<f64> {
    match raw.as_array() {
        Some(items) => (0..fallback.len()).map(|i| items.get(i).and_then(Value::as_f64).unwrap_or(fallback[i])).collect(),
        None => fallback.to_vec(),
    }
}

fn trs(node: &Value) -> M4 {
    if let Some(m) = node["matrix"].as_array().filter(|m| m.len() == 16) {
        let mut out = [0.0; 16];
        for (i, v) in m.iter().enumerate() {
            out[i] = v.as_f64().unwrap_or(0.0);
        }
        return out;
    }
    let t = nums(&node["translation"], &[0.0, 0.0, 0.0]);
    let q = nums(&node["rotation"], &[0.0, 0.0, 0.0, 1.0]);
    let s = nums(&node["scale"], &[1.0, 1.0, 1.0]);
    let (qx, qy, qz, qw) = (q[0], q[1], q[2], q[3]);
    let (xx, yy, zz) = (qx * qx, qy * qy, qz * qz);
    let (xy, xz, yz, wx, wy, wz) = (qx * qy, qx * qz, qy * qz, qw * qx, qw * qy, qw * qz);
    [
        (1.0 - 2.0 * (yy + zz)) * s[0], 2.0 * (xy + wz) * s[0], 2.0 * (xz - wy) * s[0], 0.0,
        2.0 * (xy - wz) * s[1], (1.0 - 2.0 * (xx + zz)) * s[1], 2.0 * (yz + wx) * s[1], 0.0,
        2.0 * (xz + wy) * s[2], 2.0 * (yz - wx) * s[2], (1.0 - 2.0 * (xx + yy)) * s[2], 0.0,
        t[0], t[1], t[2], 1.0,
    ]
}

fn apply(m: &M4, p: [f64; 3]) -> [f64; 3] {
    let [x, y, z] = p;
    [m[0] * x + m[4] * y + m[8] * z + m[12], m[1] * x + m[5] * y + m[9] * z + m[13], m[2] * x + m[6] * y + m[10] * z + m[14]]
}

fn scene_roots(gltf: &Value) -> Vec<i64> {
    let scenes = gltf["scenes"].as_array().cloned().unwrap_or_default();
    let index = gltf["scene"].as_i64().unwrap_or(0);
    if !scenes.is_empty() && (0..scenes.len() as i64).contains(&index) {
        return scenes[index as usize]["nodes"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
    }
    let nodes = gltf["nodes"].as_array().cloned().unwrap_or_default();
    let children: std::collections::HashSet<i64> = nodes.iter().flat_map(|n| n["children"].as_array().cloned().unwrap_or_default()).filter_map(|c| c.as_i64()).collect();
    (0..nodes.len() as i64).filter(|i| !children.contains(i)).collect()
}

/// `_mesh_nodes`: (node index, world matrix) of every node that draws a mesh.
fn mesh_nodes(gltf: &Value) -> Vec<(usize, M4)> {
    let nodes = gltf["nodes"].as_array().cloned().unwrap_or_default();
    let mut stack: Vec<(i64, M4)> = scene_roots(gltf).into_iter().map(|i| (i, identity())).collect();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    while let Some((index, parent)) = stack.pop() {
        if !(0..nodes.len() as i64).contains(&index) || !seen.insert(index) {
            continue;
        }
        let node = &nodes[index as usize];
        let world = mul(&parent, &trs(node));
        if !node["mesh"].is_null() {
            out.push((index as usize, world));
        }
        stack.extend(node["children"].as_array().into_iter().flatten().filter_map(Value::as_i64).map(|c| (c, world)));
    }
    out
}

fn positions(gltf: &Value, binary: &[u8], accessor: usize) -> Vec<[f64; 3]> {
    let acc = &gltf["accessors"][accessor];
    if acc["componentType"].as_i64() != Some(FLOAT) || acc["type"] != "VEC3" || acc["bufferView"].is_null() {
        return Vec::new();
    }
    let view = &gltf["bufferViews"][acc["bufferView"].as_u64().unwrap_or(0) as usize];
    let start = (view["byteOffset"].as_u64().unwrap_or(0) + acc["byteOffset"].as_u64().unwrap_or(0)) as usize;
    let stride = view["byteStride"].as_u64().filter(|s| *s > 0).unwrap_or(12) as usize;
    let float = |at: usize| binary.get(at..at + 4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64).unwrap_or(0.0);
    (0..acc["count"].as_u64().unwrap_or(0) as usize).map(|i| start + i * stride).map(|at| [float(at), float(at + 4), float(at + 8)]).collect()
}

/// `bounds`: the world box of everything drawn, and the vertex average (box centre unless `points`).
pub fn bounds(gltf: &Value, binary: &[u8], points: bool) -> Result<([f64; 3], [f64; 3], [f64; 3]), String> {
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    let (mut total, mut count) = ([0.0; 3], 0usize);
    for (node_index, world) in mesh_nodes(gltf) {
        let mesh = &gltf["meshes"][gltf["nodes"][node_index]["mesh"].as_u64().unwrap_or(0) as usize];
        for prim in mesh["primitives"].as_array().into_iter().flatten() {
            let Some(pos) = prim["attributes"]["POSITION"].as_u64().map(|p| p as usize) else { continue };
            let acc = &gltf["accessors"][pos];
            if points {
                let verts = positions(gltf, binary, pos);
                for v in &verts {
                    let w = apply(&world, *v);
                    (0..3).for_each(|a| total[a] += w[a]);
                }
                count += verts.len();
            }
            let (mut amin, mut amax) = (nums(&acc["min"], &[f64::NAN; 3]), nums(&acc["max"], &[f64::NAN; 3]));
            if !(acc["min"].is_array() && acc["max"].is_array()) {
                let verts = positions(gltf, binary, pos);
                if verts.is_empty() {
                    continue;
                }
                amin = (0..3).map(|i| verts.iter().map(|v| v[i]).fold(f64::INFINITY, f64::min)).collect();
                amax = (0..3).map(|i| verts.iter().map(|v| v[i]).fold(f64::NEG_INFINITY, f64::max)).collect();
            }
            for cx in [amin[0], amax[0]] {
                for cy in [amin[1], amax[1]] {
                    for cz in [amin[2], amax[2]] {
                        let w = apply(&world, [cx, cy, cz]);
                        for a in 0..3 {
                            lo[a] = lo[a].min(w[a]);
                            hi[a] = hi[a].max(w[a]);
                        }
                    }
                }
            }
        }
    }
    if lo[0] == f64::INFINITY {
        return Err("That model has no geometry to measure.".into());
    }
    let mass = if points && count > 0 { total.map(|t| t / count as f64) } else { [0, 1, 2].map(|i| (lo[i] + hi[i]) / 2.0) };
    // UEFN can crash on a model moved or scaled by a NaN.
    if ![lo, hi, mass].iter().flatten().all(|v| v.is_finite()) {
        return Err("That model has points that are not numbers. Export it again.".into());
    }
    Ok((lo, hi, mass))
}

/// `_wrap`: the scene under one new root that moves / turns / scales all of it.
fn wrap(gltf: &mut Value, translation: Option<[f64; 3]>, rotation: Option<[f64; 4]>, scale: Option<[f64; 3]>) {
    let roots = scene_roots(gltf);
    // UEFN names assets and bones after nodes: no space in it.
    let mut node = json!({"name": "DuckyTransform", "children": roots});
    if let Some(t) = translation {
        node["translation"] = json!(t);
    }
    if let Some(r) = rotation {
        node["rotation"] = json!(r);
    }
    if let Some(s) = scale {
        node["scale"] = json!(s);
    }
    if !gltf["nodes"].is_array() {
        gltf["nodes"] = json!([]);
    }
    let nodes = gltf["nodes"].as_array_mut().expect("nodes list");
    nodes.push(node);
    let index = nodes.len() - 1;
    if !gltf["scenes"].is_array() || gltf["scenes"].as_array().is_some_and(Vec::is_empty) {
        gltf["scenes"] = json!([{}]);
    }
    let count = gltf["scenes"].as_array().map_or(1, Vec::len) as i64;
    let scene = gltf["scene"].as_i64().filter(|s| (0..count).contains(s)).unwrap_or(0);
    gltf["scenes"][scene as usize]["nodes"] = json!([index]);
    gltf["scene"] = json!(scene);
}

fn title(key: &str) -> String {
    let mut chars = key.chars();
    chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
}

/// `_num`: a number from the wired pin, else the details; None when neither is set.
pub fn num(inputs: &Fields, cfg: &Fields, key: &str) -> Result<Option<f64>, String> {
    for raw in [inputs.get(key), cfg.get(key)].into_iter().flatten() {
        match raw {
            Value::Null => continue,
            Value::String(s) if s.is_empty() => continue,
            Value::Number(n) => return Ok(n.as_f64()),
            Value::Bool(b) => return Ok(Some(*b as i64 as f64)),
            Value::String(s) => return s.trim().parse::<f64>().ok().filter(|v| v.is_finite()).map(Some).ok_or_else(|| format!("{} must be a number, not {}.", title(key), repr(raw))),
            other => return Err(format!("{} must be a number, not {}.", title(key), repr(other))),
        }
    }
    Ok(None)
}

fn step(outputs: Value, result: Value) -> Fields {
    [("ok".to_string(), json!(true)), ("outputs".to_string(), outputs), ("result".to_string(), result)].into_iter().collect()
}

fn round6(v: f64) -> f64 {
    (v * 1e6).round() / 1e6
}

// --------------------------------------------------------------------------- nodes

fn info(inputs: &Fields) -> Result<Fields, String> {
    let (gltf, binary, _) = open(inputs)?;
    let (lo, hi, _) = bounds(&gltf, &binary, false)?;
    let mut triangles = 0i64;
    for mesh in gltf["meshes"].as_array().into_iter().flatten() {
        for prim in mesh["primitives"].as_array().into_iter().flatten() {
            if prim["mode"].as_i64().unwrap_or(4) != 4 {
                continue;
            }
            let reference = if prim.get("indices").is_some() { &prim["indices"] } else { &prim["attributes"]["POSITION"] };
            if let Some(r) = reference.as_u64() {
                triangles += gltf["accessors"][r as usize]["count"].as_i64().unwrap_or(0) / 3;
            }
        }
    }
    let (w, h, d) = (round6(hi[0] - lo[0]), round6(hi[1] - lo[1]), round6(hi[2] - lo[2]));
    let details = json!({
        "width": w, "height": h, "depth": d, "triangles": triangles,
        "materials": gltf["materials"].as_array().map_or(0, Vec::len),
        "rigged": gltf["skins"].as_array().is_some_and(|s| !s.is_empty()),
        "animations": gltf["animations"].as_array().map_or(0, Vec::len),
    });
    Ok(step(json!({"width": w, "height": h, "depth": d, "triangles": triangles, "info": details}), details))
}

pub fn fit_box(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let (mut gltf, binary, source) = open(inputs)?;
    let (lo, hi, _) = bounds(&gltf, &binary, false)?;
    let size = [0, 1, 2].map(|i| hi[i] - lo[i]);
    let wanted = [num(inputs, cfg, "width")?, num(inputs, cfg, "height")?, num(inputs, cfg, "depth")?];
    if wanted.iter().all(Option::is_none) {
        return Err("Set a width, height or depth to fit into.".into());
    }
    if wanted.iter().flatten().any(|v| *v <= 0.0) {
        return Err("Sizes must be more than 0.".into());
    }
    let ratios: Vec<Option<f64>> = (0..3).map(|i| wanted[i].filter(|_| size[i] > 0.0).map(|w| w / size[i])).collect();
    let scale = if cfg.get("stretch") == Some(&Value::Bool(true)) {
        [0, 1, 2].map(|i| ratios[i].unwrap_or(1.0))
    } else {
        [ratios.iter().flatten().cloned().fold(f64::INFINITY, f64::min); 3]
    };
    if !scale.iter().all(|s| s.is_finite() && *s > 0.0) {
        return Err("That model is flat on the side you set. Set another side.".into());
    }
    let (least, most) = (scale.iter().cloned().fold(f64::INFINITY, f64::min), scale.iter().cloned().fold(0.0, f64::max));
    if most - least > most * 1e-5 && gltf["skins"].as_array().is_some_and(|s| !s.is_empty()) {
        return Err("That model has a skeleton, and stretching it unevenly breaks its bones in UEFN. Turn off Stretch to every size.".into());
    }
    wrap(&mut gltf, None, None, Some(scale));
    let new = [0, 1, 2].map(|i| size[i] * scale[i]);
    let mesh = save(&mut gltf, &binary, folder, &source, data_dir)?;
    Ok(step(json!({"mesh": mesh}), json!({"width": new[0], "height": new[1], "depth": new[2], "scale": scale})))
}

pub fn set_origin(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let (mut gltf, binary, source) = open(inputs)?;
    let mut modes = Vec::new();
    for axis in ["x", "y", "z"] {
        let raw = [inputs.get(axis), cfg.get(axis)].into_iter().flatten().find(|v| super::super::expr::truthy(v)).map(super::py_text);
        let mode = raw.unwrap_or_else(|| if axis == "y" { "min".into() } else { "center".into() }).trim().to_lowercase();
        if !ORIGIN_MODES.contains(&mode.as_str()) {
            return Err(format!("{} must be one of {}.", axis.to_uppercase(), ORIGIN_MODES.join(", ")));
        }
        modes.push(mode);
    }
    let (lo, hi, mass) = bounds(&gltf, &binary, modes.iter().any(|m| m == "mass"))?;
    let center = [0, 1, 2].map(|i| (lo[i] + hi[i]) / 2.0);
    let shift = [0, 1, 2].map(|i| match modes[i].as_str() {
        "keep" => 0.0,
        "min" => -lo[i],
        "max" => -hi[i],
        "mass" => -mass[i],
        _ => -center[i],
    });
    wrap(&mut gltf, Some(shift), None, None);
    let mesh = save(&mut gltf, &binary, folder, &source, data_dir)?;
    Ok(step(json!({"mesh": mesh}), json!({"moved_by": shift, "x": modes[0], "y": modes[1], "z": modes[2]})))
}

/// `_quat`: X, then Y, then Z (degrees) as [x, y, z, w].
fn quat(x: f64, y: f64, z: f64) -> [f64; 4] {
    let (hx, hy, hz) = (x.to_radians() / 2.0, y.to_radians() / 2.0, z.to_radians() / 2.0);
    let (cx, sx, cy, sy, cz, sz) = (hx.cos(), hx.sin(), hy.cos(), hy.sin(), hz.cos(), hz.sin());
    [sx * cy * cz - cx * sy * sz, cx * sy * cz + sx * cy * sz, cx * cy * sz - sx * sy * cz, cx * cy * cz + sx * sy * sz]
}

fn rotate(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let (mut gltf, binary, source) = open(inputs)?;
    let turns = [num(inputs, cfg, "x")?.unwrap_or(0.0), num(inputs, cfg, "y")?.unwrap_or(0.0), num(inputs, cfg, "z")?.unwrap_or(0.0)];
    if turns.iter().all(|t| *t == 0.0) {
        return Err("Set how many degrees to turn around X, Y or Z.".into());
    }
    wrap(&mut gltf, None, Some(quat(turns[0], turns[1], turns[2])), None);
    let mesh = save(&mut gltf, &binary, folder, &source, data_dir)?;
    Ok(step(json!({"mesh": mesh}), json!({"degrees": turns})))
}

// --------------------------------------------------------------------------- textures

#[allow(clippy::disallowed_methods)]
fn image_bytes(gltf: &Value, binary: &[u8], texture: Option<u64>, base: &Path) -> Option<Vec<u8>> {
    use base64::Engine;
    let source = gltf["textures"].get(texture? as usize)?["source"].as_u64()?;
    let image = gltf["images"].get(source as usize)?;
    if let Some(view) = image["bufferView"].as_u64() {
        let view = &gltf["bufferViews"][view as usize];
        let start = view["byteOffset"].as_u64().unwrap_or(0) as usize;
        return binary.get(start..start + view["byteLength"].as_u64()? as usize).map(<[u8]>::to_vec);
    }
    let uri = image["uri"].as_str().unwrap_or_default();
    if let Some(data) = uri.strip_prefix("data:") {
        return base64::engine::general_purpose::STANDARD.decode(data.split_once(',')?.1).ok();
    }
    let file = base.join(uri);
    (!uri.is_empty() && file.is_file()).then(|| std::fs::read(file).ok()).flatten()
}

fn slot(raw: &Value) -> Option<u64> {
    raw.get("index").and_then(Value::as_u64)
}

fn extract_textures(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let (gltf, binary, source) = open(inputs)?;
    let name = file_name(&source);
    let materials = gltf["materials"].as_array().cloned().unwrap_or_default();
    if materials.is_empty() {
        return Err(format!("{name} has no materials."));
    }
    let index = num(inputs, cfg, "material")?.unwrap_or(0.0).trunc() as i64;
    if !(0..materials.len() as i64).contains(&index) {
        return Err(format!("{name} has {} material(s); pick 0 to {}.", materials.len(), materials.len() - 1));
    }
    let mat = &materials[index as usize];
    let pbr = &mat["pbrMetallicRoughness"];
    #[allow(clippy::disallowed_methods)]
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let base = source.parent().unwrap_or(Path::new(".")).to_path_buf();
    let mut out: Fields = MAPS.iter().map(|m| (m.to_string(), Value::Null)).collect();
    let mut save_map = |map: &str, raw: Option<Vec<u8>>, channel: Option<usize>| -> Result<(), String> {
        let Some(raw) = raw else { return Ok(()) };
        let img = image::load_from_memory(&raw).map_err(|e| e.to_string())?;
        let target = folder.join(format!("{map}.png"));
        match channel {
            Some(c) => {
                let rgb = img.to_rgb8();
                let gray = image::GrayImage::from_fn(rgb.width(), rgb.height(), |x, y| image::Luma([rgb.get_pixel(x, y)[c]]));
                gray.save_with_format(&target, image::ImageFormat::Png).map_err(|e| e.to_string())?;
            }
            None => img.save_with_format(&target, image::ImageFormat::Png).map_err(|e| e.to_string())?,
        }
        out.insert(map.into(), with_url(data_dir, &file_ref(&target.to_string_lossy(), "image")));
        Ok(())
    };
    save_map("base_color", image_bytes(&gltf, &binary, slot(&pbr["baseColorTexture"]), &base), None)?;
    let mr = image_bytes(&gltf, &binary, slot(&pbr["metallicRoughnessTexture"]), &base);
    save_map("roughness", mr.clone(), Some(1))?;
    save_map("metallic", mr, Some(2))?;
    save_map("normal", image_bytes(&gltf, &binary, slot(&mat["normalTexture"]), &base), None)?;
    save_map("occlusion", image_bytes(&gltf, &binary, slot(&mat["occlusionTexture"]), &base), Some(0))?;
    save_map("emissive", image_bytes(&gltf, &binary, slot(&mat["emissiveTexture"]), &base), None)?;
    let found: Vec<&str> = MAPS.iter().copied().filter(|m| !out[*m].is_null()).collect();
    if found.is_empty() {
        return Err(format!("Material {index} of {name} has no texture maps."));
    }
    let label = mat.get("name").filter(|n| super::super::expr::truthy(n)).cloned().unwrap_or(json!(index));
    Ok(step(Value::Object(out), json!({"material": label, "maps": found})))
}

fn png(img: &image::DynamicImage) -> Result<Vec<u8>, String> {
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png).map_err(|e| e.to_string())?;
    Ok(buf.into_inner())
}

/// A picture no longer than [`MAX_TEXTURE`] on any side, its proportions kept.
fn within_limit(img: image::DynamicImage) -> image::DynamicImage {
    let longest = img.width().max(img.height());
    if longest <= MAX_TEXTURE {
        return img;
    }
    let side = |n: u32| ((n as f64 * MAX_TEXTURE as f64 / longest as f64 + 0.5) as u32).max(1);
    img.resize_exact(side(img.width()), side(img.height()), image::imageops::FilterType::Lanczos3)
}

fn add_image(gltf: &mut Value, binary: &mut Vec<u8>, png: Vec<u8>) -> usize {
    binary.resize(binary.len() + (4 - binary.len() % 4) % 4, 0);
    for key in ["bufferViews", "images", "textures"] {
        if !gltf[key].is_array() {
            gltf[key] = json!([]);
        }
    }
    if !gltf["buffers"].is_array() {
        gltf["buffers"] = json!([{"byteLength": 0}]);
    }
    let push = |gltf: &mut Value, key: &str, item: Value| -> usize {
        let list = gltf[key].as_array_mut().expect("list");
        list.push(item);
        list.len() - 1
    };
    let view = push(gltf, "bufferViews", json!({"buffer": 0, "byteOffset": binary.len(), "byteLength": png.len()}));
    binary.extend(png);
    let image = push(gltf, "images", json!({"bufferView": view, "mimeType": "image/png"}));
    push(gltf, "textures", json!({"source": image}))
}

#[allow(clippy::disallowed_methods)]
fn apply_textures(inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let (mut gltf, mut binary, source) = open(inputs)?;
    let load = |pin: &str| -> Result<Option<image::DynamicImage>, String> {
        let path = path_of(inputs.get(pin).unwrap_or(&Value::Null));
        if path.is_empty() {
            return Ok(None);
        }
        if !Path::new(&path).is_file() {
            return Err(format!("{} image {} isn't on this PC any more.", pin.split('_').map(title).collect::<Vec<_>>().join(" "), file_name(Path::new(&path))));
        }
        image::open(&path).map(|img| Some(within_limit(img))).map_err(|e| e.to_string())
    };
    let names = ["base_color", "roughness", "metallic", "normal", "occlusion"];
    let mut maps = Vec::new();
    for name in names {
        maps.push(load(name)?);
    }
    if maps.iter().all(Option::is_none) {
        return Err("Wire at least one texture map in.".into());
    }
    let [base_color, roughness, metallic, normal, occlusion] = <[Option<image::DynamicImage>; 5]>::try_from(maps.clone()).expect("five maps");
    if gltf["materials"].as_array().is_none_or(Vec::is_empty) {
        gltf["materials"] = json!([{"name": "Ducky material", "pbrMetallicRoughness": {}}]);
        for mesh in gltf["meshes"].as_array_mut().into_iter().flatten() {
            for prim in mesh["primitives"].as_array_mut().into_iter().flatten() {
                if prim.get("material").is_none() {
                    prim["material"] = json!(0);
                }
            }
        }
    }
    let mut slots: std::collections::HashMap<&str, usize> = Default::default();
    if let Some(img) = &base_color {
        slots.insert("base", add_image(&mut gltf, &mut binary, png(&image::DynamicImage::ImageRgba8(img.to_rgba8()))?));
    }
    if let Some(img) = &normal {
        slots.insert("normal", add_image(&mut gltf, &mut binary, png(&image::DynamicImage::ImageRgb8(img.to_rgb8()))?));
    }
    if let Some(img) = &occlusion {
        slots.insert("occlusion", add_image(&mut gltf, &mut binary, png(&image::DynamicImage::ImageRgb8(image::DynamicImage::ImageLuma8(img.to_luma8()).to_rgb8()))?));
    }
    if roughness.is_some() || metallic.is_some() {
        let first = roughness.as_ref().or(metallic.as_ref()).expect("a map");
        let (w, h) = (first.width(), first.height());
        let pbr0 = gltf["materials"][0]["pbrMetallicRoughness"].clone();
        let channel = |img: &Option<image::DynamicImage>, factor: &str| -> image::GrayImage {
            match img {
                Some(i) => image::imageops::resize(&i.to_luma8(), w, h, image::imageops::FilterType::Nearest),
                None => image::GrayImage::from_pixel(w, h, image::Luma([(255.0 * pbr0[factor].as_f64().unwrap_or(1.0)).round() as u8])),
            }
        };
        let (rough, metal) = (channel(&roughness, "roughnessFactor"), channel(&metallic, "metallicFactor"));
        let merged = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([255, rough.get_pixel(x, y)[0], metal.get_pixel(x, y)[0]]));
        slots.insert("mr", add_image(&mut gltf, &mut binary, png(&image::DynamicImage::ImageRgb8(merged))?));
    }
    let count = gltf["materials"].as_array().map_or(0, Vec::len);
    for mat in gltf["materials"].as_array_mut().into_iter().flatten() {
        if !mat["pbrMetallicRoughness"].is_object() {
            mat["pbrMetallicRoughness"] = json!({});
        }
        let pbr = mat["pbrMetallicRoughness"].as_object_mut().expect("pbr");
        if let Some(i) = slots.get("base") {
            pbr.insert("baseColorTexture".into(), json!({"index": i}));
            pbr.remove("baseColorFactor");
        }
        if let Some(i) = slots.get("mr") {
            pbr.insert("metallicRoughnessTexture".into(), json!({"index": i}));
            pbr.insert("roughnessFactor".into(), json!(1.0));
            pbr.insert("metallicFactor".into(), json!(1.0));
        }
        if let Some(i) = slots.get("normal") {
            mat["normalTexture"] = json!({"index": i});
        }
        if let Some(i) = slots.get("occlusion") {
            mat["occlusionTexture"] = json!({"index": i});
        }
    }
    let applied: Vec<&str> = names.iter().zip(&maps).filter(|(_, m)| m.is_some()).map(|(n, _)| *n).collect();
    let mesh = save(&mut gltf, &binary, folder, &source, data_dir)?;
    Ok(step(json!({"mesh": mesh}), json!({"applied": applied, "materials": count})))
}

/// One mesh step, or None when `ntype` isn't one.
pub fn run(ntype: &str, cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Option<Result<Fields, String>> {
    Some(match ntype {
        "mesh.info" => info(inputs),
        "mesh.fit_box" => fit_box(cfg, inputs, folder, data_dir),
        "mesh.set_origin" => set_origin(cfg, inputs, folder, data_dir),
        "mesh.rotate" => rotate(cfg, inputs, folder, data_dir),
        "mesh.textures_extract" => extract_textures(cfg, inputs, folder, data_dir),
        "mesh.textures_apply" => apply_textures(inputs, folder, data_dir),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One triangle from (0,0,0) to (2,4,6), no min/max on its accessor.
    pub fn triangle(path: &Path) {
        let mut binary = Vec::new();
        for v in [0.0f32, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 4.0, 6.0] {
            binary.extend(v.to_le_bytes());
        }
        let mut gltf = json!({
            "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}], "nodes": [{"mesh": 0}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
            "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"}],
            "bufferViews": [{"buffer": 0, "byteLength": 36}], "buffers": [{"byteLength": 36}],
        });
        write(&mut gltf, &binary, path).unwrap();
    }

    #[test]
    fn measures_fits_and_moves() {
        let dir = std::env::temp_dir().join(format!("wf-glb-{}", crate::api::uuid4()));
        let src = dir.join("tri.glb");
        triangle(&src);
        let inputs: Fields = [("mesh".to_string(), json!(src.to_string_lossy()))].into_iter().collect();
        let got = run("mesh.info", &Fields::new(), &inputs, &dir, &dir).unwrap().unwrap();
        assert_eq!(got["outputs"]["height"], 4.0);
        assert_eq!(got["outputs"]["triangles"], 1);
        let cfg: Fields = [("height".to_string(), json!(2))].into_iter().collect();
        let fit = run("mesh.fit_box", &cfg, &inputs, &dir.join("fit"), &dir).unwrap().unwrap();
        assert_eq!(fit["result"]["scale"], json!([0.5, 0.5, 0.5]));
        for bad in ["nan", "inf"] {
            let cfg: Fields = [("height".to_string(), json!(bad))].into_iter().collect();
            assert_eq!(run("mesh.fit_box", &cfg, &inputs, &dir.join("fit"), &dir).unwrap(), Err(format!("Height must be a number, not '{bad}'.")));
        }
        let moved = run("mesh.set_origin", &Fields::new(), &inputs, &dir.join("o"), &dir).unwrap().unwrap();
        assert_eq!(moved["result"]["moved_by"], json!([-1.0, -0.0, -3.0]));
        let (gltf, _) = read(Path::new(moved["outputs"]["mesh"]["path"].as_str().unwrap())).unwrap();
        assert_eq!(gltf["scenes"][0]["nodes"], json!([1]));
        assert_eq!(gltf["nodes"][1]["name"], "DuckyTransform");
        assert_eq!(run("mesh.rotate", &Fields::new(), &inputs, &dir, &dir).unwrap(), Err("Set how many degrees to turn around X, Y or Z.".into()));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The same cases as `test_glbops.py`.
    #[test]
    fn a_rigged_model_is_never_stretched_unevenly() {
        let dir = std::env::temp_dir().join(format!("wf-glb-{}", crate::api::uuid4()));
        let (plain, rigged) = (dir.join("plain.glb"), dir.join("rigged.glb"));
        triangle(&plain);
        let (mut gltf, binary) = read(&plain).unwrap();
        // 300 bones, as a big character has.
        gltf["nodes"].as_array_mut().unwrap().extend((0..300).map(|i| json!({"name": format!("bone{i}")})));
        gltf["skins"] = json!([{"joints": (1..=300).collect::<Vec<_>>()}]);
        write(&mut gltf, &binary, &rigged).unwrap();
        let fit = |src: &Path, sizes: Value| {
            let inputs: Fields = [("mesh".to_string(), json!(src.to_string_lossy()))].into_iter().collect();
            run("mesh.fit_box", sizes.as_object().unwrap(), &inputs, &dir.join("fit"), &dir).unwrap().map(|out| out["result"]["scale"].clone())
        };
        // The model is 2 x 4 x 6: a height of 8 alone is the scale (1, 2, 1).
        let why = fit(&rigged, json!({"height": 8, "stretch": true})).unwrap_err();
        assert!(why.contains("skeleton") && why.contains("Turn off Stretch"), "{why}");
        assert_eq!(fit(&plain, json!({"height": 8, "stretch": true})), Ok(json!([1.0, 2.0, 1.0])));
        assert_eq!(fit(&rigged, json!({"height": 8})), Ok(json!([2.0, 2.0, 2.0])));
        assert_eq!(fit(&rigged, json!({"width": 4, "height": 8, "depth": 12, "stretch": true})), Ok(json!([2.0, 2.0, 2.0])), "even on every side");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_texture_over_the_limit_is_made_smaller() {
        let size = |w, h| {
            let img = within_limit(image::DynamicImage::new_rgb8(w, h));
            (img.width(), img.height())
        };
        assert_eq!(size(8192, 100), (4096, 50));
        assert_eq!(size(3, 5000), (2, 4096));
        assert_eq!(size(1, 9000), (1, 4096));
        assert_eq!(size(4096, 7), (4096, 7));
    }
}
