# ADR-0011: Retrieve Shielded Receive Memos Only on Request

| Field | Value |
|-------|-------|
| Status | Accepted on 2026-12-14 |
| Product | Zally |
| Domain | Memo retrieval, chain-source privacy, received-transaction storage |
| Related | [Public interfaces](../architecture/public-interfaces.md) (CHAIN-9, SYNC-15); [ADR-0002 Source failure posture](0002-source-failure-posture.md) |

## Context

Compact blocks carry enough of each shielded output to detect a note and its value, but not its
memo. The memo is only in the full transaction, so reading a memo another wallet attached means
obtaining that transaction's bytes from a chain source.

Sync reads compact blocks by height range, which tells the source nothing about which outputs
belong to the wallet. Requesting a transaction by ID reveals interest in that
payment to the source's operator. A Zinder deployment keeps
transaction bytes only when its ingest `raw_blob_policy` retains them.

## Decision

1. **Only an explicit caller request asks for a transaction.** `Wallet::sync_shielded_receive_memo`
   is the one path that calls `ChainSource::mined_transaction`. Sync, the sync driver, event
   delivery, and storage reads never ask. Retrieving memos automatically would need a new
   decision.

2. **The caller selects a recorded receive.** The call takes an
   account and a `ShieldedReceiveRecord` from `Wallet::list_shielded_receives`. Storage confirms
   that the account received a note in that pool, at that output index and mined height, before
   any chain call. A caller cannot steer the wallet into asking about arbitrary transactions.

3. **The source's answer must match the wallet's record exactly.** The source must serve the
   wallet's network, hold the transaction in a canonical block its epoch makes visible, at the
   height and with the hash the wallet stored for the receive, and serve bytes that parse as
   exactly that transaction ID with no trailing bytes. Because the ZIP-244 transaction ID commits
   to the output ciphertexts, a matching ID authenticates the memo.

4. **Validate the receipt before writing.** In one storage step the wallet rechecks the
   block hash and the receive. A rewind during the lookup can invalidate either. It uses
   librustzcash's `decrypt_transaction` and compares the decrypted note to the scanned
   note for the same account, pool, and output index. A mismatched compact receipt must
   leave even other outputs and the retrieval queue untouched.

5. **Store a matching transaction as received.** Only after this check does
   `store_decrypted_tx` commit the transaction and its other relevant outputs. A foreign
   transaction has no local creation time and enters no pending broadcast, idempotency,
   hold, or reverted-broadcast ledger.

6. **A missing capability is an error, never an empty memo.** `ShieldedReceiveMemo::NotRetrieved`
   describes what the wallet holds. A source that keeps no bytes fails with
   `TransactionBytesUnavailable`, wrong bytes fail with `MalformedTransaction`, and a source or
   storage backend that does not implement the new trait methods fails with
   `OperationUnsupported`. Each default implementation returns that error rather than succeeding
   silently.

7. **The call does not retry.** Each chain read waits at most
   `WalletOptions::source_lookup_timeout_ms`, and a timeout is retryable. The caller decides
   whether to retry from the error's posture, as ADR-0002 describes.

## Consequences

- A receive found by scanning reports no memo until a caller asks for it. Each request reveals
  that receive's transaction to the source, so a host should ask only for the memos it needs,
  through a source trusted with that link.
- A deployment that wants memos needs a source that retains transaction bytes.
- `Wallet::read_text_memo` continues to read both sent and received outputs. The upstream
  `v_tx_outputs` view merges both sides of a self-payment. If multiple pools have an output at
  the requested index, the call returns `None`. The pool-specific read remains unambiguous.
- Memo contents never appear in logs or `Debug` output.

## Alternatives considered

- **Retrieve every receive's transaction during sync**, as librustzcash's transaction data
  requests allow. Rejected because it reveals every receive to the source and removes the privacy
  compact-block sync provides.
- **A wallet call that accepts transaction bytes from the caller**, so a host can obtain them from
  a node it runs. `WalletStorage::record_shielded_receive_transaction` already verifies bytes from
  any origin, so this can be added once a host needs it.
- **librustzcash's `get_memo` for incoming payments.** Rejected because it returns a sent note's memo before a
  received one, so a read could report the memo of an output the wallet paid to someone else.

## Revision History

- 2026-12-14: Accepted.
