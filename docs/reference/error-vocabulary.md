# Error Vocabulary

Zally public errors are typed, posture-classified, and part of the public API. New variants must be added here in the same change that introduces them.

## Failure Posture

Every chain-source and wallet error exposes a `posture()` method returning a [`FailurePosture`](../../crates/zally-core/src/failure_posture.rs) value drawn from this four-class taxonomy. See [ADR-0002](../adrs/0002-source-failure-posture.md) for the architectural contract.

| Posture | Meaning | Wallet behaviour |
|---------|---------|------------------|
| `retryable` | The same call with the same arguments may succeed later. | `with_retry` retries with backoff; `CircuitBreaker` counts consecutive failures and trips at threshold. |
| `restartable` | The pinned source boundary expired; the same call with the same arguments can never succeed. | `with_retry` re-invokes an operation that re-acquires the boundary; the breaker is left untouched. |
| `requires_operator` | An operator must repair configuration, storage, or runtime state. | Surface immediately; do not retry; leave the breaker untouched. |
| `not_retryable` | The caller must change input or state before retrying. | Surface immediately; do not retry; leave the breaker untouched. |

Only `retryable` moves the breaker's failure counter, and only a call that completed closes a half-open probe. A failure in any other class leaves the breaker exactly as it found it: it neither advances the counter, nor clears a streak, nor decides a probe.

## WalletError

| Variant | Posture | Meaning |
|---------|---------|---------|
| `Sealing` | Mirrors `SealingError` | Seed sealing or unsealing failed. |
| `Storage` | Mirrors `StorageError` | Wallet storage failed. |
| `KeyDerivation` | Mirrors `KeyDerivationError` | Key derivation failed. |
| `ViewingKey` | Mirrors `ViewingKeyError` | A viewing key could not be encoded or derived during `Wallet::export_ufvk` or `Wallet::export_uivk`. |
| `NoSealedSeed` | `not_retryable` | `Wallet::open` or `Wallet::open_or_create_account` had no sealed seed. |
| `AccountAlreadyExists` | `not_retryable` | `Wallet::create` found an existing account, or a UFVK wallet builder found storage that holds another account. The wallet never replaces or extends it. |
| `AccountNotFound` | `requires_operator` | No account in wallet storage matches the supplied identifier or seed. |
| `AccountKindMismatch` | `requires_operator` | The storage's account holds its keys another way than the builder expects: a UFVK builder found the account derived from a seed, or a seeded builder found the account imported from its UFVK. `stored` and `requested` are `AccountKind` values. Open the storage with the matching builder. |
| `SpendingKeyUnavailable` | `not_retryable` | A seed-free UFVK wallet was asked for a call that needs the spending key; `operation` names it. Nothing was submitted, no idempotency key was bound, and no inputs were selected or released. Spend through `propose_pczt`, an external signer, and `extract_and_submit_pczt` instead (PCZT-11). |
| `NetworkMismatch` | `requires_operator` | Two configured boundaries disagree on network. |
| `ChainSource(ChainSourceError)` | Mirrors `ChainSourceError` | A chain-read operation failed. |
| `Submitter(SubmitterError)` | Mirrors `SubmitterError` | Transaction broadcast failed. |
| `MemoOnTransparentRecipient` | `not_retryable` | ZIP-302 forbids memos on transparent recipients, including a Unified Address whose only receiver is transparent. |
| `ShieldedInputsOnTexRecipient` | `not_retryable` | ZIP-320 requires transparent-only inputs for TEX. |
| `InsufficientBalance` | `not_retryable` | The wallet lacks spendable funds for a reservation or a send, including a proposal librustzcash rejected for insufficient funds. |
| `PaymentRequestParseFailed` | `not_retryable` | ZIP-321 URI parsing failed. The reason does not repeat the URI text. |
| `PaymentRequestRejected` | `not_retryable` | A payment request cannot be paid as given in one transaction, so `Wallet::propose_payment_request`, `Wallet::send_payment_request`, `PaymentRequest::from_payments`, or `PaymentRequest::from_uri` refused it before any IO. The two constructors refuse only an empty request and recipients on another network or of another kind. `payment_index` names the offending payment, or is `None` when the whole request is at fault; `kind` is the `PaymentRequestRejectionKind`. |
| `ShieldedSweepRejected` | `not_retryable` | `Wallet::propose_shielded_sweep` or `Wallet::send_shielded_sweep` refused the sweep's recipient or memo before any IO; `kind` is the `ShieldedSweepRejectionKind`. |
| `ProposalRejected` | Follows `ProposalRejectionKind` | The proposal or its transaction could not be built; `kind` says why. |
| `SubmissionRejected` | `not_retryable` | The node rejected the submitted transaction. The send's idempotency key stays bound to it, so a retry with the same key returns it, until the pending-broadcast verdict records it as unmineable (CORE-5). |
| `TransactionUnmineable` | `not_retryable` | A PCZT can never be mined, so it was refused before signing, proving, or extraction and its inputs were released; `reason` is the `UnmineableReason`. Recreate it; signing it again cannot repair it. The verdict assumes the wallet is the PCZT's sole broadcaster. |
| `SubmittedTransactionIdMismatch` | `requires_operator` | A success-kind submitter response returned a transaction ID different from the submitted transaction bytes. |
| `Pczt` | Mirrors `PcztError` | A PCZT role failed. |
| `PaymentDisclosureExport` | Mirrors `PaymentDisclosureExportError` | A retained PCZT could not produce the requested disclosure profile. |
| `PaymentDisclosureSourceMissing` | `not_retryable` | No finalized PCZT was retained for the transaction. |
| `CircuitBroken` | `retryable` | The wallet IO circuit breaker is open. |
| `ChainSourceHalted` | `retryable` | The sync driver found the chain source stopped following the chain, so new spends are refused; retry once the driver reports the source recovered. |
| `SourceReorgWindowTooShallow` | `requires_operator` | The last read of the chain source's reorg window, by a sync or the sync driver, was below `WalletOptions::minimum_source_reorg_window_blocks`, so new spends are refused and no pending broadcast is judged unmineable; raise the source's window (Zinder `reorg_window_blocks`) or lower the minimum. |
| `SourceReorgWindowUnverified` | `retryable` | The sync driver requires a minimum chain source reorg window and has not yet read the source's window, so new spends are refused; retry once it has, normally right after the driver starts. |
| `PendingBroadcastUnsettled` | `retryable` | A retried send's idempotency key names a transaction the next block can no longer include, and the pending-broadcast verdict has not settled it. Do not pay again under another key; retry the same key after `PendingBroadcastUnmineable` (the key then builds a replacement) or `TransactionConfirmed`. |
| `BroadcastUnconfirmed` | `retryable` | The node kept a submitted transaction queued for verification for `WalletOptions::queued_broadcast_confirmation_ms` after its first queued answer and never answered accepted or duplicate, so nothing shows it reached the mempool; a node drops a transaction that fails verification without another answer. The send's idempotency key stays bound to it: retry the same key, which submits the same bytes again, and never pay again under another key. `PendingBroadcastUnmineable` frees the key once the transaction can no longer be mined. |
| `TransparentUtxoRefreshIncomplete` | Inherits its `source` | A `Wallet::refresh_transparent_utxos` walk stopped before it refreshed every transparent receiver, either on a failure that allows no retry or once its retry policy ran out of attempts. It counts the receivers refreshed and the attempts spent; the refreshed receivers keep their reconciled UTXOs. |
| `TransactionHistoryCursorStale` | `restartable` | A transaction-history cursor is pinned to a block that a reorg or rebuild replaced, or that the wallet is no longer fully scanned through. List again from the first page. |
| `TransactionHistoryCursorScopeMismatch` | `not_retryable` | A transaction-history cursor was issued for another account or network. |
| `TransactionHistoryCursorInvalid` | `not_retryable` | `TransactionHistoryCursor::from_bytes` received bytes that are not a cursor this release encodes. |
| `SyncDriverFailed` | Carries `FailurePosture` | The sync driver failed outside a wallet operation. Cancellation surfaces `Retryable`; panic surfaces `RequiresOperator`. |
| `ShieldedReceiveNotFound` | `not_retryable` | The account received no note in the receive's pool at its output index of the transaction, mined at its height. Pass a receive the account's `Wallet::list_shielded_receives` returns. |
| `ShieldedReceiveBlockDiverged` | `restartable` | `Wallet::sync_shielded_receive_memo` found the transaction outside the block the wallet recorded for the receive, or the wallet's block at that height changed during the lookup. Nothing was stored. Sync, list the receives again, and retry. |
| `MempoolTransactionUnverified` | `requires_operator` | A transaction the mempool source served failed verification before trial decryption, so `Wallet::observe_pending_receives` ended; `defect` is the [`MempoolTransactionDefect`](#mempooltransactiondefect). The source served bytes its node could not have accepted under that ID and network. Observing again reads the same transaction until it leaves the mempool. A valid transaction from a network upgrade later than this version supports also produces this error. See [network upgrade support](../../README.md#network-upgrade-support). |
| `BlockingTaskFailed` | `requires_operator` | Work the wallet ran on a blocking thread, such as trial decryption of mempool transactions, panicked or was cancelled. A panic indicates a Zally bug or an upstream invariant violation, and retrying repeats it. |

## ChainSourceError

| Variant | Posture | Meaning |
|---------|---------|---------|
| `Unavailable` | `retryable` | Generic source-agnostic transient backend stall (used by mocks and future non-zinder sources). |
| `BlockHeightBelowFloor` | `not_retryable` | Requested height is below the source's earliest available block. |
| `BlockHeightAboveVisibleTip` | `not_retryable` | Requested height is above the epoch's visible tip; acquire a new `ChainEpoch`. |
| `NetworkMismatch` | `requires_operator` | The source serves a different network than the caller asked for. |
| `CapabilitiesUnavailable` | `requires_operator` | The endpoint does not advertise every capability the read needs (a Zinder 0.x server lacks several of the names Zinder 1.0 uses): native sync needs the full sync set, and a proven tree state needs history proofs, tree states, and visible-tip pins. Mempool reads require the corresponding snapshot or event capability. |
| `ContractRevisionUnsupported` | `requires_operator` | The endpoint contract revision is older than the linked `zinder-client` requires (revision 1 for `zinder-client` 1.0.0-beta.1). A Zinder 0.x server reports a higher revision, so it fails with `CapabilitiesUnavailable` instead. |
| `ChainEpochPinUnavailable` | `restartable` | The pinned epoch expired; restart the wallet sync against a fresh epoch. |
| `ChainEventCursorExpired` | `restartable` | Reconcile the wallet against a fresh epoch, then subscribe from the earliest retained event. |
| `ChainEventCursorInvalid` | `not_retryable` | The source did not issue the resume cursor, for example because the Zinder store was rebuilt or a 0.x server issued it; discard it and subscribe from the earliest retained event. |
| `MempoolCursorExpired` | `restartable` | The source no longer retains the mempool snapshot page cursor or mempool-event cursor; discard the walk and the event cursor and read a fresh mempool snapshot. |
| `MempoolCursorInvalid` | `not_retryable` | The source did not issue the mempool cursor; discard it and read a fresh mempool snapshot. |
| `TransactionAbsenceUnprovable` | `requires_operator` | The source missed a transaction but cannot prove it absent, because its history starts after genesis (`first_available_height`) or its server predates typed absence answers. The transaction stays unjudged; point the wallet at a source that retains complete history. |
| `MalformedCompactBlock` | `requires_operator` | The source returned bytes that did not decode; investigate the upstream version. |
| `CompactBlockStreamOrder` | `requires_operator` | A compact-block range was incomplete, duplicated, or out of order. |
| `TreeStateAnchorHeightMismatch` | `requires_operator` | A tree-state artifact did not match the exact requested anchor height. |
| `ScanRangeTooLarge` | `not_retryable` | The SDK could not buffer this authenticated range. The wallet retries a shorter prefix under the same pin. Direct callers must shorten the range. If a single block exceeds the limit, stop the scan. |
| `HistoryAnchorNotAbove` | `not_retryable` | The requested height reached the trusted block. Use a checkpoint strictly above the birthday or the last block of a queued scan. A fixed checkpoint cannot prove the live tip. |
| `HistoryAnchorUnavailable` | `not_retryable` | The source does not serve the trusted history anchor: the anchor is wrong, the source follows another chain, or it has not reached the anchor height. Check the anchor against a source you trust. If this source is still below the anchor height, retry after it passes it. |
| `MalformedSubtreeRootPage` | `requires_operator` | A subtree-root page exceeded its requested count or violated index or height ordering. |
| `MalformedTransparentUtxoSet` | `requires_operator` | A UTXO set contained a future-height output, duplicate outpoint, or receiver mismatch. |
| `MalformedMempoolSnapshot` | `requires_operator` | The endpoint rejected a malformed snapshot response, or a page carried more transactions than requested, changed its event start within one walk, returned an empty or unchanged continuation cursor, continued without transactions, or named a source tip other than its epoch's visible tip. |
| `BlockingTaskFailed` | `retryable` | A `spawn_blocking` task panicked or was cancelled. |
| `ShieldedPoolUnsupported` | `requires_operator` | The requested shielded pool has no subtree-root query path on this chain source. |
| `Indexer(IndexerError)` | Mirrors `IndexerError::retry_policy` | Lossless pass-through of a `zinder-client` error. A history proof or tree state that fails verification (`HistoryVerificationFailed`, `TreeStateVerificationFailed`) is `requires_operator`. |
| `OperationUnsupported` | `requires_operator` | The source does not implement the named `ChainSource` method, such as `mined_transaction`; use a source that does. |
| `TransactionBytesUnavailable` | `requires_operator` | The source holds the transaction in a canonical block but keeps no bytes for it. A Zinder deployment keeps them only when its ingest `raw_blob_policy` retains transactions. |
| `MalformedTransaction` | `requires_operator` | The source served bytes that are not exactly the requested transaction; `source` is the `TransactionParseError`. A valid transaction from a network upgrade later than this version supports also produces this error. See [network upgrade support](../../README.md#network-upgrade-support). |

## SubmitterError

| Variant | Posture | Meaning |
|---------|---------|---------|
| `Unavailable` | `retryable` | Generic source-agnostic transient broadcast unavailability. |
| `RequestRejected` | `not_retryable` | The submitter rejected request metadata or bytes before broadcast. |
| `NetworkMismatch` | `requires_operator` | Submitter network disagrees with the transaction network. |
| `CapabilitiesUnavailable` | `requires_operator` | The endpoint does not advertise transaction broadcast support. |
| `UnsupportedResponse` | `requires_operator` | The submitter returned an unknown response variant. |
| `BlockingTaskFailed` | `retryable` | A `spawn_blocking` task panicked or was cancelled. |
| `Indexer(IndexerError)` | Mirrors `IndexerError::retry_policy` | Lossless pass-through of a `zinder-client` broadcast error. |

## TransactionParseError

| Variant | Posture | Meaning |
|---------|---------|---------|
| `Read` | `not_retryable` | Serialized transaction bytes could not be decoded. |
| `TrailingBytes` | `not_retryable` | Bytes follow a complete transaction. |
| `TransactionIdMismatch` | `not_retryable` | The bytes encode a transaction other than the expected one. |

## UnmineableReason

Returned by `TransactionHeader::check_mineable` and carried by `WalletError::TransactionUnmineable`. Every reason means the same thing to the caller: recreate the transaction from a new proposal. When `Wallet::sync` reaches the same verdict for a pending broadcast, it reports `WalletEvent::PendingBroadcastUnmineable` instead of an error, and the broadcast's idempotency key then builds the replacement.

| Reason | Meaning |
|--------|---------|
| `Expired` | The next block is above the transaction's expiry height. |
| `ConsensusBranchMismatch` | The transaction commits to a consensus branch the chain has left, for example NU6.3 once NU7 is active. |
| `VersionNotAccepted` | The next block's consensus branch rejects the transaction version, such as v4 once NU7 is active (ZIP 2003). |

## MempoolTransactionDefect

Carried by `WalletError::MempoolTransactionUnverified`. No variant carries transaction bytes.

| Defect | Meaning |
|--------|---------|
| `Unparseable` | The bytes do not parse as a transaction under the consensus rules for the height after `observed_at_height`. |
| `TrailingBytes` | Bytes follow the serialized transaction; `trailing_byte_count` says how many. |
| `TransactionIdMismatch` | The bytes commit to `parsed_tx_id`, not the ID the source reported. |
| `ObservedHeightOutOfRange` | The source reported an `observed_at_height` no block can follow, so no consensus rules apply to the transaction. |
| `NoteAmountOutOfRange` | A note decrypted for the account is worth more than the money supply. |

## StorageError

| Variant | Posture | Meaning |
|---------|---------|---------|
| `NotOpened` | `not_retryable` | Storage was used before `open_or_create`. |
| `MigrationFailed` | `requires_operator` | SQLite schema migration failed. |
| `OperationUnsupported` | `requires_operator` | The storage backend does not implement the named `WalletStorage` method, such as `get_account_ufvk`; use a backend that does. |
| `DatabaseLocked` | `requires_operator` | Another storage handle, in this process or another, holds the wallet database open for writing; a database admits one writer (CORE-7). Stop the other writer, or share one handle by cloning it. |
| `SqliteFailed` | Carries `is_retryable` | SQLite returned an implementation error. |
| `AccountNotFound` | `not_retryable` | The requested account was absent from storage. |
| `AccountAlreadyExists` | `not_retryable` | The wallet already has its single supported account, including when a different account would replace it. |
| `AccountKindMismatch` | `requires_operator` | The stored account was created another way than the call requests: from a seed when a UFVK was supplied, or from a UFVK when a seed was supplied. |
| `NetworkMismatch` | `requires_operator` | A UFVK passed to storage encodes for another network than the storage's. |
| `BlockingTaskFailed` | `retryable` | A blocking storage task was cancelled or panicked. |
| `KeyDerivationFailed` | `not_retryable` | Deterministic key derivation failed inside storage, including for a UFVK with no ZIP-316 Revision 0 encoding, from which the account identity derives. |
| `ProverUnavailable` | `requires_operator` | Sapling proving parameters are missing from the configured paths or the platform-default location. |
| `IdempotencyKeyConflict` | `not_retryable` | A send idempotency key already maps to a different transaction that can still be mined. A key whose transaction was recorded as unmineable is rebound instead. |
| `FinalizedPcztConflict` | `not_retryable` | A transaction ID is already bound to different finalized PCZT bytes. |
| `PcztLockOwnerMissing` | `not_retryable` | A PCZT supplied for abandonment was not created by this Zally storage and lacks its owner-scoped recovery token. |
| `PcztLockOwnerMalformed` | `not_retryable` | A PCZT carries a Zally lock-owner field that is not exactly 32 bytes. |
| `ScanArtifactInvalid` | `not_retryable` | The scan inputs are malformed or the blocks are out of sequence. Inspect `field` before retrying. |
| `ScanStateMismatch` | `requires_operator` | The scan disagrees with the recorded predecessor, the proven block, a pool root, or a frontier's tree size. The range stays queued. Check the source and trusted anchor. If a reorg replaced the recorded predecessor, follow [verified birthday recovery](../runbooks/live-test-setup.md#verified-tree-states). |
| `ScanToStateUnsupported` | `requires_operator` | The store cannot complete a checked birthday. Use SQLite or implement `CheckedBirthdayStorage` and `WalletStorage::scan_blocks_to_state`. |
| `VerifiedBirthdayPending` | `requires_operator` | Call `wallet.scan_pending_birthday(&birthday_chain).await?` using an independently trusted anchor above the birthday before syncing, scanning the queue, refreshing transparent UTXOs, or rewinding. Reopening the wallet preserves this requirement. |
| `ChainReorgDetected` | `retryable` | The source block history diverged from persisted wallet state and needs rollback. |
| `TransparentOutputNotRecognized` | `not_retryable` | A chain source returned a transparent output script Zally cannot map. |
| `TransparentOutputValueOutOfRange` | `not_retryable` | A chain source returned a transparent output value outside the zatoshis range. |
| `TransparentGapLimitReached` | `not_retryable` | The wallet has no transparent address left to use within the gap limit. `scope` names the exhausted `TransparentGapLimit` field: `external` for `derive_next_address_with_transparent`, `ephemeral` for a TEX payment. A payment is settled at 100 confirmations. The same call works only after a payment settles at an address issued after the last settled one. A payment to an older address does not help. To avoid the wait, issue shielded addresses or raise that limit. |
| `ProposalRejected` | Follows `ProposalRejectionKind` | librustzcash or Zally refused to build a proposal or transaction; `kind` says why. |
| `ProposalBuildFailed` | Carries `FailurePosture` | Zally could not finish a proposal artifact librustzcash built, such as serializing a PCZT. |
| `ShieldedPoolUnsupported` | `requires_operator` | The requested shielded pool has no subtree-root write path in this storage backend. |
| `ShieldedReceiveNotFound` | `not_retryable` | No note the account received matches the requested pool, output index, and mined height of the transaction. |
| `ShieldedReceiveBlockDiverged` | `restartable` | The block the wallet holds at the receive's height is not the block the caller confirmed holds the transaction, or the wallet holds none there. Nothing was written. |
| `ShieldedReceiveNetworkMismatch` | `not_retryable` | The storage request names a note on another network. Use a note listed by this wallet. |
| `ShieldedReceiveTransactionMismatch` | `requires_operator` | The bytes given for a receive are not exactly its transaction, or the transaction gives the account no note at the receive's output. The receive's memo stays unretrieved. |
| `TransactionHistoryAnchorReorganized` | `restartable` | A continued transaction-history listing is pinned to a block the wallet no longer holds at that height, or is no longer fully scanned through. |
| `TransactionHistoryNetworkMismatch` | `not_retryable` | The position came from a different network. Use a position issued by this wallet. |

## ViewingKeyError

Returned by `Ufvk` and `Uivk` construction, decoding, and derivation. No variant carries key text.

| Variant | Posture | Meaning |
|---------|---------|---------|
| `Malformed` | `not_retryable` | The string is not a valid ZIP-316 viewing key of the requested kind, including a UIVK passed to `Ufvk::decode` or a UFVK passed to `Uivk::decode`. |
| `NetworkMismatch` | `not_retryable` | The string encodes a viewing key for a network other than the requested one. |
| `NotRepresentable` | `not_retryable` | The key has no ZIP-316 encoding at Revision 0 or Revision 2. |

## ProposalRejectionKind

Carried by `WalletError::ProposalRejected` and `StorageError::ProposalRejected`. Kinds are matched from the typed librustzcash error variants, never from error text; an unrecognized upstream variant is `Other`. Zally makes two checks itself. It returns `SaplingDepositForbidden` because librustzcash proposes a Sapling deposit and refuses it only when it builds the transaction. It returns `RecipientAddressUnsupported` for a post-quantum recipient that librustzcash would pay with a version 7 transaction.

| Kind | Posture | Meaning |
|------|---------|---------|
| `InsufficientFunds` | `not_retryable` | The spendable balance does not cover the payment and its fee. The wallet reports it as `WalletError::InsufficientBalance`. |
| `InputsLocked` | `retryable` | A concurrent proposal or PCZT locked a selected input first; a retry selects around it. |
| `TransactionTooLarge` | `not_retryable` | The transaction would exceed 320,000 bytes, the size nodes relay by default (ZIP 273); send less or consolidate notes. |
| `ExpiryConflictsWithCanonicalCrossing` | `not_retryable` | A target expiry height was supplied for a ZIP 318 canonical crossing, whose expiry comes from the ZIP 318 rolling window; retry without one. |
| `RecipientAddressExpired` | `not_retryable` | A ZIP 316 Revision 2 recipient address has expired; ask for a current one. Also returned when the address only expires before the transaction would; an earlier target expiry height passes, but choosing it to fit the address reveals the address's expiry on chain (ZIP 316), so prefer a longer-lived address. |
| `OrchardRecipientNeedsIronwood` | `not_retryable` | After NU6.3, an Orchard-receiver payment can only be delivered through the Ironwood pool, which a transaction of the requested version cannot carry. |
| `SelectionContractViolated` | `requires_operator` | librustzcash reported a broken internal contract while selecting inputs or building a step, such as a selected note it was asked to exclude or an Orchard-pool payment after Ironwood activation. |
| `ShieldedLimitExceeded` | `not_retryable` | Once NU7 is active, a transaction of the proposal would carry more shielded components than ZIP 218 allows in one block, so no block could include it. `limit` names the bound (`ShieldedBlockLimit`: Orchard actions, Ironwood actions, Sapling spends and outputs, or all shielded pools together) and `component_count` the padded count. Send a smaller amount, or consolidate notes first. |
| `SaplingDepositForbidden` | `not_retryable` | Once NU8 is active, the transaction would add value to the Sapling pool, which ZIP 219 forbids. Fund the payment from Sapling notes with `with_source_pool`, or ask the recipient for a unified address with an Orchard receiver. Shield transparent funds into Ironwood. |
| `RecipientAddressUnsupported` | `not_retryable` | The recipient's unified address has no receiver Zally can pay, such as an address whose only receiver is post-quantum. Ask the recipient for an address with an Orchard receiver. |
| `HoldsOutstanding` | `not_retryable` | A shielded sweep was refused because active dispense holds reserve `reserved_zat` of the account, and the sweep would spend that value. Release or finalize the holds, then sweep. |
| `QuoteChanged` | `not_retryable` | A shielded sweep would no longer pay the approved amount and fee, because the wallet's notes changed after the quote. `total_zat` and `fee_zat` carry what the sweep pays now. The input locks are released and nothing is recorded. Have the new amount approved, then send it. |
| `Other` | `not_retryable` | Any other rejection; the reason carries the detail. |

## PaymentRequestRejectionKind

Carried by `WalletError::PaymentRequestRejected`. Every kind is `not_retryable`: the same request fails the same way, so the caller must change it.

| Kind | Meaning |
|------|---------|
| `NoPayments` | The request carries no payments. |
| `TotalOverflow` | The payment amounts add up to more than `MAX_MONEY` (21,000,000 ZEC). |
| `ZeroAmount` | A payment's amount is zero. |
| `RecipientNetworkMismatch` | A recipient is tagged with, or encoded for, another network than the request's. |
| `RecipientMalformed` | A recipient's encoded address does not decode, or decodes as another kind of address than its `PaymentRecipient` variant names. |
| `MemoOnTransparentRecipient` | A payment carries a non-empty memo for a recipient that can only be paid transparently (ZIP-302), including a Unified Address whose only receiver is transparent. |
| `TexRecipient` | A recipient is a ZIP 320 TEX address, which is paid from a second transaction. A request is paid by one transaction, so pay the TEX address with `Wallet::send_payment`. |

## ShieldedSweepRejectionKind

Carried by `WalletError::ShieldedSweepRejected`. Every kind is `not_retryable`: the same sweep fails the same way, so the caller must change it.

| Kind | Meaning |
|------|---------|
| `RecipientNetworkMismatch` | The recipient is tagged with, or encoded for, another network than the wallet's. |
| `RecipientMalformed` | The recipient's encoded address does not decode, or decodes as another kind of address than its `PaymentRecipient` variant names. |
| `MemoOnTransparentRecipient` | The sweep carries a non-empty memo for a recipient that can only be paid transparently (ZIP-302), including a Unified Address whose only receiver is transparent. |
| `TexRecipient` | The recipient is a ZIP 320 TEX address, which is paid from a second transaction. A sweep is paid by one transaction. |

## PcztError

| Variant | Posture | Meaning |
|---------|---------|---------|
| `ParseFailed` | `not_retryable` | PCZT bytes could not be parsed. |
| `SerializeFailed` | `not_retryable` | PCZT or transaction bytes could not be serialized. |
| `NetworkMismatch` | `requires_operator` | A PCZT's network did not match the configured role network. |
| `NoMatchingKeys` | `not_retryable` | The supplied seed could not authorize any PCZT spend. |
| `SaplingProofGenerationKeyMissing` | `not_retryable` | The Sapling bundle lacks a proof. Its note material, witnesses, and supplied keys passed verification. Rebuilding it needs the proof-generation key of every spend, including spends with proofs. Supply the key for `spend_index` through an Updater or use a prover that controls the spend. |
| `NotFinalized` | `requires_operator` | Extraction found a PCZT that still lacked required authorizations or proofs. |
| `CombineConflict` | `not_retryable` | Combining multiple PCZTs found incompatible contents. |
| `UpstreamFailed` | Carries `is_retryable` | The upstream `pczt` role rejected the operation. |
| `ProverUnavailable` | `requires_operator` | The required Sapling parameters could not be loaded. Check both configured files, or the platform-default directory if no paths were supplied. Wallet proving keeps the inputs reserved. |
| `SaplingSpendAlreadyProven` | `requires_operator` | A signer copy was requested for a PCZT whose unsigned Sapling spend already has a proof; `spend_index` names the first such spend. Export the copy before proving. |

## PaymentDisclosureExportError

| Variant | Posture | Meaning |
|---------|---------|---------|
| `NetworkMismatch` | `requires_operator` | Recipient and retained PCZT networks disagree. |
| `RecipientUnsupported` | `not_retryable` | The recipient lacks the receiver required by the selected profile: Sapling for Draft1 or Orchard for the Zally Ironwood extension. |
| `ProfileUnsupported` | `not_retryable` | This build does not implement the requested disclosure profile. |
| `PcztMalformed` | `requires_operator` | Retained finalized PCZT bytes cannot be parsed. |
| `PcztSectionMalformed` | `requires_operator` | One retained PCZT protocol section cannot be parsed. |
| `TransparentInputsUnsupported` | `not_retryable` | Draft1 does not support transparent spend authority. |
| `SaplingActionsUnsupported` | `not_retryable` | The Zally Ironwood extension does not support Sapling sections. |
| `OrchardActionsUnsupported` | `not_retryable` | Draft1 does not support Orchard actions. |
| `IronwoodActionsUnsupported` | `not_retryable` | Draft1 does not support Ironwood actions. |
| `IronwoodSpendInvalid` | `requires_operator` | A retained Ironwood spend fails its nullifier or randomized-key consistency check. |
| `IronwoodSpendIncomplete` | `requires_operator` | A retained Ironwood spend lacks its action randomizer or another required field. |
| `IronwoodActionIndexOutOfRange` | `not_retryable` | An Ironwood action index exceeds the extension's `u32` range. |
| `IronwoodSpendsMissing` | `not_retryable` | The transaction proves no real Ironwood spend authority. |
| `IronwoodOutputNotFound` | `not_retryable` | No Ironwood output matches the requested recipient and amount. |
| `IronwoodOutputAmbiguous` | `not_retryable` | More than one Ironwood output matches the requested recipient and amount. |
| `IronwoodOutputOckMissing` | `requires_operator` | The selected Ironwood output has no retained or derivable outgoing cipher key. |
| `SaplingSpendInvalid` | `requires_operator` | A retained Sapling spend fails its nullifier consistency check. |
| `SaplingSpendIncomplete` | `requires_operator` | A retained Sapling spend lacks proving material. |
| `SaplingSpendIndexOutOfRange` | `not_retryable` | A Sapling spend index exceeds the Draft1 range. |
| `SaplingSpendsMissing` | `not_retryable` | The transaction proves no Sapling spend authority. |
| `SaplingOutputNotFound` | `not_retryable` | No Sapling output matches the requested recipient and amount. |
| `SaplingOutputAmbiguous` | `not_retryable` | More than one Sapling output matches the requested recipient and amount. |
| `SaplingOutputOckMissing` | `requires_operator` | The selected output has no retained outgoing cipher key. |
| `SaplingOutputIndexOutOfRange` | `not_retryable` | A Sapling output index exceeds the Draft1 range. |
| `KeyDerivationFailed` | `requires_operator` | ZIP-32 key derivation failed. |
| `ProverUnavailable` | `requires_operator` | Sapling proving parameters are unavailable. |
| `Codec` | `not_retryable` | The portable codec rejected the selected profile's production plan. |
| `Production` | Mirrors `PaymentDisclosureProductionError` | Profile-specific proof or signature production failed. |

## Portable Payment Disclosure Errors

`zcash-payment-disclosure` is Zally-independent and does not depend on `FailurePosture`. Its public
variant rustdoc records the equivalent posture used by Zally adapters.

| Error | Variants |
|-------|----------|
| `PaymentDisclosureCodecError` | `ProfileUnsupported`, `ProfileShapeMismatch`, `MessageTooLong`, `NoProvenInput`, `TransparentInputsUnsupported`, `AddressProofUnsupported`, `IndexNotIncreasing`, `Truncated`, `CompactSizeNonMinimal`, `SizeOutOfRange`, and `TrailingBytes`: all `not_retryable`. |
| `PaymentDisclosureProductionError` | `IronwoodSpendAuthorizingKeyMismatch`, `SpendAuthorizingKeyMismatch`, `SpendCircuitInvalid`, and `Codec`: `not_retryable`; `IronwoodSpendSignatureInvalid`, `RandomizedVerificationKeyMismatch`, and `SpendSignatureInvalid`: `requires_operator`. |
| `PaymentDisclosureVerificationError` | All malformed proof, transaction, Sapling index, Ironwood action index, authority, and output-recovery variants: `not_retryable`; `TransactionIdMismatch`: `requires_operator`. |
