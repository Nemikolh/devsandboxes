//! The watch's OS layer on macOS: kqueue `EVFILT_VNODE` on each watched dir
//! and file, opened `O_EVTONLY | O_NOFOLLOW | O_NONBLOCK` (a symlink is never
//! watched through, and a FIFO swapped in never blocks the open) and kept
//! only when `fstat` says dir or regular file, one fd per path kept while
//! what the path names is the same vnode, and a pipe that wakes
//! [`Kqueue::wait`] for the worker's inbox. Each watch is an fd, so the
//! daemon raises its soft `RLIMIT_NOFILE` ([`raise_fd_limit`]) and the cap
//! per instance is [`MAX_KQUEUE_WATCHES`]. kqueue names no entry, so a
//! dir's [`Interest`] doesn't filter here.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::{Id, Interest, Os, Raw, Wake, MAX_KQUEUE_WATCHES};

const MAX_OPEN_FILES: libc::rlim_t = 10240;

pub(super) fn raise_fd_limit(log: fn(&str)) {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } < 0 {
        return;
    }
    let want = limit.rlim_max.min(MAX_OPEN_FILES);
    if limit.rlim_cur >= want {
        return;
    }
    let raised = libc::rlimit { rlim_cur: want, rlim_max: limit.rlim_max };
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } < 0 {
        log(&format!("git guard: cannot raise the open file limit to {want}: {}", io::Error::last_os_error()));
    }
}

const NOTES: u32 = libc::NOTE_WRITE
    | libc::NOTE_EXTEND
    | libc::NOTE_ATTRIB
    | libc::NOTE_LINK
    | libc::NOTE_DELETE
    | libc::NOTE_RENAME
    | libc::NOTE_REVOKE;

const GONE: u32 = libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE;

struct Watched {
    #[allow(dead_code, reason = "held open: closing it ends the kevent watch")]
    fd: OwnedFd,
    path: PathBuf,
    node: (u64, u64),
}

pub(super) struct Kqueue {
    kq: OwnedFd,
    wake_r: OwnedFd,
    wake_w: Arc<OwnedFd>,
    by_id: BTreeMap<Id, Watched>,
    by_path: BTreeMap<PathBuf, Id>,
}

fn kevent(kq: &OwnedFd, ident: usize, filter: i16, flags: u16, fflags: u32) -> io::Result<()> {
    let change = libc::kevent { ident, filter, flags, fflags, data: 0, udata: std::ptr::null_mut() };
    if unsafe { libc::kevent(kq.as_raw_fd(), &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Kqueue {
    pub(super) fn new() -> io::Result<Kqueue> {
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }
        let kq = unsafe { OwnedFd::from_raw_fd(kq) };
        unsafe { libc::fcntl(kq.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        let mut pipe = [0; 2];
        if unsafe { libc::pipe(pipe.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let (wake_r, wake_w) = unsafe { (OwnedFd::from_raw_fd(pipe[0]), OwnedFd::from_raw_fd(pipe[1])) };
        for fd in [&wake_r, &wake_w] {
            unsafe {
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
            }
        }
        kevent(&kq, wake_r.as_raw_fd() as usize, libc::EVFILT_READ, libc::EV_ADD | libc::EV_CLEAR, 0)?;
        Ok(Kqueue { kq, wake_r, wake_w: Arc::new(wake_w), by_id: BTreeMap::new(), by_path: BTreeMap::new() })
    }
}

impl Os for Kqueue {
    fn per_file(&self) -> bool {
        true
    }

    fn cap(&self) -> usize {
        MAX_KQUEUE_WATCHES
    }

    fn add(&mut self, path: &Path, _: &Interest) -> io::Result<Id> {
        let meta = path.symlink_metadata()?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::other("a symlink"));
        }
        let node = (meta.dev(), meta.ino());
        if let Some(id) = self.by_path.get(path).filter(|id| self.by_id.get(id).is_some_and(|w| w.node == node)) {
            return Ok(*id);
        }
        let cpath = CString::new(path.as_os_str().as_bytes())?;
        let flags = libc::O_EVTONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let fd = unsafe { libc::open(cpath.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let kind = st.st_mode & libc::S_IFMT;
        if kind != libc::S_IFDIR && kind != libc::S_IFREG {
            return Err(io::Error::other("neither a directory nor a regular file"));
        }
        let node = (st.st_dev as u64, st.st_ino);
        kevent(&self.kq, fd.as_raw_fd() as usize, libc::EVFILT_VNODE, libc::EV_ADD | libc::EV_CLEAR, NOTES)?;
        let id = Id::from(fd.as_raw_fd());
        self.by_path.insert(path.to_path_buf(), id);
        self.by_id.insert(id, Watched { fd, path: path.to_path_buf(), node });
        Ok(id)
    }

    fn remove(&mut self, id: Id) {
        if let Some(w) = self.by_id.remove(&id) {
            if self.by_path.get(&w.path) == Some(&id) {
                self.by_path.remove(&w.path);
            }
        }
    }

    fn wait(&mut self, timeout: Option<Duration>) -> io::Result<Vec<Raw>> {
        let ts = timeout.map(|t| libc::timespec { tv_sec: t.as_secs() as libc::time_t, tv_nsec: t.subsec_nanos() as libc::c_long });
        let ts_ptr = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
        let mut events: Vec<libc::kevent> = (0..64)
            .map(|_| libc::kevent { ident: 0, filter: 0, flags: 0, fflags: 0, data: 0, udata: std::ptr::null_mut() })
            .collect();
        let n = unsafe { libc::kevent(self.kq.as_raw_fd(), std::ptr::null(), 0, events.as_mut_ptr(), events.len() as libc::c_int, ts_ptr) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::EINTR) { Ok(Vec::new()) } else { Err(e) };
        }
        let mut raws = Vec::new();
        for event in &events[..n as usize] {
            if event.ident == self.wake_r.as_raw_fd() as usize && event.filter == libc::EVFILT_READ {
                let mut sink = [0u8; 64];
                while unsafe { libc::read(self.wake_r.as_raw_fd(), sink.as_mut_ptr().cast(), sink.len()) } > 0 {}
                continue;
            }
            let id = event.ident as Id;
            if !self.by_id.contains_key(&id) {
                continue;
            }
            raws.push(if event.fflags & GONE != 0 { Raw::Gone(id) } else { Raw::Changed(id, None) });
        }
        Ok(raws)
    }

    fn waker(&self) -> Wake {
        let w = Arc::clone(&self.wake_w);
        Arc::new(move || {
            let byte = 1u8;
            unsafe { libc::write(w.as_raw_fd(), (&byte as *const u8).cast(), 1) };
        })
    }
}
