//! Independent network-upgrade activation observation.
//!
//! The observer samples peers already proven live by zebra-network, performs a
//! direct isolated handshake with one peer per network group, and advances the
//! crawler's protocol floor only after a fixed quorum reports the compiled
//! activation safely buried for consecutive sweeps. Peer-reported heights are
//! not authenticated, so this raises the cost of a false decision but cannot
//! make one impossible under a group-supermajority Sybil or full eclipse.

use std::{
    collections::HashMap,
    io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use metrics::{counter, gauge};
use rand::{rng, seq::SliceRandom};
use tokio::{
    task::JoinHandle,
    task::JoinSet,
    time::{MissedTickBehavior, error::Elapsed},
};
use zebra_chain::{
    block::Height,
    common::atomic_write,
    parameters::{Network, NetworkUpgrade, constants::MAX_BLOCK_REORG_HEIGHT},
};
use zebra_network::{
    AddressBook, HandshakeError, PeerSocketAddr, Version,
    config::CacheDir,
    constants::{HANDSHAKE_TIMEOUT, MIN_PEER_RECONNECTION_DELAY},
    types::PeerServices,
};

use crate::{
    crawl::{chain_tip::SeederChainTip, servability::classify_peer},
    metrics::{
        ACTIVATION_CONFIRMED, ACTIVATION_PROBES_TOTAL, ACTIVATION_QUALIFYING_SWEEPS,
        ACTIVATION_READY_GROUPS, ACTIVATION_TOTAL_GROUPS, LABEL_NETWORK, LABEL_OUTCOME,
        MIN_PROTOCOL_VERSION,
    },
};

/// Minimum independent network groups required for an activation decision.
const MIN_NETWORK_GROUPS: usize = 12;

/// Maximum independent network groups probed concurrently in one sweep.
const MAX_NETWORK_GROUPS_PER_SWEEP: usize = 64;

/// Fixed supermajority required in each sweep.
const QUORUM_NUMERATOR: usize = 3;
const QUORUM_DENOMINATOR: usize = 4;

/// Number of consecutive qualifying sweeps required before confirmation.
const REQUIRED_QUALIFYING_SWEEPS: u8 = 3;

/// Allow both the TCP connection and version handshake to complete.
const OBSERVATION_TIMEOUT: Duration = HANDSHAKE_TIMEOUT.saturating_mul(2);

/// Minimum observer sweep interval.
///
/// Zebra peers refuse a second inbound connection from the same IPv4 address
/// or IPv6 /64 within the reconnection delay, and a refused probe counts as not
/// ready. Acceptance can also shift by up to the observation timeout.
const MIN_SWEEP_INTERVAL: Duration =
    MIN_PEER_RECONNECTION_DELAY.saturating_add(OBSERVATION_TIMEOUT);

/// The newest compiled activation and the evidence required to confirm it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActivationTarget {
    pub(crate) activation_height: Height,
    pub(crate) confirmation_height: Height,
    pub(crate) pre_activation_height: Height,
    pub(crate) required_version: Version,
}

/// Owns the activation task and aborts it when its network crawler stops.
#[derive(Debug)]
pub(crate) struct ActivationObserver(JoinHandle<()>);

impl Drop for ActivationObserver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl ActivationTarget {
    /// Build the observation target from Zebra's compiled activation table.
    pub(crate) fn latest(network: &Network) -> Self {
        let (_upgrade, activation_height) =
            NetworkUpgrade::current_with_activation_height(network, Height::MAX);
        let confirmation_height =
            Height(activation_height.0.saturating_add(MAX_BLOCK_REORG_HEIGHT));
        let pre_activation_height = activation_height.previous().unwrap_or(Height(0));
        let required_version = Version::min_remote_for_height(network, activation_height);

        Self {
            activation_height,
            confirmation_height,
            pre_activation_height,
            required_version,
        }
    }

    fn confirmation_record(self) -> String {
        format!(
            "activation_height={}\nconfirmation_height={}\nminimum_protocol_version={}\n",
            self.activation_height.0, self.confirmation_height.0, self.required_version.0
        )
    }

    fn matches_confirmation_record(self, record: &str) -> bool {
        record == self.confirmation_record()
    }
}

/// Return whether the crawler must observe this network's newest activation
/// before raising its floor. Only Mainnet and public Testnet do.
///
/// zebra-network requires its current protocol version on a custom Testnet from
/// the first upgrade after `BeforeOverwinter`, so there is no earlier floor to
/// keep while observing.
pub(crate) fn observes_activation(network: &Network) -> bool {
    !matches!(network, Network::Testnet(params) if !params.is_default_testnet() && !params.is_regtest())
}

/// Return the persisted confirmation path beside zebra-network's peer cache.
pub(crate) fn confirmation_path(cache_dir: &CacheDir, network: &Network) -> Option<PathBuf> {
    cache_dir.cache_dir().map(|cache_dir| {
        cache_dir
            .join("network")
            .join(format!("{}.activation", network.directory_name()))
    })
}

/// Return whether the persisted record confirms this exact compiled target.
pub(crate) async fn load_confirmation(path: Option<&Path>, target: ActivationTarget) -> bool {
    let Some(path) = path else {
        return false;
    };

    match tokio::fs::read_to_string(path).await {
        Ok(record) if target.matches_confirmation_record(&record) => true,
        Ok(_) => {
            tracing::warn!(
                path = %path.display(),
                "ignoring activation confirmation that does not match the compiled target"
            );
            false
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "failed to read activation confirmation; observing activation again"
            );
            false
        }
    }
}

/// Persist an explicit operator attestation for the exact compiled target.
///
/// All asserted values must match Zebra's compiled target. This prevents a
/// stale runbook command from confirming a different dependency-provided
/// activation, but the operator remains responsible for independently
/// verifying that the network has already activated.
pub(crate) async fn attest_confirmation(
    cache_dir: &CacheDir,
    network: &Network,
    activation_height: u32,
    confirmation_height: u32,
    minimum_protocol_version: u32,
) -> io::Result<PathBuf> {
    let target = ActivationTarget::latest(network);
    let asserted_record = format!(
        "activation_height={activation_height}\nconfirmation_height={confirmation_height}\nminimum_protocol_version={minimum_protocol_version}\n"
    );

    if !target.matches_confirmation_record(&asserted_record) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "attestation does not match compiled target: expected activation_height={}, confirmation_height={}, minimum_protocol_version={}",
                target.activation_height.0, target.confirmation_height.0, target.required_version.0
            ),
        ));
    }

    let path = confirmation_path(cache_dir, network).ok_or_else(|| {
        io::Error::other("zebra-network cache is disabled; no durable confirmation path")
    })?;
    persist_confirmation(Some(path.clone()), target).await?;
    Ok(path)
}

/// Spawn the independent activation observer for one network.
pub(crate) fn spawn(
    address_book: Arc<Mutex<AddressBook>>,
    zcash_network: Network,
    network_label: &'static str,
    user_agent: String,
    tip: SeederChainTip,
    target: ActivationTarget,
    confirmation_path: Option<PathBuf>,
) -> ActivationObserver {
    ActivationObserver(tokio::spawn(async move {
        publish_observation_metrics(network_label, SweepEvidence::default(), 0);

        let already_confirmed = tip.is_activation_confirmed();
        gauge!(ACTIVATION_CONFIRMED, LABEL_NETWORK => network_label)
            .set(f64::from(u8::from(already_confirmed)));
        if already_confirmed {
            return;
        }

        // Publish every outcome at zero, so `increase()` sees each one's first probe.
        for outcome in ProbeOutcome::ALL {
            counter!(
                ACTIVATION_PROBES_TOTAL,
                LABEL_NETWORK => network_label,
                LABEL_OUTCOME => outcome.label()
            )
            .increment(0);
        }

        let mut interval =
            tokio::time::interval(sweep_interval(&zcash_network, target.activation_height));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut gate = ActivationGate::default();

        loop {
            interval.tick().await;

            let sampled_peers = sample_network_groups(
                &address_book,
                &zcash_network,
                Version::min_remote_for_height(&zcash_network, target.pre_activation_height),
            );
            let evidence = observe_sweep(
                sampled_peers,
                zcash_network.clone(),
                user_agent.clone(),
                target,
                network_label,
            )
            .await;
            let confirmed = gate.observe(evidence);
            let qualifying_sweeps = gate.qualifying_sweeps();

            publish_observation_metrics(network_label, evidence, qualifying_sweeps);

            tracing::info!(
                network = network_label,
                total_groups = evidence.total_groups,
                ready_groups = evidence.ready_groups,
                qualifying_sweeps,
                required_groups = MIN_NETWORK_GROUPS,
                maximum_groups = MAX_NETWORK_GROUPS_PER_SWEEP,
                required_sweeps = REQUIRED_QUALIFYING_SWEEPS,
                quorum_numerator = QUORUM_NUMERATOR,
                quorum_denominator = QUORUM_DENOMINATOR,
                activation_height = target.activation_height.0,
                confirmation_height = target.confirmation_height.0,
                required_version = target.required_version.0,
                "activation observation sweep"
            );

            if !confirmed {
                continue;
            }

            if let Err(error) = persist_confirmation(confirmation_path.clone(), target).await {
                tracing::error!(
                    network = network_label,
                    %error,
                    "refusing to raise protocol floor without durable activation confirmation"
                );
                continue;
            }

            tip.confirm_activation();
            gauge!(MIN_PROTOCOL_VERSION, LABEL_NETWORK => network_label)
                .set(f64::from(target.required_version.0));
            gauge!(ACTIVATION_CONFIRMED, LABEL_NETWORK => network_label).set(1.0);
            tracing::info!(
                network = network_label,
                activation_height = target.activation_height.0,
                confirmation_height = target.confirmation_height.0,
                required_version = target.required_version.0,
                "activation confirmed; raised peer protocol-version floor"
            );
            break;
        }
    }))
}

/// One completed observer sweep, reduced to the values used by the gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SweepEvidence {
    total_groups: usize,
    ready_groups: usize,
}

fn sweep_interval(network: &Network, activation_height: Height) -> Duration {
    NetworkUpgrade::target_spacing_for_height(network, activation_height)
        .to_std()
        .unwrap_or(Duration::from_secs(75))
        .max(MIN_SWEEP_INTERVAL)
}

#[allow(
    clippy::cast_precision_loss,
    reason = "activation group counts are bounded at 64 and exactly representable as f64"
)]
fn publish_observation_metrics(
    network_label: &'static str,
    evidence: SweepEvidence,
    qualifying_sweeps: u8,
) {
    gauge!(ACTIVATION_TOTAL_GROUPS, LABEL_NETWORK => network_label)
        .set(evidence.total_groups as f64);
    gauge!(ACTIVATION_READY_GROUPS, LABEL_NETWORK => network_label)
        .set(evidence.ready_groups as f64);
    gauge!(ACTIVATION_QUALIFYING_SWEEPS, LABEL_NETWORK => network_label)
        .set(f64::from(qualifying_sweeps));
}

/// Fixed-quorum activation state machine.
#[derive(Debug, Default)]
struct ActivationGate {
    qualifying_sweeps: u8,
}

/// Stable fallback grouping that limits raw-IP Sybil weight.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum NetworkGroup {
    Ipv4([u8; 2]),
    Ipv6([u16; 2]),
}

fn network_group(ip: IpAddr) -> NetworkGroup {
    match ip {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            NetworkGroup::Ipv4([octets[0], octets[1]])
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            NetworkGroup::Ipv6([segments[0], segments[1]])
        }
    }
}

impl ActivationGate {
    /// Record one complete sweep and return whether activation is confirmed.
    fn observe(&mut self, evidence: SweepEvidence) -> bool {
        let has_enough_groups = evidence.total_groups >= MIN_NETWORK_GROUPS;
        let has_fixed_quorum = evidence.ready_groups.saturating_mul(QUORUM_DENOMINATOR)
            >= evidence.total_groups.saturating_mul(QUORUM_NUMERATOR);

        if !has_enough_groups || !has_fixed_quorum {
            self.qualifying_sweeps = 0;
            return false;
        }

        self.qualifying_sweeps = self.qualifying_sweeps.saturating_add(1);
        self.qualifying_sweeps >= REQUIRED_QUALIFYING_SWEEPS
    }

    fn qualifying_sweeps(&self) -> u8 {
        self.qualifying_sweeps
    }
}

fn sample_network_groups(
    address_book: &Mutex<AddressBook>,
    network: &Network,
    minimum_version: Version,
) -> Vec<PeerSocketAddr> {
    let candidates = {
        let book = match address_book.lock() {
            Ok(book) => book,
            Err(poisoned) => {
                tracing::error!("address book mutex poisoned during activation sampling");
                poisoned.into_inner()
            }
        };
        let now = Utc::now();

        book.peers()
            .filter(|meta| classify_peer(&book, meta, now, network, minimum_version).is_ok())
            .map(|meta| meta.addr())
            .collect::<Vec<_>>()
    };

    sample_network_group_candidates(candidates)
}

/// Choose one random peer per group, then uniformly bound the group sample.
fn sample_network_group_candidates(mut candidates: Vec<PeerSocketAddr>) -> Vec<PeerSocketAddr> {
    candidates.shuffle(&mut rng());

    let mut representative_by_group = HashMap::new();
    for addr in candidates {
        representative_by_group
            .entry(network_group(addr.ip()))
            .or_insert(addr);
    }

    let mut sampled_peers = representative_by_group.into_values().collect::<Vec<_>>();
    sampled_peers.shuffle(&mut rng());
    sampled_peers.truncate(MAX_NETWORK_GROUPS_PER_SWEEP);
    sampled_peers
}

async fn observe_sweep(
    sampled_peers: Vec<PeerSocketAddr>,
    network: Network,
    user_agent: String,
    target: ActivationTarget,
    network_label: &'static str,
) -> SweepEvidence {
    let total_groups = sampled_peers.len();
    let mut probes = JoinSet::new();

    for addr in sampled_peers {
        let network = network.clone();
        let user_agent = user_agent.clone();
        probes.spawn(async move { observe_peer(network, addr, user_agent, target).await });
    }

    let mut ready_groups = 0;
    while let Some(joined) = probes.join_next().await {
        // A join error is our own task panicking or being cancelled, not the
        // peer refusing us, so it gets its own outcome instead of skewing
        // `handshake_failed`. It still counts as not ready.
        let outcome = joined.unwrap_or_else(|error| {
            tracing::error!(network = network_label, %error, "activation probe task failed");
            ProbeOutcome::ProbeTaskFailed
        });
        counter!(
            ACTIVATION_PROBES_TOTAL,
            LABEL_NETWORK => network_label,
            LABEL_OUTCOME => outcome.label()
        )
        .increment(1);
        if outcome == ProbeOutcome::Ready {
            ready_groups += 1;
        }
    }

    SweepEvidence {
        total_groups,
        ready_groups,
    }
}

/// Why one sampled peer did or did not count towards the quorum.
///
/// Only [`ProbeOutcome::Ready`] counts. The others are exported per network so
/// a stalled observer shows why it is stalled: connections nobody accepts,
/// peers that accept and then hang up, handshakes that never answer, or peers
/// that answer but are behind, outdated, or not full nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeOutcome {
    /// The peer meets every condition and counts towards the quorum.
    Ready,
    /// The TCP connection failed, for example because nothing listens there.
    ConnectFailed,
    /// The peer accepted the connection, then closed or reset it during the
    /// handshake, as Zebra does when its inbound slots are full or it accepted
    /// another connection from the same address too recently.
    HandshakeClosed,
    /// The peer did not complete the connection or answer the handshake in time.
    HandshakeTimeout,
    /// The handshake failed for another protocol reason.
    HandshakeFailed,
    /// The peer reported a start height below the confirmation height.
    BelowConfirmationHeight,
    /// The peer's protocol version is below the target, including versions
    /// zebra-network rejects as obsolete during the handshake.
    OutdatedVersion,
    /// The peer does not advertise `NODE_NETWORK`.
    NotFullNode,
    /// The probe task itself panicked or was cancelled; not a peer result.
    ProbeTaskFailed,
}

impl ProbeOutcome {
    /// Every outcome, in the order the metric documentation lists them.
    const ALL: [Self; 9] = [
        Self::Ready,
        Self::ConnectFailed,
        Self::HandshakeClosed,
        Self::HandshakeTimeout,
        Self::HandshakeFailed,
        Self::BelowConfirmationHeight,
        Self::OutdatedVersion,
        Self::NotFullNode,
        Self::ProbeTaskFailed,
    ];

    /// Stable `outcome` metric label.
    fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::ConnectFailed => "connect_failed",
            Self::HandshakeClosed => "handshake_closed",
            Self::HandshakeTimeout => "handshake_timeout",
            Self::HandshakeFailed => "handshake_failed",
            Self::BelowConfirmationHeight => "below_confirmation_height",
            Self::OutdatedVersion => "outdated_version",
            Self::NotFullNode => "not_full_node",
            Self::ProbeTaskFailed => "probe_task_failed",
        }
    }

    /// Classify a handshake that returned an error.
    ///
    /// zebra-network bounds the version exchange with its own
    /// `HANDSHAKE_TIMEOUT` and returns the elapsed timer as the error, so a
    /// peer that accepts the connection but never answers arrives here rather
    /// than at the outer [`OBSERVATION_TIMEOUT`].
    fn of_handshake_error(error: &(dyn std::error::Error + Send + Sync + 'static)) -> Self {
        if error.is::<Elapsed>() {
            return Self::HandshakeTimeout;
        }
        if let Some(error) = error.downcast_ref::<HandshakeError>() {
            return match error {
                HandshakeError::Timeout => Self::HandshakeTimeout,
                HandshakeError::ConnectionClosed | HandshakeError::Io(_) => Self::HandshakeClosed,
                HandshakeError::ObsoleteVersion(_) => Self::OutdatedVersion,
                HandshakeError::UnexpectedMessage(_)
                | HandshakeError::RemoteNonceReuse
                | HandshakeError::LocalDuplicateNonce
                | HandshakeError::Serialization(_)
                | HandshakeError::MissingRequiredServices { .. } => Self::HandshakeFailed,
            };
        }
        if error.is::<io::Error>() {
            Self::ConnectFailed
        } else {
            Self::HandshakeFailed
        }
    }

    /// Classify a completed handshake, reporting the first unmet condition.
    fn of_handshake(
        start_height: Height,
        version: Version,
        services: PeerServices,
        target: ActivationTarget,
    ) -> Self {
        if start_height < target.confirmation_height {
            Self::BelowConfirmationHeight
        } else if version < target.required_version {
            Self::OutdatedVersion
        } else if !services.contains(PeerServices::NODE_NETWORK) {
            Self::NotFullNode
        } else {
            Self::Ready
        }
    }
}

async fn observe_peer(
    network: Network,
    addr: PeerSocketAddr,
    user_agent: String,
    target: ActivationTarget,
) -> ProbeOutcome {
    let handshake = zebra_network::connect_isolated_tcp_direct(&network, addr, user_agent);
    let client = match tokio::time::timeout(OBSERVATION_TIMEOUT, handshake).await {
        Err(_elapsed) => return ProbeOutcome::HandshakeTimeout,
        Ok(Err(error)) => return ProbeOutcome::of_handshake_error(&*error),
        Ok(Ok(client)) => client,
    };
    let remote = &client.connection_info.remote;

    ProbeOutcome::of_handshake(remote.start_height, remote.version, remote.services, target)
}

async fn persist_confirmation(path: Option<PathBuf>, target: ActivationTarget) -> io::Result<()> {
    let path = path.ok_or_else(|| {
        io::Error::other("zebra-network cache is disabled; no durable confirmation path")
    })?;
    let record = target.confirmation_record();

    tokio::task::spawn_blocking(move || {
        atomic_write(path, record.as_bytes())?
            .map(|_| ())
            .map_err(|error| error.error)
    })
    .await
    .map_err(|error| io::Error::other(format!("activation persistence task failed: {error}")))?
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        error::Error,
        net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    };

    use super::*;
    use zebra_chain::{block::Height, parameters::Network};
    use zebra_network::{BoxError, Version, config::CacheDir};

    #[test]
    fn half_ready_never_confirms() {
        let mut gate = ActivationGate::default();

        for _ in 0..10 {
            assert!(!gate.observe(SweepEvidence {
                total_groups: 12,
                ready_groups: 6,
            }));
        }
    }

    #[test]
    fn fixed_quorum_confirms_on_the_third_consecutive_sweep() {
        let mut gate = ActivationGate::default();
        let quorum = SweepEvidence {
            total_groups: 12,
            ready_groups: 9,
        };

        assert!(!gate.observe(quorum));
        assert!(!gate.observe(quorum));
        assert!(gate.observe(quorum));
    }

    #[test]
    fn non_qualifying_sweep_resets_confirmation_progress() {
        let mut gate = ActivationGate::default();
        let quorum = SweepEvidence {
            total_groups: 12,
            ready_groups: 9,
        };

        assert!(!gate.observe(quorum));
        assert!(!gate.observe(quorum));
        assert!(!gate.observe(SweepEvidence {
            total_groups: 12,
            ready_groups: 8,
        }));
        assert!(!gate.observe(quorum));
        assert!(!gate.observe(quorum));
        assert!(gate.observe(quorum));
    }

    #[test]
    fn quorum_below_the_diversity_floor_never_confirms() {
        let mut gate = ActivationGate::default();
        let small_quorum = SweepEvidence {
            total_groups: 8,
            ready_groups: 8,
        };

        for _ in 0..10 {
            assert!(!gate.observe(small_quorum));
        }
    }

    #[test]
    fn network_groups_use_ipv4_16_and_ipv6_32_prefixes() {
        assert_eq!(
            network_group(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))),
            network_group(IpAddr::V4(Ipv4Addr::new(1, 2, 200, 201)))
        );
        assert_ne!(
            network_group(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))),
            network_group(IpAddr::V4(Ipv4Addr::new(1, 3, 3, 4)))
        );
        assert_eq!(
            network_group(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 3, 4, 5, 6))),
            network_group(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 9, 8, 7, 6, 5, 4)))
        );
        assert_ne!(
            network_group(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 3, 4, 5, 6))),
            network_group(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb9, 1, 2, 3, 4, 5, 6)))
        );
    }

    #[test]
    fn sampling_caps_unique_network_groups() {
        let candidates = (1..=80)
            .flat_map(|group| {
                [1, 2].map(|host| {
                    PeerSocketAddr::from(SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::new(group, 1, host, 1)),
                        8233,
                    ))
                })
            })
            .collect();

        let sampled = sample_network_group_candidates(candidates);
        let sampled_groups = sampled
            .iter()
            .map(|addr| network_group(addr.ip()))
            .collect::<HashSet<_>>();

        assert_eq!(sampled.len(), MAX_NETWORK_GROUPS_PER_SWEEP);
        assert_eq!(sampled_groups.len(), sampled.len());
    }

    #[test]
    fn latest_mainnet_target_requires_reorg_safe_nu8_depth() {
        let target = ActivationTarget::latest(&Network::Mainnet);

        assert_eq!(target.activation_height, Height(3_685_000));
        assert_eq!(target.confirmation_height, Height(3_686_000));
        assert_eq!(target.required_version, Version(170_210));
        assert_eq!(target.pre_activation_height, Height(3_684_999));
    }

    #[test]
    fn latest_testnet_target_requires_reorg_safe_nu8_depth() {
        let target = ActivationTarget::latest(&Network::new_default_testnet());

        assert_eq!(target.activation_height, Height(4_726_000));
        assert_eq!(target.confirmation_height, Height(4_727_000));
        assert_eq!(target.required_version, Version(170_200));
        assert_eq!(target.pre_activation_height, Height(4_725_999));
    }

    #[test]
    fn probe_outcome_reports_the_first_unmet_condition() {
        let target = ActivationTarget::latest(&Network::Mainnet);
        let tall = target.confirmation_height;
        let short = target.pre_activation_height;
        let current = target.required_version;
        let old = Version(target.required_version.0 - 10);
        let full = PeerServices::NODE_NETWORK;
        let partial = PeerServices::empty();

        let cases = [
            (tall, current, full, ProbeOutcome::Ready),
            (
                Height(tall.0 - 1),
                current,
                full,
                ProbeOutcome::BelowConfirmationHeight,
            ),
            (short, old, partial, ProbeOutcome::BelowConfirmationHeight),
            (tall, old, partial, ProbeOutcome::OutdatedVersion),
            (tall, current, partial, ProbeOutcome::NotFullNode),
        ];
        for (height, version, services, expected) in cases {
            assert_eq!(
                ProbeOutcome::of_handshake(height, version, services, target),
                expected,
                "height={height:?} version={version:?} services={services:?}"
            );
        }
    }

    #[test]
    fn probe_outcome_classifies_handshake_errors() {
        let cases: [(BoxError, ProbeOutcome); 8] = [
            (
                io::Error::from(io::ErrorKind::ConnectionRefused).into(),
                ProbeOutcome::ConnectFailed,
            ),
            (
                HandshakeError::ConnectionClosed.into(),
                ProbeOutcome::HandshakeClosed,
            ),
            (
                HandshakeError::Io(io::ErrorKind::ConnectionReset.into()).into(),
                ProbeOutcome::HandshakeClosed,
            ),
            (
                HandshakeError::Timeout.into(),
                ProbeOutcome::HandshakeTimeout,
            ),
            (
                HandshakeError::ObsoleteVersion(Version(170_100)).into(),
                ProbeOutcome::OutdatedVersion,
            ),
            (
                HandshakeError::RemoteNonceReuse.into(),
                ProbeOutcome::HandshakeFailed,
            ),
            (
                HandshakeError::LocalDuplicateNonce.into(),
                ProbeOutcome::HandshakeFailed,
            ),
            ("unrecognized error".into(), ProbeOutcome::HandshakeFailed),
        ];
        for (error, expected) in cases {
            assert_eq!(
                ProbeOutcome::of_handshake_error(&*error),
                expected,
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn probe_reports_a_closed_port_as_connect_failed() -> Result<(), Box<dyn Error>> {
        let addr = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;

        assert_eq!(probe_local(addr).await, ProbeOutcome::ConnectFailed);

        Ok(())
    }

    #[tokio::test]
    async fn probe_reports_a_peer_that_hangs_up_as_handshake_closed() -> Result<(), Box<dyn Error>>
    {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move { while listener.accept().await.is_ok() {} });

        assert_eq!(probe_local(addr).await, ProbeOutcome::HandshakeClosed);

        Ok(())
    }

    #[tokio::test]
    async fn probe_reports_a_silent_peer_as_handshake_timeout() -> Result<(), Box<dyn Error>> {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                // Hold the connection open without ever answering.
                tokio::spawn(async move {
                    std::future::pending::<()>().await;
                    drop(stream);
                });
            }
        });

        assert_eq!(probe_local(addr).await, ProbeOutcome::HandshakeTimeout);

        Ok(())
    }

    async fn probe_local(addr: SocketAddr) -> ProbeOutcome {
        observe_peer(
            Network::Mainnet,
            PeerSocketAddr::from(addr),
            "zeeder-test".to_owned(),
            ActivationTarget::latest(&Network::Mainnet),
        )
        .await
    }

    #[test]
    fn probe_outcome_labels_are_distinct() {
        let labels = ProbeOutcome::ALL.map(ProbeOutcome::label);

        assert_eq!(labels.iter().collect::<HashSet<_>>().len(), labels.len());
    }

    #[test]
    fn operations_docs_list_every_probe_outcome() {
        let operations_docs = include_str!("../../docs/operations.md");
        let outcomes = format!(
            "`{LABEL_OUTCOME}={}`",
            ProbeOutcome::ALL.map(ProbeOutcome::label).join("\\|")
        );

        assert!(
            operations_docs.contains(&outcomes),
            "docs/operations.md should list {outcomes}"
        );
    }

    #[test]
    fn sweep_interval_respects_the_peer_reconnection_delay() {
        for network in [Network::Mainnet, Network::new_default_testnet()] {
            let target = ActivationTarget::latest(&network);

            assert_eq!(
                sweep_interval(&network, target.activation_height),
                Duration::from_secs(125)
            );
        }
    }

    #[test]
    fn nu7_testnet_confirmation_record_no_longer_matches() {
        let record = "activation_height=4465026\nconfirmation_height=4466026\nminimum_protocol_version=170180\n";

        assert!(
            !ActivationTarget::latest(&Network::new_default_testnet())
                .matches_confirmation_record(record)
        );
    }

    #[test]
    fn public_networks_keep_their_released_activation_record_names() {
        let cache_dir = CacheDir::custom_path("/cache/zebra");

        assert_eq!(
            confirmation_path(&cache_dir, &Network::Mainnet),
            Some(PathBuf::from("/cache/zebra/network/mainnet.activation")),
        );
        assert_eq!(
            confirmation_path(&cache_dir, &Network::new_default_testnet()),
            Some(PathBuf::from("/cache/zebra/network/testnet.activation")),
        );
    }

    #[test]
    fn nu6_3_mainnet_confirmation_record_no_longer_matches() {
        let record = "activation_height=3428143\nconfirmation_height=3429143\nminimum_protocol_version=170160\n";

        assert!(!ActivationTarget::latest(&Network::Mainnet).matches_confirmation_record(record));
    }

    #[test]
    fn persisted_confirmation_must_match_the_compiled_target_exactly() {
        let target = ActivationTarget::latest(&Network::Mainnet);
        assert!(target.matches_confirmation_record(
            "activation_height=3685000\nconfirmation_height=3686000\nminimum_protocol_version=170210\n"
        ));
        assert!(!target.matches_confirmation_record(
            "activation_height=3685000\nconfirmation_height=3686000\nminimum_protocol_version=170200\n"
        ));
    }

    #[tokio::test]
    async fn nu8_restart_ignores_mainnet_nu7_and_preserves_testnet_nu8()
    -> Result<(), Box<dyn Error>> {
        let cache_root = std::env::temp_dir().join(format!(
            "zeeder-nu8-restart-{}-{}",
            std::process::id(),
            Utc::now().timestamp_micros()
        ));
        let records = cache_root.join("network");
        std::fs::create_dir_all(&records)?;
        std::fs::write(
            records.join("mainnet.activation"),
            "activation_height=3543405\nconfirmation_height=3544405\nminimum_protocol_version=170190\n",
        )?;
        std::fs::write(
            records.join("testnet.activation"),
            "activation_height=4726000\nconfirmation_height=4727000\nminimum_protocol_version=170200\n",
        )?;
        let config = |network| zebra_network::Config {
            network,
            cache_dir: CacheDir::custom_path(&cache_root),
            ..zebra_network::Config::default()
        };
        let mainnet = config(Network::Mainnet);
        let testnet = config(Network::new_default_testnet());
        let before = crate::seeder::crawler_floor(&mainnet).await;
        assert!(!before.tip.is_activation_confirmed());
        assert_eq!(before.min_protocol_version, Version(170_190));

        attest_confirmation(
            &mainnet.cache_dir,
            &mainnet.network,
            3_685_000,
            3_686_000,
            170_210,
        )
        .await?;
        for (config, floor) in [(&mainnet, Version(170_210)), (&testnet, Version(170_200))] {
            let after = crate::seeder::crawler_floor(config).await;
            assert!(after.tip.is_activation_confirmed());
            assert_eq!(after.min_protocol_version, floor);
        }
        std::fs::remove_dir_all(cache_root)?;
        Ok(())
    }

    #[tokio::test]
    async fn durable_confirmation_round_trips() -> Result<(), Box<dyn Error>> {
        let target = ActivationTarget::latest(&Network::Mainnet);
        let path = std::env::temp_dir().join(format!(
            "zeeder-activation-{}-{}.record",
            std::process::id(),
            Utc::now().timestamp_micros()
        ));

        persist_confirmation(Some(path.clone()), target).await?;
        assert!(load_confirmation(Some(&path), target).await);
        std::fs::remove_file(path)?;

        Ok(())
    }

    #[tokio::test]
    async fn operator_attestation_rejects_a_mismatched_compiled_target() {
        let cache_dir = CacheDir::custom_path(std::env::temp_dir());

        for (activation, confirmation, version) in [
            (4_465_026, 4_466_026, 170_180),
            (4_726_000, 4_727_000, 170_180),
            (4_726_000, 4_726_999, 170_200),
            (4_725_999, 4_727_000, 170_200),
        ] {
            let result = attest_confirmation(
                &cache_dir,
                &Network::new_default_testnet(),
                activation,
                confirmation,
                version,
            )
            .await;

            assert!(matches!(
                result,
                Err(error) if error.kind() == io::ErrorKind::InvalidInput
            ));
        }
    }

    #[tokio::test]
    async fn operator_attestation_persists_the_exact_compiled_target() -> Result<(), Box<dyn Error>>
    {
        let target = ActivationTarget::latest(&Network::new_default_testnet());
        let cache_root = std::env::temp_dir().join(format!(
            "zeeder-attestation-{}-{}",
            std::process::id(),
            Utc::now().timestamp_micros()
        ));
        let cache_dir = CacheDir::custom_path(&cache_root);

        let path = attest_confirmation(
            &cache_dir,
            &Network::new_default_testnet(),
            target.activation_height.0,
            target.confirmation_height.0,
            target.required_version.0,
        )
        .await?;

        assert!(load_confirmation(Some(&path), target).await);
        std::fs::remove_dir_all(cache_root)?;

        Ok(())
    }
}
