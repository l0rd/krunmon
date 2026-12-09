//! The control FIFO that Podman writes terminal sizes to, as it does with
//! conmon: `ctl` in the bundle directory, with a line `TYPE HEIGHT WIDTH` per
//! request, where type 1 is a resize. Other types are ignored.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::io::{ReadResult, read};
use crate::util;

/// Longest line that makes sense.
const MAX_LINE: usize = 256;

pub struct CtlFifo {
    reader: File,
    /// Keeps the FIFO open, so that it does not end when writers close it.
    _writer: File,
    input: Vec<u8>,
}

impl CtlFifo {
    /// Creates the FIFO, replacing one that a previous run left.
    pub fn create(path: &Path) -> io::Result<Self> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let c_path = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
        // SAFETY: c_path is a valid string.
        util::check(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) })?;
        let open = |write: bool| {
            OpenOptions::new()
                .read(!write)
                .write(write)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(path)
        };
        let reader = open(false)?;
        Ok(CtlFifo {
            _writer: open(true)?,
            reader,
            input: Vec::new(),
        })
    }

    pub fn fd(&self) -> RawFd {
        self.reader.as_raw_fd()
    }

    /// Reads what is there, and returns the last terminal size requested, as
    /// height and width.
    pub fn read_size(&mut self) -> Option<(u16, u16)> {
        let mut buf = [0; 1024];
        while let ReadResult::Data(n) = read(&self.reader, &mut buf) {
            self.input.extend_from_slice(&buf[..n]);
        }
        let mut size = None;
        while let Some(end) = self.input.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.input.drain(..=end).collect();
            if let Some(s) = parse_resize(&line) {
                size = Some(s);
            }
        }
        if self.input.len() > MAX_LINE {
            self.input.clear();
        }
        size
    }
}

fn parse_resize(line: &[u8]) -> Option<(u16, u16)> {
    let line = std::str::from_utf8(line).ok()?;
    let mut fields = line.split_whitespace();
    if fields.next()? != "1" {
        return None;
    }
    let height = fields.next()?.parse().ok()?;
    let width = fields.next()?.parse().ok()?;
    Some((height, width))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parse() {
        assert_eq!(parse_resize(b"1 24 80\n"), Some((24, 80)));
        assert_eq!(parse_resize(b"2 0 0\n"), None);
        assert_eq!(parse_resize(b"1 x 80\n"), None);
        assert_eq!(parse_resize(b"1 24\n"), None);
    }

    #[test]
    fn reads_the_last_size() {
        let dir = std::env::temp_dir().join(format!("krunmon-fifo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ctl");
        let mut fifo = CtlFifo::create(&path).unwrap();
        assert_eq!(fifo.read_size(), None);
        let mut w = OpenOptions::new().write(true).open(&path).unwrap();
        w.write_all(b"1 24 80\n2 0 0\n1 30 1").unwrap();
        assert_eq!(fifo.read_size(), Some((24, 80)));
        w.write_all(b"20\n").unwrap();
        assert_eq!(fifo.read_size(), Some((30, 120)));
        drop(w);
        // A writer that goes away is not the end.
        assert_eq!(fifo.read_size(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
