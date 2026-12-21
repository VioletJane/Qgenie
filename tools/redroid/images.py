"""Pinned ReDroid image catalog, digest verification, pull fallback, and safe removal."""

import codecs, json, re, subprocess, threading, time

DOCKER = "/usr/bin/docker"
ENV = {"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "HOME": "/root", "LC_ALL": "C.UTF-8"}
ANDROID12_DIGEST = "sha256:e6f799d56b9a9a2bbc6224b5b7a6dc744c9b4d878ac856f27f0c4ec793ef55d3"
SOURCES = (
    ("腾讯镜像源", f"mirror.ccs.tencentyun.com/redroid/redroid@{ANDROID12_DIGEST}"),
    ("官方镜像源", f"redroid/redroid@{ANDROID12_DIGEST}"),
)
CMD_TIMEOUT, RM_TIMEOUT = 25, 60
SOURCE_PULL_TIMEOUT, TOTAL_PULL_TIMEOUT = 260, 540
PROGRESS_INTERVAL, MAX_PROGRESS_EVENTS = 0.5, 200

_SHA256_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
_ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
_BAR_RE = re.compile(r"\[[=>\s.\-]+\]\s*")
def _check_key(key):
    if key != "android12":
        raise ValueError("不支持的镜像版本")

def _run(args, timeout=CMD_TIMEOUT):
    try:
        return subprocess.run(
            [DOCKER, *args], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env=ENV, text=True, encoding="utf-8", errors="replace", shell=False, timeout=timeout, check=False,
        )
    except FileNotFoundError as exc:
        raise RuntimeError("未找到 Docker 客户端") from exc
    except subprocess.TimeoutExpired as exc:
        raise RuntimeError("Docker 命令执行超时") from exc
    except OSError as exc:
        raise RuntimeError("无法执行 Docker 命令") from exc

def _not_found(text):
    return any(s in (text or "").lower() for s in ("no such image", "no such object", "reference does not exist"))
def _daemon_down(text):
    return any(s in (text or "").lower() for s in ("cannot connect to the docker daemon", "is the docker daemon running", "error during connect", "permission denied while trying to connect"))

def _inspect_ref(ref, timeout=CMD_TIMEOUT):
    res = _run(["image", "inspect", ref], timeout=timeout)
    if res.returncode != 0:
        if _not_found(res.stderr):
            return None
        raise RuntimeError("Docker 服务不可用" if _daemon_down(res.stderr) else "查询本地镜像失败")
    try:
        items = json.loads(res.stdout)
    except ValueError as exc:
        raise RuntimeError("解析镜像元数据失败") from exc
    info = items[0] if isinstance(items, list) and items and isinstance(items[0], dict) else None
    if info is None:
        raise RuntimeError("本地镜像元数据无效")
    image_id, digests, size = info.get("Id"), info.get("RepoDigests") or [], info.get("Size", 0)
    target = ref.removeprefix("docker.io/")
    valid_digest = isinstance(digests, list) and any(
        isinstance(d, str) and d.removeprefix("docker.io/") == target and d.endswith("@" + ANDROID12_DIGEST) for d in digests
    )
    if not (isinstance(image_id, str) and _SHA256_RE.match(image_id) and valid_digest and type(size) is int and size >= 0):
        raise RuntimeError("本地镜像摘要校验失败")
    return {"ref": ref, "id": image_id, "size": size}

def catalog():
    info = next((x for _, r in SOURCES if (x := _inspect_ref(r)) is not None), None)
    return [{"id": "android12", "label": "Android 12", "installed": info is not None, "size": info["size"] if info else 0}]

def reference(key):
    _check_key(key)
    info = next((x for _, r in SOURCES if (x := _inspect_ref(r)) is not None), None)
    if info is None:
        raise RuntimeError("镜像未安装，请先拉取")
    return info["ref"]

def _clean_line(raw, ref):
    text = _ANSI_RE.sub("", raw).strip()
    if not text or text == ref:
        return None
    text = text[len(ref) + 1 :].strip() if text.startswith(ref + ":") else text.replace(ref, "redroid/redroid")
    if text.lower().startswith(("error", "time=")):
        return None
    text = re.sub(r"\s+", " ", _BAR_RE.sub("", text)).strip()
    return (text[:77] + "..." if len(text) > 80 else text) if text else None

def _pull_source(label, ref, emit, deadline):
    left = deadline - time.monotonic()
    if left <= 0:
        return "timeout", "镜像拉取超时"
    emit(f"正在从{label}拉取镜像...", force=True)
    try:
        proc = subprocess.Popen(
            [DOCKER, "pull", ref], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, env=ENV, text=False, shell=False,
        )
    except FileNotFoundError as exc:
        raise RuntimeError("未找到 Docker 客户端") from exc
    except OSError as exc:
        raise RuntimeError("无法执行 Docker 命令") from exc

    timed_out = threading.Event()
    def _stop(timed=False):
        if timed:
            timed_out.set()
        try:
            proc.kill() if proc.poll() is None else None
            proc.wait(timeout=2)
        except Exception:
            pass
    timer = threading.Timer(min(SOURCE_PULL_TIMEOUT, left), _stop, args=(True,))
    timer.daemon = True
    timer.start()
    dec, buf, tail = codecs.getincrementaldecoder("utf-8")(errors="replace"), "", []
    try:
        read_fn = getattr(proc.stdout, "read1", proc.stdout.read)
        while True:
            chunk = read_fn(1024)
            buf += dec.decode(chunk or b"", final=not chunk)
            parts = re.split(r"[\r\n]+", buf)
            buf = "" if not chunk else parts.pop()
            for p in parts:
                if p.strip():
                    tail = (tail + [p.strip()])[-8:]
                    emit(p, ref)
            if not chunk:
                break
        rc = proc.wait(timeout=max(0.05, min(5.0, deadline - time.monotonic())))
    except subprocess.TimeoutExpired:
        timed_out.set()
        rc = -1
    finally:
        timer.cancel()
        _stop()
        proc.stdout and proc.stdout.close()

    if timed_out.is_set():
        return "timeout", "镜像拉取超时"
    if rc != 0:
        if _daemon_down("\n".join(tail)):
            raise RuntimeError("Docker 服务不可用")
        return "error", "镜像拉取失败"
    try:
        if _inspect_ref(ref, timeout=max(0.05, min(CMD_TIMEOUT, deadline - time.monotonic()))) is None:
            return "digest", "本地镜像摘要校验失败"
    except RuntimeError as exc:
        if "服务不可用" in str(exc):
            raise
        return "digest", "本地镜像摘要校验失败"
    emit("镜像校验完成", force=True)
    return "ok", {}

def pull(key, progress=None):
    _check_key(key)
    if progress is not None and not callable(progress):
        raise ValueError("进度回调无效")
    st = {"n": 0, "last": None, "ts": {}}

    def emit(raw, ref="", force=False):
        if progress is None or st["n"] >= (MAX_PROGRESS_EVENTS if force else MAX_PROGRESS_EVENTS - 2):
            return
        msg = raw if force else _clean_line(raw, ref)
        if not msg or msg == st["last"]:
            return
        if not force:
            now, head = time.monotonic(), " ".join(msg.split(" ", 2)[:2])
            if now - st["ts"].get(head, -PROGRESS_INTERVAL) < PROGRESS_INTERVAL:
                return
            st["ts"][head] = now
        st["n"] += 1
        st["last"] = msg
        progress(msg)

    deadline, last_err = time.monotonic() + TOTAL_PULL_TIMEOUT, "镜像拉取失败"
    for idx, (label, ref) in enumerate(SOURCES):
        status, payload = _pull_source(label, ref, emit, deadline)
        if status == "ok":
            return payload
        last_err = payload
        if idx + 1 < len(SOURCES) and deadline > time.monotonic():
            emit(f"{label}{'超时' if status == 'timeout' else '不可用'}，回退{SOURCES[idx + 1][0]}...", force=True)
    raise RuntimeError(last_err)

def remove(key):
    _check_key(key)
    found = [x for _, r in SOURCES if (x := _inspect_ref(r)) is not None]
    if not found:
        raise RuntimeError("镜像未安装")
    for image_id in dict.fromkeys(x["id"] for x in found):
        used = _run(["container", "ls", "-a", "--filter", f"ancestor={image_id}", "--format", "{{.ID}}"])
        if used.returncode != 0:
            raise RuntimeError("Docker 服务不可用" if _daemon_down(used.stderr) else "无法检查镜像占用状态")
        if used.stdout.strip():
            raise RuntimeError("镜像正在被实例使用，无法删除")
    for idx, item in enumerate(found):
        rm = _run(["image", "rm", item["ref"]], timeout=RM_TIMEOUT)
        if rm.returncode != 0 and not (idx > 0 and _not_found(rm.stderr)):
            low = (rm.stderr or "").lower()
            if any(w in low for w in ("conflict", "is using", "in use")):
                raise RuntimeError("镜像正在被实例使用，无法删除")
            raise RuntimeError("Docker 服务不可用" if _daemon_down(rm.stderr) else "删除镜像失败")
    return {}
