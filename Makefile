.PHONY: all build sign sign-networking test release clean fetch-uefi fetch-iso verify vmnet-service vmnet-service-bridge app debug-app run-app test-app

all: build sign

CARGO := cargo +1.89.0
CUBE_BIN := target/debug/cube
CUBE_RELEASE_BIN := target/release/cube
APP_BUNDLE ?= dist/Cube.app
MACOS_TARGET ?= x86_64-apple-macos10.15
SWIFT_FLAGS ?= -O
APP_ENTITLEMENTS ?= app/Cube/Resources/Cube.entitlements

build:
	$(CARGO) build

test:
	$(CARGO) test --lib

# QEMU 9.2.0 stores these as bz2. The uncompressed sizes are still required.
fetch-uefi:
	mkdir -p firmware
	@if [ ! -f firmware/OVMF_CODE.fd ]; then \
		curl -fsSL -o firmware/OVMF_CODE.fd.bz2 https://github.com/qemu/qemu/raw/v9.2.0/pc-bios/edk2-x86_64-code.fd.bz2 && \
		bunzip2 -c firmware/OVMF_CODE.fd.bz2 > firmware/OVMF_CODE.fd && \
		rm -f firmware/OVMF_CODE.fd.bz2; \
	fi
	@if [ ! -f firmware/OVMF_VARS.fd ]; then \
		curl -fsSL -o firmware/OVMF_VARS.fd.bz2 https://github.com/qemu/qemu/raw/v9.2.0/pc-bios/edk2-i386-vars.fd.bz2 && \
		bunzip2 -c firmware/OVMF_VARS.fd.bz2 > firmware/OVMF_VARS.fd && \
		rm -f firmware/OVMF_VARS.fd.bz2; \
	fi
	@code_sz=$$(wc -c < firmware/OVMF_CODE.fd | tr -d ' '); \
	if [ "$$code_sz" != "3653632" ]; then \
		echo "firmware/OVMF_CODE.fd is $$code_sz bytes, want 3653632"; \
		rm -f firmware/OVMF_CODE.fd; \
		exit 1; \
	fi
	@vars_sz=$$(wc -c < firmware/OVMF_VARS.fd | tr -d ' '); \
	if [ "$$vars_sz" != "540672" ]; then \
		echo "firmware/OVMF_VARS.fd is $$vars_sz bytes, want 540672"; \
		rm -f firmware/OVMF_VARS.fd; \
		exit 1; \
	fi

# FreeBSD 14.4-RELEASE amd64 disc1. The ISO is gitignored.
fetch-iso:
	sh scripts/fetch-iso.sh

verify:
	python3 -B scripts/verify.py $(VERIFY_ARGS)

sign:
	codesign --entitlements entitlements.plist --force -s - $(CUBE_BIN)

# Native macOS menu bar app. The x86_64 host target is intentional: the VMM
# uses Hypervisor.framework's Intel API and cannot run as an Apple Silicon app.
app: build sign
	@mkdir -p "$(APP_BUNDLE)/Contents/MacOS" "$(APP_BUNDLE)/Contents/Resources" target/swift-cache
	swiftc $(SWIFT_FLAGS) -target $(MACOS_TARGET) -module-cache-path target/swift-cache \
		app/Cube/Sources/ServiceManager.swift app/Cube/Sources/SystemMetrics.swift \
		app/Cube/Sources/VMManager.swift app/Cube/Sources/ImageCacheManager.swift \
		app/Cube/Sources/NewVMWindowController.swift app/Cube/Sources/DashboardWindowController.swift \
		app/Cube/Sources/VMCommandsSheetController.swift app/Cube/Sources/VMLogWindowController.swift \
		app/Cube/Sources/MenuController.swift app/Cube/Sources/PreferencesWindowController.swift \
		app/Cube/Sources/AppDelegate.swift app/Cube/Sources/main.swift \
		-o "$(APP_BUNDLE)/Contents/MacOS/CubeBar"
	cp app/Cube/Resources/Info.plist "$(APP_BUNDLE)/Contents/Info.plist"
	cp app/Cube/Resources/AppIcon.icns "$(APP_BUNDLE)/Contents/Resources/AppIcon.icns"
	./scripts/embed-cube-helper.sh "$(CUBE_BIN)" "$(APP_BUNDLE)"
	codesign --force --deep --sign - --entitlements $(APP_ENTITLEMENTS) "$(APP_BUNDLE)"

debug-app: build
	$(MAKE) app SWIFT_FLAGS=-g APP_ENTITLEMENTS=app/Cube/Resources/Cube.debug.entitlements

run-app: app
	open "$(APP_BUNDLE)"

test-app:
	@mkdir -p target/swift-cache
	swiftc -target $(MACOS_TARGET) -module-cache-path target/swift-cache \
		$(filter-out app/Cube/Sources/main.swift,$(wildcard app/Cube/Sources/*.swift)) \
		app/Cube/Tests/VMManagementTests.swift -o target/vm-management-tests
	target/vm-management-tests
	swiftc -target $(MACOS_TARGET) -module-cache-path target/swift-cache \
		$(filter-out app/Cube/Sources/main.swift,$(wildcard app/Cube/Sources/*.swift)) \
		app/Cube/Tests/ServiceManagerTests.swift -o target/service-manager-tests
	target/service-manager-tests
	swiftc -target $(MACOS_TARGET) -module-cache-path target/swift-cache \
		$(filter-out app/Cube/Sources/main.swift,$(wildcard app/Cube/Sources/*.swift)) \
		app/Cube/Tests/VMLogLayoutTests.swift -o target/vm-log-layout-tests
	target/vm-log-layout-tests

# Long-running vmnet proxy. Build as your user first (`make all`), then `make vmnet-service`.
# `sudo make vmnet-service` is refused: it would record SUDO_UID as root.
vmnet-service:
	@test "$$(id -u)" -ne 0 || { echo "[Cube] Run 'make vmnet-service' as your user, not 'sudo make'."; exit 1; }
	@test -x $(CUBE_BIN) || { echo "[Cube] Run 'make all' as your user first."; exit 1; }
	sudo $(CUBE_BIN) --vmnet-service $(if $(SUBNET),--subnet $(SUBNET),)

vmnet-service-bridge:
	@test "$$(id -u)" -ne 0 || { echo "[Cube] Run 'make vmnet-service-bridge' as your user, not 'sudo make'."; exit 1; }
	@test -x $(CUBE_BIN) || { echo "[Cube] Run 'make all' as your user first."; exit 1; }
	sudo $(CUBE_BIN) --vmnet-service --bridge $(IFACE)

# Restricted com.apple.vm.networking — needs Apple-granted App ID + provisioning profile.
# Example:
#   IDENTITY="Apple Development: You (TEAMID)" \
#   PROFILE="$$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles/….provisionprofile" \
#   BUNDLE_ID=net.neuralengine.cube \
#   make sign-networking
sign-networking: build
	IDENTITY="$(IDENTITY)" PROFILE="$(PROFILE)" BUNDLE_ID="$(BUNDLE_ID)" \
		CUBE_BIN="$(CUBE_BIN)" ./scripts/sign-networking.sh

release:
	$(CARGO) build --release
	codesign --entitlements entitlements.plist --force -s - $(CUBE_RELEASE_BIN)

clean:
	$(CARGO) clean
