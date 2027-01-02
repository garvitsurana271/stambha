// Read-only checks before a macOS update, from facts a privileged probe prints
// (`AdministratorScript.probe`). An update patches the paired recoveryOS's
// BaseSystem in place, and fails with MobileSoftwareUpdate's error 1138 where an
// earlier one left a newer image staged beside it: macOS leaves that to the
// start after an update, and Stambha does not put it in place.
import Foundation

public enum PreflightStatus: String, Codable, Equatable, Sendable {
  case pass, info, warning, failure
}

public struct PreflightCheck: Codable, Equatable, Sendable {
  public let status: PreflightStatus
  public let title: String
  public let detail: String
}

/// What the probe found, as `key=value` lines.
public struct PreflightFacts: Equatable, Sendable {
  public private(set) var values: [String: String] = [:]

  /// Parses the probe's output: one `key=value` per line; other lines are
  /// ignored, a repeated key keeps its last value.
  public init(probeOutput: String) {
    for line in probeOutput.split(whereSeparator: \.isNewline) {
      guard let equals = line.firstIndex(of: "=") else { continue }
      let key = line[..<equals].trimmingCharacters(in: .whitespaces)
      guard !key.isEmpty, key.allSatisfy({ $0.isLetter || $0.isNumber || $0 == "." || $0 == "-" })
      else { continue }
      values[key] = String(line[line.index(after: equals)...])
    }
  }

  public subscript(_ key: String) -> String? { values[key].flatMap { $0.isEmpty ? nil : $0 } }
  func flag(_ key: String) -> Bool { values[key] == "1" }
  func number(_ key: String) -> Int64? { self[key].flatMap { Int64($0) } }
}

public struct Preflight: Equatable, Sendable {
  public private(set) var checks: [PreflightCheck] = []

  public var failures: Int { checks.filter { $0.status == .failure }.count }
  public var warnings: Int { checks.filter { $0.status == .warning }.count }

  public init(facts: PreflightFacts) {
    if let version = facts["os.version"] {
      add(.info, "macOS", "\(version) (\(facts["os.build"] ?? "unknown build"))")
    }
    if facts.flag("recovery.mounted") {
      addRecovery(facts)
    } else {
      add(.failure, "Paired recoveryOS", "The Recovery volume could not be read.")
    }
    addOwner(facts)
    if facts["nvram.boot-command"]?.contains("upgrade") == true {
      add(.failure, "Pending update", "The next start enters an update (boot-command=upgrade).")
    }
    if let result = facts["nvram.ota-result"], result.hasPrefix("failed") {
      let step = facts["nvram.ota-failure-reason"].map { " at “\($0)”" } ?? ""
      add(.warning, "Last update", "NVRAM still says that an update did not start: it stopped\(step).")
    }
    if !facts.flag("update.volume") {
      add(.failure, "Prepared update", "The Update volume is not mounted, so this can't be told.")
    } else if facts.flag("update.prepared") {
      add(.info, "Prepared update", "An update is prepared on the Update volume.")
    } else {
      add(.pass, "Prepared update", "No update is prepared yet.")
    }
    if let free = facts.number("space.free.gb") {
      free >= Self.room
        ? add(.pass, "Free space", "\(free) GB free.")
        : add(.failure, "Free space", "Only \(free) GB free; an update needs \(Self.room) GB.")
    } else {
      add(.warning, "Free space", "The free space could not be read.")
    }
  }

  /// The free space an update starts with, in GB.
  static let room: Int64 = 40

  private mutating func add(_ status: PreflightStatus, _ title: String, _ detail: String) {
    checks.append(PreflightCheck(status: status, title: title, detail: detail))
  }

  /// macOS takes an update only with the password of one of the volume's owners.
  /// Its tool says so only after the logout.
  private mutating func addOwner(_ facts: PreflightFacts) {
    let title = "Owner"
    switch facts["owner"] {
    case "yes"?: add(.pass, title, "The user at the screen is an owner of this macOS.")
    case "no"?:
      add(
        .failure, title,
        "The user at the screen is no owner of this macOS, which takes an update only with an owner's password. Log in as one, such as the user who set this Mac up.")
    default:
      add(
        .warning, title,
        "macOS does not say whether the user at the screen is an owner of this macOS. If not, it refuses the password after the logout, and downloads nothing.")
    }
  }

  private mutating func addRecovery(_ facts: PreflightFacts) {
    let title = "Recovery BaseSystem"
    if let size = facts.number("recovery.shared.size"), size > 0 {
      switch (facts.flag("recovery.shared.udif"), facts["recovery.shared.intact"]) {
      case (false, _): add(.failure, title, "The image has no disk image trailer.")
      case (_, "yes"?): add(.pass, title, "The image is a whole disk image (\(size) bytes).")
      case (_, "no"?):
        add(.failure, title, "The image is damaged: its contents don't match its checksum.")
      default: add(.warning, title, "The image's contents could not be checked.")
      }
    } else {
      add(.failure, title, "arm64eBaseSystem.dmg is missing or empty.")
    }

    let link = facts["recovery.link"]
    // There is one when the line is there, also when its size could not be read.
    if facts.values["recovery.staged.size"] != nil {
      let staged = facts.number("recovery.staged.size").map { "\($0) bytes" } ?? "unknown size"
      link == "shared"
        ? add(
          .info, "Staged BaseSystem",
          "An image of \(staged) lies beside the one the installed macOS uses. An update does not use it.")
        : add(
          .failure, "Staged BaseSystem",
          "An earlier update staged an image of \(staged) that was never put in place. The next update would fail (error 1138), and Stambha can't repair that yet."
        )
    } else {
      add(.pass, "Staged BaseSystem", "No earlier update left one behind.")
    }

    switch link {
    case "shared"?:
      add(.pass, "Boot directory", "The installed macOS uses the image that an update patches.")
    case let link? where link.hasPrefix("other:"):
      add(
        .failure, "Boot directory",
        "The installed macOS uses \(link.dropFirst(6)), and an update patches another image.")
    case "broken"?:
      add(.failure, "Boot directory", "The installed macOS's link to its image leads nowhere.")
    case "nodir"?:
      add(.failure, "Boot directory", "Recovery has no boot directory for the installed macOS.")
    default:
      add(.warning, "Boot directory", "The installed macOS's boot directory could not be told.")
    }
  }
}
