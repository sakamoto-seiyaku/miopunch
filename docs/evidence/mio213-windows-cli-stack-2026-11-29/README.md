# MIOPUNCH-213 Windows CLI 堆疊溢位修正

2026-11-29，MioCube 的 Windows `miopunch-client.exe`（`38e524a2`）在 LAPTOP 以 `create DATA_DIR RESOURCES` 啟動並送出 `ready`，收到首條 `export_recovery_card` 後以 `0xC00000FD` 退出。PE 為主執行緒保留 2,097,152 位元組堆疊。從 CLI 入口到共用命令分派的五個巢狀框架已合計 2,133,496 位元組。

Windows CLI 沿用桌面宿主的 8 MiB 堆疊大小，在專用執行緒建構及執行原命令流程，Tokio 工作執行緒也使用 8 MiB。Windows GNU x86_64 的 `miopunch-native-tools --bin miopunch-client` 以 `--locked --offline` 建置成功，Cargo 沿用 527 個產物，重建 1 個。 [CLI 入口](../../../src/bin/miopunch-client.rs#L122) · [Windows 桌面節點](../../../platform/nsh-onboarding/src/node.rs#L89)

MAIN 使用相同資源設定與全新的專用目錄，執行 224,498,491 位元組的修正產物，SHA-256 為 `ceaeed994d3f77b89977f476c90140f9cad88c15a49faa06105a30069192211f`。原生 Windows stdin/stdout 依序收到 `ready`、首條 `export_recovery_card` 成功回覆與非空的本機檔案、`acknowledge_recovery_saved` 成功回覆、顯示同一節點與兩項恢復旗標的 `status`，以及 `stop` 成功回覆。程序以 0 退出，stderr 為空，部署副本、節點資料與恢復卡一併清除。驗證在無視窗的程序中完成。
