// The download and prepare of an update that Stambha.app starts: how the owner's
// password gets to the helper, and what the helper (`PrepareScript`) leaves word
// of. The app is closed while the helper works, because nobody may be logged in
// then, so all it knows comes from one file that only root writes.
import Foundation

/// The owner's password on its way to the helper: written once into a pipe that
/// only root reads, and never into an argument, the environment, a file or a log.
/// It is overwritten after that, or when nobody holds it any more. The copies of
/// the text field and of macOS's check stay in the app's memory until it ends,
/// which the logout does.
public struct OwnerPassword: Sendable {
  /// One for all copies of this value, so that forgetting it forgets it.
  private final class Kept: @unchecked Sendable {
    private let lock = NSLock()
    private var bytes: [UInt8]
    init(_ bytes: [UInt8]) { self.bytes = bytes }
    deinit { for index in bytes.indices { bytes[index] = 0 } }

    /// Hands the bytes to `use`, and overwrites them after it.
    func take<Result>(_ use: ([UInt8]) -> Result) -> Result {
      lock.lock()
      defer { lock.unlock() }
      let result = use(bytes)
      for index in bytes.indices { bytes[index] = 0 }
      bytes = []
      return result
    }
  }
  private let kept: Kept

  /// `softwareupdate --stdinpass` reads one line of at most 128 bytes.
  public init?(_ text: String) {
    let bytes = Array(text.utf8)
    guard (1...Self.longest).contains(bytes.count), !bytes.contains(where: { $0 < 32 || $0 == 127 })
    else { return nil }
    kept = Kept(bytes)
  }
  private static let longest = 127

  /// What came of a password the user typed.
  public enum Answer: Sendable {
    case right(OwnerPassword)
    /// Why it is not taken, for the user.
    case no(String)
  }

  /// `isRight` asks macOS. A right one that its tool can't be given is not called
  /// wrong.
  public static func answer(to text: String, isRight: (String) -> Bool) -> Answer {
    guard isRight(text) else { return .no("Wrong password. Try again.") }
    if let password = OwnerPassword(text) { return .right(password) }
    return .no(
      text.utf8.count > longest
        ? "Right, but too long: macOS's tool takes a password of \(longest) bytes at most."
        : "Right, but it has a character that macOS's tool does not take.")
  }

  /// Writes it into the pipe at `path`, which has to be `owner`'s, and forgets it.
  /// False when there is no such pipe or nobody reads from it.
  public func give(to path: String, owner: UInt32 = 0) -> Bool {
    kept.take { bytes in
      guard !bytes.isEmpty else { return false }
      // One line, with its length first.
      var line = Array("\(bytes.count):".utf8) + bytes + [10]
      defer { for index in line.indices { line[index] = 0 } }
      return HelperPipe.write(line, to: path, owner: owner)
    }
  }

  public func forget() { kept.take { _ in } }
}

/// What the helper is told in place of a password, or after it, so that it ends at
/// once and says why. A password's line begins with a number.
public enum PrepareRefusal: String, CaseIterable, Sendable {
  case check = "no:check"
  case warnings = "no:warnings"
  case cancelled = "no:cancelled"
  /// After the password: the app has waited long enough for the answer to it.
  case unanswered = "no:unanswered"

  @discardableResult public func give(to path: String, owner: UInt32 = 0) -> Bool {
    HelperPipe.write(Array(rawValue.utf8) + [10], to: path, owner: owner)
  }
}

/// The wait for the helper's answer to the password. The app logs out only on that
/// answer. When it gives up it tells the helper first, and that looks for it until
/// the logout: so it has no password any more, and downloads nothing, once the app
/// has said so.
public struct HandOver: Equatable, Sendable {
  public enum Next: Equatable, Sendable {
    case wait, logOut
    /// There will be no logout: why, for the user.
    case over(String)
  }

  /// In seconds: on a Mac that is busy after a login the answer takes long.
  static let limit: TimeInterval = 60
  public let id: String
  /// By a clock that nobody sets.
  let began: TimeInterval
  public private(set) var hasGivenUp = false

  /// `id` is the helper's that was given the password at `now`.
  public init(_ id: String, at now: TimeInterval = ProcessInfo.processInfo.systemUptime) {
    self.id = id
    began = now
  }

  /// One look, and what to do after it.
  public mutating func next(at now: TimeInterval = ProcessInfo.processInfo.systemUptime) -> Next {
    next(at: now, directory: PrepareRun.directory, owner: 0)
  }

  mutating func next(at now: TimeInterval, directory: String, owner: UInt32) -> Next {
    let pipe = directory + "/run/password"
    // Before its word, which it leaves before it closes the pipe.
    let isThere = HelperPipe.isRead(pipe, owner: owner)
    guard let run = PrepareRun.look(directory, owner: owner), run.id == id else {
      return .over("The helper is gone, and with it the password. Nothing is downloaded. Try again in a minute.")
    }
    switch run.phase {
    case .logout: return .logOut
    case .password: break
    case .download: return .over("macOS downloads the update already. Step 3 says more.")
    case .done, .queued, .unsure, .stopped, .failed:
      return .over("The helper ended. Step 3 says why.")
    }
    guard isThere else {
      return .over("The helper ended without a word, and with it the password is gone. Nothing is downloaded. Try again in a minute.")
    }
    guard now - began >= Self.limit else { return .wait }
    guard PrepareRefusal.unanswered.give(to: pipe, owner: owner) else {
      return .over(
        "The helper does not say whether it has the password. If it has, it downloads the update once nobody is logged in. Click Stop in step 3 if you don't want that."
      )
    }
    hasGivenUp = true
    return .over(
      "The helper did not say within \(Int(Self.limit)) seconds that it has the password, so it was told to forget it and end. Nothing is downloaded, and you stay logged in. Try again when this Mac is less busy."
    )
  }
}

private enum HelperPipe {
  /// Whether the pipe at `path` is there and somebody reads from it.
  static func isRead(_ path: String, owner: UInt32) -> Bool { write([], to: path, owner: owner) }

  /// Writes `line` into the pipe at `path`, which has to be `owner`'s. False when
  /// there is no such pipe or nobody reads from it.
  static func write(_ line: [UInt8], to path: String, owner: UInt32) -> Bool {
    let pipe = open(path, O_WRONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC)
    guard pipe >= 0 else { return false }
    defer { close(pipe) }
    var info = stat()
    guard fstat(pipe, &info) == 0, info.st_mode & S_IFMT == S_IFIFO, info.st_uid == owner
    else { return false }
    if line.isEmpty { return true }
    #if canImport(Darwin)
      _ = fcntl(pipe, F_SETNOSIGPIPE, 1)
      let count = line.withUnsafeBytes { Darwin.write(pipe, $0.baseAddress, $0.count) }
    #else
      let count = line.withUnsafeBytes { Glibc.write(pipe, $0.baseAddress, $0.count) }
    #endif
    // So little goes into a pipe whole or not at all.
    return count == line.count
  }
}

/// What the app does once the administrator's script of step 3 has ended: it ran
/// the preflight, and then started the helper, which waits for the password.
public enum PrepareAnswer: Equatable, Sendable {
  case handOver
  /// Asked before the password goes over.
  case ask(Confirmation)
  /// The helper has to end: a check failed.
  case refuse(String)
  /// There is no helper.
  case notStarted(String)

  /// `said` is what the script printed after the preflight; without `preflight`
  /// that did not come to its end.
  public init(_ said: String, _ preflight: Preflight?) {
    let isStarted = said.split(whereSeparator: \.isNewline).contains("started=1")
    let failed: String?
    if let preflight {
      let count = preflight.failures
      failed =
        count == 0
        ? nil
        : "\(count == 1 ? "1 check" : "\(count) checks") of the preflight failed, so nothing is downloaded. The page shows what failed."
    } else {
      failed = "The preflight did not finish, so nothing is downloaded. Try again."
    }
    if let failed {
      self = isStarted ? .refuse(failed) : .notStarted(failed)
    } else if !isStarted {
      self = .notStarted(AdministratorScript.problem(said) ?? "The helper did not start.")
    } else if let preflight, preflight.warnings > 0 {
      self = .ask(.warnings(preflight))
    } else {
      self = .handOver
    }
  }
}

/// What the helper last said of itself.
public struct PrepareRun: Equatable, Sendable {
  public enum Phase: String, CaseIterable, Sendable {
    /// Under way: it waits for the password, then for the logout, then macOS works.
    case password, logout, download
    /// macOS ended without an error, and no install is queued.
    case done
    /// An install is queued: the next logout or restart would start it.
    case queued
    /// The log does not tell whether one is queued.
    case unsure
    /// It ended before macOS was done, and no install is queued.
    case stopped, failed

    var isUnderWay: Bool { [.password, .logout, .download].contains(self) }
  }

  /// Whether it may have prepared its update: an install is queued only after
  /// that.
  var hasPrepared: Bool { [.done, .queued, .unsure].contains(phase) }

  public let id: String
  /// The start of macOS it ran in, and the build that was installed then.
  let boot: String
  let build: String
  public let label: String
  public let phase: Phase
  /// Why it ended, in words.
  let why: String?
  /// How much macOS says is done.
  public let percent: Int?
  /// Whether macOS's agent for the one who is logged in may have the update. It
  /// would go on by itself, and queue the install at its end.
  let isHandedOver: Bool
  /// When it last gave a sign of life.
  let changed: Date

  public static let directory = "/private/var/db/org.stela.Stela.prepare"

  /// Why it ended when the user cancelled the question about the download.
  static let cancelled = "you cancelled the download before it began"
  /// The same when the password took longer than it waits.
  static let late = "the password did not arrive"

  /// The same when it did not take the password in time.
  static let unanswered = "it did not say in time that it has the password"

  /// Why the helper that was started as `id` can't be told anything any more; nil
  /// while it waits for the password. `run` is what is in its file now.
  public static func whyNotWaiting(_ run: PrepareRun?, for id: String) -> String? {
    guard let run, run.id == id else { return noPassword }
    if run.phase == .password { return nil }
    return run.phase == .stopped && run.why == late
      ? "You took longer than 5 minutes, so nothing was downloaded." : noPassword
  }

  public static let noPassword =
    "The helper could not be given the password, so nothing is downloaded. Try again in a minute."

  /// Strict: a text that is cut or odd is nil.
  public init?(_ text: String) {
    guard let fields = HelperFile.fields(text), let id = fields["id"], Self.isIdentifier(id),
      let boot = fields["boot"],
      let build = fields["build"], let label = fields["label"],
      let phase = fields["phase"].flatMap(Phase.init(rawValue:)),
      let changed = fields["changed"].flatMap(Int32.init)
    else { return nil }
    self.id = id
    self.boot = boot
    self.build = build
    self.label = label
    self.phase = phase
    why = fields["why"].flatMap { $0.isEmpty ? nil : $0 }
    percent = fields["percent"].flatMap(Int.init).flatMap { (0...100).contains($0) ? $0 : nil }
    isHandedOver = fields["over"] == "1"
    self.changed = Date(timeIntervalSince1970: TimeInterval(changed))
  }

  /// A name for one run, which nobody can guess.
  public static func newID() -> String {
    (0..<16).map { _ in
      let byte = UInt8.random(in: 0...255)
      return (byte < 16 ? "0" : "") + String(byte, radix: 16)
    }.joined()
  }

  static func isIdentifier(_ text: String) -> Bool {
    text.utf8.count == 32
      && text.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
  }

  public static func look() -> PrepareRun? { look(directory, owner: 0) }

  static func look(_ directory: String, owner: UInt32) -> PrepareRun? {
    HelperFile.read("\(directory)/state", owner: owner).flatMap(PrepareRun.init)
  }

  /// How long the helper may say nothing. It speaks up every 30 seconds.
  static let silence: TimeInterval = 180
}

/// The time in which macOS's tool worked for this app, which is all that tells its
/// files from those of Software Update or of Apple's full installer: they lie in
/// the same place and have no name of their own. The helper writes it when it
/// starts the tool, goes on while the tool runs, and closes it when the tool has
/// ended. A run that ends before that and “Look Again” leave it alone.
public struct OwnDownload: Equatable, Sendable {
  /// The build that was installed then.
  let build: String
  /// In seconds, as the helper's `date` counts them. An earlier download whose
  /// files were still there counts as the beginning.
  let began: Int
  let seen: Int
  let hasEnded: Bool

  /// What one that was cut off, as by a power loss, may have made after its last
  /// word: it speaks up every 30 seconds. Another update can hardly begin in this
  /// time, because this Mac has to start first.
  static let slack = 60

  /// Whether what was made at `date` is of this download.
  func covers(_ date: Date) -> Bool {
    let made = Int(date.timeIntervalSince1970.rounded(.down))
    return made >= began && made <= seen + (hasEnded ? 0 : Self.slack)
  }

  /// Strict, as the helper's word. The helper takes and refuses the same: a number
  /// that begins with 0 is none, because bash would read it as another.
  public init?(_ text: String) {
    func time(_ text: String?) -> Int32? {
      text.flatMap { $0.first == "0" || !$0.allSatisfy(\.isNumber) ? nil : Int32($0) }
    }
    guard let fields = HelperFile.fields(text), let build = fields["build"],
      let began = time(fields["began"]), let seen = time(fields["seen"]),
      let ended = fields["ended"], ["0", "1"].contains(ended)
    else { return nil }
    self.build = build
    self.began = Int(began)
    self.seen = Int(seen)
    hasEnded = ended == "1"
  }

  public static func look() -> OwnDownload? { look(PrepareRun.directory, owner: 0) }

  static func look(_ directory: String, owner: UInt32) -> OwnDownload? {
    HelperFile.read("\(directory)/download", owner: owner).flatMap(OwnDownload.init)
  }
}

/// A file the helper leaves: one `key=value` per line, `v=1` first, `whole=1` last.
private enum HelperFile {
  /// The text of the file at `path`, which has to be `owner`'s.
  static func read(_ path: String, owner: UInt32) -> String? {
    let file = open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
    guard file >= 0 else { return nil }
    let handle = FileHandle(fileDescriptor: file, closeOnDealloc: true)
    var info = stat()
    guard fstat(file, &info) == 0, info.st_mode & S_IFMT == S_IFREG, info.st_uid == owner,
      let data = try? handle.read(upToCount: 1025)
    else { return nil }
    return String(decoding: data, as: UTF8.self)
  }

  /// Nil for a text that is cut or odd.
  static func fields(_ text: String) -> [String: String]? {
    let lines = text.split(separator: "\n", omittingEmptySubsequences: false)
    guard text.utf8.count <= 1024, lines.count > 2, lines.first == "v=1",
      lines[lines.count - 2] == "whole=1", lines.last == ""
    else { return nil }
    var fields: [String: String] = [:]
    for line in lines.dropLast() {
      guard let equals = line.firstIndex(of: "="),
        line.utf8.allSatisfy({ (32...126).contains($0) }),
        fields.updateValue(String(line[line.index(after: equals)...]), forKey: String(line[..<equals]))
          == nil
      else { return nil }
    }
    return fields
  }
}

extension UpdateFacts {
  /// The helper's last run, unless another macOS was installed since.
  var prepareRun: PrepareRun? { lastRun.flatMap { $0.build == installedBuild ? $0 : nil } }

  /// Whether the helper works now.
  public var isPreparing: Bool {
    guard let run = prepareRun, run.phase.isUnderWay, run.boot == boot else { return false }
    return now.timeIntervalSince(run.changed) < PrepareRun.silence
  }

  /// Whether an install may be queued in this start.
  public var mayBeQueued: Bool {
    guard let run = prepareRun, run.boot == boot else { return false }
    return run.phase == .queued || run.phase == .unsure
  }

  /// Why the helper's last run did not come to its end; nil when it did, when it
  /// is still at it, or when there was none.
  var whyNotPrepared: String? {
    guard let run = prepareRun, !isPreparing, !mayBeQueued else { return nil }
    switch run.phase {
    case .done:
      guard files.readable, !files.isPrepareFinished, isOwn || run.boot == boot else { return nil }
      return "macOS reported no error, but the update is not completely prepared"
    case .stopped, .failed: return run.why ?? "no reason was given"
    case .password, .logout, .download, .queued, .unsure:
      return run.boot == boot
        ? "it gives no sign of life any more, and macOS may still be working on it"
        : "this Mac restarted or lost power meanwhile"
    }
  }
}

extension UpdatePlan {
  /// What the page says of the helper while it works, or may have queued an
  /// install.
  static func running(_ facts: UpdateFacts) -> (UpdateStepState, String)? {
    guard let run = facts.prepareRun, facts.isPreparing || facts.mayBeQueued else { return nil }
    let answer = facts.handOver.flatMap { $0.id == run.id ? $0 : nil }
    switch run.phase {
    case .password where answer?.hasGivenUp == true, .logout where answer?.hasGivenUp == true:
      return (
        .next,
        "Stambha's helper for \(run.label) was told to forget the password and end, because it took too long. It does that as soon as this Mac lets it. Nothing is downloaded."
      )
    case .password where answer != nil:
      return (
        .next,
        "Stambha's helper for \(run.label) was given your password. Once it says that it has it, you are logged out."
      )
    case .password:
      return (
        .next,
        "Stambha's helper for \(run.label) waits for your password, for 5 minutes at most. Answer the question about the download. If it is gone, click Stop."
      )
    case .logout:
      return (
        .next,
        "Log out now, with Log Out in the Apple menu: \(run.label) is downloaded once nobody is logged in. If you stay logged in for 10 minutes, nothing is downloaded."
      )
    case .download:
      return (
        .next,
        "macOS downloads and prepares \(run.label).\nDon't restart, log out or shut down until it is done. "
          + "The number may stand still just below 100 % for most of the time. " + noButtons
      )
    case .queued, .unsure:
      let why = run.why.map { "The download did not finish: \($0).\n" } ?? ""
      let what =
        why
        + (run.phase == .queued
        ? "macOS has queued the install of \(run.label), which Stambha did not ask for: it can start when you log out, restart or shut down."
        : run.isHandedOver
          ? "macOS may have taken \(run.label) over, because somebody was logged in at the screen. Then it goes on by itself, and can start the install when you log out, restart or shut down."
          : "macOS's log does not tell whether the install of \(run.label) is queued. If it is, it can start when you log out, restart or shut down.")
      if facts.files.isPrepareFinished {
        return (.attention, what + " Do none of these unless you want that. " + noWayBack)
      }
      // This app offers nothing until this start is over, so it has to say when
      // that is right.
      let until =
        run.isHandedOver
        ? "while Software Update in System Settings shows a download"
        : "before “Look Again” has asked macOS's log once more: a day after the log began, it can tell"
      return (
        .attention,
        what
          + " The update is not completely prepared yet, as far as this app sees. Don't restart, log out or shut down \(until). If this page still says the same after that, make a backup and restart: that ends the wait, and installs the update only if macOS has queued it after all."
      )
    case .done, .stopped, .failed: return nil
    }
  }
}

extension Confirmation {
  public static let stop = Confirmation(
    title: "Stop the download?",
    text:
      "Nothing is installed. What macOS has downloaded stays, and macOS may still work on it for a while.",
    action: "Stop")

  /// The first question, before anything starts: this app has no way to undo what
  /// it asks for. `notes` tell what macOS offers besides.
  public static func noWayBack(_ update: OfferedUpdate, notes: String? = nil) -> Confirmation {
    Confirmation(
      title: "Go on without a way back?",
      text: UpdatePlan.noWayBack
        + " The download and the prepare of \(update.name) (\(update.build)) already change this disk. If the install fails, this macOS may no longer start, and only a backup brings your files back. Make one first.\nStambha's own undo journal covers updates from Stambha's startup menu, and not this one. This app does not check beforehand whether Stambha knows the update's code."
        + (notes.map { "\n" + $0 } ?? ""),
      action: "Go On Without a Way Back")
  }

  /// With the question for the password.
  public static func prepare(_ update: OfferedUpdate) -> Confirmation {
    let size = update.size.map { " It has \($0) MB to download." } ?? ""
    return Confirmation(
      title: "Download and prepare \(update.name) (\(update.build))?",
      text:
        UpdatePlan.noWayBack
        + "\nSave your work: you are logged out, and macOS downloads and prepares the update.\(size) On the one PC it was timed on, that took 40 to 70 minutes for macOS 27.3.1. Stay logged out, and don't restart or shut down.\nNothing is installed. Open this app again after you log in: step 3 says how it went.\nmacOS takes an update only with the password of this Mac's owner, so Stambha asks for yours, hands it to macOS and keeps it nowhere. Answer within 5 minutes: Stambha's helper waits no longer.",
      action: "Download & Log Out")
  }

  /// Before the password goes to the helper, when the preflight had warnings.
  static func warnings(_ preflight: Preflight) -> Confirmation {
    let found = preflight.checks.filter { $0.status == .warning }
    return Confirmation(
      title: "Download in spite of \(found.count == 1 ? "a warning" : "\(found.count) warnings")?",
      text:
        "No check of the preflight failed, but it found this:\n"
        + found.map { "\($0.title): \($0.detail)" }.joined(separator: "\n")
        + "\nStambha's helper waits 5 minutes for the answer. Without one, nothing is downloaded.",
      action: "Go On")
  }
}
