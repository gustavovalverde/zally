//! ZIP 218's per-block limits on shielded components, as librustzcash reports them.

use zcash_protocol::zip218::{ShieldedLimit, ShieldedLimitExceeded};

use crate::proposal_rejection_kind::{ProposalRejectionKind, ShieldedBlockLimit};

/// Names the ZIP 218 limit a proposal exceeds.
///
/// Every upstream proposal and build function checks the limits, with bundle padding counted.
pub(crate) fn shielded_limit_rejection_kind(
    exceeded: &ShieldedLimitExceeded,
) -> ProposalRejectionKind {
    let limit = match exceeded.limit() {
        ShieldedLimit::OrchardActions => ShieldedBlockLimit::OrchardActions,
        ShieldedLimit::IronwoodActions => ShieldedBlockLimit::IronwoodActions,
        ShieldedLimit::SaplingSpendsAndOutputs => ShieldedBlockLimit::SaplingSpendsAndOutputs,
        ShieldedLimit::GlobalShieldedBudget => ShieldedBlockLimit::AllShieldedPools,
        // Zally builds no JoinSplits.
        ShieldedLimit::SproutJoinSplits => return ProposalRejectionKind::Other,
    };
    ProposalRejectionKind::ShieldedLimitExceeded {
        limit,
        component_count: exceeded.limit().count(&exceeded.counts()),
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "synthetic proposal fixtures panic on impossible construction failures"
)]
mod tests {
    use std::collections::BTreeMap;

    use incrementalmerkletree::Position;
    use nonempty::NonEmpty;
    use zcash_client_backend::data_api::wallet::{ConfirmationsPolicy, TargetHeight};
    use zcash_client_backend::fees::{ChangeValue, StandardFeeRule, TransactionBalance};
    use zcash_client_backend::proposal::{Proposal, ShieldedInputs};
    use zcash_client_backend::wallet::{Note, ReceivedNote};
    use zcash_client_backend::zip321::TransactionRequest;
    use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade};
    use zcash_protocol::local_consensus::LocalNetwork;
    use zcash_protocol::value::Zatoshis;

    use super::*;
    use crate::error::StorageError;
    use crate::sqlite::classify_proposal_build_error;

    const NU7_ACTIVATION_HEIGHT: u32 = 50;
    const NOTE_ZAT: u64 = 10_000;

    #[derive(Clone, Copy)]
    enum NotePool {
        Sapling,
        Orchard,
        Ironwood,
    }

    fn regtest_with_nu7_at_fifty() -> LocalNetwork {
        LocalNetwork::new(&[
            (NetworkUpgrade::Nu6_3, BlockHeight::from_u32(1)),
            (
                NetworkUpgrade::Nu7,
                BlockHeight::from_u32(NU7_ACTIVATION_HEIGHT),
            ),
        ])
        .expect("the Nu7 regtest activation table is ordered")
    }

    fn note(pool: NotePool) -> Note {
        match pool {
            NotePool::Sapling => {
                let recipient = sapling::zip32::ExtendedSpendingKey::master(&[0x2a; 32])
                    .expect("the seed derives a Sapling key")
                    .default_address()
                    .1;
                Note::Sapling(sapling::Note::from_parts(
                    recipient,
                    sapling::value::NoteValue::from_raw(NOTE_ZAT),
                    sapling::Rseed::AfterZip212([0x1b; 32]),
                ))
            }
            NotePool::Orchard | NotePool::Ironwood => {
                let (value_pool, version) = if matches!(pool, NotePool::Orchard) {
                    (orchard::ValuePool::Orchard, orchard::NoteVersion::V2)
                } else {
                    (orchard::ValuePool::Ironwood, orchard::NoteVersion::V3)
                };
                let spending_key: orchard::keys::SpendingKey =
                    Option::from(orchard::keys::SpendingKey::from_bytes([0x2a; 32]))
                        .expect("the bytes are a valid Orchard spending key");
                let recipient = orchard::keys::FullViewingKey::from(&spending_key)
                    .address_at(0_u32, zip32::Scope::External);
                let rho: orchard::note::Rho =
                    Option::from(orchard::note::Rho::from_bytes(&[0; 32]))
                        .expect("zero is a valid rho");
                let rseed: orchard::note::RandomSeed =
                    Option::from(orchard::note::RandomSeed::from_bytes([0x1b; 32], &rho))
                        .expect("the bytes are a valid rseed");
                let orchard_note: orchard::Note = Option::from(orchard::Note::from_parts(
                    recipient,
                    orchard::value::NoteValue::from_raw(NOTE_ZAT),
                    rho,
                    rseed,
                    version,
                ))
                .expect("the parts form a valid note");
                Note::Orchard {
                    note: orchard_note,
                    pool: value_pool,
                }
            }
        }
    }

    fn zatoshis(zat: u64) -> Zatoshis {
        Zatoshis::from_u64(zat).expect("the value is in range")
    }

    /// A single-step proposal targeting `target_height` that spends `spends` notes of each
    /// pool and returns all but one note's value as one change output per spent pool.
    fn proposal_spending(
        spends: &[(NotePool, usize)],
        target_height: u32,
    ) -> Proposal<StandardFeeRule, u32> {
        let mut received = Vec::new();
        let mut change = Vec::new();
        for &(pool, count) in spends {
            for _ in 0..count {
                let index = u32::try_from(received.len()).expect("few notes");
                received.push(ReceivedNote::from_parts(
                    index,
                    zcash_protocol::TxId::from_bytes([0; 32]),
                    u16::try_from(index).expect("few notes"),
                    note(pool),
                    zip32::Scope::External,
                    Position::from(u64::from(index)),
                    Some(BlockHeight::from_u32(1)),
                    None,
                ));
            }
            let change_zat = zatoshis(NOTE_ZAT * (u64::try_from(count).expect("few notes") - 1));
            change.push(match pool {
                NotePool::Sapling => ChangeValue::sapling(change_zat, None),
                NotePool::Orchard => ChangeValue::orchard(change_zat, None),
                NotePool::Ironwood => ChangeValue::ironwood(change_zat, None),
            });
        }
        let fee = zatoshis(NOTE_ZAT * u64::try_from(spends.len()).expect("few pools"));
        Proposal::single_step(
            TransactionRequest::empty(),
            BTreeMap::new(),
            Vec::new(),
            NonEmpty::from_vec(received).map(ShieldedInputs::from_parts),
            BlockHeight::from_u32(target_height - 1),
            TransactionBalance::new(change, fee).expect("the balance is in range"),
            StandardFeeRule::Zip317,
            TargetHeight::from(BlockHeight::from_u32(target_height)),
            ConfirmationsPolicy::default(),
            false,
            true,
        )
        .expect("the proposal balances")
    }

    fn check_after_nu7(spends: &[(NotePool, usize)]) -> Result<(), StorageError> {
        proposal_spending(spends, NU7_ACTIVATION_HEIGHT + 10)
            .check_shielded_action_limits(&regtest_with_nu7_at_fifty())
            .map_err(|err| classify_proposal_build_error(&err))
    }

    fn exceeded(checked: &Result<(), StorageError>) -> Option<(ShieldedBlockLimit, usize)> {
        match checked {
            Err(StorageError::ProposalRejected {
                kind:
                    ProposalRejectionKind::ShieldedLimitExceeded {
                        limit,
                        component_count,
                    },
                ..
            }) => Some((*limit, *component_count)),
            _ => None,
        }
    }

    #[test]
    fn three_hundred_and_thirty_orchard_actions_pass_and_one_more_is_rejected() {
        // From NU6.3 each Orchard spend and output takes its own action: 329 spends and one
        // change output are 330 actions.
        assert!(check_after_nu7(&[(NotePool::Orchard, 329)]).is_ok());
        assert_eq!(
            exceeded(&check_after_nu7(&[(NotePool::Orchard, 330)])),
            Some((ShieldedBlockLimit::OrchardActions, 331))
        );
    }

    #[test]
    fn three_hundred_and_thirty_ironwood_actions_pass_and_one_more_is_rejected() {
        // An Ironwood action carries a spend and an output, so the change output shares one.
        assert!(check_after_nu7(&[(NotePool::Ironwood, 330)]).is_ok());
        assert_eq!(
            exceeded(&check_after_nu7(&[(NotePool::Ironwood, 331)])),
            Some((ShieldedBlockLimit::IronwoodActions, 331))
        );
    }

    #[test]
    fn three_hundred_sapling_spends_and_outputs_pass_and_one_more_is_rejected() {
        // The Sapling bundle pads its single change output to two outputs.
        assert!(check_after_nu7(&[(NotePool::Sapling, 298)]).is_ok());
        assert_eq!(
            exceeded(&check_after_nu7(&[(NotePool::Sapling, 299)])),
            Some((ShieldedBlockLimit::SaplingSpendsAndOutputs, 301))
        );
    }

    #[test]
    fn components_across_pools_share_one_budget_of_three_hundred_and_thirty() {
        // 163 Sapling spends with two outputs, plus 165 Ironwood actions.
        assert!(check_after_nu7(&[(NotePool::Sapling, 163), (NotePool::Ironwood, 165)]).is_ok());
        assert_eq!(
            exceeded(&check_after_nu7(&[
                (NotePool::Sapling, 163),
                (NotePool::Ironwood, 166)
            ])),
            Some((ShieldedBlockLimit::AllShieldedPools, 331))
        );
    }

    #[test]
    fn limits_do_not_bind_before_nu7() {
        assert!(
            proposal_spending(&[(NotePool::Orchard, 330)], NU7_ACTIVATION_HEIGHT - 1)
                .check_shielded_action_limits(&regtest_with_nu7_at_fifty())
                .is_ok()
        );
    }

    #[test]
    fn exceeding_a_limit_is_not_retryable() {
        assert_eq!(
            ProposalRejectionKind::ShieldedLimitExceeded {
                limit: ShieldedBlockLimit::OrchardActions,
                component_count: 331,
            }
            .posture(),
            zally_core::FailurePosture::NotRetryable
        );
    }
}
