use crate::tests::test_runner::TestRunner;
use anyhow::Context;
use rrelayer::AdminRelayerClient;
use rrelayer_core::transaction::api::{RelayTransactionRequest, TransactionSpeed};
use rrelayer_core::transaction::types::{
    TransactionData, TransactionHash, TransactionId, TransactionStatus,
};
use tracing::info;

impl TestRunner {
    /// Every broadcast transaction can be replaced or cancelled, also while it waits
    /// behind another one: the replacement or cancel takes its nonce, and the payload
    /// it was sent against never executes.
    ///
    /// run single with:
    /// RRELAYER_PROVIDERS="raw" make run-test-debug TEST=transaction_compete_behind_head
    pub async fn transaction_compete_behind_head(&self) -> anyhow::Result<()> {
        info!("Testing replace and cancel of transactions behind the inmempool head...");

        let relayer = self.create_and_fund_relayer("compete-behind-head-relayer").await?;
        let relayer_address = relayer.address().await?;
        let start_nonce = self.anvil_mined_nonce(&relayer_address).await?;

        let (head, _) = self.broadcast(&relayer, "0.1", "test-behind-head-first").await?;
        let (replaced, _) = self.broadcast(&relayer, "0.2", "test-behind-head-replaced").await?;
        let (cancelled, _) = self.broadcast(&relayer, "0.4", "test-behind-head-cancelled").await?;

        let replacement = relayer
            .transaction()
            .replace(
                &replaced,
                &self.competition_request("0.8", "test-behind-head-replacement")?,
                None,
            )
            .await
            .context("Failed to replace a transaction behind the head")?
            .replace_transaction_id
            .context("Replace returned no replacement transaction id")?;
        relayer
            .transaction()
            .cancel(&cancelled, None)
            .await
            .context("Failed to cancel a transaction behind the head")?;

        self.wait_for_status(&head, TransactionStatus::CONFIRMED, true).await?;
        self.wait_for_status(&replacement, TransactionStatus::CONFIRMED, true).await?;
        self.wait_for_status(&replaced, TransactionStatus::REPLACED, true).await?;
        self.wait_for_status(&cancelled, TransactionStatus::CANCELLED, true).await?;

        // A payload that lost and was sent again would have taken a nonce of its own. The
        // balance of the recipient would not tell: earlier tests can still pay it.
        anyhow::ensure!(
            self.anvil_mined_nonce(&relayer_address).await? == start_nonce + 3,
            "Expected only the head, the replacement and the cancel to use a nonce"
        );

        info!("[SUCCESS] Transactions behind the head were replaced and cancelled");
        Ok(())
    }

    /// The block can carry the original although a replacement or cancel was already
    /// broadcast. The original is MINED then, its competitor is DROPPED, and the
    /// competitor's payload is not sent again at another nonce.
    ///
    /// run single with:
    /// RRELAYER_PROVIDERS="raw" make run-test-debug TEST=transaction_original_wins_competition
    pub async fn transaction_original_wins_competition(&self) -> anyhow::Result<()> {
        info!("Testing originals mined before their replacement or cancel...");

        let relayer = self.create_and_fund_relayer("original-wins-relayer").await?;
        let relayer_address = relayer.address().await?;
        let start_nonce = self.anvil_mined_nonce(&relayer_address).await?;

        let (replaced, hash) =
            self.broadcast(&relayer, "0.1", "test-original-wins-replaced").await?;
        let raw_original = self.raw_transaction(&hash).await?;
        let replacement = relayer
            .transaction()
            .replace(
                &replaced,
                &self.competition_request("0.4", "test-original-wins-replacement")?,
                None,
            )
            .await
            .context("Failed to replace the transaction")?;
        self.mine_instead_of(
            &replacement.replace_transaction_hash.context("Replace returned no hash")?,
            &raw_original,
        )
        .await?;
        self.wait_for_status(&replaced, TransactionStatus::CONFIRMED, true).await?;
        self.wait_for_status(
            &replacement.replace_transaction_id.context("Replace returned no id")?,
            TransactionStatus::DROPPED,
            true,
        )
        .await?;

        let (cancelled, hash) =
            self.broadcast(&relayer, "0.2", "test-original-wins-cancelled").await?;
        let raw_original = self.raw_transaction(&hash).await?;
        let cancel = relayer
            .transaction()
            .cancel(&cancelled, None)
            .await
            .context("Failed to cancel the transaction")?
            .cancel_transaction_id
            .context("Cancel returned no cancel transaction id")?;
        let cancel_hash = self
            .relayer_client
            .get_transaction_status(&cancel)
            .await?
            .hash
            .context("The cancel transaction has no hash")?;
        self.mine_instead_of(&cancel_hash, &raw_original).await?;
        self.wait_for_status(&cancelled, TransactionStatus::CONFIRMED, true).await?;
        self.wait_for_status(&cancel, TransactionStatus::DROPPED, true).await?;

        anyhow::ensure!(
            self.anvil_mined_nonce(&relayer_address).await? == start_nonce + 2,
            "Expected only the two originals to use a nonce"
        );

        info!("[SUCCESS] Originals mined first settled the competition");
        Ok(())
    }

    /// A replacement that reverts on chain still used the nonce, so the original it
    /// replaced can no longer execute and has to be settled too.
    ///
    /// run single with:
    /// RRELAYER_PROVIDERS="raw" make run-test-debug TEST=transaction_failed_replacement_settles_original
    pub async fn transaction_failed_replacement_settles_original(&self) -> anyhow::Result<()> {
        info!("Testing the original of a replacement that reverts on chain...");

        let relayer = self.create_and_fund_relayer("failed-replacement-relayer").await?;
        let recipient = self.config.anvil_accounts[1];

        let (replaced, _) =
            self.broadcast(&relayer, "0.1", "test-failed-replacement-original").await?;
        let replacement = relayer
            .transaction()
            .replace(&replaced, &self.competition_request("0.2", "test-failed-replacement")?, None)
            .await
            .context("Failed to replace the transaction")?
            .replace_transaction_id
            .context("Replace returned no replacement transaction id")?;

        // The recipient has no code when the replacement is broadcast, and reverts every
        // call by the time it is mined.
        self.anvil_set_code(&recipient, "0x60006000fd").await?;
        let settled = async {
            self.wait_for_status(&replacement, TransactionStatus::FAILED, true).await?;
            self.wait_for_status(&replaced, TransactionStatus::REPLACED, true).await
        }
        .await;
        // Later tests pay this account; do not leave it reverting.
        self.anvil_set_code(&recipient, "0x").await?;
        settled?;

        info!("[SUCCESS] The original of a reverted replacement was settled");
        Ok(())
    }

    fn competition_request(
        &self,
        value: &str,
        external_id: &str,
    ) -> anyhow::Result<RelayTransactionRequest> {
        Ok(RelayTransactionRequest {
            // The config allowlists it for the first relayer of a run
            to: self.config.anvil_accounts[1],
            value: alloy::primitives::utils::parse_ether(value)?.into(),
            data: TransactionData::empty(),
            speed: Some(TransactionSpeed::FAST),
            external_id: Some(external_id.to_string()),
            blobs: None,
            gas_price_ceiling: None,
            expires_in_seconds: None,
        })
    }

    /// Sends a transaction and waits until it is broadcast, without mining it. The hash
    /// is the one it was broadcast under.
    async fn broadcast(
        &self,
        relayer: &AdminRelayerClient,
        value: &str,
        external_id: &str,
    ) -> anyhow::Result<(TransactionId, TransactionHash)> {
        let id = relayer
            .transaction()
            .send(&self.competition_request(value, external_id)?, None)
            .await
            .with_context(|| format!("Failed to send {external_id}"))?
            .id;
        self.wait_for_status(&id, TransactionStatus::INMEMPOOL, false).await?;
        let hash = self
            .relayer_client
            .get_transaction_status(&id)
            .await?
            .hash
            .with_context(|| format!("{external_id} was broadcast without a hash"))?;

        Ok((id, hash))
    }

    async fn raw_transaction(&self, hash: &TransactionHash) -> anyhow::Result<serde_json::Value> {
        self.anvil_request("eth_getRawTransactionByHash", serde_json::json!([hash])).await
    }

    /// Mines a block with the original in place of its `competitor`, as a block builder
    /// that only knew the original would.
    async fn mine_instead_of(
        &self,
        competitor: &TransactionHash,
        raw_original: &serde_json::Value,
    ) -> anyhow::Result<()> {
        self.anvil_request("anvil_dropTransaction", serde_json::json!([competitor])).await?;
        self.anvil_request("eth_sendRawTransaction", serde_json::json!([raw_original])).await?;
        self.mine_and_wait().await
    }
}
