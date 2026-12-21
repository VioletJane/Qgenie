"""One bounded request per systemd connection. Run with python3 -I."""
import fcntl
import json
import os
import pwd
import socket
import struct
import sys
from pathlib import Path

os.environ.clear()
os.environ.update(PATH="/usr/sbin:/usr/bin:/sbin:/bin", HOME="/root", LANG="C.UTF-8")
sys.path.insert(0, "/opt/qgenie/manager")
import engine
import images


def send(**data):
    print(json.dumps(data, ensure_ascii=False), flush=True)


def preference(cid):
    return Path("/etc/qgenie") / f"bluetooth-{cid}"


def bluetooth(row, enabled):
    if row["state"] != "running":
        return
    # Fixed operations inside a verified container. Disable the framework first.
    command = (
        "setprop ctl.start vendor.bluetooth-1-1 && sleep 1 && svc bluetooth enable && "
        "test $(getprop init.svc.vendor.bluetooth-1-1) = running"
        if enabled else
        "svc bluetooth disable && settings put global bluetooth_on 0 && "
        "setprop ctl.stop vendor.bluetooth-1-1 && sleep 1 && "
        "test $(getprop init.svc.vendor.bluetooth-1-1) = stopped"
    )
    engine._docker(["exec", row["id"], "sh", "-c", command], timeout=12,
                   err_msg="虚拟蓝牙设置失败，请在系统就绪后重试")


def execute(req):
    action = req.get("action")
    if action == "list":
        rows = engine.instances()
        for row in rows:
            path = preference(row["id"])
            if path.exists():
                row["bluetooth"] = path.read_text() == "1"
        return {"reserved": engine.reserved(), "instances": rows, "images": images.catalog()}
    with open("/run/qgenie-management.lock", "a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise ValueError("已有管理任务，请稍后重试")
        if action == "pull":
            return images.pull(req["image"], lambda text: send(progress=str(text)[:200]))
        if action == "remove_image":
            return images.remove(req["image"])
        if action not in ("create", "start", "stop", "restart", "update", "delete", "sync_bluetooth"):
            raise ValueError("不支持的操作")
        slot = req["slot"]
        if type(slot) is not int or not 1 <= slot <= 8:
            raise ValueError("无效编号")
        with open(f"/run/qgenie-redroid-{slot}.lock", "a") as guard:
            fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
            enabled = req.pop("bluetooth", False if action == "create" else None)
            if enabled is not None and (type(enabled) is not bool or action not in ("create", "update")):
                raise ValueError("无效蓝牙配置")
            if action == "sync_bluetooth":
                row = engine._inspect_slot(slot)
                if not row or req.get("id") != row["id"]:
                    raise ValueError("容器已变化")
                path = preference(row["id"])
                if path.exists():
                    bluetooth(row, path.read_text() == "1")
                return {}
            result = engine.apply(req)
            if action == "delete":
                preference(req["id"]).unlink(missing_ok=True)
            if enabled is not None:
                row = engine._inspect_slot(slot)
                if not row or (action == "update" and row["id"] != req["id"]):
                    raise ValueError("容器已变化")
                bluetooth(row, enabled)
                path = preference(row["id"])
                tmp = path.with_suffix(".tmp")
                tmp.write_text("1" if enabled else "0")
                tmp.replace(path)
            return result


if __name__ == "__main__":
    with socket.socket(fileno=os.dup(0)) as peer:
        _, uid, _ = struct.unpack("3i", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        if uid != pwd.getpwnam("qgenie").pw_uid:
            sys.exit(1)
        peer.settimeout(4)
        try:
            line = peer.makefile("rb").readline(4097)
            if len(line) > 4096 or not line.endswith(b"\n"):
                raise ValueError("无效请求")
            req = json.loads(line)
            if not isinstance(req, dict):
                raise ValueError("无效请求")
            peer.settimeout(None)
            send(ok=True, data=execute(req))
        except (ValueError, RuntimeError) as exc:
            send(ok=False, error=str(exc)[:240])
        except Exception:
            send(ok=False, error="管理操作失败，请检查容器服务和实例状态")
