//! Windows 跨设备剪贴板双向桥接（内嵌于 `heng_core.dll`，Weasel 无需改 C++ 源码）。
//!
//! 原理：
//! - 独立后台线程创建不可见 `HWND_MESSAGE` 消息窗，调用 `AddClipboardFormatListener`
//!   零轮询事件驱动监听 `WM_CLIPBOARDUPDATE`（Vista / Win7 / Win10 / Win11 原生支持）。
//! - 仅当云同步已登录且开启剪贴板同步并设置了本地加密口令时才读剪贴板，未启用时零开销。
//! - 隐私保护：过滤 Windows 官方隐私/密码管理器剪贴板标记
//!   （`ExcludeClipboardContentFromMonitorProcessing`、`Clipboard Viewer Ignore`、
//!   `CanIncludeInClipboardHistory == 0`、`CanUploadToCloudClipboard == 0`）。
//! - 远端到达回调通过 `PostMessageW(hwnd, WM_HENG_SET_CLIP)` 切回消息窗线程写入
//!   `CF_UNICODETEXT`，并在 `CloseClipboard()` 后立刻记录 `GetClipboardSequenceNumber()`
//!   防止回环。

/// UTF-8 → 带 NUL 终止符的 UTF-16 缓冲（供 `CF_UNICODETEXT` 与 Win32 宽串 API 使用）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn encode_utf16_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 从定长 UTF-16 切片（受 `GlobalSize` 上界保护）解码到首个 NUL 之前的文本。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn decode_utf16_nul_bounded(buf: &[u16]) -> String {
    let end = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Windows 10/11 `CanIncludeInClipboardHistory` / `CanUploadToCloudClipboard` 标志：
/// 内容为 4 字节小端 `DWORD`，值为 `0` 表示明确禁止历史记录或云同步。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn dword_disallows_sync(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == 0
}

#[cfg(target_os = "windows")]
mod win_impl {
    use super::{decode_utf16_nul_bounded, dword_disallows_sync, encode_utf16_nul};
    use crate::LockExt;
    use std::ffi::{c_void, CStr};
    use std::os::raw::c_char;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, PostMessageW, RegisterClassW,
        TranslateMessage, MSG, WNDCLASSW,
    };

    const HWND_MESSAGE: HWND = (-3isize) as HWND;
    const WM_CLIPBOARDUPDATE: u32 = 0x031D;
    const WM_APP: u32 = 0x8000;
    const WM_HENG_SET_CLIP: u32 = WM_APP + 1;
    const WM_HENG_STOP: u32 = WM_APP + 2;
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const MAX_CLIP_UTF8_BYTES: usize = 256 * 1024;
    const MAX_CLIP_UTF16_BYTES: usize = 1024 * 1024;

    #[link(name = "user32")]
    extern "system" {
        fn GetMessageW(lpmsg: *mut MSG, hwnd: HWND, min: u32, max: u32) -> i32;
        fn DestroyWindow(hwnd: HWND) -> i32;
        fn PostQuitMessage(exit_code: i32);
        fn AddClipboardFormatListener(hwnd: HWND) -> i32;
        fn RemoveClipboardFormatListener(hwnd: HWND) -> i32;
        fn GetClipboardSequenceNumber() -> u32;
        fn OpenClipboard(hwnd_new_owner: HWND) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
        fn SetClipboardData(format: u32, hmem: *mut c_void) -> *mut c_void;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn RegisterClipboardFormatW(format_name: *const u16) -> u32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(hmem: *mut c_void) -> i32;
        fn GlobalFree(hmem: *mut c_void) -> *mut c_void;
        fn GlobalSize(hmem: *mut c_void) -> usize;
    }

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }

    #[derive(Clone, Copy)]
    struct SensitiveFormats {
        exclude_monitor: u32,
        viewer_ignore: u32,
        can_history: u32,
        can_cloud: u32,
    }

    static STARTED: AtomicBool = AtomicBool::new(false);
    static WRITING_REMOTE: AtomicBool = AtomicBool::new(false);
    static CLIP_HWND: AtomicUsize = AtomicUsize::new(0);
    static LAST_SEEN_SEQ: AtomicU32 = AtomicU32::new(0);
    static LAST_WRITTEN_SEQ: AtomicU32 = AtomicU32::new(0);
    static PENDING_REMOTE: Mutex<Option<String>> = Mutex::new(None);
    static PUSH_TX: Mutex<Option<mpsc::Sender<String>>> = Mutex::new(None);
    static SENSITIVE_FMTS: Mutex<Option<SensitiveFormats>> = Mutex::new(None);

    fn sensitive_formats() -> SensitiveFormats {
        let mut guard = SENSITIVE_FMTS.lock_unpoisoned();
        if let Some(f) = *guard {
            return f;
        }
        let reg = |name: &str| -> u32 {
            let w = encode_utf16_nul(name);
            unsafe { RegisterClipboardFormatW(w.as_ptr()) }
        };
        let f = SensitiveFormats {
            exclude_monitor: reg("ExcludeClipboardContentFromMonitorProcessing"),
            viewer_ignore: reg("Clipboard Viewer Ignore"),
            can_history: reg("CanIncludeInClipboardHistory"),
            can_cloud: reg("CanUploadToCloudClipboard"),
        };
        *guard = Some(f);
        f
    }

    unsafe fn open_clipboard_retry(owner: HWND, attempts: usize, delay_ms: u64) -> Option<ClipboardGuard> {
        for i in 0..attempts {
            if OpenClipboard(owner) != 0 {
                return Some(ClipboardGuard);
            }
            if i + 1 < attempts {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
        }
        None
    }

    unsafe fn is_sensitive_locked() -> bool {
        let f = sensitive_formats();
        if f.exclude_monitor != 0 && IsClipboardFormatAvailable(f.exclude_monitor) != 0 {
            return true;
        }
        if f.viewer_ignore != 0 && IsClipboardFormatAvailable(f.viewer_ignore) != 0 {
            return true;
        }
        for fmt in [f.can_history, f.can_cloud] {
            if fmt != 0 && IsClipboardFormatAvailable(fmt) != 0 {
                let hmem = GetClipboardData(fmt);
                if !hmem.is_null() {
                    let size = GlobalSize(hmem);
                    if size >= 4 {
                        let ptr = GlobalLock(hmem) as *const u8;
                        if !ptr.is_null() {
                            let bytes = std::slice::from_raw_parts(ptr, 4);
                            let disallow = dword_disallows_sync(bytes);
                            GlobalUnlock(hmem);
                            if disallow {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        false
    }

    unsafe fn read_clipboard_text(owner: HWND) -> Option<String> {
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
            return None;
        }
        let _guard = open_clipboard_retry(owner, 4, 12)?;
        if is_sensitive_locked() {
            return None;
        }
        let hmem = GetClipboardData(CF_UNICODETEXT);
        if hmem.is_null() {
            return None;
        }
        let byte_len = GlobalSize(hmem);
        if byte_len == 0 || byte_len > MAX_CLIP_UTF16_BYTES {
            return None;
        }
        let ptr = GlobalLock(hmem) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr, byte_len / 2);
        let text = decode_utf16_nul_bounded(slice);
        GlobalUnlock(hmem);
        if text.is_empty() || text.len() > MAX_CLIP_UTF8_BYTES {
            return None;
        }
        Some(text)
    }

    unsafe fn write_clipboard_text(owner: HWND, text: &str) -> bool {
        struct WriteFlag;
        impl Drop for WriteFlag {
            fn drop(&mut self) {
                WRITING_REMOTE.store(false, Ordering::SeqCst);
            }
        }
        WRITING_REMOTE.store(true, Ordering::SeqCst);
        let _wf = WriteFlag;

        let u16s = encode_utf16_nul(text);
        let byte_len = u16s.len() * 2;
        {
            let Some(_guard) = open_clipboard_retry(owner, 5, 15) else {
                return false;
            };
            EmptyClipboard();
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if hmem.is_null() {
                return false;
            }
            let dst = GlobalLock(hmem) as *mut u16;
            if dst.is_null() {
                GlobalFree(hmem);
                return false;
            }
            ptr::copy_nonoverlapping(u16s.as_ptr(), dst, u16s.len());
            GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                GlobalFree(hmem);
                return false;
            }
            // 成功调用 SetClipboardData 后内存所有权移交系统，不得 GlobalFree
        }
        // CloseClipboard 之后再取序列号，确保防回环精准匹配本次写入
        let seq = GetClipboardSequenceNumber();
        LAST_WRITTEN_SEQ.store(seq, Ordering::SeqCst);
        LAST_SEEN_SEQ.store(seq, Ordering::SeqCst);
        true
    }

    unsafe extern "system" fn clip_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CLIPBOARDUPDATE => {
                if WRITING_REMOTE.load(Ordering::SeqCst) {
                    return 0;
                }
                let seq = GetClipboardSequenceNumber();
                if seq == LAST_WRITTEN_SEQ.load(Ordering::SeqCst) {
                    return 0;
                }
                if seq == LAST_SEEN_SEQ.swap(seq, Ordering::SeqCst) {
                    return 0;
                }
                if !crate::sync::is_clipboard_sync_active() {
                    return 0;
                }
                if let Some(text) = read_clipboard_text(hwnd) {
                    if let Some(tx) = PUSH_TX.lock_unpoisoned().as_ref() {
                        let _ = tx.send(text);
                    }
                }
                0
            }
            WM_HENG_SET_CLIP => {
                let text = PENDING_REMOTE.lock_unpoisoned().take();
                if let Some(t) = text {
                    if !t.is_empty() {
                        let _ = write_clipboard_text(hwnd, &t);
                    }
                }
                0
            }
            WM_HENG_STOP => {
                RemoveClipboardFormatListener(hwnd);
                CLIP_HWND.store(0, Ordering::SeqCst);
                DestroyWindow(hwnd);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    extern "C" fn on_remote_clipboard(
        _ctx: *mut c_void,
        text: *const c_char,
        _dev: *const c_char,
        _plat: *const c_char,
    ) {
        if text.is_null() {
            return;
        }
        let Ok(s) = unsafe { CStr::from_ptr(text) }.to_str() else {
            return;
        };
        if s.is_empty() {
            return;
        }
        *PENDING_REMOTE.lock_unpoisoned() = Some(s.to_string());
        let raw = CLIP_HWND.load(Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(raw as HWND, WM_HENG_SET_CLIP, 0, 0);
            }
        }
    }

    pub fn ensure_started() {
        if STARTED.swap(true, Ordering::SeqCst) {
            return;
        }
        let (tx, rx) = mpsc::channel::<String>();
        *PUSH_TX.lock_unpoisoned() = Some(tx);

        // 独立推送线程：顺序发出加密上传，绝不阻塞 Win32 消息循环
        let _ = std::thread::Builder::new()
            .name("heng-clip-win-push".into())
            .spawn(move || {
                while let Ok(text) = rx.recv() {
                    let _ = crate::sync::clipboard_push(&text);
                }
            });

        // 隐藏消息窗线程：注册 AddClipboardFormatListener 并处理远端写入
        let _ = std::thread::Builder::new()
            .name("heng-clip-win".into())
            .spawn(|| unsafe {
                let hinst = GetModuleHandleW(ptr::null());
                let class = encode_utf16_nul("HengClipboardSyncMsgWin");
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(clip_wnd_proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: hinst,
                    hIcon: ptr::null_mut(),
                    hCursor: ptr::null_mut(),
                    hbrBackground: ptr::null_mut(),
                    lpszMenuName: ptr::null(),
                    lpszClassName: class.as_ptr(),
                };
                RegisterClassW(&wc);
                let hwnd = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    ptr::null_mut(),
                    hinst,
                    ptr::null(),
                );
                if hwnd.is_null() {
                    return;
                }
                CLIP_HWND.store(hwnd as usize, Ordering::SeqCst);
                LAST_SEEN_SEQ.store(GetClipboardSequenceNumber(), Ordering::SeqCst);
                AddClipboardFormatListener(hwnd);

                // 仅在宿主未注册自定义回调时自动挂接 Windows 内置回写处理器
                crate::sync::set_default_clipboard_handler(on_remote_clipboard, ptr::null_mut());

                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                RemoveClipboardFormatListener(hwnd);
                CLIP_HWND.store(0, Ordering::SeqCst);
            });
    }

    pub fn shutdown() {
        *PUSH_TX.lock_unpoisoned() = None;
        let raw = CLIP_HWND.load(Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(raw as HWND, WM_HENG_STOP, 0, 0);
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use win_impl::{ensure_started, shutdown};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_roundtrip_handles_cjk_emoji_and_embedded_nul() {
        let src = "衡输入法 Windows 剪贴板 🚀\r\n第二行";
        let enc = encode_utf16_nul(src);
        assert_eq!(*enc.last().unwrap(), 0);
        assert_eq!(decode_utf16_nul_bounded(&enc), src);

        // 缺少 NUL 终止符时也安全截断在缓冲区边界
        assert_eq!(decode_utf16_nul_bounded(&enc[..enc.len() - 1]), src);

        // 中途含 NUL 时停在首个 NUL
        let mut with_tail = encode_utf16_nul("abc");
        with_tail.extend_from_slice(&encode_utf16_nul("ignored"));
        assert_eq!(decode_utf16_nul_bounded(&with_tail), "abc");
    }

    #[test]
    fn dword_privacy_flag_detects_zero_only() {
        assert!(dword_disallows_sync(&0u32.to_le_bytes()));
        assert!(!dword_disallows_sync(&1u32.to_le_bytes()));
        assert!(!dword_disallows_sync(&[0, 0, 0])); // 不足 4 字节不误判
    }
}
