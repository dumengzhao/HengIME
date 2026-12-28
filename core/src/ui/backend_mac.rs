//! macOS NSPanel 贴帧后端（回调到 Squirrel 主线程）。

use crate::LockExt;
use super::{ui_scale, Argb, UiBackend};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::LogicalPosition;
use std::sync::Mutex;

/// 窗口操作类型。
pub const OP_CONFIGURE: u8 = 0; // 左上原点几何
pub const OP_SHOW: u8 = 1;
pub const OP_HIDE: u8 = 2;
pub const OP_BLIT: u8 = 3; // BGRA 帧
/// 查询：外壳回填主屏尺寸。要求回调同步返回（不能异步）。
pub const OP_QUERY_SCREEN: u8 = 5;
/// 查询：要求外壳回填主屏 backingScaleFactor（存进 buf 的第0 个 f32）。
pub const OP_QUERY_SCALE: u8 = 6;

/// 外壳缓存的屏幕信息，由 UI 线程查询时同步读取。
/// 外壳在主线程首次回调时填好，之后就不再问 —— 避免每次布局都同步往返。
static SCREEN: Mutex<Option<(i32, i32, f32)>> = Mutex::new(None);

/// 所在显示器的工作区上下边界（设备 px，**左上原点**，与 core 三端统一坐标系一致）。
/// 由外壳从 NSScreen.visibleFrame 换算后经 heng_set_work_area 上报。
///
/// 为什么单独存而不是用 SCREEN 的height 代替：visibleFrame 排除了
/// Dock 与菜单栏，而屏幕整高包含它们。光标贴底时用整高判定会以为
/// 「下方还有空间」，实际面板会被 Dock 盖住/溢出屏幕。
static WORK_AREA: Mutex<Option<(i32, i32)>> = Mutex::new(None);

/// 外壳调用：上报工作区上下边界（设备 px，左上原点）。主线程可随时调
/// （显示器插拔 / Dock 显隐 / 菜单栏高度变化时重新上报）。
pub fn set_work_area(top: i32, bottom: i32) {
    *WORK_AREA.lock_unpoisoned() = Some((top, bottom));
}

/// 工作区上下边界；未上报时 None（此时不翻转，维持向下展开）。
pub fn work_area() -> Option<(i32, i32)> {
    *WORK_AREA.lock_unpoisoned()
}

/// 「字母区内嵌到宿主输入区」开关（inline_preedit）。
/// 由外壳经 heng_set_inline_preedit 推送，是 macOS 上该开关的唯一真相源。
///
/// 为什么 core 不能自己读 weasel.custom.yaml：那是 Windows weasel 端的
/// 补丁文件，macOS 上不存在 -> get_path 恒 None -> fallback false ->
/// core 永远认为「内嵌关」，预览窗条内照显字母；而外壳读 squirrel.yaml
/// 把字母插进宿主区 -> 同一份字母渲染两遍。推送后 core 与外壳同源。
static INLINE_PREEDIT: Mutex<Option<bool>> = Mutex::new(None);

/// 外壳调用：上报 inline_preedit 开关状态（每次会话刷新时推）。
pub fn set_inline_preedit(on: bool) {
    *INLINE_PREEDIT.lock_unpoisoned() = Some(on);
}

/// 开关状态；未推送时 None（回退到 weasel.custom.yaml 读法）。
pub fn inline_preedit() -> Option<bool> {
    *INLINE_PREEDIT.lock_unpoisoned()
}

/// 外壳调用：上报主屏尺寸与缩放（主线程，随时可调）。
pub fn set_screen_info(w: i32, h: i32, scale: f32) {
    *SCREEN.lock_unpoisoned() = Some((w, h, scale));
}

/// 屏幕尺寸（设备像素）。与 Win 的 GetSystemMetrics(SM_CYSCREEN) 同义：取主屏。
pub fn screen_size() -> Option<(i32, i32)> {
    SCREEN.lock_unpoisoned().map(|(w, h, _)| (w, h))
}

/// 主屏缩放因子（96dpi = 1.0 基准；Retina 返回 2.0）。
/// 名字带 reported_ 前缀：与本模块 `use super::ui_scale` 引入的全局函数
/// 同名会撞（E0255），语义也不同—— 这个返回 Option（未上报时为None）。
pub fn reported_scale() -> Option<f32> {
    SCREEN.lock_unpoisoned().map(|(_, _, s)| s)
}

/// 外壳注册的窗口回调。调用发生在 core 的 UI 线程，
/// **实现方必须切回主线程再碰 AppKit**（外壳侧用 DispatchQueue.main.async）。
pub type WindowCb = extern "C" fn(
    ctx: *mut core::ffi::c_void,
    win: u8,
    op: u8,
    // OP_CONFIGURE: [x, y, w, h]；OP_BLIT: 预乘 BGRA 帧
    buf: *const core::ffi::c_void,
    buf_len: usize,
    logical_w: u32,
    logical_h: u32,
);

/// ctx 存成 usize 而非裸指针：`*mut c_void` 不满足 `Send`，
/// 而这个 static 必须能被 UI 线程访问。语义与 `SERVICE_HANDLER` 一致。
static WINDOW_CB: Mutex<Option<(WindowCb, usize)>> = Mutex::new(None);

/// 外壳上报的指针事件（**逻辑像素**坐标，DPI 换算 core 侧统一做）。
#[derive(Clone, Copy)]
enum RawEvent {
    Moved(f32, f32),
    Pressed(f32, f32),
    Released(f32, f32),
    Wheel(f32, f32, f32, f32),
    Exited,
    CloseRequested,
}

static PTR_QUEUE: Mutex<Vec<(u8, RawEvent)>> = Mutex::new(Vec::new());

/// 上报指针事件类型，供 capi 传参。
pub const PTR_MOVE: u8 = 0;
pub const PTR_DOWN: u8 = 1;
pub const PTR_UP: u8 = 2;
pub const PTR_WHEEL: u8 = 3;
pub const PTR_EXIT: u8 = 4;
pub const PTR_CLOSE: u8 = 5;

pub fn set_window_handler(cb: Option<WindowCb>, ctx: *mut core::ffi::c_void) {
    *WINDOW_CB.lock_unpoisoned() = cb.map(|f| (f, ctx as usize));
}

/// 外壳在主线程收到鼠标后调用，入队等 UI 线程排空。
pub fn push_pointer(win: u8, kind: u8, x: f32, y: f32, dx: f32, dy: f32) {
    let ev = match kind {
        PTR_MOVE => RawEvent::Moved(x, y),
        PTR_DOWN => RawEvent::Pressed(x, y),
        PTR_UP => RawEvent::Released(x, y),
        PTR_WHEEL => RawEvent::Wheel(x, y, dx, dy),
        PTR_EXIT => RawEvent::Exited,
        PTR_CLOSE => RawEvent::CloseRequested,
        _ => return,
    };
    PTR_QUEUE.lock_unpoisoned().push((win, ev));
    super::wake_ui();
}

pub struct MacWindow {
    /// 各窗口当前尺寸（拖动带 × 排除区计算用）。索引 0=候选 1=设置 2=字母区 3=工具窗
    widths: [u32; 6],
    /// 设置窗拖动中：(拖起时指针x, 指针y, 窗口x, 窗口y)，左上原点
    drag2: Option<(f32, f32, f32, f32)>,
    setting_x: f32,
    setting_y: f32,
    setting_h: u32,
}

impl MacWindow {
    pub fn new() -> Option<MacWindow> {
        Some(MacWindow {
            widths: [0; 6],
            drag2: None,
            setting_x: 0.0,
            setting_y: 0.0,
            setting_h: 0,
        })
    }

    fn with_cb<R>(&self, f: impl FnOnce(WindowCb, usize) -> R) -> Option<R> {
        let guard = WINDOW_CB.lock_unpoisoned();
        guard.map(|(cb, ctx)| f(cb, ctx))
    }
}

impl UiBackend for MacWindow {
    fn configure(&mut self, win: u8, x: i32, y: i32, w: u32, h: u32) {
        let idx = (win as usize).min(5);
        self.widths[idx] = w;
        if win == 1 {
            self.setting_x = x as f32;
            self.setting_y = y as f32;
            self.setting_h = h;
        }
        // 几何：4 个 i32 通过 buf 传。buf_len 统一是**字节数**（= 16），
        // 外壳侧直接 memmove，按字节判断长度，不要按元素个数。
        let geo: [i32; 4] = [x, y, w as i32, h as i32];
        self.with_cb(|cb, ctx| {
            cb(
                ctx as *mut core::ffi::c_void,
                win,
                OP_CONFIGURE,
                geo.as_ptr() as *const core::ffi::c_void,
                core::mem::size_of_val(&geo),
                0,
                0,
            )
        });
    }

    fn set_mapped(&mut self, win: u8, mapped: bool) {
        self.with_cb(|cb, ctx| {
            cb(
                ctx as *mut core::ffi::c_void,
                win,
                if mapped { OP_SHOW } else { OP_HIDE },
                core::ptr::null(),
                0,
                0,
                0,
            )
        });
        if !mapped && win == 1 {
            self.drag2 = None;
        }
    }

    fn begin_drag(&mut self, win: u8) {
        // 与 mac_backend 内部的顶栏拖动带同一套语义：外壳收到 op=4 后
        // 用屏幕坐标记基准点，后续 leftMouseDragged 直接移动窗口。
        self.with_cb(|cb, ctx| {
            cb(
                ctx as *mut core::ffi::c_void,
                win,
                4,
                core::ptr::null(),
                0,
                0,
                0,
            )
        });
    }

    fn blit(&mut self, win: u8, buf: &[Argb], w: u32, h: u32) {
        // Argb 是 #[repr(C)] 且字段序 b,g,r,a —— 内存就是预乘 BGRA，
        // 外壳可直接 memcpy 进 CGContext，零转换。
        // buf_len 同样是字节数：Argb 一个 4 字节，别传元素个数。
        let bytes = Argb::as_bgra_bytes(buf);
        self.with_cb(|cb, ctx| {
            cb(
                ctx as *mut core::ffi::c_void,
                win,
                OP_BLIT,
                bytes.as_ptr() as *const core::ffi::c_void,
                bytes.len(),
                w,
                h,
            )
        });
    }

    fn needs_event_polling(&self) -> bool {
        false
    }

    fn poll_events(&mut self, sink: &mut dyn FnMut(u8, WindowEvent)) {
        let queue = std::mem::take(&mut *PTR_QUEUE.lock_unpoisoned());
        for (win, ev) in queue {
            let tag = win.min(5);
            match ev {
                RawEvent::Moved(x, y) => sink(tag, WindowEvent::PointerMoved {
                    position: LogicalPosition::new(x, y),
                }),
                RawEvent::Pressed(x, y) => {
                    // 设置窗顶部拖动带：另两端分别是 X 的 grab_pointer 与
                    // Win 的 WM_NCHITTEST→HTCAPTION，这里手动判定后移动窗口。
                    if tag == 1 && self.drag2.is_none() && in_drag_band(x, y, self.widths[1])
                    {
                        self.drag2 = Some((x, y, self.setting_x, self.setting_y));
                        // 让外壳进入系统拖动窗口状态（与另两端语义一致）
                        self.with_cb(|cb, ctx| {
                            cb(ctx as *mut core::ffi::c_void, 1, 4, core::ptr::null(), 0, 0, 0)
                        });
                        continue;
                    }
                    // 工具窗顶栏拖动带（顶部 44 逻辑 px，右侧留出 ✕ 按钮）：
                    // 位移只能由外壳按**屏幕坐标**算 —— 窗口内的坐标会随窗口
                    // 一起移动，core 这边按局部坐标算出的位移恒为 0。
                    if (tag == 3 || tag == 4 || tag == 5) && {
                        let sc = ui_scale();
                        // 工具窗顶栏 44pt；软键盘标题栏只有 24pt + 内边距，取 30pt
                        let band = if tag == 5 { 30.0 } else { 44.0 };
                        y < (band * sc).round()
                            && x < self.widths[tag as usize] as f32 - (40.0 * sc).round()
                    } {
                        self.with_cb(|cb, ctx| {
                            cb(
                                ctx as *mut core::ffi::c_void,
                                tag,
                                4,
                                core::ptr::null(),
                                0,
                                0,
                                0,
                            )
                        });
                        continue;
                    }
                    sink(tag, WindowEvent::PointerPressed {
                        position: LogicalPosition::new(x, y),
                        button: PointerEventButton::Left,
                    });
                }
                RawEvent::Released(x, y) => {
                    if tag == 1 && self.drag2.is_some() {
                        self.drag2 = None;
                        continue;
                    }
                    sink(tag, WindowEvent::PointerReleased {
                        position: LogicalPosition::new(x, y),
                        button: PointerEventButton::Left,
                    });
                }
                RawEvent::Wheel(x, y, dx, dy) => sink(
                    tag,
                    WindowEvent::PointerScrolled {
                        position: LogicalPosition::new(x, y),
                        delta_x: dx,
                        delta_y: dy,
                    },
                ),
                RawEvent::Exited => sink(tag, WindowEvent::PointerExited),
                RawEvent::CloseRequested => sink(tag, WindowEvent::CloseRequested),
            }
        }
    }
}

/// 设置窗顶部拖动带判定。
/// 与 x11/win 完全一致：顶部 48 逻辑 px，排除左导航列与右侧 × 区。
///
/// 入参 px/py 是**设备像素**（外壳上报的原始量，与 configure/blit 同量级），
/// 阈值按 scale 换到同一量纲再比。`win_w` 来自 configure，也是设备像素。
fn in_drag_band(px: f32, py: f32, win_w: u32) -> bool {
    let sc = ui_scale();
    let top = (48.0 * sc).round() as f32;
    let nav_w = (148.0 * sc).round() as f32;
    let excl_x = win_w as f32 - (40.0 * sc).round() as f32;
    py < top && px > nav_w && px < excl_x
}
