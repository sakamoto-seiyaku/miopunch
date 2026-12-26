# Windows 桌面串流系统音频采集、宿主静音、Opus 编解码与 WASAPI 播放一手技术调研

- 调研日期：2026-12-07
- 调研范围：Windows 10/11 WASAPI Process Loopback 系统音频采集、宿主机静音机制、Viewer 端低延迟 WASAPI 播放、MioCube 已锁定 FFmpeg 8.1.3（`avcodec-62.dll` + `swresample-6.dll`）`libopus` 封装与 PLC 限制、QUIC 传输（`DATAGRAM` vs Priority-1 Stream）与时钟漂移补偿，以及 MioCube 仓库落点与风险清单。
- 原则：所有技术结论回溯至一手资料（Microsoft Learn Win32 Core Audio 规范、`microsoft/Windows-classic-samples` `ApplicationLoopback`、Chromium / OBS Studio / Sunshine 公开源码与 Issue、Opus RFC 6716 / `opus-codec.org`、FFmpeg 源码及本仓库实际锁定的 FFmpeg 8.1.3 头文件与 `avcodec-62.dll` 二进制检查、以及 MioCube 现网源码）。明确区分**已证实事实**与**需真机实测验证项**。

---

## 0. 核心结论速览（对既有假设的修正）

在进入实现方案前，本次一手核验发现了 **6 个直接影响架构决策的关键事实**（多个会推翻常见的默认假设）：

| 序号 | 常见假设 / 风险点 | 一手核验结论 | 证据来源 |
|---|---|---|---|
| 1 | `avcodec_send_packet(ctx, NULL)` 或空包可触发 FFmpeg `libopusdec` 的 Opus PLC | **错误（硬陷阱）**。`avcodec_send_packet(ctx, NULL)` 或 `data==NULL && size==0` 是**不可逆的 drain/flush**（后续发包直接返回 `AVERROR_EOF`）；`data!=NULL && size==0` 被 `decode.c` 拒绝返回 `AVERROR(EINVAL)`。本仓库 `avcodec-62.dll` 中的 `libopusdec` **无 `decode_fec` / PLC 选项**（仅有 `apply_phase_inv`），硬编码 `decode_fec = 0`，且 `libopus` 静态私有链接在 `avcodec-62.dll` 内部、**未导出任何 `opus_*` 符号** | 本仓库 `.artifacts/tools/ffmpeg/.../include/libavcodec/avcodec.h:2344-2364`、`avcodec-62.dll` 二进制字符串与 `objdump -p` 导出表、FFmpeg `libavcodec/libopusdec.c` / `decode.c` |
| 2 | `libopus` 编码器参数传 `application=restricted_lowdelay`，且可同时开 in-band FEC | **双重错误**。① FFmpeg `libopusenc` 的 `AVOption` 枚举值是 **`"lowdelay"`**（不是 `"restricted_lowdelay"`，传错会导致 `av_opt_set` 失败）；② RFC 6716 / `libopus` 中 `OPUS_APPLICATION_RESTRICTED_LOWDELAY` 禁用 SILK 强制纯 CELT，而 Opus in-band FEC（LBRR）**仅 SILK 支持**，与 `lowdelay` 互斥 | 本仓库 `avcodec-62.dll` 符号字符串、`opus-codec.org` / RFC 6716 |
| 3 | `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` 支持 Windows 10 21H2（19044）且可调 `GetMixFormat()` | **双重陷阱**。① 微软官方文档要求 **Windows 10 Build 20348+**（Windows Server 2022 / Windows 11 22000+），消费版 Win10 2004–22H2（19041–19045）并非官方支持基线，需保留普通端点 loopback 降级路径；② Process Loopback 的 `IAudioClient::GetMixFormat()` 和 `IsFormatSupported()` 返回 **`E_NOTIMPL` (`0x80004001`)**，调用方必须显式构造 `WAVEFORMATEX` | Microsoft Learn `AUDIOCLIENT_ACTIVATION_PARAMS`、`microsoft/Windows-classic-samples#343` |
| 4 | `IAudioEndpointVolume::SetMute(TRUE)` 会静音所有 WASAPI loopback | **分情况**：传统端点 loopback（`IMMDevice` + `AUDCLNT_STREAMFLAGS_LOOPBACK`）大多位于主音量/静音之后，会被 `SetMute(TRUE)` 静音（视声卡驱动而定，这也是 Sunshine/Parsec 依赖虚拟声卡驱动的根因）；**Process Loopback（`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`）**在音频引擎上游按进程树截流，主端点静音时通常仍可采到非静音 PCM——但受应用内/Volume Mixer 会话静音、`AudioCategory_Communications` 特殊应用（如 Teams）与无端点无头机限制，**必须在目标 Win11 宿主真机实测确认** | Microsoft Learn、OBS Studio Application Audio Capture、Chromium `audio_low_latency_input_win.cc`、`Windows-classic-samples#414` |
| 5 | `IAudioClient3::InitializeSharedAudioStream` 可随意配 `AUTOCONVERTPCM` 或 `LOOPBACK` | **受限**。`InitializeSharedAudioStream` 仅允许 `EVENTCALLBACK` / `AUTOCONVERTPCM` / `SRC_DEFAULT_QUALITY`，**禁止 `LOOPBACK`**（报错 `0x88890021`）；且在低周期共享渲染下对非 Mix Format 兼容性不如经典 `IAudioClient::Initialize` + `AUTOCONVERTPCM` 稳妥 | Microsoft Learn `IAudioClient3::InitializeSharedAudioStream` |
| 6 | 需要新引入或重新打包 `swresample-6.dll` 来做采样率转换和时钟漂移补偿 | **无需新打包**。`scripts/build_windows_media_backend.py:18` **已经**把 `swresample-6.dll` 随 runtime 一同分发，仅需在 mingw 链接参数加 `-lswresample`，并在 `mio_ffmpeg_validate()` 补齐 `swresample_version()`/`swresample_license()` 校验 | 本仓库 `scripts/build_windows_media_backend.py:18,83`、`platform/windows-media/native/ffmpeg_bridge.c:226-237` |

---

## 1. Windows 10/11 WASAPI Process Loopback 与宿主静音深度核验

### 1.1 系统版本要求与激活参数

1. **最低构建版本要求**（已证实）：
   - Microsoft Learn `AUDIOCLIENT_ACTIVATION_PARAMS` / `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS` 与 `microsoft/Windows-classic-samples` `Samples/ApplicationLoopback` 明确标注 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` 需 **Windows 10 Build 20348 及以上**（对应 Windows Server 2022 与 Windows 11 21H2 `22000+`）。
   - **关键区分**：消费版 Windows 10 2004 / 21H2 / 22H2 的版本号是 `19041`–`19045`，**低于 20348**（尽管部分早期文档/讨论曾误写为 2004）。因此 MioCube 在 `ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, ...)` 失败（如 `E_INVALIDARG` / `E_NOTIMPL` / `E_NOINTERFACE`）时，应自动降级到标准默认渲染端点 loopback（`IMMDeviceEnumerator::GetDefaultAudioEndpoint(eRender, eConsole)` + `AUDCLNT_STREAMFLAGS_LOOPBACK`），同时在降级模式下明确上报能力差异（见 1.3 宿主静音约束）。
   - 来源：
     - Microsoft Learn: `AUDIOCLIENT_ACTIVATION_PARAMS` (`https://learn.microsoft.com/en-us/windows/win32/api/audioclientactivationparams/ns-audioclientactivationparams-audioclient_activation_params`)
     - Microsoft Learn: `PROCESS_LOOPBACK_MODE` (`https://learn.microsoft.com/en-us/windows/win32/api/audioclientactivationparams/ne-audioclientactivationparams-process_loopback_mode`)
     - Microsoft `Windows-classic-samples`: `Samples/ApplicationLoopback/cpp/LoopbackCapture.cpp` (`https://github.com/microsoft/Windows-classic-samples/tree/main/Samples/ApplicationLoopback`)

2. **排除自身进程树防回声（`EXCLUDE_TARGET_PROCESS_TREE`）**（已证实）：
   - 激活参数构造：
     ```cpp
     AUDIOCLIENT_ACTIVATION_PARAMS params = {};
     params.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
     params.ProcessLoopbackParams.ProcessLoopbackMode =
         PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE;
     params.ProcessLoopbackParams.TargetProcessId = GetCurrentProcessId();

     PROPVARIANT activateParams = {};
     activateParams.vt = VT_BLOB;
     activateParams.blob.cbSize = sizeof(params);
     activateParams.blob.pBlobData = reinterpret_cast<BYTE *>(&params);

     ActivateAudioInterfaceAsync(
         VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
         __uuidof(IAudioClient),
         &activateParams,
         completionHandler, // 必须实现 IActivateAudioInterfaceCompletionHandler + IAgileObject
         &asyncOp);
     ```
   - 依据 Chromium `media/audio/win/audio_low_latency_input_win.cc` 与 Microsoft Learn，`PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE` 会捕获全系统其他所有进程树渲染的音频，同时排除目标 PID 及其子进程（防止 MioCube 宿主自身将来播放提示音/语音时形成回声环路）。
   - 注意：`completionHandler` 应实现 `IAgileObject`（在 MTA 线程调用 `ActivateAudioInterfaceAsync`），并在 `ActivateCompleted` 回调里调用 `operation->GetActivateResult(&activateResult, &activatedInterface)` 取得 `IAudioClient`。

### 1.2 `GetMixFormat() == E_NOTIMPL` 陷阱与 `Initialize` 标志

1. **`GetMixFormat()` / `IsFormatSupported()` 不可用**（已证实）：
   - `microsoft/Windows-classic-samples` Issue `#343` 证实：通过 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` 激活的虚拟 `IAudioClient` 上，调用 `GetMixFormat()` 或 `IsFormatSupported()` 会直接返回 **`E_NOTIMPL` (`0x80004001`)**。
   - **必须由调用方显式提供目标 `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE`**。对于 MioCube + Opus 管线，最干净的无损直通格式是：
     - `wFormatTag = WAVE_FORMAT_IEEE_FLOAT`（`3`）或 `WAVE_FORMAT_EXTENSIBLE`（`SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`，`dwChannelMask = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT`）
     - `nChannels = 2`
     - `nSamplesPerSec = 48000`
     - `wBitsPerSample = 32`
     - `nBlockAlign = 8`（`2 * 4`）
     - `nAvgBytesPerSec = 384000`（`48000 * 8`）
   - 好处：直接对齐 `libopus` 的 `48000 Hz / stereo / AV_SAMPLE_FMT_FLT`（交错 32-bit float），**采集侧零重采样、零位深转换**。

2. **`IAudioClient::Initialize` 参数与示例 Bug**（已证实）：
   - `microsoft/Windows-classic-samples` Issue `#196` / PR `#330` 曾修正 `LoopbackCapture.cpp` 中误把 `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM` 传错参数位的问题。
   - 推荐调用形态：
     ```cpp
     audio_client->Initialize(
         AUDCLNT_SHAREMODE_SHARED,
         AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
         200000, // 20 ms (单位 100 ns)，也可取 0 由引擎采用默认周期
         0,      // shared mode 必须为 0
         &capture_format,
         nullptr);
     ```
   - 说明：Process Loopback 内部已由 Windows 音频引擎做混音与格式转换；标准 `AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK` 是最简、最兼容的组合（`hnsPeriodicity` 在 Shared Mode 下必须为 `0`）。

### 1.3 关键核验：宿主静音（`IAudioEndpointVolume::SetMute(TRUE)`）是否会静音采集？

这是整份调研中最关键、也最容易踩坑的产品问题。基于多方一手来源，结论**不能一概而论**，必须严格区分两种采集路径：

| 采集路径 | 调用 `IAudioEndpointVolume::SetMute(TRUE)` 后的行为 | 依据与实战参考 |
|---|---|---|
| **传统端点 Loopback**（`IMMDevice` 默认扬声器 + `AUDCLNT_STREAMFLAGS_LOOPBACK`） | **通常会采到静音（全零）**（高度依赖具体声卡驱动，多数 Realtek / Microsoft HD Audio 驱动的端点 loopback 抽头在端点主音量/主静音之后） | Microsoft Learn `Loopback Recording` 与 Core Audio 端点音量模型；**这正是 Sunshine（使用 Steam Streaming Speakers / VB-Cable 作为 `virtual_sink`）和 Parsec（自带 Parsec Virtual Audio Driver）不靠 `SetMute` 实现宿主静音的根本原因** |
| **Process Loopback**（`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` + `EXCLUDE_TARGET_PROCESS_TREE`） | **架构上在物理端点主音量/主静音上游截流（pre-endpoint mute）**：按 OBS Studio Application Audio Capture 与 Windows 社区一手反馈，静音物理扬声器（`IAudioEndpointVolume::SetMute(TRUE)` 或系统任务栏点静音）后，Process Loopback **通常仍能采集到非静音 PCM** | OBS Studio `win-wasapi` Application Audio Capture 实测行为与文档、Chromium `audio_low_latency_input_win.cc`、Microsoft Core Audio Process Loopback 机制 |

**但必须直面 4 个真实边界与未验证风险（诚实标注）**：
1. **真机必验项（不可仅凭文档拍板）**：不同 Windows 11 版本（22H2 / 23H2 / 24H2）与不同物理声卡/蓝牙/USB DAC 驱动（含 APO 硬件卸载路径）下，`IAudioEndpointVolume::SetMute(TRUE)` 与 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` 的交互**存在驱动差异风险**。**必须在 MioCube 实测机（`main` / `laptop`）上用最小 WASAPI 探针实测验证**：播放音频 → `IAudioEndpointVolume::SetMute(TRUE)` → 校验本地扬声器无声且 Process Loopback 抓到非零 RMS 能量。
2. **应用会话静音（`ISimpleAudioVolume::SetMute`）会截断采集**：如果用户或代码在 Windows 音量合成器里把某个 App 单独静音（`ISimpleAudioVolume`），Process Loopback 会对该 App 采到静音。因此**不能用遍历 `ISimpleAudioVolume` 静音其他 App 的方式来做宿主静音**（那会把被采音频一起静掉！）。
3. **特定应用与独占模式盲区**：
   - 使用 `AUDCLNT_SHAREMODE_EXCLUSIVE`（WASAPI 独占）或 ASIO 的应用绕过 Windows 音频引擎，Process Loopback 与端点 Loopback **均无法采集**。
   - 部分使用 `AudioCategory_Communications` 的 VoIP 软件（如旧版/特定版本 Microsoft Teams，见 `microsoft/Windows-classic-samples#414`；TeamSpeak 社区反馈）在 Process Loopback 下出现过静音/漏采。
   - OBS Studio GitHub Issue `#7922` 指出 Process Loopback 跨全系统端点采集，可能顺带采到副设备音频（如手柄触觉通道）。
4. **崩溃恢复不变量（强制要求）**：如果宿主静音采用 `IAudioEndpointVolume::SetMute(TRUE)`，一旦宿主进程崩溃/强杀/断网未恢复，用户本机扬声器会被永久静音。**必须复用 MioCube 现有的持久化恢复模式**（参照 `platform/windows-media/src/display_mode.rs` 的 `DisplayRestoreStore`）：静音前记录原 `endpoint_id + prev_muted` 落盘，会话结束/析构/下次启动自动恢复原状态；且在 Win10 < 20348 降级到传统端点 loopback 时，**必须显式禁用无驱动宿主静音**，避免“勾选宿主静音后远端也没声音”。

### 1.4 静音包、默认设备热切换与无头机（0 音频端点）行为

1. **无声音播放时的静音包（`AUDCLNT_BUFFERFLAGS_SILENT`）**（已证实）：
   - Microsoft Learn `_AUDCLNT_BUFFERFLAGS` 明确规定：当 `IAudioCaptureClient::GetBuffer(&data, &frames, &flags, ...)` 返回 `flags & AUDCLNT_BUFFERFLAGS_SILENT` 时，**必须忽略 `data` 指针内容**（可能为未初始化内存或残留脏数据），将其视为 `frames` 帧全零静音。
   - **Process Loopback 重要特性**：当无任何目标进程播放音频时，Process Loopback 不会报错，而是持续以引擎周期交付静音包（或由事件唤醒返回带 `SILENT` 标志的包）。注意：若所有进程持续静默，事件回调驱动的循环应设唤醒超时（如 `WaitForSingleObject(event, 40)`），避免阻塞退出信号。
2. **默认输出设备热切换与失效（`AUDCLNT_E_DEVICE_INVALIDATED`）**（已证实）：
   - Process Loopback 不绑定单一物理设备 ID，但当音频引擎重启、默认设备被拔出导致进程流迁移、或应用切换输出格式时，OBS Studio（Issues `#8064`、`#10932`）证实 `GetBuffer` / `GetNextPacketSize` 仍可能返回 **`AUDCLNT_E_DEVICE_INVALIDATED` (`0x88890004`)**。
   - 采集线程必须像标准 WASAPI 一样捕获 `AUDCLNT_E_DEVICE_INVALIDATED`，优雅释放 `IAudioCaptureClient`/`IAudioClient` 并退避重连（如 100–300 ms 重试），绝不撕毁整个桌面串流会话。
3. **无头机（0 个活动渲染端点）**（已证实）：
   - 当宿主机没有任何启用中的音频渲染端点（无显示器 HDMI 音频、无插孔、无虚拟声卡）时，Windows 音频引擎没有时钟锚点，普通应用本身无法创建渲染流，**Process Loopback 与端点 Loopback 均无法工作**（`ActivateAudioInterfaceAsync` / `Initialize` 或 `GetDefaultAudioEndpoint` 会返回 `E_NOTFOUND` / `AUDCLNT_E_DEVICE_INVALIDATED`）。
   - **产品策略**：音频必须作为**可降级子系统**（无可用端点时向 Viewer 报告 `AudioUnavailable(NoRenderEndpoint)` 并在宿主日志清晰提示可安装虚拟音频设备如 Steam Streaming Speakers / VB-Cable，**绝不阻塞视频桌面串流启动**）。

---

## 2. Viewer 端 Windows WASAPI 低延迟播放（`IAudioClient` / `IAudioRenderClient`）

### 2.1 `IAudioClient3::InitializeSharedAudioStream` vs `IAudioClient::Initialize`

| 方案 | 最低引擎周期 | 格式兼容与重采样 | 限制与取舍 |
|---|---|---|---|
| **`IAudioClient::Initialize`**（`SHARED` + `EVENTCALLBACK \| AUTOCONVERTPCM \| SRC_DEFAULT_QUALITY`） | Windows 10/11 默认 **10 ms**（缓冲可设 20–40 ms） | **全设备通吃**：无论用户蓝牙耳机是 44.1 kHz、扬声器是 48 kHz、USB DAC 是 96/192 kHz 还是 5.1/7.1，均直接接收 `48000 Hz / 2ch / IEEE Float`，由 Windows 音频引擎高质量 SRC/混音 | 极稳、零格式协商失败风险；对远程桌面场景 10 ms 周期已足够（Opus 帧长本身为 20 ms） |
| **`IAudioClient3::InitializeSharedAudioStream`** | 可通过 `GetSharedModeEnginePeriod` 下探至驱动最小周期（2–5 ms） | Microsoft Learn 明确限制：仅接受 `EVENTCALLBACK \| AUTOCONVERTPCM \| SRC_DEFAULT_QUALITY`（拒绝 `LOOPBACK`），且部分驱动/旧版 Win10 要求严格匹配设备 Mix Format 的采样率与声道数 | 若强制使用需先比对 `GetMixFormat()`，不匹配时仍需借助 `swresample-6.dll` 转换或回退 `IAudioClient::Initialize` |

- **推荐选择**：Viewer 渲染优先采用 **`IAudioClient::Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, hnsBufferDuration = 300_000 /* 30ms */, 0, &wave_fmt_48k_f32_stereo, nullptr)`**。理由：Opus 解码输出固定 48 kHz 立体声 float，每帧 20 ms，30 ms 环形缓冲 + 10 ms 事件驱动唤醒既杜绝了 44.1/96 kHz 设备初始化失败，又把渲染侧额外排队控制在 ~10–20 ms 内。
- 预填充要求（Microsoft Learn）：调用 `Start()` 之前应先 `GetBuffer(bufferFrameCount)` 写入一帧静音并 `ReleaseBuffer(bufferFrameCount, AUDCLNT_BUFFERFLAGS_SILENT)`（或写入首批解码帧），避免启动爆音。
- 线程优先级：渲染线程可调用 `AvSetMmThreadCharacteristicsW(L"Pro Audio", &taskIndex)`（MMCSS，属于 `avrt.dll`）降低系统高负载下的音频卡顿风险。

### 2.2 默认播放设备热切换与拔出恢复

依据 Microsoft Learn [Recovering from an Invalid-Device Error](https://learn.microsoft.com/en-us/windows/win32/coreaudio/recovering-from-an-invalid-device-error) 与 `IMMNotificationClient::OnDefaultDeviceChanged`：
1. **双保险机制**：
   - **主动通知**：向 `IMMDeviceEnumerator::RegisterEndpointNotificationCallback` 注册 `IMMNotificationClient`，在 `OnDefaultDeviceChanged(eRender, eConsole, pwstrDeviceId)` 触发时设置原子标记并 `SetEvent(rebind_event)`（注意：**严禁**在 COM 通知回调线程里同步释放/重建 `IAudioClient`，否则极易死锁，只发信号给渲染线程执行！）。
   - **被动兜底**：在渲染循环中捕获 `GetCurrentPadding` / `GetBuffer` / `ReleaseBuffer` 返回的 **`AUDCLNT_E_DEVICE_INVALIDATED` (`0x88890004`)**（以及 `AUDCLNT_E_SERVICE_NOT_RUNNING`）。
2. **恢复流程**：在渲染线程内 `Stop()` → 释放 `IAudioRenderClient` & `IAudioClient` → `GetDefaultAudioEndpoint(eRender, eConsole)` → 重新 `Initialize` & `Start()`；期间持续丢弃旧音频帧只保留最新到达帧，恢复后直接接续播放，不中断视频与输入。

### 2.3 Viewer 端音量调节与静音：`ISimpleAudioVolume` vs 软件 PCM 增益

- **推荐软件 PCM Float 增益缩放（加 ~5 ms 线性平滑斜坡防拉链噪）**：
  - 优点：不覆盖用户在 Windows 音量合成器中为 MioCube 设置的系统音量；在默认设备热切换/重建 `IAudioClient` 时音量与静音状态零丢失；客户端“本地静音”时可直接在解码/渲染前截断或挂起输出；音量曲线可用听感更自然的对数/平方曲线（`gain = slider^2`）。
  - Windows 共享模式 WASAPI 仍会正常叠加系统主音量与 OS 音量合成器，二者职责正交、互不打架。

---

## 3. FFmpeg 8.1.3（`avcodec-62.dll` + `swresample-6.dll`）`libopus` C API 与 PLC 陷阱

### 3.1 本仓库已锁定 FFmpeg SDK 实测盘点

经直接核查本仓库文件（未运行构建）：
- SDK 路径：`.artifacts/tools/ffmpeg/n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1/`
  - `receipt.json:1-8`：版本 `n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1`（BtbN `autobuild-2026-11-30-12-45`，LGPL 共享构建）。
  - `lib/pkgconfig/libavcodec.pc:8-11`：`libavcodec 62.28.104`，依赖 `libswresample >= 6.3.104`、`libavutil >= 60.26.104`。
  - `avcodec-62.dll` 实测编译配置：包含 **`--enable-libopus --enable-libsoxr --enable-version3`**（LGPLv3）。
- 构建与分发脚本：`scripts/build_windows_media_backend.py:18,73-86`
  - 第 18 行：`FFMPEG_DLLS = ("avcodec-62.dll", "avutil-60.dll", "swscale-9.dll", "swresample-6.dll")` — **`swresample-6.dll` 已经在运行时白名单内并随包分发**。
  - 第 83 行：当前 mingw 链接行是 `"-lavcodec", "-lavutil", "-lswscale"`，引入音频重采样/时钟补偿时仅需追加 **`"-lswresample"`**。
- C Bridge：`platform/windows-media/native/ffmpeg_bridge.c:221-237`
  - 当前 ABI 版本 `mio_ffmpeg_bridge_abi() == 4`。
  - `mio_ffmpeg_validate()` 校验 `avcodec` / `avutil` / `swscale` 主版本与 `"LGPL"` 许可证，新增 `libswresample` 后应一并校验 `swresample_version() >> 16 == LIBSWRESAMPLE_VERSION_MAJOR` 和 `strncmp(swresample_license(), "LGPL", 4) == 0`。

### 3.2 FFmpeg 8.1 `libopus` 编码器与解码器正确初始化参数

1. **FFmpeg 7/8 `AVChannelLayout` 强约束**（已从本仓库头文件验证）：
   - `.artifacts/tools/ffmpeg/.../include/libavutil/channel_layout.h:324-395` 与 `libavcodec/avcodec.h:1051`：旧 `channels` / `channel_layout` 字段已在 FFmpeg 7/8 移除，必须使用 `AVChannelLayout`：
     ```c
     av_channel_layout_copy(&enc->ch_layout, &(AVChannelLayout)AV_CHANNEL_LAYOUT_STEREO);
     // 或 av_channel_layout_default(&enc->ch_layout, 2);
     ```
   - `swresample` 同样必须使用 `swr_alloc_set_opts2(&swr, &out_ch_layout, out_fmt, out_rate, &in_ch_layout, in_fmt, in_rate, 0, NULL)`（见 `include/libswresample/swresample.h:143`）。

2. **`libopus` 编码器配置（含已证实的选项名陷阱）**：
   - 查找编码器：`avcodec_find_encoder_by_name("libopus")`（明确选 `libopus`，避免命中 FFmpeg 内置实验性原生 `opus` 编码器）。
   - 核心字段：
     - `enc->sample_rate = 48000;`
     - `enc->sample_fmt = AV_SAMPLE_FMT_FLT;`（32-bit float 交错，直接匹配 WASAPI `WAVE_FORMAT_IEEE_FLOAT`；`libopus` 原生支持 `AV_SAMPLE_FMT_FLT` 与 `AV_SAMPLE_FMT_S16`）
     - `enc->bit_rate = 128000;`（立体声桌面/游戏/音乐高保真甜点：96–128 kbps；带宽紧张可降到 64 kbps）
     - `enc->time_base = (AVRational){1, 48000};`
   - **`AVOption` 实测对照**（直接提取自本仓库 `avcodec-62.dll` 字符串表）：
     - `application`：合法枚举值为 **`"voip"` / `"audio"` / `"lowdelay"`**。
       - **陷阱警告**：必须传 **`"lowdelay"`**，**切勿传 `"restricted_lowdelay"`**（后者在 FFmpeg `libopusenc` 中不存在，会导致 `av_opt_set` 返回 `EINVAL`）。
       - `"lowdelay"` 对应 `OPUS_APPLICATION_RESTRICTED_LOWDELAY`（禁用 SILK，强制 CELT-only，算法 lookahead 仅 **2.5 ms**，相比 `"audio"`/`"voip"` 的 5–6.5 ms 更低延迟，且对桌面音乐/游戏音效保真度高）。
     - `frame_duration`：合法值为 `2.5, 5, 10, 20, 40, 60, 80, 100, 120`（ms）。推荐 **`"20"`**（`avcodec_open2` 后 `enc->frame_size == 960` 样本/声道；若追求极致低延迟可试 `"10"` 即 480 样本，但包率翻倍至 100 pkt/s 且包头开销翻倍）。
     - `vbr`：合法值为 `"off"` / `"on"` / `"constrained"`，推荐 **`"constrained"`**（CVBR，静音帧自动压缩至极小码率，同时限制瞬时峰值）。
     - `fec` / `packet_loss`：本仓库 `avcodec-62.dll` 字符串证实开启 `fec` 需 `packet_loss > 0`；**但依据 RFC 6716 / `libopus`，in-band FEC（LBRR）仅在 SILK/Hybrid 模式（`application=voip` 或 `audio`）下生效，在 `application=lowdelay`（纯 CELT）下不可用**，且如 3.3 节所示 FFmpeg `libopusdec` 根本不调用 `decode_fec=1`。

3. **`libopus` 解码器配置**：
   - 查找解码器：`avcodec_find_decoder_by_name("libopus")`（比原生 `opus` 更贴合 `libopus` 参考行为）。
   - 若不走容器（无 Ogg OpusHead `extradata`），打开前需显式设置 `dec->sample_rate = 48000` 和 `av_channel_layout_default(&dec->ch_layout, 2)`，并在 `avcodec_open2` 之前设置 `dec->request_sample_fmt = AV_SAMPLE_FMT_FLT`（注意检查输出 `frame->format`，必要时用 `SwrContext` 转到渲染所需的 `AV_SAMPLE_FMT_FLT`）。

### 3.3 关键核验：FFmpeg `libopusdec` 的 PLC（丢包隐藏）硬陷阱

这是本次调研最重大的工程发现之一：

1. **FFmpeg `avcodec_send_packet` 协议层直接堵死了“空包触发 PLC”**（已从本仓库头文件 + FFmpeg 源码证实）：
   - 本仓库 `.artifacts/tools/ffmpeg/.../include/libavcodec/avcodec.h:2344-2364` 原文：
     > `It can be NULL (or an AVPacket with data set to NULL and size set to 0); in this case, it is considered a flush packet, which signals the end of the stream. Sending the first flush packet will return success. Subsequent ones are unnecessary and will return AVERROR_EOF.`
   - FFmpeg `libavcodec/decode.c` 同时校验：若传入 `avpkt->data != NULL && avpkt->size == 0`，直接返回 **`AVERROR(EINVAL)`**，不会进入解码回调。
   - **结论**：一旦向 `avcodec_send_packet` 传 `NULL` 或空包，解码器即进入 EOF draining 状态，后续正常数据包全部报 `AVERROR_EOF`，除非调用 `avcodec_flush_buffers()` 重置状态（重置反而清空 Opus 内部历史状态，完全违背 PLC 初衷）。

2. **本仓库 `avcodec-62.dll` 内置的 `libopusdec` 本身也不支持 PLC / FEC**（已从二进制实测证实）：
   - FFmpeg `libavcodec/libopusdec.c` 的解码调用将 `decode_fec` 硬编码为 `0`：`opus_multistream_decode(_float)(opus->dec, pkt->data, pkt->size, ..., frame->nb_samples, 0)`，且没有暴露按丢包时长生成 PLC 帧的接口。
   - 直接扫描本仓库 `avcodec-62.dll` 二进制字符串表（偏移 `0x4997b2c`）：`libopusdec` 的 `AVOption` 表**只有 `apply_phase_inv` 一项**，不存在任何 `decode_fec` / `plc` 选项。
   - `objdump -p avcodec-62.dll` 导出表检查证实：`libopus` 是静态链接在 `avcodec-62.dll` 内部的私有符号，**DLL 未导出 `opus_decode` / `opus_decode_float` / `opus_multistream_decode`**，无法通过 `GetProcAddress` 绕过 FFmpeg 直调 `avcodec-62.dll` 内的 `libopus`。

3. **两条清晰可行的工程出路**：
   - **路线 A（零新增 DLL，沿用现有 `avcodec-62.dll` + `swresample-6.dll`）**：
     - 搭配 **Priority-1 可重置 QUIC 音频流**（推荐 v1）：局域网/常规公网单包丢失由 QUIC 在 1 RTT（~1–15 ms）内重传补齐，被 40–60 ms 抖动缓冲完全吸收，几乎不触发丢包缺口；极少数严重卡顿/流重置欠载时，在 jitter buffer 输出侧做 **5–10 ms 线性淡出到静音 + 恢复后 5 ms 淡入交叉混合（soft-fade concealment）** 消除爆音，之后再正常喂下一真包。
     - 若坚持用 QUIC `DATAGRAM` 配 FFmpeg `libopusdec`，则必须接受**无真实 Opus PLC**（丢一个 20 ms 包 = 20 ms soft-fade 衰减/短静音，音乐持续声下人耳较易察觉）。
   - **路线 B（若明确需要 QUIC `DATAGRAM` + 真实 Opus 原生 PLC）**：
     - 绕开 FFmpeg `libopusdec`，直接链接标准 `libopus`（例如在 `miocube_ffmpeg_bridge.dll` 中静态链接 `libopus`，或随 `windows-media-runtime` 额外分发 `opus.dll`，或 Rust 侧引入 `audiopus_sys`）。直调 `opus_decode_float(dec, NULL, 0, pcm, 960, 0)` 即可精确按 20 ms 生成原生 CELT/SILK PLC 帧，彻底规避 FFmpeg API 限制。

---

## 4. QUIC 传输通道（`DATAGRAM` vs Priority-1 Stream）、抖动缓冲与时钟漂移

### 4.1 MioCube 现有共享成员 QUIC 连接结构（源码核对）

基于当前仓库源码：
- **`src/member_service.rs:36-53,136-152`**：
  - `MemberService::DesktopStream = 11` → `send_priority() == 2`（控制流：握手、离散输入、`Presented`、`RequestKeyframe`、`MediaReset`）
  - `MemberService::Ping | Terminal | DesktopInput | TerminalChannel` → `send_priority() == 1`
  - `MemberService::DesktopStreamMedia = 15` → `send_priority() == 0`（视频流：可按 `media_epoch` 独立重置，发送反压预算 `DEFAULT_BACKLOG_BUDGET = 200 ms`，见 `src/desktop_stream_experiment.rs:116`）
- **`src/native_member_services.rs:32-50,361-364,634-645`**：
  - 现有 2 字节 `DATAGRAM` 路由前缀：`DESKTOP_INPUT_DATAGRAM = *b"DI"` 与 `DESKTOP_STREAM_DATAGRAM = *b"DS"`（`src/desktop_stream_wire.rs` 定义 18 字节 `PointerDatagram`）。
  - `read_datagram()` 接收循环位于 `src/native_member_services.rs:636-644`，按前 2 字节分发；发送侧 `ServiceDatagramSender::send` 受连接当前 `max_datagram_size()` 约束（非零且需大于载荷长度）。

### 4.2 QUIC `DATAGRAM` vs 独立 Priority-1 Stream 对比

单个 20 ms 立体声 128 kbps Opus 帧净载荷仅约 **320 字节**（加上 12–16 字节音频包头 ≈ **336 字节**），远小于典型 QUIC `max_datagram_size`（~1150–1200 字节）。两种传输方案的关键权衡如下：

| 维度 | 方案 1：独立可重置 QUIC Stream（`MemberService::DesktopStreamAudio = 16`，`priority = 1`） | 方案 2：QUIC `DATAGRAM`（新前缀 `b"DA"` 或 `b"DS"` 子类型） |
|---|---|---|
| **与视频的隔离性** | 独立 QUIC 流 + 更高发送优先级（`1 > 0`），视频关键帧突发或 `MediaReset` **不会阻塞或重置音频流** | 完全独立于所有流，无任何流级阻塞 |
| **偶发单丢包（1–2%）表现** | QUIC 在 1 RTT 内自动重传；在 RTT ≤ 25 ms（局域网/同城专线）+ 40–60 ms 抖动缓冲下**零丢帧、零爆音**，与 FFmpeg `libopusdec`（无 PLC）天生互补 | 永不重传，零 HOL 延迟；但若走 FFmpeg `libopusdec` **无法触发 Opus PLC**，每次丢包只能做 20 ms 软淡出静音；**仅在接入原生 `libopus` PLC（路线 B）时才能发挥最佳听感** |
| **高 RTT（>50 ms）突发丢包** | 存在队头阻塞（HOL），需设音频发送反压预算（如 `120–150 ms`）超时即 `reset` 开新音频 epoch 流（类似视频 `MediaReset`） | 无 HOL 阻塞，过期包直接丢弃，延迟上界最硬 |
| **中继 / MTU 降级兼容** | 100% 适用于所有路径（直连 / Relay），无需探测 `max_datagram_size()` | 需检查 `max_datagram_size()` 并在不可用时回退流通道 |
| **实现改动面** | 在 `MemberService` 新增 tag `16`（`priority = 1`），复用现有 `MediaHeader` / 分帧模式，代码最对称 | 在 `native_member_services.rs:636-644` 增加 `b"DA"` 分发，另需补序列号乱序重组 + fallback 通道 |

- **工程建议**：
  - **若 v1 坚持零新增依赖（仅用 `avcodec-62.dll` + `swresample-6.dll`）**：优先选 **独立 `priority = 1` 可重置 QUIC 音频流（`MemberService::DesktopStreamAudio = 16`）**。原因：在 FFmpeg `libopusdec` 无法调原生 PLC 的客观约束下，priority-1 可重置流在局域网与良好公网上能做到真正零爆音，同时保持音频优先级严格高于视频（`1 > 0`）且与视频 `MediaReset` 解耦，发端 backlog 超 150 ms 时主动 reset 防止积压。
  - **若产品目标强要求弱网公网（高 RTT + 丢包）极致抗抖动**：选择 **`b"DA"` QUIC `DATAGRAM`（配流回退） + 直连原生 `libopus` 解码器**（启用 `opus_decode_float(..., NULL, 0, ...)` 原生 PLC）。

### 4.3 抖动缓冲、静音/DTX 策略与长会话时钟漂移补偿

1. **抖动缓冲（Jitter Buffer）边界**：
   - 帧时长：`20 ms`（960 样本/声道 @ 48 kHz）。
   - 起播水位（target fill）：**`40 ms`（2 帧）**（局域网默认），检测到抖动升高时自适应放宽到 **`60–100 ms`（3–5 帧）**，稳定后缓慢回落。
   - 硬上限（overrun trim）：**`160 ms`（8 帧）**。超出即丢弃最旧未播帧（配合 5 ms cross-fade），避免音频积压拖后音画同步。
   - 欠载保护（underrun）：绝不直接输出硬截断全零（产生“咔哒”声），对末尾 ~5 ms 样本线性淡出至 0，下一真帧到达时前 5 ms 淡入恢复。

2. **静音与 DTX 策略**：
   - 不建议在 FFmpeg `libopusenc` 上盲开原始 DTX（避免 1–2 字节 TOC-only 静音帧在流/分帧层产生歧义）。
   - **更简洁稳妥的做法**：
     - Host 在收到 `AUDCLNT_BUFFERFLAGS_SILENT` 时，若开启连续编码，Opus CVBR 会自然将立体声静音压到 **~3–6 kbps**（单包 <15 字节，可忽略）；或
     - 在连续静音超过一定时长（如 500 ms）后，协议包头置 `FLAG_SILENT` 停发 Opus 载荷（仅维持低频心跳或携带递增 `audio_seq` / `capture_us`），Viewer 识别 `FLAG_SILENT` 后直接向 WASAPI 写静音，避免把“宿主真静音”误判成网络丢包触发 PLC/报警。

3. **长会话时钟漂移补偿（绝不拖慢 0 ms 视频呈像）**：
   - **根因**：宿主机与观看端声卡晶振通常存在 **±20 ~ ±100 ppm** 频率偏差（每小时累计漂移 72–360 ms）。不做漂移补偿，长会话必然每隔几分钟到半小时出现周期性欠载咔哒声或延迟持续爬升。
   - **音画同步原则**：**视频侧保持当前 D3D11 Flip-Model `0 ms` 即来即呈像路径不动**（见 `docs/notes/2026-12-06-parsec-streaming-architecture.md` 与 `src/desktop_stream_experiment/windows_player.rs`），仅在音频消费侧追随实时到达流，使端到端音频延迟稳定锁定在 40–60 ms 区间（人耳对 ±45 ms 以内音画差几乎无感）。
   - **基于 `swresample-6.dll` 的无感平滑漂移补偿**（已从本仓库 `.artifacts/tools/ffmpeg/.../include/libswresample/swresample.h:51-72,361,471` 核实）：
     - Viewer 端创建一个 `48000 Hz f32 stereo -> 48000 Hz f32 stereo` 的 `SwrContext`，显式设置 `SWR_FLAG_RESAMPLE`（`av_opt_set_int(swr, "flags", SWR_FLAG_RESAMPLE, 0)`）。
     - 每 1–2 秒计算一次抖动缓冲水位的 EWMA（指数加权移动平均）偏差 `err_samples = ewma_fill - target_fill`。
     - 当 `|err_samples|` 超过死区（如 ±240 样本 = ±5 ms）时，调用 **`swr_set_compensation(swr, sample_delta, compensation_distance)`** 进行微幅变速重采样：
       - 将速率微调限幅在 **±0.1% ~ ±0.3%**（例如 `compensation_distance = 48000` 样本/1 秒，`|sample_delta| <= 48..144` 样本，对应 ±1000–3000 ppm，音高偏移 <0.05 半音，**人耳完全不可感知**）。
       - 当偏差回归死区时调用 `swr_set_compensation(swr, 0, 0)` 恢复 1:1 直通。
     - 仅在发生剧烈网络中断导致 `|err_samples| > 160 ms` 时，才执行硬跳变丢帧/补静音（附 5 ms 交叉淡化）。

---

## 5. MioCube 推荐代码落点、接口边界与待决策清单

### 5.1 仓库精确落点地图

| 模块 / 文件 | 现有职责 | 建议音频扩展职责 |
|---|---|---|
| `platform/windows-media/Cargo.toml:16-26` | `windows = "=0.62.2"`（当前仅 D3D11/DXGI/GDI/Window features） | 按需补充 `Win32_Media_Audio`、`Win32_Media_Audio_Endpoints`、`Win32_Media_KernelStreaming`、`Win32_Media_Multimedia`、`Win32_System_Com`、`Win32_System_Com_StructuredStorage`、`Win32_System_Threading`、`Win32_System_Variant`（MMCSS 可选 `Win32_System_Threading` / `avrt`） |
| `platform/windows-media/src/audio.rs`（新增） | — | 隔离纯 Windows WASAPI 原语：`WasapiLoopbackCapture`（Process Loopback 优先 + 默认端点降级）、`WasapiAudioPlayer`（Shared Event-Driven + `IMMNotificationClient` + `AUDCLNT_E_DEVICE_INVALIDATED` 热重建）、`HostAudioMuteGuard` + `AudioMuteRestoreStore`（持久化恢复） |
| `platform/windows-media/native/ffmpeg_bridge.{h,c}` & `scripts/build_windows_media_backend.py:18,83` | ABI v4 视频硬编硬解 + D3D11 Presenter | ABI 升级至 v5：新增 `mio_opus_encoder_*`、`mio_opus_decoder_*`、`mio_audio_resampler_*`（含 `swr_set_compensation`）；`build_windows_media_backend.py:83` 增加 `-lswresample`；`mio_ffmpeg_validate()` 增检 `swresample` 主版本与 LGPL |
| `src/member_service.rs:36-53,136-152` | 服务标签 `0..=15` 与发送优先级 | 若走流方案：新增 `DesktopStreamAudio = 16`（`send_priority() == 1`）；若走 `DATAGRAM`：在 `src/native_member_services.rs:32-50,636-644` 新增 `DESKTOP_STREAM_AUDIO_DATAGRAM = *b"DA"` 分发 |
| `src/desktop_stream_wire.rs:12-26,311-560` | `PROTOCOL_VERSION = 1`、`ClientHello`、`HostReady`、`StreamSettings`、`ViewerControl`、`HostControl` | 音频能力协商与运行时控制：音频开关、宿主机静音请求、音频状态/降级原因上报（注意与旧版兼容或显式升级 `PROTOCOL_VERSION` / 扩展字段） |
| `src/desktop_stream_experiment.rs`、`windows_capture_host.rs`、`windows_player.rs`、`windows_view.rs`、`viewer_overlay.rs`、`viewer_prefs.rs` | 3 通道会话状态机、采集宿主、观看端播放与覆盖控制条 | 增加独立音频任务生命周期（不耦合视频采集/渲染主循环）、抖动缓冲 + 时钟补偿调度、控制条静音/音量/宿主静音开关及 `ViewerPrefs` 持久化 |
| `platform/nsh-onboarding/src/desktop_stream.rs` | NSH 桌面宿主集成入口与异常恢复钩子 | 启动时调用 `recover_host_audio_mute()`（与现有 `recover_display_modes()` 对齐） |

### 5.2 关键风险与待确认/待真机验证清单

1. **【真机必验】宿主静音 + Process Loopback 组合**：在 `main` 与 `laptop` 两台目标 Windows 宿主机上，验证 `IAudioEndpointVolume::SetMute(TRUE)` + `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`（`EXCLUDE_TARGET_PROCESS_TREE`）能否稳定做到“宿主扬声器完全静音 + 采集端持续获得正常音量 PCM”。若特定声卡/驱动下仍被静音，需提前明确产品降级策略（提示用户安装虚拟声卡或仅支持“双方同响”）。
2. **【架构决策】FFmpeg `libopusdec`（Priority-1 流，零新依赖）vs 原生 `libopus`（`DATAGRAM` + 真 PLC）**：鉴于本次证实 FFmpeg `avcodec-62.dll` 无法触发 Opus PLC 且未导出 `opus_*` 符号，建议在正式写 Spec 前二选一拍板。
3. **【协议决策】`ClientHello` / `StreamSettings` 音频字段与 `PROTOCOL_VERSION`**：确认音频协商是作为 `PROTOCOL_VERSION = 2` 还是向后兼容扩展字段；以及音频通道在无声卡/无权限/启动失败时的状态回传格式。
4. **【边界验收】必测异常场景**：
   - 无音频输出设备的无头机（验证不阻断视频流，并给出清晰状态提示）；
   - 通话中途插拔耳机/切换 Windows 默认播放设备（宿主端与观看端双向热恢复）；
   - 宿主静音开启状态下强杀宿主进程后重启（验证 `AudioMuteRestoreStore` 自动解除静音）；
   - 连续 30–60 分钟播放音乐/视频（验证 `swr_set_compensation` 无音画漂移、无周期爆音）。

---

## 6. 一手参考资料索引

- **Microsoft Learn (Win32 Core Audio / WASAPI)**:
  - `ActivateAudioInterfaceAsync`: `https://learn.microsoft.com/en-us/windows/win32/api/mmdeviceapi/nf-mmdeviceapi-activateaudiointerfaceasync`
  - `AUDIOCLIENT_ACTIVATION_PARAMS`: `https://learn.microsoft.com/en-us/windows/win32/api/audioclientactivationparams/ns-audioclientactivationparams-audioclient_activation_params`
  - `PROCESS_LOOPBACK_MODE`: `https://learn.microsoft.com/en-us/windows/win32/api/audioclientactivationparams/ne-audioclientactivationparams-process_loopback_mode`
  - `IAudioClient3::InitializeSharedAudioStream`: `https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudioclient3-initializesharedaudiostream`
  - `Loopback Recording` & `_AUDCLNT_BUFFERFLAGS` (`AUDCLNT_BUFFERFLAGS_SILENT`): `https://learn.microsoft.com/en-us/windows/win32/coreaudio/loopback-recording`
  - `Recovering from an Invalid-Device Error` (`AUDCLNT_E_DEVICE_INVALIDATED`) & `IMMNotificationClient::OnDefaultDeviceChanged`: `https://learn.microsoft.com/en-us/windows/win32/coreaudio/recovering-from-an-invalid-device-error`
  - `IAudioEndpointVolume::SetMute`: `https://learn.microsoft.com/en-us/windows/win32/api/endpointvolume/nf-endpointvolume-iaudioendpointvolume-setmute`
- **官方示例与主流开源项目一手源码 / Issue**:
  - Microsoft `Windows-classic-samples` `ApplicationLoopback`: `https://github.com/microsoft/Windows-classic-samples/tree/main/Samples/ApplicationLoopback`（含 Issues `#196`, `#343`, `#414` 及 PR `#330`）
  - Chromium Windows WASAPI Process Loopback: `media/audio/win/audio_low_latency_input_win.cc` (`https://chromium.googlesource.com/chromium/src/+/main/media/audio/win/audio_low_latency_input_win.cc`)
  - OBS Studio `win-wasapi` Application Audio Capture（含 GitHub Issues `#7922`, `#8064`, `#10932`）
  - LizardByte Sunshine Windows Audio / `virtual_sink` 文档：`https://docs.lizardbyte.dev/projects/sunshine/latest/md_docs_2configuration.html`
- **Opus / FFmpeg 一手规范与本仓库锁定 SDK**:
  - RFC 6716 (Definition of the Opus Audio Codec): `https://www.rfc-editor.org/rfc/rfc6716`
  - FFmpeg `libavcodec/libopusdec.c` / `libavcodec/libopusenc.c` / `libavcodec/decode.c`
  - 本仓库锁定头文件与二进制：
    - `.artifacts/tools/ffmpeg/n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1/receipt.json`
    - `.artifacts/tools/ffmpeg/n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1/include/libavcodec/avcodec.h:1036-1063,2344-2364`
    - `.artifacts/tools/ffmpeg/n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1/include/libavutil/channel_layout.h:324-395`
    - `.artifacts/tools/ffmpeg/n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1/include/libswresample/swresample.h:51-72,143,361,432-471`
    - `.artifacts/tools/ffmpeg/n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1/bin/avcodec-62.dll`
- **MioCube 现网源码参考**:
  - `scripts/build_windows_media_backend.py:18,73-86`
  - `platform/windows-media/Cargo.toml:16-26`
  - `platform/windows-media/native/ffmpeg_bridge.c:221-237`
  - `platform/windows-media/src/display_mode.rs`
  - `src/member_service.rs:36-53,136-152`
  - `src/native_member_services.rs:32-50,361-364,634-645`
  - `src/desktop_stream_wire.rs:12-26,311-560`
  - `src/desktop_stream_experiment.rs:1-120`
