//! A pseudo-terminal to run smd on, and a wait for smd that has a limit.

use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::{Child, ExitStatus};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A new pseudo-terminal, 80 by 24: its master and its slave. Both are
/// opened close-on-exec, so an smd another test starts meanwhile cannot
/// hold the master open, which would keep the pty up. The slave still
/// reaches smd as its stdin or stdout.
pub fn pty() -> (OwnedFd, OwnedFd) {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    /// ptsname writes the name to a buffer every caller shares.
    static PTSNAME: Mutex<()> = Mutex::new(());
    let open = |path: &std::ffi::OsStr| -> OwnedFd {
        File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(path)
            .unwrap()
            .into()
    };
    let master = open("/dev/ptmx".as_ref());
    let fd = master.as_raw_fd();
    let size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let _shared = PTSNAME.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: fd is a pty master; ptsname's name is copied before the lock
    // is let go.
    let name = unsafe {
        assert_eq!(libc::grantpt(fd), 0, "{}", std::io::Error::last_os_error());
        assert_eq!(libc::unlockpt(fd), 0, "{}", std::io::Error::last_os_error());
        let name = libc::ptsname(fd);
        assert!(!name.is_null(), "{}", std::io::Error::last_os_error());
        std::ffi::CStr::from_ptr(name).to_owned()
    };
    let slave = open(std::ffi::OsStr::from_bytes(name.to_bytes()));
    // On the slave, as macOS takes no size on the master before the slave
    // is open.
    // SAFETY: TIOCSWINSZ only reads size.
    let sized = unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size) };
    assert_eq!(sized, 0, "{}", std::io::Error::last_os_error());
    (master, slave)
}

/// Wait until `child` ends. It is killed and the test fails if that takes
/// longer than `limit`, saying that it was waiting for `what`. On macOS a
/// process with output its terminal has not read does not end, even when it
/// is killed, so this never waits without a limit.
pub fn ended(child: &mut Child, limit: Duration, what: &str) -> ExitStatus {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            panic!("still running after {limit:?}: {what}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
