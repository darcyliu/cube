#!/usr/bin/env bash
# ==============================================================================
# scripts/unattended-install.sh
#
# Automated 100% Unattended "Seed" Installation for FreeBSD on macOS amd64 VMM
# Uses a Cloud-Init / BSDInstall CIDATA Seed Drive
# ==============================================================================

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TARGET_DISK="freebsd-unattended.img"
DISK_SIZE="20g"
HOSTNAME="freebsd-vmm"
PASSWORD="root"
SSH_KEY=""
CPUS="2"
RAM_MB="1024"
ISO_PATH=""
BASE="distsets"
SEED_ISO="seed.iso"
VMM_BIN="./target/debug/cube"
USE_SUDO=false

# ANSI color codes
BOLD="\033[1m"
GREEN="\033[1;32m"
YELLOW="\033[1;33m"
RED="\033[1;31m"
CYAN="\033[1;36m"
RESET="\033[0m"

echo -e "${BOLD}${CYAN}======================================================${RESET}"
echo -e "${BOLD}${CYAN}  macOS Hypervisor: Automated Seed Installation       ${RESET}"
echo -e "${BOLD}${CYAN}======================================================${RESET}\n"

# Parse CLI arguments
while [[ $# -gt 0 ]]; do
    case "$1" in
        --disk|-d)
            TARGET_DISK="$2"
            shift 2
            ;;
        --size|-s)
            DISK_SIZE="$2"
            shift 2
            ;;
        --iso|-i)
            ISO_PATH="$2"
            shift 2
            ;;
        --password|-p)
            PASSWORD="$2"
            shift 2
            ;;
        --hostname|-h)
            HOSTNAME="$2"
            shift 2
            ;;
        --ssh-key|-k)
            SSH_KEY="$2"
            shift 2
            ;;
        --cpus|-c)
            CPUS="$2"
            shift 2
            ;;
        --ram|-m)
            RAM_MB="$2"
            shift 2
            ;;
        --efi-vars)
            EFI_VARS="$2"
            shift 2
            ;;
        --base)
            BASE="$2"
            shift 2
            ;;
        --seed)
            SEED_ISO="$2"
            shift 2
            ;;
        --vmm)
            VMM_BIN="$2"
            shift 2
            ;;
        --sudo)
            USE_SUDO=true
            shift
            ;;
        --help)
            echo "Usage: $0 [OPTIONS]"
            echo ""
            echo "Options:"
            echo "  -d, --disk <PATH>      Destination virtual disk path (default: freebsd-unattended.img)"
            echo "  -s, --size <SIZE>      Target disk size (default: 20g, sparse)"
            echo "  -i, --iso <PATH>       Path to FreeBSD amd64 ISO image (disc1.iso)"
            echo "  -p, --password <PASS>  Root password for the installed VM (default: root)"
            echo "  -h, --hostname <NAME>  Hostname for the installed VM (default: freebsd-vmm)"
            echo "  -k, --ssh-key <KEY>    SSH public key or key file to authorize"
            echo "  -c, --cpus <N>         Number of virtual CPUs (default: 2)"
            echo "  -m, --ram <MB>         Physical RAM in MB (default: 1024)"
            echo "      --efi-vars <PATH>  Persistent OVMF variable store"
            echo "      --base <MODE>      distsets (default) or pkgbase (FreeBSD 15.1+ disc1)"
            echo "      --seed <PATH>      Seed ISO path (default: seed.iso)"
            echo "      --vmm <PATH>       VMM binary (default: ./target/debug/cube)"
            echo "      --sudo             In-process vmnet as root (default: vmnet-proxy)"
            exit 0
            ;;
        *)
            echo -e "${RED}[Error] Unknown argument: $1${RESET}"
            exit 1
            ;;
    esac
done

# Step 1: Create Seed ISO
SEED_ARGS=(--output "$SEED_ISO" --hostname "$HOSTNAME" --password "$PASSWORD" --base "$BASE")
if [[ -n "$SSH_KEY" ]]; then
    SEED_ARGS+=(--ssh-key "$SSH_KEY")
fi
"$SCRIPT_DIR/create-seed.sh" "${SEED_ARGS[@]}"

repo=$(cd "$SCRIPT_DIR/.." && pwd)
if [[ -z "$ISO_PATH" ]]; then
    ISO_PATH="$repo/FreeBSD-14.4-RELEASE-amd64-disc1.iso"
    if [[ ! -f "$ISO_PATH" ]]; then
        bash "$SCRIPT_DIR/fetch-iso.sh"
    fi
fi
if [[ ! -f "$TARGET_DISK" ]]; then
    # macOS does not ship GNU truncate. mkfile creates the sparse image this
    # VMM expects and is available on supported macOS releases.
    if ! command -v mkfile >/dev/null 2>&1; then
        echo "[Error] macOS mkfile is unavailable; cannot create sparse disk '$TARGET_DISK'." >&2
        exit 1
    fi
    mkfile -n "$DISK_SIZE" "$TARGET_DISK"
fi
if [[ ! -x "$VMM_BIN" && "$VMM_BIN" == ./target/debug/cube ]]; then
    make -C "$repo" build sign
    VMM_BIN="$repo/target/debug/cube"
fi
if [[ ! -f "$repo/firmware/OVMF_CODE.fd" ]]; then
    make -C "$repo" fetch-uefi
fi
# bsdinstall reads the distribution sets from disc1 and needs no network.
exec python3 -B "$SCRIPT_DIR/install_amd64_media.py" "$VMM_BIN" \
    "$ISO_PATH" "$TARGET_DISK" "$SEED_ISO" "${EFI_VARS:-$TARGET_DISK.vars.fd}" \
    "$CPUS" "$RAM_MB"
