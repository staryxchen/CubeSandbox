// Copyright (c) 2026 Tencent Inc.
// SPDX-License-Identifier: Apache-2.0
//

package localcache

import (
	"container/list"
	"context"
	"encoding/json"
	"errors"
	"strings"
	"sync"
	"time"

	"github.com/gomodule/redigo/redis"
	"github.com/google/uuid"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/config"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/log"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/wrapredis"
	sandboxtypes "github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/service/sandbox/types"
)

const (
	defaultSandboxListSnapshotTTL        = 45 * time.Second
	minSandboxListSnapshotTTL            = 5 * time.Second
	maxSandboxListSnapshotTTL            = 5 * time.Minute
	defaultSandboxListSnapshotMaxEntries = 256
	defaultSandboxListSnapshotMaxBytes   = int64(64 * 1024 * 1024) // 64 MiB
	estimatedBytesPerSandboxBrief        = int64(1024)
	sandboxListSnapshotRedisPrefix       = "sandbox_list_snapshot:"
)

// SandboxListSnapshot stores a sorted, post-filter list of sandboxes for
// short-TTL server-side pagination slicing.
type SandboxListSnapshot struct {
	ID        string                           `json:"id"`
	QueryKey  string                           `json:"query_key"`
	Items     []*sandboxtypes.SandboxBriefData `json:"items"`
	CreatedAt time.Time                        `json:"created_at"`
	ExpireAt  time.Time                        `json:"expire_at"`
	sizeBytes int64
	elem      *list.Element
}

type sandboxListSnapshotStore struct {
	mu         sync.RWMutex
	entries    map[string]*SandboxListSnapshot
	lru        *list.List // front = most recently used, back = least recently used
	totalBytes int64
	nowFn      func() time.Time
	useRedis   bool
}

var listSnapshotStore = newSandboxListSnapshotStoreWithRedis(true)

func newSandboxListSnapshotStore() *sandboxListSnapshotStore {
	return newSandboxListSnapshotStoreWithRedis(false)
}

func newSandboxListSnapshotStoreWithRedis(useRedis bool) *sandboxListSnapshotStore {
	return &sandboxListSnapshotStore{
		entries:  make(map[string]*SandboxListSnapshot),
		lru:      list.New(),
		nowFn:    time.Now,
		useRedis: useRedis,
	}
}

func sandboxListSnapshotTTL() time.Duration {
	cfg := config.GetConfig()
	if cfg != nil && cfg.Common != nil && cfg.Common.SandboxListSnapshotTTL > 0 {
		ttl := cfg.Common.SandboxListSnapshotTTL
		if ttl < minSandboxListSnapshotTTL {
			return minSandboxListSnapshotTTL
		}
		if ttl > maxSandboxListSnapshotTTL {
			return maxSandboxListSnapshotTTL
		}
		return ttl
	}
	return defaultSandboxListSnapshotTTL
}

func sandboxListSnapshotMaxEntries() int {
	cfg := config.GetConfig()
	if cfg != nil && cfg.Common != nil && cfg.Common.SandboxListSnapshotMaxEntries > 0 {
		return cfg.Common.SandboxListSnapshotMaxEntries
	}
	return defaultSandboxListSnapshotMaxEntries
}

func sandboxListSnapshotMaxBytes() int64 {
	cfg := config.GetConfig()
	if cfg != nil && cfg.Common != nil && cfg.Common.SandboxListSnapshotMaxBytes > 0 {
		return cfg.Common.SandboxListSnapshotMaxBytes
	}
	return defaultSandboxListSnapshotMaxBytes
}

func estimateSnapshotBytes(items []*sandboxtypes.SandboxBriefData) int64 {
	size := int64(len(items)) * estimatedBytesPerSandboxBrief
	if size < estimatedBytesPerSandboxBrief {
		size = estimatedBytesPerSandboxBrief
	}
	return size
}

func newSandboxListSnapshotID() string {
	return strings.ReplaceAll(uuid.New().String(), "-", "")
}

func sandboxListSnapshotRedisKey(snapshotID string) string {
	return sandboxListSnapshotRedisPrefix + snapshotID
}

// PutSandboxListSnapshot stores a sorted snapshot of sandbox brief items under
// a freshly generated snapshot ID with bounded memory, entry count, and TTL.
// It returns the snapshot ID, or "" if the snapshot was too large to cache.
func PutSandboxListSnapshot(ctx context.Context, queryKey string, items []*sandboxtypes.SandboxBriefData) string {
	return listSnapshotStore.put(ctx, queryKey, items, sandboxListSnapshotTTL(), sandboxListSnapshotMaxEntries(), sandboxListSnapshotMaxBytes())
}

// GetSandboxListSnapshot retrieves a live snapshot matching both snapshotID and
// queryKey. On local miss it performs a best-effort Redis read-through when
// Redis is configured.
func GetSandboxListSnapshot(ctx context.Context, snapshotID, queryKey string) (*SandboxListSnapshot, bool) {
	return listSnapshotStore.get(ctx, snapshotID, queryKey, sandboxListSnapshotMaxEntries(), sandboxListSnapshotMaxBytes())
}

// DeleteSandboxListSnapshot removes a snapshot from the local cache.
func DeleteSandboxListSnapshot(snapshotID string) {
	listSnapshotStore.delete(snapshotID)
}

// ClearSandboxListSnapshots empties the in-memory pagination snapshot cache.
// Intended for unit tests.
func ClearSandboxListSnapshots() {
	listSnapshotStore.clear()
}

func (s *sandboxListSnapshotStore) put(
	ctx context.Context,
	queryKey string,
	items []*sandboxtypes.SandboxBriefData,
	ttl time.Duration,
	maxEntries int,
	maxBytes int64,
) string {
	if ttl <= 0 || maxEntries <= 0 || maxBytes <= 0 {
		return ""
	}
	sizeBytes := estimateSnapshotBytes(items)
	// Do not allow a single oversized snapshot to wipe out the entire cache.
	if maxBytes > estimatedBytesPerSandboxBrief*2 && sizeBytes > maxBytes/2 {
		return ""
	}
	if sizeBytes > maxBytes {
		return ""
	}

	now := s.nowFn()
	// Copy slice header so caller mutations cannot affect cached snapshot.
	copied := make([]*sandboxtypes.SandboxBriefData, len(items))
	copy(copied, items)

	snap := &SandboxListSnapshot{
		ID:        newSandboxListSnapshotID(),
		QueryKey:  queryKey,
		Items:     copied,
		CreatedAt: now,
		ExpireAt:  now.Add(ttl),
		sizeBytes: sizeBytes,
	}

	s.storeLocal(snap, now, maxEntries, maxBytes)
	if s.useRedis && redisSnapshotEnabled() {
		writeSnapshotToRedis(ctx, snap, ttl)
	}
	return snap.ID
}

func (s *sandboxListSnapshotStore) storeLocal(
	snap *SandboxListSnapshot,
	now time.Time,
	maxEntries int,
	maxBytes int64,
) {
	s.mu.Lock()
	defer s.mu.Unlock()

	s.evictExpiredLocked(now)

	if existing, ok := s.entries[snap.ID]; ok {
		s.removeLocked(existing)
	}

	for len(s.entries) >= maxEntries || (s.totalBytes+snap.sizeBytes > maxBytes && len(s.entries) > 0) {
		oldest := s.lru.Back()
		if oldest == nil {
			break
		}
		if victim, ok := oldest.Value.(*SandboxListSnapshot); ok {
			s.removeLocked(victim)
		} else {
			s.lru.Remove(oldest)
		}
	}

	snap.elem = s.lru.PushFront(snap)
	s.entries[snap.ID] = snap
	s.totalBytes += snap.sizeBytes
}

func (s *sandboxListSnapshotStore) get(
	ctx context.Context,
	snapshotID string,
	queryKey string,
	maxEntries int,
	maxBytes int64,
) (*SandboxListSnapshot, bool) {
	if snapshotID == "" {
		return nil, false
	}
	now := s.nowFn()

	s.mu.Lock()
	snap, ok := s.entries[snapshotID]
	if ok {
		if now.After(snap.ExpireAt) {
			s.removeLocked(snap)
			s.mu.Unlock()
			return nil, false
		}
		if snap.QueryKey != queryKey {
			s.mu.Unlock()
			return nil, false
		}
		s.lru.MoveToFront(snap.elem)
		s.mu.Unlock()
		return snap, true
	}
	s.mu.Unlock()

	// Best-effort Redis read-through for multi-replica CubeMaster deployments.
	if !s.useRedis || !redisSnapshotEnabled() {
		return nil, false
	}
	remote, ok := readSnapshotFromRedis(ctx, snapshotID)
	if !ok || remote == nil {
		return nil, false
	}
	if now.After(remote.ExpireAt) || remote.QueryKey != queryKey {
		return nil, false
	}
	remote.sizeBytes = estimateSnapshotBytes(remote.Items)
	if remote.sizeBytes <= maxBytes {
		s.storeLocal(remote, now, maxEntries, maxBytes)
	}
	return remote, true
}

func (s *sandboxListSnapshotStore) delete(snapshotID string) {
	if snapshotID == "" {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if snap, ok := s.entries[snapshotID]; ok {
		s.removeLocked(snap)
	}
}

func (s *sandboxListSnapshotStore) clear() {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.entries = make(map[string]*SandboxListSnapshot)
	s.lru.Init()
	s.totalBytes = 0
}

func (s *sandboxListSnapshotStore) evictExpiredLocked(now time.Time) {
	for id, snap := range s.entries {
		if now.After(snap.ExpireAt) {
			s.removeLocked(snap)
			delete(s.entries, id)
		}
	}
}

func (s *sandboxListSnapshotStore) removeLocked(snap *SandboxListSnapshot) {
	if snap == nil {
		return
	}
	delete(s.entries, snap.ID)
	if snap.elem != nil {
		s.lru.Remove(snap.elem)
		snap.elem = nil
	}
	s.totalBytes -= snap.sizeBytes
	if s.totalBytes < 0 {
		s.totalBytes = 0
	}
}

func redisSnapshotEnabled() bool {
	cfg := config.GetConfig()
	return cfg != nil && cfg.RedisConf != nil && strings.TrimSpace(cfg.RedisConf.Nodes) != ""
}

func writeSnapshotToRedis(ctx context.Context, snap *SandboxListSnapshot, ttl time.Duration) {
	rc := wrapredis.GetRedis()
	if rc == nil || snap == nil || snap.ID == "" {
		return
	}
	payload, err := json.Marshal(snap)
	if err != nil {
		log.G(ctx).Warnf("marshal sandbox list snapshot %s: %v", snap.ID, err)
		return
	}
	ttlSeconds := int64(ttl / time.Second)
	if ttlSeconds < 1 {
		ttlSeconds = 1
	}
	if _, err := rc.Do("SETEX", sandboxListSnapshotRedisKey(snap.ID), ttlSeconds, payload); err != nil {
		log.G(ctx).Debugf("write sandbox list snapshot %s to redis: %v", snap.ID, err)
	}
}

func readSnapshotFromRedis(ctx context.Context, snapshotID string) (*SandboxListSnapshot, bool) {
	rc := wrapredis.GetRedis()
	if rc == nil || snapshotID == "" {
		return nil, false
	}
	raw, err := redis.Bytes(rc.Do("GET", sandboxListSnapshotRedisKey(snapshotID)))
	if err != nil {
		if !errors.Is(err, redis.ErrNil) {
			log.G(ctx).Debugf("read sandbox list snapshot %s from redis: %v", snapshotID, err)
		}
		return nil, false
	}
	var snap SandboxListSnapshot
	if err := json.Unmarshal(raw, &snap); err != nil {
		log.G(ctx).Warnf("unmarshal sandbox list snapshot %s: %v", snapshotID, err)
		return nil, false
	}
	return &snap, true
}
