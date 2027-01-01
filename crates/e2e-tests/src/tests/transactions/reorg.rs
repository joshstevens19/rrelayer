use crate::tests::test_runner::TestRunner;
use alloy::primitives::U256;
use anyhow::Context;
use rrelayer_core::common_types::EvmAddress;
use rrelayer_core::transaction::api::{RelayTransactionRequest, TransactionSpeed};
use rrelayer_core::transaction::types::{
    Transaction, TransactionData, TransactionId, TransactionStatus,
};
use std::str::FromStr;
use std::time::Duration;
use tracing::info;

impl TestRunner {
    /// A confirmed transaction whose block is reorged out must be sent again at its
    /// own nonce, and it must execute exactly once. Without that the chain's nonce
    /// stays below the relayer's and every later transaction waits behind the gap.
    ///
    /// Three reorgs are covered: one while the queue is idle, one with a later
    /// transaction already broadcast and waiting behind the gap, and one that
    /// removes a transaction which reverted on chain. That one used its nonce
    /// too, so the nonce is filled again, but the payload must not get a second
    /// run: the caller was already told it failed.
    ///
    /// run single with:
    /// RRELAYER_PROVIDERS="raw" make run-test-debug TEST=transaction_reorg_resends_at_same_nonce
    pub async fn transaction_reorg_resends_at_same_nonce(&self) -> anyhow::Result<()> {
        info!("Testing a reorged-out transaction is re-sent at its own nonce...");

        let relayer = self.create_and_fund_relayer("reorg-resend-relayer").await?;
        let relayer_address = relayer.address().await?;
        let recipient = self.config.anvil_accounts[1];
        let value: U256 = alloy::primitives::utils::parse_ether("0.5")?;

        let request = |external_id: &str| RelayTransactionRequest {
            to: recipient,
            value: value.into(),
            data: TransactionData::empty(),
            speed: Some(TransactionSpeed::FAST),
            external_id: Some(external_id.to_string()),
            blobs: None,
            gas_price_ceiling: None,
            expires_in_seconds: None,
        };

        let start_nonce = self.anvil_mined_nonce(&relayer_address).await?;
        let start_balance = self.anvil_balance(&recipient).await?;

        // 1. reorg with an idle queue
        let snapshot = self.anvil_snapshot().await?;
        let first = relayer
            .transaction()
            .send(&request("test-reorg-idle"), None)
            .await
            .context("Failed to queue the first transaction")?;
        self.wait_until_confirmed_on_chain(&relayer_address, start_nonce + 1, &[first.id])
            .await
            .context("First transaction did not confirm")?;
        anyhow::ensure!(
            self.anvil_balance(&recipient).await? == start_balance + value,
            "Test setup broken: the first transfer did not land"
        );

        self.anvil_revert(&snapshot).await?;
        anyhow::ensure!(
            self.anvil_mined_nonce(&relayer_address).await? == start_nonce
                && self.anvil_balance(&recipient).await? == start_balance,
            "Test setup broken: the reorg did not remove the first transaction"
        );

        let resent = self
            .wait_until_confirmed_on_chain(&relayer_address, start_nonce + 1, &[first.id])
            .await
            .context("The reorged-out transaction was not re-sent")?;
        anyhow::ensure!(
            resent[0].nonce.into_inner() == start_nonce,
            "The re-send moved to nonce {} instead of staying at {}",
            resent[0].nonce.into_inner(),
            start_nonce
        );
        anyhow::ensure!(
            self.anvil_balance(&recipient).await? == start_balance + value,
            "The reorged-out transfer must land exactly once"
        );

        // 2. reorg with a later transaction already broadcast behind the gap
        let snapshot = self.anvil_snapshot().await?;
        let second = relayer
            .transaction()
            .send(&request("test-reorg-busy-lost"), None)
            .await
            .context("Failed to queue the second transaction")?;
        self.wait_until_confirmed_on_chain(&relayer_address, start_nonce + 2, &[second.id])
            .await
            .context("Second transaction did not confirm")?;

        self.anvil_revert(&snapshot).await?;
        anyhow::ensure!(
            self.anvil_mined_nonce(&relayer_address).await? == start_nonce + 1,
            "Test setup broken: the reorg did not remove the second transaction"
        );

        // Takes the next nonce and is broadcast while the one below it is missing.
        let third = relayer
            .transaction()
            .send(&request("test-reorg-busy-behind"), None)
            .await
            .context("Failed to queue the third transaction")?;

        let settled = self
            .wait_until_confirmed_on_chain(
                &relayer_address,
                start_nonce + 3,
                &[second.id, third.id],
            )
            .await
            .context("The queue did not recover from the reorg")?;
        anyhow::ensure!(
            settled[0].nonce.into_inner() == start_nonce + 1,
            "The re-send moved to nonce {} instead of staying at {}",
            settled[0].nonce.into_inner(),
            start_nonce + 1
        );
        anyhow::ensure!(
            settled[1].nonce.into_inner() == start_nonce + 2,
            "The transaction behind the gap landed at nonce {} instead of {}",
            settled[1].nonce.into_inner(),
            start_nonce + 2
        );
        anyhow::ensure!(
            self.anvil_balance(&recipient).await? == start_balance + value * U256::from(3),
            "Each of the three transfers must land exactly once"
        );

        // 3. reorg of a transaction that reverted on chain
        // The recipient again: the config allowlists it for the first relayer of a
        // run. It carries no value this time, so the balance check still counts
        // only the transfers.
        let revert_target = recipient;
        let snapshot = self.anvil_snapshot().await?;
        let reverting = relayer
            .transaction()
            .send(
                &RelayTransactionRequest {
                    to: revert_target,
                    value: U256::ZERO.into(),
                    data: TransactionData::from_str("0xdeadbeef")
                        .map_err(|e| anyhow::anyhow!("Invalid calldata: {e}"))?,
                    speed: Some(TransactionSpeed::FAST),
                    external_id: Some("test-reorg-reverted".to_string()),
                    blobs: None,
                    gas_price_ceiling: None,
                    expires_in_seconds: None,
                },
                None,
            )
            .await
            .context("Failed to queue the reverting transaction")?;
        // The target has no code while the relayer estimates and broadcasts, and
        // reverts every call by the time the transaction is mined.
        self.wait_for_status(&reverting.id, TransactionStatus::INMEMPOOL, false)
            .await
            .context("The reverting transaction was not broadcast")?;
        self.anvil_set_code(&revert_target, "0x60006000fd").await?;
        if let Err(error) =
            self.wait_for_status(&reverting.id, TransactionStatus::FAILED, true).await
        {
            // Later tests pay this account; do not leave it reverting.
            self.anvil_set_code(&revert_target, "0x").await?;
            return Err(error.context("The reverting transaction did not fail on chain"));
        }
        anyhow::ensure!(
            self.anvil_mined_nonce(&relayer_address).await? == start_nonce + 4,
            "Test setup broken: the reverted transaction did not use its nonce"
        );

        self.anvil_revert(&snapshot).await?;
        anyhow::ensure!(
            self.anvil_mined_nonce(&relayer_address).await? == start_nonce + 3,
            "Test setup broken: the reorg did not remove the reverted transaction"
        );

        // Takes the next nonce and can only land once the gap below it is filled.
        let fourth = relayer
            .transaction()
            .send(&request("test-reorg-behind-reverted"), None)
            .await
            .context("Failed to queue the fourth transaction")?;
        let settled = self
            .wait_until_confirmed_on_chain(&relayer_address, start_nonce + 5, &[fourth.id])
            .await
            .context("The queue did not recover from the reorg of a reverted transaction")?;
        anyhow::ensure!(
            settled[0].nonce.into_inner() == start_nonce + 4,
            "The transaction behind the reverted one landed at nonce {} instead of {}",
            settled[0].nonce.into_inner(),
            start_nonce + 4
        );

        // The target has no code again after the reorg, so the payload would
        // succeed if it were sent a second time. It must stay failed, with its
        // nonce used by a no-op.
        let reverted = self
            .relayer_client
            .get_transaction(&reverting.id)
            .await
            .context("Could not get the reverted transaction")?;
        anyhow::ensure!(
            reverted.status == TransactionStatus::FAILED,
            "The reverted transaction ended as {} after the reorg instead of staying FAILED",
            reverted.status
        );
        anyhow::ensure!(
            reverted.nonce.into_inner() == start_nonce + 3,
            "The reverted transaction moved to nonce {} instead of staying at {}",
            reverted.nonce.into_inner(),
            start_nonce + 3
        );
        anyhow::ensure!(
            reverted.to == relayer_address,
            "The reverted transaction's nonce was filled by a call to {} instead of a no-op",
            reverted.to
        );
        anyhow::ensure!(
            self.anvil_balance(&recipient).await? == start_balance + value * U256::from(4),
            "Each of the four transfers must land exactly once"
        );

        info!("[SUCCESS] Reorged-out transactions were re-sent at their own nonce, exactly once");
        Ok(())
    }

    /// Polls until the transaction reaches `wanted`, mining a block between polls
    /// when `mine` is set.
    pub(super) async fn wait_for_status(
        &self,
        transaction_id: &TransactionId,
        wanted: TransactionStatus,
        mine: bool,
    ) -> anyhow::Result<()> {
        let timeout = Duration::from_secs(self.config.test_timeout_seconds);
        let start = tokio::time::Instant::now();

        loop {
            let status = self.relayer_client.get_transaction_status(transaction_id).await?.status;
            if status == wanted {
                return Ok(());
            }
            anyhow::ensure!(
                start.elapsed() <= timeout,
                "Timed out waiting for transaction {} to be {} (it is {})",
                transaction_id,
                wanted,
                status
            );
            if mine {
                self.mine_and_wait().await?;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Mines blocks until the relayer's mined nonce is `mined_nonce` and every
    /// transaction is CONFIRMED with a receipt the chain still serves. A
    /// transaction the relayer recorded as confirmed before a reorg has no receipt
    /// until it is sent again, so the status alone is not enough.
    async fn wait_until_confirmed_on_chain(
        &self,
        relayer_address: &EvmAddress,
        mined_nonce: u64,
        transaction_ids: &[TransactionId],
    ) -> anyhow::Result<Vec<Transaction>> {
        let timeout = Duration::from_secs(self.config.test_timeout_seconds);
        let start = tokio::time::Instant::now();

        loop {
            anyhow::ensure!(
                start.elapsed() <= timeout,
                "Timed out waiting for {:?} to confirm on chain",
                transaction_ids
            );

            let mut confirmed = Vec::new();
            for transaction_id in transaction_ids {
                let status = self.relayer_client.get_transaction_status(transaction_id).await?;
                anyhow::ensure!(
                    !matches!(
                        status.status,
                        TransactionStatus::FAILED
                            | TransactionStatus::DROPPED
                            | TransactionStatus::EXPIRED
                            | TransactionStatus::CANCELLED
                            | TransactionStatus::REPLACED
                    ),
                    "Transaction {} ended as {}",
                    transaction_id,
                    status.status
                );
                if status.status == TransactionStatus::CONFIRMED && status.receipt.is_some() {
                    confirmed.push(
                        self.relayer_client
                            .get_transaction(transaction_id)
                            .await
                            .context("Could not get the transaction")?,
                    );
                }
            }

            if confirmed.len() == transaction_ids.len()
                && self.anvil_mined_nonce(relayer_address).await? == mined_nonce
            {
                return Ok(confirmed);
            }

            self.mine_and_wait().await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn anvil_snapshot(&self) -> anyhow::Result<serde_json::Value> {
        self.anvil_request("evm_snapshot", serde_json::json!([])).await
    }

    /// Rewinds the chain to `snapshot`: every block mined since is gone, the way a
    /// reorg that does not carry the transactions over leaves it.
    async fn anvil_revert(&self, snapshot: &serde_json::Value) -> anyhow::Result<()> {
        let reverted = self.anvil_request("evm_revert", serde_json::json!([snapshot])).await?;
        anyhow::ensure!(reverted == serde_json::json!(true), "evm_revert returned {reverted}");
        info!("[REORG] Reverted the chain to snapshot {}", snapshot);
        Ok(())
    }

    pub(super) async fn anvil_set_code(
        &self,
        address: &EvmAddress,
        code: &str,
    ) -> anyhow::Result<()> {
        self.anvil_request("anvil_setCode", serde_json::json!([address.into_address(), code]))
            .await?;
        Ok(())
    }

    pub(super) async fn anvil_mined_nonce(&self, address: &EvmAddress) -> anyhow::Result<u64> {
        let nonce = self
            .anvil_request(
                "eth_getTransactionCount",
                serde_json::json!([address.into_address(), "latest"]),
            )
            .await?;
        parse_quantity(&nonce).map(|nonce| nonce.to::<u64>())
    }

    async fn anvil_balance(&self, address: &EvmAddress) -> anyhow::Result<U256> {
        let balance = self
            .anvil_request("eth_getBalance", serde_json::json!([address.into_address(), "latest"]))
            .await?;
        parse_quantity(&balance)
    }
}

fn parse_quantity(value: &serde_json::Value) -> anyhow::Result<U256> {
    let hex = value.as_str().with_context(|| format!("Expected a hex quantity, got {value}"))?;
    U256::from_str_radix(hex.trim_start_matches("0x"), 16)
        .with_context(|| format!("Invalid hex quantity {hex}"))
}
