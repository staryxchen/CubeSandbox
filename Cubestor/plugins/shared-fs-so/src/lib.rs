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

//! Reference plugin. It serves one directory with the same file layout as the
//! built-in shared store. It is a load test for the C ABI, not the production path.
//! A stale descriptor left by a restarted FUSE daemon is reopened by path.

#[cfg(not(target_os = "linux"))]
compile_error!("cubestor-shared-fs-so only supports Linux");

use std::any::Any;
use std::ffi::{CStr, CString};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::raw::{c_char, c_int, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

#[path = "../../fd_reopen.rs"]
mod fd_reopen;
use fd_reopen::{io_error_to_errno, open_at, StableDir, StableFd};

const ABI: u32 = 1;
const CAP_FALLBACK: u32 = 1;

struct Volume {
    io: StableFd,
}

static STATE: Mutex<Option<Arc<StableDir>>> = Mutex::new(None);

fn shared_dir() -> io::Result<Arc<StableDir>> {
    let state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    state
        .as_ref()
        .cloned()
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))
}

#[repr(C)]
pub struct PluginV1 {
    abi_version: u32,
    init: Option<unsafe extern "C" fn(*const c_char, *mut c_char, usize) -> c_int>,
    shutdown: Option<unsafe extern "C" fn()>,
    capabilities: Option<unsafe extern "C" fn(*mut u32) -> c_int>,
    list_volumes: Option<unsafe extern "C" fn(ListCallback, *mut c_void) -> c_int>,
    open_volume: Option<
        unsafe extern "C" fn(*const c_char, c_int, *mut *mut c_void, *mut c_char, usize) -> c_int,
    >,
    read_at: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u8, usize) -> c_int>,
    write_at: Option<unsafe extern "C" fn(*mut c_void, u64, *const u8, usize) -> c_int>,
    get_size: Option<unsafe extern "C" fn(*mut c_void, *mut u64) -> c_int>,
    sync_data: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    close_volume: Option<unsafe extern "C" fn(*mut c_void)>,
}

type ListCallback = unsafe extern "C" fn(*const c_char, *mut c_void) -> c_int;

static VTABLE: PluginV1 = PluginV1 {
    abi_version: ABI,
    init: Some(plugin_init),
    shutdown: Some(plugin_shutdown),
    capabilities: Some(plugin_capabilities),
    list_volumes: Some(plugin_list_volumes),
    open_volume: Some(plugin_open_volume),
    read_at: Some(plugin_read_at),
    write_at: Some(plugin_write_at),
    get_size: Some(plugin_get_size),
    sync_data: Some(plugin_sync_data),
    close_volume: Some(plugin_close_volume),
};

fn panic_payload_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        msg
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.as_str()
    } else {
        "unknown panic payload"
    }
}

fn log_ffi_panic(op: &str, msg: &str) {
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(b"cubestor-shared-fs-so: panic in ");
    let _ = stderr.write_all(op.as_bytes());
    if !msg.is_empty() {
        let _ = stderr.write_all(b": ");
        let _ = stderr.write_all(msg.as_bytes());
    }
    let _ = stderr.write_all(b"\n");
}

fn write_err_parts(err: *mut c_char, err_len: usize, parts: &[&str]) {
    if err.is_null() || err_len == 0 {
        return;
    }
    let cap = err_len - 1;
    let mut written = 0usize;
    for part in parts {
        let bytes = part.as_bytes();
        let avail = cap.saturating_sub(written);
        if avail == 0 {
            break;
        }
        let n = bytes.len().min(avail);
        // SAFETY: Caller passes a writable `err` buffer of at least `err_len` bytes;
        // `written + n <= err_len - 1`, leaving room for the NUL terminator.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), (err as *mut u8).add(written), n);
        }
        written += n;
    }
    // SAFETY: `written <= err_len - 1`, so `err.add(written)` is in bounds.
    unsafe {
        *err.add(written) = 0;
    }
}

fn ffi_catch_errno(op: &str, f: impl FnOnce() -> c_int) -> c_int {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(rc) => rc,
        Err(payload) => {
            log_ffi_panic(op, panic_payload_message(payload.as_ref()));
            libc::EIO
        }
    }
}

fn ffi_catch_errno_with_err(
    op: &str,
    err: *mut c_char,
    err_len: usize,
    f: impl FnOnce() -> c_int,
) -> c_int {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(rc) => rc,
        Err(payload) => {
            let msg = panic_payload_message(payload.as_ref());
            log_ffi_panic(op, msg);
            if msg.is_empty() {
                write_err_parts(err, err_len, &["panic in ", op]);
            } else {
                write_err_parts(err, err_len, &["panic in ", op, ": ", msg]);
            }
            libc::EIO
        }
    }
}

fn ffi_catch_void(op: &str, f: impl FnOnce()) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(f)) {
        log_ffi_panic(op, panic_payload_message(payload.as_ref()));
    }
}

#[cfg(test)]
thread_local! {
    static TEST_PANIC_OP: std::cell::RefCell<Option<&'static str>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn maybe_inject_panic(op: &'static str) {
    if TEST_PANIC_OP.with(|slot| *slot.borrow() == Some(op)) {
        panic!("injected panic in {op}");
    }
}

/// Export the v1 data-plane plugin vtable.
///
/// # Safety
/// If `out` is non-null, it must be valid for writing a `*const PluginV1` pointer.
#[no_mangle]
pub unsafe extern "C" fn cubestor_shared_plugin_v1(out: *mut *const PluginV1) -> c_int {
    ffi_catch_errno("cubestor_shared_plugin_v1", || {
        #[cfg(test)]
        maybe_inject_panic("cubestor_shared_plugin_v1");
        if out.is_null() {
            return libc::EINVAL;
        }
        *out = &VTABLE;
        0
    })
}

fn write_err(err: *mut c_char, err_len: usize, message: &str) {
    if err.is_null() || err_len == 0 {
        return;
    }
    let bytes = message.as_bytes();
    let n = bytes.len().min(err_len - 1);
    // SAFETY: Caller passes a writable `err` buffer of at least `err_len` bytes;
    // `n <= err_len - 1`, so copying `n` bytes plus the NUL terminator stays in bounds.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), err as *mut u8, n);
        *err.add(n) = 0;
    }
}

struct DirGuard(*mut libc::DIR);

impl Drop for DirGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by `libc::fdopendir` and is closed once here.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
}

unsafe extern "C" fn plugin_init(config: *const c_char, err: *mut c_char, err_len: usize) -> c_int {
    ffi_catch_errno_with_err("plugin_init", err, err_len, || {
        #[cfg(test)]
        maybe_inject_panic("plugin_init");
        if config.is_null() {
            write_err(err, err_len, "missing plugin config");
            return libc::EINVAL;
        }
        let text = match CStr::from_ptr(config).to_str() {
            Ok(text) => text,
            Err(_) => {
                write_err(err, err_len, "plugin config is not utf-8");
                return libc::EINVAL;
            }
        };
        if text.is_empty() {
            write_err(err, err_len, "plugin config is empty");
            return libc::EINVAL;
        }
        let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
        if state.is_some() {
            write_err(err, err_len, "shared plugin is already initialized");
            return libc::EBUSY;
        }
        let path = match std::fs::canonicalize(text) {
            Ok(path) => path,
            Err(error) => {
                write_err(err, err_len, &format!("open {text}: {error}"));
                return error.raw_os_error().unwrap_or(libc::EIO);
            }
        };
        match StableDir::open(path) {
            Ok(io) => {
                *state = Some(Arc::new(io));
                0
            }
            Err(error) => {
                write_err(err, err_len, &format!("open {text}: {error}"));
                io_error_to_errno(&error)
            }
        }
    })
}

unsafe extern "C" fn plugin_shutdown() {
    ffi_catch_void("plugin_shutdown", || {
        #[cfg(test)]
        maybe_inject_panic("plugin_shutdown");
        *STATE.lock().unwrap_or_else(|error| error.into_inner()) = None;
    });
}

unsafe extern "C" fn plugin_capabilities(caps: *mut u32) -> c_int {
    ffi_catch_errno("plugin_capabilities", || {
        if caps.is_null() {
            return libc::EINVAL;
        }
        *caps = CAP_FALLBACK;
        0
    })
}

unsafe extern "C" fn plugin_list_volumes(callback: ListCallback, user_data: *mut c_void) -> c_int {
    ffi_catch_errno("plugin_list_volumes", || {
        if user_data.is_null() {
            return libc::EINVAL;
        }
        let dir = match shared_dir() {
            Ok(dir) => dir,
            Err(error) => return error.raw_os_error().unwrap_or(libc::EINVAL),
        };
        let owned = match dir.open_dir_for_list() {
            Ok(owned) => owned,
            Err(error) => return io_error_to_errno(&error),
        };
        let fd = owned.into_raw_fd();
        let directory = libc::fdopendir(fd);
        if directory.is_null() {
            libc::close(fd);
            return io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
        }
        let _dir_guard = DirGuard(directory);
        loop {
            *libc::__errno_location() = 0;
            let entry = libc::readdir(directory);
            if entry.is_null() {
                let error = *libc::__errno_location();
                return if error == 0 { 0 } else { error };
            }
            let name = CStr::from_ptr((*entry).d_name.as_ptr());
            let Ok(name) = name.to_str() else {
                continue;
            };
            if !valid_volume_name(name)
                || (cfg!(feature = "rename-v1") && name.starts_with(".import."))
            {
                continue;
            }
            let rc = callback((*entry).d_name.as_ptr(), user_data);
            if rc != 0 {
                return rc;
            }
        }
    })
}

unsafe extern "C" fn plugin_open_volume(
    name: *const c_char,
    writable: c_int,
    volume: *mut *mut c_void,
    err: *mut c_char,
    err_len: usize,
) -> c_int {
    ffi_catch_errno_with_err("plugin_open_volume", err, err_len, || {
        if name.is_null() || volume.is_null() {
            write_err(err, err_len, "missing volume name");
            return libc::EINVAL;
        }
        let text = match CStr::from_ptr(name).to_str() {
            Ok(text) => text,
            Err(_) => {
                write_err(err, err_len, "volume name is not utf-8");
                return libc::EINVAL;
            }
        };
        if text.is_empty() || text.len() >= 256 || text.contains('/') || text == "." || text == ".."
        {
            write_err(err, err_len, "invalid volume name");
            return libc::EINVAL;
        }
        let dir = match shared_dir() {
            Ok(dir) => dir,
            Err(_) => {
                write_err(err, err_len, "shared plugin is not initialized");
                return libc::EINVAL;
            }
        };
        let flags = (if writable != 0 {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        }) | libc::O_CLOEXEC
            | libc::O_NOCTTY
            | libc::O_NOFOLLOW;
        let (opened, mount_gen) =
            match dir.with_fd_verify_enoent(|dirfd| open_at(dirfd, text, flags, 0)) {
                Ok(pair) => pair,
                Err(error) => {
                    write_err(err, err_len, &format!("open {text}: {error}"));
                    return io_error_to_errno(&error);
                }
            };
        let io = match StableFd::adopt_in_dir(opened, dir, text.to_string(), flags, mount_gen) {
            Ok(io) => io,
            Err(error) => {
                write_err(err, err_len, &format!("open {text}: {error}"));
                return io_error_to_errno(&error);
            }
        };
        let opened = Box::new(Volume { io });
        *volume = Box::into_raw(opened) as *mut c_void;
        0
    })
}

unsafe extern "C" fn plugin_read_at(
    volume: *mut c_void,
    offset: u64,
    buf: *mut u8,
    len: usize,
) -> c_int {
    ffi_catch_errno("plugin_read_at", || {
        io_rc(volume_io(volume, offset, buf, len, false))
    })
}

unsafe extern "C" fn plugin_write_at(
    volume: *mut c_void,
    offset: u64,
    buf: *const u8,
    len: usize,
) -> c_int {
    ffi_catch_errno("plugin_write_at", || {
        io_rc(volume_io(volume, offset, buf as *mut u8, len, true))
    })
}

unsafe fn volume_io(
    volume: *mut c_void,
    offset: u64,
    buf: *mut u8,
    len: usize,
    write: bool,
) -> io::Result<()> {
    let Some(volume) = volume_ref(volume) else {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };
    let total_len = u64::try_from(len).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let end = offset
        .checked_add(total_len)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    if libc::off_t::try_from(offset).is_err() || libc::off_t::try_from(end).is_err() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    if len == 0 {
        return Ok(());
    }
    if buf.is_null() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    volume.io.with_fd(|fd| {
        let mut offset = offset;
        let mut buf = buf;
        let mut len = len;
        while len > 0 {
            let off = libc::off_t::try_from(offset)
                .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
            // SAFETY: `buf` covers `len` bytes and `fd` is held by `volume.io`.
            let rc = if write {
                libc::pwrite(fd, buf as *const c_void, len, off)
            } else {
                libc::pread(fd, buf as *mut c_void, len, off)
            };
            if rc < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if rc == 0 {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            let n = usize::try_from(rc).map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
            if n > len {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            buf = buf.add(n);
            len = len
                .checked_sub(n)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?;
            offset = offset
                .checked_add(n as u64)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?;
        }
        Ok(())
    })
}

unsafe extern "C" fn plugin_get_size(volume: *mut c_void, out: *mut u64) -> c_int {
    ffi_catch_errno("plugin_get_size", || {
        if out.is_null() {
            return libc::EINVAL;
        }
        let Some(volume) = volume_ref(volume) else {
            return libc::EINVAL;
        };
        match volume.io.with_fd(|fd| {
            // SAFETY: `libc::stat` is a plain C struct initialized by `fstat` below.
            let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
            // SAFETY: `fd` is held by `volume.io` for this call.
            if unsafe { libc::fstat(fd, &mut stat) } != 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(stat.st_size as u64)
            }
        }) {
            Ok(size) => {
                *out = size;
                0
            }
            Err(error) => io_error_to_errno(&error),
        }
    })
}

unsafe extern "C" fn plugin_sync_data(volume: *mut c_void) -> c_int {
    ffi_catch_errno("plugin_sync_data", || {
        let Some(volume) = volume_ref(volume) else {
            return libc::EINVAL;
        };
        io_rc(volume.io.with_fd(sync_fd))
    })
}

unsafe extern "C" fn plugin_close_volume(volume: *mut c_void) {
    ffi_catch_void("plugin_close_volume", || {
        #[cfg(test)]
        maybe_inject_panic("plugin_close_volume");
        if !volume.is_null() {
            drop(Box::from_raw(volume as *mut Volume));
        }
    });
}

unsafe fn volume_ref<'a>(volume: *mut c_void) -> Option<&'a Volume> {
    if volume.is_null() {
        None
    } else {
        Some(&*(volume as *const Volume))
    }
}

fn io_rc(result: io::Result<()>) -> c_int {
    match result {
        Ok(()) => 0,
        Err(error) => io_error_to_errno(&error),
    }
}

fn pwrite_fd(fd: RawFd, buf: &[u8], offset: u64) -> io::Result<()> {
    let total_len =
        u64::try_from(buf.len()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let end = offset
        .checked_add(total_len)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    if libc::off_t::try_from(offset).is_err() || libc::off_t::try_from(end).is_err() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut rest = buf;
    let mut offset = offset;
    while !rest.is_empty() {
        let off = libc::off_t::try_from(offset)
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        // SAFETY: `rest` is a valid byte slice and `fd` is held by the caller.
        let rc = unsafe { libc::pwrite(fd, rest.as_ptr() as *const c_void, rest.len(), off) };
        if rc < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if rc == 0 {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let n = usize::try_from(rc).map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
        rest = rest
            .get(n..)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?;
        offset = offset
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?;
    }
    Ok(())
}

fn sync_fd(fd: RawFd) -> io::Result<()> {
    loop {
        // SAFETY: `fd` is an open volume file descriptor held by `StableFd::with_fd`.
        if unsafe { libc::fdatasync(fd) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

const CONTROL_ABI: u32 = 1;

#[repr(C)]
pub struct ControlV1 {
    abi_version: u32,
    create_volume: Option<
        unsafe extern "C" fn(*const c_char, u64, *mut *mut c_void, *mut c_char, usize) -> c_int,
    >,
    remove_volume:
        Option<unsafe extern "C" fn(*const c_char, *mut c_int, *mut c_char, usize) -> c_int>,
    set_size: Option<unsafe extern "C" fn(*mut c_void, u64) -> c_int>,
    lock_exclusive: Option<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>,
    unlock: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    zero_range: Option<unsafe extern "C" fn(*mut c_void, u64, u64) -> c_int>,
    sync_namespace: Option<unsafe extern "C" fn() -> c_int>,
}

static CONTROL: ControlV1 = ControlV1 {
    abi_version: CONTROL_ABI,
    create_volume: Some(control_create_volume),
    remove_volume: Some(control_remove_volume),
    set_size: Some(control_set_size),
    lock_exclusive: Some(control_lock_exclusive),
    unlock: Some(control_unlock),
    zero_range: Some(control_zero_range),
    sync_namespace: Some(control_sync_namespace),
};

/// Export the v1 control-plane plugin vtable.
///
/// # Safety
/// If `out` is non-null, it must be valid for writing a `*const ControlV1` pointer.
#[no_mangle]
pub unsafe extern "C" fn cubestor_shared_plugin_control_v1(out: *mut *const ControlV1) -> c_int {
    ffi_catch_errno("cubestor_shared_plugin_control_v1", || {
        if out.is_null() {
            return libc::EINVAL;
        }
        *out = &CONTROL;
        0
    })
}

fn valid_volume_name(text: &str) -> bool {
    !text.is_empty() && text.len() < 256 && !text.contains('/') && text != "." && text != ".."
}

unsafe extern "C" fn control_create_volume(
    name: *const c_char,
    length: u64,
    volume: *mut *mut c_void,
    err: *mut c_char,
    err_len: usize,
) -> c_int {
    ffi_catch_errno_with_err("control_create_volume", err, err_len, || {
        if name.is_null() || volume.is_null() {
            write_err(err, err_len, "missing volume name");
            return libc::EINVAL;
        }
        let text = match CStr::from_ptr(name).to_str() {
            Ok(text) if valid_volume_name(text) => text,
            _ => {
                write_err(err, err_len, "invalid volume name");
                return libc::EINVAL;
            }
        };
        let dir = match shared_dir() {
            Ok(dir) => dir,
            Err(_) => {
                write_err(err, err_len, "shared plugin is not initialized");
                return libc::EINVAL;
            }
        };
        let flags = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC;
        let opened = match dir.with_fd(|dirfd| open_at(dirfd, text, flags, 0o644)) {
            Ok(opened) => opened,
            Err(error) => {
                write_err(err, err_len, &format!("create {text}: {error}"));
                return io_error_to_errno(&error);
            }
        };
        let mount_gen = dir.current_mount_gen();
        // SAFETY: `opened` is a freshly created regular file owned exclusively here.
        if unsafe { libc::ftruncate(opened.as_raw_fd(), length as libc::off_t) } != 0 {
            let error = io::Error::last_os_error();
            drop(opened);
            let _ = dir.with_fd(|dirfd| unlink_name(dirfd, text));
            write_err(err, err_len, &format!("truncate {text}: {error}"));
            return io_error_to_errno(&error);
        }
        let io = match StableFd::adopt_in_dir(
            opened,
            Arc::clone(&dir),
            text.to_string(),
            flags,
            mount_gen,
        ) {
            Ok(io) => io,
            Err(error) => {
                let _ = dir.with_fd(|dirfd| unlink_name(dirfd, text));
                write_err(err, err_len, &format!("create {text}: {error}"));
                return io_error_to_errno(&error);
            }
        };
        let opened = Box::new(Volume { io });
        *volume = Box::into_raw(opened) as *mut c_void;
        0
    })
}

unsafe extern "C" fn control_remove_volume(
    name: *const c_char,
    removed: *mut c_int,
    err: *mut c_char,
    err_len: usize,
) -> c_int {
    ffi_catch_errno_with_err("control_remove_volume", err, err_len, || {
        if name.is_null() || removed.is_null() {
            write_err(err, err_len, "missing volume name");
            return libc::EINVAL;
        }
        let text = match CStr::from_ptr(name).to_str() {
            Ok(text) if valid_volume_name(text) => text,
            _ => {
                write_err(err, err_len, "invalid volume name");
                return libc::EINVAL;
            }
        };
        let dir = match shared_dir() {
            Ok(dir) => dir,
            Err(_) => {
                write_err(err, err_len, "shared plugin is not initialized");
                return libc::EINVAL;
            }
        };
        match dir.with_fd(|dirfd| stat_and_unlink(dirfd, text)) {
            Ok(true) => {
                *removed = 1;
                0
            }
            Ok(false) => {
                if !dir.is_mount_currently_healthy() {
                    write_err(err, err_len, "shared mount unavailable");
                    return libc::ENOTCONN;
                }
                *removed = 0;
                0
            }
            Err(error) => {
                write_err(err, err_len, &error.to_string());
                io_error_to_errno(&error)
            }
        }
    })
}

unsafe extern "C" fn control_set_size(volume: *mut c_void, size_bytes: u64) -> c_int {
    ffi_catch_errno("control_set_size", || {
        let Some(volume) = volume_ref(volume) else {
            return libc::EINVAL;
        };
        io_rc(volume.io.with_fd(|fd| {
            // SAFETY: `fd` is held by `volume.io` for this call.
            if unsafe { libc::ftruncate(fd, size_bytes as libc::off_t) } != 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }))
    })
}

unsafe extern "C" fn control_lock_exclusive(volume: *mut c_void, nonblock: c_int) -> c_int {
    ffi_catch_errno("control_lock_exclusive", || {
        let Some(volume) = volume_ref(volume) else {
            return libc::EINVAL;
        };
        match volume.io.lock_exclusive(nonblock != 0) {
            Ok(true) => 0,
            Ok(false) => libc::EAGAIN,
            Err(error) => io_error_to_errno(&error),
        }
    })
}

unsafe extern "C" fn control_unlock(volume: *mut c_void) -> c_int {
    ffi_catch_errno("control_unlock", || {
        let Some(volume) = volume_ref(volume) else {
            return libc::EINVAL;
        };
        io_rc(volume.io.unlock())
    })
}

unsafe extern "C" fn control_zero_range(volume: *mut c_void, offset: u64, length: u64) -> c_int {
    ffi_catch_errno("control_zero_range", || {
        let Some(volume) = volume_ref(volume) else {
            return libc::EINVAL;
        };
        io_rc(volume.io.with_fd(|fd| punch_or_zero(fd, offset, length)))
    })
}

unsafe extern "C" fn control_sync_namespace() -> c_int {
    ffi_catch_errno("control_sync_namespace", || {
        let dir = match shared_dir() {
            Ok(dir) => dir,
            Err(error) => return error.raw_os_error().unwrap_or(libc::EINVAL),
        };
        io_rc(dir.with_fd(|fd| loop {
            // SAFETY: `fd` is the directory descriptor held by `dir`.
            if unsafe { libc::fsync(fd) } == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }))
    })
}

fn unlink_name(dirfd: RawFd, name: &str) -> io::Result<()> {
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid volume name"))?;
    // SAFETY: `c_name` is NUL-terminated. The kernel validates `dirfd`.
    if unsafe { libc::unlinkat(dirfd, c_name.as_ptr(), 0) } != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn stat_and_unlink(dirfd: RawFd, name: &str) -> io::Result<bool> {
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid volume name"))?;
    // SAFETY: `libc::stat` is a plain C struct initialized by `fstatat` below.
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    // SAFETY: `c_name` is NUL-terminated. The kernel validates `dirfd`.
    if unsafe { libc::fstatat(dirfd, c_name.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOENT) {
            return Ok(false);
        }
        return Err(error);
    }
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("shared {name} is not a regular file"),
        ));
    }
    // SAFETY: `c_name` is NUL-terminated. The kernel validates `dirfd`.
    if unsafe { libc::unlinkat(dirfd, c_name.as_ptr(), 0) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOENT) {
            return Ok(false);
        }
        return Err(error);
    }
    Ok(true)
}

fn punch_or_zero(fd: RawFd, mut offset: u64, mut len: u64) -> io::Result<()> {
    if len == 0 {
        return Ok(());
    }
    let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
    // SAFETY: `fd` is held by `StableFd::with_fd` for this call.
    let rc = unsafe { libc::fallocate(fd, mode, offset as libc::off_t, len as libc::off_t) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if !matches!(
        error.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL)
    ) {
        return Err(error);
    }
    let zeros = [0u8; 65536];
    while len > 0 {
        let n = len.min(zeros.len() as u64) as usize;
        pwrite_fd(fd, &zeros[..n], offset)?;
        offset += n as u64;
        len -= n as u64;
    }
    Ok(())
}

const CLONE_ABI: u32 = 1;
const FICLONE: libc::c_ulong = 0x4004_9409;

#[repr(C)]
pub struct CloneV1 {
    abi_version: u32,
    clone_volume:
        Option<unsafe extern "C" fn(*const c_char, *const c_char, *mut c_char, usize) -> c_int>,
}

static CLONE: CloneV1 = CloneV1 {
    abi_version: CLONE_ABI,
    clone_volume: Some(plugin_clone_volume),
};

/// Export the v1 clone plugin vtable.
///
/// # Safety
/// If `out` is non-null, it must be valid for writing a `*const CloneV1` pointer.
#[no_mangle]
pub unsafe extern "C" fn cubestor_shared_plugin_clone_v1(out: *mut *const CloneV1) -> c_int {
    ffi_catch_errno("cubestor_shared_plugin_clone_v1", || {
        if out.is_null() {
            return libc::EINVAL;
        }
        *out = &CLONE;
        0
    })
}

fn try_ficlone(src_fd: RawFd, dst_fd: RawFd) -> io::Result<bool> {
    // SAFETY: `FICLONE` takes `src_fd` by value as an `int` argument on `dst_fd`.
    let rc = unsafe { libc::ioctl(dst_fd, FICLONE as _, src_fd as c_int) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if matches!(
        err.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EXDEV | libc::EINVAL | libc::ENOTTY)
    ) {
        return Ok(false);
    }
    Err(err)
}

fn try_copy_file_range(src_fd: RawFd, dst_fd: RawFd, len: u64) -> io::Result<bool> {
    let mut off_in: libc::loff_t = 0;
    let mut off_out: libc::loff_t = 0;
    let mut rem = len;
    let mut copied_any = false;
    while rem > 0 {
        let chunk = rem.min(1 << 30) as usize;
        // SAFETY: Valid fds and valid mutable offset pointers for `copy_file_range`.
        let n = unsafe {
            libc::syscall(
                libc::SYS_copy_file_range,
                src_fd,
                &mut off_in as *mut libc::loff_t,
                dst_fd,
                &mut off_out as *mut libc::loff_t,
                chunk,
                0 as libc::c_uint,
            )
        };
        if n > 0 {
            copied_any = true;
            rem -= n as u64;
            continue;
        }
        if n == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if !copied_any
            && matches!(
                err.raw_os_error(),
                Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL)
            )
        {
            return Ok(false);
        }
        return Err(err);
    }
    Ok(true)
}

unsafe extern "C" fn plugin_clone_volume(
    src: *const c_char,
    dst: *const c_char,
    err: *mut c_char,
    err_len: usize,
) -> c_int {
    ffi_catch_errno_with_err("plugin_clone_volume", err, err_len, || {
        if src.is_null() || dst.is_null() {
            write_err(err, err_len, "missing volume name");
            return libc::EINVAL;
        }
        let src_name = match CStr::from_ptr(src).to_str() {
            Ok(text) if valid_volume_name(text) => text,
            _ => {
                write_err(err, err_len, "invalid source volume name");
                return libc::EINVAL;
            }
        };
        let dst_name = match CStr::from_ptr(dst).to_str() {
            Ok(text) if valid_volume_name(text) => text,
            _ => {
                write_err(err, err_len, "invalid destination volume name");
                return libc::EINVAL;
            }
        };
        if src_name == dst_name {
            write_err(err, err_len, "clone source and destination must differ");
            return libc::EINVAL;
        }
        let dir = match shared_dir() {
            Ok(dir) => dir,
            Err(_) => {
                write_err(err, err_len, "shared plugin is not initialized");
                return libc::EINVAL;
            }
        };

        let src_file = match dir.with_fd_verify_enoent(|dirfd| {
            open_at(dirfd, src_name, libc::O_RDONLY | libc::O_CLOEXEC, 0)
        }) {
            Ok((fd, _)) => std::fs::File::from(fd),
            Err(error) => {
                write_err(err, err_len, &format!("open {src_name}: {error}"));
                return io_error_to_errno(&error);
            }
        };
        let src_len = match src_file.metadata() {
            Ok(meta) => meta.len(),
            Err(error) => {
                write_err(err, err_len, &format!("stat {src_name}: {error}"));
                return error.raw_os_error().unwrap_or(libc::EIO);
            }
        };

        let dst_flags = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC;
        let dst_file = match dir.with_fd(|dirfd| open_at(dirfd, dst_name, dst_flags, 0o644)) {
            Ok(fd) => std::fs::File::from(fd),
            Err(error) => {
                write_err(err, err_len, &format!("create {dst_name}: {error}"));
                return error.raw_os_error().unwrap_or(libc::EIO);
            }
        };

        let cleanup = |dst_file: std::fs::File| {
            drop(dst_file);
            let _ = dir.with_fd(|dirfd| unlink_name(dirfd, dst_name));
        };

        if src_len > 0 {
            let cloned = match try_ficlone(src_file.as_raw_fd(), dst_file.as_raw_fd()) {
                Ok(true) => true,
                Ok(false) => {
                    match try_copy_file_range(src_file.as_raw_fd(), dst_file.as_raw_fd(), src_len) {
                        Ok(ok) => ok,
                        Err(error) => {
                            cleanup(dst_file);
                            write_err(
                                err,
                                err_len,
                                &format!("copy_file_range {src_name} -> {dst_name}: {error}"),
                            );
                            return error.raw_os_error().unwrap_or(libc::EIO);
                        }
                    }
                }
                Err(error) => {
                    cleanup(dst_file);
                    write_err(
                        err,
                        err_len,
                        &format!("ficlone {src_name} -> {dst_name}: {error}"),
                    );
                    return error.raw_os_error().unwrap_or(libc::EIO);
                }
            };
            if !cloned {
                cleanup(dst_file);
                write_err(err, err_len, "fast clone unsupported on filesystem");
                return libc::ENOTSUP;
            }
        }

        if let Err(error) = dst_file.sync_data() {
            cleanup(dst_file);
            write_err(err, err_len, &format!("fdatasync {dst_name}: {error}"));
            return error.raw_os_error().unwrap_or(libc::EIO);
        }
        drop(dst_file);

        let rc = control_sync_namespace();
        if rc != 0 {
            let _ = dir.with_fd(|dirfd| unlink_name(dirfd, dst_name));
            write_err(err, err_len, "sync namespace failed");
            return rc;
        }
        0
    })
}

#[cfg(feature = "rename-v1")]
const RENAME_ABI: u32 = 1;

#[cfg(feature = "rename-v1")]
#[repr(C)]
pub struct RenameV1 {
    abi_version: u32,
    rename_volume_noreplace:
        Option<unsafe extern "C" fn(*const c_char, *const c_char, *mut c_char, usize) -> c_int>,
}

#[cfg(feature = "rename-v1")]
static RENAME: RenameV1 = RenameV1 {
    abi_version: RENAME_ABI,
    rename_volume_noreplace: Some(plugin_rename_volume_noreplace),
};

/// Export the optional v1 atomic no-replace rename vtable.
///
/// # Safety
/// If `out` is non-null, it must be valid for writing a `*const RenameV1` pointer.
#[cfg(feature = "rename-v1")]
#[no_mangle]
pub unsafe extern "C" fn cubestor_shared_plugin_rename_v1(out: *mut *const RenameV1) -> c_int {
    ffi_catch_errno("cubestor_shared_plugin_rename_v1", || {
        if out.is_null() {
            return libc::EINVAL;
        }
        *out = &RENAME;
        0
    })
}

#[cfg(feature = "rename-v1")]
unsafe extern "C" fn plugin_rename_volume_noreplace(
    src: *const c_char,
    dst: *const c_char,
    err: *mut c_char,
    err_len: usize,
) -> c_int {
    ffi_catch_errno_with_err("plugin_rename_volume_noreplace", err, err_len, || {
        if src.is_null() || dst.is_null() {
            write_err(err, err_len, "missing volume name");
            return libc::EINVAL;
        }
        let (src, dst) = (CStr::from_ptr(src), CStr::from_ptr(dst));
        if !src.to_str().is_ok_and(valid_volume_name) || !dst.to_str().is_ok_and(valid_volume_name)
        {
            write_err(err, err_len, "invalid volume name");
            return libc::EINVAL;
        }
        let dir = match shared_dir() {
            Ok(dir) => dir,
            Err(_) => {
                write_err(err, err_len, "shared plugin is not initialized");
                return libc::EINVAL;
            }
        };
        match dir.rename_noreplace(src, dst) {
            Ok(()) => 0,
            Err(error) => {
                write_err(err, err_len, &format!("renameat2: {error}"));
                io_error_to_errno(&error)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    struct Guard {
        dir: std::path::PathBuf,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe { plugin_shutdown() };
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn init_dir(label: &str) -> Guard {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "cubestor-so-{label}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = CString::new(dir.to_str().unwrap()).unwrap();
        let mut err = [0u8; 256];
        let rc =
            unsafe { plugin_init(config.as_ptr(), err.as_mut_ptr() as *mut c_char, err.len()) };
        assert_eq!(rc, 0, "{}", String::from_utf8_lossy(&err));
        Guard { dir }
    }

    #[cfg(feature = "rename-v1")]
    #[test]
    fn plugin_filters_stages_and_validates_rename_before_the_syscall() {
        unsafe extern "C" fn collect(name: *const c_char, data: *mut c_void) -> c_int {
            let names = &mut *data.cast::<Vec<CString>>();
            names.push(CStr::from_ptr(name).to_owned());
            0
        }

        let _lock = TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let guard = init_dir("rename");
        std::fs::write(guard.dir.join(".import.stage"), b"stage").unwrap();
        std::fs::write(guard.dir.join(".imported"), b"visible").unwrap();
        let mut names = Vec::<CString>::new();
        // SAFETY: The callback receives a live Vec for this synchronous listing.
        let rc = unsafe { plugin_list_volumes(collect, std::ptr::addr_of_mut!(names).cast()) };
        assert_eq!(rc, 0);
        assert_eq!(names, [c".imported".to_owned()]);

        let stage = c".import.stage".as_ptr();
        for invalid in [std::ptr::null(), c".".as_ptr(), c"sub/vol".as_ptr()] {
            for (src, dst) in [(invalid, stage), (stage, invalid)] {
                // SAFETY: Inputs are null or static C strings; no error buffer is requested.
                let rc =
                    unsafe { plugin_rename_volume_noreplace(src, dst, std::ptr::null_mut(), 0) };
                assert_eq!(rc, libc::EINVAL);
            }
        }
    }

    #[test]
    fn stale_volume_and_directory_reopen() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let guard = init_dir("reopen");
        std::fs::write(guard.dir.join("vol"), b"hello-shared").unwrap();
        let name = CString::new("vol").unwrap();
        let mut err = [0u8; 256];
        let mut volume = std::ptr::null_mut();
        let rc = unsafe {
            plugin_open_volume(
                name.as_ptr(),
                1,
                &mut volume,
                err.as_mut_ptr() as *mut c_char,
                err.len(),
            )
        };
        assert_eq!(rc, 0, "{}", String::from_utf8_lossy(&err));
        unsafe { volume_ref(volume).unwrap().io.poison().unwrap() };
        let mut buf = [0u8; 12];
        let rc = unsafe { plugin_read_at(volume, 0, buf.as_mut_ptr(), buf.len()) };
        assert_eq!(rc, 0);
        assert_eq!(&buf, b"hello-shared");
        unsafe { plugin_close_volume(volume) };

        shared_dir().unwrap().poison().unwrap();
        assert_eq!(unsafe { control_sync_namespace() }, 0);
        let mut volume = std::ptr::null_mut();
        let rc = unsafe {
            plugin_open_volume(
                name.as_ptr(),
                0,
                &mut volume,
                err.as_mut_ptr() as *mut c_char,
                err.len(),
            )
        };
        assert_eq!(rc, 0, "{}", String::from_utf8_lossy(&err));
        let mut buf = [0u8; 12];
        let rc = unsafe { plugin_read_at(volume, 0, buf.as_mut_ptr(), buf.len()) };
        assert_eq!(rc, 0);
        assert_eq!(&buf, b"hello-shared");
        unsafe { plugin_close_volume(volume) };
    }

    #[test]
    fn ffi_catch_wrappers_isolate_panics_and_truncate_err_buffer() {
        assert_eq!(ffi_catch_errno("ok", || 0), 0);
        assert_eq!(ffi_catch_errno("boom", || panic!("kaboom")), libc::EIO);

        let mut err = [b'x' as c_char; 16];
        let rc = ffi_catch_errno_with_err("plugin_init", err.as_mut_ptr(), err.len(), || {
            panic!("very long panic message that must be truncated")
        });
        assert_eq!(rc, libc::EIO);
        assert_eq!(err[15], 0);
        let text = unsafe { CStr::from_ptr(err.as_ptr()) }.to_str().unwrap();
        assert_eq!(text.len(), 15);
        assert!(text.starts_with("panic in plugin"));

        // Edge cases: null buffer, err_len == 0, err_len == 1.
        assert_eq!(
            ffi_catch_errno_with_err("op", std::ptr::null_mut(), 32, || panic!("null err")),
            libc::EIO
        );
        let mut tiny = [b'z' as c_char; 1];
        assert_eq!(
            ffi_catch_errno_with_err("op", tiny.as_mut_ptr(), 0, || panic!("zero len")),
            libc::EIO
        );
        assert_eq!(tiny[0], b'z' as c_char);
        assert_eq!(
            ffi_catch_errno_with_err("op", tiny.as_mut_ptr(), 1, || panic!("one byte")),
            libc::EIO
        );
        assert_eq!(tiny[0], 0);

        ffi_catch_void("void_op", || panic!("void boom"));
    }

    #[test]
    fn extern_c_entries_catch_injected_panics_across_all_signature_kinds() {
        struct ResetPanicOp;
        impl Drop for ResetPanicOp {
            fn drop(&mut self) {
                TEST_PANIC_OP.with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _reset = ResetPanicOp;

        // 1. Exported symbol returning c_int without error buffer.
        TEST_PANIC_OP.with(|slot| *slot.borrow_mut() = Some("cubestor_shared_plugin_v1"));
        let mut vtable: *const PluginV1 = std::ptr::null();
        let rc = unsafe { cubestor_shared_plugin_v1(&mut vtable) };
        assert_eq!(rc, libc::EIO);
        assert!(vtable.is_null());

        // 2. Vtable entry returning c_int with err/err_len buffer.
        TEST_PANIC_OP.with(|slot| *slot.borrow_mut() = Some("plugin_init"));
        let mut err = [0 as c_char; 64];
        let rc = unsafe { plugin_init(c"/tmp".as_ptr(), err.as_mut_ptr(), err.len()) };
        assert_eq!(rc, libc::EIO);
        let msg = unsafe { CStr::from_ptr(err.as_ptr()) }.to_str().unwrap();
        assert!(
            msg.contains("panic in plugin_init"),
            "unexpected error message: {msg}"
        );

        // 3. Void-returning entries.
        TEST_PANIC_OP.with(|slot| *slot.borrow_mut() = Some("plugin_shutdown"));
        unsafe { plugin_shutdown() };

        TEST_PANIC_OP.with(|slot| *slot.borrow_mut() = Some("plugin_close_volume"));
        unsafe { plugin_close_volume(std::ptr::null_mut()) };
    }

    #[test]
    fn volume_io_and_pwrite_fd_reject_overflow_and_invalid_inputs() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let guard = init_dir("overflow");
        std::fs::write(guard.dir.join("vol"), b"hello").unwrap();
        let name = CString::new("vol").unwrap();
        let mut err = [0u8; 256];
        let mut volume = std::ptr::null_mut();
        let rc = unsafe {
            plugin_open_volume(
                name.as_ptr(),
                1,
                &mut volume,
                err.as_mut_ptr() as *mut c_char,
                err.len(),
            )
        };
        assert_eq!(rc, 0, "{}", String::from_utf8_lossy(&err));

        let mut buf = [0u8; 4];
        // u64::MAX + len overflows u64 -> EINVAL.
        assert_eq!(
            unsafe { plugin_read_at(volume, u64::MAX, buf.as_mut_ptr(), buf.len()) },
            libc::EINVAL
        );
        // i64::MAX + 1 overflows off_t -> EINVAL.
        assert_eq!(
            unsafe { plugin_write_at(volume, i64::MAX as u64, buf.as_ptr(), 1) },
            libc::EINVAL
        );
        // Null buffer with non-zero length -> EINVAL.
        assert_eq!(
            unsafe { plugin_read_at(volume, 0, std::ptr::null_mut(), 4) },
            libc::EINVAL
        );
        // Zero-length read with valid offset succeeds even with null buffer.
        assert_eq!(
            unsafe { plugin_read_at(volume, 0, std::ptr::null_mut(), 0) },
            0
        );

        // pwrite_fd overflow checks.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(guard.dir.join("vol"))
            .unwrap();
        assert_eq!(
            pwrite_fd(file.as_raw_fd(), b"abcd", u64::MAX)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            pwrite_fd(file.as_raw_fd(), b"a", i64::MAX as u64)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );

        unsafe { plugin_close_volume(volume) };
    }
}
