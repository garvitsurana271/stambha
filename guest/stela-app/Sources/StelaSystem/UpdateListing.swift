// Which macOS updates macOS offers, read from `softwareupdate --list`. Only
// releases are taken. Name, version, build and size are read each for itself, and
// an entry that says anything in another way is shown to the user as macOS wrote
// it, not left out in silence.
import Foundation

/// A macOS update as `softwareupdate --list` offers it.
public struct OfferedUpdate: Equatable, Sendable {
  public enum Kind: Equatable, Sendable { case release, beta, candidate }

  /// What `softwareupdate --download` takes, such as `macOS 27.3.1-26C91`.
  public let label: String
  public let version: String
  public let build: String
  public private(set) var kind: Kind
  /// Of a beta or a release candidate, when macOS says it.
  private(set) var number: Int?
  /// The size of its download in MiB, when macOS says it.
  public fileprivate(set) var size: UInt64?

  /// Nil unless it is the label of a whole macOS: everything else has no build.
  init?(label: String) {
    guard label.utf8.count <= 64, let dash = label.lastIndex(of: "-"),
      let name = MacName(String(label[..<dash])), AppleBuild.isPlain(label[label.index(after: dash)...])
    else { return nil }
    self.label = label
    version = name.version
    build = String(label[label.index(after: dash)...])
    kind = name.kind
    number = name.number
    // A release has no such build, whatever the words say.
    if kind == .release, AppleBuild(build)?.isTest == true { kind = .beta }
  }

  /// Takes what the title says beside the label; false when they contradict each
  /// other.
  fileprivate mutating func add(_ title: MacName) -> Bool {
    guard AppleBuild.compare(title.version, version) == .orderedSame else { return false }
    guard title.kind != .release else { return true }
    guard kind == .release || kind == title.kind || number == nil && isBetaByBuild else { return false }
    guard number == nil || title.number == nil || number == title.number else { return false }
    kind = title.kind
    number = number ?? title.number
    return true
  }

  /// Takes in another entry for the same version and build, which is the same
  /// macOS. What is offered as a release is one, whatever else it is called.
  fileprivate mutating func merge(_ other: OfferedUpdate) {
    let sizes = [size, other.size]
    if kind != .release, other.kind == .release {
      self = other
    } else if let number, let another = other.number, number != another {
      self.number = nil
    } else {
      number = number ?? other.number
    }
    // Two sizes for one macOS are none.
    size = sizes[0] == sizes[1] ? sizes[0] : nil
  }

  /// Whether nothing but the build made it a beta.
  private var isBetaByBuild: Bool {
    kind == .beta && MacName(String(label[..<label.lastIndex(of: "-")!]))?.kind == .release
  }

  /// Such as `macOS 27.3 beta 2`.
  public var name: String {
    let count = number.map { " \($0)" } ?? ""
    switch kind {
    case .release: return "macOS \(version)"
    case .beta: return "macOS \(version) beta\(count)"
    case .candidate: return "macOS \(version) RC\(count)"
    }
  }

  /// The size in the words after `Size: `, such as `3023161KiB`, in MiB and
  /// rounded up; nil when it is in any other form, or 0.
  static func size(_ text: String) -> UInt64? {
    let digits = text.prefix { ("0"..."9").contains($0) }
    guard digits.utf8.count <= 10, text.dropFirst(digits.count) == "KiB",
      let kibibytes = UInt64(digits), kibibytes > 0
    else { return nil }
    return (kibibytes + 1023) / 1024
  }
}

/// A name such as `macOS 27.3`, `macOS Big Sur 11.3 beta 2` or `macOS 13.1 RC`:
/// these are the forms of earlier releases, betas and release candidates.
private struct MacName {
  let version: String
  let kind: OfferedUpdate.Kind
  let number: Int?

  /// What is no name of a macOS: an update of a part of it has such words.
  private static let reserved: Set<String> = [
    "beta", "rc", "release", "candidate", "public", "developer", "seed", "security", "response",
    "background", "improvement", "supplemental", "update", "installer", "recovery",
  ]

  init?(_ text: String) {
    let words = text.split(separator: " ", omittingEmptySubsequences: false).map(String.init)
    guard words.first == "macOS", let place = words.firstIndex(where: AppleBuild.isVersion),
      place <= 3
    else { return nil }
    for word in words[1..<place] {
      guard !word.isEmpty, !Self.reserved.contains(word.lowercased()),
        word.utf8.allSatisfy({ (65...90).contains($0) || (97...122).contains($0) })
      else { return nil }
    }
    var rest = words[(place + 1)...].map { $0.lowercased() }
    var number: Int?
    if rest.count > 1, let last = rest.last, (1...2).contains(last.utf8.count),
      last.utf8.allSatisfy({ (48...57).contains($0) }), let count = Int(last), count > 0
    {
      number = count
      rest.removeLast()
    }
    switch rest.joined(separator: " ") {
    case "": kind = .release
    case "beta", "public beta", "developer beta": kind = .beta
    case "rc", "release candidate": kind = .candidate
    default: return nil
    }
    version = words[place]
    self.number = number
  }
}

extension AppleBuild {
  /// Whether it is a beta's: `26C5030h`. The release of that train counts on
  /// without the 5000, so `26C62` comes after it. A release candidate has the
  /// build of a release. Apple's builds for one new Mac count from 2000 or 8000.
  public var isTest: Bool { !suffix.isEmpty || (5000..<6000).contains(number) }

  /// The number in its train, whatever it counts from.
  private var place: Int { number % 1000 }

  static func compare(_ a: String, _ b: String) -> ComparisonResult {
    func parts(_ text: String) -> [Int] {
      var parts = text.split(separator: ".").map { Int($0) ?? 0 }
      while parts.last == 0 { parts.removeLast() }
      return parts
    }
    let (a, b) = (parts(a), parts(b))
    return a == b ? .orderedSame : a.lexicographicallyPrecedes(b) ? .orderedAscending : .orderedDescending
  }

  enum Order: Equatable { case newer, older, same, unclear, otherMajor }

  /// How this build of `version` stands to the installed one. The version counts
  /// first, because a beta's build is higher than its release's. Whatever the
  /// builds do not bear out is unclear, and never simply newer.
  func order(version: String, installed: AppleBuild, installedVersion: String?) -> Order {
    if self == installed { return .same }
    guard sameMajor(as: installed) else { return .otherMajor }
    let isPlain = !isTest && !installed.isTest
    guard let installedVersion else {
      return isPlain ? (self > installed ? .newer : .older) : .unclear
    }
    switch Self.compare(version, installedVersion) {
    case .orderedAscending: return .older
    case .orderedDescending:
      return train > installed.train || train == installed.train && (!isPlain || self > installed)
        ? .newer : .unclear
    case .orderedSame: break
    }
    guard train == installed.train else { return .unclear }
    switch (installed.isTest, isTest) {
    case (false, false), (true, true): return self > installed ? .newer : .older
    case (true, false): return place >= installed.place ? .newer : .unclear
    case (false, true): return place <= installed.place ? .older : .unclear
    }
  }
}

/// What `softwareupdate --list` has for this Mac.
public struct UpdateListing: Equatable, Sendable {
  public enum Reason: Equatable, Sendable { case unknown, contradicts, twice, test, older, otherMajor }
  public struct Skipped: Equatable, Sendable {
    /// As macOS wrote it.
    public let line: String
    public let why: Reason
  }

  /// What may be downloaded: the newest release.
  public private(set) var update: OfferedUpdate?
  /// Whether nobody can tell from the builds that it is newer than the installed
  /// macOS.
  public private(set) var isUnclear = false
  /// The macOS updates that were left out, but for the one that is installed.
  public private(set) var skipped: [Skipped] = []

  /// Nil when the installed build is not known.
  public init?(_ list: String, installed: String?, version installedVersion: String?) {
    guard let installed = installed.flatMap({ AppleBuild($0) }) else { return nil }
    func skip(_ line: String, _ why: Reason) {
      let one = Skipped(line: Self.shown(line), why: why)
      if !skipped.contains(one) { skipped.append(one) }
    }
    var read: [(update: OfferedUpdate, lines: [String])] = []
    // The labels of which one entry at least can't be right.
    var wrong: Set<String> = []
    for entry in Self.entries(list) {
      let line = entry.line
      func refuse(_ why: Reason) {
        if let label = entry.label { wrong.insert(label) }
        skip(line, why)
      }
      guard let label = entry.label else {
        refuse(.unknown)
        continue
      }
      var update = OfferedUpdate(label: label)
      if update == nil {
        // Safari and the like are no macOS.
        if line.lowercased().contains("macos") || line.contains("Action: restart") { refuse(.unknown) }
        continue
      }
      if let detail = entry.detail {
        guard let fields = Self.fields(detail), let title = fields["Title"].flatMap({ MacName($0) }),
          let version = fields["Version"], AppleBuild.isVersion(version)
        else {
          refuse(.unknown)
          continue
        }
        guard AppleBuild.compare(version, title.version) == .orderedSame, update!.add(title) else {
          refuse(.contradicts)
          continue
        }
        update!.size = fields["Size"].flatMap { OfferedUpdate.size($0) }
      }
      read.append((update!, [line]))
    }
    // One macOS is offered once, however often and under whatever label it is there.
    var merged: [(update: OfferedUpdate, lines: [String])] = []
    for one in read {
      if wrong.contains(one.update.label) {
        if AppleBuild(one.update.build) != installed { skip(one.lines[0], .twice) }
      } else if let same = merged.firstIndex(where: {
        $0.update.build == one.update.build
          && AppleBuild.compare($0.update.version, one.update.version) == .orderedSame
      }) {
        merged[same].update.merge(one.update)
        merged[same].lines += one.lines
      } else {
        merged.append(one)
      }
    }
    var found: [(update: OfferedUpdate, isUnclear: Bool)] = []
    for (offered, lines) in merged {
      let order = AppleBuild(offered.build)?.order(
        version: offered.version, installed: installed, installedVersion: installedVersion)
      switch order {
      case .same?: continue
      case .older?: lines.forEach { skip($0, .older) }
      case .otherMajor?, nil: lines.forEach { skip($0, .otherMajor) }
      case .newer?, .unclear?:
        guard offered.kind == .release else {
          lines.forEach { skip($0, .test) }
          continue
        }
        found.append((offered, order == .unclear))
      }
    }
    found.sort { a, b in
      let order = AppleBuild.compare(a.update.version, b.update.version)
      return order == .orderedSame
        ? AppleBuild(a.update.build)! > AppleBuild(b.update.build)! : order == .orderedDescending
    }
    // One that is surely newer goes before one that may be.
    let first = found.first { !$0.isUnclear } ?? found.first
    update = first?.update
    isUnclear = first?.isUnclear == true
  }

  // MARK: What the user reads

  /// Why there is nothing to download.
  public var nothing: String {
    let none =
      skipped.isEmpty
      ? "macOS offers no newer update of this macOS version now."
      : "macOS offers no update that Stambha can download now."
    return [none, notes].compactMap { $0 }.joined(separator: "\n")
  }

  /// What was left out and why; nil when that is nothing.
  public var notes: String? {
    var lines = skipped.prefix(4).map { "Not taken: “\($0.line)”. \(Self.words($0.why))" }
    if skipped.count > 4 { lines.append("And \(skipped.count - 4) more.") }
    return lines.isEmpty ? nil : lines.joined(separator: "\n")
  }

  private static func words(_ why: Reason) -> String {
    switch why {
    case .unknown: return "This app does not know this form, so it does not download it."
    case .contradicts: return "Its label and its title or version do not agree."
    case .twice:
      return "macOS lists this label more than once, and one of its entries can't be right."
    case .test: return "It is a test version, and this app downloads releases only."
    case .older: return "It is older than the macOS on this Mac."
    case .otherMajor: return "It is another major version, and this app stays with the installed one."
    }
  }

  // MARK: Reading

  private struct Entry {
    var label: String?
    var detail: String?
    var line: String { [label, detail].compactMap { $0 }.joined(separator: " | ") }
  }

  /// The entries of `list`, and whatever else in it may be one: that has no label.
  private static func entries(_ list: String) -> [Entry] {
    var entries: [Entry] = []
    var isOpen = false
    for raw in list.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline) {
      let line = raw.trimmingCharacters(in: .whitespaces)
      if line.hasPrefix("* Label: ") {
        entries.append(Entry(label: String(line.dropFirst(9))))
        isOpen = true
      } else if line.isEmpty {
        isOpen = false
      } else if line.hasPrefix("*") {
        entries.append(Entry(detail: line))
        isOpen = false
      } else if isOpen, entries[entries.count - 1].detail == nil || !line.lowercased().contains("macos") {
        // What belongs to a label is below it, and names its macOS once.
        let detail = entries[entries.count - 1].detail
        entries[entries.count - 1].detail = detail.map { "\($0) \(line)" } ?? line
      } else if line.lowercased().contains("macos") {
        entries.append(Entry(detail: line))
      }
    }
    return entries
  }

  /// The fields of a line such as `Title: macOS 27.3.1, Version: 27.3.1, Size:
  /// 3023161KiB, Recommended: YES, Action: restart,`; nil when it has another
  /// form. A size that is there twice is none.
  private static func fields(_ line: String) -> [String: String]? {
    var fields: [String: String] = [:]
    var text = line
    while text.hasSuffix(",") || text.hasSuffix(" ") { text.removeLast() }
    for part in text.components(separatedBy: ", ") {
      guard let colon = part.range(of: ": ") else { return nil }
      let key = String(part[..<colon.lowerBound])
      let value = String(part[colon.upperBound...])
      if fields.updateValue(value, forKey: key) != nil {
        guard key == "Size" else { return nil }
        fields[key] = ""
      }
    }
    return fields
  }

  /// `line` for the page: without anything that is no text, and not too long.
  private static func shown(_ line: String) -> String {
    let text = String(
      String.UnicodeScalarView(
        line.unicodeScalars.filter { $0.value >= 32 && !(127..<160).contains($0.value) }))
    return text.count > 240 ? text.prefix(240) + "…" : text
  }
}

extension Confirmation {
  /// When nobody can tell from the builds whether `update` is newer.
  public static func unclear(
    _ update: OfferedUpdate, installed: String, version: String?
  ) -> Confirmation {
    Confirmation(
      title: "Is this the newer one?",
      text:
        "This Mac runs macOS \(version ?? "of an unknown version") (\(installed)). macOS offers \(update.name) (\(update.build)). From these builds, this app can't tell which one is newer. Go on only if you know that you want it.",
      action: "Go On")
  }
}
