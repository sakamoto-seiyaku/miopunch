@/home/js/.codex/RTK.md

# miopunch agent rules

Use **MioCube** in product interfaces and documents. Keep `miopunch` for the
repository, commands and existing technical identifiers.

## Agent skills

- **Domain docs:** Look up behavior in the owning [module specification](docs/specs/README.md)
  and terms in the [glossary](GLOSSARY.md). For product UI, start with the
  [client and host contract](docs/specs/client/hosts.md). Read the relevant
  [ADR](docs/adr/README.md) for the reasoning. When changing a term or decision,
  follow the [domain guide](docs/agents/domain.md).
- **Issue tracker:** Use the [Plane guide](docs/agents/issue-tracker.md) to find
  the story and acceptance criteria, split tickets or check dependencies.
  For triage, use the [project labels](docs/agents/triage-labels.md).
- **Rust builds and artifacts:** Before building, pinning, reusing or cleaning
  Rust artifacts, read the [build and cache rules](docs/agents/build-cache.md).

Research suggestions are not product decisions. Record new decisions explicitly.
The Go/Android code, OpenSpec material and former local skills under
`archive/legacy-go-openspec-2026-09-28/` are historical; their workflow,
scripts and test gates do not apply by default.

## 实施与验证

主线程、子代理、临时驱动和 worktree 同规；授权内连续完成，不逐步确认。

- 尽早跑通最小真实入口，覆盖适用的 UI、宿主、提交与独立读取；静态或单元通过不替代入口验收。
- 代码与断言同审；先核实前置及真实失败，区分产品、测试、环境问题；沿用原操作和核心断言验证修复，不盲重试或弱化验收。
- 按目标、不变量及关联路径收齐同类问题后批量修复。第 3 轮未解或累计等待 1800 秒，先到即扩查共享模块、全部入口、正负场景与真实运行；按稳定类别累计，换名或入口不清零，并行双审算一轮。
- 主线程调度、汇总、验收；代理核对差异后自行完成授权检查、构建和脚本小修。复用有效证据；无行为改动不重建、不重启全审；仅实质设计缺口交用户决策。
- 共享单一 `target/` 禁止源码树或路径依赖不一致的多个 worktree 交替跑 `cargo`（防止指纹乒乓引发全链重编）：并行用于预研、无编译编码与只读双审；编译测试在同一工作树合并多 `--test` 目标单次执行。
