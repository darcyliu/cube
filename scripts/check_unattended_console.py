#!/usr/bin/env python3
"""Check serial input from the amd64 EFI loader through the installer shell."""
import argparse
from pathlib import Path
import secrets
import tempfile
import time

from check_install import Machine, enter_installer_shell, escaped, line_present


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("iso", type=Path)
    parser.add_argument("--firmware", type=Path, default=Path(__file__).resolve().parents[1]
                        / "firmware/OVMF_CODE.fd")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="vmm-installer-console-") as work:
        directory = Path(work)
        vm = Machine(args.binary.resolve(), directory, "console", [
            "--uefi", args.firmware.resolve(), "--cdrom", args.iso.resolve(),
            "--efi-vars", directory / "vars.fd", "--net", "none"])
        try:
            deadline = time.monotonic() + 300
            enter_installer_shell(vm, deadline)
            token = secrets.token_hex(16)
            vm.send(f"printf '\\n{escaped(token)}\\n'; poweroff", deadline)
            vm.wait_for(lambda: line_present(vm.text(True), token), deadline, "serial readback")
            vm.powered_off(deadline)
        finally:
            vm.cleanup()
    print("PASS EFI menu, single-user shell, UART command and ACPI poweroff")


if __name__ == "__main__":
    main()
