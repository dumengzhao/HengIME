//
//  TextResultPanel.swift
//  Squirrel
//
//  取字结果面板：左边图片 + 底部工具栏，右边文字区常驻显示。
//

import AppKit
import Foundation

final class ResultPanel: NSPanel {
  var onEscape: (() -> Void)?
  override var canBecomeKey: Bool { true }

  override func cancelOperation(_ sender: Any?) { onEscape?() }
  override func keyDown(with event: NSEvent) {
    if event.keyCode == 53 { onEscape?(); return }
    super.keyDown(with: event)
  }
}

final class TextResultController {
  static let shared = TextResultController()

  private let panel: ResultPanel
  private let imageView = NSImageView()
  private let statusLabel = NSTextField(labelWithString: "识别中…")
  private let scroll = NSScrollView()
  private let textView = NSTextView()
  private let btnCopy = NSButton(title: "复制", target: nil, action: nil)
  private let btnSave = NSButton(title: "保存", target: nil, action: nil)
  private let btnRetry = NSButton(title: "重新识别", target: nil, action: nil)
  private let btnClose = NSButton(title: "关闭", target: nil, action: nil)

  private let pad: CGFloat = 12
  private let toolbarH: CGFloat = 34
  private let gap: CGFloat = 8

  /// 预览区与文字区尺寸：按屏幕定一次，之后不随图片变化
  private var previewW: CGFloat = 400
  private var previewH: CGFloat = 280
  private var textW: CGFloat = 200

  private var pngData: Data?

  private init() {
    panel = ResultPanel(
      contentRect: NSRect(x: 0, y: 0, width: 600, height: 400),
      styleMask: [.titled, .closable, .nonactivatingPanel],
      backing: .buffered, defer: false)
    panel.title = "文字提取"
    panel.isReleasedWhenClosed = false
    panel.level = .floating
    panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
    panel.appearance = NSAppearance(named: .darkAqua)
    panel.backgroundColor = NSColor(white: 0.12, alpha: 1)
    panel.onEscape = { [weak self] in self?.close() }

    let content = NSView(frame: panel.contentView?.bounds ?? .zero)
    content.autoresizingMask = [.width, .height]
    panel.contentView = content

    imageView.imageScaling = .scaleProportionallyUpOrDown
    imageView.wantsLayer = true
    imageView.layer?.cornerRadius = 3
    imageView.layer?.masksToBounds = true
    content.addSubview(imageView)

    // 左侧底栏：复制 / 保存 / 关闭
    for (btn, sel) in [(btnCopy, #selector(copyAll)),
                       (btnSave, #selector(saveImage)),
                       (btnRetry, #selector(retry)),
                       (btnClose, #selector(close))] {
      btn.target = self
      btn.action = sel
      btn.bezelStyle = .rounded
      btn.font = NSFont.systemFont(ofSize: 12)
      content.addSubview(btn)
    }
    btnClose.keyEquivalent = "\u{1b}"

    // 右侧文字区常驻，识别未完成时显示状态文案
    scroll.hasVerticalScroller = true
    scroll.drawsBackground = false
    scroll.borderType = .noBorder
    textView.isEditable = false
    textView.isSelectable = true
    textView.drawsBackground = false
    textView.textColor = NSColor(white: 0.94, alpha: 1)
    textView.font = NSFont.systemFont(ofSize: 13)
    textView.textContainerInset = NSSize(width: 6, height: 6)
    textView.isVerticallyResizable = true
    textView.isHorizontallyResizable = false
    textView.autoresizingMask = [.width]
    textView.textContainer?.widthTracksTextView = true
    scroll.documentView = textView
    content.addSubview(scroll)

    statusLabel.font = NSFont.systemFont(ofSize: 12)
    statusLabel.textColor = NSColor(white: 0.62, alpha: 1)
    statusLabel.alignment = .center
    content.addSubview(statusLabel)
  }

  // MARK: 布局

  private var leftW: CGFloat { pad + previewW }
  private var winW: CGFloat { leftW + pad / 2 + textW + pad }
  private var winH: CGFloat { pad * 2 + toolbarH + gap + previewH }

  private func applyLayout() {
    imageView.frame = fitRect(
      for: imageView.image,
      in: NSRect(x: pad, y: pad + toolbarH + gap, width: previewW, height: previewH))

    // 工具栏贴左，按钮从左往右排
    var x = pad
    for btn in [btnCopy, btnSave, btnRetry, btnClose] {
      let w = max(56, btn.intrinsicContentSize.width + 8)
      btn.frame = NSRect(x: x, y: pad, width: w, height: 26)
      x += w + 6
    }

    let textX = leftW + pad / 2
    let textFrame = NSRect(
      x: textX, y: pad, width: winW - textX - pad, height: winH - pad * 2)
    scroll.frame = textFrame
    textView.frame.size.width = scroll.contentSize.width
    statusLabel.frame = textFrame
  }

  /// 等比缩放并在预览区内居中：最长的那条边填满
  private func fitRect(for image: NSImage?, in box: NSRect) -> NSRect {
    guard let image else { return box }
    let iw = max(image.size.width, 1)
    let ih = max(image.size.height, 1)
    let s = min(box.width / iw, box.height / ih)
    let w = max(1, (iw * s).rounded())
    let h = max(1, (ih * s).rounded())
    return NSRect(x: box.midX - w / 2, y: box.midY - h / 2, width: w, height: h)
  }

  // MARK: 显示

  func show(image: NSImage, png: Data, near rect: NSRect, screen: NSScreen) {
    let visible = screen.visibleFrame

    previewW = min(960, max(520, (visible.width * 0.46).rounded()))
    previewH = min(640, max(340, (visible.height * 0.56).rounded()))
    textW = (previewW / 3).rounded()

    let frame = NSRect(
      x: visible.midX - winW / 2,
      y: visible.midY - winH / 2,
      width: winW, height: winH)
    panel.setFrame(frame, display: false)

    pngData = png
    imageView.image = image
    textView.string = ""
    scroll.isHidden = true
    statusLabel.stringValue = "识别中…"
    statusLabel.isHidden = false
    btnCopy.isEnabled = false
    btnRetry.isEnabled = true
    applyLayout()
    panel.orderFrontRegardless()

    recognize(png)
  }

  private func recognize(_ png: Data) {
    HengOCR.shared.recognize(png: png) { [weak self] lines in
      guard let self else { return }
      self.apply(lines: lines)
    }
  }

  @objc private func retry() {
    guard let data = pngData else { return }
    textView.string = ""
    scroll.isHidden = true
    statusLabel.stringValue = "识别中…"
    statusLabel.isHidden = false
    btnCopy.isEnabled = false
    btnRetry.isEnabled = false
    recognize(data)
  }

  private func apply(lines: [OCRLine]?) {
    guard panel.isVisible else { return }
    let text = (lines ?? []).map { $0.text }.joined(separator: "\n")
    if text.isEmpty {
      scroll.isHidden = true
      statusLabel.stringValue = "未识别到文字"
      statusLabel.isHidden = false
      btnCopy.isEnabled = false
      btnRetry.isEnabled = true
      return
    }
    btnRetry.isEnabled = true
    textView.string = text
    statusLabel.isHidden = true
    scroll.isHidden = false
    btnCopy.isEnabled = true
    applyLayout()
  }

  // MARK: 操作

  @objc private func copyAll() {
    let selected = textView.selectedRange()
    let text = selected.length > 0
      ? (textView.string as NSString).substring(with: selected)
      : textView.string
    guard !text.isEmpty else { return }
    let pb = NSPasteboard.general
    pb.clearContents()
    pb.setString(text, forType: .string)
    flash(btnCopy, "已复制")
  }

  @objc private func saveImage() {
    guard let data = pngData else { return }
    let f = DateFormatter()
    f.dateFormat = "yyyyMMdd-HHmmss"
    let name = "文字提取-\(f.string(from: Date())).png"
    let desktop = FileManager.default.homeDirectoryForCurrentUser
      .appendingPathComponent("Desktop").appendingPathComponent(name)
    do {
      try data.write(to: desktop)
      flash(btnSave, "已保存")
    } catch {
      NSSound.beep()
    }
  }

  private func flash(_ button: NSButton, _ text: String) {
    let old = button.title
    button.title = text
    DispatchQueue.main.asyncAfter(deadline: .now() + 1.2) { [weak button] in
      button?.title = old
    }
  }

  @objc func close() {
    panel.orderOut(nil)
  }
}
