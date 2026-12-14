//! Sapling proof-generation keys for the spends an account owns.

use sapling::pczt::Spend;
use sapling::zip32::{DiversifiableFullViewingKey, ExtendedSpendingKey};
use sapling::{PaymentAddress, ProofGenerationKey};
use zip32::Scope;

/// Returns the proof-generation key of the account scope that received the note `spend`
/// spends, or `None` when the note belongs to another key.
///
/// A spend missing its recipient cannot be attributed and gets the external key.
pub(crate) fn owned_proof_generation_key(
    spend: &Spend,
    account_key: &ExtendedSpendingKey,
) -> Option<ProofGenerationKey> {
    let viewing_key = account_key.to_diversifiable_full_viewing_key();
    match spend.recipient() {
        Some(recipient) => {
            scope_proof_generation_key(account_key, receiving_scope(recipient, &viewing_key)?)
        }
        None => scope_proof_generation_key(account_key, Scope::External),
    }
}

/// How a Sapling spend relates to the account's keys.
pub(crate) enum SaplingSpendOwnership {
    /// Nothing in the spend names the account, as for another party's or a dummy spend.
    Foreign,
    /// The spend names the account, and every key field it carries agrees with the account.
    /// `scope` is the account scope its recipient or proof-generation key names, if either is
    /// present.
    Account { scope: Option<Scope> },
    /// The spend names the account in one key field and contradicts it in another, or its
    /// recipient and proof-generation key name different account scopes.
    Inconsistent,
}

/// Classifies `spend` by the key fields it carries: the randomized verification key that its
/// randomizer derives from the account's key, its note's recipient, and its proof-generation key.
///
/// A redacted field is no evidence either way. Both scopes share the spend authorizing key, so
/// only the recipient and the proof-generation key name a scope.
pub(crate) fn sapling_spend_ownership(
    spend: &Spend,
    account_key: &ExtendedSpendingKey,
) -> SaplingSpendOwnership {
    let viewing_key = account_key.to_diversifiable_full_viewing_key();
    let recipient_scope = spend
        .recipient()
        .as_ref()
        .map(|recipient| receiving_scope(recipient, &viewing_key));
    let proof_key_scope = spend
        .proof_generation_key()
        .as_ref()
        .map(|key| proof_generation_key_scope(key, &viewing_key));
    let key_fields = [
        spend
            .alpha()
            .as_ref()
            .map(|alpha| viewing_key.fvk().vk.ak().randomize(alpha) == *spend.rk()),
        recipient_scope.map(|scope| scope.is_some()),
        proof_key_scope.map(|scope| scope.is_some()),
    ];
    let has_matching_field = key_fields.contains(&Some(true));
    let has_conflicting_field = key_fields.contains(&Some(false));
    match (
        has_matching_field,
        has_conflicting_field,
        recipient_scope.flatten(),
        proof_key_scope.flatten(),
    ) {
        (false, ..) => SaplingSpendOwnership::Foreign,
        (true, true, ..) => SaplingSpendOwnership::Inconsistent,
        (true, false, Some(recipient), Some(proof_key)) if recipient != proof_key => {
            SaplingSpendOwnership::Inconsistent
        }
        (true, false, recipient, proof_key) => SaplingSpendOwnership::Account {
            scope: recipient.or(proof_key),
        },
    }
}

fn receiving_scope(
    recipient: &PaymentAddress,
    viewing_key: &DiversifiableFullViewingKey,
) -> Option<Scope> {
    [Scope::External, Scope::Internal]
        .into_iter()
        .find(|&scope| {
            viewing_key
                .to_ivk(scope)
                .to_payment_address(*recipient.diversifier())
                .as_ref()
                == Some(recipient)
        })
}

fn proof_generation_key_scope(
    key: &ProofGenerationKey,
    viewing_key: &DiversifiableFullViewingKey,
) -> Option<Scope> {
    let spend_viewing_key = key.to_viewing_key();
    if spend_viewing_key == viewing_key.fvk().vk {
        Some(Scope::External)
    } else if spend_viewing_key == viewing_key.to_internal_fvk().vk {
        Some(Scope::Internal)
    } else {
        None
    }
}

pub(crate) fn scope_proof_generation_key(
    account_key: &ExtendedSpendingKey,
    scope: Scope,
) -> Option<ProofGenerationKey> {
    match scope {
        Scope::External => Some(account_key.expsk().proof_generation_key()),
        Scope::Internal => account_key
            .derive_internal()
            .map(|internal_key| internal_key.expsk().proof_generation_key()),
    }
}

#[cfg(test)]
mod tests {
    use rand::{SeedableRng, rngs::StdRng};
    use sapling::builder::{Builder, BundleType, Error};
    use sapling::note_encryption::Zip212Enforcement;
    use sapling::value::NoteValue;
    use sapling::{Anchor, pczt::Bundle};

    use super::*;

    /// A Sapling bundle with no real spends, which the builder pads with one dummy spend.
    fn bundle_with_a_dummy_spend(recipient: PaymentAddress) -> Result<Bundle, Error> {
        let mut builder = Builder::new(
            Zip212Enforcement::On,
            BundleType::Transactional {
                bundle_required: true,
            },
            Anchor::empty_tree(),
        );
        builder.add_output(None, recipient, NoteValue::ZERO, [0; 512])?;
        builder
            .build_for_pczt(StdRng::from_seed([7; 32]))
            .map(|(bundle, _)| bundle)
    }

    #[test]
    fn a_dummy_spend_uses_its_own_key() -> Result<(), &'static str> {
        let account_key =
            ExtendedSpendingKey::master(&[0x3c; 32]).ok_or("master key derivation failed")?;
        let account_address = account_key
            .to_diversifiable_full_viewing_key()
            .default_address()
            .1;
        let bundle = bundle_with_a_dummy_spend(account_address)
            .map_err(|_| "dummy bundle construction failed")?;

        assert_eq!(bundle.spends().len(), 1);
        for dummy in bundle.spends() {
            assert_eq!(dummy.value().map(|zat| zat.inner()), Some(0));
            assert!(dummy.proof_generation_key().is_some());
            assert!(matches!(
                sapling_spend_ownership(dummy, &account_key),
                SaplingSpendOwnership::Foreign
            ));
            assert!(owned_proof_generation_key(dummy, &account_key).is_none());
        }
        Ok(())
    }
}
