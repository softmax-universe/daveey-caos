import Foundation
import IOKit
import IOKit.usb

/// Watches Apple USB device attach and detach events via IOKit so the runner
/// can immediately re-run iPhone preflight checks when an iPhone is plugged in
/// or unplugged instead of waiting for the background retry interval.
final class USBDeviceWatcher {
    private static let appleVendorID: Int = 0x05AC

    private let queue = DispatchQueue(label: "com.softmax.caos.runner.usb-watcher", qos: .utility)
    private let onChange: @Sendable () -> Void
    private var notifyPort: IONotificationPortRef?
    private var matchedIterator: io_iterator_t = 0
    private var terminatedIterator: io_iterator_t = 0

    init(onChange: @escaping @Sendable () -> Void) {
        self.onChange = onChange
    }

    deinit {
        stop()
    }

    func start() {
        queue.async { [self] in
            guard notifyPort == nil else { return }
            guard let port = IONotificationPortCreate(kIOMainPortDefault) else { return }
            IONotificationPortSetDispatchQueue(port, queue)
            notifyPort = port

            // Hold an unretained pointer valid until `stop()` tears down the port.
            let refCon = Unmanaged.passUnretained(self).toOpaque()

            let callback: IOServiceMatchingCallback = { refCon, iterator in
                var sawAny = false
                while case let service = IOIteratorNext(iterator), service != 0 {
                    sawAny = true
                    IOObjectRelease(service)
                }
                guard sawAny, let refCon else { return }
                let watcher = Unmanaged<USBDeviceWatcher>.fromOpaque(refCon).takeUnretainedValue()
                watcher.onChange()
            }

            if let matchDict = makeAppleUSBMatchingDictionary() {
                let kr = IOServiceAddMatchingNotification(
                    port,
                    kIOMatchedNotification,
                    matchDict,
                    callback,
                    refCon,
                    &matchedIterator
                )
                if kr == KERN_SUCCESS {
                    // Drain already-attached devices to arm the notification.
                    drain(matchedIterator)
                }
            }

            if let termDict = makeAppleUSBMatchingDictionary() {
                let kr = IOServiceAddMatchingNotification(
                    port,
                    kIOTerminatedNotification,
                    termDict,
                    callback,
                    refCon,
                    &terminatedIterator
                )
                if kr == KERN_SUCCESS {
                    drain(terminatedIterator)
                }
            }
        }
    }

    func stop() {
        queue.sync {
            if matchedIterator != 0 {
                IOObjectRelease(matchedIterator)
                matchedIterator = 0
            }
            if terminatedIterator != 0 {
                IOObjectRelease(terminatedIterator)
                terminatedIterator = 0
            }
            if let port = notifyPort {
                IONotificationPortDestroy(port)
                notifyPort = nil
            }
        }
    }

    private func makeAppleUSBMatchingDictionary() -> CFMutableDictionary? {
        guard let dict = IOServiceMatching("IOUSBHostDevice") as NSMutableDictionary? else {
            return nil
        }
        dict[kUSBVendorID] = Self.appleVendorID
        return dict as CFMutableDictionary
    }

    private func drain(_ iterator: io_iterator_t) {
        while case let service = IOIteratorNext(iterator), service != 0 {
            IOObjectRelease(service)
        }
    }
}
