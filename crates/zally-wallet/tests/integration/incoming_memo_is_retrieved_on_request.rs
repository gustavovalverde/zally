//! The memo of a shielded receive another wallet paid is retrieved only when asked for.
//!
//! Compact blocks carry no memos, so a scanned receive has none. A caller that needs it asks
//! the chain source for the receive's full transaction, which reveals interest in that
//! transaction; sync never asks. The wallet stores the transaction as a receive, never as its
//! own send, and only when the source holds it in the very block the wallet recorded and it
//! carries the scanned note at the receive's output.

use std::str::FromStr as _;
use std::sync::Arc;

use async_trait::async_trait;
use zally_chain::{
    BlockHeightRange, ChainEpoch, ChainEventEnvelopeStream, ChainEventStreamStart, ChainSource,
    ChainSourceError, CompactBlockStream, FailurePosture, MinedTransaction, ShieldedPool,
    SubtreeIndex, SubtreeRoot, TransactionParseError, TransactionStatus, TransparentUtxo,
};
use zally_core::{
    AccountId, BlockHeight, CompactSaplingOutput, CompactSaplingSpend, CompactTransaction,
    IdempotencyKey, Memo, Network, PaymentRecipient, TreeStateArtifact, TxId, Zatoshis,
};
use zally_keys::{AgeFileSealing, AgeFileSealingOptions};
use zally_storage::{Sqlite, SqliteOptions, StorageError, WalletStorage as _};
use zally_testkit::MockChainSource;
use zally_wallet::{
    AccountBalance, SendPaymentPlan, ShieldedReceiveMemo, ShieldedReceiveRecord,
    TransactionHistoryPage, TransactionHistoryRequest, Wallet, WalletError, WalletOptions,
};
use zcash_keys::address::Address;
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::BranchId;

use super::reorg_fixtures::{
    ChainWallet, FixtureError, PRE_FUNDING_TIP_HEIGHT, SPEND_TIP_HEIGHT, chain_wallet_with_options,
    funded_chain, sapling_trees_after, sync_to_tip, transaction_id_submitter,
};

const MEMO_TEXT: &str = "invoice 4417";
const PAYMENT_ZAT: u64 = 50_000;
/// Height at which the recipient's chain mines the payment.
const PAYMENT_HEIGHT: u32 = 20;
/// Tip of the recipient's chain once the payment has two blocks above it.
const RECIPIENT_TIP_HEIGHT: u32 = PAYMENT_HEIGHT + 2;
/// Memo lookup timeout of the wallet whose source never answers the lookup.
const STALLED_LOOKUP_TIMEOUT_MS: u64 = 250;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_received_memo_is_retrieved_only_on_request_and_survives_a_reopen()
-> Result<(), FixtureError> {
    let paid = PaidRecipient::new().await?;
    let base = &paid.recipient;
    let output_index = u16::try_from(paid.receive.output_index)
        .map_err(|_| FixtureError::Fixture("output index overflows u16"))?;

    assert_eq!(paid.memo().await?, ShieldedReceiveMemo::NotRetrieved);
    assert_eq!(
        base.wallet
            .read_text_memo(paid.payment_tx_id, output_index)
            .await?,
        None
    );
    assert!(
        base.chain_handle.mined_transaction_requests().is_empty(),
        "sync never asks the source for a transaction"
    );

    let balance = base.wallet.get_account_balance(base.account_id).await?;
    paid.serve_payment_bytes(paid.payment_bytes.clone());
    assert_eq!(paid.sync_memo(base.chain.as_ref()).await?, expected_memo());
    assert_eq!(paid.sync_memo(base.chain.as_ref()).await?, expected_memo());
    assert_eq!(
        base.wallet.get_account_balance(base.account_id).await?,
        balance
    );
    assert_eq!(
        base.chain_handle.mined_transaction_requests(),
        vec![paid.payment_tx_id],
        "a held memo answers from storage"
    );
    assert_eq!(
        base.wallet
            .read_text_memo(paid.payment_tx_id, output_index)
            .await?
            .as_deref(),
        Some(MEMO_TEXT)
    );
    assert!(
        base.storage
            .list_pending_broadcast_transactions()
            .await?
            .is_empty(),
        "a received transaction is not the wallet's broadcast"
    );
    let receives = base.wallet.list_shielded_receives(base.account_id).await?;
    assert_eq!(receives, vec![paid.receive], "the receive is unchanged");

    let reopened = paid.reopen().await?;
    assert_eq!(
        reopened
            .wallet
            .get_shielded_receive_memo(reopened.account_id, &reopened.receive)
            .await?,
        ShieldedReceiveMemo::Text(MEMO_TEXT.to_owned())
    );
    reopened
        .storage
        .revert_blocks_above(reopened.tree_state_below_payment().await?, None)
        .await?;
    assert!(
        reopened
            .storage
            .list_reverted_broadcasts()
            .await?
            .is_empty(),
        "a rewind never reports a received transaction as a reverted broadcast"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memo_lookup_refuses_a_receive_or_bytes_it_cannot_match_and_stores_nothing()
-> Result<(), FixtureError> {
    let paid = PaidRecipient::new().await?;
    let base = &paid.recipient;
    paid.serve_payment_bytes(paid.payment_bytes.clone());

    for (scope, receive) in paid.receives_outside_the_account() {
        let refused = base
            .wallet
            .sync_shielded_receive_memo(base.account_id, &receive, base.chain.as_ref())
            .await;
        assert!(
            matches!(refused, Err(WalletError::ShieldedReceiveNotFound { tx_id })
                if tx_id == paid.payment_tx_id),
            "{scope}: {refused:?}"
        );
    }
    let other_account = base
        .wallet
        .sync_shielded_receive_memo(paid.sender_account_id, &paid.receive, base.chain.as_ref())
        .await;
    assert!(
        matches!(other_account, Err(WalletError::AccountNotFound)),
        "{other_account:?}"
    );
    let testnet = MockChainSource::new(Network::Testnet);
    let other_network = paid.sync_memo(&testnet).await;
    assert!(
        matches!(other_network, Err(WalletError::NetworkMismatch { .. })),
        "{other_network:?}"
    );
    assert!(
        base.chain_handle.mined_transaction_requests().is_empty(),
        "a receive the account does not hold is never asked for"
    );

    paid.serve_payment_bytes(paid.other_transaction_bytes.clone());
    let another_transaction = paid.sync_memo(base.chain.as_ref()).await;
    assert!(
        matches!(
            &another_transaction,
            Err(WalletError::ChainSource(
                ChainSourceError::MalformedTransaction {
                    source: TransactionParseError::TransactionIdMismatch { .. },
                    ..
                }
            ))
        ),
        "{another_transaction:?}"
    );
    let mut padded_bytes = paid.payment_bytes.clone();
    padded_bytes.push(0);
    paid.serve_payment_bytes(padded_bytes);
    let padded = paid.sync_memo(base.chain.as_ref()).await;
    assert!(
        matches!(
            &padded,
            Err(WalletError::ChainSource(
                ChainSourceError::MalformedTransaction {
                    source: TransactionParseError::TrailingBytes {
                        trailing_byte_count: 1
                    },
                    ..
                }
            ))
        ),
        "{padded:?}"
    );
    assert_eq!(paid.memo().await?, ShieldedReceiveMemo::NotRetrieved);

    paid.serve_payment_bytes(paid.payment_bytes.clone());
    assert_eq!(paid.sync_memo(base.chain.as_ref()).await?, expected_memo());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memo_lookup_refuses_a_receive_its_compact_block_misplaced_and_stores_nothing()
-> Result<(), FixtureError> {
    let paid =
        PaidRecipient::paid_with(CompactOutputOrder::Reversed, WalletOptions::default()).await?;
    let base = &paid.recipient;
    assert_ne!(
        paid.receive.output_index, paid.paid_output_index,
        "the scan records the receive at another output of the payment"
    );
    paid.serve_payment_bytes(paid.payment_bytes.clone());
    let before = paid.observe().await?;
    assert_eq!(before.memo, ShieldedReceiveMemo::NotRetrieved);
    assert!(before.text_memos.iter().all(Option::is_none), "{before:?}");

    let misplaced = paid.sync_memo(base.chain.as_ref()).await;
    let Err(error) = misplaced else {
        return Err(FixtureError::Fixture("a misplaced receive answered"));
    };
    assert!(
        matches!(
            &error,
            WalletError::Storage(StorageError::ShieldedReceiveTransactionMismatch { tx_id, .. })
                if *tx_id == paid.payment_tx_id
        ),
        "{error:?}"
    );
    assert_eq!(error.posture(), FailurePosture::RequiresOperator);
    assert_eq!(
        base.chain_handle.mined_transaction_requests(),
        vec![paid.payment_tx_id]
    );
    assert_eq!(
        paid.observe().await?,
        before,
        "a refused lookup stores nothing"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memo_lookup_against_a_source_without_transaction_bytes_reports_it()
-> Result<(), FixtureError> {
    let paid = PaidRecipient::new().await?;
    let base = &paid.recipient;

    let unavailable = paid.sync_memo(base.chain.as_ref()).await;
    let Err(error) = unavailable else {
        return Err(FixtureError::Fixture("a source without bytes answered"));
    };
    assert!(
        matches!(
            error,
            WalletError::ChainSource(ChainSourceError::TransactionBytesUnavailable { tx_id })
                if tx_id == paid.payment_tx_id
        ),
        "{error:?}"
    );
    assert_eq!(error.posture(), FailurePosture::RequiresOperator);
    assert_eq!(paid.memo().await?, ShieldedReceiveMemo::NotRetrieved);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memo_lookup_stores_nothing_when_the_source_holds_the_receive_in_another_block()
-> Result<(), FixtureError> {
    let paid = PaidRecipient::new().await?;
    let base = &paid.recipient;
    paid.serve_payment_bytes(paid.payment_bytes.clone());

    base.chain_handle.reorg_silently(
        BlockHeight::from(PAYMENT_HEIGHT),
        BlockHeight::from(RECIPIENT_TIP_HEIGHT),
    );
    let unmined = paid.sync_memo(base.chain.as_ref()).await;
    paid.assert_diverged(unmined)?;

    paid.mine_payment()?;
    let reorged = paid.sync_memo(base.chain.as_ref()).await;
    paid.assert_diverged(reorged)?;
    assert_eq!(paid.memo().await?, ShieldedReceiveMemo::NotRetrieved);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memo_lookup_timeout_leaves_the_receive_available_for_retry() -> Result<(), FixtureError>
{
    let paid = PaidRecipient::paid_with(
        CompactOutputOrder::AsMined,
        WalletOptions::default().with_source_lookup_timeout_ms(STALLED_LOOKUP_TIMEOUT_MS),
    )
    .await?;
    let base = &paid.recipient;
    paid.serve_payment_bytes(paid.payment_bytes.clone());
    let stalled = LookupChain {
        inner: Arc::clone(&base.chain),
        during_lookup: DuringLookup::Stall,
    };
    let lookup = tokio::time::timeout(std::time::Duration::from_secs(5), paid.sync_memo(&stalled))
        .await
        .map_err(|_| FixtureError::Fixture("the memo lookup ignored its timeout"))?;
    let Err(error) = lookup else {
        return Err(FixtureError::Fixture("the stalled source returned a memo"));
    };
    assert!(matches!(
        error,
        WalletError::ChainSource(ChainSourceError::Unavailable { .. })
    ));
    assert_eq!(error.posture(), FailurePosture::Retryable);
    assert_eq!(
        base.chain_handle.mined_transaction_requests(),
        vec![paid.payment_tx_id]
    );
    assert_eq!(paid.memo().await?, ShieldedReceiveMemo::NotRetrieved);
    assert_eq!(paid.sync_memo(base.chain.as_ref()).await?, expected_memo());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_rewind_during_the_memo_lookup_stores_nothing() -> Result<(), FixtureError> {
    let paid = PaidRecipient::new().await?;
    let base = &paid.recipient;
    paid.serve_payment_bytes(paid.payment_bytes.clone());
    let rewinding = LookupChain {
        inner: Arc::clone(&base.chain),
        during_lookup: DuringLookup::Rewind(Box::new(base.storage.clone())),
    };

    let rewound = paid.sync_memo(&rewinding).await;
    paid.assert_diverged(rewound)?;
    let unmined = paid.memo().await;
    assert!(
        matches!(unmined, Err(WalletError::ShieldedReceiveNotFound { .. })),
        "the rewind un-mined the receive: {unmined:?}"
    );

    sync_to_tip(&base.wallet, base.chain.as_ref()).await?;
    let receive = paid.find_receive().await?;
    assert_eq!(receive, paid.receive, "the rescan records the same receive");
    assert_eq!(paid.sync_memo(base.chain.as_ref()).await?, expected_memo());
    Ok(())
}

/// A recipient wallet holding a Sapling receive from another wallet's payment with a text
/// memo, synced past the payment on its own chain.
struct PaidRecipient {
    recipient: ChainWallet,
    sender_account_id: AccountId,
    payment: Transaction,
    payment_bytes: Vec<u8>,
    payment_tx_id: TxId,
    /// Bytes of a transaction other than the payment: the sender's own funding.
    other_transaction_bytes: Vec<u8>,
    receive: ShieldedReceiveRecord,
    /// Index of the payment's Sapling output that pays the recipient.
    paid_output_index: u32,
}

/// What the recipient wallet reports about its account and the payment.
#[derive(Debug, PartialEq)]
struct RecipientState {
    balance: AccountBalance,
    receives: Vec<ShieldedReceiveRecord>,
    memo: ShieldedReceiveMemo,
    /// Text memo the wallet reads at each Sapling output of the payment.
    text_memos: Vec<Option<String>>,
    history: TransactionHistoryPage,
}

/// Order in which the recipient's source serves the payment's Sapling outputs.
#[derive(Clone, Copy)]
enum CompactOutputOrder {
    /// The order the payment carries them in.
    AsMined,
    /// Reversed, with commitment trees that agree with that order, as a source that
    /// misplaces compact outputs would serve them.
    Reversed,
}

impl CompactOutputOrder {
    /// Index in the payment of the output served at `served_index` of `output_count`.
    fn mined_index(self, served_index: u32, output_count: usize) -> Result<u32, FixtureError> {
        match self {
            Self::AsMined => Ok(served_index),
            Self::Reversed => u32::try_from(output_count)
                .ok()
                .and_then(|count| count.checked_sub(served_index.saturating_add(1)))
                .ok_or(FixtureError::Fixture("served output index out of range")),
        }
    }
}

impl PaidRecipient {
    async fn new() -> Result<Self, FixtureError> {
        Self::paid_with(CompactOutputOrder::AsMined, WalletOptions::default()).await
    }

    async fn paid_with(
        order: CompactOutputOrder,
        options: WalletOptions,
    ) -> Result<Self, FixtureError> {
        let sender = funded_chain(PRE_FUNDING_TIP_HEIGHT).await?;
        let sender_base = &sender.base;
        sender_base
            .chain_handle
            .advance_tip(BlockHeight::from(SPEND_TIP_HEIGHT));
        sync_to_tip(&sender_base.wallet, sender_base.chain.as_ref()).await?;

        let recipient = chain_wallet_with_options(PAYMENT_HEIGHT - 1, options).await?;
        let sapling_receiver = sapling_receiver_of(&recipient).await?;
        let network = recipient.network;
        let submitter = transaction_id_submitter(network);
        let mut plan = SendPaymentPlan::conventional(
            sender_base.account_id,
            IdempotencyKey::try_from("memo-payment-0001")
                .map_err(|_| FixtureError::Fixture("idempotency key"))?,
            PaymentRecipient::SaplingAddress {
                encoded: Address::Sapling(Box::new(sapling_receiver))
                    .encode(&network.to_parameters()),
                network,
            },
            Zatoshis::try_from(PAYMENT_ZAT).map_err(|_| FixtureError::Fixture("payment amount"))?,
            &submitter,
        );
        plan.memo =
            Some(Memo::from_str(MEMO_TEXT).map_err(|_| FixtureError::Fixture("memo text"))?);
        let outcome = sender_base.wallet.send_payment(plan).await?;
        let payment_bytes = submitter
            .handle()
            .submitted_bytes()
            .pop()
            .ok_or(FixtureError::Fixture("the payment was not submitted"))?;
        let payment = Transaction::read(payment_bytes.as_slice(), BranchId::Nu7)?;
        let payment_tx_id = TxId::from_bytes(*payment.txid().as_ref());
        if outcome.tx_id() != payment_tx_id {
            return Err(FixtureError::Fixture(
                "submitted bytes differ from the send",
            ));
        }
        let mut other_transaction_bytes = Vec::new();
        sender.shielding.write(&mut other_transaction_bytes)?;

        mine_payment(&recipient, &payment, order)?;
        recipient
            .chain_handle
            .advance_tip(BlockHeight::from(RECIPIENT_TIP_HEIGHT));
        sync_to_tip(&recipient.wallet, recipient.chain.as_ref()).await?;
        let receive = find_receive(&recipient, payment_tx_id).await?;
        let paid_output_index =
            order.mined_index(receive.output_index, sapling_output_count(&payment))?;
        let sent_index = u16::try_from(paid_output_index)
            .map_err(|_| FixtureError::Fixture("output index overflows u16"))?;
        assert_eq!(
            sender_base
                .wallet
                .read_text_memo(payment_tx_id, sent_index)
                .await?
                .as_deref(),
            Some(MEMO_TEXT),
            "the sender can still read the memo it attached"
        );
        Ok(Self {
            recipient,
            sender_account_id: sender_base.account_id,
            payment,
            payment_bytes,
            payment_tx_id,
            other_transaction_bytes,
            receive,
            paid_output_index,
        })
    }

    fn mine_payment(&self) -> Result<(), FixtureError> {
        mine_payment(&self.recipient, &self.payment, CompactOutputOrder::AsMined)
    }

    async fn find_receive(&self) -> Result<ShieldedReceiveRecord, FixtureError> {
        find_receive(&self.recipient, self.payment_tx_id).await
    }

    /// The same receive named by a pool, an output, or a height the account holds no note
    /// at, each labelled for assertion messages.
    fn receives_outside_the_account(&self) -> Vec<(&'static str, ShieldedReceiveRecord)> {
        let mut other_pool = self.receive;
        other_pool.pool = ShieldedPool::Orchard;
        let mut other_output = self.receive;
        other_output.output_index ^= 1;
        let mut other_height = self.receive;
        other_height.mined_height = BlockHeight::from(PAYMENT_HEIGHT + 1);
        vec![
            ("another pool", other_pool),
            ("another output", other_output),
            ("another height", other_height),
        ]
    }

    fn serve_payment_bytes(&self, raw_tx_bytes: Vec<u8>) {
        self.recipient
            .chain_handle
            .serve_transaction_bytes(self.payment_tx_id, raw_tx_bytes);
    }

    async fn sync_memo(&self, chain: &dyn ChainSource) -> Result<ShieldedReceiveMemo, WalletError> {
        let base = &self.recipient;
        base.wallet
            .sync_shielded_receive_memo(base.account_id, &self.receive, chain)
            .await
    }

    async fn memo(&self) -> Result<ShieldedReceiveMemo, WalletError> {
        let base = &self.recipient;
        base.wallet
            .get_shielded_receive_memo(base.account_id, &self.receive)
            .await
    }

    async fn observe(&self) -> Result<RecipientState, FixtureError> {
        let base = &self.recipient;
        let mut text_memos = Vec::new();
        for output_index in 0..sapling_output_count(&self.payment) {
            let output_index = u16::try_from(output_index)
                .map_err(|_| FixtureError::Fixture("output index overflows u16"))?;
            text_memos.push(
                base.wallet
                    .read_text_memo(self.payment_tx_id, output_index)
                    .await?,
            );
        }
        Ok(RecipientState {
            balance: base.wallet.get_account_balance(base.account_id).await?,
            receives: base.wallet.list_shielded_receives(base.account_id).await?,
            memo: self.memo().await?,
            text_memos,
            history: base
                .wallet
                .list_transaction_history(
                    base.account_id,
                    TransactionHistoryRequest::first_page(
                        TransactionHistoryRequest::MAX_ENTRY_COUNT,
                    ),
                )
                .await?,
        })
    }

    fn assert_diverged(
        &self,
        lookup: Result<ShieldedReceiveMemo, WalletError>,
    ) -> Result<(), FixtureError> {
        let Err(error) = lookup else {
            return Err(FixtureError::Fixture("a diverged lookup answered"));
        };
        assert!(
            matches!(
                error,
                WalletError::ShieldedReceiveBlockDiverged { tx_id, mined_height }
                    if tx_id == self.payment_tx_id
                        && mined_height == BlockHeight::from(PAYMENT_HEIGHT)
            ),
            "{error:?}"
        );
        assert_eq!(error.posture(), FailurePosture::Restartable);
        Ok(())
    }

    /// Opens the recipient's wallet again from its database and sealed seed.
    async fn reopen(self) -> Result<ReopenedRecipient, FixtureError> {
        let ChainWallet {
            temp,
            wallet,
            storage,
            chain,
            network,
            ..
        } = self.recipient;
        drop(wallet);
        drop(storage);
        let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(temp.seed_path()));
        let storage = Sqlite::new(SqliteOptions::for_network(network, temp.db_path()));
        let (wallet, account_id) = Wallet::builder(network, sealing, storage.clone())
            .open()
            .await?;
        Ok(ReopenedRecipient {
            _temp: temp,
            wallet,
            storage,
            account_id,
            chain,
            receive: self.receive,
        })
    }
}

struct ReopenedRecipient {
    _temp: zally_testkit::TempWalletPath,
    wallet: Wallet,
    storage: Sqlite,
    account_id: AccountId,
    chain: Arc<MockChainSource>,
    receive: ShieldedReceiveRecord,
}

impl ReopenedRecipient {
    async fn tree_state_below_payment(&self) -> Result<TreeStateArtifact, FixtureError> {
        let epoch = self
            .chain
            .current_epoch()
            .await
            .map_err(WalletError::from)?;
        Ok(self
            .chain
            .tree_state_at(epoch, BlockHeight::from(PAYMENT_HEIGHT - 1))
            .await
            .map_err(WalletError::from)?)
    }
}

/// A Sapling receiver of the recipient. An address omits Sapling at a diversifier index that
/// yields no valid Sapling diversifier, so the fixture derives until one carries it.
async fn sapling_receiver_of(
    recipient: &ChainWallet,
) -> Result<sapling::PaymentAddress, FixtureError> {
    for _ in 0..128 {
        let address = recipient
            .wallet
            .derive_next_address(recipient.account_id)
            .await?;
        if let Some(receiver) = address.sapling() {
            return Ok(*receiver);
        }
    }
    Err(FixtureError::Fixture(
        "no derived address has a Sapling receiver",
    ))
}

fn expected_memo() -> ShieldedReceiveMemo {
    ShieldedReceiveMemo::Text(MEMO_TEXT.to_owned())
}

/// Mines `payment` at [`PAYMENT_HEIGHT`] on the recipient chain's current branch, serving its
/// Sapling outputs in `order`.
fn mine_payment(
    recipient: &ChainWallet,
    payment: &Transaction,
    order: CompactOutputOrder,
) -> Result<(), FixtureError> {
    let mut compact = compact_sapling_payment(payment)?;
    let mut trees = sapling_trees_after(&[payment])?;
    if matches!(order, CompactOutputOrder::Reversed) {
        compact.sapling_outputs.reverse();
        let bundle = payment
            .sapling_bundle()
            .ok_or(FixtureError::Fixture("the payment has no Sapling bundle"))?;
        let mut tree =
            incrementalmerkletree::frontier::CommitmentTree::<sapling::Node, 32>::empty();
        for output in bundle.shielded_outputs().iter().rev() {
            tree.append(sapling::Node::from_cmu(output.cmu()))
                .map_err(|()| FixtureError::Fixture("synthetic Sapling tree is full"))?;
        }
        trees.sapling_frontier_bytes.clear();
        zcash_primitives::merkle_tree::write_commitment_tree(
            &tree,
            &mut trees.sapling_frontier_bytes,
        )?;
    }
    recipient.chain_handle.mine_transactions(
        BlockHeight::from(PAYMENT_HEIGHT),
        vec![compact],
        trees,
    );
    Ok(())
}

fn sapling_output_count(payment: &Transaction) -> usize {
    payment
        .sapling_bundle()
        .map_or(0, |bundle| bundle.shielded_outputs().len())
}

/// The recipient's one Sapling receive from `payment_tx_id`, mined at [`PAYMENT_HEIGHT`] and
/// attributed to another wallet.
async fn find_receive(
    recipient: &ChainWallet,
    payment_tx_id: TxId,
) -> Result<ShieldedReceiveRecord, FixtureError> {
    let mut receives = recipient
        .wallet
        .list_shielded_receives(recipient.account_id)
        .await?
        .into_iter()
        .filter(|receive| receive.tx_id == payment_tx_id);
    match (receives.next(), receives.next()) {
        (Some(receive), None)
            if receive.pool == ShieldedPool::Sapling
                && receive.mined_height == BlockHeight::from(PAYMENT_HEIGHT)
                && !receive.is_change
                && !receive.spent_our_inputs =>
        {
            Ok(receive)
        }
        _ => Err(FixtureError::Fixture(
            "the recipient holds no single Sapling receive from the payment",
        )),
    }
}

/// Compact form of a payment that carries Sapling components only.
fn compact_sapling_payment(payment: &Transaction) -> Result<CompactTransaction, FixtureError> {
    if payment.orchard_bundle().is_some()
        || payment.ironwood_bundle().is_some()
        || payment.transparent_bundle().is_some()
    {
        return Err(FixtureError::Fixture(
            "the fixture serves Sapling payments only",
        ));
    }
    let bundle = payment
        .sapling_bundle()
        .ok_or(FixtureError::Fixture("the payment has no Sapling bundle"))?;
    let sapling_outputs = bundle
        .shielded_outputs()
        .iter()
        .map(|output| {
            let ciphertext_bytes: [u8; 52] = output.enc_ciphertext()[..52]
                .try_into()
                .map_err(|_| FixtureError::Fixture("Sapling ciphertext is too short"))?;
            Ok(CompactSaplingOutput {
                commitment_bytes: output.cmu().to_bytes(),
                ephemeral_key_bytes: output.ephemeral_key().0,
                ciphertext_bytes,
            })
        })
        .collect::<Result<Vec<_>, FixtureError>>()?;
    Ok(CompactTransaction {
        index: 1,
        tx_id: TxId::from_bytes(*payment.txid().as_ref()),
        fee_zat: None,
        sapling_spends: bundle
            .shielded_spends()
            .iter()
            .map(|spend| CompactSaplingSpend {
                nullifier_bytes: spend.nullifier().0,
            })
            .collect(),
        sapling_outputs,
        orchard_actions: Vec::new(),
        ironwood_actions: Vec::new(),
        transparent_inputs: Vec::new(),
        transparent_outputs: Vec::new(),
    })
}

struct LookupChain {
    inner: Arc<MockChainSource>,
    during_lookup: DuringLookup,
}

enum DuringLookup {
    Stall,
    Rewind(Box<Sqlite>),
}

#[async_trait]
impl ChainSource for LookupChain {
    fn network(&self) -> Network {
        self.inner.network()
    }

    async fn current_epoch(&self) -> Result<ChainEpoch, ChainSourceError> {
        self.inner.current_epoch().await
    }

    async fn compact_blocks(
        &self,
        chain_epoch: ChainEpoch,
        block_range: BlockHeightRange,
    ) -> Result<CompactBlockStream, ChainSourceError> {
        self.inner.compact_blocks(chain_epoch, block_range).await
    }

    async fn tree_state_at(
        &self,
        chain_epoch: ChainEpoch,
        block_height: BlockHeight,
    ) -> Result<TreeStateArtifact, ChainSourceError> {
        self.inner.tree_state_at(chain_epoch, block_height).await
    }

    async fn subtree_roots(
        &self,
        chain_epoch: ChainEpoch,
        pool: ShieldedPool,
        start_index: SubtreeIndex,
        max_count: u32,
    ) -> Result<Vec<SubtreeRoot>, ChainSourceError> {
        self.inner
            .subtree_roots(chain_epoch, pool, start_index, max_count)
            .await
    }

    async fn transaction_status(
        &self,
        chain_epoch: ChainEpoch,
        tx_id: TxId,
    ) -> Result<TransactionStatus, ChainSourceError> {
        self.inner.transaction_status(chain_epoch, tx_id).await
    }

    async fn mined_transaction(
        &self,
        chain_epoch: ChainEpoch,
        tx_id: TxId,
    ) -> Result<Option<MinedTransaction>, ChainSourceError> {
        let mined = self.inner.mined_transaction(chain_epoch, tx_id).await?;
        let DuringLookup::Rewind(storage) = &self.during_lookup else {
            return std::future::pending().await;
        };
        let chain_state = self
            .inner
            .tree_state_at(chain_epoch, BlockHeight::from(PAYMENT_HEIGHT - 1))
            .await?;
        storage
            .revert_blocks_above(chain_state, None)
            .await
            .map_err(|_| ChainSourceError::UnsupportedResponse {
                response: "the wallet rewind failed",
            })?;
        Ok(mined)
    }

    async fn transparent_utxos(
        &self,
        chain_epoch: ChainEpoch,
        script_pub_key_bytes: &[u8],
    ) -> Result<Vec<TransparentUtxo>, ChainSourceError> {
        self.inner
            .transparent_utxos(chain_epoch, script_pub_key_bytes)
            .await
    }

    async fn chain_event_envelopes(
        &self,
        start: ChainEventStreamStart,
    ) -> Result<ChainEventEnvelopeStream, ChainSourceError> {
        self.inner.chain_event_envelopes(start).await
    }

    async fn reorg_window_blocks(&self) -> Result<u32, ChainSourceError> {
        self.inner.reorg_window_blocks().await
    }
}
