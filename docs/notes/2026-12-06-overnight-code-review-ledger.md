# 2026-12-06～2026-12-07 分模块深度代码审查与修复总台账

- **审查范围**：基于 `HEAD`（`8e61f48b` 起步，滚动推进至 `8c7b8eaa`），将 MioCube 近期大改及对 `vendor/noq-proto`、`vendor/noq`、`vendor/iroh`、`vendor/netwatch`、`src/`、`platform/` 的改造细拆为 **12 个精确切片**（每片 3～8 个高内聚文件）。
- **执行流程**：每片严格执行「**Codex `gpt-6.2-sol`（`high` + `fast`）只读深审 → 独立二次逐行核验去伪（区分 `CONFIRMED-FIX` / `DESIGN-HOLD` / `FALSE-POSITIVE`）→ `Gemini 4 Neon (High)` 批量修复 + 回归测试 + 7 项 `gate --with-windows` → 跨族 diff 复审（收掉二次发现的边界缺陷）→ 分批提交本地 `master`**」。
- **产物与基线**：共落地 **7 个高质量修复提交**（含桌面串流 FPS/恒定帧率与 5 大代码质量批次，共关闭 **70+ 项经二次核验的真实 P0/P1/P2 缺陷** + **19 项跨族 diff 复审拦截的边界缺陷**），全部未推送远端。

---

## 一、已完成并提交的修复批次一览

| 提交 | 覆盖切片 | 核心修复摘要 | 门禁与复审 |
|---|---|---|---|
| `4b858ac5` | **0A · 桌面串流 FPS** | GPU 恒定帧率开关、消除 DWM VBlank 双重等待、独立 `DecodeMailbox` 解耦光标队列、放宽单包丢包率控、修复串流 3 P0（静态屏复位死锁、首帧撤权竞态、`luid_to_i64` 符号移位 C UB）+ FPS-P1（#5/#6/#7），FFmpeg 桥升级 ABI v4 | Claude Sonnet 5.5 0-blocker PASS；7/7 `gate --with-windows` |
| `e8644c4f` | **0B · 桌面串流剩余 P1** | `PendingReset.epoch`、D3D11 设备丢失（`DXGI_ERROR_DEVICE_REMOVED/RESET`）重建、`window_focused`/`pointer_over_viewport` 光标门控、`stream_generation`、多显拓扑重配守卫、`display_mode` 启动回填 | Claude Sonnet 5.5 0-blocker PASS；7/7 `gate --with-windows` |
| `a6ca84de` | **Batch 1 · 1A/1B + 2A + 2B**（12 项） | `noq-proto`：跨 IP 迁移保留 `PATH_STATUS` 序号、独立地址族乱序 `ReachOut` 启动重试定时器、`on_mtu_update` 避免双倍消费 `newly_acked`、`Controller::on_packet_discarded` 防 BBR 队头堵塞；`iroh`：动态 `insert/remove_relay` 同步隐式 QAD、`update_probe_permit` 消除 ABBA 死锁、同 `PathId` NAT 4 元组重绑定刷新、新 IP 路径 6s 升级保护期、`additional_direct` 轮转防卡死、连接关闭清理 `RemotePathState`；`path_selection`：Server 分包 `BACKUP`-before-`AVAILABLE` 避免 30s 误退避、`pto_count` 改绝对级别判定 | Claude Sonnet 5.5 0-blocker PASS；124/124 `noq-proto` + 路径测试 + 7/7 门禁 |
| `dba28aa4` | **Batch 2 · 2C + 3A**（13 + 3 项） | `member_fusion`：`read_stream_kind` 60s 超时、`Dial::first_waiter` 去 panic、并发业务持续重试已验证直连、`member_standby` `join_next_with_id` 防空转；`tcp_transport`：仅对未关联入站 TCP 施加 15s 首帧期限（保留已绑定电路无空闲读超时）、`PendingPaths` 版本守卫防并发 IPv4/IPv6 覆盖、`remove_inactive_channel` 原子身份校验、`abandon_requested` 仅在真正接管后清除（防止双租约失败漏回收）、补齐 Linux `accept(2)` 全套瞬态错误重试、`poll_recv` 重置 `RecvMeta.ecn`；`resources`：`stun`/`stun+tcp` 默认 `3478` 端口、`observe_member` best-effort；移除重复 `.portmapper_config(Disabled)` | Codex `gpt-6.2-sol` 跨族 diff 复审拦截并收掉 3 项；20 lib + 34 集成 + 7/7 门禁 |
| `1cc5910b` | **Batch 3 · 3B + 4A**（15 + 7 项） | `BusinessChannel`：`RecoveryExpired` 设 `receive_aborted` 而非伪造 `progress.fin`（消除剪贴板/文件假 EOF）、`ChannelReader::drop` 严格区分干净读尽与未读尾部/迟到载荷中止；`native_clipboard`：文件通道任务迁入服务自有 `file_channel_runtime` 并统一停服门控；`native_forwarding`：`MemberTcpOpen` 10s 握手移入独立有界池后再原子占槽；`native_link_throughput`：建连取消竞态、worker 错误与 post-abort 排空错误全量回传、`pathDeltas` 保留中途关闭路径、单调 `elapsed_ms`；`data_stream`：`CONTROL_BYTES=4096` 头部拦截；`file_transfer` / `native_file_transfer`：回执超时 `closed()` 限期与取消、`task_id`/SHA 小写 hex 规范化、`clear_staging` 严守外源空对象不误删、`Interrupted && retained_only` 原子区分本地取消、非 Paused 终止清理 journal、`Saved` 后删 manifest best-effort、`prepare()` 释放 `partials` 锁配合 `PrepareGuard` 让 `disable()` 等待在途准备 | Codex `gpt-6.2-sol` 跨族 diff 复审拦截并收掉 7 项；全量单测 + 4 集成套 + 7/7 门禁 |
| `738d7662` | **Batch 4 · 4B + 4C**（11 + 5 项） | `native_clipboard`：`cache_latest_access` 单调版本防旧快照覆盖撤权、Files 通道撤权改查 `permits_service(Files)` 且先断传输再等磁盘、RAII `ActiveLeaseChannel` 在验租后再递增计数防过期租约复活、首开 `OpenReceiptLost` 切入 `recovery_ms` 共享窗口重连、`BeginPaste` 等待 `wait_until_sent()` 后才撤回滚、`retire_denied_installed` 精确 `Arc::ptr_eq` 匹配 `DelayedEntry`；`clipboard_file_reader` / `windows_clipboard_files`：失败立即 `discard()` 释放内存与 spool；`windows_file_drag`：`EdgeTarget` 补 `Agile = false` 消除 COM `RefCell` UB；`windows_desktop_input` / `native_desktop_input`：`PendingReleaseQueue` 严格 FIFO 防 `Escape` 与鼠标抬起乱序、`Event::Resume` 释放鼠标键前先发 `Escape`、`standby_stream` 仅对当前任务的 `LayoutChanged` 清除 `layout_acks` | Codex `gpt-6.2-sol` 跨族 diff 复审拦截并收掉 5 项；单测 + 4 集成套 + `quick --win` + 7/7 门禁 |
| `8c7b8eaa` | **Batch 5 · 5A + 5B**（16 + 4 项） | `src/`：`NativeFiles::update_access` 锁内刷新 + 单调版本、`native_migration` 明确区分 `RestoreSource`/`UnknownCommit`、`native_pairing` 拆分 `saved`/`acknowledged` + 500ms 排空、`management_store` 单事务原子清理 `pending_admission_receipts` 与分页暂存、`service_policy` `guest_status` 精确校对指定邀请 ID、`native_files` 新增 `write_private_new_atomic` 用于备份导出、`connection_coordinator` 为前置路由设份额预算防止饿死冷直连；`platform/nsh-onboarding`：`windows_share_ipc` 全量 `FILE_FLAG_OVERLAPPED` + `CancelIoEx`/`GetOverlappedResult` 杜绝内核栈 UAF、`node`/`shares` 异步单槽可取消文件选择（含合作式 `AtomicBool` 穿透目录遍历）、自定义 `--data-dir` 规范化路径哈希防同名冲突、超时外部分享不破坏现有草稿、`links` 单调序号防旧快照覆盖 Ping、串流设置改字段级 `ViewerPrefsPatch`、布局编辑 `edit_session_id` 防旧回执误 rebase、`diagnostics`/`main` 完整脱敏含空格/括号 Windows 路径及 panic 回溯、`lib` 拆分 `Stage::Contacting`/`AwaitingApproval` 并展示完整节点 ID | Codex `gpt-6.2-sol` 跨族 diff 复审拦截并收掉 4 项（含 Win32 `OVERLAPPED` 栈 UAF）；47 lib + 4 管理集成 + 40 NSH + 7/7 门禁 |

---

## 二、待讨论设计问题（`DESIGN-HOLD`，未单方面改动）

以下条目在 Codex 审查与二次核验中均被确认为**涉及协议线格式、跨端兼容性、架构权衡或产品语义的决策项**，已按要求原样记录，等待与您逐项拍板：

### 1. 桌面串流（Slice 0A/0B）
1. **输入线协议扩展（P1 #1 / #2）**：`Button`/`Wheel` 帧目前不携带精确归一化坐标，`PointerDatagram` 不携带媒体 `epoch`；补齐需升级串流输入线格式。
2. **NVENC/QSV 运行时就地改码率（P1 #8）**：当前对 `AVCodecContext` 字段直接修改再编码；需在实机 RTX 5060 与 Intel QSV 上做硬件实证，确认是否必须 reopen 才能真正生效。
3. **FFmpeg 桥 ABI v5 扩展（P1 #10 / #11）**：多显卡独立探测各 GPU 编码能力（而非只看主显卡）以及 Presenter 按协商尺寸裁剪（处理 AV1 硬件对齐填充边）。

### 2. QUIC / `vendor/noq-proto` 与多路径（Slice 1A/1B）
4. **本地 `Pending` 与线上单向黑洞的借道 ACK 边界（M1 P1-1）**：当发送器本地返回 `Pending` 导致同路径发不出 ACK 时，如何安全触发借道而不与线上单向丢包混淆；以及跨路径携带的 ECN 计数是否仍归属原发送路径（需更新 ADR 0026）。
5. **`MemberCredit` 未分类流重置的额度回补（M1 P1-2）**：流在未读出类型前即被 reset 时的控制额度归还策略。
6. **`Backup` 语义对齐文档 vs 代码**：`vendor/noq-proto/UPSTREAM.md` 写为 validation-only，实际代码允许已分配 STREAM 在合格 `Backup` 上发送或作为最后可用路径；需决定是否修正文档并明确健康否决独立于 `Backup`。
7. **跨 `09f8422e` 滚动升级策略**：`FUSED_MEMBER_ALPN` 未变但新端只认 `CONTROL_CONSUMED`；需确认是否只需文档标注不兼容，还是握手版本显式拒绝/协商。
8. **同路径采样绑定校验与 BBR Episode ID（M1 P2-1 / P2-2b）**：是否把跨路径采样过滤从 `PathId` 进一步收紧到物理 4 元组绑定一致，并在 `Controller` trait 引入 `episode_id`。

### 3. `vendor/iroh`、`vendor/netwatch` 与选路（Slice 2A/2B/2C）
9. **UDP 协同探测线协议与多网卡（2A P1-1 / P1-2 / P1-4 / P1-5）**：`WINNER_READY` 增加 nonce、`PRIMARY` 多 socket ID、跨出口 IPv4 取消、以及 `netwatch::State` 按地址族拆分默认路由。
10. **无 QAD 观察服务器时的纯内网回退（2A P1-3）**：现有 `tests/legacy_nat_runtime.rs:1657-1662` 明确断言该情况返回 `NetworkChanged` 错误，需确认产品是否要允许无观察器纯内网降级。
11. **对端选路策略冲突与 `min_rtt` 衰减（2B）**：双端策略不同时的长期收敛、对端确认式 TCP 副电路回收、以及长时间运行后无负载 `min_rtt` 的窗口衰减策略。
12. **`member_fusion` 冷拨号重叠与中继预算（2C P1-2）**：`dial.rs:345-389` 受限模式冷重叠策略、`OriginalProbe` 路径资格和动态中继预算。

### 4. `TcpTransport`、`BusinessChannel` 与测速（Slice 3A/3B）
13. **TCP 承载认证前缀与双栈修复（3A P1-2 / P1-6）**：入站 TCP 连接是否引入已认证 preface 绑定以及双栈修复地址族协商；全局 `AckFrequencyConfig` 参数是否按路径类型/RTT 动态化。
14. **`ChannelWriter::abort` 写竞态与 60s `APPLIED` 边界（3B P1-2）**：`write_many` 与 `abort` 并发语义，以及 60s 恢复窗结束时已投递但未回执字节的业务语义；旧来宾终端 `CarrierFence`（3B P2-4）。

### 5. 文件传输、剪贴板与键鼠共享（Slice 4A/4B/4C）
15. **文件传输持久性与混合版本（4A P1-4 / P1-9 / P1-10 / P2-4）**：目录 fd 级原子发布/删除、损坏 journal 隔离恢复、来宾目录传输规格补齐、历史满与活动槽满 `Busy` 区分、以及 Windows fsync 持久性取舍。
16. **剪贴板协议版本号、spool 总预算与 OLE 安装锁（4B P1-7 / P2-6 / P2-7）**：是否升级 `miopunch/clipboard/v4` 区分 `Paste lease` + 通道 14；接收端并发 spool 磁盘总预算上限；Win32 `EmptyClipboard` 是否移出授权锁；OLE 安装与瞬时本地复制冲突策略。
17. **键鼠共享独立 STA、串流注入标记与布局所有权（4C P1-2 / P1-6 / P2-1 / P2-5）**：
    - `EdgeWindow`/`IDropTarget` 是否独立拆出 STA 线程（彻底隔绝低级钩子超时风险）。
    - `STREAM_INPUT_MARKER` 在反向跨屏激活时是作为本地接管输入还是独立忽略（需更新 ADR 0025）。
    - 多设备组并发编辑布局的合并模型（当前为整份 Lamport LWW 且仅作者推送）。
    - UIPI 判定分轴豁免与跨屏非文件拖动手势边界。

### 6. 策略账本、权限失效与桌面宿主（Slice 5A/5B）
18. **`ServiceLedger` 4096 条上限与撤权预留（5A P1-3，高优先建议尽早讨论）**：当前账本达 4096 条后会拒绝新的 `EndGuest`/`SetRule` 撤权甚至导致启动写禁用声明失败；因涉及 Native+WASM 同步协议（`service_protocol.rs`），需设计带签名的压缩检查点或分页同步 + 撤权保留额度。
19. **并发 ACL 编辑冲突收敛与 `admission_gate` 失效粒度（5A）**：并发编辑 `StaleRevision` 提示/重提机制，以及单服务 ACL 变更是否收窄失效范围而非推进全局路径版本。
20. **NSH 重复外部分享草稿策略与登录自启（5B）**：已有未发草稿时二次分享是否提示替换/取消；Windows 登录自启（静默联网 vs 窗口唤起）的注册与验收归属。

---

## 三、双机实机回归验收与拦截的真机缺陷

在完成全部 12 个切片审查与提交后，以 Release 模式重编 Windows `MioCube-Onboarding.exe` + `miocube_ffmpeg_bridge.dll` 并部署到 `MAIN ↔ LAPTOP` 执行真实双机回归（检测 `MAIN` 处于锁屏状态，按约定跳过锁屏敏感的 `clipboard` / `input`）：

1. **实机捕获并修复 1 个隐蔽的 D3D11 运行时缺陷（跨 AMD AMF 与 NVIDIA NVENC 共现）**：
   - **现象**：首次 `H.264` 串流正常，但在会话内切 `HEVC` 触发 `repeat_cached_frame()` 时，`ID3D11VideoDevice::CreateVideoProcessorInputView` 返回 `E_INVALIDARG (0x80070057)`，双方向均报 `被控设备采集或远控失败`。
   - **根因**：`platform/windows-media/src/capture.rs` 的 `cached_frame` 与 `platform/windows-media/native/ffmpeg_bridge.c` 的跨显卡 `upload_texture` 仅绑定了 `D3D11_BIND_SHADER_RESOURCE`，违反 D3D11 Video Processor Input View 规范（仅 `SHADER_RESOURCE` 会被 `d3d11.dll` 拒绝，必须包含 `D3D11_BIND_RENDER_TARGET` 等许可标志）。
   - **修复**：两处统一改为 `D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE`（并显式固定 `MipLevels=1 / ArraySize=1 / SampleDesc=1,0`），同步修复 `scripts/nsh_windows_ops.py` 的 `doctor` 零切路直连会话解析（`member-session` `pathDetails`）并补齐第 55 条 Python 运维单测。
2. **最终实机双端回归全绿（`.artifacts/runs/win-e2e-20261207T011803Z-a80c25`，83.66s，`ok: true`，0 panic，0 切路抖动）**：
   - **链路对称收敛**：`MAIN` 与 `LAPTOP` 均稳定锁定 `private-lan / udp / path 5`（`minRtt 3.13 / 3.15 ms`），`Ping #176` `7.3 ms`，`通道 1流` `183.96 Mbps`（`pathSwitches: 0`）。
   - **文件分享**：`8 MiB` 目录树（含空子目录）+ 同名冲突重命名 ` (2).txt` 双端 SHA-256 逐字节一致（`1.93s`）。
   - **双向三编码实时热切换**：`MAIN (RTX 5060) → LAPTOP`（`h264_nvenc → hevc_nvenc → av1_nvenc -> d3d11va`，RTT `8–12 ms`）与 `LAPTOP (AMD 780M) → MAIN`（`h264_amf → hevc_amf → av1_amf -> d3d11va`，解码及绘制 `0 ms`，RTT `8 ms`）全部在单次会话内热切换成功，且 `DesktopInput` 串流互斥暂停与关闭自动恢复均通过。
   - **全量门禁与缓存**：7 步 `cargo_cache.py gate --with-windows` 16 秒全绿，55/55 Python 运维脚本单测通过；缓存收口至 `64.17 GiB`（磁盘剩余 `525.2 GiB`）。
   - **待用户解锁 `MAIN` 后可随时补跑**：`python3 scripts/nsh_windows_e2e.py --pair main-laptop --scenario clipboard,input --screenshots`。
