// Ported from AxiomPaperPlugin (MIT, Copyright (c) 2023 Moulberry Pty Ltd): operations/OperationQueue.java,
// operations/PendingOperation.java

//! Per-dimension FIFO of long-running block operations, ticked from the server tick.
//! Java guards this with locks for off-thread adds. Here everything runs on the server thread, so the locks are gone.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use super::host::SetBlockHost;
use super::SetBlockError;

/// Java `PendingOperation`.
pub trait PendingOperation {
    fn is_finished(&self) -> bool;
    /// One tick on a budget of its own (the host's `buffer_blocks_per_tick` and `buffer_tick_time`).
    fn tick(&mut self, host: &mut dyn SetBlockHost, dim: &str) -> Result<(), SetBlockError>;
    /// One tick on the budget the dimension's operations share this tick. An operation that writes blocks spends
    /// it; the default ignores it.
    fn tick_within(&mut self, host: &mut dyn SetBlockHost, dim: &str, budget: &mut TickBudget) -> Result<(), SetBlockError> {
        let _ = budget;
        self.tick(host, dim)
    }
    /// Player who started the operation; kicked when the operation fails.
    fn executor(&self) -> u128;
}

/// What the block operations of one dimension may still write in the current tick: a block count and a time
/// limit, shared by every buffer of the tick (Java writes a whole buffer in one tick; here a big paste, or many
/// buffers in one tick, go on in the next ticks instead of holding the server's tick). The first chunk of a tick is
/// always written, so an operation never stalls.
#[derive(Clone, Debug)]
pub struct TickBudget {
    blocks_left: usize,
    deadline: Option<Instant>,
    wrote: bool,
}

impl TickBudget {
    /// `blocks` per tick (at least 1) and, when given, at most `time` from now.
    pub fn new(blocks: usize, time: Option<Duration>) -> Self {
        Self { blocks_left: blocks.max(1), deadline: time.map(|t| Instant::now() + t), wrote: false }
    }

    /// The host's settings: `buffer_blocks_per_tick` and `buffer_tick_time`.
    pub fn for_host(host: &dyn SetBlockHost) -> Self {
        Self::new(host.buffer_blocks_per_tick(), host.buffer_tick_time())
    }

    /// Whether one more chunk may be written: the first of the tick always, later ones while blocks and time are
    /// left.
    pub fn may_write(&self) -> bool {
        !self.wrote || (self.blocks_left > 0 && self.deadline.is_none_or(|d| Instant::now() < d))
    }

    /// A chunk of `blocks` buffer blocks was written.
    pub fn spend(&mut self, blocks: usize) {
        self.wrote = true;
        self.blocks_left = self.blocks_left.saturating_sub(blocks);
    }
}

#[derive(Default)]
pub struct OperationQueue {
    new_ops: BTreeMap<String, VecDeque<Box<dyn PendingOperation>>>,
    ops: BTreeMap<String, VecDeque<Box<dyn PendingOperation>>>,
    /// The budget each dimension's operations have spent from this tick: made by the first write of the tick (an
    /// `add` or `tick_dim`), dropped when `tick_dim` ends the dimension's tick.
    budgets: BTreeMap<String, TickBudget>,
}

impl OperationQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Java `OperationQueue.add(level, op)`. When nothing is queued for the dimension, the first tick runs
    /// immediately, so a small operation finishes inside the call.
    pub fn add(&mut self, host: &mut dyn SetBlockHost, dim: &str, mut op: Box<dyn PendingOperation>) -> Result<(), SetBlockError> {
        let new_empty = self.new_ops.get(dim).map_or(true, |q| q.is_empty());
        if new_empty {
            let current_empty = self.ops.get(dim).map_or(true, |q| q.is_empty());
            if current_empty {
                let budget = self
                    .budgets
                    .entry(dim.to_string())
                    .or_insert_with(|| TickBudget::for_host(&*host));
                op.tick_within(host, dim, budget)?;
                if op.is_finished() {
                    return Ok(());
                }
            }
        }
        self.new_ops.entry(dim.to_string()).or_default().push_back(op);
        Ok(())
    }

    /// Java `OperationQueue.tick()`. Only the head of each dimension's queue advances; a finished head is
    /// removed and the next one ticks in the same call. A failing operation kicks its executor and is dropped.
    pub fn tick(&mut self, host: &mut dyn SetBlockHost) {
        let dims: Vec<String> = self.new_ops.keys().chain(self.ops.keys()).cloned().collect();
        for dim in dims {
            self.tick_dim(host, &dim);
        }
    }

    /// `tick` for one dimension. The engine writes blocks only into the level it is ticking, so the glue calls this
    /// from each level's own tick pass.
    /// The dimension's budget for this tick (what the `add`s of the tick left) ends here; the next tick starts a
    /// fresh one.
    pub fn tick_dim(&mut self, host: &mut dyn SetBlockHost, dim: &str) {
        let budget = self.budgets.remove(dim);
        if let Some(mut new_list) = self.new_ops.remove(dim) {
            self.ops.entry(dim.to_string()).or_default().append(&mut new_list);
        }
        let Some(mut list) = self.ops.remove(dim) else { return };
        let mut budget = budget.unwrap_or_else(|| TickBudget::for_host(&*host));
        while let Some(op) = list.front_mut() {
            match op.tick_within(host, dim, &mut budget) {
                Ok(()) => {
                    if op.is_finished() {
                        list.pop_front();
                    } else {
                        break;
                    }
                }
                Err(e) => {
                    let executor = op.executor();
                    host.kick(executor, &format!("An error occurred while processing operation: {e}"));
                    list.pop_front();
                }
            }
        }
        if !list.is_empty() {
            self.ops.insert(dim.to_string(), list);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.ops.values().all(|q| q.is_empty()) && self.new_ops.values().all(|q| q.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::horizon_axiom_core::setblock::test_support::FakeHost;

    /// Finishes after `ticks_needed` ticks, or fails on the first tick when `fail` is set.
    struct Counting {
        player: u128,
        ticks_needed: u32,
        ticks: u32,
        fail: bool,
    }

    impl PendingOperation for Counting {
        fn is_finished(&self) -> bool {
            self.ticks >= self.ticks_needed
        }
        fn tick(&mut self, _host: &mut dyn SetBlockHost, _dim: &str) -> Result<(), SetBlockError> {
            if self.fail {
                return Err(SetBlockError::UnknownHand(9));
            }
            self.ticks += 1;
            Ok(())
        }
        fn executor(&self) -> u128 {
            self.player
        }
    }

    #[test]
    fn small_operation_finishes_inside_add() {
        let mut host = FakeHost::new("d");
        let mut q = OperationQueue::new();
        q.add(&mut host, "d", Box::new(Counting { player: 1, ticks_needed: 1, ticks: 0, fail: false })).unwrap();
        assert!(q.is_empty());
    }

    #[test]
    fn long_operation_advances_one_tick_at_a_time_in_order() {
        let mut host = FakeHost::new("d");
        let mut q = OperationQueue::new();
        q.add(&mut host, "d", Box::new(Counting { player: 1, ticks_needed: 2, ticks: 0, fail: false })).unwrap();
        q.add(&mut host, "d", Box::new(Counting { player: 2, ticks_needed: 1, ticks: 0, fail: false })).unwrap();
        assert!(!q.is_empty());
        q.tick(&mut host);
        assert!(q.is_empty());
    }

    #[test]
    fn failing_operation_kicks_its_executor_and_is_dropped() {
        let mut host = FakeHost::new("d");
        // A failure on the immediate tick is returned from add, not kicked.
        let mut q = OperationQueue::new();
        assert!(q.add(&mut host, "d", Box::new(Counting { player: 7, ticks_needed: 5, ticks: 0, fail: true })).is_err());
        assert!(q.is_empty());
        assert!(host.kicks.is_empty());

        // A failure on a queued tick kicks the executor and the next operation still runs.
        let mut q = OperationQueue::new();
        q.add(&mut host, "d", Box::new(Counting { player: 1, ticks_needed: 2, ticks: 0, fail: false })).unwrap();
        q.add(&mut host, "d", Box::new(Counting { player: 7, ticks_needed: 1, ticks: 0, fail: true })).unwrap();
        q.tick(&mut host);
        assert!(q.is_empty());
        assert_eq!(host.kicks.len(), 1);
        assert_eq!(host.kicks[0].0, 7);
    }
}
