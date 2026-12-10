import AppKit

// Interactive fixture for the view-only inspection checks in docs/macos.md.
@main
struct InspectionForm {
    @MainActor
    static func main() {
        let app = NSApplication.shared
        _ = app.setActivationPolicy(.regular)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 400, height: 190),
                              styleMask: [.titled, .closable], backing: .buffered, defer: false)
        window.title = "Inspection fixture"
        let check = NSButton(checkboxWithTitle: "Share updates", target: nil, action: nil)
        check.allowsMixedState = true
        let field = NSTextField(string: "PRIVATE-EDITABLE-2568")
        field.setAccessibilityLabel("Contact email")
        let secret = NSSecureTextField()
        secret.setAccessibilityLabel("PRIVATE-CONTROL-9652")
        secret.stringValue = "PRIVATE-PASSWORD-8753"
        let stack = NSStackView(views: [check, field, secret])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 12
        if let content = window.contentView {
            stack.translatesAutoresizingMaskIntoConstraints = false
            content.addSubview(stack)
            NSLayoutConstraint.activate([stack.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 16),
                                         stack.topAnchor.constraint(equalTo: content.topAnchor, constant: 16),
                                         field.widthAnchor.constraint(equalToConstant: 300),
                                         secret.widthAnchor.constraint(equalToConstant: 300)])
        }
        window.center()
        window.makeKeyAndOrderFront(nil)
        app.activate()
        withExtendedLifetime(window) { app.run() }
    }
}
