# Cube: macOS VM management app

Cube is an Intel macOS menu bar app for this x86_64 VMM. The x86 vmnet proxy
must be started from a terminal with `make vmnet-service`; Cube detects and
uses the shared `~/Library/Application Support/cube/vmnet.sock` service. Guests
connect using `--net vmnet-proxy`. Cube neither elevates nor stops a service it
did not start. Its bundled native Rust `cubectl` creates and manages VMs, and
uses the AMD64 FreeBSD installer flow. The app has no Python runtime
dependency. The app and command-line VMM
target macOS 10.15 or later on Intel; this branch does not run on Apple
Silicon.

## Build and sign

`make app` builds the Intel app and embeds OVMF, the VMM helper, and `cubectl`.
`make debug-app` also builds the app bundle. The proxy
network mode does not require an Apple VM Networking profile; it uses the
root-started command-line service described above. A profile is required for
the direct `vmnet` or bridged modes. For those modes, sign with an Apple-issued
profile:

```sh
IDENTITY="Apple Development: Your Name (TEAMID)" \
PROFILE="/path/to/YourProfile.provisionprofile" \
make sign-cube-networking
```

The signing script signs the embedded helper and Cube with the networking
entitlement. Keep the app bundle intact when moving it. Service failures
appear in an alert; **Open Service Log** provides Cube's startup diagnostics.

## Lifecycle and configuration

- Apple Default NAT uses vmnet's selected shared subnet without PF setup.
- Bridged LAN attaches to the selected host interface.
- Custom subnets are unavailable in Cube because the current CLI implementation
  requires root to configure PF and IPv4 forwarding. The separately administered
  `sudo cube --vmnet-service --subnet ...` CLI reports setup failures as errors.
- Cube detects a live command-line proxy on the shared socket and uses it
  without taking ownership. Start or stop that service from its terminal.
- Cube cannot launch the proxy itself because the x86 service must start as
  root before dropping to the invoking user. If no service is available, the
  app directs you to `make vmnet-service`.
- **Launch Cube at login** opens the app; it does not grant root or auto-start
  the privileged proxy.

Cube's service log is under `~/Library/Application Support/cube/`. The shared
proxy socket is under `~/Library/Application Support/cube/`. Stop or restart
networking from the terminal; this disconnects attached guests.

## VM logs

The log window reads files in the background and displays at most the latest
512 KiB, so long-running guests do not cause the UI to load an entire log.
**Latest 512 KiB** indicates that older output is omitted. Filtering and Copy
apply to this displayed tail; use **Finder** to open the complete file.
**Clear View** hides existing output without changing the file. Turn off
**Auto-scroll to Bottom** to keep your reading position during updates.

## Known issues: updating Cube.app with running VMs

Cube.app does not currently support a zero-downtime application update while
managed VMs are running:

- Quitting Cube.app does not stop managed VMs. Their manager and VMM processes
  run independently and continue using the version of the executable with which
  they were started.
- The command-line proxy is independent of Cube.app. Quitting Cube.app leaves
  it running; stopping the proxy disconnects guests that use `vmnet-proxy`.
- A running VMM does not reconnect to a restarted `vmnet-proxy` service. Starting
  the updated app and its service therefore does not restore networking to those
  guests; the VMs must be restarted.
- The app can reconnect to the shared command-line proxy socket after restart.

Until service handoff or VMM reconnection is implemented, update Cube.app as
follows:

1. Run `cubectl shutdown <name>` for every running VM. Prefer guest shutdown to
   `cubectl stop`, which is a host-side forced stop.
2. Run `cubectl list` and confirm that no VMs remain running.
3. Quit Cube.app normally, replace or update the application, and launch the new
   version.
4. Confirm that the network service has started, then start the VMs again.

An updater should offer **Shut Down VMs and Update** and **Update Later** when it
detects running VMs. If a guest cannot shut down, the updater should cancel or
defer the update rather than force-stop it without explicit confirmation.

## Installing a FreeBSD desktop

The **New Virtual Machine** window includes a **Desktop** selector with server,
XFCE, and KDE Plasma choices. Desktop installation requires **Automated
Unattended Installation** and guest networking. Selecting a desktop raises CPU
and memory choices below the recommended baseline to 4 vCPUs and 4 GiB.

Cube first installs the FreeBSD base system, then boots the managed VM and uses
an automatically generated per-VM SSH key to install the desktop packages. It
creates the graphical user `cube`, using the root password entered in the form,
configures LightDM or SDDM, installs the SCFB Xorg configuration and `cube_hid`
service, and powers the VM off when provisioning finishes. The default desktop
framebuffer is 1280×800. Package download time depends on the FreeBSD mirror and
can be substantially longer than the base installation.

## Regression checks

```sh
make test-app
cargo +1.89.0 test --locked
```

The Swift checks use a fake socket server and require no vmnet entitlement.
They cover slow startup, ownership isolation, failed shutdown/restart, startup
timeout cleanup, and rejection of custom NAT in the unprivileged app.
