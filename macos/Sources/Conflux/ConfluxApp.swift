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

final class Panel: NSPanel {
    var dismiss: (() -> Void)?

    override var canBecomeKey: Bool { true }

    override func cancelOperation(_ sender: Any?) {
        dismiss?()
    }
}

@MainActor
final class StatusController: NSObject, NSWindowDelegate, NSApplicationDelegate {
    private let model: Model
    private let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
    private let panel: Panel
    private let highlight = NSWindow(contentRect: .zero, styleMask: .borderless, backing: .buffered, defer: true)
    private let glass: NSView = {
        if #available(macOS 26, *) { return NSGlassEffectView() }
        return NSView()
    }()
    private let capsule = NSView()
    private let icon = NSImageView()
    private let host: NSHostingView<AnyView>
    private var changes: AnyCancellable?
    private var outsideClicks: Any?
    private let systemCapsuleLag: TimeInterval = 0.008
    private var opens = 0
    private var appearanceChange: NSKeyValueObservation?
    private var closedAt = Date.distantPast

    init(model: Model) {
        self.model = model
        host = NSHostingView(rootView: AnyView(MenuView().environmentObject(model)))
        panel = Panel(
            contentRect: .zero,
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: true
        )
        super.init()
        panel.contentView = host
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = false
        panel.hidesOnDeactivate = false
        panel.level = .popUpMenu
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        panel.delegate = self
        panel.dismiss = { [weak self] in self?.close() }
        highlight.isOpaque = false
        highlight.backgroundColor = .clear
        highlight.hasShadow = false
        highlight.ignoresMouseEvents = true
        highlight.level = .statusBar
        highlight.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        capsule.wantsLayer = true
        glass.wantsLayer = true
        glass.layer?.masksToBounds = true
        icon.contentTintColor = .labelColor
        icon.setAccessibilityElement(false)
        highlight.contentView?.addSubview(glass)
        highlight.contentView?.addSubview(capsule)
        highlight.contentView?.addSubview(icon)
        if #unavailable(macOS 26) {
            item.button?.wantsLayer = true
            item.button?.layer?.cornerRadius = 6
        }
        item.button?.target = self
        item.button?.action = #selector(toggle)
        updateIcon()
        appearanceChange = item.button?.observe(\.effectiveAppearance) { [weak self] _, _ in
            Task { @MainActor in
                if self?.highlight.isVisible == true { self?.showHighlight() }
            }
        }
        changes = model.objectWillChange.sink { [weak self] in
            DispatchQueue.main.async { self?.modelChanged() }
        }
        NotificationCenter.default.addObserver(
            self, selector: #selector(close), name: NSApplication.didResignActiveNotification, object: nil
        )
        NotificationCenter.default.addObserver(
            self, selector: #selector(updateIcon), name: NSWindow.didChangeOcclusionStateNotification, object: highlight
        )
    }

    private func modelChanged() {
        updateIcon()
        if panel.isVisible { place() }
        if highlight.isVisible { showHighlight() }
    }

    private var highlightDrawsIcon: Bool {
        highlight.isVisible && highlight.contentView?.isHidden == false && highlight.occlusionState.contains(.visible)
    }

    @objc private func updateIcon() {
        let image = MenuBarIcon.image(badge: model.attention, dimmed: model.isDown)
        icon.image = image
        item.button?.image = highlightDrawsIcon ? NSImage(size: image.size) : image
        item.button?.setAccessibilityLabel(model.needsAttention ? "conflux needs attention" : "conflux")
    }

    @objc private func toggle() {
        if panel.isVisible {
            close()
        } else if Date().timeIntervalSince(closedAt) > 0.3 {
            open(clicked: true)
        }
    }

    private func open(clicked: Bool) {
        opens += 1
        model.menuOpened()
        place()
        NSApp.activate(ignoringOtherApps: true)
        glass.isHidden = true
        capsule.isHidden = true
        highlight.contentView?.isHidden = false
        showHighlight()
        CATransaction.flush()
        panel.makeKeyAndOrderFront(nil)
        if #available(macOS 26, *), clicked {
            revealHighlightAfterRelease(opens)
        } else {
            revealHighlight()
        }
        outsideClicks = NSEvent.addGlobalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown]) { [weak self] _ in
            Task { @MainActor in self?.close() }
        }
    }

    @objc private func close() {
        guard panel.isVisible else { return }
        highlight.contentView?.isHidden = true
        updateIcon()
        CATransaction.flush()
        highlight.orderOut(nil)
        panel.orderOut(nil)
        closedAt = Date()
        if #unavailable(macOS 26) {
            item.button?.layer?.backgroundColor = nil
        }
        model.menuClosed()
        if let outsideClicks {
            NSEvent.removeMonitor(outsideClicks)
            self.outsideClicks = nil
        }
    }

    private func revealHighlightAfterRelease(_ open: Int) {
        let pressed = CGEventSource.buttonState(.hidSystemState, button: .left)
        let sinceRelease = CGEventSource.secondsSinceLastEventType(.hidSystemState, eventType: .leftMouseUp)
        let wait = pressed ? 0.004 : systemCapsuleLag - sinceRelease
        DispatchQueue.main.asyncAfter(deadline: .now() + max(0, wait)) { [weak self] in
            guard let self, self.opens == open, self.highlight.isVisible else { return }
            if pressed { return self.revealHighlightAfterRelease(open) }
            self.revealHighlight()
        }
    }

    private func revealHighlight() {
        glass.isHidden = false
        capsule.isHidden = false
        updateIcon()
        CATransaction.flush()
    }

    private func showHighlight() {
        guard let button = item.button, let anchor = button.window else { return }
        guard #available(macOS 26, *) else {
            button.effectiveAppearance.performAsCurrentDrawingAppearance {
                button.layer?.backgroundColor = NSColor.labelColor.withAlphaComponent(0.18).cgColor
            }
            return
        }
        let screen = anchor.screen?.frame ?? .zero
        let menuBarTop = anchor.screen?.visibleFrame.maxY ?? screen.maxY
        let offCenter = (screen.maxY + menuBarTop) / 2 - anchor.frame.midY
        let centering = menuBarTop < screen.maxY ? min(max(offCenter, -1), 1) : 0
        let bounds = anchor.convertToScreen(button.convert(button.bounds, to: nil)).offsetBy(dx: 0, dy: centering)
        let rect = bounds.insetBy(dx: -2, dy: -1)
        let frame = rect.integral
        highlight.setFrame(frame, display: false)
        highlight.appearance = button.effectiveAppearance
        glass.frame = rect.offsetBy(dx: -frame.minX, dy: -frame.minY)
        (glass as? NSGlassEffectView)?.cornerRadius = rect.height / 2
        capsule.frame = glass.frame
        for layer in [glass.layer, capsule.layer] {
            layer?.cornerRadius = rect.height / 2
            layer?.cornerCurve = .continuous
        }
        button.effectiveAppearance.performAsCurrentDrawingAppearance {
            capsule.layer?.backgroundColor = NSColor.labelColor.withAlphaComponent(0.06).cgColor
        }
        let size = icon.image?.size ?? .zero
        let glyph = CGRect(
            x: bounds.midX + 0.5 - frame.minX - size.width / 2,
            y: bounds.midY - frame.minY - size.height / 2,
            width: size.width,
            height: size.height
        )
        icon.frame = highlight.contentView?.backingAlignedRect(glyph, options: .alignAllEdgesNearest) ?? glyph
        let appearances: [NSAppearance.Name] = [
            .aqua, .vibrantDark, .accessibilityHighContrastAqua, .accessibilityHighContrastVibrantDark,
        ]
        icon.appearance = NSAppearance(named: button.effectiveAppearance.bestMatch(from: appearances) ?? .aqua)
        highlight.orderFront(nil)
    }

    private func place() {
        guard let button = item.button, let anchor = button.window else { return }
        let size = host.fittingSize
        let below = anchor.convertToScreen(button.convert(button.bounds, to: nil))
        let screen = (anchor.screen ?? NSScreen.main)?.visibleFrame ?? .zero
        let margin = MenuView.shadowMargin
        var x = below.midX - size.width / 2
        x = min(max(x, screen.minX - margin + 8), screen.maxX - size.width + margin - 8)
        panel.setFrame(
            CGRect(x: x, y: below.minY - size.height + margin - 10, width: size.width, height: size.height),
            display: true
        )
    }

    func windowDidResignKey(_ notification: Notification) {
        close()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !panel.isVisible { open(clicked: false) }
        return false
    }
}

enum MenuBarIcon {
    private static let logo: CGPath? = Bundle.main.url(forResource: "icon", withExtension: "svg")
        .flatMap { try? String(contentsOf: $0, encoding: .utf8) }
        .flatMap(Logo.path(svg:))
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
            if let logo {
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
