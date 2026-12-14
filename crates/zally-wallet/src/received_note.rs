//! Operator-facing view of a shielded receive, spent or unspent.

use zally_chain::ShieldedPool;
use zally_core::{BlockHeight, TxId, Zatoshis};
use zip32::DiversifierIndex;

/// One Sapling, Orchard, or Ironwood note ever observed for an account.
///
/// Returned by [`crate::Wallet::list_shielded_receives`]. Distinguishes itself from
/// [`crate::UnspentShieldedNote`] by including notes that have already been spent: the
/// record reports the receive event itself, not the current spendability state. Operators
/// use this to rebuild downstream observation tables (donation indices, custody timelines)
/// from chain truth at boot or after a wipe, classifying each row identically to the
/// matching `WalletEvent::ShieldedReceiveObserved` from the live stream.
///
/// `is_change` and `spent_our_inputs` together let a consumer attribute each receive:
/// a self-funded change output sets both true; a transparent or shielded sweep of the
/// wallet's own funds sets `spent_our_inputs` true without `is_change`; a third-party
/// transfer leaves both false.
///
/// `diversifier_index` attributes the receive to the address it paid: it equals the
/// [`crate::ExposedAddress::diversifier_index`] of that address in
/// [`crate::Wallet::list_exposed_addresses`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub struct ShieldedReceiveRecord {
    /// Pool this note lives on.
    pub pool: ShieldedPool,
    /// Note value in zatoshis.
    pub value: Zatoshis,
    /// Transaction that produced this note.
    pub tx_id: TxId,
    /// Output index within the producing transaction (Sapling output index or Orchard
    /// or Ironwood action index, depending on `pool`).
    pub output_index: u32,
    /// Block height at which the producing transaction was mined.
    pub mined_height: BlockHeight,
    /// Block header timestamp in milliseconds (Unix epoch), sourced from the
    /// `blocks.time` column at `mined_height`. Zero when the wallet's local blocks
    /// table does not retain the row (e.g., dropped by a reorg rewind).
    pub block_timestamp_ms: u64,
    /// `zcash_client_sqlite` marked this note as change for the receiving account.
    ///
    /// The flag only moves from false to true: a wallet migration or a later transaction
    /// write can flag a note as change after an earlier read or
    /// `WalletEvent::ShieldedReceiveObserved` reported it as not change. Replays should
    /// take the latest value.
    pub is_change: bool,
    /// The producing transaction spent at least one input owned by the receiving account,
    /// across Sapling, Orchard, Ironwood, or transparent pools.
    pub spent_our_inputs: bool,
    /// Diversifier index of the account's external Unified Address this note was sent to.
    ///
    /// The wallet reads the index the database recorded when it decrypted the note with the
    /// account's external viewing key; it never derives or guesses one. Sapling, Orchard,
    /// and Ironwood receivers of one Unified Address share its index.
    ///
    /// `None` means the wallet holds no external receiving address for the note: change
    /// and shielding outputs, which pay the account's internal keys, and notes the wallet
    /// stored without that link. Such a receive is not attributable to an issued address;
    /// a host must not credit it to one by guessing.
    ///
    /// Anyone holding the account's viewing key can derive an address at any index, so an
    /// index the host never issued can appear here. The wallet then lists that address in
    /// [`crate::Wallet::list_exposed_addresses`] with its first receipt as its exposure
    /// height; a host checks the index against its own issuance records before crediting.
    ///
    /// With the `serde` feature the index serializes as a decimal string of its integer
    /// value (`u128::from(index)`), and a payload without the field reads as `None`.
    #[cfg_attr(feature = "serde", serde(default, with = "diversifier_index_decimal"))]
    pub diversifier_index: Option<DiversifierIndex>,
}

#[cfg(feature = "serde")]
mod diversifier_index_decimal {
    use serde::{Deserialize as _, Deserializer, Serializer, de::Error as _};
    use zip32::DiversifierIndex;

    #[allow(
        clippy::ref_option,
        reason = "serde's `with` attribute passes the field by reference"
    )]
    pub(super) fn serialize<S>(
        index: &Option<DiversifierIndex>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match index {
            Some(index) => serializer.serialize_some(&u128::from(*index).to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Option<DiversifierIndex>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<String>::deserialize(deserializer)?
            .map(|decimal| {
                let integer = decimal.parse::<u128>().map_err(D::Error::custom)?;
                DiversifierIndex::try_from(integer)
                    .map_err(|_| D::Error::custom("diversifier index exceeds 88 bits"))
            })
            .transpose()
    }
}

#[cfg(all(test, feature = "serde"))]
mod tests {
    use super::*;

    fn record(diversifier_index: Option<DiversifierIndex>) -> ShieldedReceiveRecord {
        ShieldedReceiveRecord {
            pool: ShieldedPool::Orchard,
            value: Zatoshis::zero(),
            tx_id: TxId::from_bytes([0xd2; 32]),
            output_index: 0,
            mined_height: BlockHeight::from(11),
            block_timestamp_ms: 11_000,
            is_change: false,
            spent_our_inputs: false,
            diversifier_index,
        }
    }

    #[test]
    fn diversifier_index_serializes_as_its_decimal_integer() -> Result<(), serde_json::Error> {
        let attributed = record(Some(DiversifierIndex::from(0x0001_0203_u32)));
        let encoded = serde_json::to_value(attributed)?;
        assert_eq!(encoded["diversifier_index"], "66051");
        assert_eq!(
            serde_json::from_value::<ShieldedReceiveRecord>(encoded)?,
            attributed
        );

        let unattributed = serde_json::to_value(record(None))?;
        assert!(unattributed["diversifier_index"].is_null());
        assert_eq!(
            serde_json::from_value::<ShieldedReceiveRecord>(unattributed)?,
            record(None)
        );
        Ok(())
    }

    #[test]
    fn a_record_serialized_without_the_index_reads_as_unattributed() -> Result<(), serde_json::Error>
    {
        let mut older = serde_json::to_value(record(Some(DiversifierIndex::from(7_u32))))?;
        if let Some(fields) = older.as_object_mut() {
            fields.remove("diversifier_index");
        }
        assert_eq!(
            serde_json::from_value::<ShieldedReceiveRecord>(older)?,
            record(None)
        );
        Ok(())
    }

    #[test]
    fn an_index_beyond_88_bits_is_rejected() -> Result<(), serde_json::Error> {
        let mut oversized = serde_json::to_value(record(None))?;
        oversized["diversifier_index"] = serde_json::Value::from((1_u128 << 88).to_string());
        assert!(serde_json::from_value::<ShieldedReceiveRecord>(oversized).is_err());
        Ok(())
    }
}
