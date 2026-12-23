"""Mock unit tests for tools/redroid/images.py (no real Docker access)."""

import json
import pathlib
import subprocess
import sys
import threading
import unittest
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import images  # noqa: E402

DIGEST = "sha256:e6f799d56b9a9a2bbc6224b5b7a6dc744c9b4d878ac856f27f0c4ec793ef55d3"
MIRROR_REF = f"mirror.ccs.tencentyun.com/redroid/redroid@{DIGEST}"
OFFICIAL_REF = f"redroid/redroid@{DIGEST}"
IMG_ID = "sha256:" + "a1" * 32
SIZE = 1_524_629_504
FORBIDDEN_ARGS = {"-f", "--force", "-v", "--volumes", "volume", "prune"}


def _cp(rc=0, stdout="", stderr=""):
    return subprocess.CompletedProcess([images.DOCKER], rc, stdout, stderr)


def _inspect_ok(repo_digest=MIRROR_REF, image_id=IMG_ID, size=SIZE):
    return _cp(0, stdout=json.dumps([{"Id": image_id, "RepoDigests": [repo_digest], "Size": size}]))


class FakePopen:
    def __init__(self, chunks, rc=0, hang_sec=0.0):
        self._chunks = list(chunks)
        self._rc = rc
        self._hang_sec = hang_sec
        self._killed = threading.Event()
        self.stdout = self

    def read1(self, _n=-1):
        if self._chunks:
            return self._chunks.pop(0)
        if self._hang_sec > 0:
            self._killed.wait(timeout=self._hang_sec)
        return b""

    read = read1

    def close(self):
        pass

    def kill(self):
        self._rc = -9
        self._killed.set()

    def poll(self):
        return self._rc if self._killed.is_set() or self._hang_sec <= 0 else None

    def wait(self, timeout=None):
        if self._hang_sec > 0 and not self._killed.is_set():
            self._killed.wait(timeout=timeout or 0.05)
        return self._rc


class ImagesTests(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.popen_calls = []
        self.popen_timeouts = []
        p_run = mock.patch.object(images.subprocess, "run", side_effect=AssertionError("unmocked run"))
        p_pop = mock.patch.object(images.subprocess, "Popen", side_effect=AssertionError("unmocked Popen"))
        self.mock_run = p_run.start()
        self.mock_popen = p_pop.start()
        self.addCleanup(p_run.stop)
        self.addCleanup(p_pop.stop)

    def _check(self, cmd, kw):
        self.assertEqual(cmd[0], "/usr/bin/docker")
        self.assertIs(kw.get("shell"), False)
        self.assertEqual(kw.get("stdin"), subprocess.DEVNULL)
        self.assertEqual(set(kw.get("env") or {}), {"PATH", "HOME", "LC_ALL"})
        self.assertFalse(FORBIDDEN_ARGS & set(cmd[1:]))

    def _set_run(self, fn):
        def _wrap(cmd, **kw):
            self._check(cmd, kw)
            self.calls.append(cmd)
            return fn(cmd, kw)

        self.mock_run.side_effect = _wrap

    def _set_popen(self, fn):
        def _wrap(cmd, **kw):
            self._check(cmd, kw)
            self.popen_calls.append(cmd)
            return fn(cmd, kw)

        self.mock_popen.side_effect = _wrap

    def test_timeout_constants_and_missing_docker(self):
        self.assertEqual(images.DOCKER, "/usr/bin/docker")
        self.assertLessEqual(images.SOURCE_PULL_TIMEOUT, 270)
        self.assertLess(images.SOURCE_PULL_TIMEOUT * 2 + images.CMD_TIMEOUT, 555)
        self.assertLessEqual(images.TOTAL_PULL_TIMEOUT, 550)
        self.mock_run.side_effect = FileNotFoundError("no docker")
        with self.assertRaises(RuntimeError):
            images.catalog()

    def test_catalog_and_reference_strict_digest(self):
        self._set_run(lambda _c, _k: _inspect_ok(MIRROR_REF))
        self.assertEqual(
            images.catalog(),
            [{"id": "android12", "label": "Android 12", "installed": True, "size": SIZE}],
        )
        self.assertEqual(images.reference("android12"), MIRROR_REF)

        self._set_run(lambda c, _k: _cp(1, stderr="No such image") if c[-1] == MIRROR_REF else _inspect_ok(f"docker.io/{OFFICIAL_REF}"))
        self.assertEqual(images.reference("android12"), OFFICIAL_REF)

        self._set_run(lambda _c, _k: _cp(1, stderr="Error: No such image"))
        self.assertEqual(images.catalog()[0], {"id": "android12", "label": "Android 12", "installed": False, "size": 0})
        with self.assertRaises(RuntimeError):
            images.reference("android12")

        self._set_run(lambda _c, _k: _inspect_ok("redroid/redroid@sha256:" + "00" * 32))
        with self.assertRaises(RuntimeError):
            images.reference("android12")

        for bad in ("", None, 123, "android13", MIRROR_REF):
            with self.assertRaises(ValueError):
                images.reference(bad)

    def test_pull_fallback_budget_and_progress_throttling(self):
        with self.assertRaises(ValueError):
            images.pull("bad")
        with self.assertRaises(ValueError):
            images.pull("android12", progress=123)

        # Timeout fallback from Tencent mirror to official same digest + progress throttling < 1MiB
        events = []
        spam = b"".join(
            f"layer{i % 5}: Downloading [===> ] {i}KB/99999KB\r".encode() for i in range(6000)
        ) + b"layer0: Pull complete\n"
        # Fire only the mirror timer. Parsing 6000 lines must not race a wall clock.
        mirror = FakePopen([b"layer0: Pulling fs layer\n"], hang_sec=2.0)
        def timer(seconds, callback, args):
            self.assertGreater(seconds, 0)
            self.assertLessEqual(seconds, images.SOURCE_PULL_TIMEOUT)
            handle = mock.Mock()
            if self.popen_calls[-1][-1] == MIRROR_REF:
                handle.start.side_effect = lambda: callback(*args)
            return handle

        with mock.patch.object(images.threading, "Timer", side_effect=timer):
            self._set_popen(lambda c, _k: (
                mirror
                if c[-1] == MIRROR_REF
                else FakePopen([spam], rc=0)
            ))
            self._set_run(lambda c, _k: _inspect_ok(OFFICIAL_REF) if c[-1] == OFFICIAL_REF else _cp(1, stderr="No such image"))
            self.assertEqual(images.pull("android12", events.append), {})

        self.assertTrue(mirror._killed.is_set())
        self.assertEqual([c[-1] for c in self.popen_calls], [MIRROR_REF, OFFICIAL_REF])
        self.assertTrue(any("超时" in e and "官方" in e for e in events), events)
        self.assertIn("layer0: Pull complete", events)
        wire_bytes = sum(len(json.dumps({"progress": e}, ensure_ascii=False).encode("utf-8")) + 1 for e in events)
        self.assertLess(wire_bytes, 200 * 1024)
        self.assertLessEqual(len(events), images.MAX_PROGRESS_EVENTS)

        # Daemon down fails fast without fallback
        self.popen_calls.clear()
        self._set_popen(lambda _c, _k: FakePopen([b"Cannot connect to the Docker daemon\n"], rc=1))
        with self.assertRaises(RuntimeError):
            images.pull("android12")
        self.assertEqual(len(self.popen_calls), 1)

    def test_remove_guards_in_use_and_exact_refs(self):
        with self.assertRaises(ValueError):
            images.remove("bad")

        self._set_run(lambda _c, _k: _cp(1, stderr="No such image"))
        with self.assertRaises(RuntimeError):
            images.remove("android12")

        # Stopped/running container using image blocks removal
        self.calls.clear()
        self._set_run(lambda c, _k: (
            _inspect_ok(MIRROR_REF) if c[1:3] == ["image", "inspect"] and c[-1] == MIRROR_REF
            else _cp(1, stderr="No such image") if c[1:3] == ["image", "inspect"]
            else _cp(0, stdout="deadbeef\n")
        ))
        with self.assertRaises(RuntimeError):
            images.remove("android12")
        self.assertFalse(any(c[1:3] == ["image", "rm"] for c in self.calls))

        # Unused removes exact digest references without force or volume ops
        self.calls.clear()
        self._set_run(lambda c, _k: (
            _inspect_ok(c[-1]) if c[1:3] == ["image", "inspect"]
            else _cp(0, stdout="") if c[1:3] == ["container", "ls"]
            else _cp(0, stdout="Deleted\n")
        ))
        self.assertEqual(images.remove("android12"), {})
        self.assertEqual(
            [c for c in self.calls if c[1:3] == ["image", "rm"]],
            [["/usr/bin/docker", "image", "rm", MIRROR_REF], ["/usr/bin/docker", "image", "rm", OFFICIAL_REF]],
        )


if __name__ == "__main__":
    unittest.main()
