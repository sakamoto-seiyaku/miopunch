# MioCube NSH 节点目录所有权修正

2026-11-29，在 Windows MAIN 上，独立进程持有一次性节点的 `node.host-lock` 后，MioCube `9eadf784` 仍打开节点并进入恢复卡页面，所有权断言失败，退出码为 1。观察只使用 Windows 文件锁，另一次加锁返回 `ERROR_LOCK_VIOLATION`。测试期间只有一个节点进程访问该目录，未导出恢复卡。`9050f2c9` 与该 Windows 构建的源码相同。

NSH 控制器原先直接打开 `NativeClient`，绕过了 CLI 和 `ClientHost` 共用的目录租约。`2a8bf3e2` 让控制器在打开节点前获取 `HostLease`，并在新建、加入、配对以及窗口隐藏期间继续持有。`be208a40` 让已有节点打开失败时释放临时租约，使已暂停的换机源仍可由离线换机命令处理。 [NSH 控制器](../../../platform/nsh-onboarding/src/node.rs) · [共用租约](../../../src/client_host.rs)

在同一个 Windows 临时节点上，`be208a40` 通过以下检查，观察程序退出码为 0。

- 独立持锁时，MioCube 显示目录已有宿主，未进入恢复卡页面。
- 释放外部锁后，MioCube 正常打开节点。关窗后原进程仍在，独立进程依然无法获取锁。重开显示同一个窗口。
- 在 Windows 托盘选中「退出 MioCube」，原进程正常退出。独立进程随后取得锁，释放后 MioCube 再次正常打开同一个节点。
- 给测试节点加上暂停换机标记后，MioCube 拒绝普通打开。错误窗口仍显示时，独立进程已能取得锁。

最终用共享缓存和既有 MinGW 工具链执行 `cargo build --locked --offline --manifest-path platform/nsh-onboarding/Cargo.toml --target x86_64-pc-windows-gnu --bin MioCube-Onboarding --jobs 3`。构建退出码为 0，耗时 12.79 秒，702 个产物沿用缓存，2 个重建。303,232,981 字节的部署副本在 Windows 上逐字节核对。Standards 审查未发现问题，Spec 复核确认失败后释放租约的修正。文件分享沿用已通过的实机验收。 [Windows 文件分享证据](../mio208-windows-picker-refresh-2026-11-29/README.md)
