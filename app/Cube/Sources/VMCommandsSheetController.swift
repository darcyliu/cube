import Foundation
import AppKit

private class SheetCardView: NSView {
    init() {
        super.init(frame: .zero)
        translatesAutoresizingMaskIntoConstraints = false
        wantsLayer = true
        layer?.cornerRadius = CubeTokens.cardCornerRadius
        layer?.borderWidth = CubeTokens.cardBorderWidth
        layer?.borderColor = CubeTokens.cardBorder.cgColor
        layer?.backgroundColor = CubeTokens.cardBackground.cgColor
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    func updateColors() {
        layer?.borderColor = CubeTokens.cardBorder.cgColor
        layer?.backgroundColor = CubeTokens.cardBackground.cgColor
    }
}

/// Keep the text document as wide as the visible scroll area. NSTextView does
/// not reliably resize its document width from an autoresizing mask alone.
private final class CommandTextScrollView: NSScrollView {
    override func tile() {
        super.tile()
        guard let textView = documentView as? NSTextView else { return }
        let width = contentView.bounds.width
        guard width > 0 else { return }
        textView.setFrameSize(NSSize(width: width, height: textView.frame.height))
        textView.textContainer?.containerSize = NSSize(
            width: width,
            height: CGFloat.greatestFiniteMagnitude
        )
    }
}

class VMCommandsSheetController: NSWindowController, NSWindowDelegate {
    static var current: VMCommandsSheetController?

    private let vm: VMInfo
    private weak var parentSheetWindow: NSWindow?

    private var rootVisualEffect: NSVisualEffectView!
    private var stackView: NSStackView!
    private var bottomBarView: NSView!
    private var commandTextView: NSTextView!
    private var launchButton: NSButton!
    private var displayMode: CubeCommandDisplayMode

    deinit {
        NSWorkspace.shared.notificationCenter.removeObserver(self)
    }

    init(vm: VMInfo, parent: NSWindow? = nil) {
        self.vm = vm
        self.parentSheetWindow = parent
        self.displayMode = vm.loadConfig().vnc == nil ? .native : .vnc

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 700, height: 600),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.title = "\(vm.name) — CLI Commands & Launch Info"
        window.minSize = NSSize(width: 560, height: 420)
        window.center()
        window.isReleasedWhenClosed = false
        super.init(window: window)
        window.delegate = self

        setupUI()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    static func show(for vm: VMInfo, on parentWindow: NSWindow? = nil) {
        if let existing = current {
            if existing.vm.name == vm.name && existing.vm.config == vm.config {
                AppDelegate.ensureRegularActivation()
                existing.window?.makeKeyAndOrderFront(nil)
                NSApp.activate(ignoringOtherApps: true)
                return
            }
            existing.close()
        }
        AppDelegate.ensureRegularActivation()
        let controller = VMCommandsSheetController(vm: vm, parent: nil)
        current = controller
        controller.showWindow(nil)
        controller.window?.center()
        controller.window?.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    override func cancelOperation(_ sender: Any?) {
        doneClicked()
    }

    func windowWillClose(_ notification: Notification) {
        if VMCommandsSheetController.current === self {
            VMCommandsSheetController.current = nil
        }
        let hasOtherWindows = PreferencesWindowController.shared.window?.isVisible == true ||
                              DashboardWindowController.shared.window?.isVisible == true ||
                              (NewVMWindowController.shared?.window?.isVisible == true) ||
                              (VMLogWindowController.shared.window?.isVisible == true)
        if !hasOtherWindows {
            NSApp.setActivationPolicy(.accessory)
        }
    }

    // MARK: - UI Construction (Auto Layout & Frosted Glass)

    private func setupUI() {
        guard let window = window else { return }

        // Use the same opaque system surface as the other macOS 10.15 style
        // windows so labels never inherit a vibrancy cell fill.
        rootVisualEffect = NSVisualEffectView(frame: window.contentView?.bounds ?? NSRect(x: 0, y: 0, width: 620, height: 580))
        rootVisualEffect.material = .windowBackground
        rootVisualEffect.blendingMode = .withinWindow
        rootVisualEffect.state = .active
        rootVisualEffect.autoresizingMask = [.width, .height]
        window.contentView = rootVisualEffect

        // 1. Header Bar: Icon, Name, Subtitle
        let headerView = NSView()
        headerView.translatesAutoresizingMaskIntoConstraints = false
        rootVisualEffect.addSubview(headerView)

        let iconView = NSImageView()
        iconView.translatesAutoresizingMaskIntoConstraints = false
        let cfg = CubeSymbolConfiguration(pointSize: 24, weight: .regular)
        if let img = cubeSymbol(systemSymbolName: "terminal.fill", accessibilityDescription: nil)?.withSymbolConfiguration(cfg) {
            iconView.image = img
            iconView.contentTintColor = CubeTokens.accent
        }
        headerView.addSubview(iconView)

        let titleLabel = CubeTextField.label( vm.name)
        titleLabel.translatesAutoresizingMaskIntoConstraints = false
        titleLabel.font = NSFont.systemFont(ofSize: 18, weight: .bold)
        titleLabel.textColor = CubeTokens.primaryText
        headerView.addSubview(titleLabel)

        let subtitleLabel = CubeTextField.label( "CLI Execution & Automation Commands")
        subtitleLabel.translatesAutoresizingMaskIntoConstraints = false
        subtitleLabel.font = NSFont.systemFont(ofSize: 11.5, weight: .regular)
        subtitleLabel.textColor = CubeTokens.secondaryText
        headerView.addSubview(subtitleLabel)

        let sepHeader = NSBox()
        sepHeader.translatesAutoresizingMaskIntoConstraints = false
        sepHeader.boxType = .custom
        sepHeader.borderWidth = 0
        sepHeader.fillColor = CubeTokens.separatorColor
        headerView.addSubview(sepHeader)

        // 2. Bottom Bar with Done Button
        bottomBarView = NSView()
        bottomBarView.translatesAutoresizingMaskIntoConstraints = false
        bottomBarView.wantsLayer = true
        bottomBarView.layer?.backgroundColor = CubeTokens.statusBarBackground.cgColor
        rootVisualEffect.addSubview(bottomBarView)

        let sepBottom = NSBox()
        sepBottom.translatesAutoresizingMaskIntoConstraints = false
        sepBottom.boxType = .custom
        sepBottom.borderWidth = 0
        sepBottom.fillColor = CubeTokens.separatorColor
        bottomBarView.addSubview(sepBottom)

        let doneButton = NSButton(title: "Done", target: self, action: #selector(doneClicked))
        doneButton.translatesAutoresizingMaskIntoConstraints = false
        doneButton.bezelStyle = .rounded
        doneButton.keyEquivalent = "\r"
        doneButton.font = NSFont.systemFont(ofSize: 12, weight: .semibold)
        bottomBarView.addSubview(doneButton)

        // 3. Middle Scroll View for Cards
        let scrollView = NSScrollView()
        scrollView.translatesAutoresizingMaskIntoConstraints = false
        scrollView.drawsBackground = false
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        rootVisualEffect.addSubview(scrollView)

        let scrollContentView = NSView()
        scrollContentView.translatesAutoresizingMaskIntoConstraints = false
        scrollView.documentView = scrollContentView

        stackView = NSStackView()
        stackView.translatesAutoresizingMaskIntoConstraints = false
        stackView.orientation = .vertical
        stackView.alignment = .leading
        stackView.distribution = .fill
        stackView.spacing = 14
        scrollContentView.addSubview(stackView)

        NSLayoutConstraint.activate([
            // Header Layout
            headerView.topAnchor.constraint(equalTo: rootVisualEffect.topAnchor),
            headerView.leadingAnchor.constraint(equalTo: rootVisualEffect.leadingAnchor),
            headerView.trailingAnchor.constraint(equalTo: rootVisualEffect.trailingAnchor),
            headerView.heightAnchor.constraint(equalToConstant: 74),

            iconView.leadingAnchor.constraint(equalTo: headerView.leadingAnchor, constant: 22),
            iconView.topAnchor.constraint(equalTo: headerView.topAnchor, constant: 22),
            iconView.widthAnchor.constraint(equalToConstant: 30),
            iconView.heightAnchor.constraint(equalToConstant: 30),

            titleLabel.leadingAnchor.constraint(equalTo: iconView.trailingAnchor, constant: 12),
            titleLabel.topAnchor.constraint(equalTo: headerView.topAnchor, constant: 18),
            titleLabel.trailingAnchor.constraint(equalTo: headerView.trailingAnchor, constant: -20),

            subtitleLabel.leadingAnchor.constraint(equalTo: titleLabel.leadingAnchor),
            subtitleLabel.topAnchor.constraint(equalTo: titleLabel.bottomAnchor, constant: 2),
            subtitleLabel.trailingAnchor.constraint(equalTo: headerView.trailingAnchor, constant: -20),

            sepHeader.leadingAnchor.constraint(equalTo: headerView.leadingAnchor),
            sepHeader.trailingAnchor.constraint(equalTo: headerView.trailingAnchor),
            sepHeader.bottomAnchor.constraint(equalTo: headerView.bottomAnchor),
            sepHeader.heightAnchor.constraint(equalToConstant: 1),

            // Bottom Bar Layout
            bottomBarView.leadingAnchor.constraint(equalTo: rootVisualEffect.leadingAnchor),
            bottomBarView.trailingAnchor.constraint(equalTo: rootVisualEffect.trailingAnchor),
            bottomBarView.bottomAnchor.constraint(equalTo: rootVisualEffect.bottomAnchor),
            bottomBarView.heightAnchor.constraint(equalToConstant: 50),

            sepBottom.leadingAnchor.constraint(equalTo: bottomBarView.leadingAnchor),
            sepBottom.trailingAnchor.constraint(equalTo: bottomBarView.trailingAnchor),
            sepBottom.topAnchor.constraint(equalTo: bottomBarView.topAnchor),
            sepBottom.heightAnchor.constraint(equalToConstant: 1),

            doneButton.trailingAnchor.constraint(equalTo: bottomBarView.trailingAnchor, constant: -20),
            doneButton.centerYAnchor.constraint(equalTo: bottomBarView.centerYAnchor),
            doneButton.widthAnchor.constraint(equalToConstant: 80),

            // Middle Scroll View Layout
            scrollView.topAnchor.constraint(equalTo: headerView.bottomAnchor),
            scrollView.leadingAnchor.constraint(equalTo: rootVisualEffect.leadingAnchor),
            scrollView.trailingAnchor.constraint(equalTo: rootVisualEffect.trailingAnchor),
            scrollView.bottomAnchor.constraint(equalTo: bottomBarView.topAnchor),

            scrollContentView.topAnchor.constraint(equalTo: scrollView.contentView.topAnchor),
            scrollContentView.leadingAnchor.constraint(equalTo: scrollView.contentView.leadingAnchor),
            scrollContentView.trailingAnchor.constraint(equalTo: scrollView.contentView.trailingAnchor),
            scrollContentView.bottomAnchor.constraint(equalTo: scrollView.contentView.bottomAnchor),
            scrollContentView.widthAnchor.constraint(equalTo: scrollView.contentView.widthAnchor),

            stackView.topAnchor.constraint(equalTo: scrollContentView.topAnchor, constant: 14),
            stackView.leadingAnchor.constraint(equalTo: scrollContentView.leadingAnchor, constant: 20),
            stackView.trailingAnchor.constraint(equalTo: scrollContentView.trailingAnchor, constant: -20),
            stackView.bottomAnchor.constraint(equalTo: scrollContentView.bottomAnchor, constant: -16)
        ])

        // Build Cards
        buildCubectlCard()
        buildCubeEngineCard()
        buildStorageCard()

        // Accessibility Listeners
        NSWorkspace.shared.notificationCenter.addObserver(
            self,
            selector: #selector(accessibilityDisplayOptionsDidChange),
            name: NSWorkspace.accessibilityDisplayOptionsDidChangeNotification,
            object: nil
        )
        updateAccessibilityPreferences()
    }

    // MARK: - Card Construction Helpers

    private func addCardHeader(title: String, to card: NSView) -> NSLayoutYAxisAnchor {
        let label = CubeTextField.label( title.uppercased())
        label.translatesAutoresizingMaskIntoConstraints = false
        label.font = CubeTokens.sectionHeaderFont
        label.textColor = CubeTokens.secondaryText
        card.addSubview(label)

        let sep = NSBox()
        sep.translatesAutoresizingMaskIntoConstraints = false
        sep.boxType = .custom
        sep.borderWidth = 0
        sep.fillColor = CubeTokens.separatorColor
        card.addSubview(sep)

        NSLayoutConstraint.activate([
            label.topAnchor.constraint(equalTo: card.topAnchor, constant: 12),
            label.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 14),
            label.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -14),

            sep.topAnchor.constraint(equalTo: label.bottomAnchor, constant: 8),
            sep.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 14),
            sep.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -14),
            sep.heightAnchor.constraint(equalToConstant: 1)
        ])

        return sep.bottomAnchor
    }

    private func addCommandRow(label: String, command: String, in card: NSView, topAnchor: NSLayoutYAxisAnchor) -> NSLayoutYAxisAnchor {
        let rowView = NSView()
        rowView.translatesAutoresizingMaskIntoConstraints = false
        card.addSubview(rowView)

        let lbl = CubeTextField.label( label)
        lbl.translatesAutoresizingMaskIntoConstraints = false
        lbl.font = CubeTokens.bodyLabelFont
        lbl.textColor = CubeTokens.secondaryText
        lbl.alignment = .right
        rowView.addSubview(lbl)

        let cmdBox = CubeTextField.label( command)
        cmdBox.translatesAutoresizingMaskIntoConstraints = false
        cmdBox.font = CubeTokens.bodyValueFont
        cmdBox.textColor = CubeTokens.primaryText
        cmdBox.lineBreakMode = .byTruncatingTail
        rowView.addSubview(cmdBox)

        let copyBtn = NSButton(title: "Copy", target: self, action: #selector(copyCommandClicked(_:)))
        copyBtn.translatesAutoresizingMaskIntoConstraints = false
        copyBtn.bezelStyle = .rounded
        copyBtn.controlSize = .small
        copyBtn.font = NSFont.systemFont(ofSize: 11)
        copyBtn.toolTip = "Copy: \(command)"
        rowView.addSubview(copyBtn)

        NSLayoutConstraint.activate([
            rowView.topAnchor.constraint(equalTo: topAnchor, constant: 8),
            rowView.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 14),
            rowView.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -14),
            rowView.heightAnchor.constraint(equalToConstant: 24),

            lbl.leadingAnchor.constraint(equalTo: rowView.leadingAnchor),
            lbl.centerYAnchor.constraint(equalTo: rowView.centerYAnchor),
            lbl.widthAnchor.constraint(equalToConstant: 120),

            cmdBox.leadingAnchor.constraint(equalTo: lbl.trailingAnchor, constant: 12),
            cmdBox.centerYAnchor.constraint(equalTo: rowView.centerYAnchor),
            cmdBox.trailingAnchor.constraint(lessThanOrEqualTo: copyBtn.leadingAnchor, constant: -8),

            copyBtn.trailingAnchor.constraint(equalTo: rowView.trailingAnchor),
            copyBtn.centerYAnchor.constraint(equalTo: rowView.centerYAnchor),
            copyBtn.widthAnchor.constraint(equalToConstant: 62)
        ])

        return rowView.bottomAnchor
    }

    private func addPathRow(label: String, path: String, in card: NSView, topAnchor: NSLayoutYAxisAnchor) -> NSLayoutYAxisAnchor {
        let rowView = NSView()
        rowView.translatesAutoresizingMaskIntoConstraints = false
        card.addSubview(rowView)

        let lbl = CubeTextField.label( label)
        lbl.translatesAutoresizingMaskIntoConstraints = false
        lbl.font = CubeTokens.bodyLabelFont
        lbl.textColor = CubeTokens.secondaryText
        lbl.alignment = .right
        rowView.addSubview(lbl)

        let pathBox = CubeTextField.label( path)
        pathBox.translatesAutoresizingMaskIntoConstraints = false
        pathBox.font = NSFont.systemFont(ofSize: 11, weight: .regular)
        pathBox.textColor = CubeTokens.primaryText
        pathBox.lineBreakMode = .byTruncatingMiddle
        pathBox.toolTip = path
        rowView.addSubview(pathBox)

        let revealBtn = NSButton(title: "Reveal", target: self, action: #selector(revealPathClicked(_:)))
        revealBtn.translatesAutoresizingMaskIntoConstraints = false
        revealBtn.bezelStyle = .rounded
        revealBtn.controlSize = .small
        revealBtn.font = NSFont.systemFont(ofSize: 11)
        revealBtn.toolTip = "Reveal in Finder: \(path)"
        rowView.addSubview(revealBtn)

        NSLayoutConstraint.activate([
            rowView.topAnchor.constraint(equalTo: topAnchor, constant: 8),
            rowView.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 14),
            rowView.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -14),
            rowView.heightAnchor.constraint(equalToConstant: 24),

            lbl.leadingAnchor.constraint(equalTo: rowView.leadingAnchor),
            lbl.centerYAnchor.constraint(equalTo: rowView.centerYAnchor),
            lbl.widthAnchor.constraint(equalToConstant: 120),

            pathBox.leadingAnchor.constraint(equalTo: lbl.trailingAnchor, constant: 12),
            pathBox.centerYAnchor.constraint(equalTo: rowView.centerYAnchor),
            pathBox.trailingAnchor.constraint(lessThanOrEqualTo: revealBtn.leadingAnchor, constant: -8),

            revealBtn.trailingAnchor.constraint(equalTo: rowView.trailingAnchor),
            revealBtn.centerYAnchor.constraint(equalTo: rowView.centerYAnchor),
            revealBtn.widthAnchor.constraint(equalToConstant: 62)
        ])

        return rowView.bottomAnchor
    }

    // MARK: - Card 1: cubectl Daemon Commands

    private func buildCubectlCard() {
        let card = SheetCardView()
        stackView.addArrangedSubview(card)
        card.widthAnchor.constraint(equalTo: stackView.widthAnchor).isActive = true

        var lastAnchor = addCardHeader(title: "Cubectl Manager Commands", to: card)
        lastAnchor = addCommandRow(label: "Start VM:", command: "cubectl start \(vm.name)", in: card, topAnchor: lastAnchor)
        lastAnchor = addCommandRow(label: "Connect via SSH:", command: "cubectl ssh \(vm.name)", in: card, topAnchor: lastAnchor)
        lastAnchor = addCommandRow(label: "Query Status:", command: "cubectl status \(vm.name)", in: card, topAnchor: lastAnchor)
        lastAnchor = addCommandRow(label: "Stop VM:", command: "cubectl stop \(vm.name)", in: card, topAnchor: lastAnchor)

        card.bottomAnchor.constraint(equalTo: lastAnchor, constant: 14).isActive = true
    }

    // MARK: - Card 2: Direct Hypervisor Engine Command (cube)

    private func buildCubeEngineCard() {
        let card = SheetCardView()
        stackView.addArrangedSubview(card)
        card.widthAnchor.constraint(equalTo: stackView.widthAnchor).isActive = true

        let headerAnchor = addCardHeader(title: "Direct Hypervisor Engine Command (Cube)", to: card)

        let c2Sub = CubeTextField.label( "Run directly via Intel Hypervisor.framework without the VM manager:")
        c2Sub.translatesAutoresizingMaskIntoConstraints = false
        c2Sub.font = NSFont.systemFont(ofSize: 11, weight: .regular)
        c2Sub.textColor = CubeTokens.tertiaryText
        card.addSubview(c2Sub)

        let displayLabel = CubeTextField.label( "Display:")
        displayLabel.translatesAutoresizingMaskIntoConstraints = false
        displayLabel.font = CubeTokens.bodyLabelFont
        displayLabel.textColor = CubeTokens.secondaryText
        card.addSubview(displayLabel)

        let displayControl = NSSegmentedControl(
            labels: ["VNC", "Native"],
            trackingMode: .selectOne,
            target: self,
            action: #selector(displayModeChanged(_:))
        )
        displayControl.translatesAutoresizingMaskIntoConstraints = false
        displayControl.selectedSegment = displayMode == .vnc ? 0 : 1
        displayControl.toolTip = "Choose one graphical frontend for the generated command"
        card.addSubview(displayControl)

        let cubeCmd = vm.generateCubeCommand(displayMode: displayMode)
        let cmdScrollView = CommandTextScrollView()
        cmdScrollView.translatesAutoresizingMaskIntoConstraints = false
        cmdScrollView.borderType = .lineBorder
        cmdScrollView.backgroundColor = .clear
        cmdScrollView.drawsBackground = false
        cmdScrollView.hasVerticalScroller = true
        cmdScrollView.autohidesScrollers = true
        card.addSubview(cmdScrollView)

        // NSTextView created with the zero-size initializer can remain a
        // zero-size scroll view document, so the generated command is there
        // but invisible. Give it a real document frame and let it track the
        // scroll view's width as the window resizes.
        commandTextView = NSTextView(frame: NSRect(x: 0, y: 0, width: 500, height: 80))
        commandTextView.string = cubeCmd
        commandTextView.minSize = NSSize(width: 0, height: 0)
        commandTextView.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude,
                                         height: CGFloat.greatestFiniteMagnitude)
        commandTextView.font = NSFont.monospacedSystemFont(ofSize: 10.5, weight: .regular)
        commandTextView.textColor = .labelColor
        commandTextView.backgroundColor = .clear
        commandTextView.drawsBackground = false
        commandTextView.isEditable = false
        commandTextView.isSelectable = true
        commandTextView.isVerticallyResizable = true
        commandTextView.isHorizontallyResizable = false
        commandTextView.autoresizingMask = [.width]
        commandTextView.textContainer?.widthTracksTextView = true
        commandTextView.textContainer?.containerSize = NSSize(
            width: 500,
            height: CGFloat.greatestFiniteMagnitude
        )
        let wrappingStyle = NSMutableParagraphStyle()
        wrappingStyle.lineBreakMode = .byCharWrapping
        commandTextView.defaultParagraphStyle = wrappingStyle
        commandTextView.textContainerInset = NSSize(width: 8, height: 6)
        cmdScrollView.documentView = commandTextView

        let copyEngineBtn = NSButton(title: "Copy Direct Command", target: self, action: #selector(copyEngineClicked(_:)))
        copyEngineBtn.translatesAutoresizingMaskIntoConstraints = false
        copyEngineBtn.bezelStyle = .rounded
        copyEngineBtn.controlSize = .small
        copyEngineBtn.font = NSFont.systemFont(ofSize: 11)
        card.addSubview(copyEngineBtn)

        launchButton = NSButton(title: launchButtonTitle(), target: self, action: #selector(launchSelectedDisplay(_:)))
        launchButton.translatesAutoresizingMaskIntoConstraints = false
        launchButton.bezelStyle = .rounded
        launchButton.controlSize = .small
        launchButton.font = NSFont.systemFont(ofSize: 11, weight: .medium)
        launchButton.isEnabled = !vm.isRunning
        launchButton.toolTip = vm.isRunning ? "Stop the VM before launching it again" : "Start this managed VM using the selected display frontend"
        card.addSubview(launchButton)

        NSLayoutConstraint.activate([
            c2Sub.topAnchor.constraint(equalTo: headerAnchor, constant: 8),
            c2Sub.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 14),
            c2Sub.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -14),

            displayLabel.topAnchor.constraint(equalTo: c2Sub.bottomAnchor, constant: 8),
            displayLabel.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 14),
            displayLabel.centerYAnchor.constraint(equalTo: displayControl.centerYAnchor),

            displayControl.topAnchor.constraint(equalTo: c2Sub.bottomAnchor, constant: 6),
            displayControl.leadingAnchor.constraint(equalTo: displayLabel.trailingAnchor, constant: 8),
            displayControl.widthAnchor.constraint(equalToConstant: 150),

            cmdScrollView.topAnchor.constraint(equalTo: displayControl.bottomAnchor, constant: 8),
            cmdScrollView.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 14),
            cmdScrollView.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -14),
            cmdScrollView.heightAnchor.constraint(equalToConstant: 80),

            copyEngineBtn.topAnchor.constraint(equalTo: cmdScrollView.bottomAnchor, constant: 8),
            copyEngineBtn.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -14),
            copyEngineBtn.heightAnchor.constraint(equalToConstant: 24),
            copyEngineBtn.bottomAnchor.constraint(equalTo: card.bottomAnchor, constant: -14),

            launchButton.centerYAnchor.constraint(equalTo: copyEngineBtn.centerYAnchor),
            launchButton.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 14),
            launchButton.heightAnchor.constraint(equalToConstant: 24),
        ])
    }

    // MARK: - Card 3: Storage Locations

    private func buildStorageCard() {
        let card = SheetCardView()
        stackView.addArrangedSubview(card)
        card.widthAnchor.constraint(equalTo: stackView.widthAnchor).isActive = true

        var lastAnchor = addCardHeader(title: "Storage & File Locations", to: card)

        let configPath = vm.config ?? "\(VMManager.shared.vmsDirectory)/\(vm.name)/\(vm.name).json"
        let statePath = "\(NSHomeDirectory())/.local/state/cube/\(vm.name)"

        lastAnchor = addPathRow(label: "Config File:", path: configPath, in: card, topAnchor: lastAnchor)
        lastAnchor = addPathRow(label: "Runtime State:", path: statePath, in: card, topAnchor: lastAnchor)

        card.bottomAnchor.constraint(equalTo: lastAnchor, constant: 14).isActive = true
    }

    // MARK: - Actions

    @objc private func copyCommandClicked(_ sender: NSButton) {
        if let tooltip = sender.toolTip, tooltip.hasPrefix("Copy: ") {
            let cmd = String(tooltip.dropFirst(6))
            let pb = NSPasteboard.general
            pb.clearContents()
            pb.setString(cmd, forType: .string)
            CubeTokens.animateCopyFeedback(button: sender)
        }
    }

    @objc private func copyEngineClicked(_ sender: NSButton) {
        let cubeCmd = vm.generateCubeCommand(displayMode: displayMode)
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(cubeCmd, forType: .string)
        CubeTokens.animateCopyFeedback(
            button: sender,
            temporaryTitle: "Copied! ✓",
            temporaryIcon: "checkmark",
            originalTitle: "Copy Direct Command",
            originalIcon: "doc.on.doc",
            duration: 1.2
        )
    }

    @objc private func displayModeChanged(_ sender: NSSegmentedControl) {
        displayMode = sender.selectedSegment == 0 ? .vnc : .native
        commandTextView.string = vm.generateCubeCommand(displayMode: displayMode)
        commandTextView.needsDisplay = true
        launchButton.title = launchButtonTitle()
    }

    private func launchButtonTitle() -> String {
        displayMode == .native ? "Start with Native Display" : "Start with VNC"
    }

    @objc private func launchSelectedDisplay(_ sender: NSButton) {
        sender.isEnabled = false
        let originalTitle = launchButtonTitle()
        let mode = displayMode
        sender.title = "Starting…"
        VMManager.shared.startVM(name: vm.name, displayMode: mode) { [weak self, weak sender] success, error in
            guard let self = self else { return }
            sender?.title = originalTitle
            sender?.isEnabled = !success
            if !success {
                let alert = NSAlert()
                alert.messageText = "Failed to Start VM"
                alert.informativeText = error ?? "Unknown error"
                alert.alertStyle = .critical
                alert.beginSheetModal(for: self.window!)
            } else if mode == .vnc {
                VMManager.shared.refreshVMs { vms in
                    if let running = vms.first(where: { $0.name == self.vm.name }) {
                        VMManager.shared.openVNC(for: running)
                    }
                }
            }
        }
    }

    @objc private func revealPathClicked(_ sender: NSButton) {
        if let tooltip = sender.toolTip, tooltip.hasPrefix("Reveal in Finder: ") {
            let path = String(tooltip.dropFirst(18))
            if FileManager.default.fileExists(atPath: path) {
                NSWorkspace.shared.selectFile(path, inFileViewerRootedAtPath: "")
            } else {
                let parentDir = URL(fileURLWithPath: path).deletingLastPathComponent().path
                NSWorkspace.shared.selectFile(nil, inFileViewerRootedAtPath: parentDir)
            }
        }
    }

    @objc private func doneClicked() {
        if let parent = parentSheetWindow, parent.attachedSheet == window {
            parent.endSheet(window!, returnCode: .OK)
        } else {
            window?.close()
        }
        if VMCommandsSheetController.current === self {
            VMCommandsSheetController.current = nil
        }
    }

    // MARK: - Accessibility Adaptations

    @objc private func accessibilityDisplayOptionsDidChange(_ notification: Notification) {
        updateAccessibilityPreferences()
    }

    private func updateAccessibilityPreferences() {
        guard let window = self.window else { return }

        window.isOpaque = true
        window.backgroundColor = .windowBackgroundColor

        rootVisualEffect.material = .windowBackground
        rootVisualEffect.blendingMode = .withinWindow
        rootVisualEffect.state = .active

        bottomBarView.layer?.backgroundColor = CubeTokens.statusBarBackground.cgColor

        refreshCardLayers(in: window.contentView)
        window.contentView?.needsDisplay = true
    }

    private func refreshCardLayers(in view: NSView?) {
        guard let view = view else { return }
        if let card = view as? SheetCardView {
            card.updateColors()
        }
        for sub in view.subviews {
            refreshCardLayers(in: sub)
        }
    }
}
