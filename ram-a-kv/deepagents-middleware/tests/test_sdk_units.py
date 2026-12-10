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

"""Unit coverage for the SDK protocol/transport and the opt-in traffic log.

These tests drive the validation, response-mapping, retry and logging branches
that the E2E/stream suites never reach, without touching a live daemon.
"""
from __future__ import annotations

import asyncio
import io
import json
import logging
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

TESTS_DIR = Path(__file__).resolve().parent
for _entry in (str(TESTS_DIR.parent / "src"), str(TESTS_DIR)):
    if _entry not in sys.path:
        sys.path.insert(0, _entry)

import httpx

from ram_a_middleware.sdk import traffic_log
from ram_a_middleware.sdk.events import AgentEvent, CallContext, CallResult
from ram_a_middleware.sdk.serialization import json_safe
from ram_a_middleware.sdk.protocol import (
    DEFAULT_MAX_CHUNK_HASHES,
    AsyncRamAProtocolClient,
    RamAProtocolClient,
    _max_chunk_hashes_from_env,
    _valid_hashes,
)


def ok_response(payload: dict | None = None) -> httpx.Response:
    return httpx.Response(200, json=payload or {"ok": True, "data": {}})


class ChunkHashLimitTests(unittest.TestCase):
    def test_env_parsing(self):
        with patch.dict(os.environ, {}, clear=False):
            os.environ.pop("RAM_A_MAX_CHUNK_HASHES", None)
            self.assertEqual(_max_chunk_hashes_from_env(), DEFAULT_MAX_CHUNK_HASHES)
            os.environ["RAM_A_MAX_CHUNK_HASHES"] = "nope"
            self.assertEqual(_max_chunk_hashes_from_env(), DEFAULT_MAX_CHUNK_HASHES)
            os.environ["RAM_A_MAX_CHUNK_HASHES"] = "0"
            self.assertEqual(_max_chunk_hashes_from_env(), DEFAULT_MAX_CHUNK_HASHES)
            os.environ["RAM_A_MAX_CHUNK_HASHES"] = "4"
            self.assertEqual(_max_chunk_hashes_from_env(), 4)

    def test_client_rejects_invalid_limits(self):
        for bad in (0, -1, "3", 1.0, True):
            with self.assertRaises(ValueError):
                RamAProtocolClient("http://daemon", max_chunk_hashes=bad)

    def test_valid_hashes_bounds(self):
        self.assertTrue(_valid_hashes(["a"]))
        self.assertTrue(_valid_hashes(("a", "b"), 2))
        self.assertFalse(_valid_hashes([]))
        self.assertFalse(_valid_hashes(None))
        self.assertFalse(_valid_hashes(["a"], 0))
        self.assertFalse(_valid_hashes(["a", 1]))
        self.assertFalse(_valid_hashes([""]))
        self.assertFalse(_valid_hashes(["   "]))
        self.assertFalse(_valid_hashes(["x" * 101]))
        self.assertFalse(_valid_hashes(["\ud800"]))  # UnicodeError branch


class FieldValidationTests(unittest.TestCase):
    def setUp(self):
        self.client = RamAProtocolClient("http://daemon", timeout=0.01)

    def tearDown(self):
        self.client.close()

    def assert_invalid(self, result, kind):
        self.assertFalse(result.ok)
        self.assertEqual(result.error_code, f"invalid_{kind}")

    def test_turn_start_requires_call_context(self):
        self.assert_invalid(self.client._fields("turn_start", object()), "turn_start")
        self.assert_invalid(
            self.client._fields("turn_start", CallContext(" ", "t")), "turn_start"
        )

    def test_turn_end_requires_result_and_valid_hashes(self):
        ctx = CallContext("s", "t")
        self.assert_invalid(self.client._fields("turn_end", ctx, None), "turn_end")
        self.assert_invalid(
            self.client._fields("turn_end", ctx, CallResult(cache_hashes=())), "turn_end"
        )
        self.assert_invalid(
            self.client._fields(
                "turn_end", ctx, CallResult(cache_hashes=("a",), status="error")
            ),
            "turn_end",
        )

    def test_turn_end_fields(self):
        ctx = CallContext("s", "t", "r", "m")
        result = CallResult(
            cache_hashes=("a", "b"),
            total_time_ms=9,
            response_metadata={"messages": []},
            debug_max_bytes=128,
        )
        fields = self.client._fields("turn_end", ctx, result)
        self.assertEqual(fields["kv_transfer_params"], {"chunk_hashes": ["a", "b"]})
        self.assertEqual(fields["debug_context"]["timing"], {"total_time_ms": 9})
        self.assertNotIn("response", fields)

    def test_turn_end_omits_kv_when_hashes_none(self):
        fields = self.client._fields(
            "turn_end", CallContext("s", "t"), CallResult(cache_hashes=None)
        )
        self.assertNotIn("kv_transfer_params", fields)

    def test_turn_start_carries_base_fields(self):
        ctx = CallContext("s", "t", "r", "m", "v", {"k": "v"})
        fields = self.client._fields("turn_start", ctx)
        self.assertEqual(fields["session_id"], "s")
        self.assertEqual(fields["model"], "m")
        self.assertNotIn("debug_context", fields)

    def test_actrail_capture_validation(self):
        ctx = CallContext("s", "t")
        result = CallResult()
        for capture in (
            "not-a-mapping",
            {"endpoint_key": " ", "payload": {}},
            {"endpoint_key": "chat", "payload": []},
        ):
            self.assert_invalid(
                self.client._fields("turn_end", ctx, result, capture), "turn_end"
            )
        fields = self.client._fields(
            "turn_end", ctx, result, {"endpoint_key": "chat", "payload": {"a": 1}}
        )
        self.assertEqual(fields["actrail_capture"],
                         {"endpoint_key": "chat", "payload": {"a": 1}})

    def test_agent_event_validation(self):
        self.assert_invalid(self.client._fields("agent_event", object()), "agent_event")
        self.assert_invalid(
            self.client._fields("agent_event", AgentEvent("", "a", "s")), "agent_event"
        )
        self.assert_invalid(
            self.client._fields("agent_event", AgentEvent("n", "a", "s", payload=None)),
            "agent_event",
        )
        fields = self.client._fields("agent_event", AgentEvent("n", "a", "s"))
        self.assertEqual(fields["event_name"], "n")
        self.assertTrue(fields["event_id"])

    def test_agent_event_rejects_oversized_event_id(self):
        # event_id is typed UUID but dataclasses do not enforce it at runtime.
        event = AgentEvent("n", "a", "s", event_id="x" * 129)
        self.assert_invalid(self.client._fields("agent_event", event), "agent_event")


class ResponseMappingTests(unittest.TestCase):
    body = {"event_id": "e"}

    def test_invalid_json_and_missing_ok(self):
        result = RamAProtocolClient._response(
            "turn_start", self.body, httpx.Response(200, text="not json")
        )
        self.assertEqual(result.error_code, "invalid_response")
        result = RamAProtocolClient._response(
            "turn_start", self.body, httpx.Response(200, json={"ok": "yes"})
        )
        self.assertEqual(result.error_code, "invalid_response")

    def test_success_and_backend_degraded(self):
        result = RamAProtocolClient._response(
            "turn_start", self.body, httpx.Response(200, json={"ok": True, "data": {}})
        )
        self.assertTrue(result.ok)
        self.assertEqual(result.status, "success")
        result = RamAProtocolClient._response(
            "turn_start", self.body,
            httpx.Response(200, json={"ok": True, "data": {"backend_degraded": True}}),
        )
        self.assertTrue(result.ok)
        self.assertEqual(result.status, "degraded")

    def test_error_status_mapping(self):
        result = RamAProtocolClient._response(
            "turn_start", self.body, httpx.Response(500, json={"ok": False, "error": "boom"})
        )
        self.assertFalse(result.ok)
        self.assertEqual(result.status, "degraded")
        self.assertEqual(result.error_code, "http_500")
        result = RamAProtocolClient._response(
            "turn_start", self.body, httpx.Response(200, json={"ok": False, "error": "bad"})
        )
        self.assertEqual(result.status, "error")
        self.assertEqual(result.error_code, "daemon_error")
        result = RamAProtocolClient._response(
            "turn_start", self.body, httpx.Response(400, json={"ok": True})
        )
        self.assertFalse(result.ok)
        self.assertEqual(result.error_code, "http_400")


class SyncTransportTests(unittest.TestCase):
    def test_posts_every_event(self):
        seen: list[dict] = []

        def handler(request):
            seen.append(json.loads(request.content))
            return ok_response()

        client = RamAProtocolClient(
            "http://daemon", timeout=1, transport=httpx.MockTransport(handler)
        )
        self.assertTrue(
            client.begin_model_call(
                CallContext("s", "t"),
                messages=[{"role": "user", "content": "hi"}],
            ).ok
        )
        self.assertTrue(
            client.end_model_call(
                CallContext("s", "t"), CallResult(cache_hashes=("a",))
            ).ok
        )
        self.assertTrue(client.agent_event(AgentEvent("n", "a", "s")).ok)
        client.close()
        self.assertEqual([event["type"] for event in seen],
                         ["turn_start", "turn_end", "agent_event"])
        self.assertEqual(seen[0]["messages"][0]["content"], "hi")

    def test_retryable_event_retries_after_transport_error(self):
        calls = {"n": 0}

        def handler(request):
            calls["n"] += 1
            if calls["n"] == 1:
                raise httpx.ConnectError("boom", request=request)
            return ok_response()

        client = RamAProtocolClient(
            "http://daemon", timeout=1, retries=2, transport=httpx.MockTransport(handler)
        )
        self.assertTrue(client.agent_event(AgentEvent("n", "a", "s")).ok)
        client.close()
        self.assertEqual(calls["n"], 2)

    def test_non_retryable_event_degrades(self):
        def handler(request):
            raise httpx.ConnectError("boom", request=request)

        client = RamAProtocolClient(
            "http://daemon", timeout=1, retries=3, transport=httpx.MockTransport(handler)
        )
        result = client.begin_model_call(CallContext("s", "t"))
        client.close()
        self.assertFalse(result.ok)
        self.assertEqual(result.status, "degraded")

    def test_closed_client_fails_without_sending(self):
        sent: list = []

        def handler(request):
            sent.append(request)
            return ok_response()

        client = RamAProtocolClient(
            "http://daemon", transport=httpx.MockTransport(handler)
        )
        client.close()
        result = client.begin_model_call(CallContext("s", "t"))
        self.assertFalse(result.ok)
        self.assertEqual(result.error_code, "RuntimeError")
        self.assertEqual(sent, [])

    def test_invalid_fields_are_not_sent(self):
        sent: list = []

        def handler(request):
            sent.append(request)
            return ok_response()

        client = RamAProtocolClient(
            "http://daemon", transport=httpx.MockTransport(handler)
        )
        result = client.begin_model_call(CallContext("", "t"))
        client.close()
        self.assertFalse(result.ok)
        self.assertEqual(result.error_code, "invalid_turn_start")
        self.assertEqual(sent, [])

    def test_sync_context_manager_closes(self):
        client = RamAProtocolClient(
            "http://daemon", transport=httpx.MockTransport(lambda _r: ok_response())
        )
        with client as entered:
            self.assertIs(entered, client)
        self.assertTrue(client._closed)
        self.assertFalse(client.begin_model_call(CallContext("s", "t")).ok)


class AsyncTransportTests(unittest.TestCase):
    def test_async_flow_and_closed_client(self):
        seen: list[dict] = []

        def handler(request):
            seen.append(json.loads(request.content))
            return ok_response()

        async def run():
            async with AsyncRamAProtocolClient(
                "http://daemon", timeout=1, transport=httpx.MockTransport(handler)
            ) as client:
                self.assertTrue(
                    (await client.begin_model_call(CallContext("s", "t"))).ok
                )
                self.assertTrue(
                    (
                        await client.end_model_call(
                            CallContext("s", "t"), CallResult(cache_hashes=("a",))
                        )
                    ).ok
                )
                self.assertTrue((await client.agent_event(AgentEvent("n", "a", "s"))).ok)
            closed = await client.begin_model_call(CallContext("s", "t"))
            self.assertEqual(closed.error_code, "RuntimeError")

        asyncio.run(run())
        self.assertEqual([event["type"] for event in seen],
                         ["turn_start", "turn_end", "agent_event"])

    def test_async_invalid_fields_and_transport_error(self):
        async def invalid():
            client = AsyncRamAProtocolClient(
                "http://daemon", timeout=0.5,
                transport=httpx.MockTransport(lambda _r: ok_response()),
            )
            try:
                result = await client.begin_model_call(CallContext("", "t"))
                self.assertEqual(result.error_code, "invalid_turn_start")
            finally:
                await client.aclose()

        async def failing():
            def handler(request):
                raise httpx.ConnectError("boom", request=request)

            client = AsyncRamAProtocolClient(
                "http://daemon", timeout=0.5, transport=httpx.MockTransport(handler)
            )
            try:
                result = await client.begin_model_call(CallContext("s", "t"))
                self.assertFalse(result.ok)
                self.assertEqual(result.status, "degraded")
            finally:
                await client.aclose()

        asyncio.run(invalid())
        asyncio.run(failing())


class JsonSafeTests(unittest.TestCase):
    def test_invalid_max_bytes(self):
        with self.assertRaises(ValueError):
            json_safe({}, max_bytes=1)

    def test_redacts_secret_keys(self):
        snapshot = json_safe({"api_key": "x", "nested": {"authorization": "y"}})
        self.assertEqual(snapshot["api_key"], "[redacted]")
        self.assertEqual(snapshot["nested"]["authorization"], "[redacted]")

    def test_enum_and_non_finite_floats(self):
        from enum import Enum

        class Color(Enum):
            RED = "red"

        snapshot = json_safe({"color": Color.RED, "inf": float("inf")})
        self.assertEqual(snapshot["color"], "red")
        self.assertEqual(snapshot["inf"], "inf")

    def test_cycle_and_dataclass(self):
        from dataclasses import dataclass

        @dataclass
        class Point:
            x: int

        value = {"point": Point(1)}
        value["self"] = value
        snapshot = json_safe(value)
        self.assertEqual(snapshot["point"], {"x": 1})
        self.assertEqual(snapshot["self"], {"__ram_a_type__": "cycle"})

    def test_model_dump_fallback_when_typed_mode_fails(self):
        class Model:
            def model_dump(self, mode=None):
                if mode == "json":
                    raise ValueError("no json mode")
                return {"ok": 1}

        self.assertEqual(json_safe(Model()), {"ok": 1})

    def test_unsupported_and_unserializable_values(self):
        self.assertEqual(json_safe(object())["__ram_a_type__"], "unsupported")

        from collections.abc import Mapping

        class BrokenMapping(Mapping):
            def __getitem__(self, key):
                raise KeyError(key)

            def __iter__(self):
                raise RuntimeError("boom")

            def __len__(self):
                return 0

        self.assertEqual(json_safe(BrokenMapping())["__ram_a_type__"], "unserializable")

    def test_json_dump_failure_returns_marker(self):
        real_dumps = json.dumps
        calls = {"n": 0}

        def flaky(*args, **kwargs):
            calls["n"] += 1
            if calls["n"] == 1:
                raise ValueError("cannot encode")
            return real_dumps(*args, **kwargs)

        with patch("ram_a_middleware.sdk.serialization.json.dumps", side_effect=flaky):
            snapshot = json_safe({"a": 1})
        self.assertEqual(snapshot, {"__ram_a_type__": "unserializable"})

    def test_truncation_keeps_marker_then_empties_for_tiny_limit(self):
        marker = json_safe({"a": "x" * 100}, max_bytes=50)
        self.assertTrue(marker["truncated"])
        self.assertIn("original_bytes", marker)
        self.assertEqual(json_safe({"a": "x" * 100}, max_bytes=5), {})


class TrafficLogTests(unittest.TestCase):
    KEYS = ("RAM_A_TRAFFIC_LOG", "RAM_A_TRAFFIC_MAX_BYTES", "RAM_A_TRAFFIC_STDERR")

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.path = Path(self.tmp.name) / "traffic.jsonl"
        self._saved = {key: os.environ.pop(key, None) for key in self.KEYS}
        self._reset()

    def tearDown(self):
        self._reset()
        for key, value in self._saved.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
        self.tmp.cleanup()

    @staticmethod
    def _reset():
        logger = logging.getLogger(traffic_log._LOGGER_NAME)
        for handler in list(logger.handlers):
            logger.removeHandler(handler)
            handler.close()
        traffic_log._logger = None
        traffic_log._path = None
        traffic_log._max_bytes = 65536
        traffic_log._stderr = False

    @staticmethod
    def _read(path: Path) -> list[dict]:
        if not path.exists():
            return []
        return [
            json.loads(line)
            for line in path.read_text(encoding="utf-8").splitlines()
            if line
        ]

    def test_disabled_by_default(self):
        self.assertFalse(traffic_log.enabled())
        traffic_log.note("n", a=1)
        traffic_log.request("http://daemon", {"type": "turn_start"})
        traffic_log.response("turn_start", "e1", None)
        self.assertFalse(self.path.exists())

    def test_writes_request_response_and_note(self):
        os.environ["RAM_A_TRAFFIC_LOG"] = str(self.path)
        self.assertTrue(traffic_log.enabled())
        traffic_log.request("http://daemon", {"type": "turn_start"})
        traffic_log.response(
            "turn_start", "e1",
            SimpleNamespace(event_id="e1", ok=True, status="success",
                            error_code=None, error=None),
        )
        traffic_log.note("model_request", session_id="s")
        records = self._read(self.path)
        self.assertEqual([record["dir"] for record in records],
                         ["request", "response", "deepagents"])
        self.assertEqual(records[0]["body"], {"type": "turn_start"})

    def test_truncates_large_records(self):
        os.environ["RAM_A_TRAFFIC_LOG"] = str(self.path)
        os.environ["RAM_A_TRAFFIC_MAX_BYTES"] = "10"
        traffic_log.note("big", blob="x" * 100)
        (record,) = self._read(self.path)
        self.assertTrue(record["truncated"])
        self.assertIn("preview", record)

    def test_invalid_max_bytes_falls_back(self):
        os.environ["RAM_A_TRAFFIC_LOG"] = str(self.path)
        os.environ["RAM_A_TRAFFIC_MAX_BYTES"] = "not-an-int"
        traffic_log.note("n", v=1)
        (record,) = self._read(self.path)
        self.assertNotIn("truncated", record)

    def test_missing_directory_stays_disabled(self):
        target = Path(self.tmp.name) / "missing" / "traffic.jsonl"
        os.environ["RAM_A_TRAFFIC_LOG"] = str(target)
        traffic_log.note("n", v=1)
        self.assertIsNone(traffic_log._logger)
        self.assertFalse(target.parent.exists())

    def test_configure_is_idempotent_for_same_path(self):
        os.environ["RAM_A_TRAFFIC_LOG"] = str(self.path)
        traffic_log._configure()
        traffic_log._configure()
        handlers = [
            handler
            for handler in logging.getLogger(traffic_log._LOGGER_NAME).handlers
            if getattr(handler, "_ram_a_traffic_path", None) == str(self.path.resolve())
        ]
        self.assertEqual(len(handlers), 1)

    def test_switching_path_reconfigures(self):
        second = Path(self.tmp.name) / "second.jsonl"
        os.environ["RAM_A_TRAFFIC_LOG"] = str(self.path)
        traffic_log.note("one")
        os.environ["RAM_A_TRAFFIC_LOG"] = str(second)
        traffic_log.note("two")
        records = self._read(second)
        self.assertEqual(len(records), 1)
        self.assertEqual(records[0]["type"], "two")

    def test_stderr_mirror(self):
        os.environ["RAM_A_TRAFFIC_LOG"] = str(self.path)
        os.environ["RAM_A_TRAFFIC_STDERR"] = "1"
        buffer = io.StringIO()
        with redirect_stderr(buffer):
            traffic_log.note("mirror", v=1)
        self.assertIn("mirror", buffer.getvalue())

    def test_logging_failure_is_swallowed(self):
        class Broken:
            def info(self, *_args, **_kwargs):
                raise RuntimeError("disk full")

        os.environ["RAM_A_TRAFFIC_LOG"] = "placeholder"
        traffic_log._logger = Broken()
        traffic_log._path = "placeholder"
        traffic_log._stderr = False
        traffic_log._record({"k": "v"})  # must not raise

    def test_configure_without_path_is_noop(self):
        traffic_log._configure()
        self.assertIsNone(traffic_log._logger)

    def test_wrapper_failures_are_swallowed(self):
        os.environ["RAM_A_TRAFFIC_LOG"] = str(self.path)
        result = SimpleNamespace(event_id="e", ok=True, status="success",
                                 error_code=None, error=None)
        with patch.object(traffic_log, "_record", side_effect=RuntimeError("boom")):
            traffic_log.note("n")
            traffic_log.request("http://daemon", {})
            traffic_log.response("turn_start", "e", result)


if __name__ == "__main__":
    unittest.main()
