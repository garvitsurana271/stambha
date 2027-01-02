import Foundation
import XCTest

@testable import StelaSystem

/// The Update volume as macOS leaves it while it prepares an update.
final class UpdateFilesTests: XCTestCase {
  /// A directory laid out as the Update volume is, removed after `body`.
  static func withVolume(_ body: (String) throws -> Void) throws {
    let root = NSTemporaryDirectory() + "stela-update-" + UUID().uuidString
    try FileManager.default.createDirectory(atPath: root, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(atPath: root) }
    // macOS's temporary directory lies behind the link /var.
    try body(XCTUnwrap(UpdateFiles.physical(root)))
  }

  static func write(_ path: String, _ text: String = "x") throws {
    let url = URL(fileURLWithPath: path)
    try FileManager.default.createDirectory(
      at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    try Data(text.utf8).write(to: url)
  }

  static let kernel = "RestoreKernelCache_kernelcache.release.img4"

  /// What macOS prepares in `directory` before Restart, as the update logs
  /// have it. With `linked`, `target/boot` leads to the preflight's.
  static func prepare(_ directory: String, linked: Bool = false) throws {
    let target = linked ? "\(directory)/preflight/target" : "\(directory)/target"
    try Self.write("\(target)/boot/\(Self.kernel)")
    try Self.write("\(target)/boot/KernelCache_kernelcache.release.img4")
    try Self.write("\(target)/boot/amai/apimg4ticket.der")
    try Self.write("\(target)/\(UpdateFiles.ramdiskImage)")
    guard linked else { return }
    try FileManager.default.createDirectory(
      atPath: "\(directory)/target", withIntermediateDirectories: true)
    try FileManager.default.createSymbolicLink(
      atPath: "\(directory)/target/boot", withDestinationPath: "../preflight/target/boot/")
  }

  static func prepared(_ root: String) throws -> UpdateFiles {
    try Self.prepare("\(root)/softwareupdate.1413.OxxggH")
    try Self.write("\(root)/\(UpdateFiles.brains)/a1.asset/\(UpdateFiles.brainBinary)")
    try Self.write("\(root)/Update.plist")
    return UpdateFiles.look(root: root)
  }

  /// The firmware's directory of an update that brings none, as an update's log
  /// has macOS write it: manifests, and a link to nothing.
  private func withoutFirmware(_ directory: String) throws {
    for file in ["BuildManifest.plist", "RestoreVersion.plist", "usr/standalone/bootcaches.plist"] {
      try Self.write("\(directory)/preflight/source/boot/\(file)")
    }
    try FileManager.default.createDirectory(
      atPath: "\(directory)/target", withIntermediateDirectories: true)
    try FileManager.default.createSymbolicLink(
      atPath: "\(directory)/target/boot", withDestinationPath: "../preflight/target/boot/")
  }

  /// Before Restart there is no `/kernelcache`: the kernel is in the prepared
  /// directory, and an update with firmware starts another one.
  func testEveryDirectoryAnUpdateCanStartFromIsFound() throws {
    try Self.withVolume { root in
      var files = try Self.prepared(root)
      XCTAssertNil(files.kernelcache)
      XCTAssertTrue(files.isReady)
      XCTAssertEqual(files.prepared.count, 1)
      XCTAssertEqual(files.prepared[0].kernels.map { ($0.path as NSString).lastPathComponent }, [Self.kernel])
      XCTAssertEqual(files.prepared[0].number, "1413")

      let firmware = "\(root)/SFR/softwareupdate.1413.1cMGLK"
      try withoutFirmware(firmware)
      files = UpdateFiles.look(root: root)
      XCTAssertEqual(files.prepared.map(files.isUnused), [false, true])
      XCTAssertEqual(files.starting.count, 1)
      XCTAssertNil(files.unclear)
      XCTAssertTrue(files.isReady)

      // Needed, so the same directory is one that is not filled yet.
      func isPreparing(_ line: UInt = #line) {
        files = UpdateFiles.look(root: root)
        XCTAssertEqual(files.starting.count, 2, line: line)
        XCTAssertFalse(files.isReady, line: line)
        XCTAssertNil(files.unclear, line: line)
      }
      try Self.write("\(root)/SFR/Preflight.plist")
      isPreparing()
      // Signed, but not there yet; then there.
      try Self.write("\(firmware)/preflight/target/boot/amai/apimg4ticket.der")
      isPreparing()
      try Self.write("\(firmware)/preflight/target/boot/\(Self.kernel)")
      isPreparing()
      try Self.write("\(firmware)/preflight/target/\(UpdateFiles.ramdiskImage)")
      files = UpdateFiles.look(root: root)
      XCTAssertTrue(files.isReady)
      // Later the other context takes its place; without one it is not ready.
      let before = files
      try FileManager.default.removeItem(atPath: "\(root)/SFR/Preflight.plist")
      isPreparing()
      try Self.write("\(root)/SFR/Update.plist")
      files = UpdateFiles.look(root: root)
      XCTAssertTrue(files.isReady)
      XCTAssertNotEqual(files, before)
      // The paths are the real ones, without a link.
      XCTAssertTrue(files.prepared[1].ramdisk!.path.contains("/preflight/target/usr/"))
    }
  }

  /// Only exactly that directory says "no firmware". Anything else in it, or a
  /// context beside it, is firmware that is not all there.
  func testNoFirmwareIsOnlyWhatMacOSLeavesForNone() throws {
    let manager = FileManager.default
    func look(_ change: (String, String) throws -> Void) throws -> UpdateFiles {
      var files = UpdateFiles()
      try Self.withVolume { root in
        _ = try Self.prepared(root)
        let firmware = "\(root)/SFR/softwareupdate.1413.1cMGLK"
        try withoutFirmware(firmware)
        try change(root, firmware)
        files = UpdateFiles.look(root: root)
      }
      return files
    }
    func relink(_ firmware: String, _ to: String) throws {
      try manager.removeItem(atPath: "\(firmware)/target/boot")
      try manager.createSymbolicLink(atPath: "\(firmware)/target/boot", withDestinationPath: to)
    }
    let none = try look { _, _ in }
    XCTAssertTrue(none.isReady)
    let made = try look {
      try manager.createDirectory(
        atPath: $1 + "/preflight/target", withIntermediateDirectories: true)
    }
    XCTAssertTrue(made.isReady)
    let changes: [(String, (String, String) throws -> Void)] = [
      ("Preflight.plist", { root, _ in try Self.write(root + "/SFR/Preflight.plist") }),
      ("Update.plist", { root, _ in try Self.write(root + "/SFR/Update.plist") }),
      (
        "a context that is a link",
        { root, _ in
          try manager.createSymbolicLink(
            atPath: root + "/SFR/Update.plist", withDestinationPath: "nowhere")
        }
      ),
      (
        "a context alone",
        { root, firmware in
          try manager.removeItem(atPath: firmware)
          try Self.write(root + "/SFR/Preflight.plist")
        }
      ),
      ("an image", { _, at in try Self.write(at + "/preflight/target/boot/iBEC.img4") }),
      ("a manifest", { _, at in try Self.write(at + "/preflight/target/boot/BuildManifest.plist") }),
      ("a kernel", { _, at in try Self.write(at + "/preflight/target/boot/" + Self.kernel) }),
      ("a ticket", { _, at in try Self.write(at + "/preflight/target/boot/amai/apimg4ticket.der") }),
      ("a ramdisk", { _, at in try Self.write(at + "/preflight/target/" + UpdateFiles.ramdiskImage) }),
      (
        "a ramdisk beside the link",
        { _, at in try Self.write(at + "/target/" + UpdateFiles.ramdiskImage) }
      ),
      ("another link", { _, at in try relink(at, "../preflight/target/boot") }),
      ("a link away", { _, at in try relink(at, "/nonexistent/preflight/target/boot/") }),
      ("no preflight", { _, at in try manager.removeItem(atPath: at + "/preflight") }),
      (
        "a preflight elsewhere",
        { root, at in
          try manager.moveItem(atPath: at + "/preflight", toPath: root + "/elsewhere")
          try manager.createSymbolicLink(
            atPath: at + "/preflight", withDestinationPath: root + "/elsewhere")
        }
      ),
    ]
    for (what, change) in changes {
      let files = try look(change)
      XCTAssertFalse(files.isReady, what)
    }
    // The system's own directory is never "none".
    try Self.withVolume { root in
      try withoutFirmware("\(root)/softwareupdate.1.a")
      let files = UpdateFiles.look(root: root)
      XCTAssertEqual(files.starting.count, 1)
      XCTAssertFalse(files.isReady)
    }
  }

  func testAnEmptyMountPointIsNotTheUpdateVolume() {
    XCTAssertFalse(UpdateFiles.isMounted("/nonexistent"))
    XCTAssertFalse(UpdateFiles.isMounted("/usr/bin"))
    XCTAssertTrue(UpdateFiles.isMounted("/dev"))
  }

  func testWhereItIsUnclearWhatStartsNothingIsReady() throws {
    let system = "softwareupdate.1413.OxxggH"
    for (what, words) in [
      ("softwareupdate.1500.a", "2 updates"), ("SFR/softwareupdate.1412.a", "another macOS update"),
      ("SFR/softwareupdate.a", "another macOS update"), ("softwareupdate.15 .a", "could not be read"),
      ("SFR/softwareupdate.1.a'b", "could not be read"),
    ] {
      try Self.withVolume { root in
        _ = try Self.prepared(root)
        try Self.prepare("\(root)/\(what)")
        let files = UpdateFiles.look(root: root)
        XCTAssertFalse(files.isReady, what)
        XCTAssertTrue(files.unclear?.contains(words) ?? false, "\(what): \(files.unclear ?? "")")
        var facts = UpdatePlanTests.facts()
        facts.files = files
        XCTAssertEqual(UpdatePlan(facts)[.prepare]?.state, .attention, what)
      }
    }
    try Self.withVolume { root in
      try Self.prepare("\(root)/SFR/softwareupdate.1.a")
      XCTAssertTrue(UpdateFiles.look(root: root).unclear!.contains("without its macOS"))
      try Self.prepare("\(root)/softwareupdate.1.b", linked: true)
      XCTAssertFalse(UpdateFiles.look(root: root).isReady)
      try Self.write("\(root)/SFR/Preflight.plist")
      XCTAssertTrue(UpdateFiles.look(root: root).isReady)
      try Self.prepare("\(root)/SFR/softwareupdate.1.c")
      XCTAssertTrue(UpdateFiles.look(root: root).unclear!.contains("2 firmware"))
    }
    try Self.withVolume { root in
      _ = try Self.prepared(root)
      try Self.write("\(root)/\(system)/target/boot/RestoreKernelCache_kernelcache.release.mac16j.img4")
      XCTAssertTrue(UpdateFiles.look(root: root).unclear!.contains("more than one kernel"))
    }
    // A file where the directory of firmware updates is.
    try Self.withVolume { root in
      _ = try Self.prepared(root)
      try Self.write("\(root)/SFR")
      XCTAssertFalse(UpdateFiles.look(root: root).isReady)
    }
    // Links out of the prepared directory are not followed, nor taken for
    // "no firmware".
    for link in ["target/boot", "target"] {
      try Self.withVolume { root in
        _ = try Self.prepared(root)
        let firmware = "\(root)/SFR/softwareupdate.1413.a"
        try Self.prepare("\(root)/elsewhere")
        try Self.write("\(firmware)/preflight/x")
        if link == "target/boot" { try Self.write("\(firmware)/target/x") }
        try FileManager.default.createSymbolicLink(
          atPath: "\(firmware)/\(link)", withDestinationPath: "\(root)/elsewhere/\(link)")
        let files = UpdateFiles.look(root: root)
        XCTAssertNil(files.prepared[1].ramdisk)
        XCTAssertFalse(files.isUnused(files.prepared[1]))
        XCTAssertFalse(files.isReady)
      }
    }
  }

  func testASystemVersionFileNamesItsBuild() throws {
    func plist(_ values: [String: Any]) throws -> Data {
      try PropertyListSerialization.data(fromPropertyList: values, format: .xml, options: 0)
    }
    XCTAssertEqual(
      AppleBuild.named(inSystemVersion: try plist(["ProductBuildVersion": "26C62"])), "26C62")
    for odd in [
      try plist(["ProductBuildVersion": "26C62\nx"]), try plist(["ProductBuildVersion": 26]),
      try plist([:]), Data("not a plist".utf8), Data(),
    ] {
      XCTAssertNil(AppleBuild.named(inSystemVersion: odd))
    }
    for (text, version) in [
      ("27.3.1", "27.3.1"), ("27", "27"), ("27.", nil), ("", nil), ("27.3 beta", nil),
      ("27.3\n", nil), ("1.2.3.4.5.6.7.8.9", nil),
    ] {
      XCTAssertEqual(
        AppleBuild.version(inSystemVersion: try plist(["ProductVersion": text])), version, text)
    }
    XCTAssertNil(AppleBuild.version(inSystemVersion: try plist(["ProductVersion": 27])))
    XCTAssertNil(AppleBuild.version(inSystemVersion: Data()))
    XCTAssertNil(AppleBuild.named(inSystemVersion: "/nonexistent/SystemVersion.plist"))
  }

  func testBuildsAreOrderedAsAppleNumbersThem() {
    let order = ["26A434", "26B123", "26B131", "26C62", "26C62a", "26D10", "27A1"]
    let builds = order.compactMap { AppleBuild($0) }
    XCTAssertEqual(builds.count, order.count)
    XCTAssertEqual(builds.sorted(), builds)
    XCTAssertTrue(builds[0].sameMajor(as: builds[5]))
    XCTAssertFalse(builds[0].sameMajor(as: builds[6]))
    for odd in ["", "26", "C62", "26c62", "26C", "26C62A", "26C62-1", "99999999999999999999C1"] {
      XCTAssertNil(AppleBuild(odd), odd)
    }
  }
}
