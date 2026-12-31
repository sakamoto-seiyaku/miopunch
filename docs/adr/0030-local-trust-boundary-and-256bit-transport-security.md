# ADR-0030：无人值守启动信任 OS 隔离边界，受保护传输强制 256-bit 流量套件

Status: accepted
Date: 2026-12-25

## 背景与问题（Context）

个人私网节点需要在机器开机、尚无交互用户登录前自主上线，因此运行态密钥解封不能依赖人工输入主密码；而离线导出的创世恢复卡与换机备份脱离本机后则失去了操作系统访问控制保护。在传输加密侧，QUIC 规范要求底层密码提供方保留 AES-128 以派生 Initial 包保护密钥，但业务流量需要统一的 256-bit 对称密码基线，同时避免因过早引入不稳定后量子分叉而破坏上游传输栈演进。

## 决策（Decision）

1. **运行态信任操作系统隔离边界，离线便携导出强制口令加密**：
   - Windows 后台服务采用仅限 `SYSTEM` 与 `Administrators` 的非继承 DACL 配合用途绑定 Machine DPAPI（安全边界由 DACL 建立）；Linux 依托私有目录权限支持非交互 daemon 启动，不强绑桌面 Keyring；浏览器沿用独立同源存储模型；
   - 离线便携导出统一强制 `Argon2id + XChaCha20-Poly1305` 口令加密信封（创世恢复卡见 [ADR-0035](0035-p2panda-signed-network-authority.md)，换机备份见 [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md)），绝不复用本机无口令解封条件；
   - 不在同一无人值守边界内为本地 SQLite 管理库叠加自解密钥的静态加密（无法抵御已获 `SYSTEM`／`root` 的攻击者），静态保护交由 OS DACL／权限与全盘加密；敏感内存缓冲统一用 `zeroize`／`Zeroizing` 缩短驻留。
2. **握手阶段强制 256-bit TLS 1.3 流量套件，PQC 跟随上游 `iroh` 演进**：保留 `rustls` 派生 QUIC Initial 密钥的底层能力，在 `iroh`／`noq` 握手阶段直接以 `AlertDescription::InsufficientSecurity` fail-closed 拒绝非 256-bit 流量套件（仅接受 `AES-256-GCM` 与 `ChaCha20-Poly1305`）；混合后量子密钥交换跟随上游 `tls-ring` 路线演进，不自行分叉握手协议。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：无人值守节点开机即在线且无需落盘明文主密码；传输加密强度在 TLS 握手层 fail-closed 强制生效；避免自研非标密码握手与伪静态加密循环依赖。
- **代价**：若攻击者已取得本机 `SYSTEM`／`root` 或未加密物理磁盘权限，可访问本机节点身份与本地管理库；仅支持 128-bit 流量套件的对端会在握手期被直接拒绝。
