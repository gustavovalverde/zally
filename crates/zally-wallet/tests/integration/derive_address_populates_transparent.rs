//! Regression: `Wallet::derive_next_address_with_transparent` returns a Unified Address
//! whose transparent receiver is populated.

use super::fixtures::{TestWalletError, TestWalletFixture, create_test_wallet};

#[tokio::test]
async fn derive_address_populates_transparent() -> Result<(), TestWalletError> {
    let TestWalletFixture {
        temp: _temp,
        wallet,
        account_id,
    } = create_test_wallet().await?;

    let ua = wallet
        .derive_next_address_with_transparent(account_id)
        .await?;
    assert!(
        ua.transparent().is_some(),
        "derive_next_address_with_transparent returned a UA without a transparent receiver"
    );
    Ok(())
}
