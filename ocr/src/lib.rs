//! heng_ocr —— 截图取字的推理层（纯 Rust，tract 运行 ONNX）
//!
//! 设计要点：
//! * 不依赖 onnxruntime 动态库：权重直接由 tract 解释执行，静态编进本 dylib
//! * 模型输入维度必须固定（Paddle 导出的符号维度 tract 不认），见 DET_H/DET_W、REC_H/REC_W
//! * 对外只有 C ABI，外壳按需 load / recognize / unload

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::sync::{Mutex, OnceLock};

use image::{imageops::FilterType, RgbImage};
use tract_onnx::prelude::*;

const DET_H: usize = 736;
const DET_W: usize = 1280;
const REC_H: usize = 48;
const REC_W: usize = 320;
const DET_THRESH: f32 = 0.3;
const BOX_THRESH: f32 = 0.5;
const UNCLIP_RATIO: f32 = 1.6;
const MIN_SIZE: usize = 3;

type Plan = SimplePlan<TypedFact, Box<dyn TypedOp>, Graph<TypedFact, Box<dyn TypedOp>>>;

struct Ocr {
    det: Plan,
    rec: Plan,
    keys: Vec<String>,
}

static OCR: OnceLock<Mutex<Option<Ocr>>> = OnceLock::new();
static LAST_ERROR: OnceLock<Mutex<String>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Ocr>> {
    OCR.get_or_init(|| Mutex::new(None))
}

fn set_error(msg: impl Into<String>) {
    let m = LAST_ERROR.get_or_init(|| Mutex::new(String::new()));
    if let Ok(mut g) = m.lock() {
        *g = msg.into();
    }
}

#[derive(Debug, Clone, Copy)]
struct BBox {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    score: f32,
}

impl BBox {
    fn w(&self) -> f32 { (self.x1 - self.x0).max(0.0) }
    fn h(&self) -> f32 { (self.y1 - self.y0).max(0.0) }
    fn cy(&self) -> f32 { (self.y0 + self.y1) * 0.5 }
}

fn load_plan(path: &str, shape: [usize; 4]) -> TractResult<Plan> {
    Ok(tract_onnx::onnx()
        .model_for_path(path)?
        .with_input_fact(0, f32::fact(shape).into())?
        .into_optimized()?
        .into_runnable()?)
}

// ---------------------------------------------------------------- det

fn det_preprocess(img: &RgbImage) -> (Vec<f32>, f32) {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let scale = (DET_W as f32 / w).min(DET_H as f32 / h);
    let nw = ((w * scale).round() as usize).clamp(1, DET_W);
    let nh = ((h * scale).round() as usize).clamp(1, DET_H);
    let resized = image::imageops::resize(img, nw as u32, nh as u32, FilterType::Triangle);

    let plane = DET_H * DET_W;
    let mut data = vec![0f32; 3 * plane];
    for y in 0..nh {
        for x in 0..nw {
            let p = resized.get_pixel(x as u32, y as u32);
            for c in 0..3 {
                data[c * plane + y * DET_W + x] = (p[c] as f32 / 255.0 - 0.5) / 0.5;
            }
        }
    }
    (data, scale)
}

/// 连通域提取 + 概率打分 + unclip 外扩
fn det_postprocess(prob: &[f32], scale: f32, img_w: u32, img_h: u32) -> Vec<BBox> {
    let mut seen = vec![false; DET_H * DET_W];
    let mut boxes = Vec::new();
    let mut stack: Vec<usize> = Vec::with_capacity(1024);

    for idx in 0..DET_H * DET_W {
        if seen[idx] || prob[idx] <= DET_THRESH { continue; }
        // flood fill
        let mut min_x = DET_W; let mut max_x = 0usize;
        let mut min_y = DET_H; let mut max_y = 0usize;
        let mut sum = 0f32; let mut count = 0usize;
        stack.clear();
        stack.push(idx);
        seen[idx] = true;
        while let Some(cur) = stack.pop() {
            let (cx, cy) = (cur % DET_W, cur / DET_W);
            min_x = min_x.min(cx); max_x = max_x.max(cx);
            min_y = min_y.min(cy); max_y = max_y.max(cy);
            sum += prob[cur]; count += 1;
            let x0 = cx.saturating_sub(1); let x1 = (cx + 1).min(DET_W - 1);
            let y0 = cy.saturating_sub(1); let y1 = (cy + 1).min(DET_H - 1);
            for ny in y0..=y1 {
                for nx in x0..=x1 {
                    let n = ny * DET_W + nx;
                    if !seen[n] && prob[n] > DET_THRESH {
                        seen[n] = true;
                        stack.push(n);
                    }
                }
            }
        }
        if max_x + 1 - min_x < MIN_SIZE || max_y + 1 - min_y < MIN_SIZE { continue; }
        let score = sum / count as f32;
        if score < BOX_THRESH { continue; }

        // unclip：按 面积*ratio/周长 向四周外扩
        let bw = (max_x + 1 - min_x) as f32;
        let bh = (max_y + 1 - min_y) as f32;
        let offset = bw * bh * UNCLIP_RATIO / (2.0 * (bw + bh)).max(1.0);
        let x0 = (min_x as f32 - offset).max(0.0) / scale;
        let y0 = (min_y as f32 - offset).max(0.0) / scale;
        let x1 = ((max_x as f32 + 1.0 + offset).min(DET_W as f32)) / scale;
        let y1 = ((max_y as f32 + 1.0 + offset).min(DET_H as f32)) / scale;
        boxes.push(BBox {
            x0: x0.min(img_w as f32),
            y0: y0.min(img_h as f32),
            x1: x1.min(img_w as f32),
            y1: y1.min(img_h as f32),
            score,
        });
    }
    boxes
}

fn run_det(plan: &Plan, img: &RgbImage) -> TractResult<Vec<BBox>> {
    let (data, scale) = det_preprocess(img);
    let input = tract_ndarray::Array4::from_shape_vec((1, 3, DET_H, DET_W), data)?.into_tensor();
    let out = plan.run(tvec!(input.into()))?;
    let view = out[0].to_array_view::<f32>()?;
    let mut flat = vec![0f32; DET_H * DET_W];
    for y in 0..DET_H {
        for x in 0..DET_W {
            flat[y * DET_W + x] = view[[0, 0, y, x]];
        }
    }
    let mut boxes = det_postprocess(&flat, scale, img.width(), img.height());
    boxes.sort_by(|a, b| a.cy().partial_cmp(&b.cy()).unwrap().then(a.x0.partial_cmp(&b.x0).unwrap()));
    Ok(boxes)
}

// ---------------------------------------------------------------- rec

fn rec_preprocess(img: &RgbImage, rect: (u32, u32, u32, u32)) -> Option<(Vec<f32>, f32)> {
    let (x0, y0, x1, y1) = (
        rect.0.min(img.width()),
        rect.1.min(img.height()),
        rect.2.min(img.width()),
        rect.3.min(img.height()),
    );
    if x1 <= x0 || y1 <= y0 { return None; }
    let crop = image::imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image();
    let ratio = crop.width() as f32 / crop.height().max(1) as f32;
    let nw = ((REC_H as f32 * ratio).round() as usize).clamp(1, REC_W);
    let resized = image::imageops::resize(&crop, nw as u32, REC_H as u32, FilterType::Triangle);

    let plane = REC_H * REC_W;
    let mut data = vec![0f32; 3 * plane];
    for y in 0..REC_H {
        for x in 0..nw {
            let p = resized.get_pixel(x as u32, y as u32);
            for c in 0..3 {
                data[c * plane + y * REC_W + x] = (p[c] as f32 / 255.0 - 0.5) / 0.5;
            }
        }
    }
    Some((data, 1.0))
}

/// 在 [lo, hi] 范围内找"最空"的一列（笔画最少），用于长行切段时避开字符中间
fn find_cut_column(img: &RgbImage, y0: u32, y1: u32, lo: u32, hi: u32) -> u32 {
    if hi <= lo { return lo; }
    let mut best_x = lo;
    let mut best_ink = u32::MAX;
    for x in lo..=hi.min(img.width().saturating_sub(1)) {
        let mut ink = 0u32;
        for y in y0..y1.min(img.height()) {
            let p = img.get_pixel(x, y);
            let v = (p[0] as u32 + p[1] as u32 + p[2] as u32) / 3;
            if v < 160 { ink += 1; }
        }
        if ink < best_ink {
            best_ink = ink;
            best_x = x;
        }
    }
    best_x
}

/// 拼接切段结果：若 b 的开头与 a 的结尾重复（切段带了重叠），去掉重复部分
fn merge_overlap(a: &str, b: &str) -> String {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let max = ac.len().min(bc.len()).min(16);
    for k in (1..=max).rev() {
        if ac[ac.len() - k..] == bc[..k] {
            return bc[k..].iter().collect();
        }
    }
    b.to_string()
}

fn decode_ctc(logits: &[f32], steps: usize, classes: usize, keys: &[String]) -> (String, f32) {
    let mut text = String::new();
    let mut prev = usize::MAX;
    let mut conf_sum = 0f32;
    let mut conf_n = 0usize;
    for t in 0..steps {
        let base = t * classes;
        let mut best = 0usize;
        let mut best_v = f32::NEG_INFINITY;
        for c in 0..classes {
            let v = logits[base + c];
            if v > best_v { best_v = v; best = c; }
        }
        let idx = best;
        if idx != 0 && idx != prev {
            if idx <= keys.len() {
                text.push_str(&keys[idx - 1]);
            } else if idx == keys.len() + 1 {
                text.push(' ');
            }
            // rec 模型输出已经是 softmax 概率时直接用；是 logits 时再算一次
            if best_v <= 1.0 {
                conf_sum += best_v.max(0.0);
            } else {
                let mut denom = 0f32;
                for c in 0..classes {
                    denom += (logits[base + c] - best_v).exp();
                }
                conf_sum += 1.0 / denom.max(1e-6);
            }
            conf_n += 1;
        }
        prev = idx;
    }
    let conf = if conf_n == 0 { 0.0 } else { conf_sum / conf_n as f32 };
    (text, conf)
}

fn run_rec(plan: &Plan, img: &RgbImage, b: &BBox, keys: &[String]) -> TractResult<(String, f32)> {
    // 宽高比超过 320/48≈6.7 时，硬压进 320 会丢字，切成若干段分别识别
    let ratio = b.w() / b.h().max(1.0);
    if ratio > 6.4 {
        let segs = (ratio / 6.4).ceil() as usize;
        let x0 = b.x0.max(0.0) as u32;
        let x1 = (b.x1.min(img.width() as f32)).ceil() as u32;
        let y0 = b.y0.floor().max(0.0) as u32;
        let y1 = (b.y1.ceil().min(img.height() as f32)) as u32;
        let seg_w = ((x1 - x0) as f32 / segs as f32).max(1.0);

        // 切点吸附到笔画最少的一列，避免把一个字切成两半
        let mut cuts = vec![x0];
        for i in 1..segs {
            let target = x0 + (seg_w * i as f32) as u32;
            let span = (seg_w * 0.25) as u32;
            let lo = target.saturating_sub(span).max(x0 + 1);
            let hi = (target + span).min(x1 - 1);
            cuts.push(find_cut_column(img, y0, y1, lo, hi));
        }
        cuts.push(x1);
        cuts.dedup();

        let mut text = String::new();
        let mut conf = 0f32;
        let mut used = 0;
        for w in cuts.windows(2) {
            let rect = (w[0], y0, w[1], y1);
            if let (t, c) = run_rec_raw(plan, img, rect, keys)? {
                if !t.is_empty() {
                    if text.is_empty() { text.push_str(&t); }
                    else { text.push_str(&merge_overlap(&text, &t)); }
                    conf += c;
                    used += 1;
                }
            }
        }
        let n = used.max(1) as f32;
        return Ok((text, conf / n));
    }
    let rect = (
        b.x0.floor().max(0.0) as u32, b.y0.floor().max(0.0) as u32,
        b.x1.ceil() as u32, b.y1.ceil() as u32,
    );
    run_rec_raw(plan, img, rect, keys)
}

fn run_rec_raw(
    plan: &Plan, img: &RgbImage, rect: (u32, u32, u32, u32), keys: &[String],
) -> TractResult<(String, f32)> {
    let Some((data, _)) = rec_preprocess(img, rect) else { return Ok((String::new(), 0.0)); };
    let input = tract_ndarray::Array4::from_shape_vec((1, 3, REC_H, REC_W), data)?.into_tensor();
    let out = plan.run(tvec!(input.into()))?;
    let view = out[0].to_array_view::<f32>()?;
    let shape = view.shape().to_vec();
    let (steps, classes) = (shape[1], shape[2]);
    let mut logits = vec![0f32; steps * classes];
    for t in 0..steps {
        for c in 0..classes {
            logits[t * classes + c] = view[[0, t, c]];
        }
    }
    Ok(decode_ctc(&logits, steps, classes, keys))
}

// ---------------------------------------------------------------- C ABI

fn cstr(p: *const c_char) -> Option<String> {
    if p.is_null() { return None; }
    unsafe { CStr::from_ptr(p) }.to_str().ok().map(|s| s.to_string())
}

/// 加载模型。返回 0 成功，非 0 失败（错误信息用 heng_ocr_error 取）。
#[no_mangle]
pub extern "C" fn heng_ocr_load(
    det_path: *const c_char,
    rec_path: *const c_char,
    keys_path: *const c_char,
) -> c_int {
    let (Some(det), Some(rec), Some(keys)) = (cstr(det_path), cstr(rec_path), cstr(keys_path)) else {
        set_error("模型路径为空");
        return -1;
    };
    let r = (|| -> Result<Ocr, String> {
        let det = load_plan(&det, [1, 3, DET_H, DET_W]).map_err(|e| format!("det: {e}"))?;
        let rec = load_plan(&rec, [1, 3, REC_H, REC_W]).map_err(|e| format!("rec: {e}"))?;
        let text = std::fs::read_to_string(&keys).map_err(|e| format!("keys: {e}"))?;
        let keys: Vec<String> = text.lines().map(|s| s.to_string()).collect();
        Ok(Ocr { det, rec, keys })
    })();
    match r {
        Ok(ocr) => {
            if let Ok(mut g) = slot().lock() { *g = Some(ocr); }
            0
        }
        Err(e) => { set_error(e); -1 }
    }
}

#[no_mangle]
pub extern "C" fn heng_ocr_ready() -> c_int {
    match slot().lock() {
        Ok(g) if g.is_some() => 1,
        _ => 0,
    }
}

#[no_mangle]
pub extern "C" fn heng_ocr_unload() {
    if let Ok(mut g) = slot().lock() { *g = None; }
}

/// 识别 PNG/JPEG 字节流，返回 JSON 字符串（调用方用 heng_ocr_free 释放）。
/// 失败返回 null。
#[no_mangle]
pub extern "C" fn heng_ocr_recognize(data: *const u8, len: usize) -> *mut c_char {
    if data.is_null() || len == 0 {
        set_error("空输入");
        return std::ptr::null_mut();
    }
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    let img = match image::load_from_memory(bytes) {
        Ok(i) => i.to_rgb8(),
        Err(e) => { set_error(format!("decode: {e}")); return std::ptr::null_mut(); }
    };

    let mut guard = match slot().lock() { Ok(g) => g, Err(_) => return std::ptr::null_mut() };
    let Some(ocr) = guard.as_mut() else {
        set_error("模型未加载");
        return std::ptr::null_mut();
    };

    let boxes = match run_det(&ocr.det, &img) {
        Ok(b) => b,
        Err(e) => { set_error(format!("det run: {e}")); return std::ptr::null_mut(); }
    };

    let mut lines = Vec::with_capacity(boxes.len());
    for b in &boxes {
        match run_rec(&ocr.rec, &img, b, &ocr.keys) {
            Ok((text, conf)) => {
                if text.trim().is_empty() { continue; }
                lines.push(serde_json::json!({
                    "text": text,
                    "x": b.x0.round() as i64,
                    "y": b.y0.round() as i64,
                    "w": b.w().round() as i64,
                    "h": b.h().round() as i64,
                    "conf": (conf * 1000.0).round() / 1000.0,
                    "dconf": (b.score * 1000.0).round() / 1000.0,
                }));
            }
            Err(e) => { set_error(format!("rec run: {e}")); return std::ptr::null_mut(); }
        }
    }

    let payload = serde_json::json!({
        "width": img.width(),
        "height": img.height(),
        "lines": lines,
    });
    match CString::new(payload.to_string()) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn heng_ocr_free(p: *mut c_char) {
    if p.is_null() { return; }
    unsafe { drop(CString::from_raw(p)) };
}

#[no_mangle]
pub extern "C" fn heng_ocr_error() -> *mut c_char {
    let msg = LAST_ERROR
        .get_or_init(|| Mutex::new(String::new()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    CString::new(msg).map(|s| s.into_raw()).unwrap_or(std::ptr::null_mut())
}

