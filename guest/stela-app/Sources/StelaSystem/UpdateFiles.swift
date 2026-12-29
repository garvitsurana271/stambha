// The files of a macOS update prepared on the Update volume, found and
// identified without opening them.
//
// Where they are, as MobileSoftwareUpdate's log and the volume had them in
// updates of a guest to 27.2.1, 27.3 and 27.3.1. Preparing an update fills
// `softwareupdate.<number>.<random>`; its `target/boot` gets the restore kernel
// signed for this Mac, and `target/boot/../usr/standalone/update/ramdisk` the
// ramdisk. An update that also brings firmware does the same in
// `SFR/softwareupdate.<the same number>.<random>`, and then that one's kernel
// and ramdisk start first. Restart (ApplyUpdate) copies the kernel that starts
// to `/kernelcache`, so before it there is none.
//
// An update without firmware gets an `SFR` directory too, with nothing to
// start: its `target/boot` is a link to a directory that is never made. What tells the two apart is the context
// macOS writes beside it only when firmware is needed: `SFR/Preflight.plist`,
// and later `SFR/Update.plist` in its place.
//
// The kernel and the ramdisk are there long before the prepare is over: macOS
// patches the system after it has signed them. The prepare's last step puts
// `Update.plist` at the top of the volume in the place of `Preflight.plist`.
// With firmware `SFR` has its own by then, so the one at the top is enough to
// look for.
import Foundation

/// One file, and what tells it from another at the same path.
public struct FileIdentity: Equatable, Sendable {
  public let path: String
  public let bytes: Int64
  public let modified: Date?
  public let inode: UInt64

  /// Nil unless `path` itself is a regular file (a link is not followed).
  public init?(path: String) {
    guard let attributes = try? FileManager.default.attributesOfItem(atPath: path),
      attributes[.type] as? FileAttributeType == .typeRegular,
      let bytes = (attributes[.size] as? NSNumber)?.int64Value, bytes >= 0
    else { return nil }
    self.path = path
    self.bytes = bytes
    modified = attributes[.modificationDate] as? Date
    inode = (attributes[.systemFileNumber] as? NSNumber)?.uint64Value ?? 0
  }
}

/// One directory an update is prepared in.
public struct PreparedUpdate: Equatable, Sendable {
  /// Its path on the Update volume.
  public let directory: String
  /// Whether it is the firmware's part of an update (`SFR/`).
  public let isFirmware: Bool
  /// When it was made.
  public let made: Date?
  /// The restore kernels in it; one when it is ready.
  public let kernels: [FileIdentity]
  public let ramdisk: FileIdentity?
  /// Whether Apple signed something to start from it.
  public let hasTicket: Bool
  /// Whether all of it that is looked at could be read, and lies in it.
  public let isReadable: Bool
  /// Whether nothing at all is in it to start from.
  public let isEmpty: Bool

  /// `softwareupdate.934.Rt5` has the number 934.
  public var number: Substring? {
    let parts = directory.split(separator: "/").last?.split(separator: ".") ?? []
    return parts.count == 3 ? parts[1] : nil
  }

  /// Whether what it starts with is there.
  public var isReady: Bool {
    kernels.count == 1 && ramdisk != nil && (hasTicket || !isFirmware)
  }
}

public struct UpdateFiles: Equatable, Sendable {
  public static let volume = "/System/Volumes/Update"
  static let brains =
    "MobileAsset/AssetsV2/com_apple_MobileAsset_MobileSoftwareUpdate_MacUpdateBrain"
  static let brainBinary =
    "AssetData/com.apple.MobileSoftwareUpdate.UpdateBrainService.xpc/Contents/MacOS/UpdateBrainLibrary.dylib"
  /// Beside the directory `target/boot` leads to: it may be a link.
  static let ramdiskImage = "usr/standalone/update/ramdisk/RestoreRamDisk_arm64eSURamDisk.img4"
  static let ticket = "apimg4ticket.der"
  /// Where macOS links `target/boot` to, and what it writes in `SFR` for an
  /// update that brings firmware.
  static let bootLink = "../preflight/target/boot/"
  static let contexts = ["Preflight.plist", "Update.plist"]

  /// Where the Update volume was looked at.
  public var root = volume
  /// Whether the Update volume could be listed at all.
  public var readable = false
  /// Whether there may be more prepared than `prepared` has: `SFR` cannot be
  /// listed, or a directory has a name macOS does not give one.
  public var hasUnread = false
  /// The directories an update is prepared in, the system's first.
  public var prepared: [PreparedUpdate] = []
  /// Which of `contexts` are there: any means that the update brings firmware.
  public var firmwareContexts: [String] = []
  /// Whether macOS wrote `Update.plist` for the prepared update, and has no
  /// `Preflight.plist`: it does that when the prepare is over.
  public var hasUpdateContext = false
  /// The kernel stela.efi would start an update with now, once Restart put it
  /// there.
  public var kernelcache: FileIdentity?
  /// The update engines macOS downloaded.
  public var updateBrains: [FileIdentity] = []

  public init() {}

  /// Whether nothing starts from `update`: it is the firmware's directory of an
  /// update that brings none.
  public func isUnused(_ update: PreparedUpdate) -> Bool {
    update.isFirmware && update.isEmpty && firmwareContexts.isEmpty
  }

  /// The directories an update can start from.
  public var starting: [PreparedUpdate] { prepared.filter { !isUnused($0) } }

  /// Why it is not clear what a Restart would start, nil when it is: one
  /// system directory and at most one of the same update's firmware.
  public var unclear: String? {
    let systems = prepared.filter { !$0.isFirmware }
    let firmware = prepared.filter(\.isFirmware)
    if hasUnread || !prepared.allSatisfy(\.isReadable) {
      return "a directory of the prepared update could not be read"
    }
    if systems.count > 1 { return "\(systems.count) updates are prepared, and it is not clear which one starts" }
    if firmware.count > 1 {
      return "\(firmware.count) firmware updates are prepared, and it is not clear which one starts"
    }
    guard let system = systems.first else {
      return firmware.isEmpty && firmwareContexts.isEmpty
        ? nil : "a firmware update is prepared without its macOS update"
    }
    if firmware.isEmpty, !firmwareContexts.isEmpty {
      return "the update brings firmware, and its files were not found"
    }
    if let firmware = firmware.first,
      firmware.number == nil || firmware.number != system.number
    {
      return "the prepared firmware update belongs to another macOS update"
    }
    if starting.contains(where: { $0.kernels.count > 1 }) {
      return "more than one kernel is prepared, and it is not clear which one starts"
    }
    if let kernelcache {
      guard let staged = kernelcache.modified, let made = system.made, staged >= made else {
        return "a kernel is staged that is older than the prepared update"
      }
    }
    return nil
  }

  /// Whether everything a Restart starts is there. Firmware without its context
  /// is still being prepared.
  public var isReady: Bool {
    unclear == nil && !starting.isEmpty
      && starting.allSatisfy { $0.isReady && !($0.isFirmware && firmwareContexts.isEmpty) }
  }

  /// Whether macOS has finished preparing the update. False also when that
  /// cannot be told.
  public var isPrepareFinished: Bool { isReady && hasUpdateContext }

  /// Whether what an update starts with is there and macOS still works on it.
  public var isStillPreparing: Bool { isReady && !hasUpdateContext }

  /// Whether a volume is mounted at `path`: it is on another one than the
  /// directory it is in.
  static func isMounted(_ path: String) -> Bool {
    func device(_ path: String) -> NSNumber? {
      (try? FileManager.default.attributesOfItem(atPath: path))?[.systemNumber] as? NSNumber
    }
    guard let own = device(path), let around = device((path as NSString).deletingLastPathComponent)
    else { return false }
    return own != around
  }

  /// Looks at the Update volume at `root` as it is now. The real one has to be
  /// mounted: its empty mount point says nothing.
  public static func look(root: String = volume) -> UpdateFiles {
    var files = UpdateFiles()
    files.root = root
    let manager = FileManager.default
    guard root != volume || isMounted(root),
      let names = try? manager.contentsOfDirectory(atPath: root)
    else { return files }
    files.readable = true
    func updates(_ names: [String]) -> [String] {
      let updates = names.filter { $0.hasPrefix("softwareupdate.") }.sorted()
      if !updates.allSatisfy(isPlain) { files.hasUnread = true }
      return updates.filter(isPlain)
    }
    files.prepared = updates(names).map { prepared(root, $0, isFirmware: false) }
    // Listed separately: `SFR` is there only while an update is prepared.
    if names.contains("SFR") {
      if let firmware = try? manager.contentsOfDirectory(atPath: "\(root)/SFR") {
        files.prepared += updates(firmware).map { prepared(root, "SFR/\($0)", isFirmware: true) }
        files.firmwareContexts = contexts.filter(firmware.contains)
      } else {
        files.hasUnread = true
      }
    }
    files.kernelcache = FileIdentity(path: "\(root)/kernelcache")
    // One that is older than the directory belongs to an update before it.
    if !names.contains(contexts[0]), let system = files.prepared.first(where: { !$0.isFirmware }),
      let made = system.made, let written = FileIdentity(path: "\(root)/\(contexts[1])")?.modified
    {
      files.hasUpdateContext = written >= made
    }
    let assets = (try? manager.contentsOfDirectory(atPath: "\(root)/\(brains)")) ?? []
    files.updateBrains = assets.filter { $0.hasSuffix(".asset") && isPlain($0) }.sorted()
      .compactMap { FileIdentity(path: "\(root)/\(brains)/\($0)/\(brainBinary)") }
    return files
  }

  private static func prepared(
    _ root: String, _ directory: String, isFirmware: Bool
  ) -> PreparedUpdate {
    let manager = FileManager.default
    let whole = "\(root)/\(directory)"
    let attributes = try? manager.attributesOfItem(atPath: whole)
    let home = physical(whole)
    /// Where `path` really is, if that is in this directory.
    func inside(_ path: String) -> String? {
      guard let home, let real = physical(path), real.hasPrefix(home + "/") else { return nil }
      return real
    }
    /// What `path` holds: nothing when it is not there, nil when that cannot
    /// be told. A link that leads nowhere is there.
    func list(_ path: String, in parent: [String]?) -> [String]? {
      guard let parent else { return nil }
      guard parent.contains((path as NSString).lastPathComponent) else { return [] }
      return inside(path).flatMap { try? manager.contentsOfDirectory(atPath: $0) }
    }
    let target = list("\(whole)/target", in: try? manager.contentsOfDirectory(atPath: whole))
    let names = list("\(whole)/target/boot", in: target)
    let signed = list("\(whole)/target/boot/amai", in: names)
    let boot = inside("\(whole)/target/boot")
    /// Whether `target/boot` is the link macOS makes before anything is there,
    /// and nothing is there.
    func isUnfilled() -> Bool {
      guard let home, target == ["boot"], link("\(whole)/target/boot") == bootLink,
        physical("\(whole)/target") == home + "/target",
        physical("\(whole)/preflight") == home + "/preflight",
        let preflight = try? manager.contentsOfDirectory(atPath: "\(home)/preflight")
      else { return false }
      return !preflight.contains("target")
        || (physical("\(home)/preflight/target") == home + "/preflight/target"
          && (try? manager.contentsOfDirectory(atPath: "\(home)/preflight/target")) == [])
    }
    let isUnfilled = isUnfilled()
    let kernels = (names ?? []).filter {
      $0.hasPrefix("RestoreKernelCache_kernelcache.release") && $0.hasSuffix(".img4") && isPlain($0)
    }.sorted()
    return PreparedUpdate(
      directory: directory, isFirmware: isFirmware,
      made: attributes?[.creationDate] as? Date ?? attributes?[.modificationDate] as? Date,
      kernels: boot.map { boot in kernels.compactMap { FileIdentity(path: "\(boot)/\($0)") } } ?? [],
      ramdisk: boot.flatMap { inside("\($0)/../\(ramdiskImage)") }.flatMap { FileIdentity(path: $0) },
      hasTicket: signed?.contains(ticket) ?? false,
      isReadable: signed != nil || isUnfilled,
      isEmpty: isUnfilled || target == [] || (target == ["boot"] && names == []))
  }

  /// What the link at `path` says, as it is written there; nil when it is none.
  static func link(_ path: String) -> String? {
    var bytes = [CChar](repeating: 0, count: 1025)
    let count = readlink(path, &bytes, bytes.count - 1)
    // One that fills the buffer may be cut.
    guard count > 0, count < bytes.count - 1 else { return nil }
    return String(validatingCString: bytes)
  }

  /// `path` without links and `..`, as the system resolves it; nil when it
  /// leads nowhere.
  static func physical(_ path: String) -> String? {
    guard let real = realpath(path, nil) else { return nil }
    defer { free(real) }
    return String(validatingCString: real)
  }

  /// A file name of letters, digits, `.`, `_` and `-` only.
  static func isPlain(_ name: String) -> Bool {
    !name.isEmpty
      && name.utf8.allSatisfy {
        (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 0x2e
          || $0 == 0x5f || $0 == 0x2d
      }
  }
}
