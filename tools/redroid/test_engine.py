"""tools/redroid/engine.py 模拟 Docker 单元测试（纯标准库，不访问真实 Docker 或 /etc）。"""

from __future__ import annotations

import copy
import json
import os
import subprocess
import sys
import tempfile
import types
import unittest
from unittest import mock

THIS_DIR = os.path.dirname(os.path.abspath(__file__))
if THIS_DIR not in sys.path:
    sys.path.insert(0, THIS_DIR)

DIGEST = "sha256:e6f799d56b9a9a2bbc6224b5b7a6dc744c9b4d878ac856f27f0c4ec793ef55d3"
TENCENT_REF = f"mirror.ccs.tencentyun.com/redroid/redroid@{DIGEST}"
OFFICIAL_REF = f"redroid/redroid@{DIGEST}"


def _make_images_stub(installed: dict[str, str] | None = None) -> types.ModuleType:
    stub = types.ModuleType("images")
    table = dict(installed) if installed is not None else {"android12": TENCENT_REF}
    stub.calls = 0  # type: ignore[attr-defined]

    def reference(image_id: str) -> str:
        stub.calls += 1  # type: ignore[attr-defined]
        if image_id not in table:
            raise ValueError(f"镜像 {image_id} 未安装或不受支持")
        return table[image_id]

    stub.reference = reference  # type: ignore[attr-defined]
    stub.table = table  # type: ignore[attr-defined]
    return stub


sys.modules.setdefault("images", _make_images_stub())
import engine  # noqa: E402


class FakeDocker:
    """内存模拟 Docker CLI，覆盖 container ls/inspect/rm、volume ls、create/start/stop/restart/update。"""

    def __init__(self) -> None:
        self.daemon_up = True
        self.seq = 0
        self.containers: dict[str, dict] = {}
        self.volumes: set[str] = set()
        self.history: list[list[str]] = []

    def next_id(self) -> str:
        self.seq += 1
        return f"{self.seq:064x}"

    def add_legacy_container(self, slot: int = 1, status: str = "running", image_ref: str = TENCENT_REF) -> str:
        name = f"qgenie-redroid-{slot}"
        vol = f"{name}-data"
        port = str(15554 + slot)
        cid = self.next_id()
        self.volumes.add(vol)
        self.containers[name] = {
            "Id": cid,
            "Name": f"/{name}",
            "State": {"Status": status, "Running": status == "running"},
            "Config": {
                "Image": image_ref,
                "Labels": {"io.qgenie.instance": name},
                "Cmd": [
                    "androidboot.use_memfd=1",
                    "androidboot.redroid_gpu_mode=guest",
                    "androidboot.redroid_width=720",
                    "androidboot.redroid_height=1280",
                    "androidboot.redroid_dpi=320",
                    "androidboot.redroid_fps=30",
                ],
            },
            "HostConfig": {
                "Privileged": True,
                "Memory": 2048 * 1024 * 1024,
                "MemorySwap": 3072 * 1024 * 1024,
                "NanoCpus": 1_500_000_000,
                "Binds": [f"{vol}:/data"],
                "PortBindings": {"5555/tcp": [{"HostIp": "127.0.0.1", "HostPort": port}]},
            },
            "Mounts": [] if status == "created" else [{"Type": "volume", "Name": vol, "Destination": "/data"}],
        }
        return cid

    def _by_ref(self, ref: str) -> dict | None:
        if ref in self.containers:
            return self.containers[ref]
        return next((c for c in self.containers.values() if c["Id"] == ref), None)

    def run(self, args: list[str], timeout: int = 30, err_msg: str | None = None) -> subprocess.CompletedProcess[str]:
        self.history.append(list(args))
        if not self.daemon_up:
            if err_msg:
                raise RuntimeError(err_msg)
            return subprocess.CompletedProcess(args, 1, "", "Cannot connect to the Docker daemon")

        if args[:2] == ["version", "--format"]:
            return subprocess.CompletedProcess(args, 0, "27.3.1\n", "")

        if args[:4] == ["container", "ls", "-a", "--format"]:
            out = "\n".join(c["Name"].lstrip("/") for c in self.containers.values())
            return subprocess.CompletedProcess(args, 0, f"{out}\n" if out else "", "")

        if args[:3] == ["volume", "ls", "--format"]:
            out = "\n".join(sorted(self.volumes))
            return subprocess.CompletedProcess(args, 0, f"{out}\n" if out else "", "")

        if args[:3] == ["container", "inspect", "--"]:
            found = []
            for target in args[3:]:
                item = self._by_ref(target)
                if item is None:
                    if err_msg:
                        raise RuntimeError(err_msg)
                    return subprocess.CompletedProcess(args, 1, "[]\n", f"No such container: {target}")
                found.append(copy.deepcopy(item))
            return subprocess.CompletedProcess(args, 0, json.dumps(found), "")

        if args[0] == "create":
            name = args[args.index("--name") + 1]
            labels: dict[str, str] = {}
            binds: list[str] = []
            ports: dict[str, list[dict[str, str]]] = {}
            mem_b = swap_b = nano = 0
            i = 1
            while i < len(args):
                tok = args[i]
                if tok in ("--name", "--log-opt", "--restart"):
                    i += 2
                elif tok == "--label":
                    k, _, v = args[i + 1].partition("=")
                    labels[k] = v
                    i += 2
                elif tok == "-v":
                    binds.append(args[i + 1])
                    self.volumes.add(args[i + 1].split(":", 1)[0])
                    i += 2
                elif tok == "-p":
                    hip, hport, cport = args[i + 1].split(":")
                    ports[f"{cport}/tcp"] = [{"HostIp": hip, "HostPort": hport}]
                    i += 2
                elif tok == "--privileged" or tok.startswith("--pids-limit="):
                    i += 1
                elif tok.startswith("--memory="):
                    mem_b = int(tok.split("=", 1)[1].rstrip("m")) * 1024 * 1024
                    i += 1
                elif tok.startswith("--memory-swap="):
                    swap_b = int(tok.split("=", 1)[1].rstrip("m")) * 1024 * 1024
                    i += 1
                elif tok.startswith("--cpus="):
                    nano = round(float(tok.split("=", 1)[1]) * 1_000_000_000)
                    i += 1
                else:
                    break
            cid = self.next_id()
            # 模拟真实 Docker：docker create 后容器尚未启动，Mounts 为空列表 []，仅 HostConfig.Binds 已就绪
            self.containers[name] = {
                "Id": cid,
                "Name": f"/{name}",
                "State": {"Status": "created", "Running": False},
                "Config": {"Image": args[i], "Labels": labels, "Cmd": args[i + 1 :]},
                "HostConfig": {
                    "Privileged": "--privileged" in args,
                    "Memory": mem_b,
                    "MemorySwap": swap_b,
                    "NanoCpus": nano,
                    "Binds": binds,
                    "PortBindings": ports,
                },
                "Mounts": [],
            }
            return subprocess.CompletedProcess(args, 0, f"{cid}\n", "")

        if args[:2] == ["start", "--"] or args[:4] == ["restart", "--time", "30", "--"]:
            c = self._by_ref(args[-1])
            assert c is not None
            vol_src, vol_dst = c["HostConfig"]["Binds"][0].split(":", 1)
            c["State"] = {"Status": "running", "Running": True}
            c["Mounts"] = [{"Type": "volume", "Name": vol_src, "Destination": vol_dst}]
            return subprocess.CompletedProcess(args, 0, f"{args[-1]}\n", "")

        if args[:4] == ["stop", "--time", "30", "--"]:
            c = self._by_ref(args[4])
            assert c is not None
            c["State"] = {"Status": "exited", "Running": False}
            return subprocess.CompletedProcess(args, 0, f"{args[4]}\n", "")

        if args[0] == "update":
            sep = args.index("--")
            c = self._by_ref(args[sep + 1])
            assert c is not None
            for tok in args[1:sep]:
                if tok.startswith("--memory="):
                    c["HostConfig"]["Memory"] = int(tok.split("=", 1)[1].rstrip("m")) * 1024 * 1024
                elif tok.startswith("--memory-swap="):
                    c["HostConfig"]["MemorySwap"] = int(tok.split("=", 1)[1].rstrip("m")) * 1024 * 1024
                elif tok.startswith("--cpus="):
                    c["HostConfig"]["NanoCpus"] = round(float(tok.split("=", 1)[1]) * 1_000_000_000)
            return subprocess.CompletedProcess(args, 0, f"{args[sep + 1]}\n", "")

        if args[:3] == ["container", "rm", "--"]:
            if any(flag in args for flag in ("-v", "--volumes", "-f", "--force")):
                raise AssertionError(f"forbidden rm flag in {args}")
            c = self._by_ref(args[3])
            assert c is not None and not c["State"].get("Running")
            del self.containers[c["Name"].lstrip("/")]
            return subprocess.CompletedProcess(args, 0, f"{args[3]}\n", "")

        raise AssertionError(f"unexpected docker command: {args}")


class EngineTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.etc = os.path.join(self.tmp.name, "etc-qgenie")
        self.fake = FakeDocker()
        self.images_stub = _make_images_stub()
        self.patches = [
            mock.patch.object(engine, "ETC_DIR", self.etc),
            mock.patch.object(engine, "_docker", side_effect=self.fake.run),
            mock.patch.dict(sys.modules, {"images": self.images_stub}),
        ]
        for p in self.patches:
            p.start()

    def tearDown(self) -> None:
        for p in reversed(self.patches):
            p.stop()
        self.tmp.cleanup()

    def read_id_file(self, slot: int) -> str | None:
        path = os.path.join(self.etc, f"redroid-{slot}.id")
        if not os.path.exists(path):
            return None
        with open(path, encoding="utf-8") as fp:
            return fp.read()

    def test_fixed_docker_path_devnull_stdin_and_clean_env(self) -> None:
        self.assertEqual(engine.DOCKER_BIN, "/usr/bin/docker")
        with mock.patch.dict(os.environ, {"DOCKER_HOST": "tcp://evil:2375", "DOCKER_CONTEXT": "remote"}):
            env = engine._clean_env()
        self.assertNotIn("DOCKER_HOST", env)
        self.assertNotIn("DOCKER_CONTEXT", env)

        self.patches[1].stop()
        try:
            with mock.patch.object(
                subprocess,
                "run",
                return_value=subprocess.CompletedProcess(["/usr/bin/docker", "version"], 0, "27.0\n", ""),
            ) as m_run:
                engine._docker(["version"])
                self.assertEqual(m_run.call_args[0][0][0], "/usr/bin/docker")
                self.assertIs(m_run.call_args[1]["stdin"], subprocess.DEVNULL)
        finally:
            self.patches[1].start()

    def test_legacy_tencent_and_official_digest_without_requerying_images(self) -> None:
        self.assertEqual(engine.instances(), [])
        self.fake.containers["other"] = {"Name": "/other", "Id": "a" * 64}
        cid1 = self.fake.add_legacy_container(slot=1, status="exited", image_ref=TENCENT_REF)
        cid3 = self.fake.add_legacy_container(slot=3, status="running", image_ref=OFFICIAL_REF)

        items = engine.instances()
        # instances() 不应按实例反复调用 images.reference
        self.assertEqual(self.images_stub.calls, 0)
        self.assertEqual([x["slot"] for x in items], [1, 3])
        self.assertEqual(items[0]["id"], cid1)
        self.assertEqual(items[0]["state"], "exited")
        self.assertEqual(items[0]["image"], "android12")
        self.assertEqual(items[1]["id"], cid3)
        self.assertEqual(items[1]["image"], "android12")

    def test_create_empty_mounts_reserved_volumes_update_and_delete(self) -> None:
        self.fake.volumes.add("unrelated-data")
        self.fake.volumes.add("qgenie-redroid-9-data")
        self.assertEqual(engine.reserved(), [])

        # 官方同摘要引用也可正常 create；create 后 Mounts=[] 仍通过 HostConfig.Binds 核验
        self.images_stub.table["android12"] = OFFICIAL_REF
        self.assertEqual(
            engine.apply(
                {
                    "action": "create",
                    "slot": 2,
                    "image": "android12",
                    "spec": {"width": 1080, "height": 1920, "dpi": 420, "fps": 60, "memory": 3072, "cpu": 2.5},
                }
            ),
            {},
        )
        self.assertEqual(self.images_stub.calls, 1)
        self.assertEqual(self.fake.containers["qgenie-redroid-2"]["Mounts"], [])
        self.assertEqual(engine.reserved(), [2])

        items = engine.instances()
        cid = items[0]["id"]
        self.assertEqual(items[0]["state"], "created")
        self.assertEqual(self.read_id_file(2), f"{cid}\n")

        engine.apply({"action": "update", "slot": 2, "id": cid, "spec": {"memory": 4096, "cpu": 4}})
        self.assertEqual(engine.instances()[0]["spec"]["memory"], 4096)
        self.assertEqual(engine.instances()[0]["spec"]["cpu"], 4.0)

        engine.apply({"action": "start", "slot": 2, "id": cid})
        self.assertEqual(engine.instances()[0]["state"], "running")
        with self.assertRaises(ValueError):
            engine.apply({"action": "delete", "slot": 2, "id": cid})

        engine.apply({"action": "stop", "slot": 2, "id": cid})
        engine.apply({"action": "delete", "slot": 2, "id": cid})
        self.assertEqual(engine.instances(), [])
        self.assertIsNone(self.read_id_file(2))
        # 删除容器保留数据卷，reserved() 仍能单条命令报告槽位 2 已有旧卷
        self.assertEqual(engine.reserved(), [2])
        with self.assertRaises(ValueError):
            engine.apply({"action": "create", "slot": 2, "image": "android12"})

    def test_id_mandatory_and_tampered_containers_rejected(self) -> None:
        cid = self.fake.add_legacy_container(slot=4, status="exited")
        for act in ("start", "stop", "restart", "update", "delete"):
            base: dict = {"action": act, "slot": 4}
            if act == "update":
                base["spec"] = {"memory": 2048}
            with self.assertRaises(ValueError):
                engine.apply(base)
            with self.assertRaises(ValueError):
                engine.apply({**base, "id": "f" * 64})
        engine.apply({"action": "start", "slot": 4, "id": cid})
        self.assertEqual(engine.instances()[0]["state"], "running")

        # 伪造同摘要但未知镜像源必须拒绝
        self.fake.containers["qgenie-redroid-4"]["Config"]["Image"] = f"evil.example/redroid/redroid@{DIGEST}"
        with self.assertRaises(RuntimeError):
            engine.instances()

        # 缺少 HostConfig.Binds 或暴露到 0.0.0.0 必须拒绝
        self.fake.containers.clear()
        self.fake.add_legacy_container(slot=1)
        self.fake.containers["qgenie-redroid-1"]["HostConfig"]["Binds"] = []
        with self.assertRaises(RuntimeError):
            engine.instances()

        self.fake.containers.clear()
        self.fake.add_legacy_container(slot=1)
        self.fake.containers["qgenie-redroid-1"]["HostConfig"]["PortBindings"]["5555/tcp"][0]["HostIp"] = "0.0.0.0"
        with self.assertRaises(RuntimeError):
            engine.instances()

    def test_parameter_bounds_and_daemon_down(self) -> None:
        for bad in (
            {"action": "create", "slot": 0},
            {"action": "create", "slot": 9},
            {"action": "create", "slot": True},
            {"action": "create", "slot": 1, "id": "a" * 64},
            {"action": "create", "slot": 1, "image": "unknown"},
            {"action": "create", "slot": 1, "extra": 1},
            {"action": "create", "slot": 1, "spec": {"width": 479}},
            {"action": "create", "slot": 1, "spec": {"dpi": 641}},
            {"action": "create", "slot": 1, "spec": {"fps": 14}},
            {"action": "create", "slot": 1, "spec": {"memory": 5000}},
            {"action": "create", "slot": 1, "spec": {"cpu": 1.3}},
            {"action": "create", "slot": 1, "spec": {"cpu": True}},
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                engine.apply(bad)

        cid = self.fake.add_legacy_container(slot=5, status="running")
        with self.assertRaises(ValueError):
            engine.apply({"action": "update", "slot": 5, "id": cid, "spec": {"width": 1080, "memory": 2048}})

        self.fake.daemon_up = False
        with self.assertRaises(RuntimeError):
            engine.reserved()


if __name__ == "__main__":
    unittest.main()
