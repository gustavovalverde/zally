# ADR-0010: Paged Account Transaction History

| Field | Value |
|-------|-------|
| Status | Accepted on 2026-12-14 |
| Product | Zally |
| Domain | Wallet read surface, storage contract, cursor encoding, reorg handling |
| Related | [Public interfaces](../architecture/public-interfaces.md); [ADR-0005 Wallet sync](0005-wallet-sync-resume-anchor-cadence.md); [Error vocabulary](../reference/error-vocabulary.md) |

## Context

Operators reconcile deposits, payouts, and fees against mined transactions. A list of unspent
notes omits activity once a note is spent. The upstream `v_transactions` view already nets
the wallet's inputs and outputs per account and records the fee when known.

The chain can advance or reorganize while a host reads pages. Paging by offset can repeat
or skip transactions in either case.

## Decisions

1. **Report observed activity.** Read `v_transactions` for one account. Each entry carries
   the network, transaction ID, mined height, signed `delta_zat` (received minus spent),
   and optional `fee_zat`. Unknown fees stay `None`. Entries omit memos, addresses, and
   raw transaction bytes. Pending and reverted transactions have no mined height and
   stay out of the listing.
2. **Pin the first page to the contiguous scan.** Include only entries at or below the
   fully scanned block. Sort by descending mined height and then descending transaction
   ID in internal byte order. Resume strictly after the last returned pair. The wallet
   clamps the requested page size to 1 through 500 entries.
3. **Restart after a reorg that replaces the anchor.** In one storage operation, check
   the anchor's height and hash, read the rows, and read the scan and settlement heights.
   If the anchor changed or the scan no longer reaches it, return
   `WalletError::TransactionHistoryCursorStale` with posture `restartable`. A reorg
   above the anchor leaves the cursor valid.
4. **Bind cursors to their account and network.** A cursor's version 1 encoding is 90 bytes.
   The first two bytes are the version and the network code (0 mainnet, 1 testnet, 2 regtest).
   These precede the account UUID (16 bytes), anchor height and block hash, and entry height and
   transaction ID. Heights are big-endian `u32`. Both 32-byte hashes use internal byte order.
   `TransactionHistoryCursor::from_bytes(network, bytes)` checks the version, length, network
   tag, and height order. Regtest schedules share a tag. The wallet checks the account and
   network before reading storage. The cursor identifies a position and grants no authority.
5. **Keep the storage extension optional.** The default implementation returns
   `StorageError::OperationUnsupported` with posture `requires_operator`. An unsupported
   backend must be distinguishable from an account without activity.

## Consequences

- A host can resume across restarts without missing or repeating entries solely because
  the tip advanced. The anchor fixes the chain boundary. It does not freeze wallet
  knowledge. Later scans, transparent refreshes, or transaction lookups can add information
  below the anchor. Restart from the first page to include those changes.
- A wallet can miss transparent activity, including outputs spent before discovery.
  The listing covers the activity this wallet observed.
- Each page runs the upstream aggregate view. Bounding the page controls the number of
  returned rows, while query cost can still grow with account history.
