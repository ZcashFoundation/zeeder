//! Process composition: one zebra-network crawler per configured network, all
//! served as DNS zones on a single shared listener.

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use color_eyre::eyre::{Context, Result, eyre};
use hickory_server::server::Server;
use metrics::gauge;
use tokio::net::{TcpListener, UdpSocket};
use zebra_chain::{chain_tip::ChainTip, parameters::Network};
use zebra_network::Version;

use crate::{
    build_info,
    config::{LoadedConfig, ZcashNetwork, ZoneConfig},
    crawl::{
        activation::{self, ActivationTarget},
        address_cache,
        chain_tip::SeederChainTip,
        initial_peers,
    },
    dns::{
        rate_limiter::RateLimiter,
        request_handler::{DnsRequestHandler, SeedZone},
    },
    health,
    metrics::{BUILD_INFO, LABEL_GIT_SHA, LABEL_NETWORK, LABEL_VERSION, MIN_PROTOCOL_VERSION},
};

struct DnsSockets {
    udp_socket: UdpSocket,
    tcp_listener: TcpListener,
}

/// Run the seeder until the DNS server exits or the process receives a shutdown signal.
pub(crate) async fn run(config: LoadedConfig) -> Result<()> {
    let LoadedConfig {
        settings: config,
        mut network_configs,
    } = config;
    let dns_sockets = bind_dns_sockets(config.dns.listen_addr).await?;

    let user_agent = build_info::user_agent();
    tracing::info!("User-Agent: {user_agent}");

    let mut seed_zones = Vec::with_capacity(config.zones.len());
    let mut crawler_guards = Vec::with_capacity(config.zones.len());

    for (network, zone) in &config.zones {
        let network_config = network_configs
            .remove(network)
            .ok_or_else(|| eyre!("validation derives a network config for every zone"))?;
        let (seed_zone, crawler_guard) =
            spawn_network_crawler(*network, zone, network_config, user_agent.clone()).await?;
        seed_zones.push(seed_zone);
        crawler_guards.push(crawler_guard);
    }

    let rate_limiter = config
        .rate_limit
        .as_ref()
        .map(RateLimiter::new)
        .transpose()?;

    if let Some(health_config) = &config.health {
        health::spawn(
            health_config.endpoint_addr,
            health_config.ready_threshold,
            seed_zones.iter().map(SeedZone::readiness).collect(),
        )
        .await?;
    }

    tracing::info!("Initializing DNS server on {}", config.dns.listen_addr);

    let request_handler = DnsRequestHandler::new(seed_zones, rate_limiter);
    let mut server = Server::new(request_handler);

    server.register_socket(dns_sockets.udp_socket);
    server.register_listener(dns_sockets.tcp_listener, Duration::from_secs(5), 32);

    tracing::info!("Seeder running. Press Ctrl+C or send SIGTERM to exit.");

    tokio::select! {
        biased;

        signal = shutdown_signal() => {
            let signal = signal?;
            tracing::info!(%signal, "received shutdown signal, cleaning up");
            tracing::info!("Cleanup complete");
        }
        dns_outcome = server.block_until_done() => {
            dns_outcome.wrap_err("DNS server crashed")?;
            tracing::info!("DNS server stopped, shutting down...");
        }
    }

    // Dropping each crawler guard aborts that network's crawl tasks.
    drop(crawler_guards);

    Ok(())
}

/// Start one network's crawler and wire its servable-peer cache to a seed zone.
///
/// Returns the seed zone the DNS handler serves and an opaque guard the caller
/// must keep alive; dropping the guard stops this network's crawl.
async fn spawn_network_crawler(
    network: ZcashNetwork,
    zone: &ZoneConfig,
    network_config: zebra_network::Config,
    user_agent: String,
) -> Result<(SeedZone, impl Send + 'static)> {
    let network_label = network.label();
    let CrawlerFloor {
        network: zcash_network,
        activation_target,
        confirmation_path,
        tip,
        min_protocol_version,
    } = crawler_floor(&network_config).await;

    tracing::info!(
        network = network_label,
        "Initializing zebra-network crawler"
    );

    // Dummy inbound service that rejects everything.
    let inbound_service = tower::service_fn(|_req: zebra_network::Request| async move {
        Ok::<zebra_network::Response, Box<dyn std::error::Error + Send + Sync + 'static>>(
            zebra_network::Response::Nil,
        )
    });

    tracing::info!(
        network = network_label,
        %min_protocol_version,
        activation_confirmed = tip.is_activation_confirmed(),
        "enforcing observed peer protocol-version floor"
    );
    gauge!(MIN_PROTOCOL_VERSION, LABEL_NETWORK => network_label)
        .set(f64::from(min_protocol_version.0));
    gauge!(
        BUILD_INFO,
        LABEL_VERSION => build_info::VERSION,
        LABEL_GIT_SHA => build_info::git_sha_label(),
        LABEL_NETWORK => network_label,
    )
    .set(1.0);

    let (peer_set, address_book, misbehavior_sender, _block_advertiser) = zebra_network::init(
        network_config,
        inbound_service,
        tip.clone(),
        user_agent.clone(),
    )
    .await;

    // Only a custom Testnet zone lists initial peers, and its zebra-network
    // config has none, so this task is what brings them to the crawler.
    let initial_peer_resolver = (!zone.initial_testnet_peers.is_empty()).then(|| {
        initial_peers::spawn(
            address_book.clone(),
            zone.initial_testnet_peers.clone(),
            network_label,
        )
    });
    let servable_peers = address_cache::spawn(
        address_book.clone(),
        zcash_network.clone(),
        network_label,
        tip.clone(),
        activation_target.required_version,
    );
    let activation_observer = activation::spawn(
        address_book,
        zcash_network,
        network_label,
        user_agent,
        tip,
        activation_target,
        confirmation_path,
    );

    let seed_zone = SeedZone::new(
        network,
        &zone.domain,
        &zone.nameserver,
        &zone.additional_nameservers,
        zone.ttl,
        servable_peers,
    )?;

    // Dropping this guard aborts the crawler, the activation observer, and the
    // initial peer resolver; `misbehavior_sender` also keeps zebra-network's
    // batch task alive.
    let crawler_guard = (
        peer_set,
        misbehavior_sender,
        activation_observer,
        initial_peer_resolver,
    );

    Ok((seed_zone, crawler_guard))
}

/// The network a crawler serves and the protocol floor it starts with.
pub(crate) struct CrawlerFloor {
    pub(crate) network: Network,
    pub(crate) activation_target: ActivationTarget,
    pub(crate) confirmation_path: Option<PathBuf>,
    pub(crate) tip: SeederChainTip,
    pub(crate) min_protocol_version: Version,
}

/// Derive a crawler's starting floor from its validated network config.
pub(crate) async fn crawler_floor(network_config: &zebra_network::Config) -> CrawlerFloor {
    let network = network_config.network.clone();
    let activation_target = ActivationTarget::latest(&network);
    let observed = activation::observes_activation(&network);
    let confirmation_path = observed
        .then(|| activation::confirmation_path(&network_config.cache_dir, &network))
        .flatten();
    let activation_confirmed = !observed
        || activation::load_confirmation(confirmation_path.as_deref(), activation_target).await;

    // Keep the previous upgrade's floor until independent observations confirm
    // that the compiled activation is safely buried, or load that exact
    // confirmation from the local cache after a restart. A custom Testnet
    // starts at the target's floor.
    let tip = SeederChainTip::new(activation_target, activation_confirmed);
    let min_protocol_version = Version::min_remote_for_height(&network, tip.best_tip_height());

    CrawlerFloor {
        network,
        activation_target,
        confirmation_path,
        tip,
        min_protocol_version,
    }
}

async fn bind_dns_sockets(listen_addr: SocketAddr) -> Result<DnsSockets> {
    let udp_socket = UdpSocket::bind(listen_addr)
        .await
        .wrap_err_with(|| dns_bind_error("UDP socket", listen_addr))?;
    let tcp_listener = TcpListener::bind(listen_addr)
        .await
        .wrap_err_with(|| dns_bind_error("TCP listener", listen_addr))?;

    tracing::info!("DNS sockets bound on {listen_addr}");

    Ok(DnsSockets {
        udp_socket,
        tcp_listener,
    })
}

fn dns_bind_error(socket_kind: &str, listen_addr: SocketAddr) -> String {
    let privileged_port_hint = if listen_addr.port() < 1024 {
        " This is a privileged port; run with permission to bind it or forward traffic to a high port."
    } else {
        ""
    };

    format!("failed to bind DNS {socket_kind} on {listen_addr}.{privileged_port_hint}")
}

#[cfg(unix)]
async fn shutdown_signal() -> Result<&'static str> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigterm =
        signal(SignalKind::terminate()).wrap_err("failed to install SIGTERM handler")?;

    tokio::select! {
        biased;

        _ = sigterm.recv() => Ok("SIGTERM"),
        signal_result = tokio::signal::ctrl_c() => {
            signal_result.wrap_err("failed to listen for Ctrl+C")?;
            Ok("SIGINT")
        }
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() -> Result<&'static str> {
    tokio::signal::ctrl_c()
        .await
        .wrap_err("failed to listen for Ctrl+C")?;
    Ok("SIGINT")
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use super::*;
    use crate::config;

    /// A custom Testnet crawler dials its configured peer, which reaches it
    /// only through Zeeder's initial peer resolver: its zebra-network config
    /// lists no initial peers.
    ///
    /// The crawler starts from Zeeder's own configuration, with only its
    /// listener and crawl interval changed for the test. A local listener plays
    /// the node.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_custom_testnet_crawler_dials_its_configured_peer() -> Result<()> {
        let node = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let LoadedConfig {
            settings,
            mut network_configs,
        } = config::tests::load_custom_testnet(
            "seeder-dials-configured-peer",
            &[node.local_addr()?.to_string()],
        )?;
        let mut network_config = network_configs
            .remove(&ZcashNetwork::Testnet)
            .ok_or_else(|| eyre!("validation derives a network config for every zone"))?;
        network_config.listen_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        network_config.crawl_new_peer_interval = Duration::from_secs(1);

        let (_seed_zone, _crawler_guard) = tokio::time::timeout(
            Duration::from_secs(10),
            spawn_network_crawler(
                ZcashNetwork::Testnet,
                &settings.zones[&ZcashNetwork::Testnet],
                network_config,
                "/zeeder-test/".to_owned(),
            ),
        )
        .await??;

        let (_connection, dialer) =
            tokio::time::timeout(Duration::from_secs(10), node.accept()).await??;
        assert!(dialer.ip().is_loopback());
        Ok(())
    }

    #[test]
    fn dns_bind_error_includes_configured_address() {
        let error = dns_bind_error(
            "UDP socket",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19056),
        );

        assert!(error.contains("127.0.0.1:19056"));
        assert!(
            !error.contains("privileged port"),
            "high-port bind errors should not mention privileged ports"
        );
    }

    #[test]
    fn privileged_dns_bind_error_includes_hint() {
        let error = dns_bind_error(
            "UDP socket",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 53),
        );

        assert!(error.contains("0.0.0.0:53"));
        assert!(
            error.contains("privileged port"),
            "port-53 bind errors should include an operator hint"
        );
    }
}
