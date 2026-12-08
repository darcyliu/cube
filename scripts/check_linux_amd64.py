"""Verify Linux virtio-fs and bidirectional vsock using a Debian generic amd64 raw image."""
import argparse
import json
from pathlib import Path
import secrets
import os
import socket
import subprocess
import tempfile
import time
from check_desktop import connect, key, pointer

ROOT = Path(__file__).resolve().parents[1]
GUEST_PROBE = """import os, socket, struct, tty
from pathlib import Path
token = Path('/mnt/vmm/token').read_bytes()
def evdev(name):
    for event in Path('/sys/class/input').glob('event*'):
        if (event / 'device/name').read_text().strip() == name:
            return open('/dev/input/' + event.name, 'rb', buffering=0)
    raise RuntimeError(name + ' is missing')

def expect_event(dev, etype, code, value):
    event = struct.Struct('@llHHi')
    while True:
        if event.unpack(dev.read(event.size))[2:] == (etype, code, value):
            return

keyboard = evdev('vmm-keyboard')
tablet = evdev('vmm-tablet')
assert any('virtio' in link.resolve().name for link in Path('/sys/class/drm').glob('card*/device/driver'))
console = os.open('/dev/hvc0', os.O_RDWR | os.O_NOCTTY)
tty.setraw(console)
with socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM) as listener:
    listener.bind((socket.VMADDR_CID_ANY, 4321))
    listener.listen()
    with open('/mnt/vmm/token','rb') as f: assert f.read() == token
    with socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM) as sock:
        sock.connect((socket.VMADDR_CID_HOST, 1234))
        sock.sendall(token)
    with listener.accept()[0] as client:
        client.sendall(token)
        expect_event(keyboard, 1, 30, 1)
        expect_event(tablet, 1, 272, 1)
        assert os.read(console, 1) == b'Z'
        os.write(console, b'VMM_HVC_TX_OK')
        client.sendall(token)
"""


def read_token(stream, count):
    result = bytearray()
    while len(result) < count:
        chunk = stream.recv(count - len(result))
        if not chunk:
            break
        result.extend(chunk)
    return bytes(result)


def check(image, timeout):
    with tempfile.TemporaryDirectory(prefix="vmm-linux-", dir="/tmp") as work:
        directory = Path(work)
        disk = directory / "disk.raw"
        disk.symlink_to(image.resolve(strict=True))
        export = directory / "share"
        export.mkdir()
        token = secrets.token_hex(20).encode()
        (export / "token").write_bytes(token)
        seed = directory / "seed"
        seed.mkdir()
        (seed / "meta-data").write_text("instance-id: vmm-linux-test\nlocal-hostname: vmm-linux\n")
        config = {"write_files": [{"path": "/usr/local/bin/vmm-probe.py", "content": GUEST_PROBE}],
                  "runcmd": [["sh", "-ec", "mkdir -p /mnt/vmm && mount -t virtiofs work /mnt/vmm && "
                             "python3 /usr/local/bin/vmm-probe.py && poweroff"]]}
        (seed / "user-data").write_text("#cloud-config\n" + json.dumps(config))
        iso = directory / "seed.iso"
        subprocess.run(["hdiutil", "makehybrid", "-quiet", "-iso", "-joliet", "-default-volume-name",
                        "CIDATA", "-o", str(iso), str(seed)], check=True)
        control = directory / "vsock"
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
        with socket.socket(socket.AF_UNIX) as server:
            server.bind(str(directory / "host.sock"))
            server.listen()
            server.settimeout(1)
            command = [str(ROOT / "target/debug/cube"), "--uefi", str(ROOT / "firmware/OVMF_CODE.fd"),
                       "--disk", str(disk) + ",cow", "--disk", str(iso) + ",ro", "--efi-vars",
                       str(directory / "vars.fd"), "--share-transport", "virtiofs", "--share", "work",
                       str(export), "--gpu", "virtio", "--input", "virtio", "--console", "virtio",
                       "--vnc", f"127.0.0.1:{port}", "--vsock-map", f"1234={directory / 'host.sock'}",
                       "--vsock-listen", str(control), "--ram", "1536", "--net", "none", "--serial-log", str(directory / "guest-serial.log")]
            serial = directory / "console.log"
            mailbox = directory / "uart"
            guest = subprocess.Popen(command + ["--serial-log", str(serial)], stdin=subprocess.DEVNULL,
                                     env=dict(os.environ, VMM_UART_IN=str(mailbox)))
            try:
                deadline = time.monotonic() + timeout
                while time.monotonic() < deadline and guest.poll() is None:
                    try:
                        peer, _ = server.accept()
                    except TimeoutError:
                        continue
                    with peer:
                        peer.settimeout(10)
                        if read_token(peer, len(token)) != token:
                            raise RuntimeError("incorrect share content over guest-initiated vsock")
                    break
                else:
                    raise RuntimeError("guest did not return the virtio-fs token over vsock")
                with socket.socket(socket.AF_UNIX) as client:
                    client.settimeout(20)
                    client.connect(str(control))
                    client.sendall(b"connect 4321\n")
                    if read_token(client, 3) != b"OK\n":
                        raise RuntimeError("vsock control rejected the guest port")
                    if read_token(client, len(token)) != token:
                        raise RuntimeError("incorrect reply over host-initiated vsock")
                    display, _ = connect("127.0.0.1", port)
                    with display:
                        key(display, ord("a"), True)
                        key(display, ord("a"), False)
                        pointer(display, 1, 32, 48)
                        pointer(display, 0, 32, 48)
                        pending = directory / "uart.next"
                        pending.write_bytes(b"Z")
                        pending.replace(mailbox)
                        if read_token(client, 8) != b"input-ok":
                            raise RuntimeError("guest did not receive graphical and console input")
                    if b"VMM_HVC_TX_OK" not in serial.read_bytes():
                        raise RuntimeError("virtio-console TX missing from the host serial log")
                if guest.wait(timeout=90) != 0:
                    raise RuntimeError("guest poweroff failed")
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
    parser.add_argument("image", type=Path)
    parser.add_argument("--timeout", type=int, default=360)
    args = parser.parse_args()
    check(args.image, args.timeout)
    print("PASS Linux amd64 virtio-fs, bidirectional vsock, GPU driver, VNC input and virtio-console RX/TX")
