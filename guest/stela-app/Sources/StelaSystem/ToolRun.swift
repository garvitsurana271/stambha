// Running one of macOS's tools and taking in what it prints.
import Foundation

public enum ToolRun {
  /// What one of the two pipes gave.
  private final class Text: @unchecked Sendable {
    private let lock = NSLock()
    private var data = Data()
    func set(_ data: Data) { lock.withLock { self.data = data } }
    var text: String { lock.withLock { String(decoding: data, as: UTF8.self) } }
  }

  /// `then` gets what `tool` printed when it ended well, else what it said was
  /// wrong. Both pipes are read while it runs: a tool that prints more than a pipe
  /// holds waits for its reader, and would wait for ever for one that waits for its
  /// end.
  public static func start(
    _ tool: String, _ arguments: [String],
    then: @escaping @Sendable (_ output: String?, _ failure: String?) -> Void
  ) {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: tool)
    process.arguments = arguments
    let out = Pipe()
    let err = Pipe()
    process.standardOutput = out
    process.standardError = err
    let output = Text()
    let failure = Text()
    let group = DispatchGroup()
    group.enter()
    process.terminationHandler = { _ in group.leave() }
    do {
      try process.run()
    } catch {
      process.terminationHandler = nil
      group.leave()
      return then(nil, error.localizedDescription)
    }
    for (pipe, text) in [(out, output), (err, failure)] {
      let handle = pipe.fileHandleForReading
      DispatchQueue.global().async(group: group) { text.set(handle.readDataToEndOfFile()) }
    }
    group.notify(queue: .global()) {
      let isWell = process.terminationStatus == 0
      then(isWell ? output.text : nil, isWell ? nil : failure.text)
    }
  }
}
