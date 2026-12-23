"""Synthetic index test. Do not copy a real checkout or print any test secrets."""
from pathlib import Path
import subprocess
import sys
import tempfile

script = Path(__file__).with_name("check-privacy.py").resolve()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)

    def git(*args):
        subprocess.run(["git", *args], cwd=root, check=True, stdout=subprocess.DEVNULL)

    def check(*args):
        return subprocess.run([sys.executable, "-B", str(script), *args], cwd=root,
                              capture_output=True, text=True)

    git("init", "-q")
    (root / "ok.txt").write_text("Use the API_KEY environment variable")
    git("add", "ok.txt")
    # Untracked content must not be read. After staging, working tree edits cannot hide it.
    secret = "sk-" + "synthetic123" * 4
    files = {"token.txt": secret, ".env.local": "test", "data/config.txt": "test",
             "profile.txt": "C:/Users" + "/tester567/project", "disk.qcow2": "test",
             "cert.txt": "-----BEGIN " + "PRIVATE KEY-----",
             "auth.txt": 'token="' + 'T'*32 + '"',
             "url.txt": 'https://user:' + 'P'*24 + '@example.test/',
             "config.txt": 'api_key="' + "Z" * 42 + '"'}
    for name, content in files.items():
        path = root / name
        path.parent.mkdir(exist_ok=True)
        path.write_text(content)
    assert check().returncode == 0
    git("add", "-f", ".")
    (root / "token.txt").write_text("edited")
    result = check()
    assert result.returncode != 0 and secret not in result.stdout + result.stderr
    assert all(name in result.stdout for name in files)
    git("-c", "user.name=fixture", "-c", "user.email=test@example.invalid", "commit", "--no-gpg-sign", "-qm", "fixture")
    git("rm", "-q", "--cached", "-rf", "--", *files)
    git("-c", "user.name=fixture", "-c", "user.email=test@example.invalid", "commit", "--no-gpg-sign", "-qm", "remove")
    assert check().returncode == 0
    result = check("--history")
    assert result.returncode != 0 and "token.txt" in result.stdout and secret not in result.stdout + result.stderr
    print("Private paths, secrets, redacted output and staging isolation OK")
