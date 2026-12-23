//! Zcash network variant and the opaque consensus-parameters wrapper Zally hands to
//! librustzcash.

use zcash_protocol::consensus::{
    MainNetwork, NetworkType, NetworkUpgrade, Parameters, TestNetwork,
};
#[cfg(feature = "serde")]
use zcash_protocol::local_consensus::ActivationOrderError;
use zcash_protocol::local_consensus::LocalNetwork;

use crate::block_height::BlockHeight;

/// Zcash network variant.
///
/// `Regtest` carries [`zcash_protocol::local_consensus::LocalNetwork`] directly, which activates
/// upgrades in order and never skips one. Use [`Network::regtest`] for the local Zebra/Zinder
/// topology; build [`Network::Regtest`] directly only when a custom node advertises a different
/// activation table.
///
/// Every public type that names an address, key, balance, or transaction carries a `Network`
/// value. Constructors that touch chain state fail closed on network mismatch.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
    feature = "serde",
    serde(into = "NetworkWire", try_from = "NetworkWire")
)]
#[non_exhaustive]
pub enum Network {
    /// The Zcash main network.
    Mainnet,
    /// The Zcash test network.
    Testnet,
    /// A local regtest network with operator-controlled activation heights.
    Regtest(LocalNetwork),
}

// Evaluated at compile time, so an unordered table fails the build.
const LOCAL_REGTEST: LocalNetwork = match LocalNetwork::new(&[
    (
        NetworkUpgrade::Canopy,
        zcash_protocol::consensus::BlockHeight::from_u32(1),
    ),
    (
        NetworkUpgrade::Nu6,
        zcash_protocol::consensus::BlockHeight::from_u32(2),
    ),
]) {
    Ok(local) => local,
    Err(_) => unreachable!(),
};

impl Network {
    /// Local Zebra/Zinder regtest topology.
    ///
    /// Overwinter through Canopy activate at height 1, NU5 and NU6 activate at height 2, and
    /// later upgrades are unset. Callers that run a different regtest topology should construct
    /// [`Network::Regtest`] with the node's advertised activation table.
    #[must_use]
    pub const fn regtest() -> Self {
        Self::Regtest(LOCAL_REGTEST)
    }

    /// Returns the opaque [`NetworkParameters`] this network maps to.
    ///
    /// Treat the return value as opaque: pass it where a `Parameters` bound is required;
    /// do not match on its internals.
    #[must_use]
    pub fn to_parameters(self) -> NetworkParameters {
        let inner = match self {
            Self::Mainnet => NetworkParametersInner::Mainnet,
            Self::Testnet => NetworkParametersInner::Testnet,
            Self::Regtest(local) => NetworkParametersInner::Regtest(local),
        };
        NetworkParameters { inner }
    }

    /// SLIP-44 coin type. `133` for mainnet; `1` for testnet and regtest.
    #[must_use]
    pub const fn coin_type(self) -> u32 {
        match self {
            Self::Mainnet => 133,
            Self::Testnet | Self::Regtest(_) => 1,
        }
    }
}

/// Opaque Zcash consensus parameters.
///
/// Implements [`zcash_protocol::consensus::Parameters`] by delegating to the variant carried
/// by [`Network`]. Construct via [`Network::to_parameters`].
#[derive(Clone, Copy, Debug)]
pub struct NetworkParameters {
    inner: NetworkParametersInner,
}

#[derive(Clone, Copy, Debug)]
enum NetworkParametersInner {
    Mainnet,
    Testnet,
    Regtest(LocalNetwork),
}

impl Parameters for NetworkParameters {
    fn network_type(&self) -> NetworkType {
        match self.inner {
            NetworkParametersInner::Mainnet => MainNetwork.network_type(),
            NetworkParametersInner::Testnet => TestNetwork.network_type(),
            NetworkParametersInner::Regtest(local) => local.network_type(),
        }
    }

    fn activation_height(
        &self,
        nu: NetworkUpgrade,
    ) -> Option<zcash_protocol::consensus::BlockHeight> {
        match self.inner {
            NetworkParametersInner::Mainnet => MainNetwork.activation_height(nu),
            NetworkParametersInner::Testnet => TestNetwork.activation_height(nu),
            NetworkParametersInner::Regtest(local) => local.activation_height(nu),
        }
    }
}

impl NetworkParameters {
    /// Returns the Sapling activation height for this network, if set.
    ///
    /// Convenience accessor for callers (notably storage backends) that need to construct a
    /// `ChainState` near Sapling activation.
    #[must_use]
    pub fn sapling_activation_height(&self) -> Option<BlockHeight> {
        self.activation_height(NetworkUpgrade::Sapling)
            .map(BlockHeight::from)
    }
}

// Serde wire format. `LocalNetwork` is not serde-deriving even with `local-consensus`, so
// `Network` round-trips through `NetworkWire` whenever the `serde` feature is enabled.
#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum NetworkWire {
    Mainnet,
    Testnet,
    Regtest(RegtestActivations),
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct RegtestActivations {
    overwinter: Option<u32>,
    sapling: Option<u32>,
    blossom: Option<u32>,
    heartwood: Option<u32>,
    canopy: Option<u32>,
    nu5: Option<u32>,
    nu6: Option<u32>,
    nu6_1: Option<u32>,
    nu6_2: Option<u32>,
    nu6_3: Option<u32>,
    #[serde(default)]
    nu7: Option<u32>,
    #[serde(default)]
    nu8: Option<u32>,
}

#[cfg(feature = "serde")]
impl From<Network> for NetworkWire {
    fn from(network: Network) -> Self {
        match network {
            Network::Mainnet => Self::Mainnet,
            Network::Testnet => Self::Testnet,
            Network::Regtest(local) => {
                let height_of = |upgrade| local.activation_height(upgrade).map(u32::from);
                Self::Regtest(RegtestActivations {
                    overwinter: height_of(NetworkUpgrade::Overwinter),
                    sapling: height_of(NetworkUpgrade::Sapling),
                    blossom: height_of(NetworkUpgrade::Blossom),
                    heartwood: height_of(NetworkUpgrade::Heartwood),
                    canopy: height_of(NetworkUpgrade::Canopy),
                    nu5: height_of(NetworkUpgrade::Nu5),
                    nu6: height_of(NetworkUpgrade::Nu6),
                    nu6_1: height_of(NetworkUpgrade::Nu6_1),
                    nu6_2: height_of(NetworkUpgrade::Nu6_2),
                    nu6_3: height_of(NetworkUpgrade::Nu6_3),
                    nu7: height_of(NetworkUpgrade::Nu7),
                    nu8: height_of(NetworkUpgrade::Nu8),
                })
            }
        }
    }
}

#[cfg(feature = "serde")]
impl TryFrom<NetworkWire> for Network {
    type Error = ActivationOrderError;

    fn try_from(wire: NetworkWire) -> Result<Self, Self::Error> {
        let activations = match wire {
            NetworkWire::Mainnet => return Ok(Self::Mainnet),
            NetworkWire::Testnet => return Ok(Self::Testnet),
            NetworkWire::Regtest(activations) => activations,
        };
        let steps: Vec<_> = [
            (NetworkUpgrade::Overwinter, activations.overwinter),
            (NetworkUpgrade::Sapling, activations.sapling),
            (NetworkUpgrade::Blossom, activations.blossom),
            (NetworkUpgrade::Heartwood, activations.heartwood),
            (NetworkUpgrade::Canopy, activations.canopy),
            (NetworkUpgrade::Nu5, activations.nu5),
            (NetworkUpgrade::Nu6, activations.nu6),
            (NetworkUpgrade::Nu6_1, activations.nu6_1),
            (NetworkUpgrade::Nu6_2, activations.nu6_2),
            (NetworkUpgrade::Nu6_3, activations.nu6_3),
            (NetworkUpgrade::Nu7, activations.nu7),
            (NetworkUpgrade::Nu8, activations.nu8),
        ]
        .into_iter()
        .filter_map(|(upgrade, height)| height.map(|height| (upgrade, height.into())))
        .collect();
        LocalNetwork::new(&steps).map(Self::Regtest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zcash_protocol::consensus::BranchId;
    #[cfg(not(feature = "serde"))]
    use zcash_protocol::local_consensus::ActivationOrderError;

    #[test]
    fn regtest_matches_local_live_topology() {
        let params = Network::regtest().to_parameters();
        assert_eq!(
            params.activation_height(NetworkUpgrade::Sapling),
            Some(zcash_protocol::consensus::BlockHeight::from_u32(1))
        );
        assert_eq!(
            params.activation_height(NetworkUpgrade::Nu5),
            Some(zcash_protocol::consensus::BlockHeight::from_u32(2))
        );
        assert_eq!(
            params.activation_height(NetworkUpgrade::Nu6),
            Some(zcash_protocol::consensus::BlockHeight::from_u32(2))
        );
        assert_eq!(params.activation_height(NetworkUpgrade::Nu6_1), None);
        assert_eq!(params.activation_height(NetworkUpgrade::Nu6_2), None);
        assert_eq!(params.activation_height(NetworkUpgrade::Nu6_3), None);
        assert_eq!(params.activation_height(NetworkUpgrade::Nu7), None);
        assert_eq!(params.activation_height(NetworkUpgrade::Nu8), None);
    }

    #[test]
    fn coin_type_matches_slip_44() {
        assert_eq!(Network::Mainnet.coin_type(), 133);
        assert_eq!(Network::Testnet.coin_type(), 1);
        assert_eq!(Network::regtest().coin_type(), 1);
    }

    #[test]
    fn network_type_round_trip() {
        let mainnet = Network::Mainnet.to_parameters();
        let testnet = Network::Testnet.to_parameters();
        assert_eq!(mainnet.network_type(), NetworkType::Main);
        assert_eq!(testnet.network_type(), NetworkType::Test);
    }

    fn regtest_with_nu8() -> Result<Network, ActivationOrderError> {
        LocalNetwork::new(&[
            (NetworkUpgrade::Canopy, 1.into()),
            (NetworkUpgrade::Nu6, 2.into()),
            (NetworkUpgrade::Nu6_1, 3.into()),
            (NetworkUpgrade::Nu6_2, 4.into()),
            (NetworkUpgrade::Nu6_3, 5.into()),
            (NetworkUpgrade::Nu7, 6.into()),
            (NetworkUpgrade::Nu8, 7.into()),
        ])
        .map(Network::Regtest)
    }

    #[test]
    fn regtest_activations_select_each_upgrade_branch() -> Result<(), ActivationOrderError> {
        let params = regtest_with_nu8()?.to_parameters();
        for (height, branch, wire_id) in [
            (5, BranchId::Nu6_3, 0x37a5_165b),
            (6, BranchId::Nu7, 0x7719_0ad9),
            (7, BranchId::Nu8, 0x42e1_3092),
        ] {
            let selected = BranchId::for_height(&params, height.into());
            assert_eq!(selected, branch);
            assert_eq!(u32::from(selected), wire_id);
        }
        Ok(())
    }

    #[test]
    fn public_networks_activate_nu8_at_the_deployed_heights() {
        for (network, activation_height) in
            [(Network::Mainnet, 3_685_000), (Network::Testnet, 4_726_000)]
        {
            let params = network.to_parameters();
            assert_eq!(
                BranchId::for_height(&params, (activation_height - 1).into()),
                BranchId::Nu7
            );
            assert_eq!(
                BranchId::for_height(&params, activation_height.into()),
                BranchId::Nu8
            );
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn network_serde_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        for net in [
            Network::Mainnet,
            Network::Testnet,
            Network::regtest(),
            regtest_with_nu8()?,
        ] {
            let encoded = serde_json::to_string(&net)?;
            let decoded: Network = serde_json::from_str(&encoded)?;
            assert_eq!(decoded, net);
        }
        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn unordered_regtest_activations_fail_to_deserialize() {
        let unordered = r#"{"kind":"regtest","overwinter":1,"sapling":1,"blossom":1,"heartwood":1,"canopy":1,"nu5":3,"nu6":2,"nu6_1":null,"nu6_2":null,"nu6_3":null}"#;
        assert!(serde_json::from_str::<Network>(unordered).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn regtest_serialized_before_nu7_still_deserializes() -> Result<(), serde_json::Error> {
        let pre_nu7 = r#"{"kind":"regtest","overwinter":1,"sapling":1,"blossom":1,"heartwood":1,"canopy":1,"nu5":2,"nu6":2,"nu6_1":null,"nu6_2":null,"nu6_3":null}"#;
        let decoded: Network = serde_json::from_str(pre_nu7)?;
        assert_eq!(decoded, Network::regtest());
        Ok(())
    }
}
