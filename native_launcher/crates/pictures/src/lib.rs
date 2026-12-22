//! The picture work behind `ducky_app/PIL`, the package plugins import as Pillow.
//!
//! Python holds each picture as a pointer to an [`Img`] and calls [`ducky_pictures_call`]
//! with an operation's name, its arguments as JSON, the pictures it works on and, for some,
//! raw bytes (a file, a lookup table, a font). A call answers with a new picture, with
//! bytes, or with an error's text.

mod draw;
mod file;
mod filter;
pub mod img;
mod ops;
mod shape;
mod text;

use img::{Img, Mode, Res};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

/// Goes up when Python and this library must change together.
const ABI: u32 = 2;

enum Answer {
    Nothing,
    Picture(Img),
    Bytes(Vec<u8>),
}

impl From<Value> for Answer {
    fn from(v: Value) -> Answer {
        Answer::Bytes(v.to_string().into_bytes())
    }
}

type SharedFace = Arc<Mutex<text::Face>>;

/// The last id given out, and every open font by its id.
static FONTS: LazyLock<Mutex<(u64, HashMap<u64, SharedFace>)>> = LazyLock::new(Default::default);

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn font(args: &Value) -> Res<SharedFace> {
    held(&FONTS).1.get(&args["font"].as_u64().unwrap_or(0)).cloned().ok_or_else(|| "the font is gone".into())
}

fn num(args: &Value, key: &str) -> Res<f64> {
    args[key].as_f64().ok_or_else(|| format!("{key} must be a number"))
}

fn int(args: &Value, key: &str) -> Res<i64> {
    num(args, key).map(|v| v as i64)
}

fn side(args: &Value, key: &str) -> Res<usize> {
    usize::try_from(int(args, key)?).map_err(|_| "Width and height must be >= 0".into())
}

fn word<'a>(args: &'a Value, key: &str) -> Res<&'a str> {
    args[key].as_str().ok_or_else(|| format!("{key} must be text"))
}

fn nums<const N: usize>(args: &Value, key: &str) -> Res<[f64; N]> {
    let list = args[key].as_array().map(|a| a.iter().filter_map(Value::as_f64).collect::<Vec<_>>()).unwrap_or_default();
    list.try_into().map_err(|_| format!("{key} needs {N} numbers"))
}

fn ints<const N: usize>(args: &Value, key: &str) -> Res<[i64; N]> {
    nums::<N>(args, key).map(|v| v.map(|v| v as i64))
}

fn ink(args: &Value, key: &str) -> Res<Vec<u8>> {
    let list = args[key].as_array().ok_or_else(|| format!("{key} must be a color"))?;
    Ok(list.iter().map(|v| v.as_i64().unwrap_or(0).clamp(0, 255) as u8).collect())
}

fn mode(args: &Value) -> Res<Mode> {
    Mode::parse(word(args, "mode")?)
}

fn run_draw(target: &mut Img, args: &Value) -> Res<()> {
    let flat = args["at"].as_array().map(|a| a.iter().filter_map(Value::as_f64).collect::<Vec<_>>()).unwrap_or_default();
    let at: Vec<(f64, f64)> = flat.as_chunks().0.iter().map(|&[x, y]| (x, y)).collect();
    let width = args["width"].as_i64();
    let edges = || nums::<4>(args, "at");
    let spans = match word(args, "shape")? {
        "point" => draw::points(&at),
        "line" => draw::line(&at, width.unwrap_or(1), args["round"] == json!(true)),
        "polygon" => match width {
            Some(w) => draw::polygon_rim(&at, w),
            None => draw::polygon(&at),
        },
        "rectangle" => draw::rectangle(edges()?, width)?,
        "ellipse" => draw::ellipse(edges()?, width)?,
        "rounded" => {
            let corners = nums::<4>(args, "corners")?.map(|v| v != 0.0);
            draw::rounded(edges()?, num(args, "radius")?, corners, width)?
        }
        kind @ ("arc" | "slice" | "chord") => {
            let kind = match kind {
                "arc" => draw::Part::Arc,
                "slice" => draw::Part::Slice,
                _ => draw::Part::Chord,
            };
            draw::part(kind, edges()?, num(args, "start")?, num(args, "end")?, width)?
        }
        other => return Err(format!("no shape {other:?}")),
    };
    spans.paint(target, &ink(args, "ink")?, args["blend"] == json!(true))
}

fn run_transform(source: &Img, args: &Value) -> Res<Img> {
    let out = Img::filled(source.mode, side(args, "w")?, side(args, "h")?, &ink(args, "fill")?)?;
    let boxes = args["boxes"].as_array().ok_or("boxes must be a list")?;
    let boxes = boxes
        .iter()
        .map(|b| {
            let map = match word(b, "map")? {
                "affine" => shape::Map::Affine(nums(b, "by")?),
                "perspective" => shape::Map::Perspective(nums(b, "by")?),
                "quad" => shape::Map::Quad(nums(b, "by")?),
                other => return Err(format!("no transform {other:?}")),
            };
            Ok((ints(b, "box")?, map))
        })
        .collect::<Res<Vec<_>>>()?;
    shape::transform(source, out, &boxes, shape::Filter::from_code(int(args, "filter")?)?)
}

/// Operations that change `target` in place.
fn change(op: &str, target: &mut Img, rest: &[&Img], args: &Value) -> Option<Res<()>> {
    Some(match op {
        "draw" => run_draw(target, args),
        "paste" => (|| {
            let at = ints(args, "at")?;
            let mask = args["masked"].as_bool().unwrap_or(false);
            if args["ink"].is_array() {
                let ink = ink(args, "ink")?;
                return ops::paste(target, ops::Source::Ink(&ink), at, ints(args, "size")?, rest.first().copied().filter(|_| mask));
            }
            let source = *rest.first().ok_or("paste needs a picture or a color")?;
            let size = [source.w as i64, source.h as i64];
            ops::paste(target, ops::Source::Picture(source), at, size, rest.get(1).copied().filter(|_| mask))
        })(),
        "put_alpha" => (|| {
            let alpha = rest.first().ok_or("putalpha needs a picture")?;
            if (alpha.w, alpha.h) != (target.w, target.h) || alpha.bands() != 1 {
                return Err("images do not match".into());
            }
            // Python converts first: a picture's bytes never move while Python points at them.
            if !target.mode.has_alpha() {
                return Err(format!("a {} picture has no alpha to put", target.mode.name()));
            }
            let n = target.bands();
            target.data.iter_mut().skip(n - 1).step_by(n).zip(&alpha.data).for_each(|(d, a)| *d = *a);
            Ok(())
        })(),
        "flood" => (|| {
            let [x, y] = ints(args, "at")?;
            let border = args["border"].is_array().then(|| ink(args, "border")).transpose()?;
            draw::flood(target, x, y, &ink(args, "ink")?, border.as_deref(), num(args, "thresh")?)
        })(),
        "text" => (|| {
            let face = font(args)?;
            let face = held(&face);
            let [x, y] = nums(args, "at")?;
            let line = word(args, "text")?;
            let (dx, dy) = face.origin(&face.room(line, 0), word(args, "anchor")?)?;
            let rim = args["stroke_ink"].is_array().then(|| ink(args, "stroke_ink")).transpose()?;
            let stroke = rim.as_deref().map(|i| (args["stroke"].as_i64().unwrap_or(0), i));
            face.draw(target, line, (x as f32 + dx, y as f32 + dy), &ink(args, "ink")?, stroke)
        })(),
        _ => return None,
    })
}

fn make(op: &str, pics: &[&Img], args: &Value, blob: &[u8]) -> Res<Answer> {
    let one = || pics.first().copied().ok_or_else(|| format!("{op} needs a picture"));
    let two = || pics.get(1).copied().ok_or_else(|| format!("{op} needs two pictures"));
    let picture = |made: Res<Img>| made.map(Answer::Picture);
    let ext = args["ext"].as_str().unwrap_or("");
    match op {
        "new" => picture(Img::filled(mode(args)?, side(args, "w")?, side(args, "h")?, &ink(args, "ink")?)),
        "from_bytes" => picture(Img::from_bytes(mode(args)?, side(args, "w")?, side(args, "h")?, blob.to_vec())),
        "copy" => Ok(Answer::Picture(one()?.clone())),
        "convert" => Ok(Answer::Picture(one()?.convert(mode(args)?))),
        "band" => picture(one()?.band(side(args, "band")?)),
        "merge" => picture(Img::merge(mode(args)?, pics)),
        "crop" => picture(one()?.crop(ints(args, "box")?)),
        "resize" => {
            let filter = shape::Filter::from_code(int(args, "filter")?)?;
            picture(shape::resize(one()?, side(args, "w")?, side(args, "h")?, filter, nums(args, "box")?))
        }
        "transpose" => picture(shape::transpose(one()?, int(args, "how")?)),
        "transform" => picture(run_transform(one()?, args)),
        "alpha_composite" => picture(ops::alpha_composite(one()?, two()?)),
        "blend" => picture(ops::blend(one()?, two()?, num(args, "part")? as f32)),
        "chop" => {
            let (scale, offset) = (args["scale"].as_f64().unwrap_or(1.0), args["offset"].as_f64().unwrap_or(0.0));
            if scale == 0.0 {
                return Err("scale can't be 0".into());
            }
            picture(ops::chop(word(args, "name")?, one()?, two()?, scale as f32, offset as f32))
        }
        "invert" => Ok(Answer::Picture(ops::invert(one()?))),
        "roll" => {
            let [dx, dy] = ints(args, "by")?;
            picture(ops::roll(one()?, dx, dy))
        }
        "point" => picture(ops::point(one()?, blob)),
        "quantize" => picture(ops::quantize(one()?, side(args, "colors")?)),
        "noise" => picture(ops::noise(side(args, "w")?, side(args, "h")?, num(args, "sigma")?, args["seed"].as_u64().unwrap_or(1))),
        "linear_gradient" => picture(ops::linear_gradient()),
        "radial_gradient" => picture(ops::radial_gradient()),
        "gaussian" | "box_blur" => {
            let [rx, ry] = nums(args, "radius")?;
            picture(if op == "gaussian" { filter::gaussian(one()?, rx, ry) } else { filter::box_blur(one()?, rx, ry, 1) })
        }
        "unsharp" => picture(filter::unsharp(one()?, num(args, "radius")?, int(args, "percent")? as i32, int(args, "threshold")? as i32)),
        "kernel" => {
            let k: Vec<f32> = args["kernel"].as_array().map(|a| a.iter().filter_map(Value::as_f64).map(|v| v as f32).collect()).unwrap_or_default();
            picture(filter::kernel(one()?, side(args, "side")?, &k, num(args, "scale")? as f32, num(args, "offset")? as f32))
        }
        "rank" => picture(filter::rank(one()?, side(args, "size")?, side(args, "rank")?)),
        "bbox" => Ok(json!(one()?.bbox(args["alpha_only"] == json!(true))).into()),
        "histogram" => Ok(json!(one()?.histogram(pics.get(1).copied())?).into()),
        "colors" => Ok(json!(ops::colors(one()?, side(args, "most")?)).into()),
        "describe" => file::describe(blob, ext).map(Into::into),
        "count" => file::count(blob, ext).map(|ms| json!(ms).into()),
        "read" => picture(file::read(blob, ext, side(args, "frame")?)),
        "write" => file::write(pics, word(args, "format")?, args).map(Answer::Bytes),
        "font" => {
            let face = text::Face::load(blob, args["index"].as_u64().unwrap_or(0) as u32, num(args, "size")? as f32)?;
            let mut fonts = held(&FONTS);
            fonts.0 += 1;
            let id = fonts.0;
            fonts.1.insert(id, Arc::new(Mutex::new(face)));
            Ok(json!(id).into())
        }
        "font_free" => {
            held(&FONTS).1.remove(&args["font"].as_u64().unwrap_or(0));
            Ok(Answer::Nothing)
        }
        "font_axes" => {
            let face = font(args)?;
            let mut face = held(&face);
            if let Some(values) = args["set"].as_array() {
                face.set_axes(&values.iter().filter_map(Value::as_f64).map(|v| v as f32).collect::<Vec<_>>());
            }
            let axes = face.axes().into_iter().map(|a| json!({"name": a.name, "minimum": a.min, "default": a.default, "maximum": a.max}));
            Ok(json!(axes.collect::<Vec<_>>()).into())
        }
        "font_metrics" => Ok(json!(held(&*font(args)?).metrics()).into()),
        "text_room" => {
            let face = font(args)?;
            let face = held(&face);
            let line = word(args, "text")?;
            let room = face.room(line, args["stroke"].as_i64().unwrap_or(0));
            let (x, y) = face.origin(&face.room(line, 0), word(args, "anchor")?)?;
            Ok(json!({"box": [room.x0, room.y0, room.x1, room.y1], "origin": [x, y], "advance": room.advance}).into())
        }
        "text_mask" => {
            let face = font(args)?;
            let face = held(&face);
            picture(face.mask(word(args, "text")?, 0.0, 0.0, args["stroke"].as_i64().unwrap_or(0)).map(|m| m.0))
        }
        other => Err(format!("no picture operation {other:?}")),
    }
}

/// What a call hands back: a picture, `bytes`, or (`failed` = 1) the error's text in `bytes`.
#[repr(C)]
pub struct Out {
    picture: *mut Img,
    bytes: *mut u8,
    len: usize,
    failed: u8,
}

/// A picture's mode name, size and pixels, for Python to read and write in place.
#[repr(C)]
pub struct About {
    mode: [u8; 8],
    w: usize,
    h: usize,
    data: *mut u8,
    len: usize,
}

#[no_mangle]
pub extern "C" fn ducky_pictures_abi() -> u32 {
    ABI
}

unsafe fn slice<'a>(data: *const u8, len: usize) -> &'a [u8] {
    if data.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the caller passes `len` readable bytes that outlive the call.
    unsafe { std::slice::from_raw_parts(data, len) }
}

/// # Safety
/// `op`, `args` and `blob` are readable for their lengths, `pics` holds `count` pointers from
/// this library that are not freed yet, and `out` is writable. No other thread may touch the
/// first picture during an operation that changes it.
#[no_mangle]
pub unsafe extern "C" fn ducky_pictures_call(
    op: *const u8,
    op_len: usize,
    args: *const u8,
    args_len: usize,
    pics: *const *mut Img,
    count: usize,
    blob: *const u8,
    blob_len: usize,
    out: *mut Out,
) {
    // SAFETY: this function's own contract.
    let (op, args, blob) = unsafe { (slice(op, op_len), slice(args, args_len), slice(blob, blob_len)) };
    let pics: Vec<*mut Img> = match count {
        0 => Vec::new(),
        // SAFETY: as above.
        n => unsafe { std::slice::from_raw_parts(pics, n) }.to_vec(),
    };
    let work = || -> Res<Answer> {
        let op = std::str::from_utf8(op).map_err(|e| e.to_string())?;
        let args: Value = serde_json::from_slice(args).map_err(|e| e.to_string())?;
        if pics.iter().any(|p| p.is_null()) {
            return Err("Operation on closed image".into());
        }
        if matches!(op, "draw" | "paste" | "put_alpha" | "flood" | "text") {
            let first = *pics.first().ok_or_else(|| format!("{op} needs a picture"))?;
            // A picture pasted onto itself is read from a copy.
            // SAFETY: live pictures, and the changed one is borrowed only through `target`.
            let own = pics[1..].contains(&first).then(|| unsafe { (*first).clone() });
            let rest: Vec<&Img> = pics[1..]
                .iter()
                .map(|p| if *p == first { own.as_ref().unwrap_or_else(|| unreachable!()) } else { unsafe { &**p } })
                .collect();
            let target = unsafe { &mut *first };
            return change(op, target, &rest, &args).unwrap_or_else(|| Err(format!("no picture operation {op:?}"))).map(|()| Answer::Nothing);
        }
        // SAFETY: live pictures, only read here.
        let pics: Vec<&Img> = pics.iter().map(|p| unsafe { &**p }).collect();
        make(op, &pics, &args, blob)
    };
    // A panic must not cross into Python: it becomes that call's error.
    let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err("the picture library failed on this picture".into()));
    let handed = |bytes: Vec<u8>, failed: u8| {
        let mut bytes = bytes.into_boxed_slice();
        let (data, len) = (bytes.as_mut_ptr(), bytes.len());
        std::mem::forget(bytes);
        Out { picture: std::ptr::null_mut(), bytes: data, len, failed }
    };
    let done = match answer {
        Ok(Answer::Nothing) => handed(Vec::new(), 0),
        Ok(Answer::Picture(img)) => Out { picture: Box::into_raw(Box::new(img)), ..handed(Vec::new(), 0) },
        Ok(Answer::Bytes(bytes)) => handed(bytes, 0),
        Err(why) => handed(why.into_bytes(), 1),
    };
    // SAFETY: `out` is writable by contract.
    unsafe { out.write(done) };
}

/// One plain shape, without the JSON of [`ducky_pictures_call`]: a plugin draws them by the ten
/// thousand. `shape`: 0 point, 1 line, 2 polygon, 3 rectangle, 4 ellipse; `width` below 0 fills.
/// False: nothing was drawn, and the same shape through `ducky_pictures_call` says why.
///
/// # Safety
/// `picture` is a live pointer from this library that no other thread touches meanwhile; `at`
/// and `ink` are readable for `at_len` numbers and `ink_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn ducky_pictures_draw(
    picture: *mut Img,
    shape: u32,
    at: *const f64,
    at_len: usize,
    ink: *const u8,
    ink_len: usize,
    width: i64,
    blend: bool,
) -> bool {
    if picture.is_null() || at_len == 0 {
        return false;
    }
    // SAFETY: this function's own contract.
    let (img, at, ink) = unsafe { (&mut *picture, std::slice::from_raw_parts(at, at_len), slice(ink, ink_len)) };
    let width = (width >= 0).then_some(width);
    let work = || -> Res<()> {
        let pairs = || at.as_chunks().0.iter().map(|&[x, y]| (x, y)).collect::<Vec<_>>();
        let edges = || <[f64; 4]>::try_from(at).map_err(|e| e.to_string());
        let spans = match (shape, width) {
            (0, _) => draw::points(&pairs()),
            (1, w) => draw::line(&pairs(), w.unwrap_or(1), false),
            (2, None) => draw::polygon(&pairs()),
            (2, Some(w)) => draw::polygon_rim(&pairs(), w),
            (3, w) => draw::rectangle(edges()?, w)?,
            (4, w) => draw::ellipse(edges()?, w)?,
            _ => return Err("no such shape".into()),
        };
        spans.paint(img, ink, blend)
    };
    matches!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)), Ok(Ok(())))
}

/// # Safety
/// `picture` is a live pointer from this library and `about` is writable.
#[no_mangle]
pub unsafe extern "C" fn ducky_pictures_about(picture: *mut Img, about: *mut About) {
    // SAFETY: this function's own contract.
    let img = unsafe { &mut *picture };
    let mut mode = [0u8; 8];
    let name = img.mode.name().as_bytes();
    mode[..name.len()].copy_from_slice(name);
    let about_it = About { mode, w: img.w, h: img.h, data: img.data.as_mut_ptr(), len: img.data.len() };
    // SAFETY: as above.
    unsafe { about.write(about_it) };
}

/// # Safety
/// `picture` came from this library and is not used again.
#[no_mangle]
pub unsafe extern "C" fn ducky_pictures_free(picture: *mut Img) {
    if !picture.is_null() {
        // SAFETY: made by Box::into_raw in ducky_pictures_call.
        drop(unsafe { Box::from_raw(picture) });
    }
}

/// # Safety
/// `bytes` and `len` are one call's `Out`, given back once.
#[no_mangle]
pub unsafe extern "C" fn ducky_pictures_free_bytes(bytes: *mut u8, len: usize) {
    if !bytes.is_null() {
        // SAFETY: made from a boxed slice of this length in ducky_pictures_call.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(bytes, len)) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(op: &str, args: Value, pics: &[*mut Img], blob: &[u8]) -> Result<(*mut Img, Vec<u8>), String> {
        let args = args.to_string();
        let mut out = Out { picture: std::ptr::null_mut(), bytes: std::ptr::null_mut(), len: 0, failed: 0 };
        unsafe {
            ducky_pictures_call(op.as_ptr(), op.len(), args.as_ptr(), args.len(), pics.as_ptr(), pics.len(), blob.as_ptr(), blob.len(), &mut out);
            let bytes = slice(out.bytes, out.len).to_vec();
            ducky_pictures_free_bytes(out.bytes, out.len);
            if out.failed == 1 {
                return Err(String::from_utf8(bytes).unwrap());
            }
            Ok((out.picture, bytes))
        }
    }

    #[test]
    fn a_picture_goes_out_changes_in_place_and_comes_back() {
        let (img, _) = call("new", json!({"mode": "RGB", "w": 4, "h": 2, "ink": [1, 2, 3]}), &[], &[]).unwrap();
        call("draw", json!({"shape": "rectangle", "at": [0, 0, 1, 1], "ink": [9, 9, 9]}), &[img], &[]).unwrap();
        let mut about = About { mode: [0; 8], w: 0, h: 0, data: std::ptr::null_mut(), len: 0 };
        unsafe { ducky_pictures_about(img, &mut about) };
        assert_eq!((&about.mode[..3], about.w, about.h, about.len), (&b"RGB"[..], 4, 2, 24));
        assert_eq!(unsafe { slice(about.data, 9) }, [9, 9, 9, 9, 9, 9, 1, 2, 3]);
        // Onto itself: read from a copy.
        call("paste", json!({"at": [1, 0]}), &[img, img], &[]).unwrap();
        assert_eq!(unsafe { slice(about.data, 12) }, [9, 9, 9, 9, 9, 9, 9, 9, 9, 1, 2, 3]);
        unsafe { ducky_pictures_free(img) };
    }

    #[test]
    fn the_short_way_to_draw_draws_the_same() {
        let shapes = [(0, "point", 2), (1, "line", 6), (2, "polygon", 6), (3, "rectangle", 4), (4, "ellipse", 4)];
        let at = [1.0, 2.0, 11.0, 9.0, 3.0, 13.0];
        for (code, shape, n) in shapes {
            for width in [None, Some(2)] {
                let new = || Img::filled(Mode::Rgb, 16, 16, &[0, 0, 0]).unwrap();
                let (mut short, mut long) = (new(), new());
                let args = json!({"shape": shape, "at": at[..n], "ink": [200, 100, 50, 128], "width": width, "blend": true});
                run_draw(&mut long, &args).unwrap();
                let ink = [200u8, 100, 50, 128];
                assert!(unsafe { ducky_pictures_draw(&mut short, code, at.as_ptr(), n, ink.as_ptr(), 4, width.unwrap_or(-1), true) });
                assert_eq!(short, long, "{shape} {width:?}");
            }
        }
        let mut img = Img::blank(Mode::Rgb, 2, 2).unwrap();
        assert!(!unsafe { ducky_pictures_draw(&mut img, 3, at.as_ptr(), 3, [0u8; 3].as_ptr(), 3, -1, false) });
    }

    #[test]
    fn a_bad_call_is_an_error_with_a_reason() {
        assert!(call("nope", json!({}), &[], &[]).unwrap_err().contains("nope"));
        assert!(call("convert", json!({"mode": "CMYK"}), &[], &[]).is_err());
        assert_eq!(call("copy", json!({}), &[std::ptr::null_mut()], &[]).unwrap_err(), "Operation on closed image");
        assert!(call("new", json!({"mode": "L", "w": 1_000_000, "h": 1_000_000, "ink": [0]}), &[], &[]).unwrap_err().contains("too big"));
    }

    #[test]
    fn a_font_lives_until_it_is_freed() {
        let (_, id) = match call("font", json!({"size": 20}), &[], &[]) {
            Ok(made) => made,
            Err(why) => return assert_eq!(why, text::NO_FONT),
        };
        let id: u64 = String::from_utf8(id).unwrap().parse().unwrap();
        let (_, room) = call("text_room", json!({"font": id, "text": "Hi", "anchor": "la"}), &[], &[]).unwrap();
        assert!(String::from_utf8(room).unwrap().contains("advance"));
        call("font_free", json!({"font": id}), &[], &[]).unwrap();
        assert!(call("font_metrics", json!({"font": id}), &[], &[]).is_err());
    }
}
