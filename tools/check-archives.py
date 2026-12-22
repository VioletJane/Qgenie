"""Read-only verification of release archives in dist/. Run from the checkout root."""
from pathlib import Path
import hashlib, stat, sys, tarfile, zipfile

COMMON = ("runtime/helper.apk", "LICENSE", "THIRD_PARTY_NOTICES.md", "licenses/Apache-2.0.txt", "docs/软件更新.md")
WIN_FILES = {*COMMON, "Qgenie.exe", "licenses/Rust.txt", "runtime/node/node.exe", "runtime/node/LICENSE"}
LINUX_EXEC = {"qgenie-server", "qgenie-redroid"}
LINUX_FILES = {
    *COMMON, *LINUX_EXEC, "licenses/Rust.txt", "docs/Linux服务.md",
    "qgenie-server.service", "qgenie-update.socket", "qgenie-update@.service", "qgenie-update.conf",
    "redroid/manager.py", "redroid/images.py", "redroid/engine.py",
    "redroid/qgenie-manager.socket", "redroid/qgenie-manager@.service",
}


def _digest(stream) -> tuple[int, str]:
    h, size = hashlib.sha256(), 0
    while chunk := stream.read(1 << 20):
        size += len(chunk)
        h.update(chunk)
    return size, h.hexdigest()


def _source_digest(path: Path) -> tuple[int, str]:
    if path.is_symlink() or not path.is_file() or not path.stat().st_size:
        raise ValueError(f"Invalid release file: {path}")
    with path.open("rb") as f:
        return _digest(f)


def check_archives(dist: Path | str = Path("dist")) -> None:
    out = Path(dist)
    win_zip, linux_tgz = out / "Qgenie-windows-x64.zip", out / "Qgenie-linux-x64.tar.gz"
    for archive in (win_zip, linux_tgz):
        if archive.is_symlink() or not archive.is_file() or not archive.stat().st_size:
            raise ValueError(f"Invalid archive: {archive}")
    exe_dig = _source_digest(out / "Qgenie.exe")
    srv_dig = _source_digest(out / "qgenie-server")
    apk_dig = _source_digest(out / "helper.apk")
    with zipfile.ZipFile(win_zip, "r") as z:
        infos = z.infolist()
        names = [i.filename for i in infos]
        if len(names) != len(set(names)) or set(names) != WIN_FILES:
            raise ValueError(f"Windows archive members invalid: {sorted(set(names) ^ WIN_FILES)}")
        for info in infos:
            fmt = stat.S_IFMT(info.external_attr >> 16)
            if info.is_dir() or (info.external_attr & 0x10) or fmt not in (0, stat.S_IFREG):
                raise ValueError(f"Non-regular ZIP entry: {info.filename}")
            with z.open(info, "r") as f:
                dig = _digest(f)
            if dig[0] <= 0 or dig[0] != info.file_size:
                raise ValueError(f"Empty or corrupt ZIP entry: {info.filename}")
            if (info.filename == "Qgenie.exe" and dig != exe_dig) or (info.filename == "runtime/helper.apk" and dig != apk_dig):
                raise ValueError(f"ZIP content mismatch: {info.filename}")
    with tarfile.open(linux_tgz, "r:gz") as t:
        members = t.getmembers()
        names = [m.name for m in members]
        if len(names) != len(set(names)) or set(names) != LINUX_FILES:
            raise ValueError(f"Linux archive members invalid: {sorted(set(names) ^ LINUX_FILES)}")
        for m in members:
            if not m.isreg() or stat.S_IMODE(m.mode) != (0o755 if m.name in LINUX_EXEC else 0o644):
                raise ValueError(f"Invalid tar entry type or mode: {m.name}")
            with t.extractfile(m) as f:
                dig = _digest(f)
            if dig[0] <= 0 or dig[0] != m.size:
                raise ValueError(f"Empty or corrupt tar entry: {m.name}")
            if (m.name == "qgenie-server" and dig != srv_dig) or (m.name == "runtime/helper.apk" and dig != apk_dig):
                raise ValueError(f"Tar content mismatch: {m.name}")


if __name__ == "__main__":
    try:
        if len(sys.argv) > 2:
            raise ValueError("Usage: python -B tools/check-archives.py [dist_dir]")
        check_archives(sys.argv[1] if len(sys.argv) == 2 else Path("dist"))
    except Exception as exc:
        raise SystemExit(str(exc)) from None
