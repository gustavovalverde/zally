//! Exchange deposit cookbook example.
//!
//! Bootstraps a wallet, derives one fresh Unified Address per customer, and subscribes to
//! the wallet event stream so deposits and confirmations land as `WalletEvent` notifications.
//! After a sync it attributes each shielded receive to the customer whose address it paid,
//! through the receive's diversifier index.
//!
//! ```sh
//! cargo run --example exchange-deposit
//! ```
//!
//! The example uses the testkit `MockChainSource` and `MockSubmitter`. Operators swap in
//! their preferred `ChainSource` and `Submitter` implementations in production.

use std::collections::HashMap;
use std::io;

use tempfile::TempDir;
use tracing::info;
use tracing_subscriber::EnvFilter;
use zally_core::{BlockHeight, Network};
use zally_keys::{AgeFileSealing, AgeFileSealingOptions};
use zally_storage::{Sqlite, SqliteOptions};
use zally_testkit::MockChainSource;
use zally_wallet::{Wallet, WalletError};

#[tokio::main]
async fn main() -> Result<(), ExampleError> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();

    let network = Network::regtest();
    let temp = TempDir::new()?;
    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(
        temp.path().join("wallet.age"),
    ));
    let storage = Sqlite::new(SqliteOptions::for_network(
        network,
        temp.path().join("wallet.db"),
    ));
    let chain = zally_testkit::MockChainSource::new(network);
    let (wallet, account_id, _mnemonic) = Wallet::builder(network, sealing, storage)
        .create(&chain, BlockHeight::from(1))
        .await?;

    let params = network.to_parameters();
    let customer_addresses = vec!["customer-001", "customer-002", "customer-003"];
    let mut customer_by_address = HashMap::new();
    for customer_id in customer_addresses {
        let ua = wallet.derive_next_address(account_id).await?;
        customer_by_address.insert(ua.encode(&params), customer_id);
        info!(
            target: "zally::example",
            event = "deposit_address_issued",
            customer_id,
            unified_address = %ua.encode(&params),
            "issued fresh deposit address"
        );
    }

    let _events = wallet.observe();
    let chain = MockChainSource::new(network);
    chain.handle().advance_tip(BlockHeight::from(120));
    let outcome = wallet.sync(&chain).await?;
    info!(
        target: "zally::example",
        event = "sync_complete",
        scanned_to_height = outcome.scanned_to_height.as_u32(),
        block_count = outcome.block_count,
        "sync complete"
    );

    let issued = wallet.list_exposed_addresses(account_id).await?;
    for receive in wallet.list_shielded_receives(account_id).await? {
        let customer_id = receive
            .diversifier_index
            .and_then(|index| {
                issued
                    .iter()
                    .find(|address| address.diversifier_index == index)
            })
            .and_then(|address| customer_by_address.get(&address.unified_address.encode(&params)));
        if let Some(customer_id) = customer_id {
            info!(
                target: "zally::example",
                event = "deposit_attributed",
                customer_id,
                tx_id = %receive.tx_id,
                value_zat = receive.value.as_u64(),
                "deposit attributed to its issued address"
            );
        } else {
            info!(
                target: "zally::example",
                event = "receive_unattributed",
                tx_id = %receive.tx_id,
                is_change = receive.is_change,
                "receive paid no customer deposit address"
            );
        }
    }

    let metrics = wallet.metrics_snapshot().await?;
    info!(
        target: "zally::example",
        event = "metrics_snapshot",
        ?metrics,
        "wallet metrics snapshot"
    );
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum ExampleError {
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}
