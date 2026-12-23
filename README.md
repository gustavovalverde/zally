# Zally

Typed Rust library for headless server-side Zcash wallets.

Zally is an in-process Rust dependency for server applications that need wallet capability without running a wallet daemon. It uses librustzcash for Zcash protocol machinery and exposes Zally-owned types for wallet lifecycle, chain reads, transaction submission, seed sealing, PCZT workflows, and observable sync state.

## Capabilities

- Typed wallet API for create, open, sync, status, address derivation, spend, shield, PCZT, and payment-disclosure flows.
- Network-tagged public types for addresses, balances, accounts, transactions, and chain heights.
- Seed sealing through `SeedSealing`, with age-encrypted file sealing as the default implementation.
- Pluggable `ChainSource`, `Submitter`, and `WalletStorage` boundaries, plus an optional `MempoolSource` read plane for unmined transactions.
- Structured wallet events, sync snapshots, metrics snapshots, retry posture, and circuit-breaker state.
- ZIP-311 Draft1 Sapling payment disclosures plus an explicitly nonstandard Zally Ironwood profile, ZIP-302 memo guards, ZIP-316 Unified Addresses, ZIP-317 conventional fees, ZIP-320 TEX recognition, and ZIP-321 payment requests.

## Validation gate

Every change must pass:

```sh
cargo fmt --all --check
cargo check --workspace --all-targets --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo nextest run --profile=ci
RUSTDOCFLAGS='-D warnings' cargo doc --workspace --all-features --no-deps
python3 scripts/check-dependencies.py
cargo machete
```

Live-node tests (T3) run on demand:

```sh
ZALLY_TEST_LIVE=1 ZALLY_NETWORK=regtest cargo nextest run --profile=ci-live --run-ignored=all
```

`cargo deny check` reports RUSTSEC-2026-0459 for the bundled SQLite. Run the
dependency script from a full checkout to apply the [temporary exception](docs/adrs/0006-librustzcash-ironwood-version-floor.md).
It ends at 2027-01-13 00:00 UTC or when any workspace crate
leaves version 0.3.0, whichever comes first. Any other policy failure still
fails the command. The bundled SQLite remains affected. Keep each wallet
database and its write-ahead log in a directory that only the wallet operator
can write.

## Integrate Zally

Use the same [Git release tag](https://github.com/gustavovalverde/zally/releases)
for each Zally crate in your application's `Cargo.toml`. Enable `zinder` on
`zally-wallet` for the native Zinder wallet transport. Cargo pulls the Zinder 1.0.0-beta.1
SDK from crates.io, and the endpoint must run Zinder 1.0.0-beta.1 or later. The [live
Testnet probe](docs/runbooks/live-test-setup.md#public-testnet) syncs an unfunded
wallet and reads a settled tree state from the Zcash Foundation's public native
server or an endpoint that you supply. Its [source](crates/zally-wallet/examples/live-zinder-probe/main.rs)
shows how to open the chain source, use age sealing and SQLite, and create and
sync a wallet.

The following workflows are available on this branch. Check the release notes
for your chosen tag before using them in a deployed application.

| Operator task | Wallet calls | What to check |
|---|---|---|
| [Monitor an account without its seed](docs/adrs/0008-seed-free-ufvk-wallets.md) | `export_ufvk`, then `Wallet::ufvk_builder` on the monitor | A full viewing key reveals past and future activity. Protect it in transit and at rest. |
| [Observe pending receipts](docs/adrs/0012-mempool-read-boundary.md) | `observe_pending_receives` | A receipt can disappear from the mempool and still be mined. Apply your confirmation policy after sync. |
| [Read a deposit memo](docs/adrs/0011-shielded-receive-memo-retrieval.md) | `get_shielded_receive_memo` for a local read, `sync_shielded_receive_memo` to fetch it | A fetch reveals the transaction ID to the source and requires retained transaction bytes. |
| [Reconcile mined activity](docs/adrs/0010-account-transaction-history.md) | `list_transaction_history` | Use the page's scan height. Restart at the first page if a reorg invalidates the cursor. |
| [Pay a batch](docs/adrs/0009-one-transaction-payment-requests.md) | `propose_payment_request`, then `send_payment_request` | Recipients share a transaction. Give each distinct request its own idempotency key. |
| [Sweep a shielded pool](docs/adrs/0014-shielded-sweeps-pay-an-approved-quote.md) | `propose_shielded_sweep`, then `send_shielded_sweep` | Approve the complete quote. Active reservations block the sweep, and locked notes stay behind. |

### Network upgrade support

Zally supports network upgrades through NU8. NU8 is active on Mainnet from
height 3,685,000 and on Testnet from height 4,726,000. These limits apply from
those heights:

- A payment cannot add value to the Sapling pool. Paying a Sapling address works
  only when Sapling notes cover the payment. Any other payment, sweep, or
  shielding into Sapling fails with
  `ProposalRejectionKind::SaplingDepositForbidden`. Ask the recipient for a
  unified address with an Orchard receiver, which Zally pays in Ironwood.
- A source with `with_authenticated_scans` stops at a block that has both
  shielded activity and a version 7 transaction, because Zinder 1.0.0-beta.1
  cannot prove that block's contents. `with_history_anchor` still works there. It
  checks the tree states around the scan, but not each transaction.
- Zally reads version 7 transactions but builds version 6 ones. It cannot pay,
  receive, or spend post-quantum outputs. A payment to a unified address whose only
  receiver is post-quantum fails with
  `ProposalRejectionKind::RecipientAddressUnsupported`. Ask the recipient for an
  address that also has an Orchard receiver.

A transaction signed before an upgrade activates cannot be mined after it. The
wallet reports a pending one as unmineable and frees its idempotency key, so you
can send the payment again under the same key.

### Verify the first wallet scan

Enable `zinder-history-proofs` on `zally-wallet` and supply a checkpoint
from an independent source. Choose a checkpoint above the birthday and a
birthday after Heartwood. Decide which scan data the wallet should check.

- `chain.clone().with_history_anchor(checkpoint)?` checks the tree states
  around a scan. SQLite compares the scanned roots and sizes before committing.
- `chain.clone().with_authenticated_scans(checkpoint)?` also checks each
  shielded transaction's position, ID, nullifiers, commitments, ephemeral keys,
  and ciphertext prefixes. This requires a Zinder store with full blocks and
  light client proofs. Missing evidence stops the scan.

Use the chosen source for account setup, back up the mnemonic, and call
`wallet.scan_pending_birthday(&birthday_chain).await?` with that source.
A pending birthday survives a restart. Recreate the source with the same
verification choice on reopen. Ordinary sync still trusts its live endpoint.

The [verified setup guide](docs/runbooks/live-test-setup.md#verified-tree-states)
covers both RocksDB and PostgreSQL. Ordinary Zally sync needs additional
wallet capabilities.

## Documentation

Start here:

- [Public interfaces](docs/architecture/public-interfaces.md): the vocabulary spine. Naming rules, error vocabulary, type conventions, config rules, capability surface, ZIP coverage. Read before writing any public type.
- [ADR-0001](docs/adrs/0001-workspace-crate-boundaries.md): workspace crate boundaries.
- [Documentation index](docs/README.md): architecture, reference, and runbook index.

## License

MIT. See [LICENSE](LICENSE).

## Contributing

Install Rust with rustup, then clone the repository. Cargo selects the version
in `rust-toolchain.toml`. Install cargo-nextest, cargo-deny, and cargo-machete
to run the [validation gate](#validation-gate). Include `--all-features` in
the nextest command to exercise the optional Zinder backend. The release policy
script and external consumer build use Python 3.11 or later.

For a dependency update, change the manifest and lockfile together. The
[compatibility workflow](.github/workflows/compatibility.yml) checks the
dependency policy, compares public Rust types against the base revision, and
compiles Zinder's wallet consumer against your checkout. The
[dependency policy ADR](docs/adrs/0006-librustzcash-ironwood-version-floor.md)
explains which Zcash crates move together.

The optional [live Testnet reads](docs/runbooks/live-test-setup.md#public-testnet)
run only when the repository Actions variable `ZINDER_TESTNET_ENDPOINT` is set.
Use a public native Zinder address without credentials.

See [AGENTS.md](AGENTS.md) for pull request conventions and the
[changelog](CHANGELOG.md) for changes and upgrade instructions by tag.

### Release

Update all workspace crate versions, the lockfile, and the changelog together.
Once the release PR is reviewed and the required checks pass on the merged
commit, create a signed annotated tag at that commit. Publish the tag with
its changelog entry in GitHub Releases and verify that an external Cargo
project can build against the published tag.
