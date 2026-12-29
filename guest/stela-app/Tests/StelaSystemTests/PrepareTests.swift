import Foundation
import XCTest

@testable import StelaSystem

/// The helper that downloads an update, run for real by bash with stand-ins for
/// macOS's tools, and what the page makes of its word.
final class PrepareTests: XCTestCase {
  static let id = PrepareRun.newID()
  static let secret = "pa'ss \"w\\ö$(rd)`%s"
  static let update = OfferedUpdate(label: "macOS 27.9-26E214")!
  static let user = "some.one-1"

  // MARK: The stand-ins

  /// One Mac: its files under `root`, its tools in `root/bin`.
  final class Mac {
    let root = NSTemporaryDirectory() + "stela-prepare-" + UUID().uuidString
    /// What stands for these paths of macOS.
    static let tools = [
      "/usr/sbin/softwareupdate", "/bin/launchctl", "/usr/bin/defaults",
      "/usr/bin/log", "/usr/bin/stat", "/usr/bin/sw_vers", "/usr/sbin/sysctl", "/bin/df",
      "/usr/bin/caffeinate", "/usr/bin/who", "/usr/sbin/nvram", "/bin/chmod", "/bin/mv", "/bin/ps",
      "/usr/bin/dscl", "/usr/sbin/diskutil", "/bin/sync",
    ]

    /// GNU's `date -r` wants a file.
    #if os(Linux)
      static let others = ["/bin/date"]
      static let setsList = "false"
      static let made = "-c %W"
    #else
      static let others: [String] = []
      static let setsList = "true"
      static let made = "-f %B"
    #endif

    init() throws {
      for part in ["bin", "run", "db", "log", "update"] {
        try FileManager.default.createDirectory(
          atPath: "\(root)/\(part)", withIntermediateDirectories: true)
      }
      let now = Int(Date().timeIntervalSince1970)
      try write("console", "root")
      try write("boot", "\(now - 600)")
      try write("log/install.log", "2026-01-01 10:00:00-05 a b\n2026-01-01 10:00:00-05 a Updates queued for later: []\n")
      try write("settings", "AutomaticDownload=0\n")
      try write("nvram", "")
      try tool("sysctl", #"""
        case "$2" in kern.boottime) echo "{ sec = $(cat "$R/boot"), usec = 1 } Thu" ;; *) echo BOOT-1 ;; esac
        """#)
      // The helper asks for the console as long as it waits. When the tests were
      // ended meanwhile nobody else would end it.
      try tool("stat", #"""
        [ "$2" = %B ] && exec /usr/bin/stat \#(Self.made) "$3"
        kill -0 \#(getpid()) 2>/dev/null || kill "$(cat "$R/loaded")"
        cat "$R/console"
        """#)
      try tool("sync", #"cp "$R/db/org.stela.Stela.prepare/download" "$R/synced""#)
      try tool("dscl", #"[ "$*" = ". -read /Users/someone GeneratedUID" ] && cat "$R/account" 2>/dev/null"#)
      try tool("diskutil", #"[ "$*" = "apfs listUsers /" ] && cat "$R/owners" 2>/dev/null"#)
      // The programs of this Mac, for the one question the scripts have.
      try tool("ps", #"[ "$*" = "-axww -o comm=" ] || exec /bin/ps "$@"; printf '/sbin/launchd\n/Applications/startosinstall helper\n'; cat "$R/programs" 2>/dev/null"#)
      try tool("who", #"[ "$(cat "$R/console")" = root ] || echo "x  console  Dec 24 10:00"; cat "$R/others" 2>/dev/null"#)
      try tool("sw_vers", "echo 26C91")
      try tool("df", #"printf 'h\n/dev/x 1 2 %s 4\n' "$(cat "$R/free" 2>/dev/null || echo 100)""#)
      try tool("defaults", #"sed -n "s/^$3=//p" "$R/settings" | grep . "#)
      try tool("nvram", #"grep "^$1" "$R/nvram" && exit 0; echo "nvram: Error getting variable - '$1': (iokit/common) data was not found"; exit 1"#)
      try tool("caffeinate", #"[ "$1 $2" = "-is -w" ] || exit; : > "$R/awake"; while kill -0 "$3" 2>/dev/null; do sleep 0.1; done; rm -f "$R/awake""#)
      // The header repeats the question, as `log` does.
      try write("unified", Self.line("start"))
      try tool("log", #"[ -e "$R/deaf" ] && exit 64; echo 'Filtering the log data using "process == \"softwareupdate\""'; cat "$R/unified""#)
      try tool("date", #"[ "$1" = -r ] || exec /bin/date "$@"; shift; t=$1; shift; exec /bin/date -d "@$t" "$@""#)
      // macOS sets the real list, for the one who runs the tests. Linux has no `+a`.
      try tool("chmod", #"""
        [ "$1" = +a ] || exec /bin/chmod "$@"
        echo "$2" >> "$R/acl"; \#(Self.setsList) || exit 0
        shift 2; exec /bin/chmod +a "user:$(id -un) allow write" "$@"
        """#)
      // Every word of the helper, with its time.
      try tool("mv", #"""
        /bin/mv "$@" || exit
        case "$3" in */state) echo "$(/bin/date +%T) says $(sed -n 's/^phase=//p; s/^why=//p' "$3" | tr '\n' ' ')" >> "$R/history" ;; esac
        """#)
      try tool("launchctl", #"""
        echo "$*" >> "$R/launchctl.log"
        case "$1" in
          print) [ -e "$R/loaded" ] || exit 113
            # The helper's last word, and it is out of the list.
            [ -e "$R/breath" ] && { mv "$R/breath" "$R/db/org.stela.Stela.prepare/state"; rm "$R/loaded"; exit 113; }
            echo "x = {"
            if [ -e "$R/unborn" ]; then printf '\truns = 0\n\tlast exit code = (never exited)\n'
            elif kill -0 "$(cat "$R/loaded")" 2>/dev/null; then printf '\truns = 1\n\tpid = 12\n'
            else printf '\truns = 1\n\tlast exit code = 1\n'; fi
            exit 0 ;;
          bootstrap) [ -e "$R/refuses" ] && { echo "Bootstrap failed: 5"; exit 5; }
            # As launchd does, it hands on nothing that is open.
            ( fd=3; while [ $fd -lt 100 ]; do eval "exec $fd>&-"; fd=$((fd + 1)); done
              while [ -e "$R/slow" ]; do sleep 0.05; done; [ -e "$R/dies" ] || [ -e "$R/vanishes" ] && exit 1
              exec env -i /bin/bash -p "$R/db/org.stela.Stela.prepare/run/helper" ) >> "$R/helper.out" 2>&1 < /dev/null & echo $! > "$R/loaded"; echo "$(/bin/date +%T) helper $! starts" >> "$R/history"
            [ -e "$R/vanishes" ] && rm "$R/loaded"; exit 0 ;;
          kill) kill -TERM "$(cat "$R/loaded" 2>/dev/null)" 2>/dev/null ;;
          bootout) echo "$(/bin/date +%T) helper $(cat "$R/loaded" 2>/dev/null) is taken out" >> "$R/history"
            p=$(cat "$R/loaded" 2>/dev/null)
            # Its own last command; or somebody else's, and then launchd tells it to
            # end and has it in the list until it has.
            if [ "$p" != $$ ] && kill -0 "$p" 2>/dev/null; then
              [ -e "$R/late" ] && { rm "$R/slow"; until [ -e "$R/db/org.stela.Stela.prepare/state" ]; do sleep 0.05; done; }
              [ -e "$R/stays" ] && exit
              kill "$p"; ( while kill -0 "$p"; do sleep 0.05; done; rm -f "$R/loaded" ) > /dev/null 2>&1 < /dev/null &
            else rm -f "$R/loaded"; fi ;;
        esac
        """#)
      // Takes the password as macOS's tool does, and then what `mode` says.
      try tool("softwareupdate", #"""
        printf '%s\n' "$@" > "$R/arguments"; env > "$R/environment"
        IFS= read -r line; printf %s "$line" > "$R/got"
        echo "$(/bin/date +%T) the tool has read $(($(wc -c < "$R/got"))) bytes" >> "$R/history"
        printf 'Downloading macOS 27.9\nDownloading: 12.34%%\rDownloading: 56.78%%\r'
        until [ -e "$R/go" ]; do sleep 0.1; done
        . "$R/mode"
        """#)
      try write("mode", "printf '\\nDownloaded: macOS 27.9\\n'; exit 0")
    }

    deinit {
      // A helper that still waits would do so without its files.
      if let helper, helper > 1 { kill(helper, SIGTERM) }
      try? FileManager.default.removeItem(atPath: root)
    }

    /// The number of the helper that launchd has.
    var helper: Int32? { Int32(read("loaded").trimmingCharacters(in: .newlines)) }

    /// Puts something the test does among the helper's words.
    func note(_ text: String) {
      let format = DateFormatter()
      format.locale = Locale(identifier: "en_US_POSIX")
      format.dateFormat = "HH:mm:ss"
      guard let file = fopen("\(root)/history", "a") else { return }
      fputs("\(format.string(from: Date())) test: \(text)\n", file)
      fclose(file)
    }

    /// All there is to know when something is wrong. The password is not in it.
    var story: String {
      let runs = helper.map { kill($0, 0) == 0 ? "\($0), runs" : "\($0), has ended" } ?? "none"
      return """

        --- helper: \(runs); pipe: \(FileManager.default.fileExists(atPath: pipe) ? "there" : "gone"); \
        the tool has \(read("got").utf8.count) of \(PrepareTests.secret.utf8.count) bytes
        --- history
        \(read("history"))--- the helper's own output
        \(read("helper.out"))--- launchctl
        \(read("launchctl.log"))--- state
        \(read("db/org.stela.Stela.prepare/state"))---
        """
    }

    struct WrongStep: Error {}

    /// One step of a test in which each needs the one before: the first that is
    /// wrong ends it, so that what follows can't hide it.
    func step(_ name: String, _ right: Bool, line: UInt = #line) throws {
      note("\(name): \(right ? "yes" : "NO")")
      guard !right else { return }
      XCTFail("WRONG STEP: \(name)\(story)", line: line)
      throw WrongStep()
    }

    /// Whether `done` comes true, in at most a minute.
    func soon(_ done: () -> Bool) -> Bool {
      let end = Date().addingTimeInterval(60)
      while !done() {
        if Date() > end { return false }
        usleep(100_000)
      }
      return true
    }

    /// What the unified log has of the tool.
    static func line(_ text: String) -> String {
      "2026-01-01 10:00:00.123 Df softwareupdate[123:abc] [com.apple.SoftwareUpdate:x] \(text)\n"
    }
    static let direct = line(
      "SUCommandLineTool: Users logged in: 0, notificationManagerInitiatedInstallSuccess: 0, calling SUMac directly")
    static let session = line("SUOSU: Added progress & completion handlers to SUMN")

    /// macOS queues an install now.
    func queue() throws {
      let format = DateFormatter()
      format.locale = Locale(identifier: "en_US_POSIX")
      format.dateFormat = "yyyy-MM-dd HH:mm:ssx"
      try write(
        "log/install.log",
        read("log/install.log") + format.string(from: Date())
          + " a Queued descriptor up for postlogout apply\n")
    }

    func write(_ name: String, _ text: String) throws {
      try text.write(toFile: "\(root)/\(name)", atomically: true, encoding: .utf8)
    }

    func read(_ name: String) -> String {
      (try? String(contentsOfFile: "\(root)/\(name)", encoding: .utf8)) ?? ""
    }

    private func tool(_ name: String, _ text: String) throws {
      try write("bin/\(name)", "#!/bin/bash\nR='\(root)'\n" + text + "\n")
      try FileManager.default.setAttributes(
        [.posixPermissions: 0o755], ofItemAtPath: "\(root)/bin/\(name)")
    }

    /// `script` with this Mac's paths in it.
    func here(_ script: String) -> String {
      var script = script
      for tool in Self.tools + Self.others {
        script = script.replacingOccurrences(
          of: tool + " ", with: "\(root)/bin/\((tool as NSString).lastPathComponent) ")
      }
      for (path, name) in [
        ("/private/var/db/", "db/"), ("/private/var/log/", "log/"),
        ("/Library/Managed Preferences", "managed"), (UpdateFiles.volume, "update"),
      ] { script = script.replacingOccurrences(of: path, with: "\(root)/\(name)") }
      return script
    }

    func bash(_ script: String) throws -> String {
      let process = Process()
      process.executableURL = URL(fileURLWithPath: "/bin/bash")
      process.arguments = ["-c", here(script)]
      let out = Pipe()
      process.standardOutput = out
      try process.run()
      // What the helper holds open does not count: it has its own output.
      let output = String(decoding: out.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
      process.waitUntilExit()
      return output
    }

    func start(_ pace: PrepareScript.Pace = quick) throws -> String {
      let script = try XCTUnwrap(
        PrepareScript.start(
          PrepareTests.update, id: PrepareTests.id, user: PrepareTests.user, build: "26C91",
          pace: pace))
      return try bash(script)
    }

    func remove(_ name: String) throws { try FileManager.default.removeItem(atPath: "\(root)/\(name)") }

    /// What a script beside the test has answered, nil until then.
    private final class Answer: @unchecked Sendable {
      private let lock = NSLock()
      private var text: String?
      func set(_ text: String) { lock.withLock { self.text = text } }
      func get() -> String? { lock.withLock { text } }
    }

    /// What macOS has prepared here, as the page sees it with the helper's words.
    func facts() throws -> UpdateFacts {
      var facts = UpdatePlanTests.facts()
      facts.installedBuild = "26C91"
      facts.lastRun = state
      facts.ownDownload = OwnDownload.look("\(root)/db/org.stela.Stela.prepare", owner: UInt32(getuid()))
      facts.files = UpdateFiles.look(root: try XCTUnwrap(UpdateFiles.physical("\(root)/update")))
      return facts
    }

    /// An update that is half prepared, by whoever it is.
    func half(_ name: String = "softwareupdate.1413.OxxggH") throws {
      try UpdateFilesTests.prepare("\(root)/update/\(name)")
    }

    /// The helper's note of the time macOS's tool worked for it.
    func own(_ began: Int, _ seen: Int, ended: Int = 1, build: String = "26C91") throws {
      try FileManager.default.createDirectory(
        atPath: "\(root)/db/org.stela.Stela.prepare", withIntermediateDirectories: true)
      try write("db/org.stela.Stela.prepare/download", PrepareTests.own(began, seen, ended: ended, build: build))
    }

    /// `start` beside the test, with the seconds of its wait from the file `clock`.
    /// Answers nil until it has ended.
    func startByClock() throws -> () -> String? {
      try write("clock", "0")
      var script = try XCTUnwrap(
        PrepareScript.start(
          PrepareTests.update, id: PrepareTests.id, user: PrepareTests.user, build: "26C91",
          pace: PrepareTests.quick))
      // The part of the administrator; the helper's comes before it.
      let own = try XCTUnwrap(script.range(of: "exec 2>&1\n", options: .backwards)).lowerBound
      // It ends in any case: a test that failed no longer sets the clock.
      let clock = "$([ $SECONDS -lt 300 ] && cat '\(root)/clock' || echo $((SECONDS * 9)))"
      script.replaceSubrange(
        own...,
        with: script[own...].replacingOccurrences(of: "$SECONDS", with: "SECONDS")
          .components(separatedBy: "SECONDS").joined(separator: clock))
      let answer = Answer()
      let text = script
      Thread.detachNewThread { answer.set((try? self.bash(text)) ?? "it did not run") }
      return { answer.get() }
    }

    /// Waits until the one who starts it has looked for the helper twice more.
    func looksAgain() -> Bool {
      let looks = { self.read("launchctl.log").components(separatedBy: "print system/org.stela.Stela.prepare").count }
      let before = looks()
      return soon { looks() >= before + 2 }
    }

    func leavesNothing(line: UInt = #line) throws {
      XCTAssertNil(helper, story, line: line)
      XCTAssertEqual(
        try FileManager.default.contentsOfDirectory(atPath: "\(root)/db/org.stela.Stela.prepare"), [], story, line: line)
    }

    var pipe: String { "\(root)/db/org.stela.Stela.prepare/run/password" }
    var state: PrepareRun? {
      PrepareRun.look("\(root)/db/org.stela.Stela.prepare", owner: UInt32(getuid()))
    }

    func give(_ text: String = PrepareTests.secret) -> Bool {
      let password = OwnerPassword(text)!
      return password.give(to: pipe, owner: UInt32(getuid()))
    }

    /// One look of the app's, `seconds` by its clock.
    func next(_ wait: inout HandOver, at seconds: TimeInterval) -> HandOver.Next {
      wait.next(at: seconds, directory: "\(root)/db/org.stela.Stela.prepare", owner: UInt32(getuid()))
    }

    /// Waits until the helper says one of `phases`.
    @discardableResult func wait(
      for phases: PrepareRun.Phase..., line: UInt = #line
    ) -> PrepareRun? {
      if soon({ state.map { phases.contains($0.phase) } == true }) { return state }
      XCTFail("still \(String(describing: state))\(story)", line: line)
      return state
    }

    /// Waits until launchd has nothing of the helper any more.
    func waitForTheEnd(line: UInt = #line) {
      XCTAssertTrue(soon { read("loaded").isEmpty }, story, line: line)
    }

    /// Waits until macOS's tool runs.
    func waitForTool(line: UInt = #line) {
      XCTAssertTrue(soon { !read("got").isEmpty }, "the tool has no password\(story)", line: line)
    }
  }

  /// The first two are limits that only the tests of these limits may reach, with
  /// a shorter one: on a loaded Mac one search through all processes took longer
  /// than the 4 seconds that `logout` once had here, and the helper gave up.
  static let quick = PrepareScript.Pace(password: 60, logout: 60, settle: 0, beat: 1, work: 60, tick: 0.1)

  /// Runs the cases side by side: most of their time is waiting. In threads of
  /// their own, because Dispatch's block the signals, and the scripts would
  /// inherit that.
  private func sideBySide<Case>(_ cases: [Case], _ body: @escaping (Case) throws -> Void) {
    let group = DispatchGroup()
    let places = DispatchSemaphore(value: 8)
    for (index, each) in cases.enumerated() {
      places.wait()
      group.enter()
      Thread.detachNewThread {
        do { try body(each) } catch { XCTFail("case \(index): \(error)") }
        places.signal()
        group.leave()
      }
    }
    group.wait()
  }

  /// Every process, by number: its arguments, and its environment where macOS
  /// shows it. What the helper exports is in the stand-in's `environment`, too.
  private func processes(_ mac: Mac) throws -> [Int32: String] {
    var found: [Int32: String] = [:]
    #if os(Linux)
      for name in try FileManager.default.contentsOfDirectory(atPath: "/proc") {
        guard let process = Int32(name) else { continue }
        // Foundation's own way to read stops at a file that changes meanwhile.
        var text: [UInt8] = []
        for part in ["cmdline", "environ"] {
          let file = open("/proc/\(name)/\(part)", O_RDONLY | O_CLOEXEC)
          guard file >= 0 else { continue }
          defer { close(file) }
          var bytes = [UInt8](repeating: 0, count: 65_536)
          while case let count = read(file, &bytes, bytes.count), count > 0 { text += bytes[..<count] }
          text.append(10)
        }
        found[process] = String(decoding: text, as: UTF8.self)
      }
    #else
      // The arguments alone as well, should `-E` ever not do. An argument with a
      // new line in it goes on in the next one.
      for options in ["-axww", "-axwwE"] {
        var process: Int32 = 0
        let output = try mac.bash("/bin/ps \(options) -o pid= -o command=")
        for line in output.split(separator: "\n") {
          let words = line.split(separator: " ", maxSplits: 1)
          if let number = words.first.flatMap({ Int32($0) }) { process = number }
          found[process, default: ""] += line + "\n"
        }
      }
    #endif
    found[getpid()] = nil
    return found
  }

  /// Every process and file that has the secret in it, but for what the
  /// stand-in was given. It proves first that it would see one: in the arguments
  /// of a process it starts, and that the helper is among those it looks at.
  private func leaks(_ mac: Mac, helperRuns: Bool = true, line: UInt = #line) throws -> [String] {
    let secret = Data(Self.secret.utf8)
    // `ps` may write some of the other characters in another way.
    let start = Self.secret.prefix(5)
    let control = Process()
    control.executableURL = URL(fileURLWithPath: "/bin/bash")
    control.arguments = ["-c", "echo; read -r; :", "stela-control " + Self.secret]
    let input = Pipe()
    control.standardInput = input
    let ready = Pipe()
    control.standardOutput = ready
    try control.run()
    // Its arguments are there once it speaks, not at once.
    _ = ready.fileHandleForReading.readData(ofLength: 1)
    let from = Date()
    var all = try processes(mac)
    mac.note(String(format: "looked at \(all.count) processes in %.1f s", Date().timeIntervalSince(from)))
    XCTAssertTrue(
      all[control.processIdentifier]?.contains("stela-control " + start) == true,
      "the control was not seen among \(all.count) processes", line: line)
    try input.fileHandleForWriting.close()
    control.waitUntilExit()
    all[control.processIdentifier] = nil
    if helperRuns {
      let helper = Int32(mac.read("loaded").trimmingCharacters(in: .newlines)) ?? 0
      XCTAssertTrue(
        all[helper]?.contains("\(mac.root)/db/org.stela.Stela.prepare/run/helper") == true,
        "the helper, \(helper), was not seen among \(all.count) processes\(mac.story)", line: line)
    }
    var found = all.filter { $0.value.contains(start) }.map { "process \($0.key)" }
    for case let name as String in FileManager.default.enumerator(atPath: mac.root)!
    where name != "got" {
      let path = "\(mac.root)/\(name)"
      let type = try? FileManager.default.attributesOfItem(atPath: path)[.type] as? FileAttributeType
      if type == .typeRegular, let data = FileManager.default.contents(atPath: path),
        data.range(of: secret) != nil
      { found.append(name) }
    }
    return found
  }

  // MARK: The helper

  func testItWaitsForTheLogoutAndPreparesTheOneUpdate() throws {
    let mac = try Mac()
    try mac.write("console", "someone")
    let answer = try mac.start()
    try mac.step("the helper starts: \(answer.dropLast())", answer == "started=1\n")
    try mac.step("it waits for the password", mac.state?.phase == .password)
    let mode = try FileManager.default.attributesOfItem(atPath: mac.pipe)[.posixPermissions]
    XCTAssertEqual((mode as? NSNumber)?.intValue, 0o600)
    XCTAssertEqual(mac.read("acl"), "user:\(Self.user) allow write\n")
    try mac.step("the pipe takes the password", mac.give())
    try mac.step(
      "the helper has read it whole and waits for the logout",
      mac.soon { mac.state?.phase != .password } && mac.state?.phase == .logout)

    XCTAssertEqual(mac.read("got"), "")
    XCTAssertEqual(try leaks(mac), [])
    // It keeps this Mac awake before the tool runs, and after it.
    XCTAssertTrue(FileManager.default.fileExists(atPath: mac.root + "/awake"))
    try mac.step("it still waits for the logout", mac.state?.phase == .logout)
    try mac.write("console", "root")
    try mac.step(
      "macOS's tool has a password after the logout",
      mac.soon { !mac.read("got").isEmpty || mac.state?.phase == .stopped } && !mac.read("got").isEmpty)
    try mac.step("it is the same, byte for byte", mac.soon { mac.read("got") == Self.secret })
    try mac.step("the pipe is gone", !FileManager.default.fileExists(atPath: mac.pipe))
    XCTAssertEqual(try leaks(mac), [])
    XCTAssertEqual(
      mac.read("arguments"),
      "--download\nmacOS 27.9-26E214\n--user\n\(Self.user)\n--stdinpass\n")
    try mac.step("it tells the percent", mac.soon { mac.state?.percent == 56 })
    // A second click while it works.
    let second = try mac.start()
    try mac.step(
      "a second click is refused: \(second.dropLast())",
      second == "error=a download is under way already\n")
    try mac.step("the download goes on", mac.state?.phase == .download)
    try mac.write("go", "")
    let end = mac.wait(for: .done, .failed, .queued, .unsure, .stopped)
    XCTAssertEqual(end?.phase, .done)
    XCTAssertNil(end?.why)
    sleep(1)
    XCTAssertTrue(FileManager.default.fileExists(atPath: mac.root + "/awake"))
    XCTAssertTrue(FileManager.default.fileExists(atPath: mac.root + "/loaded"))
    XCTAssertFalse(FileManager.default.fileExists(atPath: mac.pipe))
    try mac.write("console", "someone")
    try mac.step(
      "a login ends it",
      mac.soon { !FileManager.default.fileExists(atPath: mac.root + "/awake") && mac.helper == nil })
    XCTAssertEqual(try leaks(mac, helperRuns: false), [])
    XCTAssertFalse(FileManager.default.fileExists(atPath: mac.root + "/db/org.stela.Stela.prepare/run"))
  }

  /// In the app the pipe is root's, and only the access list lets the user write.
  /// Here both are the same user. So the mode takes every right from the owner,
  /// and what is left is the list's: writing, but not reading. Linux has no such
  /// list; there the mode leaves the right to write, and only the rest is tested.
  func testTheAccessListAloneLetsThePasswordInAndNotOut() throws {
    #if os(Linux)
      let left = "200"
    #else
      let left = "000"
    #endif
    let mac = try Mac()
    XCTAssertEqual(try mac.start(), "started=1\n")
    XCTAssertEqual(
      try mac.bash("/usr/bin/mkfifo -m 000 '\(mac.root)/closed' && /bin/chmod \(left) '\(mac.pipe)' && echo ok"), "ok\n")
    func refused(_ path: String, _ how: Int32) -> Bool {
      let file = open(path, how | O_NONBLOCK | O_CLOEXEC)
      if file >= 0 { close(file) }
      return file < 0 && errno == EACCES
    }
    // Root may do everything, and would prove nothing here.
    if getuid() != 0 {
      try mac.step("a pipe without a list refuses its owner", refused(mac.root + "/closed", O_WRONLY))
      try mac.step("the list does not let its user read", refused(mac.pipe, O_RDONLY))
    }
    try mac.step("the list lets its user write", mac.give())
    mac.waitForTool()
    try mac.step("the password is the same, byte for byte", mac.soon { mac.read("got") == Self.secret })
  }

  /// Whatever `check` finds stops it before the helper is there.
  func testNothingStartsUnlessEverythingIsAsItShould() throws {
    let format = DateFormatter()
    format.locale = Locale(identifier: "en_US_POSIX")
    format.dateFormat = "yyyy-MM-dd HH:mm:ssx"
    let recently = format.string(from: Date(timeIntervalSinceNow: -3000))
    let long = "2026-01-01 10:00:00-05 a Updates queued for later: []\n"
    let cases: [(String, String, String)] = [
      ("nvram", "boot-command\tupgrade", "enters an update"),
      ("settings", "AutomaticDownload=0\nAutomaticallyInstallMacOSUpdates=1\n", "Install macOS updates is on"),
      ("settings", "AutomaticDownload=0\nAutoUpdateRestartRequired=1\n", "Install macOS updates is on"),
      ("settings", "AutomaticDownload=1\n", "Download new updates when available is not off"),
      ("settings", "", "Download new updates when available is not off"),
      ("log/install.log", long + "\(recently) a Queued descriptor up for postlogout apply\n", "macOS queued an install"),
      ("log/install.log", long + "odd Queued descriptor up for postlogout apply\n", "macOS queued an install"),
      ("log/install.log", recently + " a Updates queued for later: []\n", "does not tell yet whether"),
      ("log/install.log", "", "does not tell yet whether"),
      ("log/install.log", long + "\(recently) a Updates queued for later: [x]\n", "macOS queued an install"),
      ("log/install.log", "2026-01-01 10:00:00-05 a\n", "does not tell yet whether"),
      ("free", "39", "only 39 GB"),
      ("programs", "/Applications/Install macOS.app/Contents/Resources/startosinstall\n", "full installer for macOS is open"),
      ("programs", "/Applications/Install macOS.app/Contents/MacOS/InstallAssistant_springboard\n", "full installer for macOS is open"),
      ("programs", "startosinstall\n", "full installer for macOS is open"),
    ]
    sideBySide(cases) { file, text, words in
      let mac = try Mac()
      try mac.write(file, text)
      let output = try mac.start()
      XCTAssertTrue(output.hasPrefix("error=") && output.contains(words), "\(file): \(output)")
      XCTAssertFalse(mac.read("launchctl.log").contains("bootstrap"), words)
      XCTAssertNil(mac.state, words)
    }
    let mac = try Mac()
    try FileManager.default.createDirectory(
      atPath: mac.root + "/managed/someone", withIntermediateDirectories: true)
    try mac.write("managed/someone/com.apple.SoftwareUpdate.plist", "")
    XCTAssertEqual(try mac.start(), "error=Software Update is managed on this Mac\n")
    try mac.bash("/bin/rm -r '\(mac.root)/managed'").isEmpty ? () : XCTFail()
    try mac.write("refuses", "")
    XCTAssertEqual(try mac.start(), "error=macOS did not start the helper: Bootstrap failed: 5\n")
    XCTAssertFalse(FileManager.default.fileExists(atPath: mac.root + "/db/org.stela.Stela.prepare/run"))
  }

  /// A Mac is so busy after a login that the helper's first word takes long. The
  /// seconds of the wait are the test's here.
  func testASlowHelperIsWaitedFor() throws {
    sideBySide([12, 40, 59]) { seconds in
      let mac = try Mac()
      // launchd may not even have started it.
      for file in ["slow", "unborn"] { try mac.write(file, "") }
      let answer = try mac.startByClock()
      try mac.step("it waits", mac.looksAgain())
      try mac.write("clock", "\(seconds)")
      try mac.step("it waits at \(seconds) s", mac.looksAgain() && answer() == nil)
      XCTAssertEqual(try mac.start(), "error=a download is under way already\n")
      try mac.remove("unborn")
      try mac.step("it waits for its word, too", mac.looksAgain() && answer() == nil)
      try mac.remove("slow")
      try mac.step("it has started", mac.soon { answer() != nil } && answer() == "started=1\n")
      XCTAssertEqual(mac.state?.phase, .password)
    }
  }

  /// The clock stands still, so none of these is waited for.
  func testAHelperThatEndsAtOnceIsNotWaitedFor() throws {
    sideBySide(["dies", "vanishes"]) { end in
      let mac = try Mac()
      try mac.write(end, "")
      let answer = try mac.startByClock()
      try mac.step("\(end): it answers", mac.soon { answer() != nil })
      XCTAssertEqual(answer(), "error=macOS started the helper, but it ended without a word\n")
      try mac.leavesNothing()
    }
    // One that said why it ended has been there.
    let mac = try Mac()
    try mac.write("slow", "")
    try mac.write("breath", "id=\(Self.id)\n")
    let answer = try mac.startByClock()
    try mac.step("its last word counts", mac.soon { answer() != nil } && answer() == "started=1\n")
  }

  /// What the app calls failed is gone when it says so, and has left no word.
  func testAHelperThatComesTooLateLeavesNothing() throws {
    sideBySide(["never", "late", "stays"]) { way in
      let mac = try Mac()
      try mac.write("slow", "")
      try mac.write(way, "")
      let answer = try mac.startByClock()
      try mac.step("\(way): it waits", mac.looksAgain())
      let helper = try XCTUnwrap(mac.helper)
      try mac.write("clock", "60")
      if way == "stays" {
        try mac.step("it is told to end", mac.soon { mac.read("launchctl.log").contains("bootout") })
        try mac.step("its end is waited for", mac.looksAgain() && answer() == nil && mac.helper == helper)
        try mac.write("clock", "100")
        try mac.step("not for ever", mac.soon { answer() != nil })
        XCTAssertTrue(answer()?.contains("macOS has not ended it yet") == true, answer() ?? "")
        XCTAssertNil(mac.state)
        // Its pipe is gone, so when it does begin it ends.
        try mac.remove("slow")
        try mac.step("it ends by itself", mac.soon { kill(helper, 0) != 0 })
        return
      }
      try mac.step("\(way): it answers", mac.soon { answer() != nil })
      XCTAssertTrue(answer()?.hasPrefix("error=the helper gave no sign of life in 60 seconds") == true, answer() ?? "")
      XCTAssertNotEqual(kill(helper, 0), 0, mac.story)
      try mac.leavesNothing()
      XCTAssertEqual(mac.read("history").contains("says password"), way == "late", mac.story)
      // And the next click works.
      for file in ["slow", way] { try? mac.remove(file) }
      XCTAssertEqual(try mac.start(), "started=1\n", mac.story)
    }
  }

  /// The same looks once more, after the logout.
  func testWhatChangedDuringTheLogoutStopsIt() throws {
    sideBySide([
      ("settings", "AutomaticDownload=1\n", "Download new updates"),
      ("free", "39", "only 39 GB"),
      ("programs", "/x/startosinstall\n", "full installer for macOS is open"),
    ]) { file, text, words in
      let mac = try Mac()
      try mac.write("console", "someone")
      XCTAssertEqual(try mac.start(), "started=1\n")
      XCTAssertTrue(mac.give())
      mac.wait(for: .logout)
      try mac.write(file, text)
      try mac.write("console", "root")
      let end = mac.wait(for: .stopped, .failed, .done)
      XCTAssertEqual(end?.phase, .stopped)
      XCTAssertTrue(end?.why?.contains(words) == true, "\(end?.why ?? "")")
      XCTAssertEqual(mac.read("arguments"), "")
    }
  }

  func testWithoutPasswordOrLogoutNothingIsDownloaded() throws {
    let mac = try Mac()
    try mac.write("console", "someone")
    var short = Self.quick
    short.password = 1
    XCTAssertEqual(try mac.start(short), "started=1\n")
    let run = mac.wait(for: .stopped)
    XCTAssertEqual(run?.why, PrepareRun.late)
    XCTAssertEqual(PrepareRun.whyNotWaiting(run, for: Self.id), "You took longer than 5 minutes, so nothing was downloaded.")
    XCTAssertEqual(PrepareScript.Pace().password, 300)
    mac.waitForTheEnd()
    short = Self.quick
    short.logout = 1
    XCTAssertEqual(try mac.start(short), "started=1\n")
    XCTAssertTrue(mac.give())
    XCTAssertEqual(mac.wait(for: .stopped)?.why, "somebody stayed logged in at the screen")
    XCTAssertEqual(mac.read("arguments"), "")
  }

  /// macOS looks for a login once. One before that gives the update to the
  /// agent of the one who logged in, and that goes on without macOS's tool.
  func testALoginStopsItUnlessMacOSHasBegunByItself() throws {
    let mac = try Mac()
    try mac.write("unified", Mac.direct)
    XCTAssertEqual(try mac.start(), "started=1\n")
    XCTAssertTrue(mac.give())
    mac.waitForTool()
    // It looks at each beat, before it says the percent, and remembers.
    for _ in 0..<200 where mac.state?.percent != 56 { usleep(100_000) }
    XCTAssertEqual(mac.state?.percent, 56)
    try mac.write("deaf", "")
    try mac.write("console", "someone")
    // Two more beats: it has seen the login, and goes on.
    var seen = Set<Date>()
    try mac.step(
      "it goes on after the login",
      mac.soon {
        if let state = mac.state { seen.insert(state.changed) }
        return seen.count > 3
      })
    XCTAssertEqual(mac.state?.phase, .download)
    try mac.write("go", "")
    XCTAssertEqual(mac.wait(for: .done, .stopped, .failed, .unsure)?.phase, .done)
  }

  /// What is known after a login that came too early: only a log that answers
  /// and has neither way in it says that nothing was handed over.
  func testALoginThatMacOSSawIsNotCalledStopped() throws {
    let cases: [(String, String?, PrepareRun.Phase, Bool)] = [
      ("nothing yet", Mac.line("x"), .stopped, false),
      ("by itself", Mac.direct, .stopped, false),
      ("handed over", Mac.session, .unsure, true),
      ("an attempt, then by itself", Mac.session + Mac.direct, .unsure, true),
      ("another line", Mac.line("x, Users logged in: 1"), .unsure, true),
      ("nothing of the tool", "", .unsure, true), ("no answer", nil, .unsure, true),
    ]
    var slow = Self.quick
    slow.beat = 30
    let pace = slow
    sideBySide(cases) { what, log, phase, over in
      let mac = try Mac()
      XCTAssertEqual(try mac.start(pace), "started=1\n")
      XCTAssertTrue(mac.give())
      mac.waitForTool()
      if let log { try mac.write("unified", log) } else { try mac.write("deaf", "") }
      try mac.write("console", "someone")
      let end = mac.wait(for: .done, .stopped, .failed, .queued, .unsure)
      XCTAssertEqual(end?.phase, phase, what)
      XCTAssertEqual(end?.isHandedOver, over, what)
      XCTAssertEqual(try mac.bash("/usr/bin/pgrep -f '\(mac.root)/bin/softwareupdat[e]'"), "", what)
    }
    // Without a login the log only has to say that nothing was handed over.
    sideBySide([(Mac.session, PrepareRun.Phase.unsure), (Mac.line("x"), .done)]) { log, phase in
      let mac = try Mac()
      try mac.write("unified", log)
      try mac.write("go", "")
      XCTAssertEqual(try mac.start(), "started=1\n")
      XCTAssertTrue(mac.give())
      XCTAssertEqual(mac.wait(for: .done, .stopped, .failed, .queued, .unsure)?.phase, phase)
    }
  }

  /// "Look Again" as root: it finds a queue that came later, and clears only
  /// what the log can clear.
  func testLookingAgainFindsAQueueThatCameLater() throws {
    let mac = try Mac()
    XCTAssertEqual(
      try mac.bash(PrepareScript.again), "error=there is nothing to look at any more\n")
    XCTAssertEqual(try mac.start(), "started=1\n")
    XCTAssertEqual(
      try mac.bash(PrepareScript.again), "error=there is nothing to look at any more\n")
    XCTAssertTrue(mac.give())
    mac.waitForTool()
    try mac.write("unified", Mac.session)
    try mac.write("console", "someone")
    XCTAssertEqual(mac.wait(for: .unsure, .stopped, .done)?.phase, .unsure)
    // Nothing yet, but macOS's agent may still have it.
    XCTAssertEqual(try mac.bash(PrepareScript.again), "looked=1\n")
    XCTAssertEqual(mac.state?.phase, .unsure)
    XCTAssertEqual(mac.state?.isHandedOver, true)
    try mac.queue()
    XCTAssertEqual(try mac.bash(PrepareScript.again), "looked=1\n")
    XCTAssertEqual(mac.state?.phase, .queued)
    XCTAssertEqual(mac.state?.label, "macOS 27.9-26E214")
    // Another start of macOS: no longer what this is about.
    try mac.write("db/org.stela.Stela.prepare/state", mac.read("db/org.stela.Stela.prepare/state").replacingOccurrences(of: "BOOT-1", with: "BOOT-0"))
    XCTAssertEqual(
      try mac.bash(PrepareScript.again), "error=there is nothing to look at any more\n")

    let log = try Mac()
    let whole = log.read("log/install.log")
    try log.write("mode", ": > \"$R/log/install.log\"; echo Failed to authenticate; exit 1")
    try log.write("go", "")
    XCTAssertEqual(try log.start(), "started=1\n")
    XCTAssertTrue(log.give())
    XCTAssertEqual(log.wait(for: .unsure, .failed, .queued)?.phase, .unsure)
    XCTAssertEqual(try log.bash(PrepareScript.again), "looked=1\n")
    XCTAssertEqual(log.state?.phase, .unsure)
    try log.write("log/install.log", whole)
    XCTAssertEqual(try log.bash(PrepareScript.again), "looked=1\n")
    XCTAssertEqual(log.state?.phase, .failed)
    XCTAssertEqual(log.state?.why, "macOS did not take the password")
  }

  /// As macOS wrote it when 27.3.1 was installed, without most of the
  /// fields: `seconds` ago, for `builds`.
  static func queued(_ seconds: TimeInterval, _ builds: String..., end: String = "\t)\n") -> String {
    let entries = builds.map { build in
      #"\#t    "SUMacControllerDescriptor:\n  humanReadableUpdateName: macOS 27.3.1\n  updateUUID: 9BD6\n  productBuildVersion: \#(build)\n  restoreVersion: 26.3.91.0.0,0\n  prerequisiteBuild: 26C62\n  splatComboProductBuildVersion: (null)\n  sfrProductBuildVersion: \#(build)\n  updateBrainBuildVersion: \#(build)\n  associatedDescriptor: macOS 27.3.1 \#(build) (Customer)\n  secondarySFRDescriptor: (null)\n""#
    }
    return logged(seconds, "softwareupdated[295]: SUOSUServiceDaemon: Queued descriptor up for postlogout apply: (")
      + entries.joined(separator: ",\n") + "\n" + end
      + logged(seconds, "softwareupdated[295]: SUOSUServiceDaemon: Queued overrides up for postlogout: (null)")
  }

  /// softwareupdated's word at each start of macOS.
  static func started(_ seconds: TimeInterval, from: String, to: String, by: String = "softwareupdated[308]:") -> String {
    logged(seconds, "\(by) Previous System Version : 27.3 (\(from)), Current System Version : 27.3.1 (\(to))")
  }

  static func logged(_ seconds: TimeInterval, _ text: String) -> String {
    let format = DateFormatter()
    format.locale = Locale(identifier: "en_US_POSIX")
    format.dateFormat = "yyyy-MM-dd HH:mm:ssx"
    return "\(format.string(from: Date(timeIntervalSinceNow: -seconds))) Mac \(text)\n"
  }

  /// The line of a queued install stays in the log when the install is done.
  /// 26C91 runs, and macOS started 10 minutes ago.
  func testAQueuedInstallCountsUntilItWasCarriedOut() throws {
    let whole = try Mac().read("log/install.log")
    let look = PrepareScript.queue + "is_queued; echo $?"
    let done = Self.started(590, from: "26C62", to: "26C91")
    let asked = Self.queued(1800, "26C91")
    let cases: [(String, String, String)] = [
      ("carried out", asked + done, "1"),
      ("carried out, and started again since", asked + Self.started(1000, from: "26C62", to: "26C91") + Self.started(590, from: "26C91", to: "26C91"), "1"),
      ("asked for twice, then carried out", Self.queued(1900, "26C91") + asked + done, "1"),
      ("not installed, not restarted", asked, "0"),
      ("not installed at the restart, or cancelled", asked + Self.started(590, from: "26C91", to: "26C91"), "0"),
      ("another build queued", Self.queued(1800, "26C99") + done, "0"),
      ("installed, then restored", Self.queued(1800, "26C99") + Self.started(1000, from: "26C91", to: "26C99") + Self.started(590, from: "26C99", to: "26C91"), "0"),
      ("installed before it was queued", Self.started(1900, from: "26C62", to: "26C91") + asked, "0"),
      ("queued again since", asked + done + Self.queued(100, "26C91"), "0"),
      ("another one queued since", asked + done + Self.queued(100, "26C99"), "0"),
      ("another one with it", Self.queued(1800, "26C91", "26C99") + done, "0"),
      ("with another one before it", Self.queued(1800, "26C99", "26C91") + done, "0"),
      ("the change is older by its time", asked + Self.started(1900, from: "26C62", to: "26C91"), "0"),
      ("the list has no end", Self.queued(1800, "26C91", end: "") + done, "0"),
      ("no build in the list", asked.replacingOccurrences(of: "  productBuildVersion", with: "  productBuild") + done, "0"),
      ("no list", Self.logged(1800, "softwareupdated[295]: Queued descriptor up for postlogout apply") + done, "0"),
      ("something unknown with it", asked.replacingOccurrences(of: "\t)\n", with: "\t    \"SUOther:\\n  build: 26C99\"\n\t)\n") + done, "0"),
      ("something with it that is no descriptor", asked.replacingOccurrences(of: "\t)\n", with: "\t    ,<SURemote 0x1>\n\t)\n") + done, "0"),
      ("no time", "x" + asked + done, "0"),
      ("the change by another process", asked + Self.started(590, from: "26C62", to: "26C91", by: "logger[1]: softwareupdated[308]:"), "0"),
      ("the change is cut", asked + done.replacingOccurrences(of: "(26C62)", with: ""), "0"),
      ("the log begins after an older one may have been queued", asked + done, "2"),
    ]
    sideBySide(cases) { what, lines, answer in
      let mac = try Mac()
      try mac.write("log/install.log", (answer == "2" ? Self.logged(2000, "a Updates queued for later: []") : whole) + lines)
      XCTAssertEqual(try mac.bash(look), answer + "\n", what)
    }
    // It was queued in this start, whatever the log says after it.
    let mac = try Mac()
    try mac.write("log/install.log", whole + asked + done)
    try mac.write("boot", "\(Int(Date().timeIntervalSince1970) - 2000)")
    XCTAssertEqual(try mac.bash(look), "0\n")
    try mac.write("boot", "\(Int(Date().timeIntervalSince1970) - 600)")
    XCTAssertEqual(try mac.start(), "started=1\n")
    // The same with a beta as the one that runs, and as the one before it.
    sideBySide([("26C91", "26E5214h"), ("26E5214h", "26E5220a"), ("26E5220a", "26E220")]) { from, to in
      let beta = try Mac()
      try beta.write("bin/sw_vers", beta.read("bin/sw_vers").replacingOccurrences(of: "26C91", with: to))
      try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: beta.root + "/bin/sw_vers")
      for (lines, answer) in [
        (Self.queued(1800, to) + Self.started(590, from: from, to: to), "1"),
        (Self.queued(1800, to), "0"), (Self.queued(1800, to) + Self.started(590, from: from, to: from), "0"),
        (Self.queued(1800, to) + Self.started(590, from: from, to: to) + Self.queued(100, "26F5040a"), "0"),
      ] {
        try beta.write("log/install.log", whole + lines)
        XCTAssertEqual(try beta.bash(look), answer + "\n", to)
      }
      // And all of a download, with a beta's label.
      try beta.write("log/install.log", whole)
      let label = "macOS 27.5 Beta 2-26F5040a"
      let script = try XCTUnwrap(
        PrepareScript.start(
          try XCTUnwrap(OfferedUpdate(label: label)), id: Self.id, user: Self.user, build: to, pace: Self.quick))
      XCTAssertEqual(try beta.bash(script), "started=1\n")
      XCTAssertTrue(beta.give())
      try beta.write("go", "")
      let end = beta.wait(for: .done, .failed, .queued, .unsure, .stopped)
      XCTAssertEqual(end?.phase, .done)
      XCTAssertEqual(end?.label, label)
      XCTAssertEqual(end?.build, to)
      XCTAssertTrue(beta.read("arguments").contains(label))
    }
    // An old macOS that was restored does not have what is in the log.
    try mac.write("bin/sw_vers", mac.read("bin/sw_vers").replacingOccurrences(of: "26C91", with: "26C62"))
    try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: mac.root + "/bin/sw_vers")
    XCTAssertEqual(try mac.bash(look), "0\n")
  }

  /// The page takes a helper that says nothing for three minutes for dead.
  func testItGivesSignsOfLifeWhileItWaitsForTheLogout() throws {
    let mac = try Mac()
    try mac.write("console", "someone")
    var pace = Self.quick
    pace.logout = 20
    XCTAssertEqual(try mac.start(pace), "started=1\n")
    XCTAssertTrue(mac.give())
    var seen = Set([try XCTUnwrap(mac.wait(for: .logout)).changed])
    while seen.count < 3, let state = mac.state, state.phase == .logout {
      seen.insert(state.changed)
      usleep(100_000)
    }
    XCTAssertEqual(seen.count, 3)
  }

  func testAPasswordHasToArriveWhole() throws {
    let why = "the password did not arrive whole"
    sideBySide(["6:secre\n", "secret\n", "\n"]) { line in
      let mac = try Mac()
      XCTAssertEqual(try mac.start(), "started=1\n")
      let pipe = try XCTUnwrap(FileHandle(forWritingAtPath: mac.pipe))
      try pipe.write(contentsOf: Data(line.utf8))
      try pipe.close()
      XCTAssertEqual(mac.wait(for: .stopped, .done, .failed)?.why, why, line)
      XCTAssertEqual(mac.read("arguments"), "")
    }
  }

  func testHowMacOSsToolEndsIsTold() throws {
    let queue = "echo \"$(date '+%Y-%m-%d %H:%M:%S%z') a Queued descriptor up for postlogout apply\" >> \"$R/log/install.log\"; "
    sideBySide([
      ("echo Failed to authenticate; exit 1", PrepareRun.Phase.failed, "macOS did not take the password"),
      ("printf '\\nFailed to download & prepare update: a\\tb\\303\\266\\n'; exit 1", .failed,
        "macOS ended it with 1: Failed to download & prepare update: ab"),
      ("exit 0", .failed, "macOS ended it with 0: Downloading: 56.78%"),
      (queue + "echo Downloaded: x; exit 0", .queued, nil), (queue + "exit 1", .queued, "macOS ended it with 1: Downloading: 56.78%"),
      ("echo \"a Updates queued for later: [y]\" >> \"$R/log/install.log\"; echo Downloaded: x", .queued, nil),
      (": > \"$R/log/install.log\"; echo Downloaded: x", .unsure, nil),
    ] as [(String, PrepareRun.Phase, String?)]) { mode, phase, why in
      let mac = try Mac()
      try mac.write("mode", mode)
      try mac.write("go", "")
      XCTAssertEqual(try mac.start(), "started=1\n")
      XCTAssertTrue(mac.give())
      let end = mac.wait(for: .done, .queued, .unsure, .stopped, .failed)
      XCTAssertEqual(end?.phase, phase, mode)
      XCTAssertEqual(end?.why, why, mode)
    }
  }

  func testStopEndsMacOSsToolToo() throws {
    let mac = try Mac()
    XCTAssertEqual(try mac.bash(PrepareScript.stop), "error=nothing is under way\n")
    // While it waits for the password, too.
    var patient = Self.quick
    patient.password = 40
    XCTAssertEqual(try mac.start(patient), "started=1\n")
    let asked = Date()
    XCTAssertEqual(try mac.bash(PrepareScript.stop), "stopped=1\n")
    XCTAssertLessThan(Date().timeIntervalSince(asked), 5)
    XCTAssertEqual(mac.state?.why, "it was stopped")
    mac.waitForTheEnd()
    XCTAssertEqual(try mac.start(), "started=1\n")
    XCTAssertTrue(mac.give())
    mac.waitForTool()
    XCTAssertEqual(try mac.bash(PrepareScript.stop), "stopped=1\n")
    XCTAssertEqual(mac.state?.phase, .stopped)
    XCTAssertEqual(mac.state?.why, "it was stopped, or this Mac was shut down")
    XCTAssertEqual(try mac.bash("/usr/bin/pgrep -f '\(mac.root)/bin/softwareupdat[e]'"), "")
    let slow = try Mac()
    var pace = Self.quick
    pace.work = 1
    XCTAssertEqual(try slow.start(pace), "started=1\n")
    XCTAssertTrue(slow.give())
    XCTAssertEqual(slow.wait(for: .failed)?.why, "macOS took too long")
  }

  /// The scripts neither install nor restart, and take nothing that is not in form.
  func testTheScriptsDoOnlyWhatTheySay() throws {
    func script(
      user: String = Self.user, build: String = "26C91", id: String = Self.id
    ) -> String? {
      PrepareScript.start(Self.update, id: id, user: user, build: build)
    }
    let text = try XCTUnwrap(script())
    let early = try XCTUnwrap(PrepareScript.early(build: "26C91"))
    XCTAssertNil(PrepareScript.early(build: "x"))
    // All it writes lies where only root can: nothing is handed to the user, and
    // nothing is taken from a directory that others write to. The one path with
    // Users in it is an account's in macOS's directory service.
    let probe = AdministratorScript.probe.replacingOccurrences(of: "dscl . -read \"/Users/$name\"", with: "")
    for text in [text, early, PrepareScript.stop, PrepareScript.again, probe] {
      for word in ["chown", "chgrp", "/tmp", "/Users/", "TMPDIR", "HOME"] {
        XCTAssertFalse(text.contains(word), word)
      }
    }
    // The user runs this one, and it only looks.
    for word in ["/usr/sbin/softwareupdate ", "launchctl", "/bin/rm", "/bin/mv", "mkdir", "> \""] {
      XCTAssertFalse(early.contains(word), word)
    }
    for word in ["--install", "-i ", "--restart", "-R ", "shutdown", "reboot", "aevt", "/Library/LaunchDaemons/"] {
      XCTAssertFalse(text.contains(word), word)
    }
    XCTAssertEqual(text.components(separatedBy: "/usr/sbin/softwareupdate ").count, 2)
    XCTAssertTrue(text.contains("/usr/sbin/softwareupdate --download \"$label\" --user \"$user\" --stdinpass"))
    // Nor does the password have a name in the app's half.
    XCTAssertFalse(text.contains("export"))
    for user in ["", "root", "-x", "a b", "a'b", "a$b", "ö"] { XCTAssertNil(script(user: user), user) }
    XCTAssertNil(script(build: "x"))
    XCTAssertNil(script(id: "x"))
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/bin/bash")
    process.arguments = ["-n", "-c", text]
    try process.run()
    process.waitUntilExit()
    XCTAssertEqual(process.terminationStatus, 0)
  }

  /// A preflight's answer in place of the real probe, which would look at this
  /// Mac's own disks. That one is run in PreflightTests.
  private func script(_ probe: String, _ pace: PrepareScript.Pace = quick, _ update: OfferedUpdate = update) throws -> String {
    let start = try XCTUnwrap(
      PrepareScript.start(update, id: Self.id, user: Self.user, build: "26C91", pace: pace))
    let whole = PrepareScript.withPreflight(start)
    XCTAssertTrue(whole.hasSuffix(start))
    XCTAssertEqual(whole.components(separatedBy: AdministratorScript.probe).count, 2)
    return whole.replacingOccurrences(of: AdministratorScript.probe, with: probe)
  }

  /// The probe first, then the check and the helper, whose time begins there.
  func testThePreflightRunsFirstAndInTheSameScript() throws {
    let mac = try Mac()
    var pace = Self.quick
    pace.password = 3
    let output = try mac.bash(try script("sleep 4; cat '\(mac.root)/db/org.stela.Stela.prepare/state' 2>/dev/null\necho a=1\necho error=x", pace))
    let (facts, said) = PrepareScript.parts(output)
    XCTAssertEqual(facts?.values, ["a": "1", "error": "x"])
    XCTAssertEqual(said, "started=1")
    XCTAssertTrue(mac.give())
    mac.waitForTool()
    XCTAssertEqual(mac.read("got"), Self.secret)
    // Whatever is cut off, there are no facts, but the helper's start is seen.
    for length in 0..<output.count {
      let (facts, _) = PrepareScript.parts(String(output.prefix(length)))
      XCTAssertTrue(facts == nil || facts?.values == ["a": "1", "error": "x"], "\(length)")
    }
    for odd in ["x\n" + output, output + "preflight.end=1\n", "started=1\n", ""] {
      XCTAssertNil(PrepareScript.parts(odd).preflight, odd)
    }
  }

  func testWithoutAWholePreflightNoHelperStarts() throws {
    let mac = try Mac()
    let output = try mac.bash(script("echo a=1; exit 3"))
    let (facts, said) = PrepareScript.parts(output)
    XCTAssertNil(facts)
    XCTAssertEqual(PrepareAnswer(said, nil), .notStarted("The preflight did not finish, so nothing is downloaded. Try again."))
    XCTAssertEqual(mac.read("launchctl.log"), "")
    // The check comes after it, and its word is not the probe's.
    try mac.write("free", "39")
    let late = PrepareScript.parts(try mac.bash(script("echo a=1; echo started=1")))
    XCTAssertEqual(late.preflight?.values, ["a": "1", "started": "1"])
    XCTAssertEqual(
      PrepareAnswer(late.said, Self.preflight(.pass)), .notStarted("Only 39 GB are free, and 40 are needed."))
    XCTAssertFalse(mac.read("launchctl.log").contains("bootstrap"))
  }

  /// A helper on a Mac so busy that it does not run at all for a while.
  private func freeze(_ mac: Mac) throws -> Int32 {
    let helper = try XCTUnwrap(mac.helper)
    XCTAssertEqual(kill(helper, SIGSTOP), 0)
    return helper
  }

  /// The app logs out on the answer, however late in the minute it comes.
  func testASlowAnswerToThePasswordIsWaitedFor() throws {
    sideBySide([0, 12, 40, 59.9]) { seconds in
      let mac = try Mac()
      try mac.write("console", "someone")
      XCTAssertEqual(try mac.start(), "started=1\n")
      let helper = try self.freeze(mac)
      defer { kill(helper, SIGCONT) }
      var wait = HandOver(Self.id, at: 1000)
      XCTAssertTrue(mac.give())
      XCTAssertEqual(mac.next(&wait, at: 1000), .wait)
      XCTAssertEqual(mac.next(&wait, at: 1000 + seconds), .wait)
      kill(helper, SIGCONT)
      try mac.step("it answers at \(seconds) s", mac.soon { mac.next(&wait, at: 1000 + seconds) == .logOut })
      // Also when the app looks again only after the time is up.
      XCTAssertEqual(mac.next(&wait, at: 2000), .logOut)
      XCTAssertFalse(wait.hasGivenUp)
      try mac.write("console", "root")
      mac.waitForTool()
      XCTAssertEqual(mac.read("got"), Self.secret)
    }
  }

  /// The clock stands still, so none of these is waited for.
  func testAHelperThatIsGoneIsNotWaitedForToAnswer() throws {
    let mac = try Mac()
    try mac.write("console", "someone")
    XCTAssertEqual(try mac.start(), "started=1\n")
    var wait = HandOver(Self.id, at: 0)
    let helper = try freeze(mac)
    XCTAssertTrue(mac.give())
    XCTAssertEqual(mac.next(&wait, at: 0), .wait)
    kill(helper, SIGKILL)
    try mac.step("it is seen", mac.soon { mac.next(&wait, at: 0) != .wait })
    guard case .over(let why) = mac.next(&wait, at: 0) else { return XCTFail() }
    XCTAssertTrue(why.contains("ended without a word"), why)
    // One that says why it ended.
    try mac.write("db/org.stela.Stela.prepare/state", Self.word("stopped", why: "x"))
    XCTAssertEqual(mac.next(&wait, at: 0), .over("The helper ended. Step 3 says why."))
    for word in ["", Self.word("logout").replacingOccurrences(of: Self.id, with: String(repeating: "0", count: 32))] {
      try mac.write("db/org.stela.Stela.prepare/state", word)
      guard case .over(let why) = mac.next(&wait, at: 0) else { return XCTFail(word) }
      XCTAssertTrue(why.contains("is gone"), why)
    }
    XCTAssertFalse(wait.hasGivenUp)
  }

  /// Once the app has said that it gave up, the helper downloads nothing, whatever it
  /// was at and however soon the logout comes, and it has no password any more.
  func testAnAnswerThatComesTooLateDownloadsNothing() throws {
    for way in ["before it reads", "after its answer", "just before the logout"] {
      let mac = try Mac()
      try mac.write("console", "someone")
      // One word of it at a time, so that none is under way while it is frozen.
      var pace = Self.quick
      pace.beat = 30
      XCTAssertEqual(try mac.start(pace), "started=1\n")
      var wait = HandOver(Self.id, at: 0)
      if way == "before it reads" { _ = try freeze(mac) }
      let helper = try XCTUnwrap(mac.helper)
      defer { kill(helper, SIGCONT) }
      XCTAssertTrue(mac.give())
      let word = mac.read("db/org.stela.Stela.prepare/state")
      XCTAssertTrue(word.contains("phase=password"), word)
      if way != "before it reads" {
        mac.wait(for: .logout)
        try mac.step("its answer is written down", mac.soon { mac.read("history").contains("says logout") })
        _ = try freeze(mac)
        // What the app read a moment before.
        try mac.write("db/org.stela.Stela.prepare/state", word)
      }
      if way == "just before the logout" { try mac.write("console", "root") }
      guard case .over(let why) = mac.next(&wait, at: 60) else { return XCTFail(way) }
      XCTAssertTrue(why.hasPrefix("The helper did not say within 60 seconds"), why)
      XCTAssertTrue(wait.hasGivenUp)
      // The page says no more that the logout is all it waits for.
      for phase in ["password", "logout"] {
        var facts = UpdatePlanTests.facts(Self.word(phase))
        facts.handOver = wait
        XCTAssertTrue(UpdatePlan(facts)[.prepare]!.text.contains("was told to forget the password"), phase)
      }
      // The user logs out right after that, before the helper gets on.
      try mac.write("console", "root")
      kill(helper, SIGCONT)
      try mac.step("\(way): it ends", mac.soon { mac.state?.phase == .stopped })
      XCTAssertEqual(mac.state?.why, PrepareRun.unanswered)
      if way == "before it reads" { XCTAssertFalse(mac.read("history").contains("says logout"), mac.story) }
      try mac.step("the pipe goes, too", mac.soon { !FileManager.default.fileExists(atPath: mac.pipe) })
      XCTAssertEqual(try leaks(mac), [])
      try mac.write("console", "someone")
      mac.waitForTheEnd()
      XCTAssertEqual(mac.read("arguments") + mac.read("got"), "")
      XCTAssertEqual(try leaks(mac, helperRuns: false), [])
      // And the next click works.
      XCTAssertEqual(try mac.start(), "started=1\n", mac.story)
    }
  }

  /// A part of the app's word is no leave to go on either.
  func testWhateverFollowsThePasswordEndsIt() throws {
    sideBySide(["no:unanswered\n", "swered\n", "\n", "no:unanswered", "end\nx\n"]) { line in
      let mac = try Mac()
      try mac.write("console", "someone")
      XCTAssertEqual(try mac.start(), "started=1\n")
      XCTAssertTrue(mac.give())
      mac.wait(for: .logout)
      let pipe = try XCTUnwrap(FileHandle(forWritingAtPath: mac.pipe))
      try pipe.write(contentsOf: Data(line.utf8))
      try pipe.close()
      XCTAssertEqual(mac.wait(for: .stopped, .download, .failed)?.why, PrepareRun.unanswered, line)
      XCTAssertEqual(mac.read("got"), "")
    }
  }

  func testStep3SaysThatTheAnswerIsWaitedFor() {
    var facts = UpdatePlanTests.facts(Self.word("password"))
    facts.handOver = HandOver(String(repeating: "0", count: 32), at: 0)
    XCTAssertTrue(UpdatePlan(facts)[.prepare]!.text.contains("waits for your password"))
    facts.handOver = HandOver(Self.id, at: 0)
    let step = UpdatePlan(facts)[.prepare]!
    XCTAssertEqual(step.state, .next)
    XCTAssertTrue(step.text.contains("was given your password"), step.text)
    XCTAssertFalse(step.text.contains("Answer the question"), step.text)
  }

  /// In place of the password: it ends at once, and says why.
  func testTheHelperEndsWhenItIsRefused() throws {
    sideBySide([
      (PrepareRefusal.check, "a check of the preflight failed"),
      (.warnings, "you did not go on after the preflight's warnings"),
      (.cancelled, PrepareRun.cancelled), (.unanswered, PrepareRun.unanswered),
    ]) { refusal, why in
      let mac = try Mac()
      try mac.write("console", "someone")
      XCTAssertEqual(try mac.start(), "started=1\n")
      XCTAssertFalse(refusal.give(to: mac.pipe, owner: UInt32(getuid()) + 1))
      XCTAssertTrue(refusal.give(to: mac.pipe, owner: UInt32(getuid())))
      let end = mac.wait(for: .stopped, .failed, .logout, .download)
      XCTAssertEqual(end?.phase, .stopped, why)
      XCTAssertEqual(end?.why, why)
      mac.waitForTheEnd()
      XCTAssertEqual(mac.read("arguments"), "")
      XCTAssertFalse(FileManager.default.fileExists(atPath: mac.pipe))
      XCTAssertNil(OwnerPassword(refusal.rawValue + "\n"))
    }
    // The same words as a password are one.
    let mac = try Mac()
    XCTAssertEqual(try mac.start(), "started=1\n")
    XCTAssertTrue(mac.give("no:check"))
    mac.waitForTool()
    XCTAssertEqual(mac.read("got"), "no:check")
  }

  /// The question for the password may take minutes: the helper goes on saying
  /// that it waits, and then takes the password.
  func testTheHelperShowsThatItWaitsForThePassword() throws {
    let mac = try Mac()
    try mac.write("console", "someone")
    XCTAssertEqual(try mac.start(), "started=1\n")
    let end = Date().addingTimeInterval(20)
    while Date() < end, mac.read("history").components(separatedBy: "says password").count < 4 {
      Thread.sleep(forTimeInterval: 0.2)
    }
    XCTAssertGreaterThanOrEqual(mac.read("history").components(separatedBy: "says password").count, 4)
    XCTAssertTrue(mac.give())
    XCTAssertNotNil(mac.wait(for: .logout))
    XCTAssertTrue(PrepareRefusal.cancelled.rawValue.hasPrefix("no:"))
  }

  /// Nothing is written into the pipe unless the helper of this click waits.
  func testOnlyTheHelperOfThisClickIsAnswered() {
    let other = String(repeating: "0", count: 32)
    for phase in PrepareRun.Phase.allCases {
      let run = PrepareRun(Self.word(phase.rawValue))
      XCTAssertNotNil(run)
      XCTAssertEqual(PrepareRun.whyNotWaiting(run, for: Self.id) == nil, phase == .password, phase.rawValue)
      XCTAssertEqual(PrepareRun.whyNotWaiting(run, for: other), PrepareRun.noPassword)
    }
    XCTAssertEqual(PrepareRun.whyNotWaiting(nil, for: Self.id), PrepareRun.noPassword)
    XCTAssertEqual(
      PrepareRun.whyNotWaiting(PrepareRun(Self.word("stopped", why: PrepareRun.cancelled)), for: Self.id),
      PrepareRun.noPassword)
  }

  private static func preflight(_ found: PreflightStatus) -> Preflight {
    PreflightTests.preflight(
      found == .warning
        ? ["recovery.shared.intact": "unknown"]
        : found == .failure ? ["recovery.shared.intact": "no"] : [:])
  }

  /// The password goes over only after a whole preflight without a failure, and
  /// after a question when there was a warning.
  func testThePasswordGoesOverOnlyAfterAGoodPreflight() {
    XCTAssertEqual(PrepareAnswer("started=1", Self.preflight(.pass)), .handOver)
    let warned = Self.preflight(.warning)
    XCTAssertEqual(warned.warnings, 1)
    XCTAssertEqual(PrepareAnswer("started=1", warned), .ask(.warnings(warned)))
    XCTAssertTrue(Confirmation.warnings(warned).text.contains("Recovery BaseSystem: The image's contents could not be checked"))
    let failed = "1 check of the preflight failed, so nothing is downloaded. The page shows what failed."
    XCTAssertEqual(PrepareAnswer("started=1", Self.preflight(.failure)), .refuse(failed))
    XCTAssertEqual(PrepareAnswer("error=x", Self.preflight(.failure)), .notStarted(failed))
    XCTAssertEqual(PrepareAnswer("started=1", nil), .refuse("The preflight did not finish, so nothing is downloaded. Try again."))
    XCTAssertEqual(PrepareAnswer("error=no room", warned), .notStarted("No room."))
    for odd in ["", "started=10", "xstarted=1", "started=1 "] {
      if case .notStarted = PrepareAnswer(odd, Self.preflight(.pass)) { continue }
      XCTFail(odd)
    }
  }

  // MARK: Whose the prepared files are

  static func own(_ began: Int, _ seen: Int, ended: Int, build: String) -> String {
    "v=1\nbuild=\(build)\nbegan=\(began)\nseen=\(seen)\nended=\(ended)\nwhole=1\n"
  }

  /// The first download breaks off when macOS has made its directory. Whatever ends
  /// the next one before macOS's tool begins, the page still offers to go on.
  func testASecondTryThatNeverBeginsLeavesTheFirstDownloadOurs() throws {
    let mac = try Mac()
    try mac.write("unified", Mac.line("start") + Mac.direct)
    XCTAssertEqual(try mac.start(), "started=1\n")
    XCTAssertTrue(mac.give())
    mac.waitForTool()
    try mac.half()
    try mac.write("mode", "echo no space; exit 1")
    try mac.write("go", "")
    XCTAssertEqual(mac.wait(for: .failed, .done, .unsure)?.phase, .failed)
    // The login that its helper waits for.
    try mac.write("console", "someone")
    mac.waitForTheEnd()
    let first = try mac.facts()
    XCTAssertTrue(first.isOwn)
    XCTAssertTrue(UpdatePlan.canPrepare(first))
    func isStillOurs(_ what: String, line: UInt = #line) throws {
      let facts = try mac.facts()
      XCTAssertEqual(facts.ownDownload, first.ownDownload, what, line: line)
      XCTAssertTrue(UpdatePlan.canPrepare(facts), what, line: line)
      let text = UpdatePlan(facts)[.prepare]!.text
      XCTAssertFalse(text.contains("did not start"), "\(what): \(text)", line: line)
      XCTAssertTrue(text.contains("did not finish"), "\(what): \(text)", line: line)
    }
    // Long enough that a new time would show.
    sleep(1)
    for refusal in [PrepareRefusal.cancelled, .check] {
      XCTAssertEqual(try mac.start(), "started=1\n")
      XCTAssertTrue(refusal.give(to: mac.pipe, owner: UInt32(getuid())))
      XCTAssertEqual(mac.wait(for: .stopped, .failed)?.phase, .stopped)
      mac.waitForTheEnd()
      try isStillOurs(refusal.rawValue)
    }
    var short = Self.quick
    short.password = 1
    XCTAssertEqual(try mac.start(short), "started=1\n")
    XCTAssertEqual(mac.wait(for: .stopped)?.why, PrepareRun.late)
    mac.waitForTheEnd()
    try isStillOurs("no password")
    short = Self.quick
    short.logout = 1
    XCTAssertEqual(try mac.start(short), "started=1\n")
    XCTAssertTrue(mac.give())
    XCTAssertEqual(mac.wait(for: .stopped)?.why, "somebody stayed logged in at the screen")
    mac.waitForTheEnd()
    try isStillOurs("no logout")
    try mac.write("refuses", "")
    XCTAssertTrue(try mac.start().hasPrefix("error=macOS did not start the helper"))
    XCTAssertNil(mac.state)
    try isStillOurs("launchd refuses")
    // One that does begin goes on in the same directory, and it stays ours.
    for file in ["refuses", "go", "got"] { try mac.remove(file) }
    try mac.write("console", "root")
    XCTAssertEqual(try mac.start(), "started=1\n")
    XCTAssertTrue(mac.give())
    mac.waitForTool()
    XCTAssertEqual(try mac.facts().ownDownload?.hasEnded, false)
    XCTAssertEqual(OwnDownload(mac.read("synced"))?.hasEnded, false)
    try mac.write("go", "")
    XCTAssertEqual(mac.wait(for: .failed)?.phase, .failed)
    XCTAssertEqual(try mac.facts().ownDownload?.began, first.ownDownload?.began)
    XCTAssertTrue(try mac.facts().isOwn)
  }

  /// Another program prepares an update after ours has ended. A look at macOS's log
  /// does not make it ours.
  func testLookingAgainMakesNoOtherUpdateOurs() throws {
    let mac = try Mac()
    let now = Int(Date().timeIntervalSince1970)
    try mac.own(now - 4000, now - 3600)
    try mac.write(
      "db/org.stela.Stela.prepare/state",
      Self.word("unsure", build: "26C91", why: "macOS did not take the password", changed: Date() - 3600)
        .replacingOccurrences(of: "after=\n", with: "after=failed\n"))
    try mac.half()
    XCTAssertFalse(try mac.facts().isOwn)
    XCTAssertEqual(try mac.bash(PrepareScript.again), "looked=1\n")
    let facts = try mac.facts()
    XCTAssertEqual(facts.lastRun?.phase, .failed)
    XCTAssertFalse(facts.isOwn)
    XCTAssertFalse(UpdatePlan.canPrepare(facts))
    XCTAssertTrue(UpdatePlan(facts)[.prepare]!.text.contains("this app did not start"))
    XCTAssertEqual(
      try mac.start(), "error=macOS is preparing an update that this app did not start, or has prepared one\n")
  }

  /// The page and the helper have to agree on it.
  func testOnlyWhatWasMadeWhileOurDownloadRanIsOurs() throws {
    // Seconds before and after the directory was made, and what is odd in the note.
    let cases: [(String, Int, Int, Int, (String) -> String, Bool)] = [
      ("while it ran", -100, 100, 1, { $0 }, true),
      ("in its first and last second", 0, 0, 1, { $0 }, true),
      ("cut off a moment before", -100, -60, 0, { $0 }, true),
      ("cut off before that", -100, -61, 0, { $0 }, false),
      ("after its end", -100, -1, 1, { $0 }, false),
      ("before it began", 1, 100, 1, { $0 }, false),
      ("of another macOS", -100, 100, 1, { $0.replacingOccurrences(of: "26C91", with: "26C62") }, false),
      ("no time", -100, 100, 1, { $0.replacingOccurrences(of: "began=", with: "began=x") }, false),
      ("a time with a 0 before it", -100, 100, 0, { $0.replacingOccurrences(of: "seen=", with: "seen=0") }, false),
      ("a time that is too long", -100, 100, 1, { $0.replacingOccurrences(of: "seen=", with: "seen=99999999999") }, false),
      ("two times", -100, 100, 1, { $0.replacingOccurrences(of: "began=", with: "began=5\nbegan=") }, false),
      ("no word of the end", -100, 100, 1, { $0.replacingOccurrences(of: "ended=1", with: "ended=") }, false),
      ("cut", -100, 100, 1, { $0.replacingOccurrences(of: "whole=1\n", with: "") }, false),
      ("empty", -100, 100, 1, { _ in "" }, false),
    ]
    sideBySide(cases) { what, before, after, ended, odd, isOwn in
      let mac = try Mac()
      XCTAssertTrue(UpdatePlan.canPrepare(try mac.facts()), what)
      try mac.half()
      XCTAssertFalse(try mac.facts().isOwn, what)
      let made = Int(try XCTUnwrap(try mac.facts().files.prepared.first?.made).timeIntervalSince1970.rounded(.down))
      try mac.own(made + before, made + after, ended: ended)
      try mac.write("db/org.stela.Stela.prepare/download", odd(mac.read("db/org.stela.Stela.prepare/download")))
      XCTAssertEqual(try mac.facts().isOwn, isOwn, what)
      XCTAssertEqual(UpdatePlan.canPrepare(try mac.facts()), isOwn, what)
      XCTAssertEqual(try mac.start() == "started=1\n", isOwn, what)
    }
  }

  /// As the page, the helper looks at the firmware's directory, too.
  func testFirmwareOfAnotherUpdateIsNotOursEither() throws {
    let mac = try Mac()
    try mac.half("SFR/softwareupdate.7.Fw")
    XCTAssertFalse(UpdatePlan.canPrepare(try mac.facts()))
    XCTAssertTrue(try mac.start().contains("this app did not start"))
  }

  /// Software Update may begin between the click and the logout.
  func testAnotherUpdateThatBeginsBeforeTheLogoutStopsIt() throws {
    let mac = try Mac()
    try mac.write("console", "someone")
    XCTAssertEqual(try mac.start(), "started=1\n")
    XCTAssertTrue(mac.give())
    mac.wait(for: .logout)
    try mac.half()
    try mac.write("console", "root")
    XCTAssertTrue(mac.wait(for: .stopped, .download, .failed)?.why?.contains("this app did not start") == true)
    XCTAssertEqual(mac.read("arguments"), "")
    XCTAssertNil(try mac.facts().ownDownload)
  }

  func testTheNoteOfOurDownloadIsReadStrictly() {
    let whole = Self.own(100, 200, ended: 0, build: "26C91")
    let own = OwnDownload(whole)
    XCTAssertEqual([99, 100, 200.9, 260.9, 261].map { own?.covers(Date(timeIntervalSince1970: $0)) }, [false, true, true, true, false])
    let ended = OwnDownload(whole.replacingOccurrences(of: "ended=0", with: "ended=1"))
    XCTAssertEqual([200.9, 201].map { ended?.covers(Date(timeIntervalSince1970: $0)) }, [true, false])
    for length in 0..<whole.utf8.count { XCTAssertNil(OwnDownload(String(whole.prefix(length))), "\(length)") }
    for (old, new) in [("ended=0", "ended="), ("began=100", "began="), ("seen=200", "seen=2 0"), ("seen=200", "seen=+200"), ("v=1", "v=2")] {
      XCTAssertNil(OwnDownload(whole.replacingOccurrences(of: old, with: new)), new)
    }
  }

  /// As a power loss leaves it: the folder stays, without a password in it, and the
  /// next download clears it away.
  func testAHelperThatWasKilledHoldsUpTheNextOnlyForAMoment() throws {
    let mac = try Mac()
    XCTAssertEqual(try mac.start(), "started=1\n")
    XCTAssertTrue(mac.give())
    mac.waitForTool()
    kill(try XCTUnwrap(mac.helper), SIGKILL)
    try mac.write("go", "")
    try mac.step("it is gone", mac.soon { mac.helper.map { kill($0, 0) != 0 } ?? true })
    let run = "\(mac.root)/db/org.stela.Stela.prepare/run"
    XCTAssertTrue(FileManager.default.fileExists(atPath: run))
    XCTAssertEqual(try leaks(mac, helperRuns: false), [])
    XCTAssertEqual(try mac.facts().ownDownload?.hasEnded, false)
    XCTAssertEqual(try mac.start(), "error=a download was started just now\n")
    try FileManager.default.setAttributes([.modificationDate: Date() - 300], ofItemAtPath: run)
    XCTAssertEqual(try mac.start(), "started=1\n")
  }

  /// The one that makes the folder goes on, and the other leaves it alone.
  func testOfTwoStartsAtTheSameMomentOneGoesOn() throws {
    for _ in 0..<3 {
      let mac = try Mac()
      let lock = NSLock()
      var answers: [String] = []
      sideBySide([1, 2, 3]) { _ in
        let answer = try mac.start()
        lock.withLock { answers.append(answer) }
      }
      XCTAssertEqual(answers.filter { $0 == "started=1\n" }.count, 1, "\(answers)")
      XCTAssertEqual(answers.filter { $0.contains("just now") || $0.contains("under way already") }.count, 2, "\(answers)")
      XCTAssertTrue(mac.give(), mac.story)
      mac.waitForTool()
    }
  }

  // MARK: What is told before the first question

  /// The same checks as the helper's, without a password.
  func testWhatWouldRefuseTheDownloadIsToldBeforeAnythingIsAsked() throws {
    let early = try XCTUnwrap(PrepareScript.early(build: "26C91"))
    let now = Date()
    let stamp = DateFormatter()
    stamp.locale = Locale(identifier: "en_US_POSIX")
    stamp.dateFormat = "yyyy-MM-dd HH:mm"
    let tomorrow = stamp.string(from: now - 3600 + 86400)
    let empty = "2026-01-01 10:00:00-05 a Updates queued for later: []\n"
    let young = Self.logged(3600, "a b") + Self.logged(3000, "a Updates queued for later: []")
    let no = "macOS's log does not tell yet whether an install is queued. A download is possible once "
    let yes = "macOS queued an install in this start or in the last 24 hours. See in Software Update which one before you log out or restart. A download is possible once "
    let cases: [(String, Int, String, String)] = [
      ("an old log", 600, empty, ""),
      ("a young log", 7200, young, no + "it is past \(tomorrow) and this Mac has restarted since"),
      ("a young log, and a restart since", 600, young, no + "it is past \(tomorrow)"),
      ("no word of the list", 600, "2026-01-01 10:00:00-05 a b\n", no + "its log says which updates it keeps for later"),
      ("neither", 600, Self.logged(3600, "a b"), no + "it is past \(tomorrow), and its log says which updates it keeps for later"),
      ("nothing in it", 600, "", no + "macOS has begun a new log, because this one lacks a time, and its log says which updates it keeps for later"),
      ("one is queued", 600, empty + Self.logged(3600, "a Queued descriptor up for postlogout apply"), yes + "it is past \(tomorrow)"),
      ("one is queued in this start", 7200, empty + Self.logged(3600, "a Queued descriptor up for postlogout apply"), yes + "it is past \(tomorrow) and this Mac has restarted since"),
      ("the list is not empty", 600, empty + Self.logged(3600, "a Updates queued for later: [x]"), yes + "its list of updates to install later is empty"),
    ]
    sideBySide(cases) { what, booted, log, why in
      let mac = try Mac()
      try mac.write("boot", "\(Int(now.timeIntervalSince1970) - booted)")
      try mac.write("log/install.log", log)
      XCTAssertEqual(try mac.bash(early), why.isEmpty ? "ready=1\n" : "error=\(why)\n", what)
      // Root says the same.
      XCTAssertEqual(try mac.start(), why.isEmpty ? "started=1\n" : "error=\(why)\n", what)
    }
    let mac = try Mac()
    try mac.write("free", "39")
    XCTAssertEqual(try mac.bash(early), "error=only 39 GB are free, and 40 are needed\n")
    XCTAssertEqual(mac.read("launchctl.log"), "")
    // A log that only root can read is for root to judge.
    try mac.remove("log/install.log")
    XCTAssertEqual(try mac.bash(early), "ready=1\n")
  }

  /// The second user would still be there after the logout.
  func testASecondUserAtTheScreenIsToldBeforeTheLogout() throws {
    let mac = try Mac()
    try mac.write("console", "someone")
    try mac.write("others", "y  ttys001  Dec 24 10:00\n")
    XCTAssertEqual(try mac.bash(try XCTUnwrap(PrepareScript.early(build: "26C91"))), "ready=1\n")
    try mac.write("others", "y  console  Dec 24 10:00\n")
    for script in [try XCTUnwrap(PrepareScript.early(build: "26C91")), try XCTUnwrap(PrepareScript.start(Self.update, id: Self.id, user: Self.user, build: "26C91"))] {
      XCTAssertTrue(try mac.bash(script).hasPrefix("error=another user is logged in at the screen, too."))
    }
    XCTAssertFalse(mac.read("launchctl.log").contains("bootstrap"))
  }

  /// As `diskutil apfs listUsers /` prints it.
  func testWhetherTheUserIsAnOwnerIsToldWithoutTheIdentifier() throws {
    let me = "0A1B2C3D-0000-4000-8000-00000000000A"
    let other = "0A1B2C3D-0000-4000-8000-00000000000B"
    func list(_ users: (String, String?)...) -> String {
      "\nCryptographic users for disk3s1s1 (\(users.count) found)\n|\n"
        + users.map { "+-- \($0)\n|   Type: Local Open Directory User\n" + ($1.map { "|   Volume Owner: \($0)\n" } ?? "") + "|\n" }.joined()
    }
    let account = "GeneratedUID: \(me)\n"
    sideBySide([
      ("an owner", account, list((other, "Yes"), (me, "Yes")), "yes"),
      ("listed, and no owner", account, list((other, "Yes"), (me, "No")), "no"),
      ("not listed", account, list((other, "Yes")), "no"),
      ("nobody's line says it", account, list((me, nil)), "unknown"),
      ("the others' lines say it", account, list((other, "Yes"), (me, nil)), "unknown"),
      ("no list", account, "", "unknown"),
      ("no account", "", list((other, "Yes")), "unknown"),
      ("written in small letters", account.lowercased().replacingOccurrences(of: "generateduid", with: "GeneratedUID"), list((me, "Yes")), "yes"),
    ]) { what, who, owners, answer in
      let mac = try Mac()
      try mac.write("console", "someone")
      try mac.write("account", who)
      try mac.write("owners", owners)
      XCTAssertEqual(try mac.bash(AdministratorScript.owner + "owner"), answer + "\n", what)
    }
  }

  // MARK: What macOS offers

  private static func offer(_ size: String) -> String {
    "* Label: macOS 27.9-26E214\n\tTitle: macOS 27.9, Version: 27.9, Size: \(size), Recommended: YES, Action: restart, \n"
  }

  func testTheSizeIsTheOneOfTheChosenLabel() {
    func size(_ list: String) -> UInt64? { Self.newest(in: list, after: "26C62")?.size }
    let older = "* Label: macOS 27.3.1-26C91\n\tTitle: macOS 27.3.1, Version: 27.3.1, Size: 1024KiB, Recommended: YES,\n"
    XCTAssertEqual(size(older), 1)
    XCTAssertEqual(size(older + Self.offer("4097KiB")), 5)
    XCTAssertEqual(size(Self.offer("4096KiB") + older), 4)
    // Each of these has the label all the same, and no size.
    for odd in ["0KiB", "KiB", "-5KiB", "5", "5K", "5 KiB", "5KiBx", "5MiB", "1,5KiB", "12345678901KiB", "٣KiB", "5KiB, Size: 6KiB"] {
      XCTAssertEqual(Self.newest(in: Self.offer(odd), after: "26C62")?.label, "macOS 27.9-26E214", odd)
      XCTAssertNil(size(Self.offer(odd)), odd)
    }
    XCTAssertNil(size("* Label: macOS 27.9-26E214\n" + older))
    XCTAssertNil(size("* Label: macOS 27.9-26E214\n"))
    XCTAssertNil(size(Self.offer("5KiB") + Self.offer("9999KiB")))
    XCTAssertEqual(size(Self.offer("5KiB") + Self.offer("5KiB")), 1)
  }

  /// What is taken when the installed version can't be read.
  private static func newest(in list: String, after installed: String) -> OfferedUpdate? {
    UpdateListing(list, installed: installed, version: nil)?.update
  }

  func testOnlyTheNewestUpdateOfThisMacOSVersionIsTaken() {
    let list = """
      Software Update found the following new or updated software:
      * Label: macOS 27.3.1-26C91
      \tTitle: macOS 27.3.1, Version: 27.3.1, Size: 3512341KiB, Recommended: YES, Action: restart,
      * Label: macOS 27.9-26E214
      \tTitle: macOS 27.9, Version: 27.9, Size: 7512341KiB, Recommended: YES, Action: restart,
      * Label: macOS 27.3.2-26C99a
      * Label: macOS Fjord 28.0-27A300
      * Label: macOS Background Security Improvement 27.3.1 (a)-26C91x
      * Label: Command Line Tools for Xcode-16.0
      * Label: Safari27.1-26C91
      Label: macOS 27.10-26G1
      """
    XCTAssertEqual(Self.newest(in: list, after: "26C62")?.label, "macOS 27.9-26E214")
    XCTAssertEqual(Self.newest(in: list, after: "26C62")?.version, "27.9")
    XCTAssertNil(Self.newest(in: list, after: "26E214"))
    XCTAssertEqual(Self.newest(in: list, after: "27A1")?.label, "macOS Fjord 28.0-27A300")
    XCTAssertNil(Self.newest(in: "No new software available.\n", after: "26C62"))
    for odd in ["macOS 27.9-26E214'", "macOS  27.9-26E214", "macOS 27.9", "macOS $x 27.9-26E214", "27.9-26E214", "macOS 27.9-26E214-26E214"] {
      XCTAssertNil(OfferedUpdate(label: odd), odd)
    }
  }

  // MARK: The password

  /// A right one that is too long is not called wrong, and none is said again.
  func testAPasswordThatMacOSSToolCanNotTakeIsNotCalledWrong() {
    func why(_ text: String, _ isRight: Bool = true) -> String? {
      if case .no(let why) = OwnerPassword.answer(to: text, isRight: { _ in isRight }) { return why }
      return nil
    }
    let long = String(repeating: "ö", count: 64)
    XCTAssertNil(why(String(repeating: "a", count: 127)))
    XCTAssertEqual(why(long), "Right, but too long: macOS's tool takes a password of 127 bytes at most.")
    XCTAssertEqual(why("a\tb"), "Right, but it has a character that macOS's tool does not take.")
    XCTAssertEqual(why(long, false), "Wrong password. Try again.")
    XCTAssertEqual(why("a", false), "Wrong password. Try again.")
  }

  func testThePasswordGoesOnlyIntoAPipeOfTheRightOwner() throws {
    for odd in ["", "a\nb", "a\0", String(repeating: "a", count: 128), String(repeating: "ö", count: 64)] {
      XCTAssertNil(OwnerPassword(odd))
    }
    XCTAssertNotNil(OwnerPassword(String(repeating: "a", count: 127)))
    let root = NSTemporaryDirectory() + "stela-pipe-" + UUID().uuidString
    try FileManager.default.createDirectory(atPath: root, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(atPath: root) }
    func give(_ name: String, owner: UInt32 = UInt32(getuid())) -> Bool {
      let password = OwnerPassword("secret")!
      return password.give(to: "\(root)/\(name)", owner: owner)
    }
    XCTAssertFalse(give("none"))
    try "".write(toFile: "\(root)/file", atomically: true, encoding: .utf8)
    XCTAssertFalse(give("file"))
    XCTAssertEqual(try String(contentsOfFile: "\(root)/file", encoding: .utf8), "")
    XCTAssertEqual(mkfifo("\(root)/pipe", 0o600), 0)
    // Nobody reads.
    XCTAssertFalse(give("pipe"))
    let reader = open("\(root)/pipe", O_RDONLY | O_NONBLOCK)
    defer { close(reader) }
    XCTAssertFalse(give("pipe", owner: UInt32(getuid()) + 1))
    try FileManager.default.createSymbolicLink(
      atPath: "\(root)/link", withDestinationPath: "\(root)/pipe")
    XCTAssertFalse(give("link"))
    let password = OwnerPassword("secret")!
    XCTAssertTrue(password.give(to: "\(root)/pipe", owner: UInt32(getuid())))
    // It is forgotten after that.
    XCTAssertFalse(password.give(to: "\(root)/pipe", owner: UInt32(getuid())))
    var bytes = [UInt8](repeating: 0, count: 64)
    XCTAssertEqual(read(reader, &bytes, 64), 9)
    XCTAssertEqual(String(decoding: bytes.prefix(9), as: UTF8.self), "6:secret\n")
    // So is every copy of it.
    let first = OwnerPassword("secret")!
    let second = first
    second.forget()
    XCTAssertFalse(first.give(to: "\(root)/pipe", owner: UInt32(getuid())))
  }

  // MARK: The page

  static func word(
    _ phase: String, boot: String = "BOOT-1", build: String = "26C62", why: String = "",
    percent: String = "", over: Int = 0, changed: Date = Date()
  ) -> String {
    "v=1\nid=\(id)\nboot=\(boot)\nbuild=\(build)\nlabel=macOS 27.9-26E214\nphase=\(phase)\nwhy=\(why)\npercent=\(percent)\nafter=\nover=\(over)\nchanged=\(Int(changed.timeIntervalSince1970))\nwhole=1\n"
  }

  func testTheHelpersWordIsReadStrictly() {
    let whole = Self.word("download", percent: "42")
    XCTAssertEqual(PrepareRun(whole)?.percent, 42)
    for length in 0..<whole.utf8.count {
      XCTAssertNil(PrepareRun(String(whole.prefix(length))), "\(length)")
    }
    for (old, new) in [
      ("v=1", "v=2"), ("phase=download", "phase=x"), ("over=0", "id=1"), ("why=", "why=ö"),
      ("id=", "x="), ("over=0", "over"),
    ] { XCTAssertNil(PrepareRun(whole.replacingOccurrences(of: old, with: new)), new) }
    XCTAssertNil(PrepareRun(Self.word("download", percent: "101"))?.percent)
  }

}
