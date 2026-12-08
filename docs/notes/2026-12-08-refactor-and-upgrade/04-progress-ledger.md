# 分册 04：五阶梯 43 微包执行进度与封板账本（Progress Ledger）

本账本由总指挥（Coordinator）在每个微批次合流编译与每个阶梯原子 Commit 后实时更新，支持跨会话 30 秒断点无缝续跑。

- **当前总状态**：`WAVE_1_IN_PROGRESS`（工作区干净基线已封板，正在执行阶梯 1）
- **重构前代码基线 HEAD**：`8e86400f`

---

## 阶梯进度总览

| 阶梯 | 核心里程碑 | 微包范围 | 状态 | 封板 Commit SHA |
| :--- | :--- | :--- | :--- | :--- |
| **阶梯 1** | 工具链自动化（一键 WASM + `verify l1/l2/l3`）、bin `13→4`、测试 `99→6` | `WP-1.0` ~ `WP-1.15` (16 包) | `pending` | - |
| **阶梯 2** | `vendor/` 90% 旁路外提 (`miocube_ext.rs`) + 内化 `mdns` + `PATCH_LEDGER` | `WP-2.1` ~ `WP-2.9` (9 包) | `pending` | - |
| **阶梯 3** | 双包（纯 `serde` `miocube-types` + 跨端 `miocube-core`）、UI 脱钩、清零 57 处 `#[path]` | `WP-3.0A` ~ `WP-3.8` (10 包) | `pending` | - |
| **阶梯 4** | 传输底座升级 `iroh 1.6.0` + `noq 1.6.0` + 周边 3 库（吃进 Relay v3 与安全修复） | `WP-4.1A` ~ `WP-4.2C` (9 包) | `pending` | - |
| **阶梯 5** | 同步底座升级 `p2panda 0.8.2` + `cargo_cache.py prune` 25~35G 稳态收官 | `WP-5.1A` ~ `WP-5.2C` (5 包) | `pending` | - |
