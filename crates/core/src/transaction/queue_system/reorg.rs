//! Reorg handling for transactions the relayer already recorded as included.
//!
//! A transaction moves PENDING -> INMEMPOOL -> MINED -> CONFIRMED. A reorg can
//! take its block away at any point after MINED, and nothing in the normal
//! loops notices: the mined loop only ever looked for a receipt it expected to
//! find, and a CONFIRMED transaction is not watched at all. The chain's nonce
//! then sits below the relayer's, every later transaction waits in the node's
//! queued pool behind the gap, and a restart restores the same high nonce.
//!
//! The rules here are pure so the queue code stays a thin orchestration layer:
//! - CONFIRMED means the receipt is `confirmations` blocks deep by height, not
//!   that enough wall-clock time passed since it was mined.
//! - A missing receipt is a reorg only when the endpoint's head has reached
//!   the block the transaction was mined in (otherwise the endpoint is behind).
//!   The head, the mined nonce and the receipt are read from one endpoint, in
//!   that order (`EvmProvider::chain_view`): endpoints in rotation can be
//!   blocks apart, and a mix of them can describe a reorg that never happened.
//! - When the chain's mined nonce is at or below the transaction's nonce, that
//!   nonce is free again and the same payload goes back to the pending queue
//!   at the same nonce. Every later nonce waits behind it, so the payload can
//!   only execute once.
//! - When the chain's mined nonce is above it, another transaction took the
//!   nonce. The payload cannot be re-sent at that nonce and is never moved to
//!   a fresh one.
//! - A transaction that used its nonce without succeeding (it reverted, or it
//!   was closed out or expired as a no-op) leaves the same gap when its block
//!   goes. Its nonce is filled again with a no-op and its outcome stays what the
//!   caller was already told: a reverted payload is not given a second run.
//! - A reorg removes a recent, bounded stretch of chain. When what is missing
//!   spans more than [`MAX_REORG_SPAN`], the chain was reset or the endpoint
//!   serves another chain, and nothing is re-sent.

use std::{collections::VecDeque, time::Duration};

use super::transactions_queue::convert_transaction_to_noop;
use super::types::CompetitiveTransaction;
use crate::transaction::types::{Transaction, TransactionStatus};

/// How many blocks after a confirmation the relayer keeps checking that the
/// chain still carries its transactions while the queue is otherwise idle.
/// A busy queue checks for a gap whenever a broadcast waits too long.
pub const REORG_WATCH_BLOCKS: u64 = 128;

/// The longest stretch of chain one reorg is taken to remove. Far above any
/// reorg or sequencer rollback seen in practice, and far below the history a
/// relayer has built up when its chain is reset under it.
pub const MAX_REORG_SPAN: Duration = Duration::from_secs(12 * 60 * 60);

/// Why a transaction the relayer recorded as mined or confirmed has no receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingReceipt {
    /// The endpoint's head is below the block the transaction was mined in: it
    /// is behind, not reorged. Nothing to repair yet.
    EndpointBehind,
    /// The nonce is free again on the canonical chain: the block was reorged
    /// out and nothing else used the nonce. Re-send at the same nonce.
    ReorgedOut,
    /// A different transaction used the nonce on the canonical chain. The
    /// payload did not execute under the recorded hash and cannot be re-sent
    /// at this nonce.
    NonceConsumed,
}

/// Classifies a missing receipt for a mined or confirmed transaction.
/// `mined_nonce` is the chain's next expected nonce at the `latest` tag and
/// `head` the endpoint's latest block.
pub fn classify_missing_receipt(
    nonce: u64,
    mined_in_block: Option<u64>,
    mined_nonce: u64,
    head: u64,
) -> MissingReceipt {
    if mined_in_block.is_some_and(|block| head < block) {
        return MissingReceipt::EndpointBehind;
    }
    if mined_nonce <= nonce {
        MissingReceipt::ReorgedOut
    } else {
        MissingReceipt::NonceConsumed
    }
}

/// Whether a receipt mined in `receipt_block` is `confirmations` blocks deep at
/// `head` (the receipt block counts as the first). Zero confirmations is
/// satisfied by the receipt alone.
pub fn confirmation_depth_reached(receipt_block: u64, head: u64, confirmations: u64) -> bool {
    if confirmations == 0 {
        return true;
    }
    head >= receipt_block && head - receipt_block + 1 >= confirmations
}

/// How long after a confirmation the idle reorg watch keeps running.
pub fn reorg_watch_window(blocks_every_ms: u64) -> Duration {
    Duration::from_millis(blocks_every_ms.max(1).saturating_mul(REORG_WATCH_BLOCKS))
}

/// Whether the transactions the chain's mined nonce says are missing can all
/// have been removed by one reorg: the blocks they were recorded in must lie
/// within [`MAX_REORG_SPAN`] of each other. A reorg takes a recent, contiguous
/// stretch of chain, so a longer span means the relayer's history is gone
/// altogether (a reset or regenesis, or an endpoint on another chain) and
/// sending it all again would be wrong. `blocks` are the recorded inclusion
/// blocks; a transaction without one does not count.
pub fn within_one_reorg(blocks: impl Iterator<Item = u64>, blocks_every_ms: u64) -> bool {
    let (lowest, highest) = blocks.fold((u64::MAX, u64::MIN), |(lowest, highest), block| {
        (lowest.min(block), highest.max(block))
    });
    if lowest > highest {
        return true;
    }
    let span_blocks = (highest - lowest).saturating_add(1);
    Duration::from_millis(span_blocks.saturating_mul(blocks_every_ms.max(1))) <= MAX_REORG_SPAN
}

/// Whether a reorged-out transaction goes back as a no-op instead of as its
/// payload. FAILED and EXPIRED are outcomes the caller has already seen and
/// may have acted on; the nonce still has to be used again, the payload must
/// not run.
pub fn refills_nonce_with_noop(status: TransactionStatus) -> bool {
    matches!(status, TransactionStatus::FAILED | TransactionStatus::EXPIRED)
}

/// The shape a reorged-out transaction takes when it goes back to the pending
/// queue: PENDING at the same nonce with the same payload and expiry. Every
/// broadcast and inclusion field is cleared so the send path treats it as a
/// first send (fresh gas estimate and price). The last known hash is kept so a
/// 'nonce too low' on the re-send can still find its own earlier inclusion.
///
/// A FAILED or EXPIRED transaction goes back as the same-nonce no-op (see
/// [`refills_nonce_with_noop`]). Its failure reason and expiry are kept, so the
/// no-op's receipt resolves it to the status it already had.
pub fn requeued_after_reorg(transaction: &Transaction) -> Transaction {
    let mut requeued = requeued_shape(transaction);
    if refills_nonce_with_noop(transaction.status) {
        convert_transaction_to_noop(&mut requeued, transaction.from);
        if transaction.status == TransactionStatus::FAILED && requeued.failed_reason.is_none() {
            // The reason is what tells the receipt resolution this no-op stands
            // for a failed payload.
            requeued.failed_reason = Some("Failed onchain".to_string());
        }
    }
    requeued
}

fn requeued_shape(transaction: &Transaction) -> Transaction {
    Transaction {
        status: TransactionStatus::PENDING,
        gas_limit: None,
        sent_at: None,
        mined_at: None,
        mined_at_block_number: None,
        confirmed_at: None,
        sent_with_gas: None,
        sent_with_blob_gas: None,
        sent_with_max_fee_per_gas: None,
        sent_with_max_priority_fee_per_gas: None,
        ..transaction.clone()
    }
}

/// Puts a requeued transaction into the pending queue in nonce order. The
/// pending loop only ever sends the head, so the lowest nonce has to be there.
pub fn insert_pending_in_nonce_order(
    pending: &mut VecDeque<Transaction>,
    transaction: Transaction,
) {
    let position = pending
        .iter()
        .position(|queued| queued.nonce.into_inner() > transaction.nonce.into_inner())
        .unwrap_or(pending.len());
    pending.insert(position, transaction);
}

/// Puts a broadcast transaction into the inmempool queue in nonce order. A
/// normal send has the highest nonce and lands at the back. A reorg re-send
/// has a nonce below everything broadcast after it and must become the head:
/// only the head is polled for a receipt and gas bumped, and the transactions
/// behind it cannot mine before it does.
pub fn insert_inmempool_in_nonce_order(
    inmempool: &mut VecDeque<CompetitiveTransaction>,
    transaction: CompetitiveTransaction,
) {
    let nonce = transaction.original.nonce.into_inner();
    let position = inmempool
        .iter()
        .position(|queued| queued.original.nonce.into_inner() > nonce)
        .unwrap_or(inmempool.len());
    inmempool.insert(position, transaction);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common_types::BlockNumber;
    use crate::transaction::types::test_fixtures::test_transaction;

    #[test]
    fn an_endpoint_behind_the_mined_block_is_not_a_reorg() {
        assert_eq!(classify_missing_receipt(5, Some(100), 5, 99), MissingReceipt::EndpointBehind);
        assert_eq!(classify_missing_receipt(5, Some(100), 6, 99), MissingReceipt::EndpointBehind);
    }

    #[test]
    fn a_free_nonce_is_reorged_out() {
        assert_eq!(classify_missing_receipt(5, Some(100), 5, 100), MissingReceipt::ReorgedOut);
        assert_eq!(classify_missing_receipt(5, Some(100), 3, 140), MissingReceipt::ReorgedOut);
        // block unknown (an older row): the nonce alone decides
        assert_eq!(classify_missing_receipt(5, None, 5, 0), MissingReceipt::ReorgedOut);
    }

    #[test]
    fn a_used_nonce_is_consumed_by_another_transaction() {
        assert_eq!(classify_missing_receipt(5, Some(100), 6, 120), MissingReceipt::NonceConsumed);
        assert_eq!(classify_missing_receipt(5, None, 9, 0), MissingReceipt::NonceConsumed);
    }

    #[test]
    fn confirmations_count_blocks_not_time() {
        // mined in 100, nothing built on top yet
        assert!(confirmation_depth_reached(100, 100, 1));
        assert!(!confirmation_depth_reached(100, 100, 2));
        assert!(!confirmation_depth_reached(100, 110, 12));
        assert!(confirmation_depth_reached(100, 111, 12));
        // a head below the receipt block (endpoint behind) never confirms
        assert!(!confirmation_depth_reached(100, 99, 1));
        assert!(confirmation_depth_reached(100, 99, 0));
    }

    #[test]
    fn the_watch_window_is_a_block_count() {
        assert_eq!(reorg_watch_window(250), Duration::from_millis(250 * REORG_WATCH_BLOCKS));
        assert_eq!(reorg_watch_window(0), Duration::from_millis(REORG_WATCH_BLOCKS));
    }

    #[test]
    fn a_failed_transaction_goes_back_as_a_noop_and_stays_failed() {
        let mut transaction = test_transaction(7, TransactionStatus::FAILED);
        transaction.failed_reason = Some("Failed onchain".to_string());
        assert_ne!(transaction.to, transaction.from, "fixture must carry a real payload");

        let requeued = requeued_after_reorg(&transaction);

        assert_eq!(requeued.status, TransactionStatus::PENDING);
        assert_eq!(requeued.nonce, transaction.nonce);
        assert_eq!(requeued.to, transaction.from);
        assert!(requeued.is_noop);
        assert!(requeued.value.is_zero());
        assert_eq!(requeued.failed_reason, transaction.failed_reason);

        // a row saved before the reason was recorded still resolves to FAILED
        transaction.failed_reason = None;
        assert!(requeued_after_reorg(&transaction).failed_reason.is_some());
    }

    #[test]
    fn an_expired_transaction_goes_back_as_a_noop() {
        let transaction = test_transaction(7, TransactionStatus::EXPIRED);
        let requeued = requeued_after_reorg(&transaction);
        assert_eq!(requeued.status, TransactionStatus::PENDING);
        assert!(requeued.is_noop);
        assert_eq!(requeued.to, transaction.from);
        assert_eq!(requeued.expires_at, transaction.expires_at);
        assert!(requeued.failed_reason.is_none());
    }

    #[test]
    fn a_mined_transaction_goes_back_with_its_payload() {
        let transaction = test_transaction(7, TransactionStatus::MINED);
        let requeued = requeued_after_reorg(&transaction);
        assert_eq!(requeued.to, transaction.to);
        assert_eq!(requeued.is_noop, transaction.is_noop);
        assert!(!refills_nonce_with_noop(TransactionStatus::CONFIRMED));
    }

    #[test]
    fn missing_history_longer_than_one_reorg_is_not_a_reorg() {
        // 2s blocks: 12 hours is 21_600 blocks
        assert!(within_one_reorg([100, 101, 140].into_iter(), 2_000));
        assert!(within_one_reorg([100, 100 + 21_599].into_iter(), 2_000));
        assert!(!within_one_reorg([100, 100 + 21_600].into_iter(), 2_000));
        // a relayer's whole history after a chain reset
        assert!(!within_one_reorg([5, 900_000, 2_000_000].into_iter(), 2_000));
        // nothing with a recorded block to judge by
        assert!(within_one_reorg(std::iter::empty(), 2_000));
        assert!(within_one_reorg([7].into_iter(), 0));
    }

    #[test]
    fn a_requeued_transaction_goes_ahead_of_every_later_nonce() {
        let mut pending: VecDeque<Transaction> = [5, 6, 8]
            .into_iter()
            .map(|nonce| test_transaction(nonce, TransactionStatus::PENDING))
            .collect();

        insert_pending_in_nonce_order(
            &mut pending,
            test_transaction(7, TransactionStatus::PENDING),
        );
        insert_pending_in_nonce_order(
            &mut pending,
            test_transaction(3, TransactionStatus::PENDING),
        );
        insert_pending_in_nonce_order(
            &mut pending,
            test_transaction(9, TransactionStatus::PENDING),
        );

        let nonces: Vec<u64> = pending.iter().map(|tx| tx.nonce.into_inner()).collect();
        assert_eq!(nonces, vec![3, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn a_resent_transaction_becomes_the_inmempool_head() {
        let mut inmempool: VecDeque<CompetitiveTransaction> = [6, 7]
            .into_iter()
            .map(|nonce| {
                CompetitiveTransaction::new(test_transaction(nonce, TransactionStatus::INMEMPOOL))
            })
            .collect();

        // the reorg re-send of nonce 5, broadcast after 6 and 7
        insert_inmempool_in_nonce_order(
            &mut inmempool,
            CompetitiveTransaction::new(test_transaction(5, TransactionStatus::INMEMPOOL)),
        );
        // a normal send still lands at the back
        insert_inmempool_in_nonce_order(
            &mut inmempool,
            CompetitiveTransaction::new(test_transaction(8, TransactionStatus::INMEMPOOL)),
        );

        let nonces: Vec<u64> = inmempool.iter().map(|tx| tx.original.nonce.into_inner()).collect();
        assert_eq!(nonces, vec![5, 6, 7, 8]);
    }

    #[test]
    fn a_requeued_transaction_keeps_its_nonce_payload_and_hash() {
        let mut transaction = test_transaction(7, TransactionStatus::CONFIRMED);
        transaction.mined_at = Some(chrono::Utc::now());
        transaction.mined_at_block_number = Some(BlockNumber::new(42));
        transaction.confirmed_at = Some(chrono::Utc::now());
        transaction.sent_at = Some(chrono::Utc::now());

        let requeued = requeued_after_reorg(&transaction);

        assert_eq!(requeued.status, TransactionStatus::PENDING);
        assert_eq!(requeued.id, transaction.id);
        assert_eq!(requeued.nonce, transaction.nonce);
        assert_eq!(requeued.to, transaction.to);
        assert_eq!(requeued.value, transaction.value);
        assert_eq!(requeued.data, transaction.data);
        assert_eq!(requeued.expires_at, transaction.expires_at);
        assert_eq!(requeued.known_transaction_hash, transaction.known_transaction_hash);
        assert!(requeued.sent_at.is_none());
        assert!(requeued.mined_at.is_none());
        assert!(requeued.mined_at_block_number.is_none());
        assert!(requeued.confirmed_at.is_none());
        assert!(requeued.gas_limit.is_none());
        assert!(requeued.sent_with_gas.is_none());
    }
}
