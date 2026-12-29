// The steps of a macOS update and where each stands. Everything comes from facts
// read now: what stela.efi published at this start, the files on the Update
// volume, the helper's last word and a recent preflight. Stambha can't undo an
// update that macOS prepares, so the steps say so and none of them restarts.
import Foundation

public enum UpdateStepState: String, Equatable, Sendable {
  /// Nothing left to do.
  case done
  /// The user's to do now.
  case next
  /// Something is wrong, cannot be told, or is for the user to decide.
  case attention
  /// Waits for an earlier step.
  case waiting
  /// This start cannot do it, and the text says why.
  case unavailable
}

public struct UpdateStep: Equatable, Sendable {
  public enum Kind: Int, CaseIterable, Sendable {
    case ready = 1, preflight, prepare, install, verify

    public var title: String {
      switch self {
      case .ready: return "Ready"
      case .preflight: return "Preflight"
      case .prepare: return "Download and prepare"
      case .install: return "Install"
      case .verify: return "After the update"
      }
    }
  }

  public let kind: Kind
  public let state: UpdateStepState
  public let text: String
}

/// The options a macOS update needs of a start, as stela.efi publishes those it
/// has (`System::update_options`).
public struct UpdateOptions: Equatable, Sendable {
  static let production = "--production-board"
  /// Updates went through without `--guest-reduced-security`, which is only for a
  /// second try after a failed one. It makes a policy that can stop the next update,
  /// so the page doesn't ask for it.
  static let needed = [
    production, "--guest-eapfs", "--guest-hide-fdr-failure", "--guest-local-policy-trust",
  ]
  public let missing: [String]

  public init(_ published: String) {
    let has = Set(published.split(separator: " ").map(String.init))
    missing = Self.needed.filter { !has.contains($0) }
  }
}

public struct UpdateFacts: Equatable, Sendable {
  /// What stela.efi published, nil when nothing did.
  public var host: HostInventory?
  /// The builds of the installed system and of its system Cryptex, from their
  /// `SystemVersion.plist`s, and the system's version, such as `27.3.1`.
  public var installedBuild: String?
  public var cryptexBuild: String?
  public var installedVersion: String?
  public var files = UpdateFiles()
  public var now = Date()
  /// The name macOS gives this start.
  public var boot: String?
  /// The last preflight of this launch and when it ran.
  public var preflight: Preflight?
  public var preflightDate = Date.distantPast
  /// What the helper that downloads an update last said, in whichever start.
  public var lastRun: PrepareRun?
  /// When macOS's tool last worked for this app.
  public var ownDownload: OwnDownload?
  /// The build an update installed whose last preflight passed every check. The app
  /// keeps it, so that step 5 stays done in later starts.
  public var checkedBuild: String?
  /// The password that this launch of the app gave to a helper.
  public var handOver: HandOver?

  public init() {}

  /// How long a preflight says how things are.
  static let preflightLasts: TimeInterval = 600

  /// The preflight, while it is recent; one that failed counts until the next.
  var currentPreflight: Preflight? {
    guard let preflight else { return nil }
    let age = now.timeIntervalSince(preflightDate)
    return preflight.failures > 0 || (0...Self.preflightLasts).contains(age) ? preflight : nil
  }

  /// Takes in the preflight that has just ended; nil when it broke off. One that
  /// passed before says nothing any more then, and one that failed still counts.
  /// `checkedBuild` stays only while the last one of its build was without a flaw.
  public mutating func keep(_ found: Preflight?, at date: Date) {
    if installedRun != nil, found?.failures == 0, found?.warnings == 0 {
      checkedBuild = installedBuild
    } else if checkedBuild == installedBuild {
      checkedBuild = nil
    }
    if let found {
      preflight = found
      preflightDate = date
    } else if preflight?.failures == 0 {
      preflight = nil
    }
  }

  /// Whether what is prepared comes from this app's own download, whatever came of
  /// a later try: macOS makes the directory while its tool runs. Apple's full
  /// installer and Software Update prepare into the same place, and leave no word
  /// of it. The helper asks the same (`foreign` in `PrepareScript`).
  var isOwn: Bool {
    guard let own = ownDownload, own.build == installedBuild, !files.prepared.isEmpty
    else { return false }
    return files.prepared.allSatisfy { $0.made.map(own.covers) ?? false }
  }

  /// Whether Apple's full installer seems to have prepared what is there: it brings
  /// its own update engine, and macOS downloads one for every other update.
  var isOfInstaller: Bool { !isOwn && !files.prepared.isEmpty && files.updateBrains.isEmpty }

  /// The run whose update is what runs now.
  var installedRun: PrepareRun? {
    guard let run = lastRun, run.hasPrepared, run.build != installedBuild,
      OfferedUpdate(label: run.label)?.build == installedBuild
    else { return nil }
    return run
  }

  /// The run whose update was prepared in an earlier start and is gone, while the
  /// macOS from before it runs.
  var lostRun: PrepareRun? {
    guard let run = prepareRun, run.hasPrepared, run.boot != boot, files.readable,
      files.prepared.isEmpty
    else { return nil }
    return run
  }

  /// The run whose update came to nothing, because another macOS than the one from
  /// before and than its own runs now.
  var passedRun: PrepareRun? {
    guard let run = lastRun, run.hasPrepared, let installedBuild, run.build != installedBuild,
      installedRun == nil
    else { return nil }
    return run
  }

  /// Such as `macOS 27.3.1 (26C91)`.
  var installed: String? {
    installedBuild.map { build in installedVersion.map { "macOS \($0) (\(build))" } ?? "macOS \(build)" }
  }
}

public struct UpdatePlan: Equatable, Sendable {
  public let steps: [UpdateStep]
  /// The checks of the macOS that an update has installed.
  public let verification: [PreflightCheck]

  public subscript(_ kind: UpdateStep.Kind) -> UpdateStep? { steps.first { $0.kind == kind } }

  public init(_ facts: UpdateFacts) {
    let ready = Self.ready(facts)
    let isReady = ready.0 == .done
    let answers: [(UpdateStep.Kind, (UpdateStepState, String))] = [
      (.ready, ready), (.preflight, isReady ? Self.preflight(facts) : Self.first),
      (.prepare, Self.prepare(facts, isReady: isReady)),
      (.install, isReady ? Self.install(facts) : Self.first), (.verify, Self.after(facts)),
    ]
    var hasNext = false
    steps = answers.map { kind, answer in
      // One thing at a time: what comes after it can wait.
      let state = answer.0 == .next && hasNext ? .waiting : answer.0
      hasNext = hasNext || state == .next
      return UpdateStep(kind: kind, state: state, text: answer.1)
    }
    verification = Self.verify(facts)
  }

  /// Whether the app may download and prepare an update now. The preflight is a
  /// part of it, so none is needed before; one that failed counts.
  public static func canPrepare(_ facts: UpdateFacts) -> Bool {
    guard ready(facts).0 == .done, (facts.currentPreflight?.failures ?? 0) == 0,
      facts.files.readable, facts.files.unclear == nil, !facts.files.isPrepareFinished,
      !facts.isPreparing, !facts.mayBeQueued
    else { return false }
    // Only what a download of this app's own left behind is downloaded over.
    return facts.files.prepared.isEmpty || facts.isOwn
  }

  /// Whether step 4 may open Software Update, whose Restart installs the update.
  public static func canOpenSoftwareUpdate(_ facts: UpdateFacts) -> Bool {
    ready(facts).0 == .done && facts.files.isPrepareFinished && !facts.isPreparing
      && facts.currentPreflight?.failures == 0 && !facts.isOfInstaller
  }

  // MARK: The steps

  private static let first = (UpdateStepState.waiting, "Needs step 1.")

  private static func ready(_ facts: UpdateFacts) -> (UpdateStepState, String) {
    guard let host = facts.host else {
      return (.attention, "Stambha published nothing at this start.")
    }
    guard let options = host.updateOptions.map(UpdateOptions.init) else {
      return (
        .unavailable,
        "This Stambha does not say whether it can install a macOS update. Use the app that came with it."
      )
    }
    guard options.missing.isEmpty else {
      let second =
        options.missing == [UpdateOptions.production]
        ? " If it is there already, restart once: the first start with it still is the development board, which Software Update offers nothing."
        : ""
      return (
        .unavailable,
        "This start can't install a macOS update. Its line in Stambha's settings lacks \(options.missing.joined(separator: ", ")).\(second)"
      )
    }
    guard !host.isUpdateTrial else {
      return (
        .attention,
        "This is the first start of a macOS that Stambha's own update installed. Restart once, so that it is kept, before you download another."
      )
    }
    guard let installed = facts.installed else {
      return (.attention, "The installed macOS build could not be read.")
    }
    return (
      .done,
      "This Mac runs \(installed), and this start has the options a macOS update is known to need."
    )
  }

  private static func preflight(_ facts: UpdateFacts) -> (UpdateStepState, String) {
    guard let preflight = facts.currentPreflight else {
      // The one at the start of step 3 is old before macOS is done.
      if facts.isPreparing || facts.mayBeQueued {
        return (.waiting, "Run it again when step 3 is done.")
      }
      return (.next, "Run the preflight. It only reads, and asks for an administrator password.")
    }
    if preflight.failures > 0 {
      return (.attention, "\(count(preflight.failures, "check")) failed. Don't start an update.")
    }
    return (
      .done,
      preflight.warnings == 0
        ? "Every check passed." : "No check failed; \(count(preflight.warnings, "warning")).")
  }

  private static func prepare(_ facts: UpdateFacts, isReady: Bool) -> (UpdateStepState, String) {
    // Whatever this start is, what is under way comes first.
    if let running = running(facts) { return running }
    guard isReady else { return first }
    let files = facts.files
    guard files.readable else { return (.attention, "The Update volume could not be read.") }
    if let unclear = files.unclear {
      return (.attention, "\(unclear.prefix(1).uppercased())\(unclear.dropFirst()).")
    }
    if files.isPrepareFinished {
      return (
        .done,
        facts.isOwn
          ? "An update is prepared. Nothing is installed yet."
          : "An update is prepared, and not by this app. Nothing is installed yet."
      )
    }
    let last: String
    // What the user has just cancelled is no fault.
    if let why = facts.whyNotPrepared, why != PrepareRun.cancelled {
      last = "The last download did not finish: \(why).\n"
    } else {
      last = facts.isOwn ? "An earlier download of this app did not finish.\n" : ""
    }
    if !files.prepared.isEmpty, !facts.isOwn {
      return (
        .attention,
        "macOS is preparing an update that this app did not start. Software Update may do that, or Apple's full installer, which then restarts this Mac by itself. Don't restart, log out or shut down until it is done. "
          + noButtons)
    }
    if let failed = facts.currentPreflight?.failures, failed > 0 {
      return (.waiting, last + "\(count(failed, "check")) of the preflight failed. Put that right, and run it again in step 2.")
    }
    return (
      last.isEmpty ? .next : .attention,
      last + noWayBack
        + " Make a backup first.\nStambha logs you out, and macOS downloads and prepares the update while nobody is logged in: otherwise macOS also queues the install for the next logout. Nothing is installed. "
        + noButtons)
  }

  private static func install(_ facts: UpdateFacts) -> (UpdateStepState, String) {
    if facts.mayBeQueued {
      return (.waiting, "Don't restart. An install may be waiting: see step 3.")
    }
    guard facts.files.isPrepareFinished, !facts.isPreparing else {
      return (.waiting, "Needs a prepared update.")
    }
    // That one restarts without being asked to here, whatever the preflight says.
    if facts.isOfInstaller {
      return (
        .attention,
        "This app did not prepare this update. It seems to be from Apple's full installer, which restarts this Mac by itself to install it: save your work. "
          + noWayBack
      )
    }
    guard let preflight = facts.currentPreflight else {
      return (.waiting, "Run the preflight in step 2 again first: the last one is more than 10 minutes old, or from before this app was opened.")
    }
    guard preflight.failures == 0 else {
      return (.attention, "The preflight failed. Don't start the update.")
    }
    let warnings =
      preflight.warnings == 0
      ? "" : "The preflight had \(count(preflight.warnings, "warning")). Look at that first, below.\n"
    // Whether to go on without a way back is the user's to decide, so this never
    // reads as the next thing to click.
    return (
      .attention,
      warnings + noWayBack
        + " This app does not check whether Stambha knows this update's code.\nIf you have a backup and want to go on, open Software Update, click Restart there and enter your password. This Mac then restarts by itself and installs the update. If you cancel that restart, the update can still install at the next one, or when you log out or shut down."
    )
  }

  private static func after(_ facts: UpdateFacts) -> (UpdateStepState, String) {
    if facts.installedRun != nil {
      let open = verify(facts).filter { $0.status == .failure || $0.status == .warning }.count
      let what = "The update is installed: this Mac runs \(facts.installed ?? "it"). "
      return open == 0
        ? (.done, what + "Every check below passed.")
        : (.attention, what + "\(count(open, "check")) below \(open == 1 ? "needs" : "need") a look.")
    }
    if let run = facts.lostRun {
      return (
        .attention,
        "\(run.label) was prepared, and is neither installed nor there any more. This Mac runs \(facts.installed ?? "the macOS from before it"), as before: macOS may have gone back to it, or never have started the update. The preflight tells whether NVRAM says why."
      )
    }
    if let run = facts.passedRun {
      return (
        .waiting,
        "This Mac runs \(facts.installed ?? "another macOS"), and not \(run.label), which this app prepared last. It has nothing to compare it with."
      )
    }
    return (.waiting, "Checks the new macOS after its first start.")
  }

  /// The checks of a macOS an update has installed; none otherwise.
  private static func verify(_ facts: UpdateFacts) -> [PreflightCheck] {
    guard facts.installedRun != nil, let system = facts.installedBuild else { return [] }
    let build: PreflightCheck
    switch facts.cryptexBuild {
    case system?:
      build = PreflightCheck(
        status: .pass, title: "macOS build", detail: "The system and its Cryptex are both \(system).")
    case let cryptex?:
      build = PreflightCheck(
        status: .failure, title: "macOS build",
        detail: "The system is \(system), but its Cryptex is \(cryptex).")
    case nil:
      build = PreflightCheck(
        status: .warning, title: "macOS build",
        detail: "The system is \(system). Its Cryptex's build could not be read.")
    }
    // Any preflight of this launch ran after the update, because that restarts this
    // Mac. So its age does not count here.
    guard let preflight = facts.preflight else {
      if facts.checkedBuild == system {
        return [
          build,
          PreflightCheck(
            status: .pass, title: "Preflight", detail: "It ran after the update, and every check passed."),
        ]
      }
      return [
        build,
        PreflightCheck(
          status: .warning, title: "Preflight",
          detail: "Run it once more, in step 2: it also looks at what the update left in Recovery."),
      ]
    }
    return [build] + preflight.checks.filter { $0.status == .failure || $0.status == .warning }
  }

  // MARK: Its words

  static let noWayBack = "There is no way back: Stambha can't undo an update that macOS prepares."

  /// Software Update's own buttons install as soon as the prepare is done.
  static let noButtons =
    "Don't click Update Now, Restart or Tonight in Software Update: they may not stop at the prepare."

  static func count(_ number: Int, _ noun: String) -> String {
    "\(number) \(noun)\(number == 1 ? "" : "s")"
  }
}
