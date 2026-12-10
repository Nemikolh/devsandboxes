//! The watch's OS layer on Linux: one inotify instance watching dirs only
//! (`IN_ONLYDIR`, `IN_DONT_FOLLOW`: a symlink is never watched through), and
//! a pipe that wakes [`Inotify::wait`] for the worker's inbox. A dir watched
//! for some names only takes entry changes, plus closed writes when a file
//! the pass read is among them, never every write; masks only grow
//! (`IN_MASK_ADD`), since instances sharing a dir share its one watch.

use std::ffi::{CString, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::{Id, Interest, Os, Raw, Wake, MAX_INOTIFY_WATCHES};

const ENTRIES: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW
    | libc::IN_MASK_ADD;

const WRITES: u32 = libc::IN_MODIFY | libc::IN_CLOSE_WRITE;

fn mask(interest: &Interest) -> u32 {
    match interest {
        Interest::All => ENTRIES | WRITES,
        Interest::Names { writes: true, .. } => ENTRIES | libc::IN_CLOSE_WRITE,
        Interest::Names { writes: false, .. } => ENTRIES,
    }
}

const GONE: u32 = libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED;

pub(super) struct Inotify {
    fd: OwnedFd,
    wake_r: OwnedFd,
    wake_w: Arc<OwnedFd>,
}

impl Inotify {
    pub(super) fn new() -> io::Result<Inotify> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut pipe = [0; 2];
        if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let (wake_r, wake_w) = unsafe { (OwnedFd::from_raw_fd(pipe[0]), OwnedFd::from_raw_fd(pipe[1])) };
        Ok(Inotify { fd, wake_r, wake_w: Arc::new(wake_w) })
    }

    fn read_events(&self) -> io::Result<Vec<Raw>> {
        let mut raws = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                return match e.raw_os_error() {
                    Some(libc::EAGAIN) => Ok(raws),
                    Some(libc::EINTR) => continue,
                    _ => Err(e),
                };
            }
            if n == 0 {
                return Ok(raws);
            }
            raws.extend(parse(&buf[..n as usize]));
        }
    }
}

pub(super) fn parse(mut buf: &[u8]) -> Vec<Raw> {
    let head = std::mem::size_of::<libc::inotify_event>();
    let mut raws = Vec::new();
    while buf.len() >= head {
        let event: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast()) };
        let len = event.len as usize;
        let Some(name) = buf.get(head..head + len) else { break };
        let id = Id::from(event.wd);
        if event.mask & libc::IN_Q_OVERFLOW != 0 {
            raws.push(Raw::Overflow);
        } else if event.mask & GONE != 0 {
            raws.push(Raw::Gone(id));
        } else {
            let name: Vec<u8> = name.iter().copied().take_while(|b| *b != 0).collect();
            raws.push(Raw::Changed(id, (!name.is_empty()).then(|| OsString::from_vec(name))));
        }
        buf = &buf[head + len..];
    }
    raws
}

impl Os for Inotify {
    fn per_file(&self) -> bool {
        false
    }

    fn cap(&self) -> usize {
        MAX_INOTIFY_WATCHES
    }

    fn add(&mut self, path: &Path, interest: &Interest) -> io::Result<Id> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), path.as_ptr(), mask(interest)) };
        if wd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Id::from(wd))
    }

    fn remove(&mut self, id: Id) {
        if let Ok(wd) = libc::c_int::try_from(id) {
            unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) };
        }
    }

    fn wait(&mut self, timeout: Option<Duration>) -> io::Result<Vec<Raw>> {
        let mut fds = [
            libc::pollfd { fd: self.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: self.wake_r.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        let ms = timeout.map_or(-1, |t| libc::c_int::try_from(t.as_millis().max(1)).unwrap_or(libc::c_int::MAX));
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) } < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::EINTR) { Ok(Vec::new()) } else { Err(e) };
        }
        if fds[1].revents != 0 {
            let mut sink = [0u8; 64];
            while unsafe { libc::read(self.wake_r.as_raw_fd(), sink.as_mut_ptr().cast(), sink.len()) } > 0 {}
        }
        if fds[0].revents != 0 {
            return self.read_events();
        }
        Ok(Vec::new())
    }

    fn waker(&self) -> Wake {
        let w = Arc::clone(&self.wake_w);
        Arc::new(move || {
            let byte = 1u8;
            unsafe { libc::write(w.as_raw_fd(), (&byte as *const u8).cast(), 1) };
        })
    }
}
