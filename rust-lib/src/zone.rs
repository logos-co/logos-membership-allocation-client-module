//! Zone queries: a registry's valid roots, or one leaf's Merkle path, asked of an RLN zone
//! service (`/logos/rln/zone-query/1.0.0`) through this module's own node. The service that
//! last answered a registry usably is remembered, in process memory, and asked first next
//! time unless the call names one.

use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use paymaster_wire::canonical_account;
use rln_zone_query::client::{query, Answer, Deadline, Node, QueryError, ServicePeer};
use rln_zone_query::{
    Head, HistoricalRoot, Proof, Query, Root, Status, MAX_WINDOW_SIZE, ROOTS_WINDOW, TREE_DEPTH,
};
use serde_json::{json, Value};

use crate::client::{bootstrap_peers, failed, invalid, multiaddrs, text};

/// A zone query replies within this long of the call.
const BUDGET: Duration = Duration::from_millis(8_000);

/// The deadline the query keeps itself, inside `BUDGET`, so that its answer reaches the call
/// before the guard gives up on it.
const QUERY_BUDGET: Duration = Duration::from_millis(7_500);

const LEAVES: u64 = 1 << TREE_DEPTH;

// The zone service that last answered each registry usably, by registry.
type Remembered = Mutex<HashMap<[u8; 32], ServicePeer>>;

#[cfg(not(test))]
fn remembered() -> &'static Remembered {
    static REMEMBERED: std::sync::OnceLock<Remembered> = std::sync::OnceLock::new();
    REMEMBERED.get_or_init(Remembered::default)
}

// A test's node is the `paymaster_lp` fake of its own thread; so is what it remembers.
#[cfg(test)]
fn remembered() -> &'static Remembered {
    thread_local! {
        static REMEMBERED: &'static Remembered = Box::leak(Box::default());
    }
    REMEMBERED.with(|r| *r)
}

fn recall(registry: &[u8; 32]) -> Option<ServicePeer> {
    let held = remembered().lock().unwrap_or_else(|e| e.into_inner());
    held.get(registry).cloned()
}

// What `answer` teaches about `registry`'s services: the one that answered is remembered;
// a preset that did not answer is forgotten. True when the answer came from the service
// remembered before the call.
fn learn(
    registry: &[u8; 32],
    preset: Option<&(ServicePeer, bool)>,
    answer: &Result<Answer, QueryError>,
) -> bool {
    let mut held = remembered().lock().unwrap_or_else(|e| e.into_inner());
    let from_preset = matches!(answer, Ok(a) if !a.discovered);
    match answer {
        Ok(a) => {
            held.insert(*registry, a.service.clone());
        }
        Err(_) => {
            if let Some((peer, _)) = preset {
                if held
                    .get(registry)
                    .is_some_and(|r| r.peer_id == peer.peer_id)
                {
                    held.remove(registry);
                }
            }
        }
    }
    from_preset && preset.is_some_and(|(_, was_remembered)| *was_remembered)
}

struct Asked {
    registry: [u8; 32],
    bootstrap_peers: Vec<String>,
    zone_peer: Option<ServicePeer>,
}

fn parse(args_json: &str, method: &str) -> Result<Value, Value> {
    serde_json::from_str(args_json).map_err(|e| invalid(format!("{method} args: {e}")))
}

fn asked(a: &Value) -> Result<Asked, Value> {
    let config =
        text(a, "config").ok_or_else(|| invalid("a zone query needs config (the registry)"))?;
    let account = canonical_account(config).map_err(|e| invalid(format!("config: {e}")))?;
    let mut registry = [0u8; 32];
    hex::decode_to_slice(&account, &mut registry).map_err(|e| invalid(format!("config: {e}")))?;
    let zone_peer = match (text(a, "zonePeerId"), multiaddrs(a, "zoneMultiaddrs")?) {
        (None, None) => None,
        (Some(peer_id), Some(addrs)) if !addrs.is_empty() => Some(ServicePeer {
            peer_id: peer_id.to_owned(),
            multiaddrs: addrs,
        }),
        _ => {
            return Err(invalid(
                "zonePeerId and a non-empty zoneMultiaddrs go together",
            ))
        }
    };
    Ok(Asked {
        registry,
        bootstrap_peers: bootstrap_peers(a)?,
        zone_peer,
    })
}

pub fn roots(args_json: &str) -> Result<Value, Value> {
    let a = parse(args_json, "zone_roots")?;
    let window_size = match a.get("windowSize") {
        None | Some(Value::Null) => ROOTS_WINDOW,
        Some(w) => w
            .as_u64()
            .and_then(|w| u32::try_from(w).ok())
            .filter(|w| (1..=MAX_WINDOW_SIZE).contains(w))
            .ok_or_else(|| invalid(format!("windowSize must be 1 to {MAX_WINDOW_SIZE}")))?,
    };
    let asked = asked(&a)?;
    ask(asked, Query::Roots { window_size })
}

pub fn merkle_proof(args_json: &str) -> Result<Value, Value> {
    let a = parse(args_json, "zone_merkle_proof")?;
    let leaf_index = a
        .get("leafIndex")
        .and_then(Value::as_u64)
        .filter(|l| *l < LEAVES)
        .ok_or_else(|| invalid(format!("leafIndex must be 0 to {}", LEAVES - 1)))?;
    let asked = asked(&a)?;
    ask(asked, Query::MerkleProof { leaf_index })
}

pub fn roots_range(args_json: &str) -> Result<Value, Value> {
    let a = parse(args_json, "zone_roots_range")?;
    let from_timestamp_ms = a
        .get("fromTimestampMs")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("fromTimestampMs must be an unsigned integer (ms)"))?;
    let to_timestamp_ms = a
        .get("toTimestampMs")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("toTimestampMs must be an unsigned integer (ms)"))?;
    if from_timestamp_ms > to_timestamp_ms {
        return Err(invalid(
            "fromTimestampMs must be less than or equal to toTimestampMs",
        ));
    }
    let leading_window = match a.get("leadingWindow") {
        None | Some(Value::Null) => ROOTS_WINDOW,
        Some(w) => w
            .as_u64()
            .and_then(|w| u32::try_from(w).ok())
            .filter(|w| *w <= MAX_WINDOW_SIZE)
            .ok_or_else(|| invalid(format!("leadingWindow must be 0 to {MAX_WINDOW_SIZE}")))?,
    };
    let asked = asked(&a)?;
    ask(
        asked,
        Query::RootsInRange {
            from_timestamp_ms,
            to_timestamp_ms,
            leading_window,
        },
    )
}

fn ask(asked: Asked, question: Query) -> Result<Value, Value> {
    let answered = within(BUDGET, move || {
        let deadline = Deadline::after(QUERY_BUDGET);
        let preset = match asked.zone_peer {
            Some(peer) => Some((peer, false)),
            None => recall(&asked.registry).map(|peer| (peer, true)),
        };
        let node = Node {
            bootstrap_peers: &asked.bootstrap_peers,
        };
        let peer = preset.as_ref().map(|(peer, _)| peer);
        let answer = query(&node, &asked.registry, &question, peer, deadline);
        let from_remembered = learn(&asked.registry, preset.as_ref(), &answer);
        (answer, question, from_remembered)
    });
    match answered {
        Ok((Ok(answer), question, from_remembered)) => reply(&question, answer, from_remembered),
        Ok((
            Err(QueryError {
                error,
                discovery,
                failed_peers,
            }),
            _,
            _,
        )) => {
            let mut f = failed("no_provider", error);
            if let Some(code) = discovery {
                f["discovery"] = json!(code);
            }
            if !failed_peers.is_empty() {
                f["failed_peers"] = json!(failed_peers);
            }
            Err(f)
        }
        Err(e) => Err(failed("no_provider", e)),
    }
}

fn reply(question: &Query, answer: Answer, remembered: bool) -> Result<Value, Value> {
    let Answer {
        response,
        service: ServicePeer { peer_id, .. },
        discovered,
    } = answer;
    let ok = response.status == Status::Ok;
    let mut out = match (response.status, question) {
        (Status::Ok, Query::Roots { .. }) => {
            json!({
                "roots": response.roots.iter().map(root_json).collect::<Vec<_>>(),
                "slashed_secrets": response.slashed_secrets.iter().map(hex::encode).collect::<Vec<_>>(),
            })
        }
        (Status::Ok, Query::RootsInRange { .. }) => {
            json!({
                "roots": response.historical_roots.iter().map(historical_root_json).collect::<Vec<_>>(),
                "truncated": response.truncated,
                "slashed_secrets": response.slashed_secrets.iter().map(hex::encode).collect::<Vec<_>>(),
            })
        }
        (Status::Ok, Query::MerkleProof { .. }) => {
            json!({ "proof": response.proof.as_ref().map(proof_json) })
        }
        (status, _) => failed(
            status.as_str(),
            response
                .message
                .clone()
                .unwrap_or_else(|| format!("{peer_id} answered {}", status.as_str())),
        ),
    };
    out["peer_id"] = json!(peer_id);
    out["discovered"] = json!(discovered);
    out["remembered"] = json!(remembered);
    if let Some(head) = &response.head {
        out["head"] = head_json(head);
    }
    if ok {
        Ok(out)
    } else {
        Err(out)
    }
}

fn head_json(h: &Head) -> Value {
    json!({
        "lez_block_id": h.lez_block_id,
        "lez_timestamp_ms": h.lez_timestamp_ms,
        "root": hex::encode(h.root),
    })
}

fn root_json(r: &Root) -> Value {
    json!({
        "root": hex::encode(r.root),
        "to_lez_block_id": r.to_lez_block_id,
        "has_removal": r.has_removal,
    })
}

fn historical_root_json(r: &HistoricalRoot) -> Value {
    json!({
        "root": hex::encode(r.root),
        "to_lez_block_id": r.to_lez_block_id,
        "from_timestamp_ms": r.from_timestamp_ms,
        "to_timestamp_ms": r.to_timestamp_ms,
        "has_removal": r.has_removal,
        "finalized": r.finalized,
    })
}

fn proof_json(p: &Proof) -> Value {
    json!({
        "root": hex::encode(p.root),
        "to_lez_block_id": p.to_lez_block_id,
        "rate_commitment": hex::encode(p.rate_commitment),
        "path_elements": p.path_elements.iter().map(hex::encode).collect::<Vec<_>>(),
        "identity_path_index": p.identity_path_index,
    })
}

#[cfg(not(test))]
fn within<T: Send + 'static>(
    budget: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    on_worker(budget, f)
}

// The node calls of a test go to the `paymaster_lp` fake, which is per thread.
#[cfg(test)]
fn within<T>(_budget: Duration, f: impl FnOnce() -> T) -> Result<T, String> {
    Ok(f())
}

// `f` on a thread of its own; an error when it has not returned within `budget`. The query
// keeps its own deadline, inside the budget, for every wait it chooses. This guard is for
// the waits the node shim fixes itself (`src/own_node.cpp`): a protocol request's read,
// given `timeoutMs` + 5 s after its dial, and its write and stream close and release, 10 s
// each; `connectedPeers` and `discoRegisterInterest`, 10 s; `createNode` 10 s and `start`
// 15 s; and after a lookup, 10 s to list connections and 10 s for each it closes. A thread
// that overruns ends by itself, starting no node call after the query's deadline.
fn on_worker<T: Send + 'static>(
    budget: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let deadline = Instant::now() + budget;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("zone-query".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(|e| format!("zone query thread: {e}"))?;
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(v) => Ok(v),
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "no zone service answered within {} ms",
            budget.as_millis()
        )),
        Err(RecvTimeoutError::Disconnected) => Err("the zone query ended without an answer".into()),
    }
}

#[cfg(test)]
mod tests {
    use paymaster_client::NO_BOOTSTRAP_PEER;
    use paymaster_wire::service_data;
    use rln_zone_query::{
        handle_request, Request, Settlement, SourceError, ZoneProof, ZoneRoot, ZoneRoots,
        ZoneSource, PROTOCOL_ID, PROTOCOL_VERSION,
    };

    use super::*;
    use crate::lp::{self, b64, b64_decode};

    const REGISTRY: [u8; 32] = [0x5A; 32];
    const BOOT: &str = "/ip4/10.0.0.2/tcp/1/p2p/Boot";
    const ZONE_ADDR: &str = "/ip4/192.0.2.1/tcp/9100";

    fn head() -> Head {
        Head {
            lez_block_id: 90,
            lez_timestamp_ms: 1_800_000_000_000,
            root: [0xEE; 32],
        }
    }

    fn zone_root(n: u8, settlement: Settlement, has_removal: bool) -> ZoneRoot {
        ZoneRoot {
            root: [n; 32],
            to_lez_block_id: u64::from(n),
            has_removal,
            settlement,
            superseded: false,
        }
    }

    // The path of leaf 5 (bits 1, 0, 1, 0, …) at root 8.
    fn path_of_5() -> Proof {
        let mut bits = vec![0u8; TREE_DEPTH];
        bits[0] = 1;
        bits[2] = 1;
        Proof {
            root: [8; 32],
            to_lez_block_id: 8,
            rate_commitment: [0x9E; 32],
            path_elements: (1..=20u8).map(|i| [i; 32]).collect(),
            identity_path_index: bits,
        }
    }

    struct Zone {
        roots: Vec<ZoneRoot>,
        historical_roots: Vec<HistoricalRoot>,
        slashed_secrets: Vec<[u8; 32]>,
        proof: Result<Proof, SourceError>,
    }

    impl ZoneSource for Zone {
        fn registry(&self) -> [u8; 32] {
            REGISTRY
        }

        fn roots(&self, _window: u32) -> Result<ZoneRoots, SourceError> {
            Ok(ZoneRoots {
                roots: self.roots.clone(),
                slashed_secrets: self.slashed_secrets.clone(),
                head: head(),
            })
        }

        fn merkle_proof(&self, _leaf_index: u64) -> Result<ZoneProof, SourceError> {
            self.proof.clone().map(|proof| ZoneProof {
                proof,
                head: head(),
            })
        }

        fn roots_in_range(
            &self,
            _from_timestamp_ms: u64,
            _to_timestamp_ms: u64,
            _leading_window: u32,
            _limit: u32,
        ) -> Result<rln_zone_query::ZoneHistoricalRoots, SourceError> {
            Ok(rln_zone_query::ZoneHistoricalRoots {
                roots: self.historical_roots.clone(),
                truncated: false,
                slashed_secrets: self.slashed_secrets.clone(),
                head: head(),
            })
        }
    }

    fn ready() -> Zone {
        Zone {
            roots: vec![
                zone_root(9, Settlement::Pending, false),
                zone_root(8, Settlement::Adopted, false),
                zone_root(7, Settlement::Finalized, true),
                zone_root(6, Settlement::Finalized, false),
            ],
            historical_roots: vec![
                HistoricalRoot {
                    root: [8; 32],
                    to_lez_block_id: 8,
                    from_timestamp_ms: 5_000,
                    to_timestamp_ms: 10_000,
                    has_removal: false,
                    finalized: false,
                },
                HistoricalRoot {
                    root: [7; 32],
                    to_lez_block_id: 7,
                    from_timestamp_ms: 2_000,
                    to_timestamp_ms: 5_000,
                    has_removal: true,
                    finalized: true,
                },
            ],
            slashed_secrets: Vec::new(),
            proof: Ok(path_of_5()),
        }
    }

    fn pending() -> Zone {
        Zone {
            roots: vec![zone_root(9, Settlement::Pending, false)],
            historical_roots: Vec::new(),
            slashed_secrets: Vec::new(),
            proof: Err(SourceError::NotReady(
                "no batch carries the leaf yet".into(),
            )),
        }
    }

    fn removed() -> Zone {
        Zone {
            proof: Err(SourceError::UnknownMembership("leaf 5 was removed".into())),
            ..ready()
        }
    }

    fn advertising(peers: &[&str]) -> Value {
        let data = service_data(&[(hex::encode(REGISTRY).as_str(), "")]).unwrap();
        peers
            .iter()
            .map(|peer| {
                json!({ "peerId": peer, "seqNo": 1, "addrs": ["/ip4/127.0.0.1/tcp/2"],
                        "services": [{ "id": PROTOCOL_ID, "data": b64(data.as_bytes()) }] })
            })
            .collect()
    }

    // A node whose discovery finds `found`; a peer named in `serving` answers from its zone
    // with `handle_request`, any other cannot be dialled.
    fn network(found: &[&str], serving: Vec<(&'static str, Zone)>) {
        let records = advertising(found);
        lp::fake::install(Box::new(move |_, method, args| match method {
            "createNode" | "start" | "discoRegisterInterest" => Ok(json!(true)),
            "connectedPeers" => Ok(json!(["P0"])),
            "discoLookup" => Ok(records.clone()),
            "protocolRequest" => {
                let a: Value = serde_json::from_str(args[0].as_str().unwrap()).unwrap();
                assert_eq!(a["proto"], PROTOCOL_ID);
                let peer = a["peerId"].as_str().unwrap();
                let Some((_, zone)) = serving.iter().find(|(p, _)| *p == peer) else {
                    return Err("protocolRequest: dial failed".into());
                };
                let frame = b64_decode(a["requestB64"].as_str().unwrap()).unwrap();
                Ok(json!({ "responseB64": b64(&handle_request(&frame, zone)) }))
            }
            m => Err(format!("unscripted {m}")),
        }));
    }

    fn requests() -> Vec<Value> {
        lp::fake::calls()
            .into_iter()
            .filter(|(m, _)| m == "protocolRequest")
            .map(|(_, a)| serde_json::from_str(a[0].as_str().unwrap()).unwrap())
            .collect()
    }

    fn sent(request: &Value) -> Request {
        Request::decode(&b64_decode(request["requestB64"].as_str().unwrap()).unwrap()).unwrap()
    }

    fn args(extra: &Value) -> String {
        let mut a = json!({
            "config": hex::encode(REGISTRY),
            "bootstrapPeers": [BOOT],
            "zonePeerId": "G",
            "zoneMultiaddrs": [ZONE_ADDR],
        });
        for (k, v) in extra.as_object().into_iter().flatten() {
            if v.is_null() {
                a.as_object_mut().unwrap().remove(k);
            } else {
                a[k] = v.clone();
            }
        }
        a.to_string()
    }

    fn head_json_expected() -> Value {
        json!({ "lez_block_id": 90, "lez_timestamp_ms": 1_800_000_000_000u64, "root": "ee".repeat(32) })
    }

    #[test]
    fn the_preset_zone_service_answers_the_valid_roots() {
        network(&["D"], vec![("G", ready())]);
        let config = format!("0x{}", hex::encode(REGISTRY).to_uppercase());
        assert_eq!(
            roots(&args(&json!({ "config": config }))).unwrap(),
            json!({
                "roots": [
                    { "root": "08".repeat(32), "to_lez_block_id": 8, "has_removal": false },
                    { "root": "07".repeat(32), "to_lez_block_id": 7, "has_removal": true },
                ],
                "slashed_secrets": [],
                "head": head_json_expected(),
                "peer_id": "G",
                "discovered": false,
                "remembered": false,
            })
        );
        assert_eq!(
            lp::fake::methods(),
            ["createNode", "start", "protocolRequest"]
        );
        let asked = &requests()[0];
        assert_eq!(asked["peerId"], "G");
        assert_eq!(asked["multiaddrs"], json!([ZONE_ADDR]));
        let req = sent(asked);
        assert_eq!(
            (req.version, req.registry, req.query),
            (PROTOCOL_VERSION, REGISTRY, Query::Roots { window_size: 5 })
        );

        network(&[], vec![("G", ready())]);
        let one = roots(&args(&json!({ "windowSize": 1 }))).unwrap();
        assert_eq!(one["roots"].as_array().unwrap().len(), 1);
        assert_eq!(sent(&requests()[0]).query, Query::Roots { window_size: 1 });
        lp::fake::clear();
    }

    #[test]
    fn discovery_finds_a_service_scoped_by_the_registry() {
        network(&["A", "B"], vec![("B", ready())]);
        let found = roots(&args(
            &json!({ "zonePeerId": null, "zoneMultiaddrs": null }),
        ))
        .unwrap();
        assert_eq!(
            (&found["peer_id"], &found["discovered"]),
            (&json!("B"), &json!(true))
        );
        let disco: Vec<(String, Value)> = lp::fake::calls()
            .into_iter()
            .filter(|(m, _)| m.starts_with("disco"))
            .collect();
        assert_eq!(
            disco[0],
            ("discoRegisterInterest".to_owned(), json!([PROTOCOL_ID]))
        );
        let asked: Vec<Value> = requests().iter().map(|r| r["peerId"].clone()).collect();
        assert_eq!(asked, ["A", "B"]);

        // A preset that cannot be reached is followed by discovery.
        network(&["B"], vec![("B", ready())]);
        let found = roots(&args(&json!({}))).unwrap();
        assert_eq!(found["peer_id"], "B");
        let asked: Vec<Value> = requests().iter().map(|r| r["peerId"].clone()).collect();
        assert_eq!(asked, ["G", "B"]);
        lp::fake::clear();
    }

    #[test]
    fn a_merkle_proof_is_the_path_of_the_asked_leaf() {
        network(&[], vec![("G", ready())]);
        let mut bits = vec![0; 20];
        bits[0] = 1;
        bits[2] = 1;
        let elements: Vec<String> = (1..=20u8).map(|i| hex::encode([i; 32])).collect();
        assert_eq!(
            merkle_proof(&args(&json!({ "leafIndex": 5 }))).unwrap(),
            json!({
                "proof": {
                    "root": "08".repeat(32),
                    "to_lez_block_id": 8,
                    "rate_commitment": "9e".repeat(32),
                    "path_elements": elements,
                    "identity_path_index": bits,
                },
                "head": head_json_expected(),
                "peer_id": "G",
                "discovered": false,
                "remembered": false,
            })
        );
        assert_eq!(
            sent(&requests()[0]).query,
            Query::MerkleProof { leaf_index: 5 }
        );
        lp::fake::clear();
    }

    #[test]
    fn a_refusal_is_a_kind_naming_the_service_and_a_miss_says_why() {
        network(&[], vec![("G", pending())]);
        assert_eq!(
            roots(&args(&json!({}))).unwrap_err(),
            json!({
                "kind": "not_ready",
                "error": "the zone has no adopted root yet",
                "peer_id": "G",
                "discovered": false,
                "remembered": false,
                "head": head_json_expected(),
            })
        );
        network(&[], vec![("G", pending())]);
        assert_eq!(
            merkle_proof(&args(&json!({ "leafIndex": 5 }))).unwrap_err(),
            json!({
                "kind": "not_ready",
                "error": "no batch carries the leaf yet",
                "peer_id": "G",
                "discovered": false,
                "remembered": false,
            })
        );
        network(&[], vec![("G", removed())]);
        assert_eq!(
            merkle_proof(&args(&json!({ "leafIndex": 5 }))).unwrap_err(),
            json!({
                "kind": "unknown_membership",
                "error": "leaf 5 was removed",
                "peer_id": "G",
                "discovered": false,
                "remembered": false,
            })
        );

        network(&[], vec![]);
        assert_eq!(
            roots(&args(&json!({ "bootstrapPeers": null }))).unwrap_err(),
            json!({
                "kind": "no_provider",
                "error": format!("G: protocolRequest: dial failed; discovery unavailable: {NO_BOOTSTRAP_PEER}"),
                "discovery": "unavailable",
                "failed_peers": ["G"],
            })
        );
        network(&[], vec![]);
        let f = roots(&args(
            &json!({ "zonePeerId": null, "zoneMultiaddrs": null }),
        ))
        .unwrap_err();
        assert_eq!(
            (&f["kind"], &f["discovery"]),
            (&json!("no_provider"), &json!("none_advertising"))
        );
        network(&["A"], vec![]);
        assert_eq!(
            merkle_proof(&args(&json!({ "leafIndex": 5 }))).unwrap_err(),
            json!({
                "kind": "no_provider",
                "error": "no zone service answered: G: protocolRequest: dial failed; A: protocolRequest: dial failed",
                "discovery": "none_answered",
                "failed_peers": ["G", "A"],
            })
        );
        lp::fake::clear();
    }

    #[test]
    fn bad_arguments_are_refused_before_any_io() {
        lp::fake::install(Box::new(|_, m, _| Err(format!("unscripted {m}"))));
        for (extra, needle) in [
            (json!({ "config": null }), "needs config"),
            (json!({ "config": "nope" }), "config: account 'nope'"),
            (json!({ "windowSize": 0 }), "windowSize must be 1 to 64"),
            (json!({ "windowSize": 65 }), "windowSize must be 1 to 64"),
            (json!({ "windowSize": "5" }), "windowSize must be 1 to 64"),
            (json!({ "zoneMultiaddrs": null }), "go together"),
            (json!({ "zonePeerId": null }), "go together"),
            (json!({ "zoneMultiaddrs": [] }), "go together"),
            (
                json!({ "zoneMultiaddrs": ZONE_ADDR }),
                "zoneMultiaddrs must be an array",
            ),
            (
                json!({ "zoneMultiaddrs": [7] }),
                "zoneMultiaddrs must be multiaddr strings",
            ),
            (
                json!({ "bootstrapPeers": BOOT }),
                "bootstrapPeers must be an array",
            ),
        ] {
            let f = roots(&args(&extra)).unwrap_err();
            assert_eq!(f["kind"], "invalid_request", "{extra}: {f}");
            assert!(
                f["error"].as_str().unwrap().contains(needle),
                "{extra}: {f}"
            );
        }
        for (extra, needle) in [
            (json!({}), "leafIndex must be 0 to 1048575"),
            (
                json!({ "leafIndex": 1_048_576 }),
                "leafIndex must be 0 to 1048575",
            ),
            (json!({ "leafIndex": -1 }), "leafIndex must be 0 to 1048575"),
            (
                json!({ "leafIndex": 3, "config": "nope" }),
                "config: account 'nope'",
            ),
        ] {
            let f = merkle_proof(&args(&extra)).unwrap_err();
            assert_eq!(f["kind"], "invalid_request", "{extra}: {f}");
            assert!(
                f["error"].as_str().unwrap().contains(needle),
                "{extra}: {f}"
            );
        }
        assert!(roots("[").unwrap_err()["error"]
            .as_str()
            .unwrap()
            .starts_with("zone_roots args:"));
        assert!(lp::fake::calls().is_empty(), "{:?}", lp::fake::methods());
        lp::fake::clear();
    }

    fn without_preset(extra: &Value) -> String {
        let mut a = json!({ "zonePeerId": null, "zoneMultiaddrs": null });
        for (k, v) in extra.as_object().into_iter().flatten() {
            a[k] = v.clone();
        }
        args(&a)
    }

    fn asked() -> Vec<Value> {
        requests().iter().map(|r| r["peerId"].clone()).collect()
    }

    fn looked_up() -> bool {
        lp::fake::methods().iter().any(|m| m.starts_with("disco"))
    }

    fn by(found: &Value) -> (&Value, &Value, &Value) {
        (
            &found["peer_id"],
            &found["discovered"],
            &found["remembered"],
        )
    }

    #[test]
    fn the_service_that_answered_is_asked_next_without_discovery() {
        network(&["A", "B"], vec![("B", ready())]);
        let first = roots(&without_preset(&json!({}))).unwrap();
        assert_eq!(by(&first), (&json!("B"), &json!(true), &json!(false)));

        network(&["A", "B"], vec![("B", ready())]);
        let second = roots(&without_preset(&json!({}))).unwrap();
        assert_eq!(by(&second), (&json!("B"), &json!(false), &json!(true)));
        assert_eq!(second["roots"], first["roots"]);
        assert_eq!(
            lp::fake::methods(),
            ["createNode", "start", "protocolRequest"]
        );
        // At the addresses of B's discovery record.
        assert_eq!(requests()[0]["multiaddrs"], json!(["/ip4/127.0.0.1/tcp/2"]));

        // A refusal that fits the question is a usable answer: B stays remembered.
        network(&[], vec![("B", removed())]);
        let refused = merkle_proof(&without_preset(&json!({ "leafIndex": 5 }))).unwrap_err();
        assert_eq!(refused["kind"], "unknown_membership");
        assert_eq!(by(&refused), (&json!("B"), &json!(false), &json!(true)));
        network(&[], vec![("B", pending())]);
        let refused = roots(&without_preset(&json!({}))).unwrap_err();
        assert_eq!(refused["kind"], "not_ready");
        assert_eq!(by(&refused), (&json!("B"), &json!(false), &json!(true)));
        network(&[], vec![("B", ready())]);
        roots(&without_preset(&json!({}))).unwrap();
        assert_eq!(asked(), ["B"]);
        assert!(!looked_up());

        // B is remembered for its registry only.
        network(&["B"], vec![("B", ready())]);
        let other = without_preset(&json!({ "config": hex::encode([0x5B; 32]) }));
        let f = roots(&other).unwrap_err();
        assert_eq!(f["discovery"], "none_advertising");
        assert!(asked().is_empty());
        lp::fake::clear();
    }

    #[test]
    fn a_remembered_service_that_does_not_answer_is_replaced_through_discovery() {
        network(&["B"], vec![("B", ready())]);
        roots(&without_preset(&json!({}))).unwrap();

        // B is gone: it is asked, then discovery finds C within the same call.
        network(&["B", "C"], vec![("C", ready())]);
        let found = roots(&without_preset(&json!({}))).unwrap();
        assert_eq!(by(&found), (&json!("C"), &json!(true), &json!(false)));
        assert_eq!(asked(), ["B", "C"]);

        network(&["B", "C"], vec![("C", ready())]);
        let again = roots(&without_preset(&json!({}))).unwrap();
        assert_eq!(by(&again), (&json!("C"), &json!(false), &json!(true)));
        assert_eq!(asked(), ["C"]);
        assert!(!looked_up());

        // A call no service answers forgets C: the next one looks again.
        network(&[], vec![]);
        let f = roots(&without_preset(&json!({}))).unwrap_err();
        assert_eq!(
            (&f["kind"], &f["discovery"]),
            (&json!("no_provider"), &json!("none_advertising"))
        );
        assert!(
            f["error"]
                .as_str()
                .unwrap()
                .starts_with("C: protocolRequest: dial failed; "),
            "{f}"
        );
        network(&["B"], vec![("B", ready())]);
        let found = roots(&without_preset(&json!({}))).unwrap();
        assert_eq!(by(&found), (&json!("B"), &json!(true), &json!(false)));
        assert_eq!(asked(), ["B"]);
        lp::fake::clear();
    }

    #[test]
    fn a_preset_in_the_call_comes_before_the_remembered_service() {
        network(&["B"], vec![("B", ready())]);
        roots(&without_preset(&json!({}))).unwrap();

        network(&["B"], vec![("B", ready()), ("G", ready())]);
        let named = roots(&args(&json!({}))).unwrap();
        assert_eq!(by(&named), (&json!("G"), &json!(false), &json!(false)));
        assert_eq!(asked(), ["G"]);
        assert_eq!(requests()[0]["multiaddrs"], json!([ZONE_ADDR]));

        // G answered last, so G is the one remembered now.
        network(&["B"], vec![("B", ready()), ("G", ready())]);
        let next = roots(&without_preset(&json!({}))).unwrap();
        assert_eq!(by(&next), (&json!("G"), &json!(false), &json!(true)));
        assert_eq!(asked(), ["G"]);

        // A named preset that fails leaves another remembered service in place.
        network(&["B"], vec![("B", ready())]);
        let found = roots(&without_preset(&json!({}))).unwrap();
        assert_eq!(by(&found), (&json!("B"), &json!(true), &json!(false)));
        network(&[], vec![("B", ready())]);
        let f = roots(&args(&json!({ "zonePeerId": "H" }))).unwrap_err();
        assert_eq!(f["kind"], "no_provider");
        network(&[], vec![("B", ready())]);
        let kept = roots(&without_preset(&json!({}))).unwrap();
        assert_eq!(by(&kept), (&json!("B"), &json!(false), &json!(true)));
        lp::fake::clear();
    }

    #[test]
    fn a_worker_answers_within_its_budget_or_is_given_up() {
        assert_eq!(on_worker(Duration::from_secs(5), || 7), Ok(7));

        let started = Instant::now();
        let e = on_worker(Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_millis(500));
        })
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_millis(400));
        assert_eq!(e, "no zone service answered within 50 ms");
    }

    #[test]
    fn zone_roots_range_returns_historical_roots_and_slashed_secrets() {
        let mut z = ready();
        z.slashed_secrets = vec![[0xAB; 32]];
        network(&[], vec![("G", z)]);
        let got = roots_range(&args(&json!({
            "fromTimestampMs": 3_000,
            "toTimestampMs": 9_000,
            "leadingWindow": 5,
        })))
        .unwrap();
        assert_eq!(got["truncated"], false);
        assert_eq!(got["slashed_secrets"], json!(["ab".repeat(32)]));
        assert_eq!(got["roots"].as_array().unwrap().len(), 2);
        assert_eq!(got["roots"][0]["root"], "08".repeat(32));
        assert_eq!(got["roots"][1]["has_removal"], true);
        assert_eq!(
            sent(&requests()[0]).query,
            Query::RootsInRange {
                from_timestamp_ms: 3_000,
                to_timestamp_ms: 9_000,
                leading_window: 5,
            }
        );

        let bad = roots_range(&args(&json!({
            "fromTimestampMs": 9_000,
            "toTimestampMs": 3_000,
        })))
        .unwrap_err();
        assert_eq!(bad["kind"], "invalid_request");
        lp::fake::clear();
    }
}
