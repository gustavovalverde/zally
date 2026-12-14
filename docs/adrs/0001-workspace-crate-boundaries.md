# ADR-0001: Workspace Crate Boundaries

| Field | Value |
|-------|-------|
| Status | Accepted |
| Product | Zally |
| Domain | Workspace structure, crate dependency graph |
| Related | [Public interfaces](../architecture/public-interfaces.md) |

## Context

Zally is a Rust workspace. Crate boundaries define compile-time ownership, public dependencies, and operator-facing integration surfaces.

## Decision

Zally ships eight crates. The scan loop is a module inside `zally-wallet`, not a separate crate.

### The eight crates

| Crate | Role | Depends on |
|-------|------|------------|
| `zcash-payment-disclosure` | Portable ZIP-311 Draft1 and explicitly versioned Zally Ironwood disclosure codecs, production, and verification. The crate is intentionally free of Zally domain types so it can move upstream. | Zcash protocol and cryptography crates only |
| `zally-core` | Domain types: `Network`, `Zatoshis`, `BlockHeight`, `BranchId`, `TxId`, `AccountId`, `ReceiverPurpose`, `IdempotencyKey`, `Memo`, error enums. Zero domain-foreign dependencies. | (none) |
| `zally-keys` | Seed lifecycle: derivation under ZIP-32, `SeedSealing` trait with `AgeFileSealing` default, USK/UFVK/UIVK material handling, zeroization discipline. | `zally-core`, `zcash_keys`, `secrecy`, `zeroize`, `age` |
| `zally-storage` | `WalletStorage` trait wrapping librustzcash's `WalletRead`/`WalletWrite`/`WalletCommitmentTrees`/`InputSource`. Default `Sqlite` implementation over `zcash_client_sqlite`. | `zally-core`, `zcash_client_backend`, `zcash_client_sqlite` |
| `zally-chain` | `ChainSource` trait (compact block reads, tree state, transparent UTXOs, transaction lookup, mempool peek) and `Submitter` trait (transaction broadcast). Pluggable; a `ZinderChainSource` and `ZinderSubmitter` are available behind the `zinder` feature. | `zally-core`, `zinder-client` (optional), `tonic`, `async-trait` |
| `zally-pczt` | The `Creator`, `Updater`, `Redactor`, `Prover`, `Signer`, `Combiner`, and `Extractor` roles wrap the `pczt` crate with typed errors. This crate also turns retained PCZT material into portable payment-disclosure plans. | `zally-core`, `zally-keys`, `zcash-payment-disclosure`, `pczt`, `zcash_client_backend` |
| `zally-wallet` | High-level operator API: `Wallet` handle, `Wallet::open`, `Wallet::send_payment`, `Wallet::propose_pczt`, `Wallet::prove_pczt`, `Wallet::sign_pczt`, `Wallet::observe`, `Wallet::sync`, `Wallet::capabilities`. Includes the scan-loop module orchestrating `ChainSource` and `WalletStorage`. | all the above |
| `zally-testkit` | Fixtures, mock `ChainSource`, mock `Submitter`, in-memory seed sealing, live-test gates, temp wallet paths, and regtest harness. Behind a feature flag so it never lands in operator binaries. | `zally-core`, `zally-chain`, `zally-keys` |

### Scan loop placement

The scan loop is `zally-wallet::sync`. It orchestrates `zally-chain` and `zally-storage` for the `Wallet` API, shares the wallet change axis, and has no independent public consumer.

### PCZT crate boundary

PCZT (Partially Created Zcash Transaction) is the boundary between transaction proposal and signing. The role that builds a PCZT does not need spending keys; the role that signs one does not need chain reads, storage, or send orchestration.

- **Wallet services** (faucets, exchanges, payment processors, mining pools): build PCZTs, sign them in-process, submit. Depend on `zally-wallet` (which transitively pulls `zally-pczt`).
- **Signer-only services** (HSM bridges, FROST coordinators, air-gapped signers, custody backends with split key holding): receive PCZTs, sign with operator-held keys, return signed PCZTs. Depend on `zally-pczt` plus `zally-keys` only, never on `zally-wallet`.

`zally-pczt` is a peer crate so signer-only integrations can depend on PCZT and key material without importing wallet sync, storage, chain clients, or send orchestration.

The wallet supplies its storage backend's Sapling prover to the PCZT role on demand. This keeps parameter selection consistent across ordinary and externally signed payments. The default `WalletStorage::resolve_sapling_prover` implementation uses the platform's parameter directory. Both the default implementation and SQLite use Tokio's blocking pool to read and check the files. The PCZT role awaits an async loader supplied through `Prover::with_sapling_prover`, keeping the role independent of storage and the runtime. Neither the wallet nor the role loads parameters for a proof that is already complete.

The wallet host retains the original proposal and its lock-owner token. `Redactor::export_for_signer` gives a trusted signer a copy without that token, global proposal metadata, or Sapling proof-generation keys. The copy keeps the information required to verify each unsigned spend, including its Sapling witness where applicable. This can reveal account activity and note positions. The host must trust the signer with viewing authority and protect the exchange in both directions.

The host combines the response with the retained original before extraction. It can still abandon the proposal if the signer declines. A complete transaction can be broadcast independently, so the host must rule out submission elsewhere before releasing those inputs. See [the external signing runbook](../runbooks/sweep-with-pczt.md).

### Runtime boundary

Zally is library-shaped. It has no runtime crate, daemon crate, RPC listener, process supervisor, or package format.

### Testkit boundary

`zally-testkit` is a peer crate for downstream integration tests. Production binaries keep it out of their dependency graph by making it an optional dev/test dependency.

## Dependency graph

```
zally-core
   ▲
   ├──────── zally-keys
   │            ▲
   │            │
   ├──────── zally-storage
   │            ▲
   │            │
   ├──────── zally-chain
   │            ▲
   │            │
   ├──────── zally-pczt
   │            ▲
   │            │
   └──────── zally-wallet ◄──── operator integration

   zally-testkit ──── (feature-gated; provides mocks and live-test fixtures)

zcash-payment-disclosure ──── zally-pczt ──── zally-wallet
```

`zally-core` has no internal dependencies. Every `zally-*` crate depends on it directly. The portable `zcash-payment-disclosure` crate deliberately does not. `zally-wallet` is the umbrella crate for operator integrations.

The graph is a tree, not a DAG with shortcuts. `zally-storage` does not depend on `zally-chain`; `zally-chain` does not depend on `zally-storage`; both depend only on `zally-core`. Orchestration is `zally-wallet`'s job.

## Naming discipline

Per [Public interfaces](../architecture/public-interfaces.md):

- Zally domain crate names: `zally-<noun>`. No `zally-<verb>`. A portable protocol crate uses its upstream-facing protocol name.
- No generic-bucket crate names. No `zally-utils`, `zally-helpers`, `zally-common`, `zally-shared`, `zally-misc`.
- No implementation-leak crate names. No `zally-sqlite`, `zally-zinder`, `zally-age`. Implementation choices are types within the appropriate domain crate.

## Consequences

`zally-wallet` owns orchestration. `zally-chain`, `zally-storage`, `zally-keys`, and `zally-pczt` own focused boundaries. `zcash-payment-disclosure` owns the portable Draft1 protocol and the separately versioned Zally Ironwood extension. `zally-testkit` owns test fixtures and live-test gates.

## Revision history

- 2026-12-14. The PCZT boundary specifies which material stays with the wallet host and which the external signer receives.
- 2026-12-14. Wallet PCZT proving uses the storage backend's Sapling parameters. The standalone role accepts an async loader without a storage or runtime dependency.
