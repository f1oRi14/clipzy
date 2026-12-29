//! Diagnostic log with a size limit.
//!
//! clipzy can run for days. When `clipzy.log` reaches the limit it becomes
//! `clipzy.old.log`, replacing the previous one, and a new file is started.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

/// Limit per file, about an hour and a half of capture. Two files are kept.
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

/// Folder with the log and the hardware report.
pub fn folder() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("clipzy")
        .join("logs")
}

/// Starts logging, panics included. clipzy also works without a log.
pub fn start() {
    let file = match LimitedLogFile::open(&folder().join("clipzy.log"), MAX_LOG_BYTES) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("Could not open the clipzy log: {error}");
            return;
        }
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter("clipzy=debug,clipzy_core=debug")
        .with_ansi(false)
        .with_thread_names(true)
        .with_writer(std::sync::Mutex::new(file))
        .try_init();

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        tracing::error!(%panic, "clipzy panicked");
        default_hook(panic);
    }));
}

struct LimitedLogFile {
    path: PathBuf,
    file: File,
    written: u64,
    max_bytes: u64,
}

impl LimitedLogFile {
    fn open(path: &Path, max_bytes: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = open_for_append(path)?;
        let written = file.metadata()?.len();
        Ok(Self {
            path: path.to_owned(),
            file,
            written,
            max_bytes,
        })
    }

    fn start_new_file(&mut self) -> io::Result<()> {
        fs::rename(&self.path, self.path.with_extension("old.log"))?;
        self.file = open_for_append(&self.path)?;
        Ok(())
    }
}

fn open_for_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

impl Write for LimitedLogFile {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        if self.written >= self.max_bytes {
            // Another program may be holding the file. Keep logging to it and
            // try again after the same amount of new lines.
            let _ = self.start_new_file();
            self.written = 0;
        }
        let count = self.file.write(line)?;
        self.written += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_keeps_two_bounded_files_with_the_newest_lines() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("logs").join("clipzy.log");
        let mut log = LimitedLogFile::open(&path, 1_000).unwrap();
        for index in 0..1_000 {
            writeln!(log, "line {index:04}").unwrap();
        }
        drop(log);

        let current = fs::read_to_string(&path).unwrap();
        let previous = fs::read_to_string(path.with_extension("old.log")).unwrap();
        assert!(current.len() <= 1_010 && previous.len() <= 1_010);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
        // Together they hold the newest lines without losing any in between.
        let lines: Vec<_> = previous.lines().chain(current.lines()).collect();
        assert!(lines.len() >= 100);
        let first = 1_000 - lines.len();
        for (offset, line) in lines.iter().enumerate() {
            assert_eq!(*line, format!("line {:04}", first + offset));
        }
    }

    #[test]
    fn an_already_oversized_log_is_replaced_on_the_next_line() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clipzy.log");
        fs::write(&path, [b'x'; 5_000]).unwrap();
        let mut log = LimitedLogFile::open(&path, 1_000).unwrap();
        log.write_all(b"new\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new\n");
        let previous = fs::metadata(path.with_extension("old.log")).unwrap();
        assert_eq!(previous.len(), 5_000);
    }
}
