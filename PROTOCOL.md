# Wisp-CF — Wisp v1.2 (TCP-only) on Cloudflare Workers

This is the wire profile that `wisp-rs` implements. It follows the
[Wisp v1.2 protocol](https://github.com/MercuryWorkshop/wisp-protocol) by
[@ading2210](https://github.com/ading2210) byte for byte, with the platform-driven deviations listed in
section 1. All multi-byte integers are little-endian.

## 1. Deviations from Wisp v1.2 (and why)

| # | Wisp v1.2 | This profile | Reason |
|---|---|---|---|
| 1 | UDP support is mandatory | CONNECT with stream type `0x02` is answered with one CLOSE `0x48`; no state is created | Workers have no raw UDP |
| 2 | Wisp v2 extensions | Not offered. The server speaks v1 only, ignores INFO (`0x05`) and any other unknown packet type | Scope |
| 3 | Server opens any TCP destination | Every stream uses raw `connect()`; an optional `PYIP` endpoint is retried when direct connect fails | Keeps bytes end-to-end and provides a network fallback |
| 4 | Unlimited sessions | One WebSocket session = one Durable Object WebSocket event, with 6 concurrent connections, 50 subrequests and the plan's CPU limit. The server drains and closes the WebSocket with `1013` before the limits are hit | Platform limits |

Everything else (packet layout, CONTINUE flow control, close reasons, the stream-0 CONTINUE handshake) is
standard Wisp v1.2.

## 2. Transport

* Endpoint: `wss://<host><PATH_PREFIX>…/`. The path must start with `PATH_PREFIX` (default `/`) and end with
  `/`, so `wss://<host>/` and `wss://<host>/wisp/` both work. wsproxy-style `/<host>:<port>` paths get `404`.
* `wss://` only. A plain `http`/`ws` request is refused with `426`, as is a request without
  `Upgrade: websocket`. No subprotocol is selected.
* The Worker validates the request and forwards it to a named `WispDo` Durable Object. `REGION` supplies
  the object location hint. With `DO_SHARDS=1` all WebSockets use one named instance; larger values
  randomly select `wisp-<region>-<n>` shards. A Durable Object can own multiple concurrent WebSocket
  sessions.
* Every packet is one **binary** WebSocket message. A text message closes the WebSocket with `1003`.
  Messages shorter than 5 bytes are ignored.
* The first message the server sends is `CONTINUE(stream 0, buffer_remaining = 128)`:
  `03 00 00 00 00 80 00 00 00`. Stream 0 means Wisp v1. This is the only unsolicited CONTINUE.

## 3. Packets

| Field | Type | Notes |
|---|---|---|
| Packet type | `u8` | `0x01` CONNECT, `0x02` DATA, `0x03` CONTINUE, `0x04` CLOSE. Others are ignored |
| Stream ID | `u32` LE | Client-chosen |
| Payload | rest | No length prefix |

### CONNECT (client → server)

Payload: `stream_type: u8 | port: u16 LE | hostname: UTF-8 (rest of the packet)`.
Checked in this order, each failure answered with exactly one CLOSE and no stream state:

1. payload shorter than 4 bytes, or hostname not UTF-8 → `0x41`
2. stream type `0x02` (UDP) → `0x48`
3. stream type not `0x01` → `0x41`
4. port 0, empty hostname, hostname > 253 bytes, whitespace or control characters → `0x41`
5. policy block → `0x48`: `localhost`, `*.localhost`, `*.internal`, port 25, and IP literals in
   loopback / private / link-local / CGNAT / multicast / reserved ranges (v4 and v6, including v4-mapped)
6. stream ID already live → the duplicate is **ignored** (the live stream is not disturbed)
7. session draining or subrequest budget exhausted → `0x49`

### DATA

* Client → server: appended to that stream's own FIFO. DATA for an unknown or closed stream is ignored.
  More than 128 queued packets or 4 MiB queued bytes means the client overran its window → `0x49`.
* Server → client: at most 32 KiB of payload per packet. There is no Wisp window in this direction; the
  server aggregates small reads and applies WebSocket `bufferedAmount` backpressure.

### CONTINUE (server → client)

`buffer_remaining: u32`. The server sends it for a stream when the free window has grown by at least half
the buffer (64 packets) since the last CONTINUE, so at the latest once per full buffer. The advertised value
never overstates capacity: it is `128 − queued − packets the client may still have in flight`, which is never
more than `128 − queued`. Client CONTINUEs are ignored.

### CLOSE

`reason: u8`. A client CLOSE cancels the stream at once (closes the socket) and is never
echoed. The server sends at most one CLOSE per stream and no DATA after it.

| Reason | When the server sends it |
|---|---|
| `0x02` | Upstream EOF |
| `0x03` | Read/write error after downstream data was received |
| `0x41` | Malformed CONNECT, bad port or hostname |
| `0x42` | DNS failure / no route |
| `0x43` | Socket open timeout (10 s) or queue wait timeout (15 s) |
| `0x44` | Connection refused |
| `0x47` | Idle: no traffic either way for 60 s (5 s for raw streams while other raw streams are waiting for a head) |
| `0x48` | UDP requested, policy block, or `connect()` refused the address (Cloudflare ranges, loops) |
| `0x49` | Queue full, window overrun, subrequest or CPU budget drain |

`0x01` is avoided and `0x81` is client-only.

## 4. How streams are served

* Every TCP port is passed through raw with `connect()` (`secureTransport: "off"`). The client's HTTP,
  TLS, WebSocket and application bytes are never parsed or rewritten.
* Direct connect is attempted first with two parallel dials and a 1 s timeout. The first opened socket wins.
  Client writes are coalesced up to 20 KiB; downlink reads 64 KiB and emits DATA packets up to 32 KiB.
* If direct connect fails, or the socket ends/errors before any downstream byte was
  received, the server retries through `PYIP` up to 3 times. Client bytes already sent on the failed
  connection are replayed first, up to 256 KiB.
* `PYIP` accepts `host`, `host:port`, bracketed IPv6, or a `.tp<port>` domain suffix. Missing or invalid
  ports default to 443.

**Direct HTTPS to Cloudflare-fronted sites is blocked in production.** `connect()` may not open sockets to
Cloudflare's own IP ranges. With `PYIP` configured, these streams retry through the proxy endpoint; without
it they end with CLOSE `0x48` (or `0x44`/`0x42`, depending on the runtime error text).

## 5. Limits (per WebSocket session)

| Limit | Value | Behaviour |
|---|---|---|
| Concurrent outbound connections | 6 | A connect head owns one raw socket for its lifetime |
| Heads | 6 connect (`CONNECT_HEADS` 1–6) | TCP concurrency equals `CONNECT_HEADS`; further streams wait in the queue |
| Queue | 32 connect jobs | Full → `0x49`; waiting more than 15 s → `0x43` |
| Subrequests | each direct connect and each PYIP retry counts 1 | At 47 (`SUBREQUEST_SOFT_LIMIT`) the session drains |
| CPU | deterministic "CPU units" (1 per packet, +1 per 4 KiB, +10 per HTTP head, +5 per job start) | At `CPU_UNITS_SOFT` the session drains |

**Drain:** new CONNECTs and not-yet-started streams get `0x49`; active streams get up to 3 s to finish; then
every remaining stream gets `0x49` and the WebSocket is closed with **`1013`** ("try again later").
Wisp has no session resume, so **clients must reconnect** to get a fresh budget. Note that epoxy-tls
2.1.20 doesn't reconnect by itself (later requests fail with `MuxTaskEnded`). The embedding app must create
a new transport when that happens.
