#![cfg(windows)]
#![allow(non_snake_case)]
//! Explorer supplies the entire real selection through IExplorerCommand.
// The Windows implement macro names ::windows_core. Reuse the exact core
// projection already exported by windows rather than adding another dependency.
extern crate self as windows_core;
use std::{
    ffi::c_void,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    sync::atomic::{AtomicI32, Ordering},
};
use windows::Win32::{
    Foundation::{
        CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_NOTIMPL, E_POINTER, HMODULE,
        S_FALSE, S_OK,
    },
    System::{
        Com::{CoTaskMemFree, IBindCtx, IClassFactory, IClassFactory_Impl},
        LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            GetModuleFileNameW, GetModuleHandleExW,
        },
    },
    UI::Shell::{
        IEnumExplorerCommand, IExplorerCommand, IExplorerCommand_Impl, IShellItemArray, SHStrDupW,
        SIGDN_FILESYSPATH,
    },
};
pub use windows::core::*;

#[path = "../../nsh-onboarding/src/windows_share_ipc.rs"]
#[allow(dead_code)]
mod ipc;

const CLSID: GUID = GUID::from_u128(0xd2c58f67_6b8f_4a36_b346_8d05b9152d70);
static OBJECTS: AtomicI32 = AtomicI32::new(0);
static LOCKS: AtomicI32 = AtomicI32::new(0);

#[implement(IExplorerCommand)]
struct Command;

impl Command {
    fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}
impl Drop for Command {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::Relaxed);
    }
}

impl IExplorerCommand_Impl for Command_Impl {
    fn GetTitle(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        // SAFETY: shell takes ownership of this CoTaskMem-allocated string.
        unsafe { SHStrDupW(w!("发送到 MioCube")) }
    }
    fn GetIcon(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        Err(Error::from_hresult(E_NOTIMPL))
    }
    fn GetToolTip(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        unsafe { SHStrDupW(w!("选择一台设备接收这些文件和文件夹")) }
    }
    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(CLSID)
    }
    fn GetState(&self, items: Ref<IShellItemArray>, _: BOOL) -> Result<u32> {
        Ok(if let Some(items) = items.as_ref() {
            if unsafe { items.GetCount()? } > 0 {
                0
            } else {
                1
            }
        } else {
            1
        })
    }
    fn GetFlags(&self) -> Result<u32> {
        Ok(0)
    }
    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        Err(Error::from_hresult(E_NOTIMPL))
    }
    fn Invoke(&self, items: Ref<IShellItemArray>, _: Ref<IBindCtx>) -> Result<()> {
        let items = items.ok()?;
        let mut paths = Vec::new();
        // SAFETY: shell supplied a live selection. Each returned string is
        // copied before releasing its COM task allocator ownership.
        unsafe {
            for index in 0..items.GetCount()? {
                let item = items.GetItemAt(index)?;
                let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
                let path = PathBuf::from(std::ffi::OsString::from_wide(name.as_wide()));
                CoTaskMemFree(Some(name.0.cast()));
                paths.push(path);
            }
        }
        let request = ipc::Request { paths };
        ipc::submit(&request, Some(&host_executable()?)).map_err(|error| Error::new(E_FAIL, error))
    }
}

fn host_executable() -> Result<PathBuf> {
    // SAFETY: the function address belongs to this DLL and the module handle
    // is borrowed. current_exe() would instead name Explorer or dllhost.
    unsafe {
        let mut module = HMODULE::default();
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(DllGetClassObject as *const () as *const u16),
            &mut module,
        )?;
        let mut buffer = vec![0; 32768];
        let count = GetModuleFileNameW(Some(module), &mut buffer) as usize;
        if count == 0 {
            return Err(Error::from_thread());
        }
        if count == buffer.len() {
            return Err(Error::new(E_FAIL, "MioCube 安装路径过长"));
        }
        let path = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..count]));
        Ok(path.with_file_name("MioCube-Onboarding.exe"))
    }
}

#[implement(IClassFactory)]
struct Factory;
impl Factory {
    fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}
impl Drop for Factory {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::Relaxed);
    }
}
impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        object: *mut *mut c_void,
    ) -> Result<()> {
        if !outer.is_null() {
            return Err(Error::from_hresult(CLASS_E_NOAGGREGATION));
        }
        if iid.is_null() || object.is_null() {
            return Err(Error::from_hresult(E_POINTER));
        }
        let command: IExplorerCommand = Command::new().into();
        // SAFETY: caller supplied the required interface/output pointer.
        unsafe { command.query(iid, object).ok() }
    }
    fn LockServer(&self, lock: BOOL) -> Result<()> {
        LOCKS.fetch_add(if lock.as_bool() { 1 } else { -1 }, Ordering::Relaxed);
        Ok(())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    if class.is_null() || iid.is_null() || object.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers are the COM loader's input and output arguments.
    unsafe {
        *object = std::ptr::null_mut();
        if *class != CLSID {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = Factory::new().into();
        factory.query(iid, object)
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if OBJECTS.load(Ordering::Relaxed) == 0 && LOCKS.load(Ordering::Relaxed) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}
