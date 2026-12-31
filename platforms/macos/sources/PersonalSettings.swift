import Foundation

/// 本机个人信息存储与设置窗口 JSON API 桥接（不再弹出独立系统窗口，完全内嵌于「衡 · 设置」窗口内）。
final class PersonalStore {
  static let shared = PersonalStore(storage: .local())
  private(set) var book = PersonalBook()
  private(set) var error: String?
  private let storage: PersonalFile
  private var available = false
  private var lastFileMtime: Date?
  private var lastStatTime: TimeInterval = 0

  init(storage: PersonalFile) {
    self.storage = storage
    reload()
  }

  private func fileMtime() -> Date? {
    (try? FileManager.default.attributesOfItem(atPath: storage.file.path)[.modificationDate]) as? Date
  }

  /// 热重载：core 后台云同步更新 `.heng/personal.json` 后自动重新加载（默认 1 秒节流）。
  func reloadIfChanged(force: Bool = false) {
    let now = ProcessInfo.processInfo.systemUptime
    if !force && now - lastStatTime < 1.0 { return }
    lastStatTime = now
    let mtime = fileMtime()
    if mtime != lastFileMtime || !available {
      reload()
    }
  }

  var currentBook: PersonalBook {
    reloadIfChanged(force: false)
    return book
  }

  func reload() {
    do {
      let mtime = fileMtime()
      book = try storage.read()
      lastFileMtime = mtime
      lastStatTime = ProcessInfo.processInfo.systemUptime
      available = true
      error = nil
    } catch {
      available = false
      book = PersonalBook()
      self.error = (error as? PersonalError ?? .storage).localizedDescription
    }
  }

  @discardableResult
  func update(_ change: (inout PersonalBook) throws -> Void) -> Bool {
    reloadIfChanged(force: true)
    guard available else { return false }
    do {
      var next = book
      try change(&next)
      try storage.write(next)
      book = next
      lastFileMtime = fileMtime()
      lastStatTime = ProcessInfo.processInfo.systemUptime
      error = nil
      return true
    } catch {
      self.error = (error as? PersonalError ?? .storage).localizedDescription
      return false
    }
  }

  // MARK: - 设置窗口内嵌页面 API（由 heng-core 本地 HTTP `/api` 经 C 回调调用）

  func handleApi(cmd: String, argsJson: String) -> (Bool, String) {
    let work: () -> (Bool, String) = {
      let args = (try? JSONSerialization.jsonObject(with: Data(argsJson.utf8))) as? [String: Any] ?? [:]
      switch cmd {
      case "personal.load":
        self.reloadIfChanged(force: true)
        return (true, self.encodeState())

      case "personal.reload":
        self.reload()
        return (true, self.encodeState())

      case "personal.options":
        let ok = self.update { book in
          if let v = args["enabled"] as? Bool { book.options.enabled = v }
          if let v = args["prefix"] as? Bool { book.options.prefix = v }
          if let v = args["suffix"] as? Bool { book.options.suffix = v }
          if let v = args["ignoreCase"] as? Bool { book.options.ignoreCase = v }
          if let v = args["mask"] as? Bool { book.options.mask = v }
          if let v = args["minimum"] as? Int { book.options.minimum = min(8, max(2, v)) }
          if let v = args["tailLength"] as? Int { book.options.tailLength = min(8, max(2, v)) }
          book.touchOptions()
        }
        return ok ? (true, self.encodeState()) : (false, self.error ?? PersonalError.storage.rawValue)

      case "personal.save":
        let value = (args["value"] as? String ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let note = args["note"] as? String ?? ""
        let allowSuffix = args["allowSuffix"] as? Bool ?? false
        let auto = args["auto"] as? Bool ?? false
        let id = (args["id"] as? String).flatMap(UUID.init(uuidString:)) ?? UUID()
        let kind: PersonalKind
        if auto {
          kind = PersonalBook.detect(value)
        } else if let rawKind = args["kind"] as? String, let parsed = PersonalKind(rawValue: rawKind) {
          kind = parsed
        } else {
          kind = PersonalBook.detect(value)
        }
        let ok = self.update { book in
          try book.save(PersonalEntry(id: id, kind: kind, value: value, note: note, allowSuffix: allowSuffix))
        }
        return ok ? (true, self.encodeState()) : (false, self.error ?? PersonalError.storage.rawValue)

      case "personal.batch":
        let lines = args["lines"] as? String ?? ""
        var added = 0
        let ok = self.update { book in
          for line in lines.split(whereSeparator: \.isNewline) {
            let fields = line.split(separator: "\t", maxSplits: 1, omittingEmptySubsequences: false)
            let value = String(fields[0]).trimmingCharacters(in: .whitespaces)
            if value.isEmpty { continue }
            let note = fields.count > 1 ? String(fields[1]) : ""
            try book.save(PersonalEntry(kind: PersonalBook.detect(value), value: value, note: note))
            added += 1
          }
        }
        if !ok {
          return (false, self.error ?? PersonalError.storage.rawValue)
        }
        let payload: [String: Any] = ["added": added, "state": self.stateDict()]
        return (true, Self.encodeJSON(payload))

      case "personal.delete":
        guard let rawId = args["id"] as? String, let id = UUID(uuidString: rawId) else {
          return (false, "无效的条目 ID")
        }
        let ok = self.update { $0.delete(id) }
        return ok ? (true, self.encodeState()) : (false, self.error ?? PersonalError.storage.rawValue)

      case "personal.preview":
        self.reloadIfChanged(force: true)
        let query = args["query"] as? String ?? ""
        let mask = self.book.options.mask
        let items: [[String: Any]] = self.book.matches(query).prefix(6).map { m in
          [
            "id": m.entry.id.uuidString,
            "kind": m.entry.kind.rawValue,
            "kindTitle": m.entry.kind.title,
            "suffix": m.suffix,
            "display": m.entry.display(mask: mask),
            "note": m.entry.note,
          ]
        }
        return (true, Self.encodeJSON(["items": items]))

      default:
        return (false, "未知个人信息命令：\(cmd)")
      }
    }
    return Thread.isMainThread ? work() : DispatchQueue.main.sync(execute: work)
  }

  private func stateDict() -> [String: Any] {
    let mask = book.options.mask
    let entries: [[String: Any]] = book.activeEntries.map { e in
      [
        "id": e.id.uuidString,
        "kind": e.kind.rawValue,
        "kindTitle": e.kind.title,
        "value": e.value,
        "display": e.display(mask: mask),
        "note": e.note,
        "allowSuffix": e.allowSuffix,
        "uses": e.uses,
      ]
    }
    let options: [String: Any] = [
      "enabled": book.options.enabled,
      "prefix": book.options.prefix,
      "suffix": book.options.suffix,
      "ignoreCase": book.options.ignoreCase,
      "mask": book.options.mask,
      "minimum": book.options.minimum,
      "tailLength": book.options.tailLength,
    ]
    var dict: [String: Any] = [
      "entries": entries,
      "options": options,
      "available": available,
    ]
    if let error {
      dict["error"] = error
    }
    return dict
  }

  private func encodeState() -> String {
    Self.encodeJSON(stateDict())
  }

  private static func encodeJSON(_ obj: Any) -> String {
    guard let data = try? JSONSerialization.data(withJSONObject: obj),
          let text = String(data: data, encoding: .utf8) else {
      return "{}"
    }
    return text
  }
}
