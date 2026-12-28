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

//! Synchronous client. Cubestor's shared store calls are blocking.

use std::io;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::net::TcpListener;
use tonic::transport::Channel;

use crate::proto::shared_fs_client::SharedFsClient;
use crate::proto::shared_fs_server::SharedFsServer;
use crate::proto::{
    CreateVolumeRequest, Empty, GetSizeRequest, LockVolumeRequest, OpenVolumeRequest,
    ReadAtRequest, RemoveVolumeRequest, RenameVolumeNoReplaceRequest, SetSizeRequest,
    VolumeRequest, WriteAtRequest, ZeroRangeRequest,
};
use crate::service::{FsService, DEFAULT_MAX_OPEN_VOLUMES, IMPORT_PREFIX};

const CHUNK: usize = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);
const HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
const CONCURRENCY_LIMIT_PER_CONNECTION: usize = 64;

/// Lazily initializes the process-wide client Tokio runtime. Must only be
/// called after `fork()` / `daemonize()` so the parent stays single-threaded.
fn shared_runtime() -> io::Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    static INIT_LOCK: Mutex<()> = Mutex::new(());

    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let _guard = INIT_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let built = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("grpc-client-rt")
        .enable_all()
        .build()?;
    let _ = RUNTIME.set(built);
    Ok(RUNTIME.get().expect("shared runtime initialized"))
}

fn make_request<T>(payload: T, timeout: Option<Duration>) -> tonic::Request<T> {
    let mut request = tonic::Request::new(payload);
    if let Some(limit) = timeout {
        request.set_timeout(limit);
    }
    request
}

#[derive(Clone)]
pub struct BlockingClient {
    runtime: &'static tokio::runtime::Runtime,
    client: SharedFsClient<Channel>,
    rpc_timeout: Duration,
    close_timeout: Duration,
}

impl BlockingClient {
    pub fn connect(endpoint: &str) -> io::Result<Self> {
        Self::connect_inner(
            endpoint,
            CONNECT_TIMEOUT,
            DEFAULT_RPC_TIMEOUT,
            DEFAULT_CLOSE_TIMEOUT,
        )
    }

    fn connect_inner(
        endpoint: &str,
        connect_timeout: Duration,
        rpc_timeout: Duration,
        close_timeout: Duration,
    ) -> io::Result<Self> {
        let runtime = shared_runtime()?;
        let url = endpoint_url(endpoint);
        let client = runtime.block_on(connect_channel(&url, connect_timeout))?;
        Ok(Self {
            runtime,
            client,
            rpc_timeout,
            close_timeout,
        })
    }

    pub fn capabilities(&self) -> io::Result<u32> {
        let mut client = self.client.clone();
        let req = make_request(Empty {}, Some(self.rpc_timeout));
        let response = self.call(async move { client.capabilities(req).await })?;
        check(response.errno, &response.message)?;
        Ok(response.caps)
    }

    pub fn list_volumes(&self) -> io::Result<Vec<String>> {
        let mut client = self.client.clone();
        let req = make_request(Empty {}, Some(self.rpc_timeout));
        let mut response = self.call(async move { client.list_volumes(req).await })?;
        check(response.errno, &response.message)?;
        // Older servers may expose staging files left by a newer server.
        response
            .names
            .retain(|name| !name.starts_with(IMPORT_PREFIX));
        Ok(response.names)
    }

    pub fn open_volume(&self, name: &str, writable: bool) -> io::Result<u64> {
        let mut client = self.client.clone();
        let req = make_request(
            OpenVolumeRequest {
                name: name.to_string(),
                writable,
            },
            Some(self.rpc_timeout),
        );
        let response = self.call(async move { client.open_volume(req).await })?;
        check(response.errno, &response.message)?;
        Ok(response.volume)
    }

    pub fn read_at(&self, volume: u64, mut offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut rest = buf;
        while !rest.is_empty() {
            let n = rest.len().min(CHUNK);
            let mut client = self.client.clone();
            let req = make_request(
                ReadAtRequest {
                    volume,
                    offset,
                    length: n as u32,
                },
                Some(self.rpc_timeout),
            );
            let response = self.call(async move { client.read_at(req).await })?;
            check(response.errno, &response.message)?;
            if response.data.len() != n {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("short read: got {} of {n}", response.data.len()),
                ));
            }
            rest[..n].copy_from_slice(&response.data);
            rest = &mut rest[n..];
            offset += n as u64;
        }
        Ok(())
    }

    pub fn write_at(&self, volume: u64, mut offset: u64, buf: &[u8]) -> io::Result<()> {
        let mut rest = buf;
        while !rest.is_empty() {
            let n = rest.len().min(CHUNK);
            let data = rest[..n].to_vec();
            let mut client = self.client.clone();
            let req = make_request(
                WriteAtRequest {
                    volume,
                    offset,
                    data,
                },
                Some(self.rpc_timeout),
            );
            let response = self.call(async move { client.write_at(req).await })?;
            check(response.errno, &response.message)?;
            rest = &rest[n..];
            offset += n as u64;
        }
        Ok(())
    }

    pub fn get_size(&self, volume: u64) -> io::Result<u64> {
        let mut client = self.client.clone();
        let req = make_request(GetSizeRequest { volume }, Some(self.rpc_timeout));
        let response = self.call(async move { client.get_size(req).await })?;
        check(response.errno, &response.message)?;
        Ok(response.size_bytes)
    }

    pub fn sync_data(&self, volume: u64) -> io::Result<()> {
        let mut client = self.client.clone();
        let req = make_request(VolumeRequest { volume }, Some(self.rpc_timeout));
        let response = self.call(async move { client.sync_data(req).await })?;
        check(response.errno, &response.message)
    }

    pub fn create_volume(&self, name: &str, size_bytes: u64) -> io::Result<u64> {
        let mut client = self.client.clone();
        let req = make_request(
            CreateVolumeRequest {
                name: name.to_string(),
                size_bytes,
            },
            Some(self.rpc_timeout),
        );
        let response = self.call(async move { client.create_volume(req).await })?;
        check(response.errno, &response.message)?;
        Ok(response.volume)
    }

    pub fn remove_volume(&self, name: &str) -> io::Result<bool> {
        let mut client = self.client.clone();
        let req = make_request(
            RemoveVolumeRequest {
                name: name.to_string(),
            },
            Some(self.rpc_timeout),
        );
        let response = self.call(async move { client.remove_volume(req).await })?;
        check(response.errno, &response.message)?;
        Ok(response.removed)
    }

    /// Send once: a transport error does not establish whether the move committed.
    pub fn rename_volume_noreplace(&self, src: &str, dst: &str) -> io::Result<()> {
        let mut client = self.client.clone();
        let req = make_request(
            RenameVolumeNoReplaceRequest {
                src: src.to_string(),
                dst: dst.to_string(),
            },
            Some(self.rpc_timeout),
        );
        let response = self.call(async move { client.rename_volume_no_replace(req).await })?;
        check(response.errno, &response.message)
    }

    pub fn set_size(&self, volume: u64, size_bytes: u64) -> io::Result<()> {
        let mut client = self.client.clone();
        let req = make_request(
            SetSizeRequest { volume, size_bytes },
            Some(self.rpc_timeout),
        );
        let response = self.call(async move { client.set_size(req).await })?;
        check(response.errno, &response.message)
    }

    pub fn lock_volume(&self, volume: u64, nonblock: bool) -> io::Result<()> {
        let mut client = self.client.clone();
        // Blocking flock cannot be cancelled inside spawn_blocking; rely on
        // TCP/HTTP2 keepalives for dead-peer detection instead of an RPC timeout.
        let timeout = nonblock.then_some(self.rpc_timeout);
        let req = make_request(LockVolumeRequest { volume, nonblock }, timeout);
        let response =
            self.call_with_timeout(timeout, async move { client.lock_volume(req).await })?;
        check(response.errno, &response.message)
    }

    pub fn unlock_volume(&self, volume: u64) -> io::Result<()> {
        let mut client = self.client.clone();
        let req = make_request(VolumeRequest { volume }, Some(self.rpc_timeout));
        let response = self.call(async move { client.unlock_volume(req).await })?;
        check(response.errno, &response.message)
    }

    pub fn zero_range(&self, volume: u64, offset: u64, length: u64) -> io::Result<()> {
        let mut client = self.client.clone();
        let req = make_request(
            ZeroRangeRequest {
                volume,
                offset,
                length,
            },
            Some(self.rpc_timeout),
        );
        let response = self.call(async move { client.zero_range(req).await })?;
        check(response.errno, &response.message)
    }

    pub fn sync_namespace(&self) -> io::Result<()> {
        let mut client = self.client.clone();
        let req = make_request(Empty {}, Some(self.rpc_timeout));
        let response = self.call(async move { client.sync_namespace(req).await })?;
        check(response.errno, &response.message)
    }

    pub fn close_volume(&self, volume: u64) -> io::Result<()> {
        let mut client = self.client.clone();
        let timeout = Some(self.close_timeout);
        let req = make_request(VolumeRequest { volume }, timeout);
        let response =
            self.call_with_timeout(timeout, async move { client.close_volume(req).await })?;
        check(response.errno, &response.message)
    }

    fn call<T, F>(&self, future: F) -> io::Result<T>
    where
        F: std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    {
        self.call_with_timeout(Some(self.rpc_timeout), future)
    }

    fn call_with_timeout<T, F>(&self, timeout: Option<Duration>, future: F) -> io::Result<T>
    where
        F: std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    {
        match timeout {
            Some(limit) => match self
                .runtime
                .block_on(async move { tokio::time::timeout(limit, future).await })
            {
                Ok(result) => result
                    .map(|resp| resp.into_inner())
                    .map_err(tonic_status_io),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("shared grpc rpc timed out after {limit:?}"),
                )),
            },
            None => self
                .runtime
                .block_on(future)
                .map(|resp| resp.into_inner())
                .map_err(tonic_status_io),
        }
    }
}

pub fn spawn(dir: &std::path::Path) -> io::Result<String> {
    spawn_with_limit(dir, DEFAULT_MAX_OPEN_VOLUMES)
}

fn spawn_with_limit(dir: &std::path::Path, max_open_volumes: usize) -> io::Result<String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let dir = dir.to_path_buf();
    std::thread::Builder::new()
        .name("shared-fs-grpc".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("shared-fs grpc runtime");
            runtime.block_on(async move {
                let incoming = TcpListener::from_std(listener).expect("shared-fs grpc listener");
                serve_listener_with_limit(dir, incoming, max_open_volumes)
                    .await
                    .expect("shared-fs grpc server");
            });
        })?;
    Ok(format!("http://{addr}"))
}

pub async fn serve_listener(dir: std::path::PathBuf, incoming: TcpListener) -> io::Result<()> {
    serve_listener_with_limit(dir, incoming, DEFAULT_MAX_OPEN_VOLUMES).await
}

async fn serve_listener_with_limit(
    dir: std::path::PathBuf,
    incoming: TcpListener,
    max_open_volumes: usize,
) -> io::Result<()> {
    let service = FsService::open_with_limit(&dir, max_open_volumes)?;
    let incoming =
        tonic::transport::server::TcpIncoming::from_listener(incoming, true, Some(TCP_KEEPALIVE))
            .map_err(io::Error::other)?;
    tonic::transport::Server::builder()
        .concurrency_limit_per_connection(CONCURRENCY_LIMIT_PER_CONNECTION)
        .http2_keepalive_interval(Some(HTTP2_KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(HTTP2_KEEPALIVE_TIMEOUT))
        .add_service(
            SharedFsServer::new(service)
                .max_decoding_message_size(8 * 1024 * 1024)
                .max_encoding_message_size(8 * 1024 * 1024),
        )
        .serve_with_incoming(incoming)
        .await
        .map_err(io::Error::other)
}

fn endpoint_url(endpoint: &str) -> String {
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        endpoint.to_string()
    } else {
        format!("http://{endpoint}")
    }
}

async fn connect_channel(
    url: &str,
    connect_timeout: Duration,
) -> io::Result<SharedFsClient<Channel>> {
    let endpoint = Channel::from_shared(url.to_string())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?
        .tcp_nodelay(true)
        .connect_timeout(connect_timeout)
        .tcp_keepalive(Some(TCP_KEEPALIVE))
        .http2_keep_alive_interval(HTTP2_KEEPALIVE_INTERVAL)
        .keep_alive_timeout(HTTP2_KEEPALIVE_TIMEOUT)
        .keep_alive_while_idle(true);
    let start = std::time::Instant::now();
    loop {
        let remaining = connect_timeout
            .saturating_sub(start.elapsed())
            .max(Duration::from_millis(1));
        match tokio::time::timeout(remaining, endpoint.connect()).await {
            Ok(Ok(channel)) => {
                return Ok(SharedFsClient::new(channel)
                    .max_decoding_message_size(8 * 1024 * 1024)
                    .max_encoding_message_size(8 * 1024 * 1024))
            }
            Ok(Err(error)) => {
                let left = connect_timeout.saturating_sub(start.elapsed());
                if left.is_zero() {
                    return Err(transport_io(error));
                }
                tokio::time::sleep(left.min(Duration::from_millis(20))).await;
                if start.elapsed() >= connect_timeout {
                    return Err(transport_io(error));
                }
            }
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("shared grpc connect timed out after {connect_timeout:?}"),
                ));
            }
        }
    }
}

fn check(code: i32, message: &str) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        let _ = message;
        Err(io::Error::from_raw_os_error(code))
    }
}

fn tonic_status_io(status: tonic::Status) -> io::Error {
    let is_timeout = status.code() == tonic::Code::DeadlineExceeded
        || (status.code() == tonic::Code::Cancelled
            && status.message().to_ascii_lowercase().contains("timeout"));
    let kind = if is_timeout {
        io::ErrorKind::TimedOut
    } else {
        io::ErrorKind::ConnectionRefused
    };
    io::Error::new(kind, status.to_string())
}

fn transport_io(error: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionRefused, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_hidden_import_without_overwriting_an_existing_volume() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("cubestor-grpc-import-{stamp}"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("existing"), b"original").unwrap();
        let client = BlockingClient::connect(&spawn(&dir).unwrap()).unwrap();
        let caps = client.capabilities().unwrap();
        assert_ne!(caps & crate::CAP_RENAME_NOREPLACE, 0);

        let stage = ".import.pending";
        let id = client.create_volume(stage, 3).unwrap();
        client.write_at(id, 0, b"new").unwrap();
        client.close_volume(id).unwrap();
        assert_eq!(client.list_volumes().unwrap(), ["existing"]);
        let err = client
            .rename_volume_noreplace(stage, "existing")
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EEXIST));
        assert_eq!(std::fs::read(dir.join("existing")).unwrap(), b"original");
        assert_eq!(std::fs::read(dir.join(stage)).unwrap(), b"new");

        client.rename_volume_noreplace(stage, "published").unwrap();
        assert!(!dir.join(stage).exists());
        assert_eq!(std::fs::read(dir.join("published")).unwrap(), b"new");
        assert_eq!(client.list_volumes().unwrap(), ["existing", "published"]);
        let id = client.create_volume(stage, 0).unwrap();
        client.close_volume(id).unwrap();
        assert!(client.remove_volume(stage).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn forwards_read_write_sync_and_namespace_operations() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("cubestor-grpc-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mut header = vec![0u8; 4096];
        header[72..80].copy_from_slice(&10u64.to_ne_bytes());
        std::fs::write(dir.join("vol"), &header).unwrap();

        let endpoint = spawn(&dir).unwrap();
        let client = BlockingClient::connect(&endpoint).unwrap();
        let caps = client.capabilities().unwrap();
        assert_eq!(caps & crate::CAP_FALLBACK, crate::CAP_FALLBACK);
        assert_eq!(client.list_volumes().unwrap(), vec!["vol".to_string()]);

        let id = client.open_volume("vol", true).unwrap();
        let mut got = [0u8; 8];
        client.read_at(id, 72, &mut got).unwrap();
        assert_eq!(u64::from_ne_bytes(got), 10);
        assert!(client.get_size(id).unwrap() >= 4096);
        client.sync_data(id).unwrap();
        client.write_at(id, 4096, b"data").unwrap();
        let mut data = [0u8; 4];
        client.read_at(id, 4096, &mut data).unwrap();
        assert_eq!(&data, b"data");
        client.close_volume(id).unwrap();
        let created = client.create_volume("fresh", 8192).unwrap();
        assert_eq!(client.get_size(created).unwrap(), 8192);
        client.lock_volume(created, true).unwrap();
        client.unlock_volume(created).unwrap();
        client.write_at(created, 0, b"hole").unwrap();
        client.zero_range(created, 0, 4).unwrap();
        client.sync_namespace().unwrap();
        client.close_volume(created).unwrap();
        assert!(client.remove_volume("fresh").unwrap());
        assert!(!client.remove_volume("fresh").unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blocking_lock_does_not_deadlock_unlock_and_security_guards_hold() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("cubestor-grpc-lock-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("vol"), vec![0u8; 4096]).unwrap();
        let outside = std::env::temp_dir().join(format!("cubestor-grpc-outside-{stamp}"));
        std::fs::write(&outside, vec![1u8; 4096]).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("escape")).unwrap();

        let endpoint = spawn(&dir).unwrap();
        let client_a = BlockingClient::connect(&endpoint).unwrap();
        let client_b = BlockingClient::connect(&endpoint).unwrap();

        // Symlink escape must be refused (O_NOFOLLOW -> ELOOP).
        let err = client_a.open_volume("escape", false).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));

        // Oversized read_at must return EINVAL without allocating.
        let id_a = client_a.open_volume("vol", true).unwrap();
        let mut raw_client = client_a.client.clone();
        let resp = client_a
            .call(async move {
                raw_client
                    .read_at(ReadAtRequest {
                        volume: id_a,
                        offset: 0,
                        length: u32::MAX,
                    })
                    .await
            })
            .unwrap();
        assert_eq!(resp.errno, libc::EINVAL);

        // Blocking flock on B must not block A's unlock_volume.
        let id_b = client_b.open_volume("vol", true).unwrap();
        client_a.lock_volume(id_a, false).unwrap();

        let locked_b = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let locked_b_flag = std::sync::Arc::clone(&locked_b);
        let client_b_thread = client_b.clone();
        let waiter = std::thread::spawn(move || {
            client_b_thread.lock_volume(id_b, false).unwrap();
            locked_b_flag.store(true, std::sync::atomic::Ordering::Release);
            client_b_thread.unlock_volume(id_b).unwrap();
        });

        std::thread::sleep(Duration::from_millis(80));
        assert!(!locked_b.load(std::sync::atomic::Ordering::Acquire));

        // Unlock from A must succeed immediately while B is blocked in flock.
        client_a.unlock_volume(id_a).unwrap();
        waiter.join().unwrap();
        assert!(locked_b.load(std::sync::atomic::Ordering::Acquire));

        client_a.close_volume(id_a).unwrap();
        client_b.close_volume(id_b).unwrap();
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn unique_temp_dir(prefix: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("{prefix}-{}-{stamp}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rpc_and_close_timeout_on_blackhole_server() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept() {
                held.push(stream);
            }
        });

        let rpc_client = BlockingClient::connect_inner(
            &format!("http://{addr}"),
            Duration::from_millis(500),
            Duration::from_millis(120),
            Duration::from_millis(80),
        )
        .unwrap();

        let started = std::time::Instant::now();
        let err = rpc_client.capabilities().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        assert!(started.elapsed() < Duration::from_secs(1));

        // Use a much longer rpc_timeout to prove close_volume enforces close_timeout independently.
        let close_client = BlockingClient::connect_inner(
            &format!("http://{addr}"),
            Duration::from_millis(500),
            Duration::from_secs(5),
            Duration::from_millis(80),
        )
        .unwrap();

        let started = std::time::Instant::now();
        let err = close_client.close_volume(1).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn blocking_lock_is_not_cut_off_by_rpc_timeout() {
        let dir = unique_temp_dir("cubestor-grpc-lock-timeout");
        std::fs::write(dir.join("vol"), vec![0u8; 4096]).unwrap();
        let endpoint = spawn(&dir).unwrap();

        let client_a = BlockingClient::connect_inner(
            &endpoint,
            CONNECT_TIMEOUT,
            Duration::from_millis(120),
            DEFAULT_CLOSE_TIMEOUT,
        )
        .unwrap();
        let client_b = BlockingClient::connect_inner(
            &endpoint,
            CONNECT_TIMEOUT,
            Duration::from_millis(120),
            DEFAULT_CLOSE_TIMEOUT,
        )
        .unwrap();

        let id_a = client_a.open_volume("vol", true).unwrap();
        let id_b = client_b.open_volume("vol", true).unwrap();
        client_a.lock_volume(id_a, false).unwrap();

        let waiter_client = client_b.clone();
        let waiter = std::thread::spawn(move || {
            waiter_client.lock_volume(id_b, false).unwrap();
            waiter_client.unlock_volume(id_b).unwrap();
        });

        std::thread::sleep(Duration::from_millis(250));
        client_a.unlock_volume(id_a).unwrap();
        waiter.join().unwrap();

        client_a.close_volume(id_a).unwrap();
        client_b.close_volume(id_b).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_open_volumes_returns_emfile_and_recovers_after_close() {
        let dir = unique_temp_dir("cubestor-grpc-max-open");
        for name in ["v1", "v2", "v3"] {
            std::fs::write(dir.join(name), vec![0u8; 4096]).unwrap();
        }
        let endpoint = spawn_with_limit(&dir, 2).unwrap();
        let client = BlockingClient::connect(&endpoint).unwrap();

        let id1 = client.open_volume("v1", true).unwrap();
        let id2 = client.open_volume("v2", true).unwrap();

        assert_eq!(
            client.open_volume("v3", true).unwrap_err().raw_os_error(),
            Some(libc::EMFILE)
        );
        assert_eq!(
            client
                .create_volume("created", 4096)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EMFILE)
        );
        assert!(!dir.join("created").exists());

        client.close_volume(id1).unwrap();
        let id3 = client.open_volume("v3", true).unwrap();
        client.close_volume(id3).unwrap();

        let id4 = client.create_volume("created", 4096).unwrap();
        assert!(dir.join("created").exists());
        client.close_volume(id2).unwrap();
        client.close_volume(id4).unwrap();

        // Concurrent create_volume burst against the 2-slot cap must admit exactly 2
        // and leave no stray files for EMFILE rejections.
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();
        for i in 0..6 {
            let c = client.clone();
            let b = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                c.create_volume(&format!("burst-{i}"), 4096)
            }));
        }
        let mut opened = Vec::new();
        let mut emfile = 0usize;
        for h in handles {
            match h.join().unwrap() {
                Ok(id) => opened.push(id),
                Err(err) => {
                    assert_eq!(err.raw_os_error(), Some(libc::EMFILE), "{err}");
                    emfile += 1;
                }
            }
        }
        assert_eq!(opened.len(), 2);
        assert_eq!(emfile, 4);
        let burst_files = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("burst-"))
            .count();
        assert_eq!(burst_files, 2);
        for id in opened {
            client.close_volume(id).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_connect_reuses_shared_tokio_runtime() {
        let dir = unique_temp_dir("cubestor-grpc-shared-rt");
        let endpoint = spawn(&dir).unwrap();
        let clients: Vec<_> = (0..10)
            .map(|_| BlockingClient::connect(&endpoint).unwrap())
            .collect();
        for client in &clients {
            assert!(std::ptr::eq(client.runtime, clients[0].runtime));
            assert_ne!(client.capabilities().unwrap(), 0);
        }

        drop(clients);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
