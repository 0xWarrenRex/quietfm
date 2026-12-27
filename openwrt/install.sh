#!/bin/sh
set -eu

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"

if [ ! -f "$SCRIPT_DIR/quietfm" ]; then
    echo "Error: quietfm binary not found beside install.sh" >&2
    exit 1
fi

if [ -x /etc/init.d/quietfm ]; then
    /etc/init.d/quietfm stop 2>/dev/null || true
fi

mkdir -p /usr/local/bin /root/quietfm /etc/hotplug.d/block
cp "$SCRIPT_DIR/quietfm" /usr/local/bin/quietfm
chmod 0755 /usr/local/bin/quietfm

if [ -f /etc/rc.common ]; then
    cp "$SCRIPT_DIR/init.d/quietfm" /etc/init.d/quietfm
    chmod 0755 /etc/init.d/quietfm
    cp "$SCRIPT_DIR/hotplug.d/96-quietfm-sync" /etc/hotplug.d/block/96-quietfm-sync
    chmod 0755 /etc/hotplug.d/block/96-quietfm-sync
    /etc/init.d/quietfm enable
    /etc/init.d/quietfm start
    echo "QuietFM installed and started on port 8090 (root: /mnt)."
else
    echo "QuietFM binary installed to /usr/local/bin/quietfm."
    echo "Run manually: /usr/local/bin/quietfm --root /mnt --bind 0.0.0.0:8090 --manifest /root/quietfm/manifest.tsv --quiet"
fi
