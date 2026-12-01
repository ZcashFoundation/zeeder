# Architecture

## Overview

zeeder is a DNS seeder for Zcash that crawls the network and serves DNS records pointing to healthy peers. One process serves a zone per network (mainnet, testnet), running an independent crawler for each and answering all of their zones on one DNS listener.

```mermaid
graph TD
    A[DNS Client] -->|UDP Query| B[Hickory DNS Server]
    B --> C[Rate Limiter]
    C -->|Check IP| D{Allow?}
    D -->|No| F[Drop Packet]
    D -->|Yes| E[DnsRequestHandler]
    E -->|Route by zone_of| Z{Matching zone?}
    Z -->|None| R[REFUSED]
    Z -->|mainnet| G1[Mainnet Servable Peer Cache]
    Z -->|testnet| G2[Testnet Servable Peer Cache]
    G1 -->|watch channel| H1[Mainnet Crawler]
    G2 -->|watch channel| H2[Testnet Crawler]
    H1 --> K[Zcash Mainnet]
    H2 --> K2[Zcash Testnet]
    E --> L[Return A/AAAA Records]
```

### Core Components

- **zebra-network**: Handles Zcash P2P networking and peer discovery
- **Hickory DNS**: DNS server framework via `hickory-server` and `hickory-proto`
- **Rate Limiter**: Per-IP rate limiting using governor crate
- **Servable Peer Cache**: Lock-free cache of servable peers, updated every 5 seconds
- **Address Book**: Thread-safe peer storage managed by zebra-network
- **Activation Observer**: Diverse, sustained peer-height observation that advances each network's protocol floor
- **Initial Peer Resolver**: Resolves a custom Testnet's configured peers every 30 seconds and adds their addresses to its address book
- **Metrics**: Prometheus metrics via metrics-exporter-prometheus

## Data Flow

### Startup Sequence

1. Load configuration (defaults, optional TOML file, then environment overrides); fail if no zone is configured
2. Initialize metrics endpoint (if enabled)
3. Bind the shared DNS UDP and TCP sockets, failing before P2P startup if the configured address is unavailable
4. For each configured network: load an exact persisted activation record if one exists, start the chain tip at either the previous or confirmed floor (always the confirmed floor for a custom Testnet), initialize zebra-network, and spawn the address-cache updater and activation observer, plus the initial peer resolver for a custom Testnet
5. Create the shared rate limiter (if enabled)
6. Start the health endpoint (if enabled), reporting per-zone readiness
7. Register the pre-bound sockets and start the DNS server with the routed zone set
8. Run until the DNS server exits, SIGINT is received, or SIGTERM is received

### DNS Query Handling

```mermaid
sequenceDiagram
    Client->>DNS Server: DNS query
    DNS Server->>Rate Limiter: Check IP limit
    alt Rate limit OK
        Rate Limiter->>DnsRequestHandler: Process query
        DnsRequestHandler->>DnsRequestHandler: Route to matching zone by name
        alt Exact seed name, A/AAAA with peers
            DnsRequestHandler->>Servable Peer Cache: Read matched zone's cached peers
            Note over DnsRequestHandler,Servable Peer Cache: Lock-free read via watch channel
            Servable Peer Cache-->>DnsRequestHandler: IPv4 or IPv6 peer list
            DnsRequestHandler-->>DNS Server: A/AAAA records
            DNS Server-->>Client: Response (up to 25 IPs)
        else Exact seed name, A/AAAA without peers
            DnsRequestHandler-->>DNS Server: NODATA + SOA
            DNS Server-->>Client: Empty NOERROR with SOA
        else Exact seed name, SOA/NS
            DnsRequestHandler-->>DNS Server: Zone metadata record
            DNS Server-->>Client: SOA or NS
        else In-zone non-apex or unsupported type
            DnsRequestHandler-->>DNS Server: NODATA + SOA
            DNS Server-->>Client: Empty NOERROR with SOA
        else Outside every zone
            DnsRequestHandler-->>DNS Server: REFUSED
            DNS Server-->>Client: REFUSED
        end
    else Rate limited
        Rate Limiter-->>DNS Server: Drop
        Note over Client,DNS Server: No response (silent drop)
    end
```

**Steps:**
1. Client sends DNS query
2. Rate limiter checks if IP is within limits
3. If rate-limited: packet dropped silently (no amplification)
4. If allowed: route the query to the zone whose domain contains the query name
5. For an exact zone-domain A/AAAA query, read that zone's cached addresses (lock-free via watch channel)
6. Return pre-filtered and shuffled peers, or NODATA plus SOA if that address family has no servable peers
7. Return the primary nameserver in SOA and the complete configured nameserver
   set in NS answers
8. Return NODATA plus SOA for unsupported exact-name queries or deeper in-zone labels
9. Return REFUSED for names outside every configured zone

### Address Cache Updates

```mermaid
sequenceDiagram
    participant CacheUpdater
    participant AddressBook
    participant AddressCache
    participant Metrics
    
    loop Every 5 seconds
        CacheUpdater->>AddressBook: Lock & read peers
        AddressBook-->>CacheUpdater: All peers
        CacheUpdater->>CacheUpdater: Classify (recently-live, current-version, full node, routable, default port, outbound, clean)
        CacheUpdater->>CacheUpdater: Separate IPv4/IPv6
        CacheUpdater->>CacheUpdater: Shuffle & take 25 each
        CacheUpdater->>AddressCache: Update via watch channel
        Note over AddressCache: DNS queries read from here
    end
```

**How it works:**
- Background task updates cache every 5 seconds
- Cache contains pre-filtered IPv4 and IPv6 lists, shuffled within compiled-target and fallback version tiers
- Each refresh reads the current observed protocol floor, so a floor change removes stale negotiated versions
- Each address-family response prefers compiled-target peers and uses previous-floor peers only as fallback
- DNS queries read from cache without locking (via tokio `watch` channel)
- Eliminates lock contention during high query load

### Observed Activation

The activation observer separates a compiled upgrade target from proof that the network has reached it. Each sweep uniformly selects at most 64 IPv4 `/16` or IPv6 `/32` groups from the crawler's own address book, chooses 1 recently live peer per selected group, and performs isolated handshakes that use zebra-network's no-chain-tip fallback floor (170150, NU6.2, for both networks), which is at or below the previous upgrade's floor, while sampling admits peers at the pre-activation floor. At least 75% of 12 or more sampled groups must report the target version and a height beyond the activation plus maximum reorganization depth for 3 consecutive sweeps. Sweeps are spaced by the target block spacing at activation or Zebra's peer reconnection delay plus the probe timeout (125 seconds), whichever is longer, because Zebra peers refuse a repeat inbound connection from one IPv4 address or IPv6 `/64` within 119 seconds.

After the final qualifying sweep, the observer persists the exact decision and advances `SeederChainTip`. zebra-network's `MinimumPeerVersion` reads `best_tip_height()` while handshaking and polling its peer set, and the 5-second servable-peer refresh independently applies the same new minimum to cached handshakes. [ADR 0007](adr/0007-observed-network-upgrade-activation.md) defines the trust model, thresholds, and failure behavior.

### Custom Testnet Peer Resolution

zebra-network resolves its initial peers once, at startup, and dials each initial or cached peer once. It never retries one whose first connection failed. A custom Testnet has no public seeders to recover from that, so its crawler gets no initial peers and no peer cache. Instead, the initial peer resolver looks up every `initial_testnet_peers` entry right after `zebra_network::init` returns and then every 30 seconds. It adds each address to the address book as a gossiped full-node candidate, last seen when it was first resolved. zebra-network then dials, retries, and expires those addresses by its usual rules, and the servable-peer cache serves them only after a successful handshake.

The resolver cannot revive an address that zebra-network has stopped retrying. That happens three days after the address was last seen, if its last dial failed. zebra-network ignores a gossiped change for an address it has already dialed and offers no way to reset one, so only a restart dials such an address again. The resolver logs a warning for each one a configured name resolves to.

### Crawler Status and Metrics

```mermaid
sequenceDiagram
    participant CacheUpdater
    participant AddressBook
    participant Metrics
    
    loop Every 5 seconds
        CacheUpdater->>AddressBook: Lock & classify peers
        AddressBook-->>CacheUpdater: Peer metadata
        CacheUpdater->>Metrics: Update peer gauges
        Note over CacheUpdater: Logs crawler status every 10 minutes
    end
```

**How it works:**
- zebra-network continuously discovers and manages peers
- The address cache updater publishes peer count gauges from the same classification pass that refreshes DNS answers
- The updater logs crawler status every 10 minutes without taking an extra address-book lock

## Components Deep Dive

### zebra-network Integration

**What:** Zcash P2P networking library from the Zebra project

**Responsibilities:**
- Peer discovery via DNS seeds and peer exchange
- Connection management
- Protocol message handling
- Address book maintenance

**Our usage:**
- Initialize one independent crawler per configured network, each with a dummy inbound service (reject all)
- Pass each crawler an observed `SeederChainTip`, so on Mainnet and public Testnet the handshake stays at the previous floor until the activation observer confirms the compiled target; a custom Testnet's tip starts at that target
- Read each network's Address Book for its servable peers
- On a custom Testnet, add the addresses of the configured peer names to the Address Book as gossiped candidates, instead of passing the names to zebra-network
- Probe 1 recently live peer per network group only while a compiled activation remains unconfirmed
- Hold one peer-set handle per network for the process lifetime (dropping it stops that network's crawl)
- Never send blockchain data (we're not a full node)

---

### Hickory DNS Server

**What:** Async DNS server framework (formerly trust-dns)

**Responsibilities:**
- DNS protocol handling (UDP/TCP)
- Query parsing
- Response building

**Our usage:**
- Implement `RequestHandler` trait via a single `DnsRequestHandler` that owns every zone
- Route each query to the zone whose domain contains the query name, reading that zone's servable-peer feed
- Handle A, AAAA, SOA, and NS queries at each zone's exact seed name
- Use the primary nameserver as the SOA MNAME and include every configured nameserver in NS answers
- Return NODATA plus SOA for empty A/AAAA families, unsupported exact-name queries, and deeper in-zone labels
- Return REFUSED for names outside every zone

---

### Rate Limiter

**What:** Per-IP rate limiting to prevent DDoS amplification

**Implementation:**
- `governor` crate with token bucket algorithm
- `DashMap` for concurrent IP tracking
- Each IP gets isolated rate limiter instance

**Configuration:**
- Default: 10 queries/second per IP
- Burst: 20 queries (2x rate)
- Configurable via `rate_limit` config section

**Behavior:**
- Rate-limited requests: dropped silently (no response)
- Metric: `zeeder_dns_rate_limited_total`

---

### Address Cache

**What:** Lock-free cache providing pre-filtered peer addresses for DNS responses

**Problem Solved:**
- Original design locked the address book mutex on every DNS query
- Under high query load, this caused lock contention
- Queries backed up waiting for the mutex

**Solution:**
- Background task updates cache every 5 seconds
- Uses `tokio::sync::watch` channel for lock-free reads
- DNS queries read from cache without any locking

**Behavior:**
- Cache refresh takes one address-book lock every 5 seconds.
- Each refresh classifies peers, separates IPv4 and IPv6 addresses, shuffles each family, and caps each answer set at 25.
- DNS handlers read the current snapshot through a watch channel without taking the address-book lock.

**Trade-offs:**
- ✅ Zero lock contention during DNS queries
- ✅ Predictable low-latency responses
- ⚠️ Peer list may be up to 5 seconds stale (acceptable for DNS seeding)

---

### Address Book & Mutex Handling

**Mutex Strategy:**
- Each network's Address Book is protected by its own `std::sync::Mutex`
- Locked briefly by that network's cache updater (every 5 seconds), its activation observer while sampling, and, on a custom Testnet, its initial peer resolver (every 30 seconds)
- DNS queries never lock the mutex directly

**Poisoning Recovery:**
- If thread panics while holding lock, mutex becomes "poisoned"
- We recover by calling `poisoned.into_inner()`
- Log error + increment metric
- Continue serving (availability over strict correctness)

**Peer Servability (done in cache updater, see `crawl::servability`):**

A peer is *servable* only if it is:
- Recently live: zebra-network handshaked it within the liveness window
- Current version: its recorded negotiated version meets the current observed floor
- A full node: advertises the `NODE_NETWORK` service (zebra's handshake enforces the version floor but not services, so the seeder gates on it)
- Routable (no loopback, unspecified, multicast)
- On the network default port (usually 8233)
- Not recorded from an inbound connection
- Clean: not in a peer group zebra-network has banned

The inbound and misbehavior gates mirror zebra-network's own GetAddr advertisement policy. zebra-network bans a whole peer group — one IPv4 address, or one IPv6 `/64` — for 24 hours, removes every address in that group from the address book in the same update, and refuses to re-add them while the ban lasts. Scores do not accumulate below the ban threshold, so a peer is either banned or clean. The seeder asks the address book rather than the entry, which keeps the gate correct even if a banned group's address were ever present.

Servable peers are then separated by address family (IPv4/IPv6), shuffled, and capped at 25.

---

### Configuration System

**Override priority:**
1. Environment variables (`ZEEDER__*`)
2. TOML config file
3. Hardcoded defaults

**Implementation:**
- `config` crate for loading
- `serde` for deserialization
- Optional `.env` loading via `dotenvy`; a present malformed `.env` fails startup
- Validation runs on the resolved config before `print-config` or DNS startup proceeds
- Zone validation requires unique, out-of-zone primary and additional nameservers

---

### Metrics

Prometheus metrics are exposed on the configured metrics endpoint. Architecture-level metrics are grouped around peer servability, DNS traffic, rate limiting, mutex poisoning, protocol-version floor, and build identity. Per-network metrics carry a `network` label. The canonical metric reference, labels, and alert guidance live in [Operations](operations.md#metrics).

---

### Health Endpoint

**What:** A minimal HTTP endpoint for orchestrator liveness and readiness probes, served only when `health.endpoint_addr` is configured.

**Behavior:**
- `GET /health` returns `200` while the process runs (liveness).
- `GET /ready` returns `200` only when every zone has at least `health.ready_threshold` servable peers, otherwise `503` with a per-zone breakdown (readiness).

It reads each zone's servable-peer feed directly, so readiness reflects live crawl state. The contract is a plain status code, so it is a small hand-rolled HTTP/1.1 responder rather than a web framework.

## Architecture Decision Records

- [ADR 0001: Use zebra-network for Peer Discovery](adr/0001-zebra-network.md)
- [ADR 0002: Use Hickory DNS for DNS Server](adr/0002-hickory-dns.md)
- [ADR 0003: Implement Per-IP Rate Limiting](adr/0003-rate-limiting.md)
- [ADR 0004: Peer Servability and Protocol-Version Floor](adr/0004-peer-servability.md)
- [ADR 0005: Multi-Network Serving Topology](adr/0005-multi-network-topology.md)
- [ADR 0006: Image Identity and Fleet Delivery](adr/0006-image-identity-and-fleet-delivery.md)
- [ADR 0007: Observed Network-Upgrade Activation](adr/0007-observed-network-upgrade-activation.md)

## Design Principles

1. **Security First**: Rate limiting and domain validation prevent abuse
2. **Availability**: Mutex poisoning recovery ensures continued operation
3. **Performance**: Concurrent data structures, early limiting, minimal allocations
4. **Observability**: Comprehensive metrics for monitoring
5. **Simplicity**: Leverage proven libraries (zebra-network, Hickory DNS)
6. **Configurability**: All key parameters are configurable
