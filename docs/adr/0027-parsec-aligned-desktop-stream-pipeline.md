# ADR-0027：Windows 对齐 Parsec 的四通道低延迟串流、D3D11 零拷贝与无驱音频管线

Status: accepted
Date: 2026-12-25

## 背景与问题（Context）

在 [ADR-0025](0025-desktop-stream-session-and-input-arbitration.md) 确定复用共享成员 QUIC 实时流后，Windows 端仍需解决高帧率与低延迟并发的端到端工程瓶颈：CPU 像素回读与 GDI 绘制吞噬带宽与延迟、定时器抓屏易产生 DWM 相位滑移导致帧率折半、宽松的默认编码 VBV 会放大突发排队、音画共流会相互拖累，而传统系统音频采集往往强求安装虚拟声卡驱动。

## 决策（Decision）

1. **四通道严格优先级分轨（`3 / 2 / 1` 高于常规批量业务 `0`）**：在共享 QUIC 上拆分为双向控制流（`priority = 3`）、无排队鼠标移动 `DATAGRAM`（不支持时回退控制流）、独立可瞬切 Opus 音频流（`priority = 2`）与独立可瞬切硬件视频流（`priority = 1`）。音视频各自拥有独立 `EpochScope`，音频积压或视频重置互不拆毁对方；以高于视频的可靠可瞬切音频流配合自适应抖动缓冲与微幅重采样吸收偶发丢包。
2. **DWM 原生节拍采集 + GPU 最新帧快照 + 紧缩 VBV 码控**：未开恒定帧率且目标帧率不低于屏幕原生刷新率时，由 DWM VBlank 直接驱动 DXGI 采集以消除 `60→30` 相位折半；维护零 CPU 拷贝的 GPU 最新帧快照以支撑静止桌面瞬时 IDR 恢复与恒定帧率热切；三厂商硬编（NVENC / QSV / AMF）统一收紧 VBV、长 GOP 与按需 IDR，自动码率按感知画质预算封顶。
3. **观看端纯 D3D11 零拷贝 Flip-Model + 独立悬浮叠层**：同设备直通 `ID3D11VideoProcessorBlt` 与 `FLIP_DISCARD` 交换链，主视频窗口不设 `WS_EX_LAYERED` 以满足 Windows Independent Flip 条件；悬浮控制条走独立 owned 透明叠层窗口，硬件光标采用本地 `HCURSOR` 零回弹绘制，并提供带本地 `Ctrl+Alt+~` 逃生热键的可选沉浸系统键透传。
4. **无驱系统音频与统一减法授权**：Windows Build 20348+ 优先采用 WASAPI Process Loopback（排除自身进程树）在扬声器静音上游采集系统音频并持久化静音／显示模式崩溃恢复点（旧版回退传统 Loopback 且禁用自动静音）；宿主机访问控制统一接入 [ADR-0038](0038-scoped-invitations-guests-and-subtractive-service-acl.md) 的正式成员减法 ACL。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：端到端交互延迟、静止桌面零编码功耗与多屏／无驱静音体验对齐成熟商业远控，同时零新增虚拟声卡驱动与第三方传输栈。
- **代价**：需针对 NVENC／QSV／AMF 差异分别维护原地热改码率与轻量重建；无物理显示器的虚拟屏驱动、麦克风回传与 3D 相对锁鼠留作后续独立议题。
- **调研依据**：[Parsec 对齐串流架构调研](../research/2026-12-06-parsec-streaming-architecture.md) · [Windows 系统音频回环一手调研](../research/2026-12-07-windows-stream-audio-research.md)。
