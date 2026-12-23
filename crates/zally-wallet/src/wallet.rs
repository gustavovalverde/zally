//! Operator-facing wallet handle.

use std::collections::BTreeSet;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::broadcast;
use zally_chain::{ChainSource, ChainSourceError, MempoolSource};
use zally_core::{
    AccountId, BlockHeight, HoldId, IdempotencyKey, Network, TreeStateArtifact, TxId, Zatoshis,
};
use zally_keys::{Mnemonic, SealingError, SeedMaterial, SeedSealing, Ufvk, Uivk};
use zally_storage::{CheckedBirthdayStorage, ProposalRejectionKind, StorageError, WalletStorage};
use zcash_keys::address::UnifiedAddress;

use crate::capabilities::{Capability, SealingCapability, StorageCapability, WalletCapabilities};
use crate::circuit_breaker::{CircuitBreaker, CircuitBreakerState};
use crate::error::WalletError;
use crate::event::{WalletEvent, WalletEventStream};
use crate::hold::{Hold, LockedNotesSummary};
use crate::idempotency_key_locks::IdempotencyKeyLocks;
use crate::options::WalletOptions;
use crate::pending_receive::PendingReceiveStream;
use crate::retry::{RetryPolicy, with_retry};
use crate::source_halt::SourceHalt;
use crate::source_reorg_window::SourceReorgWindowCheck;
use crate::sync::{fetch_prior_chain_state, read_chain_epoch};

const EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Operator-facing wallet handle.
///
/// Cheap to clone; cloning shares the inner sealing and storage handles via `Arc`. All async
/// methods are cancellation-safe. Zally holds one account per wallet; the `AccountId`
/// returned by [`WalletBuilder::create`], [`WalletBuilder::open`], or
/// [`UfvkWalletBuilder::open_or_create_account`] names that single account.
///
/// A wallet opened through [`Wallet::ufvk_builder`] tracks an imported UFVK and holds no
/// spending key. It syncs, reports balances and receives, derives addresses, proposes and
/// extracts PCZTs, and rebuilds like a seeded wallet; every call that needs the spending key
/// fails with [`WalletError::SpendingKeyUnavailable`] before it changes anything.
#[derive(Clone)]
pub struct Wallet {
    pub(crate) inner: Arc<WalletInner>,
}

/// What authorizes the wallet's account, fixed when the wallet opens.
pub(crate) enum WalletAuthority {
    /// The sealed seed the account derives from. Unsealed only by calls that sign.
    SealedSeed(Box<dyn SeedSealing>),
    /// The UFVK the account was imported from. Spending keys stay outside the wallet.
    ImportedUfvk(Box<Ufvk>),
}

pub(crate) struct WalletInner {
    pub(crate) network: Network,
    pub(crate) authority: WalletAuthority,
    pub(crate) storage: Box<dyn WalletStorage>,
    pub(crate) base_capabilities: WalletCapabilities,
    pub(crate) event_tx: broadcast::Sender<WalletEvent>,
    pub(crate) retry_policy: Mutex<RetryPolicy>,
    pub(crate) transparent_utxo_refresh_retry_policy: Mutex<RetryPolicy>,
    pub(crate) circuit_breaker: CircuitBreaker,
    pub(crate) options: WalletOptions,
    pub(crate) idempotency_key_locks: IdempotencyKeyLocks,
    /// Set by the sync driver while the chain source has stopped following the chain.
    pub(crate) source_halt: Mutex<Option<SourceHalt>>,
    /// What the sync driver last established about the chain source's reorg window.
    pub(crate) source_reorg_window: Mutex<SourceReorgWindowCheck>,
    /// Visible tip of the chain source epoch the wallet pinned most recently; `None` until
    /// this process pins one.
    pub(crate) source_visible_tip_height: Mutex<Option<BlockHeight>>,
    /// Pending broadcasts whose unmineable verdict currently waits, reported once each.
    pub(crate) withheld_verdicts: Mutex<std::collections::HashSet<TxId>>,
    /// Paying transactions of sends the scan may have passed without recognizing them mined,
    /// as of the last scan step; `None`, which holds every verdict, until a scan step in this
    /// process stores the carried send steps.
    pub(crate) scan_blind_sends: Mutex<Option<std::collections::HashSet<TxId>>>,
}

impl Wallet {
    /// Starts a builder for a new [`Wallet`].
    ///
    /// The builder collapses the three lifecycle entry points (`create`, `open`,
    /// `open_or_create_account`) into one fluent shape; each terminal method takes only the
    /// fields it actually needs (chain + birthday for the create paths; nothing extra for
    /// open).
    #[must_use]
    pub fn builder<S, St>(network: Network, sealing: S, storage: St) -> WalletBuilder<S, St>
    where
        S: SeedSealing,
        St: WalletStorage,
    {
        WalletBuilder::new(network, sealing, storage)
    }

    /// Starts a builder for a seed-free [`Wallet`] that tracks the account of `ufvk`.
    ///
    /// The wallet holds no seed and no spending key. Pair it with an external signer that
    /// completes the PCZTs it proposes. `ufvk`, the chain source, and the storage must all be
    /// for `network`. Use a separate database on the monitoring host. A full viewing key
    /// reveals account activity and must remain private.
    ///
    /// ```no_run
    /// # use zally_chain::ChainSource;
    /// # use zally_core::{BlockHeight, Network};
    /// # use zally_keys::Ufvk;
    /// # use zally_storage::Sqlite;
    /// # use zally_wallet::{Wallet, WalletError};
    /// # async fn monitor(network: Network, encoded: &str, storage: Sqlite,
    /// #     chain: &dyn ChainSource, birthday: BlockHeight) -> Result<(), WalletError> {
    /// let ufvk = Ufvk::decode(network, encoded)?;
    /// let (wallet, account_id) = Wallet::ufvk_builder(network, ufvk, storage)
    ///     .open_or_create_account(chain, birthday)
    ///     .await?;
    /// wallet.sync(chain).await?;
    /// let receipts = wallet.list_shielded_receives(account_id).await?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn ufvk_builder<St>(network: Network, ufvk: Ufvk, storage: St) -> UfvkWalletBuilder<St>
    where
        St: WalletStorage,
    {
        UfvkWalletBuilder {
            network,
            ufvk,
            storage,
            options: WalletOptions::default(),
        }
    }

    /// Returns the network this wallet is bound to.
    #[must_use]
    pub fn network(&self) -> Network {
        self.inner.network
    }

    /// Returns the open-time options this wallet was constructed with.
    #[must_use]
    pub fn options(&self) -> WalletOptions {
        self.inner.options
    }

    /// Returns the runtime capability descriptor. When the wallet's [`CircuitBreaker`] is
    /// open, the returned `features` set includes [`Capability::CircuitBroken`].
    #[must_use]
    pub fn capabilities(&self) -> WalletCapabilities {
        let mut snapshot = self.inner.base_capabilities.clone();
        if matches!(
            self.inner.circuit_breaker.state(),
            CircuitBreakerState::Open
        ) {
            snapshot.features.insert(Capability::CircuitBroken);
        }
        snapshot
    }

    /// Returns the current circuit breaker state.
    #[must_use]
    pub fn circuit_breaker_state(&self) -> CircuitBreakerState {
        self.inner.circuit_breaker.state()
    }

    /// Returns the current [`RetryPolicy`] that governs outbound IO.
    #[must_use]
    pub fn retry_policy(&self) -> RetryPolicy {
        *self.inner.retry_policy.lock()
    }

    /// Returns the wallet's [`RetryPolicy`] with the backoff zeroed, for transaction
    /// broadcast only.
    ///
    /// Resubmission is idempotent: Zebra dedupes by txid and answers a transaction it is
    /// still verifying as queued, so a failed broadcast attempt retries immediately against
    /// the submitter's own per-call timeout instead of sleeping between attempts. A queued
    /// answer is confirmed separately, under `WalletOptions::queued_broadcast_confirmation_ms`.
    pub(crate) fn broadcast_retry_policy(&self) -> RetryPolicy {
        RetryPolicy {
            initial_backoff_ms: 0,
            max_backoff_ms: 0,
            ..self.retry_policy()
        }
    }

    /// Replaces the wallet's [`RetryPolicy`]. Subsequent outbound calls (chain reads,
    /// submitter calls, sealed-seed reads, storage IO) use the new policy. Existing calls
    /// in flight finish under the prior policy.
    pub fn set_retry_policy(&self, policy: RetryPolicy) {
        *self.inner.retry_policy.lock() = policy;
    }

    /// Returns the [`RetryPolicy`] that bounds one [`Self::refresh_transparent_utxos`] walk.
    ///
    /// Defaults to 8 attempts with backoff from 250 milliseconds doubling to an 8-second
    /// cap, about 24 seconds of backoff in all, so a walk outlasts a brief chain-source
    /// readiness gap. Separate from [`Self::retry_policy`]: the walk resumes where it failed
    /// instead of repeating work, so it can afford a longer ladder than a scan attempt.
    #[must_use]
    pub fn transparent_utxo_refresh_retry_policy(&self) -> RetryPolicy {
        *self.inner.transparent_utxo_refresh_retry_policy.lock()
    }

    /// Replaces the [`RetryPolicy`] that bounds [`Self::refresh_transparent_utxos`]. A walk
    /// already in flight finishes under the prior policy.
    pub fn set_transparent_utxo_refresh_retry_policy(&self, policy: RetryPolicy) {
        *self.inner.transparent_utxo_refresh_retry_policy.lock() = policy;
    }

    /// Rebuilds the wallet's derived chain state at the account birthday from the key that
    /// authorizes the wallet, the sealed seed or the imported UFVK, keeping the payment
    /// ledger.
    ///
    /// The deepest repair rung of the sync driver: wallet chain state is disposable derived
    /// state, so when it can no longer be reconciled with the chain the wallet rebuilds it
    /// from first principles. Reads the birthday before any destructive step, then
    /// recreates the database with a fresh account for the same key and publishes
    /// [`WalletEvent::DerivedStateReset`] so hosts observe the rebuild. Chain state rebuilds
    /// by rescan. The wallet reapplies unexpired PCZT input locks as it rediscovers the
    /// corresponding notes. It also keeps send idempotency records, holds, finalized PCZTs,
    /// pending and reverted broadcasts, and the chain-event cursor.
    ///
    /// The storage layer derives the [`AccountId`] deterministically from the account's
    /// UFVK, so the account id does not change across the rebuild; handles holding the prior
    /// id keep working.
    ///
    /// `requires_operator` when no sealed seed or account exists; `retryable` on transient
    /// I/O.
    ///
    /// With a history anchor above the birthday, call [`Self::scan_pending_birthday`]
    /// on the same source after reset to install and check the frontiers.
    /// Reset checks the network and honors [`Self::retry_policy`] with at most
    /// two attempts to read the proven predecessor. An unanchored reset cannot
    /// discard a pending verification.
    pub async fn reset_to_birthday(&self, chain: &dyn ChainSource) -> Result<(), WalletError> {
        if self.network() != chain.network() {
            return Err(WalletError::NetworkMismatch {
                storage: self.network(),
                requested: chain.network(),
            });
        }
        if chain.history_anchor().is_none() {
            self.require_birthday_complete().await?;
        }
        let birthday = self.inner.storage.account_birthday().await?;
        let account_id = match &self.inner.authority {
            WalletAuthority::SealedSeed(sealing) => {
                let seed = match sealing.unseal_seed().await {
                    Ok(seed) => seed,
                    Err(SealingError::NoSealedSeed) => return Err(WalletError::NoSealedSeed),
                    Err(e) => return Err(WalletError::from(e)),
                };
                let start = fetch_birthday_state(
                    self.inner.storage.as_ref(),
                    chain,
                    birthday,
                    self.retry_policy(),
                )
                .await?;
                match start {
                    BirthdayState::Verified(storage, prior) => {
                        storage
                            .recreate_with_verified_birthday(&seed, prior)
                            .await?
                    }
                    BirthdayState::Ordinary(storage, prior) => {
                        storage.recreate_with_account(&seed, prior).await?
                    }
                }
            }
            WalletAuthority::ImportedUfvk(ufvk) => {
                let prior_chain_state = birthday_chain_state(chain, birthday).await?;
                self.inner
                    .storage
                    .recreate_with_ufvk_account(ufvk, prior_chain_state)
                    .await?
            }
        };
        self.publish_event(WalletEvent::DerivedStateReset { account_id });
        Ok(())
    }

    /// Returns the sealing that holds the account's seed, or refuses `operation` with
    /// [`WalletError::SpendingKeyUnavailable`] when the wallet tracks an imported UFVK.
    ///
    /// Every call that signs, or otherwise needs the spending key, asks here before it
    /// changes anything.
    pub(crate) fn seed_sealing(
        &self,
        operation: &'static str,
    ) -> Result<&dyn SeedSealing, WalletError> {
        match &self.inner.authority {
            WalletAuthority::SealedSeed(sealing) => Ok(sealing.as_ref()),
            WalletAuthority::ImportedUfvk(_) => {
                Err(WalletError::SpendingKeyUnavailable { operation })
            }
        }
    }

    /// Derives, persists, and marks-as-exposed the next available Unified Address for
    /// `account_id` with shielded receivers only. The address can omit Sapling if the
    /// diversifier is invalid for that pool. Check the receivers before advertising support
    /// for a particular pool. The transparent gap limit does not apply.
    ///
    /// `requires_operator` on unknown account. `retryable` on transient I/O.
    pub async fn derive_next_address(
        &self,
        account_id: AccountId,
    ) -> Result<UnifiedAddress, WalletError> {
        self.inner
            .storage
            .derive_next_address(account_id)
            .await
            .map_err(WalletError::from)
    }

    /// Derives a Unified Address with all receivers available to the account.
    ///
    /// For an account with a transparent key, this consumes an unused index in the external
    /// address window. Zally's SQLite default is 20 indices. Some indices cannot produce
    /// every requested receiver, so fewer than 20 addresses may be available. A payment is
    /// settled once it has 100 confirmations, even if its output was later spent. Only a settled
    /// payment to an address issued after the last settled one advances the window.
    ///
    /// Use [`Wallet::derive_next_address`] for shielded addresses without this limit.
    ///
    /// `not_retryable` on gap-limit exhaustion, which is
    /// [`zally_storage::StorageError::TransparentGapLimitReached`] inside
    /// [`WalletError::Storage`]; `requires_operator` on unknown account;
    /// `retryable` on transient I/O.
    pub async fn derive_next_address_with_transparent(
        &self,
        account_id: AccountId,
    ) -> Result<UnifiedAddress, WalletError> {
        self.inner
            .storage
            .derive_next_address_with_transparent(account_id)
            .await
            .map_err(WalletError::from)
    }

    /// Returns every unspent Sapling, Orchard, and Ironwood note owned by `account_id`.
    ///
    /// The wallet uses its persisted visible chain tip (the highest tip reported to it by
    /// [`Wallet::sync`]) to compute the `confirmations` field. Operators that need a fresh
    /// confirmation count should call [`Wallet::sync`] before this method.
    ///
    /// When the wallet has not yet recorded a tip (no prior `sync`), `confirmations` is set
    /// to `0` and `mined_height` carries the note's actual mined height.
    ///
    /// `requires_operator` on unknown account; `retryable` on transient storage I/O.
    pub async fn list_unspent_shielded_notes(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<crate::unspent_note::UnspentShieldedNote>, WalletError> {
        let visible_tip = self
            .inner
            .storage
            .find_visible_tip()
            .await
            .map_err(WalletError::from)?;
        let target = visible_tip.unwrap_or_else(|| BlockHeight::from(0));
        let rows = self
            .inner
            .storage
            .list_unspent_shielded_notes(account_id, target)
            .await
            .map_err(WalletError::from)?;
        Ok(rows
            .into_iter()
            .map(|row| translate_unspent_note(row, visible_tip))
            .collect())
    }

    /// Returns the snapshot of transparent outpoints recorded for wallet-owned broadcasts whose
    /// fate the chain has not settled.
    ///
    /// An entry stays until [`Wallet::sync`] sees its broadcast mined at a settled height, or
    /// judges it unmineable and reports it through
    /// [`WalletEvent::PendingBroadcastUnmineable`]. An entry broadcast longer ago than
    /// [`WalletOptions::pending_broadcast_window_ms`] is flagged
    /// [`is_stale`](crate::PendingTransparentInput::is_stale), never dropped.
    /// librustzcash's lock, persisted-spend, and transaction-expiry state independently
    /// determines whether an outpoint is eligible for selection.
    ///
    /// `requires_operator` on unknown account; `retryable` on transient storage I/O.
    pub async fn get_pending_transparent_inputs(
        &self,
        account_id: AccountId,
    ) -> Result<crate::pending_transparent_inputs::PendingTransparentInputs, WalletError> {
        let stale_before_ms =
            current_unix_ms().saturating_sub(self.inner.options.pending_broadcast_window_ms);
        let rows = self
            .inner
            .storage
            .list_pending_broadcast_inputs(account_id, 0)
            .await
            .map_err(WalletError::from)?;
        let as_of_height = self
            .inner
            .storage
            .find_visible_tip()
            .await
            .map_err(WalletError::from)?;
        let inputs = rows
            .into_iter()
            .map(|row| translate_pending_broadcast_input(row, stale_before_ms))
            .collect();
        Ok(
            crate::pending_transparent_inputs::PendingTransparentInputs {
                network: self.inner.network,
                account_id,
                inputs,
                as_of_height,
            },
        )
    }

    /// Exports the ZIP-316 Unified Full Viewing Key of `account_id`.
    ///
    /// Reads the stored key without unsealing the seed. Share it only with parties allowed
    /// to see received notes, spends, and recoverable outgoing payments. The key cannot
    /// authorize a spend. [`Ufvk::encode`] gives the string form.
    ///
    /// `requires_operator` on unknown account, on a storage backend that cannot read the key,
    /// or when storage returns a key for another network; `retryable` on transient storage
    /// I/O.
    pub async fn export_ufvk(&self, account_id: AccountId) -> Result<Ufvk, WalletError> {
        let ufvk = self
            .inner
            .storage
            .get_account_ufvk(account_id)
            .await
            .map_err(WalletError::from)?;
        if ufvk.network() != self.inner.network {
            return Err(WalletError::NetworkMismatch {
                storage: ufvk.network(),
                requested: self.inner.network,
            });
        }
        Ok(ufvk)
    }

    /// Exports the ZIP-316 Unified Incoming Viewing Key of `account_id`.
    ///
    /// Derived from the stored UFVK without unsealing the seed. The key reveals incoming
    /// payments to external receivers. [`Uivk::encode`] gives the string form.
    ///
    /// Fails as [`Wallet::export_ufvk`] does, and with `not_retryable`
    /// [`WalletError::ViewingKey`] when the derived key has no ZIP-316 encoding.
    pub async fn export_uivk(&self, account_id: AccountId) -> Result<Uivk, WalletError> {
        Ok(self.export_ufvk(account_id).await?.derive_uivk()?)
    }

    /// Observes the shielded payments to `account_id` that `source` holds unmined.
    ///
    /// The first update is a [`Snapshot`](crate::PendingReceiveUpdate::Snapshot) of every
    /// pending receive. Then each transaction that pays the account brings
    /// [`Added`](crate::PendingReceiveUpdate::Added) once, and
    /// [`Removed`](crate::PendingReceiveUpdate::Removed) when the source reports it evicted
    /// or mined. Applying the updates in order keeps the current set. Only outputs to the
    /// account's external receivers count; change and other internal outputs never appear,
    /// and memos are not read into the records.
    ///
    /// The observation is advisory and changes nothing: it records no receive, credits no
    /// balance, and touches no hold, idempotency key, or pending broadcast. Use [`Wallet::sync`] and
    /// the host's confirmation policy before crediting a payment.
    ///
    /// The wallet trial-decrypts each transaction with the account's stored UFVK; the seed
    /// stays sealed. Before decrypting, it checks the transaction's network, that its bytes
    /// hold exactly one transaction, and that they commit to the ID the source reported. A
    /// transaction that fails ends the stream with
    /// [`WalletError::MempoolTransactionUnverified`]. The source is read in pages of at most
    /// 32 transactions, decryption runs on a blocking thread, and the observation keeps only
    /// the account's pending receives in memory.
    ///
    /// Failed reads recover within the wallet's [`RetryPolicy`]: a `retryable` failure reads
    /// the same snapshot page again or resubscribes after the last applied event, and an
    /// expired or unrecognized mempool cursor reads a fresh snapshot, which arrives as another
    /// `Snapshot`. Clean closure after an event resumes from its cursor. A stream that
    /// ends without any events counts as a `retryable` failure. After
    /// `max_attempts` consecutive failures without an applied event, the stream yields the
    /// last error and ends, as it does at once for a failure no recovery fixes. Call this
    /// method again to restart from a fresh snapshot. A quiet mempool whose event stream keeps
    /// dropping also spends the budget.
    ///
    /// Dropping the stream stops the observation. Dropping a pending `next` call keeps the
    /// stream's position, so a caller can poll it under a timeout.
    ///
    /// [`WalletError::NetworkMismatch`] on a foreign source, page, cursor, or event.
    /// `requires_operator` on unknown account, on a storage backend that cannot read the
    /// account's UFVK, or when `source` or storage serve another network; `retryable` on
    /// transient storage I/O.
    pub async fn observe_pending_receives(
        &self,
        account_id: AccountId,
        source: Arc<dyn MempoolSource>,
    ) -> Result<PendingReceiveStream, WalletError> {
        let source_network = source.network();
        if source_network != self.inner.network {
            return Err(WalletError::NetworkMismatch {
                storage: self.network(),
                requested: source_network,
            });
        }
        let ufvk = self.export_ufvk(account_id).await?;
        Ok(crate::pending_receive::observe_pending_receives(
            self.inner.network,
            account_id,
            ufvk.as_unified_full_viewing_key().clone(),
            source,
            self.retry_policy(),
        ))
    }

    /// Returns every Unified Address previously exposed for `account_id`, in derivation
    /// order (ascending by exposure height, then by diversifier index).
    ///
    /// Read-only counterpart to [`Wallet::derive_next_address`] and
    /// [`Wallet::derive_next_address_with_transparent`]. Calling this method never advances
    /// a diversifier index and never burns a BIP-44 transparent gap-limit slot, so it is
    /// safe to call on every diagnostics poll.
    ///
    /// The list also holds any address the wallet first learned of by receiving a shielded
    /// note at it, such as one a payer derived from a shared viewing key; its
    /// `exposed_at_height` is that receipt's mined height.
    ///
    /// `requires_operator` on unknown account; `retryable` on transient storage I/O.
    pub async fn list_exposed_addresses(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<crate::exposed_address::ExposedAddress>, WalletError> {
        let rows = self
            .inner
            .storage
            .list_exposed_addresses(account_id)
            .await
            .map_err(WalletError::from)?;
        let network = self.inner.network;
        Ok(rows
            .into_iter()
            .map(|row| translate_exposed_address(row, network))
            .collect())
    }

    /// Returns the per-pool balance snapshot for `account_id`, anchored to the wallet's
    /// persisted visible tip.
    ///
    /// Composes the same persisted wallet rows that drive
    /// [`Wallet::list_unspent_shielded_notes`] and the transparent UTXO refresh in
    /// [`Wallet::sync`]; no chain call is made. Operators that need a fresher snapshot
    /// should call [`Wallet::sync`] before this method.
    ///
    /// Transparent values split by ZIP-213 coinbase maturity computed against the
    /// snapshot's `as_of_height` (the wallet's last observed tip). The mature half is what
    /// [`Wallet::shield_transparent_funds`] is allowed to consume right now.
    ///
    /// `requires_operator` on unknown account; `retryable` on transient storage I/O.
    pub async fn get_account_balance(
        &self,
        account_id: AccountId,
    ) -> Result<crate::account_balance::AccountBalance, WalletError> {
        let row = self
            .inner
            .storage
            .get_account_balance(account_id)
            .await
            .map_err(WalletError::from)?;
        Ok(translate_account_balance(row, self.inner.network))
    }

    /// Returns every Sapling, Orchard, and Ironwood note ever received by `account_id`, spent or
    /// unspent. Each record carries the provenance fields (`is_change`, `spent_our_inputs`)
    /// that let a downstream observer classify the receive identically to the matching
    /// [`WalletEvent::ShieldedReceiveObserved`] from the live event stream.
    ///
    /// Powers operator-side replays that rebuild downstream observation tables from chain
    /// truth without coupling to the wallet's event stream. Idempotent on the upstream
    /// side: callers should deduplicate by `(tx_id, output_index, pool)`.
    ///
    /// Match `diversifier_index` to an address from [`Wallet::list_exposed_addresses`]
    /// and verify it against the host's issuance records. A receipt can expose an
    /// address the host never issued. A missing index gives no attribution.
    /// This read never derives an address, unseals the seed, or changes sync state.
    ///
    /// `requires_operator` on unknown account; `retryable` on transient storage I/O.
    pub async fn list_shielded_receives(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<crate::received_note::ShieldedReceiveRecord>, WalletError> {
        let rows = self
            .inner
            .storage
            .list_shielded_receives_for_account(account_id)
            .await
            .map_err(WalletError::from)?;
        Ok(rows.into_iter().map(translate_received_note).collect())
    }

    /// Reads the text memo of one sent or received shielded output from storage.
    ///
    /// ZIP 302 empty, arbitrary, future, or invalid text memos return `Ok(None)`, as do
    /// unknown outputs and memos absent from compact scans. Indices are local to a pool.
    /// If multiple pools have an output at this index, the call returns `Ok(None)`.
    ///
    /// For an incoming payment, [`Wallet::get_shielded_receive_memo`] identifies the pool
    /// and distinguishes missing bytes from an empty memo. To retrieve missing bytes from
    /// a trusted source, call [`Wallet::sync_shielded_receive_memo`].
    ///
    /// `not_retryable` on schema errors. `retryable` on transient I/O.
    pub async fn read_text_memo(
        &self,
        tx_id: TxId,
        output_index: u16,
    ) -> Result<Option<String>, WalletError> {
        self.inner
            .storage
            .read_text_memo(tx_id, output_index)
            .await
            .map_err(WalletError::from)
    }

    /// Returns the wallet's spendable view for the next dispense.
    ///
    /// Equal to the value of shielded notes that the default ZIP 315 proposal selector can
    /// spend in the next block, minus every active dispense reservation persisted in storage.
    /// Using the proposal selector keeps readiness aligned with confirmation, witness, and
    /// anchor eligibility. The result is what the next call to [`Wallet::reserve_for_dispense`]
    /// is allowed to lock.
    ///
    /// `requires_operator` on unknown account; `retryable` on transient storage I/O.
    pub async fn spendable_for_next_dispense(
        &self,
        account_id: AccountId,
    ) -> Result<Zatoshis, WalletError> {
        let candidate_notes = self.spendable_notes_for_next_dispense(account_id).await?;
        let reserved = self
            .inner
            .storage
            .sum_active_dispense_reserved_zat(account_id)
            .await
            .map_err(WalletError::from)?;
        let shielded_spendable = sum_unspent_note_value(&candidate_notes);
        let remaining = shielded_spendable.saturating_sub(reserved.as_u64());
        Ok(Zatoshis::try_from(remaining).unwrap_or(Zatoshis::zero()))
    }

    /// Atomically reserves `amount_zat` of the account's shielded balance for a future
    /// dispense transaction.
    ///
    /// The reservation is keyed by `request_id` and persists in zally's storage so the
    /// lock survives a process restart. While the reservation is active, the locked
    /// amount is subtracted from [`Wallet::spendable_for_next_dispense`] and from
    /// every concurrent `reserve_for_dispense` precondition: two concurrent reservations
    /// for amounts that sum to more than spendable cannot both succeed.
    ///
    /// Idempotency: a second call with the same `request_id` whose prior reservation is
    /// still active returns the prior reservation unchanged. Once that reservation is
    /// finalized or released the `request_id` becomes reusable; a fresh call records a
    /// new row.
    ///
    /// Fails with [`WalletError::InsufficientBalance`] when `amount_zat` exceeds the
    /// current `spendable_for_next_dispense` view. SQLite checks the notes again as it
    /// records the hold, so a concurrent send, PCZT lock, or tip change can also leave too
    /// little to reserve. Custom backends can provide the same check by overriding
    /// [`zally_storage::WalletStorage::create_hold_within_spendable_notes`].
    ///
    /// `not_retryable` on `InsufficientBalance`; `requires_operator` on `AccountNotFound`;
    /// `retryable` on transient storage I/O.
    pub async fn reserve_for_dispense(
        &self,
        plan: ReserveForDispensePlan,
    ) -> Result<Hold, WalletError> {
        let ReserveForDispensePlan {
            account_id,
            amount_zat,
            request_id,
            idempotency_key,
        } = plan;
        if amount_zat.as_u64() == 0 {
            return Err(WalletError::ProposalRejected {
                kind: ProposalRejectionKind::Other,
                reason: "reservation amount must be greater than zero zatoshis".into(),
            });
        }

        if let Some(existing) = self
            .inner
            .storage
            .find_hold_by_request_id(&request_id)
            .await?
            && existing.is_active()
        {
            let available_after_release = self
                .compute_available_after_release(account_id, existing.amount_zat)
                .await?;
            return Ok(Hold {
                network: self.inner.network,
                hold_id: existing.hold_id,
                request_id: existing.request_id,
                idempotency_key: existing.idempotency_key,
                amount_zat: existing.amount_zat,
                locked_notes_summary: summarize_locked_notes(&existing.locked_notes),
                available_after_release_zat: available_after_release,
            });
        }

        let candidate_notes = self.spendable_notes_for_next_dispense(account_id).await?;
        let reserved = self
            .inner
            .storage
            .sum_active_dispense_reserved_zat(account_id)
            .await?;
        let gross_spendable = sum_unspent_note_value(&candidate_notes);
        let spendable = Zatoshis::try_from(gross_spendable.saturating_sub(reserved.as_u64()))
            .unwrap_or(Zatoshis::zero());
        if amount_zat.as_u64() > spendable.as_u64() {
            return Err(WalletError::InsufficientBalance {
                requested_zat: amount_zat,
                spendable_zat: spendable,
            });
        }

        let locked_notes = select_locked_notes(&candidate_notes, amount_zat);
        let hold_id = HoldId::new();
        let reserved_at_ms = current_unix_ms();
        let record = zally_storage::HoldRecord {
            hold_id,
            request_id: request_id.clone(),
            idempotency_key: idempotency_key.clone(),
            account_id,
            amount_zat,
            spendable_for_check_zat: Zatoshis::try_from(gross_spendable)
                .unwrap_or(Zatoshis::zero()),
            locked_notes: locked_notes.clone(),
            reserved_at_ms,
        };
        self.inner
            .storage
            .create_hold_within_spendable_notes(record)
            .await
            .map_err(WalletError::from)?;

        let summary = summarize_locked_notes(&locked_notes);
        Ok(Hold {
            network: self.inner.network,
            hold_id,
            request_id,
            idempotency_key,
            amount_zat,
            locked_notes_summary: summary,
            available_after_release_zat: spendable,
        })
    }

    async fn spendable_notes_for_next_dispense(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<zally_storage::UnspentShieldedNoteRow>, WalletError> {
        let next_block_height = self.inner.storage.find_visible_tip().await?.map_or_else(
            || BlockHeight::from(0),
            |tip| BlockHeight::from(tip.as_u32().saturating_add(1)),
        );
        self.inner
            .storage
            .list_spendable_shielded_notes(account_id, next_block_height)
            .await
            .map_err(WalletError::from)
    }

    /// Releases a previously-recorded reservation without spending it.
    ///
    /// Idempotent: a second call on the same identifier returns `Ok(())`. Fails with
    /// [`WalletError::Storage`] wrapping
    /// [`zally_storage::StorageError::HoldNotFound`] when no row matches.
    ///
    /// `not_retryable` on unknown reservation; `retryable` on transient storage I/O.
    pub async fn release_hold(&self, hold_id: HoldId) -> Result<(), WalletError> {
        self.inner
            .storage
            .release_hold(hold_id, current_unix_ms())
            .await
            .map_err(WalletError::from)
    }

    /// Marks a previously-recorded reservation as consumed by `tx_id`.
    ///
    /// Idempotent: a second call returns `Ok(())`. Fails with [`WalletError::Storage`]
    /// wrapping [`zally_storage::StorageError::HoldNotFound`] when no row
    /// matches.
    ///
    /// `not_retryable` on unknown reservation; `retryable` on transient storage I/O.
    pub async fn finalize_hold(&self, hold_id: HoldId, tx_id: TxId) -> Result<(), WalletError> {
        self.inner
            .storage
            .finalize_hold(hold_id, tx_id)
            .await
            .map_err(WalletError::from)
    }

    async fn compute_available_after_release(
        &self,
        account_id: AccountId,
        existing_amount_zat: Zatoshis,
    ) -> Result<Zatoshis, WalletError> {
        let current = self.spendable_for_next_dispense(account_id).await?;
        let projected = current
            .as_u64()
            .saturating_add(existing_amount_zat.as_u64());
        Ok(Zatoshis::try_from(projected).unwrap_or(Zatoshis::zero()))
    }

    /// Subscribes to wallet events. The returned stream stays valid until either the wallet
    /// is dropped or the consumer drops the stream.
    #[must_use]
    pub fn observe(&self) -> WalletEventStream {
        WalletEventStream::from_broadcast(self.inner.event_tx.subscribe())
    }

    /// Publishes an event. Best-effort: silently no-ops if no observers are attached.
    pub(crate) fn publish_event(&self, event: WalletEvent) {
        let _ = self.inner.event_tx.send(event);
    }

    pub(crate) fn set_source_halt(&self, cause: Option<SourceHalt>) {
        *self.inner.source_halt.lock() = cause;
    }

    pub(crate) fn record_source_visible_tip(&self, visible_tip_height: BlockHeight) {
        *self.inner.source_visible_tip_height.lock() = Some(visible_tip_height);
    }

    pub(crate) fn source_visible_tip_height(&self) -> Option<BlockHeight> {
        *self.inner.source_visible_tip_height.lock()
    }

    /// Refuses a new spend while the sync driver reports the chain source halted, or its
    /// reorg window below the driver's minimum or not yet read.
    pub(crate) fn ensure_source_following(&self) -> Result<(), WalletError> {
        let source_halt = *self.inner.source_halt.lock();
        if let Some(cause) = source_halt {
            return Err(WalletError::ChainSourceHalted { cause });
        }
        let Some(required_blocks) = self.inner.options.minimum_source_reorg_window_blocks else {
            return Ok(());
        };
        let reorg_window = *self.inner.source_reorg_window.lock();
        match reorg_window {
            SourceReorgWindowCheck::Unverified => {
                Err(WalletError::SourceReorgWindowUnverified { required_blocks })
            }
            SourceReorgWindowCheck::TooShallow {
                reorg_window_blocks,
            } => Err(WalletError::SourceReorgWindowTooShallow {
                reorg_window_blocks,
                required_blocks,
            }),
            SourceReorgWindowCheck::Unchecked | SourceReorgWindowCheck::Sufficient => Ok(()),
        }
    }

    /// Returns the number of subscribers currently attached to [`Wallet::observe`].
    pub(crate) fn observer_count(&self) -> u32 {
        u32::try_from(self.inner.event_tx.receiver_count()).unwrap_or(u32::MAX)
    }
}

/// Builder for [`Wallet`] handles.
///
/// Holds the required `sealing` + `storage` + `network` triple; `options` defaults to
/// [`WalletOptions::default`] and can be replaced with [`WalletBuilder::with_options`].
/// Terminal methods [`WalletBuilder::create`], [`WalletBuilder::open`], and
/// [`WalletBuilder::open_or_create_account`] consume the builder and produce the wallet
/// handle.
pub struct WalletBuilder<S, St> {
    network: Network,
    sealing: S,
    storage: St,
    options: WalletOptions,
}

impl<S, St> WalletBuilder<S, St>
where
    S: SeedSealing,
    St: WalletStorage,
{
    fn new(network: Network, sealing: S, storage: St) -> Self {
        Self {
            network,
            sealing,
            storage,
            options: WalletOptions::default(),
        }
    }

    /// Replaces the open-time [`WalletOptions`].
    #[must_use]
    pub fn with_options(mut self, options: WalletOptions) -> Self {
        self.options = options;
        self
    }

    /// Creates a fresh wallet: generates a 24-word BIP-39 mnemonic, derives the seed,
    /// seals it, opens (or creates) the storage, and creates the first account at
    /// `birthday`.
    ///
    /// Returns [`WalletError::AccountAlreadyExists`] when the sealing already holds a seed or
    /// the storage already holds an account, from a seed or a UFVK. Both checks run before a
    /// mnemonic is generated, so a refused create seals nothing and leaves the existing
    /// account as it was.
    ///
    /// To verify the starting state, enable `zinder-history-proofs` and supply
    /// an independently trusted checkpoint above the birthday. Setup proves
    /// the preceding block before sealing the seed. Back up the mnemonic
    /// before the next network call. [`Wallet::scan_pending_birthday`] installs
    /// the frontiers and checks the first block before live sync can start.
    ///
    /// ```no_run
    /// # #[cfg(feature = "zinder-history-proofs")]
    /// # async fn create(
    /// #     builder: zally_wallet::WalletBuilder<impl zally_keys::SeedSealing, impl zally_storage::WalletStorage>,
    /// #     proof_source: zally_chain::ZinderChainSource,
    /// #     sync_source: zally_chain::ZinderChainSource,
    /// #     birthday: zally_core::BlockHeight,
    /// #     checkpoint: zally_chain::BlockId,
    /// #     back_up: impl FnOnce(&zally_keys::Mnemonic) -> Result<(), zally_wallet::WalletError>,
    /// # ) -> Result<(), zally_wallet::WalletError> {
    /// let birthday_chain = proof_source.with_history_anchor(checkpoint)?;
    /// let (wallet, account, mnemonic) = builder.create(&birthday_chain, birthday).await?;
    /// back_up(&mnemonic)?;
    /// wallet.scan_pending_birthday(&birthday_chain).await?;
    /// wallet.sync(&sync_source).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// A chain-only endpoint can serve the first scan. Ordinary Zinder sync
    /// also needs wallet capabilities. If one endpoint offers both, use an
    /// unanchored clone of the same source for sync.
    /// Only the starting state and the birthday block's final roots are proven.
    /// On failure after creation, reopen the wallet and resume the pending scan.
    pub async fn create(
        self,
        chain: &dyn ChainSource,
        birthday: BlockHeight,
    ) -> Result<(Wallet, AccountId, Mnemonic), WalletError> {
        let Self {
            network,
            sealing,
            storage,
            options,
        } = self;
        validate_construction_networks(network, chain.network(), storage.network())?;
        storage.open_or_create().await?;
        require_empty_storage(&storage).await?;
        match sealing.unseal_seed().await {
            Ok(_) => return Err(WalletError::AccountAlreadyExists),
            Err(SealingError::NoSealedSeed) => {}
            Err(e) => return Err(WalletError::from(e)),
        }
        let start = fetch_birthday_state(&storage, chain, birthday, RetryPolicy::default()).await?;
        let mnemonic = Mnemonic::generate();
        let seed = SeedMaterial::from_mnemonic(&mnemonic, "");
        sealing.seal_seed(&seed).await?;
        let account_id = start.create_account(&seed).await?;
        let wallet = assemble_wallet_inner(
            network,
            WalletAuthority::SealedSeed(Box::new(sealing)),
            storage,
            options,
            "create",
        );
        Ok((wallet, account_id, mnemonic))
    }

    /// Opens an existing wallet by unsealing its seed and looking up the matching account.
    /// Returns [`WalletError::NoSealedSeed`] if no sealed seed exists.
    pub async fn open(self) -> Result<(Wallet, AccountId), WalletError> {
        let Self {
            network,
            sealing,
            storage,
            options,
        } = self;
        if storage.network() != network {
            return Err(WalletError::NetworkMismatch {
                storage: storage.network(),
                requested: network,
            });
        }
        storage.open_or_create().await?;
        let seed = match sealing.unseal_seed().await {
            Ok(s) => s,
            Err(SealingError::NoSealedSeed) => return Err(WalletError::NoSealedSeed),
            Err(e) => return Err(WalletError::from(e)),
        };
        let account_id = storage
            .find_account_for_seed(&seed)
            .await?
            .ok_or(WalletError::AccountNotFound)?;
        let wallet = assemble_wallet_inner(
            network,
            WalletAuthority::SealedSeed(Box::new(sealing)),
            storage,
            options,
            "open",
        );
        Ok((wallet, account_id))
    }

    /// Opens an existing wallet, or creates its single account from the sealed seed.
    /// Behaves like [`WalletBuilder::open`] when the account already exists; otherwise
    /// creates it at `birthday` from the unsealed seed.
    ///
    /// When setting up a verified birthday, call [`Wallet::scan_pending_birthday`]
    /// with the anchored source after every open. It returns `None` if setup
    /// already finished or the account was created without verification.
    /// Passing an anchor here does not change an existing account's history.
    pub async fn open_or_create_account(
        self,
        chain: &dyn ChainSource,
        birthday: BlockHeight,
    ) -> Result<(Wallet, AccountId), WalletError> {
        let Self {
            network,
            sealing,
            storage,
            options,
        } = self;
        validate_construction_networks(network, chain.network(), storage.network())?;
        storage.open_or_create().await?;
        let seed = match sealing.unseal_seed().await {
            Ok(s) => s,
            Err(SealingError::NoSealedSeed) => return Err(WalletError::NoSealedSeed),
            Err(e) => return Err(WalletError::from(e)),
        };
        let account_id = if let Some(existing) = storage.find_account_for_seed(&seed).await? {
            existing
        } else {
            require_empty_storage(&storage).await?;
            fetch_birthday_state(&storage, chain, birthday, RetryPolicy::default())
                .await?
                .create_account(&seed)
                .await?
        };
        let wallet = assemble_wallet_inner(
            network,
            WalletAuthority::SealedSeed(Box::new(sealing)),
            storage,
            options,
            "open_or_create_account",
        );
        Ok((wallet, account_id))
    }
}

/// Builder for a seed-free [`Wallet`] that tracks the account of an imported UFVK.
///
/// Created by [`Wallet::ufvk_builder`]. Options default to [`WalletOptions::default`];
/// replace them with [`UfvkWalletBuilder::with_options`]. The terminal
/// [`UfvkWalletBuilder::open_or_create_account`] consumes the builder.
pub struct UfvkWalletBuilder<St> {
    network: Network,
    ufvk: Ufvk,
    storage: St,
    options: WalletOptions,
}

impl<St> UfvkWalletBuilder<St>
where
    St: WalletStorage,
{
    /// Replaces the open-time [`WalletOptions`].
    #[must_use]
    pub fn with_options(mut self, options: WalletOptions) -> Self {
        self.options = options;
        self
    }

    /// Opens the wallet whose account was imported from this UFVK, or imports it at
    /// `birthday` into storage that holds no account yet.
    ///
    /// The returned [`AccountId`] equals the one a seeded wallet with the same UFVK reports,
    /// so a seed-free replica and its seeded wallet name the account identically. The chain
    /// source is read only to anchor a new account at `birthday`.
    ///
    /// Every check runs before an account is created. A UFVK, chain source, or storage for
    /// another network fails with [`WalletError::NetworkMismatch`]. Storage whose account was
    /// derived from a seed with this UFVK fails with [`WalletError::AccountKindMismatch`].
    /// Storage that holds any other account fails with [`WalletError::AccountAlreadyExists`]:
    /// the wallet never replaces or extends a different account. A UFVK without a ZIP-316
    /// Revision 0 encoding, from which the account identity derives, fails with
    /// [`WalletError::Storage`] wrapping `StorageError::KeyDerivationFailed`.
    ///
    /// `requires_operator` on a network or account kind mismatch, or on a storage backend that
    /// cannot import a UFVK; `not_retryable` on another account or an unrepresentable key;
    /// `retryable` on transient chain or storage I/O.
    pub async fn open_or_create_account(
        self,
        chain: &dyn ChainSource,
        birthday: BlockHeight,
    ) -> Result<(Wallet, AccountId), WalletError> {
        let Self {
            network,
            ufvk,
            storage,
            options,
        } = self;
        if ufvk.network() != network {
            return Err(WalletError::NetworkMismatch {
                storage: ufvk.network(),
                requested: network,
            });
        }
        validate_construction_networks(network, chain.network(), storage.network())?;
        storage.open_or_create().await?;
        let account_id = if let Some(existing) = storage.find_account_for_ufvk(&ufvk).await? {
            existing
        } else {
            require_empty_storage(&storage).await?;
            let prior_chain_state = birthday_chain_state(chain, birthday).await?;
            storage
                .create_account_for_ufvk(&ufvk, prior_chain_state)
                .await?
        };
        let wallet = assemble_wallet_inner(
            network,
            WalletAuthority::ImportedUfvk(Box::new(ufvk)),
            storage,
            options,
            "open_or_create_ufvk_account",
        );
        Ok((wallet, account_id))
    }
}

async fn require_empty_storage(storage: &dyn WalletStorage) -> Result<(), WalletError> {
    match storage.account_birthday().await {
        Ok(_) => Err(WalletError::AccountAlreadyExists),
        Err(StorageError::AccountNotFound) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Tree state just below `birthday`, which anchors a new or rebuilt account.
async fn birthday_chain_state(
    chain: &dyn ChainSource,
    birthday: BlockHeight,
) -> Result<TreeStateArtifact, WalletError> {
    if chain.history_anchor().is_some() {
        return Err(StorageError::ScanToStateUnsupported.into());
    }
    let chain_epoch = chain.current_epoch().await?;
    fetch_prior_chain_state(chain, chain_epoch, birthday).await
}

enum BirthdayState<'a> {
    Ordinary(&'a dyn WalletStorage, TreeStateArtifact),
    Verified(&'a dyn CheckedBirthdayStorage, TreeStateArtifact),
}

impl BirthdayState<'_> {
    async fn create_account(self, seed: &SeedMaterial) -> Result<AccountId, StorageError> {
        match self {
            Self::Ordinary(storage, prior) => storage.create_account_for_seed(seed, prior).await,
            Self::Verified(storage, prior) => {
                storage
                    .create_account_for_verified_birthday(seed, prior)
                    .await
            }
        }
    }
}

async fn fetch_birthday_state<'a>(
    storage: &'a dyn WalletStorage,
    chain: &dyn ChainSource,
    birthday: BlockHeight,
    retry: RetryPolicy,
) -> Result<BirthdayState<'a>, WalletError> {
    let (checked, policy) = match chain.history_anchor() {
        Some(anchor) if anchor.height <= birthday => {
            return Err(ChainSourceError::HistoryAnchorNotAbove {
                block_height: birthday,
                anchor_height: anchor.height,
            }
            .into());
        }
        Some(_) => (
            Some(
                storage
                    .checked_birthdays()
                    .ok_or(StorageError::ScanToStateUnsupported)?,
            ),
            RetryPolicy {
                max_attempts: retry.max_attempts.clamp(1, 2),
                ..retry
            },
        ),
        None => (None, RetryPolicy::none()),
    };
    // Retry only the two reads. No seed, account, or scan state has changed.
    let prior = with_retry(policy, "wallet.birthday_state", || async {
        let epoch = read_chain_epoch(chain).await?;
        fetch_prior_chain_state(chain, epoch, birthday).await
    })
    .await?;
    Ok(match checked {
        Some(checked) => BirthdayState::Verified(checked, prior),
        None => BirthdayState::Ordinary(storage, prior),
    })
}

fn validate_construction_networks(
    requested: Network,
    chain_network: Network,
    storage_network: Network,
) -> Result<(), WalletError> {
    if chain_network != requested {
        return Err(WalletError::NetworkMismatch {
            storage: chain_network,
            requested,
        });
    }
    if storage_network != requested {
        return Err(WalletError::NetworkMismatch {
            storage: storage_network,
            requested,
        });
    }
    Ok(())
}

fn assemble_wallet_inner<St>(
    network: Network,
    authority: WalletAuthority,
    storage: St,
    options: WalletOptions,
    event_suffix: &'static str,
) -> Wallet
where
    St: WalletStorage,
{
    let capabilities = build_capabilities(network, &authority, storage.kind());
    emit_plaintext_warning_if_needed(&capabilities, event_suffix);
    let (event_tx, _rx_keepalive) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
    let inner = Arc::new(WalletInner {
        network,
        authority,
        storage: Box::new(storage),
        base_capabilities: capabilities,
        event_tx,
        retry_policy: Mutex::new(RetryPolicy::default()),
        transparent_utxo_refresh_retry_policy: Mutex::new(
            crate::transparent_utxo_refresh::DEFAULT_TRANSPARENT_UTXO_REFRESH_RETRY_POLICY,
        ),
        circuit_breaker: CircuitBreaker::new(options.circuit_breaker),
        options,
        idempotency_key_locks: IdempotencyKeyLocks::default(),
        source_halt: Mutex::new(None),
        source_reorg_window: Mutex::new(SourceReorgWindowCheck::Unchecked),
        source_visible_tip_height: Mutex::new(None),
        withheld_verdicts: Mutex::new(std::collections::HashSet::new()),
        scan_blind_sends: Mutex::new(None),
    });
    Wallet { inner }
}

fn build_capabilities(
    network: Network,
    authority: &WalletAuthority,
    storage: StorageCapability,
) -> WalletCapabilities {
    let mut features = BTreeSet::new();
    features.insert(Capability::Zip316UnifiedAddresses);
    features.insert(Capability::Zip302Memos);
    features.insert(Capability::Zip320TexAddresses);
    features.insert(Capability::Zip317ConventionalFee);
    features.insert(Capability::SyncIncremental);
    features.insert(Capability::SyncDriver);
    features.insert(Capability::EventStream);
    features.insert(Capability::PcztV1AndV2);
    features.insert(Capability::MetricsSnapshot);
    features.insert(Capability::StatusSnapshot);
    let sealing = match authority {
        WalletAuthority::SealedSeed(sealing) => {
            features.insert(Capability::LocalSpendAuthority);
            features.insert(Capability::IdempotentSend);
            features.insert(Capability::Zip311Draft1SaplingDisclosures);
            sealing.kind()
        }
        WalletAuthority::ImportedUfvk(_) => SealingCapability::NoSeed,
    };
    WalletCapabilities {
        network,
        sealing,
        storage,
        features,
    }
}

fn emit_plaintext_warning_if_needed(capabilities: &WalletCapabilities, event_suffix: &str) {
    if capabilities.sealing == SealingCapability::Plaintext {
        tracing::warn!(
            target: "zally::wallet",
            event = "plaintext_seed_in_use",
            phase = event_suffix,
            "wallet opened with plaintext seed sealing; never use in production"
        );
    }
}

pub(crate) fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0_u64, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Inputs to [`Wallet::reserve_for_dispense`].
///
/// `request_id` is the idempotency anchor for the reservation itself: a second call with
/// the same `request_id` while a prior reservation is still active returns the prior
/// reservation. `idempotency_key` is the eventual broadcast's idempotency key, recorded on
/// the row so the dispense path can pair the reservation with its idempotent submission.
///
/// `request_id` and `idempotency_key` are reusable when callers prefer to keep them
/// identical; the storage layer treats them as separate string columns either way.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ReserveForDispensePlan {
    /// Account that funds the reservation.
    pub account_id: AccountId,
    /// Amount to reserve.
    pub amount_zat: Zatoshis,
    /// Caller-supplied request identifier (idempotency anchor for the reservation).
    pub request_id: IdempotencyKey,
    /// Caller-supplied idempotency key for the eventual broadcast.
    pub idempotency_key: IdempotencyKey,
}

impl ReserveForDispensePlan {
    /// Constructs a plan for reserving `amount_zat` against `account_id`.
    #[must_use]
    pub const fn new(
        account_id: AccountId,
        amount_zat: Zatoshis,
        request_id: IdempotencyKey,
        idempotency_key: IdempotencyKey,
    ) -> Self {
        Self {
            account_id,
            amount_zat,
            request_id,
            idempotency_key,
        }
    }
}

fn summarize_locked_notes(notes: &[zally_storage::HeldNote]) -> LockedNotesSummary {
    let note_count = u32::try_from(notes.len()).unwrap_or(u32::MAX);
    let total = notes
        .iter()
        .fold(0_u64, |acc, n| acc.saturating_add(n.value_zat.as_u64()));
    LockedNotesSummary::new(
        note_count,
        Zatoshis::try_from(total).unwrap_or(Zatoshis::zero()),
    )
}

fn sum_unspent_note_value(notes: &[zally_storage::UnspentShieldedNoteRow]) -> u64 {
    notes.iter().fold(0_u64, |total, note| {
        total.saturating_add(note.value_zat.as_u64())
    })
}

/// Greedy selection of unspent notes whose cumulative value covers `amount_zat`.
///
/// Records the resulting note set on the reservation row for operator visibility;
/// the storage layer enforces the reservation as an amount lock, not a note-level
/// lock, so a slightly different selection at proposal time is fine.
fn select_locked_notes(
    candidates: &[zally_storage::UnspentShieldedNoteRow],
    amount_zat: Zatoshis,
) -> Vec<zally_storage::HeldNote> {
    let mut sorted: Vec<&zally_storage::UnspentShieldedNoteRow> = candidates.iter().collect();
    sorted.sort_by_key(|n| std::cmp::Reverse(n.value_zat));
    let mut taken = Vec::new();
    let mut running = 0_u64;
    for note in sorted {
        if running >= amount_zat.as_u64() {
            break;
        }
        running = running.saturating_add(note.value_zat.as_u64());
        taken.push(zally_storage::HeldNote::new(
            note.protocol,
            note.value_zat,
            note.tx_id,
            note.output_index,
        ));
    }
    taken
}

fn translate_pending_broadcast_input(
    row: zally_storage::PendingBroadcastInputRow,
    stale_before_ms: u64,
) -> crate::pending_transparent_inputs::PendingTransparentInput {
    crate::pending_transparent_inputs::PendingTransparentInput {
        outpoint: row.outpoint,
        value_zat: row.value_zat,
        broadcast_tx_id: row.broadcast_tx_id,
        broadcast_at_ms: row.broadcast_at_ms,
        broadcast_at_height: row.broadcast_at_height,
        is_stale: row.broadcast_at_ms < stale_before_ms,
    }
}

fn translate_exposed_address(
    row: zally_storage::ExposedAddressRow,
    network: Network,
) -> crate::exposed_address::ExposedAddress {
    crate::exposed_address::ExposedAddress {
        network,
        unified_address: row.unified_address,
        diversifier_index: row.diversifier_index,
        has_transparent_receiver: row.has_transparent_receiver,
        exposed_at_height: row.exposed_at_height,
    }
}

fn translate_account_balance(
    row: zally_storage::AccountBalanceRow,
    network: Network,
) -> crate::account_balance::AccountBalance {
    crate::account_balance::AccountBalance {
        network,
        sapling_zat: row.sapling_zat,
        orchard_zat: row.orchard_zat,
        ironwood_zat: row.ironwood_zat,
        transparent_mature_zat: row.transparent_mature_zat,
        transparent_immature_zat: row.transparent_immature_zat,
        as_of_height: row.as_of_height,
    }
}

fn translate_received_note(
    row: zally_storage::ReceivedShieldedNoteRow,
) -> crate::received_note::ShieldedReceiveRecord {
    crate::received_note::ShieldedReceiveRecord {
        pool: shielded_pool_for(row.protocol),
        value: row.value_zat,
        tx_id: row.tx_id,
        output_index: row.output_index,
        mined_height: row.mined_height,
        block_timestamp_ms: row.block_timestamp_ms,
        is_change: row.is_change,
        spent_our_inputs: row.spent_our_inputs,
        diversifier_index: row.diversifier_index,
    }
}

fn translate_unspent_note(
    row: zally_storage::UnspentShieldedNoteRow,
    visible_tip: Option<BlockHeight>,
) -> crate::unspent_note::UnspentShieldedNote {
    let confirmations = match visible_tip {
        Some(tip) if tip.as_u32() >= row.mined_height.as_u32() => tip
            .as_u32()
            .saturating_sub(row.mined_height.as_u32())
            .saturating_add(1),
        _ => 0,
    };
    crate::unspent_note::UnspentShieldedNote {
        pool: shielded_pool_for(row.protocol),
        value: row.value_zat,
        tx_id: row.tx_id,
        output_index: row.output_index,
        mined_height: row.mined_height,
        confirmations,
    }
}

const fn shielded_pool_for(protocol: zcash_protocol::ShieldedPool) -> zally_chain::ShieldedPool {
    match protocol {
        zcash_protocol::ShieldedPool::Sapling => zally_chain::ShieldedPool::Sapling,
        zcash_protocol::ShieldedPool::Orchard => zally_chain::ShieldedPool::Orchard,
        zcash_protocol::ShieldedPool::Ironwood => zally_chain::ShieldedPool::Ironwood,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallet_is_clone() {
        fn assert_clone<T: Clone>() {}
        assert_clone::<Wallet>();
    }
}
