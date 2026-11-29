#!/bin/sh
# Raspberry Pi 3 post-build: firmware signing key and on-device fwup tasks.
set -e

TARGET_DIR=$1
BOARD_DIR=$(cd "$(dirname "$0")" && pwd)
FWUP="$HOST_DIR/bin/fwup"

# Ed25519 key pair for signed updates (OPS-001.1), resolved by fwup-key.sh:
# the v1 release key (ROBINE_FWUP_PRIVATE_KEY), a ROBINE_FWUP_KEY_DIR, or a
# development pair generated once under output/keys.
. "$BOARD_DIR/fwup-key.sh"
install -D -m 0644 "$FWUP_PUBLIC_KEY" "$TARGET_DIR/etc/robine-wake/fwup-key.pub"

# Wi-Fi from the build environment (ROBINE_WIFI_SSID / ROBINE_WIFI_PASSPHRASE,
# as v1). /data/network/wpa_supplicant.conf, when present, takes precedence.
rm -f "$TARGET_DIR/etc/wpa_supplicant.conf"
if [ -n "${ROBINE_WIFI_SSID:-}" ]; then
	ssid_bytes=$(printf %s "$ROBINE_WIFI_SSID" | wc -c)
	psk_bytes=$(printf %s "${ROBINE_WIFI_PASSPHRASE:-}" | wc -c)
	if [ "$ssid_bytes" -gt 32 ] || [ "$psk_bytes" -lt 8 ] || [ "$psk_bytes" -gt 63 ]; then
		echo "ROBINE_WIFI_SSID is 1-32 bytes and ROBINE_WIFI_PASSPHRASE 8-63 bytes" >&2
		exit 1
	fi
	case "$ROBINE_WIFI_SSID$ROBINE_WIFI_PASSPHRASE" in
		*'"'*|*'\\'*)
			echo "ROBINE_WIFI_SSID / ROBINE_WIFI_PASSPHRASE: no \" or \\ characters" >&2
			exit 1
			;;
	esac
	umask 077
	# Buildroot's wpa_supplicant has no control interface: a ctrl_interface
	# line makes it reject the whole file.
	cat > "$TARGET_DIR/etc/wpa_supplicant.conf" <<-WPA
	country=FR

	network={
		ssid="$ROBINE_WIFI_SSID"
		psk="$ROBINE_WIFI_PASSPHRASE"
		key_mgmt=WPA-PSK
	}
	WPA
	umask 022
	echo "Wi-Fi: $ROBINE_WIFI_SSID"
else
	echo "Wi-Fi: not configured (ROBINE_WIFI_SSID unset), Ethernet only"
fi
chmod 0755 "$TARGET_DIR/usr/sbin/robine-leds"

# Bluetooth audio (v1 nerves_system_rpi3/rootfs_overlay/var/lib): pairing
# keys persist on /data, the D-Bus machine id lives in /tmp.
mkdir -p "$TARGET_DIR/var/lib"
rm -rf "$TARGET_DIR/var/lib/bluetooth" "$TARGET_DIR/var/lib/dbus"
ln -sfn /data/bluetooth "$TARGET_DIR/var/lib/bluetooth"
ln -sfn /tmp/dbus "$TARGET_DIR/var/lib/dbus"
# bluez-alsa 5 renamed its tools; drop leftovers of an incremental build
# that once had Buildroot's 4.x package (as v1's post-build.sh).
if [ -x "$TARGET_DIR/usr/bin/bluealsad" ]; then
	rm -f "$TARGET_DIR/usr/bin/bluealsa" "$TARGET_DIR/usr/bin/bluealsa-cli" \
		"$TARGET_DIR/usr/bin/a2dpconf" \
		"$TARGET_DIR/etc/dbus-1/system.d/bluealsa.conf" \
		"$TARGET_DIR/usr/share/dbus-1/system.d/bluealsa.conf"
fi

mkdir -p "$TARGET_DIR/usr/share/fwup"
ROBINE_BOARD_DIR=$BOARD_DIR ROBINE_FW_VERSION=${ROBINE_FW_VERSION:-0.0.0-dev} \
	"$FWUP" -c -f "$BOARD_DIR/fwup-ops.conf" -o "$TARGET_DIR/usr/share/fwup/ops.fw"

chmod 0755 "$TARGET_DIR/usr/sbin/robine-fw" "$TARGET_DIR/usr/sbin/robine-update"
