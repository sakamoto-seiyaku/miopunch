# MioCube CLI 产品形态与跨平台宿主对接（讨论稿）

> **状态声明（2026-12-08）**：本篇为早期架构讨论沉淀，尚未转化为正式产品决策。在文末开放问题拍板并同步更新模块规范前，现行宿主与跨进程边界仍以 [NSH 客户端与平台宿主](../specs/client/hosts.md) 和 [ADR 0028](../adr/0028-windows-service-desktop-agent-and-user-companion.md) 为准。

---

## 一、现状盘点：仓库现有命令行入口与缺口

仓库目前**没有面向人类终端用户的产品级 CLI**（未引入 `clap` 等参数解析器，无 `miocube <subcommand>` 交互体验）。现有命令行入口分为三类：

1. **`miopunch-client`（JSON-lines 机器协议宿主）**
   - **代码位置**：[src/bin/miopunch-client.rs](../../src/bin/miopunch-client.rs)、[src/client_commands.rs](../../src/client_commands.rs)、[src/client_host.rs](../../src/client_host.rs)、[src/headless_host.rs](../../src/headless_host.rs)。
   - **已有能力**：`client_commands::Command` 已覆盖核心库几乎全部非桌面媒体能力，包含当前 Windows NSH 界面尚未接入的 4 项服务与高阶管理（见 [2026-12-06 应用健康度审计](2026-12-06-application-health-audit.md#p2体验打磨与工程健壮性)）：`Terminal*`、`Forward*`（TCP/UDP）、`Web*` / `WebSocket*`、`Guest*`、预授权码 `Precode*`、通用 `ServiceRule`、创世/托管/轮换/迁移/换机（`Genesis*` / `Custody*` / `Rotation*` / `Migration*` / `Replacement*`）以及 `Files*`、`Clipboard*`、`Ping`、`ObserveState`。
   - **主要局限**：
     - 前台模式独占 `.host-lock` 并从 `stdin` 读单行 JSON 请求，`stdin` EOF 即关闭节点；没有面向人类的子命令输出。
     - Linux `miopunch-client serve <DATA_DIR> <CONTROL_SOCKET>` 监听 `0600` Unix Domain Socket，但**缺少配套的 CLI 客户端二进制**，且强制 `StartMode::Open`（目录未初始化时直接报错退出，首次 `create` / `join` 必须停掉 systemd 服务手跑前台 JSON-lines）。
     - 远程终端通过 `TerminalSend` / `TerminalRead` JSON 轮询收发，未接通本地原生 Raw TTY 与终端窗口大小变更信号。

2. **`MioCube-Onboarding.exe`（Windows 单二进制多角色启动标志）**
   - **代码位置**：[platform/nsh-onboarding/src/launch.rs](../../platform/nsh-onboarding/src/launch.rs)、[platform/nsh-onboarding/src/main.rs](../../platform/nsh-onboarding/src/main.rs)。
   - **已有标志**：默认 UI、`--tray`、`--standalone`、`--share <PATHS...>`、`--share-host`、`miocube-onboarding://...` URL Scheme，以及 Windows 服务模式标志 `--install-service`、`--uninstall-service`、`--service`、`--desktop-agent`、`--service-name`、`--data-dir`。
   - **主要局限**：
     - 编译为 `windows_subsystem = "windows"`（GUI 子系统），在 PowerShell / `cmd.exe` 中执行会异步脱钩返回，无法承担标准 stdout 管道重定向与同步退出码契约。
     - Session 0 服务暴露的 Named Pipe `\\.\pipe\MioCube.User.<service>`（[src/windows_service/user_protocol.rs](../../src/windows_service/user_protocol.rs)）面向托盘伴随进程设计，同活动控制台会话限制单 `LeaseKind::UserCompanion` 租约，且协议仅覆盖 NSH UI 已接入的 4 项服务。

3. **底层探针与专项实验二进制**
   - 根包 `miopunch-native-probe`（[src/main.rs](../../src/main.rs)）及 `tools/native` 其余 11 个二进制服务于传输/浏览器集成测试（`MIOPUNCH_TEST_CLI`）与专项原型，不承担产品 CLI 职责。

---

## 二、总体方向：对标 Tailscale CLI 的“唯一节点宿主 + 薄 IPC 客户端”

1. **严守单机唯一节点不变量**：按 [hosts.md](../specs/client/hosts.md)，每台设备由宿主托管唯一原生节点（`.host-lock` 互斥）。产品 CLI（拟命名 `miocube`）**绝不自行打开数据目录创建第二个 QUIC 节点**，而是作为薄客户端经本地受控 IPC 连接正在运行的宿主节点。
2. **测试壳与产品 CLI 解耦**：保留 `tools/native` 中的 `miopunch-client` 与根包 `miopunch-native-probe` 不动，继续支撑现有自动化测试套件，避免历史测试契约束缚产品 CLI 体验。
3. **盘活全量核心服务**：通过 `miocube` CLI 优先把核心库已就绪的 `Terminal`（真 TTY）、`Forward`（端口转发）、`Guest` / `ACL` 与网络诊断暴露为开箱即用的终端体验，同时全命令统一提供人类可读输出与 `--json` 机器输出。

---

## 三、结合各平台宿主拆分的对接设计

各平台宿主按各自操作系统会话与安全边界托管节点，不把 Windows 的三进程特权隔离强加给其他平台：

### 1. Windows（三进程特权分离 + `--standalone` 单进程回退）

对照 [ADR 0028](../adr/0028-windows-service-desktop-agent-and-user-companion.md)、[ipc.rs](../../src/windows_service/ipc.rs) 与 [leases.rs](../../src/windows_service/leases.rs)，Windows CLI 需解决 **单伴随进程租约冲突**、**OpenSSH Session 0 远程运维被拒**、**`SYSTEM` 禁碰用户裸路径** 与 **GUI 子系统脱离控制台** 四项约束：

- **独立 Console 子系统二进制 `miocube.exe`**：
  - 与 `MioCube-Onboarding.exe` 同目录并排交付并加入 `PATH`。
  - `MioCube-Onboarding.exe` 保持 GUI 子系统单二进制三角色（`--service` / `--desktop-agent` / `--tray`）不变；`miocube.exe` 为纯 Console 子系统薄客户端，零 GUI / 媒体运行时依赖，保证同步退出码与管道重定向（如 `miocube status --json | jq`）正常工作。
- **后台服务新增独立 `PipeRole::Cli`（并发连接 + 按调用者令牌分级授权）**：
  - 不占用每控制台会话唯一的 `LeaseKind::UserCompanion` 租约，允许与托盘 UI 进程及多个终端窗口并发连接。
  - **本机管理员（`BA` / `SY`）**：**不限 Session ID**——支持在无人登录锁屏状态或 **OpenSSH（Session 0）** 远程终端中执行完整状态查询、入网审批、终端/转发及节点管理。
  - **当前活动控制台交互用户（`IU` 且 `session_id == active_console_session`）**：允许执行与托盘 UI 同权的日常查询、Ping、端口转发、远端终端与用户态文件收发；机器级服务安装/启停仍需管理员权限。
  - **非活动会话的普通用户**：直接拒绝连接。
- **文件读写留在 `miocube.exe` 用户态（遵守 ADR 0028 安全红线）**：
  - 恢复卡导出/校验、邀请码导入/导出等操作在 IPC 上**传递凭证字节**，由 `miocube.exe` 以调用者自身身份和当前工作目录（CWD）读写文件，禁止向 Session 0 `LocalSystem` 服务传裸路径代写磁盘。
  - `miocube send <peer> <path...>` 发文件由 `miocube.exe` 在本地打开并经流式 IPC 分块传输（或同会话委托在线的 `UserCompanion`），彻底杜绝 `SYSTEM` 符号链接提权写/读风险。
- **兼容 `--standalone` 免提权调试回退**：
  - `MioCube-Onboarding.exe --standalone` 启动时在用户态监听当前用户 SID 私有管道（如 `\\.\pipe\MioCube.Cli.User.<SID>[.<profile>]`）。
  - `miocube.exe` 按显式 `--pipe` → 指定 `--data-dir` 对应用户管道 → 系统服务管道的顺序自动连接，单进程开发调试与正式服务模式共用同一套 CLI 命令。

### 2. Linux（单用户 UID 模型，桌面与无界面宿主无特权分裂）

Linux 桌面宿主与无界面宿主（`systemd --user` 或专用系统服务账户）均运行在**同一目标用户 UID** 下，通过 `0700` 运行时目录下的 `0600` Unix Domain Socket + `SO_PEERCRED` 同 UID 校验通信，无跨特权文件属主问题：

- **支持 `miocube daemon` 未初始化（Unconfigured）空载启动**：
  - 消除当前 `miopunch-client serve` 空目录即退出的限制：守护进程在尚无节点身份时亦可启动并监听 `control.sock`（处于 `Unconfigured` 阶段）。
  - 用户直接通过 `miocube init` 或 `miocube join <invite>` 经 `control.sock` 在线完成建网、恢复卡确认或入网，全程无需停启 systemd 服务，也与未来 Linux 桌面 NSH UI 天然共享同一个后台节点。
- **单二进制无界面交付**：
  - Linux 服务器仅需安装单个 `miocube` 二进制（同时包含 `miocube daemon` 守护入口与全部 CLI 控制子命令，不依赖图形环境或 WebView）。

### 3. Android 与 浏览器 / PWA

- Android 应用沙箱与浏览器 WASM 节点各自独立托管生命周期，不提供本地进程外 CLI；它们在桌面与服务器的 `miocube peers`、`ping`、`send`、`acl` 等命令中作为标准远端节点参与交互与管理。

---

## 四、本地 IPC 协议与流式通道分层

建议在 Windows Named Pipe 与 Linux Unix Socket 之上复用 [src/windows_service/ipc.rs](../../src/windows_service/ipc.rs) 已具备跨平台测试基础的 `MCIP` 帧协议（`FrameKind::ControlJson` + `FrameKind::BinaryPayload`）及 [LeaseRegistry](../../src/windows_service/leases.rs) 连接级 RAII 租约机制，分为两类通道：

1. **控制 RPC 与状态订阅（Control Channel）**
   - 承载请求/响应式查询、入网、审批、ACL 变更及长耗时诊断事件流（如多模式吞吐测速采样、观察状态变更）。
2. **专用双向字节流通道（Stream Channel + RAII 连接租约）**
   - **原生交互式远程终端（`miocube terminal <peer>`）**：CLI 将本地终端切换至 Raw Mode（Unix `termios` + `SIGWINCH`，Windows Console Virtual Terminal + 窗口尺寸事件），建立独立本地流连接直通宿主远端 `Terminal` 会话字节流，消除 JSON 轮询延迟与转义损耗。
   - **前台/后台双模端口转发（`miocube forward`）**：
     - 默认前台运行（类 `ssh -L`）：转发规则绑定当前 CLI IPC 连接租约，`Ctrl+C` 或终端意外断开时宿主通过 RAII 租约自动关闭本地监听端口与远端转发流，不残留僵尸监听。
     - `--bg` 后台常驻（类 `tailscale serve --bg`）：交由宿主生命周期托管，支持 `miocube forward ls` 与 `miocube forward rm` 管理。

---

## 五、建议命令集草图

顶层保留高频直觉命令，低频高危治理动作收拢至子命令；所有子命令均支持 `--json`：

| 领域 | 建议命令形态 | 核心职责 |
|---|---|---|
| **状态与诊断** | `miocube status` | 本机节点 ID、网络锚点、运行阶段、宿主模式（Service / Standalone / Daemon）及待办提示（如恢复卡待确认） |
| | `miocube peers` | 成员与来宾列表、角色、在线状态、当前路径（直连 UDP/TCP / 成员中继）与服务可达性 |
| | `miocube ping <peer>` | 执行真实业务路径 Ping，展示 RTT、承载路径类型与阶段 |
| | `miocube links [<peer>]` | 展示候选路径详情、RTT、中继状态及可选吞吐测速（`--throughput`） |
| **入网与审批** | `miocube init` / `join` / `pair` | 冷启动建网（强制引导保存并确认恢复卡）、凭邀请/来宾凭证入网、发起配对 |
| | `miocube invite` | 签发一次性邀请、预授权码（`--precode`）或限时来宾凭证（`--guest --service ...`） |
| | `miocube requests` / `approve` / `reject` | 列举待处理入网申请并执行批准或拒绝 |
| **高频协作服务** | `miocube terminal <peer>` | 原生 TTY 交互式附着/新建/列举/结束远端保留工作区 |
| | `miocube forward ...` | 前台或 `--bg` 建立 TCP/UDP 端口转发、查看映射表（`ls`）、移除映射（`rm`）及管理本机暴露白名单（`expose`） |
| | `miocube send <peer> <path...>` | 命令行定向发送文件或目录；配合 `miocube files` 查看、接收或续传文件任务 |
| **权限与高阶治理** | `miocube acl ...` | 查看与修改本机服务开关及全网 `ServiceRule` 访问控制策略 |
| | `miocube admin ...` | 收纳低频创世与运维操作：角色任命/降权/强移除、恢复卡校验、创世托管（`custody`）、准入轮换（`rotate`）、私网迁移（`migrate`）、整机替换（`replace`） |
| **宿主管理** | `miocube daemon` / `service` | Linux 无界面守护进程入口；Windows 服务状态查询与安装/启停辅助 |

- **对端标识符 `<peer>` 解析约定**：支持 **唯一显示名前缀 / 短节点 ID 前缀 / 完整节点 ID**。当显示名重名或前缀匹配到多个成员时，CLI 拒绝盲选并打印候选完整节点 ID，确保与 [hosts.md](../specs/client/hosts.md#名称与状态观察)“允许重名、授权绑定完整身份”一致。

---

## 六、待拍板的开放问题（转正式规格前确认）

1. **Windows `PipeRole::Cli` 的跨会话权限细则**：
   - 本机管理员（`BA`）允许跨会话（含 OpenSSH Session 0）执行全量命令；
   - 普通交互用户（`IU`，限当前活动控制台会话）除查询、Ping、终端、端口转发、发文件外，是否允许执行节点级变更（如 `approve`、`acl`、`invite`），还是此类管理变更在系统服务模式下也开放给当前登录的交互用户（与当前托盘 UI 行为对齐）？
2. **端口转发（`miocube forward`）本地监听端口归属**：
   - **方案 A（推荐）**：无论前台还是 `--bg`，`127.0.0.1:<local_port>` 统一由后台宿主进程 `bind`（前台模式仅靠 IPC 连接租约控制生命周期，避免额外进程触发防火墙提示或二次转发拷贝）；
   - **方案 B**：前台模式由 `miocube` CLI 自身 `bind` 并经本地 IPC 流桥接，仅 `--bg` 由宿主 `bind`。
3. **跨平台本地控制协议的收敛路径**：
   - 是将现有 Windows `UserControlRequest`（[src/windows_service/user_protocol.rs](../../src/windows_service/user_protocol.rs)）扩展提升为跨平台共享宿主控制协议（取代 Linux `headless_host.rs` 的旧 JSON-lines），还是在 `ClientHost` 层保留独立于 Windows UI 伴随协议的通用 CLI RPC 集？
4. **分期落地顺序**：
   - **Phase 1**：跨平台宿主 `Cli` IPC 底座 + Linux 空载 `daemon` + 状态/诊断/入网闭环（`status` / `peers` / `ping` / `links` / `init` / `join` / `invite` / `approve`）；
   - **Phase 2**：开发者高频服务（`terminal` 原生 Raw TTY + `forward` 前后台端口转发）；
   - **Phase 3**：文件收发（`send` / `files`）、`acl` / `guest` 与 `admin` 高阶治理全量收口。
