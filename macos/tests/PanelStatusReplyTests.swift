import Foundation

@main
struct PanelStatusReplyTests {
    static func main() throws {
        let session = UUID(), revision = UUID()
        let node = WindowInspectionNode(ref: UUID(), role: "check_box", name: "Updates",
                                        enabled: .unknown, checked: .mixed)
        let inspection = Reply(status: .inspected, session_id: session, nodes: [node])
        let data = try JSONSerialization.jsonObject(with: JSONEncoder().encode(inspection)) as! [String: Any]
        precondition(data["status"] as? String == "inspected")
        let fields = (data["nodes"] as! [[String: Any]])[0]
        precondition(fields["enabled"] is NSNull && fields["checked"] as? String == "mixed")
        precondition(fields["selected"] == nil && fields["value"] == nil)
        for (command, publicStatus, enabled) in [("model_guard", false, true), ("model_guard", false, false),
                                               ("status", true, true), ("status", true, false)] {
            let request = PanelStatusRequest(rawValue: command)!
            var inputProbes = 0
            let reply = request.reply(sessionID: session, descriptionsEnabled: enabled, modelRevision: revision) { reply in
                inputProbes += 1
                reply.keyboard_idle = true
                reply.input_idle = true
                reply.control_enabled = true
                reply.input_pace = "immediate"
            }
            precondition(inputProbes == (publicStatus ? 1 : 0))
            var expected: [AnyHashable: Any] = [
                "status": "connected", "session_id": session.uuidString,
                "local_descriptions_enabled": enabled, "model_revision": revision.uuidString
            ]
            if publicStatus {
                expected["keyboard_idle"] = true
                expected["input_idle"] = true
                expected["control_enabled"] = true
                expected["input_pace"] = "immediate"
            }
            let fields = try JSONSerialization.jsonObject(with: JSONEncoder().encode(reply)) as? NSDictionary
            precondition(fields?.isEqual(to: expected) == true)
        }
    }
}
