# MioCube Windows 串流原型：流水账与接续备忘

验收依据：[RustDesk 媒体抽取与 Windows 三编码器串流](../../notes/2026-12-01-windows-streaming-goal.md)。周额度内执行，不使用点数。每次得到新结果、确认阻塞或交接时，追加流水账并同步更新接续备忘。原始产物归入 `.artifacts/runs/windows-streaming/`；本页记录实际入口与证据索引。

## 当前状态

**2026-12-02：LAPTOP 的真实桌面近端验证 3/3 通过，Windows 双机验收待开始。** RustDesk 抽取层在专用前台桌面上经 DXGI 采集，AV1、H.264、HEVC 各硬编 60 包、硬解 60 帧；编码与解码都使用 AMD Radeon 780M（LUID 66599，驱动 32.0.11039.6002），无软件回退。独立读取器从三份码流各解出 60 帧，首帧确认是同一专用场景。[运行回执](../../../.artifacts/runs/windows-streaming/20261202-desktop-codec-near-03/remote/result.json) · [独立解码结果](../../../.artifacts/runs/windows-streaming/20261202-desktop-codec-near-03/independent/summary.json) · [首帧对照](../../../.artifacts/runs/windows-streaming/20261202-desktop-codec-near-03/independent/first-frame-review.png)

修复 Windows DPI 尺寸与指针坐标后，部署候选已重新构建。[Windows x64 部署包](../../../.artifacts/runs/20261202-windows-stream-cli-build-02/miopunch-windows-stream.zip)配套[固定硬件桥运行时](../../../.artifacts/runs/windows-streaming/20261202-ffmpeg-bridge-build-01/runtime/)。另有 [Linux Native 成员测试](../../../.artifacts/runs/windows-streaming/native-member-transport/runtime.log)通过：未经授权不能开流，签名撤权关闭正在使用的流，同一成员会话的 Ping 仍通。

**接续条件：** 恢复 `u22sz` 的既有 SSH 入口（上次返回 `Session open refused by peer`），或指定并授权另一台可用的 Windows。然后用同一候选验证两台已准入 Windows 的远端呈现和实际键鼠，并逐项确认 1080p SDR、目标 60 FPS、连续 10 分钟实际呈现至少 30 FPS、限速、断网 3 秒后恢复可达起 3 秒内显示当前画面，以及撤权、退出与输入释放。近端结果不计入这些双机验收。

## 接续备忘

- 主线：抽取 RustDesk Windows 采集、编解码与必要调度；FFmpeg 仅作抽取后端的底层依赖。实验通过现有成员 QUIC 和服务授权，在两台 Windows 上显示真实桌面并回传基础键鼠。
- H.264、HEVC、AV1 三项均须实际硬编＋硬解。优先证明 AV1；任何软件回退、单编码器结果、未运行代码均不计通过。各项完整门槛见计划。
- LAPTOP 的 AMD AV1 后端已显式选择 1080p 对齐模式：输入与有效画面为 1920×1080，码流和解码图像为 1920×1082，底部两行是填充；D3D11 纹理实际分配为 1920×1152。观看端按有效画面边界裁去填充，实际呈现还须双机验证。
- `hwcodec` 固定版本的许可未确认，[上游许可询问](https://github.com/rustdesk-org/hwcodec/issues/10)没有可用授权答复。按用户批准的路线保留 RustDesk `scrap` 抽取层，未引入该 `hwcodec` 源码，只在抽取层内用 FFmpeg 公共 API 实现硬件后端。
- 本轮共享 Cargo 缓存上限已获批临时调为 110 GiB（获批时 102.84 GiB）。仅相关命令使用此上限，完整构建走共享锁，并与同工作区的网络资格实测错开。
- NSH 和桌面宿主的独立锁已同步新媒体依赖，两者 Windows 目标的离线 `--locked` 元数据解析通过；这不是宿主编译结果。
- LAPTOP 的专用全屏测试结束，交互桌面已释放。

## 流水账

| 日期 | 已发生的事项 |
| --- | --- |
| 2026-12-01 | Goal 启动，确认现有计划和工作区基线 `43d969c8`。按计划并行开展 RustDesk 媒体抽取、上游许可证据核对；开始确认 Windows 实机与成员服务入口。 |
| 2026-12-01 | Windows 只读盘点：LAPTOP 构建号 26100，物理 GPU 为 AMD Radeon 780M Graphics（驱动 32.0.11039.6002），另有 Parsec 虚拟显示器，不能将后者当作硬件后端。`u22sz` 的既有 SSH 跳转返回 `Session open refused by peer`。原始输出：`.artifacts/runs/windows-streaming/20261201T150819Z-hardware-inventory/gpu-inventory.json`。此盘点不是编解码实测。 |
| 2026-12-01 | LAPTOP 实机能力诊断：Radeon 780M（`0x1002:0x1900`）、AMF 1.4.34.0。H.264、HEVC、AV1 各用 4 张 256×256 DX11 生成帧产出 4 个编码包，再各硬解回 4 张属于同一物理设备的 D3D11 纹理。读回仅用于比对亮度。这证明本机硬件运行时可用，不是 RustDesk 抽取层或真实桌面验收。原始结果：`.artifacts/runs/windows-streaming/20261201-amf-d3d11-probe/attempt-02/remote/result.json`。 |
| 2026-12-01 | 已落地 RustDesk DXGI/D3D11 采集与编码包适配，来源见 [`platform/windows-media/UPSTREAM.md`](../../../platform/windows-media/UPSTREAM.md)；Cargo 离线解析通过，只新增媒体 crate，未更换锁定第三方版本。已接线实验成员业务类型、视频帧边界、服务规则、撤权关闭及 Windows 基础输入释放。首次测试被缓存上限拦在编译前，回执 `.artifacts/runs/windows-streaming/wire-unit/receipt.json`。 |
| 2026-12-01 | 保存逐文件、历史和来源证据到 `.artifacts/runs/windows-streaming/20261201-source-provenance/`。媒体抽取增加 RustDesk 码率曲线和精确 LUID／codec 选择逻辑。Win32 接收窗和播放入口已加入源码：一帧等待队列、最多四帧未呈现；绘制反馈超时收回本次会话，重开必须从带初始化头的随机访问单元开始。尚无编译或运行证据。 |
| 2026-12-01 | 源码已接入同一窗口的重连：无视频更新时以媒体心跳区分静态画面与中断；旧流到期清空本地帧和输入，新的流与解码器只在真实呈现新画面后恢复输入。对端明确拒绝或撤权时退出，不自动尝试恢复授权。成员双节点测试补上占用和拒绝原因断言，尚待运行。 |
| 2026-12-01 | 独立 WPF 发送端测试应用已在 LAPTOP 用 Windows PowerShell 编译。它用真实渲染回调更新窗口，只在自己的窗口记录带试验标记的 F9、Shift、左键和滚轮；未启动窗口、读屏或注入输入。编译及清理回执：`.artifacts/runs/windows-streaming/20261201-wpf-fixture-compile/`。 |
| 2026-12-01 | 现有原生构建脚本已纳入媒体 crate 的源码及独立采集入口，可复用 Windows 编译器和共享缓存构建并固定 `capture_probe.exe`；入口与命令见 [独立采集诊断](../../../platform/windows-media/UPSTREAM.md#build-and-independent-readback)。收图后立即向 Win32 队列发出合并通知，不再用 16 ms 计时器驱动播放；仍待 Windows 真机测量。 |
| 2026-12-01 | 接收侧源码增加显式启用的码流样本和本机解码、呈现时间线。独立读取器用 LAPTOP 之前的三份硬编生成帧样本验证了三种 codec、首个关键帧和 256×256 尺寸，拒绝错标 codec、截断和缺首关键帧三项负例。回执：`.artifacts/runs/windows-streaming/20261201-independent-sample-reader-diagnostic/`。Rust 收图采样仍未编译、未从真实桌面运行。 |
| 2026-12-01 | LAPTOP 的 1920×1080 生成帧诊断：H.264、HEVC 直接得到硬件帧；AV1 默认对齐模式在 encoder 初始化时返回 `AMF_NOT_SUPPORTED`，0 帧。按 [AMD 的 AV1 对齐说明](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/wiki/AMF-Encoder-Settings-and-Tuning-in-FFmpeg#-align) 设置 1080p 模式后，三项各硬编 4 包、硬解 4 帧至同一 Radeon 设备；独立阅读器确认 AV1 码流 1920×1082，另两项为 1920×1080。AV1 的 1080 行内容最大亮度 MAE 1.004（0–255），底部填充两行平均亮度 4.85–5.16。原失败与修正回执分别在 `.artifacts/runs/windows-streaming/20261201-amf-d3d11-1080p*/`；60 FPS 是编码器配置，未测持续吞吐。 |
| 2026-12-01 | 成员实验流使用 tag 11；已核对发送与分类共用该枚举，避开文件配对流的 tag 10。保留现有成员 ALPN 和单独的媒体流语义。 |
| 2026-12-01 | 发送端源码增加采集卡 LUID、采集调用、编码调用和单帧排队时间线。十分钟判读脚本按帧关联两端证据，量化呈现、编码负载和各段延时；检查证明恰满 600 秒的 30 FPS 样例通过，短场次、错配与截断被拒绝。这是统计逻辑检查，没有新的 Windows 串流实测。 |
| 2026-12-01 | 同用 LAPTOP 的 Windows 界面测试确认设备当前锁屏（LogonUI），已向用户请求解锁。此前的无界面硬件诊断仍有效；未启动串流窗口。 |
| 2026-12-02 | 文件配对基线 `c4a6f13d` 已进入本地 `master`。核对当前源码：共享成员 ALPN 为 `/8`，文件配对使用 tag 10，独立桌面实验使用 tag 11；原生接收与撤权入口仍在当前工作区。此接续核对不等于 Rust 构建或运行验收。 |
| 2026-12-02 | 接续基线 `4085aabc` 改为先读成员流标签、再认领逻辑业务。源码确认桌面实验仍在普通流分支认领一次并分发至串流接收端，没有接入文件的配对路径；这条接线待同一候选的成员测试运行。 |
| 2026-12-02 | 文件任务持久化基线 `08dfc782` 已合入。源码确认原生节点改用 `NativeFiles::open` 后仍初始化桌面实验并清除上次声明；媒体流 tag 保持 11。 |
| 2026-12-02 | 基线更新至 `cbf20b38`。原生节点先载入服务，再将来宾邀请 ID 传给 `NativeFiles::open`；桌面实验仍在之后初始化并清除旧声明。按此基线接续验证。 |
| 2026-12-02 | 共享成员单端重开修复 `919047e8` 已合入。桌面实验的新开流仍走 `connect_service → connect_member → reuse_until`；重连不读取诊断用的旧连接指针。串流现场尚未验证。 |
| 2026-12-02 | 用户已告知 LAPTOP 解锁，交互桌面暂由文件协作验收独占。串流运行应等该窗口释放，并在启动前重新确认桌面可用。 |
| 2026-12-02 | 文件协作已释放 LAPTOP 的交互桌面。本轮尚未启动串流窗口；后端与构建许可仍待确认，届时再检查桌面是否可用。 |
| 2026-12-02 | 联合 Linux Native 构建发现发送与控制循环的返回类型推导错误；改为任一循环结束即关闭流后，实际联合构建通过。固定件：`.artifacts/runs/check-builds/6-1796155654818306777/1/miopunch-client`。Windows 专属代码和成员串流行为此次未验。 |
| 2026-12-02 | 后端边界和 110 GiB 临时缓存上限已获批。独立宿主锁只补入媒体 crate；Windows `--locked` 解析通过。Windows 实验入口按单一指定观看端启用已有签名服务规则，支持在发送端撤权并保留节点，待与硬件后端共同构建、运行。 |
| 2026-12-02 | 用当前 Native 候选实际运行了两个已准入节点的成员串流回归：默认关闭、启用后拒绝未获权成员、指定成员可收帧／回传动作、拒绝抢占、签名撤权关闭正在使用的流后 Ping 仍通，1 项通过。编译和实测在 `.artifacts/runs/windows-streaming/native-member-transport/`；该场仅验证成员线路及权限，未调用 Windows 编解码。 |
| 2026-12-02 | LAPTOP 当前交互会话已通过只读预检（Explorer 会话 1，无锁屏会话）；PowerShell 性能采样脚本解析通过，WDDM GPU 引擎计数器可用。实测前仍须将专用场景放到前台。预检：`.artifacts/runs/windows-streaming/laptop-observer-validation/`。 |
| 2026-12-02 | 同进程硬件桥已用固定 Windows 工具链编译：FFmpeg `n8.1.3-1018-g945159fc5b` LGPL 共享版本，桥接 DLL 和依赖在 `.artifacts/runs/windows-streaming/20261202-ffmpeg-bridge-build-01/runtime/`。Arc 共享只读 DLL API；编解码实例仍由创建它的线程拥有。Rust 抽取层真实桌面测试和 Windows 命令宿主尚待编译与运行。 |
| 2026-12-02 | Windows 窄版 `desktop_codec_probe.exe` 和完整 `miopunch-windows-stream.exe` 均已通过 x86-64 Windows 构建。既有编译容器只在同一共享租约中、配置完全匹配时复用。命令宿主以 23 MiB 的部署 ZIP 固定，未上调独立制品库的上限。构建回执归档在 `.artifacts/runs/windows-streaming/20261202-*-build-0*/build.json`。 |
| 2026-12-02 | 抽取层本地参数、LUID 选择和包边界检查 6 项通过。两个隔离测试节点已通过实际准入和双向 Ping，尚未部署到 Windows。LAPTOP 近端场景在权限审查阶段被拒绝，未上传、启动窗口或采集；回执 `.artifacts/runs/windows-streaming/20261202-desktop-codec-near-01/permission.json`。 |
| 2026-12-02 | 用户明确授权后，LAPTOP 在专用前台场景完成第一次真实 AV1 启动：`av1_amf` 和 `av1/d3d11va` 都在 Radeon 780M（LUID 66599）打开。DXGI 桌面坐标报告 DPI 虚拟尺寸 1365×853，实际纹理为 3072×1920；采集在第一帧因尺寸不匹配停止，未产出编码包。窗口和任务已退出。回执 `.artifacts/runs/windows-streaming/20261202-desktop-codec-near-02/`。 |
| 2026-12-02 | 采集改用 DXGI 复制模式的物理尺寸，发送端指针也改用已有的 DPI 感知显示器边界。原专用屏幕复验通过：AV1、H.264、HEVC 各捕获 60 帧、输出 60 个硬编包、硬解 60 张 D3D11/NV12 帧，序号与 PTS 一致；AMD Radeon 780M（LUID 66599，驱动 32.0.11039.6002）。独立解析三份完整码流各解出 60 帧，首帧确认同一专用场景。AV1 码流 1920×1082，另两项为 1920×1080。传回的 BMP 不完整，首帧预览由完整码流独立解码所得。原始及独立证据：`.artifacts/runs/windows-streaming/20261202-desktop-codec-near-03/`；新 Windows 命令宿主通过编译，仍待双机运行和指针实测。 |

## 验收证据

| 项目 | 当前状态 |
| --- | --- |
| RustDesk 媒体模块抽取 | LAPTOP 专用桌面实跑通过：DXGI 采集、RustDesk 参数和包映射、同进程 FFmpeg 硬件桥均在实际链路中使用。 |
| H.264、HEVC、AV1 硬编＋硬解 | LAPTOP 单机真实桌面近端每项 60 帧通过，独立码流确认 codec 和尺寸。不同 Windows 设备之间仍未验收。 |
| 双机呈现、键鼠、持续运行、限速、断线、撤权和退出 | `tests/windows_stream_member_experiment.rs` 已通过真实 Native 成员连接与撤权；Windows 双机、画面和实际输入仍未实测。 |

独立硬件诊断重跑：`rtk proxy python3 scripts/windows_media_hardware_probe.py .artifacts/runs/windows-streaming/<run-id>`。回收的三份样本又分别用本机独立解码器读出 4 帧；见原始目录的 `independent-sample-validation.json`。
命令加 `--1080p` 可重跑 1920×1080 生成帧诊断。

发送端测试窗口：将 [PowerShell 入口](../../../scripts/windows_stream_fixture.ps1) 和 [C# 场景](../../../scripts/windows_stream_fixture.cs) 放在同一目录，在明确用于本轮测试的 Windows 交互桌面运行 `powershell.exe -NoProfile -STA -File .\windows_stream_fixture.ps1 -Log .\scene.jsonl`。日志须使用新文件；本地 Esc 关闭场景。画面中的时间为发送端单机单调时间，不能直接与另一台电脑的时间戳相减。

### Windows 实验入口

解压固定的 `.artifacts/runs/20261202-windows-stream-cli-build-02/miopunch-windows-stream.zip`，并把同版的 `.artifacts/runs/windows-streaming/20261202-ffmpeg-bridge-build-01/runtime/` 作为 Windows 本地的 `runtime` 目录。组合入口包含物理坐标修复，已编译，仍需双机运行验证。

在两台 Windows 上用现有 `miopunch-client` 创建并准入专用测试节点。先保存观看端 `ready` 输出中 `address` 字段的 JSON 对象，交给发送端（发送端只用其中的成员 ID）。正常停止两端的节点命令宿主，实验入口会接管同一节点目录及宿主租约。启动发送端后，从它**这次**的 `ready` 输出保存 `address` 对象用于观看；重开节点可能更换地址，不用旧发送端口。

```powershell
# 发送端：只允许 viewer-address.json 中列出的已准入节点
.\miopunch-windows-stream.exe serve .\sender-node .\runtime .\viewer-address.json .\sender-evidence
# 接收端：按同一流程分别检查 av1、hevc、h264
.\miopunch-windows-stream.exe watch .\viewer-node .\runtime .\sender-address.json av1 .\viewer-evidence
```

`runtime` 是固定的 FFmpeg 共享运行时和抽取层桥接 DLL。证据目录参数可省略；给出时必须是新目录，接收端会保存测试画面的短码流。发送端就绪后可在它自己的控制台输入 `revoke` 撤销观看权限（节点仍运行），或输入 `stop` 关闭本次服务并退出节点。观看端关闭自己的窗口即可退出。

持续运行时，在两端分别运行 [Windows 性能采样](../../../scripts/windows_stream_observe.ps1)，传入本场串流进程的 PID 和一个新日志路径。它按秒记录进程 CPU 核数及各 WDDM GPU 引擎的利用率；引擎值不相加，缺失计数器须单独披露。

### 独立检查接收端码流

只有明确指定新的证据目录时，观看入口才保存画面：每次换流在自己的 `attempt-*` 目录保存接收的前 90 个访问单元（最多 8 MiB）及包长度。只在专用测试桌面启用。结束播放后，用辅助电脑上现有的 FFmpeg 5.1 库（libavcodec ABI 59、libavutil ABI 57）检查实际接收的样本：

```sh
rtk proxy python3 scripts/check_windows_stream_sample.py <证据目录>/attempt-0001 --codec av1
```

使用当次请求的 `h264`、`hevc` 或 `av1`。检查默认要求 1920×1080，至少独立解出 30 帧，并确认解出的第一帧是来自样本首个访问单元的关键帧。该检查证明码流身份及可独立起播；Windows 硬解仍须核对真实 D3D11 硬件帧。
已明确使用 AMD 1080p 对齐模式的 AV1 样本用 `--height 1082` 检查**码流**，并另外核对接收窗实际显示裁去底部两行后的 1920×1080。

`decoded.json` 记录每个访问单元的完整到达时间、解码调用耗时、输出帧数和编解码负载字节数；`painted.json` 只记录 Win32 绘制提交成功的不同帧。用同一轮接收端时钟比较接收到绘制的耗时、呈现帧率和换流间隔。若时间线标为 `truncated`，不得据此证明完整持续运行。

### 核对一个连续十分钟的场次

结束播放后，将同一场的发送端 `captured.json`、`queued.json` 与接收端 `decoded.json`、`painted.json` 保留在各自的尝试目录下，再运行：

```sh
rtk proxy python3 scripts/check_windows_stream_run.py <接收端尝试目录> <发送端尝试目录>
```

脚本要求同一次尝试从第一帧起已实际呈现满 600 秒，不拼接重连前后的帧。报告平均呈现帧率、每秒帧数、编码负载码率和各段的 p95；收到至绘制耗时用同一接收端时钟计算，不包含网络传输。仍需独立确认动态画面真实可见、硬件编解码身份、CPU／GPU、限速、断线恢复和输入。
