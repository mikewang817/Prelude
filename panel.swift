import AppKit
import Carbon
import Darwin
import Foundation

// MARK: - Persistent Unix Socket Client to `prelude server`

final class PreludeClient {
    let socketPath: String
    let preludeBin: String
    private var fd: Int32 = -1
    private var readBuf = Data()
    private let lock = NSLock()

    init(socketPath: String, preludeBin: String) {
        self.socketPath = socketPath
        self.preludeBin = preludeBin
    }

    private func disconnectLocked() {
        if fd >= 0 {
            Darwin.close(fd)
            fd = -1
        }
        readBuf.removeAll(keepingCapacity: true)
    }

    private func connectOnceLocked() -> Bool {
        if fd >= 0 { return true }
        let sock = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard sock >= 0 else { return false }

        var tv = timeval(tv_sec: 2, tv_usec: 0)
        setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(sock, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        var nosig: Int32 = 1
        setsockopt(sock, SOL_SOCKET, SO_NOSIGPIPE, &nosig, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let bytes = socketPath.utf8CString
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        guard bytes.count <= maxLen else {
            Darwin.close(sock)
            return false
        }
        withUnsafeMutablePointer(to: &addr.sun_path) { ptr in
            ptr.withMemoryRebound(to: CChar.self, capacity: maxLen) { dst in
                for i in 0..<bytes.count { dst[i] = bytes[i] }
            }
        }
        let len = socklen_t(MemoryLayout<sockaddr_un>.size)
        let rc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sa in
                Darwin.connect(sock, sa, len)
            }
        }
        if rc == 0 {
            fd = sock
            return true
        }
        Darwin.close(sock)
        return false
    }

    private func spawnServer() {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: preludeBin)
        proc.arguments = ["server", "run"]
        proc.standardInput = FileHandle.nullDevice
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice
        try? proc.run()
    }

    private func ensureConnectedLocked() -> Bool {
        if connectOnceLocked() { return true }
        spawnServer()
        for _ in 0..<40 {
            usleep(25_000)
            if connectOnceLocked() { return true }
        }
        return false
    }

    func rpc(_ payload: [String: Any]) -> [String: Any]? {
        lock.lock()
        defer { lock.unlock() }
        for attempt in 0..<2 {
            guard ensureConnectedLocked() else { return nil }
            guard var data = try? JSONSerialization.data(withJSONObject: payload, options: []) else {
                return nil
            }
            data.append(0x0A)
            let sent = data.withUnsafeBytes { raw -> Bool in
                guard let base = raw.baseAddress else { return false }
                var total = 0
                while total < raw.count {
                    let n = Darwin.write(fd, base.advanced(by: total), raw.count - total)
                    if n <= 0 { return false }
                    total += n
                }
                return true
            }
            if !sent {
                disconnectLocked()
                if attempt == 0 { continue }
                return nil
            }
            if let line = readLineLocked(),
               let obj = try? JSONSerialization.jsonObject(with: line, options: []) as? [String: Any] {
                return obj
            }
            disconnectLocked()
        }
        return nil
    }

    private func readLineLocked() -> Data? {
        var chunk = [UInt8](repeating: 0, count: 8192)
        while true {
            if let nl = readBuf.firstIndex(of: 0x0A) {
                let line = readBuf.subdata(in: 0..<nl)
                readBuf.removeSubrange(0...nl)
                return line
            }
            let n = Darwin.read(fd, &chunk, chunk.count)
            if n <= 0 { return nil }
            readBuf.append(chunk, count: n)
        }
    }
}

// MARK: - Models

struct RowModel {
    let title: String
    let kind: String
    let badge: String
    let color: String
    let detail: String
    let primaryLabel: String
    let canReveal: Bool
    let canTerminal: Bool
    let terminalLabel: String
    let canCopyPath: Bool
    let completeQuery: String?
    let settingGroup: String?
    let settingValue: String?
    let settingLeft: String?
    let settingRight: String?
    let imagePath: String?
    let rawItem: [String: Any]

    init?(dict: [String: Any]) {
        guard let title = dict["title"] as? String,
              let rawItem = dict["item"] as? [String: Any] else { return nil }
        self.title = title
        self.kind = dict["kind"] as? String ?? ""
        self.badge = dict["badge"] as? String ?? ""
        self.color = dict["color"] as? String ?? "gray"
        self.detail = dict["detail"] as? String ?? ""
        self.primaryLabel = dict["primary_label"] as? String ?? "Select"
        self.canReveal = dict["can_reveal"] as? Bool ?? false
        self.canTerminal = dict["can_terminal"] as? Bool ?? false
        self.terminalLabel = dict["terminal_label"] as? String ?? "Terminal"
        self.canCopyPath = dict["can_copy_path"] as? Bool ?? false
        self.completeQuery = dict["complete_query"] as? String
        self.settingGroup = dict["setting_group"] as? String
        self.settingValue = dict["setting_value"] as? String
        self.settingLeft = dict["setting_left"] as? String
        self.settingRight = dict["setting_right"] as? String
        self.imagePath = dict["image_path"] as? String
        self.rawItem = rawItem
    }
}

struct ActionModel {
    let id: String
    let label: String
    let sub: String
    let destructive: Bool
}

// MARK: - Hotkey Parser (Carbon RegisterEventHotKey — ZERO Accessibility needed!)

struct ParsedHotkey {
    let keyCode: UInt32
    let modifiers: UInt32
    let raw: String
}

func parseCarbonHotkey(_ spec: String) -> ParsedHotkey {
    let parts = spec.lowercased().split(separator: "+").map { String($0).trimmingCharacters(in: .whitespaces) }
    var mods: UInt32 = 0
    var key = "space"
    for p in parts {
        switch p {
        case "cmd", "command", "super", "meta": mods |= UInt32(cmdKey)
        case "shift": mods |= UInt32(shiftKey)
        case "opt", "option", "alt": mods |= UInt32(optionKey)
        case "ctrl", "control": mods |= UInt32(controlKey)
        default: key = p
        }
    }
    let keyCodeMap: [String: UInt32] = [
        "space": UInt32(kVK_Space), "return": UInt32(kVK_Return), "enter": UInt32(kVK_Return),
        "tab": UInt32(kVK_Tab), "escape": UInt32(kVK_Escape), "esc": UInt32(kVK_Escape),
        "a": UInt32(kVK_ANSI_A), "b": UInt32(kVK_ANSI_B), "c": UInt32(kVK_ANSI_C), "d": UInt32(kVK_ANSI_D),
        "e": UInt32(kVK_ANSI_E), "f": UInt32(kVK_ANSI_F), "g": UInt32(kVK_ANSI_G), "h": UInt32(kVK_ANSI_H),
        "i": UInt32(kVK_ANSI_I), "j": UInt32(kVK_ANSI_J), "k": UInt32(kVK_ANSI_K), "l": UInt32(kVK_ANSI_L),
        "m": UInt32(kVK_ANSI_M), "n": UInt32(kVK_ANSI_N), "o": UInt32(kVK_ANSI_O), "p": UInt32(kVK_ANSI_P),
        "q": UInt32(kVK_ANSI_Q), "r": UInt32(kVK_ANSI_R), "s": UInt32(kVK_ANSI_S), "t": UInt32(kVK_ANSI_T),
        "u": UInt32(kVK_ANSI_U), "v": UInt32(kVK_ANSI_V), "w": UInt32(kVK_ANSI_W), "x": UInt32(kVK_ANSI_X),
        "y": UInt32(kVK_ANSI_Y), "z": UInt32(kVK_ANSI_Z),
        "0": UInt32(kVK_ANSI_0), "1": UInt32(kVK_ANSI_1), "2": UInt32(kVK_ANSI_2), "3": UInt32(kVK_ANSI_3),
        "4": UInt32(kVK_ANSI_4), "5": UInt32(kVK_ANSI_5), "6": UInt32(kVK_ANSI_6), "7": UInt32(kVK_ANSI_7),
        "8": UInt32(kVK_ANSI_8), "9": UInt32(kVK_ANSI_9),
        "slash": UInt32(kVK_ANSI_Slash), "/": UInt32(kVK_ANSI_Slash),
        "semicolon": UInt32(kVK_ANSI_Semicolon), ";": UInt32(kVK_ANSI_Semicolon),
        "comma": UInt32(kVK_ANSI_Comma), "period": UInt32(kVK_ANSI_Period),
        "grave": UInt32(kVK_ANSI_Grave), "minus": UInt32(kVK_ANSI_Minus), "equal": UInt32(kVK_ANSI_Equal),
    ]
    let code = keyCodeMap[key] ?? UInt32(kVK_Space)
    if mods == 0 { mods = UInt32(cmdKey | shiftKey) }
    return ParsedHotkey(keyCode: code, modifiers: mods, raw: spec)
}

func badgeNSColor(_ name: String) -> NSColor {
    switch name {
    case "magenta": return NSColor.systemPurple
    case "cyan": return NSColor.systemTeal
    case "yellow": return NSColor.systemOrange
    case "green": return NSColor.systemGreen
    case "blue": return NSColor.systemBlue
    case "red": return NSColor.systemRed
    default: return NSColor.secondaryLabelColor
    }
}

// MARK: - Custom Key-Capturing Panel & Search Field

final class LauncherPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
}

final class RowCellView: NSTableCellView {
    let badgePill = NSTextField(labelWithString: "")
    let titleLabel = NSTextField(labelWithString: "")
    let detailLabel = NSTextField(labelWithString: "")
    let shortcutLabel = NSTextField(labelWithString: "")

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        badgePill.font = NSFont.monospacedSystemFont(ofSize: 10.5, weight: .semibold)
        badgePill.alignment = .center
        badgePill.wantsLayer = true
        badgePill.layer?.cornerRadius = 4
        badgePill.layer?.masksToBounds = true
        badgePill.translatesAutoresizingMaskIntoConstraints = false

        titleLabel.font = NSFont.systemFont(ofSize: 13.5, weight: .medium)
        titleLabel.lineBreakMode = .byTruncatingTail
        titleLabel.maximumNumberOfLines = 1
        titleLabel.translatesAutoresizingMaskIntoConstraints = false

        detailLabel.font = NSFont.systemFont(ofSize: 12, weight: .regular)
        detailLabel.textColor = .secondaryLabelColor
        detailLabel.lineBreakMode = .byTruncatingMiddle
        detailLabel.maximumNumberOfLines = 1
        detailLabel.translatesAutoresizingMaskIntoConstraints = false

        shortcutLabel.font = NSFont.monospacedSystemFont(ofSize: 10.5, weight: .regular)
        shortcutLabel.textColor = .tertiaryLabelColor
        shortcutLabel.alignment = .right
        shortcutLabel.translatesAutoresizingMaskIntoConstraints = false

        addSubview(badgePill)
        addSubview(titleLabel)
        addSubview(detailLabel)
        addSubview(shortcutLabel)

        badgePill.setContentHuggingPriority(.required, for: .horizontal)
        shortcutLabel.setContentHuggingPriority(.required, for: .horizontal)
        titleLabel.setContentCompressionResistancePriority(.defaultHigh, for: .horizontal)
        detailLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        NSLayoutConstraint.activate([
            badgePill.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 10),
            badgePill.centerYAnchor.constraint(equalTo: centerYAnchor),
            badgePill.widthAnchor.constraint(equalToConstant: 66),
            badgePill.heightAnchor.constraint(equalToConstant: 20),

            titleLabel.leadingAnchor.constraint(equalTo: badgePill.trailingAnchor, constant: 10),
            titleLabel.centerYAnchor.constraint(equalTo: centerYAnchor),
            titleLabel.widthAnchor.constraint(lessThanOrEqualToConstant: 260),

            detailLabel.leadingAnchor.constraint(equalTo: titleLabel.trailingAnchor, constant: 10),
            detailLabel.centerYAnchor.constraint(equalTo: centerYAnchor),
            detailLabel.trailingAnchor.constraint(lessThanOrEqualTo: shortcutLabel.leadingAnchor, constant: -8),

            shortcutLabel.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -10),
            shortcutLabel.centerYAnchor.constraint(equalTo: centerYAnchor),
            shortcutLabel.widthAnchor.constraint(equalToConstant: 28),
        ])
    }

    required init?(coder: NSCoder) { fatalError() }

    func configure(row: RowModel, index: Int) {
        let color = badgeNSColor(row.color)
        badgePill.stringValue = row.badge.isEmpty ? row.kind : row.badge
        badgePill.textColor = color
        badgePill.layer?.backgroundColor = color.withAlphaComponent(0.14).cgColor

        if let group = row.settingGroup, let val = row.settingValue {
            badgePill.stringValue = group
            titleLabel.stringValue = row.title
            detailLabel.stringValue = "\(val)   ·   \(row.detail)"
        } else {
            titleLabel.stringValue = row.title
            detailLabel.stringValue = row.detail
        }
        shortcutLabel.stringValue = index < 9 ? "⌘\(index + 1)" : ""
    }

    func configureAction(_ act: ActionModel) {
        let color: NSColor = act.destructive ? .systemRed : .systemBlue
        badgePill.stringValue = act.destructive ? "danger" : "action"
        badgePill.textColor = color
        badgePill.layer?.backgroundColor = color.withAlphaComponent(0.14).cgColor
        titleLabel.stringValue = act.label
        detailLabel.stringValue = act.sub
        shortcutLabel.stringValue = ""
    }
}

// MARK: - Main Controller

final class PreludePanelController: NSObject, NSApplicationDelegate, NSWindowDelegate, NSTextFieldDelegate, NSTableViewDataSource, NSTableViewDelegate {
    let client: PreludeClient
    let hotkey: ParsedHotkey
    let statusLogPath: String

    var panel: LauncherPanel!
    var searchField: NSTextField!
    var latencyLabel: NSTextField!
    var hintLabel: NSTextField!
    var tableView: NSTableView!
    var scrollView: NSScrollView!
    var previewContainer: NSView!
    var previewImageView: NSImageView!
    var previewScroll: NSScrollView!
    var previewTextView: NSTextView!
    var footerLabel: NSTextField!
    var previewWidthConstraint: NSLayoutConstraint!

    var rows: [RowModel] = []
    var actions: [ActionModel] = []
    var actionTarget: RowModel?
    var inActionsMode = false
    var savedQueryBeforeActions = ""
    var savedSelectionBeforeActions = 0
    var previewOpen = false
    var isClipboardScope = false
    var isSettingsScope = false
    var previousApp: NSRunningApplication?

    let queryQueue = DispatchQueue(label: "prelude.panel.query", qos: .userInteractive)
    var querySeq: UInt64 = 0
    var hotKeyRef: EventHotKeyRef?
    var eventHandlerRef: EventHandlerRef?
    var localKeyMonitor: Any?

    init(socketPath: String, preludeBin: String, hotkeySpec: String, statusLogPath: String) {
        self.client = PreludeClient(socketPath: socketPath, preludeBin: preludeBin)
        self.hotkey = parseCarbonHotkey(hotkeySpec)
        self.statusLogPath = statusLogPath
        super.init()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.accessory)
        buildPanel()
        installKeyboardMonitor()
        registerGlobalHotKey()
        installSigUsr1Handler()
        // Pre-warm the server connection in the background so the first hotkey is instant.
        queryQueue.async { [weak self] in
            _ = self?.client.rpc(["op": "ping"])
        }
    }

    private func writeStatus(_ line: String) {
        let dir = (statusLogPath as NSString).deletingLastPathComponent
        try? FileManager.default.createDirectory(atPath: dir, withIntermediateDirectories: true)
        try? (line + "\n").write(toFile: statusLogPath, atomically: true, encoding: .utf8)
    }

    private func registerGlobalHotKey() {
        var eventType = EventTypeSpec(
            eventClass: OSType(kEventClassKeyboard),
            eventKind: UInt32(kEventHotKeyPressed)
        )
        let selfPtr = Unmanaged.passUnretained(self).toOpaque()
        InstallEventHandler(
            GetApplicationEventTarget(),
            { _, _, userData -> OSStatus in
                guard let userData = userData else { return noErr }
                let ctrl = Unmanaged<PreludePanelController>.fromOpaque(userData).takeUnretainedValue()
                DispatchQueue.main.async { ctrl.togglePanel() }
                return noErr
            },
            1,
            &eventType,
            selfPtr,
            &eventHandlerRef
        )
        let hotKeyID = EventHotKeyID(signature: OSType(0x50524C44), id: 1) // 'PRLD'
        let status = RegisterEventHotKey(
            hotkey.keyCode,
            hotkey.modifiers,
            hotKeyID,
            GetApplicationEventTarget(),
            0,
            &hotKeyRef
        )
        if status == noErr {
            writeStatus("ready \(hotkey.raw)")
        } else {
            writeStatus("conflict \(hotkey.raw) status=\(status)")
        }
    }

    private func installSigUsr1Handler() {
        signal(SIGUSR1, SIG_IGN)
        let src = DispatchSource.makeSignalSource(signal: SIGUSR1, queue: .main)
        src.setEventHandler { [weak self] in self?.showPanel() }
        src.resume()
        // Retain forever for process lifetime.
        objc_setAssociatedObject(self, "sigusr1", src, .OBJC_ASSOCIATION_RETAIN)
    }

    private func buildPanel() {
        let width: CGFloat = 780
        let height: CGFloat = 490
        panel = LauncherPanel(
            contentRect: NSRect(x: 0, y: 0, width: width, height: height),
            styleMask: [.borderless, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        panel.level = .floating
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = true
        panel.hidesOnDeactivate = false
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .transient]
        panel.isMovableByWindowBackground = true
        panel.delegate = self

        let visual = NSVisualEffectView(frame: NSRect(x: 0, y: 0, width: width, height: height))
        visual.material = .hudWindow
        visual.blendingMode = .behindWindow
        visual.state = .active
        visual.wantsLayer = true
        visual.layer?.cornerRadius = 14
        visual.layer?.masksToBounds = true
        visual.layer?.borderWidth = 1
        visual.layer?.borderColor = NSColor.separatorColor.withAlphaComponent(0.35).cgColor
        panel.contentView = visual

        // Top search bar
        let icon = NSTextField(labelWithString: "⌕")
        icon.font = NSFont.systemFont(ofSize: 22, weight: .light)
        icon.textColor = .secondaryLabelColor
        icon.translatesAutoresizingMaskIntoConstraints = false

        searchField = NSTextField()
        searchField.placeholderString = "Search skills, sessions, apps, files, calc, : for scopes…"
        searchField.font = NSFont.systemFont(ofSize: 18, weight: .regular)
        searchField.isBordered = false
        searchField.isBezeled = false
        searchField.drawsBackground = false
        searchField.focusRingType = .none
        searchField.delegate = self
        searchField.translatesAutoresizingMaskIntoConstraints = false

        latencyLabel = NSTextField(labelWithString: "")
        latencyLabel.font = NSFont.monospacedSystemFont(ofSize: 10.5, weight: .regular)
        latencyLabel.textColor = .tertiaryLabelColor
        latencyLabel.alignment = .right
        latencyLabel.translatesAutoresizingMaskIntoConstraints = false

        let topDivider = NSBox()
        topDivider.boxType = .separator
        topDivider.translatesAutoresizingMaskIntoConstraints = false

        hintLabel = NSTextField(labelWithString: "")
        hintLabel.font = NSFont.systemFont(ofSize: 11.5, weight: .regular)
        hintLabel.textColor = .secondaryLabelColor
        hintLabel.lineBreakMode = .byTruncatingTail
        hintLabel.translatesAutoresizingMaskIntoConstraints = false

        // List Table
        tableView = NSTableView()
        tableView.headerView = nil
        tableView.backgroundColor = .clear
        tableView.rowHeight = 36
        tableView.intercellSpacing = NSSize(width: 0, height: 2)
        tableView.selectionHighlightStyle = .regular
        tableView.allowsEmptySelection = false
        tableView.dataSource = self
        tableView.delegate = self
        tableView.target = self
        tableView.doubleAction = #selector(onDoubleClick)
        let col = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("main"))
        col.resizingMask = .autoresizingMask
        tableView.addTableColumn(col)

        scrollView = NSScrollView()
        scrollView.documentView = tableView
        scrollView.drawsBackground = false
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.translatesAutoresizingMaskIntoConstraints = false

        // Right Preview Pane (Retina NSImageView + plain text view)
        previewContainer = NSView()
        previewContainer.wantsLayer = true
        previewContainer.layer?.backgroundColor = NSColor.windowBackgroundColor.withAlphaComponent(0.25).cgColor
        previewContainer.translatesAutoresizingMaskIntoConstraints = false

        let previewSep = NSBox()
        previewSep.boxType = .separator
        previewSep.translatesAutoresizingMaskIntoConstraints = false

        previewImageView = NSImageView()
        previewImageView.imageScaling = .scaleProportionallyDown
        previewImageView.isHidden = true
        previewImageView.translatesAutoresizingMaskIntoConstraints = false

        previewTextView = NSTextView()
        previewTextView.isEditable = false
        previewTextView.isSelectable = true
        previewTextView.drawsBackground = false
        previewTextView.font = NSFont.monospacedSystemFont(ofSize: 12, weight: .regular)
        previewTextView.textColor = .labelColor
        previewTextView.textContainerInset = NSSize(width: 10, height: 10)

        previewScroll = NSScrollView()
        previewScroll.documentView = previewTextView
        previewScroll.drawsBackground = false
        previewScroll.hasVerticalScroller = true
        previewScroll.autohidesScrollers = true
        previewScroll.translatesAutoresizingMaskIntoConstraints = false

        previewContainer.addSubview(previewSep)
        previewContainer.addSubview(previewImageView)
        previewContainer.addSubview(previewScroll)

        // Bottom Footer Bar
        let bottomDivider = NSBox()
        bottomDivider.boxType = .separator
        bottomDivider.translatesAutoresizingMaskIntoConstraints = false

        footerLabel = NSTextField(labelWithString: "")
        footerLabel.font = NSFont.systemFont(ofSize: 11.5, weight: .medium)
        footerLabel.textColor = .secondaryLabelColor
        footerLabel.lineBreakMode = .byTruncatingTail
        footerLabel.translatesAutoresizingMaskIntoConstraints = false

        visual.addSubview(icon)
        visual.addSubview(searchField)
        visual.addSubview(latencyLabel)
        visual.addSubview(topDivider)
        visual.addSubview(hintLabel)
        visual.addSubview(scrollView)
        visual.addSubview(previewContainer)
        visual.addSubview(bottomDivider)
        visual.addSubview(footerLabel)

        previewWidthConstraint = previewContainer.widthAnchor.constraint(equalToConstant: 0)

        NSLayoutConstraint.activate([
            icon.leadingAnchor.constraint(equalTo: visual.leadingAnchor, constant: 16),
            icon.topAnchor.constraint(equalTo: visual.topAnchor, constant: 12),
            icon.widthAnchor.constraint(equalToConstant: 24),

            searchField.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            searchField.centerYAnchor.constraint(equalTo: icon.centerYAnchor),
            searchField.trailingAnchor.constraint(equalTo: latencyLabel.leadingAnchor, constant: -8),

            latencyLabel.trailingAnchor.constraint(equalTo: visual.trailingAnchor, constant: -16),
            latencyLabel.centerYAnchor.constraint(equalTo: icon.centerYAnchor),
            latencyLabel.widthAnchor.constraint(greaterThanOrEqualToConstant: 72),

            topDivider.leadingAnchor.constraint(equalTo: visual.leadingAnchor),
            topDivider.trailingAnchor.constraint(equalTo: visual.trailingAnchor),
            topDivider.topAnchor.constraint(equalTo: visual.topAnchor, constant: 50),

            hintLabel.leadingAnchor.constraint(equalTo: visual.leadingAnchor, constant: 16),
            hintLabel.trailingAnchor.constraint(equalTo: visual.trailingAnchor, constant: -16),
            hintLabel.topAnchor.constraint(equalTo: topDivider.bottomAnchor, constant: 6),

            scrollView.leadingAnchor.constraint(equalTo: visual.leadingAnchor, constant: 6),
            scrollView.topAnchor.constraint(equalTo: hintLabel.bottomAnchor, constant: 4),
            scrollView.bottomAnchor.constraint(equalTo: bottomDivider.topAnchor, constant: -4),
            scrollView.trailingAnchor.constraint(equalTo: previewContainer.leadingAnchor),

            previewContainer.topAnchor.constraint(equalTo: topDivider.bottomAnchor),
            previewContainer.bottomAnchor.constraint(equalTo: bottomDivider.topAnchor),
            previewContainer.trailingAnchor.constraint(equalTo: visual.trailingAnchor),
            previewWidthConstraint,

            previewSep.leadingAnchor.constraint(equalTo: previewContainer.leadingAnchor),
            previewSep.topAnchor.constraint(equalTo: previewContainer.topAnchor),
            previewSep.bottomAnchor.constraint(equalTo: previewContainer.bottomAnchor),
            previewSep.widthAnchor.constraint(equalToConstant: 1),

            previewImageView.leadingAnchor.constraint(equalTo: previewContainer.leadingAnchor, constant: 10),
            previewImageView.trailingAnchor.constraint(equalTo: previewContainer.trailingAnchor, constant: -10),
            previewImageView.topAnchor.constraint(equalTo: previewContainer.topAnchor, constant: 10),
            previewImageView.bottomAnchor.constraint(equalTo: previewContainer.bottomAnchor, constant: -10),

            previewScroll.leadingAnchor.constraint(equalTo: previewContainer.leadingAnchor, constant: 2),
            previewScroll.trailingAnchor.constraint(equalTo: previewContainer.trailingAnchor, constant: -2),
            previewScroll.topAnchor.constraint(equalTo: previewContainer.topAnchor, constant: 2),
            previewScroll.bottomAnchor.constraint(equalTo: previewContainer.bottomAnchor, constant: -2),

            bottomDivider.leadingAnchor.constraint(equalTo: visual.leadingAnchor),
            bottomDivider.trailingAnchor.constraint(equalTo: visual.trailingAnchor),
            bottomDivider.bottomAnchor.constraint(equalTo: visual.bottomAnchor, constant: -34),

            footerLabel.leadingAnchor.constraint(equalTo: visual.leadingAnchor, constant: 16),
            footerLabel.trailingAnchor.constraint(equalTo: visual.trailingAnchor, constant: -16),
            footerLabel.centerYAnchor.constraint(equalTo: visual.bottomAnchor, constant: -17),
        ])
    }

    // MARK: - Show / Hide

    func togglePanel() {
        if panel.isVisible {
            hidePanel(restoreFocus: true)
        } else {
            showPanel()
        }
    }

    func showPanel() {
        previousApp = NSWorkspace.shared.frontmostApplication
        inActionsMode = false
        actionTarget = nil
        previewOpen = false
        setPreviewVisible(false)
        searchField.stringValue = ""
        centerPanelOnActiveScreen()
        NSApp.activate(ignoringOtherApps: true)
        panel.makeKeyAndOrderFront(nil)
        panel.makeFirstResponder(searchField)
        runQuery("")
    }

    func hidePanel(restoreFocus: Bool) {
        panel.orderOut(nil)
        if restoreFocus, let prev = previousApp, prev.processIdentifier != ProcessInfo.processInfo.processIdentifier {
            prev.activate(options: [])
        }
    }

    private func centerPanelOnActiveScreen() {
        let mouse = NSEvent.mouseLocation
        let screen = NSScreen.screens.first(where: { NSMouseInRect(mouse, $0.frame, false) }) ?? NSScreen.main
        if let f = screen?.visibleFrame {
            let x = f.midX - panel.frame.width / 2
            let y = f.midY - panel.frame.height / 2 + f.height * 0.10
            panel.setFrameOrigin(NSPoint(x: round(x), y: round(y)))
        }
    }

    func windowDidResignKey(_ notification: Notification) {
        if panel.isVisible {
            panel.orderOut(nil)
        }
    }

    // MARK: - Querying Prelude Server (Sub-millisecond over Unix Socket!)

    func runQuery(_ q: String) {
        querySeq &+= 1
        let seq = querySeq
        queryQueue.async { [weak self] in
            guard let self = self else { return }
            let resp = self.client.rpc(["op": "query", "q": q, "limit": 60])
            DispatchQueue.main.async {
                guard seq == self.querySeq else { return }
                guard let resp = resp, let rawRows = resp["rows"] as? [[String: Any]] else {
                    self.latencyLabel.stringValue = "offline"
                    return
                }
                self.rows = rawRows.compactMap(RowModel.init)
                self.isClipboardScope = resp["is_clipboard"] as? Bool ?? false
                self.isSettingsScope = resp["is_settings"] as? Bool ?? false
                let hint = resp["hint"] as? String ?? ""
                self.hintLabel.stringValue = self.isSettingsScope
                    ? "Settings · use ← / → to adjust, Enter to toggle or open"
                    : hint
                let us = resp["elapsed_us"] as? Double ?? (resp["elapsed_us"] as? Int).map(Double.init) ?? 0
                let ms = us / 1000.0
                self.latencyLabel.stringValue = String(format: "%.2fms · %d", ms, self.rows.count)
                self.tableView.reloadData()
                if !self.rows.isEmpty {
                    self.tableView.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
                    self.tableView.scrollRowToVisible(0)
                }
                self.setPreviewVisible(self.previewOpen || (self.isClipboardScope && !self.rows.isEmpty))
                self.updateFooterAndPreview()
            }
        }
    }

    private func setPreviewVisible(_ show: Bool) {
        let targetWidth: CGFloat = show ? 360 : 0
        if previewWidthConstraint.constant != targetWidth {
            previewWidthConstraint.constant = targetWidth
        }
        previewContainer.isHidden = !show
    }

    private func currentRow() -> RowModel? {
        let idx = tableView.selectedRow
        guard idx >= 0, idx < rows.count else { return nil }
        return rows[idx]
    }

    private func updateFooterAndPreview() {
        if inActionsMode {
            footerLabel.stringValue = "↵ Run action    ·    Esc / ← Back to list"
            return
        }
        guard let row = currentRow() else {
            footerLabel.stringValue = "Type : for scopes · Esc Close"
            return
        }
        var parts = ["↵ \(row.primaryLabel)"]
        if row.kind == "setting", let l = row.settingLeft, let r = row.settingRight {
            parts.append("← \(l)")
            parts.append("→ \(r)")
        }
        if row.canReveal { parts.append("⌘↵ Reveal") }
        if row.canTerminal { parts.append("⌘⇧↵ \(row.terminalLabel)") }
        if row.canCopyPath { parts.append("⌘⌥↵ Copy path") }
        parts.append("⌘K Actions")
        parts.append("⌘P Preview")
        footerLabel.stringValue = parts.joined(separator: "    ·    ")

        if !previewContainer.isHidden {
            loadPreview(for: row)
        }
    }

    private func loadPreview(for row: RowModel) {
        if let imgPath = row.imagePath, let img = NSImage(contentsOfFile: imgPath) {
            previewImageView.image = img
            previewImageView.isHidden = false
            previewScroll.isHidden = true
            return
        }
        previewImageView.isHidden = true
        previewScroll.isHidden = false
        let raw = row.rawItem
        queryQueue.async { [weak self] in
            let resp = self?.client.rpc(["op": "preview", "item": raw, "plain": true])
            let text = resp?["text"] as? String ?? ""
            DispatchQueue.main.async {
                self?.previewTextView.string = text
            }
        }
    }

    // MARK: - Actions Execution

    private func execute(row: RowModel, mode: String, actionId: String? = nil) {
        var req: [String: Any] = ["op": "exec", "item": row.rawItem, "mode": mode]
        if let aid = actionId { req["action_id"] = aid }
        queryQueue.async { [weak self] in
            let resp = self?.client.rpc(req)
            DispatchQueue.main.async {
                guard let self = self, let resp = resp else { return }
                if let comp = resp["complete_query"] as? String, !comp.isEmpty {
                    self.inActionsMode = false
                    self.searchField.stringValue = comp
                    self.moveCaretToEnd()
                    self.runQuery(comp)
                    return
                }
                if resp["close"] as? Bool == true {
                    // Instant 0ms dismiss so ⌘V lands immediately in the user's app!
                    self.hidePanel(restoreFocus: true)
                    return
                }
                if resp["reload"] as? Bool == true {
                    self.inActionsMode = false
                    self.runQuery(self.searchField.stringValue)
                    return
                }
                if let msg = resp["message"] as? String ?? resp["error"] as? String {
                    self.hintLabel.stringValue = msg
                }
            }
        }
    }

    private func openActionsForSelected() {
        guard let row = currentRow() else { return }
        actionTarget = row
        savedQueryBeforeActions = searchField.stringValue
        savedSelectionBeforeActions = max(0, tableView.selectedRow)
        queryQueue.async { [weak self] in
            let resp = self?.client.rpc(["op": "actions", "item": row.rawItem])
            let rawActs = resp?["actions"] as? [[String: Any]] ?? []
            let parsed = rawActs.map {
                ActionModel(
                    id: $0["id"] as? String ?? "",
                    label: $0["label"] as? String ?? "",
                    sub: $0["sub"] as? String ?? "",
                    destructive: $0["destructive"] as? Bool ?? false
                )
            }
            DispatchQueue.main.async {
                guard let self = self else { return }
                self.actions = parsed
                self.inActionsMode = true
                self.setPreviewVisible(false)
                self.hintLabel.stringValue = "Actions for “\(row.title)”"
                self.tableView.reloadData()
                if !self.actions.isEmpty {
                    self.tableView.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
                }
                self.updateFooterAndPreview()
            }
        }
    }

    private func closeActionsMode() {
        inActionsMode = false
        actionTarget = nil
        searchField.stringValue = savedQueryBeforeActions
        tableView.reloadData()
        if savedSelectionBeforeActions < rows.count {
            tableView.selectRowIndexes(IndexSet(integer: savedSelectionBeforeActions), byExtendingSelection: false)
        }
        setPreviewVisible(previewOpen || (isClipboardScope && !rows.isEmpty))
        updateFooterAndPreview()
    }

    private func moveCaretToEnd() {
        if let editor = panel.fieldEditor(false, for: searchField) {
            let end = (searchField.stringValue as NSString).length
            editor.selectedRange = NSRange(location: end, length: 0)
        }
    }

    // MARK: - Keyboard Handling

    private func installKeyboardMonitor() {
        localKeyMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] ev in
            guard let self = self, self.panel.isVisible else { return ev }
            return self.handleKeyDown(ev) ? nil : ev
        }
    }

    private func handleKeyDown(_ ev: NSEvent) -> Bool {
        let mods = ev.modifierFlags.intersection([.command, .control, .option, .shift])
        let code = ev.keyCode

        // Esc: back one level at a time (actions -> preview -> clear query -> hide)
        if code == UInt16(kVK_Escape) {
            if inActionsMode {
                closeActionsMode()
            } else if previewOpen {
                previewOpen = false
                setPreviewVisible(isClipboardScope && !rows.isEmpty)
            } else if !searchField.stringValue.isEmpty {
                searchField.stringValue = ""
                runQuery("")
            } else {
                hidePanel(restoreFocus: true)
            }
            return true
        }

        // Up / Down navigation
        if code == UInt16(kVK_DownArrow) || (mods == .control && (ev.charactersIgnoringModifiers == "n" || ev.charactersIgnoringModifiers == "j")) {
            moveSelection(delta: 1)
            return true
        }
        if code == UInt16(kVK_UpArrow) {
            moveSelection(delta: -1)
            return true
        }

        // Tab completion
        if code == UInt16(kVK_Tab) && !inActionsMode {
            if let comp = currentRow()?.completeQuery, !comp.isEmpty {
                searchField.stringValue = comp
                moveCaretToEnd()
                runQuery(comp)
            }
            return true
        }

        // ⌘K or ^K: toggle Actions menu
        if (mods == .command || mods == .control) && ev.charactersIgnoringModifiers?.lowercased() == "k" {
            if inActionsMode { closeActionsMode() } else { openActionsForSelected() }
            return true
        }

        // ⌘P or ^P: toggle Quick Look preview
        if (mods == .command || mods == .control) && ev.charactersIgnoringModifiers?.lowercased() == "p" && !inActionsMode {
            previewOpen.toggle()
            setPreviewVisible(previewOpen || (isClipboardScope && !rows.isEmpty))
            updateFooterAndPreview()
            return true
        }

        // ^R: toggle shell history `h:` scope
        if mods == .control && ev.charactersIgnoringModifiers?.lowercased() == "r" && !inActionsMode {
            let cur = searchField.stringValue
            let next = cur.lowercased().hasPrefix("h:") ? String(cur.dropFirst(2)).trimmingCharacters(in: .whitespaces) : "h:\(cur)"
            searchField.stringValue = next
            moveCaretToEnd()
            runQuery(next)
            return true
        }

        // ⌘1..⌘9: instant 1-keystroke jump & run
        if mods == .command, !inActionsMode, let ch = ev.charactersIgnoringModifiers, let digit = Int(ch), digit >= 1 && digit <= 9 {
            let idx = digit - 1
            if idx < rows.count {
                execute(row: rows[idx], mode: "enter")
            }
            return true
        }

        // Left / Right arrows in Actions mode, Settings, or empty Home
        if code == UInt16(kVK_LeftArrow) {
            if inActionsMode {
                closeActionsMode()
                return true
            }
            if isSettingsScope, let row = currentRow(), row.kind == "setting" {
                execute(row: row, mode: "setting_left")
                return true
            }
        }
        if code == UInt16(kVK_RightArrow) {
            if !inActionsMode && isSettingsScope, let row = currentRow(), row.kind == "setting" {
                execute(row: row, mode: "setting_right")
                return true
            }
            if !inActionsMode && searchField.stringValue.isEmpty {
                openActionsForSelected()
                return true
            }
        }

        // Enter & Enter chords
        if code == UInt16(kVK_Return) || code == UInt16(kVK_ANSI_KeypadEnter) {
            if inActionsMode {
                let idx = tableView.selectedRow
                if let target = actionTarget, idx >= 0, idx < actions.count {
                    execute(row: target, mode: "action", actionId: actions[idx].id)
                }
                return true
            }
            guard let row = currentRow() else { return true }
            if mods == [.command, .shift] || mods == [.control, .shift] {
                if row.canTerminal { execute(row: row, mode: "terminal") }
            } else if mods == [.command, .option] || mods == [.control, .option] {
                if row.canCopyPath { execute(row: row, mode: "copy_path") }
            } else if mods == .command || mods == .control {
                if row.canReveal { execute(row: row, mode: "reveal") }
            } else {
                execute(row: row, mode: "enter")
            }
            return true
        }

        return false
    }

    private func moveSelection(delta: Int) {
        let count = inActionsMode ? actions.count : rows.count
        guard count > 0 else { return }
        let cur = tableView.selectedRow
        let next = max(0, min(count - 1, cur + delta))
        tableView.selectRowIndexes(IndexSet(integer: next), byExtendingSelection: false)
        tableView.scrollRowToVisible(next)
        updateFooterAndPreview()
    }

    // MARK: - NSTextFieldDelegate & NSTableView

    func controlTextDidChange(_ obj: Notification) {
        if inActionsMode { inActionsMode = false }
        runQuery(searchField.stringValue)
    }

    func numberOfRows(in tableView: NSTableView) -> Int {
        inActionsMode ? actions.count : rows.count
    }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        let id = NSUserInterfaceItemIdentifier("RowCell")
        let cell = (tableView.makeView(withIdentifier: id, owner: self) as? RowCellView) ?? {
            let v = RowCellView(frame: .zero)
            v.identifier = id
            return v
        }()
        if inActionsMode, row < actions.count {
            cell.configureAction(actions[row])
        } else if row < rows.count {
            cell.configure(row: rows[row], index: row)
        }
        return cell
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        updateFooterAndPreview()
    }

    @objc func onDoubleClick() {
        if inActionsMode {
            let idx = tableView.selectedRow
            if let target = actionTarget, idx >= 0, idx < actions.count {
                execute(row: target, mode: "action", actionId: actions[idx].id)
            }
        } else if let row = currentRow() {
            execute(row: row, mode: "enter")
        }
    }
}

// MARK: - Entry Point

let args = CommandLine.arguments
func argValue(_ flag: String, default def: String) -> String {
    if let i = args.firstIndex(of: flag), i + 1 < args.count { return args[i + 1] }
    return def
}

let home = NSHomeDirectory()
let defaultSock = "\(home)/.local/share/prelude/server.sock"
let defaultStatus = "\(home)/.cache/prelude/panel-hotkey.status"
let sockPath = argValue("--socket", default: defaultSock)
let preludeBin = argValue("--prelude", default: "/usr/local/bin/prelude")
let hotkeySpec = argValue("--hotkey", default: "cmd+shift+space")
let statusLog = argValue("--status-log", default: defaultStatus)

let app = NSApplication.shared
let controller = PreludePanelController(
    socketPath: sockPath,
    preludeBin: preludeBin,
    hotkeySpec: hotkeySpec,
    statusLogPath: statusLog
)
app.delegate = controller
app.run()
