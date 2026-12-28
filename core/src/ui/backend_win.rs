//! Windows 分层窗口后端（CreateDIBSection + UpdateLayeredWindow）。

use super::{Argb, UiBackend, BAR_HEIGHT, VKBD_WIN_H, VKBD_WIN_W};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::LogicalPosition;
use std::cell::RefCell;
use std::mem::size_of;
use windows_sys::Win32::Foundation::{
    GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EndPaint,
    GetDC, GetMonitorInfoW, InvalidateRect, MonitorFromWindow, ReleaseDC, ScreenToClient,
    SelectObject, AC_SRC_ALPHA, AC_SRC_OVER,
    BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, BI_RGB, SRCCOPY,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, SendInput, SetFocus, TME_LEAVE,
    TrackMouseEvent, VkKeyScanW, INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, TRACKMOUSEEVENT, VK_BACK, VK_CAPITAL, VK_CONTROL,
    VK_DELETE, VK_DOWN,
    VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_INSERT, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT,
    VK_NUMLOCK, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetForegroundWindow,
    GetWindowRect, HWND_TOPMOST, LoadIconW, SendMessageW,
    LoadCursorW, PeekMessageW, RegisterClassW, SetForegroundWindow, SetWindowPos, ShowWindow,
    TranslateMessage, UpdateLayeredWindow, HTCAPTION, HTCLIENT, HTTRANSPARENT, ICON_BIG,
    ICON_SMALL, IDC_ARROW, MSG, PM_REMOVE, WM_SETICON,
    SW_HIDE, SW_SHOW, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOZORDER,
    ULW_ALPHA, WM_CLOSE, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCHITTEST, WM_PAINT,
    WNDCLASSW, WHEEL_DELTA, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT,
    WS_POPUP,
};

thread_local! {
    /// WndProc 收集的指针事件，poll_events 时排空（WndProc 与主循环同线程）
    static EVENTS: RefCell<Vec<WindowEvent>> = RefCell::new(Vec::new());
    /// 设置窗口事件队列（独立 WndProc，避免与候选窗混淆）
    static EVENTS2: RefCell<Vec<WindowEvent>> = RefCell::new(Vec::new());
    /// 工具窗口事件队列（tools_wnd_proc → poll_events 标 tag 3）
    static EVENTS3: RefCell<Vec<WindowEvent>> = RefCell::new(Vec::new());
    /// 表情窗口事件队列（emoji_wnd_proc → poll_events 标 tag 4）
    static EVENTS4: RefCell<Vec<WindowEvent>> = RefCell::new(Vec::new());
    /// 软键盘窗口事件队列（vkbd_wnd_proc → poll_events 标 tag 5）
    static EVENTS5: RefCell<Vec<WindowEvent>> = RefCell::new(Vec::new());
    /// 设置窗口绘制状态：(hwnd, memdc, w, h)，WM_PAINT 时 BitBlt
    static SET_DC: RefCell<Option<(HWND, HDC, u32, u32)>> = const { RefCell::new(None) };
    /// 软键盘键的矩形（逻辑 px）：命中测试用，落在这里是因为 WndProc 是
    /// 自由函数，拿不到 VkbdState。
    static VKBD_HITS: RefCell<Vec<(f32, f32, f32, f32)>> = const { RefCell::new(Vec::new()) };
}

/// 更新软键盘键矩形（UI 线程每次 refresh 调一次）。
pub(super) fn set_vkbd_hit_rects(rects: Vec<(f32, f32, f32, f32)>) {
    VKBD_HITS.with(|q| *q.borrow_mut() = rects);
}

fn utf16z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// GetWindowBand：Win8 起窗口按 z 带分组，band 号大的整带压在号小的之上，
/// SetWindowPos 只在同一带内调整前后关系。user32 不导出该符号的头文件声明，
/// 运行时按名取；取不到（Win7 及更早）按「无带信息」处理。
type GetWindowBandFn = unsafe extern "system" fn(HWND, *mut u32) -> i32;
static BAND_FN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

unsafe fn window_band(hwnd: HWND) -> Option<u32> {
    use std::sync::atomic::Ordering;
    let mut addr = BAND_FN.load(Ordering::Relaxed);
    if addr == 0 {
        let lib = GetModuleHandleW(utf16z("user32.dll").as_ptr());
        addr = if lib.is_null() {
            usize::MAX
        } else {
            match GetProcAddress(lib, b"GetWindowBand\0".as_ptr()) {
                Some(f) => f as usize,
                None => usize::MAX,
            }
        };
        BAND_FN.store(addr, Ordering::Relaxed);
    }
    if addr == usize::MAX {
        return None;
    }
    let f: GetWindowBandFn = std::mem::transmute(addr);
    let mut band: u32 = 0;
    if f(hwnd, &mut band) != 0 {
        Some(band)
    } else {
        None
    }
}

/// 窗口所在显示器的工作区（设备像素，排除任务栏）。
unsafe fn work_rect(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    if hmon.is_null() {
        return None;
    }
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(hmon, &mut mi) == 0 {
        return None;
    }
    if mi.rcWork.right <= mi.rcWork.left || mi.rcWork.bottom <= mi.rcWork.top {
        return None;
    }
    Some((
        mi.rcWork.left,
        mi.rcWork.top,
        mi.rcWork.right,
        mi.rcWork.bottom,
    ))
}

/// 宿主浮层处在更高 z 带时把窗口挪出它的矩形。
///
/// 例：任务栏搜索框的 SearchApp.exe 在 ZBID_IMMERSIVE_SEARCH(13)，
/// 本进程窗口在 ZBID_DESKTOP(1)，跨带置顶无效（SetWindowPos 改不动带，
/// CreateWindowInBand 建 13 带返回 ACCESS_DENIED），候选窗落在面板矩形内
/// 就必然被盖住。此时只能改位置：优先横移到浮层侧边（保持与输入行同高，
/// 距离最近），两侧都放不下再往上下让，最后一律夹进显示器工作区。
unsafe fn avoid_higher_band(hwnd: HWND, w: i32, h: i32, x: i32, y: i32) -> (i32, i32) {
    const GAP: i32 = 4;
    let fg = GetForegroundWindow();
    if fg.is_null() || fg == hwnd {
        return (x, y);
    }
    let (fg_band, my_band) = match (window_band(fg), window_band(hwnd)) {
        (Some(a), Some(b)) => (a, b),
        _ => return (x, y),
    };
    // 2 带排在各 immersive 带之上（带号大小不等于前后关系），已经在 2 带
    // 就没有必要再躲宿主浮层。
    if my_band == ZBID_UIACCESS {
        return (x, y);
    }
    if fg_band <= my_band {
        return (x, y);
    }
    let mut r: RECT = std::mem::zeroed();
    if GetWindowRect(fg, &mut r) == 0 {
        return (x, y);
    }
    if x + w <= r.left || x >= r.right || y + h <= r.top || y >= r.bottom {
        return (x, y);
    }
    let (wl, wt, wr, wb) = match work_rect(hwnd) {
        Some(v) => v,
        None => return (x, y),
    };
    let clamp_y = |v: i32| v.clamp(wt, (wb - h).max(wt));
    // 先横移、保持与输入行同高：浮层贴边的那一侧空间通常更富余。
    let right = r.right + GAP;
    if right + w <= wr {
        return (right, clamp_y(y));
    }
    let left = r.left - GAP - w;
    if left >= wl {
        return (left, clamp_y(y));
    }
    // 两侧都放不下，再往上下让。
    let up = r.top - GAP - h;
    if up >= wt {
        return (x.clamp(wl, (wr - w).max(wl)), up);
    }
    let down = r.bottom + GAP;
    if down + h <= wb {
        return (x.clamp(wl, (wr - w).max(wl)), down);
    }
    (x, clamp_y(y))
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // 客户区坐标在 lparam 低/高 16 位（有符号）
    let (x, y) = (
        (lparam & 0xffff) as u16 as i16 as f32,
        ((lparam >> 16) & 0xffff) as u16 as i16 as f32,
    );
    match msg {
        WM_MOUSEMOVE => {
            EVENTS.with(|q| {
                q.borrow_mut().push(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(x, y),
                })
            });
            // 注册离开跟踪（一次性，每次进窗口都要重注册才能收到 WM_MOUSELEAVE）
            let mut tme = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut tme);
            0
        }
        WM_LBUTTONDOWN => {
            EVENTS.with(|q| {
                q.borrow_mut().push(WindowEvent::PointerPressed {
                    position: LogicalPosition::new(x, y),
                    button: PointerEventButton::Left,
                })
            });
            0
        }
        WM_LBUTTONUP => {
            EVENTS.with(|q| {
                q.borrow_mut().push(WindowEvent::PointerReleased {
                    position: LogicalPosition::new(x, y),
                    button: PointerEventButton::Left,
                })
            });
            0
        }
        WM_MOUSELEAVE => {
            EVENTS.with(|q| q.borrow_mut().push(WindowEvent::PointerExited));
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 设置窗口 WndProc：鼠标事件入 EVENTS2；非分层窗口，WM_PAINT 从 DIB BitBlt；
/// WM_CLOSE 转发 WindowClosed（隐藏不销毁，UI 线程收尾）。
unsafe extern "system" fn set_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let (x, y) = (
        (lparam & 0xffff) as u16 as i16 as f32,
        ((lparam >> 16) & 0xffff) as u16 as i16 as f32,
    );
    match msg {
        WM_MOUSEMOVE => {
            EVENTS2.with(|q| {
                q.borrow_mut().push(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(x, y),
                })
            });
            let mut tme = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut tme);
            0
        }
        WM_LBUTTONDOWN => {
            EVENTS2.with(|q| {
                q.borrow_mut().push(WindowEvent::PointerPressed {
                    position: LogicalPosition::new(x, y),
                    button: PointerEventButton::Left,
                })
            });
            0
        }
        WM_LBUTTONUP => {
            EVENTS2.with(|q| {
                q.borrow_mut().push(WindowEvent::PointerReleased {
                    position: LogicalPosition::new(x, y),
                    button: PointerEventButton::Left,
                })
            });
            0
        }
        WM_MOUSELEAVE => {
            EVENTS2.with(|q| q.borrow_mut().push(WindowEvent::PointerExited));
            0
        }
        WM_MOUSEWHEEL => {
            // 滚轮 → Slint PointerScrolled（delta: 每 notch 120 raw → 50 逻辑px）
            let delta = ((wparam >> 16) & 0xffff) as u16 as i16 as f32;
            let mut pt = POINT {
                x: (lparam & 0xffff) as u16 as i16 as i32,
                y: ((lparam >> 16) & 0xffff) as u16 as i16 as i32,
            };
            ScreenToClient(hwnd, &mut pt);
            EVENTS2.with(|q| {
                q.borrow_mut().push(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(pt.x as f32, pt.y as f32),
                    delta_x: 0.0,
                    delta_y: delta / WHEEL_DELTA as f32 * 50.0,
                })
            });
            0
        }
        WM_NCHITTEST => {
            // 无边框窗口的标题栏替代：顶部 48 逻辑px 可拖动（× 按钮区除外）
            let mut pt = POINT {
                x: (lparam & 0xffff) as u16 as i16 as i32,
                y: ((lparam >> 16) & 0xffff) as u16 as i16 as i32,
            };
            ScreenToClient(hwnd, &mut pt);
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetClientRect(hwnd, &mut rc);
            let scale = super::ui_scale();
            let top = (48.0 * scale).round() as i32;
            let nav_w = (148.0 * scale).round() as i32; // 左导航列不可拖（首项在拖动带内）
            let excl_x = rc.right - (40.0 * scale).round() as i32; // × 按钮 x 起点
            if pt.y < top && pt.x > nav_w && pt.x < excl_x {
                HTCAPTION as isize
            } else {
                HTCLIENT as isize
            }
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            SET_DC.with(|c| {
                if let Some((h, dc, w, hgt)) = &*c.borrow() {
                    if *h == hwnd {
                        BitBlt(hdc, 0, 0, *w as i32, *hgt as i32, *dc, 0, 0, SRCCOPY);
                    }
                }
            });
            EndPaint(hwnd, &ps);
            0
        }
        WM_CLOSE => {
            EVENTS2.with(|q| q.borrow_mut().push(WindowEvent::CloseRequested));
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 长驻浮动窗 WndProc：符号窗（slot 3）/ 表情窗（slot 4）/ 软键盘（slot 5）
/// 共用，事件各进独立队列，poll_events 按 slot 标 tag。
/// 分层窗口（CAND_EX）由 UpdateLayeredWindow 贴帧，WM_PAINT 不需要 BitBlt。
fn pane_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, slot: u8) -> LRESULT {
    let (x, y) = (
        (lparam & 0xffff) as u16 as i16 as f32,
        ((lparam >> 16) & 0xffff) as u16 as i16 as f32,
    );
    let push = |ev: WindowEvent| match slot {
        5 => EVENTS5.with(|q| q.borrow_mut().push(ev)),
        4 => EVENTS4.with(|q| q.borrow_mut().push(ev)),
        _ => EVENTS3.with(|q| q.borrow_mut().push(ev)),
    };
    match msg {
        WM_MOUSEMOVE => {
            push(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x, y),
            });
            let mut tme = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            unsafe { TrackMouseEvent(&mut tme) };
            0
        }
        WM_LBUTTONDOWN => {
            push(WindowEvent::PointerPressed {
                position: LogicalPosition::new(x, y),
                button: PointerEventButton::Left,
            });
            0
        }
        WM_LBUTTONUP => {
            push(WindowEvent::PointerReleased {
                position: LogicalPosition::new(x, y),
                button: PointerEventButton::Left,
            });
            0
        }
        WM_MOUSELEAVE => {
            push(WindowEvent::PointerExited);
            0
        }
        WM_MOUSEWHEEL => {
            // 一个 notch = 120 raw → ±50 逻辑 px（与 X11 侧一致）
            let delta = ((wparam >> 16) & 0xffff) as u16 as i16 as f32 / 120.0 * 50.0;
            push(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(x, y),
                delta_x: 0.0,
                delta_y: delta,
            });
            0
        }
        WM_NCHITTEST => {
            // 拖动带：软键盘除键区与 ✕ 外整窗可拖（与 macOS 一致）；
            // 其它长驻窗口只有顶栏 44pt 可拖，右侧让给 ✕。
            let mut pt = POINT {
                x: (lparam & 0xffff) as u16 as i16 as i32,
                y: ((lparam >> 16) & 0xffff) as u16 as i16 as i32,
            };
            unsafe { ScreenToClient(hwnd, &mut pt) };
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetClientRect(hwnd, &mut rc) };
            let scale = super::ui_scale();
            if slot == 5 {
                // 软键盘：只有键与右上角 ✕ 接收点击，其余位置一律交给系统
                // 拖动窗口 —— 与 macOS 的「除键区外任意位置都能拖」对齐。
                // 键矩形没准备好时退回全窗可点，绝不把键当成拖动带（那会让
                // 整个键盘点不动）。
                let lx = pt.x as f32 / scale;
                let ly = pt.y as f32 / scale;
                let ready = VKBD_HITS.with(|q| !q.borrow().is_empty());
                if !ready {
                    return HTCLIENT as isize;
                }
                let on_key = VKBD_HITS.with(|q| {
                    q.borrow().iter().any(|r| {
                        lx >= r.0 && lx < r.0 + r.2 && ly >= r.1 && ly < r.1 + r.3
                    })
                });
                // 标题栏右侧的 ✕（Slint 侧 26×22，位于 top 4pt）
                let on_close = ly < 30.0 && lx >= rc.right as f32 / scale - 40.0;
                if on_key || on_close {
                    HTCLIENT as isize
                } else {
                    HTCAPTION as isize
                }
            } else {
                let top = (44.0 * scale).round() as i32;
                let excl_x = rc.right - (40.0 * scale).round() as i32;
                if pt.y < top && pt.x < excl_x {
                    HTCAPTION as isize
                } else {
                    HTCLIENT as isize
                }
            }
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            unsafe { EndPaint(hwnd, &ps) };
            0
        }
        WM_CLOSE => {
            push(WindowEvent::CloseRequested);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn tools_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    pane_wnd_proc(hwnd, msg, wparam, lparam, 3)
}

unsafe extern "system" fn vkbd_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    pane_wnd_proc(hwnd, msg, wparam, lparam, 5)
}

unsafe extern "system" fn emoji_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    pane_wnd_proc(hwnd, msg, wparam, lparam, 4)
}

/// 单个原生窗口（候选窗 / 设置窗口共用）
struct SubWin {
    hwnd: HWND,
    memdc: HDC,
    hbmp: HBITMAP,
    bits: *mut u8,
    cur_size: (u32, u32),
    pos: (i32, i32),
    mapped: bool,
}

/// CreateWindowInBand：把窗口放进指定 z 带。
///
/// ZBID_UIACCESS(2) 排在各 immersive 带之上——实测 band 2 的窗口可以压在
/// 任务栏搜索面板（band 13）之上。普通进程调用返回 ACCESS_DENIED，只有带
/// uiAccess 令牌的进程才建得出来（令牌要求：清单 uiAccess="true" + 有效
/// Authenticode 签名 + 位于 Program Files + 由 shell 启动）。
type CreateWindowInBandFn = unsafe extern "system" fn(
    u32,
    *const u16,
    *const u16,
    u32,
    i32,
    i32,
    i32,
    i32,
    HWND,
    *mut core::ffi::c_void,
    HINSTANCE,
    *mut core::ffi::c_void,
    u32,
) -> HWND;
static CWIB_FN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const ZBID_UIACCESS: u32 = 2;

/// 建 2 带窗口；取不到导出符号或没有 uiAccess 令牌时返回空，由调用方回退。
unsafe fn window_in_uia_band(
    ex: u32,
    class: *const u16,
    title: *const u16,
    style: u32,
    w: i32,
    h: i32,
    inst: HINSTANCE,
) -> HWND {
    use std::sync::atomic::Ordering;
    let mut addr = CWIB_FN.load(Ordering::Relaxed);
    if addr == 0 {
        let lib = GetModuleHandleW(utf16z("user32.dll").as_ptr());
        addr = if lib.is_null() {
            usize::MAX
        } else {
            match GetProcAddress(lib, b"CreateWindowInBand\0".as_ptr()) {
                Some(f) => f as usize,
                None => usize::MAX,
            }
        };
        CWIB_FN.store(addr, Ordering::Relaxed);
    }
    if addr == usize::MAX {
        return std::ptr::null_mut();
    }
    let f: CreateWindowInBandFn = std::mem::transmute(addr);
    f(
        ex,
        class,
        title,
        style,
        0,
        0,
        w,
        h,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        inst,
        std::ptr::null_mut(),
        ZBID_UIACCESS,
    )
}

/// 候选窗创建参数（分层 + 置顶 + 不激活 + 工具窗）
const CAND_EX: u32 = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
const CAND_STYLE: u32 = WS_POPUP;
/// 设置窗口创建参数（无边框：标题栏由自绘 UI 提供，顶部区拖动见 WM_NCHITTEST）
const SET_EX: u32 = 0;
const SET_STYLE: u32 = WS_POPUP;

/// 把一次软键盘按键注入系统输入队列（SendInput）。
///
/// 送的是**虚拟键事件**而不是 Unicode 字符：unicoded 注入抵达宿主时是
/// VK_PACKET，输入法框架不介入，中文打不出来；虚拟键则与真键盘完全同一条
/// 路径 —— 宿主自己形成组合、在自己的光标处上屏、候选窗锚点跟着真实光标。
///
/// 软键盘窗口是 WS_EX_NOACTIVATE，点击不改变前台窗口，所以事件落在用户
/// 正在输入的应用上。目标进程完整性级别高于本进程时 SendInput 会被 UIPI
/// 丢弃，返回的条数小于期望条数，这里记日志但不重试。
/// 软键盘「截屏」功能键（ks=-6）：负数命令不进按键链，SendInput 无法表达。
/// core 与外壳同进程，直接把外壳注册的截图消息投给主线程的消息窗。
pub(super) fn post_screenshot() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, PostMessageW, RegisterWindowMessageW,
    };
    let class: Vec<u16> = "heng_shot_host\0".encode_utf16().collect();
    let name: Vec<u16> = "heng.screenshot.open\0".encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(class.as_ptr(), std::ptr::null());
        if hwnd as isize != 0 {
            let msg = RegisterWindowMessageW(name.as_ptr());
            if msg != 0 {
                let _ = PostMessageW(hwnd, msg, 0, 0);
            }
        }
    }
}

pub(super) fn send_key(ks: i32, mask: i32) {
    // 修饰位与 librime 一致：1 Shift / 2 Lock / 4 Control / 8 Alt / 0x40 Super
    let mut shift = mask & 1 != 0;
    let mut ctrl = mask & 4 != 0;
    let mut alt = mask & 8 != 0;
    let win_key = mask & 0x40 != 0;

    let mut vk: u16 = 0;
    let mut ext = false;
    let mut uni: Option<u16> = None;

    if ks > 0 && ks < 0x80 {
        let ch = ks as u16;
        let r = unsafe { VkKeyScanW(ch) };
        if r != -1 {
            let r = r as u16;
            vk = r & 0xff;
            let st = (r >> 8) & 0xff;
            shift |= st & 1 != 0;
            ctrl |= st & 2 != 0;
            alt |= st & 4 != 0;
            // 字母的 Shift 位要按系统 CapsLock 取反：VkKeyScanW('a') 不含
            // Shift，而 CapsLock 开着时 VK_A 无 Shift 会打出 'A'。软键盘
            // 自己的 Caps 是独立状态，键帽上按下的字必须真打出来。
            //
            // 读锁存状态用 GetAsyncKeyState 而不是 GetKeyState：后者返回的是
            // 本线程输入队列里最后一次处理消息时的快照，服务进程是后台线程，
            // 可能停在很久以前的状态 —— 实测过 CapsLock 早关了它仍报按下，
            // 于是每个字母都带 Shift 注入，输入法把 Shift+字母当英文大写收走。
            if (ch as u8).is_ascii_alphabetic()
                && unsafe { GetAsyncKeyState(VK_CAPITAL as i32) } & 1 != 0
            {
                shift = !shift;
            }
        } else {
            uni = Some(ch);
        }
    } else if (0x80..0xFF00).contains(&ks) {
        // 0xFF00 以上是 X keysym 区（librime 的特殊键约定），不是字符：
        // 分界取 0xFF00 而不是 0x10000，否则 Backspace(0xFF08)、回车(0xFF0D)
        // 会按 U+FF08/U+FF0D 注入，打出「（」「－」而不是删除与换行。
        uni = Some(ks as u16);
    } else {
        // 特殊键：X keysym → 虚拟键（与 librime 的键码约定一致）
        let spec: Option<(u16, bool)> = match ks {
            0xFF1B => Some((VK_ESCAPE, false)),
            0xFF08 => Some((VK_BACK, false)),
            0xFF09 => Some((VK_TAB, false)),
            0xFF0D => Some((VK_RETURN, false)),
            0xFF63 => Some((VK_INSERT, true)),
            0xFFFF => Some((VK_DELETE, true)),
            0xFF50 => Some((VK_HOME, true)),
            0xFF57 => Some((VK_END, true)),
            0xFF55 => Some((VK_PRIOR, true)),
            0xFF56 => Some((VK_NEXT, true)),
            0xFF51 => Some((VK_LEFT, true)),
            0xFF52 => Some((VK_UP, true)),
            0xFF53 => Some((VK_RIGHT, true)),
            0xFF54 => Some((VK_DOWN, true)),
            0xFF7F => Some((VK_NUMLOCK, true)),
            0xFFE1 => Some((VK_SHIFT, false)),
            0xFFE3 => Some((VK_CONTROL, false)),
            0xFFE9 => Some((VK_MENU, false)),
            0xFFEB => Some((VK_LWIN, true)),
            v if (0xFFBE..=0xFFC9).contains(&v) => Some((VK_F1 + (v - 0xFFBE) as u16, false)),
            _ => None,
        };
        match spec {
            Some((v, e)) => {
                vk = v;
                ext = e;
            }
            None => {
                crate::ui::ui_log(&format!("vkbd: ks={ks} 无对应虚拟键"));
                return;
            }
        }
    }

    let ev = |vk: u16, scan: u16, flags: u32| -> INPUT {
        let mut i: INPUT = unsafe { std::mem::zeroed() };
        i.r#type = INPUT_KEYBOARD;
        i.Anonymous.ki = KEYBDINPUT {
            wVk: vk,
            wScan: scan,
            dwFlags: flags,
            time: 0,
            dwExtraInfo: 0,
        };
        i
    };
    let vk_ev = |vk: u16, up: bool, extended: bool| -> INPUT {
        let mut flags = 0u32;
        if up {
            flags |= KEYEVENTF_KEYUP;
        }
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        let scan = unsafe { MapVirtualKeyW(vk as u32, 0) } as u16;
        ev(vk, scan, flags)
    };

    let mut evs: Vec<INPUT> = Vec::with_capacity(8);
    match uni {
        Some(c) => {
            // 查不到虚拟键的字符（含非 ASCII）只能按字符注入，输入法不参与
            evs.push(ev(0, c, KEYEVENTF_UNICODE));
            evs.push(ev(0, c, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
        }
        None => {
            if win_key {
                evs.push(vk_ev(VK_LWIN, false, true));
            }
            if ctrl {
                evs.push(vk_ev(VK_CONTROL, false, false));
            }
            if alt {
                evs.push(vk_ev(VK_MENU, false, false));
            }
            let tap_shift = shift && vk != VK_SHIFT;
            if tap_shift {
                evs.push(vk_ev(VK_SHIFT, false, false));
            }
            evs.push(vk_ev(vk, false, ext));
            evs.push(vk_ev(vk, true, ext));
            if tap_shift {
                evs.push(vk_ev(VK_SHIFT, true, false));
            }
            if alt {
                evs.push(vk_ev(VK_MENU, true, false));
            }
            if ctrl {
                evs.push(vk_ev(VK_CONTROL, true, false));
            }
            if win_key {
                evs.push(vk_ev(VK_LWIN, true, true));
            }
        }
    }

    let n = evs.len();
    let sent = unsafe { SendInput(n as u32, evs.as_ptr(), size_of::<INPUT>() as i32) };
    if sent as usize != n {
        crate::ui::ui_log(&format!("vkbd: SendInput 只发出 {sent}/{n} ks={ks}"));
    }
}

/// 字母区 WndProc：纯显示窗口，不处理指针事件（避免误路由到候选窗的
/// EVENTS 队列）。WM_NCHITTEST → HTTRANSPARENT 让命中穿透到下层应用，
/// 该区域覆盖的是用户正在输入的一行文字，点击本应落到应用上。
/// 注意：这只是命中穿透，与「未响应」无关——系统仍须先派发 WM_NCHITTEST
/// 才能判定穿透（见 poll_events：漏泵本窗口消息才是未响应的真因）。
unsafe extern "system" fn letters_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as isize,
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn create_subwin(
    class: &str,
    title: &str,
    ex: u32,
    style: u32,
    w: i32,
    h: i32,
) -> Option<SubWin> {
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let classw = utf16z(class);
        let is_set_win = class == "heng_ui_set_win";
        let is_letters_win = class == "heng_ui_letters_win";
        let is_tools_win = class == "heng_ui_tools_win";
        let is_emoji_win = class == "heng_ui_emoji_win";
        let is_vkbd_win = class == "heng_ui_vkbd_win";
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: if is_set_win {
                Some(set_wnd_proc)
            } else if is_letters_win {
                Some(letters_wnd_proc)
            } else if is_tools_win {
                Some(tools_wnd_proc)
            } else if is_emoji_win {
                Some(emoji_wnd_proc)
            } else if is_vkbd_win {
                Some(vkbd_wnd_proc)
            } else {
                Some(wnd_proc)
            },
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: classw.as_ptr(),
        };
        // 已注册时返回 0，忽略（同线程每类只建一次）
        RegisterClassW(&wc);
        // 候选窗与字母区优先放进 ZBID_UIACCESS：uiAccess 构建能建出来，
        // 就能压在任务栏搜索面板等 immersive 带之上；普通构建（dev）该调用
        // 返回 ACCESS_DENIED，回退到桌面带创建，行为与改动前一致。
        // 设置窗口是用户主动调出的普通窗口，留在桌面带。
        let mut hwnd = std::ptr::null_mut();
        if !is_set_win {
            hwnd = window_in_uia_band(
                ex,
                classw.as_ptr(),
                utf16z(title).as_ptr(),
                style,
                w,
                h,
                hinstance,
            );
        }
        if hwnd.is_null() {
            hwnd = CreateWindowExW(
                ex,
                classw.as_ptr(),
                utf16z(title).as_ptr(),
                style,
                200,
                500,
                w,
                h,
                std::ptr::null_mut(), // 无父窗口
                std::ptr::null_mut(), // 无菜单
                hinstance,
                std::ptr::null(),
            );
        }
        if hwnd.is_null() {
            eprintln!(
                "heng-ui: CreateWindowExW 失败 (GetLastError={})",
                GetLastError()
            );
            return None;
        }
        // 带标题栏的窗口（设置窗）不设图标就是系统默认的那枚白框。
        // 图标取宿主 exe 的资源（weasel `resource.h` 的 IDI_WEASEL=100，含
        // 16/20/24/32/48/64 多尺寸），与托盘、任务栏同一枚；core 不自带图标资源。
        // 资源号缺失时 LoadIconW 返回空，窗口退回系统默认图标，不影响功能。
        let hicon = LoadIconW(hinstance, 100 as *const u16);
        if !hicon.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, hicon as isize);
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, hicon as isize);
        }
        let memdc = CreateCompatibleDC(std::ptr::null_mut());
        if memdc.is_null() {
            eprintln!("heng-ui: CreateCompatibleDC 失败");
            return None;
        }
        Some(SubWin {
            hwnd,
            memdc,
            hbmp: std::ptr::null_mut(),
            bits: std::ptr::null_mut(),
            cur_size: (0, 0),
            pos: (200, 500),
            mapped: false,
        })
    }
}

pub struct WinWindow {
    cand: SubWin,
    set: Option<SubWin>,
    letters: Option<SubWin>,
    tools: Option<SubWin>,
    emoji: Option<SubWin>,
    vkbd: Option<SubWin>,
}

impl WinWindow {
    pub fn new() -> Option<Self> {
        Some(Self {
            cand: create_subwin(
                "heng_ui_win",
                "",
                CAND_EX,
                CAND_STYLE,
                160,
                BAR_HEIGHT as i32,
            )?,
            set: None,
            letters: None,
            tools: None,
            emoji: None,
            vkbd: None,
        })
    }

    /// 惰性创建设置窗口（普通可激活窗口，客户区 640×480 逻辑px × scale）
    fn ensure_set(&mut self) -> &mut SubWin {
        if self.set.is_none() {
            let scale = super::ui_scale();
            let w = (640.0 * scale).round() as i32;
            let h = (480.0 * scale).round() as i32;
            let s = create_subwin(
                "heng_ui_set_win",
                "衡 · 设置",
                SET_EX,
                SET_STYLE,
                w,
                h,
            )
            .expect("heng-ui: 设置窗口创建失败");
            SET_DC.with(|c| {
                *c.borrow_mut() = Some((s.hwnd, s.memdc, 0, 0));
            });
            self.set = Some(s);
        }
        self.set.as_mut().unwrap()
    }

    /// 惰性创建顶部字母区窗口（分层 + 置顶 + 不激活 + 鼠标穿透，同候选窗；
    /// 纯显示无交互，WndProc 事件直通 DefWindowProc 防误路由到候选窗）
    fn ensure_letters(&mut self) -> &mut SubWin {
        if self.letters.is_none() {
            let s = create_subwin(
                "heng_ui_letters_win",
                "",
                CAND_EX | WS_EX_TRANSPARENT,
                CAND_STYLE,
                160,
                40,
            )
            .expect("heng-ui: 字母区窗口创建失败");
            self.letters = Some(s);
        }
        self.letters.as_mut().unwrap()
    }
    /// 惰性创建工具窗口（分层 + NOACTIVATE：点击不夺前台焦点，插入的
    /// 字符才能送回宿主应用；长驻、由窗口内 ✕ 关闭）
    /// 惰性创建工具窗口：emoji=true 建表情窗，否则建符号窗。
    /// 分层 + NOACTIVATE：点击不夺前台焦点，插入的字符才能送回宿主应用。
    fn ensure_pane(&mut self, emoji: bool) -> &mut SubWin {
        let slot = if emoji { &mut self.emoji } else { &mut self.tools };
        if slot.is_none() {
            let scale = super::ui_scale();
            let (cw, ch, class, title) = if emoji {
                (
                    super::PANE_EMOJI.win_w,
                    super::PANE_EMOJI.win_h,
                    "heng_ui_emoji_win",
                    "衡 · 表情",
                )
            } else {
                (
                    super::PANE_SYMBOLS.win_w,
                    super::PANE_SYMBOLS.win_h,
                    "heng_ui_tools_win",
                    "衡 · 符号",
                )
            };
            let w = (cw * scale).round() as i32;
            let h = (ch * scale).round() as i32;
            let s = create_subwin(class, title, CAND_EX, CAND_STYLE, w, h)
                .expect("heng-ui: 工具窗口创建失败");
            *slot = Some(s);
        }
        slot.as_mut().unwrap()
    }

    /// 惰性创建软键盘窗口。与工具窗同为分层 + 置顶 + 不激活：点在键上要
    /// 把字符送回宿主前台，窗口自身不能夺焦点。
    fn ensure_vkbd(&mut self) -> &mut SubWin {
        if self.vkbd.is_none() {
            let scale = super::ui_scale();
            let w = (VKBD_WIN_W * scale).round() as i32;
            let h = (VKBD_WIN_H * scale).round() as i32;
            let s = create_subwin("heng_ui_vkbd_win", "衡 · 软键盘", CAND_EX, CAND_STYLE, w, h)
                .expect("heng-ui: 软键盘窗口创建失败");
            self.vkbd = Some(s);
        }
        self.vkbd.as_mut().unwrap()
    }
}

impl SubWin {
    /// 按 (w,h) 重建 DIB（尺寸变化时）。DIB 变了窗口尺寸也要跟着变，
    /// 否则 WM_PAINT 的 BitBlt 会按旧客户区尺寸拉伸/截断新帧
    /// （用户中途改系统缩放、或把窗口挪到异构 DPI 屏时必现）。
    fn ensure_bitmap(&mut self, w: u32, h: u32) -> bool {
        unsafe {
            if self.cur_size == (w, h) && !self.bits.is_null() {
                return true;
            }
            let resized = self.cur_size != (0, 0);
            if !self.hbmp.is_null() {
                DeleteObject(self.hbmp);
                self.hbmp = std::ptr::null_mut();
                self.bits = std::ptr::null_mut();
            }
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // 负值 = top-down，与 Argb 行序一致
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let mut pv: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbmp = CreateDIBSection(
                self.memdc,
                &bi,
                DIB_RGB_COLORS,
                &mut pv,
                std::ptr::null_mut(),
                0,
            );
            if hbmp.is_null() || pv.is_null() {
                eprintln!(
                    "heng-ui: CreateDIBSection 失败 (GetLastError={})",
                    GetLastError()
                );
                return false;
            }
            SelectObject(self.memdc, hbmp);
            self.hbmp = hbmp;
            self.bits = pv as *mut u8;
            self.cur_size = (w, h);
            // 已存在的窗口要同步客户区尺寸（首次创建交给 configure，
            // 那时 cur_size 还是 0/0，DIB 与窗口由create_subwin 同步给出）
            if resized {
                let (x, y) = self.pos;
                SetWindowPos(
                    self.hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    w as i32,
                    h as i32,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            true
        }
    }
}

impl Drop for WinWindow {
    fn drop(&mut self) {
        unsafe {
            let mut subs: Vec<&mut SubWin> = vec![&mut self.cand];
            if let Some(s) = self.set.as_mut() {
                subs.push(s);
            }
            if let Some(s) = self.letters.as_mut() {
                subs.push(s);
            }
            if let Some(s) = self.tools.as_mut() {
                subs.push(s);
            }
            if let Some(s) = self.emoji.as_mut() {
                subs.push(s);
            }
            if let Some(s) = self.vkbd.as_mut() {
                subs.push(s);
            }
            for s in subs {
                if !s.hbmp.is_null() {
                    DeleteObject(s.hbmp);
                }
                DeleteDC(s.memdc);
            }
        }
    }
}

impl UiBackend for WinWindow {
    fn configure(&mut self, win: u8, x: i32, y: i32, w: u32, h: u32) {
        if win > 5 {
            return;
        }
        let s = match win {
            0 => &mut self.cand,
            1 => {
                self.ensure_set();
                self.set.as_mut().unwrap()
            }
            2 => self.ensure_letters(),
            3 => self.ensure_pane(false),
            4 => self.ensure_pane(true),
            _ => self.ensure_vkbd(),
        };
        s.pos = (x, y);
        unsafe {
            // 候选窗/字母区/工具窗：先躲更高 z 带的宿主浮层，再定位。
            // 设置窗口不参与（可激活、不置顶、且用户主动调出）。
            let (x, y) = if win == 1 {
                (x, y)
            } else {
                avoid_higher_band(s.hwnd, w as i32, h as i32, x, y)
            };
            s.pos = (x, y);
            let (after, flags) = if win == 1 {
                (std::ptr::null_mut(), SWP_NOACTIVATE | SWP_NOZORDER)
            } else {
                (HWND_TOPMOST, SWP_NOACTIVATE)
            };
            SetWindowPos(
                s.hwnd,
                after,
                x,
                y,
                w as i32,
                h as i32,
                flags,
            );
        }
    }

    fn set_mapped(&mut self, win: u8, mapped: bool) {
        if win > 5 {
            return;
        }
        let s = match win {
            0 => &mut self.cand,
            1 => {
                self.ensure_set();
                self.set.as_mut().unwrap()
            }
            2 => self.ensure_letters(),
            3 => self.ensure_pane(false),
            4 => self.ensure_pane(true),
            _ => self.ensure_vkbd(),
        };
        if s.mapped == mapped {
            return;
        }
        unsafe {
            if win == 1 {
                // 设置窗口：激活显示 + 置前台 + 设键盘焦点（滚轮立即生效）
                ShowWindow(s.hwnd, if mapped { SW_SHOW } else { SW_HIDE });
                SetForegroundWindow(s.hwnd);
                SetFocus(s.hwnd);
            } else {
                // 候选窗/字母区/工具窗：SW_SHOWNA 显示但不激活（不夺前台焦点）
                ShowWindow(s.hwnd, if mapped { SW_SHOWNA } else { SW_HIDE });
            }
        }
        s.mapped = mapped;
    }

    fn blit(&mut self, win: u8, buf: &[Argb], w: u32, h: u32) {
        self.blit_rows(win, buf, w, h, 0, h);
    }

    fn blit_rows(&mut self, win: u8, buf: &[Argb], w: u32, h: u32, y_start: u32, y_end: u32) {
        if win > 5 || w == 0 || h == 0 {
            return;
        }
        let s = match win {
            0 => &mut self.cand,
            1 => {
                self.ensure_set();
                self.set.as_mut().unwrap()
            }
            2 => self.ensure_letters(),
            3 => self.ensure_pane(false),
            4 => self.ensure_pane(true),
            _ => self.ensure_vkbd(),
        };
        let fresh_dib = s.cur_size != (w, h) || s.bits.is_null();
        if !s.ensure_bitmap(w, h) {
            return;
        }
        let (y0, y1) = if fresh_dib {
            (0, h)
        } else {
            (y_start.min(h), y_end.min(h))
        };
        if y0 >= y1 {
            return;
        }
        if win == 1 {
            SET_DC.with(|c| {
                if let Some((_, _, bw, bh)) = &mut *c.borrow_mut() {
                    *bw = w;
                    *bh = h;
                }
            });
        }
        unsafe {
            // Argb(#[repr(C)] b,g,r,a) 内存序 == DIB 32bpp top-down BGRA 预乘，只拷脏行区间
            let bytes = Argb::as_bgra_bytes(buf);
            let byte_off = (y0 as usize).saturating_mul(w as usize).saturating_mul(4);
            let byte_end = (y1 as usize)
                .saturating_mul(w as usize)
                .saturating_mul(4)
                .min(bytes.len());
            if byte_off < byte_end {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr().add(byte_off),
                    s.bits.add(byte_off),
                    byte_end - byte_off,
                );
            }
            if win == 1 {
                // 非分层窗口：触发 WM_PAINT → BitBlt
                InvalidateRect(s.hwnd, std::ptr::null(), 0);
                return;
            }
            // 候选窗/字母区/工具窗：分层窗口 UpdateLayeredWindow
            let screen_dc = GetDC(std::ptr::null_mut());
            // 位置以窗口矩形为准：工具窗顶栏可拖动（HTCAPTION），拖动后
            // 窗口坐标由系统改写，若仍用 configure 时的旧坐标贴帧，
            // 下一次重绘就会把窗口拉回原处。
            let mut wr: RECT = std::mem::zeroed();
            if GetWindowRect(s.hwnd, &mut wr) != 0 {
                s.pos = (wr.left, wr.top);
            }
            let pt_dst = POINT { x: s.pos.0, y: s.pos.1 };
            let size = SIZE { cx: w as i32, cy: h as i32 };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let ok = UpdateLayeredWindow(
                s.hwnd,
                screen_dc,
                &pt_dst,
                &size,
                s.memdc,
                &pt_src,
                0,
                &blend,
                ULW_ALPHA,
            );
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            if ok == 0 {
                eprintln!(
                    "heng-ui: UpdateLayeredWindow 失败 (GetLastError={})",
                    GetLastError()
                );
            }
        }
    }

    fn poll_events(&mut self, sink: &mut dyn FnMut(u8, WindowEvent)) {
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            // 泵整个 UI 线程的消息队列（hwnd 传 null = 不按窗口过滤）。
            //
            // 为什么必须整线程排空：Windows 挂起检测靠 SendMessageTimeout 发
            // WM_NCHITTEST—— 指针移到本线程任一窗口上就会发，若接收线程不
            // 派发，系统判定线程挂起并弹「未响应」。按 hwnd 过滤的 PeekMessage
            // 很容易漏掉某个窗口（原先只有候选窗 + 设置窗，新增的字母区就被
            // 漏掉 → 指针悬停到字母区必现「未响应」）。本线程只拥有这三个
            // 窗口，整线程排空既彻底又不会误吞别人的窗口消息。
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        EVENTS.with(|q| {
            for ev in q.borrow_mut().drain(..) {
                sink(0, ev);
            }
        });
        EVENTS2.with(|q| {
            for ev in q.borrow_mut().drain(..) {
                sink(1, ev);
            }
        });
        EVENTS3.with(|q| {
            for ev in q.borrow_mut().drain(..) {
                sink(3, ev);
            }
        });
        EVENTS4.with(|q| {
            for ev in q.borrow_mut().drain(..) {
                sink(4, ev);
            }
        });
        EVENTS5.with(|q| {
            for ev in q.borrow_mut().drain(..) {
                sink(5, ev);
            }
        });
    }
}
