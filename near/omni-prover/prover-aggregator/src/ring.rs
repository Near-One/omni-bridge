//! A copy of `BlockAmountRing` from btc-bridge
//! (`contracts/satoshi-bridge/src/block_amount_ring.rs`), kept as close to it
//! as possible. The differences:
//! - a cell holds a batch of `batch_size` blocks, not one block, so the ring
//!   also keeps `batch_size`;
//! - the window is the last `capacity` batches up to the newest recorded one
//!   (there is no light client tip), and a block older than the window does
//!   not fit at all;
//! - amounts are USD, not satoshis;
//! - no `unbump` and `resize` yet.

use near_sdk::{near, require};

use crate::ProverAggregator;

/// One extra batch, so a batch leaves the window only when all of its blocks
/// are more than `window_blocks` below the newest recorded block.
pub const BATCH_AMOUNT_RING_CAPACITY_SLACK: usize = 1;

#[near(serializers = [borsh])]
#[derive(Clone)]
#[cfg_attr(not(target_arch = "wasm32"), derive(Debug, PartialEq, Eq))]
pub struct BatchAmountCell {
    pub batch_id: u64,
    pub cumulative_usd: u128,
}

/// Fixed-capacity ring of cumulative USD amounts per batch of source blocks
/// (slot = `batch_id % capacity`), so the limits apply to the total bridged
/// from a rolling window of batches rather than to each transfer separately.
///
/// USD totals add up with saturation: a saturated total exceeds every limit,
/// so it can only send a transfer to a more secure prover, never to a faster one.
#[near(serializers = [borsh])]
#[cfg_attr(not(target_arch = "wasm32"), derive(Debug, PartialEq, Eq))]
pub struct BatchAmountRing {
    batch_size: u64,
    cells: Vec<Option<BatchAmountCell>>,
}

impl BatchAmountRing {
    /// `window_blocks`: how many blocks the source chain needs to finalize a block.
    pub fn capacity_for(batch_size: u64, window_blocks: u64) -> usize {
        require!(batch_size > 0, "Batch size must be > 0");
        usize::try_from(window_blocks.div_ceil(batch_size)).expect("capacity fits usize")
            + BATCH_AMOUNT_RING_CAPACITY_SLACK
    }

    pub fn new(batch_size: u64, capacity: usize) -> Self {
        require!(batch_size > 0, "Batch size must be > 0");
        require!(capacity > 0, "BatchAmountRing capacity must be > 0");
        Self {
            batch_size,
            cells: vec![None; capacity],
        }
    }

    pub const fn batch_of(&self, block_height: u64) -> u64 {
        block_height / self.batch_size
    }

    pub fn capacity(&self) -> usize {
        self.cells.len()
    }

    /// Returns the post-bump cumulative amount, or `None` without recording
    /// anything if the slot holds a newer batch.
    pub fn bump(&mut self, batch_id: u64, amount: u128) -> Option<u128> {
        let i = self.slot(batch_id);
        match &mut self.cells[i] {
            Some(c) if c.batch_id == batch_id => {
                c.cumulative_usd = c.cumulative_usd.saturating_add(amount);
                Some(c.cumulative_usd)
            }
            Some(c) if c.batch_id > batch_id => None,
            cell => {
                *cell = Some(BatchAmountCell {
                    batch_id,
                    cumulative_usd: amount,
                });
                Some(amount)
            }
        }
    }

    /// Returns `None` if the slot holds a newer batch, so the amount for
    /// `batch_id` is unknown, and `Some(0)` if nothing was recorded for it.
    pub fn get(&self, batch_id: u64) -> Option<u128> {
        let i = self.slot(batch_id);
        match &self.cells[i] {
            Some(c) if c.batch_id == batch_id => Some(c.cumulative_usd),
            Some(c) if c.batch_id > batch_id => None,
            _ => Some(0),
        }
    }

    pub fn anchor_batch_id(&self) -> u64 {
        self.cells
            .iter()
            .flatten()
            .map(|c| c.batch_id)
            .max()
            .unwrap_or(0)
    }

    fn slot(&self, batch_id: u64) -> usize {
        let cap = u64::try_from(self.capacity()).expect("capacity fits u64");
        usize::try_from(batch_id % cap).expect("slot index fits usize")
    }
}

impl ProverAggregator {
    /// Panics unless bridging `amount` from `block_height` keeps the window
    /// within `limit`, then records the amount.
    pub(crate) fn bump_and_check_volume(&mut self, block_height: u64, amount: u128, limit: u128) {
        require!(
            self.volume_window_satisfied(block_height, amount, limit),
            "Volume limit exceeded for the batch window"
        );
        let batch_id = self.usd_volume.batch_of(block_height);
        self.usd_volume.bump(batch_id, amount);
    }

    /// Checks that bridging `amount` from `block_height` would keep the total
    /// of the window within `limit`. A batch whose slot holds a newer one
    /// counts as saturated.
    pub(crate) fn volume_window_satisfied(
        &self,
        block_height: u64,
        amount: u128,
        limit: u128,
    ) -> bool {
        let ring = &self.usd_volume;
        let capacity = u64::try_from(ring.capacity()).expect("capacity fits u64");
        let batch_id = ring.batch_of(block_height);
        let newest = ring.anchor_batch_id().max(batch_id);

        // Older than the window: its volume cannot be accounted.
        if newest - batch_id >= capacity {
            return false;
        }

        let mut window_total = amount;
        for id in newest.saturating_sub(capacity - 1)..=newest {
            window_total = window_total.saturating_add(ring.get(id).unwrap_or(u128::MAX));
        }
        window_total <= limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::aggregator;

    const BATCH_SIZE: u64 = 10;

    #[test]
    fn new_ring_is_empty() {
        let ring = BatchAmountRing::new(BATCH_SIZE, 8);
        assert_eq!(ring.capacity(), 8);
        for id in 0..100u64 {
            assert_eq!(ring.get(id), Some(0));
        }
    }

    #[test]
    #[should_panic(expected = "BatchAmountRing capacity must be > 0")]
    fn new_with_zero_capacity_panics() {
        BatchAmountRing::new(BATCH_SIZE, 0);
    }

    #[test]
    #[should_panic(expected = "Batch size must be > 0")]
    fn new_with_zero_batch_size_panics() {
        BatchAmountRing::new(0, 4);
    }

    #[test]
    fn batch_of_groups_blocks_by_batch_size() {
        let ring = BatchAmountRing::new(BATCH_SIZE, 4);
        assert_eq!(ring.batch_of(0), 0);
        assert_eq!(ring.batch_of(9), 0);
        assert_eq!(ring.batch_of(10), 1);
        assert_eq!(ring.batch_of(1009), 100);
    }

    #[test]
    fn capacity_for_adds_slack_to_the_window() {
        assert_eq!(BatchAmountRing::capacity_for(10, 30), 4);
        assert_eq!(BatchAmountRing::capacity_for(10, 31), 5);
        assert_eq!(BatchAmountRing::capacity_for(1, 1), 2);
    }

    #[test]
    #[should_panic(expected = "Batch size must be > 0")]
    fn capacity_for_zero_batch_size_panics() {
        BatchAmountRing::capacity_for(0, 30);
    }

    #[test]
    fn bump_then_get_returns_amount() {
        let mut ring = BatchAmountRing::new(BATCH_SIZE, 4);
        assert_eq!(ring.bump(100, 500), Some(500));
        assert_eq!(ring.get(100), Some(500));
    }

    #[test]
    fn bumping_same_batch_accumulates() {
        let mut ring = BatchAmountRing::new(BATCH_SIZE, 4);
        ring.bump(100, 500);
        assert_eq!(ring.bump(100, 250), Some(750));
        assert_eq!(ring.bump(100, 1), Some(751));
        assert_eq!(ring.get(100), Some(751));
    }

    #[test]
    fn bumping_newer_batch_same_slot_evicts_older() {
        let mut ring = BatchAmountRing::new(BATCH_SIZE, 4);
        ring.bump(100, 500);
        assert_eq!(ring.bump(104, 999), Some(999));
        assert_eq!(ring.get(104), Some(999));
        assert_eq!(ring.get(100), None);
    }

    #[test]
    fn bumping_older_batch_when_newer_present_returns_none() {
        let mut ring = BatchAmountRing::new(BATCH_SIZE, 4);
        ring.bump(104, 999);
        assert_eq!(ring.bump(100, 500), None);
        assert_eq!(ring.get(104), Some(999));
        assert_eq!(ring.get(100), None);
    }

    #[test]
    fn distinct_batches_in_distinct_slots_do_not_interfere() {
        let mut ring = BatchAmountRing::new(BATCH_SIZE, 8);
        ring.bump(100, 1);
        ring.bump(101, 2);
        ring.bump(102, 3);
        assert_eq!(ring.get(100), Some(1));
        assert_eq!(ring.get(101), Some(2));
        assert_eq!(ring.get(102), Some(3));
    }

    #[test]
    fn get_returns_zero_for_unrecorded_batch_above_used_slot() {
        let mut ring = BatchAmountRing::new(BATCH_SIZE, 4);
        ring.bump(100, 500);
        assert_eq!(ring.get(200), Some(0));
        assert_eq!(ring.get(100), Some(500));
    }

    #[test]
    fn get_returns_none_for_batch_below_used_slot() {
        let mut ring = BatchAmountRing::new(BATCH_SIZE, 4);
        ring.bump(100, 500);
        assert_eq!(ring.get(96), None);
    }

    #[test]
    fn bump_overflow_saturates() {
        let mut ring = BatchAmountRing::new(BATCH_SIZE, 4);
        ring.bump(100, u128::MAX);
        assert_eq!(ring.bump(100, 1), Some(u128::MAX));
        assert_eq!(ring.get(100), Some(u128::MAX));
    }

    #[test]
    fn capacity_one_works() {
        let mut ring = BatchAmountRing::new(BATCH_SIZE, 1);
        ring.bump(100, 10);
        assert_eq!(ring.get(100), Some(10));
        ring.bump(101, 20);
        assert_eq!(ring.get(100), None);
        assert_eq!(ring.get(101), Some(20));
        assert_eq!(ring.bump(100, 9), None);
        assert_eq!(ring.get(101), Some(20));
        assert_eq!(ring.get(100), None);
    }

    #[test]
    fn anchor_batch_id_is_the_top_recorded_batch() {
        let mut ring = BatchAmountRing::new(BATCH_SIZE, 4);
        assert_eq!(ring.anchor_batch_id(), 0);
        ring.bump(100, 5);
        ring.bump(102, 7);
        ring.bump(101, 1);
        assert_eq!(ring.anchor_batch_id(), 102);
    }

    // The window, through the contract: batches of 10 blocks, window of 30
    // blocks, so capacity 4 batches (see `crate::tests::aggregator`).

    const LIMIT: u128 = 100;

    #[test]
    fn batches_in_the_window_share_the_limit() {
        let mut aggregator = aggregator();
        aggregator.bump_and_check_volume(1000, 50, LIMIT);
        aggregator.bump_and_check_volume(1025, 50, LIMIT);
        assert!(!aggregator.volume_window_satisfied(1035, 1, LIMIT));
    }

    #[test]
    #[should_panic(expected = "Volume limit exceeded for the batch window")]
    fn bump_and_check_over_the_limit_panics() {
        let mut aggregator = aggregator();
        aggregator.bump_and_check_volume(1000, LIMIT, LIMIT);
        aggregator.bump_and_check_volume(1000, 1, LIMIT);
    }

    #[test]
    fn volume_leaves_the_window_when_the_newest_batch_moves_on() {
        let mut aggregator = aggregator();
        aggregator.bump_and_check_volume(1000, LIMIT, LIMIT);
        // Batch 103 still has batch 100 in its window (100..=103).
        assert!(!aggregator.volume_window_satisfied(1030, 1, LIMIT));
        // Batch 104 has the window 101..=104: batch 100 is out.
        assert!(aggregator.volume_window_satisfied(1040, LIMIT, LIMIT));
    }

    #[test]
    fn block_older_than_the_window_does_not_fit() {
        let mut aggregator = aggregator();
        aggregator.bump_and_check_volume(1040, 1, LIMIT);
        // The window is batches 101..=104.
        assert!(aggregator.volume_window_satisfied(1010, 1, LIMIT));
        assert!(!aggregator.volume_window_satisfied(1009, 1, LIMIT));
    }

    #[test]
    fn order_of_blocks_does_not_matter() {
        let mut forward = aggregator();
        forward.bump_and_check_volume(1010, 50, LIMIT);
        forward.bump_and_check_volume(1030, 50, LIMIT);

        let mut backward = aggregator();
        backward.bump_and_check_volume(1030, 50, LIMIT);
        backward.bump_and_check_volume(1010, 50, LIMIT);

        assert!(!forward.volume_window_satisfied(1020, 1, LIMIT));
        assert!(!backward.volume_window_satisfied(1020, 1, LIMIT));
    }
}
