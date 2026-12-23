"""Offline release hygiene. Scan the Git index only and never print matching content."""
import re
import subprocess
from pathlib import PurePosixPath

PRIVATE_DIRS = set("cache data debug developer dist images instances logs runtime .idea .vscode".split())
PRIVATE_FILES = set("local.properties credentials.json agent.json webui.json remotes.json proxy.json current.jsonl id_rsa id_ed25519".split())
EXTENSIONS = set(".apk .p12 .pfx .jks .keystore .pem .key .der .exe .pdb .log .jsonl .qcow2 .vdi .vmdk .img .avd .dmp".split())
RULES = {
    "private key": rb"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----",
    "credential": rb"\b(?:github_pat_[\w]{50,}|gh[pousr]_[a-zA-Z0-9]{30,}|sk-[a-zA-Z0-9_-]{24,}|AKIA[A-Z0-9]{16})",
    "literal secret": rb'''(?i)["']?(?:api[_-]?key|(?:access[_-]?|refresh[_-]?)?token|client_secret|password)["']?\s*[:=]\s*["'][\w+/=.-]{20,}["']''',
    "embedded credentials": rb"(?i)\bhttps?://[^\s/@:]+:[^\s/@]{8,}@",
    "local profile": rb"(?i)(?:[a-z]:[\\/]+users[\\/]+|(?<![\w/])/(?:home|Users)/)(?!(?:test|user|example|runner|public|qgenie)[\\/]+)[\w-]+[\\/]+",
}


def issues(name, body):
    path = PurePosixPath(name.lower())
    if (path.parts[0] in PRIVATE_DIRS or path.suffix in EXTENSIONS or path.name in PRIVATE_FILES
            or path.name == ".env" or (path.name.startswith(".env.") and path.name != ".env.example")):
        yield "private or generated path"
    if b"\0" not in body[:8192]:
        # Existing proxy/MCP redaction fixtures. Only the exact synthetic URL is exempt.
        fixtures = {"src-tauri/src/http.rs": b"http:" b"//alice:S3cr3tPass@{}",
                    "src-tauri/src/mcp.rs": b"https:" b"//admin:SecretPass@db.internal:8443/api?key=QuerySecret"}
        if name in fixtures:
            body = body.replace(fixtures[name], b"")
        for reason, pattern in RULES.items():
            if re.search(pattern, body):
                yield reason


def main():
    index = subprocess.check_output(["git", "ls-files", "--stage", "-z"]).split(b"\0")
    failures = 0
    # Batch blobs via Git. Do not follow links or read ignored working-tree files.
    with subprocess.Popen(["git", "cat-file", "--batch"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as git:
        for entry in filter(None, index):
            header, raw = entry.split(b"\t", 1)
            mode, oid, stage = header.split()
            name = raw.decode("utf8")
            if mode not in (b"100644", b"100755") or stage != b"0":
                raise SystemExit("Unsupported file or unresolved merge: " + ascii(name))
            git.stdin.write(oid + b"\n")
            git.stdin.flush()
            _, kind, size = git.stdout.readline().split()
            if kind != b"blob" or int(size) > 32 << 20:
                raise SystemExit("Unexpected release input: " + ascii(name))
            data = git.stdout.read(int(size))
            if len(data) != int(size) or git.stdout.read(1) != b"\n":
                raise SystemExit("Incomplete Git response")
            for reason in issues(name, data):
                print(reason, ascii(name))
                failures += 1
        git.stdin.close()
    if git.returncode or failures:
        raise SystemExit("Privacy review required")
    print("Tracked-file privacy checks passed")


if __name__ == "__main__":
    main()
