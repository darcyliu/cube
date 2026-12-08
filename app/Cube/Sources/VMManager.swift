import Foundation
import AppKit
import Security
import Darwin
import CryptoKit

struct VMInfo: Decodable {
    let name: String
    let state: String
    let pid: Int?
    let started: Double?
    let ip: String?
    let ssh_port: Int?
    let vnc: String?
    let config: String?
    let os: String?

    var isRunning: Bool {
        return state.lowercased() == "running"
    }
}

struct VMShareConfig {
    var tag: String
    var path: String
    var read_only: Bool
}

struct CreateVMOptions {
    var name: String
    var osVersion: String // "14.4", "15.1", or "custom"
    var customIsoPath: String?
    var isUnattended: Bool
    var desktop: String?
    var cpus: Int
    var ramMB: Int
    var diskSizeGB: Int
    var password: String
    var netMode: String // "vmnet-proxy", "vmnet", "bridge", or "none"
    var sshPort: Int?
    var vncPort: Int?
    var destinationDir: String?
    var sharePath: String?
    var shareTag: String?
    var shareReadOnly: Bool = false
    var shareTransport: String = "9p"
    var memPrealloc: Bool = false
    var gpuMode: String = "virtio"
}

class VMManager {
    static let shared = VMManager()

    private(set) var vms: [VMInfo] = []
    private var isRefreshing = false
    private var refreshCompletions: [([VMInfo]) -> Void] = []

    var vmsDirectory: String {
        get {
            let home = NSHomeDirectory()
            let settingsUrl = URL(fileURLWithPath: "\(home)/.local/state/cube/settings.json")
            if let data = try? Data(contentsOf: settingsUrl),
               let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let dir = json["vms_dir"] as? String, !dir.trimmingCharacters(in: .whitespaces).isEmpty {
                return (dir as NSString).expandingTildeInPath
            }
            if let env = ProcessInfo.processInfo.environment["CUBE_VMS_DIR"], !env.isEmpty {
                return (env as NSString).expandingTildeInPath
            }
            return "\(home)/Cube"
        }
        set {
            let home = NSHomeDirectory()
            let stateDir = URL(fileURLWithPath: "\(home)/.local/state/cube")
            try? FileManager.default.createDirectory(at: stateDir, withIntermediateDirectories: true)
            let settingsUrl = stateDir.appendingPathComponent("settings.json")
            var json: [String: Any] = [:]
            if let data = try? Data(contentsOf: settingsUrl),
               let existing = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                json = existing
            }
            let trimmed = newValue.trimmingCharacters(in: .whitespacesAndNewlines)
            if trimmed.isEmpty || trimmed == "\(home)/Cube" || trimmed == "~/Cube" {
                json.removeValue(forKey: "vms_dir")
            } else {
                json["vms_dir"] = (trimmed as NSString).expandingTildeInPath
            }
            if let data = try? JSONSerialization.data(withJSONObject: json, options: [.prettyPrinted]) {
                try? data.write(to: settingsUrl)
            }
        }
    }

    struct TerminalAppInfo {
        let name: String
        let path: String
        let bundleId: String?
    }

    var preferredTerminalApp: String {
        get {
            let home = NSHomeDirectory()
            let settingsUrl = URL(fileURLWithPath: "\(home)/.local/state/cube/settings.json")
            if let data = try? Data(contentsOf: settingsUrl),
               let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let term = json["terminal_app"] as? String, !term.trimmingCharacters(in: .whitespaces).isEmpty {
                return term
            }
            return "Terminal"
        }
        set {
            let home = NSHomeDirectory()
            let stateDir = URL(fileURLWithPath: "\(home)/.local/state/cube")
            try? FileManager.default.createDirectory(at: stateDir, withIntermediateDirectories: true)
            let settingsUrl = stateDir.appendingPathComponent("settings.json")
            var json: [String: Any] = [:]
            if let data = try? Data(contentsOf: settingsUrl),
               let existing = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                json = existing
            }
            let trimmed = newValue.trimmingCharacters(in: .whitespacesAndNewlines)
            if trimmed.isEmpty || trimmed == "Terminal" || trimmed == "/System/Applications/Utilities/Terminal.app" {
                json.removeValue(forKey: "terminal_app")
            } else {
                json["terminal_app"] = trimmed
            }
            if let data = try? JSONSerialization.data(withJSONObject: json, options: [.prettyPrinted]) {
                try? data.write(to: settingsUrl)
            }
        }
    }

    func detectAvailableTerminalApps() -> [TerminalAppInfo] {
        let candidates: [(name: String, paths: [String], bundleId: String)] = [
            ("Terminal", ["/System/Applications/Utilities/Terminal.app"], "com.apple.Terminal"),
            ("iTerm2", ["/Applications/iTerm.app", "\(NSHomeDirectory())/Applications/iTerm.app"], "com.googlecode.iterm2"),
            ("Ghostty", ["/Applications/Ghostty.app", "\(NSHomeDirectory())/Applications/Ghostty.app"], "com.mitchellh.ghostty"),
            ("Warp", ["/Applications/Warp.app", "\(NSHomeDirectory())/Applications/Warp.app"], "dev.warp.Warp-Stable"),
            ("Alacritty", ["/Applications/Alacritty.app", "\(NSHomeDirectory())/Applications/Alacritty.app"], "org.alacritty"),
            ("Kitty", ["/Applications/kitty.app", "\(NSHomeDirectory())/Applications/kitty.app"], "net.kovidgoyal.kitty")
        ]

        var results: [TerminalAppInfo] = []
        for cand in candidates {
            if let existing = cand.paths.first(where: { FileManager.default.fileExists(atPath: $0) }) {
                results.append(TerminalAppInfo(name: cand.name, path: existing, bundleId: cand.bundleId))
            } else if let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: cand.bundleId) {
                results.append(TerminalAppInfo(name: cand.name, path: url.path, bundleId: cand.bundleId))
            }
        }
        return results
    }

    func resolveTerminalAppURL() -> URL {
        let pref = preferredTerminalApp
        if pref.hasPrefix("/") && FileManager.default.fileExists(atPath: pref) {
            return URL(fileURLWithPath: pref)
        }
        let available = detectAvailableTerminalApps()
        if let found = available.first(where: { $0.name.lowercased() == pref.lowercased() || $0.path == pref }) {
            return URL(fileURLWithPath: found.path)
        }
        return URL(fileURLWithPath: "/System/Applications/Utilities/Terminal.app")
    }

    func hasNetworkingEntitlement() -> Bool {
        // 1. Check embedded helper bundle
        let helperUrl = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/cube.app")
        if FileManager.default.fileExists(atPath: helperUrl.path) {
            var staticCode: SecStaticCode?
            if SecStaticCodeCreateWithPath(helperUrl as CFURL, [], &staticCode) == errSecSuccess, let sCode = staticCode {
                var info: CFDictionary?
                if SecCodeCopySigningInformation(sCode, SecCSFlags(rawValue: kSecCSSigningInformation), &info) == errSecSuccess,
                   let dict = info as? [String: Any],
                   let entitlements = dict["entitlements-dict"] as? [String: Any],
                   (entitlements["com.apple.vm.networking"] as? Bool) == true {
                    return true
                }
            }
        }

        // 2. Check main app bundle
        let mainAppUrl = Bundle.main.bundleURL
        var staticCode: SecStaticCode?
        if SecStaticCodeCreateWithPath(mainAppUrl as CFURL, [], &staticCode) == errSecSuccess, let sCode = staticCode {
            var info: CFDictionary?
            if SecCodeCopySigningInformation(sCode, SecCSFlags(rawValue: kSecCSSigningInformation), &info) == errSecSuccess,
               let dict = info as? [String: Any],
               let entitlements = dict["entitlements-dict"] as? [String: Any],
               (entitlements["com.apple.vm.networking"] as? Bool) == true {
                return true
            }
        }

        return false
    }

    func findCubectlBinary() -> String? {
        // 1. Check embedded in app bundle
        let bundlePath = Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS/cubectl").path
        if FileManager.default.isExecutableFile(atPath: bundlePath) {
            return bundlePath
        }
        // 2. Check build output directory relative to app
        let devPath = Bundle.main.bundleURL.deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("target/debug/cubectl").path
        if FileManager.default.isExecutableFile(atPath: devPath) {
            return devPath
        }
        // 3. Current working directory
        let localPath = "target/debug/cubectl"
        if FileManager.default.isExecutableFile(atPath: localPath) {
            return localPath
        }
        // 4. PATH lookup
        let usrLocal = "/usr/local/bin/cubectl"
        if FileManager.default.isExecutableFile(atPath: usrLocal) {
            return usrLocal
        }
        return nil
    }

    func refreshVMs(completion: (([VMInfo]) -> Void)? = nil) {
        guard !isRefreshing else {
            if let completion = completion { refreshCompletions.append(completion) }
            return
        }
        guard let bin = findCubectlBinary() else {
            finishRefresh(completion: completion)
            return
        }

        isRefreshing = true
        DispatchQueue.global(qos: .userInitiated).async {
            let proc = Process()
            proc.executableURL = URL(fileURLWithPath: bin)
            proc.arguments = ["list", "--json"]
            proc.environment = ProcessInfo.processInfo.environment.merging(
                ["CUBE_VMS_DIR": self.vmsDirectory]) { _, new in new }

            let pipe = Pipe()
            proc.standardOutput = pipe
            proc.standardError = FileHandle.standardError

            do {
                let data = try Self.captureOutput(of: proc, pipe: pipe)
                if proc.terminationStatus == 0, let decoded = try? JSONDecoder().decode([VMInfo].self, from: data) {
                    DispatchQueue.main.async {
                        self.vms = decoded
                        self.finishRefresh(completion: completion)
                    }
                    return
                }
            } catch {
                print("[VMManager] Error listing VMs: \(error)")
            }

            DispatchQueue.main.async {
                self.finishRefresh(completion: completion)
            }
        }
    }

    /// The caller must merge stderr into this pipe or direct it to a non-pipe sink.
    static func captureOutput(of process: Process, pipe: Pipe) throws -> Data {
        try process.run()
        // Drain while the helper runs: waiting first can fill the pipe.
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        return data
    }

    private func finishRefresh(completion: (([VMInfo]) -> Void)?) {
        isRefreshing = false
        let callbacks = refreshCompletions
        refreshCompletions.removeAll()
        completion?(vms)
        // Requests made during a scan may follow a VM mutation. Give them one
        // fresh scan, shared by all waiters, without scheduling polling timers.
        if !callbacks.isEmpty {
            refreshVMs { snapshot in
                for callback in callbacks { callback(snapshot) }
            }
        }
    }

    func startVM(name: String, displayMode: CubeCommandDisplayMode? = nil,
                 completion: @escaping (Bool, String?) -> Void) {
        let vm = vms.first(where: { $0.name == name })
        let netMode = getVMNetMode(vm: vm, name: name)
        let startArguments: [String]
        if let vm = vm {
            startArguments = vm.managedStartArguments(displayMode: displayMode)
        } else if displayMode == .native {
            startArguments = ["start", name, "--gui", "native", "--display", "1280x720"]
        } else if displayMode == .vnc {
            startArguments = ["start", name, "--vnc", "127.0.0.1:5901", "--display", "1280x720"]
        } else {
            startArguments = ["start", name]
        }

        let launch = { [weak self] in
            self?.runCubectl(startArguments) { success, output in
                self?.refreshVMs()
                completion(success, output)
            }
        }

        if netMode == "vmnet-proxy" && !ServiceManager.shared.isRunning {
            DispatchQueue.main.async {
                let alert = NSAlert()
                alert.messageText = "Network Service is Stopped"
                alert.informativeText = "VM '\(name)' uses Shared Proxy networking (vmnet-proxy), but the Cube network service is currently stopped. Would you like to start it?"
                alert.addButton(withTitle: "Start Service & Launch")
                alert.addButton(withTitle: "Launch Anyway")
                alert.addButton(withTitle: "Cancel")
                alert.alertStyle = .warning

                let response = alert.runModal()
                if response == .alertFirstButtonReturn {
                    ServiceManager.shared.startService { _, _ in
                        launch()
                    }
                } else if response == .alertSecondButtonReturn {
                    launch()
                } else {
                    completion(false, "Startup cancelled.")
                }
            }
        } else {
            launch()
        }
    }

    private func getVMNetMode(vm: VMInfo?, name: String) -> String {
        var configUrl: URL? = nil
        if let configPath = vm?.config, FileManager.default.fileExists(atPath: configPath) {
            configUrl = URL(fileURLWithPath: configPath)
        } else {
            let candidate1 = URL(fileURLWithPath: "\(vmsDirectory)/\(name)/\(name).json")
            if FileManager.default.fileExists(atPath: candidate1.path) {
                configUrl = candidate1
            } else {
                let home = NSHomeDirectory()
                let candidateCube = URL(fileURLWithPath: "\(home)/Cube/\(name)/\(name).json")
                if FileManager.default.fileExists(atPath: candidateCube.path) {
                    configUrl = candidateCube
                } else {
                    let candidateVMs = URL(fileURLWithPath: "\(home)/VMs/\(name)/\(name).json")
                    if FileManager.default.fileExists(atPath: candidateVMs.path) {
                        configUrl = candidateVMs
                    }
                }
            }
        }

        guard let url = configUrl,
              let data = try? Data(contentsOf: url),
              let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let net = json["network"] as? [String: Any],
              let mode = net["mode"] as? String else {
            return "vmnet-proxy"
        }
        return mode
    }

    func stopVM(name: String, completion: @escaping (Bool, String?) -> Void) {
        runCubectl(["stop", name]) { success, output in
            self.refreshVMs()
            completion(success, output)
        }
    }

    func deleteVM(name: String, completion: @escaping (Bool, String?) -> Void) {
        runCubectl(["delete", name, "--force"]) { success, output in
            self.refreshVMs()
            completion(success, output)
        }
    }

    func createVM(options: CreateVMOptions,
                  progressHandler: @escaping (String) -> Void,
                  completion: @escaping (Bool, String?) -> Void) {
        guard let bin = findCubectlBinary() else {
            completion(false, "Cannot find cubectl binary. Run 'make all' first.")
            return
        }

        let args = createArguments(options: options)

        let launch = {
            DispatchQueue.global(qos: .userInitiated).async {
                let proc = Process()
                proc.executableURL = URL(fileURLWithPath: bin)
                proc.arguments = args
                proc.environment = ProcessInfo.processInfo.environment.merging(
                    ["CUBE_VMS_DIR": self.vmsDirectory]) { _, new in new }

                let pipe = Pipe()
                proc.standardOutput = pipe
                proc.standardError = pipe
                let outputLock = NSLock()
                var processOutput = ""

                pipe.fileHandleForReading.readabilityHandler = { handle in
                    let chunk = handle.availableData
                    if !chunk.isEmpty {
                        let text = String(decoding: chunk, as: UTF8.self)
                        outputLock.lock()
                        processOutput += text
                        outputLock.unlock()
                        DispatchQueue.main.async {
                            progressHandler(text)
                        }
                    }
                }

                do {
                    try proc.run()
                    proc.waitUntilExit()
                    pipe.fileHandleForReading.readabilityHandler = nil
                    let remaining = pipe.fileHandleForReading.readDataToEndOfFile()
                    if !remaining.isEmpty {
                        let text = String(decoding: remaining, as: UTF8.self)
                        outputLock.lock()
                        processOutput += text
                        outputLock.unlock()
                        DispatchQueue.main.async {
                            progressHandler(text)
                        }
                    }

                    let success = (proc.terminationStatus == 0)
                    outputLock.lock()
                    let capturedOutput = processOutput.trimmingCharacters(in: .whitespacesAndNewlines)
                    outputLock.unlock()
                    DispatchQueue.main.async {
                        self.refreshVMs { _ in
                            completion(success, success ? nil : (capturedOutput.isEmpty
                                ? "Process exited with code \(proc.terminationStatus)"
                                : capturedOutput))
                        }
                    }
                } catch {
                    pipe.fileHandleForReading.readabilityHandler = nil
                    DispatchQueue.main.async {
                        completion(false, error.localizedDescription)
                    }
                }
            }
        }

        // The unattended installer boots with networking disabled. Do not
        // require or start vmnet here; startVM checks the configured network
        // mode and prompts for the proxy only when the guest is launched.
        launch()
    }

    func createArguments(options: CreateVMOptions) -> [String] {
        var args = ["create", options.name]

        if let dest = options.destinationDir, !dest.isEmpty {
            args.extend(["--dest", dest])
        }

        if options.osVersion == "custom", let iso = options.customIsoPath, !iso.isEmpty {
            args.extend(["--iso", iso, "--version", "custom"])
        } else {
            args.extend(["--version", options.osVersion])
        }

        if options.isUnattended {
            args.append("--unattended")
            args.extend(["--password", options.password])
        }
        if let desktop = options.desktop {
            args.extend(["--desktop", desktop, "--desktop-user", "cube",
                         "--desktop-password", options.password,
                         "--display", "1280x800"])
        }

        args.extend(["--cpus", String(options.cpus)])
        args.extend(["--ram", String(options.ramMB)])
        args.extend(["--disk", "rootfs.img:\(options.diskSizeGB)G"])
        args.extend(["--gpu", options.gpuMode])

        args.extend(["--net", options.netMode])

        if let ssh = options.sshPort {
            args.extend(["--ssh-port", String(ssh)])
        }
        if let vnc = options.vncPort {
            args.extend(["--vnc", "127.0.0.1:\(vnc)"])
        }

        if let sharePath = options.sharePath, !sharePath.isEmpty {
            let tag = (options.shareTag?.trimmingCharacters(in: .whitespaces).isEmpty == false) ? options.shareTag! : "shared"
            args.extend(["--share-transport", options.shareTransport])
            if options.shareReadOnly {
                args.extend(["--share", tag, sharePath])
            } else {
                args.extend(["--share-rw", tag, sharePath])
            }
        }

        if options.memPrealloc {
            args.append("--mem-prealloc")
        }
        return args
    }

    func updateShares(for vmName: String, shares: [VMShareConfig], completion: @escaping (Bool, String?) -> Void) {
        guard let vm = vms.first(where: { $0.name == vmName }) else {
            completion(false, "Virtual machine not found.")
            return
        }
        if vm.isRunning {
            completion(false, "Cannot modify shared folders while the VM is running. Stop the VM first.")
            return
        }
        let configPath = vm.config ?? "\(vmsDirectory)/\(vmName)/\(vmName).json"
        guard let data = try? Data(contentsOf: URL(fileURLWithPath: configPath)),
              var json = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else {
            completion(false, "Failed to read VM configuration file.")
            return
        }
        if json["share_transport"] as? String == "virtiofs",
           shares.contains(where: { !$0.read_only }) {
            completion(false, "VirtIO-FS exports are read-only. Choose 9P to enable guest writes.")
            return
        }

        let sharesDicts = shares.map { ["tag": $0.tag, "path": $0.path, "read_only": $0.read_only] }
        json["shares"] = sharesDicts

        do {
            let updatedData = try JSONSerialization.data(withJSONObject: json, options: [.prettyPrinted, .sortedKeys])
            try updatedData.write(to: URL(fileURLWithPath: configPath), options: .atomic)
            refreshVMs()
            completion(true, nil)
        } catch {
            completion(false, "Failed to write updated configuration: \(error.localizedDescription)")
        }
    }

    func updateHardware(for vmName: String,
                        cpus: Int,
                        ramMB: Int,
                        gpuMode: String,
                        networkMode: String,
                        completion: @escaping (Bool, String?) -> Void) {
        guard let vm = vms.first(where: { $0.name == vmName }) else {
            completion(false, "Virtual machine not found.")
            return
        }
        guard !vm.isRunning else {
            completion(false, "Stop the VM before changing its hardware settings.")
            return
        }
        guard (1...16).contains(cpus), (128...64512).contains(ramMB) else {
            completion(false, "CPU count must be 1–16 and RAM must be 128–64512 MB.")
            return
        }
        guard ["simple", "virtio", "none"].contains(gpuMode) else {
            completion(false, "Choose a supported display device.")
            return
        }
        guard ["none", "mock", "vmnet-proxy", "vmnet", "bridge"].contains(networkMode)
                || networkMode.hasPrefix("bridge:") else {
            completion(false, "Choose a supported network mode.")
            return
        }

        let configPath = vm.config ?? "\(vmsDirectory)/\(vmName)/\(vmName).json"
        guard let data = try? Data(contentsOf: URL(fileURLWithPath: configPath)),
              var json = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else {
            completion(false, "Failed to read VM configuration file.")
            return
        }
        guard (json["boot"] as? [String: Any])?["mode"] as? String == "uefi" else {
            completion(false, "Hardware editing currently requires UEFI boot mode.")
            return
        }

        var network = json["network"] as? [String: Any] ?? [:]
        network["mode"] = networkMode
        json["network"] = network
        json["cpus"] = cpus
        json["ram_mb"] = ramMB
        json["gpu"] = gpuMode

        do {
            let updatedData = try JSONSerialization.data(withJSONObject: json, options: [.prettyPrinted, .sortedKeys])
            try updatedData.write(to: URL(fileURLWithPath: configPath), options: .atomic)
            refreshVMs()
            completion(true, nil)
        } catch {
            completion(false, "Failed to write updated configuration: \(error.localizedDescription)")
        }
    }

    private func runCubectl(_ args: [String], completion: @escaping (Bool, String?) -> Void) {
        guard let bin = findCubectlBinary() else {
            completion(false, "cubectl not found")
            return
        }
        DispatchQueue.global(qos: .userInitiated).async {
            let proc = Process()
            proc.executableURL = URL(fileURLWithPath: bin)
            proc.arguments = args
            proc.environment = ProcessInfo.processInfo.environment.merging(
                ["CUBE_VMS_DIR": self.vmsDirectory]) { _, new in new }

            let pipe = Pipe()
            proc.standardOutput = pipe
            proc.standardError = pipe

            do {
                let data = try Self.captureOutput(of: proc, pipe: pipe)
                let output = String(data: data, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines)
                let success = proc.terminationStatus == 0
                DispatchQueue.main.async {
                    completion(success, output)
                }
            } catch {
                DispatchQueue.main.async {
                    completion(false, error.localizedDescription)
                }
            }
        }
    }

    func openTerminalSSH(for vm: VMInfo) {
        if !vm.isRunning {
            let alert = NSAlert()
            alert.messageText = "Virtual Machine Not Running"
            alert.informativeText = "Virtual Machine '\(vm.name)' is currently stopped. Would you like to start it now?"
            alert.alertStyle = .informational
            alert.addButton(withTitle: "Start and Connect")
            alert.addButton(withTitle: "Cancel")
            if alert.runModal() == .alertFirstButtonReturn {
                startVM(name: vm.name) { [weak self] success, err in
                    if success {
                        // Wait a brief moment for daemon socket setup before launching SSH terminal
                        DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) {
                            self?.refreshVMs { updatedVMs in
                                if let running = updatedVMs.first(where: { $0.name == vm.name }) {
                                    self?.openTerminalSSH(for: running)
                                }
                            }
                        }
                    } else if let e = err {
                        let errAlert = NSAlert()
                        errAlert.messageText = "Failed to Start VM"
                        errAlert.informativeText = e
                        errAlert.alertStyle = .critical
                        errAlert.runModal()
                    }
                }
            }
            return
        }

        let cfg = vm.loadConfig()
        let port: Int
        let host: String

        if let p = vm.ssh_port ?? cfg.sshPort {
            port = p
            host = "127.0.0.1"
        } else if let ip = vm.ip, !ip.isEmpty {
            port = 22
            host = ip
        } else {
            // Default port forward fallback
            port = 2222
            host = "127.0.0.1"
        }

        let home = NSHomeDirectory()
        let appSupport = "\(home)/Library/Application Support/cube"
        try? FileManager.default.createDirectory(atPath: appSupport, withIntermediateDirectories: true)
        let scriptPath = "\(appSupport)/ssh-\(vm.name).command"
        let scriptContent = """
        #!/bin/bash
        clear
        echo "=================================================="
        echo "  Connecting to \(vm.name) via SSH"
        echo "  Target: root@\(host) (Port \(port))"
        echo "=================================================="
        echo ""

        ATTEMPT=1
        while true; do
            ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o GlobalKnownHostsFile=/dev/null -o ConnectTimeout=3 -p \(port) root@\(host)
            EXIT_CODE=$?
            if [ $EXIT_CODE -eq 0 ] || [ $EXIT_CODE -eq 130 ]; then
                break
            fi
            echo ""
            echo "[!] Connection failed (code $EXIT_CODE). VM may still be booting or initializing SSH."
            echo "    Retrying in 2 seconds (Attempt #$ATTEMPT, press Ctrl+C to cancel)..."
            echo ""
            ATTEMPT=$((ATTEMPT + 1))
            sleep 2
        done
        """
        try? scriptContent.write(toFile: scriptPath, atomically: true, encoding: .utf8)
        let permissions = [FileAttributeKey.posixPermissions: 0o755]
        try? FileManager.default.setAttributes(permissions, ofItemAtPath: scriptPath)

        let scriptUrl = URL(fileURLWithPath: scriptPath)
        let termAppUrl = resolveTerminalAppURL()

        // Opening a .command document makes Terminal pass its path to the
        // login shell during startup. Interactive shell prompts (for example
        // oh-my-zsh's update prompt) can consume the first character of that
        // path. Ask Terminal to run the script in an already initialized
        // session instead, and bypass shell startup files for the command.
        if Bundle(url: termAppUrl)?.bundleIdentifier == "com.apple.Terminal" {
            let quotedPath = "'" + scriptPath.replacingOccurrences(of: "'", with: "'\\''") + "'"
            let command = "exec /bin/bash --noprofile --norc \(quotedPath)"
            let appleScriptCommand = command
                .replacingOccurrences(of: "\\", with: "\\\\")
                .replacingOccurrences(of: "\"", with: "\\\"")
            let proc = Process()
            proc.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
            proc.arguments = [
                "-e", "tell application id \"com.apple.Terminal\" to activate",
                "-e", "tell application id \"com.apple.Terminal\" to do script \"\(appleScriptCommand)\""
            ]
            do {
                try proc.run()
                return
            } catch {
                // Fall through to LaunchServices for unusual Terminal setups.
            }
        }

        let config = NSWorkspace.OpenConfiguration()
        NSWorkspace.shared.open([scriptUrl], withApplicationAt: termAppUrl, configuration: config) { _, error in
            if error != nil {
                let proc = Process()
                proc.executableURL = URL(fileURLWithPath: "/usr/bin/open")
                proc.arguments = ["-a", termAppUrl.path, scriptPath]
                do {
                    try proc.run()
                } catch {
                    // Fallback to default Terminal if custom terminal fails
                    let fallbackProc = Process()
                    fallbackProc.executableURL = URL(fileURLWithPath: "/usr/bin/open")
                    fallbackProc.arguments = ["-a", "Terminal", scriptPath]
                    try? fallbackProc.run()
                }
            }
        }
    }

    func openVNC(for vm: VMInfo) {
        if !vm.isRunning {
            let alert = NSAlert()
            alert.messageText = "Virtual Machine Not Running"
            alert.informativeText = "Virtual Machine '\(vm.name)' is currently stopped. Please start the VM first to open its display."
            alert.alertStyle = .informational
            alert.runModal()
            return
        }

        let cfg = vm.loadConfig()
        guard let vnc = vm.vnc ?? cfg.vnc,
              let viewerAddress = VMInfo.tigerVNCAddress(for: vnc) else {
            let alert = NSAlert()
            alert.messageText = "No VNC Display"
            alert.informativeText = "Virtual Machine '\(vm.name)' does not have a VNC display configured."
            alert.alertStyle = .informational
            alert.runModal()
            return
        }

        let candidates = [
            "/Applications/TigerVNC.app/Contents/MacOS/vncviewer",
            "\(NSHomeDirectory())/Applications/TigerVNC.app/Contents/MacOS/vncviewer",
            "/opt/homebrew/bin/vncviewer",
            "/usr/local/bin/vncviewer"
        ]
        if let viewer = candidates.first(where: { FileManager.default.isExecutableFile(atPath: $0) }) {
            let process = Process()
            process.executableURL = URL(fileURLWithPath: viewer)
            process.arguments = [viewerAddress]
            do {
                try process.run()
                return
            } catch {
                showVNCViewerAlert(vm: vm, detail: "TigerVNC could not be launched: \(error.localizedDescription)")
                return
            }
        }

        showVNCViewerAlert(vm: vm, detail: nil)
    }

    private func showVNCViewerAlert(vm: VMInfo, detail: String?) {
        let alert = NSAlert()
        alert.messageText = "Compatible VNC Viewer Required"
        var message = "macOS Screen Sharing requires password authentication that Cube's loopback-only VNC server does not provide. Install TigerVNC, or stop '\(vm.name)' and start it with Native Display."
        if let detail = detail { message += "\n\n\(detail)" }
        alert.informativeText = message
        alert.alertStyle = .informational
        alert.addButton(withTitle: "Copy Install Command")
        alert.addButton(withTitle: "Cancel")
        if alert.runModal() == .alertFirstButtonReturn {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString("brew install --cask tigervnc", forType: .string)
        }
    }

    // MARK: - Smart Port Auto-Allocation

    func isPortAvailable(port: Int) -> Bool {
        guard port > 0 && port <= 65535 else { return false }
        let socketFD = socket(AF_INET, SOCK_STREAM, 0)
        if socketFD == -1 {
            return false
        }
        defer { close(socketFD) }

        var reuse: Int32 = 1
        setsockopt(socketFD, SOL_SOCKET, SO_REUSEADDR, &reuse, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = in_port_t(UInt16(port).bigEndian)
        addr.sin_addr.s_addr = inet_addr("127.0.0.1")

        let bindResult = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(socketFD, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        return bindResult == 0
    }

    private func parseVNCPort(from string: String) -> Int? {
        let clean = string.trimmingCharacters(in: .whitespacesAndNewlines)
        if let colonIdx = clean.lastIndex(of: ":") {
            let portStr = String(clean[clean.index(after: colonIdx)...])
            if let val = Int(portStr) {
                return val < 100 ? (5900 + val) : val
            }
        } else if let val = Int(clean) {
            return val < 100 ? (5900 + val) : val
        }
        return nil
    }

    func collectAllocatedPorts() -> (ssh: Set<Int>, vnc: Set<Int>) {
        var usedSSH = Set<Int>()
        var usedVNC = Set<Int>()

        for vm in vms {
            let cfg = vm.loadConfig()
            if let p = vm.ssh_port ?? cfg.sshPort {
                usedSSH.insert(p)
            }
            if let vncStr = vm.vnc ?? cfg.vnc, let p = parseVNCPort(from: vncStr) {
                usedVNC.insert(p)
            }
        }

        let vmsDir = URL(fileURLWithPath: vmsDirectory)
        if let entries = try? FileManager.default.contentsOfDirectory(at: vmsDir, includingPropertiesForKeys: nil) {
            for entry in entries {
                let jsonFile = entry.appendingPathComponent("\(entry.lastPathComponent).json")
                if FileManager.default.fileExists(atPath: jsonFile.path),
                   let data = try? Data(contentsOf: jsonFile),
                   let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                    if let net = json["network"] as? [String: Any], let sp = net["ssh_port"] as? Int {
                        usedSSH.insert(sp)
                    }
                    if let vnc = json["vnc"] as? [String: Any], let bind = vnc["bind"] as? String, let p = parseVNCPort(from: bind) {
                        usedVNC.insert(p)
                    }
                }
            }
        }

        return (usedSSH, usedVNC)
    }

    func nextAvailableSSHPort(startingAt: Int = 2222) -> Int {
        let (usedSSH, _) = collectAllocatedPorts()
        var port = max(1, startingAt)
        let maxProbe = min(65535, port + 500)
        while port <= maxProbe {
            if !usedSSH.contains(port) && isPortAvailable(port: port) {
                return port
            }
            port += 1
        }
        // Fallback: pick the first port not configured in any VM
        var fallback = max(1, startingAt)
        while fallback <= 65535 {
            if !usedSSH.contains(fallback) {
                return fallback
            }
            fallback += 1
        }
        return startingAt
    }

    func nextAvailableVNCPort(startingAt: Int = 5901) -> Int {
        let (_, usedVNC) = collectAllocatedPorts()
        var port = max(1, startingAt)
        let maxProbe = min(65535, port + 500)
        while port <= maxProbe {
            if !usedVNC.contains(port) && isPortAvailable(port: port) {
                return port
            }
            port += 1
        }
        // Fallback: pick the first port not configured in any VM
        var fallback = max(1, startingAt)
        while fallback <= 65535 {
            if !usedVNC.contains(fallback) {
                return fallback
            }
            fallback += 1
        }
        return startingAt
    }
}

struct DetailedVMDisk {
    var path: String
    var cow: Bool = false
    var readOnly: Bool = false
}

struct DetailedVMConfig {
    var os: String?
    var cpus: Int = 2
    var ramMB: Int = 2048
    var bootMode: String = "uefi"
    var firmware: String?
    var kernel: String?
    var multiuser: Bool = true
    var modules: [String] = []
    var root: String?
    var bootargs: String?
    var disks: [DetailedVMDisk] = []
    var netMode: String = "vmnet-proxy"
    var mac: String?
    var sshPort: Int?
    var forwards: [String] = []
    var vnc: String?
    var display: String?
    var efiVars: String?
    var shares: [VMShareConfig] = []
    var shareTransport: String = "9p"
    var noReboot: Bool = false
    var memPrealloc: Bool = false
    var gpuMode: String = "simple"

    var diskPath: String? {
        return disks.first?.path
    }
}

enum CubeCommandDisplayMode {
    case vnc
    case native
}

extension VMInfo {
    static func tigerVNCAddress(for bind: String) -> String? {
        let host: String
        let portText: String
        if bind.hasPrefix("[") {
            guard let closing = bind.firstIndex(of: "]"),
                  bind.index(after: closing) < bind.endIndex,
                  bind[bind.index(after: closing)] == ":" else { return nil }
            host = String(bind[...closing])
            portText = String(bind[bind.index(closing, offsetBy: 2)...])
        } else {
            guard let separator = bind.lastIndex(of: ":") else { return nil }
            host = String(bind[..<separator])
            portText = String(bind[bind.index(after: separator)...])
        }
        guard !host.isEmpty, let port = Int(portText), (1...65535).contains(port) else { return nil }
        return "\(host)::\(port)"
    }

    static func deriveMacAddress(name: String) -> String {
        let digest = SHA256.hash(data: Data(name.utf8))
        let bytes = Array(digest.prefix(4))
        return String(format: "52:54:%02x:%02x:%02x:%02x", bytes[0], bytes[1], bytes[2], bytes[3])
    }

    func loadConfig() -> DetailedVMConfig {
        var cfg = DetailedVMConfig()
        let configPath = self.config ?? "\(VMManager.shared.vmsDirectory)/\(self.name)/\(self.name).json"
        if let data = try? Data(contentsOf: URL(fileURLWithPath: configPath)),
           let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
            if let o = json["os"] as? String { cfg.os = o }
            if let transport = json["share_transport"] as? String { cfg.shareTransport = transport }
            if let c = json["cpus"] as? Int { cfg.cpus = c }
            if let r = json["ram_mb"] as? Int { cfg.ramMB = r }
            if let gpu = json["gpu"] as? String { cfg.gpuMode = gpu }
            if let b = json["boot"] as? [String: Any] {
                if let m = b["mode"] as? String { cfg.bootMode = m }
                if let fw = b["firmware"] as? String { cfg.firmware = fw }
                if let k = b["kernel"] as? String { cfg.kernel = k }
                if let multiuser = b["multiuser"] as? Bool { cfg.multiuser = multiuser }
                if let modules = b["modules"] as? [String] { cfg.modules = modules }
                if let r = b["root"] as? String { cfg.root = r }
                if let args = b["bootargs"] as? String { cfg.bootargs = args }
            }

            // Disks can be [String] (simple) or [[String: Any]] (detailed)
            if let rawDisks = json["disks"] as? [Any] {
                cfg.disks = rawDisks.compactMap { item in
                    if let s = item as? String {
                        return DetailedVMDisk(path: s)
                    } else if let dict = item as? [String: Any], let p = dict["path"] as? String {
                        let cow = dict["cow"] as? Bool ?? false
                        let ro = dict["read_only"] as? Bool ?? false
                        return DetailedVMDisk(path: p, cow: cow, readOnly: ro)
                    }
                    return nil
                }
            }

            // Network
            if let n = json["network"] as? [String: Any] {
                if let m = n["mode"] as? String { cfg.netMode = m }
                if let mc = n["mac"] as? String { cfg.mac = mc }
                if let sp = n["ssh_port"] as? Int { cfg.sshPort = sp }
                if let fws = n["forwards"] as? [String] { cfg.forwards = fws }
            }

            // VNC
            if let v = json["vnc"] as? [String: Any] {
                if let bind = v["bind"] as? String { cfg.vnc = bind }
                if let disp = v["display"] as? String { cfg.display = disp }
            }

            // EFI Vars
            if let ev = json["efi_vars"] as? String {
                cfg.efiVars = ev
            }

            // Shares
            if let sharesList = json["shares"] as? [[String: Any]] {
                cfg.shares = sharesList.compactMap { s in
                    guard let tag = s["tag"] as? String, let p = s["path"] as? String else { return nil }
                    let ro = s["read_only"] as? Bool ?? false
                    return VMShareConfig(tag: tag, path: p, read_only: ro)
                }
            }

            // Flags
            if let nr = json["no_reboot"] as? Bool {
                cfg.noReboot = nr
            }
            if let mp = json["mem_prealloc"] as? Bool {
                cfg.memPrealloc = mp
            }
        }
        return cfg
    }

    private func resolveFirmwarePath(specified: String?, vmDir: String) -> String {
        // 1. If explicit path in config is absolute and exists
        if let s = specified, s.hasPrefix("/") && FileManager.default.fileExists(atPath: s) {
            return s
        }

        // 2. If relative to VM directory
        if let s = specified, !s.isEmpty {
            let candidate = "\(vmDir)/\(s)"
            if FileManager.default.fileExists(atPath: candidate) {
                return candidate
            }
        }

        // 3. Common VM-local paths
        let localCandidates = [
            "\(vmDir)/firmware/OVMF_CODE.fd",
            "\(vmDir)/OVMF_CODE.fd"
        ]
        for c in localCandidates {
            if FileManager.default.fileExists(atPath: c) {
                return c
            }
        }

        // 4. Running App bundle Resources
        if let res = Bundle.main.resourcePath {
            let inBundle = "\(res)/firmware/OVMF_CODE.fd"
            if FileManager.default.fileExists(atPath: inBundle) {
                return inBundle
            }
        }

        // 5. Installed /Applications/Cube.app Resources
        let standardAppFw = "/Applications/Cube.app/Contents/Resources/firmware/OVMF_CODE.fd"
        if FileManager.default.fileExists(atPath: standardAppFw) {
            return standardAppFw
        }

        // 6. User share: ~/.local/share/cube/firmware/OVMF_CODE.fd
        let home = NSHomeDirectory()
        let userShare = "\(home)/.local/share/cube/firmware/OVMF_CODE.fd"
        if FileManager.default.fileExists(atPath: userShare) {
            return userShare
        }

        // 7. Check relative to cube binary location if known
        if let cubeBin = ServiceManager.shared.findCubeBinary() {
            var curr = URL(fileURLWithPath: cubeBin)
            for _ in 0..<6 {
                curr = curr.deletingLastPathComponent()
                let candRes = curr.appendingPathComponent("Resources/firmware/OVMF_CODE.fd").path
                if FileManager.default.fileExists(atPath: candRes) {
                    return candRes
                }
                let candFw = curr.appendingPathComponent("firmware/OVMF_CODE.fd").path
                if FileManager.default.fileExists(atPath: candFw) {
                    return candFw
                }
            }
        }

        // 8. If config specified a path, make it absolute under vmDir
        if let s = specified, !s.isEmpty {
            return s.hasPrefix("/") ? s : "\(vmDir)/\(s)"
        }

        // Fallback to absolute path under vmDir
        return "\(vmDir)/firmware/OVMF_CODE.fd"
    }

    private func resolveKernelPath(specified: String?, vmDir: String) -> String {
        if let s = specified, s.hasPrefix("/") && FileManager.default.fileExists(atPath: s) {
            return s
        }

        if let s = specified, !s.isEmpty {
            let candidate = "\(vmDir)/\(s)"
            if FileManager.default.fileExists(atPath: candidate) {
                return candidate
            }
        }

        let localCandidates = [
            "\(vmDir)/kernel",
            "\(vmDir)/boot/kernel/kernel",
            "\(vmDir)/boot/kernel"
        ]
        for c in localCandidates {
            if FileManager.default.fileExists(atPath: c) {
                return c
            }
        }

        if let s = specified, !s.isEmpty {
            return s.hasPrefix("/") ? s : "\(vmDir)/\(s)"
        }
        return "\(vmDir)/boot/kernel/kernel"
    }

    func managedStartArguments(displayMode: CubeCommandDisplayMode? = nil) -> [String] {
        var arguments = ["start", name]
        guard let displayMode = displayMode else { return arguments }

        let cfg = loadConfig()
        switch displayMode {
        case .native:
            arguments.append(contentsOf: ["--gui", "native"])
        case .vnc:
            arguments.append(contentsOf: ["--vnc", cfg.vnc ?? "127.0.0.1:5901"])
        }
        arguments.append(contentsOf: ["--display", cfg.display ?? "1280x720"])
        return arguments
    }

    func generateCubeCommand(displayMode: CubeCommandDisplayMode? = nil) -> String {
        let cfg = self.loadConfig()
        var parts: [String] = ["cube"]

        let configPath = self.config ?? "\(VMManager.shared.vmsDirectory)/\(self.name)/\(self.name).json"
        let vmDir = URL(fileURLWithPath: configPath).deletingLastPathComponent().path
        let stateDir = "\(NSHomeDirectory())/.local/state/cube/\(self.name)"

        // 1. Boot mode
        if cfg.bootMode == "uefi" {
            let fwPath = resolveFirmwarePath(specified: cfg.firmware, vmDir: vmDir)
            parts.append(contentsOf: ["--uefi", fwPath])
        } else if cfg.bootMode == "freebsd" {
            let kernelPath = resolveKernelPath(specified: cfg.kernel, vmDir: vmDir)
            parts.append(contentsOf: ["--freebsd", kernelPath])
            if cfg.multiuser {
                parts.append("--multiuser")
            }
            if let root = cfg.root, !root.isEmpty {
                parts.append(contentsOf: ["--root", root])
            }
            if let bootargs = cfg.bootargs, !bootargs.isEmpty {
                parts.append(contentsOf: ["--bootargs", bootargs])
            }
        }

        for module in cfg.modules {
            let path = (module as NSString).expandingTildeInPath
            parts.append(contentsOf: ["--module", path.hasPrefix("/") ? path : "\(vmDir)/\(path)"])
        }

        // 2. RAM & vCPUs
        parts.append(contentsOf: ["--ram", "\(cfg.ramMB)"])
        parts.append(contentsOf: ["--cpus", "\(cfg.cpus)"])
        parts.append(contentsOf: ["--gpu", cfg.gpuMode])

        // 3. Disks
        for d in cfg.disks {
            let fullDisk = d.path.hasPrefix("/") ? d.path : "\(vmDir)/\(d.path)"
            var arg = fullDisk
            if d.cow {
                arg += ",cow"
            } else if d.readOnly {
                arg += ",ro"
            }
            parts.append(contentsOf: ["--disk", arg])
        }

        // 4. Network
        parts.append(contentsOf: ["--net", cfg.netMode])
        if cfg.netMode != "none" {
            let mac = cfg.mac ?? VMInfo.deriveMacAddress(name: self.name)
            parts.append(contentsOf: ["--mac", mac])
        }

        if let port = cfg.sshPort, cfg.netMode != "none" {
            parts.append(contentsOf: ["--ssh-port", "\(port)"])
        }

        for rule in cfg.forwards {
            parts.append(contentsOf: ["--forward", rule])
        }

        // 5. Graphical frontend. An explicit command-sheet choice always emits
        // exactly one frontend; nil preserves the saved configuration behavior.
        let display = cfg.display ?? "1280x720"
        if let displayMode = displayMode {
            switch displayMode {
            case .vnc:
                parts.append(contentsOf: ["--vnc", cfg.vnc ?? "127.0.0.1:5901"])
                parts.append(contentsOf: ["--display", display])
            case .native:
                parts.append(contentsOf: ["--gui", "native", "--display", display])
            }
        } else if let vnc = cfg.vnc {
            parts.append(contentsOf: ["--vnc", vnc])
            if let configuredDisplay = cfg.display {
                parts.append(contentsOf: ["--display", configuredDisplay])
            }
        }

        // 6. Shares
        for share in cfg.shares {
            let flag = share.read_only ? "--share" : "--share-rw"
            parts.append(contentsOf: [flag, share.tag, share.path])
        }

        // 7. EFI vars & serial log
        if cfg.bootMode == "uefi" {
            let efiPath: String
            if let ev = cfg.efiVars, !ev.isEmpty {
                efiPath = ev.hasPrefix("/") ? ev : "\(vmDir)/\(ev)"
            } else {
                efiPath = "\(stateDir)/efi-vars.fd"
            }
            parts.append(contentsOf: ["--efi-vars", efiPath])
        }

        let serialLog = "\(stateDir)/console.log"
        parts.append(contentsOf: ["--serial-log", serialLog])

        // 8. Flags
        let hasAttachedIso = cfg.disks.contains(where: {
            let p = $0.path.lowercased()
            return p.hasSuffix(".iso") || ($0.readOnly && p.contains(".iso"))
        })
        if cfg.noReboot || hasAttachedIso {
            parts.append("--no-reboot")
        }

        if cfg.memPrealloc {
            parts.append("--mem-prealloc")
        }

        return parts.map { $0.shellEscaped }
            .joined(separator: " ")
    }
}

private let safeShellCharacterSet = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_.-/:,=+@%")

extension String {
    var shellEscaped: String {
        if !self.isEmpty && self.unicodeScalars.allSatisfy({ safeShellCharacterSet.contains($0) }) {
            return self
        }
        return "'" + self.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }
}

private extension Array {
    mutating func extend(_ elements: [Element]) {
        self.append(contentsOf: elements)
    }
}
