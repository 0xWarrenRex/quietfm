#!/bin/sh
set -eu

if [ -x /etc/init.d/quietfm ]; then
    /etc/init.d/quietfm stop 2>/dev/null || true
    /etc/init.d/quietfm disable 2>/dev/null || true
    rm -f /etc/init.d/quietfm
fi

rm -f /etc/hotplug.d/block/96-quietfm-sync
rm -f /usr/local/bin/quietfm

echo "QuietFM uninstalled. Manifest cache kept at /root/quietfm/manifest.tsv (remove manually if desired)."
