// AppKit test app for the live verification (see scripts/verify_live.py).
//
// One window with 20 checkboxes ("Item 1" ... "Item 20"), a text field labelled
// "Notes", a secure text field labelled "Password" and a "Reset" button.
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

final class FixtureDelegate: NSObject, NSApplicationDelegate {
    private var window: NSWindow!
    private var boxes: [NSButton] = []
    private let notes = NSTextField(string: "")
    private let password = NSSecureTextField(string: "hunter2")
    private var resetPresses = 0
    private var lastWritten = ""
    private let statePath: String?

    init(statePath: String?) {
        self.statePath = statePath
        super.init()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        let content = NSView(frame: NSRect(x: 0, y: 0, width: 420, height: 470))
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

        window = NSWindow(
            contentRect: content.frame,
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        window.title = "AX Checkbox Fixture"
        window.contentView = content
        window.setFrameOrigin(NSPoint(x: 60, y: 60))
        window.orderFront(nil)  // visible, but never key and never activating

        Timer.scheduledTimer(withTimeInterval: 0.05, repeats: true) { [weak self] _ in
            self?.writeState()
        }
        writeState()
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
        ]
        guard let data = try? JSONSerialization.data(withJSONObject: state, options: [.sortedKeys]),
              let text = String(data: data, encoding: .utf8), text != lastWritten else { return }
        lastWritten = text
        try? data.write(to: URL(fileURLWithPath: path), options: .atomic)
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let delegate = FixtureDelegate(statePath: CommandLine.arguments.dropFirst().first)
app.delegate = delegate
app.run()
