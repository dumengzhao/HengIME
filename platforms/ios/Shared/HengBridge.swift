import CoreFoundation
import Foundation
import Security
#if canImport(UIKit)
import UIKit
#endif
import HengCore

public extension Notification.Name {
    static let hengSettingsDidChange = Notification.Name("im.heng.ime.settingsDidChange")
}

private let hengDarwinSettingsNotifyName = "im.heng.ime.settingsChanged" as CFString

private let hengDarwinSettingsCallback: CFNotificationCallback = { _, _, _, _, _ in
    DispatchQueue.main.async {
        NotificationCenter.default.post(name: .hengSettingsDidChange, object: nil)
    }
}

public enum HengKeysym {
    public static let backspace: Int32 = 0xff08
    public static let tab: Int32 = 0xff09
    public static let `return`: Int32 = 0xff0d
    public static let escape: Int32 = 0xff1b
    public static let space: Int32 = 0x0020
    public static let shiftMask: Int32 = 1 << 0
    public static let lockMask: Int32 = 1 << 1

    public static func fromChar(_ ch: Character) -> Int32 {
        guard let scalar = ch.unicodeScalars.first else { return 0 }
        return Int32(scalar.value)
    }
}

public enum HengFeatures {
    public static let englishPriority = "heng/english_priority"
    public static let emojiCandidates = "heng/emoji_candidates"
    public static let typoCorrection = "heng/typo_correction"
}

public enum HengOptions {
    public static let asciiMode = "ascii_mode"
    public static let traditionalization = "traditionalization"
    public static let asciiPunct = "ascii_punct"
    public static let fullShape = "full_shape"
}

public struct HengKeyResult {
    public let handled: Bool
    public let commitText: String?
}

public struct HengCandidateState: Equatable {
    public let preedit: String
    public let input: String
    public let highlighted: Int
    public let candidates: [String]
    public let t9Syllables: [String]

    public var isComposing: Bool {
        !preedit.isEmpty || !input.isEmpty
    }

    public static let empty = HengCandidateState(
        preedit: "",
        input: "",
        highlighted: 0,
        candidates: [],
        t9Syllables: []
    )
}

public struct HengSchemaItem: Identifiable, Equatable {
    public let id: String
    public let name: String
}

public struct HengEngineStatus: Equatable {
    public let schemaId: String
    public let schemaName: String
    public let isAsciiMode: Bool
    public let isComposing: Bool
    public let isFullShape: Bool

    public static let `default` = HengEngineStatus(
        schemaId: "rime_ice",
        schemaName: "雾凇拼音",
        isAsciiMode: false,
        isComposing: false,
        isFullShape: false
    )
}

public struct HengSyncConfig: Equatable {
    public let serverUrl: String
    public let username: String
    public let enabled: Bool
    public let configured: Bool

    public static let empty = HengSyncConfig(serverUrl: "", username: "", enabled: false, configured: false)
}

public struct HengSyncStatus: Equatable {
    public let state: String
    public let lastError: String
    public let installationId: String
    public let configured: Bool
    public let enabled: Bool

    public static let empty = HengSyncStatus(
        state: "idle",
        lastError: "",
        installationId: "",
        configured: false,
        enabled: false
    )
}

public enum HengPaths {
    public static let appGroupId = "group.im.heng.ime"
    private static let hapticKey = "heng_haptic_enabled"
    private static let hapticLevelKey = "heng_haptic_level"
    private static let last26SchemaKey = "heng_last_26_schema"
    private static let selectedSchemaKey = "heng_selected_schema"
    private static let englishPriorityKey = "heng_english_priority"
    private static let emojiCandidatesKey = "heng_emoji_candidates"
    private static let typoCorrectionKey = "heng_typo_correction"
    private static let traditionalModeKey = "heng_traditional_mode"
    private static let toolbarItemsKey = "heng_toolbar_items_v1"
    private static let heightLevelKey = "heng_keyboard_height_level"
    private static let recentEmojisKey = "heng_recent_emojis_v1"
    private static let quickPhrasesKey = "heng_quick_phrases_v1"
    private static let deviceHwIdKey = "heng_device_hw_id_v1"
    private static let keychainService = "im.heng.ime.device-id"
    private static let keychainAccount = "hardware-id"
    private static let darwinObserverLock = NSLock()
    private static var darwinObserverRegistered = false

    public static func startObservingSettingsChanges() {
        darwinObserverLock.lock()
        defer { darwinObserverLock.unlock() }
        guard !darwinObserverRegistered else { return }
        darwinObserverRegistered = true
        CFNotificationCenterAddObserver(
            CFNotificationCenterGetDarwinNotifyCenter(),
            nil,
            hengDarwinSettingsCallback,
            hengDarwinSettingsNotifyName,
            nil,
            .deliverImmediately
        )
    }

    public static func notifySettingsChanged() {
        CFNotificationCenterPostNotification(
            CFNotificationCenterGetDarwinNotifyCenter(),
            CFNotificationName(hengDarwinSettingsNotifyName),
            nil,
            nil,
            true
        )
    }

    private static let defaultQuickPhrases: [String] = [
        "好的，收到！",
        "稍等一下，马上回复你",
        "不好意思，现在不太方便接电话",
        "谢谢，辛苦了！",
        "正在路上，马上到",
        "好的，没问题"
    ]

    public static func sharedDefaults() -> UserDefaults {
        UserDefaults(suiteName: appGroupId) ?? .standard
    }

    public static var last26KeySchema: String {
        get {
            sharedDefaults().string(forKey: last26SchemaKey) ?? "rime_ice"
        }
        set {
            guard newValue != "t9" else { return }
            sharedDefaults().set(newValue, forKey: last26SchemaKey)
        }
    }

    public static var hapticLevel: Int {
        get { min(5, max(1, sharedDefaults().object(forKey: hapticLevelKey) as? Int ?? 3)) }
        set {
            let clamped = min(5, max(1, newValue))
            let defaults = sharedDefaults()
            if defaults.object(forKey: hapticLevelKey) as? Int != clamped {
                defaults.set(clamped, forKey: hapticLevelKey)
                notifySettingsChanged()
            }
        }
    }

    @MainActor public static func playHaptic(level: Int) {
        let styles: [UIImpactFeedbackGenerator.FeedbackStyle] = [.soft, .light, .medium, .rigid, .heavy]
        let index = min(5, max(1, level)) - 1
        UIImpactFeedbackGenerator(style: styles[index]).impactOccurred(intensity: CGFloat(index + 1) / 5)
    }

    public static var hapticEnabled: Bool {
        get {
            let defaults = sharedDefaults()
            if defaults.object(forKey: hapticKey) == nil { return true }
            return defaults.bool(forKey: hapticKey)
        }
        set {
            let defaults = sharedDefaults()
            if defaults.object(forKey: hapticKey) as? Bool != newValue {
                defaults.set(newValue, forKey: hapticKey)
                notifySettingsChanged()
            }
        }
    }

    public static var sharedSelectedSchemaId: String? {
        get { sharedDefaults().string(forKey: selectedSchemaKey) }
        set {
            let defaults = sharedDefaults()
            if defaults.string(forKey: selectedSchemaKey) != newValue {
                defaults.set(newValue, forKey: selectedSchemaKey)
                notifySettingsChanged()
            }
        }
    }

    public static var sharedEnglishPriority: Bool? {
        get { sharedDefaults().object(forKey: englishPriorityKey) as? Bool }
        set {
            let defaults = sharedDefaults()
            if defaults.object(forKey: englishPriorityKey) as? Bool != newValue {
                defaults.set(newValue, forKey: englishPriorityKey)
                notifySettingsChanged()
            }
        }
    }

    public static var sharedEmojiCandidates: Bool? {
        get { sharedDefaults().object(forKey: emojiCandidatesKey) as? Bool }
        set {
            let defaults = sharedDefaults()
            if defaults.object(forKey: emojiCandidatesKey) as? Bool != newValue {
                defaults.set(newValue, forKey: emojiCandidatesKey)
                notifySettingsChanged()
            }
        }
    }

    public static var sharedTypoCorrection: Bool? {
        get { sharedDefaults().object(forKey: typoCorrectionKey) as? Bool }
        set {
            let defaults = sharedDefaults()
            if defaults.object(forKey: typoCorrectionKey) as? Bool != newValue {
                defaults.set(newValue, forKey: typoCorrectionKey)
                notifySettingsChanged()
            }
        }
    }

    public static var sharedTraditionalMode: Bool? {
        get { sharedDefaults().object(forKey: traditionalModeKey) as? Bool }
        set {
            let defaults = sharedDefaults()
            if defaults.object(forKey: traditionalModeKey) as? Bool != newValue {
                defaults.set(newValue, forKey: traditionalModeKey)
                notifySettingsChanged()
            }
        }
    }

    public static var toolbarItems: [String] {
        get {
            if let arr = sharedDefaults().stringArray(forKey: toolbarItemsKey) {
                return Array(arr.prefix(4))
            }
            return ["layout", "trad", "emoji", "hide"]
        }
        set {
            var unique: [String] = []
            for item in newValue where !unique.contains(item) {
                unique.append(item)
            }
            sharedDefaults().set(Array(unique.prefix(4)), forKey: toolbarItemsKey)
        }
    }

    /// 0 = 紧凑 (226pt), 1 = 标准 (252pt), 2 = 宽大 (278pt)
    public static var keyboardHeightLevel: Int {
        get {
            let defaults = sharedDefaults()
            if defaults.object(forKey: heightLevelKey) == nil { return 1 }
            return min(max(defaults.integer(forKey: heightLevelKey), 0), 2)
        }
        set {
            sharedDefaults().set(min(max(newValue, 0), 2), forKey: heightLevelKey)
        }
    }

    public static var recentEmojis: [String] {
        get { sharedDefaults().stringArray(forKey: recentEmojisKey) ?? [] }
        set { sharedDefaults().set(Array(newValue.prefix(32)), forKey: recentEmojisKey) }
    }

    public static func recordRecentEmoji(_ emoji: String) {
        guard !emoji.isEmpty else { return }
        var list = recentEmojis.filter { $0 != emoji }
        list.insert(emoji, at: 0)
        recentEmojis = list
    }

    public static var quickPhrases: [String] {
        get {
            if let saved = sharedDefaults().stringArray(forKey: quickPhrasesKey) {
                return saved
            }
            return defaultQuickPhrases
        }
        set {
            sharedDefaults().set(Array(newValue.prefix(20)), forKey: quickPhrasesKey)
        }
    }

    /// Locates the precompiled read-only `rime-shared` folder inside either:
    /// 1) `Bundle.main/rime-shared` (host app), or
    /// 2) `HengIME.app/rime-shared` (parent bundle when running inside `PlugIns/HengKeyboard.appex`),
    /// avoiding duplicating the 29 MB `.hdict` inside the IPA.
    public static func sharedDataDir() -> URL? {
        let fm = FileManager.default
        let direct = Bundle.main.bundleURL.appendingPathComponent("rime-shared", isDirectory: true)
        if fm.fileExists(atPath: direct.appendingPathComponent("build/rime_ice.hdict").path) {
            return direct
        }
        let parentApp = Bundle.main.bundleURL
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("rime-shared", isDirectory: true)
        if fm.fileExists(atPath: parentApp.appendingPathComponent("build/rime_ice.hdict").path) {
            return parentApp
        }
        if let res = Bundle.main.resourceURL?.appendingPathComponent("rime-shared", isDirectory: true),
           fm.fileExists(atPath: res.appendingPathComponent("build/rime_ice.hdict").path) {
            return res
        }
        return nil
    }

    /// Writable user directory (App Group container when signed with App Groups, else Application Support).
    public static func userDataDir() -> URL {
        let fm = FileManager.default
        if let groupURL = fm.containerURL(forSecurityApplicationGroupIdentifier: appGroupId) {
            let dir = groupURL.appendingPathComponent("rime-user", isDirectory: true)
            try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
            return dir
        }
        let base = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? fm.temporaryDirectory
        let dir = base.appendingPathComponent("HengIME/rime-user", isDirectory: true)
        try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private static func readKeychainDeviceId() -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: keychainService,
            kSecAttrAccount as String: keychainAccount,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        guard status == errSecSuccess,
              let data = item as? Data,
              let id = String(data: data, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines),
              !id.isEmpty else {
            return nil
        }
        return id
    }

    private static func saveKeychainDeviceId(_ id: String) {
        guard let data = id.data(using: .utf8) else { return }
        let baseQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: keychainService,
            kSecAttrAccount as String: keychainAccount,
        ]
        let attrs: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlock,
        ]
        let status = SecItemUpdate(baseQuery as CFDictionary, attrs as CFDictionary)
        if status == errSecItemNotFound {
            var addQuery = baseQuery
            addQuery[kSecValueData as String] = data
            addQuery[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlock
            SecItemAdd(addQuery as CFDictionary, nil)
        }
    }

    /// 跨卸载重装稳定的 iOS 设备标识：
    /// 优先共享 App Group 保持主 App 与键盘扩展一致；卸载重装后从 Keychain 恢复；
    /// 首次安装采用 `identifierForVendor`（同厂商 App/扩展共享）并双写至 Keychain + App Group。
    public static func stableHardwareDeviceId() -> String {
        let defaults = sharedDefaults()
        if let saved = defaults.string(forKey: deviceHwIdKey)?.trimmingCharacters(in: .whitespacesAndNewlines),
           !saved.isEmpty {
            if readKeychainDeviceId() == nil {
                saveKeychainDeviceId(saved)
            }
            return saved
        }
        if let fromKeychain = readKeychainDeviceId() {
            defaults.set(fromKeychain, forKey: deviceHwIdKey)
            return fromKeychain
        }
        let fresh: String
        #if canImport(UIKit)
        fresh = UIDevice.current.identifierForVendor?.uuidString ?? UUID().uuidString
        #else
        fresh = UUID().uuidString
        #endif
        saveKeychainDeviceId(fresh)
        defaults.set(fresh, forKey: deviceHwIdKey)
        return fresh
    }

    public static func deviceDisplayName() -> String {
        #if canImport(UIKit)
        let name = UIDevice.current.name.trimmingCharacters(in: .whitespacesAndNewlines)
        if !name.isEmpty { return name }
        #endif
        return "iPhone / iPad"
    }
}

public final class HengBridge {
    public static let shared = HengBridge()

    private let lock = NSLock()
    private var initialized = false
    private var initError: String?

    private init() {}

    @discardableResult
    public func ensureInitialized() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if initialized { return true }

        guard let sharedDir = HengPaths.sharedDataDir() else {
            initError = "未找到预编译词典 rime-shared/build/rime_ice.hdict"
            return false
        }
        // 在 heng_create 之前注入稳定硬件 ID 与设备名，确保 installation_id 跨重装一致
        let hwId = HengPaths.stableHardwareDeviceId()
        setenv("HENG_DEVICE_ID", hwId, 1)
        let devName = HengPaths.deviceDisplayName()
        setenv("HENG_DEVICE_NAME", devName, 1)

        let userDir = HengPaths.userDataDir()
        let rc = sharedDir.path.withCString { sPtr in
            userDir.path.withCString { uPtr in
                heng_create(sPtr, uPtr)
            }
        }
        if rc == 0 {
            initialized = true
            initError = nil
            return true
        }
        initError = readLastErrorUnlocked() ?? "heng_create 返回 \(rc)"
        return false
    }

    public func lastError() -> String? {
        lock.lock()
        defer { lock.unlock() }
        return initError ?? readLastErrorUnlocked()
    }

    public func version() -> String {
        lock.lock()
        defer { lock.unlock() }
        guard initialized, let ptr = heng_version() else {
            return "not initialized"
        }
        return String(cString: ptr)
    }

    public func startSession(appId: String = "ios") -> UInt64 {
        lock.lock()
        defer { lock.unlock() }
        guard initialized else { return 0 }
        return appId.withCString { heng_start_session($0) }
    }

    public func endSession(_ session: UInt64) {
        lock.lock()
        defer { lock.unlock() }
        guard initialized, session != 0 else { return }
        heng_end_session(session)
    }

    public func processKey(session: UInt64, keysym: Int32, mask: Int32 = 0) -> HengKeyResult {
        lock.lock()
        defer { lock.unlock() }
        guard initialized, session != 0 else {
            return HengKeyResult(handled: false, commitText: nil)
        }
        var commitPtr: UnsafeMutablePointer<CChar>? = nil
        let handled = heng_process_key_ex(session, keysym, mask, &commitPtr, nil) != 0
        var commit: String? = nil
        if let ptr = commitPtr {
            let s = String(cString: ptr)
            heng_free_string(ptr)
            if !s.isEmpty { commit = s }
        }
        return HengKeyResult(handled: handled, commitText: commit)
    }

    public func getCandidates(session: UInt64, maxCount: Int32 = 60) -> HengCandidateState {
        lock.lock()
        defer { lock.unlock() }
        guard initialized, session != 0 else { return .empty }
        var jsonPtr: UnsafeMutablePointer<CChar>? = nil
        guard heng_get_candidates(session, maxCount, &jsonPtr) != 0, let ptr = jsonPtr else {
            return .empty
        }
        let jsonStr = String(cString: ptr)
        heng_free_string(ptr)
        return Self.parseCandidateState(jsonStr)
    }

    @discardableResult
    public func pinT9Syllable(session: UInt64, syllable: String) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard initialized, session != 0 else { return false }
        return syllable.withCString { heng_pin_t9_syllable(session, $0) != 0 }
    }

    public func selectCandidateGlobal(session: UInt64, index: Int32) -> String? {
        lock.lock()
        defer { lock.unlock() }
        guard initialized, session != 0 else { return nil }
        var commitPtr: UnsafeMutablePointer<CChar>? = nil
        guard heng_select_candidate_global(session, index, &commitPtr) != 0 else {
            if let ptr = commitPtr { heng_free_string(ptr) }
            return nil
        }
        if let ptr = commitPtr {
            let text = String(cString: ptr)
            heng_free_string(ptr)
            return text
        }
        return ""
    }

    public func commitComposition(session: UInt64) -> String? {
        lock.lock()
        defer { lock.unlock() }
        guard initialized, session != 0 else { return nil }
        guard heng_commit_composition(session) != 0 else { return nil }
        var commitPtr: UnsafeMutablePointer<CChar>? = nil
        heng_commit_text(session, &commitPtr)
        if let ptr = commitPtr {
            let text = String(cString: ptr)
            heng_free_string(ptr)
            return text.isEmpty ? nil : text
        }
        return nil
    }

    public func clear(session: UInt64) {
        lock.lock()
        defer { lock.unlock() }
        guard initialized, session != 0 else { return }
        heng_clear(session)
    }

    public func getOption(session: UInt64, option: String) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard initialized, session != 0 else { return false }
        return option.withCString { heng_get_option(session, $0) > 0 }
    }

    @discardableResult
    public func setOption(session: UInt64, option: String, value: Bool) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard initialized, session != 0 else { return false }
        return option.withCString { heng_set_option(session, $0, value ? 1 : 0) != 0 }
    }

    public func getStatus(session: UInt64) -> HengEngineStatus {
        lock.lock()
        defer { lock.unlock() }
        guard initialized, session != 0 else { return .default }
        var st = HengStatus()
        st.data_size = Int32(MemoryLayout<HengStatus>.size)
        guard heng_get_status(session, &st) != 0 else { return .default }
        defer { heng_free_status(&st) }
        let sid = st.schema_id.map { String(cString: $0) } ?? "rime_ice"
        let rawName = st.schema_name.map { String(cString: $0) } ?? "雾凇拼音"
        let cleanName = rawName.replacingOccurrences(of: " (Native)", with: "")
        return HengEngineStatus(
            schemaId: sid,
            schemaName: cleanName,
            isAsciiMode: st.is_ascii_mode != 0,
            isComposing: st.is_composing != 0,
            isFullShape: st.is_full_shape != 0
        )
    }

    public func getSchemas() -> [HengSchemaItem] {
        lock.lock()
        defer { lock.unlock() }
        guard initialized else { return Self.defaultSchemas() }
        var jsonPtr: UnsafeMutablePointer<CChar>? = nil
        guard heng_get_schemas(&jsonPtr) != 0, let ptr = jsonPtr else {
            return Self.defaultSchemas()
        }
        let jsonStr = String(cString: ptr)
        heng_free_string(ptr)
        return Self.parseSchemas(jsonStr)
    }

    @discardableResult
    public func selectSchema(session: UInt64, schemaId: String) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard initialized else { return false }
        return schemaId.withCString { heng_select_schema(session, $0) != 0 }
    }

    public func getFeature(_ key: String) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard initialized else { return key != HengFeatures.typoCorrection }
        return key.withCString { heng_get_feature($0) != 0 }
    }

    @discardableResult
    public func setFeature(_ key: String, value: Bool) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard initialized else { return false }
        return key.withCString { heng_set_feature($0, value ? 1 : 0) != 0 }
    }

    /// Reconciles cross-process App Group settings (written by either Host App or Keyboard Extension)
    /// into this process's Rust engine state without posting another notification.
    public func syncSharedSettingsToEngine(session: UInt64) {
        guard ensureInitialized() else { return }
        if let sid = HengPaths.sharedSelectedSchemaId, !sid.isEmpty {
            let cur = session != 0 ? getStatus(session: session).schemaId : ""
            if cur != sid {
                selectSchema(session: 0, schemaId: sid)
                if session != 0 {
                    selectSchema(session: session, schemaId: sid)
                }
            }
        }
        if let ep = HengPaths.sharedEnglishPriority,
           getFeature(HengFeatures.englishPriority) != ep {
            setFeature(HengFeatures.englishPriority, value: ep)
        }
        if let ec = HengPaths.sharedEmojiCandidates,
           getFeature(HengFeatures.emojiCandidates) != ec {
            setFeature(HengFeatures.emojiCandidates, value: ec)
        }
        if let tc = HengPaths.sharedTypoCorrection,
           getFeature(HengFeatures.typoCorrection) != tc {
            setFeature(HengFeatures.typoCorrection, value: tc)
        }
        if session != 0,
           let trad = HengPaths.sharedTraditionalMode,
           getOption(session: session, option: HengOptions.traditionalization) != trad {
            setOption(session: session, option: HengOptions.traditionalization, value: trad)
        }
    }

    @discardableResult
    public func syncConfigure(serverUrl: String, username: String, password: String) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard initialized else { return false }
        return serverUrl.withCString { uPtr in
            username.withCString { nPtr in
                password.withCString { pPtr in
                    heng_sync_configure(uPtr, nPtr, pPtr) != 0
                }
            }
        }
    }

    @discardableResult
    public func syncNow() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard initialized else { return false }
        return heng_sync_now() != 0
    }

    public func syncConfig() -> HengSyncConfig {
        lock.lock()
        defer { lock.unlock() }
        guard initialized else { return .empty }
        var jsonPtr: UnsafeMutablePointer<CChar>? = nil
        guard heng_sync_config(&jsonPtr) != 0, let ptr = jsonPtr else { return .empty }
        let jsonStr = String(cString: ptr)
        heng_free_string(ptr)
        guard let data = jsonStr.data(using: .utf8),
              let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return .empty
        }
        return HengSyncConfig(
            serverUrl: dict["server_url"] as? String ?? "",
            username: dict["username"] as? String ?? "",
            enabled: dict["enabled"] as? Bool ?? false,
            configured: dict["configured"] as? Bool ?? false
        )
    }

    public func syncStatus() -> HengSyncStatus {
        lock.lock()
        defer { lock.unlock() }
        guard initialized else { return .empty }
        var jsonPtr: UnsafeMutablePointer<CChar>? = nil
        guard heng_sync_status(&jsonPtr) != 0, let ptr = jsonPtr else { return .empty }
        let jsonStr = String(cString: ptr)
        heng_free_string(ptr)
        guard let data = jsonStr.data(using: .utf8),
              let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return .empty
        }
        return HengSyncStatus(
            state: dict["state"] as? String ?? "idle",
            lastError: dict["last_error"] as? String ?? "",
            installationId: dict["installation_id"] as? String ?? "",
            configured: dict["configured"] as? Bool ?? false,
            enabled: dict["enabled"] as? Bool ?? false
        )
    }

    @discardableResult
    public func redeploy() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard initialized else { return false }
        return heng_redeploy() != 0
    }

    @discardableResult
    public func flushUserData() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard initialized else { return false }
        return heng_flush_user_data() != 0
    }

    private func readLastErrorUnlocked() -> String? {
        guard let ptr = heng_last_error() else { return nil }
        return String(cString: ptr)
    }

    private static func parseCandidateState(_ json: String) -> HengCandidateState {
        guard let data = json.data(using: .utf8),
              let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return .empty
        }
        return HengCandidateState(
            preedit: dict["preedit"] as? String ?? "",
            input: dict["input"] as? String ?? "",
            highlighted: dict["highlighted"] as? Int ?? 0,
            candidates: dict["candidates"] as? [String] ?? [],
            t9Syllables: dict["t9_syllables"] as? [String] ?? []
        )
    }

    private static func parseSchemas(_ json: String) -> [HengSchemaItem] {
        guard let data = json.data(using: .utf8),
              let arr = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] else {
            return defaultSchemas()
        }
        let items: [HengSchemaItem] = arr.compactMap { obj in
            guard let id = obj["id"] as? String, !id.isEmpty else { return nil }
            let raw = (obj["name"] as? String) ?? id
            return HengSchemaItem(id: id, name: raw.replacingOccurrences(of: " (Native)", with: ""))
        }
        return items.isEmpty ? defaultSchemas() : items
    }

    private static func defaultSchemas() -> [HengSchemaItem] {
        [
            HengSchemaItem(id: "rime_ice", name: "雾凇拼音（全拼）"),
            HengSchemaItem(id: "t9", name: "中文九键"),
            HengSchemaItem(id: "double_pinyin_flypy", name: "小鹤双拼"),
            HengSchemaItem(id: "double_pinyin", name: "自然码双拼"),
            HengSchemaItem(id: "double_pinyin_mspy", name: "微软双拼"),
            HengSchemaItem(id: "double_pinyin_abc", name: "智能 ABC 双拼"),
            HengSchemaItem(id: "double_pinyin_sogou", name: "搜狗双拼"),
            HengSchemaItem(id: "double_pinyin_ziguang", name: "紫光双拼"),
            HengSchemaItem(id: "double_pinyin_jiajia", name: "拼音加加双拼")
        ]
    }
}
