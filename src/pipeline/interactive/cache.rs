//! Bounded two-level LRU per-chunk query cache with refinement-lattice lookup and sealed
//! `CachedTopK` storage for instant Backspace/revisit hydration.

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::Arc;

use crate::domain::{QueryPlan, RefinementRelation, ScoredItem};
use crate::ports::QueryCompiler;

pub(crate) use super::matches::{decode_rank_index, ActiveMatches, ChunkMatches, ChunkPayload};

/// Default memory ceiling for `QueryChunkCache` (64 MiB).
pub(crate) const DEFAULT_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of distinct cached `QueryPlan` equivalence classes.
pub(crate) const MAX_CACHED_PLANS: usize = 64;
/// Maximum items stored per plan's sealed `CachedTopK` heap (`<= 20 KiB/plan`).
pub(crate) const CACHED_TOPK_MAX_ITEMS: usize = 512;
/// Fixed metadata charge per cached `(PlanId, ChunkId)` node (prevents unbounded empty entries).
pub(crate) const CHUNK_ENTRY_OVERHEAD_BYTES: usize = size_of::<LruNode>() + 48;

/// Stable handle to a live plan slot in `QueryChunkCache`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PlanId(pub(crate) u32);

/// Cached top-K over strictly sealed chunks `0..sealed_chunks` (never includes unsealed `tail`).
#[derive(Debug, Clone)]
pub(crate) struct CachedTopK {
    pub(crate) sealed_chunks: usize,
    pub(crate) total_matches: usize,
    pub(crate) items: Vec<ScoredItem>,
    pub(crate) bytes: usize,
}

struct PlanSlot {
    plan: QueryPlan,
    aliases: Vec<QueryPlan>,
    chunks: HashMap<u32, usize>,
    topk: Option<CachedTopK>,
    last_touch: u64,
}

struct LruNode {
    plan_id: PlanId,
    chunk_id: u32,
    matches: Arc<ChunkMatches>,
    cost: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Classification of an incoming `QueryPlan` against all live cached plans.
#[derive(Debug)]
pub(crate) struct PlanClassification {
    pub(crate) exact_pid: Option<PlanId>,
    pub(crate) superset_pids: Vec<PlanId>,
}

/// Bounded two-level LRU cache mapping `(PlanId, ChunkId) -> Arc<ChunkMatches>` plus per-plan
/// sealed `CachedTopK`.
///
/// Transparent memoization guarantee: any entry may be evicted under memory pressure without
/// affecting correctness; callers simply re-scan missing chunks on demand.
pub(crate) struct QueryChunkCache {
    max_bytes: usize,
    max_plans: usize,
    used_bytes: usize,
    tick: u64,
    pinned_plan: Option<PlanId>,
    plans: Vec<Option<PlanSlot>>,
    live_plans: usize,
    exact_plan_map: HashMap<QueryPlan, PlanId>,
    nodes: Vec<Option<LruNode>>,
    free_nodes: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
}

impl QueryChunkCache {
    pub(crate) fn new(max_bytes: usize, max_plans: usize) -> Self {
        Self {
            max_bytes,
            max_plans: max_plans.max(1),
            used_bytes: 0,
            tick: 0,
            pinned_plan: None,
            plans: Vec::new(),
            live_plans: 0,
            exact_plan_map: HashMap::new(),
            nodes: Vec::new(),
            free_nodes: Vec::new(),
            head: None,
            tail: None,
        }
    }

    #[inline]
    #[cfg(test)]
    pub(crate) fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    #[inline]
    #[cfg(test)]
    pub(crate) fn live_plan_count(&self) -> usize {
        self.live_plans
    }

    #[inline]
    pub(crate) fn pin_plan(&mut self, pid: PlanId) {
        self.pinned_plan = Some(pid);
    }

    #[inline]
    pub(crate) fn unpin_plan(&mut self) {
        self.pinned_plan = None;
    }

    /// Resets all cached plans, chunk payloads, and top-K heaps (called on `Reload`).
    pub(crate) fn clear(&mut self) {
        self.used_bytes = 0;
        self.pinned_plan = None;
        self.plans.clear();
        self.live_plans = 0;
        self.exact_plan_map.clear();
        self.nodes.clear();
        self.free_nodes.clear();
        self.head = None;
        self.tail = None;
    }

    #[inline]
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    /// Classifies `next_plan` in `O(P_live)` time (`<= 64` plans), sharing `PlanId` on
    /// `RefinementRelation::Equivalent` (exact score+span equivalence) and collecting all
    /// `StrictRefinement` supersets.
    pub(crate) fn classify_plan(
        &mut self,
        next_plan: &QueryPlan,
        compiler: &dyn QueryCompiler,
    ) -> PlanClassification {
        let mut exact_pid = self.exact_plan_map.get(next_plan).copied();
        let mut superset_pids = Vec::new();
        let mut equiv_match: Option<PlanId> = None;

        for (idx, slot_opt) in self.plans.iter().enumerate() {
            let Some(slot) = slot_opt else {
                continue;
            };
            let pid = PlanId(idx as u32);
            if exact_pid == Some(pid) {
                continue;
            }
            match compiler.refinement_relation(&slot.plan, next_plan) {
                RefinementRelation::Equivalent => {
                    if exact_pid.is_none() && equiv_match.is_none() {
                        equiv_match = Some(pid);
                    } else {
                        superset_pids.push(pid);
                    }
                }
                RefinementRelation::StrictRefinement => {
                    superset_pids.push(pid);
                }
                RefinementRelation::General => {}
            }
        }

        if let Some(pid) = equiv_match {
            if let Some(slot) = self.plans[pid.0 as usize].as_mut() {
                slot.aliases.push(next_plan.clone());
                self.exact_plan_map.insert(next_plan.clone(), pid);
            }
            exact_pid = Some(pid);
        }

        if let Some(pid) = exact_pid {
            let t = self.next_tick();
            if let Some(slot) = self.plans[pid.0 as usize].as_mut() {
                slot.last_touch = t;
            }
        }

        PlanClassification {
            exact_pid,
            superset_pids,
        }
    }

    /// Ensures a live `PlanSlot` exists for `plan`, evicting the LRU unpinned plan if at capacity.
    pub(crate) fn get_or_create_plan(&mut self, plan: &QueryPlan) -> PlanId {
        if let Some(&pid) = self.exact_plan_map.get(plan) {
            let t = self.next_tick();
            if let Some(slot) = self.plans[pid.0 as usize].as_mut() {
                slot.last_touch = t;
            }
            return pid;
        }

        if self.live_plans >= self.max_plans {
            if let Some(victim) = self.find_lru_unpinned_plan() {
                self.evict_plan(victim);
            }
        }

        let t = self.next_tick();
        let slot = PlanSlot {
            plan: plan.clone(),
            aliases: Vec::new(),
            chunks: HashMap::new(),
            topk: None,
            last_touch: t,
        };

        let pid = if let Some(free_idx) = self.plans.iter().position(Option::is_none) {
            self.plans[free_idx] = Some(slot);
            PlanId(free_idx as u32)
        } else {
            let idx = self.plans.len();
            self.plans.push(Some(slot));
            PlanId(idx as u32)
        };
        self.live_plans += 1;
        self.exact_plan_map.insert(plan.clone(), pid);
        pid
    }

    /// Looks up `(plan_id, chunk_id)` without mutating LRU order (read-only lookup).
    #[inline]
    pub(crate) fn peek_chunk(&self, pid: PlanId, chunk_id: u32) -> Option<Arc<ChunkMatches>> {
        let slot = self.plans.get(pid.0 as usize)?.as_ref()?;
        let &node_idx = slot.chunks.get(&chunk_id)?;
        let node = self.nodes[node_idx].as_ref()?;
        Some(Arc::clone(&node.matches))
    }

    /// Looks up `(plan_id, chunk_id)` and moves it to the LRU head.
    pub(crate) fn get_chunk(&mut self, pid: PlanId, chunk_id: u32) -> Option<Arc<ChunkMatches>> {
        let node_idx = *self
            .plans
            .get(pid.0 as usize)?
            .as_ref()?
            .chunks
            .get(&chunk_id)?;
        self.move_to_head(node_idx);
        let t = self.next_tick();
        if let Some(slot) = self.plans[pid.0 as usize].as_mut() {
            slot.last_touch = t;
        }
        Some(Arc::clone(&self.nodes[node_idx].as_ref()?.matches))
    }

    /// Returns the sealed `CachedTopK` for `pid`, if stored.
    #[inline]
    pub(crate) fn get_topk(&self, pid: PlanId) -> Option<&CachedTopK> {
        self.plans.get(pid.0 as usize)?.as_ref()?.topk.as_ref()
    }

    /// Inserts or replaces `(pid, chunk_id) -> matches` under the strict byte ceiling.
    ///
    /// Pre-eviction guard: if `cost > max_bytes`, returns `false` without evicting any existing
    /// entries. Never recycles `self.pinned_plan`.
    pub(crate) fn insert_chunk(
        &mut self,
        pid: PlanId,
        chunk_id: u32,
        matches: Arc<ChunkMatches>,
    ) -> bool {
        if self
            .plans
            .get(pid.0 as usize)
            .and_then(Option::as_ref)
            .is_none()
        {
            return false;
        }
        let cost = CHUNK_ENTRY_OVERHEAD_BYTES.saturating_add(matches.heap_bytes());
        if let Some(old_idx) = self.plans[pid.0 as usize]
            .as_mut()
            .and_then(|s| s.chunks.remove(&chunk_id))
        {
            self.remove_node(old_idx);
        }

        if cost > self.max_bytes {
            return false;
        }

        let target_used = self.max_bytes - cost;
        self.evict_down_to(target_used);
        if self.used_bytes > target_used {
            return false;
        }

        let node_idx = self.alloc_node(LruNode {
            plan_id: pid,
            chunk_id,
            matches,
            cost,
            prev: None,
            next: None,
        });
        self.push_head(node_idx);
        self.used_bytes += cost;

        let t = self.next_tick();
        if let Some(slot) = self.plans[pid.0 as usize].as_mut() {
            slot.chunks.insert(chunk_id, node_idx);
            slot.last_touch = t;
        }
        true
    }

    /// Stores a sealed `CachedTopK` for `pid` if it fits within `min(CACHED_TOPK_MAX_ITEMS, max_bytes / 8)`.
    pub(crate) fn set_topk(&mut self, pid: PlanId, mut topk: CachedTopK) -> bool {
        let Some(slot) = self.plans.get_mut(pid.0 as usize).and_then(Option::as_mut) else {
            return false;
        };
        if let Some(old) = slot.topk.take() {
            self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
        }

        let cost = topk.items.len().saturating_mul(size_of::<ScoredItem>());
        let topk_cap_bytes = self.max_bytes / 8;
        if topk.items.len() > CACHED_TOPK_MAX_ITEMS
            || cost > topk_cap_bytes
            || cost > self.max_bytes
        {
            return false;
        }
        topk.bytes = cost;

        let target_used = self.max_bytes - cost;
        self.evict_down_to(target_used);
        if self.used_bytes > target_used {
            return false;
        }

        let t = self.next_tick();
        if let Some(slot) = self.plans[pid.0 as usize].as_mut() {
            slot.topk = Some(topk);
            slot.last_touch = t;
            self.used_bytes += cost;
            true
        } else {
            false
        }
    }

    /// Evicts LRU chunk entries (and then stale top-K entries if needed) until `used_bytes <= target`.
    fn evict_down_to(&mut self, target: usize) {
        while self.used_bytes > target {
            if let Some(tail_idx) = self.tail {
                let (pid, chunk_id) = {
                    let node = self.nodes[tail_idx].as_ref().expect("valid LRU tail");
                    (node.plan_id, node.chunk_id)
                };
                if let Some(slot) = self.plans[pid.0 as usize].as_mut() {
                    slot.chunks.remove(&chunk_id);
                }
                self.remove_node(tail_idx);
                self.prune_if_empty_unpinned(pid);
                continue;
            }
            if !self.evict_oldest_topk() {
                break;
            }
        }
    }

    fn evict_oldest_topk(&mut self) -> bool {
        let mut victim: Option<(PlanId, u64)> = None;
        for (idx, slot_opt) in self.plans.iter().enumerate() {
            let Some(slot) = slot_opt else {
                continue;
            };
            if slot.topk.is_none() {
                continue;
            }
            let pid = PlanId(idx as u32);
            if Some(pid) == self.pinned_plan {
                continue;
            }
            if victim.is_none_or(|(_, t)| slot.last_touch < t) {
                victim = Some((pid, slot.last_touch));
            }
        }
        let target_pid = victim.map(|(p, _)| p).or_else(|| {
            self.pinned_plan.filter(|&p| {
                self.plans
                    .get(p.0 as usize)
                    .and_then(Option::as_ref)
                    .is_some_and(|s| s.topk.is_some())
            })
        });
        let Some(pid) = target_pid else {
            return false;
        };
        if let Some(slot) = self.plans[pid.0 as usize].as_mut() {
            if let Some(old) = slot.topk.take() {
                self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
            }
        }
        self.prune_if_empty_unpinned(pid);
        true
    }

    fn prune_if_empty_unpinned(&mut self, pid: PlanId) {
        if Some(pid) == self.pinned_plan {
            return;
        }
        let is_empty = self.plans[pid.0 as usize]
            .as_ref()
            .is_some_and(|s| s.chunks.is_empty() && s.topk.is_none());
        if is_empty {
            self.evict_plan(pid);
        }
    }

    fn find_lru_unpinned_plan(&self) -> Option<PlanId> {
        let mut best: Option<(PlanId, u64)> = None;
        for (idx, slot_opt) in self.plans.iter().enumerate() {
            let Some(slot) = slot_opt else {
                continue;
            };
            let pid = PlanId(idx as u32);
            if Some(pid) == self.pinned_plan {
                continue;
            }
            if best.is_none_or(|(_, t)| slot.last_touch < t) {
                best = Some((pid, slot.last_touch));
            }
        }
        best.map(|(p, _)| p)
    }

    fn evict_plan(&mut self, pid: PlanId) {
        let Some(slot) = self.plans[pid.0 as usize].take() else {
            return;
        };
        self.live_plans = self.live_plans.saturating_sub(1);
        self.exact_plan_map.remove(&slot.plan);
        for alias in &slot.aliases {
            self.exact_plan_map.remove(alias);
        }
        if let Some(topk) = slot.topk {
            self.used_bytes = self.used_bytes.saturating_sub(topk.bytes);
        }
        for (_, node_idx) in slot.chunks {
            self.remove_node(node_idx);
        }
    }

    fn alloc_node(&mut self, node: LruNode) -> usize {
        if let Some(idx) = self.free_nodes.pop() {
            self.nodes[idx] = Some(node);
            idx
        } else {
            let idx = self.nodes.len();
            self.nodes.push(Some(node));
            idx
        }
    }

    fn push_head(&mut self, idx: usize) {
        let old_head = self.head;
        {
            let node = self.nodes[idx].as_mut().expect("valid node");
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head {
            self.nodes[h].as_mut().expect("valid old head").prev = Some(idx);
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn unlink_node(&mut self, idx: usize) {
        let (prev, next) = {
            let node = self.nodes[idx].as_mut().expect("valid node");
            let p = node.prev.take();
            let n = node.next.take();
            (p, n)
        };
        if let Some(p) = prev {
            self.nodes[p].as_mut().expect("valid prev").next = next;
        } else {
            self.head = next;
        }
        if let Some(n) = next {
            self.nodes[n].as_mut().expect("valid next").prev = prev;
        } else {
            self.tail = prev;
        }
    }

    fn move_to_head(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink_node(idx);
        self.push_head(idx);
    }

    fn remove_node(&mut self, idx: usize) {
        self.unlink_node(idx);
        if let Some(node) = self.nodes[idx].take() {
            self.used_bytes = self.used_bytes.saturating_sub(node.cost);
        }
        self.free_nodes.push(idx);
    }
}
