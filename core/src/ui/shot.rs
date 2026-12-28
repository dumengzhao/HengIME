//! 截图选区覆盖窗、注释绘图与取字结果面板状态（Linux 自绘覆盖窗）。

use super::*;

// ===== 截图选区状态（Linux 自绘覆盖窗）=====
//
// macOS 的 ScreenshotOverlay 在系统层直接抓屏并画选区；Linux/Wayland 下
// 第三方进程不能读屏，只能先用 xdg-desktop-portal 抓一张全屏 PNG 冻结画面，
// 再由这里显示覆盖窗做选区，确认后裁剪、编码、交给外壳保存到桌面/剪贴板。

/// 选中的注释项：图形注释和文字注释分两个容器存，选择/拖动共用一套状态
/// （macOS 里文字也是 Annotation，这里保持结构不动，只在下标外面套一层）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum SelItem {
    Ann(usize),
    Text(usize),
}

/// 已提交的文字注释：落笔点(逻辑 px)、字号、字色、文本、填充色（None = 不填充）
type ShotText = (f32, f32, f32, [u8; 4], String, Option<[u8; 4]>);

pub(super) struct ShotState {
    pub(super) comp: Rc<ShotOverlay>,
    pub(super) msw: Rc<MinimalSoftwareWindow>,
    pub(super) visible: Cell<bool>,
    pub(super) buf: RefCell<Vec<Argb>>,
    pub(super) buf_dim: Cell<(u32, u32)>,
    pub(super) dirty_rows: Cell<Option<(u32, u32)>>,
    pub(super) rgba: RefCell<Vec<u8>>,
    pub(super) iw: Cell<u32>,
    pub(super) ih: Cell<u32>,
    pub(super) drag_start: Cell<Option<(f32, f32)>>,
    pub(super) sel: Cell<Option<(f32, f32, f32, f32)>>, // x, y, w, h（逻辑 px）
    pub(super) mode: Cell<u8>,      // 0 新建选区 / 1 移动 / 2..=9 缩放（把手 0..7）
    pub(super) press: Cell<(f32, f32)>,
    pub(super) origin: Cell<(f32, f32, f32, f32)>,
    /// 最后一次交互时间：防呆用 —— 覆盖窗全屏置顶，万一 Esc/✕ 都没反应
    /// （焦点/抓取异常），超时自动关闭，绝不能把用户屏幕「锁死」。
    pub(super) last: Cell<std::time::Instant>,
    /// 覆盖窗显示时刻：硬上限用（即使一直在动，也不能无限期占屏）
    pub(super) shown_at: Cell<std::time::Instant>,
    pub(super) dbg_last: Cell<std::time::Instant>,
    /// 注释工具：-1 未选，0 形状 / 1 箭头 / 2 画笔 / 3 文字 / 4 马赛克
    pub(super) tool: Cell<i32>,
    pub(super) anns: RefCell<Vec<ShotAnn>>,
    /// 选中的注释（对齐 macOS selectedIndex）：可拖动 / 方向键微调 / 删除
    pub(super) sel_ann: Cell<Option<SelItem>>,
    /// 正在拖动注释：(选中项, 按下点(逻辑 px), 按下时的原始点集(设备 px))
    pub(super) ann_drag: RefCell<Option<(SelItem, (f32, f32), Vec<(f32, f32)>)>>,
    /// 这次拖动是否真的移动过（只点一下不重绘整图）
    pub(super) ann_moved: Cell<bool>,
    /// 双击判定：上一次按下的时刻和位置（逻辑 px）
    pub(super) last_click: Cell<(std::time::Instant, f32, f32)>,
    /// 正在二次编辑的文字注释下标（macOS editingExistingIndex）
    pub(super) text_edit_idx: Cell<Option<usize>>,
    /// 当前悬浮提示文案（空 = 不显示）。相同文案不重复写 Slint 属性
    pub(super) tip_cur: RefCell<String>,
    /// 撤销栈：每次改动注释前压一份（图形 + 文字）快照，最多 40 步
    /// （macOS undoStack 同款；文字也存 Annotation，这里两个容器一起存）
    pub(super) undo_stack: RefCell<Vec<(Vec<ShotAnn>, Vec<ShotText>)>>,
    pub(super) draft: RefCell<Option<ShotAnn>>,
    /// 带注释的合成结果（确认时从这里裁剪）
    pub(super) work: RefCell<Vec<u8>>,
    // ---- 二级工具条参数 ----
    pub(super) shape_kind: Cell<i32>,
    pub(super) shape_filled: Cell<bool>,
    pub(super) line_w: Cell<f32>,
    pub(super) block: Cell<i32>,
    pub(super) mosaic_blur: Cell<bool>,
    pub(super) mosaic_brush: Cell<bool>,
    pub(super) font_size: Cell<i32>,
    pub(super) text_fill: Cell<Option<[u8; 4]>>,
    pub(super) color: Cell<[u8; 4]>,
    pub(super) text_color: Cell<[u8; 4]>,
    // ---- 三级：颜色板 ----
    pub(super) pal_open: Cell<bool>,
    pub(super) pal_target: Cell<i32>,   // 0 画笔/形状色 1 文字色 2 文字填充
    pub(super) custom_open: Cell<bool>,
    /// 需要贴帧（图像内容变过）
    pub(super) needs_paint: Cell<bool>,
    /// 上次草稿重绘时刻（拖动时节流到 ~30fps）
    pub(super) draft_t: Cell<std::time::Instant>,
    /// 上次贴帧时刻（贴帧 ~10-30ms，全屏 1920×1200，节流到 ~30fps）
    pub(super) blit_t: Cell<std::time::Instant>,
    /// 圆角（0..100，逻辑 px；macOS cornerRadius 同款）
    pub(super) corner: Cell<i32>,
    /// 正在拖圆角滑杆
    pub(super) radius_drag: Cell<bool>,
    // ---- 尺寸编辑浮条（对齐 macOS sizeEditorRect）----
    pub(super) size_edit: Cell<bool>,
    /// 当前输入框：0 宽 / 1 高
    pub(super) size_field: Cell<i32>,
    pub(super) size_w: RefCell<String>,
    pub(super) size_h: RefCell<String>,
    /// 输入光标（每 500ms 闪一次）
    pub(super) caret_on: Cell<bool>,
    pub(super) caret_t: Cell<std::time::Instant>,
    // ---- 取字（OCR）----
    pub(super) ocr_on: Cell<bool>,
    /// 正在等识别结果：右侧显示转圈动画（macOS 面板只有「识别中…」文字）
    pub(super) ocr_waiting: Cell<bool>,
    /// 选区 PNG（保存 / 重新识别用）
    pub(super) ocr_png: RefCell<Vec<u8>>,
    /// 识别结果文本（复制用）
    pub(super) ocr_text: RefCell<String>,
    pub(super) ocr_w: Cell<u32>,
    pub(super) ocr_h: Cell<u32>,
    /// 取字面板窗口尺寸（逻辑 px；覆盖窗在面板模式下就缩成这么大）
    pub(super) panel_w: Cell<f32>,
    pub(super) panel_h: Cell<f32>,
    /// 点选区外时记住原选区，松手没拖动就还原（macOS 同款）
    pub(super) sel_before: Cell<Option<(f32, f32, f32, f32)>>,
    /// 本次按下是否是「准备新选区」（还没动）
    pub(super) new_drag: Cell<bool>,
    // ---- 文字工具 ----
    pub(super) text_editing: Cell<bool>,
    pub(super) text_pos: Cell<(f32, f32)>,
    pub(super) text_buf: RefCell<String>,
    /// 截图文字工具专用的 rime 会话（用衡自己的输入法打中文，和 host 会话隔离）
    pub(super) text_sess: Cell<u64>,
    /// 该会话当前的组合串 / 候选 / 高亮
    pub(super) text_preedit: RefCell<String>,
    pub(super) text_cands: RefCell<Vec<String>>,
    pub(super) text_hl: Cell<i32>,
    /// 已提交的文字注释，逻辑 px
    pub(super) text_anns: RefCell<Vec<ShotText>>,
    /// 1 = 请求抓键盘 / -1 = 放 / 0 = 无
    pub(super) grab_req: Cell<i8>,
    /// 文字输入框弹出后，一直尝试把焦点给它，直到这个时刻
    pub(super) focus_until: Cell<Option<std::time::Instant>>,
    pub(super) hue: Cell<f32>,
    pub(super) sat: Cell<f32>,
    pub(super) bright: Cell<f32>,
}

/// OCR 引擎返回的 JSON → 纯文本（按行拼，空行丢弃）
fn ocr_json_text(json: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return String::new();
    };
    let Some(lines) = v.get("lines").and_then(|l| l.as_array()) else {
        return String::new();
    };
    lines
        .iter()
        .filter_map(|it| it.get("text").and_then(|t| t.as_str()))
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("
")
}

/// 圆角裁切：把圆角外的像素 alpha 归零（边缘 1px 渐变，近似 CoreGraphics 抗锯齿）
fn apply_round_alpha(buf: &mut [u8], w: u32, h: u32, r: f32) {
    if r <= 0.5 || w == 0 || h == 0 {
        return;
    }
    let (wf, hf) = (w as f32, h as f32);
    let r = r.min(wf * 0.5).min(hf * 0.5);
    for y in 0..h {
        let py = y as f32 + 0.5;
        for x in 0..w {
            let px = x as f32 + 0.5;
            // 角外区域：到最近圆角圆心的距离超半径 → 透明
            if px >= r && px <= wf - r || py >= r && py <= hf - r {
                continue;
            }
            let cx = if px < r { r } else { wf - r };
            let cy = if py < r { r } else { hf - r };
            let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
            let cov = (r - d + 0.5).clamp(0.0, 1.0);
            if cov < 1.0 {
                let o = ((y * w + x) * 4) as usize;
                buf[o + 3] = (buf[o + 3] as f32 * cov) as u8;
            }
        }
    }
}

fn load_png_rgba(path: &str) -> Option<(Vec<u8>, u32, u32)> {
    let file = std::fs::File::open(path).ok()?;
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    let bytes = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for px in bytes.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for &g in bytes {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        _ => return None,
    };
    Some((rgba, w, h))
}

#[derive(Clone)]
pub(super) struct ShotAnn {
    tool: i32,                 // 0 形状 1 箭头 2 画笔 3 文字 4 马赛克
    pts: Vec<(f32, f32)>,      // 设备像素
    color: [u8; 4],
    width: f32,
    shape: i32,                // 形状工具：0 矩形 / 1 圆 / 2 线
    filled: bool,              // 形状工具：填充
    block: i32,                // 马赛克：块大小
    brush_mode: bool,          // 马赛克：涂抹（true）/ 框选（false）
    blur: bool,                // 马赛克：模糊（true）/ 打码（false）
}

fn ann_blend(buf: &mut [u8], w: u32, h: u32, x: i32, y: i32, c: [u8; 4], alpha: f32) {
    if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
        return;
    }
    let o = ((y as u32 * w + x as u32) * 4) as usize;
    let a = (c[3] as f32 / 255.0) * alpha;
    for i in 0..3 {
        buf[o + i] = (buf[o + i] as f32 * (1.0 - a) + c[i] as f32 * a) as u8;
    }
}

/// 填充圆角矩形（文字底块用），坐标是设备 px，radius 也是设备 px。
fn ann_fill_round_rect(
    buf: &mut [u8],
    w: u32,
    h: u32,
    l: f32,
    t: f32,
    r: f32,
    b: f32,
    radius: f32,
    c: [u8; 4],
) {
    if c[3] == 0 || r <= l || b <= t {
        return;
    }
    let rad = radius.max(0.0).min((r - l) * 0.5).min((b - t) * 0.5);
    let (x0, x1) = (l.floor() as i32, r.ceil() as i32);
    let (y0, y1) = (t.floor() as i32, b.ceil() as i32);
    for y in y0..y1 {
        for x in x0..x1 {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            if px < l || px >= r || py < t || py >= b {
                continue;
            }
            // 离最近「圆角圆心」超过半径就落在角外
            let cx = px.clamp(l + rad, r - rad);
            let cy = py.clamp(t + rad, b - rad);
            let (dx, dy) = (px - cx, py - cy);
            if dx * dx + dy * dy > rad * rad {
                continue;
            }
            ann_blend(buf, w, h, x, y, c, 1.0);
        }
    }
}

fn ann_disc(buf: &mut [u8], w: u32, h: u32, cx: f32, cy: f32, r: f32, c: [u8; 4]) {
    let r = r.max(0.5);
    let (x0, x1) = ((cx - r).floor() as i32, (cx + r).ceil() as i32);
    let (y0, y1) = ((cy - r).floor() as i32, (cy + r).ceil() as i32);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            if dx * dx + dy * dy <= r * r {
                ann_blend(buf, w, h, x, y, c, 1.0);
            }
        }
    }
}

fn ann_line(buf: &mut [u8], w: u32, h: u32, x0: f32, y0: f32, x1: f32, y1: f32, lw: f32, c: [u8; 4]) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = (dx * dx + dy * dy).sqrt().max(1.0);
    let steps = len.ceil() as i32;
    let r = (lw * 0.5).max(0.6);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        ann_disc(buf, w, h, x0 + dx * t, y0 + dy * t, r, c);
    }
}

fn ann_mosaic(base: &[u8], buf: &mut [u8], w: u32, h: u32, cx: f32, cy: f32, brush: f32, block: i32) {
    let b = block.max(2);
    let bx = (cx as i32 / b) * b;
    let by = (cy as i32 / b) * b;
    let mut sum = [0u32; 3];
    let mut n = 0u32;
    for y in by..(by + b).min(h as i32) {
        for x in bx..(bx + b).min(w as i32) {
            let o = ((y as u32 * w + x as u32) * 4) as usize;
            for i in 0..3 {
                sum[i] += base[o + i] as u32;
            }
            n += 1;
        }
    }
    if n == 0 {
        return;
    }
    let col = [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8, 255];
    let r = brush * 0.5;
    for y in (cy - r) as i32..=(cy + r) as i32 {
        for x in (cx - r) as i32..=(cx + r) as i32 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            if dx * dx + dy * dy <= r * r {
                ann_blend(buf, w, h, x, y, col, 1.0);
            }
        }
    }
}

/// 模糊：把点附近 block×block 的均值色铺成一小块（近似毛玻璃）
fn ann_blur(base: &[u8], buf: &mut [u8], w: u32, h: u32, cx: f32, cy: f32, brush: f32, block: i32) {
    let b = (block * 2).max(2);
    let bx = (cx as i32 / b) * b;
    let by = (cy as i32 / b) * b;
    let mut sum = [0u32; 3];
    let mut n = 0u32;
    for y in by..(by + b).min(h as i32) {
        for x in bx..(bx + b).min(w as i32) {
            let o = ((y as u32 * w + x as u32) * 4) as usize;
            for i in 0..3 {
                sum[i] += base[o + i] as u32;
            }
            n += 1;
        }
    }
    if n == 0 {
        return;
    }
    let col = [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8, 255];
    let r = brush * 0.5;
    for y in (cy - r) as i32..=(cy + r) as i32 {
        for x in (cx - r) as i32..=(cx + r) as i32 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            if dx * dx + dy * dy <= r * r {
                ann_blend(buf, w, h, x, y, col, 1.0);
            }
        }
    }
}

fn draw_ann(buf: &mut [u8], base: &[u8], w: u32, h: u32, a: &ShotAnn) {
    if a.pts.is_empty() {
        return;
    }
    match a.tool {
        0 => {
            if a.pts.len() >= 2 {
                let (x0, y0) = a.pts[0];
                let (x1, y1) = *a.pts.last().unwrap();
                let (l, r) = (x0.min(x1), x0.max(x1));
                let (t, b) = (y0.min(y1), y0.max(y1));
                match a.shape {
                    1 => {
                        // 圆 / 椭圆
                        let (cx, cy) = ((l + r) * 0.5, (t + b) * 0.5);
                        let (rx, ry) = ((r - l) * 0.5, (b - t) * 0.5);
                        if a.filled {
                            for y in t as i32..=b as i32 {
                                for x in l as i32..=r as i32 {
                                    let dx = (x as f32 + 0.5 - cx) / rx.max(0.5);
                                    let dy = (y as f32 + 0.5 - cy) / ry.max(0.5);
                                    if dx * dx + dy * dy <= 1.0 {
                                        ann_blend(buf, w, h, x, y, a.color, 1.0);
                                    }
                                }
                            }
                        } else {
                            let steps = ((rx + ry) * 4.0) as i32;
                            for i in 0..=steps {
                                let ang = i as f32 / steps as f32 * std::f32::consts::TAU;
                                ann_disc(buf, w, h, cx + ang.cos() * rx, cy + ang.sin() * ry,
                                         (a.width * 0.5).max(0.6), a.color);
                            }
                        }
                    }
                    2 => {
                        // 直线
                        ann_line(buf, w, h, x0, y0, x1, y1, a.width, a.color);
                    }
                    _ => {
                        if a.filled {
                            for y in t as i32..=b as i32 {
                                for x in l as i32..=r as i32 {
                                    ann_blend(buf, w, h, x, y, a.color, 1.0);
                                }
                            }
                        } else {
                            ann_line(buf, w, h, l, t, r, t, a.width, a.color);
                            ann_line(buf, w, h, r, t, r, b, a.width, a.color);
                            ann_line(buf, w, h, r, b, l, b, a.width, a.color);
                            ann_line(buf, w, h, l, b, l, t, a.width, a.color);
                        }
                    }
                }
            }
        }
        1 => {
            // 箭头：主杆 + 两条箭头边
            if a.pts.len() >= 2 {
                let (x0, y0) = a.pts[0];
                let (x1, y1) = *a.pts.last().unwrap();
                ann_line(buf, w, h, x0, y0, x1, y1, a.width, a.color);
                let ang = (y1 - y0).atan2(x1 - x0);
                let len = (a.width * 3.0).max(10.0);
                for s in [-0.5f32, 0.5] {
                    let aa = ang + std::f32::consts::PI + s;
                    ann_line(buf, w, h, x1, y1, x1 + aa.cos() * len, y1 + aa.sin() * len, a.width, a.color);
                }
            }
        }
        2 => {
            for i in 1..a.pts.len() {
                ann_line(buf, w, h, a.pts[i - 1].0, a.pts[i - 1].1, a.pts[i].0, a.pts[i].1, a.width, a.color);
            }
        }
        4 => {
            let block = a.block.max(2);
            if a.brush_mode {
                for &(x, y) in &a.pts {
                    if a.blur {
                        ann_blur(base, buf, w, h, x, y, a.width, block);
                    } else {
                        ann_mosaic(base, buf, w, h, x, y, a.width, block);
                    }
                }
            } else if a.pts.len() >= 2 {
                let (x0, y0) = a.pts[0];
                let (x1, y1) = *a.pts.last().unwrap();
                let (l, t) = (x0.min(x1) as i32, y0.min(y1) as i32);
                let (r, b) = (x0.max(x1) as i32, y0.max(y1) as i32);
                for by in (t..b).step_by(block as usize) {
                    for bx in (l..r).step_by(block as usize) {
                        let cx = bx as f32 + block as f32 * 0.5;
                        let cy = by as f32 + block as f32 * 0.5;
                        if a.blur {
                            ann_blur(base, buf, w, h, cx, cy, block as f32, block);
                        } else {
                            ann_mosaic(base, buf, w, h, cx, cy, block as f32, block);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// 截图文字用的字体（系统里挑一个能显示中文的），返回 (数据, 集合索引)
fn text_font() -> Option<&'static (Vec<u8>, u32)> {
    static F: std::sync::OnceLock<Option<(Vec<u8>, u32)>> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        let mut cands: Vec<String> = vec![
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc".into(),
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Medium.ttc".into(),
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc".into(),
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf".into(),
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf".into(),
        ];
        if let Ok(home) = std::env::var("HOME") {
            for name in ["NotoSansCJK-Regular.ttc", "wqy-microhei.ttc"] {
                cands.push(format!("{home}/.local/share/fonts/{name}"));
            }
        }
        for path in cands {
            if let Ok(data) = std::fs::read(&path) {
                return Some((data, 0));
            }
        }
        None
    })
    .as_ref()
}

/// 量一行文字在给定字号下的宽度（设备 px）。和 bake_text 用同一套字形推进量，
/// 保证命中框、选择框和画出来的字对得上。
fn text_width(size: f32, text: &str) -> f32 {
    let Some((data, index)) = text_font() else {
        return 0.0;
    };
    let Some(font) = swash::FontRef::from_index(data.as_slice(), *index as usize) else {
        return 0.0;
    };
    let charmap = font.charmap();
    let gmetrics = font.glyph_metrics(&[]).scale(size);
    let mut w = 0.0;
    for ch in text.chars() {
        w += gmetrics.advance_width(charmap.map(ch));
    }
    w
}

/// 一行文字的排版高度（ascent + descent，设备 px）。文字注释的纵向范围按它算，
/// 不能按字号：CJK 字体行高约为 1.45 个字号，按字号算出来的框会偏上，
/// 文字看起来就不在框里居中（macOS 用 NSString size.height 也是行高）。
fn text_line_height(size: f32) -> f32 {
    let Some((data, index)) = text_font() else {
        return size;
    };
    let Some(font) = swash::FontRef::from_index(data.as_slice(), *index as usize) else {
        return size;
    };
    let m = font.metrics(&[]).scale(size);
    m.ascent + m.descent
}

/// 把一行文字烘焙到 RGBA 缓冲（设备像素）。返回文本宽度。
fn bake_text(
    dst: &mut [u8],
    w: u32,
    h: u32,
    x: f32,
    y_top: f32,
    size: f32,
    color: [u8; 4],
    text: &str,
) -> f32 {
    use swash::scale::{Render, ScaleContext, Source};
    let Some((data, index)) = text_font() else {
        return 0.0;
    };
    let Some(font) = swash::FontRef::from_index(data.as_slice(), *index as usize) else {
        return 0.0;
    };
    let charmap = font.charmap();
    let mut ctx = ScaleContext::new();
    let mut scaler = ctx.builder(font).size(size).hint(true).build();
    let mut render = Render::new(&[Source::Outline]);
    render.format(swash::zeno::Format::Alpha);
    let metrics = font.metrics(&[]).scale(size);
    let ascent = metrics.ascent;
    let baseline = y_top + ascent;
    let gmetrics = font.glyph_metrics(&[]).scale(size);
    let mut pen = x;
    for ch in text.chars() {
        let gid = charmap.map(ch);
        if let Some(img) = render.render(&mut scaler, gid) {
            let px = pen + img.placement.left as f32;
            let py = baseline - img.placement.top as f32;
            let iw = img.placement.width as i32;
            let ih = img.placement.height as i32;
            for row in 0..ih {
                for col in 0..iw {
                    let a = img.data[(row * iw + col) as usize];
                    if a == 0 {
                        continue;
                    }
                    ann_blend(
                        dst,
                        w,
                        h,
                        px as i32 + col,
                        py as i32 + row,
                        color,
                        a as f32 / 255.0,
                    );
                }
            }
        }
        pen += gmetrics.advance_width(gid);
    }
    pen - x
}

/// 截图注释的预设颜色（对齐 macOS presets，11 色）
const SHOT_PRESETS: [[u8; 4]; 11] = [
    [255, 69, 59, 255],
    [255, 148, 51, 255],
    [255, 214, 51, 255],
    [77, 217, 115, 255],
    [51, 184, 242, 255],
    [74, 115, 255, 255],
    [166, 102, 242, 255],
    [255, 102, 179, 255],
    [255, 255, 255, 255],
    [140, 140, 140, 255],
    [26, 26, 26, 255],
];

/// HSV → RGB（h 0..360，s/v 0..1）
fn shot_hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 4] {
    let h = h.rem_euclid(360.0) / 60.0;
    let c = v * s;
    let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
    let (r, g, b) = match h as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    [
        ((r + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        255,
    ]
}

/// RGB → HSV
fn shot_rgb_to_hsv(c: [u8; 4]) -> (f32, f32, f32) {
    let (r, g, b) = (c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0);
    let mx = r.max(g).max(b);
    let mn = r.min(g).min(b);
    let d = mx - mn;
    let h = if d == 0.0 {
        0.0
    } else if mx == r {
        60.0 * (((g - b) / d) % 6.0)
    } else if mx == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    let s = if mx == 0.0 { 0.0 } else { d / mx };
    (h.rem_euclid(360.0), s, mx)
}

/// 加载内置 PNG 图标（core/src/icons）。Straight alpha，Slint 会自行预乘。
fn load_icon(bytes: &[u8]) -> slint::Image {
    let mut reader = match png::Decoder::new(std::io::Cursor::new(bytes)).read_info() {
        Ok(r) => r,
        Err(_) => return slint::Image::default(),
    };
    let size = match reader.output_buffer_size() {
        Some(s) => s,
        None => return slint::Image::default(),
    };
    let mut buf = vec![0u8; size];
    let Ok(info) = reader.next_frame(&mut buf) else {
        return slint::Image::default();
    };
    let (w, h) = (info.width, info.height);
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..info.buffer_size()].to_vec(),
        _ => return slint::Image::default(),
    };
    let mut pb = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
    pb.make_mut_bytes().copy_from_slice(&rgba);
    slint::Image::from_rgba8(pb)
}

impl ShotState {
    pub(super) const WIN: u8 = 6;

    pub(super) fn new(comp: Rc<ShotOverlay>, msw: Rc<MinimalSoftwareWindow>) -> Self {
        // 工具条图标：一次解码，之后复用
        comp.set_ic_shape(load_icon(include_bytes!("../icons/shape.png")));
        comp.set_ic_arrow(load_icon(include_bytes!("../icons/arrow.png")));
        comp.set_ic_pen(load_icon(include_bytes!("../icons/pen.png")));
        comp.set_ic_text(load_icon(include_bytes!("../icons/text.png")));
        comp.set_ic_mosaic(load_icon(include_bytes!("../icons/mosaic.png")));
        comp.set_ic_undo(load_icon(include_bytes!("../icons/undo.png")));
        comp.set_ic_cancel(load_icon(include_bytes!("../icons/cancel.png")));
        comp.set_ic_save(load_icon(include_bytes!("../icons/save.png")));
        comp.set_ic_done(load_icon(include_bytes!("../icons/done.png")));
        comp.set_ic_ocr(load_icon(include_bytes!("../icons/ocr.png")));
        comp.set_img_rainbow(load_icon(include_bytes!("../icons/grad-rainbow.png")));
        comp.set_img_white(load_icon(include_bytes!("../icons/grad-white.png")));
        comp.set_img_black(load_icon(include_bytes!("../icons/grad-black.png")));
        Self {
            comp,
            msw,
            visible: Cell::new(false),
            buf: RefCell::new(Vec::new()),
            buf_dim: Cell::new((0, 0)),
            dirty_rows: Cell::new(None),
            rgba: RefCell::new(Vec::new()),
            iw: Cell::new(0),
            ih: Cell::new(0),
            drag_start: Cell::new(None),
            sel: Cell::new(None),
            mode: Cell::new(0),
            press: Cell::new((0.0, 0.0)),
            origin: Cell::new((0.0, 0.0, 0.0, 0.0)),
            last: Cell::new(std::time::Instant::now()),
            shown_at: Cell::new(std::time::Instant::now()),
            dbg_last: Cell::new(std::time::Instant::now()),
            tool: Cell::new(-1),
            anns: RefCell::new(Vec::new()),
            sel_ann: Cell::new(None),
            ann_drag: RefCell::new(None),
            ann_moved: Cell::new(false),
            last_click: Cell::new((std::time::Instant::now(), -1.0e9, -1.0e9)),
            text_edit_idx: Cell::new(None),
            tip_cur: RefCell::new(String::new()),
            undo_stack: RefCell::new(Vec::new()),
            draft: RefCell::new(None),
            work: RefCell::new(Vec::new()),
            shape_kind: Cell::new(0),
            shape_filled: Cell::new(false),
            line_w: Cell::new(4.0),
            block: Cell::new(6),
            mosaic_blur: Cell::new(false),
            mosaic_brush: Cell::new(false),
            font_size: Cell::new(28),
            text_fill: Cell::new(None),
            color: Cell::new([255, 69, 58, 255]),
            text_color: Cell::new([255, 69, 58, 255]),
            pal_open: Cell::new(false),
            pal_target: Cell::new(0),
            custom_open: Cell::new(false),
            needs_paint: Cell::new(true),
            draft_t: Cell::new(std::time::Instant::now() - std::time::Duration::from_secs(1)),
            blit_t: Cell::new(std::time::Instant::now() - std::time::Duration::from_secs(1)),
            corner: Cell::new(0),
            radius_drag: Cell::new(false),
            size_edit: Cell::new(false),
            size_field: Cell::new(0),
            size_w: RefCell::new(String::new()),
            size_h: RefCell::new(String::new()),
            caret_on: Cell::new(true),
            caret_t: Cell::new(std::time::Instant::now()),
            ocr_on: Cell::new(false),
            ocr_waiting: Cell::new(false),
            ocr_png: RefCell::new(Vec::new()),
            ocr_text: RefCell::new(String::new()),
            ocr_w: Cell::new(0),
            ocr_h: Cell::new(0),
            panel_w: Cell::new(0.0),
            panel_h: Cell::new(0.0),
            sel_before: Cell::new(None),
            new_drag: Cell::new(false),
            text_editing: Cell::new(false),
            text_pos: Cell::new((0.0, 0.0)),
            text_buf: RefCell::new(String::new()),
            text_sess: Cell::new(0),
            text_preedit: RefCell::new(String::new()),
            text_cands: RefCell::new(Vec::new()),
            text_hl: Cell::new(0),
            text_anns: RefCell::new(Vec::new()),
            grab_req: Cell::new(0),
            focus_until: Cell::new(None),
            hue: Cell::new(0.0),
            sat: Cell::new(1.0),
            bright: Cell::new(1.0),
        }
    }

    pub(super) fn show(&self, backend: &mut Box<dyn UiBackend>, path: &str) -> bool {
        let Some((rgba, w, h)) = load_png_rgba(path) else {
            ui_log(&format!("shot: 读图失败 {path}"));
            return false;
        };
        let scale = ui_scale();
        let (sw_pt, sh_pt) = screen_size();
        self.comp.set_screen_w(sw_pt as f32);
        self.comp.set_screen_h(sh_pt as f32);
        // MinimalSoftwareWindow 的尺寸不会跟着组件属性走，必须显式设置，
        // 否则命中测试仍按默认 800x600 算，按钮点不到。
        self.msw
            .window()
            .set_size(slint::LogicalSize::new(sw_pt as f32, sh_pt as f32));
        let mut pb = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
        pb.make_mut_bytes().copy_from_slice(&rgba);
        self.comp.set_shot(slint::Image::from_rgba8(pb));
        *self.rgba.borrow_mut() = rgba;
        *self.work.borrow_mut() = self.rgba.borrow().clone();
        self.iw.set(w);
        self.ih.set(h);
        self.anns.borrow_mut().clear();
        self.undo_stack.borrow_mut().clear();
        *self.draft.borrow_mut() = None;
        self.tool.set(-1);
        self.comp.set_tool(-1);
        self.pal_open.set(false);
        self.custom_open.set(false);
        self.text_anns.borrow_mut().clear();
        self.text_editing.set(false);
        self.text_edit_idx.set(None);
        self.text_buf.borrow_mut().clear();
        self.comp.set_edit_on(false);
        self.comp.set_edit_text("".into());
        self.sync_sb();
        ui_log(&format!("shot: 冻结图 {w}x{h}，屏幕 {:?}", screen_size()));
        self.drag_start.set(None);
        self.sel.set(None);
        self.corner.set(0);
        self.radius_drag.set(false);
        self.size_edit.set(false);
        self.sel_ann.set(None);
        self.ann_drag.borrow_mut().take();
        self.comp.set_ann_sel_on(false);
        SHOT_EDIT_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        self.comp.set_size_edit_on(false);
        self.ocr_on.set(false);
        self.ocr_waiting.set(false);
        self.comp.set_ocr_on(false);
        self.comp.set_ocr_waiting(false);
        self.ocr_png.borrow_mut().clear();
        self.ocr_text.borrow_mut().clear();
        *self.tip_cur.borrow_mut() = String::new();
        self.comp.set_tip_on(false);
        self.last.set(std::time::Instant::now());
        self.shown_at.set(std::time::Instant::now());
        self.comp.set_has_sel(false);
        self.comp.set_info_on(false);
        // 冻结图已读进内存，源文件（portal 落在图片目录里的临时图）删掉
        let _ = std::fs::remove_file(path);
        backend.configure(
            Self::WIN,
            0,
            0,
            (sw_pt as f32 * scale).round() as u32,
            (sh_pt as f32 * scale).round() as u32,
        );
        if !self.visible.get() {
            backend.set_mapped(Self::WIN, true);
            // 覆盖窗是 override-redirect，拿不到键盘：整个截图会话都由
            // 1×1 键盘捕获窗接管，回车确认 / Esc 取消 / 方向键微调才可用。
            backend.shot_key_window(true);
            let _ = self.comp.show();
        }
        self.msw.window().request_redraw();
        self.visible.set(true);
        true
    }

    pub(super) fn hide(&self, backend: &mut Box<dyn UiBackend>) {
        backend.set_mapped(Self::WIN, false);
        let _ = self.comp.hide();
        self.visible.set(false);
        self.sel.set(None);
        self.drag_start.set(None);
        // 弹层状态不跨会话残留：否则下次打开截图会直接弹出颜色选择器
        self.pal_open.set(false);
        self.custom_open.set(false);
        if self.text_editing.get() {
            self.text_finish(false);
        }
        self.grab_req.set(-1);
        self.comp.set_palette_open(false);
        self.comp.set_custom_open(false);
        self.comp.set_has_sel(false);
        self.comp.set_info_on(false);
        self.radius_drag.set(false);
        self.size_edit.set(false);
        self.sel_ann.set(None);
        self.ann_drag.borrow_mut().take();
        self.comp.set_ann_sel_on(false);
        crate::ui::ui_hide();
        crate::capi::shot_text_end(self.text_sess.replace(0));
        self.text_preedit.borrow_mut().clear();
        self.text_cands.borrow_mut().clear();
        SHOT_EDIT_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        backend.shot_key_window(false);
        self.comp.set_size_edit_on(false);
        self.ocr_on.set(false);
        self.ocr_waiting.set(false);
        self.comp.set_ocr_on(false);
        self.comp.set_ocr_waiting(false);
        self.ocr_png.borrow_mut().clear();
        self.ocr_text.borrow_mut().clear();
        *self.tip_cur.borrow_mut() = String::new();
        self.comp.set_tip_on(false);
        self.buf.borrow_mut().clear();
        self.buf_dim.set((0, 0));
        self.dirty_rows.set(None);
        self.rgba.borrow_mut().clear();
    }

    /// 截图覆盖窗自身需要的下次唤醒延迟（光标闪烁或 30ms 贴帧节流）。
    pub(super) fn next_wait(&self, now: std::time::Instant) -> Option<Duration> {
        if !self.visible.get() {
            return None;
        }
        let mut out: Option<Duration> = None;
        if self.size_edit.get() {
            let rem = Duration::from_millis(500)
                .saturating_sub(now.saturating_duration_since(self.caret_t.get()));
            out = Some(out.map_or(rem, |d| d.min(rem)));
        }
        if self.needs_paint.get() || self.dirty_rows.get().is_some() {
            let rem = Duration::from_millis(30)
                .saturating_sub(now.saturating_duration_since(self.blit_t.get()));
            out = Some(out.map_or(rem, |d| d.min(rem)));
        }
        out
    }

    pub(super) fn draw(&self, backend: &mut Box<dyn UiBackend>) {
        if !self.visible.get() {
            return;
        }
        let scale = ui_scale();
        // 取字面板模式下窗口已被缩成面板大小，渲染尺寸跟着走
        let (bw_pt, bh_pt) = if self.ocr_on.get() {
            (self.panel_w.get(), self.panel_h.get())
        } else {
            let (sw, sh) = screen_size();
            (sw as f32, sh as f32)
        };
        let (w, h) = (
            (bw_pt * scale).round() as u32,
            (bh_pt * scale).round() as u32,
        );
        let fresh = self.buf_dim.get() != (w, h) || self.buf.borrow().len() != (w * h) as usize;
        if fresh {
            *self.buf.borrow_mut() = vec![Argb::default(); (w * h) as usize];
            self.buf_dim.set((w, h));
            self.dirty_rows.set(Some((0, h)));
            self.msw.window().request_redraw();
        }
        let mut tb = self.buf.borrow_mut();
        let mut dirty: Option<(u32, u32)> = None;
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.msw.draw_if_needed(|r: &SoftwareRenderer| {
                dirty = render_reused(r, &mut tb, w, h, fresh);
            });
        }));
        if self.needs_paint.replace(false) {
            dirty = Some((0, h));
        }
        let merged = merge_row_band(self.dirty_rows.get(), dirty);
        // 只有内容真的变了才贴帧：全屏 1920×1200 每 tick 贴一次会把
        // X 连接彻底堵死，表现为拖框/画箭头要等两三秒才一次性出现。
        if let Some((y0, y1)) = merged {
            // 贴一次全屏 ≈10–30ms，再快也没意义：限到 ~30fps，超出的合并脏行留到下一 tick。
            if self.blit_t.get().elapsed() < std::time::Duration::from_millis(30) {
                self.dirty_rows.set(Some((y0, y1)));
            } else {
                self.dirty_rows.set(None);
                backend.blit_rows(Self::WIN, &tb, w, h, y0, y1);
                self.blit_t.set(std::time::Instant::now());
            }
        }
    }

    pub(super) fn apply_sel(&self, x0: f32, y0: f32, x1: f32, y1: f32) {
        let (sw_pt, sh_pt) = screen_size();
        let x0 = x0.clamp(0.0, sw_pt as f32);
        let y0 = y0.clamp(0.0, sh_pt as f32);
        let x1 = x1.clamp(0.0, sw_pt as f32);
        let y1 = y1.clamp(0.0, sh_pt as f32);
        let (lx, ly) = (x0.min(x1), y0.min(y1));
        let (w, h) = ((x1 - x0).abs(), (y1 - y0).abs());
        self.comp.set_sel_x(lx);
        self.comp.set_sel_y(ly);
        self.comp.set_sel_w(w);
        self.comp.set_sel_h(h);
        self.comp.set_has_sel(true);
        let scale = ui_scale();
        self.comp.set_size_text(
            format!(
                "{} × {}",
                (w * scale).round() as i32,
                (h * scale).round() as i32
            )
            .into(),
        );
        self.sel.set(Some((lx, ly, w, h)));
        // 选区变了，工具条（一/二/三级）与左上信息条位置要跟着走
        self.sync_sb();
        self.sync_info();
    }

    pub(super) fn idle(&self) -> std::time::Duration {
        self.last.get().elapsed()
    }

    pub(super) fn uptime(&self) -> std::time::Duration {
        self.shown_at.get().elapsed()
    }

    pub(super) fn dbg_due(&self) -> bool {
        if self.dbg_last.get().elapsed() < std::time::Duration::from_secs(2) {
            return false;
        }
        self.dbg_last.set(std::time::Instant::now());
        true
    }

    /// 方向键微调选区（macOS 覆盖窗也支持）
    pub(super) fn nudge(&self, dx: f32, dy: f32) {
        if let Some((x, y, w, h)) = self.sel.get() {
            let (sw, sh) = screen_size();
            let nx = (x + dx).clamp(0.0, (sw as f32 - w).max(0.0));
            let ny = (y + dy).clamp(0.0, (sh as f32 - h).max(0.0));
            self.apply_sel(nx, ny, nx + w, ny + h);
            self.last.set(std::time::Instant::now());
        }
    }

    /// 文字工具的 rime 会话（懒创建）：用「衡」自己的输入法，所以能打中文；
    /// 独立会话，不碰宿主应用的输入状态。
    pub(super) fn text_session(&self) -> u64 {
        let s = self.text_sess.get();
        if s != 0 {
            return s;
        }
        let s = crate::capi::shot_text_start();
        self.text_sess.set(s);
        s
    }

    /// 把「已提交文字 + 组合串」刷新到 Slint。
    /// 覆盖窗在这里扮演宿主文本框（macOS 是 NSTextView）：内联显示组合串，
    /// 候选交给标准候选窗，和 mac 的分工一致。
    pub(super) fn sync_text_edit(&self) {
        let text = format!("{}{}", self.text_buf.borrow(), self.text_preedit.borrow());
        let scale = ui_scale();
        let size = self.font_size.get() as f32;
        // 底色块和落字用的包围盒同尺寸（text_box_dev），编辑时就是最终样子
        let w = text_width(size * scale, &text) / scale + 8.0;
        let h = text_line_height(size * scale) / scale + 8.0;
        let fill = self.text_fill.get();
        self.comp.set_edit_fill_on(fill.is_some());
        if let Some(f) = fill {
            self.comp
                .set_edit_fill_color(slint::Color::from_argb_u8(f[3], f[0], f[1], f[2]));
        }
        self.comp.set_edit_w(w);
        self.comp.set_edit_h(h);
        self.comp.set_edit_text(text.into());
    }

    /// 把标准候选窗定位到文字插入点（和普通打字同一个窗口/配色/交互）
    pub(super) fn sync_text_candwin(&self) {
        let rid = crate::global::SESSIONS.rime_id(self.text_sess.get());
        let Some(rid) = rid else { return };
        if self.text_preedit.borrow().is_empty() {
            crate::ui::ui_hide();
            return;
        }
        let (x, y) = self.text_pos.get();
        let size = self.font_size.get() as f32;
        let scale = ui_scale();
        // 与外壳同一套约定：设备像素，y = 光标行底边，top = 光标行顶边
        let top = ((y - size) * scale).round() as i32;
        let bottom = (y * scale).round() as i32;
        let left = (x * scale).round() as i32;
        crate::ui::ui_sync_ex(rid, left, bottom, top);
    }

    /// 喂一个按键给文字会话
    pub(super) fn text_feed(&self, keysym: i32, shift: bool) {
        let sess = self.text_session();
        if sess == 0 {
            return;
        }
        let snap = crate::capi::shot_text_feed(sess, keysym, i32::from(shift));
        if let Some(c) = snap.commit {
            self.text_buf.borrow_mut().push_str(&c);
        }
        *self.text_preedit.borrow_mut() = snap.preedit;
        *self.text_cands.borrow_mut() = snap.cands;
        self.text_hl.set(snap.hl);
        self.sync_text_edit();
        // 候选/预编辑交给标准候选窗（和普通打字同一个窗口、同一套配色与交互），
        // 组合串为空就把它收起来。
        self.sync_text_candwin();
    }

    pub(super) fn text_begin(&self, x: f32, y: f32) {
        self.text_begin_at(x, y, None, "");
    }

    /// 进文字编辑。replacing = 双击重编辑已有的第几条（macOS beginTextEditing）
    pub(super) fn text_begin_at(&self, x: f32, y: f32, replacing: Option<usize>, initial: &str) {
        if self.text_editing.get() {
            self.text_finish(true);
        }
        self.text_editing.set(true);
        self.text_edit_idx.set(replacing);
        self.text_pos.set((x, y));
        self.text_buf.borrow_mut().clear();
        self.text_buf.borrow_mut().push_str(initial);
        self.text_preedit.borrow_mut().clear();
        self.text_cands.borrow_mut().clear();
        self.text_hl.set(0);
        self.comp.set_edit_on(true);
        self.comp.set_edit_x(x);
        self.comp.set_edit_y(y);
        let size = self.font_size.get() as f32;
        self.comp.set_edit_size(size);
        let c = self.text_color.get();
        self.comp
            .set_edit_color(slint::Color::from_argb_u8(c[3], c[0], c[1], c[2]));
        self.sync_text_edit();
        // 建一个独立 rime 会话：中文由「衡」自己打
        self.text_session();
    }

    /// 双击已有文字：用它自己的样式重新进编辑（macOS editExistingText）
    pub(super) fn text_edit_begin(&self, i: usize) -> bool {
        let Some((x, y, size, color, s, fill)) = self.text_anns.borrow().get(i).cloned() else {
            return false;
        };
        self.text_color.set(color);
        self.font_size.set(size as i32);
        // 填充也带回编辑态，否则二次编辑会莫名其妙丢掉底色
        self.text_fill.set(fill);
        self.sync_sb();
        // 和 macOS 一样：进编辑时先取消选中，避免选择框压着正在打字的文本
        self.ann_deselect();
        self.text_begin_at(x, y, Some(i), &s);
        true
    }

    pub(super) fn text_backspace(&self) {
        self.text_buf.borrow_mut().pop();
        // 走同一套同步：底色块/预览宽度要跟着文字一起缩，不能只改文本
        self.sync_text_edit();
    }

    pub(super) fn text_finish(&self, commit: bool) {
        self.text_editing.set(false);
        self.comp.set_edit_on(false);
        self.comp.set_edit_text("".into());
        // 组合串里剩下的东西直接丢掉（Esc 语义），会话用完即销
        crate::capi::shot_text_end(self.text_sess.replace(0));
        self.text_preedit.borrow_mut().clear();
        self.text_cands.borrow_mut().clear();
        self.text_hl.set(0);
        let existing = self.text_edit_idx.replace(None);
        if commit {
            let s = self.text_buf.borrow().clone();
            let (x, y) = self.text_pos.get();
            if !s.is_empty() {
                self.push_undo();
                let size = self.font_size.get() as f32;
                let color = self.text_color.get();
                let fill = self.text_fill.get();
                let idx = match existing {
                    Some(i) if i < self.text_anns.borrow().len() => {
                        // 二次编辑：坐标沿用原落笔点，只换内容/字号/颜色/填充
                        let mut texts = self.text_anns.borrow_mut();
                        texts[i].2 = size;
                        texts[i].3 = color;
                        texts[i].4 = s;
                        texts[i].5 = fill;
                        i
                    }
                    _ => {
                        let mut texts = self.text_anns.borrow_mut();
                        texts.push((x, y, size, color, s, fill));
                        texts.len() - 1
                    }
                };
                // 落字后选中它（macOS finishTextEditing 里 selectedIndex = 新下标）
                self.sel_ann.set(Some(SelItem::Text(idx)));
                self.repaint();
                self.sync_ann_sel();
            } else if let Some(i) = existing {
                // 把文字改空了 = 删掉这条（macOS 同款）
                if i < self.text_anns.borrow().len() {
                    self.push_undo();
                    self.text_anns.borrow_mut().remove(i);
                    self.ann_deselect();
                    self.repaint();
                }
            }
        }
        self.text_buf.borrow_mut().clear();
    }

    pub(super) fn set_tool(&self, t: i32) {
        self.tool.set(t);
        self.comp.set_tool(t);
        self.pal_open.set(false);
        self.custom_open.set(false);
        self.sync_sb();
    }

    /// 二级工具条矩形（逻辑 px；宽度按工具取 macOS 的三种布局）
    pub(super) fn sb_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let tool = self.tool.get();
        if tool < 0 {
            return None;
        }
        let (bx, by, bw, _) = self.bar_rect()?;
        let w = match tool {
            0 | 4 => 340.0f32,
            3 => 190.0,
            _ => 176.0,
        };
        let (_, sh_pt) = screen_size();
        let bh = 34.0f32;
        // 默认往下弹（一级条下方 6px）；下方放不下才翻到上面
        let mut y = by + 36.0 + 6.0;
        if y + bh > sh_pt as f32 - 8.0 {
            y = by - bh - 6.0;
        }
        y = y.max(8.0).min(sh_pt as f32 - bh - 8.0);
        Some((bx + bw - w, y, w, bh))
    }

    /// 三级颜色板位置（宽度固定 190）
    pub(super) fn palette_pos(&self) -> (f32, f32) {
        let (sx, sy, sw, _) = match self.sb_rect() {
            Some(v) => v,
            None => return (8.0, 8.0),
        };
        let w = 190.0f32;
        let h = self.palette_h();
        let mut x = sx + sw - 51.0 + 24.0 - w;
        // 默认从二级条下方弹出；下方放不下才往上
        let mut y = sy + 34.0 + 6.0;
        if y + h > screen_size().1 as f32 - 8.0 {
            y = sy - h - 6.0;
        }
        y = y.max(8.0);
        x = x.max(8.0);
        (x, y)
    }

    /// 颜色板行数：非填充 12 格（11 预设 + 彩虹）/ 填充 13 格（无 + 11 + 彩虹）
    pub(super) fn palette_h(&self) -> f32 {
        let count = if self.pal_target.get() == 2 { 13 } else { 12 };
        let rows = ((count + 5) / 6) as f32;
        rows * 30.0 + 10.0
    }

    /// 自定义取色面板位置：贴颜色板（或二级条）右缘
    pub(super) fn custom_pos(&self) -> (f32, f32) {
        let (w, h) = (216.0f32, 192.0f32);
        let (bx, by, bw, bh) = if self.pal_open.get() {
            let (px, py) = self.palette_pos();
            (px, py, 190.0f32, self.palette_h())
        } else {
            match self.sb_rect() {
                Some(v) => v,
                None => return (8.0, 8.0),
            }
        };
        let x = (bx + bw - w).max(8.0);
        let mut y = by + bh + 6.0;
        if y + h > screen_size().1 as f32 - 8.0 {
            y = by - h - 6.0;
        }
        (x, y.max(8.0))
    }

    /// 把二级/三级参数同步到 Slint
    pub(super) fn sync_sb(&self) {
        if self.sb_rect().is_none() {
            self.comp.set_sb_w(0.0);
            self.comp.set_palette_open(false);
            // 没有工具时必须把自定义取色也收掉，否则下次打开截图会直接弹出来
            self.comp.set_custom_open(false);
            return;
        }
        let (x, y, w, _) = self.sb_rect().unwrap();
        self.comp.set_sb_x(x);
        self.comp.set_sb_y(y);
        self.comp.set_sb_w(w);
        self.comp
            .set_lw_ratio(((self.line_w.get() - 1.0) / 11.0).clamp(0.0, 1.0));
        self.comp
            .set_lw_text(format!("{}", self.line_w.get().round() as i32).into());
        self.comp
            .set_block_ratio(((self.block.get() - 1) as f32 / 9.0).clamp(0.0, 1.0));
        self.comp.set_block_text(format!("{}", self.block.get()).into());
        self.comp
            .set_font_ratio(((self.font_size.get() - 12) as f32 / 108.0).clamp(0.0, 1.0));
        self.comp
            .set_font_text(format!("{}", self.font_size.get()).into());
        self.comp.set_shape_kind(self.shape_kind.get());
        self.comp.set_shape_filled(self.shape_filled.get());
        self.comp.set_mosaic_blur(self.mosaic_blur.get());
        self.comp.set_mosaic_brush(self.mosaic_brush.get());
        let c = self.color.get();
        self.comp
            .set_pen_color(slint::Color::from_argb_u8(c[3], c[0], c[1], c[2]));
        let tc = self.text_color.get();
        self.comp
            .set_text_color(slint::Color::from_argb_u8(tc[3], tc[0], tc[1], tc[2]));
        let tf = self.text_fill.get();
        self.comp.set_text_fill_on(tf.is_some());
        if let Some(f) = tf {
            self.comp
                .set_text_fill_color(slint::Color::from_argb_u8(f[3], f[0], f[1], f[2]));
        }
        let open = self.pal_open.get();
        self.comp.set_palette_open(open);
        if open {
            let (px, py) = self.palette_pos();
            self.comp.set_pal_x(px);
            self.comp.set_pal_y(py);
            let target = self.pal_target.get();
            let mut colors: Vec<slint::Color> = Vec::new();
            if target == 2 {
                colors.push(slint::Color::from_argb_u8(0, 0, 0, 0));
            }
            for p in SHOT_PRESETS.iter() {
                colors.push(slint::Color::from_argb_u8(p[3], p[0], p[1], p[2]));
            }
            // 末位留给「彩虹」格（自定义取色）
            while colors.len() < 12 {
                colors.push(slint::Color::from_argb_u8(255, 255, 255, 255));
            }
            // 13 = 无 + 11 预设 + 彩虹
            let count = if target == 2 { 13 } else { 12 };
            self.comp.set_pal_count(count);
            self.comp
                .set_pal_colors(slint::ModelRc::new(slint::VecModel::from(colors)));
            self.comp.set_pal_first_none(target == 2);
            let cur = match target {
                0 => self.color.get(),
                1 => self.text_color.get(),
                _ => self.text_fill.get().unwrap_or([0, 0, 0, 0]),
            };
            let start = if target == 2 { 1usize } else { 0 };
            let mut sel = -1i32;
            for (i, p) in SHOT_PRESETS.iter().enumerate() {
                if p[0] == cur[0] && p[1] == cur[1] && p[2] == cur[2] {
                    sel = (i + start) as i32;
                }
            }
            if target == 2 && self.text_fill.get().is_none() {
                sel = 0;
            }
            self.comp.set_pal_sel(sel);
        }
        // 自定义取色面板
        let co = self.custom_open.get();
        self.comp.set_custom_open(co);
        if co {
            let (cx, cy) = self.custom_pos();
            self.comp.set_custom_x(cx);
            self.comp.set_custom_y(cy);
            let (h, s, v) = (self.hue.get(), self.sat.get(), self.bright.get());
            let (r, g, b) = (shot_hsv_to_rgb(h, 1.0, 1.0)[0], shot_hsv_to_rgb(h, 1.0, 1.0)[1], shot_hsv_to_rgb(h, 1.0, 1.0)[2]);
            self.comp
                .set_hue_color(slint::Color::from_argb_u8(255, r, g, b));
            self.comp.set_sv_sat(s);
            self.comp.set_sv_bright(v);
            self.comp.set_hue_ratio(h / 360.0);
            let cur = self.active_color();
            self.comp
                .set_chip_color(slint::Color::from_argb_u8(255, cur[0], cur[1], cur[2]));
            self.comp
                .set_hex_text(format!("#{:02X}{:02X}{:02X}", cur[0], cur[1], cur[2]).into());
        }
    }

    /// 当前正在编辑的颜色（按色板目标）
    pub(super) fn active_color(&self) -> [u8; 4] {
        match self.pal_target.get() {
            0 => self.color.get(),
            1 => self.text_color.get(),
            _ => self.text_fill.get().unwrap_or(self.color.get()),
        }
    }

    pub(super) fn set_active_color(&self, c: [u8; 4]) {
        match self.pal_target.get() {
            0 => self.color.set(c),
            1 => self.text_color.set(c),
            _ => self.text_fill.set(Some(c)),
        }
    }

    pub(super) fn sb_click(&self, i: i32) {
        match i {
            0..=2 => self.shape_kind.set(i),
            3 => self.shape_filled.set(false),
            4 => self.shape_filled.set(true),
            10 => self.mosaic_blur.set(false),
            11 => self.mosaic_blur.set(true),
            12 => self.mosaic_brush.set(true),
            13 => self.mosaic_brush.set(false),
            20 => {
                self.pal_target.set(1);
                self.pal_open.set(true);
            }
            21 => {
                self.pal_target.set(2);
                self.pal_open.set(true);
            }
            30 | 31 => {
                self.pal_target.set(0);
                self.pal_open.set(true);
            }
            _ => {}
        }
        self.sync_sb();
    }

    pub(super) fn sb_slider(&self, which: i32, ratio: f32) {
        let t = ratio.clamp(0.0, 1.0);
        match which {
            0 => self.line_w.set(1.0 + t * 11.0),
            1 => self.block.set(1 + (t * 9.0).round() as i32),
            _ => self.font_size.set(12 + (t * 108.0).round() as i32),
        }
        self.sync_sb();
    }

    pub(super) fn custom_sv(&self, sat: f32, bright: f32) {
        self.sat.set(sat.clamp(0.0, 1.0));
        self.bright.set(bright.clamp(0.0, 1.0));
        let c = shot_hsv_to_rgb(self.hue.get(), self.sat.get(), self.bright.get());
        self.set_active_color(c);
        self.sync_sb();
    }

    pub(super) fn custom_hue(&self, ratio: f32) {
        self.hue.set((ratio.clamp(0.0, 1.0) * 360.0).min(359.9));
        let c = shot_hsv_to_rgb(self.hue.get(), self.sat.get(), self.bright.get());
        self.set_active_color(c);
        self.sync_sb();
    }

    pub(super) fn palette_pick(&self, i: i32) {
        let target = self.pal_target.get();
        let count = if target == 2 { 13 } else { 12 };
        if i == count - 1 {
            // 彩虹格：打开自定义取色，并从当前色同步 HSV
            let (h, s, v) = shot_rgb_to_hsv(self.active_color());
            self.hue.set(h);
            self.sat.set(s);
            self.bright.set(v);
            self.custom_open.set(true);
            self.sync_sb();
            return;
        }
        if target == 2 && i == 0 {
            self.text_fill.set(None);
        } else {
            let idx = if target == 2 { i - 1 } else { i };
            if idx >= 0 && (idx as usize) < SHOT_PRESETS.len() {
                let c = SHOT_PRESETS[idx as usize];
                match target {
                    0 => self.color.set(c),
                    1 => self.text_color.set(c),
                    _ => self.text_fill.set(Some(c)),
                }
            }
        }
        self.pal_open.set(false);
        self.custom_open.set(false);
        self.sync_sb();
    }

    /// 注释的可点选包围盒（设备 px，按线宽外扩，macOS annotationBounds 同款）
    pub(super) fn ann_bounds_dev(a: &ShotAnn) -> (f32, f32, f32, f32) {
        let pad = (a.width.max(3.0)) / 2.0 + 3.0;
        if a.pts.len() < 2 {
            return (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        }
        let (x0, y0) = a.pts[0];
        let (x1, y1) = a.pts[1];
        (
            x0.min(x1) - pad,
            y0.min(y1) - pad,
            x0.max(x1) + pad,
            y0.max(y1) + pad,
        )
    }

    /// 文字注释的包围盒（设备 px）。存的 (x, y) 是点击落笔点，文字画在它上方
    /// 一个字号的位置，外扩 4 点留出命中余量（macOS textBox 同款）。
    pub(super) fn text_box_dev(x: f32, y: f32, size: f32, s: &str) -> (f32, f32, f32, f32) {
        let scale = ui_scale();
        let pad = 4.0 * scale;
        let left = x * scale - pad;
        let top = (y - size) * scale - pad;
        let w = text_width(size * scale, s);
        // 纵向用真实行高，上下各留 pad → 文字在框里居中（对齐 macOS textBox）。
        let h = text_line_height(size * scale) + pad * 2.0;
        (left, top, left + w + pad * 2.0, top + h)
    }

    pub(super) fn text_bounds_dev(t: &ShotText) -> (f32, f32, f32, f32) {
        Self::text_box_dev(t.0, t.1, t.2, &t.4)
    }

    /// 这条注释能不能被点选（画笔、马赛克涂抹是连续落笔，选中会挡住继续画）
    pub(super) fn ann_selectable(a: &ShotAnn) -> bool {
        match a.tool {
            0 => true,                          // 形状（矩形/圆/线）
            1 => true,                          // 箭头
            4 => !a.brush_mode,                 // 马赛克：只有框选能选
            _ => false,                         // 画笔 / 文字（文字走 text_anns）
        }
    }

    /// 点到某条注释上？后画的优先（macOS annotationHit 同款）。
    /// 文字是在图形之后烘焙的，所以先查文字。
    pub(super) fn ann_hit(&self, x: f32, y: f32) -> Option<SelItem> {
        let scale = ui_scale();
        let (px, py) = (x * scale, y * scale);
        {
            let texts = self.text_anns.borrow();
            for (i, t) in texts.iter().enumerate().rev() {
                let (l, tp, r, b) = Self::text_bounds_dev(t);
                if px >= l && px <= r && py >= tp && py <= b {
                    return Some(SelItem::Text(i));
                }
            }
        }
        let anns = self.anns.borrow();
        for (i, a) in anns.iter().enumerate().rev() {
            if !Self::ann_selectable(a) {
                continue;
            }
            // 线 / 箭头按「到线段的距离」判定，其余按包围盒
            let is_line = a.tool == 1 || (a.tool == 0 && a.shape == 2);
            if is_line {
                if a.pts.len() < 2 {
                    continue;
                }
                let ((ax, ay), (bx, by)) = (a.pts[0], a.pts[1]);
                let (dx, dy) = (bx - ax, by - ay);
                let len2 = dx * dx + dy * dy;
                let t = if len2 > 0.0001 {
                    (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let (cx, cy) = (ax + t * dx, ay + t * dy);
                let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
                if d <= (6.0 * scale).max(a.width) {
                    return Some(SelItem::Ann(i));
                }
            } else {
                let (l, t, r, b) = Self::ann_bounds_dev(a);
                if px >= l && px <= r && py >= t && py <= b {
                    return Some(SelItem::Ann(i));
                }
            }
        }
        None
    }

    /// 选中并开始拖动（macOS beginAnnotationDrag）
    pub(super) fn ann_sel_begin(&self, sel: SelItem, x: f32, y: f32) {
        self.sel_ann.set(Some(sel));
        let pts = match sel {
            SelItem::Ann(i) => self
                .anns
                .borrow()
                .get(i)
                .map(|a| a.pts.clone())
                .unwrap_or_default(),
            SelItem::Text(i) => self
                .text_anns
                .borrow()
                .get(i)
                .map(|t| vec![(t.0, t.1)])
                .unwrap_or_default(),
        };
        *self.ann_drag.borrow_mut() = Some((sel, (x, y), pts));
        self.ann_moved.set(false);
        self.sync_ann_sel();
        self.msw.window().request_redraw();
    }

    /// 拖动中：把按下点到现在点的位移加到原始点集上
    pub(super) fn ann_drag_to(&self, x: f32, y: f32) {
        let Some((sel, (sx, sy), origin)) = self.ann_drag.borrow().clone() else {
            return;
        };
        let scale = ui_scale();
        let (dx, dy) = ((x - sx) * scale, (y - sy) * scale);
        // 真的动了才记一步撤销，避免「点一下」也占一格（macOS 同款阈值）
        if !self.ann_moved.get() {
            if dx.abs() + dy.abs() <= 1.0 {
                return;
            }
            self.push_undo();
            self.ann_moved.set(true);
        }
        match sel {
            SelItem::Ann(i) => {
                let mut anns = self.anns.borrow_mut();
                let Some(a) = anns.get_mut(i) else { return };
                for (p, o) in a.pts.iter_mut().zip(origin.iter()) {
                    *p = (o.0 + dx, o.1 + dy);
                }
            }
            SelItem::Text(i) => {
                let Some(o) = origin.first().copied() else { return };
                let mut texts = self.text_anns.borrow_mut();
                let Some(t) = texts.get_mut(i) else { return };
                // 文字存的是逻辑 px，直接用逻辑位移
                t.0 = o.0 + (x - sx);
                t.1 = o.1 + (y - sy);
            }
        }
        if self.draft_t.get().elapsed() < std::time::Duration::from_millis(33) {
            return;
        }
        self.repaint();
        self.sync_ann_sel();
    }

    pub(super) fn ann_drag_end(&self) {
        if self.ann_drag.borrow_mut().take().is_some() {
            // 只是点了一下（没移动）：不重绘整张图
            if self.ann_moved.replace(false) {
                self.repaint();
            }
            self.sync_ann_sel();
        }
    }

    pub(super) fn ann_deselect(&self) {
        if self.sel_ann.replace(None).is_some() {
            self.sync_ann_sel();
            self.msw.window().request_redraw();
        }
    }

    /// 删除选中的注释（macOS ⌫/⌦）
    pub(super) fn ann_delete_selected(&self) {
        let Some(sel) = self.sel_ann.get() else { return };
        match sel {
            SelItem::Ann(i) => {
                if i >= self.anns.borrow().len() {
                    self.ann_deselect();
                    return;
                }
                self.push_undo();
                self.anns.borrow_mut().remove(i);
            }
            SelItem::Text(i) => {
                if i >= self.text_anns.borrow().len() {
                    self.ann_deselect();
                    return;
                }
                self.push_undo();
                self.text_anns.borrow_mut().remove(i);
            }
        }
        self.ann_deselect();
        self.repaint();
    }

    /// 方向键微调选中的注释
    pub(super) fn ann_nudge(&self, dx: f32, dy: f32) {
        let Some(sel) = self.sel_ann.get() else { return };
        // 下标可能因撤销/删除而过期：先确认还在，避免压进一条什么都不改的撤销
        let alive = match sel {
            SelItem::Ann(i) => self.anns.borrow().get(i).is_some(),
            SelItem::Text(i) => self.text_anns.borrow().get(i).is_some(),
        };
        if !alive {
            self.ann_deselect();
            return;
        }
        let scale = ui_scale();
        self.push_undo();
        match sel {
            SelItem::Ann(i) => {
                let mut anns = self.anns.borrow_mut();
                let Some(a) = anns.get_mut(i) else { return };
                for p in a.pts.iter_mut() {
                    *p = (p.0 + dx * scale, p.1 + dy * scale);
                }
            }
            SelItem::Text(i) => {
                let mut texts = self.text_anns.borrow_mut();
                let Some(t) = texts.get_mut(i) else { return };
                t.0 += dx;
                t.1 += dy;
            }
        }
        self.repaint();
        self.sync_ann_sel();
    }

    /// 把选中框（蓝色虚线框）的几何推给 Slint（逻辑 px）
    pub(super) fn sync_ann_sel(&self) {
        let Some(sel) = self.sel_ann.get() else {
            self.comp.set_ann_sel_on(false);
            return;
        };
        let scale = ui_scale();
        let bounds = match sel {
            SelItem::Ann(i) => self.anns.borrow().get(i).map(Self::ann_bounds_dev),
            SelItem::Text(i) => self
                .text_anns
                .borrow()
                .get(i)
                .map(Self::text_bounds_dev),
        };
        match bounds {
            Some((l, t, r, b)) => {
                self.comp.set_ann_sel_x(l / scale - 3.0);
                self.comp.set_ann_sel_y(t / scale - 3.0);
                self.comp.set_ann_sel_w((r - l) / scale + 6.0);
                self.comp.set_ann_sel_h((b - t) / scale + 6.0);
                self.comp.set_ann_sel_on(true);
            }
            None => self.comp.set_ann_sel_on(false),
        }
    }

    /// 改注释前压快照（macOS pushUndo：图形和文字一起存，撤销才能跨类型）
    pub(super) fn push_undo(&self) {
        let snap = (self.anns.borrow().clone(), self.text_anns.borrow().clone());
        let mut st = self.undo_stack.borrow_mut();
        st.push(snap);
        if st.len() > 40 {
            st.remove(0);
        }
    }

    /// 撤销一步：恢复上一份快照（macOS undo：选中清空并重绘）
    pub(super) fn undo(&self) {
        let Some((anns, texts)) = self.undo_stack.borrow_mut().pop() else {
            return;
        };
        *self.anns.borrow_mut() = anns;
        *self.text_anns.borrow_mut() = texts;
        // 撤销后选中下标可能越界
        self.ann_deselect();
        self.repaint();
    }

    /// 重画：底图 + 已提交注释 + 草稿 → 覆盖窗显示（确认时也从这里裁剪）
    pub(super) fn repaint(&self) {
        let w = self.iw.get();
        let h = self.ih.get();
        if w == 0 || h == 0 {
            return;
        }
        let base = self.rgba.borrow();
        let mut work = base.clone();
        for a in self.anns.borrow().iter() {
            draw_ann(&mut work, &base, w, h, a);
        }
        if let Some(a) = self.draft.borrow().as_ref() {
            draw_ann(&mut work, &base, w, h, a);
        }
        // 文字注释（已提交）：按逻辑 px 存的，这里换到设备像素再烘焙
        let scale = ui_scale();
        let texts: Vec<ShotText> = self.text_anns.borrow().iter().cloned().collect();
        for (tx, ty, size, color, s, fill) in texts {
            let (l, t, r, b) = Self::text_box_dev(tx, ty, size, &s);
            // 有底色就先铺一块圆角底（macOS 先画 fillColor 再落字）
            if let Some(f) = fill {
                ann_fill_round_rect(&mut work, w, h, l, t, r, b, 2.0 * scale, f);
            }
            // 存的 (tx, ty) 是点击点；预览时文字画在点击点「上方」一个字号，
            // 这里按同样的顶边落字，提交前后位置才不会跳。
            bake_text(
                &mut work,
                w,
                h,
                tx * scale,
                (ty - size) * scale,
                size * scale,
                color,
                &s,
            );
        }
        *self.work.borrow_mut() = work.clone();
        let mut pb = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
        pb.make_mut_bytes().copy_from_slice(&work);
        self.comp.set_shot(slint::Image::from_rgba8(pb));
        self.needs_paint.set(true);
        self.draft_t.set(std::time::Instant::now());
        self.last.set(std::time::Instant::now());
    }

    /// 一级工具条的矩形（逻辑 px，与 Slint 里的布局一致）
    pub(super) fn bar_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let (sx, sy, sw, sh) = self.sel.get()?;
        let (_, sh_pt) = screen_size();
        let (w, h) = (356.0f32, 36.0f32);
        let y = if sy + sh + 46.0 > sh_pt as f32 - 8.0 {
            sy + sh - 44.0
        } else {
            sy + sh + 10.0
        };
        Some((sx + sw - w, y, w, h))
    }

    /// 左上信息条的矩形（逻辑 px，与 Slint 里的布局一致）
    pub(super) fn info_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let (sx, sy, sw, sh) = self.sel.get()?;
        // macOS 只有选区够大才显示信息条
        if sw <= 4.0 || sh <= 4.0 {
            return None;
        }
        let (sw_pt, _) = screen_size();
        let (w, h) = (228.0f32, 30.0f32);
        let x = sx.max(8.0).min((sw_pt as f32 - w - 8.0).max(8.0));
        // 默认在选区上方（框外），上面放不下才落回选区内部顶端
        let y = if sy - h - 8.0 >= 8.0 {
            sy - h - 8.0
        } else {
            sy + 8.0
        };
        Some((x, y, w, h))
    }

    /// 信息条里的圆角滑杆（macOS infoSliderRect：76 宽、20 高，右缘留 26 给数值）
    pub(super) fn info_slider_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let (bx, by, bw, _) = self.info_rect()?;
        Some((bx + bw - 8.0 - 26.0 - 76.0 - 6.0, by + 5.0, 76.0, 20.0))
    }

    pub(super) fn sync_info(&self) {
        match self.info_rect() {
            Some((x, y, _, _)) => {
                self.comp.set_info_on(true);
                self.comp.set_ib_x(x);
                self.comp.set_ib_y(y);
            }
            None => self.comp.set_info_on(false),
        }
        self.comp.set_corner(self.corner.get());
        self.comp
            .set_corner_text(format!("{}", self.corner.get()).into());
    }

    pub(super) fn apply_radius(&self, x: f32) {
        let Some((sx, _, sw, _)) = self.info_slider_rect() else {
            return;
        };
        let t = ((x - sx) / sw).clamp(0.0, 1.0);
        self.apply_radius_ratio(t);
    }

    pub(super) fn apply_radius_ratio(&self, t: f32) {
        let t = t.clamp(0.0, 1.0);
        self.corner.set((t * 100.0).round() as i32);
        self.sync_info();
        self.msw.window().request_redraw();
    }

    /// 尺寸编辑浮条的矩形（macOS sizeEditorRect：默认在信息条上方，放不下落到下方）
    pub(super) fn se_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let (ix, iy, _, _) = self.info_rect()?;
        let (sw_pt, _) = screen_size();
        let (w, h) = (246.0f32, 34.0f32);
        let x = ix.max(8.0).min((sw_pt as f32 - w - 8.0).max(8.0));
        let y = if iy - h - 6.0 >= 8.0 {
            iy - h - 6.0
        } else {
            iy + 30.0 + 6.0
        };
        Some((x, y, w, h))
    }

    pub(super) fn sync_size_edit(&self) {
        let on = self.size_edit.get() && self.se_rect().is_some();
        self.comp.set_size_edit_on(on);
        if let Some((x, y, _, _)) = self.se_rect() {
            self.comp.set_se_x(x);
            self.comp.set_se_y(y);
        }
        self.comp
            .set_se_w_text(self.size_w.borrow().clone().into());
        self.comp
            .set_se_h_text(self.size_h.borrow().clone().into());
        self.comp.set_se_field(self.size_field.get());
        // 光标位置：当前格中心 + 半段文字宽（12px 数字约 6.8px 宽）
        let field_x = if self.size_field.get() == 0 { 30.0 } else { 110.0 };
        let text = if self.size_field.get() == 0 {
            self.size_w.borrow().clone()
        } else {
            self.size_h.borrow().clone()
        };
        let cx = (field_x + 25.0 + text.chars().count() as f32 * 6.8 * 0.5)
            .clamp(field_x + 4.0, field_x + 46.0);
        self.comp.set_se_caret_x(cx);
        self.comp.set_se_caret_on(self.caret_on.get());
    }

    /// 光标闪烁：UI 循环里每 500ms 翻一次
    pub(super) fn caret_tick(&self) {
        if !self.size_edit.get() {
            return;
        }
        if self.caret_t.get().elapsed() < std::time::Duration::from_millis(500) {
            return;
        }
        self.caret_t.set(std::time::Instant::now());
        self.caret_on.set(!self.caret_on.get());
        self.comp.set_se_caret_on(self.caret_on.get());
        self.msw.window().request_redraw();
    }

    /// 点左上信息条的「宽 × 高」：在信息条上方弹出输入条（macOS 同款），
    /// 键盘由覆盖窗自己抓，不弹独立窗口、不会打断截取状态。
    pub(super) fn size_edit_begin(&self) {
        let Some((_, _, w, h)) = self.sel.get() else {
            return;
        };
        let scale = ui_scale();
        *self.size_w.borrow_mut() = format!("{}", (w * scale).round() as i32);
        *self.size_h.borrow_mut() = format!("{}", (h * scale).round() as i32);
        self.size_field.set(0);
        self.caret_on.set(true);
        self.caret_t.set(std::time::Instant::now());
        self.size_edit.set(true);
        SHOT_EDIT_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
        ui_log("shot: 尺寸输入条打开");
        // 覆盖窗拿不到物理按键：临时开一个 1×1 普通窗口接管键盘
        send_cmd(UiCmd::ShotKeyboard(true));
        self.sync_size_edit();
        self.last.set(std::time::Instant::now());
        self.msw.window().request_redraw();
    }

    pub(super) fn size_edit_close(&self) {
        if !self.size_edit.replace(false) {
            return;
        }
        SHOT_EDIT_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        self.comp.set_size_edit_on(false);
        self.msw.window().request_redraw();
    }

    pub(super) fn size_edit_apply(&self) {
        let w: f32 = self.size_w.borrow().trim().parse().unwrap_or(0.0);
        let h: f32 = self.size_h.borrow().trim().parse().unwrap_or(0.0);
        if w <= 0.0 || h <= 0.0 {
            return; // 非法值：确认时什么都不做（macOS 同款）
        }
        self.apply_size(w, h);
        self.size_edit_close();
    }

    /// 输入条的按键：只吃数字 / 退格 / Tab / 回车 / Esc，其它忽略。
    /// 数字按 X 固定 keycode 换算（主键盘 10..=19 → 1..9,0；小键盘 79..=87/90），
    /// 不依赖 GetKeyboardMapping —— 覆盖窗拿不到焦点，查表路径实测不可靠。
    pub(super) fn size_edit_key(&self, key: u8, ch: Option<char>) {
        // 数字一律按实际 keysym 换算（key_char 已处理主键盘/小键盘，
        // 小键盘的 keycode 是按网格排的，硬编码会错位）
        // 小键盘 keycode 是按网格排的（79=KP7 … 87=KP1），
        // keysym 又会随 NumLock 变成 KP_End 之类，所以这里按 keycode 直取。
        let kp = match key {
            79 => Some('7'),
            80 => Some('8'),
            81 => Some('9'),
            83 => Some('4'),
            84 => Some('5'),
            85 => Some('6'),
            87 => Some('1'),
            88 => Some('2'),
            89 => Some('3'),
            90 => Some('0'),
            _ => None,
        };
        let code = match key {
            22 => -1,
            36 | 76 | 104 => -2,
            9 => -3,
            23 => -4,
            _ => kp
                .or(ch.filter(|c| c.is_ascii_digit()))
                .map(|c| c as i32)
                .unwrap_or(-9),
        };
        ui_log(&format!("shot: 键 key={key} ch={ch:?} code={code}"));
        self.size_edit_feed(code);
    }

    /// 统一的输入处理：外壳转来的按键与 X 抓到的按键都走这里
    /// （-1 退格 / -2 回车 / -3 Esc / -4 Tab / 其它 = 字符）
    pub(super) fn size_edit_feed(&self, code: i32) {
        if !self.size_edit.get() {
            return;
        }
        ui_log(&format!("shot: 尺寸输入 code={code}"));
        self.caret_on.set(true);
        self.caret_t.set(std::time::Instant::now());
        match code {
            -1 => {
                let mut b = if self.size_field.get() == 0 {
                    self.size_w.borrow_mut()
                } else {
                    self.size_h.borrow_mut()
                };
                b.pop();
            }
            -2 => {
                self.size_edit_apply();
                return;
            }
            -3 => {
                self.size_edit_close();
                return;
            }
            -4 => self.size_field.set(1 - self.size_field.get()),
            _ => {
                if let Some(c) = char::from_u32(code as u32) {
                    if c.is_ascii_digit() {
                        let mut b = if self.size_field.get() == 0 {
                            self.size_w.borrow_mut()
                        } else {
                            self.size_h.borrow_mut()
                        };
                        if b.len() < 5 {
                            b.push(c);
                        }
                    }
                }
            }
        }
        self.last.set(std::time::Instant::now());
        self.sync_size_edit();
        self.msw.window().request_redraw();
    }

    /// 按左上角为锚点改选区尺寸（macOS applySizeEditor 同款），参数是设备像素
    pub(super) fn apply_size(&self, dw: f32, dh: f32) {
        let Some((sx, sy, _, _)) = self.sel.get() else {
            return;
        };
        if dw <= 0.0 || dh <= 0.0 {
            return;
        }
        let scale = ui_scale();
        let (sw_pt, sh_pt) = screen_size();
        let w = (dw / scale)
            .round()
            .min(sw_pt as f32 - sx)
            .max(8.0);
        let h = (dh / scale)
            .round()
            .min(sh_pt as f32 - sy)
            .max(8.0);
        self.apply_sel(sx, sy, sx + w, sy + h);
        self.last.set(std::time::Instant::now());
    }

    /// 点击落在工具条 / 颜色板上：交给 Slint 的按钮处理，绝不能当成「新建/拖动选区」
    pub(super) fn in_bar(&self, x: f32, y: f32) -> bool {
        let inside = |r: (f32, f32, f32, f32)| {
            x >= r.0 - 2.0 && x <= r.0 + r.2 + 2.0 && y >= r.1 - 2.0 && y <= r.1 + r.3 + 2.0
        };
        if self.info_rect().map(inside).unwrap_or(false) {
            return true;
        }
        if self.size_edit.get() && self.se_rect().map(inside).unwrap_or(false) {
            return true;
        }
        if self.bar_rect().map(inside).unwrap_or(false) {
            return true;
        }
        if self.sb_rect().map(inside).unwrap_or(false) {
            return true;
        }
        if self.pal_open.get() {
            let (px, py) = self.palette_pos();
            if inside((px, py, 190.0, self.palette_h())) {
                return true;
            }
        }
        if self.custom_open.get() {
            let (cx, cy) = self.custom_pos();
            if inside((cx, cy, 216.0, 192.0)) {
                return true;
            }
        }
        false
    }

    /// 鼠标下是哪个工具按钮？（逻辑 px）返回文案 + 按钮矩形（macOS updateTip 同款）
    pub(super) fn tip_at(&self, x: f32, y: f32) -> Option<(&'static str, (f32, f32, f32, f32))> {
        let hit = |r: (f32, f32, f32, f32)| {
            x >= r.0 - 2.0 && x <= r.0 + r.2 + 2.0 && y >= r.1 - 2.0 && y <= r.1 + r.3 + 2.0
        };
        // 弹层挡住的区域不要再透出下面的工具提示
        if self.pal_open.get() {
            let (px, py) = self.palette_pos();
            if hit((px, py, 190.0, self.palette_h())) {
                return None;
            }
        }
        if self.custom_open.get() {
            let (cx, cy) = self.custom_pos();
            if hit((cx, cy, 216.0, 192.0)) {
                return None;
            }
        }
        // 一级条：5 个工具 + 5 个动作
        if let Some((bx, by, _, _)) = self.bar_rect() {
            const TOOLS: [&str; 5] = ["形状", "箭头", "画笔", "文字", "马赛克"];
            for (i, name) in TOOLS.iter().enumerate() {
                let r = (bx + 7.0 + i as f32 * 34.0, by + 4.0, 28.0, 28.0);
                if hit(r) {
                    return Some((name, r));
                }
            }
            const ACTIONS: [&str; 5] = ["撤销", "提取文字", "取消 Esc", "保存到文件夹", "完成 ⏎"];
            for (i, name) in ACTIONS.iter().enumerate() {
                let r = (bx + 185.0 + i as f32 * 34.0, by + 4.0, 28.0, 28.0);
                if hit(r) {
                    return Some((name, r));
                }
            }
        }
        // 二级条：按当前工具各自的按钮/滑杆
        let Some((sx, sy, sw, _)) = self.sb_rect() else {
            return None;
        };
        let tool = self.tool.get();
        let mut items: Vec<(&'static str, (f32, f32, f32, f32))> = Vec::new();
        match tool {
            0 => {
                items.push(("矩形", (sx + 7.0, sy + 4.0, 26.0, 26.0)));
                items.push(("圆形", (sx + 39.0, sy + 4.0, 26.0, 26.0)));
                items.push(("画线", (sx + 71.0, sy + 4.0, 26.0, 26.0)));
                items.push(("外框", (sx + 110.0, sy + 4.0, 28.0, 26.0)));
                items.push(("粗细", (sx + 144.0, sy + 7.0, 76.0, 20.0)));
                items.push(("填充", (sx + 258.0, sy + 4.0, 28.0, 26.0)));
            }
            1 | 2 => {
                items.push(("粗细", (sx + 7.0, sy + 7.0, 76.0, 20.0)));
            }
            3 => {
                items.push(("字色", (sx + 7.0, sy + 3.0, 28.0, 28.0)));
                items.push(("填充", (sx + 41.0, sy + 3.0, 28.0, 28.0)));
                items.push(("字号", (sx + 75.0, sy + 7.0, 76.0, 20.0)));
            }
            4 => {
                items.push(("马赛克", (sx + 7.0, sy + 5.0, 48.0, 24.0)));
                items.push(("模糊", (sx + 57.0, sy + 5.0, 48.0, 24.0)));
                items.push(("涂抹", (sx + 112.0, sy + 5.0, 48.0, 24.0)));
                items.push(("框选", (sx + 162.0, sy + 5.0, 48.0, 24.0)));
                let name = if self.mosaic_blur.get() {
                    "模糊半径"
                } else {
                    "像素大小"
                };
                items.push((name, (sx + 218.0, sy + 7.0, 76.0, 20.0)));
            }
            _ => {}
        }
        if tool != 3 && tool != 4 {
            items.push(("颜色", (sx + sw - 51.0, sy + 5.0, 24.0, 24.0)));
            items.push(("更多颜色", (sx + sw - 25.0, sy + 3.0, 21.0, 28.0)));
        }
        for (name, r) in items {
            if hit(r) {
                return Some((name, r));
            }
        }
        None
    }

    /// 推悬浮提示给 Slint。相同文案不重复写，避免鼠标移动时每帧重绘。
    pub(super) fn set_tip(&self, tip: Option<(&'static str, (f32, f32, f32, f32))>) {
        let cur = self.tip_cur.borrow().clone();
        match tip {
            Some((text, (ax, ay, aw, ah))) => {
                if cur == text {
                    return;
                }
                let scale = ui_scale();
                let (sw_pt, _) = screen_size();
                let w = text_width(11.0 * scale, text) / scale + 14.0;
                let h = text_line_height(11.0 * scale) / scale + 8.0;
                // 贴在按钮上方；上方放不下就落到下方（macOS drawTip 同款）
                let x = (ax + aw * 0.5 - w * 0.5).clamp(4.0, (sw_pt as f32 - w - 4.0).max(4.0));
                let mut y = ay - h - 10.0;
                if y < 4.0 {
                    y = ay + ah + 10.0;
                }
                self.comp.set_tip_text(text.into());
                self.comp.set_tip_x(x);
                self.comp.set_tip_y(y);
                self.comp.set_tip_w(w);
                self.comp.set_tip_h(h);
                self.comp.set_tip_on(true);
                *self.tip_cur.borrow_mut() = text.to_string();
                self.msw.window().request_redraw();
            }
            None => {
                if !cur.is_empty() {
                    *self.tip_cur.borrow_mut() = String::new();
                    self.comp.set_tip_on(false);
                    self.msw.window().request_redraw();
                }
            }
        }
    }

    /// 每次指针移动（不按键也算）时更新悬浮提示
    pub(super) fn hover(&self, x: f32, y: f32) {
        // 拖动选区 / 画注释 / 编辑文字 / 改尺寸时不要冒提示
        if !self.visible.get()
            || self.ocr_on.get()
            || self.text_editing.get()
            || self.size_edit.get()
            || self.radius_drag.get()
            || self.mode.get() != 0
            || self.draft.borrow().is_some()
            || self.ann_drag.borrow().is_some()
        {
            self.set_tip(None);
            return;
        }
        self.set_tip(self.tip_at(x, y));
    }

    pub(super) fn pointer_down(&self, x: f32, y: f32) {
        self.set_tip(None);
        self.last.set(std::time::Instant::now());
        // 双击判定：350ms 内、同一处（6 逻辑 px）按第二下。Slint 的指针事件
        // 不带 clickCount，只能自己记（macOS event.clickCount 同款用途）。
        let now = std::time::Instant::now();
        let (lt, lx, ly) = self.last_click.get();
        let dbl = now.duration_since(lt) < std::time::Duration::from_millis(350)
            && (x - lx).abs() < 6.0
            && (y - ly).abs() < 6.0;
        self.last_click.set((now, x, y));
        // 取字面板期间：选区/工具条都已收起，只让面板自己的按钮响应
        if self.ocr_on.get() {
            return;
        }
        // 文字编辑中点到别处：这一下只用来「落地」（macOS mouseDown 同款），
        // 不再当落笔，否则会一边编辑一边画。
        if self.text_editing.get() {
            // 点别处 = 落字并继续处理这一下（候选窗的点击由它自己处理）
            self.text_finish(true);
            return;
        }
        // 尺寸编辑浮条优先：点外面只收起输入条（macOS 同款，不落笔）
        if self.size_edit.get() {
            if let Some((ex, ey, ew, eh)) = self.se_rect() {
                if x >= ex && x <= ex + ew && y >= ey && y <= ey + eh {
                    if x >= ex + 194.0 && x <= ex + 238.0 && y >= ey + 6.0 && y <= ey + 28.0 {
                        self.size_edit_apply();
                    } else if x >= ex + 30.0 && x < ex + 80.0 {
                        self.size_field.set(0);
                        self.sync_size_edit();
                    } else if x >= ex + 110.0 && x < ex + 160.0 {
                        self.size_field.set(1);
                        self.sync_size_edit();
                    }
                    return;
                }
            }
            self.size_edit_close();
            return;
        }
        // 自定义取色 > 颜色板：点外面只关闭弹层，不落笔（对齐 macOS）
        if self.custom_open.get() {
            let (cx, cy) = self.custom_pos();
            let inside = x >= cx - 2.0 && x <= cx + 218.0 && y >= cy - 2.0 && y <= cy + 194.0;
            if !inside {
                self.custom_open.set(false);
                self.sync_sb();
            }
            return;
        }
        if self.pal_open.get() {
            let (px, py) = self.palette_pos();
            let inside =
                x >= px - 2.0 && x <= px + 192.0 && y >= py - 2.0 && y <= py + self.palette_h() + 2.0;
            if !inside {
                self.pal_open.set(false);
                self.sync_sb();
            }
            return;
        }
        // 左上信息条：拖圆角滑杆 / 点「宽 × 高」改尺寸
        if let Some((bx, by, bw, bh)) = self.info_rect() {
            if x >= bx - 2.0 && x <= bx + bw + 2.0 && y >= by - 2.0 && y <= by + bh + 2.0 {
                if let Some((sx_, sy_, sw_, sh_)) = self.info_slider_rect() {
                    if x >= sx_ - 2.0
                        && x <= sx_ + sw_ + 2.0
                        && y >= sy_ - 4.0
                        && y <= sy_ + sh_ + 4.0
                    {
                        self.radius_drag.set(true);
                        self.apply_radius(x);
                        return;
                    }
                }
                // 左侧 108px 是「宽 × 高」文字区
                if x <= bx + 108.0 {
                    self.size_edit_begin();
                }
                return;
            }
        }
        if self.in_bar(x, y) {
            return;
        }
        // 点中已有注释：选中并可拖动（对齐 macOS）。画笔 / 马赛克涂抹是连续落笔，
        // 不参与选中，否则在已有图形上就画不下去。文字双击进二次编辑，
        // 所以这一步必须排在「文字工具新建」之前（macOS mouseDown 同序）。
        let tool_now = self.tool.get();
        let freehand = tool_now == 2 || (tool_now == 4 && self.mosaic_brush.get());
        if !freehand {
            if let Some(hit) = self.ann_hit(x, y) {
                if dbl {
                    if let SelItem::Text(i) = hit {
                        if self.text_edit_begin(i) {
                            return;
                        }
                    }
                }
                self.ann_sel_begin(hit, x, y);
                return;
            }
            // 点空白：取消选中，继续走落笔 / 新建选区
            if self.sel_ann.get().is_some() {
                self.ann_deselect();
            }
        }
        // 文字工具：就地进入编辑（macOS 同款：在点击处出现插入符，直接打字，
        // 回车落字、Esc 放弃）。键盘由 1×1 键盘捕获窗接管，不弹任何外部窗口。
        if self.tool.get() == 3 {
            if let Some((sx, sy, sw, sh)) = self.sel.get() {
                if x > sx && x < sx + sw && y > sy && y < sy + sh {
                    self.text_begin(x, y);
                    return;
                }
            }
        }
        // 选了注释工具：在选区内落笔
        if self.tool.get() >= 0 {
            if let Some((sx, sy, sw, sh)) = self.sel.get() {
                if x > sx && x < sx + sw && y > sy && y < sy + sh {
                    let scale = ui_scale();
                    let p = (x * scale, y * scale);
                    let tool = self.tool.get();
                    // 马赛克画笔宽度按粗细的两倍，其它工具直接用线宽
                    let width = if tool == 4 {
                        self.line_w.get() * 2.0 * scale
                    } else {
                        self.line_w.get() * scale
                    };
                    *self.draft.borrow_mut() = Some(ShotAnn {
                        tool,
                        pts: vec![p, p],
                        color: self.color.get(),
                        width,
                        shape: self.shape_kind.get(),
                        filled: self.shape_filled.get(),
                        block: (self.block.get() as f32 * scale).round() as i32,
                        brush_mode: self.mosaic_brush.get(),
                        blur: self.mosaic_blur.get(),
                    });
                    self.repaint();
                    return;
                }
            }
        }
        self.press.set((x, y));
        self.mode.set(0);
        if let Some((sx, sy, sw, sh)) = self.sel.get() {
            self.origin.set((sx, sy, sw, sh));
            // 8 个把手：四角 + 四边中点，命中半径 10 逻辑 px
            let pts = [
                (sx, sy),
                (sx + sw * 0.5, sy),
                (sx + sw, sy),
                (sx, sy + sh * 0.5),
                (sx + sw, sy + sh * 0.5),
                (sx, sy + sh),
                (sx + sw * 0.5, sy + sh),
                (sx + sw, sy + sh),
            ];
            for (i, (px, py)) in pts.iter().enumerate() {
                if (x - px).abs() <= 10.0 && (y - py).abs() <= 10.0 {
                    self.mode.set(2 + i as u8);
                    return;
                }
            }
            if x > sx && x < sx + sw && y > sy && y < sy + sh {
                self.mode.set(1); // 选区内拖动 = 移动
                return;
            }
        }
        // 点选区外：先什么都别动（清空会让选区闪一下），等真的拖过阈值再开始新选区
        self.sel_before.set(self.sel.get());
        self.new_drag.set(true);
        self.drag_start.set(Some((x, y)));
    }

    pub(super) fn pointer_move(&self, x: f32, y: f32) {
        self.last.set(std::time::Instant::now());
        if self.ocr_on.get() {
            return;
        }
        if self.radius_drag.get() {
            self.apply_radius(x);
            return;
        }
        // 正在拖动注释：只更新它的点集
        if self.ann_drag.borrow().is_some() {
            self.ann_drag_to(x, y);
            return;
        }
        // 正在落笔：更新草稿并重绘
        if self.draft.borrow().is_some() {
            let mut d = self.draft.borrow_mut().take().unwrap();
            let scale = ui_scale();
            let p = (x * scale, y * scale);
            let rect_mode = d.tool == 0 || d.tool == 1 || (d.tool == 4 && !d.brush_mode);
            if rect_mode {
                if d.pts.len() > 1 {
                    d.pts[1] = p;
                } else {
                    d.pts.push(p);
                }
            } else {
                d.pts.push(p);
            }
            let throttle = self.draft_t.get().elapsed() < std::time::Duration::from_millis(33);
            *self.draft.borrow_mut() = Some(d);
            if !throttle {
                self.repaint();
            }
            return;
        }
        match self.mode.get() {
            1 => {
                let (px, py) = self.press.get();
                let (sx, sy, sw, sh) = self.origin.get();
                let (sw_pt, sh_pt) = screen_size();
                let nx = (sx + x - px).clamp(0.0, (sw_pt as f32 - sw).max(0.0));
                let ny = (sy + y - py).clamp(0.0, (sh_pt as f32 - sh).max(0.0));
                self.apply_sel(nx, ny, nx + sw, ny + sh);
            }
            m if m >= 2 => {
                let (sx, sy, sw, sh) = self.origin.get();
                let (mut l, mut t, mut r, mut b) = (sx, sy, sx + sw, sy + sh);
                match (m - 2) as usize {
                    0 => {
                        l = x;
                        t = y;
                    }
                    1 => t = y,
                    2 => {
                        r = x;
                        t = y;
                    }
                    3 => l = x,
                    4 => r = x,
                    5 => {
                        l = x;
                        b = y;
                    }
                    6 => b = y,
                    7 => {
                        r = x;
                        b = y;
                    }
                    _ => {}
                }
                self.apply_sel(l, t, r, b);
            }
            _ => {
                if let Some((sx, sy)) = self.drag_start.get() {
                    if self.new_drag.get() {
                        if (x - sx).abs() < 3.0 && (y - sy).abs() < 3.0 {
                            return;
                        }
                        // 真的开始拖了，这时候才丢掉旧选区
                        self.new_drag.set(false);
                        self.sel.set(None);
                        self.comp.set_has_sel(false);
                    }
                    self.apply_sel(sx, sy, x, y);
                }
            }
        }
    }

    pub(super) fn pointer_up(&self, x: f32, y: f32) {
        self.radius_drag.set(false);
        self.ann_drag_end();
        if self.ocr_on.get() {
            return;
        }
        // 只是点了一下（没拖动）：保留原选区
        if self.new_drag.get() {
            self.new_drag.set(false);
            self.drag_start.set(None);
            self.mode.set(0);
            self.sel_before.set(None);
            return;
        }
        if self.draft.borrow().is_some() {
            let mut d = self.draft.borrow_mut().take().unwrap();
            if d.pts.len() == 1 {
                d.pts.push(d.pts[0]);
            }
            self.push_undo();
            self.anns.borrow_mut().push(d);
            self.repaint();
            return;
        }
        self.pointer_move(x, y);
        self.drag_start.set(None);
        self.mode.set(0);
        let tiny = match self.sel.get() {
            Some((_, _, w, h)) => w < 4.0 || h < 4.0,
            None => true,
        };
        if tiny {
            // 只是点了一下（没拖动）：还原之前的选区，别让选区凭空消失
            match self.sel_before.take() {
                Some((sx, sy, sw, sh)) => self.apply_sel(sx, sy, sx + sw, sy + sh),
                None => {
                    self.sel.set(None);
                    self.comp.set_has_sel(false);
                }
            }
        } else {
            self.sel_before.set(None);
        }
    }

    /// 裁剪选区 → 编码 PNG → 临时文件路径（外壳负责落到桌面/剪贴板）
    /// 选区 → (PNG 字节, RGBA 像素, 宽, 高)：确认保存与取字共用
    pub(super) fn render_selection(&self) -> Option<(Vec<u8>, Vec<u8>, u32, u32)> {
        let (x, y, w, h) = self.sel.get()?;
        let scale = ui_scale();
        let iw = self.iw.get();
        let ih = self.ih.get();
        let x0 = ((x * scale).round() as i32).clamp(0, iw as i32) as u32;
        let y0 = ((y * scale).round() as i32).clamp(0, ih as i32) as u32;
        let cw = ((w * scale).round() as i32).clamp(0, iw as i32 - x0 as i32) as u32;
        let ch = ((h * scale).round() as i32).clamp(0, ih as i32 - y0 as i32) as u32;
        if cw == 0 || ch == 0 {
            return None;
        }
        // 有注释时从合成图裁剪，否则用底图
        let rgba = {
            let work = self.work.borrow();
            if work.len() == (iw * ih * 4) as usize {
                work.clone()
            } else {
                self.rgba.borrow().clone()
            }
        };
        let mut out = Vec::with_capacity((cw * ch * 4) as usize);
        for row in 0..ch {
            let start = (((y0 + row) * iw + x0) * 4) as usize;
            out.extend_from_slice(&rgba[start..start + (cw * 4) as usize]);
        }
        // 圆角：把四个角擦成透明（macOS composite 同款）
        let corner = self.corner.get();
        if corner > 0 {
            apply_round_alpha(&mut out, cw, ch, corner as f32 * scale);
        }
        let mut png = Vec::new();
        {
            let mut enc = png::Encoder::new(std::io::Cursor::new(&mut png), cw, ch);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().ok()?;
            writer.write_image_data(&out).ok()?;
        }
        Some((png, out, cw, ch))
    }

    /// 取字面板几何（逻辑 px）：面板 / 预览图 / 文字区
    pub(super) fn ocr_geom(&self) -> (f32, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32) {
        let (sw, sh) = screen_size();
        let (sw, sh) = (sw as f32, sh as f32);
        let pad = 12.0f32;
        let toolbar = 34.0f32;
        let gap = 8.0f32;
        let prev_w = (sw * 0.46).clamp(520.0, 960.0).round();
        let prev_h = (sh * 0.56).clamp(340.0, 640.0).round();
        let text_w = (prev_w / 3.0).round();
        let title_h = 28.0f32;
        let pw = pad * 2.0 + prev_w + pad * 0.5 + text_w;
        let ph = title_h + pad * 2.0 + toolbar + gap + prev_h;
        let px = ((sw - pw) * 0.5).round();
        let py = ((sh - ph) * 0.5).round();
        // 预览图等比缩放到预览框内并居中（macOS fitRect 同款）
        let (iw, ih) = (self.ocr_w.get().max(1) as f32, self.ocr_h.get().max(1) as f32);
        let s = (prev_w / iw).min(prev_h / ih);
        let dw = (iw * s).max(1.0).round();
        let dh = (ih * s).max(1.0).round();
        // 预览图与文字区是面板内部元素，坐标相对面板（不是屏幕）
        let ix = pad + ((prev_w - dw) * 0.5).round();
        let iy = title_h + pad + ((prev_h - dh) * 0.5).round();
        let tx = pad + prev_w + pad * 0.5;
        (
            px,
            py,
            pw,
            ph,
            ix,
            iy,
            dw,
            dh,
            tx + 6.0,
            title_h + pad + 6.0,
            text_w - 12.0,
            toolbar + gap + prev_h - 12.0,
        )
    }

    pub(super) fn sync_ocr(&self) {
        let (_px, _py, pw, ph, ix, iy, iw, ih, tx, ty, tw, th) = self.ocr_geom();
        // 面板就是整个窗口（窗口已被移到面板位置），内部坐标从 (0,0) 起
        self.comp.set_ocr_x(0.0);
        self.comp.set_ocr_y(0.0);
        self.comp.set_ocr_w(pw);
        self.comp.set_ocr_h(ph);
        self.comp.set_ocr_img_x(ix);
        self.comp.set_ocr_img_y(iy);
        self.comp.set_ocr_img_w(iw);
        self.comp.set_ocr_img_h(ih);
        self.comp.set_ocr_text_x(tx);
        self.comp.set_ocr_text_y(ty);
        self.comp.set_ocr_text_w(tw);
        self.comp.set_ocr_text_h(th);
    }

    /// 取字：选区合成成图（所见即所得）→ 关掉选区工具条 → 开面板并请求识别
    pub(super) fn ocr_begin(&self, backend: &mut Box<dyn UiBackend>) {
        let Some((png, rgba, w, h)) = self.render_selection() else {
            ui_log("ocr: 选区无效");
            return;
        };
        ui_log(&format!("ocr: 开始 {}x{}", w, h));
        *self.ocr_png.borrow_mut() = png;
        *self.ocr_text.borrow_mut() = String::new();
        self.ocr_w.set(w);
        self.ocr_h.set(h);
        let mut pb = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
        pb.make_mut_bytes().copy_from_slice(&rgba);
        self.comp.set_ocr_img(slint::Image::from_rgba8(pb));
        self.comp.set_ocr_text("".into());
        self.comp.set_ocr_status("识别中…".into());
        self.comp.set_ocr_status_on(true);
        self.comp.set_ocr_copy_on(false);
        self.ocr_waiting.set(true);
        self.comp.set_ocr_waiting(true);
        self.comp.set_ocr_spin(0.0);
        self.ocr_on.set(true);
        self.comp.set_ocr_on(true);
        // 选区框 / 工具条 / 信息条都收起来
        self.comp.set_has_sel(false);
        self.size_edit_close();
        // 覆盖窗缩成面板大小并挪到屏幕中央：背后露出桌面（对齐 macOS 的独立面板）
        let (px, py, pw, ph, _, _, _, _, _, _, _, _) = self.ocr_geom();
        self.panel_w.set(pw);
        self.panel_h.set(ph);
        self.comp.set_screen_w(pw);
        self.comp.set_screen_h(ph);
        self.msw
            .window()
            .set_size(slint::LogicalSize::new(pw, ph));
        let scale = ui_scale();
        backend.configure(
            Self::WIN,
            (px * scale).round() as i32,
            (py * scale).round() as i32,
            (pw * scale).round() as u32,
            (ph * scale).round() as u32,
        );
        self.sync_ocr();
        self.ocr_request();
        self.msw.window().request_redraw();
    }

    pub(super) fn ocr_request(&self) {
        let png = self.ocr_png.borrow().clone();
        if png.is_empty() {
            return;
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("heng-ocr-{ts}.png"));
        if std::fs::write(&path, &png).is_err() {
            return;
        }
        crate::capi::fire_ocr_request(&path.to_string_lossy());
    }

    /// 识别结果回填（json = 引擎的 {width,height,lines[]}；err = 失败原因）
    pub(super) fn ocr_finish(&self, json: Option<String>, err: Option<String>) {
        if !self.ocr_on.get() {
            return;
        }
        self.ocr_waiting.set(false);
        self.comp.set_ocr_waiting(false);
        let mut text = String::new();
        let mut status = String::new();
        let mut err_msg = String::new();
        if let Some(e) = err {
            err_msg = e.clone();
            status = e;
        } else if let Some(j) = json {
            text = ocr_json_text(&j);
            if text.is_empty() {
                status = "未识别到文字".into();
            }
        } else {
            status = "未识别到文字".into();
        }
        ui_log(&format!(
            "ocr: 结果 {} 字 err={}",
            text.chars().count(),
            if err_msg.is_empty() { "-" } else { err_msg.as_str() }
        ));
        *self.ocr_text.borrow_mut() = text.clone();
        self.comp.set_ocr_text(text.clone().into());
        self.comp.set_ocr_status(status.clone().into());
        self.comp.set_ocr_status_on(!status.is_empty());
        self.comp
            .set_ocr_copy_on(status.is_empty() && !text.is_empty());
        self.msw.window().request_redraw();
    }

    pub(super) fn ocr_button(&self, i: i32) {
        match i {
            0 => {
                let t = self.ocr_text.borrow().clone();
                if !t.is_empty() {
                    crate::capi::fire_copy_text(&t);
                }
            }
            1 => {
                let png = self.ocr_png.borrow().clone();
                if png.is_empty() {
                    return;
                }
                let home = std::env::var("HOME").unwrap_or_default();
                let mut dir = format!("{home}/桌面");
                if !std::path::Path::new(&dir).exists() {
                    dir = format!("{home}/Desktop");
                }
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let name = format!("衡取字-{ts}.png");
                let dst = std::path::Path::new(&dir).join(name);
                match std::fs::write(&dst, &png) {
                    Ok(()) => ui_log(&format!("ocr: 已保存 {}", dst.display())),
                    Err(e) => ui_log(&format!("ocr: 保存失败 {e}")),
                }
            }
            2 => {
                *self.ocr_text.borrow_mut() = String::new();
                self.comp.set_ocr_text("".into());
                self.comp.set_ocr_status("识别中…".into());
                self.comp.set_ocr_status_on(true);
                self.comp.set_ocr_copy_on(false);
                self.ocr_waiting.set(true);
                self.comp.set_ocr_waiting(true);
                self.comp.set_ocr_spin(0.0);
                self.ocr_request();
                self.msw.window().request_redraw();
            }
            _ => {
                let _ = send_cmd(UiCmd::ShotCancel);
            }
        }
    }

    pub(super) fn confirm(&self) -> Option<String> {
        let (png, _, cw, ch) = self.render_selection()?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("heng-shot-{ts}.png"));
        std::fs::write(&path, &png).ok()?;
        ui_log(&format!("shot: 已裁剪 {}x{} -> {}", cw, ch, path.display()));
        Some(path.to_string_lossy().into_owned())
    }
}

