# ADR-0031：宿主共用类型化 LocalAPI 控制契约、CLI 同版交付与统一脱敏诊断日志

Status: accepted
Date: 2026-12-31

## 背景与问题（Context）

随着 Windows 后台服务三进程分离（见 [ADR-0028](0028-windows-service-desktop-agent-and-user-companion.md)）与 Linux daemon 落地，图形工作台和命令行都必须面向本机唯一托管节点运行，既不能让 CLI 另起冲突节点，也不能迫使普通非管理员用户为了查看连接排障日志而去直接读取仅限 `SYSTEM`／`Administrators` 访问的机器级目录，更不能任由后台链路诊断日志无界增长撑爆磁盘。

## 决策（Decision）

1. **统一类型化双向 LocalAPI 线契约**：Windows 经角色隔离的 Named Pipe、Linux 经防符号链接劫持的锚定目录 UDS 暴露统一的类型化请求／响应／事件协议；NSH 图形壳层与跨平台 `miocube` CLI 共用同一线契约，无需绑定同一内部 Rust trait。
2. **三档本机调用权限与网络签名身份严格正交**：划分为 `ReadOnly`（状态、因果体检、`netcheck` 与脱敏诊断日志查询）、`Operator`（获委派的日常开关与业务操作，禁止跨远程桌面或跨会话越权继承）与 `Admin`（建网、入网、创世、备份与本机权限委派）。本机 OS 鉴权与私网 p2panda 签名授权各自独立核验。
3. **统一脱敏日志出口与有界自动轮转**：节点运行日志、融合建连／换路诊断与控制审计均须按大小和份数上限在机器状态目录内自动轮转封顶，并由 LocalAPI（`miocube logs`）以统一脱敏结构化流向 `ReadOnly` 及以上调用方直接交付，使普通用户无需提权读取 `%ProgramData%` 原始文件即可获得完整连接诊断真相。
4. **CLI 与节点由同一工作区同版配套交付**：Windows 以薄 Console `miocube.exe` 随主程序同包分发，Linux 以单一 `miocube` 二进制内嵌非 root `daemon` 子命令，消除本地控制协议版本错配。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：图形界面、自动化脚本与普通权限 CLI 观测到完全一致的运行态、地址观察结果与链路诊断日志；磁盘占用硬性有界，权限分层清晰。
- **代价**：LocalAPI 为同版强耦合内部契约，升级节点时须同步更新同包 CLI，不向外部第三方客户端承诺跨版本线协议兼容。
