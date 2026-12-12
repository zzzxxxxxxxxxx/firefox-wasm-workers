<div align="center">
 <img src="./wisp-rs.svg" alt="wisp-rs logo" width="200" />
 <h1><strong>Firefox-WASM Workers</strong></h1>
  <p><strong>Firefox in WebAssembly with a Rust Wisp/Durable Object backend</strong></p>
</div>

---

This repository combines the Firefox-WASM frontend with a
[Wisp v1.2](https://github.com/MercuryWorkshop/wisp-protocol) server written in Rust. Visiting the Worker
opens Firefox-WASM, and its tabs connect through the same origin's `/wisp/` endpoint into a Cloudflare
Durable Object. The Wisp wire profile is in [docs/PROTOCOL.md](./docs/PROTOCOL.md).

> [!WARNING]
> Early-stage project. Read **Limitations** before relying on it.

## How it works

* **Worker → Durable Object routing.** The Worker validates the path and upgrade, then forwards the request
  to a named `WispDo` instance. The Durable Object owns the WebSocket session, stream table, connect
  queue, flow-control state and outbound sockets for its lifetime.

* **Firefox-WASM frontend.** Non-WebSocket requests are served from Workers Static Assets. Visiting the
  Worker root opens the Firefox-WASM Chrome demo, which connects back to the same origin's `/wisp/`
  endpoint. The page and WISP transport therefore share one deployment and origin.

* **Stable location and IP.** `REGION` is used as the Durable Object location hint. `DO_SHARDS=1` sends all
  WebSockets to one named instance for a stable egress; larger values randomly distribute new WebSockets
  across named shards in the same region.

* **Every TCP stream uses `connect()`.** HTTP, HTTPS, WebSocket upgrades and unknown protocols are all
  byte-for-byte raw passthrough. The server never terminates TLS or rewrites HTTP.

* **PYIP fallback.** If the direct connection fails, or closes before its first downstream byte, the stream
  retries through `PYIP` up to 3 times. Already-sent client bytes are replayed (up to 256 KiB), matching the
  fallback behavior used by `dowss`.

* **`dowss` transfer tuning.** Direct dials use a 1 s timeout and two concurrent attempts. Uplink payloads
  coalesce up to 20 KiB; downlink reads 64 KiB, emits Wisp DATA packets up to 32 KiB, and applies
  WebSocket-buffer backpressure (4 MiB high / 1 MiB low water).

* **Per session:** 6 connect heads each own at most one simultaneous outbound connection. Extra work waits
  in a bounded queue instead of failing.
  
* **Budgets:** every `connect()` counts against the 50-subrequest Free-plan limit, and a
  deterministic CPU-unit meter tracks the 10 ms Free-plan CPU limit. Before either limit is reached the
  session drains and closes the WebSocket with code **1013**, and clients reconnect for a fresh budget.
  
* **No UDP:** `CONNECT` with stream type UDP gets CLOSE `0x48`. If UDP support is on the 2027 bingo-card for
* the Workerd runtime, a new pr will be made to add a udp slop.

## Limitations

1. **Direct HTTPS to Cloudflare-fronted sites is blocked.** `connect()` refuses Cloudflare's own IP ranges.
   Configure `PYIP` to retry those streams through a compatible proxy; without it they end with CLOSE
   `0x48`/`0x44`.
   
3. **47 subrequests per WebSocket session** on the Free plan (each connect attempt, including a PYIP retry,
   counts as one). The session then closes with `1013`. **epoxy-tls 2.1.20 does not
   reconnect by itself.** Later requests fail with `MuxTaskEnded` until the app creates a new transport
   (for example by calling bare-mux `setTransport` again). Workers Paid raises the limit (set
   `SUBREQUEST_SOFT_LIMIT` to match your plan).
   
5. **Raw TCP concurrency is `CONNECT_HEADS` (default 6, max 6).** Further streams
   HTTPS host, queue. An idle raw stream is closed after 5 s when others are waiting, and after 60 s
   otherwise.
   
7. **CPU.** Measured on a Free-plan account, the platform kills a session (abnormal close `1006`) after
   about 27k–33k CPU units, which is roughly 55–65 MiB relayed. `CPU_UNITS_SOFT = 16000` (about 60% of that)
   makes the session drain cleanly with `1013` at roughly 30–40 MiB instead. Raise it on Workers Paid and
   re-measure with `tests/wisp/calibrate.mjs`.

## Building Firefox-WASM

The pinned Firefox source is downloaded by the build harness rather than committed. Build the engine,
gecko.js package, Chinese chrome assets, and split Worker static files with:

```sh
make worker-assets RELEASE=1
```

This requires the toolchain listed by the upstream Firefox-WASM build (emsdk 6.0.1, Rust 1.95 with
`wasm32-unknown-emscripten`, Node/pnpm, LLVM/libclang, zstd and rsync). The full Gecko build is large:
roughly 25 GiB of objdirs and a long optimized link.

`.github/workflows/build-release.yml` performs this build only when manually dispatched. It publishes:

- `gecko.js-*.tar.gz`
- `chrome-demo-*.tar.gz`
- `firefox-wasm-workers-*.tar.gz` containing the packaged Worker static assets

Generated `firefox/`, `emsdk/`, `obj-full-emscripten*/`, `web/**/dist`, wasm/zstd artifacts, and `public/`
are ignored by Git.

## Uses


## Deployment

Prerequisites: a Cloudflare account, Rust stable with `rustup target add wasm32-unknown-unknown`, and
Node.js 22+.

### Automatic deployment from GitHub

Pushing to `main` triggers `.github/workflows/deploy.yml`. It downloads the tested
`prebuilt-wasm-v1` release asset, verifies its SHA-256 and packaged part sizes, builds only the Rust
Worker, then deploys with Wrangler. Normal pushes do not rebuild Gecko or WebAssembly.

The workflow expects the repository secrets `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID`.
When the Firefox-WASM frontend changes, publish a new prebuilt release asset and update
`PREBUILT_RELEASE_TAG`, `PREBUILT_ASSET` and `PREBUILT_SHA256` in `deploy.yml`.

The full Gecko build in `build-release.yml` is manual-only because it requires a large self-hosted
runner. It is not part of normal deployment.

```sh
cd tests/wisp && npm install      # installs wrangler (and the test clients)
npx wrangler login
cd ../.. && npx --prefix tests/wisp wrangler deploy
```

The Worker is served at `https://firefox-wasm-workers.<your-subdomain>.workers.dev/`. The app uses
`/wisp/` on the same origin.

### Packaged Firefox-WASM frontend

Build the Firefox-WASM Chrome demo first, then package it into the ignored `public/` asset directory:

```sh
cd web
corepack pnpm --filter chrome-demo build
cd ..
node scripts/package-firefox-web.mjs web/app/dist public
npx --prefix tests/wisp wrangler deploy
```

Cloudflare limits each Static Asset file to 25 MiB. The packaging script splits `gecko.wasm.zst` and
`chrome-assets.tar.zst` into sub-20 MiB parts and writes `*.parts.json` manifests. The frontend detects
those manifests and forwards each downloaded part through one ordered `ReadableStream`; it does not build
an intermediate concatenated `Uint8Array`. `_headers` adds the COOP/COEP headers required by
SharedArrayBuffer.

`public/` is generated and intentionally ignored by Git. Re-run the packaging command after rebuilding
Firefox-WASM.

**Cloudflare Git builds (Workers Builds):** native Workers Builds cannot consume the ignored `public/`
directory from this repository. Use the GitHub Actions deployment above instead. If deploying through the
Cloudflare dashboard, package `public/` locally before starting the build.

### Configuration (`wrangler.toml` `[vars]`, all optional)

| Var | Default | Meaning |
|---|---|---|
| `CONNECT_HEADS` | 6 (1–6) | concurrent raw TCP streams |
| `STREAM_BUFFER_PACKETS` | 128 | per-stream window advertised in CONTINUE |
| `SUBREQUEST_SOFT_LIMIT` | 47 | session drains at this many subrequests |
| `CPU_UNITS_SOFT` | 16000 | session drains at this many CPU units (Free-plan calibration) |
| `PATH_PREFIX` | `/` | required path prefix. Use `wrangler secret put PATH_PREFIX` for a secret path |
| `DEBUG_STATS` | off | `1` logs one stats line per session (subrequests and CPU units) |
| `REGION` | `wnam` | Durable Object location hint: `wnam`, `enam`, `sam`, `weur`, `eeur`, `apac`, `oc`, `afr`, `me` |
| `DO_SHARDS` | 2 (1–64) | named Durable Object shards; `1` gives the most stable egress, larger values spread WebSockets |
| `PYIP` | `proxyip.us.cmliussss.net:443` | direct-connect fallback: host, `host:port`, or `.tp<port>` domain suffix |

## Client compatibility

| Client | Setting |
|---|---|
| `epoxy-tls` / `@mercuryworkshop/epoxy-transport` | `wisp: "wss://<host>/"` with `wisp_v2: false` |
| `libcurl.js` | WebSocket URL `wss://<host>/` |

## Testing

`tests/wisp/` contains a byte-level Wisp conformance suite and an end-to-end suite that drives the real
`@mercuryworkshop/epoxy-transport` 3.0.2 / `epoxy-tls` 2.1.20 client. See
[tests/wisp/README.md](./tests/wisp/README.md).
`cargo test` runs the unit tests (codec, flow control, policy, limits, PYIP parsing).

Developed by Sriail
