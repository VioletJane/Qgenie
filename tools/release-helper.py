"""Sign locally or verify an existing Helper release. Never consume Debug build metadata."""
import argparse, hashlib, json, os, re, subprocess
from pathlib import Path

p = argparse.ArgumentParser()
p.add_argument("--tag", action="store_true")
p.add_argument("--sign", type=Path, metavar="UNSIGNED_APK")
args = p.parse_args()
gradle = Path("helper/app/build.gradle.kts").read_text(encoding="utf8")
code = int(re.search(r'\bversionCode\s*=\s*(\d+)', gradle)[1])
name = re.search(r'\bversionName\s*=\s*"([\d.]+)"', gradle)[1]
if args.tag:
    print("helper-v" + name)
    raise SystemExit

pin = os.environ.get("QGENIE_HELPER_CERT_SHA256", "").lower()
if not re.fullmatch("[a-f0-9]{64}", pin):
    raise SystemExit("Set QGENIE_HELPER_CERT_SHA256 to the release certificate fingerprint")
tools = Path(os.environ["ANDROID_HOME"]) / "build-tools" / "34.0.0"
java = Path(os.environ["JAVA_HOME"]) / "bin" / ("java.exe" if os.name == "nt" else "java")
signer = [java, "-jar", tools / "lib/apksigner.jar"]
apk = Path("dist/helper.apk")
apk.parent.mkdir(exist_ok=True)
if args.sign:
    if apk.exists():
        raise SystemExit("dist/helper.apk already exists")
    subprocess.run(signer + ["sign", "--ks", os.environ["QGENIE_HELPER_STORE"],
        "--ks-key-alias", os.environ["QGENIE_HELPER_ALIAS"], "--ks-pass", "env:QGENIE_STORE_PASS",
        "--key-pass", "env:QGENIE_KEY_PASS", "--out", apk, args.sign], check=True)

def output(cmd):
    return subprocess.check_output(cmd, encoding="utf8", errors="replace")

cert = output(signer + ["verify", "--print-certs", apk])
if re.findall(r"(?m)^signer #\d+ certificate sha-256 digest: (\w+)", cert.lower()) != [pin] or "android debug" in cert.lower():
    raise SystemExit("Unexpected Helper signing certificate")
info = output([tools / ("aapt2.exe" if os.name == "nt" else "aapt2"), "dump", "badging", apk])
if "application-debuggable" in info or not info.startswith(
        f"package: name='com.qgenie.helper' versionCode='{code}' versionName='{name}'"):
    raise SystemExit("Helper must be a non-debuggable release with the declared package and version")
meta = dict(code=code, name=name, sha256=hashlib.sha256(apk.read_bytes()).hexdigest().upper())
Path("dist/helper-release.json").write_text(json.dumps(meta), encoding="utf8")
print("Verified Helper", name, code, meta["sha256"])
