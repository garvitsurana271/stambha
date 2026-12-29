// What Stambha.app asks before a step that cannot be undone.

public struct Confirmation: Equatable, Sendable {
  public let title: String
  public let text: String
  public let action: String
}
