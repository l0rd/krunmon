//! The k8s-file log format of conmon.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::protocol::Output;

pub struct K8sLog {
    path: PathBuf,
    file: File,
    size: u64,
    max_size: Option<u64>,
    /// How many files to keep besides the current one.
    max_files: u32,
    tag: Option<String>,
}

impl K8sLog {
    pub fn open(
        path: &Path,
        max_size: Option<u64>,
        max_files: u32,
        tag: Option<String>,
    ) -> io::Result<Self> {
        let file = open_append(path)?;
        let size = file.metadata()?.len();
        Ok(K8sLog {
            path: path.into(),
            file,
            size,
            max_size,
            max_files,
            tag,
        })
    }

    /// Logs what was read at once from an output of the container.
    pub fn write(&mut self, output: Output, data: &[u8]) -> io::Result<()> {
        let prefix = format!(
            "{} {} ",
            timestamp(SystemTime::now()),
            match output {
                Output::Stdout => "stdout",
                Output::Stderr => "stderr",
            }
        );
        let tag = self
            .tag
            .as_ref()
            .map(|tag| format!("{tag} "))
            .unwrap_or_default();
        let mut buf = Vec::with_capacity(data.len() + prefix.len() + 16);
        for line in data.split_inclusive(|&b| b == b'\n') {
            let full = line.ends_with(b"\n");
            buf.clear();
            buf.extend_from_slice(prefix.as_bytes());
            buf.extend_from_slice(if full { b"F " } else { b"P " });
            buf.extend_from_slice(tag.as_bytes());
            buf.extend_from_slice(line);
            if !full {
                buf.push(b'\n');
            }
            if let Some(max) = self.max_size
                && self.size > 0
                && self.size + buf.len() as u64 > max
            {
                self.rotate()?;
            }
            self.file.write_all(&buf)?;
            self.size += buf.len() as u64;
        }
        Ok(())
    }

    /// Starts over with an empty file.
    fn rotate(&mut self) -> io::Result<()> {
        let name = |n: u32| {
            let mut name = self.path.clone().into_os_string();
            name.push(format!(".{n}"));
            PathBuf::from(name)
        };
        if self.max_files > 0 {
            for n in (1..self.max_files).rev() {
                let _ = fs::rename(name(n), name(n + 1));
            }
            fs::rename(&self.path, name(1))?;
        } else {
            fs::remove_file(&self.path)?;
        }
        self.file = open_append(&self.path)?;
        self.size = 0;
        Ok(())
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// Formats a time as Go's `2006-01-02T15:04:05.000000000Z07:00`, in UTC.
fn timestamp(time: SystemTime) -> String {
    let t = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let (days, secs) = (t.as_secs() / 86400, t.as_secs() % 86400);
    // Days to a date of the proleptic Gregorian calendar, with years that
    // start in March: http://howardhinnant.github.io/date_algorithms.html
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:09}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60,
        t.subsec_nanos()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        for (secs, want) in [
            (0, "1970-01-01T00:00:00.000000007Z"),
            (951_782_400, "2000-02-29T00:00:00.000000007Z"),
            (1_796_072_883, "2026-11-30T21:08:03.000000007Z"),
            (4_107_542_399, "2100-02-28T23:59:59.000000007Z"),
        ] {
            assert_eq!(timestamp(UNIX_EPOCH + Duration::new(secs, 7)), want);
        }
    }

    fn lines(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| l.split_once(' ').unwrap().1.to_string())
            .collect()
    }

    #[test]
    fn lines_and_rotation() {
        let dir = std::env::temp_dir().join(format!("krunmon-log-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ctr.log");
        let mut log = K8sLog::open(&path, Some(110), 2, None).unwrap();
        log.write(Output::Stdout, b"one\ntwo").unwrap();
        assert_eq!(lines(&path), ["stdout F one", "stdout P two"]);
        log.write(Output::Stderr, b"three\n").unwrap();
        assert_eq!(lines(&path), ["stderr F three"]);
        assert_eq!(lines(&dir.join("ctr.log.1")).len(), 2);
        drop(log);

        let mut log = K8sLog::open(&path, None, 0, Some("tag".into())).unwrap();
        log.write(Output::Stdout, b"x\n").unwrap();
        assert_eq!(lines(&path), ["stderr F three", "stdout F tag x"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
