"""Validate a private staging tree, then publish it with a single Linux rename."""

import ctypes
import gzip
import json
import os
from pathlib import Path
import sys
import tarfile


def verify(stage: Path, root: Path, skip_kernel: bool) -> None:
    runtime = stage / "runtime"
    binary = (stage / "InkCast-Windows.exe").read_bytes()
    if not binary or binary != (root / "dist/inkcast-server-windows.exe").read_bytes():
        raise ValueError("Missing or stale Windows executable")
    for name in ("setup-elevated.ps1", "uninstall-elevated.ps1", "uninstall.ps1"):
        content = (runtime / name).read_bytes()
        if (
            not content.startswith(b"\xef\xbb\xbf")
            or not content[3:].strip()
            or content != (root / "deploy/windows" / name).read_bytes()
        ):
            raise ValueError(f"Missing BOM or mismatched PowerShell source: {name}")
    required = ["adb.exe", "AdbWinApi.dll", "AdbWinUsbApi.dll", "ADBKeyboard.apk"]
    if not skip_kernel:
        required.append("bzImage-wsl2-binderfs")
    for name in required:
        path = runtime / name
        if not path.is_file() or not path.stat().st_size:
            raise ValueError(f"Missing runtime asset: {name}")
    with gzip.open(runtime / "inkcast-wsl-rootfs.tar.gz", "rb") as stream:
        with tarfile.open(fileobj=stream, mode="r|") as archive:
            check_version(archive)
        # Read through the gzip footer even if the tar end marker came first.
        while stream.read(1024 * 1024):
            pass


def check_version(archive: tarfile.TarFile) -> None:
    found = False
    for member in archive:
        if member.name.removeprefix("./") != "opt/inkcast/runtime-version.json":
            continue
        if found or not member.isfile() or member.size > 4096:
            raise ValueError("Unexpected runtime-version.json entry")
        with archive.extractfile(member) as metadata:
            version = json.load(metadata)["config_version"]
            if type(version) is not int or version != 2:
                raise ValueError("Expected rootfs config_version 2")
        found = True
    if not found:
        raise ValueError("Missing rootfs runtime-version.json")


def publish(stage: Path, final: Path) -> None:
    if final.is_symlink() or stage.is_symlink() or stage.parent != final.parent:
        raise ValueError("Expected two sibling directories")
    if not final.exists():
        stage.rename(final)
        return
    if not final.is_dir():
        raise ValueError("Bundle destination is not a directory")
    # RENAME_EXCHANGE handles non-empty directories. Fail closed on unsupported
    # filesystems rather than removing the previous bundle as a fallback.
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.renameat2(-100, os.fsencode(stage), -100, os.fsencode(final), 2) != 0:
        err = ctypes.get_errno()
        raise OSError(err, os.strerror(err))


if __name__ == "__main__":
    source, destination = map(Path, sys.argv[1:3])
    if destination.name != "InkCast-Windows-Offline" or not source.name.startswith(
        ".InkCast-Windows-Offline.staging."
    ):
        raise ValueError("Unexpected staging or publication path")
    verify(source, Path(__file__).resolve().parents[1], sys.argv[3] == "1")
    publish(source, destination)
