# Runbook: Live-Test Setup

## Purpose

Run Zally's live-test suite against a Zcash node. Live tests are gated behind environment variables and `#[ignore]`d by default, so a developer machine without infrastructure never touches a real chain.

## Why this exists separately from the default gate

The default validation gate (`cargo nextest run --profile=ci`) only runs in-process tests against the `MockChainSource` and `MockSubmitter` fixtures. Live tests need:

- An always-on, network-reachable Zcash node (Zebra or zcashd) on regtest, testnet, or mainnet.
- A chain-read backend that fronts the node (Zally's default `ChainSource` implementation reads from a running zinder pair).
- Credentials wired through environment variables (sensitive leaves never come from `ZALLY_*` env vars on the wallet side; the live-test runner is the only consumer).
- An additional `--run-ignored=all` flag so `#[ignore]` tests execute.

Public Mainnet and Testnet run NU8. Live runs there only read: they cover
compact-block sync and tree states, not spends, memos, or pending receives. To
spend under NU8, use the [funded wallet proof on
Regtest](#run-the-proof-under-nu8).

## Native wallet lifecycle conformance

Zally reads the native `ChainIndex` and `WalletIndex` gRPC services through
`zinder-client` 1.0.0-beta.1. Use Rust 1.100 or later and a server that runs
Zinder 1.0.0-beta.1 or later. Zally refuses a Zinder 0.x server with
`CapabilitiesUnavailable`, because Zinder 1.0 renamed several of the capabilities that sync needs.
Hosts that connect with `ZinderChainSource::connect_remote` supply the endpoint
and network. Use a Zcash Foundation [native
address](https://github.com/ZcashFoundation/zinder/blob/v1.0.0-beta.1/docs/reference/public-endpoints.md#native-api-addresses),
your own Zinder deployment with the `wallet` preset, or another operator's
native endpoint. A lightwalletd address serves a protocol that Zally does not use. Hosts that pass their own
`ChainIndex` handle to `from_chain_index` on the chain source or submitter must
pin `zinder-client = "=1.0.0-beta.1"` to match the adapter.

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
2. Bring up or reuse a Zinder server for that node. See [Bringing up a Regtest Zinder chain source](#bringing-up-a-regtest-zinder-chain-source).
3. Verify readiness:

   ```sh
   curl -sS --fail http://127.0.0.1:9108/readyz
   ```

4. Run:

   ```sh
   ZALLY_TEST_LIVE=1 \
     ZALLY_NETWORK=regtest \
     ZINDER_ENDPOINT=http://127.0.0.1:9102 \
     cargo nextest run --profile=ci-live --features zinder --run-ignored=all
   ```

## Public Testnet

The probe reads the Zcash Foundation's public native Testnet server. To run your
own node and indexer instead, follow the [Zinder Testnet deployment
guide](https://github.com/ZcashFoundation/zinder/blob/v1.0.0-beta.1/docs/runbooks/deploying.md#testnet-docker-compose-quickstart).
Wait for the native query reader to become ready, then use
`http://127.0.0.1:19102` as the endpoint.

```sh
export ZINDER_ENDPOINT=https://testnet.wallet.zfnd.org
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
Testnet endpoint that accepts requests without credentials, such as
`https://testnet.wallet.zfnd.org`. Actions variables are not secrets,
and the endpoint can appear in workflow logs, so never put credentials in it.
When the variable is unset or empty, the job is skipped and every other check
still runs.

To fund an embedded wallet and follow one payment to settlement,
use the [Zspend Testnet walkthrough in Zpay](https://github.com/gustavovalverde/zpay/blob/5cc13dd7eb9d9b6b36455272ac367fdda87de196/docs/runbooks/zspend-testnet-payment.md).

## Mainnet (gated behind explicit acknowledgement)

Mainnet runs require an extra acknowledgement environment variable on top of `ZALLY_TEST_LIVE=1`.
Before running the command, export `ZINDER_ENDPOINT` with the native address of
a Mainnet Zinder deployment, such as `https://wallet.zfnd.org`.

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
must advertise `chain.read.history_proof_v1`, `chain.read.tree_state_at_height_v1`,
and `chain.read.visible_tip_pin_v1`. A Zinder reader advertises the history proof
only when its canonical store was built with `storage.light_client_proofs`.

Authenticated scans also require `chain.read.compact_block_range_v1` and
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

Setup checks `chain.read.compact_block_range_v1` and
`chain.read.compact_block_ironwood_v1` before the wallet seals a seed.
Both RocksDB and PostgreSQL can serve the proof and both scan boundaries.

For `Wallet::sync` and `SyncDriver`, switch to a source that supports ordinary
wallet sync. Zally's unanchored Zinder source also requires chain events and
`wallet.address.transparent_unspent_outputs_v1`. A PostgreSQL `light-wallet`
deployment serves only `ChainIndex`, so use a separate endpoint with
`WalletIndex` for this step. With a `wallet` deployment that offers both
services, keep an unanchored clone for sync.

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

The SDK also checks each proven header's difficulty target and proof of work.
Zebra 8.0.1 mines Regtest blocks through `generate` without proof of work, so
these tests fail there with `HistoryVerificationFailed`. Use a node that solves
its Regtest blocks, or run the tests on Testnet with a settled block from an
independent source as the anchor.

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
Choose a birthday below the NU8 height. From NU8, the scan stops at a block that
has both shielded activity and a version 7 transaction.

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

Tests that exercise `ZinderChainSource` need a Zinder server with the `wallet` preset against the node above. The `live_zinder_source.rs` test target, the funded wallet proof, and the `live-zinder-probe` example all read `ZINDER_ENDPOINT` for its native address.

Prerequisites:

- A Zebra node reachable on the host, with basic authentication on its JSON-RPC port.
- Docker on Linux. To run without Docker, install the [release binary](https://github.com/ZcashFoundation/zinder/blob/v1.0.0-beta.1/docs/runbooks/deploying-on-a-vm.md#run-the-release-binary-without-docker), pass the same variables, and add `--data-dir` with an empty directory.

The `z3-regtest-zebra-1` container exposes regtest JSON-RPC on `127.0.0.1:29232` with `zebra:zebra` basic auth.

Start Zinder. One process supervises the writer, the wallet projector, and the native reader:

```sh
docker run --rm --name zinder-regtest --network host \
  -e ZINDER_NETWORK__NAME=zcash-regtest \
  -e ZINDER_NODE__JSON_RPC_ADDR=http://127.0.0.1:29232 \
  -e ZINDER_NODE__AUTH__METHOD=basic \
  -e ZINDER_NODE__AUTH__USERNAME=zebra \
  -e ZINDER_NODE__AUTH__PASSWORD=zebra \
  -e ZINDER_STORAGE__FULL_BLOCKS=true \
  -e ZINDER_STORAGE__LIGHT_CLIENT_PROOFS=true \
  ghcr.io/zcashfoundation/zinder:v1.0.0-beta.1 serve --preset wallet
```

The two storage settings let the endpoint serve [verified tree states](#verified-tree-states) and authenticated scans. They apply only to a new store. The store lives in the container and goes away when it stops, so each run indexes the chain from the start.

Zinder keeps a 1,000-block reorg window by default, which is also the minimum the wallet requires (see [Bootstrap an operator wallet](bootstrap-operator-wallet.md)).

Wait until `curl -sS --fail http://127.0.0.1:9108/readyz` succeeds.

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

#### Run the proof under NU8

This run spends on a chain where NU8 is active. Zebra enforces the NU8 rules, so
the proof fails if Zally commits to the wrong consensus branch. It needs Zebra
8.0.1 or later and a Zinder source checkout for the NU8 Regtest configuration.

1. Start a disposable node. The miner address belongs to the key the test spends
   from, so no other address works:

   ```sh
   docker run -d --name zally-nu8-zebra -p 127.0.0.1:48232:48232 \
     -v "${ZINDER_SOURCE:?set the Zinder checkout}/deploy/zebra/regtest-nu8.toml:/etc/zebrad/zebrad.toml:ro" \
     -e CONFIG_FILE_PATH=/etc/zebrad/zebrad.toml \
     -e ZEBRA_RPC__LISTEN_ADDR=0.0.0.0:48232 \
     -e ZEBRA_RPC__ENABLE_COOKIE_AUTH=false \
     -e ZEBRA_MINING__MINER_ADDRESS=tmDpFafuBHKGUYmuwLsrxWJrwcnSyzEEtYx \
     docker.io/zfnd/zebra:8.0.1
   ```

2. Mine past NU8, which this configuration activates at height 110. Spending a
   coinbase output takes 100 more blocks:

   ```sh
   for _ in 1 2 3 4 5; do
     curl -sS --fail -H 'content-type: application/json' -o /dev/null \
       -d '{"jsonrpc":"2.0","id":1,"method":"generate","params":[50]}' \
       http://127.0.0.1:48232
   done
   ```

3. Start Zinder as in [the previous section](#bringing-up-a-regtest-zinder-chain-source),
   with `ZINDER_NODE__JSON_RPC_ADDR=http://127.0.0.1:48232` and
   `ZINDER_NODE__AUTH__METHOD=none`. Leave out the user name and password. Wait
   for `/readyz`.

4. Run the script:

   ```sh
   ZINDER_ENDPOINT=http://127.0.0.1:9102 \
     ZALLY_TEST_NODE_JSON_RPC_ADDR=http://127.0.0.1:48232/ \
     scripts/verify-zinder-wallet.sh
   ```

5. Stop Zinder and remove the node with `docker rm -f zally-nu8-zebra`.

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

In addition to the funded test requirements above, the native endpoint must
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

| Network | Zebra RPC | ingest control | projector control | native gRPC | lightwalletd gRPC | ops |
|---------|-----------|----------------|-------------------|-------------|-------------------|-----|
| regtest | 29232     | 9100           | 9101              | 9102        | 9067              | 9108 |

### Operator notes

- Every role logs structured events with `event="..."` keys to the same output; search them with `docker logs zinder-regtest 2>&1 | grep`.
- If you keep a `--data-dir` between runs, use an empty one when the chain changes (a regtest reset, a network swap). The store does not tolerate cross-chain reuse.

## Troubleshooting

| Symptom | Likely cause |
|---------|--------------|
| Tests skipped silently | `ZALLY_TEST_LIVE` not set, or `--run-ignored=all` missing. |
| `LiveTestError::MissingEnv` panic | Required env var not exported. |
| Cookie auth rejected | Regenerate the cookie; the node rewrites it on restart. |
| `LiveTestError::Refused` (mainnet) | `ZALLY_TEST_ALLOW_MAINNET=1` missing. |
| `incorrect consensus branch id` | The wallet, storage, or test signer is not using the running node's advertised regtest activations. |
