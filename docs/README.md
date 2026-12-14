# Zally Documentation

This documentation set defines Zally's product scope, library boundaries, and naming conventions for a typed Rust headless-wallet library on top of librustzcash.

## Architecture

- [Public interfaces](architecture/public-interfaces.md): the vocabulary spine. Every other doc, ADR, type, and config field defers to the conventions here. Read this before writing any public type.
- [Operational surfaces](architecture/operational-surfaces.md): wallet status, storage execution, sync driver, bootstrap outcome, and live-proof contracts.

## ADRs

- [ADR-0001: Workspace crate boundaries](adrs/0001-workspace-crate-boundaries.md)
- [ADR-0007: Incubate ZIP-311 payment disclosures in Zally](adrs/0007-payment-disclosure-incubation.md)
- [ADR-0008: Seed-free UFVK wallets](adrs/0008-seed-free-ufvk-wallets.md)
- [ADR-0009: Pay a ZIP-321 payment request in one transaction](adrs/0009-one-transaction-payment-requests.md)
- [ADR-0010: Account transaction history](adrs/0010-account-transaction-history.md)
- [ADR-0011: Retrieve shielded receive memos only on request](adrs/0011-shielded-receive-memo-retrieval.md)
- [ADR-0012: Mempool snapshots and events](adrs/0012-mempool-read-boundary.md)
- [ADR-0014: Sweep a shielded pool only for an approved quote](adrs/0014-shielded-sweeps-pay-an-approved-quote.md)

## Reference

- [Error vocabulary](reference/error-vocabulary.md): public error variants and retry posture.

## Runbooks

Operational procedures for running Zally against the workspace and external systems.

- [Bootstrap an operator wallet](runbooks/bootstrap-operator-wallet.md): sealing choice, `Wallet::create` flow, mnemonic capture, operator checklist.
- [Live-test setup](runbooks/live-test-setup.md): regtest, testnet, and mainnet wiring for `ZALLY_TEST_LIVE=1` tests, plus bringing up the zinder-backed chain source.
- [Sweep with PCZT](runbooks/sweep-with-pczt.md): operator-facing flow that walks the Creator, Prover, Signer, Combiner, Extractor role chain.
- [Upgrade a wallet database](runbooks/upgrade-wallet-database.md): backup before a release that migrates `wallet.db`, and restoring it instead of rolling back.
