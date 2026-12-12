# 无人值守启动信任 OS，受保护传输只接受 256-bit 流量套件

2026-12-10 决策；2026-12-11 归档。节点必须在首次登录前自主上线，运行态不能依赖用户输入主密码。离线导出可以经过人机确认，不能沿用本机解封条件。

## 本机信任边界

Windows 服务使用非继承 DACL 和绑定用途的 Machine DPAPI（`CRYPTPROTECT_LOCAL_MACHINE`）：机器范围不等于按用户隔离，文件访问边界仍由 DACL 建立。Linux 用私有目录和文件权限，不强绑定桌面 Keyring，以支持非交互 daemon。MioCube 对自己持有的私钥、派生密钥、准入及会话敏感缓冲用 `zeroize`／`Zeroizing` 缩短驻留，不把库或 OS 内部副本的擦除作为保证。浏览器按独立的同源存储与页面代码信任模型处理。

暂缓 p2panda SQLite 管理库静态加密：管理记录保护交给宿主权限及部署方的全盘加密；不引入需要在同一无人值守边界内解锁的 SQLCipher。如需保护跨信任域复制的元数据，再评估独立密钥和访问边界。服务目录见 [ADR 0028](0028-windows-service-desktop-agent-and-user-companion.md)；导出见 [ADR 0013](0013-genesis-recovery-card-without-mandatory-password.md) 与 [ADR 0016](0016-preserve-node-identity-on-device-replacement.md)，业务授权见 [ADR 0017](0017-guest-access-with-scoped-invitations.md)。

## 握手与后量子演进

MioCube 自建的严格 TLS 1.3 配置仅允许 `TLS13_AES_256_GCM_SHA384`、`TLS13_CHACHA20_POLY1305_SHA256`。QUIC 的 rustls provider 必须保留 `TLS13_AES_128_GCM_SHA256` 以派生 Initial 密钥；不因此放宽实际协商的流量套件。MioCube 在 iroh 端点启用 `enforce_256bit_traffic`，由 Noq 在握手期间用 `AlertDescription::InsufficientSecurity` 拒绝非 256-bit 协商结果，而非放行业务后补查。改动保留上游通用调用方的默认行为，具体承载范围见[会话规范](../specs/network/session.md#受保护传输的套件)。

混合密钥交换 `X25519MLKEM768` 跟随 iroh 上游演进；当前继续使用 `tls-ring`，不为提前启用而强切 `aws-lc-rs`，也不自定义 PQC 握手或更换身份签名。

决策依据：[安全专题](../notes/2026-12-10-architecture-and-security-decisions.md) · [宿主规范](../specs/client/hosts.md) · [共享成员会话](../specs/network/session.md)。
