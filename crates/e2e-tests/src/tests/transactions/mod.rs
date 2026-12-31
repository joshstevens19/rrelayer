mod batch;
mod cancel;
mod competition;
mod concurrent;
mod count;
mod gas_bumping;
mod gas_estimation;
mod get;
mod list;
mod nonce_management;
mod nonce_stuck;
mod reorg;
mod replace;
mod send_blob;
mod send_contract_interaction;
mod send_eth;
mod send_eth_legacy;
mod send_random_fails;
mod status;
mod validation;

use crate::tests::registry::{TestDefinition, TestModule};

pub struct TransactionTests;

impl TestModule for TransactionTests {
    fn get_tests() -> Vec<TestDefinition> {
        vec![
            TestDefinition::new("transaction_send_eth", "Send ETH transaction", |runner| {
                Box::pin(runner.transaction_send_eth())
            }),
            TestDefinition::new(
                "transaction_send_eth_legacy",
                "Send ETH transaction legacy",
                |runner| Box::pin(runner.transaction_send_eth_legacy()),
            ),
            TestDefinition::new(
                "transaction_send_contract_interaction",
                "Send contract interaction transaction",
                |runner| Box::pin(runner.transaction_send_contract_interaction()),
            ),
            TestDefinition::new(
                "transaction_send_blob",
                "Send blob transaction (EIP-4844)",
                |runner| Box::pin(runner.transaction_send_blob()),
            ),
            TestDefinition::new("transaction_get", "Get transaction operation", |runner| {
                Box::pin(runner.transaction_get())
            }),
            TestDefinition::new("transaction_list", "List transactions operation", |runner| {
                Box::pin(runner.transaction_list())
            }),
            TestDefinition::new("transaction_replace", "Transaction replace operation", |runner| {
                Box::pin(runner.transaction_replace())
            }),
            TestDefinition::new("transaction_cancel", "Transaction cancel operation", |runner| {
                Box::pin(runner.transaction_cancel())
            }),
            TestDefinition::new(
                "transaction_compete_behind_head",
                "Replace and cancel of transactions behind the inmempool head",
                |runner| Box::pin(runner.transaction_compete_behind_head()),
            ),
            TestDefinition::new(
                "transaction_original_wins_competition",
                "An original mined before its replacement or cancel is MINED",
                |runner| Box::pin(runner.transaction_original_wins_competition()),
            ),
            TestDefinition::new(
                "transaction_failed_replacement_settles_original",
                "A replacement that reverts on chain settles its original",
                |runner| Box::pin(runner.transaction_failed_replacement_settles_original()),
            ),
            TestDefinition::new("transaction_batch", "Batch transaction processing", |runner| {
                Box::pin(runner.transaction_batch())
            }),
            TestDefinition::new(
                "transaction_status_operations",
                "Transaction status operations",
                |runner| Box::pin(runner.transaction_status_operations()),
            ),
            TestDefinition::new(
                "transaction_status_pending",
                "Transaction pending state validation",
                |runner| Box::pin(runner.transaction_status_pending()),
            ),
            TestDefinition::new(
                "transaction_status_inmempool",
                "Transaction inmempool state validation",
                |runner| Box::pin(runner.transaction_status_inmempool()),
            ),
            TestDefinition::new(
                "transaction_status_mined",
                "Transaction mined state validation",
                |runner| Box::pin(runner.transaction_status_mined()),
            ),
            TestDefinition::new(
                "transaction_status_confirmed",
                "Transaction confirmed state validation",
                |runner| Box::pin(runner.transaction_status_confirmed()),
            ),
            TestDefinition::new(
                "transaction_status_failed",
                "Transaction failed state validation",
                |runner| Box::pin(runner.transaction_status_failed()),
            ),
            TestDefinition::new(
                "transaction_status_expired",
                "Transaction expired state validation",
                |runner| Box::pin(runner.transaction_status_expired()),
            ),
            TestDefinition::new(
                "transaction_inflight_counts",
                "Transaction inflight count operations",
                |runner| Box::pin(runner.transaction_inflight_counts()),
            ),
            TestDefinition::new(
                "transaction_pending_and_inmempool_count",
                "Transaction pending and inmempool count",
                |runner| Box::pin(runner.transaction_pending_and_inmempool_count()),
            ),
            TestDefinition::new(
                "transaction_gas_estimation",
                "Transaction gas estimation",
                |runner| Box::pin(runner.transaction_gas_estimation()),
            ),
            TestDefinition::new(
                "transaction_gas_estimation_fails",
                "Transaction gas estimation failure recovery",
                |runner| Box::pin(runner.transaction_gas_estimation_fails()),
            ),
            TestDefinition::new(
                "transaction_gas_price_bumping",
                "Transaction gas price bumping",
                |runner| Box::pin(runner.transaction_gas_price_bumping()),
            ),
            TestDefinition::new(
                "transaction_nonce_management",
                "Transaction nonce management",
                |runner| Box::pin(runner.transaction_nonce_management()),
            ),
            TestDefinition::new(
                "transaction_insufficient_funds_at_send_retries",
                "Send-time insufficient funds retries until topped up (no stranded nonce)",
                |runner| Box::pin(runner.transaction_insufficient_funds_at_send_retries()),
            ),
            TestDefinition::new(
                "transaction_cancel_noop_low_balance_retries",
                "Cancel no-op retries on drained balance (no stranded nonce)",
                |runner| Box::pin(runner.transaction_cancel_noop_low_balance_retries()),
            ),
            TestDefinition::new(
                "transaction_external_nonce_displacement_recovers",
                "External nonce displacement recovers with a fresh nonce (no stranded nonce)",
                |runner| Box::pin(runner.transaction_external_nonce_displacement_recovers()),
            ),
            TestDefinition::new(
                "transaction_onchain_revert_does_not_strand_nonce",
                "On-chain revert resolves FAILED and consumes its nonce (no stranded nonce)",
                |runner| Box::pin(runner.transaction_onchain_revert_does_not_strand_nonce()),
            ),
            TestDefinition::new(
                "transaction_concurrent",
                "Concurrent transaction handling",
                |runner| Box::pin(runner.transaction_concurrent()),
            ),
            TestDefinition::new(
                "transaction_data_validation",
                "Transaction data validation",
                |runner| Box::pin(runner.transaction_data_validation()),
            ),
            TestDefinition::new(
                "transaction_validation_not_enough_funds",
                "Transaction validation - insufficient funds",
                |runner| Box::pin(runner.transaction_validation_not_enough_funds()),
            ),
            TestDefinition::new(
                "transaction_validation_revert_execution",
                "Transaction validation - contract revert",
                |runner| Box::pin(runner.transaction_validation_revert_execution()),
            ),
            TestDefinition::new(
                "transaction_validation_balance_edge_cases",
                "Transaction validation - balance edge cases",
                |runner| Box::pin(runner.transaction_validation_balance_edge_cases()),
            ),
            TestDefinition::new(
                "transaction_reorg_resends_at_same_nonce",
                "A reorged-out confirmed transaction is re-sent at its own nonce",
                |runner| Box::pin(runner.transaction_reorg_resends_at_same_nonce()),
            ),
            TestDefinition::new(
                "send_random_fails",
                "Transaction should not send random when not enabled - send random fails",
                |runner| Box::pin(runner.send_random_fails()),
            ),
        ]
    }
}
