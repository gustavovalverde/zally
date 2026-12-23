//! `SQLite`-backed wallet storage.
//!
//! Every wallet-db call funnels through a single-threaded **wallet-db actor**.
//! One owned thread owns the [`WalletDb`] and the ledger [`rusqlite::Connection`];
//! callers send type-erased [`DbWork`] closures over a bounded `mpsc` channel and
//! await a `oneshot` reply. `rusqlite::Connection` is `!Sync`, and librustzcash
//! proposal construction can hold wallet-db access while proving. The actor makes
//! that serialization explicit, bounded, and observable.
//!
//! [`Sqlite`] is a cheap [`Clone`] handle holding only the
//! channel sender; the actor lives until every clone is dropped.

use std::collections::{BTreeMap, HashSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use orchard::tree::MerkleHashOrchard;
use rand::rngs::SysRng;
use rusqlite::OptionalExtension as _;
use sapling::Node as SaplingNode;
use secrecy::{ExposeSecret as _, SecretVec};
use shardtree::ShardTree;
use shardtree::error::{InsertionError, QueryError, ShardTreeError};
use shardtree::store::{Checkpoint, ShardStore};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;
use zally_core::{
    AccountId, BlockHash, BlockHeight, CompactBlockArtifact, CompactShieldedAction,
    CompactTransaction, FailurePosture, HoldId, IdempotencyKey, Network, NetworkParameters,
    OutPoint, TransparentGapLimit, TreeStateArtifact, TxId, Zatoshis,
};
use zally_keys::{KeyDerivationError, SeedMaterial, Ufvk, derive_ufvk};
use zcash_address::unified::Revision;
use zcash_client_backend::data_api::chain::{ChainState, CommitmentTreeRoot};
use zcash_client_backend::data_api::locking::LockError;
use zcash_client_backend::data_api::scanning::ScanRange;
use zcash_client_backend::data_api::wallet::{
    ConfirmationsPolicy, LockRequest, SpendingKeys,
    input_selection::{
        GreedyInputSelector, GreedyInputSelectorError, LockFilter, LockedInputPolicy, SpendPolicy,
    },
};
use zcash_client_backend::data_api::{
    Account, AccountBirthday, AccountPurpose, AccountSource, BlockMetadata, MaxSpendMode,
    OutputLockStore, TargetValue, WalletCommitmentTrees, WalletRead, WalletWrite,
};
use zcash_client_backend::fees::{DustOutputPolicy, StandardFeeRule, standard};
use zcash_client_backend::proposal::MaxTransactionSize;
use zcash_client_backend::proto::compact_formats::{
    ChainMetadata as UpstreamChainMetadata, CompactBlock as UpstreamCompactBlock,
    CompactOrchardAction as UpstreamCompactShieldedAction,
    CompactSaplingOutput as UpstreamCompactSaplingOutput,
    CompactSaplingSpend as UpstreamCompactSaplingSpend, CompactTx as UpstreamCompactTransaction,
    CompactTxIn as UpstreamCompactTransparentInput, TxOut as UpstreamCompactTransparentOutput,
};
use zcash_client_backend::proto::service::TreeState as UpstreamTreeState;
use zcash_client_backend::wallet::{LockOwner, OutputRef, WalletTransparentOutput};
use zcash_client_sqlite::AccountUuid;
use zcash_client_sqlite::WalletDb;
use zcash_client_sqlite::error::SqliteClientError;
use zcash_client_sqlite::util::SystemClock;
use zcash_client_sqlite::wallet::init::WalletMigrator;
use zcash_keys::address::UnifiedAddress;
use zcash_keys::keys::transparent::TransparentKeyScope;
use zcash_keys::keys::transparent::gap_limits::GapLimits;
use zcash_keys::keys::{UnifiedAddressRequest, UnifiedFullViewingKey};
use zcash_protocol::consensus::{NetworkUpgrade, Parameters as _};
use zcash_protocol::memo::Memo;
use zcash_protocol::value::{BalanceError, Zatoshis as UpstreamZatoshis};
use zcash_protocol::{PoolType, ShieldedPool};
use zcash_transparent::address::{Script, TransparentAddress};
use zcash_transparent::bundle::{OutPoint as UpstreamOutPoint, TxOut};

use crate::error::StorageError;
use crate::post_quantum_recipient::{refuse_post_quantum_payments, refuse_post_quantum_recipient};
use crate::wallet::{ChainTips, CheckedBirthdayStorage, WalletStorage};
use crate::zip218::shielded_limit_rejection_kind;
use crate::zip219::refuse_sapling_deposits;
use crate::{
    AccountKind, ProposalRejectionKind, TransactionHistoryAnchor, TransactionHistoryContinuation,
    TransactionHistoryEntry, TransactionHistoryListing, TransactionHistoryPosition,
};

mod pczt_account_binding;
mod verified_birthday;

use verified_birthday::{PendingVerifiedBirthday, require_birthday_complete};

type StorageClock = SystemClock;
type StorageOsRng = rand::rand_core::UnwrapErr<SysRng>;
type Db = WalletDb<rusqlite::Connection, NetworkParameters, StorageClock, StorageOsRng>;

fn storage_clock() -> StorageClock {
    SystemClock
}

fn storage_os_rng() -> StorageOsRng {
    rand::rand_core::UnwrapErr(SysRng)
}

const DEFAULT_ACCOUNT_NAME: &str = "primary";
/// Far exceeds the local proving window; successful transaction storage clears the lock.
const PROPOSAL_INPUT_LOCK_BLOCKS: u32 = 100;
const PCZT_LOCK_OWNER_PROPRIETARY_KEY: &str = "org.zfnd.zally/pczt-lock-owner/v1";

/// Namespace for key-derived account identity.
///
/// A zally [`AccountId`] is the UUID v5 of the account's UFVK (encoded for the wallet's
/// network) under this namespace: the same key material yields the same identity across
/// database rebuilds, machines, and resets.
const ZALLY_ACCOUNT_NAMESPACE: Uuid = uuid::uuid!("665caaaf-8caa-4556-aa6d-92e76b0863b2");

/// Bounded capacity of the wallet-db actor's request queue.
///
/// Sized above the runtime's steady-state concurrency (one wallet-sync loop,
/// one dispense reaper, one donation reconciler, and a handful of in-flight
/// dispense and balance reads). Hitting the bound back-pressures the sender
/// instead of letting an unbounded queue silently grow.
const WALLET_DB_QUEUE_CAPACITY: usize = 256;

const SAPLING_SPEND_PARAMETER_SIZE_BYTES: usize = 47_958_396;
const SAPLING_OUTPUT_PARAMETER_SIZE_BYTES: usize = 3_592_860;
const SAPLING_SPEND_PARAMETER_BLAKE2B_HEX: &str = "8270785a1a0d0bc77196f000ee6d221c9c9894f55307bd9357c3f0105d31ca63991ab91324160d8f53e2bbd3c2633a6eb8bdf5205d822e7f3f73edac51b2b70c";
const SAPLING_OUTPUT_PARAMETER_BLAKE2B_HEX: &str = "657e3d38dbb5cb5e7dd2970e8b03d69b4787dd907285b5a7f0790dcc8072f60bf593b32cc2d1c030e00ff5ae64bf84c5c3beb84ddc841d48264b4a171744d028";

/// Work item sent to the wallet-db actor.
///
/// The closure owns its own reply channel and typed result; the actor just
/// calls it. This is the type-erasure that lets one `mpsc` channel carry every
/// `with_db`, `with_db_mut`, `with_ledger`, and `open_or_create` request
/// without a per-method message variant.
type DbWork = Box<dyn FnOnce(&mut WalletDbState, &SqliteOptions) + Send>;

/// State held on the actor thread.
///
/// `NotOpened` is the initial state; the first successful
/// [`WalletStorage::open_or_create`] transitions to `Opened`. Every other
/// request errors with [`StorageError::NotOpened`] while the state is
/// `NotOpened`, matching the prior lazy-open contract.
enum WalletDbState {
    NotOpened,
    Opened {
        db: Box<Db>,
        ledger: Box<rusqlite::Connection>,
        /// Exclusive advisory lock that makes this storage the database's only writer, held
        /// until the state leaves `Opened`.
        writer_lock: std::fs::File,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct SaplingProvingParameterPaths {
    spend: PathBuf,
    output: PathBuf,
}

/// Options for [`Sqlite`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SqliteOptions {
    /// Path at which the `SQLite` database is opened or created.
    pub db_path: PathBuf,
    /// Network bound to this storage instance.
    pub network: Network,
    /// Human-readable account name recorded during `create_account_for_seed`.
    pub account_name: String,
    /// BIP-44 transparent gap-limit policy applied when the underlying
    /// `WalletDb` opens. Carried through here so storage, signer, and any
    /// other crate that walks the BIP-44 window honor the same wallet-policy
    /// invariant.
    pub gap_limit: TransparentGapLimit,
    sapling_proving_parameter_paths: Option<SaplingProvingParameterPaths>,
}

impl SqliteOptions {
    /// Storage options for a network-bound wallet. The account name defaults to `"primary"`
    /// and the gap-limit policy defaults to [`TransparentGapLimit::DEFAULT`].
    #[must_use]
    pub fn for_network(network: Network, db_path: PathBuf) -> Self {
        Self {
            db_path,
            network,
            account_name: DEFAULT_ACCOUNT_NAME.to_owned(),
            gap_limit: TransparentGapLimit::DEFAULT,
            sapling_proving_parameter_paths: None,
        }
    }

    /// Uses explicit Sapling spend and output proving parameters instead of the
    /// platform-default parameter directory.
    #[must_use]
    pub fn with_sapling_proving_parameters(
        mut self,
        spend_parameter_path: PathBuf,
        output_parameter_path: PathBuf,
    ) -> Self {
        self.sapling_proving_parameter_paths = Some(SaplingProvingParameterPaths {
            spend: spend_parameter_path,
            output: output_parameter_path,
        });
        self
    }

    fn resolve_sapling_prover(&self) -> Result<zcash_proofs::prover::LocalTxProver, StorageError> {
        resolve_sapling_prover(self.sapling_proving_parameter_paths.as_ref())
    }
}

/// Loads Sapling proving parameters from `configured_paths`, or from the platform-default
/// parameter directory when none are configured, after checking each file's size and digest.
pub(crate) fn resolve_sapling_prover(
    configured_paths: Option<&SaplingProvingParameterPaths>,
) -> Result<zcash_proofs::prover::LocalTxProver, StorageError> {
    let paths = configured_paths
        .cloned()
        .or_else(|| {
            zcash_proofs::default_params_folder().map(|directory| SaplingProvingParameterPaths {
                spend: directory.join(zcash_proofs::SAPLING_SPEND_NAME),
                output: directory.join(zcash_proofs::SAPLING_OUTPUT_NAME),
            })
        })
        .ok_or(StorageError::ProverUnavailable)?;
    let spend_bytes = validated_sapling_parameter_bytes(
        &paths.spend,
        SAPLING_SPEND_PARAMETER_SIZE_BYTES,
        SAPLING_SPEND_PARAMETER_BLAKE2B_HEX,
    )?;
    let output_bytes = validated_sapling_parameter_bytes(
        &paths.output,
        SAPLING_OUTPUT_PARAMETER_SIZE_BYTES,
        SAPLING_OUTPUT_PARAMETER_BLAKE2B_HEX,
    )?;
    Ok(zcash_proofs::prover::LocalTxProver::from_bytes(
        &spend_bytes,
        &output_bytes,
    ))
}

/// Runs [`resolve_sapling_prover`] on the Tokio blocking pool, so reading and checking about
/// 50 MB of parameters does not stall an async runtime worker.
pub(crate) async fn resolve_sapling_prover_on_blocking_pool(
    configured_paths: Option<SaplingProvingParameterPaths>,
) -> Result<zcash_proofs::prover::LocalTxProver, StorageError> {
    tokio::task::spawn_blocking(move || resolve_sapling_prover(configured_paths.as_ref()))
        .await
        .map_err(|join_error| StorageError::BlockingTaskFailed {
            reason: join_error.to_string(),
        })?
}

fn validated_sapling_parameter_bytes(
    path: &Path,
    expected_size_bytes: usize,
    expected_blake2b_hex: &str,
) -> Result<Vec<u8>, StorageError> {
    let bytes = std::fs::read(path).map_err(|_| StorageError::ProverUnavailable)?;
    if bytes.len() != expected_size_bytes
        || hex::encode(blake2b_simd::blake2b(&bytes).as_bytes()) != expected_blake2b_hex
    {
        return Err(StorageError::ProverUnavailable);
    }
    Ok(bytes)
}

/// `SQLite`-backed [`WalletStorage`] implementation.
///
/// Wraps [`zcash_client_sqlite::WalletDb`]. The wallet database is opened lazily;
/// the first [`Sqlite::open_or_create`] call transitions the
/// actor's state from `NotOpened` to `Opened`. Every public method routes its
/// blocking sqlite work through the wallet-db actor described in the module
/// docs.
///
/// Cloning yields another handle to the same actor; the actor lives until all
/// clones are dropped.
///
/// A wallet database admits one writer. Opening takes an exclusive advisory lock on the
/// sibling file `<db_path>.lock`, held until the actor exits, so another `Sqlite` on the same
/// file, in this process or another, fails with [`StorageError::DatabaseLocked`]. Share one
/// handle by cloning it.
#[derive(Clone)]
pub struct Sqlite {
    options: SqliteOptions,
    request_tx: mpsc::Sender<DbWork>,
}

impl Sqlite {
    /// Constructs a new storage handle and spawns the wallet-db actor. The
    /// database is not opened until [`Sqlite::open_or_create`] is
    /// called (the actor starts unopened).
    ///
    /// Must be called from within a tokio runtime; the actor lives on the
    /// runtime's blocking pool until all handles are dropped.
    #[must_use]
    pub fn new(options: SqliteOptions) -> Self {
        let (request_tx, request_rx) = mpsc::channel(WALLET_DB_QUEUE_CAPACITY);
        let actor_options = options.clone();
        drop(tokio::task::spawn_blocking(move || {
            run_wallet_db_actor(&actor_options, request_rx);
        }));
        Self {
            options,
            request_tx,
        }
    }

    /// Current number of work items queued on the actor. A depth that stays
    /// near the queue capacity means the actor cannot keep up with incoming
    /// load.
    #[must_use]
    pub fn queue_depth(&self) -> usize {
        WALLET_DB_QUEUE_CAPACITY - self.request_tx.capacity()
    }

    async fn dispatch<F, T>(&self, run_on_actor: F) -> Result<T, StorageError>
    where
        F: FnOnce(&mut WalletDbState, &SqliteOptions) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        let work: DbWork = Box::new(move |state, options| {
            let outcome = run_on_actor(state, options);
            // The receiver is dropped only if the caller's future was
            // cancelled mid-flight; ignore the send failure in that case so
            // the actor stays healthy for the next request.
            drop(reply_tx.send(outcome));
        });
        self.request_tx
            .send(work)
            .await
            .map_err(|_| StorageError::BlockingTaskFailed {
                reason: "wallet-db actor channel closed".to_owned(),
            })?;
        reply_rx
            .await
            .map_err(|_| StorageError::BlockingTaskFailed {
                reason: "wallet-db actor dropped the reply".to_owned(),
            })?
    }

    async fn dispatch_pczt_creation<F>(&self, create_on_actor: F) -> Result<Vec<u8>, StorageError>
    where
        F: FnOnce(&mut WalletDbState, &SqliteOptions) -> Result<(Vec<u8>, LockOwner), StorageError>
            + Send
            + 'static,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        let work: DbWork = Box::new(move |state, options| {
            let creation = create_on_actor(state, options);
            match creation {
                Ok((pczt_bytes, lock_owner)) => {
                    let (acknowledged_tx, acknowledged_rx) = oneshot::channel();
                    if reply_tx.send(Ok((pczt_bytes, acknowledged_tx))).is_err()
                        || acknowledged_rx.blocking_recv().is_err()
                    {
                        let cleanup = match state {
                            WalletDbState::NotOpened => Err(StorageError::NotOpened),
                            WalletDbState::Opened { db, ledger, .. } => {
                                release_pending_pczt_inputs(
                                    db.as_mut(),
                                    ledger.as_ref(),
                                    lock_owner,
                                )
                            }
                        };
                        if let Err(error) = cleanup {
                            tracing::error!(
                                target: "zally::storage",
                                event = "unacknowledged_pczt_cleanup_failed",
                                %error,
                                "failed to release PCZT inputs after its caller was cancelled"
                            );
                        }
                    }
                }
                Err(error) => {
                    drop(reply_tx.send(Err(error)));
                }
            }
        });
        self.request_tx
            .send(work)
            .await
            .map_err(|_| StorageError::BlockingTaskFailed {
                reason: "wallet-db actor channel closed".to_owned(),
            })?;
        let (pczt_bytes, acknowledged_tx) =
            reply_rx
                .await
                .map_err(|_| StorageError::BlockingTaskFailed {
                    reason: "wallet-db actor dropped the PCZT creation reply".to_owned(),
                })??;
        acknowledged_tx
            .send(())
            .map_err(|()| StorageError::BlockingTaskFailed {
                reason: "wallet-db actor dropped the PCZT creation acknowledgement".to_owned(),
            })?;
        Ok(pczt_bytes)
    }

    async fn with_ledger<F, T>(&self, work: F) -> Result<T, StorageError>
    where
        F: FnOnce(&rusqlite::Connection) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch(move |state, _options| match state {
            WalletDbState::NotOpened => Err(StorageError::NotOpened),
            WalletDbState::Opened { ledger, .. } => work(ledger.as_ref()),
        })
        .await
    }

    async fn with_db<F, T>(&self, work: F) -> Result<T, StorageError>
    where
        F: FnOnce(&Db) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch(move |state, _options| match state {
            WalletDbState::NotOpened => Err(StorageError::NotOpened),
            WalletDbState::Opened { db, .. } => work(db.as_ref()),
        })
        .await
    }

    async fn with_db_mut<F, T>(&self, work: F) -> Result<T, StorageError>
    where
        F: FnOnce(&mut Db) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch(move |state, _options| match state {
            WalletDbState::NotOpened => Err(StorageError::NotOpened),
            WalletDbState::Opened { db, .. } => work(db.as_mut()),
        })
        .await
    }

    async fn with_db_mut_and_ledger<F, T>(&self, work: F) -> Result<T, StorageError>
    where
        F: FnOnce(&mut Db, &rusqlite::Connection) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch(move |state, _options| match state {
            WalletDbState::NotOpened => Err(StorageError::NotOpened),
            WalletDbState::Opened { db, ledger, .. } => work(db.as_mut(), ledger.as_ref()),
        })
        .await
    }

    /// Rebuilds the database with a fresh account for `account_key`, keeping the ledger.
    ///
    /// With `ufvk_identity` set, the open database's account must be that imported identity,
    /// or absent, checked in the same actor step as the rebuild.
    async fn recreate_with(
        &self,
        account_key: AccountKey,
        ufvk_identity: Option<AccountId>,
        anchor: AccountAnchor,
    ) -> Result<AccountId, StorageError> {
        self.dispatch(move |state, options| {
            if let Some(requested_id) = ufvk_identity {
                let WalletDbState::Opened { db, .. } = state else {
                    return Err(StorageError::NotOpened);
                };
                ensure_rebuild_keeps_ufvk_account(db.as_ref(), options.network, requested_id)?;
            }
            let writer_lock = match std::mem::replace(state, WalletDbState::NotOpened) {
                WalletDbState::Opened { writer_lock, .. } => writer_lock,
                WalletDbState::NotOpened => lock_database_writer(&options.db_path)?,
            };
            let rebuilt = rebuild_database_with_ledger(options, &account_key, anchor);
            match open_wallet_db(options) {
                Ok((db, ledger)) => {
                    *state = WalletDbState::Opened {
                        db,
                        ledger,
                        writer_lock,
                    };
                }
                Err(reopen_error) => return Err(rebuilt.err().unwrap_or(reopen_error)),
            }
            let account_id = rebuilt?;
            tracing::warn!(
                target: "zally::storage",
                event = "wallet_db_recreated",
                account_id = %account_id.as_uuid(),
                "wallet database rebuilt with a fresh account; payment ledger kept"
            );
            Ok(account_id)
        })
        .await
    }

    async fn with_db_and_ledger<F, T>(&self, work: F) -> Result<T, StorageError>
    where
        F: FnOnce(&Db, &rusqlite::Connection) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch(move |state, _options| match state {
            WalletDbState::NotOpened => Err(StorageError::NotOpened),
            WalletDbState::Opened { db, ledger, .. } => work(db.as_ref(), ledger.as_ref()),
        })
        .await
    }

    async fn create_account_at(
        &self,
        seed: &SeedMaterial,
        anchor: AccountAnchor,
    ) -> Result<AccountId, StorageError> {
        let network = self.options.network;
        let account_name = self.options.account_name.clone();
        let account_key = AccountKey::Seed(SecretVec::new(seed.expose_secret().to_vec()));

        self.with_db_mut(move |db| {
            create_account_on(db, network, &account_name, &account_key, anchor)
        })
        .await
    }

    async fn rebuild_with_account(
        &self,
        seed: &SeedMaterial,
        anchor: AccountAnchor,
    ) -> Result<AccountId, StorageError> {
        let account_key = AccountKey::Seed(SecretVec::new(seed.expose_secret().to_vec()));

        self.recreate_with(account_key, None, anchor).await
    }
}

fn run_wallet_db_actor(options: &SqliteOptions, mut request_rx: mpsc::Receiver<DbWork>) {
    let mut state = WalletDbState::NotOpened;
    while let Some(work) = request_rx.blocking_recv() {
        // Isolate each work item. A panic inside one DB closure (for example an upstream
        // scan-continuity assertion) must not kill the actor and wedge every future request:
        // the panicking caller already observes a dropped reply (a Recoverable
        // BlockingTaskFailed), and the actor stays alive to serve the next request. Any
        // uncommitted sqlite transaction is rolled back as its guard unwinds, so the
        // connection remains usable.
        if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            work(&mut state, options);
        })) {
            let detail = panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic payload".to_owned());
            tracing::error!(
                target: "zally::storage",
                event = "wallet_db_actor_work_panicked",
                detail = %detail,
                "wallet-db work item panicked; reply dropped, actor continues"
            );
        }
    }
}

/// Opens (or creates on first run) the underlying `WalletDb` and the Zally
/// ledger connection backing the `ext_zally_*` tables.
///
/// Both live in the same `SQLite` file at `options.db_path`. Runs on the actor
/// thread; the file I/O and the schema migration happen here.
fn open_wallet_db(
    options: &SqliteOptions,
) -> Result<(Box<Db>, Box<rusqlite::Connection>), StorageError> {
    open_wallet_db_at(options, &options.db_path)
}

fn wallet_gap_limits(gap_limit: TransparentGapLimit) -> Result<GapLimits, StorageError> {
    let limit_for = |scope: &str, address_count: u32| {
        NonZeroU32::new(address_count).ok_or_else(|| StorageError::SqliteFailed {
            reason: format!("the {scope} transparent gap limit must be at least 1"),
            posture: FailurePosture::NotRetryable,
        })
    };
    Ok(GapLimits::new(
        limit_for("external", gap_limit.external)?,
        limit_for("internal", gap_limit.internal)?,
        limit_for("ephemeral", gap_limit.ephemeral)?,
        GapLimits::default().pq_external(),
    ))
}

fn open_wallet_db_at(
    options: &SqliteOptions,
    db_path: &Path,
) -> Result<(Box<Db>, Box<rusqlite::Connection>), StorageError> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| StorageError::SqliteFailed {
            reason: format!("could not create database directory: {e}"),
            posture: FailurePosture::NotRetryable,
        })?;
    }
    let params = options.network.to_parameters();
    let gap_limits = wallet_gap_limits(options.gap_limit)?;
    let mut db = WalletDb::for_path(db_path, params, storage_clock(), storage_os_rng())
        .map_err(|e| StorageError::SqliteFailed {
            reason: e.to_string(),
            posture: FailurePosture::NotRetryable,
        })?
        .with_gap_limits(gap_limits);
    WalletMigrator::new()
        .init_or_migrate(&mut db)
        .map_err(|e| StorageError::MigrationFailed {
            reason: e.to_string(),
        })?;

    let ledger = open_extension_ledger(&db, db_path, options.network)?;
    fill_missing_pending_pczt_account(&db, &ledger, options.network)?;

    Ok((Box::new(db), Box::new(ledger)))
}

/// Zally's payment-ledger schema, created beside the `zcash_client_sqlite` schema in the
/// wallet database file.
const LEDGER_SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS ext_zally_idempotency (\
                 idempotency_key TEXT PRIMARY KEY NOT NULL,\
                 tx_id_bytes BLOB NOT NULL,\
                 recorded_at_unix INTEGER NOT NULL,\
                 unmineable_at_height INTEGER\
             ); \
             CREATE TABLE IF NOT EXISTS ext_zally_chain_tips (\
                 id INTEGER PRIMARY KEY CHECK (id = 0),\
                 visible_tip_height INTEGER NOT NULL,\
                 settled_tip_height INTEGER NOT NULL,\
                 CHECK (settled_tip_height <= visible_tip_height)\
             ); \
             /* The legacy single observed tip cannot establish a safe settled tip. Retire it
                and let the next authenticated chain epoch repopulate both values. */ \
             DROP TABLE IF EXISTS ext_zally_observed_tip; \
             CREATE TABLE IF NOT EXISTS ext_zally_finalized_pczts (\
                 tx_id_bytes BLOB PRIMARY KEY NOT NULL,\
                 pczt_bytes BLOB NOT NULL\
             ); \
             CREATE TABLE IF NOT EXISTS ext_zally_pending_pczt_inputs (\
                 lock_owner BLOB NOT NULL,\
                 pool_code INTEGER NOT NULL,\
                 tx_id_bytes BLOB NOT NULL,\
                 output_index INTEGER NOT NULL,\
                 lock_expiry_height INTEGER,\
                 extracted_tx_id_bytes BLOB,\
                 account_id BLOB,\
                 account_uuid BLOB,\
                 PRIMARY KEY (lock_owner, pool_code, tx_id_bytes, output_index)\
             ); \
             CREATE TABLE IF NOT EXISTS ext_zally_pending_broadcast_inputs (\
                 broadcast_tx_id BLOB NOT NULL,\
                 outpoint_tx_id BLOB NOT NULL,\
                 outpoint_index INTEGER NOT NULL,\
                 value_zat INTEGER NOT NULL,\
                 account_id BLOB NOT NULL,\
                 broadcast_at_ms INTEGER NOT NULL,\
                 broadcast_at_height INTEGER,\
                 PRIMARY KEY (broadcast_tx_id, outpoint_tx_id, outpoint_index)\
             ); \
             CREATE INDEX IF NOT EXISTS idx_pending_broadcast_inputs_account_window \
                 ON ext_zally_pending_broadcast_inputs(account_id, broadcast_at_ms); \
             CREATE TABLE IF NOT EXISTS ext_zally_holds (\
                 hold_id BLOB PRIMARY KEY NOT NULL,\
                 request_id TEXT NOT NULL,\
                 idempotency_key TEXT NOT NULL,\
                 account_id BLOB NOT NULL,\
                 amount_zat INTEGER NOT NULL,\
                 locked_notes BLOB NOT NULL,\
                 reserved_at_ms INTEGER NOT NULL,\
                 finalized_tx_id BLOB,\
                 released_at_ms INTEGER\
             ); \
             CREATE UNIQUE INDEX IF NOT EXISTS idx_holds_active_request \
                 ON ext_zally_holds(request_id) \
                 WHERE finalized_tx_id IS NULL AND released_at_ms IS NULL; \
             CREATE INDEX IF NOT EXISTS idx_holds_account_active \
                 ON ext_zally_holds(account_id) \
                 WHERE finalized_tx_id IS NULL AND released_at_ms IS NULL; \
             CREATE TABLE IF NOT EXISTS ext_zally_chain_event_cursor (\
                 id INTEGER PRIMARY KEY CHECK (id = 0),\
                 cursor_bytes BLOB NOT NULL,\
                 recorded_at_ms INTEGER NOT NULL\
             ); \
             CREATE TABLE IF NOT EXISTS ext_zally_reverted_broadcasts (\
                 tx_id_bytes BLOB PRIMARY KEY NOT NULL,\
                 raw_tx_bytes BLOB NOT NULL,\
                 expiry_height INTEGER NOT NULL,\
                 reverted_from_height INTEGER,\
                 recorded_at_ms INTEGER NOT NULL,\
                 resubmitted_at_ms INTEGER\
             ); \
             CREATE TABLE IF NOT EXISTS ext_zally_send_steps (\
                 idempotency_key TEXT NOT NULL,\
                 step_index INTEGER NOT NULL,\
                 tx_id_bytes BLOB NOT NULL,\
                 PRIMARY KEY (idempotency_key, step_index)\
             ); \
             CREATE TABLE IF NOT EXISTS ext_zally_scan_blind_sends (\
                 tx_id_bytes BLOB PRIMARY KEY NOT NULL,\
                 recorded_at_ms INTEGER NOT NULL\
             ); \
             CREATE TABLE IF NOT EXISTS ext_zally_pending_verified_birthday (\
                 id INTEGER PRIMARY KEY CHECK (id = 0),\
                 birthday_height INTEGER NOT NULL,\
                 prior_block_hash BLOB NOT NULL\
             );";

fn open_extension_ledger(
    db: &Db,
    db_path: &Path,
    network: Network,
) -> Result<rusqlite::Connection, StorageError> {
    let ledger = rusqlite::Connection::open(db_path).map_err(|e| StorageError::SqliteFailed {
        reason: format!("ledger connection open failed: {e}"),
        posture: FailurePosture::NotRetryable,
    })?;
    ledger
        .execute_batch(LEDGER_SCHEMA_SQL)
        .map_err(|e| StorageError::SqliteFailed {
            reason: format!("ext_zally schema init failed: {e}"),
            posture: FailurePosture::NotRetryable,
        })?;

    // A NULL value keeps every earlier key bound to its transaction.
    add_missing_column(
        &ledger,
        "ext_zally_idempotency",
        "unmineable_at_height",
        "INTEGER",
    )?;
    add_missing_column(
        &ledger,
        "ext_zally_pending_pczt_inputs",
        "lock_expiry_height",
        "INTEGER",
    )?;
    // Each scan needs only active reservations, even in a long-lived payment ledger.
    ledger.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_pending_pczt_expiry \
         ON ext_zally_pending_pczt_inputs(lock_expiry_height)",
    )?;
    for column in ["account_id", "account_uuid"] {
        add_missing_column(&ledger, "ext_zally_pending_pczt_inputs", column, "BLOB")?;
    }
    reserve_earlier_extracted_pczt_inputs(&ledger, db, network)?;
    fill_missing_pending_pczt_lock_expiry(&ledger)?;

    Ok(ledger)
}

/// Adds `column` to a ledger `table` created before it existed. Earlier rows read NULL.
fn add_missing_column(
    ledger: &rusqlite::Connection,
    table: &str,
    column: &str,
    column_type: &str,
) -> Result<(), StorageError> {
    if !has_column(ledger, table, column)? {
        ledger
            .execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {column_type}"
            ))
            .map_err(|err| StorageError::MigrationFailed {
                reason: format!("{table} column add failed: {err}"),
            })?;
    }
    Ok(())
}

fn has_column(
    ledger: &rusqlite::Connection,
    table: &str,
    column: &str,
) -> Result<bool, StorageError> {
    ledger
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
            [table, column],
            |row| row.get(0),
        )
        .map_err(|err| StorageError::MigrationFailed {
            reason: format!("{table} column check failed: {err}"),
        })
}

/// Where `zcash_client_sqlite` records one pool's received outputs and the transactions that
/// spend them.
struct ReceivedOutputTable {
    pool_code: i64,
    table: &'static str,
    index_column: &'static str,
    spends_table: &'static str,
    spends_output_column: &'static str,
}

/// The received-output tables for each pending PCZT pool code.
const RECEIVED_OUTPUT_TABLES: [ReceivedOutputTable; 4] = [
    ReceivedOutputTable {
        pool_code: PENDING_PCZT_POOL_TRANSPARENT,
        table: "transparent_received_outputs",
        index_column: "output_index",
        spends_table: "transparent_received_output_spends",
        spends_output_column: "transparent_received_output_id",
    },
    ReceivedOutputTable {
        pool_code: PENDING_PCZT_POOL_SAPLING,
        table: "sapling_received_notes",
        index_column: "output_index",
        spends_table: "sapling_received_note_spends",
        spends_output_column: "sapling_received_note_id",
    },
    ReceivedOutputTable {
        pool_code: PENDING_PCZT_POOL_ORCHARD,
        table: "orchard_received_notes",
        index_column: "action_index",
        spends_table: "orchard_received_note_spends",
        spends_output_column: "orchard_received_note_id",
    },
    ReceivedOutputTable {
        pool_code: PENDING_PCZT_POOL_IRONWOOD,
        table: "ironwood_received_notes",
        index_column: "action_index",
        spends_table: "ironwood_received_note_spends",
        spends_output_column: "ironwood_received_note_id",
    },
];

/// Adds the extracted-transaction column, reserving the inputs of earlier PCZT extractions.
///
/// Earlier releases deleted an extracted PCZT's input rows and left its inputs to the stored
/// transaction's spend records, which a rebuild discards. Each reservation covers exactly the
/// outputs those records show an unmined transaction spending, under the lock owner its
/// retained PCZT carries, through the transaction's expiry height. The column and the
/// reservations commit together, so later opens never revisit retained PCZTs and a failure
/// leaves the earlier layout for the next open to retry.
///
/// A reservation of an output the wallet's account received also records that account, so
/// extraction after a rebuild can rebind a PCZT that names it. Only this database's spend
/// records show which account spent the output, and a rebuild discards them.
fn reserve_earlier_extracted_pczt_inputs(
    ledger: &rusqlite::Connection,
    db: &Db,
    network: Network,
) -> Result<(), StorageError> {
    let reservation_failed = |err: rusqlite::Error| StorageError::MigrationFailed {
        reason: format!("extracted PCZT input reservation failed: {err}"),
    };
    let transaction = ledger.unchecked_transaction().map_err(reservation_failed)?;
    if has_column(
        &transaction,
        "ext_zally_pending_pczt_inputs",
        "extracted_tx_id_bytes",
    )? {
        return Ok(());
    }
    transaction
        .execute_batch(
            "ALTER TABLE ext_zally_pending_pczt_inputs ADD COLUMN extracted_tx_id_bytes BLOB",
        )
        .map_err(reservation_failed)?;
    let chain_tip_height = db.chain_height().map_err(|err| map_sqlite_error(&err))?;
    let extractions = find_earlier_pczt_extractions(&transaction, chain_tip_height)?;
    let account = if extractions.is_empty() {
        None
    } else {
        find_account(db, network)?
    };
    for extraction in extractions {
        reserve_stored_transaction_spends(
            &transaction,
            account,
            extraction.lock_owner,
            &extraction.tx_id_bytes,
            extraction.lock_expiry_height,
        )
        .map_err(reservation_failed)?;
    }
    transaction.commit().map_err(reservation_failed)
}

/// Reserves for `lock_owner`, through `lock_expiry_height`, each wallet output the stored
/// transaction `tx_id_bytes` spends, as `zcash_client_sqlite` records its spends.
///
/// A retry after a rebuild sees a different database UUID. Preserve the account that created
/// the signed PCZT so the same bytes can be extracted again. Other owners keep their rows.
fn reserve_stored_transaction_spends(
    conn: &rusqlite::Connection,
    account: Option<PendingPcztAccount>,
    lock_owner: LockOwner,
    tx_id_bytes: &[u8],
    lock_expiry_height: zcash_protocol::consensus::BlockHeight,
) -> Result<(), rusqlite::Error> {
    let account_id = account.map(|account| *account.account_id.as_uuid().as_bytes());
    let account_uuid = account.map(|account| *account.account_uuid.expose_uuid().as_bytes());
    for received in RECEIVED_OUTPUT_TABLES {
        let ReceivedOutputTable {
            pool_code,
            table,
            index_column,
            spends_table,
            spends_output_column,
        } = received;
        conn.execute(
            &format!(
                "INSERT INTO ext_zally_pending_pczt_inputs \
                     (lock_owner, pool_code, tx_id_bytes, output_index, \
                      lock_expiry_height, extracted_tx_id_bytes, account_id, account_uuid) \
                 SELECT ?1, ?2, funding.txid, received.{index_column}, ?3, spending.txid, \
                     CASE WHEN owner.id IS NOT NULL THEN ?5 END, owner.uuid \
                 FROM {spends_table} spend \
                 JOIN transactions spending ON spending.id_tx = spend.transaction_id \
                 JOIN {table} received ON received.id = spend.{spends_output_column} \
                 JOIN transactions funding ON funding.id_tx = received.transaction_id \
                 LEFT JOIN accounts owner \
                     ON owner.id = received.account_id AND owner.uuid = ?6 \
                 WHERE spending.txid = ?4 \
                 ON CONFLICT (lock_owner, pool_code, tx_id_bytes, output_index) \
                 DO UPDATE SET lock_expiry_height = excluded.lock_expiry_height, \
                     extracted_tx_id_bytes = excluded.extracted_tx_id_bytes, \
                     account_id = COALESCE(account_id, excluded.account_id), \
                     account_uuid = COALESCE(account_uuid, excluded.account_uuid)"
            ),
            rusqlite::params![
                lock_owner.as_bytes().as_slice(),
                pool_code,
                i64::from(u32::from(lock_expiry_height)),
                tx_id_bytes,
                account_id.as_ref().map(<[u8; 16]>::as_slice),
                account_uuid.as_ref().map(<[u8; 16]>::as_slice),
            ],
        )?;
    }
    Ok(())
}

/// A transaction an earlier release extracted from a PCZT and has not seen mined.
struct EarlierPcztExtraction {
    tx_id_bytes: Vec<u8>,
    lock_owner: LockOwner,
    lock_expiry_height: zcash_protocol::consensus::BlockHeight,
}

/// Each stored, unmined transaction extracted from a retained Zally PCZT that a block above
/// `chain_tip_height` can still include.
///
/// A retained PCZT without a Zally lock owner was not created by Zally and reserves nothing.
/// One that does not parse, or whose effects do not hash to the transaction ID it is retained
/// under, reserves nothing either.
fn find_earlier_pczt_extractions(
    conn: &rusqlite::Connection,
    chain_tip_height: Option<zcash_protocol::consensus::BlockHeight>,
) -> Result<Vec<EarlierPcztExtraction>, StorageError> {
    let lookup_failed = |err: rusqlite::Error| StorageError::MigrationFailed {
        reason: format!("retained PCZT lookup failed: {err}"),
    };
    let mut statement = conn
        .prepare(
            "SELECT retained.tx_id_bytes, retained.pczt_bytes \
             FROM ext_zally_finalized_pczts retained \
             JOIN transactions stored ON stored.txid = retained.tx_id_bytes \
             WHERE stored.mined_height IS NULL",
        )
        .map_err(lookup_failed)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .map_err(lookup_failed)?;
    let mut extractions = Vec::new();
    let mut unverified_count = 0_usize;
    for row in rows {
        let (tx_id_bytes, pczt_bytes) = row.map_err(lookup_failed)?;
        let Ok(pczt) = pczt::Pczt::parse(&pczt_bytes) else {
            unverified_count += 1;
            continue;
        };
        let lock_owner = match pending_pczt_lock_owner(&pczt) {
            Ok(Some(lock_owner)) => lock_owner,
            Ok(None) => continue,
            Err(_) => {
                unverified_count += 1;
                continue;
            }
        };
        let Some((_, expiry_height)) = pczt_transaction_identity(pczt)
            .filter(|(tx_id, _)| tx_id.as_ref().as_slice() == tx_id_bytes)
        else {
            unverified_count += 1;
            continue;
        };
        let lock_expiry_height = expiry_lock_height(expiry_height);
        if chain_tip_height.is_none_or(|tip_height| lock_expiry_height > tip_height) {
            extractions.push(EarlierPcztExtraction {
                tx_id_bytes,
                lock_owner,
                lock_expiry_height,
            });
        }
    }
    if unverified_count > 0 {
        tracing::warn!(
            target: "zally::storage",
            event = "retained_pczt_unverified",
            unverified_count,
            "retained PCZTs that do not produce their transactions reserve no inputs"
        );
    }
    Ok(extractions)
}

/// ZIP 244 commits to the effects, including expiry, but excludes wallet metadata.
fn pczt_transaction_identity(pczt: pczt::Pczt) -> Option<(zcash_protocol::TxId, u32)> {
    let effects = pczt.into_effects().ok()?;
    let tx_id = zcash_primitives::transaction::txid::to_txid(
        effects.version(),
        effects.consensus_branch_id(),
        &effects
            .digest(zcash_primitives::transaction::txid::TxIdDigester, &())
            .ok()?,
    )?;
    Some((tx_id, u32::from(effects.expiry_height())))
}

/// Records the lock expiry of pending PCZT inputs whose rows predate that column, from the
/// lock `zcash_client_sqlite` still holds for the same owner.
///
/// A row whose lock is already gone keeps no expiry, so nothing ever relocks its input.
fn fill_missing_pending_pczt_lock_expiry(
    ledger: &rusqlite::Connection,
) -> Result<(), StorageError> {
    for ReceivedOutputTable {
        pool_code,
        table,
        index_column,
        ..
    } in RECEIVED_OUTPUT_TABLES
    {
        ledger
            .execute(
                &format!(
                    "UPDATE ext_zally_pending_pczt_inputs SET lock_expiry_height = ( \
                         SELECT rn.lock_expiry_height FROM {table} rn \
                         JOIN transactions t ON t.id_tx = rn.transaction_id \
                         WHERE t.txid = ext_zally_pending_pczt_inputs.tx_id_bytes \
                           AND rn.{index_column} = ext_zally_pending_pczt_inputs.output_index \
                           AND rn.lock_owner = ext_zally_pending_pczt_inputs.lock_owner) \
                     WHERE lock_expiry_height IS NULL AND pool_code = ?1"
                ),
                [pool_code],
            )
            .map_err(|err| StorageError::MigrationFailed {
                reason: format!("pending PCZT lock expiry fill failed: {err}"),
            })?;
    }
    Ok(())
}

/// Records the account of each pending PCZT owner whose rows predate the account columns,
/// when the wallet still holds an input lock for that owner.
///
/// A lock this database holds shows that the owner's PCZT was created by its account. A
/// rebuild discards the locks, so an owner whose lock is already gone keeps no account, and
/// extraction never rebinds its PCZT to a rebuilt account.
fn fill_missing_pending_pczt_account(
    db: &Db,
    ledger: &rusqlite::Connection,
    network: Network,
) -> Result<(), StorageError> {
    let fill_failed = |err: rusqlite::Error| StorageError::MigrationFailed {
        reason: format!("pending PCZT account fill failed: {err}"),
    };
    let has_unrecorded: bool = ledger
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM ext_zally_pending_pczt_inputs \
                            WHERE account_uuid IS NULL AND extracted_tx_id_bytes IS NULL)",
            [],
            |row| row.get(0),
        )
        .map_err(fill_failed)?;
    if !has_unrecorded {
        return Ok(());
    }
    let Some(PendingPcztAccount {
        account_id,
        account_uuid,
    }) = find_account(db, network)?
    else {
        return Ok(());
    };
    for ReceivedOutputTable {
        pool_code,
        table,
        index_column,
        ..
    } in RECEIVED_OUTPUT_TABLES
    {
        ledger
            .execute(
                &format!(
                    "UPDATE ext_zally_pending_pczt_inputs SET account_id = ?2, account_uuid = ?3 \
                     WHERE account_uuid IS NULL AND extracted_tx_id_bytes IS NULL AND lock_owner IN ( \
                         SELECT p.lock_owner FROM ext_zally_pending_pczt_inputs p \
                         JOIN transactions t ON t.txid = p.tx_id_bytes \
                         JOIN {table} rn ON rn.transaction_id = t.id_tx \
                           AND rn.{index_column} = p.output_index \
                           AND rn.lock_owner = p.lock_owner \
                         JOIN accounts a ON a.id = rn.account_id \
                         WHERE p.pool_code = ?1 AND a.uuid = ?3)"
                ),
                rusqlite::params![
                    pool_code,
                    account_id.as_uuid().as_bytes().as_slice(),
                    account_uuid.expose_uuid().as_bytes().as_slice(),
                ],
            )
            .map_err(fill_failed)?;
    }
    Ok(())
}

/// Ledger tables a wallet rebuild carries into the replacement database.
///
/// `ext_zally_chain_tips` is absent on purpose: chain tips are derived state that the next
/// sync records again against the rebuilt scan queue. So is `ext_zally_scan_blind_sends`: the
/// rebuilt wallet rescans from its birthday and judges each carried send's coverage afresh.
/// So is `ext_zally_pending_verified_birthday`: a pending birthday belongs to the account it
/// was created with, and only a verified rebuild records one for the rebuilt account.
const LEDGER_TABLES_KEPT_ACROSS_REBUILD: [&str; 8] = [
    "ext_zally_idempotency",
    "ext_zally_finalized_pczts",
    "ext_zally_pending_pczt_inputs",
    "ext_zally_pending_broadcast_inputs",
    "ext_zally_holds",
    "ext_zally_chain_event_cursor",
    "ext_zally_reverted_broadcasts",
    "ext_zally_send_steps",
];

/// Suffix of the sibling file a wallet rebuild writes before it replaces the live database.
const REBUILD_FILE_SUFFIX: &str = ".rebuild";

/// Suffix of the sibling file whose exclusive advisory lock marks the database's only writer.
///
/// A sibling rather than the database file itself, because on some platforms a whole-file
/// lock would collide with the byte-range locks `SQLite` takes on the database. The lock
/// file is never deleted; the operating system releases the lock with the process.
const WRITER_LOCK_FILE_SUFFIX: &str = ".lock";

/// How long opening waits for another writer to release the database before failing.
///
/// A storage handle in this process releases the lock when its wallet-db actor exits, shortly
/// after its last clone is dropped, so a wallet reopened right after the prior one was dropped
/// waits briefly instead of failing.
const WRITER_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
const WRITER_LOCK_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// Sidecar suffixes `SQLite` may keep next to a database file.
///
/// A rollback journal or WAL left next to a replaced database would be replayed into its
/// replacement, so every sidecar goes with the file it belongs to.
const DATABASE_SIDECAR_SUFFIXES: [&str; 3] = ["-journal", "-wal", "-shm"];

fn sibling_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os_path = db_path.as_os_str().to_owned();
    os_path.push(suffix);
    PathBuf::from(os_path)
}

/// Takes the exclusive advisory lock that makes the caller the only writer of the database
/// at `db_path`, across storage handles and processes.
///
/// Two writers would each keep their own per-key send lock, and one writer's rebuild would
/// swap the file under the other's open connections, losing its later ledger writes.
fn lock_database_writer(db_path: &Path) -> Result<std::fs::File, StorageError> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| StorageError::SqliteFailed {
            reason: format!("could not create database directory: {e}"),
            posture: FailurePosture::NotRetryable,
        })?;
    }
    let lock_path = sibling_path(db_path, WRITER_LOCK_FILE_SUFFIX);
    let lock_failed = |err: &dyn std::fmt::Display| StorageError::SqliteFailed {
        reason: format!(
            "could not lock wallet database writer file '{}': {err}",
            lock_path.display()
        ),
        posture: FailurePosture::RequiresOperator,
    };
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|err| lock_failed(&err))?;
    let deadline = std::time::Instant::now() + WRITER_LOCK_WAIT;
    loop {
        match lock_file.try_lock() {
            Ok(()) => return Ok(lock_file),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(WRITER_LOCK_RETRY_INTERVAL);
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(StorageError::DatabaseLocked {
                    db_path: db_path.to_path_buf(),
                });
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(lock_failed(&err)),
        }
    }
}

fn remove_database_file(path: &Path) -> Result<(), StorageError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(StorageError::SqliteFailed {
            reason: format!(
                "could not delete wallet database file '{}': {err}",
                path.display()
            ),
            posture: FailurePosture::Retryable,
        }),
    }
}

fn remove_database_sidecars(db_path: &Path) -> Result<(), StorageError> {
    for suffix in DATABASE_SIDECAR_SUFFIXES {
        remove_database_file(&sibling_path(db_path, suffix))?;
    }
    Ok(())
}

/// Rebuilds the wallet database with a fresh account in a sibling file, carries the payment
/// ledger into it, and swaps it in place of the live file.
///
/// The live file stays untouched until the replacement is complete, so a failure or crash
/// before the swap leaves the prior wallet and its ledger as they were. The caller closes
/// every connection to the live file first.
///
/// An unverified rebuild refuses to discard a live file whose verified birthday is still
/// pending, since the rebuilt wallet would accept unchecked scans.
fn rebuild_database_with_ledger(
    options: &SqliteOptions,
    account_key: &AccountKey,
    anchor: AccountAnchor,
) -> Result<AccountId, StorageError> {
    if anchor.pending_birthday.is_none()
        && let Some(pending) = PendingVerifiedBirthday::find_at(&options.db_path)?
    {
        return Err(StorageError::VerifiedBirthdayPending {
            birthday: pending.birthday(),
        });
    }
    let rebuild_path = sibling_path(&options.db_path, REBUILD_FILE_SUFFIX);
    remove_database_file(&rebuild_path)?;
    remove_database_sidecars(&rebuild_path)?;
    let prior_ephemeral_high_index = prior_ephemeral_high_index(&options.db_path)?;
    let account_id = {
        let mut rebuild_options = options.clone();
        if let Some(high_index) = prior_ephemeral_high_index {
            rebuild_options.gap_limit.ephemeral = high_index
                .saturating_add(1)
                .saturating_add(options.gap_limit.ephemeral);
        }
        let (mut db, ledger) = open_wallet_db_at(&rebuild_options, &rebuild_path)?;
        let account_id = create_account_on(
            &mut db,
            options.network,
            &options.account_name,
            account_key,
            anchor,
        )?;
        if let Some(high_index) = prior_ephemeral_high_index {
            reserve_prior_ephemeral_addresses(&mut db, options.network, account_id, high_index)?;
        }
        carry_ledger_rows(&ledger, &options.db_path)?;
        account_id
    };
    remove_database_sidecars(&options.db_path)?;
    std::fs::rename(&rebuild_path, &options.db_path).map_err(|err| StorageError::SqliteFailed {
        reason: format!(
            "could not replace wallet database '{}' with its rebuild: {err}",
            options.db_path.display()
        ),
        posture: FailurePosture::Retryable,
    })?;
    remove_database_sidecars(&rebuild_path)?;
    Ok(account_id)
}

/// Highest ephemeral (ZIP 320) address index the wallet database at `db_path` handed out or
/// saw used, or `None` when there is none.
fn prior_ephemeral_high_index(db_path: &Path) -> Result<Option<u32>, StorageError> {
    if !db_path.exists() {
        return Ok(None);
    }
    let read_failed = |err: rusqlite::Error| StorageError::SqliteFailed {
        reason: format!("could not read the prior wallet's ephemeral addresses: {err}"),
        posture: FailurePosture::NotRetryable,
    };
    let prior = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(read_failed)?;
    prior
        .query_row(
            "SELECT MAX(transparent_child_index) FROM addresses \
             WHERE key_scope = ?1 \
               AND (exposed_at_height IS NOT NULL \
                    OR id IN (SELECT address_id FROM transparent_received_outputs))",
            [EPHEMERAL_KEY_SCOPE_CODE],
            |row| row.get::<_, Option<u32>>(0),
        )
        .map_err(read_failed)
}

/// `zcash_client_sqlite`'s `addresses.key_scope` code for ephemeral (ZIP 320) addresses.
const EPHEMERAL_KEY_SCOPE_CODE: i64 = 2;

/// Reserves the rebuilt account's ephemeral addresses up to `high_index`.
///
/// A rescan recognizes an output to an ephemeral address only when the account already knows
/// the address, and a rebuilt account knows only its first gap's worth until the rescan meets
/// earlier uses. The rebuild therefore opens the new database with a gap that reaches past
/// `high_index`, so account creation derives every address up to it, and reserves them here,
/// so no new payment reuses an address the prior wallet already handed out.
fn reserve_prior_ephemeral_addresses(
    db: &mut Db,
    network: Network,
    account_id: AccountId,
    high_index: u32,
) -> Result<(), StorageError> {
    let account_uuid = resolve_account_uuid(db, network, account_id)?;
    let count = usize::try_from(high_index.saturating_add(1)).unwrap_or(usize::MAX);
    zcash_client_backend::data_api::WalletWrite::reserve_next_n_ephemeral_addresses(
        db,
        account_uuid,
        count,
        zcash_client_backend::data_api::TransactionExpiry::NEVER,
    )
    .map_err(|err| StorageError::SqliteFailed {
        reason: format!("could not reserve the prior wallet's ephemeral addresses: {err}"),
        posture: FailurePosture::NotRetryable,
    })?;
    Ok(())
}

/// Carries every unsettled wallet-created transaction into the rebuilt reverted-broadcast ledger.
///
/// The ledger, not `zcash_client_sqlite`'s `created` flag, decides what goes along: a step a
/// previous rebuild stored again has no creation record, and leaving it behind would strand
/// its key after a second rebuild.
///
/// A transaction is unsettled when an idempotency key still names it or one of the earlier
/// steps of the send it pays, it still has pending-broadcast rows, or an active dispense hold
/// was finalized with it. Every step of a multi-step send goes along, so the rebuilt wallet can
/// store the funding step's outputs before the rescan meets the block that spends them.
///
/// The rebuild discards the transaction records `zcash_client_sqlite` keeps, so without its
/// raw bytes and expiry the rebuilt wallet could neither judge nor resubmit such a
/// transaction, and its idempotency key would stay bound forever. One that the rescan finds
/// mined leaves the ledger through the usual join on `transactions`.
///
/// An unmined transaction the ledger does not name is left behind: no submitter received it
/// from the send path, or its key was released because it can never be mined. The driver
/// resubmits what this ledger holds, so carrying such a transaction would broadcast a
/// payment whose key may already have paid a replacement.
const UNSETTLED_SENDS_CARRY_SQL: &str = "\
    INSERT OR IGNORE INTO main.ext_zally_reverted_broadcasts \
        (tx_id_bytes, raw_tx_bytes, expiry_height, reverted_from_height, recorded_at_ms, \
         resubmitted_at_ms) \
    SELECT t.txid, t.raw, IFNULL(t.expiry_height, 0), t.mined_height, ?1, NULL \
    FROM prior.transactions t \
    WHERE t.raw IS NOT NULL \
      AND (t.txid IN (SELECT tx_id_bytes FROM prior.ext_zally_idempotency \
                      WHERE unmineable_at_height IS NULL) \
           OR t.txid IN (SELECT s.tx_id_bytes FROM prior.ext_zally_send_steps s \
                         JOIN prior.ext_zally_idempotency i \
                           ON i.idempotency_key = s.idempotency_key \
                         WHERE i.unmineable_at_height IS NULL) \
           OR t.txid IN (SELECT broadcast_tx_id \
                         FROM prior.ext_zally_pending_broadcast_inputs) \
           OR t.txid IN (SELECT finalized_tx_id FROM prior.ext_zally_holds \
                         WHERE finalized_tx_id IS NOT NULL AND released_at_ms IS NULL))";

/// Steps of every unsettled carried send, in submission order, with their bytes.
///
/// A send is carried while any of its steps has a reverted-broadcast row, and unsettled while
/// its key is bound and `zcash_client_sqlite` has not seen its paying step mined. Every step
/// is listed, mined or not, so a funding step's outputs are stored again until the paying
/// step is mined, whichever ledger still holds its bytes.
const CARRIED_SEND_STEPS_SQL: &str = "\
    SELECT s.idempotency_key, i.tx_id_bytes, s.tx_id_bytes, IFNULL(r.raw_tx_bytes, step.raw) \
    FROM ext_zally_send_steps s \
    JOIN ext_zally_idempotency i \
      ON i.idempotency_key = s.idempotency_key AND i.unmineable_at_height IS NULL \
    LEFT JOIN ext_zally_reverted_broadcasts r ON r.tx_id_bytes = s.tx_id_bytes \
    LEFT JOIN transactions step ON step.txid = s.tx_id_bytes \
    LEFT JOIN transactions paying ON paying.txid = i.tx_id_bytes \
    WHERE paying.mined_height IS NULL \
      AND s.idempotency_key IN ( \
          SELECT carried.idempotency_key FROM ext_zally_send_steps carried \
          JOIN ext_zally_reverted_broadcasts reverted \
            ON reverted.tx_id_bytes = carried.tx_id_bytes) \
    ORDER BY s.idempotency_key ASC, s.step_index ASC";

/// Whether `zcash_client_sqlite` records the transparent output `outpoint` as the wallet's.
const RECEIVED_TRANSPARENT_OUTPUT_EXISTS_SQL: &str = "\
    SELECT EXISTS ( \
        SELECT 1 FROM transparent_received_outputs tro \
        JOIN transactions t ON t.id_tx = tro.transaction_id \
        WHERE t.txid = ?1 AND tro.output_index = ?2)";

/// Parses a transaction the wallet stored. Version 5 and later transactions carry their own
/// consensus branch, so the branch passed for earlier versions does not apply to them.
fn read_stored_transaction(
    raw_tx_bytes: &[u8],
) -> Result<zcash_primitives::transaction::Transaction, StorageError> {
    zcash_primitives::transaction::Transaction::read(
        raw_tx_bytes,
        zcash_protocol::consensus::BranchId::Nu5,
    )
    .map_err(|err| StorageError::SqliteFailed {
        reason: format!("stored transaction does not parse: {err}"),
        posture: FailurePosture::NotRetryable,
    })
}

/// Parses the full transaction of a shielded receive: the bytes must be exactly the
/// serialization of `tx_id`.
fn read_received_transaction(
    raw_tx_bytes: &[u8],
    tx_id: TxId,
) -> Result<zcash_primitives::transaction::Transaction, StorageError> {
    let mismatch =
        |reason: String| StorageError::ShieldedReceiveTransactionMismatch { tx_id, reason };
    let mut unread = raw_tx_bytes;
    let transaction = zcash_primitives::transaction::Transaction::read(
        &mut unread,
        zcash_protocol::consensus::BranchId::Nu5,
    )
    .map_err(|err| mismatch(format!("the bytes do not parse: {err}")))?;
    if !unread.is_empty() {
        return Err(mismatch(format!(
            "{} bytes follow the transaction",
            unread.len()
        )));
    }
    let parsed_tx_id = TxId::from_bytes(*transaction.txid().as_ref());
    if parsed_tx_id != tx_id {
        return Err(mismatch(format!(
            "the bytes encode transaction {parsed_tx_id}"
        )));
    }
    Ok(transaction)
}

/// One carried send: its paying transaction and its steps in submission order.
struct CarriedSend {
    paying_tx_id: TxId,
    steps: Vec<CarriedStep>,
}

struct CarriedStep {
    tx_id: TxId,
    raw_tx_bytes: Option<Vec<u8>>,
}

fn list_carried_send_steps(
    ledger: &rusqlite::Connection,
) -> Result<Vec<CarriedSend>, StorageError> {
    let lookup_failed = |err: rusqlite::Error| StorageError::SqliteFailed {
        reason: format!("carried send-step lookup failed: {err}"),
        posture: sqlite_failure_posture(&err),
    };
    let mut stmt = ledger
        .prepare(CARRIED_SEND_STEPS_SQL)
        .map_err(lookup_failed)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, Option<Vec<u8>>>(3)?,
            ))
        })
        .map_err(lookup_failed)?;
    let mut sends: Vec<(String, CarriedSend)> = Vec::new();
    for row in rows {
        let (key, paying_bytes, step_bytes, raw_tx_bytes) = row.map_err(lookup_failed)?;
        let step = CarriedStep {
            tx_id: decode_txid_bytes(step_bytes, "ext_zally_send_steps.tx_id_bytes")?,
            raw_tx_bytes,
        };
        match sends.last_mut() {
            Some((last_key, send)) if *last_key == key => send.steps.push(step),
            _ => sends.push((
                key,
                CarriedSend {
                    paying_tx_id: decode_txid_bytes(
                        paying_bytes,
                        "ext_zally_idempotency.tx_id_bytes",
                    )?,
                    steps: vec![step],
                },
            )),
        }
    }
    Ok(sends.into_iter().map(|(_, send)| send).collect())
}

/// Marks `paying_tx_ids` as sends the scan may pass without recognizing them mined.
///
/// The mark stays until the send is released: once a scan ran without the earlier steps'
/// outputs, it may already have passed the paying step, and outputs recorded later do not
/// make that scan see it.
fn record_scan_blind_sends(
    ledger: &rusqlite::Connection,
    paying_tx_ids: &[TxId],
) -> Result<(), StorageError> {
    let recorded_at_ms = current_unix_ms_for_ledger();
    for tx_id in paying_tx_ids {
        ledger
            .execute(
                "INSERT OR IGNORE INTO ext_zally_scan_blind_sends (tx_id_bytes, recorded_at_ms) \
                 VALUES (?1, ?2)",
                rusqlite::params![tx_id.as_bytes().as_slice(), recorded_at_ms],
            )
            .map_err(|err| StorageError::SqliteFailed {
                reason: format!("scan-blind send record failed: {err}"),
                posture: sqlite_failure_posture(&err),
            })?;
    }
    Ok(())
}

fn list_scan_blind_sends(ledger: &rusqlite::Connection) -> Result<Vec<TxId>, StorageError> {
    let lookup_failed = |err: rusqlite::Error| StorageError::SqliteFailed {
        reason: format!("scan-blind send lookup failed: {err}"),
        posture: sqlite_failure_posture(&err),
    };
    let mut stmt = ledger
        .prepare("SELECT tx_id_bytes FROM ext_zally_scan_blind_sends")
        .map_err(lookup_failed)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, Vec<u8>>(0))
        .map_err(lookup_failed)?;
    let mut tx_ids = Vec::new();
    for row in rows {
        tx_ids.push(decode_txid_bytes(
            row.map_err(lookup_failed)?,
            "ext_zally_scan_blind_sends.tx_id_bytes",
        )?);
    }
    Ok(tx_ids)
}

/// Storing a carried send's steps, or checking that the wallet records their outputs, failed.
///
/// The failure is `Retryable` when the database could not serve the call (busy or locked, out
/// of space or memory, or an I/O call failed) and nothing is known about the send. It is
/// `NotRetryable` when the send's own data cannot be stored or checked and a retry would fail
/// the same way.
fn send_step_failure_from_sqlite(error: &rusqlite::Error, context: &str) -> StorageError {
    StorageError::SqliteFailed {
        reason: format!("{context}: {error}"),
        posture: sqlite_failure_posture(error),
    }
}

/// [`send_step_failure_from_sqlite`] for a failure `zcash_client_sqlite` reports.
fn send_step_failure_from_client(error: &SqliteClientError, context: &str) -> StorageError {
    if let SqliteClientError::DbError(sqlite_error) = error {
        return send_step_failure_from_sqlite(sqlite_error, context);
    }
    let posture = if matches!(error, SqliteClientError::Io(_)) {
        FailurePosture::Retryable
    } else {
        FailurePosture::NotRetryable
    };
    StorageError::SqliteFailed {
        reason: format!("{context}: {error}"),
        posture,
    }
}

/// `Retryable` for a failure of the database rather than of the statement: busy, locked, out
/// of space or memory, or an I/O error; `NotRetryable` otherwise.
fn sqlite_failure_posture(error: &rusqlite::Error) -> FailurePosture {
    match error.sqlite_error_code() {
        Some(
            rusqlite::ErrorCode::DatabaseBusy
            | rusqlite::ErrorCode::DatabaseLocked
            | rusqlite::ErrorCode::SystemIoFailure
            | rusqlite::ErrorCode::DiskFull
            | rusqlite::ErrorCode::OutOfMemory,
        ) => FailurePosture::Retryable,
        _ => FailurePosture::NotRetryable,
    }
}

/// Records which of `carried` the scan may pass blind, from each send's coverage as
/// `store_and_check` reports it, and returns every send marked so far.
///
/// A send without coverage, or whose steps fail to store or check with a `NotRetryable`
/// failure, is marked. A `Retryable` failure marks nothing for that send and fails the call
/// after the other sends are settled, so the caller does not scan without that send's outputs
/// and no verdict judges it in that pass; the next call tries it again.
fn settle_scan_blind_sends(
    ledger: &rusqlite::Connection,
    carried: &[CarriedSend],
    mut store_and_check: impl FnMut(&CarriedSend) -> Result<bool, StorageError>,
) -> Result<Vec<TxId>, StorageError> {
    let mut blind = Vec::new();
    let mut transient_failure = None;
    for send in carried {
        match store_and_check(send) {
            Ok(true) => {}
            Ok(false) => blind.push(send.paying_tx_id),
            Err(error) if error.posture() == FailurePosture::Retryable => {
                tracing::warn!(
                    target: "zally::storage",
                    event = "carried_send_steps_store_interrupted",
                    paying_tx_id = %send.paying_tx_id,
                    %error,
                    "could not store a carried send's steps now; the next scan step retries"
                );
                if transient_failure.is_none() {
                    transient_failure = Some(error);
                }
            }
            Err(error) => {
                tracing::warn!(
                    target: "zally::storage",
                    event = "carried_send_steps_unstorable",
                    paying_tx_id = %send.paying_tx_id,
                    %error,
                    "could not store or check a carried send's steps; it is held as scan-blind"
                );
                blind.push(send.paying_tx_id);
            }
        }
    }
    record_scan_blind_sends(ledger, &blind)?;
    if let Some(error) = transient_failure {
        return Err(error);
    }
    list_scan_blind_sends(ledger)
}

/// Stores each step of `send` that still has its bytes, in submission order.
fn store_send_steps(
    db: &mut Db,
    params: &zally_core::NetworkParameters,
    send: &CarriedSend,
) -> Result<(), StorageError> {
    for step in &send.steps {
        let Some(raw_tx_bytes) = step.raw_tx_bytes.as_deref() else {
            continue;
        };
        let transaction = read_stored_transaction(raw_tx_bytes)?;
        zcash_client_backend::data_api::wallet::decrypt_and_store_transaction(
            params,
            db,
            &transaction,
            None,
        )
        .map_err(|err| send_step_failure_from_client(&err, "storing a carried step failed"))?;
    }
    Ok(())
}

/// Whether every output a later step of `send` spends from an earlier step is recorded as the
/// wallet's, so a scan recognizes the later step mined even in the same block.
fn are_funding_outputs_recorded(
    ledger: &rusqlite::Connection,
    send: &CarriedSend,
) -> Result<bool, StorageError> {
    let step_ids: Vec<TxId> = send.steps.iter().map(|step| step.tx_id).collect();
    for step in send.steps.iter().skip(1) {
        let Some(raw_tx_bytes) = step.raw_tx_bytes.as_deref() else {
            return Ok(false);
        };
        let transaction = read_stored_transaction(raw_tx_bytes)?;
        for input in transaction
            .transparent_bundle()
            .map_or_default(zcash_transparent::bundle::Bundle::vin)
        {
            let prevout_tx_id = TxId::from_bytes(*input.prevout().hash());
            if !step_ids.contains(&prevout_tx_id) {
                continue;
            }
            let is_recorded = ledger
                .query_row(
                    RECEIVED_TRANSPARENT_OUTPUT_EXISTS_SQL,
                    rusqlite::params![prevout_tx_id.as_bytes().as_slice(), input.prevout().n()],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|err| {
                    send_step_failure_from_sqlite(&err, "funding output lookup failed")
                })?;
            if !is_recorded {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Columns `table` has in both the rebuilt and the prior database, comma-separated.
///
/// A prior ledger can predate a column added since; naming the shared columns keeps the copy
/// independent of column order and lets the new column take its default.
fn shared_ledger_columns(
    connection: &rusqlite::Connection,
    table: &str,
) -> Result<String, rusqlite::Error> {
    let column_names = |schema: &str| -> Result<Vec<String>, rusqlite::Error> {
        let mut statement = connection.prepare("SELECT name FROM pragma_table_info(?1, ?2)")?;
        let names = statement
            .query_map([table, schema], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(names)
    };
    let prior_columns = column_names("prior")?;
    Ok(column_names("main")?
        .into_iter()
        .filter(|column| prior_columns.contains(column))
        .collect::<Vec<_>>()
        .join(", "))
}

/// Copies every ledger row the rebuild keeps from the database at `prior_path` into the
/// database `ledger` is connected to, in one transaction.
fn carry_ledger_rows(ledger: &rusqlite::Connection, prior_path: &Path) -> Result<(), StorageError> {
    if !prior_path.exists() {
        return Ok(());
    }
    let prior_path_text = prior_path
        .to_str()
        .ok_or_else(|| StorageError::SqliteFailed {
            reason: format!(
                "wallet database path '{}' is not valid UTF-8",
                prior_path.display()
            ),
            posture: FailurePosture::RequiresOperator,
        })?;
    let ledger_failure = |err: rusqlite::Error| StorageError::SqliteFailed {
        reason: format!("carrying the ledger into the rebuilt wallet failed: {err}"),
        posture: FailurePosture::NotRetryable,
    };
    ledger
        .execute("ATTACH DATABASE ?1 AS prior", [prior_path_text])
        .map_err(ledger_failure)?;
    let copied = (|| {
        let transaction = ledger.unchecked_transaction()?;
        for table in LEDGER_TABLES_KEPT_ACROSS_REBUILD {
            let columns = shared_ledger_columns(&transaction, table)?;
            if columns.is_empty() {
                continue;
            }
            transaction.execute(
                &format!(
                    "INSERT INTO main.{table} ({columns}) SELECT {columns} FROM prior.{table}"
                ),
                [],
            )?;
        }
        transaction.execute(UNSETTLED_SENDS_CARRY_SQL, [current_unix_ms_for_ledger()])?;
        transaction.commit()
    })();
    let detached = ledger.execute("DETACH DATABASE prior", []);
    copied.map_err(ledger_failure)?;
    detached.map_err(ledger_failure)?;
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "async-trait expands the WalletStorage impl; contiguous methods preserve the trait boundary"
)]
#[async_trait]
impl WalletStorage for Sqlite {
    async fn open_or_create(&self) -> Result<(), StorageError> {
        self.dispatch(|state, options| {
            if matches!(state, WalletDbState::Opened { .. }) {
                return Ok(());
            }
            let writer_lock = lock_database_writer(&options.db_path)?;
            let (mut db, ledger) = open_wallet_db(options)?;
            restore_pending_pczt_locks(&mut db, &ledger)?;
            *state = WalletDbState::Opened {
                db,
                ledger,
                writer_lock,
            };
            Ok(())
        })
        .await
    }

    async fn create_account_for_seed(
        &self,
        seed: &SeedMaterial,
        prior_chain_state: TreeStateArtifact,
    ) -> Result<AccountId, StorageError> {
        let anchor = AccountAnchor::unchecked(prior_chain_state, self.options.network)?;
        self.create_account_at(seed, anchor).await
    }

    async fn recreate_with_account(
        &self,
        seed: &SeedMaterial,
        prior_chain_state: TreeStateArtifact,
    ) -> Result<AccountId, StorageError> {
        let anchor = AccountAnchor::unchecked(prior_chain_state, self.options.network)?;
        self.rebuild_with_account(seed, anchor).await
    }

    async fn find_account_for_seed(
        &self,
        seed: &SeedMaterial,
    ) -> Result<Option<AccountId>, StorageError> {
        let network = self.options.network;
        let ufvk = derive_ufvk(network, seed, zip32::AccountId::ZERO)
            .map_err(|e| map_derivation_error(&e))?;

        self.with_db(move |db| find_account_identity(db, network, &ufvk, AccountKind::SeedDerived))
            .await
    }

    async fn create_account_for_ufvk(
        &self,
        ufvk: &Ufvk,
        prior_chain_state: TreeStateArtifact,
    ) -> Result<AccountId, StorageError> {
        let network = self.options.network;
        ensure_storage_network(network, ufvk.network())?;
        let anchor = AccountAnchor::unchecked(prior_chain_state, network)?;
        let account_name = self.options.account_name.clone();
        let account_key = AccountKey::Ufvk(Box::new(ufvk.as_unified_full_viewing_key().clone()));

        self.with_db_mut(move |db| {
            create_account_on(db, network, &account_name, &account_key, anchor)
        })
        .await
    }

    async fn find_account_for_ufvk(&self, ufvk: &Ufvk) -> Result<Option<AccountId>, StorageError> {
        let network = self.options.network;
        ensure_storage_network(network, ufvk.network())?;
        let key = ufvk.as_unified_full_viewing_key().clone();
        self.with_db(move |db| find_account_identity(db, network, &key, AccountKind::UfvkImported))
            .await
    }

    async fn recreate_with_ufvk_account(
        &self,
        ufvk: &Ufvk,
        prior_chain_state: TreeStateArtifact,
    ) -> Result<AccountId, StorageError> {
        let network = self.options.network;
        ensure_storage_network(network, ufvk.network())?;
        let anchor = AccountAnchor::unchecked(prior_chain_state, network)?;
        let key = ufvk.as_unified_full_viewing_key().clone();
        let requested_id = account_id_from_ufvk(network, &key)?;
        self.recreate_with(AccountKey::Ufvk(Box::new(key)), Some(requested_id), anchor)
            .await
    }

    async fn get_account_ufvk(&self, account_id: AccountId) -> Result<Ufvk, StorageError> {
        let network = self.options.network;
        self.with_db(move |db| {
            let ufvk = db
                .get_unified_full_viewing_keys()
                .map_err(|e| map_sqlite_error(&e))?
                .into_values()
                .next()
                .ok_or(StorageError::AccountNotFound)?;
            if account_id_from_ufvk(network, &ufvk)? != account_id {
                return Err(StorageError::AccountNotFound);
            }
            Ufvk::new(network, ufvk).map_err(|err| StorageError::KeyDerivationFailed {
                reason: err.to_string(),
            })
        })
        .await
    }

    async fn derive_next_address(
        &self,
        account_id: AccountId,
    ) -> Result<UnifiedAddress, StorageError> {
        let network = self.options.network;

        // Omitting transparent receivers keeps issuance independent of the BIP-44 gap limit.
        self.with_db_mut(move |db| {
            let sqlite_uuid = resolve_account_uuid(db, network, account_id)?;
            let outcome = db
                .get_next_available_address(sqlite_uuid, UnifiedAddressRequest::SHIELDED)
                .map_err(|e| map_sqlite_error(&e))?;
            let (address, _diversifier) = outcome.ok_or(StorageError::AccountNotFound)?;
            Ok(address)
        })
        .await
    }

    async fn derive_next_address_with_transparent(
        &self,
        account_id: AccountId,
    ) -> Result<UnifiedAddress, StorageError> {
        let network = self.options.network;

        self.with_db_mut(move |db| {
            let sqlite_uuid = resolve_account_uuid(db, network, account_id)?;
            let outcome = db
                .get_next_available_address(sqlite_uuid, UnifiedAddressRequest::AllAvailableKeys)
                .map_err(|e| gap_limit_reached(&e).unwrap_or_else(|| map_sqlite_error(&e)))?;
            let (address, _diversifier) = outcome.ok_or(StorageError::AccountNotFound)?;
            Ok(address)
        })
        .await
    }

    async fn list_transparent_receivers(
        &self,
    ) -> Result<Vec<crate::wallet::TransparentReceiverRow>, StorageError> {
        let network = self.options.network;
        self.with_db(move |db| {
            let accounts = db
                .get_unified_full_viewing_keys()
                .map_err(|e| map_sqlite_error(&e))?;
            let mut receivers = Vec::new();
            for (account_uuid, ufvk) in &accounts {
                let account_id = account_id_from_ufvk(network, ufvk)?;
                let transparent_addresses = db
                    .get_transparent_receivers(*account_uuid, true, true)
                    .map_err(|e| map_sqlite_error(&e))?;
                for receiver in transparent_addresses.into_keys() {
                    let Some(address) = receiver.legacy() else {
                        continue;
                    };
                    let script = Script::from(address.script());
                    receivers.push(crate::wallet::TransparentReceiverRow::new(
                        account_id, script.0.0,
                    ));
                }
            }
            Ok(receivers)
        })
        .await
    }

    async fn record_transparent_utxos(
        &self,
        min_scanned_height: Option<BlockHeight>,
        utxos: Vec<crate::wallet::TransparentUtxoRow>,
    ) -> Result<u64, StorageError> {
        self.with_db_mut_and_ledger(move |db, ledger| {
            ensure_scan_frontier_at_least(db, min_scanned_height)?;
            put_transparent_utxo_rows(db, ledger, utxos)
        })
        .await
    }

    async fn record_transparent_unspent_set(
        &self,
        min_scanned_height: Option<BlockHeight>,
        unspent_set: crate::wallet::TransparentUnspentSet,
    ) -> Result<crate::wallet::TransparentUnspentSetRecorded, StorageError> {
        if unspent_set.network != self.options.network {
            return Err(StorageError::ScanArtifactInvalid {
                field: "unspent_set.network",
                reason: format!(
                    "source network {:?} differs from storage network {:?}",
                    unspent_set.network, self.options.network
                ),
            });
        }
        let network = self.options.network;
        self.with_db_mut_and_ledger(move |db, ledger| {
            ensure_scan_frontier_at_least(db, min_scanned_height)?;
            let crate::wallet::TransparentUnspentSet {
                network: _,
                script_pub_key_bytes,
                observed_at_height,
                utxos,
            } = unspent_set;
            let reported_tx_ids: HashSet<TxId> = utxos.iter().map(|utxo| utxo.tx_id).collect();
            let recorded_count = put_transparent_utxo_rows(db, ledger, utxos)?;
            let Some(chain_tip) = db.chain_height().map_err(|e| map_sqlite_error(&e))? else {
                return Ok(crate::wallet::TransparentUnspentSetRecorded {
                    network,
                    recorded_count,
                    retired_outpoints: Vec::new(),
                });
            };
            let retired_outpoints = retire_unreported_transparent_utxos(
                ledger,
                &script_pub_key_bytes,
                observed_at_height,
                BlockHeight::from(u32::from(chain_tip).saturating_add(1)),
                &reported_tx_ids,
            )?;
            Ok(crate::wallet::TransparentUnspentSetRecorded {
                network,
                recorded_count,
                retired_outpoints,
            })
        })
        .await
    }

    fn network(&self) -> Network {
        self.options.network
    }

    fn kind(&self) -> crate::wallet::StorageKind {
        crate::wallet::StorageKind::Sqlite
    }

    async fn resolve_sapling_prover(
        &self,
    ) -> Result<zcash_proofs::prover::LocalTxProver, StorageError> {
        resolve_sapling_prover_on_blocking_pool(
            self.options.sapling_proving_parameter_paths.clone(),
        )
        .await
    }

    fn checked_birthdays(&self) -> Option<&dyn CheckedBirthdayStorage> {
        Some(self)
    }

    async fn scan_blocks(
        &self,
        request: crate::wallet::ScanRequest,
    ) -> Result<crate::wallet::ScanResult, StorageError> {
        let scan = PreparedScan::new(request, self.options.network)?;
        self.with_db_mut_and_ledger(move |db, ledger| {
            require_birthday_complete(ledger)?;
            scan.run(db, ledger)
        })
        .await
    }

    async fn scan_blocks_to_tip(
        &self,
        chain_tips: ChainTips,
        request: crate::wallet::ScanRequest,
    ) -> Result<crate::wallet::ScanResult, StorageError> {
        validate_chain_tips(chain_tips)?;
        let scan = PreparedScan::new(request, self.options.network)?;
        self.with_db_mut_and_ledger(move |db, ledger| {
            require_birthday_complete(ledger)?;
            update_upstream_chain_tip(db, chain_tips.visible)?;
            upsert_chain_tips(ledger, chain_tips)?;
            scan.run(db, ledger)
        })
        .await
    }

    async fn scan_blocks_to_state(
        &self,
        request: crate::wallet::ScanRequest,
        expected: TreeStateArtifact,
    ) -> Result<crate::wallet::ScanResult, StorageError> {
        let from_height = request.from_height;
        let from_block_hash = request.from_state.block_hash;
        let scan = StateCheckedScan::new(request, expected, self.options.network)?;
        self.with_db_mut_and_ledger(move |db, ledger| {
            let scanned =
                db.transactionally_with_extension(
                    |wdb, ext| match PendingVerifiedBirthday::find_in(ext)? {
                        Some(pending) => {
                            pending.scan(ext, from_height, from_block_hash, || scan.run(wdb))
                        }
                        None => scan.run(wdb),
                    },
                )?;
            restore_pending_pczt_locks(db, ledger)?;
            Ok(scanned)
        })
        .await
    }

    async fn suggest_scan_ranges(&self) -> Result<Vec<ScanRange>, StorageError> {
        self.with_db(move |db| {
            WalletRead::suggest_scan_ranges(db).map_err(|err| StorageError::SqliteFailed {
                reason: format!("suggest_scan_ranges failed: {err}"),
                posture: FailurePosture::NotRetryable,
            })
        })
        .await
    }

    async fn put_subtree_roots(
        &self,
        pool: ShieldedPool,
        start_index: u64,
        roots: Vec<(BlockHeight, [u8; 32])>,
    ) -> Result<(), StorageError> {
        self.with_db_mut(move |db| match pool {
            ShieldedPool::Sapling => {
                let typed = roots
                    .into_iter()
                    .map(|(height, bytes)| {
                        let node =
                            SaplingNode::from_bytes(bytes)
                                .into_option()
                                .ok_or_else(|| StorageError::SqliteFailed {
                                    reason: "invalid sapling subtree root hash".to_owned(),
                                    posture: FailurePosture::NotRetryable,
                                })?;
                        let end = zcash_protocol::consensus::BlockHeight::from(height.as_u32());
                        Ok(CommitmentTreeRoot::from_parts(end, node))
                    })
                    .collect::<Result<Vec<_>, StorageError>>()?;
                db.put_sapling_subtree_roots(start_index, &typed)
                    .map_err(|err| StorageError::SqliteFailed {
                        reason: format!("put_sapling_subtree_roots failed: {err}"),
                        posture: FailurePosture::NotRetryable,
                    })
            }
            ShieldedPool::Orchard => {
                let typed = roots
                    .into_iter()
                    .map(|(height, bytes)| {
                        let node = MerkleHashOrchard::from_bytes(&bytes)
                            .into_option()
                            .ok_or_else(|| StorageError::SqliteFailed {
                                reason: "invalid orchard subtree root hash".to_owned(),
                                posture: FailurePosture::NotRetryable,
                            })?;
                        let end = zcash_protocol::consensus::BlockHeight::from(height.as_u32());
                        Ok(CommitmentTreeRoot::from_parts(end, node))
                    })
                    .collect::<Result<Vec<_>, StorageError>>()?;
                db.put_orchard_subtree_roots(start_index, &typed)
                    .map_err(|err| StorageError::SqliteFailed {
                        reason: format!("put_orchard_subtree_roots failed: {err}"),
                        posture: FailurePosture::NotRetryable,
                    })
            }
            ShieldedPool::Ironwood => {
                let typed = roots
                    .into_iter()
                    .map(|(height, bytes)| {
                        let node = MerkleHashOrchard::from_bytes(&bytes)
                            .into_option()
                            .ok_or_else(|| StorageError::SqliteFailed {
                                reason: "invalid ironwood subtree root hash".to_owned(),
                                posture: FailurePosture::NotRetryable,
                            })?;
                        let end = zcash_protocol::consensus::BlockHeight::from(height.as_u32());
                        Ok(CommitmentTreeRoot::from_parts(end, node))
                    })
                    .collect::<Result<Vec<_>, StorageError>>()?;
                db.put_ironwood_subtree_roots(start_index, &typed)
                    .map_err(|err| StorageError::SqliteFailed {
                        reason: format!("put_ironwood_subtree_roots failed: {err}"),
                        posture: FailurePosture::NotRetryable,
                    })
            }
        })
        .await
    }

    async fn revert_blocks_above(
        &self,
        chain_state: TreeStateArtifact,
        applied_cursor: Option<Vec<u8>>,
    ) -> Result<crate::wallet::RevertedBlocks, StorageError> {
        let network = self.options.network;
        let chain_state = tree_state_to_upstream(chain_state, network)?;
        self.with_db_mut_and_ledger(move |db, ledger| {
            require_birthday_complete(ledger)?;
            let target = chain_state.block_height();
            let first_reverted = BlockHeight::from(u32::from(target).saturating_add(1));
            let highest = BlockHeight::from(u32::MAX);
            let (account_id, account_uuid) = resolve_account(db, network)?;
            let receives = query_received_shielded_notes_in_range(
                ledger,
                first_reverted,
                highest,
                account_uuid,
                account_id,
            )?;
            let transactions = query_wallet_tx_ids_mined_in_range(ledger, first_reverted, highest)?;
            let recorded_at_ms = current_unix_ms_for_ledger();
            db.transactionally_with_extension(|wdb, ext| {
                ext.execute(
                    "INSERT INTO ext_zally_reverted_broadcasts \
                         (tx_id_bytes, raw_tx_bytes, expiry_height, reverted_from_height, \
                          recorded_at_ms, resubmitted_at_ms) \
                     SELECT txid, raw, IFNULL(expiry_height, 0), mined_height, ?2, NULL \
                     FROM transactions \
                     WHERE created IS NOT NULL AND raw IS NOT NULL AND mined_height > ?1 \
                     ON CONFLICT (tx_id_bytes) DO UPDATE SET \
                         reverted_from_height = excluded.reverted_from_height, \
                         recorded_at_ms = excluded.recorded_at_ms, \
                         resubmitted_at_ms = NULL",
                    rusqlite::params![u32::from(target), recorded_at_ms],
                )?;
                WalletWrite::truncate_to_chain_state(wdb, chain_state)?;
                if let Some(cursor_bytes) = applied_cursor.as_deref() {
                    ext.execute(
                        CHAIN_EVENT_CURSOR_UPSERT_SQL,
                        rusqlite::params![cursor_bytes, recorded_at_ms],
                    )?;
                }
                Ok::<_, SqliteClientError>(())
            })
            .map_err(|err| StorageError::SqliteFailed {
                reason: format!("revert_blocks_above failed: {err}"),
                posture: FailurePosture::NotRetryable,
            })?;
            Ok(crate::wallet::RevertedBlocks {
                receives,
                transactions,
            })
        })
        .await
    }

    async fn find_highest_scanned_height(&self) -> Result<Option<BlockHeight>, StorageError> {
        self.with_db(move |db| {
            let scanned = WalletRead::block_max_scanned(db).map_err(|e| map_sqlite_error(&e))?;
            Ok(scanned.map(|metadata| BlockHeight::from(u32::from(metadata.block_height()))))
        })
        .await
    }

    async fn find_scanned_block_hash(
        &self,
        height: BlockHeight,
    ) -> Result<Option<BlockHash>, StorageError> {
        let target = zcash_protocol::consensus::BlockHeight::from(height.as_u32());
        self.with_db(move |db| {
            let hash = WalletRead::get_block_hash(db, target).map_err(|e| map_sqlite_error(&e))?;
            Ok(hash.map(|hash| BlockHash::from_bytes(hash.0)))
        })
        .await
    }

    async fn find_chain_event_cursor(&self) -> Result<Option<Vec<u8>>, StorageError> {
        self.with_ledger(move |conn| {
            conn.query_row(
                "SELECT cursor_bytes FROM ext_zally_chain_event_cursor WHERE id = 0",
                [],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()
            .map_err(|err| StorageError::SqliteFailed {
                reason: format!("ext_zally_chain_event_cursor lookup failed: {err}"),
                posture: FailurePosture::NotRetryable,
            })
        })
        .await
    }

    async fn record_chain_event_cursor(&self, cursor_bytes: Vec<u8>) -> Result<(), StorageError> {
        let recorded_at_ms = current_unix_ms_for_ledger();
        self.with_ledger(move |conn| {
            conn.execute(
                CHAIN_EVENT_CURSOR_UPSERT_SQL,
                rusqlite::params![cursor_bytes, recorded_at_ms],
            )
            .map(|_| ())
            .map_err(|err| StorageError::SqliteFailed {
                reason: format!("ext_zally_chain_event_cursor upsert failed: {err}"),
                posture: FailurePosture::NotRetryable,
            })
        })
        .await
    }

    async fn clear_chain_event_cursor(&self) -> Result<(), StorageError> {
        self.with_ledger(move |conn| {
            conn.execute("DELETE FROM ext_zally_chain_event_cursor", [])
                .map(|_| ())
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("ext_zally_chain_event_cursor delete failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })
        })
        .await
    }

    async fn list_reverted_broadcasts(
        &self,
    ) -> Result<Vec<crate::RevertedBroadcastRow>, StorageError> {
        self.with_ledger(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT r.tx_id_bytes, r.raw_tx_bytes, r.expiry_height, \
                            r.reverted_from_height, t.mined_height, r.resubmitted_at_ms \
                     FROM ext_zally_reverted_broadcasts r \
                     LEFT JOIN transactions t ON t.txid = r.tx_id_bytes \
                     ORDER BY r.recorded_at_ms ASC, r.tx_id_bytes ASC",
                )
                .map_err(|err| map_sqlite_error(&err))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, u32>(2)?,
                        row.get::<_, Option<u32>>(3)?,
                        row.get::<_, Option<u32>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                    ))
                })
                .map_err(|err| map_sqlite_error(&err))?;
            let mut reverted = Vec::new();
            for row in rows {
                let (
                    tx_id_bytes,
                    raw_tx_bytes,
                    expiry_height,
                    reverted_from_height,
                    mined_height,
                    resubmitted_at_ms,
                ) = row.map_err(|err| StorageError::SqliteFailed {
                    reason: format!("ext_zally_reverted_broadcasts row decode failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
                reverted.push(crate::RevertedBroadcastRow {
                    tx_id: decode_txid_bytes(
                        tx_id_bytes,
                        "ext_zally_reverted_broadcasts.tx_id_bytes",
                    )?,
                    raw_tx_bytes,
                    expiry_height: BlockHeight::from(expiry_height),
                    reverted_from_height: reverted_from_height.map(BlockHeight::from),
                    mined_height: mined_height.map(BlockHeight::from),
                    resubmitted_at_ms: resubmitted_at_ms
                        .map(|at_ms| {
                            u64::try_from(at_ms).map_err(|_| StorageError::RowValueOutOfRange {
                                column: "ext_zally_reverted_broadcasts.resubmitted_at_ms",
                                raw: at_ms.to_string(),
                            })
                        })
                        .transpose()?,
                });
            }
            Ok(reverted)
        })
        .await
    }

    async fn record_reverted_broadcast_resubmitted(
        &self,
        tx_id: TxId,
        resubmitted_at_ms: u64,
    ) -> Result<(), StorageError> {
        let resubmitted_at_ms = clamp_unsigned_to_i64(resubmitted_at_ms);
        self.with_ledger(move |conn| {
            conn.execute(
                "UPDATE ext_zally_reverted_broadcasts SET resubmitted_at_ms = ?2 \
                 WHERE tx_id_bytes = ?1",
                rusqlite::params![tx_id.as_bytes().as_slice(), resubmitted_at_ms],
            )
            .map(|_| ())
            .map_err(|err| map_sqlite_error(&err))
        })
        .await
    }

    async fn clear_reverted_broadcast(&self, tx_id: TxId) -> Result<(), StorageError> {
        self.with_ledger(move |conn| {
            conn.execute(
                "DELETE FROM ext_zally_reverted_broadcasts WHERE tx_id_bytes = ?1",
                [tx_id.as_bytes().as_slice()],
            )
            .map(|_| ())
            .map_err(|err| map_sqlite_error(&err))
        })
        .await
    }

    async fn update_chain_tip(&self, tip_height: BlockHeight) -> Result<(), StorageError> {
        self.with_db_mut(move |db| update_upstream_chain_tip(db, tip_height))
            .await
    }

    async fn fully_scanned_height(&self) -> Result<Option<BlockHeight>, StorageError> {
        self.with_db(move |db| {
            let summary = db
                .get_wallet_summary(
                    zcash_client_backend::data_api::wallet::ConfirmationsPolicy::default(),
                )
                .map_err(|e| map_sqlite_error(&e))?;
            Ok(summary.map(|s| BlockHeight::from(u32::from(s.fully_scanned_height()))))
        })
        .await
    }

    async fn commitment_tree_roots(
        &self,
    ) -> Result<crate::wallet::CommitmentTreeRoots, StorageError> {
        self.with_db_mut(move |db| {
            match db.block_max_scanned().map_err(|e| map_sqlite_error(&e))? {
                Some(block) => scanned_roots(db, RootAt::ScannedBlock(&block)),
                None => scanned_roots(db, RootAt::LatestCheckpoint),
            }
        })
        .await
    }

    async fn commitment_tree_roots_at(
        &self,
        height: BlockHeight,
    ) -> Result<crate::wallet::CommitmentTreeRoots, StorageError> {
        self.with_db_mut(move |db| {
            db.block_metadata(height.into())
                .map_err(|e| map_sqlite_error(&e))?
                .map_or_else(
                    || Ok(crate::wallet::CommitmentTreeRoots::default()),
                    |block| scanned_roots(db, RootAt::ScannedBlock(&block)),
                )
        })
        .await
    }

    async fn tree_state_roots(
        &self,
        tree_state: TreeStateArtifact,
    ) -> Result<crate::wallet::CommitmentTreeRoots, StorageError> {
        let chain_state = tree_state_to_upstream(tree_state, self.options.network)?;
        Ok(crate::wallet::CommitmentTreeRoots {
            sapling: Some(chain_state.final_sapling_tree().root().to_bytes()),
            orchard: Some(chain_state.final_orchard_tree().root().to_bytes()),
            ironwood: Some(chain_state.final_ironwood_tree().root().to_bytes()),
        })
    }

    async fn account_birthday(&self) -> Result<BlockHeight, StorageError> {
        self.with_db(move |db| {
            let height = zcash_client_backend::data_api::WalletRead::get_wallet_birthday(db)
                .map_err(|e| map_sqlite_error(&e))?;
            height
                .map(|h| BlockHeight::from(u32::from(h)))
                .ok_or(StorageError::AccountNotFound)
        })
        .await
    }

    async fn propose_payment(
        &self,
        request: crate::wallet::ProposalPaymentRequest,
    ) -> Result<crate::wallet::ProposalSummary, StorageError> {
        let network = self.options.network;
        let params = network.to_parameters();
        let amount = zally_to_upstream_zatoshis(request.amount_zat);
        let recipient = zcash_keys::address::Address::decode(&params, &request.recipient_encoded)
            .ok_or_else(|| StorageError::SqliteFailed {
            reason: format!("could not decode recipient '{}'", request.recipient_encoded),
            posture: FailurePosture::NotRetryable,
        })?;
        let memo_bytes = decode_memo_bytes(request.memo.as_deref())?;
        let account_id = request.account_id;
        let source_pool = request.source_pool;

        self.with_db_mut(move |db| {
            let account_uuid = resolve_account_uuid(db, network, account_id)?;
            let proposal = propose_payment_proposal(
                db,
                &params,
                account_uuid,
                &recipient,
                amount,
                memo_bytes,
                source_pool,
                None,
            )?;
            refuse_sapling_deposits(&params, &proposal)?;
            summarize_proposal(db, &params, &proposal)
        })
        .await
    }

    async fn prepare_payment(
        &self,
        request: crate::wallet::ProposalPaymentRequest,
        seed: &SeedMaterial,
    ) -> Result<Vec<crate::wallet::PreparedTransaction>, StorageError> {
        let params = self.options.network.to_parameters();
        let amount = zally_to_upstream_zatoshis(request.amount_zat);
        let recipient = zcash_keys::address::Address::decode(&params, &request.recipient_encoded)
            .ok_or_else(|| StorageError::SqliteFailed {
            reason: format!("could not decode recipient '{}'", request.recipient_encoded),
            posture: FailurePosture::NotRetryable,
        })?;
        let memo_bytes = decode_memo_bytes(request.memo.as_deref())?;
        let prover = self.options.resolve_sapling_prover()?;
        let seed_bytes = SecretVec::new(seed.expose_secret().to_vec());
        let network = self.options.network;
        let account_id = request.account_id;
        let source_pool = request.source_pool;

        self.with_db_mut(move |db| {
            let account_uuid = resolve_account_uuid(db, network, account_id)?;
            let usk = derive_unified_spending_key(&params, &seed_bytes)?;
            let spending_keys = SpendingKeys::from_unified_spending_key(usk);
            let lock_request = proposal_lock_request();
            let proposal = propose_payment_proposal(
                db,
                &params,
                account_uuid,
                &recipient,
                amount,
                memo_bytes,
                source_pool,
                Some(lock_request),
            )?;
            let built_transactions = refuse_sapling_deposits(&params, &proposal).and_then(|()| {
                create_payment_transactions(db, &params, &prover, &spending_keys, &proposal)
            });
            release_proposal_inputs_after_failure(
                db,
                &proposal,
                lock_request.owner(),
                built_transactions,
            )
        })
        .await
    }

    async fn propose_payments(
        &self,
        account_id: AccountId,
        request: zcash_client_backend::zip321::TransactionRequest,
    ) -> Result<crate::wallet::ProposalSummary, StorageError> {
        let network = self.options.network;
        let params = network.to_parameters();
        self.with_db_mut(move |db| {
            let account_uuid = resolve_account_uuid(db, network, account_id)?;
            let proposal =
                propose_transfer_proposal(db, &params, account_uuid, request, None, None)?;
            refuse_more_than_one_transaction(&proposal)?;
            refuse_sapling_deposits(&params, &proposal)?;
            summarize_proposal(db, &params, &proposal)
        })
        .await
    }

    async fn prepare_payments(
        &self,
        account_id: AccountId,
        request: zcash_client_backend::zip321::TransactionRequest,
        seed: &SeedMaterial,
    ) -> Result<crate::wallet::PreparedTransaction, StorageError> {
        let params = self.options.network.to_parameters();
        let prover = self.options.resolve_sapling_prover()?;
        let seed_bytes = SecretVec::new(seed.expose_secret().to_vec());
        let network = self.options.network;

        self.with_db_mut(move |db| {
            let account_uuid = resolve_account_uuid(db, network, account_id)?;
            let usk = derive_unified_spending_key(&params, &seed_bytes)?;
            let spending_keys = SpendingKeys::from_unified_spending_key(usk);
            let lock_request = proposal_lock_request();
            let proposal = propose_transfer_proposal(
                db,
                &params,
                account_uuid,
                request,
                None,
                Some(lock_request),
            )?;
            let built_transaction = (|| {
                refuse_more_than_one_transaction(&proposal)?;
                refuse_sapling_deposits(&params, &proposal)?;
                create_one_transaction(db, &params, &prover, &spending_keys, &proposal)
            })();

            release_proposal_inputs_after_failure(
                db,
                &proposal,
                lock_request.owner(),
                built_transaction,
            )
        })
        .await
    }

    async fn propose_shielded_sweep(
        &self,
        request: crate::wallet::ShieldedSweepRequest,
    ) -> Result<crate::wallet::ProposalSummary, StorageError> {
        let network = self.options.network;
        ensure_storage_network(network, request.network)?;
        let params = network.to_parameters();
        self.with_db_mut_and_ledger(move |db, ledger| {
            let account_uuid = resolve_account_uuid(db, network, request.account_id)?;
            refuse_sweep_with_active_holds(ledger, request.account_id)?;
            let proposal =
                propose_shielded_sweep_proposal(db, &params, account_uuid, request, None)?;
            summarize_sweep(db, &params, &proposal)
        })
        .await
    }

    async fn prepare_shielded_sweep(
        &self,
        request: crate::wallet::ShieldedSweepRequest,
        approved_total_zat: Zatoshis,
        approved_fee_zat: Zatoshis,
        seed: &SeedMaterial,
    ) -> Result<crate::wallet::PreparedTransaction, StorageError> {
        let network = self.options.network;
        ensure_storage_network(network, request.network)?;
        let params = network.to_parameters();
        let prover = self.options.resolve_sapling_prover()?;
        let seed_bytes = SecretVec::new(seed.expose_secret().to_vec());

        self.with_db_mut_and_ledger(move |db, ledger| {
            let account_uuid = resolve_account_uuid(db, network, request.account_id)?;
            refuse_sweep_with_active_holds(ledger, request.account_id)?;
            let usk = derive_unified_spending_key(&params, &seed_bytes)?;
            let spending_keys = SpendingKeys::from_unified_spending_key(usk);
            let lock_request = proposal_lock_request();
            let proposal = propose_shielded_sweep_proposal(
                db,
                &params,
                account_uuid,
                request,
                Some(lock_request),
            )?;
            let built_transaction = (|| {
                let summary = summarize_sweep(db, &params, &proposal)?;
                if summary.total_zat != approved_total_zat || summary.fee_zat != approved_fee_zat {
                    return Err(StorageError::ProposalRejected {
                        kind: ProposalRejectionKind::QuoteChanged {
                            total_zat: summary.total_zat,
                            fee_zat: summary.fee_zat,
                        },
                        reason: format!(
                            "the sweep now pays {} with a fee of {}, not the approved {} with a \
                             fee of {}",
                            summary.total_zat,
                            summary.fee_zat,
                            approved_total_zat,
                            approved_fee_zat
                        ),
                    });
                }
                create_one_transaction(db, &params, &prover, &spending_keys, &proposal)
            })();

            release_proposal_inputs_after_failure(
                db,
                &proposal,
                lock_request.owner(),
                built_transaction,
            )
        })
        .await
    }

    async fn shield_transparent_funds(
        &self,
        request: crate::wallet::ShieldTransparentRequest,
        seed: &SeedMaterial,
    ) -> Result<Vec<crate::wallet::PreparedTransaction>, StorageError> {
        let params = self.options.network.to_parameters();
        let shielding_threshold = zally_to_upstream_zatoshis(request.shielding_threshold_zat);
        let prover = self.options.resolve_sapling_prover()?;
        let seed_bytes = SecretVec::new(seed.expose_secret().to_vec());
        let network = self.options.network;
        let account_id = request.account_id;
        let destination_pool = request.destination_pool;
        let source_tip_height = request.source_tip_height;

        self.with_db_mut(move |db| {
            let account_uuid = resolve_account_uuid(db, network, account_id)?;
            let usk = derive_unified_spending_key(&params, &seed_bytes)?;
            let spending_keys = SpendingKeys::from_unified_spending_key(usk);
            let from_receivers: Vec<_> = db
                .get_transparent_receivers(account_uuid, true, true)
                .map_err(|e| map_sqlite_error(&e))?
                .into_keys()
                .filter(|receiver| receiver.legacy().is_some())
                .collect();
            let chain_height = db.chain_height().map_err(|e| map_sqlite_error(&e))?;
            let change_pool =
                destination_pool.unwrap_or_else(|| fallback_change_pool(&params, chain_height));
            let source_lag_blocks = compute_source_lag_blocks(chain_height, source_tip_height);
            if source_lag_blocks > 0 {
                tracing::warn!(
                    target: "zally::storage",
                    event = "shielding_maturity_judged_at_source_tip",
                    wallet_tip_height = chain_height.map(u32::from),
                    source_tip_height = source_tip_height.map(BlockHeight::as_u32),
                    source_lag_blocks,
                    "the chain source's tip is below the wallet's; transparent inputs must be \
                     mature at the source's tip"
                );
            }

            let lock_request = proposal_lock_request();
            let input_selector = GreedyInputSelector::<Db>::new();
            let change_strategy = standard::SingleOutputChangeStrategy::<Db>::new(
                StandardFeeRule::Zip317,
                None,
                change_pool,
                DustOutputPolicy::default(),
            );
            let proposal = zcash_client_backend::data_api::wallet::propose_shielding::<
                Db,
                NetworkParameters,
                _,
                _,
                std::convert::Infallible,
            >(
                db,
                &params,
                &input_selector,
                &change_strategy,
                shielding_threshold,
                &from_receivers,
                account_uuid,
                coinbase_safe_shielding_policy(source_lag_blocks),
                zcash_client_backend::data_api::CoinbaseFilter::AllTransparentOutputs,
                MaxTransactionSize::default(),
                Some(lock_request),
            )
            .map_err(|err| classify_proposal_build_error(&err))?;
            let build_result = (|| {
                refuse_sapling_deposits(&params, &proposal)?;
                ensure_proposal_anchors(db, &proposal)?;
                let clock = storage_clock();
                let mut rng = storage_os_rng();
                let txids = zcash_client_backend::data_api::wallet::create_proposed_transactions::<
                    Db,
                    NetworkParameters,
                    zcash_client_sqlite::error::SqliteClientError,
                    StandardFeeRule,
                    std::convert::Infallible,
                    std::convert::Infallible,
                >(
                    db,
                    &params,
                    &clock,
                    &mut rng,
                    &prover,
                    &prover,
                    &spending_keys,
                    zcash_client_backend::wallet::OvkPolicy::Sender,
                    &proposal,
                    None,
                )
                .map_err(|err| classify_proposal_build_error(&err))?;

                prepared_transactions_with_inputs(db, txids.iter(), &proposal, "shielding")
            })();

            release_proposal_inputs_after_failure(db, &proposal, lock_request.owner(), build_result)
        })
        .await
    }

    async fn create_pczt(
        &self,
        request: crate::wallet::ProposalPaymentRequest,
        target_expiry_height: Option<BlockHeight>,
    ) -> Result<Vec<u8>, StorageError> {
        let network = self.options.network;
        let params = network.to_parameters();
        let amount = zally_to_upstream_zatoshis(request.amount_zat);
        let recipient = zcash_keys::address::Address::decode(&params, &request.recipient_encoded)
            .ok_or_else(|| StorageError::SqliteFailed {
            reason: format!("could not decode recipient '{}'", request.recipient_encoded),
            posture: FailurePosture::NotRetryable,
        })?;
        let memo_bytes = decode_memo_bytes(request.memo.as_deref())?;
        let upstream_target_expiry_height = target_expiry_height
            .map(|height| zcash_protocol::consensus::BlockHeight::from(u32::from(height)));
        let account_id = request.account_id;
        let source_pool = request.source_pool;

        self.dispatch_pczt_creation(move |state, _options| match state {
            WalletDbState::NotOpened => Err(StorageError::NotOpened),
            WalletDbState::Opened { db, ledger, .. } => {
                let db = db.as_mut();
                let account_uuid = resolve_account_uuid(db, network, account_id)?;
                let lock_request = proposal_lock_request();
                let lock_owner = lock_request.owner();
                let proposal = propose_payment_proposal(
                    db,
                    &params,
                    account_uuid,
                    &recipient,
                    amount,
                    memo_bytes,
                    source_pool,
                    Some(lock_request),
                )?;
                let build_result = (|| {
                    refuse_sapling_deposits(&params, &proposal)?;
                    ensure_proposal_anchors(db, &proposal)?;
                    let clock = storage_clock();
                    let mut rng = storage_os_rng();
                    let pczt = zcash_client_backend::data_api::wallet::create_pczt_from_proposal::<
                        Db,
                        NetworkParameters,
                        std::convert::Infallible,
                        zcash_client_backend::fees::StandardFeeRule,
                        std::convert::Infallible,
                        zcash_client_sqlite::ReceivedNoteId,
                    >(
                        db,
                        &params,
                        &clock,
                        &mut rng,
                        account_uuid,
                        zcash_client_backend::wallet::OvkPolicy::Sender,
                        &proposal,
                        upstream_target_expiry_height,
                        zcash_primitives::transaction::builder::BundlePadding::DEFAULT,
                    )
                    .map_err(|err| classify_proposal_build_error(&err))?;
                    let inputs = proposal_input_refs(&proposal);
                    let lock_expiry_height = extend_pczt_lock(
                        db,
                        &inputs,
                        lock_owner,
                        proposal.min_target_height().into(),
                        *pczt.global().expiry_height(),
                    )?;
                    let pczt = pczt::roles::updater::Updater::new(pczt)
                        .map_err(|err| StorageError::SqliteFailed {
                            reason: format!("pczt updater initialization failed: {err:?}"),
                            posture: FailurePosture::NotRetryable,
                        })?
                        .update_global_with(|mut global| {
                            global.set_proprietary(
                                PCZT_LOCK_OWNER_PROPRIETARY_KEY.to_owned(),
                                lock_owner.as_bytes().to_vec(),
                            );
                        })
                        .finish();
                    let pczt_bytes =
                        pczt.serialize()
                            .map_err(|err| StorageError::ProposalBuildFailed {
                                reason: format!("pczt serialize failed: {err:?}"),
                                posture: FailurePosture::NotRetryable,
                            })?;
                    record_pending_pczt_inputs(
                        ledger.as_ref(),
                        PendingPcztAccount {
                            account_id,
                            account_uuid,
                        },
                        lock_owner,
                        &inputs,
                        lock_expiry_height,
                    )?;
                    Ok(pczt_bytes)
                })();

                release_proposal_inputs_after_failure(db, &proposal, lock_owner, build_result)
                    .map(|pczt_bytes| (pczt_bytes, lock_owner))
            }
        })
        .await
    }

    async fn extract_and_store_pczt(
        &self,
        pczt_bytes: Vec<u8>,
    ) -> Result<crate::wallet::PreparedTransaction, StorageError> {
        let parsed = pczt::Pczt::parse(&pczt_bytes).map_err(|err| StorageError::SqliteFailed {
            reason: format!("pczt parse failed: {err:?}"),
            posture: FailurePosture::NotRetryable,
        })?;
        let lock_owner = pending_pczt_lock_owner(&parsed)?;
        let spent_outputs = pczt_spent_outputs(&parsed);
        let sapling_verifying_keys = if parsed.has_data_in_pool(PoolType::SAPLING) {
            Some(self.options.resolve_sapling_prover()?.verifying_keys())
        } else {
            None
        };

        self.dispatch(move |state, options| match state {
            WalletDbState::NotOpened => Err(StorageError::NotOpened),
            WalletDbState::Opened { db, ledger, .. } => {
                let db = db.as_mut();
                let (parsed, account) = match lock_owner {
                    Some(lock_owner) => {
                        let account = find_account(db, options.network)?;
                        let parsed = pczt_for_extraction(ledger.as_ref(), account, lock_owner, parsed)?;
                        (parsed, account)
                    }
                    None => (parsed, None),
                };
                let clock = storage_clock();
                let mut rng = storage_os_rng();
                let tx_id =
                    zcash_client_backend::data_api::wallet::extract_and_store_transaction_from_pczt::<
                        Db,
                        zcash_client_sqlite::ReceivedNoteId,
                    >(
                        db,
                        &clock,
                        &mut rng,
                        parsed,
                        sapling_verifying_keys
                            .as_ref()
                            .map(|(spend_vk, output_vk)| (spend_vk, output_vk)),
                        None,
                    )
                    .map_err(|err| StorageError::SqliteFailed {
                        reason: format!("extract_and_store_transaction_from_pczt failed: {err}"),
                        posture: FailurePosture::NotRetryable,
                    })?;

                let stored = zcash_client_backend::data_api::WalletRead::get_transaction(db, tx_id)
                    .map_err(|e| map_sqlite_error(&e))?
                    .ok_or_else(|| StorageError::SqliteFailed {
                        reason: format!("extracted tx {tx_id} not present in wallet store"),
                        posture: FailurePosture::NotRetryable,
                    })?;
                let mut raw_bytes = Vec::new();
                stored
                    .write(&mut raw_bytes)
                    .map_err(|err| StorageError::SqliteFailed {
                        reason: format!("transaction serialize failed: {err}"),
                        posture: FailurePosture::NotRetryable,
                    })?;
                let tx_expiry_height = BlockHeight::from(u32::from(stored.expiry_height()));
                let extraction = ledger.unchecked_transaction()?;
                // PCZT extraction does not currently propagate transparent inputs through the
                // envelope, so the operator pending-broadcast read model has no inputs to
                // record. Upstream transaction storage still persists the spends and clears
                // the proposal locks.
                let mut prepared = crate::wallet::PreparedTransaction::new(
                    zally_core::TxId::from_bytes(*tx_id.as_ref()),
                    raw_bytes,
                    Vec::new(),
                    tx_expiry_height,
                );
                if let Ok(Some(fee_zat)) = stored.fee_paid(|outpoint| {
                    Ok::<_, BalanceError>(spent_outputs.get(outpoint).copied())
                }) {
                    prepared = prepared.with_fee_zat(Zatoshis::from(fee_zat));
                }
                record_finalized_pczt_bytes(ledger.as_ref(), prepared.tx_id, &pczt_bytes)?;
                if let Some(lock_owner) = lock_owner {
                    record_extracted_pczt_inputs(
                        &extraction,
                        account,
                        lock_owner,
                        prepared.tx_id,
                        tx_expiry_height.as_u32(),
                    )?;
                }
                extraction.commit()?;
                Ok(prepared)
            }
        })
        .await
    }

    async fn abandon_pczt(&self, pczt_bytes: Vec<u8>) -> Result<(), StorageError> {
        let parsed = pczt::Pczt::parse(&pczt_bytes).map_err(|err| StorageError::SqliteFailed {
            reason: format!("pczt parse failed: {err:?}"),
            posture: FailurePosture::NotRetryable,
        })?;
        let lock_owner =
            pending_pczt_lock_owner(&parsed)?.ok_or(StorageError::PcztLockOwnerMissing)?;
        self.dispatch(move |state, _options| match state {
            WalletDbState::NotOpened => Err(StorageError::NotOpened),
            WalletDbState::Opened { db, ledger, .. } => {
                release_pending_pczt_inputs(db.as_mut(), ledger.as_ref(), lock_owner)
            }
        })
        .await
    }

    async fn find_finalized_pczt_bytes(
        &self,
        tx_id: TxId,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        self.with_ledger(move |conn| {
            conn.query_row(
                "SELECT pczt_bytes FROM ext_zally_finalized_pczts WHERE tx_id_bytes = ?1",
                [tx_id.as_bytes().as_slice()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| map_sqlite_error(&err))
        })
        .await
    }

    async fn find_idempotent_submission(
        &self,
        key: &IdempotencyKey,
    ) -> Result<Option<TxId>, StorageError> {
        let key_str = key.as_str().to_owned();
        self.with_ledger(move |conn| {
            let outcome = conn
                .query_row(
                    "SELECT tx_id_bytes FROM ext_zally_idempotency \
                     WHERE idempotency_key = ?1 AND unmineable_at_height IS NULL",
                    [&key_str],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .optional()
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("ext_zally_idempotency lookup failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            outcome
                .map(|raw| -> Result<TxId, StorageError> {
                    let array: [u8; 32] =
                        raw.try_into()
                            .map_err(|raw: Vec<u8>| StorageError::SqliteFailed {
                                reason: format!(
                                    "ext_zally_idempotency tx_id_bytes had wrong length: {}",
                                    raw.len()
                                ),
                                posture: FailurePosture::NotRetryable,
                            })?;
                    Ok(TxId::from_bytes(array))
                })
                .transpose()
        })
        .await
    }

    async fn record_idempotent_submission(
        &self,
        key: IdempotencyKey,
        tx_id: TxId,
    ) -> Result<(), StorageError> {
        self.with_ledger(move |conn| {
            let transaction = conn
                .unchecked_transaction()
                .map_err(|err| ledger_transaction_failed("idempotent-submission record", &err))?;
            if bind_idempotency_key(&transaction, &key, tx_id)? {
                record_send_steps(&transaction, &key, [tx_id])?;
            }
            transaction
                .commit()
                .map_err(|err| ledger_transaction_failed("idempotent-submission record", &err))
        })
        .await
    }

    async fn record_pending_submission(
        &self,
        key: IdempotencyKey,
        tx_id: TxId,
        records: Vec<crate::wallet::PendingBroadcastRecord>,
    ) -> Result<(), StorageError> {
        self.with_ledger(move |conn| {
            let transaction = conn
                .unchecked_transaction()
                .map_err(|err| ledger_transaction_failed("pending-submission record", &err))?;
            if bind_idempotency_key(&transaction, &key, tx_id)? {
                record_send_steps(
                    &transaction,
                    &key,
                    records.iter().map(|record| record.broadcast_tx_id),
                )?;
            }
            for record in &records {
                insert_pending_broadcast_inputs(&transaction, record)?;
            }
            transaction
                .commit()
                .map_err(|err| ledger_transaction_failed("pending-submission record", &err))
        })
        .await
    }

    async fn list_send_steps(&self, tx_id: TxId) -> Result<Vec<crate::SendStepRow>, StorageError> {
        self.with_ledger(move |conn| {
            let lookup_failed = |err: rusqlite::Error| StorageError::SqliteFailed {
                reason: format!("send-step lookup failed: {err}"),
                posture: FailurePosture::NotRetryable,
            };
            let mut step_ids = {
                let mut stmt = conn
                    .prepare(
                        "SELECT s.tx_id_bytes FROM ext_zally_send_steps s \
                         JOIN ext_zally_idempotency i ON i.idempotency_key = s.idempotency_key \
                         WHERE i.tx_id_bytes = ?1 AND i.unmineable_at_height IS NULL \
                         ORDER BY s.step_index ASC",
                    )
                    .map_err(lookup_failed)?;
                let rows = stmt
                    .query_map([tx_id.as_bytes().as_slice()], |row| {
                        row.get::<_, Vec<u8>>(0)
                    })
                    .map_err(lookup_failed)?;
                let mut step_ids = Vec::new();
                for row in rows {
                    step_ids.push(decode_txid_bytes(
                        row.map_err(lookup_failed)?,
                        "ext_zally_send_steps.tx_id_bytes",
                    )?);
                }
                step_ids
            };
            if step_ids.last() != Some(&tx_id) {
                step_ids = vec![tx_id];
            }
            step_ids
                .into_iter()
                .map(|step_id| {
                    let (raw_bytes, mined_height, fee_zat) = conn
                        .query_row(
                            "SELECT IFNULL( \
                                 (SELECT raw FROM transactions WHERE txid = ?1), \
                                 (SELECT raw_tx_bytes FROM ext_zally_reverted_broadcasts \
                                  WHERE tx_id_bytes = ?1)), \
                             (SELECT mined_height FROM transactions WHERE txid = ?1), \
                             (SELECT fee FROM transactions WHERE txid = ?1 AND typeof(fee) = 'integer')",
                            [step_id.as_bytes().as_slice()],
                            |row| {
                                Ok((
                                    row.get::<_, Option<Vec<u8>>>(0)?,
                                    row.get::<_, Option<u32>>(1)?,
                                    row.get::<_, Option<i64>>(2)?,
                                ))
                            },
                        )
                        .map_err(lookup_failed)?;
                    Ok(crate::SendStepRow {
                        tx_id: step_id,
                        raw_bytes,
                        mined_height: mined_height.map(BlockHeight::from),
                        // A missing or malformed fee must leave a bound payment replayable.
                        fee_zat: fee_zat.and_then(|stored_zat| {
                            decode_row_zatoshis(stored_zat, "transactions.fee")
                                .inspect_err(|error| {
                                    tracing::warn!(
                                        target: "zally::storage",
                                        event = "send_step_fee_unreadable",
                                        tx_id = %step_id,
                                        %error,
                                        "the stored fee is out of range; reporting it as unknown"
                                    );
                                })
                                .ok()
                        }),
                    })
                })
                .collect()
        })
        .await
    }

    async fn record_confirmed_broadcast(
        &self,
        raw_tx_bytes: Vec<u8>,
        confirmed_at_height: BlockHeight,
    ) -> Result<(), StorageError> {
        let params = self.options.network.to_parameters();
        self.with_db_mut_and_ledger(move |db, ledger| {
            let transaction = read_stored_transaction(&raw_tx_bytes)?;
            let tx_id = zally_core::TxId::from_bytes(*transaction.txid().as_ref());
            zcash_client_backend::data_api::wallet::decrypt_and_store_transaction(
                &params,
                db,
                &transaction,
                Some(zcash_protocol::consensus::BlockHeight::from_u32(
                    confirmed_at_height.as_u32(),
                )),
            )
            .map_err(|err| map_sqlite_error(&err))?;
            for statement in [
                "DELETE FROM ext_zally_pending_broadcast_inputs WHERE broadcast_tx_id = ?1",
                "DELETE FROM ext_zally_reverted_broadcasts WHERE tx_id_bytes = ?1",
            ] {
                ledger
                    .execute(statement, [tx_id.as_bytes().as_slice()])
                    .map_err(|err| StorageError::SqliteFailed {
                        reason: format!("confirmed-broadcast ledger delete failed: {err}"),
                        posture: FailurePosture::NotRetryable,
                    })?;
            }
            Ok(())
        })
        .await
    }

    async fn store_carried_send_steps(&self) -> Result<Vec<TxId>, StorageError> {
        let params = self.options.network.to_parameters();
        self.with_db_mut_and_ledger(move |db, ledger| {
            let carried = list_carried_send_steps(ledger)?;
            settle_scan_blind_sends(ledger, &carried, |send| {
                store_send_steps(db, &params, send)?;
                are_funding_outputs_recorded(ledger, send)
            })
        })
        .await
    }

    async fn release_pending_submission(&self, tx_ids: Vec<TxId>) -> Result<(), StorageError> {
        self.with_ledger(move |conn| {
            let transaction = conn
                .unchecked_transaction()
                .map_err(|err| ledger_transaction_failed("pending-submission release", &err))?;
            for tx_id in &tx_ids {
                for statement in [
                    "DELETE FROM ext_zally_send_steps WHERE idempotency_key IN \
                     (SELECT idempotency_key FROM ext_zally_idempotency \
                      WHERE tx_id_bytes = ?1 AND unmineable_at_height IS NULL)",
                    "DELETE FROM ext_zally_idempotency \
                     WHERE tx_id_bytes = ?1 AND unmineable_at_height IS NULL",
                    "DELETE FROM ext_zally_pending_broadcast_inputs WHERE broadcast_tx_id = ?1",
                    "DELETE FROM ext_zally_reverted_broadcasts WHERE tx_id_bytes = ?1",
                    "DELETE FROM ext_zally_scan_blind_sends WHERE tx_id_bytes = ?1",
                ] {
                    transaction
                        .execute(statement, [tx_id.as_bytes().as_slice()])
                        .map_err(|err| StorageError::SqliteFailed {
                            reason: format!("pending-submission release failed: {err}"),
                            posture: FailurePosture::NotRetryable,
                        })?;
                }
            }
            transaction
                .commit()
                .map_err(|err| ledger_transaction_failed("pending-submission release", &err))
        })
        .await
    }

    async fn wallet_tx_ids_mined_in_range(
        &self,
        start: BlockHeight,
        end: BlockHeight,
    ) -> Result<Vec<(TxId, BlockHeight)>, StorageError> {
        self.with_ledger(move |conn| query_wallet_tx_ids_mined_in_range(conn, start, end))
            .await
    }

    async fn find_visible_tip(&self) -> Result<Option<BlockHeight>, StorageError> {
        self.with_ledger(move |conn| {
            let outcome = conn
                .query_row(
                    "SELECT visible_tip_height FROM ext_zally_chain_tips WHERE id = 0",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("ext_zally_chain_tips visible-tip lookup failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            outcome
                .map(|raw| {
                    u32::try_from(raw).map(BlockHeight::from).map_err(|_| {
                        StorageError::SqliteFailed {
                            reason: format!(
                                "ext_zally_chain_tips.visible_tip_height out of u32: {raw}"
                            ),
                            posture: FailurePosture::NotRetryable,
                        }
                    })
                })
                .transpose()
        })
        .await
    }

    async fn find_chain_tips(&self) -> Result<Option<ChainTips>, StorageError> {
        self.with_ledger(find_chain_tips_on).await
    }

    async fn find_settled_tip(&self) -> Result<Option<BlockHeight>, StorageError> {
        self.with_ledger(move |conn| {
            let outcome = conn
                .query_row(
                    "SELECT settled_tip_height FROM ext_zally_chain_tips WHERE id = 0",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("ext_zally_chain_tips settled-tip lookup failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            outcome
                .map(|raw| {
                    u32::try_from(raw).map(BlockHeight::from).map_err(|_| {
                        StorageError::SqliteFailed {
                            reason: format!(
                                "ext_zally_chain_tips.settled_tip_height out of u32: {raw}"
                            ),
                            posture: FailurePosture::NotRetryable,
                        }
                    })
                })
                .transpose()
        })
        .await
    }

    async fn record_chain_tips(
        &self,
        visible_tip: BlockHeight,
        settled_tip: BlockHeight,
    ) -> Result<(), StorageError> {
        let chain_tips = ChainTips {
            visible: visible_tip,
            settled: settled_tip,
        };
        validate_chain_tips(chain_tips)?;
        self.with_ledger(move |conn| upsert_chain_tips(conn, chain_tips))
            .await
    }

    async fn record_pending_broadcast_inputs(
        &self,
        record: crate::wallet::PendingBroadcastRecord,
    ) -> Result<(), StorageError> {
        self.with_ledger(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!(
                        "ext_zally_pending_broadcast_inputs transaction start failed: {err}"
                    ),
                    posture: FailurePosture::Retryable,
                })?;
            insert_pending_broadcast_inputs(&tx, &record)?;
            tx.commit().map_err(|err| StorageError::SqliteFailed {
                reason: format!("ext_zally_pending_broadcast_inputs commit failed: {err}"),
                posture: FailurePosture::Retryable,
            })
        })
        .await
    }

    async fn list_pending_broadcast_inputs(
        &self,
        account_id: AccountId,
        after_at_ms: u64,
    ) -> Result<Vec<crate::PendingBroadcastInputRow>, StorageError> {
        let account_uuid_bytes = account_id.as_uuid().as_bytes().to_vec();
        let after_at_ms_i64 = clamp_unsigned_to_i64(after_at_ms);

        self.with_ledger(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT broadcast_tx_id, outpoint_tx_id, outpoint_index, value_zat, \
                            broadcast_at_ms, broadcast_at_height \
                     FROM ext_zally_pending_broadcast_inputs \
                     WHERE account_id = ?1 AND broadcast_at_ms >= ?2 \
                     ORDER BY broadcast_at_ms ASC, broadcast_tx_id ASC, outpoint_index ASC",
                )
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("pending-broadcast-inputs prepare failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            let mapped = stmt
                .query_map(
                    rusqlite::params![&account_uuid_bytes, after_at_ms_i64],
                    |row| {
                        let broadcast_tx_bytes: Vec<u8> = row.get(0)?;
                        let outpoint_tx_bytes: Vec<u8> = row.get(1)?;
                        let outpoint_index: i64 = row.get(2)?;
                        let value_zat: i64 = row.get(3)?;
                        let broadcast_at_ms: i64 = row.get(4)?;
                        let broadcast_at_height: Option<i64> = row.get(5)?;
                        Ok((
                            broadcast_tx_bytes,
                            outpoint_tx_bytes,
                            outpoint_index,
                            value_zat,
                            broadcast_at_ms,
                            broadcast_at_height,
                        ))
                    },
                )
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("pending-broadcast-inputs query failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            let mut rows = Vec::new();
            for raw in mapped {
                let (
                    broadcast_tx_bytes,
                    outpoint_tx_bytes,
                    outpoint_index_raw,
                    value_zat_raw,
                    broadcast_at_ms_raw,
                    broadcast_at_height_raw,
                ) = raw.map_err(|err| StorageError::SqliteFailed {
                    reason: format!("pending-broadcast-inputs row decode failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
                let broadcast_tx_id = decode_txid_bytes(broadcast_tx_bytes, "broadcast_tx_id")?;
                let outpoint_tx_id = decode_txid_bytes(outpoint_tx_bytes, "outpoint_tx_id")?;
                let outpoint_index =
                    u32::try_from(outpoint_index_raw).map_err(|_| StorageError::SqliteFailed {
                        reason: format!(
                            "ext_zally_pending_broadcast_inputs.outpoint_index out of u32: \
                             {outpoint_index_raw}"
                        ),
                        posture: FailurePosture::NotRetryable,
                    })?;
                let value_zat_u64 =
                    u64::try_from(value_zat_raw).map_err(|_| StorageError::SqliteFailed {
                        reason: format!(
                            "ext_zally_pending_broadcast_inputs.value_zat out of u64: \
                             {value_zat_raw}"
                        ),
                        posture: FailurePosture::NotRetryable,
                    })?;
                let value_zat = Zatoshis::try_from(value_zat_u64).map_err(|_| {
                    StorageError::RowValueOutOfRange {
                        column: "ext_zally_pending_broadcast_inputs.value_zat",
                        raw: value_zat_u64.to_string(),
                    }
                })?;
                let broadcast_at_ms =
                    u64::try_from(broadcast_at_ms_raw).map_err(|_| StorageError::SqliteFailed {
                        reason: format!(
                            "ext_zally_pending_broadcast_inputs.broadcast_at_ms out of u64: \
                             {broadcast_at_ms_raw}"
                        ),
                        posture: FailurePosture::NotRetryable,
                    })?;
                let broadcast_at_height = broadcast_at_height_raw
                    .map(|raw_height| {
                        u32::try_from(raw_height)
                            .map(BlockHeight::from)
                            .map_err(|_| StorageError::SqliteFailed {
                                reason: format!(
                                    "ext_zally_pending_broadcast_inputs.broadcast_at_height \
                                     out of u32: {raw_height}"
                                ),
                                posture: FailurePosture::NotRetryable,
                            })
                    })
                    .transpose()?;
                rows.push(crate::PendingBroadcastInputRow {
                    broadcast_tx_id,
                    outpoint: zally_core::OutPoint::new(outpoint_tx_id, outpoint_index),
                    value_zat,
                    broadcast_at_ms,
                    broadcast_at_height,
                });
            }
            Ok(rows)
        })
        .await
    }

    async fn list_pending_broadcast_transactions(
        &self,
    ) -> Result<Vec<crate::PendingBroadcastTransaction>, StorageError> {
        self.with_ledger(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT txid, MIN(raw), MIN(mined_height) FROM ( \
                         SELECT t.txid AS txid, t.raw AS raw, t.mined_height AS mined_height \
                         FROM transactions t \
                         WHERE t.raw IS NOT NULL \
                           AND (t.txid IN (SELECT broadcast_tx_id \
                                           FROM ext_zally_pending_broadcast_inputs) \
                                OR (t.mined_height IS NULL \
                                    AND t.txid IN (SELECT tx_id_bytes \
                                                   FROM ext_zally_idempotency \
                                                   WHERE unmineable_at_height IS NULL))) \
                         UNION ALL \
                         SELECT r.tx_id_bytes, r.raw_tx_bytes, t.mined_height \
                         FROM ext_zally_reverted_broadcasts r \
                         LEFT JOIN transactions t ON t.txid = r.tx_id_bytes \
                     ) GROUP BY txid ORDER BY txid ASC",
                )
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("pending-broadcast-transactions prepare failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            let rows = stmt
                .query_map([], |row| {
                    let txid_bytes: Vec<u8> = row.get(0)?;
                    let raw_bytes: Vec<u8> = row.get(1)?;
                    let mined_height: Option<i64> = row.get(2)?;
                    Ok((txid_bytes, raw_bytes, mined_height))
                })
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("pending-broadcast-transactions query failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            let mut transactions = Vec::new();
            for row in rows {
                let (txid_bytes, raw_bytes, mined_height) =
                    row.map_err(|err| StorageError::SqliteFailed {
                        reason: format!("pending-broadcast-transactions row decode failed: {err}"),
                        posture: FailurePosture::NotRetryable,
                    })?;
                let mined_height = mined_height
                    .map(|height| {
                        u32::try_from(height).map(BlockHeight::from).map_err(|_| {
                            StorageError::SqliteFailed {
                                reason: format!(
                                    "transactions.mined_height out of u32 range: {height}"
                                ),
                                posture: FailurePosture::NotRetryable,
                            }
                        })
                    })
                    .transpose()?;
                transactions.push(crate::PendingBroadcastTransaction {
                    broadcast_tx_id: decode_txid_bytes(txid_bytes, "transactions.txid")?,
                    raw_bytes,
                    mined_height,
                });
            }
            Ok(transactions)
        })
        .await
    }

    async fn clear_pending_broadcast_inputs_for_mined(
        &self,
        tx_ids: &[TxId],
    ) -> Result<u64, StorageError> {
        if tx_ids.is_empty() {
            return Ok(0);
        }
        let tx_id_blobs: Vec<Vec<u8>> = tx_ids.iter().map(|t| t.as_bytes().to_vec()).collect();
        self.with_ledger(move |conn| {
            // sqlite caps positional parameters at 999; the wallet rarely confirms more
            // than a handful of broadcasts per scan but the chunking guards against future
            // workloads (mining pools, batched dispense) without imposing a smaller cap.
            let mut removed = 0_u64;
            for chunk in tx_id_blobs.chunks(900) {
                let placeholders = (1..=chunk.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!(
                    "DELETE FROM ext_zally_pending_broadcast_inputs \
                     WHERE broadcast_tx_id IN ({placeholders})"
                );
                let params = rusqlite::params_from_iter(
                    chunk.iter().map(std::convert::AsRef::<[u8]>::as_ref),
                );
                let count =
                    conn.execute(&sql, params)
                        .map_err(|err| StorageError::SqliteFailed {
                            reason: format!(
                                "ext_zally_pending_broadcast_inputs cleanup-for-mined failed: {err}"
                            ),
                            posture: FailurePosture::NotRetryable,
                        })?;
                removed = removed.saturating_add(u64::try_from(count).unwrap_or(0));
            }
            Ok(removed)
        })
        .await
    }

    async fn record_unmineable_transaction(
        &self,
        tx_id: TxId,
        judged_height: BlockHeight,
    ) -> Result<Option<Vec<crate::UnmineableHold>>, StorageError> {
        let tx_bytes = tx_id.as_bytes().to_vec();
        let judged_height_i64 = i64::from(judged_height.as_u32());
        let settled_at_ms = current_unix_ms_for_ledger();
        self.with_ledger(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("unmineable-transaction record start failed: {err}"),
                    posture: FailurePosture::Retryable,
                })?;
            let mut changed_rows = tx
                .execute(
                    "UPDATE ext_zally_idempotency SET unmineable_at_height = ?2 \
                     WHERE tx_id_bytes = ?1 AND unmineable_at_height IS NULL",
                    rusqlite::params![&tx_bytes, judged_height_i64],
                )
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("ext_zally_idempotency unmineable update failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            for statement in [
                "DELETE FROM ext_zally_pending_broadcast_inputs WHERE broadcast_tx_id = ?1",
                "DELETE FROM ext_zally_reverted_broadcasts WHERE tx_id_bytes = ?1",
            ] {
                changed_rows += tx.execute(statement, [&tx_bytes]).map_err(|err| {
                    StorageError::SqliteFailed {
                        reason: format!("unmineable-transaction ledger delete failed: {err}"),
                        posture: FailurePosture::NotRetryable,
                    }
                })?;
            }
            let holds = settle_holds_of_unmineable_transaction(&tx, &tx_bytes, settled_at_ms)?;
            if changed_rows == 0 && holds.is_empty() {
                return Ok(None);
            }
            tx.commit().map_err(|err| StorageError::SqliteFailed {
                reason: format!("unmineable-transaction record commit failed: {err}"),
                posture: FailurePosture::Retryable,
            })?;
            Ok(Some(holds))
        })
        .await
    }

    async fn list_exposed_addresses(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<crate::ExposedAddressRow>, StorageError> {
        let network = self.options.network;
        let params = network.to_parameters();

        self.with_db_and_ledger(move |db, ledger| {
            let account_uuid = resolve_account_uuid(db, network, account_id)?;
            let account_uuid_bytes = account_uuid.expose_uuid().as_bytes().to_vec();

            let mut stmt = ledger.prepare(EXPOSED_ADDRESSES_SQL).map_err(|err| {
                StorageError::SqliteFailed {
                    reason: format!("list_exposed_addresses prepare failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                }
            })?;
            let mapped = stmt
                .query_map([&account_uuid_bytes], |row| {
                    let address: String = row.get(0)?;
                    let diversifier_index_be: Vec<u8> = row.get(1)?;
                    let exposed_at_height: Option<i64> = row.get(2)?;
                    Ok((address, diversifier_index_be, exposed_at_height))
                })
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("list_exposed_addresses query failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;

            let mut rows = Vec::new();
            for raw in mapped {
                let (address_str, di_be_bytes, exposed_at_height_raw) =
                    raw.map_err(|err| StorageError::SqliteFailed {
                        reason: format!("list_exposed_addresses row decode failed: {err}"),
                        posture: FailurePosture::NotRetryable,
                    })?;
                let address = zcash_keys::address::Address::decode(&params, &address_str)
                    .ok_or_else(|| StorageError::SqliteFailed {
                        reason: format!("undecodable address in store: {address_str}"),
                        posture: FailurePosture::NotRetryable,
                    })?;
                let zcash_keys::address::Address::Unified(unified_address) = address else {
                    continue;
                };
                let diversifier_index = decode_diversifier_index_be(di_be_bytes)?;
                let exposed_at_height = exposed_at_height_raw
                    .map(|raw_height| {
                        u32::try_from(raw_height)
                            .map(BlockHeight::from)
                            .map_err(|_| StorageError::SqliteFailed {
                                reason: format!(
                                    "addresses.exposed_at_height out of u32: {raw_height}"
                                ),
                                posture: FailurePosture::NotRetryable,
                            })
                    })
                    .transpose()?;
                let has_transparent_receiver = unified_address.transparent().is_some();
                rows.push(crate::ExposedAddressRow {
                    unified_address: *unified_address,
                    diversifier_index,
                    has_transparent_receiver,
                    exposed_at_height,
                });
            }
            Ok(rows)
        })
        .await
    }

    async fn get_account_balance(
        &self,
        account_id: AccountId,
    ) -> Result<crate::AccountBalanceRow, StorageError> {
        let network = self.options.network;

        self.with_db_and_ledger(move |db, ledger| {
            let account_uuid = resolve_account_uuid(db, network, account_id)?;
            let account_uuid_bytes = account_uuid.expose_uuid().as_bytes().to_vec();
            let visible_tip = find_visible_tip_on(ledger)?;
            let proposal_target_height =
                visible_tip.map_or(0_u32, |height| height.as_u32().saturating_add(1));
            let proposal_target = zcash_client_backend::data_api::wallet::TargetHeight::from(
                zcash_protocol::consensus::BlockHeight::from(proposal_target_height),
            );
            let spendable_notes =
                zcash_client_backend::data_api::InputSource::select_spendable_notes(
                    db,
                    account_uuid,
                    TargetValue::AllFunds(MaxSpendMode::MaxSpendable),
                    &[
                        zcash_protocol::ShieldedPool::Sapling,
                        zcash_protocol::ShieldedPool::Orchard,
                        zcash_protocol::ShieldedPool::Ironwood,
                    ],
                    proposal_target,
                    ConfirmationsPolicy::default(),
                    &[],
                    LockFilter::Policy(&LockedInputPolicy::Exclude),
                )
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("account balance spendable-note selection failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            let spendable_rows = shielded_note_rows(&spendable_notes)?;
            let spendable_by_pool = spendable_shielded_value_by_pool(&spendable_rows);

            let summary = db
                .get_wallet_summary(ConfirmationsPolicy::default())
                .map_err(|e| map_sqlite_error(&e))?;
            let transparent_mature_zat = summary
                .as_ref()
                .and_then(|s| s.account_balances().get(&account_uuid))
                .map_or_else(Zatoshis::zero, |balance| {
                    upstream_to_zally_zatoshis(balance.unshielded_balance().spendable_value())
                });

            // ZIP-213 maturity uses `chain_tip + 1` per `zcash_client_backend`'s convention so
            // an output mined at H is considered mature once the chain tip reaches H+99
            // (confirmations = 100). On a fresh wallet with no observed tip the maturity
            // check is moot because no coinbase has been recorded yet.
            let target_height_i64 =
                i64::from(visible_tip.map_or(0_u32, |h| h.as_u32().saturating_add(1)));

            let immature_raw = ledger
                .query_row(
                    IMMATURE_COINBASE_AGGREGATE_SQL,
                    rusqlite::params![&account_uuid_bytes, target_height_i64],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("immature coinbase aggregate failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            let transparent_immature_zat = decode_row_zatoshis(
                immature_raw,
                "transparent_received_outputs.value_zat (immature coinbase)",
            )?;

            Ok(crate::AccountBalanceRow {
                sapling_zat: spendable_by_pool.sapling,
                orchard_zat: spendable_by_pool.orchard,
                ironwood_zat: spendable_by_pool.ironwood,
                transparent_mature_zat,
                transparent_immature_zat,
                as_of_height: visible_tip,
            })
        })
        .await
    }

    async fn list_unspent_shielded_notes(
        &self,
        account_id: AccountId,
        target_height: BlockHeight,
    ) -> Result<Vec<crate::wallet::UnspentShieldedNoteRow>, StorageError> {
        let network = self.options.network;
        let target = zcash_client_backend::data_api::wallet::TargetHeight::from(
            zcash_protocol::consensus::BlockHeight::from(target_height.as_u32()),
        );
        self.with_db(move |db| {
            let account_uuid = resolve_account_uuid(db, network, account_id)?;
            let received = zcash_client_backend::data_api::InputSource::select_unspent_notes(
                db,
                account_uuid,
                &[
                    zcash_protocol::ShieldedPool::Sapling,
                    zcash_protocol::ShieldedPool::Orchard,
                    zcash_protocol::ShieldedPool::Ironwood,
                ],
                target,
                &[],
                LockFilter::Policy(&LockedInputPolicy::Exclude),
            )
            .map_err(|err| StorageError::SqliteFailed {
                reason: format!("select_unspent_notes failed: {err}"),
                posture: FailurePosture::NotRetryable,
            })?;

            shielded_note_rows(&received)
        })
        .await
    }

    async fn list_spendable_shielded_notes(
        &self,
        account_id: AccountId,
        target_height: BlockHeight,
    ) -> Result<Vec<crate::wallet::UnspentShieldedNoteRow>, StorageError> {
        let network = self.options.network;
        self.with_db(move |db| {
            select_spendable_shielded_notes(db, network, account_id, target_height)
        })
        .await
    }

    async fn received_shielded_notes_mined_in_range(
        &self,
        from_height: BlockHeight,
        to_height: BlockHeight,
    ) -> Result<Vec<crate::wallet::ReceivedShieldedNoteRow>, StorageError> {
        let network = self.options.network;
        self.with_db_and_ledger(move |db, conn| {
            let (account_id, account_uuid) = resolve_account(db, network)?;
            query_received_shielded_notes_in_range(
                conn,
                from_height,
                to_height,
                account_uuid,
                account_id,
            )
        })
        .await
    }

    async fn list_shielded_receives_for_account(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<crate::wallet::ReceivedShieldedNoteRow>, StorageError> {
        let network = self.options.network;
        self.with_db_and_ledger(move |db, conn| {
            let account_uuid = resolve_account_uuid(db, network, account_id)?;
            let account_uuid_bytes = account_uuid.expose_uuid().as_bytes().to_vec();
            let mut stmt = conn
                .prepare(RECEIVED_SHIELDED_NOTES_FOR_ACCOUNT_SQL)
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("list_shielded_receives prepare failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            let mapped = stmt
                .query_map([&account_uuid_bytes], decode_received_shielded_note_row)
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("list_shielded_receives query failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            collect_received_shielded_note_rows(mapped, account_uuid, account_id)
        })
        .await
    }

    async fn list_transaction_history(
        &self,
        account_id: AccountId,
        continuation: Option<TransactionHistoryContinuation>,
        max_row_count: u32,
    ) -> Result<TransactionHistoryListing, StorageError> {
        let network = self.options.network;
        self.with_db_and_ledger(move |db, ledger| {
            let account_uuid = resolve_account_uuid(db, network, account_id)?;
            let fully_scanned =
                WalletRead::block_fully_scanned(db).map_err(|e| map_sqlite_error(&e))?;
            let fully_scanned_height = fully_scanned
                .as_ref()
                .map(|block| BlockHeight::from(u32::from(block.block_height())));
            let chain_tips = find_chain_tips_on(ledger)?;
            let anchor = match continuation {
                Some(continuation) => {
                    if continuation.after.network != network {
                        return Err(StorageError::TransactionHistoryNetworkMismatch);
                    }
                    let anchor = continuation.anchor;
                    let held_hash = WalletRead::get_block_hash(
                        db,
                        zcash_protocol::consensus::BlockHeight::from(anchor.height.as_u32()),
                    )
                    .map_err(|e| map_sqlite_error(&e))?
                    .map(|hash| BlockHash::from_bytes(hash.0));
                    let is_scanned_through = fully_scanned_height >= Some(anchor.height);
                    if !is_scanned_through || held_hash != Some(anchor.block_hash) {
                        return Err(StorageError::TransactionHistoryAnchorReorganized {
                            anchor_height: anchor.height,
                        });
                    }
                    Some(anchor)
                }
                None => fully_scanned.map(|block| TransactionHistoryAnchor {
                    height: BlockHeight::from(u32::from(block.block_height())),
                    block_hash: BlockHash::from_bytes(block.block_hash().0),
                }),
            };
            let Some(anchor) = anchor else {
                return Ok(TransactionHistoryListing::new(
                    Vec::new(),
                    None,
                    false,
                    fully_scanned_height,
                    chain_tips,
                ));
            };
            let mut rows = query_transaction_history_rows(
                ledger,
                (network, account_uuid),
                anchor.height,
                continuation.map(|continuation| continuation.after),
                max_row_count.saturating_add(1),
            )?;
            let max_row_len = usize::try_from(max_row_count).unwrap_or(usize::MAX);
            let has_more_rows = rows.len() > max_row_len;
            rows.truncate(max_row_len);
            Ok(TransactionHistoryListing::new(
                rows,
                Some(anchor),
                has_more_rows,
                fully_scanned_height,
                chain_tips,
            ))
        })
        .await
    }

    async fn read_text_memo(
        &self,
        tx_id: TxId,
        output_index: u16,
    ) -> Result<Option<String>, StorageError> {
        self.with_ledger(move |conn| text_memo_at_index(conn, tx_id, output_index))
            .await
    }

    async fn find_shielded_receive_memo(
        &self,
        note: crate::ReceivedShieldedNoteId,
    ) -> Result<Option<zally_core::MemoBytes>, StorageError> {
        let network = self.options.network;
        if note.network != network {
            return Err(StorageError::ShieldedReceiveNetworkMismatch);
        }
        self.with_db_and_ledger(move |db, conn| {
            let account_uuid = resolve_account_uuid(db, network, note.account_id)?;
            match find_received_note_memo(conn, account_uuid, &note)? {
                ReceivedNoteMemo::NoteNotFound => {
                    Err(StorageError::ShieldedReceiveNotFound { tx_id: note.tx_id })
                }
                ReceivedNoteMemo::NotRetrieved => Ok(None),
                ReceivedNoteMemo::Retrieved(memo_bytes) => {
                    decode_stored_memo(&memo_bytes).map(Some)
                }
            }
        })
        .await
    }

    async fn record_shielded_receive_transaction(
        &self,
        note: crate::ReceivedShieldedNoteId,
        block_hash: BlockHash,
        raw_tx_bytes: Vec<u8>,
    ) -> Result<zally_core::MemoBytes, StorageError> {
        let network = self.options.network;
        if note.network != network {
            return Err(StorageError::ShieldedReceiveNetworkMismatch);
        }
        let params = network.to_parameters();
        self.with_db_mut_and_ledger(move |db, ledger| {
            let account_uuid = resolve_account_uuid(db, network, note.account_id)?;
            let mined_height =
                zcash_protocol::consensus::BlockHeight::from_u32(note.mined_height.as_u32());
            let held_block_hash = WalletRead::get_block_hash(db, mined_height)
                .map_err(|err| map_sqlite_error(&err))?
                .map(|hash| BlockHash::from_bytes(hash.0));
            if held_block_hash != Some(block_hash) {
                return Err(StorageError::ShieldedReceiveBlockDiverged {
                    tx_id: note.tx_id,
                    mined_height: note.mined_height,
                });
            }
            if find_received_note_memo(ledger, account_uuid, &note)?
                == ReceivedNoteMemo::NoteNotFound
            {
                return Err(StorageError::ShieldedReceiveNotFound { tx_id: note.tx_id });
            }
            let transaction = read_received_transaction(&raw_tx_bytes, note.tx_id)?;
            let ufvks = db
                .get_unified_full_viewing_keys()
                .map_err(|err| map_sqlite_error(&err))?;
            let chain_height = db.chain_height().map_err(|err| map_sqlite_error(&err))?;
            let decrypted = zcash_client_backend::decrypt_transaction(
                &params,
                Some(mined_height),
                chain_height,
                &transaction,
                &ufvks,
            );
            let memo_bytes = scanned_receive_memo(ledger, account_uuid, &note, &decrypted)?;
            db.store_decrypted_tx(decrypted)
                .map_err(|err| map_sqlite_error(&err))?;
            Ok(memo_bytes)
        })
        .await
    }

    async fn create_hold(&self, record: crate::wallet::HoldRecord) -> Result<(), StorageError> {
        let spendable_zat = record.spendable_for_check_zat.as_u64();
        self.with_ledger(move |ledger| insert_hold(ledger, record, spendable_zat))
            .await
    }

    async fn create_hold_within_spendable_notes(
        &self,
        record: crate::wallet::HoldRecord,
    ) -> Result<(), StorageError> {
        let network = self.options.network;
        self.with_db_and_ledger(move |db, ledger| {
            let target_height = find_visible_tip_on(ledger)?.map_or_else(
                || BlockHeight::from(0),
                |tip| BlockHeight::from(tip.as_u32().saturating_add(1)),
            );
            let spendable_notes =
                select_spendable_shielded_notes(db, network, record.account_id, target_height)?;
            let notes_zat = spendable_notes.iter().fold(0_u64, |total_zat, note| {
                total_zat.saturating_add(note.value_zat.as_u64())
            });
            let spendable_zat = notes_zat.min(record.spendable_for_check_zat.as_u64());
            insert_hold(ledger, record, spendable_zat)
        })
        .await
    }

    async fn release_hold(&self, hold_id: HoldId, released_at_ms: u64) -> Result<(), StorageError> {
        let reservation_uuid_bytes = hold_id.as_uuid().as_bytes().to_vec();
        let released_at_ms_i64 = clamp_unsigned_to_i64(released_at_ms);
        self.with_ledger(move |conn| {
            let exists = conn
                .query_row(
                    "SELECT released_at_ms, finalized_tx_id \
                     FROM ext_zally_holds \
                     WHERE hold_id = ?1",
                    [&reservation_uuid_bytes],
                    |row| {
                        let released: Option<i64> = row.get(0)?;
                        let finalized: Option<Vec<u8>> = row.get(1)?;
                        Ok((released, finalized))
                    },
                )
                .optional()
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("dispense reservation release lookup failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            let Some((released, _finalized)) = exists else {
                return Err(StorageError::HoldNotFound);
            };
            if released.is_some() {
                return Ok(());
            }
            conn.execute(
                "UPDATE ext_zally_holds \
                 SET released_at_ms = ?2 \
                 WHERE hold_id = ?1 AND released_at_ms IS NULL",
                rusqlite::params![&reservation_uuid_bytes, released_at_ms_i64],
            )
            .map_err(|err| StorageError::SqliteFailed {
                reason: format!("dispense reservation release update failed: {err}"),
                posture: FailurePosture::NotRetryable,
            })?;
            Ok(())
        })
        .await
    }

    async fn finalize_hold(&self, hold_id: HoldId, tx_id: TxId) -> Result<(), StorageError> {
        let reservation_uuid_bytes = hold_id.as_uuid().as_bytes().to_vec();
        let tx_bytes = tx_id.as_bytes().to_vec();
        self.with_ledger(move |conn| {
            let exists = conn
                .query_row(
                    "SELECT finalized_tx_id FROM ext_zally_holds \
                     WHERE hold_id = ?1",
                    [&reservation_uuid_bytes],
                    |row| row.get::<_, Option<Vec<u8>>>(0),
                )
                .optional()
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("dispense reservation finalize lookup failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            let Some(prior_finalized) = exists else {
                return Err(StorageError::HoldNotFound);
            };
            if prior_finalized.is_some() {
                return Ok(());
            }
            conn.execute(
                "UPDATE ext_zally_holds \
                 SET finalized_tx_id = ?2 \
                 WHERE hold_id = ?1 AND finalized_tx_id IS NULL",
                rusqlite::params![&reservation_uuid_bytes, &tx_bytes],
            )
            .map_err(|err| StorageError::SqliteFailed {
                reason: format!("dispense reservation finalize update failed: {err}"),
                posture: FailurePosture::NotRetryable,
            })?;
            Ok(())
        })
        .await
    }

    async fn find_hold_by_request_id(
        &self,
        request_id: &IdempotencyKey,
    ) -> Result<Option<crate::HoldRow>, StorageError> {
        let request_id_str = request_id.as_str().to_owned();
        self.with_ledger(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT hold_id, request_id, idempotency_key, account_id, amount_zat, \
                            locked_notes, reserved_at_ms, finalized_tx_id, released_at_ms \
                     FROM ext_zally_holds \
                     WHERE request_id = ?1 \
                     ORDER BY reserved_at_ms DESC LIMIT 1",
                )
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("dispense reservation lookup-by-request prepare failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            let mut rows =
                stmt.query([&request_id_str])
                    .map_err(|err| StorageError::SqliteFailed {
                        reason: format!(
                            "dispense reservation lookup-by-request query failed: {err}"
                        ),
                        posture: FailurePosture::NotRetryable,
                    })?;
            let next = rows.next().map_err(|err| StorageError::SqliteFailed {
                reason: format!("dispense reservation lookup-by-request row failed: {err}"),
                posture: FailurePosture::NotRetryable,
            })?;
            next.map_or(Ok(None), |row| decode_hold_row(row).map(Some))
        })
        .await
    }

    async fn list_active_holds(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<crate::HoldRow>, StorageError> {
        let account_uuid_bytes = account_id.as_uuid().as_bytes().to_vec();
        self.with_ledger(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT hold_id, request_id, idempotency_key, account_id, amount_zat, \
                            locked_notes, reserved_at_ms, finalized_tx_id, released_at_ms \
                     FROM ext_zally_holds \
                     WHERE account_id = ?1 \
                       AND finalized_tx_id IS NULL \
                       AND released_at_ms IS NULL \
                     ORDER BY reserved_at_ms ASC, hold_id ASC",
                )
                .map_err(|err| StorageError::SqliteFailed {
                    reason: format!("list active dispense reservations prepare failed: {err}"),
                    posture: FailurePosture::NotRetryable,
                })?;
            let mut rows =
                stmt.query([&account_uuid_bytes])
                    .map_err(|err| StorageError::SqliteFailed {
                        reason: format!("list active dispense reservations query failed: {err}"),
                        posture: FailurePosture::NotRetryable,
                    })?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(|err| StorageError::SqliteFailed {
                reason: format!("list active dispense reservations row failed: {err}"),
                posture: FailurePosture::NotRetryable,
            })? {
                out.push(decode_hold_row(row)?);
            }
            Ok(out)
        })
        .await
    }

    async fn sum_active_dispense_reserved_zat(
        &self,
        account_id: AccountId,
    ) -> Result<Zatoshis, StorageError> {
        let account_uuid_bytes = account_id.as_uuid().as_bytes().to_vec();
        self.with_ledger(move |conn| {
            let total_u64 = sum_active_reservations(conn, &account_uuid_bytes)?;
            Zatoshis::try_from(total_u64).map_err(|_| StorageError::RowValueOutOfRange {
                column: "ext_zally_holds.amount_zat (sum)",
                raw: total_u64.to_string(),
            })
        })
        .await
    }
}

/// Records disclosure-source PCZT bytes idempotently for one transaction identifier.
fn record_finalized_pczt_bytes(
    conn: &rusqlite::Connection,
    tx_id: TxId,
    pczt_bytes: &[u8],
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO ext_zally_finalized_pczts (tx_id_bytes, pczt_bytes) \
         VALUES (?1, ?2) \
         ON CONFLICT(tx_id_bytes) DO NOTHING",
        rusqlite::params![tx_id.as_bytes().as_slice(), pczt_bytes],
    )
    .map_err(|err| map_sqlite_error(&err))?;
    let stored_bytes: Vec<u8> = conn
        .query_row(
            "SELECT pczt_bytes FROM ext_zally_finalized_pczts WHERE tx_id_bytes = ?1",
            [tx_id.as_bytes().as_slice()],
            |row| row.get(0),
        )
        .map_err(|err| map_sqlite_error(&err))?;
    if stored_bytes == pczt_bytes {
        Ok(())
    } else {
        Err(StorageError::FinalizedPcztConflict { tx_id })
    }
}

/// The account a pending PCZT was created for: its key identity and the
/// `zcash_client_sqlite` account that held it then. A rebuild from the birthday keeps the
/// first and replaces the second.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingPcztAccount {
    account_id: AccountId,
    account_uuid: AccountUuid,
}

fn record_pending_pczt_inputs(
    conn: &rusqlite::Connection,
    account: PendingPcztAccount,
    lock_owner: LockOwner,
    inputs: &[OutputRef],
    lock_expiry_height: zcash_protocol::consensus::BlockHeight,
) -> Result<(), StorageError> {
    let transaction = conn
        .unchecked_transaction()
        .map_err(|err| map_sqlite_error(&err))?;
    for input in inputs {
        transaction
            .execute(
                "INSERT INTO ext_zally_pending_pczt_inputs \
                     (lock_owner, pool_code, tx_id_bytes, output_index, lock_expiry_height, \
                      account_id, account_uuid) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    lock_owner.as_bytes().as_slice(),
                    pending_pczt_pool_code(input.pool()),
                    input.txid().as_ref().as_slice(),
                    i64::from(input.output_index()),
                    i64::from(u32::from(lock_expiry_height)),
                    account.account_id.as_uuid().as_bytes().as_slice(),
                    account.account_uuid.expose_uuid().as_bytes().as_slice(),
                ],
            )
            .map_err(|err| map_sqlite_error(&err))?;
    }
    transaction.commit().map_err(|err| map_sqlite_error(&err))
}

/// The account every input row of `lock_owner` records, or `None` when the owner has no
/// rows, a row records no account, or the rows disagree.
fn find_pending_pczt_account(
    conn: &rusqlite::Connection,
    lock_owner: LockOwner,
) -> Result<Option<PendingPcztAccount>, StorageError> {
    let mut statement = conn
        .prepare(
            "SELECT DISTINCT account_id, account_uuid FROM ext_zally_pending_pczt_inputs \
             WHERE lock_owner = ?1",
        )
        .map_err(|err| map_sqlite_error(&err))?;
    let rows = statement
        .query_map([lock_owner.as_bytes().as_slice()], |row| {
            Ok((
                row.get::<_, Option<Vec<u8>>>(0)?,
                row.get::<_, Option<Vec<u8>>>(1)?,
            ))
        })
        .map_err(|err| map_sqlite_error(&err))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| map_row_decode_error(&err))?;
    let [(Some(account_id), Some(account_uuid))] = rows.as_slice() else {
        return Ok(None);
    };
    let recorded_uuid = |column: &'static str, bytes: &[u8]| {
        Uuid::from_slice(bytes).map_err(|_| StorageError::RowValueOutOfRange {
            column,
            raw: format!("{} bytes", bytes.len()),
        })
    };
    Ok(Some(PendingPcztAccount {
        account_id: AccountId::from_uuid(recorded_uuid(
            "ext_zally_pending_pczt_inputs.account_id",
            account_id,
        )?),
        account_uuid: AccountUuid::from_uuid(recorded_uuid(
            "ext_zally_pending_pczt_inputs.account_uuid",
            account_uuid,
        )?),
    }))
}

/// The PCZT upstream extraction stores for `lock_owner`'s PCZT.
///
/// A PCZT created before a rebuild from the birthday names the account the rebuild replaced.
/// When the owner's rows record that account and the same key identity as the wallet's
/// account, extraction stores a copy that names the wallet's account instead. Every other
/// PCZT is extracted as given. The caller keeps the original bytes as disclosure source.
fn pczt_for_extraction(
    ledger: &rusqlite::Connection,
    account: Option<PendingPcztAccount>,
    lock_owner: LockOwner,
    pczt: pczt::Pczt,
) -> Result<pczt::Pczt, StorageError> {
    let Some(recorded) = find_pending_pczt_account(ledger, lock_owner)? else {
        return Ok(pczt);
    };
    let Some(PendingPcztAccount {
        account_id,
        account_uuid,
    }) = account
    else {
        return Err(StorageError::AccountNotFound);
    };
    if recorded.account_id != account_id || recorded.account_uuid == account_uuid {
        return Ok(pczt);
    }
    pczt_account_binding::rebind_pczt_account(pczt, recorded.account_uuid, account_uuid)
}

fn find_pending_pczt_inputs(
    conn: &rusqlite::Connection,
    lock_owner: LockOwner,
) -> Result<Vec<OutputRef>, StorageError> {
    let mut statement = conn
        .prepare(
            "SELECT pool_code, tx_id_bytes, output_index \
             FROM ext_zally_pending_pczt_inputs \
             WHERE lock_owner = ?1 AND extracted_tx_id_bytes IS NULL \
             ORDER BY pool_code, tx_id_bytes, output_index",
        )
        .map_err(|err| map_sqlite_error(&err))?;
    let rows = statement
        .query_map([lock_owner.as_bytes().as_slice()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|err| map_sqlite_error(&err))?;
    let mut inputs = Vec::new();
    for row in rows {
        let (pool_code, tx_id_bytes, output_index) =
            row.map_err(|err| map_row_decode_error(&err))?;
        inputs.push(pending_pczt_input(pool_code, tx_id_bytes, output_index)?);
    }
    Ok(inputs)
}

fn pending_pczt_input(
    pool_code: i64,
    tx_id_bytes: Vec<u8>,
    output_index: i64,
) -> Result<OutputRef, StorageError> {
    let tx_id_bytes: [u8; 32] =
        tx_id_bytes
            .try_into()
            .map_err(|bytes: Vec<u8>| StorageError::RowValueOutOfRange {
                column: "ext_zally_pending_pczt_inputs.tx_id_bytes",
                raw: format!("{} bytes", bytes.len()),
            })?;
    let output_index =
        u32::try_from(output_index).map_err(|_| StorageError::RowValueOutOfRange {
            column: "ext_zally_pending_pczt_inputs.output_index",
            raw: output_index.to_string(),
        })?;
    Ok(OutputRef::new(
        zcash_protocol::TxId::from_bytes(tx_id_bytes),
        pending_pczt_pool(pool_code)?,
        output_index,
    ))
}

/// One pending PCZT input whose recorded lock outlasts the chain tip.
struct PendingPcztInputLock {
    lock_owner: LockOwner,
    input: OutputRef,
    lock_expiry_height: zcash_protocol::consensus::BlockHeight,
}

/// Pending PCZT inputs whose locks end above `chain_tip_height`, latest lock expiry first.
fn find_unexpired_pending_pczt_input_locks(
    conn: &rusqlite::Connection,
    chain_tip_height: zcash_protocol::consensus::BlockHeight,
) -> Result<Vec<PendingPcztInputLock>, StorageError> {
    let mut statement = conn
        .prepare(
            "SELECT lock_owner, pool_code, tx_id_bytes, output_index, lock_expiry_height \
             FROM ext_zally_pending_pczt_inputs \
             WHERE lock_expiry_height > ?1 \
             ORDER BY lock_expiry_height DESC",
        )
        .map_err(|err| map_sqlite_error(&err))?;
    let rows = statement
        .query_map([i64::from(u32::from(chain_tip_height))], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .map_err(|err| map_sqlite_error(&err))?;
    let mut locks = Vec::new();
    for row in rows {
        let (owner_bytes, pool_code, tx_id_bytes, output_index, lock_expiry_height) =
            row.map_err(|err| map_row_decode_error(&err))?;
        let lock_expiry_height =
            u32::try_from(lock_expiry_height).map_err(|_| StorageError::RowValueOutOfRange {
                column: "ext_zally_pending_pczt_inputs.lock_expiry_height",
                raw: lock_expiry_height.to_string(),
            })?;
        locks.push(PendingPcztInputLock {
            lock_owner: pending_pczt_row_lock_owner(owner_bytes)?,
            input: pending_pczt_input(pool_code, tx_id_bytes, output_index)?,
            lock_expiry_height: lock_expiry_height.into(),
        });
    }
    Ok(locks)
}

fn pending_pczt_row_lock_owner(owner_bytes: Vec<u8>) -> Result<LockOwner, StorageError> {
    let owner_bytes: [u8; 32] =
        owner_bytes
            .try_into()
            .map_err(|bytes: Vec<u8>| StorageError::RowValueOutOfRange {
                column: "ext_zally_pending_pczt_inputs.lock_owner",
                raw: format!("{} bytes", bytes.len()),
            })?;
    Ok(LockOwner::new(owner_bytes))
}

/// One pending PCZT input whose output a mined transaction spends.
struct SpentPendingPcztInput {
    lock_owner: LockOwner,
    input: OutputRef,
    /// Whether `lock_owner` still holds the lock on the output.
    is_lock_held: bool,
}

/// Pending PCZT inputs whose locks end above `chain_tip_height` and whose outputs a mined
/// transaction spends, whichever transaction that is.
fn find_pending_pczt_inputs_spent_on_chain(
    conn: &rusqlite::Connection,
    chain_tip_height: zcash_protocol::consensus::BlockHeight,
) -> Result<Vec<SpentPendingPcztInput>, StorageError> {
    let mut spent = Vec::new();
    for ReceivedOutputTable {
        pool_code,
        table,
        index_column,
        spends_table,
        spends_output_column,
    } in RECEIVED_OUTPUT_TABLES
    {
        let mut statement = conn
            .prepare(&format!(
                "SELECT pending.lock_owner, pending.tx_id_bytes, pending.output_index, \
                     received.lock_owner IS pending.lock_owner \
                 FROM ext_zally_pending_pczt_inputs pending \
                 JOIN transactions funding ON funding.txid = pending.tx_id_bytes \
                 JOIN {table} received ON received.transaction_id = funding.id_tx \
                     AND received.{index_column} = pending.output_index \
                 WHERE pending.pool_code = ?1 AND pending.lock_expiry_height > ?2 \
                   AND EXISTS (SELECT 1 FROM {spends_table} spend \
                       JOIN transactions spending ON spending.id_tx = spend.transaction_id \
                       WHERE spend.{spends_output_column} = received.id \
                         AND spending.mined_height IS NOT NULL)"
            ))
            .map_err(|err| map_sqlite_error(&err))?;
        let rows = statement
            .query_map(
                rusqlite::params![pool_code, i64::from(u32::from(chain_tip_height))],
                |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )
            .map_err(|err| map_sqlite_error(&err))?;
        for row in rows {
            let (owner_bytes, tx_id_bytes, output_index, is_lock_held) =
                row.map_err(|err| map_row_decode_error(&err))?;
            spent.push(SpentPendingPcztInput {
                lock_owner: pending_pczt_row_lock_owner(owner_bytes)?,
                input: pending_pczt_input(pool_code, tx_id_bytes, output_index)?,
                is_lock_held,
            });
        }
    }
    Ok(spent)
}

/// Locks each pending PCZT input through the end of its recorded lock, so a rebuilt wallet
/// keeps the inputs out of other proposals for as long as the prior one did.
///
/// SQLite holds one lock per output. When reservations overlap, the latest expiry
/// takes a free slot. Keep existing locks and retry undiscovered outputs on later scans.
/// A mined spend releases the lock, but its ledger row survives in case a reorg
/// makes the input spendable again.
fn restore_pending_pczt_locks(
    db: &mut Db,
    ledger: &rusqlite::Connection,
) -> Result<(), StorageError> {
    let Some(chain_tip_height) = db.chain_height().map_err(|err| map_sqlite_error(&err))? else {
        return Ok(());
    };
    let pending = find_unexpired_pending_pczt_input_locks(ledger, chain_tip_height)?;
    if pending.is_empty() {
        return Ok(());
    }
    let mut seen = std::collections::BTreeSet::new();
    for spent in find_pending_pczt_inputs_spent_on_chain(ledger, chain_tip_height)? {
        if spent.is_lock_held {
            db.unlock_output(&spent.input, spent.lock_owner)
                .map_err(|err| map_sqlite_error(&err))?;
        }
        seen.insert(spent.input);
    }
    for account in db.get_account_ids().map_err(|err| map_sqlite_error(&err))? {
        seen.extend(
            db.get_locked_outputs(account)
                .map_err(|err| map_sqlite_error(&err))?,
        );
    }
    for lock in pending {
        if !seen.insert(lock.input) {
            continue;
        }
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "the error is non_exhaustive; variants without a typed kind fail the restore"
        )]
        match db.lock_outputs(&[lock.input], lock.lock_owner, lock.lock_expiry_height) {
            Ok(_) | Err(LockError::LockFailure(_)) => {}
            Err(LockError::Storage(err)) => return Err(map_sqlite_error(&err)),
            Err(other) => {
                return Err(StorageError::SqliteFailed {
                    reason: format!("restoring a pending PCZT input lock failed: {other:?}"),
                    posture: FailurePosture::NotRetryable,
                });
            }
        }
    }
    Ok(())
}

fn delete_pending_pczt_inputs(
    conn: &rusqlite::Connection,
    lock_owner: LockOwner,
) -> Result<(), StorageError> {
    conn.execute(
        "DELETE FROM ext_zally_pending_pczt_inputs \
         WHERE lock_owner = ?1 AND extracted_tx_id_bytes IS NULL",
        [lock_owner.as_bytes().as_slice()],
    )
    .map(|_| ())
    .map_err(|err| map_sqlite_error(&err))
}

/// Turns the inputs reserved for a PCZT into the reservation of its extracted transaction,
/// through the transaction's expiry height.
///
/// The wallet's record of the transaction's spends keeps the inputs out of other proposals
/// while the transaction can be mined, and a rebuild discards that record. The reservation
/// stands in for it after a rebuild, and abandoning a copy of the PCZT leaves it in place.
/// It also covers every output that record shows the transaction spending, so a PCZT whose
/// own reservation was released before extraction still reserves its inputs.
fn record_extracted_pczt_inputs(
    conn: &rusqlite::Connection,
    account: Option<PendingPcztAccount>,
    lock_owner: LockOwner,
    tx_id: TxId,
    tx_expiry_height: u32,
) -> Result<(), StorageError> {
    let lock_expiry_height = expiry_lock_height(tx_expiry_height);
    conn.execute(
        "UPDATE ext_zally_pending_pczt_inputs \
         SET extracted_tx_id_bytes = ?2, lock_expiry_height = ?3 \
         WHERE lock_owner = ?1",
        rusqlite::params![
            lock_owner.as_bytes().as_slice(),
            tx_id.as_bytes().as_slice(),
            i64::from(u32::from(lock_expiry_height)),
        ],
    )
    .map_err(|err| map_sqlite_error(&err))?;
    reserve_stored_transaction_spends(
        conn,
        account,
        lock_owner,
        tx_id.as_bytes(),
        lock_expiry_height,
    )
    .map_err(|err| map_sqlite_error(&err))
}

/// Releasing one owner can uncover an extracted payment that needs the same input.
/// Restore its lock before another proposal can select the output.
fn release_pending_pczt_inputs(
    db: &mut Db,
    conn: &rusqlite::Connection,
    lock_owner: LockOwner,
) -> Result<(), StorageError> {
    for input in find_pending_pczt_inputs(conn, lock_owner)? {
        db.unlock_output(&input, lock_owner)
            .map_err(|err| map_sqlite_error(&err))?;
    }
    delete_pending_pczt_inputs(conn, lock_owner)?;
    restore_pending_pczt_locks(db, conn)
}

const PENDING_PCZT_POOL_TRANSPARENT: i64 = 0;
const PENDING_PCZT_POOL_SAPLING: i64 = 1;
const PENDING_PCZT_POOL_ORCHARD: i64 = 2;
const PENDING_PCZT_POOL_IRONWOOD: i64 = 3;

const fn pending_pczt_pool_code(pool: PoolType) -> i64 {
    match pool {
        PoolType::Transparent => PENDING_PCZT_POOL_TRANSPARENT,
        PoolType::Shielded(ShieldedPool::Sapling) => PENDING_PCZT_POOL_SAPLING,
        PoolType::Shielded(ShieldedPool::Orchard) => PENDING_PCZT_POOL_ORCHARD,
        PoolType::Shielded(ShieldedPool::Ironwood) => PENDING_PCZT_POOL_IRONWOOD,
    }
}

fn pending_pczt_pool(pool_code: i64) -> Result<PoolType, StorageError> {
    match pool_code {
        PENDING_PCZT_POOL_TRANSPARENT => Ok(PoolType::Transparent),
        PENDING_PCZT_POOL_SAPLING => Ok(PoolType::Shielded(ShieldedPool::Sapling)),
        PENDING_PCZT_POOL_ORCHARD => Ok(PoolType::Shielded(ShieldedPool::Orchard)),
        PENDING_PCZT_POOL_IRONWOOD => Ok(PoolType::Shielded(ShieldedPool::Ironwood)),
        _ => Err(StorageError::RowValueOutOfRange {
            column: "ext_zally_pending_pczt_inputs.pool_code",
            raw: pool_code.to_string(),
        }),
    }
}

fn pending_pczt_lock_owner(pczt: &pczt::Pczt) -> Result<Option<LockOwner>, StorageError> {
    pczt.global()
        .proprietary()
        .get(PCZT_LOCK_OWNER_PROPRIETARY_KEY)
        .map(|owner_bytes| {
            let owner_bytes: [u8; 32] = owner_bytes.as_slice().try_into().map_err(|_| {
                StorageError::PcztLockOwnerMalformed {
                    byte_count: owner_bytes.len(),
                }
            })?;
            Ok(LockOwner::new(owner_bytes))
        })
        .transpose()
}

/// The outputs a PCZT's transparent inputs spend, with their amounts, which the PCZT carries
/// and the extracted transaction does not. An out-of-range amount is omitted, so the fee
/// stays unknown.
fn pczt_spent_outputs(pczt: &pczt::Pczt) -> BTreeMap<UpstreamOutPoint, UpstreamZatoshis> {
    pczt.transparent()
        .inputs()
        .iter()
        .filter_map(|input| {
            let spent_zat = UpstreamZatoshis::from_u64(*input.value()).ok()?;
            Some((
                UpstreamOutPoint::new(*input.prevout_txid(), *input.prevout_index()),
                spent_zat,
            ))
        })
        .collect()
}

/// Upsert SQL for [`crate::WalletStorage::record_pending_broadcast_inputs`].
///
/// Bound to one outpoint per execution. The whole batch runs inside one transaction with a
/// reused prepared statement so a 620-input shielding sweep takes one parse+plan round
/// instead of 620.
fn query_wallet_tx_ids_mined_in_range(
    conn: &rusqlite::Connection,
    start: BlockHeight,
    end: BlockHeight,
) -> Result<Vec<(TxId, BlockHeight)>, StorageError> {
    let start_h = i64::from(start.as_u32());
    let end_h = i64::from(end.as_u32());
    let mut stmt = conn
        .prepare(
            "SELECT txid, mined_height FROM transactions \
                 WHERE mined_height BETWEEN ?1 AND ?2 \
                 ORDER BY mined_height ASC, id_tx ASC",
        )
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("transactions range query prepare failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
    let rows = stmt
        .query_map([start_h, end_h], |row| {
            let txid_bytes: Vec<u8> = row.get(0)?;
            let mined_height: i64 = row.get(1)?;
            Ok((txid_bytes, mined_height))
        })
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("transactions range query failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
    let mut entries = Vec::new();
    for row in rows {
        let (txid_bytes, mined_height) = row.map_err(|err| StorageError::SqliteFailed {
            reason: format!("transactions row decode failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
        let array: [u8; 32] =
            txid_bytes
                .try_into()
                .map_err(|raw: Vec<u8>| StorageError::SqliteFailed {
                    reason: format!("transactions.txid had wrong byte length: {}", raw.len()),
                    posture: FailurePosture::NotRetryable,
                })?;
        let height = u32::try_from(mined_height).map_err(|_| StorageError::SqliteFailed {
            reason: format!("transactions.mined_height out of u32 range: {mined_height}"),
            posture: FailurePosture::NotRetryable,
        })?;
        entries.push((TxId::from_bytes(array), BlockHeight::from(height)));
    }
    Ok(entries)
}

/// Undoes the finalization of every hold finalized with an unmineable transaction.
///
/// The dispense never happened, so each such hold becomes active again and reserves its
/// amount for the replacement dispense. A hold whose request identifier another active hold
/// already holds is released instead, since that other hold is the live attempt.
fn settle_holds_of_unmineable_transaction(
    transaction: &rusqlite::Transaction<'_>,
    tx_bytes: &[u8],
    settled_at_ms: i64,
) -> Result<Vec<crate::UnmineableHold>, StorageError> {
    let finalized: Vec<(Vec<u8>, String)> = {
        let mut statement = transaction
            .prepare(
                "SELECT hold_id, request_id FROM ext_zally_holds \
                 WHERE finalized_tx_id = ?1 AND released_at_ms IS NULL \
                 ORDER BY reserved_at_ms ASC, hold_id ASC",
            )
            .map_err(|err| map_sqlite_error(&err))?;
        let rows = statement
            .query_map([tx_bytes], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|err| map_sqlite_error(&err))?;
        rows.collect::<Result<_, _>>()
            .map_err(|err| map_row_decode_error(&err))?
    };
    let mut holds = Vec::with_capacity(finalized.len());
    for (hold_id_bytes, request_id) in finalized {
        let is_request_taken = transaction
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM ext_zally_holds WHERE request_id = ?1 \
                     AND finalized_tx_id IS NULL AND released_at_ms IS NULL)",
                [&request_id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|err| map_sqlite_error(&err))?;
        if is_request_taken {
            transaction.execute(
                "UPDATE ext_zally_holds SET released_at_ms = ?2 WHERE hold_id = ?1",
                rusqlite::params![hold_id_bytes, settled_at_ms],
            )
        } else {
            transaction.execute(
                "UPDATE ext_zally_holds SET finalized_tx_id = NULL WHERE hold_id = ?1",
                [&hold_id_bytes],
            )
        }
        .map_err(|err| map_sqlite_error(&err))?;
        holds.push(crate::UnmineableHold {
            hold_id: decode_hold_id_bytes(hold_id_bytes)?,
            request_id: IdempotencyKey::try_from(request_id).map_err(|_| {
                StorageError::RowValueOutOfRange {
                    column: "ext_zally_holds.request_id",
                    raw: "invalid idempotency key".to_owned(),
                }
            })?,
            is_reopened: !is_request_taken,
        });
    }
    Ok(holds)
}

/// Binds `key` to `tx_id` in the idempotency ledger; returns whether it wrote a binding.
///
/// A key whose transaction was recorded unmineable is rebound; a key already bound to
/// `tx_id` is left as it is; a key bound to another transaction that can still be mined fails
/// with [`StorageError::IdempotencyKeyConflict`].
fn bind_idempotency_key(
    conn: &rusqlite::Connection,
    key: &IdempotencyKey,
    tx_id: TxId,
) -> Result<bool, StorageError> {
    let key_str = key.as_str();
    let tx_bytes = tx_id.as_bytes().to_vec();
    let recorded_at_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0_i64, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let prior = conn
        .query_row(
            "SELECT tx_id_bytes, unmineable_at_height IS NOT NULL \
             FROM ext_zally_idempotency WHERE idempotency_key = ?1",
            [key_str],
            |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("ext_zally_idempotency lookup failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
    let statement = match prior {
        None => {
            "INSERT INTO ext_zally_idempotency \
                 (idempotency_key, tx_id_bytes, recorded_at_unix) \
              VALUES (?1, ?2, ?3)"
        }
        Some((_, true)) => {
            "UPDATE ext_zally_idempotency \
             SET tx_id_bytes = ?2, recorded_at_unix = ?3, unmineable_at_height = NULL \
             WHERE idempotency_key = ?1"
        }
        Some((prior_bytes, false)) => {
            return if prior_bytes == tx_bytes {
                Ok(false)
            } else {
                Err(StorageError::IdempotencyKeyConflict)
            };
        }
    };
    conn.execute(
        statement,
        rusqlite::params![key_str, &tx_bytes, recorded_at_unix],
    )
    .map_err(|err| StorageError::SqliteFailed {
        reason: format!("ext_zally_idempotency write failed: {err}"),
        posture: FailurePosture::NotRetryable,
    })?;
    Ok(true)
}

/// Records `tx_ids`, in submission order, as the steps of the send `key` is bound to,
/// replacing the steps of any send the key named before.
fn record_send_steps(
    conn: &rusqlite::Connection,
    key: &IdempotencyKey,
    tx_ids: impl IntoIterator<Item = TxId>,
) -> Result<(), StorageError> {
    let steps_failed = |err: rusqlite::Error| StorageError::SqliteFailed {
        reason: format!("ext_zally_send_steps write failed: {err}"),
        posture: FailurePosture::NotRetryable,
    };
    conn.execute(
        "DELETE FROM ext_zally_send_steps WHERE idempotency_key = ?1",
        [key.as_str()],
    )
    .map_err(steps_failed)?;
    for (step_index, tx_id) in tx_ids.into_iter().enumerate() {
        conn.execute(
            "INSERT INTO ext_zally_send_steps (idempotency_key, step_index, tx_id_bytes) \
             VALUES (?1, ?2, ?3)",
            rusqlite::params![
                key.as_str(),
                i64::try_from(step_index).unwrap_or(i64::MAX),
                tx_id.as_bytes().as_slice()
            ],
        )
        .map_err(steps_failed)?;
    }
    Ok(())
}

/// A ledger transaction that could not start or commit, which a retry may complete.
fn ledger_transaction_failed(operation: &str, err: &rusqlite::Error) -> StorageError {
    StorageError::SqliteFailed {
        reason: format!("{operation} transaction failed: {err}"),
        posture: FailurePosture::Retryable,
    }
}

fn insert_pending_broadcast_inputs(
    conn: &rusqlite::Connection,
    record: &crate::wallet::PendingBroadcastRecord,
) -> Result<(), StorageError> {
    let account_uuid_bytes = record.account_id.as_uuid().as_bytes().to_vec();
    let broadcast_tx_bytes = record.broadcast_tx_id.as_bytes().to_vec();
    let broadcast_at_ms_i64 = clamp_unsigned_to_i64(record.broadcast_at_ms);
    let broadcast_at_height_i64 = record.broadcast_at_height.map(|h| i64::from(h.as_u32()));
    let mut stmt = conn
        .prepare_cached(PENDING_BROADCAST_INPUT_UPSERT_SQL)
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("ext_zally_pending_broadcast_inputs prepare failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
    for (outpoint, value_zat) in &record.inputs {
        let outpoint_tx_bytes = outpoint.tx_id.as_bytes().to_vec();
        let value_zat_i64 = clamp_unsigned_to_i64(value_zat.as_u64());
        stmt.execute(rusqlite::params![
            &broadcast_tx_bytes,
            &outpoint_tx_bytes,
            i64::from(outpoint.output_index),
            value_zat_i64,
            &account_uuid_bytes,
            broadcast_at_ms_i64,
            broadcast_at_height_i64,
        ])
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("ext_zally_pending_broadcast_inputs insert failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
    }
    Ok(())
}

const CHAIN_EVENT_CURSOR_UPSERT_SQL: &str = "\
    INSERT INTO ext_zally_chain_event_cursor (id, cursor_bytes, recorded_at_ms) \
    VALUES (0, ?1, ?2) \
    ON CONFLICT (id) DO UPDATE SET \
        cursor_bytes = excluded.cursor_bytes, \
        recorded_at_ms = excluded.recorded_at_ms";

fn current_unix_ms_for_ledger() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0_i64, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

const PENDING_BROADCAST_INPUT_UPSERT_SQL: &str = "\
    INSERT INTO ext_zally_pending_broadcast_inputs \
        (broadcast_tx_id, outpoint_tx_id, outpoint_index, value_zat, \
         account_id, broadcast_at_ms, broadcast_at_height) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
    ON CONFLICT(broadcast_tx_id, outpoint_tx_id, outpoint_index) DO UPDATE \
    SET value_zat = excluded.value_zat, \
        account_id = excluded.account_id, \
        broadcast_at_ms = excluded.broadcast_at_ms, \
        broadcast_at_height = excluded.broadcast_at_height";

/// Previously-exposed Unified Addresses for one account, in derivation order.
///
/// Bound to one account by uuid (`?1`); returns the encoded address string, the
/// diversifier-index blob (big-endian), and the optional exposure height. Filtering to UA
/// shape, decoding the diversifier index, and projecting to [`ExposedAddressRow`] happens
/// in Rust so the SQL stays portable across `zcash_client_sqlite` migrations.
///
/// Rows without a diversifier index are imported standalone transparent addresses
/// (`key_scope = -1`), which `zcash_client_sqlite` marks exposed when they receive funds.
/// They were never derived, so they have no place in derivation order.
///
/// [`ExposedAddressRow`]: crate::ExposedAddressRow
const EXPOSED_ADDRESSES_SQL: &str = "\
    SELECT a.address, a.diversifier_index_be, a.exposed_at_height \
    FROM addresses a \
    JOIN accounts ac ON ac.id = a.account_id \
    WHERE ac.uuid = ?1 \
      AND a.exposed_at_height IS NOT NULL \
      AND a.diversifier_index_be IS NOT NULL \
    ORDER BY a.exposed_at_height ASC, a.diversifier_index_be ASC";

/// Aggregate of unmatured wallet-owned coinbase transparent value at one target height.
///
/// Bound to one account by uuid (`?1`) and one target height (`?2`, conventionally
/// `visible_tip + 1` to match `zcash_client_backend`'s `chain_tip + 1` convention).
/// Returns the sum of `value_zat` across `transparent_received_outputs` whose producing
/// transaction is coinbase and whose ZIP-213 100-block maturity window has not yet closed
/// at `?2`. Outputs already consumed by a wallet-owned spending transaction are excluded
/// regardless of whether that spend has confirmed, so a still-unconfirmed shielding tx that
/// already spent the immature coinbase does not double-count its value: the `mature`
/// half (from `unshielded_balance().spendable_value()`) excludes the same outputs.
const IMMATURE_COINBASE_AGGREGATE_SQL: &str = "\
    SELECT COALESCE(SUM(tro.value_zat), 0) \
    FROM transparent_received_outputs tro \
    JOIN transactions t ON t.id_tx = tro.transaction_id \
    JOIN accounts a ON a.id = tro.account_id \
    WHERE a.uuid = ?1 \
      AND t.mined_height IS NOT NULL \
      AND IFNULL(t.tx_index, 1) = 0 \
      AND (CAST(?2 AS INTEGER) - t.mined_height) < 100 \
      AND tro.id NOT IN ( \
        SELECT s.transparent_received_output_id \
        FROM transparent_received_output_spends s \
      )";

/// Per-pool receive query bounded by a mined-height window.
///
/// Joins the change flag from the per-pool received-note table, the block-header timestamp
/// from the `blocks` table, a transaction-level flag indicating whether the producing
/// transaction spent any input the receiving account owned, and the diversifier index of the
/// receiving address.
///
/// `zcash_client_sqlite` links a note decrypted by an external-scope key to the `addresses`
/// row of the diversifier index it was sent to, and leaves `address_id` null for
/// internal-scope (change) notes. The join is scoped to the note's account and the external
/// key scope (`0`), so it never names an internal, ephemeral, or imported address.
const RECEIVED_SHIELDED_NOTES_IN_RANGE_SQL: &str = "\
    SELECT a.uuid, t.txid, srn.output_index, srn.value, t.mined_height, 'sapling' AS pool, \
           b.time * 1000 AS block_timestamp_ms, \
           srn.is_change, \
           CASE WHEN EXISTS (SELECT 1 FROM sapling_received_note_spends s WHERE s.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM orchard_received_note_spends o WHERE o.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM ironwood_received_note_spends i WHERE i.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM transparent_received_output_spends p WHERE p.transaction_id = t.id_tx) \
                THEN 1 ELSE 0 END AS spent_our_inputs, \
           ra.diversifier_index_be AS receiving_diversifier_index_be \
    FROM sapling_received_notes srn \
    JOIN transactions t ON srn.transaction_id = t.id_tx \
    JOIN accounts a ON srn.account_id = a.id \
    LEFT JOIN blocks b ON b.height = t.mined_height \
    LEFT JOIN addresses ra ON ra.id = srn.address_id AND ra.account_id = srn.account_id AND ra.key_scope = 0 \
    WHERE t.mined_height BETWEEN ?1 AND ?2 \
    UNION ALL \
    SELECT a.uuid, t.txid, orn.action_index, orn.value, t.mined_height, 'orchard' AS pool, \
           b.time * 1000 AS block_timestamp_ms, \
           orn.is_change, \
           CASE WHEN EXISTS (SELECT 1 FROM sapling_received_note_spends s WHERE s.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM orchard_received_note_spends o WHERE o.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM ironwood_received_note_spends i WHERE i.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM transparent_received_output_spends p WHERE p.transaction_id = t.id_tx) \
                THEN 1 ELSE 0 END AS spent_our_inputs, \
           ra.diversifier_index_be AS receiving_diversifier_index_be \
    FROM orchard_received_notes orn \
    JOIN transactions t ON orn.transaction_id = t.id_tx \
    JOIN accounts a ON orn.account_id = a.id \
    LEFT JOIN blocks b ON b.height = t.mined_height \
    LEFT JOIN addresses ra ON ra.id = orn.address_id AND ra.account_id = orn.account_id AND ra.key_scope = 0 \
    WHERE t.mined_height BETWEEN ?1 AND ?2 \
    UNION ALL \
    SELECT a.uuid, t.txid, irn.action_index, irn.value, t.mined_height, 'ironwood' AS pool, \
           b.time * 1000 AS block_timestamp_ms, \
           irn.is_change, \
           CASE WHEN EXISTS (SELECT 1 FROM sapling_received_note_spends s WHERE s.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM orchard_received_note_spends o WHERE o.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM ironwood_received_note_spends i WHERE i.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM transparent_received_output_spends p WHERE p.transaction_id = t.id_tx) \
                THEN 1 ELSE 0 END AS spent_our_inputs, \
           ra.diversifier_index_be AS receiving_diversifier_index_be \
    FROM ironwood_received_notes irn \
    JOIN transactions t ON irn.transaction_id = t.id_tx \
    JOIN accounts a ON irn.account_id = a.id \
    LEFT JOIN blocks b ON b.height = t.mined_height \
    LEFT JOIN addresses ra ON ra.id = irn.address_id AND ra.account_id = irn.account_id AND ra.key_scope = 0 \
    WHERE t.mined_height BETWEEN ?1 AND ?2 \
    ORDER BY mined_height ASC, txid ASC, output_index ASC, pool ASC";

/// Per-account full-history receive query.
///
/// Returns every Sapling, Orchard, and Ironwood receive ever observed for one account with the same
/// provenance fields, block-header timestamp, and receiving diversifier index the in-range
/// query carries. Powers
/// historical replays that classify every receive at boot, independent of the wallet's
/// event stream.
const RECEIVED_SHIELDED_NOTES_FOR_ACCOUNT_SQL: &str = "\
    SELECT a.uuid, t.txid, srn.output_index, srn.value, t.mined_height, 'sapling' AS pool, \
           b.time * 1000 AS block_timestamp_ms, \
           srn.is_change, \
           CASE WHEN EXISTS (SELECT 1 FROM sapling_received_note_spends s WHERE s.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM orchard_received_note_spends o WHERE o.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM ironwood_received_note_spends i WHERE i.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM transparent_received_output_spends p WHERE p.transaction_id = t.id_tx) \
                THEN 1 ELSE 0 END AS spent_our_inputs, \
           ra.diversifier_index_be AS receiving_diversifier_index_be \
    FROM sapling_received_notes srn \
    JOIN transactions t ON srn.transaction_id = t.id_tx \
    JOIN accounts a ON srn.account_id = a.id \
    LEFT JOIN blocks b ON b.height = t.mined_height \
    LEFT JOIN addresses ra ON ra.id = srn.address_id AND ra.account_id = srn.account_id AND ra.key_scope = 0 \
    WHERE a.uuid = ?1 AND t.mined_height IS NOT NULL \
    UNION ALL \
    SELECT a.uuid, t.txid, orn.action_index, orn.value, t.mined_height, 'orchard' AS pool, \
           b.time * 1000 AS block_timestamp_ms, \
           orn.is_change, \
           CASE WHEN EXISTS (SELECT 1 FROM sapling_received_note_spends s WHERE s.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM orchard_received_note_spends o WHERE o.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM ironwood_received_note_spends i WHERE i.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM transparent_received_output_spends p WHERE p.transaction_id = t.id_tx) \
                THEN 1 ELSE 0 END AS spent_our_inputs, \
           ra.diversifier_index_be AS receiving_diversifier_index_be \
    FROM orchard_received_notes orn \
    JOIN transactions t ON orn.transaction_id = t.id_tx \
    JOIN accounts a ON orn.account_id = a.id \
    LEFT JOIN blocks b ON b.height = t.mined_height \
    LEFT JOIN addresses ra ON ra.id = orn.address_id AND ra.account_id = orn.account_id AND ra.key_scope = 0 \
    WHERE a.uuid = ?1 AND t.mined_height IS NOT NULL \
    UNION ALL \
    SELECT a.uuid, t.txid, irn.action_index, irn.value, t.mined_height, 'ironwood' AS pool, \
           b.time * 1000 AS block_timestamp_ms, \
           irn.is_change, \
           CASE WHEN EXISTS (SELECT 1 FROM sapling_received_note_spends s WHERE s.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM orchard_received_note_spends o WHERE o.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM ironwood_received_note_spends i WHERE i.transaction_id = t.id_tx) \
                  OR EXISTS (SELECT 1 FROM transparent_received_output_spends p WHERE p.transaction_id = t.id_tx) \
                THEN 1 ELSE 0 END AS spent_our_inputs, \
           ra.diversifier_index_be AS receiving_diversifier_index_be \
    FROM ironwood_received_notes irn \
    JOIN transactions t ON irn.transaction_id = t.id_tx \
    JOIN accounts a ON irn.account_id = a.id \
    LEFT JOIN blocks b ON b.height = t.mined_height \
    LEFT JOIN addresses ra ON ra.id = irn.address_id AND ra.account_id = irn.account_id AND ra.key_scope = 0 \
    WHERE a.uuid = ?1 AND t.mined_height IS NOT NULL \
    ORDER BY mined_height ASC, txid ASC, output_index ASC, pool ASC";

fn text_memo_at_index(
    conn: &rusqlite::Connection,
    tx_id: TxId,
    output_index: u16,
) -> Result<Option<String>, StorageError> {
    // The upstream view merges both sides of self-payments and keeps pool indices distinct.
    let mut stmt = conn
        .prepare(
            "SELECT memo FROM v_tx_outputs
             WHERE transaction_id = (SELECT id_tx FROM transactions WHERE txid = ?1)
               AND output_index = ?2 AND output_pool != 0
             LIMIT 2",
        )
        .map_err(|err| memo_lookup_failed("prepare", &err))?;
    let memos = stmt
        .query_map(
            rusqlite::params![tx_id.as_bytes().as_slice(), output_index],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        )
        .map_err(|err| memo_lookup_failed("query", &err))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| memo_lookup_failed("row", &err))?;
    let [Some(memo_bytes)] = memos.as_slice() else {
        return Ok(None);
    };
    Ok(match Memo::try_from(decode_stored_memo(memo_bytes)?) {
        Ok(Memo::Text(text)) => Some(text.to_string()),
        Ok(Memo::Empty | Memo::Future(_) | Memo::Arbitrary(_)) | Err(_) => None,
    })
}

/// Memo of the note one account received in one pool, matched on every field of a
/// [`crate::ReceivedShieldedNoteId`].
const fn received_note_memo_sql(protocol: ShieldedPool) -> &'static str {
    match protocol {
        ShieldedPool::Sapling => {
            "SELECT rn.memo FROM sapling_received_notes rn \
             JOIN transactions t ON rn.transaction_id = t.id_tx \
             JOIN accounts a ON rn.account_id = a.id \
             WHERE a.uuid = ?1 AND t.txid = ?2 AND rn.output_index = ?3 \
               AND t.mined_height = ?4"
        }
        ShieldedPool::Orchard => {
            "SELECT rn.memo FROM orchard_received_notes rn \
             JOIN transactions t ON rn.transaction_id = t.id_tx \
             JOIN accounts a ON rn.account_id = a.id \
             WHERE a.uuid = ?1 AND t.txid = ?2 AND rn.action_index = ?3 \
               AND t.mined_height = ?4"
        }
        ShieldedPool::Ironwood => {
            "SELECT rn.memo FROM ironwood_received_notes rn \
             JOIN transactions t ON rn.transaction_id = t.id_tx \
             JOIN accounts a ON rn.account_id = a.id \
             WHERE a.uuid = ?1 AND t.txid = ?2 AND rn.action_index = ?3 \
               AND t.mined_height = ?4"
        }
    }
}

/// What the wallet holds of the memo of the note a [`crate::ReceivedShieldedNoteId`] names.
#[derive(Debug, Eq, PartialEq)]
enum ReceivedNoteMemo {
    NoteNotFound,
    NotRetrieved,
    Retrieved(Vec<u8>),
}

fn find_received_note_memo(
    conn: &rusqlite::Connection,
    account_uuid: AccountUuid,
    note: &crate::ReceivedShieldedNoteId,
) -> Result<ReceivedNoteMemo, StorageError> {
    let memo_bytes = conn
        .query_row(
            received_note_memo_sql(note.protocol),
            rusqlite::params![
                account_uuid.expose_uuid().as_bytes().as_slice(),
                note.tx_id.as_bytes().as_slice(),
                note.output_index,
                note.mined_height.as_u32(),
            ],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        )
        .optional()
        .map_err(|err| memo_lookup_failed("query", &err))?;
    Ok(match memo_bytes {
        None => ReceivedNoteMemo::NoteNotFound,
        Some(None) => ReceivedNoteMemo::NotRetrieved,
        Some(Some(memo_bytes)) => ReceivedNoteMemo::Retrieved(memo_bytes),
    })
}

/// Whether one account holds the Sapling note with these plaintext fields at the output and
/// mined height a [`crate::ReceivedShieldedNoteId`] names.
const SCANNED_SAPLING_NOTE_SQL: &str = "\
    SELECT EXISTS ( \
        SELECT 1 FROM sapling_received_notes rn \
        JOIN transactions t ON rn.transaction_id = t.id_tx \
        JOIN accounts a ON rn.account_id = a.id \
        WHERE a.uuid = ?1 AND t.txid = ?2 AND rn.output_index = ?3 \
          AND t.mined_height = ?4 AND rn.diversifier = ?5 AND rn.value = ?6 \
          AND rn.rcm = ?7)";

/// Orchard and Ironwood counterpart of [`SCANNED_SAPLING_NOTE_SQL`].
const fn scanned_orchard_family_note_sql(pool: orchard::ValuePool) -> &'static str {
    match pool {
        orchard::ValuePool::Orchard => {
            "SELECT EXISTS ( \
                SELECT 1 FROM orchard_received_notes rn \
                JOIN transactions t ON rn.transaction_id = t.id_tx \
                JOIN accounts a ON rn.account_id = a.id \
                WHERE a.uuid = ?1 AND t.txid = ?2 AND rn.action_index = ?3 \
                  AND t.mined_height = ?4 AND rn.diversifier = ?5 AND rn.value = ?6 \
                  AND rn.rho = ?7 AND rn.rseed = ?8)"
        }
        orchard::ValuePool::Ironwood => {
            "SELECT EXISTS ( \
                SELECT 1 FROM ironwood_received_notes rn \
                JOIN transactions t ON rn.transaction_id = t.id_tx \
                JOIN accounts a ON rn.account_id = a.id \
                WHERE a.uuid = ?1 AND t.txid = ?2 AND rn.action_index = ?3 \
                  AND t.mined_height = ?4 AND rn.diversifier = ?5 AND rn.value = ?6 \
                  AND rn.rho = ?7 AND rn.rseed = ?8)"
        }
    }
}

/// The memo `decrypted` reveals for the note `note` names.
///
/// The transaction must give the account an incoming or internal note at that pool and
/// output, and that note must be the one the wallet scanned there, so a source whose compact
/// block misplaced the output cannot make the store rewrite or add notes.
fn scanned_receive_memo(
    ledger: &rusqlite::Connection,
    account_uuid: AccountUuid,
    note: &crate::ReceivedShieldedNoteId,
    decrypted: &zcash_client_backend::data_api::DecryptedTransaction<
        '_,
        zcash_primitives::transaction::Transaction,
        AccountUuid,
    >,
) -> Result<zally_core::MemoBytes, StorageError> {
    let mismatch = |reason: &str| StorageError::ShieldedReceiveTransactionMismatch {
        tx_id: note.tx_id,
        reason: reason.to_owned(),
    };
    let no_received_note =
        || mismatch("the transaction carries no note of the account at that output");
    let account_uuid_bytes = *account_uuid.expose_uuid().as_bytes();
    let tx_id_bytes = note.tx_id.as_bytes();
    let mined_height = note.mined_height.as_u32();
    let (is_scanned, memo_bytes) = match note.protocol {
        ShieldedPool::Sapling => {
            let output = decrypted
                .sapling_outputs()
                .iter()
                .find(|output| is_received_output(output, account_uuid, note))
                .ok_or_else(no_received_note)?;
            let plaintext = output.note();
            let is_scanned = ledger.query_row(
                SCANNED_SAPLING_NOTE_SQL,
                rusqlite::params![
                    account_uuid_bytes.as_slice(),
                    tx_id_bytes.as_slice(),
                    note.output_index,
                    mined_height,
                    plaintext.recipient().diversifier().0.as_slice(),
                    plaintext.value().inner(),
                    plaintext.rcm().to_bytes().as_slice(),
                ],
                |row| row.get::<_, bool>(0),
            );
            (is_scanned, output.memo())
        }
        ShieldedPool::Orchard | ShieldedPool::Ironwood => {
            let output = decrypted
                .orchard_outputs()
                .iter()
                .chain(decrypted.ironwood_outputs())
                .find(|output| is_received_output(output, account_uuid, note))
                .ok_or_else(no_received_note)?;
            let (plaintext, pool) = output.note();
            let is_scanned = ledger.query_row(
                scanned_orchard_family_note_sql(*pool),
                rusqlite::params![
                    account_uuid_bytes.as_slice(),
                    tx_id_bytes.as_slice(),
                    note.output_index,
                    mined_height,
                    plaintext.recipient().diversifier().as_array().as_slice(),
                    plaintext.value().inner(),
                    plaintext.rho().to_bytes().as_slice(),
                    plaintext.rseed().as_bytes().as_slice(),
                ],
                |row| row.get::<_, bool>(0),
            );
            (is_scanned, output.memo())
        }
    };
    if is_scanned.map_err(|err| memo_lookup_failed("note match", &err))? {
        Ok(memo_bytes.clone())
    } else {
        Err(mismatch(
            "the note at that output differs from the one the wallet scanned",
        ))
    }
}

/// Whether `output` is a note `account_uuid` received, not one it sent, at the pool and
/// output `note` names.
fn is_received_output<N>(
    output: &zcash_client_backend::DecryptedOutput<N, AccountUuid>,
    account_uuid: AccountUuid,
    note: &crate::ReceivedShieldedNoteId,
) -> bool {
    output.value_pool() == note.protocol
        && u32::try_from(output.index()) == Ok(note.output_index)
        && *output.account() == account_uuid
        && matches!(
            output.transfer_type(),
            zcash_client_backend::TransferType::Incoming
                | zcash_client_backend::TransferType::AccountInternal
        )
}

fn decode_stored_memo(memo_bytes: &[u8]) -> Result<zally_core::MemoBytes, StorageError> {
    zally_core::MemoBytes::from_bytes(memo_bytes).map_err(|err| StorageError::RowValueOutOfRange {
        column: "received_notes.memo",
        raw: format!("{} bytes: {err}", memo_bytes.len()),
    })
}

fn memo_lookup_failed(step: &str, err: &rusqlite::Error) -> StorageError {
    StorageError::SqliteFailed {
        reason: format!("shielded memo {step} failed: {err}"),
        posture: sqlite_failure_posture(err),
    }
}

type ReceivedShieldedNoteRowRaw = (
    Vec<u8>,
    Vec<u8>,
    i64,
    i64,
    i64,
    String,
    Option<i64>,
    i64,
    i64,
    Option<Vec<u8>>,
);

fn decode_received_shielded_note_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<ReceivedShieldedNoteRowRaw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    ))
}

fn query_received_shielded_notes_in_range(
    conn: &rusqlite::Connection,
    from_height: BlockHeight,
    to_height: BlockHeight,
    account_uuid: AccountUuid,
    account_id: AccountId,
) -> Result<Vec<crate::wallet::ReceivedShieldedNoteRow>, StorageError> {
    let from_h = i64::from(from_height.as_u32());
    let to_h = i64::from(to_height.as_u32());
    let mut stmt = conn
        .prepare(RECEIVED_SHIELDED_NOTES_IN_RANGE_SQL)
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("received_shielded_notes prepare failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
    let mapped = stmt
        .query_map([from_h, to_h], decode_received_shielded_note_row)
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("received_shielded_notes query failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
    collect_received_shielded_note_rows(mapped, account_uuid, account_id)
}

/// Decodes received-note rows, stamping each with the wallet's deterministic
/// [`AccountId`].
///
/// Every row must belong to `account_uuid`: zally holds one account per wallet, so a
/// row keyed to any other account uuid means the database violates that invariant.
fn collect_received_shielded_note_rows(
    mapped: rusqlite::MappedRows<
        '_,
        impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<ReceivedShieldedNoteRowRaw>,
    >,
    account_uuid: AccountUuid,
    account_id: AccountId,
) -> Result<Vec<crate::wallet::ReceivedShieldedNoteRow>, StorageError> {
    let mut rows = Vec::new();
    for raw in mapped {
        let (
            account_uuid_bytes,
            txid_bytes,
            output_index,
            value_zat,
            mined_height,
            pool,
            block_timestamp_ms,
            is_change,
            spent_our_inputs,
            receiving_diversifier_index_be,
        ) = raw.map_err(|err| StorageError::SqliteFailed {
            reason: format!("received_shielded_notes row decode failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
        let txid_array: [u8; 32] =
            txid_bytes
                .try_into()
                .map_err(|raw: Vec<u8>| StorageError::SqliteFailed {
                    reason: format!("transactions.txid had wrong byte length: {}", raw.len()),
                    posture: FailurePosture::NotRetryable,
                })?;
        let account_uuid_array: [u8; 16] =
            account_uuid_bytes
                .try_into()
                .map_err(|raw: Vec<u8>| StorageError::SqliteFailed {
                    reason: format!("accounts.uuid had wrong byte length: {}", raw.len()),
                    posture: FailurePosture::NotRetryable,
                })?;
        let row_uuid = Uuid::from_bytes(account_uuid_array);
        if row_uuid != account_uuid.expose_uuid() {
            return Err(StorageError::SqliteFailed {
                reason: format!("received note row belongs to unknown account {row_uuid}"),
                posture: FailurePosture::RequiresOperator,
            });
        }
        let output_index = u32::try_from(output_index).map_err(|_| StorageError::SqliteFailed {
            reason: format!("received note output_index out of u32 range: {output_index}"),
            posture: FailurePosture::NotRetryable,
        })?;
        let value_zat = decode_row_zatoshis(value_zat, "received_shielded_notes.value")?;
        let mined_height_u32 =
            u32::try_from(mined_height).map_err(|_| StorageError::SqliteFailed {
                reason: format!("transactions.mined_height out of u32 range: {mined_height}"),
                posture: FailurePosture::NotRetryable,
            })?;
        let protocol = match pool.as_str() {
            "sapling" => zcash_protocol::ShieldedPool::Sapling,
            "orchard" => zcash_protocol::ShieldedPool::Orchard,
            "ironwood" => zcash_protocol::ShieldedPool::Ironwood,
            other => {
                return Err(StorageError::SqliteFailed {
                    reason: format!("unknown pool tag: {other}"),
                    posture: FailurePosture::NotRetryable,
                });
            }
        };
        let block_timestamp_ms = block_timestamp_ms
            .and_then(|raw| u64::try_from(raw).ok())
            .unwrap_or(0);
        let diversifier_index = receiving_diversifier_index_be
            .map(decode_diversifier_index_be)
            .transpose()?;
        rows.push(crate::wallet::ReceivedShieldedNoteRow {
            account_id,
            protocol,
            value_zat,
            tx_id: zally_core::TxId::from_bytes(txid_array),
            output_index,
            mined_height: BlockHeight::from(mined_height_u32),
            block_timestamp_ms,
            is_change: is_change != 0,
            spent_our_inputs: spent_our_inputs != 0,
            diversifier_index,
        });
    }
    Ok(rows)
}

fn compact_block_to_upstream(
    block: CompactBlockArtifact,
) -> Result<UpstreamCompactBlock, StorageError> {
    if block
        .transactions
        .windows(2)
        .any(|pair| pair[0].index >= pair[1].index)
    {
        return Err(StorageError::ScanArtifactInvalid {
            field: "compact_block.transactions.index",
            reason: "transaction indexes must be strictly increasing".to_owned(),
        });
    }
    Ok(UpstreamCompactBlock {
        height: u64::from(block.height.as_u32()),
        hash: block.block_hash.as_bytes().to_vec(),
        prev_hash: block.previous_block_hash.as_bytes().to_vec(),
        time: block.block_time_seconds,
        header: Vec::new(),
        vtx: block
            .transactions
            .into_iter()
            .map(compact_transaction_to_upstream)
            .collect::<Result<Vec<_>, _>>()?,
        chain_metadata: Some(UpstreamChainMetadata {
            sapling_commitment_tree_size: block.chain_metadata.sapling_commitment_tree_size,
            orchard_commitment_tree_size: block.chain_metadata.orchard_commitment_tree_size,
            ironwood_commitment_tree_size: block.chain_metadata.ironwood_commitment_tree_size,
        }),
    })
}

fn compact_transaction_to_upstream(
    transaction: CompactTransaction,
) -> Result<UpstreamCompactTransaction, StorageError> {
    let fee = transaction
        .fee_zat
        .map(|fee_zat| u32::try_from(fee_zat.as_u64()))
        .transpose()
        .map_err(|_| StorageError::ScanArtifactInvalid {
            field: "compact_transaction.fee_zat",
            reason: "fee exceeds u32::MAX".to_owned(),
        })?
        .unwrap_or_default();
    Ok(UpstreamCompactTransaction {
        index: transaction.index,
        txid: transaction.tx_id.as_bytes().to_vec(),
        fee,
        spends: transaction
            .sapling_spends
            .into_iter()
            .map(|spend| UpstreamCompactSaplingSpend {
                nf: spend.nullifier_bytes.to_vec(),
            })
            .collect(),
        outputs: transaction
            .sapling_outputs
            .into_iter()
            .map(|output| {
                validate_ciphertext(&output.ciphertext_bytes)?;
                Ok(UpstreamCompactSaplingOutput {
                    cmu: output.commitment_bytes.to_vec(),
                    ephemeral_key: output.ephemeral_key_bytes.to_vec(),
                    ciphertext: output.ciphertext_bytes.to_vec(),
                })
            })
            .collect::<Result<Vec<_>, StorageError>>()?,
        actions: transaction
            .orchard_actions
            .iter()
            .map(compact_action_to_upstream)
            .collect::<Result<Vec<_>, _>>()?,
        ironwood_actions: transaction
            .ironwood_actions
            .iter()
            .map(compact_action_to_upstream)
            .collect::<Result<Vec<_>, _>>()?,
        vin: transaction
            .transparent_inputs
            .into_iter()
            .map(|input| UpstreamCompactTransparentInput {
                prevout_txid: input.previous_tx_id.as_bytes().to_vec(),
                prevout_index: input.previous_output_index,
            })
            .collect(),
        vout: transaction
            .transparent_outputs
            .into_iter()
            .map(|output| UpstreamCompactTransparentOutput {
                value: output.value_zat.as_u64(),
                script_pub_key: output.script_pub_key_bytes,
            })
            .collect(),
        // Zally derives no post-quantum receivers, so these can never match the wallet.
        pq_vin: Vec::new(),
        pq_vout: Vec::new(),
    })
}

fn compact_action_to_upstream(
    action: &CompactShieldedAction,
) -> Result<UpstreamCompactShieldedAction, StorageError> {
    validate_ciphertext(&action.ciphertext_bytes)?;
    Ok(UpstreamCompactShieldedAction {
        nullifier: action.nullifier_bytes.to_vec(),
        cmx: action.commitment_bytes.to_vec(),
        ephemeral_key: action.ephemeral_key_bytes.to_vec(),
        ciphertext: action.ciphertext_bytes.to_vec(),
    })
}

fn validate_ciphertext(ciphertext_bytes: &[u8]) -> Result<(), StorageError> {
    if ciphertext_bytes.len() != 52 {
        return Err(StorageError::ScanArtifactInvalid {
            field: "compact_transaction.ciphertext_bytes",
            reason: format!(
                "compact note ciphertext must be 52 bytes, got {}",
                ciphertext_bytes.len()
            ),
        });
    }
    Ok(())
}

fn tree_state_to_upstream(
    tree_state: TreeStateArtifact,
    expected_network: Network,
) -> Result<ChainState, StorageError> {
    if tree_state.network != expected_network {
        return Err(StorageError::ScanArtifactInvalid {
            field: "tree_state.network",
            reason: format!(
                "source network {:?} differs from storage network {expected_network:?}",
                tree_state.network
            ),
        });
    }
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "unknown future networks have no librustzcash TreeState label and fail closed"
    )]
    let network = match tree_state.network {
        Network::Mainnet => "main",
        Network::Testnet | Network::Regtest(_) => "test",
        _ => {
            return Err(StorageError::ScanArtifactInvalid {
                field: "tree_state.network",
                reason: "network has no librustzcash tree-state label".to_owned(),
            });
        }
    };
    let parameters = expected_network.to_parameters();
    validate_active_pool_frontier(
        &parameters,
        tree_state.height,
        NetworkUpgrade::Sapling,
        "tree_state.sapling_final_state_bytes",
        &tree_state.sapling_final_state_bytes,
    )?;
    validate_active_pool_frontier(
        &parameters,
        tree_state.height,
        NetworkUpgrade::Nu5,
        "tree_state.orchard_final_state_bytes",
        &tree_state.orchard_final_state_bytes,
    )?;
    validate_active_pool_frontier(
        &parameters,
        tree_state.height,
        NetworkUpgrade::Nu6_3,
        "tree_state.ironwood_final_state_bytes",
        &tree_state.ironwood_final_state_bytes,
    )?;
    UpstreamTreeState {
        network: network.to_owned(),
        height: u64::from(tree_state.height.as_u32()),
        hash: tree_state.block_hash.to_rpc_hex(),
        time: tree_state.block_time_seconds,
        sapling_tree: hex::encode(tree_state.sapling_final_state_bytes),
        orchard_tree: hex::encode(tree_state.orchard_final_state_bytes),
        ironwood_tree: hex::encode(tree_state.ironwood_final_state_bytes),
    }
    .to_chain_state()
    .map_err(|error| StorageError::ScanArtifactInvalid {
        field: "tree_state",
        reason: error.to_string(),
    })
}

fn validate_active_pool_frontier(
    parameters: &NetworkParameters,
    height: BlockHeight,
    activation: NetworkUpgrade,
    field: &'static str,
    frontier_bytes: &[u8],
) -> Result<(), StorageError> {
    let height = zcash_protocol::consensus::BlockHeight::from_u32(height.as_u32());
    if parameters
        .activation_height(activation)
        .is_some_and(|activation_height| height >= activation_height)
        && frontier_bytes.is_empty()
    {
        return Err(StorageError::ScanArtifactInvalid {
            field,
            reason: format!("active {activation:?} frontier is empty at height {height}"),
        });
    }
    Ok(())
}

struct InMemoryBlockSource {
    blocks: Vec<UpstreamCompactBlock>,
}

impl InMemoryBlockSource {
    fn has_transparent_outputs(&self) -> bool {
        self.blocks
            .iter()
            .flat_map(|block| &block.vtx)
            .any(|tx| !tx.vout.is_empty())
    }

    fn list_transparent_recipients(&self) -> HashSet<TransparentAddress> {
        self.blocks
            .iter()
            .flat_map(|block| &block.vtx)
            .flat_map(|transaction| &transaction.vout)
            .filter_map(|output| output.to_txout().ok())
            .filter_map(|output| {
                output
                    .script_kind()
                    .as_ref()
                    .and_then(TransparentAddress::from_script_kind)
            })
            .collect()
    }
}

impl zcash_client_backend::data_api::chain::BlockSource for InMemoryBlockSource {
    type Error = std::convert::Infallible;

    fn with_blocks<F, WalletErrT>(
        &self,
        from_height: Option<zcash_protocol::consensus::BlockHeight>,
        limit: Option<usize>,
        mut with_block: F,
    ) -> Result<(), zcash_client_backend::data_api::chain::error::Error<WalletErrT, Self::Error>>
    where
        F: FnMut(
            zcash_client_backend::proto::compact_formats::CompactBlock,
        ) -> Result<
            (),
            zcash_client_backend::data_api::chain::error::Error<WalletErrT, Self::Error>,
        >,
    {
        let cap = limit.unwrap_or(usize::MAX);
        let mut taken = 0_usize;
        for block in &self.blocks {
            if let Some(start) = from_height {
                let h = zcash_protocol::consensus::BlockHeight::from_u32(
                    u32::try_from(block.height).unwrap_or(u32::MAX),
                );
                if h < start {
                    continue;
                }
            }
            if taken >= cap {
                break;
            }
            with_block(block.clone())?;
            taken += 1;
        }
        Ok(())
    }
}

/// Maps the upstream `scan_cached_blocks` error into a storage-vocabulary error.
///
/// `ScanError::PrevHashMismatch` (and other continuity errors) mean the chain rolled back
/// between the wallet's last successful scan and this call; the caller must roll the
/// wallet back to before `at_height` and retry. A shard-tree insertion conflict means the
/// wallet's stored commitment tree disagrees with the chain, so re-issuing the same scan
/// fails deterministically until the stale tree state is discarded. Everything else is
/// opaque sqlite failure.
fn map_scan_error<BlockSourceErr>(
    err: &zcash_client_backend::data_api::chain::error::Error<SqliteClientError, BlockSourceErr>,
) -> StorageError
where
    BlockSourceErr: std::fmt::Display,
{
    use zcash_client_backend::data_api::chain::error::Error as ChainError;
    use zcash_client_backend::scanning::ScanError;
    // Upstream counts this conflict as a continuity error, but rewinding below one block does
    // not cure a stale tree.
    if let ChainError::Scan(ScanError::CommitmentTreeConflict { .. }) = err {
        return StorageError::CommitmentTreeConflict {
            reason: err.to_string(),
        };
    }
    if let ChainError::Scan(scan) = err
        && scan.is_continuity_error()
    {
        return StorageError::ChainReorgDetected {
            at_height: BlockHeight::from(u32::from(scan.at_height())),
        };
    }
    if let ChainError::Wallet(
        SqliteClientError::CommitmentTree(ShardTreeError::Insert(InsertionError::Conflict(_)))
        | SqliteClientError::PutBlocksCommitmentTree {
            error: ShardTreeError::Insert(InsertionError::Conflict(_)),
            ..
        },
    ) = err
    {
        return StorageError::CommitmentTreeConflict {
            reason: err.to_string(),
        };
    }
    StorageError::SqliteFailed {
        reason: format!("scan_cached_blocks failed: {err}"),
        posture: FailurePosture::NotRetryable,
    }
}

#[derive(Clone, Copy)]
enum RootAt<'a> {
    LatestCheckpoint,
    ScannedBlock(&'a BlockMetadata),
}

fn scanned_roots<DbT>(
    db: &mut DbT,
    at: RootAt<'_>,
) -> Result<crate::wallet::CommitmentTreeRoots, StorageError>
where
    DbT: WalletCommitmentTrees,
    DbT::Error: std::fmt::Display,
{
    fn root_failed<E: std::fmt::Display>(pool: &'static str) -> impl FnOnce(E) -> StorageError {
        move |err| StorageError::SqliteFailed {
            reason: format!("{pool} scanned root lookup failed: {err}"),
            posture: FailurePosture::NotRetryable,
        }
    }
    let sapling = db
        .with_sapling_tree_mut(|tree| {
            root_of_scanned_leaves(tree, at, BlockMetadata::sapling_tree_size)
        })
        .map_err(root_failed("sapling"))?
        .map(|node| node.to_bytes());
    let orchard = db
        .with_orchard_tree_mut(|tree| {
            root_of_scanned_leaves(tree, at, BlockMetadata::orchard_tree_size)
        })
        .map_err(root_failed("orchard"))?
        .map(|node| node.to_bytes());
    let ironwood = db
        .with_ironwood_tree_mut(|tree| {
            root_of_scanned_leaves(tree, at, BlockMetadata::ironwood_tree_size)
        })
        .map_err(root_failed("ironwood"))?
        .flatten()
        .map(|node| node.to_bytes());
    Ok(crate::wallet::CommitmentTreeRoots {
        sapling,
        orchard,
        ironwood,
    })
}

fn root_of_scanned_leaves<H, S, const DEPTH: u8, const SHARD_HEIGHT: u8>(
    tree: &ShardTree<S, DEPTH, SHARD_HEIGHT>,
    at: RootAt<'_>,
    pool_size: fn(&BlockMetadata) -> Option<u32>,
) -> Result<Option<H>, ShardTreeError<S::Error>>
where
    H: incrementalmerkletree::Hashable + Clone + PartialEq,
    S: ShardStore<H = H, CheckpointId = zcash_protocol::consensus::BlockHeight>,
{
    match at {
        RootAt::LatestCheckpoint => match tree.max_leaf_position(Some(0)) {
            Ok(Some(_)) => tree.root_at_checkpoint_depth(Some(0)),
            Ok(None) | Err(ShardTreeError::Query(QueryError::CheckpointPruned)) => Ok(None),
            Err(err) => Err(err),
        },
        // Scanning keeps checkpoints only near the chain tip, so read the exact prefix.
        RootAt::ScannedBlock(block) => match pool_size(block) {
            Some(size) if size > 0 => match tree.root(
                ShardTree::<S, DEPTH, SHARD_HEIGHT>::root_addr(),
                incrementalmerkletree::Position::from(u64::from(size)),
            ) {
                Ok(root) => Ok(Some(root)),
                Err(ShardTreeError::Query(QueryError::TreeIncomplete(_))) => Ok(None),
                Err(err) => Err(err),
            },
            _ => Ok(None),
        },
    }
}

/// Installs a checkpoint at every scanned anchor a proposal may require.
///
/// `put_blocks` retains checkpoints at note-commitment positions, so a long
/// scan can omit the exact confirmations-policy anchor when that block adds no
/// commitments. Output-only shielded bundles still carry an anchor. The
/// wallet's per-block metadata records the canonical tree size at every scanned
/// height, which determines the checkpoint position without inventing state.
fn ensure_proposal_anchors<FeeRuleT, NoteRef>(
    db: &mut Db,
    proposal: &zcash_client_backend::proposal::Proposal<FeeRuleT, NoteRef>,
) -> Result<(), StorageError> {
    let policy_anchor = proposal
        .confirmations_policy()
        .anchor_height(proposal.min_target_height());
    for step in proposal.steps().iter() {
        let anchor_height = step.anchor_height().unwrap_or(policy_anchor);
        let metadata = db
            .block_metadata(anchor_height)
            .map_err(|err| map_sqlite_error(&err))?
            .ok_or_else(|| StorageError::SqliteFailed {
                reason: format!(
                    "proposal anchor block metadata is unavailable at height {anchor_height}"
                ),
                posture: FailurePosture::NotRetryable,
            })?;
        db.with_sapling_tree_mut(|tree| {
            if let Some(tree_size) = metadata.sapling_tree_size() {
                ensure_proposal_tree_checkpoint(tree, anchor_height, tree_size)
                    .map_err(SqliteClientError::from)?;
            }
            Ok::<(), SqliteClientError>(())
        })
        .map_err(|err| map_sqlite_error(&err))?;
        db.with_orchard_tree_mut(|tree| {
            if let Some(tree_size) = metadata.orchard_tree_size() {
                ensure_proposal_tree_checkpoint(tree, anchor_height, tree_size)
                    .map_err(SqliteClientError::from)?;
            }
            Ok::<(), SqliteClientError>(())
        })
        .map_err(|err| map_sqlite_error(&err))?;
        db.with_ironwood_tree_mut(|tree| {
            if let Some(tree_size) = metadata.ironwood_tree_size() {
                ensure_proposal_tree_checkpoint(tree, anchor_height, tree_size)
                    .map_err(SqliteClientError::from)?;
            }
            Ok::<(), SqliteClientError>(())
        })
        .map_err(|err| map_sqlite_error(&err))?;
    }
    Ok(())
}

fn ensure_proposal_tree_checkpoint<H, C, S, const DEPTH: u8, const SHARD_HEIGHT: u8>(
    tree: &mut ShardTree<S, DEPTH, SHARD_HEIGHT>,
    checkpoint_id: C,
    tree_size: u32,
) -> Result<(), ShardTreeError<S::Error>>
where
    H: incrementalmerkletree::Hashable + Clone + PartialEq,
    C: Clone + std::fmt::Debug + Ord,
    S: ShardStore<H = H, CheckpointId = C>,
{
    if tree.root_at_checkpoint_id(&checkpoint_id)?.is_none() {
        let checkpoint = tree_size
            .checked_sub(1)
            .map_or_else(Checkpoint::tree_empty, |position| {
                Checkpoint::at_position(incrementalmerkletree::Position::from(u64::from(position)))
            });
        tree.store_mut()
            .add_checkpoint(checkpoint_id, checkpoint)
            .map_err(ShardTreeError::Storage)?;
    }
    Ok(())
}

/// Computes the deterministic [`AccountId`] for a UFVK.
///
/// The id is the UUID v5 of the network-encoded UFVK under
/// [`ZALLY_ACCOUNT_NAMESPACE`]. Account identity is key identity, so the id is stable
/// across database rebuilds, machines, and resets.
///
/// The encoding is pinned to ZIP 316 Revision 0, the revision every Zally account id has
/// been derived from, so a change in the upstream default revision cannot change identity.
/// A UFVK with no Revision 0 encoding fails rather than deriving a second identity.
fn account_id_from_ufvk(
    network: Network,
    ufvk: &UnifiedFullViewingKey,
) -> Result<AccountId, StorageError> {
    let encoded = ufvk
        .encode_revision(&network.to_parameters(), Revision::R0)
        .map_err(|err| StorageError::KeyDerivationFailed {
            reason: format!("account identity needs a Revision 0 UFVK encoding: {err}"),
        })?;
    Ok(AccountId::from_uuid(Uuid::new_v5(
        &ZALLY_ACCOUNT_NAMESPACE,
        encoded.as_bytes(),
    )))
}

/// Computes the deterministic [`AccountId`] for a stored account via its UFVK.
fn deterministic_account_id<A: Account>(
    network: Network,
    account: &A,
) -> Result<AccountId, StorageError> {
    let ufvk = account
        .ufvk()
        .ok_or_else(|| StorageError::KeyDerivationFailed {
            reason: "account has no unified full viewing key to derive its identity from"
                .to_owned(),
        })?;
    account_id_from_ufvk(network, ufvk)
}

/// Resolves the wallet's single account to its deterministic [`AccountId`] and the
/// backing sqlite [`AccountUuid`].
///
/// Zally holds one account per wallet; a wallet with no account yields
/// [`StorageError::AccountNotFound`].
fn resolve_account(db: &Db, network: Network) -> Result<(AccountId, AccountUuid), StorageError> {
    let account_uuid = db
        .get_account_ids()
        .map_err(|e| map_sqlite_error(&e))?
        .into_iter()
        .next()
        .ok_or(StorageError::AccountNotFound)?;
    let account = WalletRead::get_account(db, account_uuid)
        .map_err(|e| map_sqlite_error(&e))?
        .ok_or(StorageError::AccountNotFound)?;
    Ok((deterministic_account_id(network, &account)?, account_uuid))
}

/// The wallet's single account, or `None` before the wallet creates it.
fn find_account(db: &Db, network: Network) -> Result<Option<PendingPcztAccount>, StorageError> {
    match resolve_account(db, network) {
        Ok((account_id, account_uuid)) => Ok(Some(PendingPcztAccount {
            account_id,
            account_uuid,
        })),
        Err(StorageError::AccountNotFound) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Resolves `requested` to the backing sqlite [`AccountUuid`], failing with
/// [`StorageError::AccountNotFound`] when it does not name the wallet's account.
fn resolve_account_uuid(
    db: &Db,
    network: Network,
    requested: AccountId,
) -> Result<AccountUuid, StorageError> {
    let (account_id, account_uuid) = resolve_account(db, network)?;
    if account_id == requested {
        Ok(account_uuid)
    } else {
        Err(StorageError::AccountNotFound)
    }
}

/// Key material the wallet's single account is created from.
enum AccountKey {
    /// A seed, from which the account is derived at ZIP 32 account 0.
    Seed(SecretVec<u8>),
    /// A UFVK, imported without a spending key.
    Ufvk(Box<UnifiedFullViewingKey>),
}

/// How `account` holds its keys, read from its upstream account source.
fn account_kind<A: Account>(account: &A) -> AccountKind {
    match account.source() {
        AccountSource::Derived { .. } => AccountKind::SeedDerived,
        AccountSource::Imported { .. } => AccountKind::UfvkImported,
    }
}

fn find_account_identity(
    db: &Db,
    network: Network,
    ufvk: &UnifiedFullViewingKey,
    requested: AccountKind,
) -> Result<Option<AccountId>, StorageError> {
    let requested_id = account_id_from_ufvk(network, ufvk)?;
    let Some(account) = db
        .get_account_for_ufvk(ufvk)
        .map_err(|e| map_sqlite_error(&e))?
    else {
        return Ok(None);
    };
    // Upstream also matches a single shared component. Only the complete key names this account.
    if deterministic_account_id(network, &account)? != requested_id {
        return Ok(None);
    }
    let stored = account_kind(&account);
    if stored != requested {
        return Err(StorageError::AccountKindMismatch { stored, requested });
    }
    Ok(Some(requested_id))
}

fn ensure_storage_network(storage: Network, requested: Network) -> Result<(), StorageError> {
    if storage == requested {
        Ok(())
    } else {
        Err(StorageError::NetworkMismatch { storage, requested })
    }
}

/// The state a new account is anchored at, and the pending birthday a verified anchor records.
struct AccountAnchor {
    prior_chain_state: ChainState,
    pending_birthday: Option<PendingVerifiedBirthday>,
}

impl AccountAnchor {
    fn unchecked(prior: TreeStateArtifact, network: Network) -> Result<Self, StorageError> {
        Ok(Self {
            prior_chain_state: tree_state_to_upstream(prior, network)?,
            pending_birthday: None,
        })
    }

    fn verified(prior: TreeStateArtifact, network: Network) -> Result<Self, StorageError> {
        let pending_birthday = PendingVerifiedBirthday::after(&prior)?;
        Ok(Self {
            prior_chain_state: tree_state_to_upstream(prior, network)?,
            pending_birthday: Some(pending_birthday),
        })
    }
}

/// Imports the wallet's single account at `anchor`, and records its pending verified birthday
/// when it has one, in one transaction.
///
/// Returns the account's deterministic [`AccountId`]. Shared by the create and rebuild paths
/// so each creates the account identically. Refuses a database that already holds an
/// account, because upstream would add a second account beside it, or upgrade it in place
/// for a matching UFVK.
///
/// A UFVK is imported for spending without derivation metadata
/// (`AccountPurpose::Spending { derivation: None }`): the wallet keeps the note witnesses
/// an externally signed PCZT needs, and the PCZT carries no invented key path.
fn create_account_on(
    db: &mut Db,
    network: Network,
    account_name: &str,
    account_key: &AccountKey,
    anchor: AccountAnchor,
) -> Result<AccountId, StorageError> {
    let has_account = !db
        .get_account_ids()
        .map_err(|e| map_sqlite_error(&e))?
        .is_empty();
    if has_account {
        return Err(StorageError::AccountAlreadyExists);
    }
    let AccountAnchor {
        prior_chain_state,
        pending_birthday,
    } = anchor;
    let birthday_height = prior_chain_state.block_height() + 1;
    let account_birthday = AccountBirthday::from_parts(prior_chain_state, None);
    db.transactionally_with_extension(|wdb, ext| {
        let account = match account_key {
            AccountKey::Seed(secret) => {
                let (account, _usk) = wdb
                    .import_account_hd(
                        account_name,
                        secret,
                        zip32::AccountId::ZERO,
                        &account_birthday,
                        None,
                    )
                    .map_err(|e| map_sqlite_error(&e))?;
                account
            }
            AccountKey::Ufvk(ufvk) => {
                account_id_from_ufvk(network, ufvk)?;
                wdb.import_account_ufvk(
                    account_name,
                    ufvk,
                    &account_birthday,
                    AccountPurpose::Spending { derivation: None },
                    None,
                )
                .map_err(|e| map_sqlite_error(&e))?
            }
        };
        wdb.update_chain_tip(birthday_height)
            .map_err(|e| map_sqlite_error(&e))?;
        if let Some(pending_birthday) = &pending_birthday {
            pending_birthday.record(ext)?;
        }
        deterministic_account_id(network, &account)
    })
}

/// Refuses a UFVK rebuild of a database whose account is another identity or was derived
/// from a seed, so a rebuild never replaces a different account.
fn ensure_rebuild_keeps_ufvk_account(
    db: &Db,
    network: Network,
    requested_id: AccountId,
) -> Result<(), StorageError> {
    let account_uuid = match resolve_account(db, network) {
        Ok((account_id, _)) if account_id != requested_id => {
            return Err(StorageError::AccountAlreadyExists);
        }
        Ok((_, account_uuid)) => account_uuid,
        Err(StorageError::AccountNotFound) => return Ok(()),
        Err(other) => return Err(other),
    };
    let account = WalletRead::get_account(db, account_uuid)
        .map_err(|e| map_sqlite_error(&e))?
        .ok_or(StorageError::AccountNotFound)?;
    match account_kind(&account) {
        AccountKind::UfvkImported => Ok(()),
        stored @ AccountKind::SeedDerived => Err(StorageError::AccountKindMismatch {
            stored,
            requested: AccountKind::UfvkImported,
        }),
    }
}

/// The shielded pool for new value with no matching spend to route into.
///
/// `zcash_client_backend`'s change-strategy layer only redirects a caller's `Orchard`
/// preference into the Ironwood bundle when the proposal already carries some other
/// Orchard or Ironwood flow; a proposal built entirely from transparent or Sapling inputs
/// falls through to this caller-supplied fallback untouched. Once NU6.3 activates, Orchard's
/// value balance may never go negative, so new value with no offsetting spend must be routed
/// to Ironwood instead. `chain_tip + 1` matches `zcash_client_sqlite`'s own target-height
/// derivation, so this reaches the same activation decision the proposal builder will.
fn fallback_change_pool(
    params: &NetworkParameters,
    chain_tip: Option<zcash_protocol::consensus::BlockHeight>,
) -> zcash_protocol::ShieldedPool {
    let ironwood_active =
        chain_tip.is_some_and(|tip| params.is_nu_active(NetworkUpgrade::Nu6_3, tip + 1));
    if ironwood_active {
        zcash_protocol::ShieldedPool::Ironwood
    } else {
        zcash_protocol::ShieldedPool::Orchard
    }
}

/// Shared proposal builder for `prepare_payment`, `propose_payment`, and `create_pczt`.
///
/// The three sites build the same `propose_standard_transfer_to_address` call with the
/// same parameters; lifting them here makes the spine guarantee that they stay in sync.
#[allow(
    clippy::too_many_arguments,
    reason = "each parameter is required by propose_standard_transfer_to_address; collapsing \
              into a struct would just relocate the boilerplate"
)]
fn propose_payment_proposal<DbT>(
    db: &mut DbT,
    params: &NetworkParameters,
    account_uuid: AccountUuid,
    recipient: &zcash_keys::address::Address,
    amount: UpstreamZatoshis,
    memo: Option<zcash_protocol::memo::MemoBytes>,
    source_pool: Option<ShieldedPool>,
    lock_request: Option<LockRequest>,
) -> Result<
    zcash_client_backend::proposal::Proposal<
        zcash_client_backend::fees::StandardFeeRule,
        <DbT as zcash_client_backend::data_api::InputSource>::NoteRef,
    >,
    StorageError,
>
where
    DbT: zcash_client_backend::data_api::WalletWrite
        + zcash_client_backend::data_api::WalletRead<
            AccountId = AccountUuid,
            Error = zcash_client_sqlite::error::SqliteClientError,
        > + zcash_client_backend::data_api::InputSource<
            AccountId = AccountUuid,
            Error = zcash_client_sqlite::error::SqliteClientError,
        >,
{
    let payment = zcash_client_backend::zip321::Payment::new(
        recipient.to_zcash_address(params),
        Some(amount),
        memo,
        None,
        None,
        vec![],
    )
    .map_err(|err| StorageError::SqliteFailed {
        reason: format!("could not construct payment request: {err}"),
        posture: FailurePosture::NotRetryable,
    })?;
    let transaction_request = zcash_client_backend::zip321::TransactionRequest::new(vec![payment])
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("could not construct transaction request: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
    propose_transfer_proposal(
        db,
        params,
        account_uuid,
        transaction_request,
        source_pool,
        lock_request,
    )
}

fn create_payment_transactions(
    db: &mut Db,
    params: &NetworkParameters,
    prover: &zcash_proofs::prover::LocalTxProver,
    spending_keys: &SpendingKeys,
    proposal: &zcash_client_backend::proposal::Proposal<
        StandardFeeRule,
        zcash_client_sqlite::ReceivedNoteId,
    >,
) -> Result<Vec<crate::wallet::PreparedTransaction>, StorageError> {
    ensure_proposal_anchors(db, proposal)?;
    let clock = storage_clock();
    let mut rng = storage_os_rng();
    let txids = zcash_client_backend::data_api::wallet::create_proposed_transactions::<
        Db,
        NetworkParameters,
        SqliteClientError,
        StandardFeeRule,
        std::convert::Infallible,
        zcash_client_sqlite::ReceivedNoteId,
    >(
        db,
        params,
        &clock,
        &mut rng,
        prover,
        prover,
        spending_keys,
        zcash_client_backend::wallet::OvkPolicy::Sender,
        proposal,
        None,
    )
    .map_err(|err| classify_proposal_build_error(&err))?;

    prepared_transactions_with_inputs(db, &txids, proposal, "created")
}

fn create_one_transaction(
    db: &mut Db,
    params: &NetworkParameters,
    prover: &zcash_proofs::prover::LocalTxProver,
    spending_keys: &SpendingKeys,
    proposal: &zcash_client_backend::proposal::Proposal<
        StandardFeeRule,
        zcash_client_sqlite::ReceivedNoteId,
    >,
) -> Result<crate::wallet::PreparedTransaction, StorageError> {
    let mut prepared = create_payment_transactions(db, params, prover, spending_keys, proposal)?;
    match (prepared.pop(), prepared.is_empty()) {
        (Some(paying), true) => Ok(paying),
        _ => Err(StorageError::SqliteFailed {
            reason: "a one-step proposal did not create exactly one transaction".into(),
            posture: FailurePosture::RequiresOperator,
        }),
    }
}

/// Proposes `transaction_request` from `account_uuid` with Zally's ZIP-317 fee rule, change
/// strategy, and confirmations policy.
///
/// Shared by the single-payment path and [`WalletStorage::propose_payments`] /
/// [`WalletStorage::prepare_payments`], so a payment request is selected and costed exactly as
/// a single payment is.
#[allow(
    clippy::too_many_arguments,
    reason = "each parameter is required by propose_transfer; collapsing into a struct would \
              just relocate the boilerplate"
)]
fn propose_transfer_proposal<DbT>(
    db: &mut DbT,
    params: &NetworkParameters,
    account_uuid: AccountUuid,
    transaction_request: zcash_client_backend::zip321::TransactionRequest,
    source_pool: Option<ShieldedPool>,
    lock_request: Option<LockRequest>,
) -> Result<
    zcash_client_backend::proposal::Proposal<
        zcash_client_backend::fees::StandardFeeRule,
        <DbT as zcash_client_backend::data_api::InputSource>::NoteRef,
    >,
    StorageError,
>
where
    DbT: zcash_client_backend::data_api::WalletWrite
        + zcash_client_backend::data_api::WalletRead<
            AccountId = AccountUuid,
            Error = zcash_client_sqlite::error::SqliteClientError,
        > + zcash_client_backend::data_api::InputSource<
            AccountId = AccountUuid,
            Error = zcash_client_sqlite::error::SqliteClientError,
        >,
{
    refuse_post_quantum_payments(params, &transaction_request)?;
    let change_pool =
        fallback_change_pool(params, db.chain_height().map_err(|e| map_sqlite_error(&e))?);
    let input_selector = GreedyInputSelector::<DbT>::new();
    let change_strategy = standard::SingleOutputChangeStrategy::<DbT>::new(
        StandardFeeRule::Zip317,
        None,
        change_pool,
        DustOutputPolicy::default(),
    );
    let spend_policy = source_pool.map_or_else(SpendPolicy::default, |pool| {
        SpendPolicy::shielded_pools([pool])
    });

    zcash_client_backend::data_api::wallet::propose_transfer::<
        _,
        _,
        _,
        _,
        zcash_client_sqlite::error::SqliteClientError,
    >(
        db,
        params,
        account_uuid,
        &input_selector,
        &change_strategy,
        transaction_request,
        zcash_client_backend::data_api::wallet::ConfirmationsPolicy::default(),
        &spend_policy,
        MaxTransactionSize::default(),
        lock_request,
        None,
    )
    .map_err(|err| classify_proposal_build_error(&err))
}

/// Proposes paying every spendable note of `request.source_pool` to `request.recipient`,
/// less the ZIP-317 fee, under Zally's confirmations policy.
///
/// Upstream computes the fee from the notes it selects, so the amount is never estimated
/// here. Locked notes and notes not yet spendable stay in the pool.
fn propose_shielded_sweep_proposal(
    db: &mut Db,
    params: &NetworkParameters,
    account_uuid: AccountUuid,
    request: crate::wallet::ShieldedSweepRequest,
    lock_request: Option<LockRequest>,
) -> Result<
    zcash_client_backend::proposal::Proposal<StandardFeeRule, zcash_client_sqlite::ReceivedNoteId>,
    StorageError,
> {
    refuse_post_quantum_recipient(params, &request.recipient)?;
    zcash_client_backend::data_api::wallet::propose_send_max_transfer::<_, _, _, SqliteClientError>(
        db,
        params,
        account_uuid,
        &[request.source_pool],
        &StandardFeeRule::Zip317,
        request.recipient,
        request.memo,
        MaxSpendMode::MaxSpendable,
        ConfirmationsPolicy::default(),
        &LockedInputPolicy::Exclude,
        MaxTransactionSize::default(),
        lock_request,
    )
    .map_err(|err| classify_proposal_build_error(&err))
}

/// Refuses a sweep while `account_id` has an active dispense hold, whose value the sweep
/// would spend.
fn refuse_sweep_with_active_holds(
    ledger: &rusqlite::Connection,
    account_id: AccountId,
) -> Result<(), StorageError> {
    let reserved_zat = sum_active_reservations(ledger, account_id.as_uuid().as_bytes())?;
    if reserved_zat == 0 {
        return Ok(());
    }
    let reserved_zat =
        Zatoshis::try_from(reserved_zat).map_err(|_| StorageError::RowValueOutOfRange {
            column: "ext_zally_holds.amount_zat (sum)",
            raw: reserved_zat.to_string(),
        })?;
    Err(StorageError::ProposalRejected {
        kind: ProposalRejectionKind::HoldsOutstanding { reserved_zat },
        reason: format!("active dispense holds reserve {reserved_zat} of the account"),
    })
}

/// A preview or changed quote must describe a buildable transaction.
fn summarize_sweep<FeeRuleT, NoteRef>(
    db: &Db,
    params: &NetworkParameters,
    proposal: &zcash_client_backend::proposal::Proposal<FeeRuleT, NoteRef>,
) -> Result<crate::wallet::ProposalSummary, StorageError> {
    refuse_more_than_one_transaction(proposal)?;
    refuse_sapling_deposits(params, proposal)?;
    summarize_proposal(db, params, proposal)
}

/// Refuses a proposal that pays a payment request with more than one transaction.
///
/// A ZIP 320 TEX payment makes librustzcash split the request: the first transaction pays
/// every other recipient and the second pays the TEX address. The send's idempotency key binds
/// only the last transaction, so a released second step after an accepted first one would let
/// a retry pay the other recipients twice.
fn refuse_more_than_one_transaction<FeeRuleT, NoteRef>(
    proposal: &zcash_client_backend::proposal::Proposal<FeeRuleT, NoteRef>,
) -> Result<(), StorageError> {
    let step_count = proposal.steps().len();
    if step_count == 1 {
        return Ok(());
    }
    Err(StorageError::ProposalRejected {
        kind: ProposalRejectionKind::Other,
        reason: format!(
            "paying the request takes {step_count} transactions; a payment request is paid by one"
        ),
    })
}

/// Summarizes what building every transaction of `proposal` at its minimum target height pays.
///
/// The total and count cover the recipient payments of every step. The ephemeral output that
/// funds the second transaction of a ZIP 320 TEX payment is change of the first step, not a
/// payment, so it is excluded. The fee sums every transaction's fee, and the expiry is the one
/// the paying transaction is built with.
fn summarize_proposal<DbT, FeeRuleT, NoteRef>(
    db: &DbT,
    params: &NetworkParameters,
    proposal: &zcash_client_backend::proposal::Proposal<FeeRuleT, NoteRef>,
) -> Result<crate::wallet::ProposalSummary, StorageError>
where
    DbT: WalletRead,
{
    let out_of_range = || StorageError::ProposalRejected {
        kind: ProposalRejectionKind::Other,
        reason: "every payment and fee of the proposal needs an amount within MAX_MONEY".into(),
    };
    let mut total_zat = UpstreamZatoshis::ZERO;
    let mut fee_zat = UpstreamZatoshis::ZERO;
    let mut output_count = 0;
    for step in proposal.steps() {
        let payments = step.transaction_request();
        let step_total_zat = payments.total().ok().flatten().ok_or_else(out_of_range)?;
        total_zat = (total_zat + step_total_zat).ok_or_else(out_of_range)?;
        fee_zat = (fee_zat + step.balance().fee_required()).ok_or_else(out_of_range)?;
        output_count += payments.payments().len();
    }
    let target_height: zcash_protocol::consensus::BlockHeight = proposal.min_target_height().into();
    let expiry_height = built_expiry_height(db, params, proposal.steps().last(), target_height);
    Ok(crate::wallet::ProposalSummary {
        total_zat: Zatoshis::from(total_zat),
        fee_zat: Zatoshis::from(fee_zat),
        min_target_height: BlockHeight::from(u32::from(target_height)),
        output_count,
        expiry_height: BlockHeight::from(u32::from(expiry_height)),
    })
}

/// Expiry height `create_proposed_transactions` gives the transaction of `step` built at
/// `target_height` when the caller supplies no expiry.
///
/// A ZIP 318 canonical crossing takes the rolling expiry of its modulus period; any other
/// transaction takes the ZIP 203 default delta of the consensus branch active at
/// `target_height`, which grows from NU7 activation.
fn built_expiry_height<DbT, NoteRef>(
    db: &DbT,
    params: &NetworkParameters,
    step: &zcash_client_backend::proposal::Step<NoteRef>,
    target_height: zcash_protocol::consensus::BlockHeight,
) -> zcash_protocol::consensus::BlockHeight
where
    DbT: WalletRead,
{
    let is_canonical_crossing =
        zcash_client_backend::fees::canonical_crossing_fee(params, target_height).is_ok_and(
            |fee_zat| step.is_canonical_crossing(&db.pool_migration_params(params), fee_zat),
        );
    if is_canonical_crossing {
        zcash_protocol::zip318::expiry_height(
            &zcash_protocol::zip318::BlockSpacing::for_network(params),
            target_height,
        )
    } else {
        default_expiry_height(params, target_height)
    }
}

fn default_expiry_height(
    params: &NetworkParameters,
    target_height: zcash_protocol::consensus::BlockHeight,
) -> zcash_protocol::consensus::BlockHeight {
    target_height
        + zcash_primitives::transaction::builder::default_tx_expiry_delta(
            zcash_protocol::consensus::BranchId::for_height(params, target_height),
        )
}

fn proposal_lock_request() -> LockRequest {
    LockRequest::new(
        LockOwner::random(&mut storage_os_rng()),
        PROPOSAL_INPUT_LOCK_BLOCKS,
    )
}

fn proposal_input_refs<FeeRuleT, NoteRefT>(
    proposal: &zcash_client_backend::proposal::Proposal<FeeRuleT, NoteRefT>,
) -> Vec<OutputRef> {
    proposal
        .steps()
        .iter()
        .flat_map(|step| {
            step.shielded_inputs()
                .into_iter()
                .flat_map(|shielded_inputs| {
                    shielded_inputs.notes().iter().map(|note| {
                        OutputRef::new(
                            *note.txid(),
                            PoolType::Shielded(note.note().pool()),
                            u32::from(note.output_index()),
                        )
                    })
                })
                .chain(step.transparent_inputs().iter().map(|utxo| {
                    let outpoint = utxo.outpoint();
                    OutputRef::new(
                        zcash_protocol::TxId::from_bytes(*outpoint.hash()),
                        PoolType::Transparent,
                        outpoint.n(),
                    )
                }))
        })
        .collect()
}

/// Returns the last height the inputs stay locked through.
///
/// Same-owner locking updates the expiry without making the inputs selectable in between.
fn extend_pczt_lock(
    db: &mut Db,
    inputs: &[OutputRef],
    lock_owner: LockOwner,
    target_height: zcash_protocol::consensus::BlockHeight,
    pczt_expiry_height: u32,
) -> Result<zcash_protocol::consensus::BlockHeight, StorageError> {
    let lock_expiry_height = expiry_lock_height(pczt_expiry_height);
    let proposal_lock_expiry_height = target_height + PROPOSAL_INPUT_LOCK_BLOCKS;
    if lock_expiry_height <= proposal_lock_expiry_height {
        return Ok(proposal_lock_expiry_height);
    }
    db.lock_outputs(inputs, lock_owner, lock_expiry_height)
        .map(|_| lock_expiry_height)
        .map_err(|err| {
            #[allow(
                clippy::wildcard_enum_match_arm,
                reason = "the error is non_exhaustive; variants without a typed kind are Other"
            )]
            match err {
                LockError::LockFailure(_) => StorageError::ProposalRejected {
                    kind: ProposalRejectionKind::InputsLocked,
                    reason: "another owner holds a selected PCZT input".to_owned(),
                },
                LockError::Storage(err) => map_sqlite_error(&err),
                other => StorageError::ProposalRejected {
                    kind: ProposalRejectionKind::Other,
                    reason: format!("extending the PCZT input lock failed: {other:?}"),
                },
            }
        })
}

/// The last height a lock must cover so a transaction expiring at `expiry_height` can never be
/// mined after it ends. Upstream locks use inclusive heights, and zero disables expiry.
fn expiry_lock_height(expiry_height: u32) -> zcash_protocol::consensus::BlockHeight {
    zcash_protocol::consensus::BlockHeight::from(match expiry_height {
        0 => u32::MAX,
        height => height,
    })
}

fn release_proposal_inputs_after_failure<T, FeeRuleT, NoteRefT>(
    db: &mut Db,
    proposal: &zcash_client_backend::proposal::Proposal<FeeRuleT, NoteRefT>,
    lock_owner: LockOwner,
    build_result: Result<T, StorageError>,
) -> Result<T, StorageError> {
    match build_result {
        Ok(built) => Ok(built),
        Err(build_error) => {
            zcash_client_backend::data_api::wallet::unlock_proposal_inputs(
                db, proposal, lock_owner,
            )
            .map_err(|unlock_error| StorageError::SqliteFailed {
                reason: format!(
                    "proposal failed ({build_error}); releasing its input locks failed: \
                     {unlock_error}"
                ),
                posture: FailurePosture::Retryable,
            })?;
            Err(build_error)
        }
    }
}

/// Confirmation policy used when proposing transparent-to-shielded sweeps.
///
/// Zcash consensus requires every coinbase output to have at least 100
/// confirmations before it can be spent (`COINBASE_MATURITY = 100`). The
/// upstream default policy ([`ConfirmationsPolicy::default`]) sets
/// `allow_zero_conf_shielding = true`, which collapses the per-shielding
/// minimum-confirmation count to zero. `zcash_client_sqlite` has a per-row SQL
/// filter that excludes immature coinbase outputs, but it only fires when
/// the wallet has populated `transactions.tx_index = 0`; the
/// `put_received_transparent_utxo` path used by chain-source-driven UTXO
/// ingestion leaves that column NULL. The filter's `IFNULL(tx_index, 1)`
/// fallback then makes it a no-op for those rows, and `propose_shielding`
/// happily builds a transaction that spends an immature coinbase; Zebra
/// rejects the broadcast at consensus with `immature transparent coinbase
/// spend`.
///
/// Setting `allow_zero_conf_shielding = false` plus
/// `untrusted = 100` routes the SQL clause
/// `target_height - mined_height >= :min_confirmations` through a hard
/// 100-block check, which is exactly the coinbase consensus rule and
/// strictly subsumes any per-row coinbase test. Non-coinbase transparent
/// shields then also require 100 confirmations; that is slightly more
/// conservative than upstream defaults but is the right ceiling for any
/// wallet that cannot prove `tx_index` and is the correct policy for
/// faucet-style deployments whose transparent income is mining coinbase.
///
/// `trusted` is kept at the upstream default (3) because shielded-note
/// confirmation policy takes a separate code path and is unaffected by
/// this helper.
///
/// The SQL clause counts confirmations from the wallet's chain tip, but the
/// shielding transaction is mined above the chain source's tip. When the
/// source's tip sits `source_lag_blocks` below the wallet's, `untrusted`
/// grows by that many blocks, so an output is selected only when it is
/// mature at the source's tip too.
pub(crate) fn coinbase_safe_shielding_policy(source_lag_blocks: u32) -> ConfirmationsPolicy {
    const COINBASE_MATURITY_CONFIRMATIONS: u32 = 100;
    const TRUSTED_DEFAULT_CONFIRMATIONS: u32 = 3;
    #[allow(
        clippy::expect_used,
        reason = "constants are non-zero by construction; the conversion cannot fail"
    )]
    let trusted = NonZeroU32::new(TRUSTED_DEFAULT_CONFIRMATIONS)
        .expect("TRUSTED_DEFAULT_CONFIRMATIONS is non-zero");
    #[allow(
        clippy::expect_used,
        reason = "the maturity constant is non-zero and saturating addition never lowers it"
    )]
    let untrusted =
        NonZeroU32::new(COINBASE_MATURITY_CONFIRMATIONS.saturating_add(source_lag_blocks))
            .expect("COINBASE_MATURITY_CONFIRMATIONS is non-zero");
    #[allow(
        clippy::expect_used,
        reason = "trusted <= untrusted by construction; the policy invariant is upheld"
    )]
    ConfirmationsPolicy::new(trusted, untrusted, false)
        .expect("trusted=3 <= untrusted>=100 satisfies the policy invariant")
}

/// Blocks the wallet's chain tip sits above the chain source's tip; zero when either is
/// unknown or the source is at or above the wallet.
fn compute_source_lag_blocks(
    wallet_tip_height: Option<zcash_protocol::consensus::BlockHeight>,
    source_tip_height: Option<BlockHeight>,
) -> u32 {
    match (wallet_tip_height, source_tip_height) {
        (Some(wallet_tip), Some(source_tip)) => {
            u32::from(wallet_tip).saturating_sub(source_tip.as_u32())
        }
        _ => 0,
    }
}

/// Classifies a librustzcash proposal or transaction-construction error.
///
/// Matches the upstream error variants rather than their text, so a new upstream variant
/// falls through to [`ProposalRejectionKind::Other`] instead of being misread. The reason
/// keeps the upstream `Debug` rendering, because `data_api::error::Error` implements
/// `Display` only for a `Display` note reference.
pub(crate) fn classify_proposal_build_error<E: ProposalFailure>(err: &E) -> StorageError {
    err.gap_limit_reached()
        .unwrap_or_else(|| StorageError::ProposalRejected {
            kind: err.rejection_kind(),
            reason: format!("{err:?}"),
        })
}

/// [`StorageError::TransparentGapLimitReached`] when `err` says so.
fn gap_limit_reached(err: &SqliteClientError) -> Option<StorageError> {
    let SqliteClientError::ReachedGapLimit(key_scope, next_index) = err else {
        return None;
    };
    let scope = if *key_scope == TransparentKeyScope::EXTERNAL {
        "external"
    } else if *key_scope == TransparentKeyScope::EPHEMERAL {
        "ephemeral"
    } else {
        "internal"
    };
    Some(StorageError::TransparentGapLimitReached {
        scope,
        next_index: *next_index,
    })
}

/// An upstream error raised while proposing or building a transaction.
pub(crate) trait ProposalFailure: std::fmt::Debug {
    /// Why the proposal was rejected.
    fn rejection_kind(&self) -> ProposalRejectionKind;

    /// The typed storage error, when no transparent address was left to build with.
    fn gap_limit_reached(&self) -> Option<StorageError> {
        None
    }
}

/// `Infallible` has no values, so this is never called.
impl ProposalFailure for std::convert::Infallible {
    fn rejection_kind(&self) -> ProposalRejectionKind {
        ProposalRejectionKind::Other
    }
}

impl<DataSourceErrT, CommitmentTreeErrT, SelectionErrT, FeeErrT, ChangeErrT, NoteRefT>
    ProposalFailure
    for zcash_client_backend::data_api::error::Error<
        DataSourceErrT,
        CommitmentTreeErrT,
        SelectionErrT,
        FeeErrT,
        ChangeErrT,
        NoteRefT,
    >
where
    DataSourceErrT: ProposalFailure,
    CommitmentTreeErrT: std::fmt::Debug,
    SelectionErrT: ProposalFailure,
    FeeErrT: std::fmt::Debug,
    ChangeErrT: std::fmt::Debug,
    NoteRefT: std::fmt::Debug,
{
    fn rejection_kind(&self) -> ProposalRejectionKind {
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "the error is non_exhaustive; variants without a typed kind are Other"
        )]
        match self {
            Self::InsufficientFunds {
                available,
                required,
            } => insufficient_funds(*required, *available),
            Self::NoteSelection(selection) => selection.rejection_kind(),
            Self::Change(change) => change_rejection_kind(change),
            Self::Proposal(proposal) => proposal_rejection_kind(proposal),
            Self::ExpiryHeightConflictsWithCanonicalCrossing { requested } => {
                ProposalRejectionKind::ExpiryConflictsWithCanonicalCrossing {
                    requested_expiry_height: BlockHeight::from(u32::from(*requested)),
                }
            }
            Self::RecipientAddressExpiry { .. } => ProposalRejectionKind::RecipientAddressExpired,
            _ => ProposalRejectionKind::Other,
        }
    }

    fn gap_limit_reached(&self) -> Option<StorageError> {
        if let Self::DataSource(source) = self {
            source.gap_limit_reached()
        } else {
            None
        }
    }
}

impl ProposalFailure for zcash_client_backend::proposal::ProposalError {
    fn rejection_kind(&self) -> ProposalRejectionKind {
        proposal_rejection_kind(self)
    }
}

impl ProposalFailure for GreedyInputSelectorError {
    fn rejection_kind(&self) -> ProposalRejectionKind {
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "the error is non_exhaustive; variants without a typed kind are Other"
        )]
        match self {
            // Since zcash_client_backend 0.25 these replace the InsufficientFunds results the
            // selector used to return with more value available than required.
            Self::RequirementCovered { .. }
            | Self::DustInputsNotGiven
            | Self::ExcludedNoteSelected
            | Self::UnrequestedPoolSelected => ProposalRejectionKind::SelectionContractViolated,
            Self::UnsupportedAddress(_) => ProposalRejectionKind::RecipientAddressUnsupported,
            _ => ProposalRejectionKind::Other,
        }
    }
}

/// Input-source failures while building a proposed transaction carry no proposal kind.
impl ProposalFailure for SqliteClientError {
    fn rejection_kind(&self) -> ProposalRejectionKind {
        ProposalRejectionKind::Other
    }

    fn gap_limit_reached(&self) -> Option<StorageError> {
        gap_limit_reached(self)
    }
}

fn insufficient_funds(
    required: zcash_protocol::value::Zatoshis,
    available: zcash_protocol::value::Zatoshis,
) -> ProposalRejectionKind {
    ProposalRejectionKind::InsufficientFunds {
        required_zat: Zatoshis::from(required),
        available_zat: Zatoshis::from(available),
    }
}

fn change_rejection_kind<ChangeErrT, NoteRefT>(
    change: &zcash_client_backend::fees::ChangeError<ChangeErrT, NoteRefT>,
) -> ProposalRejectionKind {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "the error is non_exhaustive; variants without a typed kind are Other"
    )]
    match change {
        zcash_client_backend::fees::ChangeError::InsufficientFunds {
            available,
            required,
        } => insufficient_funds(*required, *available),
        _ => ProposalRejectionKind::Other,
    }
}

fn proposal_rejection_kind(
    proposal: &zcash_client_backend::proposal::ProposalError,
) -> ProposalRejectionKind {
    use zcash_client_backend::proposal::ProposalError;
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "the error is non_exhaustive; variants without a typed kind are Other"
    )]
    match proposal {
        ProposalError::InputsLocked(_) => ProposalRejectionKind::InputsLocked,
        ProposalError::TransactionTooLarge { .. } => ProposalRejectionKind::TransactionTooLarge,
        ProposalError::OrchardReceiverRequiresIronwood(_) => {
            ProposalRejectionKind::OrchardRecipientNeedsIronwood
        }
        ProposalError::ShieldedActionLimitExceeded(exceeded) => {
            shielded_limit_rejection_kind(exceeded)
        }
        ProposalError::OrchardPoolPayment(_) => ProposalRejectionKind::SelectionContractViolated,
        _ => ProposalRejectionKind::Other,
    }
}

/// Builds prepared-transaction records for each proposal step.
///
/// Reads each transaction's raw bytes from the wallet DB and pairs it with the transparent
/// outpoints the matching proposal step selected, so callers can record pending-broadcast
/// rows without re-parsing the raw transaction.
fn prepared_transactions_with_inputs<'a, FeeRuleT, NoteRefT>(
    db: &Db,
    txids: impl IntoIterator<Item = &'a zcash_protocol::TxId>,
    proposal: &zcash_client_backend::proposal::Proposal<FeeRuleT, NoteRefT>,
    context: &'static str,
) -> Result<Vec<crate::wallet::PreparedTransaction>, StorageError> {
    let steps = proposal.steps();
    let mut prepared = Vec::with_capacity(steps.len());
    for (step_index, tx_id) in txids.into_iter().enumerate() {
        let stored = zcash_client_backend::data_api::WalletRead::get_transaction(db, *tx_id)
            .map_err(|e| map_sqlite_error(&e))?
            .ok_or_else(|| StorageError::SqliteFailed {
                reason: format!("{context} tx {tx_id} not present in wallet store"),
                posture: FailurePosture::NotRetryable,
            })?;
        let mut raw_bytes = Vec::new();
        stored
            .write(&mut raw_bytes)
            .map_err(|err| StorageError::SqliteFailed {
                reason: format!("transaction serialize failed: {err}"),
                posture: FailurePosture::NotRetryable,
            })?;
        let tx_expiry_height = BlockHeight::from(u32::from(stored.expiry_height()));
        let step = steps.get(step_index);
        let transparent_inputs = step.map_or_default(|step| {
            step.transparent_inputs()
                .iter()
                .map(|utxo| {
                    let prevout = utxo.outpoint();
                    let outpoint = zally_core::OutPoint::new(
                        zally_core::TxId::from_bytes(*prevout.hash()),
                        prevout.n(),
                    );
                    let value_zat = Zatoshis::from(utxo.txout().value());
                    (outpoint, value_zat)
                })
                .collect::<Vec<_>>()
        });
        let transaction = crate::wallet::PreparedTransaction::new(
            zally_core::TxId::from_bytes(*tx_id.as_ref()),
            raw_bytes,
            transparent_inputs,
            tx_expiry_height,
        );
        // `create_proposed_transactions` stores each step's transaction with this fee.
        prepared.push(match step {
            Some(step) => transaction.with_fee_zat(Zatoshis::from(step.balance().fee_required())),
            None => transaction,
        });
    }
    Ok(prepared)
}

/// Decodes a wallet-side memo from optional raw bytes, mapping memo length errors into a
/// typed `StorageError`. Shared by all three propose-path entry points.
fn decode_memo_bytes(
    raw: Option<&[u8]>,
) -> Result<Option<zcash_protocol::memo::MemoBytes>, StorageError> {
    raw.map(zcash_protocol::memo::MemoBytes::from_bytes)
        .transpose()
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("memo too long: {err}"),
            posture: FailurePosture::NotRetryable,
        })
}

/// Translates a Zally `Zatoshis` into the upstream `zcash_protocol::value::Zatoshis`. Both
/// types enforce the same `MAX_MONEY` cap, so the conversion is total.
fn zally_to_upstream_zatoshis(zally: Zatoshis) -> UpstreamZatoshis {
    UpstreamZatoshis::const_from_u64(zally.as_u64())
}

/// Derives a Sapling/Orchard/Transparent unified spending key from the operator seed.
/// Hoisted out of every spend method that needs it.
fn derive_unified_spending_key(
    params: &NetworkParameters,
    seed_bytes: &SecretVec<u8>,
) -> Result<zcash_keys::keys::UnifiedSpendingKey, StorageError> {
    zcash_keys::keys::UnifiedSpendingKey::from_seed(
        params,
        seed_bytes.expose_secret(),
        zip32::AccountId::ZERO,
    )
    .map_err(|err| StorageError::KeyDerivationFailed {
        reason: format!("ZIP-32 derivation failed: {err}"),
    })
}

fn clamp_unsigned_to_i64(unsigned: u64) -> i64 {
    i64::try_from(unsigned).unwrap_or(i64::MAX)
}

/// Translates an upstream `zcash_protocol::value::Zatoshis` into Zally's `Zatoshis` newtype.
///
/// Both types carry a `MAX_MONEY`-bounded non-negative zatoshi count, so the conversion is
/// total: `try_from` cannot fail because the upstream value's invariant already enforces
/// the same cap Zally requires.
fn upstream_to_zally_zatoshis(upstream: UpstreamZatoshis) -> Zatoshis {
    Zatoshis::try_from(u64::from(upstream)).unwrap_or_else(|_| Zatoshis::zero())
}

/// Decodes a sqlite signed-integer zatoshi column into a typed `Zatoshis`, failing closed
/// on a negative or above-`MAX_MONEY` value.
fn decode_row_zatoshis(stored: i64, column: &'static str) -> Result<Zatoshis, StorageError> {
    let positive = u64::try_from(stored).map_err(|_| StorageError::RowValueOutOfRange {
        column,
        raw: stored.to_string(),
    })?;
    Zatoshis::try_from(positive).map_err(|_| StorageError::RowValueOutOfRange {
        column,
        raw: positive.to_string(),
    })
}

fn shielded_note_rows(
    received: &zcash_client_backend::data_api::ReceivedNotes<zcash_client_sqlite::ReceivedNoteId>,
) -> Result<Vec<crate::wallet::UnspentShieldedNoteRow>, StorageError> {
    let mut rows = Vec::new();
    for note in received.sapling() {
        let Some(mined_height) = note.mined_height() else {
            continue;
        };
        let value_zat = Zatoshis::try_from(note.note().value().inner()).map_err(|_| {
            StorageError::RowValueOutOfRange {
                column: "sapling_received_notes.value",
                raw: note.note().value().inner().to_string(),
            }
        })?;
        rows.push(crate::wallet::UnspentShieldedNoteRow {
            protocol: zcash_protocol::ShieldedPool::Sapling,
            value_zat,
            tx_id: zally_core::TxId::from_bytes(*note.txid().as_ref()),
            output_index: u32::from(note.output_index()),
            mined_height: BlockHeight::from(u32::from(mined_height)),
        });
    }
    for note in received.orchard() {
        let Some(mined_height) = note.mined_height() else {
            continue;
        };
        let value_zat = Zatoshis::try_from(note.note().value().inner()).map_err(|_| {
            StorageError::RowValueOutOfRange {
                column: "orchard_received_notes.value",
                raw: note.note().value().inner().to_string(),
            }
        })?;
        rows.push(crate::wallet::UnspentShieldedNoteRow {
            protocol: zcash_protocol::ShieldedPool::Orchard,
            value_zat,
            tx_id: zally_core::TxId::from_bytes(*note.txid().as_ref()),
            output_index: u32::from(note.output_index()),
            mined_height: BlockHeight::from(u32::from(mined_height)),
        });
    }
    for note in received.ironwood() {
        let Some(mined_height) = note.mined_height() else {
            continue;
        };
        let value_zat = Zatoshis::try_from(note.note().value().inner()).map_err(|_| {
            StorageError::RowValueOutOfRange {
                column: "ironwood_received_notes.value",
                raw: note.note().value().inner().to_string(),
            }
        })?;
        rows.push(crate::wallet::UnspentShieldedNoteRow {
            protocol: zcash_protocol::ShieldedPool::Ironwood,
            value_zat,
            tx_id: zally_core::TxId::from_bytes(*note.txid().as_ref()),
            output_index: u32::from(note.output_index()),
            mined_height: BlockHeight::from(u32::from(mined_height)),
        });
    }
    Ok(rows)
}

struct SpendableShieldedValueByPool {
    sapling: Zatoshis,
    orchard: Zatoshis,
    ironwood: Zatoshis,
}

fn spendable_shielded_value_by_pool(
    notes: &[crate::wallet::UnspentShieldedNoteRow],
) -> SpendableShieldedValueByPool {
    let mut sapling = 0_u64;
    let mut orchard = 0_u64;
    let mut ironwood = 0_u64;
    for note in notes {
        let destination = match note.protocol {
            zcash_protocol::ShieldedPool::Sapling => &mut sapling,
            zcash_protocol::ShieldedPool::Orchard => &mut orchard,
            zcash_protocol::ShieldedPool::Ironwood => &mut ironwood,
        };
        *destination = destination.saturating_add(note.value_zat.as_u64());
    }
    SpendableShieldedValueByPool {
        sapling: Zatoshis::try_from(sapling).unwrap_or(Zatoshis::zero()),
        orchard: Zatoshis::try_from(orchard).unwrap_or(Zatoshis::zero()),
        ironwood: Zatoshis::try_from(ironwood).unwrap_or(Zatoshis::zero()),
    }
}

/// Reads the visible/settled pair from `ext_zally_chain_tips` through `ledger`.
fn find_chain_tips_on(conn: &rusqlite::Connection) -> Result<Option<ChainTips>, StorageError> {
    let outcome = conn
        .query_row(
            "SELECT visible_tip_height, settled_tip_height \
             FROM ext_zally_chain_tips WHERE id = 0",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("ext_zally_chain_tips pair lookup failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
    outcome
        .map(|(visible_raw, settled_raw)| {
            let visible_tip = u32::try_from(visible_raw)
                .map(BlockHeight::from)
                .map_err(|_| StorageError::SqliteFailed {
                    reason: format!(
                        "ext_zally_chain_tips.visible_tip_height out of u32: {visible_raw}"
                    ),
                    posture: FailurePosture::NotRetryable,
                })?;
            let settled_tip = u32::try_from(settled_raw)
                .map(BlockHeight::from)
                .map_err(|_| StorageError::SqliteFailed {
                    reason: format!(
                        "ext_zally_chain_tips.settled_tip_height out of u32: {settled_raw}"
                    ),
                    posture: FailurePosture::NotRetryable,
                })?;
            if settled_tip > visible_tip {
                return Err(StorageError::InvalidChainTips {
                    visible_tip,
                    settled_tip,
                });
            }
            Ok(ChainTips {
                visible: visible_tip,
                settled: settled_tip,
            })
        })
        .transpose()
}

/// Mined transactions of one account at or below a height, newest first.
///
/// Reads upstream `v_transactions`, which nets every received and spent output the wallet
/// knows per account and transaction.
const TRANSACTION_HISTORY_SQL: &str = "\
    SELECT txid, mined_height, account_balance_delta, fee_paid \
    FROM v_transactions \
    WHERE account_uuid = :account_uuid \
      AND mined_height IS NOT NULL \
      AND mined_height <= :through_height \
      AND (:after_height IS NULL \
           OR mined_height < :after_height \
           OR (mined_height = :after_height AND txid < :after_txid)) \
    ORDER BY mined_height DESC, txid DESC \
    LIMIT :row_limit";

fn query_transaction_history_rows(
    ledger: &rusqlite::Connection,
    (network, account_uuid): (Network, AccountUuid),
    through_height: BlockHeight,
    after: Option<TransactionHistoryPosition>,
    row_limit: u32,
) -> Result<Vec<TransactionHistoryEntry>, StorageError> {
    let query_failed = |err: rusqlite::Error| StorageError::SqliteFailed {
        reason: format!("transaction history query failed: {err}"),
        posture: sqlite_failure_posture(&err),
    };
    let mut stmt = ledger
        .prepare(TRANSACTION_HISTORY_SQL)
        .map_err(query_failed)?;
    let mapped = stmt
        .query_map(
            rusqlite::named_params! {
                ":account_uuid": account_uuid.expose_uuid().as_bytes().as_slice(),
                ":through_height": i64::from(through_height.as_u32()),
                ":after_height": after.map(|position| i64::from(position.mined_height.as_u32())),
                ":after_txid": after.map(|position| position.tx_id.as_bytes().to_vec()),
                ":row_limit": i64::from(row_limit),
            },
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            },
        )
        .map_err(query_failed)?;
    let mut rows = Vec::new();
    for mapped_row in mapped {
        let (txid_bytes, mined_height_raw, delta_zat, fee_raw) =
            mapped_row.map_err(query_failed)?;
        let tx_id = decode_txid_bytes(txid_bytes, "v_transactions.txid")?;
        let mined_height = u32::try_from(mined_height_raw)
            .map(BlockHeight::from)
            .map_err(|_| StorageError::RowValueOutOfRange {
                column: "v_transactions.mined_height",
                raw: mined_height_raw.to_string(),
            })?;
        let fee_zat = fee_raw
            .map(|fee| decode_row_zatoshis(fee, "v_transactions.fee_paid"))
            .transpose()?;
        rows.push(TransactionHistoryEntry::new(
            network,
            tx_id,
            mined_height,
            delta_zat,
            fee_zat,
        ));
    }
    Ok(rows)
}

/// Reads the visible tip from `ext_zally_chain_tips` through `ledger` and decodes it into a typed
/// `BlockHeight`. Returns `Ok(None)` when the wallet has never recorded an observed tip.
fn find_visible_tip_on(ledger: &rusqlite::Connection) -> Result<Option<BlockHeight>, StorageError> {
    let raw = ledger
        .query_row(
            "SELECT visible_tip_height FROM ext_zally_chain_tips WHERE id = 0",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("ext_zally_chain_tips visible-tip lookup failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
    raw.map(|tip_i64| {
        u32::try_from(tip_i64).map(BlockHeight::from).map_err(|_| {
            StorageError::RowValueOutOfRange {
                column: "ext_zally_chain_tips.visible_tip_height",
                raw: tip_i64.to_string(),
            }
        })
    })
    .transpose()
}

fn decode_txid_bytes(bytes: Vec<u8>, label: &'static str) -> Result<TxId, StorageError> {
    let array: [u8; 32] = bytes
        .try_into()
        .map_err(|raw: Vec<u8>| StorageError::SqliteFailed {
            reason: format!("{label} had wrong byte length: {}", raw.len()),
            posture: FailurePosture::NotRetryable,
        })?;
    Ok(TxId::from_bytes(array))
}

/// Decodes the big-endian diversifier-index blob stored on the addresses table.
///
/// Mirrors `zcash_client_sqlite::wallet::encoding::decode_diversifier_index_be`, which is
/// crate-private upstream. The blob is 11 bytes, stored big-endian for index ordering;
/// `DiversifierIndex` itself is little-endian internally.
fn decode_diversifier_index_be(
    di_be_bytes: Vec<u8>,
) -> Result<zip32::DiversifierIndex, StorageError> {
    let mut di_be: [u8; 11] =
        di_be_bytes
            .try_into()
            .map_err(|raw: Vec<u8>| StorageError::SqliteFailed {
                reason: format!(
                    "addresses.diversifier_index_be had wrong byte length: {}",
                    raw.len()
                ),
                posture: FailurePosture::NotRetryable,
            })?;
    di_be.reverse();
    Ok(zip32::DiversifierIndex::from(di_be))
}

/// Fails with [`StorageError::ScanFrontierReceded`] unless the wallet's fully scanned height is
/// still at or above `min_scanned_height`. `None` checks nothing.
fn ensure_scan_frontier_at_least(
    db: &Db,
    min_scanned_height: Option<BlockHeight>,
) -> Result<(), StorageError> {
    let Some(min_scanned_height) = min_scanned_height else {
        return Ok(());
    };
    let scanned_height = db
        .get_wallet_summary(ConfirmationsPolicy::default())
        .map_err(|e| map_sqlite_error(&e))?
        .map(|summary| BlockHeight::from(u32::from(summary.fully_scanned_height())));
    if scanned_height.is_none_or(|height| height < min_scanned_height) {
        return Err(StorageError::ScanFrontierReceded {
            min_scanned_height,
            observed: scanned_height,
        });
    }
    Ok(())
}

/// Records `utxos`, then relocks the pending PCZT inputs among them within the same actor
/// step, so no proposal can select a rediscovered input in between.
fn put_transparent_utxo_rows(
    db: &mut Db,
    ledger: &rusqlite::Connection,
    utxos: Vec<crate::wallet::TransparentUtxoRow>,
) -> Result<u64, StorageError> {
    let recorded_count = db.transactionally(|wdb| {
        let mut recorded_count = 0_u64;
        for utxo in utxos {
            let output = transparent_utxo_row_to_output(utxo)?;
            wdb.put_received_transparent_utxo(&output)
                .map_err(|e| map_sqlite_error(&e))?;
            recorded_count = recorded_count.saturating_add(1);
        }
        Ok::<_, StorageError>(recorded_count)
    })?;
    if recorded_count > 0 {
        restore_pending_pczt_locks(db, ledger)?;
    }
    Ok(recorded_count)
}

/// Retirement candidates: outputs recorded at script `?1`, mined at or below `?2`.
///
/// No transaction mined or unexpired at the next block (`?3`) spends a candidate or any other
/// output of its producing transaction, and that transaction carries nothing else of the
/// wallet's: no shielded note it received, no spend of its funds, and no transparent output
/// at another script.
const UNREPORTED_TRANSPARENT_UTXO_CANDIDATES_SQL: &str = "\
    SELECT t.id_tx, t.txid, tro.output_index \
    FROM transparent_received_outputs tro \
    JOIN transactions t ON t.id_tx = tro.transaction_id \
    WHERE tro.script = ?1 \
      AND t.mined_height <= ?2 \
      AND NOT EXISTS ( \
          SELECT 1 FROM transparent_received_outputs sibling \
          JOIN transparent_received_output_spends spend \
            ON spend.transparent_received_output_id = sibling.id \
          JOIN transactions spending ON spending.id_tx = spend.transaction_id \
          WHERE sibling.transaction_id = t.id_tx \
            AND (spending.mined_height IS NOT NULL \
                 OR spending.expiry_height IS NULL \
                 OR spending.expiry_height = 0 \
                 OR spending.expiry_height >= ?3)) \
      AND NOT EXISTS (SELECT 1 FROM sapling_received_notes WHERE transaction_id = t.id_tx) \
      AND NOT EXISTS (SELECT 1 FROM orchard_received_notes WHERE transaction_id = t.id_tx) \
      AND NOT EXISTS (SELECT 1 FROM ironwood_received_notes WHERE transaction_id = t.id_tx) \
      AND NOT EXISTS (SELECT 1 FROM sapling_received_note_spends WHERE transaction_id = t.id_tx) \
      AND NOT EXISTS (SELECT 1 FROM orchard_received_note_spends WHERE transaction_id = t.id_tx) \
      AND NOT EXISTS (SELECT 1 FROM ironwood_received_note_spends WHERE transaction_id = t.id_tx) \
      AND NOT EXISTS ( \
          SELECT 1 FROM transparent_received_output_spends WHERE transaction_id = t.id_tx) \
      AND NOT EXISTS ( \
          SELECT 1 FROM transparent_received_outputs sibling \
          WHERE sibling.transaction_id = t.id_tx AND sibling.script != ?1)";

/// Un-mines one transaction.
///
/// This is the statement `zcash_client_sqlite`'s `truncate_to_height` runs for every
/// transaction above the truncation height. That crate has no call that un-mines a single
/// transaction at or below the wallet's scanned height.
const UNMINE_TRANSPARENT_RECEIVE_SQL: &str = "\
    UPDATE transactions \
    SET block = NULL, mined_height = NULL, tx_index = NULL, confirmed_unmined_at_height = NULL \
    WHERE id_tx = ?1";

const CLEAR_OBSERVED_UNSPENT_HEIGHT_SQL: &str = "\
    UPDATE transparent_received_outputs SET max_observed_unspent_height = NULL \
    WHERE transaction_id = ?1";

/// Un-mines the producing transaction of every candidate output at `script_pub_key_bytes` that
/// the receiver's unspent set omits, in one transaction, and returns the retired outpoints.
///
/// A candidate whose producing transaction the set still names is kept: the set proves that
/// transaction is in the chain.
fn retire_unreported_transparent_utxos(
    ledger: &rusqlite::Connection,
    script_pub_key_bytes: &[u8],
    observed_at_height: BlockHeight,
    next_block_height: BlockHeight,
    reported_tx_ids: &HashSet<TxId>,
) -> Result<Vec<OutPoint>, StorageError> {
    let retirement_failed = |err: rusqlite::Error| StorageError::SqliteFailed {
        reason: format!("retiring unreported transparent UTXOs failed: {err}"),
        posture: FailurePosture::NotRetryable,
    };
    let transaction = ledger.unchecked_transaction().map_err(retirement_failed)?;
    let candidates = {
        let mut statement = transaction
            .prepare(UNREPORTED_TRANSPARENT_UTXO_CANDIDATES_SQL)
            .map_err(retirement_failed)?;
        let rows = statement
            .query_map(
                rusqlite::params![
                    script_pub_key_bytes,
                    observed_at_height.as_u32(),
                    next_block_height.as_u32()
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, u32>(2)?,
                    ))
                },
            )
            .map_err(retirement_failed)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(retirement_failed)?
    };
    let mut unmined_transactions = HashSet::new();
    let mut retired_outpoints = Vec::new();
    for (transaction_row_id, tx_id_bytes, output_index) in candidates {
        let tx_id_bytes: [u8; 32] =
            tx_id_bytes
                .try_into()
                .map_err(|_| StorageError::SqliteFailed {
                    reason: "transactions.txid is not 32 bytes".to_owned(),
                    posture: FailurePosture::NotRetryable,
                })?;
        let tx_id = TxId::from_bytes(tx_id_bytes);
        if reported_tx_ids.contains(&tx_id) {
            continue;
        }
        if unmined_transactions.insert(transaction_row_id) {
            transaction
                .execute(UNMINE_TRANSPARENT_RECEIVE_SQL, [transaction_row_id])
                .map_err(retirement_failed)?;
            transaction
                .execute(CLEAR_OBSERVED_UNSPENT_HEIGHT_SQL, [transaction_row_id])
                .map_err(retirement_failed)?;
        }
        retired_outpoints.push(OutPoint::new(tx_id, output_index));
    }
    transaction.commit().map_err(retirement_failed)?;
    Ok(retired_outpoints)
}

/// A scan request converted to upstream types, ready to run on the wallet-db actor.
struct PreparedScan {
    params: NetworkParameters,
    from_height: zcash_protocol::consensus::BlockHeight,
    from_state: ChainState,
    source: InMemoryBlockSource,
    limit: usize,
}

impl PreparedScan {
    fn new(request: crate::wallet::ScanRequest, network: Network) -> Result<Self, StorageError> {
        if request
            .from_state
            .height
            .as_u32()
            .checked_add(1)
            .is_none_or(|expected_from| expected_from != request.from_height.as_u32())
        {
            return Err(StorageError::ScanArtifactInvalid {
                field: "scan_request.from_state.height",
                reason: format!(
                    "tree-state height {} must immediately precede scan height {}",
                    request.from_state.height, request.from_height
                ),
            });
        }
        let limit = request.blocks.len().max(1);
        let blocks = request
            .blocks
            .into_iter()
            .map(compact_block_to_upstream)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            params: network.to_parameters(),
            from_height: request.from_height.into(),
            from_state: tree_state_to_upstream(request.from_state, network)?,
            source: InMemoryBlockSource { blocks },
            limit,
        })
    }

    fn run(
        self,
        db: &mut Db,
        ledger: &rusqlite::Connection,
    ) -> Result<crate::wallet::ScanResult, StorageError> {
        let scanned = db.transactionally(|wdb| self.run_in_transaction(wdb))?;
        restore_pending_pczt_locks(db, ledger)?;
        Ok(scanned)
    }

    /// The scanner snapshots the transparent receivers at the start of a pass. Repeat
    /// only when the expanded window includes another recipient paid in these blocks.
    /// Each repeat therefore covers at least one previously unknown recipient.
    fn run_in_transaction<DbT>(
        self,
        wdb: &mut DbT,
    ) -> Result<crate::wallet::ScanResult, StorageError>
    where
        DbT: WalletWrite + WalletRead<Error = SqliteClientError, AccountId = AccountUuid>,
    {
        let mut known_receivers = self
            .source
            .has_transparent_outputs()
            .then(|| list_transparent_receiver_addresses(wdb))
            .transpose()?;
        let mut batch_recipients = None;
        let summary = loop {
            let summary = zcash_client_backend::data_api::chain::scan_cached_blocks(
                &self.params,
                &self.source,
                wdb,
                self.from_height,
                &self.from_state,
                self.limit,
            )
            .map_err(|err| map_scan_error(&err))?;
            let Some(known) = known_receivers.as_mut() else {
                break summary;
            };
            let receivers = list_transparent_receiver_addresses(wdb)?;
            let has_another_recipient = receivers.difference(known).any(|receiver| {
                batch_recipients
                    .get_or_insert_with(|| self.source.list_transparent_recipients())
                    .contains(receiver)
            });
            if !has_another_recipient {
                break summary;
            }
            known.extend(receivers);
        };
        let range = summary.scanned_range();
        let end = u32::from(range.end);
        Ok(crate::wallet::ScanResult {
            scanned_to_height: BlockHeight::from(end.saturating_sub(1)),
            block_count: u64::from(end.saturating_sub(u32::from(range.start))),
        })
    }
}

fn list_transparent_receiver_addresses(
    wallet: &impl WalletRead<Error = SqliteClientError>,
) -> Result<HashSet<TransparentAddress>, StorageError> {
    wallet
        .get_transparent_receiver_accounts()
        .map(|receivers| {
            receivers
                .into_keys()
                .filter_map(|receiver| receiver.legacy().copied())
                .collect()
        })
        .map_err(|err| map_sqlite_error(&err))
}

/// A prepared scan whose result the wallet keeps only if it ends at a caller-verified tree
/// state.
struct StateCheckedScan {
    scan: PreparedScan,
    expected: ChainState,
}

impl StateCheckedScan {
    fn new(
        request: crate::wallet::ScanRequest,
        expected: TreeStateArtifact,
        network: Network,
    ) -> Result<Self, StorageError> {
        check_blocks_span_states(&request, &expected)?;
        Ok(Self {
            expected: tree_state_to_upstream(expected, network)?,
            scan: PreparedScan::new(request, network)?,
        })
    }

    /// Scans into `db`, then checks the block and note commitment tree roots the wallet holds
    /// at the expected height. Runs inside one storage transaction, so a failed check
    /// discards the scan.
    fn run<DbT>(self, db: &mut DbT) -> Result<crate::wallet::ScanResult, StorageError>
    where
        DbT: WalletWrite
            + WalletRead<Error = SqliteClientError, AccountId = AccountUuid>
            + WalletCommitmentTrees,
        <DbT as WalletCommitmentTrees>::Error: std::fmt::Display,
    {
        let start = u32::from(self.scan.from_height);
        let scanned = self.scan.run_in_transaction(db)?;
        let height = self.expected.block_height();
        let end = BlockHeight::from(u32::from(height));
        if scanned.scanned_to_height != end
            || scanned.block_count != u64::from(end.as_u32().saturating_sub(start)) + 1
        {
            return Err(StorageError::ScanStateMismatch {
                height: end,
                field: "expected.height",
                reason: format!("scan did not cover the full range {start} through {end}"),
            });
        }
        let expected_hash = self.expected.block_hash();
        let metadata = db
            .block_metadata(height)
            .map_err(|err| map_sqlite_error(&err))?
            .filter(|metadata| metadata.block_hash() == expected_hash)
            .ok_or_else(|| StorageError::ScanStateMismatch {
                height: end,
                field: "expected.block_hash",
                reason: format!("the wallet holds no block {expected_hash} at height {height}"),
            })?;
        check_tree_sizes(&metadata, &self.expected)?;
        let wallet_roots = scanned_roots(db, RootAt::ScannedBlock(&metadata))?;
        check_roots_match_state(wallet_roots, &self.expected)?;
        Ok(scanned)
    }
}

/// Checks that `request.blocks` runs from the block after `request.from_state` to the block
/// `expected` describes.
fn check_blocks_span_states(
    request: &crate::wallet::ScanRequest,
    expected: &TreeStateArtifact,
) -> Result<(), StorageError> {
    let Some(last) = request.blocks.last() else {
        return Err(StorageError::ScanArtifactInvalid {
            field: "scan_request.blocks",
            reason: "a scan checked against a tree state needs at least one block".to_owned(),
        });
    };
    let mut next = Some(request.from_height.as_u32());
    let mut parent = request.from_state.block_hash;
    for block in &request.blocks {
        if next != Some(block.height.as_u32()) {
            return Err(StorageError::ScanArtifactInvalid {
                field: "scan_request.blocks.height",
                reason: format!(
                    "height {} breaks the contiguous range starting at {}",
                    block.height, request.from_height
                ),
            });
        }
        if block.previous_block_hash != parent {
            return Err(StorageError::ScanArtifactInvalid {
                field: "scan_request.blocks.previous_block_hash",
                reason: format!("block {} does not extend its predecessor", block.height),
            });
        }
        next = block.height.as_u32().checked_add(1);
        parent = block.block_hash;
    }
    let mismatch = if last.height != expected.height {
        Some((
            "expected.height",
            format!(
                "last block height {} differs from expected height {}",
                last.height, expected.height
            ),
        ))
    } else if last.block_hash != expected.block_hash {
        Some((
            "expected.block_hash",
            format!(
                "last block {} is not the expected block {}",
                last.block_hash.to_rpc_hex(),
                expected.block_hash.to_rpc_hex()
            ),
        ))
    } else if last.block_time_seconds != expected.block_time_seconds {
        Some((
            "expected.block_time_seconds",
            format!(
                "last block time {} differs from expected time {}",
                last.block_time_seconds, expected.block_time_seconds
            ),
        ))
    } else {
        None
    };
    mismatch.map_or(Ok(()), |(field, reason)| {
        Err(StorageError::ScanStateMismatch {
            height: expected.height,
            field,
            reason,
        })
    })
}

// Empty leaves can extend a frontier without changing its root. Compare the
// stored positions before using them to read the wallet's tree prefixes.
fn check_tree_sizes(block: &BlockMetadata, expected: &ChainState) -> Result<(), StorageError> {
    for (field, stored, expected_size) in [
        (
            "expected.sapling_final_state_bytes",
            block.sapling_tree_size(),
            expected.final_sapling_tree().tree_size(),
        ),
        (
            "expected.orchard_final_state_bytes",
            block.orchard_tree_size(),
            expected.final_orchard_tree().tree_size(),
        ),
        (
            "expected.ironwood_final_state_bytes",
            block.ironwood_tree_size(),
            expected.final_ironwood_tree().tree_size(),
        ),
    ] {
        let stored_size = u64::from(stored.unwrap_or_default());
        if stored_size != expected_size {
            return Err(StorageError::ScanStateMismatch {
                height: BlockHeight::from(u32::from(expected.block_height())),
                field,
                reason: format!(
                    "scanned tree size {stored_size} differs from frontier size {expected_size}"
                ),
            });
        }
    }
    Ok(())
}

/// Checks each pool's wallet root at the expected height against the root of the expected
/// final frontier. An empty frontier requires a pool with no note commitments.
fn check_roots_match_state(
    wallet_roots: crate::wallet::CommitmentTreeRoots,
    expected: &ChainState,
) -> Result<(), StorageError> {
    let height = expected.block_height();
    let pools = [
        (
            "Sapling",
            "expected.sapling_final_state_bytes",
            wallet_roots.sapling,
            frontier_root(expected.final_sapling_tree()).map(|node| node.to_bytes()),
        ),
        (
            "Orchard",
            "expected.orchard_final_state_bytes",
            wallet_roots.orchard,
            frontier_root(expected.final_orchard_tree()).map(|node| node.to_bytes()),
        ),
        (
            "Ironwood",
            "expected.ironwood_final_state_bytes",
            wallet_roots.ironwood,
            frontier_root(expected.final_ironwood_tree()).map(|node| node.to_bytes()),
        ),
    ];
    for (pool, field, wallet_root, expected_root) in pools {
        let reason = match (wallet_root, expected_root) {
            (Some(wallet_root), Some(expected_root)) if wallet_root != expected_root => format!(
                "wallet {pool} root {} at height {height} differs from expected root {}",
                hex::encode(wallet_root),
                hex::encode(expected_root)
            ),
            (None, Some(_)) => format!(
                "wallet holds no {pool} tree root at height {height}, but the expected {pool} \
                 tree is not empty"
            ),
            (Some(_), None) => format!(
                "wallet holds {pool} note commitments at height {height}, but the expected \
                 {pool} tree is empty"
            ),
            (Some(_), Some(_)) | (None, None) => continue,
        };
        return Err(StorageError::ScanStateMismatch {
            height: BlockHeight::from(u32::from(height)),
            field,
            reason,
        });
    }
    Ok(())
}

/// Returns the frontier's root, or `None` for a frontier with no leaves.
fn frontier_root<H, const DEPTH: u8>(
    frontier: &incrementalmerkletree::frontier::Frontier<H, DEPTH>,
) -> Option<H>
where
    H: incrementalmerkletree::Hashable + Clone,
{
    frontier.value().map(|_| frontier.root())
}

fn update_upstream_chain_tip(db: &mut Db, tip_height: BlockHeight) -> Result<(), StorageError> {
    let target = zcash_protocol::consensus::BlockHeight::from(tip_height.as_u32());
    zcash_client_backend::data_api::WalletWrite::update_chain_tip(db, target).map_err(|err| {
        StorageError::SqliteFailed {
            reason: format!("update_chain_tip failed: {err}"),
            posture: FailurePosture::NotRetryable,
        }
    })
}

const fn validate_chain_tips(chain_tips: ChainTips) -> Result<(), StorageError> {
    if chain_tips.settled.as_u32() > chain_tips.visible.as_u32() {
        return Err(StorageError::InvalidChainTips {
            visible_tip: chain_tips.visible,
            settled_tip: chain_tips.settled,
        });
    }
    Ok(())
}

fn upsert_chain_tips(
    conn: &rusqlite::Connection,
    chain_tips: ChainTips,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO ext_zally_chain_tips \
             (id, visible_tip_height, settled_tip_height) VALUES (0, ?1, ?2) \
         ON CONFLICT(id) DO UPDATE SET \
             visible_tip_height = excluded.visible_tip_height, \
             settled_tip_height = excluded.settled_tip_height",
        [
            i64::from(chain_tips.visible.as_u32()),
            i64::from(chain_tips.settled.as_u32()),
        ],
    )
    .map_err(|err| StorageError::SqliteFailed {
        reason: format!("ext_zally_chain_tips upsert failed: {err}"),
        posture: FailurePosture::NotRetryable,
    })?;
    Ok(())
}

fn transparent_utxo_row_to_output(
    row: crate::wallet::TransparentUtxoRow,
) -> Result<WalletTransparentOutput<AccountUuid>, StorageError> {
    let outpoint = UpstreamOutPoint::new(*row.tx_id.as_bytes(), row.output_index);
    let txout = TxOut::new(
        zally_to_upstream_zatoshis(row.value_zat),
        Script(zcash_script::script::Code(row.script_pub_key_bytes)),
    );
    let mined_height = zcash_protocol::consensus::BlockHeight::from(row.mined_height.as_u32());
    WalletTransparentOutput::from_parts(outpoint, txout, Some(mined_height), None, None, None)
        .ok_or(StorageError::TransparentOutputNotRecognized {
            tx_id: row.tx_id,
            output_index: row.output_index,
        })
}

fn map_sqlite_error<E: std::fmt::Display>(err: &E) -> StorageError {
    let reason = err.to_string();
    let lc = reason.to_lowercase();
    if lc.contains("already") || lc.contains("collide") || lc.contains("conflict") {
        return StorageError::AccountAlreadyExists;
    }
    let posture = if lc.contains("locked") || lc.contains("busy") {
        FailurePosture::Retryable
    } else {
        FailurePosture::NotRetryable
    };
    StorageError::SqliteFailed { reason, posture }
}

impl From<rusqlite::Error> for StorageError {
    fn from(err: rusqlite::Error) -> Self {
        map_sqlite_error(&err)
    }
}

fn map_derivation_error(err: &KeyDerivationError) -> StorageError {
    StorageError::KeyDerivationFailed {
        reason: err.to_string(),
    }
}

/// Tag bytes for `ShieldedPool` in the `locked_notes` blob. Stable across releases;
/// changing them requires a migration step.
const LOCKED_NOTE_TAG_SAPLING: u8 = 0;
const LOCKED_NOTE_TAG_ORCHARD: u8 = 1;
const LOCKED_NOTE_TAG_IRONWOOD: u8 = 2;

/// Byte size of one encoded reserved note (tag + value + `tx_id` + `output_index`).
const LOCKED_NOTE_RECORD_BYTES: usize = 1 + 8 + 32 + 4;

/// Encodes a list of [`HeldNote`] values into the compact byte layout
/// stored in `ext_zally_holds.locked_notes`.
///
/// Layout: `u32` BE note count, then per-note records of fixed size
/// `[u8 protocol_tag][u64_be value_zat][32 bytes tx_id][u32_be output_index]`.
fn encode_locked_notes(notes: &[crate::HeldNote]) -> Vec<u8> {
    let count = u32::try_from(notes.len()).unwrap_or(u32::MAX);
    let mut blob = Vec::with_capacity(
        4_usize.saturating_add(notes.len().saturating_mul(LOCKED_NOTE_RECORD_BYTES)),
    );
    blob.extend_from_slice(&count.to_be_bytes());
    for note in notes {
        let tag = match note.protocol {
            ShieldedPool::Sapling => LOCKED_NOTE_TAG_SAPLING,
            ShieldedPool::Orchard => LOCKED_NOTE_TAG_ORCHARD,
            ShieldedPool::Ironwood => LOCKED_NOTE_TAG_IRONWOOD,
        };
        blob.push(tag);
        blob.extend_from_slice(&note.value_zat.as_u64().to_be_bytes());
        blob.extend_from_slice(note.tx_id.as_bytes());
        blob.extend_from_slice(&note.output_index.to_be_bytes());
    }
    blob
}

/// Reverses [`encode_locked_notes`].
fn decode_locked_notes(blob: &[u8]) -> Result<Vec<crate::HeldNote>, StorageError> {
    if blob.len() < 4 {
        return Err(StorageError::RowValueOutOfRange {
            column: "ext_zally_holds.locked_notes",
            raw: format!("blob length {} below 4-byte header", blob.len()),
        });
    }
    let header_bytes: [u8; 4] =
        blob[0..4]
            .try_into()
            .map_err(|_| StorageError::RowValueOutOfRange {
                column: "ext_zally_holds.locked_notes",
                raw: "could not read count header".to_owned(),
            })?;
    let count = u32::from_be_bytes(header_bytes);
    let expected_bytes =
        4_usize.saturating_add((count as usize).saturating_mul(LOCKED_NOTE_RECORD_BYTES));
    if blob.len() != expected_bytes {
        return Err(StorageError::RowValueOutOfRange {
            column: "ext_zally_holds.locked_notes",
            raw: format!(
                "blob length {} does not match header count {count} (expected {expected_bytes})",
                blob.len()
            ),
        });
    }
    let mut notes = Vec::with_capacity(count as usize);
    let mut cursor = 4;
    for _ in 0..count {
        let record = &blob[cursor..cursor + LOCKED_NOTE_RECORD_BYTES];
        let tag = record[0];
        let protocol = match tag {
            LOCKED_NOTE_TAG_SAPLING => ShieldedPool::Sapling,
            LOCKED_NOTE_TAG_ORCHARD => ShieldedPool::Orchard,
            LOCKED_NOTE_TAG_IRONWOOD => ShieldedPool::Ironwood,
            other => {
                return Err(StorageError::RowValueOutOfRange {
                    column: "ext_zally_holds.locked_notes (protocol tag)",
                    raw: other.to_string(),
                });
            }
        };
        let value_bytes: [u8; 8] =
            record[1..9]
                .try_into()
                .map_err(|_| StorageError::RowValueOutOfRange {
                    column: "ext_zally_holds.locked_notes (value_zat)",
                    raw: "could not read value bytes".to_owned(),
                })?;
        let value_u64 = u64::from_be_bytes(value_bytes);
        let value_zat =
            Zatoshis::try_from(value_u64).map_err(|_| StorageError::RowValueOutOfRange {
                column: "ext_zally_holds.locked_notes (value_zat)",
                raw: value_u64.to_string(),
            })?;
        let tx_id_bytes: [u8; 32] =
            record[9..41]
                .try_into()
                .map_err(|_| StorageError::RowValueOutOfRange {
                    column: "ext_zally_holds.locked_notes (tx_id)",
                    raw: "could not read 32-byte tx_id".to_owned(),
                })?;
        let output_index_bytes: [u8; 4] =
            record[41..45]
                .try_into()
                .map_err(|_| StorageError::RowValueOutOfRange {
                    column: "ext_zally_holds.locked_notes (output_index)",
                    raw: "could not read output_index bytes".to_owned(),
                })?;
        let output_index = u32::from_be_bytes(output_index_bytes);
        notes.push(crate::HeldNote {
            protocol,
            value_zat,
            tx_id: TxId::from_bytes(tx_id_bytes),
            output_index,
        });
        cursor += LOCKED_NOTE_RECORD_BYTES;
    }
    Ok(notes)
}

fn select_spendable_shielded_notes(
    db: &Db,
    network: Network,
    account_id: AccountId,
    target_height: BlockHeight,
) -> Result<Vec<crate::wallet::UnspentShieldedNoteRow>, StorageError> {
    let account_uuid = resolve_account_uuid(db, network, account_id)?;
    let target_height = zcash_client_backend::data_api::wallet::TargetHeight::from(
        zcash_protocol::consensus::BlockHeight::from(target_height.as_u32()),
    );
    let received = zcash_client_backend::data_api::InputSource::select_spendable_notes(
        db,
        account_uuid,
        TargetValue::AllFunds(MaxSpendMode::MaxSpendable),
        &[
            zcash_protocol::ShieldedPool::Sapling,
            zcash_protocol::ShieldedPool::Orchard,
            zcash_protocol::ShieldedPool::Ironwood,
        ],
        target_height,
        ConfirmationsPolicy::default(),
        &[],
        LockFilter::Policy(&LockedInputPolicy::Exclude),
    )
    .map_err(|err| StorageError::SqliteFailed {
        reason: format!("select_spendable_notes failed: {err}"),
        posture: FailurePosture::NotRetryable,
    })?;
    shielded_note_rows(&received)
}

fn insert_hold(
    ledger: &rusqlite::Connection,
    record: crate::wallet::HoldRecord,
    spendable_zat: u64,
) -> Result<(), StorageError> {
    let crate::wallet::HoldRecord {
        hold_id,
        request_id,
        idempotency_key,
        account_id,
        amount_zat,
        spendable_for_check_zat: _,
        locked_notes,
        reserved_at_ms,
    } = record;
    let account_uuid_bytes = account_id.as_uuid().as_bytes().to_vec();
    let tx = ledger
        .unchecked_transaction()
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("dispense reservation tx start failed: {err}"),
            posture: FailurePosture::Retryable,
        })?;

    if find_active_reservation_id_by_request(&tx, request_id.as_str())?.is_some() {
        return Err(StorageError::HoldRequestConflict);
    }

    let active_zat = sum_active_reservations(&tx, &account_uuid_bytes)?;
    if active_zat.saturating_add(amount_zat.as_u64()) > spendable_zat {
        let available_zat = Zatoshis::try_from(spendable_zat.saturating_sub(active_zat))
            .unwrap_or_else(|_| Zatoshis::zero());
        return Err(StorageError::InsufficientFunds {
            required_zat: amount_zat,
            available_zat,
        });
    }

    tx.execute(
        "INSERT INTO ext_zally_holds \
             (hold_id, request_id, idempotency_key, account_id, amount_zat, \
              locked_notes, reserved_at_ms, finalized_tx_id, released_at_ms) \
          VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL)",
        rusqlite::params![
            hold_id.as_uuid().as_bytes().as_slice(),
            request_id.as_str(),
            idempotency_key.as_str(),
            &account_uuid_bytes,
            clamp_unsigned_to_i64(amount_zat.as_u64()),
            encode_locked_notes(&locked_notes),
            clamp_unsigned_to_i64(reserved_at_ms),
        ],
    )
    .map_err(|err| StorageError::SqliteFailed {
        reason: format!("dispense reservation insert failed: {err}"),
        posture: FailurePosture::NotRetryable,
    })?;

    tx.commit().map_err(|err| StorageError::SqliteFailed {
        reason: format!("dispense reservation tx commit failed: {err}"),
        posture: FailurePosture::Retryable,
    })
}

fn find_active_reservation_id_by_request(
    conn: &rusqlite::Connection,
    request_id: &str,
) -> Result<Option<Vec<u8>>, StorageError> {
    conn.query_row(
        "SELECT hold_id FROM ext_zally_holds \
         WHERE request_id = ?1 \
           AND finalized_tx_id IS NULL \
           AND released_at_ms IS NULL",
        [request_id],
        |row| row.get::<_, Vec<u8>>(0),
    )
    .optional()
    .map_err(|err| StorageError::SqliteFailed {
        reason: format!("dispense reservation request-id lookup failed: {err}"),
        posture: FailurePosture::NotRetryable,
    })
}

fn sum_active_reservations(
    conn: &rusqlite::Connection,
    account_uuid_bytes: &[u8],
) -> Result<u64, StorageError> {
    let sum_i64: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(amount_zat), 0) \
             FROM ext_zally_holds \
             WHERE account_id = ?1 \
               AND finalized_tx_id IS NULL \
               AND released_at_ms IS NULL",
            [account_uuid_bytes],
            |row| row.get(0),
        )
        .map_err(|err| StorageError::SqliteFailed {
            reason: format!("dispense reservation active-sum query failed: {err}"),
            posture: FailurePosture::NotRetryable,
        })?;
    u64::try_from(sum_i64).map_err(|_| StorageError::RowValueOutOfRange {
        column: "ext_zally_holds.amount_zat (sum)",
        raw: sum_i64.to_string(),
    })
}

fn decode_hold_id_bytes(hold_id_bytes: Vec<u8>) -> Result<HoldId, StorageError> {
    let hold_id_array: [u8; 16] =
        hold_id_bytes
            .try_into()
            .map_err(|raw: Vec<u8>| StorageError::RowValueOutOfRange {
                column: "ext_zally_holds.hold_id",
                raw: format!("uuid byte length {}", raw.len()),
            })?;
    Ok(HoldId::from_uuid(uuid::Uuid::from_bytes(hold_id_array)))
}

fn decode_hold_row(row: &rusqlite::Row<'_>) -> Result<crate::HoldRow, StorageError> {
    let reservation_uuid_bytes: Vec<u8> = row.get(0).map_err(|e| map_row_decode_error(&e))?;
    let request_id_str: String = row.get(1).map_err(|e| map_row_decode_error(&e))?;
    let idempotency_key_str: String = row.get(2).map_err(|e| map_row_decode_error(&e))?;
    let account_uuid_bytes: Vec<u8> = row.get(3).map_err(|e| map_row_decode_error(&e))?;
    let amount_zat_raw: i64 = row.get(4).map_err(|e| map_row_decode_error(&e))?;
    let locked_notes_blob: Vec<u8> = row.get(5).map_err(|e| map_row_decode_error(&e))?;
    let reserved_at_ms_raw: i64 = row.get(6).map_err(|e| map_row_decode_error(&e))?;
    let finalized_tx_bytes: Option<Vec<u8>> = row.get(7).map_err(|e| map_row_decode_error(&e))?;
    let released_at_ms_raw: Option<i64> = row.get(8).map_err(|e| map_row_decode_error(&e))?;

    let hold_id = decode_hold_id_bytes(reservation_uuid_bytes)?;
    let account_uuid_array: [u8; 16] =
        account_uuid_bytes
            .try_into()
            .map_err(|raw: Vec<u8>| StorageError::RowValueOutOfRange {
                column: "ext_zally_holds.account_id",
                raw: format!("uuid byte length {}", raw.len()),
            })?;
    let request_id = IdempotencyKey::try_from(request_id_str).map_err(|err| {
        StorageError::RowValueOutOfRange {
            column: "ext_zally_holds.request_id",
            raw: format!("invalid idempotency key: {err}"),
        }
    })?;
    let idempotency_key = IdempotencyKey::try_from(idempotency_key_str).map_err(|err| {
        StorageError::RowValueOutOfRange {
            column: "ext_zally_holds.idempotency_key",
            raw: format!("invalid idempotency key: {err}"),
        }
    })?;
    let amount_u64 =
        u64::try_from(amount_zat_raw).map_err(|_| StorageError::RowValueOutOfRange {
            column: "ext_zally_holds.amount_zat",
            raw: amount_zat_raw.to_string(),
        })?;
    let amount_zat =
        Zatoshis::try_from(amount_u64).map_err(|_| StorageError::RowValueOutOfRange {
            column: "ext_zally_holds.amount_zat",
            raw: amount_u64.to_string(),
        })?;
    let reserved_at_ms =
        u64::try_from(reserved_at_ms_raw).map_err(|_| StorageError::RowValueOutOfRange {
            column: "ext_zally_holds.reserved_at_ms",
            raw: reserved_at_ms_raw.to_string(),
        })?;
    let finalized_tx_id = finalized_tx_bytes
        .map(|bytes| decode_txid_bytes(bytes, "ext_zally_holds.finalized_tx_id"))
        .transpose()?;
    let released_at_ms = released_at_ms_raw
        .map(|raw| {
            u64::try_from(raw).map_err(|_| StorageError::RowValueOutOfRange {
                column: "ext_zally_holds.released_at_ms",
                raw: raw.to_string(),
            })
        })
        .transpose()?;
    let locked_notes = decode_locked_notes(&locked_notes_blob)?;

    Ok(crate::HoldRow {
        hold_id,
        request_id,
        idempotency_key,
        account_id: AccountId::from_uuid(uuid::Uuid::from_bytes(account_uuid_array)),
        amount_zat,
        locked_notes,
        reserved_at_ms,
        finalized_tx_id,
        released_at_ms,
    })
}

fn map_row_decode_error(err: &rusqlite::Error) -> StorageError {
    StorageError::SqliteFailed {
        reason: format!("dispense reservation row decode failed: {err}"),
        posture: FailurePosture::NotRetryable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zally_keys::Mnemonic;

    fn ledger_in_memory() -> Result<rusqlite::Connection, rusqlite::Error> {
        let ledger = rusqlite::Connection::open_in_memory()?;
        ledger.execute_batch(LEDGER_SCHEMA_SQL)?;
        Ok(ledger)
    }

    /// A ledger beside the parts of the `zcash_client_sqlite` tables that record which received
    /// outputs each stored transaction spends.
    fn ledger_with_spend_records_in_memory() -> Result<rusqlite::Connection, rusqlite::Error> {
        let ledger = ledger_in_memory()?;
        ledger.execute_batch(
            "CREATE TABLE transactions (id_tx INTEGER PRIMARY KEY, txid BLOB NOT NULL UNIQUE);
             CREATE TABLE accounts (id INTEGER PRIMARY KEY, uuid BLOB NOT NULL UNIQUE)",
        )?;
        for received in RECEIVED_OUTPUT_TABLES {
            let ReceivedOutputTable {
                table,
                index_column,
                spends_table,
                spends_output_column,
                ..
            } = received;
            ledger.execute_batch(&format!(
                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, account_id INTEGER DEFAULT 1, \
                     transaction_id INTEGER NOT NULL, {index_column} INTEGER NOT NULL); \
                 CREATE TABLE {spends_table} ({spends_output_column} INTEGER NOT NULL, \
                     transaction_id INTEGER NOT NULL)"
            ))?;
        }
        Ok(ledger)
    }

    /// Records, as `zcash_client_sqlite` does, that the stored transaction `spending_tx_id`
    /// spends the wallet's received output `spent`.
    fn record_wallet_spend(
        conn: &rusqlite::Connection,
        spent: &OutputRef,
        spending_tx_id: TxId,
    ) -> Result<(), rusqlite::Error> {
        let ReceivedOutputTable {
            table,
            index_column,
            spends_table,
            spends_output_column,
            ..
        } = RECEIVED_OUTPUT_TABLES
            .into_iter()
            .find(|received| received.pool_code == pending_pczt_pool_code(spent.pool()))
            .ok_or(rusqlite::Error::InvalidQuery)?;
        for tx_id_bytes in [
            spent.txid().as_ref().as_slice(),
            spending_tx_id.as_bytes().as_slice(),
        ] {
            conn.execute(
                "INSERT OR IGNORE INTO transactions (txid) VALUES (?1)",
                [tx_id_bytes],
            )?;
        }
        conn.execute(
            &format!(
                "INSERT INTO {table} (transaction_id, {index_column}) \
                 SELECT id_tx, ?2 FROM transactions WHERE txid = ?1"
            ),
            rusqlite::params![
                spent.txid().as_ref().as_slice(),
                i64::from(spent.output_index())
            ],
        )?;
        conn.execute(
            &format!(
                "INSERT INTO {spends_table} ({spends_output_column}, transaction_id) \
                 SELECT ?1, id_tx FROM transactions WHERE txid = ?2"
            ),
            rusqlite::params![
                conn.last_insert_rowid(),
                spending_tx_id.as_bytes().as_slice()
            ],
        )?;
        Ok(())
    }

    #[test]
    fn text_memo_indices_are_ambiguous_across_shielded_pools() -> Result<(), StorageError> {
        let tx_id = TxId::from_bytes([0; 32]);
        let conn = rusqlite::Connection::open_in_memory()
            .map_err(|err| memo_lookup_failed("open", &err))?;
        conn.execute_batch(
            "CREATE TABLE transactions (id_tx INTEGER, txid BLOB);
             CREATE TABLE v_tx_outputs (transaction_id INTEGER, output_pool INTEGER,
                                        output_index INTEGER, memo BLOB);
             INSERT INTO transactions VALUES (1, zeroblob(32));
             INSERT INTO v_tx_outputs VALUES
                 (1, 0, 0, NULL), (1, 2, 0, X'616263'), (1, 3, 1, X'78');",
        )
        .map_err(|err| memo_lookup_failed("fixture", &err))?;
        assert_eq!(text_memo_at_index(&conn, tx_id, 0)?.as_deref(), Some("abc"));
        conn.execute_batch("INSERT INTO v_tx_outputs VALUES (1, 3, 0, NULL)")
            .map_err(|err| memo_lookup_failed("fixture", &err))?;
        assert_eq!(text_memo_at_index(&conn, tx_id, 0)?, None);
        assert_eq!(text_memo_at_index(&conn, tx_id, 1)?.as_deref(), Some("x"));
        Ok(())
    }

    fn carried_send(paying_byte: u8) -> CarriedSend {
        CarriedSend {
            paying_tx_id: TxId::from_bytes([paying_byte; 32]),
            steps: Vec::new(),
        }
    }

    fn sqlite_failure(code: std::ffi::c_int) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None)
    }

    #[test]
    fn database_failures_are_transient_and_statement_failures_deterministic() {
        for code in [
            rusqlite::ffi::SQLITE_BUSY,
            rusqlite::ffi::SQLITE_LOCKED,
            rusqlite::ffi::SQLITE_IOERR,
            rusqlite::ffi::SQLITE_FULL,
        ] {
            assert_eq!(
                send_step_failure_from_sqlite(&sqlite_failure(code), "store").posture(),
                FailurePosture::Retryable
            );
        }
        for code in [
            rusqlite::ffi::SQLITE_CONSTRAINT,
            rusqlite::ffi::SQLITE_CORRUPT,
        ] {
            assert_eq!(
                send_step_failure_from_sqlite(&sqlite_failure(code), "store").posture(),
                FailurePosture::NotRetryable
            );
        }
        assert_eq!(
            send_step_failure_from_client(
                &SqliteClientError::Io(std::io::Error::other("disk gone")),
                "store"
            )
            .posture(),
            FailurePosture::Retryable
        );
    }

    #[test]
    fn a_transient_store_failure_marks_nothing_and_a_later_success_leaves_the_send_covered()
    -> Result<(), StorageError> {
        let ledger = ledger_in_memory()?;
        let carried = vec![carried_send(0x51)];

        let interrupted = settle_scan_blind_sends(&ledger, &carried, |_| {
            Err(send_step_failure_from_sqlite(
                &sqlite_failure(rusqlite::ffi::SQLITE_BUSY),
                "storing a carried step failed",
            ))
        });
        assert!(
            matches!(&interrupted, Err(error) if error.posture() == FailurePosture::Retryable),
            "a transient failure fails the call so no scan runs without the send's outputs: \
             {interrupted:?}"
        );
        assert_eq!(list_scan_blind_sends(&ledger)?, [] as [zally_core::TxId; 0]);

        assert_eq!(
            settle_scan_blind_sends(&ledger, &carried, |_| Ok(true))?,
            Vec::<TxId>::new(),
            "the retry covers the send and leaves it unmarked"
        );
        assert_eq!(list_scan_blind_sends(&ledger)?, [] as [zally_core::TxId; 0]);
        Ok(())
    }

    #[test]
    fn a_deterministic_store_failure_marks_the_send_until_it_is_released()
    -> Result<(), StorageError> {
        let ledger = ledger_in_memory()?;
        let carried = vec![carried_send(0x52), carried_send(0x53)];
        let unparseable = carried_send(0x52).paying_tx_id;

        let blind = settle_scan_blind_sends(&ledger, &carried, |send| {
            if send.paying_tx_id == unparseable {
                read_stored_transaction(&[0xff]).map(|_| true)
            } else {
                Ok(true)
            }
        })?;
        assert_eq!(blind, vec![unparseable]);
        assert_eq!(
            settle_scan_blind_sends(&ledger, &carried, |_| Ok(true))?,
            vec![unparseable],
            "a later success does not lift the mark"
        );
        Ok(())
    }
    use zcash_protocol::local_consensus::LocalNetwork;

    type TestChainError = zcash_client_backend::data_api::chain::error::Error<
        SqliteClientError,
        std::convert::Infallible,
    >;

    fn activation_test_network() -> Result<Network, String> {
        LocalNetwork::new(&[
            (NetworkUpgrade::Overwinter, 1.into()),
            (NetworkUpgrade::Sapling, 10.into()),
            (NetworkUpgrade::Blossom, 11.into()),
            (NetworkUpgrade::Heartwood, 12.into()),
            (NetworkUpgrade::Canopy, 13.into()),
            (NetworkUpgrade::Nu5, 20.into()),
            (NetworkUpgrade::Nu6, 21.into()),
            (NetworkUpgrade::Nu6_1, 22.into()),
            (NetworkUpgrade::Nu6_2, 23.into()),
            (NetworkUpgrade::Nu6_3, 30.into()),
        ])
        .map(Network::Regtest)
        .map_err(|err| err.to_string())
    }

    type TestBuildError = zcash_client_backend::data_api::error::Error<
        SqliteClientError,
        SqliteClientError,
        GreedyInputSelectorError,
        std::convert::Infallible,
        std::convert::Infallible,
        zcash_client_sqlite::ReceivedNoteId,
    >;

    fn upstream_zatoshis(zat: u64) -> zcash_protocol::value::Zatoshis {
        zcash_protocol::value::Zatoshis::const_from_u64(zat)
    }

    fn rejection_kind(error: &TestBuildError) -> Option<ProposalRejectionKind> {
        let StorageError::ProposalRejected { kind, .. } = classify_proposal_build_error(error)
        else {
            return None;
        };
        Some(kind)
    }

    fn zat(value: u64) -> Zatoshis {
        Zatoshis::from(upstream_zatoshis(value))
    }

    #[test]
    fn insufficient_funds_carries_the_required_and_available_values() {
        let expected = Some(ProposalRejectionKind::InsufficientFunds {
            required_zat: zat(20_000),
            available_zat: zat(10_000),
        });
        let from_selector = TestBuildError::from(
            zcash_client_backend::data_api::wallet::input_selection::InputSelectorError::<
                SqliteClientError,
                GreedyInputSelectorError,
                std::convert::Infallible,
                zcash_client_sqlite::ReceivedNoteId,
            >::InsufficientFunds {
                available: upstream_zatoshis(10_000),
                required: upstream_zatoshis(20_000),
            },
        );
        let from_change =
            TestBuildError::Change(zcash_client_backend::fees::ChangeError::InsufficientFunds {
                available: upstream_zatoshis(10_000),
                required: upstream_zatoshis(20_000),
            });
        assert_eq!(rejection_kind(&from_selector), expected);
        assert_eq!(rejection_kind(&from_change), expected);
    }

    #[test]
    fn upstream_contract_violations_require_an_operator() {
        let selector_violations = [
            GreedyInputSelectorError::RequirementCovered {
                required: upstream_zatoshis(20_000),
                available: upstream_zatoshis(30_000),
            },
            GreedyInputSelectorError::DustInputsNotGiven,
            GreedyInputSelectorError::ExcludedNoteSelected,
            GreedyInputSelectorError::UnrequestedPoolSelected,
        ]
        .map(TestBuildError::NoteSelection);
        let orchard_pool_payment = TestBuildError::Proposal(
            zcash_client_backend::proposal::ProposalError::OrchardPoolPayment(0),
        );
        for violation in selector_violations
            .into_iter()
            .chain([orchard_pool_payment])
        {
            let error = classify_proposal_build_error(&violation);
            assert!(
                matches!(
                    error,
                    StorageError::ProposalRejected {
                        kind: ProposalRejectionKind::SelectionContractViolated,
                        ..
                    }
                ),
                "{error:?}"
            );
            assert_eq!(error.posture(), FailurePosture::RequiresOperator);
        }
    }

    #[test]
    fn proposal_errors_classify_by_variant() {
        use zcash_client_backend::proposal::ProposalError;
        let locked = classify_proposal_build_error(&TestBuildError::Proposal(
            ProposalError::InputsLocked(zcash_client_backend::wallet::OutputRef::new(
                zcash_protocol::TxId::from_bytes([0x11; 32]),
                zcash_protocol::PoolType::ORCHARD,
                0,
            )),
        ));
        assert!(matches!(
            locked,
            StorageError::ProposalRejected {
                kind: ProposalRejectionKind::InputsLocked,
                ..
            }
        ));
        assert_eq!(locked.posture(), FailurePosture::Retryable);

        let too_large = TestBuildError::Proposal(ProposalError::TransactionTooLarge {
            estimated_size: 2_000_001,
            limit: 2_000_000,
            sapling_input_count: 0,
            orchard_input_count: 0,
            ironwood_input_count: 5_000,
        });
        assert_eq!(
            rejection_kind(&too_large),
            Some(ProposalRejectionKind::TransactionTooLarge)
        );
        let oversized_sweep = classify_proposal_build_error(&ProposalError::TransactionTooLarge {
            estimated_size: 2_000_001,
            limit: 2_000_000,
            sapling_input_count: 6_000,
            orchard_input_count: 0,
            ironwood_input_count: 0,
        });
        assert!(
            matches!(
                oversized_sweep,
                StorageError::ProposalRejected {
                    kind: ProposalRejectionKind::TransactionTooLarge,
                    ..
                }
            ),
            "the size check a sweep runs itself classifies as the build's does"
        );

        let needs_ironwood =
            TestBuildError::Proposal(ProposalError::OrchardReceiverRequiresIronwood(
                zcash_primitives::transaction::TxVersion::V5,
            ));
        assert_eq!(
            rejection_kind(&needs_ironwood),
            Some(ProposalRejectionKind::OrchardRecipientNeedsIronwood)
        );
    }

    #[test]
    fn caller_expiry_on_a_canonical_crossing_is_typed() {
        let error = TestBuildError::ExpiryHeightConflictsWithCanonicalCrossing {
            requested: zcash_protocol::consensus::BlockHeight::from_u32(4_500_000),
        };
        assert_eq!(
            rejection_kind(&error),
            Some(
                ProposalRejectionKind::ExpiryConflictsWithCanonicalCrossing {
                    requested_expiry_height: BlockHeight::from(4_500_000),
                }
            )
        );
    }

    #[test]
    fn recipient_address_expiry_is_typed_and_not_retryable() {
        use zcash_client_backend::data_api::error::AddressExpiryError;
        use zcash_protocol::consensus::BlockHeight as UpstreamBlockHeight;
        for expiry in [
            AddressExpiryError::TimeExpired { expiry_time: 1 },
            AddressExpiryError::HeightExpired {
                address_expiry: UpstreamBlockHeight::from_u32(100),
                chain_height: UpstreamBlockHeight::from_u32(101),
            },
            AddressExpiryError::ExpiryHeightConflict {
                address_expiry: UpstreamBlockHeight::from_u32(150),
                transaction_expiry: UpstreamBlockHeight::from_u32(160),
            },
        ] {
            let error = classify_proposal_build_error(&TestBuildError::RecipientAddressExpiry {
                payment_index: 0,
                error: expiry,
            });
            assert!(
                matches!(
                    error,
                    StorageError::ProposalRejected {
                        kind: ProposalRejectionKind::RecipientAddressExpired,
                        ..
                    }
                ),
                "{error:?}"
            );
            assert_eq!(error.posture(), FailurePosture::NotRetryable);
        }
    }

    #[test]
    fn unclassified_rejections_are_other() {
        assert_eq!(
            rejection_kind(&TestBuildError::ScanRequired),
            Some(ProposalRejectionKind::Other)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn corrupt_explicit_sapling_parameters_return_typed_error() -> Result<(), std::io::Error>
    {
        let directory = tempfile::TempDir::new()?;
        let spend = directory.path().join(zcash_proofs::SAPLING_SPEND_NAME);
        let output = directory.path().join(zcash_proofs::SAPLING_OUTPUT_NAME);
        std::fs::write(&spend, b"corrupt spend parameters")?;
        std::fs::write(&output, b"corrupt output parameters")?;
        let options =
            SqliteOptions::for_network(Network::Testnet, directory.path().join("wallet.db"))
                .with_sapling_proving_parameters(spend, output);

        assert!(matches!(
            options.resolve_sapling_prover(),
            Err(StorageError::ProverUnavailable)
        ));
        assert!(matches!(
            WalletStorage::resolve_sapling_prover(&Sqlite::new(options)).await,
            Err(StorageError::ProverUnavailable)
        ));
        Ok(())
    }

    #[test]
    fn unreadable_explicit_sapling_parameter_path_returns_typed_error() -> Result<(), std::io::Error>
    {
        let directory = tempfile::TempDir::new()?;
        let spend = directory.path().join("spend-directory");
        let output = directory.path().join(zcash_proofs::SAPLING_OUTPUT_NAME);
        std::fs::create_dir(&spend)?;
        std::fs::write(&output, b"output parameters")?;
        let options =
            SqliteOptions::for_network(Network::Testnet, directory.path().join("wallet.db"))
                .with_sapling_proving_parameters(spend, output);

        assert!(matches!(
            options.resolve_sapling_prover(),
            Err(StorageError::ProverUnavailable)
        ));
        Ok(())
    }

    struct ZeroFeeRule;

    impl zcash_primitives::transaction::fees::FeeRule for ZeroFeeRule {
        type Error = std::convert::Infallible;

        fn fee_required<P: zcash_protocol::consensus::Parameters>(
            &self,
            _params: &P,
            _target_height: zcash_protocol::consensus::BlockHeight,
            _transparent_input_sizes: impl IntoIterator<
                Item = zcash_primitives::transaction::fees::transparent::InputSize,
            >,
            _transparent_output_sizes: impl IntoIterator<Item = usize>,
            _sapling_input_count: usize,
            _sapling_output_count: usize,
            _orchard_action_count: usize,
            _ironwood_action_count: usize,
        ) -> Result<UpstreamZatoshis, Self::Error> {
            Ok(UpstreamZatoshis::ZERO)
        }
    }

    /// A PCZT whose only content is one Sapling output that already carries its proof.
    fn proven_sapling_output_pczt() -> Result<pczt::Pczt, String> {
        use zcash_primitives::transaction::builder::{
            BuildConfig, Builder, BundlePadding, PcztResult,
        };

        let parameters = activation_test_network()?.to_parameters();
        let zip_212_height = parameters
            .activation_height(NetworkUpgrade::Canopy)
            .ok_or("Canopy is not scheduled")?
            + zcash_protocol::consensus::ZIP212_GRACE_PERIOD;
        let mut builder = Builder::new(
            parameters,
            zip_212_height,
            BuildConfig::Standard {
                sapling_anchor: Some(sapling::Anchor::empty_tree()),
                orchard_anchor: None,
                ironwood_anchor: None,
                orchard_padding: BundlePadding::DEFAULT,
                ironwood_padding: BundlePadding::DEFAULT,
            },
        );
        let (_, recipient) = sapling::zip32::ExtendedSpendingKey::master(&[0; 32])
            .ok_or("Sapling master key derivation failed")?
            .default_address();
        builder
            .add_sapling_output::<std::convert::Infallible>(
                None,
                recipient,
                UpstreamZatoshis::ZERO,
                zcash_protocol::memo::MemoBytes::empty(),
            )
            .map_err(|err| format!("{err:?}"))?;
        let PcztResult { pczt_parts, .. } = builder
            .build_for_pczt(storage_os_rng(), &ZeroFeeRule)
            .map_err(|err| format!("{err:?}"))?;
        let created = pczt::roles::creator::Creator::build_from_parts(pczt_parts)
            .map_err(|err| format!("{err:?}"))?;
        let (spend_bytes, output_bytes) = wagyu_zcash_parameters::load_sapling_parameters();
        let sapling_prover =
            zcash_proofs::prover::LocalTxProver::from_bytes(&spend_bytes, &output_bytes);
        pczt::roles::prover::Prover::new(created)
            .map_err(|err| format!("{err:?}"))?
            .create_sapling_proofs(storage_os_rng(), &sapling_prover, &sapling_prover)
            .map(pczt::roles::prover::Prover::finish)
            .map_err(|err| format!("{err:?}"))
    }

    #[tokio::test]
    async fn extraction_requires_parameters_even_for_a_proven_sapling_output() -> Result<(), String>
    {
        let directory = tempfile::TempDir::new().map_err(|err| err.to_string())?;
        let storage = Sqlite::new(
            SqliteOptions::for_network(
                activation_test_network()?,
                directory.path().join("wallet.db"),
            )
            .with_sapling_proving_parameters(
                directory.path().join(zcash_proofs::SAPLING_SPEND_NAME),
                directory.path().join(zcash_proofs::SAPLING_OUTPUT_NAME),
            ),
        );

        let proven_sapling = proven_sapling_output_pczt()?;
        assert!(proven_sapling.has_data_in_pool(PoolType::SAPLING));
        assert!(
            !pczt::roles::prover::Prover::new(proven_sapling.clone())
                .map_err(|err| format!("{err:?}"))?
                .requires_sapling_proofs()
        );
        let proven_sapling = proven_sapling
            .serialize()
            .map_err(|err| format!("{err:?}"))?;
        let outcome = storage.extract_and_store_pczt(proven_sapling).await;
        assert!(
            matches!(outcome, Err(StorageError::ProverUnavailable)),
            "a proven Sapling PCZT still needs the Sapling parameters: {outcome:?}"
        );

        let without_sapling = pczt::roles::creator::Creator::new(
            u32::from(zcash_protocol::consensus::BranchId::Nu6_2),
            100,
            1,
            Some([0; 32]),
            Some([0; 32]),
        )
        .and_then(pczt::roles::creator::Creator::build)
        .map_err(|err| format!("{err:?}"))?
        .serialize()
        .map_err(|err| format!("{err:?}"))?;
        let outcome = storage.extract_and_store_pczt(without_sapling).await;
        assert!(
            matches!(outcome, Err(StorageError::NotOpened)),
            "a PCZT without a Sapling bundle needs no Sapling parameters: {outcome:?}"
        );
        Ok(())
    }

    #[test]
    fn active_pool_frontiers_are_required_at_each_activation_boundary() -> Result<(), String> {
        let parameters = activation_test_network()?.to_parameters();
        for (upgrade, activation_height) in [
            (NetworkUpgrade::Sapling, 10),
            (NetworkUpgrade::Nu5, 20),
            (NetworkUpgrade::Nu6_3, 30),
        ] {
            assert!(
                validate_active_pool_frontier(
                    &parameters,
                    BlockHeight::from(activation_height - 1),
                    upgrade,
                    "test.frontier",
                    &[],
                )
                .is_ok()
            );
            assert!(matches!(
                validate_active_pool_frontier(
                    &parameters,
                    BlockHeight::from(activation_height),
                    upgrade,
                    "test.frontier",
                    &[],
                ),
                Err(StorageError::ScanArtifactInvalid { .. })
            ));
            assert!(
                validate_active_pool_frontier(
                    &parameters,
                    BlockHeight::from(activation_height),
                    upgrade,
                    "test.frontier",
                    &[1],
                )
                .is_ok()
            );
        }
        Ok(())
    }

    fn compact_transaction(index: u64, fee_zat: Option<Zatoshis>) -> CompactTransaction {
        CompactTransaction {
            index,
            tx_id: TxId::from_bytes([u8::try_from(index).unwrap_or(u8::MAX); 32]),
            fee_zat,
            sapling_spends: Vec::new(),
            sapling_outputs: Vec::new(),
            orchard_actions: Vec::new(),
            ironwood_actions: Vec::new(),
            transparent_inputs: Vec::new(),
            transparent_outputs: Vec::new(),
        }
    }

    #[test]
    fn storage_rejects_fee_that_cannot_fit_upstream_u32() {
        let fee = Zatoshis::try_from(u64::from(u32::MAX) + 1).ok();
        assert!(matches!(
            compact_transaction_to_upstream(compact_transaction(0, fee)),
            Err(StorageError::ScanArtifactInvalid { .. })
        ));
    }

    #[test]
    fn storage_rejects_nonincreasing_transaction_indexes() {
        let block = CompactBlockArtifact {
            height: BlockHeight::from(1),
            block_hash: zally_core::BlockHash::from_bytes([1; 32]),
            previous_block_hash: zally_core::BlockHash::from_bytes([0; 32]),
            block_time_seconds: 0,
            transactions: vec![compact_transaction(1, None), compact_transaction(1, None)],
            chain_metadata: zally_core::CompactChainMetadata {
                sapling_commitment_tree_size: 0,
                orchard_commitment_tree_size: 0,
                ironwood_commitment_tree_size: 0,
            },
        };
        assert!(matches!(
            compact_block_to_upstream(block),
            Err(StorageError::ScanArtifactInvalid { .. })
        ));
    }

    #[test]
    fn mined_range_receive_query_covers_all_shielded_pools() {
        for pool_tag in [
            "'sapling' AS pool",
            "'orchard' AS pool",
            "'ironwood' AS pool",
        ] {
            assert!(
                RECEIVED_SHIELDED_NOTES_IN_RANGE_SQL.contains(pool_tag),
                "mined-range receive query must include {pool_tag}"
            );
        }
        assert!(
            RECEIVED_SHIELDED_NOTES_IN_RANGE_SQL.contains("ironwood_received_note_spends"),
            "mined-range receive provenance must include Ironwood spends"
        );
    }

    #[test]
    fn receive_queries_join_only_the_external_address_of_the_receiving_account() {
        for query in [
            RECEIVED_SHIELDED_NOTES_IN_RANGE_SQL,
            RECEIVED_SHIELDED_NOTES_FOR_ACCOUNT_SQL,
        ] {
            for alias in ["srn", "orn", "irn"] {
                let scoped_join = format!(
                    "LEFT JOIN addresses ra ON ra.id = {alias}.address_id \
                     AND ra.account_id = {alias}.account_id AND ra.key_scope = 0"
                );
                assert!(
                    query.contains(&scoped_join),
                    "{alias} receives must join only the account's external address"
                );
            }
        }
    }

    #[test]
    fn stored_diversifier_index_decodes_from_big_endian() -> Result<(), StorageError> {
        let mut stored_be = vec![0_u8; 11];
        stored_be[8..].copy_from_slice(&[0x01, 0x02, 0x03]);
        assert_eq!(
            decode_diversifier_index_be(stored_be)?,
            zip32::DiversifierIndex::from(0x0001_0203_u32)
        );
        let mut highest_byte_be = vec![0_u8; 11];
        highest_byte_be[0] = 0x01;
        assert_eq!(
            u128::from(decode_diversifier_index_be(highest_byte_be)?),
            1_u128 << 80
        );
        assert!(matches!(
            decode_diversifier_index_be(vec![0; 10]),
            Err(StorageError::SqliteFailed {
                posture: FailurePosture::NotRetryable,
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn account_id_is_deterministic_for_key_material() -> Result<(), StorageError> {
        let mnemonic = Mnemonic::generate();
        let seed = SeedMaterial::from_mnemonic(&mnemonic, "");
        let regtest = Network::regtest();

        let ufvk = derive_ufvk(regtest, &seed, zip32::AccountId::ZERO)
            .map_err(|err| map_derivation_error(&err))?;
        let first = account_id_from_ufvk(regtest, &ufvk)?;
        let second = account_id_from_ufvk(regtest, &ufvk)?;
        assert_eq!(first, second, "same key material must yield the same id");

        let mainnet_ufvk = derive_ufvk(Network::Mainnet, &seed, zip32::AccountId::ZERO)
            .map_err(|err| map_derivation_error(&err))?;
        let mainnet = account_id_from_ufvk(Network::Mainnet, &mainnet_ufvk)?;
        assert_ne!(
            first, mainnet,
            "a different network encoding must yield a different identity"
        );
        Ok(())
    }

    #[test]
    fn finalized_pczt_record_is_idempotent_and_rejects_conflicting_bytes()
    -> Result<(), StorageError> {
        let conn = rusqlite::Connection::open_in_memory().map_err(|err| map_sqlite_error(&err))?;
        conn.execute_batch(
            "CREATE TABLE ext_zally_finalized_pczts (\
                 tx_id_bytes BLOB PRIMARY KEY NOT NULL,\
                 pczt_bytes BLOB NOT NULL\
             );",
        )
        .map_err(|err| map_sqlite_error(&err))?;
        let tx_id = TxId::from_bytes([0x36; 32]);

        record_finalized_pczt_bytes(&conn, tx_id, b"first")?;
        record_finalized_pczt_bytes(&conn, tx_id, b"first")?;
        let conflict = record_finalized_pczt_bytes(&conn, tx_id, b"second");
        assert!(matches!(
            conflict,
            Err(StorageError::FinalizedPcztConflict {
                tx_id: conflicting_transaction_id,
            }) if conflicting_transaction_id == tx_id
        ));
        Ok(())
    }

    #[test]
    fn pending_pczt_input_rows_round_trip_every_pool() -> Result<(), StorageError> {
        let conn = ledger_in_memory().map_err(|err| map_sqlite_error(&err))?;
        let lock_owner = LockOwner::new([0x72; 32]);
        let inputs = [
            PoolType::Transparent,
            PoolType::Shielded(ShieldedPool::Sapling),
            PoolType::Shielded(ShieldedPool::Orchard),
            PoolType::Shielded(ShieldedPool::Ironwood),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, pool)| {
            OutputRef::new(
                zcash_protocol::TxId::from_bytes([u8::try_from(index).unwrap_or(u8::MAX); 32]),
                pool,
                u32::try_from(index).unwrap_or(u32::MAX),
            )
        })
        .collect::<Vec<_>>();

        let lock_expiry_height = zcash_protocol::consensus::BlockHeight::from(150);
        record_pending_pczt_inputs(
            &conn,
            pending_pczt_account(0x51),
            lock_owner,
            &inputs,
            lock_expiry_height,
        )?;
        assert_eq!(find_pending_pczt_inputs(&conn, lock_owner)?, inputs);
        assert_eq!(
            find_pending_pczt_account(&conn, lock_owner)?,
            Some(pending_pczt_account(0x51))
        );
        let unexpired_locks = |tip_height: u32| {
            find_unexpired_pending_pczt_input_locks(&conn, tip_height.into()).map(|locks| {
                locks
                    .into_iter()
                    .map(|lock| {
                        (
                            lock.lock_owner,
                            lock.input,
                            u32::from(lock.lock_expiry_height),
                        )
                    })
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            unexpired_locks(149)?,
            inputs
                .iter()
                .map(|input| (lock_owner, *input, 150))
                .collect::<Vec<_>>()
        );
        assert_eq!(unexpired_locks(150)?, []);
        delete_pending_pczt_inputs(&conn, lock_owner)?;
        assert_eq!(
            find_pending_pczt_inputs(&conn, lock_owner)?,
            [] as [zcash_client_backend::wallet::OutputRef; 0]
        );
        assert_eq!(find_pending_pczt_account(&conn, lock_owner)?, None);
        Ok(())
    }

    #[test]
    fn a_pending_pczt_owner_without_one_recorded_account_has_none() -> Result<(), StorageError> {
        let conn = ledger_in_memory().map_err(|err| map_sqlite_error(&err))?;
        let input = |output_index| {
            OutputRef::new(
                zcash_protocol::TxId::from_bytes([0x43; 32]),
                PoolType::Shielded(ShieldedPool::Ironwood),
                output_index,
            )
        };
        let disagreeing = LockOwner::new([0x04; 32]);
        record_pending_pczt_inputs(
            &conn,
            pending_pczt_account(0x51),
            disagreeing,
            &[input(0)],
            150.into(),
        )?;
        record_pending_pczt_inputs(
            &conn,
            pending_pczt_account(0x52),
            disagreeing,
            &[input(1)],
            150.into(),
        )?;
        let unrecorded = LockOwner::new([0x05; 32]);
        conn.execute(
            "INSERT INTO ext_zally_pending_pczt_inputs \
                 (lock_owner, pool_code, tx_id_bytes, output_index) \
             VALUES (?1, ?2, ?3, 0)",
            rusqlite::params![
                unrecorded.as_bytes().as_slice(),
                PENDING_PCZT_POOL_IRONWOOD,
                [0x43_u8; 32].as_slice()
            ],
        )
        .map_err(|err| map_sqlite_error(&err))?;

        assert_eq!(find_pending_pczt_account(&conn, disagreeing)?, None);
        assert_eq!(find_pending_pczt_account(&conn, unrecorded)?, None);
        Ok(())
    }

    fn pending_pczt_account(byte: u8) -> PendingPcztAccount {
        PendingPcztAccount {
            account_id: AccountId::from_uuid(Uuid::from_bytes([byte; 16])),
            account_uuid: AccountUuid::from_uuid(Uuid::from_bytes([byte.wrapping_add(1); 16])),
        }
    }

    #[test]
    fn unexpired_pending_pczt_locks_list_the_latest_holder_first_and_skip_unrecorded_expiry()
    -> Result<(), StorageError> {
        let conn = ledger_in_memory().map_err(|err| map_sqlite_error(&err))?;
        let input = OutputRef::new(
            zcash_protocol::TxId::from_bytes([0x41; 32]),
            PoolType::Shielded(ShieldedPool::Orchard),
            0,
        );
        let earlier_owner = LockOwner::new([0x01; 32]);
        let later_owner = LockOwner::new([0x02; 32]);
        let account = pending_pczt_account(0x51);
        record_pending_pczt_inputs(&conn, account, earlier_owner, &[input], 150.into())?;
        record_pending_pczt_inputs(&conn, account, later_owner, &[input], u32::MAX.into())?;
        conn.execute(
            "INSERT INTO ext_zally_pending_pczt_inputs \
                 (lock_owner, pool_code, tx_id_bytes, output_index) \
             VALUES (?1, ?2, ?3, 0)",
            rusqlite::params![
                [0x03_u8; 32].as_slice(),
                PENDING_PCZT_POOL_ORCHARD,
                [0x41_u8; 32].as_slice()
            ],
        )
        .map_err(|err| map_sqlite_error(&err))?;

        let owners = find_unexpired_pending_pczt_input_locks(&conn, 10.into())?
            .into_iter()
            .map(|lock| lock.lock_owner)
            .collect::<Vec<_>>();
        assert_eq!(
            owners,
            [later_owner, earlier_owner],
            "the latest expiry comes first, and a row without one is never relocked"
        );
        Ok(())
    }

    #[test]
    fn extracted_pczt_inputs_stay_reserved_through_the_transaction_expiry()
    -> Result<(), StorageError> {
        let conn = ledger_with_spend_records_in_memory().map_err(|err| map_sqlite_error(&err))?;
        let sapling_input = |byte: u8| {
            OutputRef::new(
                zcash_protocol::TxId::from_bytes([byte; 32]),
                PoolType::Shielded(ShieldedPool::Sapling),
                0,
            )
        };
        let expiring_owner = LockOwner::new([0x05; 32]);
        let never_expiring_owner = LockOwner::new([0x06; 32]);
        let account = pending_pczt_account(0x51);
        record_pending_pczt_inputs(
            &conn,
            account,
            expiring_owner,
            &[sapling_input(0x51)],
            200.into(),
        )?;
        record_pending_pczt_inputs(
            &conn,
            account,
            never_expiring_owner,
            &[sapling_input(0x52)],
            200.into(),
        )?;
        record_extracted_pczt_inputs(
            &conn,
            None,
            expiring_owner,
            TxId::from_bytes([0x61; 32]),
            150,
        )?;
        record_extracted_pczt_inputs(
            &conn,
            None,
            never_expiring_owner,
            TxId::from_bytes([0x62; 32]),
            0,
        )?;

        for owner in [expiring_owner, never_expiring_owner] {
            assert_eq!(
                find_pending_pczt_inputs(&conn, owner)?,
                [] as [OutputRef; 0],
                "abandonment finds no input of an extracted PCZT to release"
            );
            delete_pending_pczt_inputs(&conn, owner)?;
        }
        let unexpired_locks = |tip_height: u32| {
            find_unexpired_pending_pczt_input_locks(&conn, tip_height.into()).map(|locks| {
                locks
                    .into_iter()
                    .map(|lock| (lock.lock_owner, u32::from(lock.lock_expiry_height)))
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            unexpired_locks(149)?,
            [(never_expiring_owner, u32::MAX), (expiring_owner, 150)],
            "each reservation outlives abandonment and ends at its transaction's expiry"
        );
        assert_eq!(unexpired_locks(150)?, [(never_expiring_owner, u32::MAX)]);
        Ok(())
    }

    #[test]
    fn an_extraction_after_abandonment_reserves_the_outputs_its_transaction_spends()
    -> Result<(), StorageError> {
        let conn = ledger_with_spend_records_in_memory().map_err(|err| map_sqlite_error(&err))?;
        let account = pending_pczt_account(0x54);
        conn.execute(
            "INSERT INTO accounts (id, uuid) VALUES (1, ?1)",
            [account.account_uuid.expose_uuid().as_bytes().as_slice()],
        )
        .map_err(|err| map_sqlite_error(&err))?;
        let output = |pool, byte: u8, output_index| {
            OutputRef::new(
                zcash_protocol::TxId::from_bytes([byte; 32]),
                pool,
                output_index,
            )
        };
        let sapling_input = output(PoolType::Shielded(ShieldedPool::Sapling), 0x41, 0);
        let orchard_input = output(PoolType::Shielded(ShieldedPool::Orchard), 0x41, 1);
        let transparent_input = output(PoolType::Transparent, 0x42, 0);
        let unspent_output = output(PoolType::Shielded(ShieldedPool::Sapling), 0x43, 0);
        let expiring_tx_id = TxId::from_bytes([0x61; 32]);
        let never_expiring_tx_id = TxId::from_bytes([0x62; 32]);
        let spendless_tx_id = TxId::from_bytes([0x63; 32]);
        for (spent, spending_tx_id) in [
            (sapling_input, expiring_tx_id),
            (orchard_input, expiring_tx_id),
            (transparent_input, never_expiring_tx_id),
        ] {
            record_wallet_spend(&conn, &spent, spending_tx_id)
                .map_err(|err| map_sqlite_error(&err))?;
        }
        let abandoned_owner = LockOwner::new([0x07; 32]);
        let never_expiring_owner = LockOwner::new([0x08; 32]);
        let spendless_owner = LockOwner::new([0x09; 32]);
        let later_owner = LockOwner::new([0x0a; 32]);
        for (owner, inputs) in [
            (abandoned_owner, &[sapling_input, orchard_input][..]),
            (spendless_owner, &[unspent_output][..]),
        ] {
            record_pending_pczt_inputs(&conn, account, owner, inputs, 140.into())?;
            delete_pending_pczt_inputs(&conn, owner)?;
        }
        record_pending_pczt_inputs(&conn, account, later_owner, &[sapling_input], 300.into())?;

        for (owner, tx_id, expiry_height) in [
            (abandoned_owner, expiring_tx_id, 150),
            (never_expiring_owner, never_expiring_tx_id, 0),
            (spendless_owner, spendless_tx_id, 150),
        ] {
            record_extracted_pczt_inputs(&conn, Some(account), owner, tx_id, expiry_height)?;
        }
        assert_eq!(find_pending_pczt_account(&conn, spendless_owner)?, None);
        assert_eq!(
            find_pending_pczt_inputs(&conn, later_owner)?,
            [sapling_input],
            "another PCZT keeps its own reservation of an input both select"
        );
        for owner in [abandoned_owner, never_expiring_owner] {
            assert_eq!(find_pending_pczt_account(&conn, owner)?, Some(account));
            assert_eq!(
                find_pending_pczt_inputs(&conn, owner)?,
                [] as [OutputRef; 0],
                "abandonment finds no input of an extracted PCZT to release"
            );
        }
        let locks = reserved_pczt_inputs(&conn, 149)?;
        assert_eq!(
            locks,
            [
                (abandoned_owner, sapling_input, 150),
                (abandoned_owner, orchard_input, 150),
                (never_expiring_owner, transparent_input, u32::MAX),
                (later_owner, sapling_input, 300),
            ],
            "each extraction reserves exactly the outputs its stored transaction spends, \
             through the transaction's expiry, under its own lock owner"
        );
        Ok(())
    }

    fn reserved_pczt_inputs(
        conn: &rusqlite::Connection,
        tip_height: u32,
    ) -> Result<Vec<(LockOwner, OutputRef, u32)>, StorageError> {
        let mut locks = find_unexpired_pending_pczt_input_locks(conn, tip_height.into())?
            .into_iter()
            .map(|lock| {
                (
                    lock.lock_owner,
                    lock.input,
                    u32::from(lock.lock_expiry_height),
                )
            })
            .collect::<Vec<_>>();
        locks.sort_unstable();
        Ok(locks)
    }

    #[test]
    fn map_scan_error_classifies_commitment_tree_conflict() {
        let address = incrementalmerkletree::Address::from_parts(0.into(), 0);
        let err: TestChainError = zcash_client_backend::data_api::chain::error::Error::Wallet(
            SqliteClientError::CommitmentTree(ShardTreeError::Insert(InsertionError::Conflict(
                address,
            ))),
        );
        let mapped = map_scan_error(&err);
        assert!(
            matches!(&mapped, StorageError::CommitmentTreeConflict { .. }),
            "a shard-tree insertion conflict must map to CommitmentTreeConflict: {mapped:?}"
        );
        assert_eq!(mapped.posture(), FailurePosture::NotRetryable);
    }

    #[test]
    fn map_scan_error_classifies_put_blocks_commitment_tree_conflict() {
        let address = incrementalmerkletree::Address::from_parts(0.into(), 0);
        let start = zcash_protocol::consensus::BlockHeight::from_u32(1);
        let end = zcash_protocol::consensus::BlockHeight::from_u32(2);
        let err: TestChainError = zcash_client_backend::data_api::chain::error::Error::Wallet(
            SqliteClientError::PutBlocksCommitmentTree {
                pool: zcash_protocol::ShieldedPool::Orchard,
                block_range: start..end,
                error: ShardTreeError::Insert(InsertionError::Conflict(address)),
            },
        );
        let mapped = map_scan_error(&err);
        assert!(
            matches!(&mapped, StorageError::CommitmentTreeConflict { .. }),
            "a put_blocks shard-tree insertion conflict must map to CommitmentTreeConflict: {mapped:?}"
        );
        assert_eq!(mapped.posture(), FailurePosture::NotRetryable);
    }

    /// Upstream reports a tree conflict as a continuity error, but only a rebuild cures it.
    #[test]
    fn map_scan_error_separates_a_scanner_tree_conflict_from_a_reorg() {
        use zcash_client_backend::data_api::chain::error::Error as ChainError;
        use zcash_client_backend::scanning::ScanError;

        let at_height = zcash_protocol::consensus::BlockHeight::from_u32(7);
        let conflict: TestChainError = ChainError::Scan(ScanError::CommitmentTreeConflict {
            pool: zcash_protocol::ShieldedPool::Ironwood,
            at_height,
            address: incrementalmerkletree::Address::from_parts(0.into(), 0),
        });
        assert!(matches!(
            map_scan_error(&conflict),
            StorageError::CommitmentTreeConflict { .. }
        ));

        let replaced_block: TestChainError = ChainError::Scan(ScanError::BlockHashMismatch {
            at_height,
            stored: zcash_primitives::block::BlockHash([1; 32]),
            scanned: zcash_primitives::block::BlockHash([2; 32]),
        });
        assert!(matches!(
            map_scan_error(&replaced_block),
            StorageError::ChainReorgDetected { at_height } if at_height.as_u32() == 7
        ));
    }

    #[test]
    fn map_scan_error_leaves_other_insertion_errors_opaque() {
        let err: TestChainError = zcash_client_backend::data_api::chain::error::Error::Wallet(
            SqliteClientError::CommitmentTree(ShardTreeError::Insert(InsertionError::TreeFull)),
        );
        assert!(
            matches!(map_scan_error(&err), StorageError::SqliteFailed { .. }),
            "non-conflict insertion errors must stay opaque sqlite failures"
        );
    }

    #[test]
    fn coinbase_safe_shielding_policy_requires_100_confirmations_with_no_zero_conf() {
        let policy = coinbase_safe_shielding_policy(0);
        assert!(
            !policy.allow_zero_conf_shielding(),
            "shielding policy must disable zero-conf so the min_confirmations SQL filter actually fires; otherwise the immature-coinbase tx_index check is the only line of defense and it silently no-ops when chain-source-ingested UTXOs leave tx_index NULL"
        );
        assert_eq!(
            u32::from(policy.untrusted()),
            100,
            "untrusted confirmations must equal Zcash's COINBASE_MATURITY (100) so the SQL clause target_height - mined_height >= :min_confirmations rejects any immature coinbase even when the per-row tx_index filter is unreliable"
        );
    }

    #[test]
    fn coinbase_safe_shielding_policy_counts_maturity_from_the_lower_source_tip() {
        assert_eq!(
            u32::from(coinbase_safe_shielding_policy(255).untrusted()),
            355
        );
        assert_eq!(
            u32::from(coinbase_safe_shielding_policy(u32::MAX).untrusted()),
            u32::MAX
        );
        assert_eq!(u32::from(coinbase_safe_shielding_policy(255).trusted()), 3);
    }

    #[test]
    fn source_lag_counts_only_a_source_below_the_wallet_tip() {
        let wallet_tip = Some(zcash_protocol::consensus::BlockHeight::from_u32(4_602_663));
        assert_eq!(
            compute_source_lag_blocks(wallet_tip, Some(BlockHeight::from(4_602_408))),
            255
        );
        assert_eq!(
            compute_source_lag_blocks(wallet_tip, Some(BlockHeight::from(4_602_700))),
            0
        );
        assert_eq!(compute_source_lag_blocks(wallet_tip, None), 0);
        assert_eq!(
            compute_source_lag_blocks(None, Some(BlockHeight::from(10))),
            0
        );
    }

    #[test]
    fn output_only_bundle_can_anchor_an_empty_pool()
    -> Result<(), ShardTreeError<std::convert::Infallible>> {
        use shardtree::store::memory::MemoryShardStore;

        let mut tree: ShardTree<MemoryShardStore<SaplingNode, u32>, 4, 3> =
            ShardTree::new(MemoryShardStore::empty(), 100);
        let anchor_height = 27;
        assert_eq!(tree.root_at_checkpoint_id(&anchor_height)?, None);

        ensure_proposal_tree_checkpoint(&mut tree, anchor_height, 0)?;

        assert!(
            tree.root_at_checkpoint_id(&anchor_height)?.is_some(),
            "an empty pool needs its canonical empty root at the proposal anchor height"
        );
        Ok(())
    }

    #[test]
    fn output_only_bundle_can_anchor_a_non_empty_pool()
    -> Result<(), ShardTreeError<std::convert::Infallible>> {
        use incrementalmerkletree::Hashable as _;
        use incrementalmerkletree::Retention;
        use shardtree::store::memory::MemoryShardStore;

        let mut tree: ShardTree<MemoryShardStore<SaplingNode, u32>, 4, 3> =
            ShardTree::new(MemoryShardStore::empty(), 100);
        tree.append(SaplingNode::empty_leaf(), Retention::Ephemeral)?;
        let anchor_height = 27;
        assert_eq!(tree.root_at_checkpoint_id(&anchor_height)?, None);

        ensure_proposal_tree_checkpoint(&mut tree, anchor_height, 1)?;

        assert!(
            tree.root_at_checkpoint_id(&anchor_height)?.is_some(),
            "a scanned non-empty pool needs a checkpoint at the proposal anchor height"
        );
        Ok(())
    }
}
