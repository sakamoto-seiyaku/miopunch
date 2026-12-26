# 分册 03 补记：执行流水线与验证实录

[原五阶梯施工图](03-testing-automation-and-execution-plan.md)保留测试分层、缓存目标和原定微包调度。本补记记录实际执行路径与自动化验收结果；逐项交付及与初版蓝图的差异见[交付账本](04-progress-ledger.md)。

## 七路隔离开发，主工作树单次合流

`626e91c6` 收拢原生 bin 和集成测试目标，作为七路隔离 worktree 的共同绿基线。实际按依赖边界分流，并未逐阶梯搬运原施工图的微包：

| 路线 | 隔离分支 | 分支提交与主线落点 |
| :--- | :--- | :--- |
| P1 · 零重依赖类型与 NSH UI | `pipe/p1-types-ui` | `dc41ed3d`，由 `c946f6d7` 合入。 |
| P2 · 发现与网络叶库 | `pipe/p2-leaf-net` | 分支提交 `4cabbcfa`；主线整合进 `06b6a04c`，由 `8cd5905f` 补齐发现层修正。 |
| P3 · noq 1.6.0 | `pipe/p3-noq16` | 分支提交 `8d4c54e9`；主线整合进 `06b6a04c`，由 `8cd5905f` 补齐已关闭流修正。 |
| P4 · iroh 1.6.0 与 Relay v3 | `pipe/p4-iroh16` | `06b6a04c` 落入主线，承接 P2、P3 的升级与 P4 的旁路外提。 |
| P5 · p2panda 0.8.2 | `pipe/p5-p2panda082` | `c56bd68f`，由 `d3e9b00a` 合入。 |
| P6 · 跨端共享核心 | `pipe/p6-core-split` | `38f65ca3`，由 `759a5fdf` 合入。 |
| P7 · 分层验证与实验室入口 | `pipe/p7-verify-labs` | `2e6333cf`，由 `666ccfbc` 合入。 |

各路线在隔离的 worktree 交付后，主工作树完成单次合流编译；各分支不轮用主工作树的 `target/`。合流后的实际失败再分给六路 Codex 并行定位。排障用合流产物和失败日志复现，源码修正汇回主工作树后统一复验；旧产物的复现只用于定位。

## W1–W6 并行联调排障

| 路线 | 排障范围 |
| :--- | :--- |
| W1 | 信令用例的测试线程栈溢出；过期已验证联系人地址重新通告后，应作为未验证线索保留，而不延长原有验证证据。 |
| W2 | 普通 TCP 穿透与独立联系人 TCP 修复的交接；区分真实的修复接管和单纯的路径健康状态变化。 |
| W3 | 周期 QAD 按启用的 IP 协议族探测，并在轮次截止后跳过排队拨号；集成夹具断言实际绑定的 UDP 地址。 |
| W4 | UDP 增强轮与后台路径规划争用同一预留的问题；区分显式轮次、取消与超时，修正 STUN 夹具的请求与重传观测。 |
| W5 | 拒绝连接的 MQTT 来源抢占健康来源时的网络恢复，以及并行业务流与缓存路径的转发排障。 |
| W6 | 验证器默认测试栈与 L2 分片并发度；L3 NAT worker 接到 `management_it`，确认 Headless Chromium 与本地 Docker 实验室入口可用。 |

## 自动化与真机验收收口

| 入口 | 结果 |
| :--- | :--- |
| `verify.py manifest` | 通过；`errors: []`。 |
| `cargo_cache.py gate --with-windows` | **8/8 通过**：Linux `workspace`、`rtc-probe`、`rtc-probe-tools`、NSH host、NSH 纯 UI（`--no-default-features`）、Browser WASM、Windows x64 NSH 和 Windows x64 share-shell。 |
| `verify.py l1` | **4/4 全绿（0 失败）**：15 个 Rust 库包、`nsh-onboarding` 默认宿主单测、`nsh-onboarding --no-default-features` 纯 UI 单测、Node JS 8 套单测；L2 修复后增量单测复验全部通过。 |
| `verify.py l2` | **26/26 分片 + `offline-replica` + `browser-wasm` 全部通过**；原 11 条历史隔离用例（2 条 B 类 + 9 条 A 类）已 100% 解封回归并移除 `tests/QUARANTINE.md`。 |
| Python 工具链回归 | **65/65 通过**。 |
| `verify.py l3` | **3/3 通过**：Headless Chromium `153.0.8010.12` 覆盖准入、同步、PONG 和撤权（配合 `.cargo/config.toml` `wasm32` 8 MiB 影子栈）；Docker `--network none` 下的 `nat` 双 NAT 穿透与 `bootstrap` 冷启动升级烟测通过。 |
| `nsh_windows_e2e.py` (L4 真机) | **5/5 场景通过**：交互式 `Session 1` 双机真机 `laptop` ↔ `u22sz` 公网 UDP 直连打洞通过 `link`、`clipboard`、`files`、`input`、`stream` 全部场景，`preDoctor` / `postDoctor` 均 `healthy: true, newPanic: false`（回执 `.artifacts/runs/win-e2e-20261209T041541Z-e087f7/summary.json`）。 |

此外已建立 `vendor-upstream` 纯净孤儿基线分支（`055ab0b6`，11 个 vendored crate 与官方 crates.io 发布包 SHA-256 100% 对齐），并完成全仓 12 路深度代码审查与缺陷修复收口。
