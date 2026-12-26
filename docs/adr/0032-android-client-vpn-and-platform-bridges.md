# ADR-0032：Android 原生宿主持有节点，单非 root VpnService 与平台桥接隔离

Status: accepted
Date: 2026-12-11（2026-12-25 精炼并理清与 ADR-0029 分工）

## 背景与问题（Context）

Android 既不允许普通应用获取 root 或创建多份并发 `VpnService`，又在 Android 15/16（API 36）收紧了前台服务分类、后台剪贴板读取与公开发布存储权限。如果把节点寿命绑在 UI `Activity` 上，切屏或退后台就会反复断网；如果直接套用桌面端全量路由或忽略 `VpnService` 异步撤权／重连竞态，则会引发隧道环回、旧 fd 泄漏或跨网络代次越权转发。

## 决策（Decision）

1. **纯 Kotlin 原生宿主 + `HostService` 独占节点租约 + 独立硬解观看 Activity**：延续 [ADR-0022](0022-native-shell-ux.md) 不引入 WebView／Electron／Java 胶水；`HostService` 持有唯一 `NativeClient` 租约，工作台与远程桌面 `StreamViewerActivity`（硬件 `MediaCodec` 直出 `SurfaceView`）在进程内接入且关闭窗口不停止节点。面向 Android 16，将 `HostService`（`connectedDevice`）与 `MioCubeVpnService`（`specialUse` + 禁用系统 `SUPPORTS_ALWAYS_ON`）拆分为独立前台服务类型，防止系统脱离宿主上下文单独拉起 VPN。
2. **单一非 root `VpnService` 同时承载 L1、4via6 消费与 Wi-Fi 子网提供**：遵循 [ADR-0029](0029-virtual-network-l1-tun-and-l3-subnet-routing.md) 仅安装获准的 L1 主机路由与已批准 4via6 `/96` 站点路由，拒绝裸 IPv4 子网与默认路由；强制 `addDisallowedApplication` 排除自身流量防自环，显式同时声明 IPv4/IPv6 `allowFamily` 保障单栈 VIP 时另一地址族正常联网，并在 `VpnService.prepare()` 之前就拒绝来宾。
3. **三代生命周期防抖与 `fromFd → bindSocket → protect` 防环回**：以 `lease_generation`（约束 VPN 接口与保护权限）、`network_generation`（约束物理 Wi-Fi 绑定身份，防止同名同 IP 跨网络代次越权复用）与 `session_generation`（约束成员流与回包）严格隔离异步回调，并将 `detachFd` 所有权单次移交 Rust `OwnedFd`；Wi-Fi 子网提供端在连接前依次复制句柄、绑定物理 `Network`、调用 `VpnService.protect` 并复核代次，绝不降级至 root、RAW socket 或默认网络回退。
4. **平台隐私边界内的剪贴板与文件桥接**：剪贴板仅在窗口获焦时按来源标记防回环同步；文件发送走 SAF，接收先落私有目录再经事务发布至 `MediaStore.Downloads` 并以回读为准。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：无需 root 即可在 Android 上同时获得后台保活节点、零拷贝硬解串流观控、L1/4via6 虚拟组网与直连 Wi-Fi 子网提供；异步撤权与漫游不会造成 fd 泄漏或旧网络跨代穿透。
- **代价**：受限于系统后台与省电策略，前台服务不承诺深度熄屏持续可达；物理 Wi-Fi 身份确认仅在本进程及当前网络代次有效，切网或重启进程后须重新确认；Android 串流本阶段仅作观看端且不收音频。

## 现行规范（Owning Specs）

- [NSH 客户端与平台宿主](../specs/client/hosts.md)
- [虚拟组网：L1 虚拟 IP 与 L3 子网路由](../specs/services/virtual-network.md)
- [桌面串流与窗口远控](../specs/services/stream.md)
- [剪贴板接力](../specs/services/clipboard.md)
- [文件任务、保存与手动继续](../specs/services/files.md)
