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

//! Shared non-blocking socket I/O helpers, bounded per-connection `EPOLLOUT`
//! send queue, and progress-deadline stall tracking for NBD and NVMe/TCP pools.

use std::collections::VecDeque;
use std::io::{self, IoSlice};
use std::os::fd::RawFd;
use std::sync::Mutex;
use std::time::Duration;

use crate::io_util::lock_unpoison;

/// Default maximum time a connection may remain stalled mid-frame or with
/// undrained outbound bytes without making progress.
pub(crate) const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Default per-connection cap on queued outbound bytes waiting for `EPOLLOUT`.
pub(crate) const DEFAULT_SEND_QUEUE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Coalescing slack matching `TimerWheel::expire()`.
const TIMER_EXPIRE_SLACK_NS: u64 = 1_000_000;

/// Maximum `iovec` entries passed to a single `sendmsg(2)` call.
const MAX_SEND_IOV: usize = 16;

#[derive(Debug, Clone, Copy)]
pub(crate) struct PoolLimits {
    pub(crate) stall_timeout: Duration,
    pub(crate) max_send_queue_bytes: usize,
}

impl Default for PoolLimits {
    fn default() -> Self {
        Self {
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            max_send_queue_bytes: DEFAULT_SEND_QUEUE_MAX_BYTES,
        }
    }
}

/// Set `O_NONBLOCK` on an open socket file descriptor.
pub(crate) fn set_nonblocking(fd: RawFd) -> io::Result<()> {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecvOutcome {
    Read(usize),
    WouldBlock,
    Eof,
}

/// Non-blocking `recv(2)` with `MSG_DONTWAIT | MSG_NOSIGNAL` and `EINTR` retry.
#[inline]
pub(crate) fn try_recv(fd: RawFd, buf: &mut [u8]) -> io::Result<RecvOutcome> {
    if buf.is_empty() {
        return Ok(RecvOutcome::Read(0));
    }
    loop {
        // SAFETY: `buf` is a valid mutable byte slice; kernel validates `fd`.
        let rc = unsafe {
            libc::recv(
                fd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if rc > 0 {
            return Ok(RecvOutcome::Read(rc as usize));
        }
        if rc == 0 {
            return Ok(RecvOutcome::Eof);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(RecvOutcome::WouldBlock),
            _ => return Err(err),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendOutcome {
    Sent(usize),
    WouldBlock,
}

/// Non-blocking vectored `sendmsg(2)` with `MSG_DONTWAIT | MSG_NOSIGNAL` and `EINTR` retry.
#[inline]
pub(crate) fn try_send_vectored(fd: RawFd, iovs: &[IoSlice<'_>]) -> io::Result<SendOutcome> {
    if iovs.is_empty() {
        return Ok(SendOutcome::Sent(0));
    }
    let count = iovs.len().min(MAX_SEND_IOV);
    // SAFETY: Zeroed `msghdr` is valid; `msg_iov` points to `count` valid `IoSlice`s
    // which are ABI-compatible with `libc::iovec` on Unix.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iovs.as_ptr() as *mut libc::iovec;
    msg.msg_iovlen = count as _;
    loop {
        // SAFETY: `fd` is an open socket fd and `&msg` points to valid `iovec` buffers.
        let rc = unsafe { libc::sendmsg(fd, &msg, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
        if rc > 0 {
            return Ok(SendOutcome::Sent(rc as usize));
        }
        if rc == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "sendmsg returned 0",
            ));
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(SendOutcome::WouldBlock),
            _ => return Err(err),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendError {
    LimitExceeded,
    Io,
}

impl From<io::Error> for SendError {
    fn from(_err: io::Error) -> Self {
        Self::Io
    }
}

/// Bounded per-connection FIFO outbound queue.
///
/// When the queue is empty, `send_or_enqueue_slices` writes directly to the
/// socket with zero copies and zero heap allocations. Only the unwritten tail
/// on `WouldBlock` is copied into the queue for `EPOLLOUT`-driven flushing.
pub(crate) struct SendQueue {
    chunks: VecDeque<Vec<u8>>,
    front_offset: usize,
    queued_bytes: usize,
    max_bytes: usize,
}

impl SendQueue {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            front_offset: 0,
            queued_bytes: 0,
            max_bytes: max_bytes.max(1),
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.queued_bytes == 0
    }

    #[inline]
    pub(crate) fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    #[inline]
    pub(crate) fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Attempt to drain queued bytes into `fd`.
    /// Returns `Ok((is_empty, bytes_sent))`.
    pub(crate) fn flush(&mut self, fd: RawFd) -> io::Result<(bool, usize)> {
        let mut total_sent = 0usize;
        while !self.chunks.is_empty() {
            let mut iovs = [IoSlice::new(&[]); MAX_SEND_IOV];
            let mut n_iov = 0usize;
            for (idx, chunk) in self.chunks.iter().enumerate() {
                if n_iov == MAX_SEND_IOV {
                    break;
                }
                let start = if idx == 0 { self.front_offset } else { 0 };
                if start < chunk.len() {
                    iovs[n_iov] = IoSlice::new(&chunk[start..]);
                    n_iov += 1;
                }
            }
            if n_iov == 0 {
                self.chunks.clear();
                self.front_offset = 0;
                self.queued_bytes = 0;
                break;
            }
            match try_send_vectored(fd, &iovs[..n_iov])? {
                SendOutcome::Sent(mut n) => {
                    total_sent += n;
                    self.queued_bytes = self.queued_bytes.saturating_sub(n);
                    while n > 0 {
                        let Some(front) = self.chunks.front() else {
                            self.front_offset = 0;
                            self.queued_bytes = 0;
                            break;
                        };
                        let avail = front.len() - self.front_offset;
                        if n < avail {
                            self.front_offset += n;
                            n = 0;
                        } else {
                            n -= avail;
                            self.chunks.pop_front();
                            self.front_offset = 0;
                        }
                    }
                }
                SendOutcome::WouldBlock => return Ok((false, total_sent)),
            }
        }
        Ok((true, total_sent))
    }

    /// Send `slices` directly if the queue is empty (or drains completely),
    /// otherwise enqueue any unwritten remainder in FIFO order.
    ///
    /// Returns `Ok((queue_empty, bytes_sent))` on success, or
    /// `Err(SendError::LimitExceeded)` if the queued bytes would exceed `max_bytes`.
    pub(crate) fn send_or_enqueue_slices(
        &mut self,
        fd: RawFd,
        slices: &[&[u8]],
    ) -> Result<(bool, usize), SendError> {
        let mut total_sent = 0usize;

        if !self.chunks.is_empty() {
            let (empty, sent) = self.flush(fd)?;
            total_sent += sent;
            if !empty {
                let incoming: usize = slices.iter().map(|s| s.len()).sum();
                if self.queued_bytes.saturating_add(incoming) > self.max_bytes {
                    return Err(SendError::LimitExceeded);
                }
                if incoming > 0 {
                    let mut buf = Vec::with_capacity(incoming);
                    for s in slices {
                        buf.extend_from_slice(s);
                    }
                    self.queued_bytes += buf.len();
                    self.chunks.push_back(buf);
                }
                return Ok((false, total_sent));
            }
        }

        // Fast path: queue is empty. Write directly from caller slices.
        let mut slice_idx = 0usize;
        let mut slice_off = 0usize;

        // Skip leading empty slices.
        while slice_idx < slices.len() && slices[slice_idx].is_empty() {
            slice_idx += 1;
        }

        while slice_idx < slices.len() {
            let mut iovs = [IoSlice::new(&[]); MAX_SEND_IOV];
            let mut n_iov = 0usize;
            let mut i = slice_idx;
            while i < slices.len() && n_iov < MAX_SEND_IOV {
                let start = if i == slice_idx { slice_off } else { 0 };
                let s = &slices[i][start..];
                if !s.is_empty() {
                    iovs[n_iov] = IoSlice::new(s);
                    n_iov += 1;
                }
                i += 1;
            }
            if n_iov == 0 {
                break;
            }
            match try_send_vectored(fd, &iovs[..n_iov])? {
                SendOutcome::Sent(mut n) => {
                    total_sent += n;
                    while n > 0 && slice_idx < slices.len() {
                        let avail = slices[slice_idx].len() - slice_off;
                        if n < avail {
                            slice_off += n;
                            n = 0;
                        } else {
                            n -= avail;
                            slice_idx += 1;
                            slice_off = 0;
                            while slice_idx < slices.len() && slices[slice_idx].is_empty() {
                                slice_idx += 1;
                            }
                        }
                    }
                }
                SendOutcome::WouldBlock => {
                    let mut remaining = 0usize;
                    for (idx, s) in slices.iter().enumerate().skip(slice_idx) {
                        let start = if idx == slice_idx { slice_off } else { 0 };
                        remaining = remaining.saturating_add(s.len().saturating_sub(start));
                    }
                    if remaining > self.max_bytes {
                        return Err(SendError::LimitExceeded);
                    }
                    if remaining > 0 {
                        let mut buf = Vec::with_capacity(remaining);
                        for (idx, s) in slices.iter().enumerate().skip(slice_idx) {
                            let start = if idx == slice_idx { slice_off } else { 0 };
                            buf.extend_from_slice(&s[start..]);
                        }
                        self.queued_bytes = buf.len();
                        self.front_offset = 0;
                        self.chunks.push_back(buf);
                    }
                    return Ok((false, total_sent));
                }
            }
        }

        Ok((true, total_sent))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StallTimerAction {
    Ignore,
    Reschedule(Duration),
    Expired,
}

struct StallState {
    deadline_ns: u64,
    scheduled: bool,
}

/// Per-connection progress-deadline tracker backed by the pool's `TimerWheel`.
///
/// The internal mutex is only held for nanosecond-scale state updates (never
/// across socket or backend I/O), so timer expiration never blocks workers.
pub(crate) struct StallTracker {
    state: Mutex<StallState>,
}

impl StallTracker {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(StallState {
                deadline_ns: 0,
                scheduled: false,
            }),
        }
    }

    /// Clear any active stall deadline (e.g. while idle or executing backend I/O).
    pub(crate) fn clear(&self) {
        let mut state = lock_unpoison(&self.state);
        state.deadline_ns = 0;
    }

    /// Update stall deadline after a worker dispatch pass.
    ///
    /// Returns `Some(wait)` if the caller should schedule a new `TimerWheel`
    /// entry for this connection.
    pub(crate) fn update(
        &self,
        is_stalled: bool,
        made_progress: bool,
        timeout: Duration,
    ) -> Option<Duration> {
        let mut state = lock_unpoison(&self.state);
        if !is_stalled {
            state.deadline_ns = 0;
            return None;
        }
        let now = mono_ns();
        let timeout_ns = (timeout.as_nanos() as u64).max(1);
        if made_progress || state.deadline_ns == 0 {
            state.deadline_ns = now.saturating_add(timeout_ns).max(1);
        }
        if !state.scheduled {
            state.scheduled = true;
            let rem = state.deadline_ns.saturating_sub(now);
            return Some(Duration::from_nanos(rem.max(1)));
        }
        None
    }

    /// Evaluate a `TimerWheel` expiration for this connection.
    pub(crate) fn on_timer_fired(&self) -> StallTimerAction {
        let now = mono_ns();
        let mut state = lock_unpoison(&self.state);
        let dl = state.deadline_ns;
        if dl == 0 {
            state.scheduled = false;
            return StallTimerAction::Ignore;
        }
        if now.saturating_add(TIMER_EXPIRE_SLACK_NS) >= dl {
            state.deadline_ns = 0;
            state.scheduled = false;
            return StallTimerAction::Expired;
        }
        state.scheduled = true;
        let rem = dl.saturating_sub(now).max(TIMER_EXPIRE_SLACK_NS);
        StallTimerAction::Reschedule(Duration::from_nanos(rem))
    }
}

#[inline]
pub(crate) fn mono_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `&mut ts` is a valid `libc::timespec` pointer.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64).saturating_mul(1_000_000_000) + ts.tv_nsec as u64
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    use super::*;

    #[test]
    fn send_queue_fast_path_partial_flush_and_fifo() {
        let (a, mut b) = UnixStream::pair().unwrap();
        set_nonblocking(a.as_raw_fd()).unwrap();
        let mut q = SendQueue::new(4 * 1024 * 1024);

        // Fast path: small write drains immediately with no queued bytes.
        let (empty, sent) = q
            .send_or_enqueue_slices(a.as_raw_fd(), &[b"hello ", b"world"])
            .unwrap();
        assert!(empty);
        assert_eq!(sent, 11);
        assert!(q.is_empty());

        let mut got = [0u8; 11];
        b.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"hello world");

        // Fill kernel socket buffer until WouldBlock so data queues in SendQueue.
        let chunk = vec![0xABu8; 64 * 1024];
        let mut expected = Vec::new();
        let mut seq = 0u8;
        while q.is_empty() {
            let mut tagged = chunk.clone();
            tagged[0] = seq;
            tagged[chunk.len() - 1] = seq.wrapping_add(1);
            expected.extend_from_slice(&tagged);
            let _ = q.send_or_enqueue_slices(a.as_raw_fd(), &[&tagged]).unwrap();
            seq = seq.wrapping_add(1);
            assert!(seq < 200, "expected unix socket send buffer to fill");
        }
        assert!(!q.is_empty());

        // Enqueue one more frame while already queued to verify strict FIFO ordering.
        let tail = b"FINAL-MARKER-12345";
        expected.extend_from_slice(tail);
        let (empty, _) = q.send_or_enqueue_slices(a.as_raw_fd(), &[tail]).unwrap();
        assert!(!empty);

        // Concurrently read on `b` while flushing `q` on `a`.
        let expected_len = expected.len();
        let reader = std::thread::spawn(move || {
            let mut out = vec![0u8; expected_len];
            b.read_exact(&mut out).unwrap();
            out
        });

        while !q.is_empty() {
            let _ = q.flush(a.as_raw_fd()).unwrap();
            if !q.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let received = reader.join().unwrap();
        assert_eq!(received, expected);
    }

    #[test]
    fn send_queue_enforces_max_bytes_limit() {
        let (a, _b) = UnixStream::pair().unwrap();
        set_nonblocking(a.as_raw_fd()).unwrap();
        let mut q = SendQueue::new(32 * 1024);

        let chunk = vec![0x55u8; 64 * 1024];
        let mut hit_limit = false;
        for _ in 0..200 {
            match q.send_or_enqueue_slices(a.as_raw_fd(), &[&chunk]) {
                Ok(_) => {}
                Err(SendError::LimitExceeded) => {
                    hit_limit = true;
                    break;
                }
                Err(SendError::Io) => panic!("unexpected io error"),
            }
        }
        assert!(hit_limit, "SendQueue must enforce max_bytes limit");
    }

    #[test]
    fn stall_tracker_reschedules_on_progress_and_expires() {
        let tracker = StallTracker::new();
        let wait = tracker.update(true, false, Duration::from_millis(50));
        assert!(wait.is_some());
        // Already scheduled: second update does not spam TimerWheel.
        assert!(tracker
            .update(true, true, Duration::from_millis(200))
            .is_none());
        // Firing before pushed-forward deadline asks to reschedule.
        assert!(matches!(
            tracker.on_timer_fired(),
            StallTimerAction::Reschedule(_)
        ));
        // Clearing makes subsequent timer fire a no-op.
        tracker.clear();
        assert_eq!(tracker.on_timer_fired(), StallTimerAction::Ignore);

        // Fresh short timeout expires cleanly.
        assert!(tracker
            .update(true, false, Duration::from_millis(5))
            .is_some());
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(tracker.on_timer_fired(), StallTimerAction::Expired);
    }
}
