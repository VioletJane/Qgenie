"""One bounded request per systemd connection. Run with python3 -I."""
import fcntl
import json
import os
import pwd
import socket
import struct
import sys

os.environ.clear()
os.environ.update(PATH="/usr/sbin:/usr/bin:/sbin:/bin", HOME="/root", LANG="C.UTF-8")
sys.path.insert(0, "/opt/qgenie/manager")
import engine
import images


def send(**data):
    print(json.dumps(data, ensure_ascii=False), flush=True)


def execute(req):
    action = req.get("action")
    if action == "list":
        return {"reserved": engine.reserved(), "instances": engine.instances(), "images": images.catalog()}
    with open("/run/qgenie-management.lock", "a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise ValueError("已有管理任务，请稍后重试")
        if action == "pull":
            return images.pull(req["image"], lambda text: send(progress=str(text)[:200]))
        if action == "remove_image":
            return images.remove(req["image"])
        if action not in ("create", "start", "stop", "restart", "update", "delete"):
            raise ValueError("不支持的操作")
        slot = req["slot"]
        if type(slot) is not int or not 1 <= slot <= 8:
            raise ValueError("无效编号")
        with open(f"/run/qgenie-redroid-{slot}.lock", "a") as guard:
            fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return engine.apply(req)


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
