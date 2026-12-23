// AppKit test app for the live verification (see scripts/verify_live.py).
//
// The main window exposes checkboxes, text fields and a variety of AppKit controls
// for testing both accessibility actions and input delivery.
//
// The app writes its own state as JSON to the path given as first argument, so
// the verification can compare what accessibility reported with what the app
// really holds. It never activates itself and shows its window without taking
// focus. When something else activates it (a takeover of the pointer and
// keyboard), AppKit makes its window the key window, as in any ordinary app: the
// app does nothing of its own to become the key window.
//
// Build:  swiftc -O CheckboxApp.swift -o CheckboxFixture

import AppKit

final class EventView: NSView {
    var report: ((String) -> Void)?

    override func draw(_ dirtyRect: NSRect) {
        NSColor.controlAccentColor.withAlphaComponent(0.2).setFill()
        bounds.fill()
        ("Event Pad" as NSString).draw(at: NSPoint(x: 8, y: 8))
    }

    private func record(_ kind: String, _ event: NSEvent) {
        let flags = [(NSEvent.ModifierFlags.command, "cmd"), (.shift, "shift"),
                     (.option, "alt"), (.control, "ctrl")]
            .compactMap { event.modifierFlags.contains($0.0) ? $0.1 : nil }
            .joined(separator: "+")
        report?("\(kind) button=\(event.buttonNumber) count=\(event.clickCount) modifiers=\(flags)")
    }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override func mouseDown(with event: NSEvent) { record("click", event) }
    override func rightMouseDown(with event: NSEvent) {
        record("click", event)
        super.rightMouseDown(with: event)
    }
    override func otherMouseDown(with event: NSEvent) { record("click", event) }
    override func mouseDragged(with event: NSEvent) { record("drag", event) }
    override func rightMouseDragged(with event: NSEvent) { record("drag", event) }
    override func otherMouseDragged(with event: NSEvent) { record("drag", event) }
    override func scrollWheel(with event: NSEvent) {
        report?("scroll dx=\(event.scrollingDeltaX) dy=\(event.scrollingDeltaY)")
    }
}

final class LinkedCheckbox: NSButton {
    weak var linkedLabel: NSTextField?

    override func accessibilityTitle() -> String? { nil }
    override func accessibilityLabel() -> String? { nil }
    override func accessibilityTitleUIElement() -> Any? { linkedLabel }
}

final class FixtureDelegate: NSObject, NSApplicationDelegate {
    private var window: NSWindow!
    private var boxes: [NSButton] = []
    private var secondWindow: NSWindow?
    private let editor = NSTextView()
    private let eventLog = NSTextField(labelWithString: "No events")
    private let notes = NSTextField(string: "")
    private let password = NSSecureTextField(string: "hunter2")
    private var resetPresses = 0
    private var reopens = 0
    private var openedItems: [String] = []
    private var lastWritten = ""
    private let statePath: String?

    init(statePath: String?) {
        self.statePath = statePath
        super.init()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        let content = NSView(frame: NSRect(x: 0, y: 0, width: 740, height: 470))
        for i in 0..<20 {
            let box = NSButton(checkboxWithTitle: "Item \(i + 1)", target: nil, action: nil)
            // A checkbox reacts to a click on its box and its label only, and a click
            // goes to the middle of the element's frame, so the frame fits the label.
            box.sizeToFit()
            box.setFrameOrigin(NSPoint(x: 20 + (i % 2) * 190, y: 430 - (i / 2) * 28))
            content.addSubview(box)
            boxes.append(box)
        }

        notes.frame = NSRect(x: 20, y: 120, width: 380, height: 24)
        notes.setAccessibilityLabel("Notes")
        content.addSubview(notes)

        password.frame = NSRect(x: 20, y: 85, width: 380, height: 24)
        password.setAccessibilityLabel("Password")
        content.addSubview(password)

        let reset = NSButton(title: "Reset", target: self, action: #selector(resetPressed))
        reset.frame = NSRect(x: 20, y: 40, width: 100, height: 28)
        content.addSubview(reset)
        addParityControls(to: content)
        installMenu()

        window = NSWindow(
            contentRect: content.frame,
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        window.title = "AX Checkbox Fixture"
        window.contentView = content
        window.setFrameOrigin(NSPoint(x: 60, y: 60))
        window.orderBack(nil)  // visible behind other apps, never key or activating

        Timer.scheduledTimer(withTimeInterval: 0.05, repeats: true) { [weak self] _ in
            self?.writeState()
        }
        writeState()
    }

    private func addParityControls(to content: NSView) {
        let scroll = NSScrollView(frame: NSRect(x: 425, y: 320, width: 290, height: 115))
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder
        editor.frame.size = scroll.contentSize
        editor.isVerticallyResizable = true
        editor.autoresizingMask = [.width]
        editor.string = "First line 🍎\nSecond line"
        editor.setAccessibilityLabel("Fixture Editor")
        scroll.documentView = editor
        content.addSubview(scroll)

        let popup = NSPopUpButton(frame: NSRect(x: 425, y: 275, width: 130, height: 26))
        popup.setAccessibilityLabel("Fixture Choice")
        popup.addItems(withTitles: ["Choice One", "Choice Two"])
        content.addSubview(popup)

        let slider = NSSlider(value: 4, minValue: 1, maxValue: 10, target: nil, action: nil)
        slider.frame = NSRect(x: 570, y: 275, width: 145, height: 26)
        slider.setAccessibilityLabel("Fixture Slider")
        slider.setAccessibilityHelp("Try a value from one to ten")
        content.addSubview(slider)

        let pad = EventView(frame: NSRect(x: 425, y: 132, width: 290, height: 123))
        pad.setAccessibilityElement(true)
        pad.setAccessibilityRole(.group)
        pad.setAccessibilityLabel("Event Pad")
        pad.report = { [weak self] event in self?.eventLog.stringValue = event }
        let context = NSMenu()
        context.addItem(menuItem("Context Command", #selector(menuCommand)))
        pad.menu = context
        content.addSubview(pad)

        eventLog.frame = NSRect(x: 425, y: 100, width: 290, height: 23)
        eventLog.setAccessibilityLabel("Event Log")
        content.addSubview(eventLog)

        let second = NSButton(title: "Open Second Window", target: self, action: #selector(openSecondWindow))
        second.frame = NSRect(x: 425, y: 40, width: 150, height: 28)
        content.addSubview(second)

        let sheet = NSButton(title: "Open Sheet", target: self, action: #selector(openSheet))
        sheet.frame = NSRect(x: 585, y: 40, width: 125, height: 28)
        content.addSubview(sheet)

        let label = NSTextField(labelWithString: "Linked Label")
        label.frame = NSRect(x: 452, y: 12, width: 136, height: 22)
        content.addSubview(label)
        let linked = LinkedCheckbox(frame: NSRect(x: 425, y: 12, width: 24, height: 22))
        linked.setButtonType(.switch)
        linked.title = ""
        linked.linkedLabel = label
        content.addSubview(linked)

        if ProcessInfo.processInfo.environment["A11Y_FIXTURE_BIG_TREE"] != nil {
            for i in 0..<750 {
                let box = NSButton(checkboxWithTitle: "Extra Item \(i + 1)", target: nil, action: nil)
                box.frame = NSRect(x: 425 + (i % 30) * 9, y: 76 - (i / 30) * 2, width: 9, height: 10)
                content.addSubview(box)
            }
        }
    }

    private func installMenu() {
        let bar = NSMenu()
        let application = NSMenuItem()
        application.submenu = NSMenu()
        application.submenu?.addItem(withTitle: "Quit", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        bar.addItem(application)

        let fixture = NSMenuItem(title: "Fixture", action: nil, keyEquivalent: "")
        let menu = NSMenu(title: "Fixture")
        menu.autoenablesItems = false
        let checked = menuItem("Checked Item", #selector(menuCommand))
        checked.state = .on
        menu.addItem(checked)
        let disabled = menuItem("Disabled Item", #selector(menuCommand))
        disabled.isEnabled = false
        menu.addItem(disabled)
        let more = NSMenuItem(title: "More", action: nil, keyEquivalent: "")
        let submenu = NSMenu(title: "More")
        submenu.addItem(menuItem("Nested Command", #selector(menuCommand)))
        more.submenu = submenu
        menu.addItem(more)
        fixture.submenu = menu
        bar.addItem(fixture)
        NSApp.mainMenu = bar
    }

    private func menuItem(_ title: String, _ action: Selector) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: action, keyEquivalent: "")
        item.target = self
        return item
    }

    @objc private func menuCommand(_ item: NSMenuItem) { eventLog.stringValue = item.title }

    @objc private func openSecondWindow() {
        if secondWindow == nil {
            let second = NSWindow(
                contentRect: NSRect(x: 110, y: 110, width: 300, height: 180),
                styleMask: [.titled, .closable, .miniaturizable], backing: .buffered, defer: false
            )
            second.title = "AX Fixture Second Window"
            second.isReleasedWhenClosed = false
            secondWindow = second
        }
        secondWindow?.orderFront(nil)
    }

    @objc private func openSheet() {
        let alert = NSAlert()
        alert.messageText = "AX Fixture Sheet"
        alert.addButton(withTitle: "Close Sheet")
        alert.beginSheetModal(for: window)
    }

    @objc private func resetPressed() {
        resetPresses += 1
        for box in boxes { box.state = .off }
    }

    private func writeState() {
        guard let path = statePath else { return }
        let checked = boxes.enumerated().filter { $0.element.state == .on }.map { $0.offset + 1 }
        let state: [String: Any] = [
            "checked": checked,
            "notes": notes.stringValue,
            "passwordLength": password.stringValue.count,
            "resetPresses": resetPresses,
            "editor": editor.string,
            "event": eventLog.stringValue,
            "reopens": reopens,
            "openedItems": openedItems,
        ]
        guard let data = try? JSONSerialization.data(withJSONObject: state, options: [.sortedKeys]),
              let text = String(data: data, encoding: .utf8), text != lastWritten else { return }
        lastWritten = text
        try? data.write(to: URL(fileURLWithPath: path), options: .atomic)
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        openedItems += urls.map(\.absoluteString)
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        reopens += 1
        return false
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let statePath = CommandLine.arguments.dropFirst().first
    ?? Bundle.main.object(forInfoDictionaryKey: "A11yFixtureStatePath") as? String
let delegate = FixtureDelegate(statePath: statePath)
app.delegate = delegate
app.run()
