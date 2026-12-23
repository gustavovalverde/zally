//! A wallet database written by the previous Zally build opens on this one with its account,
//! addresses, note, and reservations intact, and the wallet can then pay at an NU8 height.
//!
//! Fixtures (`tests/fixtures/wallet_beta1_regtest.db` and `.pczt`): a Regtest wallet, NU7
//! active from height 1, written by Zally `0391313` on `zcash_client_sqlite` 0.23. Its account
//! comes from the seed `[0x5a; 32]`. It scanned the [`ironwood_note_fixtures`] chain to height
//! 122, so it owns one Ironwood note mined at height 111. It then reserved 250,000 zatoshis
//! with a dispense hold, recorded an idempotent submission, and created the PCZT, which locks
//! the note. Tests open a copy so the checked-in files never change.
//!
//! [`ironwood_note_fixtures`]: super::ironwood_note_fixtures

use std::path::{Path, PathBuf};

use tempfile::TempDir;
use zally_core::{BlockHeight, IdempotencyKey, Network, PaymentRecipient, TxId};
use zally_keys::{SeedMaterial, SeedSealing as _};
use zally_pczt::PcztBytes;
use zally_storage::{Sqlite, SqliteOptions, WalletStorage as _};
use zally_testkit::InMemorySealing;
use zally_wallet::{ProposalPlan, Wallet};
use zcash_primitives::transaction::Transaction;
use zcash_protocol::ShieldedPool;
use zcash_protocol::consensus::BranchId;

use super::ironwood_note_fixtures::{
    NOTE_MINED_HEIGHT, PAYMENT_ZAT, PCZT_CHAIN_TIP_HEIGHT, TestError, regtest_with_nu8_at, zatoshis,
};

const FIXTURE_PCZT: &[u8] = include_bytes!("../fixtures/wallet_beta1_regtest.pczt");
const FIXTURE_ACCOUNT_ID: &str = "3da7c108-9998-5afe-bdfb-bb0e96471930";
const FIXTURE_NOTE_ZAT: u64 = 985_000;
const FIXTURE_HOLD_ZAT: u64 = 250_000;
const FIXTURE_IRONWOOD_ROOT_HEX: &str =
    "2747a750116cdb9c263654826126171007adf41cd4527217daafec1813073a06";
const FIXTURE_ADDRESSES: [&str; 3] = [
    "uregtest145pra82mppvy7nlq02ttjc9rs25ykxqr9vn34smkcg82pkj03fkj4xmh2k5e2l25uzcea0xd374gt7r4guzl9z6t2fq8qdfaznaafq9p8nkszyfeyyg00da57w0t7md7npan0cqu7lj77p8svgcyx98f0m8uj2hq0nfwf2nmqavgdxm399njtcyja409kahthgzwz2m96w9ag2gw4yd",
    "uregtest1cxlg5f3fnzunlu66y7mq7rupyexvle0nv7rdtk7sa3j7qjtwx0p7lpzrpup58q6g3mrhrv54hvl8zcpq2alvrheyc0399vnh2ee5dhjuaj534pts62jpwfuntatllas3k86advkfv2h4976hndhz57d2kdtutu46r8fg467e0va94w2sxtfhfnrxvqv4p60hev0hwvqt3yza55qy7mr",
    "uregtest176d3cukj4z9jgve5z4mxvzw9aaz2av05t6v0jy7mgdgu8x3vn2uqwzadap2epsvet7ewufuhle7temge9trhlpeyjlpqdn73hgnpdhup",
];
/// An NU8 activation height the fixture's chain has not reached.
const DISTANT_NU8_HEIGHT: u32 = PCZT_CHAIN_TIP_HEIGHT + 1_000;

struct UpgradedWallet {
    wallet: Wallet,
    storage: Sqlite,
    account_id: zally_core::AccountId,
    /// Holds the wallet database and proving parameters for the wallet's lifetime.
    _temp: TempDir,
}

/// Opens a copy of the fixture on `network`, applying every migration added since.
async fn open_fixture_copy(network: Network) -> Result<UpgradedWallet, TestError> {
    let temp = TempDir::new()?;
    let db_path = copy_fixture(temp.path())?;
    let (spend_bytes, output_bytes) = wagyu_zcash_parameters::load_sapling_parameters();
    let spend_path = temp.path().join(zcash_proofs::SAPLING_SPEND_NAME);
    let output_path = temp.path().join(zcash_proofs::SAPLING_OUTPUT_NAME);
    std::fs::write(&spend_path, spend_bytes)?;
    std::fs::write(&output_path, output_bytes)?;
    let storage = Sqlite::new(
        SqliteOptions::for_network(network, db_path)
            .with_sapling_proving_parameters(spend_path, output_path),
    );
    let sealing = InMemorySealing::new();
    let seed = SeedMaterial::from_raw_bytes(vec![0x5a; 32])
        .map_err(|err| TestError::fixture(err.to_string()))?;
    sealing.seal_seed(&seed).await?;
    let (wallet, account_id) = Wallet::builder(network, sealing, storage.clone())
        .open()
        .await?;
    Ok(UpgradedWallet {
        wallet,
        storage,
        account_id,
        _temp: temp,
    })
}

fn copy_fixture(directory: &Path) -> Result<PathBuf, TestError> {
    let db_path = directory.join("wallet.db");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/wallet_beta1_regtest.db"),
        &db_path,
    )?;
    Ok(db_path)
}

fn payment(account_id: zally_core::AccountId, network: Network) -> Result<ProposalPlan, TestError> {
    Ok(ProposalPlan::conventional(
        account_id,
        PaymentRecipient::UnifiedAddress {
            encoded: FIXTURE_ADDRESSES[2].to_owned(),
            network,
        },
        zatoshis(PAYMENT_ZAT)?,
        None,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgraded_wallet_keeps_its_account_addresses_note_and_scan_progress()
-> Result<(), TestError> {
    let network = regtest_with_nu8_at(DISTANT_NU8_HEIGHT);
    let UpgradedWallet {
        storage,
        account_id,
        _temp,
        ..
    } = open_fixture_copy(network).await?;

    assert_eq!(account_id.as_uuid().to_string(), FIXTURE_ACCOUNT_ID);
    let addresses: Vec<String> = storage
        .list_exposed_addresses(account_id)
        .await?
        .into_iter()
        .map(|row| row.unified_address.encode(&network.to_parameters()))
        .collect();
    assert_eq!(addresses, FIXTURE_ADDRESSES);

    let notes = storage
        .list_shielded_receives_for_account(account_id)
        .await?;
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].protocol, ShieldedPool::Ironwood);
    assert_eq!(notes[0].value_zat, zatoshis(FIXTURE_NOTE_ZAT)?);
    assert_eq!(notes[0].mined_height, BlockHeight::from(NOTE_MINED_HEIGHT));

    assert_eq!(
        storage.fully_scanned_height().await?,
        Some(BlockHeight::from(PCZT_CHAIN_TIP_HEIGHT))
    );
    let roots = storage.commitment_tree_roots().await?;
    assert_eq!(
        roots.ironwood.map(hex::encode).as_deref(),
        Some(FIXTURE_IRONWOOD_ROOT_HEX)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgraded_wallet_keeps_its_hold_ledger_and_note_lock() -> Result<(), TestError> {
    let network = regtest_with_nu8_at(DISTANT_NU8_HEIGHT);
    let UpgradedWallet {
        wallet,
        storage,
        account_id,
        _temp,
    } = open_fixture_copy(network).await?;

    let holds = storage.list_active_holds(account_id).await?;
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].amount_zat, zatoshis(FIXTURE_HOLD_ZAT)?);
    assert_eq!(holds[0].request_id, key("beta1-request")?);
    assert_eq!(
        storage
            .find_idempotent_submission(&key("beta1-payout")?)
            .await?,
        Some(TxId::from_bytes([0x5c; 32]))
    );

    let refused = wallet
        .propose_pczt(payment(account_id, network)?, None)
        .await;
    assert!(
        refused.is_err(),
        "the earlier build's PCZT still locks the only note"
    );
    assert_eq!(
        storage.get_account_balance(account_id).await?.ironwood_zat,
        zatoshis(0)?,
        "the balance leaves out a locked note, as it did before the upgrade"
    );
    wallet
        .abandon_pczt(&PcztBytes::from_serialized(FIXTURE_PCZT.to_vec(), network))
        .await?;
    assert_eq!(
        storage.get_account_balance(account_id).await?.ironwood_zat,
        zatoshis(FIXTURE_NOTE_ZAT)?
    );
    Ok(())
}

/// The next block is still an NU7 block, so the PCZT the earlier build created stays valid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pczt_from_the_earlier_build_completes_after_the_upgrade() -> Result<(), TestError> {
    let network = regtest_with_nu8_at(DISTANT_NU8_HEIGHT);
    let UpgradedWallet {
        wallet,
        storage,
        _temp,
        ..
    } = open_fixture_copy(network).await?;
    let created = PcztBytes::from_serialized(FIXTURE_PCZT.to_vec(), network);
    let signed = wallet
        .sign_pczt(&wallet.prove_pczt(&created).await?)
        .await?;
    let tx_id = wallet.extract_pczt(&signed).await?;
    let extracted = storage.extract_and_store_pczt(signed.into_bytes()).await?;
    assert_eq!(extracted.tx_id, tx_id);
    let transaction = Transaction::read(extracted.raw_bytes.as_slice(), BranchId::Nu7)?;
    assert_eq!(transaction.consensus_branch_id(), BranchId::Nu7);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgraded_wallet_spends_its_earlier_note_at_an_nu8_height() -> Result<(), TestError> {
    let network = regtest_with_nu8_at(PCZT_CHAIN_TIP_HEIGHT + 1);
    let UpgradedWallet {
        wallet,
        storage,
        account_id,
        _temp,
    } = open_fixture_copy(network).await?;
    wallet
        .abandon_pczt(&PcztBytes::from_serialized(FIXTURE_PCZT.to_vec(), network))
        .await?;

    let created = wallet
        .propose_pczt(payment(account_id, network)?, None)
        .await?;
    let signed = wallet
        .sign_pczt(&wallet.prove_pczt(&created).await?)
        .await?;
    let extracted = storage.extract_and_store_pczt(signed.into_bytes()).await?;
    let transaction = Transaction::read(extracted.raw_bytes.as_slice(), BranchId::Nu8)?;
    assert_eq!(transaction.consensus_branch_id(), BranchId::Nu8);
    Ok(())
}

fn key(text: &str) -> Result<IdempotencyKey, TestError> {
    IdempotencyKey::try_from(text).map_err(|err| TestError::fixture(err.to_string()))
}
