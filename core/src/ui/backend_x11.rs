//! Linux X11/XWayland 自绘窗口后端（override-redirect + PutImage 脏行零拷贝）。

use crate::LockExt;
/// 真实屏幕尺寸（设备像素），由 XWindow::new 从 root 几何写入
pub(super) static SCREEN_PX: std::sync::Mutex<Option<(i32, i32)>> =
    std::sync::Mutex::new(None);
pub(super) fn screen_px() -> Option<(i32, i32)> {
    *SCREEN_PX.lock_unpoisoned()
}
use super::{Argb, UiBackend, BAR_HEIGHT, X_CONN};
use slint::platform::WindowEvent;
use slint::LogicalPosition;
use std::rc::Rc;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as _;

pub struct XWindow {
    conn: Rc<x11rb::rust_connection::RustConnection>,
    win: u32,
    gc: u32,
    mapped: bool,
    // 设置窗口（惰性创建；override-redirect 不参与焦点管理）
    win2: Option<u32>,
    gc2: Option<u32>,
    mapped2: bool,
    // 设置窗拖拽状态：(起始root_x, 起始root_y, 窗口x, 窗口y)
    drag2: Option<(i32, i32, i32, i32)>,
    // 设置窗当前宽度（拖动带 × 排除区计算用）
    win2_w: u32,
    // 顶部字母区窗口（惰性创建；无输入事件需求）
    win3: Option<u32>,
    gc3: Option<u32>,
    mapped3: bool,
    // 工具窗口（惰性创建；override-redirect 不参与焦点管理，长驻手动关闭）
    win4: Option<u32>,
    gc4: Option<u32>,
    mapped4: bool,
    drag4: Option<(i32, i32, i32, i32)>,
    win4_w: u32,
    /// 表情窗（第 4 个窗口，独立于符号窗）
    win5: Option<u32>,
    gc5: Option<u32>,
    mapped5: bool,
    drag5: Option<(i32, i32, i32, i32)>,
    win5_w: u32,
    /// 软键盘窗口（第 5 个窗口，独立于工具窗）
    win6: Option<u32>,
    gc6: Option<u32>,
    mapped6: bool,
    drag6: Option<(i32, i32, i32, i32)>,
    win6_w: u32,
    /// 截图覆盖窗（第 6 个窗口，全屏、置顶）
    win7: Option<u32>,
    /// 键盘捕获窗（1×1 普通窗口，只有它能让合成器把物理按键投过来）
    win8: Option<u32>,
    mapped8: bool,
    /// 取字面板（覆盖窗缩小后）拖动状态
    drag7: Option<(i32, i32, i32, i32)>,
    gc7: Option<u32>,
    mapped7: bool,
    /// 截图覆盖窗抓到的按键（X keycode，36=回车 9=Esc）+ Shift 是否按下
    shot_key: Option<(u8, bool)>,
    /// 是否已对 Return/Esc 做了被动抓取
    shot_keys: bool,
    /// 抓焦点前 X 的焦点窗口（关闭文字输入时还回去）
    prev_focus: u32,
    /// _NET_WM_NAME 原子（按标题找窗口用，0 = 未取到）
    net_wm_name: u32,
    /// X 键盘映射（keycode → keysyms），文字工具用
    keymap: Vec<u32>,
    keymap_min: usize,
    keymap_per: usize,
}

// void 请求统一校验：失败打印并返回 None（XWindow::new 用 ? 传导）
macro_rules! check_void {
    ($req:expr, $what:expr) => {
        match $req {
            Ok(cookie) => match cookie.check() {
                Ok(()) => Some(()),
                Err(e) => {
                    eprintln!("heng-ui: {} 失败: {e}", $what);
                    None
                }
            },
            Err(e) => {
                eprintln!("heng-ui: {} 失败: {e}", $what);
                None
            }
        }
    };
}

impl XWindow {
    /// 截图覆盖窗要被动抓取的键位：回车/Esc/方向键 + 尺寸输入用的
    /// 数字、退格、Tab（X 固定 keycode）。
    const SHOT_KEYS: [u8; 29] = [
        36, 9, 111, 113, 114, 116, // Return / Esc / ↑ ← → ↓
        22, 23, 119, // Backspace / Tab / Delete
        // Delete 用来删掉选中的注释（macOS ⌫/⌦）
        10, 11, 12, 13, 14, 15, 16, 17, 18, 19, // 主键盘数字 1..0
        79, 80, 81, 82, 83, 84, 85, 86, 87, 90, // 小键盘 1..9 / 0
    ];
    pub fn new() -> Option<Self> {
        let (conn, screen_num) = x11rb::connect(None).ok()?;
        let conn = Rc::new(conn);
        // 记录真实屏幕尺寸：core 的 screen_size() 在 Linux 上原先写死 1920x1080，
        // 16:10 屏（1920x1200）会让截图覆盖窗/软键盘少覆盖一截。
        if let Some(root) = conn.setup().roots.get(screen_num) {
            *SCREEN_PX.lock_unpoisoned() =
                Some((root.width_in_pixels as i32, root.height_in_pixels as i32));
        }
        // 登记给 work_area_at（屏幕工作区查询）
        X_CONN.with(|c| *c.borrow_mut() = Some(conn.clone()));
        let screen = conn.setup().roots[screen_num].clone();
        // 找 32 位 TrueColor 视觉（ARGB，支持透明圆角）
        let mut visual = None;
        for d in &screen.allowed_depths {
            if d.depth == 32 {
                for v in &d.visuals {
                    if v.class == VisualClass::TRUE_COLOR {
                        visual = Some(*v);
                        break;
                    }
                }
            }
        }
        let Some(visual) = visual else {
            eprintln!("heng-ui: 未找到 32 位 TrueColor 视觉");
            return None;
        };
        let win = match conn.generate_id() {
            Ok(v) => v,
            Err(e) => { eprintln!("heng-ui: generate_id win 失败: {e}"); return None; }
        };
        let gc = match conn.generate_id() {
            Ok(v) => v,
            Err(e) => { eprintln!("heng-ui: generate_id gc 失败: {e}"); return None; }
        };
        let cmap = match conn.generate_id() {
            Ok(v) => v,
            Err(e) => { eprintln!("heng-ui: generate_id cmap 失败: {e}"); return None; }
        };
        check_void!(
            conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
            "create_colormap"
        )?;
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .colormap(cmap)
            // 深度与父窗口不同时，X 协议要求显式指定 border_pixel（否则 BadMatch）
            .border_pixel(0)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW,
            );
        check_void!(
            conn.create_window(
                32,
                win,
                screen.root,
                200,
                500,
                160,
                BAR_HEIGHT as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                visual.visual_id,
                &aux,
            ),
            "create_window"
        )?;
        check_void!(conn.create_gc(gc, win, &CreateGCAux::new()), "create_gc")?;
        conn.flush().ok()?;
        Some(Self { conn, win, gc, mapped: false, win2: None, gc2: None, mapped2: false, win3: None, gc3: None, mapped3: false, drag2: None, win2_w: 0, win4: None, gc4: None, mapped4: false, drag4: None, win4_w: 0, win5: None, gc5: None, mapped5: false, drag5: None, win5_w: 0, win6: None, gc6: None, mapped6: false, drag6: None, win6_w: 0, win7: None, gc7: None, mapped7: false, win8: None, mapped8: false, drag7: None, shot_key: None, shot_keys: false, prev_focus: 0, net_wm_name: 0, keymap: Vec::new(), keymap_min: 8, keymap_per: 2 })
    }

    /// 惰性创建顶部字母区窗口（override-redirect、不接收输入，纯展示）
    fn ensure_letters(&mut self) -> u32 {
        if let Some(w3) = self.win3 {
            return w3;
        }
        let conn = &self.conn;
        let screen = conn.setup().roots.first().unwrap().clone();
        let mut visual = None;
        for d in &screen.allowed_depths {
            if d.depth == 32 {
                for v in &d.visuals {
                    if v.class == VisualClass::TRUE_COLOR {
                        visual = Some(*v);
                        break;
                    }
                }
            }
        }
        let Some(visual) = visual else {
            eprintln!("heng-ui: 字母区未找到 32 位视觉");
            return self.win;
        };
        let Ok(win3) = conn.generate_id() else {
            return self.win;
        };
        let Ok(gc3) = conn.generate_id() else {
            return self.win;
        };
        let cmap = match conn.generate_id() {
            Ok(v) => v,
            Err(_) => return self.win,
        };
        if check_void!(
            conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
            "create_colormap3"
        )
        .is_none()
        {
            return self.win;
        }
        // 无输入需求：仅 EXPOSURE；override-redirect 同候选窗
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .colormap(cmap)
            .border_pixel(0)
            .event_mask(EventMask::EXPOSURE);
        if check_void!(
            conn.create_window(
                32,
                win3,
                screen.root,
                200,
                500,
                (super::lay_panel_w() as f32 * super::ui_scale()).round() as u16,
                (24.0 * super::ui_scale()).round() as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                visual.visual_id,
                &aux,
            ),
            "create_window3"
        )
        .is_none()
        {
            return self.win;
        }
        if check_void!(conn.create_gc(gc3, win3, &CreateGCAux::new()), "create_gc3").is_none() {
            return self.win;
        }
        conn.flush().ok();
        self.win3 = Some(win3);
        self.gc3 = Some(gc3);
        win3
    }

    /// 惰性创建设置窗口（override-redirect，不参与焦点管理；同为 32 位视觉）
    fn ensure_set(&mut self) -> u32 {
        if let Some(w2) = self.win2 {
            return w2;
        }
        let conn = &self.conn;
        let screen_num = conn.setup().roots.len() - 1; // 占位，下面重新取根
        let _ = screen_num;
        // 重新取默认屏幕（new 时保存的 screen 已不可用，这里按 root 视觉重查）
        let screen = self.conn.setup().roots.first().unwrap().clone();
        let mut visual = None;
        for d in &screen.allowed_depths {
            if d.depth == 32 {
                for v in &d.visuals {
                    if v.class == VisualClass::TRUE_COLOR {
                        visual = Some(*v);
                        break;
                    }
                }
            }
        }
        let Some(visual) = visual else {
            eprintln!("heng-ui: 设置窗口未找到 32 位视觉");
            return self.win; // 兜底：复用候选窗（不理想但可用）
        };
        let win2 = match conn.generate_id() {
            Ok(v) => v,
            Err(_) => return self.win,
        };
        let gc2 = match conn.generate_id() {
            Ok(v) => v,
            Err(_) => return self.win,
        };
        let cmap = match conn.generate_id() {
            Ok(v) => v,
            Err(_) => return self.win,
        };
        if check_void!(
            conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
            "create_colormap2"
        )
        .is_none()
        {
            return self.win;
        }
        let aux = CreateWindowAux::new()
            .colormap(cmap)
            .border_pixel(0)
            // 必须与候选窗一致：override-redirect 不参与焦点管理——
            // 否则点击设置窗会夺走 X 焦点，关闭后焦点落空（编辑器失焦
            // 打字无反应，且与哪套 IM 无关）
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW,
            );
        if check_void!(
            conn.create_window(
                32,
                win2,
                screen.root,
                200,
                500,
                (640.0 * super::ui_scale()).round() as u16,
                (480.0 * super::ui_scale()).round() as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                visual.visual_id,
                &aux,
            ),
            "create_window2"
        )
        .is_none()
        {
            return self.win;
        }
        if check_void!(conn.create_gc(gc2, win2, &CreateGCAux::new()), "create_gc2").is_none() {
            return self.win;
        }
        conn.flush().ok();
        self.win2 = Some(win2);
        self.gc2 = Some(gc2);
        win2
    }

    /// 惰性创建工具窗口（与设置窗同样 override-redirect：点击不夺 X 焦点，
    /// 否则插入的字符送不进宿主应用）。尺寸固定，位置由拖动记忆。
    /// 创建工具窗口：emoji=true 建表情窗（win 4），否则建符号窗（win 3）。
    /// 两者都是 override-redirect + 32 位视觉 + 不夺焦点。
    fn ensure_pane(&mut self, emoji: bool) -> u32 {
        if emoji {
            if let Some(w) = self.win5 {
                return w;
            }
        } else if let Some(w) = self.win4 {
            return w;
        }
        let conn = &self.conn;
        let screen = self.conn.setup().roots.first().unwrap().clone();
        let mut visual = None;
        for d in &screen.allowed_depths {
            if d.depth == 32 {
                for v in &d.visuals {
                    if v.class == VisualClass::TRUE_COLOR {
                        visual = Some(*v);
                        break;
                    }
                }
            }
        }
        let Some(visual) = visual else {
            eprintln!("heng-ui: 工具窗口未找到 32 位视觉");
            return self.win;
        };
        let (Ok(win_id), Ok(gc), Ok(cmap)) =
            (conn.generate_id(), conn.generate_id(), conn.generate_id())
        else {
            return self.win;
        };
        if check_void!(
            conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
            "create_colormap4"
        )
        .is_none()
        {
            return self.win;
        }
        let aux = CreateWindowAux::new()
            .colormap(cmap)
            .border_pixel(0)
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW,
            );
        let (cw, ch) = if emoji {
            (super::PANE_EMOJI.win_w, super::PANE_EMOJI.win_h)
        } else {
            (super::PANE_SYMBOLS.win_w, super::PANE_SYMBOLS.win_h)
        };
        if check_void!(
            conn.create_window(
                32,
                win_id,
                screen.root,
                420,
                180,
                (cw * super::ui_scale()).round() as u16,
                (ch * super::ui_scale()).round() as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                visual.visual_id,
                &aux,
            ),
            "create_window4"
        )
        .is_none()
        {
            return self.win;
        }
        if check_void!(conn.create_gc(gc, win_id, &CreateGCAux::new()), "create_gc4").is_none() {
            return self.win;
        }
        conn.flush().ok();
        if emoji {
            self.win5 = Some(win_id);
            self.gc5 = Some(gc);
        } else {
            self.win4 = Some(win_id);
            self.gc4 = Some(gc);
        }
        win_id
    }

    /// 惰性创建软键盘窗口（1028×344 逻辑px；override-redirect、不夺焦点）。
    /// 与工具窗一样是 32 位 ARGB + 独立 GC；事件走 win6 → tag 5。
    fn ensure_vkbd(&mut self) -> Option<u32> {
        if let Some(w) = self.win6 {
            return Some(w);
        }
        let conn = &self.conn;
        let screen = self.conn.setup().roots.first().unwrap().clone();
        let mut visual = None;
        for d in &screen.allowed_depths {
            if d.depth == 32 {
                for v in &d.visuals {
                    if v.class == VisualClass::TRUE_COLOR {
                        visual = Some(*v);
                        break;
                    }
                }
            }
        }
        let Some(visual) = visual else {
            eprintln!("heng-ui: 软键盘窗口未找到 32 位视觉");
            return None;
        };
        let (Ok(win_id), Ok(gc), Ok(cmap)) =
            (conn.generate_id(), conn.generate_id(), conn.generate_id())
        else {
            return None;
        };
        if check_void!(
            conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
            "create_colormap6"
        )
        .is_none()
        {
            return None;
        }
        let aux = CreateWindowAux::new()
            .colormap(cmap)
            .border_pixel(0)
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW,
            );
        let scale = super::ui_scale();
        let cw = (super::VKBD_WIN_W * scale).round() as u16;
        let ch = (super::VKBD_WIN_H * scale).round() as u16;
        if check_void!(
            conn.create_window(
                32,
                win_id,
                screen.root,
                420,
                640,
                cw,
                ch,
                0,
                WindowClass::INPUT_OUTPUT,
                visual.visual_id,
                &aux,
            ),
            "create_window6"
        )
        .is_none()
        {
            return None;
        }
        if check_void!(conn.create_gc(gc, win_id, &CreateGCAux::new()), "create_gc6").is_none() {
            return None;
        }
        conn.flush().ok();
        self.win6 = Some(win_id);
        self.gc6 = Some(gc);
        Some(win_id)
    }

    /// 惰性创建截图覆盖窗：全屏、32 位 ARGB、override-redirect、置顶。
    fn ensure_shot(&mut self) -> Option<u32> {
        if let Some(w) = self.win7 {
            return Some(w);
        }
        let conn = &self.conn;
        let screen = self.conn.setup().roots.first().unwrap().clone();
        let mut visual = None;
        for d in &screen.allowed_depths {
            if d.depth == 32 {
                for v in &d.visuals {
                    if v.class == VisualClass::TRUE_COLOR {
                        visual = Some(*v);
                        break;
                    }
                }
            }
        }
        let Some(visual) = visual else {
            eprintln!("heng-ui: 截图窗口未找到 32 位视觉");
            return None;
        };
        let (Ok(win_id), Ok(gc), Ok(cmap)) =
            (conn.generate_id(), conn.generate_id(), conn.generate_id())
        else {
            return None;
        };
        if check_void!(
            conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
            "create_colormap7"
        )
        .is_none()
        {
            return None;
        }
        let aux = CreateWindowAux::new()
            .colormap(cmap)
            .border_pixel(0)
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW,
            );
        if check_void!(
            conn.create_window(
                32,
                win_id,
                screen.root,
                0,
                0,
                screen.width_in_pixels,
                screen.height_in_pixels,
                0,
                WindowClass::INPUT_OUTPUT,
                visual.visual_id,
                &aux,
            ),
            "create_window7"
        )
        .is_none()
        {
            return None;
        }
        if check_void!(conn.create_gc(gc, win_id, &CreateGCAux::new()), "create_gc7").is_none() {
            return None;
        }
        conn.flush().ok();
        self.win7 = Some(win_id);
        self.gc7 = Some(gc);
        Some(win_id)
    }

    /// 键盘捕获窗：1×1 的**普通（非 override-redirect）**窗口。
    ///
    /// 为什么需要它：Wayland 会话里合成器只把物理按键投给「活动窗口」，
    /// 而截图覆盖窗是 override-redirect，合成器不给焦点、X 侧 grab 也
    /// 收不到按键（XTest 能过是因为绕过了合成器）。把 1×1 普通窗口激活，
    /// 合成器就会把 XWayland 当活动客户端，按键经 X 焦点送到这里。
    fn ensure_keywin(&mut self) -> Option<u32> {
        if let Some(w) = self.win8 {
            return Some(w);
        }
        let screen = self.conn.setup().roots.first()?.clone();
        let mut visual = None;
        for d in &screen.allowed_depths {
            if d.depth == 32 {
                for v in &d.visuals {
                    if v.class == VisualClass::TRUE_COLOR {
                        visual = Some(*v);
                        break;
                    }
                }
            }
        }
        let Some(visual) = visual else {
            return None;
        };
        let (Ok(win_id), Ok(cmap)) = (self.conn.generate_id(), self.conn.generate_id()) else {
            return None;
        };
        if check_void!(
            self.conn
                .create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
            "create_colormap8"
        )
        .is_none()
        {
            return None;
        }
        let aux = CreateWindowAux::new()
            .colormap(cmap)
            .background_pixel(0) // 全透明，1×1 不挡画面
            .border_pixel(0)
            .event_mask(
                EventMask::KEY_PRESS | EventMask::KEY_RELEASE | EventMask::FOCUS_CHANGE,
            );
        if check_void!(
            self.conn.create_window(
                32,
                win_id,
                screen.root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                visual.visual_id,
                &aux,
            ),
            "create_window8"
        )
        .is_none()
        {
            return None;
        }
        let _ = self.conn.change_property8(
            PropMode::REPLACE,
            win_id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"heng-shot-key",
        );
        self.conn.flush().ok();
        self.win8 = Some(win_id);
        Some(win_id)
    }

    /// 开关键盘捕获窗：mapped 时激活它（拿按键），关闭时收回焦点。
    fn shot_key_window(&mut self, on: bool) {
        if on {
            let Some(w) = self.ensure_keywin() else {
                return;
            };
            if self.mapped8 {
                return;
            }
            let _ = self.conn.map_window(w);
            self.conn.flush().ok();
            let root = self
                .conn
                .setup()
                .roots
                .first()
                .map(|s| s.root)
                .unwrap_or(0);
            let atom = self
                .conn
                .intern_atom(true, b"_NET_ACTIVE_WINDOW")
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.atom)
                .unwrap_or(0);
            if atom != 0 {
                let ev = ClientMessageEvent::new(32, w, atom, [1u32, 0, 0, 0, 0]);
                let _ = self.conn.send_event(
                    false,
                    root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    ev,
                );
            }
            let _ = self
                .conn
                .set_input_focus(InputFocus::PARENT, w, x11rb::CURRENT_TIME);
            self.conn.flush().ok();
            self.mapped8 = true;
            super::ui_log("shot: 键盘捕获窗已激活");
        } else if self.mapped8 {
            if let Some(w) = self.win8 {
                let _ = self.conn.unmap_window(w);
            }
            self.conn.flush().ok();
            self.mapped8 = false;
            super::ui_log("shot: 键盘捕获窗已收回");
        }
    }

    /// 按窗口 XID 查找对应 GC（找不到退回候选窗默认 GC）。
    fn gc_for(&self, win: u32) -> u32 {
        [
            (self.win2, self.gc2),
            (self.win3, self.gc3),
            (self.win4, self.gc4),
            (self.win5, self.gc5),
            (self.win6, self.gc6),
            (self.win7, self.gc7),
        ]
        .into_iter()
        .find_map(|(w, g)| (w == Some(win)).then_some(g).flatten())
        .unwrap_or(self.gc)
    }

    /// 按窗口 XID 定位对应的映射状态位（软键盘 / 截图覆盖窗各自独立，不能落到候选窗）。
    fn mapped_slot_mut(&mut self, win: u32) -> &mut bool {
        if self.win2 == Some(win) {
            &mut self.mapped2
        } else if self.win3 == Some(win) {
            &mut self.mapped3
        } else if self.win4 == Some(win) {
            &mut self.mapped4
        } else if self.win5 == Some(win) {
            &mut self.mapped5
        } else if self.win6 == Some(win) {
            &mut self.mapped6
        } else if self.win7 == Some(win) {
            &mut self.mapped7
        } else {
            &mut self.mapped
        }
    }

    /// 需要记录宽度（用于标题拖动带排除区）的窗口槽位。
    fn width_slot_mut(&mut self, win: u32) -> Option<&mut u32> {
        if self.win2 == Some(win) {
            Some(&mut self.win2_w)
        } else if self.win4 == Some(win) {
            Some(&mut self.win4_w)
        } else if self.win5 == Some(win) {
            Some(&mut self.win5_w)
        } else if self.win6 == Some(win) {
            Some(&mut self.win6_w)
        } else {
            None
        }
    }

    /// 事件窗口 XID → 逻辑窗口 tag（未登记窗口返回 None）。
    fn event_tag(&self, ev_win: u32) -> Option<u8> {
        if ev_win == self.win {
            return Some(0);
        }
        [
            (self.win2, 1u8),
            (self.win4, 3),
            (self.win5, 4),
            (self.win6, 5),
            (self.win7, 6),
            (self.win8, 6),
        ]
        .into_iter()
        .find_map(|(w, tag)| (w == Some(ev_win)).then_some(tag))
    }

    fn configure(&mut self, win: u32, x: i32, y: i32, w: u32, h: u32) {
        if let Some(slot) = self.width_slot_mut(win) {
            *slot = w;
        }
        let aux = ConfigureWindowAux::new().x(x).y(y).width(w as u32).height(h as u32);
        let _ = match self.conn.configure_window(win, &aux) {
            Ok(c) => c.check(),
            Err(_) => Err(x11rb::errors::ReplyError::ConnectionError(
                x11rb::errors::ConnectionError::UnknownError,
            )),
        };
        self.conn.flush().ok();
    }

    fn set_mapped(&mut self, win: u32, mapped: bool) {
        if *self.mapped_slot_mut(win) == mapped {
            return;
        }
        let result = if mapped {
            self.conn.map_window(win).map(|c| c.check()).unwrap_or_else(|e| Err(e.into()))
        } else {
            self.conn.unmap_window(win).map(|c| c.check()).unwrap_or_else(|e| Err(e.into()))
        };
        if result.is_ok() {
            *self.mapped_slot_mut(win) = mapped;
        }
        self.conn.flush().ok();
    }

    fn blit(&mut self, win: u32, buf: &[Argb], w: u32, h: u32) {
        self.blit_rows(win.into(), buf, w, h, 0, h);
    }

    fn blit_rows(&mut self, win: u32, buf: &[Argb], w: u32, h: u32, y_start: u32, y_end: u32) {
        let y0 = y_start.min(h);
        let y1 = y_end.min(h);
        if y0 >= y1 || w == 0 {
            return;
        }
        let gc = self.gc_for(win);
        let px_start = (y0 as usize).saturating_mul(w as usize);
        let px_end = (y1 as usize).saturating_mul(w as usize).min(buf.len());
        if px_start >= px_end {
            return;
        }
        // Argb 为 #[repr(C)] { b, g, r, a }，内存序就是预乘 BGRA，零拷贝只传脏行区间。
        let data = Argb::as_bgra_bytes(&buf[px_start..px_end]);
        let result = self
            .conn
            .put_image(
                ImageFormat::Z_PIXMAP,
                win,
                gc,
                w as u16,
                (y1 - y0) as u16,
                0,
                y0 as i16,
                0,
                32,
                data,
            )
            .map(|c| c.check())
            .unwrap_or_else(|e| Err(e.into()));
        if let Err(e) = &result {
            eprintln!("heng-ui: put_image 失败: {e:?}");
        }
        self.conn.flush().ok();
    }

    fn poll_events(&mut self, sink: &mut dyn FnMut(u8, WindowEvent)) {
        while let Some(event) = self.conn.poll_for_event().unwrap_or(None) {
            // 按接收窗口分流：候选窗 / 设置窗口
            let ev_win = match &event {
                Event::MotionNotify(m) => m.event,
                Event::ButtonPress(b) => b.event,
                Event::ButtonRelease(b) => b.event,
                Event::LeaveNotify(l) => l.event,
                Event::KeyPress(k) => k.event,
                _ => 0,
            };
            if let Event::KeyPress(k) = &event {
                let root = self
                    .conn
                    .setup()
                    .roots
                    .first()
                    .map(|s| s.root)
                    .unwrap_or(0);
                if self.shot_keys && k.event == root {
                    self.shot_key =
                        Some((k.detail, k.state.contains(KeyButMask::SHIFT)));
                    continue;
                }
            }
            let Some(tag) = self.event_tag(ev_win) else {
                continue;
            };
            match event {
                Event::MotionNotify(m) => {
                    // 拖拽中：指针事件只用于移动窗口，不透传给 UI
                    if tag == 6 {
                        if let Some((sx, sy, wx, wy)) = self.drag7 {
                            let nx = wx + (m.root_x as i32 - sx);
                            let ny = wy + (m.root_y as i32 - sy);
                            let aux = ConfigureWindowAux::new().x(nx).y(ny);
                            let _ = self
                                .conn
                                .configure_window(self.win7.unwrap_or(self.win), &aux);
                            self.conn.flush().ok();
                            continue;
                        }
                    }
                    if tag == 3 || tag == 4 || tag == 5 {
                        let (drag, win) = if tag == 5 {
                            (self.drag6, self.win6)
                        } else if tag == 4 {
                            (self.drag5, self.win5)
                        } else {
                            (self.drag4, self.win4)
                        };
                        if let Some((sx, sy, wx, wy)) = drag {
                            let nx = wx + (m.root_x as i32 - sx);
                            let ny = wy + (m.root_y as i32 - sy);
                            // 工具窗拖动：同步候选窗用的屏幕位置（tag 4 = 表情窗）
                            if tag == 3 || tag == 4 {
                                super::PANE_SCREEN_POS.lock_unpoisoned()
                                    [if tag == 4 { 1 } else { 0 }] = (nx, ny);
                            }
                            let aux = ConfigureWindowAux::new().x(nx).y(ny);
                            let _ = self.conn.configure_window(win.unwrap_or(self.win), &aux);
                            self.conn.flush().ok();
                            continue;
                        }
                    }
                    if let Some((sx, sy, wx, wy)) = self.drag2 {
                        let nx = wx + (m.root_x as i32 - sx);
                        let ny = wy + (m.root_y as i32 - sy);
                        let aux = ConfigureWindowAux::new().x(nx).y(ny);
                        let _ = self.conn.configure_window(
                            self.win2.unwrap_or(self.win),
                            &aux,
                        );
                        self.conn.flush().ok();
                        continue;
                    }
                    sink(tag, WindowEvent::PointerMoved {
                        position: LogicalPosition::new(m.event_x as f32, m.event_y as f32),
                    });
                }
                Event::KeyPress(k) => {
                    if tag == 6 {
                        // 36 = Return，9 = Esc；文字编辑时还要转字符
                        self.shot_key =
                            Some((k.detail, k.state.contains(KeyButMask::SHIFT)));
                    }
                }
                Event::ButtonPress(b) => {
                    if tag == 6 && b.detail == 3 {
                        // 右键取消（对齐 macOS 右键取消）
                        self.shot_key = Some((9, false));
                        continue;
                    }
                    // 滚轮：4/5 垂直（上/下），6/7 水平（左/右），每 notch 50 逻辑px
                    if (4..=7).contains(&b.detail) {
                        let (dx, dy) = match b.detail {
                            4 => (0.0, 50.0),
                            5 => (0.0, -50.0),
                            6 => (-50.0, 0.0),
                            _ => (50.0, 0.0),
                        };
                        sink(tag, WindowEvent::PointerScrolled {
                            position: LogicalPosition::new(
                                b.event_x as f32,
                                b.event_y as f32,
                            ),
                            delta_x: dx,
                            delta_y: dy,
                        });
                        continue;
                    }
                    // 设置窗顶部拖动带（镜像 Windows WM_NCHITTEST 语义：
                    // 顶部 48 逻辑px，左导航列与 × 按钮区除外）
                    if b.detail == 1 && tag == 1 && self.drag2.is_none() {
                        let scale = super::ui_scale();
                        let top = (48.0 * scale).round() as i32;
                        let nav_w = (148.0 * scale).round() as i32;
                        let excl_x = self.win2_w as i32 - (40.0 * scale).round() as i32;
                        let (ex, ey) = (b.event_x as i32, b.event_y as i32);
                        if ey < top && ex > nav_w && ex < excl_x {
                            // 抓住指针：拖动期间即使指针移出窗口也持续收到事件
                            let grab = self.conn.grab_pointer(
                                true,
                                b.event,
                                EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                                GrabMode::ASYNC,
                                GrabMode::ASYNC,
                                x11rb::NONE,
                                x11rb::NONE,
                                x11rb::CURRENT_TIME,
                            );
                            if let Ok(cookie) = grab {
                                if let Ok(reply) = cookie.reply() {
                                    if reply.status != GrabStatus::SUCCESS {
                                        eprintln!("heng-ui: 拖动 grab 失败: {:?}", reply.status);
                                    }
                                }
                            }
                            // 窗口当前位置 = root 指针坐标 - 窗口内坐标
                            self.drag2 = Some((
                                b.root_x as i32,
                                b.root_y as i32,
                                b.root_x as i32 - b.event_x as i32,
                                b.root_y as i32 - b.event_y as i32,
                            ));
                            continue;
                        }
                    }
                    // 工具窗顶部拖动带（顶部 44 逻辑px；避开左侧 tab 栏
                    // 与右侧 ✕ 按钮，避免拖动吞掉点击）
                    if b.detail == 1 && (tag == 3 || tag == 4) {
                        let is_emoji = tag == 4;
                        let dragging = if is_emoji {
                            self.drag5.is_some()
                        } else {
                            self.drag4.is_some()
                        };
                        let win_w = if is_emoji { self.win5_w } else { self.win4_w };
                        let scale = super::ui_scale();
                        let top = (44.0 * scale).round() as i32;
                        // 顶栏只有标题与 ✕，右边留出关闭按钮宽度即可
                        let excl_x = win_w as i32 - (40.0 * scale).round() as i32;
                        let (ex, ey) = (b.event_x as i32, b.event_y as i32);
                        if !dragging && ey < top && ex < excl_x {
                            let grab = self.conn.grab_pointer(
                                true,
                                b.event,
                                EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                                GrabMode::ASYNC,
                                GrabMode::ASYNC,
                                x11rb::NONE,
                                x11rb::NONE,
                                x11rb::CURRENT_TIME,
                            );
                            if let Ok(cookie) = grab {
                                if let Ok(reply) = cookie.reply() {
                                    if reply.status != GrabStatus::SUCCESS {
                                        eprintln!("heng-ui: 工具窗拖动 grab 失败: {:?}", reply.status);
                                    }
                                }
                            }
                            let st = (
                                b.root_x as i32,
                                b.root_y as i32,
                                b.root_x as i32 - ex,
                                b.root_y as i32 - ey,
                            );
                            if is_emoji {
                                self.drag5 = Some(st);
                            } else {
                                self.drag4 = Some(st);
                            }
                            continue;
                        }
                    }
                    if b.detail == 1 {
                        sink(tag, WindowEvent::PointerPressed {
                            position: LogicalPosition::new(b.event_x as f32, b.event_y as f32),
                            button: slint::platform::PointerEventButton::Left,
                        });
                    }
                }
                Event::ButtonRelease(b) if b.detail == 1 => {
                    if self.drag2.is_some()
                        || self.drag4.is_some()
                        || self.drag5.is_some()
                        || self.drag6.is_some()
                        || self.drag7.is_some()
                    {
                        self.drag2 = None;
                        self.drag4 = None;
                        self.drag5 = None;
                        self.drag6 = None;
                        self.drag7 = None;
                        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
                        self.conn.flush().ok();
                        continue;
                    }
                    sink(tag, WindowEvent::PointerReleased {
                        position: LogicalPosition::new(b.event_x as f32, b.event_y as f32),
                        button: slint::platform::PointerEventButton::Left,
                    });
                }
                Event::LeaveNotify(_) => {
                    sink(tag, WindowEvent::PointerExited);
                }
                _ => {}
            }
        }
    }
}

impl UiBackend for XWindow {
    fn configure(&mut self, win: u8, x: i32, y: i32, w: u32, h: u32) {
        if win == 2 {
            let win_id = self.ensure_letters();
            return XWindow::configure(self, win_id, x, y, w, h);
        }
        if win == 3 || win == 4 {
            let emoji = win == 4;
            // 记下窗口当前位置：搜索框候选窗按它换算绝对坐标（拖动后也会更新）
            super::PANE_SCREEN_POS.lock_unpoisoned()[if emoji { 1 } else { 0 }] = (x, y);
            let win_id = self.ensure_pane(emoji);
            let (cw, ch) = if emoji {
                (super::PANE_EMOJI.win_w, super::PANE_EMOJI.win_h)
            } else {
                (super::PANE_SYMBOLS.win_w, super::PANE_SYMBOLS.win_h)
            };
            let w = (cw * super::ui_scale()).round() as u32;
            let h = (ch * super::ui_scale()).round() as u32;
            return XWindow::configure(self, win_id, x, y, w, h);
        }
        if win == 5 {
            if let Some(win_id) = self.ensure_vkbd() {
                XWindow::configure(self, win_id, x, y, w, h);
            }
            return;
        }
        if win == 6 {
            if let Some(win_id) = self.ensure_shot() {
                XWindow::configure(self, win_id, x, y, w, h);
            }
            return;
        }
        let w = if win == 1 {
            self.ensure_set();
            (640.0 * super::ui_scale()).round() as u32
        } else {
            w
        };
        let h = if win == 1 {
            (480.0 * super::ui_scale()).round() as u32
        } else {
            h
        };
        let win_id = if win == 1 {
            self.win2.unwrap_or(self.win)
        } else {
            self.win
        };
        XWindow::configure(self, win_id, x, y, w, h)
    }
    fn set_mapped(&mut self, win: u8, mapped: bool) {
        if win == 6 {
            if let Some(win_id) = self.ensure_shot() {
                // 注意：这里**不能**用 .check()/.reply() 做同步等待。之前用
                // XGrabKeyboard + reply() 抓整个键盘，一旦别的客户端正持有
                // 键盘 grab，请求会被挂住，UI 线程直接卡死 → 全屏覆盖窗
                // 关不掉（真实事故）。改成只对 Return/Esc 做被动抓取，
                // 且全程 fire-and-forget。
                if mapped {
                    let _ = self.conn.map_window(win_id);
                    let aux = ConfigureWindowAux::new()
                        .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE);
                    let _ = self.conn.configure_window(win_id, &aux);
                    let root = self
                        .conn
                        .setup()
                        .roots
                        .first()
                        .map(|s| s.root)
                        .unwrap_or(0);
                    // 逐个键位被动抓取（不能用 AnyKey：fcitx5 自己
                    // 占着全局热键，整把抓会 BadAccess 失败，连 Esc 都收
                    // 不到）。回车/Esc/方向键 + 尺寸输入的数码键/退格/Tab
                    // 都走 poll_events 统一收口，不需要真实键盘焦点。
                    for key in Self::SHOT_KEYS {
                        let _ = self.conn.grab_key(
                            false,
                            root,
                            ModMask::ANY,
                            key,
                            GrabMode::ASYNC,
                            GrabMode::ASYNC,
                        );
                    }
                    self.shot_keys = true;
                } else {
                    let _ = self.conn.unmap_window(win_id);
                    let root = self
                        .conn
                        .setup()
                        .roots
                        .first()
                        .map(|s| s.root)
                        .unwrap_or(0);
                    for key in Self::SHOT_KEYS {
                        let _ = self.conn.ungrab_key(key, root, ModMask::ANY);
                    }
                    self.shot_keys = false;
                }
                self.mapped7 = mapped;
                self.conn.flush().ok();
            }
            return;
        }
        if win == 5 {
            if let Some(win_id) = self.ensure_vkbd() {
                XWindow::set_mapped(self, win_id, mapped);
            }
            return;
        }
        let win_id = match win {
            1 => self.ensure_set(),
            2 => self.ensure_letters(),
            3 => self.ensure_pane(false),
            4 => self.ensure_pane(true),
            _ => self.win,
        };
        XWindow::set_mapped(self, win_id, mapped)
    }
    fn blit(&mut self, win: u8, buf: &[Argb], w: u32, h: u32) {
        self.blit_rows(win.into(), buf, w, h, 0, h);
    }
    fn blit_rows(&mut self, win: u8, buf: &[Argb], w: u32, h: u32, y_start: u32, y_end: u32) {
        if win == 6 {
            if let Some(win_id) = self.ensure_shot() {
                XWindow::blit_rows(self, win_id, buf, w, h, y_start, y_end);
            }
            return;
        }
        if win == 5 {
            if let Some(win_id) = self.ensure_vkbd() {
                XWindow::blit_rows(self, win_id, buf, w, h, y_start, y_end);
            }
            return;
        }
        let win_id = match win {
            1 => self.ensure_set(),
            2 => self.ensure_letters(),
            3 => self.ensure_pane(false),
            4 => self.ensure_pane(true),
            _ => self.win,
        };
        XWindow::blit_rows(self, win_id, buf, w, h, y_start, y_end)
    }
    /// 软键盘拖动：Slint 背景层（键以外区域）按下时发 VkbdDrag。
    /// 与工具窗不同，这里没有固定标题带 —— 键区以外的任何位置都能拖。
    fn begin_drag(&mut self, win: u8) {
        // win 5 = 软键盘；win 6 = 取字面板（覆盖窗缩小后）
        let (target, slot) = if win == 5 {
            (self.win6, 0)
        } else if win == 6 {
            (self.win7, 1)
        } else {
            return;
        };
        let Some(w) = target else { return };
        let root = self
            .conn
            .setup()
            .roots
            .first()
            .map(|s| s.root)
            .unwrap_or(0);
        let (mut wx, mut wy) = (0i32, 0i32);
        if let Ok(cookie) = self.conn.translate_coordinates(w, root, 0, 0) {
            if let Ok(reply) = cookie.reply() {
                wx = reply.dst_x as i32;
                wy = reply.dst_y as i32;
            }
        }
        if let Ok(cookie) = self.conn.query_pointer(w) {
            if let Ok(reply) = cookie.reply() {
                let st = (
                    reply.root_x as i32,
                    reply.root_y as i32,
                    wx,
                    wy,
                );
                if slot == 1 {
                    self.drag7 = Some(st);
                } else {
                    self.drag6 = Some(st);
                }
            }
        }
        let _ = self
            .conn
            .grab_pointer(
                true,
                w,
                EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .map(|c| c.reply());
        self.conn.flush().ok();
    }
    fn poll_events(&mut self, sink: &mut dyn FnMut(u8, WindowEvent)) {
        XWindow::poll_events(self, sink)
    }
    fn take_shot_key(&mut self) -> Option<(u8, bool)> {
        self.shot_key.take()
    }
    fn grab_kbd(&mut self, on: bool) {
        let Some(w) = self.ensure_shot() else { return };
        let root = self
            .conn
            .setup()
            .roots
            .first()
            .map(|s| s.root)
            .unwrap_or(0);
        if on {
            // Wayland 会话下 XWayland 的键盘抓取常常不生效，必须先把
            // X 输入焦点抢到覆盖窗，合成器才会把按键投过来。
            // 先记下原来的焦点窗口，结束时还回去。
            if let Ok(c) = self.conn.get_input_focus() {
                if let Ok(r) = c.reply() {
                    if r.focus != 0 && r.focus != 1 {
                        self.prev_focus = r.focus;
                    }
                }
            }
            let _ = self
                .conn
                .set_input_focus(InputFocus::PARENT, w, x11rb::CURRENT_TIME);
            // 只发请求不等回复：同步等 grab 回复曾在别的客户端持有键盘时把 UI 线程挂死
            let _ = self.conn.grab_keyboard(
                false,
                w,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            );
        } else {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            // 焦点还给原来的窗口（PointerRoot 在 XWayland 下不可靠，
            // 会导致关掉截图后应用收不到键盘）
            // 原来的焦点窗口可能已经销毁：确认还映射着再还回去
            let mut back = self.prev_focus;
            if back != 0 {
                if let Ok(c) = self.conn.get_window_attributes(back) {
                    match c.reply() {
                        Ok(a) if a.map_state == MapState::VIEWABLE => {}
                        _ => back = 0,
                    }
                } else {
                    back = 0;
                }
            }
            if back != 0 {
                let _ = self.conn.set_input_focus(
                    InputFocus::PARENT,
                    back,
                    x11rb::CURRENT_TIME,
                );
            } else {
                let _ = self.conn.set_input_focus(
                    InputFocus::POINTER_ROOT,
                    root,
                    x11rb::CURRENT_TIME,
                );
            }
        }
        self.conn.flush().ok();
    }
    fn focus_window_by_name(&mut self, name: &str) -> bool {
        use x11rb::protocol::xproto::AtomEnum;
        if self.net_wm_name == 0 {
            self.net_wm_name = self
                .conn
                .intern_atom(true, b"_NET_WM_NAME")
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.atom)
                .unwrap_or(0);
        }
        let root = match self.conn.setup().roots.first() {
            Some(s) => s.root,
            None => return false,
        };
        let mut queue = vec![root];
        for _ in 0..400 {
            let Some(w) = queue.pop() else { break };
            // 名称：优先 _NET_WM_NAME(UTF8)，退回 WM_NAME
            let mut title: Option<String> = None;
            if self.net_wm_name != 0 {
                let utf8 = self.conn.intern_atom(false, b"UTF8_STRING").ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| r.atom)
                    .unwrap_or(0);
                if let Ok(c) =
                    self.conn.get_property(false, w, self.net_wm_name, utf8, 0, 256)
                {
                    if let Ok(r) = c.reply() {
                        if !r.value.is_empty() {
                            title = Some(String::from_utf8_lossy(&r.value).to_string());
                        }
                    }
                }
            }
            if title.is_none() {
                if let Ok(c) = self.conn.get_property(
                    false,
                    w,
                    AtomEnum::WM_NAME,
                    AtomEnum::STRING,
                    0,
                    256,
                ) {
                    if let Ok(r) = c.reply() {
                        if !r.value.is_empty() {
                            title = Some(String::from_utf8_lossy(&r.value).to_string());
                        }
                    }
                }
            }
            if let Some(t) = title {
                if t.contains(name) {
                    // Wayland 会话下 set_input_focus 往往被合成器忽略，
                    // 必须走 EWMH 的 _NET_ACTIVE_WINDOW 请求让 mutter 激活它
                    let atom = |n: &[u8]| -> u32 {
                        self.conn
                            .intern_atom(true, n)
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .map(|r| r.atom)
                            .unwrap_or(0)
                    };
                    let active = atom(b"_NET_ACTIVE_WINDOW");
                    if active != 0 {
                        let data = [2u32, x11rb::CURRENT_TIME, 0, 0, 0];
                        let ev = x11rb::protocol::xproto::ClientMessageEvent::new(
                            32, w, active, data,
                        );
                        let _ = self.conn.send_event(
                            false,
                            root,
                            x11rb::protocol::xproto::EventMask::SUBSTRUCTURE_REDIRECT
                                | x11rb::protocol::xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                            ev,
                        );
                    }
                    let _ = self.conn
                        .set_input_focus(InputFocus::PARENT, w, x11rb::CURRENT_TIME);
                    self.conn.flush().ok();
                    return true;
                }
            }
            if let Ok(c) = self.conn.query_tree(w) {
                if let Ok(r) = c.reply() {
                    queue.extend(r.children);
                }
            }
        }
        false
    }
    fn shot_key_window(&mut self, on: bool) {
        XWindow::shot_key_window(self, on);
    }
    fn key_char(&mut self, code: u8, shift: bool) -> Option<char> {
        if self.keymap.is_empty() {
            let setup = self.conn.setup();
            let min = setup.min_keycode;
            let max = setup.max_keycode;
            let n = max.saturating_sub(min) as usize + 1;
            if let Ok(cookie) = self.conn.get_keyboard_mapping(min, n as u8) {
                if let Ok(reply) = cookie.reply() {
                    if n > 0 && !reply.keysyms.is_empty() {
                        self.keymap = reply.keysyms;
                        self.keymap_min = min as usize;
                        self.keymap_per = (self.keymap.len() / n).max(1);
                    }
                }
            }
        }
        if self.keymap.is_empty() {
            return None;
        }
        let idx = (code as usize).checked_sub(self.keymap_min)? * self.keymap_per
            + usize::from(shift);
        let ks = *self.keymap.get(idx)?;
        if (0x20..=0x7e).contains(&ks) {
            return Some(ks as u8 as char);
        }
        // 小键盘数字（NumLock 开）：XK_KP_0=0xFFB0 .. XK_KP_9=0xFFB9
        if (0xFFB0..=0xFFB9).contains(&ks) {
            return char::from_u32('0' as u32 + (ks - 0xFFB0));
        }
        if ks >= 0x0100_0000 {
            return char::from_u32(ks - 0x0100_0000);
        }
        None
    }
}
