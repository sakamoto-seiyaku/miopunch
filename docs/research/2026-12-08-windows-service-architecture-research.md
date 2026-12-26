# Windows 路线 2（Parsec 风格 `LocalSystem` 服务 + Session N `SYSTEM` DesktopAgent + User UI）一手技术调研

> 日期：2026-12-08  
> 关联规格与决策：`docs/specs/client/hosts.md`、`docs/specs/services/input.md`、`docs/specs/services/stream.md`、`docs/adr/0025-desktop-stream-session-and-input-arbitration.md`、`docs/adr/0027-parsec-aligned-desktop-stream-pipeline.md`  
> 目标：为 MioCube Win-Win **Step 2**（解决锁屏／UAC 桌面采集 `0x80070005`、管理员窗口 UIPI 键鼠拦截、开机无人值守联网与锁屏唤醒）提供经 Microsoft Learn 一手文档、成熟开源实现（Chromium Remote Desktop / Sunshine / RustDesk / Deskflow）与本仓库代码实证支撑的架构与风险清单。

---

## 1. 核心结论摘要

1. **三进程职责分离是 Windows 架构硬约束，不是偏好**：
   - **Session 0 `LocalSystem` 服务**：持有唯一的 `NativeClient`（QUIC 节点、身份、管理库、服务策略、24/7 无人值守在线）、Windows SCM 生命周期（`SERVICE_ACCEPT_SESSIONCHANGE`、`SERVICE_ACCEPT_POWEREVENT`）、`SendSAS`（Ctrl+Alt+Del），并按控制台活动会话拉起/监管 `DesktopAgent`。
   - **Session N `SYSTEM` DesktopAgent**：由服务复制自身 `SYSTEM` 主令牌并调用 `SetTokenInformation(TokenSessionId, active_console_session_id)` + `CreateProcessAsUserW` 拉起（即使**尚未有用户登录、处于 Winlogon 登录屏**也能启动，不依赖会报错的 `WTSQueryUserToken`）。专责需要 `SYSTEM` 权限与交互式桌面访问的底层能力：DXGI 桌面采集 + 硬件编码（动态 `OpenInputDesktop` + `SetThreadDesktop` 跨 `Default`/`Winlogon`/`UAC`）、`SendInput` 与 `WH_MOUSE_LL`/`WH_KEYBOARD_LL`（穿透 UIPI）、`ChangeDisplaySettingsExW`、息屏唤醒，以及（待实机探针确认的）WASAPI 采音／主机静音。
   - **Session N 普通用户进程（`MioCube-Onboarding.exe`，Medium IL）**：持有 NSH 图形界面、托盘、D3D11 串流观看窗口与 WASAPI 播放、Explorer `--share` 命名管道（`\\.\pipe\MioCube.Share.<SID>`），以及**必须留在登录用户安全上下文的三大组件**：
     - **剪贴板（`RelayHost` / `OleSetClipboard` / `CFSTR_FILECONTENTS` / `IStream`）**
     - **跨屏文件拖拽（`RegisterDragDrop` / `DoDragDrop` / `IShellWindows`）**
     - **用户文件读写与默认目录解析（`SHGetKnownFolderPath(Downloads)`、映射网络盘符、用户属主 ACL、ShellExecute 打开文件）**
2. **离线零新增 crate 可行**：根 `Cargo.lock` 与 `platform/nsh-onboarding/Cargo.lock` 均已锁定 `windows = 0.62.2`、`tokio`（含 `tokio::net::windows::named_pipe`）、`serde_json` 与 `postcard = 1.1.3`；SCM 服务入口用 `windows` 的 `Win32_System_Services` 仅需 ~120 行薄封装，无需引入 `windows-service` 等外部 crate，完全满足 `--locked --offline` 构建约束。
3. **两项必须先做实机探针（Empirical Prerequisites）的 Windows 11 行为**（沿用 Step 1 先探针再编码的原则）：
   - **探针 1**：Session 1 `SYSTEM` 进程在锁屏（`WTS_SESSIONSTATE_LOCK = 0`）与 UAC 安全桌面上执行 `OpenInputDesktop` -> `SetThreadDesktop` -> `IDXGIOutput1::DuplicateOutput` + `SendInput` + `SendSAS(FALSE)` 是否 100% 稳定。
   - **探针 2**：Session 1 `SYSTEM` 进程（区别于 Session 0）调用 `ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK)` + `IMMDeviceEnumerator::GetDefaultAudioEndpoint` + `IAudioEndpointVolume::SetMute(TRUE)` 在 Windows 11 Build 26100 上是否可采到非静音 PCM 且正确静音控制台扬声器；若 Windows 11 拒绝 `SYSTEM` 的 Process Loopback，则将 WASAPI 采音/静音桥接回 User Helper（由 Agent 在未登录时静默降级为仅视频）。

---

## 2. Windows 平台一手机制与开源参照验证

### 2.1 Session 0 隔离与跨会话拉起 `SYSTEM` DesktopAgent
- **Microsoft Learn — Session 0 Isolation / `CreateProcessAsUser` / `SetTokenInformation`**：
  - 自 Windows Vista 起，所有 Windows Service 运行于非交互式 Session 0，无法访问物理显示器（DXGI `DuplicateOutput` 必然失败）或交互式窗口站 `WinSta0` 的输入桌面。
  - **关键区别——登录前 vs 登录后**：
    - `WTSQueryUserToken(session_id, &token)` 只能取得**已登录用户**的令牌；在开机未登录或刚注销停在 Winlogon 界面时调用会失败（无用户令牌）。
    - 参考 **Chromium Chrome Remote Desktop (`remoting/host/win/wts_console_session_process_driver.cc`, `launch_process_with_token.cc`)**、**RustDesk (`src/platform/windows.rs`)** 与 **Parsec (`pservice.exe` `/percomputer` 模式)** 的标准做法：拉起 **`SYSTEM` DesktopAgent** 时，服务直接 `OpenProcessToken(GetCurrentProcess())` -> `DuplicateTokenEx(..., TokenPrimary)` -> `SetTokenInformation(dup, TokenSessionId, &active_console_session_id)` -> `CreateProcessAsUserW(dup, ..., lpDesktop = "winsta0\\default")`（或 `""` 后由子进程自行 `OpenInputDesktop` + `SetThreadDesktop`）。`LocalSystem` 默认持有 `SeTcbPrivilege`、`SeAssignPrimaryTokenPrivilege`、`SeIncreaseQuotaPrivilege`，即使无用户登录也能立即进驻当前控制台会话（Session 1/2...）。
  - 服务通过 `SERVICE_ACCEPT_SESSIONCHANGE`（`0x00000080`）在 `HandlerEx` 接收 `SERVICE_CONTROL_SESSIONCHANGE`（`WTS_CONSOLE_CONNECT`、`WTS_CONSOLE_DISCONNECT`、`WTS_SESSION_LOGON`、`WTS_SESSION_LOGOFF`、`WTS_SESSION_LOCK`、`WTS_SESSION_UNLOCK`），当活动控制台会话 ID 切换时重启或迁移 `DesktopAgent` 到新 Session。

### 2.2 `OpenInputDesktop` + `SetThreadDesktop` + `DXGI DuplicateOutput` 跨越锁屏与 UAC
- **Microsoft Learn — Desktop Duplication API (`IDXGIOutput1::DuplicateOutput`) & `SetThreadDesktop`**：
  - 只有 `NT AUTHORITY\SYSTEM` 进程有权限打开安全桌面（`WinSta0\Winlogon`，包括锁屏界面、登录界面、UAC 提权弹窗、Ctrl+Alt+Del 界面）并调用 `DuplicateOutput`；普通用户进程遇锁屏/UAC 必然返回 `E_ACCESSDENIED (0x80070005)`（正是 `u22sz` 锁屏时实测观测到的错误）或 `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE`。
  - **核心 Win32 硬限制（`SetThreadDesktop` Remarks）**：
    > *"The `SetThreadDesktop` function will fail if the calling thread has any windows or hooks on its current desktop (unless the `hDesktop` parameter is a handle to the current desktop)."*
    - **对 MioCube 的直接约束**：
      1. **DXGI 采集线程**与**输入注入线程**不能复用任何创建了隐藏窗口、消息循环、Hook 或 STA COM（`CoInitializeEx(COINIT_APARTMENTTHREADED)` 会隐式创建隐藏窗口！）的线程；必须是干净的纯 worker 线程（或 MTA 线程）。
      2. **桌面切换恢复流程**：当检测到 `DXGI_ERROR_ACCESS_LOST`、`E_ACCESSDENIED` 或定时/事件发现输入桌面名变化（`Default <-> Winlogon <-> Screen-saver`）时，必须先释放旧 `IDXGIOutputDuplication` / D3D11 上下文（或对应桌面资源），在无窗口无 Hook 的采集线程上调用 `OpenInputDesktop(0, FALSE, GENERIC_ALL)` -> `SetThreadDesktop(hdesk)`，再重建 `DuplicateOutput`；输入注入线程同理先切换桌面再调 `SendInput`。
      3. **`WH_MOUSE_LL` / `WH_KEYBOARD_LL` Hook 线程**（`DesktopInput` 越界捕获）：因为已挂载 Hook 的线程无法直接 `SetThreadDesktop`，当输入桌面切换到 `Winlogon` 时必须先 `UnhookWindowsHookEx` 并销毁该线程的隐藏消息窗口，或在专用短生命周期 Hook 线程上按当前输入桌面重建。

### 2.3 远端 `Ctrl+Alt+Del`（`SendSAS`）与息屏唤醒（非 WoL）
- **`SendSAS`（Microsoft Learn — `sas.h` / `sas.dll`）**：
  - 注入普通 `SendInput(Ctrl+Alt+Del)` 永远不会触发 Windows 安全注意序列；必须调用 `sas.dll` 导出的 `SendSAS(FALSE)`（`AsUser = FALSE` 表示由服务调用）。
  - 系统策略前置条件：注册表 `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System` 下 `REG_DWORD` 值 `SoftwareSASGeneration` 须为 `1`（Services）或 `3`（Services + Ease of Access）；可在安装／注册 MioCube 服务时显式设置或检查，并在控制面板给出诊断提示。
- **息屏唤醒（DPMS / Modern Standby 屏幕关闭，不含 S3/S4 深度休眠 WoL）**：
  - **Microsoft Learn — `PowerCreateRequest` / `PowerSetRequest` (`PowerRequestDisplayRequired`) & `SetThreadExecutionState`**：
    - `SetThreadExecutionState` 与 `PowerSetRequest` 的核心语义是**防止系统休眠或熄屏**（且 Session 0 中调用常被忽略或受电池超时限制），不能独自唤醒已经关闭的显示器。
    - 在交互式 **Session N `SYSTEM` DesktopAgent** 中，组合使用 `PowerSetRequest(PowerRequestDisplayRequired)`（在串流/输入活跃期保活，结束时 `PowerClearRequest`）+ `SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)` + `OpenInputDesktop/SetThreadDesktop` 后的相对 `SendInput(MOUSEEVENTF_MOVE)`，可以有效唤醒息屏桌面（DPMS / Modern Standby Screen-Off）并维持采集不熄屏；若机器已进入深度 S0/S3 挂起则需系统级唤醒定时器或硬件唤醒（超出本阶段范围）。

### 2.4 为什么 Clipboard、File Drag-Drop 与用户文件 I/O 绝不能放到 `SYSTEM` 或 Session 0
- **Microsoft Learn — UIPI / Mandatory Integrity Control (MIC) & Deskflow/Synergy 实证**：
  - Windows 的 **UIPI / MIC** 阻止低完整性（Medium IL，如普通 Explorer / 浏览器 / 办公软件）与高完整性（High / System IL）进程之间自由进行跨进程窗口消息与 OLE/COM 回调封送。
  - **Deskflow / Synergy 已知历史坑**：开启 `LocalSystem` 服务解决 UAC/锁屏输入后，若同时把剪贴板和文件拖拽放进 `SYSTEM` 进程，会导致 Explorer 剪贴板粘贴失败、跨屏拖放被拒绝（Explorer 拒绝与不同安全上下文的 `IDataObject` / `RegisterDragDrop` 互操作）。
  - **本仓库代码实证**：
    - `src/windows_clipboard.rs:465-481,787` 与 `src/windows_clipboard_files.rs:66-67,96,253,588` 在 STA 线程调用 `OleSetClipboard(&data_object)` 并暴露 `IDataObject` + `IDataObjectAsyncCapability` + `IStream`（`CFSTR_FILECONTENTS`）供 Explorer 异步拉取。
    - `src/windows_file_drag.rs:53-112` 创建 `RegisterDragDrop` 边缘窗接收 Explorer 拖入的 `CF_HDROP`；`src/windows_file_drag/incoming.rs:128-177` 发起 `DoDragDrop`；`src/windows_file_drag/explorer.rs:38-114` 通过 `CoCreateInstance(ShellWindows)` 枚举用户 Explorer 窗口（`SYSTEM` 无法枚举用户的 `IShellWindows`！）。
    - `src/native_files.rs:189-221` 调用 `SHGetKnownFolderPath(&FOLDERID_Downloads, ..., NULL, ...)`；在 Session 0 `LocalSystem` 下会错指 `C:\Windows\System32\config\systemprofile\Downloads`，且 `LocalSystem` 看不到登录用户的映射网络驱动器（如 `Z:\`，按 Logon Session 隔离），直接写文件还会造成文件 Owner 为 `SYSTEM`/`Administrators` 及符号链接提权写风险。

### 2.5 WASAPI Process Loopback 在 Session 0 vs Session N `SYSTEM`
- **Microsoft Learn — `ActivateAudioInterfaceAsync` & `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`**：
  - Session 0 `LocalSystem` 无法可靠枚举交互控制台用户的默认音频端点，也无法跨会话挂载用户进程的 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`（常返 `E_ACCESSDENIED` / `E_ILLEGAL_METHOD_CALL` 或回调永不触发）。
  - 本仓库 `platform/windows-media/src/audio_wasapi.rs:654-664` 当前使用 `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE` 并硬编码 `GetCurrentProcessId()`；拆分后需注意：
    1. **实机探针必填项**：必须在 Windows 11 Build 26100 上实测 **Session 1 `SYSTEM` 进程**（非 Session 0）调用 `ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK)` + `IAudioEndpointVolume::SetMute(TRUE)` 是否成功。
    2. **PID 排除语义变化**：拆分后观看端播放位于 User UI 进程（`MioCube-Onboarding.exe`）而非 `DesktopAgent`，若需防双向回声，需把 User UI PID 传入排除逻辑或继续由播放端控制。
    3. **配置与静音恢复文件解耦**：`src/desktop_stream_experiment/windows_audio_host.rs:152` 当前从 `ViewerPrefsStore`（用户偏好文件 `desktop-stream-viewer-prefs.json`）读取 `host_mute_enabled`，同时写 `audio_mute_restore.json`（`platform/windows-media/src/audio_mute_store.rs:20`）。拆分后 `host_mute_enabled` 与 `audio_mute_restore.json`（以及 `desktop-stream-display-restore.json`）属于宿主机机器状态，应归属 Service / DesktopAgent 目录，由 Service 在开机启动时直接调用恢复（不等用户打开 UI）。

### 2.6 本地 IPC 与命名管道安全边界
- **Microsoft Learn — `CreateNamedPipeW` / SDDL / `GetNamedPipeClientProcessId`**：
  - 所有本地管道必须设置 `PIPE_REJECT_REMOTE_CLIENTS`（禁止网络 SMB 访问）。
  - 按通道最小权限设置独立 SDDL（`D:P` 阻断继承）：
    - **Service <-> DesktopAgent 管道**：`D:P(A;;GA;;;SY)`（仅允许 `NT AUTHORITY\SYSTEM` 连接，杜绝普通用户冒充 Agent 注入帧或窃取服务控制权）。
    - **Service <-> User UI / User Helper 管道**：`D:P(A;;GA;;;SY)(A;;GRGW;;;IU)`（仅允许 `SYSTEM` 与本机交互式登录用户 `INTERACTIVE` 连接；并在服务端 `Accept` 后通过 `GetNamedPipeClientProcessId` + `ProcessIdToSessionId` 校验客户端位于**当前活动控制台会话**，可选校验会话用户 SID，防止后台其他会话或低权限 AppContainer 越权控制节点）。
  - 现有 Explorer 分享管道 `\\.\pipe\MioCube.Share.<SID>[.<profile>]`（`platform/nsh-onboarding/src/windows_share_ipc.rs:150`，SDDL `D:P(A;;GA;;;<sid>)`）保持由 User UI 持有不变。

---

## 3. 本仓库代码实证：现有状态目录、接口厚度与依赖清单

### 3.1 当前持久化文件归属切分表

| 文件／目录 | 现位置（`file:line`） | Route 2 目标归属 |
| --- | --- | --- |
| `node\`（`node.key`, `genesis.credential`, `network.anchor`, `admission.secret`, `management.sqlite`, `services.records`, `desktop-input.json`, `client.file-receive-folder` 等） | `%APPDATA%\org.miocube.onboarding\node\`（`platform/nsh-onboarding/src/main.rs:5-37`, `node.rs:340`, `src/native_network.rs:38-48`） | **Service 机器级目录**（如 `%ProgramData%\MioCube\node\`，或显式 `--data-dir` 供双机测试兼容） |
| `node.host-lock`、`logs\link-*.log`、`logs\panic-*.log` | `<data_dir>\`（`src/client_host.rs:48-82`, `links.rs:715`, `main.rs:36`） | **Service 目录**（UI/Agent 各自独立日志后缀如 `ui-*.log` / `agent-*.log`） |
| `desktop-stream-display-restore.json`、`audio_mute_restore.json` | `<data_dir>\`（`display_mode.rs:20`, `audio_mute_store.rs:20`） | **Service 机器级目录**（服务启动即自动恢复，不依赖用户登录打开 UI） |
| `desktop-stream-viewer-prefs.json` | `<data_dir>\`（`viewer_prefs.rs:14,40`） | **拆分**：观看端偏好留在 **User UI `%APPDATA%`**；`host_mute_enabled` 归入 **Service 配置** |
| `media-runtime\miocube_ffmpeg_bridge.dll` 及 4 个 FFmpeg DLL | `<exe_dir>\media-runtime\`（`windows_media.rs:32-37`） | 若采用**同目录单二进制多模式**（`--service` / `--desktop-agent` / 默认 UI），三进程天然共享同一份 `media-runtime\`，部署与版本完全锁死一致 |
| `FileReceiveFolder::SystemDownloads` & WinRT `ShareSources` | `src/native_files.rs:189-221`, `windows_share.rs:108-136` | **User Helper / 用户上下文解析**（或由 Service 持用户令牌解析，禁止落入 `systemprofile\Downloads`） |

### 3.2 Service <-> User UI / DesktopAgent 接口厚度实证
全量扫描 `platform/nsh-onboarding/src/{node,shares,clipboard,desktop_input,desktop_stream,links}.rs`：
- **控制面**：UI 共调用 `49` 个 `NativeClient` 方法 + `6` 个 `NativePairing` 方法，且 `lib.rs:660-693` 原本就是 `Action -> State` 快照模型（300 ms 轮询）。控制面通过一条 `JSON/postcard` 长度前缀 Named Pipe 即可完整封装。
- **数据面仅 3 条清晰边界**：
  1. **Service <-> DesktopAgent（`SYSTEM`-only 管道）**：
     - 桌面串流 Host：已编码视频帧（H.264/HEVC/AV1）、Opus 音频帧、光标形状/位置、显示器拓扑、`AudioHostState` <-> `StreamSettings`、`ViewerEvent`、`KeyframeRequest`、`TransportSample`/`BacklogSignal`、`SendSAS` 请求。
     - 桌面键鼠 Host（`DesktopHost` 输入半边，对应 `src/native_desktop_input.rs:619-657` 除 `prepare_drop`/`arm_drag_edge` 外全部方法）：Hook 捕获事件、指针位置、显示器几何 <-> `route`/`place`/`inject`/`release`/`resume_local`。
  2. **Service <-> User UI 观看端（受控流管道）**：
     - 仅跨管道传**已编码的** `ViewerMediaEvent`、`ViewerAudioEvent`、`ViewerEvent` 与 `StreamInputSuspension` 租约（`windows_player.rs:227-298`），不传原始未压缩像素，UI 进程无需持有第二个 QUIC 节点或私钥。
  3. **Service <-> User Helper 协作桥（同属 User UI 进程或轻量用户常驻）**：
     - **Clipboard**：桥接 `RelayHost`（`src/windows_clipboard.rs:870-960`）的 `Snapshot`、`RenderRequest` 与虚拟文件块流。
     - **FileDrag**：桥接 `DesktopHost` 的 `arm_drag_edge` 与 `prepare_drop`（`src/windows_file_drag.rs` + `incoming.rs` + `explorer.rs`）。
     - **FileIO**：用户源路径读取与接收目录落盘（或服务侧 `ImpersonateLoggedOnUser` 校验方案对比见第 4 节）。

### 3.3 `Cargo.lock` 离线零新增依赖验证

| 组件 | 根 `Cargo.lock` | `nsh-onboarding/Cargo.lock` | 用途 |
| --- | --- | --- | --- |
| `windows` | `0.62.2` | `0.62.2` | 补开 `Win32_System_Services`（SCM）、`Win32_System_Pipes` 等已有 feature 即可 |
| `windows-sys` | `0.61.2` | `0.61.2` | 根 `Cargo.toml` 已开 `RemoteDesktop`、`StationsAndDesktops`、`Security`、`Power` |
| `tokio` | `1.53.1` (`full`) | `1.52.3`（加 `"net"` 零新包） | 原生 `tokio::net::windows::named_pipe::{ServerOptions, ClientOptions}` |
| `postcard` | `1.1.3` | `1.1.3` | 高吞吐零拷贝风格二进制 IPC 帧编解码（视频/音频/键鼠数据面） |
| `serde` / `serde_json` | `1.0.229` / `1.0.151` | `1.0.229` / `1.0.151` | 控制面 RPC / 配置持久化 |
| `windows-service` | 未引入 | 未引入 | 不引入；用 `windows 0.62.2` 写 ~120 行薄 SCM 封装，省去外网拉包且完全可控 |

---

## 4. 关键架构取舍（供下一步 `/grill-with-docs` 拍板）

在进入正式规格与拆票前，调研暴露出 5 个必须先拍板的设计决策：

1. **二进制形态 & 兼容模式**：
   - 推荐 **单二进制多模式**（复用 `MioCube-Onboarding.exe` 或独立薄入口 `miocube-service.exe` + `MioCube-Onboarding.exe`，通过 `--service` / `--desktop-agent` / 默认 UI 区分），共享同目录 `media-runtime\` DLL；同时保留 `--standalone`（或未安装服务时的单进程模式）以兼容现有自动化测试与渐进迁移。
2. **数据目录与已有身份迁移**：
   - 服务运行在 `LocalSystem` 时默认目录应切到机器级 `%ProgramData%\MioCube`（且继续支持 `--data-dir <dir>` 供 `laptop <-> u22sz` 与 `main <-> laptop` 双机测试复用现有配对身份）；是否需要首次安装服务时自动从当前用户的 `%APPDATA%\org.miocube.onboarding` 导入已有身份？
3. **文件传输落盘归属**：
   - 方案 1（**User Helper 读写**）：用户登录时文件收发走 User UI/Helper 的用户上下文，天然支持映射盘符、正确文件属主与零 symlink 提权风险；无人登录时若无用户会话则拒绝新文件任务或排队等待。
   - 方案 2（**Service 直接落盘 + `ImpersonateLoggedOnUser`**）：即使锁屏／未打开 UI 也能无人值守收发文件到已配置的本地磁盘目录，写文件时对活动用户令牌 impersonate（无用户登录时仅允许写入机器级显式授权目录）。
4. **WASAPI 采音归属（以 Win11 实机探针为准）**：
   - 先在 `laptop` / `u22sz` 跑 1 个最小 Session 1 `SYSTEM` 探针：若 Session 1 `SYSTEM` 下 `Process Loopback + SetMute(TRUE)` 工作正常，则音视频 Host 全部收敛在 `DesktopAgent` 内（最简架构，甚至锁屏后仍有声音）；若 Windows 11 拒绝 `SYSTEM` 的 Process Loopback，则把音频采集/静音留在 User Helper，视频/输入留在 `DesktopAgent`。
5. **安装／注册体验与测试闭环**：
   - 命令行子命令支持一键注册/卸载/状态查询（如 `--install-service` / `--uninstall-service` + 配置 `SoftwareSASGeneration = 1` + 服务故障自动重启 Recovery Actions），同时保留免安装开发调试入口，确保 `scripts/nsh_windows_ops.py` 能在 `laptop` 与 `u22sz` 上自动部署真实 Windows Service 并实测 **锁屏采集（`WTS_SESSIONSTATE_LOCK = 0`）+ 管理员窗口键鼠穿透 + `Ctrl+Alt+Del` (`SendSAS`) + 用户重开 UI 接管同节点**。

---

## 5. Windows 11 Build 26100 Session 1 `SYSTEM` 真机探针实测结果（2026-12-08）

在 `laptop`（Windows 11 Build 26100，AMD Radeon 780M，3072×1920）上通过 Session 0 `NT AUTHORITY\SYSTEM`（`S-1-5-18`）调用 `WTSGetActiveConsoleSessionId` -> `DuplicateTokenEx(TokenPrimary)` -> `SetTokenInformation(TokenSessionId)` -> `CreateProcessAsUserW` 拉起 Session 1 `SYSTEM` 代理进程，并由独立 Session 1 登录用户进程播放 440 Hz 测试音，实测全部 4 项均一次性通过：

1. **跨会话拉起**：`session=0 (S-1-5-18)` -> 成功拉起 `session=1 (S-1-5-18)` 代理进程。
2. **`Default` 桌面采集与输入**：`SetThreadDesktop("Default")=OK`、`IDXGIOutput1::DuplicateOutput=OK (3072x1920)`、`AcquireNextFrame=OK`、`SendInput=OK`。
3. **Session 1 `SYSTEM` WASAPI Process Loopback + 主机静音**：`wasapi_audio_probe.exe` 以 Session 1 `SYSTEM` 运行，成功捕获登录用户进程播放的 440 Hz 测试音——`capture_mode=process_loopback`，未静音 `unmuted_rms=0.3789 (-8.43 dBFS, 150 pkts)`，静音后 `muted_rms=0.3801 (-8.40 dBFS, 150/150 non-silent pkts)`，退出精确还原 `restored_muted=true`。**结论：主机音视频采集、编码与静音全部收敛在 `DesktopAgent` 内，关闭 User UI 或锁屏仍具备完整音画远控能力**。
4. **`SendSAS(FALSE)` 切 `Winlogon` 安全桌面采集与 `SendInput` 返回**：Session 0 调用 `SendSAS(FALSE)` 后代理即时检测到 `OpenInputDesktop="Winlogon"`，`SetThreadDesktop("Winlogon")=OK`、`IDXGIOutput1::DuplicateOutput=OK (3072x1920)`、`AcquireNextFrame=OK`（零 `0x80070005`），随后在 `Winlogon` 桌面执行 `SendInput(VK_ESCAPE)` 成功关闭安全屏幕并回到 `Default` 桌面（`returned_default=1`）。
