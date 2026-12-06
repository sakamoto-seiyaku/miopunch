# Parsec 对标桌面串流架构与低延迟落地方案调研

- 调研日期：2026-12-06
- 目的：为 MioCube Windows 桌面串流从“可用原型”升级到“对标 Parsec 低延迟、高画质、多屏体验”提供一手资料底座，作为后续 `/grill-with-docs` → `/to-spec` → `/to-tickets` 的事实依据。
- 原则：所有结论回溯至一手来源（Parsec 官方支持文档、Parsec 2023 官方 SDK 归档页、`parsec-cloud/libmatoya` 公开架构、Microsoft Learn D3D11/DXGI 官方规范、FFmpeg 8.1 源码与本仓库锁定头文件、以及 MioCube 现网源码）。不复制任何专有闭源代码。

---

## 1. MioCube 现状代码审计与五大硬伤

基于当前 `master`（`f213f1eb`）源码逐文件核对，发送端采集与编码已经是 GPU 零拷贝（`DXGI Desktop Duplication` → `ID3D11VideoProcessorBlt` → `d3d11/nv12` / `qsv/nv12` → `NVENC / AMF / QSV`），但整条链路存在五个决定性的延迟与体验瓶颈：

| # | 瓶颈点 | 当前源码位置 | 现状行为 | 实测后果 |
|---|---|---|---|---|
| 1 | **接收端 GPU→CPU→GDI 回读呈像（最大瓶颈）** | `platform/windows-media/native/ffmpeg_bridge.c:1092-1128`<br>`src/desktop_stream_experiment/windows_view.rs:786-803` | D3D11VA 硬解得到 `ID3D11Texture2D(NV12)` 后，调用 `av_hwframe_transfer_data` 拷回 CPU、`sws_scale(SWS_BILINEAR)` 软转 BGRA（4K 单帧 33 MB）、`av_malloc` + Rust `.to_vec()`，最后在 `WM_PAINT` 调 GDI `StretchDIBits(HALFTONE)` + `GdiFlush()` | 4K 单帧解码+呈像耗时 **35–56 ms**，直接把帧率锁死在 **18–28 FPS**，并占满单核 CPU |
| 2 | **码率写死在 RustDesk 公网平衡档 `0.67` 且无 VBV 约束** | `platform/windows-media/src/config.rs:26-35,236-287`<br>`platform/windows-media/native/ffmpeg_bridge.c:734-748` | `quality = 0.67`（1080p 仅 2.1–2.8 Mbps，4K 仅 4.1–4.8 Mbps）；未显式设置 `avctx->rc_buffer_size`（FFmpeg `nvenc.c` 默认给到 `2 * averageBitRate`，即 **2 秒 VBV 突发缓冲**） | 4K 文字发虚、拖窗口立刻糊块；关键帧或大变化帧产生瞬时突发冲击无线/QUIC 队列 |
| 3 | **15.625 ms 粗糙睡眠步调 + 反压阻塞采集 + 1 秒强制 IDR** | `src/desktop_stream_experiment/windows_capture_host.rs:178-183,205,233`<br>`platform/windows-media/src/config.rs:33` | 用 `std::thread::sleep(wait)`（被 Windows 默认 15.625 ms 系统时钟量化）；`mpsc::channel(1)` + `frames.blocking_send` 反压采集线程；`gop = 60`（每秒强制 1 个大体积 IDR） | 动态画面掉到 ~32 FPS；每秒一次周期性码率尖峰与微卡；网络抖动直接卡死采集 |
| 4 | **单流强顺序锁步，无会内参数热调与按需 PLI** | `src/desktop_stream_wire.rs:132-233`<br>`src/desktop_stream_experiment.rs:63-78,264-281,358-470` | 握手只带 2 字节 `[version, codec]`；音视频和 JSON `ViewerEvent` 共用同一条可靠双向 QUIC 流；`IN_FLIGHT = 4`、`FRAME_WRITE_TIMEOUT = 750ms`、`PRESENT_TIMEOUT = 900ms`，任意超时或丢帧即整条会话撕毁重连 | 无法在会内调分辨率/FPS/码率/VSync/切屏；无按需关键帧请求（PLI）；小抖动触发重连 |
| 5 | **仅采主显示器且跨显卡路径走 CPU Staging** | `platform/windows-media/src/capture.rs:79-95`<br>`platform/windows-media/native/ffmpeg_bridge.c:431-552` | `DesktopCapture::primary()` 只打开包含 `(0,0)` 的主屏；跨适配器采集（如虚拟屏→独显编码）经由 `D3D11_USAGE_STAGING` + `Map(READ)` + `UpdateSubresource` 绕经 CPU | 多显示器宿主机无法切换副屏；虚拟屏场景多一轮显存往返 |

---

## 2. Parsec 一手架构参考对照

### 2.1 Parsec 官方配置模型与编码控制

依据 Parsec 官方支持文档（`support.parsec.app`）及本地留存的 Parsec 2023 官方 SDK 归档页（`/home/js/Git/parsec-android-custom/output/android-host-foundation/sdk-gap-research/api/official-archive-202303/ParsecHostConfig.txt` 与 `ParsecHostVideoConfig.txt`）：

1. **每路视频配置（`ParsecHostVideoConfig`）**：
   - `resolutionX` / `resolutionY`：输出分辨率上限（官方高级配置文档：`65535/65535` 保持宿主机原生、`0/0` 跟随客户端窗口/屏幕分辨率、或指定 720p/1080p/1440p/4K）。
   - `encoderFPS`：目标帧率上限（`0` = 跟随显示器刷新率，或指定 `30 / 60 / 120`）。
   - `encoderMaxBitrate`：最大码率上限（单位 Mbps，Parsec 默认 `10 Mbps`，常规档位 `5 / 10 / 20 / 30 / 50 Mbps`，官方提示超过 50 Mbps 会显著增加网络排队延迟）。
   - `output`：宿主机显示器标识符（由显示器枚举获取），用于多屏选择与会内切换。
   - `fullFPS`：默认 `false`（**事件驱动**：桌面静止时不重复编解码，有变化才立刻采集编码，最高不超过 `encoderFPS`）；`true` 时才按恒定帧率强制推流。

2. **低延迟码控与拥塞控制（`ParsecHostConfig`）**：
   - **紧缩 VBV 缓冲（`encoderVBVMax` / `encoderVBVInitial` / `encoderVBVMulti`）**：防止单帧（尤其是关键帧或剧烈运动帧）突发超出单帧码率配额撑爆链路队列。在 FFmpeg 中对应显式设置 `avctx->rc_buffer_size`（约 1–2 帧比特量，而非 FFmpeg 默认的 2 秒缓冲）与 `avctx->rc_initial_buffer_occupancy`。
   - **量化上下界（`encoderMinQP` 默认 `5`、`encoderMaxQP`）与最低码率（`encoderMinBitrate`）**：防止极简桌面浪费码率，同时在拥塞降码率时设置下限保证文字仍可辨识。
   - **长 GOP / 按需关键帧（`encoderIDRInterval`）**：日常不每秒强插 IDR；仅在首帧、参数/显示器切换、或客户端反馈丢帧/解码断档时由发送端按需插入 IDR（`AV_PICTURE_TYPE_I` / `forced_idr`）。
   - **事件驱动采集超时（`captureTimeout`）**：直接在 DXGI `AcquireNextFrame(timeout_ms)` 上等待桌面刷新，而非粗粒度 `Sleep`。
   - **拥塞分级（`cgLevel`）**：根据实时往返时延、丢包与队列延迟动态在 `[encoderMinBitrate, encoderMaxBitrate]` 内下调/回升目标码率，优先降码率保帧率与低延迟，仅在码率触底仍拥塞时才进一步限帧。

3. **客户端呈像与多屏/控制条交互（`support.parsec.app` + `parsec-cloud/libmatoya`）**：
   - **渲染器**：Windows 端默认 `D3D11`（`libmatoya` `src/windows/gfx/d3d11.c` 使用现代 DXGI Flip-Model 交换链与 `MTY_WindowPresent`）。
   - **VSync（`client_vsync`）**：默认 `1`（开，消除撕裂，增加约 0.5–1 帧延迟）；可选 `0`（关，通过 `DXGI_PRESENT_ALLOW_TEARING` 获取最低延迟，在 VRR/G-Sync/FreeSync 屏上无撕裂）。
   - **悬浮控制入口（`client_overlay`）**：会话左上角轻量悬浮入口（可开关）+ 快捷键切换菜单与全屏；多显示器支持会内 **Switch Display**（菜单选择指定屏幕，或快捷键 `Ctrl+Shift+D` 轮切显示器）。
   - **输入通道分离**（见 `/home/js/Git/parsec-android-custom/docs/research/2026-10-22-parsec-windows-input-path.md`）：Parsec Windows 端键鼠事件编码为紧凑 13 字节二进制消息，通过独立高优先级通道发送，不与视频大帧混排。

---

## 3. Windows D3D11 零拷贝渲染与 DirectFlip 一手规范（Microsoft Learn）

### 3.1 零拷贝解码 → 呈像链路

查阅本仓库锁定的 FFmpeg 8.1 头文件 `.artifacts/tools/ffmpeg/n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1/include/libavutil/hwcontext_d3d11va.h:45-111` 与 Microsoft Learn 文档：

1. `AVD3D11VADeviceContext` 直接持有并暴露：
   - `ID3D11Device *device`
   - `ID3D11DeviceContext *device_context`
   - `ID3D11VideoDevice *video_device`
   - `ID3D11VideoContext *video_context`
   - `void (*lock)(void *lock_ctx)` / `void (*unlock)(void *lock_ctx)`（保护 `device_context` / `video_context` 并发访问的递归锁）
2. D3D11VA 硬解产出的 `AVFrame` 中：
   - `frame->data[0]` 为 `ID3D11Texture2D*`（NV12 纹理数组），`frame->data[1]` 为数组切片索引 `(UINT)(intptr_t)frame->data[1]`；
   - `frame->width` / `frame->height` 为可见宽高（AMF AV1 场景下按协商可见矩形裁剪底部对齐填充行）。
3. 呈像器在**同一块 `ID3D11Device`** 上通过 `IDXGIFactory2::CreateSwapChainForHwnd` 创建交换链：
   - `Format = DXGI_FORMAT_B8G8R8A8_UNORM`
   - `BufferCount = 2`（或 `3`；配合 `SetMaximumFrameLatency(1)`）
   - `SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD`
   - `Flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT | (tearing_supported ? DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING : 0)`
   - 先用 `IDXGIFactory5::CheckFeatureSupport(DXGI_FEATURE_PRESENT_ALLOW_TEARING)` 探测系统是否支持 tearing（未支持时安全回退）。
4. 每帧渲染流程（全程显存，0 次 CPU 像素拷贝）：
   - 在 `lock(lock_ctx)` 保护下，用 `ID3D11VideoDevice::CreateVideoProcessorInputView`（指向解码 NV12 纹理的指定 `ArraySlice`）与 `ID3D11VideoProcessorOutputView`（指向 SwapChain backbuffer）；
   - 配置 `D3D11_VIDEO_PROCESSOR_COLOR_SPACE`：输入 `YCbCr_Matrix = 1`（ITU-R BT.709）、`Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235`（按帧 `color_range` 适配），输出 `RGB_Range = 0`（Full 0–255）；
   - 通过 `VideoProcessorSetStreamSourceRect` 裁剪 AV1 对齐填充，通过 `VideoProcessorSetStreamDestRect` + `VideoProcessorSetOutputBackgroundColor(black)` 一次性在 GPU 完成等比缩放与黑边填充；
   - 调用 `ID3D11VideoContext::VideoProcessorBlt(...)`；
   - 调用 `SwapChain::Present(1, 0)`（VSync 开）或 `SwapChain::Present(0, DXGI_PRESENT_ALLOW_TEARING)`（VSync 关，非独占全屏下需满足 sync_interval = 0）。
   - **预期延迟**：4K/1440p 解码+呈像从现状 **35–56 ms** 降至 **1.5–4 ms**，CPU 占用接近 0%。

### 3.2 DirectFlip / Independent Flip 与悬浮控制条的共存约束

依据 Microsoft Learn DXGI Flip-Model 与 DWM 合成文档：
- **不可破坏条件 1**：SwapChain 必须直接绑定在**顶层观看窗口 HWND**（而非子 HWND），否则无法触发 Independent Flip。
- **不可破坏条件 2**：视频主窗口**严禁设置 `WS_EX_LAYERED`**，否则会强迫 DWM 走 `Composed: Flip` 额外合成一帧。
- **工程落地方式**：
  - 视频主窗口保持纯顶层 `HWND` + `DXGI_SWAP_EFFECT_FLIP_DISCARD`；
  - Parsec 风格控制条（悬浮按钮 / `Ctrl+Alt+~` 展开面板）作为**独立的 owned 顶层透明窗口**（`WS_POPUP | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`，owner 为主窗口，跟随主窗口移动/隐藏）。
  - **关键优势**：当控制条隐藏时，主窗口上方零遮挡，Windows DWM 在无边框全屏下直接进入 **Independent Flip（零 DWM 合成延迟）**；呼出控制条时可平滑叠加在画面上方，绝不触发视频 SwapChain 重建或黑屏闪烁。
  - **真机截图验证兼容**：`scripts/nsh_windows_ops.py` 现已采用 `PrintWindow(..., PW_RENDERFULLCONTENT)`，支持捕获 Windows 10/11 D3D11 Flip-Model 窗口内容（实施后需在 `MAIN ↔ LAPTOP` 双机实测确认）。

---

## 4. FFmpeg 8.1 三厂商硬件编码器动态调参与关键帧一手事实

查阅 FFmpeg 上游源码（`libavcodec/nvenc.c`、`amfenc.c`、`amfenc_h264.c`、`qsvenc.c`）及本仓库锁定头文件（FFmpeg `n8.1.3-1018-g945159fc5b`）：

| 能力 | NVIDIA NVENC (`nvenc.c`) | Intel QSV (`qsvenc.c`) | AMD AMF (`amfenc*.c`) | MioCube 工程策略 |
|---|---|---|---|---|
| **显式紧缩 VBV** | 支持：`avctx->rc_buffer_size` → `rcParams.vbvBufferSize`（不设则默认 `2 * bit_rate` 过大！） | 支持：`avctx->rc_buffer_size` → MFX `BufferSizeInKB` | 支持：`avctx->rc_buffer_size` → `AMF_VIDEO_ENCODER_VBV_BUFFER_SIZE` | 三厂商统一显式设 `rc_buffer_size = clamp(bit_rate / fps * 2, 128 KiB, 2 MiB)`（约 2 帧缓冲，兼顾 IDR 清晰度与零突发排队） |
| **长 GOP + 按需 IDR** | 支持：`gop_size = i32::MAX`（或大值），帧设 `frame->pict_type = AV_PICTURE_TYPE_I` + `forced-idr=1` | 支持：`gop_size = i32::MAX`，`forced_idr=1` + `AV_PICTURE_TYPE_I` | 支持：`gop_size = i32::MAX`，`forced_idr=1` + `AV_PICTURE_TYPE_I` | 默认改为长 GOP（例如 `gop = fps * 60` 或 `i32::MAX`），彻底取消 1 秒强制 IDR；首帧/切换/PLI 请求时显式置 `force_keyframe = 1` |
| **会内免重启动态改码率** | **原生支持**：改 `avctx->bit_rate` / `rc_max_rate` / `rc_buffer_size` 后 FFmpeg 自动调 `nvEncReconfigureEncoder`（内部置 `resetEncoder=1, forceIDR=1`） | **原生支持**：`update_parameters` → `update_bitrate` 自动调 `MFXVideoENCODE_Reset` | **FFmpeg 封装层仅初始化生效**：`amfenc` 未在每帧检查 `avctx->bit_rate` 变更 | `mio_encoder_set_bitrate()`：NVENC/QSV 走原地热更新；AMF（以及所有厂商改分辨率/FPS/显示器时）在**同一 `ID3D11Device` 上轻量重建编码器**并保留观看端最后一帧无缝切换；拥塞调档加迟滞（变化 ≥20% 且冷却 ≥1.5–2s），避免频繁 IDR |
| **QP 边界约束** | 支持 `avctx->qmin` / `avctx->qmax`（或 `min_qp`/`max_qp`） | 支持 `avctx->qmin` / `avctx->qmax` | 支持 `avctx->qmin` / `avctx->qmax` / `qp_i`/`qp_p` | 结合三厂商实测设置安全 `min_qp`（对齐 Parsec 默认 `5` 思路，避免静止纯色帧浪费码率），不因单一私有 option 导致编码器打开失败 |

---

## 5. Parsec 策略在 MioCube QUIC 上的架构映射

Parsec 底层使用自研 UDP 协议 **BUD**（含 FEC + 丢包重传 + 拥塞控制）；MioCube 底层已有经过调优的 **QUIC（`noq` + BBRv3 + `MemberFusion` 对称路径协调 + 硬件 AES-128-GCM）**。不需要另造 UDP 协议，只需把 Parsec 的**分层与流控原则**映射到现有 QUIC 会话上：

1. **控制／输入与视频数据解耦**：
   - **双向控制流**：会话握手、参数热更（分辨率上限、FPS、码率上限、显示器切换、VSync 仅本地生效）、宿主机显示器列表通告、按需关键帧请求（`RequestKeyframe` / PLI）、按键／点击／滚轮／焦点释放等可靠控制事件。
   - **鼠标移动低延迟通道**：复用 `MemberSession` 已有的 `DATAGRAM` 能力（与 `DesktopInput` 相同思路，失败自动回退到控制流），鼠标指针移动不被视频大帧或任何重传阻塞。
   - **视频媒体流（抗队头阻塞）**：
     - 正常状态下在当前视频单向流上连续发帧（0 额外建流开销）；
     - 一旦发送侧发现队列积压超预算（例如未发完时间 > `150–250 ms` 或连续丢弃待编帧）或观看端回报解码缺帧/长时间无进展：**立即丢弃旧视频流（`reset`），新开一条视频单向流并强制发送新 IDR 恢复**，同时观看端保留上一帧不闪黑——在不重建整个窗口/会话的前提下彻底打破 QUIC 单流队头阻塞（HOL）！

2. **高精度事件驱动采集与零反压队列**：
   - 使用 Windows 高精度定时器（`CreateWaitableTimerExW(..., CREATE_WAITABLE_TIMER_HIGH_RESOLUTION)`，失败回退 `timeBeginPeriod(1)` RAII 守卫）替代 `std::thread::sleep`，消除 15.625 ms 量化锁死。
   - 采集循环以剩余帧预算直接调 `AcquireNextFrame(remaining_ms)`：画面有变化立刻编码（满足 `target_fps` 上限），画面静止时零编码、零带宽，完美对齐 Parsec 默认事件驱动模式（同时可按配置支持恒定帧率用于压测）。
   - 采集线程与发送线程之间改为**非阻塞最新帧策略（drop-old / mailbox）**：绝不在采集线程调用 `blocking_send`；若发送阻塞导致不得不跳过某帧，标记需要新 IDR（或丢弃当前未发 P 帧并触发短流切新 IDR），防止 500ms+ 的隐性队列延迟堆积。

3. **Parsec 风格动态码率自适应（拥塞感知）**：
   - 用户配置 `max_bitrate_mbps`（如 `自动` 或 `5 / 10 / 20 / 30 / 50 Mbps`）：
     - `自动` 模式下，依据当前成员链路作用域与健康度决定目标上限（例如 `private-lan` 直连默认 25–30 Mbps，`public` 直连 15–20 Mbps，`relay` 6–8 Mbps）；手动档位则以用户上限为天花板。
   - 实时采集 3 个已有信号（无需外部探测）：① 发送端帧入队/写出耗时与掉帧率；② QUIC 当前选中路径 `rtt` / `cwnd` / 丢包增量；③ 观看端每 500ms 回传的 `Presented` 到达 FPS 与 `decode_present_ms`。
   - **Parsec / 实时串流升降级规则**：
     - 拥塞触发（发送积压 / RTT 突增 / 丢帧）：**快速降码率**（如每次 ×0.7，直至 `min_bitrate`，默认 2 Mbps）；仅当码率触底仍持续拥塞时才临时下调有效 FPS；
     - 链路平稳（持续 3–5 秒无积压、无丢帧）：**平缓回升码率**（每次 +15%–20% 直至目标上限），并带有冷却期与最小变化阈值（≥20%），防止 NVENC/AMF 频繁重建或刷 IDR。

4. **多显示器枚举与会内切屏**：
   - `platform/windows-media/src/capture.rs` 新增 `DesktopCapture::list_displays()` 与 `DesktopCapture::open_display(id)`：遍历所有 `EnumAdapters1 -> EnumOutputs`，输出稳定 ID（如 DXGI `DeviceName` `\\.\DISPLAY1`）、名称/序号、是否主屏、物理坐标矩形 `(origin_x, origin_y, width, height)`、当前刷新率，并保留非旋转 SDR 物理屏/虚拟屏兼容逻辑。
   - 会话建立时宿主机下发完整显示器列表与当前活跃显示器；观看端可在 NSH 面板、悬浮控制条下拉/按钮、或 `Ctrl+Shift+D` 快捷键直接切换显示器；切换时宿主机切采目标显示器并按新显示器原生尺寸与用户分辨率上限重算编码宽高，鼠标绝对坐标自动切换映射到新显示器的物理矩形，无需关闭观看窗口。

---

## 6. 参考来源清单

1. **Parsec 官方支持文档**：
   - `All Advanced Configuration Options`（`encoder_bitrate` 默认 10 Mbps / 推荐 ≤50 Mbps、`encoder_fps` 默认 0 跟随刷新率、`encoder_min_qp` 默认 5、`client_vsync` 默认 1、`client_overlay`、`host_resolution_x/y`）
   - `Overlay` & `Switch Display`（`Ctrl+Shift+D` 切屏、左上角悬浮入口）
2. **Parsec 官方 2023 SDK 归档页（本地留存）**：
   - `/home/js/Git/parsec-android-custom/output/android-host-foundation/sdk-gap-research/api/official-archive-202303/ParsecHostConfig.txt`
   - `/home/js/Git/parsec-android-custom/output/android-host-foundation/sdk-gap-research/api/official-archive-202303/ParsecHostVideoConfig.txt`
   - `/home/js/Git/parsec-android-custom/docs/research/2026-10-22-parsec-windows-input-path.md`
3. **Microsoft Learn 官方图形文档**：
   - DXGI Flip Model（`DXGI_SWAP_EFFECT_FLIP_DISCARD`、`DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING`、`DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`、DirectFlip / Independent Flip 与 `WS_EX_LAYERED` / 子 HWND 限制）
   - Direct3D 11 Video Processing（`ID3D11VideoContext::VideoProcessorBlt`、`D3D11_VIDEO_PROCESSOR_COLOR_SPACE` BT.709 / Full Range RGB）
4. **FFmpeg 8.1 源码与本仓库锁定 SDK**：
   - `.artifacts/tools/ffmpeg/n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1/include/libavutil/hwcontext_d3d11va.h`
   - `FFmpeg/FFmpeg` `libavcodec/nvenc.c`（`vbvBufferSize`、`nvEncReconfigureEncoder`）、`libavcodec/amfenc*.c`（`AMF_VIDEO_ENCODER_TARGET_BITRATE` 初始化绑定）、`libavcodec/qsvenc.c`（`MFXVideoENCODE_Reset`）
5. **MioCube 现有实现**：
   - `src/desktop_stream_wire.rs`、`src/desktop_stream_experiment.rs`、`src/desktop_stream_experiment/{windows_capture_host,windows_player,windows_view,windows_control,presentation}.rs`
   - `platform/windows-media/src/{capture,config,backend,initial_frame}.rs`、`platform/windows-media/native/{ffmpeg_bridge.h,ffmpeg_bridge.c}`
   - `platform/nsh-onboarding/src/desktop_stream.rs`
