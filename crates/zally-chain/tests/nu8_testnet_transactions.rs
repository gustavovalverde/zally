//! The chain-plane parsers accept transactions mined on public Testnet under NU8.
//!
//! Fixtures (`tests/fixtures/nu8-testnet/<mined height>_<txid prefix>.hex`): raw transactions
//! read from a public Zinder Testnet endpoint. NU8 is active on Testnet from height 4,726,000.
//! Together they cover versions 5, 6, and 7, and every shielded pool a version 6 or 7
//! transaction can carry, including the post-quantum outputs that only version 7 has.

use zally_chain::{
    UnmineableReason, parse_transaction_expiry_height, parse_transaction_header,
    parse_transaction_id,
};
use zally_core::{BlockHeight, Network};
use zcash_primitives::transaction::{Transaction, TxVersion};
use zcash_protocol::consensus::BranchId;

const TESTNET_NU8_ACTIVATION_HEIGHT: u32 = 4_726_000;
const NU8_BRANCH_ID: u32 = 0x42E1_3092;

struct MinedTransaction {
    mined_height: u32,
    /// Transaction id in the byte order block explorers display.
    displayed_tx_id: &'static str,
    version: TxVersion,
    has_sapling: bool,
    has_ironwood: bool,
    raw_hex: &'static str,
}

const MINED_TRANSACTIONS: [MinedTransaction; 6] = [
    MinedTransaction {
        mined_height: 4_776_020,
        displayed_tx_id: "5a3cd09756d09d8b22c13c33bb9310506b138d445b8083d36f2825a5fa0eb59f",
        version: TxVersion::V7,
        has_sapling: false,
        has_ironwood: false,
        raw_hex: include_str!("fixtures/nu8-testnet/4776020_5a3cd097.hex"),
    },
    MinedTransaction {
        mined_height: 4_776_020,
        displayed_tx_id: "26c63df6fa2dc82a98cf95df7d4431b34f1b822845db471e41f46232e013bb54",
        version: TxVersion::V6,
        has_sapling: false,
        has_ironwood: true,
        raw_hex: include_str!("fixtures/nu8-testnet/4776020_26c63df6.hex"),
    },
    MinedTransaction {
        mined_height: 4_775_787,
        displayed_tx_id: "4fcb3bb3c7d8c4c2fad3288e693d21942ad8655963b0fe9eedad92e10b0263e7",
        version: TxVersion::V7,
        has_sapling: false,
        has_ironwood: true,
        raw_hex: include_str!("fixtures/nu8-testnet/4775787_4fcb3bb3.hex"),
    },
    MinedTransaction {
        mined_height: 4_775_940,
        displayed_tx_id: "afd074905571b53e7e717e904b120f339c666ffaae97b8c5353f282f56235889",
        version: TxVersion::V7,
        has_sapling: false,
        has_ironwood: true,
        raw_hex: include_str!("fixtures/nu8-testnet/4775940_afd07490.hex"),
    },
    MinedTransaction {
        mined_height: 4_775_557,
        displayed_tx_id: "e454e1f690d6de54c73d661e1a970c903b9f218866d154b55db474b8d9e42445",
        version: TxVersion::V5,
        has_sapling: false,
        has_ironwood: false,
        raw_hex: include_str!("fixtures/nu8-testnet/4775557_e454e1f6.hex"),
    },
    MinedTransaction {
        mined_height: 4_775_130,
        displayed_tx_id: "917b49e92d01f43888d2c0953017b13ea4b13c0c9d912ab7ea5c0fd91b0f5e54",
        version: TxVersion::V6,
        has_sapling: true,
        has_ironwood: true,
        raw_hex: include_str!("fixtures/nu8-testnet/4775130_917b49e9.hex"),
    },
];

#[test]
fn mined_nu8_transactions_parse_to_their_ids_versions_and_pools() -> Result<(), TestError> {
    for mined in &MINED_TRANSACTIONS {
        let raw_tx_bytes = hex::decode(mined.raw_hex.trim())?;
        let mut displayed_bytes = parse_transaction_id(&raw_tx_bytes)?.as_bytes().to_vec();
        displayed_bytes.reverse();
        assert_eq!(hex::encode(displayed_bytes), mined.displayed_tx_id);

        let header = parse_transaction_header(&raw_tx_bytes)?;
        assert_eq!(header.version(), mined.version, "{}", mined.displayed_tx_id);
        assert_eq!(
            header.consensus_branch_id().map(u32::from),
            Some(NU8_BRANCH_ID)
        );
        assert_eq!(
            parse_transaction_expiry_height(&raw_tx_bytes)?,
            header.expiry_height()
        );

        let transaction = Transaction::read(raw_tx_bytes.as_slice(), BranchId::Nu8)?;
        assert_eq!(transaction.sapling_bundle().is_some(), mined.has_sapling);
        assert_eq!(transaction.ironwood_bundle().is_some(), mined.has_ironwood);
        let mut rewritten = Vec::new();
        transaction.write(&mut rewritten)?;
        assert_eq!(rewritten, raw_tx_bytes, "every byte is accounted for");
    }
    Ok(())
}

#[test]
fn a_mined_nu8_transaction_was_mineable_at_its_own_height() -> Result<(), TestError> {
    for mined in &MINED_TRANSACTIONS {
        let header = parse_transaction_header(&hex::decode(mined.raw_hex.trim())?)?;
        let parent_height = BlockHeight::from(mined.mined_height - 1);
        assert_eq!(
            header.check_mineable(Network::Testnet, parent_height),
            Ok(()),
            "{}",
            mined.displayed_tx_id
        );
    }
    Ok(())
}

#[test]
fn testnet_refuses_an_nu7_transaction_from_the_nu8_activation() -> Result<(), TestError> {
    let header = zally_chain::TransactionHeader::from_pczt_global(
        zcash_protocol::constants::V6_TX_VERSION,
        zcash_protocol::constants::V6_VERSION_GROUP_ID,
        u32::from(BranchId::Nu7),
        TESTNET_NU8_ACTIVATION_HEIGHT + 60,
    )?;
    assert_eq!(
        header.check_mineable(
            Network::Testnet,
            BlockHeight::from(TESTNET_NU8_ACTIVATION_HEIGHT - 2)
        ),
        Ok(())
    );
    assert_eq!(
        header.check_mineable(
            Network::Testnet,
            BlockHeight::from(TESTNET_NU8_ACTIVATION_HEIGHT - 1)
        ),
        Err(UnmineableReason::ConsensusBranchMismatch {
            signed_branch_id: BranchId::Nu7,
            next_branch_id: BranchId::Nu8,
        })
    );
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("fixture hex error: {0}")]
    Hex(#[from] hex::FromHexError),
    #[error("fixture io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("transaction parse error: {0}")]
    Parse(#[from] zally_chain::TransactionParseError),
}
