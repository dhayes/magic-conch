import ApplicationServices
import Foundation

@main
struct WindowInspectionTests {
    static func main() {
        let display = CGRect(x: -1200, y: 0, width: 1200, height: 900)
        let frame = CGRect(x: -1150, y: 70, width: 640, height: 480)
        let blocked = CGRect(x: -1140, y: 120, width: 100, height: 80)
        let clear = CGRect(x: -900, y: 210, width: 80, height: 40)
        func record(_ pid: Int, _ id: Int, _ area: CGRect, sharing: Int = 1, alpha: Double = 1) -> [String: Any] {
            [kCGWindowOwnerPID as String: NSNumber(value: pid),
             kCGWindowNumber as String: NSNumber(value: id),
             kCGWindowBounds as String: area.dictionaryRepresentation,
             kCGWindowSharingState as String: NSNumber(value: sharing),
             kCGWindowAlpha as String: NSNumber(value: alpha)]
        }
        let target = record(200, 1, frame)
        func qualify(_ list: [[String: Any]]) -> WindowStack? {
            WindowStack.qualify(process: 200, frame: frame, display: display, list: list)
        }
        precondition(qualify([target])?.visible(clear) == true)
        let overlapping = qualify([record(300, 2, blocked), target])
        precondition(overlapping?.visible(blocked) == false && overlapping?.visible(clear) == true)
        precondition(qualify([target, record(300, 2, blocked)])?.visible(blocked) == true)
        precondition(qualify([record(200, 3, frame), target]) == nil)
        precondition(qualify([record(201, 1, frame)]) == nil)
        precondition(qualify([record(200, 1, frame, sharing: 0)]) == nil)
        precondition(qualify([record(200, 1, frame, alpha: 0)]) == nil)
        precondition(qualify([[:], target]) == nil)
        precondition(WindowStack.qualify(process: 200, frame: frame, display: clear, list: [target]) == nil)
    }
}
