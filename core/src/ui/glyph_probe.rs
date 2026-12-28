//! 系统字体字形探测（macOS CoreText / Windows GDI）。

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_void};

    type CFStringRef = *const c_void;
    type CTFontRef = *const c_void;

    #[repr(C)]
    struct CFRange {
        location: isize,
        length: isize,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFStringCreateWithCharacters(
            alloc: *const c_void,
            chars: *const u16,
            len: isize,
        ) -> CFStringRef;
        fn CFStringGetCString(
            s: CFStringRef,
            buf: *mut c_char,
            size: isize,
            encoding: u32,
        ) -> bool;
        fn CFStringGetMaximumSizeForEncoding(len: isize, encoding: u32) -> isize;
        fn CFStringGetLength(s: CFStringRef) -> isize;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreText", kind = "framework")]
    extern "C" {
        fn CTFontCreateWithName(name: CFStringRef, size: f64, matrix: *const c_void) -> CTFontRef;
        fn CTFontCreateForString(font: CTFontRef, string: CFStringRef, range: CFRange)
            -> CTFontRef;
        fn CTFontCopyFamilyName(font: CTFontRef) -> CFStringRef;
        fn CTFontGetGlyphsForCharacters(
            font: CTFontRef,
            characters: *const u16,
            glyphs: *mut u16,
            count: usize,
        ) -> bool;
    }

    /// kCFStringEncodingUTF8
    const UTF8: u32 = 0x0800_0100;

    /// 首选字族：界面字族优先（观感统一），其余按覆盖率补。
    /// 都没有时再问系统（见 fallback_family）。
    const CANDIDATES: [&str; 3] = ["PingFang SC", "Apple Symbols", "Hiragino Sans"];

    thread_local! {
        static GLYPH_CACHE: RefCell<HashMap<(&'static str, char), bool>> = RefCell::new(HashMap::new());
        static FAMILY_CACHE: RefCell<HashMap<char, Option<&'static str>>> = RefCell::new(HashMap::new());
    }

    /// 该字符应该用哪个字族；None = 交回默认字族。
    pub fn family_for(ch: char) -> Option<&'static str> {
        if let Some(hit) = FAMILY_CACHE.with(|c| c.borrow().get(&ch).copied()) {
            return hit;
        }
        let got = pick(ch);
        FAMILY_CACHE.with(|c| c.borrow_mut().insert(ch, got));
        got
    }

    fn pick(ch: char) -> Option<&'static str> {
        for fam in CANDIDATES {
            if has_glyph(fam, ch) {
                return Some(fam);
            }
        }
        // 候选都不覆盖（如 〱〲 只在 Arial Unicode MS、〳〴 只在 Hiragino 的
        // 某些字重里）：直接问系统「这个字符该用哪个字体」，把它交给 Slint。
        let fam = fallback_family(ch)?;
        // 彩色 emoji 字体是 CBDT 位图，软渲染画不出来 —— 这类字符走雪碧图。
        if fam == "Apple Color Emoji" || fam == ".AppleColorEmojiUI" {
            return None;
        }
        // 系统级联走到头会落到 LastResort（豆腐块占位字体）：它「有字形」但
        // 画出来是占位符，而且 CoreText 会把它换成 Times New Roman。
        // 这种字符本机根本没有可用字形，直接交回默认字族（空白）。
        if fam.contains("LastResort") || fam.starts_with('.') {
            return None;
        }
        has_glyph(fam, ch).then_some(fam)
    }

    pub fn has_glyph(family: &'static str, ch: char) -> bool {
        if let Some(hit) = GLYPH_CACHE.with(|c| c.borrow().get(&(family, ch)).copied()) {
            return hit;
        }
        let got = query(family, ch);
        GLYPH_CACHE.with(|c| c.borrow_mut().insert((family, ch), got));
        got
    }

    fn query(family: &str, ch: char) -> bool {
        let Ok(name) = CString::new(family) else {
            return false;
        };
        // 用 UTF-16 喂 CoreText：代理对（BMP 外字符）要拆成两个 u16。
        let mut units = [0u16; 2];
        let n = ch.encode_utf16(&mut units).len();
        let mut glyphs = [0u16; 2];
        unsafe {
            let cf = CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), UTF8);
            if cf.is_null() {
                return false;
            }
            let font = CTFontCreateWithName(cf, 16.0, std::ptr::null());
            CFRelease(cf as *const c_void);
            if font.is_null() {
                return false;
            }
            let ok = CTFontGetGlyphsForCharacters(font, units.as_ptr(), glyphs.as_mut_ptr(), n);
            CFRelease(font as *const c_void);
            ok && glyphs[..n].iter().all(|&g| g != 0)
        }
    }

    /// 系统为这个字符挑的回退字族（CTFontCreateForString）。
    /// 名字泄漏成 'static：上限是「不同字族数」，进程内只增不减，可以接受。
    fn fallback_family(ch: char) -> Option<&'static str> {
        let mut units = [0u16; 2];
        let n = ch.encode_utf16(&mut units).len();
        let base_name = CString::new("Helvetica").ok()?;
        unsafe {
            let cf = CFStringCreateWithCharacters(std::ptr::null(), units.as_ptr(), n as isize);
            if cf.is_null() {
                return None;
            }
            let base_cf =
                CFStringCreateWithCString(std::ptr::null(), base_name.as_ptr(), UTF8);
            let base = if base_cf.is_null() {
                std::ptr::null()
            } else {
                let f = CTFontCreateWithName(base_cf, 16.0, std::ptr::null());
                CFRelease(base_cf as *const c_void);
                f
            };
            if base.is_null() {
                CFRelease(cf as *const c_void);
                return None;
            }
            let hit = CTFontCreateForString(
                base,
                cf,
                CFRange {
                    location: 0,
                    length: n as isize,
                },
            );
            CFRelease(cf as *const c_void);
            CFRelease(base as *const c_void);
            if hit.is_null() {
                return None;
            }
            let fam_ref = CTFontCopyFamilyName(hit);
            CFRelease(hit as *const c_void);
            if fam_ref.is_null() {
                return None;
            }
            let len = CFStringGetLength(fam_ref);
            let cap = CFStringGetMaximumSizeForEncoding(len, UTF8) + 1;
            let mut buf = vec![0 as c_char; cap.max(1) as usize];
            let ok = CFStringGetCString(fam_ref, buf.as_mut_ptr(), cap, UTF8);
            CFRelease(fam_ref as *const c_void);
            if !ok {
                return None;
            }
            let name = CStr::from_ptr(buf.as_ptr()).to_str().ok()?;
            Some(Box::leak(name.to_string().into_boxed_str()))
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateFontW, GetGlyphIndicesW, SelectObject, CLIP_DEFAULT_PRECIS,
        DEFAULT_CHARSET, DEFAULT_PITCH, DEFAULT_QUALITY, FW_NORMAL, GGI_MARK_NONEXISTING_GLYPHS,
        HDC, HGDIOBJ, OUT_DEFAULT_PRECIS,
    };

    thread_local! {
        static DCS: RefCell<HashMap<&'static str, (HDC, HGDIOBJ)>> = RefCell::new(HashMap::new());
        static CACHE: RefCell<HashMap<(&'static str, char), bool>> = RefCell::new(HashMap::new());
    }

    pub fn has_glyph(family: &'static str, ch: char) -> bool {
        if let Some(hit) = CACHE.with(|c| c.borrow().get(&(family, ch)).copied()) {
            return hit;
        }
        let got = query(family, ch);
        CACHE.with(|c| c.borrow_mut().insert((family, ch), got));
        got
    }

    fn query(family: &'static str, ch: char) -> bool {
        DCS.with(|dcs| {
            let mut dcs = dcs.borrow_mut();
            let (dc, _) = *dcs.entry(family).or_insert_with(|| make_dc(family));
            if dc.is_null() {
                return false;
            }
            let mut buf = [0u16; 2];
            let units = ch.encode_utf16(&mut buf);
            let mut idx = [0u16; 2];
            // SAFETY: dc 是已选入该字族字体的内存 DC；idx 容得下 2 个码元。
            let n = unsafe {
                GetGlyphIndicesW(
                    dc,
                    units.as_ptr(),
                    units.len() as i32,
                    idx.as_mut_ptr(),
                    GGI_MARK_NONEXISTING_GLYPHS,
                )
            };
            n != u32::MAX && idx[0] != 0xFFFF
        })
    }

    fn make_dc(family: &'static str) -> (HDC, HGDIOBJ) {
        let mut name: Vec<u16> = family.encode_utf16().collect();
        name.push(0);
        // SAFETY: 只建一个内存 DC 并选入指定字族的字体；任何一步失败即返回空句柄，
        // 调用方据此放弃字族切换（回退默认字族）。
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return (std::ptr::null_mut(), std::ptr::null_mut());
            }
            let font = CreateFontW(
                0,
                0,
                0,
                0,
                FW_NORMAL as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                DEFAULT_QUALITY as u32,
                DEFAULT_PITCH as u32,
                name.as_ptr(),
            );
            if font.is_null() {
                return (dc, std::ptr::null_mut());
            }
            SelectObject(dc, font);
            (dc, font)
        }
    }
}

pub(super) use imp::*;
