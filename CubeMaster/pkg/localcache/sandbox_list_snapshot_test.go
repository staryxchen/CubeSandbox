// Copyright (c) 2026 Tencent Inc.
// SPDX-License-Identifier: Apache-2.0
//

package localcache

import (
	"context"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	sandboxtypes "github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/service/sandbox/types"
)

func TestSandboxListSnapshotStoreHitExpiryAndQueryMismatch(t *testing.T) {
	store := newSandboxListSnapshotStore()
	now := time.Unix(1700000000, 0)
	store.nowFn = func() time.Time { return now }

	items := []*sandboxtypes.SandboxBriefData{
		{SandboxID: "sb-1", Status: 1},
		{SandboxID: "sb-2", Status: 5},
	}

	snapID := store.put(context.Background(), "inst=cubebox|states=paused,running", items, 30*time.Second, 16, 1024*1024)
	require.NotEmpty(t, snapID)

	// Hit with matching query key.
	got, ok := store.get(context.Background(), snapID, "inst=cubebox|states=paused,running", 16, 1024*1024)
	require.True(t, ok)
	require.Len(t, got.Items, 2)
	require.Equal(t, "sb-1", got.Items[0].SandboxID)

	// Miss with mismatched query key.
	_, ok = store.get(context.Background(), snapID, "inst=cubebox|states=paused", 16, 1024*1024)
	require.False(t, ok, "query key mismatch must not return another filter's snapshot")

	// Miss after TTL expires.
	now = now.Add(31 * time.Second)
	_, ok = store.get(context.Background(), snapID, "inst=cubebox|states=paused,running", 16, 1024*1024)
	require.False(t, ok, "expired snapshot must miss and be evicted")
}

func TestSandboxListSnapshotStoreBoundedEviction(t *testing.T) {
	store := newSandboxListSnapshotStore()
	now := time.Unix(1700000000, 0)
	store.nowFn = func() time.Time { return now }

	item := []*sandboxtypes.SandboxBriefData{{SandboxID: "sb-1"}}

	// MaxEntries = 2: inserting 3 entries evicts the least recently used one.
	id1 := store.put(context.Background(), "q", item, 30*time.Second, 2, 1024*1024)
	id2 := store.put(context.Background(), "q", item, 30*time.Second, 2, 1024*1024)
	// Touch id1 so id2 becomes LRU.
	_, ok := store.get(context.Background(), id1, "q", 2, 1024*1024)
	require.True(t, ok)

	id3 := store.put(context.Background(), "q", item, 30*time.Second, 2, 1024*1024)
	require.NotEmpty(t, id3)

	_, ok1 := store.get(context.Background(), id1, "q", 2, 1024*1024)
	_, ok2 := store.get(context.Background(), id2, "q", 2, 1024*1024)
	_, ok3 := store.get(context.Background(), id3, "q", 2, 1024*1024)
	require.True(t, ok1, "recently used snapshot must stay cached")
	require.False(t, ok2, "LRU snapshot must be evicted when maxEntries is reached")
	require.True(t, ok3, "newest snapshot must be cached")

	// Oversized snapshot (> maxBytes/2) must be rejected without crashing.
	bigItems := make([]*sandboxtypes.SandboxBriefData, 10)
	for i := range bigItems {
		bigItems[i] = &sandboxtypes.SandboxBriefData{SandboxID: "sb"}
	}
	oversized := store.put(context.Background(), "q", bigItems, 30*time.Second, 16, 4096)
	require.Empty(t, oversized, "oversized snapshot must not be cached")
}

func TestSandboxListSnapshotRedisReadThrough(t *testing.T) {
	ensureTestMiniredis(t)
	t.Cleanup(ClearSandboxListSnapshots)

	items := []*sandboxtypes.SandboxBriefData{
		{SandboxID: "sb-a", Status: 1},
		{SandboxID: "sb-b", Status: 5},
	}
	snapID := PutSandboxListSnapshot(context.Background(), "q-redis", items)
	require.NotEmpty(t, snapID)

	// Simulate another CubeMaster replica by clearing local memory cache.
	ClearSandboxListSnapshots()

	got, ok := GetSandboxListSnapshot(context.Background(), snapID, "q-redis")
	require.True(t, ok, "replica must read snapshot through Redis")
	require.Len(t, got.Items, 2)
	require.Equal(t, "sb-a", got.Items[0].SandboxID)
	require.Equal(t, "sb-b", got.Items[1].SandboxID)
}
