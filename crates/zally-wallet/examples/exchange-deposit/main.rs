//! Exchange deposit cookbook example.
//!
//! Derives one address per customer and matches shielded receipts by diversifier
//! index after sync. Production hosts persist their issuance records and apply
//! their own confirmation and reorg policy before crediting a deposit.
//!
//! ```sh
//! cargo run --example exchange-deposit
//! ```
//!
//! The mock chain starts without customer payments. The
//! `shielded_receives_name_the_paid_address` integration test exercises funded receipts.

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
    let chain = MockChainSource::new(network);
    let (wallet, account_id, _mnemonic) = Wallet::builder(network, sealing, storage)
        .create(&chain, BlockHeight::from(1))
        .await?;

    let params = network.to_parameters();
    let customers = ["customer-001", "customer-002", "customer-003"];
    let mut customer_by_address = HashMap::new();
    for customer_id in customers {
        let ua = wallet.derive_next_address(account_id).await?;
        customer_by_address.insert(ua.encode(&params), customer_id);
        info!(
            target: "zally::example",
            event = "deposit_address_issued",
            "issued fresh deposit address"
        );
    }

    let _events = wallet.observe();
    chain.handle().advance_tip(BlockHeight::from(120));
    let outcome = wallet.sync(&chain).await?;
    info!(
        target: "zally::example",
        event = "sync_complete",
        scanned_to_height = outcome.scanned_to_height.as_u32(),
        block_count = outcome.block_count,
        "sync complete"
    );

    // A viewing-key holder can derive other addresses. Only our issuance records
    // establish which customer, if any, owns an observed index.
    let customer_by_index: HashMap<_, _> = wallet
        .list_exposed_addresses(account_id)
        .await?
        .into_iter()
        .filter_map(|address| {
            let encoded = address.unified_address.encode(&params);
            customer_by_address
                .get(&encoded)
                .map(|customer| (address.diversifier_index, *customer))
        })
        .collect();
    for receive in wallet.list_shielded_receives(account_id).await? {
        if receive.is_change || receive.spent_our_inputs {
            continue;
        }
        let customer = receive
            .diversifier_index
            .and_then(|index| customer_by_index.get(&index));
        info!(
            target: "zally::example",
            event = "deposit_observed",
            has_assigned_customer = customer.is_some(),
            "checked deposit against assigned addresses"
        );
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
