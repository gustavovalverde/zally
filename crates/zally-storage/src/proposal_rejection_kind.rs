//! Why a proposal or its transaction could not be built.

use zally_core::{BlockHeight, FailurePosture, Zatoshis};

/// Why a proposal or its transaction could not be built.
///
/// Carried by [`crate::StorageError::ProposalRejected`] and by the wallet's
/// `WalletError::ProposalRejected`, so callers can decide what to do next without parsing
/// error text. New kinds may be added as `zcash_client_backend` grows its error vocabulary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ProposalRejectionKind {
    /// The spendable balance does not cover the payment and its fee.
    ///
    /// The wallet reports this kind as `WalletError::InsufficientBalance`.
    ///
    /// Posture: [`FailurePosture::NotRetryable`] until the balance is replenished or more
    /// notes confirm.
    InsufficientFunds {
        /// Value the proposal needed, including the fee.
        required_zat: Zatoshis,
        /// Spendable value the wallet could draw on.
        available_zat: Zatoshis,
    },
    /// A selected input was locked by a concurrent proposal or PCZT before this proposal
    /// could lock it.
    ///
    /// Posture: [`FailurePosture::Retryable`]; a retry selects around the locked input.
    InputsLocked,
    /// The transaction would exceed the size that nodes relay by default, 320,000 bytes
    /// (ZIP 273).
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; send a smaller amount or consolidate notes
    /// first.
    TransactionTooLarge,
    /// The caller supplied a target expiry height for a step that is a ZIP 318 canonical
    /// crossing, whose expiry comes from the ZIP 318 rolling window.
    ///
    /// Posture: [`FailurePosture::NotRetryable`] with the same arguments; retry without a
    /// target expiry height.
    ExpiryConflictsWithCanonicalCrossing {
        /// The expiry height the caller asked for.
        requested_expiry_height: BlockHeight,
    },
    /// A recipient's ZIP 316 Revision 2 address has expired, or expires before the
    /// transaction would.
    ///
    /// Posture: [`FailurePosture::NotRetryable`] with the same arguments. An expired address
    /// needs a current one from the recipient. When the address only expires before the
    /// transaction would, a transaction with an earlier target expiry height passes, but
    /// ZIP 316 warns that choosing that height to fit the address reveals the address's
    /// expiry on chain; asking the recipient for a longer-lived address avoids that.
    RecipientAddressExpired,
    /// After NU6.3, a payment to an Orchard receiver can only be delivered through the
    /// Ironwood pool, which a transaction of the requested version cannot carry.
    ///
    /// Posture: [`FailurePosture::NotRetryable`] with the same arguments.
    OrchardRecipientNeedsIronwood,
    /// librustzcash reported a broken internal contract while selecting inputs or building
    /// a proposal step, such as a selected note it was asked to exclude, or a payment
    /// directed to the Orchard pool after Ironwood activation.
    ///
    /// Posture: [`FailurePosture::RequiresOperator`]; this is a defect, not a balance problem.
    SelectionContractViolated,
    /// A transaction of the proposal carries more shielded components than ZIP 218 allows in
    /// one block once NU7 is active, so no block could include it.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; send a smaller amount so fewer notes are
    /// spent, or first consolidate notes in transactions that each stay within the limits.
    ShieldedLimitExceeded {
        /// The per-block limit the transaction exceeds.
        limit: ShieldedBlockLimit,
        /// The transaction's components counted against that limit, padding included.
        component_count: usize,
    },
    /// Any other rejection; the accompanying reason carries the detail.
    ///
    /// Posture: [`FailurePosture::NotRetryable`].
    Other,
    /// A shielded sweep was refused because the account has active dispense holds.
    ///
    /// A sweep spends every spendable note of its pool, so it would spend value a hold
    /// reserves.
    ///
    /// Posture: [`FailurePosture::NotRetryable`] until every hold of the account is released
    /// or finalized.
    HoldsOutstanding {
        /// Sum of the account's active holds.
        reserved_zat: Zatoshis,
    },
    /// The sweep the wallet can build now pays a different amount or fee than the caller
    /// approved, because notes arrived, confirmed, were spent, or were locked or released
    /// after the quote.
    ///
    /// Posture: [`FailurePosture::NotRetryable`] with the same approval; approve the current
    /// amount and fee, or quote again.
    QuoteChanged {
        /// Amount the recipient would receive now.
        total_zat: Zatoshis,
        /// Fee the transaction would pay now.
        fee_zat: Zatoshis,
    },
    /// The transaction would add value to the Sapling pool, which ZIP 219 forbids once NU8 is
    /// active.
    ///
    /// A payment to a Sapling address must be funded by at least as much value in Sapling
    /// notes. Funds cannot be shielded into the Sapling pool.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; spend from the Sapling pool, or ask the
    /// recipient for an address with an Orchard receiver.
    SaplingDepositForbidden,
    /// The recipient's unified address has no receiver Zally can pay, such as an address whose
    /// only receiver is post-quantum.
    ///
    /// Posture: [`FailurePosture::NotRetryable`]; ask the recipient for an address with an
    /// Orchard receiver.
    RecipientAddressUnsupported,
}

/// A ZIP 218 limit on the shielded components of one block where NU7 is active.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ShieldedBlockLimit {
    /// Orchard actions, at most 330.
    OrchardActions,
    /// Ironwood actions, at most 330, counted apart from Orchard actions.
    IronwoodActions,
    /// Sapling spends and outputs together, at most 300.
    SaplingSpendsAndOutputs,
    /// Orchard actions, Ironwood actions, and Sapling spends and outputs together, at most
    /// 330.
    AllShieldedPools,
}

impl std::fmt::Display for ShieldedBlockLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OrchardActions => "Orchard actions",
            Self::IronwoodActions => "Ironwood actions",
            Self::SaplingSpendsAndOutputs => "Sapling spends and outputs",
            Self::AllShieldedPools => "shielded components across all pools",
        })
    }
}

impl ProposalRejectionKind {
    /// Operator-facing posture describing what the caller may do.
    #[must_use]
    pub const fn posture(self) -> FailurePosture {
        match self {
            Self::InputsLocked => FailurePosture::Retryable,
            Self::SelectionContractViolated => FailurePosture::RequiresOperator,
            Self::InsufficientFunds { .. }
            | Self::TransactionTooLarge
            | Self::ExpiryConflictsWithCanonicalCrossing { .. }
            | Self::RecipientAddressExpired
            | Self::OrchardRecipientNeedsIronwood
            | Self::ShieldedLimitExceeded { .. }
            | Self::SaplingDepositForbidden
            | Self::RecipientAddressUnsupported
            | Self::Other
            | Self::HoldsOutstanding { .. }
            | Self::QuoteChanged { .. } => FailurePosture::NotRetryable,
        }
    }
}
