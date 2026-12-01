# ADR 0001: Use zebra-network for Peer Discovery

## Status

Accepted

## Context

We need to crawl the Zcash network to discover and maintain a list of healthy peers.

## Decision

Use the `zebra-network` crate instead of implementing custom P2P networking.

## Rationale

- **Proven**: Battle-tested in Zebra full node
- **Avoids duplication**: Complex P2P logic already implemented
- **Protocol compatibility**: Follows Zcash protocol exactly
- **Maintenance**: Benefits from ongoing Zebra improvements
- **Reduced bugs**: Do not recreate peer discovery, connection management, or related P2P behavior

## Consequences

- Faster development
- Reduced bug surface
- Protocol compliance guaranteed
- Dependency on zebra-network versions
- Must track Zebra releases for updates

## Revision History

- 2026-06-26: One process runs an independent `zebra_network::init` per served network (see ADR 0005). Each crawler keeps its state behind the values `init` returns; the composition root holds one peer-set handle per network for the process lifetime. Peer cache files are network-keyed, so concurrent crawlers do not collide.
- 2026-12-01: On a custom Testnet, Zeeder adds candidates to a crawler's address book. It resolves the configured peer names every 30 seconds and applies each address through `AddressBook::extend` as a gossiped full-node change, the same change zebra-network's own crawl applies. zebra-network resolves initial peers only once and does not retry an initial peer whose first connection failed, and its public API offers no repeated resolution. zebra-network still owns dialing, retries, liveness, and bans. The public API cannot reset an address's age either. zebra-network stops dialing an address three days after it was last seen if its last dial failed, and it ignores a gossiped change for an address it has already dialed. So a name that resolves to such an address again does not revive it, and Zeeder can only log a warning until a restart. The upstream change that removes both limits is for zebra-network to resolve its initial peers again and keep retrying their current addresses whatever their age. Zeeder can then pass the names back to it.

## Alternatives Considered

- Custom P2P implementation: rejected because it is too complex and has high bug risk
- libp2p: rejected because it is incompatible with the Zcash protocol
