use std::ffi::{CStr, CString};

fn cs(s: &str) -> CString { CString::new(s).unwrap() }

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 5 {
        eprintln!("usage: probe <det.onnx> <rec.onnx> <keys.txt> <image>");
        std::process::exit(2);
    }
    let (d, r, k) = (cs(&a[1]), cs(&a[2]), cs(&a[3]));

    let t0 = std::time::Instant::now();
    let rc = heng_ocr::heng_ocr_load(d.as_ptr(), r.as_ptr(), k.as_ptr());
    if rc != 0 {
        let e = heng_ocr::heng_ocr_error();
        let msg = unsafe { CStr::from_ptr(e) }.to_string_lossy().to_string();
        eprintln!("load failed: {msg}");
        std::process::exit(1);
    }
    println!("load {:?}", t0.elapsed());

    let bytes = std::fs::read(&a[4]).expect("read image");
    let t1 = std::time::Instant::now();
    let out = heng_ocr::heng_ocr_recognize(bytes.as_ptr(), bytes.len());
    if out.is_null() {
        let e = heng_ocr::heng_ocr_error();
        eprintln!("recognize failed: {}", unsafe { CStr::from_ptr(e) }.to_string_lossy());
        std::process::exit(1);
    }
    let json = unsafe { CStr::from_ptr(out) }.to_string_lossy().to_string();
    heng_ocr::heng_ocr_free(out);
    println!("recognize {:?}", t1.elapsed());
    println!("{json}");
}
