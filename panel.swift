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
    let meta: String
    let isPath: Bool
    let section: String?
    let statusDot: String?
    let swatch: String?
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
        self.meta = dict["meta"] as? String ?? ""
        self.isPath = dict["is_path"] as? Bool ?? false
        self.section = dict["section"] as? String
        self.statusDot = dict["status_dot"] as? String
        self.swatch = dict["swatch"] as? String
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

struct WidgetModel {
    let id: String
    let tab: String
    let title: String
    let value: String
    let sub: String
    let dot: String
    let icon: String

    init?(dict: [String: Any]) {
        guard let id = dict["id"] as? String,
              let title = dict["title"] as? String,
              let value = dict["value"] as? String else { return nil }
        self.id = id
        self.tab = dict["tab"] as? String ?? "home"
        self.title = title
        self.value = value
        self.sub = dict["sub"] as? String ?? ""
        self.dot = dict["dot"] as? String ?? "gray"
        self.icon = dict["icon"] as? String ?? "sparkles"
    }
}

enum DisplayEntry {
    case section(String)
    case row(RowModel, Int) // (model, 0-based actionable index for ⌘1..9)
    case action(ActionModel)
}

struct TabSpec {
    let id: String
    let title: String
    let placeholder: String
}

let PANEL_TABS: [TabSpec] = [
    TabSpec(id: "home", title: "Home", placeholder: "Search agents, skills, MCP, sessions, files, calc…"),
    TabSpec(id: "agents", title: "Agents", placeholder: "Filter running & installed agents…"),
    TabSpec(id: "skills", title: "Skills", placeholder: "Search installed skills across all agents…"),
    TabSpec(id: "mcp", title: "MCP", placeholder: "Search MCP servers across Claude, Codex, Cursor, Gemini…"),
    TabSpec(id: "sessions", title: "Sessions", placeholder: "Search past conversations (try agent:claude)…"),
    TabSpec(id: "files", title: "Files", placeholder: "Search indexed files & folders…"),
    TabSpec(id: "clipboard", title: "Clipboard", placeholder: "Search clipboard history…"),
]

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

// MARK: - Visual Styling Helpers

func accentColor(for colorName: String) -> NSColor {
    switch colorName {
    case "magenta": return NSColor.systemPurple
    case "cyan": return NSColor.systemTeal
    case "yellow": return NSColor.systemOrange
    case "green": return NSColor.systemGreen
    case "blue": return NSColor.systemBlue
    case "red": return NSColor.systemRed
    default: return NSColor.secondaryLabelColor
    }
}

func dotColor(for name: String) -> NSColor {
    switch name {
    case "green": return NSColor.systemGreen
    case "amber": return NSColor.systemOrange
    case "red": return NSColor.systemRed
    case "blue": return NSColor.systemBlue
    case "purple": return NSColor.systemPurple
    case "teal": return NSColor.systemTeal
    default: return NSColor.secondaryLabelColor
    }
}

func nsColor(fromHex hex: String) -> NSColor? {
    let clean = hex.trimmingCharacters(in: .whitespacesAndNewlines).replacingOccurrences(of: "#", with: "")
    guard clean.count == 6, let val = UInt32(clean, radix: 16) else { return nil }
    let r = CGFloat((val >> 16) & 0xFF) / 255.0
    let g = CGFloat((val >> 8) & 0xFF) / 255.0
    let b = CGFloat(val & 0xFF) / 255.0
    return NSColor(srgbRed: r, green: g, blue: b, alpha: 1.0)
}

func symbolName(for row: RowModel) -> String {
    if row.badge == "update" { return "arrow.down.circle.fill" }
    switch row.kind {
    case "msg": return "exclamationmark.bubble.fill"
    case "agent": return "cpu"
    case "run": return "bolt.circle.fill"
    case "skill": return "sparkles"
    case "mcp": return "puzzlepiece.extension"
    case "session": return "bubble.left.and.bubble.right"
    case "config": return "doc.badge.gearshape"
    case "setting": return "slider.horizontal.3"
    case "search": return "magnifyingglass.circle"
    case "translate": return "character.book.closed"
    case "rewrite": return "wand.and.stars"
    case "calc": return "equal.square"
    case "port": return "network"
    case "proc": return "gauge.with.needle"
    case "link": return "globe"
    case "container": return "shippingbox"
    case "snippet": return "curlybraces"
    case "clip": return "doc.on.clipboard"
    case "ssh": return "terminal"
    case "app": return "app.dashed"
    case "dir": return "folder.fill"
    case "find": return row.meta == "folder" ? "folder.fill" : "doc.text"
    case "file": return "doc.text"
    case "git": return "arrow.triangle.branch"
    case "script": return "play.rectangle"
    case "history": return "clock.arrow.circlepath"
    default: return "chevron.right.square"
    }
}

// MARK: - Custom Views

final class LauncherPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
}

final class RoundedSelectionRowView: NSTableRowView {
    override var interiorBackgroundStyle: NSView.BackgroundStyle { .normal }

    override func drawSelection(in dirtyRect: NSRect) {
        guard selectionHighlightStyle != .none else { return }
        let rect = bounds.insetBy(dx: 8, dy: 2)
        let path = NSBezierPath(roundedRect: rect, xRadius: 8, yRadius: 8)
        NSColor.labelColor.withAlphaComponent(0.11).setFill()
        path.fill()
    }
}

final class SectionHeaderCellView: NSTableCellView {
    let label = NSTextField(labelWithString: "")

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        label.font = NSFont.systemFont(ofSize: 10.5, weight: .semibold)
        label.textColor = .tertiaryLabelColor
        label.translatesAutoresizingMaskIntoConstraints = false
        addSubview(label)
        NSLayoutConstraint.activate([
            label.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 16),
            label.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -16),
            label.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -3),
        ])
    }

    required init?(coder: NSCoder) { fatalError() }

    func configure(_ title: String) {
        label.stringValue = title.uppercased()
    }
}

final class RowCellView: NSTableCellView {
    let iconWell = NSView()
    let iconView = NSImageView()
    let statusDotView = NSView()
    let titleLabel = NSTextField(labelWithString: "")
    let detailLabel = NSTextField(labelWithString: "")
    let metaLabel = NSTextField(labelWithString: "")
    let shortcutLabel = NSTextField(labelWithString: "")

    private var titleTopConstraint: NSLayoutConstraint!
    private var titleCenterConstraint: NSLayoutConstraint!

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)

        iconWell.wantsLayer = true
        iconWell.layer?.cornerRadius = 7
        iconWell.layer?.masksToBounds = false
        iconWell.translatesAutoresizingMaskIntoConstraints = false

        iconView.imageScaling = .scaleProportionallyDown
        iconView.translatesAutoresizingMaskIntoConstraints = false
        iconWell.addSubview(iconView)

        statusDotView.wantsLayer = true
        statusDotView.layer?.cornerRadius = 3.5
        statusDotView.layer?.borderWidth = 1.2
        statusDotView.layer?.borderColor = NSColor.windowBackgroundColor.cgColor
        statusDotView.isHidden = true
        statusDotView.translatesAutoresizingMaskIntoConstraints = false
        iconWell.addSubview(statusDotView)

        titleLabel.font = NSFont.systemFont(ofSize: 13.5, weight: .medium)
        titleLabel.textColor = .labelColor
        titleLabel.lineBreakMode = .byTruncatingTail
        titleLabel.maximumNumberOfLines = 1
        titleLabel.translatesAutoresizingMaskIntoConstraints = false

        detailLabel.font = NSFont.systemFont(ofSize: 11.5, weight: .regular)
        detailLabel.textColor = .secondaryLabelColor
        detailLabel.lineBreakMode = .byTruncatingTail
        detailLabel.maximumNumberOfLines = 1
        detailLabel.translatesAutoresizingMaskIntoConstraints = false

        metaLabel.font = NSFont.systemFont(ofSize: 11, weight: .regular)
        metaLabel.textColor = .tertiaryLabelColor
        metaLabel.alignment = .right
        metaLabel.lineBreakMode = .byTruncatingTail
        metaLabel.maximumNumberOfLines = 1
        metaLabel.translatesAutoresizingMaskIntoConstraints = false

        shortcutLabel.font = NSFont.monospacedSystemFont(ofSize: 10, weight: .regular)
        shortcutLabel.textColor = .tertiaryLabelColor
        shortcutLabel.alignment = .right
        shortcutLabel.translatesAutoresizingMaskIntoConstraints = false

        addSubview(iconWell)
        addSubview(titleLabel)
        addSubview(detailLabel)
        addSubview(metaLabel)
        addSubview(shortcutLabel)

        metaLabel.setContentHuggingPriority(.required, for: .horizontal)
        metaLabel.setContentCompressionResistancePriority(.defaultHigh, for: .horizontal)
        shortcutLabel.setContentHuggingPriority(.required, for: .horizontal)
        shortcutLabel.setContentCompressionResistancePriority(.required, for: .horizontal)
        titleLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        detailLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        titleTopConstraint = titleLabel.topAnchor.constraint(equalTo: topAnchor, constant: 6)
        titleCenterConstraint = titleLabel.centerYAnchor.constraint(equalTo: centerYAnchor)

        NSLayoutConstraint.activate([
            iconWell.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 16),
            iconWell.centerYAnchor.constraint(equalTo: centerYAnchor),
            iconWell.widthAnchor.constraint(equalToConstant: 28),
            iconWell.heightAnchor.constraint(equalToConstant: 28),

            iconView.centerXAnchor.constraint(equalTo: iconWell.centerXAnchor),
            iconView.centerYAnchor.constraint(equalTo: iconWell.centerYAnchor),
            iconView.widthAnchor.constraint(equalToConstant: 16),
            iconView.heightAnchor.constraint(equalToConstant: 16),

            statusDotView.widthAnchor.constraint(equalToConstant: 7),
            statusDotView.heightAnchor.constraint(equalToConstant: 7),
            statusDotView.trailingAnchor.constraint(equalTo: iconWell.trailingAnchor, constant: 1.5),
            statusDotView.bottomAnchor.constraint(equalTo: iconWell.bottomAnchor, constant: 1.5),

            titleLabel.leadingAnchor.constraint(equalTo: iconWell.trailingAnchor, constant: 11),
            titleLabel.trailingAnchor.constraint(lessThanOrEqualTo: metaLabel.leadingAnchor, constant: -10),
            titleTopConstraint,

            detailLabel.leadingAnchor.constraint(equalTo: titleLabel.leadingAnchor),
            detailLabel.topAnchor.constraint(equalTo: titleLabel.bottomAnchor, constant: 1.5),
            detailLabel.trailingAnchor.constraint(lessThanOrEqualTo: metaLabel.leadingAnchor, constant: -10),

            metaLabel.trailingAnchor.constraint(equalTo: shortcutLabel.leadingAnchor, constant: -8),
            metaLabel.centerYAnchor.constraint(equalTo: centerYAnchor),
            metaLabel.widthAnchor.constraint(lessThanOrEqualToConstant: 170),

            shortcutLabel.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -16),
            shortcutLabel.centerYAnchor.constraint(equalTo: centerYAnchor),
            shortcutLabel.widthAnchor.constraint(equalToConstant: 24),
        ])
    }

    required init?(coder: NSCoder) { fatalError() }

    private func setSymbol(_ name: String, tint: NSColor) {
        let cfg = NSImage.SymbolConfiguration(pointSize: 13.5, weight: .medium)
        if let img = NSImage(systemSymbolName: name, accessibilityDescription: nil)?.withSymbolConfiguration(cfg) {
            iconView.image = img
            iconView.contentTintColor = tint
        } else {
            iconView.image = nil
        }
        iconWell.layer?.backgroundColor = tint.withAlphaComponent(0.14).cgColor
    }

    func configure(row: RowModel, actionIndex: Int) {
        if let hex = row.swatch, let swatchColor = nsColor(fromHex: hex) {
            iconView.image = nil
            iconWell.layer?.backgroundColor = swatchColor.cgColor
            iconWell.layer?.borderWidth = 1
            iconWell.layer?.borderColor = NSColor.labelColor.withAlphaComponent(0.22).cgColor
        } else {
            let tint = accentColor(for: row.color)
            iconWell.layer?.borderWidth = 0
            setSymbol(symbolName(for: row), tint: tint)
        }

        if let dot = row.statusDot {
            statusDotView.isHidden = false
            statusDotView.layer?.backgroundColor = dotColor(for: dot).cgColor
        } else {
            statusDotView.isHidden = true
        }

        titleLabel.stringValue = row.title
        titleLabel.textColor = .labelColor

        let sub: String
        let rightMeta: String
        if let val = row.settingValue {
            sub = row.detail
            rightMeta = val
        } else {
            sub = row.detail
            rightMeta = row.meta
        }

        detailLabel.stringValue = sub
        detailLabel.lineBreakMode = row.isPath ? .byTruncatingMiddle : .byTruncatingTail
        detailLabel.isHidden = sub.isEmpty
        titleTopConstraint.isActive = !sub.isEmpty
        titleCenterConstraint.isActive = sub.isEmpty

        metaLabel.stringValue = rightMeta
        shortcutLabel.stringValue = actionIndex < 9 ? "⌘\(actionIndex + 1)" : ""
    }

    func configureAction(_ act: ActionModel) {
        let tint: NSColor = act.destructive ? .systemRed : .systemBlue
        iconWell.layer?.borderWidth = 0
        setSymbol(act.destructive ? "trash" : "bolt", tint: tint)
        statusDotView.isHidden = true

        titleLabel.stringValue = act.label
        titleLabel.textColor = act.destructive ? .systemRed : .labelColor

        detailLabel.stringValue = act.sub
        detailLabel.lineBreakMode = .byTruncatingTail
        detailLabel.isHidden = act.sub.isEmpty
        titleTopConstraint.isActive = !act.sub.isEmpty
        titleCenterConstraint.isActive = act.sub.isEmpty

        metaLabel.stringValue = ""
        shortcutLabel.stringValue = ""
    }
}

final class WidgetCardButton: NSControl {
    let tabId: String
    private let dotView = NSView()
    private let titleLabel = NSTextField(labelWithString: "")
    private let valueLabel = NSTextField(labelWithString: "")
    private let subLabel = NSTextField(labelWithString: "")
    private var onTap: ((String) -> Void)?

    init(widget: WidgetModel, onTap: @escaping (String) -> Void) {
        self.tabId = widget.tab
        self.onTap = onTap
        super.init(frame: .zero)
        wantsLayer = true
        layer?.cornerRadius = 9
        layer?.backgroundColor = NSColor.labelColor.withAlphaComponent(0.055).cgColor
        layer?.borderWidth = 0.75
        layer?.borderColor = NSColor.separatorColor.withAlphaComponent(0.25).cgColor
        translatesAutoresizingMaskIntoConstraints = false

        dotView.wantsLayer = true
        dotView.layer?.cornerRadius = 3
        dotView.layer?.backgroundColor = dotColor(for: widget.dot).cgColor
        dotView.translatesAutoresizingMaskIntoConstraints = false

        titleLabel.stringValue = widget.title
        titleLabel.font = NSFont.systemFont(ofSize: 9.5, weight: .semibold)
        titleLabel.textColor = .tertiaryLabelColor
        titleLabel.translatesAutoresizingMaskIntoConstraints = false

        valueLabel.stringValue = widget.value
        valueLabel.font = NSFont.systemFont(ofSize: 12.5, weight: .semibold)
        valueLabel.textColor = .labelColor
        valueLabel.lineBreakMode = .byTruncatingTail
        valueLabel.maximumNumberOfLines = 1
        valueLabel.translatesAutoresizingMaskIntoConstraints = false

        subLabel.stringValue = widget.sub
        subLabel.font = NSFont.systemFont(ofSize: 10.5, weight: .regular)
        subLabel.textColor = .secondaryLabelColor
        subLabel.lineBreakMode = .byTruncatingTail
        subLabel.maximumNumberOfLines = 1
        subLabel.translatesAutoresizingMaskIntoConstraints = false

        addSubview(dotView)
        addSubview(titleLabel)
        addSubview(valueLabel)
        addSubview(subLabel)

        NSLayoutConstraint.activate([
            heightAnchor.constraint(equalToConstant: 56),

            dotView.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 10),
            dotView.topAnchor.constraint(equalTo: topAnchor, constant: 10),
            dotView.widthAnchor.constraint(equalToConstant: 6),
            dotView.heightAnchor.constraint(equalToConstant: 6),

            titleLabel.leadingAnchor.constraint(equalTo: dotView.trailingAnchor, constant: 5),
            titleLabel.centerYAnchor.constraint(equalTo: dotView.centerYAnchor),
            titleLabel.trailingAnchor.constraint(lessThanOrEqualTo: trailingAnchor, constant: -8),

            valueLabel.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 10),
            valueLabel.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -8),
            valueLabel.topAnchor.constraint(equalTo: titleLabel.bottomAnchor, constant: 3),

            subLabel.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 10),
            subLabel.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -8),
            subLabel.topAnchor.constraint(equalTo: valueLabel.bottomAnchor, constant: 1),
        ])
    }

    required init?(coder: NSCoder) { fatalError() }

    override func mouseDown(with event: NSEvent) {
        layer?.backgroundColor = NSColor.labelColor.withAlphaComponent(0.12).cgColor
    }

    override func mouseUp(with event: NSEvent) {
        layer?.backgroundColor = NSColor.labelColor.withAlphaComponent(0.055).cgColor
        onTap?(tabId)
    }
}

final class TabPillButton: NSButton {
    let tabId: String

    init(tabId: String, title: String) {
        self.tabId = tabId
        super.init(frame: .zero)
        self.title = title
        self.isBordered = false
        self.bezelStyle = .inline
        self.font = NSFont.systemFont(ofSize: 12, weight: .medium)
        self.wantsLayer = true
        self.layer?.cornerRadius = 6
        self.translatesAutoresizingMaskIntoConstraints = false
        setSelected(false)
    }

    required init?(coder: NSCoder) { fatalError() }

    func setSelected(_ selected: Bool) {
        if selected {
            self.layer?.backgroundColor = NSColor.labelColor.withAlphaComponent(0.14).cgColor
            self.contentTintColor = .labelColor
            self.attributedTitle = NSAttributedString(
                string: title,
                attributes: [
                    .font: NSFont.systemFont(ofSize: 12, weight: .semibold),
                    .foregroundColor: NSColor.labelColor,
                ]
            )
        } else {
            self.layer?.backgroundColor = NSColor.clear.cgColor
            self.contentTintColor = .secondaryLabelColor
            self.attributedTitle = NSAttributedString(
                string: title,
                attributes: [
                    .font: NSFont.systemFont(ofSize: 12, weight: .regular),
                    .foregroundColor: NSColor.secondaryLabelColor,
                ]
            )
        }
    }

    override var intrinsicContentSize: NSSize {
        let s = super.intrinsicContentSize
        return NSSize(width: s.width + 16, height: 24)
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
    var tabBarStack: NSStackView!
    var tabButtons: [TabPillButton] = []
    var statusBanner: NSTextField!
    var widgetContainer: NSStackView!
    var widgetHeightConstraint: NSLayoutConstraint!
    var tableView: NSTableView!
    var scrollView: NSScrollView!
    var previewContainer: NSView!
    var previewImageView: NSImageView!
    var previewScroll: NSScrollView!
    var previewTextView: NSTextView!
    var footerPrimaryLabel: NSTextField!
    var footerHintLabel: NSTextField!
    var previewWidthConstraint: NSLayoutConstraint!

    var activeTabIndex = 0
    var rows: [RowModel] = []
    var displayEntries: [DisplayEntry] = []
    var actions: [ActionModel] = []
    var actionTarget: RowModel?
    var inActionsMode = false
    var savedQueryBeforeActions = ""
    var savedSelectionBeforeActions = 0
    var previewOpen = false
    var isClipboardScope = false
    var isSettingsScope = false
    var previousApp: NSRunningApplication?
    var counts: [String: Int] = [:]
    var widgets: [WidgetModel] = []
    var uiScale: Int = 1 // 0 = Compact, 1 = Default, 2 = Large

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
        if UserDefaults.standard.object(forKey: "PreludeInterfaceScale") != nil {
            uiScale = max(0, min(2, UserDefaults.standard.integer(forKey: "PreludeInterfaceScale")))
        }
        buildPanel()
        applyInterfaceScale(announce: false)
        installKeyboardMonitor()
        registerGlobalHotKey()
        installSigUsr1Handler()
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
        objc_setAssociatedObject(self, "sigusr1", src, .OBJC_ASSOCIATION_RETAIN)
    }

    private func buildPanel() {
        let width: CGFloat = 780
        let height: CGFloat = 530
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
        visual.material = .popover
        visual.blendingMode = .behindWindow
        visual.state = .active
        visual.wantsLayer = true
        visual.layer?.cornerRadius = 14
        visual.layer?.masksToBounds = true
        visual.layer?.borderWidth = 1
        visual.layer?.borderColor = NSColor.separatorColor.withAlphaComponent(0.30).cgColor
        panel.contentView = visual

        // Top Search Bar
        let searchIcon = NSImageView()
        let iconCfg = NSImage.SymbolConfiguration(pointSize: 16, weight: .medium)
        searchIcon.image = NSImage(systemSymbolName: "magnifyingglass", accessibilityDescription: "Search")?.withSymbolConfiguration(iconCfg)
        searchIcon.contentTintColor = .secondaryLabelColor
        searchIcon.translatesAutoresizingMaskIntoConstraints = false

        searchField = NSTextField()
        searchField.placeholderString = PANEL_TABS[0].placeholder
        searchField.font = NSFont.systemFont(ofSize: 17, weight: .regular)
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

        // Mode Tab Bar (replaces the noisy Tip line)
        tabBarStack = NSStackView()
        tabBarStack.orientation = .horizontal
        tabBarStack.spacing = 4
        tabBarStack.alignment = .centerY
        tabBarStack.translatesAutoresizingMaskIntoConstraints = false

        tabButtons = PANEL_TABS.enumerated().map { idx, spec in
            let btn = TabPillButton(tabId: spec.id, title: spec.title)
            btn.tag = idx
            btn.target = self
            btn.action = #selector(onTabClicked(_:))
            tabBarStack.addArrangedSubview(btn)
            return btn
        }
        tabButtons[0].setSelected(true)

        // Contextual status / actions banner (hidden when showing normal tab bar)
        statusBanner = NSTextField(labelWithString: "")
        statusBanner.font = NSFont.systemFont(ofSize: 12, weight: .medium)
        statusBanner.textColor = .secondaryLabelColor
        statusBanner.lineBreakMode = .byTruncatingTail
        statusBanner.isHidden = true
        statusBanner.translatesAutoresizingMaskIntoConstraints = false

        let subDivider = NSBox()
        subDivider.boxType = .separator
        subDivider.translatesAutoresizingMaskIntoConstraints = false

        // Live Home Widgets Strip (Raycast v2.16 inspired — shown only on empty Home)
        widgetContainer = NSStackView()
        widgetContainer.orientation = .horizontal
        widgetContainer.distribution = .fillEqually
        widgetContainer.spacing = 8
        widgetContainer.edgeInsets = NSEdgeInsets(top: 8, left: 14, bottom: 4, right: 14)
        widgetContainer.translatesAutoresizingMaskIntoConstraints = false
        widgetContainer.isHidden = true

        // List Table
        tableView = NSTableView()
        tableView.headerView = nil
        tableView.backgroundColor = .clear
        tableView.intercellSpacing = NSSize(width: 0, height: 1)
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

        // Right Preview Pane
        previewContainer = NSView()
        previewContainer.wantsLayer = true
        previewContainer.layer?.backgroundColor = NSColor.windowBackgroundColor.withAlphaComponent(0.20).cgColor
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
        previewTextView.font = NSFont.monospacedSystemFont(ofSize: 11.5, weight: .regular)
        previewTextView.textColor = .labelColor
        previewTextView.textContainerInset = NSSize(width: 12, height: 12)

        previewScroll = NSScrollView()
        previewScroll.documentView = previewTextView
        previewScroll.drawsBackground = false
        previewScroll.hasVerticalScroller = true
        previewScroll.autohidesScrollers = true
        previewScroll.translatesAutoresizingMaskIntoConstraints = false

        previewContainer.addSubview(previewSep)
        previewContainer.addSubview(previewImageView)
        previewContainer.addSubview(previewScroll)

        // Bottom Footer Bar (Clean 2-sided layout)
        let bottomDivider = NSBox()
        bottomDivider.boxType = .separator
        bottomDivider.translatesAutoresizingMaskIntoConstraints = false

        footerPrimaryLabel = NSTextField(labelWithString: "")
        footerPrimaryLabel.font = NSFont.systemFont(ofSize: 11.5, weight: .semibold)
        footerPrimaryLabel.textColor = .labelColor
        footerPrimaryLabel.lineBreakMode = .byTruncatingTail
        footerPrimaryLabel.translatesAutoresizingMaskIntoConstraints = false

        footerHintLabel = NSTextField(labelWithString: "")
        footerHintLabel.font = NSFont.systemFont(ofSize: 11, weight: .regular)
        footerHintLabel.textColor = .tertiaryLabelColor
        footerHintLabel.alignment = .right
        footerHintLabel.lineBreakMode = .byTruncatingTail
        footerHintLabel.translatesAutoresizingMaskIntoConstraints = false

        visual.addSubview(searchIcon)
        visual.addSubview(searchField)
        visual.addSubview(latencyLabel)
        visual.addSubview(topDivider)
        visual.addSubview(tabBarStack)
        visual.addSubview(statusBanner)
        visual.addSubview(subDivider)
        visual.addSubview(widgetContainer)
        visual.addSubview(scrollView)
        visual.addSubview(previewContainer)
        visual.addSubview(bottomDivider)
        visual.addSubview(footerPrimaryLabel)
        visual.addSubview(footerHintLabel)

        previewWidthConstraint = previewContainer.widthAnchor.constraint(equalToConstant: 0)
        widgetHeightConstraint = widgetContainer.heightAnchor.constraint(equalToConstant: 0)
        footerPrimaryLabel.setContentCompressionResistancePriority(.defaultHigh, for: .horizontal)
        footerHintLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        NSLayoutConstraint.activate([
            searchIcon.leadingAnchor.constraint(equalTo: visual.leadingAnchor, constant: 18),
            searchIcon.topAnchor.constraint(equalTo: visual.topAnchor, constant: 16),
            searchIcon.widthAnchor.constraint(equalToConstant: 20),
            searchIcon.heightAnchor.constraint(equalToConstant: 20),

            searchField.leadingAnchor.constraint(equalTo: searchIcon.trailingAnchor, constant: 10),
            searchField.centerYAnchor.constraint(equalTo: searchIcon.centerYAnchor),
            searchField.trailingAnchor.constraint(equalTo: latencyLabel.leadingAnchor, constant: -8),

            latencyLabel.trailingAnchor.constraint(equalTo: visual.trailingAnchor, constant: -16),
            latencyLabel.centerYAnchor.constraint(equalTo: searchIcon.centerYAnchor),
            latencyLabel.widthAnchor.constraint(greaterThanOrEqualToConstant: 56),

            topDivider.leadingAnchor.constraint(equalTo: visual.leadingAnchor),
            topDivider.trailingAnchor.constraint(equalTo: visual.trailingAnchor),
            topDivider.topAnchor.constraint(equalTo: visual.topAnchor, constant: 52),

            tabBarStack.leadingAnchor.constraint(equalTo: visual.leadingAnchor, constant: 14),
            tabBarStack.topAnchor.constraint(equalTo: topDivider.bottomAnchor, constant: 6),
            tabBarStack.heightAnchor.constraint(equalToConstant: 24),

            statusBanner.leadingAnchor.constraint(equalTo: visual.leadingAnchor, constant: 16),
            statusBanner.trailingAnchor.constraint(equalTo: visual.trailingAnchor, constant: -16),
            statusBanner.centerYAnchor.constraint(equalTo: tabBarStack.centerYAnchor),

            subDivider.leadingAnchor.constraint(equalTo: visual.leadingAnchor),
            subDivider.trailingAnchor.constraint(equalTo: visual.trailingAnchor),
            subDivider.topAnchor.constraint(equalTo: tabBarStack.bottomAnchor, constant: 6),

            widgetContainer.leadingAnchor.constraint(equalTo: visual.leadingAnchor),
            widgetContainer.trailingAnchor.constraint(equalTo: previewContainer.leadingAnchor),
            widgetContainer.topAnchor.constraint(equalTo: subDivider.bottomAnchor),
            widgetHeightConstraint,

            scrollView.leadingAnchor.constraint(equalTo: visual.leadingAnchor),
            scrollView.topAnchor.constraint(equalTo: widgetContainer.bottomAnchor, constant: 4),
            scrollView.bottomAnchor.constraint(equalTo: bottomDivider.topAnchor, constant: -4),
            scrollView.trailingAnchor.constraint(equalTo: previewContainer.leadingAnchor),

            previewContainer.topAnchor.constraint(equalTo: subDivider.bottomAnchor),
            previewContainer.bottomAnchor.constraint(equalTo: bottomDivider.topAnchor),
            previewContainer.trailingAnchor.constraint(equalTo: visual.trailingAnchor),
            previewWidthConstraint,

            previewSep.leadingAnchor.constraint(equalTo: previewContainer.leadingAnchor),
            previewSep.topAnchor.constraint(equalTo: previewContainer.topAnchor),
            previewSep.bottomAnchor.constraint(equalTo: previewContainer.bottomAnchor),
            previewSep.widthAnchor.constraint(equalToConstant: 1),

            previewImageView.leadingAnchor.constraint(equalTo: previewContainer.leadingAnchor, constant: 12),
            previewImageView.trailingAnchor.constraint(equalTo: previewContainer.trailingAnchor, constant: -12),
            previewImageView.topAnchor.constraint(equalTo: previewContainer.topAnchor, constant: 12),
            previewImageView.bottomAnchor.constraint(equalTo: previewContainer.bottomAnchor, constant: -12),

            previewScroll.leadingAnchor.constraint(equalTo: previewContainer.leadingAnchor, constant: 2),
            previewScroll.trailingAnchor.constraint(equalTo: previewContainer.trailingAnchor, constant: -2),
            previewScroll.topAnchor.constraint(equalTo: previewContainer.topAnchor, constant: 2),
            previewScroll.bottomAnchor.constraint(equalTo: previewContainer.bottomAnchor, constant: -2),

            bottomDivider.leadingAnchor.constraint(equalTo: visual.leadingAnchor),
            bottomDivider.trailingAnchor.constraint(equalTo: visual.trailingAnchor),
            bottomDivider.bottomAnchor.constraint(equalTo: visual.bottomAnchor, constant: -34),

            footerPrimaryLabel.leadingAnchor.constraint(equalTo: visual.leadingAnchor, constant: 16),
            footerPrimaryLabel.centerYAnchor.constraint(equalTo: visual.bottomAnchor, constant: -17),

            footerHintLabel.leadingAnchor.constraint(greaterThanOrEqualTo: footerPrimaryLabel.trailingAnchor, constant: 12),
            footerHintLabel.trailingAnchor.constraint(equalTo: visual.trailingAnchor, constant: -16),
            footerHintLabel.centerYAnchor.constraint(equalTo: visual.bottomAnchor, constant: -17),
        ])
    }

    // MARK: - Tabs

    @objc func onTabClicked(_ sender: NSButton) {
        selectTab(index: sender.tag)
    }

    func selectTab(index: Int) {
        let clamped = (index + PANEL_TABS.count) % PANEL_TABS.count
        activeTabIndex = clamped
        inActionsMode = false
        showNormalTabBar()
        updateTabButtonsUI()
        searchField.placeholderString = PANEL_TABS[clamped].placeholder
        panel.makeFirstResponder(searchField)
        runQuery(searchField.stringValue)
    }

    private func updateTabButtonsUI() {
        for (idx, btn) in tabButtons.enumerated() {
            let spec = PANEL_TABS[idx]
            var label = spec.title
            if spec.id == "agents", let running = counts["running"], running > 0 {
                label = "Agents · \(running) live"
            } else if spec.id == "mcp", let n = counts["mcp"], n > 0 {
                label = "MCP · \(n)"
            }
            btn.title = label
            btn.setSelected(idx == activeTabIndex)
        }
    }

    private func showBanner(_ text: String, temporary: Bool = false) {
        tabBarStack.isHidden = true
        statusBanner.stringValue = text
        statusBanner.isHidden = false
        if temporary {
            DispatchQueue.main.asyncAfter(deadline: .now() + 2.4) { [weak self] in
                guard let self = self, !self.inActionsMode else { return }
                self.showNormalTabBar()
            }
        }
    }

    private func showNormalTabBar() {
        statusBanner.isHidden = true
        tabBarStack.isHidden = false
    }

    private func updateWidgetsUI() {
        let shouldShow = !inActionsMode && !widgets.isEmpty && searchField.stringValue.trimmingCharacters(in: .whitespaces).isEmpty && activeTabIndex == 0
        for v in widgetContainer.arrangedSubviews {
            widgetContainer.removeArrangedSubview(v)
            v.removeFromSuperview()
        }
        if shouldShow {
            for w in widgets {
                let card = WidgetCardButton(widget: w) { [weak self] targetTab in
                    guard let self = self else { return }
                    if let idx = PANEL_TABS.firstIndex(where: { $0.id == targetTab }) {
                        self.selectTab(index: idx)
                    }
                }
                widgetContainer.addArrangedSubview(card)
            }
            widgetContainer.isHidden = false
            widgetHeightConstraint.constant = 68
        } else {
            widgetContainer.isHidden = true
            widgetHeightConstraint.constant = 0
        }
    }

    /// Interface Size scaling (Raycast v0.66): Compact / Default / Large via ⌘- / ⌘0 / ⌘+
    private func applyInterfaceScale(announce: Bool) {
        let (w, h, searchPt, label): (CGFloat, CGFloat, CGFloat, String) = {
            switch uiScale {
            case 0: return (720, 485, 15.5, "Compact")
            case 2: return (880, 620, 19.5, "Large")
            default: return (780, 540, 17.0, "Default")
            }
        }()
        UserDefaults.standard.set(uiScale, forKey: "PreludeInterfaceScale")
        panel.setContentSize(NSSize(width: w, height: h))
        searchField.font = NSFont.systemFont(ofSize: searchPt, weight: .regular)
        centerPanelOnActiveScreen()
        tableView.reloadData()
        if announce {
            showBanner("Interface Size: \(label)  (⌘- / ⌘0 / ⌘+)", temporary: true)
        }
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
        activeTabIndex = 0
        showNormalTabBar()
        updateTabButtonsUI()
        searchField.placeholderString = PANEL_TABS[0].placeholder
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

    // MARK: - Querying Prelude Server

    func runQuery(_ q: String) {
        querySeq &+= 1
        let seq = querySeq
        let tabId = PANEL_TABS[activeTabIndex].id
        queryQueue.async { [weak self] in
            guard let self = self else { return }
            let resp = self.client.rpc(["op": "query", "q": q, "tab": tabId, "limit": 60])
            DispatchQueue.main.async {
                guard seq == self.querySeq else { return }
                guard let resp = resp, let rawRows = resp["rows"] as? [[String: Any]] else {
                    self.latencyLabel.stringValue = "offline"
                    return
                }
                self.rows = rawRows.compactMap(RowModel.init)
                self.isClipboardScope = resp["is_clipboard"] as? Bool ?? false
                self.isSettingsScope = resp["is_settings"] as? Bool ?? false
                if let rawCounts = resp["counts"] as? [String: Any] {
                    var parsedCounts: [String: Int] = [:]
                    for (k, v) in rawCounts {
                        if let n = v as? Int { parsedCounts[k] = n }
                    }
                    self.counts = parsedCounts
                    self.updateTabButtonsUI()
                }
                if let rawWidgets = resp["widgets"] as? [[String: Any]] {
                    self.widgets = rawWidgets.compactMap(WidgetModel.init)
                } else {
                    self.widgets = []
                }
                self.updateWidgetsUI()
                if self.isSettingsScope {
                    self.showBanner("Settings · ← / → to adjust, ↵ to toggle or open")
                } else if !self.inActionsMode {
                    self.showNormalTabBar()
                }
                let us = resp["elapsed_us"] as? Double ?? (resp["elapsed_us"] as? Int).map(Double.init) ?? 0
                let ms = us / 1000.0
                self.latencyLabel.stringValue = String(format: "%.2fms", ms)
                self.rebuildDisplayEntries()
                self.tableView.reloadData()
                self.selectFirstSelectableRow()
                self.setPreviewVisible(self.previewOpen || (self.isClipboardScope && !self.rows.isEmpty))
                self.updateFooterAndPreview()
            }
        }
    }

    private func rebuildDisplayEntries() {
        var entries: [DisplayEntry] = []
        if inActionsMode {
            entries = actions.map { .action($0) }
        } else {
            var lastSection: String? = nil
            for (idx, row) in rows.enumerated() {
                if let sec = row.section, sec != lastSection {
                    entries.append(.section(sec))
                    lastSection = sec
                }
                entries.append(.row(row, idx))
            }
        }
        displayEntries = entries
    }

    private func isSelectableEntry(_ idx: Int) -> Bool {
        guard idx >= 0, idx < displayEntries.count else { return false }
        if case .section = displayEntries[idx] { return false }
        return true
    }

    private func selectFirstSelectableRow() {
        if let first = displayEntries.indices.first(where: { isSelectableEntry($0) }) {
            tableView.selectRowIndexes(IndexSet(integer: first), byExtendingSelection: false)
            tableView.scrollRowToVisible(0)
        }
    }

    private func setPreviewVisible(_ show: Bool) {
        let targetWidth: CGFloat = show ? 350 : 0
        if previewWidthConstraint.constant != targetWidth {
            previewWidthConstraint.constant = targetWidth
        }
        previewContainer.isHidden = !show
    }

    private func currentRow() -> RowModel? {
        let idx = tableView.selectedRow
        guard idx >= 0, idx < displayEntries.count else { return nil }
        if case .row(let model, _) = displayEntries[idx] { return model }
        return nil
    }

    private func currentAction() -> ActionModel? {
        let idx = tableView.selectedRow
        guard idx >= 0, idx < displayEntries.count else { return nil }
        if case .action(let act) = displayEntries[idx] { return act }
        return nil
    }

    private func updateFooterAndPreview() {
        if inActionsMode {
            footerPrimaryLabel.stringValue = "↵ Run action"
            footerHintLabel.stringValue = "Esc / ← Back"
            return
        }
        guard let row = currentRow() else {
            footerPrimaryLabel.stringValue = "No matches"
            footerHintLabel.stringValue = "⌘←/→ Tabs  ·  Esc Close"
            return
        }
        footerPrimaryLabel.stringValue = "↵ \(row.primaryLabel)"
        var hints: [String] = []
        if row.kind == "setting", let l = row.settingLeft, let r = row.settingRight {
            hints.append("← \(l)")
            hints.append("→ \(r)")
        } else {
            hints.append("⌘K Actions")
            hints.append("⌘P Preview")
            if row.canReveal { hints.append("⌘↵ Reveal") }
            if row.canTerminal { hints.append("⌘⇧↵ Terminal") }
            hints.append("⌘←/→ Tabs")
        }
        footerHintLabel.stringValue = hints.joined(separator: "  ·  ")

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
                    self.activeTabIndex = 0
                    self.updateTabButtonsUI()
                    self.showNormalTabBar()
                    self.searchField.stringValue = comp
                    self.moveCaretToEnd()
                    self.runQuery(comp)
                    return
                }
                if resp["close"] as? Bool == true {
                    self.hidePanel(restoreFocus: true)
                    return
                }
                if resp["reload"] as? Bool == true {
                    self.inActionsMode = false
                    if let msg = resp["message"] as? String {
                        self.showBanner(msg, temporary: true)
                    } else {
                        self.showNormalTabBar()
                    }
                    self.runQuery(self.searchField.stringValue)
                    return
                }
                if let msg = resp["message"] as? String ?? resp["error"] as? String {
                    self.showBanner(msg, temporary: true)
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
                self.updateWidgetsUI()
                self.showBanner("← Actions for “\(row.title)”")
                self.rebuildDisplayEntries()
                self.tableView.reloadData()
                self.selectFirstSelectableRow()
                self.updateFooterAndPreview()
            }
        }
    }

    private func closeActionsMode() {
        inActionsMode = false
        actionTarget = nil
        showNormalTabBar()
        updateWidgetsUI()
        searchField.stringValue = savedQueryBeforeActions
        rebuildDisplayEntries()
        tableView.reloadData()
        if savedSelectionBeforeActions < displayEntries.count && isSelectableEntry(savedSelectionBeforeActions) {
            tableView.selectRowIndexes(IndexSet(integer: savedSelectionBeforeActions), byExtendingSelection: false)
        } else {
            selectFirstSelectableRow()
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

        // Esc: walk back one level at a time
        if code == UInt16(kVK_Escape) {
            if inActionsMode {
                closeActionsMode()
            } else if previewOpen {
                previewOpen = false
                setPreviewVisible(isClipboardScope && !rows.isEmpty)
            } else if !searchField.stringValue.isEmpty {
                searchField.stringValue = ""
                runQuery("")
            } else if activeTabIndex != 0 {
                selectTab(index: 0)
            } else {
                hidePanel(restoreFocus: true)
            }
            return true
        }

        // Tab switching: ⌘← / ⌘→ or ⌃Tab / ⌃⇧Tab
        if !inActionsMode {
            if mods == .command && code == UInt16(kVK_LeftArrow) {
                selectTab(index: activeTabIndex - 1)
                return true
            }
            if mods == .command && code == UInt16(kVK_RightArrow) {
                selectTab(index: activeTabIndex + 1)
                return true
            }
            if code == UInt16(kVK_Tab) && mods == .control {
                selectTab(index: activeTabIndex + 1)
                return true
            }
            if code == UInt16(kVK_Tab) && mods == [.control, .shift] {
                selectTab(index: activeTabIndex - 1)
                return true
            }
        }

        // Up / Down navigation (skips non-selectable section headers)
        if code == UInt16(kVK_DownArrow) || (mods == .control && (ev.charactersIgnoringModifiers == "n" || ev.charactersIgnoringModifiers == "j")) {
            moveSelection(delta: 1)
            return true
        }
        if code == UInt16(kVK_UpArrow) || (mods == .control && ev.charactersIgnoringModifiers == "p" && inActionsMode) {
            moveSelection(delta: -1)
            return true
        }

        // Tab completion (or cycle tab if no completion)
        if code == UInt16(kVK_Tab) && !inActionsMode {
            if let comp = currentRow()?.completeQuery, !comp.isEmpty {
                searchField.stringValue = comp
                moveCaretToEnd()
                runQuery(comp)
            } else if mods == .shift {
                selectTab(index: activeTabIndex - 1)
            } else {
                selectTab(index: activeTabIndex + 1)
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

        // ⌘+ / ⌘- / ⌘0: Interface Size scaling (Compact / Default / Large)
        if mods == .command {
            if ev.charactersIgnoringModifiers == "=" || ev.charactersIgnoringModifiers == "+" {
                uiScale = min(2, uiScale + 1)
                applyInterfaceScale(announce: true)
                return true
            }
            if ev.charactersIgnoringModifiers == "-" {
                uiScale = max(0, uiScale - 1)
                applyInterfaceScale(announce: true)
                return true
            }
            if ev.charactersIgnoringModifiers == "0" {
                uiScale = 1
                applyInterfaceScale(announce: true)
                return true
            }
        }

        // ⌘1..⌘9: instant jump & execute on the Nth actionable item
        if mods == .command, !inActionsMode, let ch = ev.charactersIgnoringModifiers, let digit = Int(ch), digit >= 1 && digit <= 9 {
            let idx = digit - 1
            if idx < rows.count {
                execute(row: rows[idx], mode: "enter")
            }
            return true
        }

        // Left / Right arrows in Actions mode, Settings, or empty search
        if code == UInt16(kVK_LeftArrow) && mods.isEmpty {
            if inActionsMode {
                closeActionsMode()
                return true
            }
            if isSettingsScope, let row = currentRow(), row.kind == "setting" {
                execute(row: row, mode: "setting_left")
                return true
            }
        }
        if code == UInt16(kVK_RightArrow) && mods.isEmpty {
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
                if let target = actionTarget, let act = currentAction() {
                    execute(row: target, mode: "action", actionId: act.id)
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
        guard !displayEntries.isEmpty else { return }
        var idx = tableView.selectedRow
        if idx < 0 { idx = delta > 0 ? -1 : displayEntries.count }
        while true {
            idx += delta
            if idx < 0 || idx >= displayEntries.count { return }
            if isSelectableEntry(idx) {
                tableView.selectRowIndexes(IndexSet(integer: idx), byExtendingSelection: false)
                tableView.scrollRowToVisible(idx)
                updateFooterAndPreview()
                return
            }
        }
    }

    // MARK: - NSTextFieldDelegate & NSTableView

    func controlTextDidChange(_ obj: Notification) {
        if inActionsMode {
            inActionsMode = false
            showNormalTabBar()
        }
        runQuery(searchField.stringValue)
    }

    func numberOfRows(in tableView: NSTableView) -> Int {
        displayEntries.count
    }

    func tableView(_ tableView: NSTableView, rowViewForRow row: Int) -> NSTableRowView? {
        RoundedSelectionRowView()
    }

    func tableView(_ tableView: NSTableView, shouldSelectRow row: Int) -> Bool {
        isSelectableEntry(row)
    }

    func tableView(_ tableView: NSTableView, heightOfRow row: Int) -> CGFloat {
        let rowH: CGFloat = uiScale == 0 ? 42 : (uiScale == 2 ? 54 : 48)
        guard row < displayEntries.count else { return rowH }
        switch displayEntries[row] {
        case .section: return 26
        case .row: return rowH
        case .action: return rowH - 4
        }
    }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        guard row < displayEntries.count else { return nil }
        switch displayEntries[row] {
        case .section(let title):
            let id = NSUserInterfaceItemIdentifier("SectionCell")
            let cell = (tableView.makeView(withIdentifier: id, owner: self) as? SectionHeaderCellView) ?? {
                let v = SectionHeaderCellView(frame: .zero)
                v.identifier = id
                return v
            }()
            cell.configure(title)
            return cell
        case .row(let model, let actionIdx):
            let id = NSUserInterfaceItemIdentifier("RowCell")
            let cell = (tableView.makeView(withIdentifier: id, owner: self) as? RowCellView) ?? {
                let v = RowCellView(frame: .zero)
                v.identifier = id
                return v
            }()
            cell.configure(row: model, actionIndex: actionIdx)
            return cell
        case .action(let act):
            let id = NSUserInterfaceItemIdentifier("RowCell")
            let cell = (tableView.makeView(withIdentifier: id, owner: self) as? RowCellView) ?? {
                let v = RowCellView(frame: .zero)
                v.identifier = id
                return v
            }()
            cell.configureAction(act)
            return cell
        }
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        updateFooterAndPreview()
    }

    @objc func onDoubleClick() {
        if inActionsMode {
            if let target = actionTarget, let act = currentAction() {
                execute(row: target, mode: "action", actionId: act.id)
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
