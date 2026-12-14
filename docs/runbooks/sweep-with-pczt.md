# Move funds with an external PCZT signer

Use this procedure to move a chosen amount to a verified receiver while the wallet retains control of its input locks. Allow for the fee when choosing the amount. Check the remaining balance after confirmation before retiring a wallet.

**Use a signer you trust with account viewing authority.** The copy can contain full viewing keys, derivation paths, recipients, amounts, recovery keys, and the commitment-tree positions of the Sapling notes it spends. A full viewing key can reveal past and future payments. Use an authenticated, confidential channel in both directions. Keep PCZTs out of logs.

## Prepare the transfer

1. Sync the source wallet. Verify the destination address and network independently and agree on the amount and maximum fee with the signer.
2. Arrange for the wallet to be the sole broadcaster. Redaction preserves any existing proofs and signatures. Export the unsigned proposal before proving it. The wallet refuses to export an unsigned Sapling spend that already has a proof.
3. Keep the original PCZT in protected storage until submission or abandonment. The wallet needs its lock-owner token and proposal metadata. The inputs stay locked through the later of the PCZT's expiry and 100 blocks after its target height. Use the default expiry unless you need a specific height. An explicit expiry of zero keeps the inputs locked indefinitely unless you complete or abandon the proposal or the wallet determines it can never be mined.

A wallet opened from a full viewing key can prove Orchard and Ironwood payments. If any Sapling spend or output needs a proof, the prover rebuilds the entire Sapling bundle's proofs. Check that the original has every Sapling spend's proof-generation key, or arrange for a trusted prover to complete the bundle. Keep the original until submission succeeds or you abandon the proposal.

If the coordinator will prove a Sapling bundle, set both files with `SqliteOptions::with_sapling_proving_parameters` or install them in the platform-default directory. A missing or corrupt configured file stops proving with `ProverUnavailable`. Repair the file and retry with the original proposal. The inputs stay reserved.

## Exchange the proposal and signature

Create a [`ProposalPlan`](../../crates/zally-wallet/src/spend.rs) for the agreed payment. On the wallet host, use [`Redactor`](../../crates/zally-pczt/src/redactor.rs) to make a copy for the signer.

```rust
let original = wallet.propose_pczt(plan, None).await?;
let copy = Redactor::new(wallet.network()).export_for_signer(&original)?;
```

Send only the copy. Carry the network tag with the bytes and check it against the signer's independently configured network. The tag is supplied by the caller when reconstructing `PcztBytes`.

On the signing host, verify the recipients, amounts, fee, change, and expiry against the approved transfer. A network check alone cannot establish that the transaction matches the approval. Sign the verified copy and return the response. The signer uses each Sapling recipient to select the account scope, derives the missing proof-generation key locally, and omits it from the response. Conflicting account or scope information stops signing even if a spend already has a signature.

The signer leaves other parties' inputs alone. On retry it preserves existing shielded signatures and verifies the transparent signatures for its own inputs. It replaces an invalid transparent signature. If two copies disagree, stop and check the signing records before combining them.

```rust
let signed_copy = Signer::new(network).sign_with_seed(copy, &seed).await?;
```

On the wallet host, check the response belongs to this proposal. Combine it with a clone of the original so recovery remains possible if a later step fails. The combiner rejects conflicting transactions and can accept additional fields. Keep using the trusted signer channel.

```rust
let signed = Combiner::new().combine(vec![original.clone(), signed_copy])?;
let proven = wallet.prove_pczt(&signed).await?;
let outcome = wallet.extract_and_submit_pczt(&proven, &submitter).await?;
```

Record `outcome.tx_id()`. Continue syncing and check for the matching `WalletEvent::TransactionConfirmed` through a subscription opened with `wallet.observe()` before submission. A reorg can reverse a confirmation. Reconcile the destination and the source balance at the required confirmation depth.

If another system broadcasts the payment, use `wallet.extract_pczt(&proven).await?` and retain the transaction ID. A birthday rebuild preserves the reservation through the extracted transaction's expiry. The wallet does not broadcast the payment as part of recovery. Abandoning a copy of the proposal after extraction cannot release its inputs.

## Recover a transfer

After rebuilding the same wallet from its birthday, let it rescan the inputs. Use the original proposal and the signer’s response to finish a still-mineable transfer. The wallet verifies the original account and preserves the signed bytes, including when you retry an earlier extraction. Check whether the payment has already been mined before submitting it. If it cannot associate the proposal with the rebuilt account, check the [upgrade instructions](upgrade-wallet-database.md#outstanding-signing-requests) and reconcile the earlier payment before creating another one.

| Condition | Action |
| --- | --- |
| The signer declines or the transfer is cancelled before extraction | Once you know the payment cannot be broadcast elsewhere, call `wallet.abandon_pczt(&original).await?` to release its inputs. |
| `StorageError::PcztLockOwnerMissing` | The exported copy cannot release the locks. Use the retained original. |
| `PcztError::NetworkMismatch` or `PcztError::NoMatchingKeys` | Stop and check the network and signing account. Never change a tag to force a match. |
| `PcztError::UpstreamFailed` while signing a shielded spend | The spend may have inconsistent keys, a missing witness, or incomplete verification fields. Do not sign the copy. Check how it was transferred and export a fresh copy from the retained original. |
| `WalletError::SpendingKeyUnavailable` during proving | The wallet needs a Sapling spend proof. Keep the original and the signature. Have the authorized prover complete the proof before extraction. |
| `PcztError::CombineConflict` | Reject the response and verify which proposal the signer authorized. Keep the original until the discrepancy is resolved. |
| `PcztError::SaplingSpendAlreadyProven` | The PCZT was proven before export. Export the copy from the unproven original, and prove only after combining the response. |
| `WalletError::BroadcastUnconfirmed` or an interrupted submission | Check the submitted transaction's status and let the wallet reconcile it before attempting another payment. |
| `WalletError::TransactionUnmineable` | The wallet releases inputs held for an unextracted proposal. A prior extraction keeps its own reservation. If another host could have broadcast it, rule out a mined payment before making a new proposal. |

The [custody example](../../crates/zally-wallet/examples/custody-with-pczt/main.rs) demonstrates input checks. The [round-trip test](../../crates/zally-wallet/tests/integration/pczt_signer_export_round_trip.rs) exercises the exchange with a simulated signer and submitter.
