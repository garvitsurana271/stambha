import Foundation
import XCTest

@testable import StelaSystem

/// What Stambha.app takes from `softwareupdate --list`. The builds and labels
/// here are made up, in the forms of earlier macOS versions.
final class UpdateListingTests: XCTestCase {
  private static func entry(
    _ label: String, _ title: String? = nil, version: String = "27.9", size: String = "4096000KiB"
  ) -> String {
    let title = title ?? String(label[..<label.lastIndex(of: "-")!])
    return "* Label: \(label)\n\tTitle: \(title), Version: \(version), Size: \(size), Recommended: YES, Action: restart, \n"
  }
  private static let head =
    "Software Update Tool\n\nFinding available software\nSoftware Update found the following new or updated software:\n"
  private static let beta = entry("macOS 27.9 Beta 2-26E5214h")
  private static let release = entry("macOS 27.3.2-26D61", version: "27.3.2")

  private func listing(
    _ list: String, on installed: String = "26C91", _ version: String? = "27.3.1"
  ) throws -> UpdateListing {
    try XCTUnwrap(UpdateListing(Self.head + list, installed: installed, version: version))
  }

  func testTheNewestReleaseIsTakenWithItsSize() throws {
    let found = try listing(Self.release + Self.entry("macOS Fjord 27.9-26E220"))
    XCTAssertEqual(found.update?.label, "macOS Fjord 27.9-26E220")
    XCTAssertEqual(found.update?.name, "macOS 27.9")
    XCTAssertEqual(found.update?.size, 4000)
    XCTAssertFalse(found.isUnclear)
    XCTAssertNil(found.notes)
  }

  func testBetasAndCandidatesOfANameOrABuildAreNamedButNotTaken() throws {
    for label in [
      "macOS 27.9 Beta-26E5214h", "macOS Big Sur 27.9 beta 12-26E5214h",
      "macOS 27.9 Public Beta 3-26E5214h", "macOS 27.9 Developer Beta 3-26E5214h",
      "macOS 27.9 RC 2-26E214", "macOS Fjord 27.9 Release Candidate-26E214",
      // Nothing but its build says it.
      "macOS 27.9-26E5214h",
    ] {
      let alone = try listing(Self.entry(label))
      XCTAssertNil(alone.update, label)
      XCTAssertEqual(alone.skipped.map(\.why), [.test], label)
      XCTAssertTrue(alone.nothing.contains(label), alone.nothing)
      XCTAssertTrue(alone.nothing.contains("downloads releases only"))
      XCTAssertEqual(try listing(Self.release + Self.entry(label)).update?.build, "26D61")
    }
  }

  func testWhatIsNotKnownIsShownAsMacOSWroteIt() throws {
    let forms: [(String, UpdateListing.Reason)] = [
      (Self.entry("macOS 27.9 Seed 2-26E5214h"), .unknown),
      (Self.entry("macOS Background Security Improvement 27.3.1 (a)-26C91x"), .unknown),
      (Self.entry("MSU_UPDATE_26E220_patch_27.9", "macOS 27.9"), .unknown),
      (Self.entry("Something-26E220", "Something"), .unknown),
      (Self.entry("macOS 27.9-26E220", version: "27.9 x"), .unknown),
      ("* Label: macOS 27.9-26E220\n\tTitle: macOS 27.9, Title: macOS 27.8, Version: 27.9\n", .unknown),
      ("- Label: macOS 27.9-26E220\n", .unknown),
      (Self.entry("macOS 27.9-26E220", "macOS 27.5"), .contradicts),
      (Self.entry("macOS 27.9-26E220", version: "27.5"), .contradicts),
    ]
    for (list, why) in forms {
      let found = try listing(list)
      XCTAssertNil(found.update, list)
      XCTAssertEqual(found.skipped.map(\.why), [why], list)
      XCTAssertFalse(found.nothing.contains("no newer update"), list)
      XCTAssertEqual(try listing(Self.release + list).update?.version, "27.3.2")
    }
    // Nothing that is no text, and not all of something endless.
    let long = try listing("* Label: macOS \u{1b}[31m" + String(repeating: "x", count: 5000) + "\n")
    XCTAssertFalse(long.nothing.contains("\u{1b}"))
    XCTAssertLessThan(long.nothing.count, 500)
    let many = try listing((1...9).map { Self.entry("macOS 27.9 Seed \($0)-26E5214h") }.joined())
    XCTAssertTrue(many.nothing.contains("And 5 more."))
    // Other software is no macOS.
    let other = try listing(
      "* Label: Safari27.9-26C91\n\tTitle: Safari, Version: 27.9, Size: 5KiB, Recommended: YES, \n")
    XCTAssertEqual(other.nothing, "macOS offers no newer update of this macOS version now.")
  }

  func testTheOrderGoesByTheVersionAndThenByTheBuild() {
    func order(_ version: String, _ build: String, on installed: String, _ running: String?) -> AppleBuild.Order {
      AppleBuild(build)!.order(version: version, installed: AppleBuild(installed)!, installedVersion: running)
    }
    XCTAssertEqual(order("27.9", "26E220", on: "26C91", "27.3.1"), .newer)
    // A beta's build is higher than its release's.
    XCTAssertEqual(order("27.9", "26E220", on: "26E5214h", "27.9"), .newer)
    XCTAssertEqual(order("27.9", "26E180", on: "26E5214h", "27.9"), .unclear)
    XCTAssertEqual(order("27.9", "26E220", on: "26E220", "27.9"), .same)
    // Older by its version is older, whatever the build says.
    XCTAssertEqual(order("27.3.2", "26E5300a", on: "26E220", "27.9"), .older)
    // Newer by its version and older by its build is not simply newer.
    XCTAssertEqual(order("27.10", "26D99", on: "26E5214h", "27.9"), .unclear)
    XCTAssertEqual(order("28.0", "27A200", on: "26E220", "27.9"), .otherMajor)
    XCTAssertEqual(order("27.10", "26J20", on: "26I50", "27.9"), .newer)
    // Without a version, only two releases can be compared.
    XCTAssertEqual(order("27.9", "26E220", on: "26C91", nil), .newer)
    XCTAssertEqual(order("27.9", "26E220", on: "26E5214h", nil), .unclear)
  }

  func testNothingOlderIsEverOfferedAndADoubtIsAsked() throws {
    let older = try listing(Self.release, on: "26E5214h", "27.9")
    XCTAssertNil(older.update)
    XCTAssertTrue(older.nothing.contains("older than the macOS on this Mac"))
    let odd = try listing(Self.entry("macOS 27.9-26E180"), on: "26E5214h", "27.9")
    XCTAssertTrue(odd.isUnclear)
    let question = Confirmation.unclear(try XCTUnwrap(odd.update), installed: "26E5214h", version: "27.9")
    for part in ["26E180", "26E5214h", "can't tell which one is newer"] {
      XCTAssertTrue(question.text.contains(part))
    }
    // A sure one goes first.
    let two = try listing(
      Self.entry("macOS 27.10-26D99", version: "27.10") + Self.entry("macOS 27.9-26E220"), on: "26E5214h", "27.9")
    XCTAssertEqual(two.update?.version, "27.9")
    XCTAssertFalse(two.isUnclear)
    let major = try listing(Self.entry("macOS 28.0-27A200", version: "28.0"))
    XCTAssertEqual(major.skipped.map(\.why), [.otherMajor])
    let same = try listing(Self.release, on: "26D61", "27.3.2")
    XCTAssertNil(same.update)
    XCTAssertEqual(same.skipped, [])
    for installed in [nil, "x"] {
      XCTAssertNil(UpdateListing(Self.release, installed: installed, version: "27.9"))
    }
  }

  func testOneMacOSIsOfferedOnceAndNotWithAWrongEntry() throws {
    let plain = Self.entry("macOS 27.9-26E220")
    let twice = try listing(plain + Self.entry("macOS 27.9 RC-26E220"))
    XCTAssertEqual(twice.update?.label, "macOS 27.9-26E220")
    XCTAssertEqual(twice.skipped, [])
    // Two sizes for one macOS are none.
    XCTAssertNil(try listing(plain + Self.entry("macOS Fjord 27.9-26E220", size: "5KiB")).update?.size)
    let wrong = try listing(plain + Self.entry("macOS 27.9-26E220", version: "27.5") + Self.release)
    XCTAssertEqual(wrong.update?.version, "27.3.2")
    XCTAssertEqual(wrong.skipped.map(\.why), [.contradicts, .twice])
  }
}
