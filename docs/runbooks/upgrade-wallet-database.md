# Runbook: Upgrade a Wallet Database

## Purpose

A Zally release that moves to a newer `zcash_client_sqlite` migrates the wallet database the first time it opens it. The migrations are one-way. Rolling back to an older Zally afterwards is not supported; the way back is to restore a backup taken before the upgrade.

Moving from Zally 0.3.0, which uses `zcash_client_sqlite 0.23.0`, to a release on `0.24.0` applies 13 wallet migrations. A database from `0.22.0-rc.4` gets 31. Accounts, addresses, notes, dispense holds, PCZT input locks, and idempotency keys stay as they were. Most wallets need no rescan; [Rescans below the birthday](#rescans-below-the-birthday) covers the exception. Most migrations return `CannotRevert` when asked to roll back, and Zally has no rollback path.

## Rescans below the birthday

From `0.24.0`, a transparent output found below the wallet's birthday lowers the birthday to that output's height. This can happen at any time:

- During the upgrade, if a stored transaction shows such an output or a spend.
- After the upgrade, whenever `Wallet::refresh_transparent_utxos` or the sync driver finds such an output.

The next syncs scan every block from the new birthday up to the old one, including any scanned before. Until they finish:

- The fully scanned height, `WalletStatus::scanned_height`, stays below the old birthday.
- Transaction history omits everything mined above that height.
- A pending broadcast gets no verdict above that height, so its idempotency key and its inputs stay reserved for longer.

Shielded notes the wallet could already spend stay spendable, except for short periods while the wallet scans the newest blocks. During such a period the shielded spendable balance reads 0. Payments fail with `WalletError::InsufficientBalance`, or with `WalletError::ProposalRejected` of kind `Other` and the reason `ScanRequired`. Both report `not_retryable`, so a host that follows the posture does not retry them. The period can start in two ways:

- The old birthday was within about 100 blocks of the tip. It lasts until the next syncs scan those newest blocks.
- During the rescan, three or more blocks arrive between two sync steps. It lasts until the wallet scans them.

The notes become spendable again before the rescan of the older blocks finishes. Let sync continue, then retry the payment. Do not reset the wallet.

The rescan is complete when the scanned height reaches the tip. To avoid a surprise rescan, create or restore a wallet with a birthday at or below its first transparent payment.

## Outstanding signing requests

Before upgrading from Zally 0.3.0, reconcile every PCZT sent to an external signer. For a pending proposal in that release, the input lock ends 100 blocks after the proposal's target height. A PCZT can remain mineable beyond that height. The upgrade preserves the remaining lifetime of a lock that still belongs to the proposal. It cannot infer the transaction expiry or restore a lock that the old wallet already lost.

Keep the original PCZT and any signature responses. After a rebuild and rescan of the same account, complete the reserved proposal with those files. When the old database still held the pending lock at upgrade, the wallet can recognize its original account even if the rebuild changed the database identifier. If the lock was already gone, check the signer's records and the chain before authorizing a replacement.

For an unmined payment already extracted by 0.3.0, the upgrade checks the retained PCZT against the stored transaction. It recovers the original account from the recorded spends and reserves those inputs through expiry. If submission is still needed after a rebuild, use the original signed PCZT. With zero expiry, each input remains reserved until a transaction spends it on chain. If a reorg removes that spend, the next scan restores the reservation. A previous rebuild may already have discarded the spend records. If that happened or you see `retained_pczt_unverified`, check outstanding payments against the chain and the signer's records before reusing funds. Rebuilding the wallet never submits these payments.

Keep a single broadcaster. Check whether each payment has already been submitted, and finish it before selecting those inputs again. Abandon a proposal only after accounting for every copy that could still be signed or broadcast. See [the external signing runbook](sweep-with-pczt.md).

## Steps

1. Stop every process that opens the wallet database.
2. Back up the database together with its write-ahead log files, from the same stopped state:

   ```sh
   backup_dir="/var/backups/zally/$(date -u +%Y%m%dT%H%M%SZ)"
   mkdir -p "$backup_dir"
   for file in wallet.db wallet.db-wal wallet.db-shm; do
     if [ -e "$file" ]; then cp -p "$file" "$backup_dir/"; fi
   done
   ```

3. Start the new release. Its first `open_or_create` applies the migrations. A failure surfaces as `StorageError::MigrationFailed` (`requires_operator`); restore the backup before retrying.
4. Check that the account ID, balance, and exposed addresses match what the old release reported, and that sync makes progress.

## Rolling back

Stop the wallet, replace `wallet.db`, `wallet.db-wal`, and `wallet.db-shm` with the backed-up files (remove any of them the backup does not contain), and start the older release.

Never point an older release at an upgraded database. It does not refuse it: its migrator skips migrations it does not know, so it opens the database and then runs against tables and data it does not maintain. For example, Zally 0.3.0 opens a database that a release on `zcash_client_sqlite 0.24.0` migrated, and then fails each balance read with `no such column: rn.witness_stabilized`.

Do not use `Wallet::reset_to_birthday` to undo an upgrade. It rebuilds the derived chain state with the release that runs it, so the rebuilt database carries that release's schema. It keeps Zally's payment ledger (send idempotency records, dispense holds, retained finalized PCZTs, pending and reverted broadcasts, and the chain-event cursor), but it discards the transaction records `zcash_client_sqlite` keeps, and nothing in it can return the database to the older schema. Only the backup can.

Zally adds its own ledger tables (`ext_zally_*`) on open without a migration. A release that adds one creates it empty the first time it opens the database; an older release ignores tables it does not know.
