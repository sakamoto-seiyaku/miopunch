# 架构决策记录

查当前规则请从[模块规范](../specs/README.md)进入。下列记录解释为何做出取舍，编号和历史引用保持稳定。

## 身份、成员与权限

- [0001 · 网络身份绑定创世凭证](0001-network-identity-genesis-credential.md)
- [0008 · 创世恢复凭证同时固定根私钥与 canonical Create](0008-genesis-recovery-credential-pins-create.md)
- [0013 · 创世恢复卡默认以口令加密，明文仅用于显式纸质冷备](0013-genesis-recovery-card-without-mandatory-password.md)
- [0015 · 创世高权限操作逐项确认](0015-confirm-each-genesis-operation.md)
- [0002 · 所有 precode 绑定唯一核销节点](0002-precode-single-redemption-node.md)
- [0004 · 用共同准入秘密限制恢复引导](0004-network-admission-secret.md)
- [0003 · 接受授权状态补齐后的修正](0003-authorization-state-correction.md)
- [0007 · 将创世权限映射为独立签名作者，并在因果前态校验管理动作](0007-signed-management-authority-mapping.md)
- [0017 · 三种节点身份与专用来宾邀请](0017-guest-access-with-scoped-invitations.md)
- [0006 · 先验证新网，再切换并退出旧网](0006-prepare-network-migration-before-switch.md)
- [0016 · 换机迁移同一节点身份](0016-preserve-node-identity-on-device-replacement.md)

## 网络与依赖

- [0005 · 经可替换旁信道复用端点安全握手](0005-side-channel-control-bootstrap.md)
- [0009 · 统一会话与能力驱动的数据建路](0009-unified-session-and-capability-based-paths.md)
- [0010 · 受限端点在准入前不得交付 early-data 业务句柄](0010-preserve-upstream-early-data-interface.md)
- [0011 · 原生本地 socket 身份与真实地址分离](0011-native-local-socket-identity.md)
- [0012 · 原库契约与 MioCube 成员联网的兼容范围](0012-preserve-library-contracts-and-defaults.md)
- [0019 · MioCube 直接使用 p2panda 和 iroh 修改版](0019-miopunch-application-on-p2panda-and-iroh.md)
- [0020 · 同一对成员设备的业务共用 QUIC 连接](0020-shared-member-business-connection.md)
- [0021 · 可靠业务通道保留原业务对象，健康流由 QUIC 控制发送](0021-business-channel-continuity.md)
- [0023 · 成员数据中继默认开启](0023-default-member-data-relay.md)
- [0024 · 成员文件保留中继吞吐门槛，不设文件专用发送窗口](0024-file-channel-window.md)
- [0026 · 全双工同路径确认、统一地址作用域与双端协同选路](0026-symmetric-multipath-ack-and-path-coordination.md)
- [0029 · 虚拟组网采用共享成员 QUIC DATAGRAM、L1 确定性 VIP、L3 子网路由与 4via6](0029-virtual-network-l1-tun-and-l3-subnet-routing.md)
- [0030 · 无人值守启动信任 OS，受保护传输只接受 256-bit 流量套件](0030-local-trust-boundary-and-256bit-transport-security.md)

## 客户端与宿主

- [0014 · 浏览器与 PWA 的管理权限平等，平台差异通过提醒表达](0014-browser-role-parity-with-contextual-reminders.md)
- [0022 · 采用 NSH 作为产品界面框架](0022-native-shell-ux.md)
- [0025 · 桌面串流使用独立实时成员流、原生硬解窗口并与跨屏输入自动互斥](0025-desktop-stream-session-and-input-arbitration.md)
- [0027 · 桌面串流采用四通道低延迟 QUIC、D3D11 零拷贝呈像、系统音频回环与 Parsec 风格控制策略](0027-parsec-aligned-desktop-stream-pipeline.md)
- [0028 · Windows 宿主采用后台服务、高权限桌面代理与用户伴随进程分离](0028-windows-service-desktop-agent-and-user-companion.md)
- [0031 · 宿主共用类型化本地控制契约，CLI 与节点同版交付](0031-unified-local-api-and-cross-platform-cli.md)
- [0032 · Android 原生宿主持有节点，VPN 仅作成员和子网消费端](0032-android-client-vpn-and-platform-bridges.md)
- [0033 · 应用图标采用 F2 白昼原稿纸、D3 午夜原稿纸与 M2 单色单一真相源](0033-application-icon-system.md)

## 已取代的选型

- [0018 · 共享 Vue 界面，Tauri 安装版外壳与 Rust 节点](0018-shared-vue-ui-with-tauri-shells.md)
