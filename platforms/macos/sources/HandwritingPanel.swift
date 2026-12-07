//
//  HandwritingPanel.swift
//  Squirrel
//
//  手写板：非激活浮动窗，画完抬笔自动识别，点候选直接 insertText 上屏。
//
//  布局：标准标题栏（图标+「手写输入」/ 中间「衡」/ 右侧关闭）、左侧正方形米字格
//  画布、左下「后退 / 重写」、右侧两列多排候选（带注音）。
//

import AppKit

/// 面板尺寸：标题 36 + 画布 300 + 底部按钮；
/// 宽 = 12 + 画布 300 + 12 + 候选两列（58×2+4=120）+ 12
private let hwPanelSize = NSSize(width: 456, height: 400)

/// 手写板窗口：绝不能成为 key / main —— 否则宿主的输入焦点就丢了，
/// 上屏会插到错误的位置（和候选窗同一个理由）。
final class HandwritingPanel: NSPanel {
  static let shared = HandwritingPanel()

  /// 是否创建过。鼠标 tap 每次点击都要判「是不是点在我们自己的面板上」，
  /// 直接摸 .shared 会为了判一下就把整棵视图建出来，这里先看这个标志。
  private(set) static var exists = false

  private let hwView = HandwritingView(frame: NSRect(origin: .zero, size: hwPanelSize))
  // v2：面板尺寸和布局都变了，旧坐标不再适用 —— 换 key 让第一次打开落到右下角
  private let originKey = "heng.handwriting.origin.v2"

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
    Self.allowCursorInBackground()
    Self.exists = true
  }

  /// 输入法面板不能激活（激活就把宿主的输入焦点抢走了），但**非前台应用默认
  /// 改不了系统光标** —— 笔形光标要生效只能打开 CGS 的「后台可设光标」开关。
  /// 私有接口：拿不到就退回箭头，不影响其它功能。
  private static func allowCursorInBackground() {
    guard let h = dlopen("/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight", RTLD_NOW) else {
      HengWindowRenderer.log("HW cursor: SkyLight dlopen failed")
      return
    }
    typealias DefaultConnFn = @convention(c) () -> UInt32
    typealias SetPropFn = @convention(c) (UInt32, UInt32, CFString, CFTypeRef) -> Int32
    guard let c = dlsym(h, "_CGSDefaultConnection"), let s = dlsym(h, "CGSSetConnectionProperty") else {
      HengWindowRenderer.log("HW cursor: symbols missing")
      return
    }
    let cid = unsafeBitCast(c, to: DefaultConnFn.self)()
    let rc = unsafeBitCast(s, to: SetPropFn.self)(
      cid, cid, "SetsCursorInBackground" as CFString, kCFBooleanTrue)
    HengWindowRenderer.log("HW cursor background rc=\(rc)")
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
      // 默认右下角
      let vf = screen.visibleFrame
      setFrameOrigin(NSPoint(x: vf.maxX - frame.width - 20, y: vf.minY + 20))
    }
    // 记住的位置可能是旧版本（窗口尺寸变了）或已拔掉的显示器：每次都夹回可见区域
    clampToScreen()
    hwView.reset()
    // 模型预热：用户画字的时间足够把手写模型加载完，第一次识别不用等
    HengOCR.shared.prepareHw()
    HengOCR.shared.setPinned(true)
    orderFrontRegardless()
    HengWindowRenderer.log(String(format: "HW panel open rss=%.0fMB", HengOCR.rssMB()))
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
    HengWindowRenderer.log(String(format: "HW panel close rss=%.0fMB", HengOCR.rssMB()))
    // 面板关掉时光标可能还停在笔形（没有 mouseExited），这里恢复一次
    NSCursor.arrow.set()
    // 关掉之后才允许空闲卸载（90s）
    HengOCR.shared.setPinned(false)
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

/// 标题栏 + 米字格画布 + 工具按钮 + 右侧候选，全部自绘
/// （不装 NSButton，省得处理非 key 窗口的焦点）。
final class HandwritingView: NSView {
  var onCommit: ((String) -> Void)?
  var onClose: (() -> Void)?

  // 布局（视图坐标，左下原点）
  private let titleH: CGFloat = 36
  private let pad: CGFloat = 12
  private let canvasSide: CGFloat = 300
  private let rows = 6          // 右侧候选：6 排 × 2 列 = 12 个
  private let cols = 2
  private let cellW: CGFloat = 58      // 容得下一个字 + 注音
  private let cellH: CGFloat = 44
  private let rowGap: CGFloat = 5
  private let colGap: CGFloat = 4

  private var titleRect: NSRect {
    NSRect(x: 0, y: bounds.height - titleH, width: bounds.width, height: titleH)
  }
  private var canvasRect: NSRect {
    NSRect(x: pad, y: bounds.height - titleH - 10 - canvasSide, width: canvasSide, height: canvasSide)
  }
  private var undoRect: NSRect { NSRect(x: pad, y: pad, width: 84, height: 30) }
  private var clearRect: NSRect { NSRect(x: pad + 92, y: pad, width: 84, height: 30) }
  private var closeRect: NSRect {
    NSRect(x: bounds.width - 34, y: bounds.height - titleH + 6, width: 24, height: 24)
  }
  private var candX: CGFloat { pad + canvasSide + 12 }
  private func candRect(_ i: Int) -> NSRect {
    let row = i / cols
    let col = i % cols
    let top = bounds.height - titleH - 10
    let y = top - CGFloat(row + 1) * cellH - CGFloat(row) * rowGap
    return NSRect(x: candX + CGFloat(col) * (cellW + colGap), y: y, width: cellW, height: cellH)
  }

  // 状态
  /// 没有笔迹时显示的常用字（打开就能直接点）
  private static let defaultChars = ["的", "一", "是", "不", "了", "在", "人", "有", "我", "他", "这", "个"]

  private var strokes: [[CGPoint]] = []
  private var drawing = false
  private var candidates: [HWCandidate] = []
  private var recTimer: Timer?
  private var gen = 0
  private var dragOrigin: NSPoint?
  private let spinner = NSProgressIndicator()
  private var tracking: NSTrackingArea?

  /// 手写笔光标：笔尖就是热点（鼠标坐标 = 落笔点）
  private static let penCursor: NSCursor = {
    let size = NSSize(width: 26, height: 26)
    let img = NSImage(size: size)
    img.lockFocus()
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
    // 标题栏里、关闭按钮左边
    spinner.frame = NSRect(x: bounds.width - 64, y: bounds.height - titleH + 10, width: 16, height: 16)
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
    showDefaults()
    recTimer?.invalidate()
    recTimer = nil
    gen += 1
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

  private var cursorInsideLogged: Bool?

  private func updateCursor(_ p: NSPoint) {
    let inside = canvasRect.contains(p)
    if inside {
      Self.penCursor.set()
    } else {
      NSCursor.arrow.set()
    }
    if cursorInsideLogged != inside {
      cursorInsideLogged = inside
      HengWindowRenderer.log("HW cursor inside=\(inside) pen=\(NSCursor.current === Self.penCursor)")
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
        showDefaults()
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
      showDefaults()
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
    if titleRect.contains(p) {
      // 标题栏拖动窗口：记鼠标与窗口原点的屏幕坐标差
      let origin = window?.frame.origin ?? .zero
      dragOrigin = NSPoint(x: NSEvent.mouseLocation.x - origin.x,
                           y: NSEvent.mouseLocation.y - origin.y)
    }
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
      dragOrigin = nil
      (window as? HandwritingPanel)?.clampToScreen()
      return
    }
    guard drawing else { return }
    drawing = false
    scheduleRecognize()
  }

  /// 视图坐标 → 画布坐标（0..side, 0..side）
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

  private func showDefaults() {
    candidates = Self.defaultChars.map { HWCandidate(text: $0, p: 0) }
  }

  private func finish(_ list: [HWCandidate]) {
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

    drawTitleBar()
    drawCanvas()
    drawButtons()
    drawCandidates()
  }

  private func drawTitleBar() {
    let r = titleRect
    NSGraphicsContext.saveGraphicsState()
    NSBezierPath(roundedRect: bounds, xRadius: 12, yRadius: 12).addClip()
    NSColor.windowBackgroundColor.withAlphaComponent(0.65).setFill()
    r.fill()
    NSGraphicsContext.restoreGraphicsState()
    NSColor.separatorColor.setStroke()
    let line = NSBezierPath()
    line.lineWidth = 1
    line.move(to: NSPoint(x: 0, y: r.minY))
    line.line(to: NSPoint(x: r.maxX, y: r.minY))
    line.stroke()

    // 左：图标 + 标题
    drawIcon("square.and.pencil", in: NSRect(x: 12, y: r.midY - 8, width: 16, height: 16),
             tint: NSColor.secondaryLabelColor)
    let title = NSAttributedString(string: "手写输入", attributes: [
      .font: NSFont.systemFont(ofSize: 13, weight: .medium),
      .foregroundColor: NSColor.labelColor,
    ])
    title.draw(at: NSPoint(x: 34, y: r.midY - title.size().height / 2))

    // 中：输入法名字
    let name = NSAttributedString(string: "衡", attributes: [
      .font: NSFont.systemFont(ofSize: 13, weight: .medium),
      .foregroundColor: NSColor.tertiaryLabelColor,
    ])
    name.draw(at: NSPoint(x: (bounds.width - name.size().width) / 2,
                          y: r.midY - name.size().height / 2))

    // 右：关闭（红圆底 + 白色 ×，跟系统标题栏一个观感）
    let c = NSPoint(x: closeRect.midX, y: closeRect.midY)
    let circle = NSBezierPath(ovalIn: NSRect(x: c.x - 9, y: c.y - 9, width: 18, height: 18))
    NSColor.systemRed.withAlphaComponent(0.9).setFill()
    circle.fill()
    drawIcon("xmark", in: NSRect(x: c.x - 5, y: c.y - 5, width: 10, height: 10),
             tint: .white)
  }

  private func drawCanvas() {
    let c = canvasRect
    let bg = NSBezierPath(roundedRect: c, xRadius: 6, yRadius: 6)
    NSColor.white.setFill()
    bg.fill()
    NSColor.separatorColor.setStroke()
    bg.lineWidth = 1
    bg.stroke()

    // 米字格：十字实线 + 两条虚线对角
    NSGraphicsContext.saveGraphicsState()
    NSBezierPath(rect: c.insetBy(dx: 0.5, dy: 0.5)).addClip()
    let grid = NSColor.systemGray.withAlphaComponent(0.30)
    grid.setStroke()
    let cross = NSBezierPath()
    cross.lineWidth = 1
    cross.move(to: NSPoint(x: c.midX, y: c.minY))
    cross.line(to: NSPoint(x: c.midX, y: c.maxY))
    cross.move(to: NSPoint(x: c.minX, y: c.midY))
    cross.line(to: NSPoint(x: c.maxX, y: c.midY))
    cross.stroke()

    let diag = NSBezierPath()
    diag.lineWidth = 1
    diag.setLineDash([5, 4], count: 2, phase: 0)
    diag.move(to: NSPoint(x: c.minX, y: c.minY))
    diag.line(to: NSPoint(x: c.maxX, y: c.maxY))
    diag.move(to: NSPoint(x: c.minX, y: c.maxY))
    diag.line(to: NSPoint(x: c.maxX, y: c.minY))
    diag.stroke()

    // 笔迹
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
  }

  private func drawButtons() {
    drawButton(undoRect, symbol: "arrow.uturn.backward", title: "后退", enabled: !strokes.isEmpty)
    drawButton(clearRect, symbol: "eraser", title: "重写", enabled: !strokes.isEmpty)
  }

  private func drawButton(_ r: NSRect, symbol: String, title: String, enabled: Bool) {
    let bg = NSBezierPath(roundedRect: r, xRadius: 7, yRadius: 7)
    NSColor.labelColor.withAlphaComponent(enabled ? 0.07 : 0.03).setFill()
    bg.fill()
    let tint = enabled ? NSColor.labelColor : NSColor.quaternaryLabelColor
    let iconRect = NSRect(x: r.minX + 10, y: r.midY - 8, width: 16, height: 16)
    drawIcon(symbol, in: iconRect, tint: tint)
    let s = NSAttributedString(string: title, attributes: [
      .font: NSFont.systemFont(ofSize: 12),
      .foregroundColor: tint,
    ])
    s.draw(at: NSPoint(x: iconRect.maxX + 6, y: r.midY - s.size().height / 2))
  }

  private func drawCandidates() {
    for (i, cand) in candidates.enumerated() {
      let r = candRect(i)
      // 格子：只描边、不填底色
      let box = NSBezierPath(roundedRect: r, xRadius: 4, yRadius: 4)
      NSColor.separatorColor.setStroke()
      box.lineWidth = 1
      box.stroke()

      let py = Self.pinyin(cand.text)
      if !py.isEmpty {
        let attrs: [NSAttributedString.Key: Any] = [
          .font: NSFont.systemFont(ofSize: 9),
          .foregroundColor: NSColor.secondaryLabelColor,
        ]
        let s = NSAttributedString(string: py, attributes: attrs)
        let size = s.size()
        s.draw(at: NSPoint(x: r.midX - size.width / 2, y: r.maxY - size.height - 3))
      }
      let attrs: [NSAttributedString.Key: Any] = [
        .font: NSFont.systemFont(ofSize: 20),
        .foregroundColor: NSColor.labelColor,
      ]
      let s = NSAttributedString(string: cand.text, attributes: attrs)
      let size = s.size()
      s.draw(at: NSPoint(x: r.midX - size.width / 2, y: r.minY + 4))
    }
  }

  private func drawIcon(_ name: String, in rect: NSRect, tint: NSColor) {
    // 用 paletteColors 直接着色。以前是「模板图 + sourceAtop」，实测在
    // NSImage(size:flipped:drawingHandler:) 里 draw 出来是固定色，上色无效
    // —— 字变淡了图标还是黑的，就是这个原因。
    let cfg = NSImage.SymbolConfiguration(paletteColors: [tint])
    guard let img = NSImage(systemSymbolName: name, accessibilityDescription: nil)?
      .withSymbolConfiguration(cfg) else { return }
    img.draw(in: rect)
  }
}
