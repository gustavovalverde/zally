//! Live-node test gating.
//!
//! Tests that touch a real Zcash node or chain-source endpoint call [`require_live`] from their
//! `#[ignore = LIVE_TEST_IGNORE_REASON]` body. The gate consults `ZALLY_TEST_LIVE=1` so the
//! validation-gate profile (no env var set) skips them via `--no-run-ignored`, and the
//! live-test profile picks them up via `--run-ignored=all`.

use std::env;
use std::sync::Once;

use zally_chain::BlockId;
use zally_core::{BlockHash, BlockHeight, Network};
use zcash_protocol::{
    consensus::{BlockHeight as ConsensusBlockHeight, NetworkUpgrade},
    local_consensus::LocalNetwork,
};

/// Reason string for `#[ignore]` on live tests across Zally crates.
pub const LIVE_TEST_IGNORE_REASON: &str = "live test; see CLAUDE.md §Live Node Tests";

/// Environment variable that opts in to live tests.
pub const LIVE_TEST_ENV: &str = "ZALLY_TEST_LIVE";

/// Environment variable that names the Zcash network under test.
pub const NETWORK_ENV: &str = "ZALLY_NETWORK";

/// Environment variable that names the zinder query endpoint.
pub const ZINDER_ENDPOINT_ENV: &str = "ZINDER_ENDPOINT";

/// Environment variable that opts in to mainnet live tests on top of [`LIVE_TEST_ENV`].
pub const ALLOW_MAINNET_ENV: &str = "ZALLY_TEST_ALLOW_MAINNET";

/// Environment variable naming the height of a block trusted independently of the endpoint.
pub const TRUSTED_ANCHOR_HEIGHT_ENV: &str = "ZALLY_TEST_TRUSTED_ANCHOR_HEIGHT";

/// Environment variable naming that block's hash, in RPC byte order as `getblockhash`
/// prints it.
pub const TRUSTED_ANCHOR_HASH_ENV: &str = "ZALLY_TEST_TRUSTED_ANCHOR_HASH";

/// Environment variable stating every Regtest activation as comma-separated
/// `upgrade=height` pairs.
pub const REGTEST_ACTIVATIONS_ENV: &str = "ZALLY_TEST_REGTEST_ACTIVATIONS";

/// Installs a global `tracing_subscriber` if one is not already installed.
///
/// Holds a `Drop` guard so callers can keep it alive for the test's lifetime. The guard is
/// a no-op marker; callers that want log capture extend it in place.
#[must_use = "hold the returned guard for the duration of the test"]
pub fn init() -> InitGuard {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = tracing_subscriber::fmt::try_init();
    });
    InitGuard { _private: () }
}

/// Guard returned by [`init`]. Drops to a no-op for now.
pub struct InitGuard {
    _private: (),
}

impl Drop for InitGuard {
    fn drop(&mut self) {}
}

/// Returns `Ok(())` when live tests are enabled via `ZALLY_TEST_LIVE=1`.
///
/// `not_retryable`: env-driven configuration that does not change within a process.
///
/// # Errors
///
/// Returns [`LiveTestError::NotConfigured`] when the gate is off.
pub fn require_live() -> Result<(), LiveTestError> {
    if env_flag_is_set(LIVE_TEST_ENV) {
        Ok(())
    } else {
        Err(LiveTestError::NotConfigured { var: LIVE_TEST_ENV })
    }
}

/// Returns the network under test from `ZALLY_NETWORK`, defaulting to regtest when unset.
///
/// `not_retryable`.
///
/// # Errors
///
/// Returns [`LiveTestError::UnknownNetwork`] when the value is not one of `mainnet`,
/// `testnet`, or `regtest`. Returns [`LiveTestError::MainnetGated`] for `mainnet` unless
/// `ZALLY_TEST_ALLOW_MAINNET=1` is also set.
pub fn require_network() -> Result<Network, LiveTestError> {
    match env::var(NETWORK_ENV).ok().as_deref() {
        None | Some("" | "regtest") => Ok(Network::regtest()),
        Some("testnet") => Ok(Network::Testnet),
        Some("mainnet") => {
            if env_flag_is_set(ALLOW_MAINNET_ENV) {
                Ok(Network::Mainnet)
            } else {
                Err(LiveTestError::MainnetGated {
                    var: ALLOW_MAINNET_ENV,
                })
            }
        }
        Some(other) => Err(LiveTestError::UnknownNetwork {
            var: NETWORK_ENV,
            raw: other.to_owned(),
        }),
    }
}

/// Returns the network under test, with a Regtest activation schedule stated by the operator.
///
/// Behaves like [`require_network`] on Mainnet and Testnet. On Regtest it replaces Zally's
/// default schedule with `ZALLY_TEST_REGTEST_ACTIVATIONS`, so a history proof is checked
/// against heights the operator trusts rather than a default that may differ from the node.
/// Upgrade names are `overwinter`, `sapling`, `blossom`, `heartwood`, `canopy`, `nu5`,
/// `nu6`, `nu6_1`, `nu6_2`, `nu6_3`, and `nu7`; an upgrade the list omits never activates.
///
/// `not_retryable`.
///
/// # Errors
///
/// Returns the [`require_network`] errors, [`LiveTestError::MissingEnv`] on Regtest without
/// `ZALLY_TEST_REGTEST_ACTIVATIONS`, and [`LiveTestError::InvalidEnv`] for a malformed pair.
pub fn require_trusted_network() -> Result<Network, LiveTestError> {
    let network = require_network()?;
    if !matches!(network, Network::Regtest(_)) {
        return Ok(network);
    }
    let raw = env::var(REGTEST_ACTIVATIONS_ENV)
        .ok()
        .filter(|raw| !raw.trim().is_empty())
        .ok_or(LiveTestError::MissingEnv {
            var: REGTEST_ACTIVATIONS_ENV,
        })?;
    parse_regtest_activations(&raw)
}

fn parse_regtest_activations(raw: &str) -> Result<Network, LiveTestError> {
    let invalid = |pair: &str| LiveTestError::InvalidEnv {
        var: REGTEST_ACTIVATIONS_ENV,
        raw: pair.to_owned(),
    };
    let mut steps: Vec<(u8, NetworkUpgrade, ConsensusBlockHeight)> = Vec::new();
    for pair in raw.split(',').map(str::trim) {
        let (upgrade, height) = pair.split_once('=').ok_or_else(|| invalid(pair))?;
        let (rank, upgrade) = match upgrade.trim() {
            "overwinter" => (0, NetworkUpgrade::Overwinter),
            "sapling" => (1, NetworkUpgrade::Sapling),
            "blossom" => (2, NetworkUpgrade::Blossom),
            "heartwood" => (3, NetworkUpgrade::Heartwood),
            "canopy" => (4, NetworkUpgrade::Canopy),
            "nu5" => (5, NetworkUpgrade::Nu5),
            "nu6" => (6, NetworkUpgrade::Nu6),
            "nu6_1" => (7, NetworkUpgrade::Nu6_1),
            "nu6_2" => (8, NetworkUpgrade::Nu6_2),
            "nu6_3" => (9, NetworkUpgrade::Nu6_3),
            "nu7" => (10, NetworkUpgrade::Nu7),
            "nu8" => (11, NetworkUpgrade::Nu8),
            _ => return Err(invalid(pair)),
        };
        if steps.iter().any(|(_, seen, _)| *seen == upgrade) {
            return Err(invalid(pair));
        }
        let height: u32 = height.trim().parse().map_err(|_| invalid(pair))?;
        steps.push((rank, upgrade, ConsensusBlockHeight::from_u32(height)));
    }
    steps.sort_by_key(|(rank, _, _)| *rank);
    let ordered: Vec<(NetworkUpgrade, ConsensusBlockHeight)> = steps
        .into_iter()
        .map(|(_, upgrade, height)| (upgrade, height))
        .collect();
    let local = LocalNetwork::new(&ordered).map_err(|_| invalid(raw))?;
    Ok(Network::Regtest(local))
}

#[test]
fn trusted_regtest_schedule_preserves_coactivation_and_rejects_repeated_keys() {
    assert!(parse_regtest_activations("heartwood=1, canopy=1").is_ok());
    for raw in ["heartwood=1, heartwood =2", "nu5=7,nu5=7", ",", "canopy=1,"] {
        assert!(matches!(
            parse_regtest_activations(raw),
            Err(LiveTestError::InvalidEnv { .. })
        ));
    }
}

/// Returns the block trusted independently of the endpoint, from
/// `ZALLY_TEST_TRUSTED_ANCHOR_HEIGHT` and `ZALLY_TEST_TRUSTED_ANCHOR_HASH`.
///
/// `not_retryable`.
///
/// # Errors
///
/// Returns [`LiveTestError::MissingEnv`] when either variable is unset or empty, and
/// [`LiveTestError::InvalidEnv`] when either does not parse.
pub fn require_trusted_anchor() -> Result<BlockId, LiveTestError> {
    let height =
        block_height_from_env(TRUSTED_ANCHOR_HEIGHT_ENV)?.ok_or(LiveTestError::MissingEnv {
            var: TRUSTED_ANCHOR_HEIGHT_ENV,
        })?;
    let hash = block_hash_from_env(TRUSTED_ANCHOR_HASH_ENV)?.ok_or(LiveTestError::MissingEnv {
        var: TRUSTED_ANCHOR_HASH_ENV,
    })?;
    Ok(BlockId { height, hash })
}

/// Reads an optional block height from `var`; `None` when it is unset or empty.
///
/// `not_retryable`.
///
/// # Errors
///
/// Returns [`LiveTestError::InvalidEnv`] when the value is not a `u32`.
pub fn block_height_from_env(var: &'static str) -> Result<Option<BlockHeight>, LiveTestError> {
    optional_env(var)
        .map(|raw| {
            raw.trim()
                .parse::<u32>()
                .map(BlockHeight::from)
                .map_err(|_| LiveTestError::InvalidEnv { var, raw })
        })
        .transpose()
}

/// Reads an optional block hash in RPC byte order from `var`; `None` when it is unset or
/// empty.
///
/// `not_retryable`.
///
/// # Errors
///
/// Returns [`LiveTestError::InvalidEnv`] when the value is not a 64-character hex hash.
pub fn block_hash_from_env(var: &'static str) -> Result<Option<BlockHash>, LiveTestError> {
    optional_env(var)
        .map(|raw| {
            BlockHash::from_rpc_hex(raw.trim()).map_err(|_| LiveTestError::InvalidEnv { var, raw })
        })
        .transpose()
}

fn optional_env(var: &str) -> Option<String> {
    env::var(var).ok().filter(|raw| !raw.trim().is_empty())
}

/// Returns the zinder query endpoint URL from `ZINDER_ENDPOINT`.
///
/// `not_retryable`.
///
/// # Errors
///
/// Returns [`LiveTestError::MissingEnv`] when the var is unset or empty.
pub fn require_zinder_endpoint() -> Result<String, LiveTestError> {
    let raw = env::var(ZINDER_ENDPOINT_ENV).map_err(|_| LiveTestError::MissingEnv {
        var: ZINDER_ENDPOINT_ENV,
    })?;
    if raw.is_empty() {
        Err(LiveTestError::MissingEnv {
            var: ZINDER_ENDPOINT_ENV,
        })
    } else {
        Ok(raw)
    }
}

fn env_flag_is_set(var: &str) -> bool {
    env::var(var).is_ok_and(|raw| matches!(raw.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

/// Error returned by the live-test gates.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LiveTestError {
    /// Live tests are disabled because the gate env var is unset or non-truthy.
    #[error("live tests are disabled; set {var}=1 to enable")]
    NotConfigured {
        /// Name of the gating environment variable.
        var: &'static str,
    },
    /// A required environment variable is missing.
    #[error("required environment variable {var} is not set")]
    MissingEnv {
        /// Name of the missing environment variable.
        var: &'static str,
    },
    /// `ZALLY_NETWORK` was set to an unrecognised value.
    #[error("unknown {var} value: {raw}")]
    UnknownNetwork {
        /// Name of the offending environment variable.
        var: &'static str,
        /// The user-supplied value.
        raw: String,
    },
    /// Mainnet was requested without the second opt-in.
    #[error("mainnet live tests require {var}=1 in addition to ZALLY_TEST_LIVE=1")]
    MainnetGated {
        /// Name of the additional opt-in environment variable.
        var: &'static str,
    },
    /// An environment variable holds a value the test cannot parse.
    #[error("{var} has an invalid value: {raw}")]
    InvalidEnv {
        /// Name of the offending environment variable.
        var: &'static str,
        /// The value that did not parse.
        raw: String,
    },
}

impl LiveTestError {
    /// Whether the same call may succeed on retry.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::NotConfigured { .. }
            | Self::MissingEnv { .. }
            | Self::UnknownNetwork { .. }
            | Self::MainnetGated { .. }
            | Self::InvalidEnv { .. } => false,
        }
    }
}
