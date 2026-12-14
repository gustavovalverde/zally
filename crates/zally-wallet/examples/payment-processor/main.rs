//! Preview a two-recipient ZIP-321 invoice on Regtest.
//!
//! The example derives both addresses locally and leaves the paying wallet empty.
//! A merchant supplies the URI in an actual payment flow.

use std::io;

use tempfile::TempDir;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use zally_core::{BlockHeight, Network};
use zally_keys::{AgeFileSealing, AgeFileSealingOptions};
use zally_storage::{Sqlite, SqliteOptions};
use zally_wallet::{PaymentRequest, Wallet, WalletError};

#[tokio::main]
async fn main() -> Result<(), ExampleError> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();

    let network = Network::regtest();
    let directory = TempDir::new()?;
    let sealing = AgeFileSealing::new(AgeFileSealingOptions::at_path(
        directory.path().join("wallet.age"),
    ));
    let storage = Sqlite::new(SqliteOptions::for_network(
        network,
        directory.path().join("wallet.db"),
    ));
    let chain = zally_testkit::MockChainSource::new(network);
    let (wallet, account_id, _mnemonic) = Wallet::builder(network, sealing, storage)
        .create(&chain, BlockHeight::from(1))
        .await?;
    chain.handle().advance_tip(BlockHeight::from(120));
    wallet.sync(&chain).await?;

    let params = network.to_parameters();
    let merchant = wallet
        .derive_next_address(account_id)
        .await?
        .encode(&params);
    let courier = wallet
        .derive_next_address(account_id)
        .await?
        .encode(&params);
    let uri =
        format!("zcash:?address={merchant}&amount=0.0004&address.1={courier}&amount.1=0.0001");

    let request = PaymentRequest::from_uri(&uri, network)?;
    match wallet.propose_payment_request(account_id, &request).await {
        Ok(proposal) => info!(
            target: "zally::example",
            event = "proposal_ready",
            payment_count = proposal.payment_count(),
            total_zat = proposal.total_zat().as_u64(),
            fee_zat = proposal.fee_zat().as_u64(),
            "invoice ready for approval"
        ),
        Err(WalletError::InsufficientBalance { .. }) => warn!(
            target: "zally::example",
            event = "proposal_short_circuited_insufficient_balance",
            payment_count = request.payments().len(),
            "the example wallet has no funds to pay the invoice"
        ),
        Err(error) => return Err(error.into()),
    }

    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum ExampleError {
    #[error("wallet error: {0}")]
    Wallet(#[from] WalletError),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}
