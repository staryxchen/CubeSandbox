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
//! The registry lock is taken when a volume name is first seen and when a
//! control client asks for a snapshot.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub const FRONTEND_OPS: [&str; 5] = ["read", "write", "flush", "zero", "other"];
pub const BACKEND_OPS: [&str; 5] = ["read", "write", "flush", "zero", "extents"];
pub const LATENCY: [&str; 5] = ["lt_100us", "lt_1ms", "lt_10ms", "lt_100ms", "ge_100ms"];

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
        }
    }

    pub fn session_open(&self) {
        self.sessions.fetch_add(1, Ordering::Relaxed);
        self.opens.fetch_add(1, Ordering::Relaxed);
    }

    pub fn session_close(&self) {
        let _ = self
            .sessions
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.saturating_sub(1))
            });
    }
}

impl Drop for VolumeStats {
    fn drop(&mut self) {
        let mut map = registry().lock().unwrap_or_else(|err| err.into_inner());
        if let Some(entry) = map.get(&self.name) {
            if entry.strong_count() == 0 {
                map.remove(&self.name);
            }
        }
    }
}

fn registry() -> &'static Mutex<BTreeMap<String, Weak<VolumeStats>>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<String, Weak<VolumeStats>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub fn volume_stats(name: &str) -> Arc<VolumeStats> {
    let mut map = registry().lock().unwrap_or_else(|err| err.into_inner());
    if let Some(stats) = map.get(name).and_then(Weak::upgrade) {
        return stats;
    }
    let stats = Arc::new(VolumeStats::new(name));
    map.insert(name.to_string(), Arc::downgrade(&stats));
    stats
}

pub fn volumes() -> Vec<Arc<VolumeStats>> {
    let mut result = Vec::new();
    {
        let mut map = registry().lock().unwrap_or_else(|err| err.into_inner());
        map.retain(|_, weak| {
            if let Some(stats) = weak.upgrade() {
                result.push(stats);
                true
            } else {
                false
            }
        });
    }
    result
}

pub fn volume(name: &str) -> Option<Arc<VolumeStats>> {
    let mut map = registry().lock().unwrap_or_else(|err| err.into_inner());
    match map.get(name) {
        Some(weak) => match weak.upgrade() {
            Some(stats) => Some(stats),
            None => {
                map.remove(name);
                None
            }
        },
        None => None,
    }
}

pub fn remove_volume(name: &str) {
    let mut map = registry().lock().unwrap_or_else(|err| err.into_inner());
    if let Some(weak) = map.get(name) {
        if weak.strong_count() == 0 {
            map.remove(name);
        }
    }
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
    fn volume_is_reclaimed_when_last_arc_drops() {
        let name = unique_name("reclaim");
        let s1 = volume_stats(&name);
        let s2 = volume_stats(&name);
        assert!(Arc::ptr_eq(&s1, &s2));
        assert!(volume(&name).is_some());
        assert!(volumes().iter().any(|v| v.name == name));

        drop(s1);
        assert!(volume(&name).is_some());

        drop(s2);
        assert!(volume(&name).is_none());
        assert!(!volumes().iter().any(|v| v.name == name));
        assert!(!registry()
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .contains_key(&name));
    }

    #[test]
    fn dropping_old_stats_does_not_evict_reopened_volume() {
        let name = unique_name("reopen-race");
        let old = volume_stats(&name);
        let replacement = Arc::new(VolumeStats::new(&name));
        {
            let mut map = registry().lock().unwrap_or_else(|err| err.into_inner());
            map.insert(name.clone(), Arc::downgrade(&replacement));
        }

        // Old stats drops after the registry entry was replaced by a new live Arc.
        drop(old);

        let current = volume(&name).expect("replacement volume must remain registered");
        assert!(Arc::ptr_eq(&current, &replacement));
        drop(current);
        drop(replacement);
        assert!(volume(&name).is_none());
    }

    #[test]
    fn concurrent_reopen_and_drop_keeps_registry_consistent() {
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
        assert!(volume(&name).is_none());
        assert!(!registry()
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .contains_key(&name));
    }

    #[test]
    fn remove_volume_only_removes_idle_entries() {
        let active_name = unique_name("remove-active");
        let active = volume_stats(&active_name);
        remove_volume(&active_name);
        assert!(volume(&active_name).is_some());
        drop(active);

        let stale_name = unique_name("remove-stale");
        {
            let mut map = registry().lock().unwrap_or_else(|err| err.into_inner());
            map.insert(stale_name.clone(), Weak::new());
        }
        remove_volume(&stale_name);
        assert!(!registry()
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .contains_key(&stale_name));

        // Removing a non-existent entry is a safe no-op.
        remove_volume(&unique_name("remove-missing"));
    }

    #[test]
    fn volume_and_volumes_prune_dead_weak_entries() {
        let dead_single = unique_name("dead-single");
        let dead_list = unique_name("dead-list");
        {
            let mut map = registry().lock().unwrap_or_else(|err| err.into_inner());
            map.insert(dead_single.clone(), Weak::new());
            map.insert(dead_list.clone(), Weak::new());
        }

        assert!(volume(&dead_single).is_none());
        assert!(!registry()
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .contains_key(&dead_single));

        let active = volumes();
        assert!(!active.iter().any(|v| v.name == dead_list));
        assert!(!registry()
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .contains_key(&dead_list));
    }
}
