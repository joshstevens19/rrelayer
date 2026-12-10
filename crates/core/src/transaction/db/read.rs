use super::builders::build_transaction_from_transaction_view;
use crate::{
    postgres::{PostgresClient, PostgresError},
    relayer::RelayerId,
    shared::common_types::{PagingContext, PagingResult},
    transaction::types::{
        Transaction, TransactionHash, TransactionId, TransactionNonce, TransactionStatus,
    },
};

impl PostgresClient {
    /// Drain saves from the previous process before taking the startup snapshot.
    /// Like the queues themselves, startup assumes one active process owns the
    /// relayers; this barrier settles old backends, not active-active admission.
    pub(crate) async fn wait_for_transaction_admissions(&self) -> Result<(), PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
            .start()
            .await?;
        trans.query_one("SELECT pg_advisory_xact_lock(1919249506, 0)", &[]).await?;
        trans.commit().await?;
        Ok(())
    }

    /// Settle an admission after a lost COMMIT response. The lock waits for the
    /// original save transaction to commit or roll back before checking its row.
    /// A plain SELECT could observe absence while that COMMIT was still running.
    pub(crate) async fn settle_transaction_admission(
        &self,
        id: &TransactionId,
    ) -> Result<Option<Transaction>, PostgresError> {
        let mut conn = self.pool.get().await?;
        let trans = conn
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
            .start()
            .await?;
        super::write::lock_transaction_admission(&trans, id).await?;
        let row = trans.query_opt("SELECT * FROM relayer.transaction WHERE id = $1", &[id]).await?;
        let result = row.as_ref().map(build_transaction_from_transaction_view);
        trans.commit().await?;
        Ok(result)
    }

    pub async fn get_transaction(
        &self,
        id: &TransactionId,
    ) -> Result<Option<Transaction>, PostgresError> {
        let row = self
            .query_one_or_none(
                "
                    SELECT *
                    FROM relayer.transaction
                    WHERE id = $1;
                ",
                &[id],
            )
            .await?;

        match row {
            None => Ok(None),
            Some(row) => Ok(Some(build_transaction_from_transaction_view(&row))),
        }
    }

    pub async fn get_transactions_for_relayer(
        &self,
        id: &RelayerId,
        paging_context: &PagingContext,
    ) -> Result<PagingResult<Transaction>, PostgresError> {
        let rows = self
            .query(
                "
                    SELECT *
                    FROM relayer.transaction
                    WHERE relayer_id = $1
                    LIMIT $2
                    OFFSET $3;
                ",
                &[&id, &(paging_context.limit as i64), &(paging_context.offset as i64)],
            )
            .await?;

        let results: Vec<Transaction> =
            rows.iter().map(build_transaction_from_transaction_view).collect();

        let result_count = results.len();

        Ok(PagingResult::new(results, paging_context.next(result_count), paging_context.previous()))
    }

    /// Every transaction of a relayer at or above `nonce` that was recorded in a
    /// block, lowest nonce first: MINED and CONFIRMED ones, and FAILED or EXPIRED
    /// ones that used their nonce on chain (a revert, or a no-op that closed the
    /// transaction out), which carry the block they were included in. With
    /// `nonce` set to the chain's mined count these are the transactions the
    /// canonical chain does not carry: the reorg repair's candidates.
    pub async fn get_included_transactions_from_nonce(
        &self,
        id: &RelayerId,
        nonce: &TransactionNonce,
    ) -> Result<Vec<Transaction>, PostgresError> {
        let rows = self
            .query(
                "
                    SELECT *
                    FROM relayer.transaction
                    WHERE relayer_id = $1
                    AND nonce >= $2
                    AND (
                        status = $3 OR status = $4
                        OR ((status = $5 OR status = $6) AND block_number IS NOT NULL)
                    )
                    ORDER BY nonce ASC;
                ",
                &[
                    id,
                    nonce,
                    &TransactionStatus::MINED,
                    &TransactionStatus::CONFIRMED,
                    &TransactionStatus::FAILED,
                    &TransactionStatus::EXPIRED,
                ],
            )
            .await?;

        Ok(rows.iter().map(build_transaction_from_transaction_view).collect())
    }

    /// Whether the audit log shows the transaction was ever recorded as MINED or
    /// CONFIRMED. A PENDING transaction with that history is a reorg re-send and
    /// must never be moved to a fresh nonce.
    pub async fn transaction_was_included(
        &self,
        id: &TransactionId,
    ) -> Result<bool, PostgresError> {
        let row = self
            .query_one_or_none(
                "
                    SELECT 1
                    FROM relayer.transaction_audit_log
                    WHERE id = $1
                    AND (status = $2 OR status = $3)
                    LIMIT 1;
                ",
                &[id, &TransactionStatus::MINED, &TransactionStatus::CONFIRMED],
            )
            .await?;

        Ok(row.is_some())
    }

    /// Every hash this transaction was broadcast or mined under (gas bumps sign
    /// new hashes), from the audit log.
    pub async fn get_transaction_broadcast_hashes(
        &self,
        id: &TransactionId,
    ) -> Result<Vec<TransactionHash>, PostgresError> {
        let rows = self
            .query(
                "
                    SELECT DISTINCT hash
                    FROM relayer.transaction_audit_log
                    WHERE id = $1
                    AND hash IS NOT NULL;
                ",
                &[id],
            )
            .await?;

        Ok(rows.iter().map(|row| row.get::<_, TransactionHash>("hash")).collect())
    }

    pub async fn get_transactions_by_status_for_relayer(
        &self,
        id: &RelayerId,
        status: &TransactionStatus,
        paging_context: &PagingContext,
    ) -> Result<PagingResult<Transaction>, PostgresError> {
        let rows = self
            .query(
                "
                    SELECT *
                    FROM relayer.transaction
                    WHERE relayer_id = $1
                    AND status = $2
                    ORDER BY nonce ASC
                    LIMIT $3
                    OFFSET $4;
                ",
                &[id, status, &(paging_context.limit as i64), &(paging_context.offset as i64)],
            )
            .await?;

        let results: Vec<Transaction> =
            rows.iter().map(build_transaction_from_transaction_view).collect();

        let result_count = results.len();

        Ok(PagingResult::new(results, paging_context.next(result_count), paging_context.previous()))
    }

    pub async fn get_transaction_by_hash(
        &self,
        hash: &TransactionHash,
    ) -> Result<Option<Transaction>, PostgresError> {
        let row = self
            .query_one_or_none(
                "
                    SELECT *
                    FROM relayer.transaction
                    WHERE hash = $1;
                ",
                &[hash],
            )
            .await?;

        match row {
            None => Ok(None),
            Some(row) => Ok(Some(build_transaction_from_transaction_view(&row))),
        }
    }

    pub async fn get_transaction_by_external_id(
        &self,
        external_id: &str,
    ) -> Result<Option<Transaction>, PostgresError> {
        let row = self
            .query_one_or_none(
                "
                    SELECT *
                    FROM relayer.transaction
                    WHERE external_id = $1
                    ORDER BY queued_at DESC
                    LIMIT 1;
                ",
                &[&external_id],
            )
            .await?;

        match row {
            None => Ok(None),
            Some(row) => Ok(Some(build_transaction_from_transaction_view(&row))),
        }
    }

    pub async fn get_transaction_by_relayer_and_external_id(
        &self,
        relayer_id: &RelayerId,
        external_id: &str,
    ) -> Result<Option<Transaction>, PostgresError> {
        let row = self
            .query_one_or_none(
                "
                    SELECT *
                    FROM relayer.transaction
                    WHERE relayer_id = $1
                    AND external_id = $2
                    ORDER BY queued_at DESC
                    LIMIT 1;
                ",
                &[relayer_id, &external_id],
            )
            .await?;

        match row {
            None => Ok(None),
            Some(row) => Ok(Some(build_transaction_from_transaction_view(&row))),
        }
    }
}
