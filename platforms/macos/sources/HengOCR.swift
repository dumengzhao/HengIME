//
//  HengOCR.swift
//  Squirrel
//
//  截图取字的推理封装：dlopen libheng_ocr.dylib，按需加载、空闲卸载。
//  模型与 dylib 由 tools/squirrel-dev-install.sh 放进 app bundle。
//

import AppKit
import Darwin
import Foundation

struct OCRLine {
  let text: String
  /// 图片像素坐标，左上原点
  let rect: NSRect
  let conf: Double
}

/// 手写板候选：一个字 + 概率
struct HWCandidate {
  let text: String
  let p: Double
}

final class HengOCR {
  static let shared = HengOCR()

  private let queue = DispatchQueue(label: "im.heng.inputmethod.ocr", qos: .utility)
  private var handle: UnsafeMutableRawPointer?
  private var loaded = false
  private var idleTimer: DispatchSourceTimer?

  private typealias LoadFn = @convention(c) (UnsafePointer<CChar>?, UnsafePointer<CChar>?, UnsafePointer<CChar>?) -> Int32
  private typealias ReadyFn = @convention(c) () -> Int32
  private typealias RecognizeFn = @convention(c) (UnsafePointer<UInt8>?, Int) -> UnsafeMutablePointer<CChar>?
  private typealias RecognizeLineFn = @convention(c) (UnsafePointer<UInt8>?, Int) -> UnsafeMutablePointer<CChar>?
  private typealias FreeFn = @convention(c) (UnsafeMutablePointer<CChar>?) -> Void
  private typealias UnloadFn = @convention(c) () -> Void
  private typealias HwLoadFn = @convention(c) (UnsafePointer<CChar>?, UnsafePointer<CChar>?) -> Int32
  private typealias HwRecognizeFn = @convention(c) (UnsafePointer<UInt8>?, Int) -> UnsafeMutablePointer<CChar>?

  private var fnLoad: LoadFn?
  private var fnReady: ReadyFn?
  private var fnRecognize: RecognizeFn?
  private var fnRecognizeLine: RecognizeLineFn?
  private var fnFree: FreeFn?
  private var fnUnload: UnloadFn?
  private var fnHwLoad: HwLoadFn?
  private var fnHwRecognize: HwRecognizeFn?
  private var fnHwUnload: UnloadFn?
  private var hwLoaded = false
  /// 面板开着 = 正在用：空闲计时只续期、不卸载（关了之后才走 90s 卸载）
  private var pinned = false

  private init() {}

  // MARK: 路径

  private var contentsDir: String {
    if let exe = Bundle.main.executablePath {
      return URL(fileURLWithPath: exe)
        .deletingLastPathComponent()
        .deletingLastPathComponent()
        .path
    }
    return Bundle.main.bundlePath + "/Contents"
  }

  private var modelDir: String { contentsDir + "/SharedSupport/ocr" }
  /// 手写模型（HCCR，MobileNetV2 3755 类）单独一个目录，与取字模型互不依赖
  private var hwDir: String { contentsDir + "/SharedSupport/hw" }
  private var dylibPath: String { contentsDir + "/Frameworks/libheng_ocr.dylib" }

  /// 当前进程常驻内存（MB）——日志里用来核对「不用就不加载模型」
  static func rssMB() -> Double {
    var info = mach_task_basic_info()
    var count = mach_msg_type_number_t(MemoryLayout<mach_task_basic_info>.size / MemoryLayout<natural_t>.size)
    let kr = withUnsafeMutablePointer(to: &info) { p in
      p.withMemoryRebound(to: integer_t.self, capacity: Int(count)) { q in
        task_info(mach_task_self_, task_flavor_t(MACH_TASK_BASIC_INFO), q, &count)
      }
    }
    return kr == KERN_SUCCESS ? Double(info.resident_size) / 1_048_576 : -1
  }

  var isAvailable: Bool {
    FileManager.default.fileExists(atPath: dylibPath)
      && FileManager.default.fileExists(atPath: modelDir + "/det.onnx")
  }

  // MARK: 加载 / 卸载

  /// 预热：截图覆盖窗打开后异步调用，用户拖选区的时间足够加载完
  func prepare() {
    queue.async { [weak self] in
      guard let self else { return }
      HengWindowRenderer.log("OCR preheat（截图覆盖窗打开）")
      _ = self.loadIfNeeded()
    }
  }

  /// 手写板预热：只加载手写模型
  func prepareHw() {
    queue.async { [weak self] in _ = self?.loadHwIfNeeded() }
  }

  /// 面板开/关：开着的时候不按空闲卸载（关掉后再走 90s）
  func setPinned(_ on: Bool) {
    queue.async { [weak self] in
      guard let self else { return }
      self.pinned = on
      // 开：续期；关：从关闭这一刻重新计 90s
      self.touch()
    }
  }

  /// dlopen + 解析符号（取字与手写共用同一个 dylib，只开一次）
  private func openDylib() -> Bool {
    if handle != nil { return true }
    guard let h = dlopen(dylibPath, RTLD_NOW) else { return false }
    handle = h
    fnLoad = sym(h, "heng_ocr_load").map { unsafeBitCast($0, to: LoadFn.self) }
    fnReady = sym(h, "heng_ocr_ready").map { unsafeBitCast($0, to: ReadyFn.self) }
    fnRecognize = sym(h, "heng_ocr_recognize").map { unsafeBitCast($0, to: RecognizeFn.self) }
    fnRecognizeLine = sym(h, "heng_ocr_recognize_line").map { unsafeBitCast($0, to: RecognizeLineFn.self) }
    fnFree = sym(h, "heng_ocr_free").map { unsafeBitCast($0, to: FreeFn.self) }
    fnUnload = sym(h, "heng_ocr_unload").map { unsafeBitCast($0, to: UnloadFn.self) }
    fnHwLoad = sym(h, "heng_ocr_hw_load").map { unsafeBitCast($0, to: HwLoadFn.self) }
    fnHwRecognize = sym(h, "heng_ocr_hw_recognize").map { unsafeBitCast($0, to: HwRecognizeFn.self) }
    fnHwUnload = sym(h, "heng_ocr_hw_unload").map { unsafeBitCast($0, to: UnloadFn.self) }
    return true
  }

  @discardableResult
  private func loadIfNeeded() -> Bool {
    if loaded { touch(); return true }
    guard isAvailable, openDylib() else {
      HengWindowRenderer.log("OCR model unavailable")
      return false
    }
    guard let load = fnLoad else { return false }
    HengWindowRenderer.log(String(format: "OCR model load start rss=%.0fMB", Self.rssMB()))
    let t0 = CFAbsoluteTimeGetCurrent()

    let detPath = modelDir + "/det.onnx"
    let recPath = modelDir + "/rec.onnx"
    let keysPath = modelDir + "/keys.txt"
    let rc = detPath.withCString { det in
      recPath.withCString { rec in
        keysPath.withCString { keys in
          load(det, rec, keys)
        }
      }
    }
    let ms = Int((CFAbsoluteTimeGetCurrent() - t0) * 1000)
    loaded = (rc == 0)
    if loaded {
      touch()
      HengWindowRenderer.log(String(format: "OCR model loaded %dms rss=%.0fMB", ms, Self.rssMB()))
    } else {
      HengWindowRenderer.log("OCR model load FAILED")
    }
    return loaded
  }

  /// 手写模型：只加载 HCCR（~17MB），不碰取字的 det/rec
  @discardableResult
  private func loadHwIfNeeded() -> Bool {
    if hwLoaded { touch(); return true }
    guard FileManager.default.fileExists(atPath: hwDir + "/hw.onnx"),
          FileManager.default.fileExists(atPath: hwDir + "/charset.json"),
          openDylib(), let load = fnHwLoad else {
      HengWindowRenderer.log("HW model unavailable")
      return false
    }
    HengWindowRenderer.log(String(format: "HW model load start rss=%.0fMB", Self.rssMB()))
    let t0 = CFAbsoluteTimeGetCurrent()
    let model = hwDir + "/hw.onnx"
    let charset = hwDir + "/charset.json"
    let rc = model.withCString { m in charset.withCString { c in load(m, c) } }
    let ms = Int((CFAbsoluteTimeGetCurrent() - t0) * 1000)
    hwLoaded = (rc == 0)
    if hwLoaded {
      touch()
      HengWindowRenderer.log(String(format: "HW model loaded %dms rss=%.0fMB", ms, Self.rssMB()))
    } else {
      HengWindowRenderer.log("HW model load FAILED")
    }
    return hwLoaded
  }

  private func sym(_ h: UnsafeMutableRawPointer, _ name: String) -> UnsafeMutableRawPointer? {
    dlsym(h, name)
  }

  private func unload() {
    let hadOcr = loaded
    let hadHw = hwLoaded
    fnUnload?()
    fnHwUnload?()
    loaded = false
    hwLoaded = false
    if hadOcr || hadHw {
      HengWindowRenderer.log(String(format: "MODEL unload idle90s ocr=%d hw=%d rss=%.0fMB",
                                    hadOcr ? 1 : 0, hadHw ? 1 : 0, Self.rssMB()))
    }
  }

  /// 空闲 90 秒后释放模型（输入法不能常驻几十 MB）
  private func touch() {
    idleTimer?.cancel()
    let t = DispatchSource.makeTimerSource(queue: queue)
    t.schedule(deadline: .now() + 90)
    t.setEventHandler { [weak self] in
      guard let self else { return }
      if self.pinned {
        // 手写板还开着：继续续期，别让用户下一次落笔等重载
        self.touch()
        return
      }
      self.unload()
      self.idleTimer = nil
    }
    t.resume()
    idleTimer = t
  }

  // MARK: 识别

  /// 异步识别 PNG 字节流；回调在主线程，失败返回 nil。
  func recognize(png: Data, completion: @escaping ([OCRLine]?) -> Void) {
    queue.async { [weak self] in
      guard let self, self.isAvailable else {
        DispatchQueue.main.async { completion(nil) }
        return
      }
      guard self.loadIfNeeded(), let fn = self.fnRecognize else {
        HengWindowRenderer.log("OCR rec skip: model unavailable")
        DispatchQueue.main.async { completion(nil) }
        return
      }
      HengWindowRenderer.log(String(format: "OCR rec start bytes=%d rss=%.0fMB", png.count, Self.rssMB()))
      let t0 = CFAbsoluteTimeGetCurrent()
      let json: [OCRLine]? = png.withUnsafeBytes { buf -> [OCRLine]? in
        guard let base = buf.bindMemory(to: UInt8.self).baseAddress else { return nil }
        guard let out = fn(base, png.count) else { return nil }
        defer { self.fnFree?(out) }
        let s = String(cString: out)
        guard let d = s.data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: d) as? [String: Any],
              let lines = obj["lines"] as? [[String: Any]] else { return nil }
        return lines.compactMap { item in
          guard let text = item["text"] as? String, !text.isEmpty else { return nil }
          let x = (item["x"] as? NSNumber)?.doubleValue ?? 0
          let y = (item["y"] as? NSNumber)?.doubleValue ?? 0
          let w = (item["w"] as? NSNumber)?.doubleValue ?? 0
          let h = (item["h"] as? NSNumber)?.doubleValue ?? 0
          return OCRLine(
            text: text,
            rect: NSRect(x: x, y: y, width: w, height: h),
            conf: (item["conf"] as? NSNumber)?.doubleValue ?? 0)
        }
      }
      self.touch()
      let ms = Int((CFAbsoluteTimeGetCurrent() - t0) * 1000)
      HengWindowRenderer.log(String(format: "OCR rec done %dms lines=%d rss=%.0fMB",
                                    ms, json?.count ?? -1, Self.rssMB()))
      DispatchQueue.main.async { completion(json) }
    }
  }

  /// 手写板：HCCR 单字分类（手写数据训练，比印刷体 rec 准得多）。
  /// 回调在主线程；模型缺失或失败返回 nil。
  func recognizeHW(png: Data, completion: @escaping ([HWCandidate]?) -> Void) {
    queue.async { [weak self] in
      guard let self, self.loadHwIfNeeded(), let fn = self.fnHwRecognize else {
        DispatchQueue.main.async { completion(nil) }
        return
      }
      let cands = png.withUnsafeBytes { buf -> [HWCandidate]? in
        guard let base = buf.bindMemory(to: UInt8.self).baseAddress else { return nil }
        guard let out = fn(base, png.count) else { return nil }
        defer { self.fnFree?(out) }
        return Self.parseCandidates(String(cString: out))
      }
      self.touch()
      DispatchQueue.main.async { completion(cands) }
    }
  }

  /// 兜底：手写模型没装时用印刷体 rec 顶一下（准确率差很多，但比没有强）
  func recognizeLine(png: Data, completion: @escaping ([HWCandidate]?) -> Void) {
    queue.async { [weak self] in
      guard let self, self.isAvailable, self.loadIfNeeded(), let fn = self.fnRecognizeLine else {
        DispatchQueue.main.async { completion(nil) }
        return
      }
      let cands = png.withUnsafeBytes { buf -> [HWCandidate]? in
        guard let base = buf.bindMemory(to: UInt8.self).baseAddress else { return nil }
        guard let out = fn(base, png.count) else { return nil }
        defer { self.fnFree?(out) }
        return Self.parseCandidates(String(cString: out))
      }
      self.touch()
      DispatchQueue.main.async { completion(cands) }
    }
  }

  private static func parseCandidates(_ s: String) -> [HWCandidate]? {
    guard let d = s.data(using: .utf8),
          let obj = try? JSONSerialization.jsonObject(with: d) as? [String: Any],
          let list = obj["cands"] as? [[String: Any]] else { return nil }
    return list.compactMap { item in
      guard let t = item["t"] as? String, !t.isEmpty else { return nil }
      return HWCandidate(text: t, p: (item["p"] as? NSNumber)?.doubleValue ?? 0)
    }
  }
}
