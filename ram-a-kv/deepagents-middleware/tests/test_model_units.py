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

"""Unit coverage for the deepagents model adapters and the KV middleware hooks.

Covers token/reasoning extraction, the streaming timing mixin, provider KV
preservation, actrail capture construction and the session/validation branches
that the E2E suites do not reach.
"""
from __future__ import annotations

import asyncio
import json
import logging
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

TESTS_DIR = Path(__file__).resolve().parent
for _entry in (str(TESTS_DIR.parent / "src"), str(TESTS_DIR)):
    if _entry not in sys.path:
        sys.path.insert(0, _entry)

import httpx
from langchain_core.language_models.chat_models import BaseChatModel
from langchain_core.messages import AIMessage, AIMessageChunk, HumanMessage
from langchain_core.outputs import ChatGeneration, ChatGenerationChunk, ChatResult

from ram_a_middleware.deepagents import model as model_mod
from ram_a_middleware.deepagents.middleware import AsyncRamAKvMiddleware, RamAKvMiddleware
from ram_a_middleware.deepagents.model import (
    _KvResponseChatOpenAI,
    _KvStreamTimingMixin,
    _cached_tokens_from_message,
    _deep_cached_tokens,
    _extract_reasoning,
    _usage_from_message,
    cache_hashes_from_response,
    model_request_id,
    preserve_kv_response,
    stream_timing_from_response,
    stream_usage_from_response,
)
from ram_a_middleware.sdk import AsyncRamAClient, RamAClient, traffic_log
from ram_a_middleware.sdk.events import AgentEvent, EventResult


def ai(content="hi", *, metadata=None, usage=None) -> AIMessage:
    return AIMessage(
        content=content, response_metadata=metadata or {}, usage_metadata=usage
    )


def raw_ai(content="hi", *, metadata=None, usage=None) -> AIMessage:
    """Bypass usage_metadata validation to exercise legacy alias shapes."""
    return AIMessage.model_construct(
        content=content,
        response_metadata=metadata or {},
        usage_metadata=usage,
        type="ai",
    )


def chunk(content="", *, usage=None, generation_info=None) -> ChatGenerationChunk:
    return ChatGenerationChunk(
        message=AIMessageChunk(content=content, usage_metadata=usage),
        generation_info=generation_info,
    )


class TokenExtractionTests(unittest.TestCase):
    def test_deep_cached_tokens_walks_nested_structures(self):
        self.assertEqual(_deep_cached_tokens({"cache_read": 3}), 3)
        self.assertEqual(_deep_cached_tokens([{"x": [{"cached_tokens": 4.0}]}]), 4)
        self.assertIsNone(_deep_cached_tokens("nope"))
        self.assertIsNone(_deep_cached_tokens({"x": 1}))

    def test_cached_tokens_prefers_usage_metadata_then_raw(self):
        message = ai(
            metadata={"usage": {"cached_tokens": 2}},
            usage={"input_tokens": 1, "output_tokens": 1, "total_tokens": 1,
                   "cache_read": 5},
        )
        self.assertEqual(_cached_tokens_from_message(message), 5)
        message = ai(metadata={"usage": {"prompt_tokens_details": {"cached_tokens": 4}}})
        self.assertEqual(_cached_tokens_from_message(message), 4)
        self.assertIsNone(_cached_tokens_from_message(ai()))

    def test_extract_reasoning(self):
        self.assertIsNone(_extract_reasoning("plain"))
        content = [
            {"type": "reasoning", "reasoning": "a"},
            {"type": "text", "text": "b"},
            {"type": "reasoning", "text": "c"},
            {"type": "reasoning"},
        ]
        self.assertEqual(_extract_reasoning(content), "a\nc")
        self.assertIsNone(_extract_reasoning([{"type": "text", "text": "b"}]))
        self.assertIsNone(_extract_reasoning(123))
        self.assertIsNone(_extract_reasoning(["not-a-mapping"]))

    def test_usage_metadata_aliases_and_raw_fallback(self):
        self.assertEqual(
            _usage_from_message(
                raw_ai(usage={"prompt_tokens": 5, "completion_tokens": 2})
            ),
            {"input_tokens": 5, "output_tokens": 2},
        )
        self.assertEqual(
            _usage_from_message(
                ai(metadata={"usage": {"prompt_tokens": 7, "completion_tokens": 3}})
            ),
            {"input_tokens": 7, "output_tokens": 3},
        )
        self.assertIsNone(_usage_from_message(raw_ai(usage={"input_tokens": 1})))
        self.assertIsNone(_usage_from_message(ai(metadata={"usage": "bad"})))
        usage = _usage_from_message(
            ai(
                usage={"input_tokens": 5, "output_tokens": 2, "total_tokens": 7},
                metadata={"usage": {"cached_tokens": 1}},
            )
        )
        self.assertEqual(usage, {"input_tokens": 5, "output_tokens": 2, "cached_tokens": 1})


class _NativeBase:
    model_provider = "test"
    model_name = "native"

    def __init__(self, chunks=(), fail_stream=False, fail_after_chunk=False):
        self.chunks = list(chunks)
        self.fail_stream = fail_stream
        self.fail_after_chunk = fail_after_chunk

    def _generate(self, messages, stop=None, run_manager=None, **kwargs):
        return ChatResult(
            generations=[ChatGeneration(message=AIMessageChunk(content="native"))]
        )

    async def _agenerate(self, messages, stop=None, run_manager=None, **kwargs):
        return ChatResult(
            generations=[ChatGeneration(message=AIMessageChunk(content="native-async"))]
        )

    def _stream(self, messages, stop=None, run_manager=None, **kwargs):
        if self.fail_stream:
            raise NotImplementedError
        for item in self.chunks:
            yield item
        if self.fail_after_chunk:
            raise NotImplementedError

    async def _astream(self, messages, stop=None, run_manager=None, **kwargs):
        if self.fail_stream:
            raise NotImplementedError
        for item in self.chunks:
            yield item
        if self.fail_after_chunk:
            raise NotImplementedError


class _TimedDummy(_KvStreamTimingMixin, _NativeBase):
    pass


class StreamTimingMixinTests(unittest.TestCase):
    def test_generate_aggregates_stream(self):
        dummy = _TimedDummy(chunks=[chunk("a")])
        result = dummy._generate([HumanMessage(content="hi")])
        self.assertEqual(result.generations[0].message.content, "a")
        timing = result.llm_output["ram_a_timing"]
        self.assertIsNotNone(timing["ttft_ms"])
        self.assertGreaterEqual(timing["total_time"], timing["ttft_ms"])
        self.assertNotIn("ram_a_usage", result.llm_output)

    def test_generate_falls_back_when_stream_unavailable(self):
        result = _TimedDummy(fail_stream=True)._generate([HumanMessage(content="hi")])
        self.assertEqual(result.generations[0].message.content, "native")

    def test_generate_falls_back_after_partial_chunk(self):
        dummy = _TimedDummy(chunks=[chunk("a")], fail_after_chunk=True)
        result = dummy._generate([HumanMessage(content="hi")])
        self.assertEqual(result.generations[0].message.content, "native")

    def test_agenerate_falls_back_after_partial_chunk(self):
        async def run():
            dummy = _TimedDummy(chunks=[chunk("a")], fail_after_chunk=True)
            return await dummy._agenerate([HumanMessage(content="hi")])

        result = asyncio.run(run())
        self.assertEqual(result.generations[0].message.content, "native-async")

    def test_agenerate_aggregates_and_falls_back(self):
        async def run(dummy):
            return await dummy._agenerate([HumanMessage(content="hi")])

        result = asyncio.run(run(_TimedDummy(chunks=[chunk("a")])))
        self.assertEqual(result.generations[0].message.content, "a")
        self.assertIn("ram_a_timing", result.llm_output)
        result = asyncio.run(run(_TimedDummy(fail_stream=True)))
        self.assertEqual(result.generations[0].message.content, "native-async")

    def test_stream_stamps_first_and_last_chunks(self):
        dummy = _TimedDummy(
            chunks=[
                chunk("a"),
                chunk("b", usage={"input_tokens": 1, "output_tokens": 2,
                                  "total_tokens": 3}),
            ]
        )
        stamped = list(dummy._stream([HumanMessage(content="hi")]))
        self.assertEqual(len(stamped), 2)
        self.assertNotIn("total_time", stamped[0].generation_info["ram_a_timing"])
        last = stamped[-1].generation_info
        self.assertIn("total_time", last["ram_a_timing"])
        self.assertEqual(last["ram_a_usage"], {"input_tokens": 1, "output_tokens": 2})

    def test_stream_falls_back_to_generate(self):
        stamped = list(_TimedDummy(fail_stream=True)._stream([HumanMessage(content="hi")]))
        self.assertEqual(len(stamped), 1)
        self.assertEqual(stamped[0].message.content, "native")
        self.assertIn("total_time", stamped[0].generation_info["ram_a_timing"])
        self.assertNotIn("ttft_ms", stamped[0].generation_info["ram_a_timing"])

    def test_stream_reraises_after_a_chunk(self):
        dummy = _TimedDummy(chunks=[chunk("a")], fail_after_chunk=True)
        with self.assertRaises(NotImplementedError):
            list(dummy._stream([HumanMessage(content="hi")]))

    def test_astream_variants(self):
        async def collect(dummy):
            return [item async for item in dummy._astream([HumanMessage(content="hi")])]

        stamped = asyncio.run(collect(_TimedDummy(chunks=[chunk("a"), chunk("b")])))
        self.assertEqual(len(stamped), 2)
        self.assertIn("total_time", stamped[-1].generation_info["ram_a_timing"])
        fallback = asyncio.run(collect(_TimedDummy(fail_stream=True)))
        self.assertEqual(fallback[0].message.content, "native-async")
        with self.assertRaises(NotImplementedError):
            asyncio.run(
                collect(_TimedDummy(chunks=[chunk("a")], fail_after_chunk=True))
            )

    def test_timed_chat_result_handles_missing_message(self):
        result = _TimedDummy()._timed_chat_result(
            None, chunk("x", generation_info={"finish_reason": "stop"}), 1, 2
        )
        generation = result.generations[0]
        self.assertEqual(generation.message.content, "")
        self.assertEqual(generation.generation_info, {"finish_reason": "stop"})
        self.assertEqual(
            result.llm_output["ram_a_timing"], {"ttft_ms": 1, "total_time": 2}
        )

    def test_stamp_chunk_copies_kv_transfer_params(self):
        class ProviderChunk(AIMessageChunk):
            kv_transfer_params: dict

        message = ProviderChunk(
            content="x", kv_transfer_params={"hash_keys": ["a"]}
        )
        stamped = _TimedDummy()._stamp_chunk(
            ChatGenerationChunk(message=message), None, None
        )
        self.assertEqual(
            stamped.message.response_metadata["kv_transfer_params"],
            {"hash_keys": ["a"]},
        )


class ChatOpenAIOverrideTests(unittest.TestCase):
    def setUp(self):
        self.model = _KvResponseChatOpenAI(model="m", api_key="k")

    def test_create_chat_result_keeps_top_level_transfer(self):
        native = ChatResult(generations=[ChatGeneration(message=AIMessage(content="hi"))])
        response = {"kv_transfer_params": {"hash_keys": ["a"]}, "metrics": {}}
        with patch.object(model_mod.ChatOpenAI, "_create_chat_result", return_value=native):
            result = self.model._create_chat_result(response)
        self.assertEqual(
            result.generations[0].message.response_metadata["kv_transfer_params"],
            {"hash_keys": ["a"]},
        )

    def test_convert_chunk_copies_fields_and_handles_none(self):
        generation = ChatGenerationChunk(message=AIMessageChunk(content=""))
        data = {"kv_transfer_params": {"hash_keys": ["a"]}, "metrics": {"t": 1}}
        with patch.object(
            model_mod.ChatOpenAI, "_convert_chunk_to_generation_chunk",
            return_value=generation,
        ):
            converted = self.model._convert_chunk_to_generation_chunk(
                data, AIMessageChunk, None
            )
        self.assertEqual(
            converted.message.response_metadata["kv_transfer_params"],
            {"hash_keys": ["a"]},
        )
        self.assertEqual(converted.message.response_metadata["metrics"], {"t": 1})
        with patch.object(
            model_mod.ChatOpenAI, "_convert_chunk_to_generation_chunk", return_value=None
        ):
            self.assertIsNone(
                self.model._convert_chunk_to_generation_chunk({}, AIMessageChunk, None)
            )


class PreserveKvResponseTests(unittest.TestCase):
    @staticmethod
    def _request(model):
        captured = {}

        def override(**kwargs):
            captured.update(kwargs)
            return captured

        return SimpleNamespace(model=model, override=override)

    def test_chat_openai_is_copied_and_stream_usage_enabled(self):
        from langchain_openai import ChatOpenAI

        result = preserve_kv_response(self._request(ChatOpenAI(model="m", api_key="k")))
        self.assertIsInstance(result["model"], _KvResponseChatOpenAI)
        self.assertTrue(result["model"].stream_usage)

    def test_already_timed_model_is_reused(self):
        timed = _KvResponseChatOpenAI(model="m", api_key="k")
        self.assertIs(preserve_kv_response(self._request(timed))["model"], timed)

    def test_other_chat_model_gets_timed_subclass(self):
        class Other(BaseChatModel):
            @property
            def _llm_type(self):
                return "other"

            def _generate(self, messages, stop=None, run_manager=None, **kwargs):
                return ChatResult(
                    generations=[ChatGeneration(message=AIMessage(content="x"))]
                )

        base = Other()
        result = preserve_kv_response(self._request(base))
        model = result["model"]
        self.assertIsInstance(model, _KvStreamTimingMixin)
        self.assertTrue(type(model).__name__.startswith("_KvTimed"))
        self.assertIsNot(model, base)

    def test_other_model_with_stream_usage_field_enables_it(self):
        class WithUsage(BaseChatModel):
            stream_usage: bool | None = None

            @property
            def _llm_type(self):
                return "with-usage"

            def _generate(self, messages, stop=None, run_manager=None, **kwargs):
                return ChatResult(
                    generations=[ChatGeneration(message=AIMessage(content="x"))]
                )

        result = preserve_kv_response(self._request(WithUsage()))
        self.assertTrue(result["model"].stream_usage)


class ResponseReaderTests(unittest.TestCase):
    def test_model_request_id_sources(self):
        self.assertEqual(
            model_request_id(
                SimpleNamespace(
                    model_settings={"extra_body": {"request_id": "r1"}},
                    model=SimpleNamespace(),
                )
            ),
            "r1",
        )
        self.assertEqual(
            model_request_id(
                SimpleNamespace(
                    model_settings={"request_id": "r2"},
                    model=SimpleNamespace(extra_body={"request_id": "r3"}),
                )
            ),
            "r3",
        )
        self.assertEqual(
            model_request_id(
                SimpleNamespace(
                    model_settings={"request_id": "r2"}, model=SimpleNamespace()
                )
            ),
            "r2",
        )
        self.assertIsNone(
            model_request_id(
                SimpleNamespace(model_settings=None, model=SimpleNamespace())
            )
        )
        self.assertIsNone(
            model_request_id(
                SimpleNamespace(
                    model_settings={"request_id": "  "}, model=SimpleNamespace()
                )
            )
        )

    def test_cache_hashes_sources(self):
        response = SimpleNamespace(
            structured_response={"kv_transfer_params": {"hash_keys": ["a"]}}, result=[]
        )
        self.assertEqual(cache_hashes_from_response(None, response), ["a"])
        response = SimpleNamespace(
            structured_response=[{"kv_transfer_params": {"hash_keys": ["c"]}}], result=[]
        )
        self.assertEqual(cache_hashes_from_response(None, response), ["c"])
        message = AIMessage(
            content="",
            response_metadata={"kv_transfer_params": {"hash_keys": ["b"]}},
        )
        response = SimpleNamespace(structured_response={}, result=[message])
        self.assertEqual(cache_hashes_from_response(None, response), ["b"])

    def test_cache_hashes_invalid_transfer_raises(self):
        response = SimpleNamespace(
            structured_response={"kv_transfer_params": ["bad"]}, result=[]
        )
        with self.assertRaises(ValueError):
            cache_hashes_from_response(None, response)

    def test_cache_hashes_absent(self):
        response = SimpleNamespace(structured_response={}, result=[])
        self.assertIsNone(cache_hashes_from_response(None, response))

    def test_stream_timing_validation(self):
        message = ai(metadata={"ram_a_timing": {"ttft_ms": 0, "total_time": -1}})
        self.assertEqual(
            stream_timing_from_response(SimpleNamespace(result=[message])), (None, None)
        )
        message = ai(metadata={"ram_a_timing": {"ttft_ms": 3, "total_time": 9}})
        self.assertEqual(
            stream_timing_from_response(SimpleNamespace(result=[message])), (3, 9)
        )
        self.assertEqual(
            stream_timing_from_response(SimpleNamespace(result=[ai()])), (None, None)
        )

    def test_stream_usage_prefers_stamp_then_raw(self):
        message = ai(
            metadata={
                "ram_a_usage": {
                    "input_tokens": 5,
                    "output_tokens": 2,
                    "cached_tokens": 1,
                }
            }
        )
        self.assertEqual(
            stream_usage_from_response(SimpleNamespace(result=[message])),
            {"input_tokens": 5, "output_tokens": 2, "cached_tokens": 1},
        )
        message = ai(usage={"input_tokens": 4, "output_tokens": 3, "total_tokens": 7})
        self.assertEqual(
            stream_usage_from_response(SimpleNamespace(result=[message])),
            {"input_tokens": 4, "output_tokens": 3},
        )
        message = ai(metadata={"ram_a_usage": {"input_tokens": 5}})
        self.assertIsNone(stream_usage_from_response(SimpleNamespace(result=[message])))


def ok_transport(events: list | None = None) -> httpx.MockTransport:
    def handler(request):
        if events is not None:
            events.append(json.loads(request.content))
        return httpx.Response(200, json={"ok": True, "data": {}})

    return httpx.MockTransport(handler)


def fresh_client(events: list | None = None) -> RamAClient:
    return RamAClient("http://daemon", timeout=0.5, transport=ok_transport(events))


def make_middleware(client=None, **kwargs) -> RamAKvMiddleware:
    return RamAKvMiddleware(client or fresh_client(), **kwargs)


def close_middleware(middleware: RamAKvMiddleware) -> None:
    middleware.client.close()
    asyncio.run(middleware.aclose())


def make_request(*, session="s", state=None, model=None, messages=None,
                 tools=None, system_message=None):
    from langchain.agents.middleware.types import ModelRequest
    from langgraph.runtime import Runtime

    return ModelRequest(
        model=model or _KvResponseChatOpenAI(model="m", api_key="k"),
        messages=messages or [HumanMessage(content="hi")],
        system_message=system_message,
        tools=tools or [],
        state=state if state is not None else {
            "_ram_a_session_id": session, "_ram_a_turn_id": "turn-1",
        },
        runtime=Runtime(context={"session_id": session} if session else {}),
    )


class SessionResolutionTests(unittest.TestCase):
    def test_session_from_context_mapping_and_attribute(self):
        middleware = make_middleware()
        try:
            self.assertEqual(
                middleware._session_id_from_runtime(
                    SimpleNamespace(context={"session_id": "abc"})
                ),
                "deepagents:abc",
            )
            self.assertEqual(
                middleware._session_id_from_runtime(
                    SimpleNamespace(context=SimpleNamespace(session_id="xyz"))
                ),
                "deepagents:xyz",
            )
        finally:
            close_middleware(middleware)

    def test_session_falls_back_to_thread_config(self):
        middleware = make_middleware()
        try:
            with patch(
                "langgraph.config.get_config",
                return_value={"configurable": {"thread_id": "th"}},
            ):
                self.assertEqual(
                    middleware._session_id_from_runtime(SimpleNamespace(context={})),
                    "deepagents:th",
                )
            with patch("langgraph.config.get_config", side_effect=RuntimeError):
                self.assertIsNone(
                    middleware._session_id_from_runtime(SimpleNamespace(context={}))
                )
        finally:
            close_middleware(middleware)

    def test_start_with_and_without_session(self):
        middleware = make_middleware()
        try:
            update, event = middleware._start({"messages": []}, SimpleNamespace(context={}))
            self.assertIsNone(event)
            self.assertIsNone(update["_ram_a_session_id"])
            self.assertEqual(update["_ram_a_turn_id"], "")

            update, event = middleware._start(
                {"messages": [HumanMessage(content="hi")]},
                SimpleNamespace(context={"session_id": "s"}),
            )
            self.assertEqual(update["_ram_a_session_id"], "deepagents:s")
            self.assertIsInstance(event, AgentEvent)
            self.assertEqual(event.payload, {"message_count": 1})
        finally:
            close_middleware(middleware)

    def test_before_agent_sync_and_async(self):
        events: list = []
        async_client = AsyncRamAClient(
            "http://daemon", timeout=0.5, transport=ok_transport(events)
        )
        middleware = make_middleware(fresh_client(events), async_client=async_client)
        try:
            update = middleware.before_agent(
                {"messages": []}, SimpleNamespace(context={"session_id": "s"})
            )
            self.assertIn("_ram_a_session_id", update)
            update = asyncio.run(
                middleware.abefore_agent(
                    {"messages": []}, SimpleNamespace(context={"session_id": "s"})
                )
            )
            self.assertIn("_ram_a_turn_id", update)
            self.assertEqual([event["type"] for event in events],
                             ["agent_event", "agent_event"])
        finally:
            close_middleware(middleware)
            asyncio.run(async_client.aclose())

    def test_response_max_bytes_validation(self):
        client = fresh_client()
        try:
            with self.assertRaises(ValueError):
                RamAKvMiddleware(client, response_max_bytes=1)
        finally:
            client.close()

    def test_observe_accepts_failures(self):
        RamAKvMiddleware._observe(
            EventResult(False, "degraded", "turn_start", "e", error_code="x"),
            "s",
            "r",
        )


class ContextAndResultTests(unittest.TestCase):
    def test_context_provider_mapping(self):
        middleware = make_middleware(context_provider=lambda request, ctx: {"a": 1})
        try:
            ctx = middleware._context(make_request(), "deepagents:s")
            self.assertEqual(ctx.context, {"a": 1})
        finally:
            close_middleware(middleware)

    def test_context_provider_rejects_non_mapping(self):
        middleware = make_middleware(context_provider=lambda request, ctx: 5)
        try:
            self.assertIsNone(middleware._context(make_request(), "s").context)
        finally:
            close_middleware(middleware)

    def test_context_provider_failure_is_swallowed(self):
        def boom(request, ctx):
            raise RuntimeError("boom")

        middleware = make_middleware(context_provider=boom)
        try:
            self.assertIsNone(middleware._context(make_request(), "s").context)
        finally:
            close_middleware(middleware)

    def test_result_drops_invalid_hashes(self):
        middleware = make_middleware(cache_identity_provider=lambda ctx, resp: ["x" * 101])
        try:
            response = SimpleNamespace(
                result=[AIMessage(content="hi", response_metadata={"id": "x"})]
            )
            result = middleware._result(
                SimpleNamespace(session_id="s", model_request_id="r"),
                response,
                time.perf_counter(),
            )
            self.assertIsNone(result.cache_hashes)
            self.assertEqual(result.response_metadata["messages"][0]["id"], "x")
        finally:
            close_middleware(middleware)

    def test_result_drops_provider_failure(self):
        def boom(ctx, response):
            raise RuntimeError("boom")

        middleware = make_middleware(cache_identity_provider=boom)
        try:
            response = SimpleNamespace(result=[AIMessage(content="hi")])
            result = middleware._result(
                SimpleNamespace(session_id="s", model_request_id="r"),
                response,
                time.perf_counter(),
            )
            self.assertIsNone(result.cache_hashes)
        finally:
            close_middleware(middleware)

    def test_result_capture_debug_includes_response(self):
        middleware = make_middleware(capture_debug=True)
        try:
            response = SimpleNamespace(result=[AIMessage(content="hi")])
            result = middleware._result(
                SimpleNamespace(session_id="s", model_request_id="r"),
                response,
                time.perf_counter(),
            )
            self.assertIsNotNone(result.response)
        finally:
            close_middleware(middleware)


class ActrailCaptureTests(unittest.TestCase):
    ctx = SimpleNamespace(model=None, model_request_id="r1")

    def test_disabled_and_missing_endpoint(self):
        middleware = make_middleware(actrail_enabled=False)
        try:
            self.assertIsNone(
                middleware._build_actrail_capture(make_request(), "s", self.ctx, None)
            )
        finally:
            close_middleware(middleware)
        middleware = make_middleware(actrail_enabled=True, actrail_endpoint_key="chat")
        middleware.actrail_endpoint_key = ""
        try:
            self.assertIsNone(
                middleware._build_actrail_capture(make_request(), "s", self.ctx, None)
            )
        finally:
            close_middleware(middleware)

    def test_partial_usage_and_timing(self):
        middleware = make_middleware(actrail_enabled=True, actrail_endpoint_key="chat")
        try:
            capture = middleware._build_actrail_capture(
                make_request(), "s", self.ctx, None,
                usage={"input_tokens": 5}, timing=(None, 9),
            )
            self.assertEqual(
                capture["payload"]["_actrail_response_usage"],
                {"prompt_tokens": 5, "total_ms": 9},
            )
            self.assertIn("agent_key", capture)
        finally:
            close_middleware(middleware)

    def test_model_name_fallbacks(self):
        class NoName:
            model_name = None

        middleware = make_middleware(
            actrail_enabled=True, actrail_endpoint_key="chat",
            actrail_model_deployment_key="dep",
        )
        try:
            capture = middleware._build_actrail_capture(
                make_request(model=NoName()), "s", self.ctx, None
            )
            self.assertEqual(capture["payload"]["model"], "dep")
        finally:
            close_middleware(middleware)
        middleware = make_middleware(actrail_enabled=True, actrail_endpoint_key="chat")
        try:
            capture = middleware._build_actrail_capture(
                make_request(model=NoName()), "s", self.ctx, None
            )
            self.assertEqual(capture["payload"]["model"], "NoName")
        finally:
            close_middleware(middleware)

    def test_oversized_and_failure_paths(self):
        middleware = make_middleware(actrail_enabled=True, actrail_endpoint_key="chat")
        try:
            with patch.object(RamAKvMiddleware, "_actrail_oversized", return_value=True):
                self.assertIsNone(
                    middleware._build_actrail_capture(make_request(), "s", self.ctx, None)
                )
            with patch.object(
                middleware, "_build_openai_payload", side_effect=RuntimeError("boom")
            ):
                self.assertIsNone(
                    middleware._build_actrail_capture(make_request(), "s", self.ctx, None)
                )
        finally:
            close_middleware(middleware)

    def test_response_extra(self):
        middleware = make_middleware()
        try:
            message = AIMessage(
                content=[{"type": "reasoning", "reasoning": "x" * 20000}],
                response_metadata={"finish_reason": "stop", "model_name": "m"},
                usage_metadata={"input_tokens": 1, "output_tokens": 1,
                                "total_tokens": 7},
            )
            extra = middleware._response_extra(SimpleNamespace(result=[message]))
            self.assertEqual(extra["finish_reason"], "stop")
            self.assertEqual(extra["total_tokens"], 7)
            self.assertEqual(extra["model_name"], "m")
            self.assertTrue(extra["reasoning"].endswith("…[truncated]"))
            self.assertEqual(middleware._response_extra(None), {})
            self.assertEqual(
                middleware._response_extra(SimpleNamespace(result=None)), {}
            )
            self.assertEqual(
                middleware._response_extra(SimpleNamespace(result=[])), {}
            )
        finally:
            close_middleware(middleware)

    def test_openai_payload_handles_non_string_content(self):
        middleware = make_middleware()
        try:
            request = SimpleNamespace(
                messages=[
                    SimpleNamespace(type="human", content=[{"type": "text", "text": "hi"}])
                ],
                tools=[{"type": "function", "function": {"name": "f"}}],
            )
            payload = middleware._build_openai_payload(request, "m")
            self.assertEqual(payload["messages"][0]["role"], "human")
            self.assertIn("tools", payload)
        finally:
            close_middleware(middleware)

    def test_openai_payload_swallows_failures(self):
        class BadMessages:
            def __iter__(self):
                raise RuntimeError("boom")

        middleware = make_middleware()
        try:
            payload = middleware._build_openai_payload(
                SimpleNamespace(messages=BadMessages(), tools=None), "m"
            )
            self.assertEqual(payload["messages"], [])
        finally:
            close_middleware(middleware)

    def test_actrail_bytes_and_oversized(self):
        middleware = make_middleware()
        try:
            self.assertEqual(middleware._actrail_bytes({"a": "b"}), len('{"a": "b"}'))
            self.assertFalse(middleware._actrail_oversized({"a": "b"}))
        finally:
            close_middleware(middleware)


class ModelRequestLogTests(unittest.TestCase):
    KEYS = ("RAM_A_TRAFFIC_LOG",)

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.path = Path(self.tmp.name) / "traffic.jsonl"
        self._saved = {key: os.environ.pop(key, None) for key in self.KEYS}
        logger = logging.getLogger(traffic_log._LOGGER_NAME)
        for handler in list(logger.handlers):
            logger.removeHandler(handler)
            handler.close()
        traffic_log._logger = None
        traffic_log._path = None

    def tearDown(self):
        logger = logging.getLogger(traffic_log._LOGGER_NAME)
        for handler in list(logger.handlers):
            logger.removeHandler(handler)
            handler.close()
        traffic_log._logger = None
        traffic_log._path = None
        for key, value in self._saved.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
        self.tmp.cleanup()

    def test_request_and_response_logging(self):
        os.environ["RAM_A_TRAFFIC_LOG"] = str(self.path)
        middleware = make_middleware()
        try:
            ctx = SimpleNamespace(model_request_id="r", model="m")
            middleware._log_model_request("s", ctx, make_request())
            middleware._log_model_response(
                "s", ctx,
                SimpleNamespace(result=[AIMessage(content="hi", response_metadata={"id": "x"})]),
            )
        finally:
            close_middleware(middleware)
        records = [
            json.loads(line)
            for line in self.path.read_text(encoding="utf-8").splitlines()
            if line
        ]
        self.assertEqual([record["type"] for record in records],
                         ["model_request", "model_response"])
        self.assertTrue(records[1]["messages"][0]["has_kv_transfer_params"] is False)

    def test_logging_swallows_unserializable_messages(self):
        os.environ["RAM_A_TRAFFIC_LOG"] = str(self.path)
        middleware = make_middleware()
        try:
            class BadMessages:
                def __iter__(self):
                    raise RuntimeError("boom")

            class BadResponse:
                @property
                def result(self):
                    raise RuntimeError("boom")

            ctx = SimpleNamespace(model_request_id="r", model="m")
            middleware._log_model_request(
                "s", ctx, SimpleNamespace(messages=BadMessages(), model_settings=None)
            )
            middleware._log_model_response("s", ctx, BadResponse())
        finally:
            close_middleware(middleware)
        records = [
            json.loads(line)
            for line in self.path.read_text(encoding="utf-8").splitlines()
            if line
        ]
        self.assertEqual(len(records), 2)
        self.assertIsNone(records[0]["messages"])
        self.assertIsNone(records[1]["messages"])

    def test_logging_disabled_is_noop(self):
        middleware = make_middleware()
        try:
            ctx = SimpleNamespace(model_request_id="r", model="m")
            middleware._log_model_request("s", ctx, make_request())
            middleware._log_model_response("s", ctx, SimpleNamespace(result=[]))
        finally:
            close_middleware(middleware)
        self.assertFalse(self.path.exists())


class PrefetchAndWrapTests(unittest.TestCase):
    def test_prefetch_route_builds_openai_shape(self):
        from langchain_core.messages import SystemMessage

        middleware = make_middleware()
        try:
            request = make_request(
                system_message=SystemMessage(content="sys"),
                tools=[{"type": "function", "function": {"name": "f"}}],
            )
            messages, tools = middleware._prefetch_route(request)
            self.assertEqual(messages[0]["role"], "system")
            self.assertEqual(tools, [{"type": "function", "function": {"name": "f"}}])
        finally:
            close_middleware(middleware)

    def test_prefetch_route_swallows_failures(self):
        middleware = make_middleware()
        try:
            with patch(
                "langchain_core.messages.convert_to_openai_messages",
                side_effect=RuntimeError("boom"),
            ):
                self.assertEqual(middleware._prefetch_route(make_request()), (None, None))
        finally:
            close_middleware(middleware)

    def test_wrap_model_call_without_session_skips_events(self):
        events: list = []
        middleware = make_middleware(fresh_client(events))
        try:
            request = make_request(session=None, state={})
            with patch("langgraph.config.get_config", side_effect=RuntimeError):
                response = middleware.wrap_model_call(
                    request, lambda req: AIMessage(content="direct")
                )
            self.assertEqual(response.content, "direct")
            self.assertEqual(events, [])
        finally:
            close_middleware(middleware)

    def test_wrap_model_call_sends_turn_start_and_end(self):
        events: list = []
        middleware = make_middleware(fresh_client(events))
        try:
            def handler(_request):
                return SimpleNamespace(
                    result=[AIMessage(content="hi", response_metadata={"id": "x"})]
                )

            middleware.wrap_model_call(make_request(), handler)
            self.assertEqual([event["type"] for event in events],
                             ["turn_start", "turn_end"])
        finally:
            close_middleware(middleware)

    def test_awrap_model_call_without_session(self):
        async def handler(_request):
            return AIMessage(content="direct")

        async_client = AsyncRamAClient(
            "http://daemon", timeout=0.5, transport=ok_transport()
        )
        middleware = make_middleware(fresh_client(), async_client=async_client)
        try:
            request = make_request(session=None, state={})
            with patch("langgraph.config.get_config", side_effect=RuntimeError):
                response = asyncio.run(middleware.awrap_model_call(request, handler))
        finally:
            middleware.client.close()
            asyncio.run(middleware.aclose())
        self.assertEqual(response.content, "direct")

    def test_awrap_model_call_sends_events(self):
        events: list = []

        async def handler(_request):
            return SimpleNamespace(
                result=[AIMessage(content="hi", response_metadata={"id": "x"})]
            )

        async def run(middleware):
            return await middleware.awrap_model_call(make_request(), handler)

        async_client = AsyncRamAClient(
            "http://daemon", timeout=0.5, transport=ok_transport(events)
        )
        middleware = make_middleware(fresh_client(), async_client=async_client)
        try:
            asyncio.run(run(middleware))
        finally:
            middleware.client.close()
            asyncio.run(middleware.aclose())
        self.assertEqual([event["type"] for event in events],
                         ["turn_start", "turn_end"])

    def test_async_middleware_wraps_async_client(self):
        async_client = AsyncRamAClient(
            "http://daemon", timeout=0.5, retries=1, transport=ok_transport()
        )
        middleware = AsyncRamAKvMiddleware(
            async_client, actrail_enabled=True, actrail_endpoint_key="chat"
        )
        try:
            self.assertIs(middleware.async_client, async_client)
            self.assertFalse(middleware._owns_async_client)
            asyncio.run(middleware.aclose())  # borrowed client: no close
        finally:
            middleware.client.close()


if __name__ == "__main__":
    unittest.main()
