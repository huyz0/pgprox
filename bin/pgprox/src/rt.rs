//! SPIKE: a thread-per-core executor and edge-triggered epoll reactor.
//!
//! Not production code. It exists to answer one question: once tokio's
//! multi-threaded scheduler is out of the way (thread-per-core), how much of
//! what is left is tokio itself? Each core runs one of these loops. A client
//! socket, and the upstream connections of that core's pool shard, are
//! registered with that core's epoll and only ever polled there, which is the
//! shape PgBouncer has with one process per core.
//!
//! Timers are tokio's: the loop holds a current-thread tokio runtime with only
//! the time driver, enters it so `tokio::time` works from session code, and
//! ticks it once per loop turn. The loop never sleeps for longer than
//! [`MAX_SLEEP`], which bounds how late a timer can fire.
//!
//! What it does not do: TLS to clients or backends, non-blocking connect (an
//! upstream dial blocks the core for one loopback round trip), fairness
//! budgets, or graceful shutdown.

#![allow(
    unsafe_code,
    clippy::undocumented_unsafe_blocks,
    clippy::multiple_unsafe_ops_per_block,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::missing_panics_doc,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::doc_markdown,
    clippy::similar_names,
    missing_docs,
    missing_debug_implementations
)]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

/// The longest the loop sleeps in `epoll_wait`, and so the latest a timer
/// fires.
const MAX_SLEEP: Duration = Duration::from_millis(5);

/// The epoll token of the loop's own eventfd.
const WAKE_TOKEN: u64 = u64::MAX;

static NEXT_LOOP: AtomicUsize = AtomicUsize::new(1);

type Task = Pin<Box<dyn Future<Output = ()>>>;

/// What other threads use to hand this loop a task to poll.
struct Remote {
    queue: Mutex<Vec<usize>>,
    pending: AtomicBool,
    eventfd: RawFd,
}

impl Remote {
    fn push(&self, id: usize) {
        self.queue.lock().unwrap().push(id);
        if !self.pending.swap(true, Ordering::AcqRel) {
            let one: u64 = 1;
            unsafe {
                libc::write(self.eventfd, (&raw const one).cast(), 8);
            }
        }
    }
}

struct TaskWaker {
    id: usize,
    owner: usize,
    queued: AtomicBool,
    remote: Arc<Remote>,
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if self.queued.swap(true, Ordering::AcqRel) {
            return;
        }
        let local = LOOP.with(|cell| {
            let borrowed = cell.borrow();
            match borrowed.as_ref() {
                Some(lp) if lp.id == self.owner => {
                    lp.ready.borrow_mut().push_back(self.id);
                    true
                }
                _ => false,
            }
        });
        if !local {
            self.remote.push(self.id);
        }
    }
}

struct Slot {
    task: Option<Task>,
    waker: Arc<TaskWaker>,
}

struct Loop {
    id: usize,
    epoll: RawFd,
    remote: Arc<Remote>,
    ready: RefCell<VecDeque<usize>>,
    slots: RefCell<Vec<Slot>>,
    free: RefCell<Vec<usize>>,
    spawned: RefCell<Vec<Task>>,
    live: Cell<usize>,
}

thread_local! {
    static LOOP: RefCell<Option<Rc<Loop>>> = const { RefCell::new(None) };
}

use std::rc::Rc;

/// Whether the calling thread is one of these loops.
pub fn on_own_runtime() -> bool {
    LOOP.with(|cell| cell.borrow().is_some())
}

fn current() -> Rc<Loop> {
    LOOP.with(|cell| Rc::clone(cell.borrow().as_ref().expect("not on an rt loop")))
}

/// Spawns a task on this thread's loop.
pub fn spawn(task: impl Future<Output = ()> + 'static) {
    current().spawned.borrow_mut().push(Box::pin(task));
}

impl Loop {
    fn insert(&self, task: Task) {
        let id = if let Some(id) = self.free.borrow_mut().pop() {
            id
        } else {
            let mut slots = self.slots.borrow_mut();
            let id = slots.len();
            slots.push(Slot {
                task: None,
                waker: Arc::new(TaskWaker {
                    id,
                    owner: self.id,
                    queued: AtomicBool::new(false),
                    remote: Arc::clone(&self.remote),
                }),
            });
            id
        };
        let mut slots = self.slots.borrow_mut();
        let slot = &mut slots[id];
        slot.task = Some(task);
        slot.waker.queued.store(true, Ordering::Release);
        self.ready.borrow_mut().push_back(id);
        self.live.set(self.live.get() + 1);
    }

    fn poll(&self, id: usize) {
        let (mut task, waker) = {
            let mut slots = self.slots.borrow_mut();
            let slot = &mut slots[id];
            let Some(task) = slot.task.take() else {
                slot.waker.queued.store(false, Ordering::Release);
                return;
            };
            slot.waker.queued.store(false, Ordering::Release);
            (task, Waker::from(Arc::clone(&slot.waker)))
        };
        let mut cx = Context::from_waker(&waker);
        if task.as_mut().poll(&mut cx).is_ready() {
            self.free.borrow_mut().push(id);
            self.live.set(self.live.get() - 1);
        } else {
            self.slots.borrow_mut()[id].task = Some(task);
        }
    }
}

/// Runs `main` and everything it spawns on this thread, forever.
///
/// `timers` must be a current-thread tokio runtime with only the time driver
/// enabled.
pub fn run(timers: &tokio::runtime::Runtime, main: impl Future<Output = ()> + 'static) {
    let _entered = timers.enter();
    let epoll = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    assert!(epoll >= 0, "epoll_create1");
    let eventfd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    assert!(eventfd >= 0, "eventfd");
    let mut ev = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: WAKE_TOKEN,
    };
    unsafe { libc::epoll_ctl(epoll, libc::EPOLL_CTL_ADD, eventfd, &raw mut ev) };

    let lp = Rc::new(Loop {
        id: NEXT_LOOP.fetch_add(1, Ordering::Relaxed),
        epoll,
        remote: Arc::new(Remote {
            queue: Mutex::new(Vec::new()),
            pending: AtomicBool::new(false),
            eventfd,
        }),
        ready: RefCell::new(VecDeque::new()),
        slots: RefCell::new(Vec::new()),
        free: RefCell::new(Vec::new()),
        spawned: RefCell::new(Vec::new()),
        live: Cell::new(0),
    });
    LOOP.with(|cell| *cell.borrow_mut() = Some(Rc::clone(&lp)));
    lp.insert(Box::pin(main));

    let mut events: Vec<libc::epoll_event> = vec![libc::epoll_event { events: 0, u64: 0 }; 256];
    let mut taken: Vec<usize> = Vec::new();
    loop {
        // Everything runnable runs before the loop looks at the kernel again.
        loop {
            for task in lp.spawned.borrow_mut().drain(..).collect::<Vec<_>>() {
                lp.insert(task);
            }
            if lp.remote.pending.load(Ordering::Acquire) {
                lp.remote.pending.store(false, Ordering::Release);
                std::mem::swap(&mut taken, &mut lp.remote.queue.lock().unwrap());
                lp.ready.borrow_mut().extend(taken.drain(..));
            }
            let next = lp.ready.borrow_mut().pop_front();
            match next {
                Some(id) => lp.poll(id),
                None => {
                    if lp.spawned.borrow().is_empty() {
                        break;
                    }
                }
            }
        }

        // Expired tokio timers wake their tasks through our wakers.
        timers.block_on(tokio::task::yield_now());
        let busy = !lp.ready.borrow().is_empty() || lp.remote.pending.load(Ordering::Acquire);
        let timeout = if busy {
            0
        } else {
            MAX_SLEEP.as_millis() as i32
        };

        let n =
            unsafe { libc::epoll_wait(epoll, events.as_mut_ptr(), events.len() as i32, timeout) };
        if n < 0 {
            continue;
        }
        for event in &events[..n as usize] {
            let token = event.u64;
            if token == WAKE_TOKEN {
                let mut sink: u64 = 0;
                unsafe { libc::read(eventfd, (&raw mut sink).cast(), 8) };
                continue;
            }
            // The registration outlives every event the kernel can still
            // return for it: it is removed from epoll before it is freed, and
            // no task runs between `epoll_wait` and the end of this batch.
            let io = unsafe { &*(token as *const IoState) };
            io.ready(event.events);
        }
    }
}

/// Readiness of one registered descriptor.
pub struct IoState {
    read_ready: AtomicBool,
    write_ready: AtomicBool,
    reader: Mutex<Option<Waker>>,
    writer: Mutex<Option<Waker>>,
}

impl IoState {
    fn ready(&self, events: u32) {
        let err = events & (libc::EPOLLERR | libc::EPOLLHUP) as u32 != 0;
        if err || events & (libc::EPOLLIN | libc::EPOLLRDHUP) as u32 != 0 {
            self.read_ready.store(true, Ordering::Release);
            if let Some(w) = self.reader.lock().unwrap().take() {
                w.wake();
            }
        }
        if err || events & libc::EPOLLOUT as u32 != 0 {
            self.write_ready.store(true, Ordering::Release);
            if let Some(w) = self.writer.lock().unwrap().take() {
                w.wake();
            }
        }
    }
}

/// A non-blocking descriptor registered with this thread's epoll.
struct Registered {
    fd: RawFd,
    epoll: RawFd,
    state: Box<IoState>,
}

impl Registered {
    fn new(fd: RawFd) -> io::Result<Self> {
        let lp = current();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let state = Box::new(IoState {
            read_ready: AtomicBool::new(true),
            write_ready: AtomicBool::new(true),
            reader: Mutex::new(None),
            writer: Mutex::new(None),
        });
        let mut ev = libc::epoll_event {
            events: (libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLRDHUP | libc::EPOLLET) as u32,
            u64: (&raw const *state) as u64,
        };
        let rc = unsafe { libc::epoll_ctl(lp.epoll, libc::EPOLL_CTL_ADD, fd, &raw mut ev) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd,
            epoll: lp.epoll,
            state,
        })
    }

    fn poll_io<T>(
        &self,
        cx: &mut Context<'_>,
        read: bool,
        mut op: impl FnMut() -> isize,
        done: impl FnOnce(isize) -> T,
    ) -> Poll<io::Result<T>> {
        let (flag, slot) = if read {
            (&self.state.read_ready, &self.state.reader)
        } else {
            (&self.state.write_ready, &self.state.writer)
        };
        if !flag.load(Ordering::Acquire) {
            *slot.lock().unwrap() = Some(cx.waker().clone());
            // An event can only be delivered by this thread's loop, which is
            // not running while this task is, so nothing is missed between
            // the check and the store.
            if !flag.load(Ordering::Acquire) {
                return Poll::Pending;
            }
        }
        loop {
            let n = op();
            if n >= 0 {
                return Poll::Ready(Ok(done(n)));
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock => {
                    flag.store(false, Ordering::Release);
                    *slot.lock().unwrap() = Some(cx.waker().clone());
                    return Poll::Pending;
                }
                _ => return Poll::Ready(Err(err)),
            }
        }
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        unsafe {
            libc::epoll_ctl(
                self.epoll,
                libc::EPOLL_CTL_DEL,
                self.fd,
                std::ptr::null_mut(),
            );
            libc::close(self.fd);
        }
    }
}

/// A TCP stream on this thread's loop.
pub struct RtStream(Registered);

impl std::fmt::Debug for RtStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RtStream").field(&self.0.fd).finish()
    }
}

impl RtStream {
    /// Takes over a connected socket.
    pub fn from_std(stream: std::net::TcpStream) -> io::Result<Self> {
        let _ = stream.set_nodelay(true);
        Ok(Self(Registered::new(stream.into_raw_fd())?))
    }

    /// Dials, blocking this core for the connect.
    pub fn connect(host: &str, port: u16) -> io::Result<Self> {
        Self::from_std(std::net::TcpStream::connect((host, port))?)
    }
}

impl tokio::io::AsyncRead for RtStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let fd = self.0.fd;
        let unfilled = unsafe { buf.unfilled_mut() };
        let ptr = unfilled.as_mut_ptr();
        let len = unfilled.len();
        let got = self.0.poll_io(
            cx,
            true,
            || unsafe { libc::recv(fd, ptr.cast(), len, 0) },
            |n| n as usize,
        );
        match got {
            Poll::Ready(Ok(n)) => {
                unsafe { buf.assume_init(n) };
                buf.advance(n);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl tokio::io::AsyncWrite for RtStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let fd = self.0.fd;
        self.0.poll_io(
            cx,
            false,
            || unsafe { libc::send(fd, buf.as_ptr().cast(), buf.len(), libc::MSG_NOSIGNAL) },
            |n| n as usize,
        )
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let fd = self.0.fd;
        let count = bufs.len().min(64) as i32;
        self.0.poll_io(
            cx,
            false,
            || unsafe { libc::writev(fd, bufs.as_ptr().cast(), count) },
            |n| n as usize,
        )
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        unsafe { libc::shutdown(self.0.fd, libc::SHUT_WR) };
        Poll::Ready(Ok(()))
    }
}

/// A listening socket on this thread's loop.
pub struct RtListener(Registered);

impl RtListener {
    /// Takes over a listening socket. The descriptor is this listener's from
    /// here on.
    pub fn from_std(listener: std::net::TcpListener) -> io::Result<Self> {
        Ok(Self(Registered::new(listener.into_raw_fd())?))
    }

    /// The next connection.
    pub async fn accept(&self) -> io::Result<RtStream> {
        let fd = self.0.fd;
        let raw = std::future::poll_fn(|cx| {
            self.0.poll_io(
                cx,
                true,
                || unsafe {
                    libc::accept4(
                        fd,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                    ) as isize
                },
                |n| n as RawFd,
            )
        })
        .await?;
        RtStream::from_std(unsafe { std::net::TcpStream::from_raw_fd(raw) })
    }
}

/// Binds `addr` with `SO_REUSEPORT`, so each core can hold its own listener
/// and the kernel spreads connections between them.
pub fn reuseport_listener(addr: std::net::SocketAddr) -> io::Result<std::net::TcpListener> {
    let domain = if addr.is_ipv4() {
        libc::AF_INET
    } else {
        libc::AF_INET6
    };
    let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let listener = unsafe { std::net::TcpListener::from_raw_fd(fd) };
    let one: libc::c_int = 1;
    for opt in [libc::SO_REUSEADDR, libc::SO_REUSEPORT] {
        unsafe {
            libc::setsockopt(
                listener.as_raw_fd(),
                libc::SOL_SOCKET,
                opt,
                (&raw const one).cast(),
                std::mem::size_of::<libc::c_int>() as u32,
            );
        }
    }
    let (storage, len) = sockaddr(addr);
    let rc = unsafe { libc::bind(listener.as_raw_fd(), (&raw const storage).cast(), len) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::listen(listener.as_raw_fd(), 1024) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(listener)
}

fn sockaddr(addr: std::net::SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    match addr {
        std::net::SocketAddr::V4(v4) => {
            let sin = libc::sockaddr_in {
                sin_family: libc::AF_INET as u16,
                sin_port: v4.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(v4.ip().octets()),
                },
                sin_zero: [0; 8],
            };
            unsafe { std::ptr::write((&raw mut storage).cast(), sin) };
            (storage, std::mem::size_of::<libc::sockaddr_in>() as u32)
        }
        std::net::SocketAddr::V6(v6) => {
            let sin6 = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as u16,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: 0,
                sin6_addr: libc::in6_addr {
                    s6_addr: v6.ip().octets(),
                },
                sin6_scope_id: 0,
            };
            unsafe { std::ptr::write((&raw mut storage).cast(), sin6) };
            (storage, std::mem::size_of::<libc::sockaddr_in6>() as u32)
        }
    }
}
