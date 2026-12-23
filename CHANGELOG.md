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

This version does not support NU8, which is active on Mainnet from height
3,685,000 and on Testnet from height 4,726,000. From those heights, Zally still
scans compact blocks, but it cannot build a transaction the network accepts,
fetch a memo from a mined transaction, observe pending receives, or create or
verify a payment disclosure. `with_authenticated_scans` stops at a block that has
both shielded activity and a version 7 transaction. See
[network upgrade support](README.md#network-upgrade-support).

Existing wallet databases need no migration or rescan. The chain-event cursor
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
