# ADR-0006: librustzcash Dependency Cohort

| Field | Value |
|-------|-------|
| Status | Accepted on 2026-07-04; amended on 2026-07-27, 2026-10-14, 2026-10-27, 2026-11-20, 2026-11-28, 2026-12-13, 2026-12-16, and 2026-12-23 |
| Product | Zally |
| Domain | librustzcash dependency versioning, source topology, network upgrade plumbing |
| Related | [ADR-0001 Workspace crate boundaries](0001-workspace-crate-boundaries.md); [ADR-0001 Zinder-only ChainSource](0001-zinder-only-chain-source.md); [Public interfaces](../architecture/public-interfaces.md) |

## Context

Zally previously adopted the mutually compatible published family for Ironwood (NU6.3). NU7 activates on the public testnet at height 4,465,026 and on mainnet at height 3,543,405. librustzcash published the NU7 cohort as stable releases on 2026-10-21; `zcash_protocol 0.11.0` is the first release that defines the mainnet activation height. Before that, `zcash_protocol 0.10.1` had no NU7 height on either network, so a wallet on it signs post-activation transactions with the NU6.3 branch ID and every send is rejected. NU8 repeats the pattern: it activates on the public testnet at height 4,726,000 and on mainnet at height 3,685,000, and `zcash_protocol 0.12` is the first release line that defines it. It also adds version 7 transactions, which earlier releases cannot parse.

The `0.11.0-pre.0` prereleases encoded unified viewing keys and unified addresses at ZIP 316 Revision 2. That changed every UFVK-derived `AccountId` and dropped transparent receivers from address text. The final releases encode at Revision 0 whenever Revision 0 can represent the value, which restores the text Zally emitted on the `0.16` key cohort.

## Decision

1. **The wallet plane uses one librustzcash cohort.** The workspace pins `zcash_client_backend 0.26.0`, `zcash_client_sqlite 0.24.0`, `zcash_keys 0.18.1`, `zcash_primitives 0.32.1`, `zcash_protocol 0.12.1`, `zcash_address 0.15.1`, `zcash_proofs 0.32.0`, `zcash_transparent 0.13.1`, `pczt 0.11.0`, `zip321 0.11.0`, `orchard 0.17.0`, `sapling-crypto 0.10`, `zip32 0.3`, `shardtree 0.8.2`, and `incrementalmerkletree 0.9.2`. These versions are compatible as one cohort. Keep concrete type boundaries on the selected versions.

2. **Registry sources are authoritative.** Zally does not patch librustzcash, Orchard, shardtree, or incrementalmerkletree. A future unpublished fix requires evidence that no compatible registry cohort contains it and a time-bounded ADR amendment naming the upstream exit condition.

3. **Proposal locking follows the upstream lifecycle.** Payment, shielding, and PCZT proposal creation pass a librustzcash `LockRequest`. Input selection uses the default `LockedInputPolicy::Exclude`; failed transaction or PCZT construction releases the proposal's locks; successful transaction storage clears them while its persisted spends keep the inputs unavailable. An exported PCZT retains its non-secret `LockOwner` in a proprietary global field while Zally stores the exact selected output references in `ext_zally_pending_pczt_inputs`. Explicit abandonment, failed composed roles, and cancelled creation replies release only that owner's outputs; successful extraction removes the lifecycle rows. A PCZT's lock lasts until the later of its expiry height and the end of the proposal's 100-block lock window, because an external signer can hold the PCZT for as long as a block can include it. A zero expiry keeps its wire meaning of no expiry. Its lock covers every representable block height and requires an explicit release, an unmineable verdict, or extraction. Zally does not wrap `WalletDb` to maintain a second pending-outpoint selector. The PCZT lifecycle table records upstream lock identities but does not participate in input selection, and the pending-broadcast table remains an operator read model. Its rows retire only by chain state: when their transaction is mined at or below the lower of the fully scanned height and the settled tip, or can never be mined in a block above it. Wall-clock age never retires them. An unmineable verdict also frees the transaction's idempotency keys, while librustzcash keeps its inputs excluded until its expiry height.

4. **Lower-level cryptography follows the selected cohort.** The workspace uses `zcash_script 0.7`, `secp256k1 0.33`, and `rand 0.10`, alongside the versions selected by the librustzcash crates. Zally does not patch transitive cryptography or advance those concrete types independently.

5. **PCZT support is a wire contract, not a crate-version label.** Zally parses PCZT v1 and v2 and serializes the minimal version capable of representing the transaction. Ironwood and transaction v6 require PCZT v2. `Capability::PcztV1AndV2` advertises the supported wire encodings without exposing the `pczt` crate release number as a product capability.

6. **Zinder remains a separately pinned product dependency.** `zally-chain` uses the 1.0.0-beta.1 releases of `zinder-client`, `zinder-proto`, and `zinder-core` from crates.io for the native `ChainIndex`. The client requires Rust 1.100 and a Zinder 1.0 server: Zinder restarted its native contract at revision 1 and gave every capability a `_v1` name, so Zally refuses a 0.x server by its missing capabilities rather than by its revision. Zinder and the wallet resolve one librustzcash generation, so the dependency tree holds no second copy of a Zcash crate. The adapter still translates Zinder types into Zally domain types and bytes before passing them to the wallet, storage, and PCZT interfaces. Hosts that pass a `ChainIndex` handle to `from_chain_index` must use Zally's version of `zinder-client`. The wallet, storage, and PCZT interfaces use librustzcash types. The dependency policy allows only registry sources.

7. **Network activation remains explicit.** Regtest controls NU7 and NU8 through Zally's local network parameters, which must list upgrades in activation order. Testnet and Mainnet follow upstream `TestNetwork` and `MainNetwork`, where NU7 activates at heights 4,465,026 and 3,543,405, and NU8 at heights 4,726,000 and 3,685,000. Zally never defines an activation height of its own. Consensus branch, transaction version, and the default expiry delta (40 blocks before NU7, 120 from NU7) come from the selected cohort. At NU8 the cohort builds version 6 transactions, except that it selects version 7 to pay a unified address whose only usable receiver is post-quantum. Zally refuses such a recipient before it selects inputs, so it builds version 6 transactions only. An authenticated scan stops at a version 7 transaction with shielded activity, so paying one would stop the wallet's own scan. Zally can allow these payments once the Zinder release it uses proves the contents of version 7 blocks. ZIP 219's ban on Sapling deposits is the one NU8 rule Zally checks itself, because the cohort applies it only when it builds the transaction, after a preview has already succeeded.

8. **Downstream consumers align at concrete-type seams.** Consumers that use only Zally types do not need direct librustzcash dependencies. A consumer that imports PCZT or Zcash concrete types directly must use the same selected cohort, or isolate differing types behind a byte or domain-value adapter. It must not restore the retired Git or patch topology.

9. **Account identity is pinned to ZIP 316 Revision 0.** An `AccountId` is the UUID v5 of the account's UFVK encoded at Revision 0 for the wallet's network, whatever revision the upstream default encoder selects. A UFVK with no Revision 0 encoding fails account resolution instead of deriving a second identity. Golden tests pin the UFVK encodings, `AccountId` values, and Unified Address encodings for a fixed seed on every network, and an earlier-release wallet database must open with its identity and exposed addresses unchanged.

10. **RUSTSEC-2026-0459 has one time-bounded exception.** The wallet cohort bundles `libsqlite3-sys` 0.35.0, whose SQLite is affected by [RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html). A wallet process can disclose memory when it opens a database and write-ahead log that an untrusted party could write. Operators keep each wallet database and its write-ahead log in a directory that only the wallet operator can write, and do not open copies from untrusted sources.

    `python3 scripts/check-dependencies.py` replaces `cargo deny check` as the dependency policy gate while the exception lasts. The script first runs the standard policy check unchanged. If that check fails, the script rechecks every policy with only this advisory ignored. All of these conditions must hold for the recheck.

    - The current time is before 2027-01-13 00:00 UTC.
    - Every workspace crate is at version 0.3.0.
    - `Cargo.lock` contains one copy of `libsqlite3-sys` 0.35.0 from crates.io with checksum `133c182a6a2c87864fe97778797e46c7e999672690dc9fa3ee8e241aa4a9c13f`.
    - The checkout has full Git history.

    Otherwise the standard result stands. The exception therefore ends at 2027-01-13 00:00 UTC or at the first workspace version change, whichever comes first. `deny.toml` does not list the advisory, so `cargo deny check` keeps reporting it. Any other policy failure fails both checks.

    Remove the exception and its script when the published wallet dependencies can use `libsqlite3-sys` 0.39.0 or later. The [upstream discussion](https://github.com/zcash/librustzcash/issues/3276) explains which dependencies must move together. Continuing past the expiry without that release requires a new owner-approved amendment.

## Consequences

- The wallet plane builds from registry-hosted stable releases and does not depend on a librustzcash checkout or custom Orchard and Merkle-tree forks.
- Proposal concurrency, crash-bounded locks, and unmined spend exclusion follow the upstream wallet database implementation.
- Dependency refreshes move the concrete family together. `cargo update --dry-run -v`, the duplicate-package tree, the full all-targets check, and the repository validation gate are required evidence for each move.
- The RustCrypto packages and the selected `zcash_script 0.7` line follow upstream dependency constraints. They are not independent Zally pins to update in isolation.
- Opening a wallet database written by an earlier release applies the wallet migrations added since that release. The upgrade from `zcash_client_sqlite 0.22.0-rc.4` adds 18 migrations, and one of them, `fix_bad_ironwood_change_flagging`, can change the `is_change` flag that Zally reports on Ironwood receives. The upgrade from 0.23.0 to 0.24.0 adds 13 more. It keeps accounts, notes, locks, and Zally's ledger tables, but it replaces columns that older releases read, so a migrated database cannot go back to an older release.
- While the RUSTSEC-2026-0459 exception lasts, `cargo deny check` fails on that advisory and the dependency gate is `python3 scripts/check-dependencies.py`. After the exception ends, the gate fails until the wallet SQLite cohort moves to an unaffected release or a new amendment applies. `python3 scripts/test_check_dependencies.py` runs the script's offline tests.
- The live wallet round trip remains the integration proof for funding, shielding, owner-scoped PCZT abandonment, standard send, and PCZT-signed send.

## Alternatives considered

- **Continue tracking librustzcash `main`.** Rejected because the registry cohort provides the required Ironwood, NU7, PCZT, storage, and input-locking APIs together. A moving Git commit would add source drift without providing a required capability.
- **Derive `AccountId` from the upstream default UFVK encoding.** Rejected because the default revision already changed once between prereleases and releases. Identity is a stored contract, so Zally fixes the revision it hashes.
- **Keep `FilteredWalletDb` as a defense in depth layer.** Rejected because it reimplements input selection, must duplicate each new `WalletRead`, `WalletWrite`, and `InputSource` method, and can disagree with upstream lock and spend state. Operator broadcast records do not need to participate in selection.
- **Patch transitive RustCrypto packages to other releases.** Rejected because those exact requirements are selected by current librustzcash members. Patching cryptographic transitive dependencies independently would test a type and behavior combination upstream did not publish.
- **Move only some concrete Zcash crates.** Rejected because types such as `ShieldedPool`, `TxId`, address values, scripts, PCZTs, and wallet traits cross Zally crate boundaries. A partial move creates incompatible duplicate types.

## Revision History

- 2026-07-05: Recorded Ironwood PCZT construction and the live testnet availability boundary.
- 2026-07-06: Extended the original single-commit family rule to every patched librustzcash workspace member and documented the upstream RustCrypto prerelease cluster.
- 2026-07-09: Moved the temporary family pin to upstream `zcash/librustzcash` commit `8e6864a3c67cab3c64a052dd20f83c553662e8b2` and added the temporary Orchard patch.
- 2026-07-10: Replaced global source patches with direct Git dependencies so Zinder's released lower-level family remained independently resolvable.
- 2026-07-27: Replaced the Git family and custom Orchard and Merkle-tree patches with the current published family, adopted upstream proposal input locking including exported-PCZT abandonment, and renamed the PCZT capability around wire versions.
- 2026-10-14: Moved the wallet dependency cohort to the NU7-compatible `0.11.0-pre.0` generation, recorded public testnet activation at height 4,465,026, and preserved the Zinder client revision and RPC contract.
- 2026-10-27: Moved the cohort to the 2026-10-21 stable releases, which define mainnet NU7 activation at height 3,543,405. Pinned `AccountId` derivation to ZIP 316 Revision 0, recorded the duplicate `zcash_protocol` and `zcash_address` copies that the Zinder revision brings, recorded the wallet migrations applied to databases from earlier releases, and restored exact `shardtree` and `incrementalmerkletree` pins.
- 2026-10-27: Pending-broadcast rows retire by chain state instead of wall-clock age, and an unmineable verdict frees the transaction's idempotency keys for a replacement.
- 2026-11-11: Moved the Zinder client crates from a Git revision to their 0.8.0 crates.io releases and removed the last Git source from the dependency policy.
- 2026-11-13: Moved the Zinder client crates to their 0.10.0 releases, which require native contract revision 8 and share Zally's `zcash_protocol`, `zcash_address`, and `zcash_encoding` releases, removing the duplicate copies.
- 2026-11-20: Pinned Zinder client/core 0.21.0, retained native contract revision 8, and raised Rust to 1.100. Advanced only the required `zcash_primitives` 0.31.1 and `zcash_transparent` 0.11.1 patches; retained the wallet SDK and database cohort.
- 2026-11-23: Advanced the Zinder client crates to 0.23.0 and retained the revision-8 native server floor.
- 2026-11-28: Advanced the Zinder client crates to 0.29.0 and kept the revision-8 server floor. Advanced the published shardtree and incrementalmerkletree patch releases.
- 2026-12-13: Added the RUSTSEC-2026-0459 exception for Zally 0.3.0 and the locked `libsqlite3-sys` 0.35.0, expiring at 2027-01-13 00:00 UTC or the first workspace version change. It replaces the release-preparation exception that ended when the v0.3.0 tag was created.
- 2026-12-13: Adopted Zinder's development SDK for anchored tree states. The SDK raises the server floor to contract revision 20 and brings its own librustzcash generation beside the wallet's. Advanced `incrementalmerkletree` to 0.9.2, the release both generations accept.
- 2026-12-14: A PCZT's input lock now lasts until its expiry height when that is later than the proposal's 100-block window. A zero expiry keeps the inputs reserved until release.
- 2026-12-16. Pinned all three Zinder crates to 0.42.0, the first published SDK with history proofs. Local builds and CI use the same registry packages.
- 2026-12-23. Pinned all three Zinder crates to 1.0.0-beta.1, because the 0.x releases are no longer supported. The endpoint must run Zinder 1.0.
- 2026-12-23. Moved the cohort to the releases that define NU8, which Zinder 1.0.0-beta.1 also uses, so both sides share one set again. `libsqlite3-sys` stays at 0.35.0, so decision 10 and its expiry are unchanged.
