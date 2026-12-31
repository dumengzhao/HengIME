import Foundation

enum PersonalKind: String, CaseIterable, Codable, Identifiable {
  case phone, email, qq, custom
  var id: Self { self }
  var title: String {
    switch self {
    case .phone: return "手机号"
    case .email: return "邮箱"
    case .qq: return "QQ 号"
    case .custom: return "自定义"
    }
  }
  var hint: String {
    switch self {
    case .phone: return "11 位手机号码"
    case .email: return "name@example.com"
    case .qq: return "QQ 号码"
    case .custom: return "以字母或数字开头的内容"
    }
  }
}

struct PersonalEntry: Codable, Identifiable, Equatable {
  var id = UUID()
  var kind: PersonalKind
  var value: String
  var note = ""
  var allowSuffix = false
  var uses = 0
  var lastUsed: Date?
  var updatedAtMs: Int64 = 0
  var deleted = false

  enum CodingKeys: String, CodingKey {
    case id, kind, value, note, allowSuffix, uses, lastUsed, updatedAtMs, deleted
  }

  init(id: UUID = UUID(), kind: PersonalKind, value: String, note: String = "",
       allowSuffix: Bool = false, uses: Int = 0, lastUsed: Date? = nil,
       updatedAtMs: Int64 = 0, deleted: Bool = false) {
    self.id = id
    self.kind = kind
    self.value = value
    self.note = note
    self.allowSuffix = allowSuffix
    self.uses = uses
    self.lastUsed = lastUsed
    self.updatedAtMs = updatedAtMs
    self.deleted = deleted
  }

  init(from decoder: Decoder) throws {
    let c = try decoder.container(keyedBy: CodingKeys.self)
    id = try c.decodeIfPresent(UUID.self, forKey: .id) ?? UUID()
    kind = try c.decodeIfPresent(PersonalKind.self, forKey: .kind) ?? .custom
    value = try c.decode(String.self, forKey: .value)
    note = try c.decodeIfPresent(String.self, forKey: .note) ?? ""
    allowSuffix = try c.decodeIfPresent(Bool.self, forKey: .allowSuffix) ?? false
    uses = try c.decodeIfPresent(Int.self, forKey: .uses) ?? 0
    lastUsed = try c.decodeIfPresent(Date.self, forKey: .lastUsed)
    updatedAtMs = try c.decodeIfPresent(Int64.self, forKey: .updatedAtMs) ?? 0
    deleted = try c.decodeIfPresent(Bool.self, forKey: .deleted) ?? false
  }

  static func == (lhs: PersonalEntry, rhs: PersonalEntry) -> Bool {
    lhs.id == rhs.id &&
      lhs.kind == rhs.kind &&
      lhs.value == rhs.value &&
      lhs.note == rhs.note &&
      lhs.allowSuffix == rhs.allowSuffix &&
      lhs.uses == rhs.uses &&
      lhs.lastUsed == rhs.lastUsed &&
      lhs.deleted == rhs.deleted
  }

  func display(mask: Bool) -> String {
    guard mask else { return value }
    if kind == .email, let at = value.lastIndex(of: "@") {
      return String(value.prefix(1)) + "•••" + value[at...]
    }
    if value.count <= 5 { return "•••" + value.suffix(1) }
    return String(value.prefix(kind == .phone ? 3 : 1)) + "••••" + value.suffix(value.count > 8 ? 4 : 2)
  }
}

enum PersonalError: String, LocalizedError {
  case number = "手机号应为 11 位数字，以 1 开头。"
  case qq = "请填写 5 到 12 位数字的 QQ 号。"
  case email = "请填写完整邮箱地址，例如 name@example.com。"
  case custom = "请填写以字母或数字开头的单行内容。"
  case duplicate = "这条信息已保存。"
  case invalid = "内容和备注不能包含换行或控制字符。"
  case storage = "无法读写本机个人信息文件，原有数据已保留。"
  var errorDescription: String? { rawValue }
}

struct PersonalOptions: Codable, Equatable {
  var enabled = true
  var prefix = true
  var suffix = true
  var ignoreCase = true
  var mask = false
  var minimum = 3
  var tailLength = 4

  init(enabled: Bool = true, prefix: Bool = true, suffix: Bool = true,
       ignoreCase: Bool = true, mask: Bool = false, minimum: Int = 3, tailLength: Int = 4) {
    self.enabled = enabled
    self.prefix = prefix
    self.suffix = suffix
    self.ignoreCase = ignoreCase
    self.mask = mask
    self.minimum = minimum
    self.tailLength = tailLength
  }

  enum CodingKeys: String, CodingKey {
    case enabled, prefix, suffix, ignoreCase, mask, minimum, tailLength
  }

  init(from decoder: Decoder) throws {
    let c = try decoder.container(keyedBy: CodingKeys.self)
    enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? true
    prefix = try c.decodeIfPresent(Bool.self, forKey: .prefix) ?? true
    suffix = try c.decodeIfPresent(Bool.self, forKey: .suffix) ?? true
    ignoreCase = try c.decodeIfPresent(Bool.self, forKey: .ignoreCase) ?? true
    mask = try c.decodeIfPresent(Bool.self, forKey: .mask) ?? false
    minimum = min(8, max(2, try c.decodeIfPresent(Int.self, forKey: .minimum) ?? 3))
    tailLength = min(8, max(2, try c.decodeIfPresent(Int.self, forKey: .tailLength) ?? 4))
  }
}

struct PersonalMatch: Equatable {
  let entry: PersonalEntry
  let suffix: Bool
}

struct PersonalBook: Codable, Equatable {
  private(set) var entries: [PersonalEntry] = []
  var options = PersonalOptions()
  var optionsUpdatedAtMs: Int64 = 0
  // 仅记主动选择过的前缀或尾号与条目 ID，留在本机不上传云端。
  private var preferences: [String: UUID] = [:]

  enum CodingKeys: String, CodingKey {
    case entries, options, optionsUpdatedAtMs, preferences
  }

  init() {}

  init(from decoder: Decoder) throws {
    let c = try decoder.container(keyedBy: CodingKeys.self)
    entries = try c.decodeIfPresent([PersonalEntry].self, forKey: .entries) ?? []
    options = try c.decodeIfPresent(PersonalOptions.self, forKey: .options) ?? PersonalOptions()
    optionsUpdatedAtMs = try c.decodeIfPresent(Int64.self, forKey: .optionsUpdatedAtMs) ?? 0
    preferences = try c.decodeIfPresent([String: UUID].self, forKey: .preferences) ?? [:]
  }

  static func == (lhs: PersonalBook, rhs: PersonalBook) -> Bool {
    lhs.entries == rhs.entries &&
      lhs.options == rhs.options &&
      lhs.preferences == rhs.preferences
  }

  static func nowMs() -> Int64 {
    Int64(Date().timeIntervalSince1970 * 1000)
  }

  var activeEntries: [PersonalEntry] {
    entries.filter { !$0.deleted }
  }

  var active: Bool {
    options.enabled && (options.prefix || options.suffix) && !activeEntries.isEmpty
  }

  static func digit(_ c: Character) -> Bool { c.isASCII && c.isNumber }
  static func token(_ c: Character) -> Bool {
    c.isASCII && (c.isLetter || c.isNumber || "._-+@".contains(c))
  }

  static func detect(_ value: String) -> PersonalKind {
    if value.contains("@") { return .email }
    if value.allSatisfy(digit) {
      if value.count == 11 && value.first == "1" { return .phone }
      if (5...12).contains(value.count) { return .qq }
    }
    return .custom
  }

  mutating func save(_ input: PersonalEntry) throws {
    var item = input
    item.value = item.value.trimmingCharacters(in: .whitespacesAndNewlines)
    item.note = item.note.trimmingCharacters(in: .whitespacesAndNewlines)
    let text = item.value
    guard (text + item.note).rangeOfCharacter(from: .controlCharacters) == nil else {
      throw PersonalError.invalid
    }
    switch item.kind {
    case .phone:
      guard text.count == 11, text.first == "1", text.allSatisfy(Self.digit) else { throw PersonalError.number }
    case .qq:
      guard (5...12).contains(text.count), text.allSatisfy(Self.digit) else { throw PersonalError.qq }
    case .email:
      let parts = text.split(separator: "@", omittingEmptySubsequences: false)
      guard parts.count == 2, !parts[0].isEmpty, parts[1].contains("."),
            !parts[1].hasPrefix("."), !parts[1].hasSuffix("."), !text.contains(".."),
            text.allSatisfy(Self.token) else { throw PersonalError.email }
    case .custom:
      guard let first = text.first, first.isASCII, first.isLetter || first.isNumber else {
        throw PersonalError.custom
      }
    }
    guard !entries.contains(where: { !$0.deleted && $0.id != item.id && $0.value.lowercased() == text.lowercased() })
    else { throw PersonalError.duplicate }
    let now = Self.nowMs()
    item.deleted = false
    if let i = entries.firstIndex(where: { $0.id == item.id }) {
      let prevTs = entries[i].updatedAtMs
      item.updatedAtMs = max(now, prevTs + 1)
      if entries[i].value != item.value || entries[i].kind != item.kind || entries[i].deleted {
        preferences = preferences.filter { $0.value != item.id }
        item.uses = 0
        item.lastUsed = nil
      } else {
        item.uses = entries[i].uses
        item.lastUsed = entries[i].lastUsed
      }
      entries[i] = item
    } else {
      item.updatedAtMs = now
      entries.append(item)
    }
  }

  mutating func delete(_ id: UUID) {
    let now = Self.nowMs()
    if let i = entries.firstIndex(where: { $0.id == id }) {
      entries[i].deleted = true
      entries[i].updatedAtMs = max(now, entries[i].updatedAtMs + 1)
    }
    preferences = preferences.filter { $0.value != id }
  }

  mutating func touchOptions() {
    optionsUpdatedAtMs = max(Self.nowMs(), optionsUpdatedAtMs + 1)
  }

  private func key(_ raw: String) -> String {
    options.ignoreCase ? raw.lowercased() : raw
  }

  func matches(_ raw: String) -> [PersonalMatch] {
    guard active, !raw.isEmpty, raw.allSatisfy(Self.token) else { return [] }
    let testPrefix = options.prefix && raw.count >= options.minimum
    let testSuffix = options.suffix && raw.count == options.tailLength && raw.allSatisfy(Self.digit)
    guard testPrefix || testSuffix else { return [] }
    let q = key(raw)
    let last = preferences[q]
    return entries.compactMap { item -> PersonalMatch? in
      guard !item.deleted, item.value.count > raw.count else { return nil }
      if testPrefix && key(item.value).hasPrefix(q) {
        return PersonalMatch(entry: item, suffix: false)
      }
      if testSuffix && (item.kind == .phone || item.kind == .qq ||
                         (item.kind == .custom && item.allowSuffix)) && item.value.hasSuffix(q) {
        return PersonalMatch(entry: item, suffix: true)
      }
      return nil
    }.sorted { left, right in
      let a = left.entry, b = right.entry
      if (a.id == last) != (b.id == last) { return a.id == last }
      if left.suffix != right.suffix { return !left.suffix }
      if a.lastUsed != b.lastUsed { return (a.lastUsed ?? .distantPast) > (b.lastUsed ?? .distantPast) }
      if a.uses != b.uses { return a.uses > b.uses }
      return false
    }
  }

  func canContinue(_ raw: String) -> Bool {
    guard active, options.prefix, !raw.isEmpty else { return false }
    let q = key(raw)
    return entries.contains { !$0.deleted && key($0.value).hasPrefix(q) }
  }

  mutating func selected(_ match: PersonalMatch, for raw: String, now: Date = Date()) {
    guard matches(raw).contains(match), let index = entries.firstIndex(where: { $0.id == match.entry.id })
    else { return }
    entries[index].uses += 1
    entries[index].lastUsed = now
    preferences[key(raw)] = match.entry.id
  }
}

/// 已写入文档的输入必须在原位置逐字核对。宿主不支持读取时，拒绝替换。
struct PersonalRun: Equatable {
  let start: Int
  var raw: String
  var range: NSRange { NSRange(location: start, length: raw.utf16.count) }

  func valid(selection: NSRange, content: @autoclosure () -> String?) -> Bool {
    start >= 0 && start != NSNotFound && selection.length == 0 &&
      selection.location == NSMaxRange(range) && content() == raw
  }

  func edit(_ match: PersonalMatch, selection: NSRange, content: @autoclosure () -> String?) -> (String, NSRange)? {
    let value = match.entry.value
    guard valid(selection: selection, content: content()), !raw.isEmpty, value.count > raw.count else { return nil }
    if !match.suffix && value.hasPrefix(raw) {
      return (String(value.dropFirst(raw.count)), NSRange(location: NSNotFound, length: 0))
    }
    // 尾号或邮箱前缀大小写不一致时才需要替换，范围不含前面的正文。
    guard match.suffix ? value.hasSuffix(raw) : value.lowercased().hasPrefix(raw.lowercased()) else { return nil }
    return (value, range)
  }
}

/// 统一存放在 `<user_dir>/.heng/personal.json`（0600 权限），供 core 云同步按词库周期跨设备同步。
/// 首次升级时自动从旧版 `Application Support/<bundleId>.personal/items.json` 无损迁移。
struct PersonalFile {
  let file: URL

  static func defaultUserDir() -> URL {
    let dirName = Bundle.main.object(forInfoDictionaryKey: "HengRimeUserDirName") as? String ?? "Rime"
    return FileManager.default.homeDirectoryForCurrentUser
      .appendingPathComponent("Library", isDirectory: true)
      .appendingPathComponent(dirName, isDirectory: true)
  }

  static func legacyFile() -> URL {
    let name = (Bundle.main.bundleIdentifier ?? "im.heng.inputmethod.Squirrel") + ".personal"
    let directory = URL.applicationSupportDirectory.appending(path: name, directoryHint: .isDirectory)
    return directory.appending(path: "items.json")
  }

  static func local(userDir: URL = defaultUserDir()) -> Self {
    let canonical = userDir
      .appendingPathComponent(".heng", isDirectory: true)
      .appendingPathComponent("personal.json")
    let fm = FileManager.default
    if !fm.fileExists(atPath: canonical.path) {
      let legacy = legacyFile()
      if fm.fileExists(atPath: legacy.path), let data = try? Data(contentsOf: legacy) {
        try? fm.createDirectory(at: canonical.deletingLastPathComponent(),
                                withIntermediateDirectories: true,
                                attributes: [.posixPermissions: 0o700])
        try? data.write(to: canonical, options: .atomic)
        try? fm.setAttributes([.posixPermissions: 0o600], ofItemAtPath: canonical.path)
      }
    }
    return Self(file: canonical)
  }

  func read() throws -> PersonalBook {
    do {
      return try JSONDecoder().decode(PersonalBook.self, from: Data(contentsOf: file))
    } catch CocoaError.fileReadNoSuchFile {
      return PersonalBook()
    }
  }

  func write(_ book: PersonalBook) throws {
    let fm = FileManager.default
    try fm.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true,
                           attributes: [.posixPermissions: 0o700])
    let data = try JSONEncoder().encode(book)
    try data.write(to: file, options: .atomic)
    try fm.setAttributes([.posixPermissions: 0o600], ofItemAtPath: file.path)
  }
}
