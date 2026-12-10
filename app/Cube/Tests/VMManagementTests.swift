import Foundation

@main
struct VMManagementTests {
    static func checkHardwareEditing(in directory: URL) throws {
        let url = directory.appendingPathComponent("hardware.json")
        let config: [String: Any] = [
            "name": "sample", "boot": ["mode": "linux", "kernel": "Image"],
            "network": ["ssh_port": 2222], "disks": ["system.img"], "custom": true
        ]
        try JSONSerialization.data(withJSONObject: config).write(to: url)
        func guest(_ state: String) -> VMInfo {
            VMInfo(name: "sample", state: state, pid: nil, started: nil, ip: nil,
                   ssh_port: nil, vnc: nil, config: url.path, os: nil)
        }
        let vm = guest("stopped")
        func endpoint(_ port: Int?, _ ip: String?) -> (host: String, port: Int)? {
            VMInfo(name: "sample", state: "running", pid: nil, started: nil, ip: ip,
                   ssh_port: port, vnc: nil, config: url.path, os: nil).sshEndpoint
        }
        precondition(vm.sshEndpoint == nil && endpoint(nil, nil) == nil)
        precondition(endpoint(nil, "0.0.0.0") == nil)
        precondition(endpoint(nil, "192.168.64.3")! == ("192.168.64.3", 22))
        precondition(endpoint(2223, "192.168.64.3")! == ("127.0.0.1", 2223))
        let initial = vm.loadConfig()
        precondition(initial.cpus == 1 && initial.ramMB == 1024 && initial.netMode == "none")
        try vm.saveHardware(cpus: 3, ramMB: 3072, gpuMode: "virtio", networkMode: "bridge:en1")
        let saved = vm.loadConfig()
        precondition(saved.cpus == 3 && saved.ramMB == 3072 && saved.gpuMode == "virtio")
        precondition(saved.netMode == "bridge:en1" && saved.sshPort == 2222)
        precondition(saved.kernel == "Image" && saved.diskPath == "system.img")
        let updated = try Data(contentsOf: url)
        var json = try JSONSerialization.jsonObject(with: updated) as! [String: Any]
        precondition(json["custom"] as? Bool == true)
        json["vnc"] = ["bind": "127.0.0.1:5901"]
        let original = try JSONSerialization.data(withJSONObject: json)
        try original.write(to: url)
        for (state, cpus, ram, gpu) in [("running", 2, 512, "simple"), ("stopped", 17, 512, "simple"),
                                         ("stopped", 1, 127, "simple"), ("stopped", 1, 512, "none")] {
            do {
                try guest(state).saveHardware(cpus: cpus, ramMB: ram, gpuMode: gpu, networkMode: "none")
                preconditionFailure("Invalid hardware edit succeeded")
            } catch {}
            precondition(tryData(url) == original)
        }
    }

    static func main() throws {
        let fm = FileManager.default
        let dir = fm.temporaryDirectory.appendingPathComponent("cube-management-\(UUID().uuidString)")
        try fm.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: dir) }

        let outputProcess = Process()
        outputProcess.executableURL = URL(fileURLWithPath: "/bin/sh")
        outputProcess.arguments = ["-c", "head -c 262144 /dev/zero; head -c 262144 /dev/zero >&2"]
        let outputPipe = Pipe()
        outputProcess.standardOutput = outputPipe
        outputProcess.standardError = outputPipe
        let captured = try VMManager.captureOutput(of: outputProcess, pipe: outputPipe)
        precondition(captured.count == 524288 && outputProcess.terminationStatus == 0,
                     "Large helper output must drain without blocking the child")

        let logURL = dir.appendingPathComponent("large.log")
        let logLimit = VMLogWindowController.maximumLogBytes
        try Data(repeating: 65, count: logLimit * 4).write(to: logURL)
        let tail = try VMLogWindowController.readLogTail(path: logURL.path, fileSize: UInt64(logLimit * 4), visibleOffset: 0)
        precondition(tail.omitted && tail.text.utf8.count == logLimit)
        let clearedTail = try VMLogWindowController.readLogTail(path: logURL.path, fileSize: UInt64(logLimit * 4), visibleOffset: UInt64(logLimit * 4 - 5))
        precondition(!clearedTail.omitted && clearedTail.text == "AAAAA")
        try Data("old\nnew\n".utf8).write(to: logURL)
        let shortTail = try VMLogWindowController.readLogTail(path: logURL.path, fileSize: 8, visibleOffset: 4)
        precondition(!shortTail.omitted && shortTail.text == "new\n")
        var unicodeLog = Data("é".utf8)
        unicodeLog.append(Data(repeating: 66, count: logLimit - 1))
        try unicodeLog.write(to: logURL)
        let unicodeTail = try VMLogWindowController.readLogTail(path: logURL.path, fileSize: UInt64(unicodeLog.count), visibleOffset: 0)
        precondition(unicodeTail.omitted && !unicodeTail.text.contains("�"))

        try checkHardwareEditing(in: dir)

        let cache = dir.appendingPathComponent("cache")
        let manager = ImageCacheManager(cacheDirectory: cache.path)
        let cached = cache.appendingPathComponent("installer.iso")
        let original = Data("original image".utf8)
        try original.write(to: cached)
        _ = try manager.importLocalISO(from: cached)
        precondition(tryData(cached) == original, "Importing a cached image must preserve it")

        let sourceDir = dir.appendingPathComponent("source")
        try fm.createDirectory(at: sourceDir, withIntermediateDirectories: true)
        let source = sourceDir.appendingPathComponent("installer.iso")
        try fm.linkItem(at: cached, to: source)
        _ = try manager.importLocalISO(from: source)
        precondition(tryData(cached) == original, "Hard-link aliases must preserve the image")
        try fm.removeItem(at: source)
        do {
            _ = try manager.importLocalISO(from: source)
            preconditionFailure("Missing source should fail")
        } catch {}
        precondition(tryData(cached) == original, "Failed imports must preserve the cached image")
        let replacement = Data("replacement image".utf8)
        try replacement.write(to: source)
        _ = try manager.importLocalISO(from: source)
        precondition(tryData(cached) == replacement)
        precondition(tryData(source) == replacement, "Import must preserve the source")

        let desktopCreate = CreateVMOptions(
            name: "desktop", osVersion: "15.1", customIsoPath: nil,
            isUnattended: true, desktop: "xfce", cpus: 4, ramMB: 4096,
            diskSizeGB: 20, password: "desktop-secret", netMode: "vmnet-proxy",
            sshPort: 2222, vncPort: 5901, destinationDir: nil,
            sharePath: nil, shareTag: nil
        )
        let desktopCreateArgs = VMManager.shared.createArguments(options: desktopCreate)
        precondition(desktopCreateArgs.contains("--unattended"))
        precondition(desktopCreateArgs[desktopCreateArgs.firstIndex(of: "--desktop")! + 1] == "xfce")
        precondition(desktopCreateArgs[desktopCreateArgs.firstIndex(of: "--desktop-user")! + 1] == "cube")
        precondition(desktopCreateArgs[desktopCreateArgs.firstIndex(of: "--desktop-password")! + 1] == "desktop-secret")
        precondition(desktopCreateArgs[desktopCreateArgs.firstIndex(of: "--display")! + 1] == "1280x800")
        precondition(desktopCreateArgs[desktopCreateArgs.firstIndex(of: "--gpu")! + 1] == "virtio")

        let vmDir = dir.appendingPathComponent("VM's files with spaces")
        try fm.createDirectory(at: vmDir, withIntermediateDirectories: true)
        let configURL = vmDir.appendingPathComponent("example.json")
        let marker = dir.appendingPathComponent("must-not-exist")
        let bootargs = "console=ttyAMA0 'quoted' $(touch \(marker.path)); echo unsafe"
        var boot: [String: Any] = [
            "mode": "freebsd", "kernel": "kernel", "modules": ["modules/zfs.ko"],
            "root": "zfs:zroot/ROOT/default", "bootargs": bootargs
        ]
        var includeVNC = true
        func writeConfig() throws {
            var config: [String: Any] = [
                "name": "example", "boot": boot, "network": ["mode": "none"],
                "disks": ["disk with spaces.img"]
            ]
            if includeVNC {
                config["vnc"] = ["bind": "127.0.0.1:5999", "display": "1440x900"]
            }
            try JSONSerialization.data(withJSONObject: config).write(to: configURL)
        }
        try writeConfig()
        let vm = VMInfo(name: "example", state: "stopped", pid: nil, started: nil,
                        ip: nil, ssh_port: nil, vnc: nil, config: configURL.path, os: nil)
        try fm.createDirectory(at: vmDir.appendingPathComponent("modules"), withIntermediateDirectories: true)
        for file in ["kernel", "modules/zfs.ko", "disk with spaces.img", "initrd"] {
            try Data().write(to: vmDir.appendingPathComponent(file))
        }
        func command(_ mode: CubeCommandDisplayMode? = nil) throws -> String {
            var result: Result<String, Error>?
            vm.resolveCubeCommand(displayMode: mode) { result = $0 }
            let deadline = Date().addingTimeInterval(10)
            while result == nil && Date() < deadline { RunLoop.main.run(until: Date().addingTimeInterval(0.01)) }
            return try result!.get()
        }
        let args = try shellArguments(command())
        func value(_ flag: String) -> String {
            args[args.firstIndex(of: flag)! + 1]
        }
        precondition(URL(fileURLWithPath: value("--freebsd")).resolvingSymlinksInPath().path == vmDir.appendingPathComponent("kernel").resolvingSymlinksInPath().path)
        precondition(URL(fileURLWithPath: value("--disk")).resolvingSymlinksInPath().path == vmDir.appendingPathComponent("disk with spaces.img").resolvingSymlinksInPath().path)
        precondition(value("--bootargs") == bootargs)
        precondition(URL(fileURLWithPath: value("--module")).resolvingSymlinksInPath().path == vmDir.appendingPathComponent("modules/zfs.ko").resolvingSymlinksInPath().path)
        precondition(value("--gpu") == "simple", "Existing configs must retain the simple framebuffer default")
        precondition(args.contains("--multiuser"), "Default FreeBSD boot must be multiuser")
        precondition(value("--vnc") == "127.0.0.1:5999")
        precondition(!fm.fileExists(atPath: marker.path), "Shell substitutions must remain literal")

        let nativeArgs = try shellArguments(command(.native))
        precondition(!nativeArgs.contains("--vnc"), "Native command must omit VNC")
        precondition(nativeArgs[nativeArgs.firstIndex(of: "--gui")! + 1] == "native")
        precondition(nativeArgs[nativeArgs.firstIndex(of: "--display")! + 1] == "1440x900")
        precondition(vm.managedStartArguments(displayMode: .native) ==
                     ["start", "example", "--gui", "native", "--display", "1440x900"])
        precondition(VMInfo.tigerVNCAddress(for: "127.0.0.1:5999") == "127.0.0.1::5999")
        precondition(VMInfo.tigerVNCAddress(for: "[::1]:5999") == "[::1]::5999")
        precondition(VMInfo.tigerVNCAddress(for: "127.0.0.1:not-a-port") == nil)

        let vncArgs = try shellArguments(command(.vnc))
        precondition(!vncArgs.contains("--gui"), "VNC command must omit native GUI")
        precondition(vncArgs[vncArgs.firstIndex(of: "--vnc")! + 1] == "127.0.0.1:5999")
        precondition(vm.managedStartArguments(displayMode: .vnc) ==
                     ["start", "example", "--vnc", "127.0.0.1:5999", "--display", "1440x900"])

        var gpuConfig = try JSONSerialization.jsonObject(with: Data(contentsOf: configURL)) as! [String: Any]
        gpuConfig["gpu"] = "virtio"
        try JSONSerialization.data(withJSONObject: gpuConfig).write(to: configURL)
        let virtioArgs = try shellArguments(command())
        precondition(virtioArgs[virtioArgs.firstIndex(of: "--gpu")! + 1] == "virtio")

        includeVNC = false
        try writeConfig()
        let fallbackVNCArgs = try shellArguments(command(.vnc))
        precondition(fallbackVNCArgs[fallbackVNCArgs.firstIndex(of: "--vnc")! + 1] == "127.0.0.1:5901")
        precondition(fallbackVNCArgs[fallbackVNCArgs.firstIndex(of: "--display")! + 1] == "1280x720")
        precondition(vm.managedStartArguments(displayMode: .native) ==
                     ["start", "example", "--gui", "native", "--display", "1280x720"])

        boot["multiuser"] = false
        try writeConfig()
        let singleUserArgs = try shellArguments(command())
        precondition(!singleUserArgs.contains("--multiuser"))
        boot = ["mode": "linux", "kernel": "kernel", "initrd": "initrd", "bootargs": bootargs]
        try writeConfig()
        let linux = try shellArguments(command())
        precondition(linux[linux.firstIndex(of: "--linux")! + 1].hasSuffix("/kernel"))
        precondition(linux[linux.firstIndex(of: "--initrd")! + 1].hasSuffix("/initrd"))
        precondition(linux[linux.firstIndex(of: "--bootargs")! + 1] == bootargs)
        print("VM management regression checks passed")
    }

    static func tryData(_ url: URL) -> Data {
        try! Data(contentsOf: url)
    }

    static func shellArguments(_ command: String) throws -> [String] {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/bin/sh")
        process.arguments = ["-c", "set -- " + command + "\nshift\nprintf '%s\\0' \"$@\""]
        let output = Pipe()
        process.standardOutput = output
        try process.run()
        let data = output.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        precondition(process.terminationStatus == 0)
        return data.split(separator: 0).map { String(decoding: $0, as: UTF8.self) }
    }
}
