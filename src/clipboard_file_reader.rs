//! Bounded in-memory sliding-window reader for clipboard virtual files,
//! with lazy temporary-file fallback for out-of-window random seeks.
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, SeekFrom},
};

pub use crate::spool_file::SpoolFile;

/// Default in-memory sliding window for sequential clipboard file reads (4 MiB).
/// Combined with the 4 MiB prefetch queue (`16 * 256 KiB`), total memory stays within 4-8 MiB.
pub const MEMORY_WINDOW_BYTES: usize = 4 * 1024 * 1024;

pub struct ClipboardFileReader {
    size: u64,
    position: u64,
    received: u64,
    verified: bool,
    window_limit: usize,
    /// File offset of the first byte currently stored in `window`.
    window_start: u64,
    /// Total bytes currently held across `window` chunks.
    window_bytes: usize,
    /// Contiguous received chunks covering `[window_start .. window_start + window_bytes]`.
    window: VecDeque<Vec<u8>>,
    /// Lazily created temporary spool file; stays `None` unless a real backward seek
    /// lands before `window_start` and triggers `prepare_rewind`.
    spool: Option<SpoolFile>,
    /// Once an append fails, the current upstream stream has consumed a chunk
    /// we cannot serve. Do not reinterpret its remaining bytes as a fresh stream.
    spool_error: Option<io::ErrorKind>,
}

impl ClipboardFileReader {
    pub fn new(size: u64) -> Self {
        Self::with_window(size, MEMORY_WINDOW_BYTES)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_window(size: u64, window_limit: usize) -> Self {
        Self {
            size,
            position: 0,
            received: 0,
            verified: false,
            window_limit: window_limit.max(1),
            window_start: 0,
            window_bytes: 0,
            window: VecDeque::new(),
            spool: None,
            spool_error: None,
        }
    }

    pub fn at_eof(&self) -> bool {
        if self.size == 0 {
            self.verified || self.position > 0
        } else {
            self.position >= self.size
        }
    }

    pub fn verified(&self) -> bool {
        self.verified
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn has_spool(&self) -> bool {
        self.spool.is_some()
    }

    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub fn needs_rewind(&self) -> bool {
        self.spool.is_none() && self.position < self.window_start
    }

    pub fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let target = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.size.checked_add_signed(delta),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        self.position = target;
        Ok(self.position)
    }

    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub fn prepare_rewind(&mut self, backing: impl FnOnce() -> io::Result<SpoolFile>) -> io::Result<()> {
        if self.spool.is_some() {
            return Ok(());
        }
        let mut spool = backing()?;
        spool.rewind()?;
        self.discard();
        self.spool = Some(spool);
        Ok(())
    }

    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub fn discard(&mut self) {
        self.window.clear();
        self.window_bytes = 0;
        self.window_start = 0;
        self.received = 0;
        self.verified = false;
        self.spool_error = None;
        drop(self.spool.take());
    }

    pub fn read(
        &mut self,
        output: &mut [u8],
        _backing: impl FnOnce() -> io::Result<File>,
        mut next: impl FnMut() -> io::Result<Option<Vec<u8>>>,
    ) -> io::Result<usize> {
        if output.is_empty() || self.at_eof() {
            return Ok(0);
        }
        if let Some(kind) = self.spool_error {
            return Err(io::Error::new(kind, "clipboard spool write failed"));
        }
        let mut want = (self.size - self.position).min(output.len() as u64) as usize;
        if self.spool.is_none() {
            want = want.min(self.window_limit);
        }
        let target = self.position + want as u64;

        if self.spool.is_none() && self.position < self.window_start {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before retained memory window",
            ));
        }

        // The final read waits for the provider's verified EOF before releasing
        // the trailing bytes to the caller.
        while self.received < target || (target == self.size && !self.verified) {
            match next()? {
                Some(chunk) => {
                    let len = chunk.len() as u64;
                    if chunk.is_empty() || len > self.size - self.received {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    if let Some(spool) = self.spool.as_mut() {
                        if let Err(error) = spool.append(&chunk) {
                            self.discard();
                            self.spool_error = Some(error.kind());
                            return Err(error);
                        }
                    } else {
                        self.window_bytes += chunk.len();
                        self.window.push_back(chunk);
                        self.evict_consumed_window();
                    }
                    self.received += len;
                }
                None => {
                    if self.received != self.size {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    self.verified = true;
                    break;
                }
            }
        }

        if want > 0 {
            if let Some(spool) = self.spool.as_mut() {
                spool.read_exact_at(self.position, &mut output[..want])?;
            } else {
                self.copy_from_window(self.position, &mut output[..want]);
            }
        }
        self.position = target;
        self.evict_consumed_window();
        Ok(want)
    }

    fn evict_consumed_window(&mut self) {
        while self.spool.is_none() && self.window_bytes > self.window_limit {
            let Some(front) = self.window.front() else {
                break;
            };
            let chunk_end = self.window_start + front.len() as u64;
            if chunk_end <= self.position {
                let removed = self.window.pop_front().expect("front present");
                self.window_start = chunk_end;
                self.window_bytes -= removed.len();
            } else {
                break;
            }
        }
    }

    fn copy_from_window(&self, start: u64, output: &mut [u8]) {
        debug_assert!(start >= self.window_start);
        debug_assert!(start + output.len() as u64 <= self.window_start + self.window_bytes as u64);
        let mut skip = (start - self.window_start) as usize;
        let mut written = 0usize;
        for chunk in &self.window {
            if skip >= chunk.len() {
                skip -= chunk.len();
                continue;
            }
            let available = &chunk[skip..];
            skip = 0;
            let take = available.len().min(output.len() - written);
            output[written..written + take].copy_from_slice(&available[..take]);
            written += take;
            if written == output.len() {
                break;
            }
        }
        debug_assert_eq!(written, output.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|idx| ((idx * 31 + 17) % 251) as u8).collect()
    }

    #[test]
    fn spool_overflow_discards_backing_and_stops_consuming_the_failed_stream() {
        use crate::spool_file::SpoolBudget;

        static BUDGET: SpoolBudget = SpoolBudget::new(4, 8);
        let dir = tempfile::tempdir().unwrap();
        let spool = SpoolFile::create_for_test(dir.path(), &BUDGET).unwrap();
        let path = spool.path().unwrap().to_owned();
        let mut reader = ClipboardFileReader::new(6);
        reader.prepare_rewind(|| Ok(spool)).unwrap();
        let mut output = [0; 3];
        assert_eq!(
            reader
                .read(&mut output, || unreachable!(), || Ok(Some(b"abc".to_vec())))
                .unwrap(),
            3
        );
        assert_eq!(&output, b"abc");
        assert_eq!(
            reader
                .read(&mut output, || unreachable!(), || Ok(Some(b"def".to_vec())))
                .unwrap_err()
                .kind(),
            io::ErrorKind::FileTooLarge
        );
        assert!(!reader.has_spool());
        assert!(!path.exists());
        assert_eq!(
            reader
                .read(&mut output, || unreachable!(), || panic!("failed stream was consumed"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::FileTooLarge
        );
    }

    #[test]
    fn sequential_large_read_uses_bounded_memory_window_with_zero_spool_file() {
        let data = pattern(12 * 1024 * 1024);
        let window_limit = 4 * 1024 * 1024;
        let mut reader = ClipboardFileReader::with_window(data.len() as u64, window_limit);
        let chunk_size = 256 * 1024;
        let mut sent = 0usize;
        let mut out = Vec::with_capacity(data.len());
        let mut buf = vec![0u8; 256 * 1024];
        let spool_opens = Arc::new(AtomicUsize::new(0));

        while !reader.at_eof() {
            let opens = spool_opens.clone();
            let got = reader
                .read(
                    &mut buf,
                    || {
                        opens.fetch_add(1, Ordering::SeqCst);
                        panic!("sequential read must never create a temporary spool file");
                    },
                    || {
                        if sent < data.len() {
                            let end = (sent + chunk_size).min(data.len());
                            let slice = data[sent..end].to_vec();
                            sent = end;
                            Ok(Some(slice))
                        } else {
                            Ok(None)
                        }
                    },
                )
                .expect("sequential read chunk");
            assert!(got > 0);
            assert!(!reader.has_spool());
            assert!(
                reader.window_bytes <= window_limit + chunk_size,
                "window bytes {} exceeded bound {}",
                reader.window_bytes,
                window_limit + chunk_size
            );
            out.extend_from_slice(&buf[..got]);
        }

        assert_eq!(out, data);
        assert!(reader.verified());
        assert!(!reader.has_spool());
        assert_eq!(spool_opens.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn backward_seek_past_memory_window_lazily_creates_spool_and_cleans_on_drop() {
        let data = pattern(1024 * 1024);
        let window_limit = 128 * 1024;
        let chunk_size = 64 * 1024;
        let mut reader = ClipboardFileReader::with_window(data.len() as u64, window_limit);
        let mut sent = 0usize;
        let mut buf = vec![0u8; 64 * 1024];

        // Read 512 KiB sequentially — well past the 128 KiB window — with zero spooling.
        for _ in 0..8 {
            let got = reader
                .read(
                    &mut buf,
                    || panic!("sequential phase must not spool"),
                    || {
                        let end = (sent + chunk_size).min(data.len());
                        let slice = data[sent..end].to_vec();
                        sent = end;
                        Ok(Some(slice))
                    },
                )
                .expect("sequential prefix read");
            assert_eq!(got, 64 * 1024);
            assert!(!reader.has_spool());
        }

        // Seeking backward within the retained 128 KiB window still avoids spooling.
        let recent_offset = 512 * 1024 - 32 * 1024;
        assert_eq!(
            reader.seek(SeekFrom::Start(recent_offset)).unwrap(),
            recent_offset
        );
        assert!(!reader.needs_rewind());
        let mut recent = vec![0u8; 1024];
        let got = reader
            .read(
                &mut recent,
                || panic!("in-window backward seek must not spool"),
                || panic!("in-window read must not pull from upstream"),
            )
            .expect("in-window backward read");
        assert_eq!(got, 1024);
        assert_eq!(
            recent,
            data[recent_offset as usize..recent_offset as usize + 1024]
        );
        assert!(!reader.has_spool());

        // Seeking backward BEFORE the retained window triggers lazy spool via rewind.
        assert_eq!(reader.seek(SeekFrom::Start(0)).unwrap(), 0);
        assert!(reader.needs_rewind());
        let spool_dir = tempfile::tempdir().expect("tempdir");
        let spool_path = spool_dir.path().join("lazy-spool.tmp");
        let mut rewinds = 0usize;
        let mut full = vec![0u8; data.len()];
        reader
            .prepare_rewind(|| {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&spool_path)?;
                Ok(SpoolFile::new(file, Some(spool_path.clone())))
            })
            .expect("prepare lazy spool for rewind");
        rewinds += 1;
        sent = 0;
        let got = reader
            .read(
                &mut full,
                || panic!("spool already created by prepare_rewind"),
                || {
                    if sent < data.len() {
                        let end = (sent + chunk_size).min(data.len());
                        let slice = data[sent..end].to_vec();
                        sent = end;
                        Ok(Some(slice))
                    } else {
                        Ok(None)
                    }
                },
            )
            .expect("rewound read into lazy spool");
        assert_eq!(got, data.len());
        assert_eq!(full, data);
        assert_eq!(rewinds, 1);
        assert!(reader.has_spool());
        assert_eq!(reader.window_bytes, 0);
        assert!(reader.verified());
        assert!(spool_path.exists());

        // Dropping the reader closes and removes the temporary spool file automatically.
        drop(reader);
        assert!(!spool_path.exists());
    }

    #[test]
    fn in_window_backward_seek_then_large_sequential_read_keeps_memory_bounded_without_spool() {
        let data = pattern(12 * 1024 * 1024);
        let chunk_size = 256 * 1024;
        let mut reader = ClipboardFileReader::new(data.len() as u64);
        let mut sent = 0usize;
        let mut buf = vec![0u8; 256 * 1024];

        // Probing file length via Seek(End(0)) -> Seek(Start(0)) must not disable eviction.
        assert_eq!(reader.seek(SeekFrom::End(0)).unwrap(), data.len() as u64);
        assert_eq!(reader.seek(SeekFrom::Start(0)).unwrap(), 0);

        // Read 6 MiB sequentially (past the 4 MiB memory window) with zero spooling.
        let mut prefix = Vec::with_capacity(6 * 1024 * 1024);
        while prefix.len() < 6 * 1024 * 1024 {
            let got = reader
                .read(
                    &mut buf,
                    || panic!("sequential phase must not spool"),
                    || {
                        let end = (sent + chunk_size).min(data.len());
                        let slice = data[sent..end].to_vec();
                        sent = end;
                        Ok(Some(slice))
                    },
                )
                .expect("prefix read");
            assert!(!reader.has_spool());
            assert!(reader.window_bytes <= MEMORY_WINDOW_BYTES);
            prefix.extend_from_slice(&buf[..got]);
        }
        assert_eq!(prefix, data[..6 * 1024 * 1024]);
        assert!(reader.window_start >= 2 * 1024 * 1024);

        // Seek backward inside the retained window, then continue reading sequentially to 12 MiB.
        let rewind_offset = 6 * 1024 * 1024 - 512 * 1024;
        assert_eq!(
            reader.seek(SeekFrom::Start(rewind_offset as u64)).unwrap(),
            rewind_offset as u64
        );
        assert!(!reader.needs_rewind());

        let mut tail = Vec::with_capacity(data.len() - rewind_offset);
        while !reader.at_eof() {
            let got = reader
                .read(
                    &mut buf,
                    || panic!("in-window seek + sequential continuation must never spool"),
                    || {
                        if sent < data.len() {
                            let end = (sent + chunk_size).min(data.len());
                            let slice = data[sent..end].to_vec();
                            sent = end;
                            Ok(Some(slice))
                        } else {
                            Ok(None)
                        }
                    },
                )
                .expect("post-seek sequential read");
            assert!(got > 0);
            assert!(!reader.has_spool());
            assert!(
                reader.window_bytes <= MEMORY_WINDOW_BYTES,
                "window_bytes {} exceeded MEMORY_WINDOW_BYTES {}",
                reader.window_bytes,
                MEMORY_WINDOW_BYTES
            );
            tail.extend_from_slice(&buf[..got]);
        }

        assert_eq!(tail, data[rewind_offset..]);
        assert!(reader.verified());
        assert!(!reader.has_spool());
    }

    #[test]
    fn discard_clears_memory_window_and_deletes_spool_immediately() {
        let data = pattern(128 * 1024);
        let mut reader = ClipboardFileReader::with_window(data.len() as u64, 64 * 1024);
        let mut buf = vec![0u8; 32 * 1024];
        let mut sent = 0usize;
        let got = reader
            .read(
                &mut buf,
                || panic!("must not spool before rewind"),
                || {
                    let end = (sent + 32 * 1024).min(data.len());
                    let slice = data[sent..end].to_vec();
                    sent = end;
                    Ok(Some(slice))
                },
            )
            .expect("initial read");
        assert_eq!(got, 32 * 1024);
        assert!(reader.window_bytes > 0);

        let spool_dir = tempfile::tempdir().expect("tempdir");
        let spool_path = spool_dir.path().join("discard-spool.tmp");
        reader
            .prepare_rewind(|| {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&spool_path)?;
                Ok(SpoolFile::new(file, Some(spool_path.clone())))
            })
            .expect("prepare spool");
        assert!(reader.has_spool());
        assert!(spool_path.exists());

        // Calling discard() removes the spool file immediately without waiting for Drop.
        reader.discard();
        assert!(!reader.has_spool());
        assert_eq!(reader.window_bytes, 0);
        assert!(reader.window.is_empty());
        assert!(!reader.verified());
        assert!(!spool_path.exists());

        // Also verifies clearing an active memory window when no spool exists.
        let mut mem_reader = ClipboardFileReader::with_window(data.len() as u64, 64 * 1024);
        let mut sent = 0usize;
        let _ = mem_reader
            .read(
                &mut buf,
                || panic!("must not spool"),
                || {
                    let end = (sent + 32 * 1024).min(data.len());
                    let slice = data[sent..end].to_vec();
                    sent = end;
                    Ok(Some(slice))
                },
            )
            .expect("memory read");
        assert!(mem_reader.window_bytes > 0);
        mem_reader.discard();
        assert_eq!(mem_reader.window_bytes, 0);
        assert!(mem_reader.window.is_empty());
        assert!(!mem_reader.verified());
    }
}

#[cfg(test)]
mod relay_tests {
    //! Clipboard file descriptors and the seekable reader used by the Windows adapter.

    use super::ClipboardFileReader;
    use crate::clipboard::{ClipboardError, FileSelectionEntry, FileSelectionManifest};
    use std::{
        cell::Cell,
        io::{self, SeekFrom},
    };

    #[test]
    fn metadata_and_seek_do_not_open_or_read_the_body() {
        let layout = FileSelectionManifest {
            entries: vec![
                FileSelectionEntry {
                    path: "项目".into(),
                    directory: true,
                    size: 0,
                },
                FileSelectionEntry {
                    path: "项目\\样式.txt".into(),
                    directory: false,
                    size: 5,
                },
            ],
        };
        let descriptors = FileSelectionManifest::from_wire(&layout.to_wire().unwrap()).unwrap();
        let size = descriptors.entries[1].size;
        let mut file = ClipboardFileReader::new(size);
        assert_eq!(file.seek(SeekFrom::End(0)).unwrap(), size);
        assert_eq!(file.seek(SeekFrom::Current(-3)).unwrap(), 2);
        assert!(file.seek(SeekFrom::Start(0)).is_ok());
        let calls = Cell::new(0);
        let mut records = [Some(b"ab".to_vec()), Some(b"cde".to_vec()), None].into_iter();
        let mut pull = || {
            calls.set(calls.get() + 1);
            Ok(records.next().expect("transfer ran past verified FIN"))
        };
        assert_eq!(
            file.read(&mut [], || panic!("empty read opened body"), &mut pull)
                .unwrap(),
            0
        );
        assert_eq!(calls.get(), 0);

        let mut head = [0; 2];
        assert_eq!(
            file.read(&mut head, tempfile::tempfile, &mut pull).unwrap(),
            2
        );
        assert_eq!(&head, b"ab");
        assert_eq!(calls.get(), 1);
        assert!(!file.verified());

        assert_eq!(file.seek(SeekFrom::End(-2)).unwrap(), 3);
        let mut tail = [0; 2];
        assert_eq!(
            file.read(&mut tail, || panic!("spool fetched twice"), &mut pull)
                .unwrap(),
            2
        );
        assert_eq!(&tail, b"de");
        assert_eq!(calls.get(), 3);
        assert!(file.verified());

        file.seek(SeekFrom::Start(0)).unwrap();
        let mut reread = [0; 5];
        assert_eq!(
            file.read(&mut reread, || panic!("rewind reopened body"), &mut pull)
                .unwrap(),
            5
        );
        assert_eq!(&reread, b"abcde");
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn eof_does_not_open_or_fetch_a_body() {
        for (size, position) in [(0, 1), (5, 5), (5, u64::MAX)] {
            let mut reader = ClipboardFileReader::new(size);
            reader.seek(SeekFrom::Start(position)).unwrap();
            assert!(reader.at_eof());
            let mut output = [0; 1];
            assert_eq!(
                reader
                    .read(
                        &mut output,
                        || panic!("EOF opened the spool"),
                        || panic!("EOF fetched the body"),
                    )
                    .unwrap(),
                0
            );
        }

        let mut reader = ClipboardFileReader::new(1);
        let mut output = [0; 1];
        let mut records = [Some(vec![42]), None].into_iter();
        assert_eq!(
            reader
                .read(&mut output, tempfile::tempfile, || Ok(records
                    .next()
                    .unwrap()))
                .unwrap(),
            1
        );
        assert!(reader.verified());
        assert_eq!(
            reader
                .read(
                    &mut output,
                    || panic!("read after completion opened the spool"),
                    || panic!("read after completion fetched the body"),
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn mid_read_failure_does_not_release_the_final_bytes_or_advance() {
        for error in [io::ErrorKind::InvalidData, io::ErrorKind::PermissionDenied] {
            let mut reader = ClipboardFileReader::new(4);
            let mut head = [0; 2];
            assert_eq!(
                reader
                    .read(&mut head, tempfile::tempfile, || Ok(Some(b"ab".to_vec())))
                    .unwrap(),
                2
            );
            let mut tail = [0; 2];
            let mut records = [Ok(Some(b"cd".to_vec())), Err(error.into())].into_iter();
            let aborted = reader.read(&mut tail, || unreachable!(), || records.next().unwrap());
            assert_eq!(aborted.unwrap_err().kind(), error);
            assert_eq!(tail, [0; 2]);
            assert_eq!(reader.seek(SeekFrom::Current(0)).unwrap(), 2);
            assert!(!reader.verified());
        }
    }

    #[test]
    fn the_final_read_fails_without_verified_eof_even_at_exact_size() {
        for body in [b"abc".to_vec(), b"ab".to_vec()] {
            let mut file = ClipboardFileReader::new(3);
            let mut output = [0; 3];
            let mut once = Some(body);
            let error = file
                .read(&mut output, tempfile::tempfile, || {
                    once.take().map_or_else(
                        || Err(io::ErrorKind::ConnectionReset.into()),
                        |chunk| Ok(Some(chunk)),
                    )
                })
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
            assert_eq!(
                output, [0; 3],
                "final Read copied bytes before verified EOF"
            );
            assert!(!file.verified());
        }
    }

    #[test]
    fn explorer_paths_reject_device_aliases_and_unicode_name_collisions() {
        let file = |path: &str| FileSelectionEntry {
            path: path.into(),
            directory: false,
            size: 1,
        };
        FileSelectionManifest {
            entries: vec![file("ß.txt"), file("ss.txt")],
        }
        .validate()
        .unwrap();
        for entries in [
            vec![file("CON .txt")],
            vec![file("COM¹.bin")],
            vec![file("dir.")],
            vec![file("dir ")],
            vec![file("É.txt"), file("é.txt")],
            vec![file("Σ.txt"), file("ς.txt")],
        ] {
            assert_eq!(
                FileSelectionManifest { entries }.validate(),
                Err(ClipboardError::Protocol)
            );
        }
    }

    #[test]
    fn zero_byte_file_verifies_eof_before_reporting_eof() {
        let mut reader = ClipboardFileReader::new(0);
        assert!(!reader.at_eof());
        assert!(!reader.verified());

        let fetches = std::cell::Cell::new(0usize);
        let mut output = [0u8; 8];
        let read = reader
            .read(
                &mut output,
                || panic!("0-byte read should not open spool"),
                || {
                    fetches.set(fetches.get() + 1);
                    Ok(None)
                },
            )
            .unwrap();
        assert_eq!(read, 0);
        assert_eq!(fetches.get(), 1);
        assert!(reader.verified());
        assert!(reader.at_eof());

        // Subsequent reads (even after seeking back to 0) must not refetch once verified.
        assert_eq!(reader.seek(SeekFrom::Start(0)).unwrap(), 0);
        assert!(reader.at_eof());
        assert_eq!(
            reader
                .read(
                    &mut output,
                    || panic!("verified 0-byte read opened spool"),
                    || panic!("verified 0-byte read refetched"),
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn zero_byte_file_propagates_denial_and_rejects_unexpected_bytes() {
        let mut denied = ClipboardFileReader::new(0);
        let mut output = [0u8; 4];
        let err = denied
            .read(
                &mut output,
                || panic!("denied 0-byte read opened spool"),
                || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!denied.verified());
        assert!(!denied.at_eof());

        let mut oversized = ClipboardFileReader::new(0);
        let err = oversized
            .read(
                &mut output,
                || panic!("oversized 0-byte read opened spool"),
                || Ok(Some(vec![1])),
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!oversized.verified());
        assert!(!oversized.at_eof());
    }
}
