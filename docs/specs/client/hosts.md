# NSH 客户端与平台宿主

Windows、Linux 桌面和 Android 使用 Longbridge Native Shell（NSH）原生后端和 Rust 节点；浏览器／PWA 使用 NSH Web 后端及自己的 Rust/WASM 节点。Rust 应用掌管身份、授权、连接、持久状态和任务。页面订阅节点而不创建第二个节点；文件及无界终端输出不放入界面响应式状态。

Longbridge NSH 是唯一工作台壳，不引入 WebView、Electron 或 Tauri。Windows UI v3 以[定稿原型](../../prototypes/ui-bench/scheme-2-v3.html)为布局、信息层级和操作路径基线；图形界面不以新建节点或绕过宿主权限来补平台差异。

从设备列表手动访问服务时，先选设备、建立或复用可用连接，再使用它的服务。用户不必先选载体或调整连接参数；界面不要求把所有服务都铺在首页。

界面区分平台是否支持、服务是否开启、实际权限和当前可达性。入网区分联系中、等待批准、正在完成加入和已经加入；管理操作区分本地持久提交和其他节点已生效。候选线索、节点认证、引导通过、数据路径就绪、记录补齐和连接结束不是一个“已连接”。明文诊断不输出秘密。设备详情分别呈现任命、降权和移除；来宾入口见[服务访问、单一 ACL 与限时来宾](../identity/access.md)。

## 节点归属和平台宿主

各平台按自身操作系统会话与安全边界托管唯一原生节点，不将 Windows 专属特权隔离模型强加给其他平台：

- **Windows（后台服务模式与单进程调试回退，详见 [ADR 0028](../../adr/0028-windows-service-desktop-agent-and-user-companion.md)）**：
  - **后台服务模式（推荐产品形态）**：由单二进制 `MioCube-Onboarding.exe` 分离为三个受控进程角色——Session 0 `LocalSystem` **后台节点服务**（开机自启、默认使用 `%ProgramData%\MioCube` 且支持 `--data-dir` 覆盖，独占节点身份、联网、授权与开机异常恢复）、当前活动控制台会话的 `SYSTEM` **桌面代理**（负责跨锁屏／UAC／管理员窗口的采集、编码与键鼠注入，随 `WTS_CONSOLE_CONNECT` 自动迁移）和登录用户的 Medium-IL **用户伴随进程**（登录后静默入托盘，承载 NSH 界面、串流观看窗口、用户观看偏好、剪贴板、跨屏拖放、用户文件读写与 Explorer `--share` 管道，绝不创建第二个节点）。关窗入托盘后串流、跨屏键鼠、剪贴板、文件拖放与定向收文件均按原配置工作。开机未登录或正常锁屏时，已授权的无人值守串流与 Winlogon 解锁不依赖伴随进程。
    - 托盘和设置页的「退出应用（仅保持底层连接）」需要本机 Operator 或 Admin 权限。未获授权时两处入口均不可点击，设置页提示联系本机管理员委派。退出会立即断开串流、释放跨屏键鼠并退出伴随进程；剪贴板、文件拖放、定向收文件和通知同步也随之停用。刷新、锁屏、注销或桌面切换不解除挂起。重新打开 MioCube 或重启后台服务／机器后，桌面宿主按原总开关与 ACL 恢复。
    - 退出应用不改变节点连接：L1 TUN、L3 子网路由、`serve`／`forward`、`ssh`、`miocube` CLI 和节点 P2P 继续运行。要断开或重连节点，使用免 UAC 的「暂停节点（断开连接）」或「恢复节点（重新连接）」；启动、停止后台服务则需管理员权限。界面清晰区分「系统服务模式」与「单进程模式」。
  - **单进程调试回退（未安装服务或 `--standalone`）**：仍可在登录用户会话内单进程托管节点，关窗入托盘、明确退出停止节点，供免提权调试与自动化测试使用（不具备锁屏／UAC 穿透与开机登录前在线能力）。

- **Linux 桌面**：`MioCube-Onboarding` 通过 NSH 的 GTK4 后端打开工作台。关窗最小化，重新打开接回原有节点和任务。明确退出时，伴随模式只断开界面，独立模式停止本进程持有的节点。登录自启的产品要求是默认静默联网、不弹主窗口，设置中可关闭自启。

- **Linux 无界面宿主**：`miocube daemon` 在前台持有节点和 LocalAPI，由 [systemd 单元](../../../packaging/systemd/miocube.service)以 `miocube:miocube` 托管。随包单元使用 `/var/lib/miocube` 与 `/run/miocube/localapi.sock`，启用组网所需的 `CAP_NET_ADMIN`，不依赖桌面登录或 Keyring。MIOPUNCH-273 退役了旧 `headless_host` JSON-lines 验证壳和 Legacy Android 宿主。

- **Android**：NSH 工作台通过进程内控制入口接入 `HostService` 独占的节点，不经桌面独立后台守护进程的 IPC。关闭、切换或重建 Activity 不停止节点，也不新建节点。
  - 后台租约单独报告 `Starting`、`Running`、`Stopping`、`Stopped` 或 `Failed`。启动请求后按租约结果显示运行、未运行或失败；停止期间保持 `Stopping`，完成后报告 `Stopped` 或带诊断的 `Failed`。前台服务已启动不等于节点已运行。
  - 设置页提供应用内启动和停止，即使用户拒绝通知权限也可操作。开机自启由 `auto_start_on_boot` 控制，默认开启。首次安装尚无身份时保持 `Stopped`，不维持空壳 sticky 前台服务；入网或恢复完成后显式启动节点。
  - 成员可在「网络 → 虚拟组网」授权系统 VPN。平台桥接见 [ADR 0032](../../adr/0032-android-client-vpn-and-platform-bridges.md)；[组网](../services/virtual-network.md)、[剪贴板](../services/clipboard.md#android-剪贴板)、[文件](../services/files.md#android-文件工作台与公开发布)和[观看](../services/stream.md#android-观看端)各自定义业务完成条件。

- **普通浏览器／PWA**：使用 [NSH Web 后端](https://nsh.dev/docs/web/)，接入自己的 Rust/WASM 节点，按浏览器能力适配存储、文件和剪贴板。关闭页面是断连，不结束成员资格，也不承诺页面停止后继续联网；重开使用尚存的持久身份和授权。角色与创世权限沿用 [服务访问、单一 ACL 与限时来宾](../identity/access.md)。

浏览器可从默认地址使用，也可自托管；未指定域名或托管商。站点不因分发页面而获得成员或中转资格。清除存储且无备份时，不能假装持有旧身份。存储、页面代码信任及可能被暂停的风险在相应操作处提醒，不增加浏览器专属的审批条件。

F58 与原生端共用[成员协议、可靠通道与主动待命](../network/session.md#浏览器与原生端的共同成员协议)。资源许可按同源节点配置、分别约束用途；页面在线时按同一成员资格和预算主动待命，不要求先发生业务。

## Linux 桌面：节点归属与桌面能力

**先连接本机守护进程。** 默认依次探测 `$XDG_RUNTIME_DIR/miocube/localapi.sock`、`/run/miocube/localapi.sock`、`~/.local/share/miocube/localapi.sock`。指定 `--data-dir` 时先检查该目录中的 `localapi.sock`；`--socket-path` 只连接指定端点。通过 UDS 校验目录、socket 属主和内核对端凭证后，界面按 LocalAPI 返回的 UID 权限显示状态和操作。只读用户也可退出界面。连接中断后清除原快照，只重连原端点，不重放操作、不另建身份。暂停节点是单独的授权操作。

**仅在没有守护进程时独立运行。** 未发现服务、残留端点或其他持有者时，桌面进程先锁定用户配置目录，再交由原生工作线程独占其中的 `node` 目录。`--standalone` 与 `--socket-path` 互斥，不抢占现有服务。检查失败、权限不足、已有服务未启动或旧式平铺身份均不能作为新建节点的依据。

- [F60 跨屏键鼠](../services/input.md)：原生 X11 使用 XInput2、XTEST 和可用的 RandR 几何；只在已授权的共享物理边沿接力。抓取后以中心复位产生相对位移，按左 Ctrl + 左 Alt + Esc 可强制返回。断连、撤权、关闭和布局变化均须解除抓取并释放已注入的键和按钮。Linux 不提供跨屏文件拖放。
- [桌面串流](../services/stream.md)：X11 根桌面由 FFmpeg `x11grab` 采集，依次尝试 VAAPI、NVENC 和软件 libx264。收到带 SPS、PPS 的 H.264 IDR 才能确认编码可用。输入只协商实际可注入的鼠标和物理键盘；不声明触控、文本提交或安全注意序列。观看端的解码探测不代表窗口已能播放。v3 需单独标识 X11 来源，不能以 DXGI 或 PipeWire 代替。
- Wayland 分别探测 InputCapture、RemoteDesktop、ScreenCast 和 PipeWire；发现接口不等于获得授权。未取得相应会话时禁用接力与采集，不把 XWayland 当成完整桌面。无显示服务时仍可使用 daemon 和 CLI；[剪贴板](../services/clipboard.md)报告 `linux_no_display`，启用请求返回 `clipboard_format_unsupported`。
- 伴随模式下，UDS 连接只授予相应的节点操作。键鼠与视频还需独立的桌面会话通道，不能因连接了 daemon 就声明这些服务可用。

### Linux 交付包

用 `rtk proxy python3 scripts/build_nsh_linux.py --release --with-gui --format all` 生成含 GTK4 客户端、桌面入口、图标和 `miocube` 的 `.tar.gz` 与 `.deb`。构建端需有 pkg-config 和 GTK ≥ 4.14 开发包；脚本通过 `linux-gui` 启用 NSH Linux 后端。无图形依赖时改用 `--headless`（默认），同一 `miocube` 可执行文件提供 daemon 和 CLI。只需一种格式时选择 `--format tar` 或 `--format deb`。压缩包附安装、卸载脚本和用户级服务单元；Debian 包安装到 `/usr`，按实际动态链接生成运行依赖。

## Android 紧凑导航与返回

约 411 dp 窄屏使用紧凑移动导航，不常驻桌面的 72 pt 左侧导航轨。交互控件的实际触控命中高度至少 48 dp；IPv6 地址全文、复制操作及诊断信息可换行或展开，在窄屏保持完整可读、可操作。

Android 16 使用系统预测性返回：先关闭最上层交互，再按应用内部 `Route` 返回父页；根页把返回交回系统，不禁用预测性返回。系统栏、刘海与输入法不得挡住当前输入和提交操作。

## 本地控制面与权限

[类型化 LocalAPI](../../adr/0031-unified-local-api-and-cross-platform-cli.md)以本机 Named Pipe 或 UDS 提供请求、响应与实时事件。同版交付：Windows 的 Console `miocube.exe` 与 `MioCube-Onboarding.exe` 配套，Linux 的单一 `miocube` 同时提供命令和 `daemon`。NSH 的 `HostControl` 在 Windows 服务和 `--standalone` 间统一请求、快照和订阅语义；宿主能力（如安全桌面与 TUN）仍分别报告。

- **`ReadOnly`**：只读查询和诊断，以入口的命令白名单为准；不是网络只读成员。
- **`Operator`**：可启停联网、修改本机日常配置、执行有权的邀请／审批和业务操作；远端规则操作还须目标网络授权。
- **`Admin`**：本机建网、入网、创世操作、备份／恢复及委派操作员要求管理员。持有本机管理员权限不代替创世逐项确认或网络签名。Windows 安装／卸载服务须系统提升。

Windows 服务在分发每笔 Conn #1 请求前重新检查权限，紧急请求也不例外。Operator 降为 ReadOnly 后，原连接上的强制归还键鼠请求会收到 `CodedError`（`permission_denied`），宿主不执行释放。恢复委派后可在同一连接上重新请求。

组网按动作和对象区分权限：读本机或远端提供端的 ACL 是只读查询。Operator 可发布或撤回自己的 offer、决定本机是否接受路由；本机接受不等于批准，撤回自己的 offer 也不等于撤销批准。批准、撤销批准、代写远端 ACL 和代撤他人 offer 都要求本机 Admin **且**具有相应网络管理授权。改池还须持有与网络锚匹配的 `anchor.root` 创世凭据。

Linux 从 UDS 的内核对端凭证取 UID：root 和 daemon 所属 UID 为 `Admin`，显式配置的 UID 为 `Operator`。同一监听端使用私有 `0600` socket，或使用私有数据目录之外、可遍历的专用目录中的 `0666` socket。只有后者允许其他本机 UID 连接；未获委派者只可查询状态、成员、Ping、网络体检和组网状态／ACL。跨 UID 委派也要求该独立目录。Windows 校验实际令牌；非管理员的 Operator 权限要求获准的交互身份和当前物理控制台会话，跨会话或远程交互不继承该权限。每次请求以当前委派记录为准；显式清除后不回退，仅在记录不存在时重读服务配置。读取失败不授 Operator，不影响独立通过令牌校验的 Admin。

`init`、`join <CREDENTIAL> --precode` 建立配置，`up`／`down` 控制在线状态而不退网，`set` 增量修改，`leave` 另行确认。业务与诊断参数由各所属规范维护。无人值守启动的静态信任见 [ADR 0030](../../adr/0030-local-trust-boundary-and-256bit-transport-security.md)：Linux 私有存储目录用 `0700`、敏感文件用 `0600`；Windows 服务状态默认在 `%ProgramData%\MioCube`，使用仅 SYSTEM／Administrators 的非继承 DACL 和用途绑定的 Machine DPAPI，拒绝不安全旧目录原地修补。

## Windows 服务与四条用户连接

桌面代理使用本机 `\\.\pipe\MioCube.Agent.<service>`，仅 `SYSTEM` 可连接。用户侧四类连接共用 `\\.\pipe\MioCube.User.<service>`，按验证后的 `PipeRole` 隔离：

| 连接 | 角色 | 能力 |
| --- | --- | --- |
| #1 | `UserCompanion` | `HostControl` 请求与事件；逐请求检查 `ReadOnly`／`Operator`／`Admin`。 |
| #2 | `UserViewer` | [观看、媒体与串流输入](../services/stream.md)。 |
| #3 | `UserCollab` | [剪贴板与双向文件拖放](../services/clipboard.md)；秘密条目不参与同步。通知同步使用独立能力和私有消息。 |
| #4 | `UserFileData` | [用户文件数据与下载目录](../services/files.md#用户文件数据面与临时缓冲)，不把用户路径 I/O 交给 Session 0。 |

Conn #1 的紧急和普通请求分别排队，共用写入器。从发起调用到收到回复，每次紧急归还键鼠的时限为 **2 秒**，每次普通请求为 **30 秒**。等待队列空位、写入和等待回复都计入同一时限。观看窗口申请暂停键鼠时，先在普通队列预留释放位置，预留也计入这 30 秒；取消申请或关闭窗口时，仍按原队列顺序解除该窗口的暂停。

非阻塞提交成功只表示已入队。确认强制归还键鼠或暂停输入时只接受本次请求的 `Ok`；`CodedError` 和 `Error` 均表示失败，其他回复不能作为确认。NSH 在紧急入队失败时异步等待确认，向用户报告回退失败，并从服务快照刷新键鼠状态。超时或取消只结束本地等待，不能撤销已发出的动作；迟到回复按原请求 ID 丢弃，不能完成后续请求。

`<service>` 使用规范化服务名。用户管道的非继承 DACL 只授 `SYSTEM` 和本机交互用户（`IU`）；独立 `PipeRole::Cli` 走 `\\.\pipe\MioCube.Cli.<service>`，DACL 授 `SYSTEM` 和已认证用户（`AU`），不要求交互登录。两类用户 ACE 都不给 `FILE_CREATE_PIPE_INSTANCE`；服务端再核对令牌、会话和操作权限。所有管道拒绝远程 pipe 客户端。`ensure_service_query_status_dacl` 只补授 `AU` 的 `SERVICE_QUERY_STATUS`，使非交互标准用户可核对服务进程并按 `ReadOnly` 查询。

## 通知同步的私有用户通道

[通知同步](../services/notifications.md)分为三个入口。普通状态和 UI 轮询只读 `NotificationHostStatus`（开关、采集／接收／弹窗能力及总数）；总开关与逐设备规则沿用 ACL 控制面；App 选择、预览、用户动作、卡片和结果只走已认证当前用户的 `NotificationHostEvent`／`NotificationHostCommand`。不向 CLI、普通观察者或管理快照提供内容流。界面区分「共享本机通知」和「接收此设备的通知」，能力不足、等待许可、已拒绝、已脱离和暂停不能冒充运行中。

- **Windows**：后台模式复用 Conn #3，单独协商通知能力并核对会话、进程、连接和代次。由用户伴随进程操作本机系统通知，Session 0 与桌面代理不代替用户。最小化或关窗入托盘保留订阅；Conn #1 的 `SuspendDesktopAppsForTrayExit` 成功前必须停止派发、失效令牌、撤下卡片并中止订阅，不影响底层网络。
- **Android**：监听与发通知分别授权。按当前节点和登录会话管理 OS 键、清除与唯一合规 RemoteInput；先过滤、净化再过私有桥，镜像有专属标记。失权立即清空，节点停止后回调不能积存通知。
- **Linux**：独立模式使用进程内桥；daemon 模式只向核验 UID、当前图形会话和可撤销租约的私有 UDS 订阅推送。无桌面、用户不明确或无私有桥时报告不可用。会话总线或 portal 能显示提示不代表能读取系统通知。
- **浏览器／PWA**：WASM 节点只主动接收，拒绝入站采集请求。页面内存持有副本，失去可信用户上下文、隐藏或 `pagehide` 时清空。重开不回放，不经持久化存储或后台推送补送。

所有宿主须在绘制、执行动作及打开串流前复核代次与权限。系统提示不能保证不留历史时，只投递通用提示或仅在应用内显示。不得把曾经展示过的内容已从外部系统物理抹除作为承诺。

## 已有验证与交付边界

Windows [NSH 宿主实测](../../evidence/mio207-nsh-host-ownership-2026-11-29/README.md)已覆盖关窗保持节点所有权、同实例重开和托盘退出；登录自启仍须由产品宿主验收。[Windows 协作实测](../../evidence/mio207-windows-status-2026-11-30.md)记录各文件、剪贴板和键鼠场景的资格。Windows 双机 V5 的提交记录（`56188326`）报告在两台 Windows 11 LTSC 冷安装验证桌面代理、Conn #3、Conn #4 和 CLI LocalAPI；该记录不覆盖 Wave 4 虚拟组网。[浏览器节点入口](../../../platform/browser/README.md)的证据只适用于其实际入口；早期 Tauri 验证宿主已退役移除（见 [ADR 0018](../../adr/0018-shared-vue-ui-with-tauri-shells.md)），Linux 桌面 NSH 和浏览器 NSH Web 的正式交付另验。

Android 验收以实机控制面、端到端数据面及系统集成结果为准。前台服务启动、VPN 接口存在或通知发出均不能单独算节点或业务通过。实机须操作拒绝通知后的应用内启停、界面重建、锁屏与开机恢复，以及窄屏、大字体和预测性返回；各服务按其实际数据路径和系统边界独立验证。

Pixel 6a 的 Wave 1 基线验证了既有身份冷启动、普通文本双向剪贴板、两次同名文件公开发布、短时 H.264 硬解与 Wi-Fi 恢复后的共享会话。该轮撤权后的状态显示和详情文件入口未达标；双向 VIP、4via6、敏感剪贴板冲突与 SAF 恢复卡仍需复测，不能由这些局部结果推定通过。

## 命令与节点代次

建网、入网、暂停、恢复和切换宿主由节点所有者独占执行。远端访问规则按提供者和服务保序；同一对象的下一次写入须等前一次完成，再读取当前规则版本。其他对象可并行，快照观察不占写入槽位。

退出优先停止接单，放弃排队动作和未完成的界面通知，不等远端写入响应。服务模式仍须确认本机有权挂起桌面应用；拒绝退出后可重新操作。换网、节点重启或控制连接更换后，旧代结果不能写回当前视图。放弃等待不代表已撤销发往远端的写入，应以重新读取的状态为准。

NSH Web 适配器使用同一命令归约器，在页面执行器上持有单一节点租约。浏览器技术入口通过 `state_snapshot()` 取得初始游标，再用 `observe_state(cursor)` 等待下一份成员投影。观察不借用节点等待，也不重新申请租约；关闭后旧订阅不能更新重开的页面。

## 名称与状态观察

显示名默认取宿主可提供的系统设备名，可离线修改，允许重名。申请及成员列表同时提供名称和完整节点 ID；可用短 ID 辅助人辨认，但授权绑定完整身份。申请中改名沿用原申请，批准端下次联系时更新；加入后通过成员同步更新名称。

待审批申请、成员角色与本机阶段取自同一修订。申请按完整申请人节点 ID 和原申请 ID 区分，名称来自已认证的设备名称缓存，不要求申请人已是成员。仅就绪的网络管理员节点展示待审批列表，本机操作权限另行校验。来宾按邀请状态展示，包括已结束和已到期；普通入网时，已移除优先于恢复卡保存提示，只有已完成入网且持有创世凭证的节点才提示保存恢复卡。

读取快照和待审批列表不会推进配对、补应用管理记录或挂载桌面服务。启动或恢复时先取一致快照，再观察后续变化。通知可以合并，但读取与订阅之间已验证、保存并应用的变化不能漏掉；具体申请结果可按原笔查询。
