use std::ffi::{CStr, CString};

fn cs(s: &str) -> CString { CString::new(s).unwrap() }

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 4 {
        eprintln!("usage: hw <hw.onnx> <charset.json> <image>...");
        std::process::exit(2);
    }
    let (m, c) = (cs(&a[1]), cs(&a[2]));
    if heng_ocr::heng_ocr_hw_load(m.as_ptr(), c.as_ptr()) != 0 {
        let e = heng_ocr::heng_ocr_error();
        eprintln!("load failed: {}", unsafe { CStr::from_ptr(e) }.to_string_lossy());
        std::process::exit(1);
    }
    for path in &a[3..] {
        let bytes = std::fs::read(path).expect("read image");
        let t = std::time::Instant::now();
        let out = heng_ocr::heng_ocr_hw_recognize(bytes.as_ptr(), bytes.len());
        if out.is_null() {
            println!("{path}: null");
            continue;
        }
        println!("{path} {:?} {}", t.elapsed(), unsafe { CStr::from_ptr(out) }.to_string_lossy());
        heng_ocr::heng_ocr_free(out);
    }
}
