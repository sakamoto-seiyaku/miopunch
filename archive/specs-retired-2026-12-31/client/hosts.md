# NSH 客户端与平台宿主

Windows、Linux 桌面和 Android 使用 Longbridge Native Shell（NSH）原生后端和 Rust 节点；浏览器／PWA 使用 NSH Web 后端及自己的 Rust/WASM 节点。Rust 应用掌管身份、授权、连接、持久状态和任务。界面订阅节点而不创建第二个节点；文件正文及无界终端输出不放入界面响应式状态。

Longbridge NSH 是唯一工作台壳（见 [ADR 0022](../../adr/0022-native-shell-ux.md)），不引入 WebView、Electron 或 Tauri；早期 Tauri 验证宿主与 Legacy Android / `headless_host` 验证壳均已退役移除。工作台布局、三平台原生皮肤、主题引擎与设备详情红线见[产品界面规范（UI v4）](ui-v4.md)；跨平台本地控制面与命令行契约见[统一 LocalAPI 与跨平台 CLI](local-api-and-cli.md)；图形界面不以新建节点或绕过宿主权限来弥补平台差异。

从设备列表手动访问服务时，先选设备、建立或复用可用连接，再使用其服务。用户不必先选载体或调整连接参数；界面不要求把所有服务铺在首页。

界面区分平台是否支持、服务是否开启、实际权限和当前可达性。入网区分联系中、等待批准、正在完成加入和已经加入；管理操作区分本地持久提交和其他节点已生效。候选线索、节点认证、引导通过、数据路径就绪、记录补齐和连接结束不是同一个“已连接”。明文诊断不输出秘密。设备详情分别呈现任命、降权和移除；来宾入口见[服务访问、单一 ACL 与限时来宾](../identity/access.md)。

## 节点归属和平台宿主

各平台按自身操作系统会话与安全边界托管唯一原生节点，不将 Windows 专属特权隔离模型强加给其他平台。本节完整承接 [ADR 0028](../../adr/0028-windows-service-desktop-agent-and-user-companion.md) 与 [ADR 0032](../../adr/0032-android-client-vpn-and-platform-bridges.md) 的平台宿主硬契约。

### Windows：单二进制多模式三进程分离与安装契约

Windows 宿主采用单可执行文件 `MioCube-Onboarding.exe`（与同目录 `media-runtime\` DLL 共享版本）承载四种运行模式：`--service`、`--desktop-agent`、默认 UI / `--tray` 与 `--standalone`（当前阶段不维护旧 `%APPDATA%` 身份自动迁移）。

**清单硬约束（禁止 `<msix>`）**：`platform/nsh-onboarding/windows/app.manifest` **严禁嵌入 `<msix>` 外部位置身份节点**——Windows 11 AppModel 会对声明 `<msix>` 的 PE 拒绝 `LocalSystem` SCM 启动并返回 `ERROR_ACCESS_DENIED (5)`，同时引发 COM 激活异常。系统 ShareTarget 与现代右键菜单统一由随发行包提供的 `AppxManifest.xml` 与 `miocube_share_shell.dll` 激活。

#### 三进程协作边界（推荐后台服务模式）

1. **Session 0 `LocalSystem` 后台节点服务（`--service`）**：
   - 独占本机节点身份、管理库、服务策略、QUIC 联网与机器级状态目录（默认 `%ProgramData%\MioCube`，支持 `--data-dir` 覆盖；包含 `desktop-stream-display-restore.json`、`audio_mute_restore.json` 与宿主机自动静音开关，开机即自动恢复异常残留）。安全存储约束见[本机信任边界与传输安全基线](../architecture/security.md)。
   - 经 Windows SCM（`SERVICE_AUTO_START`、崩溃自动重启、`SERVICE_ACCEPT_SESSIONCHANGE`）监听控制台会话切换与锁屏／登录事件；安装服务时配置 `SoftwareSASGeneration = 1`，负责授权后的 `SendSAS(FALSE)`（`Ctrl+Alt+Del`）。
   - 当活动控制台会话存在时（含尚未有用户登录的登录屏），复制自身 `SYSTEM` 主令牌并设置 `TokenSessionId` 后经 `CreateProcessAsUserW` 拉起对应会话的桌面代理；随 `WTS_CONSOLE_CONNECT` 自动迁移。
   - 仅在 `LocalSystem` 服务模式下加载随包官方签名 `wintun.dll` 0.14.1（从程序目录校验固定 SHA-256 后经进程级 `OnceLock` 持有模块，不调用 `FreeLibrary`，见[虚拟组网规范](../services/virtual-network.md)）。
2. **活动控制台 Session N `SYSTEM` 桌面代理（`--desktop-agent`）**：
   - 使用 `PerMonitorV2` DPI 感知，仅经 `\\.\pipe\MioCube.Agent.<service>`（`PIPE_REJECT_REMOTE_CLIENTS` + `D:P(A;;GA;;;SY)`）与后台服务通信。
   - 专责需要交互式桌面与 `SYSTEM` 权限的能力：跨 `Default`／`Winlogon`／UAC 桌面动态执行 `OpenInputDesktop` + `SetThreadDesktop` 的无窗口无 Hook DXGI 采集与硬件编码、穿透管理员窗口／UAC／锁屏的 `SendInput` 与低级键鼠 Hook、宿主机显示模式切换与还原、息屏唤醒（`PowerRequestDisplayRequired` + `SetThreadExecutionState` + 安全桌面相对输入，不含 S3/S4 WoL），以及宿主机系统音频回环与自动静音（直接调用 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` + `IAudioEndpointVolume::SetMute(TRUE)` 持续输出非静音 PCM；排除播放端防嵌套回声时由服务传入当前 User Companion PID）。音视频代际分离见[桌面串流规范](../services/stream.md)。
3. **登录用户 Session N 普通伴随进程（默认 UI / `--tray`，Medium IL）**：
   - 随用户登录静默自启入托盘，经 `\\.\pipe\MioCube.User.<service>`（`PIPE_REJECT_REMOTE_CLIENTS` + 非继承 DACL `D:P(A;;GA;;;SY)(A;;0x0012019b;;;IU)`，严格剔除 `FILE_CREATE_PIPE_INSTANCE = 0x4` 防同名管道抢注劫持；服务端以 `GetNamedPipeClientSessionId` 核验活动控制台会话并在切会话或注销时撤销旧连接及租约）接入后台服务，绝不创建第二个 QUIC 节点。
   - 承载 NSH 工作台、托盘、D3D11 串流观看窗口与 WASAPI 播放、用户偏好（`%LOCALAPPDATA%\org.miocube.onboarding`）、Explorer `--share` 管道（`\\.\pipe\MioCube.Share.<SID>[.<profile>]`），以及全部用户上下文 OLE/COM 协作能力：剪贴板（`OleSetClipboard`／`IStream` 延迟渲染）、跨屏文件拖放（`RegisterDragDrop`／`DoDragDrop`／`IShellWindows`）与用户文件落盘（不由 `SYSTEM` 代写用户磁盘）。
   - **关窗入托盘与挂起语义**：关窗入托盘保留全部桌面能力。开机未登录或锁屏时，已授权的无人值守串流与 Winlogon 解锁不依赖伴随进程。托盘和设置页的「退出应用（仅保持底层连接）」需本机 `Operator` 或 `Admin` 权限（免 UAC；未获授权时入口置灰），退出前经 Conn #1 请求 `SuspendDesktopAppsForTrayExit` 并等待成功回执：服务立即终止活动串流、释放按键、还原显示模式与静音，停用跨屏键鼠，剪贴板/拖放/定向收文件/通知同步随之停用，而底层 L1 TUN、L3 路由、`serve`/`forward`、`ssh`、`miocube` CLI 与 P2P 联网继续运行。挂起意图仅存服务内存，不改总开关或 ACL；刷新、锁屏、注销或切桌面不解除挂起；重新打开 MioCube（附着新 Conn #1）或重启服务／机器后按原配置恢复。断开或重连节点使用免 UAC 的「暂停节点」/「恢复节点」，启停后台服务则须管理员权限。界面明确区分「系统服务模式」与「单进程模式」。
4. **单进程调试回退（未安装服务或 `--standalone`）**：
   - 在登录用户会话内单进程托管节点，关窗入托盘、明确退出停止节点，供免提权调试与自动化测试使用（不具备锁屏／UAC 穿透、Wintun 服务模式与开机登录前在线能力）。

#### Windows 四条用户连接与控制面时限

用户侧四类连接共用 `\\.\pipe\MioCube.User.<service>`，按验证后的 `PipeRole` 隔离（完整线契约与独立 `PipeRole::Cli` 见 [LocalAPI 与 CLI 规范](local-api-and-cli.md)）：

| 连接 | `PipeRole` | 职责边界 |
| --- | --- | --- |
| #1 | `UserCompanion` | `HostControl` 请求与事件；逐请求复核 `ReadOnly`／`Operator`／`Admin`。 |
| #2 | `UserViewer` | 零队头阻塞的[观看、媒体与串流输入](../services/stream.md)；持 `StreamInputSuspension` 而非重复伴随租约。 |
| #3 | `UserCollab` | [剪贴板与双向文件拖放](../services/clipboard.md)及通知同步私有通道；须绑定活跃 Conn #1，秘密条目不参与同步。 |
| #4 | `UserFileData` | [用户文件数据面与临时缓冲](../services/files.md#用户文件数据面与临时缓冲)，用户路径 I/O 留在用户侧，断开保留半文件，无伴随进程明确拒收。 |

另设一次性提权辅助角色 `UserElevatedControl`（经 UAC 短时派生执行管理员操作，不抢占 `UserCompanion` 租约）。Conn #1 的紧急与普通请求分别排队、共用写入器：**紧急归还键鼠总时限 2 秒，普通请求总时限 30 秒**（含等队位、写入与等回复）。观看窗口申请暂停键鼠时先在普通队列预留释放槽位（计入 30 秒），取消或关窗按原队列顺序解除暂停。非阻塞提交成功只代表入队；确认强制归还键鼠或暂停输入只接受本次请求的 `Ok`（`CodedError` 与 `Error` 均算失败）。NSH 在紧急入队失败时异步等确认、向用户报告回退失败并从服务快照刷新状态。超时或取消仅结束本地等待，不撤销已发动作；迟到回复按原请求 ID 丢弃。

#### Windows 安装、修复与卸载（`InstallPlan` 双作用域与回滚）

每次安装／修复／卸载先读取当前作用域现场，由 `InstallPlan` 计算最小差异；两个作用域独立执行、独立报告：

- **Machine 作用域**（管理员提权执行 `--install-service` / `--repair-service` / `--uninstall-service`，默认目录 `Program Files` + 服务）：
  - 安装与修复先验证并固定数据目录，再按需创建或更新服务、补齐 `AU` 服务状态查询权限（`ensure_service_query_status_dacl` 仅授 `SERVICE_QUERY_STATUS`）与两项故障恢复策略、配置 `SoftwareSASGeneration = 1`。
  - 默认生产服务同时管理 `HKLM\...\Run\MioCube` 实现登录自启；自定义服务名不改动此自启项。
  - 卸载等待服务完全停止后删除服务并清理自启项，**保留节点数据与共享策略**。
- **User 作用域**（普通用户在交互会话执行 `--install-user` / `--repair-user` / `--uninstall-user`，默认目录 `LocalAppData` + `HKCU`）：
  - 仅管理 `HKCU` 下的 Explorer 经典右键菜单与 COM 注册（注册前校验同目录存在 `miocube_share_shell.dll`），不触碰机器级服务。两个作用域均不调用开发者注册脚本。
- **退出码与失败补偿回滚**：
  - `Completed` 返回 **`0`**；`Partial` 返回 **`1`**，并结构化列出已完成步骤（`applied`）、已确认撤销步骤（`compensated`）、恢复点（`resume_at`）与原因（`cause`）。
  - 若本次调用**新建**了服务，后续失败时仅用本次创建的句柄删除该新建服务，并在 SAS 策略仍是本次写入值时恢复原值；**已有服务一律就地修复，绝不因后续步骤失败而删除**。
  - 失败后使用原服务名、数据目录与同一可执行文件重跑修复命令（卸载失败重跑卸载）；`resume_at` 仅用于诊断，重入时始终重新读取现场，不跳过目录安全验证。

### Android：原生宿主桥接与 Android 16 前台服务拆分

Android 宿主全部使用 Kotlin 实现系统桥接（`platform/nsh-onboarding/android/`），NSH 工作台在进程内接入节点，不引入 WebView、Electron 或桌面式跨进程 IPC：

- **核心组件与 JNI 边界**：
  - `MioCubeAppActivity`：承载 NSH 工作台，启用 `android:enableOnBackInvokedCallback="true"` 系统预测性返回（先关最上层弹层，再按内部 `Route` 返回父页，根页交回系统；系统栏、刘海与输入法不得遮挡当前输入与提交操作）。窄屏（约 411 dp）采用紧凑移动导航（见 [UI v4](ui-v4.md)），交互触控命中高度不低于 48 dp，IPv6 地址与诊断信息支持完整换行/展开。
  - `NativeAndroidBridge`：唯一 Kotlin ↔ Rust 私有 JNI 桥接边界（JNI 严格留在宿主包内，不渗入核心节点库）。
  - `HostService`：独占唯一 `NativeClient` 租约；关闭、切换或重建 Activity 不停止节点，也不创建第二个节点。
  - `StreamViewerActivity`：使用硬件 `MediaCodec` 解码直出 `SurfaceView`，避免逐帧拷贝回工作台；关闭观看页不停止节点。
  - `StreamHostService`（媒体投影被控端）、`MioCubeVpnService`（虚拟组网 VPN）、`MioCubeNotificationListener`（通知监听）与 `BootReceiver`（开机自启接收器）。
- **Android 16（API 36）前台服务类型拆分（彻底规避 `dataSync` 6 小时配额崩溃）**：
  - 常规后台节点保活：`HostService` 声明 `foregroundServiceType="connectedDevice"`（配 `CHANGE_NETWORK_STATE` 与 `FOREGROUND_SERVICE_CONNECTED_DEVICE`）；
  - 被控端屏幕采集串流：`StreamHostService` 声明 `foregroundServiceType="mediaProjection"`（配 `FOREGROUND_SERVICE_MEDIA_PROJECTION`）；
  - 虚拟私网数据面：`MioCubeVpnService` 声明 `foregroundServiceType="specialUse"`（配 `FOREGROUND_SERVICE_SPECIAL_USE`、`PROPERTY_SPECIAL_USE_FGS_SUBTYPE = miocube_virtual_network_vpn`、`android.permission.BIND_VPN_SERVICE` 与 `android.net.VpnService.SUPPORTS_ALWAYS_ON=false`，禁止系统脱离 MioCube 宿主上下文单独拉起 VPN）。
- **后台租约状态机、通知权限与保活恢复**：
  - 后台租约独立报告 `Starting`、`Running`、`Stopping`、`Stopped` 或 `Failed`；**前台服务已启动不等于节点已运行**。
  - 设置页提供应用内启动与停止，即使用户拒绝 `POST_NOTIFICATIONS` 通知权限也可正常操作。
  - 首次安装尚无身份时保持 `Stopped`，绝不维持空壳 sticky 前台服务；入网或恢复完成后显式启动节点。开机自启由 `auto_start_on_boot` 控制（默认开启），`BootReceiver` 仅在开启自启且 `HostService.hasIdentity` 为真时拉起 `HostService`。
- **网络变更异步刷新**：`ConnectivityManager` 向 Android `netwatch` 发布网络与链路快照或使其失效（区分有效空网络与快照不可用），由活跃节点刷新虚拟组网重叠判定并**异步**触发 iroh `Endpoint::network_change()` 与 TCP 载体刷新（不持虚拟组网锁，不在 Kotlin 主线程等待）。Android VPN、剪贴板、文件与观看端业务完成条件分见[虚拟组网](../services/virtual-network.md#android-miocubevpnservice双栈旁路与三代状态机)、[剪贴板](../services/clipboard.md#android-剪贴板)、[文件](../services/files.md#android-文件工作台与公开发布)与[桌面串流](../services/stream.md#android-观看端与采集宿主边界)。

### Linux 桌面与无界面宿主

- **Linux 桌面**：`MioCube-Onboarding` 通过 NSH GTK4 后端打开工作台。关窗最小化，重开接回原节点与任务；明确退出时，伴随模式仅断开界面，独立模式停止本进程持有的节点。登录自启默认静默联网、不弹主窗口，可在设置关闭。
  - **先连本机守护进程**：默认依次探测 `$XDG_RUNTIME_DIR/miocube/localapi.sock`、`/run/miocube/localapi.sock`、`~/.local/share/miocube/localapi.sock`（`--data-dir` 优先探测其内 socket，`--socket-path` 仅连指定端点）。经 UDS 校验目录、socket 属主与内核对端凭证后，按返回的 UID 权限展示状态与操作（只读用户亦可退出界面）。断连清空原快照，只重连原端点，不重放操作、不另建身份。
  - **仅在无守护进程时独立运行**：未发现服务、残留端点或其他持有者时，锁定用户配置目录并独占其中 `node` 目录。`--standalone` 与 `--socket-path` 互斥，不抢占现有服务；检查失败、权限不足、服务未启动或旧式平铺身份均不得作为新建节点依据。
  - **桌面能力边界**：
    - [跨屏键鼠](../services/input.md)：原生 X11 使用 XInput2、XTEST 与可用 RandR 几何，在已授权共享物理边沿接力；中心复位产生相对位移，`左 Ctrl + 左 Alt + Esc` 强制归还；断连、撤权、关闭与布局变化立即解除抓取并释放键鼠；Linux 暂不提供跨屏文件拖放。
    - [桌面串流](../services/stream.md)：X11 根桌面由 FFmpeg `x11grab` 采集，依次尝试 VAAPI、NVENC、软件 libx264，收到带 SPS/PPS 的 H.264 IDR 方确认编码可用；输入仅协商实际可注入的鼠标与物理键盘（不声明触控、文本提交或 SAS）；观看端解码探测不代表窗口已能播放；单独标识 X11 来源。
    - Wayland：分别探测 InputCapture、RemoteDesktop、ScreenCast 与 PipeWire，发现接口不等于获权，未获会话前禁用接力与采集，不把 XWayland 当成完整桌面。无显示服务时 daemon 与 CLI 照常可用，[剪贴板](../services/clipboard.md)报告 `linux_no_display` 并拒绝启用（`clipboard_format_unsupported`）。
    - 伴随模式下 UDS 连接只授予节点控制权；键鼠与视频需独立桌面会话通道，不得因连上 daemon 而宣称桌面服务可用。
- **Linux 无界面宿主**：`miocube daemon` 前台持有节点与 LocalAPI，由 [systemd 单元](../../../packaging/systemd/miocube.service)以 `miocube:miocube` 托管（使用 `/var/lib/miocube` 与 `/run/miocube/localapi.sock`，仅赋 `CAP_NET_ADMIN`，不依赖桌面登录或 Keyring）。
- **Linux 交付包**：`rtk proxy python3 scripts/build_nsh_linux.py --release --with-gui --format all` 产出含 GTK4 客户端、桌面入口、图标与 `miocube` 的 `.tar.gz` 与 `.deb`（需 pkg-config 与 GTK >= 4.14 开发包；无图形依赖时用默认 `--headless` 产出单二进制 `miocube`）。

### macOS（规划边界）与浏览器／PWA 宿主

- **macOS**：UI 层已通过 `PlatformSkin::AppleDesktop` 皮肤与单源品牌图标管线对齐 HIG 规范；原生系统守护、屏幕录制与辅助功能输入桥接尚未纳入当前交付基线，按后续平台专项验收。
- **普通浏览器／PWA**：使用 [NSH Web 后端](https://nsh.dev/docs/web/)与独立 Rust/WASM 节点，按浏览器能力适配 IndexedDB/OPFS、文件与剪贴板。关闭页面即断连（不撤销成员资格，不承诺页面关闭后后台联网），重开复用尚存持久身份与授权。站点可自托管，不因分发页面获得成员或中转资格；清除存储且无备份时不得假装持有旧身份。存储、页面代码信任与挂起风险在相关操作处就地提醒，不增设浏览器专属角色或审批条件（见[访问控制](../identity/access.md)与[共同成员协议](../network/session.md#浏览器与原生端的共同成员协议)）。

## 通知同步的私有用户通道

[通知同步](../services/notifications.md)严格划分三类入口：普通状态与 UI 轮询仅读 `NotificationHostStatus`（开关、采集／接收／弹窗能力及总数）；总开关与逐设备规则走单一 ACL 控制面；App 选择、预览、动作、卡片与结果仅走已认证当前用户的 `NotificationHostEvent`／`NotificationHostCommand` 私有通道，**绝不向 CLI、普通观察者或管理快照暴露通知正文流**。界面清晰区分「共享本机通知」与「接收此设备的通知」，能力不足、等待许可、已拒绝、已脱离与暂停均不得冒充运行中。

- **Windows**：后台服务模式复用 Conn #3，单独协商通知能力并核对会话、进程、连接与代次；仅用户伴随进程操作本机系统通知，Session 0 与桌面代理不越权代办。关窗入托盘保留订阅；`SuspendDesktopAppsForTrayExit` 成功前须停止派发、失效令牌、撤下卡片并中止订阅。
- **Android**：监听与发通知分别授权，按当前节点与登录会话管理 OS 键、清除与唯一合规 `RemoteInput`；先过滤净化再过私有桥，镜像带专属标记；失权立即清空，节点停止后回调不得积存通知。
- **Linux**：独立模式用进程内桥；daemon 模式仅向通过 UID、图形会话与可撤销租约核验的私有 UDS 订阅推送；无桌面、用户不明或无私有桥时报告不可用。
- **浏览器／PWA**：WASM 节点只主动接收，拒绝入站采集请求；仅页面内存持有副本，失去可信上下文、隐藏或 `pagehide` 时清空，重开不回放、不经持久化存储或后台推送补送。

所有宿主须在绘制、执行动作及打开串流前复核代次与权限；当系统提示不能保证不留历史时，仅投递通用提示或仅应用内展示，不承诺已从外部系统物理抹除历史展示内容。

## 命令、节点代次与状态观察

- **独占写与保序**：建网、入网、暂停、恢复与切换宿主由节点所有者独占执行。远端访问规则按提供者和服务保序，同一对象的下一次写入须待前一次完成并重读当前规则版本；其他对象可并行，快照观察不占写入槽位。
- **退出与代次隔离**：退出优先停止接单、放弃排队动作与未完成 UI 通知，不等远端写入响应（服务模式仍须确认有权挂起桌面应用，被拒后可重试）。换网、节点重启或控制连接切换后，旧代结果不得写回当前视图；放弃本地等待不代表撤销已发往远端的写入，以重新读取状态为准。
- **WASM 观察模型**：NSH Web 适配器共用同一命令归约器并在页面执行器持有单一节点租约；技术入口通过 `state_snapshot()` 取初始游标、再用 `observe_state(cursor)` 监听后续成员投影，观察不借用节点等待或重申租约，关闭后旧订阅不得污染重开页面。
- **显示名与修订一致性**：显示名默认取系统设备名，可离线修改、允许重名；申请与成员列表同时提供名称与完整节点 ID（授权始终绑定完整身份）。待审批申请、成员角色与本机阶段取自同一修订，仅就绪网络管理员展示待审批列表（本机操作权限另行校验）。普通入网时「已移除」优先于恢复卡保存提示，仅已入网且持有创世凭证的节点提示保存恢复卡。读取快照与待审批列表不推进配对、补写管理记录或挂载桌面服务；启动／恢复先取一致快照再订阅增量，不得漏掉读取与订阅之间已生效的状态变更。

## 已有验证与交付边界

- Windows [NSH 宿主实测](../../evidence/mio207-nsh-host-ownership-2026-11-29/README.md)已验证关窗保持节点所有权、同实例重开与托盘退出；[Windows 协作实测](../../evidence/mio207-windows-status-2026-11-30.md)记录文件、剪贴板与键鼠资格；Windows 双机冷安装验证覆盖桌面代理、Conn #3/#4 与 CLI LocalAPI（Wave 4 虚拟组网与登录自启按各自验收口径独立核验）。
- [浏览器节点入口](../../../platform/browser/README.md)证据仅适用于其实际入口；Linux 桌面 NSH 与浏览器 NSH Web 的正式交付独立验收。
- Android 验收以实机控制面、端到端数据面与系统集成结果为准（前台服务启动、VPN 接口存在或通知发出均不能单独算通过），须实测拒绝通知后的应用内启停、Activity 重建、锁屏与开机恢复、窄屏/大字体与预测性返回。
