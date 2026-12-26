# ADR-0027：Windows 对齐 Parsec 的四通道低延迟串流、D3D11 零拷贝与无驱音频管线

Status: accepted
Date: 2026-12-06（2026-12-11、2026-12-25 纠偏与精炼）

## 背景与问题（Context）

在 [ADR-0025](0025-desktop-stream-session-and-input-arbitration.md) 确定复用共享成员 QUIC 实时流后，Windows 端仍需解决高帧率与低延迟并发的端到端工程瓶颈：CPU 像素回读与 GDI 绘制吞噬带宽和延迟、定时抓屏易产生 DWM 相位滑移折半帧率、默认 2 秒编码 VBV 放大突发排队、音画共享单流会相互拖累，以及传统采集系统音频往往要求安装虚拟声卡驱动。

## 决策（Decision）

1. **四通道严格优先级分轨（`3 / 2 / 1` 高于批量业务 `0`）**：在共享 QUIC 上拆分为双向控制流（`priority = 3`）、无排队鼠标移动 `DATAGRAM`（不支持时回退控制流）、独立可瞬切 Opus 音频流（`priority = 2`）与独立可瞬切硬件视频流（`priority = 1`）。音视频各自拥有独立 `EpochScope`（Windows 服务侧由 [`media_mux`](../../src/windows_service/media_mux.rs) 隔离），音频积压或视频重置互不拆毁对方；不强求音频走无重传 `DATAGRAM`（规避仓库内置 FFmpeg `libopusdec` 无原生 PLC 暴露的限制），而以高于视频的可靠可瞬切流配合自适应抖动缓冲与微幅重采样时钟补偿吸收偶发丢包。
2. **DWM 原生节拍采集 + GPU 快照 + 紧缩 VBV 码控**：未开恒定帧率且目标帧率不低于屏幕原生刷新率时，由 DWM VBlank 直接驱动 DXGI 采集，消除定时器相位滑移导致的 `60→30` 折半；同时维护零 CPU 拷贝的 GPU 最新帧快照，既保障静止桌面遭遇 PLI 时的瞬时 IDR 恢复，又支撑可选的恒定帧率热切。三厂商硬编（NVENC / QSV / AMF）统一收紧 VBV、采用长 GOP 与按需 IDR；自动码率按感知画质预算封顶而非盲目填满链路。
3. **观看端纯 D3D11 零拷贝 Flip-Model + 独立悬浮叠层**：同设备直通 `ID3D11VideoProcessorBlt` 与 `FLIP_DISCARD` 交换链，主视频窗口不设 `WS_EX_LAYERED` 以满足 Windows Independent Flip 条件；悬浮控制条走独立 owned 透明叠层窗口，硬件光标直接以本地 `HCURSOR` 零回弹绘制，并提供带本地 `Ctrl+Alt+~` 逃生热键的可选 Immersive 系统键透传。
4. **无驱系统音频与统一减法授权**：Windows Build 20348+ 优先采用 WASAPI Process Loopback（排除自身进程树）在扬声器静音上游采集系统音频并持久化静音／显示模式崩溃恢复点（旧版回退传统 Loopback 且禁用自动静音）。宿主机授权直接接入 [ADR-0038](0038-scoped-invitations-guests-and-subtractive-service-acl.md) 的减法 ACL（总开关开启默认写入 `members: true`、支持按设备排除，彻底替代早期“成员白名单默认拒绝”写法）；测试夹具严格收口在 `rtc-probe` 与 `test`／`miocube-test-hooks` 门控之下。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：端到端交互延迟、静止零编码功耗与多屏／无驱静音体验对齐成熟商业远控，同时零新增虚拟声卡驱动与第三方传输栈。
- **代价**：需针对 NVENC／QSV／AMF 差异分别处理原地热改码率与轻量重建；无物理显示器的 IddCx 虚拟屏驱动、麦克风回传与 3D 相对锁鼠明确留作后续议题。
- **调研依据**：[Parsec 对齐串流架构调研](../research/2026-12-06-parsec-streaming-architecture.md) · [Windows 系统音频回环一手调研](../research/2026-12-07-windows-stream-audio-research.md)。

## 现行规范（Owning Specs）

- [桌面串流与窗口远控](../specs/services/stream.md)
- [服务访问、单一 ACL 与限时来宾](../specs/identity/access.md)
- [NSH 客户端与平台宿主](../specs/client/hosts.md)
