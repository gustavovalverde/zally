//! Live [`ChainSource`] implementation backed by a [`zinder_client::ChainIndex`].
//!
//! `ZinderChainSource` wraps a [`zinder_client::RemoteChainIndex`] (gRPC) and exposes the
//! Zally-vocabulary [`ChainSource`] surface that [`zally_wallet::Wallet`] consumes.
//!
//! The wrapper is intentionally thin: every method translates Zally domain types into
//! zinder-core/zinder-client domain types, calls the underlying handle, and translates the
//! result back. Remote construction records the expected network; each response-bearing
//! call validates the authenticated chain epoch against it before exposing facts to Zally.
//! Epoch-bound reads pin the epoch by its visible tip, so any replica serving the same
//! chain can answer them. With the `zinder-history-proofs` feature, a source built with
//! [`ZinderChainSource::with_history_anchor`] proves every tree state it reads.

mod mempool;

use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::StreamExt as _;
use zally_core::{
    BlockHash, BlockHeight, CompactBlockArtifact, CompactChainMetadata, CompactSaplingOutput,
    CompactSaplingSpend, CompactShieldedAction, CompactTransaction, CompactTransparentInput,
    CompactTransparentOutput, Network, TreeStateArtifact, TxId, Zatoshis,
};
use zcash_protocol::consensus::{NetworkUpgrade, Parameters as _};
use zinder_client::{
    Capability, ChainEvent as ZinderChainEvent, ChainEventCursor as ZinderChainEventCursor,
    ChainEventCursorRecovery as ZinderChainEventCursorRecovery,
    ChainEventEnvelope as ZinderChainEventEnvelope, ChainIndex,
    EventStreamStart as ZinderEventStreamStart, RemoteChainIndex, RemoteOpenOptions,
    TransparentAddressUnspentOutputsQuery,
};
use zinder_core::{
    BlockHeight as ZinderBlockHeight, BlockHeightRange as ZinderBlockHeightRange,
    Network as ZinderNetwork, ShieldedProtocol as ZinderShieldedProtocol,
    SubtreeRootIndex as ZinderSubtreeRootIndex, SubtreeRootRange as ZinderSubtreeRootRange,
    TransactionId as ZinderTransactionId, TransparentLockHash,
    TreeStateArtifact as ZinderTreeStateArtifact, TxStatus as ZinderTxStatus,
    VisibleTipPin as ZinderVisibleTipPin,
};

use crate::error::ChainSourceError;
use crate::source::{
    BlockHeightRange, BlockId, ChainEpoch, ChainEpochCommitted, ChainEpochId, ChainEvent,
    ChainEventCursor, ChainEventCursorRecovery, ChainEventEnvelope, ChainEventEnvelopeStream,
    ChainEventStreamStart, ChainRangeReverted, ChainSource, CompactBlockStream, MinedTransaction,
    ShieldedPool, SubtreeIndex, SubtreeRoot, TransactionStatus, TransparentUtxo,
};

const DEFAULT_SUBTREE_PAGE_SIZE: u32 = 256;
const REQUIRED_SYNC_CAPABILITIES: [Capability; 11] = [
    Capability::ServerInfo,
    Capability::VisibleTipPin,
    Capability::VisibleTipBlock,
    Capability::SettledTipBlock,
    Capability::CompactBlockRange,
    Capability::CompactBlockIronwood,
    Capability::TreeState,
    Capability::SubtreeRoots,
    Capability::SubtreeRootsIronwood,
    Capability::TransparentAddressUnspentOutputs,
    Capability::ChainEvents,
];
/// What a pinned, proven tree-state read needs.
#[cfg(feature = "zinder-history-proofs")]
const REQUIRED_VERIFIED_TREE_STATE_CAPABILITIES: [Capability; 3] = [
    Capability::HistoryProof,
    Capability::TreeState,
    Capability::VisibleTipPin,
];
/// Account setup must be able to finish the first scan. Check the compact
/// block capabilities before the wallet seals a seed.
#[cfg(feature = "zinder-history-proofs")]
const REQUIRED_ANCHORED_EPOCH_CAPABILITIES: [Capability; 6] = [
    Capability::VisibleTipBlock,
    Capability::CompactBlockRange,
    Capability::CompactBlockIronwood,
    Capability::HistoryProof,
    Capability::TreeState,
    Capability::VisibleTipPin,
];

pub(crate) type ZinderCapabilitySet = HashSet<Capability>;

/// Options for connecting [`ZinderChainSource`] to a remote `zinder-query` endpoint.
#[derive(Clone, Debug)]
pub struct ZinderRemoteOptions {
    /// Native `ChainIndex` gRPC endpoint URI (e.g. `http://127.0.0.1:9102`).
    pub endpoint: String,
    /// Zally network this endpoint serves. Validated at connect time.
    pub network: Network,
}

/// Live `ChainSource` backed by a [`zinder_client::ChainIndex`].
///
/// `ZinderChainSource` is `Clone` via `Arc`; cloning is cheap and shares the underlying
/// gRPC channel.
#[derive(Clone)]
pub struct ZinderChainSource {
    inner: Arc<dyn ChainIndex>,
    network: Network,
    capabilities: Arc<tokio::sync::OnceCell<ZinderCapabilitySet>>,
    #[cfg(feature = "zinder-history-proofs")]
    history_anchor: Option<Arc<zinder_client::HistoryAnchor>>,
    #[cfg(feature = "zinder-history-proofs")]
    is_scan_authenticated: bool,
}

impl std::fmt::Debug for ZinderChainSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("ZinderChainSource");
        debug.field("network", &self.network);
        #[cfg(feature = "zinder-history-proofs")]
        debug.field(
            "history_anchor",
            &self.history_anchor.as_ref().map(|anchor| anchor.block()),
        );
        #[cfg(feature = "zinder-history-proofs")]
        debug.field("is_scan_authenticated", &self.is_scan_authenticated);
        debug.finish_non_exhaustive()
    }
}

impl ZinderChainSource {
    /// Builds a chain-source handle pointed at a `zinder-query` gRPC endpoint.
    ///
    /// The gRPC channel is lazy: only URI parsing can fail here; the
    /// connection is established on the first chain-source call and
    /// re-established automatically after a transport failure.
    pub fn connect_remote(options: ZinderRemoteOptions) -> Result<Self, ChainSourceError> {
        let zinder_network = zally_network_to_zinder(options.network)?;
        let remote = RemoteChainIndex::connect(RemoteOpenOptions {
            endpoint: options.endpoint,
            network: zinder_network,
        })?;
        Ok(Self::from_chain_index(Arc::new(remote), options.network))
    }

    /// Wraps an already-constructed [`ChainIndex`].
    ///
    /// Useful for tests that supply an in-memory fake.
    #[must_use]
    pub fn from_chain_index(inner: Arc<dyn ChainIndex>, network: Network) -> Self {
        Self {
            inner,
            network,
            capabilities: Arc::new(tokio::sync::OnceCell::new()),
            #[cfg(feature = "zinder-history-proofs")]
            history_anchor: None,
            #[cfg(feature = "zinder-history-proofs")]
            is_scan_authenticated: false,
        }
    }

    /// Returns a [`crate::ZinderSubmitter`] backed by the same gRPC channel as this chain
    /// source. Use this when the same in-process consumer needs both the read plane
    /// (`ChainSource`) and the broadcast plane (`Submitter`) against the same Zinder
    /// endpoint; sharing the channel avoids opening a second TCP connection.
    #[must_use]
    pub fn submitter(&self) -> crate::ZinderSubmitter {
        crate::ZinderSubmitter::from_chain_index_with_capabilities(
            Arc::clone(&self.inner),
            self.network,
            Arc::clone(&self.capabilities),
        )
    }

    /// Reads the server's descriptor, refusing a server older than the supported contract.
    async fn server_descriptor(&self) -> Result<zinder_client::ServerInfo, ChainSourceError> {
        let descriptor = self
            .inner
            .server_info()
            .await
            .map_err(Self::map_indexer_error)?;
        if descriptor.contract_revision < zinder_client::MIN_SUPPORTED_CONTRACT_REVISION {
            return Err(ChainSourceError::ContractRevisionUnsupported {
                minimum_revision: zinder_client::MIN_SUPPORTED_CONTRACT_REVISION,
                actual_revision: descriptor.contract_revision,
            });
        }
        Ok(descriptor)
    }

    async fn ensure_capabilities(&self, required: &[Capability]) -> Result<(), ChainSourceError> {
        let capabilities = self
            .capabilities
            .get_or_try_init(|| async {
                let descriptor = self.server_descriptor().await?;
                Ok::<_, ChainSourceError>(descriptor.capabilities.into_iter().collect())
            })
            .await?;
        let missing_capabilities = required
            .iter()
            .filter(|capability| !capabilities.contains(*capability))
            .map(|capability| capability.as_str().to_owned())
            .collect::<Vec<_>>();
        if missing_capabilities.is_empty() {
            Ok(())
        } else {
            Err(ChainSourceError::CapabilitiesUnavailable {
                capabilities: missing_capabilities,
            })
        }
    }

    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "IndexerError is non-exhaustive; unknown typed errors must retain their source and retry policy"
    )]
    fn map_indexer_error(error: zinder_client::IndexerError) -> ChainSourceError {
        match error {
            zinder_client::IndexerError::ChainEpochPinUnavailable => {
                ChainSourceError::ChainEpochPinUnavailable
            }
            zinder_client::IndexerError::ChainEventCursorExpired {
                recovery: ZinderChainEventCursorRecovery::EarliestRetained,
            } => ChainSourceError::ChainEventCursorExpired {
                recovery: ChainEventCursorRecovery::EarliestRetained,
            },
            zinder_client::IndexerError::RemoteFailure {
                reason: zinder_client::ErrorReason::ChainEventCursorInvalid,
                ..
            }
            | zinder_client::IndexerError::StoreReplaced { .. } => {
                ChainSourceError::ChainEventCursorInvalid
            }
            other => ChainSourceError::Indexer(other),
        }
    }

    /// Maps a failed transaction lookup. zinder-client answers `TxStatus::NotFound` only for a
    /// proven absence and reports an absence it cannot prove as one of these errors, which must
    /// never reach the wallet as `NotFound`.
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "IndexerError is non-exhaustive; every other error keeps the shared mapping"
    )]
    fn map_transaction_lookup_error(
        tx_id: TxId,
        error: zinder_client::IndexerError,
    ) -> ChainSourceError {
        match error {
            zinder_client::IndexerError::CanonicalHistoryUnavailable {
                first_available_height,
            } => ChainSourceError::TransactionAbsenceUnprovable {
                tx_id,
                first_available_height: Some(BlockHeight::from(first_available_height.value())),
            },
            zinder_client::IndexerError::TransactionAbsenceUnverified { .. } => {
                ChainSourceError::TransactionAbsenceUnprovable {
                    tx_id,
                    first_available_height: None,
                }
            }
            other => Self::map_indexer_error(other),
        }
    }

    fn pinned_result<T>(
        operation_result: Result<T, zinder_client::IndexerError>,
    ) -> Result<T, ChainSourceError> {
        match operation_result {
            Ok(output) => Ok(output),
            Err(error) => Err(Self::map_indexer_error(error)),
        }
    }

    /// Capabilities an epoch from this source promises for the reads that follow it.
    #[cfg_attr(
        not(feature = "zinder-history-proofs"),
        allow(
            clippy::unused_self,
            reason = "only a source with a history anchor changes the required set"
        )
    )]
    fn epoch_capabilities(&self) -> &'static [Capability] {
        #[cfg(feature = "zinder-history-proofs")]
        if self.history_anchor.is_some() {
            return &REQUIRED_ANCHORED_EPOCH_CAPABILITIES;
        }
        &REQUIRED_SYNC_CAPABILITIES
    }

    async fn require_compact_range(
        &self,
        block_range: BlockHeightRange,
    ) -> Result<(), ChainSourceError> {
        #[cfg(feature = "zinder-history-proofs")]
        if let Some(anchor) = &self.history_anchor {
            Self::require_provable_height(anchor, block_range.end_height())?;
            return self
                .ensure_capabilities(&[
                    Capability::CompactBlockRange,
                    Capability::CompactBlockIronwood,
                    Capability::VisibleTipPin,
                ])
                .await;
        }
        #[cfg(not(feature = "zinder-history-proofs"))]
        let _ = block_range;
        self.ensure_capabilities(&REQUIRED_SYNC_CAPABILITIES).await
    }

    fn pinned_epoch(
        &self,
        chain_epoch: ChainEpoch,
    ) -> Result<ZinderVisibleTipPin, ChainSourceError> {
        if chain_epoch.network() != self.network {
            return Err(ChainSourceError::NetworkMismatch {
                chain_source_network: self.network,
                requested_network: chain_epoch.network(),
            });
        }
        let visible_tip = chain_epoch.visible_tip();
        Ok(ZinderVisibleTipPin::new(
            ZinderBlockHeight::new(visible_tip.height.as_u32()),
            zinder_core::BlockHash::from_bytes(*visible_tip.hash.as_bytes()),
        ))
    }
}

#[cfg(feature = "zinder-history-proofs")]
impl ZinderChainSource {
    /// Proves every tree state this source reads under an independent checkpoint.
    ///
    /// Choose a block your host trusts, such as a bundled checkpoint or a block
    /// reported by your own node. The server must have that block on its chain.
    /// Each [`ChainSource::tree_state_at`] read uses the supplied epoch and must
    /// be at or after Heartwood and strictly below the anchor.
    /// [`ChainSource::scan_boundary_states`] proves both of its states with one
    /// proof under that epoch.
    ///
    /// For wallet creation or reset, choose an anchor **above the birthday**.
    /// Pass this source to account setup, then to `Wallet::scan_pending_birthday`.
    /// Setup proves the preceding block and records tree sizes. The first scan
    /// installs the frontiers and checks the resulting block and roots against
    /// a second proven state before committing. A `ChainIndex` reader with proof,
    /// tree-state, visible-tip, pin, and compact-block support is sufficient.
    /// Repeat the pending scan call after reopening. It reads no blocks once
    /// setup is complete. Ordinary sync refuses to bypass a pending scan.
    ///
    /// A busy source or expired pin can restart setup once with the same anchor.
    /// For calls with an explicit epoch, acquire a fresh epoch yourself if it
    /// expires. A failed proof never falls back to an unchecked tree state.
    ///
    /// This source cannot follow the live tip. Use a separate source for
    /// `Wallet::sync` or `SyncDriver`. Ordinary Zinder sync requires `WalletIndex`
    /// for transparent UTXOs. If this endpoint supports both services, retain
    /// an unanchored clone for sync. An unanchored source trusts the endpoint
    /// for subsequent tree states. The proof does not check transaction
    /// completeness or select the best chain.
    ///
    /// Mainnet and Testnet use the SDK's activation schedule. Configure Regtest
    /// with the trusted activation heights in [`Network::Regtest`].
    ///
    /// ```no_run
    /// # use zally_chain::{BlockId, ChainSourceError, ZinderChainSource, ZinderRemoteOptions};
    /// # use zally_core::Network;
    /// # fn sources(checkpoint: BlockId) -> Result<(), ChainSourceError> {
    /// let chain = ZinderChainSource::connect_remote(ZinderRemoteOptions {
    ///     endpoint: "https://wallet.zfnd.org".to_owned(),
    ///     network: Network::Mainnet,
    /// })?;
    /// let birthday_chain = chain.clone().with_history_anchor(checkpoint)?;
    /// # let _ = birthday_chain;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ChainSourceError::NetworkMismatch`] for a network without an activation
    /// schedule.
    pub fn with_history_anchor(self, trusted_anchor: BlockId) -> Result<Self, ChainSourceError> {
        let anchor = history_anchor(self.network, trusted_anchor)?;
        Ok(Self {
            history_anchor: Some(Arc::new(anchor)),
            ..self
        })
    }

    /// Authenticates every shielded compact scan under an independent checkpoint.
    ///
    /// Pass this source to account setup, the pending birthday scan, and queued
    /// scans below the checkpoint. Recreate it with the same policy after a
    /// restart. Each range checks both boundary states, every shielded field,
    /// and every block identity before yielding any blocks. A missing capability
    /// or failed check stops the scan. Transparent data and fees are omitted.
    ///
    /// # Errors
    ///
    /// Returns a network mismatch for a network without an activation schedule.
    pub fn with_authenticated_scans(
        self,
        trusted_anchor: BlockId,
    ) -> Result<Self, ChainSourceError> {
        Ok(Self {
            is_scan_authenticated: true,
            ..self.with_history_anchor(trusted_anchor)?
        })
    }

    async fn require_authenticated_scans(&self) -> Result<(), ChainSourceError> {
        self.ensure_capabilities(&[
            Capability::CompactBlockRange,
            Capability::CompactBlockWitnesses,
        ])
        .await
    }

    async fn authenticated_scan(
        &self,
        chain_epoch: ChainEpoch,
        range: BlockHeightRange,
    ) -> Result<crate::AnchoredScan, ChainSourceError> {
        let anchor =
            self.history_anchor
                .as_deref()
                .ok_or(ChainSourceError::UnsupportedResponse {
                    response: "an authenticated scan requires a trusted block",
                })?;
        let pin = self.pinned_epoch(chain_epoch)?;
        Self::require_provable_height(anchor, range.end_height())?;
        self.require_authenticated_scans().await?;
        self.ensure_capabilities(&REQUIRED_ANCHORED_EPOCH_CAPABILITIES)
            .await?;
        let start = range.start_height().as_u32();
        let heights = ZinderBlockHeightRange::inclusive(
            ZinderBlockHeight::new(start),
            ZinderBlockHeight::new(range.end_height().as_u32()),
        );
        let scan = self
            .inner
            .authenticated_scan(heights, anchor, Some(pin))
            .await
            .map_err(|error| Self::map_history_error(anchor.block(), error))?;
        let (prior, blocks, end) = scan.into_parts();
        let prior_height = BlockHeight::from(start.saturating_sub(1));
        let prior = self.decode_verified_tree_state(anchor, prior_height, &prior)?;
        let end = self.decode_verified_tree_state(anchor, range.end_height(), &end)?;
        let blocks = futures_util::stream::iter(blocks).map(|block| decode_compact_block(&block));
        Ok(crate::AnchoredScan {
            prior,
            blocks: Box::pin(blocks),
            end,
        })
    }

    /// Returns the tree state at `block_height`, proven against a block the caller trusts.
    ///
    /// The one-off form of [`Self::with_history_anchor`]: it proves one state under the
    /// endpoint's current epoch instead of a [`ChainEpoch`] the caller pinned, and needs the
    /// same endpoint capabilities. `block_height` must be at or after Heartwood activation
    /// and below `trusted_anchor`. [`ChainSource::tree_state_at`] on a source without a
    /// history anchor remains the unverified read.
    ///
    /// # Errors
    ///
    /// Fails closed and never returns an unproven state.
    /// [`ChainSourceError::HistoryAnchorNotAbove`] reports an anchor at or below
    /// `block_height`, [`ChainSourceError::HistoryAnchorUnavailable`] an anchor the endpoint
    /// does not serve, and [`ChainSourceError::CapabilitiesUnavailable`] an endpoint without
    /// history proofs, tree states, or visible-tip pins. A height before Heartwood activation
    /// returns [`ChainSourceError::Indexer`] with a `not_retryable` posture. A proof or state
    /// that fails verification returns [`ChainSourceError::Indexer`] with a
    /// `requires_operator` posture.
    pub async fn verified_tree_state_at(
        &self,
        block_height: BlockHeight,
        trusted_anchor: BlockId,
    ) -> Result<TreeStateArtifact, ChainSourceError> {
        let anchor = history_anchor(self.network, trusted_anchor)?;
        self.read_verified_tree_state(&anchor, block_height, None)
            .await
    }

    fn require_provable_height(
        anchor: &zinder_client::HistoryAnchor,
        block_height: BlockHeight,
    ) -> Result<(), ChainSourceError> {
        let anchor_height = BlockHeight::from(anchor.block().height.value());
        if anchor_height <= block_height {
            return Err(ChainSourceError::HistoryAnchorNotAbove {
                block_height,
                anchor_height,
            });
        }
        Ok(())
    }

    async fn read_verified_tree_state(
        &self,
        anchor: &zinder_client::HistoryAnchor,
        block_height: BlockHeight,
        at_epoch: Option<ZinderVisibleTipPin>,
    ) -> Result<TreeStateArtifact, ChainSourceError> {
        Self::require_provable_height(anchor, block_height)?;
        self.ensure_capabilities(&REQUIRED_VERIFIED_TREE_STATE_CAPABILITIES)
            .await?;
        let verified = self
            .inner
            .verified_tree_state_at(
                ZinderBlockHeight::new(block_height.as_u32()),
                anchor,
                at_epoch,
            )
            .await
            .map_err(|error| Self::map_history_error(anchor.block(), error))?;
        self.decode_verified_tree_state(anchor, block_height, &verified)
    }

    /// Proves both scan boundaries with one history proof under the wallet's pin.
    async fn read_verified_boundary_states(
        &self,
        anchor: &zinder_client::HistoryAnchor,
        [prior_height, end_height]: [BlockHeight; 2],
        at_epoch: ZinderVisibleTipPin,
    ) -> Result<(TreeStateArtifact, TreeStateArtifact), ChainSourceError> {
        Self::require_provable_height(anchor, prior_height)?;
        Self::require_provable_height(anchor, end_height)?;
        self.ensure_capabilities(&REQUIRED_VERIFIED_TREE_STATE_CAPABILITIES)
            .await?;
        let heights = [prior_height, end_height]
            .map(|block_height| ZinderBlockHeight::new(block_height.as_u32()));
        let verified = self
            .inner
            .verified_tree_states_at(&heights, anchor, Some(at_epoch))
            .await
            .map_err(|error| Self::map_history_error(anchor.block(), error))?;
        let [prior, end] =
            <[zinder_client::VerifiedTreeState; 2]>::try_from(verified).map_err(|_| {
                ChainSourceError::UnsupportedResponse {
                    response: "verified tree states differ in number from the requested heights",
                }
            })?;
        Ok((
            self.decode_verified_tree_state(anchor, prior_height, &prior)?,
            self.decode_verified_tree_state(anchor, end_height, &end)?,
        ))
    }

    fn decode_verified_tree_state(
        &self,
        anchor: &zinder_client::HistoryAnchor,
        block_height: BlockHeight,
        verified: &zinder_client::VerifiedTreeState,
    ) -> Result<TreeStateArtifact, ChainSourceError> {
        let proven = verified.block();
        if proven.anchor() != anchor.block()
            || proven.block_id().height.value() != block_height.as_u32()
        {
            return Err(ChainSourceError::UnsupportedResponse {
                response: "verified tree state proven for another block or anchor",
            });
        }
        decode_tree_state(verified.state(), block_height, self.network)
    }

    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "IndexerError is non-exhaustive; every other error keeps the shared mapping"
    )]
    fn map_history_error(
        anchor: zinder_core::BlockId,
        error: zinder_client::IndexerError,
    ) -> ChainSourceError {
        match error {
            zinder_client::IndexerError::AuthenticatedScanTooLarge => {
                ChainSourceError::ScanRangeTooLarge
            }
            zinder_client::IndexerError::RemoteFailure {
                reason: zinder_client::ErrorReason::HistoryAnchorUnavailable,
                ..
            } => ChainSourceError::HistoryAnchorUnavailable {
                anchor_height: BlockHeight::from(anchor.height.value()),
                anchor_hash: BlockHash::from_bytes(anchor.hash.as_bytes()),
            },
            other => Self::map_indexer_error(other),
        }
    }
}

/// Builds the anchor a history proof is checked against, with the activation schedule of
/// the wallet's own network and never one the endpoint reports.
#[cfg(feature = "zinder-history-proofs")]
fn history_anchor(
    network: Network,
    trusted_anchor: BlockId,
) -> Result<zinder_client::HistoryAnchor, ChainSourceError> {
    let zinder_network = zally_network_to_zinder(network)?;
    let block = zinder_core::BlockId::new(
        ZinderBlockHeight::new(trusted_anchor.height.as_u32()),
        zinder_core::BlockHash::from_bytes(*trusted_anchor.hash.as_bytes()),
    );
    let anchor = if let Network::Regtest(local) = network {
        zinder_client::HistoryAnchor::with_activations(block, regtest_activations(&local)?)
    } else {
        zinder_client::HistoryAnchor::new(zinder_network, block)?
    };
    Ok(anchor)
}

#[cfg(feature = "zinder-history-proofs")]
fn regtest_activations(
    local: &zcash_protocol::local_consensus::LocalNetwork,
) -> Result<zinder_core::NetworkUpgradeActivations, ChainSourceError> {
    let activations = zcash_protocol::consensus::UPGRADES_IN_ORDER
        .iter()
        .filter_map(|&upgrade| {
            let activation_height = local.activation_height(upgrade)?;
            Some(zinder_core::NetworkUpgradeActivation {
                branch_id: zinder_core::ConsensusBranchId::new(u32::from(upgrade.branch_id())),
                activation_height: ZinderBlockHeight::new(u32::from(activation_height)),
                name: upgrade.to_string(),
            })
        })
        .collect();
    zinder_core::NetworkUpgradeActivations::new(ZinderNetwork::ZcashRegtest, activations).map_err(
        |error| {
            ChainSourceError::Indexer(zinder_client::IndexerError::InvalidRequest {
                reason: format!("regtest activation schedule: {error}"),
            })
        },
    )
}

#[async_trait]
impl ChainSource for ZinderChainSource {
    fn network(&self) -> Network {
        self.network
    }

    #[cfg(feature = "zinder-history-proofs")]
    fn history_anchor(&self) -> Option<BlockId> {
        self.history_anchor.as_ref().map(|anchor| {
            let block = anchor.block();
            BlockId {
                height: BlockHeight::from(block.height.value()),
                hash: BlockHash::from_bytes(block.hash.as_bytes()),
            }
        })
    }

    async fn current_epoch(&self) -> Result<ChainEpoch, ChainSourceError> {
        self.ensure_capabilities(self.epoch_capabilities()).await?;
        #[cfg(feature = "zinder-history-proofs")]
        if self.is_scan_authenticated {
            self.require_authenticated_scans().await?;
        }
        translate_chain_epoch(self.inner.current_epoch().await?, self.network)
    }

    async fn compact_blocks(
        &self,
        chain_epoch: ChainEpoch,
        block_range: BlockHeightRange,
    ) -> Result<CompactBlockStream, ChainSourceError> {
        #[cfg(feature = "zinder-history-proofs")]
        if self.is_scan_authenticated {
            return Ok(self
                .authenticated_scan(chain_epoch, block_range)
                .await?
                .blocks);
        }
        self.require_compact_range(block_range).await?;
        let epoch = self.pinned_epoch(chain_epoch)?;
        let zinder_range = ZinderBlockHeightRange::inclusive(
            ZinderBlockHeight::new(block_range.start_height().as_u32()),
            ZinderBlockHeight::new(block_range.end_height().as_u32()),
        );
        let stream = Self::pinned_result(
            self.inner
                .compact_blocks_in_range(zinder_range, Some(epoch))
                .await,
        )?;

        let mapped = stream.map(move |stream_item| match stream_item {
            Ok(artifact) => decode_compact_block(&artifact),
            Err(error) => Err(Self::map_indexer_error(error)),
        });
        Ok(Box::pin(mapped) as CompactBlockStream)
    }

    async fn tree_state_at(
        &self,
        chain_epoch: ChainEpoch,
        block_height: BlockHeight,
    ) -> Result<TreeStateArtifact, ChainSourceError> {
        #[cfg(feature = "zinder-history-proofs")]
        if let Some(anchor) = &self.history_anchor {
            let epoch = self.pinned_epoch(chain_epoch)?;
            return self
                .read_verified_tree_state(anchor, block_height, Some(epoch))
                .await;
        }
        self.ensure_capabilities(&REQUIRED_SYNC_CAPABILITIES)
            .await?;
        let epoch = self.pinned_epoch(chain_epoch)?;
        let artifact = Self::pinned_result(
            self.inner
                .tree_state_at(ZinderBlockHeight::new(block_height.as_u32()), Some(epoch))
                .await,
        )?;
        decode_tree_state(&artifact, block_height, self.network)
    }

    #[cfg(feature = "zinder-history-proofs")]
    async fn anchored_scan(
        &self,
        chain_epoch: ChainEpoch,
        range: BlockHeightRange,
    ) -> Result<crate::AnchoredScan, ChainSourceError> {
        if self.is_scan_authenticated {
            return self.authenticated_scan(chain_epoch, range).await;
        }
        crate::source::read_anchored_scan(self, chain_epoch, range).await
    }

    async fn scan_boundary_states(
        &self,
        chain_epoch: ChainEpoch,
        prior_height: BlockHeight,
        end_height: BlockHeight,
    ) -> Result<(TreeStateArtifact, TreeStateArtifact), ChainSourceError> {
        if prior_height == end_height {
            let state = self.tree_state_at(chain_epoch, prior_height).await?;
            return Ok((state.clone(), state));
        }
        #[cfg(feature = "zinder-history-proofs")]
        if let Some(anchor) = &self.history_anchor {
            let epoch = self.pinned_epoch(chain_epoch)?;
            return self
                .read_verified_boundary_states(anchor, [prior_height, end_height], epoch)
                .await;
        }
        let prior = self.tree_state_at(chain_epoch, prior_height).await?;
        let end = self.tree_state_at(chain_epoch, end_height).await?;
        Ok((prior, end))
    }

    async fn subtree_roots(
        &self,
        chain_epoch: ChainEpoch,
        pool: ShieldedPool,
        start_index: SubtreeIndex,
        max_count: u32,
    ) -> Result<Vec<SubtreeRoot>, ChainSourceError> {
        self.ensure_capabilities(&REQUIRED_SYNC_CAPABILITIES)
            .await?;
        let epoch = self.pinned_epoch(chain_epoch)?;
        let bounded = max_count.clamp(1, DEFAULT_SUBTREE_PAGE_SIZE);
        let max_entries = NonZeroU32::new(bounded).unwrap_or(NonZeroU32::MIN);
        let range = ZinderSubtreeRootRange::new(
            zally_pool_to_zinder(pool),
            ZinderSubtreeRootIndex::new(start_index.0),
            max_entries,
        );
        let artifacts =
            Self::pinned_result(self.inner.subtree_roots_in_range(range, Some(epoch)).await)?;
        Ok(artifacts
            .into_iter()
            .map(|artifact| SubtreeRoot {
                index: SubtreeIndex(artifact.subtree_index.value()),
                root_bytes: artifact.root_hash.as_bytes(),
                completing_block_height: BlockHeight::from(
                    artifact.completing_block_height.value(),
                ),
            })
            .collect())
    }

    async fn transaction_status(
        &self,
        chain_epoch: ChainEpoch,
        tx_id: TxId,
    ) -> Result<TransactionStatus, ChainSourceError> {
        let epoch = self.pinned_epoch(chain_epoch)?;
        self.ensure_capabilities(&[Capability::Transaction]).await?;
        let zinder_id = ZinderTransactionId::from_bytes(*tx_id.as_bytes());
        let status = self
            .inner
            .transaction_by_id(zinder_id, Some(epoch))
            .await
            .map_err(|error| Self::map_transaction_lookup_error(tx_id, error))?;
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "non_exhaustive zinder tx statuses fail closed on unknown variants"
        )]
        let translated = match status {
            ZinderTxStatus::Mined(mined) => TransactionStatus::Confirmed {
                tx_id,
                confirmed_at_height: BlockHeight::from(mined.location.block_height.value()),
            },
            ZinderTxStatus::InMempool(_) => TransactionStatus::InMempool { tx_id },
            ZinderTxStatus::NotFound => TransactionStatus::NotFound,
            _ => {
                return Err(ChainSourceError::UnsupportedResponse {
                    response: "TransactionStatus",
                });
            }
        };
        Ok(translated)
    }

    async fn mined_transaction(
        &self,
        chain_epoch: ChainEpoch,
        tx_id: TxId,
    ) -> Result<Option<MinedTransaction>, ChainSourceError> {
        let epoch = self.pinned_epoch(chain_epoch)?;
        self.ensure_capabilities(&[Capability::Transaction]).await?;
        let zinder_id = ZinderTransactionId::from_bytes(*tx_id.as_bytes());
        let status = self
            .inner
            .transaction_by_id(zinder_id, Some(epoch))
            .await
            .map_err(|error| Self::map_transaction_lookup_error(tx_id, error))?;
        translate_mined_transaction(self.network, tx_id, status)
    }

    async fn transparent_utxos(
        &self,
        chain_epoch: ChainEpoch,
        script_pub_key_bytes: &[u8],
    ) -> Result<Vec<TransparentUtxo>, ChainSourceError> {
        self.ensure_capabilities(&[Capability::TransparentAddressUnspentOutputs])
            .await?;
        let epoch = self.pinned_epoch(chain_epoch)?;
        let query = TransparentAddressUnspentOutputsQuery {
            lock_hash: TransparentLockHash::of_script_pub_key(script_pub_key_bytes),
            start_height: ZinderBlockHeight::new(0),
            at_epoch: Some(epoch),
        };
        let mut stream =
            Self::pinned_result(self.inner.transparent_address_unspent_outputs(query).await)?;
        let mut utxos = Vec::new();
        while let Some(stream_item) = stream.next().await {
            let output = match stream_item {
                Ok(chunk) => {
                    if chunk.chain_epoch.pin() != epoch {
                        return Err(ChainSourceError::ChainEpochPinUnavailable);
                    }
                    chunk.output
                }
                Err(error) => {
                    return Err(Self::map_indexer_error(error));
                }
            };
            let tx_id = TxId::from_bytes(output.outpoint.transaction_id.as_bytes());
            let value_zat = Zatoshis::try_from(output.value_zat).map_err(|error| {
                ChainSourceError::MalformedTransparentUtxoSet {
                    reason: format!(
                        "outpoint {tx_id}:{} has invalid value_zat {}: {error}",
                        output.outpoint.output_index, output.value_zat
                    ),
                }
            })?;
            let script_pub_key_bytes = match output.lock {
                zinder_core::TransparentLock::Script { script_pub_key } => script_pub_key,
                zinder_core::TransparentLock::PostQuantum { .. } => {
                    return Err(ChainSourceError::MalformedTransparentUtxoSet {
                        reason: format!(
                            "outpoint {tx_id}:{} answered a script lookup with a post-quantum lock",
                            output.outpoint.output_index
                        ),
                    });
                }
            };
            utxos.push(TransparentUtxo {
                tx_id,
                output_index: output.outpoint.output_index,
                value_zat,
                confirmed_at_height: BlockHeight::from(output.block_height.value()),
                script_pub_key_bytes,
            });
        }
        Ok(utxos)
    }

    async fn chain_event_envelopes(
        &self,
        start: ChainEventStreamStart,
    ) -> Result<ChainEventEnvelopeStream, ChainSourceError> {
        self.ensure_capabilities(&[Capability::ChainEvents]).await?;
        let inner = self.inner.clone();
        let zinder_start = match start {
            ChainEventStreamStart::AfterCursor(cursor) => ZinderEventStreamStart::AfterCursor(
                ZinderChainEventCursor::from_bytes(cursor.into_bytes()),
            ),
            ChainEventStreamStart::EarliestRetained => ZinderEventStreamStart::EarliestRetained,
            ChainEventStreamStart::LiveTail => ZinderEventStreamStart::LiveTail,
        };
        let stream = inner
            .chain_events(zinder_start)
            .await
            .map_err(Self::map_indexer_error)?;
        let network = self.network;
        let mapped = stream.map(move |envelope_result| match envelope_result {
            Ok(envelope) => translate_chain_event_envelope(&envelope, network),
            Err(err) => Err(Self::map_indexer_error(err)),
        });
        Ok(Box::pin(mapped) as ChainEventEnvelopeStream)
    }

    async fn reorg_window_blocks(&self) -> Result<u32, ChainSourceError> {
        Ok(self.server_descriptor().await?.reorg_window_blocks)
    }
}

/// Keeps a transaction lookup's answer only when a canonical block holds the transaction and
/// the source kept its exact bytes.
fn translate_mined_transaction(
    network: Network,
    tx_id: TxId,
    status: ZinderTxStatus,
) -> Result<Option<MinedTransaction>, ChainSourceError> {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "non_exhaustive zinder tx statuses fail closed on unknown variants"
    )]
    match status {
        ZinderTxStatus::Mined(mined) => {
            let raw_tx_bytes = mined
                .raw_transaction_bytes
                .ok_or(ChainSourceError::TransactionBytesUnavailable { tx_id })?;
            let block = BlockId {
                height: BlockHeight::from(mined.location.block_height.value()),
                hash: BlockHash::from_bytes(mined.location.block_hash.as_bytes()),
            };
            MinedTransaction::new(network, tx_id, block, raw_tx_bytes)
                .map(Some)
                .map_err(|source| ChainSourceError::MalformedTransaction { tx_id, source })
        }
        ZinderTxStatus::InMempool(_) | ZinderTxStatus::NotFound => Ok(None),
        _ => Err(ChainSourceError::UnsupportedResponse {
            response: "TransactionStatus",
        }),
    }
}

fn translate_chain_event_envelope(
    envelope: &ZinderChainEventEnvelope,
    expected_network: Network,
) -> Result<ChainEventEnvelope, ChainSourceError> {
    let chain_epoch = translate_chain_epoch(envelope.chain_epoch, expected_network)?;
    if BlockHeight::from(envelope.settled_tip_height.value()) != chain_epoch.settled_tip().height {
        return Err(ChainSourceError::UnsupportedResponse {
            response: "chain-event envelope settled tip differs from its epoch",
        });
    }
    let event = translate_chain_event(envelope, expected_network)?;
    let committed_epoch = match &event {
        ChainEvent::ChainCommitted { committed } | ChainEvent::ChainReorged { committed, .. } => {
            committed.chain_epoch
        }
    };
    if committed_epoch != chain_epoch {
        return Err(ChainSourceError::UnsupportedResponse {
            response: "chain-event committed epoch differs from its envelope epoch",
        });
    }
    Ok(ChainEventEnvelope::new(
        ChainEventCursor::from_bytes(envelope.cursor.as_bytes().to_vec()),
        envelope.event_sequence,
        chain_epoch,
        event,
    ))
}

#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "non_exhaustive zinder chain events fail closed on unknown variants"
)]
fn translate_chain_event(
    envelope: &ZinderChainEventEnvelope,
    expected_network: Network,
) -> Result<ChainEvent, ChainSourceError> {
    match &envelope.event {
        ZinderChainEvent::ChainCommitted { committed } => Ok(ChainEvent::ChainCommitted {
            committed: ChainEpochCommitted {
                chain_epoch: translate_chain_epoch(committed.chain_epoch, expected_network)?,
                block_range: zinder_range_to_zally(committed.block_range)?,
            },
        }),
        ZinderChainEvent::ChainReorged {
            reverted,
            committed,
        } => Ok(ChainEvent::ChainReorged {
            reverted: ChainRangeReverted {
                chain_epoch: translate_chain_epoch(reverted.chain_epoch, expected_network)?,
                block_range: zinder_range_to_zally(reverted.block_range)?,
            },
            committed: ChainEpochCommitted {
                chain_epoch: translate_chain_epoch(committed.chain_epoch, expected_network)?,
                block_range: zinder_range_to_zally(committed.block_range)?,
            },
        }),
        _ => Err(ChainSourceError::UnsupportedResponse {
            response: "ChainEvent",
        }),
    }
}

fn translate_chain_epoch(
    epoch: zinder_core::ChainEpoch,
    expected_network: Network,
) -> Result<ChainEpoch, ChainSourceError> {
    let actual_network = zinder_network_to_zally(epoch.network, expected_network)?;
    if actual_network != expected_network {
        return Err(ChainSourceError::NetworkMismatch {
            chain_source_network: actual_network,
            requested_network: expected_network,
        });
    }
    ChainEpoch::new(
        ChainEpochId::new(epoch.id.value()),
        actual_network,
        BlockId {
            height: BlockHeight::from(epoch.visible_tip_height.value()),
            hash: BlockHash::from_bytes(epoch.visible_tip_hash.as_bytes()),
        },
        BlockId {
            height: BlockHeight::from(epoch.settled_tip_height.value()),
            hash: BlockHash::from_bytes(epoch.settled_tip_hash.as_bytes()),
        },
    )
    .ok_or(ChainSourceError::UnsupportedResponse {
        response: "ChainEpoch(settled_tip_above_visible_tip)",
    })
}

#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "unknown future Zinder networks fail closed instead of inheriting configured parameters"
)]
fn zinder_network_to_zally(
    network: ZinderNetwork,
    expected_network: Network,
) -> Result<Network, ChainSourceError> {
    let actual_network = match network {
        ZinderNetwork::ZcashMainnet => Network::Mainnet,
        ZinderNetwork::ZcashTestnet => Network::Testnet,
        ZinderNetwork::ZcashRegtest => match expected_network {
            Network::Regtest(_) => expected_network,
            _ => Network::regtest(),
        },
        _ => {
            return Err(ChainSourceError::UnsupportedResponse {
                response: "ChainEpoch.network",
            });
        }
    };
    if actual_network != expected_network {
        return Err(ChainSourceError::NetworkMismatch {
            chain_source_network: actual_network,
            requested_network: expected_network,
        });
    }
    Ok(actual_network)
}

#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "non_exhaustive Zally networks map unknown variants to NetworkMismatch"
)]
fn zally_network_to_zinder(network: Network) -> Result<ZinderNetwork, ChainSourceError> {
    match network {
        Network::Mainnet => Ok(ZinderNetwork::ZcashMainnet),
        Network::Testnet => Ok(ZinderNetwork::ZcashTestnet),
        Network::Regtest(_) => Ok(ZinderNetwork::ZcashRegtest),
        _ => Err(ChainSourceError::NetworkMismatch {
            chain_source_network: network,
            requested_network: network,
        }),
    }
}

const fn zally_pool_to_zinder(pool: ShieldedPool) -> ZinderShieldedProtocol {
    match pool {
        ShieldedPool::Sapling => ZinderShieldedProtocol::Sapling,
        ShieldedPool::Orchard => ZinderShieldedProtocol::Orchard,
        ShieldedPool::Ironwood => ZinderShieldedProtocol::Ironwood,
    }
}

fn zinder_range_to_zally(
    range: ZinderBlockHeightRange,
) -> Result<BlockHeightRange, ChainSourceError> {
    BlockHeightRange::new(
        BlockHeight::from(range.start.value()),
        BlockHeight::from(range.end.value()),
    )
    .ok_or(ChainSourceError::UnsupportedResponse {
        response: "reversed Zinder block-height range",
    })
}

fn decode_compact_block(
    artifact: &zinder_core::CompactBlock,
) -> Result<CompactBlockArtifact, ChainSourceError> {
    let block_height = BlockHeight::from(artifact.height().value());
    let transactions = artifact
        .transactions()
        .iter()
        .map(|transaction| compact_transaction(transaction, block_height))
        .collect::<Result<Vec<_>, _>>()?;
    let metadata = artifact.chain_metadata();
    Ok(CompactBlockArtifact {
        height: BlockHeight::from(artifact.height().value()),
        block_hash: BlockHash::from_bytes(artifact.block_hash().as_bytes()),
        previous_block_hash: BlockHash::from_bytes(artifact.previous_block_hash().as_bytes()),
        block_time_seconds: artifact.time(),
        transactions,
        chain_metadata: CompactChainMetadata {
            sapling_commitment_tree_size: metadata.sapling_commitment_tree_size,
            orchard_commitment_tree_size: metadata.orchard_commitment_tree_size,
            ironwood_commitment_tree_size: metadata.ironwood_commitment_tree_size,
        },
    })
}

fn compact_transaction(
    transaction: &zinder_core::CompactTransaction,
    block_height: BlockHeight,
) -> Result<CompactTransaction, ChainSourceError> {
    let fee_zat = transaction
        .data
        .fee_zat
        .map(Zatoshis::try_from)
        .transpose()
        .map_err(|error| ChainSourceError::MalformedCompactBlock {
            block_height,
            reason: error.to_string(),
        })?;
    let transparent_outputs = transaction
        .data
        .transparent_outputs
        .iter()
        .map(|output| {
            Ok(CompactTransparentOutput {
                value_zat: Zatoshis::try_from(output.value_zat).map_err(|error| {
                    ChainSourceError::MalformedCompactBlock {
                        block_height,
                        reason: error.to_string(),
                    }
                })?,
                script_pub_key_bytes: output.script_pub_key.clone(),
            })
        })
        .collect::<Result<Vec<_>, ChainSourceError>>()?;
    Ok(CompactTransaction {
        index: transaction.index,
        tx_id: TxId::from_bytes(transaction.transaction_id.as_bytes()),
        fee_zat,
        sapling_spends: transaction
            .data
            .sapling_spends
            .iter()
            .map(|spend| CompactSaplingSpend {
                nullifier_bytes: spend.nullifier,
            })
            .collect(),
        sapling_outputs: transaction
            .data
            .sapling_outputs
            .iter()
            .map(|output| CompactSaplingOutput {
                commitment_bytes: output.commitment,
                ephemeral_key_bytes: output.ephemeral_key,
                ciphertext_bytes: output.ciphertext,
            })
            .collect(),
        orchard_actions: transaction
            .data
            .orchard_actions
            .iter()
            .map(compact_shielded_action)
            .collect(),
        ironwood_actions: transaction
            .data
            .ironwood_actions
            .iter()
            .map(compact_shielded_action)
            .collect(),
        transparent_inputs: transaction
            .data
            .transparent_inputs
            .iter()
            .map(|input| CompactTransparentInput {
                previous_tx_id: TxId::from_bytes(input.previous_transaction_id.as_bytes()),
                previous_output_index: input.previous_output_index,
            })
            .collect(),
        transparent_outputs,
    })
}

fn compact_shielded_action(action: &zinder_core::CompactShieldedAction) -> CompactShieldedAction {
    CompactShieldedAction {
        nullifier_bytes: action.nullifier,
        commitment_bytes: action.commitment,
        ephemeral_key_bytes: action.ephemeral_key,
        ciphertext_bytes: action.ciphertext,
    }
}

/// Translates Zinder's stored `z_gettreestate` JSON payload into Zally's source-neutral
/// [`TreeStateArtifact`].
///
/// Zinder stores Zebra's `z_gettreestate` JSON response verbatim. The fields map directly:
/// `height`, `hash`, and `time` are top-level. Each pool's
/// `commitments.finalState` hex becomes its serialized frontier bytes; the storage boundary
/// later performs the librustzcash conversion.
fn decode_tree_state(
    artifact: &ZinderTreeStateArtifact,
    requested_height: BlockHeight,
    network: Network,
) -> Result<TreeStateArtifact, ChainSourceError> {
    let artifact_height = BlockHeight::from(artifact.height.value());
    if artifact_height != requested_height {
        return Err(ChainSourceError::TreeStateAnchorHeightMismatch {
            requested_height,
            returned_height: artifact_height,
        });
    }
    let parsed: serde_json::Value =
        serde_json::from_slice(&artifact.payload_bytes).map_err(|err| {
            ChainSourceError::MalformedCompactBlock {
                block_height: requested_height,
                reason: format!("zinder tree-state payload is not JSON: {err}"),
            }
        })?;

    let sapling_final_state_bytes = pool_final_state(
        &parsed,
        "sapling",
        NetworkUpgrade::Sapling,
        requested_height,
        network,
    )?;
    let orchard_final_state_bytes = pool_final_state(
        &parsed,
        "orchard",
        NetworkUpgrade::Nu5,
        requested_height,
        network,
    )?;
    let ironwood_final_state_bytes = pool_final_state(
        &parsed,
        "ironwood",
        NetworkUpgrade::Nu6_3,
        requested_height,
        network,
    )?;

    Ok(TreeStateArtifact {
        network,
        height: artifact_height,
        block_hash: BlockHash::from_bytes(artifact.block_hash.as_bytes()),
        block_time_seconds: artifact.block_time_seconds,
        sapling_final_state_bytes,
        orchard_final_state_bytes,
        ironwood_final_state_bytes,
    })
}

/// Reads one pool's `finalState` frontier from the tree-state JSON.
///
/// A missing or empty frontier is only valid below the pool's activation height, where no
/// commitment tree exists yet. At or above activation the frontier seeds the scan's starting
/// position, so defaulting it silently would build a tree whose root can never reconverge
/// with the chain; the mismatch would later surface as a root divergence blamed on the scan.
fn pool_final_state(
    parsed: &serde_json::Value,
    pool: &str,
    upgrade: NetworkUpgrade,
    height: BlockHeight,
    network: Network,
) -> Result<Vec<u8>, ChainSourceError> {
    let final_state = parsed
        .pointer(&format!("/{pool}/commitments/finalState"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if final_state.is_empty() {
        let is_pool_active = network
            .to_parameters()
            .activation_height(upgrade)
            .map(BlockHeight::from)
            .is_some_and(|activation| height >= activation);
        if is_pool_active {
            return Err(ChainSourceError::MalformedCompactBlock {
                block_height: height,
                reason: format!(
                    "tree-state JSON missing `{pool}` finalState with the pool active at this height"
                ),
            });
        }
    }
    hex::decode(final_state).map_err(|error| ChainSourceError::MalformedCompactBlock {
        block_height: height,
        reason: format!("tree-state JSON `{pool}` finalState is not hexadecimal: {error}"),
    })
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "tests panic on fixture decode outcomes that contradict the case under test"
)]
mod tests {
    use super::*;
    use zinder_core::{
        BlockHash as ZinderBlockHash, BlockId as ZinderBlockId, CompactBlock as ZinderCompactBlock,
        CompactChainMetadata as ZinderCompactChainMetadata,
        CompactSaplingOutput as ZinderCompactSaplingOutput,
        CompactSaplingSpend as ZinderCompactSaplingSpend,
        CompactShieldedAction as ZinderCompactShieldedAction,
        CompactTransaction as ZinderCompactTransaction,
        CompactTransactionData as ZinderCompactTransactionData,
        CompactTransparentInput as ZinderCompactTransparentInput,
        CompactTransparentOutput as ZinderCompactTransparentOutput,
        TransactionId as ZinderTransactionId,
    };

    const TESTNET_NU5_HEIGHT: u32 = 1_842_420;

    fn compact_artifact(data: ZinderCompactTransactionData) -> ZinderCompactBlock {
        ZinderCompactBlock::new(
            ZinderBlockId::new(
                ZinderBlockHeight::new(42),
                ZinderBlockHash::from_bytes([7; 32]),
            ),
            ZinderBlockHash::from_bytes([6; 32]),
            1_700_000_000,
            vec![ZinderCompactTransaction {
                index: 9,
                transaction_id: ZinderTransactionId::from_bytes([8; 32]),
                data,
            }],
            ZinderCompactChainMetadata {
                sapling_commitment_tree_size: 10,
                orchard_commitment_tree_size: 11,
                ironwood_commitment_tree_size: 12,
            },
        )
        .expect("ordered compact artifact")
    }

    #[test]
    fn compact_block_maps_every_wallet_field_exactly() {
        let action = ZinderCompactShieldedAction {
            nullifier: [4; 32],
            commitment: [5; 32],
            ephemeral_key: [6; 32],
            ciphertext: [7; 52],
        };
        let artifact = compact_artifact(ZinderCompactTransactionData {
            fee_zat: Some(123),
            sapling_spends: vec![ZinderCompactSaplingSpend { nullifier: [1; 32] }],
            sapling_outputs: vec![ZinderCompactSaplingOutput {
                commitment: [2; 32],
                ephemeral_key: [3; 32],
                ciphertext: [4; 52],
            }],
            orchard_actions: vec![action.clone()],
            ironwood_actions: vec![action],
            transparent_inputs: vec![ZinderCompactTransparentInput {
                previous_transaction_id: ZinderTransactionId::from_bytes([9; 32]),
                previous_output_index: 2,
            }],
            transparent_outputs: vec![ZinderCompactTransparentOutput {
                value_zat: 456,
                script_pub_key: vec![0x51],
            }],
            ..ZinderCompactTransactionData::default()
        });
        let mapped = decode_compact_block(&artifact).expect("valid artifact maps");
        assert_eq!(mapped.height, BlockHeight::from(42));
        assert_eq!(mapped.block_hash, BlockHash::from_bytes([7; 32]));
        assert_eq!(mapped.previous_block_hash, BlockHash::from_bytes([6; 32]));
        assert_eq!(mapped.block_time_seconds, 1_700_000_000);
        assert_eq!(mapped.chain_metadata.sapling_commitment_tree_size, 10);
        assert_eq!(mapped.chain_metadata.orchard_commitment_tree_size, 11);
        assert_eq!(mapped.chain_metadata.ironwood_commitment_tree_size, 12);
        let transaction = &mapped.transactions[0];
        assert_eq!(transaction.index, 9);
        assert_eq!(transaction.tx_id, TxId::from_bytes([8; 32]));
        assert_eq!(transaction.fee_zat, Zatoshis::try_from(123).ok());
        assert_eq!(transaction.sapling_spends[0].nullifier_bytes, [1; 32]);
        assert_eq!(transaction.sapling_outputs[0].ciphertext_bytes, [4; 52]);
        assert_eq!(transaction.orchard_actions[0].commitment_bytes, [5; 32]);
        assert_eq!(transaction.ironwood_actions[0].ephemeral_key_bytes, [6; 32]);
        assert_eq!(transaction.transparent_inputs[0].previous_output_index, 2);
        assert_eq!(transaction.transparent_outputs[0].value_zat.as_u64(), 456);
        assert_eq!(
            transaction.transparent_outputs[0].script_pub_key_bytes,
            vec![0x51]
        );
    }

    #[test]
    fn compact_block_rejects_money_above_maximum() {
        let excessive = zcash_protocol::value::MAX_MONEY + 1;
        let fee = compact_artifact(ZinderCompactTransactionData {
            fee_zat: Some(excessive),
            ..ZinderCompactTransactionData::default()
        });
        assert!(matches!(
            decode_compact_block(&fee),
            Err(ChainSourceError::MalformedCompactBlock { .. })
        ));
        let output = compact_artifact(ZinderCompactTransactionData {
            transparent_outputs: vec![ZinderCompactTransparentOutput {
                value_zat: excessive,
                script_pub_key: Vec::new(),
            }],
            ..ZinderCompactTransactionData::default()
        });
        assert!(matches!(
            decode_compact_block(&output),
            Err(ChainSourceError::MalformedCompactBlock { .. })
        ));
    }

    fn tree_state_artifact(height: u32, pools: &[(&str, &str)]) -> ZinderTreeStateArtifact {
        let mut root = serde_json::json!({
            "height": height,
            "hash": "00".repeat(32),
            "time": 1_700_000_000,
        });
        for (pool, final_state) in pools {
            root[pool] = serde_json::json!({ "commitments": { "finalState": final_state } });
        }
        ZinderTreeStateArtifact::new(
            ZinderBlockHeight::new(height),
            ZinderBlockHash::from_bytes([0; 32]),
            1_700_000_000,
            serde_json::to_vec(&root).expect("fixture serializes"),
        )
    }

    #[test]
    fn missing_pool_frontier_defaults_below_activation() {
        let artifact = tree_state_artifact(TESTNET_NU5_HEIGHT - 1, &[("sapling", "abcd")]);
        let tree_state = decode_tree_state(
            &artifact,
            BlockHeight::from(TESTNET_NU5_HEIGHT - 1),
            Network::Testnet,
        )
        .expect("pre-activation tree state decodes");
        assert_eq!(tree_state.sapling_final_state_bytes, vec![0xab, 0xcd]);
        assert_eq!(tree_state.orchard_final_state_bytes, [] as [u8; 0]);
        assert_eq!(tree_state.ironwood_final_state_bytes, [] as [u8; 0]);
    }

    #[test]
    fn missing_pool_frontier_faults_at_activation() {
        let artifact = tree_state_artifact(TESTNET_NU5_HEIGHT, &[("sapling", "abcd")]);
        let err = decode_tree_state(
            &artifact,
            BlockHeight::from(TESTNET_NU5_HEIGHT),
            Network::Testnet,
        )
        .expect_err("post-activation tree state without an orchard frontier faults");
        assert!(matches!(
            err,
            ChainSourceError::MalformedCompactBlock { .. }
        ));
        assert!(err.to_string().contains("orchard"));
    }

    #[test]
    fn empty_pool_frontier_faults_the_same_as_missing() {
        let artifact =
            tree_state_artifact(TESTNET_NU5_HEIGHT, &[("sapling", "abcd"), ("orchard", "")]);
        let err = decode_tree_state(
            &artifact,
            BlockHeight::from(TESTNET_NU5_HEIGHT),
            Network::Testnet,
        )
        .expect_err("an empty frontier string carries no more evidence than a missing one");
        assert!(err.to_string().contains("orchard"));
    }

    #[test]
    fn present_pool_frontiers_decode_at_any_height() {
        let artifact = tree_state_artifact(
            4_200_000,
            &[("sapling", "aa"), ("orchard", "bb"), ("ironwood", "cc")],
        );
        let tree_state =
            decode_tree_state(&artifact, BlockHeight::from(4_200_000u32), Network::Testnet)
                .expect("fully populated tree state decodes");
        assert_eq!(tree_state.sapling_final_state_bytes, vec![0xaa]);
        assert_eq!(tree_state.orchard_final_state_bytes, vec![0xbb]);
        assert_eq!(tree_state.ironwood_final_state_bytes, vec![0xcc]);
        assert_eq!(tree_state.block_time_seconds, 1_700_000_000);
    }

    #[test]
    fn tree_state_rejects_artifact_height_different_from_request() {
        let artifact = tree_state_artifact(41, &[]);
        let error = decode_tree_state(&artifact, BlockHeight::from(42), Network::Testnet)
            .expect_err("artifact height mismatch must fail closed");
        assert!(matches!(
            error,
            ChainSourceError::TreeStateAnchorHeightMismatch { .. }
        ));
    }

    #[test]
    fn sync_does_not_require_mempool_capabilities() {
        for mempool_capability in [Capability::MempoolSnapshot, Capability::MempoolEvents] {
            assert!(!REQUIRED_SYNC_CAPABILITIES.contains(&mempool_capability));
        }
    }

    #[test]
    fn zinder_network_mapping_rejects_every_mismatch() {
        assert!(zinder_network_to_zally(ZinderNetwork::ZcashMainnet, Network::Mainnet).is_ok());
        assert!(zinder_network_to_zally(ZinderNetwork::ZcashTestnet, Network::Testnet).is_ok());
        assert!(zinder_network_to_zally(ZinderNetwork::ZcashRegtest, Network::regtest()).is_ok());
        for (actual, expected) in [
            (ZinderNetwork::ZcashMainnet, Network::Testnet),
            (ZinderNetwork::ZcashMainnet, Network::regtest()),
            (ZinderNetwork::ZcashTestnet, Network::Mainnet),
            (ZinderNetwork::ZcashTestnet, Network::regtest()),
            (ZinderNetwork::ZcashRegtest, Network::Mainnet),
            (ZinderNetwork::ZcashRegtest, Network::Testnet),
        ] {
            assert!(matches!(
                zinder_network_to_zally(actual, expected),
                Err(ChainSourceError::NetworkMismatch { .. })
            ));
        }
    }

    #[cfg(feature = "zinder-history-proofs")]
    #[test]
    fn regtest_history_schedule_comes_from_the_wallet_network() {
        let local = zcash_protocol::local_consensus::LocalNetwork {
            overwinter: Some(1.into()),
            sapling: Some(1.into()),
            blossom: Some(1.into()),
            heartwood: Some(1.into()),
            canopy: Some(1.into()),
            nu5: Some(2.into()),
            nu6: Some(2.into()),
            nu6_1: None,
            nu6_2: None,
            nu6_3: Some(3.into()),
            nu7: None,
        };
        let schedule = regtest_activations(&local).expect("distinct upgrades build a schedule");
        assert_eq!(schedule.network(), ZinderNetwork::ZcashRegtest);
        assert_eq!(schedule.activations().len(), 8);
        let branch_at = |height| {
            schedule
                .active_at(ZinderBlockHeight::new(height))
                .map(|activation| activation.branch_id.value())
        };
        assert_eq!(branch_at(1), Some(0xe9ff_75a6), "Canopy at height 1");
        assert_eq!(branch_at(2), Some(0xc8e7_1055), "NU6 at height 2");
        assert_eq!(branch_at(3), Some(0x37a5_165b), "NU6.3 at height 3");
        assert!(
            schedule
                .activations()
                .iter()
                .all(|activation| activation.branch_id.value() != 0x7719_0ad9),
            "an upgrade the wallet network omits never activates"
        );
    }

    #[test]
    fn chain_event_cursor_rejections_map_to_typed_recoveries() {
        assert!(matches!(
            ZinderChainSource::map_indexer_error(zinder_client::IndexerError::RemoteFailure {
                reason: zinder_client::ErrorReason::ChainEventCursorInvalid,
                message: "cursor issued by another store".to_owned(),
                retry_policy: zinder_client::RetryPolicy::ClientError,
            }),
            ChainSourceError::ChainEventCursorInvalid
        ));
        assert!(matches!(
            ZinderChainSource::map_indexer_error(zinder_client::IndexerError::StoreReplaced {
                reason: "cursor was issued by another store lineage".to_owned(),
            }),
            ChainSourceError::ChainEventCursorInvalid
        ));
        assert!(matches!(
            ZinderChainSource::map_indexer_error(
                zinder_client::IndexerError::ChainEventCursorExpired {
                    recovery: ZinderChainEventCursorRecovery::EarliestRetained,
                }
            ),
            ChainSourceError::ChainEventCursorExpired {
                recovery: ChainEventCursorRecovery::EarliestRetained,
            }
        ));
    }

    #[test]
    fn unprovable_transaction_absence_never_maps_to_not_found() {
        let tx_id = TxId::from_bytes([9; 32]);
        assert!(matches!(
            ZinderChainSource::map_transaction_lookup_error(
                tx_id,
                zinder_client::IndexerError::CanonicalHistoryUnavailable {
                    first_available_height: ZinderBlockHeight::new(3_000_000),
                }
            ),
            ChainSourceError::TransactionAbsenceUnprovable {
                tx_id: mapped_tx_id,
                first_available_height: Some(height),
            } if mapped_tx_id == tx_id && height == BlockHeight::from(3_000_000)
        ));
        assert!(matches!(
            ZinderChainSource::map_transaction_lookup_error(
                tx_id,
                zinder_client::IndexerError::TransactionAbsenceUnverified {
                    message: "transaction not found".to_owned(),
                }
            ),
            ChainSourceError::TransactionAbsenceUnprovable {
                tx_id: mapped_tx_id,
                first_available_height: None,
            } if mapped_tx_id == tx_id
        ));
        assert!(matches!(
            ZinderChainSource::map_transaction_lookup_error(
                tx_id,
                zinder_client::IndexerError::ChainEpochPinUnavailable
            ),
            ChainSourceError::ChainEpochPinUnavailable
        ));
    }

    fn minimal_v5_transaction(expiry_height: u32) -> Vec<u8> {
        let transaction = zcash_primitives::transaction::TransactionData::from_parts(
            zcash_primitives::transaction::TxVersion::V5,
            zcash_protocol::consensus::BranchId::Nu5,
            0,
            zcash_protocol::consensus::BlockHeight::from_u32(expiry_height),
            None,
            None,
            None,
            None,
        )
        .freeze()
        .expect("freeze minimal v5 transaction");
        let mut raw_tx_bytes = Vec::new();
        transaction
            .write(&mut raw_tx_bytes)
            .expect("write minimal v5 transaction");
        raw_tx_bytes
    }

    fn mined_status(tx_id: TxId, raw_tx_bytes: Option<Vec<u8>>) -> ZinderTxStatus {
        ZinderTxStatus::Mined(zinder_core::MinedTransaction::new(
            zinder_core::TransactionLocation::new(
                ZinderTransactionId::from_bytes(*tx_id.as_bytes()),
                ZinderBlockHeight::new(42),
                ZinderBlockHash::from_bytes([9; 32]),
                1,
            ),
            zinder_core::MinedTransactionChainContext {
                consensus_branch_id: zinder_core::ConsensusBranchId::new(0),
                block_time: 0,
                confirmations: 1,
            },
            raw_tx_bytes,
        ))
    }

    #[test]
    fn mined_transaction_keeps_exact_bytes_and_their_block() {
        let raw_tx_bytes = minimal_v5_transaction(10);
        let tx_id = crate::parse_transaction_id(&raw_tx_bytes).expect("parse transaction id");
        let mined = translate_mined_transaction(
            Network::regtest(),
            tx_id,
            mined_status(tx_id, Some(raw_tx_bytes)),
        )
        .expect("translate mined transaction")
        .expect("mined transaction is present");
        assert_eq!(mined.network(), Network::regtest());
        assert_eq!(mined.tx_id(), tx_id);
        assert_eq!(
            mined.block(),
            BlockId {
                height: BlockHeight::from(42),
                hash: BlockHash::from_bytes([9; 32]),
            }
        );
    }

    #[test]
    fn mined_transaction_without_retained_bytes_is_unavailable() {
        let tx_id = TxId::from_bytes([3; 32]);
        assert!(matches!(
            translate_mined_transaction(Network::regtest(), tx_id, mined_status(tx_id, None)),
            Err(ChainSourceError::TransactionBytesUnavailable { tx_id: unavailable })
                if unavailable == tx_id
        ));
    }

    #[test]
    fn mined_transaction_refuses_bytes_of_another_transaction() {
        let tx_id = TxId::from_bytes([3; 32]);
        let other_bytes = minimal_v5_transaction(10);
        assert!(matches!(
            translate_mined_transaction(
                Network::regtest(),
                tx_id,
                mined_status(tx_id, Some(other_bytes))
            ),
            Err(ChainSourceError::MalformedTransaction {
                source: crate::TransactionParseError::TransactionIdMismatch { .. },
                ..
            })
        ));
    }

    #[test]
    fn mined_transaction_absent_from_canonical_blocks_is_none() {
        let tx_id = TxId::from_bytes([3; 32]);
        assert!(matches!(
            translate_mined_transaction(Network::regtest(), tx_id, ZinderTxStatus::NotFound),
            Ok(None)
        ));
    }
}
