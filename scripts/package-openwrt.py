#!/usr/bin/env python3
"""Package a compiled quietfm binary into an OpenWrt .ipk and a portable .tar.gz."""

import argparse
import gzip
import hashlib
import io
import os
import tarfile
from pathlib import Path


def read_lf(path: Path) -> bytes:
    return path.read_bytes().replace(b"\r\n", b"\n")


def add_bytes(tf: tarfile.TarFile, arcname: str, data: bytes, mode: int) -> None:
    info = tarfile.TarInfo(name=arcname)
    info.size = len(data)
    info.mode = mode
    info.uid = 0
    info.gid = 0
    info.uname = "root"
    info.gname = "root"
    info.mtime = 0
    tf.addfile(info, io.BytesIO(data))


def make_targz_bytes(entries: list[tuple[str, bytes, int]]) -> bytes:
    buf = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=buf, mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w", format=tarfile.GNU_FORMAT) as tf:
            for arcname, data, mode in entries:
                add_bytes(tf, arcname, data, mode)
    return buf.getvalue()


def build_ipk(
    repo_root: Path,
    binary_bytes: bytes,
    version: str,
    opkg_arch: str,
    out_path: Path,
) -> None:
    init_script = read_lf(repo_root / "openwrt" / "init.d" / "quietfm")
    hotplug_script = read_lf(repo_root / "openwrt" / "hotplug.d" / "96-quietfm-sync")
    ctl_script = read_lf(repo_root / "openwrt" / "luci" / "quietfm-ctl")
    luci_menu = read_lf(repo_root / "openwrt" / "luci" / "menu.d" / "luci-app-quietfm.json")
    luci_acl = read_lf(repo_root / "openwrt" / "luci" / "acl.d" / "luci-app-quietfm.json")
    luci_view = read_lf(repo_root / "openwrt" / "luci" / "view" / "quietfm" / "status.js")

    installed_size = (
        len(binary_bytes)
        + len(init_script)
        + len(hotplug_script)
        + len(ctl_script)
        + len(luci_menu)
        + len(luci_acl)
        + len(luci_view)
    )
    control_txt = (
        f"Package: quietfm\n"
        f"Version: {version}-1\n"
        f"Architecture: {opkg_arch}\n"
        f"Maintainer: 0xWarrenRex <0xWarrenRex@users.noreply.github.com>\n"
        f"Section: utils\n"
        f"Priority: optional\n"
        f"Installed-Size: {installed_size}\n"
        f"Description: Lightweight quiet multi-disk web file manager with Merkle hash manifest and LuCI status view.\n"
    ).encode("utf-8")

    postinst = (
        "#!/bin/sh\n"
        "[ -n \"${IPKG_INSTROOT}\" ] && exit 0\n"
        "mkdir -p /root/quietfm\n"
        "rm -f /tmp/luci-indexcache* /tmp/luci-modulecache/* 2>/dev/null || true\n"
        "/etc/init.d/rpcd reload 2>/dev/null || /etc/init.d/rpcd restart 2>/dev/null || true\n"
        "/etc/init.d/quietfm enable 2>/dev/null || true\n"
        "/etc/init.d/quietfm restart 2>/dev/null || /etc/init.d/quietfm start 2>/dev/null || true\n"
        "exit 0\n"
    ).encode("utf-8")

    prerm = (
        "#!/bin/sh\n"
        "[ -n \"${IPKG_INSTROOT}\" ] && exit 0\n"
        "/etc/init.d/quietfm stop 2>/dev/null || true\n"
        "/etc/init.d/quietfm disable 2>/dev/null || true\n"
        "rm -f /tmp/luci-indexcache* /tmp/luci-modulecache/* 2>/dev/null || true\n"
        "exit 0\n"
    ).encode("utf-8")

    control_tar = make_targz_bytes(
        [
            ("./control", control_txt, 0o644),
            ("./postinst", postinst, 0o755),
            ("./prerm", prerm, 0o755),
        ]
    )

    data_tar = make_targz_bytes(
        [
            ("./usr/local/bin/quietfm", binary_bytes, 0o755),
            ("./usr/bin/quietfm-ctl", ctl_script, 0o755),
            ("./etc/init.d/quietfm", init_script, 0o755),
            ("./etc/hotplug.d/block/96-quietfm-sync", hotplug_script, 0o755),
            ("./usr/share/luci/menu.d/luci-app-quietfm.json", luci_menu, 0o644),
            ("./usr/share/rpcd/acl.d/luci-app-quietfm.json", luci_acl, 0o644),
            ("./www/luci-static/resources/view/quietfm/status.js", luci_view, 0o644),
        ]
    )

    ipk_bytes = make_targz_bytes(
        [
            ("./debian-binary", b"2.0\n", 0o644),
            ("./control.tar.gz", control_tar, 0o644),
            ("./data.tar.gz", data_tar, 0o644),
        ]
    )
    out_path.write_bytes(ipk_bytes)


def build_tarball(
    repo_root: Path,
    binary_bytes: bytes,
    version: str,
    arch_label: str,
    out_path: Path,
) -> None:
    prefix = f"quietfm-v{version}-linux-{arch_label}-musl"
    entries = [
        (f"{prefix}/quietfm", binary_bytes, 0o755),
        (f"{prefix}/install.sh", read_lf(repo_root / "openwrt" / "install.sh"), 0o755),
        (f"{prefix}/uninstall.sh", read_lf(repo_root / "openwrt" / "uninstall.sh"), 0o755),
        (f"{prefix}/init.d/quietfm", read_lf(repo_root / "openwrt" / "init.d" / "quietfm"), 0o755),
        (
            f"{prefix}/hotplug.d/96-quietfm-sync",
            read_lf(repo_root / "openwrt" / "hotplug.d" / "96-quietfm-sync"),
            0o755,
        ),
        (f"{prefix}/LICENSE", read_lf(repo_root / "LICENSE"), 0o644),
        (f"{prefix}/README.md", read_lf(repo_root / "README.md"), 0o644),
    ]
    out_path.write_bytes(make_targz_bytes(entries))


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def main() -> None:
    ap = argparse.ArgumentParser(description="Package quietfm for OpenWrt (.ipk) and Linux (.tar.gz)")
    ap.add_argument("--binary", required=True, help="Path to compiled quietfm binary")
    ap.add_argument("--version", required=True, help="Semver version without leading v (e.g. 0.1.0)")
    ap.add_argument("--arch", required=True, help="Arch label for tarball (e.g. x86_64, aarch64)")
    ap.add_argument("--opkg-arch", required=True, help="OpenWrt opkg Architecture (e.g. x86_64, aarch64_generic)")
    ap.add_argument("--out-dir", default="dist", help="Output directory")
    args = ap.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    binary_bytes = Path(args.binary).read_bytes()

    ipk_path = out_dir / f"quietfm_{args.version}-1_{args.opkg_arch}.ipk"
    tar_path = out_dir / f"quietfm-v{args.version}-linux-{args.arch}-musl.tar.gz"

    build_ipk(repo_root, binary_bytes, args.version, args.opkg_arch, ipk_path)
    build_tarball(repo_root, binary_bytes, args.version, args.arch, tar_path)

    print(f"Built {ipk_path.name} ({ipk_path.stat().st_size} bytes)")
    print(f"Built {tar_path.name} ({tar_path.stat().st_size} bytes)")

    checksums = []
    for p in sorted(out_dir.iterdir()):
        if p.is_file() and (p.name.endswith(".ipk") or p.name.endswith(".tar.gz")):
            checksums.append(f"{sha256_file(p)}  {p.name}")
    if checksums:
        (out_dir / "SHA256SUMS.txt").write_bytes(("\n".join(checksums) + "\n").encode("utf-8"))


if __name__ == "__main__":
    main()
