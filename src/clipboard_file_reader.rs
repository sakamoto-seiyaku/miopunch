//! Progressively stages a virtual file so a reader can seek without refetching.
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};

pub(crate) struct ClipboardFileReader {
    size: u64,
    position: u64,
    spool: Option<Spool>,
}

struct Spool {
    file: File,
    received: u64,
    verified: bool,
}

impl ClipboardFileReader {
    pub fn new(size: u64) -> Self {
        Self {
            size,
            position: 0,
            spool: None,
        }
    }

    pub fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let target = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.size.checked_add_signed(offset),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        self.position = target;
        Ok(target)
    }

    pub fn at_eof(&self) -> bool {
        self.position >= self.size
    }

    /// The callback yields bounded records; None means the source's verified FIN.
    /// On the final read, wait for that FIN before releasing any bytes of the read.
    pub fn read(
        &mut self,
        output: &mut [u8],
        backing: impl FnOnce() -> io::Result<File>,
        mut next: impl FnMut() -> io::Result<Option<Vec<u8>>>,
    ) -> io::Result<usize> {
        if output.is_empty() || self.at_eof() {
            return Ok(0);
        }
        let length = (self.size - self.position).min(output.len() as u64) as usize;
        let end = self.position + length as u64;
        if self.spool.is_none() {
            self.spool = Some(Spool {
                file: backing()?,
                received: 0,
                verified: false,
            });
        }
        let spool = self.spool.as_mut().unwrap();
        while spool.received < end || (end == self.size && !spool.verified) {
            match next()? {
                Some(chunk)
                    if !chunk.is_empty() && chunk.len() as u64 <= self.size - spool.received =>
                {
                    spool.file.seek(SeekFrom::Start(spool.received))?;
                    spool.file.write_all(&chunk)?;
                    spool.received += chunk.len() as u64;
                }
                None if spool.received == self.size => spool.verified = true,
                _ => return Err(io::ErrorKind::UnexpectedEof.into()),
            }
        }
        spool.file.seek(SeekFrom::Start(self.position))?;
        spool.file.read_exact(&mut output[..length])?;
        self.position = end;
        Ok(length)
    }

    pub fn verified(&self) -> bool {
        self.spool.as_ref().is_some_and(|spool| spool.verified)
    }
}
