# MioCube 架构解耦、测试瘦身、开发体验升级与底座迁移重构宪章

- **审定日期**：2026-12-08（已按“一步到位最佳实践、彻底清除历史开发阻碍”定稿）
- **状态**：正式重构总纲（所有主控、并行开发与独立审查 Agent 的最高执行红线）
- **终极交付目标**：在不新增业务功能的前提下，彻底清除历史 Vibe 编程积累的结构耦合与开发痛点，一步到位达成 **4 个核心工程结果**：
  1. **秒跟最新上游底座**：`vendor/` 完成 90% 旁路模块化并建立 `vendor-upstream` 基准分支与薄钩子台账，一次性迁移至 **`iroh 1.6.0` + `noq 1.6.0` + `p2panda 0.8.2`**，让未来上游升级成为半天内可完成的常规三路合并；
  2. **UI 与底层协议彻底脱钩**：新建 100% 零协议库依赖的 `crates/miocube-types` 与跨端深核心 `crates/miocube-core`，清零全仓 57+ 处跨包 `#[path]`，让 UI / 未来 CLI 与底层 `iroh`/`p2panda` 编译彻底解耦（UI 增量检查 ~1s，上游协议升级对 UI 零波及）；
  3. **编译有缓存且体积可控**：将全仓巨型可执行链接目标从 **111 个压降至 `≤ 10` 个**，收敛分裂的测试 Feature 编译图，消除跨包双重编译，使常态全栈热缓存从 71+ GiB 回落并稳定在 **25~35 GiB** 可控区间；
  4. **验收全自动且极速运行**：建立统一的 `L1（秒级纯内存）→ L2（1~2 分钟自包含套件）→ L3（3~5 分钟一键 Docker 容器 E2E）` 自动化门禁与一键增量 WASM 构建机制，将物理真机压缩至最终封板唯一一次终验。

---

## 一、 4 条上层指导思想

- **G1. 业务功能冻结，工程架构一步到位（不留迁就式妥协）**
  “冻结”仅指**不新增产品业务特性、不改变既有业务外部语义**，绝不是迁就旧的内部烂接口。凡是阻碍模块解耦、拖慢编译测试或让 UI 耦合底层协议库的历史内部结构（如 UI 直接引用 `p2panda` 枚举、古董 `--inputs` 死锁构建脚本、泛滥的 `pub mod`），本次一律按最佳实践一步改到位。
- **G2. 深模块与双适配器真接缝（Deep Modules & Real Seams）**
  追求“窄接口、深实现”。不为表面形式拆浅层透传小包；每道新增接缝（Seam）两侧必须至少存在 **2 个真实 Adapter**（如 `Native + WASM`、`UI + CLI`、`真实宿主 IPC + 内存 FakeHost`），否则内聚隐藏为 `pub(crate)`。
- **G3. 结构重整与版本升级严格正交（Orthogonal Steps）**
  严禁在同一个任务步中混做“删测 / 拆包搬迁”与“升级上游版本”。必须**先锁死旧版本完成测试瘦身、构建自动化改造与模块拆分并全绿提交**，再在干净的新结构上执行 `iroh 1.6.0` 与 `p2panda 0.8.2` 升级，确保任何故障 1 秒定责。
- **G4. 反转测试金字塔，替换而非叠床架屋（Invert & Replace, Don't Layer）**
  纯内存虚拟时钟能测的状态机绝不起真网络；单进程环回能测的契约绝不进 Docker；Docker 容器能测的跨环境拓扑绝不上真机。深模块公开接口测试就位后，工单化石测试、白盒脆弱测试与废弃探针二进制**彻底删除，绝不陪跑**。

---

## 二、 7 大维度刚性约束

### 维度 A：范围与工具链基线

- **A1. 不夹带后续新功能专题**：安全增强专题（Windows DACL/DPAPI、`NodeBackup` AEAD 加密、混合后量子 `X25519MLKEM768`）与新 `miocube` CLI 功能留待重构封板后在新架构上快速推进，不在本次混入。
- **A2. 工具链与链接器基线稳定**：保持 `rustc` 版本、[`.cargo/config.toml`](../../../.cargo/config.toml)（`[profile.dev.package."*"] opt-level = 2`、Linux `mold`、Windows `mingw-w64 + lld`）以及离线 `.artifacts/tools/wasm-bindgen/0.2.129`（连同 ABI 绑定的 `vendor/js-sys 0.3.106`）不变。

### 维度 B：双包拆分、UI 脱钩与代码可维护性改造

- **B1. 新增子包数量硬上限 = 2**：仅新增 **`crates/miocube-types`** 与 **`crates/miocube-core`** 两个 Workspace 子包，不把根包内部业务拆成碎片化小 crate。
- **B2. `miocube-types` 100% 零协议库依赖（彻底斩断 UI 对 `iroh`/`p2panda` 的耦合）**：
  - 仅依赖 `serde` / `serde_json` / `thiserror` 等纯数据基础库，**严禁依赖 `iroh*`（含 `iroh-base`）、`noq*`、`p2panda*`（含 `p2panda-core`）、`ring`、`tokio`、`windows`、`web-sys`**（冷编译 `< 1.5s`）。
  - 定义 MioCube 自有纯领域值类型（如 `NodeId`、`MemberAccess`、宿主请求/响应/状态快照 DTO 与 `HostControl` Trait），直接替换掉 [`platform/nsh-onboarding`](../../../platform/nsh-onboarding/Cargo.toml) 和 [`user_protocol.rs`](../../../src/windows_service/user_protocol.rs) 中直接暴露的 `p2panda_auth::Access`、`iroh::EndpointId`、`p2panda_core::VerifyingKey`，**从 `nsh-onboarding/Cargo.toml` 移除 `p2panda-auth` 依赖**，并在模块/Feature 上将纯 UI 视图状态机与后台服务运行时解耦。
- **B3. `miocube-core` 清零全部 57+ 处跨包 `#[path]` & 务实跨端同构**：
  - 收编全部跨端协议、线缆帧（`*_wire`）、准入/管理/服务策略状态机与路径协调核心，**全仓跨 crate 的 `#[path = "../..."]` 彻底归零**。
  - 严禁引入 `rusqlite`、`windows` Win32 服务、`nix` 等纯宿主机重依赖，必须在 `linux`、`windows-gnu`、`wasm32-unknown-unknown` 三目标下独立编译通过；**允许保留现有的合法轻量 `cfg(target_arch = "wasm32")` 分支**（如 `!Send` 边界、WASM 时钟、WebRTC 胶水），不搞过度的 `?Send` Trait 体操。
- **B4. 根包收敛可见性 & 超大文件实现/测试物理分离**：
  - 原根包聚焦原生平台宿主与 I/O 适配，[`src/lib.rs`](../../../src/lib.rs) 现有的 75+ 个裸露 `pub mod` 大幅收拢为 `pub(crate)`。
  - 对搬迁或触及的 > 2,500 行超大单文件（God Files），将内嵌的千行级 `#[cfg(test)]` 拆为同目录独立测试子文件（及按清晰子职责拆分子模块），消除多 Agent 改码冲突与大文件阅读盲区。
- **B5. Native 二进制大瘦身（`13 → 4`）**：仅保留 `miopunch-native-probe`（根 CLI）、`miopunch-client`（唯一正式无头宿主）、`miopunch-windows-stream`（桌面流宿主）、`browser-probe-native`（本地 `:0` Relay 夹具）；**直接删除其余 9 个历史实验/重复探针二进制**（`prototype_inner_web`、`client_resource_probe`、`miopunch-network-demo` 及 6 个 `browser_*_native` 变体，连同 `browser-probe/prototype-web/`）。

### 维度 C：`vendor/` 底座瘦身、升级与核心资产死守

- **C1. 12 个 `vendor/` 包分类定死**：
  1. **内化删 1 个**：`iroh-mdns-address-lookup` 迁入原生层 `src/mdns_lookup.rs`，删除该 `vendor/` 目录；
  2. **原位冻结 1 个**：`js-sys` (`0.3.106`)；
  3. **升级并核验摘帽 1 个**：`p2panda-sync` 升 `0.8.2` 时若上游已满足 WASM 特性隔离则直接退回 crates.io 原版；
  4. **升级其余 9 个至最新稳定版**：`iroh` / `iroh-relay` / `noq` / `noq-proto` → **`1.6.0`**；`p2panda-auth` / `p2panda-net`（及 `p2panda-core/store/discovery`）→ **`0.8.2`**；`netwatch` / `portmapper` → **`0.20.x`**；`swarm-discovery` → **`0.6.6+`**。
- **C2. “90% 旁路模块 + 10% 原文件薄钩子”铁律**：`iroh`、`noq-proto`、`noq`、`netwatch` 的自定义状态机与扩展方法一律抽入同包独立旁路文件（`miocube_ext.rs` / `address_scope.rs`），上游原文件只留薄钩子并登记入 `vendor/PATCH_LEDGER.md`；上游已解决的重复补丁（如 `iroh 1.6` 单 Relay 队列隔离、`swarm-discovery 0.6.6` TTL/GC 修复）在升级时**必须删除本地重复代码**。
- **C3. 4 项自研核心资产死守红线**：① 受限端点禁准入前 0-RTT early-data；② `noq-proto` 按流多路径队列 + 路径关闭无损抽帧回退 + `64 KiB` `MemberCredit` 控制流预留（外层兼容上游 `StreamAffinity` 签名）；③ `noq-proto` BBRv3 规范修正 + 同路 `PATH_ACK` 样本隔离 + 2049 包去重；④ `p2panda-auth` HAMT 结构共享 `members.rs` + `process_checked`。
- **C4. `vendor-upstream` 基准分支 & 多 Workspace Manifest 自动防漂移校验**：建立不参与编译的 `vendor-upstream` 孤儿分支记录官方原版源码树以支撑 Git 3-way merge；在门禁脚本内置 **Manifest `[patch.crates-io]` 与版本对齐自动检查**，彻底杜绝根 Workspace 与 `platform/nsh-onboarding` 依赖/补丁不一致的隐患，清理 `vendor/*/` 下残留的无用子 `Cargo.lock`。

### 维度 D：测试大瘦身与四层全自动化验收

- **D1. 砍掉 3 类无效测试 & 收敛编译特性图**：直接删除 ① 工单号/实验化石（`mio74~77`、`*_work`、`*_experiment`、`prototype-*`、`legacy_*` 冗余叠层及 `tests/*_consumers`）、② 纯测上游原版 API 的考古测试、③ 刺穿私有状态或靠脆弱 `sleep` 竞态断言的白盒测试（含 ~65 条 `replica-test-hooks` 自拉起崩溃打点重复测试）。清理孤儿测试钩子并收敛分裂的测试 Feature 组合（不强拔仍在支撑活跃容错测试的钩子，严禁把钩子泄露进生产默认编译，禁止新增 hook feature）。
- **D2. 逻辑分支与负例强制下沉 L1（秒级纯内存）**：所有密码/签名错误、撤权/非成员拒绝、轮次过期/配额耗尽、畸形帧解析、UI 状态机（`FakeHost`）、键鼠坐标换算等非内核网络栈物理特性的分支，100% 在 L1 纯内存 + 虚拟时钟运行，严禁进入 Docker Lab 或多节点重型测试。
- **D3. L2 集成测试硬限额 `≤ 6` 个聚合二进制 & 切断隐式公网 Relay**：将 `tests/` 下 99 个散装文件裁剪合并为 **`≤ 6` 个领域聚合测试套件二进制**（`transport_it`、`signaling_it`、`admission_it`、`management_it`、`services_it`、`rtc_it`），严禁再往 `tests/` 根目录散建单文件 ELF；L2 测试必须 100% 内置 `TempDir` + 本地环回/Relay 并**强制注入本地 `ResourceConfig`（彻底禁止默认连接 number0 公网 Relay）**，零外部环境变量依赖。
- **D4. L3 一键 Docker 容器化 E2E（仅守 3 条正例生死线，3~5 分钟封顶）**：
  1. Linux 内核 `iptables` Cone NAT3 直连打洞 & 对称 NAT4 自动回退一跳 Relay 与断路切流正例；
  2. 容器内本地 Mosquitto MQTT + Ergo IRCd + 本地 `iroh-relay` 旁信道冷启动升级正例；
  3. 容器内 Headless Chromium（`client-onboarding.mjs` 加载最新 WASM，前置强校验 `.wasm` 源码指纹）↔ `miopunch-client` 正式宿主“入网 → 同步 → 业务流 → 撤权断流”正例。
- **D5. L4 物理真机仅做最终封板唯一终验**：仅在全部阶梯收官后上 1 次 Windows 双机验 Session-0/1 服务管道、DXGI 硬编桌面串流与官方公网 `*.relay.n0.iroh.link` 的 `Relay v3` 握手。

### 维度 E：开发体验与构建/验证自动化改造（清除历史卡手工具链）

- **E1. 现代化一键增量 WASM 构建（废除手工 `--inputs` JSON 死锁）**：改造 [`scripts/build_browser_client.py`](../../../scripts/build_browser_client.py) 支持与 `build_nsh_windows.py` 一致的免手工 `--inputs` 默认增量构建模式——自动调用固定 `.artifacts/tools/wasm-bindgen/0.2.129/wasm-bindgen` 增量刷新 `browser-probe/pkg/` 并写入源码输入指纹 `pkg/.stamp.json`，让日常改码后刷新 WASM 只需一条命令、数秒完成。
- **E2. 统一分层自动化验收命令（`verify l1 / l2 / l3`）**：在仓库脚本中提供统一的自动化测试运行入口（补足目前 `cargo_cache.py gate` 只跑 `check` 不跑测试的缺口），让开发者与 Agent 用一条标准命令即可分别执行秒级 L1、分钟级 L2 批量套件、或容器化 L3 E2E。
- **E3. 缓存稳态预算管控**：重构切换期允许 `MIOPUNCH_MAX_CACHE_GIB=250`，收官执行 `cargo_cache.py prune` 后验证全栈热缓存回落至 **25~35 GiB** 可控水位，且同图二次构建 `rebuiltArtifacts == 0`。

### 维度 F：专防 AI Agent 高频翻车与作弊的 8 条实战护栏

- **F1. 零容忍刷绿作弊**：严禁加 `#[ignore]`、删核心业务断言、盲目放大超时、加 `#[allow(dead_code)]` 留死代码或放宽 Clippy 警告。
- **F2. 搬迁步逐行等价（Copy-Paste Move）**：`vendor` 旁路外提与 `miocube-core` 文件搬迁步必须保持函数体语句逐行平移（`git diff --color-moved` 审查），严禁趁搬迁手痒“优化”控制流。
- **F3. `vendor/PATCH_LEDGER.md` 薄钩子逐笔核销**：升级 `1.6.0 / 0.8.2` 合入后，独立 Reviewer 必须对照薄钩子台账逐笔核销，严防三路合并冲突时静默丢掉本地关键补丁。
- **F4. 禁止跨包复制粘贴消循环依赖**：只准下沉纯类型至 `miocube-types` 或用 Trait/闭包反转依赖，严禁跨包复制同一份逻辑。
- **F5. 最小可见性纪律**：优先 `pub(crate)`，禁止无脑全刷 `pub` 与包顶层 `pub use *`。
- **F6. 四目标同验纪律**：主树每次合流固定跑满 `quick` + `quick --wasm` + `quick --nsh` + `quick --win`（加 Manifest 对齐检查）。
- **F7. L2 同进程测试零全局污染**：严禁 `std::env::set_var`、严禁固定端口（全用 `:0`）、独占 `TempDir`、禁止新增硬编码 `sleep` 凑时序。
- **F8. 并行文件白名单围栏 & 删测前活代码覆盖核验**：并行 Worker 严禁触碰白名单外文件、严禁私跑 `cargo`；删旧测试前确认活代码在保留的 L1/L2 中已有公开接口覆盖（无则先补 L1 单测）。
