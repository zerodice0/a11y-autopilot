// Reads screen state for the takeover scenario of scripts/verify_live.py (macOS).
//
// Usage:
//   screen_probe cursor            the pointer position: "x y" in global screen points
//   screen_probe displays          the number of active displays
//   screen_probe windows <owner>   one line per window whose owner name contains <owner>:
//                                  "id=<n> pid=<n> layer=<n> onscreen=<0|1> x=<n> y=<n> w=<n> h=<n>"
// Build: swiftc -O screen_probe.swift -o screen_probe

import CoreGraphics
import Foundation

let args = CommandLine.arguments
guard args.count >= 2 else {
    FileHandle.standardError.write(Data("usage: screen_probe cursor | displays | windows <owner>\n".utf8))
    exit(2)
}

switch args[1] {
case "cursor":
    let at = CGEvent(source: nil)?.location ?? .zero
    print("\(at.x) \(at.y)")
case "displays":
    var count: UInt32 = 0
    var ids = [CGDirectDisplayID](repeating: 0, count: 32)
    CGGetActiveDisplayList(32, &ids, &count)
    print(count)
case "windows":
    let owner = args.count > 2 ? args[2] : ""
    let list = CGWindowListCopyWindowInfo([.optionAll], kCGNullWindowID) as? [[String: Any]] ?? []
    for window in list {
        let name = window[kCGWindowOwnerName as String] as? String ?? ""
        if owner.isEmpty || !name.contains(owner) { continue }
        let bounds = window[kCGWindowBounds as String] as? [String: Double] ?? [:]
        let onscreen = (window[kCGWindowIsOnscreen as String] as? Bool ?? false) ? 1 : 0
        let pid = window[kCGWindowOwnerPID as String] as? Int ?? -1
        let id = window[kCGWindowNumber as String] as? Int ?? -1
        let layer = window[kCGWindowLayer as String] as? Int ?? -1
        print(
            "id=\(id) pid=\(pid) layer=\(layer) onscreen=\(onscreen) "
                + "x=\(bounds["X"] ?? 0) y=\(bounds["Y"] ?? 0) w=\(bounds["Width"] ?? 0) h=\(bounds["Height"] ?? 0)"
        )
    }
default:
    FileHandle.standardError.write(Data("unknown command \(args[1])\n".utf8))
    exit(2)
}
