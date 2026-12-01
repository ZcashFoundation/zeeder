# ADR 0005: Multi-Network Serving Topology

## Status

Accepted

## Context

A Zcash DNS seeder operator typically serves more than one network. The earlier
CoreDNS-based seeder ran one process with a server block per network, so a single
deployment answered `mainnet.seeder.example.com` and `testnet.seeder.example.com`
on one IP and port 53.

An interim Zeeder design served exactly one network per process: a single
`crawler.network` and a single `dns.domain`. Serving both networks then required
two processes on two public IPs, a deployment regression against the CoreDNS
seeder for operators migrating an existing seed domain.

## Decision

One Zeeder process serves every configured network. Configuration is a map keyed
by network (`[zones.mainnet]`, `[zones.testnet]`), where each entry binds a
network to its authoritative DNS identity (`domain`, primary `nameserver`,
`additional_nameservers`, `ttl`). The process runs one independent
`zebra_network` crawler per network and answers all of their zones on a single
shared DNS listener.

A single `DnsRequestHandler` owns the set of zones and routes each query to the
zone whose domain contains the query name, returning REFUSED for names outside
every zone. The shared per-IP rate limiter runs before routing, so its silent
drop and amplification defense are unchanged. One `metrics` endpoint and one
health endpoint serve the whole process.

The zone keys are closed to mainnet and testnet. The testnet zone crawls public
Testnet by default, or a custom Testnet when it sets `testnet_parameters` and a
non-empty `initial_testnet_peers` list. zebra-network parses those parameters
with the same deserializer `zebrad` uses for `[network.testnet_parameters]`, so
Zeeder does not maintain its own schema for them. The zone derives its network
once, and the handshake, peer cache, protocol floor, and servability check all
use that network, as does the activation observer on a public network.
Per-network metrics (`zeeder_peers_servable`, `zeeder_peers_unservable`,
`zeeder_peers_known`, `zeeder_min_protocol_version`) carry a `network` label.

## Rationale

- This restores deployment parity with the CoreDNS seeder: one process, one IP,
  every network, which is the migration path operators expect.
- A network-keyed map makes per-network uniqueness structural and keeps every
  public zone field overridable by environment variable
  (`ZEEDER__ZONES__MAINNET__DOMAIN`),
  so the env-driven Docker workflow still configures multiple zones. Additional
  nameservers use a comma-separated environment value. The config crate cannot
  populate an array of tables from environment variables, so an array shape
  would have forced operators onto a TOML file.
- Extending the existing custom request handler to route a zone set is a thin
  generalization of the single-zone `zone_of` match already in place. Hickory's
  `Catalog` and `ZoneHandler` model a record store with AXFR, NXDOMAIN proofs,
  and DNSSEC, none of which a synthetic seeder needs, and offer no hook for the
  silent rate-limit drop, so adopting them would add surface without removing
  work.
- Running one crawler per network in one process is safe: each crawler keeps its
  state behind the values `zebra_network::init` returns, the peer cache files are
  network-keyed (`network/<name>.peers`), and the P2P listeners bind distinct
  default ports.

## Consequences

- A private test network can be crawled and served deterministically by pointing
  the testnet zone at its parameters and peers. It keeps no peer cache, and it
  never dials the public Testnet seeders. Its magic must differ from public
  Testnet's, so it cannot complete handshakes with public Testnet peers. It
  keeps the `testnet` metric label and P2P port `18233`.
- Custom Testnet parameters need a config file in practice: the environment
  source lowercases keys, and Zebra's activation-height names are
  case-sensitive. The config file path can be set with `ZEEDER_CONFIG` for
  environment-only deployments.
- A custom Testnet zone must take its parameters and its DNS names from a
  single source, which no other source may extend. This stops environment
  variables written for a public deployment from publishing a custom network's
  peers, including private addresses, under a public domain, even when they add
  a parameter of their own. Zeeder cannot judge whether a domain written in the
  custom Testnet file itself is public.

- A single deployment serves both networks on one public IP and port 53.
- Each zone serves a consistent NS RRset from every deployment. Its primary
  nameserver is also the SOA MNAME.
- The process holds roughly one crawler's worth of peer connections per network,
  so a two-network process needs about double the file descriptors and P2P
  bandwidth of a single-network process.
- One host now needs outbound P2P egress to both 8233 (mainnet) and 18233
  (testnet).
- Regtest cannot be served alongside testnet, because both use P2P port 18233. A
  third concurrent network is not supported.
- zebra-network's own internal metrics are only partly split by network. Since
  zebra-network 12 its peer-set and address-book gauges (`candidate_set.*`,
  `pool.num_ready`, `pool.num_unready`, `zcash.net.peers`) carry a `network`
  label; its counters, such as `zcash.net.in.bytes.total` and the `pool.*`
  load-shedding counters, still combine both crawlers. Per-network observability
  comes from the `zeeder_*` metrics, which all carry the `network` label.
  Splitting the remaining counters would require a per-instance recorder layer
  and is out of scope.

## Revision History

- 2026-11-30: The testnet zone can crawl a custom Testnet. Zeeder passes
  `testnet_parameters` and `initial_testnet_peers` through to zebra-network's
  own config parsing instead of defining a typed copy. A custom Testnet must use
  a network magic distinct from public Testnet's, list at least one `host:port`
  initial peer, and take its parameters and DNS names from a single
  configuration source, which no other source may extend. Validation derives
  each zone's crawler configuration once, and startup uses that value.
- 2026-12-01: A custom Testnet's crawler configuration has no initial peers and
  no peer cache. zebra-network still validates `initial_testnet_peers` while it
  parses the parameters, but Zeeder resolves the names itself, right after
  startup and every 30 seconds, and adds their addresses to the crawler's
  address book (see ADR 0001). zebra-network resolves initial peers only once
  and dials each initial or cached peer only once, so a node whose name did not
  resolve, or that was not listening, at startup was never crawled. One case
  still needs a restart. zebra-network stops dialing an address three days
  after it was last seen if its last dial failed. A name that later resolves to
  that address again does not change this, so a node that comes back on such an
  address is crawled only after a restart. Zeeder logs a warning for it.

## Alternatives Considered

- One process per network (the interim design): rejected because it breaks
  one-IP deployment parity with the CoreDNS seeder and forces two public IPs to
  serve two networks.
- Array-of-tables config (`[[zone]]`): rejected because the config crate's
  environment source cannot populate or override array entries, which would break
  the env-only deployment workflow.
- Hickory `Catalog` and `ZoneHandler`: rejected because their record-store data
  model does not fit a synthetic seeder and leaves no place for the silent
  rate-limit drop.
- A third zone key for custom networks: rejected because a custom Testnet uses
  Testnet's P2P port, so it cannot run beside public Testnet in one process.
- Embedding a whole zebra-network `[network]` table per zone: rejected because it
  would expose listener, connection, and cache settings that Zeeder fixes per
  network.
