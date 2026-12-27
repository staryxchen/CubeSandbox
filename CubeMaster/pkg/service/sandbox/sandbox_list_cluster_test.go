// Copyright (c) 2026 Tencent Inc.
// SPDX-License-Identifier: Apache-2.0
//

package sandbox

import (
	"context"
	"fmt"
	"sort"
	"sync/atomic"
	"testing"
	"time"

	"github.com/agiledragon/gomonkey/v2"
	"github.com/stretchr/testify/require"

	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/config"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/constants"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/node"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/utils"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/cubelet"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/errorcode"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/localcache"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/pausesnap"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/sandboxspec"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/service/sandbox/types"
	cubebox "github.com/tencentcloud/CubeSandbox/pkgs/proto/services/cubebox/v1"
)

func disableTestRedis(t *testing.T) {
	t.Helper()
	if l == nil || l.CubeletListLock == nil {
		prevLocal := l
		l = &local{CubeletListLock: utils.NewResourceLocks()}
		t.Cleanup(func() { l = prevLocal })
	}
	cfg := config.GetConfig()
	if cfg == nil {
		return
	}
	prev := cfg.RedisConf
	cfg.RedisConf = nil
	t.Cleanup(func() { cfg.RedisConf = prev })
}

func makeTestClusterNodes(count int, instanceType string) []*node.Node {
	nodes := make([]*node.Node, count)
	for i := 0; i < count; i++ {
		idx := i + 1
		ip := fmt.Sprintf("10.%d.%d.%d", (idx/65536)%256, (idx/256)%256, idx%256)
		nodes[i] = &node.Node{
			Index:        idx,
			InsID:        fmt.Sprintf("node-%04d", idx),
			InstanceType: instanceType,
			IP:           ip,
		}
	}
	return nodes
}

func makeCubeletSandbox(id string, state cubebox.ContainerState, labels map[string]string) *cubebox.CubeSandbox {
	if labels == nil {
		labels = map[string]string{}
	}
	return &cubebox.CubeSandbox{
		Id:        id,
		Namespace: "default",
		CreatedAt: time.Now().UnixNano(),
		Labels:    labels,
		Containers: []*cubebox.Container{
			{
				Id:     id,
				Type:   "sandbox",
				State:  state,
				Labels: labels,
			},
		},
	}
}

func patchClusterRangeDBHost(patches *gomonkey.Patches, nodes []*node.Node) {
	patches.ApplyFunc(localcache.RangeDBHost, func(index, size int, product string) ([]*node.Node, int) {
		if index <= 0 {
			index = 1
		}
		start := -1
		for i, n := range nodes {
			if n.Index >= index {
				start = i
				break
			}
		}
		if start < 0 || size <= 0 {
			return nil, -1
		}
		end := start + size
		if end > len(nodes) {
			end = len(nodes)
		}
		return nodes[start:end], nodes[end-1].Index
	})
	patches.ApplyFunc(localcache.GetHealthyNodesByInstanceType, func(int, string) node.NodeList {
		return node.NodeList(nodes)
	})
}

// TestListSandboxClusterSinglePauseSnapAndMultiPageSnapshotHit verifies:
//  1. A single cluster scan across 5 node windows calls pausesnap.List only ONCE.
//  2. Traversing 10 consecutive pages triggers only 1 underlying cluster node scan
//     (pages 2..10 hit the pagination snapshot cache with 0 Cubelet RPCs).
//  3. Snapshot expiry falls back seamlessly to a fresh scan after `after_id`.
func TestListSandboxClusterSinglePauseSnapAndMultiPageSnapshotHit(t *testing.T) {
	disableTestRedis(t)
	localcache.ClearSandboxListSnapshots()
	t.Cleanup(localcache.ClearSandboxListSnapshots)

	const (
		numNodes     = 250 // 3 windows of 100
		sbPerNode    = 4   // 1,000 sandboxes total
		pageSize     = 100 // 10 pages
		instanceType = "cubebox"
	)

	nodes := makeTestClusterNodes(numNodes, instanceType)
	nodeSandboxes := make(map[string][]*cubebox.CubeSandbox, numNodes)
	for i, n := range nodes {
		ep := cubelet.GetCubeletAddr(n.HostIP())
		items := make([]*cubebox.CubeSandbox, 0, sbPerNode)
		for j := 0; j < sbPerNode; j++ {
			id := fmt.Sprintf("sb-%04d", i*sbPerNode+j)
			items = append(items, makeCubeletSandbox(id, cubebox.ContainerState_CONTAINER_RUNNING, map[string]string{"env": "prod"}))
		}
		nodeSandboxes[ep] = items
	}

	var cubeletCalls atomic.Int64
	var pauseSnapCalls atomic.Int64
	var specCalls atomic.Int64

	patches := gomonkey.NewPatches()
	t.Cleanup(patches.Reset)
	patchClusterRangeDBHost(patches, nodes)

	patches.ApplyFunc(cubelet.List, func(ctx context.Context, calleeEp string, req *cubebox.ListCubeSandboxRequest) (*cubebox.ListCubeSandboxResponse, error) {
		cubeletCalls.Add(1)
		return &cubebox.ListCubeSandboxResponse{Items: nodeSandboxes[calleeEp]}, nil
	})
	patches.ApplyFunc(pausesnap.List, func(ctx context.Context, opts pausesnap.ListOptions) ([]*pausesnap.Record, error) {
		pauseSnapCalls.Add(1)
		return nil, nil
	})
	patches.ApplyFunc(sandboxspec.GetMany, func(ctx context.Context, ids []string) (map[string]*types.CreateCubeSandboxReq, error) {
		specCalls.Add(1)
		return map[string]*types.CreateCubeSandboxReq{}, nil
	})

	// Walk all 10 pages using snapshot pagination.
	var (
		allIDs     []string
		snapshotID string
		afterID    string
		pages      int
	)
	for {
		rsp := ListSandbox(context.Background(), &types.ListCubeSandboxReq{
			InstanceType: instanceType,
			Size:         100,
			ClusterScan:  true,
			MaxNodes:     10000,
			StateFilter:  []string{"running", "paused", "pausing"},
			SnapshotID:   snapshotID,
			AfterID:      afterID,
			PageLimit:    pageSize,
		})
		require.Equal(t, int(errorcode.ErrorCode_Success), rsp.Ret.RetCode)
		require.True(t, rsp.ScanComplete)
		require.NotNil(t, rsp.HasMore)
		pages++
		if pages == 1 {
			require.False(t, rsp.SnapshotHit, "page 1 must perform initial scan")
			require.NotEmpty(t, rsp.SnapshotID)
		} else {
			require.True(t, rsp.SnapshotHit, "page %d must hit pagination snapshot cache", pages)
		}
		for _, item := range rsp.Data {
			allIDs = append(allIDs, item.SandboxID)
		}
		if !*rsp.HasMore {
			require.Empty(t, rsp.SnapshotID, "last page must omit snapshot_id")
			break
		}
		snapshotID = rsp.SnapshotID
		afterID = rsp.Data[len(rsp.Data)-1].SandboxID
	}

	require.Equal(t, 10, pages)
	require.Len(t, allIDs, numNodes*sbPerNode)
	require.True(t, sort.StringsAreSorted(allIDs), "paginated results must be sorted by sandbox_id")
	require.Equal(t, int64(1), pauseSnapCalls.Load(), "pausesnap.List must be called exactly once across all 10 pages")
	require.Equal(t, int64(numNodes), cubeletCalls.Load(), "underlying cluster node scan must run only once for 10 pages")
	require.Equal(t, int64(1), specCalls.Load(), "sandboxspec.GetMany must run once in batch")

	// Simulate snapshot expiry and verify seamless fallback using after_id.
	localcache.ClearSandboxListSnapshots()
	fallbackRsp := ListSandbox(context.Background(), &types.ListCubeSandboxReq{
		InstanceType: instanceType,
		Size:         100,
		ClusterScan:  true,
		MaxNodes:     10000,
		StateFilter:  []string{"running", "paused", "pausing"},
		SnapshotID:   "expiredsnapshotid",
		AfterID:      allIDs[99],
		PageLimit:    pageSize,
	})
	require.Equal(t, int(errorcode.ErrorCode_Success), fallbackRsp.Ret.RetCode)
	require.False(t, fallbackRsp.SnapshotHit, "expired snapshot must fall back to fresh scan")
	require.Len(t, fallbackRsp.Data, pageSize)
	require.Equal(t, allIDs[100], fallbackRsp.Data[0].SandboxID, "fallback must resume strictly after after_id")
	require.Equal(t, int64(2), pauseSnapCalls.Load())
}

// TestListSandboxClusterPausedOnlyFastPath verifies Requirement 3:
// When only state=paused (or paused+pausing) is requested, CubeMaster builds
// paused views from t_cube_pause_snapshot + sandboxspec.GetMany and only probes
// nodes with active routes or in-flight CREATING bindings, avoiding full fan-out.
func TestListSandboxClusterPausedOnlyFastPath(t *testing.T) {
	disableTestRedis(t)
	localcache.ClearSandboxListSnapshots()
	t.Cleanup(localcache.ClearSandboxListSnapshots)

	const instanceType = "cubebox"
	nodes := makeTestClusterNodes(50, instanceType)

	// sb-paused-clean: READY in pausesnap, no active route -> 0 Cubelet RPC needed.
	// sb-stale-ready: READY in pausesnap, BUT has a fresh route on node-0005 where it's RUNNING -> must probe node-0005 and exclude it!
	// sb-pausing-live: CREATING in pausesnap on node-0010 where it's RUNNING -> must probe node-0010 and report PAUSING!
	localcache.DeleteSandboxCache("sb-paused-clean")
	localcache.SetSandboxCache("sb-stale-ready", &localcache.SandboxCache{
		SandboxID: "sb-stale-ready",
		HostID:    nodes[4].InsID,
		HostIP:    nodes[4].HostIP(),
	})
	t.Cleanup(func() {
		localcache.DeleteSandboxCache("sb-stale-ready")
		localcache.DeleteSandboxCache("sb-pausing-live")
	})

	var probedEndpoints []string
	var probeMu atomic.Int64
	patches := gomonkey.NewPatches()
	t.Cleanup(patches.Reset)
	patchClusterRangeDBHost(patches, nodes)

	patches.ApplyFunc(pausesnap.List, func(ctx context.Context, opts pausesnap.ListOptions) ([]*pausesnap.Record, error) {
		return []*pausesnap.Record{
			{
				SandboxID:    "sb-paused-clean",
				SnapshotID:   "snap-clean",
				NodeID:       nodes[0].InsID,
				NodeIP:       nodes[0].HostIP(),
				Status:       pausesnap.StatusReady,
				Backend:      constants.SnapshotBackendJFS,
				RemoteStatus: constants.RemoteStatusReady,
				UpdatedAt:    time.Now(),
			},
			{
				SandboxID:    "sb-stale-ready",
				SnapshotID:   "snap-stale",
				NodeID:       nodes[4].InsID,
				NodeIP:       nodes[4].HostIP(),
				Status:       pausesnap.StatusReady,
				Backend:      constants.SnapshotBackendJFS,
				RemoteStatus: constants.RemoteStatusReady,
				UpdatedAt:    time.Now(),
			},
			{
				SandboxID:  "sb-pausing-live",
				SnapshotID: "snap-pausing",
				NodeID:     nodes[9].InsID,
				NodeIP:     nodes[9].HostIP(),
				Status:     pausesnap.StatusCreating,
				Backend:    constants.SnapshotBackendJFS,
				UpdatedAt:  time.Now(),
			},
		}, nil
	})
	patches.ApplyFunc(sandboxspec.GetMany, func(ctx context.Context, ids []string) (map[string]*types.CreateCubeSandboxReq, error) {
		return map[string]*types.CreateCubeSandboxReq{
			"sb-paused-clean": {Labels: map[string]string{"team": "alpha"}},
		}, nil
	})
	patches.ApplyFunc(sandboxspec.GetCreatedAtMany, func(ctx context.Context, ids []string) (map[string]time.Time, error) {
		return map[string]time.Time{
			"sb-paused-clean": time.Now().Add(-time.Hour),
		}, nil
	})
	patches.ApplyFunc(cubelet.List, func(ctx context.Context, calleeEp string, req *cubebox.ListCubeSandboxRequest) (*cubebox.ListCubeSandboxResponse, error) {
		probeMu.Add(1)
		switch calleeEp {
		case cubelet.GetCubeletAddr(nodes[4].HostIP()):
			probedEndpoints = append(probedEndpoints, nodes[4].InsID)
			return &cubebox.ListCubeSandboxResponse{
				Items: []*cubebox.CubeSandbox{
					makeCubeletSandbox("sb-stale-ready", cubebox.ContainerState_CONTAINER_RUNNING, map[string]string{"team": "alpha"}),
				},
			}, nil
		case cubelet.GetCubeletAddr(nodes[9].HostIP()):
			probedEndpoints = append(probedEndpoints, nodes[9].InsID)
			return &cubebox.ListCubeSandboxResponse{
				Items: []*cubebox.CubeSandbox{
					makeCubeletSandbox("sb-pausing-live", cubebox.ContainerState_CONTAINER_RUNNING, map[string]string{"team": "alpha"}),
				},
			}, nil
		default:
			t.Errorf("unexpected Cubelet List fan-out to unrelated node %s", calleeEp)
			return &cubebox.ListCubeSandboxResponse{}, nil
		}
	})

	rsp := ListSandbox(context.Background(), &types.ListCubeSandboxReq{
		InstanceType: instanceType,
		ClusterScan:  true,
		StateFilter:  []string{"paused", "pausing"},
		PageLimit:    100,
	})
	require.Equal(t, int(errorcode.ErrorCode_Success), rsp.Ret.RetCode)
	require.True(t, rsp.ScanComplete)
	// Only 2 of 50 nodes should have been probed (node-0005 and node-0010)!
	require.Equal(t, int64(2), probeMu.Load(), "paused-only query must not fan out to all 50 nodes")

	gotStates := make(map[string]int32, len(rsp.Data))
	for _, item := range rsp.Data {
		gotStates[item.SandboxID] = item.Status
	}
	require.Equal(t, map[string]int32{
		"sb-paused-clean": int32(cubebox.ContainerState_CONTAINER_PAUSED),
		"sb-pausing-live": int32(cubebox.ContainerState_CONTAINER_PAUSING),
	}, gotStates, "stale READY binding running on node must be excluded; clean paused and live pausing must be included")
}

// TestListSandboxClusterBoundedConcurrency verifies active concurrent Cubelet
// List RPCs never exceed the configured SandboxListNodeConcurrency cap.
func TestListSandboxClusterBoundedConcurrency(t *testing.T) {
	disableTestRedis(t)
	localcache.ClearSandboxListSnapshots()
	t.Cleanup(localcache.ClearSandboxListSnapshots)

	cfg := config.GetConfig()
	origNodeConc := 0
	origWinConc := 0
	if cfg != nil && cfg.Common != nil {
		origNodeConc = cfg.Common.SandboxListNodeConcurrency
		origWinConc = cfg.Common.SandboxListWindowConcurrency
		cfg.Common.SandboxListNodeConcurrency = 4
		cfg.Common.SandboxListWindowConcurrency = 2
		t.Cleanup(func() {
			cfg.Common.SandboxListNodeConcurrency = origNodeConc
			cfg.Common.SandboxListWindowConcurrency = origWinConc
		})
	}

	nodes := makeTestClusterNodes(24, "cubebox")
	var current atomic.Int64
	var peak atomic.Int64

	patches := gomonkey.NewPatches()
	t.Cleanup(patches.Reset)
	patchClusterRangeDBHost(patches, nodes)

	patches.ApplyFunc(cubelet.List, func(ctx context.Context, calleeEp string, req *cubebox.ListCubeSandboxRequest) (*cubebox.ListCubeSandboxResponse, error) {
		c := current.Add(1)
		for {
			p := peak.Load()
			if c <= p || peak.CompareAndSwap(p, c) {
				break
			}
		}
		time.Sleep(5 * time.Millisecond)
		current.Add(-1)
		return &cubebox.ListCubeSandboxResponse{}, nil
	})
	patches.ApplyFunc(pausesnap.List, func(ctx context.Context, opts pausesnap.ListOptions) ([]*pausesnap.Record, error) {
		return nil, nil
	})

	rsp := ListSandbox(context.Background(), &types.ListCubeSandboxReq{
		InstanceType: "cubebox",
		Size:         8,
		ClusterScan:  true,
		PageLimit:    100,
	})
	require.Equal(t, int(errorcode.ErrorCode_Success), rsp.Ret.RetCode)
	require.LessOrEqual(t, peak.Load(), int64(4), "concurrent Cubelet List RPCs must respect SandboxListNodeConcurrency")
}

// TestListSandboxClusterBenchmark500Nodes1000Sandboxes simulates 500 nodes,
// 1,000 sandboxes, 20ms per-node latency, and 10 pages (limit=100), comparing
// baseline serial window traversal against optimized concurrent cluster scan +
// snapshot pagination, verifying >= 80% reduction in CubeMaster round-trips,
// Cubelet RPCs, and total elapsed time, plus 100% result parity.
func TestListSandboxClusterBenchmark500Nodes1000Sandboxes(t *testing.T) {
	disableTestRedis(t)
	localcache.ClearSandboxListSnapshots()
	t.Cleanup(localcache.ClearSandboxListSnapshots)

	const (
		numNodes     = 500
		sbPerNode    = 2
		totalSB      = numNodes * sbPerNode // 1,000
		windowSize   = 100
		pageSize     = 100 // 10 pages
		nodeLatency  = 20 * time.Millisecond
		instanceType = "cubebox"
	)

	nodes := makeTestClusterNodes(numNodes, instanceType)
	nodeSandboxes := make(map[string][]*cubebox.CubeSandbox, numNodes)
	for i, n := range nodes {
		ep := cubelet.GetCubeletAddr(n.HostIP())
		items := make([]*cubebox.CubeSandbox, 0, sbPerNode)
		for j := 0; j < sbPerNode; j++ {
			idx := i*sbPerNode + j
			id := fmt.Sprintf("sb-%04d", idx)
			items = append(items, makeCubeletSandbox(id, cubebox.ContainerState_CONTAINER_RUNNING, map[string]string{"tier": "bench"}))
		}
		nodeSandboxes[ep] = items
	}

	var cubeletCalls atomic.Int64
	var pauseSnapCalls atomic.Int64

	patches := gomonkey.NewPatches()
	t.Cleanup(patches.Reset)
	patchClusterRangeDBHost(patches, nodes)

	patches.ApplyFunc(cubelet.List, func(ctx context.Context, calleeEp string, req *cubebox.ListCubeSandboxRequest) (*cubebox.ListCubeSandboxResponse, error) {
		cubeletCalls.Add(1)
		time.Sleep(nodeLatency)
		return &cubebox.ListCubeSandboxResponse{Items: nodeSandboxes[calleeEp]}, nil
	})
	patches.ApplyFunc(pausesnap.List, func(ctx context.Context, opts pausesnap.ListOptions) ([]*pausesnap.Record, error) {
		pauseSnapCalls.Add(1)
		return nil, nil
	})
	patches.ApplyFunc(sandboxspec.GetMany, func(ctx context.Context, ids []string) (map[string]*types.CreateCubeSandboxReq, error) {
		return map[string]*types.CreateCubeSandboxReq{}, nil
	})

	// ─── Baseline: serial 100-node windows per page, 10 pages ───
	baseStart := time.Now()
	baseHTTPRoundTrips := 0
	var baseAll []*types.SandboxBriefData
	baseAfterID := ""
	for pageIdx := 0; pageIdx < 10; pageIdx++ {
		var collected []*types.SandboxBriefData
		startIdx := 1
		for {
			baseHTTPRoundTrips++
			rsp := ListSandbox(context.Background(), &types.ListCubeSandboxReq{
				InstanceType: instanceType,
				StartIdx:     startIdx,
				Size:         windowSize,
			})
			require.Equal(t, int(errorcode.ErrorCode_Success), rsp.Ret.RetCode)
			collected = append(collected, rsp.Data...)
			if rsp.Size < windowSize || rsp.EndIdx <= 0 {
				break
			}
			startIdx = rsp.EndIdx + 1
		}
		sort.Slice(collected, func(i, j int) bool { return collected[i].SandboxID < collected[j].SandboxID })
		page, _ := sliceSandboxesAfter(collected, baseAfterID, pageSize)
		baseAll = append(baseAll, page...)
		if len(page) > 0 {
			baseAfterID = page[len(page)-1].SandboxID
		}
	}
	baseElapsed := time.Since(baseStart)
	baseCubeletRPCs := cubeletCalls.Load()
	basePauseSnapCalls := pauseSnapCalls.Load()

	// ─── Optimized: cluster_scan + bounded concurrency + snapshot pagination ───
	cubeletCalls.Store(0)
	pauseSnapCalls.Store(0)
	localcache.ClearSandboxListSnapshots()

	optStart := time.Now()
	optHTTPRoundTrips := 0
	var optAll []*types.SandboxBriefData
	optSnapID := ""
	optAfterID := ""
	for {
		optHTTPRoundTrips++
		rsp := ListSandbox(context.Background(), &types.ListCubeSandboxReq{
			InstanceType: instanceType,
			Size:         windowSize,
			ClusterScan:  true,
			MaxNodes:     10000,
			StateFilter:  []string{"running", "paused", "pausing"},
			SnapshotID:   optSnapID,
			AfterID:      optAfterID,
			PageLimit:    pageSize,
		})
		require.Equal(t, int(errorcode.ErrorCode_Success), rsp.Ret.RetCode)
		require.True(t, rsp.ScanComplete)
		require.NotNil(t, rsp.HasMore)
		optAll = append(optAll, rsp.Data...)
		if !*rsp.HasMore {
			break
		}
		optSnapID = rsp.SnapshotID
		optAfterID = rsp.Data[len(rsp.Data)-1].SandboxID
	}
	optElapsed := time.Since(optStart)
	optCubeletRPCs := cubeletCalls.Load()
	optPauseSnapCalls := pauseSnapCalls.Load()

	httpReduction := 100.0 * float64(baseHTTPRoundTrips-optHTTPRoundTrips) / float64(baseHTTPRoundTrips)
	rpcReduction := 100.0 * float64(baseCubeletRPCs-optCubeletRPCs) / float64(baseCubeletRPCs)
	timeReduction := 100.0 * float64(baseElapsed-optElapsed) / float64(baseElapsed)

	t.Logf("500-node / 1,000-sandbox / 20ms benchmark (10 pages, limit=100):")
	t.Logf("  CubeMaster round-trips : baseline=%d -> optimized=%d (%.1f%% reduction)", baseHTTPRoundTrips, optHTTPRoundTrips, httpReduction)
	t.Logf("  Cubelet List RPCs      : baseline=%d -> optimized=%d (%.1f%% reduction)", baseCubeletRPCs, optCubeletRPCs, rpcReduction)
	t.Logf("  pausesnap.List calls   : baseline=%d -> optimized=%d", basePauseSnapCalls, optPauseSnapCalls)
	t.Logf("  Total elapsed time     : baseline=%v -> optimized=%v (%.1f%% reduction)", baseElapsed, optElapsed, timeReduction)

	// Acceptance criteria: >= 80% reduction across round-trips, RPCs, and elapsed time.
	require.GreaterOrEqual(t, httpReduction, 80.0)
	require.GreaterOrEqual(t, rpcReduction, 80.0)
	require.GreaterOrEqual(t, timeReduction, 80.0)
	require.Equal(t, int64(1), optPauseSnapCalls)
	require.Equal(t, int64(numNodes), optCubeletRPCs)

	// Exact item-by-item parity between baseline and optimized.
	require.Len(t, baseAll, totalSB)
	require.Len(t, optAll, totalSB)
	for i := 0; i < totalSB; i++ {
		require.Equal(t, baseAll[i].SandboxID, optAll[i].SandboxID, "mismatch at index %d", i)
		require.Equal(t, baseAll[i].Status, optAll[i].Status, "status mismatch at index %d", i)
		require.Equal(t, baseAll[i].HostID, optAll[i].HostID, "host_id mismatch at index %d", i)
	}
}
