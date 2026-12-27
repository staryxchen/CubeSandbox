// Copyright (c) 2026 Tencent Inc.
// SPDX-License-Identifier: Apache-2.0
//

package sandbox

import (
	"context"
	"errors"
	"runtime/debug"
	"sort"
	"strings"
	"sync"
	"sync/atomic"

	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/config"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/constants"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/log"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/node"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/base/recov"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/errorcode"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/localcache"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/pausesnap"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/sandboxspec"
	"github.com/tencentcloud/CubeSandbox/CubeMaster/pkg/service/sandbox/types"
	"github.com/tencentcloud/CubeSandbox/pkgs/proto/services/cubebox/v1"
)

const (
	defaultClusterListWindowSize        = 100
	defaultSandboxListWindowConcurrency = 6
	maxSandboxListWindowConcurrency     = 16
	defaultSandboxListNodeConcurrency   = 128
	maxSandboxListNodeConcurrency       = 512
)

func sandboxListWindowConcurrency() int {
	cfg := config.GetConfig()
	if cfg != nil && cfg.Common != nil && cfg.Common.SandboxListWindowConcurrency > 0 {
		v := cfg.Common.SandboxListWindowConcurrency
		if v > maxSandboxListWindowConcurrency {
			return maxSandboxListWindowConcurrency
		}
		return v
	}
	return defaultSandboxListWindowConcurrency
}

func sandboxListNodeConcurrency() int {
	cfg := config.GetConfig()
	if cfg != nil && cfg.Common != nil && cfg.Common.SandboxListNodeConcurrency > 0 {
		v := cfg.Common.SandboxListNodeConcurrency
		if v > maxSandboxListNodeConcurrency {
			return maxSandboxListNodeConcurrency
		}
		return v
	}
	return defaultSandboxListNodeConcurrency
}

func listSandboxCluster(ctx context.Context, req *types.ListCubeSandboxReq, rsp *types.ListCubeSandboxRes, failOnCubeletError bool) {
	queryKey := buildListSnapshotQueryKey(req)

	// Fast path 1: serve directly from short-TTL pagination snapshot cache.
	if req.SnapshotID != "" && req.PageLimit > 0 {
		if snap, ok := localcache.GetSandboxListSnapshot(ctx, req.SnapshotID, queryKey); ok {
			page, hasMore := sliceSandboxesAfter(snap.Items, req.AfterID, req.PageLimit)
			rsp.Data = page
			rsp.HasMore = &hasMore
			rsp.ScanComplete = true
			rsp.SnapshotHit = true
			if hasMore {
				rsp.SnapshotID = snap.ID
			}
			return
		}
	}

	// Collect node windows up front via in-memory localcache.RangeDBHost.
	windows, totalNodes, lastEndIdx, notFound, exceeded := collectClusterNodeWindows(req)
	if notFound {
		rsp.Ret.RetCode = int(errorcode.ErrorCode_NotFound)
		rsp.Ret.RetMsg = errorcode.ErrorCode_NotFound.String()
		return
	}
	rsp.Size = totalNodes
	rsp.EndIdx = lastEndIdx
	if exceeded {
		rsp.NodesExceeded = true
		rsp.ScanComplete = true
		return
	}

	stateSet := normalizeStateFilter(req.StateFilter)
	pausedOnly := isPausedOnlyStateSet(stateSet)

	var (
		pauseRecords       []*pausesnap.Record
		pauseRecordsLoaded bool
	)

	// Fast path 2: paused/pausing-only queries read t_cube_pause_snapshot first
	// and probe only nodes with active routes or in-flight CREATING bindings.
	if pausedOnly && !req.SkipPauseBindings {
		records, err := pausesnap.List(ctx, pausesnap.ListOptions{
			HostID:       req.HostID,
			InstanceType: req.InstanceType,
		})
		if err == nil {
			pauseRecords = records
			pauseRecordsLoaded = true
			targetNodes := selectPausedVerificationNodes(req, records, stateSet, windows)
			if len(targetNodes) > 0 {
				scanNodeWindowsConcurrent(ctx, req, [][]*node.Node{targetNodes}, rsp, failOnCubeletError)
			}
		} else if !errors.Is(err, pausesnap.ErrNotReady) {
			log.G(ctx).Warnf("ListSandbox(cluster paused fast-path): read pause bindings: %v", err)
		}
	}

	// Full cluster bounded-concurrency window scan when not satisfied by paused fast path.
	if !pauseRecordsLoaded && len(windows) > 0 {
		scanNodeWindowsConcurrent(ctx, req, windows, rsp, failOnCubeletError)
	}

	// Deduplicate across windows in case a sandbox migrated mid-scan.
	rsp.Data = dedupBriefsByID(rsp.Data)

	// Populate annotation-derived Backend before pause binding overlay (zero DB cost).
	for _, item := range rsp.Data {
		if item != nil && item.Annotations != nil && strings.TrimSpace(item.Backend) == "" {
			if b := strings.TrimSpace(item.Annotations[constants.CubeAnnotationStorageBackend]); b != "" {
				item.Backend = b
			}
		}
	}

	// Single pausesnap.List + pause binding merge for the entire cluster scan.
	if !req.SkipPauseBindings {
		if !pauseRecordsLoaded {
			records, err := pausesnap.List(ctx, pausesnap.ListOptions{
				HostID:       req.HostID,
				InstanceType: req.InstanceType,
			})
			if err != nil {
				if !errors.Is(err, pausesnap.ErrNotReady) {
					log.G(ctx).Warnf("ListSandbox(cluster): read pause bindings: %v", err)
				}
			} else {
				pauseRecords = records
				pauseRecordsLoaded = true
			}
		}
		if pauseRecordsLoaded {
			mergePauseBindingsWithRecords(ctx, req, rsp, pauseRecords, true)
		}
	}

	// Apply label selector and state filter BEFORE batch DB enrichment.
	var labelSelector map[string]string
	if req.Filter != nil && len(req.Filter.LabelSelector) > 0 {
		labelSelector = req.Filter.LabelSelector
	}
	if len(labelSelector) > 0 || len(stateSet) > 0 {
		rsp.Data = filterBriefs(rsp.Data, labelSelector, stateSet)
	}

	// Single batch enrichment over the filtered result set.
	enrichSandboxListMissingSpecs(ctx, rsp.Data)
	enrichSandboxListEndAts(ctx, rsp.Data)
	enrichSandboxListRestart(ctx, rsp.Data)

	if req.PageLimit > 0 {
		sort.Slice(rsp.Data, func(i, j int) bool {
			return rsp.Data[i].SandboxID < rsp.Data[j].SandboxID
		})
		snapshotID := localcache.PutSandboxListSnapshot(ctx, queryKey, rsp.Data)
		page, hasMore := sliceSandboxesAfter(rsp.Data, req.AfterID, req.PageLimit)
		rsp.Data = page
		rsp.HasMore = &hasMore
		rsp.ScanComplete = true
		if hasMore && snapshotID != "" {
			rsp.SnapshotID = snapshotID
		}
		return
	}

	types.SortSandboxList(rsp.Data)
	rsp.ScanComplete = true
}

func collectClusterNodeWindows(req *types.ListCubeSandboxReq) (windows [][]*node.Node, totalNodes int, lastEndIdx int, notFound bool, exceeded bool) {
	if req.HostID != "" {
		tmpNode, ok := localcache.GetNode(req.HostID)
		if !ok {
			return nil, 0, 0, true, false
		}
		return [][]*node.Node{{tmpNode}}, 1, 0, false, false
	}

	windowSize := req.Size
	if windowSize <= 0 {
		windowSize = defaultClusterListWindowSize
	}

	startIdx := 1
	for {
		nodes, endIdx := localcache.RangeDBHost(startIdx, windowSize, req.InstanceType)
		if len(nodes) == 0 {
			break
		}
		windows = append(windows, nodes)
		totalNodes += len(nodes)
		lastEndIdx = endIdx
		if req.MaxNodes > 0 && totalNodes > req.MaxNodes {
			return windows, totalNodes, lastEndIdx, false, true
		}
		if len(nodes) < windowSize || endIdx <= 0 {
			break
		}
		startIdx = endIdx + 1
	}
	return windows, totalNodes, lastEndIdx, false, false
}

func scanNodeWindowsConcurrent(
	ctx context.Context,
	req *types.ListCubeSandboxReq,
	windows [][]*node.Node,
	rsp *types.ListCubeSandboxRes,
	failOnCubeletError bool,
) {
	totalNodes := 0
	for _, w := range windows {
		totalNodes += len(w)
	}
	if totalNodes == 0 {
		return
	}

	chanBuf := 1000 * totalNodes
	if chanBuf > 100000 {
		chanBuf = 100000
	}
	resChan := make(chan *types.SandboxBriefData, chanBuf)
	done := make(chan struct{})
	var listFailed atomic.Bool

	// Preserve existing dealRspData route cache write rules.
	dealRspData(ctx, done, resChan, rsp)

	windowSem := make(chan struct{}, sandboxListWindowConcurrency())
	nodeSem := make(chan struct{}, sandboxListNodeConcurrency())

	var windowWG sync.WaitGroup
	for _, window := range windows {
		window := window
		if len(window) == 0 {
			continue
		}
		select {
		case <-ctx.Done():
			break
		case windowSem <- struct{}{}:
		}
		if ctx.Err() != nil {
			break
		}
		recov.GoWithWaitGroup(&windowWG, func() {
			defer func() { <-windowSem }()
			var nodeWG sync.WaitGroup
			for _, tmpNode := range window {
				tmpNode := tmpNode
				select {
				case <-ctx.Done():
					break
				case nodeSem <- struct{}{}:
				}
				if ctx.Err() != nil {
					break
				}
				recov.GoWithWaitGroup(&nodeWG, func() {
					defer func() { <-nodeSem }()
					doOneList(ctx, req, tmpNode, resChan, &listFailed)
				}, func(panicError interface{}) {
					log.G(ctx).Fatalf("panic:%v", string(debug.Stack()))
				})
			}
			nodeWG.Wait()
		}, func(panicError interface{}) {
			log.G(ctx).Fatalf("panic:%v", string(debug.Stack()))
		})
	}
	windowWG.Wait()
	close(resChan)
	<-done

	if failOnCubeletError && listFailed.Load() {
		rsp.Ret.RetCode = int(errorcode.ErrorCode_ReqCubeAPIFailed)
		rsp.Ret.RetMsg = "list sandbox failed: cubelet unreachable"
	}
}

func selectPausedVerificationNodes(
	req *types.ListCubeSandboxReq,
	records []*pausesnap.Record,
	stateSet map[string]bool,
	windows [][]*node.Node,
) []*node.Node {
	if len(records) == 0 || len(windows) == 0 {
		return nil
	}

	nodesByID := make(map[string]*node.Node)
	for _, w := range windows {
		for _, n := range w {
			if n != nil && n.InsID != "" {
				nodesByID[n.InsID] = n
			}
		}
	}

	seenNodeIDs := make(map[string]struct{})
	var targets []*node.Node
	addNode := func(hostID string) {
		if hostID == "" {
			return
		}
		if req.HostID != "" && hostID != req.HostID {
			return
		}
		if _, exists := seenNodeIDs[hostID]; exists {
			return
		}
		if n, ok := nodesByID[hostID]; ok {
			seenNodeIDs[hostID] = struct{}{}
			targets = append(targets, n)
		}
	}

	for _, rec := range records {
		if rec == nil || rec.SandboxID == "" {
			continue
		}
		status := strings.ToUpper(strings.TrimSpace(rec.Status))
		switch status {
		case pausesnap.StatusCreating:
			if !stateSet["pausing"] || creatingBindingAbandoned(rec) {
				continue
			}
			if cached := localcache.GetFreshSandboxCache(rec.SandboxID); cached != nil && !localcache.IsTombstone(cached) && cached.HostID != "" {
				addNode(cached.HostID)
			} else if rec.NodeID != "" {
				addNode(rec.NodeID)
			}
		case pausesnap.StatusReady, pausesnap.StatusDeleteFailed:
			if !stateSet["paused"] {
				continue
			}
			// Only verify against a node if an active route exists in localcache,
			// which catches a stale READY binding for a resumed/running sandbox
			// without fanning out to unrelated nodes.
			if cached := localcache.GetFreshSandboxCache(rec.SandboxID); cached != nil && !localcache.IsTombstone(cached) && cached.HostID != "" {
				addNode(cached.HostID)
			}
		}
	}
	return targets
}

func mergePauseBindingsWithRecords(
	ctx context.Context,
	req *types.ListCubeSandboxReq,
	rsp *types.ListCubeSandboxRes,
	records []*pausesnap.Record,
	appendMissing bool,
) {
	opts := pauseBindingMerge{appendMissing: appendMissing}
	if req != nil && req.Filter != nil {
		opts.labelSelector = req.Filter.LabelSelector
	}
	if opts.appendMissing {
		if ids := missingShimlessBindingIDs(rsp.Data, records); len(ids) > 0 {
			specs, specErr := sandboxspec.GetMany(ctx, ids)
			if specErr != nil && !errors.Is(specErr, sandboxspec.ErrSandboxSpecStoreNotReady) {
				log.G(ctx).Warnf("ListSandbox: read sandbox specs: %v", specErr)
			}
			opts.specs = specs
			createdAts, createdAtErr := sandboxspec.GetCreatedAtMany(ctx, ids)
			if createdAtErr != nil && !errors.Is(createdAtErr, sandboxspec.ErrSandboxSpecStoreNotReady) {
				log.G(ctx).Warnf("ListSandbox: read sandbox creation times: %v", createdAtErr)
			}
			opts.createdAts = createdAts
		}
	}
	rsp.Data = applyPauseBindings(ctx, rsp.Data, records, opts)
}

// enrichSandboxListMissingSpecs enriches items that do not yet have persisted
// create-request spec fields populated (shimless rows synthesized by
// applyPauseBindings already echo their spec).
func enrichSandboxListMissingSpecs(ctx context.Context, items []*types.SandboxBriefData) {
	need := make([]*types.SandboxBriefData, 0, len(items))
	for _, item := range items {
		if item == nil || item.SandboxID == "" {
			continue
		}
		if item.AutoPause != nil && item.AutoResume != nil {
			continue
		}
		need = append(need, item)
	}
	if len(need) == 0 {
		return
	}
	enrichSandboxList(ctx, need)
}

func dedupBriefsByID(items []*types.SandboxBriefData) []*types.SandboxBriefData {
	if len(items) <= 1 {
		return items
	}
	seen := make(map[string]struct{}, len(items))
	out := make([]*types.SandboxBriefData, 0, len(items))
	for _, item := range items {
		if item == nil || item.SandboxID == "" {
			continue
		}
		if _, dup := seen[item.SandboxID]; dup {
			continue
		}
		seen[item.SandboxID] = struct{}{}
		out = append(out, item)
	}
	return out
}

func normalizeStateFilter(states []string) map[string]bool {
	if len(states) == 0 {
		return nil
	}
	set := make(map[string]bool, len(states))
	for _, raw := range states {
		s := strings.ToLower(strings.TrimSpace(raw))
		if s == "" {
			continue
		}
		switch s {
		case "running", "paused", "pausing", "unknown":
			set[s] = true
		case "stopped", "error":
			set["unknown"] = true
		}
	}
	if len(set) == 0 {
		return nil
	}
	return set
}

func isPausedOnlyStateSet(stateSet map[string]bool) bool {
	if len(stateSet) == 0 {
		return false
	}
	for state := range stateSet {
		if state != "paused" && state != "pausing" {
			return false
		}
	}
	return true
}

func canonicalStateForStatus(status int32) string {
	switch status {
	case int32(cubebox.ContainerState_CONTAINER_RUNNING):
		return "running"
	case int32(cubebox.ContainerState_CONTAINER_PAUSED):
		return "paused"
	case int32(cubebox.ContainerState_CONTAINER_PAUSING):
		return "pausing"
	default:
		return "unknown"
	}
}

func filterBriefs(items []*types.SandboxBriefData, labelSelector map[string]string, stateSet map[string]bool) []*types.SandboxBriefData {
	out := make([]*types.SandboxBriefData, 0, len(items))
	for _, item := range items {
		if item == nil {
			continue
		}
		if len(labelSelector) > 0 && !labelsMatchSelector(item.Labels, labelSelector) {
			continue
		}
		if len(stateSet) > 0 && !stateSet[canonicalStateForStatus(item.Status)] {
			continue
		}
		out = append(out, item)
	}
	return out
}

func sliceSandboxesAfter(sorted []*types.SandboxBriefData, afterID string, limit int) ([]*types.SandboxBriefData, bool) {
	if limit <= 0 {
		limit = 1
	}
	start := 0
	if afterID != "" {
		start = sort.Search(len(sorted), func(i int) bool {
			return sorted[i].SandboxID > afterID
		})
	}
	if start >= len(sorted) {
		return []*types.SandboxBriefData{}, false
	}
	end := start + limit
	if end > len(sorted) {
		end = len(sorted)
	}
	page := make([]*types.SandboxBriefData, end-start)
	copy(page, sorted[start:end])
	return page, end < len(sorted)
}

func buildListSnapshotQueryKey(req *types.ListCubeSandboxReq) string {
	if req == nil {
		return ""
	}
	var b strings.Builder
	b.WriteString("inst=")
	b.WriteString(req.InstanceType)
	b.WriteString("|host=")
	b.WriteString(req.HostID)
	b.WriteString("|skip_pause=")
	if req.SkipPauseBindings {
		b.WriteByte('1')
	} else {
		b.WriteByte('0')
	}

	if req.Filter != nil && len(req.Filter.LabelSelector) > 0 {
		keys := make([]string, 0, len(req.Filter.LabelSelector))
		for k, v := range req.Filter.LabelSelector {
			if k != "" && v != "" {
				keys = append(keys, k)
			}
		}
		sort.Strings(keys)
		b.WriteString("|labels=")
		for i, k := range keys {
			if i > 0 {
				b.WriteByte(',')
			}
			b.WriteString(k)
			b.WriteByte('=')
			b.WriteString(req.Filter.LabelSelector[k])
		}
	}

	stateSet := normalizeStateFilter(req.StateFilter)
	if len(stateSet) > 0 {
		states := make([]string, 0, len(stateSet))
		for s := range stateSet {
			states = append(states, s)
		}
		sort.Strings(states)
		b.WriteString("|states=")
		b.WriteString(strings.Join(states, ","))
	}

	return b.String()
}
