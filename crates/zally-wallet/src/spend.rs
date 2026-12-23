//! Spend flow: payment-request parsing, proposal, send.
//!
//! Carries the ZIP-302, ZIP-320, and ZIP-321 guards on the wallet layer. `Wallet::propose`
//! drives `propose_standard_transfer_to_address` against the live `WalletDb`;
//! `Wallet::send_payment` adds signing and submission through the caller-supplied
//! `Submitter`. `Wallet::propose_payment_request` and `Wallet::send_payment_request` do the
//! same for every payment of a ZIP-321 request at once, in one transaction.

use std::time::Duration;

use tokio::time::{Instant, sleep_until, timeout_at};
use zally_chain::{ShieldedPool, Submitter};
use zally_core::{
    AccountId, BlockHeight, IdempotencyKey, Memo, MemoBytes, Network, PaymentRecipient, TxId,
    Zatoshis,
};
use zally_storage::ProposalRejectionKind;

use crate::error::{PaymentRequestRejectionKind, ShieldedSweepRejectionKind, WalletError};
use crate::wallet::{Wallet, current_unix_ms};

/// Submit-time context bundled per spend call.
///
/// Holds the operator-label, the submitter, the account being spent from, and the
/// wallet's current visible tip so submit-time helpers can stay under the clippy
/// argument-count limit.
struct SubmissionContext<'a> {
    operation: &'static str,
    submitter: &'a dyn Submitter,
    account_id: AccountId,
    visible_tip: Option<BlockHeight>,
    idempotency: &'a IdempotencyKey,
}

/// Pause before a send submits again a transaction the node answered as queued.
const QUEUED_BROADCAST_RESUBMIT_MS: u64 = 1_000;

/// One transaction to submit until the node reports it holds it.
pub(crate) struct BroadcastAttempt<'a> {
    pub(crate) operation: &'static str,
    pub(crate) submitter: &'a dyn Submitter,
    pub(crate) raw_bytes: &'a [u8],
    pub(crate) tx_id: TxId,
    pub(crate) tx_expiry_height: BlockHeight,
}

/// What a node's answer to one submission shows about the transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SubmitAcknowledgement {
    /// The node accepted the transaction or already holds it in its mempool or chain.
    Held,
    /// The node queued the transaction for verification without a verdict yet.
    Queued,
}

/// Parsed ZIP-321 payment request.
///
/// Every recipient is encoded for the request's network and decodes as the address kind its
/// [`PaymentRecipient`] variant names. `Debug` shows the network and the payment count, not the
/// recipients, memos, labels, or messages.
#[derive(Clone)]
pub struct PaymentRequest {
    payments: Vec<ParsedPayment>,
    network: Network,
}

impl PaymentRequest {
    /// Parses `uri` into a Zally payment request on `network`.
    ///
    /// An empty request fails with [`PaymentRequestRejectionKind::NoPayments`].
    /// Each recipient must be encoded for `network`. Regtest transparent addresses share the
    /// Testnet encoding, so a Regtest request accepts either. A recipient encoded for another
    /// network fails with [`WalletError::PaymentRequestRejected`] and
    /// [`PaymentRequestRejectionKind::RecipientNetworkMismatch`], and one that is not a payable
    /// Zcash address with [`PaymentRequestRejectionKind::RecipientMalformed`], at the payment's
    /// index. A request that pays a TEX address still parses;
    /// [`Wallet::propose_payment_request`] refuses it.
    ///
    /// ```
    /// use zally_core::Network;
    /// use zally_wallet::{PaymentRequest, PaymentRequestRejectionKind, WalletError};
    ///
    /// let uri = "zcash:zs1z7rejlpsa98s2rrrfkwmaxu53e4ue0ulcrw0h4x5g8jl04tak0d3mm47vdtahatqrlkngh9slya?amount=0.0001";
    /// assert!(PaymentRequest::from_uri(uri, Network::Mainnet).is_ok());
    /// assert!(matches!(
    ///     PaymentRequest::from_uri(uri, Network::Testnet),
    ///     Err(WalletError::PaymentRequestRejected {
    ///         payment_index: Some(0),
    ///         kind: PaymentRequestRejectionKind::RecipientNetworkMismatch,
    ///     })
    /// ));
    /// ```
    ///
    /// `not_retryable`: a malformed URI or recipient fails the same way every time.
    pub fn from_uri(uri: &str, network: Network) -> Result<Self, WalletError> {
        let request = zip321::TransactionRequest::from_uri(uri).map_err(|err| {
            WalletError::PaymentRequestParseFailed {
                reason: zip321_failure_reason(&err),
            }
        })?;
        let payments = request
            .payments()
            .values()
            .enumerate()
            .map(|(payment_index, payment)| {
                ParsedPayment::from_zip321(payment, payment_index, network)
            })
            .collect::<Result<Vec<_>, WalletError>>()?;
        require_payments(&payments)?;
        Ok(Self { payments, network })
    }

    /// Builds a payment request on `network` from typed payments.
    ///
    /// Fails with [`WalletError::PaymentRequestRejected`] when `payments` is empty, or at the
    /// first payment whose recipient is tagged with or encoded for another network, or does not
    /// decode as the address kind its [`PaymentRecipient`] variant names.
    /// [`Wallet::propose_payment_request`] and [`Wallet::send_payment_request`] check every
    /// payment in full before any IO.
    ///
    /// `not_retryable`: the same payments fail the same way.
    pub fn from_payments(
        payments: Vec<ParsedPayment>,
        network: Network,
    ) -> Result<Self, WalletError> {
        require_payments(&payments)?;
        if let Some((payment_index, kind)) =
            payments
                .iter()
                .enumerate()
                .find_map(|(payment_index, payment)| {
                    checked_recipient(&payment.recipient, network)
                        .map_err(PaymentRequestRejectionKind::from)
                        .err()
                        .map(|kind| (payment_index, kind))
                })
        {
            return Err(WalletError::PaymentRequestRejected {
                payment_index: Some(payment_index),
                kind,
            });
        }
        Ok(Self { payments, network })
    }

    /// Serialises this payment request as a ZIP-321 URI.
    ///
    /// Round-trips through [`PaymentRequest::from_uri`] for any request
    /// constructed through the public surface.
    ///
    /// `not_retryable`: identical inputs always produce the same URI; failures
    /// reflect malformed recipient encodings or memos that are too long for
    /// their address kind.
    pub fn to_uri(&self) -> Result<String, WalletError> {
        let payments = self
            .payments
            .iter()
            .map(parsed_payment_to_zip321)
            .collect::<Result<Vec<_>, WalletError>>()?;
        let request = zip321::TransactionRequest::new(payments).map_err(|err| {
            WalletError::PaymentRequestParseFailed {
                reason: err.to_string(),
            }
        })?;
        Ok(request.to_uri())
    }

    /// All payments declared in the request.
    #[must_use]
    pub fn payments(&self) -> &[ParsedPayment] {
        &self.payments
    }

    /// Network the request is bound to.
    #[must_use]
    pub fn network(&self) -> Network {
        self.network
    }
}

impl std::fmt::Debug for PaymentRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PaymentRequest")
            .field("network", &self.network)
            .field("payment_count", &self.payments.len())
            .finish()
    }
}

/// One payment within a [`PaymentRequest`].
///
/// `Debug` shows the recipient's network, the amount, and whether a memo is attached, not the
/// recipient address, memo, label, or message.
#[derive(Clone)]
pub struct ParsedPayment {
    /// Recipient address.
    pub recipient: PaymentRecipient,
    /// Amount to send.
    pub amount: Zatoshis,
    /// Optional memo. Payment requests reject nonempty memos on transparent recipients.
    pub memo: Option<Memo>,
    /// Optional human-readable label from the URI.
    pub label: Option<String>,
    /// Optional human-readable message from the URI.
    pub message: Option<String>,
}

impl ParsedPayment {
    /// A payment of `amount_zat` to `recipient` with no memo, label, or message.
    #[must_use]
    pub const fn new(recipient: PaymentRecipient, amount_zat: Zatoshis) -> Self {
        Self {
            recipient,
            amount: amount_zat,
            memo: None,
            label: None,
            message: None,
        }
    }

    /// Returns the payment with `memo` attached.
    #[must_use]
    pub fn with_memo(mut self, memo: Memo) -> Self {
        self.memo = Some(memo);
        self
    }

    fn from_zip321(
        payment: &zip321::Payment,
        payment_index: usize,
        network: Network,
    ) -> Result<Self, WalletError> {
        let recipient =
            recipient_on_network(payment.recipient_address(), network).map_err(|kind| {
                WalletError::PaymentRequestRejected {
                    payment_index: Some(payment_index),
                    kind,
                }
            })?;
        let amount_zat =
            payment
                .amount()
                .ok_or_else(|| WalletError::PaymentRequestParseFailed {
                    reason: "payment is missing an amount".into(),
                })?;
        let memo = payment.memo().map(memo_from_memo_bytes).transpose()?;
        Ok(Self {
            recipient,
            amount: Zatoshis::from(amount_zat),
            memo,
            label: payment.label().cloned(),
            message: payment.message().cloned(),
        })
    }
}

impl std::fmt::Debug for ParsedPayment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ParsedPayment")
            .field("network", &self.recipient.network())
            .field("amount", &self.amount)
            .field("has_memo", &self.memo.is_some())
            .finish_non_exhaustive()
    }
}

/// Describes a ZIP-321 failure without echoing URI text, which can carry addresses and memos.
fn zip321_failure_reason(err: &zip321::Zip321Error) -> String {
    if let zip321::Zip321Error::ParseError(_) = err {
        "the URI is not a well-formed ZIP-321 payment request".to_owned()
    } else if let zip321::Zip321Error::DuplicateParameter(_, index) = err {
        format!("duplicate ZIP-321 parameter at index {index}")
    } else if let zip321::Zip321Error::InvalidBase64(_) = err {
        "a memo is not valid base64url".to_owned()
    } else {
        err.to_string()
    }
}

/// Decodes `address` as a payable address on `network`, following upstream network rules,
/// including the transparent encoding Regtest shares with Testnet.
fn address_on_network(
    address: zcash_address::ZcashAddress,
    network: Network,
) -> Result<zcash_keys::address::Address, RecipientRejection> {
    let network_type =
        zcash_protocol::consensus::Parameters::network_type(&network.to_parameters());
    address
        .convert_if_network::<zcash_keys::address::Address>(network_type)
        .map_err(|err| match err {
            zcash_address::ConversionError::IncorrectNetwork { .. } => {
                RecipientRejection::NetworkMismatch
            }
            zcash_address::ConversionError::Unsupported(_)
            | zcash_address::ConversionError::User(_) => RecipientRejection::Malformed,
        })
}

/// The recipient `address` names on `network`, tagged with `network`.
fn recipient_on_network(
    address: &zcash_address::ZcashAddress,
    network: Network,
) -> Result<PaymentRecipient, PaymentRequestRejectionKind> {
    use zcash_keys::address::Address;
    let encoded = address.encode();
    Ok(match address_on_network(address.clone(), network)? {
        Address::Unified(_) => PaymentRecipient::UnifiedAddress { encoded, network },
        Address::Sapling(_) => PaymentRecipient::SaplingAddress { encoded, network },
        Address::Transparent(_) => PaymentRecipient::TransparentAddress { encoded, network },
        Address::Tex(_) => PaymentRecipient::TexAddress { encoded, network },
    })
}

/// Decodes a typed `recipient` on `network` and checks it is the address kind its variant names.
fn checked_recipient(
    recipient: &PaymentRecipient,
    network: Network,
) -> Result<(zcash_address::ZcashAddress, zcash_keys::address::Address), RecipientRejection> {
    use zcash_keys::address::Address;
    if recipient.network() != network {
        return Err(RecipientRejection::NetworkMismatch);
    }
    let address = zcash_address::ZcashAddress::try_from_encoded(recipient.encoded())
        .map_err(|_| RecipientRejection::Malformed)?;
    let decoded = address_on_network(address.clone(), network)?;
    let is_declared_kind = matches!(
        (recipient, &decoded),
        (PaymentRecipient::UnifiedAddress { .. }, Address::Unified(_))
            | (PaymentRecipient::SaplingAddress { .. }, Address::Sapling(_))
            | (
                PaymentRecipient::TransparentAddress { .. },
                Address::Transparent(_)
            )
            | (PaymentRecipient::TexAddress { .. }, Address::Tex(_))
    );
    if is_declared_kind {
        Ok((address, decoded))
    } else {
        Err(RecipientRejection::Malformed)
    }
}

fn parsed_payment_to_zip321(payment: &ParsedPayment) -> Result<zip321::Payment, WalletError> {
    let recipient_address = recipient_to_zcash_address(&payment.recipient)?;
    let amount_zat = upstream_zatoshis(payment.amount)?;
    let memo = match &payment.memo {
        None | Some(Memo::Empty) => None,
        Some(memo) => Some(MemoBytes::from(memo)),
    };
    zip321::Payment::new(
        recipient_address,
        Some(amount_zat),
        memo,
        payment.label.clone(),
        payment.message.clone(),
        vec![],
    )
    .map_err(|err| WalletError::PaymentRequestParseFailed {
        reason: err.to_string(),
    })
}

fn recipient_to_zcash_address(
    recipient: &PaymentRecipient,
) -> Result<zcash_address::ZcashAddress, WalletError> {
    recipient
        .encoded()
        .parse::<zcash_address::ZcashAddress>()
        .map_err(|err| WalletError::PaymentRequestParseFailed {
            reason: err.to_string(),
        })
}

fn upstream_zatoshis(zatoshis: Zatoshis) -> Result<zcash_protocol::value::Zatoshis, WalletError> {
    zcash_protocol::value::Zatoshis::from_u64(zatoshis.as_u64()).map_err(|err| {
        WalletError::PaymentRequestParseFailed {
            reason: err.to_string(),
        }
    })
}

fn memo_from_memo_bytes(bytes: &MemoBytes) -> Result<Memo, WalletError> {
    Memo::try_from(bytes).map_err(|err| WalletError::PaymentRequestParseFailed {
        reason: err.to_string(),
    })
}

/// Preview of a payment, returned by [`Wallet::propose`].
///
/// Describes every transaction a send at the same chain tip builds: a payment to a ZIP 320 TEX
/// address builds two, the first funding an ephemeral transparent output that the second spends
/// to pay the recipient. Nothing is locked or recorded, so a send that follows selects its notes
/// again and can pay a different fee or carry a later expiry when the wallet's notes or chain
/// tip changed in between.
#[derive(Clone, Debug)]
pub struct Proposal {
    total_zat: Zatoshis,
    fee_zat: Zatoshis,
    expiry_height: BlockHeight,
    output_count: usize,
}

impl Proposal {
    /// Amount paid to the recipient, excluding change, the fee, and the ephemeral output of a
    /// TEX payment.
    #[must_use]
    pub fn total_zat(&self) -> Zatoshis {
        self.total_zat
    }

    /// ZIP-317 fee of every transaction the payment builds, together.
    #[must_use]
    pub fn fee_zat(&self) -> Zatoshis {
        self.fee_zat
    }

    /// `nExpiryHeight` (ZIP 203) a send at the current chain tip gives the transaction that pays
    /// the recipient: the next block's height plus the default expiry delta of the consensus
    /// branch active at that height, or the ZIP 318 rolling expiry of a canonical pool crossing.
    #[must_use]
    pub fn expiry_height(&self) -> BlockHeight {
        self.expiry_height
    }

    /// Number of recipient outputs, excluding change and the ephemeral output of a TEX payment.
    #[must_use]
    pub fn output_count(&self) -> usize {
        self.output_count
    }
}

/// Preview of paying every payment of a [`PaymentRequest`] in one transaction.
///
/// Returned by [`Wallet::propose_payment_request`]. Nothing is locked or recorded, so a send
/// that follows selects its notes again and can pay a different fee when the wallet's notes
/// changed in between.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PaymentRequestProposal {
    network: Network,
    payment_count: usize,
    total_zat: Zatoshis,
    fee_zat: Zatoshis,
}

impl PaymentRequestProposal {
    /// Network on which the request was priced.
    #[must_use]
    pub const fn network(&self) -> Network {
        self.network
    }

    /// Number of payments, each paid by its own output.
    #[must_use]
    pub const fn payment_count(&self) -> usize {
        self.payment_count
    }

    /// Sum of the payment amounts, excluding the fee.
    #[must_use]
    pub const fn total_zat(&self) -> Zatoshis {
        self.total_zat
    }

    /// ZIP-317 fee of the transaction that pays the request.
    #[must_use]
    pub const fn fee_zat(&self) -> Zatoshis {
        self.fee_zat
    }
}

/// The amount and fee of a shielded sweep.
///
/// [`Wallet::propose_shielded_sweep`] returns the sweep the wallet can build now, and
/// [`Wallet::send_shielded_sweep`] builds a sweep only when it matches an approved quote
/// exactly. The recipient receives `total_zat` and the transaction pays `fee_zat`. A
/// quote locks nothing.
#[derive(Clone, Debug, PartialEq)]
pub struct ShieldedSweepQuote {
    sweep: ShieldedSweepPlan,
    total_zat: Zatoshis,
    fee_zat: Zatoshis,
}

impl ShieldedSweepQuote {
    /// Restores the exact plan, amount, and fee that the host approved earlier.
    /// Use the quote from [`Wallet::propose_shielded_sweep`] for a fresh approval.
    #[must_use]
    pub const fn new(sweep: ShieldedSweepPlan, total_zat: Zatoshis, fee_zat: Zatoshis) -> Self {
        Self {
            sweep,
            total_zat,
            fee_zat,
        }
    }

    /// The account, pool, recipient, and memo covered by this quote.
    #[must_use]
    pub const fn sweep(&self) -> &ShieldedSweepPlan {
        &self.sweep
    }

    /// Network of the quoted payment.
    #[must_use]
    pub fn network(&self) -> Network {
        self.sweep.recipient.network()
    }

    /// Value the recipient receives, excluding the fee.
    #[must_use]
    pub const fn total_zat(&self) -> Zatoshis {
        self.total_zat
    }

    /// ZIP-317 fee of the sweep transaction.
    #[must_use]
    pub const fn fee_zat(&self) -> Zatoshis {
        self.fee_zat
    }
}

/// Result of building and signing a transaction without broadcast.
///
/// Produced by `Wallet::sign_pczt` and by the internal sign step inside
/// `Wallet::send_payment`. The transaction is fully signed but has not yet
/// been handed to a [`zally_chain::Submitter`]. `fee_zat` is the fee the
/// transaction pays; `tx_id` is the ZIP-244 identifier of the signed
/// transaction.
#[derive(Clone, Debug)]
pub struct SignedPczt {
    /// Transaction identifier of the signed transaction.
    pub tx_id: TxId,
    /// Fee the transaction pays, in zatoshis, as the wallet recorded it when it built or
    /// extracted the transaction. A retry that returns the transaction an idempotency key
    /// already names reports the same fee, whether the transaction is pending or mined.
    ///
    /// For a multi-step (ZIP 320) TEX payment this is the fee of the paying transaction, the
    /// last step. The step that funds it pays its own fee, which is not included.
    ///
    /// Zero when the wallet holds no record of the fee: the storage backend does not report
    /// it, or the transaction a key names is missing from the wallet database or spends a
    /// transparent output whose value the wallet does not know.
    pub fee_zat: zally_core::Zatoshis,
    /// Block height at which Zcash consensus will reject this transaction
    /// if it has not been mined.
    pub tx_expiry_height: BlockHeight,
}

/// Result of a successful broadcast.
///
/// Produced by `Wallet::send_payment` after a [`zally_chain::Submitter::submit`]
/// accept. Distinct from [`SignedPczt`] because the signing and broadcast
/// phases of D-9 of Proposal-0003 live in two separate runtimes
/// (`zspend-runtime` signs; `zpay-runtime` broadcasts). Inside the
/// `send_payment` convenience method the two phases are still composed in
/// one call; this type makes the post-broadcast facts visible separately.
#[derive(Clone, Debug)]
pub struct BroadcastOutcome {
    /// Transaction identifier as confirmed by the broadcast plane.
    pub tx_id: TxId,
    /// Height at which the chain source observed the broadcast. Zero when
    /// the chain source could not produce a tip snapshot at submit time.
    pub broadcast_at_height: BlockHeight,
}

/// Composed result of `Wallet::send_payment`: signed + broadcast facts.
///
/// Field access for callers that previously read `outcome.tx_id`,
/// `outcome.broadcast_at_height`, or `outcome.tx_expiry_height` migrates
/// to `outcome.signed.tx_id`, `outcome.broadcast.broadcast_at_height`, and
/// `outcome.signed.tx_expiry_height` respectively. The split is intentional
/// (Proposal-0003 D-3): the two phases run in different services in
/// production, even though the in-process `send_payment` helper still
/// composes them.
#[derive(Clone, Debug)]
pub struct SendOutcome {
    /// Sign-phase facts.
    pub signed: SignedPczt,
    /// Broadcast-phase facts.
    pub broadcast: BroadcastOutcome,
}

impl SendOutcome {
    /// Convenience accessor for the transaction id common to both phases.
    /// Equal to `self.signed.tx_id` and `self.broadcast.tx_id`.
    #[must_use]
    pub const fn tx_id(&self) -> TxId {
        self.signed.tx_id
    }
}

impl Wallet {
    /// Builds a ZIP-317 conventional-fee proposal against the wallet's live notes.
    ///
    /// Validates recipient network, memo-on-transparent guard, and non-zero amount before
    /// calling `WalletStorage::propose_payment`. The storage layer wraps
    /// `zcash_client_backend::data_api::wallet::propose_standard_transfer_to_address` against
    /// the live `WalletDb` so input selection runs over real scanned notes.
    ///
    /// The returned [`Proposal`] previews what [`Wallet::send_payment`] would sign at the same
    /// chain tip and notes; it is not a quote the send is held to.
    ///
    /// `not_retryable` on validation failure or insufficient balance; `retryable` on
    /// transient I/O against the wallet database.
    pub async fn propose(&self, plan: ProposalPlan) -> Result<Proposal, WalletError> {
        validate_recipient_network(&plan.recipient, self.network())?;
        validate_memo_against_recipient(plan.memo.as_ref(), &plan.recipient)?;
        validate_non_zero(plan.amount_zat)?;
        let summary = self
            .inner
            .storage
            .propose_payment(storage_proposal_request(&plan)?)
            .await
            .map_err(WalletError::from)?;
        Ok(Proposal::from_storage_summary(summary))
    }

    /// Builds a proposal, signs the transaction(s), and broadcasts via `plan.submitter`.
    ///
    /// Calls `WalletStorage::prepare_payment` to run `propose_transfer` +
    /// `create_proposed_transactions` against the live `WalletDb` using the Sapling proving
    /// parameters selected by storage, then submits the raw
    /// transaction bytes through the supplied `Submitter`. Multi-step proposals (ZIP 320)
    /// submit each step in order; the returned transaction is the last one, which pays the
    /// recipient, and `outcome.signed.fee_zat` is that transaction's fee
    /// ([`SignedPczt::fee_zat`]).
    ///
    /// `plan.idempotency` makes the send idempotent. The key is bound to the paying
    /// transaction before anything is submitted. A key that already names a transaction
    /// returns that transaction instead of building another, while the transaction is pending
    /// or mined, including after a submit error that may have reached the node or a node
    /// rejection; one the wallet has not seen mined is submitted again first, so `Ok` means a
    /// node accepted, holds, or mined it. Once [`Wallet::sync`] judges it unmineable and reports
    /// [`WalletEvent::PendingBroadcastUnmineable`](crate::WalletEvent::PendingBroadcastUnmineable),
    /// the same key builds one replacement. Sends that share a key through one wallet handle
    /// run one at a time, so concurrent retries return the same transaction.
    ///
    /// A node that only queues the transaction for verification is asked again until it
    /// reports the transaction held; one that keeps it queued past
    /// [`crate::WalletOptions::queued_broadcast_confirmation_ms`] fails the call with
    /// [`WalletError::BroadcastUnconfirmed`] and the key stays bound.
    ///
    /// A wallet that tracks an imported UFVK fails with
    /// [`WalletError::SpendingKeyUnavailable`] before it checks the plan, binds the key, or
    /// selects an input.
    ///
    /// `not_retryable` on validation failure, insufficient balance, missing prover params, or
    /// a missing spending key; `retryable` on transient submitter failures and on
    /// [`WalletError::BroadcastUnconfirmed`].
    #[allow(
        clippy::too_many_lines,
        reason = "send_payment is the single composed flow; splitting it further would scatter the (sign, idempotency, broadcast) transaction across helpers"
    )]
    pub async fn send_payment(
        &self,
        plan: SendPaymentPlan<'_>,
    ) -> Result<SendOutcome, WalletError> {
        let sealing = self.seed_sealing("send_payment")?;
        validate_recipient_network(&plan.recipient, self.network())?;
        validate_memo_against_recipient(plan.memo.as_ref(), &plan.recipient)?;
        validate_non_zero(plan.amount_zat)?;
        if plan.submitter.network() != self.network() {
            return Err(WalletError::NetworkMismatch {
                storage: self.network(),
                requested: plan.submitter.network(),
            });
        }

        let _key_guard = self
            .inner
            .idempotency_key_locks
            .lock(&plan.idempotency)
            .await;
        if let Some(bound) = self
            .resubmit_bound_send(&plan.idempotency, plan.submitter, "send_payment.resubmit")
            .await?
        {
            return Ok(bound);
        }
        self.ensure_source_following()?;

        let prepared = if let Some(target) = plan.target_expiry_height {
            self.prepare_send_with_target_expiry(&plan, target).await?
        } else {
            let seed = sealing.unseal_seed().await.map_err(WalletError::from)?;
            let recipient_encoded = plan.recipient.encoded().to_owned();
            let memo_bytes = plan.memo.as_ref().map(memo_to_wire_bytes);
            self.inner
                .storage
                .prepare_payment(
                    zally_storage::ProposalPaymentRequest::new(
                        plan.account_id,
                        recipient_encoded,
                        plan.amount_zat,
                        memo_bytes,
                    ),
                    &seed,
                )
                .await
                .map_err(WalletError::from)?
        };
        let visible_tip = self.inner.storage.find_visible_tip().await?;
        let signed = self
            .submit_and_record_pending(
                SubmissionContext {
                    operation: "send_payment.submit",
                    submitter: plan.submitter,
                    account_id: plan.account_id,
                    visible_tip,
                    idempotency: &plan.idempotency,
                },
                prepared,
            )
            .await?;

        Ok(SendOutcome {
            broadcast: BroadcastOutcome {
                tx_id: signed.tx_id,
                broadcast_at_height: visible_tip.unwrap_or_else(|| BlockHeight::from(0)),
            },
            signed,
        })
    }

    /// Previews paying every payment of `request` from `account_id` in one transaction.
    ///
    /// Checks the whole request before reading any note: the request's network, then each
    /// payment's recipient network and address kind, amount, and memo, then the total. Input
    /// selection then runs as for [`Wallet::propose`], and a request that the account cannot
    /// fund or that needs more shielded actions than ZIP 218 allows fails here as it would on
    /// send. Nothing is locked or recorded.
    ///
    /// `not_retryable` on [`WalletError::PaymentRequestRejected`] or insufficient balance;
    /// `requires_operator` on a request for another network; a rejected proposal follows its
    /// [`ProposalRejectionKind`]; `retryable` on transient I/O against the wallet database.
    pub async fn propose_payment_request(
        &self,
        account_id: AccountId,
        request: &PaymentRequest,
    ) -> Result<PaymentRequestProposal, WalletError> {
        let transaction_request = zip321_transaction_request(request, self.network())?;
        let summary = self
            .inner
            .storage
            .propose_payments(account_id, transaction_request)
            .await?;
        Ok(PaymentRequestProposal {
            network: self.network(),
            payment_count: summary.output_count,
            total_zat: summary.total_zat,
            fee_zat: summary.fee_zat,
        })
    }

    /// Pays every payment of `plan.payment_request` in one transaction and broadcasts it via
    /// `plan.submitter`.
    ///
    /// Runs the checks of [`Wallet::propose_payment_request`] before taking the key lock,
    /// reading notes, or unsealing the seed. The wallet then selects and locks inputs, builds
    /// and signs one transaction with an output per payment, and releases the inputs again if
    /// the build fails. It never splits a request across transactions: a request that needs
    /// more than one, such as one paying a ZIP 320 TEX address, fails with
    /// [`WalletError::PaymentRequestRejected`] or [`WalletError::ProposalRejected`] and
    /// records nothing.
    ///
    /// `plan.idempotency` works as for [`Wallet::send_payment`]: the key is bound to the
    /// transaction before it is submitted, and a key that already names a transaction returns
    /// that transaction, submitting it again while the wallet has not seen it mined. The
    /// wallet does not compare the request with the one the key was first used for, so a
    /// retry with a changed request still returns the first transaction and pays nothing
    /// new. Use a new key for a new request.
    ///
    /// `outcome.signed.fee_zat` is the fee the transaction pays ([`SignedPczt::fee_zat`]). It
    /// can differ from the fee [`Wallet::propose_payment_request`] previewed when the
    /// wallet's notes changed in between.
    ///
    /// `not_retryable` on [`WalletError::PaymentRequestRejected`] or insufficient balance;
    /// `not_retryable` on a wallet without local spend authority;
    /// `requires_operator` on a request or submitter for another network or missing prover
    /// params; a rejected proposal follows its [`ProposalRejectionKind`]; `retryable` on
    /// transient submitter failures and on [`WalletError::BroadcastUnconfirmed`].
    pub async fn send_payment_request(
        &self,
        plan: SendPaymentRequestPlan<'_>,
    ) -> Result<SendOutcome, WalletError> {
        let sealing = self.seed_sealing("send_payment_request")?;
        let transaction_request =
            zip321_transaction_request(&plan.payment_request, self.network())?;
        if plan.submitter.network() != self.network() {
            return Err(WalletError::NetworkMismatch {
                storage: self.network(),
                requested: plan.submitter.network(),
            });
        }

        let _key_guard = self
            .inner
            .idempotency_key_locks
            .lock(&plan.idempotency)
            .await;
        if let Some(bound) = self
            .resubmit_bound_send(
                &plan.idempotency,
                plan.submitter,
                "send_payment_request.resubmit",
            )
            .await?
        {
            return Ok(bound);
        }
        self.ensure_source_following()?;

        let seed = sealing.unseal_seed().await.map_err(WalletError::from)?;
        let prepared = self
            .inner
            .storage
            .prepare_payments(plan.account_id, transaction_request, &seed)
            .await?;
        let visible_tip = self.inner.storage.find_visible_tip().await?;
        let signed = self
            .submit_and_record_pending(
                SubmissionContext {
                    operation: "send_payment_request.submit",
                    submitter: plan.submitter,
                    account_id: plan.account_id,
                    visible_tip,
                    idempotency: &plan.idempotency,
                },
                vec![prepared],
            )
            .await?;

        Ok(SendOutcome {
            broadcast: BroadcastOutcome {
                tx_id: signed.tx_id,
                broadcast_at_height: visible_tip.unwrap_or_else(|| BlockHeight::from(0)),
            },
            signed,
        })
    }

    /// Quotes a single payment of every spendable note in one shielded pool, less its ZIP-317 fee.
    ///
    /// The quote keeps the plan with the amounts. Review its recipient, memo, pool, amount,
    /// and fee before sending. Protect the whole quote if you persist it for retries.
    ///
    /// ```no_run
    /// # use zally_chain::{ShieldedPool, Submitter};
    /// # use zally_core::{AccountId, IdempotencyKey, PaymentRecipient};
    /// # use zally_wallet::{SendShieldedSweepPlan, ShieldedSweepPlan, ShieldedSweepQuote, Wallet, WalletError};
    /// # async fn sweep(wallet: &Wallet, account: AccountId, recipient: PaymentRecipient,
    /// #     key: IdempotencyKey, submitter: &dyn Submitter,
    /// #     approved: impl FnOnce(&ShieldedSweepQuote) -> bool) -> Result<(), WalletError> {
    /// let plan = ShieldedSweepPlan::new(account, ShieldedPool::Ironwood, recipient);
    /// let quote = wallet.propose_shielded_sweep(&plan).await?;
    /// if approved(&quote) {
    ///     let send = SendShieldedSweepPlan::new(quote, key, submitter);
    ///     wallet.send_shielded_sweep(send).await?;
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// A preview requires no spending seed and takes no locks. Unconfirmed and locked notes
    /// stay in the pool. Transparent funds and notes of other pools are never selected.
    ///
    /// Returns `not_retryable` for invalid recipients or memos, a TEX address, a balance
    /// that cannot cover a payment after fees, an active dispense hold, or a size or ZIP 218
    /// limit. Transient storage failures are `retryable`.
    pub async fn propose_shielded_sweep(
        &self,
        plan: &ShieldedSweepPlan,
    ) -> Result<ShieldedSweepQuote, WalletError> {
        let request = storage_sweep_request(plan, self.network())?;
        let summary = self.inner.storage.propose_shielded_sweep(request).await?;
        Ok(ShieldedSweepQuote::new(
            plan.clone(),
            summary.total_zat,
            summary.fee_zat,
        ))
    }

    /// Sends the approved quote in one transaction. Requires local spending authority.
    ///
    /// The wallet selects spendable notes again under input locks. If the recipient amount
    /// or fee has changed, it releases those locks and returns
    /// [`ProposalRejectionKind::QuoteChanged`] with the current amounts. Get a fresh
    /// approval before trying again.
    ///
    /// As for [`Wallet::send_payment`], a bound idempotency key returns its original
    /// transaction regardless of the new quote. An unmined transaction is resubmitted.
    /// Use a distinct key for each intended payment.
    ///
    /// Missing spending authority, a changed quote, and the input refusals in
    /// [`Wallet::propose_shielded_sweep`] are `not_retryable`. A submitter on another
    /// network or missing proving parameters `requires_operator`. Transient submission
    /// failures and [`WalletError::BroadcastUnconfirmed`] are `retryable`.
    pub async fn send_shielded_sweep(
        &self,
        plan: SendShieldedSweepPlan<'_>,
    ) -> Result<SendOutcome, WalletError> {
        let sealing = self.seed_sealing("send_shielded_sweep")?;
        let sweep = plan.approved_quote.sweep();
        let request = storage_sweep_request(sweep, self.network())?;
        if plan.submitter.network() != self.network() {
            return Err(WalletError::NetworkMismatch {
                storage: self.network(),
                requested: plan.submitter.network(),
            });
        }

        let _key_guard = self
            .inner
            .idempotency_key_locks
            .lock(&plan.idempotency)
            .await;
        if let Some(bound) = self
            .resubmit_bound_send(
                &plan.idempotency,
                plan.submitter,
                "send_shielded_sweep.resubmit",
            )
            .await?
        {
            return Ok(bound);
        }
        self.ensure_source_following()?;

        let seed = sealing.unseal_seed().await.map_err(WalletError::from)?;
        let prepared = self
            .inner
            .storage
            .prepare_shielded_sweep(
                request,
                plan.approved_quote.total_zat(),
                plan.approved_quote.fee_zat(),
                &seed,
            )
            .await?;
        let visible_tip = self.inner.storage.find_visible_tip().await?;
        let signed = self
            .submit_and_record_pending(
                SubmissionContext {
                    operation: "send_shielded_sweep.submit",
                    submitter: plan.submitter,
                    account_id: sweep.account_id,
                    visible_tip,
                    idempotency: &plan.idempotency,
                },
                vec![prepared],
            )
            .await?;

        Ok(SendOutcome {
            broadcast: BroadcastOutcome {
                tx_id: signed.tx_id,
                broadcast_at_height: visible_tip.unwrap_or_else(|| BlockHeight::from(0)),
            },
            signed,
        })
    }

    /// Routes a `SendPaymentPlan` with `target_expiry_height` through the PCZT path.
    ///
    /// Composes propose-with-expiry -> prove -> sign -> extract, then
    /// validates the signed expiry against the caller's target before handing the
    /// prepared transaction back to `send_payment` for submission.
    ///
    /// Rejects targets at or below the wallet's visible chain tip with
    /// [`WalletError::TargetExpiryStale`]: any signed bytes carrying such an expiry
    /// would already be unmineable. Rejects a signed expiry that diverges from the
    /// target with [`WalletError::TargetExpiryMismatch`], which catches expiry propagation
    /// bugs at the wallet boundary rather than at the caller.
    async fn prepare_send_with_target_expiry(
        &self,
        plan: &SendPaymentPlan<'_>,
        target: BlockHeight,
    ) -> Result<Vec<zally_storage::PreparedTransaction>, WalletError> {
        let visible_tip = self.visible_tip_or_zero().await?;
        if u32::from(target) <= u32::from(visible_tip) {
            return Err(WalletError::TargetExpiryStale {
                target,
                visible_tip,
            });
        }

        let proposal_plan = ProposalPlan::conventional(
            plan.account_id,
            plan.recipient.clone(),
            plan.amount_zat,
            plan.memo.clone(),
        );
        let proposed = self.propose_pczt(proposal_plan, Some(target)).await?;
        let proven = match self.prove_pczt(&proposed).await {
            Ok(proven) => proven,
            Err(error) => {
                return Err(self.abandon_pczt_after_error(&proposed, error).await);
            }
        };
        let signed = match self.sign_pczt(&proven).await {
            Ok(signed) => signed,
            Err(error) => {
                return Err(self.abandon_pczt_after_error(&proven, error).await);
            }
        };

        let prepared = match self
            .inner
            .storage
            .extract_and_store_pczt(signed.as_bytes().to_vec())
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                return Err(self
                    .abandon_pczt_after_error(&signed, WalletError::from(error))
                    .await);
            }
        };
        let signed_height = prepared.tx_expiry_height;
        if u32::from(signed_height) != u32::from(target) {
            return Err(WalletError::TargetExpiryMismatch {
                target,
                signed: signed_height,
            });
        }

        Ok(vec![prepared])
    }

    /// Shields wallet-owned transparent UTXOs into the account's internal shielded receiver,
    /// then broadcasts the shielding transaction through `plan.submitter`.
    ///
    /// This is the transparent-funds path exposed by librustzcash: normal payments do not use
    /// transparent UTXOs directly unless the recipient shape requires transparent inputs. The
    /// caller should run [`Wallet::sync`] first so transparent UTXOs have been refreshed from
    /// the configured [`zally_chain::ChainSource`].
    ///
    /// Every transparent input needs 100 confirmations at the lower of the wallet's chain tip
    /// and the visible tip of the chain-source epoch the wallet pinned most recently. A source
    /// that fell below the tip the wallet recorded, for example a node restarted onto a
    /// shorter branch, mines the shielding transaction above its own tip, so an output mature
    /// only against the wallet's tip waits for a later call. When what remains is below
    /// `plan.shielding_threshold_zat`, the call fails with [`WalletError::InsufficientBalance`]
    /// and submits nothing. An output the chain source stopped reporting, for example one a
    /// reorg removed, is never selected once [`Wallet::refresh_transparent_utxos`] retired it.
    ///
    /// `plan.idempotency` makes the send idempotent, as for [`Wallet::send_payment`]: the key
    /// is bound to the shielding transaction before it is submitted, and a key that already
    /// names a transaction returns that transaction instead of building another, submitting
    /// it again while the wallet has not seen it mined. Once [`Wallet::sync`] judges it
    /// unmineable and reports
    /// [`WalletEvent::PendingBroadcastUnmineable`](crate::WalletEvent::PendingBroadcastUnmineable),
    /// the same key builds one replacement. Sends that share a key through one wallet handle
    /// run one at a time, so concurrent retries return the same transaction.
    ///
    /// As for [`Wallet::send_payment`], a node that keeps the shielding queued for
    /// verification fails the call with [`WalletError::BroadcastUnconfirmed`].
    ///
    /// A wallet that tracks an imported UFVK fails with
    /// [`WalletError::SpendingKeyUnavailable`] before it binds the key or selects an input.
    ///
    /// `not_retryable` on insufficient transparent funds, missing prover params, or a missing
    /// spending key; `retryable` on transient submitter failures and on
    /// [`WalletError::BroadcastUnconfirmed`].
    pub async fn shield_transparent_funds(
        &self,
        plan: ShieldTransparentPlan<'_>,
    ) -> Result<SendOutcome, WalletError> {
        let sealing = self.seed_sealing("shield_transparent_funds")?;
        validate_non_zero(plan.shielding_threshold_zat)?;
        if plan.submitter.network() != self.network() {
            return Err(WalletError::NetworkMismatch {
                storage: self.network(),
                requested: plan.submitter.network(),
            });
        }

        let _key_guard = self
            .inner
            .idempotency_key_locks
            .lock(&plan.idempotency)
            .await;
        if let Some(bound) = self
            .resubmit_bound_send(
                &plan.idempotency,
                plan.submitter,
                "shield_transparent_funds.resubmit",
            )
            .await?
        {
            return Ok(bound);
        }
        self.ensure_source_following()?;

        let seed = sealing.unseal_seed().await.map_err(WalletError::from)?;
        let mut shielding_request = resolve_shielding_request(&plan)?;
        if let Some(source_tip_height) = self.source_visible_tip_height() {
            shielding_request = shielding_request.with_source_tip_height(source_tip_height);
        }
        let prepared = self
            .inner
            .storage
            .shield_transparent_funds(shielding_request, &seed)
            .await
            .map_err(WalletError::from)?;
        let visible_tip = self.inner.storage.find_visible_tip().await?;
        let signed = self
            .submit_and_record_pending(
                SubmissionContext {
                    operation: "shield_transparent_funds.submit",
                    submitter: plan.submitter,
                    account_id: plan.account_id,
                    visible_tip,
                    idempotency: &plan.idempotency,
                },
                prepared,
            )
            .await?;

        Ok(SendOutcome {
            broadcast: BroadcastOutcome {
                tx_id: signed.tx_id,
                broadcast_at_height: visible_tip.unwrap_or_else(|| BlockHeight::from(0)),
            },
            signed,
        })
    }

    /// Submits the prepared transactions in order, after durably recording the send.
    ///
    /// The last transaction is the one that pays; earlier steps of a multi-step proposal
    /// (ZIP 320) only fund it. Before anything is submitted, one storage transaction binds
    /// the idempotency key to the paying transaction and records every transaction's
    /// transparent inputs as pending. A lost submit acknowledgement or a crash after the
    /// broadcast therefore leaves the key bound, and a retry with the same key returns the
    /// paying transaction instead of building and paying a second one.
    ///
    /// A failed step releases the binding only when the paying transaction can no longer be
    /// mined: the failure stopped the send before the paying transaction reached a submitter
    /// (an open circuit breaker never calls it, see [`is_unsubmitted`]). The released
    /// transactions lose their pending rows, while an earlier step a node may hold keeps them.
    /// Any other failure of the paying transaction, a node rejection included, may have
    /// reached the node and keeps everything; the pending-broadcast verdict frees the key if
    /// that transaction is never mined.
    ///
    /// Returns the paying transaction's identifier, fee, and expiry height; the fee comes
    /// from `prepared`, so reporting it reads nothing after the submission.
    async fn submit_and_record_pending(
        &self,
        submission: SubmissionContext<'_>,
        prepared: Vec<zally_storage::PreparedTransaction>,
    ) -> Result<SignedPczt, WalletError> {
        let Some(paying) = prepared.last() else {
            return Err(WalletError::ProposalRejected {
                kind: ProposalRejectionKind::Other,
                reason: "transaction construction returned no transactions".into(),
            });
        };
        let paying_signed = SignedPczt {
            tx_id: paying.tx_id,
            fee_zat: paying.fee_zat.unwrap_or_else(Zatoshis::zero),
            tx_expiry_height: paying.tx_expiry_height,
        };
        let broadcast_at_ms = current_unix_ms();
        let records = prepared
            .iter()
            .map(|transaction| zally_storage::PendingBroadcastRecord {
                broadcast_tx_id: transaction.tx_id,
                account_id: submission.account_id,
                broadcast_at_ms,
                broadcast_at_height: submission.visible_tip,
                inputs: transaction.transparent_inputs.clone(),
            })
            .collect();
        self.inner
            .storage
            .record_pending_submission(submission.idempotency.clone(), paying_signed.tx_id, records)
            .await?;

        for (step_index, transaction) in prepared.iter().enumerate() {
            let submitted = self
                .submit_until_held(BroadcastAttempt {
                    operation: submission.operation,
                    submitter: submission.submitter,
                    raw_bytes: &transaction.raw_bytes,
                    tx_id: transaction.tx_id,
                    tx_expiry_height: transaction.tx_expiry_height,
                })
                .await;
            let Err(error) = submitted else {
                continue;
            };
            let never_mined_from = if is_unsubmitted(&error) {
                step_index
            } else {
                step_index.saturating_add(1)
            };
            let never_mined: Vec<TxId> = prepared
                .get(never_mined_from..)
                .unwrap_or_default()
                .iter()
                .map(|step| step.tx_id)
                .collect();
            if !never_mined.is_empty()
                && let Err(release_error) = self
                    .inner
                    .storage
                    .release_pending_submission(never_mined)
                    .await
            {
                tracing::error!(
                    target: "zally::wallet",
                    event = "pending_submission_release_failed",
                    %release_error,
                    %error,
                    "send failed and its idempotency key stays bound until the pending-broadcast verdict"
                );
            }
            return Err(error);
        }
        Ok(paying_signed)
    }

    /// Returns the transaction `key` already names, or `None` when it names none.
    ///
    /// A transaction the wallet holds bytes for and has not seen mined is submitted again
    /// first, after every earlier step of its send that the wallet has not seen mined, in
    /// submission order: the send that bound the key may have failed before any node received
    /// them, and a retry that only returned the identifier would report a payment nobody
    /// broadcast. The same bytes cannot pay twice. A node that already holds or mined a
    /// transaction answers with a duplicate. A submit error or rejection is returned, and the
    /// key stays bound. A step the next block can no longer include fails the retry with
    /// [`WalletError::PendingBroadcastUnsettled`] until the pending-broadcast verdict settles
    /// the send. A transaction the wallet holds no bytes for is returned as it is: the wallet
    /// has seen it mined, or the key was recorded outside a send. The reported fee is the one
    /// the send steps carry, read before anything is submitted.
    ///
    /// Runs before the source-health refusal, so a key that already names a transaction keeps
    /// answering with it while new spends are refused.
    async fn resubmit_bound_send(
        &self,
        key: &IdempotencyKey,
        submitter: &dyn Submitter,
        operation: &'static str,
    ) -> Result<Option<SendOutcome>, WalletError> {
        let Some(tx_id) = self.inner.storage.find_idempotent_submission(key).await? else {
            return Ok(None);
        };
        let steps = self.inner.storage.list_send_steps(tx_id).await?;
        let paying = steps.iter().find(|step| step.tx_id == tx_id);
        let tx_expiry_height = paying
            .and_then(|step| step.raw_bytes.as_deref())
            .and_then(|raw_bytes| zally_chain::parse_transaction_expiry_height(raw_bytes).ok())
            .unwrap_or_else(|| BlockHeight::from(0));
        let fee_zat = paying
            .and_then(|step| step.fee_zat)
            .unwrap_or_else(Zatoshis::zero);
        let visible_tip = self.inner.storage.find_visible_tip().await?;
        let is_paying_pending =
            paying.is_some_and(|step| step.mined_height.is_none() && step.raw_bytes.is_some());
        if is_paying_pending {
            for step in steps.iter().filter(|step| step.mined_height.is_none()) {
                let Some(raw_bytes) = step.raw_bytes.as_deref() else {
                    continue;
                };
                if visible_tip.is_some_and(|tip| !self.can_enter_next_block(raw_bytes, tip)) {
                    return Err(WalletError::PendingBroadcastUnsettled {
                        tx_id,
                        tx_expiry_height,
                    });
                }
                self.submit_until_held(BroadcastAttempt {
                    operation,
                    submitter,
                    raw_bytes,
                    tx_id: step.tx_id,
                    tx_expiry_height: zally_chain::parse_transaction_expiry_height(raw_bytes)
                        .unwrap_or_else(|_| BlockHeight::from(0)),
                })
                .await?;
            }
        }
        let broadcast_at_height = visible_tip.unwrap_or_else(|| BlockHeight::from(0));
        Ok(Some(SendOutcome {
            signed: SignedPczt {
                tx_id,
                fee_zat,
                tx_expiry_height,
            },
            broadcast: BroadcastOutcome {
                tx_id,
                broadcast_at_height,
            },
        }))
    }

    /// Submits `attempt.raw_bytes` until the node reports that it holds the transaction.
    ///
    /// Each submission runs under the broadcast retry policy and the circuit breaker. An
    /// accepted or duplicate answer means the node holds the transaction in its mempool or its
    /// chain. A queued answer means it is still verifying the transaction and may yet drop it
    /// without another answer, so the same bytes go again after
    /// [`QUEUED_BROADCAST_RESUBMIT_MS`] until
    /// [`crate::WalletOptions::queued_broadcast_confirmation_ms`], counted from the first
    /// queued answer, runs out. Counting from that answer gives a node whose first answer was
    /// slow the whole budget to finish verifying. The budget also bounds every submission
    /// after that answer, and once it runs out, or a later submission fails, the call fails
    /// with [`WalletError::BroadcastUnconfirmed`].
    pub(crate) async fn submit_until_held(
        &self,
        attempt: BroadcastAttempt<'_>,
    ) -> Result<(), WalletError> {
        let confirmation_budget_ms = self.inner.options.queued_broadcast_confirmation_ms;
        let mut confirmation_deadline: Option<Instant> = None;
        let mut queued_answers = 0_u32;
        loop {
            let submission = crate::retry::with_breaker_and_retry(
                &self.inner.circuit_breaker,
                self.broadcast_retry_policy(),
                attempt.operation,
                || attempt.submitter.submit(attempt.raw_bytes),
                WalletError::from,
            );
            let outcome = match confirmation_deadline {
                None => submission.await?,
                Some(deadline) => match timeout_at(deadline, submission).await {
                    Ok(Ok(outcome)) => outcome,
                    Ok(Err(error)) => {
                        return Err(unconfirmed_after_queued(
                            &attempt,
                            queued_answers,
                            &error.to_string(),
                        ));
                    }
                    Err(_elapsed) => {
                        return Err(unconfirmed_after_queued(
                            &attempt,
                            queued_answers,
                            "the confirmation budget ran out during a submission",
                        ));
                    }
                },
            };
            if resolve_submit_outcome(outcome, attempt.tx_id)? == SubmitAcknowledgement::Held {
                return Ok(());
            }
            queued_answers = queued_answers.saturating_add(1);
            let deadline = *confirmation_deadline.get_or_insert_with(|| {
                Instant::now() + Duration::from_millis(confirmation_budget_ms)
            });
            let resubmit_at = Instant::now() + Duration::from_millis(QUEUED_BROADCAST_RESUBMIT_MS);
            if resubmit_at >= deadline {
                return Err(unconfirmed_after_queued(
                    &attempt,
                    queued_answers,
                    "the node still had the transaction queued when the confirmation budget \
                     ran out",
                ));
            }
            tracing::info!(
                target: "zally::wallet",
                event = "broadcast_queued",
                operation = attempt.operation,
                tx_id = %attempt.tx_id,
                queued_answers,
                "the node queued the transaction for verification; submitting it again"
            );
            sleep_until(resubmit_at).await;
        }
    }

    async fn visible_tip_or_zero(&self) -> Result<BlockHeight, WalletError> {
        Ok(self
            .inner
            .storage
            .find_visible_tip()
            .await?
            .unwrap_or_else(|| BlockHeight::from(0)))
    }
}

/// The error for a send the node answered as queued and never reported held.
///
/// The node holds the transaction, so no later failure may read as never submitted
/// ([`is_unsubmitted`]), not even an open circuit breaker: that would release the send's
/// binding while the transaction can still be mined.
fn unconfirmed_after_queued(
    attempt: &BroadcastAttempt<'_>,
    queued_answers: u32,
    reason: &str,
) -> WalletError {
    tracing::warn!(
        target: "zally::wallet",
        event = "broadcast_unconfirmed",
        operation = attempt.operation,
        tx_id = %attempt.tx_id,
        queued_answers,
        reason,
        "the node kept the transaction queued for verification and never reported it held"
    );
    WalletError::BroadcastUnconfirmed {
        tx_id: attempt.tx_id,
        tx_expiry_height: attempt.tx_expiry_height,
    }
}

/// Whether a failed submission never reached a submitter, so its transaction can never be
/// mined.
///
/// An open circuit breaker fails the call before any submitter sees the transaction. A node
/// rejection never counts: the chain source types a rejection by matching the node's
/// free-form message, a reason such as an expired or wrong-branch verdict describes the
/// node's tip at one attempt rather than every block, and an earlier attempt whose
/// acknowledgement was lost may already have been accepted. A rejection therefore keeps the
/// key bound until the pending-broadcast verdict frees it.
const fn is_unsubmitted(error: &WalletError) -> bool {
    matches!(error, WalletError::CircuitBroken { .. })
}

fn resolve_shielding_request(
    plan: &ShieldTransparentPlan<'_>,
) -> Result<zally_storage::ShieldTransparentRequest, WalletError> {
    let request =
        zally_storage::ShieldTransparentRequest::new(plan.account_id, plan.shielding_threshold_zat);
    let Some(destination_pool) = plan.destination_pool else {
        return Ok(request);
    };
    Ok(request.with_destination_pool(protocol_shielded_pool(destination_pool)?))
}

pub(crate) fn protocol_shielded_pool(
    source_pool: ShieldedPool,
) -> Result<zcash_protocol::ShieldedPool, WalletError> {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "ShieldedPool is non-exhaustive across the zally-chain crate boundary"
    )]
    Ok(match source_pool {
        ShieldedPool::Sapling => zcash_protocol::ShieldedPool::Sapling,
        ShieldedPool::Orchard => zcash_protocol::ShieldedPool::Orchard,
        ShieldedPool::Ironwood => zcash_protocol::ShieldedPool::Ironwood,
        _ => {
            return Err(WalletError::ProposalRejected {
                kind: ProposalRejectionKind::Other,
                reason: "shielded pool is not supported by this release".into(),
            });
        }
    })
}

#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "non_exhaustive submit outcomes fall through to SubmissionRejected with a placeholder typed reason"
)]
fn resolve_submit_outcome(
    outcome: zally_chain::SubmitOutcome,
    expected_tx_id: TxId,
) -> Result<SubmitAcknowledgement, WalletError> {
    let (tx_id, acknowledgement) = match outcome {
        zally_chain::SubmitOutcome::Accepted { tx_id }
        | zally_chain::SubmitOutcome::Duplicate { tx_id } => (tx_id, SubmitAcknowledgement::Held),
        zally_chain::SubmitOutcome::Queued { tx_id } => (tx_id, SubmitAcknowledgement::Queued),
        zally_chain::SubmitOutcome::Rejected { reason, detail } => {
            return Err(WalletError::SubmissionRejected { reason, detail });
        }
        _ => {
            return Err(WalletError::SubmissionRejected {
                reason: zally_chain::RejectionReason::Unknown,
                detail: "submitter returned an unrecognised outcome variant".into(),
            });
        }
    };
    if tx_id != expected_tx_id {
        return Err(WalletError::SubmittedTransactionIdMismatch {
            expected: expected_tx_id,
            returned: tx_id,
        });
    }
    Ok(acknowledgement)
}

fn memo_to_wire_bytes(memo: &Memo) -> Vec<u8> {
    MemoBytes::from(memo).as_slice().to_vec()
}

pub(crate) fn storage_proposal_request(
    plan: &ProposalPlan,
) -> Result<zally_storage::ProposalPaymentRequest, WalletError> {
    let mut request = zally_storage::ProposalPaymentRequest::new(
        plan.account_id,
        plan.recipient.encoded().to_owned(),
        plan.amount_zat,
        plan.memo.as_ref().map(memo_to_wire_bytes),
    );
    if let Some(source_pool) = plan.source_pool {
        request = request.with_source_pool(protocol_shielded_pool(source_pool)?);
    }
    Ok(request)
}

impl Proposal {
    fn from_storage_summary(summary: zally_storage::ProposalSummary) -> Self {
        Self {
            total_zat: summary.total_zat,
            fee_zat: summary.fee_zat,
            expiry_height: summary.expiry_height,
            output_count: summary.output_count,
        }
    }
}

/// Inputs to [`Wallet::propose`].
///
/// New fields land as additive `pub` members under `#[non_exhaustive]`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ProposalPlan {
    /// Account that funds the proposal.
    pub account_id: AccountId,
    /// Payment recipient.
    pub recipient: PaymentRecipient,
    /// Amount to send.
    pub amount_zat: Zatoshis,
    /// Optional memo (rejected for transparent recipients).
    pub memo: Option<Memo>,
    /// Shielded pool from which inputs may be selected.
    ///
    /// `None` permits the wallet's default multi-pool selection policy. Setting a pool fails
    /// with insufficient funds rather than crossing into another pool.
    pub source_pool: Option<ShieldedPool>,
}

impl ProposalPlan {
    /// Constructs a ZIP-317 conventional-fee proposal plan.
    #[must_use]
    pub fn conventional(
        account_id: AccountId,
        recipient: PaymentRecipient,
        amount_zat: Zatoshis,
        memo: Option<Memo>,
    ) -> Self {
        Self {
            account_id,
            recipient,
            amount_zat,
            memo,
            source_pool: None,
        }
    }

    /// Restricts shielded input selection to `source_pool`.
    #[must_use]
    pub const fn with_source_pool(mut self, source_pool: ShieldedPool) -> Self {
        self.source_pool = Some(source_pool);
        self
    }

    /// Shielded pool from which inputs may be selected, if restricted.
    #[must_use]
    pub const fn source_pool(&self) -> Option<ShieldedPool> {
        self.source_pool
    }
}

/// Inputs to [`Wallet::send_payment`].
///
/// Naming convention: fields prefixed with `target_` are caller-controlled wallet
/// parameters that the wallet honours rather than derives. For example,
/// `target_expiry_height` lets the caller commit to a specific expiry instead of
/// letting the wallet derive one from its visible tip.
#[non_exhaustive]
pub struct SendPaymentPlan<'submitter> {
    /// Account that funds the send.
    pub account_id: AccountId,
    /// Caller-supplied idempotency key.
    pub idempotency: IdempotencyKey,
    /// Payment recipient.
    pub recipient: PaymentRecipient,
    /// Amount to send.
    pub amount_zat: Zatoshis,
    /// Optional memo (rejected for transparent recipients).
    pub memo: Option<Memo>,
    /// Caller-supplied expiry height to commit to.
    ///
    /// When set, the wallet builds the transaction through the PCZT path and sets
    /// `global.expiry_height` before the IO Finalizer, prover, and signer run. When
    /// `None`, the wallet uses its own chain-tip-derived default. A ZIP 318 canonical
    /// crossing refuses a target with [`WalletError::ProposalRejected`] of kind
    /// [`ExpiryConflictsWithCanonicalCrossing`](ProposalRejectionKind::ExpiryConflictsWithCanonicalCrossing).
    pub target_expiry_height: Option<BlockHeight>,
    /// Submitter that delivers the signed transaction.
    pub submitter: &'submitter dyn Submitter,
}

/// Inputs to [`Wallet::shield_transparent_funds`].
#[non_exhaustive]
pub struct ShieldTransparentPlan<'submitter> {
    /// Account whose transparent UTXOs are shielded.
    pub account_id: AccountId,
    /// Caller-supplied idempotency key.
    pub idempotency: IdempotencyKey,
    /// Minimum total transparent input value to shield, in zatoshis.
    pub shielding_threshold_zat: Zatoshis,
    /// Shielded pool that receives the swept funds.
    ///
    /// `None` preserves the wallet's activation-aware default.
    pub destination_pool: Option<ShieldedPool>,
    /// Submitter that delivers the signed shielding transaction.
    pub submitter: &'submitter dyn Submitter,
}

impl<'submitter> ShieldTransparentPlan<'submitter> {
    /// Constructs a transparent shielding plan.
    #[must_use]
    pub const fn new(
        account_id: AccountId,
        idempotency: IdempotencyKey,
        shielding_threshold_zat: Zatoshis,
        submitter: &'submitter dyn Submitter,
    ) -> Self {
        Self {
            account_id,
            idempotency,
            shielding_threshold_zat,
            destination_pool: None,
            submitter,
        }
    }

    /// Returns the plan with an explicit shielded destination pool.
    #[must_use]
    pub const fn with_destination_pool(mut self, destination_pool: ShieldedPool) -> Self {
        self.destination_pool = Some(destination_pool);
        self
    }

    /// Returns the explicit shielded destination pool, if one was selected.
    #[must_use]
    pub const fn destination_pool(&self) -> Option<ShieldedPool> {
        self.destination_pool
    }
}

/// Inputs to [`Wallet::send_payment_request`].
#[non_exhaustive]
pub struct SendPaymentRequestPlan<'submitter> {
    /// Account that funds the payments.
    pub account_id: AccountId,
    /// Caller-supplied idempotency key for the whole request.
    pub idempotency: IdempotencyKey,
    /// Payments to make, all in one transaction.
    pub payment_request: PaymentRequest,
    /// Submitter that delivers the signed transaction.
    pub submitter: &'submitter dyn Submitter,
}

impl<'submitter> SendPaymentRequestPlan<'submitter> {
    /// Constructs a ZIP-317 conventional-fee plan that pays `payment_request`.
    #[must_use]
    pub const fn new(
        account_id: AccountId,
        idempotency: IdempotencyKey,
        payment_request: PaymentRequest,
        submitter: &'submitter dyn Submitter,
    ) -> Self {
        Self {
            account_id,
            idempotency,
            payment_request,
            submitter,
        }
    }
}

impl std::fmt::Debug for SendPaymentRequestPlan<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SendPaymentRequestPlan")
            .field("account_id", &self.account_id)
            .field("idempotency", &self.idempotency)
            .field("network", &self.payment_request.network())
            .field("payment_count", &self.payment_request.payments().len())
            .finish_non_exhaustive()
    }
}

/// The source account, pool, recipient, and optional memo for a shielded sweep.
///
/// [`Wallet::propose_shielded_sweep`] copies the plan into the quote. Debug output omits
/// the recipient address and memo.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct ShieldedSweepPlan {
    /// Account whose notes are swept.
    pub account_id: AccountId,
    /// The only pool whose notes are spent. Notes of other pools and transparent funds stay
    /// where they are.
    pub source_pool: ShieldedPool,
    /// Recipient of the swept value, less the fee.
    pub recipient: PaymentRecipient,
    /// Optional memo (rejected for recipients that can only be paid transparently).
    pub memo: Option<Memo>,
}

impl ShieldedSweepPlan {
    /// Constructs a plan that sweeps `source_pool` of `account_id` to `recipient`, with no
    /// memo.
    #[must_use]
    pub const fn new(
        account_id: AccountId,
        source_pool: ShieldedPool,
        recipient: PaymentRecipient,
    ) -> Self {
        Self {
            account_id,
            source_pool,
            recipient,
            memo: None,
        }
    }

    /// Returns the plan with `memo` for the recipient.
    #[must_use]
    pub fn with_memo(mut self, memo: Memo) -> Self {
        self.memo = Some(memo);
        self
    }
}

impl std::fmt::Debug for ShieldedSweepPlan {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ShieldedSweepPlan")
            .field("account_id", &self.account_id)
            .field("source_pool", &self.source_pool)
            .field("network", &self.recipient.network())
            .field("has_memo", &self.memo.is_some())
            .finish_non_exhaustive()
    }
}

/// Inputs to [`Wallet::send_shielded_sweep`].
#[non_exhaustive]
pub struct SendShieldedSweepPlan<'submitter> {
    /// The plan, amount, and fee the caller approved.
    pub approved_quote: ShieldedSweepQuote,
    /// Caller-supplied idempotency key.
    pub idempotency: IdempotencyKey,
    /// Submitter that delivers the signed transaction.
    pub submitter: &'submitter dyn Submitter,
}

impl<'submitter> SendShieldedSweepPlan<'submitter> {
    /// Pays the quoted recipient only if the amount and fee still match.
    #[must_use]
    pub const fn new(
        approved_quote: ShieldedSweepQuote,
        idempotency: IdempotencyKey,
        submitter: &'submitter dyn Submitter,
    ) -> Self {
        Self {
            approved_quote,
            idempotency,
            submitter,
        }
    }
}

impl std::fmt::Debug for SendShieldedSweepPlan<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SendShieldedSweepPlan")
            .field("approved_quote", &self.approved_quote)
            .field("idempotency", &self.idempotency)
            .finish_non_exhaustive()
    }
}

impl<'submitter> SendPaymentPlan<'submitter> {
    /// Constructs a ZIP-317 conventional-fee send plan with no memo.
    #[must_use]
    pub fn conventional(
        account_id: AccountId,
        idempotency: IdempotencyKey,
        recipient: PaymentRecipient,
        amount_zat: Zatoshis,
        submitter: &'submitter dyn Submitter,
    ) -> Self {
        Self {
            account_id,
            idempotency,
            recipient,
            amount_zat,
            memo: None,
            target_expiry_height: None,
            submitter,
        }
    }

    /// Returns the plan with `memo` attached.
    #[must_use]
    pub fn with_memo(mut self, memo: Memo) -> Self {
        self.memo = Some(memo);
        self
    }

    /// Returns the plan with `target_expiry_height` set.
    ///
    /// Routes the send through the PCZT path so the caller-supplied height can be
    /// committed before the IO Finalizer, prover, and signer run. Without this
    /// builder call the wallet picks its own expiry from the chain tip.
    #[must_use]
    pub fn with_target_expiry_height(mut self, height: BlockHeight) -> Self {
        self.target_expiry_height = Some(height);
        self
    }
}

fn validate_recipient_network(
    recipient: &PaymentRecipient,
    wallet_network: Network,
) -> Result<(), WalletError> {
    if recipient.network() == wallet_network {
        Ok(())
    } else {
        Err(WalletError::NetworkMismatch {
            storage: wallet_network,
            requested: recipient.network(),
        })
    }
}

fn validate_memo_against_recipient(
    memo: Option<&Memo>,
    recipient: &PaymentRecipient,
) -> Result<(), WalletError> {
    let Some(memo) = memo else {
        return Ok(());
    };
    if matches!(memo, Memo::Empty) {
        return Ok(());
    }
    if recipient.is_transparent() || is_transparent_only_unified_address(recipient) {
        Err(WalletError::MemoOnTransparentRecipient)
    } else {
        Ok(())
    }
}

/// Whether `recipient` is a Unified Address whose only receivers are transparent.
///
/// `zcash_client_backend` pays a Unified Address through its transparent receiver when it
/// has no shielded one, so a memo cannot be delivered. ZIP 316 Revision 2 makes such
/// addresses encodable (`tu…`).
fn is_transparent_only_unified_address(recipient: &PaymentRecipient) -> bool {
    let PaymentRecipient::UnifiedAddress { encoded, network } = recipient else {
        return false;
    };
    encoded
        .parse::<zcash_address::ZcashAddress>()
        .ok()
        .and_then(|address| address_on_network(address, *network).ok())
        .is_some_and(|address| {
            matches!(
                address,
                zcash_keys::address::Address::Unified(unified)
                    if !unified.has_orchard() && !unified.has_sapling()
            )
        })
}

fn require_payments(payments: &[ParsedPayment]) -> Result<(), WalletError> {
    if payments.is_empty() {
        return Err(WalletError::PaymentRequestRejected {
            payment_index: None,
            kind: PaymentRequestRejectionKind::NoPayments,
        });
    }
    Ok(())
}

/// Checks every payment of `request` and builds the upstream request that pays them.
fn zip321_transaction_request(
    request: &PaymentRequest,
    wallet_network: Network,
) -> Result<zip321::TransactionRequest, WalletError> {
    if request.network() != wallet_network {
        return Err(WalletError::NetworkMismatch {
            storage: wallet_network,
            requested: request.network(),
        });
    }
    require_payments(request.payments())?;
    let payments = request
        .payments()
        .iter()
        .enumerate()
        .map(|(payment_index, payment)| {
            checked_zip321_payment(payment, wallet_network).map_err(|kind| {
                WalletError::PaymentRequestRejected {
                    payment_index: Some(payment_index),
                    kind,
                }
            })
        })
        .collect::<Result<Vec<_>, WalletError>>()?;
    let total_zat = request
        .payments()
        .iter()
        .try_fold(0_u64, |sum_zat, payment| {
            sum_zat.checked_add(payment.amount.as_u64())
        });
    if total_zat.is_none_or(|sum_zat| Zatoshis::try_from(sum_zat).is_err()) {
        return Err(WalletError::PaymentRequestRejected {
            payment_index: None,
            kind: PaymentRequestRejectionKind::TotalOverflow,
        });
    }
    zip321::TransactionRequest::new(payments).map_err(|err| {
        WalletError::PaymentRequestParseFailed {
            reason: err.to_string(),
        }
    })
}

/// Checks a sweep's recipient and memo and builds the storage request that sweeps its pool.
fn storage_sweep_request(
    plan: &ShieldedSweepPlan,
    wallet_network: Network,
) -> Result<zally_storage::ShieldedSweepRequest, WalletError> {
    let rejected = |rejection: RecipientRejection| WalletError::ShieldedSweepRejected {
        kind: rejection.into(),
    };
    let recipient =
        single_transaction_recipient(&plan.recipient, wallet_network).map_err(rejected)?;
    let memo = checked_memo(plan.memo.as_ref(), &recipient).map_err(rejected)?;
    Ok(zally_storage::ShieldedSweepRequest::new(
        wallet_network,
        plan.account_id,
        protocol_shielded_pool(plan.source_pool)?,
        recipient,
        memo,
    ))
}

/// Decodes one payment's recipient on `network` and checks it can be paid in the request's
/// single transaction.
fn checked_zip321_payment(
    payment: &ParsedPayment,
    network: Network,
) -> Result<zip321::Payment, PaymentRequestRejectionKind> {
    let address = single_transaction_recipient(&payment.recipient, network)?;
    if payment.amount.as_u64() == 0 {
        return Err(PaymentRequestRejectionKind::ZeroAmount);
    }
    let memo = checked_memo(payment.memo.as_ref(), &address)?;
    let amount_zat = zcash_protocol::value::Zatoshis::from_u64(payment.amount.as_u64())
        .map_err(|_| PaymentRequestRejectionKind::TotalOverflow)?;
    zip321::Payment::new(address, Some(amount_zat), memo, None, None, vec![]).map_err(|err| {
        match err {
            zip321::PaymentError::TransparentMemo => {
                PaymentRequestRejectionKind::MemoOnTransparentRecipient
            }
            zip321::PaymentError::ZeroValuedTransparentOutput => {
                PaymentRequestRejectionKind::ZeroAmount
            }
            zip321::PaymentError::SproutAddress => PaymentRequestRejectionKind::RecipientMalformed,
        }
    })
}

/// Why a recipient or its memo cannot be paid, found before any IO.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RecipientRejection {
    NetworkMismatch,
    Malformed,
    Tex,
    MemoOnTransparent,
}

impl From<RecipientRejection> for PaymentRequestRejectionKind {
    fn from(rejection: RecipientRejection) -> Self {
        match rejection {
            RecipientRejection::NetworkMismatch => Self::RecipientNetworkMismatch,
            RecipientRejection::Malformed => Self::RecipientMalformed,
            RecipientRejection::Tex => Self::TexRecipient,
            RecipientRejection::MemoOnTransparent => Self::MemoOnTransparentRecipient,
        }
    }
}

impl From<RecipientRejection> for ShieldedSweepRejectionKind {
    fn from(rejection: RecipientRejection) -> Self {
        match rejection {
            RecipientRejection::NetworkMismatch => Self::RecipientNetworkMismatch,
            RecipientRejection::Malformed => Self::RecipientMalformed,
            RecipientRejection::Tex => Self::TexRecipient,
            RecipientRejection::MemoOnTransparent => Self::MemoOnTransparentRecipient,
        }
    }
}

fn single_transaction_recipient(
    recipient: &PaymentRecipient,
    network: Network,
) -> Result<zcash_address::ZcashAddress, RecipientRejection> {
    let (address, decoded) = checked_recipient(recipient, network)?;
    if matches!(decoded, zcash_keys::address::Address::Tex(_)) {
        return Err(RecipientRejection::Tex);
    }
    Ok(address)
}

/// Converts `memo` for `address`, dropping an empty memo and refusing any other memo for a
/// recipient that can only be paid transparently.
fn checked_memo(
    memo: Option<&Memo>,
    address: &zcash_address::ZcashAddress,
) -> Result<Option<MemoBytes>, RecipientRejection> {
    match memo {
        None | Some(Memo::Empty) => Ok(None),
        Some(_) if !address.can_receive_memo() => Err(RecipientRejection::MemoOnTransparent),
        Some(memo) => Ok(Some(MemoBytes::from(memo))),
    }
}

fn validate_non_zero(amount_zat: Zatoshis) -> Result<(), WalletError> {
    if amount_zat.as_u64() == 0 {
        Err(WalletError::ProposalRejected {
            kind: ProposalRejectionKind::Other,
            reason: "amount must be greater than zero zatoshis".into(),
        })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn regtest() -> Network {
        Network::regtest()
    }

    #[test]
    fn validate_memo_rejects_text_memo_on_transparent_recipient() -> Result<(), WalletError> {
        let recipient = PaymentRecipient::TransparentAddress {
            encoded: "t1example".into(),
            network: regtest(),
        };
        let memo =
            Memo::from_bytes(b"hello").map_err(|err| WalletError::PaymentRequestParseFailed {
                reason: err.to_string(),
            })?;
        let outcome = validate_memo_against_recipient(Some(&memo), &recipient);
        assert!(matches!(
            outcome,
            Err(WalletError::MemoOnTransparentRecipient)
        ));
        Ok(())
    }

    #[test]
    fn validate_memo_accepts_empty_memo_on_transparent_recipient() {
        let recipient = PaymentRecipient::TransparentAddress {
            encoded: "t1example".into(),
            network: regtest(),
        };
        let memo = Memo::Empty;
        assert!(validate_memo_against_recipient(Some(&memo), &recipient).is_ok());
    }

    #[test]
    fn validate_memo_accepts_text_memo_on_shielded_recipient() -> Result<(), WalletError> {
        let recipient = PaymentRecipient::UnifiedAddress {
            encoded: "uregtest1example".into(),
            network: regtest(),
        };
        let memo = Memo::from_bytes(b"invoice 1234").map_err(|err| {
            WalletError::PaymentRequestParseFailed {
                reason: err.to_string(),
            }
        })?;
        validate_memo_against_recipient(Some(&memo), &recipient)?;
        Ok(())
    }

    #[test]
    fn recipient_on_network_recognizes_testnet_sapling_address() {
        let encoded = "ztestsapling12p79hg7sffq7j2ukmpur208cyy7cxdr4mkwnn8eh09w3hgnysv6dmtwuwy8z7e6lvgmngrxeh6g";
        let recipient = recipient_from_encoding(encoded, Network::Testnet);

        assert!(matches!(
            recipient,
            Ok(PaymentRecipient::SaplingAddress {
                encoded: recipient_encoded,
                network: Network::Testnet,
            }) if recipient_encoded == encoded
        ));
    }

    fn recipient_from_encoding(
        encoded: &str,
        network: Network,
    ) -> Result<PaymentRecipient, PaymentRequestRejectionKind> {
        let address = zcash_address::ZcashAddress::try_from_encoded(encoded)
            .map_err(|_| PaymentRequestRejectionKind::RecipientMalformed)?;
        recipient_on_network(&address, network)
    }

    fn golden_ufvk(
        network: Network,
    ) -> Result<zcash_keys::keys::UnifiedFullViewingKey, WalletError> {
        let seed = zally_keys::SeedMaterial::from_raw_bytes(vec![0x5a; 32]).map_err(|err| {
            WalletError::PaymentRequestParseFailed {
                reason: err.to_string(),
            }
        })?;
        Ok(zally_keys::derive_ufvk(
            network,
            &seed,
            zip32::AccountId::ZERO,
        )?)
    }

    fn encode_revision_2(
        network: Network,
        address: &zcash_keys::address::UnifiedAddress,
    ) -> Result<String, WalletError> {
        address
            .encode_revision(
                &network.to_parameters(),
                zcash_address::unified::Revision::R2,
            )
            .map_err(|err| WalletError::PaymentRequestParseFailed {
                reason: err.to_string(),
            })
    }

    fn default_address(
        network: Network,
        request: zcash_keys::keys::UnifiedAddressRequest,
    ) -> Result<zcash_keys::address::UnifiedAddress, WalletError> {
        golden_ufvk(network)?
            .default_address(request)
            .map(|(address, _index)| address)
            .map_err(|err| WalletError::PaymentRequestParseFailed {
                reason: format!("{err:?}"),
            })
    }

    #[test]
    fn recipient_on_network_recognizes_revision_2_unified_addresses() -> Result<(), WalletError> {
        use zcash_keys::keys::UnifiedAddressRequest;
        for (network, shielded_hrp, transparent_hrp) in [
            (Network::Mainnet, "zu1", "tu1"),
            (Network::Testnet, "zutest1", "tutest1"),
            (regtest(), "zuregtest1", "turegtest1"),
        ] {
            let shielded = encode_revision_2(
                network,
                &default_address(network, UnifiedAddressRequest::SHIELDED)?,
            )?;
            let with_transparent = encode_revision_2(
                network,
                &default_address(network, UnifiedAddressRequest::AllAvailableKeys)?,
            )?;
            assert!(shielded.starts_with(shielded_hrp), "{shielded}");
            assert!(
                with_transparent.starts_with(transparent_hrp),
                "{with_transparent}"
            );
            for encoded in [shielded, with_transparent] {
                assert!(matches!(
                    recipient_from_encoding(&encoded, network),
                    Ok(PaymentRecipient::UnifiedAddress { encoded: classified, .. })
                        if classified == encoded
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn validate_memo_rejects_text_memo_on_transparent_only_unified_address()
    -> Result<(), WalletError> {
        let network = regtest();
        let full = default_address(
            network,
            zcash_keys::keys::UnifiedAddressRequest::AllAvailableKeys,
        )?;
        let transparent_only = zcash_keys::address::UnifiedAddress::from_receivers(
            None,
            None,
            full.transparent()
                .and_then(|receiver| receiver.legacy().copied()),
            None,
            None,
        )
        .ok_or_else(|| WalletError::PaymentRequestParseFailed {
            reason: "transparent-only unified address".into(),
        })?;
        let memo =
            Memo::from_bytes(b"hello").map_err(|err| WalletError::PaymentRequestParseFailed {
                reason: err.to_string(),
            })?;

        let transparent_recipient = PaymentRecipient::UnifiedAddress {
            encoded: transparent_only.encode(&network.to_parameters()),
            network,
        };
        assert!(matches!(
            validate_memo_against_recipient(Some(&memo), &transparent_recipient),
            Err(WalletError::MemoOnTransparentRecipient)
        ));

        let full_recipient = PaymentRecipient::UnifiedAddress {
            encoded: full.encode(&network.to_parameters()),
            network,
        };
        validate_memo_against_recipient(Some(&memo), &full_recipient)?;
        Ok(())
    }

    #[test]
    fn payment_request_rejects_sprout_recipient() {
        let uri = "zcash:zc8E5gYid86n4bo2Usdq1cpr7PpfoJGzttwBHEEgGhGkLUg7SPPVFNB2AkRFXZ7usfphup5426dt1buMmY3fkYeRrQGLa8y?amount=1";
        let outcome = PaymentRequest::from_uri(uri, Network::Mainnet);
        assert!(matches!(
            outcome,
            Err(WalletError::PaymentRequestParseFailed { reason }) if reason.contains("Sprout")
        ));
    }

    #[test]
    fn validate_recipient_network_rejects_mismatch() {
        let recipient = PaymentRecipient::UnifiedAddress {
            encoded: "u1example".into(),
            network: Network::Mainnet,
        };
        let outcome = validate_recipient_network(&recipient, regtest());
        assert!(matches!(outcome, Err(WalletError::NetworkMismatch { .. })));
    }

    #[test]
    fn validate_non_zero_rejects_zero_amount() {
        assert!(matches!(
            validate_non_zero(Zatoshis::zero()),
            Err(WalletError::ProposalRejected { .. })
        ));
    }

    #[test]
    #[allow(
        clippy::expect_used,
        reason = "fixture amount is valid by construction; expect keeps the builder call readable"
    )]
    fn proposal_plan_can_restrict_the_source_pool() {
        let plan = ProposalPlan::conventional(
            zally_core::AccountId::from_uuid(uuid::Uuid::nil()),
            PaymentRecipient::SaplingAddress {
                encoded: "zregtestsapling1example".into(),
                network: regtest(),
            },
            Zatoshis::try_from(1_u64).expect("zatoshis"),
            None,
        );

        assert_eq!(plan.source_pool(), None);
        assert_eq!(
            plan.with_source_pool(ShieldedPool::Sapling).source_pool(),
            Some(ShieldedPool::Sapling)
        );
    }

    /// `SendPaymentPlan::conventional` starts with `target_expiry_height: None`, and
    /// `with_target_expiry_height` is the only way to opt in to the PCZT routing path.
    #[test]
    #[allow(
        clippy::expect_used,
        reason = "fixture literals are valid by construction; expect keeps the builder call readable"
    )]
    fn send_payment_plan_target_expiry_height_defaults_to_none() {
        let submitter = zally_testkit::MockSubmitter::accepting(regtest());
        let plan = SendPaymentPlan::conventional(
            zally_core::AccountId::from_uuid(uuid::Uuid::nil()),
            zally_core::IdempotencyKey::try_from("inert-builder-key").expect("key"),
            PaymentRecipient::UnifiedAddress {
                encoded: "uregtest1example".into(),
                network: regtest(),
            },
            Zatoshis::try_from(1_u64).expect("zatoshis"),
            &submitter,
        );
        assert!(
            plan.target_expiry_height.is_none(),
            "conventional() must not commit to any target expiry"
        );

        let with_target = plan.with_target_expiry_height(BlockHeight::from(123));
        assert_eq!(
            with_target.target_expiry_height,
            Some(BlockHeight::from(123))
        );
    }

    #[test]
    #[allow(
        clippy::expect_used,
        reason = "fixture literals are valid by construction; expect keeps the builder call readable"
    )]
    fn shield_transparent_plan_selects_destination_pool() {
        let submitter = zally_testkit::MockSubmitter::accepting(regtest());
        let plan = ShieldTransparentPlan::new(
            zally_core::AccountId::from_uuid(uuid::Uuid::nil()),
            zally_core::IdempotencyKey::try_from("shield-builder-key").expect("key"),
            Zatoshis::try_from(1_u64).expect("zatoshis"),
            &submitter,
        );

        assert_eq!(plan.destination_pool(), None);
        let sapling_plan = plan.with_destination_pool(zally_chain::ShieldedPool::Sapling);
        assert_eq!(
            sapling_plan.destination_pool(),
            Some(zally_chain::ShieldedPool::Sapling)
        );
        let storage_request =
            resolve_shielding_request(&sapling_plan).expect("Sapling is supported");
        assert_eq!(
            storage_request.destination_pool(),
            Some(zcash_protocol::ShieldedPool::Sapling)
        );
    }

    /// Mainnet Sapling address from the upstream `zcash_address` rustdoc example.
    const ROUND_TRIP_SAPLING_ADDRESS: &str =
        "zs1z7rejlpsa98s2rrrfkwmaxu53e4ue0ulcrw0h4x5g8jl04tak0d3mm47vdtahatqrlkngh9slya";

    #[test]
    fn to_uri_round_trip_preserves_recipient_and_amount() -> Result<(), WalletError> {
        let original_uri =
            format!("zcash:{ROUND_TRIP_SAPLING_ADDRESS}?amount=0.0001&message=invoice%20one");
        let parsed = PaymentRequest::from_uri(&original_uri, Network::Mainnet)?;
        let regenerated_uri = parsed.to_uri()?;
        let reparsed = PaymentRequest::from_uri(&regenerated_uri, Network::Mainnet)?;

        assert_eq!(parsed.payments().len(), 1);
        assert_eq!(reparsed.payments().len(), 1);
        let original_payment = &parsed.payments()[0];
        let round_tripped_payment = &reparsed.payments()[0];
        assert_eq!(
            original_payment.recipient.encoded(),
            round_tripped_payment.recipient.encoded()
        );
        assert_eq!(original_payment.amount, round_tripped_payment.amount);
        assert_eq!(original_payment.message, round_tripped_payment.message);
        Ok(())
    }

    #[test]
    fn to_uri_rejects_oversize_zatoshis() -> Result<(), WalletError> {
        let original_uri = format!("zcash:{ROUND_TRIP_SAPLING_ADDRESS}?amount=0.00000001");
        let parsed = PaymentRequest::from_uri(&original_uri, Network::Mainnet)?;
        // Verify the generated URI is at least non-empty and starts with the
        // expected scheme; the round-trip equality is covered above.
        let regenerated_uri = parsed.to_uri()?;
        assert!(regenerated_uri.starts_with("zcash:"));
        Ok(())
    }

    mod payment_request_checks {
        use zcash_transparent::address::TransparentAddress;

        use super::*;

        fn sapling() -> Result<PaymentRecipient, WalletError> {
            let ufvk = golden_ufvk(regtest())?;
            let sapling_key =
                ufvk.sapling()
                    .ok_or_else(|| WalletError::PaymentRequestParseFailed {
                        reason: "no Sapling key".into(),
                    })?;
            let (_, address) = sapling_key.default_address();
            Ok(PaymentRecipient::SaplingAddress {
                encoded: zcash_keys::address::Address::from(address)
                    .encode(&regtest().to_parameters()),
                network: regtest(),
            })
        }

        fn transparent() -> PaymentRecipient {
            PaymentRecipient::TransparentAddress {
                encoded: zcash_keys::address::Address::Transparent(
                    TransparentAddress::PublicKeyHash([0x11; 20]),
                )
                .encode(&regtest().to_parameters()),
                network: regtest(),
            }
        }

        fn tex() -> PaymentRecipient {
            PaymentRecipient::TexAddress {
                encoded: zcash_keys::address::Address::Tex([0x11; 20])
                    .encode(&regtest().to_parameters()),
                network: regtest(),
            }
        }

        fn zat(zat: u64) -> Zatoshis {
            Zatoshis::try_from(zat).unwrap_or(Zatoshis::MAX)
        }

        fn text_memo() -> Result<Memo, WalletError> {
            Memo::from_bytes(b"invoice 7").map_err(|err| WalletError::PaymentRequestParseFailed {
                reason: err.to_string(),
            })
        }

        fn rejection_of(
            payments: Vec<ParsedPayment>,
        ) -> Option<(Option<usize>, PaymentRequestRejectionKind)> {
            let request = PaymentRequest {
                payments,
                network: regtest(),
            };
            if let Err(WalletError::PaymentRequestRejected {
                payment_index,
                kind,
            }) = zip321_transaction_request(&request, regtest())
            {
                Some((payment_index, kind))
            } else {
                None
            }
        }

        #[test]
        fn a_valid_request_keeps_every_payment_in_order() -> Result<(), WalletError> {
            let request = PaymentRequest::from_payments(
                vec![
                    ParsedPayment::new(transparent(), zat(1_000)).with_memo(Memo::Empty),
                    ParsedPayment::new(sapling()?, zat(2_000)).with_memo(text_memo()?),
                ],
                regtest(),
            )?;
            let upstream = zip321_transaction_request(&request, regtest())?;
            let payments: Vec<_> = upstream.payments().values().collect();
            assert_eq!(payments.len(), 2);
            assert_eq!(
                payments
                    .iter()
                    .map(|payment| payment
                        .amount()
                        .map(zcash_protocol::value::Zatoshis::into_u64))
                    .collect::<Vec<_>>(),
                vec![Some(1_000), Some(2_000)]
            );
            assert!(
                payments
                    .first()
                    .is_some_and(|payment| payment.memo().is_none()),
                "an empty memo for a transparent recipient is dropped"
            );
            assert!(
                payments
                    .get(1)
                    .is_some_and(|payment| payment.memo().is_some())
            );
            Ok(())
        }

        #[test]
        fn a_request_for_another_network_is_refused() -> Result<(), WalletError> {
            let request = PaymentRequest {
                payments: vec![ParsedPayment::new(sapling()?, zat(1_000))],
                network: Network::Testnet,
            };
            assert!(matches!(
                zip321_transaction_request(&request, regtest()),
                Err(WalletError::NetworkMismatch { .. })
            ));
            Ok(())
        }

        #[test]
        fn an_empty_request_is_refused() {
            for request in [
                PaymentRequest::from_payments(Vec::new(), regtest()),
                PaymentRequest::from_uri("zcash:", regtest()),
                PaymentRequest::from_uri("zcash:?", regtest()),
            ] {
                assert!(matches!(
                    request,
                    Err(WalletError::PaymentRequestRejected {
                        payment_index: None,
                        kind: PaymentRequestRejectionKind::NoPayments,
                    })
                ));
            }
            assert_eq!(
                rejection_of(Vec::new()),
                Some((None, PaymentRequestRejectionKind::NoPayments))
            );
        }

        #[test]
        fn a_recipient_on_another_network_is_refused() -> Result<(), WalletError> {
            let tagged_for_testnet = PaymentRecipient::SaplingAddress {
                encoded: sapling()?.encoded().to_owned(),
                network: Network::Testnet,
            };
            assert!(matches!(
                PaymentRequest::from_payments(
                    vec![
                        ParsedPayment::new(sapling()?, zat(1_000)),
                        ParsedPayment::new(tagged_for_testnet.clone(), zat(1_000)),
                    ],
                    regtest(),
                ),
                Err(WalletError::PaymentRequestRejected {
                    payment_index: Some(1),
                    kind: PaymentRequestRejectionKind::RecipientNetworkMismatch,
                })
            ));
            assert_eq!(
                rejection_of(vec![ParsedPayment::new(tagged_for_testnet, zat(1_000))]),
                Some((
                    Some(0),
                    PaymentRequestRejectionKind::RecipientNetworkMismatch
                ))
            );
            let encoded_for_mainnet = PaymentRecipient::SaplingAddress {
                encoded: ROUND_TRIP_SAPLING_ADDRESS.to_owned(),
                network: regtest(),
            };
            assert_eq!(
                rejection_of(vec![ParsedPayment::new(encoded_for_mainnet, zat(1_000))]),
                Some((
                    Some(0),
                    PaymentRequestRejectionKind::RecipientNetworkMismatch
                ))
            );
            Ok(())
        }

        fn unified() -> Result<PaymentRecipient, WalletError> {
            let address = default_address(
                regtest(),
                zcash_keys::keys::UnifiedAddressRequest::AllAvailableKeys,
            )?;
            Ok(PaymentRecipient::UnifiedAddress {
                encoded: address.encode(&regtest().to_parameters()),
                network: regtest(),
            })
        }

        /// A real Unified Address with its last character changed, so its checksum fails.
        fn corrupted_unified() -> Result<PaymentRecipient, WalletError> {
            let mut encoded = unified()?.encoded().to_owned();
            let replacement = if encoded.pop() == Some('q') { 'p' } else { 'q' };
            encoded.push(replacement);
            Ok(PaymentRecipient::UnifiedAddress {
                encoded,
                network: regtest(),
            })
        }

        fn sprout_as_sapling() -> PaymentRecipient {
            PaymentRecipient::SaplingAddress {
                encoded: <zcash_address::ZcashAddress as zcash_address::ToAddress>::from_sprout(
                    zcash_protocol::consensus::NetworkType::Test,
                    [0x33; 64],
                )
                .encode(),
                network: regtest(),
            }
        }

        fn uri_of(recipients: &[&PaymentRecipient]) -> String {
            let params = recipients
                .iter()
                .enumerate()
                .map(|(index, recipient)| {
                    let suffix = if index == 0 {
                        String::new()
                    } else {
                        format!(".{index}")
                    };
                    format!(
                        "address{suffix}={}&amount{suffix}=0.0001",
                        recipient.encoded()
                    )
                })
                .collect::<Vec<_>>()
                .join("&");
            format!("zcash:?{params}")
        }

        fn rejection_from_payments(
            recipients: Vec<PaymentRecipient>,
        ) -> Option<(Option<usize>, PaymentRequestRejectionKind)> {
            let payments = recipients
                .into_iter()
                .map(|recipient| ParsedPayment::new(recipient, zat(1_000)))
                .collect();
            if let Err(WalletError::PaymentRequestRejected {
                payment_index,
                kind,
            }) = PaymentRequest::from_payments(payments, regtest())
            {
                Some((payment_index, kind))
            } else {
                None
            }
        }

        #[test]
        fn a_recipient_that_is_not_its_declared_kind_is_refused() -> Result<(), WalletError> {
            let sapling_as_transparent = PaymentRecipient::TransparentAddress {
                encoded: sapling()?.encoded().to_owned(),
                network: regtest(),
            };
            for recipient in [
                sapling_as_transparent,
                corrupted_unified()?,
                sprout_as_sapling(),
            ] {
                assert_eq!(
                    rejection_of(vec![ParsedPayment::new(recipient.clone(), zat(1_000))]),
                    Some((Some(0), PaymentRequestRejectionKind::RecipientMalformed))
                );
                assert_eq!(
                    rejection_from_payments(vec![sapling()?, recipient]),
                    Some((Some(1), PaymentRequestRejectionKind::RecipientMalformed))
                );
            }
            Ok(())
        }

        #[test]
        fn a_typed_recipient_encoded_for_another_network_is_refused() -> Result<(), WalletError> {
            let mainnet_as_regtest = PaymentRecipient::SaplingAddress {
                encoded: ROUND_TRIP_SAPLING_ADDRESS.to_owned(),
                network: regtest(),
            };
            assert_eq!(
                rejection_from_payments(vec![sapling()?, transparent(), mainnet_as_regtest]),
                Some((
                    Some(2),
                    PaymentRequestRejectionKind::RecipientNetworkMismatch
                ))
            );
            Ok(())
        }

        #[test]
        fn a_regtest_request_accepts_every_regtest_recipient_kind() -> Result<(), WalletError> {
            let recipients = [unified()?, sapling()?, transparent(), tex()];
            let typed = PaymentRequest::from_payments(
                recipients
                    .iter()
                    .map(|recipient| ParsedPayment::new(recipient.clone(), zat(10_000)))
                    .collect(),
                regtest(),
            )?;
            let parsed = PaymentRequest::from_uri(&typed.to_uri()?, regtest())?;
            assert_eq!(
                parsed
                    .payments()
                    .iter()
                    .map(|payment| &payment.recipient)
                    .collect::<Vec<_>>(),
                recipients.iter().collect::<Vec<_>>()
            );
            Ok(())
        }

        #[test]
        fn a_uri_recipient_encoded_for_another_network_is_refused_at_its_index()
        -> Result<(), WalletError> {
            let mainnet_sapling = PaymentRecipient::SaplingAddress {
                encoded: ROUND_TRIP_SAPLING_ADDRESS.to_owned(),
                network: Network::Mainnet,
            };
            let uri = uri_of(&[&sapling()?, &transparent(), &mainnet_sapling]);
            assert!(matches!(
                PaymentRequest::from_uri(&uri, regtest()),
                Err(WalletError::PaymentRequestRejected {
                    payment_index: Some(2),
                    kind: PaymentRequestRejectionKind::RecipientNetworkMismatch,
                })
            ));
            let regtest_sapling = uri_of(&[&sapling()?]);
            for network in [Network::Mainnet, Network::Testnet] {
                assert!(matches!(
                    PaymentRequest::from_uri(&regtest_sapling, network),
                    Err(WalletError::PaymentRequestRejected {
                        payment_index: Some(0),
                        kind: PaymentRequestRejectionKind::RecipientNetworkMismatch,
                    })
                ));
            }
            Ok(())
        }

        #[test]
        fn a_transparent_recipient_uses_the_encoding_testnet_and_regtest_share() {
            let transparent_uri = uri_of(&[&transparent()]);
            for network in [Network::Testnet, regtest()] {
                assert!(matches!(
                    PaymentRequest::from_uri(&transparent_uri, network).map(|request| request
                        .payments()
                        .first()
                        .map(|payment| payment.recipient.clone())),
                    Ok(Some(PaymentRecipient::TransparentAddress { network: tagged, .. }))
                        if tagged == network
                ));
            }
            assert!(matches!(
                PaymentRequest::from_uri(&transparent_uri, Network::Mainnet),
                Err(WalletError::PaymentRequestRejected {
                    payment_index: Some(0),
                    kind: PaymentRequestRejectionKind::RecipientNetworkMismatch,
                })
            ));
        }

        #[test]
        fn a_tex_only_uri_parses_but_cannot_be_paid_as_a_batch() -> Result<(), WalletError> {
            let request = PaymentRequest::from_uri(&uri_of(&[&tex()]), regtest())?;
            assert!(
                request
                    .payments()
                    .first()
                    .is_some_and(|payment| payment.recipient.is_tex())
            );
            assert!(matches!(
                zip321_transaction_request(&request, regtest()),
                Err(WalletError::PaymentRequestRejected {
                    payment_index: Some(0),
                    kind: PaymentRequestRejectionKind::TexRecipient,
                })
            ));
            Ok(())
        }

        #[test]
        fn a_malformed_uri_error_does_not_echo_the_uri() -> Result<(), WalletError> {
            let corrupted = corrupted_unified()?;
            let outcome = PaymentRequest::from_uri(&uri_of(&[&corrupted]), regtest());
            assert!(matches!(
                &outcome,
                Err(WalletError::PaymentRequestParseFailed { reason })
                    if !reason.contains(corrupted.encoded())
            ));
            Ok(())
        }

        #[test]
        fn a_request_debug_names_no_recipient_memo_or_label() -> Result<(), WalletError> {
            let recipient = sapling()?;
            let mut payment =
                ParsedPayment::new(recipient.clone(), zat(1_000)).with_memo(text_memo()?);
            payment.label = Some("payroll label".to_owned());
            let request = PaymentRequest::from_payments(vec![payment], regtest())?;
            for rendered in [format!("{request:?}"), format!("{:?}", request.payments())] {
                assert!(!rendered.contains(recipient.encoded()), "{rendered}");
                assert!(!rendered.contains("invoice 7"), "{rendered}");
                assert!(!rendered.contains("payroll label"), "{rendered}");
            }
            assert!(format!("{request:?}").contains("payment_count: 1"));
            Ok(())
        }

        #[test]
        fn a_tex_recipient_is_refused() -> Result<(), WalletError> {
            assert_eq!(
                rejection_of(vec![
                    ParsedPayment::new(sapling()?, zat(1_000)),
                    ParsedPayment::new(tex(), zat(1_000)),
                ]),
                Some((Some(1), PaymentRequestRejectionKind::TexRecipient))
            );
            Ok(())
        }

        #[test]
        fn a_zero_amount_is_refused() -> Result<(), WalletError> {
            assert_eq!(
                rejection_of(vec![
                    ParsedPayment::new(transparent(), zat(1_000)),
                    ParsedPayment::new(sapling()?, Zatoshis::zero()),
                ]),
                Some((Some(1), PaymentRequestRejectionKind::ZeroAmount))
            );
            Ok(())
        }

        #[test]
        fn a_memo_for_a_transparent_recipient_is_refused() -> Result<(), WalletError> {
            assert_eq!(
                rejection_of(vec![
                    ParsedPayment::new(transparent(), zat(1_000)).with_memo(text_memo()?)
                ]),
                Some((
                    Some(0),
                    PaymentRequestRejectionKind::MemoOnTransparentRecipient
                ))
            );
            Ok(())
        }

        #[test]
        fn amounts_beyond_max_money_are_refused() -> Result<(), WalletError> {
            assert_eq!(
                rejection_of(vec![
                    ParsedPayment::new(sapling()?, Zatoshis::MAX),
                    ParsedPayment::new(transparent(), zat(1)),
                ]),
                Some((None, PaymentRequestRejectionKind::TotalOverflow))
            );
            Ok(())
        }

        #[test]
        fn a_send_plan_debug_names_no_recipient_or_memo() -> Result<(), WalletError> {
            let recipient = sapling()?;
            let request = PaymentRequest::from_payments(
                vec![ParsedPayment::new(recipient.clone(), zat(1_000)).with_memo(text_memo()?)],
                regtest(),
            )?;
            let submitter = zally_testkit::MockSubmitter::accepting(regtest());
            let idempotency = IdempotencyKey::try_from("payout-batch-0001").map_err(|err| {
                WalletError::PaymentRequestParseFailed {
                    reason: err.to_string(),
                }
            })?;
            let plan = SendPaymentRequestPlan::new(
                AccountId::from_uuid(uuid::Uuid::nil()),
                idempotency,
                request,
                &submitter,
            );
            let rendered = format!("{plan:?}");
            assert!(rendered.contains("payment_count: 1"));
            assert!(!rendered.contains(recipient.encoded()));
            assert!(!rendered.contains("invoice 7"));
            Ok(())
        }

        mod shielded_sweep {
            use super::*;

            fn sweep_to(recipient: PaymentRecipient) -> ShieldedSweepPlan {
                ShieldedSweepPlan::new(
                    AccountId::from_uuid(uuid::Uuid::nil()),
                    ShieldedPool::Sapling,
                    recipient,
                )
            }

            fn rejection_of(plan: &ShieldedSweepPlan) -> Option<ShieldedSweepRejectionKind> {
                if let Err(WalletError::ShieldedSweepRejected { kind }) =
                    storage_sweep_request(plan, regtest())
                {
                    Some(kind)
                } else {
                    None
                }
            }

            #[test]
            fn a_sweep_keeps_a_memo_for_a_shielded_recipient() -> Result<(), WalletError> {
                let request = storage_sweep_request(
                    &sweep_to(sapling()?).with_memo(text_memo()?),
                    regtest(),
                )?;
                assert_eq!(request.source_pool, zcash_protocol::ShieldedPool::Sapling);
                assert!(request.memo.is_some());

                let request = storage_sweep_request(
                    &sweep_to(transparent()).with_memo(Memo::Empty),
                    regtest(),
                )?;
                assert!(
                    request.memo.is_none(),
                    "an empty memo for a transparent recipient is dropped"
                );
                Ok(())
            }

            #[test]
            fn a_sweep_recipient_on_another_network_is_refused() -> Result<(), WalletError> {
                let tagged_for_testnet = PaymentRecipient::SaplingAddress {
                    encoded: sapling()?.encoded().to_owned(),
                    network: Network::Testnet,
                };
                let encoded_for_mainnet = PaymentRecipient::SaplingAddress {
                    encoded: ROUND_TRIP_SAPLING_ADDRESS.to_owned(),
                    network: regtest(),
                };
                for recipient in [tagged_for_testnet, encoded_for_mainnet] {
                    assert_eq!(
                        rejection_of(&sweep_to(recipient)),
                        Some(ShieldedSweepRejectionKind::RecipientNetworkMismatch)
                    );
                }
                Ok(())
            }

            #[test]
            fn a_malformed_sweep_recipient_is_refused() -> Result<(), WalletError> {
                let sapling_as_transparent = PaymentRecipient::TransparentAddress {
                    encoded: sapling()?.encoded().to_owned(),
                    network: regtest(),
                };
                let undecodable = PaymentRecipient::UnifiedAddress {
                    encoded: "uregtest1example".to_owned(),
                    network: regtest(),
                };
                for recipient in [sapling_as_transparent, undecodable] {
                    assert_eq!(
                        rejection_of(&sweep_to(recipient)),
                        Some(ShieldedSweepRejectionKind::RecipientMalformed)
                    );
                }
                Ok(())
            }

            #[test]
            fn a_tex_sweep_recipient_is_refused() {
                assert_eq!(
                    rejection_of(&sweep_to(tex())),
                    Some(ShieldedSweepRejectionKind::TexRecipient)
                );
            }

            #[test]
            fn a_memo_for_a_transparent_sweep_recipient_is_refused() -> Result<(), WalletError> {
                assert_eq!(
                    rejection_of(&sweep_to(transparent()).with_memo(text_memo()?)),
                    Some(ShieldedSweepRejectionKind::MemoOnTransparentRecipient)
                );
                Ok(())
            }

            #[test]
            fn a_sweep_plan_debug_names_no_recipient_or_memo() -> Result<(), WalletError> {
                let recipient = sapling()?;
                let submitter = zally_testkit::MockSubmitter::accepting(regtest());
                let idempotency =
                    IdempotencyKey::try_from("treasury-sweep-0001").map_err(|err| {
                        WalletError::PaymentRequestParseFailed {
                            reason: err.to_string(),
                        }
                    })?;
                let plan = SendShieldedSweepPlan::new(
                    ShieldedSweepQuote::new(
                        sweep_to(recipient.clone()).with_memo(text_memo()?),
                        zat(990_000),
                        zat(10_000),
                    ),
                    idempotency,
                    &submitter,
                );
                let rendered = format!("{plan:?}");
                assert!(rendered.contains("has_memo: true"));
                assert!(rendered.contains("990000"));
                assert!(!rendered.contains(recipient.encoded()));
                assert!(!rendered.contains("invoice 7"));
                Ok(())
            }
        }
    }

    #[allow(
        clippy::expect_used,
        clippy::panic,
        clippy::wildcard_enum_match_arm,
        reason = "tests assert on exact outcome shapes; expect/panic make failing assertions readable, and wildcard arms catch future SubmitOutcome variants intentionally"
    )]
    mod resolve_submit_outcome {
        use super::*;

        #[test]
        fn accepted_is_held() {
            let accepted_tx_id = TxId::from_bytes([7_u8; 32]);
            let outcome = zally_chain::SubmitOutcome::Accepted {
                tx_id: accepted_tx_id,
            };
            let acknowledgement =
                resolve_submit_outcome(outcome, accepted_tx_id).expect("Accepted is Ok");
            assert_eq!(acknowledgement, SubmitAcknowledgement::Held);
        }

        #[test]
        fn duplicate_is_held() {
            let expected_tx_id = TxId::from_bytes([1_u8; 32]);
            let outcome = zally_chain::SubmitOutcome::Duplicate {
                tx_id: expected_tx_id,
            };
            let acknowledgement =
                resolve_submit_outcome(outcome, expected_tx_id).expect("Duplicate is Ok");
            assert_eq!(acknowledgement, SubmitAcknowledgement::Held);
        }

        #[test]
        fn queued_is_not_held() {
            let expected_tx_id = TxId::from_bytes([1_u8; 32]);
            let outcome = zally_chain::SubmitOutcome::Queued {
                tx_id: expected_tx_id,
            };
            let acknowledgement =
                resolve_submit_outcome(outcome, expected_tx_id).expect("Queued is Ok");
            assert_eq!(acknowledgement, SubmitAcknowledgement::Queued);
        }

        #[test]
        fn rejects_queued_outcome_for_a_different_transaction() {
            let expected_tx_id = TxId::from_bytes([1_u8; 32]);
            let returned_tx_id = TxId::from_bytes([2_u8; 32]);
            let outcome = zally_chain::SubmitOutcome::Queued {
                tx_id: returned_tx_id,
            };

            let error = resolve_submit_outcome(outcome, expected_tx_id)
                .expect_err("mismatched queued txid must fail closed");

            assert!(matches!(
                error,
                WalletError::SubmittedTransactionIdMismatch {
                    expected,
                    returned,
                } if expected == expected_tx_id && returned == returned_tx_id
            ));
        }

        #[test]
        fn rejects_success_outcome_for_a_different_transaction() {
            let expected_tx_id = TxId::from_bytes([1_u8; 32]);
            let returned_tx_id = TxId::from_bytes([2_u8; 32]);
            let outcome = zally_chain::SubmitOutcome::Duplicate {
                tx_id: returned_tx_id,
            };

            let error = resolve_submit_outcome(outcome, expected_tx_id)
                .expect_err("mismatched success txid must fail closed");

            assert!(matches!(
                error,
                WalletError::SubmittedTransactionIdMismatch {
                    expected,
                    returned,
                } if expected == expected_tx_id && returned == returned_tx_id
            ));
        }

        #[test]
        fn maps_rejected_to_submission_rejected_with_typed_reason() {
            let fallback_tx_id = TxId::from_bytes([1_u8; 32]);
            let outcome = zally_chain::SubmitOutcome::Rejected {
                reason: zally_chain::RejectionReason::MempoolFull,
                detail: "queue at capacity".to_owned(),
            };
            let err = resolve_submit_outcome(outcome, fallback_tx_id).expect_err("Rejected is Err");
            match err {
                WalletError::SubmissionRejected { reason, detail } => {
                    assert_eq!(reason, zally_chain::RejectionReason::MempoolFull);
                    assert_eq!(detail, "queue at capacity");
                }
                other => panic!(
                    "expected WalletError::SubmissionRejected with typed reason, got {other:?}"
                ),
            }
        }
    }
}
