//! Linux process lifetime, disk space and desktop integration.
pub mod audio;
pub mod capture;
mod portal;
mod shortcuts;
pub mod ui;

use anyhow::{Context, Result, bail};
use std::{
    env, fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    pin::pin,
    process::{Child, Command, Stdio},
    sync::Arc,
    task::{Poll, Wake, Waker},
    thread,
    time::{Duration, Instant},
};

/// Matches the desktop entry installed by build.sh. Portals store permissions under it.
pub const APP_ID: &str = "io.github.loganfarrow.RustClipper";

pub fn init() {
    if wayland() {
        // Older portals have no registry and identify the app on their own, so failure is fine.
        let app = async { ashpd::register_host_app(APP_ID.try_into()?).await };
        let _ = wait(Duration::from_secs(3), app);
    }
}
pub fn wayland() -> bool {
    env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        && env::var("XDG_SESSION_TYPE").as_deref() != Ok("x11")
}
fn home() -> PathBuf {
    env::home_dir().unwrap_or_default()
}
fn xdg(var: &str, default: &str) -> PathBuf {
    env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(default))
}
pub fn state_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("RustClipper")
}
pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("RustClipper")
}
/// Socket and lock folder. The session manager keeps it private and clears it on logout.
fn runtime_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(state_dir)
}
pub fn default_root() -> PathBuf {
    let dirs = fs::read_to_string(xdg("XDG_CONFIG_HOME", ".config").join("user-dirs.dirs"));
    videos(&dirs.unwrap_or_default(), &home()).join("RustClipper")
}
/// Desktops translate folder names, so ask for the real Videos folder.
fn videos(user_dirs: &str, home: &Path) -> PathBuf {
    user_dirs
        .lines()
        .find_map(|l| l.trim().strip_prefix("XDG_VIDEOS_DIR="))
        .map(|v| v.trim_matches('"'))
        .map(|v| match v.strip_prefix("$HOME/") {
            Some(rest) => home.join(rest),
            None => PathBuf::from(v),
        })
        // xdg-user-dirs points unset folders at the home folder itself.
        .filter(|p| p.is_absolute() && p.as_path() != home)
        .unwrap_or_else(|| home.join("Videos"))
}
pub fn default_ffmpeg() -> PathBuf {
    find("ffmpeg").unwrap_or_else(|| "/usr/bin/ffmpeg".into())
}
fn find(tool: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|d| d.join(tool))
        .find(|p| p.is_absolute() && p.is_file())
}
/// New folders are readable only by this user. Existing permissions are left alone.
pub fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}
pub fn stamp() -> String {
    unsafe {
        let mut now: libc::timespec = std::mem::zeroed();
        let mut t: libc::tm = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_REALTIME, &mut now);
        libc::localtime_r(&now.tv_sec, &mut t);
        format!(
            "{:04}-{:02}-{:02} {:02}-{:02}-{:02}-{:03}",
            t.tm_year + 1900,
            t.tm_mon + 1,
            t.tm_mday,
            t.tm_hour,
            t.tm_min,
            t.tm_sec,
            now.tv_nsec / 1_000_000
        )
    }
}
pub fn error(msg: &str) {
    eprintln!("RustClipper: {msg}");
    ui::Notifier::default().show(false, msg);
}
pub fn open(path: &Path) {
    let child = Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(mut c) => {
            thread::spawn(move || c.wait());
        }
        Err(e) => crate::log(format!("Opening {}: {e}", path.display())),
    }
}
pub fn free(path: &Path) -> u64 {
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return 0;
    };
    unsafe {
        let mut info: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut info) != 0 {
            return 0;
        }
        info.f_bavail as u64 * info.f_frsize as u64
    }
}
/// Holds the single-instance lock. The kernel releases it even after a crash.
pub struct Handle(#[allow(dead_code)] Option<fs::File>);
pub fn instance() -> Result<Option<Handle>> {
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(runtime_dir().join("RustClipper.lock"))
        .context("Opening the instance lock")?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Handle(Some(file)))),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}
/// Media processes get SIGKILL if the thread that started them ends, even after a crash.
pub fn command(exe: &Path) -> Command {
    let parent = std::process::id();
    let mut c = Command::new(exe);
    unsafe {
        c.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            // The recorder may have died before prctl took effect.
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    c
}
/// `command` already ties the process to this one.
pub fn bind(_p: &mut Child) -> Result<Handle> {
    Ok(Handle(None))
}
/// Monotonic clock in 100 ns units.
pub fn ticks() -> u64 {
    unsafe {
        let mut t: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t);
        t.tv_sec as u64 * 10_000_000 + t.tv_nsec as u64 / 100
    }
}
/// Run one D-Bus or audio server request on this thread, giving up after `limit`.
fn wait<T>(limit: Duration, job: impl Future<Output = T>) -> Result<T> {
    struct Unpark(thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark()
        }
    }
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut job = pin!(job);
    let end = Instant::now() + limit;
    loop {
        if let Poll::Ready(v) = job.as_mut().poll(&mut cx) {
            return Ok(v);
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("No reply after {} seconds", limit.as_secs())
        }
        thread::park_timeout(left);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn videos_folder_follows_the_desktop() {
        let home = Path::new("/home/me");
        let dirs = "# comment\nXDG_MUSIC_DIR=\"$HOME/Musik\"\nXDG_VIDEOS_DIR=\"$HOME/Vidéos\"\n";
        assert_eq!(videos(dirs, home), home.join("Vidéos"));
        assert_eq!(
            videos("XDG_VIDEOS_DIR=\"/mnt/v\"", home),
            Path::new("/mnt/v")
        );
        assert_eq!(
            videos("XDG_VIDEOS_DIR=\"$HOME/\"", home),
            home.join("Videos")
        );
        assert_eq!(videos("", home), home.join("Videos"));
    }
    #[test]
    fn media_processes_die_with_their_thread() {
        let mut child = thread::spawn(|| {
            command(Path::new("/bin/sleep"))
                .arg("30")
                .spawn()
                .expect("sleep")
        })
        .join()
        .unwrap();
        let start = Instant::now();
        child.wait().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
    }
    #[test]
    fn waiting_gives_up() {
        assert_eq!(wait(Duration::from_secs(1), async { 7 }).unwrap(), 7);
        assert!(wait(Duration::from_millis(20), std::future::pending::<()>()).is_err());
    }
}
