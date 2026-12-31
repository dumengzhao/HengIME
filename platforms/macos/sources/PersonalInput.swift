import InputMethodKit
import Carbon

/// 每个 IMK 会话独立维护。本次按键以外的宿主文字不能触发补全。
final class PersonalInput {
  private enum Action: Equatable {
    case complete(PersonalMatch)
    case ordinary(Int)
  }
  private struct Row: Equatable {
    let title: String
    let action: Action
  }

  private weak var owner: SquirrelInputController?
  private var direct: PersonalRun?
  private var directCheckedOnce = false
  private var directHasDoc = false
  private var directTracksCaret = false
  private var inComposing = false
  private var raw = ""
  private var rows: [Row] = []
  private var revision: UInt64 = 0
  private var navigated = false
  private var book: PersonalBook { PersonalStore.shared.currentBook }
  var visible: Bool { !rows.isEmpty }
  var showingDirect: Bool { visible && direct != nil }

  init(owner: SquirrelInputController) { self.owner = owner }

  func reset() {
    if visible && owner === SquirrelInputController.lastActive { heng_ui_hide() }
    direct = nil
    directCheckedOnce = false
    directHasDoc = false
    directTracksCaret = false
    inComposing = false
    raw = ""
    rows.removeAll()
    navigated = false
  }

  // Slint 点击只回传位置，原文、脱敏值和替换范围始终由本会话核对。
  private static let pick: heng_local_pick_fn = { session, revision, index in
    DispatchQueue.main.async {
      SquirrelInputController.lastActive?.pickPersonal(session, revision: revision, index: Int(index))
    }
  }

  func click(_ index: Int, revision: UInt64, client: IMKTextInput, session: UInt64) {
    guard revision == self.revision && visible else { return }
    if index < 0 { reset(); return }
    _ = select(index, client: client, session: session)
  }

  private func show(_ items: [Row], query: String, session: UInt64) -> Bool {
    guard !items.isEmpty, let owner else { reset(); return false }
    if rows == items && raw == query { return true }
    guard let encoded = try? JSONEncoder().encode(items.map(\.title)) else { reset(); return false }
    let (x, bottom, top) = owner.personalAnchor()
    revision &+= 1
    let ok = String(decoding: encoded, as: UTF8.self).withCString {
      heng_ui_sync_local(session, revision, $0, x, bottom, top, Self.pick)
    }
    guard ok != 0 else { reset(); return false }
    raw = query
    rows = items
    navigated = false
    return true
  }

  private func makeRows(_ matches: [PersonalMatch]) -> [Row] {
    let mask = book.options.mask
    return matches.map { item in
      let entry = item.entry
      let note = [item.suffix ? "尾号" : "", entry.note].filter { !$0.isEmpty }.joined(separator: " · ")
      let title = entry.display(mask: mask) + (note.isEmpty ? "" : "  " + note)
      return Row(title: title, action: .complete(item))
    }
  }

  // 展开面板使用全局序号。只在个人信息匹配成功后，才额外取一次跨页拼音候选。
  private func allCandidates(session: UInt64, firstPage: [String]) -> [String] {
    struct Snapshot: Decodable { let candidates: [String] }
    var ptr: UnsafeMutablePointer<CChar>?
    guard heng_get_candidates(session, 120, &ptr) != 0, let ptr else { return firstPage }
    defer { heng_free_string(ptr) }
    let data = Data(bytes: ptr, count: strlen(ptr))
    guard let all = try? JSONDecoder().decode(Snapshot.self, from: data).candidates,
          all.starts(with: firstPage) else { return firstPage }
    return all
  }

  /// 中文组字仍交由引擎处理，命中后在同一窗口保留拼音候选及其全局序号。
  /// 不再缓存并比对 `client.markedRange()`：Electron/Chromium/Safari/Qt 等异步宿主在
  /// `setMarkedText` 刚返回时读到的 `markedRange()` 常滞后一拍，导致按空格时误判失配而
  /// 重置丢弃。改由引擎组合态与 `hengGetInput(session) == raw` 作为权威校验。
  func composing(client: IMKTextInput, session: UInt64, candidates: [String], comments: [String],
                 page: Int, lastPage: Bool) -> Bool {
    guard page == 0, owner === SquirrelInputController.lastActive, !IsSecureEventInputEnabled(),
          book.active, !hengGetOption(session, "full_shape"),
          let input = hengGetInput(session), !input.isEmpty,
          heng_get_caret_pos(session) == input.utf8.count else { reset(); return false }
    let first = comments.prefix { $0 == "自定义短语" }.count
    let matches = book.matches(input).filter { !candidates.prefix(first).contains($0.entry.value) }
    guard !matches.isEmpty else { reset(); return false }
    let words = lastPage ? candidates : allCandidates(session: session, firstPage: candidates)
    let ordinary = words.indices.map { Row(title: words[$0], action: .ordinary($0)) }
    let included = Set(matches.map(\.entry.value))
    let items = Array(ordinary.prefix(first)) + makeRows(matches) +
      ordinary.dropFirst(first).filter { !included.contains($0.title) }
    direct = nil
    directCheckedOnce = false
    directHasDoc = false
    directTracksCaret = false
    inComposing = true
    return show(items, query: input, session: session)
  }

  private func updateDirect(_ run: PersonalRun, session: UInt64) {
    guard !run.raw.isEmpty else { reset(); return }
    let canReplace = run.start >= 0 && (!directCheckedOnce || directHasDoc || directTracksCaret)
    let matches = book.matches(run.raw).filter { match in
      // 宿主既不提供原文也不推进光标坐标时仅展示可安全追加的前缀匹配，避免承诺无法替换的尾号
      if !canReplace {
        return !match.suffix && match.entry.value.hasPrefix(run.raw)
      }
      return true
    }
    let items = makeRows(matches)
    if items.isEmpty {
      if visible { reset() }
    } else {
      _ = show(items, query: run.raw, session: session)
    }
    // 未达到阈值或刚跳过尾号长度时仍要能继续输入或退格。
    direct = run
  }

  /// 校验直接输入序列是否仍处于原位。
  /// - 宿主支持 `attributedSubstring`（AppKit 等）：严格逐字核对原文与光标；
  /// - 宿主不支持 `attributedSubstring`（返回 nil，常见于 Electron/Chromium/终端/微信等）：
  ///   依赖无选区、光标推进一致性及点击/失焦/方向键重置保护，避免每次按空格都被静默拒绝。
  private func isDirectValid(_ run: PersonalRun, client: IMKTextInput) -> Bool {
    directCheckedOnce = true
    let sel = client.selectedRange()
    let doc = run.start >= 0 ? client.attributedSubstring(from: run.range)?.string : nil
    if let doc {
      directHasDoc = true
      return run.valid(selection: sel, content: doc)
    }
    guard sel.length == 0 else { return false }
    if run.start >= 0 && sel.location != NSNotFound {
      if sel.location == NSMaxRange(run.range) {
        directTracksCaret = true
        return true
      }
      if !directTracksCaret && sel.location == run.start {
        return true
      }
      return false
    }
    return true
  }

  /// 计算直接输入时的上屏文本与替换范围。
  private func resolveDirectEdit(_ run: PersonalRun, match: PersonalMatch,
                                 client: IMKTextInput) -> (String, NSRange)? {
    let sel = client.selectedRange()
    let doc = run.start >= 0 ? client.attributedSubstring(from: run.range)?.string : nil
    if let doc {
      return run.edit(match, selection: sel, content: doc)
    }
    // 宿主不支持读取原文：仅在无选区且光标未移位时允许补全。
    guard sel.length == 0, !run.raw.isEmpty, match.entry.value.count > run.raw.count else {
      return nil
    }
    let caretAtEnd = run.start >= 0 && sel.location == NSMaxRange(run.range)
    if run.start >= 0 && sel.location != NSNotFound && !caretAtEnd {
      if directTracksCaret || sel.location != run.start {
        return nil
      }
    }
    if !match.suffix && match.entry.value.hasPrefix(run.raw) {
      return (String(match.entry.value.dropFirst(run.raw.count)), NSRange(location: NSNotFound, length: 0))
    }
    // 尾号或大小写不一致需替换原文：仅当宿主准确跟踪光标偏移时允许按范围替换。
    guard caretAtEnd else { return nil }
    guard match.suffix ? match.entry.value.hasSuffix(run.raw)
                       : match.entry.value.lowercased().hasPrefix(run.raw.lowercased()) else {
      return nil
    }
    return (match.entry.value, run.range)
  }

  func navigate(_ keysym: Int32, session: UInt64) -> Bool {
    guard visible, !IsSecureEventInputEnabled(), owner === SquirrelInputController.lastActive,
          heng_ui_local_key(session, revision, keysym) >= 0 else { reset(); return false }
    navigated = true
    return true
  }

  /// 已落入文档的数字使用绝对位置。快捷键只在有可见候选时接管。
  func select(_ offset: Int? = nil, client: IMKTextInput, session: UInt64) -> Bool {
    let target = offset ?? (navigated ? Int(heng_ui_local_key(session, revision, 0x20)) : 0)
    guard let owner, rows.indices.contains(target), !IsSecureEventInputEnabled(), book.active,
          owner === SquirrelInputController.lastActive else { reset(); return false }
    if inComposing {
      guard hengGetInput(session) == raw else { reset(); return false }
    }
    switch rows[target].action {
    case .ordinary(let i):
      reset()
      return owner.selectGlobalCandidate(i)
    case .complete(let match):
      let query = raw
      guard book.matches(query).contains(where: {
        $0.entry.id == match.entry.id && $0.entry.value == match.entry.value && $0.suffix == match.suffix
      }) else { reset(); return false }
      let edit: (String, NSRange)
      if let run = direct {
        guard let replacement = resolveDirectEdit(run, match: match, client: client) else {
          reset()
          return false
        }
        edit = replacement
      } else {
        edit = (match.entry.value, NSRange(location: NSNotFound, length: 0))
      }
      reset()
      owner.insertPersonal(edit.0, range: edit.1)
      PersonalStore.shared.update { $0.selected(match, for: query) }
      return true
    }
  }

  /// nil 继续走原先的组词路径，false 让宿主照常输入，true 表示本次已经处理。
  func key(_ event: NSEvent, client: IMKTextInput, session: UInt64) -> Bool? {
    guard !IsSecureEventInputEnabled(), book.active,
          event.modifierFlags.intersection([.command, .control, .option]).isEmpty,
          owner === SquirrelInputController.lastActive else { reset(); return nil }
    var status = HengStatus()
    status.data_size = Int32(MemoryLayout<HengStatus>.size)
    guard heng_get_status(session, &status) != 0 else { reset(); return nil }
    defer { heng_free_status(&status) }
    guard status.is_disabled == 0, status.is_full_shape == 0,
          let scheme = status.schema_id, String(cString: scheme) != "t9" else { reset(); return nil }
    let composing = status.is_composing != 0
    if inComposing, !composing || hengGetInput(session) != raw { reset(); return nil }
    if event.modifierFlags.contains(.shift), event.characters?.first.map(PersonalBook.token) != true {
      reset()
      return nil
    }
    if visible && (Int(event.keyCode) == kVK_Space || event.characters == " " || Int(event.keyCode) == kVK_Tab) {
      return select(client: client, session: session)
    }
    if let run = direct, composing || !isDirectValid(run, client: client) {
      reset()
    }
    if visible {
      switch Int(event.keyCode) {
      case kVK_LeftArrow: return navigate(0xff51, session: session)
      case kVK_UpArrow: return navigate(0xff52, session: session)
      case kVK_RightArrow: return navigate(0xff53, session: session)
      case kVK_DownArrow: return navigate(0xff54, session: session)
      case kVK_PageUp: return navigate(0xff55, session: session)
      case kVK_PageDown: return navigate(0xff56, session: session)
      case kVK_Return, kVK_ANSI_KeypadEnter, kVK_Escape:
        let literal = inComposing ? raw : nil
        reset()
        if let literal { owner?.insertPersonal(literal, range: .empty) }
        return true
      default: break
      }
    }
    if Int(event.keyCode) == kVK_Delete, var run = direct {
      run.raw.removeLast()
      updateDirect(run, session: session)
      return false
    }
    guard let text = event.characters, text.count == 1, let ch = text.first, PersonalBook.token(ch) else {
      reset()
      return nil
    }
    if composing {
      // 在邮箱中继续键入 @、数字等，不能当成选词键或中文标点。
      guard !ch.isLetter, let input = hengGetInput(session), !input.isEmpty,
            input.allSatisfy(PersonalBook.token), heng_get_caret_pos(session) == input.utf8.count,
            visible || book.canContinue(input + text) else { return nil }
      let mr = client.markedRange()
      let start: Int
      if mr.location != NSNotFound {
        start = mr.location
      } else {
        let sel = client.selectedRange()
        start = (sel.location != NSNotFound && sel.location >= 0) ? sel.location : -1
      }
      let literal = input + text
      reset()
      owner?.insertPersonal(literal, range: .empty)
      updateDirect(PersonalRun(start: start, raw: literal), session: session)
      return true
    }
    let ascii = status.is_ascii_mode != 0 || event.modifierFlags.contains(.capsLock)
    if var run = direct {
      let next = run.raw + text
      let digits = next.allSatisfy(PersonalBook.digit)
      if !digits && !run.raw.contains("@") && !book.canContinue(next) {
        reset()
        return nil
      }
      if event.modifierFlags.contains(.shift) { heng_clear(session) }
      if next.utf8.count > 256 { reset(); return false }
      run.raw = next
      updateDirect(run, session: session)
      return false
    }
    guard ch.isNumber || (ascii && ch.isLetter) else { return nil }
    guard (ch.isNumber && book.options.suffix) || book.canContinue(text) else { return nil }
    let selection = client.selectedRange()
    guard selection.length == 0 else { return nil }
    let start = (selection.location != NSNotFound && selection.location >= 0) ? selection.location : -1
    // 不从一串更长数字的中间重新计数，尤其是点按光标后键入的验证码。
    if start > 0 {
      let left = NSRange(location: start - 1, length: 1)
      if let prior = client.attributedSubstring(from: left)?.string.last,
         PersonalBook.digit(prior) || (ascii && prior.isASCII && prior.isLetter) { return nil }
    }
    heng_clear(session)
    directCheckedOnce = false
    directHasDoc = false
    directTracksCaret = false
    updateDirect(PersonalRun(start: start, raw: text), session: session)
    return false
  }
}
