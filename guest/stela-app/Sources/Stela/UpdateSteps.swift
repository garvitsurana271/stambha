// The steps of a macOS update, each as the facts put it now. What they say and
// when they are done is StelaSystem's `UpdatePlan`.
#if os(macOS)
  import StelaSystem
  import SwiftUI

  @MainActor
  struct UpdateSteps: View {
    @ObservedObject var model: AppModel

    var body: some View {
      let plan = UpdatePlan(model.updateFacts)
      VStack(alignment: .leading, spacing: Style.spacing) {
        HStack {
          SectionTitle(title: "macOS update")
          if model.updateBusy { ProgressView().controlSize(.small) }
        }
        Surface {
          ForEach(plan.steps, id: \.kind) { step in
            if step.kind != .ready { Divider() }
            row(step)
          }
        }
        if let notice = model.notice {
          Text(notice).font(Style.caption).foregroundStyle(.secondary)
        }
        if let preflight = model.updateFacts.preflight {
          SectionTitle(title: "Preflight").padding(.top, 8)
          Surface { CheckRows(checks: preflight.checks) }
        }
        if !plan.verification.isEmpty {
          SectionTitle(title: "After the update").padding(.top, 8)
          Surface { CheckRows(checks: plan.verification) }
        }
      }
      // Looks again while the page is on screen: macOS prepares an update for an
      // hour, and says nothing to this app when it is done.
      .task {
        while !Task.isCancelled {
          model.lookAtUpdate()
          try? await Task.sleep(nanoseconds: 30_000_000_000)
        }
      }
    }

    private func row(_ step: UpdateStep) -> some View {
      HStack(alignment: .firstTextBaseline, spacing: 8) {
        Image(systemName: step.state.symbol).foregroundStyle(step.state.color)
          .accessibilityLabel(step.state.label)
        VStack(alignment: .leading, spacing: 4) {
          Text("\(step.kind.rawValue). \(step.kind.title)").font(Style.value)
          Text(step.text).font(Style.caption).foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
            .textSelection(.enabled)
          HStack(spacing: Style.spacing) { actions(step) }.controlSize(.small)
            .disabled(AppModel.sample != nil)
        }
      }
    }

    /// A start that can't install an update has no button for one.
    @ViewBuilder private func actions(_ step: UpdateStep) -> some View {
      switch step.kind {
      case .ready, .verify: EmptyView()
      case .preflight:
        if model.isReadyForUpdates {
          Button("Run Preflight…", action: model.runPreflight)
            .disabled(model.updateBusy || model.updateFacts.isPreparing)
        }
      case .prepare:
        if model.updateFacts.isPreparing {
          Button("Stop…", action: model.stopPreparing).disabled(model.updateBusy)
          if let percent = model.updateFacts.lastRun?.percent {
            ProgressView(value: Double(percent) / 100).frame(maxWidth: 240)
              .accessibilityLabel("Download")
            // Apart from the step's text, and with digits of one width, so that
            // nothing wraps or moves when it grows.
            Text("\(percent) %").font(Style.caption.monospacedDigit())
              .foregroundStyle(.secondary).lineLimit(1).fixedSize()
              .accessibilityHidden(true)
          }
        } else if model.updateFacts.mayBeQueued {
          Button("Look Again…", action: model.lookForQueuedInstall).disabled(model.updateBusy)
        } else if model.isReadyForUpdates {
          Button("Download & Prepare…", action: model.prepareUpdate)
            .disabled(model.updateBusy || !UpdatePlan.canPrepare(model.updateFacts))
        }
      case .install:
        if UpdatePlan.canOpenSoftwareUpdate(model.updateFacts) {
          Button("Open Software Update…", action: model.openSoftwareUpdate)
            .disabled(model.updateBusy)
        }
      }
    }
  }

  extension UpdateStepState {
    fileprivate var symbol: String {
      switch self {
      case .done: return "checkmark.circle.fill"
      case .next: return "arrow.right.circle.fill"
      case .attention: return "exclamationmark.triangle.fill"
      case .waiting: return "circle"
      case .unavailable: return "minus.circle"
      }
    }

    fileprivate var color: Color {
      switch self {
      case .done: return .green
      case .next: return .accentColor
      case .attention: return .orange
      case .waiting, .unavailable: return .secondary
      }
    }

    fileprivate var label: String {
      switch self {
      case .done: return "Done"
      case .next: return "Next"
      case .attention: return "Needs attention"
      case .waiting: return "Waiting"
      case .unavailable: return "Not available"
      }
    }
  }
#endif
