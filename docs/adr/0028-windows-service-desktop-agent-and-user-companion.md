# Windows 宿主采用后台服务、高权限桌面代理与用户伴随进程分离

2026-12-08；2026-12-11 修订。本决策**严格限定为 Windows 平台宿主架构**，用于解决 Windows 特有的 Session 0 隔离、Winlogon／UAC 安全桌面与 UIPI／MIC 权限边界问题，**不适用于 Linux 或浏览器／PWA**；跨平台本地控制面另见 [ADR 0031](0031-unified-local-api-and-cross-platform-cli.md)。

## 背景与约束

Windows 单进程用户态宿主（`MioCube-Onboarding.exe`）面临三项操作系统级硬约束：

1. **开机无人值守与锁屏断联**：用户态进程须在登录交互会话后启动，重启至登录屏或注销时无法保持本机节点在线。
2. **安全桌面与 UIPI 阻断**：普通权限（Medium IL）进程无法在 Winlogon 锁屏／登录界面或 UAC 提权弹窗上执行 DXGI `DuplicateOutput`（返回 `0x80070005`）与 `SendInput`，且向管理员窗口注入键鼠会被 UIPI 静默拦截，也无法发送 `Ctrl+Alt+Del`（`SendSAS`）。
3. **用户上下文与 OLE/COM 隔离**：如果为了穿透 UIPI 而把整个应用直接放进 Session 0 或以 `NT AUTHORITY\SYSTEM` 运行，Windows 会反向破坏三项核心协作能力——剪贴板 `OleSetClipboard`／`IStream` 异步虚拟文件延迟渲染、跨屏文件拖放 `RegisterDragDrop`／`DoDragDrop`／`IShellWindows` 以及登录用户的默认「下载」目录、映射网络驱动器与文件属主 ACL（且引入 `SYSTEM` 符号链接提权写风险）。

## 决策：Windows 三进程特权分离（单二进制多模式）

Windows 服务模式采用单可执行文件（`MioCube-Onboarding.exe` 与同目录 `media-runtime\` DLL 共享版本）的多模式三进程协作边界，同时保留无须管理员安装即可运行的 `--standalone` 单进程调试回退，且当前测试阶段不维护旧 `%APPDATA%` 身份自动迁移逻辑；`platform/nsh-onboarding/windows/app.manifest` 不嵌入 `<msix>` 外部位置标识（Windows 11 AppModel 会对声明 `<msix>` 的 PE 拒绝 `LocalSystem` SCM 启动并返回 `ERROR_ACCESS_DENIED (5)`；系统 ShareTarget 与现代右键菜单仍通过 `AppxManifest.xml` 与 `miocube_share_shell.dll` 激活）：

1. **Session 0 `LocalSystem` 后台节点服务（`--service`）**：
   - 独占本机[节点身份](../../GLOSSARY.md)、管理库、服务策略、QUIC 联网与机器级状态目录（默认 `%ProgramData%\MioCube`，支持 `--data-dir` 覆盖；包含 `desktop-stream-display-restore.json`、`audio_mute_restore.json` 与宿主机自动静音开关，开机即自动恢复异常残留）。
   - 通过 Windows SCM（`SERVICE_AUTO_START`、崩溃自动重启、`SERVICE_ACCEPT_SESSIONCHANGE`）监听控制台会话切换与锁屏／登录事件；负责授权后的 `SendSAS(FALSE)`（安装服务时配置 `SoftwareSASGeneration = 1`）。
   - 当活动控制台会话存在时（含尚未有用户登录的登录屏），复制自身 `SYSTEM` 主令牌并设置 `TokenSessionId` 后经 `CreateProcessAsUserW` 拉起对应会话的桌面代理；会话切换时自动迁移。
2. **Session N `SYSTEM` 桌面代理（`--desktop-agent`）**：
   - 运行在当前活动控制台会话，仅通过 `PIPE_REJECT_REMOTE_CLIENTS` + `D:P(A;;GA;;;SY)` 命名管道与后台节点服务通信。
   - 专责需要交互式桌面与 `SYSTEM` 权限的能力：跨 `Default`／`Winlogon`／UAC 桌面动态执行 `OpenInputDesktop` + `SetThreadDesktop` 的无窗口无 Hook DXGI 采集与硬件编码、穿透管理员窗口／UAC／受控端锁屏的 `SendInput` 与低级键鼠 Hook、宿主机显示模式切换与还原、息屏唤醒（`PowerRequestDisplayRequired` + `SetThreadExecutionState` + 安全桌面相对输入，不含 S3/S4 WoL），以及宿主机系统音频回环与自动静音（已于 Windows 11 Build 26100 实机探针证实：Session 1 `SYSTEM` 代理可直接调用 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` + `IAudioEndpointVolume::SetMute(TRUE)` 采集交互用户音频并在静音下持续输出非静音 PCM，无需拆回用户进程；仅在排除播放端进程树时可由服务传入当前 User Companion PID 防嵌套回声）。
3. **Session N 普通用户伴随进程（默认 UI / `--tray`，Medium IL）**：
   - 随用户登录静默自启到托盘，经 `PIPE_REJECT_REMOTE_CLIENTS` + `D:P(A;;GA;;;SY)(A;;0x0012019b;;;IU)` 命名管道接入后台服务（其中 `0x0012019b` 为 `FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES`，严格排除 `FILE_CREATE_PIPE_INSTANCE = 0x4`，防止普通用户抢注同名管道实例；服务端以 `GetNamedPipeClientSessionId` 校验客户端属于当前活动控制台会话，并在控制台切换或用户注销时立即撤销旧会话连接及租约），绝不创建第二个 QUIC 节点。
   - 承载 NSH 图形界面、托盘、D3D11 串流观看窗口与 WASAPI 播放、用户观看偏好（`%APPDATA%`）、Explorer `--share` 管道（`\\.\pipe\MioCube.Share.<SID>[.<profile>]`），以及**全部用户上下文协作能力**：剪贴板（`RelayHost` / `OleSetClipboard` / `IStream`）、跨屏文件拖放（`RegisterDragDrop` / `DoDragDrop` / `IShellWindows`）与用户文件收发落盘。
   - 关窗入托盘保留全部桌面能力。托盘或设置页的「退出应用（仅保持底层连接）」在关闭伴随进程前，经 Conn #1 请求 `SuspendDesktopAppsForTrayExit`（Operator 或 Admin，无需 UAC），收到成功回执后才断开。服务立即终止活动串流、释放按键、还原显示模式与静音，停止跨屏键鼠捕获、路由和接收；剪贴板、跨屏拖放和定向收文件随伴随进程关闭而不可用，不由 `SYSTEM` 代写用户磁盘。
   - 挂起意图仅保存在服务内存，不修改总开关、ACL 或网络连接。刷新、锁屏、注销和桌面切换不能恢复桌面宿主；新伴随进程附着 Conn #1 时按原配置恢复。服务或机器重启清除挂起意图。没有明确退出时，未登录或锁屏不会阻止桌面代理按既有授权提供无人值守串流及 Winlogon 解锁。

## 安装、修复与卸载

每次调用先读取当前作用域的状态，再由 `InstallPlan` 计算差异。两个作用域独立执行、独立报告：

- **Machine**：提升权限运行 `--install-service`、`--repair-service` 或 `--uninstall-service`。安装与修复先验证并固定数据目录，再按需创建或更新服务、补齐查询权限和两项故障恢复设置、配置 SAS 策略。默认服务还管理 HKLM 的 `Run\MioCube`，使伴随进程在用户登录时启动；自定义服务不改此项。卸载等待服务停止后才删除服务，再清理自启项，保留节点数据和共享策略。
- **User**：普通用户在交互会话运行 `--install-user`、`--repair-user` 或 `--uninstall-user`，只管理 HKCU 的 Explorer 经典菜单和 COM 注册。注册前检查同目录的 `miocube_share_shell.dll`。系统 ShareTarget 和现代菜单所需的签名包身份由发行流程提供；两个作用域都不调用开发者注册脚本。

`Completed` 返回 0；`Partial` 返回 1，列出已完成的步骤（`applied`）、已确认撤销的步骤（`compensated`）、恢复点（`resume_at`）和原因（`cause`）。若本次新建了服务，失败时只用本次创建的句柄删除服务，并在 SAS 策略仍是本次写入值时恢复原值。已有服务就地修复，不因后续失败删除。安装或修复失败后用原服务名、数据目录和同一可执行文件重跑对应修复命令；卸载失败重跑卸载命令。恢复点用于诊断，重入时重新读取现场，不直接跳过目录验证。

## 状态目录与 IPC 隔离

机器级状态目录默认 `%ProgramData%\MioCube`，以仅 `SYSTEM` 与 `Administrators` 的非继承 DACL 和用途绑定 Machine DPAPI 保护；拒绝就地修补不可信的旧目录。临时协作缓冲用受配额限制、私密 DACL 的 [`SpoolFile`](../specs/services/files.md#用户文件数据面与临时缓冲)，不把用户路径交给高权限服务执行。

用户管道的四类连接按受验证的 `PipeRole` 隔离，角色、名称与三级鉴权以[宿主规范](../specs/client/hosts.md#windows-服务与四条用户连接)为准。Conn #1 控制不替代媒体、剪贴板／拖放或文件数据能力；Conn #3 不在 Session 0 调用 OLE，秘密剪贴板不参与同步；Conn #4 的用户路径 I/O 留在用户侧，断开保留半文件，无伴随进程明确拒收。Explorer 分享可启动伴随进程，文件规则见[文件任务](../specs/services/files.md)。独立 `PipeRole::Cli` 无须登录桌面即可查询；`ensure_service_query_status_dacl` 只给 `AU` 增加核对服务进程所需的 `SERVICE_QUERY_STATUS`，不授予管理服务的权限。

桌面代理使用 `PerMonitorV2`；`media_mux` 分离音视频代际，详见 [ADR 0027](0027-parsec-aligned-desktop-stream-pipeline.md)。仅服务模式加载随包官方签名的 Wintun 0.14.1，见 [ADR 0029](0029-virtual-network-l1-tun-and-l3-subnet-routing.md)。

## 放弃的替代方案

- **将全部功能塞入 `SYSTEM` 进程**：会破坏 Explorer 剪贴板 OLE 延迟渲染、跨屏拖放与映射网盘访问，并产生高权限写文件风险。
- **保留节点在用户进程、仅用服务做输入提权代理**：无法在开机登录屏或注销后保持无人值守联网与远程串流解锁。
- **服务直接 `ImpersonateLoggedOnUser` 无人值守落盘**：增加令牌模拟、跨会话路径校验与符号链接防护复杂度；当前阶段“完成大于完美”，文件 I/O 统一由登录用户伴随进程执行，后续如确有无人登录收文件诉求再另行评估。

现行规范：[NSH 客户端与平台宿主](../specs/client/hosts.md) · [桌面串流与窗口远控](../specs/services/stream.md) · [桌面键鼠与跨屏拖放](../specs/services/input.md) · [文件任务、保存与手动继续](../specs/services/files.md)。

调研与设计依据：[Windows 路线 2 一手技术调研](../notes/2026-12-08-windows-service-architecture-research.md) · [ADR 0025](0025-desktop-stream-session-and-input-arbitration.md) · [ADR 0027](0027-parsec-aligned-desktop-stream-pipeline.md)。
