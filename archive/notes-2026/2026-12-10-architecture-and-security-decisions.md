# MioCube 已锁定架构与产品决策总表（2026-12-10）

> **归档说明（2026-12-11）**：本页保留 2026-12-10 的决策快照。当前约束以正式 [ADR](../adr/README.md) 和[模块规范](../specs/README.md)为准；安全、宿主／CLI、UI 与虚拟组网分别见 [ADR 0030](../adr/0030-local-trust-boundary-and-256bit-transport-security.md)、[ADR 0031](../adr/0031-unified-local-api-and-cross-platform-cli.md)、[ADR 0022](../adr/0022-native-shell-ux.md) 和 [ADR 0029](../adr/0029-virtual-network-l1-tun-and-l3-subnet-routing.md)。

---

## 一、第 1 层：Windows 三进程主线闭环（`MIOPUNCH-288` / `293` / `294`）与前置深化重构

**状态**：`DECIDED`（2026-12-10 锁定）

1. **施工顺序与边界**：
   - 先落地前置轻深化：**#1（收口 NSH 与 Viewer 117 处 `Standalone` / `ServiceAttached` 双模分支至既有 `HostControl` / `ServiceNodeHost` / `ProxiedViewer*` 接缝）** + **#3 前半刀（统一两份重复实现的 `SpoolFile` / `ClipboardFileReader`，暂不大拆 `native_clipboard.rs` 全文）**。
   - 在统一接缝上闭环 **`MIOPUNCH-293`**：完成 F04（将 `collab_drag.rs` 文件读写迁至伴随进程，并接入生产环境 Conn #3 剪贴板/跨屏拖放）与 F03（Medium-IL 伴随进程用户态文件数据面 + Explorer `--share` + 无伴随进程时明确拒收）。
   - 跑通 **`MIOPUNCH-294` 双机 5 大场景真机终验**，正式关闭 `MIOPUNCH-288`。
   - **#2（Session 0 IPC 媒体多路复用 + `desktop_stream_experiment.rs` epoch 拆分）** 安排在 `MIOPUNCH-294` 终验之后，顺手合并 `MIOPUNCH-272`（模块去 `_experiment` 转正命名与清理 `rtc_*_fixture`）。
2. **用户文件数据面通道架构**：
   - 控制信令走现有控制/协作通道，大文件字节流走**独立数据管道（Conn #4）**，与 Conn #3 剪贴板/拖放的 128 帧控制队列彻底隔离背压。
3. **顺路前置卡位项**：
   - `%ProgramData%\MioCube` 目录初始化即施加 **非继承 DACL（仅 `SYSTEM` + `Administrators`）**。
   - 命名管道握手角色枚举预留 `PipeRole::Cli` 扩展位。
4. **F03 目录归属与传输中断语义**：
   - 文件接收目录配置归属于**当前登录用户伴随进程**（用户侧配置，默认用户 `Downloads`，不写入 `%ProgramData%` 全局目录）；服务快照动态查询在线伴随进程展示。
   - 传输开始时若无在线伴随进程：后台服务立即返回明确 `UserSessionUnavailable` 拒收，绝不静默挂起或写入 `systemprofile`。
   - 传输中途伴随进程退出/闪断：立即中断并在原用户接收目录**保留已落盘半文件**（不自动删除），支持重连后续传或用户手动清理。
5. **Explorer 右键 `--share` 唤醒策略**：
   - 经 `miocube-share-ipc` 投递给当前用户伴随进程（由伴随进程读取用户盘/映射盘并经 Conn #4 流式喂给服务）。
   - 若后台服务在线而伴随进程尚未启动，**自动拉起伴随进程并直接进入分享目标选择**。
6. **`--standalone` 模式契约**：
   - 收口为 `HostControl` 的进程内适配器（`InProcessHostControl`），与服务模式共用 100% 同一套 UI、快照、Viewer 播放器与协作逻辑；仅作为无管理员权限的开发/测试兜底，不再维护任何特化 UI 分支。
7. **`MIOPUNCH-294` 真机验收授权**：
   - 沿用 `main` + `laptop` 双机，以隔离测试服务名 + 独立 `--data-dir` 跑真实 `LocalSystem` 服务；允许自动化脚本在 `laptop` 触发真实锁屏 / `SendSAS` 验证 Winlogon 串流与键鼠并自动恢复，结束后全自动卸载清零残留。

---

## 二、安全专题（`MIOPUNCH-297`）

**状态**：`DECIDED`（2026-12-10 锁定）

### 1. 四条刚性前提（不可违背）
1. **不依赖开机输入主密码**：运行态信任锚绑定 OS 与系统信任边界，支持无人值守开机自启。
2. **创世私钥泄露 = 整个网络报废**：防泄露与恢复卡保护为核心，不做伪补救机制。
3. **浏览器端安全边界独立评估**：定位为同源用户态轻量端，不以浏览器短板拖累原生端安全模型。
4. **高危能力绝不对新成员默认全开**。

### 2. 本机静态存储与内存保护
- **身份私钥与敏感凭据**：
  - Windows：`%ProgramData%\MioCube` 强制**非继承 DACL（仅 `SYSTEM` + `Administrators`）** + **Machine DPAPI（`CRYPTPROTECT_LOCAL_MACHINE`）** 封存私钥与凭据。
  - Linux：目录强制 `0700`、密钥/状态文件强制 `0600`（不强绑定桌面 Keyring，确保无头 daemon 可用）。
  - 全链路私钥与会话对称密钥统一引入 **`zeroize`** 内存清零。
- **`p2panda` SQLite 管理日志静态加密**：**明确暂缓**（不引入 SQLCipher 或数据库级加密，由 OS 权限/全盘加密守住本机边界，后续有跨信任域元信息保护需求时再另议）。

### 3. 离线导出物保护（`NodeBackup` 与创世恢复卡）
- **`NodeBackup` 便携换机包**：**100% 强制口令加密**（Argon2id + 256-bit AEAD），取消明文导出选项。
- **创世恢复卡（Recovery Card）**：**默认强制口令加密导出**；仅当用户显式选择离线/纸质冷备并经二次风险确认时，才允许展示或导出明文恢复码，且**绝不静默写盘残留临时文件**（同步消除 Android 等平台明文暂存不清理缺陷）。

### 4. 传输层密码学与后量子（PQC）路线
- **对称套件立即收紧**：在现有 `rustls` 配置中**禁用 `TLS13_AES_128_GCM_SHA256`**，仅允许 256-bit 对称套件（`TLS13_AES_256_GCM_SHA384`、`TLS13_CHACHA20_POLY1305_SHA256`）。
- **混合 PQC 密钥交换（`X25519MLKEM768`）与身份签名**：**紧跟 `iroh` 上游节奏，当前不强切 `aws-lc-rs`、不自行魔改底层握手**；待 `iroh` 上游官方默认支持后平滑升级跟进。

### 5. 高危服务默认授权模型与撤权断流红线
- **严格最小权限（Default Deny）**：
  - 节点初始化时，本机所有提供端业务服务（桌面串流、桌面键鼠、远程终端、端口转发、Web 代理、文件、剪贴板）**全部默认关闭（OFF）**。
  - 即使机主在本机开启了某项服务，对**新加入的正式成员与限时来宾均默认拒绝（Default Deny）**，必须逐设备显式授权放行（仅基础连通 `ping` 与管理同步默认允许）。
- **撤权即时物理断流（硬不变量）**：
  - 成员被移除、权限被收回、角色降级或服务被关闭生效瞬间，必须**强制物理切断所有已建活跃 QUIC 业务流、桌面串流/键鼠控制句柄、远程终端 PTY、端口转发 TCP 隧道与虚拟剪贴板供数**，不允许旧连接存活至自然断开，并纳入自动化集成测试门禁。

---

## 三、产品级 CLI 形态与跨平台宿主对接（`MIOPUNCH-298`，对标 Tailscale）

**状态**：`DECIDED`（2026-12-10 全线锁定）

- **默认缺省参照原则**：未在此逐条穷举的命令行交互细节、参数习惯、错误提示与避坑约束，统一以 **Tailscale（`tailscaled` + `tailscale` CLI）的最佳实践与已踩坑教训** 为默认裁决基准（实施时按此直接落地，无需逐项回问）。

1. **统一 LocalAPI 底座（TS-1）**：
   - 将 `crates/miocube-types/src/host_ipc.rs`（`HostControl`）升级为跨平台唯一 LocalAPI（Windows 走 Named Pipe，Linux 走 UDS），淘汰 Linux 旧 `headless_host.rs` JSON-lines。
   - GUI 托盘、Windows CLI、Linux CLI 100% 复用同一套强类型 LocalAPI 与统一双向事件订阅总线（对标 `WatchIPNBus`）；后台宿主是唯一状态真源，CLI 与 GUI 毫秒级双向同步。
2. **本地权限模型（TS-2）**：
   - 对标 `tailscale set --operator=<user>`：
     - 默认：管理员 / `root` 全权；普通本地用户仅允许只读诊断（`status` / `peers` / `ping` / `netcheck`）。
     - 管理员显式指定 `operator` 后，该用户在**本机当前物理控制台会话**（或 Linux 对应 UID）免提权执行日常管理与出站使用（`up` / `down` / `set` / `approve` / `acl` / `ssh` / `serve` / `forward` / `file`）。
     - **创世操作、导出备份、服务安装卸载，以及 Windows 跨会话（如 OpenSSH）操作始终强制要求管理员**。
3. **生命周期与增量配置范式（TS-3）**：
   - 无头一键入网：`miocube join --precode <token>`（支持环境变量 `MIOCUBE_PRECODE`），对标 `tailscale up --auth-key`。
   - 节点生命周期：`init` / `join [--precode]` / `up`（联机恢复）/ `down`（离线暂停、保留配置并物理断连）/ `leave`（退网）。
   - 配置与服务开关走**增量式 `miocube set ...`**（及 `acl` / `serve` 子命令），严禁全量覆盖重置。
4. **可观测性与诊断三件套（TS-4）**：
   - 必选核心三件套（均支持 `--json`）：`miocube status`（全成员状态/直连或中继路径/RTT/服务摘要）、`miocube ping <peer>`（实时打印打洞路径升级过程）、**`miocube netcheck`**（IPv4/IPv6、NAT 行为、UPnP/PCP 映射、Obs 观测与各 Relay 延迟排行）。
5. **服务数据面与命名（TS-5）**：
   - **远程终端**：正式命名为 **`miocube ssh <peer>`**（支持非交互单命令 `miocube ssh <peer> -- <cmd>`），底层直走 MioCube 原生 QUIC Raw TTY，不依赖 sshd。
   - **端口转发**：提供端对标 `tailscale serve` 采用**显式端口/目标暴露白名单 + 逐设备最小授权**（绝不放通任意端口）；消费端 `miocube forward <peer> <local>:<remote>`（前台持 IPC 租约 + `--bg` 持久后台），本地 `127.0.0.1:<local>` 监听统一由后台宿主进程 `bind`。
   - **文件传输**：`miocube file send/recv` 由 CLI 进程在当前用户权限、工作目录与映射盘下直接读写文件，经本地数据管道流式交给后台服务，不依赖托盘 GUI 伴随进程存活。
6. **一体构建打包与本轮交付深度（TS-6）**：
   - **打包配合**：同一工作区一块编译打包、强绑定同一版本——Windows 桌面完整包同目录交付主宿主/GUI（`SUBSYSTEM:WINDOWS`）+ 薄 Console 入口 `miocube.exe`（`SUBSYSTEM:CONSOLE`，不拖 UI/D3D11/FFmpeg，目录入 `PATH`）+ Explorer Shell DLL；Linux 默认单二进制 `miocube`（内含 `miocube daemon` 空载启动 + 全量 CLI + `systemd` unit）；同步保留无头裁剪包构建能力。
   - **本轮交付深度**：**核心全功能全部做完**（跨平台统一 LocalAPI + Watch 推送 + Linux `miocube`/`daemon` + Windows 薄 `miocube.exe` 一体打包 + `status`/`ping`/`netcheck`/`init`/`join --precode`/`up`/`down`/`set`/`acl`/`ssh`/`serve`/`forward`/`file send|recv`）。

---

## 四、个人自部署地址观察（Obs）与中继（Relay）（`MIOPUNCH-299`）

**状态**：`DECIDED`（2026-12-10 锁定 — **战略延后，本轮不做**）

- **产品排序裁决**：自部署属于产品大头完全落地后的最后一步进阶能力；**本轮冲刺不投入任何编码与测试资源**（客户端 `auth_token` 装配、部署模板、CF WAF / Workers Obs 实测均全部延后至核心产品闭环之后）。
- **既有调研路线保留归档**：待日后启动自部署时，默认优先沿用 [docs/notes/2026-12-08-self-hosted-obs-and-relay-research.md](2026-12-08-self-hosted-obs-and-relay-research.md) 的排序（VPS + Caddy + 原版 `iroh-relay` + `SharedToken`，可选 CF 橙云/Tunnel，不自研 CF Worker/DO 服务端）。

---

## 五、产品级 UI 与交互体验（`MIOPUNCH-300`）

**状态**：`DECIDED`（2026-12-11 归档）。Windows NSH UI v3 以[定稿原型](../prototypes/ui-bench/scheme-2-v3.html)为基线，现行宿主约束见 [ADR 0022](../adr/0022-native-shell-ux.md) 和[客户端与平台宿主](../specs/client/hosts.md)。下列跨端覆盖目标保留为历史规划。

1. **技术栈坚定锁定 Longbridge NSH**：
   - 不动摇、不换壳、不引入 WebView/Electron/Tauri。
   - 不强求 100% 像素级复刻 HTML 原型动效，但**核心布局结构、信息层级、操作逻辑与交互心智必须严格对齐定稿原型**。
2. **原型先行（不可篡改既有版本）**：
   - 严禁直接修改 `docs/prototypes/ui-bench/scheme-2-v2.html`；在其基础上按 `scheme-2-v3.html` / `scheme-2-v4.html` 持续演进，待原型打磨到整体满意通过后再开真代码 UI 实现。
   - UI 实现阶段允许与后端/安全/CLI 充分并行推进。
3. **跨端覆盖目标**：
   - 依托 NSH 跨平台能力统筹推进 **Windows 桌面 + 浏览器（NSH Web）+ Android（移动端仍需专项精修）+ Linux 桌面**。
4. **`scheme-2-v3` 必补基础能力清单**：已随[定稿原型](../prototypes/ui-bench/scheme-2-v3.html)与[宿主规范](../specs/client/hosts.md)归档。

---

## 六、审查暂缓细项（`MIOPUNCH-296`）与代码债清理（`MIOPUNCH-272`/`273`/`274`）

**状态**：`DECIDED`（2026-12-10 全部拍板锁定）

1. **全仓审查暂缓 5 细项（`MIOPUNCH-296`）**：
   - **F55（创世提权窗口 & 轮换暂停卡死）**：**本轮全部修掉** — 砍掉不绑定单次动作且 `manage()` 不消耗的通用创世提权窗口，回归「单次高危动作绑定确认、用完即消」，同时修复轮换待确认 60s 自动清空 bug；为轮换暂停中 `RetainedChanged` 或原发起设备永久丢失补齐其他合法主控设备接管/取消重发兜底路径。
   - **F56（Windows IPC 限时来宾 & 远程 `provider` ACL）**：**本轮必须补齐** — 直接并入第 1 层统一 LocalAPI（Named Pipe）升级顺手打通，补齐 `host_ipc.rs` 限时来宾流与 `user_bridge.rs` 远程 `provider` ACL 持久化，支撑服务版 UI 与 CLI。
   - **F58（浏览器 WASM 契约补齐）**：**本轮一次拉齐（方案 A）** — 由独立并行 Codex 一次补齐 `browser-probe` 的按用途资源许可、`business_channel` 配置契约与共享成员主动待命，消除后续切 NSH Web 的协议不一致。
   - **F60（Linux 桌面跨屏键鼠接力）**：**本轮暂不做** — 规格明文延后，不占本轮主线。
   - **F66（`vendor/iroh` / `vendor/noq` 上游补丁外移/上游推送）**：**暂不向上游推进或进一步外移** — 维持现有 `vendor/` 与台账同步现状，尚未到上游推送阶段。
2. **代码债清理与重构余项（`MIOPUNCH-272` / `273` / `274`）**：
   - **`MIOPUNCH-272`（清理 `rtc_*_fixture` + 转正 `desktop_stream` 命名 + 深度重构 `#2` IPC 媒体复用与 epoch）**：**目标明确，列入本轮计划**。
   - **`MIOPUNCH-273`（清点彻底退役历史验证通道：旧 IRC / MQTT / Legacy Android）**：**目标明确，列入本轮计划**。
   - **`MIOPUNCH-274`（根 crate 巨石拆分 + 统一 Workspace 及深度重构余项 `#4–#8`）**：**优先级低于功能/安全/CLI/UI 主线，本轮暂不做**。

---

## 七、多路并行模型分级与执行原则（2026-12-10 锁定）

- **推进节奏**：认可 Wave 1 → 2 → 3 大方向与 UI 独立并行轨，采取**走一步看一步、边动边调**，按实际合流反馈动态修正。
- **三档模型分级路由**：
  1. **重难 / 多边界 / 架构耦合复杂任务**：`codex exec -m gpt-6.2-sol -c model_reasoning_effort="high" -c service_tier="fast"`
  2. **常规中型工程实施任务**：`codex exec -m gpt-6.1-terra -c model_reasoning_effort="xhigh" -c service_tier="fast"`
  3. **最轻量 / 机械性 / 窄范围任务**：Antigravity **`flash`（思考等级必须为 `xhigh`）**
- **Codex 标准调用铁律（2026-12-10 锁定）**：
  - 统一开启 `service_tier="fast"`；
  - 窄切片直接用原生 `codex exec`（不用 `bili` 代理，提速减层），仅超长重上下文任务用 `bili codex exec`；
  - **外部精准切片 + 内部关闭 `-c features.multi_agent_v2.enabled=false`**；
  - 统一单聚合 Python 并发启动器、严格不相交文件白名单、Codex 内禁跑 `cargo`/`rustc`/`git commit`、主线程单工作树合并编测。

---

## 八、Wave 1 最终放闸定案（2026-12-10 `DECIDED`）

- **第 0 层基线已封板**：本地提交 `74dcba8b`（`MIOPUNCH-301`），回环 3 条失败与 `race_sync` `finish_write()` 缺陷全修，全套单测/集成/`--win`/`--wasm` 全绿。
- **UI 专题冻结线**：[scheme-2-v3.html](../prototypes/ui-bench/scheme-2-v3.html)（`2859` 行）暂定当前版本，进入后端 Wave 1 实施。
- **KDF 选型（方案 B，一步到位）**：联网引入纯 Rust `argon2 = "0.5"`（`default-features = false, features = ["alloc"]`，native + WASM 通吃）+ 离线已有 `chacha20poly1305` + `zeroize`，从 v1 第一天起统一采用 **`Argon2id + XChaCha20-Poly1305`** 版本化加密信封；锁入 `Cargo.lock` 后恢复全离线 `--locked --offline`。
- **8 路全开与动态调度**：授权 1A–1H 全部 8 路并发起跑（1A/1B/1C/1D `gpt-6.2-sol high fast`；1E/1F/1G `gpt-6.1-terra xhigh fast`；1H AGY `flash xhigh`），允许主线程按运行实况动态升降档、二次劈片或补刀。
- **公共入口零碰撞**：主线程在放闸前统一改完 `Cargo.toml` / `crates/miocube-core/Cargo.toml` / `Cargo.lock` / `lib.rs` 并预建 3 个新模块空桩（`crates/miocube-core/src/encrypted_envelope.rs`、`src/spool_file.rs`、`src/netcheck.rs`）；所有 Worker 均严禁触碰 `Cargo.toml`、`Cargo.lock`、顶层 `lib.rs` 及自身白名单之外任何文件，严禁在 Worker 内运行 `cargo` / `rustc` / `git commit`。


---

## 专题 7：虚拟组网（Virtual Networking — L1 Mesh TUN + L3 子网路由）

> 用户于 2026-12-10 至 2026-12-11 拍板定案，定位为 **Wave 4** 独立专题（在本轮 UI v3 + Wave 3 合并总验收后开干；先固化规格与 ADR）。

- **目标范围与商业/合规基线**：
  - **纳入**：**L1（TUN 虚拟网卡 + 确定性虚拟 IP）** + **L3（子网路由 Subnet Router）**，统一按 L1+L3 设计，实施可拆 Phase 1（L1）→ Phase 2（L3）。
  - **明确不做 / 暂缓**：**L2（短域名 DNS / NRPT / `systemd-resolved`）** 与 **L4（全局出口节点 Exit Node）**，彻底消除系统 DNS 污染、重名消歧与默认路由 `0.0.0.0/0` 抢夺风险。
  - **协议边界**：锁定 **纯 L3 单播（TCP/UDP/ICMP）**，不做 L2 TAP / 局域网广播。
  - **访客隔离**：**严格禁止访客（Guest）接入虚拟组网**，在成员会话能力协商、策略规则校验、数据面收包三层硬拦截（绝不走常规 `permits_service` 的访客分支）。
  - **开源定位**：MioCube 保持**持续开源发布**。

- **数据面架构与 `iroh 1.6.0` 传输硬不变量（代码实查确认）**：
  - 复用现有成员共享 QUIC 连接并启用 **RFC 9221 `QUIC DATAGRAM`**（`vendor/iroh 1.6.0` + `noq-proto 1.6.0` 已原生支持，且 `src/native_member_services.rs` 已在共享成员连接上复用 `read_datagram` 跑 `DI`/`DS`），100% 共享已验证的 UDP/TCP 双栈打洞、Relay、成员数据中继、256-bit TLS 1.3 加密与身份撤权体系；必须复用共享连接上的**唯一读循环**（版本化帧头解复用），严禁第二个 `read_datagram()` 抢包。
  - **硬不变量 1（MTU 1280 隧道分片适配）**：`TUN MTU` 固定 **`1280` 字节**（符合 IPv6 RFC 8200 最小标准，不降 MTU）；因 `noq-proto` 初始/最小 QUIC MTU 为 `1200` 且 `max_datagram_size()` 随当前最小路径动态变化，发送路径须「能放单帧即直发，超 `max_datagram_size()` 时在隧道层做无重传有限分片与重组（按认证对端限制在途字节、包数与寿命），重组后再执行内层 IP/ACL 检查」。
  - **硬不变量 2（统一发送仲裁与真 Drop-Tail）**：TCP fallback 仍走 QUIC DATAGRAM；在加密前设立按包数和字节有界的虚拟 IP 发送队列，满队直接丢新包（drop-tail），由统一发送仲裁器通过 `send_datagram_wait` 调度并在撤权/换路时取消待发（避免原生 `send_datagram` 逐出旧包且隔离 `DI`/`DS` 键鼠/串流流量，防饿死）。
  - **防路由套娃**：必须把 MioCube 自己的 TUN 接口和虚拟地址从 `iroh` 底层发现与建路候选里彻底排除（`Overlay` 分类不等于已排除）。

- **单一虚拟地址池（创世/网络管理员可修改）与 L3 撞网段处理**：
  - **全网唯一地址池**（不拆分任何随机哈希 IPv4 别名池）：
    - **默认唯一 IPv4 池**：`100.64.0.0/10`（CGNAT 空间，与主流代理 Fake-IP `198.18.0.0/15` 零冲突）；节点地址由网络身份与公钥确定性派生，极罕见冲突用签名分配记录确定性解决（未解决前不宣告），主机仅按需安装 peer `/32`（不吞整段）。
    - **默认唯一 IPv6 池**：基于 `network_id` 派生的 ULA `/48`（`fdXX:XXXX:XXXX::/48`），主机按需安装 peer `/128`。
    - **管理员可修改规则**：允许**网络管理员（创世权限）**通过网络级签名配置事件修改这组唯一的 IPv4 池与 IPv6 ULA `/48` 池（非创世成员只读不可改）：
      - 合法性校验：IPv4 池仅允许合法私有/CGNAT 单播段（`10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`、`100.64.0.0/10`，且掩码不小于 `/24`；严禁公网/回环/链路本地/多播）；IPv6 池严格限定在 `fd00::/8` ULA `/48`（保持 4via6 地址布局稳定）。
      - 切换语义：全网成员收到已验签的新池配置后，按新池重算本机 VIP 与 peer 路由、原子切换 TUN 地址并清空旧池流表、重新运行 L3 冲突检测（UI/CLI 修改前明确提示现有虚拟 IP 长连接会短暂断开重连）。
  - **L3 子网路由与撞网段策略（物理 LAN 永远优先）**：
    - **不重叠远端 LAN**：仅安装本机显式接受的具体前缀（绝不安装默认路由），提供端仅在指定 LAN 网卡上转发并默认启用限定到该路由的 **SNAT**（远端 LAN 设备零静态路由改动；不引入 LAN 主动反向访问成员或站点间自动互联）。
    - **本机物理 LAN 重叠**：裸 IPv4 路由直接标为 `blocked: local-overlap`，绝不覆盖本机物理网段，也不偷塞 `/32` 抢占物理主机；Linux 通过内核 RPDB 专用路由表保证本地非默认物理路由先于 MioCube 表；Windows 漫游若无法保证内核级物理优先则不启用透明裸路由模式。
    - **两远端同网段重叠（如两站点均为 `192.168.1.0/24`）**：裸 IPv4 同一时刻仅允许显式接受其中一个站点；若需同时访问重叠站点或跨同址 LAN，复用**同一个 ULA `/48` 内的确定性 4via6**（`/48 + 16b type + 32b site_id + 32b IPv4`，提供端校验后做 v6↔v4 转换且 ACL 始终匹配原路由与原目标）；仅支持 IPv4 字面量的遗留应用直接用 MioCube 现有 `forward` 端口转发兜底。
    - **多提供者主备**：仅当管理员明确批准多个提供者归属**同一站点、同一逻辑路由**时才作为主备（同 CIDR 不等于同 LAN），新流选健康主提供者，旧流不跨提供者迁移状态；拒绝访问绝不回退宽前缀绕过 ACL。

- **ACL 授权模型（复用 `ServiceLedger`，一套有效规则、宿主保留硬开关）**：
  - 复用现有独立签名 `ServiceLedger`（引用 p2panda 管理图因果头，随成员同步携带），支持「本机改自己规则 + 网络管理员改远端提供者同一份规则」，**绝不另建可绕过提供端的全网覆盖式 ACL**。
  - **L1（虚拟 IP）**：按新流发起方向授权（A 连 B 由 B 的有效 ACL 授 A）；默认一句即设备级放行，可选按 `--proto` / `--port` 细化；**有状态回包**（TCP 状态 / 限时 UDP 元组 / 关联 ICMP）自动放行反向匹配，不要求对称配置也不允许 B 反向主动发起。
  - **L3（子网路由）**：严格解耦「**路由三闸门**（提供端发布 → 管理员批准 → 消费端本机接受）」与「**访问 ACL**（路由器按 `(发起设备, 路由, 可选子 CIDR/协议/端口)` 执行）」；批准和接受本身均不授予访问权限，管理员亦不可远程强开宿主 TUN 或替消费端装路由。
  - **撤权即时物理断流**：显式 `deny` 优先；同选择器并发写入按拒绝优先合并；撤权生效时立即清理匹配流表、SNAT 表与发送队列，接收端按授权代次丢弃迟到包，且**不中断**共享 QUIC 连接上的文件/剪贴板/串流等其他服务。

- **CLI 形态（方向 A — 彻底融入现有 `miocube` 命令树，仅增 `route` 组）**：
  ```text
  miocube status
  miocube set --virtual-network <on|off>
  miocube set --ipv4-pool <CIDR> --ipv6-pool <ULA/48>   # 仅创世/网络管理员可写

  miocube acl show [--provider <PEER>]
  miocube acl peer <PEER> virtual-ip <allow|deny|clear> [--provider <PEER>] [--proto <tcp|udp|icmp>] [--port <PORT_OR_RANGE>]
  miocube acl peer <PEER> subnet <allow|deny|clear> --route <ROUTE_ID> [--provider <PEER>] [--cidr <CIDR>] [--proto <tcp|udp|icmp>] [--port <PORT_OR_RANGE>]

  miocube route advertise <CIDR> [--backup-for <ROUTE_ID>]
  miocube route withdraw <ROUTE_ID_OR_OFFER_ID> [--provider <PEER>]
  miocube route approve <ROUTE_ID_OR_OFFER_ID> [--provider <PEER>]
  miocube route revoke <ROUTE_ID_OR_OFFER_ID> [--provider <PEER>]
  miocube route accept <ROUTE_ID> <on|off> [--via6]
  miocube route ls
  ```
  - 单条命令仅改单个对象或选择器（重复执行幂等，彻底杜绝 Tailscale 逗号列表误覆盖陷阱）；底层区分逻辑路由与单提供者宣告以支撑主备，CLI 对外默认允许同一 `<ROUTE_ID>` 通用（唯一匹配直接生效，多提供者冲突时再补 `--provider` / `OFFER_ID`）。

- **平台与最小权限边界**：
  - **Windows**：仅**系统服务模式**（`LocalSystem` + 随包官方签名 `wintun.dll`）创建与管理 TUN 及路由；单进程调试模式不启用，绝不静默弹 UAC。
  - **Linux**：`miocube daemon` 通过 `systemd` + 最小能力 **`CAP_NET_ADMIN`** 管理 `/dev/net/tun` 与 `netlink` / RPDB 路由（无需整进程 root）。
  - **可扩展抽象**：定义统一 `TunDriver` trait，为后续 Android `VpnService` 与 macOS `utun` 预留清晰插槽；Web 浏览器物理无 TUN，UI 自动隐藏。
  - **Wave 4 三大真机硬验收门槛**：① `1280 B` 内层包实穿直连 UDP / TCP carrier / 获准 relay 及动态切换；② Windows/Linux 漫游进入同址 LAN 时物理流量仍走物理网卡；③ 提供端撤权实时掐断现有流、回包与队列且不中断共享连接其他服务。
