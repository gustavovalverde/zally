# ADR-0008: Seed-Free UFVK Wallets

| Field | Value |
|-------|-------|
| Status | Accepted on 2026-12-14, revised on 2026-12-14 |
| Product | Zally |
| Domain | Key custody, account identity, spend authority |
| Related | [ADR-0005 Wallet sync via canonical scan-range orchestration](0005-wallet-sync-resume-anchor-cadence.md); [ADR-0006 librustzcash NU7 dependency cohort](0006-librustzcash-ironwood-version-floor.md); [Public interfaces](../architecture/public-interfaces.md) CORE-9, KEYS-5, PCZT-11 |

## Context

Some hosts keep the spending key outside the process that follows the chain, for example in an HSM, a FROST coordinator, or an air-gapped signer. That process still needs to sync, report balances and receives, derive addresses, follow reorgs, rebuild its database, and create PCZTs for the signer. Every Zally wallet held a `SeedSealing`, so a host without a seed could only open storage through a dummy seed or a sealing that pretends to hold one. Either would give the wallet a spending key that does not match the account it tracks.

librustzcash imports an account from a UFVK through `WalletWrite::import_account_ufvk` and an `AccountPurpose`. `Spending { derivation }` tracks the information needed to spend received notes. `ViewOnly` is documented as not tracking spend information, and the wallet may then refuse every spend from the account. Zally's account identity is the UUID v5 of the account's ZIP-316 Revision 0 UFVK encoding, so the same key names the same `AccountId` in every database.

## Decision

1. **A wallet holds one of two authorities.** `Wallet` holds either the sealed seed or the imported UFVK, never both. `Wallet::ufvk_builder(network, ufvk, storage).open_or_create_account(chain, birthday)` builds the UFVK form without any `SeedSealing`. Capabilities report `SealingCapability::NoSeed`, which no sealing implementation reports, and omit `Capability::LocalSpendAuthority`.

2. **The account is imported for spending, without derivation metadata.** Storage imports the key with `AccountPurpose::Spending { derivation: None }`. The wallet keeps the note witnesses an externally signed PCZT needs. Zally does not claim a ZIP-32 seed fingerprint or account index for the key, because it cannot verify either. `ViewOnly` is not used, because librustzcash permits it to stop tracking spend information.

3. **Identity is checked before anything changes.** The UFVK account's `AccountId` derives exactly as a seeded account's does, so a seed-free replica and its seeded wallet name the account identically. Each check below fails before storage creates or replaces an account:
   - A UFVK, chain source, or storage for another network fails with `NetworkMismatch`.
   - A UFVK with no Revision 0 encoding has no Zally identity, and fails with `StorageError::KeyDerivationFailed` before import.
   - Storage that holds any account refuses a new one with `AccountAlreadyExists`. librustzcash would otherwise add a second account beside it, or upgrade an account whose UFVK shares a component.
   - A UFVK lookup compares the complete identity, not one matching viewing-key component. A match whose account kind differs fails with `AccountKindMismatch`. A seeded builder that finds an imported account for its seed fails the same way.

4. **Rebuilds keep the imported identity.** `Wallet::reset_to_birthday` rebuilds a UFVK wallet with `WalletStorage::recreate_with_ufvk_account`, which keeps the payment ledger as the seeded rebuild does (ADR-0005 decision 10). In the same storage step, the rebuild first requires that the open database's account is the same imported identity, or absent. A seed-derived account fails with `AccountKindMismatch`, and any other account fails with `AccountAlreadyExists`.

5. **A monitor refuses to sign.** Calls that require local spending authority, including `send_payment`, `shield_transparent_funds`, `export_payment_disclosure`, and `sign_pczt`, fail with `WalletError::SpendingKeyUnavailable` before input selection, mineability judgment, or submission. The external signer can still use the reserved inputs.

6. **Proof creation and signing have separate requirements.** The UFVK wallet proposes a PCZT and retains the original. An external signer matches its keys to spends without derivation paths and returns the signed copy. The wallet can combine, prove, extract, and submit an Orchard or Ironwood transaction without a seed. Proving checks mineability first (PCZT-10).

   A fully proven Sapling bundle keeps its redactions. For an incomplete bundle, the prover checks the note material, each nonzero spend's witness against the anchor, and each supplied key against the nullifier and randomized key before asking for missing keys. These checks use public Sapling primitives because the pinned PCZT crate keeps its witness check private. A seed cannot repair inconsistent inputs. If any Sapling spend or output lacks a proof, librustzcash rebuilds every proof in the bundle. Each spend then needs its own proof-generation key. A seeded wallet can supply missing keys for its own spends. A monitor keeps a mineable proposal's inputs locked while a trusted prover completes the bundle.

7. **Storage support is opt-in.** `WalletStorage` gains `create_account_for_ufvk`, `find_account_for_ufvk`, and `recreate_with_ufvk_account` with default bodies that return `StorageError::OperationUnsupported`. A backend without UFVK support therefore refuses with `requires_operator` instead of silently succeeding.

## Alternatives

- **A dummy seed or a no-op `SeedSealing`.** Rejected. A dummy seed derives keys that do not belong to the account, and the wallet would report spending capabilities it does not have.
- **`AccountPurpose::ViewOnly`.** Rejected for the default. librustzcash may stop tracking spend information for such accounts, which would break PCZT creation and could hide spends from balances.
- **Invented derivation metadata.** Rejected. A fabricated seed fingerprint and account index would put false ZIP-32 paths in every PCZT.

## Consequences

- A host can run Zally's full monitoring surface, and PCZT creation and submission, without the spending key in process.
- `WalletBuilder::create` checks for an existing account before sealing a seed. A seed lookup that finds an imported account fails with `AccountKindMismatch`. Each database holds one account.
- A UFVK wallet omits `IdempotentSend` because it cannot sign a payment locally.
- UFVKs without a Revision 0 encoding, such as transparent-only keys or keys carrying expiry metadata, cannot be imported until Zally defines an identity for them.

## Revision history

- 2026-12-14. Decisions 5 and 6 distinguish seed-free proving from signing and define the checks before requesting a Sapling key.
