# MioCube 模块规范

开发、拆票或核对验收时，先查负责该行为的模块规范。跨模块操作沿正文链接查阅：例如，跨屏拖放由桌面输入确定落点，由文件任务确认保存，短断网时由可靠业务通道接回原对象。

全仓规范与[术语表](../../GLOSSARY.md)、[架构决策记录（ADR）](../adr/README.md)保持**五大模块同构**。一手调研见[技术调研档案](../research/README.md)，轻量基线摘要与性能门槛见[基线验收摘要](../evidence/README.md)。

## 身份与授权（`identity/` · 7 篇）

- [网络身份、创世凭证与恢复卡](identity/genesis.md) — 节点与网络身份派生、创世根凭证及默认口令加密恢复卡契约。
- [成员、管理记录与状态复制](identity/authorization.md) — p2panda 因果前态授权图、角色变更、成员撤权与全网配置同步。
- [加入网络与邀请码核销](identity/join.md) — 一次性邀请、预授权码（precode）核销、待审批队列与入网阶段状态机。
- [准入秘密的证明、交付与轮换](identity/secret.md) — 共同准入秘密的受限握手证明、交付边界与多阶段轮换确认。
- [私网迁移：先验证目的网，再退出来源网](identity/network-migration.md) — 节点在两个私网间安全迁移的先验后退顺序与失败回滚。
- [换机：迁移同一节点](identity/replacement.md) — 保留原节点身份的加密换机包导出、导入验签与源端退役流程。
- [服务访问、单一 ACL 与限时来宾](identity/access.md) — 正式成员减法 ACL、显式拒绝优先合并、服务总开关与默认拒绝的限时来宾模型。

## 网络与路径（`network/` · 7 篇）

- [受限联系与业务放行](network/contact.md) — 准入前受限控制面握手、禁 0-RTT 交付与业务连接放行边界。
- [资源许可、维护预算与原生首拨](network/dial.md) — 公共/外部设施资源许可、并发拨号席位、观测预算与首拨调度。
- [路径资格、维护与换路](network/paths.md) — `PrivateLan / Public / Overlay` 作用域排序、多 VPN 物理网卡直绑旁路、探测与无感换路。
- [共享成员会话、待命与按流分路](network/session.md) — 同网成员单一共享 QUIC 会话、双端互拨裁决、主动待命与并发业务按流负载均衡。
- [分级数据中继：专职节点、成员机会转发与外部中继](network/relay.md) — 控制面与数据面解耦、四级选路阶梯（`P0..P3`）、全网治理与中继背压验收。
- [可靠业务通道：配对、背压与接回](network/channel.md) — 面向文件、剪贴板虚拟文件、终端与转发的配对流、有界背压与断链原对象接回。
- [增强 UDP 的特征、打法与预算](network/udp.md) — 对称 NAT 映射观测、打洞窗口、TTL/端口预测策略与时间预算边界。

## 业务服务（`services/` · 9 篇）

- [文件任务、保存与手动继续](services/files.md) — 跨设备文件传输任务、用户态数据面缓冲、断点续传与 Android SAF/MediaStore 发布。
- [剪贴板接力](services/clipboard.md) — 文本/图片/虚拟文件双向剪贴板同步、防回环标记与秘密条目过滤。
- [跨设备通知同步](services/notifications.md) — 成员专属通知采集、脱敏预览、动作回传与宿主权限隔离。
- [桌面键鼠与跨屏拖放](services/input.md) — 物理边沿跨屏键鼠接力、输入仲裁、安全逃生热键与跨屏文件拖放。
- [桌面串流与窗口远控](services/stream.md) — 四通道硬件低延迟桌面串流、单设备画质上限、系统音频回环与多端观看控制。
- [TCP 与 UDP 端口转发](services/forwarding.md) — 本机 `127.0.0.1` 端口暴露（`serve`）与远端目标映射（`forward`）及范围约束。
- [虚拟组网：L1 虚拟 IP 与 L3 子网路由](services/virtual-network.md) — 共享 QUIC DATAGRAM 隧道、确定性 L1 VIP、三闸门 L3 子网路由与 4via6 地址转换。
- [经节点代理访问内网 Web](services/web.md) — 经授权成员节点代理访问远端内网 HTTP 服务的流式响应与原生浏览器隔离边界。
- [远程终端与保留的工作区](services/terminal.md) — 交互式远程 Shell、命名工作区保活重连与命令退出码回传。

## 客户端与宿主（`client/` · 4 篇）

- [NSH 客户端与平台宿主](client/hosts.md) — Windows 三进程特权分离与安装回滚、Android 16 原生桥接、Linux 桌面/daemon 与浏览器 WASM 宿主边界。
- [产品界面规范（UI v4）](client/ui-v4.md) — 渐进披露三透镜、主题引擎与动态强调色、三平台原生皮肤、设备卡片与面板红线及单源品牌图标规范。
- [因果连接体检、链路信息与日志](client/diagnostics.md) — Fact-over-Probe 因果体检 DAG（`N0..N4`）、纯内网免误报、串流 4 秒防抖卡顿归因、手工 Ping、测速与脱敏日志。
- [统一 LocalAPI 与跨平台 CLI](client/local-api-and-cli.md) — Windows 命名管道与 Linux UDS 鉴权隔离、MCIP v2 帧协议、流租约、错误码/退出码与 `miocube` CLI 全命令族。

## 系统架构与安全（`architecture/` · 3 篇）

- [应用、依赖分工与兼容范围](architecture/dependencies.md) — 修改版 `vendor/*` 分工边界、上游升级核销原则与同版产品兼容面。
- [传输拥塞控制与宿主调度](architecture/scheduling.md) — BBRv3 拥塞控制、Noq 发包节奏、DATAGRAM 仲裁与浏览器 WASM 执行器让出预算。
- [本机信任边界与传输安全基线](architecture/security.md) — 无人值守启动 OS 信任边界、落盘存储策略、严格 256-bit TLS 1.3 流量套件、PQC 演进与脱敏不变量。

---

活跃需求、排期与阶段验收由 Cartographer 团队 **`MIO`**（当前主线项目 `v0.1 初版发布`）追踪；早期 Plane 史诗工单 `MIOPUNCH-14/107/207/240` 等全部 305 条历史记录已离线归档至 [archive/plane-miopunch-export/](../../archive/plane-miopunch-export/README.md)。性能门槛沿用 [237 冻结门槛](../evidence/member-relay-performance-thresholds-237.json)，并发判定与实测结论见[分级数据中继验收](network/relay.md#并发容量与证据)。
