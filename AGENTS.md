# MioCube agent rules

Use **MioCube** in product interfaces and documentation. Use `miocube` for
package names, commands, protocols and other technical identifiers. Keep the
old name only in archived Plane issue keys (`MIOPUNCH-*`) and historical repository
paths such as `/home/js/Git/miopunch`.

## Agent skills

`CLAUDE.md` forwards directly to this file (`@AGENTS.md`) as the single source of agent instructions.

### Domain docs

Look up canonical vocabulary in the [glossary](GLOSSARY.md), irreversible
architectural trade-offs in [ADRs](docs/adr/README.md), and active behavioral
specs/stories in Cartographer (`MIO-*`, see [issue-tracker.md](docs/agents/issue-tracker.md)).
For product UI and hosts, start with [ADR-0022](docs/adr/0022-native-shell-ux.md),
[CODING_STANDARDS.md §4](CODING_STANDARDS.md), and `.agents/skills/miocube-ui-design/SKILL.md`.
When changing a term or architectural decision, follow the [domain guide](docs/agents/domain.md).

### Codebase map & coding standards

- **Codebase map:** Use the [codebase map](docs/agents/codebase-map.md) to locate
  workspace crates, `vendor/*` forks, NSH UI v4 vs. `*_v3` boundaries, and scripts.
- **Coding standards:** Follow [CODING_STANDARDS.md](CODING_STANDARDS.md) for
  naming, deep modules, Rust async/FFI discipline, UI v4 theming, and security/privacy
  invariants (consumed by `/code-review` Standards axis).

### Issue tracker, triage labels & wayfinding

- **Issue tracker:** Use the [Cartographer guide](docs/agents/issue-tracker.md)
  to find stories, acceptance criteria, dependencies, and `cartographer-ops`
  commands for team `MIO` (historical `MIOPUNCH-*` Plane records are archived
  read-only in [archive/plane-miopunch-export/](archive/plane-miopunch-export/README.md)).
- **Triage labels:** Use the [triage labels guide](docs/agents/triage-labels.md)
  for backlog `bug` / `enhancement` / `maintenance` and state roles plus `.out-of-scope/` conventions.
- **Wayfinding:** Use the [wayfinding guide](docs/agents/wayfinding.md) to chart
  and work `wayfinder:map` decision trees in Cartographer (never apply triage labels to
  decision maps or their children).

### Research, builds & operational runbooks

- **Research notes:** Primary technical studies live in [docs/research/README.md](docs/research/README.md).
  Research suggestions are not product decisions; record accepted decisions explicitly.
- **Rust builds and artifacts:** Read the [build and cache rules](docs/agents/build-cache.md)
  before changing build scripts or artifact pinning. Routine checks, builds and
  cache pruning MUST go through the repository scripts below.
- **Operational runbooks:** Use workspace skills under `.agents/skills/`
  (`miocube-dev-ops`, `windows-nsh-ops`, `miocube-ui-design`) for Cartographer CLI,
  sandbox/swarm boundaries, Windows dual-machine Session-1 verification, and UI v4
  HTML-first prototyping / cross-platform localization craft.
- **Product UI ironclad laws:** Every lens (Daily, Dev, Mesh, Settings, Day-0) MUST
  obey [ADR-0022](docs/adr/0022-native-shell-ux.md) and
  [CODING_STANDARDS.md §4](CODING_STANDARDS.md): visual restraint over text walls,
  progressive disclosure into native sheets/subpages, strict outbound/inbound separation
  with zero duplication, and **fixed interaction logic across platforms while strictly
  localizing visual craft per OS**; activate `miocube-ui-design` before drafting or
  modifying any UI prototype or view.

The Go/Android code, OpenSpec material and former local skills under
`archive/legacy-go-openspec-2026-09-28/` are historical; their workflow,
scripts and test gates do not apply by default.

## 编译与缓存规范

所有编译与产物统一收口在仓库 `target/`（上限 200 GiB，仅经明确批准后可用 `MIOCUBE_MAX_CACHE_GIB` 调整）与 `.artifacts/`（上限 6 GiB，含 `tools/` 常驻工具与 `receipts/`、`runs/` 自动轮转）；默认已启用增量编译、Linux `mold` 链接与宿主机 Windows `mingw-w64 + lld` 交叉链接（无需 Docker），且可执行产物、运行目录与默认回执均自动最多保留最新 **3 份**。

- **运行目录轮转**：共享 `runs/` 的三份包括本次发布。创建运行目录或首次固定产物时即为它预留一份，最多再保留两个非活跃旧目录；其他仍在使用的目录跳过，不得为凑足上限删除。Web App 独立轮转。
- **严禁裸调 `cargo` / `rtk test`**，严禁在 `/tmp` 手搓构建或真机部署脚本、堆放日常编译回执目录（省略 `--output` 时回执自动轮转写入 `.artifacts/receipts/`）。
- **增量与依赖缓存**：工作区和各分道统一保持 `CARGO_INCREMENTAL=1`，不得自行设置编译器 wrapper。脚本探测本地 `sccache` 成功后共享非增量编译结果；不可用时自动回退，`MIOCUBE_NO_SCCACHE=1` 可关闭。 `target/.sccache/` 默认 `30G`，计入 200 GiB 总额；`inspect` 单列用量，`prune` 仅在超额且服务已停止时裁剪旧缓存。
- **改码内循环（秒级窄检查）**：每轮修改只跑目标包检查，严禁每改一处跑全量 `--workspace --tests`：
  - 核心库：`rtk proxy python3 scripts/cargo_cache.py quick`（可附 `-p <pkg>` / `--features <feat>`）
  - NSH 桌面宿主：`rtk proxy python3 scripts/cargo_cache.py quick --nsh`（Windows 目标检查用 `--win`）
  - 浏览器 WASM：`rtk proxy python3 scripts/cargo_cache.py quick --wasm`
- **离线并行测试**：`rtk proxy python3 scripts/cargo_cache.py fast-test` 默认跑主工作区全部支持 Linux 的 `miocube-*` 包，`--include-vendor` 跑完整工作区（含 `vendor/*`），显式 `-p` 优先。持锁编译，解锁后用 nextest 依次跑所选包和 NSH，同时跑 Python、Node；失败不中断、不重试。
  - 窄跑示例：`fast-test --rust-only --no-nsh -p miocube-native --test services_it -j 6`；仅库单测用 `--no-it`。汇总和失败清单见 `.artifacts/receipts/*-fast-test/`。
- **合并测试与 Windows 构建**：
  - 同特性的单测与多个集成测试合并为单次调用：`rtk proxy python3 scripts/cargo_cache.py run -- test --locked --offline --lib --test <t1> --test <t2>`。dev/test 的外部依赖与 10 个 vendored 上游包使用 `opt-level = 2`、`debug = 0`；MioCube 自家代码保留回溯行号。
  - Windows `MioCube-Onboarding.exe` 构建统一走：`rtk proxy python3 scripts/build_nsh_windows.py [--check | --debug | --release]`；**日常功能调试与回归默认用 `--debug` 增量构建，仅吞吐／帧率性能测试或终验发布时打 `--release`**
- **终验门禁与缓存维护**：提交前跑一次全门禁 `rtk proxy python3 scripts/cargo_cache.py gate --with-windows`（`rtc-probe` 自动仅校验含该特性的库与集成测试，避免重编其余 90 个无关测试）；查看或主动瘦身用 `cargo_cache.py inspect` / `cargo_cache.py prune`。
- **防指纹乒乓**：共享单一 `target/` 禁止源码树或路径依赖不一致的多个 worktree 交替跑 `cargo`；并行仅用于只读预研、无编译编码与只读双审，编译测试在同一工作树合并执行。

## 实施与验证

主线程、子代理、临时驱动和 worktree 同规；授权内连续完成，不逐步确认。

- 尽早跑通最小真实入口，覆盖适用的 UI、宿主、提交与独立读取；静态或单元通过不替代入口验收。
- 代码与断言同审；先核实前置及真实失败，区分产品、测试、环境问题；沿用原操作和核心断言验证修复，不盲重试或弱化验收。
- 按目标、不变量及关联路径收齐同类问题后批量修复。第 3 轮未解或累计等待 1800 秒，先到即扩查共享模块、全部入口、正负场景与真实运行；按稳定类别累计，换名或入口不清零，并行双审算一轮。
- 主线程调度、汇总、验收；代理核对差异后自行完成授权检查、构建和脚本小修。复用有效证据；无行为改动不重建、不重启全审；仅实质设计缺口交用户决策。
