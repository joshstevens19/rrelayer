pub trait ProcessResultSuccess {
    fn success_type() -> Self;
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessResult<T> {
    pub status: T,
    pub process_again_after: u64,
}

impl<T> ProcessResult<T> {
    pub fn other(status: T, process_again_after: Option<&u64>) -> Self {
        Self { status, process_again_after: *process_again_after.unwrap_or(&10) }
    }
}

impl<T: ProcessResultSuccess> ProcessResult<T> {
    pub fn success() -> Self {
        Self {
            status: T::success_type(),
            // wait a little but of time to not overload the queue processing
            process_again_after: 10,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProcessPendingStatus {
    Success,
    RelayerPaused,
    NoPendingTransactions,
    GasPriceTooHigh,
    GasCalculationUnavailable,
    NonceSynchronized,
    /// The send attempt failed with a condition that is transient or operator-fixable
    /// (insufficient funds, RPC outage, signer outage). The transaction keeps its
    /// reserved nonce and stays at the head of the pending queue: dropping it would
    /// permanently strand the nonce and wedge every transaction queued behind it.
    SendRetrying,
    /// The node permanently rejected the payload (would revert, intrinsic gas too low,
    /// over the block gas cap). The transaction was marked failed and converted in
    /// place to a same-nonce no-op so its reserved nonce is still consumed on-chain.
    ClosedOutWithNoop,
    /// The transaction's per-transaction gas price ceiling (freeze behavior) refused
    /// the first bid because the market is above the ceiling. The transaction keeps
    /// its reserved nonce and is re-checked every block until the market drops below
    /// the ceiling or the transaction expires through the normal no-op machinery.
    GasPriceCeilingReached,
    /// A reorg re-send hit 'nonce too low' and none of its own hashes is on the
    /// chain: another transaction used the nonce, so it was marked dropped
    /// instead of moving to a fresh nonce.
    DroppedAfterReorg,
}

impl ProcessResultSuccess for ProcessPendingStatus {
    fn success_type() -> Self {
        ProcessPendingStatus::Success
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProcessInmempoolStatus {
    Success,
    StillInmempool,
    NoInmempoolTransactions,
    GasIncreased,
    NonceSynchronized,
    /// A broadcast reorg re-send hit 'nonce too low' and none of its own hashes
    /// is on the chain: another transaction used the nonce, so it was marked
    /// dropped instead of moving to a fresh nonce.
    DroppedAfterReorg,
}

impl ProcessResultSuccess for ProcessInmempoolStatus {
    fn success_type() -> Self {
        ProcessInmempoolStatus::Success
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProcessMinedStatus {
    Success,
    NotConfirmedYet,
    NoMinedTransactions,
    /// The receipt disappeared and the nonce is free again: the transaction went
    /// back to the pending queue to be re-sent at the same nonce.
    RequeuedAfterReorg,
    /// The receipt disappeared and another transaction used the nonce.
    DroppedAfterReorg,
    /// A reorg carried the transaction into another block where it reverted.
    FailedAfterReorg,
}

impl ProcessResultSuccess for ProcessMinedStatus {
    fn success_type() -> Self {
        ProcessMinedStatus::Success
    }
}
