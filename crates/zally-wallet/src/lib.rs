//! Zally operator-facing wallet API.

mod account_balance;
mod capabilities;
mod circuit_breaker;
mod disclosure;
mod error;
mod event;
mod exposed_address;
mod hold;
mod idempotency_key_locks;
mod metrics;
mod options;
mod pczt;
mod pending_broadcast_retirement;
mod pending_receive;
mod pending_transparent_inputs;
mod received_note;
mod reorg;
mod retry;
mod shielded_receive_memo;
mod source_halt;
mod source_reorg_window;
mod spend;
mod status;
mod sync;
mod transaction_history;
mod transparent_utxo_refresh;
mod unmineable_transactions;
mod unspent_note;
mod wallet;

pub use account_balance::AccountBalance;
pub use capabilities::{Capability, SealingCapability, StorageCapability, WalletCapabilities};
pub use circuit_breaker::{CircuitBreaker, CircuitBreakerConfig, CircuitBreakerState};
pub use disclosure::{ExportPaymentDisclosurePlan, PaymentDisclosure};
pub use error::{PaymentRequestRejectionKind, ShieldedSweepRejectionKind, WalletError};
pub use event::{WalletEvent, WalletEventStream};
pub use exposed_address::ExposedAddress;
pub use hold::{Hold, LockedNotesSummary};
pub use metrics::WalletMetrics;
pub use options::WalletOptions;
pub use pending_receive::{
    MempoolTransactionDefect, PendingReceiveRemoval, PendingReceiveStream, PendingReceiveUpdate,
    PendingShieldedReceive,
};
pub use pending_transparent_inputs::{PendingTransparentInput, PendingTransparentInputs};
pub use received_note::ShieldedReceiveRecord;
pub use retry::{HasFailurePosture, RetryPolicy, with_retry};
pub use shielded_receive_memo::ShieldedReceiveMemo;
pub use source_halt::SourceHalt;
pub use spend::{
    BroadcastOutcome, ParsedPayment, PaymentRequest, PaymentRequestProposal, Proposal,
    ProposalPlan, SendOutcome, SendPaymentPlan, SendPaymentRequestPlan, SendShieldedSweepPlan,
    ShieldTransparentPlan, ShieldedSweepPlan, ShieldedSweepQuote, SignedPczt,
};
pub use status::{SyncStatus, WalletStatus};
pub use sync::{
    SyncDriver, SyncDriverOptions, SyncDriverPhase, SyncFault, SyncHandle, SyncObservation,
    SyncOutcome, SyncRecoveryPolicy, SyncRepair, SyncSnapshot, SyncSnapshotStream,
};
pub use transaction_history::{
    TransactionHistoryCursor, TransactionHistoryPage, TransactionHistoryRequest,
};
pub use transparent_utxo_refresh::TransparentUtxoRefreshOutcome;
pub use unspent_note::UnspentShieldedNote;
pub use wallet::{ReserveForDispensePlan, UfvkWalletBuilder, Wallet, WalletBuilder};
pub use zally_storage::{
    AccountKind, ProposalRejectionKind, ShieldedBlockLimit, TransactionHistoryEntry,
};
pub use zcash_payment_disclosure::PaymentDisclosureProfile;
