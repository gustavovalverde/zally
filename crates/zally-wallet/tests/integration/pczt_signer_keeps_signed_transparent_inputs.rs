//! A signer keeps a valid signature its account key already gave a transparent input, even when
//! it would sign that input with different bytes, so its response combines with the earlier one.
//!
//! The PCZT spends two account coins and another party's coin. An external signer signs the
//! first account coin with extra nonce entropy before the account's seed signs the PCZT.

use std::collections::BTreeMap;
use std::convert::Infallible;

use pczt::roles::{
    creator::Creator, io_finalizer::IoFinalizer, signer::Signer as UpstreamSigner,
    updater::Updater, verifier::Verifier,
};
use rand::{SeedableRng, rngs::StdRng};
use secp256k1::{Message, SecretKey, ecdsa};
use zally_core::Network;
use zally_keys::SeedMaterial;
use zally_pczt::{Combiner, PcztBytes, PcztError, Signer};
use zcash_keys::keys::UnifiedSpendingKey;
use zcash_keys::keys::transparent::NonHardenedChildIndex;
use zcash_primitives::transaction::{
    builder::{BuildConfig, Builder, BundlePadding},
    fees::zip317,
};
use zcash_protocol::consensus::NetworkType;
use zcash_protocol::value::Zatoshis;
use zcash_transparent::{
    address::TransparentAddress,
    bundle::{OutPoint, TxOut},
};

const TARGET_HEIGHT: u32 = 40_000;
const ACCOUNT_EXTERNAL_ZAT: u64 = 60_000;
const FOREIGN_ZAT: u64 = 50_000;
const ACCOUNT_CHANGE_ZAT: u64 = 40_000;
const PAYMENT_ZAT: u64 = 100_000;
/// ZIP 317 fee for three P2PKH inputs and two P2PKH outputs.
const FEE_ZAT: u64 = 15_000;
const CHANGE_ZAT: u64 =
    ACCOUNT_EXTERNAL_ZAT + FOREIGN_ZAT + ACCOUNT_CHANGE_ZAT - PAYMENT_ZAT - FEE_ZAT;
const ACCOUNT_EXTERNAL_PREVOUT: [u8; 32] = [1; 32];
const FOREIGN_PREVOUT: [u8; 32] = [2; 32];
const ACCOUNT_CHANGE_PREVOUT: [u8; 32] = [3; 32];
const EXTERNAL_NONCE_ENTROPY: [u8; 32] = [0x5a; 32];

/// A transparent input's signatures, by signing pubkey.
type PartialSignatures = BTreeMap<[u8; 33], Vec<u8>>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_externally_signed_account_input_keeps_its_signature() -> Result<(), TestError> {
    let network = Network::regtest();
    let parties = Parties::new(network)?;
    let (original, inputs) = two_party_transparent_pczt(network, &parties)?;
    let account = &parties.account;
    let external = sign_externally(&original, inputs.account_external, &account.external_key)?;
    let external_signature =
        signature_by(&external, inputs.account_external, &account.external_key)?;

    let signed_over =
        sign_again_upstream(&external, inputs.account_external, &account.external_key)?;
    assert_ne!(
        signature_by(&signed_over, inputs.account_external, &account.external_key)?,
        external_signature,
        "the upstream signer replaces the external signature with its own"
    );
    assert!(matches!(
        Combiner::new().combine(vec![external.clone(), signed_over]),
        Err(PcztError::CombineConflict { .. })
    ));

    let signer = Signer::new(network);
    let response = signer
        .sign_with_seed(external.clone(), &account.seed)
        .await?;
    assert_eq!(
        signature_by(&response, inputs.account_external, &account.external_key)?,
        external_signature
    );
    assert!(has_valid_signature(
        &response,
        inputs.account_change,
        &account.change_key
    )?);
    let response_signatures = transparent_signatures(&response)?;
    assert!(response_signatures[inputs.foreign].is_empty());

    let signed_again = signer
        .sign_with_seed(response.clone(), &account.seed)
        .await?;
    assert_eq!(
        transparent_signatures(&signed_again)?,
        response_signatures,
        "signing a signed PCZT again changes no signature"
    );
    let foreign_response = signer
        .sign_with_seed(response.clone(), &parties.foreign.seed)
        .await?;

    let combined = Combiner::new().combine(vec![
        original,
        external,
        response,
        signed_again,
        foreign_response,
    ])?;
    assert_eq!(
        signature_by(&combined, inputs.account_external, &account.external_key)?,
        external_signature
    );
    for (index, key) in [
        (inputs.account_external, &account.external_key),
        (inputs.foreign, &parties.foreign.external_key),
        (inputs.account_change, &account.change_key),
    ] {
        assert!(has_valid_signature(&combined, index, key)?);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_signature_that_does_not_verify_is_replaced() -> Result<(), TestError> {
    let network = Network::regtest();
    let parties = Parties::new(network)?;
    let (original, inputs) = two_party_transparent_pczt(network, &parties)?;
    let account = &parties.account;
    let external = sign_externally(&original, inputs.account_external, &account.external_key)?;
    let corrupted = corrupt_signature(&external, inputs.account_external, &account.external_key)?;
    assert!(!has_valid_signature(
        &corrupted,
        inputs.account_external,
        &account.external_key
    )?);

    let response = Signer::new(network)
        .sign_with_seed(corrupted, &account.seed)
        .await?;

    assert!(has_valid_signature(
        &response,
        inputs.account_external,
        &account.external_key
    )?);
    assert!(has_valid_signature(
        &response,
        inputs.account_change,
        &account.change_key
    )?);
    Combiner::new().combine(vec![original, response])?;
    Ok(())
}

struct TransparentParty {
    seed: SeedMaterial,
    external_key: SecretKey,
    change_key: SecretKey,
}

impl TransparentParty {
    fn new(network: Network, seed_byte: u8) -> Result<Self, TestError> {
        let seed = SeedMaterial::from_raw_bytes(vec![seed_byte; 32])?;
        let usk = UnifiedSpendingKey::from_seed(
            &network.to_parameters(),
            seed.expose_secret(),
            zip32::AccountId::ZERO,
        )
        .map_err(|err| TestError::Fixture(err.to_string()))?;
        let external_key = usk
            .transparent()
            .ok_or_else(|| TestError::fixture("the account key lacks a pool"))?
            .derive_external_secret_key(NonHardenedChildIndex::ZERO)
            .map_err(|err| TestError::Fixture(err.to_string()))?;
        let change_key = usk
            .transparent()
            .ok_or_else(|| TestError::fixture("the account key lacks a pool"))?
            .derive_internal_secret_key(NonHardenedChildIndex::ZERO)
            .map_err(|err| TestError::Fixture(err.to_string()))?;
        Ok(Self {
            seed,
            external_key,
            change_key,
        })
    }
}

struct Parties {
    account: TransparentParty,
    foreign: TransparentParty,
}

impl Parties {
    fn new(network: Network) -> Result<Self, TestError> {
        Ok(Self {
            account: TransparentParty::new(network, 0x3c)?,
            foreign: TransparentParty::new(network, 0x7e)?,
        })
    }
}

/// Bundle indices of the shared PCZT's transparent inputs.
struct TransparentInputIndices {
    account_external: usize,
    foreign: usize,
    account_change: usize,
}

/// An IO-finalized PCZT spending two account coins and the foreign party's coin.
fn two_party_transparent_pczt(
    network: Network,
    parties: &Parties,
) -> Result<(PcztBytes, TransparentInputIndices), TestError> {
    let coins = [
        (
            &parties.account.external_key,
            ACCOUNT_EXTERNAL_PREVOUT,
            ACCOUNT_EXTERNAL_ZAT,
        ),
        (&parties.foreign.external_key, FOREIGN_PREVOUT, FOREIGN_ZAT),
        (
            &parties.account.change_key,
            ACCOUNT_CHANGE_PREVOUT,
            ACCOUNT_CHANGE_ZAT,
        ),
    ];
    let mut builder = Builder::new(
        network.to_parameters(),
        zcash_protocol::consensus::BlockHeight::from_u32(TARGET_HEIGHT),
        BuildConfig::Standard {
            sapling_anchor: None,
            orchard_anchor: None,
            ironwood_anchor: None,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    for (key, prevout, amount_zat) in coins {
        let pubkey = key.public_key();
        let coin = TxOut::new(
            Zatoshis::const_from_u64(amount_zat),
            TransparentAddress::from_pubkey(&pubkey).script().into(),
        );
        builder
            .add_transparent_p2pkh_input(pubkey, OutPoint::new(prevout, 0), coin)
            .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    }
    for (key, amount_zat) in [
        (&parties.foreign.external_key, PAYMENT_ZAT),
        (&parties.account.change_key, CHANGE_ZAT),
    ] {
        builder
            .add_transparent_output(
                &TransparentAddress::from_pubkey(&key.public_key()),
                Zatoshis::const_from_u64(amount_zat),
            )
            .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    }
    let built = builder
        .build_for_pczt(StdRng::from_seed([1; 32]), &zip317::FeeRule::standard())
        .map_err(|err| TestError::Fixture(err.to_string()))?;
    let created = Creator::build_from_parts(built.pczt_parts)
        .map_err(|_| TestError::fixture("builder parts do not form a PCZT"))?;
    let finalized = IoFinalizer::new(created)
        .finalize_io(StdRng::from_seed([2; 32]))
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    let input_index = |prevout: [u8; 32]| {
        finalized
            .transparent()
            .inputs()
            .iter()
            .position(|input| *input.prevout_txid() == prevout)
            .ok_or_else(|| TestError::fixture("a coin has no transparent input"))
    };
    let indices = TransparentInputIndices {
        account_external: input_index(ACCOUNT_EXTERNAL_PREVOUT)?,
        foreign: input_index(FOREIGN_PREVOUT)?,
        account_change: input_index(ACCOUNT_CHANGE_PREVOUT)?,
    };
    Ok((PcztBytes::from_pczt(finalized, network)?, indices))
}

/// Signs the input at `index` as an external signer does: it records the key so the upstream
/// signer can check the signature, signs the sighash with extra nonce entropy, and appends it.
fn sign_externally(
    pczt: &PcztBytes,
    index: usize,
    key: &SecretKey,
) -> Result<PcztBytes, TestError> {
    let pubkey = key.public_key().serialize().to_vec();
    let updated = Updater::new(pczt.parse()?)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?
        .update_transparent_with(|mut bundle| {
            bundle.update_input_with(index, |mut input| {
                input.set_hash160_preimage(pubkey);
                Ok(())
            })
        })
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?
        .finish();
    let mut signer = UpstreamSigner::new(updated, NetworkType::Regtest)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    let sighash = signer
        .transparent_sighash(index)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    let signature =
        ecdsa::sign_with_noncedata(Message::from_digest(sighash), key, &EXTERNAL_NONCE_ENTROPY);
    signer
        .append_transparent_signature(index, signature)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    Ok(PcztBytes::from_pczt(signer.finish(), pczt.network())?)
}

/// Signs the input at `index` with the upstream signer, which replaces any signature by `key`.
fn sign_again_upstream(
    pczt: &PcztBytes,
    index: usize,
    key: &SecretKey,
) -> Result<PcztBytes, TestError> {
    let mut signer = UpstreamSigner::new(pczt.parse()?, NetworkType::Regtest)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    signer
        .sign_transparent(index, key)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    Ok(PcztBytes::from_pczt(signer.finish(), pczt.network())?)
}

/// Flips the last byte of the DER signature by `key` on the input, which keeps its encoding
/// well formed but breaks the signature.
fn corrupt_signature(
    pczt: &PcztBytes,
    index: usize,
    key: &SecretKey,
) -> Result<PcztBytes, TestError> {
    let signature = signature_by(pczt, index, key)?;
    let mut encoded = pczt.as_bytes().to_vec();
    let offsets = encoded
        .windows(signature.len())
        .enumerate()
        .filter_map(|(offset, window)| (window == signature.as_slice()).then_some(offset))
        .collect::<Vec<_>>();
    let [offset] = offsets.as_slice() else {
        return Err(TestError::fixture(
            "the signature appears once in the encoded PCZT",
        ));
    };
    let der_last_byte = offset + signature.len() - 2;
    encoded[der_last_byte] ^= 0x01;
    Ok(PcztBytes::from_serialized(encoded, pczt.network()))
}

/// Whether the input at `index` carries a signature by `key` that verifies against its sighash.
fn has_valid_signature(pczt: &PcztBytes, index: usize, key: &SecretKey) -> Result<bool, TestError> {
    let pubkey = key.public_key();
    let signature = signature_by(pczt, index, key)?;
    let (_, der) = signature
        .split_last()
        .ok_or_else(|| TestError::fixture("a transparent signature is empty"))?;
    let signature =
        ecdsa::Signature::from_der(der).map_err(|err| TestError::Fixture(err.to_string()))?;
    let sighash = UpstreamSigner::new(pczt.parse()?, NetworkType::Regtest)
        .and_then(|signer| signer.transparent_sighash(index))
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    Ok(ecdsa::verify(&signature, Message::from_digest(sighash), &pubkey).is_ok())
}

fn signature_by(pczt: &PcztBytes, index: usize, key: &SecretKey) -> Result<Vec<u8>, TestError> {
    transparent_signatures(pczt)?
        .get(index)
        .and_then(|signatures| signatures.get(&key.public_key().serialize()))
        .cloned()
        .ok_or_else(|| TestError::fixture("the input has no signature by the key"))
}

fn transparent_signatures(pczt: &PcztBytes) -> Result<Vec<PartialSignatures>, TestError> {
    let mut signatures = Vec::new();
    Verifier::new(pczt.parse()?)
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?
        .with_transparent::<Infallible, _>(|bundle| {
            signatures.extend(
                bundle
                    .inputs()
                    .iter()
                    .map(|input| input.partial_signatures().clone()),
            );
            Ok(())
        })
        .map_err(|err| TestError::Fixture(format!("{err:?}")))?;
    Ok(signatures)
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("seed error: {0}")]
    Seed(#[from] zally_keys::SeedMaterialError),
    #[error("PCZT error: {0}")]
    Pczt(#[from] PcztError),
    #[error("fixture error: {0}")]
    Fixture(String),
}

impl TestError {
    fn fixture(reason: &str) -> Self {
        Self::Fixture(reason.to_owned())
    }
}
