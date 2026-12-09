# Introduction to ram-a-kv

## Product Overview

ram-a-kv is a **KV cache coordination daemon** for multi-turn AI Agent inference scenarios. It provides semantic-aware KV cache lifecycle management for inference services running on Ascend neural processing units (NPUs).

In an Agent workflow, every inference turn depends on the intermediate results of previous turns. Existing KV cache systems (such as LMCache-Ascend) act as **passive cache-store managers**—they manage the cache solely by a least recently used (LRU) policy and have no awareness of Agent context semantics. Under multi-tenant pressure, hot KV cache chunks are evicted to slower storage, causing the time to first token (TTFT) to spike from the millisecond range to the second range.

Acting as a **semantic brain**, ram-a-kv maps Agent context to KV cache chunks, predicts reuse relationships, and **proactively** orchestrates prefetch / evict / demotion before the next inference turn—pushing TTFT back down to the millisecond range and reducing both the latency and compute cost of multi-turn inference.

## Supported Platforms

- **Operating system**: openEuler 26.09 or later (x86_64 / aarch64)
- **Runtime dependency**: the LMCache-Ascend service (acting as the KV cache backend and providing HTTP endpoints)
- **Compute foundation**: Ascend NPUs (with the CANN driver)

## Working Mode

ram-a-kv runs as a daemon. It receives inference lifecycle events through an HTTP API, maintains a per-session KV cache map and a global reference count, and uses them to orchestrate prefetch / evict operations against the backend.

| Layer | Description |
|---|---|
| **Event ingestion** | The host Agent reports events to the daemon at key points of an inference turn. |
| **State management** | The daemon maintains each session's chunk map and global reference count; state is kept in memory by default, with optional SQLite persistence. |
| **Backend orchestration** | Based on events and the reference count, the daemon sends prefetch / evict / query requests to the LMCache-Ascend backend. |

Regardless of which host Agent is used, the event contract, state model, and backend orchestration logic remain consistent.

## Features

- **Event-driven**: nine events cover the complete lifecycle of an inference turn (`turn_start` / `turn_end` / `snapshot_restore` / `session_map` / `session_close` / `session_suspend` / `session_fork` / `session_fork_end` / `health`)
- **Reference-count safety**: chunks shared across sessions are protected by a global reference count (refcount), preventing any single session from evicting them prematurely
- **Persistence and restart recovery (optional)**: in builds with `--features sqlite`, SQLite stores the session map, and the daemon automatically traverses and restores all session states and the reference count after a restart; in the default build, session state is kept in memory only and is cleared on restart
- **Secure authentication**: when listening on a non-loopback address, Bearer token authentication is mandatory to prevent unauthorized access
