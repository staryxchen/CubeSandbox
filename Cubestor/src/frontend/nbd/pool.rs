// Copyright (C) 2026 Tencent. All rights reserved.
// Author: Chengguang Xu <charliecgxu@tencent.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Shared `epoll` + `EPOLLONESHOT` worker pool with atomic kref-style
//! connection refcounting (zero per-request pool mutex contention).

use std::collections::VecDeque;
use std::io::{self, IoSlice, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::protocol::{
    finish_request, parse_request_header, FinishStatus, HeaderParse, NegotiatedExport,
    ParsedRequest, TransmissionState, MAX_REQUEST_SIZE, NBD_CMD_READ, NBD_CMD_WRITE,
};
use crate::core::Extent;
use crate::frontend::defer::TimerWheel;
use crate::io_util::{lock_unpoison, read_unpoison, write_unpoison, AlignedBuf};
use crate::observe;
use crate::ratelimit::DeferGuard;

const POOL_WAKE_ID: u64 = u64::MAX;
const TIMER_ID: u64 = u64::MAX - 1;
const SCRATCH_INITIAL_CAP: usize = 128 * 1024;
const SCRATCH_SHRINK_THRESHOLD: usize = 4 * 1024 * 1024;
pub const DEFAULT_CONN_BATCH: usize = 8;
const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_SEND_QUEUE_BYTES: usize = MAX_REQUEST_SIZE + 64 * 1024;
const MAX_SENDMSG_IOV: usize = 16;

const DISP_ACTIVE: u8 = 1 << 0;
const DISP_EPOLL: u8 = 1 << 1;
const DISP_TIMER: u8 = 1 << 2;

/// Low 32 bits are the slot index. High 32 bits are the slot generation.
fn event_token(slot_id: usize, generation: u64) -> u64 {
    ((generation as u32) as u64) << 32 | (slot_id as u32 as u64)
}

fn split_token(token: u64) -> (usize, u64) {
    ((token as u32) as usize, token >> 32)
}

fn ensure_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: Kernel validates `fd` for `F_GETFL` / `F_SETFL`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if (flags & libc::O_NONBLOCK) != 0 {
        return Ok(());
    }
    // SAFETY: Setting `O_NONBLOCK` on a valid open socket fd.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[inline]
fn nb_read(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: `buf` is a valid mutable byte slice; `fd` is an open non-blocking socket fd.
        let rc = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if rc >= 0 {
            return Ok(rc as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[inline]
fn nb_send(fd: RawFd, buf: &[u8]) -> io::Result<usize> {
    loop {
        // SAFETY: `buf` is a valid byte slice; `fd` is an open non-blocking socket fd.
        let rc = unsafe { libc::send(fd, buf.as_ptr().cast(), buf.len(), libc::MSG_NOSIGNAL) };
        if rc >= 0 {
            return Ok(rc as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[inline]
fn nb_sendmsg(fd: RawFd, iovs: &[IoSlice<'_>]) -> io::Result<usize> {
    let count = iovs.len().min(MAX_SENDMSG_IOV);
    // SAFETY: Zeroed `msghdr` is valid when `msg_iov` and `msg_iovlen` are populated below.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iovs.as_ptr() as *mut libc::iovec;
    msg.msg_iovlen = count as _;
    loop {
        // SAFETY: `fd` is an open non-blocking socket fd and `msg` points to valid `IoSlice`s.
        let rc = unsafe { libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL) };
        if rc >= 0 {
            return Ok(rc as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

struct SendChunk {
    data: Vec<u8>,
    off: usize,
}

struct SendQueue {
    chunks: VecDeque<SendChunk>,
    queued_bytes: usize,
    max_bytes: usize,
}

impl SendQueue {
    fn new(max_bytes: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            queued_bytes: 0,
            max_bytes,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.queued_bytes == 0
    }

    fn enqueue_bytes(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let next = self
            .queued_bytes
            .checked_add(data.len())
            .filter(|&n| n <= self.max_bytes)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::OutOfMemory, "nbd send queue limit exceeded")
            })?;
        let mut owned = Vec::new();
        owned.try_reserve_exact(data.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                "nbd send queue allocation failed",
            )
        })?;
        owned.extend_from_slice(data);
        self.chunks.push_back(SendChunk {
            data: owned,
            off: 0,
        });
        self.queued_bytes = next;
        Ok(())
    }

    fn enqueue_slices(&mut self, slices: &[IoSlice<'_>], mut skip: usize) -> io::Result<()> {
        let mut rem_len = 0usize;
        let mut skip_tmp = skip;
        for s in slices {
            if skip_tmp >= s.len() {
                skip_tmp -= s.len();
            } else {
                rem_len += s.len() - skip_tmp;
                skip_tmp = 0;
            }
        }
        if rem_len == 0 {
            return Ok(());
        }
        let next = self
            .queued_bytes
            .checked_add(rem_len)
            .filter(|&n| n <= self.max_bytes)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::OutOfMemory, "nbd send queue limit exceeded")
            })?;
        let mut owned = Vec::new();
        owned.try_reserve_exact(rem_len).map_err(|_| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                "nbd send queue allocation failed",
            )
        })?;
        for s in slices {
            if skip >= s.len() {
                skip -= s.len();
            } else {
                owned.extend_from_slice(&s[skip..]);
                skip = 0;
            }
        }
        self.chunks.push_back(SendChunk {
            data: owned,
            off: 0,
        });
        self.queued_bytes = next;
        Ok(())
    }

    /// Flush queued bytes non-blockingly. Returns total bytes written before
    /// emptying the queue or encountering `WouldBlock`.
    fn flush(&mut self, fd: RawFd) -> io::Result<usize> {
        let mut total = 0usize;
        while !self.chunks.is_empty() {
            let mut iovs: [IoSlice<'_>; MAX_SENDMSG_IOV] = [IoSlice::new(&[]); MAX_SENDMSG_IOV];
            let mut count = 0usize;
            for chunk in &self.chunks {
                if count == MAX_SENDMSG_IOV {
                    break;
                }
                let slice = &chunk.data[chunk.off..];
                if !slice.is_empty() {
                    iovs[count] = IoSlice::new(slice);
                    count += 1;
                }
            }
            if count == 0 {
                self.chunks.clear();
                self.queued_bytes = 0;
                break;
            }
            match nb_sendmsg(fd, &iovs[..count]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "sendmsg returned 0 bytes",
                    ));
                }
                Ok(mut n) => {
                    total += n;
                    self.queued_bytes = self.queued_bytes.saturating_sub(n);
                    while n > 0 {
                        let Some(front) = self.chunks.front_mut() else {
                            break;
                        };
                        let avail = front.data.len() - front.off;
                        if n >= avail {
                            n -= avail;
                            self.chunks.pop_front();
                        } else {
                            front.off += n;
                            n = 0;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(total)
    }
}

struct NonBlockingWriter<'a> {
    fd: RawFd,
    queue: &'a mut SendQueue,
}

impl Write for NonBlockingWriter<'_> {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if !self.queue.is_empty() {
            self.queue.enqueue_bytes(buf)?;
            return Ok(buf.len());
        }
        let mut off = 0usize;
        while off < buf.len() {
            match nb_send(self.fd, &buf[off..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "send returned 0 bytes",
                    ));
                }
                Ok(n) => off += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.queue.enqueue_bytes(&buf[off..])?;
                    return Ok(buf.len());
                }
                Err(e) => return Err(e),
            }
        }
        Ok(buf.len())
    }

    #[inline]
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        let total: usize = bufs.iter().map(|s| s.len()).sum();
        if total == 0 {
            return Ok(0);
        }
        if !self.queue.is_empty() {
            self.queue.enqueue_slices(bufs, 0)?;
            return Ok(total);
        }
        let mut written = 0usize;
        if bufs.len() <= MAX_SENDMSG_IOV {
            match nb_sendmsg(self.fd, bufs) {
                Ok(n) if n == total => return Ok(total),
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "sendmsg returned 0 bytes",
                    ));
                }
                Ok(n) => written = n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.queue.enqueue_slices(bufs, 0)?;
                    return Ok(total);
                }
                Err(e) => return Err(e),
            }
        }
        while written < total {
            let mut iovs: [IoSlice<'_>; MAX_SENDMSG_IOV] = [IoSlice::new(&[]); MAX_SENDMSG_IOV];
            let mut count = 0usize;
            let mut skip = written;
            for s in bufs {
                if skip >= s.len() {
                    skip -= s.len();
                    continue;
                }
                if count == MAX_SENDMSG_IOV {
                    break;
                }
                iovs[count] = IoSlice::new(&s[skip..]);
                skip = 0;
                count += 1;
            }
            match nb_sendmsg(self.fd, &iovs[..count]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "sendmsg returned 0 bytes",
                    ));
                }
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.queue.enqueue_slices(bufs, written)?;
                    return Ok(total);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(total)
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum RxState {
    Header {
        buf: [u8; 28],
        read: usize,
    },
    WritePayload {
        req: ParsedRequest,
        buf: Vec<u8>,
        read: usize,
    },
    SkipPayload {
        req: ParsedRequest,
        remaining: usize,
    },
}

enum ReadStep {
    Request(ParsedRequest),
    NeedMore { partial: bool },
    ClientDone,
    Dead,
}

impl RxState {
    fn new() -> Self {
        Self::Header {
            buf: [0u8; 28],
            read: 0,
        }
    }

    fn reset(&mut self) {
        *self = Self::Header {
            buf: [0u8; 28],
            read: 0,
        };
    }

    fn drain_skip(fd: RawFd, remaining: &mut usize) -> io::Result<bool> {
        let mut junk = [0u8; 8192];
        while *remaining > 0 {
            let n = (*remaining).min(junk.len());
            match nb_read(fd, &mut junk[..n]) {
                Ok(0) => return Ok(false),
                Ok(got) => *remaining -= got,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(true),
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    fn step(&mut self, fd: RawFd, state: &TransmissionState, scratch: &mut Scratch) -> ReadStep {
        if state.is_dead() || state.client_done.load(Ordering::Acquire) {
            return ReadStep::ClientDone;
        }

        loop {
            match self {
                RxState::Header { buf, read } => {
                    while *read < 28 {
                        match nb_read(fd, &mut buf[*read..]) {
                            Ok(0) => {
                                if *read == 0 {
                                    state.client_done.store(true, Ordering::Release);
                                    return ReadStep::ClientDone;
                                }
                                state.mark_dead();
                                return ReadStep::Dead;
                            }
                            Ok(n) => *read += n,
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                return ReadStep::NeedMore { partial: *read > 0 };
                            }
                            Err(_) => {
                                state.mark_dead();
                                return ReadStep::Dead;
                            }
                        }
                    }

                    let mut req = match parse_request_header(state, buf) {
                        HeaderParse::Request(req) => req,
                        HeaderParse::ClientDone => return ReadStep::ClientDone,
                        HeaderParse::Dead => return ReadStep::Dead,
                    };

                    if req.cmd != NBD_CMD_WRITE {
                        if req.pre_error == 0
                            && req.cmd == NBD_CMD_READ
                            && scratch.get(req.count as usize).is_none()
                        {
                            req.pre_error = libc::ENOMEM;
                        }
                        self.reset();
                        return ReadStep::Request(req);
                    }

                    // NBD_CMD_WRITE: fast path reads directly into aligned worker scratch.
                    let count = req.count as usize;
                    if req.pre_error == 0 {
                        match scratch.get(count) {
                            Some(dst) => {
                                let mut got = 0usize;
                                while got < count {
                                    match nb_read(fd, &mut dst[got..]) {
                                        Ok(0) => {
                                            state.mark_dead();
                                            return ReadStep::Dead;
                                        }
                                        Ok(n) => got += n,
                                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                            let mut partial_buf = Vec::new();
                                            if partial_buf.try_reserve_exact(count).is_ok() {
                                                partial_buf.resize(count, 0);
                                                partial_buf[..got].copy_from_slice(&dst[..got]);
                                                *self = RxState::WritePayload {
                                                    req,
                                                    buf: partial_buf,
                                                    read: got,
                                                };
                                                return ReadStep::NeedMore { partial: true };
                                            }
                                            req.pre_error = libc::ENOMEM;
                                            let remaining = count - got;
                                            if remaining > MAX_REQUEST_SIZE * 2 {
                                                state.mark_dead();
                                                return ReadStep::Dead;
                                            }
                                            *self = RxState::SkipPayload { req, remaining };
                                            return ReadStep::NeedMore { partial: true };
                                        }
                                        Err(_) => {
                                            state.mark_dead();
                                            return ReadStep::Dead;
                                        }
                                    }
                                }
                                self.reset();
                                return ReadStep::Request(req);
                            }
                            None => req.pre_error = libc::ENOMEM,
                        }
                    }

                    // Invalid or OOM write: drain payload without allocating full buffer.
                    if count > MAX_REQUEST_SIZE * 2 {
                        state.mark_dead();
                        return ReadStep::Dead;
                    }
                    *self = RxState::SkipPayload {
                        req,
                        remaining: count,
                    };
                }

                RxState::WritePayload { req, buf, read } => {
                    while *read < buf.len() {
                        match nb_read(fd, &mut buf[*read..]) {
                            Ok(0) => {
                                state.mark_dead();
                                return ReadStep::Dead;
                            }
                            Ok(n) => *read += n,
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                return ReadStep::NeedMore { partial: true };
                            }
                            Err(_) => {
                                state.mark_dead();
                                return ReadStep::Dead;
                            }
                        }
                    }
                    let mut req = *req;
                    match scratch.get(buf.len()) {
                        Some(dst) => dst.copy_from_slice(buf),
                        None => req.pre_error = libc::ENOMEM,
                    }
                    self.reset();
                    return ReadStep::Request(req);
                }

                RxState::SkipPayload { req, remaining } => match Self::drain_skip(fd, remaining) {
                    Ok(true) if *remaining == 0 => {
                        let req = *req;
                        self.reset();
                        return ReadStep::Request(req);
                    }
                    Ok(true) => return ReadStep::NeedMore { partial: true },
                    Ok(false) | Err(_) => {
                        state.mark_dead();
                        return ReadStep::Dead;
                    }
                },
            }
        }
    }
}

struct ConnIo {
    rx: RxState,
    tx: SendQueue,
    rx_deadline: Option<Instant>,
    tx_deadline: Option<Instant>,
    armed_timer_deadline: Option<Instant>,
    rx_closed: bool,
}

impl ConnIo {
    fn new(max_send_queue_bytes: usize) -> Self {
        Self {
            rx: RxState::new(),
            tx: SendQueue::new(max_send_queue_bytes),
            rx_deadline: None,
            tx_deadline: None,
            armed_timer_deadline: None,
            rx_closed: false,
        }
    }

    #[inline]
    fn earliest_deadline(&self) -> Option<Instant> {
        match (self.rx_deadline, self.tx_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    #[inline]
    fn is_stalled(&self, now: Instant) -> bool {
        self.earliest_deadline().is_some_and(|d| now >= d)
    }

    fn ensure_stall_timer(&mut self, wheel: &TimerWheel, token: u64, now: Instant) {
        let Some(deadline) = self.earliest_deadline() else {
            return;
        };
        if self
            .armed_timer_deadline
            .is_some_and(|armed| armed <= deadline)
        {
            return;
        }
        let wait = deadline
            .saturating_duration_since(now)
            .max(Duration::from_millis(2));
        wheel.schedule(token, wait);
        self.armed_timer_deadline = Some(deadline);
    }
}

struct ConnEntry {
    slot_id: usize,
    generation: u64,
    name: String,
    fd: OwnedFd,
    state: TransmissionState,
    closing: AtomicBool,
    /// Starts at 1 (held by the active epoll registration). Each dispatched worker
    /// adds 1; `initiate_close` drops the registration's 1; reaching 0 frees the slot.
    refs: AtomicUsize,
    /// Lock-free single-owner dispatch arbitration between epoll and TimerWheel wakeups.
    dispatch_state: AtomicU8,
    /// Per-connection non-blocking I/O state (owned exclusively by the active dispatcher).
    io: Mutex<ConnIo>,
    /// A request that is waiting for tokens. The socket stays disarmed until it finishes.
    deferred: Mutex<Option<NbdDeferred>>,
}

struct NbdDeferred {
    req: ParsedRequest,
    payload: Vec<u8>,
    perf: Option<crate::perf::DeferredPerf>,
}

impl ConnEntry {
    #[inline]
    fn try_acquire(&self) -> bool {
        let mut cur = self.refs.load(Ordering::Acquire);
        loop {
            if cur == 0 || self.closing.load(Ordering::Acquire) {
                return false;
            }
            match self
                .refs
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(v) => cur = v,
            }
        }
    }

    fn initiate_close(self: &Arc<Self>, pool: &PoolShared, force_dead: bool) {
        if force_dead {
            self.state.mark_dead();
            // SAFETY: `self.fd` is an open socket fd owned by `ConnEntry`.
            unsafe { libc::shutdown(self.fd.as_raw_fd(), libc::SHUT_RDWR) };
        }
        if self
            .closing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            observe::debug(format_args!("connection closed export {}", self.name));
            observe::connection_closed();
            // SAFETY: `pool.epfd` and `self.fd` are valid open descriptors; `EPOLL_CTL_DEL` ignores event ptr.
            unsafe {
                libc::epoll_ctl(
                    pool.epfd,
                    libc::EPOLL_CTL_DEL,
                    self.fd.as_raw_fd(),
                    std::ptr::null_mut(),
                );
            }
            self.release(pool);
        }
    }

    fn release(self: &Arc<Self>, pool: &PoolShared) {
        if self.refs.fetch_sub(1, Ordering::AcqRel) == 1 {
            let taken = {
                let mut table = write_unpoison(&pool.table);
                let id = self.slot_id;
                let t = table.slots.get_mut(id).and_then(|slot| slot.entry.take());
                if t.is_some() {
                    table.free_ids.push(id);
                }
                t
            };
            drop(taken);
        }
    }
}

struct Slot {
    generation: u64,
    entry: Option<Arc<ConnEntry>>,
}

struct SlotTable {
    slots: Vec<Slot>,
    free_ids: Vec<usize>,
}

struct PoolShared {
    epfd: RawFd,
    eventfd: RawFd,
    stop: AtomicBool,
    table: RwLock<SlotTable>,
    /// Requests one worker runs on a connection before arming it again.
    conn_batch: usize,
    stall_timeout: Duration,
    max_send_queue_bytes: usize,
    wheel: TimerWheel,
}

impl Drop for PoolShared {
    fn drop(&mut self) {
        if self.eventfd >= 0 {
            // SAFETY: `self.eventfd` is exclusively owned by `PoolShared` and closed once on drop.
            unsafe { libc::close(self.eventfd) };
        }
        if self.epfd >= 0 {
            // SAFETY: `self.epfd` is exclusively owned by `PoolShared` and closed once on drop.
            unsafe { libc::close(self.epfd) };
        }
    }
}

pub struct WorkerPool {
    shared: Arc<PoolShared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl WorkerPool {
    pub fn start(num_threads: usize, conn_batch: usize) -> io::Result<Self> {
        Self::start_with_limits(
            num_threads,
            conn_batch,
            DEFAULT_STALL_TIMEOUT,
            DEFAULT_MAX_SEND_QUEUE_BYTES,
        )
    }

    pub(crate) fn start_with_limits(
        num_threads: usize,
        conn_batch: usize,
        stall_timeout: Duration,
        max_send_queue_bytes: usize,
    ) -> io::Result<Self> {
        let n = num_threads.max(1);
        // SAFETY: `epoll_create1` takes only integer flags.
        let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epfd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `eventfd` takes only integer init value and flags.
        let eventfd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if eventfd < 0 {
            let err = io::Error::last_os_error();
            // SAFETY: Closing `epfd` on init failure.
            unsafe { libc::close(epfd) };
            return Err(err);
        }

        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: POOL_WAKE_ID,
        };
        // SAFETY: `epfd` and `eventfd` are valid open fds and `&mut ev` is a valid `epoll_event`.
        if unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, eventfd, &mut ev) } < 0 {
            let err = io::Error::last_os_error();
            // SAFETY: Closing `eventfd` and `epfd` on init failure.
            unsafe {
                libc::close(eventfd);
                libc::close(epfd);
            }
            return Err(err);
        }
        let wheel = match TimerWheel::new() {
            Ok(wheel) => wheel,
            Err(err) => {
                // SAFETY: Closing `eventfd` and `epfd` on init failure.
                unsafe {
                    libc::close(eventfd);
                    libc::close(epfd);
                }
                return Err(err);
            }
        };
        let mut timer_ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: TIMER_ID,
        };
        // SAFETY: `epfd` and `wheel.fd()` are valid open fds and `&mut timer_ev` is a valid `epoll_event`.
        if unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, wheel.fd(), &mut timer_ev) } < 0 {
            let err = io::Error::last_os_error();
            drop(wheel);
            // SAFETY: Closing `eventfd` and `epfd` on init failure.
            unsafe {
                libc::close(eventfd);
                libc::close(epfd);
            }
            return Err(err);
        }

        let shared = Arc::new(PoolShared {
            epfd,
            eventfd,
            stop: AtomicBool::new(false),
            table: RwLock::new(SlotTable {
                slots: Vec::with_capacity(64),
                free_ids: Vec::with_capacity(64),
            }),
            conn_batch: conn_batch.max(1),
            stall_timeout: stall_timeout.max(Duration::from_millis(10)),
            max_send_queue_bytes: max_send_queue_bytes.max(1024),
            wheel,
        });

        let mut threads = Vec::with_capacity(n);
        for i in 0..n {
            let s = Arc::clone(&shared);
            let h = thread::Builder::new()
                .name(format!("cubestord-w{i}"))
                .spawn(move || pool_worker(i, s))?;
            threads.push(h);
        }

        Ok(Self {
            shared,
            threads: Mutex::new(threads),
        })
    }

    pub fn register(&self, stream: impl Into<OwnedFd>, neg: NegotiatedExport) -> io::Result<()> {
        if self.shared.stop.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "server is shutting down",
            ));
        }

        let fd: OwnedFd = stream.into();
        let raw_fd = fd.as_raw_fd();
        ensure_nonblocking(raw_fd)?;
        let export_name = neg.name.clone();
        let export_size = neg.size;

        let (slot_id, generation) = {
            let mut table = write_unpoison(&self.shared.table);
            if self.shared.stop.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "server is shutting down",
                ));
            }
            let id = match table.free_ids.pop() {
                Some(id) => id,
                None => {
                    let id = table.slots.len();
                    table.slots.push(Slot {
                        generation: 0,
                        entry: None,
                    });
                    id
                }
            };
            let slot = &mut table.slots[id];
            slot.generation = slot.generation.wrapping_add(1);
            if slot.generation == 0 {
                slot.generation = 1;
            }
            let generation = slot.generation;
            slot.entry = Some(Arc::new(ConnEntry {
                slot_id: id,
                generation,
                name: neg.name.clone(),
                fd,
                state: TransmissionState::new(neg),
                closing: AtomicBool::new(false),
                refs: AtomicUsize::new(1),
                dispatch_state: AtomicU8::new(0),
                io: Mutex::new(ConnIo::new(self.shared.max_send_queue_bytes)),
                deferred: Mutex::new(None),
            }));
            (id, generation)
        };

        let mut ev = libc::epoll_event {
            events: (libc::EPOLLIN | libc::EPOLLONESHOT) as u32,
            u64: event_token(slot_id, generation),
        };
        // SAFETY: `self.shared.epfd` and `raw_fd` are valid open fds and `&mut ev` is valid.
        if unsafe { libc::epoll_ctl(self.shared.epfd, libc::EPOLL_CTL_ADD, raw_fd, &mut ev) } < 0 {
            let err = io::Error::last_os_error();
            let taken = {
                let mut table = write_unpoison(&self.shared.table);
                let t = table.slots[slot_id].entry.take();
                table.free_ids.push(slot_id);
                t
            };
            drop(taken);
            return Err(err);
        }
        if self.shared.stop.load(Ordering::Acquire) {
            let taken = {
                let mut table = write_unpoison(&self.shared.table);
                if slot_id < table.slots.len() && table.slots[slot_id].generation == generation {
                    let t = table.slots[slot_id].entry.take();
                    table.free_ids.push(slot_id);
                    t
                } else {
                    None
                }
            };
            if let Some(entry) = taken {
                // SAFETY: `self.shared.epfd` and `entry.fd` are valid open descriptors.
                unsafe {
                    libc::epoll_ctl(
                        self.shared.epfd,
                        libc::EPOLL_CTL_DEL,
                        entry.fd.as_raw_fd(),
                        std::ptr::null_mut(),
                    );
                }
                drop(entry);
            }
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "server is shutting down",
            ));
        }
        observe::connection_accepted();
        observe::debug(format_args!(
            "connection ready export {export_name} size {export_size}"
        ));
        Ok(())
    }

    pub fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::Release);
        let active: Vec<Arc<ConnEntry>> = {
            let table = read_unpoison(&self.shared.table);
            table.slots.iter().filter_map(|s| s.entry.clone()).collect()
        };
        for entry in &active {
            entry.initiate_close(&self.shared, true);
        }
        drop(active);

        let one: u64 = 1;
        // SAFETY: `self.shared.eventfd` is open and `&one` points to an 8-byte `u64`.
        unsafe {
            libc::write(
                self.shared.eventfd,
                &one as *const u64 as *const libc::c_void,
                std::mem::size_of::<u64>(),
            );
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut threads = lock_unpoison(&self.threads);
            threads.drain(..).collect()
        };
        for h in handles {
            let _ = h.join();
        }

        let leftover: Vec<Arc<ConnEntry>> = {
            let mut table = write_unpoison(&self.shared.table);
            table.free_ids.clear();
            table.slots.drain(..).filter_map(|s| s.entry).collect()
        };
        drop(leftover);
    }

    #[cfg(test)]
    fn active_slots(&self) -> usize {
        let table = read_unpoison(&self.shared.table);
        table.slots.iter().filter(|s| s.entry.is_some()).count()
    }

    #[cfg(test)]
    fn slot_capacity(&self) -> usize {
        read_unpoison(&self.shared.table).slots.len()
    }
}

#[inline]
fn rearm_fd(
    epfd: RawFd,
    fd: RawFd,
    slot_id: usize,
    generation: u64,
    want_read: bool,
    want_write: bool,
) -> bool {
    let mut events = libc::EPOLLONESHOT as u32;
    if want_read {
        events |= libc::EPOLLIN as u32;
    }
    if want_write {
        events |= libc::EPOLLOUT as u32;
    }
    let mut ev = libc::epoll_event {
        events,
        u64: event_token(slot_id, generation),
    };
    // SAFETY: `epfd` and `fd` are open descriptors and `&mut ev` is a valid `epoll_event`.
    unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_MOD, fd, &mut ev) == 0 }
}

/// A worker only needs the current request. Never copy an old payload when
/// growing, and release oversized allocations at the end of a batch.
struct Scratch(AlignedBuf);

impl Scratch {
    fn get(&mut self, len: usize) -> Option<&mut [u8]> {
        if len > self.0.capacity() {
            self.0 = AlignedBuf::try_new(len.max(SCRATCH_INITIAL_CAP))?;
        } else if len > self.0.len() {
            self.0.resize(len, 0);
        }
        Some(&mut self.0[..len])
    }

    fn trim(&mut self) {
        if self.0.capacity() > SCRATCH_SHRINK_THRESHOLD {
            self.0 = AlignedBuf::empty();
        }
    }
}

impl ConnEntry {
    #[inline]
    fn claim_dispatch(&self, flag: u8) -> bool {
        let prev = self.dispatch_state.fetch_or(flag, Ordering::AcqRel);
        if (prev & DISP_ACTIVE) != 0 {
            return false;
        }
        let mut cur = prev | flag;
        loop {
            if (cur & DISP_ACTIVE) != 0 {
                return false;
            }
            match self.dispatch_state.compare_exchange_weak(
                cur,
                cur | DISP_ACTIVE,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(next) => cur = next,
            }
        }
    }
}

fn dispatch_slot(
    shared: &PoolShared,
    token: u64,
    scratch: &mut Scratch,
    extents_buf: &mut Vec<Extent>,
    from_timer: bool,
) {
    let (slot_id, event_gen) = split_token(token);
    let entry = {
        let table = read_unpoison(&shared.table);
        let Some(slot) = table.slots.get(slot_id) else {
            return;
        };
        if (slot.generation as u32) as u64 != event_gen {
            return;
        }
        let Some(e) = slot.entry.as_ref() else {
            return;
        };
        if e.generation != slot.generation || !e.try_acquire() {
            return;
        }
        Arc::clone(e)
    };

    let wake_flag = if from_timer { DISP_TIMER } else { DISP_EPOLL };
    if !entry.claim_dispatch(wake_flag) {
        entry.release(shared);
        return;
    }

    let _defer = DeferGuard::enter();
    let raw_fd = entry.fd.as_raw_fd();
    let conn_token = event_token(entry.slot_id, entry.generation);
    let batch = shared.conn_batch.max(1);
    let mut epoll_disarmed = false;

    loop {
        let flags = entry
            .dispatch_state
            .fetch_and(DISP_ACTIVE, Ordering::AcqRel);
        let had_epoll = (flags & DISP_EPOLL) != 0;
        let had_timer = (flags & DISP_TIMER) != 0;

        if had_epoll {
            epoll_disarmed = true;
        }

        if entry.closing.load(Ordering::Acquire) || shared.stop.load(Ordering::Acquire) {
            entry
                .dispatch_state
                .fetch_and(!DISP_ACTIVE, Ordering::AcqRel);
            break;
        }

        let mut fatal = false;
        let mut client_done = false;
        let mut parked = false;

        let mut io = lock_unpoison(&entry.io);
        let now = Instant::now();

        if had_timer {
            // TimerWheel::expire may pop a timer up to 1ms early, so always clear the
            // armed marker here; ensure_stall_timer will reschedule if still needed.
            io.armed_timer_deadline = None;
            if io.is_stalled(now) {
                observe::warn(format_args!(
                    "nbd connection stalled export {} (rx_stall={}, tx_queued={})",
                    entry.name,
                    io.rx_deadline.is_some_and(|d| now >= d),
                    io.tx.queued_bytes,
                ));
                fatal = true;
            } else {
                let pending = lock_unpoison(&entry.deferred).take();
                if let Some(pending) = pending {
                    // Parked connections were left disarmed on epoll.
                    epoll_disarmed = true;
                    match run_deferred(shared, &entry, &mut io.tx, pending, scratch, extents_buf) {
                        DeferredOutcome::Parked => parked = true,
                        DeferredOutcome::Dead => fatal = true,
                        DeferredOutcome::Done => {
                            if !io.tx.is_empty() && io.tx_deadline.is_none() {
                                io.tx_deadline = Some(Instant::now() + shared.stall_timeout);
                            }
                        }
                    }
                }
            }
        }

        // Flush any queued replies first whenever epoll woke us (or a deferred op completed).
        if !fatal && !parked && epoll_disarmed && !io.tx.is_empty() {
            match io.tx.flush(raw_fd) {
                Ok(flushed) => {
                    if io.tx.is_empty() {
                        io.tx_deadline = None;
                    } else if flushed > 0 {
                        io.tx_deadline = Some(Instant::now() + shared.stall_timeout);
                    }
                }
                Err(err) => {
                    observe::warn(format_args!(
                        "nbd send flush failed export {} errno {}",
                        entry.name,
                        err.raw_os_error().unwrap_or(0)
                    ));
                    fatal = true;
                }
            }
        }

        // Read & execute up to `batch` complete frames non-blockingly.
        if !fatal && !parked && epoll_disarmed && !io.rx_closed {
            let mut processed = 0usize;
            while processed < batch {
                let mut perf_req = crate::perf::begin_request(crate::perf::OpKind::Other);
                let step = {
                    let _proto = crate::perf::enter_stage(crate::perf::Stage::Proto);
                    io.rx.step(raw_fd, &entry.state, scratch)
                };
                match step {
                    ReadStep::Request(req) => {
                        io.rx_deadline = None;
                        perf_req.set_op(crate::perf::op_from_nbd(req.cmd));
                        match run_request(
                            shared,
                            &entry,
                            &mut io.tx,
                            &req,
                            &mut scratch.0,
                            extents_buf,
                            &mut perf_req,
                        ) {
                            DeferredOutcome::Parked => {
                                parked = true;
                                break;
                            }
                            DeferredOutcome::Dead => {
                                perf_req.cancel();
                                fatal = true;
                                break;
                            }
                            DeferredOutcome::Done => {
                                perf_req.finish();
                                if !io.tx.is_empty() && io.tx_deadline.is_none() {
                                    io.tx_deadline = Some(Instant::now() + shared.stall_timeout);
                                }
                                processed += 1;
                            }
                        }
                    }
                    ReadStep::NeedMore { partial } => {
                        perf_req.cancel();
                        if partial {
                            if io.rx_deadline.is_none() {
                                io.rx_deadline = Some(Instant::now() + shared.stall_timeout);
                            }
                        } else {
                            io.rx_deadline = None;
                        }
                        break;
                    }
                    ReadStep::ClientDone => {
                        perf_req.cancel();
                        io.rx_deadline = None;
                        io.rx_closed = true;
                        break;
                    }
                    ReadStep::Dead => {
                        perf_req.cancel();
                        fatal = true;
                        break;
                    }
                }
            }
        }

        if !fatal && io.rx_closed && io.tx.is_empty() {
            client_done = true;
        }

        if !fatal && !client_done && !parked {
            let now = Instant::now();
            if io.is_stalled(now) {
                fatal = true;
            } else {
                io.ensure_stall_timer(&shared.wheel, conn_token, now);
            }
        }

        let want_read = !io.rx_closed;
        let want_write = !io.tx.is_empty();
        drop(io);

        if client_done {
            entry.initiate_close(shared, false);
            entry
                .dispatch_state
                .fetch_and(!DISP_ACTIVE, Ordering::AcqRel);
            break;
        }
        if fatal {
            entry.initiate_close(shared, true);
            entry
                .dispatch_state
                .fetch_and(!DISP_ACTIVE, Ordering::AcqRel);
            break;
        }

        if !parked && epoll_disarmed {
            if !entry.closing.load(Ordering::Acquire) && !shared.stop.load(Ordering::Acquire) {
                if !rearm_fd(
                    shared.epfd,
                    raw_fd,
                    entry.slot_id,
                    entry.generation,
                    want_read,
                    want_write,
                ) {
                    observe::warn(format_args!("rearm failed export {}", entry.name));
                    entry.initiate_close(shared, true);
                    entry
                        .dispatch_state
                        .fetch_and(!DISP_ACTIVE, Ordering::AcqRel);
                    break;
                }
            }
            epoll_disarmed = false;
        }

        // Release DISP_ACTIVE only if no new epoll/timer wakeup arrived while we were active.
        if entry
            .dispatch_state
            .compare_exchange(DISP_ACTIVE, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            break;
        }
    }

    scratch.trim();

    entry.release(shared);
    drop(entry);
}

enum DeferredOutcome {
    Done,
    Dead,
    Parked,
}

fn write_payload(req: &ParsedRequest, scratch: &[u8]) -> Vec<u8> {
    if req.cmd != NBD_CMD_WRITE || req.pre_error != 0 {
        return Vec::new();
    }
    let n = (req.count as usize).min(scratch.len());
    scratch[..n].to_vec()
}

fn run_request(
    shared: &PoolShared,
    entry: &ConnEntry,
    tx: &mut SendQueue,
    req: &ParsedRequest,
    scratch: &mut [u8],
    extents_buf: &mut Vec<Extent>,
    perf_req: &mut crate::perf::RequestGuard,
) -> DeferredOutcome {
    let mut writer = NonBlockingWriter {
        fd: entry.fd.as_raw_fd(),
        queue: tx,
    };
    let shutting_down = shared.stop.load(Ordering::Acquire);
    match finish_request(
        &entry.state,
        &mut writer,
        req,
        scratch,
        extents_buf,
        shutting_down,
    ) {
        FinishStatus::Wait(wait) => {
            let payload = write_payload(req, scratch);
            let perf = perf_req.suspend_for_throttle();
            *lock_unpoison(&entry.deferred) = Some(NbdDeferred {
                req: *req,
                payload,
                perf,
            });
            shared
                .wheel
                .schedule(event_token(entry.slot_id, entry.generation), wait);
            DeferredOutcome::Parked
        }
        FinishStatus::Done(true) => DeferredOutcome::Dead,
        FinishStatus::Done(false) => DeferredOutcome::Done,
    }
}

fn run_deferred(
    shared: &PoolShared,
    entry: &ConnEntry,
    tx: &mut SendQueue,
    mut pending: NbdDeferred,
    scratch: &mut Scratch,
    extents_buf: &mut Vec<Extent>,
) -> DeferredOutcome {
    let mut perf_req =
        crate::perf::resume_request(crate::perf::op_from_nbd(pending.req.cmd), pending.perf);
    if matches!(pending.req.cmd, NBD_CMD_READ | NBD_CMD_WRITE) {
        match scratch.get(pending.req.count as usize) {
            Some(buf) if pending.req.cmd == NBD_CMD_WRITE => buf.copy_from_slice(&pending.payload),
            Some(_) => {}
            None => pending.req.pre_error = libc::ENOMEM,
        }
    }
    let outcome = run_request(
        shared,
        entry,
        tx,
        &pending.req,
        &mut scratch.0,
        extents_buf,
        &mut perf_req,
    );
    match outcome {
        DeferredOutcome::Done => perf_req.finish(),
        DeferredOutcome::Dead => perf_req.cancel(),
        DeferredOutcome::Parked => {}
    }
    outcome
}

fn pool_worker(worker_id: usize, shared: Arc<PoolShared>) {
    let _perf_worker = crate::perf::register_worker(format!("nbd-w{worker_id}"));
    let mut scratch = Scratch(AlignedBuf::empty());
    let mut extents_buf = Vec::with_capacity(64);
    let mut event = libc::epoll_event { events: 0, u64: 0 };

    loop {
        // SAFETY: `shared.epfd` is open for the pool lifetime and `&mut event` is valid for 1 event.
        let n = unsafe { libc::epoll_wait(shared.epfd, &mut event, 1, -1) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if n == 0 {
            continue;
        }
        let mut stopping = false;
        if event.u64 == POOL_WAKE_ID {
            let mut val: u64 = 0;
            // SAFETY: `shared.eventfd` is open and `&mut val` is an 8-byte `u64` buffer.
            unsafe {
                libc::read(
                    shared.eventfd,
                    &mut val as *mut u64 as *mut libc::c_void,
                    std::mem::size_of::<u64>(),
                );
            }
            if shared.stop.load(Ordering::Acquire) {
                stopping = true;
            }
        } else if event.u64 == TIMER_ID {
            for token in shared.wheel.expire() {
                dispatch_slot(&shared, token, &mut scratch, &mut extents_buf, true);
            }
        } else {
            dispatch_slot(&shared, event.u64, &mut scratch, &mut extents_buf, false);
        }
        if stopping {
            let one: u64 = 1;
            // SAFETY: Re-signaling `shared.eventfd` with an 8-byte `u64` wakes remaining workers.
            unsafe {
                libc::write(
                    shared.eventfd,
                    &one as *const u64 as *const libc::c_void,
                    std::mem::size_of::<u64>(),
                );
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::local::{self, LocalBackend};
    use crate::core::Backend;
    use crate::frontend::nbd::protocol::{read_request_into, NBD_REQUEST_MAGIC};
    use crate::io_util::DIRECT_IO_ALIGN;

    #[test]
    fn aligned_scratch_grows_reuses_and_releases_oversized_batches() {
        let mut scratch = Scratch(AlignedBuf::empty());
        let first = scratch.get(512).unwrap().as_ptr();
        assert_eq!(first as usize % DIRECT_IO_ALIGN, 0);
        assert_eq!(scratch.get(SCRATCH_INITIAL_CAP).unwrap().as_ptr(), first);
        let large = scratch.get(SCRATCH_SHRINK_THRESHOLD).unwrap().as_ptr();
        scratch.trim();
        assert_eq!(scratch.get(4096).unwrap().as_ptr(), large);
        let buf = scratch.get(SCRATCH_SHRINK_THRESHOLD + 1).unwrap();
        assert_eq!(buf.as_ptr() as usize % DIRECT_IO_ALIGN, 0);
        scratch.trim();
        assert!(scratch.0.capacity() <= SCRATCH_INITIAL_CAP);
        assert_eq!(
            scratch.get(4096).unwrap().as_ptr() as usize % DIRECT_IO_ALIGN,
            0
        );
    }

    #[test]
    fn failed_scratch_allocation_drains_only_the_rejected_write() {
        let dir = std::env::temp_dir().join(format!("cubestor-nbd-scratch-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        local::create(&dir, "vol", 8192, 0, 4096).unwrap();
        let backend = LocalBackend::open(&dir, false).unwrap();
        let state = TransmissionState::new(NegotiatedExport {
            name: "vol".into(),
            session: backend.open("vol", false).unwrap(),
            size: 8192,
            eflags: 0,
            structured_replies: false,
            meta_context_base_allocation: false,
            max_io_size: None,
        });
        let mut header = [0; 28];
        header[..4].copy_from_slice(&NBD_REQUEST_MAGIC.to_be_bytes());
        header[6..8].copy_from_slice(&NBD_CMD_WRITE.to_be_bytes());
        header[24..].copy_from_slice(&4096u32.to_be_bytes());
        let wire = [&header[..], &[1; 4096], &header, &[2; 4096]].concat();
        let mut reader = &wire[..];
        let (_, failed) = read_request_into(&state, &mut reader, |_| None);
        assert_eq!(failed.unwrap().pre_error, libc::ENOMEM);
        let mut scratch = Scratch(AlignedBuf::empty());
        let (_, next) = read_request_into(&state, &mut reader, |n| scratch.get(n));
        assert_eq!(next.unwrap().pre_error, 0);
        assert_eq!(&scratch.0[..4096], &[2; 4096]);
        assert!(reader.is_empty());
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn test_temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cubestor-nbd-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn open_neg(backend: &LocalBackend, name: &str, size: u64) -> NegotiatedExport {
        NegotiatedExport {
            name: name.to_string(),
            session: backend.open(name, false).unwrap(),
            size,
            eflags: 0,
            structured_replies: false,
            meta_context_base_allocation: false,
            max_io_size: None,
        }
    }

    fn encode_req(cmd: u16, cookie: u64, offset: u64, len: u32) -> [u8; 28] {
        let mut req = [0u8; 28];
        req[0..4].copy_from_slice(&NBD_REQUEST_MAGIC.to_be_bytes());
        req[6..8].copy_from_slice(&cmd.to_be_bytes());
        req[8..16].copy_from_slice(&cookie.to_be_bytes());
        req[16..24].copy_from_slice(&offset.to_be_bytes());
        req[24..28].copy_from_slice(&len.to_be_bytes());
        req
    }

    fn recv_simple_reply(stream: &mut impl std::io::Read) -> (u32, u64) {
        use crate::frontend::nbd::protocol::NBD_SIMPLE_REPLY_MAGIC;
        let mut rep = [0u8; 16];
        stream.read_exact(&mut rep).unwrap();
        assert_eq!(
            u32::from_be_bytes(rep[0..4].try_into().unwrap()),
            NBD_SIMPLE_REPLY_MAGIC
        );
        (
            u32::from_be_bytes(rep[4..8].try_into().unwrap()),
            u64::from_be_bytes(rep[8..16].try_into().unwrap()),
        )
    }

    fn shrink_socket_buffers(fd: RawFd, bytes: i32) {
        // SAFETY: `fd` is a valid socket fd and `&bytes` is a valid `c_int`.
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &bytes as *const i32 as *const libc::c_void,
                std::mem::size_of::<i32>() as libc::socklen_t,
            );
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                &bytes as *const i32 as *const libc::c_void,
                std::mem::size_of::<i32>() as libc::socklen_t,
            );
        }
    }

    fn wait_for_peer_close(fd: RawFd, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let ms = deadline.saturating_duration_since(now).as_millis().min(50) as i32;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                revents: 0,
            };
            // SAFETY: `&mut pfd` is a valid single-element `pollfd`.
            let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
            if rc <= 0 {
                continue;
            }
            if (pfd.revents & (libc::POLLHUP | libc::POLLERR)) != 0 {
                return true;
            }
            if (pfd.revents & libc::POLLIN) != 0 {
                let mut byte = [0u8; 1];
                // SAFETY: `fd` is open and `byte` is a valid 1-byte buffer.
                let n = unsafe {
                    libc::recv(
                        fd,
                        byte.as_mut_ptr().cast(),
                        1,
                        libc::MSG_PEEK | libc::MSG_DONTWAIT,
                    )
                };
                if n == 0 {
                    return true;
                }
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::WouldBlock
                        && err.kind() != io::ErrorKind::Interrupted
                    {
                        return true;
                    }
                }
                // Drain unread reply bytes if peer was closed with unread data in rcvbuf.
                let mut drain = [0u8; 4096];
                // SAFETY: `fd` is open and `drain` is valid.
                let _ = unsafe {
                    libc::recv(
                        fd,
                        drain.as_mut_ptr().cast(),
                        drain.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
            }
        }
    }

    fn wait_active_slots_eq(pool: &WorkerPool, expected: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pool.active_slots() == expected {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        pool.active_slots() == expected
    }

    #[test]
    fn stalled_half_frame_clients_exceeding_workers_do_not_block_healthy_io() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;
        use std::sync::{mpsc, Barrier};

        let dir = test_temp_dir("stalled-isolation");
        let vol_size = 512 * 1024u64;
        local::create(&dir, "vol", vol_size, 0, 4096).unwrap();
        let backend = LocalBackend::open(&dir, false).unwrap();

        let workers = 2usize;
        let stalled_count = workers * 3; // 6 stalled clients > 2 worker threads
        let pool = Arc::new(
            WorkerPool::start_with_limits(workers, 4, Duration::from_secs(30), 256 * 1024).unwrap(),
        );

        let barrier = Arc::new(Barrier::new(stalled_count + 1));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let mut stalled_handles = Vec::with_capacity(stalled_count);

        for i in 0..stalled_count {
            let (server_end, mut client_end) = UnixStream::pair().unwrap();
            pool.register(server_end, open_neg(&backend, "vol", vol_size))
                .unwrap();
            let b = Arc::clone(&barrier);
            let rx = Arc::clone(&release_rx);
            stalled_handles.push(thread::spawn(move || {
                if i % 2 == 0 {
                    // Half 28-byte request header
                    let hdr = encode_req(NBD_CMD_READ, i as u64, 0, 4096);
                    client_end.write_all(&hdr[..13]).unwrap();
                } else {
                    // Complete write header + half of 4096-byte write payload
                    let hdr = encode_req(NBD_CMD_WRITE, i as u64, 0, 4096);
                    client_end.write_all(&hdr).unwrap();
                    client_end.write_all(&[0x55u8; 1024]).unwrap();
                }
                b.wait();
                let _ = lock_unpoison(&rx).recv_timeout(Duration::from_secs(5));
                drop(client_end);
            }));
        }

        // Wait until all 6 stalled clients have sent their partial frames.
        barrier.wait();

        // Healthy client must complete 32 write+read round-trips well within explicit timeout.
        let (healthy_srv, mut healthy_cli) = UnixStream::pair().unwrap();
        healthy_cli
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        healthy_cli
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        pool.register(healthy_srv, open_neg(&backend, "vol", vol_size))
            .unwrap();

        let (done_tx, done_rx) = mpsc::channel();
        let healthy_handle = thread::spawn(move || {
            for i in 0..32u64 {
                let off = i * 4096;
                let pattern = vec![(i as u8).wrapping_mul(29).wrapping_add(7); 4096];
                let wreq = encode_req(NBD_CMD_WRITE, 100 + i, off, 4096);
                healthy_cli.write_all(&wreq).unwrap();
                healthy_cli.write_all(&pattern).unwrap();
                assert_eq!(recv_simple_reply(&mut healthy_cli), (0, 100 + i));

                let rreq = encode_req(NBD_CMD_READ, 200 + i, off, 4096);
                healthy_cli.write_all(&rreq).unwrap();
                assert_eq!(recv_simple_reply(&mut healthy_cli), (0, 200 + i));
                let mut got = vec![0u8; 4096];
                healthy_cli.read_exact(&mut got).unwrap();
                assert_eq!(got, pattern);
            }
            done_tx.send(()).unwrap();
        });

        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("healthy NBD client must not be blocked by stalled half-frame clients");
        healthy_handle.join().unwrap();

        drop(release_tx);
        for h in stalled_handles {
            h.join().unwrap();
        }
        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fragmented_reads_and_partial_writes_preserve_data_integrity() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;
        use std::sync::mpsc;

        let dir = test_temp_dir("frag-integrity");
        let vol_size = 1024 * 1024u64;
        local::create(&dir, "vol", vol_size, 0, 4096).unwrap();
        let backend = LocalBackend::open(&dir, false).unwrap();

        let pool =
            WorkerPool::start_with_limits(2, 4, Duration::from_secs(10), 4 * 1024 * 1024).unwrap();
        let (server_end, mut client_end) = UnixStream::pair().unwrap();
        // Force partial non-blocking writes on the server side so SendQueue + EPOLLOUT is exercised.
        shrink_socket_buffers(server_end.as_raw_fd(), 4096);
        shrink_socket_buffers(client_end.as_raw_fd(), 4096);
        client_end
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client_end
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let mut neg = open_neg(&backend, "vol", vol_size);
        neg.max_io_size = Some(64 * 1024);
        pool.register(server_end, neg).unwrap();

        // 1. Send a fragmented 16 KiB write (header split in 1/3/7/17B, payload in 53B chunks).
        let payload_a: Vec<u8> = (0..16384usize)
            .map(|i| ((i * 13 + 5) & 0xff) as u8)
            .collect();
        let whdr = encode_req(NBD_CMD_WRITE, 1, 0, payload_a.len() as u32);
        for chunk in [&whdr[0..1], &whdr[1..4], &whdr[4..11], &whdr[11..28]] {
            client_end.write_all(chunk).unwrap();
            thread::yield_now();
        }
        for chunk in payload_a.chunks(53) {
            client_end.write_all(chunk).unwrap();
            thread::yield_now();
        }
        assert_eq!(recv_simple_reply(&mut client_end), (0, 1));

        // 2. Send an invalid oversized write (> 64 KiB max_io_size) fragmented to exercise SkipPayload.
        let bad_len = 80 * 1024u32;
        let bad_hdr = encode_req(NBD_CMD_WRITE, 2, 0, bad_len);
        client_end.write_all(&bad_hdr[..10]).unwrap();
        thread::yield_now();
        client_end.write_all(&bad_hdr[10..]).unwrap();
        let junk = vec![0x99u8; 4096];
        for _ in 0..(bad_len as usize / junk.len()) {
            client_end.write_all(&junk).unwrap();
            thread::yield_now();
        }
        assert_eq!(recv_simple_reply(&mut client_end), (libc::EINVAL as u32, 2));

        // 3. Write 4 distinct 64 KiB blocks, then pipeline all 4 64 KiB reads before reading
        //    any reply so the server must buffer remainders in SendQueue and drain via EPOLLOUT.
        let mut expected_blocks = Vec::new();
        for blk in 0..4u64 {
            let data: Vec<u8> = (0..65536usize)
                .map(|i| ((i as u64 + blk * 31) % 251) as u8)
                .collect();
            let req = encode_req(NBD_CMD_WRITE, 10 + blk, blk * 65536, 65536);
            client_end.write_all(&req).unwrap();
            client_end.write_all(&data).unwrap();
            assert_eq!(recv_simple_reply(&mut client_end), (0, 10 + blk));
            expected_blocks.push(data);
        }

        let mut reader_end = client_end.try_clone().unwrap();
        let (tx_done, rx_done) = mpsc::channel();
        let writer_thread = thread::spawn(move || {
            for blk in 0..4u64 {
                let req = encode_req(NBD_CMD_READ, 100 + blk, blk * 65536, 65536);
                client_end.write_all(&req).unwrap();
            }
            tx_done.send(()).unwrap();
        });

        rx_done
            .recv_timeout(Duration::from_secs(3))
            .expect("pipelined read requests should send without deadlock");
        writer_thread.join().unwrap();

        for (blk, expected) in expected_blocks.iter().enumerate() {
            assert_eq!(recv_simple_reply(&mut reader_end), (0, 100 + blk as u64));
            let mut got = vec![0u8; 65536];
            reader_end.read_exact(&mut got).unwrap();
            assert_eq!(&got, expected, "mismatch on pipelined read block {blk}");
        }

        drop(reader_end);
        assert!(wait_active_slots_eq(&pool, 0, Duration::from_secs(2)));
        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stall_timeout_closes_half_frame_and_unflushed_tx_without_leaks() {
        use std::os::unix::net::UnixStream;

        let dir = test_temp_dir("stall-timeout");
        let vol_size = 512 * 1024u64;
        local::create(&dir, "vol", vol_size, 0, 4096).unwrap();
        let backend = LocalBackend::open(&dir, false).unwrap();

        let pool = WorkerPool::start_with_limits(2, 4, Duration::from_millis(120), 2 * 1024 * 1024)
            .unwrap();

        // 1. Half-header RX stall + half-payload RX stall.
        let (srv1, mut cli1) = UnixStream::pair().unwrap();
        let (srv2, mut cli2) = UnixStream::pair().unwrap();
        pool.register(srv1, open_neg(&backend, "vol", vol_size))
            .unwrap();
        pool.register(srv2, open_neg(&backend, "vol", vol_size))
            .unwrap();

        cli1.write_all(&encode_req(NBD_CMD_READ, 1, 0, 4096)[..12])
            .unwrap();
        cli2.write_all(&encode_req(NBD_CMD_WRITE, 2, 0, 4096))
            .unwrap();
        cli2.write_all(&[0x33u8; 128]).unwrap();

        assert!(
            wait_for_peer_close(cli1.as_raw_fd(), Duration::from_secs(2)),
            "half-header stalled connection was not closed on stall timeout"
        );
        assert!(
            wait_for_peer_close(cli2.as_raw_fd(), Duration::from_secs(2)),
            "half-payload stalled connection was not closed on stall timeout"
        );
        drop(cli1);
        drop(cli2);
        assert!(
            wait_active_slots_eq(&pool, 0, Duration::from_secs(2)),
            "RX-stalled slots were not reclaimed"
        );
        let peak_slots = pool.slot_capacity();
        assert_eq!(peak_slots, 2);

        // 2. Unflushed TX stall: client stops reading after requesting large replies.
        let (srv3, mut cli3) = UnixStream::pair().unwrap();
        shrink_socket_buffers(srv3.as_raw_fd(), 4096);
        shrink_socket_buffers(cli3.as_raw_fd(), 4096);
        pool.register(srv3, open_neg(&backend, "vol", vol_size))
            .unwrap();
        // Send 2 x 64 KiB read requests (> small kernel socket buffer) and never read.
        cli3.write_all(&encode_req(NBD_CMD_READ, 3, 0, 65536))
            .unwrap();
        cli3.write_all(&encode_req(NBD_CMD_READ, 4, 65536, 65536))
            .unwrap();

        assert!(
            wait_active_slots_eq(&pool, 0, Duration::from_secs(2)),
            "TX-stalled connection was not closed and reclaimed on stall timeout"
        );
        assert!(
            wait_for_peer_close(cli3.as_raw_fd(), Duration::from_secs(2)),
            "TX-stalled peer did not observe close"
        );
        drop(cli3);

        // Reclaimed slot was reused without growing the slot table or leaking ConnEntry/OwnedFd.
        assert_eq!(pool.slot_capacity(), peak_slots);
        assert_eq!(pool.active_slots(), 0);

        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_queue_overflow_closes_connection_cleanly_without_leaks() {
        use std::os::unix::net::UnixStream;

        let dir = test_temp_dir("tx-overflow");
        let vol_size = 512 * 1024u64;
        local::create(&dir, "vol", vol_size, 0, 4096).unwrap();
        let backend = LocalBackend::open(&dir, false).unwrap();

        // Long stall timeout (30s) + small send queue cap (32 KiB) proves closure is due to overflow.
        let pool = WorkerPool::start_with_limits(2, 4, Duration::from_secs(30), 32 * 1024).unwrap();

        // Run 4 sequential overflow cycles and verify slot reuse + clean closure each time.
        for cycle in 0..4u64 {
            let (srv, mut cli) = UnixStream::pair().unwrap();
            shrink_socket_buffers(srv.as_raw_fd(), 4096);
            shrink_socket_buffers(cli.as_raw_fd(), 4096);
            pool.register(srv, open_neg(&backend, "vol", vol_size))
                .unwrap();

            // Pipeline 8 x 64 KiB reads without reading replies -> guaranteed SendQueue overflow.
            for i in 0..8u64 {
                let _ = cli.write_all(&encode_req(NBD_CMD_READ, cycle * 16 + i, 0, 65536));
            }

            assert!(
                wait_active_slots_eq(&pool, 0, Duration::from_secs(2)),
                "overflowed send-queue connection was not closed and reclaimed (cycle {cycle})"
            );
            assert!(
                wait_for_peer_close(cli.as_raw_fd(), Duration::from_secs(2)),
                "overflowed peer did not observe close (cycle {cycle})"
            );
            drop(cli);
        }

        // All 4 overflowed connections reused slot 0 with zero leaked slots or OwnedFds.
        assert_eq!(pool.slot_capacity(), 1);
        assert_eq!(pool.active_slots(), 0);

        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
