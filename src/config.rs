//! Layered configuration for the seeder: defaults, then an optional TOML file,
//! then `ZEEDER__*` environment variables (each layer overriding the last).
//!
//! One process serves one DNS zone per Zcash network. Each `[zones.<network>]`
//! entry binds a network to its authoritative DNS identity; all zones share a
//! single DNS listener, rate limiter, and metrics endpoint.

use color_eyre::eyre::{Context, Result, bail, ensure, eyre};
use config::{Config, Environment, File};
use hickory_proto::rr::{LowerName, Name};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::NonZeroU32,
};
use zebra_chain::parameters::Network;
use zebra_network::CacheDir;

/// Zeeder process configuration.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SeederConfig {
    /// Shared DNS server settings (one listener serves every zone).
    pub(crate) dns: DnsConfig,

    /// Per-network served zones, keyed by Zcash network (`mainnet`, `testnet`).
    pub(crate) zones: BTreeMap<ZcashNetwork, ZoneConfig>,

    /// Prometheus metrics configuration. If `None`, metrics are disabled.
    pub(crate) metrics: Option<MetricsConfig>,

    /// Health and readiness endpoint. If `None`, the endpoint is disabled.
    pub(crate) health: Option<HealthConfig>,

    /// Rate limiting configuration. If `None`, rate limiting is disabled (not
    /// recommended for production).
    pub(crate) rate_limit: Option<RateLimitConfig>,
}

/// Zcash network choices the seeder can crawl and serve.
#[derive(
    clap::ValueEnum,
    Clone,
    Copy,
    Debug,
    Deserialize,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ZcashNetwork {
    /// The production Zcash network.
    Mainnet,

    /// The default public Zcash test network.
    Testnet,
}

impl ZcashNetwork {
    /// Convert to the public zebra-chain network this zone key names.
    ///
    /// A zone configured with custom Testnet parameters crawls a different
    /// network; read it from [`LoadedConfig::network_configs`].
    pub(crate) fn to_zebra(self) -> Network {
        match self {
            Self::Mainnet => Network::Mainnet,
            Self::Testnet => Network::new_default_testnet(),
        }
    }

    /// Stable lowercase label, used as the `network` metric label value and in
    /// log fields.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            Self::Testnet => "testnet",
        }
    }
}

/// Authoritative DNS identity for a single network's seed zone.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ZoneConfig {
    /// The domain name this zone is authoritative for.
    pub(crate) domain: String,

    /// The primary authoritative nameserver for `domain` and the SOA MNAME.
    ///
    /// This must be outside `domain` because Zeeder does not serve address
    /// records for nameserver hostnames.
    pub(crate) nameserver: String,

    /// Additional authoritative nameservers included in the zone's NS `RRset`.
    ///
    /// Every name must be outside `domain` and distinct from the primary and
    /// every other additional nameserver.
    pub(crate) additional_nameservers: Vec<String>,

    /// DNS response TTL (time to live) in seconds for this zone.
    ///
    /// Lower values mean fresher data but more queries. Testnet typically uses
    /// a shorter TTL than mainnet because its peer set churns faster.
    pub(crate) ttl: u32,

    /// Custom Testnet parameters in Zebra's `[network.testnet_parameters]`
    /// format, parsed and validated by zebra-network. Testnet zone only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) testnet_parameters: Option<toml::Table>,

    /// Initial peers of the custom Testnet, as `host:port`. Required with
    /// `testnet_parameters` and rejected without it, so a custom Testnet never
    /// falls back to the public Testnet seeders.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) initial_testnet_peers: Vec<String>,
}

impl Default for ZoneConfig {
    fn default() -> Self {
        Self {
            domain: String::new(),
            nameserver: String::new(),
            additional_nameservers: Vec::new(),
            ttl: 600,
            testnet_parameters: None,
            initial_testnet_peers: Vec::new(),
        }
    }
}

impl ZoneConfig {
    /// Parse and validate this zone, returning its domain for cross-zone checks.
    fn validated_domain(&self, network: ZcashNetwork) -> Result<LowerName> {
        let network = network.label();
        let domain = parse_dns_name(&format!("zones.{network}.domain"), &self.domain)?;
        let primary_nameserver =
            parse_dns_name(&format!("zones.{network}.nameserver"), &self.nameserver)?;
        let mut nameservers = BTreeSet::new();
        validate_nameserver(
            &domain,
            &mut nameservers,
            &format!("zones.{network}.nameserver"),
            primary_nameserver,
        )?;
        for (index, nameserver) in self.additional_nameservers.iter().enumerate() {
            let field = format!("zones.{network}.additional_nameservers[{index}]");
            let nameserver = parse_dns_name(&field, nameserver)?;
            validate_nameserver(&domain, &mut nameservers, &field, nameserver)?;
        }

        Ok(LowerName::from(domain))
    }

    /// Build the zebra-network configuration for this zone's crawler.
    ///
    /// Validation calls this once and keeps the result in [`LoadedConfig`];
    /// every network-specific consumer (handshake, peer cache, protocol floor,
    /// servability, and activation observer) reads the network from it. The
    /// P2P listener binds the network's default port (mainnet `8233`, testnet
    /// `18233`), so two crawlers in one process never collide. zebra-network
    /// keys the peer cache file by network name. A custom Testnet has no
    /// initial peers or peer cache in this configuration, because Zeeder adds
    /// its configured peers to the crawler while it runs.
    fn network_config(&self, network: ZcashNetwork) -> Result<zebra_network::Config> {
        let label = network.label();
        let mut config = match (network, &self.testnet_parameters) {
            (ZcashNetwork::Testnet, Some(parameters)) => {
                custom_testnet_config(parameters, &self.initial_testnet_peers)?
            }
            (ZcashNetwork::Mainnet, Some(_)) => {
                bail!("zones.mainnet.testnet_parameters is only supported on the testnet zone")
            }
            (_, None) => {
                ensure!(
                    self.initial_testnet_peers.is_empty(),
                    "zones.{label}.initial_testnet_peers is only supported with zones.testnet.testnet_parameters"
                );
                zebra_network::Config {
                    network: network.to_zebra(),
                    ..zebra_network::Config::default()
                }
            }
        };

        config.listen_addr = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            config.network.default_port(),
        );
        config.external_addr = None;
        config.max_connections_per_ip = 1;

        Ok(config)
    }
}

/// Parse a custom Testnet with zebra-network's own `[network]` deserializer.
fn custom_testnet_config(
    parameters: &toml::Table,
    initial_peers: &[String],
) -> Result<zebra_network::Config> {
    ensure!(
        !initial_peers.is_empty(),
        "zones.testnet.initial_testnet_peers must list at least one peer of the custom Testnet"
    );
    for (index, peer) in initial_peers.iter().enumerate() {
        validate_initial_peer(peer)
            .wrap_err_with(|| format!("zones.testnet.initial_testnet_peers[{index}] is invalid"))?;
    }

    let mut config: zebra_network::Config = toml::Table::from_iter([
        ("network".to_owned(), toml::Value::from("Testnet")),
        (
            "testnet_parameters".to_owned(),
            toml::Value::Table(parameters.clone()),
        ),
        (
            "initial_testnet_peers".to_owned(),
            toml::Value::from(initial_peers.to_vec()),
        ),
    ])
    .try_into()
    .wrap_err("zones.testnet.testnet_parameters must be valid Zebra custom Testnet parameters")?;

    // Zebra reserves Mainnet's magic, but accepts public Testnet's magic for a
    // renamed network with compatible consensus parameters. Zeeder does not
    // check a remote genesis block, so the magic is what keeps public peers out
    // of the custom crawler.
    ensure!(
        config.network.magic() != Network::new_default_testnet().magic(),
        "zones.testnet.testnet_parameters must set a network_magic distinct from public Testnet; remove testnet_parameters to crawl public Testnet"
    );

    // zebra-network resolves its initial peers once, and never retries an
    // initial or cached peer whose first connection failed. Zeeder resolves the
    // configured peers itself, repeatedly, so they reach the crawler as
    // retryable candidates (see `crawl::initial_peers`).
    config.initial_testnet_peers.clear();
    config.cache_dir = CacheDir::disabled();

    Ok(config)
}

/// Check that a custom Testnet peer is a `host:port` the system resolver
/// accepts.
///
/// A lookup without a valid port never succeeds, so Zeeder rejects a malformed
/// entry at startup instead of retrying it forever. This checks syntax only:
/// Zeeder looks the name up while it runs, and retries a name that does not
/// resolve yet.
fn validate_initial_peer(peer: &str) -> Result<()> {
    let port = if let Ok(addr) = peer.parse::<SocketAddr>() {
        addr.port()
    } else {
        let (host, port) = peer
            .rsplit_once(':')
            .ok_or_else(|| eyre!("{peer:?} must be host:port"))?;
        ensure!(
            !host.is_empty() && !host.contains(':') && !host.contains(char::is_whitespace),
            "{peer:?} must be host:port, with IPv6 addresses in brackets"
        );
        port.parse().unwrap_or(0)
    };
    ensure!(
        port != 0,
        "{peer:?} must end in a port number from 1 to 65535"
    );

    Ok(())
}

/// Shared DNS server configuration.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DnsConfig {
    /// The socket address Hickory DNS binds to, serving every configured zone.
    ///
    /// Defaults to `0.0.0.0:53`.
    pub(crate) listen_addr: SocketAddr,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            listen_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 53),
        }
    }
}

fn parse_dns_name(field: &str, name_text: &str) -> Result<Name> {
    let mut name = Name::from_ascii(name_text)
        .wrap_err_with(|| format!("{field} must be a valid DNS name: {name_text:?}"))?;
    name.set_fqdn(true);
    Ok(name)
}

fn ensure_nameserver_is_out_of_zone(domain: &Name, nameserver: &Name) -> Result<()> {
    let domain = LowerName::from(domain.clone());
    let nameserver = LowerName::from(nameserver.clone());

    ensure!(
        !domain.zone_of(&nameserver),
        "nameserver must be outside its zone domain because Zeeder does not serve address records for nameserver hostnames"
    );

    Ok(())
}

fn validate_nameserver(
    domain: &Name,
    nameservers: &mut BTreeSet<LowerName>,
    field: &str,
    nameserver: Name,
) -> Result<()> {
    ensure_nameserver_is_out_of_zone(domain, &nameserver)?;
    ensure!(
        nameservers.insert(LowerName::from(nameserver)),
        "{field} duplicates another nameserver in the zone"
    );
    Ok(())
}

/// Configuration for Prometheus metrics.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct MetricsConfig {
    /// The socket address to expose Prometheus metrics on. Defaults to
    /// `0.0.0.0:9999`.
    pub(crate) endpoint_addr: SocketAddr,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            endpoint_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9999),
        }
    }
}

/// Configuration for the health and readiness endpoint.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct HealthConfig {
    /// The socket address to serve `/health` and `/ready` on. Defaults to
    /// `0.0.0.0:8080`.
    pub(crate) endpoint_addr: SocketAddr,

    /// Minimum servable peers a zone needs before it reports ready. Defaults to
    /// `1`. A zone with fewer servable peers makes `/ready` return `503`.
    pub(crate) ready_threshold: usize,
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            endpoint_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080),
            ready_threshold: 1,
        }
    }
}

/// Configuration for DNS query rate limiting.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RateLimitConfig {
    /// Maximum queries per second per IP address. Defaults to `10`.
    pub(crate) queries_per_second: u32,

    /// Burst capacity (maximum queries in a short burst). Defaults to `20`
    /// (twice the rate).
    pub(crate) burst_size: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            queries_per_second: 10,
            burst_size: 20,
        }
    }
}

impl RateLimitConfig {
    pub(crate) fn nonzero_queries_per_second(&self) -> Result<NonZeroU32> {
        nonzero_config_value("rate_limit.queries_per_second", self.queries_per_second)
    }

    pub(crate) fn nonzero_burst_size(&self) -> Result<NonZeroU32> {
        nonzero_config_value("rate_limit.burst_size", self.burst_size)
    }

    fn validate(&self) -> Result<()> {
        self.nonzero_queries_per_second()?;
        self.nonzero_burst_size()?;
        Ok(())
    }
}

fn nonzero_config_value(field: &str, configured_value: u32) -> Result<NonZeroU32> {
    NonZeroU32::new(configured_value).ok_or_else(|| eyre!("{field} must be greater than 0"))
}

impl Default for SeederConfig {
    fn default() -> Self {
        Self {
            dns: DnsConfig::default(),
            zones: BTreeMap::new(),
            metrics: None,
            health: None,
            rate_limit: Some(RateLimitConfig::default()),
        }
    }
}

/// A validated configuration and the crawler configuration derived from it.
#[derive(Debug)]
pub(crate) struct LoadedConfig {
    /// The merged settings, as `print-config` renders them.
    pub(crate) settings: SeederConfig,

    /// Each zone's zebra-network configuration, derived once during validation
    /// so startup never parses the network parameters again.
    pub(crate) network_configs: BTreeMap<ZcashNetwork, zebra_network::Config>,
}

/// A configuration layer that can set zone fields, named for error messages.
type ConfigLayer<'a> = (&'static str, &'a Config);

/// Zone fields that decide which DNS name publishes the zone's peers.
const ZONE_IDENTITY_FIELDS: [&str; 3] = ["domain", "nameserver", "additional_nameservers"];

impl SeederConfig {
    /// Load configuration, layering defaults, an optional TOML file, and
    /// environment variables.
    ///
    /// Precedence, lowest to highest:
    /// 1. Default values
    /// 2. Config file (if a path is provided)
    /// 3. Environment variables (`ZEEDER__*`)
    pub(crate) fn load_with_env(path: Option<std::path::PathBuf>) -> Result<LoadedConfig> {
        let file = path
            .map(|path| Config::builder().add_source(File::from(path)).build())
            .transpose()?;
        let environment = Config::builder()
            .add_source(
                Environment::with_prefix("ZEEDER")
                    .separator("__")
                    .list_separator(",")
                    .with_list_parse_key("zones.mainnet.additional_nameservers")
                    .with_list_parse_key("zones.testnet.additional_nameservers")
                    .with_list_parse_key("zones.testnet.initial_testnet_peers")
                    .try_parsing(true),
            )
            .build()?;

        let mut builder = Config::builder().add_source(Config::try_from(&Self::default())?);
        if let Some(file) = &file {
            builder = builder.add_source(file.clone());
        }
        let settings: Self = builder
            .add_source(environment.clone())
            .build()?
            .try_deserialize()?;

        let mut layers = Vec::new();
        if let Some(file) = &file {
            layers.push(("config file", file));
        }
        layers.push(("environment", &environment));
        settings.validate(&layers)
    }

    fn validate(self, layers: &[ConfigLayer<'_>]) -> Result<LoadedConfig> {
        ensure!(
            !self.zones.is_empty(),
            "at least one zone must be configured, e.g. [zones.mainnet] or [zones.testnet]"
        );

        let mut zone_domains: Vec<(ZcashNetwork, LowerName)> = Vec::new();
        let mut network_configs = BTreeMap::new();
        for (network, zone) in &self.zones {
            zone_domains.push((*network, zone.validated_domain(*network)?));
            if zone.testnet_parameters.is_some() {
                ensure_custom_network_keeps_its_identity(*network, layers)?;
            }
            network_configs.insert(*network, zone.network_config(*network)?);
        }
        ensure_zones_are_disjoint(&zone_domains)?;

        if let Some(rate_limit) = &self.rate_limit {
            rate_limit.validate()?;
        }

        Ok(LoadedConfig {
            settings: self,
            network_configs,
        })
    }
}

/// Require a custom network zone to take its network parameters, domain, and
/// nameservers from a single configuration layer.
///
/// A deployment that sets a zone's public domain through the environment must
/// not combine it with custom parameters from a config file: the zone would
/// publish a private network's peers, including private addresses, under that
/// public name. Zeeder cannot tell a public domain from a private one, but it
/// can refuse a zone assembled from layers written for different deployments.
///
/// Layers merge `testnet_parameters` key by key, so no other layer may add to
/// or override individual parameters. A layer that set one parameter would
/// keep another layer's network magic and could bring its own domain to that
/// network.
fn ensure_custom_network_keeps_its_identity(
    network: ZcashNetwork,
    layers: &[ConfigLayer<'_>],
) -> Result<()> {
    let label = network.label();
    let sets = |layer: &Config, field: &str| {
        layer
            .get::<config::Value>(&format!("zones.{label}.{field}"))
            .is_ok()
    };

    let parameter_sources: Vec<&str> = layers
        .iter()
        .filter(|(_, layer)| sets(layer, "testnet_parameters"))
        .map(|(source, _)| *source)
        .collect();
    ensure!(
        parameter_sources.len() <= 1,
        "the {} each set testnet_parameters for zones.{label}; a custom Testnet zone must take its testnet_parameters and its domain and nameservers from one source",
        parameter_sources.join(" and the "),
    );

    for (source, layer) in layers {
        let sets_parameters = sets(layer, "testnet_parameters");
        let sets_identity = ZONE_IDENTITY_FIELDS.iter().any(|field| sets(layer, field));
        ensure!(
            sets_parameters == sets_identity,
            "the {source} sets {} for zones.{label} but not {}; a custom Testnet zone must take its testnet_parameters and its domain and nameservers from the same source, so they cannot combine into a zone that publishes the custom network under another deployment's domain",
            if sets_parameters {
                "testnet_parameters"
            } else {
                "the domain or nameservers"
            },
            if sets_parameters {
                "the domain or nameservers"
            } else {
                "testnet_parameters"
            },
        );
    }

    Ok(())
}

/// Reject zones whose domains are equal or nested, so a query routes to exactly
/// one zone.
fn ensure_zones_are_disjoint(zone_domains: &[(ZcashNetwork, LowerName)]) -> Result<()> {
    for (outer_index, (left_network, left_domain)) in zone_domains.iter().enumerate() {
        for (right_network, right_domain) in &zone_domains[outer_index + 1..] {
            ensure!(
                !left_domain.zone_of(right_domain) && !right_domain.zone_of(left_domain),
                "zones {} ({left_domain}) and {} ({right_domain}) overlap; each zone domain must be disjoint so queries route unambiguously",
                left_network.label(),
                right_network.label(),
            );
        }
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        fs,
        path::{Path, PathBuf},
        time::{SystemTime, UNIX_EPOCH},
    };

    type TestResult<T = ()> = color_eyre::Result<T>;

    fn config_file_path(name: &str) -> TestResult<PathBuf> {
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();

        Ok(std::env::temp_dir().join(format!("zeeder-{name}-{timestamp}.toml")))
    }

    /// A minimal valid single-zone TOML body for tests that need a config file.
    const MAINNET_ZONE_TOML: &str = r#"
[zones.mainnet]
domain = "mainnet.seeder.example.com"
nameserver = "ns-mainnet.seeder.example.com"
ttl = 600
"#;

    #[test]
    fn test_default_config() {
        let config = SeederConfig::default();
        assert_eq!(config.dns.listen_addr.to_string(), "0.0.0.0:53");
        assert!(
            config.zones.is_empty(),
            "the default ships no zones; operators declare their own"
        );
    }

    #[test]
    fn default_config_fails_validation_without_zones() {
        let config = temp_env::with_vars(no_env_overrides(), || load_settings(None));

        assert!(
            config.is_err(),
            "a config with no zones should fail validation"
        );
    }

    #[test]
    fn test_network_config_ports_match_their_network() -> TestResult {
        let zone = ZoneConfig::default();
        let mainnet = zone.network_config(ZcashNetwork::Mainnet)?;
        let testnet = zone.network_config(ZcashNetwork::Testnet)?;

        assert_eq!(mainnet.network, Network::Mainnet);
        assert_eq!(testnet.network, Network::new_default_testnet());
        assert_eq!(mainnet.listen_addr.port(), Network::Mainnet.default_port());
        assert_eq!(
            testnet.listen_addr.port(),
            Network::new_default_testnet().default_port()
        );
        assert!(mainnet.external_addr.is_none());
        assert_eq!(mainnet.max_connections_per_ip, 1);
        assert_eq!(
            testnet.initial_peer_hostnames(),
            zebra_network::Config::default().initial_testnet_peers,
            "public Testnet keeps zebra-network's default seeders"
        );
        Ok(())
    }

    #[test]
    fn operations_docs_include_crawler_listener_firewall_ports() {
        let operations_docs = include_str!("../docs/operations.md");

        for port in [
            Network::Mainnet.default_port(),
            Network::new_default_testnet().default_port(),
        ] {
            let firewall_command = format!("ufw allow {port}/tcp");
            assert!(
                operations_docs.contains(&firewall_command),
                "`{firewall_command}` should be documented in the firewall checklist"
            );
        }
    }

    #[test]
    fn operations_docs_include_config_reference_rows() {
        let operations_docs = include_str!("../docs/operations.md");
        let expected_rows = [
            "| `dns.listen_addr` | `ZEEDER__DNS__LISTEN_ADDR` | `0.0.0.0:53` | Shared DNS listener for every zone |",
            "| `zones.<network>.domain` | `ZEEDER__ZONES__<NETWORK>__DOMAIN` | (none) | Authoritative domain for that network |",
            "| `zones.<network>.nameserver` | `ZEEDER__ZONES__<NETWORK>__NAMESERVER` | (none) | Primary out-of-zone nameserver and SOA MNAME |",
            "| `zones.<network>.additional_nameservers` | `ZEEDER__ZONES__<NETWORK>__ADDITIONAL_NAMESERVERS` | `[]` | Comma-separated additional out-of-zone nameservers |",
            "| `zones.<network>.ttl` | `ZEEDER__ZONES__<NETWORK>__TTL` | `600` | DNS response TTL in seconds |",
            "| `zones.testnet.testnet_parameters` | (config file only) | (public Testnet) | Custom Testnet parameters in Zebra's `[network.testnet_parameters]` format |",
            "| `zones.testnet.initial_testnet_peers` | `ZEEDER__ZONES__TESTNET__INITIAL_TESTNET_PEERS` | `[]` | Comma-separated `host:port` peers of the custom Testnet, resolved again every 30 seconds; required with `testnet_parameters` |",
            "| `rate_limit.queries_per_second` | `ZEEDER__RATE_LIMIT__QUERIES_PER_SECOND` | `10` | Max queries/sec per IP; must be greater than 0 |",
            "| `rate_limit.burst_size` | `ZEEDER__RATE_LIMIT__BURST_SIZE` | `20` | Burst capacity; must be greater than 0 |",
            "| `metrics.endpoint_addr` | `ZEEDER__METRICS__ENDPOINT_ADDR` | (disabled) | Prometheus endpoint |",
            "| `health.endpoint_addr` | `ZEEDER__HEALTH__ENDPOINT_ADDR` | (disabled) | Health and readiness endpoint |",
            "| `health.ready_threshold` | `ZEEDER__HEALTH__READY_THRESHOLD` | `1` | Servable peers per zone required for readiness |",
        ];

        for row in expected_rows {
            assert!(
                operations_docs.contains(row),
                "docs/operations.md should document `{row}`"
            );
        }
    }

    /// Env keys present in `.env.example`, paired with `None` so each is cleared
    /// from the ambient environment before the example is layered back on.
    fn env_example_overrides() -> Vec<(&'static str, Option<&'static str>)> {
        [
            "ZEEDER__DNS__LISTEN_ADDR",
            "ZEEDER__ZONES__MAINNET__DOMAIN",
            "ZEEDER__ZONES__MAINNET__NAMESERVER",
            "ZEEDER__ZONES__MAINNET__ADDITIONAL_NAMESERVERS",
            "ZEEDER__ZONES__MAINNET__TTL",
            "ZEEDER__ZONES__TESTNET__DOMAIN",
            "ZEEDER__ZONES__TESTNET__NAMESERVER",
            "ZEEDER__ZONES__TESTNET__ADDITIONAL_NAMESERVERS",
            "ZEEDER__ZONES__TESTNET__TTL",
            "ZEEDER__METRICS__ENDPOINT_ADDR",
            "ZEEDER__HEALTH__ENDPOINT_ADDR",
            "ZEEDER__RATE_LIMIT__QUERIES_PER_SECOND",
            "ZEEDER__RATE_LIMIT__BURST_SIZE",
        ]
        .into_iter()
        .map(|key| (key, None))
        .collect()
    }

    /// Clears every `ZEEDER__*` key this test module sets, so ambient
    /// environment never leaks into a `load_with_env` call.
    fn no_env_overrides() -> Vec<(&'static str, Option<&'static str>)> {
        let mut overrides = env_example_overrides();
        overrides.extend([
            ("ZEEDER__ZONES__TESTNET__INITIAL_TESTNET_PEERS", None),
            (
                "ZEEDER__ZONES__TESTNET__TESTNET_PARAMETERS__SLOW_START_INTERVAL",
                None,
            ),
            (
                "ZEEDER__ZONES__TESTNET__TESTNET_PARAMETERS__NETWORK_NAME",
                None,
            ),
        ]);
        overrides
    }

    /// Load the merged settings, discarding the derived crawler configs.
    fn load_settings(path: Option<PathBuf>) -> TestResult<SeederConfig> {
        SeederConfig::load_with_env(path).map(|loaded| loaded.settings)
    }

    /// Load `body` as a config file with no ambient `ZEEDER__*` overrides
    /// except `extra_env`.
    fn load_toml(
        name: &str,
        body: &str,
        extra_env: &[(&'static str, Option<&'static str>)],
    ) -> TestResult<LoadedConfig> {
        let path = config_file_path(name)?;
        fs::write(&path, body)?;
        let mut env = no_env_overrides();
        env.extend_from_slice(extra_env);
        let config = temp_env::with_vars(env, || SeederConfig::load_with_env(Some(path.clone())));
        fs::remove_file(&path)?;
        config
    }

    const CUSTOM_TESTNET_ZONE: &str = r#"
[zones.testnet]
domain = "testnet.seeder.example.com"
nameserver = "ns-testnet.seeder.example.com"
"#;

    const CUSTOM_TESTNET_PEERS: &str = r#"
initial_testnet_peers = ["zebra-0.zebra:18233", "zebra-1.zebra:18233", "zebra-2.zebra:18233"]
"#;

    const CUSTOM_TESTNET_PARAMETERS: &str = r#"
[zones.testnet.testnet_parameters]
network_name = "PrivateTestnet"
network_magic = [0, 1, 0, 7]
slow_start_interval = 0

[zones.testnet.testnet_parameters.activation_heights]
BeforeOverwinter = 1
Overwinter = 1
Sapling = 1
Blossom = 1
Heartwood = 1
Canopy = 1
NU5 = 1
"#;

    fn assert_rejected(config: TestResult<LoadedConfig>, expected: &str, reason: &str) {
        let message = config.err().map(|error| format!("{error:#}"));
        assert!(
            message
                .as_deref()
                .is_some_and(|message| message.contains(expected)),
            "{reason}; expected {expected:?} in {message:?}"
        );
    }

    fn custom_testnet_toml() -> String {
        format!("{CUSTOM_TESTNET_ZONE}{CUSTOM_TESTNET_PEERS}{CUSTOM_TESTNET_PARAMETERS}")
    }

    /// Load a single custom Testnet zone that lists `peers`, as a config file
    /// with no ambient `ZEEDER__*` overrides.
    pub(crate) fn load_custom_testnet(name: &str, peers: &[String]) -> TestResult<LoadedConfig> {
        let peers = toml::Value::from(peers.to_vec());
        load_toml(
            name,
            &format!(
                "{CUSTOM_TESTNET_ZONE}initial_testnet_peers = {peers}\n{CUSTOM_TESTNET_PARAMETERS}"
            ),
            &[],
        )
    }

    fn crawler_config(
        config: &LoadedConfig,
        network: ZcashNetwork,
    ) -> TestResult<&zebra_network::Config> {
        config
            .network_configs
            .get(&network)
            .ok_or_else(|| eyre!("validation derives a network config for every zone"))
    }

    #[test]
    fn custom_testnet_reaches_the_crawler_config_without_startup_peers() -> TestResult {
        let config = load_toml(
            "custom-testnet",
            &format!("{MAINNET_ZONE_TOML}{}", custom_testnet_toml()),
            &[],
        )?;

        let network_config = crawler_config(&config, ZcashNetwork::Testnet)?;
        let network = &network_config.network;

        assert_eq!(network.magic().0, [0, 1, 0, 7]);
        assert_eq!(network.to_string(), "PrivateTestnet");
        assert_eq!(
            network_config.listen_addr.port(),
            network.default_port(),
            "the crawler listens on the custom network's default port"
        );
        assert!(
            network_config.initial_peer_hostnames().is_empty(),
            "zebra-network resolves no initial peers, so it never falls back to public seeders"
        );
        assert_eq!(
            network_config.cache_dir.peer_cache_file_path(network),
            None,
            "zebra-network loads no cached peers it would dial only once"
        );
        assert_eq!(
            config.settings.zones[&ZcashNetwork::Testnet].initial_testnet_peers,
            [
                "zebra-0.zebra:18233",
                "zebra-1.zebra:18233",
                "zebra-2.zebra:18233"
            ],
            "the zone keeps the configured peers for Zeeder to resolve"
        );

        let mainnet = crawler_config(&config, ZcashNetwork::Mainnet)?;
        assert_eq!(
            mainnet.network,
            Network::Mainnet,
            "another zone in the same file keeps its public network"
        );
        assert!(
            mainnet
                .cache_dir
                .peer_cache_file_path(&mainnet.network)
                .is_some(),
            "a public network keeps its peer cache"
        );
        Ok(())
    }

    #[test]
    fn custom_testnet_peers_and_ttl_can_come_from_the_environment() -> TestResult {
        let config = load_toml(
            "custom-testnet-env-peers",
            &format!("{CUSTOM_TESTNET_ZONE}{CUSTOM_TESTNET_PARAMETERS}"),
            &[
                (
                    "ZEEDER__ZONES__TESTNET__INITIAL_TESTNET_PEERS",
                    Some("10.0.0.1:18233,10.0.0.2:18233"),
                ),
                ("ZEEDER__ZONES__TESTNET__TTL", Some("60")),
            ],
        )?;

        let zone = &config.settings.zones[&ZcashNetwork::Testnet];
        assert_eq!(
            zone.initial_testnet_peers,
            ["10.0.0.1:18233", "10.0.0.2:18233"]
        );
        assert_eq!(zone.ttl, 60);
        Ok(())
    }

    /// The environment the GCP fleet sets for its public Testnet zone.
    const FLEET_TESTNET_IDENTITY: [(&str, Option<&str>); 4] = [
        (
            "ZEEDER__ZONES__TESTNET__DOMAIN",
            Some("testnet.seeder.zfnd.org"),
        ),
        ("ZEEDER__ZONES__TESTNET__NAMESERVER", Some("ns1.zfnd.org")),
        (
            "ZEEDER__ZONES__TESTNET__ADDITIONAL_NAMESERVERS",
            Some("ns2.zfnd.org,ns3.zfnd.org"),
        ),
        ("ZEEDER__ZONES__TESTNET__TTL", Some("300")),
    ];

    /// The GCP fleet names its public zones through the environment. A custom
    /// Testnet file loaded into such a deployment must not inherit that name.
    #[test]
    fn custom_testnet_rejects_a_dns_identity_from_another_source() {
        let fleet_identity = FLEET_TESTNET_IDENTITY;

        for (name, env) in [
            ("fleet", &fleet_identity[..]),
            ("domain", &fleet_identity[..1]),
            ("nameserver", &fleet_identity[1..2]),
            ("additional-nameservers", &fleet_identity[2..3]),
        ] {
            let config = load_toml(
                &format!("custom-testnet-env-{name}"),
                &format!("{MAINNET_ZONE_TOML}{}", custom_testnet_toml()),
                env,
            );

            assert_rejected(
                config,
                "the environment sets the domain or nameservers for zones.testnet but not testnet_parameters",
                &format!("an environment {name} override must not publish a custom Testnet"),
            );
        }

        let config = load_toml(
            "custom-testnet-env-identity-only",
            &format!("{CUSTOM_TESTNET_PEERS}{CUSTOM_TESTNET_PARAMETERS}").replacen(
                "initial_testnet_peers",
                "[zones.testnet]\ninitial_testnet_peers",
                1,
            ),
            &fleet_identity,
        );
        assert_rejected(
            config,
            "the config file sets testnet_parameters for zones.testnet but not the domain or nameservers",
            "a custom Testnet file without its own domain must not adopt the environment's",
        );
    }

    /// An environment parameter must not bring its own DNS names to a file's
    /// custom Testnet.
    ///
    /// The environment merges into the file's `testnet_parameters` key by key,
    /// so one environment parameter keeps the file's magic and activation
    /// heights.
    #[test]
    fn custom_testnet_rejects_parameters_from_two_sources() {
        let parameter = (
            "ZEEDER__ZONES__TESTNET__TESTNET_PARAMETERS__SLOW_START_INTERVAL",
            Some("0"),
        );
        let mut fleet = FLEET_TESTNET_IDENTITY.to_vec();
        fleet.push((
            "ZEEDER__ZONES__TESTNET__TESTNET_PARAMETERS__NETWORK_NAME",
            Some("EnvTestnet"),
        ));

        for (name, env) in [
            (
                "domain",
                vec![
                    ("ZEEDER__ZONES__TESTNET__DOMAIN", Some("public.example")),
                    parameter,
                ],
            ),
            (
                "nameserver",
                vec![
                    (
                        "ZEEDER__ZONES__TESTNET__NAMESERVER",
                        Some("ns.public.example"),
                    ),
                    parameter,
                ],
            ),
            ("fleet", fleet),
            ("parameter-only", vec![parameter]),
        ] {
            let config = load_toml(
                &format!("custom-testnet-env-parameters-{name}"),
                &format!("{MAINNET_ZONE_TOML}{}", custom_testnet_toml()),
                &env,
            );

            assert_rejected(
                config,
                "the config file and the environment each set testnet_parameters for zones.testnet",
                &format!(
                    "an environment {name} override must not add to a custom Testnet file's parameters"
                ),
            );
        }
    }

    #[test]
    fn custom_testnet_config_round_trips_through_print_config() -> TestResult {
        let config = load_toml("custom-testnet-print", &custom_testnet_toml(), &[])?;
        let rendered = toml::to_string_pretty(&config.settings)?;
        let reloaded = load_toml("custom-testnet-reload", &rendered, &[])?;

        let original = crawler_config(&config, ZcashNetwork::Testnet)?;
        let reloaded = crawler_config(&reloaded, ZcashNetwork::Testnet)?;
        assert_eq!(reloaded.network, original.network);
        assert_eq!(
            reloaded.initial_peer_hostnames(),
            original.initial_peer_hostnames()
        );
        Ok(())
    }

    #[test]
    fn custom_testnet_without_initial_peers_is_rejected() {
        let config = load_toml(
            "custom-testnet-no-peers",
            &format!(
                "{CUSTOM_TESTNET_ZONE}initial_testnet_peers = []\n{CUSTOM_TESTNET_PARAMETERS}"
            ),
            &[],
        );

        assert_rejected(
            config,
            "initial_testnet_peers must list at least one peer",
            "a custom Testnet must not fall back to the public Testnet seeders",
        );
    }

    #[test]
    fn malformed_initial_testnet_peer_is_rejected() {
        let config = load_toml(
            "custom-testnet-empty-peer",
            &format!(
                "{CUSTOM_TESTNET_ZONE}initial_testnet_peers = [\"\"]\n{CUSTOM_TESTNET_PARAMETERS}"
            ),
            &[],
        );

        assert_rejected(
            config,
            "initial_testnet_peers[0] is invalid",
            "an empty peer would panic in zebra-network's resolver",
        );
    }

    #[test]
    fn initial_peer_syntax_matches_what_zebra_network_resolves() {
        for peer in [
            "zebra-0.zebra.zcash.svc.cluster.local:18233",
            "zebra-0.zebra:18233",
            "10.0.0.1:18233",
            "[fd00::1]:18233",
        ] {
            assert!(
                validate_initial_peer(peer).is_ok(),
                "{peer:?} should be accepted"
            );
        }

        for peer in [
            "",
            "zebra-0.zebra",
            ":18233",
            "zebra-0.zebra:",
            "zebra-0.zebra:0",
            "zebra-0.zebra:65536",
            "zebra-0.zebra:port",
            "fd00::1",
            "fd00::1:18233",
            "[fd00::1]",
            "zebra 0:18233",
        ] {
            assert!(
                validate_initial_peer(peer).is_err(),
                "{peer:?} should be rejected"
            );
        }
    }

    #[test]
    fn initial_testnet_peers_without_custom_parameters_are_rejected() {
        let config = load_toml(
            "public-testnet-peers",
            &format!("{CUSTOM_TESTNET_ZONE}{CUSTOM_TESTNET_PEERS}"),
            &[],
        );

        assert_rejected(
            config,
            "initial_testnet_peers is only supported with zones.testnet.testnet_parameters",
            "public Testnet keeps zebra-network's default seeders",
        );
    }

    #[test]
    fn custom_parameters_on_the_mainnet_zone_are_rejected() {
        let config = load_toml(
            "mainnet-custom-parameters",
            &format!(
                "{MAINNET_ZONE_TOML}{CUSTOM_TESTNET_PEERS}{}",
                CUSTOM_TESTNET_PARAMETERS.replace("zones.testnet", "zones.mainnet")
            ),
            &[],
        );

        assert_rejected(
            config,
            "zones.mainnet.testnet_parameters is only supported on the testnet zone",
            "only the testnet zone accepts custom parameters",
        );
    }

    #[test]
    fn unknown_testnet_parameter_is_rejected() {
        let config = load_toml(
            "custom-testnet-unknown-field",
            &format!(
                "{CUSTOM_TESTNET_ZONE}{CUSTOM_TESTNET_PEERS}{}",
                CUSTOM_TESTNET_PARAMETERS.replace(
                    "network_name =",
                    "network_magik = [0, 1, 0, 8]\nnetwork_name ="
                )
            ),
            &[],
        );

        assert_rejected(
            config,
            "unknown field `network_magik`",
            "zebra-network rejects unknown testnet parameters",
        );
    }

    /// Without checkpoints, Zebra requires Canopy, and so Overwinter, at height 1.
    ///
    /// Because of this rule, the crawler's floor on a custom Testnet without
    /// checkpoints exceeds the network's own floor only at the genesis block.
    #[test]
    fn custom_testnet_without_checkpoints_must_activate_canopy_at_height_one() {
        let parameters = r#"
[zones.testnet.testnet_parameters]
network_name = "PrivateTestnet"
network_magic = [0, 1, 0, 7]
slow_start_interval = 0

[zones.testnet.testnet_parameters.activation_heights]
BeforeOverwinter = 1
Overwinter = 2
Sapling = 2
Blossom = 2
Heartwood = 2
Canopy = 2
NU5 = 2
"#;
        let config = load_toml(
            "custom-testnet-late-canopy",
            &format!("{CUSTOM_TESTNET_ZONE}{CUSTOM_TESTNET_PEERS}{parameters}"),
            &[],
        );

        assert_rejected(
            config,
            "checkpoints must be provided for block heights below the mandatory checkpoint height",
            "Zebra rejects a custom Testnet that activates Canopy after height 1 without checkpoints",
        );
    }

    /// Each of these parameter sets would let the crawler handshake with
    /// public peers. Zebra rejects Mainnet's magic itself and accepts the rest.
    #[test]
    fn custom_testnet_with_public_network_magic_is_rejected() {
        let public_testnet_magic = format!("{:?}", Network::new_default_testnet().magic().0);
        let mainnet_magic = format!("{:?}", Network::Mainnet.magic().0);

        for (name, parameters, expected) in [
            (
                "public-testnet",
                "checkpoints = true\n".to_owned(),
                "must set a network_magic distinct from public Testnet",
            ),
            (
                "renamed-default-magic",
                "network_name = \"PrivateTestnet\"\ncheckpoints = true\n".to_owned(),
                "must set a network_magic distinct from public Testnet",
            ),
            (
                "renamed-explicit-testnet-magic",
                format!(
                    "network_name = \"PrivateTestnet\"\nnetwork_magic = {public_testnet_magic}\ncheckpoints = true\n"
                ),
                "must set a network_magic distinct from public Testnet",
            ),
            (
                "mainnet-magic",
                CUSTOM_TESTNET_PARAMETERS
                    .replace("[0, 1, 0, 7]", &mainnet_magic)
                    .replace("[zones.testnet.testnet_parameters]\n", ""),
                "network magic should be distinct from reserved network magics",
            ),
        ] {
            let config = load_toml(
                &format!("custom-testnet-{name}"),
                &format!(
                    "{CUSTOM_TESTNET_ZONE}{CUSTOM_TESTNET_PEERS}[zones.testnet.testnet_parameters]\n{parameters}"
                ),
                &[],
            );

            assert_rejected(
                config,
                expected,
                &format!("{name}: a custom Testnet must not share a public network's magic"),
            );
        }
    }

    #[test]
    fn config_path_env_var_is_not_a_config_key() -> TestResult {
        let config = load_toml(
            "config-path-env",
            MAINNET_ZONE_TOML,
            &[("ZEEDER_CONFIG", Some("/etc/zeeder/zeeder.toml"))],
        )?;

        assert_eq!(config.settings.zones.len(), 1);
        Ok(())
    }

    #[test]
    fn env_example_loads_with_supported_config_keys() -> TestResult {
        let env_example_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(".env.example");
        let mut env_example_vars = Vec::new();

        for item in dotenvy::from_path_iter(&env_example_path)? {
            let (key, value) = item?;
            env_example_vars.push((key, Some(value)));
        }

        let actual_keys: Vec<&str> = env_example_vars
            .iter()
            .map(|(key, _value)| key.as_str())
            .collect();
        let expected_keys: Vec<&str> = env_example_overrides()
            .iter()
            .map(|(key, _value)| *key)
            .collect();
        assert_eq!(actual_keys.as_slice(), expected_keys.as_slice());

        let scoped_env: Vec<(&str, Option<&str>)> = env_example_vars
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_deref()))
            .collect();
        let config = temp_env::with_vars(&scoped_env, || load_settings(None))?;

        let mainnet = config
            .zones
            .get(&ZcashNetwork::Mainnet)
            .ok_or_else(|| eyre!("mainnet zone should load"))?;
        let testnet = config
            .zones
            .get(&ZcashNetwork::Testnet)
            .ok_or_else(|| eyre!("testnet zone should load"))?;
        assert_eq!(config.dns.listen_addr.to_string(), "0.0.0.0:1053");
        assert_eq!(mainnet.domain, "mainnet.seeder.example.com");
        assert_eq!(testnet.domain, "testnet.seeder.example.com");
        assert_eq!(testnet.ttl, 300);

        Ok(())
    }

    #[test]
    fn test_rate_limit_default() {
        let config = SeederConfig::default();
        assert_eq!(
            config
                .rate_limit
                .map(|rl| (rl.queries_per_second, rl.burst_size)),
            Some((10, 20))
        );
    }

    #[test]
    fn config_with_zones_serializes_to_toml() -> TestResult {
        // `print-config` renders the resolved config as TOML, so a config that
        // includes zones (network-keyed map) must be TOML-serializable.
        let config = temp_env::with_vars(no_env_overrides(), || {
            let path = config_file_path("toml-roundtrip")?;
            fs::write(&path, MAINNET_ZONE_TOML)?;
            let config = load_settings(Some(path.clone()));
            fs::remove_file(&path)?;
            config
        })?;

        let rendered = toml::to_string_pretty(&config)?;
        assert!(
            rendered.contains("[zones.mainnet]"),
            "serialized config should render the network-keyed zone table"
        );
        assert!(
            !rendered.contains("testnet_parameters") && !rendered.contains("initial_testnet_peers"),
            "public zones render without custom Testnet fields"
        );
        Ok(())
    }

    #[test]
    fn loads_multi_zone_toml_config_file() -> TestResult {
        let path = config_file_path("config")?;
        fs::write(
            &path,
            r#"
[dns]
listen_addr = "127.0.0.1:1053"

[zones.mainnet]
domain = "mainnet.seeder.example.com"
nameserver = "ns-mainnet.seeder.example.com"
additional_nameservers = [
    "ns2-mainnet.seeder.example.com",
    "ns3-mainnet.seeder.example.com",
]
ttl = 600

[zones.testnet]
domain = "testnet.seeder.example.com"
nameserver = "ns-testnet.seeder.example.com"
additional_nameservers = ["ns2-testnet.seeder.example.com"]
ttl = 300

[rate_limit]
queries_per_second = 50
burst_size = 100

[metrics]
endpoint_addr = "127.0.0.1:9999"
"#,
        )?;

        let config = temp_env::with_vars(no_env_overrides(), || load_settings(Some(path.clone())));
        fs::remove_file(&path)?;
        let config = config?;

        assert_eq!(config.dns.listen_addr.to_string(), "127.0.0.1:1053");
        assert_eq!(config.zones.len(), 2);
        let mainnet = config
            .zones
            .get(&ZcashNetwork::Mainnet)
            .ok_or_else(|| eyre!("mainnet zone should load"))?;
        assert_eq!(mainnet.domain, "mainnet.seeder.example.com");
        assert_eq!(mainnet.additional_nameservers.len(), 2);
        assert_eq!(mainnet.ttl, 600);
        assert_eq!(
            config.zones[&ZcashNetwork::Testnet].ttl,
            300,
            "each zone keeps its own ttl"
        );
        assert_eq!(
            config
                .rate_limit
                .map(|rate_limit| (rate_limit.queries_per_second, rate_limit.burst_size)),
            Some((50, 100))
        );
        Ok(())
    }

    #[test]
    fn env_parses_additional_nameservers_as_a_list() -> TestResult {
        let config = temp_env::with_vars(
            [
                (
                    "ZEEDER__ZONES__MAINNET__DOMAIN",
                    Some("mainnet.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__MAINNET__NAMESERVER",
                    Some("ns1.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__MAINNET__ADDITIONAL_NAMESERVERS",
                    Some("ns2.seeder.example.com,ns3.seeder.example.com"),
                ),
            ],
            || load_settings(None),
        )?;

        assert_eq!(
            config.zones[&ZcashNetwork::Mainnet].additional_nameservers,
            ["ns2.seeder.example.com", "ns3.seeder.example.com"]
        );
        Ok(())
    }

    #[test]
    fn env_populates_and_overrides_zones() -> TestResult {
        let path = config_file_path("env-zone")?;
        fs::write(&path, MAINNET_ZONE_TOML)?;

        let config = temp_env::with_vars(
            [
                (
                    "ZEEDER__ZONES__MAINNET__DOMAIN",
                    Some("override.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__TESTNET__DOMAIN",
                    Some("testnet.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__TESTNET__NAMESERVER",
                    Some("ns-testnet.seeder.example.com"),
                ),
                ("ZEEDER__ZONES__TESTNET__TTL", Some("300")),
            ],
            || load_settings(Some(path.clone())),
        );
        fs::remove_file(&path)?;
        let config = config?;

        assert_eq!(
            config.zones[&ZcashNetwork::Mainnet].domain,
            "override.seeder.example.com",
            "env overrides a file-defined zone field"
        );
        assert_eq!(
            config.zones[&ZcashNetwork::Testnet].domain,
            "testnet.seeder.example.com",
            "env adds a zone not present in the file"
        );
        Ok(())
    }

    #[test]
    fn unknown_zone_field_is_rejected() {
        let config = temp_env::with_vars(
            [
                (
                    "ZEEDER__ZONES__MAINNET__DOMAIN",
                    Some("mainnet.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__MAINNET__NAMESERVER",
                    Some("ns-mainnet.seeder.example.com"),
                ),
                ("ZEEDER__ZONES__MAINNET__TTTL", Some("600")),
            ],
            || load_settings(None),
        );

        assert!(config.is_err(), "an unknown zone field should fail");
    }

    #[test]
    fn flat_dns_env_key_is_rejected() {
        let config = temp_env::with_vars(single_mainnet_env("ZEEDER__DNS_TTL", "300"), || {
            load_settings(None)
        });

        assert!(config.is_err(), "flat DNS config key should fail");
    }

    #[test]
    fn upstream_network_env_key_is_rejected() {
        let config = temp_env::with_vars(
            single_mainnet_env("ZEEDER__NETWORK__NETWORK", "Testnet"),
            || load_settings(None),
        );

        assert!(
            config.is_err(),
            "upstream zebra-network config key should fail"
        );
    }

    #[test]
    fn zebra_namespace_env_key_is_ignored() -> TestResult {
        let config = temp_env::with_vars(
            single_mainnet_env("ZEBRA_NETWORK__NETWORK", "Testnet"),
            || load_settings(None),
        )?;

        assert_eq!(config.zones.len(), 1, "only the mainnet zone should load");
        assert!(config.zones.contains_key(&ZcashNetwork::Mainnet));
        Ok(())
    }

    /// A valid single mainnet zone declared entirely via env, plus one extra
    /// key under test.
    fn single_mainnet_env(
        extra_key: &'static str,
        extra_value: &'static str,
    ) -> Vec<(&'static str, Option<&'static str>)> {
        vec![
            (
                "ZEEDER__ZONES__MAINNET__DOMAIN",
                Some("mainnet.seeder.example.com"),
            ),
            (
                "ZEEDER__ZONES__MAINNET__NAMESERVER",
                Some("ns-mainnet.seeder.example.com"),
            ),
            (extra_key, Some(extra_value)),
        ]
    }

    #[test]
    fn invalid_zone_domain_is_rejected() {
        let config = temp_env::with_vars(
            [
                ("ZEEDER__ZONES__MAINNET__DOMAIN", Some("not a domain")),
                (
                    "ZEEDER__ZONES__MAINNET__NAMESERVER",
                    Some("ns-mainnet.seeder.example.com"),
                ),
            ],
            || load_settings(None),
        );

        assert!(config.is_err(), "invalid zone domain should fail");
    }

    #[test]
    fn in_zone_nameserver_is_rejected() {
        let config = temp_env::with_vars(
            [
                (
                    "ZEEDER__ZONES__TESTNET__DOMAIN",
                    Some("testnet.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__TESTNET__NAMESERVER",
                    Some("ns.testnet.seeder.example.com"),
                ),
            ],
            || load_settings(None),
        );

        assert!(
            config.is_err(),
            "in-zone nameserver should fail because Zeeder does not serve glue"
        );
    }

    #[test]
    fn in_zone_additional_nameserver_is_rejected() {
        let config = temp_env::with_vars(
            [
                (
                    "ZEEDER__ZONES__TESTNET__DOMAIN",
                    Some("testnet.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__TESTNET__NAMESERVER",
                    Some("ns1.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__TESTNET__ADDITIONAL_NAMESERVERS",
                    Some("ns2.testnet.seeder.example.com"),
                ),
            ],
            || load_settings(None),
        );

        assert!(
            config.is_err(),
            "in-zone additional nameservers should fail because Zeeder does not serve glue"
        );
    }

    #[test]
    fn duplicate_nameservers_are_rejected() {
        let config = temp_env::with_vars(
            [
                (
                    "ZEEDER__ZONES__MAINNET__DOMAIN",
                    Some("mainnet.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__MAINNET__NAMESERVER",
                    Some("ns1.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__MAINNET__ADDITIONAL_NAMESERVERS",
                    Some("NS1.SEEDER.EXAMPLE.COM.,ns2.seeder.example.com"),
                ),
            ],
            || load_settings(None),
        );

        assert!(
            config.is_err(),
            "nameserver duplicates should be rejected case-insensitively"
        );
    }

    #[test]
    fn overlapping_zone_domains_are_rejected() {
        let config = temp_env::with_vars(
            [
                ("ZEEDER__ZONES__MAINNET__DOMAIN", Some("seeder.example.com")),
                ("ZEEDER__ZONES__MAINNET__NAMESERVER", Some("ns.example.com")),
                (
                    "ZEEDER__ZONES__TESTNET__DOMAIN",
                    Some("testnet.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__TESTNET__NAMESERVER",
                    Some("ns-testnet.example.com"),
                ),
            ],
            || load_settings(None),
        );

        assert!(
            config.is_err(),
            "a zone nested inside another should fail to keep routing unambiguous"
        );
    }

    #[test]
    fn unknown_metrics_env_key_is_rejected() {
        let config = temp_env::with_vars(
            single_mainnet_env("ZEEDER__METRICS__ENDPOINT_ADRR", "127.0.0.1:0"),
            || load_settings(None),
        );

        assert!(config.is_err(), "unknown metrics config key should fail");
    }

    #[test]
    fn metrics_endpoint_env_enables_metrics() -> TestResult {
        let config = temp_env::with_vars(
            single_mainnet_env("ZEEDER__METRICS__ENDPOINT_ADDR", "127.0.0.1:9999"),
            || load_settings(None),
        )?;

        assert_eq!(
            config
                .metrics
                .map(|metrics| metrics.endpoint_addr.to_string()),
            Some("127.0.0.1:9999".to_string())
        );
        Ok(())
    }

    #[test]
    fn health_endpoint_env_enables_health() -> TestResult {
        let config = temp_env::with_vars(
            single_mainnet_env("ZEEDER__HEALTH__ENDPOINT_ADDR", "127.0.0.1:8080"),
            || load_settings(None),
        )?;

        let health = config
            .health
            .ok_or_else(|| eyre!("health endpoint should be enabled"))?;
        assert_eq!(health.endpoint_addr.to_string(), "127.0.0.1:8080");
        assert_eq!(health.ready_threshold, 1, "default threshold applies");
        Ok(())
    }

    #[test]
    fn zero_rate_limit_is_rejected() {
        let config = temp_env::with_vars(
            single_mainnet_env("ZEEDER__RATE_LIMIT__QUERIES_PER_SECOND", "0"),
            || load_settings(None),
        );

        assert!(config.is_err(), "zero query rate should fail");
    }

    #[test]
    fn per_zone_ttl_from_env() -> TestResult {
        let config = temp_env::with_vars(
            [
                (
                    "ZEEDER__ZONES__TESTNET__DOMAIN",
                    Some("testnet.seeder.example.com"),
                ),
                (
                    "ZEEDER__ZONES__TESTNET__NAMESERVER",
                    Some("ns-testnet.seeder.example.com"),
                ),
                ("ZEEDER__ZONES__TESTNET__TTL", Some("300")),
            ],
            || load_settings(None),
        )?;
        assert_eq!(config.zones[&ZcashNetwork::Testnet].ttl, 300);
        Ok(())
    }
}
