# Network Upgrade Runbook

Deploy Zeeder before a network upgrade so it can reach upgraded peers. On Mainnet and public Testnet, Zeeder prefers those peers in DNS answers while it gathers evidence to raise the minimum protocol version it accepts.

## NU8

Upgrade Mainnet seeders to Zeeder 1.11.0 before [NU8 at block 3,685,000](https://zips.z.cash/zip-0280). Zeeder 1.10.0 advertises `170200`. After activation, Mainnet nodes enforcing `170210` will refuse its handshakes, leaving the seeder unable to refresh those addresses for DNS.

Zeeder 1.11.0 advertises `170210` on all networks. Check `zeeder_min_protocol_version` for the minimum it accepts on each network.

- **Mainnet** starts at `170190` and prefers peers at `170210`. If your seeder never confirmed NU7, its floor rises from `170160` to `170190` on restart. A saved NU7 record is ignored with a warning. Zeeder requires evidence at or above block **3,686,000** before it raises the floor to `170210`.
- **Public Testnet** keeps its NU8 target of `170200` at block 4,726,000, with confirmation at 4,727,000. A matching record remains valid. Without one, the floor starts at `170180`.
- **Custom Testnet** requires `170210` from startup. Upgrade your nodes to Zebra 8.0.0 or a compatible version before upgrading Zeeder. Otherwise, DNS answers can be empty.

## Activation Model

Without a matching confirmation record, each Mainnet and public Testnet crawler starts one block below the newest activation height compiled into zebra-chain. This keeps zebra-network's handshake at the previous protocol-version floor. The activation observer samples recently live peers from Zeeder's own address book through isolated Zcash handshakes. It does not query a configured node, remote procedure call endpoint, block explorer, or public API.

The observer raises the floor when all of these conditions hold.

- At most 64 available IPv4 `/16` or IPv6 `/32` network groups are selected uniformly, with 1 peer sampled from each selected group.
- At least 12 groups participate.
- At least 75% of those groups report the activation height plus Zebra's maximum reorganization depth, negotiate the target protocol version, and advertise `NODE_NETWORK`.
- The same threshold holds for 3 consecutive sweeps, separated by the target block spacing at activation or Zebra's peer reconnection delay plus the probe timeout (125 seconds), whichever is longer. Zebra peers refuse a repeat inbound connection from one IPv4 address or IPv6 `/64` within 119 seconds, and a refused probe counts as not ready.

Failed handshakes and timeouts count as not ready, and any nonqualifying sweep resets the consecutive-sweep count. The algorithm does not use a maximum height, average height, decaying threshold, or wall-clock activation date. Peer heights are self-reported, so the network-group quorum limits raw-address Sybil weight but does not eliminate the risk of a group-supermajority attack or a complete eclipse.

Before it raises the floor, Zeeder atomically writes an activation record beside zebra-network's peer cache. On restart, Zeeder accepts only a record that exactly matches the compiled activation height, confirmation height, and protocol version; a future dependency bump therefore requires fresh evidence for its new target. A record for an older target is ignored with a warning.

The confirmation height is 1,000 blocks after activation, so the delay follows the target's block spacing: about 20.8 hours at 75 seconds, and about 6.9 hours at 25 seconds.

### Custom Testnet

A custom Testnet does not use observed activation. Zeeder enforces the current protocol version of the Zebra release it is built with from startup, with no observation, activation record, or attestation. Deploying a Zeeder built on a Zebra release with a higher current protocol version therefore raises the floor immediately: the network's nodes still on the older release are refused, and the zone can serve no peers until they upgrade. Upgrade the custom network's nodes before, or together with, Zeeder. [Custom Testnet](operations.md#custom-testnet) in the operations guide explains the floor.

## Maintainer Procedure

Trigger this procedure when a Zebra release sets an upgrade activation height for any supported network.

1. Read the Zebra release notes, and note the activation height, affected network, and minimum peer protocol version.
2. Bump `zebra-network` and `zebra-chain` in `Cargo.toml` to the versions published with that release.
3. Run `./commit_checks.sh`. The target tests in `src/crawl/activation.rs` fail when the compiled activation details change.
4. Verify the new expected activation height, confirmation height, pre-activation floor, and target protocol version against Zebra, then update the explicit test values. Do not compute those expected values from the dependency.
5. Fix Zebra API changes, and update any documentation invalidated by the release.
6. Release Zeeder through the [release process](development.md#release-process).

Deploying promptly gives the crawler time to populate a diverse address book before activation. On public networks, the starting floor is the minimum for the previous upgrade. That can be higher than the floor on a seeder that never confirmed that upgrade. See [Custom Testnet](#custom-testnet) for the separate startup rule.

## Operator Procedure

Replace the binary or image while preserving the cache volume:

- Docker: pull the release image, then run `docker compose up -d` to recreate the container.
- systemd: build and install the release binary, then restart the unit by following the [upgrade steps](operations.md#upgrade).

No network-upgrade configuration is required. Zones, nameservers, time to live values, DNS delegation, listener ports, and rate limits remain independent of the activation target.

If you run several seeders, upgrade one first. [Verify the floor](#verify-the-floor) and check that each zone returns peer addresses over UDP and TCP before continuing. Peer discovery can take several minutes after a restart.

### Attest an Already-Activated Target

The normal path is peer observation. An operator attestation applies when a release's compiled target is already past its confirmation height but the observer cannot reach quorum, for example because most of a test network's peers have not upgraded. Check the `zeeder_activation_probes_total` outcomes first: refused or unanswered handshakes point to a probing problem rather than to peers that have not upgraded. It is not a routine step.

The `attest-activation` command requires the operator to supply the activation height, confirmation height, and minimum protocol version. It rejects the command unless all 3 values exactly match the target compiled into that Zeeder binary, and the rejection error prints the expected triple. On a match, it atomically writes the same confirmation record the observer would write. Exact matching prevents a stale command from confirming a future dependency-provided target; it does not verify chain state. Running this command is an explicit operator assertion that the network has independently been verified beyond the supplied confirmation height.

A running seeder reads the record only at startup. Stop one seeder, run the command, and restart it with its existing cache. Check that the floor has risen and that the seeder can still return peers over UDP and TCP before continuing with another instance.

**Use these Mainnet examples only after independently verifying that the canonical chain has reached block 3,686,000 and the observer cannot reach quorum.** For public Testnet, use `--network testnet`, `--activation-height 4726000`, `--confirmation-height 4727000`, and `--minimum-protocol-version 170200` after verifying that network separately.

```bash
# Container deployment: stop the old seeder, then use the new pinned image.
docker run --rm \
  --volume /var/lib/zeeder/cache:/cache \
  --entrypoint /app/zeeder \
  <image-ref> \
  attest-activation \
  --network mainnet \
  --cache-dir /cache/zebra \
  --activation-height 3685000 \
  --confirmation-height 3686000 \
  --minimum-protocol-version 170210
```

```bash
# systemd deployment: run as the service account against its cache.
sudo -u zeeder /opt/zeeder/zeeder attest-activation \
  --network mainnet \
  --cache-dir /var/cache/zeeder/zebra \
  --activation-height 3685000 \
  --confirmation-height 3686000 \
  --minimum-protocol-version 170210
```

Do not run this command on every startup. It would recreate a matching record even after you removed it to resume observation.

### Verify the Floor

```bash
curl -fsS http://127.0.0.1:9999/metrics | grep -E 'zeeder_min_protocol_version|zeeder_activation_(confirmed|ready_groups|total_groups|qualifying_sweeps|probes_total)|zeeder_peers_(servable|unservable)|zcash_net_peers_connected'
```

For Mainnet NU8, check that Zeeder has negotiated `170210` before rolling out to other seeders. On a seeder running the two public zones, look for a nonzero `zcash_net_peers_connected` counter with `min_version="170190"` and `negotiated_version="170210"` before Mainnet confirmation. This counter records negotiations. Check DNS separately because the seeder can return fallback peers while it waits for confirmation.

Before observer confirmation, `zeeder_min_protocol_version` reports the previous upgrade's floor, and nodes valid under that floor remain eligible for DNS. DNS answers prefer target-version peers and use previous-version peers only to fill remaining response capacity. The activation gauges and the `activation observation sweep` log report total groups, ready groups, and consecutive qualifying sweeps. `zeeder_activation_confirmed` reports `1` once the target is confirmed, and `zeeder_activation_probes_total` counts each probe's outcome, which shows why groups do not qualify. [Operations](operations.md#metrics) explains each outcome.

After the confirmation height and quorum requirements are met, the floor metric moves to the new protocol version. zebra-network reads the new height while handshaking and polling its peer set, and the next 5-second address-cache refresh removes already-handshaked peers below the new floor from DNS.

The transition may happen later than the confirmation height when fewer than 12 network groups are available or less than 75% qualify. That delay is a conservative lack of evidence, not a reason to lower the threshold.

### Persistence and Recovery

The confirmation record shares zebra-network's cache root:

| Environment | Example mainnet record |
|-------------|------------------------|
| Docker with `XDG_CACHE_HOME=/cache` | `/cache/zebra/network/mainnet.activation` |
| systemd with `XDG_CACHE_HOME=/var/cache/zeeder` | `/var/cache/zeeder/zebra/network/mainnet.activation` |
| Default user cache | `~/.cache/zebra/network/mainnet.activation` |

Keep the cache volume during ordinary upgrades and rolls. If the record is absent, mismatched, or unreadable, Zeeder returns to the previous floor and observes the target again, even when the network has already activated. If the cache is disabled or the record cannot be written, Zeeder refuses to raise the floor because it cannot make the decision durable.

An observed or operator-attested confirmation is sticky because the matching record survives restarts. To force fresh observation after investigating a suspected false confirmation, stop Zeeder, delete only the affected network's `mainnet.activation` or `testnet.activation` file, and restart. Do not clear the peer cache, because its recently discovered addresses provide the independent observation set.

## Quick Reference

| Question | Answer |
|----------|--------|
| Does an upgrade require Zeeder configuration changes? | No |
| Can the new image be deployed before activation? | Yes. Deploy before activation on public networks. The starting floor is the previous upgrade's minimum. On a [custom Testnet](#custom-testnet), upgrade the network's nodes first. |
| What causes the floor to rise? | 75% of a uniform sample of 12 to 64 network groups qualifying across 3 consecutive sweeps, at least 125 seconds apart, after the confirmation height |
| Does Zeeder depend on a node or endpoint? | No; each instance observes peers from its own address book |
| Must the peer cache be cleared? | No; preserve it for observation and restart continuity |
| When is attestation appropriate? | Only when the compiled target is past its confirmation height and the observer cannot reach quorum; run one exact `attest-activation` command per instance and never put it in recurring startup |
| How long after activation does the floor rise? | At least 1,000 blocks: about 20.8 hours at 75 seconds per block, about 6.9 hours at 25 seconds |
| What is the recovery control? | Delete only the affected `.activation` record, then restart |
