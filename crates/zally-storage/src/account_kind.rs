//! How the wallet's single account holds its keys.

/// How the wallet's account was created, which decides whether the wallet can sign.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum AccountKind {
    /// Derived at ZIP 32 account 0 from the seed the wallet's sealing holds.
    SeedDerived,
    /// Imported from a ZIP-316 UFVK. Spending keys stay outside the wallet.
    UfvkImported,
}
