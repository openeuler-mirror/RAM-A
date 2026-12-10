# User Guide

## Quick Start

Start the daemon (make sure the LMCache-Ascend backend is already running at the address configured by `lmcache_url`):

```bash
RAM_A_KV_CONFIG=/etc/ram-a-kv/config.toml ram-a-kv
```

In a separate terminal, walk through a typical session round trip:

```bash
# ram-a-kv daemon address (corresponds to the listen_addr config item)
URL=http://127.0.0.1:6998/event

# health check
curl -s -X POST $URL -H 'Content-Type: application/json' \
  -d '{"type":"health"}' | jq

# new session: turn_start (empty map, prefetch_count=0)
curl -s -X POST $URL -H 'Content-Type: application/json' \
  -d '{"type":"turn_start","session_id":"s1"}' | jq

# turn_end: report this turn's chunk_hashes
curl -s -X POST $URL -H 'Content-Type: application/json' \
  -d '{"type":"turn_end","session_id":"s1","kv_transfer_params":{"chunk_hashes":["h-a","h-b","h-c"]}}' | jq

# query the current map
curl -s -X POST $URL -H 'Content-Type: application/json' \
  -d '{"type":"session_map","session_id":"s1"}' | jq
# -> data.chunk_hashes = ["h-a","h-b","h-c"]

# close the session (release references, evict chunks with refcount=0)
curl -s -X POST $URL -H 'Content-Type: application/json' \
  -d '{"type":"session_close","session_id":"s1"}' | jq
```

## HTTP API

The daemon exposes a single route: `POST /event`. The request body is JSON and must include the `type` field. Responses use a unified `EventResponse` format:

```json
{ "ok": true,  "type": "turn_end", "data": { ... } }
{ "ok": false, "type": "turn_end", "error": "..." }
```

### Meta-Event `list_events`

A `POST /event` with `{"type":"list_events"}` returns all registered events together with their `description` / `required` / `optional` fields, allowing clients to discover the contract:

```bash
curl -s -X POST http://127.0.0.1:6998/event \
  -H 'Content-Type: application/json' \
  -d '{"type":"list_events"}' | jq
```

## Event Reference

A total of nine events. The table below lists each event's `type`, required / optional fields, and successful-response `data`.

| type | Required | Optional | Successful-response `data` |
|---|---|---|---|
| `turn_start` | `session_id` | `agent_turn_id`, `model_request_id`, `model`, `event_id` | `{prefetch_sent, prefetch_count, backend_degraded}` |
| `turn_end` | `session_id`, `kv_transfer_params` | `debug_context`, `actrail_capture`, `agent_turn_id`, `model_request_id`, `model`, `event_id` | `{evicted_count, map_updated, debug_written, backend_degraded, chunk_count}` |
| `snapshot_restore` | `session_id` | — | `{prefetch_sent, prefetch_count, backend_degraded, evicted_count, pinned}` |
| `session_map` | `session_id` | — | `{session_id, chunk_hashes}` |
| `session_close` | `session_id` | — | `{closed, pinned, evicted_count, backend_degraded}` |
| `session_suspend` | `session_id` | — | `{suspended, pinned, evicted_count, backend_degraded}` |
| `session_fork` | `session_id` | — | `{forked, fork_id}` |
| `session_fork_end` | `session_id` | `fork_id` | `{fork_end, evicted_count, backend_degraded, matched}` |
| `health` | — | — | `{status:"running", sessions_count}` |

### Event Use Cases

> SQLite persistence behaviors described below take effect only on daemons built with `--features sqlite`; in the default build, session state is kept in memory and is cleared when the process exits.

- **`turn_start`**: Reported at the start of each inference turn. Based on the session's current chunk map, the daemon issues a prefetch to the backend, preloading the required KV cache chunks onto the accelerator and reducing this turn's TTFT.
- **`turn_end`**: Reported after each inference turn, carrying the `chunk_hashes` actually produced in this turn. The daemon updates the session's chunk map accordingly, computes the set difference between new and old references, and evicts chunks no longer referenced by any session.
- **`snapshot_restore`**: Reported when a session is restored from a suspended state or recovered after a daemon restart. The daemon loads the session's chunk map from memory or SQLite, re-registers references, and issues a prefetch so the session state can continue.
- **`session_map`**: Queries the list of `chunk_hashes` a session currently references, for troubleshooting and observing session state.
- **`session_close`**: Reported when a session ends permanently. The daemon releases the session's references to all chunks, evicts chunks whose refcount drops to 0, and deletes the session record from SQLite.
- **`session_suspend`**: Reported when a session is suspended temporarily (for example, when the user pauses the conversation). The daemon releases in-memory references and evicts the corresponding chunks, but **retains** the SQLite record so the session can later be restored via `snapshot_restore`.
- **`session_fork`**: Reported when a session forks (for example, when a new session is derived from an existing one). The daemon increments the refcount of all the current session's `chunk_hashes` by 1, preventing the parent session's subsequent `turn_end` from mistakenly evicting chunks the child session still needs.
- **`session_fork_end`**: Reported when forking ends (the child session is running independently). The daemon symmetrically decrements the refcount by 1 and evicts chunks whose refcount drops to 0.
- **`health`**: A health check that probes whether the daemon is running normally and returns the current number of active sessions, for monitoring and readiness detection.
