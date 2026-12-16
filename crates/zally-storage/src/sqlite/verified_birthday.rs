//! The pending verified birthday: a wallet created or reset at a verified prior state stays
//! closed to unchecked scans until its first scan passes a check against a verified tree
//! state.

use std::path::Path;

use async_trait::async_trait;
use rusqlite::OptionalExtension as _;
use zally_core::{AccountId, BlockHash, BlockHeight, TreeStateArtifact};
use zally_keys::SeedMaterial;
use zcash_client_sqlite::ExtensionTransaction;

use super::{AccountAnchor, Sqlite, StateCheckedScan};
use crate::error::StorageError;
use crate::wallet::{CheckedBirthdayStorage, ScanRequest, ScanResult};

const PENDING_BIRTHDAY_SELECT_SQL: &str = "SELECT birthday_height, prior_block_hash \
     FROM ext_zally_pending_verified_birthday WHERE id = 0";

/// A verified birthday whose first scan the wallet has not yet checked.
#[derive(Clone, Copy, Debug)]
pub(super) struct PendingVerifiedBirthday {
    birthday: BlockHeight,
    prior_block_hash: BlockHash,
}

impl PendingVerifiedBirthday {
    /// The birthday of an account anchored at the verified `prior` state: the block after it.
    pub(super) fn after(prior: &TreeStateArtifact) -> Result<Self, StorageError> {
        let birthday = prior.height.as_u32().checked_add(1).ok_or_else(|| {
            StorageError::ScanArtifactInvalid {
                field: "prior.height",
                reason: format!("no block follows height {}", prior.height),
            }
        })?;
        Ok(Self {
            birthday: BlockHeight::from(birthday),
            prior_block_hash: prior.block_hash,
        })
    }

    pub(super) const fn birthday(&self) -> BlockHeight {
        self.birthday
    }

    /// Records this birthday as pending in the transaction that creates its account.
    pub(super) fn record(&self, ext: &ExtensionTransaction<'_>) -> Result<(), StorageError> {
        ext.execute(
            "INSERT INTO ext_zally_pending_verified_birthday \
                 (id, birthday_height, prior_block_hash) VALUES (0, ?1, ?2) \
             ON CONFLICT (id) DO UPDATE SET \
                 birthday_height = excluded.birthday_height, \
                 prior_block_hash = excluded.prior_block_hash",
            rusqlite::params![
                self.birthday.as_u32(),
                self.prior_block_hash.as_bytes().as_slice()
            ],
        )
        .map(drop)
        .map_err(|err| ledger_failure(&err, "pending verified birthday record failed"))
    }

    /// Reads the pending birthday through `conn`.
    pub(super) fn find(conn: &rusqlite::Connection) -> Result<Option<Self>, StorageError> {
        let columns = conn
            .query_row(PENDING_BIRTHDAY_SELECT_SQL, [], read_columns)
            .optional()
            .map_err(|err| ledger_failure(&err, "pending verified birthday lookup failed"))?;
        columns.map(Self::from_columns).transpose()
    }

    /// Reads the pending birthday inside the transaction `ext` belongs to.
    pub(super) fn find_in(ext: &ExtensionTransaction<'_>) -> Result<Option<Self>, StorageError> {
        let columns = ext
            .query_row(PENDING_BIRTHDAY_SELECT_SQL, [], read_columns)
            .optional()
            .map_err(|err| ledger_failure(&err, "pending verified birthday lookup failed"))?;
        columns.map(Self::from_columns).transpose()
    }

    /// Reads the pending birthday from the closed wallet database at `db_path`.
    ///
    /// A missing file, or one written before verified birthdays existed, holds none.
    pub(super) fn find_at(db_path: &Path) -> Result<Option<Self>, StorageError> {
        if !db_path.exists() {
            return Ok(None);
        }
        let read_failed = |err: rusqlite::Error| {
            ledger_failure(
                &err,
                "could not read the prior wallet's pending verified birthday",
            )
        };
        let prior = rusqlite::Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(read_failed)?;
        let has_table: bool = prior
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master \
                 WHERE type = 'table' AND name = 'ext_zally_pending_verified_birthday')",
                [],
                |row| row.get(0),
            )
            .map_err(read_failed)?;
        if has_table {
            Self::find(&prior)
        } else {
            Ok(None)
        }
    }

    pub(super) fn scan(
        self,
        ext: &ExtensionTransaction<'_>,
        from_height: BlockHeight,
        from_block_hash: BlockHash,
        scan: impl FnOnce() -> Result<ScanResult, StorageError>,
    ) -> Result<ScanResult, StorageError> {
        if from_height != self.birthday {
            return Err(StorageError::VerifiedBirthdayPending {
                birthday: self.birthday,
            });
        }
        if from_block_hash != self.prior_block_hash {
            return Err(StorageError::ScanStateMismatch {
                height: BlockHeight::from(self.birthday.as_u32().saturating_sub(1)),
                field: "prior.block_hash",
                reason: format!(
                    "scan starts from block {}, but the verified birthday follows block {}",
                    from_block_hash.to_rpc_hex(),
                    self.prior_block_hash.to_rpc_hex()
                ),
            });
        }
        let scanned = scan()?;
        ext.execute(
            "DELETE FROM ext_zally_pending_verified_birthday WHERE id = 0",
            [],
        )
        .map_err(|err| ledger_failure(&err, "pending verified birthday completion failed"))?;
        Ok(scanned)
    }

    fn from_columns((birthday, prior_block_hash): (u32, Vec<u8>)) -> Result<Self, StorageError> {
        let prior_block_hash: [u8; 32] = prior_block_hash.try_into().map_err(|raw: Vec<u8>| {
            StorageError::RowValueOutOfRange {
                column: "ext_zally_pending_verified_birthday.prior_block_hash",
                raw: format!("{} bytes", raw.len()),
            }
        })?;
        Ok(Self {
            birthday: BlockHeight::from(birthday),
            prior_block_hash: BlockHash::from_bytes(prior_block_hash),
        })
    }
}

/// Refuses unchecked scans and rewinds while a verified birthday is pending.
pub(super) fn require_birthday_complete(conn: &rusqlite::Connection) -> Result<(), StorageError> {
    PendingVerifiedBirthday::find(conn)?.map_or(Ok(()), |pending| {
        Err(StorageError::VerifiedBirthdayPending {
            birthday: pending.birthday,
        })
    })
}

fn read_columns(row: &rusqlite::Row<'_>) -> rusqlite::Result<(u32, Vec<u8>)> {
    Ok((row.get(0)?, row.get(1)?))
}

fn ledger_failure(err: &rusqlite::Error, context: &str) -> StorageError {
    StorageError::SqliteFailed {
        reason: format!("{context}: {err}"),
        posture: super::sqlite_failure_posture(err),
    }
}

#[async_trait]
impl CheckedBirthdayStorage for Sqlite {
    async fn create_account_for_verified_birthday(
        &self,
        seed: &SeedMaterial,
        prior: TreeStateArtifact,
    ) -> Result<AccountId, StorageError> {
        let anchor = AccountAnchor::verified(prior, self.options.network)?;
        self.create_account_at(seed, anchor).await
    }

    async fn recreate_with_verified_birthday(
        &self,
        seed: &SeedMaterial,
        prior: TreeStateArtifact,
    ) -> Result<AccountId, StorageError> {
        let anchor = AccountAnchor::verified(prior, self.options.network)?;
        self.rebuild_with_account(seed, anchor).await
    }

    async fn pending_verified_birthday(&self) -> Result<Option<BlockHeight>, StorageError> {
        self.with_ledger(|ledger| {
            Ok(PendingVerifiedBirthday::find(ledger)?.map(|pending| pending.birthday))
        })
        .await
    }

    async fn scan_pending_birthday(
        &self,
        request: ScanRequest,
        expected: TreeStateArtifact,
    ) -> Result<Option<ScanResult>, StorageError> {
        let start = request.from_height;
        let prior = request.from_state.block_hash;
        let scan = StateCheckedScan::new(request, expected, self.options.network)?;
        self.with_db_mut_and_ledger(move |db, ledger| {
            let scanned = db.transactionally_with_extension(|wdb, ext| {
                PendingVerifiedBirthday::find_in(ext)?
                    .map(|pending| pending.scan(ext, start, prior, || scan.run(wdb)))
                    .transpose()
            })?;
            if scanned.is_some() {
                super::restore_pending_pczt_locks(db, ledger)?;
            }
            Ok(scanned)
        })
        .await
    }
}
