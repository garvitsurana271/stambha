// The steps of a macOS update that the app itself takes. It downloads and
// prepares one, and installs none: that is Software Update's Restart. No step of
// it can be undone, and the user is told so before the first password.
#if os(macOS)
  import AppKit
  import Foundation
  import OpenDirectory
  import StelaSystem

  extension AppModel {
    /// Looks at what an update's steps rest on: files on the Update volume, the
    /// installed builds and what this start published. It asks for nothing and
    /// changes nothing.
    func lookAtUpdate() {
      var facts = updateFacts
      let version = "/System/Library/CoreServices/SystemVersion.plist"
      facts.host = host
      facts.installedBuild = AppleBuild.named(inSystemVersion: version)
      facts.installedVersion = AppleBuild.version(inSystemVersion: version)
      facts.cryptexBuild = AppleBuild.named(inSystemVersion: "/System/Cryptexes/OS" + version)
      facts.files = UpdateFiles.look()
      facts.now = Date()
      facts.boot = DarwinSystemControl().string("kern.bootsessionuuid")
      facts.lastRun = PrepareRun.look()
      facts.ownDownload = OwnDownload.look()
      facts.checkedBuild = UserDefaults.standard.string(forKey: Self.checkedBuild)
      if facts != updateFacts { updateFacts = facts }
    }

    private static let checkedBuild = "CheckedUpdateBuild"

    var isReadyForUpdates: Bool { UpdatePlan(updateFacts)[.ready]?.state == .done }

    func runPreflight() {
      runAsAdministrator(AdministratorScript.probe, failed: { self.keep(nil) }) { output in
        self.keep(Preflight(facts: PreflightFacts(probeOutput: output)))
      }
    }

    private func keep(_ found: Preflight?) {
      lookAtUpdate()
      updateFacts.keep(found, at: Date())
      // Before the next look, which reads it. Nil takes it away.
      UserDefaults.standard.set(updateFacts.checkedBuild, forKey: Self.checkedBuild)
      lookAtUpdate()
    }

    /// Looks first at what would refuse the download anyway, before any question.
    /// Finds the update macOS offers and asks whether to go on without a way back.
    /// Then it runs the preflight and starts the helper that downloads and prepares
    /// the update, asks for the owner's password for that, and logs out, which
    /// closes this app.
    func prepareUpdate() {
      // The page may be half a minute old.
      lookAtUpdate()
      guard !updateBusy, UpdatePlan.canPrepare(updateFacts),
        let installed = updateFacts.installedBuild,
        let early = PrepareScript.early(build: installed)
      else { return somethingChanged() }
      updateBusy = true
      Self.run("/bin/bash", ["-p", "-c", early]) { output, failure in
        self.updateBusy = false
        guard let output, output.contains("ready=1") else {
          self.error =
            output.flatMap(AdministratorScript.problem) ?? failure ?? "The checks before the download did not finish."
          return
        }
        self.offerUpdate(installed)
      }
    }

    private func offerUpdate(_ installed: String) {
      updateBusy = true
      Self.run("/usr/sbin/softwareupdate", ["--list"]) { output, failure in
        self.updateBusy = false
        guard let output else {
          self.error = failure ?? "macOS did not say which updates it offers."
          return
        }
        let version = self.updateFacts.installedVersion
        guard let listing = UpdateListing(output, installed: installed, version: version) else {
          return self.somethingChanged()
        }
        guard let update = listing.update else {
          self.notice = listing.nothing
          return
        }
        if listing.isUnclear,
          !self.confirmed(.unclear(update, installed: installed, version: version))
        { return }
        guard self.confirmed(.noWayBack(update, notes: listing.notes)) else { return }
        self.prepare(update)
      }
    }

    private func prepare(_ update: OfferedUpdate) {
      lookAtUpdate()
      let id = PrepareRun.newID()
      guard UpdatePlan.canPrepare(updateFacts), let build = updateFacts.installedBuild,
        let script = PrepareScript.start(update, id: id, user: NSUserName(), build: build)
      else { return somethingChanged() }
      runAsAdministrator(PrepareScript.withPreflight(script), failed: { self.keep(nil) }) { output in
        let (facts, said) = PrepareScript.parts(output)
        let found = facts.map(Preflight.init)
        self.keep(found)
        switch PrepareAnswer(said, found) {
        case .notStarted(let why): self.error = why
        case .refuse(let why):
          self.error = why
          self.refuse(.check, id)
        case .ask(let question):
          guard self.confirmed(question) else { return self.refuse(.warnings, id) }
          self.askForThePassword(update, id)
        case .handOver: self.askForThePassword(update, id)
        }
      }
    }

    private func askForThePassword(_ update: OfferedUpdate, _ id: String) {
      // The question before may have taken all of its time.
      if let why = PrepareRun.whyNotWaiting(PrepareRun.look(), for: id) {
        error = why
        return lookAtUpdate()
      }
      let name = NSFullUserName()
      let question = PasswordQuestion(.prepare(update), name: name.isEmpty ? NSUserName() : name) {
        OwnerPassword.answer(to: $0, isRight: Self.isPassword)
      }
      guard let password = question.ask() else { return refuse(.cancelled, id) }
      Task { await handOver(password, id) }
    }

    /// Asks macOS's own directory of accounts, in this process, so that a wrong
    /// password is told before anything happens.
    private static func isPassword(_ text: String) -> Bool {
      guard !text.isEmpty,
        let node = try? ODNode(
          session: ODSession.default(), type: ODNodeType(kODNodeTypeLocalNodes)),
        let account = try? node.record(
          withRecordType: kODRecordTypeUsers, name: NSUserName(), attributes: nil)
      else { return false }
      return (try? account.verifyPassword(text)) != nil
    }

    /// Tells the helper to end, and shows that it has.
    private func refuse(_ why: PrepareRefusal, _ id: String) {
      if PrepareRun.whyNotWaiting(PrepareRun.look(), for: id) == nil {
        why.give(to: PrepareScript.pipe)
      }
      showTheEnd()
    }

    /// Looks for the helper's end, which looks once a second itself.
    private func showTheEnd() {
      Task {
        for _ in 0..<5 {
          lookAtUpdate()
          guard updateFacts.isPreparing else { return }
          try? await Task.sleep(nanoseconds: 1_000_000_000)
        }
        lookAtUpdate()
      }
    }

    /// Gives the helper the password and logs out once it has it (`HandOver`).
    /// Without it the helper ends by itself after some minutes.
    private func handOver(_ password: OwnerPassword, _ id: String) async {
      // The pipe is this helper's only while its file says that it waits.
      let why = PrepareRun.whyNotWaiting(PrepareRun.look(), for: id)
      guard why == nil, password.give(to: PrepareScript.pipe) else {
        password.forget()
        error = why ?? PrepareRun.noPassword
        return lookAtUpdate()
      }
      updateBusy = true
      defer { updateBusy = false }
      updateFacts.handOver = HandOver(id)
      while var wait = updateFacts.handOver, wait.id == id {
        let next = wait.next()
        updateFacts.handOver = wait
        lookAtUpdate()
        switch next {
        case .wait: try? await Task.sleep(nanoseconds: 1_000_000_000)
        case .logOut:
          // As the Apple menu's Log Out, without its question: each open app may
          // still refuse.
          Self.osascript(#"tell application "loginwindow" to «event aevtrlgo»"#) { _, failure in
            if failure != nil { self.notice = "Log out now, with Log Out in the Apple menu." }
          }
          return
        case .over(let why):
          error = why
          return showTheEnd()
        }
      }
    }

    func stopPreparing() {
      guard confirmed(.stop) else { return }
      runAsAdministrator(PrepareScript.stop) { output in
        if !output.contains("stopped=1") {
          self.error = AdministratorScript.problem(output) ?? "The helper did not stop."
        }
        self.lookAtUpdate()
      }
    }

    /// Asks macOS's log again whether an install is queued.
    func lookForQueuedInstall() {
      runAsAdministrator(PrepareScript.again) { output in
        self.lookAtUpdate()
        if !output.contains("looked=1") {
          self.error = AdministratorScript.problem(output) ?? "macOS's log could not be read."
        } else {
          self.notice =
            self.updateFacts.mayBeQueued
            ? "That is still so. Step 3 says what you can do." : "No install is queued."
        }
      }
    }

    /// Shows Software Update's page, where the user starts the install. It starts
    /// nothing itself.
    func openSoftwareUpdate() {
      lookAtUpdate()
      guard UpdatePlan.canOpenSoftwareUpdate(updateFacts) else { return somethingChanged() }
      let page = "x-apple.systempreferences:com.apple.Software-Update-Settings.extension"
      if let url = URL(string: page), NSWorkspace.shared.open(url) { return }
      openSystemApp("System Settings")
    }

    private func somethingChanged() {
      error = "Something changed since the last look. The page shows how things stand now."
    }

    /// The button that goes on is never the Return key's; Escape cancels. The one
    /// exception is `PasswordQuestion`.
    private func confirmed(_ question: Confirmation) -> Bool {
      let alert = NSAlert()
      alert.messageText = question.title
      alert.informativeText = question.text
      alert.alertStyle = .warning
      let proceed = alert.addButton(withTitle: question.action)
      proceed.keyEquivalent = ""
      proceed.hasDestructiveAction = true
      alert.addButton(withTitle: "Cancel")
      return alert.runModal() == .alertFirstButtonReturn
    }

    /// Runs `shell` as root after macOS asks for an administrator's password; `then`
    /// gets its output. A cancelled prompt does nothing, and `failed` is for a
    /// script that broke off.
    private func runAsAdministrator(
      _ shell: String, failed: (() -> Void)? = nil, then: @escaping (String) -> Void
    ) {
      guard !updateBusy else { return }
      updateBusy = true
      Self.osascript(AdministratorScript.administratorAppleScript(shell)) { output, failure in
        self.updateBusy = false
        if let output {
          then(output)
        } else if let failure, !failure.contains("(-128)") {
          self.error = failure
          failed?()
          self.lookAtUpdate()
        }
      }
    }

    private static func osascript(
      _ source: String, then: @escaping @MainActor (String?, String?) -> Void
    ) {
      run("/usr/bin/osascript", ["-e", source], then: then)
    }

    private static func run(
      _ tool: String, _ arguments: [String], then: @escaping @MainActor (String?, String?) -> Void
    ) {
      ToolRun.start(tool, arguments) { output, failure in
        Task { @MainActor in then(output, failure) }
      }
    }
  }
#endif
