# ADR-0009: Pay a ZIP-321 Payment Request in One Transaction

| Field | Value |
|-------|-------|
| Status | Accepted on 2026-12-14 |
| Product | Zally |
| Domain | Spend flow, idempotent send, storage trait surface |
| Related | [Public interfaces](../architecture/public-interfaces.md) (CORE-5, SPEND-12, SPEND-13); [Error vocabulary](../reference/error-vocabulary.md#paymentrequestrejectionkind); [ADR-0003 Dispense reservations](./0003-dispense-reservations.md) |

## Context

A ZIP-321 payment request can name many payments. Before this decision, `PaymentRequest::from_uri` parsed every payment, but the only way to pay them was `Wallet::send_payment`, which pays one recipient. A host paying payouts, refunds, or an invoice with several lines had to send each payment separately.

Sending payments one by one has three costs:

- Each send pays its own fee and selects its own notes, so the batch costs more and leaves change unconfirmed between sends.
- Each send needs its own idempotency key. A crash between two sends leaves part of the request paid, and the host must work out which part.
- The sends are independent transactions, so some can be mined while others fail.

librustzcash already builds one transaction for a whole `TransactionRequest`. `propose_transfer` selects inputs for every payment, `create_proposed_transactions` builds the result, and the `LockRequest` lifecycle that `send_payment` uses protects the inputs in between. The missing piece is a wallet operation that hands the whole request to that plumbing and binds one key to the result.

Two upstream behaviors constrain the design. First, ZIP 320 pays a TEX address from a transparent input, so upstream splits a request containing one into two transactions: the first moves funds to an ephemeral address and also pays the other recipients, and the second pays the TEX address. Second, CORE-5 binds an idempotency key to the paying transaction, which is the last step of a multi-step send.

## Decision

1. **A payment request is paid by one transaction.** `Wallet::send_payment_request(SendPaymentRequestPlan)` builds, signs, and submits one transaction with an output per payment, and returns the existing `SendOutcome`. `Wallet::propose_payment_request(account_id, &PaymentRequest)` returns a `PaymentRequestProposal` with the payment count, the payment total, and the ZIP-317 fee, and locks or records nothing. `PaymentRequest::from_payments` builds a request from typed payments, so a request can come from a URI or from code. The wallet never loops `send_payment` over the payments.

2. **The whole request is checked before any IO.** Before the key lock, note selection, or seed unseal, the wallet checks the request's network, then each payment, then the total. For each payment it checks the recipient's network tag and encoding, that the encoding decodes as the declared recipient kind, a non-zero amount, and that a memo goes only to a recipient that can receive one. The amounts must sum to at most `MAX_MONEY`. A failure is `WalletError::PaymentRequestRejected`, carrying the offending payment's index and a `PaymentRequestRejectionKind`. The error is `not_retryable` and nothing is recorded.

3. **TEX recipients and multi-step proposals are refused.** A TEX payment in a request fails with `PaymentRequestRejectionKind::TexRecipient`. The storage methods also refuse any proposal with more than one step, with `ProposalRejectionKind::Other`, so a storage caller that bypasses the wallet cannot split a request either. Paying the other recipients in a first step and binding the key only to the TEX step would let a retry after a failed second step pay the first recipients again. A TEX address is paid with `Wallet::send_payment`, whose multi-step handling CORE-5 already covers.

4. **The idempotency key keeps its CORE-5 meaning.** One key covers the whole request. It is bound to the transaction before submission, and a retry under a bound key returns and resubmits that transaction. The wallet stores no digest of the request, so a retry with a changed request returns the first transaction and pays nothing new. A new request needs a new key.

5. **The storage trait gains two methods with fail-closed defaults.** `WalletStorage::propose_payments` and `WalletStorage::prepare_payments` take an account and an upstream `TransactionRequest`. Their default bodies return `StorageError::OperationUnsupported`, which requires an operator, so implementations outside Zally keep compiling and a backend that does not implement them refuses payment requests. `Sqlite` implements both with the selection, fee rule, change strategy, and confirmation policy of the single-payment path, the ZIP 218 check of SPEND-12, and the release of locked inputs when the build fails.

6. **The fee comes from the preview.** `PaymentRequestProposal::fee_zat` is the fee of the transaction that pays the request, and `total_zat` is the sum of the payments. `SendOutcome::signed.fee_zat` stays zero, as for `send_payment`, so the send's outcome type is unchanged.

7. **The v1 runtime canonicalizer stays single-payment.** The canonicalizer that turns a `payment_request` wire value into an intent still rejects a request with several payments. Accepting batches there changes the intent contract and is a separate decision.

## Consequences

- A host pays a multi-payment request with one call, one key, and one fee. A crash leaves the whole request either bound to one transaction or not started.
- A request that the account cannot fund, or that exceeds ZIP 218 once NU7 is active, fails without binding the key or keeping any input locked, so the same key can pay a corrected request.
- A host that retries a bound key with a different request gets the first transaction back. Hosts that build requests from changing data must derive the key from the request's content or issue a new key per request.
- A request with a TEX recipient must be split by the host: TEX payments through `send_payment`, the rest through `send_payment_request`.
- The preview and the send select notes separately, so the fee can differ when the wallet's notes change between them.

## Alternatives considered

- **Loop `send_payment` over the payments.** Rejected: it pays a fee per payment, needs a key per payment, and can leave a request partly paid.
- **Pay TEX recipients through a multi-step proposal.** Rejected: upstream pays the other recipients in the first step, while CORE-5 binds the key to the last step. A failure between the steps would leave the first recipients paid under a key the wallet then frees, and a retry would pay them again.
- **Store a digest of the request with the key and refuse a changed request.** Rejected for now: it needs a ledger schema change and a new error for every idempotent send, while returning the bound transaction already prevents a double payment. It remains open as an additive change.
- **Add required trait methods.** Rejected: a new required method breaks every `WalletStorage` implementation outside Zally, and a default that succeeds silently could pay requests some other way. A default that fails with an operator posture keeps compatibility and fails closed.
