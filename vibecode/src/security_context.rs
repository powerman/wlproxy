use crate::{handle_connection, Args};
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    fs::{fcntl_getfl, fstat, FileType, OFlags},
    io::Errno,
    net::{
        connect, getpeername, socket_with,
        sockopt::{socket_acceptconn, socket_error, socket_type},
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType,
    },
};
use std::{
    collections::HashMap,
    fs::Permissions,
    io,
    os::{
        fd::OwnedFd,
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

pub(crate) const MANAGER: &str = "wp_security_context_manager_v1";
const CLOSED: PollFlags = PollFlags::HUP.union(PollFlags::ERR).union(PollFlags::NVAL);
const MAX_REGISTRATIONS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
static REGISTRATIONS: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
pub(crate) struct Registrations {
    pending: HashMap<u32, Listener>,
    committed: Vec<Listener>,
    callbacks: HashMap<u32, Vec<Listener>>,
    failed: bool,
}

impl Registrations {
    pub(crate) fn create(
        &mut self,
        id: u32,
        listen: OwnedFd,
        close: OwnedFd,
        runtime_dir: Option<&Path>,
    ) -> io::Result<[OwnedFd; 2]> {
        if self.failed {
            return Err(io::Error::other("security-context setup has failed"));
        }
        let (listener, upstream) = Listener::new(listen, close, runtime_dir)?;
        let close = listener.close.try_clone()?;
        self.pending.insert(id, listener);
        Ok([upstream.into(), close])
    }

    pub(crate) fn commit(&mut self, id: u32) {
        if let Some(listener) = self.pending.remove(&id) {
            self.committed.push(listener);
        }
    }

    pub(crate) fn sync(&mut self, callback: u32) -> io::Result<()> {
        if self.callbacks.contains_key(&callback) {
            return Err(io::Error::other(
                "registration sync callback id is already in use",
            ));
        }
        self.callbacks
            .insert(callback, std::mem::take(&mut self.committed));
        Ok(())
    }

    pub(crate) fn confirm(&mut self, callback: u32, args: &Args) -> io::Result<()> {
        if let Some(listeners) = self.callbacks.get_mut(&callback) {
            for listener in listeners.drain(..) {
                listener.start(args.clone())?;
            }
        }
        Ok(())
    }

    pub(crate) fn delete(&mut self, id: u32) {
        self.pending.remove(&id);
        self.callbacks.remove(&id);
    }

    pub(crate) fn fail(&mut self) {
        *self = Self {
            failed: true,
            ..Self::default()
        };
    }
}

struct Registration;

impl Registration {
    fn reserve() -> io::Result<Self> {
        REGISTRATIONS
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_REGISTRATIONS).then_some(count + 1)
            })
            .map_err(|_| io::Error::other("too many security-context registrations"))?;
        Ok(Self)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        REGISTRATIONS.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Listener {
    downstream: UnixListener,
    close: OwnedFd,
    socket_dir: tempfile::TempDir,
    _registration: Registration,
}

impl Listener {
    fn new(
        listen: OwnedFd,
        close: OwnedFd,
        runtime_dir: Option<&Path>,
    ) -> io::Result<(Self, UnixListener)> {
        let registration = Registration::reserve()?;
        let downstream = UnixListener::from(listen);
        downstream.local_addr()?;
        if !socket_acceptconn(&downstream)? || socket_type(&downstream)? != SocketType::STREAM {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "security context requires a listening Unix socket",
            ));
        }
        let close_stat = fstat(&close)?;
        let close_valid = match FileType::from_raw_mode(close_stat.st_mode) {
            // Flatpak supplies the write end: poll reports ERR when the
            // sandbox closes the read end. A read end reports HUP instead.
            FileType::Fifo => matches!(
                fcntl_getfl(&close)? & OFlags::RWMODE,
                OFlags::RDONLY | OFlags::WRONLY
            ),
            FileType::Socket => {
                socket_type(&close)? == SocketType::STREAM
                    && getpeername(&close)?
                        .is_some_and(|addr| addr.address_family() == AddressFamily::UNIX)
            }
            _ => false,
        };
        if !close_valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid security-context close descriptor",
            ));
        }

        let runtime_dir = runtime_dir
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from))
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "security-context wrapping requires an absolute host runtime directory",
                )
            })?;
        let metadata = std::fs::symlink_metadata(&runtime_dir)?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "security-context runtime directory must belong to the proxy user and be private",
            ));
        }
        let socket_dir = tempfile::Builder::new()
            .prefix("wlp-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(runtime_dir)?;
        let upstream = UnixListener::bind(socket_dir.path().join("wl"))?;
        Ok((
            Self {
                downstream,
                close,
                socket_dir,
                _registration: registration,
            },
            upstream,
        ))
    }

    fn start(self, args: Args) -> io::Result<()> {
        thread::Builder::new().spawn(move || {
            if let Err(error) = self.relay(&args) {
                eprintln!("Warning, security-context listener stopped: {error}");
            }
        })?;
        Ok(())
    }

    fn relay(self, args: &Args) -> io::Result<()> {
        let upstream_addr = SocketAddrUnix::new(self.socket_dir.path().join("wl"))?;
        self.downstream.set_nonblocking(true)?;
        let mut fds = [
            PollFd::new(&self.close, PollFlags::empty()),
            PollFd::new(&self.downstream, PollFlags::IN),
        ];
        loop {
            match poll(&mut fds, None) {
                Err(Errno::INTR) => continue,
                result => result?,
            };
            if fds.iter().any(|fd| fd.revents().intersects(CLOSED)) {
                return Ok(());
            }
            if fds[1].revents().contains(PollFlags::IN) {
                let (downstream, _) = match self.downstream.accept() {
                    Ok(connection) => connection,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue
                    }
                    Err(error) => return Err(error),
                };
                // This address is the listener registered with the compositor for this
                // security context. Never fall back to the ordinary upstream.
                match self.connect(&upstream_addr) {
                    Ok(Some(upstream)) => {
                        downstream.set_nonblocking(false)?;
                        handle_connection(downstream, upstream, args);
                    }
                    Ok(None) => return Ok(()),
                    Err(error) => eprintln!("Warning, security-context connection failed: {error}"),
                }
            }
        }
    }

    fn connect(&self, address: &SocketAddrUnix) -> io::Result<Option<UnixStream>> {
        let socket = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?;
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut pending = false;
        let mut retry_delay = Duration::ZERO;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "compositor did not accept the security-context connection",
                ));
            }
            // Unix connect may report EAGAIN instead of EINPROGRESS when the
            // listener backlog is full. Retry on a short timer in that case.
            let delay = if pending {
                remaining
            } else {
                remaining.min(retry_delay)
            };
            let timeout = Timespec {
                tv_sec: delay.as_secs() as i64,
                tv_nsec: delay.subsec_nanos().into(),
            };
            let interest = if pending {
                PollFlags::OUT
            } else {
                PollFlags::empty()
            };
            let mut fds = [
                PollFd::new(&self.close, PollFlags::empty()),
                PollFd::new(&socket, interest),
            ];
            let watched = if pending { &mut fds[..] } else { &mut fds[..1] };
            match poll(watched, Some(&timeout)) {
                Err(Errno::INTR) => continue,
                result => result?,
            };
            if fds[0].revents().intersects(CLOSED) {
                return Ok(None);
            }
            if pending {
                if fds[1].revents().is_empty() {
                    continue;
                }
                socket_error(&socket)??;
                getpeername(&socket)?.ok_or(Errno::NOTCONN)?;
            } else {
                match connect(&socket, address) {
                    Ok(()) => (),
                    Err(Errno::AGAIN | Errno::INTR) => {
                        retry_delay = Duration::from_millis(20);
                        continue;
                    }
                    Err(Errno::INPROGRESS | Errno::ALREADY) => {
                        pending = true;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            let stream = UnixStream::from(socket);
            stream.set_nonblocking(false)?;
            return Ok(Some(stream));
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn closing_context_interrupts_connect_to_full_backlog() {
        let dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let sandbox = UnixListener::bind(dir.path().join("sandbox")).unwrap();
        let (close, lifetime) = UnixStream::pair().unwrap();
        let (relay, compositor) =
            Listener::new(sandbox.into(), close.into(), Some(dir.path())).unwrap();
        rustix::net::listen(&compositor, 0).unwrap();
        let addr = SocketAddrUnix::new(relay.socket_dir.path().join("wl")).unwrap();
        let _queued = UnixStream::connect(relay.socket_dir.path().join("wl")).unwrap();
        let socket = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        assert_eq!(connect(&socket, &addr), Err(Errno::AGAIN));

        let (started, wait_started) = std::sync::mpsc::channel();
        let (finished, wait_finished) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            started.send(()).unwrap();
            finished.send(relay.connect(&addr)).unwrap();
        });
        wait_started.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(
            wait_finished.recv_timeout(Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        drop(lifetime);
        assert!(wait_finished
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap()
            .is_none());
        worker.join().unwrap();
    }
}
