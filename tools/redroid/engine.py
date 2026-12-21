"""Qgenie Linux ReDroid 容器实例管理引擎（纯标准库，固定 Docker 路径与摘要，无 shell 调用）。"""
from __future__ import annotations
import json
import math
import os
import re
import subprocess
import tempfile

DOCKER_BIN = "/usr/bin/docker"
ETC_DIR = "/etc/qgenie"
BASE_PORT = 15554
SWAP_EXTRA_MIB = 1024
ANDROID12_DIGEST = "sha256:e6f799d56b9a9a2bbc6224b5b7a6dc744c9b4d878ac856f27f0c4ec793ef55d3"
ALLOWED_REFS = {
    f"mirror.ccs.tencentyun.com/redroid/redroid@{ANDROID12_DIGEST}": "android12",
    f"redroid/redroid@{ANDROID12_DIGEST}": "android12",
    f"docker.io/redroid/redroid@{ANDROID12_DIGEST}": "android12",
}
DEFAULT_SPEC = {"width": 720, "height": 1280, "dpi": 320, "fps": 30, "memory": 2048, "cpu": 1.5}
_HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
_SLOT_RE = re.compile(r"^qgenie-redroid-([1-8])$")
_VOL_RE = re.compile(r"^qgenie-redroid-([1-8])-data$")
_REQ_KEYS = frozenset({"action", "slot", "image", "id", "spec"})
_SPEC_BOUNDS = (("width", 480, 2560, "宽度"), ("height", 480, 2560, "高度"), ("dpi", 160, 640, "DPI "), ("fps", 15, 60, "帧率"), ("memory", 1024, 4096, "内存"))
_STOPPED = frozenset({"created", "exited", "dead"})
_STRIP_ENV = frozenset({"DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_CONFIG", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH"})


def _images_module():
    try:
        from . import images as mod  # type: ignore[import-not-found]
    except ImportError:
        import images as mod  # type: ignore[import-not-found]
    return mod


def _clean_env() -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if k not in _STRIP_ENV}
    env.update(PATH="/usr/sbin:/usr/bin:/sbin:/bin", HOME="/root", LC_ALL="C")
    return env


def _docker(args: list[str], timeout: int = 30, err_msg: str | None = None) -> subprocess.CompletedProcess[str]:
    if any(not isinstance(a, str) or "\x00" in a for a in args):
        raise ValueError("非法的命令参数")
    kw: dict = {"stdin": subprocess.DEVNULL, "capture_output": True, "text": True, "encoding": "utf-8", "errors": "replace", "env": _clean_env(), "timeout": timeout, "check": False}
    if os.name == "nt":
        kw["creationflags"] = 0x08000000
    elif os.path.isdir("/"):
        kw["cwd"] = "/"
    try:
        res = subprocess.run([DOCKER_BIN, *args], **kw)
    except FileNotFoundError as exc:
        raise RuntimeError("未安装 Docker 客户端") from exc
    except subprocess.TimeoutExpired as exc:
        raise RuntimeError("Docker 操作超时") from exc
    except OSError as exc:
        raise RuntimeError("无法调用 Docker") from exc
    if err_msg and res.returncode != 0:
        raise RuntimeError(err_msg)
    return res


def _check_int(raw: object, lo: int, hi: int, label: str) -> int:
    if isinstance(raw, bool) or not isinstance(raw, int) or not (lo <= raw <= hi):
        raise ValueError(f"{label}需为 {lo}–{hi} 的整数")
    return raw


def _check_cpu(raw: object) -> float:
    if isinstance(raw, bool) or not isinstance(raw, (int, float)) or not math.isfinite(float(raw)):
        raise ValueError("CPU 核数格式无效")
    steps = round(float(raw) * 2.0)
    if abs(float(raw) * 2.0 - steps) > 1e-9 or not (1 <= steps <= 8):
        raise ValueError("CPU 核数需在 0.5–4 之间且步进为 0.5")
    return steps / 2.0


def _validate(req: object) -> tuple[str, int, str | None, dict | None, str | None]:
    if not isinstance(req, dict) or (set(req) - _REQ_KEYS):
        raise ValueError("请求格式或字段无效")
    action = req.get("action")
    if action not in {"create", "start", "stop", "restart", "update", "delete"}:
        raise ValueError("不支持的实例操作")
    slot = _check_int(req.get("slot"), 1, 8, "槽位编号")
    raw_id, raw_spec, raw_img = req.get("id"), req.get("spec"), req.get("image")
    if action == "create":
        if raw_id is not None:
            raise ValueError("新建实例不可指定容器 ID")
        img_id = "android12" if raw_img is None else raw_img
        if not isinstance(img_id, str) or img_id not in set(ALLOWED_REFS.values()):
            raise ValueError("不支持的镜像标识")
        spec_in = {} if raw_spec is None else raw_spec
        if not isinstance(spec_in, dict) or (set(spec_in) - set(DEFAULT_SPEC)):
            raise ValueError("实例规格格式无效")
        merged = {**DEFAULT_SPEC, **spec_in}
        spec = {k: _check_int(merged[k], lo, hi, lbl) for k, lo, hi, lbl in _SPEC_BOUNDS}
        spec["cpu"] = _check_cpu(merged["cpu"])
        return action, slot, None, spec, img_id
    if not isinstance(raw_id, str) or not _HEX64_RE.fullmatch(raw_id):
        raise ValueError("必须提供有效的 64 位容器 ID")
    if action != "update":
        if raw_spec is not None or raw_img is not None:
            raise ValueError("当前操作不接受规格或镜像参数")
        return action, slot, raw_id, None, None
    if not isinstance(raw_spec, dict) or not raw_spec or (set(raw_spec) - set(DEFAULT_SPEC)):
        raise ValueError("更新规格格式无效")
    if "memory" not in raw_spec and "cpu" not in raw_spec:
        raise ValueError("在线编辑仅支持修改 CPU 与内存")
    if raw_img is not None and not isinstance(raw_img, str):
        raise ValueError("镜像标识无效")
    return action, slot, raw_id, raw_spec, raw_img


def _verify_container(slot: int, info: object) -> dict:
    if not isinstance(info, dict):
        raise RuntimeError(f"槽位 {slot} 容器元数据损坏")
    name, vol, port = f"qgenie-redroid-{slot}", f"qgenie-redroid-{slot}-data", str(BASE_PORT + slot)
    cid = info.get("Id", "")
    if not isinstance(cid, str) or not _HEX64_RE.fullmatch(cid) or str(info.get("Name") or "").lstrip("/") != name:
        raise RuntimeError(f"槽位 {slot} 容器标识异常")
    cfg = info.get("Config") if isinstance(info.get("Config"), dict) else {}
    labels = cfg.get("Labels") if isinstance(cfg.get("Labels"), dict) else {}
    if labels.get("io.qgenie.instance") != name:
        raise RuntimeError(f"槽位 {slot} 存在非受管容器")
    image_id = ALLOWED_REFS.get(cfg.get("Image", "")) if isinstance(cfg.get("Image"), str) else None
    if image_id is None or labels.get("io.qgenie.image", image_id) != image_id:
        raise RuntimeError(f"槽位 {slot} 容器镜像来源不受信任")
    host_cfg = info.get("HostConfig") if isinstance(info.get("HostConfig"), dict) else {}
    binds, mounts = host_cfg.get("Binds"), info.get("Mounts")
    if not isinstance(binds, list) or len(binds) != 1 or binds[0] not in (f"{vol}:/data", f"{vol}:/data:rw") or host_cfg.get("Mounts"):
        raise RuntimeError(f"槽位 {slot} 容器数据卷挂载异常")
    if mounts is not None and (not isinstance(mounts, list) or len(mounts) > 1 or (mounts and (not isinstance(mounts[0], dict) or mounts[0].get("Type") != "volume" or mounts[0].get("Name") != vol or mounts[0].get("Destination") != "/data"))):
        raise RuntimeError(f"槽位 {slot} 容器数据卷不匹配")
    ports = host_cfg.get("PortBindings")
    pb = ports.get("5555/tcp") if isinstance(ports, dict) and list(ports.keys()) == ["5555/tcp"] else None
    if not isinstance(pb, list) or len(pb) != 1 or not isinstance(pb[0], dict) or (pb[0].get("HostIp") or "") != "127.0.0.1" or str(pb[0].get("HostPort") or "") != port:
        raise RuntimeError(f"槽位 {slot} 容器端口绑定不受信任")
    cmd_list = cfg.get("Cmd") or []
    if not isinstance(cmd_list, list) or any(not isinstance(x, str) or not x.startswith("androidboot.") for x in cmd_list):
        raise RuntimeError(f"槽位 {slot} 容器启动参数不受信任")
    kv = dict(item.partition("=")[::2] for item in cmd_list if "=" in item)
    mem_b, nano = host_cfg.get("Memory"), host_cfg.get("NanoCpus")
    spec = {
        "width": int(kv["androidboot.redroid_width"]) if kv.get("androidboot.redroid_width", "").isdigit() else 720,
        "height": int(kv["androidboot.redroid_height"]) if kv.get("androidboot.redroid_height", "").isdigit() else 1280,
        "dpi": int(kv["androidboot.redroid_dpi"]) if kv.get("androidboot.redroid_dpi", "").isdigit() else 320,
        "fps": int(kv["androidboot.redroid_fps"]) if kv.get("androidboot.redroid_fps", "").isdigit() else 30,
        "memory": int(mem_b // (1024 * 1024)) if isinstance(mem_b, int) and not isinstance(mem_b, bool) and mem_b > 0 else 2048,
        "cpu": float(round(nano / 1_000_000_000, 2)) if isinstance(nano, int) and not isinstance(nano, bool) and nano > 0 else 1.5,
    }
    st = info.get("State") if isinstance(info.get("State"), dict) else {}
    status = st.get("Status")
    if not isinstance(status, str) or not status:
        raise RuntimeError(f"槽位 {slot} 容器状态未知")
    return {"slot": slot, "id": cid, "state": status, "image": image_id, "spec": spec, "_running": bool(st.get("Running", status not in _STOPPED))}


def _inspect_slot(slot: int) -> dict | None:
    res = _docker(["container", "inspect", "--", f"qgenie-redroid-{slot}"], timeout=15)
    if res.returncode != 0:
        if not _docker(["version", "--format", "{{.Server.Version}}"], timeout=10, err_msg="Docker 服务不可用").stdout.strip():
            raise RuntimeError("Docker 服务不可用")
        return None
    arr = json.loads(res.stdout) if res.stdout.strip() else []
    return _verify_container(slot, arr[0]) if isinstance(arr, list) and arr else None


def _sync_id_file(slot: int, cid: str | None) -> None:
    target = os.path.join(ETC_DIR, f"redroid-{slot}.id")
    if os.path.islink(ETC_DIR) or os.path.islink(target):
        raise RuntimeError("实例标识路径不受信任")
    if cid is None:
        try:
            os.unlink(target)
        except FileNotFoundError:
            pass
        return
    os.makedirs(ETC_DIR, mode=0o755, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix=".redroid.", dir=ETC_DIR)
    try:
        with os.fdopen(fd, "wb") as fp:
            fp.write(f"{cid}\n".encode("ascii"))
        os.chmod(tmp, 0o644)
        os.replace(tmp, target)
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def reserved() -> list[int]:
    res = _docker(["volume", "ls", "--format", "{{.Name}}"], timeout=15, err_msg="Docker 服务不可用")
    return sorted({int(m.group(1)) for line in res.stdout.splitlines() if (m := _VOL_RE.fullmatch(line.strip()))})


def instances() -> list[dict]:
    res = _docker(["container", "ls", "-a", "--format", "{{.Names}}"], timeout=15, err_msg="Docker 服务不可用")
    slots = sorted({int(m.group(1)) for line in res.stdout.splitlines() if (m := _SLOT_RE.fullmatch(line.strip().lstrip("/")))})
    if not slots:
        return []
    ins = _docker(["container", "inspect", "--", *(f"qgenie-redroid-{s}" for s in slots)], timeout=15)
    if ins.returncode != 0:
        return [{k: v for k, v in item.items() if not k.startswith("_")} for s in slots if (item := _inspect_slot(s)) is not None]
    arr = json.loads(ins.stdout) if ins.stdout.strip() else []
    by_name = {str(x.get("Name") or "").lstrip("/"): x for x in (arr if isinstance(arr, list) else []) if isinstance(x, dict)}
    return [{k: v for k, v in _verify_container(s, by_name[f"qgenie-redroid-{s}"]).items() if not k.startswith("_")} for s in slots if f"qgenie-redroid-{s}" in by_name]


def apply(req: dict) -> dict:
    action, slot, expected_id, spec, image_id = _validate(req)
    name, volume, port = f"qgenie-redroid-{slot}", f"qgenie-redroid-{slot}-data", BASE_PORT + slot
    if action == "create":
        if spec is None or image_id is None:
            raise ValueError("实例创建参数无效")
        image_ref = _images_module().reference(image_id)
        if ALLOWED_REFS.get(image_ref) != image_id:
            raise RuntimeError("镜像摘要不受信任")
        if _inspect_slot(slot) is not None or slot in reserved():
            raise ValueError(f"槽位 {slot} 已存在实例或残留旧数据卷，拒绝静默复用")
        cmd = [
            "create", "--name", name, "--label", f"io.qgenie.instance={name}", "--label", f"io.qgenie.image={image_id}",
            "--privileged", f"--memory={spec['memory']}m", f"--memory-swap={spec['memory'] + SWAP_EXTRA_MIB}m",
            f"--cpus={spec['cpu']:g}", "--pids-limit=1536", "--log-opt", "max-size=8m", "--log-opt", "max-file=2",
            "--restart", "unless-stopped", "-v", f"{volume}:/data", "-p", f"127.0.0.1:{port}:5555", image_ref,
            "androidboot.use_memfd=1", "androidboot.redroid_gpu_mode=guest",
            f"androidboot.redroid_width={spec['width']}", f"androidboot.redroid_height={spec['height']}",
            f"androidboot.redroid_dpi={spec['dpi']}", f"androidboot.redroid_fps={spec['fps']}",
        ]
        cid = _docker(cmd, timeout=30, err_msg=f"创建槽位 {slot} 容器失败").stdout.strip()
        if not _HEX64_RE.fullmatch(cid):
            raise RuntimeError("Docker 返回的容器 ID 无效")
        _sync_id_file(slot, cid)
        return {}
    inst = _inspect_slot(slot)
    if inst is None or inst["id"] != expected_id:
        raise ValueError(f"槽位 {slot} 实例不存在或已变化，请刷新后重试")
    cid = inst["id"]
    if action == "start":
        _sync_id_file(slot, cid)
        if inst["state"] != "running":
            _docker(["start", "--", cid], timeout=45, err_msg=f"启动槽位 {slot} 容器失败")
    elif action == "stop":
        _sync_id_file(slot, cid)
        if inst["_running"] or inst["state"] not in _STOPPED:
            _docker(["stop", "--time", "30", "--", cid], timeout=45, err_msg=f"停止槽位 {slot} 容器失败")
    elif action == "restart":
        _sync_id_file(slot, cid)
        _docker(["restart", "--time", "30", "--", cid], timeout=45, err_msg=f"重启槽位 {slot} 容器失败")
    elif action == "update":
        if spec is None or image_id not in (None, inst["image"]):
            raise ValueError("更新参数或镜像不合法")
        cur = inst["spec"]
        if any(k in spec and _check_int(spec[k], lo, hi, lbl) != cur[k] for k, lo, hi, lbl in _SPEC_BOUNDS[:4]):
            raise ValueError("在线编辑仅支持修改 CPU 与内存")
        mem, cpu = _check_int(spec.get("memory", cur["memory"]), 1024, 4096, "内存"), _check_cpu(spec.get("cpu", cur["cpu"]))
        _docker(["update", f"--memory={mem}m", f"--memory-swap={mem + SWAP_EXTRA_MIB}m", f"--cpus={cpu:g}", "--", cid], timeout=20, err_msg=f"更新槽位 {slot} 资源限制失败")
        _sync_id_file(slot, cid)
    else:
        if inst["_running"] or inst["state"] not in _STOPPED:
            raise ValueError(f"槽位 {slot} 容器未停止，请先停止后再删除")
        _docker(["container", "rm", "--", cid], timeout=20, err_msg=f"删除槽位 {slot} 容器失败")
        _sync_id_file(slot, None)
    return {}
