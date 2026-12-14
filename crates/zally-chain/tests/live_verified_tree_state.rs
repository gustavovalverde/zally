//! Live verified tree-state reads through [`ZinderChainSource`].
//!
//! Gated behind `ZALLY_TEST_LIVE=1`. The trusted anchor and, on Regtest, the activation
//! schedule come from the environment, never from the endpoint under test:
//!
//! - `ZALLY_TEST_TRUSTED_ANCHOR_HEIGHT` and `ZALLY_TEST_TRUSTED_ANCHOR_HASH`: a block the
//!   operator trusts, with its hash in node RPC byte order (as `getblockhash` prints it).
//! - `ZALLY_TEST_TREE_STATE_HEIGHT`: the height to prove. Defaults to one below the anchor.
//! - `ZALLY_TEST_EXPECTED_TREE_STATE_HASH`: optional independent block hash at that height,
//!   in RPC byte order.
//! - `ZALLY_TEST_REGTEST_ACTIVATIONS`: required on Regtest. Comma-separated
//!   `upgrade=height` pairs, for example `overwinter=1,sapling=1,blossom=1,heartwood=1,
//!   canopy=1,nu5=2,nu6=2`. Upgrade names are `overwinter`, `sapling`, `blossom`,
//!   `heartwood`, `canopy`, `nu5`, `nu6`, `nu6_1`, `nu6_2`, `nu6_3`, and `nu7`; omitted
//!   upgrades never activate.
//!
//! Run with:
//! ```sh
//! ZALLY_TEST_LIVE=1 \
//!   ZALLY_NETWORK=regtest \
//!   ZINDER_ENDPOINT=http://127.0.0.1:9102 \
//!   ZALLY_TEST_REGTEST_ACTIVATIONS=overwinter=1,sapling=1,blossom=1,heartwood=1,canopy=1,nu5=2,nu6=2 \
//!   ZALLY_TEST_TRUSTED_ANCHOR_HEIGHT=48 \
//!   ZALLY_TEST_TRUSTED_ANCHOR_HASH=<getblockhash 48> \
//!   cargo nextest run --profile=ci-live --features zinder-history-proofs --run-ignored=all \
//!     -p zally-chain --test live_verified_tree_state
//! ```

#![cfg(feature = "zinder-history-proofs")]

use zally_chain::{BlockId, ChainSource, ChainSourceError, ZinderChainSource, ZinderRemoteOptions};
use zally_core::{BlockHash, BlockHeight};
use zally_testkit::{
    LiveTestError, block_hash_from_env, block_height_from_env, init, require_live,
    require_trusted_anchor, require_trusted_network, require_zinder_endpoint,
};

const TREE_STATE_HEIGHT_ENV: &str = "ZALLY_TEST_TREE_STATE_HEIGHT";
const EXPECTED_HASH_ENV: &str = "ZALLY_TEST_EXPECTED_TREE_STATE_HASH";

#[tokio::test]
#[ignore = "live test; see CLAUDE.md §Live Node Tests"]
async fn tree_state_is_proven_from_a_trusted_anchor() -> Result<(), TestError> {
    let _guard = init();
    require_live()?;

    let network = require_trusted_network()?;
    let endpoint = require_zinder_endpoint()?;
    let trusted_anchor = require_trusted_anchor()?;
    let block_height = block_height_from_env(TREE_STATE_HEIGHT_ENV)?
        .unwrap_or_else(|| BlockHeight::from(trusted_anchor.height.as_u32().saturating_sub(1)));
    let chain = ZinderChainSource::connect_remote(ZinderRemoteOptions { endpoint, network })?;

    let tree_state = chain
        .verified_tree_state_at(block_height, trusted_anchor)
        .await?;
    assert_eq!(tree_state.height, block_height);
    assert_eq!(tree_state.network, network);
    if let Some(expected_hash) = block_hash_from_env(EXPECTED_HASH_ENV)? {
        assert_eq!(tree_state.block_hash, expected_hash);
    }

    let anchored = chain.clone().with_history_anchor(trusted_anchor)?;
    let chain_epoch = anchored.current_epoch().await?;
    let pinned_state = anchored.tree_state_at(chain_epoch, block_height).await?;
    assert_eq!(pinned_state, tree_state);

    let mut forged_hash = *trusted_anchor.hash.as_bytes();
    forged_hash[0] ^= 0x01;
    let forged_anchor = BlockId {
        height: trusted_anchor.height,
        hash: BlockHash::from_bytes(forged_hash),
    };
    assert!(matches!(
        chain.verified_tree_state_at(block_height, forged_anchor).await,
        Err(ChainSourceError::HistoryAnchorUnavailable { anchor_height, anchor_hash })
            if anchor_height == forged_anchor.height && anchor_hash == forged_anchor.hash
    ));

    assert!(matches!(
        anchored
            .tree_state_at(chain_epoch, trusted_anchor.height)
            .await,
        Err(ChainSourceError::HistoryAnchorNotAbove { block_height, anchor_height })
            if block_height == trusted_anchor.height && anchor_height == trusted_anchor.height
    ));
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error("live gate error: {0}")]
    Live(#[from] LiveTestError),
    #[error("chain source error: {0}")]
    Chain(#[from] ChainSourceError),
}
