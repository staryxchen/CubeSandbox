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

//! Per-volume counters shared by every frontend.
//!
//! The hot path keeps an `Arc` on the open session and only bumps atomics.
//! The registry lock is taken when a volume name is opened and when a
//! control client asks for a snapshot. Active volumes are never evicted;
//! disconnected (`sessions == 0`) volumes are retained in a bounded idle
//! cache so cumulative counters remain inspectable after disconnect while
//! bounding memory under ephemeral volume churn.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const FRONTEND_OPS: [&str; 5] = ["read", "write", "flush", "zero", "other"];
pub const BACKEND_OPS: [&str; 5] = ["read", "write", "flush", "zero", "extents"];
pub const LATENCY: [&str; 5] = ["lt_100us", "lt_1ms", "lt_10ms", "lt_100ms", "ge_100ms"];

const MAX_IDLE_VOLUMES: usize = 1024;

fn next_idle_seq() -> u64 {
    static IDLE_SEQ: AtomicU64 = AtomicU64::new(1);
    IDLE_SEQ.fetch_add(1, Ordering::Relaxed)
}

pub struct VolumeStats {
    pub name: String,
    pub sessions: AtomicU64,
    pub opens: AtomicU64,
    pub backend_ops: [AtomicU64; 5],
    pub backend_errors: AtomicU64,
    pub backend_read_bytes: AtomicU64,
    pub backend_written_bytes: AtomicU64,
    pub backend_latency: [AtomicU64; 5],
    pub frontend_ops: [AtomicU64; 5],
    pub frontend_errors: AtomicU64,
    pub frontend_read_bytes: AtomicU64,
    pub frontend_written_bytes: AtomicU64,
    pub frontend_slow: AtomicU64,
    pub frontend_latency: [AtomicU64; 5],
    idle_seq: AtomicU64,
}

impl VolumeStats {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            sessions: AtomicU64::new(0),
            opens: AtomicU64::new(0),
            backend_ops: std::array::from_fn(|_| AtomicU64::new(0)),
            backend_errors: AtomicU64::new(0),
            backend_read_bytes: AtomicU64::new(0),
            backend_written_bytes: AtomicU64::new(0),
            backend_latency: std::array::from_fn(|_| AtomicU64::new(0)),
            frontend_ops: std::array::from_fn(|_| AtomicU64::new(0)),
            frontend_errors: AtomicU64::new(0),
            frontend_read_bytes: AtomicU64::new(0),
            frontend_written_bytes: AtomicU64::new(0),
            frontend_slow: AtomicU64::new(0),
            frontend_latency: std::array::from_fn(|_| AtomicU64::new(0)),
            idle_seq: AtomicU64::new(next_idle_seq()),
        }
    }

    pub fn session_open(&self) {
        self.sessions.fetch_add(1, Ordering::Relaxed);
        self.opens.fetch_add(1, Ordering::Relaxed);
    }

    pub fn session_close(&self) {
        let prev = self
            .sessions
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.saturating_sub(1))
            })
            .unwrap_or(0);
        if prev <= 1 {
            self.idle_seq.store(next_idle_seq(), Ordering::Release);
        }
    }
}

fn is_idle(stats: &Arc<VolumeStats>) -> bool {
    stats.sessions.load(Ordering::Acquire) == 0 && Arc::strong_count(stats) == 1
}

struct StatsRegistry {
    entries: BTreeMap<String, Arc<VolumeStats>>,
    max_idle: usize,
}

impl StatsRegistry {
    fn new(max_idle: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            max_idle,
        }
    }

    fn volume_stats(&mut self, name: &str) -> Arc<VolumeStats> {
        if let Some(stats) = self.entries.get(name) {
            stats.idle_seq.store(next_idle_seq(), Ordering::Release);
            return Arc::clone(stats);
        }
        self.evict_idle();
        let stats = Arc::new(VolumeStats::new(name));
        self.entries.insert(name.to_string(), Arc::clone(&stats));
        stats
    }

    fn volumes(&self) -> Vec<Arc<VolumeStats>> {
        self.entries.values().cloned().collect()
    }

    fn volume(&self, name: &str) -> Option<Arc<VolumeStats>> {
        self.entries.get(name).cloned()
    }

    fn evict_idle(&mut self) {
        if self.entries.len() <= self.max_idle {
            return;
        }
        let mut idle: Vec<(u64, String)> = self
            .entries
            .iter()
            .filter(|(_, stats)| is_idle(stats))
            .map(|(name, stats)| (stats.idle_seq.load(Ordering::Acquire), name.clone()))
            .collect();
        if idle.len() <= self.max_idle {
            return;
        }
        let to_evict = idle.len() - self.max_idle;
        idle.select_nth_unstable_by_key(to_evict - 1, |(seq, _)| *seq);
        for (_, name) in &idle[..to_evict] {
            self.entries.remove(name);
        }
    }
}

fn registry() -> &'static Mutex<StatsRegistry> {
    static REGISTRY: OnceLock<Mutex<StatsRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(StatsRegistry::new(MAX_IDLE_VOLUMES)))
}

pub fn volume_stats(name: &str) -> Arc<VolumeStats> {
    let mut reg = registry().lock().unwrap_or_else(|err| err.into_inner());
    reg.volume_stats(name)
}

pub fn volumes() -> Vec<Arc<VolumeStats>> {
    let reg = registry().lock().unwrap_or_else(|err| err.into_inner());
    reg.volumes()
}

pub fn volume(name: &str) -> Option<Arc<VolumeStats>> {
    let reg = registry().lock().unwrap_or_else(|err| err.into_inner());
    reg.volume(name)
}

/// Map an NBD command number onto the frontend-neutral op slots.
pub fn frontend_op_from_nbd(cmd: u16) -> usize {
    match cmd {
        0 => 0,
        1 => 1,
        3 => 2,
        6 => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn unique_name(tag: &str) -> String {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        format!("stats-test-{tag}-{}-{id}", std::process::id())
    }

    #[test]
    fn disconnected_volume_retains_cumulative_counters_across_reconnect() {
        let mut reg = StatsRegistry::new(4);

        let s1 = reg.volume_stats("vol");
        s1.session_open();
        s1.frontend_ops[0].fetch_add(5, Ordering::Relaxed);
        s1.frontend_read_bytes.fetch_add(4096, Ordering::Relaxed);
        s1.session_close();
        drop(s1);

        // Post-disconnect inspection sees sessions == 0 with cumulative counters intact.
        let idle = reg.volume("vol").expect("idle volume must remain cached");
        assert_eq!(idle.sessions.load(Ordering::Relaxed), 0);
        assert_eq!(idle.opens.load(Ordering::Relaxed), 1);
        assert_eq!(idle.frontend_ops[0].load(Ordering::Relaxed), 5);
        assert_eq!(idle.frontend_read_bytes.load(Ordering::Relaxed), 4096);
        drop(idle);

        // Reconnecting reuses the same VolumeStats and increments cumulative opens.
        let s2 = reg.volume_stats("vol");
        s2.session_open();
        assert_eq!(s2.sessions.load(Ordering::Relaxed), 1);
        assert_eq!(s2.opens.load(Ordering::Relaxed), 2);
        assert_eq!(s2.frontend_ops[0].load(Ordering::Relaxed), 5);
        s2.session_close();
        drop(s2);
    }

    #[test]
    fn active_volumes_are_never_evicted_past_idle_cap() {
        let mut reg = StatsRegistry::new(2);

        let mut active = Vec::new();
        for i in 0..5 {
            let s = reg.volume_stats(&format!("active-{i}"));
            s.session_open();
            active.push(s);
        }

        assert_eq!(reg.volumes().len(), 5);
        for i in 0..5 {
            assert!(reg.volume(&format!("active-{i}")).is_some());
        }

        for s in active {
            s.session_close();
        }
    }

    #[test]
    fn oldest_idle_volumes_are_evicted_past_cap() {
        let mut reg = StatsRegistry::new(2);

        // Open v1 and v2 concurrently; close v2 first so v2 is the oldest idle.
        let v1 = reg.volume_stats("v1");
        v1.session_open();
        let v2 = reg.volume_stats("v2");
        v2.session_open();
        v2.session_close();
        drop(v2);
        v1.session_close();
        drop(v1);

        // Open and close v3 -> now 3 idle entries (v2 oldest, then v1, then v3).
        let v3 = reg.volume_stats("v3");
        v3.session_open();
        v3.session_close();
        drop(v3);

        // Opening v4 triggers eviction of oldest idle (v2), keeping v1, v3, and active v4.
        let v4 = reg.volume_stats("v4");
        v4.session_open();
        assert!(
            reg.volume("v2").is_none(),
            "oldest idle v2 should be evicted"
        );
        assert!(reg.volume("v1").is_some(), "newer idle v1 should remain");
        assert!(reg.volume("v3").is_some(), "newest idle v3 should remain");
        assert!(reg.volume("v4").is_some(), "active v4 should remain");

        // Reopening v1 refreshes its recency, so after closing v1 and v4, v3 is oldest idle.
        let v1_reopen = reg.volume_stats("v1");
        v1_reopen.session_open();
        assert_eq!(v1_reopen.opens.load(Ordering::Relaxed), 2);
        v1_reopen.session_close();
        drop(v1_reopen);
        v4.session_close();
        drop(v4);

        let v5 = reg.volume_stats("v5");
        v5.session_open();
        assert!(
            reg.volume("v3").is_none(),
            "oldest idle v3 should be evicted"
        );
        assert!(reg.volume("v1").is_some(), "refreshed v1 should remain");
        assert!(
            reg.volume("v4").is_some(),
            "recently closed v4 should remain"
        );
        assert!(reg.volume("v5").is_some(), "active v5 should remain");
        v5.session_close();
    }

    #[test]
    fn zero_idle_cap_evicts_all_idle_but_keeps_active() {
        let mut reg = StatsRegistry::new(0);

        let active = reg.volume_stats("active");
        active.session_open();

        let idle = reg.volume_stats("idle");
        idle.session_open();
        idle.session_close();
        drop(idle);

        let next = reg.volume_stats("next");
        next.session_open();
        assert!(reg.volume("idle").is_none());
        assert!(reg.volume("active").is_some());
        assert!(reg.volume("next").is_some());

        active.session_close();
        next.session_close();
    }

    #[test]
    fn concurrent_reopen_and_close_preserves_cumulative_opens() {
        let name = unique_name("concurrent");
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let name = name.clone();
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        let s = volume_stats(&name);
                        s.session_open();
                        let _ = volume(&name);
                        s.session_close();
                        drop(s);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let stats = volume(&name).expect("volume should remain in idle cache");
        assert_eq!(stats.sessions.load(Ordering::Relaxed), 0);
        assert_eq!(stats.opens.load(Ordering::Relaxed), 8 * 200);
    }
}
