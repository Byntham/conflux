import AppKit
import SwiftUI

struct MenuView: View {
    static let shadowMargin: CGFloat = 40
    @EnvironmentObject var model: Model

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Header()
            Separator()
            content
            if let failure = model.failure {
                Text(failure)
                    .font(.system(size: 11))
                    .foregroundStyle(Palette.bad)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.horizontal, 14)
                    .padding(.top, 6)
            }
            if (model.phase == .ready || model.phase == .waiting) && (model.showsUpdateCard || !model.guestsWaiting.isEmpty) {
                Spacer().frame(height: 10)
            } else {
                Separator()
            }
            Actions()
        }
        .padding(.top, 10)
        .padding(.bottom, 8)
        .frame(width: 340)
        .fixedSize(horizontal: false, vertical: true)
        .panelBackground(cornerRadius: 16)
        .shadow(color: .black.opacity(0.22), radius: 14, y: 8)
        .padding(Self.shadowMargin)
    }

    @ViewBuilder private var content: some View {
        switch model.phase {
        case .loading:
            Notice(title: "Connecting to conflux…", detail: nil)
        case .outsideApplications:
            Notice(
                title: "Move Conflux to Applications",
                detail: "Conflux updates itself in place, so it has to run from an Applications folder. Drag it into the Applications folder in your home folder, then open it again."
            ) {
                Button("Show in Finder") { model.revealInFinder() }.glassButton(prominent: true)
            }
        case .notSetUp:
            Notice(
                title: "conflux isn't set up on this Mac",
                detail: "Link this Mac to the hub on another machine, or make this Mac the hub that holds your accounts."
            ) {
                Button("Link to a hub") { model.setUp(asHub: false) }.glassButton(prominent: true)
                Button("Make this the hub") { model.setUp(asHub: true) }.glassButton()
            }
        case .notRunning:
            Notice(
                title: "conflux isn't running",
                detail: model.routing == true
                    ? "Start conflux to reconnect your coding tools. To use their own logins, turn off routing below, then restart them."
                    : "Your coding tools can't reach it until it starts."
            ) {
                Button("Start conflux") { model.start() }.glassButton(prominent: true)
            }
        case .waiting:
            Notice(title: "Waiting to be linked", detail: waitingDetail) {
                VStack(alignment: .leading, spacing: 8) {
                    ForEach(model.hubs ?? []) { hub in
                        Button(hub.linkTitle) { model.link(to: hub) }.glassButton(prominent: true)
                    }
                    Button("Make this the hub") { model.setUp(asHub: true) }.glassButton()
                }
                .disabled(model.busy != nil)
            }
            UpdateBanner()
        case let .problem(message):
            Notice(title: "conflux reported a problem", detail: message)
        case .hubUnreachable:
            Notice(
                title: "Can't reach the hub",
                detail: "The hub isn't answering. To keep working, turn off routing below, then restart your coding tools."
            )
        case .notApproved:
            if model.node?.access?.state == "pending" {
                Notice(
                    title: "Waiting for \(model.node?.owner ?? "the hub's owner") to approve this Mac",
                    detail: "Your coding tools use this Mac's own logins until then."
                )
            } else {
                Notice(
                    title: "\(model.node?.owner ?? "The hub's owner") didn't approve this Mac",
                    detail: "Your coding tools use this Mac's own logins. You can ask again."
                ) {
                    Button("Ask again") { model.askAgain() }.glassButton(prominent: true)
                }
            }
        case .ready:
            Accounts()
            GuestBanner()
            UpdateBanner()
        }
    }
}

extension MenuView {
    private var waitingDetail: String {
        guard let hubs = model.hubs else { return "Looking for your hub on the tailnet…" }
        switch hubs.count {
        case 0: return "No hub found on your tailnet. On your hub's dashboard, open Machines and click Find machines."
        case 1 where hubs[0].guest == true:
            return "Found \(hubs[0].name) on your tailnet. Joining sends the coding tools on this Mac through \(hubs[0].owner ?? "its owner")'s hub, once they approve."
        case 1: return "Found your hub, \(hubs[0].name), on your tailnet. Linking sends the coding tools on this Mac through it."
        default: return "Found \(hubs.count) hubs on your tailnet. Pick the one to link this Mac to."
        }
    }
}

struct Header: View {
    @EnvironmentObject var model: Model

    var body: some View {
        HStack(spacing: 10) {
            if let logo = Logo.bundledSmall {
                LogoShape(logo: Path(logo))
                    .fill(LinearGradient(colors: [Palette.logoFrom, Palette.logoTo], startPoint: .topLeading, endPoint: .bottomTrailing))
                    .frame(width: 30, height: 30)
            }
            VStack(alignment: .leading, spacing: 1) {
                Text("conflux").font(.system(size: 13, weight: .semibold))
                if !model.roleLine.isEmpty {
                    Text(model.roleLine)
                        .font(.system(size: 11))
                        .foregroundStyle(Palette.muted)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
            }
            Spacer(minLength: 8)
            if let busy = model.busy {
                ProgressView().controlSize(.small)
                Text(busy).font(.system(size: 11)).foregroundStyle(Palette.muted)
            } else {
                StatusDot()
            }
        }
        .padding(.horizontal, 14)
    }
}

struct LogoShape: Shape {
    let logo: Path

    func path(in rect: CGRect) -> Path {
        let bounds = logo.boundingRect
        let scale = min(rect.width / bounds.width, rect.height / bounds.height)
        return logo.applying(
            CGAffineTransform(translationX: rect.midX - bounds.midX * scale, y: rect.midY - bounds.midY * scale)
                .scaledBy(x: scale, y: scale)
        )
    }
}

struct StatusDot: View {
    @EnvironmentObject var model: Model

    var body: some View {
        let (color, label) = summary
        if !label.isEmpty {
            HStack(spacing: 5) {
                Circle().fill(color).frame(width: 7, height: 7)
                Text(label).font(.system(size: 11)).foregroundStyle(Palette.muted)
            }
        }
    }

    private var summary: (Color, String) {
        switch model.phase {
        case .ready:
            if model.accounts.isEmpty { return (Palette.meter, "No accounts") }
            let ready = "\(model.readyCount) of \(model.accounts.count) ready"
            switch model.attention {
            case .systemRed?: return (Color(nsColor: .systemRed), model.problemSummary ?? ready)
            case let color?: return (Color(nsColor: color), ready)
            case nil: return (Palette.ok, ready)
            }
        case .notRunning:
            return (Color(nsColor: .systemRed), "")
        case .hubUnreachable:
            return (Color(nsColor: .systemRed), "Offline")
        case .waiting:
            return (Color(nsColor: .systemOrange), "Waiting")
        default:
            return (.clear, "")
        }
    }
}

struct Notice<Buttons: View>: View {
    let title: String
    let detail: String?
    @ViewBuilder var buttons: Buttons

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).font(.system(size: 13, weight: .semibold))
            if let detail {
                Text(detail)
                    .font(.system(size: 11))
                    .foregroundStyle(Palette.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack(spacing: 8) { buttons }
                .padding(.top, 4)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 4)
    }
}

extension Notice where Buttons == EmptyView {
    init(title: String, detail: String?) {
        self.init(title: title, detail: detail) { EmptyView() }
    }
}

struct Accounts: View {
    @EnvironmentObject var model: Model

    var body: some View {
        if model.accounts.isEmpty {
            Notice(
                title: "No accounts yet",
                detail: "Add an account from the dashboard."
            ) {
                Button("Add account…") { model.openDashboard() }.glassButton(prominent: true)
            }
        } else {
            VStack(alignment: .leading, spacing: 14) {
                HStack(spacing: 8) {
                    Text("Pools")
                    Spacer()
                    Text("Left").frame(width: 34, alignment: .trailing)
                    Text("Next refill").frame(width: 92, alignment: .trailing)
                }
                .font(.system(size: 11))
                .foregroundStyle(Palette.muted)
                VStack(alignment: .leading, spacing: 16) {
                    ForEach(model.pools) { pool in
                        PoolRow(pool: pool, now: model.now, openDashboard: model.openDashboard)
                    }
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 4)
        }
    }
}

struct PoolRow: View {
    let pool: Pool
    let now: Date
    let openDashboard: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(pool.name).font(.system(size: 13, weight: .medium))
                Spacer(minLength: 6)
                status
            }
            let windows = pool.windows(now: now)
            ForEach(windows) { bar in
                Meter(window: bar.window, refillPct: bar.refillPct, now: now)
            }
            if pool.accounts.contains(where: { $0.needsLogin != nil }) {
                Button("Log in again in the dashboard", action: openDashboard)
                    .buttonStyle(LinkButton())
                    .font(.system(size: 13))
            } else if windows.isEmpty && pool.accounts.contains(where: { $0.enabled && $0.billingBlocked == nil }) {
                Text("No usage data yet")
                    .font(.system(size: 11))
                    .foregroundStyle(Palette.muted)
            }
        }
        .opacity(pool.accounts.contains(where: \.enabled) ? 1 : 0.55)
    }

    @ViewBuilder private var status: some View {
        let states = pool.accounts.map { $0.state(now: now) }.filter { $0 != .disabled }
        let cooling = states.compactMap(\.coolingUntil)
        if states.isEmpty {
            StatePill(state: .disabled, now: now)
        } else if states.allSatisfy({ $0 == states[0] }) {
            StatePill(state: states[0], now: now)
        } else if !cooling.isEmpty && cooling.count == states.count {
            StatePill(state: .cooling(until: cooling.min() ?? now), now: now)
        } else if states.allSatisfy(\.canServe) {
            StatePill(state: states.first { $0 != .ready } ?? .ready, now: now)
        } else {
            let ready = states.filter(\.canServe).count
            let problem = states.contains(where: \.isProblem)
            Pill(
                text: "\(ready) of \(states.count) ready",
                color: problem ? Palette.bad : Palette.warn,
                tint: problem ? Palette.badFill : Palette.warnFill
            )
        }
    }
}

struct StatePill: View {
    let state: AccountState
    let now: Date

    var body: some View {
        switch state {
        case .ready:
            HStack(spacing: 5) {
                Circle().fill(Palette.ok).frame(width: 6, height: 6)
                Text("Ready").font(.system(size: 11)).foregroundStyle(Palette.muted)
            }
        case .disabled:
            Text("Disabled").font(.system(size: 11)).foregroundStyle(Palette.muted)
        default:
            let (text, color, tint) = problem
            Pill(text: text, color: color, tint: tint)
        }
    }

    private var problem: (String, Color, Color) {
        switch state {
        case .needsLogin: return ("Needs login", Palette.bad, Palette.badFill)
        case .billingBlocked: return ("Billing blocked", Palette.bad, Palette.badFill)
        case let .cooling(until): return ("Cooling \(Countdown.text(until, now: now))", Palette.warn, Palette.warnFill)
        case .quotaFull: return ("Out of quota", Palette.warn, Palette.warnFill)
        case let .modelsCooling(n): return ("\(n) \(n == 1 ? "model" : "models") cooling", Palette.warn, Palette.warnFill)
        case .ready, .disabled: return ("", .clear, .clear)
        }
    }
}

struct Pill: View {
    let text: String
    let color: Color
    let tint: Color

    var body: some View {
        Text(text)
            .font(.system(size: 10.5, weight: .semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 7)
            .padding(.vertical, 2)
            .background(tint.opacity(0.2), in: Capsule())
            .background(Palette.pillBase, in: Capsule())
            .lineLimit(1)
            .fixedSize()
    }
}

struct Meter: View {
    let window: UsageWindow
    let refillPct: Double
    let now: Date

    var body: some View {
        let left = 100 - min(100, max(0, window.usedPct.rounded()))
        HStack(spacing: 8) {
            Text(name)
                .font(.system(size: 11))
                .foregroundStyle(Palette.muted)
                .frame(width: 42, alignment: .leading)
            GeometryReader { geometry in
                ZStack(alignment: .leading) {
                    Capsule().fill(Palette.track)
                    Capsule()
                        .fill(color(left))
                        .frame(width: max(left > 0 ? 4 : 0, geometry.size.width * left / 100))
                }
            }
            .frame(height: 6)
            Text("\(Int(left))%")
                .font(.system(size: 11).monospacedDigit())
                .foregroundStyle(left <= 0 ? Palette.bad : left <= 20 ? Palette.warn : .primary)
                .frame(width: 34, alignment: .trailing)
            Text(refill.map { "+\($0.gain)% \($0.wait)" } ?? "")
                .font(.system(size: 11).monospacedDigit())
                .foregroundStyle(Palette.muted)
                .frame(width: 92, alignment: .trailing)
                .lineLimit(1)
        }
        .help("\(Int(left))% of the \(name) limit left, averaged across accounts" + (refill.map { ". Next refill: +\($0.gain)% in \($0.wait)" } ?? ""))
    }

    private var refill: (gain: Int, wait: String)? {
        guard let at = window.resetsAt else { return nil }
        return (Int(refillPct.rounded()), Countdown.text(at, now: now))
    }

    private func color(_ left: Double) -> Color {
        left <= 20 ? Palette.warnFill : Palette.meter
    }

    private var name: String {
        switch window.key {
        case "five_hour": return "5 hour"
        case "seven_day": return "7 day"
        default:
            guard let seconds = window.durationSecs else { return window.key }
            let hours = Double(seconds) / 3600
            return hours >= 48 ? "\(Int((hours / 24).rounded())) day" : "\(Int(hours.rounded())) hour"
        }
    }
}

enum Countdown {
    static func text(_ date: Date, now: Date) -> String {
        var seconds = Int(date.timeIntervalSince(now).rounded())
        if seconds <= 0 { return "now" }
        let days = seconds / 86400
        seconds -= days * 86400
        let hours = seconds / 3600
        seconds -= hours * 3600
        let minutes = seconds / 60
        if days > 0 { return hours > 0 ? "\(days)d \(hours)h" : "\(days)d" }
        if hours > 0 { return minutes > 0 ? "\(hours)h \(minutes)m" : "\(hours)h" }
        return "\(max(1, minutes))m"
    }
}

struct GuestBanner: View {
    @EnvironmentObject var model: Model

    var body: some View {
        let waiting = model.guestsWaiting
        if waiting.count == 1 {
            Banner(icon: "person.badge.plus", title: "\(waiting[0].hostname) wants to join", detail: waiting[0].user ?? "Tagged machine", detailLines: 1) {
                Button("Deny") { model.decide(waiting[0], approve: false) }.glassButton()
                Button("Approve") { model.decide(waiting[0], approve: true) }.glassButton(prominent: true)
            }
        } else if !waiting.isEmpty {
            Banner(
                icon: "person.badge.plus",
                title: "\(waiting.count) machines want to join",
                detail: waiting.map(\.hostname).joined(separator: ", ")
            ) {
                Button("Review") { model.openDashboard() }.glassButton()
            }
        }
    }
}

struct UpdateBanner: View {
    @EnvironmentObject var model: Model

    var body: some View {
        if model.updating {
            Banner(icon: "arrow.down.circle", title: "Updating…", detail: "Machines switch over as they finish their current requests.") {
                ProgressView().controlSize(.small)
            }
        } else if let failure = model.updateFailure {
            Banner(icon: "arrow.down.circle", title: "An update failed", detail: failure) {
                Button("Try again") { model.updateAll() }.glassButton()
            }
        } else if let latest = model.latestVersion {
            let behind = model.outdatedMachines
            Banner(
                icon: "arrow.down.circle",
                title: "Update available",
                detail: behind.count == 1
                    ? "\(model.isThisMac(behind[0]) ? "This Mac" : behind[0].hostname) · v\(behind[0].version) → v\(latest)"
                    : "\(behind.count) machines · v\(latest)"
            ) {
                Button(behind.count == 1 ? "Update" : "Update all") { model.updateAll() }
                    .glassButton()
            }
        }
    }
}

struct Banner<Trailing: View>: View {
    let icon: String
    let title: String
    let detail: String
    var detailLines: Int?
    @ViewBuilder var trailing: Trailing

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: icon)
                .font(.system(size: 16))
                .foregroundStyle(Palette.muted)
                .frame(width: 22)
            VStack(alignment: .leading, spacing: 1) {
                Text(title).font(.system(size: 13, weight: .medium))
                Text(detail)
                    .font(.system(size: 11))
                    .foregroundStyle(Palette.muted)
                    .lineLimit(detailLines)
                    .truncationMode(.middle)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 8)
            trailing
        }
        .padding(.leading, 8)
        .padding(.trailing, 10)
        .padding(.vertical, 10)
        .background(Color.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        .padding(.horizontal, 14)
        .padding(.top, 10)
        .padding(.bottom, 4)
    }
}

struct Actions: View {
    @EnvironmentObject var model: Model

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if let routing = model.routing, model.showsRouting {
                HStack {
                    Text("Route this Mac through conflux").font(.system(size: 13))
                    Spacer()
                    Toggle("", isOn: Binding(get: { routing }, set: { model.setRouting($0) }))
                        .toggleStyle(.switch)
                        .controlSize(.small)
                        .labelsHidden()
                }
                .padding(.horizontal, 9)
                .frame(height: 26)
                .help("Off makes the coding tools on this Mac use their own logins.")
                Separator(inset: 9)
            }
            let showsDashboard = [.ready, .hubUnreachable].contains(model.phase)
            let showsRestart = model.local.serviceInstalled && model.phase != .notRunning
            let showsUpdateCheck = [.ready, .waiting].contains(model.phase) && model.node?.guest != true
            if showsDashboard {
                MenuRow(title: "Open dashboard", action: model.openDashboard)
                if model.node?.guest != true {
                    MenuRow(title: "Add account…", action: model.openDashboard)
                }
            }
            if showsUpdateCheck {
                MenuRow(title: "Check for updates", action: model.checkForUpdates) {
                    if model.upToDate {
                        Text("Up to date").font(.system(size: 13)).opacity(0.62)
                    }
                }
            }
            if showsRestart {
                MenuRow(title: "Restart conflux", action: model.restart)
                    .help("Active coding tool requests through this Mac are cut off.")
            }
            if showsDashboard || showsRestart || showsUpdateCheck {
                Separator(inset: 9)
            }
            MenuRow(title: "Quit menu bar app", action: { NSApp.terminate(nil) }) {
                Text("⌘Q").font(.system(size: 13)).opacity(0.62)
            }
            .keyboardShortcut("q")
            .help("conflux keeps running in the background.")
        }
        .disabled(model.busy != nil)
        .padding(.horizontal, 5)
    }
}

struct Separator: View {
    var inset: CGFloat = 14

    var body: some View {
        Divider()
            .padding(.horizontal, inset)
            .padding(.vertical, 6)
    }
}

struct MenuRow<Trailing: View>: View {
    let title: String
    let action: () -> Void
    @ViewBuilder var trailing: Trailing
    @State private var hovered = false
    @Environment(\.isEnabled) private var isEnabled

    var body: some View {
        Button(action: action) {
            HStack {
                Text(title).font(.system(size: 13))
                Spacer()
                trailing
            }
            .foregroundStyle(hovered && isEnabled ? Color.white : Color.primary)
            .padding(.horizontal, 9)
            .frame(height: 24)
            .contentShape(Rectangle())
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(hovered && isEnabled ? Color.accentColor : .clear)
            )
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
    }
}

extension MenuRow where Trailing == EmptyView {
    init(title: String, action: @escaping () -> Void) {
        self.init(title: title, action: action) { EmptyView() }
    }
}
