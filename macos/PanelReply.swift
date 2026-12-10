import Foundation

struct Reply: Encodable, Sendable {
    enum Status: String, Encodable, Sendable {
        case connected, disconnected, error, inspected
        case inputSent = "input_sent"
        case inputMoving = "input_moving"
        case hoverChanged = "hover_changed"
        case inputScrolling = "input_scrolling"
    }

    static let maxPNGBytes = 12 * 1024 * 1024 - 64 * 1024

    let status: Status
    var session_id: UUID?
    var png: Data?
    var keyboard_idle: Bool?
    var input_idle: Bool?
    var control_enabled: Bool?
    var input_pace: String?
    var frame_id: UUID?
    var action_id: UUID?
    var keyboard_eligible: Bool?
    var local_descriptions_enabled: Bool?
    var model_revision: UUID?
    var native_size: [Int]?
    var model_pid: UInt32?
    var model_instance: UInt64?
    var model_port: UInt16?
    var model_name: String?
    var message: String?
    var inspection_trusted: Bool?
    var nodes: [WindowInspectionNode]?
    var coverage_reason: String?
}

enum PanelStatusRequest: String {
    case status
    case modelGuard = "model_guard"

    func reply(sessionID: UUID, descriptionsEnabled: Bool, modelRevision: UUID,
               addInputStatus: (inout Reply) -> Void) -> Reply {
        var reply = Reply(status: .connected, session_id: sessionID,
                          local_descriptions_enabled: descriptionsEnabled, model_revision: modelRevision)
        if self == .status { addInputStatus(&reply) }
        return reply
    }
}

// Unknown applicable states are encoded as null; absent entries are inapplicable.
enum InspectionState: Encodable, Sendable {
    case known(Bool), unknown, mixed

    func encode(to encoder: Encoder) throws {
        var value = encoder.singleValueContainer()
        switch self {
        case .known(let state): try value.encode(state)
        case .unknown: try value.encodeNil()
        case .mixed: try value.encode("mixed")
        }
    }
}

struct WindowInspectionNode: Encodable, Sendable {
    var ref: UUID
    var parent: UUID?
    var role: String
    var name: String?
    var enabled: InspectionState?
    var checked: InspectionState?
    var selected: InspectionState?
    var focused: InspectionState?
    var expanded: InspectionState?
}
