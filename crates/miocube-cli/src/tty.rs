use std::{
    io::{self, Read},
    path::Path,
};

use miocube_types::host_ipc::{LocalApiErrorCode, LocalApiStreamSpec, StreamOpenMeta};
use tokio::sync::mpsc;
use zeroize::{Zeroize, Zeroizing};

use crate::{
    cli::Endpoint,
    file_stream::read_secret_file,
    output::{CliError, Output, Result, TerminalOutput, TerminalWrite},
    transport::{StreamFrame, open_stream},
};

const MAX_PASSPHRASE_BYTES: usize = 4096;
const DEFAULT_SIZE: (u16, u16) = (80, 24);

pub(crate) async fn read_passphrase_masked(
    path: Option<&Path>,
    output: &mut Output<'_>,
) -> Result<Zeroizing<String>> {
    let mut bytes = match path {
        Some(path) if path != Path::new("-") => read_secret_file(path, MAX_PASSPHRASE_BYTES + 2)?,
        source => {
            let prompt = source.is_none();
            if prompt && !platform::stdin_is_terminal() {
                return Err(CliError::usage(
                    "the passphrase prompt requires a terminal; use --passphrase-file - for stdin",
                ));
            }
            if !prompt && platform::stdin_is_terminal() {
                return Err(CliError::usage(
                    "--passphrase-file - requires redirected stdin",
                ));
            }
            let mut interrupt = Interrupt::new()?;
            let _echo = prompt.then(platform::disable_echo).transpose()?;
            if prompt {
                output.notice("Enter passphrase:")?;
            }
            let (sender, receiver) = tokio::sync::oneshot::channel();
            std::thread::Builder::new()
                .name("miocube-passphrase".into())
                .spawn(move || {
                    let _ = sender.send(platform::read_secret_stdin(prompt));
                })?;
            tokio::select! {
                biased;
                _ = interrupt.wait() => return Err(interrupted()),
                result = receiver => result.map_err(|_| CliError::failed("passphrase reader stopped"))??,
            }
        }
    };
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    if bytes.is_empty() || bytes.len() > MAX_PASSPHRASE_BYTES {
        return Err(CliError::usage("passphrase is empty or too long"));
    }
    // Move the existing allocation on success; wipe invalid UTF-8 before returning.
    match String::from_utf8(std::mem::take(&mut *bytes)) {
        Ok(value) => Ok(Zeroizing::new(value)),
        Err(error) => {
            drop(Zeroizing::new(error.into_bytes()));
            Err(CliError::usage("passphrase must be UTF-8"))
        }
    }
}

const PASSPHRASE_READ_LIMIT: usize = MAX_PASSPHRASE_BYTES + 3;

fn read_secret_bytes(
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> io::Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(vec![0; PASSPHRASE_READ_LIMIT]);
    let mut used = 0;
    while used < bytes.len() {
        let count = match read(&mut bytes[used..]) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if let Some(newline) = bytes[used..used + count].iter().position(|&b| b == b'\n') {
            used += newline + 1;
            break;
        }
        used += count;
    }
    bytes[used..].zeroize();
    bytes.truncate(used);
    Ok(bytes)
}

pub(crate) fn interrupted() -> CliError {
    CliError::remote(LocalApiErrorCode::Cancelled, "interrupted".to_owned())
}

pub(crate) use platform::Interrupt;

pub(crate) async fn ssh(
    endpoint: &Endpoint,
    output: &mut Output<'_>,
    peer: String,
    workspace: Option<String>,
    command: Vec<String>,
) -> Result<i32> {
    let one_shot = !command.is_empty();
    let tty_input = platform::stdin_is_terminal();
    let tty_output = platform::stdout_is_terminal() && !output.is_json();
    let resize_terminal = !one_shot && (tty_input || tty_output);
    let mut interrupt = Interrupt::new()?;
    let mut resize = resize_terminal.then(platform::Resize::new).transpose()?;
    let (cols, rows) = if tty_input || tty_output {
        terminal_size()
    } else {
        DEFAULT_SIZE
    };
    let spec = LocalApiStreamSpec::Terminal {
        peer,
        workspace: workspace.clone(),
        command: shell_command(command),
        cols,
        rows,
    };
    let (cancel_output, sender, mut written) = TerminalOutput::start(output.is_json())?;
    let (mut reader, mut writer, meta) = tokio::select! {
        biased;
        _ = interrupt.wait() => return Err(interrupted()),
        result = async {
            open_stream(endpoint.connect().await?, spec, |event| {
                sender.try_send(TerminalWrite::Event(event.clone()))
                    .map_err(|_| CliError::failed("terminal output unavailable while opening stream"))
            }).await
        } => result?,
    };

    if let Some(name) = retained_workspace(meta, one_shot, workspace.as_deref())? {
        sender
            .try_send(TerminalWrite::Workspace(name))
            .map_err(|_| CliError::failed("cannot report terminal workspace"))?;
    }
    let mut mode = Some(platform::RawMode::new(
        !one_shot && tty_input,
        !one_shot && tty_output,
    )?);
    let mut input = read_stdin()?;
    let remote_output = async move {
        loop {
            let message = match reader.next().await? {
                StreamFrame::Data(bytes) => TerminalWrite::Bytes(bytes),
                StreamFrame::Event(event) => TerminalWrite::Event(event),
                StreamFrame::Closed { exit_code } => {
                    let code = if one_shot {
                        exit_code.ok_or_else(|| {
                            CliError::failed("remote command closed without an exit code")
                        })?
                    } else {
                        0
                    };
                    sender
                        .send(TerminalWrite::Closed)
                        .await
                        .map_err(|_| CliError::failed("terminal output writer stopped"))?;
                    return Ok::<i32, CliError>(code);
                }
            };
            sender
                .send(message)
                .await
                .map_err(|_| CliError::failed("terminal output writer stopped"))?;
        }
    };
    let local_input = async {
        let mut input_open = true;
        let mut size = (cols, rows);
        loop {
            tokio::select! {
                message = input.recv(), if input_open => match message {
                    Some(Ok(bytes)) => writer.bytes(&bytes).await?,
                    Some(Err(error)) => return Err(CliError::io(error, "read terminal input")),
                    None => {
                        input_open = false;
                        if one_shot {
                            // For a one-shot terminal, StreamClose ends stdin
                            // without ending output or discarding the exit status.
                            writer.close().await?;
                        }
                    }
                },
                _ = wait_for_resize(resize.as_mut()), if resize.is_some() => {
                    let updated = terminal_size();
                    if updated != size {
                        writer.resize(updated.0, updated.1).await?;
                        size = updated;
                    }
                }
                else => std::future::pending::<()>().await,
            }
        }
    };
    let exit_code = tokio::select! {
        biased;
        _ = interrupt.wait() => return Err(interrupted()),
        result = &mut written => {
            result.map_err(|_| CliError::failed("terminal output writer stopped"))??;
            return Err(CliError::failed("terminal output writer closed early"));
        }
        result = remote_output => result?,
        result = local_input => return result,
    };
    // A redirected stream does not need the console modes to drain. Keep VT
    // processing active for console output until its last queued bytes land.
    if !tty_output {
        drop(mode.take());
    }
    // Still handle Ctrl+C while draining output into a blocked pipe.
    tokio::select! {
        biased;
        _ = interrupt.wait() => return Err(interrupted()),
        result = written => result.map_err(|_| CliError::failed("terminal output writer stopped"))??,
    }
    drop(cancel_output);
    Ok(exit_code)
}

fn retained_workspace(
    meta: StreamOpenMeta,
    one_shot: bool,
    requested: Option<&str>,
) -> Result<Option<String>> {
    let StreamOpenMeta::Terminal { workspace } = meta else {
        return Err(CliError::failed("daemon did not confirm a terminal"));
    };
    match workspace {
        None if one_shot => Ok(None),
        Some(name) if !one_shot => {
            miocube_core::terminal::validate_workspace(&name)?;
            if requested.is_some_and(|expected| expected != name) {
                return Err(CliError::failed("daemon attached a different workspace"));
            }
            Ok(Some(name))
        }
        _ => Err(CliError::failed("invalid terminal workspace receipt")),
    }
}

#[test]
fn interactive_workspace_must_be_the_actual_attachment() {
    let name = format!("mio-{}", "a".repeat(32));
    let other = format!("mio-{}", "b".repeat(32));
    let meta = |workspace: Option<&str>| StreamOpenMeta::Terminal {
        workspace: workspace.map(str::to_owned),
    };
    assert_eq!(
        retained_workspace(meta(Some(&name)), false, None).unwrap(),
        Some(name.clone())
    );
    assert!(retained_workspace(meta(Some(&name)), false, Some(&name)).is_ok());
    assert!(retained_workspace(meta(Some(&name)), false, Some(&other)).is_err());
    assert!(retained_workspace(meta(Some("api-prod")), false, None).is_ok());
    assert!(retained_workspace(meta(Some("0")), false, None).is_ok());
    assert!(retained_workspace(meta(Some("bad:name")), false, None).is_err());
    assert!(retained_workspace(meta(Some("../escape")), false, None).is_err());
    assert!(retained_workspace(meta(Some("-flag")), false, None).is_err());
    assert!(retained_workspace(meta(None), false, None).is_err());
    assert!(retained_workspace(meta(Some(&name)), true, None).is_err());
    assert_eq!(retained_workspace(meta(None), true, None).unwrap(), None);
}

fn shell_command(command: Vec<String>) -> Option<String> {
    if command.is_empty() {
        return None;
    }
    let mut line = Zeroizing::new(String::new());
    for (index, word) in command.into_iter().enumerate() {
        let word = Zeroizing::new(word);
        if index != 0 {
            line.push(' ');
        }
        if !word.is_empty()
            && word
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_./:@%+,=".contains(&byte))
        {
            line.push_str(&word);
        } else {
            line.push('\'');
            for ch in word.chars() {
                if ch == '\'' {
                    line.push_str("'\\''");
                } else {
                    line.push(ch);
                }
            }
            line.push('\'');
        }
    }
    Some(std::mem::take(&mut *line))
}

fn terminal_size() -> (u16, u16) {
    platform::size().map_or(DEFAULT_SIZE, |(cols, rows)| {
        (cols.clamp(2, 512), rows.clamp(2, 512))
    })
}

async fn wait_for_resize(resize: Option<&mut platform::Resize>) {
    if let Some(resize) = resize {
        resize.wait().await;
    }
}

fn read_stdin() -> io::Result<mpsc::Receiver<io::Result<Vec<u8>>>> {
    let (sender, receiver) = mpsc::channel(4);
    // Stdio reads can block indefinitely. A dedicated thread avoids a blocking
    // Tokio task holding runtime shutdown open after the remote stream ends.
    std::thread::Builder::new()
        .name("miocube-stdin".into())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut buffer = [0; 16 * 1024];
            loop {
                let value = match stdin.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => Ok(buffer[..count].to_vec()),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = sender.blocking_send(Err(error));
                        break;
                    }
                };
                if sender.blocking_send(value).is_err() {
                    break;
                }
            }
        })?;
    Ok(receiver)
}

#[cfg(unix)]
mod platform {
    use std::{
        io::{self, IsTerminal},
        mem::MaybeUninit,
        os::fd::RawFd,
    };
    use zeroize::Zeroizing;

    use tokio::signal::unix::{Signal, SignalKind, signal};

    pub(super) fn stdin_is_terminal() -> bool {
        io::stdin().is_terminal()
    }

    pub(super) fn stdout_is_terminal() -> bool {
        io::stdout().is_terminal()
    }

    pub(super) fn read_secret_stdin(_prompt: bool) -> io::Result<Zeroizing<Vec<u8>>> {
        super::read_secret_bytes(|buffer| {
            // SAFETY: the slice is writable and stdin is borrowed, not closed.
            let count =
                unsafe { libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len()) };
            if count < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(count as usize)
            }
        })
    }

    pub(super) struct Mode {
        fd: RawFd,
        original: libc::termios,
    }

    impl Mode {
        fn change(fd: RawFd, update: impl FnOnce(&mut libc::termios)) -> io::Result<Self> {
            let mut original = MaybeUninit::uninit();
            // SAFETY: fd is a standard terminal descriptor and libc initializes
            // the termios out parameter on success.
            if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let original = unsafe { original.assume_init() };
            let mut mode = original;
            update(&mut mode);
            // SAFETY: mode came from this descriptor's current termios.
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &mode) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { fd, original })
        }
    }

    impl Drop for Mode {
        fn drop(&mut self) {
            // SAFETY: restore the settings previously read on this descriptor.
            while unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.original) } != 0 {
                if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    break;
                }
            }
        }
    }

    pub(super) fn disable_echo() -> io::Result<Mode> {
        Mode::change(libc::STDIN_FILENO, |mode| mode.c_lflag &= !libc::ECHO)
    }

    pub(super) struct RawMode {
        _mode: Option<Mode>,
    }

    impl RawMode {
        pub fn new(input: bool, _output: bool) -> io::Result<Self> {
            let _mode = input
                .then(|| {
                    Mode::change(libc::STDIN_FILENO, |mode| {
                        // SAFETY: cfmakeraw modifies an initialized termios in place.
                        unsafe { libc::cfmakeraw(mode) };
                        // Deliver Ctrl+C locally even if the SSH input or output
                        // queue is full. Disable the other signal-generating keys.
                        mode.c_lflag |= libc::ISIG;
                        mode.c_cc[libc::VINTR] = 3;
                        let disabled =
                            unsafe { libc::fpathconf(libc::STDIN_FILENO, libc::_PC_VDISABLE) };
                        let disabled = libc::cc_t::try_from(disabled).unwrap_or(0);
                        mode.c_cc[libc::VQUIT] = disabled;
                        mode.c_cc[libc::VSUSP] = disabled;
                        #[cfg(any(
                            target_os = "macos",
                            target_os = "freebsd",
                            target_os = "netbsd",
                            target_os = "openbsd",
                            target_os = "dragonfly"
                        ))]
                        {
                            mode.c_cc[libc::VDSUSP] = disabled;
                        }
                    })
                })
                .transpose()?;
            Ok(Self { _mode })
        }
    }

    pub(super) fn size() -> Option<(u16, u16)> {
        for fd in [libc::STDOUT_FILENO, libc::STDIN_FILENO] {
            let mut size = MaybeUninit::<libc::winsize>::uninit();
            // SAFETY: TIOCGWINSZ writes to the provided winsize on success.
            if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, size.as_mut_ptr()) } == 0 {
                let size = unsafe { size.assume_init() };
                if size.ws_col > 0 && size.ws_row > 0 {
                    return Some((size.ws_col, size.ws_row));
                }
            }
        }
        None
    }

    pub(super) struct Resize(Signal);

    impl Resize {
        pub fn new() -> io::Result<Self> {
            Ok(Self(signal(SignalKind::window_change())?))
        }

        pub async fn wait(&mut self) {
            self.0.recv().await;
        }
    }

    pub(crate) struct Interrupt {
        int: Signal,
        term: Signal,
    }

    impl Interrupt {
        pub fn new() -> io::Result<Self> {
            Ok(Self {
                int: signal(SignalKind::interrupt())?,
                term: signal(SignalKind::terminate())?,
            })
        }

        pub async fn wait(&mut self) {
            tokio::select! {
                _ = self.int.recv() => {}
                _ = self.term.recv() => {}
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::{
        fs::OpenOptions, io, mem::MaybeUninit, os::windows::io::AsRawHandle as _, ptr,
        time::Duration,
    };
    use zeroize::Zeroizing;

    use tokio::{
        signal::windows::{CtrlBreak, CtrlC, ctrl_break, ctrl_c},
        time::{Interval, MissedTickBehavior},
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_BROKEN_PIPE, ERROR_HANDLE_EOF, HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::ReadFile,
        System::Console::{
            CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
            ENABLE_PROCESSED_INPUT, ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
            ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetConsoleScreenBufferInfo,
            GetStdHandle, ReadConsoleW, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
        },
    };

    pub(super) fn stdin_is_terminal() -> bool {
        is_console(STD_INPUT_HANDLE)
    }

    pub(super) fn stdout_is_terminal() -> bool {
        is_console(STD_OUTPUT_HANDLE)
    }

    fn is_console(stream: u32) -> bool {
        let mut mode = 0;
        // SAFETY: GetConsoleMode checks the borrowed standard handle.
        unsafe { GetConsoleMode(GetStdHandle(stream), &mut mode) != 0 }
    }

    pub(super) fn read_secret_stdin(prompt: bool) -> io::Result<Zeroizing<Vec<u8>>> {
        // SAFETY: borrowed handle, used only while this process is live.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        if !prompt {
            return super::read_secret_bytes(|buffer| {
                let mut count = 0;
                // SAFETY: buffer is writable, and standard input is synchronous.
                if unsafe {
                    ReadFile(
                        handle,
                        buffer.as_mut_ptr(),
                        buffer.len() as u32,
                        &mut count,
                        ptr::null_mut(),
                    )
                } != 0
                {
                    return Ok(count as usize);
                }
                let error = io::Error::last_os_error();
                match error.raw_os_error().map(|code| code as u32) {
                    Some(ERROR_BROKEN_PIPE | ERROR_HANDLE_EOF) => Ok(0),
                    _ => Err(error),
                }
            });
        }

        // Read UTF-16 directly from the console, independent of the console
        // code page and without leaving plaintext in a shared stdin buffer.
        let mut wide = Zeroizing::new(vec![0u16; super::PASSPHRASE_READ_LIMIT]);
        let mut used = 0;
        while used < wide.len() {
            let mut count = 0;
            // SAFETY: the remainder of wide is writable for exactly this many UTF-16 units.
            if unsafe {
                ReadConsoleW(
                    handle,
                    wide[used..].as_mut_ptr().cast(),
                    (wide.len() - used) as u32,
                    &mut count,
                    ptr::null(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            used += count as usize;
            if count == 0 || wide[..used].contains(&(b'\n' as u16)) {
                break;
            }
        }
        let line = wide[..used]
            .split_inclusive(|&unit| unit == b'\n' as u16)
            .next()
            .unwrap_or(&[]);
        let mut bytes = Zeroizing::new(Vec::with_capacity(super::PASSPHRASE_READ_LIMIT));
        let mut encoded = Zeroizing::new([0; 4]);
        for ch in char::decode_utf16(line.iter().copied()) {
            let ch = ch.map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid passphrase text")
            })?;
            let encoded = ch.encode_utf8(&mut *encoded).as_bytes();
            if bytes.len() + encoded.len() >= super::PASSPHRASE_READ_LIMIT {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "passphrase is too long",
                ));
            }
            bytes.extend_from_slice(encoded);
        }
        Ok(bytes)
    }

    pub(super) struct Mode {
        handle: HANDLE,
        original: u32,
    }

    impl Mode {
        fn change(stream: u32, update: impl FnOnce(u32) -> u32) -> io::Result<Self> {
            let mut original = 0;
            // SAFETY: GetStdHandle returns a borrowed process handle;
            // GetConsoleMode checks whether it represents a console.
            let handle = unsafe { GetStdHandle(stream) };
            if handle.is_null()
                || handle == INVALID_HANDLE_VALUE
                || unsafe { GetConsoleMode(handle, &mut original) } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if unsafe { SetConsoleMode(handle, update(original)) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle, original })
        }
    }

    impl Drop for Mode {
        fn drop(&mut self) {
            // SAFETY: restore the mode saved from the same standard handle.
            unsafe { SetConsoleMode(self.handle, self.original) };
        }
    }

    pub(super) fn disable_echo() -> io::Result<Mode> {
        Mode::change(STD_INPUT_HANDLE, |mode| mode & !ENABLE_ECHO_INPUT)
    }

    pub(super) struct RawMode {
        _input: Option<Mode>,
        _output: Option<Mode>,
    }

    impl RawMode {
        pub fn new(input: bool, output: bool) -> io::Result<Self> {
            let _input = input
                .then(|| {
                    Mode::change(STD_INPUT_HANDLE, |mode| {
                        (mode & !(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT))
                            | ENABLE_PROCESSED_INPUT
                            | ENABLE_VIRTUAL_TERMINAL_INPUT
                    })
                })
                .transpose()?;
            let _output = output
                .then(|| {
                    Mode::change(STD_OUTPUT_HANDLE, |mode| {
                        mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                    })
                })
                .transpose()?;
            Ok(Self { _input, _output })
        }
    }

    pub(super) fn size() -> Option<(u16, u16)> {
        // SAFETY: the standard handle is borrowed, and console_size validates it.
        console_size(unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }).or_else(|| {
            let console = OpenOptions::new().read(true).open("CONOUT$").ok()?;
            console_size(console.as_raw_handle())
        })
    }

    fn console_size(handle: HANDLE) -> Option<(u16, u16)> {
        let mut info = MaybeUninit::<CONSOLE_SCREEN_BUFFER_INFO>::uninit();
        // SAFETY: on success the API initializes the supplied info.
        unsafe {
            if GetConsoleScreenBufferInfo(handle, info.as_mut_ptr()) == 0 {
                return None;
            }
            let window = info.assume_init().srWindow;
            let cols = i32::from(window.Right) - i32::from(window.Left) + 1;
            let rows = i32::from(window.Bottom) - i32::from(window.Top) + 1;
            Some((u16::try_from(cols).ok()?, u16::try_from(rows).ok()?))
        }
    }

    pub(super) struct Resize(Interval);

    impl Resize {
        pub fn new() -> io::Result<Self> {
            let mut interval = tokio::time::interval(Duration::from_millis(200));
            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
            Ok(Self(interval))
        }

        pub async fn wait(&mut self) {
            self.0.tick().await;
        }
    }

    pub(crate) struct Interrupt {
        ctrl_c: CtrlC,
        ctrl_break: CtrlBreak,
    }

    impl Interrupt {
        pub fn new() -> io::Result<Self> {
            Ok(Self {
                ctrl_c: ctrl_c()?,
                ctrl_break: ctrl_break()?,
            })
        }

        pub async fn wait(&mut self) {
            tokio::select! {
                _ = self.ctrl_c.recv() => {}
                _ = self.ctrl_break.recv() => {}
            }
        }
    }
}
