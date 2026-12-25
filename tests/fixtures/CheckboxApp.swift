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
import SwiftUI

private struct MenuPicker: View {
    @State private var selected = "Swift One"

    var body: some View {
        Picker("Swift Choice", selection: $selected) {
            ForEach(["Swift One", "Swift Two"], id: \.self) { Text($0) }
        }
        .pickerStyle(.menu)
    }
}

final class EventView: NSView {
    var report: ((String) -> Void)?
    var release: ((String) -> Void)?
    var input: ((String, NSEvent) -> Void)?
    var displayMarker = false
    private var markerHeld = false

    override func draw(_ dirtyRect: NSRect) {
        if markerHeld {
            NSColor(srgbRed: 22 / 255.0, green: 189 / 255.0, blue: 122 / 255.0, alpha: 1).setFill()
        } else if displayMarker {
            NSColor(srgbRed: 229 / 255.0, green: 27 / 255.0, blue: 173 / 255.0, alpha: 1).setFill()
        } else {
            NSColor.controlAccentColor.withAlphaComponent(0.2).setFill()
        }
        bounds.fill()
        if !displayMarker {
            ("Event Pad" as NSString).draw(at: NSPoint(x: 8, y: 8))
        }
    }

    private func record(_ kind: String, _ event: NSEvent) {
        let flags = [(NSEvent.ModifierFlags.command, "cmd"), (.shift, "shift"),
                     (.option, "alt"), (.control, "ctrl")]
            .compactMap { event.modifierFlags.contains($0.0) ? $0.1 : nil }
            .joined(separator: "+")
        report?("\(kind) button=\(event.buttonNumber) count=\(event.clickCount) modifiers=\(flags)")
    }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override var acceptsFirstResponder: Bool { true }
    override func mouseDown(with event: NSEvent) {
        record("click", event)
        input?("press", event)
        if input != nil { markerHeld = true; needsDisplay = true }
        window?.makeFirstResponder(self)
    }
    override func mouseUp(with event: NSEvent) {
        input?("release", event)
        if input != nil { markerHeld = false; needsDisplay = true }
        release?("mouse-up \(event.buttonNumber)")
    }
    override func keyDown(with event: NSEvent) { report?("key-down \(event.keyCode)") }
    override func keyUp(with event: NSEvent) { release?("key-up \(event.keyCode)") }
    override func rightMouseDown(with event: NSEvent) {
        record("click", event)
        super.rightMouseDown(with: event)
    }
    override func otherMouseDown(with event: NSEvent) { record("click", event) }
    override func mouseDragged(with event: NSEvent) {
        input?("drag", event)
        record("drag", event)
    }
    override func rightMouseDragged(with event: NSEvent) { record("drag", event) }
    override func otherMouseDragged(with event: NSEvent) { record("drag", event) }
    override func scrollWheel(with event: NSEvent) {
        report?("scroll dx=\(event.scrollingDeltaX) dy=\(event.scrollingDeltaY)")
    }
}

final class CompareRichEditor: NSTextView {
    var pastes = 0

    override func paste(_ sender: Any?) {
        pastes += 1
        super.paste(sender)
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
    private let slider = NSSlider(value: 4, minValue: 1, maxValue: 10, target: nil, action: nil)
    private let stepper = NSStepper()
    private let date = NSDatePicker()
    private let popup = NSPopUpButton(frame: NSRect(x: 425, y: 275, width: 130, height: 26))
    private var rebuilt = NSButton(title: "Rebuilt Button", target: nil, action: nil)
    private var lastRelease = ""
    private var releasePadDowns = 0
    private var releasePadUps = 0
    private var localMouseUps = 0
    private var releasePadButtons = [false, false]
    private var lastWritten = ""
    private let compareMode = ProcessInfo.processInfo.environment["A11Y_COMPARE_MODE"]
        ?? Bundle.main.object(forInfoDictionaryKey: "A11yCompareMode") as? String
    private var pad: EventView!
    private var calcInput = ""
    private var calcResults: [Int] = []
    private var calcPresses = 0
    private var generation = ""
    private var waitValue = ""
    private var waitLabel: NSTextField?
    private var keyDown: [UInt16: TimeInterval] = [:]
    private var keyHeldMs = 0
    private var shortcutCount = 0
    private var chordEvents: [[Any]] = []
    private var inputEvents: [[String: Any]] = []
    private var transitions: [[Any]] = []
    private var activeChanges: [Bool] = []
    private var loopCount = 0
    private var branchState: NSTextField?
    private let rich = CompareRichEditor()
    private var clipboardCheck = ""
    private var clipboardAfter: String?
    private var clipboardSeed: String?
    private var originalClipboard: [[(NSPasteboard.PasteboardType, Data)]]?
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
        if compareMode == "small" || compareMode == "workflow" { addComparisonControls(to: content) }
        installMenu()

        window = NSWindow(
            contentRect: content.frame,
            styleMask: [.titled, .closable, .miniaturizable],
            backing: .buffered,
            defer: false
        )
        window.title = [
            "big": "AX Compare Big Fixture",
            "canvas": "AX Compare Canvas Fixture",
            "display": "AX Compare Display Fixture",
            "opened": "AX Compare Launch Fixture",
            "workflow": "AX Compare Workflow Fixture",
        ][compareMode ?? ""] ?? "AX Checkbox Fixture"
        if compareMode == "canvas" {
            pad.removeFromSuperview()
            for view in content.subviews { view.removeFromSuperview() }
            pad.frame = NSRect(x: 100, y: 110, width: 500, height: 230)
            pad.setAccessibilityElement(false)
            content.addSubview(pad)
        } else if compareMode == "display" {
            for view in content.subviews where view !== pad && view !== notes {
                view.removeFromSuperview()
            }
            pad.frame = NSRect(x: 130, y: 150, width: 320, height: 180)
            pad.displayMarker = true
            notes.frame = NSRect(x: 130, y: 370, width: 320, height: 24)
        }
        window.contentView = content
        let alternateDisplay = ProcessInfo.processInfo.environment["A11Y_FIXTURE_ALT_DISPLAY"] == "1"
            || CommandLine.arguments.contains("--alt-display")
        if alternateDisplay, NSScreen.screens.count > 1, let display = NSScreen.screens.last {
            let frame = display.visibleFrame
            window.setFrameOrigin(NSPoint(x: frame.midX - window.frame.width / 2,
                                          y: frame.midY - window.frame.height / 2))
        } else {
            window.setFrameOrigin(NSPoint(x: 60, y: 60))
        }
        window.orderBack(nil)  // visible behind other apps, never key or activating
        if compareMode != nil {
            pad.input = { [weak self] kind, event in
                guard let self else { return }
                let point = self.pad.convert(event.locationInWindow, from: nil)
                self.inputEvents.append(["kind": kind, "x": point.x, "y": self.pad.bounds.height - point.y,
                                         "button": event.buttonNumber + 1, "count": event.clickCount])
            }
        }

        Timer.scheduledTimer(withTimeInterval: compareMode != nil ? 0.01 : 0.05, repeats: true) { [weak self] _ in
            self?.applyComparisonCommand()
            self?.writeState()
        }
        if compareMode == "small" {
            NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp]) { [weak self] event in
                self?.recordKey(event)
                return event
            }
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

        popup.setAccessibilityLabel("Fixture Choice")
        popup.addItems(withTitles: ["Choice One", "Choice Two"])
        content.addSubview(popup)

        slider.frame = NSRect(x: 570, y: 275, width: 145, height: 26)
        slider.setAccessibilityLabel("Fixture Slider")
        slider.setAccessibilityHelp("Try a value from one to ten")
        content.addSubview(slider)

        pad = EventView(frame: NSRect(x: 425, y: 132, width: 290, height: 123))
        pad.setAccessibilityElement(true)
        pad.setAccessibilityRole(.group)
        pad.setAccessibilityLabel("Event Pad")
        pad.report = { [weak self] event in self?.eventLog.stringValue = event }
        if compareMode != nil {
            pad.release = { [weak self] event in self?.lastRelease = event }
        }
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

        if compareMode == nil { addExtendedParityControls(to: content) }
        if compareMode == "big" || ProcessInfo.processInfo.environment["A11Y_FIXTURE_BIG_TREE"] != nil {
            for i in 0..<(compareMode == "big" ? 600 : 750) {
                let box = NSButton(checkboxWithTitle: "Extra Item \(i + 1)", target: nil, action: nil)
                box.frame = NSRect(x: 425 + (i % 30) * 9, y: 76 - (i / 30) * 2, width: 9, height: 10)
                content.addSubview(box)
            }
        }
    }

    private func addExtendedParityControls(to content: NSView) {
        let swift = NSHostingView(rootView: MenuPicker())
        swift.frame = NSRect(x: 193, y: 39, width: 210, height: 30)
        content.addSubview(swift)

        stepper.frame = NSRect(x: 20, y: 5, width: 25, height: 27)
        stepper.minValue = 1
        stepper.maxValue = 10
        stepper.doubleValue = 4
        stepper.setAccessibilityLabel("Fixture Stepper")
        content.addSubview(stepper)

        date.frame = NSRect(x: 54, y: 5, width: 175, height: 26)
        date.datePickerElements = [.yearMonthDay, .hourMinuteSecond]
        date.dateValue = Date(timeIntervalSince1970: 1735689600)
        date.setAccessibilityLabel("Fixture Date")
        content.addSubview(date)

        let disabled = NSButton(title: "Disabled Control", target: self, action: #selector(resetPressed))
        disabled.frame = NSRect(x: 240, y: 5, width: 150, height: 26)
        disabled.isEnabled = false
        content.addSubview(disabled)

        let covered = NSButton(title: "Covered Control", target: self, action: #selector(resetPressed))
        covered.frame = NSRect(x: 570, y: 301, width: 145, height: 20)
        content.addSubview(covered)
        let cover = NSButton(title: "Overlay Cover", target: nil, action: nil)
        cover.frame = covered.frame
        content.addSubview(cover)

        let rebuild = NSButton(title: "Rebuild Control", target: self, action: #selector(rebuildControl))
        rebuild.frame = NSRect(x: 20, y: 65, width: 130, height: 20)
        rebuilt.frame = NSRect(x: 156, y: 65, width: 130, height: 20)
        content.addSubview(rebuild)
        content.addSubview(rebuilt)
        let minimize = NSButton(title: "Minimize Fixture", target: self, action: #selector(minimizeFixture))
        minimize.frame = NSRect(x: 286, y: 65, width: 130, height: 20)
        content.addSubview(minimize)

        let crash = EventView(frame: NSRect(x: 570, y: 68, width: 150, height: 30))
        crash.setAccessibilityElement(true)
        // The background route only permits holds on controls that cannot drag out.
        crash.setAccessibilityRole(.slider)
        crash.setAccessibilityLabel("Release Test Pad")
        crash.report = { [weak self] event in
            self?.releasePadDowns += 1
            self?.releasePadButtons = [
                CGEventSource.buttonState(.combinedSessionState, button: .left),
                CGEventSource.buttonState(.hidSystemState, button: .left),
            ]
            self?.lastRelease = ""
            self?.eventLog.stringValue = event
        }
        crash.release = { [weak self] event in
            self?.releasePadUps += 1
            self?.lastRelease = event
        }
        NSEvent.addLocalMonitorForEvents(matching: .leftMouseUp) { [weak self, weak crash] event in
            if let ownWindow = crash?.window, event.window === ownWindow {
                self?.localMouseUps += 1
            }
            return event
        }
        content.addSubview(crash)
    }

    private func addComparisonControls(to content: NSView) {
        for (i, name) in ["1", "2", "3", "4", "5", "6", "7", "8", "9", "0", "×", "="].enumerated() {
            let button = NSButton(title: name, target: self, action: #selector(calculate))
            button.frame = NSRect(x: 420 + (i % 6) * 50, y: 448 - (i / 6) * 24, width: 47, height: 22)
            content.addSubview(button)
        }
        let label = NSTextField(labelWithString: "")
        label.setAccessibilityLabel("Wait Result")
        label.frame = NSRect(x: 140, y: 40, width: 240, height: 22)
        waitLabel = label
        content.addSubview(label)
        guard compareMode == "workflow" else { return }
        let advance = NSButton(title: "Advance Counter", target: self, action: #selector(advanceCounter))
        advance.frame = NSRect(x: 160, y: 7, width: 124, height: 26)
        content.addSubview(advance)
        let branch = NSTextField(string: "")
        branch.isEditable = false
        branch.setAccessibilityLabel("Branch State")
        branch.frame = NSRect(x: 8, y: 7, width: 144, height: 24)
        content.addSubview(branch)
        branchState = branch
        let scroll = NSScrollView(frame: NSRect(x: 300, y: 7, width: 105, height: 40))
        rich.frame.size = scroll.contentSize
        rich.setAccessibilityLabel("Rich Notes")
        scroll.documentView = rich
        content.addSubview(scroll)
        for box in boxes {
            box.target = self
            box.action = #selector(trackCheckbox)
        }
    }

    @objc private func advanceCounter() {
        loopCount += 1
        waitValue = String(loopCount)
        waitLabel?.stringValue = waitValue
    }

    @objc private func trackCheckbox(_ box: NSButton) {
        guard let index = boxes.firstIndex(of: box) else { return }
        transitions.append([index + 1, box.state == .on])
        updateBranchState()
    }

    private func updateBranchState() {
        branchState?.stringValue = boxes.prefix(10).enumerated()
            .filter { $0.element.state == .on }.map { String($0.offset + 1) }.joined(separator: ",")
    }

    func applicationDidBecomeActive(_ notification: Notification) { activeChanges.append(true) }
    func applicationDidResignActive(_ notification: Notification) { activeChanges.append(false) }

    @objc private func calculate(_ button: NSButton) {
        calcPresses += 1
        if button.title == "=" {
            let operands = calcInput.split(separator: "×").compactMap { Int($0) }
            if operands.count == 2 { calcResults.append(operands[0] * operands[1]) }
            calcInput = ""
        } else {
            calcInput += button.title
        }
    }

    private func recordKey(_ event: NSEvent) {
        if event.keyCode == 97 || event.keyCode == 98 {
            chordEvents.append([event.type == .keyDown, event.keyCode == 97 ? "f6" : "f7",
                                Int(event.timestamp * 1000)])
        }
        if event.keyCode == 101 { // F9
            if event.type == .keyDown && !event.isARepeat { keyDown[event.keyCode] = event.timestamp }
            if event.type == .keyUp, let start = keyDown.removeValue(forKey: event.keyCode) {
                keyHeldMs = Int((event.timestamp - start) * 1000)
            }
        }
        if event.keyCode == 100 && event.type == .keyDown && !event.isARepeat
            && event.modifierFlags.contains([.control, .shift]) {
            shortcutCount += 1 // Control-Shift-F8
        }
    }

    private func applyComparisonCommand() {
        guard compareMode != nil, let path = statePath,
              let data = try? Data(contentsOf: URL(fileURLWithPath: URL(fileURLWithPath: path)
                  .deletingPathExtension().appendingPathExtension("command").path)),
              let command = try? JSONSerialization.jsonObject(with: data) as? [String: String],
              let token = command["generation"] else { return }
        if let check = command["inspectClipboard"], check != clipboardCheck {
            clipboardCheck = check
            clipboardAfter = NSPasteboard.general.string(forType: .string)
            restoreClipboard()
        }
        guard token != generation else { return }
        generation = token
        for (i, box) in boxes.enumerated() {
            box.state = command["case"] == "branch_loop" && i < 10 && i % 2 == 1 ? .on : .off
        }
        updateBranchState()
        transitions.removeAll()
        activeChanges.removeAll()
        inputEvents.removeAll()
        chordEvents.removeAll()
        notes.stringValue = ""
        rich.string = ""
        rich.pastes = 0
        window.makeFirstResponder(command["case"] == "paste_rich" ? rich : notes)
        if let seed = command["clipboardSeed"] {
            let board = NSPasteboard.general
            originalClipboard = board.pasteboardItems?.map { item in
                item.types.compactMap { type in item.data(forType: type).map { (type, $0) } }
            } ?? []
            clipboardSeed = seed
            board.clearContents()
            board.setString(seed, forType: .string)
        }
        popup.selectItem(at: 0)
        slider.doubleValue = 4
        eventLog.stringValue = "No events"
        lastRelease = ""
        calcInput = ""
        calcResults = []
        calcPresses = 0
        shortcutCount = 0
        keyDown.removeAll()
        keyHeldMs = 0
        loopCount = Int(command["start"] ?? "0") ?? 0
        waitValue = command["case"] == "branch_loop" ? String(loopCount) : "pending"
        waitLabel?.stringValue = waitValue
        if command["wait"] == "yes" {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) { [weak self] in
                guard let self, self.generation == token else { return }
                self.waitValue = "ready"
                self.waitLabel?.stringValue = self.waitValue
            }
        }
    }

    private func restoreClipboard() {
        let board = NSPasteboard.general
        defer {
            originalClipboard = nil
            clipboardSeed = nil
        }
        guard let originalClipboard, let clipboardSeed,
              board.string(forType: .string) == clipboardSeed else { return }
        board.clearContents()
        board.writeObjects(originalClipboard.map { saved in
            let item = NSPasteboardItem()
            for (type, data) in saved { item.setData(data, forType: type) }
            return item
        })
    }

    func applicationWillTerminate(_ notification: Notification) { restoreClipboard() }

    private func installMenu() {
        let bar = NSMenu()
        let application = NSMenuItem()
        application.submenu = NSMenu()
        application.submenu?.addItem(withTitle: "Quit", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        bar.addItem(application)

        let editItem = NSMenuItem(title: "Edit", action: nil, keyEquivalent: "")
        let edit = NSMenu(title: "Edit")
        // Command-V is a menu key equivalent, not a text view key binding.
        // A nil target lets AppKit dispatch paste: to the first responder.
        edit.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
        editItem.submenu = edit
        bar.addItem(editItem)

        let fixture = NSMenuItem(title: "Fixture", action: nil, keyEquivalent: "")
        let menu = NSMenu(title: "Fixture")
        menu.autoenablesItems = false
        let checked = menuItem("Checked Item", #selector(menuCommand))
        checked.state = .on
        checked.keyEquivalent = "y"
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
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 210, height: 24))
        field.setAccessibilityLabel("Sheet Field")
        alert.accessoryView = field
        alert.window.initialFirstResponder = field
        alert.beginSheetModal(for: window)
    }

    @objc private func resetPressed() {
        resetPresses += 1
        for box in boxes { box.state = .off }
    }

    @objc private func minimizeFixture() {
        window.miniaturize(nil)
    }

    @objc private func rebuildControl() {
        let frame = rebuilt.frame
        rebuilt.removeFromSuperview()
        rebuilt = NSButton(title: "Rebuilt Button", target: self, action: #selector(resetPressed))
        rebuilt.frame = frame
        window.contentView?.addSubview(rebuilt)
    }

    private func writeState() {
        guard let path = statePath else { return }
        let checked = boxes.enumerated().filter { $0.element.state == .on }.map { $0.offset + 1 }
        var state: [String: Any] = [
            "checked": checked,
            "notes": notes.stringValue,
            "passwordLength": password.stringValue.count,
            "resetPresses": resetPresses,
            "editor": editor.string,
            "event": eventLog.stringValue,
            "reopens": reopens,
            "openedItems": openedItems,
            "popup": popup.titleOfSelectedItem ?? "",
            "slider": slider.doubleValue,
            "stepper": stepper.doubleValue,
            "date": date.dateValue.timeIntervalSince1970,
            "selectionLength": editor.selectedRange().length,
            "release": lastRelease,
            "releasePadDowns": releasePadDowns,
            "releasePadUps": releasePadUps,
            "localMouseUps": localMouseUps,
            "releasePadButtons": releasePadButtons,
        ]
        if compareMode != nil {
            let pointer = NSEvent.mouseLocation
            let rect = pad.convert(pad.bounds, to: nil)
            state["generation"] = generation
            state["pid"] = ProcessInfo.processInfo.processIdentifier
            state["choice"] = popup.titleOfSelectedItem ?? ""
            state["slider"] = slider.doubleValue
            state["calcResults"] = calcResults
            state["calcPresses"] = calcPresses
            state["shortcutCount"] = shortcutCount
            state["keyHeldMs"] = keyHeldMs
            state["waitValue"] = waitValue
            state["front"] = NSWorkspace.shared.frontmostApplication?.processIdentifier
            state["pointer"] = [pointer.x, pointer.y]
            state["pad"] = [rect.minX, window.frame.height - rect.maxY, rect.width, rect.height]
            let entry = notes.convert(notes.bounds, to: nil)
            state["entry"] = [entry.minX, window.frame.height - entry.maxY, entry.width, entry.height]
            state["notesFocused"] = notes.currentEditor() != nil
            if compareMode == "display", let screen = window.screen {
                state["displayId"] = (screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")]
                    as? NSNumber)?.stringValue
                let display = screen.frame
                let marker = window.convertToScreen(rect)
                state["displayMarker"] = [
                    (marker.minX - display.minX) / display.width,
                    (display.maxY - marker.maxY) / display.height,
                    marker.width / display.width,
                    marker.height / display.height,
                ]
            }
            state["displayRects"] = NSScreen.screens.map { [$0.frame.minX, $0.frame.minY, $0.frame.width, $0.frame.height] }
            state["inputEvents"] = inputEvents
            state["transitions"] = transitions
            state["activeChanges"] = activeChanges
            state["chordEvents"] = chordEvents
            state["loopCount"] = loopCount
            state["richPastes"] = rich.pastes
            state["richText"] = rich.string
            if !rich.string.isEmpty,
               let font = rich.textStorage?.attribute(.font, at: 0, effectiveRange: nil) as? NSFont {
                state["richBold"] = NSFontManager.shared.traits(of: font).contains(.boldFontMask)
            }
            state["clipboardCheck"] = clipboardCheck
            state["clipboardAfter"] = clipboardAfter ?? NSNull() as Any
            if compareMode == "small", let box = boxes.first {
                let boxRect = box.convert(box.bounds, to: nil)
                state["checkbox"] = [boxRect.minX, window.frame.height - boxRect.maxY, boxRect.width, boxRect.height]
            }
        }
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
let args = CommandLine.arguments
if args.count == 5, ["--cover", "--cover-clear", "--cover-passthrough"].contains(args[1]),
   let x = Double(args[2]), let y = Double(args[3]) {
    app.setActivationPolicy(.accessory)
    let point = NSPoint(x: x, y: (NSScreen.screens.first?.frame.maxY ?? 0) - y)
    let rect = NSRect(x: point.x - 45, y: point.y - 45, width: 90, height: 90)
    let panel = NSPanel(contentRect: rect, styleMask: [.borderless, .nonactivatingPanel],
                        backing: .buffered, defer: false)
    panel.level = .statusBar
    panel.hidesOnDeactivate = false
    panel.ignoresMouseEvents = args[1] != "--cover"
    if args[1] == "--cover-clear" { panel.alphaValue = 0 }
    let pad = EventView(frame: NSRect(origin: .zero, size: rect.size))
    let log = URL(fileURLWithPath: args[4])
    pad.report = { try? Data($0.utf8).write(to: log, options: .atomic) }
    panel.contentView = pad
    app.finishLaunching()
    panel.orderFrontRegardless()
    app.run()
} else {
    app.setActivationPolicy(.regular)
    let statePath = args.dropFirst().first
        ?? Bundle.main.object(forInfoDictionaryKey: "A11yFixtureStatePath") as? String
    let delegate = FixtureDelegate(
        statePath: ProcessInfo.processInfo.environment["A11Y_COMPARE_STATE"] ?? statePath)
    app.delegate = delegate
    app.run()
}
