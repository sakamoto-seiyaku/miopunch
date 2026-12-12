# 0032 · Android 原生宿主持有节点，VPN 仅作成员和子网消费端

2026-12-11。延续 [ADR 0022](0022-native-shell-ux.md)：工作台使用 NSH 原生后端，Android 服务、Activity 和系统桥接只用 Kotlin，不引入 WebView、Electron 或 Java 宿主代码。

## 节点不随 Activity 重建

`HostService` 独占唯一的 `NativeClient` 租约；工作台在进程内接入服务，不再创建节点。远程桌面由 `StreamViewerActivity` 使用硬件 `MediaCodec` 解码，直接输出到 `SurfaceView`，避免逐帧拷贝到工作台。关闭工作台或观看窗口不停止节点。启停与后台租约见[宿主规范](../specs/client/hosts.md#节点归属和平台宿主)。

面向 Android 16（API 36），`HostService` 使用 `connectedDevice` 前台服务维持设备连接；`MioCubeVpnService` 单独使用 `specialUse`，以 `android.permission.BIND_VPN_SERVICE` 限制绑定。清单声明相应的前台服务权限并说明 VPN 的特殊用途；启动前满足所选[前台服务类型](https://developer.android.com/develop/background-work/services/fgs/service-types)的条件。清单对 `MioCubeVpnService` 声明 `android.net.VpnService.SUPPORTS_ALWAYS_ON=false`，不允许系统脱离 MioCube 宿主上下文单独拉起 VPN。VPN 授权只决定能否建立系统接口，不授予成员身份或网络访问权。

## 只把明确接受的流量送入 VPN

Android 使用确定性 IPv4 `/32`、IPv6 `/128` VIP 参与 L1，按需安装对端主机路由。L3 只消费已批准且本机接受的 4via6 站点 `/96`。私有 JNI 保留结构化路由意图；Rust 与 Kotlin 分别校验 L1 单播主机路由及 L3 的规范 `/96`（活动地址池 ULA `/48`、`0x4601`、非零 `site_id`），拒绝普通 IPv6 `/96` 和用途、地址族、前缀不符的组合。与 [ADR 0029](0029-virtual-network-l1-tun-and-l3-subnet-routing.md) 的 Windows 相同，Android 无法保证物理前缀优先（`guarantees_physical_precedence = false`）；即使当前无重叠，也不安装裸 IPv4 子网路由。不发布 LAN、不执行 SNAT，不安装 `0.0.0.0/0` 或 `::/0`。

Guest 在成员会话能力协商、策略校验和数据面入口三层均被拒绝。Android 在调用 `VpnService.prepare()` 前就拒绝 Guest，服务入口也复核成员资格；Guest 不会看到 VPN 授权对话框。每次建立接口前必须调用 `VpnService.Builder.addDisallowedApplication(packageName)`，让内核把 MioCube 自身流量排除在 VPN 之外；无法排除就不建立。外层 `netwatch`／`iroh` 同时从地址发现和候选拨号中排除自身 TUN 和整个活动地址池。

## 接口重建与撤销

`TunDriver` 先登记驱动，取得至少一个 VIP 后才建立接口。每次用完整的地址、路由和固定 MTU `1280` 配置 [VpnService.Builder](https://developer.android.com/reference/android/net/VpnService.Builder)。显式调用 `allowFamily(AF_INET)` 与 `allowFamily(AF_INET6)`，使只分配单栈 VIP 时未被具体路由匹配的另一地址族流量仍可正常联网。

每个 VPN 租约使用进程内单调递增、不可复用的 `lease_generation`，贯穿 Kotlin `MioCubeVpnService`、JNI 和 Rust Android TUN 驱动。重配先关闭旧 fd 并等旧服务退役，再登记下一代；异步 `onRevoke()`、旧实例 `onDestroy()` 和延迟关停只能关闭匹配的建立中或活跃租约。`establish()` 成功后，`detachFd()` 的所有权通过独立于元数据的 JNI 返回值一次性交给 Rust `OwnedFd`，再以非阻塞模式注册到 `AsyncFd`；元数据或配置失败也必须由当时的唯一所有者释放 fd。JNI 留在宿主内，不进入节点库。

VIP 或路由变化时以新租约应用整份配置并唤醒 TUN 读写，不拆除共享连接或活动串流；VIP 改变仍可能中断使用旧地址的流。两个 VIP 都撤回时关闭 fd，直到重新取得地址才可建接口。真实接口名或 ifindex 暂不可得时标为待确认，禁止猜测 `"tun0"`；继续以地址池与目的前缀防环，收到匹配当前代次及 VIP 的 `LinkProperties` 后就地回填真实标识，无须重建 TUN。

- **用户关闭**：工作台和通知栏「关闭组网」都走持久控制面 `set_enabled(false)`，保存停用偏好、拆除数据面并清除撤权状态。
- **系统撤权**：`onRevoke()` 立即关闭当前租约的数据面，保留启用偏好并报告 `Revoked`，等待用户重新授权。
- **随宿主停止**：结束当前租约，不更改启用偏好，也不把停止标成撤权。

`ConnectivityManager` 向 Android `netwatch` 发布网络和链路快照或使其失效，区分有效的空网络与快照不可用。当前活跃节点据此刷新虚拟组网的重叠判断，并异步触发 iroh `Endpoint::network_change()` 与 TCP 载体刷新；不持虚拟组网锁，不在 Kotlin 主线程等待。物理前缀只用于重叠检查，不作为 Android 可提供的子网。

## 剪贴板与文件

- **剪贴板**：仅在有效会话和窗口获焦时接入系统剪贴板。按条目标识判定变化，用来源标记防回环；恢复焦点时新复制的本机条目优先。监听、敏感项和待写规则见[剪贴板规范](../specs/services/clipboard.md#android-剪贴板)。
- **文件**：发送通过 SAF 取得用户所选文档，接收先保存于应用私有目录，再由独立事务发布到 `MediaStore.Downloads` 的 `Download/MioCube/`。完成通知以发布后回读的文件为准，见[文件规范](../specs/services/files.md#android-文件工作台与公开发布)。
