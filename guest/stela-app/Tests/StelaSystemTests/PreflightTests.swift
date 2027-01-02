import Foundation
import XCTest

@testable import StelaSystem

final class PreflightTests: XCTestCase {
  static let clean = [
    "os.version": "27.3", "os.build": "26C62", "recovery.mounted": "1",
    "recovery.shared.size": "1809000000", "recovery.shared.udif": "1",
    "recovery.shared.intact": "yes", "recovery.link": "shared", "update.volume": "1",
    "space.free.gb": "80", "owner": "yes",
  ]

  /// The preflight of a Mac that is ready, with `changes`.
  static func preflight(_ changes: [String: String] = [:]) -> Preflight {
    let lines = clean.merging(changes) { $1 }.map { "\($0)=\($1)" }
    return Preflight(facts: PreflightFacts(probeOutput: lines.joined(separator: "\n")))
  }

  func testAMacThatIsReadyPasses() {
    XCTAssertEqual(Self.preflight().failures, 0)
    XCTAssertEqual(Self.preflight().warnings, 0)
  }

  func testEachFactThatStopsAnUpdateIsNamed() {
    let cases: [([String: String], PreflightStatus, String)] = [
      (["recovery.mounted": "0"], .failure, "could not be read"),
      (["recovery.shared.size": ""], .failure, "missing or empty"),
      (["recovery.shared.udif": "0"], .failure, "no disk image trailer"),
      (["recovery.shared.intact": "no"], .failure, "damaged"),
      (["recovery.shared.intact": "unknown"], .warning, "could not be checked"),
      (["recovery.staged.size": "5", "recovery.link": "other:x.dmg"], .failure, "error 1138"),
      (["recovery.link": "other:x.dmg"], .failure, "uses x.dmg"),
      (["recovery.link": "broken"], .failure, "leads nowhere"),
      (["recovery.link": "nodir"], .failure, "no boot directory"),
      (["recovery.link": ""], .warning, "could not be told"),
      (["recovery.staged.size": "", "recovery.link": "other:x.dmg"], .failure, "unknown size"),
      (["recovery.staged.size": ""], .info, "unknown size"),
      (["owner": "no"], .failure, "no owner of this macOS"),
      (["owner": "unknown"], .warning, "does not say whether the user"),
      (["owner": ""], .warning, "does not say whether the user"),
      (["nvram.boot-command": "upgrade"], .failure, "The next start enters an update"),
      (["update.volume": "0"], .failure, "not mounted"),
      (["space.free.gb": "39"], .failure, "Only 39 GB free"),
      (["space.free.gb": "x"], .warning, "could not be read"),
      (
        ["nvram.ota-result": "failed to execute upgrade command from iBoot", "nvram.ota-failure-reason": "x"],
        .warning, "stopped at “x”"
      ),
    ]
    for (changes, status, words) in cases {
      let checks = Self.preflight(changes).checks
      XCTAssertTrue(checks.contains { $0.status == status && $0.detail.contains(words) }, "\(changes): \(checks)")
    }
    // An image left beside the one in use is no fault.
    XCTAssertEqual(Self.preflight(["recovery.staged.size": "5"]).failures, 0)
  }

  func testNothingReadIsNoPass() {
    XCTAssertGreaterThan(Preflight(facts: PreflightFacts(probeOutput: "")).failures, 0)
  }

  func testTheProbeIsWholeShellThatOnlyReads() throws {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/bin/bash")
    process.arguments = ["-n", "-c", AdministratorScript.probe]
    try process.run()
    process.waitUntilExit()
    XCTAssertEqual(process.terminationStatus, 0)
    for word in ["/bin/mv ", "/bin/cp ", "nvram -", "/bin/ln ", "mount -uw"] {
      XCTAssertFalse(AdministratorScript.probe.contains(word), word)
    }
  }

  func testTheAdministratorAppleScriptEscapesItsShellText() {
    XCTAssertEqual(AdministratorScript.shellQuoted("a'b"), #"'a'\''b'"#)
    XCTAssertEqual(
      AdministratorScript.administratorAppleScript("echo \"x\" \\ y\nls"),
      #"do shell script "/bin/bash -p -c " & quoted form of "echo \"x\" \\ y\nls" with administrator privileges"#)
  }
}
