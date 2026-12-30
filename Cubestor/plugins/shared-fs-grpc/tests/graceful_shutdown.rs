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

#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cubestor_shared_fs_grpc::client::BlockingClient;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "cubestor-shared-fs-grpc-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn sigterm_triggers_graceful_shutdown_with_exit_code_zero() {
    let dir = TempDir::new("sigterm");
    let bin = env!("CARGO_BIN_EXE_cubestor-shared-fs-grpc");
    let mut child = Command::new(bin)
        .args([
            "--dir",
            dir.0.to_str().expect("utf8 dir"),
            "--listen",
            "127.0.0.1:0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cubestor-shared-fs-grpc");

    let stderr = child.stderr.take().expect("stderr pipe");
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    let addr = loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read stderr");
        assert!(n > 0, "server exited before printing listen address");
        if let Some(rest) = line.split("listening on ").nth(1) {
            if let Some(bound) = rest.split_whitespace().next() {
                break bound.to_string();
            }
        }
    };

    // Verify the server is serving RPCs before sending SIGTERM.
    let client = BlockingClient::connect(&addr).expect("connect gRPC client");
    let _caps = client.capabilities().expect("capabilities RPC");
    let vols = client.list_volumes().expect("list_volumes RPC");
    assert!(vols.is_empty());
    drop(client);

    // Send SIGTERM and verify graceful shutdown with exit code 0.
    let rc = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(rc, 0, "send SIGTERM");

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait child") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("cubestor-shared-fs-grpc did not exit after SIGTERM within 5s");
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    assert!(
        status.success(),
        "expected exit code 0 on SIGTERM, got {status:?}"
    );
}
