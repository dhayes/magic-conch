import ApplicationServices
import CoreGraphics
import Foundation

struct WindowInspectionRequest: Decodable, Sendable {
    let session_id: UUID
    let query: String?
    let within_ref: UUID?
}

struct InspectionReference: @unchecked Sendable {
    let process: pid_t
    let path: [AXUIElement]
    let expiry: ContinuousClock.Instant
}

struct NativeWindowInspection: @unchecked Sendable {
    var nodes: [WindowInspectionNode] = []
    var refs: [UUID: InspectionReference] = [:]
    var partial: String?
    var stale = false
}

struct WindowStack: Equatable {
    let id: CGWindowID
    let window: CGRect
    let occluders: [CGRect]

    // The Quartz list is front to back. Reject overlapping windows even if their
    // ownership or opacity would allow some of the underlying pixels to show.
    static func focused(process: pid_t, frame: CGRect, display: CGRect) -> Self? {
        guard !frame.isEmpty, display.contains(frame),
              let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements],
                                                     kCGNullWindowID) as? [[String: Any]] else { return nil }
        return qualify(process: process, frame: frame, display: display, list: list)
    }

    static func qualify(process: pid_t, frame: CGRect, display: CGRect, list: [[String: Any]]) -> Self? {
        guard !frame.isEmpty, display.contains(frame), list.count <= 512 else { return nil }
        var found: Self?
        var above: [CGRect] = []
        for record in list {
            guard let raw = record[kCGWindowBounds as String] as? NSDictionary,
                  let rect = CGRect(dictionaryRepresentation: raw as CFDictionary),
                  let owner = record[kCGWindowOwnerPID as String] as? NSNumber else { return nil }
            if owner.int32Value == process && rect == frame {
                guard found == nil, let id = record[kCGWindowNumber as String] as? NSNumber,
                      let sharing = record[kCGWindowSharingState as String] as? NSNumber,
                      sharing.intValue != 0, let alpha = record[kCGWindowAlpha as String] as? NSNumber,
                      alpha.doubleValue == 1 else { return nil }
                found = Self(id: id.uint32Value, window: frame, occluders: above)
            } else if found == nil && rect.intersects(frame) {
                above.append(rect)
            }
        }
        return found
    }

    func visible(_ rect: CGRect) -> Bool {
        !rect.isEmpty && window.contains(rect) && !occluders.contains(where: { $0.intersects(rect) })
    }
}

private final class AXWindowRead {
    let process: pid_t
    let started = ContinuousClock.now
    var finishing = false
    var calls = 0

    init(process: pid_t) { self.process = process }

    var hasBudget: Bool {
        calls < (finishing ? 3000 : 2000) && ContinuousClock.now < started.advanced(by: .milliseconds(finishing ? 900 : 600))
    }

    func prepare(_ item: AXUIElement) -> Bool {
        guard hasBudget else { return false }
        calls += 1
        return AXUIElementSetMessagingTimeout(item, 0.06) == .success
    }

    func attribute(_ item: AXUIElement, _ key: String) -> CFTypeRef? {
        guard prepare(item) else { return nil }
        var value: CFTypeRef?
        return AXUIElementCopyAttributeValue(item, key as CFString, &value) == .success ? value : nil
    }

    func element(_ item: AXUIElement, _ key: String) -> AXUIElement? {
        guard let value = attribute(item, key), CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        return (value as! AXUIElement)
    }

    func owned(_ item: AXUIElement) -> Bool {
        var pid: pid_t = 0
        return AXUIElementGetPid(item, &pid) == .success && pid == process
    }

    // Distinguish an unsupported subrole from a failed protection check.
    func safeRole(_ item: AXUIElement) -> String? {
        guard owned(item), let role = attribute(item, kAXRoleAttribute) as? String,
              !role.hasPrefix("AXSecure"), prepare(item) else { return nil }
        var raw: CFTypeRef?
        switch AXUIElementCopyAttributeValue(item, "AXProtectedContent" as CFString, &raw) {
        case .success:
            guard let raw, CFGetTypeID(raw) == CFBooleanGetTypeID(), raw as? Bool == false else { return nil }
        case .attributeUnsupported, .noValue: break
        default: return nil
        }
        guard prepare(item) else { return nil }
        raw = nil
        switch AXUIElementCopyAttributeValue(item, kAXSubroleAttribute as CFString, &raw) {
        case .success:
            guard let subrole = raw as? String, !subrole.hasPrefix("AXSecure") else { return nil }
            return subrole == "AXTabButton" ? "AXTabButton" : role
        case .attributeUnsupported, .noValue: return role
        default: return nil
        }
    }

    func reaches(_ descendant: AXUIElement, ancestor: AXUIElement) -> Bool {
        var item = descendant
        for _ in 0..<24 {
            guard owned(item) else { return false }
            if CFEqual(item, ancestor) { return true }
            guard let parent = element(item, kAXParentAttribute), !CFEqual(parent, item) else { return false }
            item = parent
        }
        return false
    }

    func hit(_ node: AXUIElement, rect: CGRect) -> Bool {
        let app = AXUIElementCreateApplication(process)
        guard prepare(app) else { return false }
        var hit: AXUIElement?
        return AXUIElementCopyElementAtPosition(app, Float(rect.midX), Float(rect.midY), &hit) == .success
            && hit.map { reaches($0, ancestor: node) } == true
    }

    func state(_ item: AXUIElement, _ key: String) -> InspectionState {
        guard let value = attribute(item, key), CFGetTypeID(value) == CFBooleanGetTypeID(),
              let flag = value as? Bool else { return .unknown }
        return .known(flag)
    }

    func label(_ item: AXUIElement) -> String? {
        let title = attribute(item, kAXTitleAttribute) as? String
        let text = title?.isEmpty == false ? title : attribute(item, kAXDescriptionAttribute) as? String
        guard let text, !text.isEmpty, text.utf8.count <= 256, text.rangeOfCharacter(from: .controlCharacters) == nil else { return nil }
        return text
    }

    func checkbox(_ item: AXUIElement) -> InspectionState {
        guard let n = attribute(item, kAXValueAttribute) as? NSNumber else { return .unknown }
        switch n.doubleValue {
        case 0: return .known(false)
        case 1: return .known(true)
        case 2: return .mixed
        default: return .unknown
        }
    }

    static let roles = [
        "AXButton": "button", "AXPopUpButton": "combo_box", "AXComboBox": "combo_box",
        "AXCheckBox": "check_box", "AXTextField": "text_field", "AXTextArea": "text_field",
        "AXLink": "link", "AXMenuItem": "menu_item", "AXSlider": "slider",
        "AXRadioButton": "radio_button", "AXTabButton": "tab",
        "AXDisclosureTriangle": "disclosure", "AXGroup": "group", "AXRow": "row",
    ]

    func inspect(_ request: WindowInspectionRequest, display: CGRect,
                 within: InspectionReference?) -> NativeWindowInspection? {
        guard AXIsProcessTrusted() else { return nil }
        let app = AXUIElementCreateApplication(process)
        guard let window = element(app, kAXFocusedWindowAttribute), owned(window),
              let frame = KeyboardFocus.bounds(of: window),
              let stack = WindowStack.focused(process: process, frame: frame, display: display) else { return nil }
        let start = within?.path ?? [window]
        if let within {
            guard within.process == process, within.expiry > .now, start.count <= 24,
                  let first = start.first, CFEqual(first, window) else {
                return NativeWindowInspection(stale: true)
            }
            for (parent, child) in zip(start, start.dropFirst()) {
                guard safeRole(child) != nil, let actual = element(child, kAXParentAttribute),
                      CFEqual(actual, parent) else { return NativeWindowInspection(stale: true) }
            }
        }
        var result = NativeWindowInspection()
        var queue: [([AXUIElement], UUID?)] = [(start, nil)]
        var offset = 0
        let query = request.query?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        var visited = [AXUIElement]()
        var rectangles = [UUID: CGRect]()
        var matches = Set<UUID>()
        while offset < queue.count {
            guard hasBudget, result.nodes.count < 48 else { result.partial = "inspection_limit"; break }
            let (path, parentRef) = queue[offset]
            offset += 1
            guard let node = path.last, !visited.contains(where: { CFEqual($0, node) }), let role = safeRole(node) else {
                result.partial = "unverified_subtree"; continue
            }
            visited.append(node)
            var nextParent = parentRef
            if let wireRole = Self.roles[role] {
                if let rect = KeyboardFocus.bounds(of: node), stack.visible(rect), hit(node, rect: rect) {
                    let name = label(node)

                    let isGroup = wireRole == "group" || wireRole == "row"
                    if (isGroup && name != nil) || (!isGroup && (query.isEmpty || name?.localizedCaseInsensitiveContains(query) == true)) {
                        let ref = UUID()
                        let value = WindowInspectionNode(ref: ref, parent: parentRef, role: wireRole, name: name)
                        result.nodes.append(value)
                        result.refs[ref] = InspectionReference(process: process, path: path,
                                                              expiry: .now.advanced(by: .seconds(30)))
                        rectangles[ref] = rect
                        if query.isEmpty || name?.localizedCaseInsensitiveContains(query) == true { matches.insert(ref) }
                        if isGroup { nextParent = ref }
                    }
                } else {
                    result.partial = "unverified_subtree"
                }
            }
            if ["AXTextField", "AXTextArea", "AXStaticText", "AXImage"].contains(role) { continue }
            guard path.count < 24, prepare(node) else { result.partial = "inspection_limit"; continue }
            var count: CFIndex = 0
            let key = kAXChildrenAttribute as CFString
            let childStatus = AXUIElementGetAttributeValueCount(node, key, &count)
            if childStatus == .attributeUnsupported || childStatus == .noValue || (childStatus == .success && count == 0) { continue }
            guard childStatus == .success, count > 0 else { result.partial = "unverified_subtree"; continue }
            let room = min(count, 160 - queue.count)
            if room < count { result.partial = "inspection_limit" }
            guard room > 0, prepare(node) else { continue }
            var children: CFArray?
            guard AXUIElementCopyAttributeValues(node, key, 0, room, &children) == .success,
                  let values = children as? [CFTypeRef] else { result.partial = "unverified_subtree"; continue }
            for value in values.prefix(room) {
                guard CFGetTypeID(value) == AXUIElementGetTypeID() else { result.partial = "unverified_subtree"; continue }
                let child = value as! AXUIElement
                guard owned(child), let parent = element(child, kAXParentAttribute), CFEqual(parent, node) else {
                    result.partial = "unverified_subtree"; continue
                }
                queue.append((path + [child], nextParent))
            }
        }
        if !query.isEmpty {
            // Include the surviving matches' named ancestor chain for disambiguation.
            for node in result.nodes.reversed() where matches.contains(node.ref) {
                if let parent = node.parent { matches.insert(parent) }
            }
            result.nodes.removeAll { !matches.contains($0.ref) }
            result.refs = result.refs.filter { matches.contains($0.key) }
        }
        // A provider can change during traversal while the same application stays
        // focused. Only publish nodes whose ownership, name, and visibility survive.
        finishing = true
        guard AXIsProcessTrusted(), let now = KeyboardFocus.bounds(of: window), now == frame,
              let latest = WindowStack.focused(process: process, frame: now, display: display),
              latest.id == stack.id else { return nil }
        let focused = element(app, kAXFocusedUIElementAttribute)
        var verified = Set<UUID>()
        var verifiedNodes = [WindowInspectionNode]()
        for var item in result.nodes {
            guard hasBudget else { result.partial = "inspection_limit"; break }
            guard item.parent.map(verified.contains) != false, let path = result.refs[item.ref]?.path,
                  let node = path.last, let role = safeRole(node), Self.roles[role] == item.role,
                  let rect = KeyboardFocus.bounds(of: node), rectangles[item.ref] == rect,
                  latest.visible(rect), hit(node, rect: rect), label(node) == item.name,
                  zip(path, path.dropFirst()).allSatisfy({ parent, child in
                      guard safeRole(parent) != nil, let actual = element(child, kAXParentAttribute) else { return false }
                      return CFEqual(actual, parent)
                  }) else { result.partial = "unverified_subtree"; continue }
            if item.role != "group" && item.role != "row" {
                item.enabled = state(node, kAXEnabledAttribute)
                item.focused = focused.map { .known(CFEqual($0, node)) } ?? .unknown
            }
            if item.role == "check_box" { item.checked = checkbox(node) }
            if ["row", "tab", "radio_button"].contains(item.role) { item.selected = state(node, kAXSelectedAttribute) }
            if item.role == "disclosure" { item.expanded = state(node, kAXExpandedAttribute) }
            verified.insert(item.ref)
            verifiedNodes.append(item)
        }
        result.nodes = verifiedNodes
        result.refs = result.refs.filter { verified.contains($0.key) }
        var finalFocus: CFTypeRef?
        guard AXUIElementSetMessagingTimeout(app, 0.06) == .success,
              AXUIElementCopyAttributeValue(app, kAXFocusedWindowAttribute as CFString, &finalFocus) == .success,
              let finalFocus, CFEqual(window, finalFocus), AXIsProcessTrusted(),
              WindowStack.focused(process: process, frame: frame, display: display) == latest else { return nil }
        return result
    }
}

enum WindowInspection {
    static func read(process: pid_t, display: CGRect, request: WindowInspectionRequest,
                     within: InspectionReference?) -> NativeWindowInspection? {
        AXWindowRead(process: process).inspect(request, display: display, within: within)
    }
}
