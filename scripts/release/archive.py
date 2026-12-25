#!/usr/bin/env python3
"""Archive one target's release binaries, the same bytes on every run.

    SOURCE_DATE_EPOCH=$(git log -1 --format=%ct) \
        python3 scripts/release/archive.py muundo-<version>-<target> <target>

Run from the workspace root, after the build, with NOTICE and
THIRD-PARTY-LICENSES.md beside LICENSE. Writes <name>.tar.gz (a .zip for Windows) holding <name>/ with
the three binaries, LICENSE, NOTICE, THIRD-PARTY-LICENSES.md and README.md, and
<name>.tar.gz.sha256 beside it.

Nothing of the machine reaches the archive: entries in sorted order, every
mtime SOURCE_DATE_EPOCH, owner and group 0 with no names, fixed modes, no
name or time in the gzip header (as `gzip -n`), zip entries marked Unix.
"""

import gzip
import hashlib
import io
import os
import sys
import tarfile
import time
import zipfile
from pathlib import Path


def main() -> None:
    """Write the archive and its .sha256, printing every entry's digest."""
    name, target = sys.argv[1], sys.argv[2]
    epoch = int(os.environ["SOURCE_DATE_EPOCH"])
    windows = "windows" in target
    ext = ".exe" if windows else ""
    release = Path("target") / target / "release"
    files = [(f"{b}{ext}", release / f"{b}{ext}", 0o755) for b in ("muundo", "muundo-mcp", "muundo-server")]
    files += [(doc, Path(doc), 0o644) for doc in ("LICENSE", "NOTICE", "README.md", "THIRD-PARTY-LICENSES.md")]
    files.sort()
    entries = [(f"{name}/{arc}", path.read_bytes(), mode) for arc, path, mode in files]
    for arc, data, _ in entries:
        print(f"{hashlib.sha256(data).hexdigest()}  {arc}")

    out = write_zip(name, entries, epoch) if windows else write_tar(name, entries, epoch)
    digest = hashlib.sha256(Path(out).read_bytes()).hexdigest()
    Path(f"{out}.sha256").write_text(f"{digest}  {out}\n", encoding="utf-8", newline="\n")
    print(f"{digest}  {out}")


def write_zip(name: str, entries: list, epoch: int) -> str:
    """<name>.zip, its entries marked Unix so the modes survive."""
    out = f"{name}.zip"
    stamp = time.gmtime(max(epoch, 315532800))[:6]  # zip cannot say before 1980
    with zipfile.ZipFile(out, "w") as z:
        folder = zip_entry(f"{name}/", 0o40755, stamp)
        folder.external_attr |= 0x10
        z.writestr(folder, b"")
        for arc, data, mode in entries:
            zi = zip_entry(arc, 0o100000 | mode, stamp)
            zi.compress_type = zipfile.ZIP_DEFLATED
            z.writestr(zi, data, compresslevel=9)
    return out


def zip_entry(arc: str, mode: int, stamp: tuple) -> zipfile.ZipInfo:
    """One zip entry with a fixed time and a Unix mode."""
    zi = zipfile.ZipInfo(arc, stamp)
    zi.create_system = 3
    zi.external_attr = mode << 16
    return zi


def write_tar(name: str, entries: list, epoch: int) -> str:
    """<name>.tar.gz, with no name or time in the gzip header (as `gzip -n`)."""
    out = f"{name}.tar.gz"
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.GNU_FORMAT) as tar:
        folder = tar_entry(f"{name}/", 0o755, epoch)
        folder.type = tarfile.DIRTYPE
        tar.addfile(folder)
        for arc, data, mode in entries:
            ti = tar_entry(arc, mode, epoch)
            ti.size = len(data)
            tar.addfile(ti, io.BytesIO(data))
    with open(out, "wb") as f, gzip.GzipFile(filename="", mode="wb", fileobj=f, mtime=0, compresslevel=9) as gz:
        gz.write(buf.getvalue())
    return out


def tar_entry(arc: str, mode: int, epoch: int) -> tarfile.TarInfo:
    """One tar entry owned by 0:0 with no names, at SOURCE_DATE_EPOCH."""
    ti = tarfile.TarInfo(arc)
    ti.mode, ti.mtime, ti.uid, ti.gid, ti.uname, ti.gname = mode, epoch, 0, 0, "", ""
    return ti


if __name__ == "__main__":
    main()
