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

final class HighlightView: NSView {
    var hoverChanged: (() -> Void)?
    var pressed: (() -> Void)?
    weak var button: NSView?

    override func hitTest(_ point: NSPoint) -> NSView? {
        super.hitTest(point).map { _ in self }
    }

    override func accessibilityHitTest(_ point: NSPoint) -> Any? {
        guard let frame = button?.accessibilityFrame() else { return nil }
        return button?.accessibilityHitTest(NSPoint(x: frame.midX, y: frame.midY))
    }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func mouseDown(with event: NSEvent) {
        if event.modifierFlags.isDisjoint(with: [.command, .control]) { pressed?() }
    }

    override func mouseEntered(with event: NSEvent) {
        hoverChanged?()
    }

    override func mouseExited(with event: NSEvent) {
        hoverChanged?()
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(
            rect: .zero, options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect, .assumeInside], owner: self
        ))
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
    private let highlight = NSPanel(
        contentRect: .zero, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: true
    )
    private let glass: NSView = {
        if #available(macOS 26, *) { return NSGlassEffectView() }
        return NSView()
    }()
    private let capsule = NSView()
    private let highlightView = HighlightView()
    private let icon = NSImageView()
    private let host: NSHostingView<AnyView>
    private var changes: AnyCancellable?
    private var outsideClicks: Any?
    private var pointerWatch: [Any] = []
    private var commandWatch: [Any] = []
    private var appearanceChange: NSKeyValueObservation?
    private var closedAt = Date.distantPast
    private var highlightIconFrame: CFTimeInterval?
    private var covered = false
    private var coverLink: AnyObject?
    private var panelDrawn = false
    private var isOpen = false
    private var buttonPressUp: Any?
    private var releaseLink: AnyObject?
    private var glassHeld = false
    private var statusSlideEnds = CFTimeInterval(0)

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
        highlight.hidesOnDeactivate = false
        highlight.animationBehavior = .none
        highlight.level = .statusBar
        highlight.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        capsule.wantsLayer = true
        glass.wantsLayer = true
        glass.layer?.masksToBounds = true
        icon.contentTintColor = .labelColor
        icon.setAccessibilityElement(false)
        highlight.contentView = highlightView
        highlightView.addSubview(glass)
        highlightView.addSubview(capsule)
        highlightView.addSubview(icon)
        highlightView.pressed = { [weak self] in self?.toggle() }
        highlightView.button = item.button
        highlightView.hoverChanged = { [weak self] in self?.hoverChanged() }
        if #unavailable(macOS 26) {
            item.button?.wantsLayer = true
            item.button?.layer?.cornerRadius = 6
        }
        item.button?.target = self
        item.button?.action = #selector(toggle)
        if #available(macOS 26, *) {
            item.button?.addTrackingArea(NSTrackingArea(
                rect: .zero, options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect], owner: highlightView
            ))
            let moved: () -> Void = { [weak self] in MainActor.assumeIsolated { self?.pointerMoved() } }
            pointerWatch = [
                NSEvent.addGlobalMonitorForEvents(matching: .mouseMoved) { _ in moved() },
                NSEvent.addLocalMonitorForEvents(matching: .mouseMoved) { moved(); return $0 },
            ].compactMap { $0 }
            NotificationCenter.default.addObserver(
                self, selector: #selector(statusMoved), name: NSWindow.didMoveNotification, object: item.button?.window
            )
        }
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
            self, selector: #selector(highlightOcclusionChanged), name: NSWindow.didChangeOcclusionStateNotification,
            object: highlight
        )
    }

    private func modelChanged() {
        updateIcon()
        if panel.isVisible { place() }
        if highlight.isVisible { showHighlight() }
    }

    private func updateIcon() {
        let image = MenuBarIcon.image(badge: model.attention, dimmed: model.isDown)
        let highlightDrawsIcon = highlightIconFrame != nil && highlight.occlusionState.contains(.visible)
        let buttonBlank = highlightDrawsIcon && covered
        icon.image = image
        glass.alphaValue = buttonBlank && isOpen && !glassHeld ? 1 : 0
        capsule.alphaValue = glass.alphaValue
        icon.isHidden = !highlightDrawsIcon
        item.button?.image = buttonBlank ? NSImage(size: image.size) : image
        item.button?.setAccessibilityLabel(model.needsAttention ? "conflux needs attention" : "conflux")
    }

    @objc private func highlightOcclusionChanged() {
        if !highlight.occlusionState.contains(.visible) {
            highlightIconFrame = nil
            covered = false
            stopCoverLink()
        } else if highlight.alphaValue > 0 {
            return hoverChanged()
        }
        updateIcon()
    }

    @objc private func toggle() {
        if panel.isVisible {
            close()
        } else if Date().timeIntervalSince(closedAt) > 0.3 {
            open(buttonHeld: NSApp.currentEvent?.window === item.button?.window && NSEvent.pressedMouseButtons & 1 != 0)
        }
    }

    private func open(buttonHeld: Bool = false) {
        model.menuOpened()
        place()
        NSApp.activate(ignoringOtherApps: true)
        isOpen = true
        if #available(macOS 26, *), buttonHeld {
            glassHeld = true
            buttonPressUp = NSEvent.addLocalMonitorForEvents(matching: .leftMouseUp) { [weak self] event in
                self?.buttonReleased()
                return event
            }
        }
        cover()
        CATransaction.flush()
        panel.makeKeyAndOrderFront(nil)
        outsideClicks = NSEvent.addGlobalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown]) { [weak self] _ in
            Task { @MainActor in self?.close() }
        }
    }

    @objc private func close() {
        guard panel.isVisible else { return }
        isOpen = false
        panelDrawn = false
        stopWaitingForButtonUp()
        glassHeld = false
        hoverChanged()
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

    private func stopWaitingForButtonUp() {
        if let buttonPressUp { NSEvent.removeMonitor(buttonPressUp) }
        buttonPressUp = nil
        if #available(macOS 14, *) { (releaseLink as? CADisplayLink)?.invalidate() }
        releaseLink = nil
    }

    @available(macOS 14, *)
    private func buttonReleased() {
        stopWaitingForButtonUp()
        let link = highlightView.displayLink(target: self, selector: #selector(buttonReleaseDrawn))
        link.add(to: .main, forMode: .common)
        releaseLink = link
    }

    @objc private func buttonReleaseDrawn() {
        stopWaitingForButtonUp()
        glassHeld = false
        updateIcon()
    }

    @objc private func hoverChanged() {
        guard #available(macOS 26, *), let rect = clickRect else {
            watchCommand(false)
            return uncover()
        }
        let hovering = NSMouseInRect(NSEvent.mouseLocation, rect, false)
        let sliding = CACurrentMediaTime() < statusSlideEnds
        let hoverCovers = hovering && !isOpen && !sliding && !NSEvent.modifierFlags.contains(.command)
        let barHidden = hoverCovers && menuBarHidden
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(hoverChanged), object: nil)
        if barHidden { perform(#selector(hoverChanged), with: nil, afterDelay: 0.1) }
        if isOpen || hoverCovers && !barHidden {
            cover()
        } else {
            uncover()
        }
        watchCommand(hovering)
    }

    @objc private func statusMoved() {
        if !isOpen {
            statusSlideEnds = CACurrentMediaTime() + 0.5
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { [weak self] in self?.hoverChanged() }
        }
        hoverChanged()
    }

    private func pointerMoved() {
        let pointer = NSEvent.mouseLocation
        guard !isOpen, let anchor = item.button?.window, pointer.y >= anchor.frame.minY, let rect = clickRect else { return }
        let hovered = highlight.isVisible || !commandWatch.isEmpty
        if NSMouseInRect(pointer, rect, false) != hovered { hoverChanged() }
    }

    private func watchCommand(_ watch: Bool) {
        if watch, commandWatch.isEmpty {
            let changed: () -> Void = { [weak self] in MainActor.assumeIsolated { self?.hoverChanged() } }
            commandWatch = [
                NSEvent.addGlobalMonitorForEvents(matching: .flagsChanged) { _ in changed() },
                NSEvent.addLocalMonitorForEvents(matching: .flagsChanged) { changed(); return $0 },
            ].compactMap { $0 }
        } else if !watch {
            commandWatch.forEach(NSEvent.removeMonitor)
            commandWatch = []
        }
    }

    private func cover() {
        if !highlight.isVisible || highlight.frame != clickRect?.integral { showHighlight() }
        updateIcon()
        guard #available(macOS 26, *), highlight.isVisible, !covered, coverLink == nil else { return }
        let link = highlightView.displayLink(target: self, selector: #selector(highlightShown(_:)))
        link.add(to: .main, forMode: .common)
        coverLink = link
    }

    @available(macOS 14, *)
    @objc private func highlightShown(_ link: CADisplayLink) {
        guard highlight.occlusionState.contains(.visible) else { return }
        if isOpen && !panelDrawn {
            panelDrawn = panel.occlusionState.contains(.visible)
            if panelDrawn, highlightIconFrame == nil { highlightIconFrame = link.targetTimestamp }
        } else if let highlightIconFrame {
            guard link.timestamp > highlightIconFrame - link.duration / 2 else { return }
            stopCoverLink()
            covered = true
        } else {
            highlightIconFrame = link.targetTimestamp
        }
        updateIcon()
    }

    private func stopCoverLink() {
        if #available(macOS 14, *) { (coverLink as? CADisplayLink)?.invalidate() }
        coverLink = nil
    }

    private func uncover() {
        guard highlight.isVisible || covered || highlightIconFrame != nil || coverLink != nil else { return }
        highlightIconFrame = nil
        covered = false
        stopCoverLink()
        updateIcon()
        CATransaction.flush()
        highlight.orderOut(nil)
    }

    private var buttonRect: CGRect? {
        onScreen(\.bounds)
    }

    private func onScreen(_ part: (NSStatusBarButton) -> CGRect) -> CGRect? {
        guard let button = item.button, let anchor = button.window, let screen = anchor.screen else { return nil }
        let menuBarTop = screen.visibleFrame.maxY
        let offCenter = (screen.frame.maxY + menuBarTop) / 2 - anchor.frame.midY
        let centering = menuBarTop < screen.frame.maxY ? min(max(offCenter, -1), 1) : 0
        let rect = anchor.convertToScreen(button.convert(part(button), to: nil)).offsetBy(dx: 0, dy: centering)
        return screen.frame.intersects(rect) ? rect : nil
    }

    private var menuBarHidden: Bool {
        guard let anchor = item.button?.window,
              let display = anchor.screen?.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? CGDirectDisplayID
        else { return false }
        let bounds = CGDisplayBounds(display)
        let top = bounds.minY
        func menuBars(_ option: CGWindowListOption) -> [CGRect] {
            let windows = CGWindowListCopyWindowInfo(option, kCGNullWindowID) as? [[String: Any]] ?? []
            return windows.compactMap { window in
                guard window[kCGWindowLayer as String] as? Int == Int(CGWindowLevelForKey(.mainMenuWindow)),
                      let bar = (window[kCGWindowBounds as String] as? NSDictionary)
                          .flatMap({ CGRect(dictionaryRepresentation: $0 as CFDictionary) }),
                      bar.minX <= anchor.frame.midX, anchor.frame.midX <= bar.maxX,
                      abs(bar.minY - top) < bounds.height / 2
                else { return nil }
                return bar
            }
        }
        return !menuBars(.optionOnScreenOnly).contains { abs($0.minY - top) < 1 }
            && menuBars(.optionAll).contains { abs($0.minY - top) >= 1 }
    }

    private var highlightRect: CGRect? {
        buttonRect?.insetBy(dx: -2, dy: -1)
    }

    private var clickRect: CGRect? {
        guard let rect = highlightRect, let anchor = item.button?.window else { return nil }
        return rect.union(anchor.frame)
    }

    private func showHighlight() {
        guard let button = item.button else { return }
        guard #available(macOS 26, *) else {
            button.effectiveAppearance.performAsCurrentDrawingAppearance {
                button.layer?.backgroundColor = NSColor.labelColor.withAlphaComponent(0.18).cgColor
            }
            return
        }
        guard let rect = highlightRect, let frame = clickRect?.integral,
              let image = onScreen({ $0.cell?.imageRect(forBounds: $0.bounds) ?? .zero })
        else { return uncover() }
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
        let glyph = image.offsetBy(dx: -frame.minX, dy: -frame.minY)
        icon.frame = highlight.contentView?.backingAlignedRect(glyph, options: .alignAllEdgesNearest) ?? glyph
        let appearances: [NSAppearance.Name] = [
            .vibrantLight, .vibrantDark, .accessibilityHighContrastVibrantLight, .accessibilityHighContrastVibrantDark,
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

    func applicationDidFinishLaunching(_ notification: Notification) {
        guard #available(macOS 26, *) else { return }
        highlight.alphaValue = 0
        highlight.ignoresMouseEvents = true
        showHighlight()
        DispatchQueue.main.async { [self] in
            highlight.alphaValue = 1
            highlight.ignoresMouseEvents = false
            hoverChanged()
        }
    }

    func windowDidResignKey(_ notification: Notification) {
        close()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !panel.isVisible { open() }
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
