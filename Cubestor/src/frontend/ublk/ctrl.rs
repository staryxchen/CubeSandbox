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

//! Synchronous `/dev/ublk-control` client backed by a tiny SQE128 `io_uring`.
//!
//! Each `UblkControl` instance is independent so concurrent attach, detach, and
//! parallel `USER_RECOVERY` workers do not serialize on one control ring.

use std::fs::OpenOptions;
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use io_uring::{opcode, squeue, types, IoUring};

use super::uapi::{
    ctrl_cmd_bytes, UblkCtrlCmd, UblkCtrlDevInfo, UblkParams, UBLK_CONTROL_DEV, UBLK_U_CMD_ADD_DEV,
    UBLK_U_CMD_DEL_DEV, UBLK_U_CMD_END_USER_RECOVERY, UBLK_U_CMD_GET_DEV_INFO,
    UBLK_U_CMD_GET_FEATURES, UBLK_U_CMD_SET_PARAMS, UBLK_U_CMD_START_DEV,
    UBLK_U_CMD_START_USER_RECOVERY, UBLK_U_CMD_STOP_DEV,
};

/// Default upper bound for a single `/dev/ublk-control` `io_uring` command.
pub const DEFAULT_CTRL_TIMEOUT: Duration = Duration::from_secs(30);
/// Grace window to reap a cancelled SQE (and its `AsyncCancel` CQE) before
/// poisoning the ring and leaking any kernel-referenced buffer.
const DEFAULT_CANCEL_TIMEOUT: Duration = Duration::from_secs(2);
/// Wait slice used when a stop flag is attached so shutdown/signals interrupt
/// a stuck kernel control command promptly without busy-spinning.
const STOP_POLL_SLICE: Duration = Duration::from_millis(100);

pub struct UblkControl {
    fd: OwnedFd,
    ring: IoUring<squeue::Entry128>,
    timeout: Duration,
    cancel_timeout: Duration,
    next_user_data: u64,
    poisoned: bool,
    stop: Option<Arc<AtomicBool>>,
}

impl UblkControl {
    pub fn open() -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(UBLK_CONTROL_DEV)?;
        let ring = IoUring::<squeue::Entry128>::builder().build(4)?;
        Ok(Self {
            fd: file.into(),
            ring,
            timeout: DEFAULT_CTRL_TIMEOUT,
            cancel_timeout: DEFAULT_CANCEL_TIMEOUT,
            next_user_data: 1,
            poisoned: false,
            stop: None,
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_stop(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop = Some(stop);
        self
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    fn alloc_user_data(&mut self) -> u64 {
        let ud = self.next_user_data;
        self.next_user_data = self.next_user_data.wrapping_add(1);
        if self.next_user_data == 0 {
            self.next_user_data = 1;
        }
        ud
    }

    fn is_stopped(&self) -> bool {
        self.stop
            .as_ref()
            .is_some_and(|s| s.load(Ordering::Acquire))
    }

    fn exec(&mut self, cmd_op: u32, cmd: UblkCtrlCmd) -> io::Result<i32> {
        self.exec_with_buf::<()>(cmd_op, cmd, None)
            .map(|(res, _)| res)
    }

    fn exec_with_buf<T>(
        &mut self,
        cmd_op: u32,
        mut cmd: UblkCtrlCmd,
        mut buf: Option<Box<T>>,
    ) -> io::Result<(i32, Option<Box<T>>)> {
        if let Some(ref mut b) = buf {
            cmd.addr = ((&mut **b) as *mut T) as u64;
        }
        let cmd_ud = self.alloc_user_data();
        let sqe = opcode::UringCmd80::new(types::Fd(self.fd.as_raw_fd()), cmd_op)
            .cmd(ctrl_cmd_bytes(&cmd))
            .build()
            .user_data(cmd_ud);
        self.submit_sqe_with_timeout(sqe, cmd_ud, buf, self.timeout, self.cancel_timeout)
    }

    /// Submit one SQE and wait up to `timeout` for its CQE (`cmd_ud`).
    ///
    /// If `buf` is `Some`, its heap address may be referenced by the kernel
    /// until `cmd_ud` completes. If the deadline expires (or `self.stop` fires),
    /// an `AsyncCancel` is submitted and waited up to `cancel_timeout`. If
    /// `cmd_ud` still cannot be reaped, the ring is poisoned and `buf` is
    /// intentionally leaked (`Box::into_raw`) to prevent kernel UAF.
    fn submit_sqe_with_timeout<T>(
        &mut self,
        sqe: squeue::Entry128,
        cmd_ud: u64,
        buf: Option<Box<T>>,
        timeout: Duration,
        cancel_timeout: Duration,
    ) -> io::Result<(i32, Option<Box<T>>)> {
        if self.poisoned {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ublk control ring poisoned after uncancelled timeout",
            ));
        }
        if self.is_stopped() {
            return Err(io::Error::from_raw_os_error(libc::EINTR));
        }

        // SAFETY: Any buffer referenced by `sqe` is heap-allocated in `buf` and
        // stays live until `cmd_ud` is reaped (or is intentionally leaked if
        // cancellation cannot reap it).
        unsafe {
            self.ring
                .submission()
                .push(&sqe)
                .map_err(|_| io::Error::other("ublk control submission queue full"))?;
        }

        let deadline = Instant::now() + timeout;
        let mut submitted = false;
        let mut cancel_errno: Option<i32> = None;
        let mut wait_err: Option<io::Error> = None;

        loop {
            if let Some(res) = self.take_cqe(cmd_ud) {
                return Self::finish_cqe(res, buf);
            }
            if submitted && self.is_stopped() {
                cancel_errno = Some(libc::EINTR);
                break;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                if !submitted {
                    // Ensure the SQE is submitted at least once even if `timeout == 0`
                    // before cancelling.
                    let ts = types::Timespec::from(Duration::ZERO);
                    let args = types::SubmitArgs::new().timespec(&ts);
                    match self.ring.submitter().submit_with_args(1, &args) {
                        Ok(_) => {
                            if let Some(res) = self.take_cqe(cmd_ud) {
                                return Self::finish_cqe(res, buf);
                            }
                        }
                        Err(err)
                            if err.raw_os_error() == Some(libc::ETIME)
                                || err.kind() == io::ErrorKind::Interrupted => {}
                        Err(err) => {
                            wait_err = Some(err);
                            break;
                        }
                    }
                }
                cancel_errno = Some(libc::ETIMEDOUT);
                break;
            };

            let slice = if self.stop.is_some() {
                rem.min(STOP_POLL_SLICE)
            } else {
                rem
            };
            let ts = types::Timespec::from(slice);
            let args = types::SubmitArgs::new().timespec(&ts);
            match self.ring.submitter().submit_with_args(1, &args) {
                Ok(_) => {
                    submitted = true;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    submitted = true;
                    continue;
                }
                Err(err) if err.raw_os_error() == Some(libc::ETIME) => {
                    submitted = true;
                    continue;
                }
                Err(err) => {
                    wait_err = Some(err);
                    break;
                }
            }
        }

        let fallback_err = wait_err.unwrap_or_else(|| {
            io::Error::from_raw_os_error(cancel_errno.unwrap_or(libc::ETIMEDOUT))
        });
        let timeout_errno = cancel_errno.unwrap_or(libc::ETIMEDOUT);

        self.cancel_and_reap(cmd_ud, buf, cancel_timeout, timeout_errno, fallback_err)
    }

    fn take_cqe(&mut self, target_ud: u64) -> Option<i32> {
        let mut cq = self.ring.completion();
        for cqe in &mut cq {
            if cqe.user_data() == target_ud {
                return Some(cqe.result());
            }
        }
        None
    }

    fn finish_cqe<T>(res: i32, buf: Option<Box<T>>) -> io::Result<(i32, Option<Box<T>>)> {
        if res < 0 {
            Err(io::Error::from_raw_os_error(-res))
        } else {
            Ok((res, buf))
        }
    }

    fn cancel_and_reap<T>(
        &mut self,
        cmd_ud: u64,
        buf: Option<Box<T>>,
        cancel_timeout: Duration,
        timeout_errno: i32,
        fallback_err: io::Error,
    ) -> io::Result<(i32, Option<Box<T>>)> {
        let cancel_ud = self.alloc_user_data();
        let cancel_sqe: squeue::Entry128 = opcode::AsyncCancel::new(cmd_ud)
            .build()
            .user_data(cancel_ud)
            .into();

        // SAFETY: `AsyncCancel` carries only a `user_data` value and no pointers.
        let push_ok = unsafe { self.ring.submission().push(&cancel_sqe).is_ok() };
        if !push_ok {
            self.poisoned = true;
            if let Some(b) = buf {
                let _ = Box::into_raw(b);
            }
            return Err(fallback_err);
        }

        let cancel_deadline = Instant::now() + cancel_timeout;
        let mut cmd_res: Option<i32> = None;
        let mut cancel_seen = false;
        let mut cancel_submitted = false;

        loop {
            {
                let mut cq = self.ring.completion();
                for cqe in &mut cq {
                    let ud = cqe.user_data();
                    if ud == cmd_ud {
                        cmd_res = Some(cqe.result());
                    } else if ud == cancel_ud {
                        cancel_seen = true;
                    }
                }
            }
            if cmd_res.is_some() && cancel_seen {
                break;
            }

            let rem = cancel_deadline.checked_duration_since(Instant::now());
            let wait_dur = match rem {
                Some(r) if !r.is_zero() => r,
                _ if !cancel_submitted => Duration::ZERO,
                _ => break,
            };

            let ts = types::Timespec::from(wait_dur);
            let args = types::SubmitArgs::new().timespec(&ts);
            let want = if wait_dur.is_zero() { 0 } else { 1 };
            match self.ring.submitter().submit_with_args(want, &args) {
                Ok(_) => {
                    cancel_submitted = true;
                    if wait_dur.is_zero() {
                        // One final non-blocking reap after submitting the cancel.
                        let mut cq = self.ring.completion();
                        for cqe in &mut cq {
                            let ud = cqe.user_data();
                            if ud == cmd_ud {
                                cmd_res = Some(cqe.result());
                            } else if ud == cancel_ud {
                                cancel_seen = true;
                            }
                        }
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    cancel_submitted = true;
                    continue;
                }
                Err(err) if err.raw_os_error() == Some(libc::ETIME) => {
                    cancel_submitted = true;
                    continue;
                }
                Err(_) => break,
            }
        }

        if let Some(res) = cmd_res {
            if !cancel_seen {
                self.poisoned = true;
            }
            if res == -libc::ECANCELED {
                return Err(io::Error::from_raw_os_error(timeout_errno));
            }
            return Self::finish_cqe(res, buf);
        }

        // `cmd_ud` is still in flight in the kernel: poison the ring so no
        // further commands reuse it, and leak `buf` so any late kernel write
        // cannot touch freed memory.
        self.poisoned = true;
        if let Some(b) = buf {
            let _ = Box::into_raw(b);
        }
        Err(fallback_err)
    }

    pub fn get_features(&mut self) -> io::Result<u64> {
        let cmd = UblkCtrlCmd {
            dev_id: u32::MAX,
            queue_id: u16::MAX,
            len: size_of::<u64>() as u16,
            ..Default::default()
        };
        let (_, buf) = self.exec_with_buf(UBLK_U_CMD_GET_FEATURES, cmd, Some(Box::new(0u64)))?;
        Ok(*buf.expect("buffer returned on success"))
    }

    pub fn get_dev_info(&mut self, dev_id: u32) -> io::Result<UblkCtrlDevInfo> {
        let cmd = UblkCtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            len: size_of::<UblkCtrlDevInfo>() as u16,
            ..Default::default()
        };
        let (_, buf) = self.exec_with_buf(
            UBLK_U_CMD_GET_DEV_INFO,
            cmd,
            Some(Box::new(UblkCtrlDevInfo::default())),
        )?;
        Ok(*buf.expect("buffer returned on success"))
    }

    pub fn add_dev(&mut self, info: &mut UblkCtrlDevInfo) -> io::Result<()> {
        let cmd = UblkCtrlCmd {
            dev_id: info.dev_id,
            queue_id: u16::MAX,
            len: size_of::<UblkCtrlDevInfo>() as u16,
            ..Default::default()
        };
        let (_, buf) = self.exec_with_buf(UBLK_U_CMD_ADD_DEV, cmd, Some(Box::new(*info)))?;
        *info = *buf.expect("buffer returned on success");
        Ok(())
    }

    pub fn set_params(&mut self, dev_id: u32, params: &mut UblkParams) -> io::Result<()> {
        params.len = size_of::<UblkParams>() as u32;
        let cmd = UblkCtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            len: size_of::<UblkParams>() as u16,
            ..Default::default()
        };
        let (_, buf) = self.exec_with_buf(UBLK_U_CMD_SET_PARAMS, cmd, Some(Box::new(*params)))?;
        *params = *buf.expect("buffer returned on success");
        Ok(())
    }

    pub fn start_dev(&mut self, dev_id: u32, pid: i32) -> io::Result<()> {
        let cmd = UblkCtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            data: [pid as u64],
            ..Default::default()
        };
        self.exec(UBLK_U_CMD_START_DEV, cmd)?;
        Ok(())
    }

    pub fn stop_dev(&mut self, dev_id: u32) -> io::Result<()> {
        let cmd = UblkCtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            ..Default::default()
        };
        self.exec(UBLK_U_CMD_STOP_DEV, cmd)?;
        Ok(())
    }

    pub fn del_dev(&mut self, dev_id: u32) -> io::Result<()> {
        let cmd = UblkCtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            ..Default::default()
        };
        self.exec(UBLK_U_CMD_DEL_DEV, cmd)?;
        Ok(())
    }

    pub fn start_user_recovery(&mut self, dev_id: u32) -> io::Result<()> {
        let cmd = UblkCtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            ..Default::default()
        };
        self.exec(UBLK_U_CMD_START_USER_RECOVERY, cmd)?;
        Ok(())
    }

    pub fn end_user_recovery(&mut self, dev_id: u32, pid: i32) -> io::Result<()> {
        let cmd = UblkCtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            data: [pid as u64],
            ..Default::default()
        };
        self.exec(UBLK_U_CMD_END_USER_RECOVERY, cmd)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{FromRawFd, RawFd};
    use std::sync::atomic::AtomicUsize;

    struct DropCounter(Arc<AtomicUsize>);

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn make_pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [-1 as RawFd; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe2`.
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) },
            0
        );
        // SAFETY: `pipe2` returned two newly opened fds owned exclusively here.
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn test_control() -> Option<UblkControl> {
        let ring = match IoUring::<squeue::Entry128>::builder().build(4) {
            Ok(r) => r,
            Err(err) if err.raw_os_error() == Some(libc::ENOSYS) => return None,
            Err(err) if err.raw_os_error() == Some(libc::EPERM) => return None,
            Err(err) => panic!("failed to create test io_uring: {err}"),
        };
        let (rfd, _wfd) = make_pipe();
        Some(UblkControl {
            fd: rfd,
            ring,
            timeout: Duration::from_millis(50),
            cancel_timeout: Duration::from_secs(2),
            next_user_data: 1,
            poisoned: false,
            stop: None,
        })
    }

    #[test]
    fn ctrl_nop_completes_and_returns_heap_buffer() {
        let Some(mut ctrl) = test_control() else {
            return;
        };
        let drops = Arc::new(AtomicUsize::new(0));
        let ud = ctrl.alloc_user_data();
        let sqe: squeue::Entry128 = opcode::Nop::new().build().user_data(ud).into();
        let (res, buf) = ctrl
            .submit_sqe_with_timeout(
                sqe,
                ud,
                Some(Box::new(DropCounter(Arc::clone(&drops)))),
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .expect("NOP should succeed");
        assert_eq!(res, 0);
        assert!(!ctrl.is_poisoned());
        assert_eq!(drops.load(Ordering::Acquire), 0);
        drop(buf);
        assert_eq!(drops.load(Ordering::Acquire), 1);
    }

    #[test]
    fn ctrl_timeout_cancels_in_flight_sqe_and_returns_etimedout() {
        let Some(mut ctrl) = test_control() else {
            return;
        };
        let (pipe_r, _pipe_w) = make_pipe();
        let drops = Arc::new(AtomicUsize::new(0));
        let ud = ctrl.alloc_user_data();
        let sqe: squeue::Entry128 =
            opcode::PollAdd::new(types::Fd(pipe_r.as_raw_fd()), libc::POLLIN as u32)
                .build()
                .user_data(ud)
                .into();

        let started = Instant::now();
        let err = ctrl
            .submit_sqe_with_timeout(
                sqe,
                ud,
                Some(Box::new(DropCounter(Arc::clone(&drops)))),
                Duration::from_millis(40),
                Duration::from_secs(2),
            )
            .err()
            .expect("unread pipe PollAdd must time out");
        assert_eq!(err.raw_os_error(), Some(libc::ETIMEDOUT));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout took too long: {:?}",
            started.elapsed()
        );
        assert!(
            !ctrl.is_poisoned(),
            "ring should remain healthy when AsyncCancel reaps the SQE"
        );
        assert_eq!(
            drops.load(Ordering::Acquire),
            1,
            "buffer must be dropped once cancelled SQE is reaped"
        );

        // Ring must remain usable for subsequent commands.
        let ud2 = ctrl.alloc_user_data();
        let nop: squeue::Entry128 = opcode::Nop::new().build().user_data(ud2).into();
        let (res, _) = ctrl
            .submit_sqe_with_timeout::<()>(
                nop,
                ud2,
                None,
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .expect("subsequent NOP should succeed after clean cancel");
        assert_eq!(res, 0);
    }

    #[test]
    fn ctrl_stop_flag_cancels_in_flight_sqe_promptly() {
        let Some(mut ctrl) = test_control() else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        ctrl = ctrl.with_stop(Arc::clone(&stop));

        let (pipe_r, _pipe_w) = make_pipe();
        let ud = ctrl.alloc_user_data();
        let sqe: squeue::Entry128 =
            opcode::PollAdd::new(types::Fd(pipe_r.as_raw_fd()), libc::POLLIN as u32)
                .build()
                .user_data(ud)
                .into();

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let b_worker = Arc::clone(&barrier);
        let stop_trigger = Arc::clone(&stop);
        let t = std::thread::spawn(move || {
            b_worker.wait();
            stop_trigger.store(true, Ordering::Release);
        });

        let started = Instant::now();
        barrier.wait();
        let err = ctrl
            .submit_sqe_with_timeout::<()>(
                sqe,
                ud,
                None,
                Duration::from_secs(5),
                Duration::from_secs(2),
            )
            .expect_err("stop flag must abort in-flight SQE");
        t.join().unwrap();

        assert_eq!(err.raw_os_error(), Some(libc::EINTR));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "stop cancellation took too long: {:?}",
            started.elapsed()
        );
        assert!(!ctrl.is_poisoned());
    }

    #[test]
    fn ctrl_unreaped_cancel_poisons_ring_and_leaks_buffer_to_prevent_uaf() {
        let Some(mut ctrl) = test_control() else {
            return;
        };
        let drops = Arc::new(AtomicUsize::new(0));
        // Simulate an unreaped SQE by calling `cancel_and_reap` with a fake
        // `cmd_ud` that has no CQE and `cancel_timeout = Duration::ZERO`.
        let fake_ud = ctrl.alloc_user_data();
        let err = ctrl
            .cancel_and_reap(
                fake_ud,
                Some(Box::new(DropCounter(Arc::clone(&drops)))),
                Duration::ZERO,
                libc::ETIMEDOUT,
                io::Error::from_raw_os_error(libc::ETIMEDOUT),
            )
            .err()
            .expect("unreaped cancel must return error");
        assert_eq!(err.raw_os_error(), Some(libc::ETIMEDOUT));
        assert!(
            ctrl.is_poisoned(),
            "ring must be poisoned when cmd_ud cannot be reaped"
        );
        assert_eq!(
            drops.load(Ordering::Acquire),
            0,
            "unreaped buffer must be intentionally leaked to prevent kernel UAF"
        );

        // Subsequent commands on a poisoned ring must fail immediately.
        let ud2 = ctrl.alloc_user_data();
        let nop: squeue::Entry128 = opcode::Nop::new().build().user_data(ud2).into();
        let err2 = ctrl
            .submit_sqe_with_timeout::<()>(
                nop,
                ud2,
                None,
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .expect_err("poisoned ring must reject subsequent submissions");
        assert_eq!(err2.kind(), io::ErrorKind::BrokenPipe);
    }
}
