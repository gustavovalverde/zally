# ADR-0010: Paged Account Transaction History

| Field | Value |
|-------|-------|
| Status | Accepted on 2026-12-14 |
| Product | Zally |
| Domain | Wallet read surface, storage contract, cursor encoding, reorg handling |
| Related | [Public interfaces](../architecture/public-interfaces.md); [ADR-0005 Wallet sync](0005-wallet-sync-resume-anchor-cadence.md); [Error vocabulary](../reference/error-vocabulary.md) |

## Context

Operators reconcile deposits, payouts, and fees against an account's mined activity. Zally exposed
balances, unspent notes, and shielded receives, but no per-transaction view of how each mined
transaction changed the balance. Hosts that needed one had to read librustzcash tables directly,
outside Zally's typed and network-tagged surface.

`zcash_client_sqlite` already nets, per account and transaction, every output the wallet received
and every output it spent, in the `v_transactions` view. Its `account_balance_delta` and
`fee_paid` columns are the amounts a history needs.

Two chain behaviors shape paging. The tip advances while a caller reads pages, and a reorg can
rewind and replace scanned blocks between two pages. Offset paging repeats or skips entries in
both cases.

## Decisions

1. **The history reads upstream `v_transactions`.** Zally does not reimplement the netting. A row
   is a transaction of the requested account with a mined height at or below the listing's
   anchor. Unmined, expired, and rewound transactions are excluded because their mined height is
   unset. Entries expose the transaction ID, mined height, signed `delta_zat`, and `fee_zat`.

2. **Only the contiguous fully scanned range is listed.** The anchor of a first page is the
   wallet's fully scanned block, the highest block such that every block from the birthday through
   it is scanned. Activity above a scan gap is not listed until the gap closes, so a listing never
   shows a later transaction while an earlier one is still unscanned.

3. **Pages use keyset order, pinned to the anchor block.** Entries are ordered by mined height,
   then by transaction ID in internal byte order, both descending. The cursor carries the anchor's
   height and block hash, and the last returned entry's height and transaction ID. A later page
   reads only rows at or below the anchor and strictly after that entry. Blocks mined above the
   anchor appear only when a new listing starts, so an advancing tip neither repeats nor skips
   entries.

4. **A replaced anchor fails the page instead of guessing.** A later page requires the wallet to
   hold the anchor's block hash at the anchor's height and to be fully scanned through it. If it is
   not, the page fails with `StorageError::TransactionHistoryAnchorReorganized`, surfaced as
   `WalletError::TransactionHistoryCursorStale` with posture `restartable`, and the caller lists
   again from the first page. A reorg strictly above the anchor leaves the listing valid. The
   check is conservative: a reorg at or below the anchor invalidates the cursor even when no
   listed transaction changed. The anchor check, the rows, and the returned scan and settlement
   watermarks are read in one wallet-db actor step, so no write lands between them.

5. **The cursor is a versioned, opaque byte string.** `TransactionHistoryCursor::to_bytes` emits
   version 1, which is 90 bytes in this order: the version byte, a network code (0 mainnet,
   1 testnet, 2 regtest), the account UUID (16 bytes), the anchor height (big-endian `u32`), the
   anchor block hash (internal byte order), the entry's mined height (big-endian `u32`), and its
   transaction ID (internal byte order). `from_bytes` refuses any other length or version, an
   unknown network code, and an entry above its anchor. A future layout takes a new version byte.
   The cursor carries no keys, amounts, memos, or addresses. A cursor for another account or
   network fails with `WalletError::TransactionHistoryCursorScopeMismatch` before storage is read.

6. **An unknown fee is not a zero fee.** `fee_zat` is `None` when the wallet does not know the
   fee, which is the usual case for a transaction it did not create.

7. **The history is bounded by local knowledge.** It reports what the wallet's scan, its
   transparent UTXO refresh, and its own spends recorded. A transparent spend made with the same
   keys by other software, or an output spent before the wallet first saw it, is absent, so the
   history is not a full record of the account's transparent addresses. Entries carry no memos,
   addresses, or raw transaction bytes.

8. **The storage method is additive.** `WalletStorage::list_transaction_history` has a default
   that fails with `StorageError::TransactionHistoryUnsupported` (`requires_operator`), so existing
   backends compile and a backend without history never answers with a silently empty page.

9. **Pages are bounded.** A request holds between 1 and 500 entries; values outside that range
   are clamped.

## Consequences

- Hosts read reconciliation-grade history through typed, network-tagged values and resume it
  safely across restarts by storing the cursor bytes.
- `v_transactions` aggregates over the wallet's transactions on each page. This is acceptable for
  operator wallets; a wallet with a very large history may need an indexed query later, which
  this contract allows because ordering and cursor semantics do not depend on the view.
- A deep reorg forces a restart from the first page even when the listed entries survived it.
