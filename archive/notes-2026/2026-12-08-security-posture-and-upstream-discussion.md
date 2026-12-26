# MioCube 安全性现状调查、刚性约束与上游解锚（讨论稿）

> **状态声明（2026-12-08）**：本篇为安全性现状摸底、外部密码学与上游版本演进调查及早期架构讨论沉淀，**属于讨论底稿，尚未转化为正式产品决策或模块规范**。按 [领域文档规则](../agents/domain.md)，调查结论与候选方案不等同于已批准的产品决策；在文末开放议题逐项拍板并同步修订对应 [模块规范](../specs/README.md) 与 [ADR](../adr/README.md) 前，现行实现与验收边界仍以既有规范为准。

---

## 一、现状调查：当前代码安全基线与实锤缺口

### 1.1 已有传输与准入防线

1. **端到端 QUIC 传输与中继隔离**：节点间通信基于 `iroh` / `noq` QUIC TLS 1.3，双向校验节点 32 字节 `Ed25519` 公钥；一跳成员中继 `MID1`（[relay.md](../specs/network/relay.md)、[成员中继加密讨论](2026-12-02-member-relay-encryption.md)）仅在已准入会话上转发内层端到端加密 QUIC 报文，中继节点 `C` 不解密业务明文。
2. **准入前边界限制**：受限端点在完成准入校验前封堵 `0-RTT` early-data 业务句柄交付（[ADR 0010](../adr/0010-preserve-upstream-early-data-interface.md)）；MQTT、IRC 等公共旁信道仅递送受限 `iroh` 握手与控制报文，不直接暴露明文业务流（[contact.md](../specs/network/contact.md)、[browser-probe/src/mqtt.rs](../../browser-probe/src/mqtt.rs)）。
3. **通道绑定的准入秘密证明**：准入验证采用绑定 TLS 1.3 `export_keying_material` 的 `SCRAM-SHA-256-PLUS`（[secret.md](../specs/identity/secret.md)、[src/control_protocol.rs](../../src/control_protocol.rs#L28-L33)、[src/admission_proof.rs](../../src/admission_proof.rs#L310)），避免共享秘密明文过网或跨连接重放。

### 1.2 本仓密码学原语清单（CBOM）

| 类别 | 当前实际依赖与配置 | 代码入口与说明 |
|---|---|---|
| **RSA** | **生产路径 0 使用** | `Cargo.lock` 无 `rsa` crate；`rcgen = 0.14.8` 仅在测试与本地探针中生成自签证书。 |
| **身份与数字签名** | **`Ed25519`**（`ed25519-dalek` v2/v3、`iroh-base`、`p2panda-core`） | 32B 创世根凭证、32B 节点 `EndpointId`、QUIC Raw Public Key 双向认证、所有 `p2panda` 管理记录与资源表 64B 签名（[src/management_auth.rs](../../src/management_auth.rs#L120)、[src/resources.rs](../../src/resources.rs#L106)）。 |
| **TLS 1.3 密钥交换** | **纯经典 `X25519`**（尚无 `ML-KEM`） | [Cargo.toml](../../Cargo.toml#L56-L68) 锁定 `rustls = 0.23.45`（`default-features = false, features = ["ring", "std"]`）与 `ring = 0.17.14`，关闭了 `rustls` 默认 `aws-lc-rs` 后端的后量子支持。 |
| **TLS 1.3 对称套件** | `AES-128-GCM` / `ChaCha20-Poly1305` / `AES-256-GCM` | [src/endpoint_crypto.rs](../../src/endpoint_crypto.rs#L10-L73) 在具备硬件 AES 指令的原生端将 `TLS13_AES_128_GCM_SHA256` 排首位，WASM 与无硬件 AES 端优先 `TLS13_CHACHA20_POLY1305_SHA256`，`AES-256-GCM` 排第三。 |
| **应用层静态 AEAD** | 仅创世恢复卡可选调用 `PBKDF2` + `AES-256-GCM` | 全仓唯一一处静态数据 AEAD 加密位于 [src/recovery_card.rs](../../src/recovery_card.rs#L38-L106)（600,000 次 `PBKDF2_HMAC_SHA256`）。 |

### 1.3 数据本身加密与导出缺口

1. **换机备份包 `NodeBackup` 完全明文（高危）**
   - [src/node_backup.rs](../../src/node_backup.rs#L65-L94) 中的 `PortableNode` 直接包含节点私钥 `key: [u8; 32]`、准入秘密 `secret: Option<[u8; 32]>` 以及可能的创世根私钥 `genesis_seed: Option<[u8; 32]>`；
   - `NodeBackup::encode`（[src/node_backup.rs](../../src/node_backup.rs#L187-L194)）与导出流程（[src/native_node_replacement.rs](../../src/native_node_replacement.rs#L92-L120)）直接调用 `serde_json::to_string` 生成纯明文 JSON，无任何密码派生加密。备份文件一旦经网盘、聊天工具或临时目录泄露，攻击者可直接克隆节点身份甚至接管创世主权。
2. **创世恢复卡默认允许无密码明文导出**
   - 按 [ADR 0013](../adr/0013-genesis-recovery-card-without-mandatory-password.md)，`RecoveryCard::export(&self, None)` 默认输出明文 Base64 字符串（`"miopunch-recovery:1:..."`），仅在显式传入密码时才走 `AES-256-GCM`。
3. **`p2panda` 管理与策略记录正文无对称加密**
   - `p2panda` 操作日志与 SQLite 落盘记录（[src/management_store.rs](../../src/management_store.rs#L76-L80)）仅做 `Ed25519` 签名与因果前态授权校验，未启用端到端群组对称加密；设备显示名、联系线索、角色变更轨迹与服务 ACL 正文在磁盘与同步流中均为明文。

### 1.4 本地静态存储与宿主权限缺口

1. **Windows 服务状态目录缺少显式 DACL（同机全员可读 + 抢注提权隐患，高危）**
   - 在 Windows 三进程架构（[ADR 0028](../adr/0028-windows-service-desktop-agent-and-user-companion.md)）下，后台服务以 `LocalSystem` 运行，命名管道虽已配置显式 SDDL（[src/windows_service/ipc.rs](../../src/windows_service/ipc.rs#L53)），但默认状态目录 `%ProgramData%\MioCube`（[src/windows_service/config.rs](../../src/windows_service/config.rs#L14-L18)）在安装与启动时仅调用 `fs::create_dir_all`（[src/windows_service/scm.rs](../../src/windows_service/scm.rs#L317)）；
   - 同时 `create_private_file`（[src/native_files.rs](../../src/native_files.rs#L48-L57)）仅在 `#[cfg(unix)]` 下设置 `0o600`，**Windows 分支无 `SECURITY_ATTRIBUTES` 控制**；
   - **实际后果**：`C:\ProgramData` 默认继承 ACL 允许本机所有 `BUILTIN\Users` 读取子目录文件，同机任意低权限用户进程或普通木马可直接读取明文落盘的 `node.key`、`genesis.credential`、`admission.secret`（[src/native_network.rs](../../src/native_network.rs#L38-L48)）、`management.sqlite` 与日志；若低权限用户在服务安装前预先创建 `C:\ProgramData\MioCube`（获得 `CREATOR OWNER` 完全控制权）或植入目录 Junction，还会构成针对 `LocalSystem` 的本地提权（LPE）或密钥替换攻击面。
2. **缺少 OS 系统信任根封装与内存清零**
   - 私钥文件均为裸字节落盘，尚未接入 Windows DPAPI（`CryptProtectData` Machine Scope）或 Linux/macOS 系统凭据库；内存中的私钥与共享秘密结构未引入 `zeroize` 擦除。
3. **浏览器端 IndexedDB 明文持久化**（已约定后续单独专项评估）
   - [browser-probe/src/storage.js](../../browser-probe/src/storage.js#L45-L53) 与 [browser-probe/src/node_state.rs](../../browser-probe/src/node_state.rs#L40-L64) 将含私钥的 `SavedNode` 以明文 JSON 存入 IndexedDB，未使用不可导出（`extractable: false`）的 WebCrypto `CryptoKey`。

### 1.5 高特权业务面与深魔改网络暴露面

1. **宿主机接管级业务能力的横向爆炸半径**：原生端包含 `tmux` 远程终端（[terminal.md](../specs/services/terminal.md)）、穿透 UAC/Winlogon 桌面的 `SYSTEM` 代理键鼠注入、TCP/UDP 端口转发及剪贴板/文件传输；按现行 [access.md](../specs/identity/access.md#L5)，某项服务被开启后默认向本网所有普通成员开放。
2. **魔改协议栈与未准入入口缺少模糊测试**：仓库 `vendor/` 下深改了 11 个库共 110 个 Rust 文件（[2026-11-28-fork-architecture-review.md](2026-11-28-fork-architecture-review.md#L54-L68)），且暴露多个未准入可拨号的公开 ALPN 与单页上限 4,096 条 / 16 MiB 的恢复分页解码逻辑，目前尚未建立 `cargo-fuzz` 与恶意超大帧内存预分配压测。

---

## 二、外部环境调查：2026.12 密码学震荡与上游社区最新演进

### 2.1 2026 年 12 月初 AI 密码分析事件与 2027 PQC 时间表溯源

1. **事件核心事实（2026-12-02 至 12-05）**
   - **起因**：Anthropic 与 OpenAI 在测试未发布的前沿 AI 模型时，各自独立在部分传统公钥密码体系的**底层数学结构**（非实现 Bug）中发现了固有弱点并私下上报美国政府。官方声明强调**当前不构成即时公开攻破**，且**完全不影响 NIST 后量子标准（`ML-KEM` / `ML-DSA` / `SLH-DSA`）**，但结合 12 月 2 日 NSA 紧急通告 **`PP-26-4956`**（*Immediate Actions to Push Toward Post-Quantum*）与密码学界拆解，**256 位椭圆曲线（`P-256`、`Curve25519` / `X25519` / `Ed25519`）的经典安全裕度显著收窄**（例如 OpenSSH 上游已于 12 月 3 日将 `ssh-keygen` 默认生成密钥从 `ed25519` 切换为 `ECDSA P-384` 并合入 `ssh-mldsa87-p384`）。
   - **NIST 与各方 2027 硬节点归属**：
     - **NIST 官方状态**：2026 年 10 月 27 日定稿的 `NIST IR 8547` 正式版原定传统公钥算法“2030 年底弃用、2035 年禁用”；**2026 年 12 月 3 日 NIST 发布官方声明**，宣布正在重估传统算法有效期并**即将发布一份大幅提前、更加激进的弃用时间表**。
     - **已钉死在 2027 年的硬节点**：NSA **CNSA 2.0** 国安新购与 OS 支持死线（**2027-01-01**）；Google Chrome 停止信任 `ECDSA P-256` CA 密钥（**2027-03-15**）；**Anthropic & OpenAI** 内部全系统 PQC 迁移死线（**2027 年上半年**）；**Cloudflare** 全产品线 100% PQC 与 **Google Cloud** 传输层混合 PQC 死线（**2027 年底**）。
2. **直接上游社群（`rustls` / `iroh` / `p2panda`）的实际反应**
   - **Rust Foundation & `rustls`**：Rust 基金会 12 月发布官方指南 *“Rust, Post-Quantum Cryptography, and You”*，推动默认开启 PQC，并专门警示 `rustls` 开启 `default-features = false` 会意外关掉默认后量子支持（正中本仓配置）；`rustls 0.23.44+` 已在 `aws-lc-rs` 后端默认支持 `X25519MLKEM768` 与 `ML-DSA` 证书，但 `ring 0.17.14` 仍未内置 PQC。
   - **`iroh` / `noq`**：传输层混合密钥交换已在 Issue `#4147` 打通；但节点身份 `EndpointId` 硬绑定 32B `Ed25519` 的解耦问题（Discussion `#4532`：探讨公钥哈希寻址与 `ML-DSA` 握手认证）**仍处于长线架构讨论阶段，上游未做紧急破坏性变更**。
   - **`p2panda`**：`p2panda-encryption` 文档明文标注当前不抗后量子，核心仍绑定 `Ed25519` + `BLAKE3`，近期无任何后量子排期。

### 2.2 本仓锁定版本与上游最新版（截至 2026-12）差距对照

| 上游库 | 本仓锁定基线 | 上游最新版 | 上游新增核心特性（含与本仓魔改重叠项） | 本仓漏掉的上游安全与稳定性补丁 |
|---|---|---|---|---|
| **`iroh` / `noq` / `iroh-relay`** | `iroh = 1.2.0`<br>`noq = 1.3.0` | **`v1.6.0`**<br>(2026-12-02) | • **`v1.3.0`**：批量 Datagram 收发 API；`Router` ALPN 改为按注册顺序优先。<br>• **`v1.4.0`**：无公网 Relay 的纯局域网（Local-only）增强。<br>• **`v1.5.0`**：**`StreamAffinity`（按流路径亲和性：`Any` / `Sticky(path_id)` / `Block`）**——与本仓魔改 `noq-proto` 24 文件的按流选路目标高度重叠。<br>• **`v1.6.0`**：**Relay Protocol v3**（直接关系 [dependencies.md](../specs/architecture/dependencies.md#L11)“现有 iroh 公共 relay 必须可用”的长期兼容性）。 | • **`RUSTSEC-2026-0285`**（`v1.3.0` `rustls` 修复）。<br>• **Anthropic OSS Scanner AI 漏洞扫描集中加固（`v1.4.2` ~ `v1.6.0`）**：修复**单个畸形 Relay URL 致整个 Endpoint 中继瘫痪**、恶意 Relay **WebSocket Ping Flood 导致客户端内存耗尽（OOM）**、Relay 握手无全局超时导致僵尸连接泄漏、Debug 日志泄露代理明文密码，以及 `v1.6.0` 畸形帧 DoS 系统性硬化。 |
| **`p2panda`** | `0.7.1`<br>(`auth` `0.5.1`) | **`v0.8.1`** | • **`v0.8.0`**：正式推出 **`p2panda-spaces` 群组端到端自动加密**（基于 `hpke-rs v0.8.1`，具备前向安全 FS 与撤权后失陷恢复 PCS，直击管理日志明文痛点）；开放模块化自定义 Sync 协议构建助手。<br>• **`v0.8.1`**：升级适配 **`iroh v1.5.0`**；重写 `p2panda-net` 同步会话并原生新增 **`Sync Session Authoriser`（会话级授权与黑名单拦截）**——与本仓 `p2panda-net` 10 文件魔改方向重叠。 | • 修复 `0.7.1` 中**未清理同步会话导致的持续内存泄漏**；<br>• 修复内部 channel 满载时**同步过程中静默丢弃操作记录**的缺陷；<br>• 修复 SQLite 事务同步回滚与关闭时 Sync Actor 优雅退出。 |

### 2.3 关于“解开死锚定”与“反哺上游”的现实评估

1. **为什么现在适合“解开死锚定（Unpinning）”**：
   - 早期探索阶段尝试“外层黑盒 API 隔离”之所以严重拖慢进度，是因为产品需求未定时在 `iroh` 外部套壳会导致内外两套调度器争抢路径名额（[ADR 0019](../adr/0019-miopunch-application-on-p2panda-and-iroh.md)）且穿透多层胶水代码成本极高；
   - 目前产品核心场景与 Demo 已跑通定型，且仍处于**无历史存量用户兼容包袱的测试窗口期**（[dependencies.md](../specs/architecture/dependencies.md#L11)）。此时解开旧版死锚定，既能一次性消除 `iroh 1.2.0` / `p2panda 0.7.1` 已公开的 DoS 与内存泄漏漏洞、保住 `Relay v3` 公共中继互通，又能借上游现成的 `StreamAffinity`、`Sync Session Authoriser` 与 `p2panda-spaces` 直接替掉本仓部分自研魔改。
2. **对“反哺上游（Upstreaming）”保持冷静务实，不盲目高估价值**：
   - `n0-computer` 与 `p2panda` 均为架构主见极强的核心小团队，本仓深水区改动（如 `member_fusion` 增强 UDP 策略、一跳中继 `MID1`、定制恢复分页）紧绑产品模型或已与上游自研方案（如 `StreamAffinity`）分化，上游大概率不需要也不会合入；
   - 即便少数通用底层修复（如 `portmapper` 端口释放、`swarm-discovery` IPv6 link-local、`p2panda-auth` 前态检查）具备理论反哺可能，剥离本仓上下文、补齐上游全平台契约与漫长 PR 沟通对当前团队的投入产出比（ROI）也偏低；
   - **务实重心应放在“单向吃进上游红利 + 本地魔改极致瘦身”**：升级对齐上游最新版，凡上游已原生覆盖的能力直接删除本地魔改（对照 [dependencies.md](../specs/architecture/dependencies.md#L7)），必须保留的独有能力从“散落改几十个文件”收敛为“基于上游 release tag 的极窄钩子（Thin Hook）+ 独立模块”，把长期 rebase 成本降到最低，而非追求向上游输出代码。

---

## 三、讨论中已达成认可的刚性约束与安全底线

以下边界已在讨论中对齐，作为后续制定任何具体安全方案的前置硬约束：

1. **无人值守冷启动约束（热密钥绑定 OS 信任根而非开机口令）**：后台宿主（如 Windows `LocalSystem` 服务、Linux 守护进程）必须支持断电重启后在无人登录状态下自动恢复组网。运行期热密钥（`node.key`、准入秘密）**不能要求人类每次开机输入主密码**，只能绑定操作系统访问控制（严格非继承 DACL / `0600`）与系统级凭据保护（如 Windows Machine DPAPI / OS Keyring）。
2. **创世主权零容错约束**：纯 P2P 架构无中心化吊销服务器兜底，**创世根私钥一旦泄露或被伪造即意味着整张私有网络永久报废**。创世密钥的静态存储与跨机导出保护强度必须高于普通节点热密钥。
3. **高危特权功能绝不默认开启**：远程终端、跨设备键鼠控制、端口转发等涉及宿主机接管的高权限功能，**入网后必须默认关闭**，仅在设备主人显式开启并确认范围后才对外暴露。
4. **深魔改与 Vibe 编程代码必须经受多轮专项检测**：面对 `vendor/` 深度修改与快速迭代产出的协议/状态机代码，不能以“正向 Demo 跑通”代替安全验收；必须通过解锚瘦身缩小攻击面，并对保留的自定义帧解析、状态切换、权限边界执行多轮针对性审计与异常输入检测。
5. **后量子与密码学演进“心里有数、不抢跑魔改底层身份”**：正视 2026.12 事件后 256 位椭圆曲线加速退场的行业趋势，但考虑到 `ML-DSA` 签名体积膨胀 39~55 倍以及上游 `iroh #4532` 尚未定型，**现阶段绝不自行魔改底层 32B `Ed25519` `EndpointId` 与 `p2panda` 基础帧格式**；优先堵死现成明文存储缺口、跟进低风险的传输层混合 `ML-KEM`，对签名层保持跟踪观察。
6. **浏览器节点安全单独专项评估**：浏览器沙盒、同源策略与 IndexedDB 威胁模型与原生宿主差异巨大，后续单独拎出设计，不在本轮与原生端强行耦合。

---

## 四、待逐项谨慎评审的候选方向与开放议题（未定案）

以下为结合业界最佳实践整理的候选工程动作，每一条均涉及体验或架构代价，留待后续逐项推敲拍板：

### 议题 1：本地静态存储与导出包加密收口（现实优先级最高）
- **Windows `%ProgramData%\MioCube` 目录加固**：是否在服务安装/启动创建目录与写入私钥时强制施加显式非继承 DACL（`D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)`，彻底剥离 `BUILTIN\Users` 读写权限）、校验目录所有者防预先抢注/重解析点（Reparse Point）攻击，并对私钥字节叠加 Windows Machine DPAPI（`CryptProtectData`）封装？
- **导出包强制加密规则**：换机备份包 `NodeBackup` 是否废除明文 JSON，强制要求高熵密码或一次性加密口令（采用内存硬化 `Argon2id` + `AES-256-GCM` / `ChaCha20-Poly1305`）？创世恢复卡是否同步修订 [ADR 0013](../adr/0013-genesis-recovery-card-without-mandatory-password.md) 取消无密码明文导出？
- **创世私钥本机冷热分离**：创建者日常在线运行节点时，是否有必要在确认导出恢复卡后从本机在线目录擦除 `genesis.credential` 根私钥（仅保留日常管理员签名密钥，需动用创世权限时再临时导入执行并 `zeroize`）？

### 议题 2：`vendor/` 解锚升级（`iroh 1.6+` / `p2panda 0.8.1+`）与瘦身路径
- 是否先做一次只读的 **“升级差异与可删除魔改盘点”**：逐个核对现有 11 个 `vendor/` 库在对齐 `iroh 1.6.0` 与 `p2panda 0.8.1` 后，哪些周边小 fork（`portmapper`、`netwatch`、`swarm-discovery`、`iroh-mdns-address-lookup`、`p2panda-sync`）可直接回归原版或极小补丁，以及 `noq-proto` 按流调度与 `p2panda-net` 会话拦截能否由上游 `StreamAffinity` 和 `Sync Session Authoriser` 替代？
- 是否借升级 `p2panda 0.8.1` 的窗口期，评估直接采用上游 **`p2panda-spaces`** 加密管理与策略记录正文？
- 在正式整体升级落地前，是否需要先将上游 `iroh 1.4.2 ~ 1.6.0` 与 `p2panda 0.8.1` 已公开披露的高危 DoS / 内存泄漏补丁向当前代码做一次定向排查？

### 议题 3：传输层混合后量子密钥交换（`X25519MLKEM768`）与对称套件调优
- 为同时兼容原生端、宿主机离线 `mingw-w64` Windows 交叉编译（[scripts/build_nsh_windows.py](../../scripts/build_nsh_windows.py)）以及浏览器 `wasm32-unknown-unknown`（规避 `aws-lc-sys` C 编译链在裸 WASM 下的阻碍），若启用后量子传输保护，是否采用 **“保留 `ring` `CryptoProvider` 底座 + 在 [src/endpoint_crypto.rs](../../src/endpoint_crypto.rs) 注入形式化验证纯 Rust `libcrux-ml-kem` 混合 `SupportedKxGroup`”** 的方案，并将 256-bit 对称套件（`AES-256-GCM` / `ChaCha20-Poly1305`）优先级上调？
- 若未来需要为创世主权增加抗椭圆曲线破译冗余，是否仅在**低频控制面信封**（创世恢复、准入轮换、管理日志 Checkpoint）外挂 `Ed25519 + ML-DSA` 复合双签名，同时利用私有网络共享准入秘密派生对称预共享密钥（PSK）作为第二道防线？

### 议题 4：高特权业务开启后的授权粒度与撤权即时断流
- 高危服务在用户手动开启后，是否需要改变 [access.md](../specs/identity/access.md#L5)“默认对全网所有普通成员开放”的策略，改为要求显式指定允许访问的成员白名单或首连本机弹窗确认？
- 对成员撤权（Revocation）与角色降级做一次全栈断流复核：确保权限变更生效瞬间，所有底层已建立的活跃 QUIC 连接、桌面串流/键鼠句柄、终端会话与端口转发流均被强制物理切断，无残留句柄继续收发。
