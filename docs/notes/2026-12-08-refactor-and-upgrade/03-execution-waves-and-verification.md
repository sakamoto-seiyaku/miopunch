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

## 自动化验收收口

| 入口 | 结果 |
| :--- | :--- |
| `verify.py manifest` | 通过；`errors: []`。 |
| `cargo_cache.py gate --with-windows` | **7/7 通过**：Linux `workspace`、`rtc-probe`、`rtc-probe-tools`、NSH host、Browser WASM、Windows x64 NSH 和 Windows x64 share-shell。 |
| `verify.py l1` | **1,607 条单元测试，0 失败**：15 个 Rust 库包 1,546 条，`nsh-onboarding` 53 条，Node JS 8 条。修复后 `iroh` 与 `miocube-core` 的增量复验通过。 |
| `verify.py l2` | **20/20 分片通过（513 条集成测试）**；额外运行的 `offline-replica` 全部通过。隔离用例见 [`tests/QUARANTINE.md`](../../../tests/QUARANTINE.md)。 |
| Python 工具链回归 | **65/65 通过**。 |
| `verify.py l3` | **3/3 通过**：Headless Chromium `153.0.8010.12` 覆盖准入、同步、PONG 和撤权；Docker `--network none` 下的 `nat` 双 NAT 穿透与 `bootstrap` 冷启动升级烟测通过。 |

L3 首轮的 `bootstrap` 卡在 `iroh-relay` 入口构建：该 bin 需要显式启用 `server` feature。补齐后，三路并行复验的最终回执为 `.artifacts/receipts/1796772504117-2841429-verify-l3/receipt.json`（`exit: 0`）。本轮收口覆盖上述自动化门禁；原计划的 L4 物理真机终验与缓存稳态目标不计入这些结果。
