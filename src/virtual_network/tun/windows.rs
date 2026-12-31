#[path = "desktop_inventory.rs"]
mod desktop_inventory;

use std::{
    collections::BTreeSet,
    ffi::{OsString, c_void},
    fs::{File, OpenOptions},
    io::{self, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{self, NonNull},
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use tokio::{
    runtime::Handle,
    sync::{Mutex as AsyncMutex, mpsc, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_BUFFER_OVERFLOW, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_DATA,
            ERROR_NO_MORE_ITEMS, ERROR_NOT_FOUND, ERROR_PATH_NOT_FOUND, GENERIC_ALL, GENERIC_WRITE,
            HANDLE, HMODULE, LocalFree, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        NetworkManagement::{
            IpHelper::{
                CancelMibChangeNotify2, ConvertInterfaceLuidToGuid, ConvertInterfaceLuidToIndex,
                CreateIpForwardEntry2, CreateUnicastIpAddressEntry, DeleteIpForwardEntry2,
                DeleteUnicastIpAddressEntry, FreeMibTable, GAA_FLAG_INCLUDE_ALL_INTERFACES,
                GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
                GetAdaptersAddresses, GetIpForwardTable2, GetIpInterfaceEntry,
                IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL, IP_ADAPTER_ADDRESSES_LH,
                InitializeIpForwardEntry, InitializeIpInterfaceEntry,
                InitializeUnicastIpAddressEntry, MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2,
                MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW,
                NotifyIpInterfaceChange, NotifyRouteChange2, NotifyUnicastIpAddressChange,
                SetIpInterfaceEntry,
            },
            Ndis::{IfOperStatusUp, NET_LUID_LH},
        },
        Networking::WinSock::{
            ADDRESS_FAMILY, AF_INET, AF_INET6, AF_UNSPEC, IN_ADDR, IN_ADDR_0, IN6_ADDR, IN6_ADDR_0,
            IpDadStatePreferred, IpPrefixOriginManual, IpSuffixOriginManual, MIB_IPPROTO_NETMGMT,
            SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_INET, SOCKET_ADDRESS,
        },
        Security::{
            GetTokenInformation, IsWellKnownSid, TOKEN_QUERY, TOKEN_USER, TokenUser,
            WinLocalSystemSid,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, GetFileInformationByHandle,
            READ_CONTROL, WRITE_DAC, WRITE_OWNER,
        },
        System::{
            LibraryLoader::{
                GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
                LoadLibraryExW,
            },
            Threading::{
                CreateEventW, GetCurrentProcess, OpenProcessToken, SetEvent, WaitForMultipleObjects,
            },
        },
        UI::Shell::{CSIDL_PROGRAM_FILES, CSIDL_PROGRAM_FILESX86, SHGetFolderPathW},
    },
    core::{BOOL, GUID},
};

use miocube_core::virtual_network::ip_pool::{Ipv6Cidr, VirtualNetworkPool};
use super::{
    AppliedConfig, BoxFuture, HostInterface, HostInterfaces, HostRoute, TunAddressConfig,
    TunApplied, TunConfig, TunDesired, TunDriver, TunIdentity, TunRoute, WINTUN_DLL_SHA256,
    bump_roaming, closed, is_miocube_interface_name, is_non_unicast_or_link_local,
    is_transient_windows_route, overlay_description, overlay_name,
};

use crate::windows_service::config::{WintunDevice, WintunLease};

const SESSION_CAPACITY: u32 = 0x400000;
const PACKET_QUEUE_LEN: usize = 256;
const MAX_PACKET_SIZE: usize = 0xffff;
const ADAPTER_GUID: GUID = GUID {
    data1: 0x8fed73d5,
    data2: 0xb904,
    data3: 0x57b8,
    data4: [0xa1, 0x25, 0x2d, 0x90, 0x44, 0x75, 0x42, 0x21],
};

/// Keep the resolved directory chain and DLL pinned until LoadLibraryExW returns.
struct VerifiedDll {
    path: PathBuf,
    _file: File,
    _directories: Vec<File>,
}

impl VerifiedDll {
    fn open(config: &TunConfig) -> io::Result<Self> {
        let exe = std::env::current_exe()?;
        let dir = exe
            .parent()
            .ok_or_else(|| untrusted("missing service directory"))?;
        let mut directories = pin_directories(dir)?;
        if let Some(other) = &config.wintun_dll_dir {
            let pinned = pin_directories(other)?;
            if file_identity(directories.last().unwrap())? != file_identity(pinned.last().unwrap())?
            {
                return Err(untrusted(
                    "Wintun must be beside the running MioCube executable",
                ));
            }
            directories.extend(pinned);
        }
        let path = dir.join("wintun.dll");
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        if file_attributes(&file)? & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return Err(untrusted("wintun.dll must be a regular file"));
        }
        let mut file = file;
        let mut digest = Sha256::new();
        let mut buffer = [0; 16 * 1024];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            digest.update(&buffer[..n]);
        }
        if hex::encode(digest.finalize()) != WINTUN_DLL_SHA256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Wintun DLL SHA-256 mismatch: {}", path.display()),
            ));
        }
        Ok(Self {
            path,
            _file: file,
            _directories: directories,
        })
    }
}

// Compare lexical components only. current_exe can use a verbatim drive
// prefix even when SHGetFolderPathW returns an ordinary DOS path.
fn same_program_root(path: &Path, root: &Path) -> bool {
    use std::path::{Component, Prefix};
    let mut left = path.components();
    let mut right = root.components();
    let drive = |c| match c {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => Some(d.to_ascii_uppercase()),
            _ => None,
        },
        _ => None,
    };
    let a = drive(left.next());
    if a.is_none() || a != drive(right.next()) {
        return false;
    }
    left.map(|c| c.as_os_str().to_ascii_lowercase())
        .eq(right.map(|c| c.as_os_str().to_ascii_lowercase()))
}

fn pin_directories(dir: &Path) -> io::Result<Vec<File>> {
    if !dir.is_absolute()
        || dir
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(untrusted(
            "Wintun requires an absolute path without parent traversal",
        ));
    }
    // Resolve the system's configured Program Files folders, not process
    // environment variables. Check each directory's ACL: an existing
    // subdirectory is not necessarily safe just because of its location.
    let roots: Vec<_> = [CSIDL_PROGRAM_FILES, CSIDL_PROGRAM_FILESX86]
        .into_iter()
        .filter_map(|id| program_files(id).ok())
        .collect();
    let mut parents = Vec::new();
    for path in dir.ancestors() {
        parents.push(path);
        if roots.iter().any(|root| same_program_root(path, root)) {
            break;
        }
    }
    if parents.len() < 2
        || !roots
            .iter()
            .any(|root| same_program_root(parents.last().unwrap(), root))
    {
        return Err(untrusted(
            "the Wintun service directory must be under Program Files",
        ));
    }
    parents.reverse();
    let mut directories = Vec::new();
    for path in parents {
        let directory = OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if file_attributes(&directory)? & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(untrusted("Wintun path contains a non-directory"));
        }
        require_admin_control(&directory)?;
        directories.push(directory);
    }

    Ok(directories)
}

fn file_identity(file: &File) -> io::Result<(u32, u32, u32)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

fn program_files(csid: u32) -> io::Result<PathBuf> {
    let mut buffer = [0u16; 260];
    let status = unsafe {
        SHGetFolderPathW(
            ptr::null_mut(),
            csid as i32,
            ptr::null_mut(),
            0,
            buffer.as_mut_ptr(),
        )
    };
    if status < 0 {
        return Err(io::Error::other(format!(
            "cannot resolve Program Files: {status:#x}"
        )));
    }
    let end = buffer
        .iter()
        .position(|&ch| ch == 0)
        .unwrap_or(buffer.len());
    Ok(PathBuf::from(OsString::from_wide(&buffer[..end])))
}

fn untrusted(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

fn file_attributes(file: &File) -> io::Result<u32> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(untrusted(
            "reparse points are not allowed in the Wintun load path",
        ));
    }
    Ok(info.dwFileAttributes)
}

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

fn require_admin_control(directory: &File) -> io::Result<()> {
    use windows::{
        Win32::{
            Foundation::HANDLE,
            Security::{
                ACCESS_ALLOWED_ACE, ACE_HEADER,
                Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT},
                DACL_SECURITY_INFORMATION, EqualSid, GetAce, INHERIT_ONLY_ACE, IsWellKnownSid,
                OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
                WinBuiltinAdministratorsSid, WinLocalSystemSid,
            },
            System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE},
        },
        core::w,
    };

    let mut installer = PSID::default();
    // NT SERVICE\TrustedInstaller can own the Program Files root.
    unsafe {
        ConvertStringSidToSidW(
            w!("S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"),
            &mut installer,
        )
        .map_err(io::Error::other)?;
    }
    let _installer = LocalAllocation(installer.0);
    let trusted = |sid: PSID| {
        !sid.0.is_null()
            && unsafe {
                IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
                    || IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
                    || EqualSid(sid, installer).is_ok()
            }
    };

    let mut owner = PSID::default();
    let mut dacl = ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let result = unsafe {
        GetSecurityInfo(
            HANDLE(directory.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            Some(&mut descriptor),
        )
    };
    let _descriptor = LocalAllocation(descriptor.0);
    win_result(result.0)?;
    const MUTATE: u32 = FILE_WRITE_DATA
        | FILE_APPEND_DATA
        | FILE_WRITE_EA
        | FILE_WRITE_ATTRIBUTES
        | FILE_DELETE_CHILD
        | DELETE
        | WRITE_DAC
        | WRITE_OWNER
        | GENERIC_WRITE
        | GENERIC_ALL;
    let denied = || untrusted("the Wintun service directory must be administrator-controlled");
    if !trusted(owner) || dacl.is_null() {
        return Err(denied());
    }
    for index in 0..u32::from(unsafe { (*dacl).AceCount }) {
        let mut ace = ptr::null_mut();
        unsafe { GetAce(dacl, index, &mut ace) }.map_err(io::Error::other)?;
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 != 0 {
            continue;
        }
        match u32::from(header.AceType) {
            ACCESS_DENIED_ACE_TYPE => {}
            ACCESS_ALLOWED_ACE_TYPE
                if usize::from(header.AceSize) >= size_of::<ACCESS_ALLOWED_ACE>() =>
            {
                let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
                let sid = PSID(unsafe { (&raw mut (*allowed).SidStart).cast() });
                if unsafe { (*allowed).Mask } & MUTATE != 0 && !trusted(sid) {
                    return Err(denied());
                }
            }
            // Fail closed on ACE layouts we cannot inspect for write grants.
            _ => return Err(denied()),
        }
    }
    Ok(())
}

pub(super) fn check_support(config: &TunConfig) -> io::Result<()> {
    if !config.service_mode {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Windows virtual networking requires MioCube service mode (LocalSystem); standalone mode does not elevate via UAC",
        ));
    }
    require_local_system()?;
    // Advisory default-path status only. Explicit path checks and every
    // Module::load still pin the directories and verify the complete image.
    static VERIFIED: Mutex<Option<Instant>> = Mutex::new(None);
    if config.wintun_dll_dir.is_some() {
        return VerifiedDll::open(config).map(|_| ());
    }
    let mut verified = VERIFIED.lock().unwrap();
    if verified.is_some_and(|at| at.elapsed() < Duration::from_secs(30)) {
        return Ok(());
    }
    VerifiedDll::open(config)?;
    *verified = Some(Instant::now());
    Ok(())
}

fn require_local_system() -> io::Result<()> {
    let mut handle = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut len = 0;
    if unsafe {
        GetTokenInformation(
            handle.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut len,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(error);
        }
    }
    // TOKEN_USER contains a pointer and requires pointer alignment.
    let mut info = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
    if (len as usize) < size_of::<TOKEN_USER>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short Windows token information",
        ));
    }
    if unsafe {
        GetTokenInformation(
            handle.as_raw_handle(),
            TokenUser,
            info.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let user = unsafe { &*info.as_ptr().cast::<TOKEN_USER>() };
    if unsafe { IsWellKnownSid(user.User.Sid, WinLocalSystemSid) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Windows virtual networking requires the MioCube service to run as LocalSystem",
        ));
    }
    Ok(())
}

fn win_result(status: u32) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status as i32))
    }
}

fn win_deleted(status: u32) -> io::Result<()> {
    match status {
        ERROR_NOT_FOUND | ERROR_FILE_NOT_FOUND => Ok(()),
        status => win_result(status),
    }
}

struct Module(HMODULE);

// The handle is an immutable process-wide reference, never closed by a TUN.
unsafe impl Send for Module {}
unsafe impl Sync for Module {}

impl Module {
    fn load(config: &TunConfig) -> io::Result<&'static Self> {
        static MODULE: OnceLock<Module> = OnceLock::new();
        static LOAD: Mutex<()> = Mutex::new(());
        let _load = LOAD.lock().unwrap();
        let dll = VerifiedDll::open(config)?;
        if let Some(module) = MODULE.get() {
            return Ok(module);
        }

        let wide = wide_c_string(dll.path.as_os_str())?;
        let module = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(io::Error::last_os_error());
        }
        // Wintun 0.14.1 queues work from WintunCloseAdapter. The code must
        // remain mapped after WintunEndSession and WintunCloseAdapter return.
        Ok(MODULE.get_or_init(|| Self(module)))
    }
}

fn wide_c_string(value: &std::ffi::OsStr) -> io::Result<Vec<u16>> {
    let mut wide = value.encode_wide().collect::<Vec<_>>();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows TUN name or path contains a NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}

type AdapterHandle = *mut c_void;
type SessionHandle = *mut c_void;
type Logger = Option<unsafe extern "system" fn(i32, u64, *const u16)>;

macro_rules! wintun_api {
    ($($field:ident: $signature:ty = $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy)]
        struct WintunApi {
            $($field: $signature,)+
        }

        impl WintunApi {
            fn load(config: &TunConfig) -> io::Result<Self> {
                let module = Module::load(config)?;
                $(
                    let proc = unsafe { GetProcAddress(module.0, concat!($name, "\0").as_ptr()) }
                        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, concat!("missing Wintun export ", $name)))?;
                    // This export has the corresponding Wintun 0.14.1 WINAPI ABI.
                    let $field = unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $signature>(proc) };
                )+
                Ok(Self { $($field,)+ })
            }
        }
    };
}

wintun_api! {
    create_adapter: unsafe extern "system" fn(*const u16, *const u16, *const GUID) -> AdapterHandle = "WintunCreateAdapter",
    open_adapter: unsafe extern "system" fn(*const u16) -> AdapterHandle = "WintunOpenAdapter",
    close_adapter: unsafe extern "system" fn(AdapterHandle) = "WintunCloseAdapter",
    get_adapter_luid: unsafe extern "system" fn(AdapterHandle, *mut NET_LUID_LH) = "WintunGetAdapterLUID",
    start_session: unsafe extern "system" fn(AdapterHandle, u32) -> SessionHandle = "WintunStartSession",
    end_session: unsafe extern "system" fn(SessionHandle) = "WintunEndSession",
    read_wait_event: unsafe extern "system" fn(SessionHandle) -> HANDLE = "WintunGetReadWaitEvent",
    receive_packet: unsafe extern "system" fn(SessionHandle, *mut u32) -> *mut u8 = "WintunReceivePacket",
    release_packet: unsafe extern "system" fn(SessionHandle, *const u8) = "WintunReleaseReceivePacket",
    allocate_packet: unsafe extern "system" fn(SessionHandle, u32) -> *mut u8 = "WintunAllocateSendPacket",
    send_packet: unsafe extern "system" fn(SessionHandle, *const u8) = "WintunSendPacket",
    _delete_driver: unsafe extern "system" fn() -> BOOL = "WintunDeleteDriver",
    _driver_version: unsafe extern "system" fn() -> u32 = "WintunGetRunningDriverVersion",
    _set_logger: unsafe extern "system" fn(Logger) = "WintunSetLogger",
}

fn registry_string(
    key: windows::Win32::System::Registry::HKEY,
    subkey: &str,
    value: &str,
) -> io::Result<String> {
    use windows::{
        Win32::System::Registry::{RRF_RT_REG_SZ, RegGetValueW},
        core::HSTRING,
    };
    let mut buffer = [0u16; 512];
    let mut bytes = std::mem::size_of_val(&buffer) as u32;
    win_result(
        unsafe {
            RegGetValueW(
                key,
                &HSTRING::from(subkey),
                &HSTRING::from(value),
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        }
        .0,
    )?;
    let v = &buffer[..bytes as usize / 2];
    String::from_utf16(v.strip_suffix(&[0]).unwrap_or(v)).map_err(io::Error::other)
}

impl WintunDevice {
    fn read(luid: &NET_LUID_LH) -> io::Result<Self> {
        use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
        let mut g = GUID::from_u128(0);
        win_result(unsafe { ConvertInterfaceLuidToGuid(luid, &mut g) })?;
        let guid = format!(
            "{{{:08x}-{:04x}-{:04x}-{}-{}}}",
            g.data1,
            g.data2,
            g.data3,
            hex::encode(&g.data4[..2]),
            hex::encode(&g.data4[2..])
        );
        let key = format!(
            r"SYSTEM\CurrentControlSet\Control\Network\{{4d36e972-e325-11ce-bfc1-08002be10318}}\{guid}\Connection"
        );
        Ok(Self {
            instance: registry_string(HKEY_LOCAL_MACHINE, &key, "PnpInstanceID")?,
            guid,
        })
    }

    fn remove_remaining(&self, verify_only: bool) -> io::Result<()> {
        // SetupAPI keeps the opened device instance stable across the identity
        // check and DIF_REMOVE. Never delete a driver package or match by name.
        #[repr(C)]
        struct DeviceInfo {
            size: u32,
            class: GUID,
            devinst: u32,
            reserved: usize,
        }
        #[link(name = "setupapi")]
        unsafe extern "system" {
            fn SetupDiCreateDeviceInfoList(class: *const GUID, hwnd: HANDLE) -> HANDLE;
            fn SetupDiOpenDeviceInfoW(
                set: HANDLE,
                id: *const u16,
                hwnd: HANDLE,
                flags: u32,
                info: *mut DeviceInfo,
            ) -> BOOL;
            fn SetupDiOpenDevRegKey(
                set: HANDLE,
                info: *mut DeviceInfo,
                scope: u32,
                profile: u32,
                kind: u32,
                access: u32,
            ) -> HANDLE;
            fn SetupDiCallClassInstaller(function: u32, set: HANDLE, info: *mut DeviceInfo)
            -> BOOL;
            fn SetupDiDestroyDeviceInfoList(set: HANDLE) -> BOOL;
        }
        use windows::Win32::System::Registry::{HKEY, KEY_QUERY_VALUE, RegCloseKey};
        use windows_sys::Win32::Foundation::{ERROR_NO_SUCH_DEVINST, INVALID_HANDLE_VALUE};
        struct Set(HANDLE);
        impl Drop for Set {
            fn drop(&mut self) {
                unsafe {
                    SetupDiDestroyDeviceInfoList(self.0);
                }
            }
        }
        let set = unsafe { SetupDiCreateDeviceInfoList(ptr::null(), ptr::null_mut()) };
        if set == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let set = Set(set);
        let id = wide_c_string(self.instance.as_ref())?;
        let mut info = DeviceInfo {
            size: size_of::<DeviceInfo>() as u32,
            class: GUID::from_u128(0),
            devinst: 0,
            reserved: 0,
        };
        if unsafe { SetupDiOpenDeviceInfoW(set.0, id.as_ptr(), ptr::null_mut(), 0, &mut info) } == 0
        {
            let error = io::Error::last_os_error();
            return if error.raw_os_error().map(|n| n as u32) == Some(ERROR_NO_SUCH_DEVINST) {
                Ok(())
            } else {
                Err(error)
            };
        }
        if verify_only {
            return Err(io::Error::other("Wintun device removal is still pending"));
        }
        // DICS_FLAG_GLOBAL / DIREG_DRV: the instance's driver software key.
        let key = unsafe { SetupDiOpenDevRegKey(set.0, &mut info, 1, 0, 2, KEY_QUERY_VALUE.0) };
        if key == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let actual = registry_string(HKEY(key), "", "NetCfgInstanceId");
        unsafe {
            let _ = RegCloseKey(HKEY(key));
        }
        if !actual?.eq_ignore_ascii_case(&self.guid) {
            return Err(untrusted("Wintun cleanup: PnP instance identity changed"));
        }
        if unsafe {
            SetupDiCallClassInstaller(5 /* DIF_REMOVE */, set.0, &mut info)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        drop(set);
        self.remove_remaining(true)
    }
}

impl WintunLease {
    fn finish_removal(&mut self) -> io::Result<()> {
        if let Some(device) = self.device() {
            device.remove_remaining(false).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("removing owned Wintun {}: {e}", device.guid),
                )
            })?;
            self.persist(None)?;
        }
        Ok(())
    }
}

enum Acquisition {
    Created,
    Opened,
}
struct Adapter {
    api: WintunApi,
    handle: AdapterHandle,
    luid: NET_LUID_LH,
}

// Handles belong to the process, and Adapter outlives every session and API call.
// The API points into the process-wide pinned module.
unsafe impl Send for Adapter {}
unsafe impl Sync for Adapter {}

impl Adapter {
    fn open(api: WintunApi, name: &str, owner: &mut WintunLease) -> io::Result<Self> {
        let wide_name = wide_c_string(name.as_ref())?;
        let tunnel_type = wide_c_string("MioCube".as_ref())?;
        let mut handle = unsafe { (api.open_adapter)(wide_name.as_ptr()) };
        let acquisition = if handle.is_null() {
            let error = io::Error::last_os_error();
            if !matches!(
                error.raw_os_error().map(|code| code as u32),
                Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_NOT_FOUND)
            ) {
                return Err(error);
            }
            owner.finish_removal()?;
            let guid: *const GUID = if name.eq_ignore_ascii_case("MioCube") {
                &ADAPTER_GUID
            } else {
                ptr::null()
            };
            handle =
                unsafe { (api.create_adapter)(wide_name.as_ptr(), tunnel_type.as_ptr(), guid) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Acquisition::Created
        } else {
            Acquisition::Opened
        };
        let mut luid = NET_LUID_LH::default();
        unsafe { (api.get_adapter_luid)(handle, &mut luid) };
        let adapter = Self { api, handle, luid };
        let identity = WintunDevice::read(&adapter.luid)?;
        match acquisition {
            Acquisition::Created => owner.persist(Some(identity))?,
            Acquisition::Opened => {
                if !owner.owns(&identity) {
                    return Err(untrusted(
                        "same-name Wintun has no matching protected creation record",
                    ));
                }
                // Opened handles do not remove the device. Rebuild only this
                // proven residual device, so stale routes/addresses are gone.
                let api = adapter.api;
                drop(adapter);
                owner.finish_removal()?;
                let handle = unsafe {
                    (api.create_adapter)(wide_name.as_ptr(), tunnel_type.as_ptr(), ptr::null())
                };
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let mut luid = NET_LUID_LH::default();
                unsafe {
                    (api.get_adapter_luid)(handle, &mut luid);
                }
                let adapter = Self { api, handle, luid };
                owner.persist(Some(WintunDevice::read(&adapter.luid)?))?;
                return Ok(adapter);
            }
        }
        Ok(adapter)
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        unsafe { (self.api.close_adapter)(self.handle) };
    }
}

struct Session {
    adapter: Arc<Adapter>,
    handle: SessionHandle,
}

// Wintun supports concurrent packet I/O. The reader and writer retain a session
// reference through their calls, so EndSession cannot invalidate a live ring.
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

impl Session {
    fn start(adapter: Arc<Adapter>) -> io::Result<Self> {
        let handle = unsafe { (adapter.api.start_session)(adapter.handle, SESSION_CAPACITY) };
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self { adapter, handle })
        }
    }

    fn send(&self, packet: &[u8]) -> io::Result<()> {
        if packet.is_empty() || packet.len() > MAX_PACKET_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid Wintun packet length",
            ));
        }
        let api = &self.adapter.api;
        let dst = unsafe { (api.allocate_packet)(self.handle, packet.len() as u32) };
        if dst.is_null() {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_BUFFER_OVERFLOW as i32) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Wintun send ring is full",
                ));
            }
            return Err(error);
        }
        unsafe {
            ptr::copy_nonoverlapping(packet.as_ptr(), dst, packet.len());
            (api.send_packet)(self.handle, dst);
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { (self.adapter.api.end_session)(self.handle) };
    }
}

struct ReaderStop {
    event: OwnedHandle,
    requested: CancellationToken,
}

struct PacketReader {
    stop: Arc<ReaderStop>,
    join: Option<thread::JoinHandle<io::Result<()>>>,
}

impl PacketReader {
    fn start(session: Arc<Session>, packets: mpsc::Sender<Vec<u8>>) -> io::Result<Self> {
        let stop_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if stop_event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let stop = Arc::new(ReaderStop {
            event: unsafe { OwnedHandle::from_raw_handle(stop_event) },
            requested: CancellationToken::new(),
        });
        let reader_stop = stop.clone();
        let runtime = Handle::current();
        let join = thread::Builder::new()
            .name("miocube-wintun-reader".into())
            .spawn(move || Self::read_loop(&runtime, &session, &reader_stop, &packets))?;
        Ok(Self {
            stop,
            join: Some(join),
        })
    }

    fn reserve<'a>(
        runtime: &Handle,
        stop: &CancellationToken,
        packets: &'a mpsc::Sender<Vec<u8>>,
        stalls: &mut u64,
        batch: &mut Option<mpsc::PermitIterator<'a, Vec<u8>>>,
    ) -> Option<mpsc::Permit<'a, Vec<u8>>> {
        if stop.is_cancelled() || packets.is_closed() {
            return None;
        }
        if let Some(permit) = batch.as_mut().and_then(Iterator::next) {
            return Some(permit);
        }
        // One producer. Amortize uncontended reservations but never wait
        // for an entire burst when the channel is saturated.
        match packets.try_reserve_many(packets.capacity().clamp(1, 8)) {
            Ok(permits) => batch.insert(permits).next(),
            Err(mpsc::error::TrySendError::Closed(())) => None,
            Err(mpsc::error::TrySendError::Full(())) => {
                *stalls = stalls.saturating_add(1);
                if stalls.is_power_of_two() {
                    tracing::debug!(count = *stalls, "Wintun handoff waiting for capacity");
                }
                // Only the dedicated reader thread parks, never with a ring
                // pointer outstanding. Stop must not depend on receiver drain.
                runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = stop.cancelled() => None,
                        permit = packets.reserve() => permit.ok(),
                    }
                })
            }
        }
    }

    fn read_loop(
        runtime: &Handle,
        session: &Session,
        stop: &ReaderStop,
        packets: &mpsc::Sender<Vec<u8>>,
    ) -> io::Result<()> {
        let api = &session.adapter.api;
        let read_event = unsafe { (api.read_wait_event)(session.handle) };
        // With stop first, shutdown wins when both events are signalled.
        let events = [stop.event.as_raw_handle(), read_event];
        let mut stalls = 0;
        let mut batch = None;
        while !stop.requested.is_cancelled() {
            let Some(permit) =
                Self::reserve(runtime, &stop.requested, packets, &mut stalls, &mut batch)
            else {
                return Ok(());
            };
            let mut size = 0;
            let packet = unsafe { (api.receive_packet)(session.handle, &mut size) };
            if !packet.is_null() {
                let size = size as usize;
                if size > MAX_PACKET_SIZE {
                    unsafe { (api.release_packet)(session.handle, packet) };
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid Wintun receive packet length",
                    ));
                }
                let mut copy = Vec::with_capacity(
                    size + miocube_core::virtual_network::fragment::SINGLE_HEADER,
                );
                copy.extend_from_slice(unsafe { std::slice::from_raw_parts(packet, size) });
                unsafe { (api.release_packet)(session.handle, packet) };
                permit.send(copy);
                continue;
            }
            let error = io::Error::last_os_error();
            drop(permit);
            batch = None;
            if error.raw_os_error() != Some(ERROR_NO_MORE_ITEMS as i32) {
                return Err(error);
            }
            // The timeout is a shutdown backstop if signalling the event fails.
            let wait =
                unsafe { WaitForMultipleObjects(events.len() as u32, events.as_ptr(), 0, 1000) };
            match wait {
                WAIT_OBJECT_0 => return Ok(()),
                wait if wait == WAIT_OBJECT_0 + 1 => {}
                WAIT_TIMEOUT => {}
                WAIT_FAILED => return Err(io::Error::last_os_error()),
                _ => return Err(io::Error::other("unexpected Wintun wait result")),
            }
        }
        Ok(())
    }

    fn stop(&mut self) -> io::Result<()> {
        let Some(join) = self.join.take() else {
            return Ok(());
        };
        self.stop.requested.cancel();
        let signal = if unsafe { SetEvent(self.stop.event.as_raw_handle()) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        };
        let joined = join
            .join()
            .map_err(|_| io::Error::other("Wintun reader panicked"))?;
        signal.and(joined)
    }
}

impl Drop for PacketReader {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            tracing::warn!(%error, "could not stop Wintun packet reader cleanly");
        }
    }
}

struct RoamingContext {
    events: mpsc::Sender<()>,
    own_luid: u64,
}

struct Roaming {
    context: Option<Box<RoamingContext>>,
    handles: [HANDLE; 3],
    task: JoinHandle<()>,
    receiver: watch::Receiver<u64>,
}

// Registrations and their stable boxed context may be cancelled on any thread
// other than the callback thread. Only the driver control lock accesses them.
unsafe impl Send for Roaming {}

impl Roaming {
    fn start(runtime: &Handle, own_luid: u64) -> io::Result<Self> {
        let (events, mut receive) = mpsc::channel(1);
        let (sender, receiver) = watch::channel(0);
        let mut roaming = Self {
            context: Some(Box::new(RoamingContext { events, own_luid })),
            handles: [ptr::null_mut(); 3],
            task: runtime.spawn(async move {
                while receive.recv().await.is_some() {
                    bump_roaming(&sender);
                }
            }),
            receiver,
        };
        let context = ptr::from_ref(roaming.context.as_deref().unwrap()).cast::<c_void>();
        unsafe {
            win_result(NotifyRouteChange2(
                AF_UNSPEC,
                Some(route_changed),
                context,
                false,
                &mut roaming.handles[0],
            ))?;
            win_result(NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(interface_changed),
                context,
                false,
                &mut roaming.handles[1],
            ))?;
            win_result(NotifyUnicastIpAddressChange(
                AF_UNSPEC,
                Some(address_changed),
                context,
                false,
                &mut roaming.handles[2],
            ))?;
        }
        Ok(roaming)
    }

    fn stop(&mut self) -> io::Result<()> {
        self.task.abort();
        let mut result = Ok(());
        for handle in self.handles.iter_mut().filter(|handle| !handle.is_null()) {
            let cancelled = win_result(unsafe { CancelMibChangeNotify2(*handle) });
            if cancelled.is_ok() {
                *handle = ptr::null_mut();
            }
            result = result.and(cancelled);
        }
        result
    }
}

impl Drop for Roaming {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            tracing::warn!(%error, "could not cancel Wintun roaming notifications");
            // A registration that failed to cancel might still call back.
            if let Some(context) = self.context.take() {
                Box::leak(context);
            }
        }
    }
}

unsafe fn signal_roaming(context: *const c_void, luid: Option<u64>) {
    // The registration owns the boxed sender until all callbacks are deregistered.
    // Never block a platform callback on a watch receiver or driver control lock.
    let context = unsafe { &*context.cast::<RoamingContext>() };
    if luid != Some(context.own_luid) {
        let _ = context.events.try_send(());
    }
}

unsafe extern "system" fn route_changed(
    context: *const c_void,
    row: *const MIB_IPFORWARD_ROW2,
    _: MIB_NOTIFICATION_TYPE,
) {
    unsafe { signal_roaming(context, row.as_ref().map(|r| r.InterfaceLuid.Value)) };
}

unsafe extern "system" fn interface_changed(
    context: *const c_void,
    row: *const MIB_IPINTERFACE_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    unsafe { signal_roaming(context, row.as_ref().map(|r| r.InterfaceLuid.Value)) };
}

unsafe extern "system" fn address_changed(
    context: *const c_void,
    _: *const MIB_UNICASTIPADDRESS_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    // Even a new address on our own adapter can invalidate a LAN target.
    unsafe { signal_roaming(context, None) };
}

fn ip_interface(luid: NET_LUID_LH, family: ADDRESS_FAMILY) -> io::Result<MIB_IPINTERFACE_ROW> {
    let mut row = MIB_IPINTERFACE_ROW::default();
    unsafe { InitializeIpInterfaceEntry(&mut row) };
    row.Family = family;
    row.InterfaceLuid = luid;
    win_result(unsafe { GetIpInterfaceEntry(&mut row) })?;
    Ok(row)
}

fn set_mtu(row: &mut MIB_IPINTERFACE_ROW, mtu: u32) -> io::Result<()> {
    row.NlMtu = mtu;
    if row.Family == AF_INET {
        // A nonzero IPv4 SitePrefixLength makes SetIpInterfaceEntry reject the row.
        row.SitePrefixLength = 0;
    }
    win_result(unsafe { SetIpInterfaceEntry(row) })
}

fn sockaddr(ip: IpAddr) -> SOCKADDR_INET {
    let mut addr = SOCKADDR_INET::default();
    match ip {
        IpAddr::V4(ip) => {
            addr.Ipv4 = SOCKADDR_IN {
                sin_family: AF_INET,
                sin_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(ip.octets()),
                    },
                },
                ..SOCKADDR_IN::default()
            }
        }
        IpAddr::V6(ip) => {
            addr.Ipv6 = SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_addr: IN6_ADDR {
                    u: IN6_ADDR_0 { Byte: ip.octets() },
                },
                ..SOCKADDR_IN6::default()
            }
        }
    }
    addr
}

fn change_address(luid: NET_LUID_LH, ip: IpAddr, add: bool) -> io::Result<()> {
    let mut row = MIB_UNICASTIPADDRESS_ROW::default();
    unsafe { InitializeUnicastIpAddressEntry(&mut row) };
    row.InterfaceLuid = luid;
    row.Address = sockaddr(ip);
    row.OnLinkPrefixLength = if ip.is_ipv4() { 32 } else { 128 };
    row.PrefixOrigin = IpPrefixOriginManual;
    row.SuffixOrigin = IpSuffixOriginManual;
    row.SkipAsSource = false;
    row.DadState = IpDadStatePreferred;
    if add {
        win_result(unsafe { CreateUnicastIpAddressEntry(&row) })
    } else {
        win_deleted(unsafe { DeleteUnicastIpAddressEntry(&row) })
    }
}

fn change_route(luid: NET_LUID_LH, route: &TunRoute, add: bool) -> io::Result<()> {
    let mut row = MIB_IPFORWARD_ROW2::default();
    unsafe { InitializeIpForwardEntry(&mut row) };
    row.InterfaceLuid = luid;
    let (destination, prefix, next_hop) = match route {
        TunRoute::V4(cidr) => (
            cidr.addr().into(),
            cidr.prefix_len(),
            Ipv4Addr::UNSPECIFIED.into(),
        ),
        TunRoute::V6(cidr) => (
            cidr.addr().into(),
            cidr.prefix_len(),
            Ipv6Addr::UNSPECIFIED.into(),
        ),
    };
    row.DestinationPrefix.Prefix = sockaddr(destination);
    row.DestinationPrefix.PrefixLength = prefix;
    row.NextHop = sockaddr(next_hop);
    row.SitePrefixLength = 0;
    row.Metric = 50;
    row.Protocol = MIB_IPPROTO_NETMGMT;
    row.Loopback = false;
    row.AutoconfigureAddress = false;
    row.Publish = false;
    if add {
        win_result(unsafe { CreateIpForwardEntry2(&row) })
    } else {
        win_deleted(unsafe { DeleteIpForwardEntry2(&row) })
    }
}

struct RouteTable(NonNull<MIB_IPFORWARD_TABLE2>);

impl RouteTable {
    fn get() -> io::Result<Option<Self>> {
        let mut table = ptr::null_mut();
        let status = unsafe { GetIpForwardTable2(AF_UNSPEC, &mut table) };
        if status == ERROR_NOT_FOUND {
            return Ok(None);
        }
        win_result(status)?;
        Ok(Some(Self(NonNull::new(table).ok_or_else(|| {
            io::Error::other("IP Helper returned a null route table")
        })?)))
    }

    fn rows(&self) -> &[MIB_IPFORWARD_ROW2] {
        // IP Helper owns the allocation; the C field offset includes any padding.
        unsafe {
            let ptr = self.0.as_ptr();
            let count = (*ptr).NumEntries as usize;
            let first = (&raw const (*ptr).Table).cast::<MIB_IPFORWARD_ROW2>();
            std::slice::from_raw_parts(first, count)
        }
    }
}

impl Drop for RouteTable {
    fn drop(&mut self) {
        unsafe { FreeMibTable(self.0.as_ptr().cast()) };
    }
}

fn is_miocube_adapter(luid: &NET_LUID_LH, name: &str, description: &str) -> bool {
    if is_miocube_interface_name(name) || description.contains("miocube") {
        return true;
    }
    let mut guid = GUID::from_u128(0);
    // SAFETY: `luid` is a live interface LUID from IP Helper and `guid` is a writable output.
    let converted = unsafe { ConvertInterfaceLuidToGuid(luid, &mut guid) == 0 };
    converted
        && (guid.data1, guid.data2, guid.data3, guid.data4)
            == (
                ADAPTER_GUID.data1,
                ADAPTER_GUID.data2,
                ADAPTER_GUID.data3,
                ADAPTER_GUID.data4,
            )
}

fn is_own_ula_host(ip: Ipv6Addr, own_ula: Option<Ipv6Cidr>) -> bool {
    own_ula.is_some_and(|ula| ula.contains_ip(ip))
        || iroh::address_scope::is_excluded_virtual_ip(IpAddr::V6(ip))
}

fn adapter_addresses(exclude: NET_LUID_LH) -> io::Result<HostInterfaces> {
    let mut len = 15 * 1024;
    let mut links = HostInterfaces::new();
    for _ in 0..3 {
        // The list and the address structures behind its pointers must stay
        // inside a live, suitably aligned allocation during enumeration.
        let mut buffer = vec![0u64; (len as usize).div_ceil(size_of::<u64>())];
        let head = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let status = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                GAA_FLAG_INCLUDE_ALL_INTERFACES
                    | GAA_FLAG_SKIP_ANYCAST
                    | GAA_FLAG_SKIP_MULTICAST
                    | GAA_FLAG_SKIP_DNS_SERVER,
                ptr::null(),
                head,
                &mut len,
            )
        };
        match status {
            ERROR_BUFFER_OVERFLOW => continue,
            ERROR_NO_DATA => return Ok(links),
            status => win_result(status)?,
        }
        let mut next = head;
        while let Some(adapter) = unsafe { next.as_ref() } {
            next = adapter.Next;
            let key = unsafe { adapter.Luid.Value };
            if key == unsafe { exclude.Value } {
                continue;
            }
            // These are NUL-terminated strings within the live IP Helper buffer.
            let name = if adapter.FriendlyName.is_null() {
                String::new()
            } else {
                let name_ptr = windows::core::PCWSTR(adapter.FriendlyName);
                String::from_utf16_lossy(unsafe { name_ptr.as_wide() })
            };
            let description = if adapter.Description.is_null() {
                String::new()
            } else {
                let desc_ptr = windows::core::PCWSTR(adapter.Description);
                String::from_utf16_lossy(unsafe { desc_ptr.as_wide() })
            };
            let description = description.to_ascii_lowercase();
            if is_miocube_adapter(&adapter.Luid, &name, &description) {
                continue;
            }
            let v4_index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
            let mut link = HostInterface {
                overlay: adapter.IfType == IF_TYPE_TUNNEL
                    || overlay_name(&name)
                    || overlay_description(&description),
                name,
                index: if v4_index != 0 {
                    v4_index
                } else {
                    adapter.Ipv6IfIndex
                },
                up: adapter.OperStatus == IfOperStatusUp,
                interface_metric: adapter.Ipv4Metric,
                loopback: adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK,
                ..HostInterface::default()
            };
            let mut unicast = adapter.FirstUnicastAddress;
            while let Some(address) = unsafe { unicast.as_ref() } {
                unicast = address.Next;
                if let Some(ip) =
                    read_socket_address(&address.Address).filter(|ip| !ip.is_unspecified())
                {
                    link.addresses.push((ip, address.OnLinkPrefixLength));
                }
            }
            links.insert(key, link);
        }
        return Ok(links);
    }
    Err(io::Error::new(
        io::ErrorKind::Interrupted,
        "Windows adapter inventory changed during enumeration",
    ))
}

fn read_socket_address(address: &SOCKET_ADDRESS) -> Option<IpAddr> {
    let len = usize::try_from(address.iSockaddrLength).ok()?;
    let ptr = address.lpSockaddr;
    if ptr.is_null() || len < size_of::<ADDRESS_FAMILY>() {
        return None;
    }
    // IP Helper owns this sockaddr; verify the family-specific size before reading.
    unsafe {
        match (*ptr).sa_family {
            AF_INET if len >= size_of::<SOCKADDR_IN>() => {
                let v4 = &*ptr.cast::<SOCKADDR_IN>();
                Some(Ipv4Addr::from(v4.sin_addr.S_un.S_addr.to_ne_bytes()).into())
            }
            AF_INET6 if len >= size_of::<SOCKADDR_IN6>() => {
                let v6 = &*ptr.cast::<SOCKADDR_IN6>();
                Some(Ipv6Addr::from(v6.sin6_addr.u.Byte).into())
            }
            _ => None,
        }
    }
}

fn host_interfaces(
    exclude: NET_LUID_LH,
    own_ula: Option<Ipv6Cidr>,
) -> io::Result<HostInterfaces> {
    let mut links = adapter_addresses(exclude)?;
    if let Some(table) = RouteTable::get()? {
        for row in table.rows() {
            let len = row.DestinationPrefix.PrefixLength;
            if row.Loopback || len == 0 {
                continue;
            }
            let Some(link) = links.get_mut(&unsafe { row.InterfaceLuid.Value }) else {
                continue;
            };
            let address = row.DestinationPrefix.Prefix;
            let ip = unsafe {
                match address.si_family {
                    AF_INET => IpAddr::V4(Ipv4Addr::from(
                        address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes(),
                    )),
                    AF_INET6 => IpAddr::V6(Ipv6Addr::from(address.Ipv6.sin6_addr.u.Byte)),
                    _ => continue,
                }
            };
            if is_non_unicast_or_link_local(ip)
                || is_transient_windows_route(
                    ip,
                    len,
                    row.Protocol,
                    row.Origin,
                    row.ValidLifetime,
                    row.Immortal,
                    row.AutoconfigureAddress,
                )
            {
                continue;
            }
            if link.overlay && matches!(ip, IpAddr::V6(v6) if len == 128 && is_own_ula_host(v6, own_ula)) {
                continue;
            }
            let on_link = unsafe {
                match row.NextHop.si_family {
                    AF_INET => row.NextHop.Ipv4.sin_addr.S_un.S_addr == 0,
                    AF_INET6 => row.NextHop.Ipv6.sin6_addr.u.Byte == [0; 16],
                    _ => false,
                }
            };
            link.routes.push(HostRoute {
                ip,
                len,
                on_link,
                metric: row.Metric.saturating_add(if ip.is_ipv4() {
                    link.interface_metric
                } else {
                    0
                }),
            });
        }
    }
    Ok(links)
}

pub(super) fn inventory() -> io::Result<HostInterfaces> {
    host_interfaces(NET_LUID_LH::default(), None)
}

pub(super) struct WindowsWintun {
    shared: Arc<Shared>,
    packets: Mutex<mpsc::Receiver<Vec<u8>>>,
    read: AsyncMutex<()>,
}

struct Shared {
    identity: TunIdentity,
    luid: NET_LUID_LH,
    control: Mutex<Control>,
    writer: Mutex<Option<Arc<Session>>>,
    shutdown: watch::Sender<bool>,
}

struct Control {
    adapter: Option<Arc<Adapter>>,
    owner: Option<WintunLease>,
    reader: Option<PacketReader>,
    roaming: Option<Roaming>,
    original_mtus: Vec<(ADDRESS_FAMILY, u32)>,
    applied: AppliedConfig,
    applied_pool: Option<VirtualNetworkPool>,
}

impl WindowsWintun {
    pub(super) fn open(config: TunConfig) -> io::Result<Self> {
        if !config.service_mode {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Windows virtual networking requires MioCube service mode",
            ));
        }
        require_local_system()?;
        let runtime = Handle::try_current().map_err(io::Error::other)?;
        let api = WintunApi::load(&config)?;
        let mut owner = WintunLease::acquire()?;
        let adapter = Arc::new(Adapter::open(api, &config.interface_name, &mut owner)?);
        let luid = adapter.luid;
        let mut index = 0;
        win_result(unsafe { ConvertInterfaceLuidToIndex(&luid, &mut index) })?;
        let session = Arc::new(Session::start(adapter.clone())?);
        let (sender, packets) = mpsc::channel(PACKET_QUEUE_LEN);
        let tun = Self {
            shared: Arc::new(Shared {
                identity: TunIdentity {
                    name: config.interface_name,
                    index,
                    mtu: config.mtu,
                },
                luid,
                control: Mutex::new(Control {
                    adapter: Some(adapter),
                    owner: Some(owner),
                    reader: None,
                    roaming: None,
                    original_mtus: Vec::new(),
                    applied: AppliedConfig::default(),
                    applied_pool: None,
                }),
                writer: Mutex::new(Some(session.clone())),
                shutdown: watch::channel(false).0,
            }),
            packets: Mutex::new(packets),
            read: AsyncMutex::new(()),
        };
        {
            let mut control = tun.shared.control.lock().unwrap();
            for family in [AF_INET, AF_INET6] {
                let mut row = ip_interface(luid, family)?;
                let original = row.NlMtu;
                if original != u32::from(config.mtu) {
                    set_mtu(&mut row, u32::from(config.mtu))?;
                    control.original_mtus.push((family, original));
                }
            }
            control.roaming = Some(Roaming::start(&runtime, unsafe { luid.Value })?);
            control.reader = Some(PacketReader::start(session, sender)?);
        }
        Ok(tun)
    }

    fn host_interfaces(&self) -> io::Result<HostInterfaces> {
        if *self.shared.shutdown.borrow() {
            return Err(closed());
        }
        let own_ula = self
            .shared
            .control
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .applied_pool
            .map(|pool| pool.ipv6_ula);
        host_interfaces(self.shared.luid, own_ula)
    }
}

impl Shared {
    fn close(&self) -> io::Result<()> {
        let mut control = self.control.lock().unwrap_or_else(|e| e.into_inner());
        let session = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.shutdown.send_replace(true);
        let mut result = Ok(());
        if let Some(reader) = control.reader.as_mut() {
            let stopped = reader.stop();
            if reader.join.is_none() {
                control.reader = None;
            }
            result = result.and(stopped);
        }
        drop(session);
        if let Some(roaming) = control.roaming.as_mut() {
            let cancelled = roaming.stop();
            if cancelled.is_ok() {
                control.roaming = None;
            }
            result = result.and(cancelled);
        }
        if control.adapter.is_some() {
            let routes = control
                .applied
                .replace_routes(&BTreeSet::new(), |route, add| {
                    change_route(self.luid, route, add)
                });
            let addresses = control
                .applied
                .replace_addresses(TunAddressConfig::default(), |address, add| {
                    change_address(self.luid, address, add)
                });
            let mut mtus = Ok(());
            control.original_mtus.retain(|&(family, mtu)| {
                let restored =
                    ip_interface(self.luid, family).and_then(|mut row| set_mtu(&mut row, mtu));
                let failed = restored.is_err();
                // Keep the first error but attempt both families.
                if mtus.is_ok() {
                    mtus = restored;
                }
                failed
            });
            result.and(routes).and(addresses).and(mtus)?;
            control.applied_pool = None;
            control.adapter.take();
        } else {
            result?;
        }
        if let Some(owner) = &mut control.owner {
            owner.finish_removal()?;
            control.owner = None;
        }
        Ok(())
    }
}

impl TunDriver for WindowsWintun {
    fn identity(&self) -> TunIdentity {
        self.shared.identity.clone()
    }

    fn is_active(&self) -> bool {
        !*self.shared.shutdown.borrow()
    }

    fn read_packet<'a>(&'a self) -> BoxFuture<'a, io::Result<Vec<u8>>> {
        Box::pin(async move {
            // Receiver::poll_recv retains just one waker. The receiver itself
            // is borrowed only for the poll, so close can discard its queue.
            let _read = self.read.lock().await;
            let mut shutdown = self.shared.shutdown.subscribe();
            if *shutdown.borrow() {
                return Err(closed());
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => Err(closed()),
                packet = std::future::poll_fn(|cx| self.packets.lock().unwrap().poll_recv(cx)) =>
                    packet.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Wintun packet reader stopped")),
            }
        })
    }

    fn write_packet<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move {
            let writer = self.shared.writer.lock().unwrap();
            writer.as_ref().ok_or_else(closed)?.send(packet)
        })
    }

    fn apply_config(&self, desired: TunDesired) -> BoxFuture<'_, io::Result<TunApplied>> {
        Box::pin(async move {
            let routes = super::validated_routes(&desired.routes, true)?;
            let shared = self.shared.clone();
            tokio::task::spawn_blocking(move || {
                let mut control = shared.control.lock().unwrap();
                if *shared.shutdown.borrow() {
                    return Err(closed());
                }
                let applied = &mut control.applied;
                applied.replace_addresses(desired.addresses, |addr, add| {
                    change_address(shared.luid, addr, add)
                })?;
                applied
                    .replace_routes(&routes, |route, add| change_route(shared.luid, route, add))?;
                control.applied_pool = Some(desired.pool);
                Ok(TunApplied {
                    identity: shared.identity.clone(),
                    active: true,
                    lease_generation: None,
                })
            })
            .await
            .map_err(io::Error::other)?
        })
    }

    fn host_network_inventory(&self) -> Result<super::HostNetworkInventory, super::TunError> {
        Ok(desktop_inventory::project(self.host_interfaces()?))
    }

    fn guarantees_physical_precedence(&self) -> bool {
        false
    }

    fn subscribe_roaming(&self) -> Option<watch::Receiver<u64>> {
        let control = self.shared.control.lock().unwrap();
        let mut receiver = control.roaming.as_ref()?.receiver.clone();
        receiver.mark_unchanged();
        Some(receiver)
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move {
            let shared = self.shared.clone();
            let result = tokio::task::spawn_blocking(move || shared.close())
                .await
                .map_err(io::Error::other)?;
            let mut packets = self.packets.lock().unwrap();
            packets.close();
            while packets.try_recv().is_ok() {}
            result
        })
    }
}

impl Drop for WindowsWintun {
    fn drop(&mut self) {
        if let Err(error) = self.shared.close() {
            tracing::warn!(%error, "could not fully clean up MioCube Wintun");
        }
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[tokio::test]
    async fn bounded_handoff_preserves_burst_and_stops_while_full() {
        let (tx, mut rx) = mpsc::channel(PACKET_QUEUE_LEN);
        let runtime = Handle::current();
        let stop = CancellationToken::new();
        let token = stop.clone();
        let producer = thread::spawn(move || {
            let mut stalls = 0;
            let mut batch = None;
            for i in 0..PACKET_QUEUE_LEN * 2 {
                PacketReader::reserve(&runtime, &token, &tx, &mut stalls, &mut batch)
                    .unwrap()
                    .send(i.to_ne_bytes().to_vec());
            }
            for _ in 0..PACKET_QUEUE_LEN {
                PacketReader::reserve(&runtime, &token, &tx, &mut stalls, &mut batch)
                    .unwrap()
                    .send(Vec::new());
            }
            assert!(
                PacketReader::reserve(&runtime, &token, &tx, &mut stalls, &mut batch).is_none()
            );
        });
        for i in 0..PACKET_QUEUE_LEN * 2 {
            assert_eq!(rx.recv().await.unwrap(), i.to_ne_bytes());
        }
        let full = tokio::time::timeout(Duration::from_secs(3), async {
            while rx.len() != PACKET_QUEUE_LEN {
                tokio::task::yield_now().await;
            }
        })
        .await;
        stop.cancel();
        producer.join().unwrap();
        full.unwrap();
    }

    #[test]
    fn program_root_matches_verbatim_drive_but_not_siblings() {
        let root = Path::new(r"C:\Program Files");
        assert!(same_program_root(Path::new(r"\\?\c:\PROGRAM FILES"), root));
        assert!(!same_program_root(Path::new(r"C:\Program Files.old"), root));
        assert!(!same_program_root(Path::new(r"D:\Program Files"), root));
    }
}
