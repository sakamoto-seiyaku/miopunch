# ADR-0030：无人值守启动信任 OS 隔离边界，受保护传输强制 256-bit 流量套件

Status: accepted
Date: 2026-12-10（2026-12-11、2026-12-25 精炼）

## 背景与问题（Context）

个人私网节点需要在系统开机、尚未有人登录交互桌面之前自主上线，因此运行态密钥解封不能依赖人工输入主密码；但离线导出的恢复卡与换机备份脱离本机后则失去操作系统访问控制保护。在传输加密侧，QUIC 规范要求底层密码提供方保留 AES-128 以派生 Initial 包密钥，但业务流量需要明确的高强度密码基线，同时避免为了提前追逐实验性后量子套件而引入不稳定依赖或破坏上游兼容性。

## 决策（Decision）

1. **运行态信任操作系统边界，与离线口令加密严格分离**：
   - Windows 后台服务采用仅限 `SYSTEM` 与 `Administrators` 的非继承 DACL 配合用途绑定 Machine DPAPI（明确访问边界由 DACL 建立，而非依赖按用户隔离）；Linux 依托私有目录权限支持非交互 systemd daemon，不强绑定桌面 Keyring；浏览器沿用独立同源存储与页面信任模型；
   - 离线便携导出统一强制口令加密信封（创世恢复卡见 [ADR-0035](0035-p2panda-signed-network-authority.md)，换机备份见 [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md)），绝不沿用本机无口令解封条件；
   - 暂缓为 p2panda SQLite 管理库引入静态加密（如 SQLCipher）：在同一无人值守边界内自解密钥不能提升实质安全，静态保护交由宿主 OS 权限与全盘加密；自有敏感内存缓冲统一用 `zeroize`／`Zeroizing` 缩短驻留。
2. **握手期强制 256-bit TLS 1.3 流量套件，PQC 跟随上游 `iroh` 演进**：保留 `rustls` provider 派生 QUIC Initial 密钥的底层能力，但在 `iroh` 端点启用 `enforce_256bit_traffic`，由 `noq` 在握手阶段直接以 `AlertDescription::InsufficientSecurity` 拒绝非 256-bit 协商结果（仅接受 `AES-256-GCM` 与 `ChaCha20-Poly1305`），而非放行业务后再补查。混合密钥交换 `X25519MLKEM768` 跟随 `iroh` 上游演进，当前继续坚持 `tls-ring`，不为提前启用而强切 `aws-lc-rs` 或自研握手。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：无人值守服务开机即在线，无需不安全地将主密码明文落盘；传输安全底线在握手阶段 fail-closed 强制落地；避开了维护非标 PQC 分叉与 SQLCipher 密钥循环依赖的工程负担。
- **代价**：若攻击者已取得本机 `SYSTEM`／`root` 或全盘明文权限，可读取运行态节点身份与本地管理库；第三方或旧版只支持 128-bit 套件的客户端将被直接拒握。

## 现行规范（Owning Specs）

- [安全基线与信任边界](../specs/architecture/security.md)
- [共享成员会话、待命与按流分路](../specs/network/session.md)
- [NSH 客户端与平台宿主](../specs/client/hosts.md)
