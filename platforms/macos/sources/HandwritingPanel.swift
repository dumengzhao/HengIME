//
//  HandwritingPanel.swift
//  Squirrel
//
//  手写板：非激活浮动窗，画完抬笔自动识别，点候选直接 insertText 上屏。
//
//  为什么不用 core 的 Slint 面板：手写要跟手（每帧重绘）和圆头笔画，AppKit 的
//  NSBezierPath 直接就有；而且整块逻辑只在 macOS 外壳里，不需要新增 ABI。
//  识别走 ocr/ 的 HCCR 单字分类（3755 类，跳过检测）。
//

import AppKit

/// 面板尺寸（420×400：30 标题 + 190 画布 + 三排候选 48×3）
private let hwPanelSize = NSSize(width: 420, height: 400)

/// 手写板窗口：绝不能成为 key / main —— 否则宿主的输入焦点就丢了，
/// 上屏会插到错误的位置（和候选窗同一个理由）。
final class HandwritingPanel: NSPanel {
  static let shared = HandwritingPanel()

  private let hwView = HandwritingView(frame: NSRect(origin: .zero, size: hwPanelSize))
  private let originKey = "heng.handwriting.origin"

  private init() {
    super.init(contentRect: NSRect(origin: .zero, size: hwPanelSize),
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
    // 光标形状靠 mouseMoved 判断落点，必须让窗口收移动事件
    acceptsMouseMovedEvents = true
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
      setFrameOrigin(NSPointFromString(s))
    } else if let screen = NSScreen.main {
      // 默认放在鼠标上方居中：写完一眼能看到，也不挡住光标行；
      // 上面放不下（鼠标贴近屏幕顶部）就翻到鼠标下方。
      let vf = screen.visibleFrame
      let m = NSEvent.mouseLocation
      var o = NSPoint(x: m.x - frame.width / 2, y: m.y + 24)
      if o.y + frame.height > vf.maxY - 8 {
        o.y = m.y - frame.height - 24
      }
      setFrameOrigin(o)
    }
    // 记住的位置可能是旧版本（窗口更矮）或已拔掉的显示器：每次都夹回可见区域，
    // 否则窗口上半截会跑到屏幕外，标题栏和画布都够不着。
    clampToScreen()
    hwView.reset()
    // 模型预热：用户画字的时间足够把手写模型加载完，第一次识别不用等
    HengOCR.shared.prepareHw()
    orderFrontRegardless()
  }

  /// 把窗口夹回「它所在的屏幕」的可见区域（排除菜单栏 / Dock）
  func clampToScreen() {
    let f = frame
    guard let screen = NSScreen.screens.first(where: { $0.frame.intersects(f) }) ?? NSScreen.main,
          screen.visibleFrame.width > 0 else { return }
    let vf = screen.visibleFrame
    var o = f.origin
    o.x = min(max(o.x, vf.minX + 8), max(vf.minX + 8, vf.maxX - f.width - 8))
    o.y = min(max(o.y, vf.minY + 8), max(vf.minY + 8, vf.maxY - f.height - 8))
    if o != f.origin { setFrameOrigin(o) }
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

/// 画布 + 工具条 + 三排候选（带注音），全部自绘
/// （不装 NSButton，省得处理非 key 窗口的焦点）。
final class HandwritingView: NSView {
  var onCommit: ((String) -> Void)?
  var onClose: (() -> Void)?

  // 布局（视图坐标，左下原点）
  private let titleH: CGFloat = 30
  private let pad: CGFloat = 10
  private let canvasH: CGFloat = 190
  private let rows = 3
  private let cols = 5
  private let cellH: CGFloat = 48
  private let rowGap: CGFloat = 4

  private var canvasRect: NSRect {
    NSRect(x: pad, y: bounds.height - titleH - 6 - canvasH,
           width: bounds.width - pad * 2, height: canvasH)
  }
  private var candAreaTop: CGFloat { canvasRect.minY - 6 }
  private var undoRect: NSRect { NSRect(x: 8, y: bounds.height - titleH + 3, width: 24, height: 24) }
  private var clearRect: NSRect { NSRect(x: 38, y: bounds.height - titleH + 3, width: 24, height: 24) }
  private var closeRect: NSRect {
    NSRect(x: bounds.width - 32, y: bounds.height - titleH + 3, width: 24, height: 24)
  }
  private var cellW: CGFloat {
    (bounds.width - pad * 2 - CGFloat(cols - 1) * 6) / CGFloat(cols)
  }
  private func candRect(_ i: Int) -> NSRect {
    let row = i / cols
    let col = i % cols
    let total = CGFloat(rows) * cellH + CGFloat(rows - 1) * rowGap
    let top = candAreaTop
    let y = top - total + CGFloat(rows - 1 - row) * (cellH + rowGap)
    return NSRect(x: pad + CGFloat(col) * (cellW + 6), y: y, width: cellW, height: cellH)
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
  private var tracking: NSTrackingArea?

  /// 手写笔光标：笔尖就是热点（鼠标坐标 = 落笔点）
  private static let penCursor: NSCursor = {
    let size = NSSize(width: 26, height: 26)
    let img = NSImage(size: size)
    img.lockFocus()
    // 笔杆（指向右上），笔尖在左下 (2,2)
    let body = NSBezierPath()
    body.move(to: NSPoint(x: 4.5, y: 7.5))
    body.line(to: NSPoint(x: 19.5, y: 22.5))
    body.line(to: NSPoint(x: 22.5, y: 19.5))
    body.line(to: NSPoint(x: 7.5, y: 4.5))
    body.close()
    NSColor.black.setFill()
    body.fill()
    NSColor.white.setStroke()
    body.lineWidth = 1
    body.stroke()
    let nib = NSBezierPath()
    nib.move(to: NSPoint(x: 1.5, y: 1.5))
    nib.line(to: NSPoint(x: 7.5, y: 4.5))
    nib.line(to: NSPoint(x: 4.5, y: 7.5))
    nib.close()
    NSColor.black.setFill()
    nib.fill()
    img.unlockFocus()
    // hotSpot 用左上原点：笔尖在左下 → (2, 24)
    return NSCursor(image: img, hotSpot: NSPoint(x: 2, y: 24))
  }()

  override var isFlipped: Bool { false }
  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

  override init(frame: NSRect) {
    super.init(frame: frame)
    wantsLayer = true
    spinner.style = .spinning
    spinner.controlSize = .small
    spinner.isDisplayedWhenStopped = false
    // 放标题栏里（关闭按钮左边），别压住最后一排候选
    spinner.frame = NSRect(x: bounds.width - 64, y: bounds.height - titleH + 7, width: 18, height: 18)
    spinner.autoresizingMask = [.minXMargin, .minYMargin]
    spinner.isHidden = true
    addSubview(spinner)
  }

  required init?(coder: NSCoder) { nil }

  override func updateTrackingAreas() {
    super.updateTrackingAreas()
    if let t = tracking { removeTrackingArea(t) }
    let t = NSTrackingArea(rect: .zero,
                           options: [.mouseMoved, .mouseEnteredAndExited, .activeAlways, .inVisibleRect],
                           owner: self, userInfo: nil)
    addTrackingArea(t)
    tracking = t
  }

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

  // MARK: - 光标

  override func mouseMoved(with event: NSEvent) {
    updateCursor(convert(event.locationInWindow, from: nil))
  }

  override func mouseEntered(with event: NSEvent) {
    updateCursor(convert(event.locationInWindow, from: nil))
  }

  override func mouseExited(with event: NSEvent) {
    NSCursor.arrow.set()
  }

  private func updateCursor(_ p: NSPoint) {
    if canvasRect.contains(p) {
      Self.penCursor.set()
    } else {
      NSCursor.arrow.set()
    }
  }

  // MARK: - 鼠标

  override func mouseDown(with event: NSEvent) {
    let p = convert(event.locationInWindow, from: nil)
    if closeRect.contains(p) { onClose?(); return }
    if undoRect.contains(p) {
      // 后退：一次一笔
      if !strokes.isEmpty { strokes.removeLast() }
      if strokes.isEmpty {
        candidates.removeAll()
        recTimer?.invalidate()
        recTimer = nil
        gen += 1
      } else {
        scheduleRecognize()
      }
      needsDisplay = true
      return
    }
    if clearRect.contains(p) {
      strokes.removeAll()
      candidates.removeAll()
      recTimer?.invalidate()
      recTimer = nil
      gen += 1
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
      Self.penCursor.set()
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
    // 必须直接改 strokes 里那条：[[CGPoint]] 是值语义，先存再 append 加不进已存的那条
    if let last = strokes[strokes.count - 1].last,
       hypot(p.x - last.x, p.y - last.y) < 0.8 { return }
    strokes[strokes.count - 1].append(p)
    needsDisplay = true
  }

  override func mouseUp(with event: NSEvent) {
    if dragOrigin != nil {
      // 拖完夹回屏幕内，别把标题栏拖到菜单栏上面找不回来
      dragOrigin = nil
      (window as? HandwritingPanel)?.clampToScreen()
      return
    }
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
    candidates = Array(list.prefix(rows * cols))
    needsDisplay = true
    HengWindowRenderer.log("HW rec \(candidates.map { "\($0.text):\($0.p)" }.joined(separator: " "))")
  }

  /// 把笔迹渲染成白底黑字的 PNG（识别侧会自己裁墨迹、归一化到 64×64）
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

  // MARK: - 注音

  private static var pinyinCache: [String: String] = [:]

  /// 单字注音（带声调，如 我 → wǒ）。系统自带的拉丁化，不需要词表。
  private static func pinyin(_ ch: String) -> String {
    if let v = pinyinCache[ch] { return v }
    var s = ch.applyingTransform(.toLatin, reverse: false) ?? ch
    s = s.trimmingCharacters(in: .whitespacesAndNewlines)
    if s == ch { s = "" } // 没有拼音（符号/生僻）：不显示
    pinyinCache[ch] = s
    return s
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
    NSBezierPath(roundedRect: c, xRadius: 8, yRadius: 8).addClip()
    NSColor.black.setStroke()
    for s in strokes {
      let path = NSBezierPath()
      path.lineWidth = 5
      path.lineCapStyle = .round
      path.lineJoinStyle = .round
      guard let first = s.first else { continue }
      path.move(to: NSPoint(x: c.minX + first.x, y: c.minY + first.y))
      if s.count == 1 {
        path.appendOval(in: NSRect(x: c.minX + first.x - 2.5, y: c.minY + first.y - 2.5,
                                   width: 5, height: 5))
      } else {
        for p in s.dropFirst() { path.line(to: NSPoint(x: c.minX + p.x, y: c.minY + p.y)) }
      }
      path.stroke()
    }
    NSGraphicsContext.restoreGraphicsState()

    // 候选（三排，带注音）
    if candidates.isEmpty {
      let hint = strokes.isEmpty ? "手写一个字，抬笔自动识别"
        : (recognizing ? "" : "没认出来，重写一次")
      if !hint.isEmpty {
        let attrs: [NSAttributedString.Key: Any] = [
          .font: NSFont.systemFont(ofSize: 12),
          .foregroundColor: NSColor.tertiaryLabelColor,
        ]
        let s = NSAttributedString(string: hint, attributes: attrs)
        let size = s.size()
        s.draw(at: NSPoint(x: (bounds.width - size.width) / 2, y: candAreaTop - 40))
      }
    } else {
      for (i, cand) in candidates.enumerated() {
        let r = candRect(i)
        let bg = NSBezierPath(roundedRect: r, xRadius: 8, yRadius: 8)
        NSColor.controlAccentColor.withAlphaComponent(0.12).setFill()
        bg.fill()

        let py = Self.pinyin(cand.text)
        if !py.isEmpty {
          let attrs: [NSAttributedString.Key: Any] = [
            .font: NSFont.systemFont(ofSize: 9),
            .foregroundColor: NSColor.secondaryLabelColor,
          ]
          let s = NSAttributedString(string: py, attributes: attrs)
          let size = s.size()
          s.draw(at: NSPoint(x: r.midX - size.width / 2, y: r.maxY - size.height - 4))
        }
        let attrs: [NSAttributedString.Key: Any] = [
          .font: NSFont.systemFont(ofSize: 20),
          .foregroundColor: NSColor.labelColor,
        ]
        let s = NSAttributedString(string: cand.text, attributes: attrs)
        let size = s.size()
        s.draw(at: NSPoint(x: r.midX - size.width / 2, y: r.minY + 6))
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
