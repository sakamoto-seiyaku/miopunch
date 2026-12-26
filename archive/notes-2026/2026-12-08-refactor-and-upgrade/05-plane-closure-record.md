# 分册 05：重构封板 Plane 任务待补录记录（本地暂存）

> **状态**：待同步至 Plane 项目 `MIOPUNCH`（`work` 工作区），本地已按 `Done` 封板口径归档；待 WSL Keyring 解锁或提供 `PLANE_API_KEY` 后直接补建并标记 `Done`。
> **记录日期**：2026-12-09

---

## 拟补录 Plane Work Item 字段

- **项目**：`MIOPUNCH` (`aa58cd82-2afc-404b-a097-58ef553c7ca4`)
- **标题**：`[封板记录] MioCube 架构解耦、上游底座升级（iroh 1.6 / p2panda 0.8.2）、12 路全仓审查修复与 L1–L4 全栈验收`
- **目标状态**：`Done`
- **优先级**：`high`

---

## 核心交付与记录重点

### 1. 代码与分支基线（已推送至 `origin`）
- **`master` → `origin/master`**：`b5aac07a`（完整重构序列 `01809ea5..b5aac07a`，工作树干净）。
- **`vendor-upstream` → `origin/vendor-upstream`**：`055ab0b6`（官方 crates.io 纯净孤儿基线分支，全部 11 个 vendored crate 经 SHA-256 逐包核验，支持 `git diff vendor-upstream -- vendor/<crate>` 三路审计）。

### 2. 架构解耦与上游底座升级
- **零协议依赖类型与跨端核心**：新建 `crates/miocube-types`（零 `iroh`/`p2panda`/`ring`/`tokio` 依赖）、`crates/miocube-core`（收编 56 个跨端共享模块），辅以 `crates/miocube-mdns` 与 `crates/miocube-share-ipc` 两个单文件薄叶包，全仓 57+ 处跨 crate `#[path]` 清零。
- **NSH 纯 UI 构建图脱钩**：`platform/nsh-onboarding/Cargo.toml` 设立 `default = ["host-runtime"]` 与 `host-runtime = ["dep:miopunch-native-probe"]`，`--lib --no-default-features` 可在不编译协议栈的情况下独立编译并运行纯 UI 单测，并纳入 `gate` 第 5 步（`nsh-ui-pure`）与 `verify.py l1`。
- **上游底座迁移与薄钩子收口**：
  - `iroh` / `iroh-relay` / `noq` / `noq-proto` / `noq-udp` → **`1.6.0`**（接入 Relay Protocol v3，合入 `GHSA-58v7-prvq-5462`，保留 `MemberCredit`、BBRv3 与按路背压）；
  - `p2panda-*` 全栈 → **`0.8.2`**（保留 `members.rs` HAMT 结构共享、`process_checked`、`native-sqlite` 隔离）；
  - `netwatch` / `portmapper` → **`0.20.3`**、`swarm-discovery` → **`0.6.6`**；
  - 物理删除 `vendor/iroh-mdns-address-lookup`；全部本地薄钩子与守护测试登记于 [`vendor/PATCH_LEDGER.md`](../../../vendor/PATCH_LEDGER.md)。

### 3. 目标瘦身、隔离清零与全仓 12 路深度代码审查修复
- **构建/测试目标瘦身**：原生二进制 `13 → 4`，集成测试目标 `99 → 6`（`transport_it`、`signaling_it`、`admission_it`、`management_it`、`services_it`、`rtc_it`）；统一 `scripts/build_browser_client.py --if-needed` 与 `scripts/verify.py manifest|l1|l2|l3`。
- **历史隔离清零**：原 11 条隔离用例（2 条 B 类 + 9 条 A 类）100% 解封恢复为活跃测试，物理删除 `tests/QUARANTINE.md`。
- **12 路全仓审查与回归清零**：完成 12 路全仓深度审查及 10 路并行缺陷修复，并修复 L1/L2/L3 回归（含 `ControlExchange` `STOP_SENDING(0)` 完结判定、`genesis_recovery` 普通成员恢复、`ManagementSession` 时间窗口提权、mDNS `Passive` 静默早退、`TcpCleanup::close` 确定性释放监听 fd、`.cargo/config.toml` `wasm32` `8 MiB` 影子栈及 `scripts/cargo_cache.py` 默认 `16 MiB` 测试线程栈）。

### 4. L1–L4 全栈验证与缓存稳态
- **`verify.py manifest`**：`passed: true, errors: []`。
- **Python 工具链回归**：`65/65 OK`。
- **`cargo_cache.py gate --with-windows`**：**8/8 全绿**（含新增 `nsh-ui-pure` 与 Windows 双目标）。
- **`verify.py l1`**：**4/4 全绿**（15 个 Rust 核心/vendor 库包、`nsh-onboarding` 默认宿主单测、`nsh-onboarding --no-default-features` 纯 UI 单测、8 套 Node JS 单测，及 L2 修改模块增量复验通过）。
- **`verify.py l2`**：**26/26 活跃分片 + `offline-replica` + `browser-wasm` 全部通过**（0 隔离、0 失败）。
- **`verify.py l3`**：**3/3 全部通过**（Headless Chromium `153.0.8010.12` 准入/同步/PONG/撤权 4.5s、Docker `nat` 双 NAT 穿透 101s、Docker `bootstrap` MQTT 双 NAT 冷启动升级 134s）。
- **L4 Windows 双机真机验收**：在解锁交互式 `Session 1` 真机对 `laptop` ↔ `u22sz` 跑通 `nsh_windows_e2e.py --scenario all --smoke` **5/5 场景全绿**（公网 UDP 直连打洞 `link` 50.56 Mbps、`clipboard`、`files`、`input`、`stream` `h264_amf`→`d3d11va`；`preDoctor`/`postDoctor` 均 `healthy: true, newPanic: false`；回执 `.artifacts/runs/win-e2e-20261209T041541Z-e087f7/summary.json`）。
- **缓存瘦身与稳态复验**：执行 `cleanup-incremental` + `prune --keep-versions 1` 后，`target/` 由 `67.17 GiB` 降至 **`40.84 GiB / 80 GiB`**（`.artifacts/` `0.75 GiB / 6 GiB`），二次 `cargo_cache.py quick` 复验 **`0.49s`、`freshArtifacts: 524`、`rebuiltArtifacts: 0`**。

### 5. 关联文档
- 宪章与约束：[`01-charter-and-constraints.md`](01-charter-and-constraints.md)
- 执行与验证实录：[`03-execution-waves-and-verification.md`](03-execution-waves-and-verification.md)
- 交付账本：[`04-progress-ledger.md`](04-progress-ledger.md)
- 本地补丁台账：[`vendor/PATCH_LEDGER.md`](../../../vendor/PATCH_LEDGER.md)

---

## 后续补录 Plane 参考命令（待 Keyring 解锁或配置 `PLANE_API_KEY` 后执行）

```sh
rtk proxy python3 scripts/plane.py work-item create \
  --name "[封板记录] MioCube 架构解耦、上游底座升级（iroh 1.6 / p2panda 0.8.2）、12 路全仓审查修复与 L1–L4 全栈验收" \
  --priority high \
  --state Done \
  --description-html "<p>详见仓库 docs/notes/2026-12-08-refactor-and-upgrade/05-plane-closure-record.md（master=b5aac07a, vendor-upstream=055ab0b6，gate 8/8、L1 4/4、L2 26/26+offline-replica、L3 3/3、Windows 双机真机 L4 5/5 全绿，target 瘦身至 40.84 GiB 且二次 quick 0.49s 零重编）。</p>"
```
