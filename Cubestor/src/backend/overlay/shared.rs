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

//! Volume-level shared storage. The directory implementation is in-process.
//! External stores use the same operations through a C ABI plugin.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::Arc;

use cubestor_fd_reopen::StableFd;

use super::format::{
    apply_local_header, header_load, local_header_written, valid_export_name, valid_storage_name,
    CubestorInfo, CUBESTOR_HEADER_SIZE,
};
use crate::core::{Error, Result};
use crate::io_util::{
    fdatasync_fd, fstat_fd, openat_fd, pread_full, punch_hole_or_zero, pwrite_full,
    renameat_noreplace,
};

/// What a shared store can do beyond ranged reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedCapabilities {
    /// Device writes may land in the shared store when the local disk is full.
    pub shared_fallback: bool,
}

/// One shared volume. The directory implementation also exposes its file
/// descriptor so the existing `pread` path stays in place. Plugins do not.
pub trait SharedVolume: Send + Sync {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()>;
    /// Return the byte length of the backend object, not the virtual volume size.
    fn get_size(&self) -> io::Result<u64>;
    fn sync_data(&self) -> io::Result<()>;
    fn raw_fd(&self) -> Option<RawFd> {
        None
    }
    /// Directory files release shared blocks with a hole punch. Plugin
    /// volumes keep the zero-fill discard path.
    fn can_punch_hole(&self) -> bool {
        false
    }
    /// `(st_dev, st_ino)` when this volume is a local file. Plugins return `None`.
    fn file_id(&self) -> io::Result<Option<(u64, u64)>> {
        Ok(None)
    }
    /// Grow or shrink the volume. Bytes added at the end read as zeros.
    fn set_size(&self, size_bytes: u64) -> io::Result<()> {
        let _ = size_bytes;
        Err(io::Error::from_raw_os_error(libc::ENOTSUP))
    }
    /// Exclusive advisory lock. With `nonblock`, a busy volume returns `Ok(false)`.
    fn lock_exclusive(&self, nonblock: bool) -> io::Result<bool> {
        let _ = nonblock;
        Err(io::Error::from_raw_os_error(libc::ENOTSUP))
    }
    fn unlock(&self) -> io::Result<()> {
        Ok(())
    }
    /// Discard `len` bytes at `offset` and keep the file size.
    /// Make a range read as zero. Releasing physical storage is optional.
    fn zero_range(&self, offset: u64, len: u64) -> io::Result<()> {
        let _ = (offset, len);
        Err(io::Error::from_raw_os_error(libc::ENOTSUP))
    }
}

/// Opens shared volumes by export name.
pub trait SharedStore: Send + Sync {
    fn capabilities(&self) -> SharedCapabilities;
    fn open_volume(&self, name: &str, writable: bool) -> Result<Box<dyn SharedVolume>>;
    fn list_volumes(&self) -> Result<Vec<String>>;
    /// Create a new regular volume of `len` bytes. Fails when the name exists.
    fn create_volume(&self, name: &str, len: u64) -> Result<Box<dyn SharedVolume>> {
        let _ = (name, len);
        Err(Error::enotsup("shared store cannot create volumes"))
    }
    /// Remove one volume. `Ok(false)` means the name was already absent.
    fn remove_volume(&self, name: &str) -> Result<bool> {
        let _ = name;
        Err(Error::enotsup("shared store cannot remove volumes"))
    }
    /// Clone an existing volume to a new name (e.g., via reflink or copy_file_range).
    /// Returns `ENOTSUP` when the store does not support fast server-side cloning.
    fn clone_volume(&self, src: &str, dst: &str) -> Result<()> {
        let _ = (src, dst);
        Err(Error::enotsup("shared store cannot clone volumes"))
    }
    /// Whether this store implements the no-replace operation. The underlying
    /// filesystem may still reject it at runtime.
    fn supports_rename_noreplace(&self) -> bool {
        false
    }
    /// Atomically move src to dst. Never replace an existing destination
    /// (EEXIST), or emulate this with a separate lookup and rename.
    fn rename_volume_noreplace(&self, _src: &str, _dst: &str) -> Result<()> {
        Err(Error::enotsup(
            "shared store cannot atomically rename volumes",
        ))
    }
    /// Persist a create, rename or remove. Stores without a namespace succeed.
    fn sync_namespace(&self) -> Result<()> {
        Ok(())
    }
}

/// Read a shared volume. NBD and NVMe both enter through here.
pub fn volume_read(volume: &dyn SharedVolume, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    let _shared = crate::perf::enter_stage(crate::perf::Stage::Shared);
    volume.read_at(offset, buf)
}

/// Write a shared volume. NBD and NVMe both enter through here.
pub fn volume_write(volume: &dyn SharedVolume, offset: u64, buf: &[u8]) -> io::Result<()> {
    let _shared = crate::perf::enter_stage(crate::perf::Stage::Shared);
    volume.write_at(offset, buf)
}

/// Flush a shared volume.
pub fn volume_sync(volume: &dyn SharedVolume) -> io::Result<()> {
    let _shared = crate::perf::enter_stage(crate::perf::Stage::Shared);
    volume.sync_data()
}

/// Same header decode as [`crate::io_util::read_header`], using ranged reads.
pub fn read_volume_header(volume: &dyn SharedVolume) -> Result<CubestorInfo> {
    let mut raw = [0u8; CUBESTOR_HEADER_SIZE];
    volume_read(volume, 0, &mut raw).map_err(|e| Error::from_io("read header", e))?;
    let mut info = header_load(&raw)?;
    let mut local = [0u8; CUBESTOR_HEADER_SIZE];
    volume_read(volume, info.local_header_begin, &mut local)
        .map_err(|e| Error::from_io("read local header", e))?;
    if local_header_written(&local) {
        apply_local_header(&mut info, &local)?;
    }
    Ok(info)
}

/// How many data blocks fit in a file of `len` bytes.
pub fn blocks_in_file(len: u64, data_begin: u64, block_size: u32) -> Result<u32> {
    if block_size == 0 {
        return Err(Error::einval("block size is zero"));
    }
    if len < data_begin {
        return Ok(0);
    }
    let blocks = (len - data_begin) / u64::from(block_size);
    u32::try_from(blocks).map_err(|_| Error::eio("shared file is too large"))
}

/// In-process shared directory. This is the production path for a POSIX
/// directory, including one backed by JuiceFS.
pub struct DirectoryShared {
    dir: StableFd,
}

/// One file in a [`DirectoryShared`] directory.
pub struct DirectoryVolume {
    io: StableFd,
}

impl DirectoryShared {
    pub fn open(dir: &Path) -> Result<Self> {
        let dir = StableFd::open(
            dir.to_path_buf(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            0,
            true,
        )
        .map_err(|e| Error::from_io(&format!("open {}", dir.display()), e))?;
        Ok(Self { dir })
    }

    /// Open `name` inside this directory. `flags` are passed to `openat`.
    pub fn open_file(&self, name: &str, flags: i32, mode: u32) -> io::Result<DirectoryVolume> {
        if !valid_storage_name(name) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let path = self.dir.path().join(name);
        let fd = self
            .dir
            .with_fd(|dirfd| openat_fd(dirfd, name, flags, mode))?;
        Ok(DirectoryVolume {
            io: StableFd::adopt(fd, path, flags, false)?,
        })
    }
}

impl SharedStore for DirectoryShared {
    fn supports_rename_noreplace(&self) -> bool {
        true
    }

    fn rename_volume_noreplace(&self, src: &str, dst: &str) -> Result<()> {
        if !valid_storage_name(src) || !valid_storage_name(dst) {
            return Err(Error::einval("invalid shared volume name"));
        }
        // Pin the directory for both names. A failed RPC to a mounted
        // filesystem may have committed; do not replay a namespace change.
        let fd = self.dir.fd_guard();
        renameat_noreplace(fd.as_raw_fd(), Path::new(src), Path::new(dst))
            .map_err(|e| Error::from_io(&format!("rename shared {src} to {dst}"), e))
    }

    fn capabilities(&self) -> SharedCapabilities {
        SharedCapabilities {
            shared_fallback: true,
        }
    }

    fn open_volume(&self, name: &str, writable: bool) -> Result<Box<dyn SharedVolume>> {
        let flags = (if writable {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        }) | libc::O_CLOEXEC
            | libc::O_NOCTTY
            | libc::O_NOFOLLOW;
        let volume = self
            .open_file(name, flags, 0)
            .map_err(|e| Error::from_io(&format!("open shared {name}"), e))?;
        let fd = volume.fd_guard();
        let stat = fstat_fd(fd.as_raw_fd())
            .map_err(|e| Error::from_io(&format!("fstat shared {name}"), e))?;
        if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(Error::einval(format!(
                "shared {name} is not a regular file"
            )));
        }
        Ok(Box::new(volume))
    }

    fn list_volumes(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        // Opening "." via `openat` creates an independent directory fd with its
        // own cursor so repeated or concurrent listings do not interfere.
        let owned = self
            .dir
            .with_fd(|dirfd| {
                openat_fd(
                    dirfd,
                    ".",
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                    0,
                )
            })
            .map_err(|e| Error::from_io("list shared volumes", e))?;
        // `fdopendir` takes ownership of the descriptor.
        let fd = owned.into_raw_fd();
        // SAFETY: `fd` is a valid open directory descriptor transferred to `fdopendir`.
        let dir = unsafe { libc::fdopendir(fd) };
        if dir.is_null() {
            // SAFETY: `fdopendir` failed so ownership of `fd` remains with us.
            unsafe { libc::close(fd) };
            return Err(Error::from_io(
                "list shared volumes",
                io::Error::last_os_error(),
            ));
        }
        loop {
            // SAFETY: Resetting thread-local errno before `readdir` distinguishes EOF from error.
            unsafe { *libc::__errno_location() = 0 };
            // SAFETY: `dir` is exclusively owned by this call until `closedir`.
            let ent = unsafe { libc::readdir(dir) };
            if ent.is_null() {
                // SAFETY: Reading thread-local errno and closing `dir` once.
                let err = unsafe { *libc::__errno_location() };
                unsafe { libc::closedir(dir) };
                if err != 0 {
                    return Err(Error::new(err, "readdir shared directory failed"));
                }
                break;
            }
            // SAFETY: `ent` is non-null and `d_name` is NUL-terminated per POSIX.
            let c_name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let Ok(name) = c_name.to_str() else {
                continue;
            };
            if !valid_export_name(name) {
                continue;
            }
            names.push(name.to_string());
        }
        names.sort();
        names.dedup();
        Ok(names)
    }

    fn create_volume(&self, name: &str, len: u64) -> Result<Box<dyn SharedVolume>> {
        let volume = self
            .open_file(
                name,
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                0o644,
            )
            .map_err(|error| Error::from_io(&format!("create shared {name}"), error))?;
        if let Err(error) = volume.set_size(len) {
            drop(volume);
            let _ = self.remove_volume(name);
            return Err(Error::from_io(&format!("truncate shared {name}"), error));
        }
        Ok(Box::new(volume))
    }

    fn remove_volume(&self, name: &str) -> Result<bool> {
        if !valid_storage_name(name) {
            return Err(Error::einval("invalid shared volume name"));
        }
        let c_name = CString::new(name).map_err(|_| Error::einval("volume name contains NUL"))?;
        // SAFETY: `libc::stat` is a plain C struct initialized by `fstatat` below.
        let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
        let stat_result = self.dir.with_fd(|dirfd| {
            // SAFETY: `dirfd` is a live directory fd and `c_name` is NUL-terminated.
            let rc = unsafe {
                libc::fstatat(dirfd, c_name.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW)
            };
            if rc != 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
        if let Err(error) = stat_result {
            if error.raw_os_error() == Some(libc::ENOENT) {
                return Ok(false);
            }
            return Err(Error::from_io(&format!("stat shared {name}"), error));
        }
        if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(Error::einval(format!(
                "shared {name} is not a regular file"
            )));
        }
        let unlink_result = self.dir.with_fd(|dirfd| {
            // SAFETY: `dirfd` is a live directory fd and `c_name` is NUL-terminated.
            if unsafe { libc::unlinkat(dirfd, c_name.as_ptr(), 0) } != 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
        if let Err(error) = unlink_result {
            if error.raw_os_error() == Some(libc::ENOENT) {
                return Ok(false);
            }
            return Err(Error::from_io(&format!("unlink shared {name}"), error));
        }
        Ok(true)
    }

    fn sync_namespace(&self) -> Result<()> {
        self.dir
            .with_fd(|dirfd| loop {
                // SAFETY: `dirfd` is a live open directory descriptor.
                if unsafe { libc::fsync(dirfd) } == 0 {
                    return Ok(());
                }
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            })
            .map_err(|e| Error::from_io("fsync shared directory", e))
    }
}

impl DirectoryVolume {
    /// Clone a reference-counted handle to the current descriptor so it stays
    /// open even if another thread concurrently replaces it via `reopen`.
    pub fn fd_guard(&self) -> Arc<OwnedFd> {
        self.io.fd_guard()
    }

    /// Consume `self` and return an owned file descriptor without panicking.
    ///
    /// If another `Arc<OwnedFd>` guard is still alive, duplicates the descriptor
    /// via `libc::dup` and propagates any OS error.
    pub fn try_into_fd(self) -> io::Result<OwnedFd> {
        self.io.try_into_fd()
    }

    #[deprecated(note = "use `fd_guard()` to keep the descriptor alive across concurrent reopen")]
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd_guard().as_raw_fd()
    }

    #[deprecated(
        note = "use `try_into_fd()` to handle descriptor duplication errors without panicking"
    )]
    pub fn into_fd(self) -> OwnedFd {
        self.try_into_fd().unwrap_or_else(|err| {
            panic!("dup shared volume fd: {err}");
        })
    }
}

impl SharedVolume for DirectoryVolume {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.io.with_fd(|fd| pread_full(fd, buf, offset))
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.io.with_fd(|fd| pwrite_full(fd, buf, offset))
    }

    fn get_size(&self) -> io::Result<u64> {
        self.io.with_fd(|fd| Ok(fstat_fd(fd)?.st_size as u64))
    }

    fn sync_data(&self) -> io::Result<()> {
        self.io.with_fd(fdatasync_fd)
    }

    fn can_punch_hole(&self) -> bool {
        true
    }

    fn file_id(&self) -> io::Result<Option<(u64, u64)>> {
        self.io.with_fd(|fd| {
            let stat = fstat_fd(fd)?;
            Ok(Some((stat.st_dev as u64, stat.st_ino as u64)))
        })
    }

    fn set_size(&self, size_bytes: u64) -> io::Result<()> {
        self.io.with_fd(|fd| {
            // SAFETY: `fd` is a live open regular file descriptor for this call.
            if unsafe { libc::ftruncate(fd, size_bytes as libc::off_t) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })
    }

    fn lock_exclusive(&self, nonblock: bool) -> io::Result<bool> {
        self.io.lock_exclusive(nonblock)
    }

    fn unlock(&self) -> io::Result<()> {
        self.io.unlock()
    }

    fn zero_range(&self, offset: u64, len: u64) -> io::Result<()> {
        self.io.with_fd(|fd| punch_hole_or_zero(fd, offset, len))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::io_util::open_path;

    #[test]
    fn plugin_local_header_error_preserves_errno() {
        struct FailingVolume(CubestorInfo);
        impl SharedVolume for FailingVolume {
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                if offset == 0 {
                    self.0.store(buf.try_into().unwrap());
                    return Ok(());
                }
                assert_eq!(offset, self.0.local_header_begin);
                Err(io::Error::from_raw_os_error(libc::EACCES))
            }
            fn write_at(&self, _: u64, _: &[u8]) -> io::Result<()> {
                unreachable!()
            }
            fn get_size(&self) -> io::Result<u64> {
                Ok(self.0.data_begin)
            }
            fn sync_data(&self) -> io::Result<()> {
                unreachable!()
            }
        }

        let volume = FailingVolume(CubestorInfo::new_empty(4096, "vol", "").unwrap());
        let err = read_volume_header(&volume).unwrap_err();
        assert_eq!(err.errno, libc::EACCES);
        assert!(err.message.contains("read local header"));
    }

    #[test]
    fn directory_shared_list_volumes_is_repeatable() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "cubestor-shared-list-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("vol-a"), b"a").unwrap();
        std::fs::write(dir.join("vol-b"), b"b").unwrap();

        let store = DirectoryShared::open(&dir).unwrap();
        let expected = vec!["vol-a".to_string(), "vol-b".to_string()];
        assert_eq!(store.list_volumes().unwrap(), expected);
        assert_eq!(store.list_volumes().unwrap(), expected);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir(label: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("cubestor-{label}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn stale_shared_read_reopens_and_keeps_bytes() {
        let dir = temp_dir("reopen");
        let path = dir.join("vol");
        std::fs::write(&path, b"hello-shared").unwrap();
        let store = DirectoryShared::open(&dir).unwrap();
        let volume = store
            .open_file("vol", libc::O_RDWR | libc::O_CLOEXEC, 0)
            .unwrap();
        volume.io.poison().unwrap();
        let mut buf = [0u8; 12];
        volume_read(&volume, 0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello-shared");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_read_refuses_a_replaced_inode() {
        let dir = temp_dir("identity");
        let path = dir.join("vol");
        std::fs::write(&path, b"original-bytes").unwrap();
        let store = DirectoryShared::open(&dir).unwrap();
        let volume = store
            .open_file("vol", libc::O_RDWR | libc::O_CLOEXEC, 0)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"replaced-bytes").unwrap();
        volume.io.poison().unwrap();
        let mut buf = [0u8; 15];
        let err = volume.read_at(0, &mut buf).unwrap_err();
        assert!(
            err.to_string().contains("identity"),
            "unexpected error {err}"
        );
        assert_ne!(&buf[..], b"replaced-bytes".as_slice());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn short_read_is_not_retried() {
        let dir = temp_dir("eio");
        std::fs::write(dir.join("empty"), b"").unwrap();
        let store = DirectoryShared::open(&dir).unwrap();
        let volume = store
            .open_file("empty", libc::O_RDWR | libc::O_CLOEXEC, 0)
            .unwrap();
        let started = Instant::now();
        let err = volume.read_at(0, &mut [0u8; 4]).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "elapsed {:?}",
            started.elapsed()
        );
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_directory_fd_reopens_for_sync_and_open() {
        let dir = temp_dir("dirstale");
        std::fs::write(dir.join("vol"), b"dir-ok").unwrap();
        let store = DirectoryShared::open(&dir).unwrap();
        store.dir.poison().unwrap();
        store.sync_namespace().unwrap();
        let volume = store
            .open_file("vol", libc::O_RDONLY | libc::O_CLOEXEC, 0)
            .unwrap();
        let mut buf = [0u8; 6];
        volume.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"dir-ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopen_keeps_an_exclusive_lock() {
        let dir = temp_dir("lock");
        let path = dir.join("vol");
        std::fs::write(&path, b"01234567").unwrap();
        let store = DirectoryShared::open(&dir).unwrap();
        let volume = store
            .open_file("vol", libc::O_RDWR | libc::O_CLOEXEC, 0)
            .unwrap();
        assert!(volume.lock_exclusive(true).unwrap());
        volume.io.poison().unwrap();
        volume.write_at(0, b"ABCDEFGH").unwrap();
        let other = open_path(&path, libc::O_RDWR | libc::O_CLOEXEC, 0).unwrap();
        let rc = unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::EAGAIN)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_reads_survive_a_stale_descriptor() {
        let dir = temp_dir("concurrent");
        std::fs::write(dir.join("vol"), b"ABCDEFGH").unwrap();
        let store = DirectoryShared::open(&dir).unwrap();
        let volume = Arc::new(
            store
                .open_file("vol", libc::O_RDWR | libc::O_CLOEXEC, 0)
                .unwrap(),
        );
        let mut threads = Vec::new();
        for _ in 0..4 {
            let volume = Arc::clone(&volume);
            threads.push(thread::spawn(move || {
                let mut buf = [0u8; 8];
                for _ in 0..80 {
                    volume_read(volume.as_ref(), 0, &mut buf).unwrap();
                    assert_eq!(&buf, b"ABCDEFGH");
                }
            }));
        }
        volume.io.poison().unwrap();
        for thread in threads {
            thread.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fd_guard_stays_valid_across_concurrent_reopen() {
        let dir = temp_dir("fd-guard");
        std::fs::write(dir.join("vol"), b"guard-keeps-fd-alive").unwrap();
        let store = DirectoryShared::open(&dir).unwrap();
        let volume = store
            .open_file("vol", libc::O_RDWR | libc::O_CLOEXEC, 0)
            .unwrap();

        let guard = volume.fd_guard();
        let old_raw = guard.as_raw_fd();

        // Poison and reopen the volume so `StableFd` replaces the slot fd.
        volume.io.poison().unwrap();
        let mut reopened_buf = [0u8; 20];
        volume.read_at(0, &mut reopened_buf).unwrap();
        assert_eq!(&reopened_buf, b"guard-keeps-fd-alive");
        assert_ne!(volume.fd_guard().as_raw_fd(), old_raw);

        // The earlier `guard` must still refer to a live, readable descriptor.
        let mut guard_buf = [0u8; 20];
        pread_full(guard.as_raw_fd(), &mut guard_buf, 0).unwrap();
        assert_eq!(&guard_buf, b"guard-keeps-fd-alive");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn try_into_fd_returns_err_on_dup_failure_without_panicking() {
        const CHILD_ENV: &str = "CUBESTOR_TEST_TRY_INTO_FD_DUP_EMFILE";
        if std::env::var_os(CHILD_ENV).is_none() {
            let exe = std::env::current_exe().unwrap();
            let output = std::process::Command::new(exe)
                .env(CHILD_ENV, "1")
                .arg("--exact")
                .arg("backend::overlay::shared::tests::try_into_fd_returns_err_on_dup_failure_without_panicking")
                .arg("--test-threads=1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated dup-EMFILE child failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let dir = temp_dir("try-into-fd-emfile");
        std::fs::write(dir.join("vol"), b"emfile-test").unwrap();
        let store = DirectoryShared::open(&dir).unwrap();
        let volume = store
            .open_file("vol", libc::O_RDWR | libc::O_CLOEXEC, 0)
            .unwrap();
        // Hold an extra guard so `Arc::try_unwrap` fails and `try_into_fd` falls back to `dup`.
        let guard = volume.fd_guard();

        // Lower soft `RLIMIT_NOFILE` to force `libc::dup` to fail with `EMFILE`.
        let mut orig_limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `orig_limit` is a valid mutable `rlimit` struct.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut orig_limit) },
            0
        );
        let tight = libc::rlimit {
            rlim_cur: (guard.as_raw_fd() as libc::rlim_t) + 1,
            rlim_max: orig_limit.rlim_max,
        };
        // SAFETY: Lowering `rlim_cur` within `rlim_max` is permitted without root.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &tight) }, 0);

        // Fill any free lower fd slots so `dup` has no available descriptor below `rlim_cur`.
        let mut fillers = Vec::new();
        loop {
            // SAFETY: `guard` is a valid open descriptor.
            let fd = unsafe { libc::dup(guard.as_raw_fd()) };
            if fd < 0 {
                break;
            }
            // SAFETY: `fd >= 0` is owned exclusively here.
            fillers.push(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) });
        }

        let err = volume
            .try_into_fd()
            .expect_err("expected EMFILE error from dup");
        assert_eq!(err.raw_os_error(), Some(libc::EMFILE));

        drop(fillers);
        drop(guard);
        // SAFETY: Restoring the original soft limit.
        let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &orig_limit) };
        let _ = std::fs::remove_dir_all(&dir);
    }
}
