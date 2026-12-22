"""Collect license texts from the locked, platform-specific Cargo resolution."""
import json, subprocess, sys
from pathlib import Path

platform = sys.argv[1]
target, features = {
    "windows": ("x86_64-pc-windows-msvc", ["--features", "custom-protocol"]),
    "linux": ("x86_64-unknown-linux-gnu", ["--no-default-features", "--features", "server"]),
}[platform]
meta = json.loads(subprocess.check_output(["cargo", "metadata", "--locked", "--offline",
    "--manifest-path", "src-tauri/Cargo.toml", "--format-version", "1", "--filter-platform", target, *features]))
lines = ["Rust dependencies (including build dependencies). Sources and license texts:"]
texts = {}
for pkg in sorted(meta["packages"], key=lambda p: (p["name"],p["version"])):
    name, version = pkg["name"], pkg["version"]
    if name == "qgenie":
        continue
    folder = Path(pkg["manifest_path"]).parent
    files = [f for f in sorted(folder.iterdir()) if f.is_file() and
             f.name.lower().startswith(("license", "licence", "copying", "notice"))]
    if not files:
        if name.startswith("webview2-com"):
            files = [Path("licenses/webview2-com.txt")]
        elif name in ("selectors", "alloc-stdlib"):
            files = [Path("licenses", "MPL-2.0.txt" if name=="selectors" else "alloc-stdlib.txt")]
    refs = []
    for f in files:
        body = f.read_text(encoding="utf8").strip()
        if body:
            refs.append(str(texts.setdefault(body, len(texts)+1)))
    if not refs:
        raise SystemExit(f"Missing notice for {name} {version}")
    lines.append(f"{name} {version} | {pkg['license']} | https://crates.io/crates/{name}/{version} | {','.join(refs)}")
lines.extend(f"\n--- {i} ---\n{body}" for body,i in texts.items())
out = Path(sys.argv[2] if len(sys.argv)>2 else "dist")
out.mkdir(exist_ok=True)
(out / f"crates-{platform}.txt").write_bytes(("\n".join(lines)+"\n").encode())
