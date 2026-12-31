# MioCube 入网与授权实验

Windows 和 Android 共用 NSH v0.11.1 原生界面与 Rust 节点。实验使用独立的
`org.miocube.onboarding` 数据和链接注册，保留同一实验安装里的设备身份。

首次打开可以创建网络并导出恢复卡，也可以打开或粘贴邀请链接加入。已有管理员
可给新设备显示邀请二维码，也可以扫描新设备显示的配对二维码，把邀请发回去。
Android 提供相机扫码。Windows 可以读取一张二维码图片，或粘贴完整链接。
批准加入后，在设备列表里验证两端身份与角色。创世设备可以逐项确认任命、
撤销管理员和移除设备。普通管理员可以发出自己的邀请、批准申请和移除普通成员。

产品宿主与特权进程边界见 [ADR-0022](../../docs/adr/0022-native-shell-ux.md)、[ADR-0028](../../docs/adr/0028-windows-service-desktop-agent-and-user-companion.md) 与 [ADR-0032](../../docs/adr/0032-android-client-vpn-and-platform-bridges.md)。

## 构建

从有共享 Cargo 缓存的 MioCube 主工作区运行 `scripts/cargo_cache.py`，
用 `--manifest-path` 指向实验工作树下的本目录。Windows 使用仓库现有
x86_64-pc-windows-gnu 编译器包装器，构建 `--bin MioCube-Onboarding`。
Android 使用现有 aarch64-linux-android linker，使用 `cargo rustc --lib --crate-type cdylib`。
两个目标都使用 `--locked --offline`。

调试界面和视图状态时，选用 `--lib --no-default-features`：组件树、二维码、
诊断和托盘菜单仍可测试，节点显示为不可用，不会启动协议栈或连接后台服务。
构建产品宿主时保留默认的 `host-runtime`；Windows 可执行文件需要此特性。

在仓库根目录运行 `rtk proxy python3 scripts/build_nsh_android.py --debug`，生成 arm64 调试签名 APK，仅供本地 QA，不用于公开或正式发布。
`android/package.py` 用 `javac` 编译锁定修订的 NSH Android Java 源码，同一批类文件既供 Kotlin 编译使用，也由 D8 生成主 DEX。
脚本将 Kotlin DEX 和 arm64 Rust 动态库打入 APK，检查 ELF 与 ZIP 的 16 KiB 对齐，并复核 APK 签名；直接运行时可用 `--help` 查看工具与调试 keystore 参数。
