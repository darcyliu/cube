import AppKit

@main
struct VMLogLayoutTests {
    static func main() {
        _ = NSApplication.shared
        let logController = VMLogWindowController()
        let logWindow = logController.window!
        logWindow.setFrame(NSRect(origin: .zero, size: logWindow.minSize), display: false)
        let logRoot = logWindow.contentView!
        logRoot.layoutSubtreeIfNeeded()
        let logHeader = logRoot.subviews.first { $0.subviews.contains { $0 is NSSearchField } }!
        let controls = logHeader.subviews.compactMap { $0 as? NSControl }
        for control in controls {
            precondition(logHeader.bounds.contains(control.frame), "Log toolbar control exceeds minimum window size")
        }
        // AppKit button frames include shadows outside their layout bounds.
        for (index, control) in controls.enumerated() {
            for other in controls.dropFirst(index + 1) {
                precondition(!control.alignmentRect(forFrame: control.frame).intersects(other.alignmentRect(forFrame: other.frame)), "Log toolbar controls overlap: \(control) \(control.frame) / \(other) \(other.frame)")
            }
        }

        print("PASS: log toolbar fits without overlap at minimum window size")
    }
}
