# MioCube 应用层与浏览器健康度审计报告（MIOPUNCH-275）

- 审计日期：2026-12-06
- 审计基线：本地 `master`（含 `MIOPUNCH-271` 多厂商 Windows 硬编支持）
- 审计范围：8 项成员服务（`Files`、`Clipboard`、`DesktopInput`、`DesktopStream`、`Terminal`、`TcpForward`、`UdpForward`、`Web`）、管理与策略撤权（`Management` / `ServicePolicy`）、Windows NSH 宿主（`platform/nsh-onboarding`）与浏览器 / WASM 侧（`browser-probe/`、`platform/browser/`）。
- 性质：纯体检与缺口定位报告，不混入功能重构。

---

## 1. 自动化测试红绿总览

| 批次 | 测试集 | 结果 | 耗时 | 分类结论 |
|---|---|---|---:|---|
| Batch A（服务集成） | `clipboard_guest_projection` | 7 passed / 0 failed | 0.36s | 绿 |
| Batch A | `clipboard_lifecycle` | 1 passed / 0 failed | 1.09s | 绿 |
| Batch A | `clipboard_relay` | 8 passed / 0 failed | 0.17s | 绿 |
| Batch A | `desktop_input_layout` | 2 passed / 0 failed | 0.00s | 绿 |
| Batch A | `file_transfer_lifecycle` | 5 passed / 0 failed | 118.44s | 绿 |
| Batch A | `windows_stream_member_experiment` | 1 passed / 0 failed | 2.79s | 绿 |
| Batch A | `forwarding_lifecycle` | 1 passed / 3 failed | 0.01s | 外部夹具依赖（需 `M118_FORWARD_PRIVATE` + `M118_LOCAL_RELAY`） |
| Batch A | `terminal_lifecycle` | 0 passed / 4 failed | 0.00s | 外部夹具依赖（需 `M120_TERMINAL_PRIVATE` + `M120_TERMINAL_LOCAL_RELAY`） |
| Batch A | `web_lifecycle` | 0 passed / 2 failed | 0.01s | 外部夹具依赖（需 `M119_WEB_PRIVATE` + `M119_WEB_LOCAL_RELAY`） |
| Batch A | `native_service_streams` | 15 passed / 4 failed / 8 ignored | 55.24s | 3 处新路径策略引起的测试夹具漂移 + 1 处撤权后重连超时 |
| Batch B（管理/策略） | `daily_management` | 5 passed / 0 failed | 10.96s | 绿 |
| Batch B | `device_operations` | 7 passed / 0 failed | 0.25s | 绿 |
| Batch B | `genesis_recovery` | 6 passed / 0 failed | 1.68s | 绿 |
| Batch B | `management_auth` | 7 passed / 0 failed | 0.16s | 绿 |
| Batch B | `management_recovery` | 19 passed / 0 failed | 22.29s | 绿 |
| Batch B | `management_store` | 7 passed / 0 failed | 0.26s | 绿 |
| Batch B | `offline_replica` | 4 passed / 0 failed | 5.36s | 绿 |
| Batch B | `revocation` | 5 passed / 0 failed | 14.68s | 绿 |
| Batch B | `service_policy` | 20 passed / 0 failed | 0.57s | 绿 |
| Batch B | `client_host` | 0 passed / 1 failed | 0.00s | 外部夹具依赖（需 `M121_HOST_PRIVATE` + `M121_HOST_LOCAL_RELAY`） |
| Batch B | `device_replacement` | 5 passed / 1 failed | 149.97s | 1 例无网沙箱默认公网 relay 超时（`tests/device_replacement.rs:254`） |
| Batch B | `service_policy_runtime` | 2 passed / 2 failed / 2 ignored | 146.33s | **真实产品回归（P0）**：撤权后进行中的 `FileTask` 未进入终态 |
| Batch C1（核心单测） | `miopunch-native-probe --lib` | 222 passed / 3 failed / 1 ignored | 336.46s | 1 处真缺陷（P1 分页入网）+ 1 处沙箱环回地址 + 1 处高并发偶发竞态（单跑通过） |
| Batch C2（NSH UI） | `miocube-onboarding --lib --tests` | 33 passed / 0 failed | 0.02s | 绿 |
| Batch C3（WASM/Node） | `quick --wasm` + `browser-probe/harness/*.test.mjs` | WASM 编译绿；Node 单测 19/20 通过 | 2.15s | 1 处过时断言（`test-relay-cdp-observer.mjs:14`）；`pkg/` 陈旧未入 gate |

---

## 2. 按优先级分级的真实缺陷与缺口

### P0（真实产品缺陷，直接影响体验或安全不变量）

1. **桌面串流静态屏 / 切码首帧超时（`MIOPUNCH-271` 真机实测暴露）**
   - **位置**：`platform/windows-media/src/capture.rs:269-275`、`src/desktop_stream_experiment/windows_capture_host.rs:93,156-158`、`src/desktop_stream_experiment/windows_player.rs:536-538`。
   - **机制**：`DesktopCapture::next_frame` 将 `DXGI_ERROR_WAIT_TIMEOUT` 与 `AccumulatedFrames == 0 || LastPresentTime == 0` 全部丢弃；每次切换编码（`H.264 -> HEVC -> AV1`）都会新建 `DuplicateOutput`，在静止锁屏/无像素刷新桌面上宿主 0 帧输出，而观看端 `timeout(3s, video.next())` 不被 400ms 空 keepalive 续期，3 秒后误报“桌面串流中断或超时”；又因首帧呈现前受控端丢弃键鼠（`docs/specs/services/stream.md:9`），观看端无法靠动鼠唤醒画面。
   - **修复方向**：在 `DesktopCapture` 记录首帧状态，首帧前放行 `LastPresentTime == 0` 的有效当前桌面帧；若首帧持续 `WAIT_TIMEOUT` 超过 ~250ms 触发一次性桌面抓图兜底，并记录 `WAIT_TIMEOUT` / 零元数据丢弃计数。

2. **`StrongRemove` 撤权后进行中的大文件传输未及时进入终态（回归）**
   - **位置**：`tests/service_policy_runtime.rs:318-322,358`、`src/file_transfer.rs:1625-1628,1957-1985`。
   - **实测证据**：`native_retained_declaration_cannot_block_a_live_strong_remove` 与 `native_rejected_policy_cannot_block_a_live_strong_remove` 均在 120s 后超时失败（`real file task did not reach the required state`），日志显示接收端持续拒绝重连（`closed by peer: member fusion admission denied (code 0)`），但发送端文件任务进入非终态的 `FileState::Paused` / 恢复等待，未识别永久性入网拒绝并终止任务。
   - **关联信号**：`tests/native_service_streams.rs:3139`（`membership_revocation_closes_the_original_even_when_path_repair_has_started`）中撤权成功关闭了旧通道，但被撤权方随后的 `ping()` 未在 5s `IO` 预算内返回 `Err`（持续重试）。

### P1（核心正确性、测试可运行性与跨端能力缺口）

3. **超页历史预码入网（Paged Precode Admission）第 4 次显式接触卡死**
   - **位置**：`src/manual_admission.rs:1244-1274`（`precode_delivery_crosses_the_record_page_limit_without_truncating_history`）。
   - **实测证据**：即使 `--test-threads=1` 单跑也稳定复现：`contact=0..2` 递增推进至 `cursor=3328, phase=0`，`contact=3` 到达 `cursor=4098, phase=2` 但返回 `received=Err(Rejected), sent=Err(PathUnavailable)`，`contact=4` 停在 `cursor=4098, phase=2` 并 `received=Err(TimedOut)`，触发断言失败（总耗时 188s）。

4. **4 个核心服务/宿主集成测试依赖已归档脚本的外部环境变量，无法自包含运行**
   - **位置**：`tests/forwarding_lifecycle.rs:30-31`（`M118_*`）、`tests/web_lifecycle.rs:212`（`M119_*`）、`tests/terminal_lifecycle.rs:25-28`（`M120_*`）、`tests/client_host.rs:30-31`（`M121_*`）。
   - **影响**：直接执行 `cargo_cache.py run -- test` 会立刻 0ms 报错 `"owned root required"`，导致 `Terminal`、`Web`、`Forwarding` 与 `ClientHost` 在日常开发门禁中失去一键自测能力。建议像 `file_transfer_lifecycle` / `clipboard_relay` 一样改为内置 `TempDir` + 本地 loopback relay 自启动。

5. **3 项路径/环回测试夹具受 `MIOPUNCH-265` 新规则漂移影响**
   - `tests/support/native_service_tcp_nat.rs:85`（IPv4/IPv6 2 例）：`MIOPUNCH-265` 禁止对外广播 `127.0.0.1` / `::1` 后，纯环回沙箱下的 `TcpTransport` 广播地址为空。
   - `tests/native_service_streams.rs:198,351-358`（`native_ping_reuses_a_verified_member_address_after_reopen`）：重启后的直连 UDP 探测比 100ms 延迟的本地 Relay 更快建链，导致期望 `Relay` 路径的断言失败。
   - `src/endpoint_crypto.rs:110`（`adaptive_cipher_providers_complete_quic_handshakes_in_all_directions`）：无外网网卡的沙箱中 `0.0.0.0:0` 端点未显式附加 `127.0.0.1:<port>` 时偶尔报 `No addressing information available`。

6. **浏览器 / WASM 测试未入常规门禁且 NSH Web 产品界面缺位**
   - `scripts/cargo_cache.py quick --wasm` 与 `gate` 仅编译检查 `wasm32-unknown-unknown`，未执行任何浏览器运行时测试；`browser-probe/pkg/` 生成时间滞后（Oct 5）且 `harness/run.mjs:80` 不校验新鲜度。
   - `browser-probe/harness/test-relay-cdp-observer.mjs:14` 断言仍期望 `Network.webSocketFrameSent` 返回 `undefined`，而实现已改为返回脱敏元数据 `{ event: 'frame-sent', bytes: 41 }`。
   - `browser-probe/harness/storage-journal.test.mjs` 在标准沙箱中仅需 `XDG_CONFIG_HOME=/tmp/...` 即可 1.29s 跑通无头 Chromium（19/20 Node 测试绿）。
   - `docs/specs/client/hosts.md:15` 要求的 NSH Web 产品界面尚未建设；`browser-probe/src/services.rs` 的服务状态表缺失 `DesktopStream`（与 `src/native_services.rs:284` 不对齐）。

### P2（体验打磨与工程健壮性）

7. **8 项服务在各端覆盖矩阵不均衡**
   - **Windows NSH UI 已接入（4 项 + 链路）**：`Files`（`shares.rs`）、`Clipboard`（`clipboard.rs`）、`DesktopInput`（`desktop_input.rs`）、`DesktopStream`（`desktop_stream.rs`）、`Links`（`links.rs`）与 `Devices` 基础管理。
   - **仅核心库 / CLI / 浏览器可用（4 项 + 高级管理）**：`Terminal`、`TcpForward`、`UdpForward`、`Web`，以及 `Guest` 邀请、预码管理、通用 `ServiceRule`、托管/轮换/迁移/替换管理 UI；`diagnostics.rs:145-190` 诊断条也只展示前 4 项服务。
8. **桌面串流分辨率硬编码与健壮性细节**
   - `src/desktop_stream_experiment.rs:71` 将 `DESKTOP_SIZE` 写死为 `1920x1080`，`windows_capture_host.rs:94-97` 对非 16:9 或 4K 显示器会拉伸/缩放编码，而指针按物理矩形映射。
   - `platform/nsh-onboarding/src/node.rs` 与 `windows_share.rs` 多处 `lock().expect(...)`，若后台线程 panic 致 Mutex 中毒会级联崩溃 UI。
   - `native_desktop_input::drop_tests::desktop_stream_window_suspends_only_its_peer_and_restores_warm_standby` 在 226 并发单测下偶发 1 次失败（独立单跑稳定通过），提示测试同步点依赖调度时序。
   - `platform/nsh-onboarding/src/diagnostics.rs:253-330` 脱敏按空白分词，未覆盖含空格路径与 JSON 引号内凭据。

---

## 3. 建议后续修复排期（供决策）

1. **优先修 2 个 P0**：静态屏 DXGI 首帧保底 + 撤权后 `FileTask` 识别 `admission denied` 立即终态清理。
2. **随后修 P1 稳定性与测试底座**：排查 `precode_delivery_crosses_the_record_page_limit_without_truncating_history`、解除 `M118–M121` 外部环境变量耦合、修复 `test-relay-cdp-observer.mjs` 与 3 个路径/环回测试夹具。
3. **产品范围确认**：明确 Windows NSH 是否近期补齐 `Terminal` / `Forwarding` / `Web` / `Guest` 入口，或先在 `docs/specs/client/hosts.md` 中声明它们当前仅由 CLI/浏览器承载。
