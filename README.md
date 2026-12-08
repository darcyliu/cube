# Cube for Intel Macs

Cube runs x86_64 virtual machines on Intel Macs using Apple's
Hypervisor.framework. It includes a native macOS menu-bar app, a command-line
VM manager, and a Rust virtual machine monitor.

This repository contains the **Intel edition** of Cube. It targets macOS 10.15
or newer on x86_64 and does not run on Apple Silicon or under Rosetta.
FreeBSD amd64 is the primary guest workflow. Linux amd64 can boot through UEFI;
Debian installation and installed-system operation are still being validated.

## What Cube provides

- **Native management:** create and manage VMs, view logs, and open a native
  display or connect over VNC.
- **FreeBSD installation:** manual installation and automated provisioning,
  with optional XFCE or KDE Plasma desktops in the app.
- **Persistent storage:** raw disks, copy-on-write overlays, persistent EFI
  variables, and offline overlay inspection/export.
- **Networking:** a separate vmnet proxy service, per-VM MAC addresses, and
  host-to-guest TCP/SSH forwarding.
- **Guest integration:** shared folders through 9P or read-only virtiofs,
  virtio-vsock, entropy, and configurable disk/network queues.

The guest displays the host's CPU brand name. CPU capabilities and topology
remain controlled by Cube and the VM's configured vCPU count.

## Requirements

| Requirement | Purpose |
| --- | --- |
| Intel Mac, macOS 10.15 or newer | Cube's required Hypervisor.framework and application APIs |
| Xcode Command Line Tools | Clang, Swift, the macOS SDK, and build utilities |
| Rust **1.89.0**, installed through rustup | Toolchain selected by the Makefile |
| OVMF firmware | UEFI guest boot; downloaded by `make fetch-uefi` |
| An amd64 guest ISO and disk space | OS installation and VM storage |
| Python 3, optional | Guest smoke-test scripts; not required by Cube.app or `cubectl` |

Install missing build prerequisites, then run the remaining commands from the
repository root:

```sh
xcode-select --install
rustup toolchain install 1.89.0
```

If rustup is not installed, install it before running the second command. The
Makefile uses `cargo +1.89.0` without changing your default Rust toolchain.

### Why macOS 10.15+, rather than 10.10.3+?

Hypervisor.framework predates Catalina, but its availability alone does not
make Cube compatible with Yosemite. Cube's minimum is **macOS 10.15** because
of the APIs and toolchain used by the complete application:

- **Virtual CPU execution:** Cube directly links `hv_vcpu_run_until`, introduced
  in macOS 10.15. Its timer fallback handles unsupported hardware; it does not
  currently handle that function being absent on an older OS.
- **Native app:** the Swift app uses CryptoKit and macOS 10.15 application-launch
  APIs, along with other Foundation and AppKit APIs introduced after Yosemite.
- **Native display:** the VM executable links Metal and MetalKit, which require
  macOS 10.11 or newer. Yosemite would need an alternative renderer or a build
  that removes those dependencies, even when using VNC instead of a native window.
- **Rust runtime:** Cube uses Rust 1.89. Rust's supported macOS baseline became
  10.12 with Rust 1.74, so Yosemite is also below the toolchain's supported
  minimum. See the [Rust platform-requirements announcement](https://blog.rust-lang.org/2023/09/25/Increasing-Apple-Version-Requirements/).

Supporting 10.10.3 would require a separate compatibility effort: a Rust runtime
strategy, optional loading of newer Hypervisor APIs, UI and rendering fallbacks,
and guest testing on Yosemite hardware. Lowering the deployment target alone
is insufficient. Earlier macOS versions are not supported by this build.

## Quick start: Cube.app

Fetch the firmware **before** packaging the app so it is included in the bundle:

```sh
make fetch-uefi
make app
```

This builds and locally signs `dist/Cube.app`, including the `cube` and
`cubectl` helpers. Keep the app bundle intact when moving it.

For guest networking, start the proxy in a dedicated terminal and leave it
running:

```sh
make vmnet-service
```

Run this as your normal user. The target invokes `sudo` for service startup;
do not run `sudo make vmnet-service`. The service drops privileges to the
invoking user, and guest processes connect without running as root.

In a **second terminal**, launch the app:

```sh
open dist/Cube.app
```

Use **New Virtual Machine** to select installation media, CPU, memory, and disk
settings. A desktop installation requires **Automated Unattended Installation**
and guest networking. See [the app guide](docs/cube_app.md) for provisioning,
networking, and lifecycle details.

Quitting Cube.app leaves managed VMs and the separate network service running.
Shut down guests before replacing the app or its bundled executables.

## Command-line usage

| Command | Role |
| --- | --- |
| `cube` | Run a VM directly or host the vmnet proxy |
| `cubectl` | Create, start, inspect, and shut down named VMs |
| `vmm-overlay` | Inspect or export an offline COW overlay; retains its existing executable name |

Build and sign the command-line tools:

```sh
make all
./target/debug/cubectl --help
./target/debug/cube --help
```

`cube --help` and invocation without arguments currently exit with status 1.
The Rust library crate is still named `vmm`; the product and primary executable
are **Cube** and **`cube`**.

### Install a named FreeBSD VM

With firmware downloaded and the proxy running in another terminal:

```sh
make fetch-iso
./target/debug/cubectl create freebsd \
  --iso "$PWD/FreeBSD-14.4-RELEASE-amd64-disc1.iso" \
  --boot uefi \
  --ram 2048 --cpus 2 \
  --disk rootfs.img:20G \
  --net vmnet-proxy \
  --gpu simple --display 1280x800
./target/debug/cubectl start freebsd --gui native
```

`make fetch-iso` downloads the release selected by the repository's fetch
script and verifies its published SHA-256 checksum. The example creates a
sparse disk and attaches the ISO for an **interactive** installation. Creating
or starting the VM does not install the OS automatically.

After installation, power off the guest, remove the installer from its
configuration, and start from the installed disk:

```sh
./target/debug/cubectl eject freebsd
./target/debug/cubectl start freebsd --gui native
```

Common management commands:

```sh
./target/debug/cubectl list
./target/debug/cubectl status freebsd
./target/debug/cubectl info
./target/debug/cubectl shutdown freebsd
```

`shutdown` requests guest poweroff over SSH and requires a reachable, configured
SSH endpoint. You can also shut down from inside the guest. `cubectl stop
freebsd` forcibly stops the host VM process; use it when guest shutdown is
unavailable, rather than as the normal poweroff procedure.

For a Linux installer workflow, see [Installing Debian amd64](docs/debian_amd64.md).
For other creation and launch options, use `cubectl create --help` and
`cubectl start --help`.

### Display, sharing, and storage options

When launching `cube` directly, `--gui native` opens a Cocoa window.
Alternatively, `--vnc 127.0.0.1:5901 --display 1280x800` exposes a loopback VNC
server. VNC has no authentication and only accepts loopback bind addresses;
use an SSH tunnel for remote access.

`--share TAG PATH` exports a read-only 9P folder; `--share-rw TAG PATH` allows
guest changes to the host files. Up to eight shares are supported. Linux guests
can use `--share-transport virtiofs --share TAG PATH` for read-only virtiofs.
Guest drivers and mount configuration are required.

`--disk PATH,cow` writes to a `PATH.cow` overlay while preserving the base image.
Do not combine `cow` and `ro`. Keep the base and overlay together. For direct
UEFI launches, EFI variables default to `<first writable disk>.vars.fd`;
`--efi-vars PATH` selects an explicit store. Preserve that store across boots.

`--blk-queues N` and `--net-queue-pairs N` default to one and are capped by the
configured vCPU count. Multiple disk queues do not currently imply parallel
host I/O within a single disk.

## Files and configuration

| Default location | Contents |
| --- | --- |
| `~/Cube/<name>/` | Managed VM configuration and disks |
| `~/.local/state/cube/<name>/` | Runtime state, EFI variables, and VM logs |
| `~/Library/Caches/Cube/` | Cached installation media |
| `~/Library/Application Support/cube/vmnet.sock` | Shared network-service socket |
| `dist/Cube.app` | Locally built application bundle |

Change the default VM storage directory with
`cubectl config set vms-dir /absolute/path`, or use `CUBE_VMS_DIR` for a process.
`--state-root DIR` selects a command-line manager state directory. Existing
installations may use the legacy `~/.local/state/vmm` directory; `cubectl info`
reports the paths in use.

VM logs are `console.log`, `vmm.log`, and `manager.log`. The app reads logs in
the background and displays the latest 512 KiB. Filtering and Copy apply to
that displayed tail; use **Finder** to open the complete log. **Clear View**
does not modify the file.

## Development and verification

```sh
make test                          # Rust library tests
cargo +1.89.0 test --locked         # All Rust test targets
make test-app                      # Swift management, lifecycle, and log-layout checks
```

Library tests do not execute guests or require a running vmnet service.
The native UI checks require a macOS graphical session.

Guest smoke tests require an Intel host, firmware, and Python 3:

```sh
make fetch-uefi
python3 -B scripts/verify.py --suite quick
```

The full suite also needs the installer ISO and a running proxy:

```sh
make fetch-iso
python3 -B scripts/verify.py --suite full
```

See [Verification](docs/verification.md) for fixture preparation, installed-guest
checks, and the distinction between smoke tests and end-to-end validation.
Use `make release` for an optimized, signed command-line build in
`target/release/`. The default `make app` bundles the debug Rust build.

| Directory | Purpose |
| --- | --- |
| `src/` | Rust VMM, device models, and command-line tools |
| `app/Cube/` | Native Swift app, resources, and regression checks |
| `guest/` | Guest payloads used by development checks |
| `scripts/` | Firmware/media preparation, packaging, and verification |
| `docs/` | Architecture notes, operational guides, and test procedures |

## Troubleshooting and reporting issues

| Symptom | What to check |
| --- | --- |
| Build fails on an ARM host or under Rosetta | This repository builds the Intel edition only. |
| Hypervisor startup fails after rebuilding | Run `make sign`; rebuilding replaces the signed executable. |
| Guest networking is unavailable | Keep `make vmnet-service` running as the same user; do not launch proxy clients with `sudo`. |
| UEFI firmware is missing from the app | Run `make fetch-uefi`, then rebuild with `make app`. |
| VM reports a disk or port conflict | Check `cubectl list` and other running VM processes before reusing resources. |
| Networking stops after restarting the proxy | Running VMs do not reconnect automatically; restart the affected VMs. |

When reporting a problem, include the host macOS version and CPU, Cube commit,
guest OS/version, reproduction steps, and relevant log excerpts. Remove
passwords, private keys, and other secrets from configurations and logs before
sharing them. State which verification commands passed and whether the problem
occurs with a real guest or only in a test.

For contributions, keep changes focused, include relevant regression coverage,
and document user-visible behavior. Do not commit VM disks, installation media,
or generated build artifacts.

## Project history and scope

Cube's Intel tree was copied from revision
`dcf06d946a30f1159a6ab258b6626563bb8a45ed` on 2026-10-01; the revision is recorded
in [UPSTREAM](UPSTREAM). It is maintained independently from the AArch64 VMM.
Shared-looking implementations may diverge, and there is no upstream merge
workflow. Do not merge this Intel fork back into the AArch64 tree.

Some older design documents retain `vmm` names or describe the earlier Python
manager. Use this README, the [Cube.app guide](docs/cube_app.md), and the current
command-line help for the native `cube`/`cubectl` workflow.
