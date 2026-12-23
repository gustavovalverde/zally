//! Refuses recipients Zally could pay only through a post-quantum receiver.
//!
//! `zcash_client_backend` 0.26 pays such a recipient from NU8 with a version 7 transaction. Zally
//! builds version 6 transactions only: a version 7 transaction that spends shielded notes is one
//! an authenticated scan cannot check, so the wallet would stop at its own payment.

use zcash_address::ZcashAddress;
use zcash_client_backend::zip321::TransactionRequest;
use zcash_keys::address::Address;
use zcash_protocol::consensus::Parameters;

use crate::error::StorageError;
use crate::proposal_rejection_kind::ProposalRejectionKind;

/// Rejects a request with any payment [`refuse_post_quantum_recipient`] rejects.
pub(crate) fn refuse_post_quantum_payments<P: Parameters>(
    params: &P,
    request: &TransactionRequest,
) -> Result<(), StorageError> {
    request
        .payments()
        .values()
        .try_for_each(|payment| refuse_post_quantum_recipient(params, payment.recipient_address()))
}

/// Rejects a unified address with a post-quantum receiver and no shielded one.
///
/// librustzcash pays a shielded receiver first, so an address that also has an Orchard receiver
/// stays payable. An address of another network passes here and fails proposal construction.
pub(crate) fn refuse_post_quantum_recipient<P: Parameters>(
    params: &P,
    recipient: &ZcashAddress,
) -> Result<(), StorageError> {
    match Address::try_from_zcash_address(params, recipient.clone()) {
        Ok(Address::Unified(address))
            if address.has_pq_p2sh() && !address.has_orchard() && !address.has_sapling() =>
        {
            Err(StorageError::ProposalRejected {
                kind: ProposalRejectionKind::RecipientAddressUnsupported,
                reason: "the recipient's only usable receiver is post-quantum, which Zally \
                         cannot pay"
                    .to_owned(),
            })
        }
        _ => Ok(()),
    }
}
