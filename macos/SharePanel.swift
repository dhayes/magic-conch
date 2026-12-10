import AppKit
import ApplicationServices
import CoreGraphics
import Foundation
import ImageIO
import ScreenCaptureKit
import UniformTypeIdentifiers

private struct ShareSession {
    let id = UUID()
    let displayID: CGDirectDisplayID
    let frame: NSRect
    let scale: CGFloat
    let allowsInputControl: Bool
    let inputPace: MacInputPace
}

private struct PanelCommand: Sendable {
    let text: String
    let inputID: UUID?
}

// The pipe reader can cancel while the main actor is busy. Serialize the
// cancellation check with each individual Quartz post (or down/up pair).
private final class InputCancellation: @unchecked Sendable {
    private let lock = NSLock()
    private var id: UUID?
    private var cancelled = false
    private var closed = false

    func begin(_ action: UUID) {
        lock.withLock {
            if id != action {
                id = action
                cancelled = false
            }
        }
    }

    func cancel(_ action: UUID) {
        lock.withLock {
            if id == action { cancelled = true }
        }
    }

    func close() {
        lock.withLock { closed = true }
    }

    func allows(_ action: UUID) -> Bool {
        lock.withLock { !closed && id == action && !cancelled }
    }

    func post(_ action: UUID, _ send: () -> Bool) -> Bool? {
        lock.withLock {
            guard !closed, id == action, !cancelled else { return nil }
            return send()
        }
    }
}

@MainActor
private final class DisplayArrangementView: NSView {
    private var displayFrames: [NSRect] = []
    private var buttons: [NSButton] = []

    func update(screens: [NSScreen], target: AnyObject, action: Selector) {
        buttons.forEach { $0.removeFromSuperview() }
        displayFrames = screens.map(\.frame)
        buttons = screens.enumerated().map { index, screen in
            let button = NSButton(title: String(index + 1), target: target, action: action)
            button.tag = index
            button.setButtonType(.pushOnPushOff)
            button.bezelStyle = .smallSquare
            button.toolTip = screen.localizedName
            button.setAccessibilityLabel("Display \(index + 1), \(screen.localizedName)")
            addSubview(button)
            return button
        }
        needsLayout = true
    }

    func setSelection(_ index: Int, enabled: Bool) {
        for button in buttons {
            button.state = button.tag == index ? .on : .off
            button.isEnabled = enabled
        }
    }

    override func layout() {
        super.layout()
        let desktop = displayFrames.reduce(NSRect.null) { $0.union($1) }
        guard !desktop.isEmpty, !bounds.isEmpty else { return }
        let scale = min(bounds.width / desktop.width, bounds.height / desktop.height)
        let origin = NSPoint(
            x: bounds.midX - desktop.width * scale / 2,
            y: bounds.midY - desktop.height * scale / 2
        )
        for (button, display) in zip(buttons, displayFrames) {
            let frame = NSRect(
                x: origin.x + (display.minX - desktop.minX) * scale,
                y: origin.y + (display.minY - desktop.minY) * scale,
                width: display.width * scale,
                height: display.height * scale
            )
            button.frame = frame.insetBy(dx: min(2, frame.width / 4), dy: min(2, frame.height / 4))
        }
    }
}

@available(macOS 14.0, *)
@MainActor
private final class SharePanel: NSObject, NSApplicationDelegate {
    private let window = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 440, height: 650),
        styleMask: [.titled, .closable],
        backing: .buffered,
        defer: false
    )
    private let displayPicker = NSPopUpButton(frame: .zero, pullsDown: false)
    private let displayArrangement = DisplayArrangementView()
    private let statusLabel = NSTextField(wrappingLabelWithString: "Select a display to share.")
    private let shareButton = NSButton()
    private let allowInputControl = NSButton(checkboxWithTitle: "Allow keyboard and pointer input", target: nil, action: nil)
    private let inputPacePicker = NSPopUpButton(frame: .zero, pullsDown: false)
    private let keyboardTakeover = KeyboardTakeover()
    private let pointerActivity = PointerActivity()
    private let localModelSetup = LocalModelSetup()
    private let inputCancellation = InputCancellation()
    private let focusProbe = KeyboardFocusProbe()
    private let inspectionProbe = BoundedAXProbe<NativeWindowInspection>()
    private let inspectionRequested = CommandLine.arguments.contains("--window-inspection-v1")
    private var inspectionReferences = [UUID: InspectionReference]()
    private var inspectionKeyboardActivity: SuspendingClock.Instant?
    private var inspectionPointerActivity: SuspendingClock.Instant?
    private let cancelledInput = Reply(status: .error, message: "macOS input cancelled.")
    private var displayIDs: [CGDirectDisplayID] = []
    private let replyWriter = PanelReplyWriter(output: .standardOutput)
    private var session: ShareSession? {
        didSet {
            replyWriter.setSession(session?.id)
            inspectionReferences.removeAll()
        }
    }
    private var controlLease: MacControlLease?
    private var inputObservation: InputObservation?
    private var textAction: TextControlAction?
    private var pointerAction: PointerControlAction?

    func applicationDidFinishLaunching(_ notification: Notification) {
        window.title = "Desktop MCP Sharing"
        window.isReleasedWhenClosed = false

        shareButton.title = "Start Sharing"
        shareButton.bezelStyle = .rounded
        shareButton.target = self
        shareButton.action = #selector(toggleSharing)

        let displayLabel = NSTextField(labelWithString: "Display to share")
        displayLabel.setAccessibilityElement(false)
        displayPicker.setAccessibilityLabel("Display to share")
        displayPicker.target = self
        displayPicker.action = #selector(displaySelectionChanged)
        allowInputControl.target = self
        allowInputControl.action = #selector(displaySelectionChanged)
        inputPacePicker.addItems(withTitles: MacInputPace.allCases.map(\.rawValue))
        inputPacePicker.setAccessibilityLabel("Input pace")
        let paceRow = NSStackView(views: [NSTextField(labelWithString: "Input pace"), inputPacePicker])

        let takeoverLabel = NSTextField(wrappingLabelWithString:
            "Press Ctrl+Escape in any app or click Stop Sharing to end capture. Input Monitoring is required."
                + (inspectionRequested ? " Sharing can send visible control names and states to the client, including in view-only mode." : ""))
        let stack = NSStackView(views: [
            displayLabel, displayArrangement, displayPicker, allowInputControl, paceRow,
            takeoverLabel, statusLabel, shareButton, localModelSetup.view,
        ])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 10
        stack.translatesAutoresizingMaskIntoConstraints = false
        if let content = window.contentView {
            content.addSubview(stack)
            NSLayoutConstraint.activate([
                stack.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 20),
                stack.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -20),
                stack.topAnchor.constraint(equalTo: content.topAnchor, constant: 16),
                displayArrangement.trailingAnchor.constraint(equalTo: stack.trailingAnchor),
                displayArrangement.heightAnchor.constraint(equalToConstant: 120),
                displayPicker.trailingAnchor.constraint(lessThanOrEqualTo: stack.trailingAnchor),
                statusLabel.trailingAnchor.constraint(equalTo: stack.trailingAnchor),
                takeoverLabel.trailingAnchor.constraint(equalTo: stack.trailingAnchor),
                localModelSetup.view.trailingAnchor.constraint(equalTo: stack.trailingAnchor),
                stack.bottomAnchor.constraint(lessThanOrEqualTo: content.bottomAnchor, constant: -16),
            ])
        }

        refreshDisplays()
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(displaysChanged(_:)),
            name: NSApplication.didChangeScreenParametersNotification,
            object: nil
        )
        let workspace = NSWorkspace.shared.notificationCenter
        for name in [NSWorkspace.sessionDidResignActiveNotification, NSWorkspace.willSleepNotification] {
            workspace.addObserver(self, selector: #selector(sessionBecameInactive(_:)), name: name, object: nil)
        }
        DistributedNotificationCenter.default().addObserver(
            self, selector: #selector(sessionBecameInactive(_:)),
            name: Notification.Name("com.apple.screenIsLocked"), object: nil)
        window.center()
        window.makeKeyAndOrderFront(nil)
        NSApp.activate()
        localModelSetup.refresh()
        startCommandLoop()
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        true
    }

    func applicationWillTerminate(_ notification: Notification) {
        session = nil
        keyboardTakeover.stop()
        pointerActivity.stop()
        localModelSetup.stop()
    }

    @objc private func displaysChanged(_ notification: Notification) {
        if session != nil {
            stopSharing("Display settings changed. Select a display and start sharing again.")
        }
        refreshDisplays()
    }

    @objc private func sessionBecameInactive(_ notification: Notification) {
        if session != nil {
            stopSharing("The login session became inactive. Start sharing again.")
        }
    }

    private func refreshDisplays() {
        let previous = selectedDisplayID()
        let displays = NSScreen.screens.compactMap { screen in
            Self.displayID(screen).map { (id: $0, screen: screen) }
        }
        displayIDs = displays.map(\.id)
        displayPicker.removeAllItems()
        for (index, display) in displays.enumerated() {
            displayPicker.addItem(withTitle: "\(index + 1). \(display.screen.localizedName)")
        }
        if let previous, let index = displayIDs.firstIndex(of: previous) {
            displayPicker.selectItem(at: index)
        }
        displayArrangement.update(screens: displays.map(\.screen), target: self, action: #selector(selectDisplay(_:)))
        displaySelectionChanged()
    }

    @objc private func selectDisplay(_ sender: NSButton) {
        guard session == nil, displayIDs.indices.contains(sender.tag) else { return }
        displayPicker.selectItem(at: sender.tag)
        displaySelectionChanged()
    }

    @objc private func displaySelectionChanged() {
        let canSelect = session == nil && !displayIDs.isEmpty
        displayPicker.isEnabled = canSelect
        allowInputControl.isEnabled = canSelect
        inputPacePicker.isEnabled = canSelect && allowInputControl.state == .on
        displayArrangement.setSelection(displayPicker.indexOfSelectedItem, enabled: canSelect)
        shareButton.isEnabled = session != nil || selectedDisplayID() != nil
    }

    private static func displayID(_ screen: NSScreen) -> CGDirectDisplayID? {
        let key = NSDeviceDescriptionKey("NSScreenNumber")
        return (screen.deviceDescription[key] as? NSNumber)?.uint32Value
    }

    private func selectedDisplayID() -> CGDirectDisplayID? {
        let index = displayPicker.indexOfSelectedItem
        return displayIDs.indices.contains(index) ? displayIDs[index] : nil
    }

    @objc private func toggleSharing() {
        if session != nil {
            stopSharing("Sharing stopped.")
            return
        }
        guard let displayID = selectedDisplayID() else { return }
        guard Self.loginIsActive else { statusLabel.stringValue = "Unlock the active login to start sharing."; return }
        guard CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess() else {
            statusLabel.stringValue = "Allow screen recording in Privacy & Security, then start sharing again. If macOS asks, restart the MCP client."
            return
        }
        guard let screen = NSScreen.screens.first(where: { Self.displayID($0) == displayID }) else {
            refreshDisplays()
            statusLabel.stringValue = "The selected display is unavailable."
            return
        }
        let allowsInputControl = allowInputControl.state == .on
        if allowsInputControl && !CGPreflightPostEventAccess() {
            _ = CGRequestPostEventAccess()
            statusLabel.stringValue = "Allow input in Privacy & Security → Accessibility, then start sharing again."
            return
        }
        let lease = allowsInputControl ? MacControlLease() : nil
        guard !allowsInputControl || lease != nil else {
            statusLabel.stringValue = "Another sharing panel owns keyboard and pointer control, or the control lock is unavailable. Stop its control grant or share view-only."
            return
        }
        if let error = keyboardTakeover.start(onStop: { [weak self] message in
            self?.stopSharing(message)
        }) {
            statusLabel.stringValue = error
            return
        }
        pointerActivity.start()
        if allowsInputControl && pointerActivity.isIdle == nil {
            stopSharing("Pointer monitoring is unavailable. Start sharing again to enable keyboard input.")
            return
        }
        controlLease = lease
        session = ShareSession(
            displayID: displayID, frame: screen.frame, scale: screen.backingScaleFactor,
            allowsInputControl: allowsInputControl,
            inputPace: MacInputPace(rawValue: inputPacePicker.titleOfSelectedItem ?? "") ?? .immediate
        )
        displaySelectionChanged()
        shareButton.title = "Stop Sharing"
        let mode = allowsInputControl ? "with keyboard and pointer input" : "in view-only mode"
        statusLabel.stringValue = "Sharing \(displayPicker.titleOfSelectedItem ?? "selected display") \(mode)."
    }

    private func stopSharing(_ message: String) {
        session = nil
        controlLease = nil
        inputObservation = nil
        textAction = nil
        pointerAction = nil
        allowInputControl.state = .off
        keyboardTakeover.stop()
        pointerActivity.stop()
        displaySelectionChanged()
        shareButton.title = "Start Sharing"
        statusLabel.stringValue = message
    }

    private static var loginIsActive: Bool {
        guard let info = CGSessionCopyCurrentDictionary() as? [String: Any] else { return false }
        return info["kCGSSessionOnConsoleKey"] as? Bool == true
            && info["kCGSessionLoginDoneKey"] as? Bool == true
            && info["CGSSessionScreenIsLocked"] as? Bool != true
    }

    private func currentSession() -> ShareSession? {
        guard let session else { return nil }
        guard Self.loginIsActive else {
            stopSharing("The login session became inactive. Start sharing again.")
            return nil
        }
        guard keyboardTakeover.isReady else {
            stopSharing("Keyboard monitoring is unavailable. Start sharing again.")
            return nil
        }
        guard CGPreflightScreenCaptureAccess() else {
            stopSharing("Screen recording permission was revoked.")
            return nil
        }
        guard let screen = NSScreen.screens.first(where: { Self.displayID($0) == session.displayID }) else {
            stopSharing("The shared display was disconnected.")
            return nil
        }
        guard screen.frame == session.frame, screen.backingScaleFactor == session.scale else {
            stopSharing("Display settings changed. Select a display and start sharing again.")
            return nil
        }
        if session.allowsInputControl && (pointerActivity.isIdle == nil || !CGPreflightPostEventAccess()) {
            stopSharing("A keyboard control permission or monitor became unavailable. Start sharing again.")
            return nil
        }
        return session
    }

    private func inputContext(_ session: ShareSession) -> InputContext? {
        guard session.allowsInputControl, keyboardTakeover.isIdle, pointerActivity.isIdle == true,
              let keyboard = keyboardTakeover.lastActivity, let pointer = pointerActivity.lastActivity,
              let app = NSWorkspace.shared.frontmostApplication, app.bundleIdentifier != "com.apple.loginwindow",
              app.processIdentifier > 0,
              !(0...127).contains(where: { CGEventSource.keyState(.hidSystemState, key: CGKeyCode($0)) }) else { return nil }
        return InputContext(keyboardActivity: keyboard, pointerActivity: pointer, focusedProcess: app.processIdentifier)
    }

    private func keyboardFocus(_ context: InputContext?, in session: ShareSession) async -> KeyboardFocus? {
        guard let process = context?.keyboardTarget(excluding: ProcessInfo.processInfo.processIdentifier) else {
            return nil
        }
        // A different app's Accessibility server can stall. Keep the main run loop available
        // for physical activity and Stop Sharing while the query is pending.
        let bounds = CGDisplayBounds(session.displayID)
        return await focusProbe.query { KeyboardFocus.current(for: process, within: bounds) }
    }

    private func pressKey(_ payload: Substring, actionID: UUID) async -> Reply {
        guard payload.utf8.count <= 512,
              let request = try? JSONDecoder().decode(KeyboardControlRequest.self, from: Data(payload.utf8)) else {
            return Reply(status: .error, message: "Invalid keyboard input request.")
        }
        guard let session = currentSession(), session.id == request.session_id, session.allowsInputControl else {
            return Reply(status: .error, message: "Start a sharing session with keyboard input enabled.")
        }
        guard let context = inputContext(session) else {
            return Reply(status: .error, message: "Wait for local input to finish, then take a fresh screenshot of the focused app.")
        }
        guard let focus = await keyboardFocus(context, in: session),
              currentSession()?.id == session.id, inputContext(session) == context,
              inputObservation?.acceptsKeyboard(
                  request.frame_id, context: context, focus: focus, now: SuspendingClock.now
              ) == true else {
            return Reply(status: .error, message: "The focused window or control could not be verified. Focus the target and take a fresh screenshot.")
        }
        let process = context.focusedProcess
        guard let posted = inputCancellation.post(actionID, {
            inputObservation = nil
            textAction = nil
            pointerAction = nil
            return request.key.post(to: process)
        }) else {
            return cancelledInput
        }
        guard posted else {
            return Reply(status: .error, message: "The keyboard event could not be created.")
        }
        return Reply(status: .inputSent)
    }

    private func typeTextStep(_ payload: Substring, actionID: UUID) async -> Reply {
        guard payload.utf8.count <= 512,
              let step = try? JSONDecoder().decode(TextControlStep.self, from: Data(payload.utf8)),
              step.action_id == actionID,
              step.character.unicodeScalars.count == 1,
              let scalar = step.character.unicodeScalars.first,
              scalar.properties.generalCategory != .control || step.character == "\n" else {
            return Reply(status: .error, message: "Invalid text input request.")
        }
        guard let session = currentSession(), session.id == step.session_id,
              let context = inputContext(session) else {
            textAction = nil
            return Reply(status: .error, message: "Local input is active or the keyboard sharing session ended.")
        }
        guard let focus = await keyboardFocus(context, in: session),
              currentSession()?.id == session.id, inputContext(session) == context else {
            textAction = nil
            return Reply(status: .error, message: "The focused window or control could not be verified. Focus the target and take a fresh screenshot.")
        }
        let process = context.focusedProcess
        let now = SuspendingClock.now
        if step.first {
            textAction = nil
            pointerAction = nil
            if inputObservation?.acceptsKeyboard(step.frame_id, context: context, focus: focus, now: now) == true {
                textAction = TextControlAction(id: step.action_id, context: context, focus: focus, startedAt: now)
            }
        }
        guard textAction?.accepts(step.action_id, context: context, focus: focus, now: now) == true else {
            textAction = nil
            return Reply(status: .error, message: "The focused window, control, or local input changed. Take a fresh screenshot before typing.")
        }
        guard let sent = inputCancellation.post(actionID, {
            inputObservation = nil
            if step.last { textAction = nil }
            return step.character == "\n"
                ? KeyboardControlRequest.Key.enter.post(to: process)
                : postKeyboardStroke(code: 0, text: step.character, to: process)
        }) else {
            textAction = nil
            return cancelledInput
        }
        guard sent else {
            textAction = nil
            return Reply(status: .error, message: "A text event could not be created.")
        }
        return Reply(status: .inputSent, input_pace: session.inputPace.wireValue)
    }

    private func movePointerStep(_ payload: Substring, actionID: UUID) -> Reply {
        guard payload.utf8.count <= 512,
              let step = try? JSONDecoder().decode(PointerMoveStep.self, from: Data(payload.utf8)),
              step.action_id == actionID else {
            return Reply(status: .error, message: "Invalid pointer input request.")
        }
        guard let session = currentSession(), session.id == step.session_id,
              let context = inputContext(session) else {
            pointerAction = nil
            return Reply(status: .error, message: "Local input is active or the sharing session ended.")
        }
        let now = SuspendingClock.now
        if step.first {
            pointerAction = nil
            textAction = nil
            guard let observation = inputObservation,
                  observation.accepts(step.frame_id, context: context, now: now),
                  let image = observation.image else {
                return Reply(status: .error, message: "Take a fresh screenshot before moving the pointer.")
            }
            let pixels = CGSize(width: image.width, height: image.height)
            var target: PointerTarget?
            if let gesture = step.gesture {
                guard let region = PointerRegion.rect(for: step, size: pixels) else {
                    return Reply(status: .error, message: "The verification region must be inside the screenshot and contain the target.")
                }
                target = PointerTarget(region: region, image: image, gesture: gesture)
            }
            let bounds = CGDisplayBounds(session.displayID)
            guard let cursor = CGEvent(source: nil)?.location,
                  let point = PointerPath.point(x: step.x, y: step.y, pixels: pixels, display: bounds) else {
                return Reply(status: .error, message: "The pointer target is outside the screenshot or the display is unavailable.")
            }
            let path = PointerPath(cursor: cursor, destination: point, bounds: bounds, pace: session.inputPace)
            pointerAction = PointerControlAction(
                id: step.action_id, context: context, startedAt: now, path: path, target: target
            )
        }
        guard let action = pointerAction, action.id == step.action_id, action.context == context else {
            pointerAction = nil
            return Reply(status: .error, message: "The focused app or local input changed. Take a fresh screenshot before moving again.")
        }
        let elapsed = action.startedAt.duration(to: now)
        guard let moved = inputCancellation.post(actionID, {
            inputObservation = nil
            return PointerControlAction.move(to: action.path.point(at: elapsed))
        }) else {
            pointerAction = nil
            return cancelledInput
        }
        guard moved else {
            pointerAction = nil
            return Reply(status: .error, message: "A pointer event could not be created.")
        }
        if elapsed >= action.path.duration {
            if action.target == nil { pointerAction = nil }
            return Reply(status: .inputSent)
        }
        return Reply(status: .inputMoving)
    }

    private func pointerStep(_ payload: Substring, actionID: UUID, commit: Bool) async -> Reply {
        guard payload.utf8.count <= 256,
              let request = try? JSONDecoder().decode(PointerCommit.self, from: Data(payload.utf8)),
              request.action_id == actionID else {
            return Reply(status: .error, message: "Invalid pointer request.")
        }
        guard let session = currentSession(), session.id == request.session_id,
              var action = pointerAction, action.id == request.action_id,
              let target = action.target else {
            return Reply(status: .error, message: "The pointer action expired. Take a fresh screenshot.")
        }
        // Consume this phase before any suspension or attempt to post input.
        pointerAction = nil
        inputObservation = nil
        let interrupted = Reply(status: .error, message: "Local input, focus, or pointer position changed. Take a fresh screenshot.")
        guard pointerContextMatches(action, session: session) else { return interrupted }
        let now = SuspendingClock.now
        if !commit {
            let elapsed = action.startedAt.duration(to: now)
            guard action.verifiedAt == nil, elapsed >= action.path.duration, elapsed <= .seconds(5) else {
                return Reply(status: .error, message: "Pointer movement has not completed or expired.")
            }
            action.verifiedAt = now
            pointerAction = action
            return Reply(status: .inputSent)
        }
        let limit: Duration = action.remainingScroll == nil ? .milliseconds(750) : .seconds(5)
        guard let verified = action.verifiedAt, verified.duration(to: now) <= limit else {
            return Reply(status: .error, message: "The pointer verification expired. Take a fresh screenshot.")
        }
        if action.remainingScroll == nil {
            // The serialized command loop cannot publish an intervening screenshot between
            // this capture and activation. Recheck grant and physical input after suspension.
            guard let latest = try? await captureImage(session) else {
                return Reply(status: .error, message: "Could not recheck the target. Take a fresh screenshot.")
            }
            let captured = SuspendingClock.now
            let comparison = await Task.detached { target.compare(latest) }.value
            guard inputCancellation.allows(actionID) else { return cancelledInput }
            guard pointerContextMatches(action, session: session) else { return interrupted }
            guard verified.duration(to: SuspendingClock.now) <= limit else {
                return Reply(status: .error, message: "The pointer verification expired. Take a fresh screenshot.")
            }
            switch comparison {
            case .unavailable:
                return Reply(status: .error, message: "Could not compare the target. Take a fresh screenshot.")
            case .changed:
                let changed = Reply(status: .error, message: "The target changed after moving. Take a fresh screenshot.")
                guard case .click = target.gesture, request.return_hover_frame == true else { return changed }
                let png = await Task.detached { Self.encodePNG(latest) }.value
                guard pointerContextMatches(action, session: session) else { return interrupted }
                guard let png, png.count <= Reply.maxPNGBytes,
                      verified.duration(to: SuspendingClock.now) <= limit else { return changed }
                // Reuse the image that failed comparison. Only a new pointer request may use it.
                let observation = InputObservation(context: action.context, capturedAt: captured, image: latest)
                guard inputCancellation.post(actionID, {
                    inputObservation = observation
                    return true
                }) == true else {
                    return cancelledInput
                }
                return Reply(status: .hoverChanged, session_id: session.id, png: png,
                             frame_id: observation.id, action_id: actionID)
            case .matched:
                break
            }
            action.verifiedAt = captured
        }
        switch target.gesture {
        case .click:
            guard let clicked = inputCancellation.post(actionID, {
                PointerControlAction.click(at: action.path.destination)
            }) else { return cancelledInput }
            return clicked ? Reply(status: .inputSent)
                : Reply(status: .error, message: "The click events could not be created.")
        case .scroll(let axis, let steps):
            let remaining = action.remainingScroll ?? steps
            let tick = session.inputPace == .immediate ? remaining : remaining.signum()
            guard let scrolled = inputCancellation.post(actionID, {
                PointerControlAction.scroll(at: action.path.destination, axis: axis, steps: tick)
            }) else { return cancelledInput }
            guard scrolled else {
                return Reply(status: .error, message: "The scroll event could not be created.")
            }
            if tick == remaining { return Reply(status: .inputSent) }
            action.remainingScroll = remaining - tick
            pointerAction = action
            return Reply(status: .inputScrolling, input_pace: session.inputPace.wireValue)
        }
    }

    private func pointerContextMatches(_ action: PointerControlAction, session: ShareSession) -> Bool {
        guard currentSession()?.id == session.id, inputContext(session) == action.context,
              let cursor = CGEvent(source: nil)?.location else { return false }
        let destination = action.path.destination
        return hypot(cursor.x - destination.x, cursor.y - destination.y) <= 1.5
    }

    private func inspectWindow(_ payload: Substring) async -> Reply {
        guard payload.utf8.count <= 2048,
              let request = try? JSONDecoder().decode(WindowInspectionRequest.self, from: Data(payload.utf8)),
              (request.query?.unicodeScalars.count ?? 0) <= 240 else {
            return Reply(status: .error, message: "Invalid inspection request.")
        }
        guard let session = currentSession(), session.id == request.session_id else { return Reply(status: .disconnected) }
        guard AXIsProcessTrusted(), let app = NSWorkspace.shared.frontmostApplication,
              app.processIdentifier > 0, app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
              app.bundleIdentifier != "com.apple.loginwindow" else {
            return Reply(status: .error, message: "Window inspection is unavailable.")
        }
        let pid = app.processIdentifier
        let keyboard = keyboardTakeover.lastActivity, pointer = pointerActivity.lastActivity
        if keyboard != inspectionKeyboardActivity || pointer != inspectionPointerActivity {
            inspectionReferences.removeAll()
            inspectionKeyboardActivity = keyboard
            inspectionPointerActivity = pointer
        }
        let within = request.within_ref.flatMap { inspectionReferences[$0] }
        if request.within_ref != nil && within.map({ $0.expiry > .now }) != true {
            return Reply(status: .error, message: "Stale inspection reference.")
        }
        let display = CGDisplayBounds(session.displayID)
        let result = await inspectionProbe.query(budget: .milliseconds(1000)) {
            WindowInspection.read(process: pid, display: display, request: request, within: within)
        }
        guard currentSession()?.id == session.id else { return Reply(status: .disconnected) }
        guard AXIsProcessTrusted(), keyboardTakeover.lastActivity == keyboard, pointerActivity.lastActivity == pointer,
              NSWorkspace.shared.frontmostApplication?.processIdentifier == pid,
              let result else { return Reply(status: .error, message: "Window inspection is unavailable.") }
        guard !result.stale else { return Reply(status: .error, message: "Stale inspection reference.") }
        inspectionReferences = inspectionReferences.filter { $0.value.expiry > .now }
        let overflow = inspectionReferences.count + result.refs.count - 256
        if overflow > 0 {
            let oldest = inspectionReferences.sorted { $0.value.expiry < $1.value.expiry }.prefix(overflow)
            for entry in oldest { inspectionReferences.removeValue(forKey: entry.key) }
        }
        inspectionReferences.merge(result.refs) { original, _ in original }
        return Reply(status: .inspected, session_id: session.id, nodes: result.nodes, coverage_reason: result.partial)
    }

    private func startCommandLoop() {
        let cancellation = inputCancellation
        let commands = AsyncStream<PanelCommand> { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                while let command = readLine() {
                    if command.hasPrefix("cancel_input ") {
                        let encodedID = command.dropFirst("cancel_input ".count)
                        if let id = UUID(uuidString: String(encodedID)) { cancellation.cancel(id) }
                        continue
                    }
                    if command.hasPrefix("input ") {
                        let input = command.dropFirst("input ".count)
                        let fields = input.split(separator: " ", maxSplits: 1)
                        if fields.count == 2, let id = UUID(uuidString: String(fields[0])) {
                            cancellation.begin(id)
                            continuation.yield(PanelCommand(text: String(fields[1]), inputID: id))
                            continue
                        }
                    }
                    continuation.yield(PanelCommand(text: command, inputID: nil))
                }
                cancellation.close()
                continuation.finish()
                DispatchQueue.main.async {
                    NSApp.terminate(nil)
                }
            }
        }
        Task {
            do {
                for await command in commands {
                    var reply = await response(to: command.text, inputID: command.inputID)
                    if let id = reply.session_id, currentSession()?.id != id {
                        reply = Reply(status: .disconnected)
                    }
                    if !(try await replyWriter.send(reply, for: reply.session_id)) {
                        _ = try await replyWriter.send(Reply(status: .disconnected), for: nil)
                    }
                }
            } catch {
                NSApp.terminate(nil)
            }
        }
    }

    private func response(to command: String, inputID: UUID?) async -> Reply {
        if let inputID {
            guard inputCancellation.allows(inputID) else { return cancelledInput }
            if command.hasPrefix("press_key ") {
                return await pressKey(command.dropFirst("press_key ".count), actionID: inputID)
            }
            if command.hasPrefix("type_text_step ") {
                return await typeTextStep(command.dropFirst("type_text_step ".count), actionID: inputID)
            }
            if command.hasPrefix("move_pointer_step ") {
                return movePointerStep(command.dropFirst("move_pointer_step ".count), actionID: inputID)
            }
            if command.hasPrefix("verify_pointer ") {
                return await pointerStep(command.dropFirst("verify_pointer ".count), actionID: inputID, commit: false)
            }
            if command.hasPrefix("commit_pointer ") {
                return await pointerStep(command.dropFirst("commit_pointer ".count), actionID: inputID, commit: true)
            }
            return Reply(status: .error, message: "Unknown input request.")
        }
        if inspectionRequested && command.hasPrefix("inspect ") {
            return await inspectWindow(command.dropFirst("inspect ".count))
        }
        let statusRequest = PanelStatusRequest(rawValue: command)
        let inputScreenshot = command == "screenshot"
        guard statusRequest != nil || inputScreenshot || command == "description_frame" else {
            return Reply(status: .error, message: "Unknown capture request.")
        }
        guard let session = currentSession() else {
            return Reply(
                status: .disconnected,
                local_descriptions_enabled: statusRequest != nil ? localModelSetup.isEnabled : nil
            )
        }
        if let statusRequest {
            return statusRequest.reply(sessionID: session.id, descriptionsEnabled: localModelSetup.isEnabled,
                                       modelRevision: localModelSetup.modeRevision) { reply in
                if inspectionRequested { reply.inspection_trusted = AXIsProcessTrusted() }
                let keyboardIdle = keyboardTakeover.isIdle
                reply.keyboard_idle = keyboardIdle
                reply.input_idle = pointerActivity.isIdle.map { $0 && keyboardIdle }
                if session.allowsInputControl {
                    reply.control_enabled = inputContext(session) != nil
                    reply.input_pace = session.inputPace.wireValue
                }
            }
        }
        if inputScreenshot { inputObservation = nil }
        let contextBeforeCapture = inputScreenshot ? inputContext(session) : nil
        let focusBeforeCapture = await keyboardFocus(contextBeforeCapture, in: session)
        do {
            var nativeSize = [Int]()
            guard let image = try await captureImage(session, preview: !inputScreenshot, nativeSize: &nativeSize) else {
                return Reply(status: .disconnected)
            }
            let capturedAt = SuspendingClock.now
            let encoding = Task.detached { Self.encodePNG(image) }
            let focusAfterCapture = await keyboardFocus(
                focusBeforeCapture == nil ? nil : contextBeforeCapture, in: session
            )
            let png = await encoding.value
            guard currentSession()?.id == session.id else {
                return Reply(status: .disconnected)
            }
            guard let png else {
                return Reply(status: .error, message: "The screenshot could not be encoded.")
            }
            // Leave headroom for base64 and the complete MCP JSON message.
            guard png.count <= Reply.maxPNGBytes else {
                return Reply(status: .error, message: "This screenshot exceeds the transport size limit. Use a screen description or select a lower display resolution.")
            }
            if let context = contextBeforeCapture, inputContext(session) == context {
                inputObservation = InputObservation(
                    context: context, capturedAt: capturedAt, image: image,
                    keyboardFocus: focusBeforeCapture == focusAfterCapture ? focusAfterCapture : nil
                )
            }
            let localDescriptionsEnabled = localModelSetup.isEnabled
            let identity = localDescriptionsEnabled ? localModelSetup.privateIdentity : nil
            return Reply(
                status: .connected, session_id: session.id, png: png,
                frame_id: inputScreenshot ? inputObservation?.id : nil,
                keyboard_eligible: inputScreenshot ? inputObservation?.keyboardFocus != nil : nil,
                local_descriptions_enabled: localDescriptionsEnabled,
                model_revision: localModelSetup.modeRevision, native_size: nativeSize,
                model_pid: identity?.pid, model_instance: identity?.instance,
                model_port: localDescriptionsEnabled ? localModelSetup.privatePort : nil,
                model_name: localDescriptionsEnabled ? localModelSetup.activeModel : nil
            )
        } catch CaptureLimit.tooLarge {
            return Reply(status: .error, message: "This display exceeds the full-resolution capture limit. Use a screen description or select a lower display resolution.")
        } catch {
            guard currentSession()?.id == session.id else {
                return Reply(status: .disconnected)
            }
            stopSharing("Screen capture failed. Start sharing again to retry.")
            return Reply(status: .error, message: "Screen capture failed. Start sharing again to retry.")
        }
    }

    private enum CaptureLimit: Error { case tooLarge }

    private func captureImage(_ session: ShareSession) async throws -> CGImage? {
        var size = [Int]()
        return try await captureImage(session, preview: false, nativeSize: &size)
    }

    private func captureImage(_ session: ShareSession, preview: Bool, nativeSize: inout [Int]) async throws -> CGImage? {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        guard currentSession()?.id == session.id else { return nil }
        guard let display = content.displays.first(where: { $0.displayID == session.displayID }) else {
            stopSharing("The shared display is unavailable.")
            return nil
        }
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let configuration = SCStreamConfiguration()
        let bounds = filter.contentRect
        let scale = CGFloat(filter.pointPixelScale)
        let width = Int((bounds.width * scale).rounded()), height = Int((bounds.height * scale).rounded())
        guard width > 0, height > 0 else { throw CaptureLimit.tooLarge }
        nativeSize = [width, height]
        if !preview && width > 32 * 1024 * 1024 / height { throw CaptureLimit.tooLarge }
        let factor = preview ? min(1.0, 960.0 / Double(max(width, height))) : 1.0
        configuration.width = max(1, Int((Double(width) * factor).rounded()))
        configuration.height = max(1, Int((Double(height) * factor).rounded()))
        configuration.showsCursor = false
        let image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: configuration)
        return currentSession()?.id == session.id ? image : nil
    }

    private nonisolated static func encodePNG(_ image: CGImage) -> Data? {
        let data = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(
            data as CFMutableData, UTType.png.identifier as CFString, 1, nil
        ) else { return nil }
        CGImageDestinationAddImage(destination, image, nil)
        return CGImageDestinationFinalize(destination) ? data as Data : nil
    }
}

@main
struct DesktopMCPShare {
    @MainActor
    static func main() {
        guard #available(macOS 14.0, *) else { return }
        if CommandLine.arguments.count == 3 {
            let mode = CommandLine.arguments[1]
            if mode == "--private-model-worker" || mode == "--private-model-download-worker" {
                exit(LocalModelSetup.supervise(
                    executable: CommandLine.arguments[2], ownsStoreLease: mode == "--private-model-download-worker"
                ))
            }
        }
        let app = NSApplication.shared
        let panel = SharePanel()
        app.delegate = panel
        _ = app.setActivationPolicy(.regular)
        withExtendedLifetime(panel) { app.run() }
    }
}
