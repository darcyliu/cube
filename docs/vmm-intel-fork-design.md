# vmm-intel: x86_64 Hypervisor.framework Fork for Intel Macs

| | |
|---|---|
| Author | senior engineer |
| Date | 2026-10-01 |
| Status | Draft (revised after review: CR shadows, 4 KiB varstore erase, CAM in the OVMF PR, HLT activity state, `#GP` on unknown MSRs, CPUID leaves 1/4/0xB, portable lib split, marketing-version host gate, code-flash fetch, owning-thread exec time, OVMF flash probe status `0x00`) |
| Source tree surveyed | `/Users/darcy/Dev/vmm` (AArch64 VMM, not modified by this project) |
| Proposed repository | `vmm-intel` (binary name remains `vmm`) |
| Host | macOS 26.x Tahoe, `x86_64-apple-darwin`, Intel Macs that still boot that OS |
| Guest | `x86_64`, FreeBSD amd64, UEFI via OVMF |

This document is the implementation plan for a **separate fork**. It does not propose a dual-architecture tree, a platform trait, `cfg(target_arch)` device implementations, or a universal binary. The Apple Silicon repository stays the AArch64 QEMU-`virt` VMM it is today. Nothing in this project is merged back into it.

The Hypervisor.framework surface below was checked against the macOS 11.1 SDK headers on the machine used to write this document (`hv.h`, `hv_vmx.h`, `hv_arch_x86.h`, `hv_arch_vmx.h` under `MacOSX.sdk/.../Hypervisor.framework/Versions/A/Headers`). That SDK is the newest one installed here. The macOS 26 SDK is not installed here. The entry points cited have been stable since macOS 10.15 / 11.0, which covers the whole Intel lifetime of the framework through Tahoe. Where a macOS 26 header comment could differ, the text says so and names the 11.1 behavior as the one to implement unless the 26 header contradicts it.

---

## Overview

The VMM at `/Users/darcy/Dev/vmm` boots AArch64 guests on Apple Silicon by calling the ARM Hypervisor.framework (`hv_vcpu_create` with an `HvVcpuExit` syndrome pointer, `hv_gic_*`, PSCI). That machine cannot boot an x86 operating system, and it cannot run on an Intel Mac: the FFI signatures differ, the guest page size is 16 KiB, and HVF does not emulate a foreign ISA in either direction. An Intel Mac running this fork is a second, native x86_64 VMX virtual machine.

The fork copies the host-side subsystems that are already architecture-neutral (copy-on-write disks, GPT inspection, vmnet proxy, TCP forward, terminal raw mode, the virtio split-queue walker, the fw_cfg item/directory/DMA logic, and the CFI command opcodes), deletes the ARM machine, and replaces it with a small PC. Two pflash behaviors are not copied as-is: erase blocks are 4 KiB, and clear-status (`0x50`) leaves the status byte at `0x00` so OVMF's flash probe accepts the device. The machine is:

- 4 KiB guest pages, RAM at GPA 0, default 1024 MiB, hard cap 3072 MiB.
- OVMF code flash at the top of the 32-bit space and a CFI variable store directly beneath it.
- Userspace xAPIC plus one I/O APIC. No in-kernel APIC exists on Intel HVF (`hv_vmx_vcpu_set_apic_address` only arms APIC-access exits).
- i440FX host bridge (8086:1237) and PIIX4 PM so stock OVMF's ACPI timer constructor does not `ASSERT`.
- PCI config through ports `0xCF8`/`0xCFC` only.
- virtio-pci 1.0 (non-transitional) block and net, legacy INTx, in front of the existing queue code.
- 16550 at `0x3F8` as the only v1 console, with the same raw terminal and `VMM_UART_IN` mailbox as `src/devices/uart.rs`.

v1 is done when a FreeBSD amd64 guest reaches the installer (or, after install, a multi-user shell) with virtio-pci disk, serial, and vmnet NAT, with 2 vCPUs, ACPI reset/shutdown, and persistent EFI variables. Display, USB, shared folders, and the Cocoa window are follow-up PRs with a defined PCI or fw_cfg slot so v1 does not block them.

---

## Background & Motivation

### What the current tree actually is

`Cargo.toml` is edition 2024, version 0.1.0, and depends only on `getrandom` 0.2 and `libc` 0.2. `src/lib.rs` is a single line, `pub mod cow`. Everything else is the `vmm` binary crate (`src/main.rs`, 1693 lines) plus `src/bin/vmm-overlay.rs`. Rust, Objective-C, and the guest payload together are 20328 lines. `build.rs` always links Hypervisor, AppKit, Metal, and MetalKit, compiles `src/native.m` (286 lines), and assembles `guest/payload.S` with `-target aarch64-unknown-none`.

The machine is QEMU's ARM `virt`, not a PC:

| Piece | Where | What it does |
|---|---|---|
| RAM | `src/memory.rs` | `GUEST_PAGE_SIZE = 0x4000`. One `hv_vm_map` of a 16 KiB-aligned allocation. |
| RAM window | `src/main.rs` | `DEFAULT_RAM_BASE = 0x4000_0000`. OS default `DEFAULT_OS_RAM_SIZE` = 1024 MiB. Bare-metal default 64 MiB. The README diagram that says 512 MB is stale. |
| VM | `src/vm.rs` | `hv_vm_create(NULL)`, then `init_gic` via `hv_gic_create`. GICD `0x08000000`, GICR `0x080A0000`. |
| vCPU | `src/vcpu.rs` (1077 lines) | EL1, `CPSR = 0x3c5`, MIDR/MPIDR, ESR_EL2 EC `0x24` for MMIO, EC `0x16`/`0x17` for HVC/SMC PSCI, vtimer mask. |
| Firmware | `boot_os_kernel` in `src/main.rs` | `vm.map_firmware(0, fw)` maps the whole file as RAM at GPA 0. Default path `firmware/QEMU_EFI.fd` (edk2-aarch64). |
| EFI vars | same function | **Not** `Vm::map_firmware_vars`. That method exists and is unused. Vars are a `CfiPflash` MMIO device at `0x0400_0000`. Template `firmware/QEMU_VARS.fd` is a 64 MiB zero file from the Makefile; if the read fails, the fallback is 64 MiB of `0xFF`. Store path is `<first-disk>.vars.fd`, or `<kernel-or-firmware-path>.vars.fd` when there is no disk. `--efi-vars` overrides. |
| Boot info | `src/fdt.rs`, `src/preload.rs`, `src/elf.rs` | DTB (GICv3, PSCI `cpu enable-method`, virtio-mmio, simple-framebuffer, xHCI). FreeBSD arm64 MODINFO with `MODINFOMD_DTBP = 0x1000`. Kernel loaded at `0x40200000`, `X0` = DTB. |
| fw_cfg | `src/devices/fw_cfg.rs` | MMIO at `0x09020000` (data `+0`, selector `+8`, DMA `+0x10`). One file, `etc/fdt`. DMA descriptor parsing and the big-endian directory are reusable. |
| UART | `src/devices/uart.rs` | PL011 at `0x09000000`, GIC SPI 33. `Ctrl-]` exits. `VMM_UART_IN` is polled every 50 ms, then deleted. `--serial-log` mirrors TX. |
| RTC | `src/devices/rtc.rs` | PL031, not MC146818. |
| Virtio | `src/devices/virtio/` | Modern MMIO. IDs net=1, block=2, console=3, rng=4, input=18. Queue walker, `publish_used`, and feature bit `VIRTIO_F_VERSION_1` are reusable. Every device raises `hv_gic_set_spi` directly (`block.rs`, `net.rs`, `p9.rs`, `rng.rs`, `console.rs`, `input.rs`, and the UART, RTC, xHCI). |
| Display / USB | `src/devices/display/`, `src/devices/usb/xhci.rs` (1829), `src/native.m` | simple-framebuffer at GPA `0x50000000` (inside the ARM RAM window that starts at `0x40000000`), VNC, xHCI MMIO `0x0A010000` size `0x10000`. Out of v1. |
| CLI | `src/main.rs` | The memory flag is `--ram` / `-m`, not `--memory`. Also `--disk`, `--cdrom`/`--iso`, `--cow`, `--cpus` (1..=16, default 1), `--net`, `--forward`, `--ssh-port`, `--uefi`, `--efi-vars`, `--freebsd` / `--kernel`, `--root`, `--bootargs`, `--module`, `--cpu-model` (Apple MIDR names), `--share`, `--vnc`, `--gui native`. |
| Scripts | `Makefile`, `scripts/verify.py:211`, `scripts/install-from-iso.sh` | FreeBSD **arm64** ISOs, `edk2-aarch64-code.fd`, and an explicit `platform.machine() != "arm64"` rejection. |

`hv_vm_map` flags are already `HV_MEMORY_READ = 1`, `WRITE = 2`, `EXEC = 4`, which match `hv_types.h` on Intel. The page size, the create/run signatures, and the exit path do not.

### Why a fork, not a port in this tree

Intel HVF, from the headers:

```c
hv_return_t hv_vm_create(hv_vm_options_t flags);          /* flags reserved */
hv_return_t hv_vcpu_create(hv_vcpuid_t *vcpu, hv_vcpu_options_t flags);
hv_return_t hv_vcpu_run_until(hv_vcpuid_t vcpu, uint64_t deadline);
hv_return_t hv_vcpu_interrupt(hv_vcpuid_t *vcpus, unsigned int vcpu_count);
hv_return_t hv_vcpu_read_register(hv_vcpuid_t, hv_x86_reg_t, uint64_t *);
hv_return_t hv_vmx_vcpu_read_vmcs(hv_vcpuid_t, uint32_t field, uint64_t *);
hv_return_t hv_vmx_vcpu_set_apic_address(hv_vcpuid_t, hv_gpaddr_t);
```

There is no `HvVcpuExit`. After `hv_vcpu_run_until` returns, the reason is VMCS field `VMCS_RO_EXIT_REASON` (`0x4402`). `hv_vcpu_run` is marked deprecated in favor of `hv_vcpu_run_until`; the replacement does **not** return for EPT violations in regions `hv_vm_map` already handles. `hv_vcpus_exit`, which `src/vcpu.rs` uses to kick a vCPU, is the ARM symbol. The x86 kick is `hv_vcpu_interrupt`.

A second reason is the product boundary. macOS 27 Golden Gate (2026-09-14) does not run on Intel. The last host OS is macOS 26 Tahoe, on a short list of machines (16-inch MacBook Pro 2019, 13-inch MacBook Pro 2020 with four Thunderbolt ports, 27-inch iMac 2020, Mac Pro 2019). Those CPUs are not one CPUID: Coffee Lake, Ice Lake, Comet Lake, and Cascade Lake (the Mac Pro has AVX-512; the 16-inch MacBook Pro does not). The guest model has to be synthetic. None of that belongs behind `cfg` in the AArch64 tree, and the x86 path cannot be executed on Apple Silicon, so it would ship without the CI that tree has.

### Pain this fork is allowed to keep

v1 does not emulate AHCI, a VGA device, HPET, the 8254 as an event timer, MSI-X, x2APIC, or a boot-time FreeBSD `loader.conf` rewriter. The installer ISO is a read-only virtio-blk disk, same as today's `--cdrom`. If that ISO's `vfs.root.mountfrom` names `cd0`, the guest stops at the FreeBSD mountroot prompt and the operator types `cd9660:/dev/vtbd0`. That is an accepted v1 limit, not a silent failure. See Risks.

---

## Goals & Non-Goals

### Goals (v1)

1. A new repository whose `vmm` binary builds only for `x86_64-apple-darwin` and only runs on macOS 26. The library still builds on Apple Silicon so `cargo test --lib` can run there.
2. `hv_vcpu_run_until` loop that boots OVMF from a reset vector at `0xFFFFFFF0` and then FreeBSD amd64.
3. 2 vCPUs via INIT/SIPI, userspace LAPIC and one IOAPIC, ACPI PM timer plus LAPIC timer.
4. virtio-pci-blk (including COW and read-only ISO), virtio-pci-net, vmnet in-process and the existing proxy, TCP `--forward` / `--ssh-port`.
5. 16550 console with raw mode, `Ctrl-]`, `VMM_UART_IN`, `--serial-log`.
6. Persistent EFI vars (`<disk>.vars.fd` / `--efi-vars`), ACPI S5 shutdown, and reset via port `0xCF9` that re-execs the process the way `finish_boot` does today.
7. `cargo test --lib` covers virtio queues, COW, GPT, fw_cfg, ACPI checksums, 16550, PCI config, CR0/CR4 shadow tracking, a 4 KiB CFI erase, and the OVMF flash-detect status sequence, without creating a VM. An Intel host runs the HVF smoke scripts.

### Non-goals (v1)

- Any change to the Apple Silicon repository, including a "do not merge" commit there. The banner lives in the fork.
- Tracking the ARM tree commit-for-commit, submodules, or a shared crate published between the two.
- `cfg(target_arch)` implementations of both machines. The `vmm` binary contains a `compile_error!` unless `target_arch = "x86_64"` and `target_os = "macos"`. That refusal lives in the binary, not in `src/lib.rs`, and it is not a second machine.
- QEMU TCG, Virtualization.framework, bhyve/xhyve as the engine.
- Direct ELF / `--freebsd` kernel boot, FDT, PSCI, GICv3, PL011, PL031, virtio-mmio, the AArch64 payload, `preload.rs` MODINFO.
- Display, VNC, USB, virtio-input, virtio-rng, virtio-console, 9p, the Cocoa/Metal window.
- More than 3072 MiB of RAM, RAM above 4 GiB, ECAM/MCFG, MSI-X, x2APIC, HPET, a functional 8259 injector, AHCI CD, S3 sleep, nested VMX.
- Running on macOS 27, or on any Apple Silicon Mac.

---

## Proposed Design

### 1. Fork layout

Repository name: **`vmm-intel`**. Crate and binary stay `vmm`, so `make sign` and the vmnet service keep their shape. `vmm-overlay` stays.

At the root, `README.md` opens with a banner, not a feature list:

> Intel-only. Host is macOS 26.x on x86_64. Guest is x86_64. This fork does not build or run on Apple Silicon, does not boot AArch64, and must not be merged back into the AArch64 VMM. Provenance: copied from `<git revision of /Users/darcy/Dev/vmm>` on 2026-10-01. Shared-looking files (COW, vmnet, virtio queues) were copied once and are allowed to diverge. There is no upstream merge workflow.

The surveyed tree has no `LICENSE` file. The fork does not invent one. File headers that exist are preserved, and the README records the provenance commit. `UPSTREAM` is a one-line text file with that commit hash. Cherry-picks from the ARM tree later are ordinary reviewed patches, not subtree merges.

`src/lib.rs` grows. Today only `cow` is in the library, so every device test is part of the binary harness and would pull in `hv_vmx_*` (those symbols do not exist in the arm64 Hypervisor.framework, and they must not be referenced to compile on Apple Silicon). Portable code moves into the library. The binary depends on the library and is the only crate that declares Hypervisor FFI.

**Copied on day one, then free to diverge**

| Path | Notes |
|---|---|
| `src/cow.rs`, `src/gpt.rs`, `src/bin/vmm-overlay.rs`, `tests/overlay_cli.rs` | No HVF. `gpt.rs` emits `ufs:/dev/vtbd0pN`. That name is FreeBSD's virtio-blk name on amd64 as well; keep it. |
| `src/forward.rs` | TCP only. Keep `--forward` and `--ssh-port` DHCP learning. |
| `src/vmnet_sys.rs`, `src/vmnet_proto.rs`, `src/vmnet_service.rs` | vmnet.framework exists on Intel. Same FFI. |
| `src/terminal.rs` | `TerminalGuard`, `TIOCGWINSZ`, `Ctrl-]` is owned by the UART, not by this file. |
| `src/devices/virtio/mod.rs` | `VirtQueue`, `publish_used`, descriptor walk, `VIRTIO_F_VERSION_1`, ring flags. Delete the MMIO register constants from the public surface once nothing references them. |
| `src/devices/fw_cfg.rs` | Item list, directory, DMA descriptor. Replace the constructor; drop `etc/fdt`. |
| `src/devices/pflash.rs` | Intel command opcodes (`0x10`/`0x40`, `0x20`/`0xD0`, `0x50`, `0x70`, `0xFF`). Not sufficient for OVMF. `CfiPflash::new` hardcodes `block_size = 256 * 1024`, CFI byte `0x27` is `len.next_power_of_two()`, and `CMD_CLEAR_STATUS` sets `status = STATUS_READY` (`0x80`). OVMF's probe requires `0x00` after `0x50` then `0x70`, and erase blocks of 4 KiB. See Firmware placement. |
| `entitlements.plist`, `entitlements.networking.plist`, `scripts/sign-networking.sh` | Unchanged entitlement story. See Security. |
| `docs/entitlements.md`, `docs/networking.md`, `docs/overlay-management.md` | Copied and edited so every command line is the x86 one. |

**Deleted immediately, not ported**

`src/fdt.rs`, `src/preload.rs`, `src/elf.rs`, `src/vcpu.rs` (replaced), `guest/payload.S` (replaced), `src/devices/uart.rs` (PL011), `src/devices/rtc.rs` (PL031), `src/devices/layout.rs` (ARM MMIO aperture), `src/devices/virtio/{console,input,rng,p9}.rs`, `src/devices/display/`, `src/devices/usb/`, `src/native.m`, `src/native.rs`, `src/shared_fs/` (re-copied in the 9p follow-up from the recorded upstream revision, not kept stale in-tree).

`src/devices/virtio/block.rs` and `net.rs` are not compiled in PR1. They are reintroduced in PR5 and PR6 by copying from the recorded upstream revision and splitting the MMIO/`hv_gic_set_spi` shell off the queue processor. Leaving them uncompiled in the tree from day one just rots; the queue walker they need is what PR1 keeps.

**Rewritten in place**

`src/hypervisor/mod.rs`, `src/memory.rs`, `src/vm.rs`, `src/main.rs`, `src/vcpu.rs` (new file, same path), `build.rs`, `Makefile`.

**Build refusal (binary only)**

```rust
// src/main.rs, or a module compiled only into the `vmm` binary.
// Not in src/lib.rs: `cargo test --lib` must still compile on Apple Silicon.
#[cfg(not(all(target_arch = "x86_64", target_os = "macos")))]
compile_error!("vmm-intel builds only for x86_64-apple-darwin");
```

`target_arch = "x86_64"` does not imply `target_os = "macos"`. Both are required. That is the entire use of `target_arch`. There is no aarch64 module. `cargo test --lib` does not build this file, so the refusal does not break the portable suite. `cargo test --bin vmm` and `cargo build --bin vmm` do hit it.

`build.rs` links `framework=Hypervisor` only. It does not compile `native.m` and does not link AppKit, Metal, or MetalKit until the GUI follow-up. It assembles `guest/payload.S` with `-target x86_64-unknown-none` and keeps the existing `.text` extractor (the ELF64 parser in `build.rs` is class- and machine-agnostic; it already accepts any 64-bit ELF).

**Startup gate, before any `hv_*` call (PR1, not PR7).** Print the requirement and exit 1. Do not try to run VMX and interpret `HV_UNSUPPORTED` as the version check.

- Marketing version, not the Darwin kernel major. Read `kern.osproductversion` (or `NSProcessInfo.operatingSystemVersion`) and require major **== 26**. Refuse major >= 27 and major < 26. macOS 26.0 Tahoe is Darwin **25.0.0**, build **25A354**. Darwin 26 is the likely macOS 27 kernel. Comparing `uname -r`'s major to 26 rejects the only host this fork allows and accepts the one it must refuse. Do not "fix" this check by comparing the Darwin major to 26.
- Rosetta is not `uname -m`. Under Rosetta 2, `uname -m` is `x86_64`. Refuse when `sysctl.proc_translated` is 1, and refuse when `hw.optional.arm64` is 1. Either sysctl is enough to catch an Apple Silicon host; check both.
- This gate ships in PR1 so it is already in the binary before PR2's first `hv_vcpu_run_until`. PR7 does not add a second copy; it only keeps the help text honest.

### 2. Board

Host page size on these Macs is 4 KiB. `hv_vm_map` requires host-page alignment of the host VA, the GPA, and the size (`hv.h`). `GUEST_PAGE_SIZE` becomes `0x1000`.

`GuestMemory` splits. The library type is a host buffer plus `checked_offset`, `read`, and `write`. It does not call `hv_vm_map` or `hv_vm_protect`. Today's `GuestMemory::new` does call `hv_vm_map` (`src/memory.rs`), and the arm64 and x86_64 signatures differ, so that call moves to the binary (`Vm::map_ram`). Tests construct the library type with `GuestMemory::from_buffer`; `new_test` does not stay inside the HVF module. The buffer length rounds up to 4 KiB. The unit test that uses `0x4000` as a stand-in page is updated to `0x1000`. `VirtQueue` and `FwCfg::do_dma` take `&GuestMemory` (the library type). `MmioDevice` moves into the library with them; `CfiPflash` implements that trait and must not depend on a binary-only trait.

`hv_vm_create(HV_VM_DEFAULT)` once per process, as today (`flags` is reserved and the ARM tree already passes NULL, which is 0). One address space. Do not call `hv_vm_space_create`.

#### Memory map

Default `--ram 1024` maps one host allocation at GPA 0, length 1024 MiB, `HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC`. Low RAM is therefore identity-mapped: a real-mode guest physical address is the GPA. There is no `0x40000000` hole.

The VGA / option-ROM window is **backed by that same allocation** but reported as reserved. Splitting the mapping into three `hv_vm_map` calls buys nothing in v1 (no VGA device writes the hole) and complicates `GuestMemory::checked_offset`. E820 tells the guest not to use it.

| GPA | Length | Mapping | E820 type | What it is |
|---|---|---|---|---|
| `0x00000000` | 640 KiB | RAM | 1 RAM | Real-mode OVMF stack, page tables, SIPI trampoline |
| `0x000A0000` | 384 KiB | same RAM | 2 reserved | VGA + option ROM + BIOS area. No VGA device. Ports `0x3C0`–`0x3DF` return `0xFF` |
| `0x00100000` | `ram_size - 1 MiB` | RAM | 1 RAM | Extended memory |
| `ram_size` … `0xBFFFFFFF` | gap | unmapped | absent | Only when `ram_size < 0xC0000000` |
| `0xC0000000` | `0x3EC00000` (ends at `0xFEC00000`) | EPT miss → MMIO | 2 reserved | 32-bit PCI MMIO hole. virtio BARs live here |
| `0xFEC00000` | 4 KiB | EPT miss → I/O APIC | 2 reserved | One I/O APIC |
| `0xFED00000` | 4 KiB | unmapped, reads `0xFF` | 2 reserved | HPET is **not** implemented. Do not advertise it |
| `0xFEE00000` | 4 KiB | APIC-access exits | 2 reserved | Per-vCPU xAPIC. Not `hv_vm_map`'d |
| `0xFFC00000` | 540672 (`0x84000`) | EPT miss → `CfiPflash` | 2 reserved | OVMF VARS |
| `0xFFC84000` | 3653632 (`0x37C000`) | `hv_vm_map` `READ\|EXEC` | 2 reserved | OVMF CODE. Last byte is `0xFFFFFFFF` |

`0xFFC00000 + 0x84000 = 0xFFC84000`, and `0xFFC84000 + 0x37C000 = 0x1_0000_0000`. The reset vector `0xFFFFFFF0` sits in the code flash. Those two sizes are the QEMU split of a 4 MiB OVMF image (`edk2-x86_64-code.fd` 3653632 bytes, `edk2-i386-vars.fd` 540672 bytes), the same sizes QEMU has shipped since the edk2 blobs were added. The fetch script asserts them. The map is still computed, not hard-coded twice:

```text
code_base = 0x1_0000_0000 - code_len
vars_base = code_base - vars_len
```

v1 accepts only this pair, so `vars_base` is `0xFFC00000`. A different file fails the fetch script instead of booting with the reset vector in the variable store.

**RAM size.** Default 1024 MiB, from `DEFAULT_OS_RAM_SIZE` in `src/main.rs`. Flag `--ram` / `-m` (the ARM flag; there is no `--memory`). Minimum 128 MiB. Maximum **3072 MiB**, because PCI MMIO starts at `0xC0000000` and v1 has no RAM above 4 GiB. `--ram` above 3072 is a usage error. OVMF's own comment on Q35 (PcdPciExpressBaseAddress `0xE0000000`, "QEMU never lets RAM below 4 GB exceed 2816 MB") does not apply: this machine is i440FX and does not enable ECAM. 3072 is the cap that matches our hole.

Unmapped reads (and reads of the reserved VGA ports) return all-ones for the access width. Unmapped writes are ignored. The first unmapped access at a given page is logged once. This is what keeps a VGA probe or an option-ROM scan from triple-faulting.

#### Firmware placement

Code flash: `hv_vm_map` of a host buffer filled from `firmware/OVMF_CODE.fd`, flags `HV_MEMORY_READ | HV_MEMORY_EXEC` (no `WRITE`). If that call returns `HV_BAD_ARGUMENT`, map `READ|WRITE|EXEC` and install a one-page write-protect by treating EPT write faults in the code window as ignored (restore is unnecessary if we instead `hv_vm_protect` to drop `WRITE` after the fill; try `hv_vm_protect` first, it has existed since 10.10). OVMF must not be able to persist writes into the code volume.

Vars: do **not** `hv_vm_map` the vars window. Service it with `CfiPflash`. The ARM tree stopped mapping vars as RAM because the guest writes Intel flash commands there, and the opcodes in `src/devices/pflash.rs` are the right ones (`0x10`/`0x40` program, `0x20` then `0xD0` erase, `0x50` clear status, `0x70` read status, `0xFF` read array). Copying those opcodes unchanged does not make the device pass stock OVMF. Two behaviors in that file are wrong.

**Geometry.** `CfiPflash::new` hardcodes `block_size = 256 * 1024`, `erase_block` erases that whole aligned span, and CFI byte `0x27` is `len.next_power_of_two()` (1 MiB when `len` is 540672). 540672 / 262144 = 2.0625, so it is not an integer number of 256 KiB blocks. The 4 MiB OVMF FDF this map copies (`OvmfPkgDefines.fdf.inc`) uses `BLOCK_SIZE = 0x1000`, `VARS_SIZE = 0x84000`, `VARS_BLOCKS = 0x84` (132). `QemuFlashEraseBlock` issues one `0x20`/`0xD0` pair and erases one `PcdOvmfFirmwareBlockSize` (4 KiB). QEMU's i440FX pflash sets `sector-length` to 4096. A 4 KiB variable reclaim through the ARM model wipes 256 KiB, including the FV header, and persistent EFI vars (goal 6) corrupt the store.

**Status, which is the probe.** `CMD_CLEAR_STATUS` assigns `status = STATUS_READY` (`0x80`) and returns to read-array (`src/devices/pflash.rs`). `QemuFlashDetected` in `OvmfPkg/QemuFlashFvbServicesRuntimeDxe/QemuFlash.c` at edk2-stable202408 does not size or detect the chip from CFI. It picks an offset in the first PCD block whose array byte is not `0x50`, `0x70`, or `0x00`, writes `0x50`, and reads that offset back. A RAM window would still hold `0x50` and is rejected. It then writes `0x70` and accepts the device only when that read is `CLEARED_ARRAY_STATUS` (`0x00`). The copied model returns `0x80` there, so detection is false, `QemuFlashInitialize` returns `EFI_WRITE_PROTECTED`, and the second-boot variable test in PR7 never stores a variable. On that same success path the driver writes `0x10`, writes the original byte back, writes `0x70`, and requires the status to have bit `0x10` clear. Bit `0x80` set is the ready state after a successful program.

`CfiPflash::new(storage, block_size)` takes the erase size. For `edk2-i386-vars.fd`:

| Parameter | Value |
|---|---|
| Device size (`storage.len()`, the size the model enforces) | 540672. Not `next_power_of_two` (1048576). |
| `block_size` | 4096 |
| Erase blocks | 132 (`0x84`). 132 × 4096 = 540672. |
| CFI `0x2C`–`0x30` | One region. Count is stored as N−1, so `0x2D`/`0x2E` = 131 (`0x0083`). Size in units of 256 bytes: 4096/256 = 16, so `0x2F`/`0x30` = `0x0010`. |
| CFI `0x27` | JEDEC defines this byte as log2 of the device size, which cannot spell 540672. Write **19** (`floor(log2(540672))` = 2^19 = 512 KiB). Do **not** write 20. 2^20 claims a 1 MiB chip whose last bytes sit in the code flash. Bounds checks use 540672, not 2^0x27. |

`QemuFlashInitialize` sets `mFdBlockSize` from `PcdOvmfFirmwareBlockSize` and the block count from `PcdOvmfFirmwareFdSize / mFdBlockSize`. It does not read CFI `0x27` or `0x2C`–`0x30`. Those bytes stay in the model so a CFI query (`0x98`) is well-formed. They are not the structure this driver consults, and filling them does not make `QemuFlashDetected` return true. CFI `0x27` = 19 is not on the probe path. QEMU v9.2 writes `ctz32(540672)` = 14 into that byte. Changing 19 to 14 does not make `QemuFlashDetected` return true.

Command `0x50` sets the status byte to **`0x00`** and returns to read-array, which is what the current `set_read_array` already does after the assignment. The read that OVMF issues between `0x50` and `0x70` therefore still returns array data, not `0x50` and not the status register. Command `0x70` selects the status register, and the following read returns that byte: `0x00` after a clear. A successful program (`0x10` or `0x40`, then the data) sets bit `0x80` and leaves bit `0x10` clear, then leaves the device in status mode so the following `0x70` read returns `0x80`. A program whose offset is past `storage.len()` sets bit `0x10`. Do not "correct" the clear-status result back to `0x80` to match a discrete Intel part. OVMF's constant is `0x00`, and `0x80` is the value that fails the probe.

`erase_block`, reached only from erase-confirm `0x20` then `0xD0`, clears exactly `block_size` bytes at the aligned offset and refuses a span that would run past `storage.len()`. That width is the PCD block (4096), not the ARM 256 KiB span. After a successful erase, status is `0x80` with bit `0x20` clear.

A library test fills a 540672-byte image with non-`0xFF`, erases at offset `0x1000` via `0x20`/`0xD0`, and asserts that only `[0x1000, 0x2000)` changed. The same test checks the CFI region bytes and that `blocks * block_size == 540672`. A second test replays `QemuFlashDetected` against a byte whose array value is `0xFF` (not `0x00`, `0x50`, or `0x70`):

1. Read returns `0xFF`.
2. Write `0x50`. Read returns `0xFF`, not `0x50`.
3. Write `0x70`. Read returns `0x00`, not `0x80`.
4. Write `0x10`, then write `0xFF`, then write `0x70`. Read returns a status with bit `0x10` clear and bit `0x80` set.
5. Write `0xFF` returns the device to read-array.

The ARM Makefile's 64 MiB zero `QEMU_VARS.fd` is the wrong template (OVMF wants the firmware-volume header in `edk2-i386-vars.fd`, erased flash `0xFF`, 540672 bytes). `CfiPflash::open` already creates the per-VM file from the template when the file length is 0, and rejects a length mismatch. Keep that. Default path remains `<first-disk>.vars.fd`; with no disk, `<firmware-path>.vars.fd`; `--efi-vars` overrides. Same rule as `src/main.rs` around the `EFI_VARS_GPA` block.

Code-flash writes are not a device. An EPT write fault inside `0xFFC84000`–`0xFFFFFFFF` is ignored (see the EPT-violation row). The decoder's GPA read path can fetch instructions from that host buffer; it does not fetch from the varstore.

`Vm::map_firmware_vars` is not carried over. It maps vars as ordinary RAM, which is the bug `pflash.rs` was written to avoid.

### 3. VMX run loop

```mermaid
sequenceDiagram
    participant T as vCPU thread
    participant HV as hv_vcpu_run_until
    participant VMCS as VMCS read-only fields
    participant PIO as PioBus
    participant MMIO as MmioBus / LAPIC

    T->>HV: run_until(next LAPIC deadline or FOREVER)
    HV-->>T: HV_SUCCESS
    T->>VMCS: EXIT_REASON, QUALIFICATION, INSTR_LEN, GUEST_RIP
    alt CPUID / MSR / I/O / CR / XSETBV
        T->>PIO: emulate, advance RIP by INSTR_LEN
    else APIC access or EPT violation
        T->>MMIO: decode mov, emulate
    else HLT
        T->>VMCS: ACTIVITY_STATE = 1 (HLT)
        T->>HV: run_until(LAPIC deadline or FOREVER)
    else forced exit while activity state is HLT
        T->>VMCS: ACTIVITY_STATE = 0, then inject if deliverable
    else triple fault or invalid guest state
        T->>T: log RIP and exit 1
    end
    T->>VMCS: VMENTRY_IRQ_INFO if a vector is deliverable
    T->>HV: run_until(...)
```

`hv_vcpu_create` is called on the thread that will run that vCPU. The ARM code already documents this affinity rule and follows it (`Vcpu::with_manager` runs on the worker thread). Keep it.

`hv_vcpu_run_until(vcpu, HV_DEADLINE_FOREVER)` is the idle call when the guest is active and no LAPIC deadline is pending. A finite deadline is mach absolute time and, per the 11.1 header, programs the VMX preemption timer inside the framework. The VMM does not write `VMCS_GUEST_VMX_TIMER_VALUE` itself. A return with `VMX_REASON_VMX_TIMER_EXPIRED` (52) means the deadline fired. Use that for the LAPIC timer. HLT uses the same deadline, but the thread stays inside `run_until` (see HLT and kicks). It does not `thread::sleep`.

Exit reason is `vmcs_read(VMCS_RO_EXIT_REASON) & 0xFFFF` (bit 31 is "entry failure" and is logged separately). Qualification is `VMCS_RO_EXIT_QUALIFIC` (`0x6400`). Instruction length is `VMCS_RO_VMEXIT_INSTR_LEN` (`0x440C`). Guest linear address, when valid, is `VMCS_RO_GUEST_LIN_ADDR`. EPT fault GPA is `VMCS_GUEST_PHYSICAL_ADDRESS` (`0x2400`).

#### Exit reasons v1 handles

| Reason | Value | Action |
|---|---|---|
| Exception or NMI | 0 | Bitmap is 0, so this is unexpected. Log and stop. |
| External interrupt | 1 | A host IRQ that VMX delivered as reason 1. Inject a pending guest vector if the guest can take it; otherwise re-enter. **Not** the documented name of `hv_vcpu_interrupt`. The 11.1 `hv.h` comment says that call "Forces an immediate VMEXIT of a set of vCPUs" and does not name a reason. Record the reason actually observed on the first macOS 26 kick (once, under `VMM_TRACE_EXITS`). Do not hard-code reason 1 as the kick. |
| Triple fault | 2 | Log RIP, CR0, CR4, EFER, exit 1. Do not reboot-loop. |
| INIT | 3 | AP only: park it (see SMP). INIT of the BSP is ignored and logged once. |
| SIPI | 4 | Vector is qualification bits 7:0. Ignored if that AP is already running (second SIPI). |
| Interrupt window | 7 | Inject one pending vector, then clear `CPU_BASED_IRQ_WND`. |
| CPUID | 10 | Synthetic leaves below. Advance RIP. |
| HLT | 12 | Re-enter `hv_vcpu_run_until` with `VMCS_GUEST_ACTIVITY_STATE = 1` and the LAPIC deadline, or `HV_DEADLINE_FOREVER` if the timer is not armed. Do not spin, do not `thread::sleep`, and do not wait on a condvar for this exit. See HLT and kicks below. |
| I/O | 30 | `PioBus`. Includes string and REP (OVMF fw_cfg uses `rep insb`). |
| RDMSR / WRMSR | 31 / 32 | Policy below. |
| CR access | 28 | CR0, CR4, CR8. CR3 does not exit. On `MOV` to CR0 or CR4, write the new guest-visible value to **both** the guest CR field and the matching read shadow (`VMCS_CTRL_CR0_SHADOW` `0x6004`, `VMCS_CTRL_CR4_SHADOW` `0x6006`). Same helper as reset. |
| APIC access | 44 | LAPIC MMIO. Offset is qualification bits 11:0. |
| EPT violation | 48 | Dispatch on GPA via `read_gpa` / the write path in MMIO decode. I/O APIC, PCI BAR MMIO, and the vars flash are devices. A **write** whose GPA is inside the code window (`0xFFC84000`–`0xFFFFFFFF`) is ignored: do not decode it as a device and do not hand it to `CfiPflash`. RAM does not take this exit (`run_until` swallows EPT faults on `hv_vm_map`'d pages). Anything else is a logged unmapped access. |
| EPT misconfig | 49 | Fatal. Means we wrote a bad `hv_vm_map` flag. |
| Invalid guest state | 33 | Fatal, with the VMCS guest fields dumped. This is the usual "EFER.LMA vs entry controls" bug. |
| XSETBV | 55 | Allow `XCR0` of `1` or `3` only. Anything else injects `#GP(0)`. |
| Task switch | 9 | Fatal in v1. FreeBSD long mode does not task-switch; OVMF should not either once unrestricted guest is on. |
| VMCALL and other VMX instructions | 18–27 | Inject `#UD`. VMX is hidden. |
| RDPMC | 15 | Inject `#GP(0)`. |
| MWAIT / MONITOR | 36 / 39 | Inject `#UD`. Not advertised. |
| WBINVD | 54 | Ignore (treat as a nop) so firmware cache flushes do not die. |
| Preemption timer | 52 | LAPIC timer tick. |

String I/O uses the hardware-captured `VMCS_RO_IO_RCX`, `VMCS_RO_IO_RSI`, `VMCS_RO_IO_RDI`, and `VMCS_RO_IO_RIP` rather than a second decoder. The handler performs `RCX` accesses of the width in the qualification (bits 2:0), steps RSI or RDI by the width according to `RFLAGS.DF`, and writes the registers back. Non-string I/O reads the port, width, and direction from the qualification (bit 3 = IN, bits 31:16 = port) and uses RAX.

Unconditional I/O exiting (`CPU_BASED_UNCOND_IO`) is on. No I/O bitmap. Boot is thousands of port accesses, not millions.

#### Controls

Read constraints with `hv_vmx_vcpu_get_cap_write_vmcs` (macOS 11.0+, documented in `hv_vmx.h`). The header's mask rule is:

- `allowed_0 = 0`, `allowed_1 = 0` → bit must be clear
- `allowed_0 = 0`, `allowed_1 = 1` → either
- `allowed_0 = 1`, `allowed_1 = 1` → bit must be set

```rust
fn write_vmcs(vcpu: u64, field: u32, desired: u64) -> HvResult<()> {
    let (must_1, may_1) = cap_write(vcpu, field)?;
    let value = (desired | must_1) & may_1;
    check_hv(unsafe { hv_vmx_vcpu_write_vmcs(vcpu, field, value) })
}
```

For the capability words from `hv_vmx_read_capability` (pin-based, proc-based, proc-based2, entry, exit), the packed encoding used by QEMU's HVF backend matches this header's `HV_VMX_CAP_*` enum: low 32 bits are the forced-1 bits, high 32 bits are the allowed-1 bits. Apply the same formula. Prefer `get_cap_write_vmcs` when writing an actual VMCS field; it is per-vCPU and is the API the header tells you to obey.

Requested primary controls: HLT exiting, unconditional I/O, MSR bitmaps, CR8 load/store exiting, RDPMC exiting, MWAIT and MONITOR exiting, secondary controls enabled, interrupt-window exiting only while a vector is pending and blocked. CR3-load and CR3-store exiting **off** (EPT). PAUSE exiting off. TSC offsetting on with offset 0 so `RDTSC` does not exit (`CPU_BASED_RDTSC` clear).

Requested secondary controls: EPT and unrestricted guest must be available (`CPU_BASED2_EPT`, `CPU_BASED2_UNRESTRICTED`). Fail startup if `hv_vmx_read_capability(HV_VMX_CAP_PROCBASED2)` does not offer both; every supported Intel Mac has them, and OVMF real mode is impossible without unrestricted guest. Do **not** set x2APIC, APIC-register virtualization, virtual-interrupt delivery, VMCS shadowing, or XSAVES. Do **not** set "virtualize APIC accesses" by hand; call `hv_vmx_vcpu_set_apic_address(vcpu, 0xFEE0_0000)` and let the framework own that bit and `VMCS_CTRL_APIC_ACCESS`. If the call fails, leave `0xFEE00000` unmapped and handle it as an EPT violation instead. One path has to work; the APIC-access path is the one to implement first because the qualification carries the offset.

Pin-based: external-interrupt exiting and NMI exiting on, so host IRQs and NMIs leave the guest. NMI-window exiting off. Posted interrupts off.

Entry/exit controls: save/load EFER and PAT if the capability allows, because we intercept EFER and must keep `VMCS_GUEST_IA32_EFER` coherent. `VMENTRY_GUEST_IA32E` is set only when the guest has enabled long mode (EFER.LME and CR0.PG). Host entry controls are left as the framework initialized them. Do not write `VMCS_CTRL_EPTP`. The EPT root belongs to `hv_vm_map`. On the first vCPU, read EPTP back; a zero means the framework has not installed a pointer yet and is a startup failure, not a cue to write one. `get_cap_write_vmcs` on EPTP is expected to reject changes. Confirm that once on macOS 26 and keep the "do not write" rule.

MSR bitmap: one host page, all bits 1 (exit), then clear the bits for the native MSRs below. Store the **host virtual address** into `VMCS_CTRL_MSR_BITMAPS` (`0x2004`). That is the HVF convention (QEMU's HVF backend passes the host VA; the framework translates it). If `hv_vmx_vcpu_write_vmcs` returns `HV_BAD_ARGUMENT`, turn MSR bitmaps off and emulate every MSR access. Boot still works; syscall MSRs will just exit.

Exception bitmap: 0.

CR0 and CR4 guest/host masks: all ones (every write exits) until the first FreeBSD boot is known-good. Then the mask can drop bits that are pure guest state (CR0.MP, CR4.OSFXSR) if the exits show up in the reason histogram. The fields are `VMCS_CTRL_CR0_MASK` (`0x6000`) and `VMCS_CTRL_CR4_MASK` (`0x6002`).

A mask bit of 1 does not only trap the write. Per the SDM, `MOV` from CRn returns the **read shadow** for every bit set in the mask (`VMCS_CTRL_CR0_SHADOW` `0x6004`, `VMCS_CTRL_CR4_SHADOW` `0x6006`). Mask all-ones with the framework default shadow of 0 means OVMF and FreeBSD read CR0 as 0 after they have set PE/PG, and protected mode fails even though VM-entry succeeded. The same hole is CR4.PAE and CR4.OSXSAVE.

On every change of the guest-visible CR0 or CR4, write the guest CR field and the matching shadow to the **same** value. The changes are: BSP reset, a reason-28 `MOV` to CRn, the PR2 path that plants long mode, and the EFER.LME+PG path (that handler re-publishes CR0 in the same place it sets `VMENTRY_GUEST_IA32E`). One helper owns all of them:

```rust
/// v1 masks are all-ones, so the shadow equals the guest-visible value.
fn publish_cr(guest_visible: u64) -> (u64 /* guest CR */, u64 /* shadow */) {
    (guest_visible, guest_visible)
}
```

A library test (no HVF) runs that helper for CR0 with PE (bit 0), CR0 with PE|PG (bit 31), and CR4 with PAE (bit 5), and asserts the shadow equals the guest field in those bits. Dropping mask bits later requires the shadow to carry the bits that stay masked; the helper grows a `shadow = (guest & mask) | (shadow & !mask)` arm at that point, and the test keeps the all-ones case.

CR0 fixed bits come from `HV_VMX_CAP_CR0_FIXED0` / `FIXED1`. Unrestricted guest allows PE and PG to be clear even if FIXED0 names them; the algorithm is: start from FIXED0, clear PE and PG for the reset state, set ET/CD/NW for the classic reset value `0x60000010`, and OR back any FIXED0 bit that is not PE or PG (NE in particular). If VM-entry then fails with reason 33, the dumped fixed bits tell us which extra bit the 26 framework requires. Do not hard-code a CR0 that skips this read. The shadow written at reset is this same computed value, not 0.

#### Reset state of the BSP

Written partly through `hv_vcpu_write_register` and partly through VMCS, because the register enum has selectors and control registers but segment bases and access rights live in the VMCS (`hv_arch_x86.h` stops at `HV_X86_XCR0`).

| State | Value |
|---|---|
| `HV_X86_RIP` | `0xFFF0` |
| `HV_X86_RFLAGS` | `2` |
| `HV_X86_CR0` | computed above, PE=0, PG=0 |
| `VMCS_CTRL_CR0_SHADOW` | the same value as `HV_X86_CR0` |
| `HV_X86_CR3` | `0` |
| `HV_X86_CR4` | `0` subject to CR4 FIXED0/FIXED1, VMXE clear |
| `VMCS_CTRL_CR4_SHADOW` | the same value as `HV_X86_CR4` |
| `HV_X86_XCR0` | `1` (x87) |
| `HV_X86_DR7` | `0x400` |
| CS selector / base / limit / AR | `0xF000` / `0xFFFF0000` / `0xFFFF` / `0x009B` |
| DS, ES, SS, FS, GS | selector `0`, base `0`, limit `0xFFFF`, AR `0x0093` |
| LDTR, TR | AR unusable (bit 16 set) |
| GDTR, IDTR | base `0`, limit `0xFFFF` (`HV_X86_GDT_*`, `HV_X86_IDT_*`) |
| EFER | `0`, and `VMENTRY_GUEST_IA32E` clear |
| Activity | `VMCS_GUEST_ACTIVITY_STATE = 0` (active) |
| Interruptibility | `0` |
| `IA32_APIC_BASE` | `0xFEE0_0000 \| BSP \| APIC_ENABLE` for vCPU 0 |

Linear address at reset is `0xFFFF0000 + 0xFFF0 = 0xFFFFFFF0`, inside the code flash. The payload path (PR2) does not use this state; it plants long mode. The UEFI path uses only this state.

#### CPUID

Keep capability and topology leaves synthetic; only the CPU brand string is passed through for display. The four supported Macs do not have the same feature set (AVX-512 on the 2019 Mac Pro and on Ice Lake; no AVX-512 on the 2019 16-inch MacBook Pro).

| Leaf | Result |
|---|---|
| `0x00000000` | Highest leaf `0x16`. Vendor `GenuineIntel` so FreeBSD's Intel errata checks stay on the Intel path. |
| `0x00000001` | EAX = `0x000906E0`: family 6, extended model `0x9` and model `0xE` (model `0x9E`, Kaby Lake / Coffee Lake class), stepping 0. EBX: brand index 0, CLFLUSH line size EBX[15:8] = **8** (64-byte line; required because EDX.CLFSH is set), EBX[23:16] = `ncpus` (legacy logical-processor count, consistent with leaf `0xB`), initial APIC ID EBX[31:24] = vCPU index (the xAPIC id). EDX: FPU, VME, DE, PSE, TSC, MSR, PAE, CX8, APIC, SEP, MTRR, PGE, CMOV, PAT, CLFSH, MMX, FXSR, SSE, SSE2. ECX: SSE3, SSSE3, **CX16 (bit 13, CMPXCHG16B)**, SSE4.1, SSE4.2, POPCNT, XSAVE, hypervisor (bit 31). CX16 is set because it is baseline amd64 and every listed Tahoe Intel Mac has it. OSXSAVE (bit 27) is 1 only when guest CR4.OSXSAVE is 1. **VMX (bit 5) is 0. AVX (bit 28) is 0.** |
| `0x00000004` | Subleaf 0 returns EAX = EBX = ECX = EDX = 0. That is "no deterministic cache parameters," not a made-up L1/L2. Further subleaves are not consulted once EAX[4:0] is 0. |
| `0x00000007` | Subleaf 0 EAX = 0 (no further subleaves). EBX/ECX/EDX = 0. No AVX2, no SMEP/SMAP in v1 (SMAP can be added later without a machine change; it is not required to reach the installer). |
| `0x0000000B` | Level types are invalid (0), SMT (1), and core (2). There is no package type; the package id is whatever remains above the core shift. Subleaf 0, SMT: EAX[4:0] shift = **0** (one thread, so bit 0 is not an SMT bit), EBX[15:0] = 1, ECX level type = 1, level number = 0, EDX = x2APIC id = vCPU index. Subleaf 1, core: EAX[4:0] shift = **4** (covers the parser max of 16 vCPUs), EBX[15:0] = `ncpus`, ECX level type = 2, level number = 1, EDX = vCPU index. Subleaf >= 2: EAX = EBX = ECX = 0 (type invalid ends the walk), EDX = vCPU index. |
| `0x00000015` | TSC / crystal ratio measured once on the host at process start (invariant TSC). EAX denominator, EBX numerator, ECX crystal Hz if the host leaf provides it, else a measured core Hz in ECX and ratio 1/1. |
| `0x00000016` | Base/max/bus MHz derived from the same measurement. |
| `0x40000000` | EAX = `0x40000001`. EBX/ECX/EDX = `b"vmm-intel\0\0\0"` (12 bytes). Not KVM, not bhyve, not Hyper-V. FreeBSD ignores an unknown vendor. |
| `0x40000001` | EAX = 0. No enlightenments in v1. |
| `0x80000000` | Highest `0x80000008`. |
| `0x80000001` | EDX: NX, long mode (`LM`), syscall (`SYSCALL`). ECX: `LAHF/SAHF`. No SVM, no LZCNT requirement. |
| `0x80000002`–`4` | Host CPU brand string, cached from the host extended CPUID leaves. Falls back to `"Cube x86_64"` if unavailable. This does not expose additional host instruction features. |
| `0x80000007` | Invariant TSC (EDX bit 8) = 1. |
| `0x80000008` | Physical 36, linear 48. v1 does not use 5-level paging. |
| `0x0000000D` | Subleaf 0: EAX = `0x3` (x87 \| SSE), EBX = ECX = `0x240` (576 bytes), EDX = 0. Subleaf 1: EAX = 0 (no XSAVEOPT, XSAVEC, XSAVES). No YMM, no AVX-512 subleaves. |

`XSETBV` rejects every `XCR0` other than `1` and `3`, so the guest cannot turn on YMM. With YMM clear in `XCR0`, AVX instructions `#UD` in hardware even though we do not decode them. `hv_vcpu_read_fpstate` / `hv_vcpu_write_fpstate` size themselves from the **host** XSAVE area (the header says the buffer format is the host feature set). That buffer is internal. It is never described by guest CPUID leaf `0xD`.

RDRAND and RDSEED are not exited (`CPU_BASED2_RDRAND` and `CPU_BASED2_RDSEED` left clear) and are **not** advertised. A guest that ignores CPUID and executes them gets host behavior on these 2019+ Macs, which all have both. Advertising them is unnecessary for FreeBSD and would be a lie on a hypothetical host that lacked them.

#### MSRs

Native (`hv_vcpu_enable_native_msr`, and the bitmap bit cleared) so FreeBSD's syscall path does not exit on every `SWAPGS`:

- `IA32_FS_BASE` `0xC0000100`, `IA32_GS_BASE` `0xC0000101`, `IA32_KERNEL_GS_BASE` `0xC0000102`
- `STAR` `0xC0000081`, `LSTAR` `0xC0000082`, `CSTAR` `0xC0000083`, `SFMASK` `0xC0000084`
- `SYSENTER_CS/ESP/EIP` `0x174`–`0x176`
- `IA32_PAT` `0x277`
- `IA32_TSC` `0x10` only if `hv_vcpu_enable_native_msr` accepts it; otherwise TSC stays on the non-exiting `RDTSC` path and MSR writes of `IA32_TSC` adjust `VMCS_CTRL_TSC_OFFSET`

Intercepted:

| MSR | Policy |
|---|---|
| `IA32_EFER` `0xC0000080` | Stored by the VMM. LME/NX/SCE allowed. On LME+PG, set `VMCS_GUEST_IA32_EFER` and `VMENTRY_GUEST_IA32E`, and re-publish CR0 through `publish_cr` so the CR0 shadow still matches PG. Writing LMA directly is ignored (hardware sets it). **Not** native: a native EFER desynchronizes the entry control and fails VM-entry with reason 33. |
| `IA32_APIC_BASE` `0x1B` | Emulated. Address fixed at `0xFEE00000`. BSP bit only on vCPU 0. x2APIC enable (bit 10) raises `#GP`. |
| `IA32_FEATURE_CONTROL` `0x3A` | Reads 0 (VMX disabled and locked). Writes ignored. |
| `IA32_MISC_ENABLE` `0x1A0` | Reads a fixed value with fast-strings set. Writes ignored. |
| `IA32_MTRRCAP` `0xFE` | Read-only. Low byte (VCNT) = 8. Bit 8 (FIX) = 1, so the fixed-range MSRs below are valid. Writes inject `#GP(0)`. OVMF and FreeBSD read this before any `0x200`–`0x2FF` write; under the unknown-MSR rule a missing cap would `#GP` that probe. |
| Variable MTRRs `0x200`–`0x20F` (8 pairs), `IA32_MTRR_DEF_TYPE` `0x2FF`, fixed range `0x250`, `0x258`, `0x259`, `0x268`–`0x26F` | Stored and returned. EPT does not honor guest MTRRs. The writes must succeed. `0x250` is the fixed range, not a variable MTRR. |
| x2APIC range `0x800`–`0x8FF` | `#GP`. CPUID does not advertise x2APIC. |
| Anything else unknown | **`#GP(0)` on both RDMSR and WRMSR**, and log the index once. That is the only default. OVMF probes by catching `#GP`; returning 0 hides the miss and changes SEC/DXE. Promote an index to "read 0 / write ignore" only after a trace names it. The first boot produces that list; do not pre-swallow every index. The rows above (including `IA32_FEATURE_CONTROL` and `IA32_MISC_ENABLE`) are the explicit exceptions, not this row. |

#### Interrupt injection

There is no `hv_gic_set_spi`. Injection is a VMCS write on the **owning** thread, before the next `hv_vcpu_run_until`:

```rust
// VMCS_CTRL_VMENTRY_IRQ_INFO = 0x4016
// type 0 = external interrupt, bit 31 = valid. Vector in bits 7:0.
let info = (vector as u64) | IRQ_INFO_EXT_IRQ | IRQ_INFO_VALID;
hv_vmx_vcpu_write_vmcs(vcpu, VMCS_CTRL_VMENTRY_IRQ_INFO, info)?;
```

Do not inject when any of these hold: `RFLAGS.IF = 0` (and the vector is not an NMI; v1 injects no NMIs), `VMCS_GUEST_INTERRUPTIBILITY` has STI or MOV-SS blocking, or `VMCS_RO_IDT_VECTOR_INFO` is valid (an event was in progress; re-enter and wait). In those cases set `CPU_BASED_IRQ_WND` and inject on `VMX_REASON_IRQ_WND`.

Other threads (UART RX, virtio used-queue, LAPIC timer on a different vCPU's ICR) do not write the VMCS. They latch a pending kick, `notify` the condvar below, and call `hv_vcpu_interrupt(&id, 1)`. That call forces a VM-exit only while the owning thread is inside `hv_vcpu_run_until`. It does not wake a thread that has already returned, and the 11.1 header does not name the exit reason. The owning thread injects on the next loop, after clearing HLT activity state if it was set.

#### HLT and kicks

`hv_vcpu_interrupt` is not a userspace wake. `VcpuManager` in `src/vcpu.rs` already documents the ARM form of this: `hv_vcpus_exit` only interrupts `hv_vcpu_run`, and the manager pairs it with `wfi_cv` because `thread::sleep` is not woken. The fork keeps that split and changes the symbol.

HLT (reason 12), including PR2's payload which `HLT`s before any APIC exists:

1. Do not block the vCPU thread in userspace. Do not call `thread::sleep`.
2. If a kick or a guest interrupt is already latched, handle it immediately with activity state left at 0.
3. Otherwise write `VMCS_GUEST_ACTIVITY_STATE = 1` (HLT; reset is 0, active) and call `hv_vcpu_run_until`. The deadline is the next LAPIC event, or `HV_DEADLINE_FOREVER` when the timer is masked or not yet implemented (PR2).
4. On return, read `VMCS_RO_EXIT_REASON`. Reason 52 is the LAPIC deadline. Any other reason while activity state is still HLT may be the forced exit. Log that reason the first time macOS 26 produces it. Do not assume it is 1.
5. Clear activity state to 0 **before** injecting. Then take the interrupt-window / IF checks in the previous section. If the guest is still halted and nothing is pending, go back to step 3.

The userspace condvar (`wfi_cv`) is not a second HLT implementation. It is the wait for threads that are **not** inside `run_until`: an AP parked before `hv_vcpu_create`, and the gap is covered by the pending flag in step 2 rather than by sleeping. Every kick path does three things: set the flag, `wfi_cv.notify_all()`, and `hv_vcpu_interrupt`. The notify wakes the parked thread. The interrupt is the backstop only while a thread is inside `run_until`. The host console thread (stdin, `VMM_UART_IN` at 50 ms, `Ctrl-]`) runs off the vCPU thread and uses this kick; the vCPU thread drains the mailbox after the forced exit and re-enters HLT if the guest is still halted.

#### MMIO decode

Port I/O does not need a decoder. LAPIC, I/O APIC, virtio BARs, and pflash do. v1 decodes, in real mode, 32-bit protected mode, and 64-bit long mode:

- `MOV r/m, r` and `MOV r, r/m`, widths 1, 2, 4, and 8, including REX.W
- `MOV r/m, imm`
- `MOVZX` / `MOVSX` (FreeBSD drivers use these on PCI config and on the 16550)

The faulting instruction's GPA is computed first. When CR0.PG is set, walk CR3 with the current PAE / 4-level / 64-bit mode (v1 has no 5-level). When PG is clear, CS.base + RIP is the GPA, with the usual 16-bit IP wrap in real mode. The bytes then come from one GPA read, `read_gpa`, not from the RAM allocation alone:

| GPA | Result |
|---|---|
| RAM window `[0, ram_size)`, including the VGA hole (same host buffer) | `GuestMemory` |
| Code flash `[0xFFC84000, 0xFFC84000 + 3653632)` | The host buffer mapped `READ\|EXEC`. OVMF executes from this window (XIP) while it touches the varstore. A fetch that misses it looks like an undecoded fault and stops the vCPU on the first CFI access. |
| Anything else, including the varstore at `0xFFC00000` | Unmapped. The decoder has no bytes. Log and stop that vCPU. Do not substitute `0xFF` for an instruction fetch. |

`GuestMemory` is only the RAM allocation at GPA 0. A write EPT fault inside the code window is ignored and is not decoded as a device (same rule as the EPT-violation row and the firmware paragraph). Anything else (string MMIO, `LOCK`, MMX/SSE moves) logs the bytes and stops that vCPU. OVMF and FreeBSD device drivers do not need those for this machine. The decoder is unit-tested from byte strings without HVF, including a fetch whose GPA is in a fake code-flash buffer rather than the RAM buffer.

#### SMP

Default `--cpus` stays 1, matching `src/main.rs`. The FreeBSD command line passes `--cpus 2`. The parser still accepts 1..=16 so the LAPIC ID space is not a dead end; v1's integration test uses 2.

vCPU 0 is created at boot in the reset state above. vCPUs 1..n are **not** created yet. Their threads block on the same kind of slot `VcpuManager` uses for PSCI `CPU_ON` (`src/vcpu.rs`, `wait_for_boot`). When vCPU 0 writes the ICR with delivery mode INIT to APIC ID `k`, the slot records "wait for SIPI". A following SIPI (delivery mode 6, vector `V`) publishes entry real-mode CS:IP = `V << 12` (selector `V << 8`, base `V << 12`, RIP 0) and wakes the thread. The thread then `hv_vcpu_create`s and enters unrestricted real mode at that address. A second SIPI while the AP is running is ignored. INIT of a running AP drops it back to the parked state (FreeBSD may restart APs). The AP's `IA32_APIC_BASE` has the enable bit and not the BSP bit.

OVMF's `MpInitLib` sends INIT-SIPI-SIPI during DXE if the MADT lists more than one CPU. SIPI therefore has to work before FreeBSD, which is why PR3 is before the firmware PR. The first OVMF smoke still uses `--cpus 1` so a SIPI bug does not hide a firmware-mapping bug.

### 4. Interrupt and time

v1 timebase is the **LAPIC timer plus the ACPI PM timer**. HPET is not implemented and not described in ACPI. The 8254 is a read stub, not the clock. This is the split OVMF and FreeBSD actually require, verified against edk2-stable202408 (the same vintage the ARM tree's `docs/freebsd-desktop.md` cites for its firmware):

- `OvmfPkgX64.dsc` sets `TimerLib` to `OvmfPkg/Library/AcpiTimerLib/BaseAcpiTimerLib.inf` for PEI/DXE, and `BaseRomAcpiTimerLib` for SEC. Delays are PM-timer reads, not TSC and not the PIT.
- `AcpiTimerLibConstructor` reads PCI `00:00.0` device id (`OvmfPlatforms.h`, `OVMF_HOSTBRIDGE_DID`). `0x1237` (i440FX) programs PIIX4 PMBA (`I440FxPiix4.h`: device `PCI_LIB_ADDRESS(0, 1, 3, …)`, config dword `0x40`) to **`0xB000`** and sets `PIIX4_PMREGMISC` at config `0x80` bit 0 (PMIOSE) **before** it reads the timer. `0x29C0` (Q35) programs ICH9 PMBASE to `0x0600`. Any other device id `ASSERT`s. The timer port is `(PciRead32(PMBA) & ~1) + ACPI_TIMER_OFFSET` with `ACPI_TIMER_OFFSET = 8`. It is `0xB008` only after that write reads back. A readable device id without a sticky PMBA is not enough: readback of 0 or `0xFFFFFFFF` makes SEC poll the wrong port, and COM1 never prints.
- `LocalApicTimerDxe` is in the DSC. OVMF switches event delivery to the LAPIC timer once the APIC is up. FreeBSD amd64 uses the LAPIC timer as the per-CPU event timer and the ACPI PM timer (`ACPI-fast`) or the TSC (invariant bit) as the timecounter. It does not need HPET when those exist.

So: no HPET table, no `0xFED00000` device. A PIT at `0x40`–`0x43` still exists as a stub because OVMF's 8254 probe and FreeBSD `attimer` touch it. Channel 0 in mode 2/3 returns a 16-bit count derived from host time at 1.193182 MHz. Writes are stored. **IRQ 0 is never asserted.** GSI 2 (the standard IRQ0 override) stays quiet.

#### GSI map

One I/O APIC at `0xFEC00000`, ID 0, version `0x11`, 24 redirection entries, GSI base 0. Index at `+0x00`, data at `+0x10`, EOI at `+0x40` if a write arrives (the version-0x20 EOI register; accept the write, v1 pins are edge or level as programmed in the redir).

| Source | GSI | Trigger | Delivery |
|---|---|---|---|
| 16550 COM1 | 4 | edge, ISA, active high | identity, no MADT override |
| RTC CMOS | none | — | polled. Do not claim IRQ 8 |
| PIT stub | none | — | counter only |
| SCI | 9 | level, active low | FADT `SCI_INT = 9`. No GPE events in v1 |
| virtio-blk `00:02.0` INTA | 16 | level, active low | `_PRT` |
| virtio-net `00:03.0` INTA | 17 | level, active low | `_PRT` |
| further virtio (extra disks, later 9p) | 18 + | level, active low | `_PRT` grows with the device |

MADT interrupt overrides: IRQ 0 → GSI 2 (conforming), IRQ 9 → GSI 9 (level, active low) for SCI. COM1 has no override.

LAPIC (per vCPU, xAPIC MMIO, software model): ID, version (`0x14`, 6 LVT entries), TPR, PPR, EOI, LDR, DFR, spurious vector (enable bit 8), ISR/TMR/IRR, ESR, ICR low/high, LVT timer, LINT0, LINT1, error, initial count, current count, divide configuration. Fixed delivery, INIT, and SIPI. No lowest-priority, no SMI, no TSC-deadline (LVTT bit 18 is rejected, and CPUID does not advertise it). Timer supports one-shot and periodic. Current count is computed from host monotonic time and the programmed divide, not from a thread that ticks every count. EOI clears the highest ISR bit and, for level GSIs, asks the I/O APIC whether the line is still high (level re-assert).

CR8 reads and writes are the TPR. That is why CR8 exiting is on.

#### 8259

OVMF writes ICW1–ICW4 to `0x20`/`0x21` and `0xA0`/`0xA1` before it masks the PIC and switches to the I/O APIC. v1 implements those writes and the IMR, and returns the stored IMR/IRR on reads. It never raises LINT0. MADT flags include `PCAT_COMPAT`. If a future trace shows OVMF waiting on a virtual-wire timer IRQ before the I/O APIC is enabled, the fix is to pulse LINT0 from the PIT stub; that change stays inside the PIC and does not move the GSI map. It is not in the v1 critical path: OVMF's `TimerLib` is the PM timer, which is polled.

### 5. PCI and virtio

#### Why i440FX

Stock `edk2-x86_64-code.fd` (OvmfPkgX64, not the microvm build, not CloudHV) will not bring up its timer on a custom host bridge. Presenting Q35 (`8086:29C0`) would also force PCIEXBAR at `PcdPciExpressBaseAddress` `0xE0000000` (256 MiB ECAM) and an ICH9 LPC at `00:1f.0`. v1 does not implement ECAM. Presenting i440FX keeps every config access on `0xCF8`/`0xCFC`, which OVMF's i440FX `PciLib` uses for the whole boot.

| BDF | ID | Role |
|---|---|---|
| `00:00.0` | `8086:1237` class `0x060000` | i440FX host. PAM `0x59`–`0x5F` are RAM-backed bytes, default 0. OVMF writes them; v1 does not alias `0xC0000` as ROM. |
| `00:01.0` | `8086:7000` class `0x060100` | PIIX3 ISA. Config bytes stick. PIRQ routes `0x60`–`0x63` are stored and not consulted; `_PRT` is the interrupt map. |
| `00:01.3` | `8086:7113` class `0x068000` | PIIX4 PM. Config dword `0x40` (PMBA) resets to 0 and **must read back** what the guest wrote (`0xB000` from `AcpiTimerLibConstructor`). Config byte `0x80` bit 0 is PMIOSE and must read back too. Until that bit is set, `0xB000`–`0xB00B` are inert (`0xFF` reads, writes ignored). After it is set, PM1a_EVT is PMBA, PM1a_CNT is PMBA+4, and the PM timer is `(PMBA & ~1) + 8`. |
| `00:02.0` | `1AF4:1042` rev 1 | virtio-blk, non-transitional. Subsystem device id `2`. Class `0x010000`. Pin INTA. |
| `00:03.0` | `1AF4:1041` rev 1 | virtio-net, non-transitional. Subsystem device id `1`. Class `0x020000`. Pin INTA. |
| `00:04.0` onward | `1AF4:1042` or later device ids | extra `--disk` / `--cdrom`, then follow-up 9p / rng / input. |

No MCFG table, so the guest is not told about ECAM. CAM is port `0xCF8` (address, bit 31 enable, bus/dev/fn/reg) and `0xCFC` (data), little-endian, with the standard sub-dword byte enables. Bus number other than 0 returns `0xFFFFFFFF`.

Minimal CAM is a PR4 dependency, not a PR5 one. SEC touches three things before COM1: `00:00.0` DID `8086:1237`, `00:01.3` PMBA/IOSE readback, and the I/O window that stays inert until IOSE. `00:01.0` (PIIX3 ISA, config bytes stick, no BAR decode) lands in the same `pci.rs` because it is not virtio and not `_PRT`. virtio-pci, BAR placement, and `_PRT` stay in PR5. A library test writes `0xB000` to config `0x40` and sets `0x80` bit 0, then reads the PM timer at the address `(pmba & !1) + 8` from that same register. Hard-coding `0xB008` in the dispatcher without this readback is a bug. FADT `PM_TMR_BLK` is `0xB008` because that is the value the constructor writes; the live decoder still uses the register.

#### virtio-pci 1.0

Non-transitional device ids (`0x1040 + virtio id`) so there is no legacy I/O BAR. Capability list is vendor-specific (PCI cap id `0x09`) only. **No MSI capability (`0x05`) and no MSI-X capability (`0x11`).** Interrupt pin register = 1 (INTA). FreeBSD `virtio_pci` falls back to INTx when MSI-X is absent. INTx is one wire into the I/O APIC; MSI-X is a LAPIC memory write with destination mode, delivery mode, and the `0xFEE00000` range as a DMA target. That is a second APIC path. v1 does not take it.

BAR0 is 32-bit, non-prefetchable, 16 KiB (`0x4000`), naturally aligned. The guest programs the address inside `0xC0000000`–`0xFEBFFFFF`. Memory-space enable and bus-master enable in the command register gate access. bus-master clear means the device drops notifications and does not touch guest memory.

| Region | BAR0 offset | virtio cfg type | Contents |
|---|---|---|---|
| Common cfg | `0x0000` length `0x38` | 1 | `virtio_pci_common_cfg` through `queue_device` |
| Notify | `0x1000` length 2 | 2 | `notify_off_multiplier = 0`. A 16-bit write is the queue index. |
| ISR | `0x2000` length 1 | 3 | Bit 0 queue, bit 1 config. Read clears and drops INTx if the result is 0. |
| Device cfg | `0x3000` | 4 | blk: capacity `u64` and the blk-size fields the current device already exposes. net: `mac[6]` + `status` `u16`. |

`notify_off_multiplier = 0` is legal and keeps the BAR small. FreeBSD's modern driver supports it.

The queue processor is the code already in `VirtQueue::descriptors`, `pending_count`, and `publish_used` (`src/devices/virtio/mod.rs`). `VirtioBlock::process_queue` (`src/devices/virtio/block.rs`) and the net equivalent become methods on a backend that does not implement `MmioDevice` and does not call `hv_gic_set_spi`. A `VirtioPciTransport` owns common-cfg, ISR, and the BAR dispatch. On notify it calls `backend.notify(queue)`. When the backend publishes a used element it calls `transport.raise()`, which sets ISR bit 0 and `ioapic.set_level(gsi, true)`. The guest's ISR read clears the level. PCI command bit 10 (interrupt disable) masks the pin without clearing ISR.

Feature bits stay what the ARM block device already offers: `VIRTIO_F_VERSION_1`, `VIRTIO_BLK_F_FLUSH`, `VIRTIO_BLK_F_SIZE_MAX`, `VIRTIO_BLK_F_SEG_MAX`, `VIRTIO_BLK_F_BLK_SIZE`, and `VIRTIO_BLK_F_RO` when the backend is read-only. Queue size stays 128, `SEG_MAX` 126. No `VIRTIO_F_ACCESS_PLATFORM`, no packed rings, no `VIRTIO_F_RING_PACKED`. Indirect descriptors stay available because the walker already implements `VRING_DESC_F_INDIRECT` and the ARM device offers `VIRTIO_RING_F_INDIRECT_DESC`. Net offers `VIRTIO_F_VERSION_1`, `VIRTIO_NET_F_MAC`, `VIRTIO_NET_F_STATUS`, and the 12-byte `virtio_net_hdr_v1` the current `net.rs` already uses. Do not add checksum offload or mergeable buffers in the port; FreeBSD negotiates what we offer, and adding a feature the backend does not honor is how this class of bug looks.

`BlockBackend`, `RawFileBackend`, and the COW backend stay. Locks stay (exclusive for writable and COW overlays, shared for read-only and COW bases), including the "don't reinitialize a truncated overlay" rule in `cow.rs`.

### 6. Firmware boot

#### Files

`make fetch-uefi` downloads, from the same QEMU tag the ARM Makefile pins (`v9.2.0`):

- `pc-bios/edk2-x86_64-code.fd.bz2` → `firmware/OVMF_CODE.fd`, must be 3653632 bytes
- `pc-bios/edk2-i386-vars.fd.bz2` → `firmware/OVMF_VARS.fd`, must be 540672 bytes

The ARM URL shape is `https://github.com/qemu/qemu/raw/v9.2.0/pc-bios/<name>.bz2`. If that tag has only `.xz` for these two names, the script accepts `.xz` as a fallback. A size mismatch is an error, not a pad. Default `--uefi` path is `firmware/OVMF_CODE.fd`.

#### fw_cfg

Transport is PIO, not the ARM MMIO block at `0x09020000`:

| Port | Access | Behavior, same as QEMU x86 |
|---|---|---|
| `0x510` | write 16 | selector, byte-swapped (big-endian on the wire) |
| `0x511` | read 8 | next data byte |
| `0x514` | write 32 | DMA address high, big-endian |
| `0x518` | write 32 | DMA address low, big-endian, triggers DMA |

The DMA descriptor (control, length, GPA, all big-endian) and the directory record at selector `0x19` are the code in `FwCfg::do_dma` and `build_file_dir`. Signature selector `0` is `b"QEMU"`. ID selector `1` is `FW_CFG_VERSION | FW_CFG_VERSION_DMA` (value 3) as a little-endian `u32`, which is what the current constructor writes. Files, in order:

| File | Why |
|---|---|
| `etc/e820` | Array of packed `{u64 addr, u64 size, u32 type}` little-endian, matching the map in section 2. OVMF PlatformPei prefers this over CMOS when the file exists. |
| `etc/acpi/rsdp` | ACPI 2.0 RSDP, revision 2, RSDT address 0, XSDT filled in by the loader. |
| `etc/acpi/tables` | XSDT, FADT, MADT, DSDT concatenated. |
| `etc/table-loader` | QEMU linker script, 128-byte entries: command 1 allocate, 2 add-pointer, 3 add-checksum. RSDP allocated in FSEG (zone 2) at 16-byte alignment. Tables allocated in HIGH (zone 1) at 64-byte alignment. |

No `etc/fdt`. No SMBIOS file in v1 (OVMF synthesizes SMBIOS if the file is absent; FreeBSD does not need our SMBIOS to reach the installer). No `opt/org.tianocore/*`.

CMOS is programmed anyway, because SEC reads it before fw_cfg:

- `0x15`/`0x16` = 640 (base memory, KiB)
- `0x17`/`0x18` and `0x30`/`0x31` = `min((ram_size - 1 MiB) / 1024, 0xFFFF)`
- `0x34`/`0x35` = extended memory above 16 MiB, in 64 KiB units
- `0x5B`–`0x5D` = 0 (nothing above 4 GiB)

#### ACPI

Generated in Rust, in the library, no `iasl` and no checked-in binary blob. Checksums are unit-tested.

- **RSDP** revision 2, OEM `VMMINTEL`.
- **XSDT** points at FADT and MADT. No HPET, no MCFG, no SSDT.
- **FADT** revision 6, reduced hardware model **clear** (we have a legacy UART and an 8042 stub). `PM1A_EVT_BLK = 0xB000` length 4. `PM1A_CNT_BLK = 0xB004` length 2. `PM_TMR_BLK = 0xB008` length 4. Those three match `(PMBA, PMBA+4, (PMBA & ~1) + 8)` for the PMBA value OVMF writes (`0xB000`); they are not a second source of truth next to config dword `0x40`. `GPE0` length 0. Flags: `WBINVD`, `PROC_C1`, `SLP_BUTTON`, `RESET_REG_SUP`. `TMR_VAL_EXT` clear (24-bit PIIX4 timer). `IAPC_BOOT_ARCH`: 8042 set, VGA not set. `RESET_REG` is I/O port `0xCF9`, width 8, value `0x06`. `SCI_INT = 9`.
- **MADT**: local APIC address `0xFEE00000`, `PCAT_COMPAT`. Type 0 for each vCPU, APIC id = index, enabled. Type 1 I/O APIC id 0 at `0xFEC00000` GSI base 0. Overrides as in the GSI table. No type 9 x2APIC structures.
- **DSDT** AML, small encoder (`Scope`, `Device`, `Name`, `Package`, resource buffer):
  - `\_S5` package `(0, 0)` so SLP_TYP 0 means soft-off. `\_S0` package `(0, 0)`.
  - `\_SB.PCI0` `_HID` `PNP0A03`, `_CRS` bus 0..0, I/O `0x0000`–`0x0CF7` and `0x0D00`–`0xFFFF`, memory `0xC0000000` length `0x3EC00000`.
  - `_PRT` packages `(slot << 16, pin 0, source 0, gsi)` for each virtio function.
  - `COM1` `_HID` `PNP0501`, `_CRS` I/O `0x3F8` length 8, IRQ 4.
  - `RTC` `_HID` `PNP0B00`, `_CRS` I/O `0x70` length 2, no IRQ.

OVMF's `AcpiPlatformDxe` installs fw_cfg tables when `etc/table-loader` is present and does not also install its built-in PIIX DSDT. That built-in DSDT references PCI hotplug and GPE registers this machine does not have. Publishing our own tables is what keeps FreeBSD's `acpi` from probing them.

#### Reset and shutdown

| Event | Detect | Result |
|---|---|---|
| S5 | PM1a_CNT (`0xB004`) write with SLP_EN (bit 13) and SLP_TYP (bits 12:10) equal to 0 | Flush disks and vars (`MmioBus::shutdown` equivalent), exit 0. |
| Reset | I/O `0xCF9` write with bit 1 set (value `0x06` or `0x0E`), or keyboard controller `0x64` command `0xFE` | Same re-exec as `finish_boot(Ok(true))` in `src/main.rs`: drop HVF, `exec` the current binary with the same argv. |
| `Ctrl-]` | UART, byte `0x1D` | Same as PL011 today: host shutdown, exit 0, guest is not shut down. |
| Triple fault | VM-exit 2 | Exit 1, no re-exec. |

Port `0x60`/`0x64` implements just enough of the 8042 for the reset command and for OVMF's existence probe (status bit 0 clear, bit 2 set when the input buffer is empty). A20 fast gate at `0x92` is a stored bit, not enforced; long mode does not use A20. Port `0x402` (OVMF `PcdDebugIoPort`, QEMU debugcon) is write-only and appended to the same host console as COM1, so a firmware build that debugs there is still visible. Port `0x80` POST writes are ignored.

PM timer: 24-bit, `3_579_545` Hz, `value = (host_ns * 3579545 / 1_000_000_000) & 0xFFFFFF`, at port `(PMBA & ~1) + 8` and only while PMIOSE is set. With OVMF's write that port is `0xB008`. Until PMIOSE is set, `0xB000`–`0xB00B` read `0xFF`. It runs whether or not the vCPU is halted. SCI is not raised on timer rollover in v1 (FreeBSD polls the counter; FADT duty and GPE lengths are 0).

### 7. Serial

16550 at `0x3F8`–`0x3FF`, IRQ 4, edge. This is the v1 console. virtio-console is not created.

Registers v1 implements: RBR/THR/DLL, IER/DLM, IIR/FCR, LCR, MCR, LSR, MSR, SCR. Divisor latch is stored and does not change host timing (TX is instant). FIFOs are enabled when FCR bit 0 is set. The software RX queue is 4096 bytes, matching the PL011 cap, while IIR reports a 16550A FIFO. LSR always has THRE and TEMT set on reads after a TX write; TX bytes go to stdout and to `--serial-log` immediately. MSR returns DCD, DSR, and CTS so openers do not wait for a modem. **Loopback (MCR bit 4) is real**: OVMF's ISA serial probe writes MCR and checks that MSR reflects it. Without loopback, OVMF skips COM1 and v1 has no console.

RX IRQ: IER bit 0, IIR priority "received data available". The line is an edge on GSI 4. `pulse(4)` on the empty→non-empty transition and again if the FIFO is still above the trigger after the guest reads IIR/RBR, which is the 16550's re-arm. Host input is the PL011 behavior, extracted so both sides cannot drift:

- `terminal::TerminalGuard::enter_raw_mode` around the run loop.
- Stdin poll thread, 100 ms `poll`, same as `Pl011Uart::with_log`.
- `Ctrl-]` (`0x1D`) calls `request_shutdown`. CR is stored as LF.
- `VMM_UART_IN`: if set, a thread reads the file every 50 ms, pushes the bytes, deletes the file. The variable is opt-in, as `docs` and `scripts/unattended-install.sh` already assume.
- `--serial-log` truncates and mirrors TX.

The stdin and inject threads call `hv_vcpu_interrupt` on vCPU 0, not `hv_gic_set_spi`.

### 8. Devices in v1, later, and never

| | Device | Notes |
|---|---|---|
| v1 | 16550 `0x3F8` | Section 7. |
| v1 | MC146818 CMOS `0x70`/`0x71` | Host UTC. DM bit selects binary vs BCD. 24-hour when set. Register `0x0D` bit 7 (VRT) set. Register `0x0A` divider default `0x26`. Century at `0x32`. No IRQ. |
| v1 | xAPIC, I/O APIC | Section 4. |
| v1 | 8259 stub, PIT stub, 8042 stub, port `0x92`, port `0x402`, port `0xCF9` | Section 4 and 6. |
| v1 | i440FX, PIIX3 ISA, PIIX4 PM | Section 5. |
| v1 | virtio-pci-blk, extra disks, `--cdrom` as read-only blk | Section 5. |
| v1 | virtio-pci-net | In-process `--net vmnet` (root), `--net vmnet-proxy`, `--net bridge`, `--net tap`, `--net mock`, `--net none`. Same mode strings as `src/main.rs`. |
| v1 | fw_cfg PIO, OVMF code map, CFI vars | Section 6. |
| v1 | TCP forward | `src/forward.rs` unchanged. |
| v1 | COW disks, `vmm-overlay` | `src/cow.rs` unchanged. |
| later | virtio-pci-9p | Re-copy `src/shared_fs/` and `virtio/p9.rs` from the recorded upstream revision. New PCI function, GSI 18 or next free, same transport. Tag and `--share` / `--share-rw` flags return with it. |
| later | ramfb + VNC | fw_cfg file `etc/ramfb` (the QEMU descriptor: address, fourcc `XRGB8888`, width, height, stride). OVMF `QemuRamfbDxe` supplies GOP. Framebuffer GPA is a reserved window at the **top of guest RAM**, not the ARM constant `0x50000000`, which collides with RAM once the guest base is 0. `vnc.rs` already reads an arbitrary GPA; re-copy it and point it at that window. Bind stays loopback, one client, as the current README requires. |
| later | xHCI + HID | PCI function, BAR0 size `MMIO_XHCI_SIZE` (`0x10000`, `src/devices/usb/xhci.rs`), INTx on the next GSI. `XhciController` is already an `MmioDevice`; the BAR dispatcher calls it. HID (`usb/hid.rs`) is unchanged. This is the FreeBSD graphical input path the ARM tree actually uses. |
| later | virtio-input, virtio-rng, virtio-console | More PCI functions on the same transport. Not required for the installer console. |
| later | Cocoa window | Re-copy `native.m` / `native.rs` from upstream at that PR. `build.rs` gains AppKit/Metal/MetalKit only then. The window attaches to the ramfb GPA and the xHCI device, same as `native::attach` does today with the framebuffer and `XhciController`. |
| never | FDT, PSCI, GICv3, PL011, PL031, virtio-mmio, ARM ELF, ARM payload, `preload.rs` MODINFO, `hv_gic_*`, `HvVcpuExit` | Not compiled, not left behind as dead modules. |

`native.m` is **not** copied in PR1 and not stubbed. A stub that still links Metal forces every serial build to compile Objective-C for a window v1 cannot use. The GUI PR brings the files back from the pinned upstream revision.

### 9. CLI

Kept, same spellings as `src/main.rs`:

- `--disk` / `-d` `PATH[,cow][,ro]`, repeatable
- `--cdrom` / `--iso` (read-only disk, not ATAPI)
- `--cow`
- `--cpus` / `-c` (default 1, max 16)
- `--ram` / `-m` (default 1024, max 3072). There is no `--memory`.
- `--net` / `-n`, `--vmnet-socket`, `--mac`
- `--forward`, `--ssh-port`
- `--uefi` / `--firmware` (default `firmware/OVMF_CODE.fd`)
- `--efi-vars`
- `--serial-log` / `--console-log`
- `--help`

Dropped in v1: `--freebsd` / `-f`, `--kernel` / `-k`, positional kernel path, `--multiuser`, `--root`, `--bootargs`, `--module`, `--cpu-model`, `--share`, `--share-rw`, `--vnc`, `--gui`, `--retina`, `--display`. `--cpu-model`'s values are Apple MIDRs (`m1`, `neoverse-n2`, …) and have no x86 meaning.

`--uefi` is required. `vmm` with no arguments prints help and exits 1. The ARM tree's default (embed the payload and run it) is a bad default once the payload is only a developer test. The developer payload is `--payload [PATH]`, defaulting to the blob `build.rs` produced. It is not in `--help`'s main path beyond one line, and the integration script is what calls it.

`--vmnet-service` and `--internal-9p-worker` stay as hidden subcommands. The 9p worker stays in the binary only once the 9p PR lands; until then the argv check is absent.

Installer command:

```sh
make vmnet-service
./target/debug/cube \
  --uefi firmware/OVMF_CODE.fd \
  --cdrom FreeBSD-14.4-RELEASE-amd64-disc1.iso \
  --disk "$HOME/VMs/freebsd-amd64/disk.img" \
  --cpus 2 \
  --ram 1024 \
  --net vmnet-proxy \
  --serial-log "$HOME/VMs/freebsd-amd64/install.log"
```

EFI vars default to `$HOME/VMs/freebsd-amd64/disk.img.vars.fd`. In-process NAT is `sudo ./target/debug/cube ... --net vmnet`, same privilege rule as `docs/entitlements.md`. After install, drop `--cdrom` and keep the disk, the vars file, and `--cpus 2`.

If the ISO asks for a root device, the console line to type is:

```text
mountroot> cd9660:/dev/vtbd0
```

`vtbd0` is the first virtio-blk (the ISO, if it was listed before the writable disk; list `--cdrom` before `--disk` so the ISO enumerates first). The runbook states this. v1 does not rewrite the ISO's `loader.conf`.

### 10. Build and test

Host toolchain: Xcode CLT that targets macOS 26, `rustc` host `x86_64-apple-darwin`. `build.rs` uses `clang -target x86_64-unknown-none -c guest/payload.S`. `make sign` is:

```sh
codesign --entitlements entitlements.plist --force -s - target/debug/cube
```

Same ad-hoc hypervisor entitlement. `make sign-networking` is unchanged and still not the default.

`Makefile` targets that fetch arm64 `kernel.txz`, arm64 memsticks, or `edk2-aarch64-code.fd` are deleted. Replacements: `fetch-uefi` (section 6), `fetch-iso` (FreeBSD 14.4-RELEASE amd64 `disc1.iso` from `https://download.freebsd.org/releases/amd64/amd64/ISO-IMAGES/14.4/`), `vmnet-service`, `sign`, `test`, `verify`.

#### What `cargo test` can do where

| Command | Apple Silicon | Intel Mac |
|---|---|---|
| `cargo test --lib` | Yes, if the library never references `hv_*`. This is a requirement of the lib split, not an accident. | Yes |
| `cargo test --bin vmm-overlay` | Yes. It only uses `vmm::cow` / `gpt`. | Yes |
| `cargo test --bin vmm` | **No.** The binary references `hv_vmx_*`, which does not link against the arm64 Hypervisor.framework. | Yes. Tests still must not call `hv_vm_create` (entitlement, one VM per process, and CI would need a signed binary). |
| `scripts/verify.py` and any `hv_vcpu_run_until` smoke | **No.** Wrong ISA. | Yes, and only there. |

Library tests that do not need HVF, and that PR1–PR7 add as they add the code:

- existing COW and GPT tests
- fw_cfg directory endianness (the test at the bottom of `fw_cfg.rs`, updated to the x86 file set)
- ACPI: RSDP checksum, FADT reset register `0xCF9` / value `0x06`, MADT length equals 2 local APICs when `cpus = 2`, DSDT `_S5` and `_PRT` present
- 16550: loopback MSR follows MCR, RX empty→non-empty produces one edge, `VMM_UART_IN` bytes appear in RBR
- PCI: write `0x80000000` to `0xCF8`, read `0xCFC` returns `0x12378086`; virtio-blk cap list contains types 1, 2, 3, 4 and not MSI-X id `0x11`
- virtio queue: `publish_used` ordering and indirect-chain rejection (already in `virtio/mod.rs`)
- e820: reserved `0xA0000`–`0x100000`, RAM does not overlap `0xFFC00000`, flash windows abut `4 GiB`
- CPUID: leaf 1 EAX `0x000906E0`, EBX CLFLUSH size 8 and APIC id = vCPU index, ECX bit 5 clear, bit 13 (CX16) set, bit 31 set, leaf 4 subleaf 0 all zeros, leaf `0xB` types 1 then 2 then 0 with shifts 0 and 4, leaf `0xD` EBX `0x240`, no AVX bit
- CR shadow: `publish_cr` keeps PE, PG, and PAE equal in the guest field and the shadow
- CFI geometry: erase at offset `0x1000` via `0x20`/`0xD0` on a 540672-byte image changes only those 4096 bytes; region count is 132; CFI `0x27` is 19, not 20
- CFI probe: `QemuFlashDetected` replay. After `0x50`, the array byte is unchanged. After `0x70`, the read is `0x00`. After `0x10`, one data byte, and `0x70`, bit `0x10` is clear and bit `0x80` is set
- PM timer: 24-bit wrap, about `3_579_545` counts per simulated second; CAM write of PMBA `0xB000` plus IOSE makes the timer appear at `(pmba & !1) + 8` and nowhere else; before IOSE, `0xB008` reads `0xFF`
- linker-loader script: entry size 128, allocate zones, checksum command covers the FADT

`scripts/verify.py` is rewritten. The arm64 preflight at line 211 is replaced with the same gate as startup: marketing major from `kern.osproductversion` == 26, `sysctl.proc_translated` clear, not `hw.optional.arm64`. It must not compare Darwin's major to 26 (macOS 26.0 is Darwin 25.0.0). `uname -m` is not the Rosetta check. It does not call `dtc` (no FDT). Phases, each its own script so a failure names the layer:

1. `scripts/check_payload.py` (PR2). Run `--payload`, require the banner string on stdout, timeout 10 s.
2. `scripts/check_uefi.py` (PR4). `--uefi` with no disk, `--serial-log` to a temp file, `--cpus 1`, timeout 60 s, require an OVMF banner or the UEFI shell prompt on COM1.
3. `scripts/check_smp.py` (PR3, can run after PR4 as well). `--cpus 2` and a payload or OVMF log line that shows the AP left `wait-for-SIPI`. The payload path is enough if it parks an AP and the BSP sends SIPI; do not block PR3 on OVMF.
4. `scripts/check_freebsd.py` (PR8). ISO plus an empty disk, timeout 10 min, require the FreeBSD loader or the mountroot / installer prompt on COM1.

The first integration check the project treats as "firmware works" is step 2. The first check it treats as "the guest works" is step 4. `scripts/verify.py --suite quick` runs `cargo test --lib`, `cargo test --bin vmm`, and steps 1–2. `--suite full` adds step 4 and, when the vmnet service is up, a proxy boot. The ARM scripts `check_desktop.py`, `check_shared_folders.py`, and the ZFS runbooks are not copied until the follow-ups that make them meaningful.

### 11. Risks

| Risk | Severity | Why it is real | Mitigation |
|---|---|---|---|
| LAPIC / I/O APIC fidelity | High | FreeBSD and OVMF both depend on EOI, level re-assert, TPR, and INIT-SIPI-SIPI. A sticky ISR looks like a hang with the vCPU in HLT. | PR3 ships a userspace APIC test that runs the ICR and the timer without HVF, plus a one-vCPU and two-vCPU payload. Exit-reason histogram (`VMM_TRACE_EXITS=1`) is on for the first firmware boots. No MSI-X in v1, so the APIC never has to decode a `0xFEE00000` DMA write from a device. |
| CPUID / XSAVE mismatch | High | `hv_vcpu_read_fpstate` is host-sized. Leaf `0xD` that reports YMM while `XSETBV` rejects YMM is a guest crash in libc. The four supported Macs do not share AVX-512. A zero leaf-1 EBX advertises CLFLUSH with a zero line size and APIC id 0 on every CPU. | Guest leaf `0xD` is exactly x87+SSE, 576 bytes. `XSETBV` allows `XCR0 ∈ {1, 3}` only. VMX, AVX, and x2APIC are clear in leaf 1 / leaf 7. Leaf 1 EBX is CLFLUSH 8 and APIC id = vCPU index. CX16 is set. Leaf 4 subleaf 0 is all zeros. Leaf `0xB` is SMT then core, not a package type. Unit test locks the bits. |
| CR0/CR4 read shadow left at 0 | High | Mask all-ones means `MOV` from CRn returns the shadow. The framework default is 0, so PE/PG/PAE reads return 0 after the guest set them and protected mode never sticks. | `publish_cr` writes the guest field and `VMCS_CTRL_CR0_SHADOW` / `CR4_SHADOW` together on reset, reason 28, the long-mode plant, and EFER.LME+PG. Library test covers PE, PG, and PAE. No HVF. |
| OVMF flash window | High | The reset vector has to land in the code FV. The ARM tree maps firmware at GPA 0 and a 64 MiB varstore at `0x04000000`; copying that layout boots nothing on x86. A padded or combined `OVMF.fd` (4 MiB with vars at the bottom) would put `0xFFFFFFF0` in the wrong half if we assumed the split sizes. The ARM erase size (256 KiB) and CFI size byte (`next_power_of_two` → 1 MiB) corrupt a 4 KiB variable reclaim and can claim bytes in the code window. `QemuFlashDetected` also rejects the device when clear-status leaves the status byte at `0x80`: `QemuFlashInitialize` returns `EFI_WRITE_PROTECTED` and PR7 cannot store a variable. CFI bytes are not what that probe reads. | Fetch script asserts 3653632 and 540672. GPA is `4 GiB - len`. Vars are CFI MMIO at 4 KiB × 132, device size 540672, CFI `0x27` = 19. Command `0x50` sets status to `0x00` and stays in read-array until `0x70`. Code is non-writable; a write fault there is ignored. The decoder fetches from the code-flash buffer. PR4's smoke is "bytes on COM1", which fails immediately if the vector is wrong. The erase unit test fails if a 4 KiB erase clears 256 KiB. The probe unit test fails if `0x70` returns `0x80`. |
| OVMF host-bridge `ASSERT` | High | `AcpiTimerLibConstructor` (edk2-stable202408) `ASSERT`s on any device id other than i440FX, Q35, or CloudHV, and the timer is what SEC uses for delays. The constructor then writes PMBA and PMIOSE and polls `(PMBA & ~1) + 8`. A DID that does not stick, or a PMBA write that reads back 0, fails before COM1. | PR4 includes minimal CAM: `8086:1237` at `00:00.0`, PMBA `0x40` and IOSE at `0x80` bit 0 on `00:01.3`, and an I/O window that is inert until IOSE. FADT `0xB008` is that formula at PMBA `0xB000`, not a parallel constant. Covered by the PCI unit test and by `check_uefi.py`. |
| FreeBSD virtio-pci feature negotiation | Medium | A feature bit the backend does not implement (mergeable RX, packed rings, IOMMU) stalls the driver after the OVMF banner already looked fine. | Offer only the bits `block.rs` / `net.rs` already implement. Non-transitional ids, so FreeBSD does not also probe a legacy I/O BAR we did not build. ISR and INTx are tested with a fake guest driver in `cargo test --lib`. |
| Installer ISO expects `cd0` | Medium | disc1 `loader.conf` on FreeBSD amd64 has historically set `vfs.root.mountfrom=cd9660:/dev/cd0`. We attach the ISO as virtio-blk (`vtbd`), which is what this tree already does for arm64, but arm64 images do not name `cd0`. | Documented mountroot command. Serial is already up, so this is a prompt, not a brick. AHCI ATAPI is a follow-up only if the prompt cannot be passed; it is not sneaked into v1. |
| No Apple Silicon CI, and no macOS 27 CI | High | The fork cannot be executed on the machines that will keep being easy to rent. macOS 27 does not boot the host at all. | The `vmm` binary `compile_error!`s unless `target_arch = "x86_64"` and `target_os = "macos"`. The library does not, so `cargo test --lib` stays the suite an Apple Silicon contributor can run, and it stays HVF-free. Startup refuses marketing major != 26 and refuses Rosetta (`sysctl.proc_translated`), which `uname -m` does not catch. Integration runs on an Intel Mac the owner still has. Do not stand up a third-party "Intel macOS in the cloud" dependency in v1. |
| Tahoe is in maintenance | Medium | Apple's usual pattern is security updates for the previous major release for a limited time, then stop. The end date is not published here and this document does not invent one. After updates stop, hypervisor bugs and vmnet bugs will not be fixed by Apple. | The README says the host OS is in maintenance and that macOS 27 is unsupported. No new hardware requirement is added that those security updates would have to carry. Pin the OVMF blob by size so a host update cannot silently change the guest firmware. |
| MSR and I/O exit storms | Low | Unconditional I/O exiting and a strict unknown-MSR `#GP` can be slow or noisy. | Histogram before any bitmap tuning. Promote MSRs only when a trace names them. syscall MSRs are native from the start. |
| `hv_vcpu_run_until` deadline behavior on macOS 26 | Low | The 11.1 header says a finite deadline uses the VMX preemption timer and returns `HV_UNSUPPORTED` if the hardware lacks it. These Macs have the timer. A 26 header could narrow the API. | First task of PR2 is to compile against the 26 SDK and confirm `hv_vcpu_run_until`, `hv_vcpu_interrupt`, and `hv_vmx_vcpu_set_apic_address` still match this document. If the deadline API has changed, a **separate** timer thread calls `hv_vcpu_interrupt`. The vCPU thread still does not `thread::sleep`; HLT stays inside `run_until` with activity state 1. Record the kick's exit reason; do not assume it is 1. |

---

## API / Interface Changes

This is a new crate, not a patch against the ARM binary. The interfaces a caller of the **library** sees, and the VMCS-facing interface the binary owns, are:

```rust
// src/lib.rs (portable, no hv_* references, no compile_error!)
pub mod acpi;      // build_tables(ram, ncpus, virtio_gsis) -> Tables
pub mod cow;
pub mod fw_cfg;    // FwCfg::from_files(&GuestMemory, files). PIO adapter in the binary.
pub mod gpt;
pub mod memory;    // GuestMemory::from_buffer, checked_offset, read, write. No hv_vm_map.
pub mod pci;       // CamBus, HostBridge, VirtioPciTransport
pub mod serial;    // Ns16550, HostConsole
pub mod virtio;    // VirtQueue, publish_used. Takes &GuestMemory.
pub mod devices;   // MmioDevice, MmioBus, PioBus. CfiPflash implements MmioDevice here.

// src/main.rs (binary only)
#[cfg(not(all(target_arch = "x86_64", target_os = "macos")))]
compile_error!("vmm-intel builds only for x86_64-apple-darwin");

// src/hypervisor/mod.rs (binary only)
pub fn vm_create() -> HvResult<()>;          // hv_vm_create(0)
pub fn map_ram(mem: &GuestMemory, gpa: u64) -> HvResult<()>; // hv_vm_map / hv_vm_protect
pub fn vcpu_create() -> HvResult<u64>;       // hv_vcpu_create(&mut id, 0)
pub fn run_until(vcpu: u64, deadline: u64) -> HvResult<()>;
pub fn kick(vcpu: u64);                      // hv_vcpu_interrupt
pub fn read_reg(vcpu: u64, reg: HvX86Reg) -> HvResult<u64>;
pub fn write_reg(vcpu: u64, reg: HvX86Reg, val: u64) -> HvResult<()>;
pub fn read_vmcs(vcpu: u64, field: u32) -> HvResult<u64>;
pub fn write_vmcs_checked(vcpu: u64, field: u32, desired: u64) -> HvResult<()>;
```

`kick` replaces every `hv_gic_set_spi` call site. Device code in the library does not call `kick`; it signals an `IrqLine` trait object that the binary implements with the I/O APIC plus `kick`. That keeps `cargo test --lib` linkable on Apple Silicon. `map_ram` is the only `hv_vm_map` / `hv_vm_protect` call. Copying `src/memory.rs` unchanged into the library would either link Hypervisor into the lib tests or fail to compile: the Intel `hv_vm_map` signature is not the arm64 one, and `new_test` lives next to that call today.

`PioBus` mirrors `MmioBus`: non-overlapping ranges, widths 1/2/4, `read`/`write` returning `Result`. Both traits live in the library. `MmioBus` is used for BARs, the I/O APIC, and pflash, and gains nothing ARM-specific.

CLI surface change relative to today's `--help`: drop the ARM boot flags listed in section 9; add `--payload` for the developer binary; require `--uefi` for a guest OS. `--ram` is unchanged.

---

## Data Model Changes

No host database. On-disk formats that move across unchanged:

- COW overlay header and cluster size in `src/cow.rs` (magic, `read_layout`, export). `vmm-overlay inspect` / `export` keep their argv.
- EFI varstore file. Format becomes the 540672-byte OVMF template (132 erase blocks of 4 KiB) instead of a 64 MiB image or a 256 KiB-block CFI chip. Old ARM `*.vars.fd` files are not readable here and must not be passed to `--efi-vars`. `CfiPflash::open` already rejects a template-length mismatch; that check stays and is the migration strategy (there is nothing to migrate). CFI byte `0x27` is 19; the operational size is 540672, not 1 MiB.
- Disk images are raw or COW. No qcow2.

Guest-visible structures that are new, all generated at boot and not persisted except EFI vars:

- E820 via fw_cfg
- RSDP / XSDT / FADT / MADT / DSDT via fw_cfg table-loader
- CMOS memory-size bytes
- PCI config space of the devices in section 5

---

## Alternatives Considered

### 1. Dual-architecture tree in `/Users/darcy/Dev/vmm` (rejected)

One `cfg(target_arch)` (or a `Board` trait used by both machines) would compile the PC on Intel and the virt machine on Apple Silicon. Rejected before this document was written, and recorded here so it is not re-opened in review. The exit path, page size, firmware map, interrupt controller, and firmware blob share no control flow worth a trait: `vcpu.rs` would be two files either way, and `main.rs` already mixes CLI with GIC addresses and FDT. A trait would either be a facade over two untested backends, or it would force the x86 path to compile on arm64 where it cannot be run. The ARM tree's CI (`scripts/verify.py` requires `platform.machine() == "arm64"`) would never execute VMX. Shipping that is how an untested `#cfg` bit-rots. The fork copies the files that are actually shared (COW, vmnet, queues) once, at a recorded revision, and lets them diverge.

### 2. Shell out to QEMU with `-accel hvf`

`qemu-system-x86_64 -accel hvf -machine q35` (or pc) already boots FreeBSD amd64 with OVMF, virtio, and vmnet-equivalent networking. We would keep none of `block.rs`, the COW locker, the UART mailbox, or the vmnet proxy protocol, and we would take a QEMU dependency the current tree deliberately does not have (`Cargo.toml` is `getrandom` and `libc` only). Debugging a guest would mean debugging QEMU's command line, not this program. It is the right answer for someone who wants a VM today and the wrong answer for a VMM this repository is. Rejected as the architecture. It remains a useful oracle: when OVMF hangs, comparing a trace against QEMU's i440FX PM ports is encouraged, and the port numbers in this document were chosen to match that oracle (`0xB000`, fw_cfg `0x510`, flash at the top of 4 GiB).

### 3. Wrap or port xhyve

xhyve is bhyve's userspace on top of Intel Hypervisor.framework. It already does VMX, an I/O APIC, and virtio. Taking it as a library would replace this Rust tree rather than fork it, and xhyve's frame is a different boot path (the FreeBSD userboot loader, not OVMF-first) with a different device model and a C codebase this project's tests do not cover. Mining it for VMCS field numbers is fine; the field numbers in this document come from Apple's `hv_arch_vmx.h`, which is the same set xhyve programs. Linking xhyve in, or making `vmm` a thin CLI over it, throws away `CfiPflash`, the virtio queue checks, COW locking, and the vmnet service protocol (`src/vmnet_proto.rs`, 1383 lines) that the ARM tree just finished. Rejected.

### 4. Virtualization.framework (`VZVirtualMachine`)

The high-level framework can boot a Linux ISO on Intel macOS with less code. It does not expose VMCS, a 16550, or a virtio queue, so the existing device code would not run inside it; the guest device model would be whatever `VZVirtioBlockDeviceConfiguration` implements. It also does not extend the life of the host: macOS 27 drops Intel, framework and all. Using it would be a different product (a GUI wrapper around Apple's VM stack) and would not reuse `src/devices/virtio/block.rs` or the COW format. Rejected for v1. Not a fallback if VMX proves hard: the fallback is a smaller v1 (one vCPU, no net) on the same VMX loop, not a second hypervisor API.

---

## Security & Privacy Considerations

The guest is untrusted. It runs in VMX non-root and can touch only GPAs the VMM mapped or emulates. `GuestMemory::checked_offset` is the DMA bound; the virtio walker already uses it and the fork keeps those checks on every descriptor, including indirect tables. A guest that programs a BAR over RAM does not get a second mapping: BAR dispatch is an EPT violation on an unmapped hole, and the hole starts at `0xC0000000`, above the highest legal RAM (`0xC0000000` itself is not RAM when the cap is 3072 MiB and the mapping length equals `ram_size`). Reject a BAR whose programmed address falls inside a `hv_vm_map` region.

Entitlements, copied from `docs/entitlements.md` and still accurate on Intel:

- `entitlements.plist` contains only `com.apple.security.hypervisor`. Ad-hoc `codesign -s -` grants that for local builds.
- `com.apple.vm.networking` must not be added to the ad-hoc file. On an ad-hoc signature that restricted entitlement makes AMFI `SIGKILL` the process at launch. In-process `--net vmnet` runs as root. Unprivileged guests use `--net vmnet-proxy` and the root `--vmnet-service`. The service rejects a uid-0 client, as it does today.
- `make sign-networking` remains the Developer-ID path and is not required for v1.

vmnet shared mode and the bridge path are the same host networking exposure as the ARM tree: the guest gets a NAT or a bridged L2 interface. `--forward` binds an explicit host address; it does not bind `0.0.0.0` unless the user wrote that. `--ssh-port` binds localhost. There is no VNC in v1, so there is no framebuffer socket. When VNC returns, it keeps the current rule (loopback only, one client, key release on disconnect).

EFI variable stores and writable disks use the existing `flock` (`CfiPflash::open`, `RawFileBackend::open`). A second process fails the open instead of sharing the file. Serial logs and `VMM_UART_IN` can contain installer keystrokes, including a root password typed during a manual install. `--serial-log` is opt-in. Do not echo RX bytes into the default stderr trace. `VMM_TRACE_BOOT` stays an explicit environment variable, as `fw_cfg.rs` already treats it.

No guest-controlled path is opened on the host except the disks, the vars file, the serial log, and the share paths (shares are not in v1). The vmnet service socket stays under `~/Library/Application Support/cube/`, the shared Cube service path.

Reset re-execs the same argv. It does not accept a new binary path from the guest. Shutdown and reset both drop the VM (`Vm::drop` calls `hv_vm_destroy`) before the process exits or execs, so a stale VM object cannot survive into the next life of the process. That ordering is what `finish_boot` comments on today and it stays.

---

## Observability

No remote metrics stack. This is a local process. The operator gets:

- The existing `[VMM]` stderr lines for maps, PCI devices, firmware sizes, and the chosen PM base.
- `--serial-log PATH` for guest TX.
- `VMM_TRACE_BOOT=1` for fw_cfg selects and PCI config writes, rate-unlimited only while debugging. Default off.
- `VMM_TRACE_EXITS=1` prints, once per second, a histogram of VM-exit reasons and a count of injected vectors. This is the tool for "is the guest spinning on I/O or sitting in HLT".
- On any fatal exit (triple fault, reason 33, undecoded MMIO): RIP, CR0, CR3, CR4, EFER, exit qualification, and the instruction bytes. One screen, then exit 1.
- Guest exec time comes from `hv_vcpu_get_exec_time` (present since 10.10). The 11.1 `hv.h` entry says "Must be called by the owning thread," the same rule as `hv_vmx_vcpu_read_vmcs` and `hv_vcpu_read_register`. Each vCPU thread stores the value once, on that thread, immediately before it leaves `run_until` for the last time (shutdown, reset, or fatal exit). Process shutdown only prints the stored values next to wall time. The main thread does not call the API after the workers have exited.

There is no alert sink. A non-zero exit status is the alert, and `scripts/check_uefi.py` / `check_freebsd.py` turn a missing banner into a failing test with the retained serial log path printed, the way `scripts/verify.py` already retains logs.

---

## Rollout Plan

There is no feature flag in the Apple Silicon product, because that product does not change. Rollout is the fork's own PR sequence (section PR Plan). Each PR builds and passes `cargo test --lib` on its own. PR2 is the first PR that needs an Intel Mac and a signed binary. PR4 is the first PR that needs the OVMF blobs. PR8 is the first PR that needs a FreeBSD ISO.

Rollback of a bad PR is `git revert` on the fork. There is no shared database and no on-disk format change except the new vars-file size, which is per-VM and created on first boot. Deleting `disk.img.vars.fd` returns the guest to a first-boot variable store; the disk itself is not migrated.

Do not tag a release that claims macOS 27, Apple Silicon, or arm64 guests. The README banner is part of PR1 and is a merge blocker if it is missing.

Development happens on an Intel Mac running macOS 26. Contributors on Apple Silicon can review and can run `cargo test --lib` only. That split is intentional.

---

## Open Questions

No open questions remain. The user resolved the last three on 2026-10-01. Each decision is the document's recommended default, and it is now decided:

1. **macOS 26 `hv_vcpu_run_until`.** Use the 11.1 contract. A finite deadline is the VMX preemption timer. `HV_DEADLINE_FOREVER` blocks until a real exit. Mapped EPT faults are not returned. PR2 confirms the macOS 26 header on the Intel Mac. If the deadline API differs, a separate timer thread calls `hv_vcpu_interrupt`. The vCPU thread does not `thread::sleep`. HLT still re-enters `run_until` with activity state 1. The kick's exit reason is recorded, not assumed to be 1.
2. **FreeBSD 14.4-RELEASE amd64 disc1 root device.** Do not special-case `vfs.root.mountfrom=cd9660:/dev/cd0`. The first `check_freebsd.py` run records what the serial log shows. If the installer starts without a mountroot prompt, the runbook drops the `vtbd0` line. If it prompts, the line stays. An AHCI CD is not started unless that prompt cannot be passed by typing one line.
3. **SMAP/SMEP in CPUID leaf 7.** Hidden in v1. FreeBSD does not require them to install. Turning them on later is a CPUID change plus CR4 bits, not a machine-map change.

Decisions that were tempting to leave open, and are not open: INTx rather than MSI-X, APIC timer plus PM timer rather than HPET, i440FX rather than Q35, `native.m` left out of the fork until the GUI PR, repository name `vmm-intel`, RAM cap 3072 MiB, default 1024 MiB, `--ram` not `--memory`, no direct kernel boot. Also closed: the host gate is marketing major 26 via `kern.osproductversion`, and macOS 26.0 is Darwin 25.0.0 (build 25A354). Rosetta is `sysctl.proc_translated`, not `uname`. Unknown MSR is `#GP(0)` only. Leaf `0xB` has no package type. Leaf 4 subleaf 0 is all zeros. CX16 is advertised. HLT re-enters `hv_vcpu_run_until` with activity state 1. CR shadows track the guest CR. OVMF vars erase as 4 KiB blocks. Clear-status leaves the flash status byte at `0x00`, which is what `QemuFlashDetected` requires. Minimal CAM is in the OVMF PR. SMAP and SMEP stay clear in leaf 7. The disc1 ISO is not rewritten to name `vtbd0`.

---

## Key Decisions

| Decision | Rationale |
|---|---|
| Separate repository `vmm-intel`, binary still named `vmm`. No merge-back, no `cfg` machine. | Product decision. VMX cannot be executed on the Apple Silicon CI. The binary's `compile_error!` requires `x86_64` and `macos`. It is a refusal, not a second implementation, and it is not in `src/lib.rs`. |
| Copy COW, GPT, vmnet, forward, terminal, virtio queues, and fw_cfg items once, at a recorded revision, then diverge. Copy `CfiPflash` opcodes, then change erase geometry and the clear-status result. | Those files do not mention an ISA. `src/gpt.rs`'s `vtbd0` string is already the FreeBSD virtio-blk name. OVMF vars are 540672 bytes, 132 blocks of 4 KiB. Command `0x50` sets status to `0x00`, not `0x80`. The ARM 256 KiB erase and `next_power_of_two` size byte are not reused. |
| Leave `native.m`, display, USB, and 9p out of the tree until their PRs. | `build.rs` today always compiles Metal. v1 has no framebuffer. Re-copy from the pinned upstream revision so the files do not rot. |
| RAM at GPA 0, 4 KiB pages, default 1024 MiB, cap 3072 MiB. VGA hole is reserved inside the same mapping. | `hv_vm_map` alignment is the host page. Intel Macs are 4 KiB. The ARM default of 1024 MiB is `DEFAULT_OS_RAM_SIZE`. The cap is the `0xC0000000` PCI hole; v1 has no high RAM. |
| OVMF split flash: code `READ\|EXEC` at `4 GiB - 3653632`, vars CFI at `0xFFC00000` size 540672, erase block 4096, 132 blocks. Clear-status status byte is `0x00`. | Reset vector `0xFFFFFFF0` must sit in the code FV. The ARM layout (file at GPA 0, 64 MiB vars at `0x04000000`, `map_firmware_vars` unused) is the wrong machine. Vars are not RAM because the guest writes Intel commands. `QemuFlashDetected` accepts the device only when `0x50` then `0x70` reads as `0x00`, then a program status has bit `0x10` clear. It takes the block size from `PcdOvmfFirmwareBlockSize`, not from CFI `0x27` or `0x2C`–`0x30`. `QemuFlashEraseBlock` is one `0x20`/`0xD0` pair per 4 KiB. The decoder fetches instructions from the code-flash buffer. A write fault in that window is ignored. |
| `hv_vcpu_run_until` + VMCS exit reason. Kick with `hv_vcpu_interrupt` while inside that call. HLT sets activity state 1 and re-enters. Do not write EPTP. Do not `thread::sleep` the vCPU thread. | Decided by the user on 2026-10-01: implement the 11.1 contract. A finite deadline is the VMX preemption timer. `HV_DEADLINE_FOREVER` blocks until a real exit. PR2 confirms the macOS 26 header. If that deadline API differs, a separate timer thread calls `hv_vcpu_interrupt`. The kick's exit reason is recorded, not assumed to be 1. `hv_vcpu_interrupt` does not wake a returned thread. `wfi_cv` remains the wait for threads that are not inside `run_until`. Mapped EPT faults are swallowed by `run_until`; MMIO is an unmapped GPA. |
| CR0/CR4 masks all-ones, and `VMCS_CTRL_CR0_SHADOW` / `CR4_SHADOW` equal the guest-visible value. | SDM: `MOV` from CRn returns the shadow for every masked bit. Shadow 0 makes OVMF read CR0 as 0 after setting PE/PG. |
| Synthetic CPUID, XSAVE limited to x87+SSE (`0x240` bytes), no VMX, no AVX, no x2APIC. CX16 set. Leaf 1 EBX is CLFLUSH 8 and APIC id = vCPU index. Leaf 4 subleaf 0 is zero. Leaf `0xB` is SMT (type 1, shift 0) then core (type 2, shift 4). Leaf 7 hides SMAP and SMEP. `XSETBV` allows XCR0 1 or 3 only. | Decided by the user on 2026-10-01: SMAP/SMEP stay hidden in v1. FreeBSD does not require them to install. Turning them on later is a CPUID change plus CR4 bits, not a machine-map change. The supported Macs span AVX-512 and non-AVX-512 hosts. `hv_vcpu_read_fpstate` is host-sized and must not be described to the guest. A zero EBX advertises CLFLUSH with a zero line and APIC id 0. Leaf `0xB` has no package type. |
| Unknown RDMSR/WRMSR injects `#GP(0)` and logs the index once. `IA32_MTRRCAP` (`0xFE`) is stored: VCNT 8, fixed ranges supported. | OVMF probes by catching `#GP`. Returning 0 hides the miss. The MTRR cap is the first probe, before any `0x200` write. Promote an index to "read 0 / write ignore" only after a trace names it. |
| Userspace xAPIC + one I/O APIC. Timer is LAPIC one-shot/periodic plus ACPI PM timer at `(PMBA & ~1) + 8` (`0xB008` after OVMF writes PMBA `0xB000` and sets PMIOSE). No HPET. PIT and 8259 are stubs that do not inject. | OVMF's `TimerLib` is `AcpiTimerLib`. The port is the PCI register, not a second constant. FreeBSD uses the LAPIC timer and `ACPI-fast` / TSC. HPET would be a third timer nobody in v1 consults. |
| i440FX (`8086:1237`) + PIIX4 PM (`8086:7113`) + CAM `0xCF8`/`0xCFC`. Minimal CAM (host bridge, PMBA, IOSE, inert window) is in the OVMF PR. No ECAM, no MCFG. virtio BARs and `_PRT` come after the banner. | `AcpiTimerLibConstructor` `ASSERT`s on an unknown host bridge, then writes PMBA and PMIOSE before it reads the timer. Q35 would require a 256 MiB ECAM at `0xE0000000`. A banner PR that only makes the DID "readable" never reaches COM1. |
| virtio-pci 1.0 non-transitional, INTx, no MSI-X. Queue walker reused; MMIO register file and `hv_gic_set_spi` are not. | FreeBSD amd64 GENERIC probes virtio-pci, not virtio-mmio. INTx is one I/O APIC line. MSI-X adds LAPIC message decoding for no v1 capability. |
| ACPI tables generated in Rust and published through fw_cfg `etc/table-loader`. No `etc/fdt`. E820 file plus CMOS sizes. | OVMF installs QEMU loader tables in preference to its built-in PIIX DSDT, which references devices we do not have. FDT is an ARM firmware contract. |
| Reset is port `0xCF9` value `0x06` (and 8042 `0xFE`), re-exec like `finish_boot`. Shutdown is PM1 SLP_TYP 0 with SLP_EN. | Matches the FADT `RESET_REG` FreeBSD `acpi` uses, and matches today's "reboot restarts the same argv" behavior. |
| 16550 at `0x3F8` with the PL011 host policy (`raw` mode, `Ctrl-]`, `VMM_UART_IN`, `--serial-log`). Loopback MSR is implemented. | v1 console. OVMF's serial probe uses loopback; without it there is no banner and every later test is blind. |
| v1 CLI is `--uefi` plus disks, `--ram`, `--cpus`, `--net`, `--forward`, `--efi-vars`. No `--freebsd` kernel path. | Direct boot is the ARM ELF/MODINFO path. UEFI is the product decision. `--ram` keeps the existing flag name. |
| FreeBSD 14.4-RELEASE amd64 disc1 is not rewritten, and v1 does not add an AHCI CD. | Decided by the user on 2026-10-01. Do not special-case `vfs.root.mountfrom=cd9660:/dev/cd0`. The first `check_freebsd.py` run records the serial log. If there is no mountroot prompt, the runbook drops the `cd9660:/dev/vtbd0` line. If it prompts, that one line stays. An AHCI CD starts only if that prompt cannot be passed by typing it. |
| Library / binary split so `cargo test --lib` does not reference Hypervisor. `compile_error!` is only in the binary and also requires `target_os = "macos"`. `GuestMemory` in the library has no `hv_vm_map`. `MmioDevice` stays in the library. Startup reads `kern.osproductversion` (major == 26) and `sysctl.proc_translated`. | Otherwise the portable tests do not link on Apple Silicon, or the `compile_error!` in `src/lib.rs` makes them fail to compile. `GuestMemory::new` today calls `hv_vm_map`. macOS 26.0 is Darwin 25.0.0; comparing the Darwin major to 26 rejects the supported host. `uname -m` is `x86_64` under Rosetta. The gate is in PR1, before the first `hv_*` call. |
| Follow-ups plug in as more PCI functions (9p, xHCI, virtio-input) or as an `etc/ramfb` GPA at the top of RAM (VNC, later `native.m`). | Avoids reserving ARM MMIO addresses (`0x0A000000`, `0x50000000`) that now sit inside guest RAM or inside the PCI hole with the wrong stride. |

---

## References

- This tree: `src/main.rs` (CLI, `DEFAULT_RAM_BASE`, `DEFAULT_OS_RAM_SIZE`, firmware and vars paths), `src/vm.rs`, `src/memory.rs`, `src/vcpu.rs`, `src/hypervisor/mod.rs`, `src/devices/fw_cfg.rs`, `src/devices/pflash.rs`, `src/devices/uart.rs`, `src/devices/virtio/mod.rs`, `src/devices/virtio/block.rs`, `build.rs`, `Makefile`, `docs/entitlements.md`, `docs/networking.md`, `docs/verification.md`, `docs/freebsd-desktop.md` (edk2-stable202408 citation).
- Apple headers, macOS 11.1 SDK: `Hypervisor.framework/Headers/hv.h`, `hv_vmx.h`, `hv_arch_x86.h`, `hv_arch_vmx.h`. In particular `hv_vcpu_run_until`, `hv_vcpu_interrupt` (forces a VM-exit; does not name the reason; does not wake a returned thread), `hv_vcpu_get_exec_time` ("Must be called by the owning thread"), `hv_vmx_vcpu_set_apic_address`, `hv_vmx_vcpu_get_cap_write_vmcs`, `VMCS_RO_EXIT_REASON`, `VMCS_CTRL_CR0_MASK` `0x6000`, `VMCS_CTRL_CR4_MASK` `0x6002`, `VMCS_CTRL_CR0_SHADOW` `0x6004`, `VMCS_CTRL_CR4_SHADOW` `0x6006`, `VMCS_GUEST_ACTIVITY_STATE` (0 active, 1 HLT).
- Host OS numbers: macOS 26.0 Tahoe is build 25A354 and Darwin 25.0.0. The marketing version is `kern.osproductversion`. Rosetta 2 sets `sysctl.proc_translated`.
- edk2 tag `edk2-stable202408`: `OvmfPkg/OvmfPkgX64.dsc` (`TimerLib` = `AcpiTimerLib`, `PcdPciExpressBaseAddress` = `0xE0000000`), `OvmfPkg/Library/AcpiTimerLib/BaseAcpiTimerLib.c` (`AcpiTimerLibConstructor`), `OvmfPkg/Include/OvmfPlatforms.h` (`PIIX4_PMBA_VALUE` `0xB000`, `ICH9_PMBASE_VALUE` `0x0600`, `ACPI_TIMER_OFFSET` `0x8`), `OvmfPkg/Include/IndustryStandard/I440FxPiix4.h` (`INTEL_82441_DEVICE_ID` `0x1237`, PM at `00:01.3`, PMBA `0x40`, `PIIX4_PMREGMISC` `0x80`), `OvmfPkgDefines.fdf.inc` (`FW_BASE_ADDRESS` `0xFFC00000`, `CODE_BASE_ADDRESS` `0xFFC84000`, `CODE_SIZE` `0x0037C000`, `BLOCK_SIZE` `0x1000`, `VARS_SIZE` `0x84000`, `VARS_BLOCKS` `0x84`). `OvmfPkg/QemuFlashFvbServicesRuntimeDxe/QemuFlash.c`: `QemuFlashDetected` (`CLEAR_STATUS_CMD` `0x50`, `READ_STATUS_CMD` `0x70`, `CLEARED_ARRAY_STATUS` `0x00`, then `WRITE_BYTE_CMD` `0x10` and status bit `0x10`), `QemuFlashInitialize` (block size from `PcdOvmfFirmwareBlockSize`; failure is `EFI_WRITE_PROTECTED`), `QemuFlashEraseBlock` (one `0x20`/`0xD0` pair per PCD block).
- QEMU v9.2.0 `pc-bios` blobs `edk2-x86_64-code.fd` (3653632 bytes) and `edk2-i386-vars.fd` (540672 bytes), the same tag `Makefile` `fetch-uefi` uses for the aarch64 fd. QEMU's fw_cfg port numbers and the 128-byte `bios-linker-loader` entry are the compatibility target for `etc/table-loader`.
- Intel SDM: VM-exit reasons and the VM-entry interruption-information field. The numeric values used here match the `VMX_REASON_*` and `IRQ_INFO_*` enumerations in `hv_arch_vmx.h`, not a private copy.
- FreeBSD amd64: `virtio_pci` device IDs `0x1040`–`0x107F`, `vtbd` / `vtnet` driver names, COM1 at `0x3F8`.

---

## PR Plan

Each PR merges to the fork only. The ARM repository is not a remote of these branches. Every PR keeps `cargo test --lib` green and the tree bootable as far as the last merged smoke test.

### PR 1 — Fork skeleton, ARM machine removed

- **Title:** Fork the tree as vmm-intel and delete the ARM machine.
- **Files / components:** `README.md`, `UPSTREAM`, `Cargo.toml`, `src/lib.rs` (cow, gpt, forward, vmnet proto, terminal, virtio queue core, fw_cfg items, pflash, `MmioDevice`, portable `GuestMemory`), `src/main.rs` (the only `compile_error!`, plus the marketing-version and Rosetta gate), `src/hypervisor/mod.rs` (VMX FFI only, no callers yet; `hv_vm_map` lives here, not in the library), `build.rs` (Hypervisor only, x86_64 payload assembler, no `native.m`), `Makefile` (sign, test; no arm64 fetch), `entitlements.plist`, deletion of `fdt.rs`, `preload.rs`, `elf.rs`, `vcpu.rs`, PL011, PL031, virtio-mmio devices, display, USB, `native.*`, `shared_fs`, ARM payload.
- **Dependencies:** none.
- **Description:** Repository banner states Intel-only, macOS 26, x86_64 guest, do not merge back, and records the upstream git revision. `compile_error!` is in the binary only, and the cfg is `not(all(target_arch = "x86_64", target_os = "macos"))`. `cargo test --lib` passes on Apple Silicon: COW, GPT, fw_cfg directory, virtio queue tests against `GuestMemory::from_buffer`, the CFI erase test (offset `0x1000` via `0x20`/`0xD0` changes 4096 bytes of a 540672-byte image; `block_size` 4096; 132 blocks; CFI `0x27` is 19), and the `QemuFlashDetected` replay (`0x50` leaves the array byte unchanged, `0x70` reads `0x00`, a one-byte program then `0x70` has bit `0x10` clear and bit `0x80` set). `CfiPflash::new` takes `block_size`. Command `0x50` sets the status byte to `0x00` and returns to read-array. It does not keep 256 KiB, `next_power_of_two`, or `status = 0x80` on clear. The `vmm` binary builds on the right target, prints help, and exits 1. Before any `hv_*` call it refuses marketing major != 26 and refuses `sysctl.proc_translated` / `hw.optional.arm64`. The check documents Darwin 25.0.0 = macOS 26.0 so it is not rewritten against `uname -r`. It does not call `hv_vm_create`. No dual-arch code.

### PR 2 — VMX loop, 16550, long-mode payload banner

- **Title:** Run a long-mode guest that prints on COM1.
- **Files / components:** `src/hypervisor/mod.rs`, new `src/vcpu.rs`, `src/vm.rs`, `guest/payload.S`, `src/devices/serial.rs` (16550 + host console), `PioBus`, `scripts/check_payload.py`.
- **Dependencies:** PR 1.
- **Description:** Confirm the macOS 26 SDK against `hv_vcpu_run_until`, `hv_vcpu_interrupt`, and `hv_vmx_vcpu_set_apic_address`. Create one vCPU, identity-map 64 MiB at GPA 0, plant 64-bit paging, enter the payload at `0x100000` in long mode. Planting CR0/CR4 goes through `publish_cr`, so the read shadows match PE/PG/PAE; the library test covers that helper. The payload writes a fixed banner to `0x3F8` and `HLT`s. HLT sets `VMCS_GUEST_ACTIVITY_STATE = 1` and re-enters `hv_vcpu_run_until(HV_DEADLINE_FOREVER)`. The vCPU thread does not `thread::sleep`. The console thread kicks with the pending flag, `wfi_cv`, and `hv_vcpu_interrupt`. Log the exit reason of that kick; do not hard-code reason 1. On the forced exit, clear activity state before injecting or shutting down. Host side uses raw mode, `Ctrl-]`, and `VMM_UART_IN`. `--payload` is the only boot path. The PR1 host gate is already in front of this first `hv_*` call. Exit-reason histogram exists. `check_payload.py` is the smoke test. No OVMF, no APIC yet (the UART mailbox is drained on the kick; that is enough for this PR). Each vCPU thread samples `hv_vcpu_get_exec_time` before it exits; shutdown only prints the stored value.

### PR 3 — LAPIC, I/O APIC, timer, second vCPU

- **Title:** Deliver IRQ 4 and bring up a second vCPU with INIT/SIPI.
- **Files / components:** `src/devices/lapic.rs`, `src/devices/ioapic.rs`, `src/devices/pic.rs` (stub), `src/devices/pit.rs` (stub), MMIO decoder, `VcpuManager` parking, `scripts/check_smp.py`.
- **Dependencies:** PR 2.
- **Description:** `hv_vmx_vcpu_set_apic_address(0xFEE00000)`. Software xAPIC and one I/O APIC at `0xFEC00000`. 16550 raises GSI 4; a payload that enables the LAPIC and the I/O APIC reads the byte it was sent. LAPIC one-shot timer fires via `hv_vcpu_run_until`'s deadline, including while activity state is HLT (reason 52 clears activity state, then delivers). The MMIO decoder's `read_gpa` already has the three-way split (RAM, code-flash buffer, unmapped) even though the code flash is not mapped until PR4; a unit test fetches from a fake code buffer. vCPU 1 stays parked on `wfi_cv` until ICR INIT+SIPI, then executes a trampoline that writes a byte to port `0x402`. The parked thread is not inside `run_until`, so the wake is the condvar; `hv_vcpu_interrupt` is only the backstop after `hv_vcpu_create`. Unit tests cover ICR, EOI, and the timer count without HVF. `--cpus` is wired (default 1, max 16).

### PR 4 — OVMF: fw_cfg, CMOS, flash, ACPI

- **Title:** Boot OVMF to a serial banner.
- **Files / components:** `src/acpi.rs`, fw_cfg PIO adapter, CMOS, minimal `src/pci.rs` (CAM `0xCF8`/`0xCFC`, `00:00.0`, `00:01.0` sticky config, `00:01.3` PMBA/IOSE), PIIX4 PM timer and PM1 behind that enable bit, port `0xCF9` / `0x64` / `0x402`, `CfiPflash` wired at `0xFFC00000` with the PR1 4 KiB geometry, code flash mapped `READ|EXEC` at `0xFFC84000` and registered with `read_gpa`, `make fetch-uefi`, `scripts/check_uefi.py`.
- **Dependencies:** PR 3 (decoder, PM-timer deadline, and a working vCPU 0). Smoke runs with `--cpus 1`.
- **Description:** Minimal CAM is in this PR because SEC needs it before any banner. `00:00.0` reads back DID `8086:1237`. `00:01.3` config `0x40` reads back PMBA, config `0x80` bit 0 reads back PMIOSE, and `0xB000`–`0xB00B` stay inert (`0xFF`) until that bit is set. The timer port is `(PMBA & ~1) + 8`, which is `0xB008` only after OVMF's write of `0xB000`. A library test locks that formula so FADT `PM_TMR_BLK` and the dispatcher cannot diverge. virtio-pci, BARs, and `_PRT` are not in this PR. The vars device wired here is the PR1 `CfiPflash`: 4 KiB erase, and `0x50` then `0x70` reads `0x00`, so `QemuFlashInitialize` does not return `EFI_WRITE_PROTECTED` when DXE probes it. Code-flash instruction fetch uses `read_gpa`; a write EPT fault in the code window is ignored. fw_cfg serves `etc/e820`, `etc/acpi/rsdp`, `etc/acpi/tables`, `etc/table-loader`, and not `etc/fdt`. `--uefi` is required and defaults to `firmware/OVMF_CODE.fd`. Success is OVMF text on COM1 within 60 s, including the loopback-based serial probe. Reset via `0xCF9` re-execs. S5 exits 0, even if the only writer is a test payload in this PR; OVMF's own reset path must at least reach the port. Unknown MSR is `#GP(0)` plus a once-per-index log, and `IA32_MTRRCAP` is readable, so the MTRR probe does not fault.

### PR 5 — PCI and virtio-pci block

- **Title:** Read a disk through virtio-pci.
- **Files / components:** extend `src/pci.rs` from PR4 with `VirtioPciTransport`, `src/devices/virtio/block.rs` split into backend + transport, BAR dispatcher, `_PRT` entry for `00:02.0`.
- **Dependencies:** PR 4 (CAM, host bridge, and PMBA/IOSE are already there).
- **Description:** Does not re-introduce CAM. Adds one virtio-blk 1.0 function on the existing bus, INTx on GSI 16, no MSI-X, BAR0 in the PCI hole. `process_queue` and `BlockBackend` (raw, read-only, COW) preserved, using library `GuestMemory`. An OVMF boot with `--cdrom` of a small ISO reads the El Torito volume (serial log shows a firmware path load, or a library-level test feeds a known request chain and checks the data). Extra `--disk` flags occupy `00:04.0` upward.

### PR 6 — virtio-pci net, vmnet, forward

- **Title:** Attach virtio-net and the existing vmnet proxy.
- **Files / components:** `src/devices/virtio/net.rs` (IRQ and MMIO shell replaced), `src/vmnet_*.rs` wired into the binary, `src/forward.rs`, `_PRT` for `00:03.0` GSI 17.
- **Dependencies:** PR 5.
- **Description:** Same `--net` modes as today: `vmnet`, `vmnet-proxy`, `bridge`, `tap`, `mock`, `none`. Proxy socket default unchanged. `--forward` and `--ssh-port` behave as in `docs/networking.md`. Feature bits limited to MAC, STATUS, and `VIRTIO_F_VERSION_1`. A host-side test still covers the proxy framing without a guest; the guest test is a FreeBSD DHCP lease once PR 8's ISO path exists, not a new smoke in this PR beyond "OVMF enumerates the device" if the firmware log says so.

### PR 7 — EFI vars persistence, multi-disk, CLI cleanup

- **Title:** Persist EFI variables and lock the v1 command line.
- **Files / components:** `CfiPflash::open` path `<disk>.vars.fd` / `--efi-vars`, `main.rs` help text, deletion of any temporary `--payload`-only flags from the primary help, COW flag on PCI disks.
- **Dependencies:** PR 5 (PR 6 independent, can merge before or after).
- **Description:** First boot copies `OVMF_VARS.fd` into the per-VM store (540672 bytes, 4 KiB erase blocks from PR1). `QemuFlashDetected` must already return writable: clear-status yields `0x00` on the following `0x70` read, and a one-byte program leaves bit `0x10` clear. That is the PR1 library test. If it is wrong, `QemuFlashInitialize` returns `EFI_WRITE_PROTECTED` and this PR's second boot cannot see a variable. Second boot sees a variable written from the UEFI shell, which is also the test that a 4 KiB reclaim did not wipe the FV header. Reset re-exec keeps the same vars path. `--cow` and `vmm-overlay inspect/export` work on a virtio-blk disk. Help text matches section 9 of this document, including the macOS 26 host requirement. The marketing-version and Rosetta refusal already shipped in PR1; this PR does not add a second check and does not compare the Darwin major to 26.

### PR 8 — FreeBSD amd64 installer smoke and docs

- **Title:** Document and smoke-test the FreeBSD amd64 installer.
- **Files / components:** `scripts/fetch-iso` / Makefile `fetch-iso`, `scripts/check_freebsd.py`, `scripts/verify.py` (marketing major 26, not Darwin major 26; Rosetta refused), `docs/freebsd_amd64.md`, README quick start, edits to the copied `docs/networking.md` and `docs/entitlements.md` command lines.
- **Dependencies:** PR 4, PR 5, PR 6, PR 7.
- **Description:** `check_freebsd.py` boots `FreeBSD-14.4-RELEASE-amd64-disc1.iso` on an empty disk with `--cpus 2` and `--net vmnet-proxy`, and requires the FreeBSD loader or the installer / mountroot prompt on COM1. The doc shows the exact command from section 9 and the `cd9660:/dev/vtbd0` fallback. `verify.py --suite quick` is lib tests + payload + OVMF. `--suite full` adds this smoke. No desktop, no ZFS automation, no unattended bsdinstall unless the prompt turns out to be avoidable without AHCI; if it is, record the command, do not expand the device model in this PR.

### Later PRs (not v1)

These are ordered, but they are not the v1 milestone. They exist so the holes left above stay shaped for them.

### PR 9 — virtio-pci 9p

- **Title:** Shared folders via virtio-9p on PCI.
- **Files / components:** re-copy `src/shared_fs/` and the 9p device from the `UPSTREAM` revision, PCI function, `--share` / `--share-rw`, GSI 18.
- **Dependencies:** PR 5. Can follow PR 8 or land after PR 5 if someone needs it sooner.
- **Description:** Same tag and permission model as `docs/shared-folders.md`. Guest driver is FreeBSD `virtio_p9fs`. No virtio-mmio.

### PR 10 — ramfb and VNC

- **Title:** GOP framebuffer via fw_cfg ramfb, reused VNC server.
- **Files / components:** `etc/ramfb`, reserved GPA at the top of guest RAM, re-copy `src/devices/display/vnc.rs` and `keysym.rs`, `--vnc`, `--display`.
- **Dependencies:** PR 4 (fw_cfg), PR 8 (a guest that can boot).
- **Description:** OVMF `QemuRamfbDxe` scans `etc/ramfb`. VNC binds loopback only, one client, same as the current README. No ARM simple-framebuffer FDT node.

### PR 11 — xHCI and HID

- **Title:** PCI xHCI with the existing HID tablet.
- **Files / components:** re-copy `src/devices/usb/`, BAR0 of `0x10000`, INTx on the next GSI, VNC pointer wired to HID as `vnc.rs` does today.
- **Dependencies:** PR 5, PR 10.
- **Description:** This is the FreeBSD input path the ARM tree uses (`uhid` / `hms`), moved behind a PCI BAR. No platform MMIO at `0x0A010000`.

### PR 12 — Cocoa window

- **Title:** Restore the native window against ramfb and xHCI.
- **Files / components:** re-copy `src/native.m` and `src/native.rs` from `UPSTREAM`, `build.rs` links AppKit, Metal, MetalKit, `--gui native`, `--retina`.
- **Dependencies:** PR 10, PR 11.
- **Description:** `native::attach` takes the ramfb GPA and the xHCI controller, which is the shape `src/native.rs` already has. Not compiled before this PR.
