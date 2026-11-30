# ADR 0007: Observed Network-Upgrade Activation

## Status

Accepted

## Context

zebra-network derives its minimum peer protocol version from the `ChainTip` that Zeeder supplies. Zeeder has no local chain state because it is a crawler, not a validating node, so a dependency bump cannot tell it whether the network has reached a compiled activation height. Raising the synthetic tip during deployment would reject nodes that are still valid before activation, while relying on one remote procedure call endpoint would make an otherwise independent seeder depend on one node.

Peers already report their start height and protocol version during the Zcash handshake. Those claims are unauthenticated, but Zeeder can combine them with its own address book, recent-handshake filter, and network diversity to make a conservative activation decision without adding a trusted endpoint.

## Decision

Each crawler starts its `SeederChainTip` immediately below the newest compiled activation height. It raises the tip to that activation height only after an independent observer confirms all of these conditions:

- The observer uniformly samples at most 64 available IPv4 `/16` or IPv6 `/32` network groups, then chooses 1 recently live, outbound, full node from each selected group.
- At least 12 network groups participate in a completed sweep.
- At least 75% of the sampled groups report a start height at or above the activation height plus 1,000 blocks, negotiate the new protocol version, and advertise `NODE_NETWORK`.
- The threshold holds for 3 consecutive sweeps, separated by the target block spacing at activation or Zebra's peer reconnection delay plus the probe timeout (125 seconds), whichever is longer. Zebra peers refuse a repeat inbound connection from one IPv4 address or IPv6 `/64` within 119 seconds, and a refused probe counts as not ready. A timeout, failed handshake, or nonqualifying response remains in the denominator and counts as not ready.

The observer uses isolated Zcash handshakes that apply zebra-network's no-chain-tip fallback floor (170150, NU6.2, for both networks). That floor is at or below the previous upgrade's floor, so the observer measures both old-version and new-version nodes, while sampling admits peers at the pre-activation floor. It does not use the maximum height, an average height, a decaying threshold, an external application programming interface (API), or a designated node.

Before raising the floor, Zeeder atomically persists an exact record of the activation height, confirmation height, and required protocol version beside zebra-network's peer cache. A restart accepts only a record that exactly matches the compiled target. If the cache is disabled or the record cannot be written, the observer leaves the previous floor in place.

Admission and serving order remain separate decisions. Until the observer confirms activation, peers at the previous protocol floor remain admissible, but each DNS address-family response is filled from peers at the compiled target version first. Previous-version peers are shuffled separately and used only to fill remaining response capacity.

A custom Testnet is the exception. zebra-network requires its own current protocol version on a custom Testnet from the network's first upgrade after `BeforeOverwinter`, so there is no earlier valid floor to keep while observing. The crawler starts a custom Testnet's tip at the newest activation height, which enforces that version from startup. It runs no observation sweeps, reads and writes no activation record, and cannot be attested.

## Rationale

Network-group voting limits the weight of many addresses from one prefix, while uniform selection prevents prefixes containing more addresses from gaining extra sampling weight. The 64-group cap bounds concurrent handshakes and prevents an attacker-influenced address book from expanding the quorum denominator. The minimum group count prevents a small, internally consistent view from deciding activation, and a fixed 75% threshold requires a supermajority without allowing a stalled minority to block the transition indefinitely. Requiring 3 spaced sweeps rejects brief height spikes and transient partitions. The probe timeout is added to Zebra's reconnection delay because a peer may accept a probe up to that long after a sweep starts.

The 1,000-block delay reuses Zebra's local `MAX_BLOCK_REORG_HEIGHT` defense-in-depth policy; it is not a consensus finality guarantee. The delay is counted in blocks, so its duration follows the target spacing at activation: about 20.8 hours at the 75-second spacing used through NU6.3, and about 6.9 hours from NU7, which reduces the spacing to 25 seconds. Preferentially serving target-version peers reduces exposure during that window without letting an unauthenticated height report raise the admission floor.

The algorithm treats missing evidence conservatively. Failed and timed-out probes do not disappear from the denominator, and any nonqualifying sweep resets the consecutive-sweep counter. Persistence makes the transition monotonic across ordinary restarts and fleet rolls.

## Consequences

- On Mainnet and public Testnet, Zeeder can be deployed before activation without removing nodes that satisfy the previous protocol floor.
- Each Zeeder instance decides independently from the peers it has discovered, so the design adds no node or endpoint dependency.
- Each observation sweep opens at most 64 concurrent isolated handshakes.
- The protocol floor can rise later than the chain reaches the confirmation height when the address book lacks 12 groups or fewer than 75% of groups qualify.
- Before confirmation, DNS responses prefer peers at the target protocol version and use peers at the previous admitted floor only as fallback capacity.
- After confirmation, the servable-peer cache rechecks each peer's negotiated version against the new floor, which removes handshakes admitted under the previous floor from DNS responses immediately.
- Peer start heights remain self-reported. An attacker that controls at least 75% of the sampled network groups, or fully eclipses a seeder, can still cause a false confirmation; this design raises the cost of false evidence but cannot authenticate chain work. A false confirmation is durable and remains active across restarts until an operator deletes its exact `.activation` record.
- Operators must persist the cache directory for confirmation to survive a restart. Losing the record, or loading a dependency whose compiled target no longer matches it (which Zeeder ignores with a warning), returns the floor to the previous upgrade, even after activation, until fresh observation or an explicit operator attestation confirms the new target.
- A custom Testnet, such as a private test network, reaches its final floor at startup, even when it is too small to reach 12 network groups. Zeeder never serves a peer that the network's nodes from the same Zebra release reject. It is stricter than those nodes only before the network's first upgrade after `BeforeOverwinter`: at the genesis block when the network has no checkpoints, because Zebra then requires Canopy at height 1, or until a later first upgrade when it has its own checkpoints. Peers running an older Zebra release are not served there.
- A custom Testnet's seeder and nodes must use Zebra releases with the same protocol version, because each release requires its own current version from the network's first upgrade. The exception depends on zebra-network giving every custom Testnet upgrade after `BeforeOverwinter` the same floor, and a test fails if a dependency update changes that.
- Operators can explicitly attest a compiled target that is already past its confirmation height when the observer cannot confirm it. The command requires all target fields to match the compiled dependency values, but it deliberately bypasses peer observation and therefore transfers the activation decision to the operator.

## Revision History

- 2026-10-05: NU7's 25-second target spacing shortens the confirmation delay to about 6.9 hours. Sweeps are spaced at least 125 seconds apart to respect Zebra's per-IP reconnection limit. Operator attestation now covers any compiled target past its confirmation height that the observer cannot confirm, not only bootstrap migrations.

- 2026-11-30: A custom Testnet enforces its Zebra release's current protocol version from startup, without observation, an activation record, or attestation, because zebra-network gives it no earlier floor after `BeforeOverwinter`. Activation records use zebra-network's network directory name, which keeps the public network names.

## Alternatives Considered

- Raise the floor when the new binary starts: rejected because deployment time is not activation time.
- Query a configured node or public endpoint: rejected because it introduces a single dependency and transfers trust to that endpoint.
- Use the maximum observed height: rejected because 1 false report can decide the transition.
- Use the arithmetic mean: rejected because outliers distort it and raw address counts give Sybil addresses excessive weight.
- Wait for every peer: rejected because stale, stalled, or abandoned nodes could prevent activation forever.
- Use wall-clock time alone: rejected because network activation is height-based and block production can vary.
- Let operators attest a custom Testnet's target: rejected because the command would need the service's whole configuration, including values set only in its environment, and the seeder would serve peers that the network's nodes reject until an operator acted. The record must also match the compiled protocol version exactly, so a Zeeder built with a different Zebra release would silently return to the lower floor.
- Lower the observer's group quorum for custom Testnets: rejected because a few peers would decide activation, the floor would still lag the network, and it would add a second quorum policy.
