use paymaster_lp as lp;

mod client;
mod node;
mod zone;

pub trait MembershipAllocationClientModule: Send + Sync + 'static {
    /// Ask an allocator to register a membership. Args
    /// `{config?, identityCommitment, rate?, authType?, authPayload?,
    ///  authProvider?, authArgs?, discover?, candidates?, allocatorPeerId?,
    ///  allocatorMultiaddr?, bootstrapPeers?}`.
    /// config names the registry (ConfigState account). Allocators
    /// advertising the (registry, authType) pair through libp2p service
    /// discovery are asked first (discover, default true; needs config and a
    /// node with discovery mounted) while none has acted on the request; the
    /// configured allocatorPeerId+allocatorMultiaddr pair, if any, comes
    /// after them. candidates (`[{peerId, addrs}]`, the candidates of a
    /// discover reply for the same config and authType) are asked in place
    /// of a new lookup, in the same turn and with the same failover as
    /// discovered ones; they need discover and config. bootstrapPeers
    /// (`/…/p2p/<peerId>` multiaddrs) are peers
    /// of the DHT the allocators advertise on. This module asks through a
    /// libp2p node of its own, never through libp2p_module: it listens on
    /// loopback only, runs service discovery as a client, uses an ephemeral
    /// identity per process start (see peer_id) and stays up for the life of
    /// the process.
    /// The node is brought up on the given peers; with none, discovery is
    /// unavailable and only a configured allocator is asked.
    /// authType names the auth vector: any type the target
    /// allocator's authVerifiers accept; this module knows no vector by
    /// name. Its payload comes from authPayload (raw hex, verbatim) or an
    /// authProvider module implementing the auth_vector producer contract
    /// (authArgs forwarded verbatim); an authType with neither is a vector
    /// that needs no payload. No authType at all is an unauthenticated
    /// request for an open allocator
    /// → `{leaf_index, id_commitment, config_account, allocatorPeerId,
    ///  discovered, tx_hash?}`.
    /// A failure is `{kind, error, reason?, allocatorPeerId?, discovered?,
    ///  unconfirmed?, discovery?}`. kind is what to branch on:
    /// invalid_request (arguments refused here), auth_failed (the
    /// authProvider could not produce the payload), no_provider (no
    /// allocator read the request; discovery says why: unavailable,
    /// not_joined or none_advertising), refused (an allocator refused;
    /// reason is its code), not_submitted (authorised, nothing reached the
    /// chain), unconfirmed (submitted or stream read failed after write, may
    /// still land; `unconfirmed: true`, `reason` is `timeout` or `read_failed`
    /// on a transport read failure), failed (a reply that could not be used).
    /// allocatorPeerId and discovered name the allocator whose own reply ended
    /// the request.
    fn request(&self, args_json: String) -> String;
    /// Non-blocking first phase of two-phase membership allocation. Accepts the
    /// same arguments as `request` and uses a short (15 s) stream to authenticate
    /// and enqueue the registration on an allocator without holding a libp2p
    /// stream open across on-chain confirmation.
    /// → `{status: "accepted", jobId, id_commitment, config_account?,
    ///  allocatorPeerId, addrs, discovered, pollAfterMs, stage?, txHash?}`
    /// when admitted to the allocator's durable job queue, or
    /// `{status: "granted", leaf_index, id_commitment, config_account,
    ///  allocatorPeerId, discovered, tx_hash?}` when already settled.
    /// Failures carry the same `{kind, error, reason?, allocatorPeerId?,
    /// discovered?, unconfirmed?, discovery?}` shape as `request` (rotating
    /// across candidates on `no_provider`, `refused`, or `not_submitted`
    /// including `reason: "queue_full"`).
    fn submit(&self, args_json: String) -> String;
    /// Non-blocking stateless second phase of two-phase membership allocation.
    /// Polls the allocator that accepted `submit` using a short (10 s) stream
    /// without re-producing auth credentials. Args
    /// `{identityCommitment, allocatorPeerId, allocatorMultiaddrs? | addrs? |
    ///  allocatorMultiaddr?, jobId?, config?, rate?, discovered?,
    ///  bootstrapPeers?}`
    /// → `{status: "accepted", jobId, id_commitment, config_account?,
    ///  allocatorPeerId, discovered, pollAfterMs, stage?, txHash?}` while
    /// queued/submitting/submitted, or
    /// `{status: "granted", leaf_index, id_commitment, config_account,
    ///  allocatorPeerId, discovered, tx_hash?}` once confirmed on chain.
    /// Failures use the same `{kind, error, reason?, allocatorPeerId?,
    /// discovered?, unconfirmed?}` envelope (`kind: "not_submitted"` when the
    /// job failed before broadcast or `reason: "unknown_job"`).
    fn status(&self, args_json: String) -> String;
    /// The allocators currently advertising a (registry, authType) pair
    /// through libp2p service discovery. Args
    /// `{config, authType?, bootstrapPeers?}` (bootstrapPeers as in request)
    /// → `{serviceId, candidates:[{peerId, addrs}], joined, peers}`:
    /// candidates is empty when none is placed yet or this node joined no
    /// peer within 20 s (`joined` false); `peers` is its outbound peer count.
    /// A node that cannot discover answers `{kind: "no_provider", error}`.
    fn discover(&self, args_json: String) -> String;
    /// The ephemeral peer id of the node this module asks allocators through
    /// for the life of the current process → `{peerId}`. A new identity is
    /// generated at every process start. A failure is `{kind: "failed", error}`.
    fn peer_id(&self) -> String;
    /// The newest valid roots of a registry's membership tree, asked of an
    /// RLN zone service (`/logos/rln/zone-query/1.0.0`) through the node of
    /// request. Args `{config, windowSize?, bootstrapPeers?, zonePeerId?,
    /// zoneMultiaddrs?}`. config names the registry (its ConfigState
    /// account, 64 hex or base58); windowSize is 1 to 64, default 5. A preset
    /// zone service (zonePeerId with a non-empty zoneMultiaddrs array) is
    /// asked first and its answer, whatever it says, is the reply. Without
    /// one, the service that last answered this registry (ok, not_ready or
    /// unknown_membership) is the preset: this module remembers it per
    /// registry, in memory, until it fails to answer. When the preset cannot
    /// be reached or answers unusably, the services advertising the registry
    /// through service discovery (needs bootstrapPeers, as in request) are
    /// asked in turn within the same call: the first ok answer is the reply,
    /// failing one the first not_ready. The service that answers is
    /// remembered in its place; a remembered service that does not answer is
    /// forgotten.
    /// → `{roots:[{root, to_lez_block_id, has_removal}], head:{lez_block_id,
    ///  lez_timestamp_ms, root}, peer_id, discovered, remembered}`: roots
    /// newest first, ending at the newest one whose batch removed a leaf;
    /// head is where the zone's tree is; peer_id names the service that
    /// answered, discovered whether this call's discovery found it,
    /// remembered whether it was the service remembered from an earlier
    /// call. Bytes are lowercase hex, 32-byte values little-endian as the
    /// zone keeps them.
    /// A failure is `{kind, error, peer_id?, discovered?, remembered?, head?,
    ///  discovery?, failed_peers?}`. kind: not_ready (the service answered
    /// that the zone has no valid root yet, is stale or is out of its reach;
    /// head when it knows one), no_provider (no service answered; discovery
    /// says why: unavailable, not_joined or none_advertising when it found
    /// none to ask, none_answered when none it found, nor the preset,
    /// answered usably; failed_peers lists the peer ids tried without a
    /// usable answer, the preset first), invalid_request (arguments refused
    /// here).
    /// Timeouts: the reply comes within 8 s of the call, as no_provider when
    /// no service answered by then. The query keeps a 7.5 s deadline of its
    /// own: no node call starts after it, each waits at most the time left,
    /// and a service is given at most the time left to answer. A preset
    /// gets half of it when discovery can follow; discovery 3/4 of what is
    /// left then (a join wait of up to 3 s, lookups at once and 0.5 s and
    /// 1 s after the one before); each service it finds half of what is
    /// left when another follows it.
    fn zone_roots(&self, args_json: String) -> String;
    /// One membership's Merkle path in a registry's tree, asked of an RLN
    /// zone service found as in zone_roots. Args `{config, leafIndex,
    /// bootstrapPeers?, zonePeerId?, zoneMultiaddrs?}` (as in zone_roots);
    /// leafIndex is 0 to 1048575 (depth 20).
    /// → `{proof:{root, to_lez_block_id, rate_commitment, path_elements,
    ///  identity_path_index}, head, peer_id, discovered, remembered}`:
    /// path_elements are
    /// the 20 siblings (hex) and identity_path_index the 20 bits (0 or 1),
    /// leaf level first, bit i being bit i of leafIndex; rate_commitment is
    /// the leaf; root is among the newest 5 valid roots. The path is checked
    /// for shape, bits and non-zero leaf and root, not hashed: hash it before
    /// use. head, peer_id, discovered, remembered and hex as in zone_roots;
    /// the remembered service is the one zone_roots remembers too.
    /// A failure is as in zone_roots, with kind also unknown_membership (the
    /// zone holds no membership at the leaf, or its leaf was removed); a leaf
    /// no valid root holds yet is not_ready. Timeouts as in zone_roots: 8 s.
    fn zone_merkle_proof(&self, args_json: String) -> String;
    fn on_context_ready(&self, _ctx: &RustModuleContext) {}
}

#[expect(
    clippy::allow_attributes_without_reason,
    clippy::extra_unused_type_parameters,
    clippy::len_zero,
    clippy::not_unsafe_ptr_arg_deref,
    clippy::undocumented_unsafe_blocks,
    dead_code,
    reason = "generated by logos-lidl-gen"
)]
mod generated {
    use super::MembershipAllocationClientModule;

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/generated/provider_gen.rs"
    ));
}
pub use generated::*;

#[derive(Default)]
struct AllocationClient;

fn reply(r: Result<serde_json::Value, serde_json::Value>) -> String {
    match r {
        Ok(v) | Err(v) => v.to_string(),
    }
}

impl MembershipAllocationClientModule for AllocationClient {
    fn request(&self, args_json: String) -> String {
        reply(client::request(&args_json))
    }

    fn submit(&self, args_json: String) -> String {
        reply(client::submit(&args_json))
    }

    fn status(&self, args_json: String) -> String {
        reply(client::status(&args_json))
    }

    fn discover(&self, args_json: String) -> String {
        reply(client::discover(&args_json))
    }

    fn peer_id(&self) -> String {
        reply(client::peer_id())
    }

    fn zone_roots(&self, args_json: String) -> String {
        reply(zone::roots(&args_json))
    }

    fn zone_merkle_proof(&self, args_json: String) -> String {
        reply(zone::merkle_proof(&args_json))
    }

    fn on_context_ready(&self, _ctx: &RustModuleContext) {
        lp::init_concurrent_as("membership_allocation_client_module", &[]);
        node::install();
    }
}

#[no_mangle]
pub extern "Rust" fn logos_module_install() {
    install::<AllocationClient>();
}
