//
//  ClipboardPanel.swift
//  Squirrel
//
//  云剪贴板历史浮窗：展示端到端加密同步的跨设备剪贴板记录。
//  与 ColorPanel 相同，采用非激活 NSPanel（不抢宿主焦点），点击条目直接上屏或粘贴到宿主。
//

import AppKit
import ApplicationServices

extension Notification.Name {
  static let hengClipboardDidReceive = Notification.Name("HengClipboardDidReceive")
}

private let clipPanelSize = NSSize(width: 400, height: 500)

private struct ClipboardRecord: Decodable {
  let id: Int64
  let installation_id: String
  let device_name: String
  let platform: String
  let text: String
  let decrypt_ok: Bool
  let pinned: Bool
  let created_at: Int64
  let is_self: Bool
}

final class ClipboardPanel: NSPanel {
  static let shared = ClipboardPanel()

  /// 避免为了做鼠标命中判定而提前实例化整棵视图树
  private(set) static var exists = false

  private let rootView = ClipboardPanelView(frame: NSRect(origin: .zero, size: clipPanelSize))
  private var allItems: [ClipboardRecord] = []
  private var searchText: String = ""
  private var privacyMasked: Bool = false
  private var isLoading: Bool = false
  private var lastError: String?
  private static var axPrompted = false

  private init() {
    super.init(
      contentRect: NSRect(origin: .zero, size: clipPanelSize),
      styleMask: [.borderless, .nonactivatingPanel],
      backing: .buffered,
      defer: false
    )
    isOpaque = false
    backgroundColor = .clear
    hasShadow = true
    level = .init(Int(CGShieldingWindowLevel()))
    hidesOnDeactivate = false
    isReleasedWhenClosed = false
    collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle]
    ignoresMouseEvents = false
    acceptsMouseMovedEvents = true
    contentView = rootView

    rootView.onSearchChanged = { [weak self] q in
      self?.searchText = q
      self?.applyFilterAndRender()
    }
    rootView.onToggleMask = { [weak self] in
      guard let self else { return }
      self.privacyMasked.toggle()
      self.rootView.setPrivacyMasked(self.privacyMasked)
      self.applyFilterAndRender()
    }
    rootView.onRefresh = { [weak self] in self?.refresh(showSpinner: true) }
    rootView.onClear = { [weak self] in self?.clearNonPinned() }
    rootView.onClose = { [weak self] in self?.orderOut(nil) }
    rootView.onOpenSettings = { [weak self] in
      self?.orderOut(nil)
      SquirrelInputController.lastActive?.openSettings()
    }
    rootView.onInsert = { [weak self] text in self?.insertToHost(text) }
    rootView.onCopy = { [weak self] text in self?.copyOnly(text) }
    rootView.onPin = { [weak self] id, pinned in self?.setPinned(id: id, pinned: pinned) }
    rootView.onDelete = { [weak self] id in self?.deleteItem(id: id) }

    NotificationCenter.default.addObserver(
      self,
      selector: #selector(handleRemoteClip),
      name: .hengClipboardDidReceive,
      object: nil
    )
    Self.exists = true
  }

  private(set) var keyAllowed = false
  override var canBecomeKey: Bool { keyAllowed }
  override var canBecomeMain: Bool { false }

  func beginFieldEditing() {
    keyAllowed = true
  }

  func endFieldEditing() {
    if rootView.isEditingSearch { makeFirstResponder(nil) }
    keyAllowed = false
  }

  func toggle() {
    if isVisible { orderOut(nil) } else { show() }
  }

  func show() {
    if let screen = NSScreen.main {
      let vf = screen.visibleFrame
      setFrameOrigin(NSPoint(x: vf.maxX - frame.width - 20, y: vf.minY + 20))
    }
    clampToScreen()
    endFieldEditing()
    orderFrontRegardless()
    if NSApp.isActive {
      if #available(macOS 14.0, *) { NSApp.deactivate() }
    }
    refresh(showSpinner: allItems.isEmpty)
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

  @objc private func handleRemoteClip() {
    guard isVisible else { return }
    refresh(showSpinner: false)
  }

  // MARK: - 数据拉取与操作

  func refresh(showSpinner: Bool = false) {
    if showSpinner {
      isLoading = true
      rootView.renderStatus(loading: true, error: nil, items: [], masked: privacyMasked, totalCount: allItems.count)
    }
    DispatchQueue.global(qos: .userInitiated).async { [weak self] in
      var outPtr: UnsafeMutablePointer<CChar>?
      let rc = heng_clipboard_list(80, &outPtr)
      let jsonStr: String?
      if rc == 1, let p = outPtr {
        jsonStr = String(cString: p)
        heng_free_string(p)
      } else {
        jsonStr = nil
      }
      let errStr: String? = (rc == 1)
        ? nil
        : (heng_last_error().map { String(cString: $0) } ?? "拉取剪贴板失败")

      let decoded: [ClipboardRecord]
      let finalErr: String?
      if let jsonStr, let data = jsonStr.data(using: .utf8) {
        if let list = try? JSONDecoder().decode([ClipboardRecord].self, from: data) {
          decoded = list
          finalErr = nil
        } else {
          decoded = []
          finalErr = "解析剪贴板数据失败"
        }
      } else {
        decoded = []
        finalErr = errStr
      }

      DispatchQueue.main.async { [weak self] in
        guard let self else { return }
        self.isLoading = false
        self.lastError = finalErr
        if finalErr == nil {
          self.allItems = decoded
        }
        self.applyFilterAndRender()
      }
    }
  }

  private func applyFilterAndRender() {
    let q = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    let filtered: [ClipboardRecord]
    if q.isEmpty {
      filtered = allItems
    } else {
      filtered = allItems.filter { item in
        item.text.lowercased().contains(q)
          || item.device_name.lowercased().contains(q)
          || item.platform.lowercased().contains(q)
      }
    }
    rootView.renderStatus(
      loading: isLoading,
      error: lastError,
      items: filtered,
      masked: privacyMasked,
      totalCount: allItems.count
    )
  }

  private func setPinned(id: Int64, pinned: Bool) {
    DispatchQueue.global(qos: .userInitiated).async { [weak self] in
      let rc = heng_clipboard_pin(id, pinned ? 1 : 0)
      let err = rc == 1 ? nil : (heng_last_error().map { String(cString: $0) } ?? "操作失败")
      DispatchQueue.main.async {
        guard let self else { return }
        if let err {
          self.rootView.showToast(err)
        } else {
          self.rootView.showToast(pinned ? "已置顶" : "已取消置顶")
          self.refresh(showSpinner: false)
        }
      }
    }
  }

  private func deleteItem(id: Int64) {
    DispatchQueue.global(qos: .userInitiated).async { [weak self] in
      let rc = heng_clipboard_delete(id)
      let err = rc == 1 ? nil : (heng_last_error().map { String(cString: $0) } ?? "删除失败")
      DispatchQueue.main.async {
        guard let self else { return }
        if let err {
          self.rootView.showToast(err)
        } else {
          self.allItems.removeAll { $0.id == id }
          self.applyFilterAndRender()
          self.rootView.showToast("已删除")
        }
      }
    }
  }

  private func clearNonPinned() {
    DispatchQueue.global(qos: .userInitiated).async { [weak self] in
      let rc = heng_clipboard_clear()
      let err = rc == 1 ? nil : (heng_last_error().map { String(cString: $0) } ?? "清空失败")
      DispatchQueue.main.async {
        guard let self else { return }
        if let err {
          self.rootView.showToast(err)
        } else {
          self.allItems.removeAll { !$0.pinned }
          self.applyFilterAndRender()
          self.rootView.showToast("已清空非置顶记录")
        }
      }
    }
  }

  // MARK: - 复制与上屏

  private func writeSystemPasteboardWithoutEcho(_ text: String) {
    let pb = NSPasteboard.general
    pb.clearContents()
    pb.setString(text, forType: .string)
    // 同步推进变更计数，防止本地剪贴板监听器把刚选中的历史记录再推回云端
    SquirrelApplicationDelegate.markPasteboardObserved(pb.changeCount)
  }

  private func copyOnly(_ text: String) {
    writeSystemPasteboardWithoutEcho(text)
    rootView.showToast("已复制到剪贴板")
  }

  private func insertToHost(_ text: String) {
    if SquirrelInputController.insertTextToActive(text) {
      rootView.showToast("已上屏")
      return
    }
    writeSystemPasteboardWithoutEcho(text)
    guard AXIsProcessTrusted() else {
      if !Self.axPrompted {
        Self.axPrompted = true
        let opts = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true]
        _ = AXIsProcessTrustedWithOptions(opts as CFDictionary)
      }
      rootView.showToast("已复制（未授权辅助功能）")
      return
    }
    guard let target = hostApplication() else {
      rootView.showToast("已复制")
      return
    }
    if !target.isActive { target.activate(options: [.activateIgnoringOtherApps]) }
    waitFrontmost(target, tries: 30) { [weak self] in
      self?.rootView.showToast("已粘贴")
    }
  }

  private func hostApplication() -> NSRunningApplication? {
    let own = ProcessInfo.processInfo.processIdentifier
    let last = SquirrelInputController.lastClientApp
    if !last.isEmpty,
       let app = NSRunningApplication.runningApplications(withBundleIdentifier: last).first,
       app.processIdentifier != own {
      return app
    }
    let front = NSWorkspace.shared.frontmostApplication
    return front?.processIdentifier == own ? nil : front
  }

  private func waitFrontmost(_ target: NSRunningApplication, tries: Int, done: @escaping () -> Void) {
    if NSWorkspace.shared.frontmostApplication?.processIdentifier == target.processIdentifier {
      DispatchQueue.main.asyncAfter(deadline: .now() + 0.08) {
        SoftKey.postShortcut(keycode: 9, flags: .maskCommand)
        done()
      }
      return
    }
    guard tries > 0 else {
      rootView.showToast("已复制")
      return
    }
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.04) { [weak self] in
      self?.waitFrontmost(target, tries: tries - 1, done: done)
    }
  }
}

// MARK: - 搜索框（点击时才允许面板成为 key）

private final class ClipboardSearchField: NSTextField {
  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

  override func mouseDown(with event: NSEvent) {
    if let panel = window as? ClipboardPanel {
      panel.beginFieldEditing()
      if !NSApp.isActive { NSApp.activate(ignoringOtherApps: true) }
      panel.makeKeyAndOrderFront(nil)
    }
    super.mouseDown(with: event)
  }
}

private final class FlippedStackView: NSView {
  override var isFlipped: Bool { true }
}

// MARK: - 面板主视图

private final class ClipboardPanelView: NSView, NSTextFieldDelegate {
  var onSearchChanged: ((String) -> Void)?
  var onToggleMask: (() -> Void)?
  var onRefresh: (() -> Void)?
  var onClear: (() -> Void)?
  var onClose: (() -> Void)?
  var onOpenSettings: (() -> Void)?
  var onInsert: ((String) -> Void)?
  var onCopy: ((String) -> Void)?
  var onPin: ((Int64, Bool) -> Void)?
  var onDelete: ((Int64) -> Void)?

  private let titleLabel = NSTextField(labelWithString: "云剪贴板")
  private let countBadge = NSTextField(labelWithString: "")
  private let maskBtn = NSButton(title: "隐", target: nil, action: nil)
  private let refreshBtn = NSButton(title: "刷新", target: nil, action: nil)
  private let clearBtn = NSButton(title: "清空", target: nil, action: nil)
  private let closeBtn = NSButton(title: "✕", target: nil, action: nil)
  private let searchField = ClipboardSearchField(string: "")
  private let scrollView = NSScrollView()
  private let listDoc = FlippedStackView(frame: .zero)
  private let toastLabel = NSTextField(labelWithString: "")
  private var toastTimer: Timer?
  private var dragOrigin: NSPoint?

  var isEditingSearch: Bool {
    window?.firstResponder == searchField.currentEditor()
  }

  override init(frame frameRect: NSRect) {
    super.init(frame: frameRect)
    wantsLayer = true
    layer?.cornerRadius = 12
    layer?.masksToBounds = true
    setupUI()
  }

  required init?(coder: NSCoder) { fatalError() }

  override func updateLayer() {
    super.updateLayer()
    layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
    layer?.borderWidth = 1
    layer?.borderColor = NSColor.separatorColor.cgColor
  }

  private func setupUI() {
    let w = bounds.width
    let h = bounds.height

    // 标题栏（顶部 42pt，可拖拽）
    titleLabel.font = .systemFont(ofSize: 13.5, weight: .semibold)
    titleLabel.textColor = .labelColor
    titleLabel.frame = NSRect(x: 14, y: h - 32, width: 72, height: 20)
    addSubview(titleLabel)

    countBadge.font = .monospacedDigitSystemFont(ofSize: 11, weight: .medium)
    countBadge.textColor = .secondaryLabelColor
    countBadge.frame = NSRect(x: 84, y: h - 31, width: 70, height: 18)
    addSubview(countBadge)

    let btns: [(NSButton, CGFloat, CGFloat, Selector, String)] = [
      (maskBtn, w - 166, 30, #selector(tapMask), "隐私遮罩（隐藏明文内容）"),
      (refreshBtn, w - 132, 42, #selector(tapRefresh), "刷新云剪贴板"),
      (clearBtn, w - 86, 42, #selector(tapClear), "清空所有非置顶记录"),
      (closeBtn, w - 38, 26, #selector(tapClose), "关闭"),
    ]
    for (b, bx, bw, sel, tip) in btns {
      b.frame = NSRect(x: bx, y: h - 34, width: bw, height: 24)
      b.bezelStyle = .recessed
      b.isBordered = false
      b.wantsLayer = true
      b.layer?.cornerRadius = 6
      b.layer?.backgroundColor = NSColor.quaternaryLabelColor.withAlphaComponent(0.18).cgColor
      b.font = .systemFont(ofSize: 11.5, weight: .medium)
      b.contentTintColor = .labelColor
      b.target = self
      b.action = sel
      b.toolTip = tip
      addSubview(b)
    }

    // 搜索框
    searchField.frame = NSRect(x: 12, y: h - 72, width: w - 24, height: 28)
    searchField.placeholderString = "搜索内容或来源设备…（快捷键 Ctrl+Shift+V）"
    searchField.font = .systemFont(ofSize: 12.5)
    searchField.bezelStyle = .roundedBezel
    searchField.focusRingType = .none
    searchField.delegate = self
    addSubview(searchField)

    // 滚动列表区
    scrollView.frame = NSRect(x: 10, y: 12, width: w - 20, height: h - 94)
    scrollView.drawsBackground = false
    scrollView.hasVerticalScroller = true
    scrollView.autohidesScrollers = true
    scrollView.borderType = .noBorder
    scrollView.documentView = listDoc
    addSubview(scrollView)

    // 底部浮动提示
    toastLabel.font = .systemFont(ofSize: 12, weight: .medium)
    toastLabel.textColor = .white
    toastLabel.alignment = .center
    toastLabel.wantsLayer = true
    toastLabel.layer?.backgroundColor = NSColor.black.withAlphaComponent(0.82).cgColor
    toastLabel.layer?.cornerRadius = 8
    toastLabel.layer?.masksToBounds = true
    toastLabel.isHidden = true
    addSubview(toastLabel)
  }

  func setPrivacyMasked(_ masked: Bool) {
    maskBtn.title = masked ? "显" : "隐"
    maskBtn.layer?.backgroundColor = masked
      ? NSColor.controlAccentColor.withAlphaComponent(0.24).cgColor
      : NSColor.quaternaryLabelColor.withAlphaComponent(0.18).cgColor
  }

  func showToast(_ msg: String) {
    toastTimer?.invalidate()
    toastLabel.stringValue = "  \(msg)  "
    toastLabel.sizeToFit()
    let tw = min(bounds.width - 32, toastLabel.frame.width + 16)
    let th: CGFloat = 28
    toastLabel.frame = NSRect(x: (bounds.width - tw) / 2, y: 20, width: tw, height: th)
    toastLabel.isHidden = false
    toastTimer = Timer.scheduledTimer(withTimeInterval: 1.8, repeats: false) { [weak self] _ in
      self?.toastLabel.isHidden = true
    }
  }

  func renderStatus(
    loading: Bool,
    error: String?,
    items: [ClipboardRecord],
    masked: Bool,
    totalCount: Int
  ) {
    countBadge.stringValue = totalCount > 0 ? "\(totalCount) 条" : ""
    listDoc.subviews.forEach { $0.removeFromSuperview() }
    let w = scrollView.contentSize.width

    if loading {
      let lbl = NSTextField(labelWithString: "正在加载云剪贴板…")
      lbl.font = .systemFont(ofSize: 13)
      lbl.textColor = .secondaryLabelColor
      lbl.alignment = .center
      lbl.frame = NSRect(x: 0, y: 80, width: w, height: 22)
      listDoc.addSubview(lbl)
      listDoc.frame = NSRect(x: 0, y: 0, width: w, height: max(200, scrollView.bounds.height))
      return
    }

    if let error {
      let lbl = NSTextField(wrappingLabelWithString: error)
      lbl.font = .systemFont(ofSize: 13)
      lbl.textColor = .secondaryLabelColor
      lbl.alignment = .center
      lbl.frame = NSRect(x: 20, y: 70, width: w - 40, height: 48)
      listDoc.addSubview(lbl)

      let btn = NSButton(title: "前往设置", target: self, action: #selector(tapSettings))
      btn.bezelStyle = .rounded
      btn.frame = NSRect(x: (w - 96) / 2, y: 128, width: 96, height: 28)
      listDoc.addSubview(btn)

      listDoc.frame = NSRect(x: 0, y: 0, width: w, height: max(200, scrollView.bounds.height))
      return
    }

    if items.isEmpty {
      let emptyMsg = searchTextNonEmpty()
        ? "没有匹配的剪贴板记录"
        : "暂无云剪贴板记录\n复制文本后会自动端到端加密同步到这里"
      let lbl = NSTextField(wrappingLabelWithString: emptyMsg)
      lbl.font = .systemFont(ofSize: 12.5)
      lbl.textColor = .secondaryLabelColor
      lbl.alignment = .center
      lbl.frame = NSRect(x: 20, y: 80, width: w - 40, height: 44)
      listDoc.addSubview(lbl)
      listDoc.frame = NSRect(x: 0, y: 0, width: w, height: max(200, scrollView.bounds.height))
      return
    }

    var y: CGFloat = 2
    for item in items {
      let card = ClipboardItemCard(
        width: w - 4,
        item: item,
        masked: masked,
        onInsert: { [weak self] t in
          (self?.window as? ClipboardPanel)?.endFieldEditing()
          self?.onInsert?(t)
        },
        onCopy: { [weak self] t in
          (self?.window as? ClipboardPanel)?.endFieldEditing()
          self?.onCopy?(t)
        },
        onPin: { [weak self] id, pin in
          (self?.window as? ClipboardPanel)?.endFieldEditing()
          self?.onPin?(id, pin)
        },
        onDelete: { [weak self] id in
          (self?.window as? ClipboardPanel)?.endFieldEditing()
          self?.onDelete?(id)
        }
      )
      card.frame.origin = NSPoint(x: 2, y: y)
      listDoc.addSubview(card)
      y += card.frame.height + 6
    }
    listDoc.frame = NSRect(x: 0, y: 0, width: w, height: max(y + 4, scrollView.bounds.height))
  }

  private func searchTextNonEmpty() -> Bool {
    !searchField.stringValue.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
  }

  // MARK: - 拖动标题栏

  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

  override func mouseDown(with event: NSEvent) {
    let p = convert(event.locationInWindow, from: nil)
    if p.y >= bounds.height - 40 {
      (window as? ClipboardPanel)?.endFieldEditing()
      dragOrigin = NSEvent.mouseLocation
    } else {
      (window as? ClipboardPanel)?.endFieldEditing()
      super.mouseDown(with: event)
    }
  }

  override func mouseDragged(with event: NSEvent) {
    guard let start = dragOrigin, let win = window else { return }
    let cur = NSEvent.mouseLocation
    win.setFrameOrigin(NSPoint(x: win.frame.origin.x + cur.x - start.x,
                               y: win.frame.origin.y + cur.y - start.y))
    dragOrigin = cur
  }

  override func mouseUp(with event: NSEvent) {
    if dragOrigin != nil {
      dragOrigin = nil
      (window as? ClipboardPanel)?.clampToScreen()
    }
    super.mouseUp(with: event)
  }

  // MARK: - NSTextFieldDelegate

  func controlTextDidChange(_ obj: Notification) {
    onSearchChanged?(searchField.stringValue)
  }

  func control(_ control: NSControl, textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
    if commandSelector == #selector(NSResponder.cancelOperation(_:)) {
      if !searchField.stringValue.isEmpty {
        searchField.stringValue = ""
        onSearchChanged?("")
      } else {
        onClose?()
      }
      return true
    }
    return false
  }

  @objc private func tapMask() { onToggleMask?() }
  @objc private func tapRefresh() { onRefresh?() }
  @objc private func tapClear() { onClear?() }
  @objc private func tapClose() { onClose?() }
  @objc private func tapSettings() { onOpenSettings?() }
}

// MARK: - 单条剪贴板卡片

private final class ClipboardItemCard: NSView {
  private let item: ClipboardRecord
  private let onInsert: (String) -> Void
  private let onCopy: (String) -> Void
  private let onPin: (Int64, Bool) -> Void
  private let onDelete: (Int64) -> Void

  init(
    width: CGFloat,
    item: ClipboardRecord,
    masked: Bool,
    onInsert: @escaping (String) -> Void,
    onCopy: @escaping (String) -> Void,
    onPin: @escaping (Int64, Bool) -> Void,
    onDelete: @escaping (Int64) -> Void
  ) {
    self.item = item
    self.onInsert = onInsert
    self.onCopy = onCopy
    self.onPin = onPin
    self.onDelete = onDelete

    let previewText: String
    if !item.decrypt_ok {
      previewText = "🔒 口令不匹配，无法解密此条记录"
    } else if masked {
      previewText = "••••••••••••（隐私模式已隐藏）"
    } else {
      let compact = item.text
        .replacingOccurrences(of: "\r\n", with: " ")
        .replacingOccurrences(of: "\n", with: " ")
      previewText = compact.count > 120 ? String(compact.prefix(120)) + "…" : compact
    }

    let textHeight: CGFloat = previewText.count > 26 ? 38 : 22
    let cardH: CGFloat = textHeight + 36
    super.init(frame: NSRect(x: 0, y: 0, width: width, height: cardH))
    wantsLayer = true
    layer?.cornerRadius = 8
    layer?.masksToBounds = true

    // 文本预览
    let body = NSTextField(wrappingLabelWithString: previewText)
    body.font = .systemFont(ofSize: 12.5)
    body.textColor = item.decrypt_ok ? .labelColor : .secondaryLabelColor
    body.maximumNumberOfLines = 2
    body.lineBreakMode = .byTruncatingTail
    body.frame = NSRect(x: 10, y: cardH - textHeight - 8, width: width - 20, height: textHeight)
    addSubview(body)

    // 底部元信息（左）+ 按钮（右）
    let dev = item.is_self
      ? "本机"
      : (item.device_name.isEmpty ? item.platform : "\(item.device_name) · \(item.platform)")
    let pinMark = item.pinned ? "置顶 · " : ""
    let meta = NSTextField(labelWithString: "\(pinMark)\(dev) · \(Self.formatTime(item.created_at))")
    meta.font = .systemFont(ofSize: 10.5)
    meta.textColor = item.pinned ? .controlAccentColor : .secondaryLabelColor
    meta.lineBreakMode = .byTruncatingTail
    meta.frame = NSRect(x: 10, y: 7, width: width - 178, height: 16)
    addSubview(meta)

    var rx = width - 8
    let makeAction: (String, CGFloat, Selector, NSColor) -> Void = { title, bw, sel, tint in
      rx -= bw
      let b = NSButton(title: title, target: self, action: sel)
      b.frame = NSRect(x: rx, y: 5, width: bw, height: 20)
      b.bezelStyle = .recessed
      b.isBordered = false
      b.wantsLayer = true
      b.layer?.cornerRadius = 5
      b.layer?.backgroundColor = tint.withAlphaComponent(0.12).cgColor
      b.font = .systemFont(ofSize: 11, weight: .medium)
      b.contentTintColor = tint
      self.addSubview(b)
      rx -= 4
    }

    makeAction("删", 24, #selector(actDelete), .systemRed)
    makeAction(item.pinned ? "取消" : "置顶", 34, #selector(actPin), .secondaryLabelColor)
    if item.decrypt_ok {
      makeAction("复制", 36, #selector(actCopy), .labelColor)
      makeAction("上屏", 38, #selector(actInsert), .controlAccentColor)
    }
  }

  required init?(coder: NSCoder) { fatalError() }

  override func updateLayer() {
    super.updateLayer()
    layer?.backgroundColor = NSColor.controlBackgroundColor.cgColor
    layer?.borderWidth = item.pinned ? 1 : 0.5
    layer?.borderColor = (item.pinned ? NSColor.controlAccentColor.withAlphaComponent(0.45) : NSColor.separatorColor).cgColor
  }

  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

  override func mouseUp(with event: NSEvent) {
    let p = convert(event.locationInWindow, from: nil)
    if bounds.contains(p), p.y > 26, item.decrypt_ok {
      onInsert(item.text)
    } else {
      super.mouseUp(with: event)
    }
  }

  @objc private func actInsert() { onInsert(item.text) }
  @objc private func actCopy() { onCopy(item.text) }
  @objc private func actPin() { onPin(item.id, !item.pinned) }
  @objc private func actDelete() { onDelete(item.id) }

  private static func formatTime(_ ts: Int64) -> String {
    let now = Int64(Date().timeIntervalSince1970)
    let diff = max(0, now - ts)
    if diff < 60 { return "刚刚" }
    if diff < 3600 { return "\(diff / 60)分钟前" }
    if diff < 86400 { return "\(diff / 3600)小时前" }
    let d = Date(timeIntervalSince1970: TimeInterval(ts))
    let f = DateFormatter()
    f.dateFormat = "MM-dd HH:mm"
    return f.string(from: d)
  }
}
