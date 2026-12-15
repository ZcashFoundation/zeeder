use std::{collections::HashMap, sync::Arc, time::Duration};

use chrono::Utc;
use metrics::{counter, gauge};
use rand::{rng, seq::SliceRandom};
use tokio::sync::watch;
use zebra_chain::{chain_tip::ChainTip, parameters::Network};
use zebra_network::{AddressBook, PeerSocketAddr, Version};

use crate::{
    crawl::{
        chain_tip::SeederChainTip,
        servability::{UnservableReason, classify_peer},
    },
    metrics::{
        ADDR_FAMILY_IPV4, ADDR_FAMILY_IPV6, LABEL_ADDR_FAMILY, LABEL_NETWORK, LABEL_REASON,
        MUTEX_POISONING_TOTAL, PEERS_KNOWN, PEERS_SERVABLE, PEERS_UNSERVABLE,
    },
};

/// Maximum addresses returned per DNS query, per address family.
const MAX_DNS_RESPONSE_PEERS: usize = 25;

/// How often the served-address cache is recomputed from the address book.
const CACHE_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// How many cache refreshes happen between crawler status logs.
const CRAWLER_STATUS_LOG_REFRESHES: u64 = 120;

/// Cached servable peers for lock-free DNS response generation.
///
/// Updated periodically by a background task so DNS queries read a shuffled,
/// pre-filtered snapshot without ever locking the address book. Address-family
/// slices are reference-counted so DNS queries can clone the snapshot without
/// copying the peer lists.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServablePeers {
    pub(crate) ipv4: Arc<[PeerSocketAddr]>,
    pub(crate) ipv6: Arc<[PeerSocketAddr]>,
}

impl ServablePeers {
    /// Total servable peers across both address families.
    pub(crate) fn total(&self) -> usize {
        self.ipv4.len() + self.ipv6.len()
    }
}

/// Spawns the background task that refreshes one network's served-address cache.
pub(crate) fn spawn(
    address_book: Arc<std::sync::Mutex<AddressBook>>,
    zcash_network: Network,
    network_label: &'static str,
    tip: SeederChainTip,
    target_version: Version,
) -> watch::Receiver<ServablePeers> {
    let (servable_peers_sender, servable_peers_receiver) = watch::channel(ServablePeers::default());

    tokio::spawn(async move {
        let mut refresh_count = 0u64;

        loop {
            tokio::time::sleep(CACHE_REFRESH_INTERVAL).await;
            refresh_count = refresh_count.wrapping_add(1);
            let should_log_status = refresh_count.is_multiple_of(CRAWLER_STATUS_LOG_REFRESHES);
            let minimum_version =
                Version::min_remote_for_height(&zcash_network, tip.best_tip_height());

            let servable_peers = {
                let guard = match address_book.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => {
                        tracing::error!(
                            network = network_label,
                            "address book mutex poisoned during cache update, recovering"
                        );
                        counter!(MUTEX_POISONING_TOTAL, LABEL_NETWORK => network_label)
                            .increment(1);
                        poisoned.into_inner()
                    }
                };
                servable_peers(
                    &guard,
                    &zcash_network,
                    minimum_version,
                    target_version,
                    network_label,
                    should_log_status,
                )
            };

            if servable_peers_sender.send(servable_peers).is_err() {
                tracing::debug!("servable peer cache receiver dropped, stopping cache updater");
                break;
            }
        }
    });

    servable_peers_receiver
}

/// Classify every peer in the book, publish servable and per-reason unservable
/// counts as gauges, and return a shuffled, capped set of servable addresses.
///
/// Peers at the compiled target version are served before peers at the previous
/// admitted floor. Each tier is shuffled before truncation so peers within the
/// same tier rotate evenly.
#[allow(
    clippy::cast_precision_loss,
    reason = "gauge values are peer counts; f64 precision loss is irrelevant"
)]
fn servable_peers(
    book: &AddressBook,
    network: &Network,
    minimum_version: Version,
    target_version: Version,
    network_label: &'static str,
    should_log_status: bool,
) -> ServablePeers {
    let now = Utc::now();

    let mut target_ipv4 = Vec::new();
    let mut fallback_ipv4 = Vec::new();
    let mut target_ipv6 = Vec::new();
    let mut fallback_ipv6 = Vec::new();
    let mut unservable: HashMap<UnservableReason, usize> = HashMap::new();

    for meta in book.peers() {
        match classify_peer(book, &meta, now, network, minimum_version) {
            Ok(()) => {
                let addr = meta.addr();
                let is_target_version = meta
                    .negotiated_version()
                    .is_some_and(|version| version >= target_version);

                match (addr.ip().is_ipv4(), is_target_version) {
                    (true, true) => target_ipv4.push(addr),
                    (true, false) => fallback_ipv4.push(addr),
                    (false, true) => target_ipv6.push(addr),
                    (false, false) => fallback_ipv6.push(addr),
                }
            }
            Err(reason) => *unservable.entry(reason).or_default() += 1,
        }
    }

    let servable_ipv4 = target_ipv4.len() + fallback_ipv4.len();
    let servable_ipv6 = target_ipv6.len() + fallback_ipv6.len();

    gauge!(PEERS_KNOWN, LABEL_NETWORK => network_label).set(book.len() as f64);
    gauge!(PEERS_SERVABLE, LABEL_NETWORK => network_label, LABEL_ADDR_FAMILY => ADDR_FAMILY_IPV4)
        .set(servable_ipv4 as f64);
    gauge!(PEERS_SERVABLE, LABEL_NETWORK => network_label, LABEL_ADDR_FAMILY => ADDR_FAMILY_IPV6)
        .set(servable_ipv6 as f64);
    for reason in UnservableReason::ALL {
        gauge!(PEERS_UNSERVABLE, LABEL_NETWORK => network_label, LABEL_REASON => reason.label())
            .set(unservable.get(&reason).copied().unwrap_or(0) as f64);
    }

    if should_log_status {
        tracing::info!(
            network = network_label,
            total = book.len(),
            servable_v4 = servable_ipv4,
            servable_v6 = servable_ipv6,
            target_version_v4 = target_ipv4.len(),
            target_version_v6 = target_ipv6.len(),
            "crawler status"
        );
    }

    ServablePeers {
        ipv4: shuffled_version_preferred_peers(target_ipv4, fallback_ipv4).into(),
        ipv6: shuffled_version_preferred_peers(target_ipv6, fallback_ipv6).into(),
    }
}

fn shuffled_version_preferred_peers(
    mut target_version: Vec<PeerSocketAddr>,
    mut fallback_version: Vec<PeerSocketAddr>,
) -> Vec<PeerSocketAddr> {
    let mut rng = rng();
    target_version.shuffle(&mut rng);
    fallback_version.shuffle(&mut rng);
    target_version.append(&mut fallback_version);
    target_version.truncate(MAX_DNS_RESPONSE_PEERS);
    target_version
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    use tracing::Span;
    use zebra_chain::block::{self, Height};
    use zebra_chain::parameters::{Network, NetworkUpgrade, testnet::ConfiguredCheckpoints};
    use zebra_network::constants::{CURRENT_NETWORK_PROTOCOL_VERSION, MAX_PEER_MISBEHAVIOR_SCORE};
    use zebra_network::types::{MetaAddr, PeerServices};

    use zebra_network::config::CacheDir;

    use super::*;
    use crate::config::{SeederConfig, ZcashNetwork};

    const TEST_USER_AGENT: &str = "/zeeder-test/";

    fn empty_book() -> AddressBook {
        AddressBook::new(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8233),
            &Network::Mainnet,
            100,
            Span::none(),
        )
    }

    fn peer(octets: [u8; 4], port: u16) -> PeerSocketAddr {
        PeerSocketAddr::from(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(octets)), port))
    }

    fn peer_v6(segments: [u16; 8], port: u16) -> PeerSocketAddr {
        PeerSocketAddr::from(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(segments)), port))
    }

    fn update_connected_peer(
        book: &mut AddressBook,
        addr: PeerSocketAddr,
        services: PeerServices,
        is_inbound: bool,
    ) {
        update_connected_peer_with_version(
            book,
            addr,
            services,
            is_inbound,
            CURRENT_NETWORK_PROTOCOL_VERSION,
        );
    }

    fn update_connected_peer_with_version(
        book: &mut AddressBook,
        addr: PeerSocketAddr,
        services: PeerServices,
        is_inbound: bool,
        version: Version,
    ) {
        book.update(MetaAddr::new_connected(
            addr,
            &services,
            is_inbound,
            TEST_USER_AGENT.to_string(),
            version,
        ));
    }

    #[test]
    fn servable_peer_snapshots_clone_without_copying_peer_lists() {
        let peers = ServablePeers {
            ipv4: vec![peer([1, 2, 3, 4], 8233)].into(),
            ipv6: Arc::default(),
        };

        let cloned_peers = peers.clone();

        assert!(Arc::ptr_eq(&peers.ipv4, &cloned_peers.ipv4));
        assert!(Arc::ptr_eq(&peers.ipv6, &cloned_peers.ipv6));
    }

    /// Never-handshaked peers are in the book but must never be served.
    #[test]
    fn never_handshaked_peers_are_not_servable() {
        let mut book = empty_book();
        book.update(MetaAddr::new_initial_peer(peer([1, 2, 3, 4], 8233)));
        assert_eq!(book.len(), 1, "the peer should be in the book");

        let peers = servable_peers(
            &book,
            &Network::Mainnet,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            "mainnet",
            false,
        );
        assert!(
            peers.ipv4.is_empty() && peers.ipv6.is_empty(),
            "never-handshaked peers must not be served"
        );
    }

    /// A recently-handshaked full node (advertising NODE_NETWORK) is servable.
    #[test]
    fn recently_connected_full_node_is_servable() {
        let mut book = empty_book();
        update_connected_peer(
            &mut book,
            peer([1, 2, 3, 4], 8233),
            PeerServices::NODE_NETWORK,
            false,
        );

        let peers = servable_peers(
            &book,
            &Network::Mainnet,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            "mainnet",
            false,
        );
        let served: Vec<IpAddr> = peers.ipv4.iter().map(|p| p.ip()).collect();
        assert_eq!(served, vec![IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))]);
    }

    /// Custom Testnet shapes: a name, and the first upgrade that activates after
    /// height 1, if any.
    ///
    /// Zebra requires Canopy, and every upgrade before it, at height 1 on a
    /// network without checkpoints, so only the checkpointed shape activates
    /// `Overwinter` through `Heartwood` at their own heights.
    const CUSTOM_TESTNET_SHAPES: [(&str, Option<NetworkUpgrade>); 3] = [
        ("every-upgrade-at-height-one", None),
        ("upgrades-spaced-after-canopy", Some(NetworkUpgrade::Nu5)),
        (
            "upgrades-spaced-after-before-overwinter",
            Some(NetworkUpgrade::Overwinter),
        ),
    ];

    /// Load a custom Testnet zone through Zeeder's own configuration path.
    ///
    /// The network activates every compiled upgrade after `Genesis`: each one
    /// before `first_spaced` at height 1, and each one from `first_spaced` on
    /// ten blocks after the previous one. When Canopy activates after height 1,
    /// the network gets the checkpoints Zebra requires below Canopy. The early
    /// NU7 lengthens the default funding streams, so Zebra repeats their
    /// addresses to cover them.
    fn load_custom_testnet(
        test_name: &str,
        first_spaced: Option<NetworkUpgrade>,
    ) -> Result<zebra_network::Config, Box<dyn std::error::Error>> {
        let mut height = 1;
        let mut canopy_height = height;
        let mut activation_heights = String::new();
        for upgrade in NetworkUpgrade::iter().filter(|&upgrade| upgrade > NetworkUpgrade::Genesis) {
            if first_spaced.is_some_and(|first_spaced| upgrade >= first_spaced) {
                height += 10;
            }
            if upgrade == NetworkUpgrade::Canopy {
                canopy_height = height;
            }
            writeln!(
                activation_heights,
                "{} = {height}",
                toml::Value::try_from(upgrade)?
            )?;
        }
        let checkpoints = if canopy_height > 1 {
            let checkpoints = ConfiguredCheckpoints::HeightsAndHashes(vec![
                (Height(0), Network::new_default_testnet().genesis_hash()),
                (Height(canopy_height - 1), block::Hash([1; 32])),
            ]);
            format!("checkpoints = {}\n", toml::Value::try_from(checkpoints)?)
        } else {
            String::new()
        };

        let path = std::env::temp_dir().join(format!(
            "zeeder-address-cache-{test_name}-{}.toml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            format!(
                r#"
[zones.testnet]
domain = "testnet.seeder.example.com"
nameserver = "ns-testnet.seeder.example.com"
initial_testnet_peers = ["zebra-0.zebra:18233"]

[zones.testnet.testnet_parameters]
network_name = "PrivateTestnet"
network_magic = [0, 1, 0, 7]
slow_start_interval = 0
extend_funding_stream_addresses_as_required = true
{checkpoints}
[zones.testnet.testnet_parameters.activation_heights]
{activation_heights}"#
            ),
        )?;
        let loaded = temp_env::with_vars(
            [
                ("ZEEDER__ZONES__TESTNET__DOMAIN", None::<&str>),
                ("ZEEDER__ZONES__TESTNET__NAMESERVER", None),
                ("ZEEDER__ZONES__TESTNET__ADDITIONAL_NAMESERVERS", None),
                ("ZEEDER__ZONES__TESTNET__INITIAL_TESTNET_PEERS", None),
            ],
            || SeederConfig::load_with_env(Some(path.clone())),
        );
        std::fs::remove_file(&path)?;

        let mut network_config = loaded?
            .network_configs
            .remove(&ZcashNetwork::Testnet)
            .ok_or("validation derives a network config for every zone")?;
        network_config.cache_dir = CacheDir::disabled();
        Ok(network_config)
    }

    /// Healthy private custom-Testnet peers are served at the custom network's
    /// floor, which the crawler enforces from startup.
    ///
    /// The public Testnet NU8 minimum of `170_200` is too low for a custom
    /// Testnet running Zebra 8.0.0.
    #[tokio::test]
    async fn private_testnet_peers_are_servable_at_the_custom_network_floor()
    -> Result<(), Box<dyn std::error::Error>> {
        for (shape, first_spaced) in CUSTOM_TESTNET_SHAPES {
            let crate::seeder::CrawlerFloor {
                network,
                activation_target,
                tip,
                min_protocol_version,
                ..
            } = crate::seeder::crawler_floor(&load_custom_testnet(
                &format!("servable-floor-{shape}"),
                first_spaced,
            )?)
            .await;

            assert_eq!(network.magic().0, [0, 1, 0, 7], "{shape}");
            assert!(tip.is_activation_confirmed(), "{shape}");
            assert_eq!(
                min_protocol_version,
                Version(170_210),
                "{shape}: the crawler starts at the custom network's floor"
            );

            let mut book = AddressBook::new(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), network.default_port()),
                &network,
                100,
                Span::none(),
            );
            for host in 1..=3 {
                update_connected_peer(
                    &mut book,
                    peer([10, 0, 0, host], network.default_port()),
                    PeerServices::NODE_NETWORK,
                    false,
                );
            }
            let outdated_peers = [
                (4, Version(170_150)),
                (5, Version(170_180)),
                (6, Version(170_190)),
                (7, Version(170_200)),
            ]
            .map(|(host, version)| {
                let addr = peer([10, 0, 0, host], network.default_port());
                update_connected_peer_with_version(
                    &mut book,
                    addr,
                    PeerServices::NODE_NETWORK,
                    false,
                    version,
                );
                (addr, version)
            });

            let peers = servable_peers(
                &book,
                &network,
                min_protocol_version,
                activation_target.required_version,
                "testnet",
                false,
            );

            assert_eq!(
                peers.ipv4.len(),
                3,
                "{shape}: floor {min_protocol_version:?} must admit current private peers"
            );
            for (addr, version) in outdated_peers {
                assert!(
                    !peers.ipv4.contains(&addr),
                    "{shape}: a peer at {version:?} is below the custom network's floor"
                );
            }
        }
        Ok(())
    }

    /// The crawler's floor on a custom Testnet is never below the network's own
    /// floor, and is above it only before the network's first upgrade after
    /// `BeforeOverwinter`.
    ///
    /// The crawler enforces the newest upgrade's floor from startup, which is
    /// correct only while zebra-network gives every custom Testnet upgrade after
    /// `BeforeOverwinter` the same floor. The checked heights cross the
    /// activation of every compiled upgrade, so a dependency update that gives
    /// any of them its own floor fails this test.
    #[tokio::test]
    async fn custom_testnet_crawler_floor_matches_the_network_floor_from_its_first_upgrade()
    -> Result<(), Box<dyn std::error::Error>> {
        for (shape, first_spaced) in CUSTOM_TESTNET_SHAPES {
            let crate::seeder::CrawlerFloor {
                network,
                activation_target,
                min_protocol_version,
                ..
            } = crate::seeder::crawler_floor(&load_custom_testnet(
                &format!("first-upgrade-floor-{shape}"),
                first_spaced,
            )?)
            .await;

            let activated: Vec<NetworkUpgrade> = network.activation_list().into_values().collect();
            let spaced: Vec<NetworkUpgrade> = NetworkUpgrade::iter()
                .filter(|&upgrade| first_spaced.is_some_and(|first_spaced| upgrade >= first_spaced))
                .collect();
            assert!(
                activated.ends_with(&spaced),
                "{shape}: every upgrade from {first_spaced:?} on activates at its own height, but the network activates {activated:?}"
            );
            assert_eq!(
                NetworkUpgrade::iter().last(),
                Some(NetworkUpgrade::current(
                    &network,
                    activation_target.activation_height
                )),
                "{shape}: the target is the newest compiled upgrade"
            );

            let first_upgrade_height = NetworkUpgrade::Overwinter
                .activation_height(&network)
                .ok_or("every shape activates an upgrade after BeforeOverwinter")?;
            assert_eq!(
                Version::min_remote_for_height(&network, first_upgrade_height),
                activation_target.required_version,
                "{shape}: the network's floor reaches the target version at its first upgrade"
            );

            let network_floor = |height| Version::min_remote_for_height(&network, Height(height));
            let heights = 0..=activation_target.confirmation_height.0;
            let first_height_below_network_floor = heights
                .clone()
                .find(|&height| min_protocol_version < network_floor(height));
            let above_network_floor: Vec<u32> = heights
                .filter(|&height| min_protocol_version > network_floor(height))
                .collect();
            assert_eq!(
                first_height_below_network_floor, None,
                "{shape}: crawler floor {min_protocol_version:?}"
            );
            assert_eq!(
                above_network_floor,
                (0..first_upgrade_height.0).collect::<Vec<_>>(),
                "{shape}: crawler floor {min_protocol_version:?}"
            );
        }
        Ok(())
    }

    /// Only Mainnet and public Testnet observe activation and read a persisted
    /// activation record.
    #[tokio::test]
    async fn only_public_networks_observe_activation() -> Result<(), Box<dyn std::error::Error>> {
        let cache_dir = CacheDir::custom_path(std::env::temp_dir().join(format!(
            "zeeder-address-cache-activation-record-{}",
            std::process::id()
        )));

        let mut custom_config = load_custom_testnet("activation-record", None)?;
        custom_config.cache_dir = cache_dir.clone();
        let custom = crate::seeder::crawler_floor(&custom_config).await;
        assert_eq!(custom.confirmation_path, None);
        assert!(custom.tip.is_activation_confirmed());
        assert_eq!(custom.min_protocol_version, Version(170_210));

        for (network, record, previous_floor) in [
            (
                Network::Mainnet,
                "network/mainnet.activation",
                Version(170_190),
            ),
            (
                Network::new_default_testnet(),
                "network/testnet.activation",
                Version(170_180),
            ),
        ] {
            let public = crate::seeder::crawler_floor(&zebra_network::Config {
                network,
                cache_dir: cache_dir.clone(),
                ..zebra_network::Config::default()
            })
            .await;
            assert!(
                public
                    .confirmation_path
                    .is_some_and(|path| path.ends_with(record)),
                "{record}"
            );
            assert!(!public.tip.is_activation_confirmed(), "{record}");
            assert_eq!(public.min_protocol_version, previous_floor, "{record}");
        }
        Ok(())
    }

    #[test]
    fn peer_admitted_before_activation_is_removed_by_the_new_floor() {
        let mut book = empty_book();
        book.update(MetaAddr::new_connected(
            peer([1, 2, 3, 4], 8233),
            &PeerServices::NODE_NETWORK,
            false,
            TEST_USER_AGENT.to_string(),
            zebra_network::Version(170_150),
        ));

        let peers = servable_peers(
            &book,
            &Network::Mainnet,
            zebra_network::Version(170_160),
            zebra_network::Version(170_160),
            "mainnet",
            false,
        );

        assert!(
            peers.ipv4.is_empty() && peers.ipv6.is_empty(),
            "a cached handshake below the raised floor must stop being served"
        );
    }

    #[test]
    fn recently_connected_non_full_node_is_not_servable() {
        let mut book = empty_book();
        update_connected_peer(
            &mut book,
            peer([1, 2, 3, 4], 8233),
            PeerServices::empty(),
            false,
        );

        let peers = servable_peers(
            &book,
            &Network::Mainnet,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            "mainnet",
            false,
        );
        assert!(
            peers.ipv4.is_empty() && peers.ipv6.is_empty(),
            "a recently-live non-full-node peer must not be served"
        );
    }

    #[test]
    fn recently_connected_inbound_peer_is_not_servable() {
        let mut book = empty_book();
        update_connected_peer(
            &mut book,
            peer([1, 2, 3, 4], 8233),
            PeerServices::NODE_NETWORK,
            true,
        );

        let peers = servable_peers(
            &book,
            &Network::Mainnet,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            "mainnet",
            false,
        );
        assert!(
            peers.ipv4.is_empty() && peers.ipv6.is_empty(),
            "an inbound peer must not be served"
        );
    }

    /// Banning one IPv6 peer keeps its whole `/64` out of DNS responses.
    ///
    /// zebra-network bans a peer group — one IPv4 address, or one IPv6 `/64` —
    /// so it drops the banned address's `/64` siblings from the book and
    /// refuses to re-add them. The seeder relies on that instead of filtering
    /// by address, so a sibling that never misbehaved itself must disappear too,
    /// while an unrelated `/64` stays servable.
    #[test]
    fn banning_an_ipv6_peer_excludes_its_whole_slash_64() {
        let mut book = empty_book();
        let offender = peer_v6([0x2a00, 0x1450, 0x4001, 0x0801, 0, 0, 0, 0x1], 8233);
        let sibling = peer_v6([0x2a00, 0x1450, 0x4001, 0x0801, 0, 0, 0, 0x2], 8233);
        let unrelated = peer_v6([0x2a00, 0x1450, 0x4001, 0x0802, 0, 0, 0, 0x1], 8233);
        for addr in [offender, sibling, unrelated] {
            update_connected_peer(&mut book, addr, PeerServices::NODE_NETWORK, false);
        }

        book.update(MetaAddr::new_misbehavior(
            offender,
            MAX_PEER_MISBEHAVIOR_SCORE,
            "test ban",
        ));
        update_connected_peer(&mut book, sibling, PeerServices::NODE_NETWORK, false);

        let peers = servable_peers(
            &book,
            &Network::Mainnet,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            "mainnet",
            false,
        );
        assert_eq!(
            &*peers.ipv6,
            &[unrelated],
            "only the peer outside the banned /64 may be served"
        );
    }

    /// A handshaked peer on a non-default port cannot be reached via DNS (which
    /// carries no port), so it is not servable.
    #[test]
    fn responded_peer_on_wrong_port_is_not_servable() {
        let mut book = empty_book();
        update_connected_peer(
            &mut book,
            peer([1, 2, 3, 4], 1234),
            PeerServices::NODE_NETWORK,
            false,
        );

        let peers = servable_peers(
            &book,
            &Network::Mainnet,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            CURRENT_NETWORK_PROTOCOL_VERSION,
            "mainnet",
            false,
        );
        assert!(
            peers.ipv4.is_empty(),
            "peers on a non-default port must not be served"
        );
    }

    #[test]
    fn mainnet_prefers_nu8_peers_then_removes_fallbacks_on_confirmation() {
        let network = Network::Mainnet;
        let target = crate::crawl::activation::ActivationTarget::latest(&network);
        let tip = SeederChainTip::new(target, false);
        let mut book = empty_book();
        let nu7 = peer([20, 1, 1, 1], 8233);
        let release_candidate = peer([30, 1, 1, 1], 8233);
        let nu8 = peer([40, 1, 1, 1], 8233);
        for (addr, version) in [
            (peer([50, 1, 1, 1], 8233), Version(170_160)),
            (nu7, Version(170_190)),
            (release_candidate, Version(170_200)),
            (nu8, Version(170_210)),
        ] {
            update_connected_peer_with_version(
                &mut book,
                addr,
                PeerServices::NODE_NETWORK,
                false,
                version,
            );
        }

        let snapshot = || {
            servable_peers(
                &book,
                &network,
                Version::min_remote_for_height(&network, tip.best_tip_height()),
                target.required_version,
                "mainnet",
                false,
            )
        };
        let before = snapshot();
        assert_eq!(before.ipv4.len(), 3);
        assert_eq!(before.ipv4[0], nu8);
        assert!(before.ipv4.contains(&nu7));
        assert!(before.ipv4.contains(&release_candidate));

        tip.confirm_activation();
        assert_eq!(&*snapshot().ipv4, &[nu8]);
    }

    #[test]
    fn target_version_peers_fill_dns_responses_before_fallback_peers() {
        let mut book = empty_book();
        let previous_version = Version(170_150);
        let target_version = Version(170_160);

        for host in 1..=30 {
            update_connected_peer_with_version(
                &mut book,
                peer([20, 1, 1, host], 8233),
                PeerServices::NODE_NETWORK,
                false,
                target_version,
            );
            update_connected_peer_with_version(
                &mut book,
                peer([30, 1, 1, host], 8233),
                PeerServices::NODE_NETWORK,
                false,
                previous_version,
            );
        }

        let peers = servable_peers(
            &book,
            &Network::Mainnet,
            previous_version,
            target_version,
            "mainnet",
            false,
        );

        assert_eq!(peers.ipv4.len(), MAX_DNS_RESPONSE_PEERS);
        assert!(
            peers.ipv4.iter().all(|addr| match addr.ip() {
                IpAddr::V4(ip) => ip.octets()[0] == 20,
                IpAddr::V6(_) => false,
            }),
            "a full target-version tier must exclude fallback peers from the response"
        );
    }

    #[test]
    fn testnet_target_version_peers_fill_dns_responses_before_fallback_peers() {
        let network = Network::new_default_testnet();
        let unservable_version = Version(170_150);
        let previous_version = Version(170_160);
        let target_version = Version(170_180);
        let book_with = |target_peers: u8| {
            let mut book = AddressBook::new(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 18233),
                &network,
                100,
                Span::none(),
            );
            let peers = [
                (20, target_peers, target_version),
                (30, 14, previous_version),
                (40, 1, unservable_version),
            ];
            for (first_octet, count, version) in peers {
                for host in 1..=count {
                    update_connected_peer_with_version(
                        &mut book,
                        peer([first_octet, 1, 1, host], 18233),
                        PeerServices::NODE_NETWORK,
                        false,
                        version,
                    );
                }
            }
            book
        };
        let first_octets = |book: &AddressBook| -> Vec<u8> {
            servable_peers(
                book,
                &network,
                previous_version,
                target_version,
                "testnet",
                false,
            )
            .ipv4
            .iter()
            .map(|addr| match addr.ip() {
                IpAddr::V4(ip) => ip.octets()[0],
                IpAddr::V6(_) => 0,
            })
            .collect()
        };

        let full = first_octets(&book_with(30));
        assert_eq!(full.len(), MAX_DNS_RESPONSE_PEERS);
        assert!(
            full.iter().all(|octet| *octet == 20),
            "a full target-version tier must exclude fallback peers from the response"
        );

        // Every servable peer fits in the sparse answer, so the floor check is exact.
        let sparse = first_octets(&book_with(10));
        assert_eq!(sparse.len(), 24);
        assert!(sparse[..10].iter().all(|octet| *octet == 20));
        assert!(sparse[10..].iter().all(|octet| *octet == 30));
    }

    #[test]
    fn fallback_peers_top_up_a_sparse_target_version_tier() {
        let mut book = empty_book();
        let previous_version = Version(170_150);
        let target_version = Version(170_160);

        for host in 1..=5 {
            update_connected_peer_with_version(
                &mut book,
                peer([20, 1, 1, host], 8233),
                PeerServices::NODE_NETWORK,
                false,
                target_version,
            );
        }
        for host in 1..=25 {
            update_connected_peer_with_version(
                &mut book,
                peer([30, 1, 1, host], 8233),
                PeerServices::NODE_NETWORK,
                false,
                previous_version,
            );
        }

        let peers = servable_peers(
            &book,
            &Network::Mainnet,
            previous_version,
            target_version,
            "mainnet",
            false,
        );
        let target_version_count = peers
            .ipv4
            .iter()
            .filter(|addr| match addr.ip() {
                IpAddr::V4(ip) => ip.octets()[0] == 20,
                IpAddr::V6(_) => false,
            })
            .count();

        assert_eq!(peers.ipv4.len(), MAX_DNS_RESPONSE_PEERS);
        assert_eq!(
            target_version_count, 5,
            "all available target-version peers must be retained before fallback top-up"
        );
    }

    /// zebra-network removes a peer from the book when it bans it, so the seeder
    /// never has to filter banned IPs itself.
    #[test]
    fn banned_peers_are_removed_from_the_book() {
        let mut book = empty_book();
        let addr = peer([1, 2, 3, 4], 8233);
        update_connected_peer(&mut book, addr, PeerServices::NODE_NETWORK, false);
        assert_eq!(book.len(), 1, "the peer starts in the book");

        book.update(MetaAddr::new_misbehavior(
            addr,
            MAX_PEER_MISBEHAVIOR_SCORE,
            "test ban",
        ));

        assert_eq!(book.len(), 0, "a banned peer is removed from the book");
        assert!(
            book.bans().is_banned(addr.ip()),
            "the banned ip is recorded in the ban set"
        );
    }
}
