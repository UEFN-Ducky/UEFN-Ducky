// Drags Ducky's window by the strip at its top, as a hand does: swift drag.swift <process id>
// Ends 0 when the window moved. Its title bar is hidden, so that strip is its only handle.
import CoreGraphics
import Foundation

let owner = Int(CommandLine.arguments[1])!

func frame() -> CGRect? {
    let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] ?? []
    return list.filter { $0[kCGWindowOwnerPID as String] as? Int == owner }
        .compactMap { ($0[kCGWindowBounds as String] as? NSDictionary).flatMap { CGRect(dictionaryRepresentation: $0) } }
        .max { $0.width * $0.height < $1.width * $1.height }
}

func mouse(_ kind: CGEventType, _ at: CGPoint) {
    CGEvent(mouseEventSource: nil, mouseType: kind, mouseCursorPosition: at, mouseButton: .left)?.post(tap: .cghidEventTap)
    usleep(60_000)
}

guard let before = frame() else {
    print("no window of process \(owner)")
    exit(1)
}
let from = CGPoint(x: before.midX, y: before.minY + 12)
mouse(.mouseMoved, from)
mouse(.leftMouseDown, from)
for step in 1...15 {
    mouse(.leftMouseDragged, CGPoint(x: from.x + CGFloat(step * 4), y: from.y + CGFloat(step * 8)))
}
mouse(.leftMouseUp, CGPoint(x: from.x + 60, y: from.y + 120))
usleep(500_000)
let after = frame() ?? before
print("window before \(before), after \(after)")
exit(abs(after.minX - before.minX) + abs(after.minY - before.minY) > 40 ? 0 : 1)
