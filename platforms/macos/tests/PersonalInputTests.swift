// Standalone macOS integration test. Link the real engine and exercise PersonalInput
// with an offscreen NSTextView. No system input source or user data is changed.
// Run from platforms/macos with the built libheng_core.dylib in lib/.
// swiftc -import-objc-header ../../core/include/heng.h sources/Personal{Info,Input}.swift \
//   tests/PersonalInputTests.swift -Llib -lheng_core -Xlinker -rpath -Xlinker "$PWD/lib" -o /tmp/heng-input-tests
// /tmp/heng-input-tests "$HOME/Library/Input Methods/SquirrelDev.app/Contents/SharedSupport"
import AppKit
import Carbon

struct IMKTextInput {
  let view: NSTextView
  var hideSubstring = false
  var overrideMarked: NSRange?
  func selectedRange() -> NSRange { view.selectedRange() }
  func markedRange() -> NSRange { overrideMarked ?? view.markedRange() }
  func attributedSubstring(from range: NSRange) -> NSAttributedString? {
    if hideSubstring { return nil }
    return view.attributedSubstring(forProposedRange: range, actualRange: nil)
  }
}
extension NSRange { static var empty: NSRange { NSRange(location: NSNotFound, length: 0) } }
// Use the same Slint window callback as the input method, without displaying a real window.
final class Frames {
  static let shared = Frames()
  let rendered = DispatchSemaphore(value: 0)
  func receive(_ win: UInt8, _ op: UInt8, _ bytes: UnsafeRawPointer?, _ length: Int, _ w: UInt32, _ h: UInt32) {
    guard win == 0, op == 3, bytes != nil, length > 0 else { return }
    rendered.signal()
  }
}
final class PersonalStore {
  static let shared = PersonalStore()
  var book = PersonalBook()
  var currentBook: PersonalBook { book }
  func update(_ change: (inout PersonalBook) -> Void) { change(&book) }
}
func hengGetOption(_ session: UInt64, _ key: String) -> Bool { heng_get_option(session, key) != 0 }
func hengGetInput(_ session: UInt64) -> String? {
  var p: UnsafeMutablePointer<CChar>?
  guard heng_get_input(session, &p) != 0, let p else { return nil }
  defer { heng_free_string(p) }
  return String(cString: p)
}
final class SquirrelInputController {
  static weak var lastActive: SquirrelInputController?
  let session: UInt64
  let view = NSTextView()
  lazy var personal = PersonalInput(owner: self)
  var selected: Int?
  var useRealSelection = false
  init(session: UInt64) { self.session = session }
  func selectGlobalCandidate(_ offset: Int) -> Bool {
    selected = offset
    guard useRealSelection else { return true }
    guard heng_select_candidate_global(session, Int32(offset), nil) != 0 else { return false }
    var ptr: UnsafeMutablePointer<CChar>?
    guard heng_commit_text(session, &ptr) != 0, let ptr else { return false }
    defer { heng_free_string(ptr) }
    view.insertText(String(cString: ptr), replacementRange: .empty)
    return true
  }
  func personalAnchor() -> (Int32, Int32, Int32) { (60, 100, 80) }
  func pickPersonal(_ target: UInt64, revision: UInt64, index: Int) {
    guard session == target else { return }
    personal.click(index, revision: revision, client: IMKTextInput(view: view), session: session)
  }
  func insertPersonal(_ text: String, range: NSRange) {
    heng_clear(session)
    view.insertText(text, replacementRange: range)
  }
  func reset(_ s: String = "") {
    personal.reset()
    heng_clear(session)
    view.string = s
    view.setSelectedRange(NSRange(location: s.utf16.count, length: 0))
  }
  func key(_ code: Int, _ text: String = "", _ flags: NSEvent.ModifierFlags = []) -> Bool? {
    let event = NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: flags,
                                timestamp: 0, windowNumber: 0, context: nil, characters: text,
                                charactersIgnoringModifiers: text, isARepeat: false, keyCode: UInt16(code))!
    return personal.key(event, client: IMKTextInput(view: view), session: session)
  }
  func type(_ text: String) {
    for ch in text {
      if key(kVK_ANSI_A, String(ch)) != true {
        view.insertText(String(ch), replacementRange: .empty)
      }
    }
  }
  func marked(_ text: String) {
    reset("前文")
    for b in text.utf8 { assert(heng_process_key(session, Int32(b), 0) != 0) }
    view.setMarkedText(text, selectedRange: NSRange(location: text.utf16.count, length: 0), replacementRange: .empty)
    assert(personal.composing(client: IMKTextInput(view: view), session: session, candidates: ["短语", "测试"],
                              comments: ["自定义短语", ""], page: 0, lastPage: false))
  }
}
@main
enum InputTests {
  static func main() throws {
    _ = NSApplication.shared
    let temp = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    try FileManager.default.createDirectory(at: temp, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: temp) }
    assert(heng_create(CommandLine.arguments[1], temp.path) == 0)
    let s = heng_start_session("im.heng.test.personal")
    defer { heng_end_session(s); heng_destroy() }
    assert(s != 0 && heng_select_schema(s, "rime_ice") != 0)
    heng_set_screen_info(1600, 1000, 1)
    heng_set_inline_preedit(1)
    heng_set_window_handler({ _, win, op, bytes, length, w, h in
      Frames.shared.receive(win, op, bytes, length, w, h)
    }, nil)
    defer { heng_set_window_handler(nil, nil) }
    let c = SquirrelInputController(session: s)
    SquirrelInputController.lastActive = c
    let phone = "13600001234", other = "13611115678", mail = "test@example.org"
    let store = PersonalStore.shared
    for value in [phone, other, mail, "user1+demo@example.org"] {
      try store.book.save(PersonalEntry(kind: PersonalBook.detect(value), value: value))
    }
    c.reset("正文📱")
    c.type("13")
    assert(!c.personal.visible)
    c.type("6")
    assert(c.personal.visible)
    assert(Frames.shared.rendered.wait(timeout: .now() + 3) == .success)
    assert(c.key(kVK_RightArrow) == true && c.key(kVK_Space, " ") == true)
    assert(c.view.string == "正文📱" + other)
    c.reset(); c.type("136")
    assert(c.key(kVK_Space) == true && c.view.string == other)
    c.reset(); c.type("136")
    c.type("0")
    assert(c.personal.visible && c.view.string == "1360")
    assert(c.key(kVK_Tab) == true && c.view.string == phone)
    c.reset("前文📱"); c.type("1234")
    assert(c.key(kVK_Space) == true)
    assert(c.view.string == "前文📱" + phone)
    print("✓ NSTextView 前缀追加、选中记忆、继续数字、尾号原位替换")
    c.reset(); c.type("12345")
    assert(!c.personal.visible && c.key(kVK_Delete) == false)
    c.view.deleteBackward(nil)
    assert(c.personal.visible && c.key(kVK_Escape) == true && c.view.string == "1234")
    c.reset(); c.type("991234"); assert(!c.personal.visible)
    c.reset(); c.type("1234")
    c.view.setSelectedRange(NSRange(location: 0, length: 0))
    assert(c.key(kVK_Space) == false && c.view.string == "1234")
    c.reset(); c.type("136")
    assert(c.key(kVK_ANSI_V, "v", .command) == nil && !c.personal.visible)
    c.reset(); c.type("136")
    assert(c.key(kVK_Return) == true && c.view.string == "136")
    print("✓ 退格、超长数字、移光标、快捷键、回车和 Esc")
    c.marked("test")
    assert(c.key(kVK_Space) == true && c.selected == 0)
    c.marked("test")
    assert(c.personal.select(2, client: IMKTextInput(view: c.view), session: s) && c.selected == 1)
    c.marked("test")
    assert(c.key(kVK_DownArrow) == true)
    assert(c.key(kVK_RightArrow) == true && c.key(kVK_Space) == true)
    assert(c.view.string == "前文" + mail)
    c.marked("test")
    assert(c.key(kVK_RightArrow) == true && c.key(kVK_Space) == true)
    assert(c.view.string == "前文" + mail)
    c.marked("test")
    _ = heng_process_key(s, 0xffe1, 1)
    assert(c.key(kVK_ANSI_2, "@", .shift) == true)
    _ = heng_process_key(s, 0xffe1, 1 << 30)
    assert(!hengGetOption(s, "ascii_mode") && c.view.string == "前文test@")
    c.type("example.")
    assert(c.key(kVK_Tab) == true && c.view.string == "前文" + mail)
    c.marked("user")
    assert(c.key(kVK_ANSI_1, "1") == true)
    c.type("+demo@")
    assert(c.key(kVK_Tab) == true && c.view.string == "前文user1+demo@example.org")
    print("✓ 组字候选顺序、翻页、邮箱中的数字、Shift+2、加号和点号")
    c.reset()
    try store.book.save(PersonalEntry(kind: .email, value: "nihao@example.org"))
    for b in "nihao".utf8 { assert(heng_process_key(s, Int32(b), 0) != 0) }
    var ctx = HengContext()
    ctx.data_size = Int32(MemoryLayout<HengContext>.size)
    assert(heng_get_context(s, &ctx) != 0)
    let indices = 0..<Int(ctx.candidate_count)
    let words = indices.map { ctx.candidates[$0].map { String(cString: $0) } ?? "" }
    let comments = indices.map { ctx.comments[$0].map { String(cString: $0) } ?? "" }
    let lastPage = ctx.is_last_page != 0
    heng_free_context(&ctx)
    assert(words.first == "你好")
    c.view.setMarkedText("nihao", selectedRange: NSRange(location: 5, length: 0), replacementRange: .empty)
    assert(c.personal.composing(client: IMKTextInput(view: c.view), session: s, candidates: words,
                                comments: comments, page: 0, lastPage: lastPage))
    c.useRealSelection = true
    assert(c.key(kVK_RightArrow) == true && c.key(kVK_Space) == true)
    assert(c.selected == 0 && c.view.string == "你好")
    print("✓ 同时匹配邮箱和真实拼音时，按 → 和空格上屏「你好」")
    c.reset(); _ = heng_set_option(s, "ascii_mode", 1)
    c.type("TEST@")
    assert(c.key(kVK_Tab) == true && c.view.string == mail)
    c.reset(); _ = heng_set_option(s, "ascii_mode", 0)
    _ = heng_set_option(s, "full_shape", 1)
    assert(c.key(kVK_ANSI_1, "1") == nil)
    _ = heng_set_option(s, "full_shape", 0)
    assert(heng_select_schema(s, "t9") != 0)
    assert(c.key(kVK_ANSI_1, "1") == nil)
    assert(heng_select_schema(s, "rime_ice") != 0)
    print("✓ 英文模式大小写、全角和九键让行")

    // 回归 1：异步宿主（Electron/Chromium/Safari）在 setMarkedText 后 markedRange 滞后/变化时，空格仍须正常上屏
    c.reset("前文")
    for b in "test".utf8 { assert(heng_process_key(s, Int32(b), 0) != 0) }
    c.view.setMarkedText("te st", selectedRange: NSRange(location: 5, length: 0), replacementRange: .empty)
    let laggedClient = IMKTextInput(view: c.view, hideSubstring: false, overrideMarked: NSRange(location: 2, length: 2))
    assert(c.personal.composing(client: laggedClient, session: s, candidates: ["测试"],
                                comments: [""], page: 0, lastPage: true))
    let spaceEv = NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [],
                                   timestamp: 0, windowNumber: 0, context: nil, characters: " ",
                                   charactersIgnoringModifiers: " ", isARepeat: false, keyCode: UInt16(kVK_Space))!
    let settledClient = IMKTextInput(view: c.view, hideSubstring: false, overrideMarked: NSRange(location: 2, length: 5))
    assert(c.personal.key(spaceEv, client: settledClient, session: s) == true)
    assert(c.view.string == "前文" + mail)

    // 回归 2：宿主不支持 attributedSubstring（返回 nil）但跟踪光标时，前缀与尾号空格均可正常上屏
    c.reset("邮箱")
    let noDocClient = IMKTextInput(view: c.view, hideSubstring: true, overrideMarked: nil)
    for ch in "136" {
      let ev = NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [],
                                timestamp: 0, windowNumber: 0, context: nil, characters: String(ch),
                                charactersIgnoringModifiers: String(ch), isARepeat: false, keyCode: UInt16(kVK_ANSI_1))!
      if c.personal.key(ev, client: noDocClient, session: s) != true {
        c.view.insertText(String(ch), replacementRange: .empty)
      }
    }
    assert(c.personal.visible)
    assert(c.personal.key(spaceEv, client: noDocClient, session: s) == true)
    assert(c.view.string == "邮箱" + other)
    print("✓ 异步 markedRange 变化与无 attributedSubstring 宿主下空格正常上屏")
  }
}
