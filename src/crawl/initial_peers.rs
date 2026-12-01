//! Repeated resolution of a custom Testnet's configured peers.
//!
//! zebra-network resolves its initial peers once, at startup. It never looks a
//! name up again, and it never retries an initial peer whose first connection
//! failed. A custom Testnet has no public seeders to fall back on, so Zeeder
//! gives zebra-network no initial peers on a custom Testnet and resolves the
//! configured names itself: right after startup, then every
//! [`RESOLVE_INTERVAL`].
//!
//! Each resolved address enters the address book the way a gossiped address
//! does: as a full-node candidate, last seen when Zeeder first resolved it.
//! zebra-network still decides when to dial it, how long to retry it, whether
//! it is live, and whether it is banned.
//!
//! zebra-network stops dialing an address whose last dial failed and that it
//! last saw more than three days ago, and its public API cannot reset that
//! age. Resolving a name to such an address again does not revive it, so
//! Zeeder warns that only a restart dials it again.

use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use chrono::{DateTime, Utc};
use metrics::counter;
use tokio::{
    task::{JoinHandle, JoinSet},
    time::MissedTickBehavior,
};
use zebra_chain::serialization::DateTime32;
use zebra_network::{
    AddressBook,
    constants::DNS_LOOKUP_TIMEOUT,
    types::{MetaAddr, PeerServices},
};

use crate::metrics::{LABEL_NETWORK, MUTEX_POISONING_TOTAL};

/// How often the configured peers are resolved again.
const RESOLVE_INTERVAL: Duration = Duration::from_secs(30);

/// Owns the resolver task and aborts it when its network crawler stops.
#[derive(Debug)]
pub(crate) struct InitialPeerResolver(JoinHandle<()>);

impl Drop for InitialPeerResolver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The outcome of a configured peer's most recent lookup.
#[derive(Debug, PartialEq, Eq)]
enum Lookup {
    Failed,
    Resolved(BTreeSet<SocketAddr>),
}

/// Spawn the task that resolves `peers` now and every [`RESOLVE_INTERVAL`],
/// and adds every address it finds to `address_book`.
pub(crate) fn spawn(
    address_book: Arc<Mutex<AddressBook>>,
    peers: Vec<String>,
    network_label: &'static str,
) -> InitialPeerResolver {
    spawn_with(address_book, peers, network_label, lookup, RESOLVE_INTERVAL)
}

/// [`spawn`], with the resolver and interval supplied by the caller.
fn spawn_with<R, F>(
    address_book: Arc<Mutex<AddressBook>>,
    peers: Vec<String>,
    network_label: &'static str,
    resolve: R,
    interval: Duration,
) -> InitialPeerResolver
where
    R: Fn(String) -> F + Send + 'static,
    F: Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'static,
{
    InitialPeerResolver(tokio::spawn(async move {
        let mut last_lookups = HashMap::new();
        let mut last_abandoned = BTreeSet::new();
        let mut interval = tokio::time::interval(interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            interval.tick().await;

            let mut lookups = JoinSet::new();
            for peer in &peers {
                let lookup = resolve(peer.clone());
                let peer = peer.clone();
                lookups.spawn(async move { (peer, lookup.await) });
            }

            let mut resolved = BTreeSet::new();
            while let Some(joined) = lookups.join_next().await {
                match joined {
                    Ok((peer, found)) => resolved.extend(record_lookup(
                        &mut last_lookups,
                        network_label,
                        peer,
                        found,
                    )),
                    Err(error) => tracing::warn!(
                        network = network_label,
                        %error,
                        "custom Testnet peer lookup did not finish"
                    ),
                }
            }

            if !resolved.is_empty() {
                let abandoned = {
                    let mut book = lock(&address_book, network_label);
                    add_resolved_peers(&mut book, resolved.iter().copied(), DateTime32::now());
                    abandoned_addresses(&mut book, &resolved, Utc::now())
                };
                for addr in abandoned.difference(&last_abandoned) {
                    tracing::warn!(
                        network = network_label,
                        %addr,
                        "custom Testnet peer address is no longer dialed, restart Zeeder to dial it again"
                    );
                }
                last_abandoned = abandoned;
            }
        }
    }))
}

/// Resolve one `host:port` entry with the system resolver and the timeout
/// zebra-network uses for its own initial peers.
async fn lookup(peer: String) -> io::Result<Vec<SocketAddr>> {
    let addrs = tokio::time::timeout(DNS_LOOKUP_TIMEOUT, tokio::net::lookup_host(peer)).await??;
    Ok(addrs.collect())
}

/// Log a lookup, at info level when its outcome differs from the peer's
/// previous lookup, remember it, and return the addresses it found.
fn record_lookup(
    last_lookups: &mut HashMap<String, Lookup>,
    network_label: &'static str,
    peer: String,
    found: io::Result<Vec<SocketAddr>>,
) -> BTreeSet<SocketAddr> {
    let found = found.and_then(|addrs| {
        let addrs: BTreeSet<SocketAddr> = addrs.into_iter().collect();
        if addrs.is_empty() {
            Err(io::Error::new(io::ErrorKind::NotFound, "no addresses"))
        } else {
            Ok(addrs)
        }
    });
    let lookup = found
        .as_ref()
        .map_or(Lookup::Failed, |addrs| Lookup::Resolved(addrs.clone()));
    let changed = last_lookups.get(&peer) != Some(&lookup);

    match &found {
        Ok(addrs) if changed => tracing::info!(
            network = network_label,
            %peer,
            ?addrs,
            "resolved custom Testnet peer"
        ),
        Ok(_) => {}
        Err(error) if changed => tracing::info!(
            network = network_label,
            %peer,
            %error,
            "custom Testnet peer does not resolve, retrying"
        ),
        Err(error) => tracing::debug!(
            network = network_label,
            %peer,
            %error,
            "custom Testnet peer still does not resolve"
        ),
    }

    last_lookups.insert(peer, lookup);
    found.unwrap_or_default()
}

/// Add `addrs` to `book` as full-node candidates last seen at `now`.
///
/// zebra-network applies these changes as it applies gossiped addresses: it
/// adds an address it does not know and fills in missing fields of one it has
/// never dialed, but ignores the change for an address it has dialed or
/// banned. An address that was dialed but never answered therefore keeps the
/// last-seen time from when it was first added, which bounds how long
/// zebra-network retries it.
fn add_resolved_peers(
    book: &mut AddressBook,
    addrs: impl IntoIterator<Item = SocketAddr>,
    now: DateTime32,
) {
    book.extend(addrs.into_iter().filter_map(|addr| {
        MetaAddr::new_gossiped_meta_addr(addr.into(), PeerServices::NODE_NETWORK, now)
            .new_gossiped_change()
    }));
}

/// Return the addresses in `addrs` that zebra-network will not dial again.
///
/// zebra-network stops dialing an address whose last dial failed once it was
/// last seen more than three days before `now`. Only a successful connection
/// would refresh that time, and zebra-network never dials the address to make
/// one.
fn abandoned_addresses(
    book: &mut AddressBook,
    addrs: &BTreeSet<SocketAddr>,
    now: DateTime<Utc>,
) -> BTreeSet<SocketAddr> {
    addrs
        .iter()
        .copied()
        .filter(|addr| {
            book.get((*addr).into())
                .is_some_and(|entry| !entry.is_probably_reachable(now))
        })
        .collect()
}

fn lock<'book>(
    address_book: &'book Mutex<AddressBook>,
    network_label: &'static str,
) -> MutexGuard<'book, AddressBook> {
    address_book.lock().unwrap_or_else(|poisoned| {
        tracing::error!(
            network = network_label,
            "address book mutex poisoned while adding custom Testnet peers, recovering"
        );
        counter!(MUTEX_POISONING_TOTAL, LABEL_NETWORK => network_label).increment(1);
        poisoned.into_inner()
    })
}

#[cfg(test)]
mod tests {
    use std::{
        error::Error,
        net::{IpAddr, Ipv4Addr},
        sync::atomic::{AtomicUsize, Ordering},
        time::Instant,
    };

    use chrono::TimeDelta;
    use tracing::Span;
    use zebra_chain::{parameters::Network, serialization::Duration32};
    use zebra_network::{
        PeerAddrState, PeerSocketAddr,
        constants::{
            CURRENT_NETWORK_PROTOCOL_VERSION, MAX_PEER_MISBEHAVIOR_SCORE, MAX_RECENT_PEER_AGE,
            MIN_PEER_RECONNECTION_DELAY,
        },
    };

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    const PEER_NAME: &str = "zebra-0.zebra.test:18233";

    fn node(host: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, host)), 18233)
    }

    /// An address book configured as Zeeder configures its crawlers.
    fn testnet_book() -> AddressBook {
        let network = Network::new_default_testnet();
        AddressBook::new(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), network.default_port()),
            &network,
            1,
            Span::none(),
        )
    }

    /// Record a dial that failed, as zebra-network's crawler does.
    fn fail_dial(book: &mut AddressBook, addr: SocketAddr) {
        book.update(MetaAddr::new_reconnect(addr.into()));
        book.update(MetaAddr::new_errored(addr.into(), None));
    }

    /// Whether zebra-network's crawler would dial `addr` once `delay` has passed.
    fn is_dialable_after(
        book: &AddressBook,
        addr: SocketAddr,
        delay: Duration,
    ) -> TestResult<bool> {
        let addr = PeerSocketAddr::from(addr);
        Ok(book
            .reconnection_peers(
                Instant::now() + delay,
                Utc::now() + TimeDelta::from_std(delay)?,
            )
            .any(|peer| peer.addr() == addr))
    }

    /// The fields zebra-network uses to decide whether to dial an address:
    /// its state, last-seen time, last attempt, and last failure.
    type DialState = (
        PeerAddrState,
        Option<DateTime32>,
        Option<Instant>,
        Option<Instant>,
    );

    fn dial_state(book: &mut AddressBook, addr: SocketAddr) -> Option<DialState> {
        book.get(addr.into()).map(|entry| {
            (
                entry.last_connection_state(),
                entry.last_seen(),
                entry.last_attempt(),
                entry.last_failure(),
            )
        })
    }

    /// A resolver that fails its first lookup, then returns each later
    /// `answers` entry in turn, repeating the last one.
    fn scripted_resolver(
        answers: Vec<Vec<SocketAddr>>,
    ) -> impl Fn(String) -> std::future::Ready<io::Result<Vec<SocketAddr>>> + Send + 'static {
        let lookups = AtomicUsize::new(0);
        move |_peer: String| {
            let lookup = lookups.fetch_add(1, Ordering::SeqCst);
            std::future::ready(if lookup == 0 {
                Err(io::Error::new(io::ErrorKind::NotFound, "no address yet"))
            } else {
                Ok(answers
                    .get(lookup - 1)
                    .or_else(|| answers.last())
                    .cloned()
                    .unwrap_or_default())
            })
        }
    }

    /// Wait until every address in `addrs` is in `address_book`.
    async fn wait_for_addresses(
        address_book: &Mutex<AddressBook>,
        addrs: &[SocketAddr],
    ) -> TestResult {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let found = {
                    let mut book = address_book
                        .lock()
                        .map_err(|_| "address book mutex poisoned")?;
                    addrs.iter().all(|addr| book.get((*addr).into()).is_some())
                };
                if found {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?
    }

    #[test]
    fn a_resolved_address_becomes_a_crawler_candidate() -> TestResult {
        let mut book = testnet_book();

        add_resolved_peers(&mut book, [node(1)], DateTime32::now());

        let entry = book
            .get(node(1).into())
            .ok_or("the resolved address is in the address book")?;
        assert_eq!(
            entry.last_connection_state(),
            PeerAddrState::NeverAttemptedGossiped
        );
        assert_eq!(entry.services(), Some(PeerServices::NODE_NETWORK));
        assert!(entry.last_seen().is_some());
        assert!(is_dialable_after(&book, node(1), Duration::ZERO)?);
        Ok(())
    }

    /// zebra-network retries a resolved address after a failed dial, but not an
    /// initial peer.
    ///
    /// Zeeder depends on both rules: zebra-network retries a gossiped address
    /// while its last-seen time is recent, and dials an initial peer only once.
    /// A dependency update that changes either rule fails this test.
    #[test]
    fn a_resolved_address_is_retried_after_a_failed_dial_unlike_an_initial_peer() -> TestResult {
        let mut book = testnet_book();
        add_resolved_peers(&mut book, [node(1)], DateTime32::now());
        book.update(MetaAddr::new_initial_peer(node(2).into()));
        fail_dial(&mut book, node(1));
        fail_dial(&mut book, node(2));

        let retry_delay = MIN_PEER_RECONNECTION_DELAY + Duration::from_secs(1);
        assert!(
            !is_dialable_after(&book, node(1), Duration::ZERO)?,
            "zebra-network waits before dialing a failed address again"
        );
        assert!(
            is_dialable_after(&book, node(1), retry_delay)?,
            "a resolved address is retried after the reconnection delay"
        );
        assert!(
            !is_dialable_after(&book, node(2), retry_delay)?,
            "an initial peer is never retried after its first dial fails"
        );
        assert!(
            !is_dialable_after(&book, node(1), MAX_RECENT_PEER_AGE.to_std() + retry_delay)?,
            "retries stop once the address was last seen three days ago"
        );
        Ok(())
    }

    #[test]
    fn resolving_again_keeps_dialed_and_banned_addresses_as_they_are() {
        let mut book = testnet_book();
        let first_resolved = DateTime32::now().saturating_sub(Duration32::from_hours(1));
        add_resolved_peers(&mut book, [node(1), node(2)], first_resolved);
        fail_dial(&mut book, node(1));
        book.update(MetaAddr::new_connected(
            node(2).into(),
            &PeerServices::NODE_NETWORK,
            false,
            "/zeeder-test/".to_owned(),
            CURRENT_NETWORK_PROTOCOL_VERSION,
        ));
        book.update(MetaAddr::new_misbehavior(
            node(3).into(),
            MAX_PEER_MISBEHAVIOR_SCORE,
            "test ban",
        ));
        let failed = dial_state(&mut book, node(1));
        let responded = dial_state(&mut book, node(2));
        assert_eq!(failed.map(|(state, ..)| state), Some(PeerAddrState::Failed));
        assert_eq!(
            responded.map(|(state, ..)| state),
            Some(PeerAddrState::Responded)
        );

        add_resolved_peers(&mut book, [node(1), node(2), node(3)], DateTime32::now());

        assert_eq!(dial_state(&mut book, node(1)), failed);
        assert_eq!(
            failed.and_then(|(_, last_seen, ..)| last_seen),
            Some(first_resolved),
            "a failed address keeps the time it was first resolved"
        );
        assert_eq!(dial_state(&mut book, node(2)), responded);
        assert!(
            book.get(node(3).into()).is_none(),
            "a banned address is not added again"
        );
    }

    /// The first lookup fails and later lookups return `node(1)`, then
    /// `node(2)`, so both reach the address book only if the resolver keeps
    /// resolving the name.
    #[tokio::test]
    async fn the_resolver_retries_a_name_and_follows_its_new_addresses() -> TestResult {
        let address_book = Arc::new(Mutex::new(testnet_book()));

        let _resolver = spawn_with(
            Arc::clone(&address_book),
            vec![PEER_NAME.to_owned()],
            "testnet",
            scripted_resolver(vec![vec![node(1)], vec![node(2)]]),
            Duration::from_millis(10),
        );

        wait_for_addresses(&address_book, &[node(1), node(2)]).await
    }

    /// zebra-network stops dialing an address three days after it was last
    /// seen if its last dial failed, even when a name resolves to it again.
    /// Zeeder cannot reset that, so it reports the address instead.
    #[test]
    fn an_address_zebra_network_stopped_dialing_is_reported() -> TestResult {
        let mut book = testnet_book();
        let long_ago = DateTime32::now()
            .saturating_sub(MAX_RECENT_PEER_AGE.saturating_add(Duration32::from_hours(1)));
        add_resolved_peers(&mut book, [node(1), node(2)], long_ago);
        fail_dial(&mut book, node(1));
        add_resolved_peers(&mut book, [node(1), node(2), node(3)], DateTime32::now());

        let retry_delay = MIN_PEER_RECONNECTION_DELAY + Duration::from_secs(1);
        assert!(
            !is_dialable_after(&book, node(1), retry_delay)?,
            "resolving the name again does not make zebra-network dial it"
        );
        assert!(
            is_dialable_after(&book, node(2), Duration::ZERO)?,
            "an old address that was never dialed is still dialed"
        );
        assert_eq!(
            abandoned_addresses(
                &mut book,
                &BTreeSet::from([node(1), node(2), node(3)]),
                Utc::now()
            ),
            BTreeSet::from([node(1)])
        );
        Ok(())
    }

    #[test]
    fn a_lookup_returns_distinct_addresses_and_an_empty_answer_fails() {
        let mut last_lookups = HashMap::new();
        let mut record =
            |found| record_lookup(&mut last_lookups, "testnet", PEER_NAME.to_owned(), found);

        assert!(record(Ok(Vec::new())).is_empty());
        assert_eq!(
            record(Ok(vec![node(1), node(1)])),
            BTreeSet::from([node(1)])
        );
        assert!(record(Err(io::ErrorKind::NotFound.into())).is_empty());
        assert_eq!(last_lookups.get(PEER_NAME), Some(&Lookup::Failed));
    }
}
