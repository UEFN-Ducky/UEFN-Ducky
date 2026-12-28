//! Text to vector (`backend/search/embedder.py`): the model2vec static embedding
//! `potion-base-8M`. Tokenize, take the mean of the tokens' rows, L2-normalise: the
//! same steps and the same model files as Python, so stored vectors stay valid.
//!
//! Nothing here touches the network. No model folder: [`get`] is None and search runs
//! on keywords alone. Loading and encoding block: call them inside `spawn_blocking`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde_json::{json, Value};
use tokenizers::Tokenizer;

use crate::skills::frontmatter::read;

pub const MATRIX_FILE: &str = "embeddings.f16.npy";
pub const TOKENIZER_FILE: &str = "tokenizer.json";
/// model2vec's encode() limit: texts are cut to this many tokens.
pub const MAX_TOKENS: usize = 512;

static LOADED: OnceLock<Result<Arc<Embedder>, String>> = OnceLock::new();

/// The folder holding the model files, or None when this build has none.
pub fn model_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::var_os("DUCKY_SEARCH_MODEL_DIR").map(PathBuf::from).filter(|d| !d.as_os_str().is_empty()) {
        candidates.push(dir);
    }
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
        candidates.push(crate::bundle_dir(&exe_dir).join("models").join("search"));
        candidates.push(exe_dir.join("models").join("search"));
    }
    // Source checkout: build/fetch_search_model.py writes here.
    candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../build/search-model"));
    candidates.into_iter().find(|dir| dir.join(MATRIX_FILE).is_file() && dir.join(TOKENIZER_FILE).is_file())
}

/// `potion-base-8M@<revision[:8]>`, stored with every vector.
pub fn model_id(folder: &Path) -> String {
    let manifest: Value = read(&folder.join("manifest.json")).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    let name = manifest["model"].as_str().filter(|s| !s.is_empty()).unwrap_or("potion-base-8M");
    let name = name.rsplit('/').next().unwrap_or(name).to_string();
    let rev: String = manifest["revision"].as_str().unwrap_or_default().chars().take(8).collect();
    if rev.is_empty() { name } else { format!("{name}@{rev}") }
}

/// IEEE half to single precision.
pub fn f16_to_f32(h: u16) -> f32 {
    let sign = u32::from(h >> 15) << 31;
    let exp = u32::from((h >> 10) & 0x1f);
    let mant = u32::from(h & 0x3ff);
    let bits = match (exp, mant) {
        (0, 0) => sign,
        (0, _) => {
            let (mut e, mut m) = (113u32, mant);
            while m & 0x400 == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((m & 0x3ff) << 13)
        }
        (31, _) => sign | 0x7f80_0000 | (mant << 13),
        _ => sign | ((exp + 112) << 23) | (mant << 13),
    };
    f32::from_bits(bits)
}

/// A 2-D little-endian float16 `.npy`: `(rows, dim, raw halves)`.
#[allow(clippy::disallowed_methods)]
fn load_npy(path: &Path) -> Result<(usize, usize, Vec<u16>), String> {
    let raw = std::fs::read(path).map_err(|e| format!("OSError: {e}"))?;
    if raw.len() < 10 || &raw[..6] != b"\x93NUMPY" {
        return Err("ValueError: not an .npy file".into());
    }
    let (len, start) = if raw[6] == 1 { (usize::from(u16::from_le_bytes([raw[8], raw[9]])), 10) } else {
        let b = raw.get(8..12).ok_or("ValueError: short header")?;
        (u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize, 12)
    };
    let header = std::str::from_utf8(raw.get(start..start + len).ok_or("ValueError: short header")?).map_err(|_| "ValueError: header")?;
    if !header.contains("'<f2'") || header.contains("'fortran_order': True") {
        return Err("ValueError: expected a C-order float16 matrix".into());
    }
    let shape = header.split("'shape':").nth(1).and_then(|s| s.split(')').next()).unwrap_or_default();
    let dims: Vec<usize> = shape.trim_start_matches([' ', '(']).split(',').filter_map(|d| d.trim().parse().ok()).collect();
    let [rows, dim] = dims[..] else { return Err("ValueError: expected a 2-D matrix".into()) };
    let data = &raw[start + len..];
    if data.len() < rows * dim * 2 {
        return Err("ValueError: matrix data is short".into());
    }
    Ok((rows, dim, data.as_chunks::<2>().0.iter().take(rows * dim).map(|b| u16::from_le_bytes(*b)).collect()))
}

/// One loaded model.
pub struct Embedder {
    halves: Vec<u16>,
    rows: usize,
    pub dim: usize,
    normalize: bool,
    pub model_id: String,
    tokenizer: Tokenizer,
    unk_id: Option<u32>,
    max_chars: usize,
}

impl Embedder {
    pub fn load(folder: &Path) -> Result<Embedder, String> {
        let (rows, dim, halves) = load_npy(&folder.join(MATRIX_FILE))?;
        let config: Value = read(&folder.join("config.json")).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
        let normalize = config.get("normalize").is_none_or(crate::store::pyjson::truthy);
        let mut tokenizer = Tokenizer::from_file(folder.join(TOKENIZER_FILE)).map_err(|e| format!("Exception: {e}"))?;
        tokenizer.with_padding(None);
        let truncation = tokenizers::TruncationParams { max_length: MAX_TOKENS, ..Default::default() };
        tokenizer.with_truncation(Some(truncation)).map_err(|e| format!("Exception: {e}"))?;
        let vocab: HashMap<String, u32> = tokenizer.get_vocab(true);
        let model: Value = read(&folder.join(TOKENIZER_FILE)).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
        let unk_id = model["model"]["unk_token"].as_str().and_then(|unk| vocab.get(unk).copied()).or_else(|| vocab.get("[UNK]").copied());
        let mut lengths: Vec<usize> = vocab.keys().map(|t| t.chars().count()).collect();
        lengths.sort_unstable();
        let median = lengths.get(lengths.len() / 2).copied().unwrap_or(4);
        // model2vec cuts the text to max_length * median token length before tokenizing.
        Ok(Embedder { halves, rows, dim, normalize, model_id: model_id(folder), tokenizer, unk_id, max_chars: MAX_TOKENS * median.max(1) })
    }

    /// One unit-length vector per text (zero for an empty one).
    pub fn encode(&self, texts: &[String]) -> Vec<Vec<f32>> {
        texts.iter().map(|text| self.encode_one(text)).collect()
    }

    fn encode_one(&self, text: &str) -> Vec<f32> {
        let mut out = vec![0f32; self.dim];
        let cut: String = text.chars().take(self.max_chars).collect();
        let Ok(enc) = self.tokenizer.encode(cut, false) else { return out };
        let ids: Vec<usize> = enc.get_ids().iter().filter(|id| Some(**id) != self.unk_id).map(|id| *id as usize).filter(|id| *id < self.rows).collect();
        if ids.is_empty() {
            return out;
        }
        // numpy's mean over axis 0: a float32 running sum per column, then one divide.
        for id in &ids {
            for (acc, half) in out.iter_mut().zip(&self.halves[id * self.dim..(id + 1) * self.dim]) {
                *acc += f16_to_f32(*half);
            }
        }
        let n = ids.len() as f32;
        out.iter_mut().for_each(|x| *x /= n);
        if self.normalize {
            let norm = out.iter().map(|x| f64::from(*x) * f64::from(*x)).sum::<f64>().sqrt() as f32;
            if norm != 0.0 {
                out.iter_mut().for_each(|x| *x /= norm);
            }
        }
        out
    }
}

/// float32 little-endian bytes, as numpy's `tobytes()` stores a vector.
/// The loaded model's weights in bytes, for the memory report (its tokenizer is not counted).
pub fn held() -> usize {
    LOADED.get().and_then(|loaded| loaded.as_ref().ok()).map_or(0, |model| model.halves.capacity() * 2)
}

pub fn to_bytes(vec: &[f32]) -> Vec<u8> {
    vec.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// The process-wide model, loaded on first use; None when unavailable. Blocks.
pub fn get() -> Option<Arc<Embedder>> {
    LOADED
        .get_or_init(|| match model_dir() {
            None => Err("no model folder".into()),
            Some(folder) => Embedder::load(&folder).map(Arc::new),
        })
        .as_ref()
        .ok()
        .cloned()
}

/// [`get`] off the async workers.
pub async fn get_async() -> Option<Arc<Embedder>> {
    if let Some(loaded) = LOADED.get() {
        return loaded.as_ref().ok().cloned();
    }
    tokio::task::spawn_blocking(get).await.ok().flatten()
}

/// What Settings shows; never loads the model.
pub fn model_status() -> Value {
    match LOADED.get() {
        Some(Ok(emb)) => json!({"model": emb.model_id, "model_loaded": true, "model_available": true, "model_error": ""}),
        current => {
            let folder = model_dir();
            let error = match current {
                Some(Err(reason)) => reason.clone(),
                _ if folder.is_none() => "no model folder".into(),
                _ => String::new(),
            };
            json!({"model": folder.as_deref().map(model_id).unwrap_or_default(), "model_loaded": false, "model_available": folder.is_some(), "model_error": error})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_widen_exactly() {
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0xc000), -2.0);
        assert_eq!(f16_to_f32(0x0001), 2f32.powi(-24));
        assert_eq!(f16_to_f32(0x7bff), 65504.0);
        assert!(f16_to_f32(0x7c00).is_infinite());
    }
}
