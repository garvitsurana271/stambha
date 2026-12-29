import Foundation
import XCTest

@testable import StelaSystem

final class ToolRunTests: XCTestCase {
  private final class Answer: @unchecked Sendable {
    private let lock = NSLock()
    private var texts: (String?, String?) = (nil, nil)
    func set(_ output: String?, _ failure: String?) { lock.withLock { texts = (output, failure) } }
    var both: (String?, String?) { lock.withLock { texts } }
  }

  /// What `script` printed when it ended well, and what it said was wrong.
  private func run(_ tool: String, _ script: String) -> (String?, String?) {
    let ended = expectation(description: script)
    let answer = Answer()
    ToolRun.start(tool, ["-c", script]) { output, failure in
      answer.set(output, failure)
      ended.fulfill()
    }
    wait(for: [ended], timeout: 60)
    return answer.both
  }

  /// A pipe holds 64 KB at most, and a tool that fills one waits for its reader.
  func testAToolThatPrintsMoreThanAPipeHoldsComesToItsEnd() {
    let much = "i=0; while [ $i -lt 5000 ]; do echo 0123456789012345678901234567890123456789; i=$((i + 1)); done"
    let (output, failure) = run("/bin/bash", "(\(much)) >&2; \(much)")
    XCTAssertEqual(output?.utf8.count, 205_000)
    XCTAssertNil(failure)
    let (none, wrong) = run("/bin/bash", "\(much); (\(much)) >&2; exit 3")
    XCTAssertNil(none)
    XCTAssertEqual(wrong?.utf8.count, 205_000)
  }

  func testAToolThatIsNotThereIsAFailure() {
    let (output, failure) = run("/nowhere/tool", "")
    XCTAssertNil(output)
    XCTAssertNotNil(failure)
  }
}
