# Robine Wake 2 — build entry point.
#
#   make image                 build the image for BOARD (default: qemu)
#   make qemu                  boot the QEMU image (Ctrl-A X to quit)
#   make deploy HOST=…         push only the daemon to a running dev image
#   make update HOST=…         signed A/B firmware update (BOARD=rpi3)
#   make burn DEVICE=…         write the whole SD card (BOARD=rpi3)
#   make backup-v1 HOST=…      save a v1 (Nerves) device's /data before a burn
#   make restore-v1 HOST=…     put that backup on the Rust image
#   make menuconfig            tune the Buildroot configuration
#   make savedefconfig         write it back to br-external/configs
#   make test                  host tests of the Rust workspace

BOARD ?= qemu
# Development image: `make deploy` may replace the daemon (OPS-002). The Pi 3
# image is a release by default, signed with the v1 release key; DEV=1 makes
# a development one, signed with output/keys.
DEV ?= $(if $(filter rpi3,$(BOARD)),0,1)
HOST ?= robine-wake.local
SSH_PORT ?= 22
# Dev devices and VMs get their own known_hosts: images are rebuilt often.
SSH_OPTS ?= -o UserKnownHostsFile=$(abspath output/known_hosts) -o StrictHostKeyChecking=accept-new

BR_VERSION := 2026.02.3
BR_SHA256 := 5a59e7501b0b4ec52c41f4bfa79412320e0b37eae5f719605a258e8d0c6fc7fb
BR_TARBALL := buildroot-$(BR_VERSION).tar.xz

TOP := $(abspath .)
CACHE := $(TOP)/.cache
BR_DIR := $(CACHE)/buildroot-$(BR_VERSION)
OUT := $(TOP)/output/$(BOARD)
DIST := $(TOP)/output/dist
BR_MAKE := $(MAKE) -C $(BR_DIR) O=$(OUT) BR2_EXTERNAL=$(TOP)/br-external \
	BR2_DL_DIR=$(CACHE)/dl

ifeq ($(BOARD),rpi0)
RUST_TARGET := arm-unknown-linux-musleabihf
# No Bluetooth on this board: a Matter dimmer is paired over the network only.
DAEMON_FEATURES ?= matter
else
RUST_TARGET := aarch64-unknown-linux-musl
# The Matter dimmer (ACC-005), commissioned over Bluetooth LE or the network.
DAEMON_FEATURES ?= matter,matter-ble
endif
DAEMON := $(TOP)/target/$(RUST_TARGET)/release/robine-wake
AUTHORIZED_KEYS ?= $(wildcard $(HOME)/.ssh/id_*.pub)
# The repository's .env (ROBINE_WIFI_*, ROBINE_FWUP_PRIVATE_KEY), as v1.
WITH_ENV := $(TOP)/scripts/with-env
FWUP_HOST := $(OUT)/host/bin/fwup
FIRMWARE := $(OUT)/images/robine-wake.fw
BACKUP_ROOT := $(TOP)/output/backup-v1

# Firmware version stamped by fwup (OPS-001); each build is distinct.
ifndef ROBINE_FW_VERSION
ROBINE_FW_VERSION := 0.1.0-$(shell date -u +%Y%m%d%H%M%S)-$(shell git rev-parse --short HEAD 2>/dev/null || echo nogit)
endif
export ROBINE_FW_VERSION

.PHONY: image dist daemon defconfig menuconfig savedefconfig qemu deploy update burn backup-v1 restore-v1 test clean distclean

ifeq ($(DEV),1)
export ROBINE_RELEASE_KEY_REQUIRED := 0
else
export ROBINE_RELEASE_KEY_REQUIRED := $(if $(filter rpi3,$(BOARD)),1,0)
endif

image: dist $(OUT)/.config
	sed -i '/BR2_PACKAGE_ROBINE_WAKE_DEV_MODE/d' $(OUT)/.config
	$(if $(filter 1,$(DEV)),echo 'BR2_PACKAGE_ROBINE_WAKE_DEV_MODE=y' >> $(OUT)/.config)
	$(BR_MAKE) olddefconfig
	$(BR_MAKE) robine-wake-dirclean robine-airplayd-dirclean
	# rpi-firmware copies config.txt and cmdline.txt at install time and
	# Buildroot does not track them: reinstall so a board edit reaches the image.
	$(if $(filter rpi3 rpi0,$(BOARD)),$(BR_MAKE) rpi-firmware-dirclean)
	$(WITH_ENV) $(BR_MAKE)
	@ls -l $(OUT)/images

$(BR_DIR)/Makefile:
	mkdir -p $(CACHE)/dl
	[ -f $(CACHE)/dl/$(BR_TARBALL) ] || \
		curl -fL -o $(CACHE)/dl/$(BR_TARBALL) https://buildroot.org/downloads/$(BR_TARBALL)
	echo "$(BR_SHA256)  $(CACHE)/dl/$(BR_TARBALL)" | sha256sum -c -
	tar -xf $(CACHE)/dl/$(BR_TARBALL) -C $(CACHE)
	touch $@

$(OUT)/.config: br-external/configs/robine_$(BOARD)_defconfig | $(BR_DIR)/Makefile
	$(BR_MAKE) robine_$(BOARD)_defconfig

defconfig: | $(BR_DIR)/Makefile
	$(BR_MAKE) robine_$(BOARD)_defconfig

menuconfig: $(OUT)/.config
	$(BR_MAKE) menuconfig

savedefconfig: $(OUT)/.config
	$(BR_MAKE) savedefconfig BR2_DEFCONFIG=$(TOP)/br-external/configs/robine_$(BOARD)_defconfig

# The daemon and the AirPlay 2 receiver it supervises (robine-airplayd).
daemon:
	cargo build --release --locked --target $(RUST_TARGET) -p robine-daemon \
		--no-default-features --features "$(DAEMON_FEATURES)"
	cargo build --release --locked --target $(RUST_TARGET) -p robine-airplayd

# Staging directory installed by the robine-wake Buildroot package.
dist: daemon
	rm -rf $(DIST)
	mkdir -p $(DIST)/bin
	cp $(DAEMON) $(DIST)/bin/robine-wake
	cp $(dir $(DAEMON))robine-reboot $(DIST)/bin/robine-reboot
	cp $(dir $(DAEMON))robine-airplayd $(DIST)/bin/robine-airplayd
	cp -a assets/web $(DIST)/web
	cp -a assets/sounds $(DIST)/sounds
	$(if $(AUTHORIZED_KEYS),cat $(AUTHORIZED_KEYS) > $(DIST)/authorized_keys)

qemu:
	$(OUT)/images/run-qemu.sh

# Development images only (OPS-002): replaces the daemon without reflashing.
deploy: daemon
	ssh $(SSH_OPTS) -p $(SSH_PORT) root@$(HOST) 'cat > /data/dev/robine-wake.new && \
		chmod 0755 /data/dev/robine-wake.new && \
		mv /data/dev/robine-wake.new /data/dev/robine-wake && \
		touch /data/dev/enabled && sv restart robine-wake && sv status robine-wake' < $(DAEMON)

# Signed A/B firmware update of a running device (OPS-001, Raspberry Pi).
# Without --enable-trim: up to 2026-12-02 the fwup of the images passed
# {start, end} to BLKDISCARD, which takes {start, length}, and formatting the
# other boot partition erased the logical partition table and the start of a
# rootfs. Images built before the fix still carry it in robine-update.
update:
	ssh $(SSH_OPTS) -p $(SSH_PORT) root@$(HOST) \
		'sed "s/ --enable-trim//" /usr/sbin/robine-update > /run/robine-update && sh /run/robine-update $(UPDATE_FLAGS)' \
		< $(OUT)/images/robine-wake.fw

# The whole card, first install or switch from v1 (Nerves): its partitions
# differ, so `update` cannot get there. /data is formatted: backup-v1 first.
burn:
	@test -n "$(DEVICE)" || { echo "Usage: make burn BOARD=$(BOARD) DEVICE=/dev/sdX" >&2; exit 1; }
	@test -b "$(DEVICE)" || { echo "$(DEVICE) is not a block device" >&2; exit 1; }
	@test -f "$(FIRMWARE)" || { echo "Missing $(FIRMWARE): make image BOARD=$(BOARD)" >&2; exit 1; }
	@disk=$$(basename "$(DEVICE)"); \
	 case "$$disk" in mmcblk*) ;; *) \
	   [ "$$(cat /sys/block/$$disk/removable 2>/dev/null)" = 1 ] || \
	     { echo "Refusing $(DEVICE): not a removable disk" >&2; exit 1; } ;; \
	 esac; \
	 if grep -q "^$(DEVICE)" /proc/mounts; then \
	   echo "$(DEVICE) has mounted partitions: unmount them first" >&2; exit 1; \
	 fi
	@lsblk -o NAME,SIZE,MODEL,LABEL "$(DEVICE)"
	@printf 'Erase %s and write %s? Type yes: ' "$(DEVICE)" "$(notdir $(FIRMWARE))"; \
	 read answer; [ "$$answer" = yes ] || { echo "Aborted." >&2; exit 1; }
	$(if $(filter 0,$(shell test -w $(DEVICE) && echo 1 || echo 0)),sudo) \
		$(FWUP_HOST) -a -d $(DEVICE) -i $(FIRMWARE) -t complete

# A v1 (Nerves) device's state, over its SFTP subsystem.
backup-v1:
	@dir=$(BACKUP_ROOT)/$$(date -u +%Y%m%dT%H%M%SZ); mkdir -p "$$dir"; \
	 batch=$$(mktemp); trap 'rm -f "$$batch"' EXIT; \
	 printf '%s\n' \
	   "lcd $$dir" \
	   'get /data/robine_wake.json' \
	   '-get /data/robine_wake_auth.json' \
	   '-get /data/robine_wake_critical_events.json' \
	   '-get -r /data/sounds' > "$$batch"; \
	 sftp $(SSH_OPTS) -P $(SSH_PORT) -b "$$batch" root@$(HOST) || \
	   { echo "Backup failed" >&2; exit 1; }; \
	 ls -la "$$dir"; echo "Backup in $$dir"

# The latest backup-v1 (or BACKUP=dir) on a running Rust image: alarms, naps,
# buttons and settings in robine_wake.json, the critical events, the imported
# sounds in /data/sounds, the other v1 files kept aside in /data/robine-wake/v1. The daemon feeds the
# hardware watchdog: it is stopped only while the JSON file is swapped.
restore-v1:
	@dir=$${BACKUP:-$$(ls -1d $(BACKUP_ROOT)/*/ 2>/dev/null | tail -1)}; dir=$${dir%/}; \
	 test -f "$$dir/robine_wake.json" || { echo "No backup (make backup-v1, or BACKUP=dir)" >&2; exit 1; }; \
	 echo "Restoring $$dir to $(HOST)"; \
	 tar -C "$$dir" -cf - $$(cd "$$dir" && ls -1A) | \
	   ssh $(SSH_OPTS) -p $(SSH_PORT) root@$(HOST) 'set -e; \
	     rm -rf /data/robine-wake/v1; mkdir -p /data/robine-wake/v1; \
	     tar -C /data/robine-wake/v1 -xf -; \
	     if [ -d /data/robine-wake/v1/sounds ]; then mkdir -p /data/sounds; \
	       cp -a /data/robine-wake/v1/sounds/. /data/sounds/; fi; \
	     sv stop robine-wake; \
	     cp /data/robine-wake/v1/robine_wake.json /data/robine-wake/robine_wake.json; \
	     for f in robine_wake_critical_events.json robine_wake_auth.json; do \
	       if [ -f /data/robine-wake/v1/$$f ]; then cp /data/robine-wake/v1/$$f /data/robine-wake/; fi; done; \
	     sv start robine-wake; sleep 2; sv status robine-wake'

test:
	cargo test --locked

clean:
	rm -rf $(OUT) $(DIST)

distclean:
	rm -rf $(TOP)/output $(TOP)/target

# The mobile app, the website and the remote button.
include apps.mk
