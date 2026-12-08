# Verification

Host is macOS 10.15 or newer on Intel. `scripts/verify.py` uses the same gate
as the `vmm` binary. The marketing major comes from `kern.osproductversion`
when that sysctl exists. Otherwise Darwin 19 is macOS 10.15: Darwin 5 through
19 map to marketing 10, and Darwin 20 and later map to darwin − 9. The check
is marketing major >= 10. It does not compare the Darwin major to 26.

Rosetta is refused when `sysctl.proc_translated` is 1 or `hw.optional.arm64`
is 1. A missing sysctl means the process is not translated. `uname -m` is not
the check.

```sh
python3 -B scripts/verify.py
python3 -B scripts/verify.py --suite full
```

`--suite quick` (the default) runs `cargo +1.89.0 test --lib`, builds and
codesigns `target/debug/cube`, then runs the payload, two-vCPU SMP and OVMF smokes.
`--suite full` adds `scripts/check_freebsd.py`. That smoke boots the FreeBSD
14.4 amd64 disc1 ISO with `--net vmnet-proxy` and does not fall back to
`--net none`. Start the service first (`make vmnet-service`) and run the full
suite as your user: the proxy rejects root.

`make fetch-uefi` and `make fetch-iso` download firmware and the ISO. Neither
file is committed. See [freebsd_amd64.md](freebsd_amd64.md).

For an installed-system test, start the vmnet proxy and supply an offline
FreeBSD amd64 UEFI disk configured for DHCP and root public-key SSH. The
runner copies EFI variables and writes disk changes to a temporary overlay.
It checks two online CPUs, two active NIC queue pairs, the entropy driver,
disk readback over SSH and guest poweroff.

```sh
python3 -B scripts/check_installed_amd64.py disk.img guest-test-key --efi-vars disk.img.vars.fd
```

To create a fixture, download the FreeBSD 14.4 RELEASE amd64 BASIC-CLOUDINIT
UFS raw.xz image. With the signed VMM and OVMF firmware in place, run
the following commands from the repository root. The first command verifies
the compressed image checksum and provisions a new directory containing
the private SSH identity, raw disk and EFI variables. Allow space for a
6 GiB disk in addition to the download.

```sh
python3 -B scripts/create_installed_amd64_fixture.py \
  FreeBSD-14.4-RELEASE-amd64-BASIC-CLOUDINIT-ufs.raw.xz target/freebsd-test
python3 -B scripts/check_installed_amd64.py target/freebsd-test/disk.raw \
  target/freebsd-test/guest-key --efi-vars target/freebsd-test/vars.fd
```

## x86 asynchronous block I/O

Managed and direct x86 VMs start one ordered host I/O worker per VirtIO disk.
Reads, writes, and flushes execute outside the PCI and interrupt-delivery locks.
Only the PCI owner publishes guest buffers, status, and used-ring entries.
Reset invalidates old completions; bus-master disable defers publication.
Shutdown closes submission channels and joins disk workers outside the PCI lock.

The worker currently permits one request in flight per disk, including across
multiple negotiated queues. This bounds memory and preserves host I/O ordering;
it does not provide parallel I/O within one disk. Shared-folder I/O is unchanged.

Focused regression coverage:
`cargo +1.89.0 test --lib devices::virtio::block::worker -- --test-threads=1`.
Tests use a blocked backend to check nonblocking submission, completion after
release, reset without stale guest writes, and bus-master disable/re-enable.
A real guest mixed storage/network soak remains necessary before claiming
end-to-end performance or stability improvements.
