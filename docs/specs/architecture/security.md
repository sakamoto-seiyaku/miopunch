# 本机信任边界与传输安全基线

本规范完整承接 [ADR 0030](../../adr/0030-local-trust-boundary-and-256bit-transport-security.md)，统一定义 MioCube 的威胁模型、无人值守启动信任边界、落盘存储策略、传输层密码学套件、后量子演进边界及脱敏不变量。

## 威胁模型与无人值守启动信任边界

MioCube 节点必须在操作系统开机后、首次用户交互登录前自主上线（如 Windows Session 0 后台服务、Linux systemd 无界面 daemon），因此**运行态不能依赖人机输入主密码解锁本地身份**。安全边界据此明确切分：

- **防护目标**：
  - 防范公网未授权扫描、入站资源耗尽、中间人窃听/篡改、TLS 套件降级与旧成员/来宾越权访问；
  - 防范同机非特权普通用户窃取机器级节点私钥、抢注本地 IPC 通道、越权修改网络治理或跨会话继承操作员权限；
  - 防范日志、排障摘要、公开 `RelayUrl` 或剪贴板/通知快照泄露敏感凭据。
- **显式非防护目标（部署方与 OS 边界）**：
  - 本机已获 `root` / `SYSTEM` / 本机 `Administrators` 权限的恶意代码、物理磁盘未加密失窃，以及多管理员共享同一设备时的同级管理员互信隔离，均属于操作系统权限边界与部署方全盘加密（BitLocker / FileVault / LUKS）的职责范围；多用户或共享管理员设备须明确知悉此边界。
- **离线导出独立认证**：节点备份、创世恢复卡与换机迁移包等离线导出物不沿用本机无人值守解封条件，而是通过 `miocube-core` 的类型化加密信封（`argon2` + `chacha20poly1305` + `zeroize`）并经显式人机确认后输出（明文纸质恢复卡须额外双重确认标志）。

## 落盘存储边界与不启用 SQLCipher 决策

| 运行环境 | 默认状态目录与访问边界 | 机密保护机制与限制 |
| --- | --- | --- |
| Windows 后台服务 | `%ProgramData%\MioCube`（可 `--data-dir` 覆盖） | 非继承 DACL 仅授予 `SYSTEM` 与 `Administrators`；服务态秘密采用用途绑定的 Machine DPAPI（`CRYPTPROTECT_LOCAL_MACHINE`）。**机器作用域不等于按用户隔离，访问边界仍由目录 DACL 建立**；拒绝就地修补不安全旧目录。用户态偏好与文件落盘留在普通用户目录，不由 `SYSTEM` 越权写入。 |
| Linux 守护进程 / 桌面 | `/var/lib/miocube`（systemd `miocube:miocube`）或用户私有配置目录 | 私有数据目录强制 `0700`、敏感文件强制 `0600`；不强绑定桌面 Keyring，以支持无界面服务器无人值守启动。 |
| Android | 应用私有沙盒目录（`android:allowBackup="false"`、`usesCleartextTraffic="false"`） | 依托 Android 应用 UID 沙盒与系统文件级加密；文件发送走 SAF、接收经应用私有目录落盘后再发布至 `MediaStore.Downloads`。 |
| 浏览器／PWA | 同源 IndexedDB 与 OPFS（Web Lock 独占） | 遵循独立同源存储与页面代码信任模型；清除站点数据或切换来源不保留身份，不借浏览器差异放宽成员审批。 |

**为何暂缓对 p2panda SQLite 管理库启用 SQLCipher 静态加密**：在无人值守自动上线模型下，若节点启动即可自动读取并解锁本地 SQLCipher 密钥，则在同一 OS 特权边界内不产生新的密码学隔离，反而引入密钥轮换与异常断电修复复杂度。因此管理记录的静态机密性交由宿主目录权限与部署方全盘加密承担；仅在未来出现跨信任域复制或托管不可信存储需求时，再另行评估独立密钥域方案。

## 入站预过滤、受限准入与授权链

1. **公网入站预过滤与受限端点**：未认证外部入站经 `RestrictedEndpoint` 拦截，**禁用 TLS 0-RTT / `early-data` 业务交付**；准入完成前仅开放受限控制面协议（校验节点公钥与网络准入秘密，见[受限联系与业务放行](../network/contact.md)与[准入秘密](../identity/secret.md)），未通过准入与数据路径合格复核绝不交付业务流。
2. **p2panda 因果前态签名授权链**：成员增删、角色变更、服务单一 ACL、虚拟组网地址池与路由审批，以及中继与控制面治理配置均由 p2panda 签名操作按因果前态验证（见[成员与状态复制](../identity/authorization.md)与[分级数据中继](../network/relay.md)）。
3. **减法 ACL、默认拒绝来宾与即时撤权**：正式成员开启服务总开关后默认放行并遵循显式 `deny` 优先合并；来宾在能力协商、策略校验与数据面入口三层严格默认拒绝（且禁止使用虚拟组网与通知同步）。撤销权限、退网、切换控制台会话或节点换代时，必须立即关闭受影响活跃流、清理流租约与待发队列。

## 传输层 256-bit 流量套件与后量子演进边界

- **严格 256-bit TLS 1.3 流量套件**（与[共享成员会话](../network/session.md#受保护传输的套件)一致）：
  - MioCube 严格 TLS 1.3 配置仅允许 **`TLS13_AES_256_GCM_SHA384`** 与 **`TLS13_CHACHA20_POLY1305_SHA256`**（服务端优先协商 ChaCha20）。
  - 为满足 RFC 9001 QUIC Initial 密钥派生要求，rustls crypto provider 保留 `TLS13_AES_128_GCM_SHA256`，但绝不因此放宽实际协商的业务流量套件。
  - MioCube 端点启用 **`enforce_256bit_traffic`**，由 Noq 在握手阶段直接校验协商结果，对任何非 256-bit 流量套件发送 **`AlertDescription::InsufficientSecurity`** 并中止握手，绝不先放行业务流再事后检查。外层公共中继连接仅作密文盲转，不替代节点间端到端 QUIC 认证与加密。
- **后量子混合密钥交换（PQC）边界**：
  - 混合密钥交换 `X25519MLKEM768` 遵循 iroh 上游演进节奏；当前坚持使用 **`tls-ring`**（`ring`）加密后端，**不为提前开启 PQC 而强行切换 `aws-lc-rs`**，也不自研非标准 PQC 握手或替换既有节点身份签名算法。
- **外部中继 `auth_token` 保密边界**：自建外部盲中继的独立 `auth_token` 严禁拼入公开 `RelayUrl`（URL 查询串/userinfo）、日志输出、诊断包或公开邀请明文，仅作为受保护认证凭据传输与保管。

## 本地 IPC 隔离、内存驻留与日志脱敏不变量

- **本地 IPC 隔离**：Windows 命名管道使用非继承 DACL 掩码 `0x0012019b`（剔除 `FILE_CREATE_PIPE_INSTANCE`）+ `PIPE_REJECT_REMOTE_CLIENTS` + 会话/进程双核验；Linux UDS 使用 `PinnedDirectory` 防路径竞态 + 内核 UID 凭证鉴权，详规见[统一 LocalAPI 与跨平台 CLI](../client/local-api-and-cli.md)。
- **敏感内存驻留缩短**：MioCube 自身持有的私钥、派生密钥、恢复口令、准入秘密、中继 `auth_token`、会话敏感缓冲及 LocalAPI 秘密帧负载均使用 `zeroize` / `Zeroizing` 在释放前清零（明确不把第三方依赖库或操作系统内核副本的物理擦除作为绝对保证）。
- **日志与诊断脱敏不变量**：任何日志、排障摘要、`netcheck` 报告、串流错误文案与 LocalAPI 错误响应均不得输出私钥、恢复口令、准入秘密、`auth_token`、剪贴板/通知正文或未脱敏驱动/本机隐私路径；通知同步与敏感剪贴板严禁流入常规管理快照或 CLI 诊断接口。
