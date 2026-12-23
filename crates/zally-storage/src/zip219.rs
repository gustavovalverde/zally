//! ZIP 219's ban on deposits into the Sapling pool, which applies from NU8.
//!
//! `zcash_client_backend` 0.26 proposes a deposit without complaint and only the transaction
//! builder refuses it. Checking the proposal gives a preview the same answer as the send.

use zcash_client_backend::proposal::{Proposal, Step};
use zcash_client_backend::wallet::Note;
use zcash_protocol::PoolType;
use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade, Parameters};

use crate::error::StorageError;
use crate::proposal_rejection_kind::ProposalRejectionKind;

/// Rejects a proposal with a step that pays more into the Sapling pool than it spends from it,
/// if NU8 is active at the proposal's target height.
pub(crate) fn refuse_sapling_deposits<P: Parameters, FeeRuleT, NoteRef>(
    params: &P,
    proposal: &Proposal<FeeRuleT, NoteRef>,
) -> Result<(), StorageError> {
    let target_height = BlockHeight::from(proposal.min_target_height());
    if !params.is_nu_active(NetworkUpgrade::Nu8, target_height) {
        return Ok(());
    }
    for step in proposal.steps() {
        let spent_zat = sapling_spent_zat(step);
        let received_zat = sapling_received_zat(step);
        if received_zat > spent_zat {
            return Err(StorageError::ProposalRejected {
                kind: ProposalRejectionKind::SaplingDepositForbidden,
                reason: format!(
                    "the transaction pays {received_zat} zatoshis into the Sapling pool and \
                     spends {spent_zat} from it; ZIP 219 forbids adding value to that pool \
                     once NU8 is active"
                ),
            });
        }
    }
    Ok(())
}

fn sapling_spent_zat<NoteRef>(step: &Step<NoteRef>) -> u64 {
    step.shielded_inputs().map_or(0, |inputs| {
        inputs
            .notes()
            .iter()
            .filter_map(|received| match received.note() {
                Note::Sapling(note) => Some(note.value().inner()),
                Note::Orchard { .. } => None,
            })
            .sum()
    })
}

fn sapling_received_zat<NoteRef>(step: &Step<NoteRef>) -> u64 {
    let payments = step.transaction_request().payments();
    let paid_zat: u64 = step
        .payment_pools()
        .iter()
        .filter(|(_, pool)| **pool == PoolType::SAPLING)
        .filter_map(|(index, _)| payments.get(index)?.amount())
        .map(u64::from)
        .sum();
    let change_zat: u64 = step
        .balance()
        .proposed_change()
        .iter()
        .filter(|change| change.output_pool() == PoolType::SAPLING)
        .map(|change| u64::from(change.value()))
        .sum();
    paid_zat + change_zat
}
