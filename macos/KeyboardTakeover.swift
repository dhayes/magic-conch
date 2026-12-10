import CoreGraphics
import Foundation
import IOKit.hid

// HID reports observe device input before Quartz event injection. The watcher
// keeps only the currently held keys and the time of the last change.
// https://developer.apple.com/documentation/iokit/iohidmanager_h
struct KeyboardTakeoverPolicy {
    enum Event {
        case stopShortcut, keyboardError
    }

    struct Key: Hashable {
        let device: UInt64
        let usage: UInt32

        var isControl: Bool { usage == 0xE0 || usage == 0xE4 }
    }

    let devices: Set<UInt64>
    let startedAt: UInt64
    private var held: Set<Key>
    private(set) var lastActivity: SuspendingClock.Instant

    init(devices: Set<UInt64>, startedAt: UInt64, now: SuspendingClock.Instant, held: Set<Key> = []) {
        self.devices = devices
        self.startedAt = startedAt
        self.held = held
        lastActivity = now
    }

    mutating func receive(
        device: UInt64, usagePage: UInt32, usage: UInt32, value: Int,
        timestamp: UInt64, now: SuspendingClock.Instant
    ) -> Event? {
        guard timestamp > startedAt, devices.contains(device), usagePage == 0x07,
              (1...0xE7).contains(usage) else { return nil }
        // A rollover or other HID keyboard error means input may have been lost.
        if usage <= 3 { return value != 0 ? .keyboardError : nil }

        lastActivity = now
        let key = Key(device: device, usage: usage)
        if value == 0 {
            held.remove(key)
            return nil
        }
        let isNewPress = held.insert(key).inserted
        if isNewPress && usage == 0x29 && held.contains(where: \.isControl) {
            return .stopShortcut
        }
        return nil
    }

    func isIdle(at now: SuspendingClock.Instant) -> Bool {
        held.isEmpty && lastActivity.duration(to: now) >= inputHandoffDelay
    }

    func coverageChanged(_ current: Set<UInt64>) -> Bool {
        devices.isEmpty || current != devices
    }
}

@available(macOS 14.0, *)
@MainActor
final class KeyboardTakeoverRegistration {
    let manager: IOHIDManager
    weak var watcher: KeyboardTakeover?

    init(manager: IOHIDManager, watcher: KeyboardTakeover) {
        self.manager = manager
        self.watcher = watcher
    }

    func retire() {
        // Revoke callbacks immediately, including any queued for this old grant.
        watcher = nil
        // IOHID still uses the device's values after invoking our callback.
        // Keep both the manager and its callback context alive until it returns.
        DispatchQueue.main.async { [self] in
            IOHIDManagerRegisterInputValueCallback(manager, nil, nil)
            IOHIDManagerRegisterDeviceMatchingCallback(manager, nil, nil)
            IOHIDManagerRegisterDeviceRemovalCallback(manager, nil, nil)
            IOHIDManagerUnscheduleFromRunLoop(manager, CFRunLoopGetMain(), CFRunLoopMode.commonModes.rawValue)
            IOHIDManagerClose(manager, IOOptionBits(kIOHIDOptionsTypeNone))
        }
    }
}

@available(macOS 14.0, *)
@MainActor
final class KeyboardTakeover {
    private var registration: KeyboardTakeoverRegistration?
    private var policy: KeyboardTakeoverPolicy?
    private var timer: Timer?
    private var onStop: ((String) -> Void)?

    var isIdle: Bool {
        policy?.isIdle(at: SuspendingClock.now) ?? false
    }

    var lastActivity: SuspendingClock.Instant? { policy?.lastActivity }

    var isReady: Bool {
        guard let manager = registration?.manager, let policy,
              CGPreflightListenEventAccess(),
              let devices = Self.devicesByID(manager) else { return false }
        return !policy.coverageChanged(Set(devices.keys))
    }

    // Called only from the user's Start Sharing action.
    func start(onStop: @escaping (String) -> Void) -> String? {
        stop()
        guard CGPreflightListenEventAccess() || CGRequestListenEventAccess() else {
            return "Allow Input Monitoring in Privacy & Security for keyboard takeover, then start sharing again. Restart the MCP client if macOS asks."
        }
        let manager = IOHIDManagerCreate(kCFAllocatorDefault, IOOptionBits(kIOHIDOptionsTypeNone))
        IOHIDManagerSetDeviceMatchingMultiple(manager, [
            [kIOHIDDeviceUsagePageKey: 0x01, kIOHIDDeviceUsageKey: 0x06],
            [kIOHIDDeviceUsagePageKey: 0x01, kIOHIDDeviceUsageKey: 0x07],
        ] as CFArray)
        IOHIDManagerSetInputValueMatching(manager, [kIOHIDElementUsagePageKey: 0x07] as CFDictionary)
        let registration = KeyboardTakeoverRegistration(manager: manager, watcher: self)
        let context = Unmanaged.passUnretained(registration).toOpaque()
        IOHIDManagerRegisterInputValueCallback(manager, { context, result, _, value in
            guard let context else { return }
            MainActor.assumeIsolated {
                let registration = Unmanaged<KeyboardTakeoverRegistration>.fromOpaque(context).takeUnretainedValue()
                registration.watcher?.received(value, result: result)
            }
        }, context)
        IOHIDManagerRegisterDeviceMatchingCallback(manager, { context, result, _, _ in
            guard let context else { return }
            MainActor.assumeIsolated {
                let registration = Unmanaged<KeyboardTakeoverRegistration>.fromOpaque(context).takeUnretainedValue()
                registration.watcher?.checkCoverage(result: result)
            }
        }, context)
        IOHIDManagerRegisterDeviceRemovalCallback(manager, { context, _, _, _ in
            guard let context else { return }
            MainActor.assumeIsolated {
                let registration = Unmanaged<KeyboardTakeoverRegistration>.fromOpaque(context).takeUnretainedValue()
                registration.watcher?.revoke("A keyboard disconnected. Start sharing again.")
            }
        }, context)
        self.registration = registration
        self.onStop = onStop
        IOHIDManagerScheduleWithRunLoop(manager, CFRunLoopGetMain(), CFRunLoopMode.commonModes.rawValue)
        // Zero options opens non-exclusively: normal input delivery continues.
        guard IOHIDManagerOpen(manager, IOOptionBits(kIOHIDOptionsTypeNone)) == kIOReturnSuccess,
              let devices = Self.devicesByID(manager), !devices.isEmpty else {
            stop()
            return "Keyboard takeover is unavailable. Check Input Monitoring permission and connect a keyboard before sharing."
        }
        let startedAt = mach_absolute_time()
        let held = Self.heldControls(devices)
        policy = KeyboardTakeoverPolicy(
            devices: Set(devices.keys), startedAt: startedAt, now: SuspendingClock.now, held: held
        )
        let timer = Timer(timeInterval: 0.25, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { self?.checkCoverage() }
        }
        self.timer = timer
        RunLoop.main.add(timer, forMode: .common)
        return nil
    }

    func stop() {
        onStop = nil
        policy = nil
        timer?.invalidate()
        timer = nil
        registration?.retire()
        registration = nil
    }

    private func received(_ value: IOHIDValue, result: IOReturn) {
        guard policy != nil else { return }
        guard result == kIOReturnSuccess else {
            revoke("Keyboard monitoring failed. Start sharing again.")
            return
        }
        let element = IOHIDValueGetElement(value)
        let device = IOHIDElementGetDevice(element)
        guard let identifier = Self.deviceID(device) else {
            revoke("Keyboard monitoring could not identify a device. Start sharing again.")
            return
        }
        switch policy?.receive(
            device: identifier,
            usagePage: IOHIDElementGetUsagePage(element),
            usage: IOHIDElementGetUsage(element),
            value: IOHIDValueGetIntegerValue(value),
            timestamp: IOHIDValueGetTimeStamp(value),
            now: SuspendingClock.now
        ) {
        case .stopShortcut:
            revoke("Ctrl+Escape stopped sharing. Start sharing again to resume.")
        case .keyboardError:
            revoke("Keyboard monitoring lost input. Start sharing again.")
        case nil:
            break
        }
    }

    private func checkCoverage(result: IOReturn = kIOReturnSuccess) {
        guard policy != nil else { return }
        if result != kIOReturnSuccess || !isReady {
            revoke("Keyboard monitoring permission or devices changed. Start sharing again.")
        }
    }

    private func revoke(_ message: String) {
        let callback = onStop
        stop()
        callback?(message)
    }

    private static func devicesByID(_ manager: IOHIDManager) -> [UInt64: IOHIDDevice]? {
        guard let devices = IOHIDManagerCopyDevices(manager) as? Set<IOHIDDevice> else { return nil }
        var byID = [UInt64: IOHIDDevice]()
        for device in devices {
            guard let identifier = deviceID(device) else { return nil }
            byID[identifier] = device
        }
        return byID
    }

    private static func heldControls(_ devices: [UInt64: IOHIDDevice]) -> Set<KeyboardTakeoverPolicy.Key> {
        // Read the current input values because a Control key may already be down
        // before this watcher starts receiving reports.
        var held = Set<KeyboardTakeoverPolicy.Key>()
        let value = UnsafeMutablePointer<Unmanaged<IOHIDValue>>.allocate(capacity: 1)
        defer { value.deallocate() }
        for (identifier, device) in devices {
            for usage: UInt32 in [0xE0, 0xE4] {
                let matching = [kIOHIDElementUsagePageKey: 0x07, kIOHIDElementUsageKey: usage] as CFDictionary
                guard let elements = IOHIDDeviceCopyMatchingElements(
                    device, matching, IOOptionBits(kIOHIDOptionsTypeNone)
                ) as? [IOHIDElement] else { continue }
                for element in elements {
                    if IOHIDDeviceGetValue(device, element, value) == kIOReturnSuccess,
                       IOHIDValueGetIntegerValue(value.pointee.takeUnretainedValue()) != 0 {
                        held.insert(.init(device: identifier, usage: usage))
                    }
                }
            }
        }
        return held
    }

    private static func deviceID(_ device: IOHIDDevice) -> UInt64? {
        var identifier: UInt64 = 0
        guard IORegistryEntryGetRegistryEntryID(IOHIDDeviceGetService(device), &identifier) == kIOReturnSuccess else {
            return nil
        }
        return identifier
    }
}
