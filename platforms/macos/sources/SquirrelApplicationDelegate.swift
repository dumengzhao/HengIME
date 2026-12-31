//
//  SquirrelApplicationDelegate.swift
//  Squirrel
//
//  Created by Leo Liu on 5/6/24.
//
//  HengIME 换血：librime 生命周期（setup/initialize/maintenance/notification）
//  全部由 heng_core 接管；外壳只负责 heng_create / heng_destroy 时机。
//

import UserNotifications
import AppKit
import InputMethodKit
import UniformTypeIdentifiers
import Carbon

final class SquirrelApplicationDelegate: NSObject, NSApplicationDelegate, UNUserNotificationCenterDelegate {
  static let repoReleasesAPI = URL(string: "https://api.github.com/repos/dumengzhao/HengIME/releases/latest")!
  static let repoReleasesPage = URL(string: "https://github.com/dumengzhao/HengIME/releases")!
  static let notificationIdentifier = "SquirrelNotification"

  var config: SquirrelConfig?
  var panel: SquirrelPanel?
  var enableNotifications = false
  var showStatusIcon: Bool = true
  var statusItem: NSStatusItem?
  static let isDevBuild = (Bundle.main.bundleIdentifier ?? "").hasSuffix(".dev")
  private var isCheckingUpdates = false

  func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse, withCompletionHandler completionHandler: @escaping () -> Void) {
    completionHandler()
  }

  func applicationWillFinishLaunching(_ notification: Notification) {
    panel = SquirrelPanel(position: .zero)
    refreshStatusItem()
    addObservers()
    installGlobalHotKeys()
  }

  // MARK: - 全局快捷键（截图 + 云剪贴板面板）
  //
  // 使用 Carbon 注册系统级热键：即使当前没有文本框焦点（桌面 / Finder / 菜单），
  // 按 Ctrl+Shift+A 截图或 Ctrl+Shift+V 打开云剪贴板面板都能即时响应。
  private var globalHotKeys: [EventHotKeyRef] = []
  private var globalHotKeyHandler: EventHandlerRef?

  private func installGlobalHotKeys() {
    guard globalHotKeyHandler == nil else { return }
    var spec = EventTypeSpec(
      eventClass: OSType(kEventClassKeyboard),
      eventKind: UInt32(kEventHotKeyPressed))
    InstallEventHandler(
      GetApplicationEventTarget(),
      { _, event, _ in
        var hkID = EventHotKeyID()
        let status = GetEventParameter(
          event,
          EventParamName(kEventParamDirectObject),
          EventParamType(typeEventHotKeyID),
          nil,
          MemoryLayout<EventHotKeyID>.size,
          nil,
          &hkID
        )
        let id = status == noErr ? hkID.id : 1
        DispatchQueue.main.async {
          if id == 100 {
            ClipboardPanel.shared.toggle()
          } else {
            ScreenshotOverlay.shared.begin()
          }
        }
        return noErr
      },
      1, &spec, nil, &globalHotKeyHandler)

    // 1..3: 截图热键 Ctrl+Shift+A / Ctrl+Alt+A / Ctrl+Alt+Shift+A
    // 100:  云剪贴板历史面板 Ctrl+Shift+V
    let combos: [(UInt32, UInt32, UInt32)] = [
      (1, UInt32(kVK_ANSI_A), UInt32(controlKey | shiftKey)),
      (2, UInt32(kVK_ANSI_A), UInt32(controlKey | optionKey)),
      (3, UInt32(kVK_ANSI_A), UInt32(controlKey | optionKey | shiftKey)),
      (100, UInt32(kVK_ANSI_V), UInt32(controlKey | shiftKey)),
    ]
    for (hid, vk, mods) in combos {
      var ref: EventHotKeyRef?
      let id = EventHotKeyID(signature: OSType(0x48454E47), id: hid) // 'HENG'
      if RegisterEventHotKey(vk, mods, id, GetApplicationEventTarget(), 0, &ref) == noErr,
         let ref {
        globalHotKeys.append(ref)
      }
    }
    HengWindowRenderer.log("HOTKEYS registered=\(globalHotKeys.count)")
  }

  func applicationWillTerminate(_ notification: Notification) {
    // swiftlint:disable:next notification_center_detachment
    NotificationCenter.default.removeObserver(self)
    DistributedNotificationCenter.default().removeObserver(self)
    panel?.hide()
    if let item = statusItem {
      NSStatusBar.system.removeStatusItem(item)
      statusItem = nil
    }
  }

  func updateStatusIcon(asciiMode: Bool, schemaLabel: String?) {
    DispatchQueue.main.async { [weak self] in
      self?.applyStatusIcon(asciiMode: asciiMode, schemaLabel: schemaLabel)
    }
  }

  func deploy() {
    print("Start maintenance...")
    self.shutdownRime()
    self.startRime(fullCheck: true)
    self.loadSettings()
  }

  func syncUserData() {
    print("Sync user data")
    _ = heng_sync_user_data() != 0
  }

  func openLogFolder() {
    NSWorkspace.shared.open(SquirrelApp.logDir)
  }

  func openRimeFolder() {
    NSWorkspace.shared.open(SquirrelApp.userDir)
  }

  func checkForUpdates() {
    guard !isCheckingUpdates else { return }
    isCheckingUpdates = true

    let currentVersion =
      (Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String)
      ?? (Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String)
      ?? "0.1.0"

    var req = URLRequest(url: Self.repoReleasesAPI)
    req.timeoutInterval = 10
    req.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
    req.setValue("HengIME-macOS/\(currentVersion)", forHTTPHeaderField: "User-Agent")

    URLSession.shared.dataTask(with: req) { [weak self] data, response, error in
      DispatchQueue.main.async {
        guard let self else { return }
        self.isCheckingUpdates = false

        let presentAlert: (String, String, URL?) -> Void = { title, msg, openURL in
          NSApp.activate(ignoringOtherApps: true)
          let alert = NSAlert()
          alert.messageText = title
          alert.informativeText = msg
          alert.alertStyle = .informational
          if openURL != nil {
            alert.addButton(withTitle: "前往下载")
            alert.addButton(withTitle: "关闭")
          } else {
            alert.addButton(withTitle: "好")
          }
          alert.window.level = NSWindow.Level(rawValue: Int(CGShieldingWindowLevel()) + 1)
          let resp = alert.runModal()
          if resp == .alertFirstButtonReturn, let url = openURL {
            NSWorkspace.shared.open(url)
          }
        }

        if let error {
          presentAlert("检查更新失败", "无法连接到 GitHub：\(error.localizedDescription)", nil)
          return
        }
        let status = (response as? HTTPURLResponse)?.statusCode ?? 0
        if status == 404 {
          presentAlert("暂无新版本", "当前版本：v\(currentVersion)\n仓库尚未发布正式 Release 版本。", Self.repoReleasesPage)
          return
        }
        guard status == 200,
              let data,
              let json = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let tagName = json["tag_name"] as? String else {
          presentAlert("检查更新失败", "服务器返回异常（HTTP \(status)），请稍后再试。", nil)
          return
        }

        let latest = tagName.trimmingCharacters(in: CharacterSet(charactersIn: "vV "))
        let htmlURL = (json["html_url"] as? String).flatMap(URL.init(string:)) ?? Self.repoReleasesPage
        let releaseTitle = (json["name"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let notes = (json["body"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""

        if Self.isVersionNewer(latest, than: currentVersion) {
          var detail = "发现新版本：v\(latest)（当前：v\(currentVersion)）"
          if let t = releaseTitle, !t.isEmpty, t != tagName {
            detail += "\n\(t)"
          }
          if !notes.isEmpty {
            let shortNotes = notes.count > 240 ? String(notes.prefix(240)) + "…" : notes
            detail += "\n\n\(shortNotes)"
          }
          presentAlert("发现衡输入法新版本", detail, htmlURL)
        } else {
          presentAlert("已是最新版本", "当前版本 v\(currentVersion) 已是最新（最新发布：\(tagName)）。", nil)
        }
      }
    }.resume()
  }

  private static func isVersionNewer(_ remote: String, than local: String) -> Bool {
    let parse: (String) -> [Int] = { s in
      s.split(whereSeparator: { !$0.isNumber }).compactMap { Int($0) }
    }
    let r = parse(remote)
    let l = parse(local)
    let n = max(r.count, l.count)
    for i in 0..<n {
      let rv = i < r.count ? r[i] : 0
      let lv = i < l.count ? l[i] : 0
      if rv != lv { return rv > lv }
    }
    return false
  }

  func openWiki() {
    NSWorkspace.shared.open(Self.repoReleasesPage)
  }

  static func showMessage(msgText: String?) {
    let center = UNUserNotificationCenter.current()
    center.requestAuthorization(options: [.alert, .provisional]) { _, error in
      if let error = error {
        print("User notification authorization error: \(error.localizedDescription)")
      }
    }
    center.getNotificationSettings { settings in
      if (settings.authorizationStatus == .authorized || settings.authorizationStatus == .provisional) && settings.alertSetting == .enabled {
        let content = UNMutableNotificationContent()
        content.title = NSLocalizedString("Squirrel", comment: "")
        if let msgText = msgText {
          content.subtitle = msgText
        }
        content.interruptionLevel = .active
        let request = UNNotificationRequest(identifier: Self.notificationIdentifier, content: content, trigger: nil)
        center.add(request) { error in
          if let error = error {
            print("User notification request error: \(error.localizedDescription)")
          }
        }
      }
    }
  }

  func setupRime() {
    createDirIfNotExist(path: SquirrelApp.userDir)
    createDirIfNotExist(path: SquirrelApp.logDir)
    terminateStaleSettingsHelper()
  }

  /// 输入法重启后，之前开着的设置窗口指向的是**已死的端口/token**。
  /// 它不会自己变好（旧进程里没有新逻辑），表现为「第一次打开设置什么都不响应」。
  /// 输入法一启动就把残留的助手关掉，下次打开自然是新进程 + 新地址。
  private func terminateStaleSettingsHelper() {
    let helper = Bundle.main.bundleURL
      .appendingPathComponent("Contents/Helpers/HengSettings.app")
      .standardizedFileURL
    for app in NSWorkspace.shared.runningApplications
    where app.bundleURL?.standardizedFileURL == helper {
      HengWindowRenderer.log("SETTINGS 关掉重启前的旧助手 pid=\(app.processIdentifier)")
      app.terminate()
    }
  }

  /// 系统级键盘事件捕获（CGEventTap）。
  ///
  /// HBuilderX 的 QtWebEngine 不把 keyDown 交给输入法（只在「组合中」才交，
  /// 而组合态会污染文档模型并吞掉页面级快捷键），所以那一类宿主改由这里接管：
  /// 可写 tap 先拿键 → `handleTapKey` 问 Rime → 消费就吞掉、不消费原样放行。
  /// 只有最前台是 HBuilderX 时才会真的介入，其它应用完全不受影响。
  ///
  /// 拿不到「发送事件」授权时自动退回只读监听：此时 HBuilderX 代码区退回
  /// 「只能打英文」，但绝不会出现卡键。
  private var eventTap: CFMachPort?
  /// tap 句柄的静态副本：回调是 C 函数指针，拿不到 self。
  private static var activeTap: CFMachPort?

  private func probeEventTapAccess() {
    let listen = CGPreflightListenEventAccess()
    let post = CGPreflightPostEventAccess()
    let mask = CGEventMask(1 << CGEventType.leftMouseDown.rawValue)
    var mode = "none"
    // 只读即可：tap 现在只做「鼠标点击前清组合态」这一件被动的事，不拦截
    // 也不吞任何事件，所以不需要「发送事件」授权，只要「输入监控」。
    let wanted: CGEventTapOptions = .listenOnly
    if let tap = CGEvent.tapCreate(
      tap: .cgSessionEventTap,
      place: .headInsertEventTap,
      options: wanted,
      eventsOfInterest: mask,
      callback: { _, type, event, _ in
        // 系统会因为我们回调超时/用户强制输入而把 tap 停掉，停了就再也不会投递。
        // 长期运行时这表现为「点击前不再清组合态」，必须自己重新启用。
        if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
          HengWindowRenderer.log("TAP disabled type=\(type.rawValue)")
          if let t = SquirrelApplicationDelegate.activeTap {
            CGEvent.tapEnable(tap: t, enable: true)
          }
          return Unmanaged.passUnretained(event)
        }
        // 鼠标按下：先把宿主的「组合中」状态撤掉，再原样放行。
        // 宿主在 marked text 非空时会把第一次点击拿去结束组合，点击落不到 widget
        //（HBuilderX 表现为文件树点两次只生效一次）。**不判断是哪个应用**。
        if type == .leftMouseDown {
          // 点在我们自己的面板上（候选窗/表情窗/搜索框）时不动宿主组合态：
          // 否则点一下斗图搜索框就会把宿主的输入/确认事件带出来。
          if !HengWindowRenderer.shared.isMouseOverOwnPanel() {
            SquirrelInputController.lastActive?.endCompositionBeforeClick()
          }
        }
        return Unmanaged.passUnretained(event)
      },
      userInfo: nil
    ) {
      let source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0)
      CFRunLoopAddSource(CFRunLoopGetCurrent(), source, .commonModes)
      CGEvent.tapEnable(tap: tap, enable: true)
      eventTap = tap
      SquirrelApplicationDelegate.activeTap = tap
      mode = "mouseOnly"
    }
    HengWindowRenderer.log("TAP mode=\(mode) listen=\(listen) post=\(post)")
  }

  // MARK: - 跨设备剪贴板同步（端到端加密）
  private static var clipboardTimer: Timer?
  private static var lastObservedPasteboardCount: Int = NSPasteboard.general.changeCount
  private static let sensitivePasteboardTypes: Set<NSPasteboard.PasteboardType> = [
    NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType"),
    NSPasteboard.PasteboardType("org.nspasteboard.TransientType"),
    NSPasteboard.PasteboardType("org.nspasteboard.AutoGeneratedType"),
    NSPasteboard.PasteboardType("com.agilebits.onepassword"),
  ]

  /// 同步更新本地观察到的剪贴板 changeCount（供 ClipboardPanel 写入系统剪贴板后防回环）
  static func markPasteboardObserved(_ count: Int) {
    lastObservedPasteboardCount = count
  }

  /// 将当前 macOS 系统深浅色写入 `<user_dir>/.heng/system_dark`，供 core 跟随系统配色使用。
  static func syncSystemAppearanceToCore(reloadTheme: Bool) {
    let style = UserDefaults.standard.string(forKey: "AppleInterfaceStyle") ?? ""
    let isDark = style.caseInsensitiveCompare("Dark") == .orderedSame
    let dir = SquirrelApp.userDir.appendingPathComponent(".heng")
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    try? (isDark ? "1\n" : "0\n").write(
      to: dir.appendingPathComponent("system_dark"),
      atomically: true,
      encoding: .utf8
    )
    if reloadTheme {
      let cmdURL = dir.appendingPathComponent("cmd")
      if let data = "theme\n".data(using: .utf8) {
        if let fh = try? FileHandle(forWritingTo: cmdURL) {
          _ = try? fh.seekToEnd()
          try? fh.write(contentsOf: data)
          try? fh.close()
        } else {
          try? data.write(to: cmdURL, options: .atomic)
        }
      }
      HengWindowRenderer.log("THEME system dark=\(isDark) -> theme reload")
    }
  }

  fileprivate static func startClipboardSyncBridge() {
    // 1. 注册远程到达回调：手机/Web 复制后自动写入本机系统剪贴板，用户直接 Cmd+V 即可
    heng_set_clipboard_handler({ _, textPtr, devPtr, platPtr in
      guard let textPtr else { return }
      let text = String(cString: textPtr)
      let dev = devPtr.map { String(cString: $0) } ?? ""
      let plat = platPtr.map { String(cString: $0) } ?? ""
      guard !text.isEmpty else { return }
      DispatchQueue.main.async {
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(text, forType: .string)
        // 立刻记录写入后的 changeCount，避免下一次轮询把刚收到的远程内容反向推回云端
        SquirrelApplicationDelegate.lastObservedPasteboardCount = pb.changeCount
        NotificationCenter.default.post(name: .hengClipboardDidReceive, object: nil)
        HengWindowRenderer.log("CLIP received from \(dev) (\(plat)) chars=\(text.count)")
      }
    }, nil)

    // 2. 启动 1 秒轻量级剪贴板变更监听（仅比对整型 changeCount，零开销）
    DispatchQueue.main.async {
      SquirrelApplicationDelegate.clipboardTimer?.invalidate()
      SquirrelApplicationDelegate.lastObservedPasteboardCount = NSPasteboard.general.changeCount
      let timer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { _ in
        SquirrelApplicationDelegate.pollLocalPasteboard()
      }
      timer.tolerance = 0.25
      SquirrelApplicationDelegate.clipboardTimer = timer
    }
  }

  fileprivate static func stopClipboardSyncBridge() {
    heng_set_clipboard_handler(nil, nil)
    if Thread.isMainThread {
      clipboardTimer?.invalidate()
      clipboardTimer = nil
    } else {
      DispatchQueue.main.async {
        clipboardTimer?.invalidate()
        clipboardTimer = nil
      }
    }
  }

  private static func pollLocalPasteboard() {
    let pb = NSPasteboard.general
    let count = pb.changeCount
    guard count != lastObservedPasteboardCount else { return }
    lastObservedPasteboardCount = count

    // 跳过密码管理器与临时自动生成剪贴板（1Password / Bitwarden / Keychain 等）
    if let types = pb.types {
      for t in types where sensitivePasteboardTypes.contains(t) {
        return
      }
    }
    guard let text = pb.string(forType: .string), !text.isEmpty else { return }
    guard text.utf8.count <= 256 * 1024 else { return }

    DispatchQueue.global(qos: .utility).async {
      _ = text.withCString { heng_clipboard_push($0) }
    }
  }

  func startRime(fullCheck: Bool) {
    print("Initializing heng-core...")
    // 确保旧版 Application Support 个人信息文件在 heng_create 启动云同步之前完成迁移
    _ = PersonalStore.shared
    Self.syncSystemAppearanceToCore(reloadTheme: false)
    probeEventTapAccess()
    // M-P4：注册窗口后端。core 只做slint 渲染，窗口贴帧由外壳在主线程执行。
    // 必须在 heng_create 之前—— core 启动 UI 线程后会立刻回调要窗口。
    let regRc = HengWindowRenderer.shared.register()
    let msg = "registered=\(regRc > 0) screen=\(HengWindowRenderer.shared.debugScreenInfo())"
    print("HengWindowRenderer \(msg)")
    HengWindowRenderer.log("REGISTER \(msg)")
    // fullCheck 保留入位：heng_create 内部恒为 full_check=TRUE 的完整部署
    let sharedPath = Bundle.main.sharedSupportPath ?? ""
    let userPath = SquirrelApp.userDir.path
    let rc = sharedPath.withCString { shared in
      userPath.withCString { user in
        heng_create(shared, user)
      }
    }
    if rc != 0 {
      let message = heng_last_error().map { String(cString: $0) } ?? "(no error message)"
      print("heng_create failed: \(message)")
      Self.showMessage(msgText: "heng_create failed: \(message)")
    } else {
      // core 没有 GUI 能力：设置页「导入词库」需要弹文件选择器，由外壳代劳
      _ = heng_set_service_handler({ _, action in
        SquirrelApplicationDelegate.handleService(action)
      }, nil)
      // 文本动作：20 = 复制文本（取字面板），21 = 复制图片（斗图）
      _ = heng_set_text_handler({ _, action, text in
        guard let text else { return }
        SquirrelApplicationDelegate.handleText(action, String(cString: text))
      }, nil)
      // 设置窗口内嵌「个人信息」页 API 桥接：直接读写本机 PersonalStore，不弹出系统窗口
      _ = heng_set_personal_handler({ _, cmd, args, reply, replyCtx in
        guard let cmd, let reply else { return }
        let cmdStr = String(cString: cmd)
        let argsStr = args.map { String(cString: $0) } ?? "{}"
        let (ok, json) = PersonalStore.shared.handleApi(cmd: cmdStr, argsJson: argsStr)
        json.withCString { ptr in
          reply(replyCtx, ok ? 1 : 0, ptr)
        }
      }, nil)
      // 跨设备剪贴板同步：监听系统剪贴板变更并自动接收手机/网页推送
      SquirrelApplicationDelegate.startClipboardSyncBridge()
    }
  }

  /// core 抛上来的服务级动作（SERVICE_* 见 core/src/ui.rs）
  fileprivate static func handleService(_ action: Int32) {
    // core 是 dylib，重启/退出宿主只能由外壳做
    DispatchQueue.main.async {
      switch action {
      case 2: relaunchApp()                       // 重启输入法
      case 3: NSApp.terminate(nil)                // 退出输入法
      case 4:                                     // 打开程序目录
        NSWorkspace.shared.activateFileViewerSelecting([Bundle.main.bundleURL])
      case 5: pickDictionaryFile()                // 选择细胞词库
      case 8: HengWindowRenderer.shared.showMemeSearchField()  // 切到斗图：显示原生搜索框
      case 9: HengWindowRenderer.shared.hideMemeSearchField()  // 离开斗图：收起
      default: break
      }
    }
  }

  /// core 抛上来的文本动作：20 = 复制文本，21 = 复制本地图片文件
  fileprivate static func handleText(_ action: Int32, _ text: String) {
    DispatchQueue.main.async {
      switch action {
      case 20: copyText(text)
      case 21:
        // 图进剪贴板后直接按 ⌘V 填进宿主输入框（微信/QQ），不再让用户手动粘贴
        if copyImage(path: text) { HengWindowRenderer.shared.pasteToHost() }
      default: break
      }
    }
  }

  fileprivate static func copyText(_ text: String) {
    let pb = NSPasteboard.general
    pb.clearContents()
    pb.setString(text, forType: .string)
  }

  /// 斗图：core 下载原图后给本地路径。GIF 按原 MIME 放进去保留动图；
  /// webp 很多 App 不认，再补一份静态 TIFF。
  @discardableResult
  fileprivate static func copyImage(path: String) -> Bool {
    let url = URL(fileURLWithPath: path)
    guard let data = try? Data(contentsOf: url) else { return false }
    let ext = url.pathExtension.lowercased()
    let type: NSPasteboard.PasteboardType
    switch ext {
    case "gif": type = NSPasteboard.PasteboardType("com.compuserve.gif")
    case "jpg", "jpeg": type = NSPasteboard.PasteboardType("public.jpeg")
    case "webp": type = NSPasteboard.PasteboardType("org.webmproject.webp")
    default: type = .png
    }
    let pb = NSPasteboard.general
    pb.clearContents()
    pb.setData(data, forType: type)
    if ext == "webp", let img = NSImage(data: data), let tiff = img.tiffRepresentation {
      pb.setData(tiff, forType: .tiff)
    }
    return true
  }

  /// 重启：等本进程退出后再拉起新实例（同一个 .app，走 open 让 LaunchServices 记住路径）
  fileprivate static func relaunchApp() {
    let p = Process()
    p.executableURL = URL(fileURLWithPath: "/bin/sh")
    // $0 占位，$1 是 app 路径：避免路径里的空格/引号被 shell 解析
    p.arguments = ["-c", "sleep 1; exec /usr/bin/open \"$1\"", "heng", Bundle.main.bundlePath]
    try? p.run()
    NSApp.terminate(nil)
  }

  /// 选 .scel / .qcel → 交给 core 导入（core 负责转 dict.yaml、启用、部署）
  ///
  /// 以 sheet 形式挂在设置窗上：sheet 属于父窗口，一定显示在它之上，
  /// 不受窗口层级（设置窗在 CGShieldingWindowLevel）影响。
  fileprivate static func pickDictionaryFile() {
    NSApp.activate(ignoringOtherApps: true)

    let panel = NSOpenPanel()
    panel.canChooseFiles = true
    panel.canChooseDirectories = false
    panel.allowsMultipleSelection = true
    if let scel = UTType(filenameExtension: "scel"), let qcel = UTType(filenameExtension: "qcel") {
      panel.allowedContentTypes = [scel, qcel]
    }
    panel.message = "选择搜狗 / QQ 细胞词库（.scel / .qcel）"
    panel.prompt = "导入"

    let importPicked: (NSApplication.ModalResponse) -> Void = { resp in
      guard resp == .OK else { return }
      for url in panel.urls {
        let n = heng_dict_import(url.path)
        print("dict import \(url.lastPathComponent) -> \(n)")
      }
    }

    if let host = HengWindowRenderer.shared.settingsWindow, host.isVisible {
      panel.beginSheetModal(for: host, completionHandler: importPicked)
    } else {
      // 兜底：拿不到设置窗时走普通模态（层级再抬一级）
      panel.level = NSWindow.Level(rawValue: Int(CGShieldingWindowLevel()) + 1)
      if panel.runModal() == .OK { importPicked(.OK) }
    }
  }

  func loadSettings() {
    config = SquirrelConfig()
    if !config!.openBaseConfig() {
      return
    }

    enableNotifications = config!.getString("show_notifications_when") != "never"
    showStatusIcon = config!.getBool("status_icon/show") ?? true
    refreshStatusItem()
    if let panel = panel, let config = self.config {
      panel.load(config: config, forDarkMode: false)
      panel.load(config: config, forDarkMode: true)
    }
  }

  func loadSettings(for schemaID: String) {
    if schemaID.count == 0 || schemaID.first == "." {
      return
    }
    let schema = SquirrelConfig()
    if let panel = panel, let config = self.config {
      if schema.open(schemaID: schemaID, baseConfig: config) && schema.has(section: "style") {
        panel.load(config: schema, forDarkMode: false)
        panel.load(config: schema, forDarkMode: true)
      } else {
        panel.load(config: config, forDarkMode: false)
        panel.load(config: config, forDarkMode: true)
      }
    }
    schema.close()
  }

  // Detect repeated launches that may indicate a bad configuration loop.
  func problematicLaunchDetected() -> Bool {
    var detected = false
    let logFile = FileManager.default.temporaryDirectory.appendingPathComponent("squirrel_launch.json", conformingTo: .json)
    do {
      let archive = try Data(contentsOf: logFile, options: [.uncached])
      let decoder = JSONDecoder()
      decoder.dateDecodingStrategy = .millisecondsSince1970
      let previousLaunch = try decoder.decode(Date.self, from: archive)
      if previousLaunch.timeIntervalSinceNow >= -2 {
        detected = true
      }
    } catch let error as NSError where error.domain == NSCocoaErrorDomain && error.code == NSFileReadNoSuchFileError {

    } catch {
      print("Error occurred during processing launch time archive: \(error.localizedDescription)")
      return detected
    }
    do {
      let encoder = JSONEncoder()
      encoder.dateEncodingStrategy = .millisecondsSince1970
      let record = try encoder.encode(Date.now)
      try record.write(to: logFile)
    } catch {
      print("Error occurred during saving launch time to archive: \(error.localizedDescription)")
    }
    return detected
  }

  func addObservers() {
    let center = NSWorkspace.shared.notificationCenter
    center.addObserver(forName: NSWorkspace.willPowerOffNotification, object: nil, queue: nil, using: workspaceWillPowerOff)

    let notifCenter = DistributedNotificationCenter.default()
    notifCenter.addObserver(forName: .init("HengOpenSettings"), object: Bundle.main.bundleIdentifier, queue: .main) { _ in
      SquirrelInputController.openSettingsPage(nil)
    }
    notifCenter.addObserver(forName: .init("AppleInterfaceThemeChangedNotification"), object: nil, queue: .main) { _ in
      SquirrelApplicationDelegate.syncSystemAppearanceToCore(reloadTheme: true)
    }
    notifCenter.addObserver(forName: .init("SquirrelReloadNotification"), object: nil, queue: nil, using: rimeNeedsReload)
    notifCenter.addObserver(forName: .init("SquirrelSyncNotification"), object: nil, queue: nil, using: rimeNeedsSync)
    notifCenter.addObserver(forName: .init("SquirrelToggleASCIIModeNotification"), object: nil, queue: nil, using: rimeToggleASCIIMode)
    notifCenter.addObserver(forName: .init("SquirrelGetASCIIModeNotification"), object: nil, queue: nil, using: rimeGetASCIIMode)
    // Suspension behavior matters: the default coalescing holds notifications
    // back while the process is inactive, which is exactly the state Squirrel
    // enters when the user switches away — the icon would fail to hide until
    // the next activation. Deliver immediately instead.
    notifCenter.addObserver(self, selector: #selector(inputSourceChanged(_:)),
                            name: .init(kTISNotifySelectedKeyboardInputSourceChanged as String),
                            object: nil, suspensionBehavior: .deliverImmediately)
  }

  func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
    print("Squirrel is quitting.")
    SquirrelApplicationDelegate.stopClipboardSyncBridge()
    heng_destroy()
    return .terminateNow
  }

}

private extension SquirrelApplicationDelegate {
  func refreshStatusItem() {
    if showStatusIcon {
      if statusItem == nil {
        setupStatusItem()
      }
    } else if let item = statusItem {
      NSStatusBar.system.removeStatusItem(item)
      statusItem = nil
    }
  }

  func setupStatusItem() {
    let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
    if let button = item.button {
      button.font = NSFont.systemFont(ofSize: NSFont.systemFontSize, weight: .semibold)
      button.toolTip = NSLocalizedString("Squirrel", comment: "")
    }
    statusItem = item
    applyStatusIcon(asciiMode: false, schemaLabel: nil)
    updateStatusItemVisibility()
  }

  @objc func inputSourceChanged(_: Notification) {
    DispatchQueue.main.async { [weak self] in
      self?.updateStatusItemVisibility()
      self?.finalizeStrandedComposition()
    }
  }

  func updateStatusItemVisibility() {
    guard let statusItem = statusItem else { return }
    let currentInputSourceID = SquirrelInstaller.currentInputSourceID() ?? ""
    statusItem.isVisible = currentInputSourceID.hasPrefix("im.rime.inputmethod.Squirrel")
  }

  // macOS 26 does not call deactivateServer when the input source is switched
  // away by another process via TISSelectInputSource() (e.g. macism, Input
  // Source Pro): the pending composition is stranded and the candidate panel
  // is left orphaned on screen (#1140). The input-source-changed notification
  // is still delivered, so finalize the composition here as a fallback.
  // Switching via the menu bar calls deactivateServer first, making this a
  // no-op.
  func finalizeStrandedComposition() {
    let currentInputSourceID = SquirrelInstaller.currentInputSourceID() ?? ""
    guard !currentInputSourceID.hasPrefix(SquirrelInstaller.InputMode.prefix) else { return }
    if let inputController = panel?.inputController {
      inputController.deactivateServer(inputController.client())
    }
  }

  func applyStatusIcon(asciiMode: Bool, schemaLabel: String?) {
    guard let button = statusItem?.button else { return }
    if let schemaLabel = schemaLabel, !schemaLabel.isEmpty {
      button.title = schemaLabel
    } else {
      button.title = asciiMode ? "Ａ" : "中"
    }
  }

  func shutdownRime() {
    SquirrelApplicationDelegate.stopClipboardSyncBridge()
    config?.close()
    heng_destroy()
  }

  func workspaceWillPowerOff(_: Notification) {
    print("Finalizing before logging out.")
    self.shutdownRime()
  }

  func rimeNeedsReload(_: Notification) {
    print("Reloading rime on demand.")
    self.deploy()
  }

  func rimeNeedsSync(_: Notification) {
    print("Sync rime on demand.")
    self.syncUserData()
  }

  func rimeToggleASCIIMode(_ notification: Notification) {
    guard let mode = notification.object as? String else { return }
    let enableASCII = mode == "ascii"

    if enableASCII {
      NotificationCenter.default.post(name: .init("SquirrelSetASCIIModeNotification"), object: true)
    } else {
      NotificationCenter.default.post(name: .init("SquirrelSetASCIIModeNotification"), object: false)
    }
  }

  func rimeGetASCIIMode(_: Notification) {
    NotificationCenter.default.post(name: .init("SquirrelReportASCIIModeNotification"), object: nil)
  }

  func createDirIfNotExist(path: URL) {
    let fileManager = FileManager.default
    if !fileManager.fileExists(atPath: path.path()) {
      do {
        try fileManager.createDirectory(at: path, withIntermediateDirectories: true)
      } catch {
        print("Error creating user data directory: \(path.path())")
      }
    }
  }
}

extension NSApplication {
  var squirrelAppDelegate: SquirrelApplicationDelegate {
    self.delegate as! SquirrelApplicationDelegate
  }
}
