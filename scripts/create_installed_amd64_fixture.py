"""Create a private, key-only FreeBSD 14.4 amd64 UEFI test disk from the official cloud image."""
import argparse
import hashlib
import json
from pathlib import Path
import secrets
import shlex
import subprocess

ROOT = Path(__file__).resolve().parents[1]
IMAGE_SHA256 = "048a8a7b3f2a283f2b3916b70a1b0154e74a595f77cf71d2a9ac35082c5d9fdd"


def create(image, output):
    digest = hashlib.sha256()
    with image.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    if digest.hexdigest() != IMAGE_SHA256:
        raise ValueError("expected the official FreeBSD 14.4 RELEASE amd64 BASIC-CLOUDINIT UFS raw.xz")
    output.mkdir(mode=0o700, exist_ok=False)
    disk = output / "disk.raw"
    with disk.open("xb") as dest:
        subprocess.run(["xz", "-dc", str(image)], stdout=dest, check=True)
    key = output / "guest-key"
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "vmm-test",
                    "-f", str(key)], check=True)
    seed = output / "seed"
    seed.mkdir(mode=0o700)
    (seed / "meta-data").write_text("instance-id: vmm-test\nlocal-hostname: vmm-amd64-test\n")
    token = secrets.token_hex(32)
    public_key = shlex.quote(key.with_suffix(".pub").read_text().strip())
    commands = [
        "set -eu", "umask 077", "mkdir -p /root/.ssh", "chmod 700 /root/.ssh",
        f"printf '%s\\n' {public_key} > /root/.ssh/authorized_keys",
        "chmod 600 /root/.ssh/authorized_keys",
        "sysrc sshd_enable=YES", "sysrc ifconfig_vtnet0=DHCP",
        "sysrc firstboot_freebsd_update_enable=NO",
        "(printf '%s\\n' 'PermitRootLogin prohibit-password' 'PasswordAuthentication no'; "
        "cat /etc/ssh/sshd_config) > /etc/ssh/sshd_config.vmm",
        "install -m 600 /etc/ssh/sshd_config.vmm /etc/ssh/sshd_config",
        "ssh-keygen -A", "/usr/sbin/sshd -t", "rm -f /firstboot",
        f"printf %s {token} > /root/vmm-disk-marker", "sync",
        f'test "$(cat /root/vmm-disk-marker)" = {token}',
        'echo "VMM_FIXTURE_READY arch=$(uname -m) cpus=$(sysctl -n hw.ncpu)" > /dev/ttyu0',
        "/sbin/shutdown -p now",
    ]
    (seed / "user-data").write_text("#cloud-config\nhostname: vmm-amd64-test\nruncmd:\n" +
                                    "".join("  - " + json.dumps(cmd) + "\n" for cmd in commands))
    iso = output / "seed.iso"
    subprocess.run(["hdiutil", "makehybrid", "-quiet", "-iso", "-joliet", "-default-volume-name",
                    "CIDATA", "-o", str(iso), str(seed)], check=True)
    serial = output / "serial.log"
    args = [str(ROOT / "target/debug/cube"), "--uefi", str(ROOT / "firmware/OVMF_CODE.fd"),
            "--disk", str(disk), "--disk", str(iso) + ",ro", "--cpus", "2", "--blk-queues", "2",
            "--ram", "1536", "--net", "none", "--efi-vars", str(output / "vars.fd"),
            "--serial-log", str(serial)]
    with (output / "provision.log").open("wb") as log:
        subprocess.run(args, cwd=ROOT, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                       timeout=600, check=True)
    if b"VMM_FIXTURE_READY arch=amd64 cpus=2" not in serial.read_bytes():
        raise RuntimeError(f"guest provisioning failed; inspect {serial}")
    print(f"Provisioned {disk}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", type=Path, help="FreeBSD-14.4-RELEASE-amd64-BASIC-CLOUDINIT-ufs.raw.xz")
    parser.add_argument("output", type=Path, help="new fixture directory")
    args = parser.parse_args()
    create(args.image.resolve(strict=True), args.output.resolve())
