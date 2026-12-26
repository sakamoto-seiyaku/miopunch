# ADR-0028：Windows 宿主采用后台服务、高权限桌面代理与用户伴随进程分离

Status: accepted
Date: 2026-12-08（2026-12-11、2026-12-25 精炼）

## 背景与问题（Context）

Windows 单进程用户态宿主（`MioCube-Onboarding.exe`）同时撞上三项操作系统级硬约束：一是未登录或锁屏时用户态进程无法自启保活；二是普通权限（Medium IL）无法在 Winlogon 锁屏／UAC 安全桌面执行 DXGI 采集、向管理员窗口注入键鼠（UIPI 拦截）或发送 `Ctrl+Alt+Del`（`SendSAS`）；三是如果把整套应用塞入 Session 0 或 `SYSTEM` 进程，又会反向破坏 Explorer 剪贴板 OLE 延迟渲染、跨屏文件拖放与映射网盘访问，并引入高权限符号链接写文件风险。

## 决策（Decision）

1. **Windows 平台限定三进程特权分离（单二进制多模式）**：由同一可执行文件承接三种角色，并保留无须管理员安装即可运行的 `--standalone` 单进程调试回退：
   - **Session 0 `LocalSystem` 后台节点服务**：独占本机节点身份、QUIC 联网、机器级状态目录与会话生命周期监听，负责授权后的 `SendSAS` 并在活动控制台会话拉起桌面代理；
   - **Session N `SYSTEM` 桌面代理**：经仅限 `SYSTEM` 的命名管道受控于后台服务，专责跨 `Default / Winlogon / UAC` 桌面的 DXGI 采集、穿透 UIPI 的键鼠输入、显示模式切换／还原、息屏唤醒与系统音频回环；
   - **Session N 普通用户伴随进程（Medium IL）**：随用户登录静默入托盘，经按角色与活动控制台会话严格隔离的命名管道接入后台服务（绝不另起第二个 QUIC 节点），承载 NSH 图形界面、串流观看窗口以及全部依赖用户上下文的剪贴板、跨屏拖放与文件落盘 I/O。
2. **明确排除 `<msix>` 外部位置清单声明**：Windows 11 AppModel 会直接拒绝带 `<msix>` 标识的 PE 以 `LocalSystem` SCM 启动；现代右键菜单与 ShareTarget 通过独立包配置与壳扩展交付。
3. **安装／修复／卸载按 Machine 与 User 双作用域分离且可补偿恢复**：服务安装与用户 Shell 注册互不越权，失败时仅回滚本次新建资源，不破坏既有服务与节点数据。
4. **托盘显式退出只挂起桌面宿主、保留底层联网**：关闭伴随进程时可显式挂起服务内存中的桌面代理能力（还原显示与静音、停用键鼠与串流），但不改动持久开关与 ACL，也不让 `SYSTEM` 越权代写用户磁盘。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：同时满足开机无人值守联网、安全桌面远控解锁与安全的用户态剪贴板／拖放／文件 I/O，彻底回避 `ImpersonateLoggedOnUser` 跨会话路径校验的攻击面。
- **代价**：引入多进程受控命名管道与会话代次同步复杂度；无人登录时不支持远程直接向用户桌面目录落盘文件（显式拒收），相关协议与管道细节由宿主规范维护。
- **调研依据**：[Windows 后台服务、桌面代理与用户伴随进程调研](../research/2026-12-08-windows-service-architecture-research.md)。

## 现行规范（Owning Specs）

- [NSH 客户端与平台宿主](../specs/client/hosts.md)
- [本地控制面 LocalAPI 与跨平台 CLI](../specs/client/local-api-and-cli.md)
- [安全基线与信任边界](../specs/architecture/security.md)
- [桌面串流与窗口远控](../specs/services/stream.md)
- [文件任务、保存与手动继续](../specs/services/files.md)
