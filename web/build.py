#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Produce standalone BusyBox and Alpine HTML files. Only the build step fetches pinned packages."""
import argparse
import base64
import hashlib
import html
import re
from pathlib import Path
import subprocess
import tarfile

ROOT = Path(__file__).resolve().parent
TARGET = ROOT.parent / "target" / "web"
ASSETS = {
    "busybox.apk": (
        "https://dl-cdn.alpinelinux.org/alpine/v3.22/main/aarch64/busybox-static-1.37.0-r24.apk",
        "109b73f1c6cddcc7b4f16daf95fa2c2b907c80fe19287978a30f84c5efdc336c",
    ),
    "xterm.tgz": (
        "https://registry.npmjs.org/@xterm/xterm/-/xterm-5.5.0.tgz",
        "bd954fa721872170188cc5d7e83e88db3c83c9a18a4e8d24c2783d26491f59d2",
    ),
    "fit.tgz": (
        "https://registry.npmjs.org/@xterm/addon-fit/-/addon-fit-0.10.0.tgz",
        "917ac44972453d5eed52edc1e50260c76398ce48cf2290c2e60671102bba0b33",
    ),
}


def package(cache, name, offline):
    url, digest = ASSETS[name]
    path = cache / name
    if not path.exists():
        if offline:
            raise SystemExit(f"Offline cache missing {path}")
        tmp = path.with_suffix(".partial")
        subprocess.run(["curl", "-fsSL", "--max-time", "90", "--retry", "2",
                        url, "-o", tmp], check=True)
        if hashlib.sha256(tmp.read_bytes()).hexdigest() != digest:
            raise SystemExit(f"Unexpected SHA-256 for {name}")
        tmp.replace(path)
    if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
        raise SystemExit(f"Invalid cache entry {path}")
    return path


def member(path, name):
    # APK v2 uses concatenated tar streams. Read only a named regular file.
    with tarfile.open(path, "r:gz", ignore_zeros=True) as archive:
        info = archive.getmember(name)
        if not info.isfile():
            raise SystemExit(f"Unexpected archive entry {name}")
        return archive.extractfile(info).read()


def b64(data):
    return base64.b64encode(data).decode("ascii")


def build():
    parser = argparse.ArgumentParser()
    parser.add_argument("--target-dir", type=Path, default=TARGET)
    parser.add_argument("--offline", action="store_true")
    args = parser.parse_args()
    target = args.target_dir.resolve()
    cache = target / "downloads"
    cache.mkdir(parents=True, exist_ok=True)
    # Keep one Alpine pin with the native AArch64 runtime.
    distro = (ROOT.parent / "crates/trames-distro/src/lib.rs").read_text()

    def pin(key):
        prefix = "" if key == "VERSION" else '#[cfg(not(feature = "guest-amd64"))]'
        pattern = re.escape(prefix) + rf'\s*pub const ALPINE_{key}: &str = "([^"]+)";'
        match = re.search(pattern, distro)
        if not match:
            raise SystemExit(f"Missing AArch64 Alpine pin ALPINE_{key}")
        return match[1]

    ASSETS["alpine.tar.gz"] = (pin("URL"), pin("SHA256"))
    apk, xterm, fit, alpine = (package(cache, name, args.offline) for name in ASSETS)
    command = ["cargo", "build", "--locked", "--release", "--target-dir", target,
               "--target", "wasm32-unknown-unknown", "-Zbuild-std=std,panic_abort"]
    if args.offline:
        command.append("--offline")
    subprocess.run(command, cwd=ROOT, check=True)
    wasm = target / "wasm32-unknown-unknown/release/trames_web.wasm"
    public = ROOT / "public"
    notices = "\n\n".join([
        "Trames Runtime (GPL-3.0-or-later) · https://github.com/project-trames/trames-runtime",
        "xterm.js 5.5.0\n" + member(xterm, "package/LICENSE").decode(),
        "@xterm/addon-fit 0.10.0\n" + member(fit, "package/LICENSE").decode(),
        (ROOT / "LICENSE.busybox").read_text(),
        (ROOT.parent / "LICENSE").read_text(),
    ])
    values = {
        "<!-- WASM -->": b64(wasm.read_bytes()),
        "/* XTERM_CSS */": member(xterm, "package/css/xterm.css").decode(),
        "/* APP_CSS */": (public / "style.css").read_text(),
        "/* WORKER */": (public / "home.js").read_text() + "\n" + (public / "worker.js").read_text(),
        "/* XTERM_JS */": member(xterm, "package/lib/xterm.js").decode().split("//# sourceMappingURL")[0],
        "/* FIT_JS */": member(fit, "package/lib/addon-fit.js").decode().split("//# sourceMappingURL")[0],
        "/* APP_JS */": (public / "app.js").read_text(),
    }
    page = (public / "index.html").read_text()
    for key, value in values.items():
        if page.count(key) != 1 or "</script" in value.lower():
            raise SystemExit(f"Invalid inline asset {key}")
        page = page.replace(key, value)
    for is_alpine in [False, True]:
        flavor = "alpine" if is_alpine else "busybox"
        image = alpine.read_bytes() if is_alpine else member(apk, "bin/busybox.static")
        name = f"Alpine {pin('VERSION')}" if is_alpine else "BusyBox ash"
        examples = (["cat /etc/os-release", "uname -m", "apk --version", "ldd /sbin/apk"]
                    if is_alpine else ["uname -m", "ls -la", "cat ~/hello.txt", "sort ~/colors.txt | uniq -c"])
        doc = page.replace("FLAVOR_ID", flavor).replace("SHELL_NAME", name)
        doc = doc.replace("GUEST_DESCRIPTION", "Alpine 根文件系统中的 musl 和 BusyBox"
                          if is_alpine else "静态 BusyBox")
        doc = doc.replace("<!-- ELF -->", b64(image)).replace(
            "<!-- EXAMPLES -->", "".join(f"<button>{html.escape(cmd)}</button>" for cmd in examples))
        if is_alpine:
            guest_notice = (
                "Alpine Linux aarch64 minirootfs\n" + pin("URL") +
                "\nPackage metadata: /lib/apk/db/installed\n"
                "https://gitlab.alpinelinux.org/alpine/aports"
            )
        else:
            guest_notice = (
                "BusyBox 1.37.0-r24 (Alpine aarch64, GPL-2.0-only)\n"
                "https://gitlab.alpinelinux.org/alpine/aports/-/tree/"
                "e5808491252be4fa64843c0390813fd8d33edb40/main/busybox"
            )
        info = guest_notice + "\n\n" + notices
        doc = doc.replace("<!-- LICENSES -->", html.escape(info))
        output = target / ("Alpine.html" if is_alpine else "Trames.html")
        output.write_text(doc)
        print(output)


if __name__ == "__main__":
    build()
