//
//  ColorPanel.swift
//  Squirrel
//
//  颜色面板：吸管取色 + 颜色转换（HEX/HEX8/RGB/RGBA/HSL/HSLA/CMYK/Android）。
//
//  与手写板同样是 AppKit 自绘的非激活浮窗：不抢宿主焦点，只有点输入框时
//  才显式激活自己（要打字）。每行右侧的「使用」上屏、「复制」进剪贴板。
//

import AppKit
import ApplicationServices

private let colorPanelSize = NSSize(width: 420, height: 488)

final class ColorPanel: NSPanel {
  static let shared = ColorPanel()

  /// 是否创建过：鼠标点击判定不该为了判一下就把整棵视图建出来
  private(set) static var exists = false

  private let colorView = ColorView(frame: NSRect(origin: .zero, size: colorPanelSize))
  private var sampler: NSColorSampler?
  /// 辅助功能授权提示是否已经弹过（每次进程只弹一次）
  private static var axPrompted = false

  private init() {
    super.init(contentRect: NSRect(origin: .zero, size: colorPanelSize),
               styleMask: [.borderless, .nonactivatingPanel],
               backing: .buffered, defer: false)
    isOpaque = false
    backgroundColor = .clear
    hasShadow = true
    // 固定浅色：色块对比与练字本一样，不跟系统深色模式
    appearance = NSAppearance(named: .aqua)
    level = .init(Int(CGShieldingWindowLevel()))
    hidesOnDeactivate = false
    isReleasedWhenClosed = false
    collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle]
    ignoresMouseEvents = false
    acceptsMouseMovedEvents = true
    contentView = colorView
    colorView.onUse = { [weak self] text in self?.use(text) }
    colorView.onCopy = { text in
      let pb = NSPasteboard.general
      pb.clearContents()
      pb.setString(text, forType: .string)
    }
    colorView.onPick = { [weak self] in self?.pickColor() }
    colorView.onClose = { [weak self] in self?.orderOut(nil) }
    Self.exists = true
  }

  /// 只有点输入框时才允许成为 key。
  /// 之前一直返回 true，结果点「使用」之类的普通点击也会让窗口变 key，
  /// AppKit 顺手把唯一的可聚焦视图（输入框）设成第一响应者 —— 光标就跳进去了。
  private(set) var keyAllowed = false
  override var canBecomeKey: Bool { keyAllowed }
  override var canBecomeMain: Bool { false }

  /// 点输入框前调用：放开 key 限制
  func beginFieldEditing() {
    keyAllowed = true
  }

  /// 结束输入框编辑，并把 key 限制收回去
  func endFieldEditing() {
    if colorView.isEditingField { makeFirstResponder(nil) }
    keyAllowed = false
  }

  func toggle() {
    if isVisible { orderOut(nil) } else { show() }
  }

  /// keepOrigin = true：保留当前窗口位置（吸管取色时面板要暂时收起再回来）
  func show(keepOrigin: Bool = false) {
    // 不记位置：每次都在右下角（记过的旧坐标在面板尺寸变化后会错位）
    if !keepOrigin, let screen = NSScreen.main {
      let vf = screen.visibleFrame
      setFrameOrigin(NSPoint(x: vf.maxX - frame.width - 20, y: vf.minY + 20))
    }
    clampToScreen()
    endFieldEditing()
    orderFrontRegardless()
    colorView.syncFieldFromColor()
    // 从菜单打开会让我们变成前台，宿主的输入会话就断了：还回去。
    // 输入框不会自动拿焦点（要用户自己点）。
    if NSApp.isActive {
      if #available(macOS 14.0, *) { NSApp.deactivate() }
    }
  }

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
    endFieldEditing()
    super.orderOut(sender)
  }

  // MARK: - 使用（上屏）

  /// 「使用」：优先走输入法会话直接上屏（快、不碰剪贴板）。
  ///
  /// 但面板是**非激活**的，打开时我们把焦点还给了宿主，输入法会话随之失效
  /// （日志里 lastActive=nil）。这时没有任何会话可插，只能退回复制 + 合成 ⌘V。
  /// 宿主 = 最后真正在打字的那个 app（没有就取当前前台，排除自己）。
  private func use(_ text: String) {
    if SquirrelInputController.insertTextToActive(text) {
      colorView.showToast("已填入")
      return
    }
    let pb = NSPasteboard.general
    pb.clearContents()
    pb.setString(text, forType: .string)
    guard AXIsProcessTrusted() else {
      // 只提示一次：合成 ⌘V 需要「辅助功能」授权，不弹窗的话用户不知道去哪儿开
      if !Self.axPrompted {
        Self.axPrompted = true
        let opts = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true]
        _ = AXIsProcessTrustedWithOptions(opts as CFDictionary)
      }
      colorView.showToast("已复制（未授权辅助功能）")
      return
    }
    guard let target = hostApplication() else {
      colorView.showToast("已复制")
      return
    }
    if !target.isActive { target.activate(options: [.activateIgnoringOtherApps]) }
    waitFrontmost(target, tries: 30) { [weak self] in
      self?.colorView.showToast("已填入")
    }
  }

  private func hostApplication() -> NSRunningApplication? {
    let own = ProcessInfo.processInfo.processIdentifier
    let last = SquirrelInputController.lastClientApp
    if !last.isEmpty, let app = NSRunningApplication.runningApplications(withBundleIdentifier: last).first,
       app.processIdentifier != own {
      return app
    }
    let front = NSWorkspace.shared.frontmostApplication
    return front?.processIdentifier == own ? nil : front
  }

  /// 等宿主真的到前台再发 ⌘V（早了键会打进我们自己的窗口）
  private func waitFrontmost(_ target: NSRunningApplication, tries: Int, done: @escaping () -> Void) {
    if NSWorkspace.shared.frontmostApplication?.processIdentifier == target.processIdentifier {
      DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
        HengWindowRenderer.log("COLOR paste cmd-v -> \(target.bundleIdentifier ?? "?")")
        SoftKey.postShortcut(keycode: 9, flags: .maskCommand)
        done()
      }
      return
    }
    guard tries > 0 else {
      colorView.showToast("已复制")
      return
    }
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.04) { [weak self] in
      self?.waitFrontmost(target, tries: tries - 1, done: done)
    }
  }

  // MARK: - 吸管

  /// 取色时先收起面板：吸管是全屏放大镜，面板挡着会盖住目标区域
  private func pickColor() {
    let wasVisible = isVisible
    let origin = frame.origin
    if wasVisible { orderOut(nil) }
    let s = NSColorSampler()
    sampler = s
    s.show { [weak self] color in
      guard let self else { return }
      self.sampler = nil
      if let color { self.colorView.setColor(color, resetAlpha: true) }
      if wasVisible {
        // 回到用户拖到的位置，而不是重新落回右下角
        self.setFrameOrigin(origin)
        self.show(keepOrigin: true)
      }
    }
  }
}

/// 输入框：非激活面板里点它要先自己激活 app 并让窗口成为 key，否则打不了字
final class ColorField: NSTextField {
  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

  override func mouseDown(with event: NSEvent) {
    if let panel = window as? ColorPanel {
      panel.beginFieldEditing()   // 先放开 key 限制，否则 makeKey 不生效
      if !NSApp.isActive { NSApp.activate(ignoringOtherApps: true) }
      if !panel.isKeyWindow { panel.makeKeyAndOrderFront(nil) }
      panel.makeFirstResponder(self)
    }
    super.mouseDown(with: event)
  }
}

/// 颜色格式：互相转换与解析（纯计算，方便单测）
enum ColorFormat {
  static func hex(_ c: NSColor) -> String {
    guard let rgb = c.usingColorSpace(.sRGB) else { return "#000000" }
    return String(format: "#%02X%02X%02X",
                  Int((rgb.redComponent * 255).rounded()),
                  Int((rgb.greenComponent * 255).rounded()),
                  Int((rgb.blueComponent * 255).rounded()))
  }

  static func hex8(_ c: NSColor) -> String {
    guard let rgb = c.usingColorSpace(.sRGB) else { return "#000000FF" }
    return String(format: "#%02X%02X%02X%02X",
                  Int((rgb.redComponent * 255).rounded()),
                  Int((rgb.greenComponent * 255).rounded()),
                  Int((rgb.blueComponent * 255).rounded()),
                  Int((rgb.alphaComponent * 255).rounded()))
  }

  /// Android 的 0xAARRGGBB。
  /// 用 0x 而不是 #：8 位 HEX 有 CSS（RRGGBBAA）和 Android（AARRGGBB）
  /// 两种写法，光看数字分不出来，前缀才能无歧义地回读。
  static func argb(_ c: NSColor) -> String {
    guard let rgb = c.usingColorSpace(.sRGB) else { return "0xFF000000" }
    return String(format: "0x%02X%02X%02X%02X",
                  Int((rgb.alphaComponent * 255).rounded()),
                  Int((rgb.redComponent * 255).rounded()),
                  Int((rgb.greenComponent * 255).rounded()),
                  Int((rgb.blueComponent * 255).rounded()))
  }

  /// HSV → sRGB（自己算，不用 calibratedHue：后者是 generic RGB，
  /// 转成 sRGB 后饱和度会偏，色块和数值对不上）
  static func hsvColor(h: CGFloat, s: CGFloat, v: CGFloat, a: CGFloat) -> NSColor {
    let hh = (h.truncatingRemainder(dividingBy: 360) + 360).truncatingRemainder(dividingBy: 360) / 60
    let sat = min(max(s, 0), 1), val = min(max(v, 0), 1)
    let c = val * sat
    let x = c * (1 - abs(hh.truncatingRemainder(dividingBy: 2) - 1))
    let m = val - c
    var r: CGFloat = 0, g: CGFloat = 0, b: CGFloat = 0
    switch Int(hh) {
    case 0: (r, g, b) = (c, x, 0)
    case 1: (r, g, b) = (x, c, 0)
    case 2: (r, g, b) = (0, c, x)
    case 3: (r, g, b) = (0, x, c)
    case 4: (r, g, b) = (x, 0, c)
    default: (r, g, b) = (c, 0, x)
    }
    return NSColor(srgbRed: r + m, green: g + m, blue: b + m, alpha: min(max(a, 0), 1))
  }

  static func rgb(_ c: NSColor) -> String {
    guard let v = c.usingColorSpace(.sRGB) else { return "rgb(0, 0, 0)" }
    return String(format: "rgb(%d, %d, %d)",
                  Int((v.redComponent * 255).rounded()),
                  Int((v.greenComponent * 255).rounded()),
                  Int((v.blueComponent * 255).rounded()))
  }

  static func rgba(_ c: NSColor) -> String {
    guard let v = c.usingColorSpace(.sRGB) else { return "rgba(0, 0, 0, 1)" }
    return String(format: "rgba(%d, %d, %d, %@)",
                  Int((v.redComponent * 255).rounded()),
                  Int((v.greenComponent * 255).rounded()),
                  Int((v.blueComponent * 255).rounded()),
                  num(v.alphaComponent))
  }

  static func hsl(_ c: NSColor) -> String {
    guard let v = c.usingColorSpace(.sRGB) else { return "hsl(0, 0%, 0%)" }
    let (h, s, l) = hslComponents(v)
    return String(format: "hsl(%d, %d%%, %d%%)", Int(h.rounded()), Int((s * 100).rounded()),
                  Int((l * 100).rounded()))
  }

  static func hsla(_ c: NSColor) -> String {
    guard let v = c.usingColorSpace(.sRGB) else { return "hsla(0, 0%, 0%, 1)" }
    let (h, s, l) = hslComponents(v)
    return String(format: "hsla(%d, %d%%, %d%%, %@)", Int(h.rounded()), Int((s * 100).rounded()),
                  Int((l * 100).rounded()), num(v.alphaComponent))
  }

  static func cmyk(_ c: NSColor) -> String {
    guard let v = c.usingColorSpace(.sRGB) else { return "cmyk(0%, 0%, 0%, 100%)" }
    let k = 1 - max(v.redComponent, max(v.greenComponent, v.blueComponent))
    if k >= 1 { return "cmyk(0%, 0%, 0%, 100%)" }
    let d = 1 - k
    return String(format: "cmyk(%d%%, %d%%, %d%%, %d%%)",
                  Int(((1 - v.redComponent - k) / d * 100).rounded()),
                  Int(((1 - v.greenComponent - k) / d * 100).rounded()),
                  Int(((1 - v.blueComponent - k) / d * 100).rounded()),
                  Int((k * 100).rounded()))
  }

  /// 0.8 → "0.8"，1 → "1"（rgba/hsla 里的 alpha）
  private static func num(_ v: CGFloat) -> String {
    if abs(v - 1) < 0.001 { return "1" }
    var s = String(format: "%.2f", v)
    while s.hasSuffix("0") { s.removeLast() }
    if s.hasSuffix(".") { s.removeLast() }
    return s
  }

  private static func hslComponents(_ v: NSColor) -> (CGFloat, CGFloat, CGFloat) {
    var h: CGFloat = 0, s: CGFloat = 0, b: CGFloat = 0, a: CGFloat = 0
    v.getHue(&h, saturation: &s, brightness: &b, alpha: &a)
    let l = b * (1 - s / 2)
    let sl = (l <= 0 || l >= 1) ? 0 : (b - l) / min(l, 1 - l)
    return (h * 360, sl, l)
  }

  /// 解析输入框：支持上面列出的全部格式（大小写、空格不敏感）
  static func parse(_ raw: String) -> NSColor? {
    var s = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    guard !s.isEmpty else { return nil }
    // 0xAARRGGBB 是 Android 写法；#RRGGBBAA 是 CSS 写法
    if s.hasPrefix("0x") {
      let hex = String(s.dropFirst(2))
      guard hex.count == 8, hex.allSatisfy({ $0.isHexDigit }), let v = UInt32(hex, radix: 16) else {
        return nil
      }
      return NSColor(srgbRed: CGFloat((v >> 16) & 0xFF) / 255,
                     green: CGFloat((v >> 8) & 0xFF) / 255,
                     blue: CGFloat(v & 0xFF) / 255,
                     alpha: CGFloat((v >> 24) & 0xFF) / 255)
    }
    if s.hasPrefix("#") { s.removeFirst() }

    if s.hasPrefix("rgb") || s.hasPrefix("hsl") || s.hasPrefix("cmyk") {
      let nums = numbers(in: s)
      guard !nums.isEmpty else { return nil }
      if s.hasPrefix("rgb") {
        let pct = s.contains("%")
        let f: (Double) -> CGFloat = { pct ? CGFloat($0 / 100) : CGFloat($0 / 255) }
        guard nums.count >= 3 else { return nil }
        return NSColor(srgbRed: f(nums[0]), green: f(nums[1]), blue: f(nums[2]),
                       alpha: nums.count >= 4 ? CGFloat(nums[3]) : 1)
      }
      if s.hasPrefix("hsl") {
        guard nums.count >= 3 else { return nil }
        let h = nums[0] / 360, sat = nums[1] / 100, l = nums[2] / 100
        return hslToColor(h: h, s: sat, l: l, a: nums.count >= 4 ? nums[3] : 1)
      }
      // cmyk
      guard nums.count >= 4 else { return nil }
      let c = nums[0] / 100, m = nums[1] / 100, y = nums[2] / 100, k = nums[3] / 100
      return NSColor(srgbRed: (1 - c) * (1 - k), green: (1 - m) * (1 - k),
                     blue: (1 - y) * (1 - k), alpha: 1)
    }

    // 纯 HEX：3 / 6 / 8 位
    guard s.allSatisfy({ $0.isHexDigit }) else { return nil }
    if s.count == 3 {
      let d = s.map { String($0) + String($0) }.joined()
      s = d
    }
    guard s.count == 6 || s.count == 8, let v = UInt32(s, radix: 16) else { return nil }
    if s.count == 6 {
      return NSColor(srgbRed: CGFloat((v >> 16) & 0xFF) / 255,
                     green: CGFloat((v >> 8) & 0xFF) / 255,
                     blue: CGFloat(v & 0xFF) / 255, alpha: 1)
    }
    // # 开头的 8 位按 CSS 的 RRGGBBAA（Android 的 AARRGGBB 请用 0x 前缀）
    let b0 = (v >> 24) & 0xFF, b1 = (v >> 16) & 0xFF, b2 = (v >> 8) & 0xFF, b3 = v & 0xFF
    return NSColor(srgbRed: CGFloat(b0) / 255, green: CGFloat(b1) / 255,
                   blue: CGFloat(b2) / 255, alpha: CGFloat(b3) / 255)
  }

  private static func numbers(in s: String) -> [Double] {
    var out: [Double] = []
    var cur = ""
    for ch in s {
      if ch.isNumber || ch == "." || ch == "-" {
        cur.append(ch)
      } else if !cur.isEmpty {
        if let d = Double(cur) { out.append(d) }
        cur = ""
      }
    }
    if !cur.isEmpty, let d = Double(cur) { out.append(d) }
    return out
  }

  private static func hslToColor(h: Double, s: Double, l: Double, a: Double) -> NSColor {
    let sat = min(max(s, 0), 1), lig = min(max(l, 0), 1)
    if sat == 0 {
      return NSColor(srgbRed: CGFloat(lig), green: CGFloat(lig), blue: CGFloat(lig), alpha: CGFloat(a))
    }
    let q = lig < 0.5 ? lig * (1 + sat) : lig + sat - lig * sat
    let p = 2 * lig - q
    func f(_ t0: Double) -> CGFloat {
      var t = t0
      if t < 0 { t += 1 }
      if t > 1 { t -= 1 }
      if t < 1.0 / 6 { return CGFloat(p + (q - p) * 6 * t) }
      if t < 0.5 { return CGFloat(q) }
      if t < 2.0 / 3 { return CGFloat(p + (q - p) * (2.0 / 3 - t) * 6) }
      return CGFloat(p)
    }
    let hh = min(max(h, 0), 1)
    return NSColor(srgbRed: f(hh + 1.0 / 3), green: f(hh), blue: f(hh - 1.0 / 3),
                   alpha: CGFloat(min(max(a, 0), 1)))
  }
}

final class ColorView: NSView {
  var onUse: ((String) -> Void)?
  var onCopy: ((String) -> Void)?
  var onPick: (() -> Void)?
  var onClose: (() -> Void)?

  // 布局（左下原点）
  private let titleH: CGFloat = 36
  private let pad: CGFloat = 12
  private var titleRect: NSRect {
    NSRect(x: 0, y: bounds.height - titleH, width: bounds.width, height: titleH)
  }
  private var svRect: NSRect { NSRect(x: pad, y: 320, width: 170, height: 120) }
  private var swatchRect: NSRect { NSRect(x: 194, y: 368, width: 72, height: 72) }
  private var fieldRect: NSRect { NSRect(x: 194, y: 328, width: 162, height: 30) }
  private var applyRect: NSRect { NSRect(x: 360, y: 328, width: 48, height: 30) }
  private var hueRect: NSRect { NSRect(x: pad, y: 294, width: bounds.width - pad * 2, height: 14) }
  private var alphaRect: NSRect { NSRect(x: pad, y: 270, width: bounds.width - pad * 2, height: 14) }
  private func rowRect(_ i: Int) -> NSRect {
    NSRect(x: pad, y: 50 + CGFloat(7 - i) * 26, width: bounds.width - pad * 2, height: 24)
  }
  private func rowUseRect(_ i: Int) -> NSRect {
    let r = rowRect(i)
    return NSRect(x: r.maxX - 8 - 40 - 6 - 40, y: r.midY - 9, width: 40, height: 18)
  }
  private func rowCopyRect(_ i: Int) -> NSRect {
    let r = rowRect(i)
    return NSRect(x: r.maxX - 8 - 40, y: r.midY - 9, width: 40, height: 18)
  }
  private func recentRect(_ i: Int) -> NSRect {
    NSRect(x: pad + CGFloat(i) * 34, y: 10, width: 28, height: 28)
  }
  private var pickRect: NSRect {
    NSRect(x: bounds.width - 74, y: bounds.height - titleH + 6, width: 26, height: 24)
  }
  private var closeRect: NSRect {
    NSRect(x: bounds.width - 36, y: bounds.height - titleH + 6, width: 24, height: 24)
  }

  // 状态
  private var hue: CGFloat = 21
  private var sat: CGFloat = 0.70
  private var val: CGFloat = 1.0
  private var alpha: CGFloat = 1.0
  private var recents: [NSColor] = []
  private var drag: DragTarget = .none
  private var flashUntil: Date?
  private var flashTimer: Timer?
  /// 右下角的短提示（已复制 / 已填入），1.5s 后消失
  private var toast: String?
  private var toastTimer: Timer?

  private let field = ColorField()
  private let recentKey = "heng.color.recent"

  /// 标题栏左侧的彩色图标与吸管图标（SVG 光栅化，见 resources/icon-color-*.png）
  private static let titleIcon = NSImage(named: "icon-color-title")
  private static let pickerIcon = NSImage(named: "icon-color-picker")

  private enum DragTarget { case none, sv, hue, alpha }

  private var currentColor: NSColor {
    ColorFormat.hsvColor(h: hue, s: sat, v: val, a: alpha)
  }

  override var isFlipped: Bool { false }

  /// 面板打开时我们会主动让出焦点（app 变非活跃），这时第一次点击默认只用于
  /// 「激活窗口」，会被 AppKit 吞掉 —— 表现就是点「使用」第一下没反应。
  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

  override init(frame: NSRect) {
    super.init(frame: frame)
    wantsLayer = true
    setupField()
    loadRecents()
    syncFieldFromColor()
  }

  required init?(coder: NSCoder) { nil }

  private func setupField() {
    let r = fieldRect.insetBy(dx: 8, dy: 6)
    field.frame = NSRect(x: r.minX, y: r.minY, width: r.width, height: 18)
    field.font = NSFont.monospacedDigitSystemFont(ofSize: 12, weight: .regular)
    field.isBordered = false
    field.drawsBackground = false
    field.focusRingType = .none
    field.placeholderString = "#FF8F4D / rgb(255,143,77)"
    field.lineBreakMode = .byClipping
    // 回车不解析（只有「应用」按钮才解析）：挂个空 action，免得回车「叮」一声
    field.target = self
    field.action = #selector(fieldEnter)
    addSubview(field)
  }

  override func updateTrackingAreas() {
    super.updateTrackingAreas()
    for t in trackingAreas { removeTrackingArea(t) }
    addTrackingArea(NSTrackingArea(rect: .zero,
                                   options: [.mouseMoved, .mouseEnteredAndExited, .activeAlways, .inVisibleRect],
                                   owner: self, userInfo: nil))
  }

  // MARK: - 颜色

  func setColor(_ c: NSColor, resetAlpha: Bool = false) {
    guard let rgb = c.usingColorSpace(.sRGB) else { return }
    var h: CGFloat = 0, s: CGFloat = 0, b: CGFloat = 0, a: CGFloat = 0
    rgb.getHue(&h, saturation: &s, brightness: &b, alpha: &a)
    if s > 0.001 { hue = h * 360 }   // 纯灰时保留原色相，色相条不跳
    sat = s
    val = b
    alpha = resetAlpha ? 1 : a
    syncFieldFromColor()
    needsDisplay = true
  }

  /// 输入框是否正在编辑（有字段编辑器）
  var isEditingField: Bool { field.currentEditor() != nil }

  /// 输入框显示当前色（正在编辑时不覆盖用户输入）
  func syncFieldFromColor() {
    guard field.currentEditor() == nil else { return }
    let c = currentColor
    field.stringValue = alpha >= 0.999 ? ColorFormat.hex(c) : ColorFormat.hex8(c)
  }

  private func addRecent(_ c: NSColor) {
    let key = ColorFormat.hex8(c)
    recents.removeAll { ColorFormat.hex8($0) == key }
    recents.insert(c, at: 0)
    if recents.count > 8 { recents.removeLast(recents.count - 8) }
    saveRecents()
    needsDisplay = true
  }

  private func loadRecents() {
    let arr = UserDefaults.standard.stringArray(forKey: recentKey) ?? []
    recents = arr.compactMap { ColorFormat.parse($0) }
    if recents.isEmpty {
      // 没有记录时给几个常用色，别让这一行空着
      recents = ["#FF8F4D", "#FF6178", "#4A90D9", "#34C759", "#FFCC00", "#8E8E93"]
        .compactMap { ColorFormat.parse($0) }
    }
  }

  private func saveRecents() {
    UserDefaults.standard.set(recents.map { ColorFormat.hex8($0) }, forKey: recentKey)
  }

  /// 8 行转换结果（顺序与绘制、点击一致）
  private func rows() -> [(String, String)] {
    let c = currentColor
    return [
      ("HEX", ColorFormat.hex(c)),
      ("HEX8", ColorFormat.hex8(c)),
      ("RGB", ColorFormat.rgb(c)),
      ("RGBA", ColorFormat.rgba(c)),
      ("HSL", ColorFormat.hsl(c)),
      ("HSLA", ColorFormat.hsla(c)),
      ("CMYK", ColorFormat.cmyk(c)),
      ("Android", ColorFormat.argb(c)),
    ]
  }

  // MARK: - 鼠标

  override func mouseDown(with event: NSEvent) {
    let p = convert(event.locationInWindow, from: nil)
    // 点输入框以外的地方一律结束编辑：输入框只在自己被点时才有焦点
    if !fieldRect.contains(p) {
      (window as? ColorPanel)?.endFieldEditing()
    }
    if closeRect.contains(p) { onClose?(); return }
    if pickRect.contains(p) { onPick?(); return }
    if applyRect.contains(p) { applyInput(); return }
    if svRect.contains(p) { drag = .sv; updateSV(p); return }
    if hueRect.contains(p) { drag = .hue; updateHue(p); return }
    if alphaRect.contains(p) { drag = .alpha; updateAlpha(p); return }

    let list = rows()
    for i in 0..<list.count {
      if rowUseRect(i).contains(p) {
        onUse?(list[i].1)
        addRecent(currentColor)
        return
      }
      if rowCopyRect(i).contains(p) {
        HengWindowRenderer.log("COLOR click copy row=\(i) value=\(list[i].1)")
        onCopy?(list[i].1)
        addRecent(currentColor)
        showToast("已复制")
        return
      }
    }
    for (i, c) in recents.enumerated() where recentRect(i).contains(p) {
      setColor(c)
      return
    }
    if titleRect.contains(p) {
      // 交给 AppKit 自己拖：手算偏移在多屏/缩放/窗口刚移动过时容易错位，
      // performDrag 内部按鼠标与窗口的真实关系走，按下即跟手。
      window?.performDrag(with: event)
      (window as? ColorPanel)?.clampToScreen()
    }
  }

  override func mouseDragged(with event: NSEvent) {
    let p = convert(event.locationInWindow, from: nil)
    switch drag {
    case .sv: updateSV(p)
    case .hue: updateHue(p)
    case .alpha: updateAlpha(p)
    case .none: break
    }
  }

  override func mouseUp(with event: NSEvent) {
    drag = .none
  }

  override func mouseMoved(with event: NSEvent) {
    let p = convert(event.locationInWindow, from: nil)
    if svRect.contains(p) || hueRect.contains(p) || alphaRect.contains(p) {
      NSCursor.crosshair.set()
      return
    }
    if applyRect.contains(p) { NSCursor.pointingHand.set(); return }
    let list = rows()
    for i in 0..<list.count where rowUseRect(i).contains(p) || rowCopyRect(i).contains(p) {
      NSCursor.pointingHand.set()
      return
    }
    for i in recents.indices where recentRect(i).contains(p) {
      NSCursor.pointingHand.set()
      return
    }
    NSCursor.arrow.set()
  }

  override func mouseExited(with event: NSEvent) {
    NSCursor.arrow.set()
  }

  private func updateSV(_ p: NSPoint) {
    let r = svRect
    sat = min(max((p.x - r.minX) / r.width, 0), 1)
    val = min(max((p.y - r.minY) / r.height, 0), 1)
    syncFieldFromColor()
    needsDisplay = true
  }

  private func updateHue(_ p: NSPoint) {
    let r = hueRect
    hue = min(max((p.x - r.minX) / r.width, 0), 1) * 360
    syncFieldFromColor()
    needsDisplay = true
  }

  private func updateAlpha(_ p: NSPoint) {
    let r = alphaRect
    alpha = min(max((p.x - r.minX) / r.width, 0), 1)
    syncFieldFromColor()
    needsDisplay = true
  }

  // MARK: - 输入框

  @objc private func fieldEnter() {
    // 故意什么都不做：解析只走「应用」按钮
  }

  /// 只有点「应用」才解析；回车 / 失焦都不自动解析
  private func applyInput() {
    let text = field.stringValue
    guard let c = ColorFormat.parse(text) else {
      flashError()
      return
    }
    // 先结束编辑，syncFieldFromColor 才会把输入框规范成 #RRGGBB(AA)
    (window as? ColorPanel)?.endFieldEditing()
    setColor(c)
  }

  func showToast(_ text: String) {
    toast = text
    needsDisplay = true
    window?.displayIfNeeded()
    toastTimer?.invalidate()
    toastTimer = Timer.scheduledTimer(withTimeInterval: 1.5, repeats: false) { [weak self] _ in
      self?.toast = nil
      self?.needsDisplay = true
    }
  }

  private func flashError() {
    flashUntil = Date().addingTimeInterval(1)
    needsDisplay = true
    flashTimer?.invalidate()
    flashTimer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: false) { [weak self] _ in
      self?.flashUntil = nil
      self?.needsDisplay = true
    }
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
    drawSV()
    drawInfo()
    drawFieldBox()
    drawBars()
    drawRows()
    drawRecents()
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

    Self.titleIcon?.draw(in: NSRect(x: 12, y: r.midY - 8, width: 16, height: 16))
    NSAttributedString(string: "颜色", attributes: [
      .font: NSFont.systemFont(ofSize: 13, weight: .medium),
      .foregroundColor: NSColor.labelColor,
    ]).draw(at: NSPoint(x: 34, y: r.midY - 8))

    let name = NSAttributedString(string: "衡", attributes: [
      .font: NSFont.systemFont(ofSize: 13, weight: .medium),
      .foregroundColor: NSColor.tertiaryLabelColor,
    ])
    name.draw(at: NSPoint(x: (bounds.width - name.size().width) / 2,
                          y: r.midY - name.size().height / 2))

    Self.pickerIcon?.draw(in: NSRect(x: pickRect.midX - 8, y: pickRect.midY - 8,
                                    width: 16, height: 16))

    let c = NSPoint(x: closeRect.midX, y: closeRect.midY)
    let circle = NSBezierPath(ovalIn: NSRect(x: c.x - 9, y: c.y - 9, width: 18, height: 18))
    NSColor.systemRed.withAlphaComponent(0.9).setFill()
    circle.fill()
    drawIcon("xmark", in: NSRect(x: c.x - 5, y: c.y - 5, width: 10, height: 10), tint: .white)
  }

  private func drawSV() {
    let r = svRect
    let box = NSBezierPath(roundedRect: r, xRadius: 6, yRadius: 6)
    NSGraphicsContext.saveGraphicsState()
    box.addClip()
    let hueColor = ColorFormat.hsvColor(h: hue, s: 1, v: 1, a: 1)
    NSGradient(starting: .white, ending: hueColor)?.draw(in: r, angle: 0)
    NSGradient(starting: NSColor(white: 0, alpha: 0), ending: NSColor(white: 0, alpha: 1))?
      .draw(in: r, angle: -90)
    NSGraphicsContext.restoreGraphicsState()
    NSColor.separatorColor.setStroke()
    box.lineWidth = 1
    box.stroke()

    let px = r.minX + sat * r.width
    let py = r.minY + val * r.height
    let ring = NSBezierPath(ovalIn: NSRect(x: px - 5, y: py - 5, width: 10, height: 10))
    ring.lineWidth = 2
    NSColor.white.setStroke()
    ring.stroke()
    let inner = NSBezierPath(ovalIn: NSRect(x: px - 4, y: py - 4, width: 8, height: 8))
    inner.lineWidth = 1
    NSColor.black.withAlphaComponent(0.5).setStroke()
    inner.stroke()
  }

  private func drawInfo() {
    // 色块（棋盘底看透明度）
    let sw = swatchRect
    let sp = NSBezierPath(roundedRect: sw, xRadius: 8, yRadius: 8)
    drawChecker(sw, clip: sp)
    NSGraphicsContext.saveGraphicsState()
    sp.addClip()
    currentColor.setFill()
    sw.fill()
    NSGraphicsContext.restoreGraphicsState()
    NSColor.separatorColor.setStroke()
    sp.lineWidth = 1
    sp.stroke()

    guard let rgb = currentColor.usingColorSpace(.sRGB) else { return }
    NSAttributedString(string: ColorFormat.hex(rgb), attributes: [
      .font: NSFont.monospacedDigitSystemFont(ofSize: 17, weight: .semibold),
      .foregroundColor: NSColor.labelColor,
    ]).draw(at: NSPoint(x: sw.maxX + 12, y: 416))

    NSAttributedString(string: String(format: "R %d  G %d  B %d",
                                      Int((rgb.redComponent * 255).rounded()),
                                      Int((rgb.greenComponent * 255).rounded()),
                                      Int((rgb.blueComponent * 255).rounded())), attributes: [
      .font: NSFont.systemFont(ofSize: 11),
      .foregroundColor: NSColor.secondaryLabelColor,
    ]).draw(at: NSPoint(x: sw.maxX + 12, y: 396))

    NSAttributedString(string: String(format: "H %.0f°  S %d%%  V %d%%",
                                      hue, Int((sat * 100).rounded()),
                                      Int((val * 100).rounded())), attributes: [
      .font: NSFont.systemFont(ofSize: 11),
      .foregroundColor: NSColor.secondaryLabelColor,
    ]).draw(at: NSPoint(x: sw.maxX + 12, y: 378))
  }

  /// 输入框底 + 应用按钮（输入框本体是 NSTextField 子视图）
  private func drawFieldBox() {
    let r = fieldRect
    let box = NSBezierPath(roundedRect: r, xRadius: 8, yRadius: 8)
    NSColor.white.setFill()
    box.fill()
    if let until = flashUntil, until > Date() {
      NSColor.systemRed.setStroke()
      box.lineWidth = 1.5
    } else {
      NSColor.separatorColor.setStroke()
      box.lineWidth = 1
    }
    box.stroke()

    let a = applyRect
    let btn = NSBezierPath(roundedRect: a, xRadius: 8, yRadius: 8)
    NSColor.controlAccentColor.setFill()
    btn.fill()
    let t = NSAttributedString(string: "应用", attributes: [
      .font: NSFont.systemFont(ofSize: 12, weight: .medium),
      .foregroundColor: NSColor.white,
    ])
    t.draw(at: NSPoint(x: a.midX - t.size().width / 2, y: a.midY - t.size().height / 2))
  }

  private func drawBars() {
    // 色相条
    let h = hueRect
    let hb = NSBezierPath(roundedRect: h, xRadius: 7, yRadius: 7)
    NSGraphicsContext.saveGraphicsState()
    hb.addClip()
    let stops: [NSColor] = stride(from: 0.0, through: 1.0, by: 1.0 / 6.0).map {
      ColorFormat.hsvColor(h: CGFloat($0) * 360, s: 1, v: 1, a: 1)
    }
    NSGradient(colors: stops)?.draw(in: h, angle: 0)
    NSGraphicsContext.restoreGraphicsState()
    NSColor.separatorColor.setStroke()
    hb.lineWidth = 1
    hb.stroke()
    drawKnob(x: h.minX + hue / 360 * h.width, cy: h.midY)

    // 透明度条
    let a = alphaRect
    let ab = NSBezierPath(roundedRect: a, xRadius: 7, yRadius: 7)
    drawChecker(a, clip: ab)
    NSGraphicsContext.saveGraphicsState()
    ab.addClip()
    let base = ColorFormat.hsvColor(h: hue, s: sat, v: val, a: 1)
    NSGradient(starting: base.withAlphaComponent(0), ending: base.withAlphaComponent(1))?
      .draw(in: a, angle: 0)
    NSGraphicsContext.restoreGraphicsState()
    NSColor.separatorColor.setStroke()
    ab.lineWidth = 1
    ab.stroke()
    drawKnob(x: a.minX + alpha * a.width, cy: a.midY)
  }

  private func drawKnob(x: CGFloat, cy: CGFloat) {
    let knob = NSBezierPath(ovalIn: NSRect(x: x - 6, y: cy - 6, width: 12, height: 12))
    NSColor.white.setFill()
    knob.fill()
    NSColor.black.withAlphaComponent(0.35).setStroke()
    knob.lineWidth = 1
    knob.stroke()
  }

  private func drawRows() {
    for (i, row) in rows().enumerated() {
      let r = rowRect(i)
      NSAttributedString(string: row.0, attributes: [
        .font: NSFont.systemFont(ofSize: 11),
        .foregroundColor: NSColor.tertiaryLabelColor,
      ]).draw(at: NSPoint(x: r.minX + 8, y: r.midY - 7))

      let use = rowUseRect(i)
      let copy = rowCopyRect(i)
      let ub = NSBezierPath(roundedRect: use, xRadius: 4, yRadius: 4)
      NSColor.controlAccentColor.setFill()
      ub.fill()
      let ut = NSAttributedString(string: "使用", attributes: [
        .font: NSFont.systemFont(ofSize: 10, weight: .medium),
        .foregroundColor: NSColor.white,
      ])
      ut.draw(at: NSPoint(x: use.midX - ut.size().width / 2, y: use.midY - ut.size().height / 2))

      let cb = NSBezierPath(roundedRect: copy, xRadius: 4, yRadius: 4)
      NSColor.labelColor.withAlphaComponent(0.07).setFill()
      cb.fill()
      let ct = NSAttributedString(string: "复制", attributes: [
        .font: NSFont.systemFont(ofSize: 10, weight: .medium),
        .foregroundColor: NSColor.labelColor,
      ])
      ct.draw(at: NSPoint(x: copy.midX - ct.size().width / 2, y: copy.midY - ct.size().height / 2))

      let v = NSAttributedString(string: row.1, attributes: [
        .font: NSFont.monospacedDigitSystemFont(ofSize: 12, weight: .regular),
        .foregroundColor: NSColor.labelColor,
      ])
      v.draw(at: NSPoint(x: use.minX - 10 - v.size().width, y: r.midY - v.size().height / 2))
    }
  }

  private func drawRecents() {
    for (i, c) in recents.enumerated() where i < 8 {
      let r = recentRect(i)
      let p = NSBezierPath(roundedRect: r, xRadius: 6, yRadius: 6)
      c.setFill()
      p.fill()
      NSColor.separatorColor.setStroke()
      p.lineWidth = 1
      p.stroke()
    }
    if let toast {
      let t = NSAttributedString(string: toast, attributes: [
        .font: NSFont.systemFont(ofSize: 11, weight: .medium),
        .foregroundColor: NSColor.secondaryLabelColor,
      ])
      t.draw(at: NSPoint(x: bounds.width - pad - t.size().width, y: 17))
    }
  }

  /// 棋盘格（表示透明）
  private func drawChecker(_ r: NSRect, clip: NSBezierPath) {
    NSGraphicsContext.saveGraphicsState()
    clip.addClip()
    NSColor.white.setFill()
    r.fill()
    NSColor(white: 0.88, alpha: 1).setFill()
    let s: CGFloat = 6
    var y = r.minY
    var row = 0
    while y < r.maxY {
      var x = r.minX + (row % 2 == 0 ? 0 : s)
      while x < r.maxX {
        NSRect(x: x, y: y, width: s, height: s).fill()
        x += s * 2
      }
      y += s
      row += 1
    }
    NSGraphicsContext.restoreGraphicsState()
  }

  private func drawIcon(_ name: String, in rect: NSRect, tint: NSColor) {
    let cfg = NSImage.SymbolConfiguration(paletteColors: [tint])
    guard let img = NSImage(systemSymbolName: name, accessibilityDescription: nil)?
      .withSymbolConfiguration(cfg) else { return }
    img.draw(in: rect)
  }
}
