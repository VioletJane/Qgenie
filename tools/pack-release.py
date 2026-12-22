"""Assemble only explicit distribution files. Run from the checkout root."""
from pathlib import Path
import hashlib, json, tarfile, zipfile

out = Path("dist")
helper = json.loads(Path("src-tauri/src/helper-release.json").read_text())
apk = out / "helper.apk"
if hashlib.sha256(apk.read_bytes()).hexdigest() != helper["sha256"].lower():
    raise SystemExit("Helper APK hash mismatch")
common = {"runtime/helper.apk": apk, "docs/软件更新.md": Path("docs/软件更新.md")}
with zipfile.ZipFile(out / "Qgenie-windows-x64.zip", "w", zipfile.ZIP_DEFLATED) as z:
    z.write(out / "Qgenie.exe", "Qgenie.exe")
    for name, path in common.items():
        z.write(path, name)

files = {**common, "qgenie-server": out / "qgenie-server", "docs/Linux服务.md": Path("docs/Linux服务.md")}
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
