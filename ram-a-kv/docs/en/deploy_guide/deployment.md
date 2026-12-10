# ram-a-kv Installation Guide

## Environment Requirements

- **Operating system**: openEuler 26.09 or later (x86_64 / aarch64)
- **Memory**: at least 8 GB RAM recommended
- **Storage**: at least 10 GB of free disk space recommended (required for builds that enable SQLite persistence with the `--features sqlite` flag; the default in-memory store writes nothing to disk)
- **KV cache backend service**:
    - Deploy the LMCache-Ascend service (HTTP endpoints `/memory/prefetch`, `/memory/evict`, `/memory/query`) with an Ascend neural processing unit (NPU) and the CANN driver
    - See the official LMCache-Ascend documentation for installation and configuration details

## Installation

To install ram-a-kv:

```bash
sudo yum install ram-a-kv
```

Start the daemon (foreground):

```bash
RAM_A_KV_CONFIG=/etc/ram-a-kv/config.toml ram-a-kv
```

In a separate terminal, send a health-check event to verify that the daemon responds normally:

```bash
curl -s -X POST http://127.0.0.1:6998/event \
  -H 'Content-Type: application/json' \
  -d '{"type":"health"}' | jq
```

Expected response:

```json
{
  "ok": true,
  "type": "health",
  "data": {
    "status": "running",
    "sessions_count": 0
  }
}
```

## Configuration Parameters

The daemon uses the `RAM_A_KV_CONFIG` environment variable to specify the configuration file path; if it is not set, the default `/etc/ram-a-kv/config.toml` is read.

Configuration items (top-level TOML fields):

| Field | Default | Description |
|---|---|---|
| `listen_addr` | `127.0.0.1:6998` | HTTP listen address |
| `lmcache_url` | `http://localhost:6999` | LMCache-Ascend backend address |
| `debug_enabled` | `false` | Whether to write debug files |
| `debug_dir` | `kvcache_debug` | Directory for debug file output |
| `auth_token` | (empty) | Bearer token; **required** when listening on a non-loopback address |
| `max_chunk_hashes` | `32768` | Upper bound on the number of `chunk_hashes` in one `turn_end` request; over-limit requests are rejected. `0` is invalid (the daemon refuses to start) |

Example:

```toml
listen_addr = "127.0.0.1:6998"
lmcache_url = "http://localhost:6999"
debug_enabled = false
debug_dir = "kvcache_debug"
```
