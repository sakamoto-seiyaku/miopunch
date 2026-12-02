# MioCube 剪贴板、文件与键鼠接力（临时讨论稿）

**本轮行为范围已由用户确认，`grill-with-docs` 讨论完成。** 后续规格以此处的行为约定为依据，平台能力与联动效果留待实机验证。

2026-11-29。几台自有设备用起来像一台机器：在 A 复制，把鼠标移到 B，就能在 B 原来打开的应用里粘贴。剪贴板的体验以 Apple「通用剪贴板」为准，键鼠越界与跨屏拖放以 Apple「通用控制」为准。Windows、Linux 和 Android 根据平台能力接近这套体验。开源项目用于参考具体实现。沿用已选的网络底层和技术栈，按关联行为逐项推进。[Apple 通用剪贴板](https://support.apple.com/zh-cn/102430) · [Apple 通用控制](https://support.apple.com/zh-cn/102459) · [11 月 25 日跨设备协作讨论稿](2026-11-25-cross-device-collaboration-discussion.md#日常协作)

## 已确认的行为

- **接力与定向分享的范围。** 自动剪贴板接力以该服务的有效授权决定参与设备，异地的已授权设备也可以参与。用户明确选中目标时，这次分享的通知和内容都只发给选中的设备。例如从 Windows 资源管理器分享一份文件，选择 B，这份文件就只发给 B。
- **接收文件的位置和名称。** 定向分享的文件默认存到接收端的系统「下载」目录，用户可以在接收端更改默认接收文件夹。自动保存时沿用原文件名；若已有 `报价单.pdf`，保留已有文件，新副本使用第一个空闲名称，如 `报价单 (2).pdf`、`报价单 (3).pdf`。传输编号仅用于内部识别。若用户把文件拖入或粘贴到指定文件夹，则存到该文件夹。
- **一次选择的文件。** 定向分享、复制粘贴和桌面跨屏拖放都支持单个文件、一次选中的多个文件、整个文件夹。传文件夹时保留原文件夹名和子目录层级。最先验证 Windows 双机的单文件场景，随后逐项接入多选和文件夹。
- **Windows 文本粘贴。** A 复制时静默通知已授权设备。B 上第一次有程序索取文本，MioCube 才从 A 取正文。用户照常按 Ctrl+V 或右键粘贴，用 B 自己的键盘也可以。允许剪贴板历史工具提前读取并触发传输；其他设备各自在需要时取。这里只约定了 Windows 文本。原讨论稿还列有 HTML、图片、文件，以及 Android 的系统分享入口。[Windows 延迟呈现](https://learn.microsoft.com/en-us/windows/win32/dataxchg/clipboard-operations#delayed-rendering)
- **Android 系统剪贴板接力。** MioCube 在 Android 上接入系统剪贴板需要用户授予 Shizuku 权限。目标体验是在电脑复制后，用户可以在手机当前应用里照常粘贴。无障碍服务暂缓。
- **从 Android 分享文字。** 在手机地图里选中地址，点「分享 → MioCube」，手机侧操作即完成。已获准参与剪贴板接力的设备收到通知，用户可以直接在电脑的聊天框按 Ctrl+V。接收设备第一次索取时才传正文，手机端省去逐次选择目标设备的步骤。
- **键鼠越界。** 本轮面向 Windows 和 Linux 桌面，目标组合是两台 Windows 和一台 Linux。Android 键鼠接力暂缓。首次按桌上实际摆放排列设备并保存。以后指针按这个排列越界，键盘跟随指针；重连后沿用原排列，搬动设备时再调整。设备锁屏或睡眠时断开，恢复可用后可重连。文件传输期间可以继续操作键鼠。[Apple 通用控制](https://support.apple.com/zh-cn/102459) · [原讨论稿](2026-11-25-cross-device-collaboration-discussion.md#日常协作)
- **文件粘贴。** 在 B 的「项目」文件夹粘贴 A 的文件，这笔复制的目标就定在「项目」。传到一半把鼠标移回 A，或复制一段新文字，原文件仍传到 B 的「项目」里。短时断线能恢复时，继续同一笔传输。
- **文件跨屏拖放。** 在 A 的文件管理器按住文件，越过屏边时只向 B 预告文件名等必要信息，让 B 能显示正在拖哪个文件。在 B 可接收的文件夹或应用内落点松手后，才开始传文件内容。例如把 PDF 拖进另一台电脑的邮件草稿，作为附件加入草稿。松手前按 Esc 或拖回 A，就取消此次跨机投放。系统分享、文件管理器发送和明确的分享区域也保留各自的入口。

## 从现有实现接起

当前剪贴板是显式指定一个对端、直接推送纯文本，Windows 与 Linux X11 已测过双向读写。文件已有流式收发、保存回执、取消和续传；原生接收端按配置的目录保存。跨屏拖放需要接上键鼠控制、源端实际拖起的文件，以及接收端松手时的落点。当前成员业务流中已有文件和剪贴板，尚无键鼠服务。[剪贴板实测](2026-10-24-system-clipboard-implementation.md#2026-10-29-windows-entry-and-explicit-deferral) · [文件验收](../evidence/file-transfer-2026-10-23/README.md) · [原生保存入口](../../src/native_file_transfer.rs#L46) · [成员业务流](../../src/member_service.rs#L37)

当前文件模块把传输编号加到保存名中，发送端也以带编号的名字核对回执。实施原文件名保存时，需要同步调整接收端命名和发送端回执校验。[接收端命名](../../src/file_transfer.rs#L118) · [发送端回执校验](../../src/file_transfer.rs#L215)

## 跨屏拖放的实现参考

优先参考 **Osdrop**。它在 Windows 接收端的指针下重建原生拖放，由 Explorer 处理悬停和松手；**R-ShareMouse** 提供另一种文件夹方案，通过 Explorer 识别松手处的实际目录，再发起复制。后者的公开验证记录仍把 Windows 双机实际拖动列为待验。[Osdrop Windows 实现](https://github.com/akinalpfdn/osdrop/blob/main/windows/engine/src/drag/drag_bridge.cpp#L425-L473) · [R-ShareMouse 拖放指南](https://github.com/a1112/R-ShareMouse/blob/main/docs/guides/cross-device-file-drop.md)

首个拟验证的场景是 **Windows 双机、单文件、两个普通资源管理器窗口**。成功时文件出现在松手的文件夹；松手前拖回 A 或按 Esc 可以取消；大文件开始复制后键鼠仍可继续使用。随后本阶段还要用一个支持本地文件拖放的应用验证应用内落点，例如在 B 的邮件草稿中独立看到从 A 拖入的 PDF 附件。

**Mickey v0.6.0** 支持 Windows 和 Linux 桌面间双向键鼠接力，任一台都可提供键鼠。项目记录了 Windows 10、Hyprland、Cinnamon/X11 的越界结果，以及 GNOME、KDE Plasma、COSMIC 和 Sway 的虚拟机越界结果。可参考它的屏幕排列、多文件和整个文件夹跨机复制粘贴。[键鼠行为](https://github.com/EduardoMG12/mickey/blob/v0.6.0/README.md#what-it-does) · [上游实测范围](https://github.com/EduardoMG12/mickey/blob/v0.6.0/README.md#tested-on) · [文件粘贴发布说明](https://github.com/EduardoMG12/mickey/releases/tag/v0.6.0)

Mickey 的普通接收缓存用独立子目录隔开每批文件。接收时文件临时带 `.mickey-part` 后缀，校验后使用原文件名；只有接收位置的名字已被占用时，才选用如 `报价单 (2).pdf` 的空闲名称。这个重名规则是 Mickey 的实现参考。[缓存目录](https://github.com/EduardoMG12/mickey/blob/v0.6.0/crates/mickey/src/clipboard/received.rs) · [接收端命名与测试](https://github.com/EduardoMG12/mickey/blob/v0.6.0/crates/mickey/src/transfer/receive.rs)

**FreeRDP** 可参考目标应用索取内容时的系统回调。PowerToys Mouse Without Borders 保留作次要实现参考，用户以前常用时遇到过频繁掉线。[FreeRDP 延迟读取实现](https://github.com/FreeRDP/FreeRDP/blob/3.33.1/client/Windows/wf_cliprdr.c#L1344-L1364)

## 已确认的键鼠中断与恢复行为

用 A 的键鼠操作 B 时，短暂网络波动或底层换路期间，只要原接力能继续，光标、键盘焦点和正在进行的拖动就留在 B。

B 锁屏、睡眠或接力确认中断时，键鼠回到 A。B 取消尚未松手的跨屏拖动，释放本次接力按下的键和鼠标按钮。已经松手并开始复制的文件沿用原任务的续传规则。B 恢复可用后自动重连，键鼠仍留在 A，直到用户再次把指针推过屏边。

体验参考 Apple「通用控制」。Apple 说明设备睡眠会断开，启用自动重连后，附近已唤醒、解锁的设备可重新连接。上文短暂波动时保留拖动、重连后由用户再次越界，是 MioCube 的行为约定。[Apple 通用控制说明](https://support.apple.com/zh-cn/102459)

## 按住鼠标越界时参考 Apple 通用控制

Apple 通用控制允许把可拖动的项目直接拖到另一台设备。能否放下取决于指针所在的位置能否接收该项目：例如，照片可以拖进 iPad 的「信息」，文件可以拖进「文件」App。当前位置无法接收时，拖动项目旁显示禁止符号，用户可以继续移向可接收的位置。[Apple 通用控制的跨设备拖放说明](https://support.apple.com/zh-cn/102459)

MioCube 先把这套体验用在两个 Windows 资源管理器窗口之间。文件越界时显示拖动信息，落点不可接收时显示禁止符号；在有效文件夹松手才开始复制，在禁止位置松手则结束这次拖动。

从空白处框选文件、按住鼠标拖选文字、拖动滚动条时，指针碰到相邻设备边缘会怎样，Apple 的公开通用控制指南没有说明。这三种手势的越界表现留待 Apple 实机对照。Win↔Win 拖动窗口标题栏沿用 MioCube 单独讨论的远端窗口行为。[远端窗口讨论](2026-11-25-cross-device-collaboration-discussion.md#串流与外设)

## 已确认：先复制，再唤醒另一台设备粘贴

Apple 的通用剪贴板把一次复制的内容短时提供给附近设备；在任一设备再次复制会替换当前内容。公开说明没有明确设备错过复制通知后，唤醒时是否能取得仍有效的内容。[Apple 通用剪贴板说明](https://support.apple.com/zh-cn/102430)

B 睡眠时，用户在 A 复制地址。B 醒来并重新连上 A 后，若地址仍是 A 当前有效的条目，B 收到通知，用户可以直接粘贴。正文仍在 B 第一次索取时传输。若期间 A 又复制了门牌号，B 取得的是门牌号的通知。若条目已经过期，B 保留自己的剪贴板。

