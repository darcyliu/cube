# Installing Debian amd64 in Cube

This guide describes a manual Debian installation on an Intel Mac using Cube's
x86 UEFI boot path. Debian 13.8.0 amd64 netinst has reached the text installer's
language-selection screen using `--gpu simple`, 4096 MiB RAM, and two vCPUs.
The display was inspected through VNC. Disk installation, installed-system boot,
and SSH have not yet been validated end to end.

## Prerequisites

- Build Cube from the repository root with `make app`.
- Have the x86 OVMF firmware available at `firmware/OVMF_CODE.fd` and its matching
  variable-store template at `firmware/OVMF_VARS.fd`. To select another firmware
  location, pass `--firmware /absolute/path/to/OVMF_CODE.fd` when creating the VM.
- Download a **64-bit PC (amd64) netinst ISO** from the
  [official Debian download page](https://www.debian.org/distrib/).
  Save it as `~/Downloads/debian-amd64-netinst.iso` for the commands below.
- Keep the command-line vmnet service running. If it is not already running,
  start `make vmnet-service` in another terminal and leave that terminal open.
  Cube uses `~/Library/Application Support/cube/vmnet.sock`.
- Choose an unused VM name and host SSH port. This example uses `debian` and
  port `2223`.

Run all host commands below from the Cube repository root.

## Create the VM

```sh
./target/debug/cubectl create debian \
  --iso "$HOME/Downloads/debian-amd64-netinst.iso" \
  --boot uefi \
  --ram 4096 --cpus 2 \
  --disk rootfs.img:32G \
  --net vmnet-proxy \
  --ssh-port 2223 \
  --gpu simple \
  --display 1280x800
```

This creates a 32 GiB sparse disk and a VM configuration under the configured
VM storage directory (normally `~/Cube/debian`). The installer ISO is attached
read-only. Direct Linux kernel boot is not yet implemented on x86; use UEFI.

Do not add `--unattended`: the current automated installer is FreeBSD-specific.

## Run the installer

```sh
./target/debug/cubectl start debian --gui native
```

Follow Debian's installer in the native display window:

1. Select **Install** (the text installer), rather than the default **Graphical
   install** entry. Then configure language, keyboard, and network.
2. Create your normal login user and remember its username and password.
3. Select the **32 GiB writable virtual disk**, usually `/dev/vda`, as the
   installation target. The other attached disk contains the installer ISO.
4. Install the bootloader to the virtual disk using UEFI.
5. Select **SSH server** during software selection if you want SSH access.
   A desktop environment is optional.

When installation finishes, shut down the guest before removing the ISO.
With an ISO attached, `cubectl` adds `--no-reboot`: Cube exits cleanly when the
installer requests a reboot. You can then eject the ISO and start the installed
system. If the guest is still running, use `sudo poweroff` (or `poweroff` as root).
If it returns to the installer menu, stop the VM only after the installer has
finished writing the disk:

```sh
./target/debug/cubectl stop debian
```

`stop` forces the VM to stop; prefer a guest shutdown once Debian is installed.

## Remove the installer and boot Debian

With the VM stopped:

```sh
./target/debug/cubectl eject debian
./target/debug/cubectl start debian --gui native
```

The VM now attempts to boot from its installed disk. Keep its EFI variable store
so firmware boot settings persist. For a managed VM, the default location is
`~/.local/state/cube/debian/efi-vars.fd`.

## Connect over SSH

Use the normal user created during installation:

```sh
ssh -p 2223 your_username@127.0.0.1
```

The guest must have obtained an IPv4 address and have its SSH server running.
If SSH was not selected during installation, install it from the guest console
as root (or with `sudo` if configured):

```sh
apt update
apt install openssh-server
systemctl enable --now ssh
```

## Current limitations and troubleshooting

- **Installer media detection:** Cube exposes the ISO as a read-only VirtIO
  block disk, not an AHCI CD-ROM. Debian installer media detection has not yet
  been verified with this layout. If the installer reports missing installation
  media, record that message and the detected disks; this remains a compatibility
  gap, not a confirmed working installation path.
- **Incorrect OS label:** `cubectl create` currently defaults its OS metadata to
  FreeBSD for unrecognized ISO names. The app may therefore label this VM
  “FreeBSD.” That label does not change the selected UEFI boot path.
- **Missing firmware:** supply `--firmware` when creating the VM if firmware
  discovery fails. Use amd64 OVMF, not the AArch64 firmware.
- **Networking:** use the existing terminal-managed vmnet service. Do not start
  a second service on the same socket. See [networking](networking.md).
- **Display problems:** use `--gpu simple` for this installer. The VirtIO-GPU
  run showed stale bootloader output and later a blank screen with a cursor,
  even after the Linux kernel started. That display issue remains unresolved.
  For an existing VM, stop it and run
  `./target/debug/cubectl start debian --gui native --gpu simple`.
- **Bootloader timing:** rebuild Cube if using a version without PIT channel 2
  gate/output support at port `0x61`. The Debian boot investigation exposed
  that missing timer behavior; it now has regression coverage.
- **Empty target disk:** OVMF may report `Boot0001 ... Not Found` before loading
  the installer from `Boot0002`. That first message is expected before the
  virtual disk has a bootloader.
- **Status:** inspect the instance with `./target/debug/cubectl status debian`.

See also [VM management](vm-management.md) and [Cube.app](cube_app.md).
