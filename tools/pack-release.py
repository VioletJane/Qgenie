"""Assemble only explicit distribution files. Run from the checkout root."""
from pathlib import Path
import hashlib, json, tarfile, zipfile, urllib.request

out = Path("dist")
helper = json.loads((out / "helper-release.json").read_text())
apk = out / "helper.apk"
if hashlib.sha256(apk.read_bytes()).hexdigest() != helper["sha256"].lower():
    raise SystemExit("Helper APK hash mismatch")
node = "node-v24.24.0-win-x64"
archive = out / (node + ".zip")
if not archive.exists():
    with urllib.request.urlopen("https://nodejs.org/dist/v24.24.0/" + archive.name, timeout=90) as response:
        data = response.read((64 << 20) + 1)
    archive.write_bytes(data)
if hashlib.sha256(archive.read_bytes()).hexdigest() != "97cde0e6f2bfc44422cdb37ea507ca06f257b8bd70852ee532d44684e46561fc":
    raise SystemExit("Node archive hash mismatch")
common = {"runtime/helper.apk": apk}
for name in ("LICENSE", "THIRD_PARTY_NOTICES.md", "licenses/Apache-2.0.txt", "docs/软件更新.md"):
    common[name] = Path(name)
for path in [*common.values(), archive, out/"Qgenie.exe", out/"qgenie-server",
             out/"crates-linux.txt", out/"crates-windows.txt"]:
    if path.is_symlink() or not path.is_file() or not path.stat().st_size:
        raise SystemExit("Invalid release input: " + str(path))
with zipfile.ZipFile(out / "Qgenie-windows-x64.zip", "w", zipfile.ZIP_DEFLATED) as z:
    z.write(out / "Qgenie.exe", "Qgenie.exe")
    z.write(out / "crates-windows.txt", "licenses/Rust.txt")
    with zipfile.ZipFile(archive) as package:
        for file in ("node.exe", "LICENSE"):
            z.writestr("runtime/node/" + file, package.read(node + "/" + file))
    for name, path in common.items():
        z.write(path, name)

files = {**common, "licenses/Rust.txt": out / "crates-linux.txt", "qgenie-server": out / "qgenie-server", "docs/Linux服务.md": Path("docs/Linux服务.md")}
for name in ("qgenie-server.service", "qgenie-redroid", "qgenie-update.socket",
             "qgenie-update@.service", "qgenie-update.conf"):
    files[name] = Path("tools", name)
for name in ("manager.py", "images.py", "engine.py", "qgenie-manager.socket", "qgenie-manager@.service"):
    files["redroid/" + name] = Path("tools/redroid", name)
with tarfile.open(out / "Qgenie-linux-x64.tar.gz", "w:gz") as t:
    for name, path in files.items():
        info = t.gettarinfo(str(path), arcname=name)
        if not info.isreg():
            raise SystemExit("Unexpected file type: " + name)
        info.mode = 0o755 if name in ("qgenie-server", "qgenie-redroid") else 0o644
        info.uid = info.gid = 0
        info.uname = info.gname = ""
        with path.open("rb") as f:
            t.addfile(info, f)
