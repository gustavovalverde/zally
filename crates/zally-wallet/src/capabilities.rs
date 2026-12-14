//! Wallet capability descriptor.

use std::collections::BTreeSet;

use zally_core::Network;
/// Re-export of [`zally_keys::SealingKind`] so [`WalletCapabilities`] consumers don't have
/// to pull `zally-keys` directly.
pub use zally_keys::SealingKind as SealingCapability;
/// Re-export of [`zally_storage::StorageKind`] so [`WalletCapabilities`] consumers don't
/// have to pull `zally-storage` directly.
pub use zally_storage::StorageKind as StorageCapability;

/// Runtime descriptor of supported wallet features.
///
/// Integrations read this at runtime to feature-detect supported sealing implementations,
/// storage backends, and protocol coverage without pinning a Zally version. New
/// capabilities are additive enum variants under `#[non_exhaustive]`.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub struct WalletCapabilities {
    /// Network the wallet is bound to.
    pub network: Network,
    /// Sealing implementation in use.
    pub sealing: SealingCapability,
    /// Storage backend in use.
    pub storage: StorageCapability,
    /// Protocol features advertised by this wallet build.
    pub features: BTreeSet<Capability>,
}

/// A protocol capability advertised by Zally.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum Capability {
    /// ZIP-311 Draft1 Sapling payment-disclosure export. Reported only with
    /// [`Capability::LocalSpendAuthority`].
    Zip311Draft1SaplingDisclosures,
    /// ZIP-316 Unified Addresses.
    Zip316UnifiedAddresses,
    /// ZIP-302 memo encoding and the memo-on-transparent guard.
    Zip302Memos,
    /// ZIP-320 TEX address recognition at the API boundary.
    Zip320TexAddresses,
    /// ZIP-317 conventional-fee default.
    Zip317ConventionalFee,
    /// `Wallet::sync` is available.
    SyncIncremental,
    /// `SyncDriver` is available for caller-owned continuous sync.
    SyncDriver,
    /// `Wallet::observe` is available.
    EventStream,
    /// `Wallet::send_payment` honours the caller-supplied `zally_core::IdempotencyKey`.
    /// Reported only with [`Capability::LocalSpendAuthority`].
    IdempotentSend,
    /// PCZT v1 and v2 export and import via `zally-pczt`.
    PcztV1AndV2,
    /// `Wallet::metrics_snapshot` returns a typed [`crate::WalletMetrics`].
    MetricsSnapshot,
    /// `Wallet::status_snapshot` returns a typed [`crate::WalletStatus`].
    StatusSnapshot,
    /// The wallet's [`crate::CircuitBreaker`] has tripped open. Subsequent outbound IO
    /// short-circuits with [`crate::WalletError::CircuitBroken`] until the breaker cools
    /// down. Cleared automatically when the breaker re-closes.
    CircuitBroken,
    /// The wallet holds its account's spending key behind its seed sealing, so
    /// `Wallet::send_payment`, `Wallet::shield_transparent_funds`,
    /// `Wallet::sign_pczt`, and `Wallet::export_payment_disclosure` run in process. A wallet
    /// that tracks an imported UFVK lacks it, reports `SealingCapability::NoSeed`, and refuses
    /// those calls with [`crate::WalletError::SpendingKeyUnavailable`]. It can still prove
    /// a PCZT that carries every required Sapling proof-generation key.
    LocalSpendAuthority,
}
