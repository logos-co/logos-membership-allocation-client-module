# logos-membership-allocation-client-module

Logos module `membership_allocation_client_module`: the client of the RLN membership
allocator. It asks an allocator, over libp2p, to register an RLN membership
on the client's behalf, so the client holds no funds and its RLN identity secret never leaves its
machine. The allocator side is
[`logos-membership-allocation-module`](https://github.com/logos-co/logos-membership-allocation-module).

## Methods

- `request(args_json)`: request a membership for an identity commitment. Allocators
  advertising the (registry, auth type) pair through libp2p service discovery are asked first,
  then the configured `allocatorPeerId`/`allocatorMultiaddr` pair if any. The auth payload is given raw
  (`authPayload`) or produced by an `authProvider` module that implements the `auth_vector`
  producer contract; an auth type with neither needs no payload. This module knows no auth
  vector by name. A failure carries a `kind` to branch on. The `candidates` of a `discover`
  reply just made, passed back, are asked in place of a second lookup.
- `discover(args_json)`: the allocators currently advertising a (registry, auth type) pair.
- `peer_id()`: the peer id allocators see for this module (`peer-any`, `peer-allowlist`).
- `zone_roots(args_json)`: the newest valid roots of a registry's membership tree, asked of an
  RLN zone service over `/logos/rln/zone-query/1.0.0` (`rln_zone_query`). A preset service
  (`zonePeerId` with `zoneMultiaddrs`) is asked first; without one, the service that last
  answered the registry; then, within the same call, the services advertising the registry
  through service discovery. The reply comes within 8 s.
- `zone_merkle_proof(args_json)`: one leaf's Merkle path in a registry's tree, from a zone
  service found the same way. The path is not hashed here.

### The remembered zone service

Per registry, the module keeps the last zone service that answered usably (`ok`, `not_ready`
or `unknown_membership`), in process memory only, and asks it as the preset of the next zone
query that names none, so a query every 10 s does no DHT lookup while that service answers.
A preset named in the call always comes first. A remembered service that does not answer (it
cannot be reached, or answers unusably) is replaced by the one discovery finds in the same
call, or forgotten when none answers. A reply says `remembered: true` when the remembered
service gave it.

A query no service answers is `no_provider`. Its `discovery` is `unavailable`, `not_joined` or
`none_advertising` when discovery found none to ask, and `none_answered` when the services it
found did not answer usably; `failed_peers` names every service tried, the preset first.
Discovery keeps listing a service that stopped or went away until its record expires, so such a
service ends in `none_answered`, not `none_advertising`.

## The node

The module asks through a libp2p node of its own, linked into the module (nim-libp2p's C
binding, the revision `libp2p_module` v1.1.1 is built from). It never calls `libp2p_module` and
does not read `LIBP2P_MODULE_CONFIG`, so a host's own libp2p node is left alone whatever the order
of start.

- `request`, `discover`, `zone_roots` and `zone_merkle_proof` take `bootstrapPeers`, multiaddrs
  of peers on the DHT the allocators and zone services advertise on, and bring the node up on
  them. With no bootstrap peer discovery is unavailable; a configured allocator or preset zone
  service is still dialled.
- A zone query keeps a 7.5 s deadline itself (`rln_zone_query::client::query`): no node call
  starts after it, each waits at most the time left, and a zone service is given at most the
  time left to answer. It runs on a thread of its own, and the call replies at 8 s whatever the
  thread is doing: the node's own fixed waits (`src/own_node.cpp`) can outlast the deadline. They
  are a protocol request's read (`timeoutMs` + 5 s after its dial), its write and stream close
  and release (10 s each), `connectedPeers` and `discoRegisterInterest` (10 s), `createNode`
  (10 s) and `start` (15 s), and after each lookup 10 s to list connections and 10 s for each
  idle one it closes. A thread that overruns starts no node call after the deadline.
- It listens on `127.0.0.1` only, on a port the system picks (libp2p does not start without a
  listen address), runs service discovery as a client and publishes no record: other nodes
  neither route through it nor hand it out.
- Its key is created once and kept in `allocation_node.key` (mode 0600) in the module's
  persistence directory, so the peer id is stable. Treat the file as a secret.
- Once up it stays up until the process ends, so a later lookup finds it joined. A call that
  names a bootstrap peer it lacks replaces it.

## Calls run at once

`concurrency` is `multi`: the host runs each call on a worker thread of its own, so a zone
query answers while an allocator `request` or `discover` is still walking the DHT, and a stuck
call holds one worker, not the module. What the calls share is guarded:

- the node keeper (`rust-lib/src/node.rs`): its lock is never held across a node call, and the
  node is not replaced while a node call is in flight;
- the node (`src/own_node.cpp`): its context, the peers being asked and the walks under way are
  each under a lock, and idle connections are closed only while no walk is under way;
- the remembered zone services: one lock;
- auth producer modules: opened from the calling worker (`paymaster_lp::init_concurrent`).

The argument and reply shapes are documented on the trait in `rust-lib/src/lib.rs`.

## Dependencies

- No other module is needed to reach an allocator.
- An auth producer module, when `authProvider` names one. It is opened on first use.
- Shared crates from `logos-membership-allocation-crates`: `membership_allocation_action`,
  `paymaster_client`, `paymaster_lp`, `paymaster_wire` and `rln_zone_query` (feature `client`),
  pinned by commit in `rust-lib/Cargo.toml`.

## Versions

- 0.4.0: `zone_roots` and `zone_merkle_proof`, RLN zone queries through the module's own node;
  calls run at once; `request` takes `candidates`.
- 0.3.3: the allocation node stays up between calls.

## Build and test

```sh
nix build .#lgx-portable      # the release package
nix build .#node-tests        # the node against a registrar and an advertiser, in one process
nix run .#generate            # stage rust-lib/generated/ and logos-rust-sdk-src/ for cargo
cd rust-lib && cargo test && cargo clippy --all-targets -- -D warnings
```

`node-tests` builds its two peers from `libp2p_module`'s sources, which is why that repo is a
flake input.

The tests enable the `test-fake` feature of `paymaster_lp` as a dev-dependency; the
plugin build links the real `lp_*` bindings (`cargo check --lib` compiles that path).
