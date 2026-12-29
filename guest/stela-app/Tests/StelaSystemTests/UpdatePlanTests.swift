import Foundation
import XCTest

@testable import StelaSystem

final class UpdatePlanTests: XCTestCase {
  static let options =
    "--production-board --guest-eapfs --guest-reduced-security --guest-hide-fdr-failure --guest-local-policy-trust"

  static func host(_ properties: [String: Any] = ["UpdateOptions": options]) -> HostInventory {
    HostInventory(properties: properties)
  }

  /// A Mac on which everything is ready for an update, and the helper's `word`.
  static func facts(_ word: String? = nil) -> UpdateFacts {
    var facts = UpdateFacts()
    facts.host = host()
    facts.installedBuild = "26C62"
    facts.installedVersion = "27.3"
    facts.boot = "BOOT-1"
    facts.files.readable = true
    facts.lastRun = word.flatMap(PrepareRun.init)
    return facts
  }

  private static func isChecked(_ facts: UpdateFacts, _ values: [String: String] = [:]) -> UpdateFacts {
    var facts = facts
    facts.preflight = PreflightTests.preflight(values)
    facts.preflightDate = facts.now
    return facts
  }

  /// The files of a prepared update, as `UpdateFiles.look` finds them.
  private func files() throws -> UpdateFiles {
    let root = NSTemporaryDirectory() + "stela-plan-" + UUID().uuidString
    try FileManager.default.createDirectory(atPath: root, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(atPath: root) }
    let physical = try XCTUnwrap(UpdateFiles.physical(root))
    let files = try UpdateFilesTests.prepared(physical)
    XCTAssertTrue(files.isPrepareFinished)
    return files
  }

  func testAStartWithoutTheOptionsDownloadsNothingAndNamesThem() {
    for (published, words) in [
      ("none", "--production-board, --guest-eapfs, --guest-hide-fdr-failure, --guest-local-policy-trust."),
      (Self.options.replacingOccurrences(of: " --guest-eapfs", with: ""), "lacks --guest-eapfs."),
      (Self.options.replacingOccurrences(of: "--production-board ", with: ""), "restart once"),
    ] {
      var facts = Self.facts()
      facts.host = Self.host(["UpdateOptions": published])
      let step = UpdatePlan(facts)[.ready]!
      XCTAssertEqual(step.state, .unavailable)
      XCTAssertTrue(step.text.contains(words), step.text)
      XCTAssertFalse(UpdatePlan.canPrepare(facts))
      XCTAssertEqual(UpdatePlan(facts)[.prepare]?.state, .waiting)
    }
    var facts = Self.facts()
    // An older stela.efi, one that published nothing, and an unread build.
    facts.host = Self.host([:])
    XCTAssertTrue(UpdatePlan(facts)[.ready]!.text.contains("does not say whether"))
    XCTAssertFalse(UpdatePlan.canPrepare(facts))
    facts.host = nil
    XCTAssertFalse(UpdatePlan.canPrepare(facts))
    facts = Self.facts()
    facts.installedBuild = nil
    XCTAssertFalse(UpdatePlan.canPrepare(facts))
  }

  /// Updates went through without this one, so it is no reason to refuse.
  func testTheOptionForASecondTryIsNotDemanded() {
    var facts = Self.facts()
    facts.host = Self.host([
      "UpdateOptions": Self.options.replacingOccurrences(of: " --guest-reduced-security", with: "")
    ])
    XCTAssertEqual(UpdatePlan(facts)[.ready]?.state, .done)
    XCTAssertFalse(UpdatePlan(facts)[.ready]!.text.contains("--guest"))
    XCTAssertTrue(UpdatePlan.canPrepare(facts))
  }

  /// Apple's full installer prepares into the same place, brings its own update
  /// engine, and restarts by itself.
  func testAnUpdateThatAppleSInstallerPreparesIsLeftAlone() throws {
    var own = try files()
    let made = try XCTUnwrap(own.prepared.first { !$0.isFirmware }?.made)
    own.updateBrains = own.prepared.flatMap(\.kernels)
    var installers = own
    installers.updateBrains = []
    var unfinished = installers
    unfinished.hasUpdateContext = false
    XCTAssertTrue(unfinished.isStillPreparing)

    let start = Int(made.timeIntervalSince1970)
    let before = OwnDownload(PrepareTests.own(start - 200, start - 100, ended: 1, build: "26C62"))
    let failed = PrepareTests.word("failed", why: "macOS did not take the password")
    for word in [nil, failed, PrepareTests.word("done")] {
      var facts = Self.isChecked(Self.facts(word))
      facts.ownDownload = word == nil ? nil : before
      facts.files = unfinished
      // Neither a second download on top of it, nor "nothing prepared".
      XCTAssertFalse(UpdatePlan.canPrepare(facts), word ?? "")
      XCTAssertEqual(UpdatePlan(facts)[.prepare]?.state, .attention)
      XCTAssertTrue(UpdatePlan(facts)[.prepare]!.text.contains("this app did not start"), word ?? "")
      facts.files = installers
      XCTAssertFalse(UpdatePlan.canPrepare(facts))
      XCTAssertEqual(UpdatePlan(facts)[.prepare]?.state, .done)
      XCTAssertTrue(UpdatePlan(facts)[.prepare]!.text.contains("not by this app"))
      // Its restart is its own, so nothing here sends the user to Software Update.
      XCTAssertFalse(UpdatePlan.canOpenSoftwareUpdate(facts))
      XCTAssertFalse(UpdatePlan(facts)[.install]!.text.contains("click Restart there"))
      XCTAssertTrue(UpdatePlan(facts)[.install]!.text.contains("restarts this Mac by itself"))
      XCTAssertTrue(UpdatePlan(facts)[.install]!.text.contains("There is no way back"))
      // One that Software Update prepared.
      facts.files = own
      XCTAssertTrue(UpdatePlan(facts)[.prepare]!.text.contains("not by this app"))
      XCTAssertTrue(UpdatePlan.canOpenSoftwareUpdate(facts))
    }
    // What this app's own download left may be downloaded over, whatever the last
    // word is: also when the power went before the helper's next one, when a later
    // try never began, and when macOS called it done and it is not.
    for (word, ended, words) in [
      (PrepareTests.word("failed", why: "x"), 1, "The last download did not finish: x."),
      (PrepareTests.word("download", boot: "BOOT-0"), 0, "restarted or lost power"),
      (PrepareTests.word("stopped", why: PrepareRun.cancelled), 1, "An earlier download of this app did not finish."),
      (PrepareTests.word("done"), 1, "no error, but the update is not completely prepared"),
      (PrepareTests.word("done", boot: "BOOT-0"), 1, "no error, but the update is not completely prepared"),
      (nil, 1, "An earlier download of this app did not finish."),
    ] {
      var facts = Self.facts(word)
      facts.ownDownload = OwnDownload(PrepareTests.own(start - 50, ended == 1 ? start + 50 : start - 20, ended: ended, build: "26C62"))
      facts.files = unfinished
      XCTAssertTrue(UpdatePlan.canPrepare(facts), word ?? "")
      XCTAssertEqual(UpdatePlan(facts)[.prepare]?.state, .attention)
      XCTAssertTrue(UpdatePlan(facts)[.prepare]!.text.contains(words), UpdatePlan(facts)[.prepare]!.text)
      // Once it is prepared it is this app's, too.
      facts.files = own
      XCTAssertEqual(UpdatePlan(facts)[.prepare]?.text, "An update is prepared. Nothing is installed yet.")
      XCTAssertFalse(UpdatePlan.canPrepare(facts))
    }
  }

  /// One that passed says nothing after another that never came to its end; one
  /// that failed is not forgotten by that.
  func testAPreflightThatBrokeOffLeavesNoGoodOne() {
    var facts = Self.isChecked(Self.facts())
    facts.keep(nil, at: facts.now)
    XCTAssertNil(facts.preflight)
    facts.keep(PreflightTests.preflight(["recovery.link": "other:x"]), at: facts.now)
    facts.keep(nil, at: facts.now)
    XCTAssertEqual(facts.preflight?.failures, 1)
    XCTAssertFalse(UpdatePlan.canPrepare(facts))
    XCTAssertEqual(UpdatePlan(facts)[.prepare]?.state, .waiting)
    XCTAssertTrue(UpdatePlan(facts)[.prepare]!.text.contains("1 check of the preflight failed"))
    facts.keep(PreflightTests.preflight([:]), at: facts.now)
    XCTAssertTrue(UpdatePlan.canPrepare(facts))
  }

  /// A download would fill the trial's journal, and be lost if it is undone.
  func testTheTrialOfAnUpdateTakesNoOther() {
    var facts = Self.facts()
    facts.host = Self.host(["UpdateOptions": Self.options, "UpdateTrial": "yes"])
    XCTAssertEqual(UpdatePlan(facts)[.ready]?.state, .attention)
    XCTAssertTrue(UpdatePlan(facts)[.ready]!.text.contains("Restart once"))
    XCTAssertFalse(UpdatePlan.canPrepare(facts))
  }

  func testOnlyOneStepIsNextAtATime() {
    let facts = Self.facts()
    let plan = UpdatePlan(facts)
    XCTAssertEqual(plan.steps.map(\.state), [.done, .next, .waiting, .waiting, .waiting])
    XCTAssertEqual(UpdatePlan(Self.isChecked(facts)).steps.map(\.state), [.done, .done, .next, .waiting, .waiting])
    // The download has a preflight of its own, so the first is not needed.
    XCTAssertTrue(UpdatePlan.canPrepare(facts))
  }

  /// Before the password, and before the install: nothing here undoes an update.
  func testThatThereIsNoWayBackIsSaidBeforeEveryStep() throws {
    var facts = Self.isChecked(Self.facts())
    let words = "There is no way back"
    XCTAssertTrue(UpdatePlan(facts)[.prepare]!.text.contains(words))
    let update = PrepareTests.update
    XCTAssertTrue(Confirmation.noWayBack(update).text.contains(words))
    XCTAssertEqual(Confirmation.noWayBack(update).action, "Go On Without a Way Back")
    XCTAssertTrue(Confirmation.prepare(update).text.contains(words))
    facts.files = try files()
    let install = UpdatePlan(facts)[.install]!
    XCTAssertEqual(install.state, .attention)
    XCTAssertTrue(install.text.contains(words))
    XCTAssertFalse(install.text.contains("warning"))
    // Warnings hold nothing up, and are not passed over either.
    facts.preflight = PreflightTests.preflight(["nvram.ota-result": "failed"])
    XCTAssertTrue(UpdatePlan(facts)[.install]!.text.contains("The preflight had 1 warning."))
  }

  func testAPreflightThatFailedOrIsOldOpensNothing() throws {
    var facts = Self.isChecked(Self.facts(), ["recovery.link": "other:x"])
    XCTAssertEqual(UpdatePlan(facts)[.preflight]?.state, .attention)
    XCTAssertFalse(UpdatePlan.canPrepare(facts))
    facts.files = try files()
    XCTAssertFalse(UpdatePlan.canOpenSoftwareUpdate(facts))
    facts = Self.isChecked(facts)
    XCTAssertTrue(UpdatePlan.canOpenSoftwareUpdate(facts))
    // One is there already.
    XCTAssertFalse(UpdatePlan.canPrepare(facts))
    facts.now += 601
    XCTAssertFalse(UpdatePlan.canOpenSoftwareUpdate(facts))
    XCTAssertEqual(UpdatePlan(facts)[.install]?.state, .waiting)
    facts.now += -700
    XCTAssertFalse(UpdatePlan.canOpenSoftwareUpdate(facts))
  }

  func testWhileMacOSPreparesOrMayInstallNothingElseStarts() throws {
    for (word, words) in [
      (PrepareTests.word("password"), "waits for your password"),
      (PrepareTests.word("download", percent: "42"), "prepares macOS 27.9-26E214.\n"),
      (PrepareTests.word("queued"), ""), (PrepareTests.word("unsure", over: 1), ""),
    ] {
      var facts = Self.isChecked(Self.facts(word))
      XCTAssertFalse(UpdatePlan.canPrepare(facts), word)
      XCTAssertTrue(words.isEmpty || UpdatePlan(facts)[.prepare]!.text.contains(words), word)
      facts.files = try files()
      XCTAssertFalse(UpdatePlan(facts)[.install]!.text.contains("click Restart there"), word)
    }
    let failed = Self.facts(PrepareTests.word("failed", why: "macOS did not take the password"))
    XCTAssertTrue(UpdatePlan.canPrepare(failed))
    XCTAssertTrue(UpdatePlan(failed)[.prepare]!.text.contains("macOS did not take the password"))
  }

  /// The page takes no other download in this start, so it says why this one ended
  /// and when a restart is right.
  func testAWaitForMacOSSLogSaysHowItEnds() throws {
    for (word, words) in [
      (PrepareTests.word("unsure", over: 1), "while Software Update in System Settings shows a download."),
      (PrepareTests.word("unsure"), "a day after the log began, it can tell."),
    ] {
      let step = UpdatePlan(Self.facts(word))[.prepare]!
      XCTAssertEqual(step.state, .attention)
      XCTAssertTrue(step.text.contains(words), step.text)
      XCTAssertTrue(step.text.contains("make a backup and restart: that ends the wait"), step.text)
      XCTAssertFalse(step.text.contains("The download did not finish"), step.text)
    }
    for (phase, over) in [("unsure", 0), ("unsure", 1), ("queued", 0)] {
      var facts = Self.facts(PrepareTests.word(phase, why: "macOS did not take the password", over: over))
      let words = "The download did not finish: macOS did not take the password.\n"
      XCTAssertTrue(UpdatePlan(facts)[.prepare]!.text.hasPrefix(words))
      facts.files = try files()
      XCTAssertTrue(UpdatePlan(facts)[.prepare]!.text.hasPrefix(words))
      // The next start is free of it.
      facts.boot = "BOOT-2"
      facts.files = Self.facts().files
      XCTAssertTrue(UpdatePlan.canPrepare(facts))
    }
  }

  /// Step 5 stays done only for a build whose last preflight passed every check.
  func testChecksAfterAnUpdateThatDidNotAllPassAreNotKept() {
    var facts = Self.facts(PrepareTests.word("done", boot: "BOOT-0"))
    // Before the update is installed there is nothing to keep.
    facts.keep(PreflightTests.preflight(), at: facts.now)
    XCTAssertNil(facts.checkedBuild)
    facts.installedBuild = "26E214"
    facts.installedVersion = "27.9"
    facts.cryptexBuild = "26E214"
    let bad: [Preflight?] = [
      PreflightTests.preflight(["nvram.ota-result": "failed", "recovery.link": ""]),
      PreflightTests.preflight(["recovery.shared.intact": "no"]), nil,
    ]
    for (index, found) in bad.enumerated() {
      facts.checkedBuild = nil
      facts.keep(found, at: facts.now)
      XCTAssertNil(facts.checkedBuild, "\(index)")
      // Nor does a good one before it stay.
      facts.keep(PreflightTests.preflight(), at: facts.now)
      XCTAssertEqual(facts.checkedBuild, "26E214")
      XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .done)
      facts.keep(found, at: facts.now)
      XCTAssertNil(facts.checkedBuild, "\(index)")
      XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .attention, "\(index)")
      // The next start of the app.
      facts.preflight = nil
      XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .attention, "\(index)")
    }
  }

  /// A good result does not turn into a warning by itself.
  func testTheChecksAfterAnUpdateStayPassed() {
    var facts = Self.facts(PrepareTests.word("done", boot: "BOOT-0"))
    facts.installedBuild = "26E214"
    facts.installedVersion = "27.9"
    facts.cryptexBuild = "26E214"
    XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .attention)
    XCTAssertTrue(UpdatePlan(facts).verification.contains { $0.detail.contains("Run it once more") })
    facts.keep(PreflightTests.preflight(), at: facts.now)
    facts.now += 601
    XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .done)
    // A later start, where the app has only what it kept.
    facts.preflight = nil
    XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .done)
    // Of another update it says nothing, and a build that does not fit still counts.
    facts.checkedBuild = "26C91"
    XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .attention)
    facts.checkedBuild = "26E214"
    facts.cryptexBuild = "26C62"
    XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .attention)
  }

  /// What the new macOS says of the update, and what is told when it never came.
  func testTheResultIsTheBuildThatRuns() {
    var facts = Self.isChecked(Self.facts(PrepareTests.word("done", boot: "BOOT-0")))
    XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .attention)
    XCTAssertTrue(UpdatePlan(facts)[.verify]!.text.contains("neither installed nor there any more"))
    XCTAssertTrue(UpdatePlan(facts)[.verify]!.text.contains("macOS may have gone back to it"))
    XCTAssertEqual(UpdatePlan(facts).verification, [])
    // Neither the one from before nor the one it prepared, as after an install by
    // Apple's full installer.
    facts.installedBuild = "26F9"
    XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .waiting)
    XCTAssertTrue(UpdatePlan(facts)[.verify]!.text.contains("not macOS 27.9-26E214, which this app prepared last"))
    XCTAssertEqual(UpdatePlan(facts).verification, [])
    XCTAssertTrue(UpdatePlan.canPrepare(facts))
    facts.installedBuild = "26E214"
    facts.installedVersion = "27.9"
    facts.cryptexBuild = "26E214"
    XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .done)
    XCTAssertTrue(UpdatePlan(facts)[.verify]!.text.contains("macOS 27.9 (26E214)"))
    facts.cryptexBuild = "26C62"
    XCTAssertEqual(UpdatePlan(facts).verification.first?.status, .failure)
    XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .attention)
    facts.cryptexBuild = "26E214"
    facts.preflight = PreflightTests.preflight(["nvram.ota-result": "failed"])
    XCTAssertEqual(UpdatePlan(facts)[.verify]?.state, .attention)
    XCTAssertTrue(UpdatePlan(facts)[.verify]!.text.contains("1 check below needs a look"))
    facts.preflight = nil
    XCTAssertTrue(UpdatePlan(facts).verification.contains { $0.title == "Preflight" })
  }
}
