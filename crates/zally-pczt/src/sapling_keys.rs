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

/// Returns the proof-generation key that checks an account spend's nullifier.
///
/// Change and shielded notes belong to the internal scope, whose nullifier key differs from the
/// external one. Any other spend gets the external key, so a note the account did not receive
/// fails the nullifier check. Both scopes share the spend authorizing key.
pub(crate) fn account_proof_generation_key(
    spend: &Spend,
    account_key: &ExtendedSpendingKey,
) -> Option<ProofGenerationKey> {
    let viewing_key = account_key.to_diversifiable_full_viewing_key();
    let scope = spend
        .recipient()
        .as_ref()
        .and_then(|recipient| receiving_scope(recipient, &viewing_key))
        .unwrap_or(Scope::External);
    scope_proof_generation_key(account_key, scope)
}

/// Whether `spend` claims the account's authority.
///
/// A spend claims it when its randomized verification key derives from the account's spend
/// authorizing key, the account received its note, or it carries one of the account's
/// proof-generation keys. Another party's spend and a dummy spend claim none of these. A claim
/// does not make the spend consistent; the upstream signer checks that before signing.
pub(crate) fn is_account_spend(spend: &Spend, account_key: &ExtendedSpendingKey) -> bool {
    let viewing_key = account_key.to_diversifiable_full_viewing_key();
    let external = &viewing_key.fvk().vk;
    let internal = viewing_key.to_internal_fvk().vk;
    let has_account_randomized_key = spend
        .alpha()
        .as_ref()
        .is_some_and(|alpha| external.ak().randomize(alpha) == *spend.rk());
    let is_account_recipient = spend
        .recipient()
        .as_ref()
        .is_some_and(|recipient| receiving_scope(recipient, &viewing_key).is_some());
    let has_account_proof_key = spend.proof_generation_key().as_ref().is_some_and(|key| {
        let spend_viewing_key = key.to_viewing_key();
        spend_viewing_key == *external || spend_viewing_key == internal
    });
    has_account_randomized_key || is_account_recipient || has_account_proof_key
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

fn scope_proof_generation_key(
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
            assert!(!is_account_spend(dummy, &account_key));
            assert!(owned_proof_generation_key(dummy, &account_key).is_none());
        }
        Ok(())
    }
}
