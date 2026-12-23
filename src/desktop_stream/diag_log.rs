//! Opt-in structured JSONL streaming diagnostic trace for root-cause latency
//! and framerate investigations.
//!
//! Zero overhead when inactive: `enabled()` is a single relaxed atomic load and
//! emits nothing unless enabled via `MIOCUBE_STREAM_DIAG_DIR` or a platform
//! ACL-protected flag file. When active, writes are offloaded to a bounded
//! non-blocking background writer thread (drop-on-full, capped per file) so
//! Tokio workers and hot mutexes never block on disk I/O.

#[cfg(target_arch = "wasm32")]
mod imp {
    pub(crate) fn refresh_enabled() -> bool {
        false
    }

    #[inline]
    pub(crate) fn enabled() -> bool {
        false
    }

    pub(crate) fn emit(_role: &'static str, _fields_json: &str) {}
}

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::{
        collections::HashMap,
        fs::{File, OpenOptions},
        io::Write,
        path::PathBuf,
        sync::{
            Mutex, OnceLock,
            atomic::{AtomicBool, Ordering},
            mpsc::{self, SyncSender},
        },
        thread,
        time::{SystemTime, UNIX_EPOCH},
    };

    /// Maximum queued diagnostic lines before silently dropping new events.
    const MAX_QUEUED_EVENTS: usize = 1024;
    /// Hard per-file cap (16 MiB) so an enabled trace can never exhaust disk space.
    const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

    enum DiagCommand {
        Write {
            dir: PathBuf,
            role: &'static str,
            line: String,
        },
        Reset,
    }

    static ENABLED: AtomicBool = AtomicBool::new(false);
    static ACTIVE_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    static WRITER: OnceLock<SyncSender<DiagCommand>> = OnceLock::new();

    fn active_dir_slot() -> &'static Mutex<Option<PathBuf>> {
        ACTIVE_DIR.get_or_init(|| Mutex::new(None))
    }

    fn resolve_dir() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("MIOCUBE_STREAM_DIAG_DIR") {
            let p = PathBuf::from(dir);
            if !p.as_os_str().is_empty() {
                return Some(p);
            }
        }
        #[cfg(windows)]
        {
            // Prefer ACL-protected machine logs directory (SYSTEM/Administrators)
            // or per-user LocalAppData directory so low-privilege users cannot
            // hijack Session 0 SYSTEM writes through world-writable C:\Temp.
            if let Some(program_data) = std::env::var_os("ProgramData") {
                let machine_dir = PathBuf::from(program_data).join("MioCube").join("logs");
                if machine_dir.join("stream-diag.on").exists() {
                    return Some(machine_dir);
                }
            }
            if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
                let user_dir = PathBuf::from(local_app_data)
                    .join("org.miocube.onboarding")
                    .join("diag");
                if user_dir.join("stream-diag.on").exists() {
                    return Some(user_dir);
                }
            }
        }
        None
    }

    fn ensure_writer() -> &'static SyncSender<DiagCommand> {
        WRITER.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<DiagCommand>(MAX_QUEUED_EVENTS);
            let _ = thread::Builder::new()
                .name("miocube-stream-diag".into())
                .spawn(move || {
                    struct OpenLog {
                        dir: PathBuf,
                        file: File,
                        bytes_written: u64,
                    }
                    let mut files: HashMap<&'static str, Option<OpenLog>> = HashMap::new();
                    let pid = std::process::id();
                    while let Ok(cmd) = rx.recv() {
                        match cmd {
                            DiagCommand::Reset => {
                                files.clear();
                            }
                            DiagCommand::Write { dir, role, line } => {
                                let reopen = match files.get(role) {
                                    Some(Some(existing)) => existing.dir != dir,
                                    Some(None) => false,
                                    None => true,
                                };
                                if reopen {
                                    let _ = std::fs::create_dir_all(&dir);
                                    let path = dir.join(format!("miocube-stream-diag-{role}-{pid}.jsonl"));
                                    let opened = OpenOptions::new()
                                        .create(true)
                                        .append(true)
                                        .open(&path)
                                        .ok()
                                        .map(|file| {
                                            let bytes_written = file
                                                .metadata()
                                                .map(|m| m.len())
                                                .unwrap_or(0);
                                            OpenLog {
                                                dir,
                                                file,
                                                bytes_written,
                                            }
                                        });
                                    files.insert(role, opened);
                                }
                                if let Some(Some(entry)) = files.get_mut(role) {
                                    if entry.bytes_written >= MAX_FILE_BYTES {
                                        continue;
                                    }
                                    if entry.file.write_all(line.as_bytes()).is_ok() {
                                        entry.bytes_written = entry
                                            .bytes_written
                                            .saturating_add(line.len() as u64);
                                    }
                                }
                            }
                        }
                    }
                });
            tx
        })
    }

    pub(crate) fn refresh_enabled() -> bool {
        let dir = resolve_dir();
        let on = dir.is_some();
        if let Ok(mut guard) = active_dir_slot().lock() {
            let changed = *guard != dir;
            *guard = dir;
            if changed && !on {
                if let Some(tx) = WRITER.get() {
                    let _ = tx.try_send(DiagCommand::Reset);
                }
            }
        }
        ENABLED.store(on, Ordering::Relaxed);
        on
    }

    #[inline]
    pub(crate) fn enabled() -> bool {
        ENABLED.load(Ordering::Relaxed)
    }

    fn now_epoch_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub(crate) fn emit(role: &'static str, fields_json: &str) {
        if !enabled() {
            return;
        }
        let dir = match active_dir_slot().lock() {
            Ok(guard) => guard.clone(),
            Err(_) => return,
        };
        let Some(dir) = dir else {
            ENABLED.store(false, Ordering::Relaxed);
            return;
        };
        let pid = std::process::id();
        let ts = now_epoch_ms();
        let line = format!("{{\"ts\":{ts},\"pid\":{pid},\"role\":\"{role}\",{fields_json}}}\n");
        let _ = ensure_writer().try_send(DiagCommand::Write { dir, role, line });
    }
}

pub(crate) use imp::{emit, enabled, refresh_enabled};
