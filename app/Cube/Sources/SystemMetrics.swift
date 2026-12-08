import Foundation
import Darwin

final class SystemMetrics {
    static let shared = SystemMetrics()

    // Store previous ticks for host CPU load delta calculation
    private var previousHostTicks = host_cpu_load_info()
    private var hasSampledHostTicks = false

    // Store previous process CPU times: pid -> (sampleTime, cpuSec)
    private var previousProcessCPUTimes: [pid_t: (timestamp: Date, cpuSec: Double)] = [:]

    struct HostStats {
        let cpuPercent: Double
        let usedMemoryBytes: UInt64
        let totalMemoryBytes: UInt64

        var memoryPercent: Double {
            guard totalMemoryBytes > 0 else { return 0 }
            return (Double(usedMemoryBytes) / Double(totalMemoryBytes)) * 100.0
        }

        var formattedMemory: String {
            let usedGB = Double(usedMemoryBytes) / (1024 * 1024 * 1024)
            let totalGB = Double(totalMemoryBytes) / (1024 * 1024 * 1024)
            return String(format: "%.1f / %.0f GB", usedGB, totalGB)
        }

        var formattedCPU: String {
            return String(format: "%.1f%%", cpuPercent)
        }
    }

    struct ProcessStats {
        let pid: pid_t
        let residentMemoryMB: Double
        let cpuPercent: Double
        let threadCount: Int

        var formattedMemory: String {
            if residentMemoryMB >= 1024 {
                return String(format: "%.2f GB", residentMemoryMB / 1024.0)
            } else {
                return String(format: "%.0f MB", residentMemoryMB)
            }
        }

        var formattedCPU: String {
            return String(format: "%.1f%%", cpuPercent)
        }
    }

    init() {
        if let ticks = getHostCPUTicks() {
            previousHostTicks = ticks
            hasSampledHostTicks = true
        }
    }

    private func getHostCPUTicks() -> host_cpu_load_info? {
        var load = host_cpu_load_info()
        var count = mach_msg_type_number_t(MemoryLayout<host_cpu_load_info>.size / MemoryLayout<integer_t>.size)
        let kerr = withUnsafeMutablePointer(to: &load) { ptr in
            ptr.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                host_statistics(mach_host_self(), HOST_CPU_LOAD_INFO, $0, &count)
            }
        }
        guard kerr == KERN_SUCCESS else { return nil }
        return load
    }

    func sampleHost() -> HostStats {
        let totalMemory = ProcessInfo.processInfo.physicalMemory
        var usedMemory: UInt64 = 0

        var vmStat = vm_statistics64()
        var count = mach_msg_type_number_t(MemoryLayout<vm_statistics64>.size / MemoryLayout<integer_t>.size)
        let kerr = withUnsafeMutablePointer(to: &vmStat) { ptr in
            ptr.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                host_statistics64(mach_host_self(), HOST_VM_INFO64, $0, &count)
            }
        }
        if kerr == KERN_SUCCESS {
            let pageSize = UInt64(vm_kernel_page_size)
            usedMemory = (UInt64(vmStat.active_count) + UInt64(vmStat.wire_count) + UInt64(vmStat.compressor_page_count)) * pageSize
        }

        var cpuPercent: Double = 0.0
        if let currentTicks = getHostCPUTicks() {
            if hasSampledHostTicks {
                let user = currentTicks.cpu_ticks.0 >= previousHostTicks.cpu_ticks.0 ? currentTicks.cpu_ticks.0 - previousHostTicks.cpu_ticks.0 : 0
                let sys = currentTicks.cpu_ticks.1 >= previousHostTicks.cpu_ticks.1 ? currentTicks.cpu_ticks.1 - previousHostTicks.cpu_ticks.1 : 0
                let idle = currentTicks.cpu_ticks.2 >= previousHostTicks.cpu_ticks.2 ? currentTicks.cpu_ticks.2 - previousHostTicks.cpu_ticks.2 : 0
                let nice = currentTicks.cpu_ticks.3 >= previousHostTicks.cpu_ticks.3 ? currentTicks.cpu_ticks.3 - previousHostTicks.cpu_ticks.3 : 0

                let total = user + sys + idle + nice
                if total > 0 {
                    let active = user + sys + nice
                    cpuPercent = (Double(active) / Double(total)) * 100.0
                }
            }
            previousHostTicks = currentTicks
            hasSampledHostTicks = true
        }

        return HostStats(cpuPercent: cpuPercent, usedMemoryBytes: usedMemory, totalMemoryBytes: totalMemory)
    }

    func sampleProcess(pid: pid_t) -> ProcessStats? {
        // `ps` is available across the older macOS SDKs used to build Intel
        // hosts and avoids depending on the newer libproc headers.
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/bin/ps")
        process.arguments = ["-o", "%cpu=", "-o", "rss=", "-o", "thcount=", "-p", String(pid)]
        let output = Pipe()
        process.standardOutput = output
        process.standardError = FileHandle.nullDevice
        guard (try? process.run()) != nil else { return nil }
        let data = output.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        guard process.terminationStatus == 0,
              let line = String(data: data, encoding: .utf8)?.split(whereSeparator: \.isNewline).first else {
            return nil
        }
        let values = line.split(whereSeparator: \.isWhitespace).compactMap { Double($0) }
        guard values.count == 3 else { return nil }
        return ProcessStats(
            pid: pid,
            residentMemoryMB: values[1] / 1024.0,
            cpuPercent: max(0.0, values[0]),
            threadCount: Int(values[2])
        )
    }
}
