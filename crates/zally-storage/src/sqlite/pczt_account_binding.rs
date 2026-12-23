//! The wallet account a PCZT names in the metadata `zcash_client_backend` attaches to it, and
//! its rebinding to the account a rebuild from the birthday creates for the same key.
//!
//! `create_pczt_from_proposal` records the funding account under a global proprietary key and
//! each internal recipient's account under an output proprietary key, as postcard encodings of
//! types `zcash_client_backend` keeps private. The layouts below match the pinned release with
//! `transparent-inputs` enabled. A value is read only when it encodes back to the same bytes.

use std::collections::BTreeMap;

use pczt::roles::updater::Updater;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zally_core::FailurePosture;
use zcash_client_sqlite::AccountUuid;

use crate::error::StorageError;

const PROPOSAL_ACCOUNT_KEY: &str = "zcash_client_backend:proposal_info";
const OUTPUT_RECIPIENT_KEY: &str = "zcash_client_backend:output_info";

/// Layout of `zcash_client_backend`'s `ProposalInfo<AccountUuid>`.
#[derive(Debug, Deserialize, Serialize)]
struct ProposalAccountBinding {
    from_account: AccountUuid,
    target_height: u32,
}

/// Layout of `zcash_client_backend`'s `PcztRecipient<AccountUuid>`. The variant order is the
/// encoded tag.
#[derive(Debug, Deserialize, Serialize)]
enum OutputRecipient {
    External,
    EphemeralTransparent { receiving_account: AccountUuid },
    InternalShielded { receiving_account: AccountUuid },
    InternalTransparent { receiving_account: AccountUuid },
}

impl OutputRecipient {
    const fn receiving_account(&self) -> Option<AccountUuid> {
        match self {
            Self::External => None,
            Self::EphemeralTransparent { receiving_account }
            | Self::InternalShielded { receiving_account }
            | Self::InternalTransparent { receiving_account } => Some(*receiving_account),
        }
    }

    const fn with_receiving_account(self, receiving_account: AccountUuid) -> Self {
        match self {
            Self::External => Self::External,
            Self::EphemeralTransparent { .. } => Self::EphemeralTransparent { receiving_account },
            Self::InternalShielded { .. } => Self::InternalShielded { receiving_account },
            Self::InternalTransparent { .. } => Self::InternalTransparent { receiving_account },
        }
    }
}

/// Returns a copy of `pczt` whose wallet account metadata names `rebuilt` in place of
/// `recorded`, the account the PCZT was created under.
///
/// The funding account and every internal recipient account must be `recorded`, and the copy
/// must commit to the same transaction as `pczt`. Proofs, signatures, and every other field
/// stay as they are.
pub(super) fn rebind_pczt_account(
    pczt: pczt::Pczt,
    recorded: AccountUuid,
    rebuilt: AccountUuid,
) -> Result<pczt::Pczt, StorageError> {
    let proposal = pczt
        .global()
        .proprietary()
        .get(PROPOSAL_ACCOUNT_KEY)
        .and_then(|encoded| decode_exact::<ProposalAccountBinding>(encoded))
        .filter(|proposal| proposal.from_account == recorded)
        .ok_or_else(|| unbindable("its funding account is not the one its owner recorded"))?;
    let rebound_proposal = encode(&ProposalAccountBinding {
        from_account: rebuilt,
        target_height: proposal.target_height,
    })?;
    let recipients = ReboundRecipients::of(&pczt, recorded, rebuilt)?;
    let committed_tx_id = effects_tx_id(pczt.clone())?;
    let rebound = recipients.apply(pczt, rebound_proposal)?;
    if effects_tx_id(rebound.clone())? != committed_tx_id {
        return Err(unbindable(
            "its rebound copy commits to another transaction",
        ));
    }
    Ok(rebound)
}

/// Rebound output recipient encodings by output index, for each bundle.
type ReboundOutputs = Vec<(usize, Vec<u8>)>;

struct ReboundRecipients {
    sapling: ReboundOutputs,
    orchard: ReboundOutputs,
    ironwood: ReboundOutputs,
    transparent: ReboundOutputs,
}

impl ReboundRecipients {
    fn of(
        pczt: &pczt::Pczt,
        recorded: AccountUuid,
        rebuilt: AccountUuid,
    ) -> Result<Self, StorageError> {
        Ok(Self {
            sapling: rebound_recipients(
                pczt.sapling()
                    .outputs()
                    .iter()
                    .map(pczt::sapling::Output::proprietary),
                recorded,
                rebuilt,
            )?,
            orchard: rebound_recipients(
                pczt.orchard()
                    .actions()
                    .iter()
                    .map(|action| action.output().proprietary()),
                recorded,
                rebuilt,
            )?,
            ironwood: rebound_recipients(
                pczt.ironwood()
                    .actions()
                    .iter()
                    .map(|action| action.output().proprietary()),
                recorded,
                rebuilt,
            )?,
            transparent: rebound_recipients(
                pczt.transparent()
                    .outputs()
                    .iter()
                    .map(pczt::transparent::Output::proprietary),
                recorded,
                rebuilt,
            )?,
        })
    }

    /// Writes the rebound encodings through the Updater role, touching only bundles that name
    /// the account.
    fn apply(self, pczt: pczt::Pczt, proposal: Vec<u8>) -> Result<pczt::Pczt, StorageError> {
        let mut updater = Updater::new(pczt)
            .map_err(|err| StorageError::SqliteFailed {
                reason: format!("pczt updater initialization failed: {err:?}"),
                posture: FailurePosture::NotRetryable,
            })?
            .update_global_with(|mut global| {
                global.set_proprietary(PROPOSAL_ACCOUNT_KEY.to_owned(), proposal);
            });
        if !self.sapling.is_empty() {
            updater = updater
                .update_sapling_with(|mut bundle| {
                    for (index, encoded) in self.sapling {
                        bundle.update_output_with(index, |mut output| {
                            output.set_proprietary(OUTPUT_RECIPIENT_KEY.to_owned(), encoded);
                            Ok(())
                        })?;
                    }
                    Ok(())
                })
                .map_err(|err| {
                    unbindable(format!("its Sapling outputs did not update: {err:?}"))
                })?;
        }
        if !self.orchard.is_empty() {
            updater = updater
                .update_orchard_with(|mut bundle| {
                    for (index, encoded) in self.orchard {
                        bundle.update_action_with(index, |mut action| {
                            action.set_output_proprietary(OUTPUT_RECIPIENT_KEY.to_owned(), encoded);
                            Ok(())
                        })?;
                    }
                    Ok(())
                })
                .map_err(|err| {
                    unbindable(format!("its Orchard actions did not update: {err:?}"))
                })?;
        }
        if !self.ironwood.is_empty() {
            updater = updater
                .update_ironwood_with(|mut bundle| {
                    for (index, encoded) in self.ironwood {
                        bundle.update_action_with(index, |mut action| {
                            action.set_output_proprietary(OUTPUT_RECIPIENT_KEY.to_owned(), encoded);
                            Ok(())
                        })?;
                    }
                    Ok(())
                })
                .map_err(|err| {
                    unbindable(format!("its Ironwood actions did not update: {err:?}"))
                })?;
        }
        if !self.transparent.is_empty() {
            updater = updater
                .update_transparent_with(|mut bundle| {
                    for (index, encoded) in self.transparent {
                        bundle.update_output_with(index, |mut output| {
                            output.set_proprietary(OUTPUT_RECIPIENT_KEY.to_owned(), encoded);
                            Ok(())
                        })?;
                    }
                    Ok(())
                })
                .map_err(|err| {
                    unbindable(format!("its transparent outputs did not update: {err:?}"))
                })?;
        }
        Ok(updater.finish())
    }
}

/// The rebound encoding of each output recipient that names an account, by output index.
fn rebound_recipients<'a>(
    outputs: impl Iterator<Item = &'a BTreeMap<String, Vec<u8>>>,
    recorded: AccountUuid,
    rebuilt: AccountUuid,
) -> Result<ReboundOutputs, StorageError> {
    let mut rebound = Vec::new();
    for (index, proprietary) in outputs.enumerate() {
        let Some(encoded) = proprietary.get(OUTPUT_RECIPIENT_KEY) else {
            continue;
        };
        let recipient = decode_exact::<OutputRecipient>(encoded)
            .ok_or_else(|| unbindable("an output recipient has an unsupported encoding"))?;
        match recipient.receiving_account() {
            None => {}
            Some(account) if account == recorded => {
                rebound.push((index, encode(&recipient.with_receiving_account(rebuilt))?));
            }
            Some(_) => {
                return Err(unbindable(
                    "an output names an account other than the one its owner recorded",
                ));
            }
        }
    }
    Ok(rebound)
}

/// Decodes `encoded` only when the decoded value encodes back to exactly the same bytes.
fn decode_exact<T: DeserializeOwned + Serialize>(encoded: &[u8]) -> Option<T> {
    let decoded = postcard::from_bytes::<T>(encoded).ok()?;
    let reencoded = postcard::to_allocvec(&decoded).ok()?;
    (reencoded == encoded).then_some(decoded)
}

fn encode<T: Serialize>(binding: &T) -> Result<Vec<u8>, StorageError> {
    postcard::to_allocvec(binding)
        .map_err(|err| unbindable(format!("its account metadata did not encode: {err}")))
}

/// The ZIP 244 transaction ID of the effects `pczt` commits to.
fn effects_tx_id(pczt: pczt::Pczt) -> Result<zcash_protocol::TxId, StorageError> {
    super::pczt_transaction_identity(pczt)
        .map(|(tx_id, _)| tx_id)
        .ok_or_else(|| unbindable("its effects have no valid ZIP 244 transaction ID"))
}

fn unbindable(reason: impl std::fmt::Display) -> StorageError {
    StorageError::SqliteFailed {
        reason: format!("PCZT cannot be extracted for the rebuilt account: {reason}"),
        posture: FailurePosture::NotRetryable,
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use pczt::roles::{creator::Creator, io_finalizer::IoFinalizer};
    use rand::{SeedableRng, rngs::StdRng};
    use zcash_keys::keys::transparent::{NonHardenedChildIndex, TransparentKeyScope};
    use zcash_primitives::transaction::builder::{BuildConfig, Builder, BundlePadding};
    use zcash_primitives::transaction::fees::zip317;
    use zcash_protocol::{consensus::BlockHeight, memo::MemoBytes, value::Zatoshis};
    use zcash_transparent::address::TransparentAddress;
    use zcash_transparent::bundle::{OutPoint, TxOut};

    use super::super::PCZT_LOCK_OWNER_PROPRIETARY_KEY as OWNER_KEY;
    use super::*;

    const NU5_BRANCH_ID: u32 = 0xC2D6_D0B4;
    const TARGET_HEIGHT: u32 = 300;
    const UNRELATED_OUTPUT_KEY: &str = "org.zfnd.zally/test-unrelated";
    /// Past the ZIP 212 grace period, which Sapling PCZT outputs require.
    const PAYMENTS_TARGET_HEIGHT: u32 = 40_000;
    const PAYMENT: Zatoshis = Zatoshis::const_from_u64(17_500);
    /// The four payments plus the ZIP 317 fee for two transparent logical actions and two
    /// padded actions in each shielded bundle.
    const COIN: Zatoshis = Zatoshis::const_from_u64(4 * 17_500 + 30_000);

    /// An output of [`payments_pczt`], with the recipient `create_pczt_from_proposal` records
    /// for it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Payment {
        TransparentExternal,
        TransparentChange,
        Sapling,
        Orchard,
    }

    impl Payment {
        const fn recipient(self, receiving_account: AccountUuid) -> OutputRecipient {
            match self {
                Self::TransparentExternal => OutputRecipient::External,
                Self::TransparentChange => {
                    OutputRecipient::InternalTransparent { receiving_account }
                }
                Self::Sapling | Self::Orchard => {
                    OutputRecipient::InternalShielded { receiving_account }
                }
            }
        }
    }

    fn account(byte: u8) -> AccountUuid {
        AccountUuid::from_uuid(uuid::Uuid::from_bytes([byte; 16]))
    }

    fn fixture_failed(err: impl std::fmt::Debug) -> StorageError {
        unbindable(format!("fixture creation failed: {err:?}"))
    }

    fn pczt_with_global(proprietary: &[(&str, Vec<u8>)]) -> Result<pczt::Pczt, StorageError> {
        let created = Creator::new(
            NU5_BRANCH_ID,
            TARGET_HEIGHT + 40,
            1,
            Some([0; 32]),
            Some([0; 32]),
        )
        .map_err(fixture_failed)?
        .build()
        .map_err(fixture_failed)?;
        Ok(Updater::new(created)
            .map_err(fixture_failed)?
            .update_global_with(|mut global| {
                for (key, encoded) in proprietary {
                    global.set_proprietary((*key).to_owned(), encoded.clone());
                }
            })
            .finish())
    }

    /// [`finalized_payments`] with account metadata recorded as `create_pczt_from_proposal`
    /// records it, next to entries that rebinding must keep.
    fn payments_pczt(
        from_account: AccountUuid,
        recipient: impl Fn(Payment) -> Result<Vec<u8>, StorageError>,
    ) -> Result<pczt::Pczt, StorageError> {
        let (finalized, positions) = finalized_payments()?;
        let proposal = proposal_bytes(from_account)?;
        let mut tagged = Updater::new(finalized)
            .map_err(fixture_failed)?
            .update_global_with(|mut global| {
                global.set_proprietary(PROPOSAL_ACCOUNT_KEY.to_owned(), proposal);
                global.set_proprietary(OWNER_KEY.to_owned(), vec![0x42; 32]);
            })
            .finish();
        for (payment, index) in positions {
            tagged = with_output_entries(tagged, payment, index, recipient(payment)?)?;
        }
        Ok(tagged)
    }

    /// An IO-finalized PCZT that spends one transparent coin into each [`Payment`], and the
    /// position of each payment in its bundle.
    fn finalized_payments() -> Result<(pczt::Pczt, [(Payment, usize); 4]), StorageError> {
        let network = zally_core::Network::regtest();
        let account_key = zcash_keys::keys::UnifiedSpendingKey::from_seed(
            &network.to_parameters(),
            &[0x5a; 32],
            zip32::AccountId::ZERO,
        )
        .map_err(fixture_failed)?;
        let (Some(transparent_key), Some(sapling_key), Some(orchard_key)) = (
            account_key.transparent(),
            account_key.sapling(),
            account_key.orchard(),
        ) else {
            return Err(fixture_failed("the test account has every key"));
        };
        let coin_key = transparent_key
            .to_account_pubkey()
            .derive_address_pubkey(TransparentKeyScope::EXTERNAL, NonHardenedChildIndex::ZERO)
            .map_err(fixture_failed)?;
        let coin_address = TransparentAddress::from_pubkey(&coin_key);
        let mut builder = Builder::new(
            network.to_parameters(),
            BlockHeight::from_u32(PAYMENTS_TARGET_HEIGHT),
            BuildConfig::Standard {
                sapling_anchor: Some(sapling::Anchor::empty_tree()),
                orchard_anchor: Some(orchard::Anchor::empty_tree()),
                ironwood_anchor: None,
                orchard_padding: BundlePadding::DEFAULT,
                ironwood_padding: BundlePadding::DEFAULT,
            },
        );
        let coin = TxOut::new(COIN, coin_address.script().into());
        builder
            .add_transparent_p2pkh_input(coin_key, OutPoint::new([1; 32], 0), coin)
            .map_err(fixture_failed)?;
        for _ in [Payment::TransparentExternal, Payment::TransparentChange] {
            builder
                .add_transparent_output(&coin_address, PAYMENT)
                .map_err(fixture_failed)?;
        }
        builder
            .add_sapling_output::<Infallible>(
                None,
                sapling_key.default_address().1,
                PAYMENT,
                MemoBytes::empty(),
            )
            .map_err(fixture_failed)?;
        builder
            .add_orchard_output::<Infallible>(
                None,
                orchard::keys::FullViewingKey::from(orchard_key)
                    .address_at(0_u32, zip32::Scope::Internal),
                PAYMENT,
                MemoBytes::empty(),
            )
            .map_err(fixture_failed)?;
        let built = builder
            .build_for_pczt(StdRng::from_seed([4; 32]), &zip317::FeeRule::standard())
            .map_err(fixture_failed)?;
        let (Some(sapling_index @ 1..), Some(orchard_index @ 1..)) = (
            built.sapling_meta.output_index(0),
            built.orchard_meta.output_action_index(0),
        ) else {
            return Err(fixture_failed(
                "a shielded payment is not shuffled behind a dummy output",
            ));
        };
        let created = Creator::build_from_parts(built.pczt_parts).map_err(fixture_failed)?;
        let finalized = IoFinalizer::new(created)
            .finalize_io(StdRng::from_seed([2; 32]))
            .map_err(fixture_failed)?;
        Ok((
            finalized,
            [
                (Payment::TransparentExternal, 0),
                (Payment::TransparentChange, 1),
                (Payment::Sapling, sapling_index),
                (Payment::Orchard, orchard_index),
            ],
        ))
    }

    /// Records `recipient` and an unrelated entry on the output at `index` of the bundle that
    /// holds `payment`.
    fn with_output_entries(
        pczt: pczt::Pczt,
        payment: Payment,
        index: usize,
        recipient: Vec<u8>,
    ) -> Result<pczt::Pczt, StorageError> {
        let entries = [
            (OUTPUT_RECIPIENT_KEY.to_owned(), recipient),
            (UNRELATED_OUTPUT_KEY.to_owned(), vec![0x24; 8]),
        ];
        let updater = Updater::new(pczt).map_err(fixture_failed)?;
        Ok(match payment {
            Payment::TransparentExternal | Payment::TransparentChange => updater
                .update_transparent_with(|mut bundle| {
                    bundle.update_output_with(index, |mut output| {
                        for (key, encoded) in entries {
                            output.set_proprietary(key, encoded);
                        }
                        Ok(())
                    })
                })
                .map_err(fixture_failed)?,
            Payment::Sapling => updater
                .update_sapling_with(|mut bundle| {
                    bundle.update_output_with(index, |mut output| {
                        for (key, encoded) in entries {
                            output.set_proprietary(key, encoded);
                        }
                        Ok(())
                    })
                })
                .map_err(fixture_failed)?,
            Payment::Orchard => updater
                .update_orchard_with(|mut bundle| {
                    bundle.update_action_with(index, |mut action| {
                        for (key, encoded) in entries {
                            action.set_output_proprietary(key, encoded);
                        }
                        Ok(())
                    })
                })
                .map_err(fixture_failed)?,
        }
        .finish())
    }

    fn proposal_bytes(from_account: AccountUuid) -> Result<Vec<u8>, StorageError> {
        encode(&ProposalAccountBinding {
            from_account,
            target_height: TARGET_HEIGHT,
        })
    }

    #[test]
    fn account_encodings_match_the_upstream_layout() -> Result<(), StorageError> {
        let mut proposal = vec![0x11; 16];
        proposal.extend([0xac, 0x02]);
        assert_eq!(proposal_bytes(account(0x11))?, proposal);
        let internal = encode(&OutputRecipient::InternalShielded {
            receiving_account: account(0x11),
        })?;
        assert_eq!(internal.first(), Some(&2));
        assert_eq!(internal.get(1..), Some([0x11; 16].as_slice()));
        assert_eq!(encode(&OutputRecipient::External)?, vec![0]);
        Ok(())
    }

    #[test]
    fn rebinding_changes_only_the_funding_account() -> Result<(), StorageError> {
        let original = pczt_with_global(&[
            (PROPOSAL_ACCOUNT_KEY, proposal_bytes(account(0x11))?),
            (OWNER_KEY, vec![0x42; 32]),
        ])?;

        let rebound = rebind_pczt_account(original.clone(), account(0x11), account(0x22))?;

        let proprietary = rebound.global().proprietary();
        assert_eq!(
            proprietary.get(PROPOSAL_ACCOUNT_KEY),
            Some(&proposal_bytes(account(0x22))?)
        );
        assert_eq!(proprietary.get(OWNER_KEY), Some(&vec![0x42; 32]));
        assert_eq!(effects_tx_id(rebound)?, effects_tx_id(original)?);
        Ok(())
    }

    #[test]
    fn rebinding_matches_a_pczt_created_for_the_rebuilt_account() -> Result<(), StorageError> {
        let created_for = |account: AccountUuid| {
            payments_pczt(account, |payment| encode(&payment.recipient(account)))
        };
        let original = created_for(account(0x11))?;

        let rebound = rebind_pczt_account(original.clone(), account(0x11), account(0x22))?;

        assert_eq!(effects_tx_id(rebound.clone())?, effects_tx_id(original)?);
        assert_eq!(
            rebound.serialize().map_err(fixture_failed)?,
            created_for(account(0x22))?
                .serialize()
                .map_err(fixture_failed)?
        );
        Ok(())
    }

    #[test]
    fn rebinding_refuses_a_foreign_or_malformed_recipient_in_each_bundle()
    -> Result<(), StorageError> {
        for altered in [
            Payment::TransparentChange,
            Payment::Sapling,
            Payment::Orchard,
        ] {
            let foreign = encode(&altered.recipient(account(0x33)))?;
            let mut trailing = encode(&altered.recipient(account(0x11)))?;
            trailing.push(0);
            for altered_encoding in [foreign, trailing] {
                let pczt = payments_pczt(account(0x11), |payment| {
                    if payment == altered {
                        Ok(altered_encoding.clone())
                    } else {
                        encode(&payment.recipient(account(0x11)))
                    }
                })?;
                let outcome = rebind_pczt_account(pczt, account(0x11), account(0x22));
                assert!(
                    matches!(
                        outcome,
                        Err(StorageError::SqliteFailed {
                            posture: FailurePosture::NotRetryable,
                            ..
                        })
                    ),
                    "{altered:?}: {outcome:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn rebinding_refuses_a_proposal_it_cannot_verify() -> Result<(), StorageError> {
        let mut trailing = proposal_bytes(account(0x11))?;
        trailing.push(0);
        let mut overlong_height = vec![0x11; 16];
        overlong_height.extend([0xac, 0x82, 0x00]);
        for global in [
            vec![(PROPOSAL_ACCOUNT_KEY, proposal_bytes(account(0x33))?)],
            vec![(PROPOSAL_ACCOUNT_KEY, trailing)],
            vec![(PROPOSAL_ACCOUNT_KEY, overlong_height)],
            vec![(OWNER_KEY, vec![0x42; 32])],
        ] {
            let outcome =
                rebind_pczt_account(pczt_with_global(&global)?, account(0x11), account(0x22));
            assert!(
                matches!(
                    outcome,
                    Err(StorageError::SqliteFailed {
                        posture: FailurePosture::NotRetryable,
                        ..
                    })
                ),
                "{outcome:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn output_recipients_rebind_only_the_recorded_account() -> Result<(), StorageError> {
        let outputs = [
            BTreeMap::new(),
            BTreeMap::from([(
                OUTPUT_RECIPIENT_KEY.to_owned(),
                encode(&OutputRecipient::External)?,
            )]),
            BTreeMap::from([(
                OUTPUT_RECIPIENT_KEY.to_owned(),
                encode(&OutputRecipient::InternalShielded {
                    receiving_account: account(0x11),
                })?,
            )]),
            BTreeMap::from([(
                OUTPUT_RECIPIENT_KEY.to_owned(),
                encode(&OutputRecipient::InternalTransparent {
                    receiving_account: account(0x11),
                })?,
            )]),
            BTreeMap::from([(
                OUTPUT_RECIPIENT_KEY.to_owned(),
                encode(&OutputRecipient::EphemeralTransparent {
                    receiving_account: account(0x11),
                })?,
            )]),
        ];

        assert_eq!(
            rebound_recipients(outputs.iter(), account(0x11), account(0x22))?,
            vec![
                (
                    2,
                    encode(&OutputRecipient::InternalShielded {
                        receiving_account: account(0x22),
                    })?
                ),
                (
                    3,
                    encode(&OutputRecipient::InternalTransparent {
                        receiving_account: account(0x22),
                    })?
                ),
                (
                    4,
                    encode(&OutputRecipient::EphemeralTransparent {
                        receiving_account: account(0x22),
                    })?
                ),
            ]
        );
        Ok(())
    }

    #[test]
    fn output_recipients_refuse_another_account_or_an_unknown_encoding() -> Result<(), StorageError>
    {
        let foreign = encode(&OutputRecipient::EphemeralTransparent {
            receiving_account: account(0x33),
        })?;
        let mut unknown_tag = vec![4];
        unknown_tag.extend([0x11; 16]);
        for encoded in [foreign, unknown_tag] {
            let outputs = [BTreeMap::from([(OUTPUT_RECIPIENT_KEY.to_owned(), encoded)])];
            assert!(rebound_recipients(outputs.iter(), account(0x11), account(0x22)).is_err());
        }
        Ok(())
    }
}
