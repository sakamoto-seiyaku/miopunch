# MIOPUNCH-208 Windows 檔案選擇器刷新修正

2026-11-29，MioCube 分享頁的 Windows 原生選擇器偶爾在按下「開啟」後正常關閉，畫面卻沒有顯示待送檔案或目標按鈕。合格設備由 `HashMap` 遍歷得出，同一組設備的順序也可能在輪詢時變動，讓 NSH 判定快照有變並重建分享畫面。原先負責等待對話框結果的任務掛在按鈕所屬的畫面 owner 下，重建時被取消。

修正提交 `9eadf784` 將等待任務改由 App owner 持有，並按設備 ID 排序分享快照中的合格接收方。對話框結果只建立本機待送選擇，使用者點名目標時仍會重查授權。 [選擇器與回歸測試](../../../platform/nsh-onboarding/src/file_picker.rs) · [分享面板](../../../platform/nsh-onboarding/src/shares.rs)

NSH 回歸測試 `selected_path_reaches_share_screen_after_refreshes` 先開啟單檔對話框，再讓畫面依序完成兩次相隔 2 秒的刷新，最後向同一個對話框送回路徑。舊版的已選路徑顯示斷言失敗，修正版用同一斷言通過。Windows GNU x86_64 的 `MioCube-Onboarding.exe` 以 `--locked --offline` 建置成功，Cargo 耗時 17.44 秒，702 個產物沿用快取、2 個重建。獨立部署副本為 303,216,952 位元組。

使用者在 MAIN 開啟修正版的 Windows 原生選擇器，保持開啟跨過數次刷新，再選檔並指定 LAPTOP。MAIN 顯示 `报价单 (3).pdf`，回執為「已保存 · 616 / 616 字节」。在 LAPTOP 獨立讀取系統下載資料夾，`报价单.pdf`、`报价单 (2).pdf` 和 `报价单 (3).pdf` 各自與來源逐位元組相同，前兩份內容維持原樣。另一台已授權且啟用接收的設備 C 前後狀態相同，沒有傳輸任務或收到的檔案。
