import AppKit
import Combine
import SwiftUI

@main
enum Main {
    @MainActor static var controller: StatusController?

    @MainActor static func main() {
        let arguments = CommandLine.arguments
        if let flag = arguments.firstIndex(of: "--snapshot"), flag + 1 < arguments.count {
            Snapshot.run(to: URL(fileURLWithPath: arguments[flag + 1]))
        }
        let others = NSRunningApplication.runningApplications(withBundleIdentifier: Bundle.main.bundleIdentifier ?? "")
            .filter { $0.processIdentifier != getpid() }
        if !others.isEmpty { exit(0) }
        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)
        controller = StatusController(model: Model())
        app.delegate = controller
        app.run()
    }
}

@MainActor
final class StatusController: NSObject, NSApplicationDelegate, NSMenuDelegate {
    private let model: Model
    private let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
    private let menu = NSMenu()
    private let host: NSHostingView<AnyView>
    private let content = NSMenuItem()
    private let quit = NSMenuItem(title: "Quit", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
    private var changes: AnyCancellable?
    private var closedAt = -TimeInterval.infinity

    init(model: Model) {
        self.model = model
        host = NSHostingView(rootView: AnyView(MenuView().environmentObject(model)))
        super.init()
        content.view = host
        menu.addItem(content)
        quit.target = NSApp
        quit.isHidden = true
        quit.allowsKeyEquivalentWhenHidden = true
        menu.addItem(quit)
        menu.autoenablesItems = false
        menu.delegate = self
        item.menu = menu
        updateIcon()
        model.closeMenu = { [weak self] in self?.menu.cancelTracking() }
        changes = model.objectWillChange.sink { [weak self] in
            DispatchQueue.main.async { self?.modelChanged() }
        }
    }

    private func modelChanged() {
        updateIcon()
        quit.isEnabled = model.busy == nil
        fit()
    }

    private func updateIcon() {
        item.button?.image = MenuBarIcon.image(badge: model.attention, dimmed: model.isDown)
        item.button?.setAccessibilityLabel(model.attention != nil ? "conflux needs attention" : "conflux")
    }

    private func redrawControlsInOpenMenuWindow() {
        content.view = nil
        content.view = host
    }

    private func fit() {
        let size = host.fittingSize
        if host.frame.size != size { host.setFrameSize(size) }
    }

    func menuWillOpen(_ menu: NSMenu) {
        model.menuOpened()
        fit()
        RunLoop.main.perform(inModes: [.eventTracking]) { [weak self] in
            MainActor.assumeIsolated { self?.redrawControlsInOpenMenuWindow() }
        }
    }

    func menuDidClose(_ menu: NSMenu) {
        closedAt = ProcessInfo.processInfo.systemUptime
        model.menuClosed()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        RunLoop.main.perform(inModes: [.default]) { [weak self] in
            MainActor.assumeIsolated {
                guard let self, ProcessInfo.processInfo.systemUptime - self.closedAt > 0.5 else { return }
                self.item.button?.performClick(nil)
            }
        }
        return false
    }
}

enum MenuBarIcon {
    private struct Key: Hashable {
        let badge: NSColor?
        let dimmed: Bool
    }

    private static var cache: [Key: NSImage] = [:]

    static func image(badge: NSColor?, dimmed: Bool) -> NSImage {
        let key = Key(badge: badge, dimmed: dimmed)
        if let image = cache[key] { return image }
        let badged = badge != nil
        let image = NSImage(size: NSSize(width: 18, height: 18), flipped: true) { rect in
            guard let context = NSGraphicsContext.current?.cgContext else { return false }
            let glyph = badged ? NSColor.labelColor.withAlphaComponent(dimmed ? 0.55 : 1) : NSColor.black
            context.setFillColor(glyph.cgColor)
            if let logo = Logo.bundledSmall {
                Logo.draw(logo, in: rect.insetBy(dx: 1.5, dy: 1), context: context)
            } else {
                context.fillEllipse(in: rect.insetBy(dx: 4, dy: 4))
            }
            if let badge {
                let dot = CGRect(x: rect.maxX - 6.5, y: rect.maxY - 7.5, width: 6.5, height: 6.5)
                context.setBlendMode(.clear)
                context.fillEllipse(in: dot.insetBy(dx: -2.5, dy: -2.5))
                context.setBlendMode(.normal)
                context.setFillColor(badge.cgColor)
                context.fillEllipse(in: dot)
            }
            return true
        }
        image.isTemplate = !badged
        image.cacheMode = .never
        cache[key] = image
        return image
    }
}
