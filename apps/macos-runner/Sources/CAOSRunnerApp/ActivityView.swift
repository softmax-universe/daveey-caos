import AppKit
import CAOSRunnerCore
import SwiftUI

struct ActivityView: View {
    @ObservedObject var model: AppModel
    @Environment(\.theme) private var theme
    @State private var filter = RunFilter()
    @State private var expanded: Set<String> = []

    private var snapshot: RunnerSnapshot? { model.snapshot }

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            kpiStrip
            activeJobs
            recentRuns
        }
        .pageScaffold("Activity Monitor") {
            HStack(spacing: 8) {
                Button(model.allPaused ? "Resume All" : "Pause All") { model.toggleGlobalPause() }
                    .buttonStyle(ThemedButtonStyle(prominent: !model.allPaused))
                Button { model.refresh() } label: { Image(systemName: "arrow.clockwise") }
                    .buttonStyle(ThemedButtonStyle())
                    .help("Refresh")
            }
        }
        .onAppear { model.activityWindowVisible = true }
        .onDisappear { model.activityWindowVisible = false }
    }

    // MARK: KPI strip

    private var kpiStrip: some View {
        HStack(spacing: 12) {
            kpi(
                title: connectionTitle, detail: snapshot?.serverURL.map { shorten($0) } ?? "no daemon",
                color: connectionColor)
            kpi(
                title: "\(snapshot?.activeCount ?? 0) / \(snapshot?.totalSlots ?? 0)", detail: "Active slots",
                color: theme.accent)
            kpi(
                title: "\(snapshot?.recentRuns.count ?? 0) runs",
                detail: "\(snapshot?.failedRunCount ?? 0) failed",
                color: (snapshot?.failedRunCount ?? 0) > 0 ? theme.danger : theme.success)
            kpi(
                title: "\(Formatting.bytes(snapshot?.storage?.cacheBytes ?? 0)) cache",
                detail: "\(Formatting.bytes(snapshot?.storage?.freeDiskBytes ?? 0)) free", color: theme.muted)
        }
    }

    private var connectionTitle: String {
        guard let snapshot else { return "Offline" }
        return snapshot.serverConnected ? "Connected" : "Reconnecting"
    }

    private var connectionColor: Color {
        guard let snapshot else { return theme.danger }
        return snapshot.serverConnected ? theme.success : theme.warning
    }

    private func shorten(_ url: String) -> String {
        url.count > 24 ? String(url.prefix(23)) + "…" : url
    }

    private func kpi(title: String, detail: String, color: Color) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Circle().fill(color).frame(width: 8, height: 8)
                Text(title).font(theme.body(.semibold))
            }
            Text(detail).font(theme.caption()).foregroundColor(theme.muted).lineLimit(1)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(theme.surface)
        .clipShape(RoundedRectangle(cornerRadius: SoftmaxDesignTokens.cardCornerRadius))
        .overlay(
            RoundedRectangle(cornerRadius: SoftmaxDesignTokens.cardCornerRadius)
                .stroke(theme.border, lineWidth: theme.borderWidth))
    }

    // MARK: active jobs

    private var activeJobs: some View {
        let slots = snapshot?.activeSlots ?? []
        return Card("Active Jobs", footer: idleSummary) {
            if slots.isEmpty {
                Text(snapshot == nil ? "Runner daemon is not running." : "No jobs running.")
                    .font(theme.body()).foregroundColor(theme.muted)
                    .padding(14)
            } else {
                ForEach(Array(slots.enumerated()), id: \.element.id) { index, slot in
                    if index > 0 { RowDivider() }
                    activeRow(slot)
                }
            }
        }
    }

    private var idleSummary: String? {
        guard let snapshot, !snapshot.profiles.isEmpty else { return nil }
        let parts = snapshot.profiles.compactMap { profile -> String? in
            let idle = max(0, profile.configuredSlots - snapshot.activeCount(forProfile: profile.name))
            return idle > 0 ? "\(profile.name) (\(idle))" : nil
        }
        return parts.isEmpty ? nil : "Idle slots: " + parts.joined(separator: ", ")
    }

    private func activeRow(_ slot: ActiveSlot) -> some View {
        let live = model.liveProcesses[slot.slotID]
        return VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 10) {
                Pill(text: "\(slot.profile) · slot \(slot.slotID)", color: theme.accent)
                Text(live?.shortCommand ?? slot.phase.rawValue)
                    .font(theme.mono(12)).lineLimit(1)
                Spacer()
                Text(Formatting.duration(slot.elapsed(now: model.now))).font(theme.mono(12))
                if let live {
                    Text(Formatting.bytes(live.rssBytes)).font(theme.mono(12)).foregroundColor(theme.muted)
                }
                if slot.cancelRequested {
                    Pill(text: "Stopping…", color: theme.warning)
                } else {
                    Button { model.cancel(slot: slot.slotID) } label: { Image(systemName: "stop.fill") }
                        .buttonStyle(ThemedButtonStyle(destructive: true))
                        .help("Stop this job")
                }
            }
            Text("arg_tree \(Formatting.shortHash(slot.argTree)) · nonce \(Formatting.shortHash(slot.nonce))")
                .font(theme.mono()).foregroundColor(theme.muted)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }

    // MARK: recent runs

    private var recentRuns: some View {
        let all = snapshot?.recentRuns ?? []
        let runs = Array(filter.apply(all.reversed()).prefix(100))
        return VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("RECENT RUNS (SESSION)").font(theme.caption(.semibold)).foregroundColor(theme.muted)
                Spacer()
                Picker("", selection: Binding(get: { filter.outcome }, set: { filter.outcome = $0 })) {
                    Text("All outcomes").tag(RunOutcome?.none)
                    ForEach(RunOutcome.allCases.filter { $0 != .unknown }, id: \.self) {
                        Text($0.label).tag(RunOutcome?.some($0))
                    }
                }
                .labelsHidden().frame(width: 140)
                TextField("Search SHA…", text: $filter.search)
                    .textFieldStyle(.roundedBorder).frame(width: 150)
            }
            Card {
                if runs.isEmpty {
                    Text("No runs yet.").font(theme.body()).foregroundColor(theme.muted).padding(14)
                } else {
                    ForEach(Array(runs.enumerated()), id: \.element.id) { index, run in
                        if index > 0 { RowDivider() }
                        runRow(run)
                    }
                }
            }
        }
    }

    private func color(_ outcome: RunOutcome) -> Color {
        switch outcome {
        case .ok: return theme.success
        case .cancelled: return theme.muted
        case .timedOut: return theme.warning
        case .failed, .authRejected, .unknown: return theme.danger
        }
    }

    private func runRow(_ run: RecentRun) -> some View {
        let isOpen = expanded.contains(run.id)
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 10) {
                Pill(text: run.outcome.label, color: color(run.outcome)).frame(width: 110, alignment: .leading)
                Text(run.profile).font(theme.body())
                Text(Formatting.shortHash(run.argTree)).font(theme.mono(12))
                Spacer()
                if let code = run.exitCode, code != 0 {
                    Text("rc=\(code)").font(theme.mono(12)).foregroundColor(theme.danger)
                }
                Text(Formatting.runDuration(milliseconds: run.durationMs)).font(theme.mono(12))
                Text(Formatting.relativeAge(from: run.startedAtUnix, now: model.now))
                    .font(theme.caption()).foregroundColor(theme.muted)
                Image(systemName: isOpen ? "chevron.down" : "chevron.right").foregroundColor(theme.muted)
            }
            .contentShape(Rectangle())
            .onTapGesture {
                if isOpen { expanded.remove(run.id) } else { expanded.insert(run.id) }
            }
            if isOpen {
                VStack(alignment: .leading, spacing: 6) {
                    Text("arg_tree \(run.argTree)").font(theme.mono()).textSelection(.enabled)
                    Text("nonce \(run.nonce)").font(theme.mono()).textSelection(.enabled)
                    if let tail = run.logTail, !tail.isEmpty {
                        ScrollView {
                            Text(tail).font(theme.mono()).textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                        .frame(maxHeight: 140).padding(8)
                        .background(theme.background)
                        .clipShape(RoundedRectangle(cornerRadius: SoftmaxDesignTokens.controlCornerRadius))
                    }
                    Button("Copy SHA") {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(run.argTree, forType: .string)
                    }
                    .buttonStyle(ThemedButtonStyle())
                }
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }
}
