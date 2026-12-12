import Cocoa
import CoreGraphics

func window() -> [String: Any]? {
  let options: CGWindowListOption = [.optionOnScreenOnly, .excludeDesktopElements]
  guard let rows = CGWindowListCopyWindowInfo(options, kCGNullWindowID) as? [[String: Any]] else { return nil }
  return rows.first { row in
    let owner = row[kCGWindowOwnerName as String] as? String ?? ""
    let name = row[kCGWindowName as String] as? String ?? ""
    let isCar = owner == "CarPlay Simulator"
    return isCar && !name.isEmpty && (row[kCGWindowLayer as String] as? Int ?? 1) == 0
  }
}
if CommandLine.arguments.count > 1 && CommandLine.arguments[1] == "window", let row = window(),
   let bounds = row[kCGWindowBounds as String] as? [String: Any] {
  let out: [String: Any] = ["id": row[kCGWindowNumber as String]!, "name": row[kCGWindowName as String] ?? "",
    "x": bounds["X"]!, "y": bounds["Y"]!, "width": bounds["Width"]!, "height": bounds["Height"]!]
  let data = try! JSONSerialization.data(withJSONObject: out)
  print(String(data: data, encoding: .utf8)!)
} else if CommandLine.arguments.count == 4 && CommandLine.arguments[1] == "tap" {
  let p = CGPoint(x: Double(CommandLine.arguments[2])!, y: Double(CommandLine.arguments[3])!)
  CGEvent(mouseEventSource: nil, mouseType: .mouseMoved, mouseCursorPosition: p, mouseButton: .left)?.post(tap: .cghidEventTap)
  CGEvent(mouseEventSource: nil, mouseType: .leftMouseDown, mouseCursorPosition: p, mouseButton: .left)?.post(tap: .cghidEventTap)
  usleep(70000)
  CGEvent(mouseEventSource: nil, mouseType: .leftMouseUp, mouseCursorPosition: p, mouseButton: .left)?.post(tap: .cghidEventTap)
} else { exit(2) }
