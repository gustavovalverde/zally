//! Deterministic wallet fixtures for Zally tests.

mod in_memory_sealing;
pub mod live;
mod mock_chain_source;
mod mock_mempool;
mod mock_submitter;
mod temp_wallet_path;

pub use in_memory_sealing::InMemorySealing;
pub use live::{
    ALLOW_MAINNET_ENV, LIVE_TEST_ENV, LIVE_TEST_IGNORE_REASON, LiveTestError, NETWORK_ENV,
    REGTEST_ACTIVATIONS_ENV, TRUSTED_ANCHOR_HASH_ENV, TRUSTED_ANCHOR_HEIGHT_ENV,
    ZINDER_ENDPOINT_ENV, block_hash_from_env, block_height_from_env, init, require_live,
    require_network, require_trusted_anchor, require_trusted_network, require_zinder_endpoint,
};
pub use mock_chain_source::{
    MockChainSource, MockChainSourceHandle, MockCommitmentTrees, MockTransactionStatusMode,
};
pub use mock_submitter::{MockSubmitter, MockSubmitterHandle};
pub use temp_wallet_path::TempWalletPath;
