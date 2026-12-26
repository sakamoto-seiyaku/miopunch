# 分册 02：模块分层、UI 脱钩与 `vendor/` 底座拆分图纸

本图纸定义本次重构的目标包拓扑、跨包循环依赖切口、NSH UI 脱钩方式以及 12 个 `vendor/` 包的物理拆分与升级路径。

---

## 一、 目标四层 Workspace 拓扑（核心双包 + 2 个零重依赖共享薄叶包）

```
[薄交互外壳层]     platform/nsh-onboarding (Win UI 库彻底脱钩 iroh/p2panda；仅最终 exe bin 壳挂服务入口)
                   platform/windows-share-shell  │  crates/miocube-share-ipc (Win 屏幕共享薄 IPC 帧叶包，清零跨包 #[path])
                   platform/browser (Web UI / JS) │  (未来) miocube-cli (薄 IPC 客户端，1s 编译)
───────────────────────────────────────────────────┴──────────────┬───────────────────────────────────────
  ★ Seam 3: Host Control Seam  (NamedPipe / UDS IPC Adapter  <──>  In-Memory FakeHost Adapter)
──────────────────────────────────────────────────────────────────┼───────────────────────────────────────
[零重依赖契约包]   crates/miocube-types  (仅依赖 serde / serde_json / thiserror，冷编译 < 1.5s)
                   • 自有领域值类型：NodeId / NetworkId / MemberAccess (替代 UI 中的 p2panda_auth::Access)
                   • 统一宿主控制 DTO (请求 / 响应 / 状态快照 / 错误码) 与 HostControl Trait
──────────────────────────────────────────────────────────────────┼───────────────────────────────────────
[平台宿主适配层]   miopunch-native-probe (原根包瘦身：SQLite / 原生网卡 / WinService+Agent / 媒体 / Tmux)
                   browser-probe         (WASM 宿主适配：IndexedDB / WebSocket / WebRTC DataChannel)
──────────────────────────────────────────────────────────────────┼───────────────────────────────────────
  ★ Seam 2: Cross-Platform Core Seam  (Native Runtime & WASM Runtime  <──>  Deterministic Sim Adapter)
──────────────────────────────────────────────────────────────────┼───────────────────────────────────────
[跨端共享深核心]   crates/miocube-core   (收编全部 57+ 处 #[path] 共享文件！linux + windows + wasm32 同构)
                   • 身份/准入/预码/托管/轮换/撤权/ServicePolicy/恢复卡/备份纯状态机与因果校验
                   • 多路径选择/连接预算/恢复协调核心 + 8 大成员服务协议帧 (*_wire) 与流状态机
──────────────────────────────────────────────────────────────────┼───────────────────────────────────────
  ★ Seam 1: Vendor Extension Seam  (90% miocube_ext.rs / address_scope.rs 旁路模块 + 10% 原文件薄钩子)
──────────────────────────────────────────────────────────────────┴───────────────────────────────────────
[最新底座传输核]   vendor/ (iroh 1.6.0 + noq 1.6.0 + p2panda 0.8.2 + netwatch/portmapper 0.20.3 + swarm-discovery 0.6.6)
                   + crates/miocube-mdns (单模块叶包：供根包 src/mdns_lookup.rs 与 p2panda-net 共享，消除 vendor 反向依赖)
                   *(删除 iroh-mdns-address-lookup；核验保留 p2panda-sync 0.8.2 WASM native-sqlite 隔离；原位冻结 js-sys 0.3.106)*
```

> **偏离说明（相对分册 01 B1「新增且仅新增 2 个核心子包」）**：在实施合流中，为彻底落实「清零全仓跨 crate `#[path = "../..."]` 旁路挂载」且不引入重复源码或 `vendor/ → 根包` 反向依赖，除 `crates/miocube-types` 与 `crates/miocube-core` 两大核心分层包外，额外抽提了两个极薄单用途叶包 `crates/miocube-mdns`（承接原 `iroh-mdns-address-lookup` 协议引擎供 `miopunch-native-probe` 与 `vendor/p2panda-net` 共享）与 `crates/miocube-share-ipc`（承接 `platform/nsh-onboarding` 与 `platform/windows-share-shell` 间单文件屏幕共享 IPC 契约）。两者均为单一职责薄叶包，不构成新的业务分层。

---

## 二、 关键接缝的精确切口清单（消除循环依赖与跨层泄漏）

### 1. NSH UI 彻底拔除底层协议库耦合（3 处精确改造）
1. **消除唯一直接 `p2panda` 引用**：将 [`platform/nsh-onboarding/src/node.rs:23`](../../../platform/nsh-onboarding/src/node.rs#L23) 的 `use p2panda_auth::Access;` 替换为 `miocube_types::MemberAccess`，从 [`platform/nsh-onboarding/Cargo.toml`](../../../platform/nsh-onboarding/Cargo.toml#L22) 删除 `p2panda-auth` 依赖。
2. **净化宿主 IPC DTO**：将 [`src/windows_service/user_protocol.rs`](../../../src/windows_service/user_protocol.rs) 与 [`src/client_commands.rs`](../../../src/client_commands.rs) 中的 `iroh::EndpointId` / `iroh::EndpointAddr` / `p2panda_core::VerifyingKey` 替换为 `miocube-types` 的纯值 DTO（在 `miocube-core` 实现与 `iroh_base` / `p2panda_core` 的 `From`/`TryFrom` 互转），将纯 DTO 下沉至 `crates/miocube-types`。
3. **UI 库与后台服务运行时按 Feature 解耦**：将 NSH 的纯界面与 IPC 客户端逻辑与 `MioCube-Onboarding.exe` 的 `--service` / `--desktop-agent` 后台节点托管入口在 Feature 边界上分离，使日常 `quick --nsh` 与 `miocube-onboarding --lib` UI 状态机单测无需编译链接重型网络栈即可秒级完成。

### 2. `crates/miocube-core` 清零 57 处 `#[path]` 的 4 处消环切口
经全量 AST 引用扫描，将 [`browser-probe/src/lib.rs`](../../../browser-probe/src/lib.rs) 挂载的 55 个 `src/*.rs` 文件 + 反向挂载的 `pending_management.rs` + `codec.rs` 迁入 `crates/miocube-core` 时，Native 目标下**仅有以下 4 处反向引用指回根包**，按如下标准手术一次性斩断：

| 源文件与行号（已迁入 `crates/miocube-core`） | 原存反向引用 | 精确解耦动作 |
| :--- | :--- | :--- |
| [`crates/miocube-core/src/path_selection.rs`](../../../crates/miocube-core/src/path_selection.rs) | `tcp_transport::DATA_TRANSPORT_ID`、`member_transport::DATA_TRANSPORT_ID`、`TcpTransport::socket_addr` | 将两个 `u64` 传输层常量与纯字节地址解析函数直接下沉至 `miocube-core`（零 OS I/O）。 |
| [`crates/miocube-core/src/connection_coordinator.rs`](../../../crates/miocube-core/src/connection_coordinator.rs) | `Option<Arc<crate::member_contacts::MemberContacts>>` | 在 `miocube-core` 定义窄回调接口 `pub trait MemberContactBook: Send + Sync`，根包 `MemberContacts` 实现并注入 `Arc<dyn MemberContactBook>`。 |
| [`crates/miocube-core/src/rtc_transport.rs`](../../../crates/miocube-core/src/rtc_transport.rs) | `crate::rtc_actual_dequeue_fixture::ActualDequeueBarrier` | 纯内存 `Mutex`/`Notify` 测试同步屏障，随 `rtc_invalidation_fixture.rs` 一并迁入 `miocube-core`（`feature = "rtc-probe"`）。 |
| [`crates/miocube-core/src/admission_history_wire.rs`](../../../crates/miocube-core/src/admission_history_wire.rs)<br>[`crates/miocube-core/src/service_protocol.rs`](../../../crates/miocube-core/src/service_protocol.rs) | 仅在文件底部 `#[cfg(test)]` 中引用 `ManagementStore`（SQLite） | 模块本体无阻碍迁入 `miocube-core`；仅将这两条测 SQLite 落盘持久化的用例归入根包 / `management_it` 套件。 |

### 3. 根包收敛与巨无霸文件拆解
- **可见性大收敛**：`miocube-core` 承接跨端模块后，根包 [`src/lib.rs`](../../../src/lib.rs) 顶层 75+ 个 `pub mod` 收敛隐藏为 `pub(crate)`，仅公开原生宿主启动与 6 大 L2 聚合测试套件所需的深模块入口。
- **超大文件瘦身**：对触及的 > 2,500 行超大文件（如 `connection_coordinator.rs`、`file_transfer.rs`、`user_bridge.rs`、`native_clipboard.rs` 等），优先将内嵌的大段 `#[cfg(test)]` 拆分为同模块独立 `tests.rs` 子文件，降低编译增量粒度与多 Agent 并发冲突面。

---

## 三、 `vendor/` 12 包旁路拆分与上游升级图纸

### 1. 逐包处置定案表

| `vendor/` 包 | 当前基线 → 目标版 | 拆分与升级动作 |
| :--- | :--- | :--- |
| `iroh-mdns-address-lookup` | `0.5.0` → **删除 fork** | 从 `vendor/` 与 `[patch.crates-io]` 移除；核心协议实现内化至薄叶包 `crates/miocube-mdns`，原生层 `src/mdns_lookup.rs` 与 `vendor/p2panda-net/src/mdns/` 直接引用，零跨包 `#[path]`。 |
| `js-sys` | `0.3.106` → **原位冻结** | 保留 `10 ms`（RAIL 帧应用预算）浏览器让出队列扩展，匹配离线 `wasm-bindgen 0.2.129` ABI，不升级不裸删（同时保留 `src/lib.rs` 中 Promise `null`/`undefined` 与 TypedArray 复制初始化补丁，见 `vendor/js-sys/UPSTREAM.md`）。 |
| `p2panda-sync` | `0.7.1` → **`0.8.2` (核验保留薄补丁)** | 经核验上游 `0.8.2` 仍无条件启用 `p2panda-store/sqlite` 导致 `wasm32-unknown-unknown` 编译链接失败，故升级至 `0.8.2` 并保留 `native-sqlite` WASM feature 隔离、零拷贝字节统计及 3 个协议文件的取消安全发送/双向交换/live-mode 驱动补丁（记入 `vendor/PATCH_LEDGER.md`）。 |
| `netwatch` | `0.19.3` → **`0.20.x`** | 将 `interfaces.rs` 中 `+1,140` 行三层 `AddressScope` 分类引擎与单测抽为独立 `src/address_scope.rs`，原文件改动压至 `< 350` 行后三路合并。 |
| `portmapper` | `0.19.3` → **`0.20.x`** | 保持 97 行薄补丁（`deactivate_and_wait` + RFC 6886 NAT-PMP 零端口释放）直接平移。 |
| `swarm-discovery` | `0.6.3` → **`0.6.6+`** | 删除 `0.6.6` 已修的 `TTL=120`/无默认路由容错/GC 停止泄漏补丁，仅保留 ~300 行网卡热增删与 IPv6 `receive_scope`/`ENOBUFS` 驱逐。 |
| `noq-proto` | `1.3.0` → **`1.6.0`** | 将 `connection/mod.rs` (`+1,868` 行) 扩展方法与 11 个扩展字段抽入 `src/connection/miocube_ext.rs` (`MiocubeConnFields`)，原文件压至 `~220` 行；合入 `GHSA-58v7-prvq-5462` 修复，保留自研按流多路径调度、`MemberCredit` 控制池、同路 `PATH_ACK` 与 BBRv3 修正（外层兼容上游 `StreamAffinity` 签名）。 |
| `noq` | `1.3.0` → **`1.6.0`** | 将 `connection.rs` (`+845` 行) 扩展抽入 `src/miocube_ext.rs`，原文件压至 `~65` 行后合入 `1.6.0`。 |
| `iroh-relay` | `1.2.0` → **`1.6.0`** | 保持 `+189` 行极薄补丁（BBRv3/SNI 分片/观测地址），无冲突升级吃进 **`Relay Protocol v3`**。 |
| `iroh` | `1.2.0` → **`1.6.0`** | 按 `endpoint/miocube_ext.rs`、`socket/miocube_ext.rs`、`socket/remote_state/miocube_ext.rs`、`socket/transports/miocube_ext.rs` 外提 + `RemoteStateMessage::MioCube(...)` 单变体委托（28 个原文件从 `+9,903` 行压至 `< 1,100` 行）；升 `1.6.0` 时**删除本地重复的 `+609` 行 `RelaySendRoute` 队列重写**，改用上游原生单中继满队列隔离并挂 ~50 行资源策略钩子。 |
| `p2panda-auth` | `0.7.1` → **`0.8.2`** | 独立保留 `src/group/crdt/members.rs` (290 行 HAMT 结构共享成员树) + `process_checked` 因果前态校验并对齐 `0.8.2`。 |
| `p2panda-net` | `0.7.1` → **`0.8.2`** | 保留 `src/iroh_endpoint/access.rs` (110 行 `EndpointAccess` 受限端点包装)，吃进 `0.8.2` `#1612` 同步会话防内存泄漏重写。 |

### 2. 常态化跟进上游基础设施
1. **`vendor-upstream` 纯原版孤儿分支**：每次导入官方未修改的 `.crate` 源码提交至该分支（不建 worktree 编译），主分支通过 `git merge` 自动完成 90% 非重叠三路合并。
2. **`vendor/PATCH_LEDGER.md` 薄钩子核销台账**：登记每个上游原文件内残留的薄钩子位置、不变量用途与对应守护单测；任何版本升级必须逐笔勾销台账方可合入。
3. **Manifest 自动对齐校验**：在构建门禁中自动断言根 `Cargo.toml` 与 `platform/nsh-onboarding/Cargo.toml` 的 `[patch.crates-io]` 完全一致，并清空 `vendor/*/` 下残留的 6 个无用子 `Cargo.lock`。
