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

//! Process-wide log and counters.
//!
//! Successful I/O only bumps atomics. Errors and requests slower than 100ms
//! are logged. `SIGUSR1` and a configured stats file publish the same text
//! in Prometheus exposition format.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::stats::{self, VolumeStats};

const SLOW: Duration = Duration::from_millis(100);
const STATS_POLL_MS: i32 = 10_000;
const LOG_CHANNEL_CAP: usize = 1024;
const LOG_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const LOG_ROTATE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const LOG_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(1);
const LOG_RATE_LIMIT_WARN: u32 = 128;
const LOG_RATE_LIMIT_INFO: u32 = 256;
const LOG_RATE_LIMIT_DEBUG: u32 = 256;
const RATE_LIMIT_COUNT_BITS: u32 = 20;
const RATE_LIMIT_COUNT_MASK: u64 = (1u64 << RATE_LIMIT_COUNT_BITS) - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Level {
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
        }
    }

    fn syslog(self) -> libc::c_int {
        match self {
            Level::Error => libc::LOG_ERR,
            Level::Warn => libc::LOG_WARNING,
            Level::Info => libc::LOG_INFO,
            Level::Debug => libc::LOG_DEBUG,
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

static LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);
static SYSLOG: AtomicBool = AtomicBool::new(false);
static METRICS_ON: AtomicBool = AtomicBool::new(false);
static LOG_FILE_OPENED: AtomicBool = AtomicBool::new(false);
static SYNC_LOG_FILE: Mutex<Option<LogFile>> = Mutex::new(None);
static DROPPED_LOGS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_RATE_LIMITER: OnceLock<GlobalRateLimiter> = OnceLock::new();
static LOGGER: OnceLock<Option<AsyncLogger>> = OnceLock::new();
static STATS_PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn parse_level(value: &str) -> std::result::Result<Level, String> {
    match value.to_ascii_lowercase().as_str() {
        "error" => Ok(Level::Error),
        "warn" | "warning" => Ok(Level::Warn),
        "info" => Ok(Level::Info),
        "debug" => Ok(Level::Debug),
        _ => Err(format!("invalid log-level '{value}'")),
    }
}

pub fn set_level(level: Level) {
    LEVEL.store(level as u8, Ordering::Relaxed);
}

/// Per-request counters and latency samples. Off unless `metrics` or `--debug` is set.
pub fn set_metrics_enabled(enabled: bool) {
    METRICS_ON.store(enabled, Ordering::Relaxed);
}

#[inline]
pub fn metrics_enabled() -> bool {
    METRICS_ON.load(Ordering::Relaxed)
}

pub fn enabled(level: Level) -> bool {
    (level as u8) <= LEVEL.load(Ordering::Relaxed)
}

pub fn enable_syslog() {
    if SYSLOG.swap(true, Ordering::AcqRel) {
        return;
    }
    let ident = std::ffi::CString::new("cubestord").unwrap();
    // ident must live for the process; leak the one copy openlog keeps.
    let ident = Box::leak(Box::new(ident));
    // SAFETY: `ident` is leaked so the NUL-terminated pointer remains valid for process lifetime.
    unsafe {
        libc::openlog(ident.as_ptr(), libc::LOG_PID, libc::LOG_DAEMON);
    }
}

struct LogFile {
    path: PathBuf,
    file: File,
    last_check: std::time::Instant,
}

fn open_append(path: &Path) -> std::result::Result<File, String> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("open log file {}: {e}", path.display()))
}

/// The open descriptor still refers to the file at `path`.
fn log_matches(file: &File, path: &Path) -> bool {
    let Ok(open_meta) = file.metadata() else {
        return false;
    };
    let Ok(path_meta) = fs::metadata(path) else {
        return false;
    };
    open_meta.dev() == path_meta.dev() && open_meta.ino() == path_meta.ino()
}

/// Reopen after rotation or deletion. An unchanged file keeps its descriptor.
fn refresh_log(log: &mut LogFile) {
    log.last_check = std::time::Instant::now();
    if log_matches(&log.file, &log.path) {
        return;
    }
    if let Ok(file) = open_append(&log.path) {
        log.file = file;
    }
}

enum LogCommand {
    Line {
        level: Level,
        text: String,
    },
    SyncLine {
        level: Level,
        text: String,
        ack: mpsc::SyncSender<()>,
    },
    SetFile(LogFile),
    Flush(mpsc::SyncSender<()>),
    #[cfg(test)]
    Gate {
        entered: mpsc::SyncSender<()>,
        release: mpsc::Receiver<()>,
    },
}

struct AsyncLogger {
    tx: mpsc::SyncSender<LogCommand>,
    dropped: &'static AtomicU64,
}

impl AsyncLogger {
    fn spawn(
        cap: usize,
        dropped: &'static AtomicU64,
        rotate_check_interval: Duration,
    ) -> Option<Self> {
        let (tx, rx) = mpsc::sync_channel(cap);
        std::thread::Builder::new()
            .name("cubestor-log".into())
            .spawn(move || {
                run_log_worker(rx, dropped, rotate_check_interval);
            })
            .ok()?;
        Some(Self { tx, dropped })
    }

    fn try_log(&self, level: Level, text: String) {
        if self.tx.try_send(LogCommand::Line { level, text }).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn log_sync(&self, level: Level, text: String, timeout: Duration) -> Result<bool, String> {
        let deadline = Instant::now() + timeout;
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let mut cmd = LogCommand::SyncLine {
            level,
            text,
            ack: ack_tx,
        };
        loop {
            match self.tx.try_send(cmd) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(returned)) => {
                    cmd = returned;
                    if Instant::now() >= deadline {
                        let LogCommand::SyncLine { text, .. } = cmd else {
                            unreachable!();
                        };
                        return Err(text);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(mpsc::TrySendError::Disconnected(returned)) => {
                    let LogCommand::SyncLine { text, .. } = returned else {
                        unreachable!();
                    };
                    return Err(text);
                }
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        Ok(ack_rx.recv_timeout(remaining).is_ok())
    }

    fn set_file(&self, file: LogFile) -> std::result::Result<(), String> {
        self.tx
            .send(LogCommand::SetFile(file))
            .map_err(|_| "log writer thread stopped".to_string())
    }

    fn set_file_or_return(&self, file: LogFile) -> std::result::Result<(), LogFile> {
        self.tx.send(LogCommand::SetFile(file)).map_err(|err| {
            let LogCommand::SetFile(file) = err.0 else {
                unreachable!();
            };
            file
        })
    }

    fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let mut cmd = LogCommand::Flush(ack_tx);
        loop {
            match self.tx.try_send(cmd) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(returned)) => {
                    cmd = returned;
                    if Instant::now() >= deadline {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        ack_rx.recv_timeout(remaining).is_ok()
    }
}

/// Start the background log writer thread.
///
/// Must be called after `daemonize()` / `fork()` so the process remains
/// single-threaded across `fork()`. Before this is called (or if spawning the
/// writer thread fails), `observe::log` writes synchronously.
pub fn start_async_logger() {
    LOGGER.get_or_init(|| {
        let mut guard = SYNC_LOG_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let logger = AsyncLogger::spawn(LOG_CHANNEL_CAP, &DROPPED_LOGS, LOG_ROTATE_CHECK_INTERVAL)?;
        if let Some(file) = guard.take() {
            if let Err(returned) = logger.set_file_or_return(file) {
                *guard = Some(returned);
                return None;
            }
        }
        Some(logger)
    });
}

fn write_log_line(
    log_file: &mut Option<LogFile>,
    rotate_check_interval: Duration,
    level: Level,
    text: &str,
) {
    if let Some(ref mut file) = log_file {
        if file.last_check.elapsed() >= rotate_check_interval {
            refresh_log(file);
        }
        let _ = writeln!(file.file, "{text}");
    } else {
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "{text}");
    }
    if SYSLOG.load(Ordering::Relaxed) {
        if let Ok(c) = std::ffi::CString::new(text) {
            // SAFETY: Format string is a static literal `c"%s"` and `c` is a valid C string.
            unsafe {
                libc::syslog(level.syslog(), c"%s".as_ptr(), c.as_ptr());
            }
        }
    }
}

fn write_sync_log(level: Level, text: &str) {
    let mut guard = SYNC_LOG_FILE.lock().unwrap_or_else(|e| e.into_inner());
    write_log_line(&mut guard, LOG_ROTATE_CHECK_INTERVAL, level, text);
    if let Some(ref mut file) = *guard {
        let _ = file.file.flush();
    } else {
        let _ = io::stderr().flush();
    }
}

fn emit_dropped_summary(
    log_file: &mut Option<LogFile>,
    rotate_check_interval: Duration,
    dropped: &AtomicU64,
) {
    let n = dropped.swap(0, Ordering::Relaxed);
    if n > 0 {
        let summary = format!("cubestord: warn: dropped {n} log messages (channel full)");
        write_log_line(log_file, rotate_check_interval, Level::Warn, &summary);
    }
}

fn run_log_worker(
    rx: mpsc::Receiver<LogCommand>,
    dropped: &'static AtomicU64,
    rotate_check_interval: Duration,
) {
    let mut log_file: Option<LogFile> = None;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            LogCommand::Line { level, text } => {
                emit_dropped_summary(&mut log_file, rotate_check_interval, dropped);
                write_log_line(&mut log_file, rotate_check_interval, level, &text);
            }
            LogCommand::SyncLine { level, text, ack } => {
                emit_dropped_summary(&mut log_file, rotate_check_interval, dropped);
                write_log_line(&mut log_file, rotate_check_interval, level, &text);
                if let Some(ref mut file) = log_file {
                    let _ = file.file.flush();
                } else {
                    let _ = io::stderr().flush();
                }
                let _ = ack.try_send(());
            }
            LogCommand::SetFile(new_file) => {
                log_file = Some(new_file);
            }
            LogCommand::Flush(ack) => {
                emit_dropped_summary(&mut log_file, rotate_check_interval, dropped);
                if let Some(ref mut file) = log_file {
                    let _ = file.file.flush();
                } else {
                    let _ = io::stderr().flush();
                }
                let _ = ack.try_send(());
            }
            #[cfg(test)]
            LogCommand::Gate { entered, release } => {
                let _ = entered.try_send(());
                let _ = release.recv();
            }
        }
    }
}

/// Open the log and append to that descriptor until the path names a different file.
///
/// Remains single-threaded before `start_async_logger()` so `cubestord` can safely
/// call `daemonize()` / `fork()` afterwards.
pub fn open_log_file(path: &Path) -> std::result::Result<(), String> {
    let file = open_append(path)?;
    if LOG_FILE_OPENED.swap(true, Ordering::AcqRel) {
        return Err("log file is already open".to_string());
    }
    let log_file = LogFile {
        path: path.to_path_buf(),
        file,
        last_check: Instant::now(),
    };
    if let Some(Some(logger)) = LOGGER.get() {
        if let Err(err) = logger.set_file(log_file) {
            LOG_FILE_OPENED.store(false, Ordering::Release);
            return Err(err);
        }
        return Ok(());
    }
    let mut guard = SYNC_LOG_FILE.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(log_file);
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RateLimitDecision {
    Allow { suppressed: u64 },
    Suppress,
}

struct LevelRateLimit {
    limit: u32,
    /// Packed `(window_id << RATE_LIMIT_COUNT_BITS) | count`.
    state: AtomicU64,
    suppressed: AtomicU64,
}

impl LevelRateLimit {
    fn new(limit: u32) -> Self {
        Self {
            limit: limit.min(RATE_LIMIT_COUNT_MASK as u32),
            state: AtomicU64::new(0),
            suppressed: AtomicU64::new(0),
        }
    }

    fn take_suppressed(&self) -> u64 {
        if self.suppressed.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        self.suppressed.swap(0, Ordering::Relaxed)
    }

    fn check(&self, window_id: u64) -> RateLimitDecision {
        let mut cur = self.state.load(Ordering::Relaxed);
        loop {
            let cur_win = cur >> RATE_LIMIT_COUNT_BITS;
            let cur_cnt = (cur & RATE_LIMIT_COUNT_MASK) as u32;
            if window_id > cur_win {
                if self.limit == 0 {
                    let next = window_id << RATE_LIMIT_COUNT_BITS;
                    let _ = self.state.compare_exchange_weak(
                        cur,
                        next,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                    self.suppressed.fetch_add(1, Ordering::Relaxed);
                    return RateLimitDecision::Suppress;
                }
                let next = (window_id << RATE_LIMIT_COUNT_BITS) | 1;
                match self.state.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        return RateLimitDecision::Allow {
                            suppressed: self.take_suppressed(),
                        };
                    }
                    Err(observed) => cur = observed,
                }
            } else {
                if cur_cnt >= self.limit {
                    self.suppressed.fetch_add(1, Ordering::Relaxed);
                    return RateLimitDecision::Suppress;
                }
                let next = (cur_win << RATE_LIMIT_COUNT_BITS) | ((cur_cnt + 1) as u64);
                match self.state.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        return RateLimitDecision::Allow {
                            suppressed: self.take_suppressed(),
                        };
                    }
                    Err(observed) => cur = observed,
                }
            }
        }
    }
}

/// Lock-free process-wide per-level rate limiter for `observe::log`.
///
/// `Level::Error` is intentionally exempt so fatal errors (e.g. before
/// `VerifyPolicy::Abort`) are never suppressed or starved by lower-level storms.
struct GlobalRateLimiter {
    window: Duration,
    epoch: Instant,
    warn: LevelRateLimit,
    info: LevelRateLimit,
    debug: LevelRateLimit,
}

impl GlobalRateLimiter {
    fn new(
        window: Duration,
        epoch: Instant,
        warn_limit: u32,
        info_limit: u32,
        debug_limit: u32,
    ) -> Self {
        Self {
            window,
            epoch,
            warn: LevelRateLimit::new(warn_limit),
            info: LevelRateLimit::new(info_limit),
            debug: LevelRateLimit::new(debug_limit),
        }
    }

    fn bucket(&self, level: Level) -> Option<&LevelRateLimit> {
        match level {
            Level::Error => None,
            Level::Warn => Some(&self.warn),
            Level::Info => Some(&self.info),
            Level::Debug => Some(&self.debug),
        }
    }

    fn check_at(&self, level: Level, now: Instant) -> RateLimitDecision {
        let Some(bucket) = self.bucket(level) else {
            return RateLimitDecision::Allow { suppressed: 0 };
        };
        let window_ns = self.window.as_nanos().max(1);
        let window_id = (now.saturating_duration_since(self.epoch).as_nanos() / window_ns) as u64;
        bucket.check(window_id)
    }

    fn take_suppressed(&self, level: Level) -> u64 {
        self.bucket(level)
            .map_or(0, LevelRateLimit::take_suppressed)
    }
}

fn global_rate_limiter() -> &'static GlobalRateLimiter {
    GLOBAL_RATE_LIMITER.get_or_init(|| {
        GlobalRateLimiter::new(
            LOG_RATE_LIMIT_WINDOW,
            Instant::now(),
            LOG_RATE_LIMIT_WARN,
            LOG_RATE_LIMIT_INFO,
            LOG_RATE_LIMIT_DEBUG,
        )
    })
}

fn format_rate_limit_summary(level: Level, suppressed: u64) -> String {
    format!("cubestord: warn: rate-limited {suppressed} {level} log messages")
}

fn dispatch_log_line(level: Level, text: String) {
    if let Some(Some(logger)) = LOGGER.get() {
        if level == Level::Error {
            if let Err(unsent_text) = logger.log_sync(level, text, LOG_FLUSH_TIMEOUT) {
                write_sync_log(level, &unsent_text);
            }
        } else {
            logger.try_log(level, text);
        }
    } else {
        write_sync_log(level, &text);
    }
}

fn emit_rate_limit_summaries_with(
    limiter: &GlobalRateLimiter,
    mut emit: impl FnMut(Level, String),
) {
    for level in [Level::Warn, Level::Info, Level::Debug] {
        let suppressed = limiter.take_suppressed(level);
        if suppressed > 0 {
            emit(Level::Warn, format_rate_limit_summary(level, suppressed));
        }
    }
}

fn emit_rate_limit_summaries() {
    if let Some(limiter) = GLOBAL_RATE_LIMITER.get() {
        emit_rate_limit_summaries_with(limiter, dispatch_log_line);
    }
}

/// Wait for the background log writer to drain queued messages (non-destructive).
pub fn flush_logs() {
    emit_rate_limit_summaries();
    if let Some(Some(logger)) = LOGGER.get() {
        let _ = logger.flush(LOG_FLUSH_TIMEOUT);
    } else {
        let mut guard = SYNC_LOG_FILE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut file) = *guard {
            let _ = file.file.flush();
        } else {
            let _ = io::stderr().flush();
        }
    }
}

pub fn set_stats_path(path: PathBuf) {
    let _ = STATS_PATH.set(path);
}

pub fn stats_poll_timeout_ms() -> i32 {
    if STATS_PATH.get().is_some() {
        STATS_POLL_MS
    } else {
        -1
    }
}

fn log_with_limiter(
    limiter: &GlobalRateLimiter,
    now: Instant,
    level: Level,
    args: fmt::Arguments<'_>,
    mut emit: impl FnMut(Level, String),
) {
    let suppressed = match limiter.check_at(level, now) {
        RateLimitDecision::Allow { suppressed } => suppressed,
        RateLimitDecision::Suppress => return,
    };
    if suppressed > 0 {
        emit(Level::Warn, format_rate_limit_summary(level, suppressed));
    }
    let text = format!("cubestord: {level}: {args}");
    emit(level, text);
}

pub fn log(level: Level, args: fmt::Arguments<'_>) {
    if !enabled(level) {
        return;
    }
    log_with_limiter(
        global_rate_limiter(),
        Instant::now(),
        level,
        args,
        dispatch_log_line,
    );
}

pub fn error(args: fmt::Arguments<'_>) {
    log(Level::Error, args);
}
pub fn warn(args: fmt::Arguments<'_>) {
    log(Level::Warn, args);
}
pub fn info(args: fmt::Arguments<'_>) {
    log(Level::Info, args);
}
pub fn debug(args: fmt::Arguments<'_>) {
    log(Level::Debug, args);
}

#[derive(Clone, Copy)]
pub enum BackendOp {
    Read,
    Write,
    Flush,
    Zero,
    Extents,
}

impl BackendOp {
    fn name(self) -> &'static str {
        match self {
            BackendOp::Read => "read",
            BackendOp::Write => "write",
            BackendOp::Flush => "flush",
            BackendOp::Zero => "zero",
            BackendOp::Extents => "extents",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

struct Family {
    ops: [AtomicU64; 9],
    errors: AtomicU64,
    bytes_read: AtomicU64,
    bytes_written: AtomicU64,
    slow: AtomicU64,
    latency: [AtomicU64; 5],
}

impl Family {
    const fn new() -> Self {
        Self {
            ops: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            errors: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            slow: AtomicU64::new(0),
            latency: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
        }
    }
}

struct Metrics {
    nbd_accepted: AtomicU64,
    nbd_current: AtomicU64,
    nbd_handshake_rejected: AtomicU64,
    nvme_handshake_rejected: AtomicU64,
    control_rejected: AtomicU64,
    ublk_control_rejected: AtomicU64,
    nbd: Family,
    backend: Family,
    backend_opens: AtomicU64,
    backend_open_errors: AtomicU64,
}

static METRICS: Metrics = Metrics {
    nbd_accepted: AtomicU64::new(0),
    nbd_current: AtomicU64::new(0),
    nbd_handshake_rejected: AtomicU64::new(0),
    nvme_handshake_rejected: AtomicU64::new(0),
    control_rejected: AtomicU64::new(0),
    ublk_control_rejected: AtomicU64::new(0),
    nbd: Family::new(),
    backend: Family::new(),
    backend_opens: AtomicU64::new(0),
    backend_open_errors: AtomicU64::new(0),
};

fn bucket(elapsed: Duration) -> usize {
    let ns = elapsed.as_nanos();
    if ns < 100_000 {
        0
    } else if ns < 1_000_000 {
        1
    } else if ns < 10_000_000 {
        2
    } else if ns < 100_000_000 {
        3
    } else {
        4
    }
}

pub fn nbd_op(cmd: u16) -> &'static str {
    match cmd {
        0 => "read",
        1 => "write",
        2 => "disc",
        3 => "flush",
        5 => "cache",
        6 => "write_zeroes",
        7 => "block_status",
        _ => "other",
    }
}

fn nbd_index(cmd: u16) -> usize {
    if matches!(cmd, 0..=3 | 5..=7) {
        cmd as usize
    } else {
        8
    }
}

pub fn connection_accepted() {
    if !metrics_enabled() {
        return;
    }
    METRICS.nbd_accepted.fetch_add(1, Ordering::Relaxed);
    METRICS.nbd_current.fetch_add(1, Ordering::Relaxed);
}

pub fn connection_closed() {
    if !metrics_enabled() {
        return;
    }
    let _ = METRICS
        .nbd_current
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            Some(n.saturating_sub(1))
        });
}

pub fn handshake_rejected() -> u64 {
    METRICS
        .nbd_handshake_rejected
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

pub fn nvme_handshake_rejected() -> u64 {
    METRICS
        .nvme_handshake_rejected
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

pub fn control_rejected() -> u64 {
    METRICS.control_rejected.fetch_add(1, Ordering::Relaxed) + 1
}

#[cfg(test)]
pub fn control_rejected_total() -> u64 {
    METRICS.control_rejected.load(Ordering::Relaxed)
}

pub fn ublk_control_rejected() -> u64 {
    METRICS
        .ublk_control_rejected
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

#[cfg(test)]
pub fn ublk_control_rejected_total() -> u64 {
    METRICS.ublk_control_rejected.load(Ordering::Relaxed)
}

pub fn record_nbd(
    volume: &VolumeStats,
    cmd: u16,
    offset: u64,
    len: u32,
    elapsed: Duration,
    errno: i32,
) {
    if !metrics_enabled() {
        return;
    }
    let idx = nbd_index(cmd);
    let front = stats::frontend_op_from_nbd(cmd);
    let lat = bucket(elapsed);
    METRICS.nbd.ops[idx].fetch_add(1, Ordering::Relaxed);
    METRICS.nbd.latency[lat].fetch_add(1, Ordering::Relaxed);
    volume.frontend_ops[front].fetch_add(1, Ordering::Relaxed);
    volume.frontend_latency[lat].fetch_add(1, Ordering::Relaxed);
    if cmd == 0 && errno == 0 {
        METRICS
            .nbd
            .bytes_read
            .fetch_add(len as u64, Ordering::Relaxed);
        volume
            .frontend_read_bytes
            .fetch_add(len as u64, Ordering::Relaxed);
    } else if cmd == 1 && errno == 0 {
        METRICS
            .nbd
            .bytes_written
            .fetch_add(len as u64, Ordering::Relaxed);
        volume
            .frontend_written_bytes
            .fetch_add(len as u64, Ordering::Relaxed);
    }
    if errno != 0 {
        METRICS.nbd.errors.fetch_add(1, Ordering::Relaxed);
        volume.frontend_errors.fetch_add(1, Ordering::Relaxed);
    }
    let export = volume.name.as_str();
    if elapsed >= SLOW {
        METRICS.nbd.slow.fetch_add(1, Ordering::Relaxed);
        volume.frontend_slow.fetch_add(1, Ordering::Relaxed);
        log_slow_io("nbd", export, nbd_op(cmd), offset, len, elapsed, errno);
    } else {
        debug(format_args!(
            "nbd {} export {export} offset {offset} len {len} {}us errno {errno}",
            nbd_op(cmd),
            elapsed.as_micros()
        ));
    }
}

/// Record one non-NBD frontend request (e.g. ublk) against per-volume stats.
/// `op_slot` indexes `stats::FRONTEND_OPS`: 0=read, 1=write, 2=flush, 3=zero, 4=other.
pub fn record_frontend(
    frontend: &'static str,
    volume: &VolumeStats,
    op_slot: usize,
    offset: u64,
    len: u32,
    elapsed: Duration,
    errno: i32,
) {
    if !metrics_enabled() {
        return;
    }
    let slot = op_slot.min(stats::FRONTEND_OPS.len() - 1);
    let lat = bucket(elapsed);
    volume.frontend_ops[slot].fetch_add(1, Ordering::Relaxed);
    volume.frontend_latency[lat].fetch_add(1, Ordering::Relaxed);
    if slot == 0 && errno == 0 {
        volume
            .frontend_read_bytes
            .fetch_add(len as u64, Ordering::Relaxed);
    } else if slot == 1 && errno == 0 {
        volume
            .frontend_written_bytes
            .fetch_add(len as u64, Ordering::Relaxed);
    }
    if errno != 0 {
        volume.frontend_errors.fetch_add(1, Ordering::Relaxed);
    }
    let export = volume.name.as_str();
    let op_name = stats::FRONTEND_OPS[slot];
    if elapsed >= SLOW {
        volume.frontend_slow.fetch_add(1, Ordering::Relaxed);
        log_slow_io(frontend, export, op_name, offset, len, elapsed, errno);
    } else {
        debug(format_args!(
            "{frontend} {op_name} export {export} offset {offset} len {len} {}us errno {errno}",
            elapsed.as_micros()
        ));
    }
}

pub fn record_backend(
    volume: &VolumeStats,
    op: BackendOp,
    offset: u64,
    len: u64,
    elapsed: Option<Duration>,
    result: Result<(), &crate::core::Error>,
) {
    let Some(elapsed) = elapsed else {
        if let Err(err) = result {
            log_backend_failure(volume, op, offset, len, err);
        }
        return;
    };
    if !metrics_enabled() {
        if let Err(err) = result {
            log_backend_failure(volume, op, offset, len, err);
        }
        return;
    }
    let lat = bucket(elapsed);
    METRICS.backend.ops[op.index()].fetch_add(1, Ordering::Relaxed);
    METRICS.backend.latency[lat].fetch_add(1, Ordering::Relaxed);
    volume.backend_ops[op.index()].fetch_add(1, Ordering::Relaxed);
    volume.backend_latency[lat].fetch_add(1, Ordering::Relaxed);
    let export = volume.name.as_str();
    match result {
        Ok(()) => {
            if matches!(op, BackendOp::Read) {
                METRICS.backend.bytes_read.fetch_add(len, Ordering::Relaxed);
                volume.backend_read_bytes.fetch_add(len, Ordering::Relaxed);
            } else if matches!(op, BackendOp::Write) {
                METRICS
                    .backend
                    .bytes_written
                    .fetch_add(len, Ordering::Relaxed);
                volume
                    .backend_written_bytes
                    .fetch_add(len, Ordering::Relaxed);
            }
            debug(format_args!(
                "backend {} export {export} offset {offset} len {len} {}us",
                op.name(),
                elapsed.as_micros()
            ));
        }
        Err(err) => {
            METRICS.backend.errors.fetch_add(1, Ordering::Relaxed);
            volume.backend_errors.fetch_add(1, Ordering::Relaxed);
            log_backend_failure(volume, op, offset, len, err);
        }
    }
}

const FAILURE_LOG_CAP: usize = 256;
const FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(1);

struct RateLimitSlot<K> {
    key: K,
    last: Instant,
    suppressed: u64,
}

/// Generic bounded per-key rate limiter for deduplicating repetitive log events.
///
/// Tracks up to `cap` keys. Within `interval`, repeated events for the same key
/// are suppressed and counted. When the table is full, expired entries are
/// purged first; if still full, only the single oldest entry (by last-emitted
/// timestamp) is evicted rather than clearing the entire table.
pub struct KeyedRateLimiter<K> {
    slots: Vec<RateLimitSlot<K>>,
    cap: usize,
    interval: Duration,
}

impl<K> KeyedRateLimiter<K> {
    pub const fn new(cap: usize, interval: Duration) -> Self {
        Self {
            slots: Vec::new(),
            cap,
            interval,
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Check whether `key` may emit at `now`, returning `Some(suppressed)` if
    /// allowed or `None` if suppressed within the configured window.
    pub fn check_at(&mut self, key: K, now: Instant) -> Option<u64>
    where
        K: PartialEq,
    {
        if let Some(slot) = self.slots.iter_mut().find(|slot| slot.key == key) {
            return Self::update_slot(slot, self.interval, now);
        }
        if self.cap == 0 {
            return Some(0);
        }
        self.insert_slot(key, self.interval, now)
    }

    /// Zero-allocation lookup variant of [`Self::check_at`]: matches an
    /// existing slot via `matches` and only invokes `make_key` when inserting a
    /// new slot.
    pub fn check_with_at(
        &mut self,
        matches: impl Fn(&K) -> bool,
        make_key: impl FnOnce() -> K,
        now: Instant,
    ) -> Option<u64> {
        self.check_with_interval_at(matches, make_key, self.interval, now)
    }

    fn check_with_interval_at(
        &mut self,
        matches: impl Fn(&K) -> bool,
        make_key: impl FnOnce() -> K,
        interval: Duration,
        now: Instant,
    ) -> Option<u64> {
        if let Some(slot) = self.slots.iter_mut().find(|slot| matches(&slot.key)) {
            return Self::update_slot(slot, interval, now);
        }
        if self.cap == 0 {
            return Some(0);
        }
        self.insert_slot(make_key(), interval, now)
    }

    fn update_slot(slot: &mut RateLimitSlot<K>, interval: Duration, now: Instant) -> Option<u64> {
        if now.saturating_duration_since(slot.last) < interval {
            slot.suppressed = slot.suppressed.saturating_add(1);
            return None;
        }
        let suppressed = slot.suppressed;
        slot.suppressed = 0;
        slot.last = now;
        Some(suppressed)
    }

    fn insert_slot(&mut self, key: K, interval: Duration, now: Instant) -> Option<u64> {
        if self.slots.len() >= self.cap {
            self.slots
                .retain(|slot| now.saturating_duration_since(slot.last) < interval);
            if self.slots.len() >= self.cap {
                if let Some((oldest_idx, _)) = self
                    .slots
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, slot)| slot.last)
                {
                    self.slots.swap_remove(oldest_idx);
                }
            }
        }
        self.slots.push(RateLimitSlot {
            key,
            last: now,
            suppressed: 0,
        });
        Some(0)
    }
}

/// Thread-safe reusable keyed rate-limited logger backed by [`KeyedRateLimiter`].
///
/// Can be constructed in a `static` via [`Self::new`].
pub struct LogRateLimiter<K> {
    inner: Mutex<KeyedRateLimiter<K>>,
}

impl<K> LogRateLimiter<K> {
    pub const fn new(cap: usize, interval: Duration) -> Self {
        Self {
            inner: Mutex::new(KeyedRateLimiter::new(cap, interval)),
        }
    }

    /// Returns `Some(suppressed)` if the event for `key` should be logged now,
    /// or `None` if it is inside the throttle window.
    pub fn allow(&self, key: K) -> Option<u64>
    where
        K: PartialEq,
    {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_at(key, Instant::now())
    }

    /// Zero-allocation lookup variant of [`Self::allow`].
    pub fn allow_with(
        &self,
        matches: impl Fn(&K) -> bool,
        make_key: impl FnOnce() -> K,
    ) -> Option<u64> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_with_at(matches, make_key, Instant::now())
    }

    #[cfg(test)]
    fn allow_with_interval(
        &self,
        matches: impl Fn(&K) -> bool,
        make_key: impl FnOnce() -> K,
        interval: Duration,
    ) -> Option<u64> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_with_interval_at(matches, make_key, interval, Instant::now())
    }

    /// Log `args` at `level` if allowed for `key`, appending ` suppressed {n}`
    /// when earlier copies in the previous window were throttled.
    pub fn log(&self, level: Level, key: K, args: fmt::Arguments<'_>)
    where
        K: PartialEq,
    {
        if !enabled(level) {
            return;
        }
        let Some(suppressed) = self.allow(key) else {
            return;
        };
        log_with_suppressed(level, suppressed, args);
    }

    /// Zero-allocation lookup variant of [`Self::log`].
    pub fn log_with(
        &self,
        level: Level,
        matches: impl Fn(&K) -> bool,
        make_key: impl FnOnce() -> K,
        args: fmt::Arguments<'_>,
    ) {
        if !enabled(level) {
            return;
        }
        let Some(suppressed) = self.allow_with(matches, make_key) else {
            return;
        };
        log_with_suppressed(level, suppressed, args);
    }
}

fn log_with_suppressed(level: Level, suppressed: u64, args: fmt::Arguments<'_>) {
    if suppressed == 0 {
        log(level, args);
    } else {
        log(level, format_args!("{args} suppressed {suppressed}"));
    }
}

#[derive(PartialEq, Eq)]
struct BackendFailureKey {
    export: String,
    op: &'static str,
    errno: i32,
}

#[derive(PartialEq, Eq)]
struct VolumeOpenFailureKey {
    export: String,
    errno: i32,
}

#[derive(PartialEq, Eq)]
struct SlowIoKey {
    frontend: &'static str,
    export: String,
    op: &'static str,
}

static BACKEND_FAILURE_LIMITER: LogRateLimiter<BackendFailureKey> =
    LogRateLimiter::new(FAILURE_LOG_CAP, FAILURE_LOG_INTERVAL);
static VOLUME_OPEN_FAILURE_LIMITER: LogRateLimiter<VolumeOpenFailureKey> =
    LogRateLimiter::new(FAILURE_LOG_CAP, FAILURE_LOG_INTERVAL);
static SLOW_IO_LIMITER: LogRateLimiter<SlowIoKey> =
    LogRateLimiter::new(FAILURE_LOG_CAP, FAILURE_LOG_INTERVAL);

fn log_slow_io(
    frontend: &'static str,
    export: &str,
    op: &'static str,
    offset: u64,
    len: u32,
    elapsed: Duration,
    errno: i32,
) {
    SLOW_IO_LIMITER.log_with(
        Level::Warn,
        |k| k.frontend == frontend && k.op == op && k.export == export,
        || SlowIoKey {
            frontend,
            export: export.to_string(),
            op,
        },
        format_args!(
            "slow {frontend} {op} export {export} offset {offset} len {len} {}us errno {errno}",
            elapsed.as_micros()
        ),
    );
}

#[cfg(test)]
/// `Some(n)` means log this failure and `n` earlier copies were dropped.
/// `None` means this copy is inside the throttle window.
fn backend_failure_suppressed(
    export: &str,
    op: &'static str,
    errno: i32,
    interval: Duration,
) -> Option<u64> {
    BACKEND_FAILURE_LIMITER.allow_with_interval(
        |k| k.errno == errno && k.op == op && k.export == export,
        || BackendFailureKey {
            export: export.to_string(),
            op,
            errno,
        },
        interval,
    )
}

fn backend_failure_level(errno: i32) -> Level {
    if matches!(
        errno,
        libc::EINVAL | libc::EROFS | libc::ENOSPC | libc::EPERM | libc::EBUSY | libc::ENOTSUP
    ) {
        Level::Info
    } else {
        Level::Warn
    }
}

fn log_backend_failure(
    volume: &VolumeStats,
    op: BackendOp,
    offset: u64,
    len: u64,
    err: &crate::core::Error,
) {
    let export = volume.name.as_str();
    let level = backend_failure_level(err.errno);
    let op_name = op.name();
    let errno = err.errno;
    BACKEND_FAILURE_LIMITER.log_with(
        level,
        |k| k.errno == errno && k.op == op_name && k.export == export,
        || BackendFailureKey {
            export: export.to_string(),
            op: op_name,
            errno,
        },
        format_args!(
            "backend {op_name} export {export} offset {offset} len {len} errno {errno}: {}",
            err.message
        ),
    );
}

pub fn volume_opened() {
    if !metrics_enabled() {
        return;
    }
    METRICS.backend_opens.fetch_add(1, Ordering::Relaxed);
}

pub fn volume_open_failed(export: &str, err: &crate::core::Error) {
    if metrics_enabled() {
        METRICS.backend_open_errors.fetch_add(1, Ordering::Relaxed);
    }
    let errno = err.errno;
    VOLUME_OPEN_FAILURE_LIMITER.log_with(
        Level::Warn,
        |k| k.errno == errno && k.export == export,
        || VolumeOpenFailureKey {
            export: export.to_string(),
            errno,
        },
        format_args!("open export {export} failed errno {errno}: {}", err.message),
    );
}

pub fn render() -> String {
    let mut out = String::with_capacity(2048);
    gauge(
        &mut out,
        "cubestor_nbd_connections_current",
        METRICS.nbd_current.load(Ordering::Relaxed),
    );
    counter(
        &mut out,
        "cubestor_nbd_connections_accepted_total",
        METRICS.nbd_accepted.load(Ordering::Relaxed),
    );
    counter(
        &mut out,
        "cubestor_nbd_handshake_rejected_total",
        METRICS.nbd_handshake_rejected.load(Ordering::Relaxed),
    );
    counter(
        &mut out,
        "cubestor_nvme_handshake_rejected_total",
        METRICS.nvme_handshake_rejected.load(Ordering::Relaxed),
    );
    counter(
        &mut out,
        "cubestor_control_rejected_total",
        METRICS.control_rejected.load(Ordering::Relaxed),
    );
    counter(
        &mut out,
        "cubestor_ublk_control_rejected_total",
        METRICS.ublk_control_rejected.load(Ordering::Relaxed),
    );
    out.push_str("# TYPE cubestor_nbd_requests_total counter\n");
    for cmd in [0, 1, 2, 3, 5, 6, 7, 8] {
        let name = if cmd == 8 { "other" } else { nbd_op(cmd) };
        counter_label(
            &mut out,
            "cubestor_nbd_requests_total",
            "op",
            name,
            METRICS.nbd.ops[cmd as usize].load(Ordering::Relaxed),
        );
    }
    counter(
        &mut out,
        "cubestor_nbd_request_errors_total",
        METRICS.nbd.errors.load(Ordering::Relaxed),
    );
    counter(
        &mut out,
        "cubestor_nbd_read_bytes_total",
        METRICS.nbd.bytes_read.load(Ordering::Relaxed),
    );
    counter(
        &mut out,
        "cubestor_nbd_written_bytes_total",
        METRICS.nbd.bytes_written.load(Ordering::Relaxed),
    );
    counter(
        &mut out,
        "cubestor_nbd_slow_requests_total",
        METRICS.nbd.slow.load(Ordering::Relaxed),
    );
    latency(
        &mut out,
        "cubestor_nbd_request_latency_seconds",
        &METRICS.nbd.latency,
    );

    out.push_str("# TYPE cubestor_backend_ops_total counter\n");
    for op in [
        BackendOp::Read,
        BackendOp::Write,
        BackendOp::Flush,
        BackendOp::Zero,
        BackendOp::Extents,
    ] {
        counter_label(
            &mut out,
            "cubestor_backend_ops_total",
            "op",
            op.name(),
            METRICS.backend.ops[op.index()].load(Ordering::Relaxed),
        );
    }
    counter(
        &mut out,
        "cubestor_backend_errors_total",
        METRICS.backend.errors.load(Ordering::Relaxed),
    );
    counter(
        &mut out,
        "cubestor_backend_read_bytes_total",
        METRICS.backend.bytes_read.load(Ordering::Relaxed),
    );
    counter(
        &mut out,
        "cubestor_backend_written_bytes_total",
        METRICS.backend.bytes_written.load(Ordering::Relaxed),
    );
    latency(
        &mut out,
        "cubestor_backend_op_latency_seconds",
        &METRICS.backend.latency,
    );
    counter(
        &mut out,
        "cubestor_backend_opens_total",
        METRICS.backend_opens.load(Ordering::Relaxed),
    );
    counter(
        &mut out,
        "cubestor_backend_open_errors_total",
        METRICS.backend_open_errors.load(Ordering::Relaxed),
    );
    out
}

pub fn control_snapshot(export: Option<&str>) -> Result<String, String> {
    if let Some(name) = export {
        let Some(volume) = stats::volume(name) else {
            return Err(format!("no such export {name}"));
        };
        let mut out = String::new();
        out.push_str("ok\n");
        emit_volume(&mut out, &volume);
        out.push_str("end\n");
        return Ok(out);
    }
    let mut out = String::new();
    out.push_str("ok\n");
    out.push_str("scope global\n");
    kv(
        &mut out,
        "connections_current",
        METRICS.nbd_current.load(Ordering::Relaxed),
    );
    kv(
        &mut out,
        "connections_accepted",
        METRICS.nbd_accepted.load(Ordering::Relaxed),
    );
    kv(
        &mut out,
        "handshake_rejected",
        METRICS.nbd_handshake_rejected.load(Ordering::Relaxed),
    );
    kv(
        &mut out,
        "nvme_handshake_rejected",
        METRICS.nvme_handshake_rejected.load(Ordering::Relaxed),
    );
    kv(
        &mut out,
        "control_rejected",
        METRICS.control_rejected.load(Ordering::Relaxed),
    );
    kv(
        &mut out,
        "ublk_control_rejected",
        METRICS.ublk_control_rejected.load(Ordering::Relaxed),
    );
    emit_nbd_family(&mut out, "nbd", &METRICS.nbd);
    emit_backend_family(&mut out, "backend", &METRICS.backend);
    kv(
        &mut out,
        "backend.opens",
        METRICS.backend_opens.load(Ordering::Relaxed),
    );
    kv(
        &mut out,
        "backend.open_errors",
        METRICS.backend_open_errors.load(Ordering::Relaxed),
    );
    for volume in stats::volumes() {
        emit_volume(&mut out, &volume);
    }
    out.push_str("end\n");
    Ok(out)
}

fn emit_volume(out: &mut String, volume: &VolumeStats) {
    out.push_str("scope export ");
    out.push_str(&volume.name);
    out.push('\n');
    kv(out, "sessions", volume.sessions.load(Ordering::Relaxed));
    kv(out, "opens", volume.opens.load(Ordering::Relaxed));
    for (i, name) in stats::FRONTEND_OPS.iter().enumerate() {
        kv(
            out,
            &format!("frontend.{name}.ops"),
            volume.frontend_ops[i].load(Ordering::Relaxed),
        );
    }
    kv(
        out,
        "frontend.read.bytes",
        volume.frontend_read_bytes.load(Ordering::Relaxed),
    );
    kv(
        out,
        "frontend.write.bytes",
        volume.frontend_written_bytes.load(Ordering::Relaxed),
    );
    kv(
        out,
        "frontend.errors",
        volume.frontend_errors.load(Ordering::Relaxed),
    );
    kv(
        out,
        "frontend.slow",
        volume.frontend_slow.load(Ordering::Relaxed),
    );
    emit_latency(out, "frontend.latency", &volume.frontend_latency);
    for (i, name) in stats::BACKEND_OPS.iter().enumerate() {
        kv(
            out,
            &format!("backend.{name}.ops"),
            volume.backend_ops[i].load(Ordering::Relaxed),
        );
    }
    kv(
        out,
        "backend.read.bytes",
        volume.backend_read_bytes.load(Ordering::Relaxed),
    );
    kv(
        out,
        "backend.write.bytes",
        volume.backend_written_bytes.load(Ordering::Relaxed),
    );
    kv(
        out,
        "backend.errors",
        volume.backend_errors.load(Ordering::Relaxed),
    );
    emit_latency(out, "backend.latency", &volume.backend_latency);
}

fn emit_nbd_family(out: &mut String, prefix: &str, family: &Family) {
    for cmd in [0, 1, 2, 3, 5, 6, 7, 8] {
        let name = if cmd == 8 { "other" } else { nbd_op(cmd) };
        kv(
            out,
            &format!("{prefix}.{name}.ops"),
            family.ops[cmd as usize].load(Ordering::Relaxed),
        );
    }
    kv(
        out,
        &format!("{prefix}.read.bytes"),
        family.bytes_read.load(Ordering::Relaxed),
    );
    kv(
        out,
        &format!("{prefix}.write.bytes"),
        family.bytes_written.load(Ordering::Relaxed),
    );
    kv(
        out,
        &format!("{prefix}.errors"),
        family.errors.load(Ordering::Relaxed),
    );
    kv(
        out,
        &format!("{prefix}.slow"),
        family.slow.load(Ordering::Relaxed),
    );
    emit_latency(out, &format!("{prefix}.latency"), &family.latency);
}

fn emit_backend_family(out: &mut String, prefix: &str, family: &Family) {
    for op in [
        BackendOp::Read,
        BackendOp::Write,
        BackendOp::Flush,
        BackendOp::Zero,
        BackendOp::Extents,
    ] {
        kv(
            out,
            &format!("{prefix}.{}.ops", op.name()),
            family.ops[op.index()].load(Ordering::Relaxed),
        );
    }
    kv(
        out,
        &format!("{prefix}.read.bytes"),
        family.bytes_read.load(Ordering::Relaxed),
    );
    kv(
        out,
        &format!("{prefix}.write.bytes"),
        family.bytes_written.load(Ordering::Relaxed),
    );
    kv(
        out,
        &format!("{prefix}.errors"),
        family.errors.load(Ordering::Relaxed),
    );
    emit_latency(out, &format!("{prefix}.latency"), &family.latency);
}

fn emit_latency(out: &mut String, prefix: &str, buckets: &[AtomicU64; 5]) {
    for (name, cell) in stats::LATENCY.iter().zip(buckets.iter()) {
        kv(
            out,
            &format!("{prefix}.{name}"),
            cell.load(Ordering::Relaxed),
        );
    }
}

fn kv(out: &mut String, key: &str, value: u64) {
    out.push_str(key);
    out.push(' ');
    out.push_str(&value.to_string());
    out.push('\n');
}

fn counter(out: &mut String, name: &str, value: u64) {
    out.push_str("# TYPE ");
    out.push_str(name);
    out.push_str(" counter\n");
    out.push_str(name);
    out.push(' ');
    out.push_str(&value.to_string());
    out.push('\n');
}

fn gauge(out: &mut String, name: &str, value: u64) {
    out.push_str("# TYPE ");
    out.push_str(name);
    out.push_str(" gauge\n");
    out.push_str(name);
    out.push(' ');
    out.push_str(&value.to_string());
    out.push('\n');
}

fn counter_label(out: &mut String, name: &str, label: &str, label_value: &str, value: u64) {
    out.push_str(name);
    out.push('{');
    out.push_str(label);
    out.push_str("=\"");
    out.push_str(label_value);
    out.push_str("\"} ");
    out.push_str(&value.to_string());
    out.push('\n');
}

fn latency(out: &mut String, name: &str, buckets: &[AtomicU64; 5]) {
    const BOUNDS: [&str; 5] = ["0.0001", "0.001", "0.01", "0.1", "+Inf"];
    out.push_str("# TYPE ");
    out.push_str(name);
    out.push_str(" histogram\n");
    let mut cumulative = 0u64;
    for (bound, cell) in BOUNDS.iter().zip(buckets.iter()) {
        cumulative += cell.load(Ordering::Relaxed);
        out.push_str(name);
        out.push_str("_bucket{le=\"");
        out.push_str(bound);
        out.push_str("\"} ");
        out.push_str(&cumulative.to_string());
        out.push('\n');
    }
    out.push_str(name);
    out.push_str("_count ");
    out.push_str(&cumulative.to_string());
    out.push('\n');
}

pub struct MetricsServer {
    addr: std::net::SocketAddr,
    stop: std::sync::Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MetricsServer {
    pub fn start(addr: std::net::SocketAddr) -> io::Result<Self> {
        let listener = std::net::TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let bound = listener.local_addr()?;
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_flag = std::sync::Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("cubestor-metrics".into())
            .spawn(move || {
                use std::io::Read as _;
                while !stop_flag.load(Ordering::Acquire) {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                    };
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let mut req = [0u8; 512];
                    let n = stream.read(&mut req).unwrap_or(0);
                    let first_line = std::str::from_utf8(&req[..n])
                        .ok()
                        .and_then(|s| s.lines().next())
                        .unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    if path == "/metrics" || path.starts_with("/metrics?") {
                        let body = render();
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(body.as_bytes());
                    } else {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
            })?;
        Ok(Self {
            addr: bound,
            stop,
            handle: Some(handle),
        })
    }

    pub fn local_addr(&self) -> std::net::SocketAddr {
        self.addr
    }
}

impl Drop for MetricsServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub fn refresh_stats() {
    let Some(path) = STATS_PATH.get() else {
        return;
    };
    if let Err(err) = write_stats(path) {
        warn(format_args!("write stats {}: {err}", path.display()));
    }
}

pub fn log_snapshot() {
    info(format_args!("metrics\n{}", render()));
    refresh_stats();
}

fn write_stats(path: &Path) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let text = render();
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_file_reopens_after_the_path_is_replaced() {
        let dir = std::env::temp_dir().join(format!(
            "cubestor-log-rotate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cubestord.log");
        let mut log_file = LogFile {
            path: path.clone(),
            file: open_append(&path).unwrap(),
            last_check: std::time::Instant::now(),
        };
        writeln!(log_file.file, "first").unwrap();
        let rotated = dir.join("cubestord.log.1");
        fs::rename(&path, &rotated).unwrap();
        refresh_log(&mut log_file);
        writeln!(log_file.file, "second").unwrap();
        log_file.file.sync_all().unwrap();
        let old = fs::read_to_string(&rotated).unwrap();
        let new = fs::read_to_string(&path).unwrap();
        assert!(old.contains("first"), "{old}");
        assert!(!old.contains("second"), "{old}");
        assert!(new.contains("second"), "{new}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn levels_parse() {
        assert_eq!(parse_level("debug").unwrap(), Level::Debug);
        assert_eq!(parse_level("WARN").unwrap(), Level::Warn);
        assert!(parse_level("loud").is_err());
    }

    #[test]
    fn render_contains_backend_and_nbd_series() {
        set_metrics_enabled(true);
        record_nbd(
            stats::volume_stats("vol").as_ref(),
            0,
            0,
            4096,
            Duration::from_micros(50),
            0,
        );
        let text = render();
        assert!(text.contains("cubestor_nbd_requests_total{op=\"read\"} "));
        assert!(text.contains("cubestor_nbd_request_latency_seconds_bucket{le=\"0.0001\"} "));
        assert!(text.contains("cubestor_backend_ops_total{op=\"read\"}"));
    }

    #[test]
    fn metrics_http_server_serves_prometheus_text() {
        use std::io::Read as _;
        let srv = MetricsServer::start("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut conn = std::net::TcpStream::connect(srv.local_addr()).unwrap();
        conn.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        conn.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        assert!(resp.contains("cubestor_nbd_connections_current "), "{resp}");
    }

    #[test]
    fn repeated_backend_warnings_are_throttled() {
        let export = format!("throttle-{}", std::process::id());
        let interval = Duration::from_secs(60);
        assert_eq!(
            backend_failure_suppressed(&export, "read", 9, interval),
            Some(0)
        );
        assert_eq!(
            backend_failure_suppressed(&export, "read", 9, interval),
            None
        );
        assert_eq!(
            backend_failure_suppressed(&export, "read", 9, interval),
            None
        );
        assert_eq!(
            backend_failure_suppressed(&export, "write", 9, interval),
            Some(0)
        );
    }

    #[test]
    fn async_logger_drops_without_blocking_when_full_and_logs_summary() {
        static TEST_DROPPED: AtomicU64 = AtomicU64::new(0);
        TEST_DROPPED.store(0, Ordering::Relaxed);

        let dir = std::env::temp_dir().join(format!(
            "cubestor-async-drop-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cubestord.log");

        let logger = AsyncLogger::spawn(2, &TEST_DROPPED, Duration::from_secs(1)).unwrap();
        logger
            .set_file(LogFile {
                path: path.clone(),
                file: open_append(&path).unwrap(),
                last_check: Instant::now(),
            })
            .unwrap();
        assert!(logger.flush(Duration::from_secs(2)));

        // Pause the worker thread deterministically using the test gate.
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        logger
            .tx
            .send(LogCommand::Gate {
                entered: entered_tx,
                release: release_rx,
            })
            .unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker should enter gate");

        // Fill the bounded capacity-2 channel, then send 5 extra messages that must drop immediately.
        let start = Instant::now();
        for i in 0..7 {
            logger.try_log(Level::Info, format!("cubestord: info: msg-{i}"));
        }
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "try_log blocked when channel was full"
        );
        assert_eq!(TEST_DROPPED.load(Ordering::Relaxed), 5);

        // Release worker and flush.
        drop(release_tx);
        assert!(logger.flush(Duration::from_secs(2)));
        assert_eq!(TEST_DROPPED.load(Ordering::Relaxed), 0);

        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("msg-0"), "{content}");
        assert!(content.contains("msg-1"), "{content}");
        assert!(!content.contains("msg-2"), "{content}");
        assert!(
            content.contains("dropped 5 log messages"),
            "expected dropped summary in log: {content}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_logger_reopens_log_file_after_rotation() {
        static TEST_ROTATE_DROPPED: AtomicU64 = AtomicU64::new(0);
        TEST_ROTATE_DROPPED.store(0, Ordering::Relaxed);

        let dir = std::env::temp_dir().join(format!(
            "cubestor-async-rotate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cubestord.log");

        let logger =
            AsyncLogger::spawn(16, &TEST_ROTATE_DROPPED, Duration::from_millis(10)).unwrap();
        logger
            .set_file(LogFile {
                path: path.clone(),
                file: open_append(&path).unwrap(),
                last_check: Instant::now(),
            })
            .unwrap();
        logger.try_log(Level::Info, "cubestord: info: before-rotate".to_string());
        assert!(logger.flush(Duration::from_secs(2)));

        let rotated = dir.join("cubestord.log.1");
        fs::rename(&path, &rotated).unwrap();
        std::thread::sleep(Duration::from_millis(20));

        logger.try_log(Level::Info, "cubestord: info: after-rotate".to_string());
        assert!(logger.flush(Duration::from_secs(2)));

        let old = fs::read_to_string(&rotated).unwrap();
        let new = fs::read_to_string(&path).unwrap();
        assert!(old.contains("before-rotate"), "{old}");
        assert!(!old.contains("after-rotate"), "{old}");
        assert!(new.contains("after-rotate"), "{new}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_logger_sync_line_delivers_and_flushes_even_after_backpressure() {
        static TEST_SYNC_DROPPED: AtomicU64 = AtomicU64::new(0);
        TEST_SYNC_DROPPED.store(0, Ordering::Relaxed);

        let dir = std::env::temp_dir().join(format!(
            "cubestor-async-sync-line-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cubestord.log");

        let logger = AsyncLogger::spawn(1, &TEST_SYNC_DROPPED, Duration::from_secs(1)).unwrap();
        logger
            .set_file(LogFile {
                path: path.clone(),
                file: open_append(&path).unwrap(),
                last_check: Instant::now(),
            })
            .unwrap();
        assert!(logger.flush(Duration::from_secs(2)));

        // Gate the worker and fill the single channel slot.
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        logger
            .tx
            .send(LogCommand::Gate {
                entered: entered_tx,
                release: release_rx,
            })
            .unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker should enter gate");
        logger.try_log(Level::Info, "cubestord: info: filler".to_string());

        // Release the worker shortly after so log_sync retries and succeeds.
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            drop(release_tx);
        });
        let delivered = logger.log_sync(
            Level::Error,
            "cubestord: error: fatal crc mismatch".to_string(),
            Duration::from_secs(2),
        );
        releaser.join().unwrap();
        assert_eq!(delivered, Ok(true));

        // Immediately readable without calling flush().
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("fatal crc mismatch"), "{content}");

        // A disconnected logger returns Err(text) so callers can fall back synchronously.
        let (tx, rx) = mpsc::sync_channel(1);
        drop(rx);
        let dead = AsyncLogger {
            tx,
            dropped: &TEST_SYNC_DROPPED,
        };
        assert_eq!(
            dead.log_sync(
                Level::Error,
                "cubestord: error: fallback".to_string(),
                Duration::from_millis(50),
            ),
            Err("cubestord: error: fallback".to_string())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_fallback_writes_to_log_file_without_async_worker() {
        let dir = std::env::temp_dir().join(format!(
            "cubestor-sync-fallback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cubestord.log");

        let mut file = Some(LogFile {
            path: path.clone(),
            file: open_append(&path).unwrap(),
            last_check: Instant::now(),
        });
        write_log_line(
            &mut file,
            Duration::from_secs(1),
            Level::Info,
            "cubestord: info: pre-start-line",
        );
        file.as_mut().unwrap().file.flush().unwrap();

        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("pre-start-line"), "{content}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn backend_failure_levels_and_suppressed_counts() {
        for errno in [
            libc::EINVAL,
            libc::EROFS,
            libc::ENOSPC,
            libc::EPERM,
            libc::EBUSY,
            libc::ENOTSUP,
        ] {
            assert_eq!(backend_failure_level(errno), Level::Info);
        }
        assert_eq!(backend_failure_level(libc::EIO), Level::Warn);

        let mut limiter: KeyedRateLimiter<BackendFailureKey> =
            KeyedRateLimiter::new(FAILURE_LOG_CAP, Duration::from_secs(1));
        let t0 = Instant::now();
        let mut hit = |export: &str, op: &'static str, errno: i32, ms: u64| {
            limiter.check_with_at(
                |k| k.errno == errno && k.op == op && k.export == export,
                || BackendFailureKey {
                    export: export.to_string(),
                    op,
                    errno,
                },
                t0 + Duration::from_millis(ms),
            )
        };

        assert_eq!(hit("vol-a", "write", libc::ENOSPC, 0), Some(0));
        assert_eq!(hit("vol-a", "write", libc::ENOSPC, 200), None);
        assert_eq!(hit("vol-a", "write", libc::ENOSPC, 500), None);
        assert_eq!(hit("vol-a", "write", libc::EROFS, 500), Some(0));
        assert_eq!(hit("vol-a", "write", libc::EROFS, 800), None);
        assert_eq!(hit("vol-a", "write", libc::ENOSPC, 1000), Some(2));
        assert_eq!(hit("vol-a", "write", libc::EROFS, 1500), Some(1));
    }

    #[test]
    fn failure_slot_eviction_and_expiry_preserve_active_windows() {
        let interval = Duration::from_secs(1);
        let t0 = Instant::now();

        // Full of active slots: evict only the oldest (vol-a); keep vol-b..vol-d intact.
        let mut limiter: KeyedRateLimiter<BackendFailureKey> = KeyedRateLimiter::new(3, interval);
        let mut hit = |exp: &str, ms: u64| {
            limiter.check_with_at(
                |k| k.errno == libc::ENOSPC && k.op == "write" && k.export == exp,
                || BackendFailureKey {
                    export: exp.to_string(),
                    op: "write",
                    errno: libc::ENOSPC,
                },
                t0 + Duration::from_millis(ms),
            )
        };
        assert_eq!(hit("vol-a", 0), Some(0));
        assert_eq!(hit("vol-b", 100), Some(0));
        assert_eq!(hit("vol-c", 200), Some(0));
        assert_eq!(hit("vol-b", 250), None);
        assert_eq!(hit("vol-d", 300), Some(0));
        assert_eq!(hit("vol-b", 350), None);
        assert_eq!(hit("vol-c", 360), None);
        assert_eq!(hit("vol-d", 370), None);
        assert_eq!(hit("vol-b", 1100), Some(2));
        assert_eq!(limiter.len(), 3);
        assert!(!limiter.slots.iter().any(|slot| slot.key.export == "vol-a"));

        // Expired slots are purged before evicting any active slot.
        let mut limiter: KeyedRateLimiter<BackendFailureKey> = KeyedRateLimiter::new(3, interval);
        let mut hit = |exp: &str, ms: u64| {
            limiter.check_with_at(
                |k| k.errno == libc::EIO && k.op == "read" && k.export == exp,
                || BackendFailureKey {
                    export: exp.to_string(),
                    op: "read",
                    errno: libc::EIO,
                },
                t0 + Duration::from_millis(ms),
            )
        };
        assert_eq!(hit("exp-1", 0), Some(0));
        assert_eq!(hit("exp-2", 50), Some(0));
        assert_eq!(hit("active", 700), Some(0));
        assert_eq!(hit("active", 800), None);
        assert_eq!(hit("fresh", 1100), Some(0));
        assert_eq!(hit("active", 1200), None);
        assert_eq!(hit("active", 1700), Some(2));
        assert_eq!(limiter.len(), 2);
        assert!(limiter.slots.iter().any(|slot| slot.key.export == "active"));
        assert!(limiter.slots.iter().any(|slot| slot.key.export == "fresh"));
    }

    #[test]
    fn global_rate_limiter_suppresses_excess_and_recovers_with_summary() {
        let t0 = Instant::now();
        let limiter = GlobalRateLimiter::new(Duration::from_secs(1), t0, 2, 3, 2);

        // Window 0: Info allows 3, suppresses 2.
        assert_eq!(
            limiter.check_at(Level::Info, t0),
            RateLimitDecision::Allow { suppressed: 0 }
        );
        assert_eq!(
            limiter.check_at(Level::Info, t0 + Duration::from_millis(10)),
            RateLimitDecision::Allow { suppressed: 0 }
        );
        assert_eq!(
            limiter.check_at(Level::Info, t0 + Duration::from_millis(20)),
            RateLimitDecision::Allow { suppressed: 0 }
        );
        assert_eq!(
            limiter.check_at(Level::Info, t0 + Duration::from_millis(30)),
            RateLimitDecision::Suppress
        );
        assert_eq!(
            limiter.check_at(Level::Info, t0 + Duration::from_millis(40)),
            RateLimitDecision::Suppress
        );

        // Window 1: first Info recovers and reports suppressed=2, then resets.
        assert_eq!(
            limiter.check_at(Level::Info, t0 + Duration::from_secs(1)),
            RateLimitDecision::Allow { suppressed: 2 }
        );
        assert_eq!(
            limiter.check_at(Level::Info, t0 + Duration::from_millis(1010)),
            RateLimitDecision::Allow { suppressed: 0 }
        );
        assert_eq!(
            limiter.check_at(Level::Info, t0 + Duration::from_millis(1020)),
            RateLimitDecision::Allow { suppressed: 0 }
        );
        assert_eq!(
            limiter.check_at(Level::Info, t0 + Duration::from_millis(1030)),
            RateLimitDecision::Suppress
        );

        // Draining suppressed counts (as flush_logs does) reports trailing 1 and resets.
        let mut summaries = Vec::new();
        emit_rate_limit_summaries_with(&limiter, |lvl, line| summaries.push((lvl, line)));
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].0, Level::Warn);
        assert!(
            summaries[0].1.contains("rate-limited 1 info log messages"),
            "{}",
            summaries[0].1
        );
        assert_eq!(limiter.take_suppressed(Level::Info), 0);
    }

    #[test]
    fn global_rate_limiter_isolates_levels_and_exempts_error() {
        let t0 = Instant::now();
        let limiter = GlobalRateLimiter::new(Duration::from_secs(1), t0, 1, 1, 1);

        // Saturate Debug and Info completely.
        assert_eq!(
            limiter.check_at(Level::Debug, t0),
            RateLimitDecision::Allow { suppressed: 0 }
        );
        for _ in 0..50 {
            assert_eq!(
                limiter.check_at(Level::Debug, t0),
                RateLimitDecision::Suppress
            );
        }
        assert_eq!(
            limiter.check_at(Level::Info, t0),
            RateLimitDecision::Allow { suppressed: 0 }
        );
        for _ in 0..50 {
            assert_eq!(
                limiter.check_at(Level::Info, t0),
                RateLimitDecision::Suppress
            );
        }

        // Warn is unaffected by Debug/Info storms.
        assert_eq!(
            limiter.check_at(Level::Warn, t0),
            RateLimitDecision::Allow { suppressed: 0 }
        );
        assert_eq!(
            limiter.check_at(Level::Warn, t0),
            RateLimitDecision::Suppress
        );

        // Error is never rate-limited even when all other levels are saturated.
        for _ in 0..100 {
            assert_eq!(
                limiter.check_at(Level::Error, t0),
                RateLimitDecision::Allow { suppressed: 0 }
            );
        }
        assert_eq!(limiter.take_suppressed(Level::Error), 0);
        assert_eq!(limiter.take_suppressed(Level::Warn), 1);
        assert_eq!(limiter.take_suppressed(Level::Info), 50);
        assert_eq!(limiter.take_suppressed(Level::Debug), 50);
    }

    #[test]
    fn global_rate_limiter_end_to_end_with_async_logger() {
        static TEST_RL_DROPPED: AtomicU64 = AtomicU64::new(0);
        TEST_RL_DROPPED.store(0, Ordering::Relaxed);

        let dir = std::env::temp_dir().join(format!(
            "cubestor-global-rl-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cubestord.log");

        let logger = AsyncLogger::spawn(64, &TEST_RL_DROPPED, Duration::from_secs(1)).unwrap();
        logger
            .set_file(LogFile {
                path: path.clone(),
                file: open_append(&path).unwrap(),
                last_check: Instant::now(),
            })
            .unwrap();
        assert!(logger.flush(Duration::from_secs(2)));

        let t0 = Instant::now();
        let limiter = GlobalRateLimiter::new(Duration::from_secs(1), t0, 2, 2, 2);
        let emit = |level: Level, text: String| {
            if level == Level::Error {
                assert_eq!(
                    logger.log_sync(level, text, Duration::from_secs(2)),
                    Ok(true)
                );
            } else {
                logger.try_log(level, text);
            }
        };

        // Flood 5 Info messages in window 0: first 2 pass, next 3 suppressed.
        for i in 0..5 {
            log_with_limiter(
                &limiter,
                t0,
                Level::Info,
                format_args!("storm-info-{i}"),
                &emit,
            );
        }
        // Error passes synchronously even while Info is saturated.
        log_with_limiter(
            &limiter,
            t0,
            Level::Error,
            format_args!("critical-error-during-storm"),
            &emit,
        );
        // Window 1: Info recovers and emits summary before the new line.
        log_with_limiter(
            &limiter,
            t0 + Duration::from_secs(1),
            Level::Info,
            format_args!("recovered-info"),
            &emit,
        );
        // Saturate Warn in window 1, then flush summaries without a window 2 message.
        for i in 0..4 {
            log_with_limiter(
                &limiter,
                t0 + Duration::from_secs(1),
                Level::Warn,
                format_args!("storm-warn-{i}"),
                &emit,
            );
        }
        emit_rate_limit_summaries_with(&limiter, &emit);
        assert!(logger.flush(Duration::from_secs(2)));

        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("storm-info-0"), "{content}");
        assert!(content.contains("storm-info-1"), "{content}");
        assert!(!content.contains("storm-info-2"), "{content}");
        assert!(content.contains("critical-error-during-storm"), "{content}");
        assert!(
            content.contains("rate-limited 3 info log messages"),
            "{content}"
        );
        assert!(content.contains("recovered-info"), "{content}");
        assert!(
            content.contains("rate-limited 2 warn log messages"),
            "{content}"
        );
        assert_eq!(TEST_RL_DROPPED.load(Ordering::Relaxed), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keyed_rate_limiter_generic_dedup_zero_alloc_hit_and_zero_cap() {
        let t0 = Instant::now();
        let mut limiter: KeyedRateLimiter<(&'static str, u32)> =
            KeyedRateLimiter::new(2, Duration::from_secs(1));

        assert_eq!(limiter.check_at(("k1", 1), t0), Some(0));
        assert_eq!(
            limiter.check_at(("k1", 1), t0 + Duration::from_millis(100)),
            None
        );

        // Verify check_with_at does NOT invoke make_key on an existing key hit.
        let mut constructed = false;
        assert_eq!(
            limiter.check_with_at(
                |k| *k == ("k1", 1),
                || {
                    constructed = true;
                    ("k1", 1)
                },
                t0 + Duration::from_millis(200),
            ),
            None
        );
        assert!(!constructed, "make_key must not be called on cache hit");

        // Recovery reports 2 suppressed copies.
        assert_eq!(
            limiter.check_at(("k1", 1), t0 + Duration::from_secs(1)),
            Some(2)
        );
        assert_eq!(limiter.len(), 1);
        assert!(!limiter.is_empty());

        // Zero-capacity limiter always allows and stores no entries.
        let mut zero_cap: KeyedRateLimiter<u32> = KeyedRateLimiter::new(0, Duration::from_secs(1));
        assert_eq!(zero_cap.check_at(42, t0), Some(0));
        assert_eq!(zero_cap.check_at(42, t0), Some(0));
        assert!(zero_cap.is_empty());
    }

    #[test]
    fn reused_limiters_throttle_volume_open_and_slow_io_while_keeping_metrics() {
        set_metrics_enabled(true);

        // Volume open failure limiter deduplicates per (export, errno) while
        // always incrementing backend_open_errors.
        let export = format!("open-throttle-{}", std::process::id());
        let err = crate::core::Error::new(libc::ENOENT, "missing");
        let before_open_errs = METRICS.backend_open_errors.load(Ordering::Relaxed);
        assert_eq!(
            VOLUME_OPEN_FAILURE_LIMITER.allow_with(
                |k| k.errno == err.errno && k.export == export,
                || VolumeOpenFailureKey {
                    export: export.clone(),
                    errno: err.errno,
                },
            ),
            Some(0)
        );
        // Subsequent volume_open_failed calls within 1s are throttled at the
        // log layer, but still bump metrics.
        volume_open_failed(&export, &err);
        volume_open_failed(&export, &err);
        assert_eq!(
            METRICS.backend_open_errors.load(Ordering::Relaxed),
            before_open_errs + 2
        );
        // Different errno is tracked independently.
        assert_eq!(
            VOLUME_OPEN_FAILURE_LIMITER.allow_with(
                |k| k.errno == libc::EIO && k.export == export,
                || VolumeOpenFailureKey {
                    export: export.clone(),
                    errno: libc::EIO,
                },
            ),
            Some(0)
        );

        // Slow I/O limiter deduplicates per (frontend, export, op) while
        // always incrementing slow request counters.
        let slow_export = format!("slow-throttle-{}", std::process::id());
        let vol = stats::volume_stats(&slow_export);
        let before_nbd_slow = METRICS.nbd.slow.load(Ordering::Relaxed);
        let before_vol_slow = vol.frontend_slow.load(Ordering::Relaxed);

        record_nbd(vol.as_ref(), 0, 0, 4096, Duration::from_millis(150), 0);
        assert_eq!(
            SLOW_IO_LIMITER.allow_with(
                |k| k.frontend == "nbd" && k.op == "read" && k.export == slow_export,
                || SlowIoKey {
                    frontend: "nbd",
                    export: slow_export.clone(),
                    op: "read",
                },
            ),
            None
        );
        record_nbd(vol.as_ref(), 0, 4096, 4096, Duration::from_millis(200), 0);
        record_frontend(
            "ublk",
            vol.as_ref(),
            1,
            0,
            4096,
            Duration::from_millis(120),
            0,
        );
        assert_eq!(
            SLOW_IO_LIMITER.allow_with(
                |k| k.frontend == "ublk" && k.op == "write" && k.export == slow_export,
                || SlowIoKey {
                    frontend: "ublk",
                    export: slow_export.clone(),
                    op: "write",
                },
            ),
            None
        );
        assert_eq!(
            METRICS.nbd.slow.load(Ordering::Relaxed),
            before_nbd_slow + 2
        );
        assert_eq!(
            vol.frontend_slow.load(Ordering::Relaxed),
            before_vol_slow + 3
        );
    }
}
