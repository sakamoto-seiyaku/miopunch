# 宿主共用类型化本地控制契约，CLI 与节点同版交付

2026-12-10 决策；2026-12-11 归档。运维工具和图形界面面向同一个节点所有者，不另开节点或凭磁盘文件绕过授权。以 Tailscale 的本地诊断和增量配置为参照，选类型化 LocalAPI 与三档调用权限，退役 Linux `headless_host` 的旧 JSON-lines 验证壳。

Windows 用本机 Named Pipe，Linux 用 UDS；Linux 可将同一监听 socket 放在私有数据目录之外，给其他本机 UID 提供受限只读诊断；socket 可连接不等于有写权。请求、响应及宿主实时事件走类型化双向通道。NSH 通过 `HostControl` 复用进程内与 Windows 服务适配器；CLI 在两平台复用 LocalAPI 线契约，不要求两种客户端使用同一个 Rust trait 或事件枚举。Windows 三进程特权分工及四条用户连接由 [ADR 0028](0028-windows-service-desktop-agent-and-user-companion.md) 决定。

`ReadOnly` 以诊断为主，`Operator` 执行获准的日常写操作，`Admin` 执行建网、入网、创世、备份与本机权限配置；Windows 服务安装／卸载需提升。日常操作不借远程登录或跨 Windows 会话获得 Operator 权限。OS 身份与网络身份分别校验，持有其一不能越过另一边界。

以 `init`、`join <CREDENTIAL> --precode` 建立配置，`up`／`down` 控制运行，`set` 增量修改；`status`／`ping`／`netcheck` 观察，`ssh`／`serve`／`forward`／`file`／`acl`／`route` 各管其对象；`backup`／`recovery-card` 与 `leave` 另设确认及权限边界。CLI 与节点由同一工作区构建并配套交付：Windows 薄 Console `miocube.exe` 与主 GUI／服务程序同包，Linux 单一 `miocube` 含 `daemon`，由非 root systemd 单元托管；组网所需能力见 [ADR 0029](0029-virtual-network-l1-tun-and-l3-subnet-routing.md)。

现行规范：[NSH 客户端与平台宿主](../specs/client/hosts.md) · [诊断](../specs/client/diagnostics.md)。决策依据：[产品级 CLI](../notes/2026-12-10-architecture-and-security-decisions.md)。
