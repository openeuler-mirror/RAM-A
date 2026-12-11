# Copyright (c) 2026 Huawei Technologies Co.,Ltd. All rights reserved.
#
# RAM-A is licensed under Mulan PSL v2.
# You can use this software according to the terms and conditions of the Mulan
# PSL v2.
# You may obtain a copy of Mulan PSL v2 at:
#         http://license.coscl.org.cn/MulanPSL2
# THIS SOFTWARE IS PROVIDED ON AN "AS IS" BASIS, WITHOUT WARRANTIES OF ANY
# KIND, EITHER EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO
# NON-INFRINGEMENT, MERCHANTABILITY OR FIT FOR A PARTICULAR PURPOSE.
# See the Mulan PSL v2 for more details.

"""Shared harness for the deepagents-middleware regression tests.

Provides a mock actrail-kv receiver and an isolated RAM-A daemon runner, plus
small helpers for scripted streams and request capture.
"""
from __future__ import annotations

import json
import os
import re
import socket
import sqlite3
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Any

import httpx
from langchain_core.messages import AIMessageChunk
from langchain_core.outputs import ChatGenerationChunk

REPO_ROOT = Path(__file__).resolve().parents[1]  # deepagents-middleware/
DAEMON_CANDIDATES = (
    Path(os.environ.get("RAM_A_KV_DAEMON_BIN") or ""),
    REPO_ROOT.parent / "target" / "release" / "ram-a-kv",
    REPO_ROOT.parent / "target" / "debug" / "ram-a-kv",
)
# In-process actrail-kv receiver loaded by the daemon (`actrail_sdk_lib`).
RECEIVER_CANDIDATES = (
    Path(os.environ.get("ACTRAIL_RECEIVER_LIB") or ""),
    REPO_ROOT.parent / "actrail-kv" / "target" / "release" / "libactrail_receiver.so",
    REPO_ROOT.parent / "actrail-kv" / "target" / "debug" / "libactrail_receiver.so",
    Path("/usr/lib/actrail-kv/libactrail_receiver.so"),
    Path("/usr/lib64/actrail-kv/libactrail_receiver.so"),
)


def require(condition: bool, message: object) -> None:
    if not condition:
        raise AssertionError(message)


def resolve_daemon_binary() -> Path | None:
    for candidate in DAEMON_CANDIDATES:
        if candidate and candidate.is_file():
            return candidate
    return None


def resolve_actrail_receiver_lib() -> Path | None:
    for candidate in RECEIVER_CANDIDATES:
        if candidate and candidate.is_file():
            return candidate
    return None


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def stream_chunk(content: str, *, kv: dict | None = None, usage: dict | None = None) -> ChatGenerationChunk:
    """One scripted SSE-equivalent chunk with optional usage / top-level KV fields."""
    metadata: dict[str, Any] = {}
    if usage is not None:
        metadata["usage"] = usage
    message = AIMessageChunk(content=content, response_metadata=metadata)
    if kv is not None:
        message.response_metadata.update(kv)
    return ChatGenerationChunk(message=message)


class LoggingTransport(httpx.HTTPTransport):
    """Record JSON request bodies while forwarding to the real daemon."""

    def __init__(self, events: list[dict[str, Any]]) -> None:
        super().__init__()
        self.events = events

    def handle_request(self, request: httpx.Request) -> httpx.Response:
        self.events.append(json.loads(request.content or b"{}"))
        return super().handle_request(request)


class TestDaemon:
    """Run RAM-A in an isolated temp dir with the in-process actrail receiver."""

    def __init__(self, binary: Path, receiver_lib: Path) -> None:
        self.binary = binary
        self.tmp = tempfile.TemporaryDirectory(prefix="ram-a-middleware-test-")
        self.tmpdir = Path(self.tmp.name)
        self.home = self.tmpdir / "home"
        self.capture_path = self.tmpdir / "received-events.jsonl"
        settings = self.home / ".actrail" / "actrail-kv" / "settings.toml"
        settings.parent.mkdir(parents=True)
        settings.write_text(
            "[storage]\nbackend = \"sqlite\"\n\n[storage.retention]\n"
            "max_age_seconds = 604800\nmax_size_bytes = 268435456\n",
            encoding="utf-8",
        )
        self.port = free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        self.log_path = self.tmpdir / "daemon.log"
        self.proc: subprocess.Popen[bytes] | None = None
        self.log_handle: Any = None
        config = "\n".join((
            f'listen_addr = "127.0.0.1:{self.port}"',
            "noop_backend = true",
            f'session_store_path = "{self.tmpdir / "sessions.db"}"',
            f'test_capture_path = "{self.capture_path}"',
            f'actrail_sdk_lib = {json.dumps(str(receiver_lib))}',
            "actrail_model_deployment_key = \"deepseek\"",
            "actrail_kv_namespace = \"default\"",
            "",
        ))
        (self.tmpdir / "config.toml").write_text(config, encoding="utf-8")

    def start(self) -> None:
        env = dict(os.environ)
        env["RAM_A_KV_CONFIG"] = str(self.tmpdir / "config.toml")
        env["HOME"] = str(self.home)
        self.log_handle = self.log_path.open("wb")
        self.proc = subprocess.Popen(
            [str(self.binary)], cwd=self.tmpdir, env=env,
            stdout=self.log_handle, stderr=subprocess.STDOUT,
        )
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(f"daemon exited early:\n{self.log()}")
            try:
                response = httpx.post(f"{self.url}/event", json={"type": "health"}, timeout=0.5)
                if response.status_code == 200 and response.json().get("ok"):
                    return
            except Exception:
                pass
            time.sleep(0.1)
        raise RuntimeError(f"daemon did not become healthy:\n{self.log()}")

    def log(self) -> str:
        if not self.log_path.exists():
            return ""
        return re.sub(r"\x1b\[[0-9;]*m", "", self.log_path.read_text(errors="replace"))

    def capture_records(self) -> list[dict[str, Any]]:
        if not self.capture_path.is_file():
            return []
        records: list[dict[str, Any]] = []
        for line in self.capture_path.read_text(encoding="utf-8").splitlines():
            if line.strip():
                records.append(json.loads(line))
        return records

    def captures(self) -> list[dict[str, Any]]:
        """Records written by libactrail_receiver.so into captures.sqlite."""
        database = self.home / ".actrail" / "actrail-kv" / "captures.sqlite"
        if not database.is_file():
            return []
        connection = sqlite3.connect(str(database))
        try:
            rows = connection.execute(
                "SELECT record FROM captures ORDER BY id"
            ).fetchall()
        except sqlite3.Error:
            return []  # schema not created yet while the receiver initializes
        finally:
            connection.close()
        return [json.loads(row[0]) for row in rows]

    def wait_for_captures(self, count: int = 1,
                          timeout: float = 5.0) -> list[dict[str, Any]]:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            records = self.captures()
            if len(records) >= count:
                return records
            time.sleep(0.05)
        return self.captures()

    def stop(self) -> None:
        proc, self.proc = self.proc, None
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
