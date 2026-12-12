<div align="center">
 <img src="./wisp-rs.svg" alt="Firefox-WASM Workers 标志" width="200" />
 <h1><strong>Firefox-WASM Workers</strong></h1>
  <p><strong>在 WebAssembly 中运行 Firefox，后端采用 Rust Wisp/Durable Object</strong></p>

 [English](./README.md) | **简体中文**
</div>

---

本仓库将 Firefox-WASM 前端与用 Rust 编写的
[Wisp v1.2](https://github.com/MercuryWorkshop/wisp-protocol) 服务端整合在一起。访问 Worker 时会打开
Firefox-WASM，其中各个标签页通过同源的 `/wisp/` 端点连接到 Cloudflare Durable Object。Wisp
线上协议说明见 [docs/PROTOCOL.md](./docs/PROTOCOL.md)。

> [!WARNING]
> 项目仍处于早期阶段。依赖本项目前请先阅读 **限制**。

## 工作原理

* **Worker → Durable Object 路由。** Worker 校验路径和升级请求，再把请求转发到指定的 `WispDo`
  实例。Durable Object 在其生命周期内持有 WebSocket 会话、流表、连接队列、流控状态和出站套接字。

* **Firefox-WASM 前端。** 非 WebSocket 请求由 Workers Static Assets 提供。访问 Worker 根路径会打开
  Firefox-WASM Chrome 演示页面，页面再连接到同源的 `/wisp/` 端点。因此页面和 WISP 传输共享同一个
  部署和来源。

* **稳定的位置和 IP。** `REGION` 用作 Durable Object 的位置提示。`DO_SHARDS=1` 会把所有
  WebSocket 发送到同一个命名实例，从而获得稳定出口；更大的值会在同一区域内把新 WebSocket
  随机分配到不同的命名分片。

* **所有 TCP 流均使用 `connect()`。** HTTP、HTTPS、WebSocket 升级和未知协议都按字节原样透传。
  服务端不会终止 TLS，也不会改写 HTTP。

* **PYIP 回退。** 如果直连失败，或在收到首个下行字节前关闭，连接会通过 `PYIP` 最多重试 3 次。
  客户端已经发送的字节会被重放，最多 256 KiB，与 `dowss` 的回退行为一致。

* **`dowss` 传输调优。** 直连超时为 1 秒，并同时发起两次连接尝试。上行载荷最多合并到 20 KiB；
  下行按 64 KiB 读取，每个 Wisp DATA 包最多 32 KiB，并对 WebSocket 缓冲区施加背压
  （高水位 4 MiB，低水位 1 MiB）。

* **每个会话：** 6 个连接头各自最多拥有一个同时进行的出站连接。额外任务会在有界队列中等待，
  不会直接失败。

* **预算。** 每次 `connect()` 都会计入免费计划的 50 个子请求上限，确定性的 CPU-unit 计量器会跟踪
  免费计划的 10 ms CPU 上限。在触及任一上限前，会话会排空并以代码 **1013** 关闭 WebSocket，
  客户端可以重新连接以获得新预算。

* **不支持 UDP：** 流类型为 UDP 的 `CONNECT` 会收到 CLOSE `0x48`。如果 Workerd 运行时未来开始支持，
  可以在后续 PR 中加入 UDP 支持。

## 限制

1. **无法直接通过 HTTPS 连接由 Cloudflare 托管的站点。** `connect()` 会拒绝 Cloudflare 自己的 IP
   范围。请配置 `PYIP`，通过兼容代理重试这些连接；否则它们会以 CLOSE `0x48`/`0x44` 结束。

2. **免费计划下每个 WebSocket 会话有 47 个子请求。** 每次连接尝试都计入一次，包括 PYIP 重试。
   会话随后会以 `1013` 关闭。**epoxy-tls 2.1.20 不会自行重连。** 在应用创建新的 transport 之前
   （例如再次调用 bare-mux `setTransport`），后续请求会以 `MuxTaskEnded` 失败。Workers Paid
   计划有更高的上限，请把 `SUBREQUEST_SOFT_LIMIT` 设置为与计划匹配的值。

3. **原始 TCP 并发数由 `CONNECT_HEADS` 控制（默认 6，最大 6）。** 更多流会进入队列，等待连接头
   空闲。当有任务等待时，空闲的原始流会在 5 秒后关闭；其他情况下在 60 秒后关闭。

4. **CPU。** 在免费计划账户上测得，平台会在约 27k–33k CPU units，也就是大约转发 55–65 MiB 后
   强制结束会话，表现为异常关闭 `1006`。`CPU_UNITS_SOFT = 16000`（约为该上限的 60%）会让会话
   在约转发 30–40 MiB 时以 `1013` 正常排空。Workers Paid 计划可以提高该值，并使用
   `tests/wisp/calibrate.mjs` 重新测量。

## 构建 Firefox-WASM

固定版本的 Firefox 源码由构建工具下载，不会提交到仓库。使用以下命令构建引擎、gecko.js 包、中文
Chrome 资源以及拆分后的 Worker 静态文件：

```sh
make libxul RELEASE=1
make worker-assets RELEASE=1
```

这需要上游 Firefox-WASM 构建所需的工具链（emsdk 6.0.1、带
`wasm32-unknown-emscripten` 的 Rust 1.95、Node/pnpm、LLVM/libclang、zstd 和 rsync）。完整 Gecko
构建体积很大：objdir 约为 25 GiB，优化链接耗时较长。

`.github/workflows/build-release.yml` 仅在手动触发时执行此构建。它会发布：

- `gecko.js-*.tar.gz`
- `chrome-demo-*.tar.gz`
- `firefox-wasm-workers-*.tar.gz`，其中包含打包后的 Worker 静态资源

生成的 `firefox/`、`emsdk/`、`obj-full-emscripten*/`、`web/**/dist`、wasm/zstd 产物和 `public/`
都由 Git 忽略。

## 部署

支持两种部署方式：通过 GitHub 使用预构建 Firefox-WASM 资源自动部署，或从源码手动构建并使用
Wrangler 部署。

### 从 GitHub 自动部署

推送到 `main` 会触发 `.github/workflows/deploy.yml`。它会下载经过测试的 `prebuilt-wasm-v2`
Release 资源，校验 SHA-256 和打包分片大小，只构建 Rust Worker，然后使用 Wrangler 部署。普通推送
不会重新构建 Gecko 或 WebAssembly。

workflow 需要仓库 Secret `CLOUDFLARE_API_TOKEN` 和 `CLOUDFLARE_ACCOUNT_ID`。它使用
`--keep-vars` 部署，因此后续 GitHub 部署不会把 Cloudflare Dashboard 中配置的 `PATH_PREFIX`
重置为默认值。Firefox-WASM 前端发生变化时，请发布新的预构建 Release 资源，并更新 `deploy.yml`
中的 `PREBUILT_RELEASE_TAG`、`PREBUILT_ASSET` 和 `PREBUILT_SHA256`。

`build-release.yml` 中的完整 Gecko 构建只能手动触发，因为它需要大型 self-hosted runner，不属于
普通部署流程。

### 从源码手动部署

前置条件：一个 Cloudflare 账户，以及 **构建 Firefox-WASM** 一节列出的工具链。在全新检出的仓库中，
先构建引擎并打包前端：

```sh
make libxul RELEASE=1
make worker-assets RELEASE=1
```

`make libxul` 会下载固定版本的 Firefox 源码并执行大型 Gecko 构建。`make worker-assets` 会构建
Chrome 演示页面，并把拆分后的静态资源写入 `public/`。然后安装 Wrangler 并部署：

```sh
cd tests/wisp && npm install      # 安装 wrangler 和测试客户端
npx wrangler login
cd ../.. && npx --prefix tests/wisp wrangler deploy
```

Worker 会通过 `https://firefox-wasm-workers.<your-subdomain>.workers.dev/` 提供服务，应用使用同一
来源下的 `/wisp/`。

### 打包后的 Firefox-WASM 前端

`make worker-assets RELEASE=1` 会构建 Firefox-WASM Chrome 演示页面，并将其打包到被 Git 忽略的
`public/` 资源目录。它依赖 `make libxul RELEASE=1` 生成的 gecko.js 构建产物。

Cloudflare 限制每个静态资源文件最大为 25 MiB。打包脚本会把 `gecko.wasm.zst` 和
`chrome-assets.tar.zst` 拆分成小于 20 MiB 的分片，并生成 `*.parts.json` 清单。前端会读取这些清单，
通过一个有序的 `ReadableStream` 转发每个下载分片，不会创建完整的中间拼接 `Uint8Array`。
`_headers` 会添加 SharedArrayBuffer 所需的 COOP/COEP 响应头。

`public/` 是生成目录，并且有意被 Git 忽略。重新构建 Firefox-WASM 后，请重新执行打包命令。

修改自动部署所使用的前端时，请发布新的归档文件并更新 `deploy.yml` 中的 Release 字段：

```sh
tar -czf firefox-web-public-prebuilt.tar.gz -C . public
sha256sum firefox-web-public-prebuilt.tar.gz
gh release create prebuilt-wasm-v3 firefox-web-public-prebuilt-v3.tar.gz
```

更新 `.github/workflows/deploy.yml` 中的 `PREBUILT_RELEASE_TAG` 和 `PREBUILT_SHA256`；如果归档
文件名发生变化，也要更新 `PREBUILT_ASSET`。

**Cloudflare Git 构建（Workers Builds）：** 当前前后端产物分离的源码布局不支持原生 Workers
Builds，因为生成的 `public/` 目录没有提交到仓库。请使用上文的 GitHub Actions 部署。

### 配置（`wrangler.toml` 的 `[vars]`，全部可选）

| 变量 | 默认值 | 含义 |
|---|---|---|
| `CONNECT_HEADS` | 6（1–6） | 并发原始 TCP 流数量 |
| `STREAM_BUFFER_PACKETS` | 128 | 在 CONTINUE 中声明的每条流窗口大小 |
| `SUBREQUEST_SOFT_LIMIT` | 47 | 达到该子请求数时排空会话 |
| `CPU_UNITS_SOFT` | 16000 | 达到该 CPU units 时排空会话（基于免费计划校准） |
| `PATH_PREFIX` | `/` | 隐藏应用前缀；会自动补齐首尾斜杠。留空时使用公开根路径，也可以在 Cloudflare Dashboard 中配置或设为 Secret |
| `DEBUG_STATS` | 关闭 | `1` 表示每个会话记录一行统计信息（子请求数和 CPU units） |
| `REGION` | `wnam` | Durable Object 位置提示：`wnam`、`enam`、`sam`、`weur`、`eeur`、`apac`、`oc`、`afr`、`me` |
| `DO_SHARDS` | 2（1–64） | 命名 Durable Object 分片数；`1` 提供最稳定的出口，更大的值会分散 WebSocket |
| `PYIP` | `proxyip.us.cmliussss.net:443` | 直连回退地址：主机名、`host:port`，或 `.tp<port>` 域名后缀 |

使用默认值 `PATH_PREFIX=/` 时，应用位于 `/`，WISP 位于 `/wisp/`。设置自定义前缀（例如
`/secret/`）后，应用根路径为 `/secret/`，WISP 为 `/secret/wisp/`；访问 `/` 会返回 nginx 欢迎页，
访问 `/secret/` 之外的资源会返回 nginx 风格 404。静态资源通过该前缀访问，交给 Workers Static
Assets 前会去掉 URL 中的前缀。

前端会根据当前页面自动推导默认 WISP 地址，并忽略其他前缀遗留的同源旧值。WISP 地址和连接池输入框
为空时会自动恢复当前页面的默认地址和 16 个连接。

打包后的资源清单包含内容哈希。Firefox 会把大型 WASM 和 Chrome 资源写入按版本隔离的 Cache
Storage，后续访问直接复用，并自动删除旧构建的缓存。

## 客户端兼容性

| 客户端 | 配置 |
|---|---|
| `epoxy-tls` / `@mercuryworkshop/epoxy-transport` | 默认前缀下使用 `wisp: "wss://<host>/wisp/"`，并设置 `wisp_v2: false` |
| `libcurl.js` | 默认前缀下使用 WebSocket URL `wss://<host>/wisp/` |

## 测试

`tests/wisp/` 包含字节级 Wisp 一致性测试套件，以及驱动真实
`@mercuryworkshop/epoxy-transport` 3.0.2 / `epoxy-tls` 2.1.20 客户端的端到端测试套件。详见
[tests/wisp/README.md](./tests/wisp/README.md)。
`cargo test` 会运行单元测试（编解码、流控、策略、限制和 PYIP 解析）。

由 Sriail 开发
