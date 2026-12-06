//
//  HengOCR.swift
//  Squirrel
//
//  截图取字的推理封装：dlopen libheng_ocr.dylib，按需加载、空闲卸载。
//  模型与 dylib 由 tools/squirrel-dev-install.sh 放进 app bundle。
//

import AppKit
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

  private var fnLoad: LoadFn?
  private var fnReady: ReadyFn?
  private var fnRecognize: RecognizeFn?
  private var fnRecognizeLine: RecognizeLineFn?
  private var fnFree: FreeFn?
  private var fnUnload: UnloadFn?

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
  private var dylibPath: String { contentsDir + "/Frameworks/libheng_ocr.dylib" }

  var isAvailable: Bool {
    FileManager.default.fileExists(atPath: dylibPath)
      && FileManager.default.fileExists(atPath: modelDir + "/det.onnx")
  }

  // MARK: 加载 / 卸载

  /// 预热：截图覆盖窗打开后异步调用，用户拖选区的时间足够加载完
  func prepare() {
    queue.async { [weak self] in _ = self?.loadIfNeeded() }
  }

  @discardableResult
  private func loadIfNeeded() -> Bool {
    if loaded { touch(); return true }
    guard isAvailable else { return false }

    if handle == nil {
      guard let h = dlopen(dylibPath, RTLD_NOW) else { return false }
      handle = h
      fnLoad = sym(h, "heng_ocr_load").map { unsafeBitCast($0, to: LoadFn.self) }
      fnReady = sym(h, "heng_ocr_ready").map { unsafeBitCast($0, to: ReadyFn.self) }
      fnRecognize = sym(h, "heng_ocr_recognize").map { unsafeBitCast($0, to: RecognizeFn.self) }
      fnRecognizeLine = sym(h, "heng_ocr_recognize_line").map { unsafeBitCast($0, to: RecognizeLineFn.self) }
      fnFree = sym(h, "heng_ocr_free").map { unsafeBitCast($0, to: FreeFn.self) }
      fnUnload = sym(h, "heng_ocr_unload").map { unsafeBitCast($0, to: UnloadFn.self) }
    }
    guard let load = fnLoad else { return false }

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
    loaded = (rc == 0)
    if loaded { touch() }
    return loaded
  }

  private func sym(_ h: UnsafeMutableRawPointer, _ name: String) -> UnsafeMutableRawPointer? {
    dlsym(h, name)
  }

  private func unload() {
    fnUnload?()
    loaded = false
  }

  /// 空闲 90 秒后释放模型（输入法不能常驻几十 MB）
  private func touch() {
    idleTimer?.cancel()
    let t = DispatchSource.makeTimerSource(queue: queue)
    t.schedule(deadline: .now() + 90)
    t.setEventHandler { [weak self] in
      guard let self else { return }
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
        DispatchQueue.main.async { completion(nil) }
        return
      }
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
      DispatchQueue.main.async { completion(json) }
    }
  }

  /// 手写板：整图当一个字识别（跳过检测）。回调在主线程，失败返回 nil。
  func recognizeLine(png: Data, completion: @escaping ([HWCandidate]?) -> Void) {
    queue.async { [weak self] in
      guard let self, self.isAvailable else {
        DispatchQueue.main.async { completion(nil) }
        return
      }
      guard self.loadIfNeeded(), let fn = self.fnRecognizeLine else {
        DispatchQueue.main.async { completion(nil) }
        return
      }
      let cands: [HWCandidate]? = png.withUnsafeBytes { buf -> [HWCandidate]? in
        guard let base = buf.bindMemory(to: UInt8.self).baseAddress else { return nil }
        guard let out = fn(base, png.count) else { return nil }
        defer { self.fnFree?(out) }
        let s = String(cString: out)
        guard let d = s.data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: d) as? [String: Any],
              let list = obj["cands"] as? [[String: Any]] else { return nil }
        return list.compactMap { item in
          guard let t = item["t"] as? String, !t.isEmpty else { return nil }
          return HWCandidate(text: t, p: (item["p"] as? NSNumber)?.doubleValue ?? 0)
        }
      }
      self.touch()
      DispatchQueue.main.async { completion(cands) }
    }
  }
}
