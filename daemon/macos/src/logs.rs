// Keeps the log files from growing forever. launchd sends stdout and stderr
// to files (see the LaunchAgent) and never trims them.

use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_SIZE: u64 = 5_000_000;

/// Checks both logs now and every ten minutes: past 5 MB the log becomes
/// `<name>.old` (replacing the one before) and starts over.
pub fn keep_trimmed() {
    std::thread::spawn(|| {
        loop {
            for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                if let Some((file, path)) = log_file(fd)
                    && let Err(e) = trim(&file, &path, MAX_SIZE)
                {
                    eprintln!("(couldn't trim the log {}: {e})", path.display());
                }
            }
            std::thread::sleep(Duration::from_secs(600));
        }
    });
}

/// The `.log` file `fd` writes to, if that's what it is (not a terminal, or
/// whatever file someone redirected a manual run to). Only one opened for
/// appending can be started over: otherwise writes go on at the old offset.
fn log_file(fd: libc::c_int) -> Option<(std::fs::File, PathBuf)> {
    let mut buf = [0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETFL takes no pointer, and F_GETPATH a buffer of PATH_MAX.
    let ok = unsafe { libc::fcntl(fd, libc::F_GETFL) & libc::O_APPEND != 0 && libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) == 0 };
    if !ok {
        return None;
    }
    let path = PathBuf::from(std::ffi::CStr::from_bytes_until_nul(&buf).ok()?.to_str().ok()?);
    // SAFETY: stdout and stderr stay open for the life of the process.
    let file = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned().ok()?;
    (path.extension()? == "log").then(|| (file.into(), path))
}

/// Lines written between the copy and the cut are lost, which is fine here.
fn trim(file: &std::fs::File, path: &Path, max: u64) -> std::io::Result<()> {
    if file.metadata()?.len() <= max {
        return Ok(());
    }
    std::fs::copy(path, path.with_extension("log.old"))?;
    file.set_len(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_big_log_is_kept_as_old_and_starts_over() {
        let dir = std::env::temp_dir().join(format!("mwb-logs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.log");
        let mut log = std::fs::File::options().append(true).create(true).open(&path).unwrap();
        log.write_all(b"0123456789").unwrap();
        trim(&log, &path, 10).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"0123456789");
        trim(&log, &path, 9).unwrap();
        log.write_all(b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.join("a.log.old")).unwrap(), b"0123456789");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
