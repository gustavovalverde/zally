# ADR-0009: Pay a ZIP-321 payment request in one transaction

| Field | Description |
|-------|-------------|
| Status | Accepted on 2026-12-14 |
| Product | Zally |
| Domain | Payment requests, input locks, and retries |
| Related | [Public interfaces](../architecture/public-interfaces.md) (CORE-5, SPEND-4, SPEND-12, SPEND-13), [rejections](../reference/error-vocabulary.md#paymentrequestrejectionkind), [dispense reservations](0003-dispense-reservations.md) |

## Context

A payout run or an invoice can have multiple recipients. Sending each payment separately
requires a separate fee and idempotency key for each send. A crash can leave a partly paid
invoice. [ZIP 321](https://zips.z.cash/zip-0321) recommends a single transaction for the
whole request. The existing librustzcash selector accepts a `TransactionRequest` with
multiple payments.

## Decision

1. **Keep the request together.** Build a `PaymentRequest` from a URI or typed payments.
   `Wallet::propose_payment_request` previews the network, payment count, total, and fee
   without locking notes. `Wallet::send_payment_request` pays all the recipients in one
   transaction. A UFVK wallet can preview the request. Sending requires local spend authority.
2. **Check every recipient before selecting inputs.** Check the request network, address
   encoding, declared receiver kind, nonzero amounts, memo support, and the total against
   `MAX_MONEY`. A rejection identifies the zero-based payment position when one payment
   caused it. Error messages omit the URI and its memos.
3. **Reject TEX and multi-step proposals.** ZIP 320 can require a second transaction to
   pay a TEX address. Other payments could settle in the first step, while CORE-5 would
   bind the key to the second. Use `Wallet::send_payment` separately for TEX.
4. **Bind one key to the paying transaction.** A retry with that key returns the original
   transaction even if the caller changes the request. The ledger stores no request digest.
   A host must associate each key with an immutable payout instruction.
5. **Reuse the single-payment selector, builder, and lock lifecycle.** The SQLite backend
   checks ZIP 218 limits and releases input locks on failure. Other storage backends can
   implement `propose_payments` and `prepare_payments`. The defaults return
   `StorageError::OperationUnsupported` before any payment.
6. **Keep wire intent version 1 single-payment.** The typed wallet operation accepts a
   batch. Changing which requests match an existing signed wire intent would require a
   separate version of the canonicalizer.

## Consequences

The recipients share a transaction and its fee. An operator must decide whether linking
the outputs is acceptable. A failed submission leaves the transaction bound for replay.

Preview and send select notes separately. A change to spendable notes can change the fee.
`PaymentRequestProposal::fee_zat` is the preview. `SendOutcome::signed.fee_zat` reports
the transaction's fee when available, including on replay. Zero means the fee is unknown.

## Revision history

- 2026-12-14. Document how callers can compare the preview with the fee paid.
