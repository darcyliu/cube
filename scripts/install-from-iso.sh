#!/usr/bin/env bash
# ==============================================================================
# scripts/install-from-iso.sh
#
# Automated Installer & Boot Tool for FreeBSD from an Installation ISO
# For macOS Intel Hypervisor VMM
# ==============================================================================

set -e

# Default settings
REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
DEFAULT_ISO="$REPO_ROOT/FreeBSD-14.4-RELEASE-amd64-disc1.iso"
TARGET_DISK="freebsd-installed.img"
DISK_SIZE="20g"
CPUS="2"
RAM_MB="1024"
ISO_PATH=""
VMM_BIN="$REPO_ROOT/target/debug/cube"
USE_SUDO=false
EFI_VARS=""

# ANSI color codes
BOLD="\033[1m"
GREEN="\033[1;32m"
YELLOW="\033[1;33m"
RED="\033[1;31m"
CYAN="\033[1;36m"
RESET="\033[0m"

echo -e "${BOLD}${CYAN}======================================================${RESET}"
echo -e "${BOLD}${CYAN}  macOS Hypervisor: FreeBSD ISO Installation Tool      ${RESET}"
echo -e "${BOLD}${CYAN}======================================================${RESET}\n"

# Parse CLI arguments
while [[ $# -gt 0 ]]; do
    case "$1" in
        --iso|-i)
            ISO_PATH="$2"
            shift 2
            ;;
        --disk|-d)
            TARGET_DISK="$2"
            shift 2
            ;;
        --size|-s)
            DISK_SIZE="$2"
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
        --vmm)
            VMM_BIN="$2"
            shift 2
            ;;
        --sudo)
            USE_SUDO=true
            shift
            ;;
        --help|-h)
            echo "Usage: $0 [OPTIONS]"
            echo ""
            echo "Options:"
            echo "  -i, --iso <PATH>        Path to FreeBSD amd64 ISO image (disc1.iso or bootonly.iso)"
            echo "  -d, --disk <PATH>       Destination virtual disk path (default: freebsd-installed.img)"
            echo "  -s, --size <SIZE>       Target disk size (default: 20g, sparse)"
            echo "  -c, --cpus <N>          Number of virtual CPUs (default: 2)"
            echo "  -m, --ram <MB>          Physical RAM in MB (default: 1024)"
            echo "      --vmm <PATH>        VMM binary (default: ./target/debug/cube)"
            echo "      --sudo              In-process vmnet as root (default: vmnet-proxy)"
            echo "  -h, --help              Show this help message"
            exit 0
            ;;
        *)
            if [[ -z "$ISO_PATH" && -f "$1" ]]; then
                ISO_PATH="$1"
                shift
            else
                echo -e "${RED}[Error] Unknown argument: $1${RESET}"
                exit 1
            fi
            ;;
    esac
done

if [[ -z "$ISO_PATH" ]]; then
    ISO_PATH="$DEFAULT_ISO"
    if [[ ! -f "$ISO_PATH" ]]; then
        bash "$REPO_ROOT/scripts/fetch-iso.sh"
    fi
fi

if [[ ! -f "$ISO_PATH" ]]; then
    echo "ISO file not found: $ISO_PATH" >&2
    exit 1
fi
if ! tar -tf "$ISO_PATH" boot/loader.efi >/dev/null 2>&1 ||
   ! tar -xOf "$ISO_PATH" boot/loader.efi | file - | grep -qi 'x86-64'; then
    echo "Expected a FreeBSD amd64 installation ISO with an x86-64 EFI loader." >&2
    exit 1
fi
# Step 3: Create sparse target virtual disk if not present
if [[ ! -f "$TARGET_DISK" ]]; then
    echo -e "${GREEN}[Cube] Creating sparse destination disk '${TARGET_DISK}' (${DISK_SIZE})...${RESET}"
    if ! command -v mkfile >/dev/null 2>&1; then
        echo -e "${RED}[Error] macOS mkfile is unavailable; cannot create sparse disk '${TARGET_DISK}'.${RESET}" >&2
        exit 1
    fi
    mkfile -n "$DISK_SIZE" "$TARGET_DISK"
else
    echo -e "${YELLOW}[Cube] Using existing destination disk '${TARGET_DISK}' (${DISK_SIZE}).${RESET}"
fi

if [[ ! -x "$VMM_BIN" && "$VMM_BIN" == "$REPO_ROOT/target/debug/cube" ]]; then
    make -C "$REPO_ROOT" build sign
fi
firmware="$REPO_ROOT/firmware/OVMF_CODE.fd"
if [[ ! -f "$firmware" ]]; then
    make -C "$REPO_ROOT" fetch-uefi
fi
EFI_VARS=${EFI_VARS:-"$TARGET_DISK.vars.fd"}
runner=("$VMM_BIN")
network=vmnet-proxy
if [[ "$USE_SUDO" == true ]]; then
    runner=(sudo "$VMM_BIN")
    network=vmnet
fi
echo "In bsdinstall select vtbd1 as the destination disk. The installer ISO is vtbd0."
"${runner[@]}" --uefi "$firmware" --efi-vars "$EFI_VARS" --cdrom "$ISO_PATH" --disk "$TARGET_DISK" \
    --cpus "$CPUS" --ram "$RAM_MB" --net "$network"
printf 'To boot the installed disk:'
printf ' %q' "${runner[@]}" --uefi "$firmware" --efi-vars "$EFI_VARS" --disk "$TARGET_DISK" \
    --cpus "$CPUS" --ram "$RAM_MB" --net "$network"
printf '\n'
