# Runbook: Live-Test Setup

## Purpose

Run Zally's live-test suite against a Zcash node. Live tests are gated behind environment variables and `#[ignore]`d by default, so a developer machine without infrastructure never touches a real chain.

## Why this exists separately from the default gate

The default validation gate (`cargo nextest run --profile=ci`) only runs in-process tests against the `MockChainSource` and `MockSubmitter` fixtures. Live tests need:

- An always-on, network-reachable Zcash node (Zebra or zcashd) on regtest, testnet, or mainnet.
- A chain-read backend that fronts the node (Zally's default `ChainSource` implementation reads from a running zinder pair).
- Credentials wired through environment variables (sensitive leaves never come from `ZALLY_*` env vars on the wallet side; the live-test runner is the only consumer).
- An additional `--run-ignored=all` flag so `#[ignore]` tests execute.

## Native wallet lifecycle conformance

Zally reads the native `ChainIndex` gRPC service through `zinder-client`.
[Select the development SDK](../../README.md#build-with-the-development-zinder-sdk)
before running the Cargo commands below. The published 0.41.0 packages
lack the proof interface.
Use Rust 1.100 or later and a server at native contract revision 20 or later.
Hosts that connect with `ZinderChainSource::connect_remote` supply the endpoint
and network. The endpoint must serve native `WalletQuery`. The Zcash Foundation
does not host a native `WalletQuery` endpoint, and its [public Zinder
hosts](https://github.com/ZcashFoundation/zinder/blob/v0.41.0/docs/reference/public-endpoints.md)
serve only the lightwalletd protocol, which Zally does not use. Run your own
Zinder deployment with the `wallet` preset or use another operator's native
endpoint. Hosts that pass their own
`ChainIndex` handle to `from_chain_index` on the chain source or submitter must
use the same SDK checkout as the adapter.

Run the funded conformance test only against a disposable Regtest node. It spends
one mature coinbase derived from the harness's public test seed `[0x42; 32]`
(account 0, external child 0), then mines blocks. Its activation schedule comes
from the node's `getblockchaininfo`; Ironwood must be active. The node must expose
`generate`, `getaddressutxos`, `gettxout`, and `getrawtransaction`. The native query
endpoint must expose the corresponding chain, mempool, and broadcast capabilities.

```sh
ZINDER_ENDPOINT=http://127.0.0.1:32402 \
ZALLY_TEST_NODE_JSON_RPC_ADDR=http://127.0.0.1:32432 \
scripts/verify-zinder-wallet.sh
```

For basic authentication, supply `ZALLY_TEST_NODE_RPC_USER` and
`ZALLY_TEST_NODE_RPC_PASSWORD` through the environment. The harness never prints
these credentials or its generated mnemonic. It creates fresh temporary wallet
paths and seals the seed with age.

The isolated nextest process asserts account creation, transparent funding,
Ironwood self-send discovery, fresh-database restore from the same seed, retained
balances and notes after wallet reopen, resumed sync onto a new block, public
wallet pending-input observation before shielding is mined, mined status and
wallet receive discovery, PCZT abandonment, and a proven, signed PCZT payment. The final PCZT also supplies
an Ironwood disclosure that the harness verifies against the mined transaction.
The campaign send, pending, mined, and scanned steps refer to the same transparent
shielding transaction: its returned ID matches a pending input ledger entry and
the mined Ironwood receive. The additional shielded send has node RPC mempool
evidence only. Zally has no public shielded-pending read method. Its epoch-pinned
transaction status lookup deliberately excludes the live mempool, preserving
canonical absence semantics.

The actual suite order is create, transparent funding, shielding and discovery,
restore, PCZT abandonment, send and pending observation, mining and receive
scanning, PCZT payment and disclosure verification, wallet reopen, and resumed
sync. `scripts/zinder-wallet-lifecycle.py` adapts this suite to the shared Zinder
lifecycle runner: `prepare` runs the suite once, and subsequent step commands
read its assertions. Reader order does not change the suite's execution order.
Set `restart_scope` to `process-restart` in that runner's case manifest.

The suite closes the first wallet and launches a subprocess that opens the
sealed database, asserts its persisted state, and exits. After its successful
exit, the parent mines a new block and starts a second subprocess that opens
the same database and syncs that block. The parent then reopens the database
and verifies progress onto another newly mined block. Reports retain distinct
process IDs and the actual persisted heights.

The schema v2 adapter hashes independently observed transaction IDs from the
send outcome, pending wallet row, canonical mined response, and scanned wallet
note. It also records independent database, public account, and recovered
activity fingerprints for restore. Validation uses always-on checks, including
when Python runs with optimization.

For the orchestrated adapter, install `strace` and use explicit loopback IPv4
URIs with ports for the native endpoint and control node. It traces connection
syscalls across the wallet test process tree, excluding build tools. It requires
a connection to the configured
native endpoint, and rejects other network peers except the control node.
Reports distinguish the configured URI from this observed process trace and
retain its SHA-256. Set `ZALLY_TEST_LIFECYCLE_ARCHIVE` to a new private directory
to retain sanitized observations and the connection trace after runner cleanup.

Abrupt process termination and crash recovery require separate evidence.
Sapling and Orchard funded sends,
reorg recovery, Testnet spending, and public-network funds are outside this
Regtest command's coverage.

## Profiles

The repo defines two nextest profiles:

| Profile | Purpose |
|---------|---------|
| `ci` | Default profile; in-process tests only. |
| `ci-live` | Long-running profile that runs `#[ignore]` tests in serial against a live node. |

## Regtest (recommended for local iteration)

1. Bring up or reuse a Zebra regtest node. The local Z3 stack exposes JSON-RPC on `127.0.0.1:29232`.
2. Bring up or reuse a `zinder-ingest` + `zinder-query` pair for that node. See [Bringing up a Regtest Zinder chain source](#bringing-up-a-regtest-zinder-chain-source).
3. Verify readiness:

   ```sh
   curl -sS --fail http://127.0.0.1:9105/readyz
   curl -sS --fail http://127.0.0.1:9106/readyz
   ```

4. Run:

   ```sh
   ZALLY_TEST_LIVE=1 \
     ZALLY_NETWORK=regtest \
     ZINDER_ENDPOINT=http://127.0.0.1:9102 \
     cargo nextest run --profile=ci-live --features zinder --run-ignored=all
   ```

## Public Testnet

The probe needs a native `WalletQuery` Testnet endpoint. To run your own node
and indexer, follow the [Zinder Testnet deployment
guide](https://github.com/ZcashFoundation/zinder/blob/v0.29.0/docs/runbooks/deploying.md#quickstart-with-docker-compose).
Wait for the native query reader to become ready. Its native address is
`http://127.0.0.1:19102` in the Compose quickstart. To use another operator's
endpoint, use its native `WalletQuery` address instead.

```sh
export ZINDER_ENDPOINT=http://127.0.0.1:19102
export ZALLY_NETWORK=testnet
cargo run --locked -p zally-wallet --features zinder --example live-zinder-probe
```

The example creates a temporary, unfunded wallet. Look for
`live_zinder_sync_outcome` with a scanned height and `live_zinder_tree_state`
with the height of a settled block. To test the reorg window and read a short
compact-block range from the same endpoint, run:

```sh
ZALLY_TEST_LIVE=1 cargo nextest run --locked -p zally-chain --features zinder \
  --test live_zinder_source --profile=ci-live --run-ignored=only --no-tests=fail
```

The hosted compatibility workflow runs these two reads in its optional
`Public Testnet reads` job. The job reads the endpoint from the repository
Actions variable `ZINDER_TESTNET_ENDPOINT`, which must name a public native
`WalletQuery` Testnet endpoint that accepts requests without credentials, such
as `https://testnet-wallet.example.com:443`. Actions variables are not secrets,
and the endpoint can appear in workflow logs, so never put credentials in it.
When the variable is unset or empty, the job is skipped and every other check
still runs.

To fund an embedded wallet and follow one payment to settlement,
use the [Zspend Testnet walkthrough in Zpay](https://github.com/gustavovalverde/zpay/blob/5cc13dd7eb9d9b6b36455272ac367fdda87de196/docs/runbooks/zspend-testnet-payment.md).

## Mainnet (gated behind explicit acknowledgement)

Mainnet runs require an extra acknowledgement environment variable on top of `ZALLY_TEST_LIVE=1`.
Before running the command, export `ZINDER_ENDPOINT` with the native
`WalletQuery` address of a Mainnet Zinder deployment.

```sh
ZALLY_TEST_LIVE=1 \
  ZALLY_TEST_ALLOW_MAINNET=1 \
  ZALLY_NETWORK=mainnet \
  cargo nextest run --locked -p zally-chain --features zinder \
    --test live_zinder_source --profile=ci-live --run-ignored=only
```

This command reads the chain tip, compact blocks, and the reorg window through the native client.

## Verified tree states

Use an independently trusted block **above the wallet birthday**. The server
must already serve that block. For a single historical read, use
`ZinderChainSource::verified_tree_state_at`. For a new or rebuilt wallet,
use the same source for both steps.

Choose `let birthday_chain = chain.clone().with_history_anchor(checkpoint)?;`
to check the two tree states around a scan. To verify the shielded scan data
too, use `let birthday_chain = chain.clone().with_authenticated_scans(checkpoint)?;`.
Use the same choice whenever you reopen a wallet. The SQLite record preserves
the pending birthday and its predecessor hash. It does not store the host's
choice of verification mode.

1. Pass `&birthday_chain` to
   `WalletBuilder::create`, `WalletBuilder::open_or_create_account`, or
   `Wallet::reset_to_birthday`. Account setup checks the tree state one block
   before the birthday and records the tree sizes.
2. Back up a new mnemonic before the next network call. Call
   `wallet.scan_pending_birthday(&birthday_chain).await?` to install the
   frontiers. Zinder supplies one proof for both boundary states. The wallet
   reads them under one pin. SQLite commits the scan only when the block,
   each pool's root, and its tree size match the end state. A mismatch leaves
   the birthday pending. ZIP 221 commits to the roots. Comparing sizes separately
   checks that the scan used the same leaf positions as the downloaded frontiers.

Call `scan_pending_birthday` again after reopening. If setup is complete, the
call returns `None` without fetching blocks. If two calls overlap, only the one
that commits the scan returns `Some(outcome)`. A retry leaves any later work in
the live scan queue alone. While the check is pending, the wallet refuses
ordinary sync, an unchecked reset, and transparent UTXO refresh.

A wallet created without a proof also returns `None`. Passing an anchored source
to `open_or_create_account` does not verify earlier scans.

A busy source or expired pin can restart setup once with the same anchor.
Reset also respects the wallet's retry policy.

If the endpoint reports `HistoryAnchorUnavailable`, first check whether it has
reached the anchor height. If an independent source confirms a reorg displaced
the anchor, obtain a new trusted checkpoint above the birthday. Never let the
endpoint choose the replacement. Call `scan_pending_birthday` with the new
anchored source. This works even when the birthday block changed, provided
its parent is still the block recorded during setup.

If the parent also changed, the scan returns `ScanStateMismatch` for
`prior.block_hash`. Verify the replacement chain before rebuilding.
`wallet.reset_to_birthday(&new_source).await?` rebuilds derived chain state
and keeps the payment ledger. Complete setup with
`wallet.scan_pending_birthday(&new_source).await?` before ordinary sync.

Enable `zinder-history-proofs` on `zally-wallet` or `zally-chain`. The endpoint
must advertise `chain.read.history_proof_v1`, `chain.read.tree_state_at_height_v2`,
and `chain.read.visible_tip_pin_v1`. A Zinder reader advertises the history proof
only when its canonical store was built with `storage.light_client_proofs`.

Authenticated scans also require `chain.read.compact_block_range_v3` and
`chain.read.compact_block_witnesses_v1`. The latter requires both
`storage.full_blocks = true` and `storage.light_client_proofs = true` on
RocksDB or PostgreSQL. Every range must start after Heartwood and end below
the checkpoint. For a dense range the wallet can verify a shorter prefix
and leave the rest queued. A failed check never switches to a weaker mode.

This checks the fields that the wallet uses to find shielded notes and spends,
including ciphertext prefixes and nullifiers. It excludes transparent history,
fees, and full memos. The host still chooses a trusted checkpoint and the
source of live updates. ZIP 221 does not independently prove absolute tree sizes.

For account creation, the source also needs `chain.read.visible_tip_block_v1`.
A `ChainIndex` reader can support account creation and the first queued scan
without a wallet index or chain events.

Setup checks `chain.read.compact_block_range_v2` and
`chain.read.compact_block_ironwood_v2` before the wallet seals a seed.
Both RocksDB and PostgreSQL can serve the proof and both scan boundaries.

For `Wallet::sync` and `SyncDriver`, switch to a source that supports ordinary
wallet sync. Zally's unanchored Zinder source also requires chain events and
`wallet.address.transparent_unspent_outputs_v2`. A PostgreSQL reader serves
only `ChainIndex`, so use a separate endpoint with `WalletIndex` for this
step. With a RocksDB wallet endpoint that offers both services, keep an
unanchored clone for sync.

A fixed anchor cannot prove the live tip. Ordinary sync trusts the endpoint
for subsequent tree states. Proofs do not certify transaction completeness
or chain selection.

Set the following test inputs independently of the endpoint.

- Set `ZALLY_TEST_TRUSTED_ANCHOR_HEIGHT` and `ZALLY_TEST_TRUSTED_ANCHOR_HASH`
  to the height of a trusted block and its hash as `getblockhash` prints it.
- `ZALLY_TEST_TREE_STATE_HEIGHT` selects the state to prove, at or after
  Heartwood and below the anchor. The chain test defaults to one block
  below the anchor. The wallet test requires at least two blocks of
  separation and defaults to two. The account birthday is one block above
  the chosen tree state.
- The chain test optionally compares the proven hash with
  `ZALLY_TEST_EXPECTED_TREE_STATE_HASH` in the same format as `getblockhash`.
- On Regtest, list each activation in `ZALLY_TEST_REGTEST_ACTIVATIONS`
  as `upgrade=height`, separated by commas. Use `overwinter`, `sapling`,
  `blossom`, `heartwood`, `canopy`, `nu5`, `nu6`, `nu6_1`, `nu6_2`,
  `nu6_3`, and `nu7`. Repeated upgrades are rejected. Omitted upgrades
  never activate.

On Mainnet and Testnet, the proof is checked against the schedule bundled with
`zinder-client`. On Regtest, it is checked against the activation heights in
`Network::Regtest`, which the tests build from `ZALLY_TEST_REGTEST_ACTIVATIONS`.
These heights must match the node's.

The `zally-chain` test proves the tree state with the one-off read and with a
source that has an anchor, and checks that both return the same state:

```sh
ZALLY_TEST_LIVE=1 \
  ZALLY_NETWORK=regtest \
  ZINDER_ENDPOINT=http://127.0.0.1:9102 \
  ZALLY_TEST_REGTEST_ACTIVATIONS=overwinter=1,sapling=1,blossom=1,heartwood=1,canopy=1,nu5=2,nu6=2 \
  ZALLY_TEST_TRUSTED_ANCHOR_HEIGHT=48 \
  ZALLY_TEST_TRUSTED_ANCHOR_HASH="${TRUSTED_BLOCK_48_HASH:?set the trusted hash of block 48}" \
  cargo nextest run --locked -p zally-chain --features zinder-history-proofs \
    --test acceptance -E 'test(/^live::verified_tree_state::/)' --profile=ci-live --run-ignored=only --no-tests=fail
```

The `zally-wallet` test creates an account in throwaway storage with a
fresh seed. It scans the birthday block, compares the stored hash and
every nonempty pool root against a second proof, resets the wallet to its
birthday, and repeats the scan and checks.

```sh
ZALLY_TEST_LIVE=1 \
  ZALLY_NETWORK=regtest \
  ZINDER_ENDPOINT=http://127.0.0.1:9102 \
  ZALLY_TEST_REGTEST_ACTIVATIONS=overwinter=1,sapling=1,blossom=1,heartwood=1,canopy=1,nu5=2,nu6=2 \
  ZALLY_TEST_TRUSTED_ANCHOR_HEIGHT=48 \
  ZALLY_TEST_TRUSTED_ANCHOR_HASH="${TRUSTED_BLOCK_48_HASH:?set the trusted hash of block 48}" \
  cargo nextest run --locked -p zally-wallet --features zinder-history-proofs \
    --profile=ci-live --run-ignored=only --no-tests=fail \
    -E 'test(account_starts_from_a_proven_birthday_tree_state)'
```

To test the authenticated scan on the same endpoint, use
`-E 'test(account_authenticates_the_birthday_block_before_scanning)'` in the
wallet command above. It exercises account creation, reopen, scan, and reset.

A pool with no commitments at the birthday has no root to compare. The test
logs `proven_birthday_roots_empty` when no pool had one.

Both tests also check two refusals:

- A forged anchor hash fails with `ChainSourceError::HistoryAnchorUnavailable`.
- A tree state at or above the anchor fails with
  `ChainSourceError::HistoryAnchorNotAbove`. In the wallet test, a birthday
  above the anchor refuses creation before any seed is sealed.

For Mainnet, set `ZALLY_NETWORK=mainnet` and `ZALLY_TEST_ALLOW_MAINNET=1`, and
use a checkpoint you trust as the anchor.

## Bringing up a Regtest Zinder chain source

Tests that exercise `ZinderChainSource` need a running `zinder-ingest` + `zinder-query` pair against the node above. The `live_zinder_source.rs` test target, the funded wallet proof, and the `live-zinder-probe` example all read `ZINDER_ENDPOINT` for the query process address.

Pre-requisites:

- A Zebra node reachable on the host, with `enable_cookie_auth` (or basic-auth) on its JSON-RPC port.
- A zinder workspace built locally so `zinder-ingest` and `zinder-query` can run.
- The Zally workspace built with `--features zinder`.

The `z3-regtest-zebra-1` container exposes regtest JSON-RPC on `127.0.0.1:29232` with `zebra:zebra` basic auth.

A minimal `.tmp/regtest.toml` for `zinder-ingest`:

```toml
[network]
name = "zcash-regtest"

[node]
source = "zebra-json-rpc"
json_rpc_addr = "http://127.0.0.1:29232"

[node.auth]
method = "basic"
username = "zebra"
password = "zebra"

[storage]
path = ".tmp/regtest.zinder-store"
```

This configuration keeps Zinder's default 100-block reorg window, which is enough for a Regtest chain the test mines itself. The funded round trip therefore disables the wallet's minimum-window check (`WalletOptions::minimum_source_reorg_window_blocks`); a deployment runs Zinder with `reorg_window_blocks` of at least 1,000 instead (see [Bootstrap an operator wallet](bootstrap-operator-wallet.md)).

Start the writer (`zinder-ingest tip-follow`):

```sh
rm -rf .tmp/regtest.zinder-store && mkdir -p .tmp/regtest.zinder-store
cargo run --release -p zinder-ingest --bin zinder-ingest -- \
  --config .tmp/regtest.toml \
  --ops-listen-addr 127.0.0.1:9105 \
  tip-follow
```

Start the wallet projector in a separate terminal. It owns the wallet primary; port 9101 is
its private control endpoint and is not a wallet API:

```sh
rm -rf .tmp/regtest.zinder-wallet .tmp/regtest.projector-canonical-secondary
cargo run --release -p zinder-projector --bin zinder-projector -- \
  --config .tmp/regtest.toml \
  --canonical-path .tmp/regtest.zinder-store \
  --canonical-secondary-path .tmp/regtest.projector-canonical-secondary \
  --wallet-path .tmp/regtest.zinder-wallet \
  --projector-control-listen-addr 127.0.0.1:9101 \
  --ops-listen-addr 127.0.0.1:9104
```

Start the native reader (`zinder-query`) in another terminal:

```sh
rm -rf .tmp/regtest.query-canonical-secondary .tmp/regtest.query-wallet-secondary
cargo run --release -p zinder-query --bin zinder-query -- \
  --config .tmp/regtest.toml \
  --canonical-primary-path .tmp/regtest.zinder-store \
  --canonical-secondary-root .tmp/regtest.query-canonical-secondary \
  --wallet-primary-path .tmp/regtest.zinder-wallet \
  --wallet-secondary-root .tmp/regtest.query-wallet-secondary \
  --ingest-control-addr http://127.0.0.1:9100 \
  --listen-addr 127.0.0.1:9102 \
  --ops-listen-addr 127.0.0.1:9106 \
  --node-json-rpc-addr http://127.0.0.1:29232
```

Verify Zally connects:

```sh
ZINDER_ENDPOINT=http://127.0.0.1:9102 ZALLY_NETWORK=regtest \
  cargo run -p zally-wallet --example live-zinder-probe --features zinder
```

Expected output: `live_zinder_tip_observed tip_height=<N>` then `live_zinder_sync_outcome scanned_to_height=<N>`.

## Funded Zinder wallet proof

The funded T3 wallet test proves the full library path:

1. Create a Zally wallet.
2. Derive a Unified Address with a transparent receiver.
3. Fund that receiver by spending a mature deterministic regtest coinbase.
4. Mine enough regtest blocks for transparent and shielded spends.
5. Let `SyncDriver` catch up through `ZinderChainSource`.
6. Shield the transparent UTXO into Ironwood through `Wallet::shield_transparent_funds`.
7. Send a payment through `Wallet::send_payment` and `ZinderSubmitter`.
8. Propose, prove, sign, extract, and submit an Ironwood PCZT.
9. Export its Zally Ironwood disclosure and verify its message-bound spend authority and recovered
   output against the mined transaction bytes.

It is regtest-only because it spends a mature regtest coinbase controlled by the testkit key.
It does not require Zallet or a separate funder wallet. The test derives regtest upgrade
activations from the running node so Zally's transaction builder matches the node's active
consensus branch. Using Ironwood avoids making this proof depend on the 32,256-block ZIP-212 grace
period that applies to a fresh Sapling regtest chain.

```sh
ZALLY_TEST_LIVE=1 \
  ZALLY_NETWORK=regtest \
  ZINDER_ENDPOINT=http://127.0.0.1:9102 \
  ZALLY_TEST_NODE_JSON_RPC_ADDR=http://127.0.0.1:29232/ \
  cargo nextest run --profile=ci-live --features zinder --run-ignored=all \
    -p zally-wallet funded_wallet_syncs_sends_and_submits_pczt_with_zinder
```

Set `ZALLY_TEST_NODE_RPC_USER` and `ZALLY_TEST_NODE_RPC_PASSWORD` together only when the
node requires basic auth.

To run the round trip under NU7, use Zebra 7.0.0 or later. Zebra 7 leaves NU5 through NU7
unset on Regtest, so set every upgrade the test needs explicitly, in activation order, and keep
any configured funding streams from overlapping:

```toml
[network]
network = "Regtest"

[network.testnet_parameters.activation_heights]
NU5 = 1
NU6 = 1
"NU6.1" = 1
"NU6.2" = 1
"NU6.3" = 1
NU7 = 1
```

The test reads the `NU7` row from `getblockchaininfo`, so Zally builds version 6 transactions
on branch `0x77190AD9` with the 120-block default expiry once the chain reaches that height.

Optional amount overrides:

- `ZALLY_TEST_SHIELDING_THRESHOLD_ZAT`: minimum transparent value to shield (default `1000000`).
- `ZALLY_TEST_SEND_ZAT`: integer zatoshis for each Zally-originated spend (default `10000`).

### Cross-wallet batch and sweep

Use this test to check receipt discovery, memo retrieval, and a return payment between
two disposable wallets. The sender shields its funds into Ironwood and pays two recipients
in one ZIP-321 transaction. The second wallet gets 70,000 zatoshis and a text memo. The
sender pays 20,000 zatoshis to its own address. The test checks the sender's balance
change against the external payment and the reported fee.

After mining, the second wallet retrieves the memo with
`Wallet::sync_shielded_receive_memo`. It sweeps its spendable balance back to the sender
and checks that the amount and fee match the quote. The test retries the batch before
mining and the sweep after mining. Each retry must return the original transaction and fee.

In addition to the funded test requirements above, the native `WalletQuery` endpoint must
retain mined transaction bytes. Otherwise the memo lookup fails with
`ChainSourceError::TransactionBytesUnavailable`. Each run spends one mature coinbase of the
public test seed and mines 130 blocks.

Run it only against a disposable Regtest node and Zinder deployment. Never point it at an
endpoint that serves production wallets. `scripts/verify-zinder-wallet.sh` and the lifecycle
adapter do not run this test.

```sh
ZALLY_TEST_LIVE=1 \
  ZALLY_NETWORK=regtest \
  ZINDER_ENDPOINT=http://127.0.0.1:9102 \
  ZALLY_TEST_NODE_JSON_RPC_ADDR=http://127.0.0.1:29232/ \
  cargo nextest run --locked --profile=ci-live -p zally-wallet --features zinder \
    --run-ignored=only -E 'test(batch_payment_to_second_wallet_is_swept_back)' --no-tests=fail
```

### Port allocation

| Network | Zebra RPC | ingest control | projector control | ingest ops | query gRPC | query ops |
|---------|-----------|----------------|-------------------|------------|------------|-----------|
| regtest | 29232     | 9100           | 9101              | 9105       | 9102       | 9106      |

### Operator notes

- Both `tip-follow` and `zinder-query` log structured events with `event="..."` keys; tail them through `jq` or grep.
- The `--ingest-control-addr` link from the reader to the writer lets the reader observe writer status; it is required for the query process to start.
- Wipe `.tmp/.../zinder-store` between runs when changing chain topology (a regtest reset, a network swap). The RocksDB store does not tolerate cross-chain reuse.

## Troubleshooting

| Symptom | Likely cause |
|---------|--------------|
| Tests skipped silently | `ZALLY_TEST_LIVE` not set, or `--run-ignored=all` missing. |
| `LiveTestError::MissingEnv` panic | Required env var not exported. |
| Cookie auth rejected | Regenerate the cookie; the node rewrites it on restart. |
| `LiveTestError::Refused` (mainnet) | `ZALLY_TEST_ALLOW_MAINNET=1` missing. |
| `incorrect consensus branch id` | The wallet, storage, or test signer is not using the running node's advertised regtest activations. |
