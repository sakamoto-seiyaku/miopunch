# 分册 04：重构交付与验证账本

- **当前总状态**：`COMPLETED_AND_VERIFIED`（实现与自动化门禁收口，验证范围见[执行与验证实录](03-execution-waves-and-verification.md)）。
- **重构前文档封板基线**：`01809ea5`。
- **重构前代码基线**：`8e86400f`。

实施沿着「绿基线 → P1–P7 七路隔离 worktree 并行 → 主工作树单次合流编译 → W1–W6 六路 Codex 并行联调排障 → 主工作树复验」推进。[原五阶梯施工图](03-testing-automation-and-execution-plan.md)保留为规格与原计划。

## 提交与落地结果

| 阶段 | 提交 | 落地结果 |
| :--- | :--- | :--- |
| 绿基线 | `626e91c6` | 原生 bin 从 13 个收至 4 个；99 个散装集成测试目标收至 6 套：`transport_it`、`signaling_it`、`admission_it`、`management_it`、`services_it`、`rtc_it`。收拢绿基线后再分流。 |
| P1 · 类型与 NSH UI | `dc41ed3d` | 新建零协议库依赖的 `crates/miocube-types`，仅依赖 `serde`、`serde_json`、`thiserror`；NSH UI 去除对 `p2panda-auth` 的直接依赖，净化 `src/windows_service/user_protocol.rs` 的 IPC DTO。 |
| P2–P4 · 传输底座与合流接线 | `06b6a04c`、`8cd5905f` | 升级 `netwatch 0.20.3`（外提 `address_scope.rs`）、`portmapper 0.20.3`、`swarm-discovery 0.6.6`；`noq` / `noq-proto` / `noq-udp` 升至 `1.6.0`，合入 `GHSA-58v7-prvq-5462`、桥接 `StreamAffinity`，保留 `MemberCredit` 与 BBRv3；`iroh` / `iroh-relay` 升至 `1.6.0` 并接入 `Relay Protocol v3`，将 MioCube 扩展外提到 `*_miocube.rs` / `miocube_ext.rs`。`8cd5905f` 补上发现与已关闭流的合流修正。 |
| P5 · 同步底座 | `c56bd68f` | `p2panda-*` 全栈由 `0.7.1` 升至 `0.8.2`；保留 `members.rs` 的 `Arc` HAMT 成员快照、`process_checked`、`EndpointAccess` 受限端点及 `p2panda-sync` 的 WASM / `native-sqlite` 特性隔离。 |
| P6 · 跨端共享核心 | `38f65ca3` | `crates/miocube-core` 收编 56 个跨平台共享模块，零 SQLite 依赖；`browser-probe` 的 57 处跨 crate `#[path]` 全部清零。两处额外薄叶包是合流后的收口，见下节。 |
| P7 · 构建与验证 | `2e6333cf` | 统一一键 WASM 入口 `scripts/build_browser_client.py --if-needed`、L2 的 20 分片并行驱动与 `scripts/verify.py` 的 L1/L2/L3 入口；新增 [L2 隔离台账](../../../tests/QUARANTINE.md)。 |

上表列的是主线可追溯的提交。合流后的 W1–W6 修正、薄叶包和补丁台账按验收工作树记录，不归到更早的单个提交。

## 与初版蓝图的差异

1. **共享包由双包变为核心双包加两个单文件薄叶包。** `crates/miocube-mdns` 供原生宿主与 `p2panda-net` 共用，并替代已物理删除的 `vendor/iroh-mdns-address-lookup`；`crates/miocube-share-ipc` 承接 Windows 屏幕共享 IPC 帧，清零 `platform/*` 的跨 crate `#[path]`。两处同时避免了跨包源码挂载和 `vendor/ → 根包` 的反向依赖。
2. **NSH 的 IPC 类型已脱钩，UI 构建图尚未完全独立。** `platform/nsh-onboarding` 已移除 `p2panda-auth` 直接依赖，IPC DTO 已净化；桌面宿主服务入口仍链接 `miopunch-native-probe`。后续独立的 UI-only feature 可沿该接缝拆分。
3. **两处上游差异仍需保留本地补丁。** 上游 `iroh 1.6.0` 在出站队列满时直接丢包；`vendor/iroh` 因此保留 `RelaySendRoute` 的按路 `Poll::Pending` 背压，避免一条中继满队列阻塞健康中继，并在取消路由时释放预留槽位。上游 `p2panda-sync 0.8.2` 仍绑定原生 SQLite，因此保留薄 fork，仅由 `native-sqlite` 启用 SQLite。补丁、行为不变量和守护测试见 [`vendor/PATCH_LEDGER.md`](../../../vendor/PATCH_LEDGER.md)。
4. **9 个依赖旧内部白盒时序或旧帧报错文案的 L2 用例本次隔离。** [`tests/QUARANTINE.md`](../../../tests/QUARANTINE.md) 另列 2 个继承的忽略用例，共 11 条；它们不计入活跃 L2 的通过数。

## 封板验证

Manifest 无错误，构建门禁 7/7 通过。L1 共 1,607 条单测零失败，修复后 `iroh` 与 `miocube-core` 增量复验通过；L2 共 20/20 分片（513 条集成测试）加 `offline-replica` 通过；Python 工具链回归 65/65 通过；L3 的浏览器、双 NAT、冷启动升级三路烟测全部通过。入口、覆盖范围与 L3 最终回执见[自动化验收收口](03-execution-waves-and-verification.md#自动化验收收口)。
