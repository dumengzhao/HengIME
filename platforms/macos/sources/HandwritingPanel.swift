//
//  HandwritingPanel.swift
//  Squirrel
//
//  手写板：非激活浮动窗，画完抬笔自动识别，点候选直接 insertText 上屏。
//
//  为什么不用 core 的 Slint 面板：手写要跟手（每帧重绘）和圆头笔画，AppKit 的
//  NSBezierPath 直接就有；而且整块逻辑只在 macOS 外壳里，不需要新增 ABI。
//  识别走 ocr/ 的 heng_ocr_recognize_line（跳过检测，检测会把单字拆成部件）。
//

import AppKit

/// 手写板窗口：绝不能成为 key / main —— 否则宿主的输入焦点就丢了，
/// 上屏会插到错误的位置（和候选窗同一个理由）。
final class HandwritingPanel: NSPanel {
  static let shared = HandwritingPanel()

  private let hwView = HandwritingView(frame: NSRect(x: 0, y: 0, width: 400, height: 280))
  private let originKey = "heng.handwriting.origin"

  private init() {
    super.init(contentRect: NSRect(x: 0, y: 0, width: 400, height: 280),
               styleMask: [.borderless, .nonactivatingPanel],
               backing: .buffered, defer: false)
    isOpaque = false
    backgroundColor = .clear
    hasShadow = true
    level = .init(Int(CGShieldingWindowLevel()))
    hidesOnDeactivate = false
    isReleasedWhenClosed = false
    collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle]
    ignoresMouseEvents = false
    contentView = hwView
    hwView.onCommit = { [weak self] text in self?.commit(text) }
    hwView.onClose = { [weak self] in self?.orderOut(nil) }
  }

  override var canBecomeKey: Bool { false }
  override var canBecomeMain: Bool { false }

  func toggle() {
    if isVisible { orderOut(nil) } else { show() }
  }

  func show() {
    if let s = UserDefaults.standard.string(forKey: originKey) {
      let p = NSPointFromString(s)
      setFrameOrigin(p)
    } else if let screen = NSScreen.main {
      // 默认放在鼠标上方偏左：写完一眼能看到，也不挡住光标行
      let m = NSEvent.mouseLocation
      var o = NSPoint(x: m.x - 200, y: m.y + 24)
      o.x = min(max(o.x, screen.visibleFrame.minX + 8), screen.visibleFrame.maxX - frame.width - 8)
      o.y = min(max(o.y, screen.visibleFrame.minY + 8), screen.visibleFrame.maxY - frame.height - 8)
      setFrameOrigin(o)
    }
    hwView.reset()
    // 模型预热：用户画字的时间足够把手写模型加载完，第一次识别不用等
    HengOCR.shared.prepareHw()
    orderFrontRegardless()
  }

  override func orderOut(_ sender: Any?) {
    UserDefaults.standard.set(NSStringFromPoint(frame.origin), forKey: originKey)
    super.orderOut(sender)
  }

  /// 上屏：交给当前焦点会话。面板是非激活的，宿主一直拿着焦点，插进去就是原位。
  private func commit(_ text: String) {
    if SquirrelInputController.insertTextToActive(text) {
      hwView.reset()
    }
  }
}

/// 画布 + 工具条 + 候选条，全部自绘（不装 NSButton，省得处理非 key 窗口的焦点）。
final class HandwritingView: NSView {
  var onCommit: ((String) -> Void)?
  var onClose: (() -> Void)?

  // 布局（视图坐标，左下原点）
  private let titleH: CGFloat = 30
  private let barH: CGFloat = 62
  private let pad: CGFloat = 10
  private var canvasRect: NSRect {
    NSRect(x: pad, y: barH, width: bounds.width - pad * 2, height: bounds.height - barH - titleH - pad)
  }
  private var undoRect: NSRect { NSRect(x: 8, y: bounds.height - titleH + 4, width: 22, height: 22) }
  private var clearRect: NSRect { NSRect(x: 36, y: bounds.height - titleH + 4, width: 22, height: 22) }
  private var closeRect: NSRect {
    NSRect(x: bounds.width - 30, y: bounds.height - titleH + 4, width: 22, height: 22)
  }
  private func candRect(_ i: Int) -> NSRect {
    NSRect(x: pad + CGFloat(i) * 66, y: 10, width: 64, height: 44)
  }

  // 状态
  private var strokes: [[CGPoint]] = []
  private var drawing = false
  private var candidates: [HWCandidate] = []
  private var recTimer: Timer?
  private var gen = 0
  private var recognizing = false
  private var dragOrigin: NSPoint?
  private let spinner = NSProgressIndicator()

  override var isFlipped: Bool { false }
  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

  override init(frame: NSRect) {
    super.init(frame: frame)
    wantsLayer = true
    spinner.style = .spinning
    spinner.controlSize = .small
    spinner.isDisplayedWhenStopped = false
    spinner.frame = NSRect(x: bounds.width - 40, y: 20, width: 22, height: 22)
    spinner.autoresizingMask = [.minXMargin, .maxYMargin]
    spinner.isHidden = true
    addSubview(spinner)
  }

  required init?(coder: NSCoder) { nil }

  func reset() {
    strokes.removeAll()
    drawing = false
    candidates.removeAll()
    recTimer?.invalidate()
    recTimer = nil
    gen += 1
    recognizing = false
    spinner.isHidden = true
    spinner.stopAnimation(nil)
    needsDisplay = true
  }

  // MARK: - 鼠标

  override func mouseDown(with event: NSEvent) {
    let p = convert(event.locationInWindow, from: nil)
    if closeRect.contains(p) { onClose?(); return }
    if undoRect.contains(p) {
      if !strokes.isEmpty { strokes.removeLast() }
      if strokes.isEmpty { candidates.removeAll() }
      scheduleRecognize()
      needsDisplay = true
      return
    }
    if clearRect.contains(p) {
      strokes.removeAll()
      candidates.removeAll()
      needsDisplay = true
      return
    }
    if !candidates.isEmpty {
      for i in candidates.indices where candRect(i).contains(p) {
        onCommit?(candidates[i].text)
        return
      }
    }
    if canvasRect.contains(p) {
      recTimer?.invalidate()
      recTimer = nil
      gen += 1
      strokes.append([canvasPoint(p)])
      drawing = true
      needsDisplay = true
      return
    }
    // 其余区域（标题栏）拖动窗口：记鼠标与窗口原点的屏幕坐标差
    let origin = window?.frame.origin ?? .zero
    dragOrigin = NSPoint(x: NSEvent.mouseLocation.x - origin.x,
                         y: NSEvent.mouseLocation.y - origin.y)
  }

  override func mouseDragged(with event: NSEvent) {
    if let o = dragOrigin {
      let m = NSEvent.mouseLocation
      window?.setFrameOrigin(NSPoint(x: m.x - o.x, y: m.y - o.y))
      return
    }
    guard drawing, !strokes.isEmpty else { return }
    let p = canvasPoint(convert(event.locationInWindow, from: nil))
    // 注意：必须直接改 strokes 里那条，不能维护一个 current 再 append 到 strokes
    //（[[CGPoint]] 是值语义，append 是拷贝，之后加点不会进到已存的那条）
    if let last = strokes[strokes.count - 1].last,
       hypot(p.x - last.x, p.y - last.y) < 0.8 { return }
    strokes[strokes.count - 1].append(p)
    needsDisplay = true
  }

  override func mouseUp(with event: NSEvent) {
    dragOrigin = nil
    guard drawing else { return }
    drawing = false
    scheduleRecognize()
  }

  /// 视图坐标 → 画布坐标（0..w, 0..h）
  private func canvasPoint(_ p: NSPoint) -> CGPoint {
    let r = canvasRect
    return CGPoint(x: min(max(p.x - r.minX, 0), r.width), y: min(max(p.y - r.minY, 0), r.height))
  }

  // MARK: - 识别

  private func scheduleRecognize() {
    recTimer?.invalidate()
    // 手写模型单字 ~5ms，不用等太久；0.25s 既够多笔字收尾，也不至于觉得卡
    recTimer = Timer.scheduledTimer(withTimeInterval: 0.25, repeats: false) { [weak self] _ in
      self?.recognizeNow()
    }
  }

  private func recognizeNow() {
    guard !strokes.isEmpty, let png = renderPNG() else { return }
    gen += 1
    let g = gen
    recognizing = true
    spinner.isHidden = false
    spinner.startAnimation(nil)
    HengOCR.shared.recognizeHW(png: png) { [weak self] list in
      guard let self, g == self.gen else { return }
      if let list {
        self.finish(list)
      } else {
        // 手写模型没装（老包）：退回印刷体 rec，至少还能用
        HengOCR.shared.recognizeLine(png: png) { [weak self] fb in
          guard let self, g == self.gen else { return }
          self.finish(fb ?? [])
        }
      }
    }
  }

  private func finish(_ list: [HWCandidate]) {
    recognizing = false
    spinner.stopAnimation(nil)
    spinner.isHidden = true
    candidates = list
    needsDisplay = true
    HengWindowRenderer.log("HW rec \(candidates.map { "\($0.text):\($0.p)" }.joined(separator: " "))")
  }

  /// 把笔迹渲染成白底黑字的 PNG（OCR 侧会自己裁墨迹、留白边）。
  func renderPNG() -> Data? {
    let size = canvasRect.size
    guard size.width > 8, size.height > 8,
          let rep = NSBitmapImageRep(bitmapDataPlanes: nil,
                                     pixelsWide: Int(size.width), pixelsHigh: Int(size.height),
                                     bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true,
                                     isPlanar: false, colorSpaceName: .deviceRGB,
                                     bytesPerRow: 0, bitsPerPixel: 0) else { return nil }
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    NSColor.white.setFill()
    NSRect(origin: .zero, size: size).fill()
    for s in strokes where s.count > 0 {
      let path = NSBezierPath()
      path.lineWidth = 5
      path.lineCapStyle = .round
      path.lineJoinStyle = .round
      path.move(to: NSPoint(x: s[0].x, y: s[0].y))
      if s.count == 1 {
        // 单点（点一下）：画个小圆点，否则什么也没有
        path.appendOval(in: NSRect(x: s[0].x - 2.5, y: s[0].y - 2.5, width: 5, height: 5))
      } else {
        for p in s.dropFirst() { path.line(to: NSPoint(x: p.x, y: p.y)) }
      }
      NSColor.black.setStroke()
      path.stroke()
    }
    NSGraphicsContext.restoreGraphicsState()
    return rep.representation(using: .png, properties: [:])
  }

  // MARK: - 绘制

  override func draw(_ dirtyRect: NSRect) {
    let card = NSBezierPath(roundedRect: bounds.insetBy(dx: 0.5, dy: 0.5), xRadius: 12, yRadius: 12)
    NSColor.controlBackgroundColor.setFill()
    card.fill()
    NSColor.separatorColor.setStroke()
    card.lineWidth = 1
    card.stroke()

    drawIcon("arrow.uturn.backward", in: undoRect, enabled: !strokes.isEmpty)
    drawIcon("trash", in: clearRect, enabled: !strokes.isEmpty)
    drawIcon("xmark", in: closeRect, enabled: true)

    // 画布
    let c = canvasRect
    let canvasPath = NSBezierPath(roundedRect: c, xRadius: 8, yRadius: 8)
    NSColor.white.setFill()
    canvasPath.fill()
    NSColor.separatorColor.setStroke()
    canvasPath.lineWidth = 1
    canvasPath.stroke()

    NSGraphicsContext.saveGraphicsState()
    let clip = NSBezierPath(roundedRect: c, xRadius: 8, yRadius: 8)
    clip.addClip()
    NSColor.black.setStroke()
    for s in strokes {
      let path = NSBezierPath()
      path.lineWidth = 5
      path.lineCapStyle = .round
      path.lineJoinStyle = .round
      guard let first = s.first else { continue }
      path.move(to: NSPoint(x: c.minX + first.x, y: c.minY + first.y))
      if s.count == 1 {
        path.appendOval(in: NSRect(x: c.minX + first.x - 2, y: c.minY + first.y - 2, width: 4, height: 4))
      } else {
        for p in s.dropFirst() { path.line(to: NSPoint(x: c.minX + p.x, y: c.minY + p.y)) }
      }
      path.stroke()
    }
    NSGraphicsContext.restoreGraphicsState()

    // 候选
    if candidates.isEmpty {
      let hint = strokes.isEmpty ? "手写一个字，抬笔自动识别" : (recognizing ? "" : "没认出来，重写一次")
      if !hint.isEmpty {
        let attrs: [NSAttributedString.Key: Any] = [
          .font: NSFont.systemFont(ofSize: 12),
          .foregroundColor: NSColor.tertiaryLabelColor,
        ]
        let s = NSAttributedString(string: hint, attributes: attrs)
        let size = s.size()
        s.draw(at: NSPoint(x: (bounds.width - size.width) / 2, y: 22))
      }
    } else {
      for (i, cand) in candidates.enumerated() {
        let r = candRect(i)
        let p = NSBezierPath(roundedRect: r, xRadius: 8, yRadius: 8)
        NSColor.controlAccentColor.withAlphaComponent(0.12).setFill()
        p.fill()
        let attrs: [NSAttributedString.Key: Any] = [
          .font: NSFont.systemFont(ofSize: 22),
          .foregroundColor: NSColor.labelColor,
        ]
        let s = NSAttributedString(string: cand.text, attributes: attrs)
        let size = s.size()
        s.draw(at: NSPoint(x: r.midX - size.width / 2, y: r.midY - size.height / 2))
      }
    }
  }

  private func drawIcon(_ name: String, in rect: NSRect, enabled: Bool) {
    guard let img = NSImage(systemSymbolName: name, accessibilityDescription: nil) else { return }
    let tinted = NSImage(size: rect.size, flipped: false) { r in
      img.draw(in: r)
      (enabled ? NSColor.secondaryLabelColor : NSColor.quaternaryLabelColor).set()
      r.fill(using: .sourceAtop)
      return true
    }
    tinted.draw(in: rect)
  }
}
