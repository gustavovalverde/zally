# ADR-0014: Sweep a Shielded Pool Only for an Approved Quote

| Field | Value |
|-------|-------|
| Status | Accepted on 2026-12-14 |
| Product | Zally |
| Domain | Spend flow, idempotent send, dispense reservations, storage trait surface |
| Related | [Public interfaces](../architecture/public-interfaces.md) (CORE-5, SPEND-11, SPEND-12, SPEND-14); [Error vocabulary](../reference/error-vocabulary.md#shieldedsweeprejectionkind); [ADR-0003 Dispense reservations](./0003-dispense-reservations.md); [ADR-0009 One-transaction payment requests](./0009-one-transaction-payment-requests.md) |

## Context

Retiring a hot wallet or moving funds to cold storage requires a payment that leaves no change. Computing the amount in the host requires guessing which notes the wallet will select. The ZIP-317 fee depends on that selection.

librustzcash 0.25 provides `propose_send_max_transfer`. The recipient receives the total of the selected spendable notes less their fee. Four behaviors shape the wallet interface.

- It never selects transparent funds.
- For a TEX recipient it builds two transactions.
- It applies the input locks a caller requests after it builds the proposal.
- It checks neither the block size nor the ZIP 218 limits. `propose_transfer` and `create_proposed_transactions` check the block size.

A send-max amount also moves with the wallet. A note that arrives, confirms, or is spent between a preview and a send changes what the send would pay. A host that shows an operator an amount and then sends whatever the wallet holds at send time can send more than the operator approved.

## Decision

1. **A sweep names one source pool and one recipient.** `ShieldedSweepPlan` carries the account, one `source_pool`, the recipient, and an optional memo. `Wallet::propose_shielded_sweep(&ShieldedSweepPlan)` returns a `ShieldedSweepQuote` with the amount the recipient receives and the fee. `Wallet::send_shielded_sweep(SendShieldedSweepPlan)` builds, signs, and submits one transaction, and returns the existing `SendOutcome`. The sweep never moves another pool's notes or transparent funds. It never splits the value across transactions or chains steps.

2. **A quote carries the complete plan.** The wallet returns the account, source pool, network-tagged recipient, and optional memo together with the recipient amount and fee. A caller passes this quote to `SendShieldedSweepPlan::new` without supplying a second recipient or pool. A host that needs to resume after restarting must store and protect the complete approval. The quote is a local record of the operator's decision. It does not authenticate whoever supplied it.

   Storage selects notes again under input locks. If either the amount or fee has changed, it releases those locks and returns `ProposalRejectionKind::QuoteChanged` with the current amounts. The operator must approve a fresh quote before proceeding. A larger send could exceed the approval. A smaller one could leave funds behind.

3. **Check the recipient and memo before accessing funds.** SPEND-13 checks the network, address encoding, declared kind, and memo support. A sweep reports an invalid recipient or memo through `WalletError::ShieldedSweepRejected`. A TEX payment requires a second transaction, so both preview and send refuse it. Storage also refuses a proposal with more than one step (ADR-0009). A wallet without local spending authority may preview a sweep. It cannot sign or send one.

4. **Active holds prevent a sweep.** Each hold reserves an amount across the account (ADR-0003). A sweep could spend funds needed to honor it. Storage checks the account's active holds in the same step as selection and returns `ProposalRejectionKind::HoldsOutstanding` if any remain.

5. **Locked notes stay out, and limits are checked before the build.** Selection uses `LockedInputPolicy::Exclude`, so notes a proposal or PCZT has locked stay in the pool, and so do notes that lack the default confirmations. Both the quote and the send check the block size with the proposal's own `check_transaction_size` and the ZIP 218 limits of SPEND-12. Both paths refuse an oversized transaction before returning any amounts, even if the balance has changed since approval.

6. **The idempotency key keeps its CORE-5 meaning.** The key is bound to the transaction before submission. A retry under a bound key returns and resubmits that transaction without selecting notes or comparing the approval. The swept notes are spent by then, so a new selection would find nothing to pay, and a retry never builds a second transaction.

7. **Report the fee of the transaction that was sent.** The send returns the fee from the prepared transaction. A replay uses the stored fee of the bound transaction (SPEND-4), even if the caller supplied a different approval.

8. **Other storage implementations can opt in.** `WalletStorage::propose_shielded_sweep` and `WalletStorage::prepare_shielded_sweep` take a network-tagged `ShieldedSweepRequest`. The latter also takes the approved amounts and the seed. Both return `StorageError::OperationUnsupported` by default.

## Consequences

- A host can empty a pool with one quote, one approval, and one call, and never computes a fee.
- An operator's approval bounds the send. A changed wallet fails the send with the current quote instead of paying a different amount.
- A host must release or finalize every dispense hold before sweeping the account.
- Sweeping several pools takes one call per pool, each with its own quote and key.
- A pool with more notes than one transaction can carry cannot be swept in one call. The host must first consolidate notes or send part of the balance with `Wallet::send_payment`.
- The quote and the send select notes separately, so a busy wallet may need to quote again before a send succeeds.

## Alternatives considered

- **Use the whole balance at send time.** A new receipt could increase the payment beyond the approved amount.
- **Set an upper limit.** A reduced payment could leave funds behind. An exact approval also catches that change.
- **Select from several pools automatically.** Each pool crossing has privacy consequences. The operator chooses the source pool explicitly.
- **Allow a two-step TEX payment.** A failure between steps leaves the first transaction outside the idempotency binding (ADR-0009).
- **Subtract the held amount.** A hold reserves an amount across the account. The upstream sweep cannot leave an arbitrary amount behind without creating change.
