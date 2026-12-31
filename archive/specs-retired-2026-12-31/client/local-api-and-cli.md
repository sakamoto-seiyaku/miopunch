# 统一 LocalAPI 与跨平台 CLI

本规范完整承接 [ADR 0031](../../adr/0031-unified-local-api-and-cross-platform-cli.md) 并统一收口 `src/local_api/`、`src/local_frame.rs`、`src/unix_local_api.rs`、`crates/miocube-types/src/host_ipc/` 与 `crates/miocube-cli/` 的本地控制面与命令行契约。图形工作台与命令行工具始终面向同一个节点所有者，绝不另建第二个节点或通过直接读写磁盘状态文件绕过授权。

## 传输端点与 OS 权限隔离

不同平台采用各自原生的本地 IPC 传输并由监听端强制核验对端身份，**客户端绝不在请求负载中自报身份或权限档位**：

### Windows 命名管道

- **规范端点**（`<service>` 为规范化服务名，如默认生产服务）：
  - `\\.\pipe\MioCube.Agent.<service>`：仅 `SYSTEM` 桌面代理连接，非继承 DACL `D:P(A;;GA;;;SY)`；
  - `\\.\pipe\MioCube.User.<service>`：交互用户伴随进程四类业务连接（`UserCompanion` / `UserViewer` / `UserCollab` / `UserFileData`）及一次性 UAC 提权助手 `UserElevatedControl`，非继承 DACL `D:P(A;;GA;;;SY)(A;;0x0012019b;;;IU)`；
  - `\\.\pipe\MioCube.Cli.<service>`：独立 `PipeRole::Cli` 命令行端点，非继承 DACL 授 `SYSTEM` 与已认证用户（`AU`）`0x0012019b`，不要求交互式桌面登录；
  - `--standalone` 单进程模式：按当前用户 SID 与 profile 派生私有用户级管道。
- **防管道抢注掩码 `0x0012019b`**：用户与 CLI 的 ACE 权限严格限定为 `FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES`（即 `0x0012019b`），**明确排除 `FILE_CREATE_PIPE_INSTANCE (0x4)`**，防止低权限或同机其他用户抢注同名管道实例实施中间人劫持。
- **双向核验与防远程访问**：所有管道强制启用 `PIPE_REJECT_REMOTE_CLIENTS`。服务端逐连接校验实际令牌、会话与权限——非管理员 `Operator` 必须满足获准的交互用户身份且处于当前物理控制台会话（经 `GetNamedPipeClientSessionId` 核验，跨会话或远程桌面会话不继承 `Operator` 权限，且控制台切换或用户注销立即撤销旧连接与租约）。CLI 客户端经 `GetNamedPipeServerProcessId` 与 `SERVICE_QUERY_STATUS`（由安装器 `ensure_service_query_status_dacl` 单独补授给 `AU`，不授予服务管理权）核对服务端确为目标服务进程，防止连向伪造管道。

### Linux / Unix Domain Socket

- **默认发现顺序**：客户端未指定显式端点时依次探测 `$XDG_RUNTIME_DIR/miocube/localapi.sock` → `/run/miocube/localapi.sock` → `~/.local/share/miocube/localapi.sock`；指定 `--data-dir` 时检查其内 `localapi.sock`；指定 `--socket` 时仅连该端点。
- **`PinnedDirectory` 目录句柄锚定与防 TOCTOU**：
  - 启动监听前从 `/` 逐级以 `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`（Linux 祖先目录用 `O_PATH` 免读列表权限）打开并持有完整目录句柄链，拒绝任意不可信属主（非 daemon UID 且非 `root`）或非粘滞位（sticky）却组/其他可写（`mode & 0o022 != 0`）的祖先目录；
  - 私有数据目录必须归属 daemon UID 且强制收敛为 `0700`；
  - `SocketGuard` 绑定后记录 `(dev, ino)` 身份，并在 Linux 上通过 `O_PATH` + `/proc/self/fd/<fd>` 执行 `chmod`、析构时凭 `unlinkat(dir_fd, name)` 校验身份后清理，彻底杜绝符号链接替换与路径竞态。
- **Socket 权限与并发上限**：
  - 位于私有数据目录内的监听 socket 固定为 `0600`（仅同 UID / `root` 可连）；
  - 位于私有数据目录之外、逐级可遍历的独立运行目录（如 `/run/miocube`，新建时先 `0700` 创建核验后再放宽至 `0755`）中的 socket 使用 `0666`，由服务端读取内核对端凭证（`SO_PEERCRED`）判定 UID 权限：跨 UID 委派 `Operator` 或允许其他本机 UID 执行 `ReadOnly` 诊断均强依赖该独立可遍历目录；
  - 单监听端限制最大并发连接数 `64`（退出排水超时 `5s`）。

## MCIP v2 帧协议、消息封包与流租约

所有平台复用同一 **MCIP v2** 定长帧头协议（`crates/miocube-types/src/host_ipc/frame.rs` 与 `src/local_frame.rs`）：

- **12 字节固定帧头**：`magic = b"MCIP"`（4B）+ `version = 2`（`u16`，2B）+ `kind`（`u8`，1B：`1 = ControlJson`，`2 = BinaryPayload`）+ `reserved`（1B）+ `len`（`u32`，4B）。
- **边界与内存安全**：
  - 鉴权前 `Hello` 帧上限 **`64 KiB`**（`MAX_HELLO_FRAME_BYTES`，防未认证对端诱发大内存预留），鉴权后单帧上限 **`8 MiB`**（`MAX_FRAME_BYTES`），单页清单预算 **`256 KiB`**（`INVENTORY_PAGE_BYTES`）；
  - 握手超时 **`5 秒`**（`HANDSHAKE_TIMEOUT`），单帧写超时 **`10 秒`**（`WRITE_TIMEOUT`，超时即丢弃连接防半帧错位）；
  - `FrameReader` 取消安全且严禁越帧预读，敏感帧负载以 `Zeroizing<Vec<u8>>` 托管。
- **控制面 JSON-RPC 封包**：
  - 请求：`LocalApiEnvelope { request_id: u64, request: LocalApiRequest }`；
  - 响应与事件：`LocalApiServerMessage::Response { request_id, result: LocalApiResponse }` 或 `LocalApiServerMessage::Event { event: LocalApiEvent }`（用于 `ping`、`links --throughput` 等流式进度事件）；
  - NSH 经 `HostControl` 统一 Windows 服务、Linux 伴随与 `--standalone` 的快照与订阅语义；CLI 直接消费同一 MCIP v2 线契约。
- **高吞吐二进制通道（`BinaryChannelKind`）**：帧负载首字节为通道号——`VideoFrame (1)`、`AudioFrame (2)`、`CursorUpdate (3)`、`DesktopInputEvent (4)`、`FileChunk (5)`、`ClipboardChunk (6)`、`LocalApiStream (7)`。其中 `LocalApiStream` 用于专用流连接（文件上传/下载、`ssh` 终端 PTY、前台端口转发），文件传输两端分别经 `LocalApiFileDigest`（SHA-256）增量校验原始字节，不信任对端自报摘要。
- **流租约（`LeaseRegistry` / `ConnectionLeaseGuard`）**：每条流连接与交互租约均绑定所属连接、活动会话与节点代次；连接关闭、Windows 控制台切换、用户注销、节点换代或权限撤销时立即取消关联流与待发写入。

## 三级本机访问权限与逐请求复核

LocalAPI 划分三档本机调用权限（`LocalApiAccessTier`），**OS 本机身份与网络成员身份始终独立校验，持有其一绝不可越过另一边界**：

| 权限档位 | 授权来源 | 允许范围 |
| --- | --- | --- |
| `ReadOnly` | Windows：非管理员、非当前委派操作员的已认证用户；Linux：经独立可遍历目录连接的其他本机 UID | 白名单只读查询与诊断（`status`、`peers`、`ping`、`netcheck`、`links`、`logs`、查看本机/远端提供端 ACL 与组网状态等）；不等于网络只读成员。 |
| `Operator` | Windows：获准交互身份且处于当前物理控制台会话；Linux：`--operator-uid` 或 `set --operator` 显式配置且经独立可遍历目录连接 | 启停联网（`up`/`down`）、日常配置、执行有权邀请/审批与业务操作（文件、转发、`ssh`、发布/撤回自身路由 offer、决定本机是否接受路由等）、Windows 托盘挂起退出；远端规则写入仍须目标网络授权。 |
| `Admin` | Windows：Administrators / `SYSTEM` 令牌；Linux：`root`（UID 0）或 daemon 所属 UID | 建网（`init`）、入网（`join`/`pair`）、退网（`leave`）、创世与成员管理（`admin`）、备份与恢复卡（`backup`/`recovery-card`）、委派或清除 `Operator`、批准/撤销路由、代写远端 ACL 与代撤他人 offer（仍须同时具备相应网络管理授权或 `anchor.root` 创世凭据）。 |

**逐请求实时复核**：监听端在分发每条控制请求（含 Windows Conn #1 的紧急归还键鼠请求）前重新检查当前有效权限与委派记录——显式清除委派后绝不回退旧值，读取失败不授 `Operator`（但不影响独立通过令牌校验的 `Admin`）。例如 `Operator` 降为 `ReadOnly` 后，既有连接上的紧急键鼠归还请求会立即收到 `permission_denied` 而不执行释放；恢复委派后可在原连接重新发起。

## 结构化错误码与 CLI 退出码契约

### LocalAPI 错误码（`LocalApiErrorCode`）

所有失败响应携带固定 `snake_case` 错误码与脱敏说明：`permission_denied`、`unconfigured`、`not_running`、`removed`、`ambiguous_peer`、`peer_not_found`、`not_found`、`invalid_argument`、`confirmation_required`、`no_interactive_companion`、`upgrade_required`、`busy`、`conflict`、`cancelled`、`timed_out`、`unsupported`、`saved_apply_pending`（策略已持久提交，调用方应重读状态而非重放编辑）、`internal`。

### CLI 进程退出码（`Exit`）

| 退出码 | 枚举名 | 语义与映射 |
| --- | --- | --- |
| `0` | `ok` | 执行成功（远程 `ssh <peer> -- <cmd>` 时透传远端命令退出码）。 |
| `1` | `failed` | 运行期执行失败、网络/业务拒绝或其他未细分错误。 |
| `2` | `usage` | 命令行参数错误、`invalid_argument` 或缺少显式确认（`confirmation_required`）。 |
| `3` | `unavailable` | LocalAPI 端点不可达、服务未运行（`not_running`）或节点尚未配置（`unconfigured`）。 |
| `4` | `permission_denied` | OS 传输权限不足或本机/网络授权拒绝（`permission_denied`）。 |
| `5` | `ambiguous_peer` | 对端别名匹配多台设备（`ambiguous_peer`），需改用完整节点 ID 或精确前缀。 |

启用全局 `--json` 时：结构化结果写往 `stdout`，实时流式事件（如 `ping` 逐笔结果、终端工作区提示）写往 `stderr`；参数解析错误也按 `--json` 结构化输出。

## 跨平台 `miocube` CLI 全命令族

CLI 与节点由同一工作区构建并**同版配套交付**：Windows 随主程序同目录交付薄 Console `miocube.exe`，Linux 交付单一 `miocube` 二进制（含前台 `daemon` 子命令，由 [systemd 单元](../../../packaging/systemd/miocube.service)托管）。

- **全局选项**：`--json`、`--socket <PATH>`（仅 Unix）、`--pipe <NAME>` / `--service-name <NAME>`（仅 Windows）、`--data-dir <PATH>`。
- **命令族归口索引**（各业务参数细节由所属模块规范维护）：

| 分组 | 子命令 | 职责与归属规范 |
| --- | --- | --- |
| 守护与生命周期 | `daemon`（Unix）、`up`、`down`、`init`、`join <CREDENTIAL> [--precode]`、`pair`、`leave --yes`、`reapply` | 前台托管、在线状态控制（`up`/`down` 不退网）、建网入网与确认退网；见[入网](../identity/join.md)、[宿主](hosts.md)。 |
| 配置与诊断 | `set`、`status`、`peers`、`ping <PEER> [-c 1..10]`、`netcheck`、`links [<PEER>] [--throughput]`、`logs [--max-bytes]` | 增量修改别名/本机操作员/虚拟组网开关与地址池/路由器端口映射（UPnP/PCP/NAT-PMP），节点与链路体检；见[诊断](diagnostics.md)。 |
| 邀请与治理 | `invite [--precode \| --guest]`、`requests`、`approve`、`reject`、`admin <role\|remove\|custody\|rotate\|migrate\|replace-*>` | 一次性邀请/预授权码/来宾通行证、入网审批、成员角色、准入轮换、私网迁移与换机；见 `identity/` 规范。 |
| 业务服务 | `ssh`、`serve <list\|add\|remove>`、`forward [<PEER> <BIND> <TARGET> \| ls \| rm]`、`file <send\|recv\|ls\|approve\|reject\|cancel\|abandon\|resume>` | 远程终端、端口暴露/转发与跨设备文件传输；见 `services/{terminal,forwarding,files}.md`。 |
| 访问与组网 | `acl <show\|service\|peer\|vnet\|vnet-set\|subnet-set>`、`route <status\|ls\|conflicts\|advertise\|withdraw\|approve\|revoke\|accept\|unaccept>` | 单一服务 ACL、L1 虚拟 IP 规则与 L3 三闸门子网路由管理；见[访问控制](../identity/access.md)、[虚拟组网](../services/virtual-network.md)。 |
| 备份与恢复 | `backup <export\|import>`、`recovery-card <export\|ack\|verify>` | 加密节点备份与创世恢复卡导出/核验/确认（支持 `--passphrase-file` 或 `-` 标准输入）；见[创世与恢复](../identity/genesis.md)。 |
