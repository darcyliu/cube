"""Boot a disposable overlay of a provisioned FreeBSD amd64 guest and verify SMP, I/O, and ACPI poweroff."""
import argparse
import json
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def check(disk, identity, variables, timeout, ram_mb, balloon_mb):
    with tempfile.TemporaryDirectory(prefix="vmm-installed-") as work:
        work = Path(work)
        base = work / "disk.img"
        base.symlink_to(disk.resolve(strict=True))
        store = work / "vars.fd"
        shutil.copyfile(variables, store)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = str(sock.getsockname()[1])
        mac = "02:" + secrets.token_bytes(5).hex(":")
        guest = subprocess.Popen([
            str(ROOT / "target/debug/cube"), "--uefi", str(ROOT / "firmware/OVMF_CODE.fd"),
            "--efi-vars", str(store), "--disk", str(base) + ",cow", "--cpus", "2",
            "--ram", str(ram_mb),
            *(["--balloon-target", str(balloon_mb), "--balloon-control", str(work / "balloon.sock")] if balloon_mb else []),
            "--blk-queues", "2", "--net-queue-pairs", "2",
            "--net", "vmnet-proxy", "--mac", mac, "--ssh-port", port,
        ], cwd=ROOT, stdin=subprocess.DEVNULL)
        ssh = ["ssh", "-F", "/dev/null", "-i", str(identity.resolve()), "-p", port,
               "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes", "-o", "ConnectTimeout=3",
               "-o", "StrictHostKeyChecking=accept-new",
               "-o", f"UserKnownHostsFile={work / 'known_hosts'}", "root@127.0.0.1"]
        try:
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                if guest.poll() is not None:
                    raise RuntimeError(f"VMM exited before SSH with status {guest.returncode}")
                try:
                    if subprocess.run(ssh + ["true"], capture_output=True, timeout=5).returncode == 0:
                        break
                except subprocess.TimeoutExpired:
                    pass
                time.sleep(1)
            else:
                raise RuntimeError("guest did not accept SSH before the boot deadline")
            if balloon_mb:
                def control(command):
                    with socket.socket(socket.AF_UNIX) as client:
                        client.settimeout(5)
                        client.connect(str(work / "balloon.sock"))
                        client.sendall(json.dumps(command).encode() + b"\n")
                        with client.makefile("rb") as reply:
                            result = json.loads(reply.readline())
                    if not result["ok"]:
                        raise RuntimeError(f"balloon control failed: {result}")
                    return result

                for target in (balloon_mb, 0):
                    control({"set_mib": target})
                    deadline = time.monotonic() + 75
                    while time.monotonic() < deadline:
                        state = control({"status": True})
                        if state["converged"] and state["held_pages"] == target * 256:
                            break
                        time.sleep(0.5)
                    else:
                        raise RuntimeError(f"balloon failed to reach {target} MiB: {state}")
                    subprocess.run(ssh + [f'test "$(sysctl -n dev.vtballoon.0.current)" = {target * 256}'],
                                   check=True, timeout=10)
                    print(f"PASS balloon converged at {target} MiB", flush=True)
            token = secrets.token_hex(32)
            probe = ('set -eu; test "$(uname -m)" = amd64; test "$(sysctl -n hw.ncpu)" = 2; '
                     f'test "$(sysctl -n hw.physmem)" -ge {int(ram_mb * 0.9) << 20}; '
                     'test "$(sysctl -n dev.vtnet.0.act_vq_pairs)" = 2; '
                     'sysctl -n dev.vtrnd.0.%driver | grep -qx vtrnd; '
                     'file=$(mktemp /root/vmm-smoke.XXXXXX); '
                     f'printf %s {token} > "$file"; sync; cat "$file"; rm "$file"')
            reply = subprocess.run(ssh + [probe], check=True, stdout=subprocess.PIPE, timeout=30)
            if reply.stdout != token.encode():
                raise RuntimeError("guest disk readback differed from the value sent over SSH")
            subprocess.run(ssh + ["(sleep 2; /sbin/shutdown -p now) </dev/null >/dev/null 2>&1 &"], check=True, timeout=15)
            if guest.wait(timeout=90) != 0:
                raise RuntimeError(f"VMM failed during guest shutdown with status {guest.returncode}")
        finally:
            if guest.poll() is None:
                guest.terminate()
                try:
                    guest.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    guest.kill()
                    guest.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("disk", type=Path, help="offline UEFI disk with DHCP and root key-based SSH")
    parser.add_argument("identity", type=Path, help="SSH identity authorized on that disk")
    parser.add_argument("--efi-vars", type=Path, default=ROOT / "firmware/OVMF_VARS.fd")
    parser.add_argument("--boot-timeout", type=int, default=240)
    parser.add_argument("--ram", type=int, default=1024, help="guest memory in MiB")
    parser.add_argument("--balloon-target", type=int, default=0, help="balloon size in MiB")
    args = parser.parse_args()
    if not args.identity.is_file():
        parser.error("SSH identity file is missing")
    try:
        check(args.disk, args.identity, args.efi_vars, args.boot_timeout, args.ram, args.balloon_target)
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
    print("PASS installed amd64 SMP, two active NIC queue pairs, entropy driver, SSH, disk readback, and guest shutdown")
