// swiftc sources/PersonalInfo.swift tests/PersonalInfoTests.swift -o /tmp/heng-personal-tests
import Foundation

@main
enum PersonalInfoTests {
  static func main() throws {
    let phone = PersonalEntry(kind: .phone, value: "13600001234", note: "演示号")
    let other = PersonalEntry(kind: .phone, value: "13611111234")
    let qq = PersonalEntry(kind: .qq, value: "12345678")
    let email = PersonalEntry(kind: .email, value: "Test_1+demo@example.org")
    var custom = PersonalEntry(kind: .custom, value: "demo-1234")
    var book = PersonalBook()
    assert(!book.active)
    for item in [phone, other, qq, email, custom] { try book.save(item) }
    assert(book.matches("13").isEmpty)
    assert(book.matches("136").map(\.entry) == [phone, other])
    assert(book.matches("1360").map(\.entry) == [phone])
    assert(book.matches("0000").isEmpty)
    assert(book.matches("13600001234").isEmpty)
    assert(book.matches("1234").map(\.entry) == [qq, phone, other])
    assert(book.matches("5678").first?.suffix == true)
    assert(book.matches("01234").isEmpty)
    custom.allowSuffix = true
    try book.save(custom)
    assert(book.matches("1234").last?.entry == custom)
    assert(book.matches("test_1+demo@ex").first?.entry == email)
    assert(book.matches("test_1+demo@example.org").isEmpty)
    assert(book.matches("test 1").isEmpty)
    assert(phone.display(mask: true) == "136••••1234")
    assert(!email.display(mask: true).contains("demo"))
    assert(PersonalBook.detect(phone.value) == .phone)
    assert(PersonalBook.detect(qq.value) == .qq)
    assert(PersonalBook.detect(email.value) == .email)
    for invalid in [PersonalEntry(kind: .phone, value: "136"),
                    PersonalEntry(kind: .email, value: "a@@example.org"),
                    PersonalEntry(kind: .email, value: email.value.lowercased()),
                    PersonalEntry(kind: .custom, value: "line\nbreak"),
                    PersonalEntry(kind: .qq, value: "12.34")] {
      let before = book
      do { try book.save(invalid); fatalError("invalid entry accepted") }
      catch is PersonalError { assert(book == before) }
    }
    print("✓ 匹配、分类、去重、脱敏和校验")

    let prefix = book.matches("136")[0]
    let tail = book.matches("1234")[1]
    let mail = book.matches("test")[0]
    let start = "备注📱".utf16.count
    for (raw, match) in [("136", prefix), ("1234", tail), ("test", mail), ("Test", mail)] {
      let run = PersonalRun(start: start, raw: raw)
      let pos = NSRange(location: start + raw.utf16.count, length: 0)
      let (insert, range) = run.edit(match, selection: pos, content: raw)!
      let doc = NSMutableString(string: "备注📱" + raw + "。")
      doc.replaceCharacters(in: range.location == NSNotFound ? pos : range, with: insert)
      assert(doc as String == "备注📱" + match.entry.value + "。")
      if raw == "136" { assert(insert == "00001234" && range.location == NSNotFound) }
      if raw == "1234" { assert(range == NSRange(location: start, length: 4)) }
      assert(run.edit(match, selection: pos, content: nil) == nil)
      assert(run.edit(match, selection: pos, content: "9999") == nil)
      assert(run.edit(match, selection: NSRange(location: pos.location, length: 1), content: raw) == nil)
      assert(run.edit(match, selection: NSRange(location: start, length: 0), content: raw) == nil)
      assert(run.edit(match, selection: NSRange(location: NSNotFound, length: 0), content: raw) == nil)
    }
    print("✓ 前缀追加、尾号和大小写替换、UTF-16 范围及光标保护")

    book.selected(book.matches("136")[1], for: "136")
    book.selected(book.matches("1234").first { $0.entry.id == phone.id }!, for: "1234")
    assert(book.matches("136")[0].entry.id == other.id)
    assert(book.matches("1234")[0].entry.id == phone.id)
    book.options.ignoreCase = false
    assert(book.matches("test").isEmpty && book.matches("Test").count == 1)
    book.options.prefix = false
    assert(book.matches("136").isEmpty && book.matches("1234").allSatisfy(\.suffix))
    book.options.tailLength = 3
    assert(book.matches("234").count == 3 && book.matches("1234").isEmpty)
    book.options.suffix = false
    assert(!book.active)
    book.options = PersonalOptions()
    book.options.enabled = false
    assert(book.matches("136").isEmpty && !book.canContinue("136"))
    book.options.enabled = true
    print("✓ 同码偏好独立、开关与尾号长度")

    let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    defer { try? FileManager.default.removeItem(at: dir) }
    let storage = PersonalFile(file: dir.appendingPathComponent("items.json"))
    let legacy = dir.appendingPathComponent("items.v1")
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    let original = Data([1, 2, 3])
    try original.write(to: legacy)
    let empty = try storage.read()
    assert(empty == PersonalBook())
    try storage.write(book)
    let loaded = try storage.read()
    assert(loaded == book && loaded.matches("136")[0].entry.id == other.id)
    let data = try Data(contentsOf: storage.file)
    assert(data.range(of: Data(phone.value.utf8)) != nil && data.range(of: Data(email.value.utf8)) != nil)
    let attrs = try FileManager.default.attributesOfItem(atPath: storage.file.path)
    assert(attrs[.posixPermissions] as? Int == 0o600)
    let preserved = try Data(contentsOf: legacy)
    assert(preserved == original)
    try Data("{".utf8).write(to: storage.file)
    assert((try? storage.read()) == nil)
    var edited = other
    edited.note = "修改备注"
    try book.save(edited)
    assert(book.matches("136").first?.entry.uses == 1)
    edited.value = "13622225678"
    try book.save(edited)
    assert(book.matches("136").first?.entry.id == phone.id)
    book.delete(phone.id)
    assert(book.matches("136")[0].entry.uses == 0)
    assert(!book.matches("1234").contains { $0.entry.id == phone.id })
    print("✓ 本机明文读写、文件权限、旧文件保留、损坏检测、编辑和删除后的偏好清理")
  }
}
