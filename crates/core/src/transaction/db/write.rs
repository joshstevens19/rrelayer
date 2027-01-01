use crate::{
    common_types::EvmAddress,
    gas::{BlobGasPriceResult, GasLimit, GasPriceResult},
    postgres::{PostgresClient, PostgresError},
    relayer::RelayerId,
    shared::{
        common_types::{BlockHash, BlockNumber},
        utils::option_if,
    },
    transaction::types::{
        Transaction, TransactionData, TransactionHash, TransactionId, TransactionNonce,
        TransactionSpeed, TransactionStatus, TransactionValue,
    },
};
use alloy::network::AnyTransactionReceipt;
use serde_json;

const TRANSACTION_TABLES: [&str; 2] = ["relayer.transaction", "relayer.transaction_audit_log"];

#[derive(Debug)]
pub(crate) enum SaveTransactionError {
    /// The INSERT never reached COMMIT, so the row cannot become durable.
    BeforeCommit(PostgresError),
    /// COMMIT was sent and the driver lost the outcome. The row may exist.
    CommitOutcomeUnknown(PostgresError),
}

impl From<PostgresError> for SaveTransactionError {
    fn from(error: PostgresError) -> Self {
        Self::BeforeCommit(error)
    }
}

impl From<tokio_postgres::Error> for SaveTransactionError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::BeforeCommit(error.into())
    }
}

// The two-int advisory-lock namespace is distinct from bigint leadership locks.
// Hash collisions only serialize unrelated admissions; they cannot skip a save.
pub(super) async fn lock_transaction_admission(
    transaction: &tokio_postgres::Transaction<'_>,
    id: &TransactionId,
) -> Result<(), PostgresError> {
    let key = id.to_string();
    transaction
        .query_one("SELECT pg_advisory_xact_lock(1919249505, hashtext($1))", &[&key])
        .await?;
    Ok(())
}

impl PostgresClient {
    pub async fn save_transaction(
        &mut self,
        relayer_id: &RelayerId,
        transaction: &Transaction,
    ) -> Result<(), PostgresError> {
        self.save_transaction_for_admission(relayer_id, transaction, None)
            .await
            .map(|_| ())
            .map_err(|error| match error {
                SaveTransactionError::BeforeCommit(error)
                | SaveTransactionError::CommitOutcomeUnknown(error) => error,
            })
    }

    /// Saves an admission. `ready` is signaled once this transaction holds the
    /// startup barrier; if the caller is already gone, the save is skipped so a
    /// replacement process cannot observe a late commit behind its snapshot.
    /// `Ok(false)` means the save was skipped. `Ok(true)` means it committed.
    pub(crate) async fn save_transaction_for_admission(
        &mut self,
        relayer_id: &RelayerId,
        transaction: &Transaction,
        ready: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<bool, SaveTransactionError> {
        let mut conn = self.pool.get().await.map_err(PostgresError::from)?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;
        // Startup takes the exclusive counterpart before reading durable queues.
        // A disconnected backend may still be finishing COMMIT after the old
        // process has exited; it must settle before the next nonce is restored.
        trans.query_one("SELECT pg_advisory_xact_lock_shared(1919249506, 0)", &[]).await?;
        lock_transaction_admission(&trans, &transaction.id).await?;
        // If the caller disappeared before this worker obtained the durable
        // barrier, do not start saving later behind a replacement process's
        // startup snapshot. Once notified, the held barrier covers cancellation.
        if ready.is_some_and(|ready| ready.send(()).is_err()) {
            return Ok(false);
        }

        let gas_price_ceiling_max_price =
            transaction.gas_price_ceiling.map(|ceiling| ceiling.max_price);
        let gas_price_ceiling_behavior =
            transaction.gas_price_ceiling.map(|ceiling| ceiling.behavior);

        for table_name in TRANSACTION_TABLES.iter() {
            trans.execute(
                format!("
                INSERT INTO {}(id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit, speed, status, expires_at, queued_at, hash, external_id, cancelled_by_transaction_id, gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20);
            ", table_name).as_str(),
                &[&transaction.id,
                    &relayer_id,
                    &transaction.to,
                    &transaction.from,
                    &transaction.nonce,
                    &transaction.chain_id,
                    &transaction.data,
                    &transaction.value,
                    &transaction.blobs,
                    &transaction.gas_limit,
                    &transaction.speed,
                    &transaction.status,
                    &transaction.expires_at,
                    &transaction.queued_at,
                    &transaction.known_transaction_hash,
                    &transaction.external_id,
                    &transaction.cancelled_by_transaction_id,
                    &gas_price_ceiling_max_price,
                    &gas_price_ceiling_behavior,
                    &transaction.gas_price_ceiling_hit
                ],
            )
                .await?;
        }

        trans.commit().await.map_err(|error| {
            SaveTransactionError::CommitOutcomeUnknown(PostgresError::from(error))
        })?;

        Ok(true)
    }

    pub async fn transaction_sent(
        &mut self,
        transaction_id: &TransactionId,
        transaction_hash: &TransactionHash,
        sent_with_gas: &GasPriceResult,
        sent_with_blob_gas: Option<&BlobGasPriceResult>,
        legacy_transaction: bool,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        let max_priority_fee_option =
            option_if(!legacy_transaction, &sent_with_gas.max_priority_fee);
        let max_fee_fee_option = option_if(!legacy_transaction, &sent_with_gas.max_fee);
        let legacy_gas_price = option_if(legacy_transaction, sent_with_gas.legacy_gas_price());

        let sent_with_gas_json =
            serde_json::to_value(sent_with_gas).unwrap_or(serde_json::Value::Null);

        let sent_with_blob_gas_json = sent_with_blob_gas
            .map(|blob_gas| serde_json::to_value(blob_gas).unwrap_or(serde_json::Value::Null));

        trans
            .execute(
                "
                    UPDATE relayer.transaction
                    SET status = $2,
                        hash = $3,
                        sent_max_priority_fee_per_gas = $4,
                        sent_max_fee_per_gas = $5,
                        gas_price = $6,
                        sent_with_gas = $7,
                        sent_with_blob_gas = $8,
                        sent_at = NOW()
                    WHERE id = $1;
                ",
                &[
                    &transaction_id,
                    &TransactionStatus::INMEMPOOL,
                    &transaction_hash,
                    &max_priority_fee_option,
                    &max_fee_fee_option,
                    &legacy_gas_price,
                    &sent_with_gas_json,
                    &sent_with_blob_gas_json,
                ],
            )
            .await?;

        trans
            .execute(
                "
                    INSERT INTO relayer.transaction_audit_log (
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, sent_with_gas, sent_with_blob_gas, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    )
                    SELECT
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, $2, expires_at, queued_at, NOW(), mined_at, confirmed_at,
                        failed_at, failed_reason, $3, $4, $5, $6, $7, $8, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    FROM relayer.transaction
                    WHERE id = $1;
                ",
                &[
                    &transaction_id,
                    &TransactionStatus::INMEMPOOL,
                    &transaction_hash,
                    &max_priority_fee_option,
                    &max_fee_fee_option,
                    &legacy_gas_price,
                    &sent_with_gas_json,
                    &sent_with_blob_gas_json,
                ],
            )
            .await?;

        trans.commit().await?;

        Ok(())
    }

    pub async fn transaction_failed_on_send(
        &self,
        relayer_id: &RelayerId,
        transaction: &Transaction,
        failed_reason: String,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        let gas_price_ceiling_max_price =
            transaction.gas_price_ceiling.map(|ceiling| ceiling.max_price);
        let gas_price_ceiling_behavior =
            transaction.gas_price_ceiling.map(|ceiling| ceiling.behavior);

        for table_name in TRANSACTION_TABLES.iter() {
            trans.execute(
                format!("
                INSERT INTO {}(id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, speed, status, expires_at, queued_at, failed_at, failed_reason, external_id, gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, NOW(), $14, $15, $16, $17, $18);
                ", table_name).as_str(),
                &[
                    &transaction.id,
                    &relayer_id,
                    &transaction.to,
                    &transaction.from,
                    &transaction.nonce,
                    &transaction.chain_id,
                    &transaction.data,
                    &transaction.value,
                    &transaction.blobs,
                    &transaction.speed,
                    &transaction.status,
                    &transaction.expires_at,
                    &transaction.queued_at,
                    &failed_reason.chars().take(2000).collect::<String>(),
                    &transaction.external_id,
                    &gas_price_ceiling_max_price,
                    &gas_price_ceiling_behavior,
                    &transaction.gas_price_ceiling_hit,
                ],
            )
                .await
                .map_err(PostgresError::PgError)?;
        }

        trans.commit().await.map_err(PostgresError::PgError)?;

        Ok(())
    }

    pub async fn update_transaction_noop(
        &mut self,
        transaction_id: &TransactionId,
        to: &EvmAddress,
        speed: &TransactionSpeed,
        gas_limit: &GasLimit,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        trans
            .execute(
                "
                    UPDATE relayer.transaction
                    SET \"to\" = $2,
                        value = $3,
                        data = $4,
                        blobs = NULL,
                        gas_limit = $5,
                        speed = $6,
                        gas_price_ceiling = NULL,
                        gas_price_ceiling_behavior = NULL
                    WHERE id = $1;
                ",
                &[
                    &transaction_id,
                    &to,
                    &TransactionValue::zero(),
                    &TransactionData::empty(),
                    gas_limit,
                    speed,
                ],
            )
            .await
            .map_err(PostgresError::PgError)?;

        trans
            .execute(
                "
                    INSERT INTO relayer.transaction_audit_log (
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    )
                    SELECT
                        id, relayer_id, $2, \"from\", nonce, chain_id, $4, $3, NULL, $5,
                        $6, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    FROM relayer.transaction
                    WHERE id = $1;
                ",
                &[
                    &transaction_id,
                    &to,
                    &TransactionValue::zero(),
                    &TransactionData::empty(),
                    gas_limit,
                    speed,
                ],
            )
            .await
            .map_err(PostgresError::PgError)?;

        trans.commit().await.map_err(PostgresError::PgError)?;

        Ok(())
    }

    pub async fn update_transaction_failed(
        &mut self,
        transaction_id: &TransactionId,
        reason: &str,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        let truncated_reason = reason.chars().take(2000).collect::<String>();

        trans
            .execute(
                "
                    UPDATE relayer.transaction
                    SET status = $2,
                        failed_at = NOW(),
                        failed_reason = $3
                    WHERE id = $1;
                ",
                &[&transaction_id, &TransactionStatus::FAILED, &truncated_reason],
            )
            .await?;

        trans
            .execute(
                "
                    INSERT INTO relayer.transaction_audit_log (
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    )
                    SELECT
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, $2, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        NOW(), $3, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    FROM relayer.transaction
                    WHERE id = $1;
                ",
                &[
                    &transaction_id,
                    &TransactionStatus::FAILED,
                    &truncated_reason,
                ],
            )
            .await?;

        trans.commit().await?;

        Ok(())
    }

    pub async fn transaction_mined(
        &mut self,
        transaction: &Transaction,
        transaction_receipt: &AnyTransactionReceipt,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        let gas_used = GasLimit::from(transaction_receipt.gas_used);
        let block_hash = transaction_receipt.block_hash.map(BlockHash::new);
        let block_number = transaction_receipt.block_number.map(BlockNumber::new);
        let hash = TransactionHash::new(transaction_receipt.transaction_hash);

        trans
            .execute(
                "
                UPDATE relayer.transaction
                SET status = $2,
                    \"to\" = $3,
                    \"from\" = $4,
                    value = $5,
                    data = $6,
                    nonce = $7,
                    chain_id = $8,
                    gas_limit = $9,
                    block_hash = $10,
                    block_number = $11,
                    speed = $12,
                    hash = $13,
                    sent_max_fee_per_gas = $14,
                    sent_max_priority_fee_per_gas = $15,
                    external_id = $16,
                    cancelled_by_transaction_id = $17,
                    mined_at = NOW()
                WHERE id = $1;
            ",
                &[
                    &transaction.id,
                    &TransactionStatus::MINED,
                    &transaction.to,
                    &transaction.from,
                    &transaction.value,
                    &transaction.data,
                    &transaction.nonce,
                    &transaction.chain_id,
                    &gas_used,
                    &block_hash,
                    &block_number,
                    &transaction.speed,
                    &hash,
                    &transaction.sent_with_max_fee_per_gas,
                    &transaction.sent_with_max_priority_fee_per_gas,
                    &transaction.external_id,
                    &transaction.cancelled_by_transaction_id,
                ],
            )
            .await?;

        trans
            .execute(
                "
                INSERT INTO relayer.transaction_audit_log (
                    id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                    speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                    failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                    sent_max_fee_per_gas, gas_price, block_hash, block_number, external_id,
                    gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                )
                SELECT
                    $1, relayer_id, $3, $4, $7, $8, $6, $5, blobs, $9,
                    $12, $2, expires_at, queued_at, sent_at, NOW(), confirmed_at,
                    failed_at, failed_reason, $13, $15, $14, gas_price, $10, $11, $16,
                    gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                FROM relayer.transaction
                WHERE id = $1;
            ",
                &[
                    &transaction.id,
                    &TransactionStatus::MINED,
                    &transaction.to,
                    &transaction.from,
                    &transaction.value,
                    &transaction.data,
                    &transaction.nonce,
                    &transaction.chain_id,
                    &gas_used,
                    &block_hash,
                    &block_number,
                    &transaction.speed,
                    &transaction.known_transaction_hash,
                    &transaction.sent_with_max_fee_per_gas,
                    &transaction.sent_with_max_priority_fee_per_gas,
                    &transaction.external_id,
                ],
            )
            .await?;

        trans.commit().await?;
        Ok(())
    }

    /// Records the block a FAILED or EXPIRED transaction used its nonce in (a
    /// revert, or the no-op that closed it out). The reorg repair needs it to
    /// tell such a transaction from one that never reached the chain, and to
    /// know when that block is gone.
    pub async fn transaction_record_inclusion_block(
        &mut self,
        transaction_id: &TransactionId,
        transaction_receipt: &AnyTransactionReceipt,
    ) -> Result<(), PostgresError> {
        let block_hash = transaction_receipt.block_hash.map(BlockHash::new);
        let block_number = transaction_receipt.block_number.map(BlockNumber::new);

        self.execute(
            "
                UPDATE relayer.transaction
                SET block_hash = $2,
                    block_number = $3
                WHERE id = $1;
            ",
            &[&transaction_id, &block_hash, &block_number],
        )
        .await?;

        Ok(())
    }

    /// Puts a transaction the chain reorged out back to PENDING at its own nonce.
    /// Every broadcast and inclusion field is cleared so the next send is treated
    /// as a first send; the hash stays so the receipt check can still find an
    /// earlier inclusion. The audit log records the requeue.
    ///
    /// `fill_with_noop` is for a transaction that was FAILED or EXPIRED: its
    /// nonce has to be used again but its payload must not run, so the row
    /// becomes the same-nonce no-op in the same database transaction. The failure
    /// reason and expiry stay, so the no-op resolves to the status it had.
    pub async fn transaction_requeued_after_reorg(
        &mut self,
        transaction_id: &TransactionId,
        fill_with_noop: bool,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        if fill_with_noop {
            trans
                .execute(
                    "
                        UPDATE relayer.transaction
                        SET \"to\" = \"from\",
                            value = $2,
                            data = $3,
                            blobs = NULL,
                            speed = $4,
                            gas_price_ceiling = NULL,
                            gas_price_ceiling_behavior = NULL
                        WHERE id = $1;
                    ",
                    &[
                        &transaction_id,
                        &TransactionValue::zero(),
                        &TransactionData::empty(),
                        &TransactionSpeed::FAST,
                    ],
                )
                .await?;
        }

        trans
            .execute(
                "
                    UPDATE relayer.transaction
                    SET status = $2,
                        sent_at = NULL,
                        mined_at = NULL,
                        confirmed_at = NULL,
                        block_hash = NULL,
                        block_number = NULL,
                        gas_limit = NULL,
                        sent_max_priority_fee_per_gas = NULL,
                        sent_max_fee_per_gas = NULL,
                        gas_price = NULL,
                        sent_with_gas = NULL,
                        sent_with_blob_gas = NULL
                    WHERE id = $1;
                ",
                &[&transaction_id, &TransactionStatus::PENDING],
            )
            .await?;

        trans
            .execute(
                "
                    INSERT INTO relayer.transaction_audit_log (
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    )
                    SELECT
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, $2, expires_at, queued_at, NULL, NULL, NULL,
                        failed_at, failed_reason, hash, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    FROM relayer.transaction
                    WHERE id = $1;
                ",
                &[&transaction_id, &TransactionStatus::PENDING],
            )
            .await?;

        trans.commit().await?;

        Ok(())
    }

    /// Marks a transaction DROPPED after a reorg when a different transaction used
    /// its nonce on the canonical chain: the payload did not execute and cannot be
    /// re-sent at that nonce.
    pub async fn transaction_dropped_after_reorg(
        &mut self,
        transaction_id: &TransactionId,
        reason: &str,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        let truncated_reason = reason.chars().take(2000).collect::<String>();

        trans
            .execute(
                "
                    UPDATE relayer.transaction
                    SET status = $2,
                        mined_at = NULL,
                        confirmed_at = NULL,
                        block_hash = NULL,
                        block_number = NULL,
                        failed_at = NOW(),
                        failed_reason = $3
                    WHERE id = $1;
                ",
                &[&transaction_id, &TransactionStatus::DROPPED, &truncated_reason],
            )
            .await?;

        trans
            .execute(
                "
                    INSERT INTO relayer.transaction_audit_log (
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    )
                    SELECT
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, $2, expires_at, queued_at, sent_at, NULL, NULL,
                        NOW(), $3, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    FROM relayer.transaction
                    WHERE id = $1;
                ",
                &[&transaction_id, &TransactionStatus::DROPPED, &truncated_reason],
            )
            .await?;

        trans.commit().await?;

        Ok(())
    }

    pub async fn transaction_confirmed(
        &mut self,
        transaction_id: &TransactionId,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        trans
            .execute(
                "
                    UPDATE relayer.transaction
                    SET status = $2,
                        confirmed_at = NOW()
                    WHERE id = $1;
                ",
                &[&transaction_id, &TransactionStatus::CONFIRMED],
            )
            .await?;

        trans
            .execute(
                "
                    INSERT INTO relayer.transaction_audit_log (
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, block_hash, block_number, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    )
                    SELECT
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, $2, expires_at, queued_at, sent_at, mined_at, NOW(),
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, block_hash, block_number, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    FROM relayer.transaction
                    WHERE id = $1;
                ",
                &[&transaction_id, &TransactionStatus::CONFIRMED],
            )
            .await?;

        trans.commit().await?;

        Ok(())
    }

    pub async fn transaction_update_nonce(
        &mut self,
        transaction_id: &TransactionId,
        nonce: &TransactionNonce,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        trans
            .execute(
                "UPDATE relayer.transaction SET nonce = $2 WHERE id = $1",
                &[&transaction_id, &(nonce.into_inner() as i64)],
            )
            .await?;

        trans
            .execute(
                "
                    INSERT INTO relayer.transaction_audit_log (
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, block_hash, block_number, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    )
                    SELECT
                        id, relayer_id, \"to\", \"from\", $2, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, block_hash, block_number, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    FROM relayer.transaction
                    WHERE id = $1;
                ",
                &[&transaction_id, &(nonce.into_inner() as i64)],
            )
            .await?;

        trans.commit().await?;

        Ok(())
    }

    /// Records the hash of a signed payload whose broadcast outcome is unknown (the
    /// transaction row stays PENDING). Restores the ability to recognise the broadcast
    /// as our own if it mines, even across a restart.
    pub async fn transaction_update_known_hash(
        &mut self,
        transaction_id: &TransactionId,
        transaction_hash: &TransactionHash,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        trans
            .execute(
                "UPDATE relayer.transaction SET hash = $2 WHERE id = $1",
                &[&transaction_id, &transaction_hash],
            )
            .await?;

        trans
            .execute(
                "
                    INSERT INTO relayer.transaction_audit_log (
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, block_hash, block_number, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    )
                    SELECT
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, $2, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, block_hash, block_number, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    FROM relayer.transaction
                    WHERE id = $1;
                ",
                &[&transaction_id, &transaction_hash],
            )
            .await?;

        trans.commit().await?;

        Ok(())
    }

    /// Records that a transaction's gas price ceiling bound a bid (a bump was frozen,
    /// a bid was clamped, or the first bid was refused). The flag is never cleared -
    /// it lets callers distinguish "expired because the ceiling held the price down"
    /// from a plain expiry, even across a restart.
    pub async fn transaction_update_gas_price_ceiling_hit(
        &mut self,
        transaction_id: &TransactionId,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        trans
            .execute(
                "UPDATE relayer.transaction SET gas_price_ceiling_hit = TRUE WHERE id = $1",
                &[&transaction_id],
            )
            .await?;

        trans
            .execute(
                "
                    INSERT INTO relayer.transaction_audit_log (
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, block_hash, block_number, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    )
                    SELECT
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, block_hash, block_number, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    FROM relayer.transaction
                    WHERE id = $1;
                ",
                &[&transaction_id],
            )
            .await?;

        trans.commit().await?;

        Ok(())
    }

    pub async fn transaction_expired(
        &mut self,
        transaction_id: &TransactionId,
    ) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        trans
            .execute(
                "
                UPDATE relayer.transaction
                SET status = $2,
                    expired_at = NOW()
                WHERE id = $1;
                ",
                &[&transaction_id, &TransactionStatus::EXPIRED],
            )
            .await?;

        trans
            .execute(
                "
                    INSERT INTO relayer.transaction_audit_log (
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, block_hash, block_number, expired_at, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    )
                    SELECT
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, $2, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, block_hash, block_number, NOW(), external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    FROM relayer.transaction
                    WHERE id = $1;
                ",
                &[&transaction_id, &TransactionStatus::EXPIRED],
            )
            .await?;

        trans.commit().await?;

        Ok(())
    }

    pub async fn transaction_update(&self, transaction: &Transaction) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn.transaction().await.map_err(PostgresError::PgError)?;

        let sent_with_gas_json = transaction
            .sent_with_gas
            .as_ref()
            .map(|gas| serde_json::to_value(gas).unwrap_or(serde_json::Value::Null));

        let sent_with_blob_gas_json = transaction
            .sent_with_blob_gas
            .as_ref()
            .map(|blob_gas| serde_json::to_value(blob_gas).unwrap_or(serde_json::Value::Null));

        let truncated_failed_reason = transaction
            .failed_reason
            .as_ref()
            .map(|reason| reason.chars().take(2000).collect::<String>());

        let gas_price_ceiling_max_price =
            transaction.gas_price_ceiling.map(|ceiling| ceiling.max_price);
        let gas_price_ceiling_behavior =
            transaction.gas_price_ceiling.map(|ceiling| ceiling.behavior);

        trans
            .execute(
                "
                    UPDATE relayer.transaction
                    SET relayer_id = $2,
                        \"to\" = $3,
                        \"from\" = $4,
                        nonce = $5,
                        chain_id = $6,
                        data = $7,
                        value = $8,
                        speed = $9,
                        status = $10,
                        expires_at = $11,
                        queued_at = $12,
                        sent_at = $13,
                        mined_at = $14,
                        confirmed_at = $15,
                        gas_limit = $16,
                        hash = $17,
                        sent_max_fee_per_gas = $18,
                        sent_max_priority_fee_per_gas = $19,
                        sent_with_gas = $20,
                        sent_with_blob_gas = $21,
                        external_id = $22,
                        cancelled_by_transaction_id = $23,
                        blobs = $24,
                        failed_reason = $25,
                        failed_at = CASE WHEN $25::TEXT IS NULL THEN failed_at ELSE NOW() END,
                        gas_price_ceiling = $26,
                        gas_price_ceiling_behavior = $27,
                        gas_price_ceiling_hit = $28
                    WHERE id = $1
                ",
                &[
                    &transaction.id,
                    &transaction.relayer_id,
                    &transaction.to,
                    &transaction.from,
                    &transaction.nonce,
                    &transaction.chain_id,
                    &transaction.data,
                    &transaction.value,
                    &transaction.speed,
                    &transaction.status,
                    &transaction.expires_at,
                    &transaction.queued_at,
                    &transaction.sent_at,
                    &transaction.mined_at,
                    &transaction.confirmed_at,
                    &transaction.gas_limit,
                    &transaction.known_transaction_hash,
                    &transaction.sent_with_max_fee_per_gas,
                    &transaction.sent_with_max_priority_fee_per_gas,
                    &sent_with_gas_json,
                    &sent_with_blob_gas_json,
                    &transaction.external_id,
                    &transaction.cancelled_by_transaction_id,
                    &transaction.blobs,
                    &truncated_failed_reason,
                    &gas_price_ceiling_max_price,
                    &gas_price_ceiling_behavior,
                    &transaction.gas_price_ceiling_hit,
                ],
            )
            .await
            .map_err(PostgresError::PgError)?;

        trans
            .execute(
                "
                    INSERT INTO relayer.transaction_audit_log (
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, sent_with_gas, sent_with_blob_gas,
                        block_hash, block_number, expired_at, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    )
                    SELECT
                        id, relayer_id, \"to\", \"from\", nonce, chain_id, data, value, blobs, gas_limit,
                        speed, status, expires_at, queued_at, sent_at, mined_at, confirmed_at,
                        failed_at, failed_reason, hash, sent_max_priority_fee_per_gas,
                        sent_max_fee_per_gas, gas_price, sent_with_gas, sent_with_blob_gas,
                        block_hash, block_number, expired_at, external_id,
                        gas_price_ceiling, gas_price_ceiling_behavior, gas_price_ceiling_hit
                    FROM relayer.transaction
                    WHERE id = $1
                ",
                &[&transaction.id],
            )
            .await
            .map_err(PostgresError::PgError)?;

        trans.commit().await.map_err(PostgresError::PgError)?;
        Ok(())
    }
}
