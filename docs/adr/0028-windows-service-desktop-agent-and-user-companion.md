# Windows 宿主采用后台服务、高权限桌面代理与用户伴随进程分离

2026-12-08。本决策**严格限定为 Windows 平台宿主架构**，用于解决 Windows 特有的 Session 0 隔离、Winlogon／UAC 安全桌面与 UIPI／MIC 权限边界问题，**不适用于也不强加给 Linux 桌面、Linux 无界面宿主、Android 或浏览器／PWA**。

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
   - 承载 NSH 图形界面、托盘、D3D11 串流观看窗口与 WASAPI 播放、用户观看偏好（`%APPDATA%`）、Explorer `--share` 管道（`\\.\pipe\MioCube.Share.<SID>`），以及**全部用户上下文协作能力**：剪贴板（`RelayHost` / `OleSetClipboard` / `IStream`）、跨屏文件拖放（`RegisterDragDrop` / `DoDragDrop` / `IShellWindows`）与用户文件收发落盘。
   - 托盘「退出界面」仅关闭用户伴随进程，后台节点服务保持在线；无活跃用户伴随进程时，剪贴板、文件拖放与定向文件接收明确返回不可用／拒绝，不由 `SYSTEM` 代写用户磁盘。

## 放弃的替代方案

- **将全部功能塞入 `SYSTEM` 进程**：会破坏 Explorer 剪贴板 OLE 延迟渲染、跨屏拖放与映射网盘访问，并产生高权限写文件风险。
- **保留节点在用户进程、仅用服务做输入提权代理**：无法在开机登录屏或注销后保持无人值守联网与远程串流解锁。
- **服务直接 `ImpersonateLoggedOnUser` 无人值守落盘**：增加令牌模拟、跨会话路径校验与符号链接防护复杂度；当前阶段“完成大于完美”，文件 I/O 统一由登录用户伴随进程执行，后续如确有无人登录收文件诉求再另行评估。

现行规范：[NSH 客户端与平台宿主](../specs/client/hosts.md) · [桌面串流与窗口远控](../specs/services/stream.md) · [桌面键鼠与跨屏拖放](../specs/services/input.md) · [文件任务、保存与手动继续](../specs/services/files.md)。

调研与设计依据：[Windows 路线 2 一手技术调研](../notes/2026-12-08-windows-service-architecture-research.md) · [ADR 0025](0025-desktop-stream-session-and-input-arbitration.md) · [ADR 0027](0027-parsec-aligned-desktop-stream-pipeline.md)。
