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
| P7 · 构建与验证 | `2e6333cf` | 统一一键 WASM 入口 `scripts/build_browser_client.py --if-needed`、L2 的 20 分片并行驱动与 `scripts/verify.py` 的 L1/L2/L3 入口；当时新增 L2 隔离台账，现已移除。 |

上表列的是主线可追溯的提交。合流后的 W1–W6 修正、薄叶包和补丁台账按验收工作树记录，不归到更早的单个提交。

## 与初版蓝图的差异与阶段二收口

1. **共享包由双包变为核心双包加两个单文件薄叶包。** `crates/miocube-mdns` 供原生宿主与 `p2panda-net` 共用，并替代已物理删除的 `vendor/iroh-mdns-address-lookup`；`crates/miocube-share-ipc` 承接 Windows 屏幕共享 IPC 帧，清零 `platform/*` 的跨 crate `#[path]`。两处同时避免了跨包源码挂载和 `vendor/ → 根包` 的反向依赖。
2. **NSH 纯 UI 构建图已通过 feature 彻底脱钩。** `platform/nsh-onboarding/Cargo.toml` 设立 `default = ["host-runtime"]` 与 `host-runtime = ["dep:miopunch-native-probe"]` 接缝：`--lib --no-default-features` 可在不编译协议栈的情况下独立编译与运行纯 UI 单元测试，并已纳入 `cargo_cache.py gate` 第 5 步（`nsh-ui-pure`，总门禁升为 **8/8**）及 `verify.py l1`。
3. **建立 `vendor-upstream` 纯净孤儿基线分支（`055ab0b6`）。** 全部 11 个 vendored crate 均与官方 crates.io 发布归档做 SHA-256 逐包核验落库，可通过 `git diff vendor-upstream -- vendor/<crate>` 直接审计本地薄钩子，补丁清单与守护测试同步维护于 [`vendor/PATCH_LEDGER.md`](../../../vendor/PATCH_LEDGER.md)。其中上游 `iroh 1.6.0` 出站队列满直接丢包与 `p2panda-sync 0.8.2` 绑定原生 SQLite 两处核心差异继续按最小钩子保留。
4. **全部 11 个历史隔离用例（2 个 B 类 + 9 个 A 类）100% 解封回归，物理删除 `tests/QUARANTINE.md`。** L2 分片扩充至 **26 个活跃分片** 加 `offline-replica`，隔离清零。
5. **全仓 12 路深度代码审查与缺陷清零。** 完成覆盖传输、加密准入、p2panda 同步、核心共享层、浏览器 WASM 与 Windows 服务/NSH 宿主的 12 路全量代码审查与 10 路并行修复，并补齐 `wasm32-unknown-unknown` 8 MiB 影子栈配置（`.cargo/config.toml`）与 `cargo_cache.py` 默认 16 MiB 测试线程栈。

## 封板验证（L1–L4 全栈收口）

- **Manifest 与脚本单测**：`verify.py manifest` 零错误通过；Python 工具链回归 **65/65** 通过。
- **预提交全门禁**：`cargo_cache.py gate --with-windows` **8/8 全部通过**（含新增 `nsh-ui-pure` 及 Windows 双目标）。
- **L1 单元测试**：`verify.py l1` **4/4 全绿**（15 个 Rust 核心/vendor 库包、`nsh-onboarding` 默认宿主单测、`nsh-onboarding --no-default-features` 纯 UI 单测、8 套 Node JS 测试），L2 修复触及模块增量单测复验全部通过。
- **L2 集成测试**：**26/26 分片** 与 `offline-replica`、`browser-wasm` 全部通过（0 隔离、0 失败）。
- **L3 跨环境实验室**：`verify.py l3` **3/3 全部通过**（Headless Chromium `153.0.8010.12` 准入/同步/PONG/撤权、Docker `nat` 双 NAT 穿透、`bootstrap` MQTT 双 NAT 冷启动升级）。
- **L4 Windows 双机真机（Session 1）端到端验收**：在解锁交互式 `Session 1` 真机对 `laptop`（`LAPTOP`）↔ `u22sz`（`DESKTOP-NENAA6F`）部署最终构建并跑通 `nsh_windows_e2e.py --scenario all --smoke` **5/5 场景全绿**（公网 UDP 直连打洞 `link` 50.56 Mbps、`clipboard` 文本/无损 PNG/HTML/2 MiB 零落盘虚拟文件粘贴与撤权恢复、`files` 嵌套目录与重名防覆盖、`input` 双向可见/强制归还/屏幕布局同步/零密钥泄漏、`stream` `h264_amf`→`d3d11va` 硬件直连串流与键鼠自动挂起恢复；`preDoctor` / `postDoctor` 均 `healthy: true, newPanic: false`，回执 `.artifacts/runs/win-e2e-20261209T041541Z-e087f7/summary.json`）。
