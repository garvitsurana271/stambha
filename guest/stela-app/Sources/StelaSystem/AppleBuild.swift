// Apple's build numbers: how they are written, read and ordered.
import Foundation

/// An Apple build such as `26C62`: its Darwin major, train letter, number and
/// suffix, in order.
public struct AppleBuild: Comparable, Equatable, Sendable {
  let darwin: Int
  let train: UInt8
  let number: Int
  let suffix: String

  public init?(_ text: String) {
    let bytes = Array(text.utf8)
    func digits(from start: Int) -> Int {
      bytes[start...].firstIndex { !(48...57).contains($0) } ?? bytes.count
    }
    guard bytes.count <= 16 else { return nil }
    let letter = digits(from: 0)
    guard letter > 0, letter < bytes.count, (65...90).contains(bytes[letter]) else { return nil }
    let end = digits(from: letter + 1)
    guard let darwin = Int(String(decoding: bytes[..<letter], as: UTF8.self)),
      let number = Int(String(decoding: bytes[(letter + 1)..<end], as: UTF8.self)),
      bytes[end...].allSatisfy({ (97...122).contains($0) })
    else { return nil }
    self.darwin = darwin
    self.train = bytes[letter]
    self.number = number
    self.suffix = String(decoding: bytes[end...], as: UTF8.self)
  }

  public static func < (a: AppleBuild, b: AppleBuild) -> Bool {
    (a.darwin, Int(a.train), a.number, a.suffix) < (b.darwin, Int(b.train), b.number, b.suffix)
  }

  /// The build a `SystemVersion.plist` names, as it is written there.
  public static func named(inSystemVersion path: String) -> String? {
    systemVersion(path).flatMap { named(inSystemVersion: $0) }
  }

  static func named(inSystemVersion data: Data) -> String? {
    text("ProductBuildVersion", in: data).flatMap { AppleBuild($0) == nil ? nil : $0 }
  }

  /// The macOS version it names, such as `27.3.1`.
  public static func version(inSystemVersion path: String) -> String? {
    systemVersion(path).flatMap { version(inSystemVersion: $0) }
  }

  static func version(inSystemVersion data: Data) -> String? {
    text("ProductVersion", in: data).flatMap { isVersion($0) ? $0 : nil }
  }

  static func isVersion(_ text: some StringProtocol) -> Bool {
    text.utf8.count <= 16
      && text.utf8.split(separator: 46, omittingEmptySubsequences: false).allSatisfy { part in
        !part.isEmpty && part.allSatisfy { (48...57).contains($0) }
      }
  }

  private static func systemVersion(_ path: String) -> Data? {
    // The real ones are under 1 KB.
    guard let file = FileIdentity(path: path), file.bytes <= 65536 else { return nil }
    return FileManager.default.contents(atPath: path)
  }

  private static func text(_ key: String, in data: Data) -> String? {
    let plist = try? PropertyListSerialization.propertyList(from: data, format: nil)
    return (plist as? [String: Any])?[key] as? String
  }

  /// Whether `text` is a build in the form of an update's label: `26B131`, `26C62a`.
  static func isPlain(_ text: some StringProtocol) -> Bool {
    let bytes = Array(text.utf8)
    func isDigit(_ byte: UInt8) -> Bool { (48...57).contains(byte) }
    guard bytes.count >= 4, bytes[..<2].allSatisfy(isDigit), (65...90).contains(bytes[2])
    else { return false }
    let number = bytes[3...].prefix(while: isDigit)
    let suffix = bytes[number.endIndex...]
    return (1...5).contains(number.count) && suffix.count <= 1
      && suffix.allSatisfy { (97...122).contains($0) }
  }

  /// Whether both are builds of one macOS major version.
  public func sameMajor(as other: AppleBuild) -> Bool { darwin == other.darwin }
}
