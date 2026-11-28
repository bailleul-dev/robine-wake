# Sourced by post-build.sh and post-image.sh: sets FWUP_PUBLIC_KEY and
# FWUP_PRIVATE_KEY, the firmware signing pair (OPS-001.1).
#
#   ROBINE_FWUP_PRIVATE_KEY  path to the v1 (Nerves) release private key; its
#                            public half is the repository's
#                            rootfs_overlay/etc/robine-wake/fwup-key.pub, so a
#                            v1 device and this image trust the same key.
#   ROBINE_FWUP_KEY_DIR      a directory holding fwup-key.pub and fwup-key.priv.
#   otherwise                a development pair, generated once under
#                            output/keys; refused when the Makefile builds a
#                            release image (ROBINE_RELEASE_KEY_REQUIRED=1).
REPO_DIR=$(cd "$BOARD_DIR/../../../../.." && pwd)

if [ -n "${ROBINE_FWUP_PRIVATE_KEY:-}" ]; then
	# As in .env: absolute, ~/…, or relative to the repository root.
	case "$ROBINE_FWUP_PRIVATE_KEY" in
		/*) FWUP_PRIVATE_KEY=$ROBINE_FWUP_PRIVATE_KEY ;;
		"~/"*) FWUP_PRIVATE_KEY=$HOME/${ROBINE_FWUP_PRIVATE_KEY#"~/"} ;;
		*) FWUP_PRIVATE_KEY=$REPO_DIR/$ROBINE_FWUP_PRIVATE_KEY ;;
	esac
	FWUP_PUBLIC_KEY=$REPO_DIR/rootfs_overlay/etc/robine-wake/fwup-key.pub
elif [ -n "${ROBINE_FWUP_KEY_DIR:-}" ]; then
	FWUP_PRIVATE_KEY=$ROBINE_FWUP_KEY_DIR/fwup-key.priv
	FWUP_PUBLIC_KEY=$ROBINE_FWUP_KEY_DIR/fwup-key.pub
else
	if [ "${ROBINE_RELEASE_KEY_REQUIRED:-0}" = 1 ]; then
		echo "A release image needs ROBINE_FWUP_PRIVATE_KEY (or ROBINE_FWUP_KEY_DIR);" >&2
		echo "use DEV=1 for a development image signed with output/keys." >&2
		exit 1
	fi
	KEY_DIR=$BOARD_DIR/../../../output/keys
	if [ ! -f "$KEY_DIR/fwup-key.pub" ]; then
		echo "Generating a development firmware signing key in $KEY_DIR"
		mkdir -p "$KEY_DIR"
		(cd "$KEY_DIR" && "$HOST_DIR/bin/fwup" -g)
		chmod 0600 "$KEY_DIR/fwup-key.priv"
	fi
	FWUP_PRIVATE_KEY=$KEY_DIR/fwup-key.priv
	FWUP_PUBLIC_KEY=$KEY_DIR/fwup-key.pub
fi

for key in "$FWUP_PRIVATE_KEY" "$FWUP_PUBLIC_KEY"; do
	if [ ! -f "$key" ]; then
		echo "Missing firmware signing key: $key" >&2
		exit 1
	fi
done
