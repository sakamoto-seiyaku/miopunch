# 桌面串流采用三通道低延迟 QUIC、D3D11 零拷贝呈像与 Parsec 风格控制策略

2026-12-06。在 [ADR 0025](0025-desktop-stream-session-and-input-arbitration.md) 建立同进程原生窗口与跨屏输入互斥的基础上，本记录确定 MioCube Windows 桌面串流面向低延迟、高清晰度与多显示器场景的端到端架构取舍（不再保留旧版单字节／两字节串流握手兼容）。

## 1. 共享成员 QUIC 上的三通道传输布局

桌面串流复用[共享成员 QUIC 连接](0020-shared-member-business-connection.md)既有能力（`open_bi_with_priority` 与 `DATAGRAM`），将控制、指针移动与视频媒体解耦：

- **高优先级双向控制流（`priority = 2`）**：承载会话握手、宿主机显示器清单、会内热调参数（编码、宿主机显示模式、编码分辨率上限、目标帧率、码率上限、目标显示器）、按需关键帧请求（PLI）、硬件光标形状与可见性同步，以及按键／鼠标按键／滚轮／焦点释放等可靠控制事件。
- **鼠标指针移动 `DATAGRAM`（前缀 `b"DS"`）**：复用与跨屏键鼠相同的无排队数据报通路发送高频鼠标坐标，避免被视频大帧或重传阻塞；路径不支持数据报时自动回退控制流。
- **可瞬切视频媒体流（`priority = 0`）**：正常状态下在独立媒体流上连续传帧，利用 QUIC 单包重传在局域网 1 RTT 内无花屏恢复轻微丢包，不另造自研 UDP/FEC 协议；当发送积压超过低延迟预算或观看端回报缺帧时，立即 `reset` 旧媒体流并在同一会话内秒开新媒体流从新 IDR 关键帧恢复，消除单流队头阻塞且不关窗重连。

## 2. 观看端 D3D11 零拷贝 Flip-Model 呈像与独立悬浮叠层窗口

观看端不再将 D3D11VA 硬解出的 `ID3D11Texture2D(NV12)` 回读至 CPU 并经 `sws_scale` + GDI `StretchDIBits` 绘制，而是在同一 `ID3D11Device`（通过 `AVD3D11VADeviceContext` 及其递归锁）上用 `ID3D11VideoProcessorBlt` 直接完成 BT.709→Full RGB 转换、AV1 对齐裁剪与等比黑边缩放，输出到顶层观看窗口的 `DXGI_SWAP_EFFECT_FLIP_DISCARD` 交换链（配合 `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT` 将帧排队压至 1 帧；VSync 关闭时在支持的系统上启用 `DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING`）。CPU 像素回读仅保留给离线诊断探针。

为满足 Windows DWM 的 DirectFlip／Independent Flip 条件，视频主窗口保持纯顶层 HWND 且不设置 `WS_EX_LAYERED`；Parsec 风格左上角悬浮入口与 `Ctrl+Alt+~` 展开控制条使用独立的 owned 透明叠层窗口（`WS_POPUP | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`），隐藏悬浮按钮时全屏画面零遮挡进入纯 Independent Flip。

## 3. Parsec 对齐的采集步调、码控、硬件光标与 Immersive 系统键

- **事件驱动高精度采集与非阻塞发送**：采用 Windows 高精度等待定时器（`CreateWaitableTimerExW(HIGH_RESOLUTION)`，失败回退 `timeBeginPeriod(1)`）配合 DXGI `AcquireNextFrame` 剩余预算等待，消除 15.625 ms 量化锁帧；静止桌面零冗余编码。采集与发送之间采用非阻塞最新帧策略，绝不在采集线程阻塞等待网络写出。
- **紧缩 VBV、长 GOP 与按需关键帧**：显式将三厂商编码器的 `rc_buffer_size` 收紧至约 2 帧比特量（取代 FFmpeg 默认 2 秒突发缓冲），采用长 GOP 并取消每秒强制 IDR，改由首帧、参数／显示器切换与 PLI 按需触发 IDR。
- **动态拥塞码控与三厂商差异处理**：默认对齐 Parsec 提供 `10 Mbps` 码率上限（可选 `自动 / 3 / 5 / 10 / 20 / 30 / 50 Mbps`），拥塞时在 `[2 Mbps, 上限]` 内优先快速降码率、触底后再限帧，链路平稳后缓慢回升。NVENC 与 QSV 走 FFmpeg 原地热改码率，AMD AMF（以及分辨率／FPS／显示器变更）走同 `ID3D11Device` 轻量重建编码器并加迟滞与冷却期，观看端保持最后一帧不闪黑。
- **硬件光标同步与零回弹位置权**：主机采集时通过 DXGI `PointerPosition` 与 `GetFramePointerShape` 仅在光标形状或可见性变化时同步元数据，观看端以本地 `HCURSOR` 零延迟绘制（不对远端形状强行软件缩放，也绝不用远端回传坐标反向拉扯本地指针）；远端隐藏光标时同步隐藏本地光标，移出窗口、失焦或悬浮在控制条上时立即恢复本地默认光标。
- **可选 Immersive 系统键透传**：复用既有 Windows 低级键盘钩子能力，在控制条提供可切换的 Immersive 模式（默认关闭）；开启且窗口聚焦时将 `Win`、`Alt+Tab`、`Alt+Esc` 透传至被控端，`Ctrl+Alt+~` 始终保留为本地逃生键，立即释放远端按键并退出 Immersive／呼出控制条。

## 4. 宿主机授权持久化、多显示器与双分辨率边界

- **总开关 + 成员白名单持久化**：取代原先“宿主每次重启后须重新授权”的临时约定，将桌面串流宿主机授权纳入[服务访问、单一 ACL 与限时来宾](../specs/identity/access.md)统一持久化模型——持久化宿主机总开关（`允许远程串流本机`）与成员白名单；总开关开启且成员已授权时，重启 NSH 后自动恢复监听与生效；关闭总开关立即停止接受新连接并断开当前会话，同时保留成员白名单以便再次启用。
- **多显示器与独立双分辨率概念**：宿主机枚举所有未旋转 SDR 物理及已安装虚拟显示器，支持控制条直选与 `Ctrl+Shift+D` 轮切并同步更新鼠标物理矩形。将**宿主机显示模式（Host display mode）**与**编码分辨率上限（Encode resolution cap）**明确分离：默认“保持宿主机分辨率 + GPU 缩放编码上限”；可选“跟随客户端分辨率”，取客户端窗口所在显示器的物理像素分辨率，在宿主机该显示器受支持列表中选取不超过该尺寸且面积最接近的模式（无可用匹配则保持原模式并提示），将原 `DEVMODEW` 落盘持久化，在会内切屏（先还原旧屏再切换新屏）、断开会话、退出或异常崩溃后的下次启动时自动还原。
- **明确延后项**：无物理显示器／DP 断连场景下的 IddCx 虚拟显示器驱动创建与管理、音频回环及 3D 游戏相对锁鼠不在本阶段范围；检测到 0 个活动显示器时返回清晰诊断提示。

现行规范：[桌面串流与窗口远控](../specs/services/stream.md) · [服务访问、单一 ACL 与限时来宾](../specs/identity/access.md) · [NSH 客户端与平台宿主](../specs/client/hosts.md)。

调研与设计依据：[MIOPUNCH-277](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/7027265f-b6b6-4aa5-87b0-49140ba28c87) · [Parsec 对标桌面串流架构调研](../notes/2026-12-06-parsec-streaming-architecture.md) · [ADR 0025](0025-desktop-stream-session-and-input-arbitration.md)。
