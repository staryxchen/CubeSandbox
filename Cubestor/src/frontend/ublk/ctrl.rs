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
use std::time::{Duration, Instant};

use io_uring::{opcode, squeue, types, IoUring};

use super::uapi::{
    ctrl_cmd_bytes, UblkCtrlCmd, UblkCtrlDevInfo, UblkParams, UBLK_CONTROL_DEV, UBLK_U_CMD_ADD_DEV,
    UBLK_U_CMD_DEL_DEV, UBLK_U_CMD_END_USER_RECOVERY, UBLK_U_CMD_GET_DEV_INFO,
    UBLK_U_CMD_GET_FEATURES, UBLK_U_CMD_SET_PARAMS, UBLK_U_CMD_START_DEV,
    UBLK_U_CMD_START_USER_RECOVERY, UBLK_U_CMD_STOP_DEV,
};

pub const DEFAULT_CTRL_TIMEOUT: Duration = Duration::from_secs(10);
const CANCEL_WAIT_TIMEOUT: Duration = Duration::from_millis(500);

pub struct UblkControl {
    fd: OwnedFd,
    ring: IoUring<squeue::Entry128>,
    timeout: Duration,
    next_user_data: u64,
    poisoned: bool,
}

fn duration_to_timespec(dur: Duration) -> types::Timespec {
    types::Timespec::new()
        .sec(dur.as_secs())
        .nsec(dur.subsec_nanos())
}

/// Submit `sqe` (tagged with `user_data`) to `ring` and wait up to `timeout`
/// for its CQE.
///
/// On timeout, submits an `AsyncCancel` targeting `user_data` and waits up to
/// `cancel_wait` for the original CQE to retire. Returns `(result, reaped)`
/// where `reaped == true` guarantees the kernel has retired `sqe` and any
/// buffers referenced by it are safe to drop.
fn submit_and_wait_cqe_with_timeout(
    ring: &mut IoUring<squeue::Entry128>,
    sqe: squeue::Entry128,
    user_data: u64,
    timeout: Duration,
    cancel_wait: Duration,
) -> (io::Result<i32>, bool) {
    // SAFETY: Caller guarantees any buffers referenced by `sqe` remain valid
    // until this function returns with `reaped == true` (or are leaked on false).
    if unsafe { ring.submission().push(&sqe) }.is_err() {
        return (
            Err(io::Error::other("ublk control submission queue full")),
            true,
        );
    }

    let deadline = Instant::now() + timeout;
    let mut submitted = false;
    let timed_out = loop {
        while let Some(cqe) = ring.completion().next() {
            if cqe.user_data() == user_data {
                let res = cqe.result();
                return if res < 0 {
                    (Err(io::Error::from_raw_os_error(-res)), true)
                } else {
                    (Ok(res), true)
                };
            }
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break true;
        };
        let ts = duration_to_timespec(remaining);
        let args = types::SubmitArgs::new().timespec(&ts);
        match ring.submitter().submit_with_args(1, &args) {
            Ok(_) => {
                submitted = true;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                submitted = true;
                continue;
            }
            Err(err) if err.raw_os_error() == Some(libc::ETIME) => {
                break true;
            }
            Err(err) => {
                return (Err(err), !submitted);
            }
        }
    };

    if timed_out {
        let cancel_ud = user_data.wrapping_add(1);
        let cancel_sqe: squeue::Entry128 = opcode::AsyncCancel::new(user_data)
            .build()
            .user_data(cancel_ud)
            .into();
        // SAFETY: `AsyncCancel` references no user buffers.
        let cancel_pushed = unsafe { ring.submission().push(&cancel_sqe) }.is_ok();
        let mut original_reaped = false;
        let mut cancel_reaped = !cancel_pushed;
        let cancel_deadline = Instant::now() + cancel_wait;
        while !original_reaped || !cancel_reaped {
            while let Some(cqe) = ring.completion().next() {
                if cqe.user_data() == user_data {
                    original_reaped = true;
                } else if cqe.user_data() == cancel_ud {
                    cancel_reaped = true;
                }
            }
            if original_reaped && cancel_reaped {
                break;
            }
            let Some(remaining) = cancel_deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let ts = duration_to_timespec(remaining);
            let args = types::SubmitArgs::new().timespec(&ts);
            match ring.submitter().submit_with_args(1, &args) {
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        return (
            Err(io::Error::from_raw_os_error(libc::ETIMEDOUT)),
            original_reaped,
        );
    }

    (Err(io::Error::from_raw_os_error(libc::ETIMEDOUT)), false)
}

impl UblkControl {
    pub fn open() -> io::Result<Self> {
        Self::open_with_timeout(DEFAULT_CTRL_TIMEOUT)
    }

    pub fn open_with_timeout(timeout: Duration) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(UBLK_CONTROL_DEV)?;
        let ring = IoUring::<squeue::Entry128>::builder().build(4)?;
        Ok(Self {
            fd: file.into(),
            ring,
            timeout,
            next_user_data: 1,
            poisoned: false,
        })
    }

    fn exec_raw(&mut self, cmd_op: u32, cmd: UblkCtrlCmd) -> (io::Result<i32>, bool) {
        if self.poisoned {
            return (
                Err(io::Error::other(
                    "ublk control ring tainted by uncancelled timed-out command",
                )),
                true,
            );
        }
        let user_data = self.next_user_data;
        self.next_user_data = self.next_user_data.wrapping_add(2).max(1);
        let sqe = opcode::UringCmd80::new(types::Fd(self.fd.as_raw_fd()), cmd_op)
            .cmd(ctrl_cmd_bytes(&cmd))
            .build()
            .user_data(user_data);
        let (res, reaped) = submit_and_wait_cqe_with_timeout(
            &mut self.ring,
            sqe,
            user_data,
            self.timeout,
            CANCEL_WAIT_TIMEOUT,
        );
        if !reaped {
            self.poisoned = true;
        }
        (res, reaped)
    }

    fn exec(&mut self, cmd_op: u32, cmd: UblkCtrlCmd) -> io::Result<i32> {
        self.exec_raw(cmd_op, cmd).0
    }

    pub fn get_features(&mut self) -> io::Result<u64> {
        let mut features = Box::new(0u64);
        let cmd = UblkCtrlCmd {
            dev_id: u32::MAX,
            queue_id: u16::MAX,
            len: size_of::<u64>() as u16,
            addr: (&mut *features as *mut u64) as u64,
            ..Default::default()
        };
        let (res, reaped) = self.exec_raw(UBLK_U_CMD_GET_FEATURES, cmd);
        if !reaped {
            Box::leak(features);
            return Err(res.unwrap_err());
        }
        res?;
        Ok(*features)
    }

    pub fn get_dev_info(&mut self, dev_id: u32) -> io::Result<UblkCtrlDevInfo> {
        let mut info = Box::new(UblkCtrlDevInfo::default());
        let cmd = UblkCtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            len: size_of::<UblkCtrlDevInfo>() as u16,
            addr: (&mut *info as *mut UblkCtrlDevInfo) as u64,
            ..Default::default()
        };
        let (res, reaped) = self.exec_raw(UBLK_U_CMD_GET_DEV_INFO, cmd);
        if !reaped {
            Box::leak(info);
            return Err(res.unwrap_err());
        }
        res?;
        Ok(*info)
    }

    pub fn add_dev(&mut self, info: &mut UblkCtrlDevInfo) -> io::Result<()> {
        let mut boxed = Box::new(*info);
        let cmd = UblkCtrlCmd {
            dev_id: boxed.dev_id,
            queue_id: u16::MAX,
            len: size_of::<UblkCtrlDevInfo>() as u16,
            addr: (&mut *boxed as *mut UblkCtrlDevInfo) as u64,
            ..Default::default()
        };
        let (res, reaped) = self.exec_raw(UBLK_U_CMD_ADD_DEV, cmd);
        if !reaped {
            Box::leak(boxed);
            return Err(res.unwrap_err());
        }
        res?;
        *info = *boxed;
        Ok(())
    }

    pub fn set_params(&mut self, dev_id: u32, params: &mut UblkParams) -> io::Result<()> {
        params.len = size_of::<UblkParams>() as u32;
        let mut boxed = Box::new(*params);
        let cmd = UblkCtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            len: size_of::<UblkParams>() as u16,
            addr: (&mut *boxed as *mut UblkParams) as u64,
            ..Default::default()
        };
        let (res, reaped) = self.exec_raw(UBLK_U_CMD_SET_PARAMS, cmd);
        if !reaped {
            Box::leak(boxed);
            return Err(res.unwrap_err());
        }
        res?;
        *params = *boxed;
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
    use std::os::fd::FromRawFd;

    #[test]
    fn io_uring_submit_with_timeout_cancels_stalled_op_within_budget() {
        let Ok(mut ring) = IoUring::<squeue::Entry128>::builder().build(4) else {
            // Skip cleanly on restricted kernels that disallow io_uring.
            return;
        };
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe2`.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: `pipe2` succeeded, returning two newly opened fds owned here.
        let read_end = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let _write_end = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        // Submit a blocking Read on an empty pipe so it never completes on its own.
        let mut buf = Box::new([0u8; 16]);
        let sqe: squeue::Entry128 = opcode::Read::new(
            types::Fd(read_end.as_raw_fd()),
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
        .build()
        .user_data(11)
        .into();

        let start = Instant::now();
        let (res, reaped) = submit_and_wait_cqe_with_timeout(
            &mut ring,
            sqe,
            11,
            Duration::from_millis(100),
            Duration::from_millis(500),
        );
        let elapsed = start.elapsed();
        if !reaped {
            Box::leak(buf);
        }
        let err = res.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ETIMEDOUT));
        assert!(reaped, "expected AsyncCancel to retire stalled pipe read");
        assert!(
            elapsed < Duration::from_secs(2),
            "bounded timeout took too long: {elapsed:?}"
        );
    }

    #[test]
    fn io_uring_submit_with_timeout_completes_normal_op() {
        let Ok(mut ring) = IoUring::<squeue::Entry128>::builder().build(4) else {
            return;
        };
        let sqe: squeue::Entry128 = opcode::Nop::new().build().user_data(21).into();
        let (res, reaped) = submit_and_wait_cqe_with_timeout(
            &mut ring,
            sqe,
            21,
            Duration::from_secs(2),
            Duration::from_millis(500),
        );
        assert!(reaped);
        assert_eq!(res.unwrap(), 0);
    }
}
