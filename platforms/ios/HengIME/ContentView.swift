import SwiftUI
import UIKit

struct ContentView: View {
    @Environment(\.scenePhase) private var scenePhase

    @State private var engineReady = false
    @State private var engineVersion = ""
    @State private var engineError: String?
    @State private var session: UInt64 = 0

    @State private var schemas: [HengSchemaItem] = []
    @State private var selectedSchemaId = "rime_ice"
    @State private var englishPriority = true
    @State private var emojiCandidates = true
    @State private var typoCorrection = false
    @State private var traditionalMode = false

    @State private var testText = ""

    @State private var syncServer = ""
    @State private var syncUser = ""
    @State private var syncPassword = ""
    @State private var installationId = ""
    @State private var copiedDeviceId = false
    @State private var syncMessage = "未配置"
    @State private var syncBusy = false

    var body: some View {
        NavigationView {
            Form {
                Section {
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Text("衡输入法 · HengIME")
                                .font(.title2.bold())
                            Spacer()
                            Text("Pure Rust")
                                .font(.caption.bold())
                                .padding(.horizontal, 8)
                                .padding(.vertical, 3)
                                .background(Color.accentColor.opacity(0.15))
                                .foregroundColor(.accentColor)
                                .clipShape(Capsule())
                        }
                        if engineReady {
                            Text("核心已就绪 · \(engineVersion)")
                                .font(.footnote)
                                .foregroundColor(.secondary)
                        } else if let err = engineError {
                            Text("初始化失败：\(err)")
                                .font(.footnote)
                                .foregroundColor(.red)
                        }
                    }
                    .padding(.vertical, 4)
                }

                Section(header: Text("启用键盘")) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("1. 打开系统「设置 → 通用 → 键盘 → 键盘 → 添加新键盘」")
                        Text("2. 选择「衡输入法」")
                        Text("3. 可选：进入「衡输入法」开启「允许完全访问」以启用云词库同步与跨进程共享词库")
                    }
                    .font(.footnote)
                    .foregroundColor(.secondary)

                    Button("打开系统设置") {
                        if let url = URL(string: UIApplication.openSettingsURLString) {
                            UIApplication.shared.open(url)
                        }
                    }
                }

                Section(header: Text("实时打字测试")) {
                    TextField("点这里切换到「衡输入法」测试拼音、双拼、中英混输、lunar、计算器…", text: $testText)
                        .frame(minHeight: 44)
                }

                Section(header: Text("输入方案与核心设置")) {
                    Picker("当前输入方案", selection: Binding(
                        get: { selectedSchemaId },
                        set: { newId in
                            selectedSchemaId = newId
                            if newId != "t9" {
                                HengPaths.last26KeySchema = newId
                            }
                            HengBridge.shared.selectSchema(session: 0, schemaId: newId)
                            if session != 0 {
                                HengBridge.shared.selectSchema(session: session, schemaId: newId)
                            }
                            HengPaths.sharedSelectedSchemaId = newId
                        }
                    )) {
                        ForEach(schemas) { item in
                            Text(item.name).tag(item.id)
                        }
                    }

                    Toggle("英文词优先", isOn: Binding(
                        get: { englishPriority },
                        set: { v in
                            englishPriority = v
                            HengBridge.shared.setFeature(HengFeatures.englishPriority, value: v)
                            HengPaths.sharedEnglishPriority = v
                        }
                    ))

                    Toggle("表情候选", isOn: Binding(
                        get: { emojiCandidates },
                        set: { v in
                            emojiCandidates = v
                            HengBridge.shared.setFeature(HengFeatures.emojiCandidates, value: v)
                            HengPaths.sharedEmojiCandidates = v
                        }
                    ))

                    Toggle("快打拼写纠错", isOn: Binding(
                        get: { typoCorrection },
                        set: { v in
                            typoCorrection = v
                            HengBridge.shared.setFeature(HengFeatures.typoCorrection, value: v)
                            HengPaths.sharedTypoCorrection = v
                        }
                    ))

                    Toggle("默认繁体输出", isOn: Binding(
                        get: { traditionalMode },
                        set: { v in
                            traditionalMode = v
                            if session != 0 {
                                HengBridge.shared.setOption(session: session, option: HengOptions.traditionalization, value: v)
                            }
                            HengPaths.sharedTraditionalMode = v
                        }
                    ))

                    NavigationLink("按键震动") { HapticSettings() }
                }

                Section(header: Text("云词库同步")) {
                    if !installationId.isEmpty {
                        HStack {
                            Text("本机设备 ID")
                            Spacer()
                            Text(installationId)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundColor(.secondary)
                            Button(copiedDeviceId ? "已复制" : "复制") {
                                UIPasteboard.general.string = installationId
                                copiedDeviceId = true
                                DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                                    copiedDeviceId = false
                                }
                            }
                            .font(.caption)
                        }
                    }
                    TextField("中继服务器地址（如 http://192.168.1.10:8787）", text: $syncServer)
                        .keyboardType(.URL)
                        .autocapitalization(.none)
                        .disableAutocorrection(true)
                    TextField("用户名", text: $syncUser)
                        .autocapitalization(.none)
                        .disableAutocorrection(true)
                    SecureField("密码", text: $syncPassword)

                    HStack {
                        Button(syncBusy ? "登录中…" : "登录并启用同步") {
                            loginSync()
                        }
                        .disabled(syncBusy || syncServer.isEmpty || syncUser.isEmpty || syncPassword.isEmpty)

                        Spacer()

                        Button("立即同步") {
                            triggerSyncNow()
                        }
                        .disabled(syncBusy)
                    }

                    Text("状态：\(syncMessage)")
                        .font(.footnote)
                        .foregroundColor(.secondary)
                }
            }
            .navigationTitle("衡输入法")
            .onAppear {
                HengPaths.startObservingSettingsChanges()
                loadEngineState()
            }
            .onChange(of: scenePhase) { phase in
                if phase == .active {
                    refreshFromSharedSettings()
                }
            }
            .onReceive(NotificationCenter.default.publisher(for: .hengSettingsDidChange)) { _ in
                refreshFromSharedSettings()
            }
            .onDisappear {
                HengBridge.shared.flushUserData()
            }
        }
        .navigationViewStyle(StackNavigationViewStyle())
    }

    private func loadEngineState() {
        let ok = HengBridge.shared.ensureInitialized()
        engineReady = ok
        if ok {
            engineVersion = HengBridge.shared.version()
            engineError = nil
            if session == 0 {
                session = HengBridge.shared.startSession(appId: "im.heng.ime.host")
            }
            schemas = HengBridge.shared.getSchemas()
            refreshFromSharedSettings()
        } else {
            engineError = HengBridge.shared.lastError() ?? "未知错误"
        }
    }

    private func refreshFromSharedSettings() {
        guard engineReady else { return }
        HengBridge.shared.syncSharedSettingsToEngine(session: session)
        let status = HengBridge.shared.getStatus(session: session)
        selectedSchemaId = status.schemaId
        englishPriority = HengBridge.shared.getFeature(HengFeatures.englishPriority)
        emojiCandidates = HengBridge.shared.getFeature(HengFeatures.emojiCandidates)
        typoCorrection = HengBridge.shared.getFeature(HengFeatures.typoCorrection)
        traditionalMode = HengBridge.shared.getOption(session: session, option: HengOptions.traditionalization)
        refreshSyncState()
    }

    private func refreshSyncState() {
        let cfg = HengBridge.shared.syncConfig()
        if syncServer.isEmpty { syncServer = cfg.serverUrl }
        if syncUser.isEmpty { syncUser = cfg.username }
        let st = HengBridge.shared.syncStatus()
        installationId = st.installationId
        if !st.configured {
            syncMessage = "未配置"
        } else if !st.lastError.isEmpty {
            syncMessage = "\(st.state)（错误：\(st.lastError)）"
        } else {
            syncMessage = st.enabled ? st.state : "已停用"
        }
    }

    private func loginSync() {
        let url = syncServer.trimmingCharacters(in: .whitespacesAndNewlines)
        let user = syncUser.trimmingCharacters(in: .whitespacesAndNewlines)
        let pass = syncPassword
        syncBusy = true
        syncMessage = "正在登录…"
        DispatchQueue.global(qos: .userInitiated).async {
            let ok = HengBridge.shared.syncConfigure(serverUrl: url, username: user, password: pass)
            let err = ok ? nil : HengBridge.shared.lastError()
            DispatchQueue.main.async {
                syncBusy = false
                if ok {
                    refreshSyncState()
                } else {
                    syncMessage = "登录失败：\(err ?? "请检查地址与网络")"
                }
            }
        }
    }

    private func triggerSyncNow() {
        DispatchQueue.global(qos: .userInitiated).async {
            let ok = HengBridge.shared.syncNow()
            DispatchQueue.main.async {
                syncMessage = ok ? "已触发立即同步" : "请先登录并启用同步"
                if ok { refreshSyncState() }
            }
        }
    }
}

private struct HapticSettings: View {
    @State private var enabled = HengPaths.hapticEnabled
    @State private var level = HengPaths.hapticLevel
    @Environment(\.scenePhase) private var phase
    private let labels = ["很轻", "轻柔", "适中", "较强", "强烈"]

    var body: some View {
        Form {
            Toggle("启用按键震动", isOn: Binding(
                get: { enabled },
                set: { v in
                    enabled = v
                    HengPaths.hapticEnabled = v
                }
            ))
            Section(header: Text("震动强度"), footer: Text("关闭震动会保留当前档位。实际效果取决于设备和系统触感设置。")) {
                ForEach(1...5, id: \.self) { n in
                    Button {
                        level = n
                        HengPaths.hapticLevel = n
                        if enabled { HengPaths.playHaptic(level: n) }
                    } label: {
                        HStack {
                            Text("\(n) 档   \(labels[n-1])").foregroundColor(.primary)
                            Spacer()
                            if level == n { Image(systemName: "checkmark") }
                        }
                    }
                }
            }
            Button("试按一下") { HengPaths.playHaptic(level: level) }.disabled(!enabled)
        }
        .navigationTitle("按键震动")
        .onAppear {
            HengPaths.startObservingSettingsChanges()
            reloadHaptics()
        }
        .onChange(of: phase) { if $0 == .active { reloadHaptics() } }
        .onReceive(NotificationCenter.default.publisher(for: .hengSettingsDidChange)) { _ in
            reloadHaptics()
        }
    }

    private func reloadHaptics() {
        enabled = HengPaths.hapticEnabled
        level = HengPaths.hapticLevel
    }
}
