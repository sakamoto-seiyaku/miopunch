# ADR-0032：Android 原生宿主持有节点，单非 root VpnService 与平台桥接隔离

Status: accepted
Date: 2026-12-25

## 背景与问题（Context）

Android 既不允许普通应用获取 root 或并发运行多份 `VpnService`，又在 Android 15/16（API 36）收紧了前台服务类型、后台剪贴板读取与公共存储写入权限。若将节点生命周期绑定在 UI `Activity` 上，切屏或退后台即会断网；若在 `VpnService` 异步撤权与切网回调中缺乏代次隔离，则会引发隧道自环、旧 fd 泄漏或跨 Wi-Fi 网络越权转发。

## 决策（Decision）

1. **纯 Kotlin 原生宿主 + `HostService` 独占节点租约 + 独立硬解观看 Activity**：延续 [ADR-0022](0022-native-shell-ux.md) 不引入 WebView／Electron；`HostService` 独占唯一 `NativeClient` 租约，工作台与远程桌面 `StreamViewerActivity`（硬件 `MediaCodec` 直出 `SurfaceView`）在进程内接入且关窗不断网。面向 Android 16，将 `HostService`（`connectedDevice`）与 `MioCubeVpnService`（`specialUse` + 禁用系统 `SUPPORTS_ALWAYS_ON`）拆分为独立前台服务类型。
2. **单一非 root `VpnService` 统一承载 L1、4via6 消费与 Wi-Fi 子网提供**：遵循 [ADR-0029](0029-virtual-network-l1-tun-and-l3-subnet-routing.md) 仅安装获准的 L1 主机路由与已批准 4via6 `/96` 站点路由，拒绝裸 IPv4 子网与默认路由；强制 `addDisallowedApplication` 排除自身防自环，显式同时声明 IPv4/IPv6 `allowFamily`，并在 `VpnService.prepare()` 前硬拒来宾。
3. **三代生命周期防抖与 `fromFd → bindSocket → protect` 防环回**：以 `lease_generation`、`network_generation` 与 `session_generation` 严格隔离异步回调，并将 `detachFd` 单次移交 Rust `OwnedFd`；Wi-Fi 子网提供端在连接前依次复制句柄、绑定物理 `Network`、调用 `VpnService.protect` 并复核代次，绝不回退默认路由或 root／RAW socket。
4. **平台隐私边界内的剪贴板与文件桥接**：剪贴板仅在窗口获焦时按来源标记防回环同步；文件发送走 SAF，接收先落私有目录再事务发布至 `MediaStore.Downloads` 并以回读为准。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：免 root 即可在 Android 上同时获得后台保活节点、零拷贝硬解串流观控、L1/4via6 虚拟组网与物理 Wi-Fi 子网提供，切网与撤权不产生 fd 泄漏或跨代穿透。
- **代价**：受系统省电策略约束，前台服务不承诺深度休眠下永久保活；物理 Wi-Fi 身份确认仅在当前进程与当前网络代次有效；Android 端串流仅作观看端。
