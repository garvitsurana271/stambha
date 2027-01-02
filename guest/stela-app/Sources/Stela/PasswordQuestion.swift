#if os(macOS)
  import AppKit
  import StelaSystem

  /// Stambha's own question for the password of the account, laid out as people know
  /// it from a Mac. macOS's own prompt gives no app the password, and the update
  /// needs it. It is the one question of this app that Return answers, and only
  /// once something is in the field; a wrong password is told in the same window.
  @MainActor
  final class PasswordQuestion: NSObject, NSTextFieldDelegate {
    private let alert = NSAlert()
    private let field = NSSecureTextField(frame: NSRect(x: 136, y: 50, width: 184, height: 22))
    private let problem = NSTextField(wrappingLabelWithString: "")
    private let proceed: NSButton
    private let name: String
    private let check: (String) -> OwnerPassword.Answer
    private var password: OwnerPassword?

    /// `check` tells whether a text is the password of `name`.
    init(_ question: Confirmation, name: String, check: @escaping (String) -> OwnerPassword.Answer) {
      self.name = name
      self.check = check
      alert.messageText = question.title
      alert.informativeText = question.text
      alert.alertStyle = .warning
      proceed = alert.addButton(withTitle: question.action)
      alert.addButton(withTitle: "Cancel")
      super.init()
      field.delegate = self
      field.setAccessibilityLabel("Password")
      alert.accessoryView = fields()
    }

    /// Nil when it was cancelled.
    func ask() -> OwnerPassword? {
      // macOS's prompt for an administrator was in front until now.
      NSApp.activate(ignoringOtherApps: true)
      proceed.keyEquivalent = "\r"
      proceed.isEnabled = false
      alert.layout()
      alert.window.initialFirstResponder = field
      // In place of closing the window, the button looks at the password first.
      proceed.target = self
      proceed.action = #selector(goOn)
      // The window is there only once `runModal` runs, and takes the focus then.
      RunLoop.main.perform(inModes: [.modalPanel]) {
        MainActor.assumeIsolated { self.focus() }
      }
      let answer = alert.runModal()
      field.stringValue = ""
      return answer == .alertFirstButtonReturn ? password : nil
    }

    private func focus() {
      alert.window.makeKeyAndOrderFront(nil)
      alert.window.makeFirstResponder(field)
    }

    @objc private func goOn() {
      guard !field.stringValue.isEmpty else { return }
      let answer = check(field.stringValue)
      field.stringValue = ""
      switch answer {
      case .right(let right):
        password = right
        return NSApp.stopModal(withCode: .alertFirstButtonReturn)
      case .no(let why): problem.stringValue = why
      }
      proceed.isEnabled = false
      focus()
    }

    func controlTextDidChange(_ notification: Notification) {
      proceed.isEnabled = !field.stringValue.isEmpty
      if !field.stringValue.isEmpty { problem.stringValue = "" }
    }

    /// Return and Escape while the field has the focus.
    func control(
      _ control: NSControl, textView: NSTextView, doCommandBy command: Selector
    ) -> Bool {
      if command == #selector(NSResponder.insertNewline(_:)) {
        goOn()
        return true
      }
      if command == #selector(NSResponder.cancelOperation(_:)) {
        NSApp.stopModal(withCode: .alertSecondButtonReturn)
        return true
      }
      return false
    }

    /// A lock, the name, which can't be changed, and the password.
    private func fields() -> NSView {
      let view = NSView(frame: NSRect(x: 0, y: 0, width: 320, height: 100))
      let lock = NSImageView(frame: NSRect(x: 0, y: 54, width: 36, height: 40))
      lock.image = NSImage(systemSymbolName: "lock.fill", accessibilityDescription: nil)
      lock.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 28, weight: .regular)
      lock.contentTintColor = .secondaryLabelColor
      view.addSubview(lock)
      for (text, y) in [("Name:", 78), ("Password:", 52)] {
        let label = NSTextField(labelWithString: text)
        label.frame = NSRect(x: 40, y: y, width: 88, height: 17)
        label.alignment = .right
        view.addSubview(label)
      }
      let account = NSTextField(labelWithString: name)
      account.frame = NSRect(x: 136, y: 78, width: 184, height: 17)
      account.lineBreakMode = .byTruncatingTail
      view.addSubview(account)
      view.addSubview(field)
      problem.frame = NSRect(x: 136, y: 2, width: 184, height: 44)
      problem.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
      problem.textColor = .systemRed
      view.addSubview(problem)
      return view
    }
  }
#endif
