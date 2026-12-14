//! `Signer` role: applies Sapling, Orchard, Ironwood, and transparent signatures using a sealed seed.
//!
//! Derives the per-account ZIP-32 `UnifiedSpendingKey` from the supplied seed and uses the
//! upstream PCZT signer to apply each pool's spend authorization. Transparent inputs are matched
//! against the wallet's external- and internal-scope addresses within the standard BIP-44
//! gap limit; matched inputs are signed by deriving the corresponding `secp256k1::SecretKey`
//! and calling `Signer::sign_transparent`.
//!
//! A Sapling spend or an Orchard or Ironwood action that already carries a signature keeps it.
//! An unsigned Sapling spend the account controls but that lacks a proof-generation key
//! receives the owning scope's key so the upstream signer can check its nullifier. The key is
//! removed again before the PCZT is returned.

use orchard::ValuePool;
use orchard::keys::{FullViewingKey, SpendAuthorizingKey, SpendValidatingKey};
use pczt::Pczt;
use pczt::roles::{
    redactor::Redactor as UpstreamRedactor,
    signer::Signer as UpstreamSigner,
    updater::Updater,
    verifier::{OrchardError as OrchardVerifierError, Verifier},
};
use rand::{rand_core::UnwrapErr, rngs::SysRng};
use sapling::zip32::ExtendedSpendingKey;
use secp256k1::{PublicKey, SecretKey};
use zally_core::{Network, TransparentGapLimit};
use zally_keys::SeedMaterial;
use zcash_keys::keys::UnifiedSpendingKey;
use zcash_transparent::address::TransparentAddress;
use zcash_transparent::keys::{AccountPrivKey, NonHardenedChildIndex};

use crate::bytes::PcztBytes;
use crate::error::PcztError;
use crate::sapling_keys::{account_proof_generation_key, is_account_spend};

/// Maximum number of non-hardened child indices to enumerate per scope when matching
/// transparent inputs to wallet-owned keys.
///
/// Pinned to [`TransparentGapLimit::DEFAULT.external`] so the signer's
/// key-matching window stays in lockstep with the wallet's externally-visible
/// reservation policy. A single-receiver wallet that has only reserved a few
/// transparent addresses still pays the full window's cost; that keeps the
/// key-matching path identical across single-receiver and multi-receiver
/// wallets.
const TRANSPARENT_ADDRESS_GAP_LIMIT: u32 = TransparentGapLimit::DEFAULT.external;

/// Signs a PCZT with keys derived from a sealed seed.
#[derive(Debug)]
pub struct Signer {
    network: Network,
}

impl Signer {
    /// Constructs a signer for `network`.
    #[must_use]
    pub fn new(network: Network) -> Self {
        Self { network }
    }

    /// Returns the network this signer is bound to.
    #[must_use]
    pub fn network(&self) -> Network {
        self.network
    }

    /// Signs `pczt` with keys derived from `seed` via the account-zero ZIP-32 spending key.
    ///
    /// Applies Sapling, Orchard, and Ironwood spend authorizations for every spend whose embedded
    /// metadata aligns with the derived account's keys, and signs every transparent input
    /// whose `script_pubkey` matches a derived external- or internal-scope address within
    /// the gap limit. Returns [`PcztError::NoMatchingKeys`] when the seed cannot authorize
    /// any spend in the PCZT.
    ///
    /// A Sapling spend or an Orchard or Ironwood action that already carries a signature keeps
    /// it unchanged, so a partially signed PCZT, or one signed again, combines with the other
    /// signers' responses. Signing does not check an existing signature; extraction does. An
    /// existing Orchard or Ironwood signature counts as the account's only when the action's
    /// randomized verification key derives from the account's key, so a PCZT whose only
    /// signatures are those of other keys or dummy actions returns
    /// [`PcztError::NoMatchingKeys`]. Spends of another key are left for their own signer. A
    /// dummy spend is never signed here: its own key signs it when the PCZT's inputs and
    /// outputs are finalized, before export.
    ///
    /// An unsigned Sapling spend the account controls is signed only after its nullifier checks
    /// out against the account's keys, which needs the spend's witness. A spend without a
    /// proof-generation key, such as one in a [`crate::Redactor`] copy, is checked with the
    /// account's key, and the returned PCZT omits that key again. An account spend that fails
    /// the check returns [`PcztError::UpstreamFailed`] (`not_retryable`) instead of being
    /// skipped.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "async surface matches the rest of zally-pczt; ZIP-32 derivation runs on \
                  the caller's thread and moves into spawn_blocking when the prover wire-up \
                  needs it"
    )]
    pub async fn sign_with_seed(
        &self,
        pczt: PcztBytes,
        seed: &SeedMaterial,
    ) -> Result<PcztBytes, PcztError> {
        validate_network(&pczt, self.network)?;

        let parsed = pczt.parse()?;
        let transparent_scripts: Vec<Vec<u8>> = parsed
            .transparent()
            .inputs()
            .iter()
            .map(|input| input.script_pubkey().clone())
            .collect();

        let params = self.network.to_parameters();
        let account = zip32::AccountId::ZERO;
        let usk = UnifiedSpendingKey::from_seed(&params, seed.expose_secret(), account).map_err(
            |err| PcztError::UpstreamFailed {
                reason: format!("ZIP-32 derivation failed: {err}"),
                is_retryable: false,
            },
        )?;

        let (parsed, sapling_spends) = key_account_sapling_spends(parsed, usk.sapling())?;
        let ask = SpendAuthorizingKey::from(usk.orchard());
        let viewing_key = FullViewingKey::from(usk.orchard());
        let orchard_actions = find_pool_actions(&parsed, ValuePool::Orchard, &viewing_key)?;
        let ironwood_actions = find_pool_actions(&parsed, ValuePool::Ironwood, &viewing_key)?;
        let mut upstream =
            UpstreamSigner::new(parsed).map_err(|err| PcztError::UpstreamFailed {
                reason: format!("pczt signer init failed: {err:?}"),
                is_retryable: false,
            })?;

        let sapling_count = sign_sapling_spends(&mut upstream, &usk, &sapling_spends)?;
        let orchard_count =
            sign_pool_actions(&mut upstream, ValuePool::Orchard, &ask, &orchard_actions)?;
        let ironwood_count =
            sign_pool_actions(&mut upstream, ValuePool::Ironwood, &ask, &ironwood_actions)?;
        let transparent_count =
            sign_transparent_spends(&mut upstream, usk.transparent(), &transparent_scripts)?;
        if sapling_count == 0 && orchard_count == 0 && ironwood_count == 0 && transparent_count == 0
        {
            return Err(PcztError::NoMatchingKeys);
        }

        let signed_pczt =
            remove_sapling_proof_generation_keys(upstream.finish(), &sapling_spends.keyed);
        PcztBytes::from_pczt(signed_pczt, self.network)
    }
}

/// The account's Sapling spends, by index in the PCZT's Sapling bundle.
#[derive(Default)]
struct AccountSaplingSpends {
    /// Number of spends that carried a signature before signing began, which stays unchanged.
    signed_count: usize,
    /// Spends awaiting the account's signature.
    unsigned: Vec<usize>,
    /// Unsigned spends given the account's key, which the signed PCZT must not carry.
    keyed: Vec<usize>,
}

/// Finds the Sapling spends the account controls and sets the owning scope's proof-generation
/// key on each unsigned one that lacks a key, so the upstream signer can check its nullifier.
fn key_account_sapling_spends(
    pczt: Pczt,
    sapling_key: &ExtendedSpendingKey,
) -> Result<(Pczt, AccountSaplingSpends), PcztError> {
    let mut account_spends = AccountSaplingSpends::default();
    let keyed = Updater::new(pczt)
        .update_sapling_with(|mut updater| {
            let mut missing_keys = Vec::new();
            for (index, spend) in updater.bundle().spends().iter().enumerate() {
                if !is_account_spend(spend, sapling_key) {
                    continue;
                }
                if spend.spend_auth_sig().is_some() {
                    account_spends.signed_count += 1;
                    continue;
                }
                account_spends.unsigned.push(index);
                if spend.proof_generation_key().is_none()
                    && let Some(key) = account_proof_generation_key(spend, sapling_key)
                {
                    missing_keys.push((index, key));
                }
            }
            for (index, proof_generation_key) in missing_keys {
                updater.update_spend_with(index, |mut spend| {
                    spend.set_proof_generation_key(proof_generation_key)
                })?;
                account_spends.keyed.push(index);
            }
            Ok(())
        })
        .map_err(|err| PcztError::UpstreamFailed {
            reason: format!("sapling proof-generation key update failed: {err:?}"),
            is_retryable: false,
        })?
        .finish();
    Ok((keyed, account_spends))
}

fn remove_sapling_proof_generation_keys(pczt: Pczt, keyed_spends: &[usize]) -> Pczt {
    UpstreamRedactor::new(pczt)
        .redact_sapling_with(|mut sapling| {
            for &index in keyed_spends {
                sapling.redact_spend(index, |mut spend| spend.clear_proof_generation_key());
            }
        })
        .finish()
}

/// Signs each unsigned account spend and returns how many account spends the PCZT authorizes.
///
/// Every upstream failure, including a spend whose note or key does not match the account, is
/// an error: an account spend is never skipped.
fn sign_sapling_spends(
    signer: &mut UpstreamSigner,
    usk: &UnifiedSpendingKey,
    account_spends: &AccountSaplingSpends,
) -> Result<usize, PcztError> {
    let ask = usk.sapling().expsk().ask();
    for &index in &account_spends.unsigned {
        signer
            .sign_sapling(UnwrapErr(SysRng), index, ask)
            .map_err(|err| PcztError::UpstreamFailed {
                reason: format!("sapling spend {index} sign failed: {err:?}"),
                is_retryable: false,
            })?;
    }
    Ok(account_spends.unsigned.len() + account_spends.signed_count)
}

/// The account's actions in one Orchard-protocol pool, by index in the pool's bundle.
#[derive(Default)]
struct AccountPoolActions {
    /// Number of the account's actions that carried a signature before signing began, which
    /// stays unchanged.
    signed_count: usize,
    /// The account's actions awaiting its signature.
    unsigned: Vec<usize>,
}

/// How an Orchard-protocol spend relates to the account's keys.
enum SpendOwnership {
    /// Nothing in the spend names the account, as for another party's or a dummy spend.
    Foreign,
    /// The spend names the account, and every key field it carries agrees with the account.
    Account,
    /// The spend names the account in one key field and contradicts it in another.
    Inconsistent,
}

/// Finds the account's actions in `pool`.
///
/// An action belongs to the account when its full viewing key, its note's recipient, or its
/// randomized verification key names the account. A redacted field is no evidence either way,
/// so another party's action without its viewing key or randomizer stays foreign and is never
/// handed to the upstream signer. An action that names the account in one field and
/// contradicts it in another is an error, whether or not it is signed.
fn find_pool_actions(
    pczt: &Pczt,
    pool: ValuePool,
    viewing_key: &FullViewingKey,
) -> Result<AccountPoolActions, PcztError> {
    let bundle_actions = match pool {
        ValuePool::Orchard => pczt.orchard().actions(),
        ValuePool::Ironwood => pczt.ironwood().actions(),
    };
    if bundle_actions.is_empty() {
        return Ok(AccountPoolActions::default());
    }
    let validating_key = SpendValidatingKey::from(viewing_key.clone());
    let mut actions = AccountPoolActions::default();
    let find = |bundle: &orchard::pczt::Bundle| {
        for (index, action) in bundle.actions().iter().enumerate() {
            let spend = action.spend();
            match spend_ownership(spend, viewing_key, &validating_key) {
                SpendOwnership::Foreign => {}
                SpendOwnership::Inconsistent => return Err(OrchardVerifierError::Custom(index)),
                SpendOwnership::Account if spend.spend_auth_sig().is_some() => {
                    actions.signed_count += 1;
                }
                SpendOwnership::Account => actions.unsigned.push(index),
            }
        }
        Ok(())
    };
    let verifier = Verifier::new(pczt.clone());
    let parsed = match pool {
        ValuePool::Orchard => verifier.with_orchard(find),
        ValuePool::Ironwood => verifier.with_ironwood(find),
    };
    parsed.map_err(|err| match err {
        OrchardVerifierError::Parse(err) => PcztError::ParseFailed {
            reason: format!("{} bundle parse failed: {err:?}", pool_name(pool)),
        },
        other @ (OrchardVerifierError::UnsupportedConsensusBranchId
        | OrchardVerifierError::Verify(_)) => PcztError::UpstreamFailed {
            reason: format!("{} bundle read failed: {other:?}", pool_name(pool)),
            is_retryable: false,
        },
        OrchardVerifierError::Custom(index) => PcztError::UpstreamFailed {
            reason: format!(
                "{} action {index} names the account's keys but does not match them",
                pool_name(pool)
            ),
            is_retryable: false,
        },
    })?;
    Ok(actions)
}

/// Classifies `spend` by the key fields it carries: its full viewing key, its note's recipient,
/// and the randomized verification key that its randomizer derives from the account's key.
fn spend_ownership(
    spend: &orchard::pczt::Spend,
    viewing_key: &FullViewingKey,
    validating_key: &SpendValidatingKey,
) -> SpendOwnership {
    let key_fields = [
        spend.fvk().as_ref().map(|fvk| fvk == viewing_key),
        spend
            .recipient()
            .as_ref()
            .map(|recipient| viewing_key.scope_for_address(recipient).is_some()),
        spend
            .alpha()
            .as_ref()
            .map(|alpha| validating_key.randomize(alpha) == *spend.rk()),
    ];
    let names_account = key_fields.contains(&Some(true));
    let contradicts_account = key_fields.contains(&Some(false));
    match (names_account, contradicts_account) {
        (false, _) => SpendOwnership::Foreign,
        (true, false) => SpendOwnership::Account,
        (true, true) => SpendOwnership::Inconsistent,
    }
}

/// Signs each unsigned account action of `pool` and returns how many of the account's actions
/// the PCZT authorizes.
///
/// Every upstream failure, including an account action whose note does not match its
/// nullifier or that lacks the viewing key or randomizer the upstream signer needs, is an
/// error: an account action is never skipped.
fn sign_pool_actions(
    signer: &mut UpstreamSigner,
    pool: ValuePool,
    ask: &SpendAuthorizingKey,
    actions: &AccountPoolActions,
) -> Result<usize, PcztError> {
    for &index in &actions.unsigned {
        match pool {
            ValuePool::Orchard => signer.sign_orchard(UnwrapErr(SysRng), index, ask),
            ValuePool::Ironwood => signer.sign_ironwood(UnwrapErr(SysRng), index, ask),
        }
        .map_err(|err| PcztError::UpstreamFailed {
            reason: format!("{} action {index} sign failed: {err:?}", pool_name(pool)),
            is_retryable: false,
        })?;
    }
    Ok(actions.unsigned.len() + actions.signed_count)
}

fn pool_name(pool: ValuePool) -> &'static str {
    match pool {
        ValuePool::Orchard => "orchard",
        ValuePool::Ironwood => "ironwood",
    }
}

fn sign_transparent_spends(
    signer: &mut UpstreamSigner,
    account_sk: &AccountPrivKey,
    script_pubkeys: &[Vec<u8>],
) -> Result<usize, PcztError> {
    if script_pubkeys.is_empty() {
        return Ok(0);
    }
    let candidates = derive_candidate_transparent_keys(account_sk)?;
    let mut authorized = 0_usize;
    for (index, script) in script_pubkeys.iter().enumerate() {
        if let Some(sk) = match_script_to_key(script, &candidates) {
            signer
                .sign_transparent(index, sk)
                .map_err(|err| PcztError::UpstreamFailed {
                    reason: format!("transparent spend {index} sign failed: {err:?}"),
                    is_retryable: false,
                })?;
            authorized += 1;
        }
    }
    Ok(authorized)
}

fn derive_candidate_transparent_keys(
    account_sk: &AccountPrivKey,
) -> Result<Vec<SecretKey>, PcztError> {
    let mut keys = Vec::with_capacity((TRANSPARENT_ADDRESS_GAP_LIMIT as usize) * 2);
    for index in 0..TRANSPARENT_ADDRESS_GAP_LIMIT {
        let address_index =
            NonHardenedChildIndex::from_index(index).ok_or_else(|| PcztError::UpstreamFailed {
                reason: format!("invalid non-hardened child index {index}"),
                is_retryable: false,
            })?;
        if let Ok(sk) = account_sk.derive_external_secret_key(address_index) {
            keys.push(sk);
        }
        if let Ok(sk) = account_sk.derive_internal_secret_key(address_index) {
            keys.push(sk);
        }
    }
    Ok(keys)
}

fn match_script_to_key<'a>(
    script_pubkey: &[u8],
    candidates: &'a [SecretKey],
) -> Option<&'a SecretKey> {
    for sk in candidates {
        let pubkey = PublicKey::from_secret_key(sk);
        let address = TransparentAddress::from_pubkey(&pubkey);
        if p2pkh_script_pubkey(&address).as_slice() == script_pubkey {
            return Some(sk);
        }
    }
    None
}

fn p2pkh_script_pubkey(address: &TransparentAddress) -> Vec<u8> {
    let TransparentAddress::PublicKeyHash(hash) = address else {
        return Vec::new();
    };
    let mut script = Vec::with_capacity(25);
    script.extend_from_slice(&[0x76, 0xa9, 0x14]);
    script.extend_from_slice(hash);
    script.extend_from_slice(&[0x88, 0xac]);
    script
}

fn validate_network(pczt: &PcztBytes, configured: Network) -> Result<(), PcztError> {
    if pczt.network() == configured {
        Ok(())
    } else {
        Err(PcztError::mismatch(pczt.network(), configured))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zally_keys::Mnemonic;

    #[tokio::test]
    async fn signer_rejects_mismatched_network() {
        let signer = Signer::new(Network::Mainnet);
        let pczt = PcztBytes::from_serialized(vec![0_u8; 4], Network::Testnet);
        let mnemonic = Mnemonic::generate();
        let seed = SeedMaterial::from_mnemonic(&mnemonic, "");
        let outcome = signer.sign_with_seed(pczt, &seed).await;
        assert!(matches!(outcome, Err(PcztError::NetworkMismatch { .. })));
    }

    #[test]
    fn p2pkh_script_pubkey_has_canonical_p2pkh_layout() {
        let hash = [0x11_u8; 20];
        let address = TransparentAddress::PublicKeyHash(hash);
        let script = p2pkh_script_pubkey(&address);
        assert_eq!(script.len(), 25);
        assert_eq!(&script[0..3], &[0x76, 0xa9, 0x14]);
        assert_eq!(&script[3..23], &hash);
        assert_eq!(&script[23..25], &[0x88, 0xac]);
    }

    #[test]
    fn derive_candidate_transparent_keys_returns_internal_and_external_per_index()
    -> Result<(), PcztError> {
        let mnemonic = Mnemonic::generate();
        let seed = SeedMaterial::from_mnemonic(&mnemonic, "");
        let params = Network::Testnet.to_parameters();
        let usk =
            UnifiedSpendingKey::from_seed(&params, seed.expose_secret(), zip32::AccountId::ZERO)
                .map_err(|err| PcztError::UpstreamFailed {
                    reason: format!("test seed derivation failed: {err:?}"),
                    is_retryable: false,
                })?;
        let keys = derive_candidate_transparent_keys(usk.transparent())?;
        // External + internal at each non-hardened index within the gap limit, so the
        // search space is 2 keys per index.
        let expected_key_count =
            usize::try_from(TRANSPARENT_ADDRESS_GAP_LIMIT * 2).map_err(|err| {
                PcztError::UpstreamFailed {
                    reason: format!("test key count conversion failed: {err}"),
                    is_retryable: false,
                }
            })?;
        assert_eq!(keys.len(), expected_key_count);
        Ok(())
    }
}
