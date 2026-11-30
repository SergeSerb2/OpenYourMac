//! App supervision, signal-safe shutdown requests, and reloadable logging.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tracing::{info, warn};
use tracing_subscriber::{EnvFilter, Registry, reload};

use crate::events::{Event, EventSender};

static EXIT: AtomicU8 = AtomicU8::new(0);
static HANDOVER: AtomicBool = AtomicBool::new(false);
static DETAILED: AtomicBool = AtomicBool::new(false);
static FILTER: OnceLock<reload::Handle<EnvFilter, Registry>> = OnceLock::new();
static PAUSED_UNTIL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CLOCK: OnceLock<Instant> = OnceLock::new();
/// Write end of the async-signal-safe self-pipe used to wake the supervision
/// thread without polling. `-1` before installation.
static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn signal_handler(signal: libc::c_int) {
    if signal == libc::SIGUSR1 {
        HANDOVER.store(true, Ordering::Release);
    }
    EXIT.store(1, Ordering::Release);
    let fd = SIGNAL_WAKE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `write` on a non-blocking pipe fd is POSIX async-signal-safe.
        unsafe {
            let _ = libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

pub fn handing_over() -> bool {
    HANDOVER.load(Ordering::Acquire)
}

pub fn exiting() -> bool {
    EXIT.load(Ordering::Acquire) != 0
}

fn set_fd_nonblock_cloexec(fd: libc::c_int) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
    }
}

/// Blocks until either a shutdown signal writes to `pipe_read` or `parent`
/// exits, using `kqueue` (`EVFILT_READ` + `EVFILT_PROC`/`NOTE_EXIT`) for zero
/// idle wakeups. Returns `false` if `kqueue` could not be set up.
#[allow(clippy::cast_sign_loss)]
fn wait_for_shutdown_kqueue(pipe_read: libc::c_int, parent: libc::pid_t) -> bool {
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return false;
    }
    set_fd_nonblock_cloexec(kq);

    let mut changes: [libc::kevent; 2] = unsafe { std::mem::zeroed() };
    let mut nchanges = 0;

    changes[nchanges] = libc::kevent {
        ident: pipe_read as usize,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    nchanges += 1;

    if parent >= 2 {
        changes[nchanges] = libc::kevent {
            ident: parent as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        nchanges += 1;
    }

    let reg = unsafe {
        libc::kevent(
            kq,
            changes.as_ptr(),
            nchanges.try_into().unwrap_or(0),
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if reg < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(kq) };
        if err.raw_os_error() == Some(libc::ESRCH) && parent >= 2 {
            // Parent already exited before EVFILT_PROC could attach.
            let current = unsafe { libc::getppid() };
            if current != parent {
                warn!(
                    "openyourmac-engine: parent process {parent} exited (now reparented to {current}); shutting down."
                );
                EXIT.store(1, Ordering::Release);
                return true;
            }
        }
        return false;
    }

    loop {
        if exiting() {
            break;
        }
        if parent >= 2 {
            let current = unsafe { libc::getppid() };
            if current != parent {
                warn!(
                    "openyourmac-engine: parent process {parent} exited (now reparented to {current}); shutting down."
                );
                EXIT.store(1, Ordering::Release);
                break;
            }
        }
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        let ready =
            unsafe { libc::kevent(kq, std::ptr::null(), 0, &raw mut event, 1, std::ptr::null()) };
        if ready < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            unsafe { libc::close(kq) };
            return false;
        }
        if ready > 0 && event.filter == libc::EVFILT_PROC {
            let current = unsafe { libc::getppid() };
            warn!(
                "openyourmac-engine: parent process {parent} exited (now reparented to {current}); shutting down."
            );
            EXIT.store(1, Ordering::Release);
            break;
        }
    }

    unsafe { libc::close(kq) };
    true
}

/// Install before any AX/platform setup. The handler only sets lock-free atomics
/// and writes a byte to the self-pipe; the control thread blocks in `kqueue`
/// with zero idle wakeups and sends the same exit event as an ordinary quit.
pub fn supervise(sender: Option<EventSender>) {
    let parent = unsafe { libc::getppid() };
    let mut fds: [libc::c_int; 2] = [-1; 2];
    let pipe_ok = unsafe { libc::pipe(fds.as_mut_ptr()) } == 0;
    if pipe_ok {
        set_fd_nonblock_cloexec(fds[0]);
        set_fd_nonblock_cloexec(fds[1]);
        SIGNAL_WAKE_FD.store(fds[1], Ordering::Release);
    }

    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGUSR1] {
        // SAFETY: the C handler lives for the process lifetime and performs only
        // atomic stores and a non-blocking pipe write.
        unsafe {
            libc::signal(signal, signal_handler as *const () as libc::sighandler_t);
        }
    }

    thread::Builder::new()
        .name("oym-supervisor".into())
        .spawn(move || {
            let waited = pipe_ok && wait_for_shutdown_kqueue(fds[0], parent);
            if !waited {
                let mut checked_parent = Instant::now();
                loop {
                    thread::sleep(Duration::from_millis(250));
                    if parent >= 2 && checked_parent.elapsed() >= Duration::from_secs(1) {
                        checked_parent = Instant::now();
                        let current = unsafe { libc::getppid() };
                        if current != parent {
                            warn!(
                                "openyourmac-engine: parent process {parent} exited (now reparented to {current}); shutting down."
                            );
                            EXIT.store(1, Ordering::Release);
                        }
                    }
                    if exiting() {
                        break;
                    }
                }
            }
            if pipe_ok {
                SIGNAL_WAKE_FD.store(-1, Ordering::Release);
                // Only close the read end; leaving `fds[1]` open until process
                // exit prevents an in-flight signal handler from racing a
                // `write` against a recycled file descriptor.
                unsafe {
                    libc::close(fds[0]);
                }
            }
            if handing_over() && sender.is_some() {
                info!(
                    "openyourmac-engine: handing over to a new engine; leaving windows in place."
                );
            }
            if let Some(sender) = sender {
                _ = sender.send(Event::Exit);
            }
        })
        .expect("spawning supervisor thread should succeed");
}

fn monotonic_millis() -> u64 {
    u64::try_from(CLOCK.get_or_init(Instant::now).elapsed().as_millis())
        .unwrap_or(u64::MAX - 20_000)
        + 1
}

pub fn pause_bindings(paused: bool) {
    PAUSED_UNTIL.store(
        if paused {
            monotonic_millis().saturating_add(20_000)
        } else {
            0
        },
        Ordering::Release,
    );
    info!(
        "engine bindings {}",
        if paused {
            "paused for 20 seconds"
        } else {
            "resumed"
        }
    );
}

pub fn bindings_paused() -> bool {
    let deadline = PAUSED_UNTIL.load(Ordering::Acquire);
    deadline != 0 && monotonic_millis() < deadline
}

pub fn log_filter(detailed: bool) -> EnvFilter {
    let mut filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if detailed {
        for target in ["openyourmac_engine", "paneru"] {
            filter = filter.add_directive(
                format!("{target}=debug")
                    .parse()
                    .expect("static log directive"),
            );
        }
    }
    filter
}

pub fn set_log_filter(handle: reload::Handle<EnvFilter, Registry>) {
    _ = FILTER.set(handle);
}

/// Called only after a valid config has been adopted, including hot reload.
pub fn detailed_logging(enabled: bool) {
    if DETAILED.swap(enabled, Ordering::AcqRel) == enabled {
        return;
    }
    if let Some(filter) = FILTER.get()
        && let Err(err) = filter.reload(log_filter(enabled))
    {
        warn!("reloading engine log filter: {err}");
    }
    info!("detailed_logging switched to {enabled}");
}

pub struct LocalMillis;
impl tracing_subscriber::fmt::time::FormatTime for LocalMillis {
    fn format_time(
        &self,
        writer: &mut tracing_subscriber::fmt::format::Writer<'_>,
    ) -> std::fmt::Result {
        write!(
            writer,
            "{}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f")
        )
    }
}
