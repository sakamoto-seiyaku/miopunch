# ADR-0031：宿主共用类型化 LocalAPI 控制契约，CLI 与节点同版交付

Status: accepted
Date: 2026-12-10（2026-12-11、2026-12-25 精炼）

## 背景与问题（Context）

早期 Linux 曾存在基于非结构化 JSON-lines 的验证壳（`headless_host`），与图形宿主维护两套控制逻辑。随着 Windows 后台服务三进程分离（见 [ADR-0028](0028-windows-service-desktop-agent-and-user-companion.md)）与 Linux systemd daemon 落地，图形界面和命令行工具都必须面向本机唯一托管节点工作，绝不能让 CLI 另起冲突节点，也不能允许任意本机进程靠直接读写磁盘文件绕过权限边界。

## 决策（Decision）

1. **统一类型化双向 LocalAPI 线契约，退役旧 JSON-lines 验证壳**：Windows 走 Named Pipe、Linux 走 UDS（可置于私有数据目录之外向本机其他 UID 开放受限只读诊断，连接成功不等于拥有写权）；NSH 图形壳层与跨平台 `miocube` CLI 共享同一类型化请求／响应／事件线契约，而不强行绑定同一 Rust trait，避免 UI 与 CLI 演进互相掣肘。
2. **三档本机调用权限与网络签名身份严格正交**：划分为 `ReadOnly`（状态与诊断）、`Operator`（获准日常写操作，禁止借远程桌面或跨 Windows 会话越权获取）与 `Admin`（建网、入网、创世、备份与本机权限配置）。本机 OS 鉴权与网络 p2panda 签名授权分别核验，持有其一绝不能越过另一边界。
3. **CLI 与节点由同一工作区同版配套交付**：Windows 以薄 Console `miocube.exe` 随主 GUI／服务同包分发，Linux 以单一 `miocube` 二进制内嵌非 root `daemon` 子命令，消除协议版本错配。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：桌面 UI、脚本运维与排障命令观测到完全一致的运行态真相；权限分层明确、错误码结构化、版本天然同步。
- **代价**：LocalAPI 线协议变更为内部强耦合契约，升级节点时须同步升级配套 CLI，暂不承诺跨大版本独立向后兼容第三方客户端。

## 现行规范（Owning Specs）

- [本地控制面 LocalAPI 与跨平台 CLI](../specs/client/local-api-and-cli.md)
- [NSH 客户端与平台宿主](../specs/client/hosts.md)
- [链路信息、因果体检与日志](../specs/client/diagnostics.md)
