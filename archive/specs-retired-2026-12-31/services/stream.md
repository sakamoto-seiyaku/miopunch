# 桌面串流与窗口远控

本阶段由 Windows 提供桌面串流宿主机（Linux X11 根桌面采集边界见[宿主规范](../client/hosts.md)），支持多显示器 SDR、系统音频回环（含无驱宿主机自动静音）及窗口内绝对坐标键鼠远控（含硬件光标同步与可选 Immersive 系统键透传）；[Android](#android-观看端与采集宿主边界)当前支持硬件解码观看端。无显示器动态虚拟屏（IddCx）驱动、麦克风回传、触控及 3D 游戏相对锁鼠不在本阶段范围。

桌面串流宿主机权限严格遵循[服务访问、单一 ACL 与限时来宾](../identity/access.md)的持久化减法模型：宿主机总开关默认关闭；开启总开关时由 `ensure_members_default_allow` 默认写入 `members: true`（对同网正式成员自动放行，本机主人可按设备通过 `denied` 做减法屏蔽；若已切换为显式白名单则保留原白名单；来宾与 `relay-only` 专用中继节点绝不纳入默认放行）。总开关开启且成员获有效规则允许时，宿主重启后自动恢复监听与生效；关闭总开关立即停止接受新连接并断开活跃会话，同时保留已保存的每设备规则以便再次启用。被控端单会话互斥、拒绝并发抢占，观看端同一时刻只打开一个桌面串流窗口。

## 四通道实时传输、硬件编解码与低延迟恢复

Windows 串流支持 H.264、HEVC、AV1 三种硬件编码（AMD AMF、NVIDIA NVENC、Intel QSV）与硬件解码（D3D11VA），不允许将静默软件回退当作硬件路径通过；系统音频采用 48 kHz 立体声 Opus（20 ms 帧、`application="lowdelay"`、`vbr="constrained"`、默认 128 kbps），直接复用随包分发的 FFmpeg `avcodec-62.dll` 与 `swresample-6.dll`（零新增第三方 DLL 或 crate）。媒体与控制复用[共享成员会话](../network/session.md)的 `open_bi_with_priority` 与 `DATAGRAM`，不接入[可靠业务通道](../network/channel.md)的断线补发，按 [ADR 0025](../../adr/0025-desktop-stream-session-and-input-arbitration.md) 与 [ADR 0027](../../adr/0027-parsec-aligned-desktop-stream-pipeline.md) 拆分为四条职责清晰且严格高于普通批量业务（`priority = 0`）的通路（`PROTOCOL_VERSION = 2`）：

- **高优先级双向控制流（`MemberService::DesktopStream`，`priority = 3`）**：承载会话握手、宿主机显示器清单、音频能力与降级状态上报、会内热调参数（编码、宿主机显示模式、编码分辨率上限、目标帧率、恒定帧率、码率上限、目标显示器、观看端声音开关）、按需关键帧请求（PLI）、硬件光标形状与可见性同步、会话租约心跳，以及按键／鼠标按键／滚轮／焦点释放等可靠控制事件。宿主机采集线程将 `Cursor` 与 `Displays` 更新投递至独立有界控制队列，不与视频帧队列争抢槽位。
- **鼠标指针移动数据报（`DATAGRAM`，版本化前缀 `b"DS"`）**：与跨屏键鼠共用单一 `read_datagram` 循环解复用，发送高频绝对坐标／触控快照并由最近可靠输入序号围栏保护，避免被视频大帧或重传阻塞；路径不支持数据报时自动回退控制流。
- **可瞬切系统音频媒体流（`MemberService::DesktopStreamAudio = 16`，`priority = 2`）**：按 `audio_epoch` 打开、携带 16 字节头 + 帧封装 Opus 包／静音心跳，严格高于视频发送优先级且与视频 `MediaReset` 解耦（视频参数切换或重置不断音）。因随包 FFmpeg `libopusdec` 硬编码 `decode_fec = 0` 且不导出 `opus_*` 原生 PLC 符号，音频不走无重传 `DATAGRAM`，而是利用独立可重置 QUIC 流在 1 RTT 内恢复偶发丢包；发端积压超过 `150 ms` 预算时主动重置音频 epoch 跳旧保新。连续静音时下发静音标记节省带宽且避免误判欠载。
- **可瞬切视频媒体流（`MemberService::DesktopStreamMedia`，`priority = 1`）**：按 `media_epoch` 打开、正常连续推帧，利用 QUIC 单包重传无花屏恢复轻微丢包；一旦发送积压超过按 RTT 自适应的低延迟预算（`clamp(2 × RTT + 100 ms, 200 ms, 320 ms)`）或观看端回报缺帧，立即 `reset` 旧媒体流并在同一会话内秒开新媒体流从带初始化头的随机访问 IDR 关键帧恢复，消除单流队头阻塞且不关闭观看窗口、不重放旧输入。

同版协议的每条视频流以 **25 字节**媒体头起始，按网络字节序依次为 `session_id`（8 字节）、`media_epoch`（8 字节）、`codec`（1 字节，H.264 / HEVC / AV1）、宽和高（各 4 字节）。`HostReady` 与 `MediaReset` 声明该代的格式和尺寸，可另带 `encoder_name` 供诊断显示。编码器名称不写入媒体头，缺失、变化或晚到均不影响解码。观看端丢弃旧代，核对同代格式和尺寸，从含初始化信息的关键帧开始解码。硬件资格由各端的平台适配器在本地校验：宿主机硬件编码器能力探测统一采用 `1280×720@30` 基线（满足 `align = 64×16`，即宽 64 像素对齐、高 16 像素对齐，覆盖 NVENC、QSV 以及非 1080p 下要求 16 像素高度对齐的 AMD `av1_amf`）。

## 采集节拍、恒定帧率、低延迟 VBV 与三厂商动态码控

- **事件驱动高精度采集与 DWM 原生节拍**：使用 Windows 高精度等待定时器（`CreateWaitableTimerExW(HIGH_RESOLUTION)`，失败回退 `timeBeginPeriod(1)`）消除 15.625 ms 量化锁帧。采集与发送之间采用非阻塞最新帧策略，绝不在采集线程阻塞等待网络写出。未启用恒定帧率且目标帧率 `≥` 显示器原生刷新率时，采用 **DWM 原生节拍**，不在 `AcquireNextFrame` 前主动睡眠，避免相位滑移造成 `60→30` 或 `120→60` 折半；目标帧率低于刷新率时以高精度定时器节流，纯指针更新立即转发不引入额外睡眠。
- **GPU 最新帧快照与 `constant_fps` 恒定帧率**：采集端每帧成功采集时在 GPU 侧 `CopyResource` 保留最新 `ID3D11Texture2D` 快照（零 CPU 拷贝、不误调 `ReleaseFrame`，切屏或 `ACCESS_LOST` 自动失效重建）。静止桌面下既可凭该快照瞬时编码 IDR 恢复重置，也可在用户开启**恒定帧率（`constant_fps`，默认关闭）**时按目标节拍复用 GPU 快照维持稳定输出，并支持会内热切免重建编码器。当目标帧率为显示器刷新率的整数倍且刚收到真实 VBlank 时，对 VBlank 对齐槽位施加双边松弛窗（`CONSTANT_FPS_VBLANK_SLACK`）防止重复帧抢占真实 VBlank 造成双帧突发；当网络拥塞或编码过载触发降档时，`constant_fps` 同步按三档自适应降频（超过刷新率且码率低于超刷阈值时降回显示器刷新率；触及严重拥塞码率下限时压降至最高 `15 FPS`）。
- **低延迟紧缩 VBV 与长 GOP**：显式将三厂商硬件编码器的 `rc_buffer_size` 收紧至按当前配置码率上限绑定的 `125 ms` 窗口（`max(2 Mbits, ceiling_kbps × 125)`，下限 `256 kbits`、默认底线 `2 Mbits`、上限 `64 Mbits`，在常规交互下维持约 2 帧级别突发控制，取代 FFmpeg 默认 2 秒缓冲），并采用长 GOP（`≥ 1,800` 帧）取消每秒强制 IDR，改由首帧、参数／显示器变更与 PLI 按需触发 IDR。
- **三厂商动态改码与防抖冷却**：
  - **NVIDIA NVENC / Intel QSV**：支持 FFmpeg 原地热改码率与 VBV，迟滞阈值 `≥ 10%`、最小间隔冷却 `1,000 ms`（防止 NVENC 内部 `forceIDR=1` 重配在拥塞期刷屏发 IDR 突发）。
  - **AMD AMF**（以及任意厂商的分辨率／FPS／显示器变更）：走同 `ID3D11Device` 轻量重建编码器，常规改码迟滞 `≥ 12%`、冷却 `1,800 ms`，严重拥塞紧急降码（`≥ 30%` 跌幅）采用 `1,000 ms` 应急冷却；用户手动改设置跳过冷却即时生效。重建与切屏期间观看端保持最后一张画面不闪黑。
- **动态拥塞控制与阶梯降档**：拥塞信号（媒体积压重置、单周期丢包突发 `≥ 4` 包、连续 RTT 膨胀或重度 RTT 尖峰）优先触发快速降码（步进防抖 `500 ms`），降至按当前编码分辨率与帧率缩放的最低可持续门槛（约 `0.014 bpp`，全局最低 `2 Mbps`，且不超过有效上限的一半）后再逐档限帧（`Custom → 120 → 60 → 30 FPS`）；链路持续平稳后逐步回升（回升帧率须留出 `135%` 码率裕量防边界振荡）。传输路径 `PathId` 或直连／中继切换时立即重置 RTT 基线与丢包计数。

## 视频码率上限、自动画质预算与单设备上限（`PeerStreamCaps`）

观看端默认使用显式 **10 Mbps** 档。基础手动档位覆盖 `自动 / 3 / 5 / 10 / 20 / 30 / 50 Mbps` 与 `30 / 60 / 120 FPS`；手动档直接设定拥塞控制上限，跳过自动画质预算表，所选数值不是保证码率。

- **单设备观看上限（`PeerStreamCaps`）**：针对高刷／高码率局域网宿主机，观看端在设备面板「远程桌面」区按被控端 `NodeId` 独立持久化 `PeerStreamCaps`（见[产品界面规范（UI v4）](../client/ui-v4.md)）：
  - 自定义最高帧率 `custom_max_fps`：合法区间 `121–240 FPS`，预设档位 `默认 / 144 / 160 / 165 / 240`；
  - 自定义最高码率 `custom_max_bitrate_mbps`：合法区间 `51–200 Mbps`，预设档位 `默认 / 80M / 100M / 150M / 200M`。
  - 进入串流前通过 `ViewerPrefs::with_peer_caps` 将目标设备的 `PeerStreamCaps` 投影到当前会话与悬浮球菜单；未为某对端配置自定义上限时，悬浮球菜单保持紧凑不展示额外自定义槽位，且历史 `Custom(_)` 偏好自动安全钳位回 `120 FPS` / `50 Mbps`。

选择「自动」码率时，上限取决于感知画质预算，而非链路测速结果。按实际编码像素数（`P = 编码宽 × 编码高`）和编码格式查下表，直连与中继使用同一公式，中继不另设硬顶：

| 实际编码像素数 | H.264（60 FPS） | HEVC / AV1（60 FPS） |
| --- | ---: | ---: |
| `P < 1920×1080` | 12 Mbps | 10 Mbps |
| `1920×1080 ≤ P < 2560×1440` | 20 Mbps | 15 Mbps |
| `2560×1440 ≤ P < 3840×2160` | 26 Mbps | 20 Mbps |
| `P ≥ 3840×2160` | 38 Mbps | 30 Mbps |

将表中基准值换算为 kbps，按**配置的目标帧率**缩放（30 FPS 乘以 `3/4`，60 FPS 不变，120 FPS 乘以 `5/4`），并将结果限制在 `2,000–50,000 kbps`（启用自定义高码率档时手动上限最高可达 `200,000 kbps`）。

## Windows 服务媒体与安全桌面

MIOPUNCH-272 将生产实现收口于 `desktop_stream`；`rtc_*_fixture` 只在启用 `rtc-probe` 且编译测试或显式开启 `miocube-test-hooks` 时开放，严禁成为生产兜底。Session 0 的 `media_mux` 用 `SessionScope` 隔离串流会话，用独立的音频、视频 `EpochScope` 淘汰各自的旧代帧；任一路重置不重启另一路。捕获线程异常退出时通知活动会话报错，不保留表面在线的陈旧画面。[分轨回归用例](../../../src/windows_service/media_mux.rs)检查旧代帧拒绝及音频重置的独立队列。

活动控制台桌面代理使用 `PerMonitorV2` DPI 感知。安全注意序列（`Ctrl+Alt+Del`）只由 Windows Session 0 的 `LocalSystem` 服务在活动控制授权下调用 `SendSAS(FALSE)`（单会话单在途 + `500 ms` 冷却），且系统 `SoftwareSASGeneration` 必须允许服务（值 `1` 或 `3`）；返回只确认提交给系统，不证明安全桌面已切换。单进程模式不提供此能力。

## D3D11 零拷贝呈像、多显示器与五档 `HostDisplayMode`

观看端直接在纯顶层原生窗口 HWND（不设 `WS_EX_LAYERED`）上，通过共享 `ID3D11Device`（`AVD3D11VADeviceContext` 及其递归锁）、`ID3D11VideoProcessorBlt`（BT.709→Full RGB 转换、裁除 AV1 硬件对齐填充并等比填充黑边）与 `DXGI_SWAP_EFFECT_FLIP_DISCARD` 交换链完成硬件解码零拷贝呈像：配合 `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT` 将帧排队延迟压至 1 帧，VSync 关闭且系统支持时启用 `DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING`。CPU 像素回读仅保留给离线诊断探针。接收任务与硬件解码线程之间采用非阻塞优先级邮箱解耦：当来帧速率高于本地 VSync 刷新率时，解码线程对积压中间帧执行仅解码不呈像（保持参考链完整并更新 GPU `last_frame`），仅对最新帧调用 `Present`，同时保证 `EpochReset`、`Resize` 与 `Cursor` 永不被 VSync 阻塞。

宿主机通过 DXGI 枚举所有未旋转 SDR 物理及已安装虚拟显示器并在握手时下发清单（含名称、原生分辨率、刷新率、物理矩形原点与主屏标记）；检测到 0 个活动显示器时返回 `StreamIssue::NoDisplay` 清晰诊断提示。观看端支持在面板、悬浮菜单直选显示器或按 `Ctrl+Shift+D` 轮切显示器，切屏或宿主机发生显示器拔出／分辨率变更时无缝重建采集与编码，并将键鼠坐标自动映射至当前目标显示器的物理矩形。

清晰区分**宿主机显示模式（`HostDisplayMode`）**与**编码分辨率上限（`EncodeResolutionCap`）**，提供 5 种宿主机显示模式并通过 `UnifiedResolution` 联动回退：

| `HostDisplayMode` | 语义与回退 |
| --- | --- |
| `KeepHost`（保持主机，默认） | 不修改宿主机物理分辨率；按用户所选 `EncodeResolutionCap`（`Original` 最高 4K / `1440p` / `1080p` / `720p`）在编码端 GPU 等比缩放。 |
| `UseClient`（匹配本机） | 取客户端观看窗口所在显示器的物理像素分辨率，在宿主机该显示器受支持列表中选取不超过该尺寸且面积最接近的物理模式；无可用匹配则保持原模式并下发 `mode_notice` 提示。 |
| `P1440`（2K） | 请求将宿主机当前显示器切换至 `2560×1440`；若宿主机不支持该切屏模式，自动回退为 `EncodeResolutionCap::P1440` GPU 编码缩放并下发 `mode_notice`。 |
| `P1080`（1080p） | 请求切换至 `1920×1080`；不可切屏时自动回退为 `EncodeResolutionCap::P1080` 编码缩放并提示。 |
| `P720`（720p） | 请求切换至 `1280×720`；不可切屏时自动回退为 `EncodeResolutionCap::P720` 编码缩放并提示。 |

所有触发宿主机切屏的模式均先将原 `DEVMODEW` 持久化落盘，在会内切屏（先还原旧屏再切换新屏）、断开会话、退出或异常崩溃后的下次启动时自动还原。

## 系统音频、主机静音恢复（`AudioMuteRestoreStore`）与音画解耦降级

- **宿主机采集与无驱自动静音**：宿主机提供持久化的「被观看时自动静音本机扬声器」开关（默认开启）。Windows Build 20348+ 优先采用 WASAPI Process Loopback（`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` + `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE` 排除 MioCube 自身进程树）在不安装虚拟声卡驱动的前提下于主输出静音上游采集系统音频。仅当宿主机默认播放端点原本未静音时由 MioCube 执行静音，并通过持久化存储 **`AudioMuteRestoreStore`** 将静音前端点 ID 与状态落盘，保证在断开会话、关闭开关、退出或异常崩溃后的下次服务／应用启动时自动还原（宿主机原本已静音则不强行取消静音；会话中本地用户手动取消静音则尊重人工操作不再重静；宿主机切换默认输出设备时先还原旧端点再对新端点按同规则静音）。低于 Build 20348 自动回退传统端点 Loopback 并禁用无驱主机静音以避免采到静音，同时向双方给出明确提示。
- **观看端开关、音量与抖动／漂移控制**：观看端面板与悬浮菜单提供持久化的「声音：开／关」（默认开启）与播放音量档位（`25% / 50% / 75% / 100%`，默认 `100%`，带 ~5 ms 斜坡的软件 PCM 增益，不覆写系统音量合成器），均支持会内热切。观看端关闭声音仅停止传输音频载荷以省流量，不改变宿主机自动静音状态。播放侧采用事件驱动共享模式 WASAPI（`AUTOCONVERTPCM | SRC_DEFAULT_QUALITY`）与自适应抖动缓冲（目标 `40 ms`，抖动升高自适应至 `60–100 ms`，硬上限 `160 ms` 截断跳帧，欠载／跳帧均做 `5 ms` 软淡出／淡入防爆音），通过 `libswresample` 的 `swr_set_compensation`（`±0.1%–±0.3%`）平滑消除长会话双端晶振漂移，绝不反向拖慢 `0 ms` D3D11 视频呈像；双端处理 `AUDCLNT_E_DEVICE_INVALIDATED` 且观看端监听默认输出设备热插拔无缝切换。
- **音视频解耦降级**：宿主机无可用音频输出设备、WASAPI 初始化失败或音频通道异常，绝不阻断或断开视频画面与键鼠远控，而是在串流诊断条与菜单展示清晰降级提示。

## 悬浮球、穿透式 OSD、卡顿归因徽章、硬件光标与输入互斥

[NSH 客户端](../client/hosts.md)依托本机托管的唯一原生节点（Windows 后台服务模式下由用户伴随进程经 Conn #2 接入后台服务并由会话内 `SYSTEM` 桌面代理执行宿主机采集、输入与显示管理，见 [ADR 0028](../../adr/0028-windows-service-desktop-agent-and-user-companion.md)）管理宿主机总开关、自动静音、减法 ACL、观看端偏好与 `PeerStreamCaps`、会话启停与实时观测，并按需弹出顶层原生硬解窗口。在后台服务模式下支持开机登录屏、锁屏（Winlogon）、UAC 弹窗与管理员窗口的持续采集与远控，支持接入时唤醒息屏显示器（DPMS／Modern Standby 息屏，不含 S3/S4 深度休眠 WoL）并在会话期间维持屏幕常亮，提供「发送 Ctrl+Alt+Del」；异常退出后的 `DEVMODEW` 显示模式与 `AudioMuteRestoreStore` 静音恢复在后台服务开机启动时自动执行。

- **独立透明叠层窗口与自由拖拽悬浮球**：悬浮叠层采用独立的 owned 透明窗口（`WS_POPUP | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`），不给视频主窗口设置 `WS_EX_LAYERED`。默认显示逻辑直径 `34 px` 的圆形悬浮球，支持全画面自由拖拽并将归一化位置以万分比（`orb_x_bps` / `orb_y_bps`，`0..=10000`）持久化；点击悬浮球或按 `Ctrl+Alt+~` 展开／收起 `248 px` 宽统一菜单（可热调编码、显示模式、帧率、恒定帧率、码率、VSync、切显示器、声音与音量、OSD 开关、全屏、Immersive、隐藏悬浮球、发送 `Ctrl+Alt+Del` 或断开会话；菜单点击与本地快捷键不发往被控端）。隐藏悬浮球后，无边框全屏画面零遮挡进入纯 Independent Flip，随时可按 `Ctrl+Alt+~` 唤回。
- **穿透式性能 OSD 与 4–5 字防抖卡顿归因徽章**：菜单可开关点击穿透的单行性能 OSD（`osd_enabled`，默认关闭，高 `24 px`，按悬浮球位置自动避让角落）。无论 OSD 是否开启，观看端均持续运行低打扰的防抖卡顿归因状态机，按优先级展示唯一一个 4–5 字极简归因徽章（详细体检分级见[连接体检与诊断](../client/diagnostics.md)）：`正在重连`（持续 2 秒激活）>`对方编码满` > `本机解码慢` > `中转较慢`（可附紧凑 RTT）> `网络波动`（可附紧凑 RTT），后四项需连续 4 秒异常才激活、连续 2 秒恢复才消除，其中 `本机解码慢` 依据 3 秒滑窗真实丢帧判定而非包含 VSync 空闲等待的呈像耗时；徽章支持在当前会话内点 `×` 手动关闭不再打扰。
- **硬件光标与零回弹位置权**：普通窗口模式下本地指针可自由移入移出，不锁死系统光标；窗口聚焦且指针在画面内时发送绝对坐标与按键。宿主机通过 DXGI `LastMouseUpdateTime`、`PointerPosition.Visible` 与 `GetFramePointerShape` 仅在形状或可见性变化时经控制流发送哈希去重、载荷有界的 `cursor_update`（纯指针变化不触发冗余视频帧），观看端以本地 `HCURSOR` 零延迟呈现（不对远端形状强行软件缩放，绝不用远端坐标反向拉扯本地指针；远端隐藏或软件自绘光标时同步隐藏本地光标），移出窗口、失焦、按 `Ctrl+Alt+~` 或悬停在悬浮菜单上时立即恢复本地默认光标。
- **全屏、Immersive 系统键与输入互斥**：按 `F11` 或菜单切换无边框全屏并保留媒体流。可选 **Immersive 系统键透传**（默认关闭）在窗口聚焦时拦截并透传 `Win`、`Alt+Tab`、`Alt+Esc`；`Ctrl+Alt+~` 始终为本地逃生键，立即释放远端按下状态、退出 Immersive 并切换悬浮菜单。打开针对某对端的桌面串流窗口时，自动暂停对该同一对端的[屏边越界输入](input.md)，关闭串流窗口后自动恢复。窗口失焦、指针移出、按逃生键、切参数／切屏、流中断、关窗或被控端撤权时，被控端立即释放本次会话按下的全部键与鼠标按钮，并按需还原显示模式与静音状态，不关闭被控端正在运行的桌面应用。

## Android 观看端与采集宿主边界

Android 观看端运行于独立 `StreamViewerActivity`（不随工作台重建，节点由 `HostService` 独占，见[宿主规范](../client/hosts.md)与 [ADR 0032](../../adr/0032-android-client-vpn-and-platform-bridges.md)），使用硬件 `MediaCodec` 解码，H.264 优先、设备支持时回退至 HEVC，编码分辨率上限 `1080p`，仅协商视频、不接收音频，解码画面直接输出到 `SurfaceView`（零逐帧拷贝至工作台，不套用 Windows D3D11 与音频能力）。

单一专用解码线程独占 `MediaCodec` 的创建、配置、解码和释放。主线程在极短同步区内更新 Surface、推进单调递增的 `surfaceGeneration` 并唤醒解码线程；不持锁调用 codec 或 Binder，也不阻塞等待解码。发现输出代次失效即丢弃，旧 Surface 的呈现回调不得确认帧或恢复输入。退后台、锁屏或重建窗口而没有 Surface 时，停止解码并有界丢弃媒体帧，仍及时消费 `EVENT_CLOSED`／`EVENT_ERROR`。会话终止立即释放活跃槽位并结束旧观看 Activity；旧句柄的迟到关闭不得影响新会话。会话未终止时，Surface 恢复后请求关键帧并重建解码。面向 Android 16（API 36）宿主扩展，若后续启用 Android 屏幕采集被控端，其投影捕获须独立运行于 `mediaProjection` 前台服务类型下，与常规保活（`connectedDevice`）和虚拟私网（`specialUse`）严格分离。

实机验收须覆盖无 Surface 时对端结束能退出旧窗口并立即再次观看、仍活跃会话可在 Surface 恢复后重新出画，以及 Windows 端四通道优先级、5 档显示模式与崩溃恢复、无驱音频回环与 `AudioMuteRestoreStore`、`PeerStreamCaps` 投影与悬浮球／卡顿归因徽章。相关一手调研见[Parsec 对标桌面串流架构调研](../../research/2026-12-06-parsec-streaming-architecture.md)与[Windows 串流系统音频一手调研](../../research/2026-12-07-windows-stream-audio-research.md)。
