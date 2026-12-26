# MioCube 架构解耦、测试瘦身与底座升级重构任务目录（2026-12-08）

本目录汇总本次系统性重构的总纲宪章、模块与 `vendor` 拆分图纸、自动化验证与缓存瘦身设计以及五阶梯高并发执行计划。

> **执行铁律**：所有参与本次重构的主控与并行 Agent 在领取任务包前，必须首先阅读并严格遵守 [`01-charter-and-constraints.md`](01-charter-and-constraints.md)。

## 核心设计分册（已完备定稿）

1. [`01-charter-and-constraints.md`](01-charter-and-constraints.md) — **重构总纲：4 大终极工程结果、4 条上层指导思想与 7 大维度刚性约束（一步到位版）**
2. [`02-architecture-and-vendor-blueprint.md`](02-architecture-and-vendor-blueprint.md) — **模块分层与底座拆分图纸：双包（100% 纯净 `miocube-types` + 跨端 `miocube-core`）、UI 脱钩、4 处消环手术与 12 个 `vendor/` 包旁路升级方案**
3. [`03-testing-automation-and-execution-plan.md`](03-testing-automation-and-execution-plan.md) — **测试瘦身、构建自动化、五档异构 Fast 模型路由与 43 微包并行施工图**（附实际落地补记：[`03-execution-waves-and-verification.md`](03-execution-waves-and-verification.md)）
4. [`04-progress-ledger.md`](04-progress-ledger.md) — **执行进度、偏离说明与封板验证账本**

## 关联背景参考

- 安全性与上游版本差距讨论底稿：[`../2026-12-08-security-posture-and-upstream-discussion.md`](../2026-12-08-security-posture-and-upstream-discussion.md)
- Fork 架构历史盘点：[`../2026-11-28-fork-architecture-review.md`](../2026-11-28-fork-architecture-review.md)
- 应用层与浏览器健康度基线：[`../2026-12-06-application-health-audit.md`](../2026-12-06-application-health-audit.md)
- 构建与共享缓存规范：[`../../agents/build-cache.md`](../../agents/build-cache.md)
