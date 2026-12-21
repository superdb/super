#!/usr/bin/env python3
"""Makes the release archives and their checksums, as Go's goreleaser did.

    package.py VERSION BINDIR OUTDIR

BINDIR holds a directory per platform, named OS-ARCH as Go names them
(linux-amd64, darwin-arm64, windows-amd64, ...), with the super binary
(super.exe on Windows) built for it.  For each, OUTDIR gets

    super-VERSION.OS-ARCH.tar.gz   (super.zip on Windows)

holding, at its top level, super (or super.exe), LICENSE.md and
acknowledgments.txt, and OUTDIR/super-checksums.txt gets the SHA-256 of
each archive in sha256sum's format, sorted by name.  These are the names
and layout of Go's releases, which Homebrew's super cask and install
scripts download.  LICENSE.md and acknowledgments.txt are read from the
current directory (release/acknowledgments.py makes the latter).
"""

import gzip
import hashlib
import io
import os
import sys
import tarfile
import time
import zipfile

PLATFORMS = {
    "linux-amd64",
    "linux-arm64",
    "darwin-amd64",
    "darwin-arm64",
    "windows-amd64",
    "windows-arm64",
}


def main():
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    version, bindir, outdir = sys.argv[1:]
    os.makedirs(outdir, exist_ok=True)
    docs = [(name, read(name)) for name in ("LICENSE.md", "acknowledgments.txt")]
    platforms = sorted(os.listdir(bindir))
    unknown = set(platforms) - PLATFORMS
    if unknown:
        sys.exit(f"unknown platforms in {bindir}: {sorted(unknown)}")
    if not platforms:
        sys.exit(f"no platforms in {bindir}")
    now = int(time.time())
    archives = []
    for plat in platforms:
        goos = plat.split("-")[0]
        exe = "super.exe" if goos == "windows" else "super"
        binary = read(os.path.join(bindir, plat, exe))
        files = docs + [(exe, binary)]
        base = f"super-{version}.{plat}"
        if goos == "windows":
            name = base + ".zip"
            write_zip(os.path.join(outdir, name), files, now)
        else:
            name = base + ".tar.gz"
            write_tgz(os.path.join(outdir, name), files, now)
        archives.append(name)
        print(f"{name}: {', '.join(f for f, _ in files)}")
    with open(os.path.join(outdir, "super-checksums.txt"), "w") as f:
        for name in sorted(archives):
            f.write(f"{sha256(os.path.join(outdir, name))}  {name}\n")


def read(path):
    with open(path, "rb") as f:
        return f.read()


def mode(name):
    return 0o755 if name.startswith("super") else 0o644


def write_tgz(path, files, mtime):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.PAX_FORMAT) as tar:
        for name, data in files:
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = mode(name)
            info.mtime = mtime
            tar.addfile(info, io.BytesIO(data))
    with open(path, "wb") as f:
        f.write(gzip.compress(buf.getvalue(), mtime=mtime))


def write_zip(path, files, mtime):
    date = time.gmtime(mtime)[:6]
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        for name, data in files:
            info = zipfile.ZipInfo(name, date_time=date)
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = (0o100000 | mode(name)) << 16
            z.writestr(info, data)


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


if __name__ == "__main__":
    main()
