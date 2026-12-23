# Public Interfaces

This document defines Zally's public vocabulary: types, functions, error variants, trait methods, config fields, env vars, file names, and directories.

## Naming rules

### Forbidden roots, anywhere in any identifier

These words carry no bounded context. If a name needs them to be intelligible, the boundary is not understood.

- `utils`, `helpers`, `common`, `shared`, `manager`, `handler`, `processor`
- `data`, `info`, `item`, `result`, `stuff`, `thing`, `tmp`, `value`, `payload`
- `obj`, `foo`, `bar`

As suffixes on type names: `*Service`, `*Server`, `*Api`, `*Manager`, `*Processor`, `*Helper`, `*Util`, `*Data`, `*Info`. Kept: `*Error` (standard trait extension), `*Source` (read seam, e.g., `ChainSource`), `*Storage` (write seam, e.g., `WalletStorage`).

### Required suffixes on numeric and lifecycle identifiers

Numeric identifiers carry their unit in the name.

- Duration: `_ms`, `_seconds`, `_minutes`, `_hours`, `_blocks`, `_height`. Never bare `timeout`, `delay`, `interval`.
- Money: `_zat` for integer zatoshis, `_zec` for decimal-string ZEC. Never bare `amount`.
- Booleans: `is_*`, `has_*`, `can_*`. Affirmative only. Never `is_not_ready`, never `disabled` (use `is_disabled` only if the call sites read negatively).
- Counts: `_count` suffix on integer counts. Never bare `total`.
- Bytes: `_bytes` suffix when the unit is bytes. Never bare `size`.

### Network-tagged everywhere

The most catastrophic class of wallet bug is signing a testnet transaction with mainnet keys (or vice versa). Make the bug unrepresentable.

- Every public type that names an address, key, balance, or transaction carries a `Network` value or is generic over a `NetworkSpec` parameter.
- A function that takes an address also takes or carries a network.
- Constructors fail closed on mismatch. `Wallet::open(seed, Network::Testnet)` opens a testnet wallet; calling its methods with a mainnet address is a typed error at compile time where possible, at runtime otherwise.

### Verbs from a single vocabulary

Zally pins one verb per operation.

| Verb | Meaning |
|---|---|
| `get_*` | reads a single authoritative record by key; returns the record or a typed error. Storage I/O is allowed; chain calls are not. |
| `list_*` | returns an ordered collection of existing records without advancing any state or performing a new chain call. |
| `find_*` | lookup that may return `None`. Both single-key and batch lookups (sparse maps) are `find_*`. |
| `compute_*` | pure deterministic calculation, no I/O. |
| `derive_*` | protocol-level derivation (cryptographic, ZIP-32 keys, ZIP-244 digests). |
| `resolve_*` | polymorphic dispatch returning one authoritative value. |
| `open_*` / `close_*` | wallet or driver lifecycle. |
| `create_*` | allocate or insert a new entity. |
| `record_*` | persist a fact derived from an external event (broadcast emitted, tip observed, receive seen). Idempotent on the natural key. |
| `clear_*` | remove rows from a write-through filter or cache table (does not delete user data). |
| `truncate_*` | roll persisted state back to a height, discarding rows above. |
| `update_*` | replace a tracked value in place (chain tip, retry policy). |
| `propose_*` | build a `Proposal` without signing (librustzcash vocabulary). |
| `prepare_*` | build, sign, and persist a transaction without broadcasting (intermediate step in the spend pipeline). |
| `prove_*` | create zero-knowledge proofs for a PCZT without applying signatures. |
| `sign_*` | apply signature material to a `Proposal` or `Pczt`. |
| `submit_*` | broadcast a signed transaction to the network. |
| `send_*` | high-level: propose + sign + submit in one call. |
| `shield_*` | move wallet-owned transparent funds into a shielded receiver. |
| `abandon_*` | terminate an incomplete artifact lifecycle and release its exact reservations. |
| `seal_*` / `unseal_*` | apply or remove at-rest encryption to seed material. |
| `observe_*` | subscribe to events (`WalletEvent` stream). |
| `sync_*` | catch up wallet state with chain. |
| `scan_*` | run the block scanner against a batch of compact blocks. |
| `export_*` | serialise material for external consumption (UFVK, PCZT). |
| `extract_*` | parse a serialised artifact (PCZT) back into a typed value. |

Forbidden verbs for domain operations: `handle_*`, `process_*`, `manage_*`, `do_*`, `perform_*`, `execute_*`, `lookup_*` (use `find_*`), `fetch_*` (use `get_*` or `find_*`).

### No temporal or implementation drift

A name must survive a change of its implementation.

- Banned patterns: `new_x`, `x2`, `legacy_x`, `x_old`, `x_final`, `x_real`, `x_actual`, `x_improved`.
- Banned implementation leaks at the trait surface: a trait named after a backend (`SqliteStorage`, `ZinderChain`) ties the abstraction to one implementation. The trait is `WalletStorage` with `Sqlite` as one impl in `zally-storage`; the trait is `ChainSource` with `ZinderChainSource` as one impl in `zally-chain`. Implementation types are free to name the backend (`Sqlite`, `Zinder`) since they describe a single concrete backend, but the trait never does.
- Protocol names are domain, not implementation, and stay: `pczt`, `frost`, `zip32`, `zip316`, `zip321`, `zip317`, `zip320`, `tex`. These appear verbatim in identifiers.

## Type conventions

### Domain types

| Type | Crate | Role |
|---|---|---|
| `Network` | `zally-core` | Enum: `Mainnet`, `Testnet`, `Regtest`. Every public type carrying chain state is tagged. |
| `Zatoshis` | `zally-core` | `u64` non-negative newtype for transaction amounts. Never bare `u64`. |
| `BlockHeight` | `zally-core` | `u32` newtype. Never bare `u32` for height. |
| `BranchId` | `zally-core` | ZIP-200 branch identifier; required at transaction construction time. |
| `TxId` | `zally-core` | Non-malleable txid per ZIP-244. Never bare `[u8; 32]`. Text boundaries (`Display`, `Debug`, `FromStr`, `to_rpc_hex`, `from_rpc_hex`) use RPC byte order; `from_bytes` / `as_bytes` use internal byte order. See [ADR-0004](../adrs/0004-rpc-byte-order-hex-conversion.md). |
| `BlockHash` | `zally-core` | Canonical Zcash block hash. Never bare `[u8; 32]`. Same byte-order discipline as `TxId`. See [ADR-0004](../adrs/0004-rpc-byte-order-hex-conversion.md). |
| `FromRpcHexError` | `zally-core` | Shared error returned when parsing `TxId` or `BlockHash` from RPC byte order hex. |
| `AccountId` | `zally-core` | Opaque identifier for an account within a wallet. |
| `ReceiverPurpose` | `zally-core` | Enum naming each receiver's role (`Mining`, `Donations`, `HotDispense`, `ColdReserve`, `Custom(String)`). |
| `IdempotencyKey` | `zally-core` | Caller-supplied identifier for send-idempotency. `AsRef<str>` newtype. |
| `HoldId` | `zally-core` | Wallet-issued opaque identifier for a `Hold`. UUID v4 by construction; safe to log. |
| `Memo` | `zally-core` | ZIP-302 memo wrapper. Refuses construction over 512 bytes. |
| `TransparentGapLimit` | `zally-core` | BIP-44 gap-limit policy (`external`, `internal`, `ephemeral`). Zally raises the external/ephemeral defaults above the upstream `GapLimits::default()` to avoid Sapling-diversifier-driven first-reservation failures on a randomly-seeded fresh wallet. Only a payment with 100 confirmations to an address issued after the last settled one frees room in its scope; until then issuance fails with `StorageError::TransparentGapLimitReached`. |
| `Wallet` | `zally-wallet` | The operator-facing handle. Async API. |
| `ShieldedReceiveMemo` | `zally-wallet` | The memo the wallet holds for a shielded receive: `NotRetrieved`, `Empty`, `Text`, or `Opaque` (SYNC-15). `Debug` names the variant only. |
| `AccountBalance` | `zally-wallet` | Per-pool balance snapshot anchored to the persisted visible tip; network-tagged with mature/immature transparent split. |
| `ExposedAddress` | `zally-wallet` | Previously-derived Unified Address in derivation order, with diversifier index and transparent-receiver flag. |
| `ShieldedReceiveRecord` | `zally-wallet` | One Sapling, Orchard, or Ironwood note an account received, spent or not, with its provenance flags and the optional `diversifier_index` of the external address it paid. |
| `PendingTransparentInputs` | `zally-wallet` | Snapshot of transparent outpoints locked by wallet-owned broadcasts not yet observed mined. |
| `PendingTransparentInput` | `zally-wallet` | Single outpoint spent by an unsettled broadcast, with `broadcast_tx_id`, `broadcast_at_ms`, `broadcast_at_height`, and `is_stale`. The same field names appear on the storage-side row; no rename across layers. |
| `Hold` | `zally-wallet` | Amount lock returned by `Wallet::reserve_for_dispense`. Carries the wallet-issued `HoldId`, the caller-supplied `request_id` and `idempotency_key`, `amount_zat`, `locked_notes_summary`, and `available_after_release_zat`. |
| `LockedNotesSummary` | `zally-wallet` | Count and total value of the shielded notes the wallet considered locked at reservation time. Informational; reservations enforce by amount, not by note identity. |
| `ReserveForDispensePlan` | `zally-wallet` | Inputs to `Wallet::reserve_for_dispense`: `account_id`, `amount_zat`, `request_id`, `idempotency_key`. |
| `PaymentRequest` | `zally-wallet` | Network-tagged ZIP-321 payment request, parsed from a URI with `from_uri` or built from typed `ParsedPayment` values with `from_payments`. |
| `Proposal` | `zally-wallet` | `Wallet::propose` reports the recipient amount (`total_zat`), recipient output count (`output_count`), fees across all steps (`fee_zat`), and the paying transaction's expiry (`expiry_height`). The totals exclude the intermediate TEX output. A later send selects notes again. |
| `PaymentRequestProposal` | `zally-wallet` | Preview of paying a `PaymentRequest` in one transaction: `network`, `payment_count`, `total_zat` (the sum of the payments), and `fee_zat`. Returned by `Wallet::propose_payment_request`. |
| `SendPaymentRequestPlan` | `zally-wallet` | Inputs to `Wallet::send_payment_request`: `account_id`, `idempotency`, `payment_request`, and `submitter`. Its `Debug` output shows the payment count, not the recipients or memos. |
| `PaymentRequestRejectionKind` | `zally-wallet` | Why a payment request cannot be paid as given in one transaction. Carried by `WalletError::PaymentRequestRejected`; see the [error vocabulary](../reference/error-vocabulary.md#paymentrequestrejectionkind). |
| `ShieldedSweepPlan` | `zally-wallet` | The account, source pool, recipient, and optional memo to quote. Debug output omits the address and memo. |
| `ShieldedSweepQuote` | `zally-wallet` | Contains the exact plan returned by `sweep()`, its network, the recipient amount in `total_zat()`, and the ZIP-317 fee in `fee_zat()`. Use `new` to restore a previously approved plan and amounts. |
| `SendShieldedSweepPlan` | `zally-wallet` | `SendShieldedSweepPlan::new(approved_quote, idempotency, submitter)` sends the payment described by the approved quote. |
| `ShieldedSweepRejectionKind` | `zally-wallet` | Why a sweep's recipient or memo cannot be used. Carried by `WalletError::ShieldedSweepRejected`; see the [error vocabulary](../reference/error-vocabulary.md#shieldedsweeprejectionkind). |
| `SignedPayload` | `zally-core` | Chain-neutral envelope returned by wallet-runtime signers and consumed by facilitators. `bytes` carry the opaque signed artifact, `format` names how to extract or broadcast it, and chain-specific amounts stay in the `Amount` decimal-string shape. |
| `SignedPayloadFormat` | `zally-core` | Wire discriminant for `SignedPayload::bytes`. Zcash x402 exact uses `pczt-v2-extractable`; older PCZT v1 integrations use `pczt-v1`. |
| `WalletOptions` | `zally-wallet` | Open-time wallet configuration; currently carries the age after which pending broadcast inputs are flagged stale. |
| `ExportPaymentDisclosurePlan` | `zally-wallet` | Network-tagged recipient, transaction, amount, message, and explicit ZIP-311 profile used by `Wallet::export_payment_disclosure`. |
| `PaymentDisclosure` | `zally-wallet` | Network-tagged wrapper around the portable, canonically encoded disclosure. Its `Debug` output omits messages, proofs, and outgoing cipher keys. |
| `OutPoint` | `zally-core` | Transparent transaction outpoint (`tx_id` + `output_index`). Zally-owned so the public surface composes only Zally domain types; inside `zally-storage` the upstream `zcash_transparent::bundle::OutPoint` is imported as `UpstreamOutPoint` to avoid the same-name collision. |
| `TransactionHistoryRequest` | `zally-wallet` | Input to `Wallet::list_transaction_history`: the first page or the page after a cursor, holding 1 to 500 entries. |
| `TransactionHistoryPage` | `zally-wallet` | One network-tagged page of an account's mined transactions, newest first, with `next_cursor`, `listed_through_height`, `fully_scanned_height`, and `settled_tip_height`. |
| `TransactionHistoryEntry` | `zally-wallet` | One mined transaction with its network, `tx_id`, `mined_height`, signed `delta_zat`, and `fee_zat` (`None` when unknown). Re-exported from `zally-storage`. |
| `TransactionHistoryCursor` | `zally-wallet` | Opaque, versioned position in one account's history, pinned to a scanned block. `to_bytes` and `from_bytes` carry it across restarts. See [ADR-0010](../adrs/0010-account-transaction-history.md). |
| `WalletStatus` | `zally-wallet` | Operator readiness snapshot derived from persisted wallet progress. |
| `SyncDriver` | `zally-wallet` | Caller-owned continuous sync loop over a `Wallet` and `ChainSource`. |
| `SyncSnapshot` | `zally-wallet` | Observable state emitted by a running `SyncDriver`. |
| `SyncObservation` | `zally-wallet` | The wallet's most recent verification of its committed chain state. Freshness comes from a checked scan or an initial recheck of the persisted tip, reported in `SyncSnapshot::last_observation`. |
| `WalletStorage` | `zally-storage` | Trait abstraction over librustzcash's `WalletRead` + `WalletWrite`. |
| `TransactionHistoryListing` | `zally-storage` | Rows, anchor, and watermarks returned by `WalletStorage::list_transaction_history`, with `TransactionHistoryEntry`, `TransactionHistoryAnchor`, `TransactionHistoryPosition`, and `TransactionHistoryContinuation`. |
| `ReceivedShieldedNoteId` | `zally-storage` | Identifies a received note by network, account, pool, transaction, output index, and mined height. |
| `ShieldedSweepRequest` | `zally-storage` | The wallet passes the network, account, source pool, checked recipient, and optional memo to storage for a quote or a send. |
| `CheckedBirthdayStorage` | `zally-storage` | Optional support for recording a pending verified birthday with an account and resuming it after a restart. |
| `PendingBroadcastTransaction` | `zally-storage` | A wallet-owned broadcast whose fate the chain has not settled: transaction ID, stored bytes, and mined height. Returned by `WalletStorage::list_pending_broadcast_transactions`. |
| `ProposalRejectionKind` | `zally-storage`, re-exported by `zally-wallet` | Why a proposal or its transaction could not be built, with its posture. Carried by `WalletError::ProposalRejected` and `StorageError::ProposalRejected`; see the [error vocabulary](../reference/error-vocabulary.md#proposalrejectionkind). |
| `ShieldedBlockLimit` | `zally-storage`, re-exported by `zally-wallet` | The ZIP 218 per-block limit a proposal exceeded: Orchard actions, Ironwood actions, Sapling spends and outputs, or all shielded pools together. Carried by `ProposalRejectionKind::ShieldedLimitExceeded`. |
| `ChainSource` | `zally-chain` | Trait for compact-block reads, tree state, transparent UTXO lookups, and the mined full transactions a caller asks for (CHAIN-9). |
| `MinedTransaction` | `zally-chain` | Network, transaction ID, `BlockId`, and the serialized transaction. Construction checks the ID and rejects trailing bytes. `Debug` omits the bytes. |
| `ChainEventCursor` | `zally-chain` | Opaque cursor for resuming chain-event streams without exposing backend internals. |
| `ChainEventStreamStart` | `zally-chain` | Explicit chain-event subscription start position (`AfterCursor` \| `EarliestRetained` \| `LiveTail`). |
| `ChainEventEnvelope` | `zally-chain` | Cursor-bound chain event consumed by sync drivers. |
| `MempoolSource` | `zally-chain` | Optional trait over `ChainSource` for reading the source's mempool: bounded snapshot pages and cursor-bound mempool events. `ZinderChainSource` implements it. |
| `MempoolSnapshotRequest` | `zally-chain` | One page request of a mempool snapshot walk: the page bound and, on a continued walk, the source's opaque page cursor. `Debug` omits the cursor. |
| `MempoolSnapshotPage` | `zally-chain` | One bounded snapshot page: the serving `ChainEpoch`, the snapshot age, its transactions, the next page request, and the event stream start every page of the walk shares. |
| `MempoolTransaction` | `zally-chain` | Network-tagged unmined transaction: the source-reported `TxId`, the serialized bytes, and `observed_at_height`, the source's visible tip when it first saw the transaction. `Debug` omits the bytes. |
| `MempoolEventCursor` | `zally-chain` | Network-tagged, opaque mempool-event cursor, independent of `ChainEventCursor`. `Debug` omits the bytes. |
| `MempoolEventStreamStart` | `zally-chain` | Explicit mempool-event subscription start position (`AfterCursor` \| `EarliestRetained`). |
| `MempoolEventEnvelope` | `zally-chain` | Cursor-bound `MempoolEvent` (`Added` \| `Invalidated` \| `Mined`). |
| `MempoolEvictionReason` | `zally-chain` | Why a transaction left the mempool unmined: `Conflict`, `Expired`, `LowFee`, `NodeRejected`, or `Unknown`. |
| `PendingShieldedReceive` | `zally-wallet` | Advisory shielded output that pays an account's external receiver in an unmined transaction: `network`, `account_id`, `tx_id`, `pool`, `output_index`, `amount_zat`, and `observed_at_height`. Hosts join it to `WalletEvent::ShieldedReceiveObserved` by `tx_id`, `pool`, and `output_index` once the note is mined. |
| `PendingReceiveUpdate` | `zally-wallet` | One change to an account's pending receives: `Snapshot` replaces the set, `Added` inserts one transaction's receives, and `Removed` deletes them. |
| `PendingReceiveRemoval` | `zally-wallet` | Why a transaction's pending receives left the set: `Invalidated` with the source's `MempoolEvictionReason`, or `Mined` with the `BlockId` the source observed. |
| `PendingReceiveStream` | `zally-wallet` | Stream of `PendingReceiveUpdate` returned by `Wallet::observe_pending_receives`; it ends after its first error. |
| `MempoolTransactionDefect` | `zally-wallet` | Why a mempool transaction failed verification before trial decryption. Carried by `WalletError::MempoolTransactionUnverified`; no variant carries transaction bytes. |
| `Submitter` | `zally-chain` | Trait for transaction broadcast. |
| `TransactionParseError` | `zally-chain` | Typed rejection of malformed serialized transaction bytes at the chain-plane boundary. |
| `TransactionHeader` | `zally-chain` | Version, consensus branch, and expiry height of a serialized transaction or a PCZT. `check_mineable` says whether any block after a given tip can still include it. |
| `UnmineableReason` | `zally-chain` | Why a transaction can never be mined: `Expired`, `ConsensusBranchMismatch`, or `VersionNotAccepted`. Carried by `WalletError::TransactionUnmineable`. |
| `SeedSealing` | `zally-keys` | Trait for at-rest seed encryption. |
| `Ufvk` | `zally-keys` | ZIP-316 Unified Full Viewing Key bound to its `Network`. Returned by `Wallet::export_ufvk` and accepted by `Wallet::ufvk_builder`; `Ufvk::decode` parses a key for a requested network. `Debug` prints only the network, and there is no `Display`. `Ufvk::as_unified_full_viewing_key` lends the librustzcash key, which also has no `Debug` or `Display`, to storage backends. |
| `Uivk` | `zally-keys` | ZIP-316 Unified Incoming Viewing Key bound to its `Network`. Returned by `Wallet::export_uivk` and `Ufvk::derive_uivk`; same encoding and redaction rules as `Ufvk`. |
| `UfvkWalletBuilder` | `zally-wallet` | Builder returned by `Wallet::ufvk_builder(network, ufvk, storage)`. `open_or_create_account(chain, birthday)` opens or imports the account of a UFVK without a seed (CORE-9). |
| `AccountKind` | `zally-storage`, re-exported by `zally-wallet` | How the wallet's account holds its keys: `SeedDerived` from the sealed seed, or `UfvkImported` from a UFVK with no spending key. Carried by `WalletError::AccountKindMismatch` and `StorageError::AccountKindMismatch`. |
| `WalletCapabilities` | `zally-wallet` | Runtime descriptor of supported features (ZIP coverage, PCZT version, sealing impl). |

### Byte order for hash newtypes

A 32-byte Zcash hash (txid, block hash) exists in two byte orders. Zally exposes both in one place so consumers never reinvent the conversion:

- **Internal byte order**: the raw SHA-256d output bytes used in consensus serialization. Reference: Zcash protocol spec, protocol.tex:13560-13564. This is what `TxId::from_bytes` / `as_bytes` and `BlockHash::from_bytes` / `as_bytes` carry; storage and direct consensus-serialization paths use these accessors.
- **RPC byte order**: the byte-reversed form every `zcash-cli` reply, every wallet UI, every block explorer URL, and the specification itself print. Reference: Zcash protocol spec, term `\rpcByteOrder` (protocol.tex:1127, defining sentence at :4036).

The rule: Zally's hash newtypes accept and emit RPC byte order at every text boundary (`Display`, `Debug`, `FromStr`, `to_rpc_hex`, `from_rpc_hex`); internal byte order is reserved for the `from_bytes` / `as_bytes` accessors that exist for storage and direct consensus serialization. See [ADR-0004](../adrs/0004-rpc-byte-order-hex-conversion.md) for rationale.

Every new `[u8; 32]` hash newtype in `zally-core` ships with the same surface; new hash kinds reuse [`FromRpcHexError`](../../crates/zally-core/src/hash_hex.rs).

### Discriminated unions

For state-machine types, the discriminant field is `status:` (lifecycle) or `kind:` (variant):

```rust
pub enum SyncStatus {
    NotStarted,
    Starting { target_height: BlockHeight },
    CatchingUp { scanned_height: BlockHeight, target_height: BlockHeight, lag_blocks: u32 },
    AtTip { visible_tip_height: BlockHeight },
    TipRegressed { scanned_height: BlockHeight, visible_tip_height: BlockHeight },
}

pub enum ReceiverKind {
    Transparent,
    Sapling,
    Orchard,
    Unified,
}
```

### Trait shape

Traits exposing pluggable boundaries (`ChainSource`, `Submitter`, `WalletStorage`, `SeedSealing`) follow this shape:

- Trait-associated `Error` type, always typed.
- `async fn` methods where I/O is involved; no blocking-await on async-runtime threads.
- Documented retry posture per method (in rustdoc): does the method retry internally, expect the caller to retry, or fail fast?
- A reference implementation in the same crate that exercises every method.

## Error vocabulary

`thiserror` v2 throughout. No `Box<dyn Error>`, no `anyhow`, no `Other(String)` catch-alls in any public Zally surface.

Each error variant has a documented retry posture in its rustdoc:

- **`retryable`**: same call with the same arguments may succeed on retry. Transient network failure, mempool eviction, RocksDB lock contention.
- **`not_retryable`**: same call will fail the same way. Invalid input, protocol violation, exhausted balance.
- **`requires_operator`**: caller cannot fix; an operator must intervene. Sealed-seed integrity failure, schema mismatch, lost wallet database.

The full enum is recorded in `docs/reference/error-vocabulary.md`. A new error variant requires an entry there before merging.

Error names are `{Domain}Error`:

- `WalletError`, `ChainSourceError`, `SubmitterError`, `StorageError`, `SealingError`, `PcztError`.

Variants describe what failed. `WalletError::MemoOnTransparentRecipient` is valid; `WalletError::InvalidArgument` is forbidden.

## Config and env var conventions

Zally is library-shaped and does not own a TOML config. Crates that surface configuration (e.g., `ZinderChainSource` connection settings) do so through typed Rust builders, not through a config file Zally owns.

When operators integrating Zally construct their own TOML or env-var layout:

- Env var prefix per consumer: for example, `WALLET_` or an application-specific product prefix. Zally itself does not prescribe one.
- Use `SqliteOptions::with_sapling_proving_parameters` to select the spend and output files for payments and PCZT proving. SQLite checks the size and digest of each file. Only wallets without configured paths use the platform-default directory.
- Test-only env vars (read by `zally-testkit`) use `ZALLY_TEST_*`. Production binaries strip these.
- Live-node gate: `ZALLY_TEST_LIVE=1`. Mainnet allowance: `ZALLY_TEST_ALLOW_MAINNET=1`.
- Sensitive leaves (`password`, `secret`, `token`, `key`, `seed`, `wif`) are never set via env var on their own; they come from a secret manager or sealed at-rest material.

## File and module conventions

Per the Zally identifier-naming and codebase-structure rules:

- File names match the primary export, with the crate-context prefix dropped. `zally-wallet/src/wallet.rs` exports `Wallet`; `zally-chain/src/source.rs` exports `ChainSource`; `zally-chain/src/error.rs` exports `ChainSourceError` and `SubmitterError`; `zally-wallet/src/error.rs` exports `WalletError`. The type retains the bounded-context prefix (`WalletError`, `ChainSourceError`, `PcztError`) so cross-workspace grep stays exact; the file drops it so in-crate paths stay short.
- No `mod.rs` files. Use `{module_name}.rs` siblings.
- No `index.rs`, no `lib_internal.rs`, no other barrel-shaped names. Each file declares what it exports.
- No stuttering paths: inside `zally-pczt/src/` the error file is `error.rs`, not `pczt_error.rs`; inside `zally-chain/src/` the Zinder adapter is `zinder_source.rs`, not `zinder_chain_source.rs`.
- No single-file directories. If `keys/` contains only `sealing.rs`, promote to `keys_sealing.rs` at the crate root.

## Cross-domain disambiguation

When two domains use the same word, prefix with the bounded context or rename to what each thing actually computes. Two `pczt.rs` files at different crate roots would be ambiguous; one is `pczt_signer.rs`, the other is `pczt_roles.rs`.

The same word that means different things in Zally vs librustzcash gets disambiguated in Zally:

- librustzcash's `WalletRead`/`WalletWrite` becomes Zally's `WalletStorage` (single trait wrapping both).
- librustzcash's `BlockSource`/`BlockCache` becomes Zally's `ChainSource` (extended with tree state, transparent UTXO reads, transaction lookup, mempool peek; broader than librustzcash's minimal contract).
- librustzcash's `UnifiedSpendingKey` is re-exported as-is (canonical name; not renamed).

## Stability

Zally's public API is the contract; librustzcash version churn behind Zally is not. Zally's own semver applies to:

- Every `pub` type, function, trait, enum variant, error variant, and trait method in every crate.
- The `Cargo.toml` `version` and `rust-version` fields.
- The validation gate (changes to the gate require an ADR amendment).

Internal modules (`pub(crate)`, private), test code, fixtures, and rustdoc examples are not covered by semver.

`WalletStorage` is a public trait, so a new required method breaks every implementation outside Zally. The NU7 activation guards made these breaking changes:

- Added `list_pending_broadcast_transactions`, which returns `PendingBroadcastTransaction` values, and `record_unmineable_transaction`.
- Removed `clear_expired_pending_broadcast_inputs`, because wall-clock age no longer retires a pending broadcast.
- `find_idempotent_submission` returns `None`, and `record_idempotent_submission` rebinds the key, once the key's transaction is recorded as unmineable.

Fork-point rewinds and the ledger-preserving rebuild made these breaking changes:

- Replaced `truncate_to_chain_state` with `revert_blocks_above`, which also records the reverted broadcasts and the applied chain-event cursor and returns `RevertedBlocks`.
- Added `find_highest_scanned_height`, `find_scanned_block_hash`, `find_chain_event_cursor`, `record_chain_event_cursor`, `clear_chain_event_cursor`, `list_reverted_broadcasts`, `record_reverted_broadcast_resubmitted`, and `clear_reverted_broadcast`.
- `record_unmineable_transaction` also drops the transaction's reverted-broadcast row and settles the holds finalized with it, returning them as `UnmineableHold` values. `list_pending_broadcast_transactions` also returns reverted broadcasts.
- `recreate_with_account` keeps the payment ledger.

Judging shielding maturity at the chain source's tip made this breaking change:

- `ShieldTransparentRequest` gained the public field `source_tip_height`, set with `with_source_tip_height`, so code that builds the request with a struct literal must name it. `WalletStorage::shield_transparent_funds` judges maturity at the lower of it and the wallet's chain tip.

Checking each committed chunk against the chain at its own last block made this additive change:

- Added `commitment_tree_roots_at`, which reports the wallet's tree roots at one scanned block. The default implementation answers only for the highest scanned block and reports no root below it, so a store that keeps the default does not check ranges scanned under the tip.

Account transaction history made this additive change:

- Added `list_transaction_history` with a default implementation that fails with `StorageError::OperationUnsupported`, so existing implementations keep compiling and never answer with a silently empty history.

`MempoolSource` is a separate trait, so existing `ChainSource` implementations compile unchanged, and the new `ChainSourceError` variants (`MempoolCursorExpired`, `MempoolCursorInvalid`, and `MalformedMempoolSnapshot`) extend a `#[non_exhaustive]` enum.

Pending receives add two variants to the non-exhaustive `WalletError` enum. Existing storage and chain source implementations compile unchanged.

The minimum source reorg window made this breaking change to `ChainSource`, a public trait:

- Added `reorg_window_blocks`, the depth of the deepest reorg the source follows.

The minimum itself is `WalletOptions::minimum_source_reorg_window_blocks`. SYNC-10 also requires `ChainSource::transaction_status` to report a transaction not found before it records it unmineable, so a source that cannot answer that lookup never frees a key.

Pinning the verdict's lookup to an epoch made this breaking change to `ChainSource`:

- `transaction_status` takes the `ChainEpoch` to answer at. `NotFound` must mean the transaction is absent from every canonical block that epoch makes visible; a source that cannot promise that returns an error instead. A source that missed the transaction but cannot prove the absence, for example because its history starts after genesis, returns `ChainSourceError::TransactionAbsenceUnprovable`, and the wallet leaves the broadcast unjudged.

Paying a payment request in one transaction added `propose_payments` and `prepare_payments` to `WalletStorage` without breaking implementations outside Zally. Both have default bodies that fail with `StorageError::OperationUnsupported`, whose posture is `requires_operator`, so a backend that does not implement them refuses payment requests and never pays them another way.

Reporting the paid fee (SPEND-4) added `PreparedTransaction::fee_zat`, set with `PreparedTransaction::with_fee_zat`, and `SendStepRow::fee_zat` without breaking implementations outside Zally. Both structs are `#[non_exhaustive]`. `PreparedTransaction::new` keeps its signature and leaves the fee unset, so the wallet reports a zero fee for a backend that does not set it.

The optional `WalletStorage` methods `propose_shielded_sweep` and `prepare_shielded_sweep` return `StorageError::OperationUnsupported` by default (SPEND-14).

Binding the idempotency key before submission made these breaking changes:

- Added `record_pending_submission`, which binds a key to the transaction that pays and records every transaction of the send as its steps, with their pending-broadcast inputs, in one storage transaction, and `release_pending_submission`, which undoes it for transactions that can never be mined.
- Added `list_send_steps`, `record_confirmed_broadcast`, and `store_carried_send_steps`, which return a bound send's steps, record a broadcast the chain source reports mined, and store a rebuilt wallet's carried steps before each scan step. `store_carried_send_steps` returns the paying transactions of the sends the scan may pass without recognizing them mined, which the verdict never judges unmineable. A send is marked when its earlier steps' outputs cannot be recorded or its steps fail to store for a reason a retry would repeat; a transient database failure marks nothing and fails the call with a retryable error.

Storage backends implement `WalletStorage::get_account_ufvk` to support both viewing-key exports. Backends without this operation return `StorageError::OperationUnsupported` (`requires_operator`) by default.

Existing chain and storage implementations can adopt memo retrieval independently.

- `ChainSource::mined_transaction` fails with `ChainSourceError::OperationUnsupported` unless the source implements it.
- `WalletStorage::find_shielded_receive_memo` and `WalletStorage::record_shielded_receive_transaction` fail with `StorageError::OperationUnsupported` unless the backend implements them.

`Wallet::read_text_memo` reads sent and received outputs. When several shielded pools have an output at the same index, it returns `None`. Use the pool-specific receive methods in SYNC-15 to distinguish those notes.

Seed-free UFVK wallets (CORE-9) added `create_account_for_ufvk`, `find_account_for_ufvk`, and `recreate_with_ufvk_account` to `WalletStorage` with default bodies, so existing implementations still compile. The defaults return `StorageError::OperationUnsupported` (`requires_operator`), and `Wallet::ufvk_builder` then fails before it creates anything. `SealingKind::NoSeed`, `Capability::LocalSpendAuthority`, `AccountKind`, and the new error variants extend `#[non_exhaustive]` enums. Two behaviors of the `Sqlite` backend changed:

- `create_account_for_seed` refuses a database that already holds any account with `StorageError::AccountAlreadyExists`, instead of adding a second account beside it.
- `find_account_for_seed` returns `StorageError::AccountKindMismatch` when the seed's account was imported from its UFVK.

Checking a dispense hold against the notes spendable when it is recorded made this additive change:

- Added `WalletStorage::create_hold_within_spendable_notes`, which `Wallet::reserve_for_dispense` calls. Its default delegates to `create_hold`, so existing implementations keep compiling and keep their earlier check. `Sqlite` overrides it to select the spendable notes in the same storage step as the insert. `create_hold` still trusts the caller's `spendable_for_check_zat`.

## Capability surface

The contract surface Zally publishes, grouped by domain. Each item is a guarantee the public API enforces.

### Wallet core (CORE)

- **CORE-1**: Generate a fresh wallet (mnemonic plus ZIP-32 derivation) for any network. Single async call. `WalletBuilder::create` seals the new seed before it writes the account derived from it. Sealing that already holds a seed, or storage that already holds an account from a seed or a UFVK, fails with `WalletError::AccountAlreadyExists` before a mnemonic is generated, so a refused create seals nothing and leaves the existing account usable.
- **CORE-2**: Open an existing wallet from a sealed seed; fail closed on integrity error.
- **CORE-3**: One operator identity per process; the wallet has one account per `Wallet::create`.
- **CORE-4**: UA derivation per ZIP-316; UFVK and UIVK export. `Wallet::export_ufvk(account_id) -> Ufvk` returns the UFVK stored with the account, read through `WalletStorage::get_account_ufvk`, and `Wallet::export_uivk(account_id) -> Uivk` derives the UIVK from it; neither unseals the seed. An identifier that does not name the wallet's account fails with `WalletError::AccountNotFound`, and a stored key from another network fails with `WalletError::NetworkMismatch`. Previously exposed Unified Addresses are queryable in derivation order via `Wallet::list_exposed_addresses` without advancing the diversifier index or consuming BIP-44 transparent gap-limit slots.
- **CORE-5**: Idempotent send by `IdempotencyKey`. `Wallet::send_payment`, `Wallet::send_payment_request`, `Wallet::send_shielded_sweep`, and `Wallet::shield_transparent_funds` return the transaction a key already names while it is pending or mined, without building another. The key is bound to the transaction that pays, the last step of a multi-step (ZIP 320) proposal, before anything is submitted, in the storage transaction that records the send's pending-broadcast inputs. A lost submit acknowledgement, a crash after the broadcast, or a node rejection therefore leaves the key bound, and a retry returns that transaction. A retry first submits the bound transaction again while the wallet has not seen it mined, after every earlier step of its send the wallet has not seen mined, in submission order, so `Ok` means a node accepted, holds, or mined it; a submit error or rejection is returned and the key stays bound. A bound transaction the next block can no longer include fails with `WalletError::PendingBroadcastUnsettled` (retryable) until SYNC-10 settles it. A key that already names a transaction answers with it even while new spends are refused (SYNC-13, SYNC-14). The binding is released at once only when the paying transaction can no longer be mined: the send stopped before it reached a submitter, or a node rejected a step for a reason that holds for every block. No rejection reason the chain source reports qualifies yet. Once SYNC-10 records the transaction as unmineable, the key builds one replacement on its next send; that verdict is final only while the chain source's reorg window covers every reorg the node can produce (SYNC-14). Sends that share a key through one wallet handle and its clones run one at a time, so concurrent retries return the same transaction; the database admits one writer (CORE-7).
- **CORE-6**: Network-tagged types throughout; compile error if a network is missing.
- **CORE-7**: One writer per wallet database. A `Sqlite` storage handle takes an exclusive advisory lock on the sibling file `<db_path>.lock` when it opens the database and holds it until its last clone is dropped. Another handle on the same file, in this process or another, fails to open with `StorageError::DatabaseLocked`, after waiting up to two seconds for a handle that is closing. Run one `Wallet` per database and clone it for concurrent use: clones share the per-key send lock (CORE-5), and a rebuild (ADR-0005 decision 10) replaces the file under no other writer. Two `Wallet` values built over clones of one storage handle are not refused and still cannot pay twice, because the second binding of a key conflicts, but a concurrent retry through the other value then fails with `IdempotencyKeyConflict` instead of returning the bound transaction.
- **CORE-8**: `Wallet::list_shielded_receives` returns the external address's `diversifier_index` when recorded. Internal change, shielding, and rows without an address link return `None`. Match the index to `ExposedAddress` for the same account and check the host's issuance records. Receipt alone can expose a previously unissued address. Join a live `ShieldedReceiveObserved` event to its record by account, transaction ID, pool, and output index. With `serde`, the 88-bit index is a decimal string. A missing field in an older JSON record decodes to `None`.

Unified Address strings are encoded at ZIP-316 Revision 0 when Revision 0 can represent the address, and at Revision 2 otherwise. Addresses that Zally derives always carry a shielded receiver and no metadata, so they encode at Revision 0 (for example, Regtest `uregtest1…`). A recipient may still present a Revision 2 address, whose prefixes differ (for example, `zuregtest1…` or `turegtest1…`). Callers should parse the address and validate its network instead of classifying it by a fixed prefix. `AccountId` values derive from the Revision 0 UFVK encoding and stay stable across upstream encoder changes.

- **CORE-9**: `Wallet::ufvk_builder(network, ufvk, storage).open_or_create_account(&chain, birthday)` opens or imports one account without a seed. Its identity matches the seeded account. The monitor can sync, read balances and receipts, derive addresses, follow reorgs, and reset to its birthday while keeping its payment ledger. It can propose a PCZT for an external signer (PCZT-11). A local operation that requires spending authority returns `WalletError::SpendingKeyUnavailable` before it locks inputs or submits a transaction.
  - A key, chain source, or database for a different network returns `WalletError::NetworkMismatch`.
  - The same key under a different authority returns `WalletError::AccountKindMismatch`. Another account returns `WalletError::AccountAlreadyExists`.
  - Account identity requires a ZIP-316 Revision 0 key encoding. A key that cannot be represented this way returns `StorageError::KeyDerivationFailed`. See [ADR-0008](../adrs/0008-seed-free-ufvk-wallets.md).

### Key management (KEYS)

- **KEYS-1**: `SeedSealing` trait with `AgeFileSealing` as default.
- **KEYS-2**: `unsafe_plaintext_seed` opt-in with `WARN`-level log on every open.
- **KEYS-3**: USK derived from seed at signing time; zeroized after use.
- **KEYS-4**: UFVK / UIVK export with stable serialization; spending key never serialized through Zally's public API. `Ufvk::encode` and `Uivk::encode` emit ZIP-316 Revision 0 when it can represent the key and Revision 2 otherwise, so a seed-derived key always encodes at Revision 0. `Ufvk::decode` and `Uivk::decode` accept supported revisions for the requested network, and refuse the other key kind. Both keys are sensitive. A UFVK reveals received notes, spends, and recoverable outgoing payments. A UIVK exposes incoming payments to external receivers. Their `Debug` output names only the network, and `ViewingKeyError` never carries key text.
- **KEYS-5**: A wallet built from a UFVK (CORE-9) holds no seed and no spending key. Its capabilities report `SealingCapability::NoSeed`, the `SealingKind::NoSeed` variant that no `SeedSealing` implementation reports. Zally never logs the imported key or its encoding.

### Chain source and submission (CHAIN)

- **CHAIN-1**: `ChainSource` trait with source-neutral `CompactBlockArtifact` and `TreeStateArtifact` values, epoch-pinned range and tree-state reads, transaction lookup, address-UTXO reads, and cursor-bound chain events. Librustzcash and lightwalletd protocol types remain private to storage conversion and compatibility services.
- **CHAIN-2**: `Submitter` trait with a single `submit(raw_tx) -> SubmitOutcome` method.
- **CHAIN-3**: Reconnect, retry, and circuit-breaker logic at the wallet boundary, not duplicated in each embedding application.
- **CHAIN-4**: `ChainEventCursor` is opaque Zally vocabulary. Backend cursor types never cross the public Zally API.
- **CHAIN-5**: A chain-event subscription states its start position explicitly through `ChainEventStreamStart` (`AfterCursor` | `EarliestRetained` | `LiveTail`); there is no implicit empty-cursor default.
- **CHAIN-6**: `parse_transaction_expiry_height` parses a serialized transaction through the same librustzcash family as the chain plane and returns its `BlockHeight` without pulling a storage backend into the caller.
- **CHAIN-7**: `parse_transaction_header` returns a transaction's `TransactionHeader`, and `TransactionHeader::from_pczt_global` builds one from a PCZT's global fields. `TransactionHeader::check_mineable(network, tip_height)` judges the block after the tip with `BranchId::for_height` and `TxVersion::valid_in_branch`: it rejects a transaction that expired, that commits to a consensus branch the chain has left, or whose version the branch no longer accepts. A transaction committed to a branch that activates later is not rejected.
- **CHAIN-8**: `MempoolSource` optionally supplies paged snapshots and resumable events. Start the stream at the snapshot's event cursor, deduplicate replays, and take a fresh snapshot when the cursor expires. On clean stream closure, resume after the last applied cursor. The adapter rejects cross-network cursors before connecting. Events carry the source network and are advisory, including `Mined`. Canonical sync decides when to credit a payment. `Wallet::observe_pending_receives` follows these rules for one account (OBS-7). See [ADR-0012](../adrs/0012-mempool-read-boundary.md).
- **CHAIN-9**: `ChainSource::mined_transaction(epoch, tx_id)` returns a `MinedTransaction` with the exact bytes of a transaction mined in a canonical block the epoch makes visible, and that block's height and hash. It returns `None` for a transaction in no such block, including one only in the mempool; a source that cannot prove that absence fails with `ChainSourceError::TransactionAbsenceUnprovable` instead. A source that keeps no bytes for a mined transaction fails with `ChainSourceError::TransactionBytesUnavailable`; `ZinderChainSource` keeps them only when the Zinder ingest `raw_blob_policy` retains transactions. Bytes that do not parse, that carry trailing bytes, or that encode another transaction fail with `ChainSourceError::MalformedTransaction`. Asking reveals interest in the transaction to the source's operator, so only an explicit caller request asks (SYNC-15). The source does not retry.
- **CHAIN-10** With `zinder-history-proofs`, `ZinderChainSource::verified_tree_state_at` checks one historical tree state. For account setup, pass `ZinderChainSource::with_history_anchor` a trusted checkpoint above the birthday. The wallet verifies the prior block and records the pending scan with the account. Call `Wallet::scan_pending_birthday` with that source after creation, reset, or reopening. Until it succeeds, `sync`, `scan_queued_range`, transparent refresh, and rewinds refuse the pending account even when the source has an anchor. `ChainSource::scan_boundary_states` supplies both states under one pin. The Zinder adapter uses one history proof for both heights. `CheckedBirthdayStorage::scan_pending_birthday` checks the pending record, block, roots, and tree sizes and clears the record in the scan transaction. Exactly one overlapping caller can commit. `WalletStorage::scan_blocks_to_state` applies the same checks to an explicitly queued range. An unchecked scan cannot clear the record. A fixed checkpoint cannot prove the live tip for `Wallet::sync` or `SyncDriver`.

- **CHAIN-11** With `ZinderChainSource::with_authenticated_scans`, `ChainSource::anchored_scan` returns an `AnchoredScan` with the verified prior state, a shielded compact block stream, and the verified end state. The adapter authenticates the entire range under the caller's checkpoint before yielding any blocks. It also checks direct compact reads through that source. `ChainSource` implementations that use the default method prove only the boundary states under the same pin. The verification choice belongs to the source. A wallet that reopens a pending birthday must select it again. [Verified tree states](../runbooks/live-test-setup.md#verified-tree-states) describes the two modes and their limits.

### Sync and scanning (SYNC)

- **SYNC-1**: Catch up to chain tip on `Wallet::sync(...)`, which records the chain tip and scans one bounded chunk. `Wallet::scan_queued_range(...)` scans one bounded chunk of already-queued work; a caller draining a backlog calls `sync` once, then `scan_queued_range` until a run reports no blocks, then `sync` again. Only a `sync` reporting no blocks means the wallet reached the chain. A caught-up wallet, one whose queue holds no work at or below the visible tip and whose scanned frontier trails it by at most 10 blocks, records the new tip in the same storage step as the scan of the blocks that reach it (`WalletStorage::scan_blocks_to_tip`), so balances and proposals never see a tip ahead of its scanned blocks, which would leave out every note in the tip's commitment-tree shard.
- **SYNC-2**: Incremental sync emits `tracing` events with scan progress and per-pool note counts.
- **SYNC-3**: Reorg handling: `SyncDriver` rewinds an announced `ChainReorged` to its fork point (`reverted.start_height - 1`) at any depth before the next scan, unless the wallet already follows the replacement chain. A continuity error no event announced walks the relative rewind ladder (10, 100, 1,000 blocks) before a rebuild from the birthday. Every rewind emits `WalletEvent::ReorgDetected`, `TransactionReverted`, and `ShieldedReceiveReverted`, and keeps the payment ledger. See [ADR-0005](../adrs/0005-wallet-sync-resume-anchor-cadence.md) decisions 4, 9, and 10.
- **SYNC-4**: Configurable confirmation depth per receiver purpose (default 1 for non-coinbase, mandatory 100 for coinbase per ZIP-213).
- **SYNC-5**: `WalletEvent` async stream for `ScanProgress`, `ShieldedReceiveObserved`, `ShieldedReceiveReverted`, `TransactionConfirmed`, `TransactionReverted`, `ReorgDetected`, `DerivedStateReset`, `TransparentUtxoRefreshFaulted`, `PendingBroadcastUnmineable`, `PendingBroadcastVerdictWithheld`, `HoldDispenseUnmineable`, `SourceHalted`, `SourceRecovered`, `SourceReorgWindowTooShallow`, and `SourceReorgWindowSufficient`. The stream injects `Lagged` when a consumer falls behind.
- **SYNC-6**: `SyncDriver` performs one immediate catch-up, then starts wallet sync only for delivered chain events or explicit expired-cursor reconciliation. Timer ticks are limited to bounded stream reconnect, backoff, and scan-park reprobe work. Stream-open failures never park the driver; the first successful reopen after a failure streak triggers one catch-up sync. Every chain-source and submitter call the driver awaits (the scan attempt, stream opens, the stall probe, reorg-window reads, repairs, and reverted-withdrawal resubmission) is bounded by `SyncDriverOptions::sync_timeout_seconds`; a call that outruns it faults like an unavailable source, so a stream open that never answers is a failed open.
- **SYNC-7**: `Wallet::status_snapshot() -> WalletStatus` reports `SyncStatus`, scan height, observed tip, lag, subscriber count, and circuit-breaker state.
- **SYNC-8**: `Wallet::open_or_create_account(...) -> (Wallet, AccountId)` opens the sealed-seed account or creates it on a fresh storage volume.
- **SYNC-9**: Compact scans discover transparent activity from output scripts and spent outpoints. When a payment extends the address window to another receiver paid in the same batch, SQLite rescans those cached blocks locally. The wallet reports each block and payment once. A later batch can reveal an address used in an earlier batch. Refresh can recover its remaining outputs, but spent history may be incomplete in that case.

  On its own cadence, `SyncDriver` calls `Wallet::refresh_transparent_utxos(...)` to reconcile each known receiver with the current unspent set from `ChainSource::transparent_utxos`. An empty unspent set cannot distinguish an unused address from one whose outputs were all spent. Each receiver's set is complete, so `WalletStorage::record_transparent_unspent_set` records it and retires every recorded output of the receiver that it omits, when the output is mined at or below the serving epoch's visible tip, no mined or unexpired transaction spends it, and its producing transaction carries nothing else of the wallet's. A reorg that replaced the output's block, even below the scanned height, leaves exactly that. Retiring un-mines the producing transaction, so the output leaves every balance and proposal; a later set that reports it again records it again. `TransparentUtxoRefreshOutcome::utxos_retired` counts the retired outputs.
- **SYNC-10**: Each `Wallet::sync` and `Wallet::scan_queued_range` settles pending broadcasts at the judged height, the lower of the fully scanned height and the settled tip. The pending broadcasts are the transactions with pending-broadcast rows and the unmined transactions an idempotency key still names. A broadcast mined at or below the judged height loses its pending-broadcast rows. A broadcast that CHAIN-7 rules out for every block above it, such as one signed for NU6.3 while NU7 activated, and that `ChainSource::transaction_status` reports not found at a source epoch covering the judged height, is recorded as unmineable: in one storage transaction its pending-broadcast rows are dropped and its idempotency keys become free for a replacement (CORE-5). `WalletEvent::PendingBroadcastUnmineable` reports it exactly once, and the host recreates the payment. Nothing else retires a pending broadcast; wall-clock age never does, because the settled tip can trail the chain by the source's whole reorg window. Judging at the judged height means a broadcast that an unscanned block, or a reorg within the chain source's bound, could still mine is never reported. The verdict is final only while that bound covers every reorg the node can produce, which SYNC-14 enforces. librustzcash keeps excluding an unmineable transaction's inputs from selection until its expiry height passes. The wallet's scan is the primary evidence and the source lookup a second guard against a mined transaction the scan missed: one the source reports mined is recorded mined at that height, with the earlier steps of its send, and keeps its key. One the source still holds, a failed lookup, a lookup slower than `WalletOptions::source_lookup_timeout_ms` (30 seconds by default), or a source epoch that does not cover the judged height stays unjudged until a later sync, and `WalletEvent::PendingBroadcastVerdictWithheld` reports the wait once. A chain source that cannot answer the lookup therefore never frees a key, and a hung one neither hangs the sync nor stalls scanning. After a birthday rebuild, the rebuilt account knows every ephemeral address the prior wallet used, and the wallet stores the carried steps of every unsettled multi-step send before each scan step, so the rescan recognizes a paying step mined in the same block as the step that funds it. A send the scan may have passed without its earlier steps' outputs is never recorded unmineable, and `WalletEvent::PendingBroadcastVerdictWithheld` reports the wait.
- **SYNC-11**: `SyncDriver` persists the cursor of every chain event it has applied, atomically with the rewind for a reorg, and resumes with `ChainEventStreamStart::AfterCursor`. An expired (`ChainEventCursorExpired`) or unrecognized (`ChainEventCursorInvalid`) cursor is discarded in favor of `EarliestRetained`.
- **SYNC-12**: A transaction a rewind removed from the chain is a pending broadcast again and is settled only by the SYNC-10 verdict, including after a rebuild. `SyncDriver::with_submitter` resubmits a reverted withdrawal once while the next block can include it.
- **SYNC-13**: A chain source whose visible tip has not moved for `SyncDriverOptions::visible_tip_stall_limit_ms` halts the driver (`SyncDriverPhase::SourceHalted`), and new spends fail with `WalletError::ChainSourceHalted` until the tip moves. `WalletEvent::SourceHalted` and `WalletEvent::SourceRecovered` report entering and leaving the halt.
- **SYNC-14**: With `WalletOptions::minimum_source_reorg_window_blocks` set (1,000 by default, the deepest reorg Zebra produces), `Wallet::sync` and `Wallet::scan_queued_range` read `ChainSource::reorg_window_blocks` right before a SYNC-10 verdict would record a broadcast unmineable, and record nothing unless the read meets the minimum, so no key is freed and no hold reopened; a failed or timed-out read holds the verdict too. After a read showed the window too shallow, each call reads it again, so the spend refusal lifts without a driver once the source meets the minimum. `SyncDriver` also reads the window when it starts, each time it reopens the chain-event stream, and on every polling wakeup until a read succeeds. New spends fail with `WalletError::SourceReorgWindowUnverified` while a driver has not read the window, and with `WalletError::SourceReorgWindowTooShallow` while the last read showed a smaller one. `WalletEvent::SourceReorgWindowTooShallow` and `WalletEvent::SourceReorgWindowSufficient` mark a shortfall's start and end. Scanning continues, and closing the driver lifts its spend refusal. See [ADR-0005](../adrs/0005-wallet-sync-resume-anchor-cadence.md) decision 12.
- **SYNC-15**: Compact blocks omit memos. `Wallet::get_shielded_receive_memo(account_id, receive)` reads a listed receipt locally and reports `ShieldedReceiveMemo::NotRetrieved` until the wallet has the full transaction. Only an explicit `Wallet::sync_shielded_receive_memo(account_id, receive, chain)` requests missing bytes through CHAIN-9. This reveals the transaction ID to the source. The wallet verifies the account, pool, output index, and mined height before making a request. It checks the block hash, transaction ID, and decrypted output before storing the transaction as received. A reorg during lookup can return the restartable `WalletError::ShieldedReceiveBlockDiverged`. Each chain read is bounded by `WalletOptions::source_lookup_timeout_ms` and runs once. A failed lookup leaves the receipt unchanged. `Wallet::read_text_memo` continues to read both sent and received outputs and returns `None` if an index is ambiguous across pools. See [ADR-0011](../adrs/0011-shielded-receive-memo-retrieval.md).

### Spending (SPEND)

- **SPEND-1**: `Wallet::send_payment(SendPaymentPlan) -> SendOutcome`. Transparent and shielded recipients both supported.
- **SPEND-2**: Refuse memo on transparent recipient (ZIP-302) at API call, including a Unified Address whose only receiver is transparent; typed error variant.
- **SPEND-3**: TEX address support per ZIP-320: model TEX recipients distinctly and reject memos as transparent recipients.
- **SPEND-4**: Conventional fee per ZIP-317. `SendOutcome::signed.fee_zat` reports the fee of the paying transaction. For a TEX payment, the funding transaction pays a separate fee. The preview includes both fees.
  - `send_payment`, `send_payment_request`, `send_shielded_sweep`, and `shield_transparent_funds` take the fee from the corresponding proposal step. `extract_and_submit_pczt` and sends with a target expiry use the PCZT's inputs and outputs.
  - A retry under a bound key (CORE-5) reads the stored fee before submission, whether the transaction is pending or mined.
  - Zero indicates an unknown fee. The backend may omit it, the bound transaction may be missing from the wallet database, or a transparent input may spend an output of unknown amount.
- **SPEND-5**: `nExpiryHeight` set per ZIP-203: the target height plus the default delta of the consensus branch active at the target height (40 blocks from Blossom until NU7, 120 from NU7 activation), or the ZIP 318 rolling expiry for a canonical pool crossing. `Proposal::expiry_height` reports the same height a send at the same tip builds. `ProposalSummary::min_target_height` stays the proposal's target height and `ProposalSummary::expiry_height` carries the built expiry.
- **SPEND-6**: ZIP-321 payment URI parsing through `PaymentRequest::from_uri`.
  - `PaymentRequest::from_uri` and `PaymentRequest::from_payments` enforce CORE-6 on every recipient. A recipient must be encoded for the request's network and, from `from_payments`, also tagged with it and decode as the address kind its `PaymentRecipient` variant names. Decoding follows `ZcashAddress::convert_if_network`, so a Regtest request accepts the transparent encoding Regtest shares with Testnet. A failed check returns `WalletError::PaymentRequestRejected` with the payment's index and `RecipientNetworkMismatch` or `RecipientMalformed`.
  - Both constructors keep a request that cannot be paid in one transaction, such as one that pays a TEX address. SPEND-13 refuses it at proposal time.
  - `PaymentRequest` and `ParsedPayment` `Debug` output and `PaymentRequestParseFailed` reasons do not include recipient addresses, memos, labels, messages, or URI text.
- **SPEND-7**: `Wallet::shield_transparent_funds(ShieldTransparentPlan) -> SendOutcome` explicitly shields wallet-owned transparent UTXOs before shielded spending. `ShieldTransparentPlan::with_destination_pool(ShieldedPool)` selects Sapling, Orchard, or Ironwood explicitly; omitting it preserves the activation-aware default. Proposal inputs are locked through librustzcash's `LockRequest` until transaction creation records their spends. A failed build releases its locks before returning; concurrent proposals exclude active locks through `LockedInputPolicy::Exclude`. Every transparent input needs 100 confirmations at the lower of the wallet's chain tip and the visible tip of the chain-source epoch the wallet pinned most recently, because the shielding transaction is mined above the source's tip; an output mature only against a wallet tip the source has fallen below waits, and when the rest is below the threshold the call fails with `WalletError::InsufficientBalance` without submitting. An output the SYNC-9 refresh retired is never selected.
- **SPEND-8**: `Wallet::get_account_balance(account_id) -> AccountBalance` returns a per-pool balance snapshot (Sapling, Orchard, Ironwood, transparent-mature, transparent-immature) anchored to the wallet's persisted visible tip. Read-only; composes the persisted wallet rows that drive `Wallet::sync` and `Wallet::list_unspent_shielded_notes`. Transparent values split by ZIP-213 coinbase maturity (100 confirmations) computed against `as_of_height + 1`, matching `zcash_client_backend`'s `chain_tip + 1` convention.
- **SPEND-9**: `Wallet::get_pending_transparent_inputs(account_id) -> PendingTransparentInputs` returns transparent inputs recorded for wallet-owned broadcasts that SYNC-10 has not settled. An input broadcast longer ago than `WalletOptions::pending_broadcast_window_ms` is flagged `is_stale` for the operator and is never dropped for its age. librustzcash's persisted spend and transaction-expiry state remains the input-selection authority.
- **SPEND-10**: `Wallet::send_payment` uses the same upstream proposal-lock lifecycle as SPEND-7. Once transaction creation persists the spend, librustzcash excludes the inputs while the unmined transaction remains unexpired. Zally records broadcast inputs in its operator ledger, together with the idempotency binding (CORE-5), before calling `Submitter::submit`, closing the submit-accept persistence window without maintaining a parallel input selector. A node that answers a submission as queued for verification has not accepted it and may drop it without another answer, so `send_payment`, `send_payment_request`, `send_shielded_sweep`, `shield_transparent_funds`, and `extract_and_submit_pczt` submit the same bytes again about once a second until the node answers accepted or duplicate, for at most `WalletOptions::queued_broadcast_confirmation_ms` (5 seconds by default) after the first queued answer. A transaction still queued then fails the call with `WalletError::BroadcastUnconfirmed`, and the send's idempotency key stays bound to it.
- **SPEND-11**: `Wallet::reserve_for_dispense(ReserveForDispensePlan) -> Hold` atomically locks `amount_zat` of the account's shielded balance against the caller-supplied `request_id`. The hold persists in storage so it survives a process restart; concurrent reservations whose amounts sum above spendable cannot both pass (one returns `InsufficientBalance`). The SQLite backend rechecks spendable notes in the same step as the reservation. If a send, a PCZT, or a tip change leaves too little to cover it, the call returns `InsufficientBalance`. The wallet plane exposes `Wallet::release_hold(hold_id)`, `Wallet::finalize_hold(hold_id, tx_id)`, and `Wallet::spendable_for_next_dispense` to complete the lifecycle; the latter subtracts every active hold from the wallet's shielded view. A hold finalized with a transaction the SYNC-10 verdict records as unmineable becomes active again, because its dispense did not happen, and `WalletEvent::HoldDispenseUnmineable` reports it; a hold whose request identifier another active hold already holds is released instead. See [ADR-0003](../adrs/0003-dispense-reservations.md).
- **SPEND-12**: Once NU7 is active at a proposal's target height, every proposal step is checked against the ZIP 218 per-block shielded limits before its inputs are used: 330 Orchard actions, 330 Ironwood actions, 300 Sapling spends and outputs, and 330 across those pools. An over-limit proposal fails with `ProposalRejectionKind::ShieldedLimitExceeded` and releases its input locks. librustzcash checks the limits with bundle padding counted, and Zally names the exceeded limit.
- **SPEND-13**: `Wallet::send_payment_request(SendPaymentRequestPlan) -> SendOutcome` pays every payment of a `PaymentRequest` in one transaction under one idempotency key. `Wallet::propose_payment_request(account_id, &PaymentRequest) -> PaymentRequestProposal` previews the payment count, the payment total, and the ZIP-317 fee, and locks or records nothing.
  - A UFVK wallet may preview the request. Sending requires local spend authority and otherwise returns `WalletError::SpendingKeyUnavailable` before taking a lock or binding a key.
  - Before the key lock, note selection, or seed unseal, both methods check the request in order: its network, then each payment, then the total. A payment's recipient must be tagged with and encoded for the request's network, and decode as the address kind its `PaymentRecipient` variant names. Its amount must be non-zero, and it may carry a memo only for a recipient that can receive one. An empty memo is dropped. The amounts must sum to at most `MAX_MONEY`. A failed check returns `WalletError::PaymentRequestRejected` with the payment's index and a `PaymentRequestRejectionKind`.
  - A TEX recipient is refused with `PaymentRequestRejectionKind::TexRecipient`: ZIP 320 pays it from a second transaction, and a request is paid by one. Pay a TEX address with `Wallet::send_payment`.
  - Input selection, input locks, the ZIP 218 check (SPEND-12), the build, and the release of locked inputs after a failed build follow SPEND-7 and SPEND-10. They run through `WalletStorage::propose_payments` and `WalletStorage::prepare_payments`, which refuse a proposal of more than one transaction with `ProposalRejectionKind::Other`.
  - The idempotency key works as in CORE-5. The wallet does not compare a retried request with the one the key was first used for, so a changed request under a bound key returns the first transaction and pays nothing new.
  - `SendOutcome::signed.fee_zat` is the fee the transaction pays (SPEND-4). It can differ from the preview's fee when the wallet's notes change between the two calls.
  - `PaymentRequest::from_uri` keeps every payment of a URI. The v1 runtime canonicalizer still accepts a single payment.

  See [ADR-0009](../adrs/0009-one-transaction-payment-requests.md).
- **SPEND-14**: `Wallet::send_shielded_sweep(SendShieldedSweepPlan) -> SendOutcome` sends every spendable note of one shielded pool, less the ZIP-317 fee, to one recipient in one transaction. It sends only the amount and fee the caller approved. `Wallet::propose_shielded_sweep(&ShieldedSweepPlan) -> ShieldedSweepQuote` quotes that amount and fee, and locks or records nothing.
  - Before the key lock, note selection, or seed unseal, both methods check the recipient and memo as SPEND-13 checks a payment. They also refuse a TEX recipient, which ZIP 320 pays from a second transaction. A failed check returns `WalletError::ShieldedSweepRejected` with a `ShieldedSweepRejectionKind`.
  - librustzcash `propose_send_max_transfer` selects the notes and computes the fee from exactly those notes. Zally does not estimate the fee.
  - The sweep spends only notes of `source_pool`. It never spends another pool's notes or transparent funds, and it leaves no change. The recipient's address decides which pool receives the value, as for any payment.
  - Notes that lack the default confirmations stay in the pool, and so do notes a proposal or PCZT has locked.
  - The quote retains the approved account, source pool, recipient, and memo. The send accepts that quote without a separate plan. Under input locks, the wallet selects notes again and checks the amount and fee. If either changed, it releases those locks and returns `ProposalRejectionKind::QuoteChanged` with the current amounts.
  - A UFVK wallet can preview the sweep. Sending requires local spending authority. Otherwise the wallet returns `WalletError::SpendingKeyUnavailable` before taking a lock or submitting anything.
  - Any active dispense hold (SPEND-11) refuses both methods with `ProposalRejectionKind::HoldsOutstanding`, because the sweep would spend the value the hold reserves. Storage checks the holds in the same step as note selection.
  - A sweep worth no more than its fee fails with `WalletError::InsufficientBalance`. A sweep whose transaction would exceed the 320,000-byte relay limit (ZIP 273) fails with `ProposalRejectionKind::TransactionTooLarge`, and after NU7 one over a ZIP 218 limit fails as SPEND-12 describes. Zally never splits a sweep into several transactions, so a pool with more notes than one transaction can carry cannot be swept in one call.
  - Input locks, the build, and the release of locked inputs after a failed build follow SPEND-7 and SPEND-10. They run through `WalletStorage::propose_shielded_sweep` and `WalletStorage::prepare_shielded_sweep`, which refuse a proposal of more than one transaction with `ProposalRejectionKind::Other`.
  - The idempotency key works as in CORE-5. A retry under a bound key returns the bound transaction without selecting notes or comparing the approval, so it pays nothing new even after the swept notes are spent.
  - The wallet reports the transaction fee on first submission and reads the stored fee on replay (SPEND-4).

  See [ADR-0014](../adrs/0014-shielded-sweeps-pay-an-approved-quote.md).
- **SPEND-15**: Once NU8 is active at a proposal's target height, a proposal step that pays more into the Sapling pool than it spends from it fails with `ProposalRejectionKind::SaplingDepositForbidden` (ZIP 219), and its input locks are released. Previews, payments, batches, sweeps, shielding, and PCZTs refuse alike. A step funded by enough Sapling notes passes.
- **SPEND-16**: Zally does not pay post-quantum receivers. A payment, batch, sweep, or PCZT to a unified address with a post-quantum receiver and no shielded one fails with `ProposalRejectionKind::RecipientAddressUnsupported` before any input is selected or locked, at every height. An address that also has an Orchard receiver is paid through that receiver. See [ADR-0006](../adrs/0006-librustzcash-ironwood-version-floor.md) decision 7.

### PCZT and external signing (PCZT)

- **PCZT-1**: `Wallet::propose_pczt(plan) -> PcztBytes`: build an unsigned PCZT without holding spending keys.
- **PCZT-2**: PCZT serialization parses v1 and v2 and emits the minimal version that can represent the transaction, for export to an HSM, FROST coordinator, or air-gapped signer. `Capability::PcztV1AndV2` advertises this contract. `PcztBytes` `Debug` output names the network and byte count, never the bytes.
- **PCZT-3**: `Wallet::prove_pczt(&pczt) -> PcztBytes` retains the source artifact for failure recovery. Orchard and Ironwood proofs require no seed. When any Sapling proof is missing, the prover rebuilds the entire Sapling bundle's proofs and needs the proof-generation key of every spend. An output-only bundle needs no spend key. A fully proven bundle keeps any redactions. Before requesting keys, the prover checks the anchor, note material, commitments, and any supplied proof-generation keys. Every nonzero spend's witness must lead to the bundle anchor. Any such failure returns `PcztError::UpstreamFailed` without unsealing. Only `PcztError::SaplingProofGenerationKeyMissing` prompts a seeded wallet to unseal and call `Prover::prove_with_seed` for its own spends. The seeded prover rejects conflicting account fields and verifies each derived key against the nullifier and randomized key before attaching it.
  - The wallet awaits `WalletStorage::resolve_sapling_prover` only when it needs to create a Sapling proof. The default implementation reads the platform-default files. SQLite honors configured paths. Both read and verify the files on Tokio's blocking pool. If loading fails, the wallet reports `PcztError::ProverUnavailable` and keeps the inputs reserved.
  - Standalone callers can pass an async loader to `Prover::with_sapling_prover`. The returned `ProverWithSaplingLoader` supports both `prove` and `prove_with_seed`. A loader that returns `None` stops proving without falling back to the default directory.
- **PCZT-4**: `Wallet::sign_pczt(&pczt) -> PcztBytes`: sign in-process (uses USK) while the caller retains the source artifact for failure recovery.
- **PCZT-5**: `Wallet::extract_and_submit_pczt(&final, submitter) -> SendOutcome` extracts and submits a fully authorized PCZT. Both wallet extraction paths with SQLite and the standalone `Extractor` load Sapling verifying keys only when the transaction contains a Sapling spend or output. A completed Sapling proof still requires verification. A PCZT containing only transparent, Orchard, or Ironwood components can be extracted without installing Sapling parameters.
- **PCZT-6**: PCZT support covers transparent, Sapling, Orchard, and Ironwood bundles.
- **PCZT-7**: Wallet runtimes that return `SignedPayload` for Zcash x402 exact set `format = pczt-v2-extractable` and put extractor-ready ZIP-374 PCZT bytes in `bytes`; facilitators never need wallet private keys to verify, extract, and broadcast.
- **PCZT-8**: Successful finalized-PCZT extraction retains the exact PCZT bytes by transaction ID before submission. The retained bytes are privacy-sensitive disclosure source material: they are never logged, identical writes are idempotent, and conflicting bytes fail closed.
- **PCZT-9**: Every Zally-created PCZT carries an opaque, non-secret lock-owner token. The wallet records the selected inputs and the last height covered by the lock. Other proposals cannot select those inputs through the later of target height plus 100 blocks and the PCZT's expiry. This covers the 120-block NU7 default, caller-chosen expiries, and ZIP 318 canonical crossings. A zero expiry covers all representable heights. Cancelling creation before the caller accepts the PCZT releases its inputs. Before extraction, `Wallet::abandon_pczt(&pczt)` releases only that proposal's inputs and is idempotent.
  - Extraction reserves the transaction's inputs through expiry, even if the proposal was released earlier. Abandoning a copy or a second proposal that uses the same input leaves the payment covered until expiry. A mined spend by any transaction replaces the lock on that input. If a reorg removes the spend, the next scan restores the unexpired reservation. `Wallet::reset_to_birthday` preserves both kinds of reservation and restores each lock when a block scan or transparent UTXO refresh finds the input. Recovery never submits a PCZT payment.
  - On upgrade from 0.3.0, a pending proposal keeps the remaining lifetime of its matching lock. For an unmined, unexpired extraction, the wallet checks the retained PCZT's owner and transaction ID and recovers the inputs and their original account from stored spend records. An earlier rebuild may already have discarded the locks or spends. See [the upgrade runbook](../runbooks/upgrade-wallet-database.md#outstanding-signing-requests).
  - A caller can complete a reserved PCZT after rebuilding the same account. SQLite records the stable `AccountId` and the database account UUID when it reserves the inputs. If the UUID changes, extraction updates the account references on a private copy only when the owner records agree, the account identity matches, and the transaction ID stays the same. Repeated extraction preserves the original account references in the reservation and the signed bytes retained under PCZT-8.
- **PCZT-10**: `Wallet::prove_pczt`, `Wallet::sign_pczt`, `Wallet::extract_pczt`, and `Wallet::extract_and_submit_pczt` judge the PCZT with CHAIN-7 at the wallet's recorded visible tip before touching the seed or storing a transaction. A PCZT that can never be mined, such as one created before NU7 activated, fails with `WalletError::TransactionUnmineable`. Before extraction this releases the proposal's inputs as in `Wallet::abandon_pczt`. Signing again cannot repair it, so the caller recreates the proposal. The verdict is safe only while the wallet is the PCZT's sole broadcaster: a copy extracted and broadcast elsewhere, for example by a facilitator, may already be mined, and recreating its payment would pay twice.
- **PCZT-11**: A UFVK wallet (CORE-9) can propose, prove, extract, and submit a PCZT. An external signer matches its keys to spends without ZIP-32 paths and supplies the spend authorizations. `Wallet::sign_pczt` refuses local signing before the mineability check. `Wallet::prove_pczt` checks mineability first (PCZT-10). If a Sapling spend then needs a proof-generation key (PCZT-3), the wallet returns `WalletError::SpendingKeyUnavailable` and keeps the inputs held for an external prover.
- **PCZT-12**: `Redactor::new(network).export_for_signer(&pczt)` copies an unsigned proposal for a signer trusted with viewing authority. Keep the original to abandon the proposal or combine with the signed response before proving and submitting. See [the custody runbook](../runbooks/sweep-with-pczt.md).
  - **What crosses the boundary.** The copy uses librustzcash's full signer view without global proprietary entries (including the PCZT-9 token) or Sapling proof-generation keys. It can contain full viewing keys and payment details. It cannot release the wallet's locks and lacks the metadata for wallet extraction. Existing proofs and signatures survive.
  - **Sapling.** Each unsigned spend keeps its witness so the signer can check the nullifier. The signer learns the note's tree position. Before accepting a signature or adding one, it checks that the randomized verification key, recipient, and proof-generation key agree on ownership wherever present. A conflict, including different account scopes for the recipient and proof-generation key, returns `PcztError::UpstreamFailed`. When the signer needs to derive a missing key, the recipient must identify the scope. The signer removes the derived key from its response. Export before proving. An unsigned spend that already has a proof returns `PcztError::SaplingSpendAlreadyProven`.
  - **Orchard and Ironwood.** A spend belongs to the account if its full viewing key, note recipient, or randomized verification key identifies that account. The last check requires the randomizer. If one field matches and another contradicts it, signing fails with `PcztError::UpstreamFailed`. A missing field on a foreign spend does not prevent the account from signing its own spends.
  - **Signature retries.** `Signer::sign_with_seed` leaves other keys' spends alone. It returns `PcztError::NoMatchingKeys` if no spend matches the account. Existing shielded signatures survive and are checked at extraction. For its own transparent inputs the signer verifies existing signatures against the input's signature hash. It preserves valid signatures and replaces invalid ones.

### Payment disclosures (DISCLOSURE)

- **DISCLOSURE-1**: `zcash-payment-disclosure` owns the Zally-independent Draft1 and Zally Ironwood codecs, producers, and verifier. It has no dependency on a `zally-*` crate and is the boundary intended for upstream porting.
- **DISCLOSURE-2**: `Wallet::export_payment_disclosure(ExportPaymentDisclosurePlan) -> PaymentDisclosure` produces a network-tagged disclosure from a retained finalized PCZT. The wallet validates the recipient network and retained source before unsealing its seed.
- **DISCLOSURE-3**: Draft1 proves every Sapling spend, selects exactly one Sapling output by recipient and `amount_zat`, and rejects transparent inputs, Orchard actions, Ironwood actions, ZIP-304 address proofs, missing outgoing cipher keys, and ambiguous output matches.
- **DISCLOSURE-4**: `verify_disclosure` verifies the transaction ID, fresh Sapling spend proof and authorization signature against the on-chain anchor and nullifier, and output recovery with the disclosed outgoing cipher key at the supplied mined height.
- **DISCLOSURE-5**: Draft1 is an explicit experimental encoding while ZIP-311 leaves encoding and versioning unspecified. Unknown profiles fail closed; a future standardized encoding receives a different profile.
- **DISCLOSURE-6**: `ZallyIronwood` is the explicitly nonstandard profile byte `0x02`. It signs the network-bound disclosure digest with each real mined action's randomized RedPallas spend key and recovers the selected output with its outgoing cipher key. The mined transaction's consensus proof supplies the nullifier-to-key binding; dummy padding actions are excluded. It is never labeled as ZIP-311 compliance.

### Observability (OBS)

- **OBS-1**: explicit `tracing` events at meaningful state transitions with documented event names and fields. No blanket method-entry instrumentation.
  - During an upgrade, `zally::storage` emits `retained_pczt_unverified` at WARN level with `unverified_count` if it cannot verify retained PCZTs against their unmined transactions. It skips those reservations and logs no PCZT bytes or identifiers.
- **OBS-2**: `Wallet::metrics_snapshot() -> WalletMetrics` returns a typed metrics snapshot derived from the same persisted progress as `WalletStatus`.
- **OBS-3**: `WalletEvent` async stream documented as the canonical push notification channel for state changes.
- **OBS-4**: `SyncHandle::observe_status() -> SyncSnapshotStream` is the canonical push channel for sync-driver lifecycle state. The driver publishes on every lifecycle transition and republishes its current snapshot on every polling wakeup in every phase, `Waiting` included, even when the chain source emits nothing. While the driver task runs, consecutive snapshots are never further apart than the longer of `SyncDriverOptions::poll_interval_ms` and `SyncDriverOptions::sync_timeout_seconds` plus `SyncRecoveryPolicy::fault_backoff_cap_ms`, so a host can treat a longer silence in `SyncSnapshot::published_at_ms` as a stopped driver.
- **OBS-5**: `Wallet::get_pending_transparent_inputs` is the operator-facing view of transparent inputs attached to recent wallet-owned broadcasts. Upstream proposal locks and persisted-spend exclusion remain internal storage invariants rather than a second Zally event stream.
- **OBS-6**: `Wallet::list_transaction_history(account_id, request)` lists mined activity through the first page's fully scanned block, newest first by height and then by transaction ID. Each entry reports the net change in zatoshis and the fee when known. Pages include scan and settlement heights. A replaced anchor returns `TransactionHistoryCursorStale` (`restartable`). Start a fresh listing to include later blocks or newly discovered activity below the anchor. Transparent history covers only observed activity. See [ADR-0010](../adrs/0010-account-transaction-history.md).
- **OBS-7**: `Wallet::observe_pending_receives(account_id, source)` returns a `PendingReceiveStream` of provisional shielded payments. Replace the set on each `Snapshot`, then apply `Added` and `Removed` by transaction, pool, and output index. A cursor that cannot resume triggers a fresh snapshot. Payments that entered and left during the gap may be absent. An unknown eviction reason can precede confirmation. Use canonical sync and the host's confirmation policy for credit. The wallet verifies network, encoding, and transaction ID before local trial decryption with the stored UFVK. It reports only external outputs, omits memos, and leaves balances, holds, and payment keys untouched. See [ADR-0012](../adrs/0012-mempool-read-boundary.md) decision 7 for recovery.

### Documentation and DX (DOC)

- **DOC-1**: Every public item has rustdoc. CI enforces with `RUSTDOCFLAGS='-D warnings'`.
- **DOC-2**: `examples/` directory contains cookbook entries: `open-wallet`, `exchange-deposit`, `payment-processor`, `custody-with-pczt`, `mining-payout`, `live-zinder-probe`. Each example compiles and runs.

### Integration experience (IX)

- **IX-1**: `WalletCapabilities` descriptor exposing typed feature flags; new capabilities are additive enum variants under `#[non_exhaustive]`.
- **IX-2**: Every error variant has a documented retry posture (`retryable`, `not_retryable`, `requires_operator`).
- **IX-3**: Examples are self-contained; each `examples/<name>/main.rs` runs end-to-end without external prerequisite shell scripts.

## ZIP compliance surface

Which ZIPs Zally implements directly, which it inherits through librustzcash, and which are out of scope.

### Implemented

- **ZIP-32**: Shielded HD wallets. Multi-account derivation under standard paths.
- **ZIP-200**: Network upgrade mechanism. Active branch ID consulted at transaction construction time.
- **ZIP-203**: Transaction expiry. `nExpiryHeight` set on every transaction.
- **ZIP-212**: `rseed` note plaintext encoding. Inherited from librustzcash.
- **ZIP-213**: Shielded coinbase plus 100-block maturity rule. Enforced at spending input selection.
- **ZIP-225**: v5 transaction format. The default on every supported network.
- **ZIP-244**: Non-malleable TxID. Tracked in wallet state; exposed via `WalletEvent` and `SendOutcome`.
- **ZIP-302**: Memo encoding (current 512-byte format). Encoded and decoded per spec.
- **ZIP-311**: Draft1 Sapling payment-disclosure production and verification. The proof algorithms follow the Draft ZIP; the explicitly versioned wire encoding is incubating because the ZIP has not specified one.
- **ZIP-315**: Wallet best practices. Explicit transparent shielding, trusted vs untrusted TXO accounting, confirmation-depth defaults aligned with the ZIP.
- **ZIP-316**: Unified Addresses, UFVKs, UIVKs. First-class address type; network-tagged UFVK and UIVK export and decoding (CORE-4, KEYS-4); seed-free wallets from an imported UFVK (CORE-9).
- **ZIP-218**: Per-block shielded limits after NU7. Proposals whose steps exceed a limit are refused before they are built, including a shielded sweep and its quote (SPEND-12, SPEND-14).
- **ZIP-219**: No new value enters the Sapling pool from NU8. Proposals that would deposit are refused before they are built (SPEND-15).
- **ZIP-317**: Conventional fee mechanism. librustzcash computes a shielded sweep's fee from the notes it spends (SPEND-14).
- **ZIP-320**: TEX addresses. Recognised as transparent recipients at the API boundary.
- **ZIP-321**: Payment request URIs. First-class `PaymentRequest` type, whose payments are paid together in one transaction (SPEND-13).
- **ZIP-401**: Mempool DoS protection. Submission retries respect mempool eviction.

### Reserved By Shape

- **ZIP-230**: v6 transaction format. Activates at NU6.3 for the Ironwood pool, ahead of ZIP-230's own drafted NU7/OrchardZSA scope. Transaction construction stays behind wallet/storage methods so a v6 path does not leak librustzcash internals.
- **ZIP-231**: Memo bundles. Memo API takes an opaque `Memo` value rather than exposing a Zally-owned memo enum.
- **ZIP-312**: FROST spend authorisation. PCZT signing stays in `zally-pczt`, separate from wallet sync and storage.

### Out of scope

- **ZIP-48**: Transparent multisig wallets.
- **ZIP-211**: Sprout pool sunset. Sprout is dead; Zally never deposits to Sprout. Sprout sweeps are out of scope.
- **ZIP-308**: Sprout-to-Sapling migration (see ZIP-211).

## Naming Priority

Priority order: specificity, vocabulary match, then brevity. Use the domain verb table and unit suffix rules before introducing a new naming pattern.
