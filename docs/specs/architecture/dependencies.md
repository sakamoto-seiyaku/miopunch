# 应用、依赖分工与兼容范围

MioCube 是直接基于修改版 p2panda 与 iroh 构建的产品应用（架构权衡见 [ADR 0019](../../adr/0019-miopunch-application-on-p2panda-and-iroh.md)，融合复盘见[修改版融合架构复盘](../../research/2026-11-28-fork-architecture-review.md)），不另交付一层独立 MioCube SDK。p2panda 负责签名记录、摄取、同步、持久化和授权基础；全网选择联系谁与单个对端怎样建路分别调度。底层库的 `NetworkId`、topic 或通用 `Manage` 权限不直接等价于产品成员资格。

应用向融合端点提供目标身份、当前准入与资源许可、联系入口及其偏好、节点维护预算。旧 MQTT／IRC 验证通道已退役，不再充当载体或回退。融合端点独占本次建连、候选交换与探测、时钟和取消、轮次名额、socket 及原连接的验证与换路；应用和各业务仅使用连接与流，资源撤销始终即时生效。只有显式启用融合的端点采用这套策略。

## 本地 `vendor/*` 分工现状

仓库通过 `[patch.crates-io]` 维护 10 个网络与同步核心 `vendor/` 工作区成员，另加 1 个冻结的浏览器执行器补丁包 `vendor/js-sys`（原 `vendor/iroh-mdns-address-lookup` 已物理移除并内化为工作区叶包 `crates/miocube-mdns`）。完整薄钩子位置、不变量与守护单测登记在 [`vendor/PATCH_LEDGER.md`](../../../vendor/PATCH_LEDGER.md)：

| 分组 | `vendor/` 包与基线版本 | 核心分工 |
| --- | --- | --- |
| 传输与融合端点 | `iroh 1.6.0`、`iroh-relay 1.6.0`、`noq 1.6.0`、`noq-proto 1.6.0` | 受限准入端点（`RestrictedEndpoint`）、成员共享会话与首拨融合、多路径同路 `PATH_ACK` / `StreamAffinity`、256-bit TLS 1.3 强制校验、BBRv3 与子基线 PLPMTU 防塌陷、按路背压中继发送与可撤回 `VN` DATAGRAM 队列。 |
| 网卡感知与发现 | `netwatch 0.20.3`、`portmapper 0.20.3`、`swarm-discovery 0.6.6` | 三层地址作用域（`PrivateLan / Public / Overlay`）、`physical_regular_ips()` 过滤虚拟适配器、多 VPN 路由感知与物理网卡旁路接口绑定、PCP/NAT-PMP/UPnP 路由器端口映射热切、局域网 mDNS 发现。 |
| 授权与同步 | `p2panda-auth 0.8.2`、`p2panda-net 0.8.2`、`p2panda-sync 0.8.2` | 因果前态授权检查与 `Arc` HAMT 成员快照、受限端点接入与本地 mDNS 桥接、并发双向同步防死锁及 WASM 无 SQLite 依赖隔离。 |
| 浏览器执行器 | `js-sys 0.3.106`（冻结，绑定 `wasm-bindgen 0.2.129`） | 浏览器微任务队列 `10 ms` 预算让出至宏任务，以及 `PromiseState` / `TypedArray` 安全复制补丁。 |

升级上游时须逐项核销 [`vendor/PATCH_LEDGER.md`](../../../vendor/PATCH_LEDGER.md)，保留必要修复与显式融合入口，删除已由上游提供的等价实现。原生与浏览器均使用选定传输栈的拥塞控制（见[传输拥塞控制与宿主调度](scheduling.md)），KCP 与另移植 Brutal 不属于网络基线；FakeTCP 仍是[已暂缓的历史研究方向](../../../archive/design-history/2026-10-03-fake-tcp-principle-research.md)，不作为当前载体。

`miocube-core` 实现节点备份与创世恢复卡的类型化加密信封，依赖 `argon2`（`alloc`、`zeroize`）、`chacha20poly1305` 与 `zeroize`；宿主负责持久化与 OS 密钥保护。安全与密码学边界见[本机信任边界与传输安全基线](security.md)与[会话规范](../network/session.md#受保护传输的套件)。

## 兼容面

**MioCube 测试阶段，成员联网按同版产品验收。** 原生端与浏览器端必须互通，现有 iroh 公共 relay 必须可用。不要求新旧测试节点混跑、与其他 iroh 应用互通，或让普通库调用方不改源码即可用修改版 iroh／Noq 替换上游库。后续成员联网改动沿用此规则，不为旧版保留协议回退，也不为普通上游调用方冻结内部接口或默认值。

同版产品实际使用的接口、默认值与协议按调用方和用户行为验收；普通上游 iroh 可作同设备同网络性能对照，不构成产品接口约束。涉及共享源码时同步核对 WASM 构建，共同协议仍须同版原生与浏览器实测互通。

p2panda 保留旧错误类型，新检查采用独立错误类型；旧 selector 保留原调用语义，连接级选择采用新入口。`p2panda-net` 缺少地址时的原行为及 native／browser 的 sync、store 能力仍在验收范围内。通用缺陷修复以实际证据为依据，不为兼容而恢复已确认的缺陷。
