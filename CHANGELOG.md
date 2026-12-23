# Changelog

## Unreleased

Use `ZinderChainSource::with_authenticated_scans(checkpoint)` to check the
shielded payment and spend data in each compact block before scanning it.
The checkpoint must come from an independent source and sit above the scan
range. The endpoint must retain full blocks and history proofs. A failed
verification stops the scan without recording progress. Ordinary sync is
unchanged.

Zally uses the Zinder 1.0.0-beta.1 SDK from crates.io for native `ChainIndex` reads.
The endpoint must run Zinder 1.0.0-beta.1 or later. Move the endpoint and Zally
together: the chain source refuses a Zinder 0.x endpoint with
`ChainSourceError::CapabilitiesUnavailable` before its first sync read, and Zally
0.3.0 cannot connect to a Zinder 1.0 endpoint. The Zcash Foundation serves the
native API at `https://wallet.zfnd.org` for Mainnet and
`https://testnet.wallet.zfnd.org` for Testnet. Hosts that pass their own handle to
`ZinderChainSource::from_chain_index` or `ZinderSubmitter::from_chain_index`
now pass an `Arc<dyn zinder_client::ChainIndex>` from `zinder-client = "=1.0.0-beta.1"`.
Hosts that connect with
`ZinderChainSource::connect_remote` need no code change. A type that implements
`ChainIndex` must also provide `network_upgrade_schedule` and the methods of the former
`EndpointBackedIndex` trait, and take `VisibleTipPin` where it took `ChainEpochPin`.

Zally now supports NU8, which is active on Mainnet from height 3,685,000 and on
Testnet from height 4,726,000. The wallet builds transactions that the network
accepts after the upgrade. It also reads version 7 transactions, so memo
retrieval, pending receives, and payment disclosures work for payments mined
under NU8.

From the NU8 heights, the network does not allow new value into the Sapling pool
(ZIP 219). Zally refuses such a payment, sweep, or shielding with the new
`ProposalRejectionKind::SaplingDepositForbidden`. Sapling notes stay spendable,
also to a Sapling address.

Zally cannot pay, receive, or spend the post-quantum outputs that NU8 adds. It
refuses a payment to a unified address whose only receiver is post-quantum with the
new `ProposalRejectionKind::RecipientAddressUnsupported`. An address that also has an
Orchard receiver is paid in Ironwood.

`with_authenticated_scans` still stops at a block that has both shielded activity and
a version 7 transaction. See
[network upgrade support](README.md#network-upgrade-support).

The first open migrates the wallet database, and you cannot downgrade. An older
Zally opens a migrated database without an error and then fails to read balances
and notes. Stop the wallet and [back up the
database](docs/runbooks/upgrade-wallet-database.md) before you upgrade. The
migration keeps accounts, addresses, notes, dispense holds, PCZT input locks, and
idempotency keys. Most wallets need no rescan.

A transparent output found below the wallet's birthday now lowers the birthday to that
output's height. This can happen during the upgrade, or later whenever the wallet
refreshes its transparent outputs. The next syncs scan the added blocks. Until they
finish, the fully scanned height drops, transaction history omits newer entries, and
pending broadcasts wait longer for a verdict. Shielded notes stay spendable, except for
short periods while the wallet scans the newest blocks. The balance then reads 0 and
payments fail; retry them after the next syncs. See
[rescans below the birthday](docs/runbooks/upgrade-wallet-database.md#rescans-below-the-birthday).

These behaviors also change with the new librustzcash releases:

- Fees are lower. The ZIP 317 marginal fee is 1,000 zatoshis instead of 5,000 from
  Mainnet height 3,590,000 and Testnet height 4,465,026. Read the fee from the
  proposal or the send outcome instead of assuming an amount.
- `ProposalRejectionKind::TransactionTooLarge` now applies above 320,000 bytes, the
  size nodes relay by default (ZIP 273). It applied above the 2,000,000-byte block
  size before. Sweep a pool with many notes only after consolidating them.
- The wallet runs out of transparent addresses sooner. A payment now settles only
  after 100 confirmations; before, mining it was enough. Only a settled payment to an
  address issued after the last settled one makes room for a new address. When the gap
  limit is reached, `derive_next_address_with_transparent` and TEX payments, which
  each use a one-time address, fail with the new
  `StorageError::TransparentGapLimitReached`. The call works again once such a payment
  settles; one to an older address does not help. If you give each deposit its own
  transparent address, use shielded addresses from `derive_next_address`, which have
  no such limit, or raise `TransparentGapLimit::external`. Raise
  `TransparentGapLimit::ephemeral` if you send many TEX payments. Keep a raised limit
  when you restore the wallet from its seed, or the restore can miss funds on later
  addresses.

Custom stores should implement the new `WalletStorage::commitment_tree_roots_at`. Its
default checks only the newest scanned blocks against the chain, not older ranges
that the wallet scans later.

Hosts that use these APIs must change code:

- Build a custom `Network::Regtest` table with `LocalNetwork::new`, which takes the
  upgrades in order and returns an error for an unordered table. A serialized
  Regtest network with unordered heights no longer deserializes. The new `nu8` field
  is optional.
- Code that exchanges librustzcash types with Zally must move to the same releases,
  such as `zcash_client_backend` 0.26, `zcash_keys` 0.18, `zcash_protocol` 0.12, and
  `pczt` 0.11. Zally and `zinder-client` now share one set.

The chain-event cursor
that a wallet saved from a Zinder 0.x endpoint is not valid on a 1.0 endpoint. The sync driver
discards it, replays the events the endpoint retains, and rewinds only blocks
that left the chain. Hosts that read chain events and store the cursor
themselves receive `ChainSourceError::ChainEventCursorInvalid`. Discard the
cursor and subscribe from `ChainEventStreamStart::EarliestRetained`.

Hosts that store mempool-event cursors must discard them when they move from a
Zinder 0.x endpoint. Zinder reports a cursor it does not recognize without a
typed reason, so Zally returns a retryable `ChainSourceError::Indexer` error
instead of `MempoolCursorInvalid`, and retrying never succeeds. Read a fresh
mempool snapshot and subscribe from its start. `Wallet::observe_pending_receives`
keeps its cursor in memory and needs no change.

The sync driver also recovers when an operator rebuilds the endpoint's Zinder
store. Zinder reports this as `STORE_REPLACED`, which Zally now returns as
`ChainSourceError::ChainEventCursorInvalid` instead of an `Indexer` error with a
`requires_operator` posture.

A new wallet can start from a tree state proven against a block you trust,
such as a checkpoint your host ships. Enable the new `zinder-history-proofs`
feature on `zally-wallet` or `zally-chain`, and pass
`ZinderChainSource::with_history_anchor(trusted_anchor)` to
`WalletBuilder::create`, `WalletBuilder::open_or_create_account`, or
`Wallet::reset_to_birthday`. That source returns a tree state only after a
Zinder history proof links it to the anchor. Otherwise the call fails, and
`WalletBuilder::create` seals no seed. Use an anchor above the birthday and
pass that source to `Wallet::scan_pending_birthday` after setup or reopening.
If the block, a pool root, or a tree size disagrees, the scan rolls back.
SQLite keeps the birthday pending across restarts. If two calls overlap,
only one can commit the scan. Until the check succeeds, the wallet refuses
ordinary sync and transparent UTXO refresh. Use a separate source for live
sync. Custom stores opt in through `WalletStorage::checked_birthdays` and
implement `CheckedBirthdayStorage` and `WalletStorage::scan_blocks_to_state`.
Unsupported stores refuse verified setup before any seed is sealed.
`ZinderChainSource::verified_tree_state_at` proves a single tree state.

On Regtest, proofs are checked against the activation heights in your
`Network::Regtest` value.

`ChainSourceError::HistoryAnchorNotAbove` reports a requested tree state at or
above the anchor, and `ChainSourceError::HistoryAnchorUnavailable` an anchor the
endpoint does not serve. A history proof or tree state that fails verification
returns `ChainSourceError::Indexer` with a `requires_operator` posture. Sources
without an anchor behave as before.

## 0.3.0

Zally uses the Zinder 0.29.0 native WalletQuery SDK. Hosts that construct an
`EndpointBackedIndex` for `ZinderChainSource::from_chain_index` or
`ZinderSubmitter::from_chain_index` must use `zinder-client = "=0.29.0"`.
Align `zinder-core` to 0.29.0 wherever you exchange its types with Zally.
To connect by URL, use the same endpoint and network with
`ZinderChainSource::connect_remote`. Use Rust 1.100 or later and a Zinder
endpoint that supports native contract revision 8 or later. Move all Zally
Git dependencies to `tag = "v0.3.0"` together.

After restarting on a quiet chain, the sync driver can confirm an already
caught-up wallet by checking its stored tip against the chain. Faucet and
other hosts that gate payouts on a fresh sync observation can resume at the
verified tip without waiting for a new block.

### SQLite security

The bundled SQLite remains affected by RUSTSEC-2026-0459. A wallet process can
disclose memory when it opens a database and write-ahead log that an
untrusted party could write. Keep both files in a directory writable only
by the wallet operator and avoid opening untrusted copies.
[RustSec advisory](https://rustsec.org/advisories/RUSTSEC-2026-0459.html)

The owner approved a one-release exception for Zally v0.3.0 and the locked
`libsqlite3-sys` 0.35.0. Run `python3 scripts/check-dependencies.py` from a
full checkout to report the standard result and recheck all policies with
that advisory excepted. The exception expires when the checkout contains
the v0.3.0 tag or a workspace crate changes version.

## 0.2.3

Zally now uses the Zinder 0.23.0 native WalletQuery SDK. Use Rust 1.100 or later
and a Zinder endpoint that supports native contract revision 8 or later.
The wallet database schema is unchanged. Move every Zally Git dependency to
`tag = "v0.2.3"` together.

If your application pins librustzcash crates directly, align
`zcash_primitives` with 0.31.1 and `zcash_transparent` with 0.11.1 before
updating the tag.

Hosts using `ZinderChainSource::connect_remote` can keep their existing
endpoint and network configuration. If your host passes an existing
`EndpointBackedIndex` to `ZinderChainSource::from_chain_index` or
`ZinderSubmitter::from_chain_index`, build the handle with
`zinder-client = "=0.23.0"`. Rust treats a handle from an earlier SDK as a
different type. Align `zinder-core` to 0.23.0 wherever you exchange its types
with Zally.

The dependency refresh also updates rustix to 1.1.6, which fixes an
uninitialized-memory issue in extended attribute reads.
[RustSec advisory](https://rustsec.org/advisories/RUSTSEC-2026-0486.html)

The [Regtest lifecycle procedure](docs/runbooks/live-test-setup.md#native-wallet-lifecycle-conformance)
covers wallet creation, restore, persisted state across process restarts, and
the same shielding transaction through submission, mining, and scanning.
The [public Testnet probe](docs/runbooks/live-test-setup.md#public-testnet)
checks connectivity, wallet synchronization, and settled tree state.

### Bundled SQLite advisory

The wallet still bundles `libsqlite3-sys` 0.35.0 through the
`zcash_client_sqlite` 0.23.0 dependency cohort. SQLite can disclose local
process memory when opening a database and its WAL that an untrusted party
could write. Keep wallet databases and WAL files in directories writable only
by the wallet operator and avoid opening untrusted copies. The bundled copy
remains affected. [RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459)

The v0.2.3 release used a one-release policy exception for this advisory
and the locked `libsqlite3-sys` 0.35.0. The exception expired when v0.2.3
was tagged. A compatible published release of the wallet SQLite cohort is
needed to retire the exception script.
[Upstream coordination](https://github.com/zcash/librustzcash/issues/3276)

## Earlier releases

See [GitHub Releases](https://github.com/gustavovalverde/zally/releases) for
changes and upgrade notes for v0.2.2 and earlier.
