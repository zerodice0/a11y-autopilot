// Posts synthetic key presses to the frontmost app (macOS), for the guard
// scenario of scripts/verify_live.py.
//
// Usage: post_key <virtual keycode> [count] [gap milliseconds]
// Build: swiftc -O post_key.swift -o post_key

import CoreGraphics
import Foundation

let args = CommandLine.arguments
guard args.count >= 2, let code = UInt16(args[1]) else {
    FileHandle.standardError.write(Data("usage: post_key <keycode> [count] [gap ms]\n".utf8))
    exit(2)
}
let count = args.count > 2 ? Int(args[2]) ?? 1 : 1
let gapMicros = UInt32((args.count > 3 ? Int(args[3]) ?? 100 : 100) * 1000)

for index in 0..<count {
    guard let down = CGEvent(keyboardEventSource: nil, virtualKey: CGKeyCode(code), keyDown: true),
          let up = CGEvent(keyboardEventSource: nil, virtualKey: CGKeyCode(code), keyDown: false) else {
        FileHandle.standardError.write(Data("cannot create the key event\n".utf8))
        exit(1)
    }
    down.post(tap: .cghidEventTap)
    up.post(tap: .cghidEventTap)
    if index + 1 < count { usleep(gapMicros) }
}

// The events are handed to the window server asynchronously. A process that exits
// right after posting a single key press loses it, so wait until it has been delivered.
usleep(150_000)
