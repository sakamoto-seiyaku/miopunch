use crate::desktop_input::Point;
use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};
use windows::{
    Win32::{
        Foundation::POINT,
        System::{
            Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, IServiceProvider},
            Variant::VARIANT,
        },
        UI::{
            Accessibility::{
                CUIAutomation, IUIAutomation, UIA_DataGridControlTypeId, UIA_DataItemControlTypeId,
                UIA_EditControlTypeId, UIA_ListControlTypeId, UIA_ListItemControlTypeId,
                UIA_ToolBarControlTypeId, UIA_TreeControlTypeId,
            },
            Shell::{
                IFolderView2, IPersistFolder2, IShellBrowser, IShellItem, IShellWindows,
                SHCreateItemFromIDList, SID_STopLevelBrowser, SIGDN, SIGDN_FILESYSPATH,
                SIGDN_NORMALDISPLAY, SVGIO_ALLVIEW, ShellWindows,
            },
            WindowsAndMessaging::{IsChild, WindowFromPoint},
        },
    },
    core::{Interface, Result},
};

fn item_name(item: &IShellItem, kind: SIGDN) -> Result<OsString> {
    unsafe {
        let name = item.GetDisplayName(kind)?;
        let value = OsString::from_wide(name.as_wide());
        CoTaskMemFree(Some(name.0.cast()));
        Ok(value)
    }
}

/// Resolve the Shell view that actually contains the hit HWND. Several Explorer
/// tabs may share a top-level window; the visible view must own this point.
pub(super) fn folder_at(point: Point) -> Result<Option<PathBuf>> {
    let point = POINT {
        x: point.x,
        y: point.y,
    };
    unsafe {
        let hit = WindowFromPoint(point);
        let shell: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
        let mut view = None;
        for index in 0..shell.Count()? {
            let candidate = (|| -> Result<Option<IFolderView2>> {
                let window = shell.Item(&VARIANT::from(index))?;
                let provider: IServiceProvider = window.cast()?;
                let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
                let shell_view = browser.QueryActiveShellView()?;
                let hwnd = shell_view.GetWindow()?;
                if hwnd != hit && !IsChild(hwnd, hit).as_bool() {
                    return Ok(None);
                }
                Ok(Some(shell_view.cast()?))
            })();
            if let Ok(Some(found)) = candidate {
                view = Some(found);
                break;
            }
        }
        let Some(view) = view else { return Ok(None) };
        let ui: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_ALL)?;
        let walker = ui.ControlViewWalker()?;
        let mut element = ui.ElementFromPoint(point)?;
        let mut name = None;
        loop {
            let kind = element.CurrentControlType()?;
            if kind == UIA_ListItemControlTypeId || kind == UIA_DataItemControlTypeId {
                name = Some(OsString::from_wide(&element.CurrentName()?));
            }
            if kind == UIA_ListControlTypeId || kind == UIA_DataGridControlTypeId {
                break;
            }
            if kind == UIA_TreeControlTypeId
                || kind == UIA_ToolBarControlTypeId
                || kind == UIA_EditControlTypeId
            {
                return Ok(None);
            }
            let Ok(parent) = walker.GetParentElement(&element) else {
                return Ok(None);
            };
            element = parent;
        }
        let item: IShellItem = if let Some(name) = name {
            let mut matched = None;
            for index in 0..view.ItemCount(SVGIO_ALLVIEW)? {
                let item: IShellItem = view.GetItem(index)?;
                if item_name(&item, SIGDN_NORMALDISPLAY)? == name {
                    if matched.is_some() {
                        return Ok(None);
                    }
                    matched = Some(item);
                }
            }
            let Some(item) = matched else { return Ok(None) };
            item
        } else {
            let folder: IPersistFolder2 = view.GetFolder()?;
            let pidl = folder.GetCurFolder()?;
            let item = SHCreateItemFromIDList(pidl);
            CoTaskMemFree(Some(pidl.cast()));
            item?
        };
        let Ok(path) = item_name(&item, SIGDN_FILESYSPATH) else {
            return Ok(None);
        };
        let path = PathBuf::from(path);
        Ok((path.is_absolute() && path.is_dir()).then_some(path))
    }
}
