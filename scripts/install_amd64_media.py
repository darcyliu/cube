"""Run the FreeBSD amd64 scripted installer with a prepared bsdinstall seed."""
import argparse
from pathlib import Path
import tempfile
import time

from check_install import Machine, install_from_menu


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "iso", "disk", "seed", "variables"):
        parser.add_argument(name, type=Path)
    parser.add_argument("cpus", type=int)
    parser.add_argument("ram", type=int)
    args = parser.parse_args()
    directory = Path(tempfile.mkdtemp(prefix="vmm-unattended-"))
    print(f"Installer logs in {directory}", flush=True)
    firmware = Path(__file__).resolve().parents[1] / "firmware/OVMF_CODE.fd"
    vm = Machine(args.binary.resolve(), directory, "install", [
        "--uefi", firmware, "--efi-vars", args.variables.resolve(), "--cdrom", args.iso.resolve(),
        "--disk", args.disk.resolve(), "--disk", str(args.seed.resolve()) + ",ro",
        "--cpus", 1, "--ram", args.ram, "--net", "none"])
    try:
        install_from_menu(vm, "ufs", time.monotonic() + 3600)
    finally:
        vm.cleanup()
    print(f"Installed FreeBSD on {args.disk}")


if __name__ == "__main__":
    main()
