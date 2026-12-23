# ADR-0012: Mempool Read Boundary

| Field | Value |
|-------|-------|
| Status | Accepted on 2026-12-14 |
| Product | Zally |
| Domain | Chain-plane mempool reads, cursor recovery, redaction |
| Related | [ADR-0001 Zinder-only chain source](0001-zinder-only-chain-source.md); [ADR-0002 Source failure posture](0002-source-failure-posture.md); [ADR-0004 RPC byte order](0004-rpc-byte-order-hex-conversion.md); [Public interfaces](../architecture/public-interfaces.md) CHAIN-8 and OBS-7; [Error vocabulary](../reference/error-vocabulary.md) |

## Context

Operators can learn that a node observed a payment before a block includes it. An
unmined transaction can also be evicted, replaced, or observed again after a reorg.
Ordinary wallet sync must continue to work on sources without a mempool.

Zinder offers two optional capabilities, `chain.snapshot.mempool_v1` and
`chain.events.mempool_v1`. Events have their own cursors and sequence numbers.
A new consumer needs both the current contents and the changes that arrive while
it reads them.

## Decision

1. **Keep the capability optional.** `MempoolSource` extends `ChainSource` with
   `mempool_snapshot` and `mempool_event_envelopes`. `ZinderChainSource` checks
   each capability only when that read is requested. Ordinary sync keeps the
   same trait and required capabilities.
2. **Read pages before subscribing.** Start with `MempoolSnapshotRequest::first_page`,
   follow `next_page_request`, then subscribe from the last page's `event_stream_start`.
   Every page carries the event cursor from the start of the walk. When no event
   had been applied, start with `EarliestRetained`. The same transaction can appear
   on a page and in the stream. Consumers apply changes idempotently.
3. **Validate each page.** Reject a network mismatch, a changed event anchor, or a
   page larger than requested. A continuing page must contain transactions and a
   nonempty next cursor distinct from the current cursor. The Zinder adapter checks
   that the source certified its snapshot at the epoch's visible tip. Both the
   endpoint decoder and the adapter report malformed pages as
   `MalformedMempoolSnapshot`. Reject page and event cursors from another network
   before making a request.
4. **Stop the stream on error.** Events after a gap would leave the consumer with
   incomplete state. On clean closure, resume after the last applied event.
   On a transient error, retry the same page or resume after
   the last applied event. On `MempoolCursorExpired` or `MempoolCursorInvalid`,
   discard the partial state and read a fresh snapshot. An unknown event kind
   ends the stream. An unknown eviction reason still removes the transaction.
5. **Leave verification to the consumer that needs the bytes.** Each transaction
   carries its network, reported ID in internal byte order, serialized bytes, and
   the tip height at first observation. Consumers that parse transactions must
   verify the ID before using the contents. Debug output omits transaction bytes
   and opaque cursors.
6. **Keep observations advisory.** Even a `Mined` event names only the block the
   source observed. Canonical sync determines whether to credit a payment. These
   reads leave the wallet database, balances, holds, and payment keys untouched.
7. **Observe an account's pending receives in the wallet.**
   `Wallet::observe_pending_receives` applies decisions 2 through 6 for one account.
   It yields a `Snapshot` first and after every fresh snapshot, then `Added` and
   `Removed` for transactions that pay the account. Before decrypting, the wallet
   checks each transaction's network and parses it under the consensus rules for
   the height after `observed_at_height`. It rejects trailing bytes and an ID the
   bytes do not commit to, and a failure ends the stream with
   `MempoolTransactionUnverified`. Trial decryption uses the account's stored UFVK,
   with `observed_at_height` as the chain tip. It keeps only incoming outputs to
   external receivers and reads no memo into a record. Recovery from failed reads
   uses the wallet's `RetryPolicy`, counting consecutive failures since the last
   applied event, so a source that keeps failing ends the stream instead of
   looping. A clean close after an event resumes at that cursor without
   spending a retry. The observation keeps pending receives only in memory.
   An `Invalidated` event removes the provisional record even if the source cannot
   give a reason. The canonical scan may still confirm the payment.

## Consequences

- Existing `ChainSource` implementations can continue to serve sync. Operators
  using a source without the requested capability get `CapabilitiesUnavailable`.
- The Zinder 1.0.0-beta.1 client retains cursors to detect replay and rejects a
  stream beyond 65,536 cursors or 8 MiB of cursor bytes. Its error has the same type as a
  malformed event. The adapter ends each subscription at 32,768 events or
  4 MiB of cursor bytes, leaving room for the last response. A typed upstream
  resume signal would remove the need for a local limit.
- Cursor state is local to the source. Zinder 1.0.0-beta.1 refuses an unrecognized
  event cursor without a typed reason, so it reaches the caller as a retryable
  `Indexer` error instead of `MempoolCursorInvalid`. This includes cursors from a
  Zinder 0.x store, which a 1.0 store cannot authenticate. Start from a fresh
  snapshot after a restart or repeated resume failures. The adapter does not
  match on the message text. A typed upstream reason would allow immediate recovery.
- Callers tracking known transaction IDs need no consensus parser. Callers
  inspecting incoming notes pay the cost of local decryption.
- Hosts can show a payment before it is mined without a schema or sync change, and
  still credit it only from canonical sync. Every fresh snapshot trial-decrypts the
  whole mempool again. An event stream that keeps dropping while no event arrives
  spends the recovery budget, and the host then observes again.

## Revision History

- 2026-12-23: Confirmed the cursor limits and the untyped refusal of an
  unrecognized event cursor on Zinder 1.0.0-beta.1.
- 2026-12-14: Added decision 7, wallet observation of an account's pending shielded
  receives.
