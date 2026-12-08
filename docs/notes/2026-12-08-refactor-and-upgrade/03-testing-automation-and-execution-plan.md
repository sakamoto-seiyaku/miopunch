# 分册 03：测试瘦身、构建自动化、异构模型路由与 43 微包并行施工图

本分册落地“缓存体积可控（71G → 25~35G 稳态）、测试极速全自动、开发工具链顺滑、**消除单任务过载木桶效应**”的精确工程方案与 43 个等重微包（Micro-Packets）并行调度表。

---

## 一、 开发体验与构建/验证自动化改造

1. **现代化一键增量 WASM 构建（改造 [`scripts/build_browser_client.py`](../../../scripts/build_browser_client.py)）**：
   - 默认模式免手工 `--inputs` SHA256 JSON、免打包 `source.tar.gz`，在 `cargo_cache` 共享锁下直接增量编译 `browser-probe` (`wasm32-unknown-unknown`)，调用 `.artifacts/tools/wasm-bindgen/0.2.129/wasm-bindgen` 原地刷新 `browser-probe/pkg/` 并写入输入指纹 `browser-probe/pkg/.stamp.json`；
   - 所有 Browser 测试启动前自动校验 `.stamp.json`，彻底根除陈旧 `.wasm` 假绿灯。
2. **统一分层自动化验证入口（新增 `scripts/verify.py` / 扩展 `cargo_cache.py`）**：
   - **Manifest 漂移秒检（0.05s）**：自动校验根 `Cargo.toml` 与 `platform/nsh-onboarding/Cargo.toml` 的 `[patch.crates-io]` 及共享依赖版本严格同步；
   - **`verify l1`（`< 15s`）**：跑 `miocube-types`、`miocube-core`、`miocube-onboarding --lib`（UI + `FakeHost`）、`vendor` 核心算法单测及 `browser-probe/harness/*.test.mjs`；
   - **`verify l2`（`1~2 min`）**：单次批量编译运行 **6 个自包含集成测试套件** + 增量校验 WASM `pkg/`；
   - **`verify l3`（`3~5 min`）**：自动拉起并回收 3 套最小 Docker 容器正例（内核 NAT3/NAT4 打洞切路、本地 Mosquitto+Ergo+Relay 冷启动、Headless Chromium WASM ↔ `miopunch-client` 全链路）。
3. **编译缓存可控瘦身（71.3 GiB → 25~35 GiB 稳态）**：
   - 可执行目标从 **111 个（99 测试 + 12 工具 bin）硬砍至 `≤ 10` 个（4 个核心 bin + 6 个聚合测试套件）**（聚合套件采用 `tests/<suite>_it.rs` 薄壳 + `tests/<suite>_it/*.rs` 子文件目录结构，既支持多 Agent 零冲突并发写子文件，又只链接成 1 个 ELF 二进制）；
   - 淘汰 ~65 条重复崩溃打点测试并收敛分裂的测试 Feature 编译图，消除 57 处 `#[path]` 双重 IR。

---

## 二、 五档异构 Fast 模型能力路由与防过载硬配额

由当前主线程（Carbon）担任唯一总指挥（Coordinator），混合调度 **Antigravity 内置子代理（`flash` / `pro` [Neo]）** 与 **`bili codex -- exec` 多槽位隔离并发 Worker（`gpt-6.1-terra` / `gpt-6.2-sol` / `gpt-6.2-astra`）**。

### 1. 单包刚性防爆仓配额与模型匹配表

> **推理等级硬约定**：为保障模型代码质量，严禁压低推理等级——`gpt-6.2-sol` 与 `gpt-6.2-astra` 统一使用 `model_reasoning_effort=high`，`gpt-6.1-terra` 统一使用 `model_reasoning_effort=max`（均搭配 `service_tier=fast`）。

| 档位 | 执行通道与精确模型参数 | 单包硬限额（触线强制再拆） | 专属任务类型 |
| :--- | :--- | :--- | :--- |
| **T0 机械快刀** | AGY `invoke_subagent`<br>`Model: "flash"` | 读 `≤ 2,000L`<br>改/删 `≤ 6` 文件 | 纯删废弃 bin / 化石测试、纯内存单测原样剪切追加、`color-moved` 初筛 |
| **T1 熟练流水线** | `bili codex -- exec`<br>`-m gpt-6.1-terra`<br>`-c service_tier=fast -c model_reasoning_effort=max` | 读 `≤ 2,800L`<br>写 `1 ~ 3` 文件<br>净改 `≤ 450L` | 常规模块搬迁改 `use` 路径、常规测试接入现成 `local_resources` 夹具、单点简单编译报错修复 |
| **T2 双主力中坚 & 跨家族互审** | **A 路**：`bili codex -- exec -m gpt-6.2-sol -c service_tier=fast -c model_reasoning_effort=high`<br>**B 路**：AGY `invoke_subagent` `Model: "pro"` (**Neo**) | 读 `≤ 3,400L`<br>写 `1 ~ 2` 文件<br>净改 `≤ 500L` | • 并发写码对半分流（物理隔离双平台 API 并发池）：`3,000L+` 大模块拆测试搬迁、按预标行号外提 `iroh` 子域、Python 构建/验证脚本、NSH UI 脱钩 + `FakeHost`<br>• **跨家族交叉只读双审**：`gpt-6.2-sol (-s read-only)` 与 `Neo (research)` 交叉互审 `Standards` 与 `Spec` |
| **T3 核心手术刀** | `bili codex -- exec`<br>`-m gpt-6.2-astra`<br>`-c service_tier=fast -c model_reasoning_effort=high` | **聚焦单点切口**<br>写 `1 ~ 2` 核心文件<br>净改 `≤ 350L` | • `miocube-types` 纯契约与 `miocube-core` 4 处消环 Trait<br>• `6,009L` `native_service_streams.rs` 活覆盖甄别提取<br>• `noq-proto` `9,447L` 多路径 `StreamAffinity` 桥接与 BBRv3 融合<br>• `iroh 1.6` Relay v3 删 `+609L` 旧队列挂资源钩子<br>• `p2panda 0.8.2` HAMT 树合并 & **`PATCH_LEDGER` 终审核销** |

### 2. 标准 Prefix-Matchable 后台并发命令形状与微批次节拍
- **写码 Worker 固定形状**（`BypassSandbox: true`，`WaitMsBeforeAsync: 500`，每个进程由 `bili` 自动分配 `.codex-bili-sN` 独立槽位与随机本地端口）：
  `rtk proxy /home/js/.nvm/versions/node/v24.15.0/bin/bili codex -- exec --ephemeral -s workspace-write -m <SLUG> -c service_tier=fast -c model_reasoning_effort=<EFFORT> -o <REPORT_FILE> <PROMPT_TEXT_OR_STDIN>`
- **只读审查 Reviewer 固定形状**：将 `-s workspace-write` 替换为 **`-s read-only`**（OS 沙箱级锁死只读）。
- **微批次节拍（Micro-Batching）**：每批次同时并发 **`4 ~ 6` 个零文件交集微包**（如 3~4 个 `bili codex` + 1~2 个 AGY `Neo`/`flash`）→ 全部返回后主控跑 **1 次 5 秒级 `cargo_cache.py quick`** → 秒过即发下一微批 → 阶梯合拢后主控跑**唯一 1 次** `gate --with-windows` + `verify l1/l2/l3` + 三轴跨家族只读审查 → 原子 `git commit` 封板。

---

## 三、 五阶梯 43 个等重微包（Micro-WPs）施工总表

### 阶梯 1：工具链自动化、二进制 `13→4` 与测试 `99→6` 收口（1 前置包 + 15 等重微包，分 3 个微批推进）
- **前置 `WP-1.0` [`gpt-6.2-sol`]**（2 分钟）：建立 `tests/common/mod.rs`（强制本地 `ResourceConfig` 构造器禁连公网 number0 + 进程内环回 MQTT/IRC 夹具）及 6 个 `tests/*_it.rs` 10 行顶层模块壳。
- **微批 1A（清理、脚本与 L1 下沉，5 路并发）**：
  - `WP-1.1` [`flash`]：纯删 9 个废弃 `src/bin/*`、`browser-probe/prototype-web/`、`tests/*_consumers/` 及 18 个已定死传输化石 `tests/*.rs`，同步清理 `tools/native/Cargo.toml`、`build_native_client.py`、`build_android_pair.py`。
  - `WP-1.2` [`gpt-6.2-sol`]：改造 `scripts/build_browser_client.py` 免 `--inputs` 增量刷新 `pkg/.stamp.json` + 编写 `scripts/verify.py`（Manifest `[patch]` 防漂移 + `l1/l2/l3` 驱动）。
  - `WP-1.3` [`flash`]：L1 下沉 A 组（6 个纯内存文件 ~2.1kL：`irc_datagram`、`mqtt_datagram`、`legacy_nat_scheduler`、`rtc_association`、`rtc_ice_profile`、`unified_path_selection`）迁入对应 `src/*.rs` 并删原文件。
  - `WP-1.4` [`gpt-6.1-terra`]：L1 下沉 B 组（5 个纯内存文件 ~2.2kL：`clipboard_guest_projection`、`clipboard_lifecycle`、`clipboard_relay`、`desktop_input_layout`、`device_operations`）迁入并删原文件。
  - `WP-1.5` [`Neo`]：L1 下沉 C 组（5 个纯内存文件 ~2.4kL：`auth_compatibility`、`management_auth`、`service_policy`、`sqlite_pool_shutdown`、`management_store` 纯内存用例）迁入并删原文件。
- **微批 1B（传输、信令、RTC 与准入套件，5 路并发）**：
  - `WP-1.6` [`gpt-6.1-terra`]：`transport_it` 子集 1（`address_scope_and_udp_probing`、`udp_observation`、`udp_portmap`、`tcp_direct` ~2.9kL → `tests/transport_it/direct_and_scope.rs`）。
  - `WP-1.7` [`gpt-6.2-sol`]：`transport_it` 子集 2（`connection_path_selection`、`nat_assist_coordination`、`path_maintenance` 去重 ~3.3kL → `tests/transport_it/path_maintenance.rs`）。
  - `WP-1.8` [`Neo`]：`signaling_it`（`mqtt_upgrade`、`irc_*`、`contact_member_priority`、`member_relay`、`default_member_data_relay` ~2.8kL，接入进程内 Broker 拔除外部 `MIOPUNCH_MQTT_BROKER`）。
  - `WP-1.9` [`gpt-6.2-sol`]：`rtc_it`（唯一 `rtc-probe` 套件 ~3.1kL：`rtc_invalidation`、`rtc_control_release`、`unified_connection`、`browser_wss_member_relay`）。
  - `WP-1.10` [`gpt-6.1-terra`]：`admission_it`（`restricted_endpoint`、`native_restricted_admission`、`admission_gate`、`manual_admission`、预码/托管 ~3.2kL；删 `unified_admission_story`）。
- **微批 1C（管理、服务套件与 Browser/Docker Labs 收口，5 路并发）**：
  - `WP-1.11` [`gpt-6.2-sol`]：`management_it` 子集 1（`offline_replica` 砍掉重复崩溃子进程打点、`management_recovery`、`resources` ~3.3kL → `tests/management_it/recovery_and_replica.rs`；删 `management_auth_cost`、`p2panda_resolution`）。
  - `WP-1.12` [`Neo`]：`management_it` 子集 2（`admission_rotation`、`network_maintenance`、`network_migration`、`revocation` ~3.4kL → `tests/management_it/rotation_and_lifecycle.rs`）。
  - `WP-1.13` [`gpt-6.2-astra`]：**单包攻坚** `6,009L` `tests/native_service_streams.rs`，提取未被覆盖的本机多路复用正例入 `tests/services_it/multiplex_streams.rs`，删原巨无霸文件与 `device_effects.rs`。
  - `WP-1.14` [`gpt-6.1-terra`]：`services_it` 子集 2（`client_host_*`、`file_transfer_lifecycle`、`port_forward`、`terminal`、`web`、`desktop_*` ~3.0kL，全部注入本地 `ResourceConfig` → `tests/services_it/host_services.rs`）。
  - `WP-1.15` [`gpt-6.1-terra`]：收口 `browser-probe/harness/*` (`44→7`，为 `client-onboarding.mjs` 加 `.stamp.json` 强校验) 与 `scripts/labs/*` (`20→2` 套容器正例，删 30+ 协议负例)。

---

### 阶梯 2：`vendor/` 90% 旁路外提瘦身 + 内化 `mdns`（主控脚本 0.2s 预标行号 + 9 个等重微包，分 2 个微批推进，100% Move-Only）
- **微批 2A（5 路并发）**：
  - `WP-2.1` [`gpt-6.1-terra`]：内化 `iroh-mdns-address-lookup` (477L) → `src/mdns_lookup.rs`，删该 fork 与 `vendor/*/` 下 6 个残留子 `Cargo.lock`，同步双 Manifest `[patch.crates-io]`。
  - `WP-2.2` [`gpt-6.1-terra`]：`vendor/netwatch/src/interfaces.rs` (1,642L) 外提 `src/address_scope.rs`。
  - `WP-2.3` [`Neo`]：**独立单包** `vendor/noq/src/connection.rs` (2,777L) 外提 `src/miocube_ext.rs`（原文件压至 ~65L）。
  - `WP-2.4` [`gpt-6.2-astra`]：**独立单包** `vendor/noq-proto/src/connection/mod.rs`（按预标行号直取 `+1,868L` 新增块）外提 `MiocubeConnFields` 与方法至 `src/connection/miocube_ext.rs`（原文件压至 ~220L）。
  - `WP-2.5` [`gpt-6.2-sol`]：`vendor/iroh/src/socket/remote_map/remote_state.rs` (4,738L，按预标行号) 外提 `miocube_ext.rs` + `RemoteStateMessage::MioCube` 单变体委托。
- **微批 2B（4 路并发）**：
  - `WP-2.6` [`gpt-6.2-sol`]：`vendor/iroh/src/socket.rs` (5,036L，按预标行号) + `mapped_addrs.rs` 外提 `socket/miocube_ext.rs`。
  - `WP-2.7` [`Neo`]：**独立单包** `vendor/iroh/src/endpoint.rs` (5,126L，按预标行号) 外提 `endpoint/miocube_ext.rs`。
  - `WP-2.8` [`gpt-6.1-terra`]：**独立单包** `vendor/iroh/src/endpoint/connection.rs` (2,060L) + `tls.rs` + `protocol.rs` 外提薄扩展。
  - `WP-2.9` [`gpt-6.2-sol`]：`vendor/iroh/src/socket/transports.rs` (2,007L) + `transports/relay/actor.rs` (`+463L` 改动) 外提 + 汇总生成全仓 `vendor/PATCH_LEDGER.md`。

---

### 阶梯 3：双包切分（`miocube-types` + `miocube-core`）、UI 脱钩与清零 57 处 `#[path]`（2 先导包 + 8 等重微包）
- **先导微批 3.0（2 路 `gpt-6.2-astra` 并发）**：
  - `WP-3.0A` [`gpt-6.2-astra`]：创建 `crates/miocube-types`（100% 纯 `serde`：`NodeId`、`MemberAccess`、纯净宿主 DTO、`HostControl` Trait）。
  - `WP-3.0B` [`gpt-6.2-astra`]：创建 `crates/miocube-core` 空壳，先行切开 4 处反向引用（`MemberContactBook` Trait、传输 ID 常量下沉、剥离 2 条 SQLite 落盘单测）。
- **主体微批 3A & 3B（每批 4 路并发，共 8 个等重微包）**：
  - `WP-3.1` [`gpt-6.2-sol`]：NSH UI 脱钩（替换 `platform/nsh-onboarding` / `user_protocol.rs` / `client_commands.rs` 中的 `p2panda_auth::Access` / `EndpointId` / `VerifyingKey`，移除 `nsh-onboarding` 的 `p2panda-auth` 依赖，按 Feature 解耦 UI 库与后台服务入口，补 `FakeHost` L1 单测）。
  - `WP-3.2` [`gpt-6.1-terra`]：核心搬迁 A（身份、秘密、恢复卡、备份、预码、托管 ~12 个中小文件，~3.2kL）。
  - `WP-3.3` [`gpt-6.1-terra`]：核心搬迁 B（准入证明、历史/轮换线缆帧、管理鉴权、副本快照、资源表 ~11 个中小文件，~3.4kL）。
  - `WP-3.4` [`Neo`]：核心搬迁 C（**专啃** `connection_coordinator.rs` 3,354L + `connection_recovery_core.rs` 528L，顺手分离内嵌大单测）。
  - `WP-3.5` [`gpt-6.2-sol`]：核心搬迁 D（`path_selection.rs` 2,377L + `session_maintenance.rs` 684L + `endpoint_crypto.rs` + `control_protocol.rs`，~3.6kL）。
  - `WP-3.6` [`gpt-6.1-terra`]：核心搬迁 E（`rtc_transport.rs` 1,316L + `ActualDequeueBarrier` + `shared_member_relay.rs` 944L + `mqtt/irc_datagram` + `member_*_wire`，~3.5kL）。
  - `WP-3.7` [`Neo`]：核心搬迁 F（**专啃** `file_transfer.rs` 3,132L + `business_channel.rs` 2,267L，顺手分离内嵌单测）。
  - `WP-3.8` [`gpt-6.1-terra`]：核心搬迁 G（`service_policy`、`service_protocol`、`clipboard.rs` 及桌面/终端/Web/端口转发 `*_wire` ~3.8kL + 清空 `browser-probe/src/lib.rs` 全部 57 行 `#[path]`）。
  - *主控合流接线*：统一更新 `crates/miocube-core/src/lib.rs` 并收敛根 `src/lib.rs` 60+ 内部模块为 `pub(crate)`。

---

### 阶梯 4：传输底座升至最新 `iroh 1.6.0` + `noq 1.6.0`（严格分前后两拍，共 9 个微包）
- *主控前置*：建 `vendor-upstream` 导入原版 `.crate`（`p2panda` 暂锁 `0.7.1`），单次三目标 `cargo fetch` 刷双锁，先跑 `git merge --no-commit` 自动合并 90% 无冲突文件。
- **拍 4.1（`vendor/` 底座冲突与桥接，6 路并发）**：
  - `WP-4.1A` [`gpt-6.1-terra`]：`netwatch 0.20.x` + `portmapper 0.20.x` + `swarm-discovery 0.6.6+`（删已修补丁）。
  - `WP-4.1B` [`gpt-6.2-astra`]：**单点攻坚** `noq-proto 1.6.0` `connection/` & `streams/`（将上游 `StreamAffinity` 桥接至自研无损多路径抽帧回退与 `MemberCredit`）。
  - `WP-4.1C` [`gpt-6.2-astra`]：**单点攻坚** `noq-proto 1.6.0` `congestion/bbr3/`、`packet_witness` 与 `noq 1.6.0`（确认 `GHSA-58v7-prvq-5462` 合入且 BBRv3 修正完好）。
  - `WP-4.1D` [`gpt-6.2-astra`]：**单点攻坚** `iroh 1.6.0` `transports/relay` + `iroh-relay 1.6.0`（吃进 `Relay v3`，**删掉本地 `+609L` 重复 `RelaySendRoute`**，挂 ~50L 资源策略钩子）。
  - `WP-4.1E` [`gpt-6.2-sol`]：`iroh 1.6.0` `endpoint/` 与 `address_lookup` 合并适配。
  - `WP-4.1F` [`Neo`]：`iroh 1.6.0` `socket/` 与 `remote_map/` 合并适配 + 更新 `vendor/PATCH_LEDGER.md`。
- **拍 4.2（主控跑 `check` 提取精确报错后，3 路并发秒修上层）**：
  - `WP-4.2A` [`gpt-6.2-sol`]：`crates/miocube-core/*`；`WP-4.2B` [`Neo`]：根包 `src/*`；`WP-4.2C` [`gpt-6.1-terra`]：`browser-probe/*` & `tests/*`。

---

### 阶梯 5：同步底座升至最新 `p2panda 0.8.2` + 缓存瘦身收官（前后两拍共 5 个微包 + 终验）
- *主控前置*：向 `vendor-upstream` 导入 `p2panda 0.8.2` 原版并单次三目标 `cargo fetch`。
- **拍 5.1（底座合并，2 路 `gpt-6.2-astra` 并发）**：
  - `WP-5.1A` [`gpt-6.2-astra`]：核验摘除 `vendor/p2panda-sync` 回官方版 + 合并 `vendor/p2panda-auth 0.8.2`（保留 290L HAMT `members.rs` + `process_checked`）。
  - `WP-5.1B` [`gpt-6.2-astra`]：合并 `vendor/p2panda-net 0.8.2`（保留 `EndpointAccess` 受限端点，吃进 `#1612` 同步会话防内存泄漏重写；更新 `PATCH_LEDGER.md`）。
- **拍 5.2（主控跑 `check` 提取报错后，3 路并发秒修上层）**：
  - `WP-5.2A` [`gpt-6.2-sol`]：`crates/miocube-core/*`；`WP-5.2B` [`Neo`]：根包 `src/*`；`WP-5.2C` [`gpt-6.1-terra`]：`browser-probe/*` & `tests/management_it/*`。
- **收官终验**：跨家族三轴终审（`Neo` Spec + `gpt-6.2-sol` Standards + `gpt-6.2-astra` `PATCH_LEDGER` 全勾销）→ `cargo_cache.py prune` 验证热缓存稳态压回 **`25~35 GiB`** 且二次 `gate` 零重编 → `verify l1/l2/l3` + `build_nsh_windows.py --debug` 全绿 → 最终 1 次 L4 物理真机封板终验。
