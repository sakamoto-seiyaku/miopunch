# MioCube 个人自部署地址观察（Obs）与中继（Relay）方案调研

日期：2026-12-08  
状态：调研记录（非产品规格变更；凡标注「待实测」的项尚未经真机部署验证）  
核查基线：当前工作树（vendored `iroh` / `iroh-relay 1.2.0`）、既有观察证据 [cloudflare-pages-http-observation-2026-11-25.md](../evidence/cloudflare-pages-http-observation-2026-11-25.md)、以及 2026-12-08 Cloudflare / WHATWG / RFC / Nginx / Caddy / Let's Encrypt 官方文档。

---

## 1. 调研目标与硬前提

### 1.1 目标背景
面向个人自部署场景，减少数据面与控制面对第三方公共 P2P 厂商（如 number0、公共 STUN/MQTT/IRC）的依赖；Cloudflare 在用户自有账号与自有域名下作为边缘底座或加速层可纳入评估，同时覆盖完全脱离 Cloudflare 的纯自部署路线。

### 1.2 硬前提与边界
1. **严格保持与标准 `iroh` 双向兼容**：
   - 不修改 `iroh-relay-v2` 二进制线协议（握手、challenge 签名、Datagrams 帧格式、15s 应用层 Ping/Pong）。
   - 不修改标准固定路径 `/relay` 与 `/ping`，不引入非标准 HTTP 鉴权头（如 Cloudflare Access `CF-Access-Client-Id/Secret`）。
   - 鉴权仅使用 `iroh-relay` 原生支持的 `RelayConfig.auth_token`（原生 `Authorization: Bearer <token>`，浏览器 `?token=<token>`）或原生握手验签的 `EndpointId`。
2. **浏览器端（`browser-probe` WASM）必须同样可用自定义 Relay**。
3. **浏览器 WebRTC ICE STUN 不纳入替换范围**：浏览器 WebRTC 的 ICE socket 由浏览器内核管理，普通网页 HTTP/3 `fetch()` 无法共享其底层 UDP socket（[WebRTC 标准](https://www.w3.org/TR/webrtc/)、[Chrome Direct Sockets](https://developer.chrome.com/docs/iwa/direct-sockets)）。
4. **公共地址观察（Obs）与 STUN 定位**：自有域名下的静态 HTTP/3・HTTP/1.1 观察端点（Obs）面向公共开放、不设鉴权；发布版本保留 STUN 但定位为**备用**（明文协议），待加密观察源（Obs / QAD）实测达标后优先走加密观察。
5. **自部署 Relay 需具备个人防蹭用能力**（防额度被刷、防家宽/VPS 流量被蹭、防陌生节点接入）。

---

## 2. 代码库与协议基线核实

### 2.1 `auth_token` 端到端链路与真实缺口
核查源码确认：**`vendor/iroh` 与 `vendor/iroh-relay` 底层已经完整透传 `auth_token`（含原生与 WASM）**，当前缺口在 MioCube 应用配置装配、URL 规范一致性与连接刷新。

| 环节 | 源码位置 | 核实结论 |
| --- | --- | --- |
| 配置保存 | `vendor/iroh-relay/src/relay_map.rs:232-267` | `RelayConfig.auth_token: Option<String>`，由 `with_auth_token` 写入 |
| `RelayMap` 存取 | `vendor/iroh-relay/src/relay_map.rs:99-118, 163-198` | 返回完整 `Arc<RelayConfig>`，`get()` 不丢失 token |
| Endpoint 初始化 | `vendor/iroh/src/socket.rs:2529-2556` | 筛选完整 `RelayConfig`，不丢 token |
| 连接建立取凭据 | `vendor/iroh/src/socket/transports/relay/actor.rs:1473-1488, 316-345` | 按目标 `RelayUrl` 查 `relay_map.get(&url)` 并传入 `ClientBuilder::auth_token`（原生与 WASM 共用） |
| 原生发送 | `vendor/iroh-relay/src/client.rs:293, 351-357` | 路径写死 `/relay`，发送 `Authorization: Bearer <TOKEN>` |
| 浏览器 WASM 发送 | `vendor/iroh-relay/src/client.rs:424-479` | 路径写死 `/relay`，强制 `wss://`（或 `ws://`），拼 `?token=<TOKEN>`，请求子协议 `Sec-WebSocket-Protocol: iroh-relay-v2` |
| 服务端提取 | `vendor/iroh-relay/src/server.rs:239-275` | 同时解析 `Authorization: Bearer` 与 `?token=`（详见 §5.2） |

**当前应用层需补齐的 4 个真实缺口**：
1. **配置装配缺失**：原生共享入口 `src/resources.rs:396-424`、浏览器主入口 `browser-probe/src/network.rs:835, 1148`、迁移入口 `browser-probe/src/network_migration.rs:534-550` 及若干 probe 入口（`browser-probe/src/lib.rs:143`、`src/bin/browser_network_native.rs:68`、`src/bin/browser_probe_native.rs:46`、`src/bin/prototype_inner_web.rs:158`）均使用 `RelayConfig::from(url)` 或 `RelayMode::custom(urls)`，将 `auth_token` 置为 `None`。切忌通过「把 token 拼进 `RelayUrl`」绕过，因为 `RelayUrl` 会进入邀请与联系材料（`src/resources.rs:927-934`、`src/native_pairing.rs:80-86`），会扩大密钥扩散面。
2. **origin 许可与完整 URL 凭据键不一致**：资源许可按 origin 比较（`src/resources.rs:365-381`），而底层取 token 按完整 `RelayUrl` 精确查找（`actor.rs:1476-1480`）；且动态拨号 peer 提供的非本地配置中继不会继承 home relay 的 token。需统一规范 `RelayUrl` 表示。
3. **浏览器迁移同源跳过重装**：`browser-probe/src/network_migration.rs:541-550` 按 origin 判断已注册后直接跳过，后续接入 `auth_token` 需覆盖同源凭据更新分支。
4. **`ActiveRelayActor` 重连不刷新旧 token**：`ActiveRelayActor` 创建时将 token 固化在 `relay_client_builder` 中（`actor.rs:285-306, 595-600`），仅调用 `insert_relay()` 替换 `RelayMap` 不会使已有 actor 下次重连自动换用新 token；轮换凭据需显式处理已有 actor 重建或凭据刷新。

### 2.2 浏览器端 `/ping`、WebSocket 握手与身份特征
1. **当前浏览器主流程未启用 `/ping` 观测**：`browser-probe/src/network.rs:1190-1197` 仅对 relay 授予 `DataRelay` 与 `Signaling` 用途、未授予 `Observation`；`vendor/iroh/src/socket.rs:2547-2556, 1467-1471` 在观察 map 为空时直接跳过 `net_report`，由独立策略直连初始中继并在失败时切换（`actor.rs:1236-1263`）。因此 `/ping` 目前不是 MioCube 浏览器主流程的启动前置，但**为保持与标准 `iroh`（原生及其他启用 `net_report` 的浏览器客户端）双向兼容，服务端仍必须正确提供 `GET /ping`**。
2. **标准 `/ping` 兼容要求**：`vendor/iroh/src/net_report/reportgen.rs:827-879` 发裸 `GET /ping`（无 `auth_token`），接受任意 `2xx`。WASM 侧 `reqwest 0.13.5` 默认走浏览器 Fetch（默认 CORS、默认缓存、默认跟随重定向），因此服务端 `/ping` 必须：
   - 返回 `200 OK` 与 `Access-Control-Allow-Origin: *`（原版见 `vendor/iroh-relay/src/server.rs:1038-1047`）；
   - 建议加 `Cache-Control: no-store` 且无重定向，避免浏览器缓存或重定向到登录页导致误判；
   - 不要求自定义请求头，避免触发 CORS `OPTIONS` 预检。
3. **WebSocket 与 TLS 严格校验**：
   - 浏览器要求 `101 Switching Protocols` 响应回显请求的 `Sec-WebSocket-Protocol: iroh-relay-v2`（[WHATWG opening handshake](https://websockets.spec.whatwg.org/#websocket-opening-handshake)）。
   - 浏览器无法发送自定义 HTTP Header（含 `x-iroh-relay-client-auth-v1`），必定走 `ServerChallenge → ClientAuth (BLAKE3 derive_key + Ed25519 + postcard + QUIC varint) → ServerConfirmsAuth` 挑战握手（`vendor/iroh-relay/src/protos/handshake.rs:410-471`）。
   - 浏览器页面在 HTTPS 下要求中继具备受信任且 SAN 匹配域名或 IP 的合法 TLS 证书；若页面配置了 CSP，需在 `connect-src` 放行自定义中继的 HTTPS/WSS 源。
4. **浏览器身份易变性**：`browser-probe/src/startup.rs:49` 默认将 `SecretKey` 持久化在本地存储，常规使用有稳定 `EndpointId`，但更换浏览器、清除站点数据或使用无痕窗口会生成新 `EndpointId`，直接影响白名单与共享口令的选型。

### 2.3 原版 `iroh-relay` 服务端的 3 个隐蔽实锤
1. **配置缺失静默裸奔（高危）**：`vendor/iroh-relay/src/main.rs:541-553, 342-366` 实锤——指定配置文件不存在时 CLI **不报错**，直接静默回退默认配置（监听 `[::]:80`、`AccessConfig::Everyone`、无限速）；环境变量 `IROH_RELAY_ACCESS_TOKEN` 仅在配置进入 `SharedToken` 分支时读取（`main.rs:235-244`），单设环境变量不会自动开启鉴权。
2. **连接数限流未实现（高危）**：`limits.accept_conn_limit` 与 `limits.accept_conn_burst` 在 `vendor/iroh-relay/src/server.rs:495-502` 明确标注 `Not currently implemented, setting this has no effect.`；当前生效的仅有单连接客户端→中继方向的入站字节限速 `limits.client.rx.*`（默认不启用）。
3. **无配置热加载且存在日志泄密**：CLI 的 `AccessConfig` 仅启动时读一次（`main.rs:588-617`），`AccessControl::on_connect` 仅建连时检查一次（`server.rs:285-290`），不自动撤销已建立连接；`main.rs:605-606` 的 debug 日志会打印 `ServerConfig`（含 `SharedTokenAccess`），浏览器 `client.rs:450` 的 debug 日志也会打印含 `?token=` 的 `dial_url`。

---

## 3. 地址观察方案：公共 Cloudflare 静态 HTTP/3・HTTP/1.1 回显（Obs）

### 3.1 技术机制与既有验证
- **原理**：在自有域名下部署纯静态响应（如 2 字节 `ok`），配合 Zone 级 Response Header Transform Rules 动态写入 `X-Observed-IP`（`to_string(ip.src)`）、`X-Observed-Port`（`to_string(cf.edge.client_port)`）、`X-Observed-Protocol`（`http.request.version`）及静态 `Cache-Control: no-store`（[Transform Rules 可用字段](https://developers.cloudflare.com/rules/transform/response-header-modification/reference/fields-functions/)）。
- **既有验证**：2026-11-25 已在 `observe.jasper1024.com` 验证 HTTP/1.1（TCP）与 HTTP/3（UDP）均返回 `200 ok` 与 IPv4+端口，并验证拨号两个 CF 边缘 IPv4 获取两个 HTTP/3 样本（[cloudflare-pages-http-observation-2026-11-25.md](../evidence/cloudflare-pages-http-observation-2026-11-25.md)）。
- **免费额度边界**：纯静态资源请求与带宽在 Cloudflare Free 免计量；Free 支持 10 条 active Transform Rules（单条规则即可匹配多个主机并设置多个响应头，[Transform Rules](https://developers.cloudflare.com/rules/transform/)），不触发 Workers / Functions 计费。

### 3.2 核查发现的 4 个关键风险与纠偏

1. **Pages 存在无法关闭的托管 BIC（Browser Integrity Check）**：
   - Cloudflare 官方 [Pages Known issues](https://developers.cloudflare.com/pages/platform/known-issues/#browser-integrity-check-on-pages) 明确：所有 Pages 请求（含自定义域名）都会经过 Cloudflare 托管 `pages.dev` Zone 的 BIC，且 *“You cannot turn off this check for a Pages project”*。原生非浏览器默认 User-Agent 可能收到 `403` / `1010`。
   - **纠偏对策**：① 原生客户端显式设置规范的应用 User-Agent；② **建议优先改用 Cloudflare Workers Static Assets**（同样免费无限静态请求，但**切勿开启 `run_worker_first`**，见 [Workers Static Assets 计费](https://developers.cloudflare.com/workers/static-assets/billing-and-limitations/)），从而在自有 Zone 内完全掌控 BIC。
2. **3 个 CF 域名不保证 ≥2 个独立公网目的 IP**：
   - Cloudflare Free 分配的是共享 Anycast IP（[DNS proxy status](https://developers.cloudflare.com/dns/proxy-status/)），同 Zone 甚至同账号的 3 个独立域名都可能解析到同一组边缘 IP；同一目的 IP 即使经 Anycast 落到不同 PoP，对 NAT 而言仍是同一个目的 IP（[RFC 4787 §4.1](https://www.rfc-editor.org/rfc/rfc4787.html#section-4.1)）。
   - **纠偏对策**：不能按「域名个数」计独立样本，也不能硬编码未分配给该域名的 CF IP（违反 [Cloudflare 条款 §2.2.1(b)](https://www.cloudflare.com/terms/)）。正确做法是按地址族枚举域名实际 DNS 返回、分别对不同远端 IP 建连并记录真实目的 IP（即使单域名返回 2 个不同 IPv4 并分别实拨也可成立），不足 2 个独立目的 IP 时保持 NAT 映射未知并回退备用源。
3. **HTTP/3 端口语义与直连约束**：
   - 原生 HTTP/3 客户端可直接解析 HTTPS URI 拨号 `UDP/443`，无需先发 HTTP/1.1 获取 `Alt-Svc`（[RFC 9114 §3.1](https://www.rfc-editor.org/rfc/rfc9114.html#section-3.1)，Free 支持 [HTTP/3](https://developers.cloudflare.com/speed/optimization/protocol/http3/)）。
   - 但 Cloudflare 官方未明确保证 `cf.edge.client_port` 在 HTTP/3（及路径迁移）下始终严格等价于 QAD 的当前 UDP 源端口语义，**待实测**：必须用同一真实业务 UDP socket、拨号 2 个不同目的 IPv4 并配合抓包核对回显端口一致性。
   - 若未来浏览器需要读取观察响应头，还需返回 `Access-Control-Expose-Headers: X-Observed-IP, X-Observed-Port, X-Observed-Protocol`；客户端必须校验 `2xx` 状态码（Transform Rule 可能作用于错误响应）。
4. **接入现有代码的工作量边界（非简单换 URL）**：
   - 拆开资源类型：当前 `src/resources.rs:396-424` 将所有 `http(s)://` Observation 统一装成 QAD（`UDP/7842` + ALPN `/iroh-qad/0`，见 `vendor/iroh-relay/src/quic.rs:35-36, 325`），不能直接填入 Pages/Static Assets URL。
   - 复用真实打洞 socket：UDP HTTP/3 须复用业务 UDP 绑定，TCP HTTP/1.1 须沿用 `src/tcp_transport.rs:227-245` 与 `src/tcp_observation.rs:15-31` 的监听源端口及保活新鲜度语义。
   - 接入换网刷新与候选发布，并改造 `vendor/iroh/src/socket/stun.rs:373-425` 混合探针调度（当前会并发装配 QAD 与 STUN），才能真正实现「加密观察够用时 STUN 仅作备用」。

---

## 4. 个人自部署 Relay 的 4 套方案详解

### 4.1 方案 1：纯 Cloudflare（Workers + Durable Objects，零主机）
- **架构**：自有域名 → CF Free WAF → Worker 入口 → 单个全局协调 Durable Object（SQLite-backed DO）完整实现 `iroh-relay-v2` 服务端。
- **协议与浏览器可行性**：
  - 经核查 [workerd `http.c++:1212-1258`](https://github.com/cloudflare/workerd/blob/main/src/workerd/api/http.c++#L1212-L1258) 与 [DO WebSocket Hibernation 文档](https://developers.cloudflare.com/durable-objects/best-practices/websockets/)，WebSocket Hibernation API 支持在 101 响应中回显 `Sec-WebSocket-Protocol: iroh-relay-v2`；`/ping` 需返回 `200` + `Access-Control-Allow-Origin: *` + `Cache-Control: no-store`。
  - 必须完整实现 challenge 握手（`handshake.rs:410-471`）、上下行帧类型转换（`4/5 → 6/7`）、ECN/GSO 编码、64 KiB 帧限制、15s 二进制 Ping/Pong（类型 `9 → 10`，因带随机 8 字节 payload，不能用 CF 固定字符串 `setWebSocketAutoResponse` 替代）、背压与断开通知。
  - **关键工程难点**：DO Hibernation 唤醒会重建对象并清空普通内存状态，必须通过 WebSocket attachment 与 `getWebSockets()` 恢复已认证 `EndpointId` 与内存路由表，否则 WebSocket 仍存活但转发失效；原生与浏览器须路由至同一协调 DO 才能互通；`locationHint` 为 best effort（[DO data location](https://developers.cloudflare.com/durable-objects/reference/data-location/#provide-a-location-hint)）；`/ping` 若仅在边缘响应而 `/relay` 进 DO，会造成延迟测量失真。
- **Free 配额核算**：
  - 100,000 billed requests/day（入站 WS 消息按 20:1 折算，全额度仅用于入站 WS 消息时约 **200 万 messages/day**）；13,000 GB-s/day（1 个常活 DO 约 11,059.2 GB-s/day）；单 DO ~1,000 req/s soft limit；128 MB 内存；无出站流量费；Free 仅支持 SQLite-backed DO（[DO pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/)、[DO limits](https://developers.cloudflare.com/durable-objects/platform/limits/#how-much-work-can-a-single-durable-object-do)）。
  - 10 台个人设备全天 15s 空闲心跳约消耗 $10 \times 86400 / 15 / 20 = 2880$ 请求/日（占 Free 约 **2.88%**），轻度打洞/敲门够用，持续大流量中继兜底会撞上限。
- **防蹭用与防绕过**：
  - CF Free WAF Custom Rule 挡在 Worker 前（§5.3 精确规则），未鉴权扫描 0 Worker / 0 DO 消耗；
  - 必须显式设 **`workers_dev = false`** 与 **`preview_urls = false`**，并盘点 Version URLs / Previews 入口（[workers.dev](https://developers.cloudflare.com/workers/configuration/routing/workers-dev/#disabling-workersdev)、[Version URLs](https://developers.cloudflare.com/workers/versions-and-deployments/version-urls/)）；
  - 因同 Zone Worker 子请求访问 Custom Domain 不重评 WAF（[Custom Domains — same-zone subrequests](https://developers.cloudflare.com/workers/configuration/routing/custom-domains/#security-evaluation-of-same-zone-subrequests)），**Worker 入口内部二次校验 token 仍是必需项**；DO 内可叠加最大并发连接数上限与可选 `EndpointId` 白名单。
- **主要风险**：开发与维护成本最高；且 [Cloudflare 自助协议 §2.2.1(j)](https://www.cloudflare.com/terms/) 明文限制未经书面许可的 VPN 或类似代理服务，不宜轻视为无风险灰区；国内必须绑定自定义域名。

### 4.2 方案 2：Cloudflare Tunnel (`cloudflared`) + 自家内网主机
- **架构**：自有域名 → CF Free WAF → Cloudflare Tunnel（`cloudflared`）→ 内网主机 `127.0.0.1:3340` 运行**原版 `iroh-relay`**（纯 HTTP）。
- **配置可行性（源码已实锤）**：
  - 原版 `iroh-relay` 支持「仅监听 `127.0.0.1` 纯 HTTP + 关闭 QAD + 开启 `AccessConfig`」，**不需要 `--dev`**（`--dev` 反而默认绑定 `[::]:3340`，见 `vendor/iroh-relay/src/main.rs:107-135, 588-605, 728-731, 769-774`）。最小配置形状：
    ```toml
    http_bind_addr = "127.0.0.1:3340"
    enable_quic_addr_discovery = false
    enable_metrics = false
    access.shared_token = ["<URL_SAFE_TOKEN>"]
    # 不配置 [tls]
    ```
  - `cloudflared` 完整支持纯 HTTP 源站与 WebSocket 子协议透传（[Tunnel FAQ](https://developers.cloudflare.com/cloudflare-one/faq/cloudflare-tunnels-faq/)、[cloudflared `proxy.go`](https://github.com/cloudflare/cloudflared/blob/master/proxy/proxy.go)）；原版 `iroh-relay` 自带 `/ping` 的 `ACAO: *`、`Sec-WebSocket-Protocol` 回显、`?token=` 解析与 challenge 握手，**服务端零协议开发**。
- **防蹭用**：
  - 外层：CF Free WAF Custom Rule 在进入 Tunnel 前拦截未授权 `/relay`（不占家宽、不进内网）；**切勿套 Cloudflare Access Service Token**（标准 `iroh` 客户端不发 `CF-Access-*` 头）。
  - 内层：本机 `iroh-relay` 仅绑 `127.0.0.1` 并启用 `SharedToken`（兼顾换浏览器）或 `Allowlist(EndpointId)`（固定设备最硬核）+ `limits.client.rx.*` 单连接入站限速。
- **边界与风险**：
  - 无 DO 请求条数上限、无需公网 IP、不暴露家庭 IP；
  - 流量经 CF 边缘双跳且受限于家宽上行带宽；QAD（`7842/UDP`）不走 HTTP Tunnel；Cloudflare 平台更新或网络波动仍可能中断长 WebSocket（`iroh` 自动重连）；同样受 CF §2.2.1(j) 条款及跨境线路波动影响。

### 4.3 方案 3：纯自己部署公网主机（VPS / 公网 IPv6 主机，零 CF）
- **架构**：公网主机 + 域名，分「极简直跑（3A）」与「Caddy / Nginx 前置反代（3B）」两种形态。
- **形态 3A（直跑 `iroh-relay` 监听 `[::]:443`）**：
  - `vendor/iroh-relay/src/main.rs:63-69, 399-473, 627-688` 原生支持 `https_bind_addr`（默认 `[::]:443`）、`cert_mode = Manual / LetsEncrypt / Reloading`。内置 ACME 使用 **TLS-ALPN-01**（`server/http_server.rs:1088-1096`），要求公网 443 可达。
  - 注：Let's Encrypt 自 2026-01 起已正式支持 160 小时短期 IP 证书（[官方公告](https://letsencrypt.org/2026/01/15/6day-and-ip-general-availability/)），浏览器严格要求为「受信任且 SAN 匹配域名或 IP」，但个人部署仍以**域名 + 自动续期**最省心。
- **形态 3B（推荐：Caddy 或 Nginx 反代 + 本机 `127.0.0.1` `iroh-relay`）**：
  - **Caddy 优势**：自动管理公网 TLS（支持 DNS-01 无需 80/443，自动处理 WebSocket 与子协议透传，默认无 `stream_timeout` 断链，重载可用 `stream_close_delay` 缓和；日志支持对 `request>uri` 做 query filter 脱敏 `token`，[Caddy log](https://caddyserver.com/docs/caddyfile/directives/log)）。
  - **Nginx 必配项**：显式 `proxy_http_version 1.1`、转发 `Upgrade`/`Connection`、适当延长 `proxy_read_timeout`（默认 60s 为读取间隔），日志格式改用 `$request_method $uri $server_protocol` 避开 `$request`/`$args` 中的 `?token=`（[Nginx WebSocket](https://nginx.org/en/docs/http/websocket.html)、[Nginx log](https://nginx.org/en/docs/http/ngx_http_log_module.html)）。
  - **两项共坑**：前置层终止 TLS 后**不可继续依赖后端内置 TLS-ALPN-01 ACME**；**不要机械覆盖 `Sec-WebSocket-Protocol` 或重复添加 `Access-Control-Allow-Origin`**（重复 ACAO 会致浏览器 CORS 失败）。
- **关于 QAD（`7842/UDP`）**：
  - 关闭服务端 QAD **不会影响 WSS Relay 协议**；但客户端若仍将该中继作为 `Observation` 使用会触发 QAD 超时告警（`RelayConfig::from(url)` 默认启用 QAD，`relay_map.rs:272-283`），应将其标记为 `DataRelay-only`。若坚持彻底零 CF 自建观察，单台主机仅有 1 个公网 IP，完整对称 NAT 分类物理上仍需 ≥2 个独立公网 IP。
- **纯 IPv6 挂载专项结论**：
  - `iroh-relay` 原生监听 IPv6（`[::]:443`）：
    - **纯 IPv6 便宜 VPS（未封 443）+ 全部客户端均有 IPv6**：可不加前端，直接裸跑 `iroh-relay` + 内置 ACME。
    - **国内家宽公网 IPv6（运营商普遍封 80/443）**：无法走内置 TLS-ALPN-01，需前置 **Caddy（DNS-01 自动领证）+ 高位端口（如 `:8443`）+ DDNS**。
    - **存在纯 IPv4 访问环境（公司网/酒店 Wi-Fi）**：纯 IPv6 无法被纯 IPv4 触达，需前置双栈入口（如方案 3+CF 套 CF 橙云做 IPv4↔IPv6 翻译，或改用方案 2 CF Tunnel）。

### 4.4 方案 3+CF（混合进退版）：公网 VPS + Cloudflare 橙云 CDN
- **架构**：公网 VPS（双栈或纯 IPv6 AAAA 源站）运行原版 `iroh-relay`（可选前挂 Caddy），域名在 Cloudflare DNS 点亮**橙色云朵（Proxied CDN）**。
- **核心优势**：
  - 兼容原生、浏览器与标准 `iroh`，服务端零代码改动；
  - 隐藏 VPS 真实 IP、免费抗 DDoS、边缘 WAF 拦截未授权流量（省 VPS 流量包）；
  - 可将纯 IPv6 源站免费桥接给纯 IPv4 客户端，也可改善直连线路较差的便宜海外 VPS 可达性；
  - **可逆切换**：DNS 切橙云即走 CDN，切灰云（配 Caddy 自动证书）即秒切回方案 3 纯直连，客户端 URL 无需改动。
- **必配与约束**：
  - **源站防绕过**：VPS 防火墙 443 仅放行 Cloudflare 官方回源 IP 段（或开启 Authenticated Origin Pulls），防止扫描到源站 IP 绕过 WAF；
  - **证书模式**：禁用后端内置 TLS-ALPN-01 ACME；极简可用 CF 免费 15 年 Origin CA 证书（`cert_mode = Manual`）+ Full (Strict)，需随时切灰云直连时改由 Caddy 管理 Let's Encrypt 证书；
  - 关闭 QAD `7842/UDP`（CF 免费橙云仅代理 HTTP/WebSocket TCP）；
  - 仍受 CF 晚高峰跨境波动与 §2.2.1(j) 条款制约。

---

## 5. 个人防蹭用鉴权选型与 Cloudflare Free WAF 规则

### 5.1 四种鉴权方式对比（针对个人约 10 台设备 + 浏览器）

| 方式 | 优点 | 实际代价与限制 | 个人部署建议 |
| --- | --- | --- | --- |
| **`SharedToken`**（短随机 URL-safe 字符串，如 32 字节 base64url = 43 字符） | 运维成本最低；天然兼容原生（`Bearer`）与换/清浏览器（`?token=`）；支持多 token 过渡轮换 | 泄露即同权限通行；CLI 无热加载；不自动踢旧连接 | **默认首选** |
| **`Allowlist(EndpointId)`** | 复用既有 Ed25519 握手证明，无共享密钥与 URL query 泄露面 | 每新增设备、清浏览器存储或换浏览器均需登记并重载 | 仅适合设备与浏览器高度固定者 |
| **`AccessConfig::Http`** | 可接入已有管理服务按 `EndpointId` 动态判定 | 核查 `main.rs:303, 321-335`：**只发 `X-Iroh-NodeId`（要求 HTTP 200 正文精确 `"true"`），不转发客户端 `auth_token` / query / 请求头**，且触发在 101 + 握手之后，不能零改代验离线票据 | 仅适合已有管理后端的场景 |
| **离线签名票据（塞进标准 `auth_token`）** | 服务端只配静态公钥，离线验签 | 需实现签发、刷新、时钟、吊销、密钥轮换，且需改造 `ActiveRelayActor` 凭据刷新与扩展服务端 `AccessControl` | **不建议个人部署优先自研** |

### 5.2 服务端 `ClientRequest::auth_token()` 解析边界（`vendor/iroh-relay/src/server.rs:239-275`）
- 同时存在 `Authorization: Bearer` 与 `?token=` 时，**首个匹配 `Bearer` 的头优先**（即使错误也不回退 query）；scheme 大小写不敏感，但不 trim 多余空格（`Bearer  abc` 解析为 `" abc"`）。
- query 参数名 `token` 大小写敏感、执行 form-urlencoded 解码（`+` 变空格）、重复 `?token=a&token=b` 时 **first-wins**。
- 任一 `Authorization` 头 `HeaderValue::to_str()` 失败（非可见 ASCII）则直接返回 `None`。
- **工程结论**：Token 必须严格限定为 URL 安全字符（字母/数字/`-`/`_`），避免浏览器编码后与 WAF（`uri.args` 不做 URL decode）失配；WAF 切忌写模糊 `contains` 或 `any(args["token"] == ...)`。

### 5.3 Cloudflare Free WAF 精确候选规则（方案 1 / 2 / 3+CF 适用）
经核查，Cloudflare Free Custom Rules（5 条上限）支持 `http.request.headers["authorization"]`、`raw.http.request.uri.query`、`http.request.uri.args["token"]`、`any(...)`、`len(...)`、`eq`、`contains`、`starts_with(...)`；正则 `matches` 仅 Business/Enterprise 可用（[Custom Rules availability](https://developers.cloudflare.com/waf/custom-rules/#availability)、[Functions](https://developers.cloudflare.com/ruleset-engine/rules-language/functions/)）。WAF 仅拦截初始 HTTP / WebSocket Upgrade 请求，不检查已建 WebSocket 的后续帧（[Cloudflare WebSockets](https://developers.cloudflare.com/network/websockets/)）。

**推荐收窄为单一规范形式的 Block 规则**（允许裸 `GET /ping`；对 `GET /relay` 仅允许「无 query + 单 Bearer」或「无 Authorization + 精确 `token=<TOKEN>`」；阻断其余全部请求。*注：按官方语法核实，待在真实 Free Zone 执行 API validate*）：

```text
(http.host eq "relay.example.com" and (
  http.request.headers.truncated
  or not (
    (
      http.request.method eq "GET"
      and http.request.uri.path eq "/ping"
      and raw.http.request.uri.query eq ""
    )
    or
    (
      http.request.method eq "GET"
      and http.request.uri.path eq "/relay"
      and (
        (
          raw.http.request.uri.query eq ""
          and len(http.request.headers["authorization"]) eq 1
          and http.request.headers["authorization"][0] eq "Bearer REPLACE_TOKEN"
        )
        or
        (
          raw.http.request.uri.query eq "token=REPLACE_TOKEN"
          and not any(lower(http.request.headers.names[*])[*] eq "authorization")
        )
      )
    )
  )
))
```

---

## 6. 方案综合对比、风险排序与推荐路线

### 6.1 四套 Relay 方案总览

| 维度 | 方案 1：纯 CF Worker + DO | 方案 2：CF Tunnel + 家机 | 方案 3：纯公网主机（推荐 Caddy） | 方案 3+CF：VPS + CF 橙云 CDN |
| --- | --- | --- | --- | --- |
| **额外硬件/费用** | 零主机（Free 额度内 0 元） | 利用家里常开电脑/NAS | 公网 VPS / 家宽 IPv6 | 公网 VPS（含便宜纯 IPv6 机） |
| **服务端开发量** | **高**（重写协议 + 休眠路由恢复） | **零**（原版 `iroh-relay`） | **零**（原版 `iroh-relay`） | **零**（原版 `iroh-relay`） |
| **原生 + 浏览器 + `iroh` 兼容** | 需自行保证（含 101 子协议与 ACAO） | 天然全通 | 天然全通（需合法 TLS 证书） | 天然全通 |
| **IPv4 / IPv6 覆盖** | 双栈（CF 边缘） | 双栈（CF 边缘） | 取决于主机（纯 IPv6 需双栈前置） | 双栈（CF 自动 4↔6 桥接） |
| **防蹭用手段** | WAF + 关 `workers_dev`/`preview_urls` + Worker/DO 内验 | WAF 护家宽 + 本机 `SharedToken`/`Allowlist` | `SharedToken`/`Allowlist` + Caddy 限流与日志脱敏 | WAF 省流量 + 防火墙锁 CF 回源 IP + 本机验签 |
| **配额 / 条款风险** | 有日额度上限 + CF §2.2.1(j) 条款 | 无条数上限，受家宽上行 + §2.2.1(j) | **无第三方配额与条款风险** | 无条数上限，受 §2.2.1(j) 与晚高峰波动 |
| **延迟与吞吐** | 经 CF + DO 软限 ~1,000 req/s | 经 CF 双跳 + 家宽上行受限 | **最低延迟、最高可控吞吐** | 经 CF 一跳；**可点灰云秒切方案 3** |

### 6.2 高优先级风险清单（落地必检）
1. **高危**：原版 `iroh-relay` 缺配置文件静默回退 `Everyone`，且单设环境变量不自动开启鉴权 → 部署验收必测无 token 拒连。
2. **高危**：`limits.accept_conn_limit`/`accept_conn_burst` 未实现 → 需靠前置 Caddy/Nginx/防火墙补连接数防护。
3. **高危**：将 CF Pages/Static URL 误直接塞入现有 `Observation` 会走 QAD 导致观察失效；且 3 域名不能直接等同于 3 个独立目的 IP。
4. **高危**：方案 1 仅靠 WAF 未关 `workers_dev`/`preview_urls` 或未在 Worker 内二次校验会留绕过面；DO 休眠未恢复路由表会致中继哑火。
5. **中高**：CF Pages 不可关闭托管 BIC，可能令原生 Obs 吃 `403/1010`（建议优先测试 Workers Static Assets + 描述性 UA）。
6. **中危**：浏览器 `?token=` 落入反代访问日志、服务端 `main.rs:605-606` 与浏览器 `client.rs:450` debug 日志泄密；前置 TLS 终止挡住内置 TLS-ALPN-01 ACME；`ActiveRelayActor` 重连未刷新旧 token。

### 6.3 推荐排序与下一步最小实测项
- **长期可靠自部署 Relay 排序**：
  1. **首选**：**方案 3（公网 VPS + Caddy + 原版 `iroh-relay` + `SharedToken`）**；若需藏 IP、免费 WAF 省流量或挽救差线路/纯 IPv6 机器，采用 **方案 3+CF（可随时橙云/灰云互切）**。
  2. **次选**：已有常开家机且不愿买 VPS 时，选 **方案 2（CF Tunnel + 本机 `iroh-relay`）**，新增工程量最低。
  3. **末选**：**方案 1（纯 CF Worker + DO）**，仅在完全无主机、接受重写服务端与配额/条款边界时考虑。
- **公共 Obs 独立推进**：不把尚未验证的 HTTP/3 Obs 语义绑成 Relay 路线的前置条件。
- **实施前建议先做的 4 项最小实测**：
  1. **MioCube 客户端凭据装配验证**：补齐原生（`src/resources.rs`）与浏览器（`browser-probe`）的 `auth_token` 装配、origin/URL 规范一致化及 `ActiveRelayActor` 重连换 token 行为。
  2. **原版 `iroh-relay` 鉴权验收**：在目标方案（3 / 3+CF / 2）下实测「无 token 必拒、错误 token 必拒、原生 `Bearer` 与浏览器 `?token=` 均通、日志无明文 token 泄露」。
  3. **Cloudflare Free WAF 语法与双端实测**：若使用方案 2 / 3+CF / 1，在真实 Free Zone 校验 §5.3 表达式并实测原生与浏览器均不被误拦、未授权请求 0 穿透。
  4. **Obs 真机语义实测**：以 **Workers Static Assets**（关闭 `run_worker_first`）配合 Response Header Transform Rule，从同一真实业务 UDP socket 拨号 2 个不同解析 IPv4 并抓包核对 `X-Observed-Port` 与实际外网源端口一致后，再决定调低 STUN 优先级。
