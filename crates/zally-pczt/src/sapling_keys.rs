//! Sapling proof-generation keys for the spends an account owns.

use sapling::ProofGenerationKey;
use sapling::keys::FullViewingKey;
use sapling::pczt::{Spend, VerifyError};
use sapling::zip32::ExtendedSpendingKey;

/// Returns the proof-generation key of the account scope that owns the note `spend` spends,
/// or `None` when the note belongs to another key.
///
/// Change and shielded notes belong to the internal scope, whose nullifier key differs from the
/// external one. A spend missing its note components cannot be attributed and gets the external
/// key; both scopes share the spend authorizing key.
pub(crate) fn owned_proof_generation_key(
    spend: &Spend,
    account_key: &ExtendedSpendingKey,
) -> Option<ProofGenerationKey> {
    let viewing_key = account_key.to_diversifiable_full_viewing_key();
    if !belongs_to_another_key(spend, viewing_key.fvk()) {
        return Some(account_key.expsk().proof_generation_key());
    }
    if !belongs_to_another_key(spend, &viewing_key.to_internal_fvk()) {
        return account_key
            .derive_internal()
            .map(|internal_key| internal_key.expsk().proof_generation_key());
    }
    None
}

fn belongs_to_another_key(spend: &Spend, viewing_key: &FullViewingKey) -> bool {
    matches!(
        spend.verify_nullifier(Some(viewing_key)),
        Err(VerifyError::WrongFvkForNote)
    )
}
