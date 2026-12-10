use crate::desktop_input::Point;
use std::{
    ffi::{OsStr, OsString},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf, Prefix},
};
use windows::{
    Win32::{
        Foundation::{HWND, POINT},
        System::{
            Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, IServiceProvider},
            Variant::VARIANT,
        },
        UI::{
            Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationElement,
                IUIAutomationLegacyIAccessiblePattern, IUIAutomationTreeWalker,
                UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId,
                UIA_DataGridControlTypeId, UIA_DataItemControlTypeId, UIA_EditControlTypeId,
                UIA_GroupControlTypeId, UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId,
                UIA_LegacyIAccessiblePatternId, UIA_ListControlTypeId, UIA_ListItemControlTypeId,
                UIA_TabControlTypeId, UIA_TabItemControlTypeId, UIA_ToolBarControlTypeId,
                UIA_TreeControlTypeId, UIA_TreeItemControlTypeId,
            },
            Shell::{
                BHID_EnumItems, FOLDERID_ComputerFolder, FOLDERID_Desktop, IEnumShellItems,
                IFolderView2, IPersistFolder2, IShellBrowser, IShellItem, IShellWindows,
                KF_FLAG_DEFAULT, SHCreateItemFromIDList, SHCreateItemFromParsingName,
                SHGetKnownFolderItem, SID_STopLevelBrowser, SIGDN, SIGDN_FILESYSPATH,
                SIGDN_NORMALDISPLAY, SVGIO_ALLVIEW, ShellWindows,
            },
            WindowsAndMessaging::{
                GA_ROOT, GetAncestor, GetClassNameW, GetParent, IsChild, IsWindowVisible,
                WindowFromPoint,
            },
        },
    },
    core::{Interface, Result, w},
};

fn item_name(item: &IShellItem, kind: SIGDN) -> Result<OsString> {
    unsafe {
        let name = item.GetDisplayName(kind)?;
        let value = OsString::from_wide(name.as_wide());
        CoTaskMemFree(Some(name.0.cast()));
        Ok(value)
    }
}

fn local_drive_root(path: &Path) -> Option<[u16; 4]> {
    if path.is_absolute()
        && let Some(Component::Prefix(prefix)) = path.components().next()
        && let Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) = prefix.kind()
    {
        return Some([u16::from(letter), b':' as u16, b'\\' as u16, 0]);
    }
    None
}

fn folder_path(item: &IShellItem) -> Option<PathBuf> {
    let path = PathBuf::from(item_name(item, SIGDN_FILESYSPATH).ok()?);
    let root = local_drive_root(&path)?;
    // DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_CDROM, DRIVE_RAMDISK. Mapped
    // network drives are not local even if they have a drive letter.
    let drive = unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) };
    (matches!(drive, 2 | 3 | 5 | 6) && path.is_dir()).then_some(path)
}

fn owns_hwnd(window: HWND, hit: HWND) -> bool {
    !window.is_invalid()
        && !hit.is_invalid()
        && (window == hit || unsafe { IsChild(window, hit).as_bool() })
}

fn class_name(window: HWND) -> String {
    let mut buffer = [0; 64];
    let len = unsafe { GetClassNameW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len as usize])
}

/// Several Explorer tabs can share a CabinetWClass frame. Require a visible
/// Shell view that owns the actual HWND or the native UIA host of the hit.
fn active_view(hit: HWND, ui_host: HWND) -> Result<Option<IFolderView2>> {
    unsafe {
        let root = GetAncestor(hit, GA_ROOT);
        let shell: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
        let mut view = None;
        let mut view_hwnd = HWND::default();
        for index in 0..shell.Count()? {
            let candidate = (|| -> Result<Option<_>> {
                let window = shell.Item(&VARIANT::from(index))?;
                let provider: IServiceProvider = window.cast()?;
                let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
                let shell_view = browser.QueryActiveShellView()?;
                let hwnd = shell_view.GetWindow()?;
                if !IsWindowVisible(hwnd).as_bool()
                    || GetAncestor(hwnd, GA_ROOT) != root
                    || !(owns_hwnd(hwnd, hit) || owns_hwnd(hwnd, ui_host))
                {
                    return Ok(None);
                }
                Ok(Some((hwnd, shell_view.cast::<IFolderView2>()?)))
            })();
            if let Ok(Some((hwnd, found))) = candidate {
                if view.is_some() && hwnd != view_hwnd {
                    return Ok(None);
                }
                view = Some(found);
                view_hwnd = hwnd;
            }
        }
        Ok(view)
    }
}

fn provider_path(row: &IUIAutomationElement) -> Option<PathBuf> {
    unsafe {
        let pattern: IUIAutomationLegacyIAccessiblePattern = row
            .GetCurrentPatternAs(UIA_LegacyIAccessiblePatternId)
            .ok()?;
        let path = PathBuf::from(OsString::from_wide(&pattern.CurrentValue().ok()?));
        local_drive_root(&path)?;
        Some(path)
    }
}

fn view_folder(view: &IFolderView2, row: Option<IUIAutomationElement>) -> Result<Option<PathBuf>> {
    unsafe {
        if let Some(row) = row {
            let name = OsString::from_wide(&row.CurrentName()?);
            let path = provider_path(&row);
            let mut matched = None;
            for index in 0..view.ItemCount(SVGIO_ALLVIEW)? {
                let item: IShellItem = view.GetItem(index)?;
                let matches = if let Some(path) = &path {
                    item_name(&item, SIGDN_FILESYSPATH)
                        .is_ok_and(|candidate| candidate.as_os_str() == path.as_os_str())
                } else {
                    item_name(&item, SIGDN_NORMALDISPLAY)? == name
                };
                if matches && matched.replace(item).is_some() {
                    // Display names are not identities. In particular do not
                    // choose a folder over a same-named non-folder row.
                    return Ok(None);
                }
            }
            return Ok(matched.as_ref().and_then(folder_path));
        }
        let folder: IPersistFolder2 = view.GetFolder()?;
        let pidl = folder.GetCurFolder()?;
        let item: Result<IShellItem> = SHCreateItemFromIDList(pidl);
        CoTaskMemFree(Some(pidl.cast()));
        Ok(folder_path(&item?))
    }
}

enum NamespaceHit {
    Missing,
    Item(IShellItem),
    Ambiguous,
}

fn namespace_child(parent: &IShellItem, name: &OsStr) -> Result<NamespaceHit> {
    unsafe {
        let children: IEnumShellItems = parent.BindToHandler(None, &BHID_EnumItems)?;
        let mut matched = None;
        loop {
            let mut next = [None];
            children.Next(&mut next, None)?;
            let Some(item) = next[0].take() else {
                return Ok(matched.map_or(NamespaceHit::Missing, NamespaceHit::Item));
            };
            if item_name(&item, SIGDN_NORMALDISPLAY)? == name && matched.replace(item).is_some() {
                return Ok(NamespaceHit::Ambiguous);
            }
        }
    }
}

fn namespace_item(mut item: IShellItem, labels: &[OsString]) -> Result<NamespaceHit> {
    for name in labels {
        match namespace_child(&item, name)? {
            NamespaceHit::Item(child) => item = child,
            unresolved => return Ok(unresolved),
        }
    }
    Ok(NamespaceHit::Item(item))
}

fn navigation_host(mut hit: HWND, root: HWND) -> bool {
    while !hit.is_invalid() && hit != root {
        if matches!(
            class_name(hit).as_str(),
            "SysTreeView32" | "NamespaceTreeControl"
        ) {
            return true;
        }
        hit = unsafe { GetParent(hit) }.unwrap_or_default();
    }
    false
}

fn navigation_folder(
    hit: HWND,
    tree: &IUIAutomationElement,
    row: &IUIAutomationElement,
    labels: &mut [OsString],
) -> Result<Option<PathBuf>> {
    unsafe {
        let root = GetAncestor(hit, GA_ROOT);
        if !matches!(class_name(root).as_str(), "CabinetWClass" | "ExploreWClass") {
            return Ok(None);
        }
        let tree_host = tree.CurrentNativeWindowHandle()?;
        if !navigation_host(hit, root)
            && !(owns_hwnd(root, tree_host) && navigation_host(tree_host, root))
        {
            return Ok(None);
        }
        if let Some(path) = provider_path(row) {
            let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
            let item: IShellItem =
                SHCreateItemFromParsingName(windows::core::PCWSTR(wide.as_ptr()), None)?;
            return Ok(folder_path(&item));
        }
        // Some providers expose only localized labels. Resolve the whole
        // tree branch in Explorer's Shell namespaces, never a basename
        // joined onto an unrelated folder or the active tab's path.
        labels.reverse();
        let roots = [
            SHGetKnownFolderItem(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None),
            SHGetKnownFolderItem(&FOLDERID_ComputerFolder, KF_FLAG_DEFAULT, None),
            SHCreateItemFromParsingName(w!("shell:::{f874310e-b6b7-47dc-bc84-b9e6b38f5903}"), None),
            SHCreateItemFromParsingName(w!("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}"), None),
        ];
        let roots: Vec<IShellItem> = roots.into_iter().flatten().collect();
        let same_root = |root: &IShellItem| {
            item_name(root, SIGDN_NORMALDISPLAY).ok().as_ref() == labels.first()
        };
        let explicit_root = roots.iter().any(&same_root);
        let mut unique = None;
        for root in roots
            .into_iter()
            .filter(|root| !explicit_root || same_root(root))
        {
            let branch = if explicit_root {
                &labels[1..]
            } else {
                &*labels
            };
            match namespace_item(root, branch) {
                Ok(NamespaceHit::Item(item)) => {
                    let Some(candidate) = folder_path(&item) else {
                        return Ok(None);
                    };
                    if unique.as_ref().is_some_and(|path| path != &candidate) {
                        return Ok(None);
                    }
                    unique = Some(candidate);
                }
                Ok(NamespaceHit::Ambiguous) => return Ok(None),
                Err(error) if explicit_root => return Err(error),
                _ => {}
            }
        }
        Ok(unique)
    }
}

fn parent(
    walker: &IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
) -> Option<IUIAutomationElement> {
    unsafe { walker.GetParentElement(element).ok() }
}

pub(super) fn folder_at(point: Point) -> Result<Option<PathBuf>> {
    let point = POINT {
        x: point.x,
        y: point.y,
    };
    unsafe {
        let hit = WindowFromPoint(point);
        if hit.is_invalid() {
            return Ok(None);
        }
        let ui: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_ALL)?;
        let walker = ui.ControlViewWalker()?;
        let mut element = ui.ElementFromPoint(point)?;
        let mut file_row = None;
        let mut tree_row = None;
        let mut labels = Vec::new();
        let mut non_background = false;
        // Inspect only the hit's ancestors, including the modern Items View
        // container, not the contents of another tab sharing the frame.
        for _ in 0..32 {
            let kind = element.CurrentControlType()?;
            if kind == UIA_TreeItemControlTypeId {
                labels.push(OsString::from_wide(&element.CurrentName()?));
                tree_row.get_or_insert_with(|| element.clone());
            } else if kind == UIA_TreeControlTypeId {
                return if let Some(row) = tree_row {
                    navigation_folder(hit, &element, &row, &mut labels)
                } else {
                    Ok(None)
                };
            } else if matches!(kind, UIA_ListItemControlTypeId | UIA_DataItemControlTypeId) {
                file_row.get_or_insert_with(|| element.clone());
            } else if matches!(
                kind,
                UIA_ToolBarControlTypeId
                    | UIA_EditControlTypeId
                    | UIA_ComboBoxControlTypeId
                    | UIA_HeaderControlTypeId
                    | UIA_HeaderItemControlTypeId
                    | UIA_TabControlTypeId
                    | UIA_TabItemControlTypeId
            ) {
                return Ok(None);
            } else {
                non_background |= matches!(
                    kind,
                    UIA_GroupControlTypeId | UIA_ButtonControlTypeId | UIA_CheckBoxControlTypeId
                );
                let class = element.CurrentClassName()?;
                let id = element.CurrentAutomationId()?;
                if matches!(kind, UIA_ListControlTypeId | UIA_DataGridControlTypeId)
                    || class == "UIItemsView"
                    || id == "ItemsView"
                {
                    let host = element.CurrentNativeWindowHandle()?;
                    if labels.is_empty()
                        && (file_row.is_some() || !non_background)
                        && let Some(view) = active_view(hit, host)?
                    {
                        return view_folder(&view, file_row);
                    }
                    return Ok(None);
                }
            }
            let Some(next) = parent(&walker, &element) else {
                break;
            };
            element = next;
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_absolute_disk_paths_can_be_explorer_drop_destinations() {
        assert_eq!(
            local_drive_root(Path::new(r"D:\folder")),
            Some([68, 58, 92, 0])
        );
        assert_eq!(
            local_drive_root(Path::new(r"\\?\D:\folder")),
            Some([68, 58, 92, 0])
        );
        assert_eq!(local_drive_root(Path::new(r"\\host\share\folder")), None);
        assert_eq!(local_drive_root(Path::new(r"D:relative")), None);
    }
}
