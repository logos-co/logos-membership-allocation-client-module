use membership_allocation_action::{
    self as action, commitment_refusal, Grant, ACTION_KIND, AUTH_DOMAIN, CODEC, COMMITMENT_LEN,
};
use paymaster_client::{self as engine, ClientAction, Route};
use paymaster_wire::canonical_account;
use paymaster_wire::envelope::SponsorRequest;
use serde_json::{json, Value};

use crate::lp;

const PEER_KEY: &str = "allocatorPeerId";
const PEER_INFO_TIMEOUT_MS: i32 = 10_000;

struct Membership<'a> {
    commitment_hex: &'a str,
    registry: Option<&'a str>,
}

impl ClientAction for Membership<'_> {
    const CODEC: &'static str = CODEC;
    const PROVIDER: &'static str = "allocator";

    fn grant(&self, result: &[u8], peer_id: &str) -> Result<Value, String> {
        let grant = Grant::decode(result)?;
        if let Some(want) = self.registry {
            if !grant.registry.eq_ignore_ascii_case(want) {
                return Err(format!(
                    "allocator registered on {}, not the requested {want}",
                    grant.registry
                ));
            }
        }
        let mut out = json!({
            "leaf_index": grant.leaf_index,
            "id_commitment": self.commitment_hex,
            "config_account": grant.registry,
            PEER_KEY: peer_id,
        });
        if !grant.tx_hash.is_empty() {
            out["tx_hash"] = json!(grant.tx_hash);
        }
        Ok(out)
    }
}

pub(crate) fn failed(kind: &str, error: impl Into<String>) -> Value {
    json!({ "kind": kind, "error": error.into() })
}

pub(crate) fn invalid(error: impl Into<String>) -> Value {
    failed("invalid_request", error)
}

pub(crate) fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn multiaddrs(args: &Value, key: &str) -> Result<Option<Vec<String>>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(addrs)) => addrs
            .iter()
            .map(|addr| {
                addr.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| invalid(format!("{key} must be multiaddr strings")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(invalid(format!("{key} must be an array"))),
    }
}

pub(crate) fn bootstrap_peers(args: &Value) -> Result<Vec<String>, Value> {
    multiaddrs(args, "bootstrapPeers").map(Option::unwrap_or_default)
}

pub fn discover(args_json: &str) -> Result<Value, Value> {
    let a: Value =
        serde_json::from_str(args_json).map_err(|e| invalid(format!("discover args: {e}")))?;
    let registry =
        text(&a, "config").ok_or_else(|| invalid("discover needs config (the registry)"))?;
    let registry = canonical_account(registry).map_err(|e| invalid(format!("config: {e}")))?;
    let auth_type = a.get("authType").and_then(Value::as_str).unwrap_or("");
    let peers = bootstrap_peers(&a)?;
    engine::discover::<Membership<'_>>(&registry, auth_type, &peers)
        .map_err(|e| failed("no_provider", e))
}

pub fn peer_id() -> Result<Value, Value> {
    engine::bring_node_up(&[]).map_err(|e| failed("failed", e))?;
    let info = lp::call_node("peerInfo", &json!([]), PEER_INFO_TIMEOUT_MS)
        .map_err(|e| failed("failed", e))?;
    match info.get("peerId").and_then(Value::as_str) {
        Some(peer_id) if !peer_id.is_empty() => Ok(json!({ "peerId": peer_id })),
        _ => Err(failed("failed", "peerInfo carried no peerId")),
    }
}

struct PreparedSubmit {
    commitment_hex: String,
    commitment_bytes: [u8; COMMITMENT_LEN],
    discover: bool,
    configured: Option<(String, String)>,
    peers: Vec<String>,
    found: Option<Vec<engine::Candidate>>,
    req: SponsorRequest,
}

fn parse_commitment(a: &Value, verb: &str) -> Result<(String, [u8; COMMITMENT_LEN]), Value> {
    let commitment_hex = text(a, "identityCommitment")
        .ok_or_else(|| invalid(format!("{verb} needs identityCommitment")))?
        .trim_start_matches("0x")
        .to_lowercase();
    let commitment = hex::decode(&commitment_hex)
        .map_err(|e| invalid(format!("identityCommitment hex: {e}")))?;
    if let Some(why) = commitment_refusal(&commitment) {
        return Err(invalid(why));
    }
    let mut commitment_bytes = [0u8; COMMITMENT_LEN];
    commitment_bytes.copy_from_slice(&commitment);
    Ok((commitment_hex, commitment_bytes))
}

fn prepare_submit(args_json: &str, verb: &str) -> Result<PreparedSubmit, Value> {
    let a: Value =
        serde_json::from_str(args_json).map_err(|e| invalid(format!("{verb} args: {e}")))?;
    let configured = match (text(&a, "allocatorPeerId"), text(&a, "allocatorMultiaddr")) {
        (Some(p), Some(m)) => Some((p.to_owned(), m.to_owned())),
        (None, None) => None,
        _ => {
            return Err(invalid(
                "allocatorPeerId and allocatorMultiaddr go together",
            ))
        }
    };
    let discover = match a.get("discover") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(invalid("discover must be a boolean")),
    };
    if !discover && configured.is_none() {
        return Err(invalid(format!(
            "{verb} needs discover or allocatorPeerId+allocatorMultiaddr"
        )));
    }
    let found = match a.get("candidates") {
        None | Some(Value::Null) => None,
        Some(Value::Array(listed)) if !listed.is_empty() => Some(
            listed
                .iter()
                .map(engine::Candidate::from_json)
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| invalid("candidates must be {peerId, addrs} objects"))?,
        ),
        Some(_) => return Err(invalid("candidates must be a non-empty array")),
    };
    if found.is_some() && !discover {
        return Err(invalid(
            "candidates come from discovery: they need discover",
        ));
    }
    let peers = bootstrap_peers(&a)?;
    let registry = match text(&a, "config") {
        Some(c) => Some(canonical_account(c).map_err(|e| invalid(format!("config: {e}")))?),
        None => None,
    };
    if found.is_some() && registry.is_none() {
        return Err(invalid(
            "candidates need config (the registry they were discovered for)",
        ));
    }
    if discover && registry.is_none() && configured.is_none() {
        return Err(invalid(
            "discovery needs config (the registry); name one or configure allocatorPeerId+allocatorMultiaddr",
        ));
    }

    let (commitment_hex, commitment_bytes) = parse_commitment(&a, verb)?;
    let rate = a.get("rate").and_then(Value::as_u64).filter(|r| *r > 0);

    let mut req = SponsorRequest {
        request_id: format!("membership-{}", &commitment_hex[..16]),
        authentication_type: Vec::new(),
        authentication_payload: Vec::new(),
        action_kind: ACTION_KIND.to_owned(),
        action: action::encode(&commitment_bytes, rate),
        scope: registry,
        async_submit: true,
        query_job_id: None,
    };
    let (auth_type, auth_payload) = engine::auth_payload(&a, AUTH_DOMAIN, &req.action_digest())
        .map_err(|e| {
            let kind = match (text(&a, "authProvider"), text(&a, "authPayload")) {
                (Some(_), None) if text(&a, "authType").is_some() => "auth_failed",
                _ => "invalid_request",
            };
            failed(kind, e)
        })?;
    req.authentication_type = auth_type.as_bytes().to_vec();
    req.authentication_payload = auth_payload;

    Ok(PreparedSubmit {
        commitment_hex,
        commitment_bytes,
        discover,
        configured,
        peers,
        found,
        req,
    })
}

fn annotate_accepted(mut out: Value, commitment_hex: &str, scope: Option<&str>) -> Value {
    if let Some(obj) = out.as_object_mut() {
        obj.insert("id_commitment".to_owned(), json!(commitment_hex));
        if let Some(reg) = scope {
            obj.insert("config_account".to_owned(), json!(reg));
        }
    }
    out
}

pub fn request(args_json: &str) -> Result<Value, Value> {
    let prepared = prepare_submit(args_json, "request")?;
    let configured = prepared
        .configured
        .as_ref()
        .map(|(p, m)| (p.as_str(), m.as_str()));
    let route = Route {
        discover: prepared.discover,
        configured,
        spread: prepared.commitment_bytes[0] as usize,
        bootstrap_peers: &prepared.peers,
        found: prepared.found.as_deref(),
    };
    engine::request(
        &Membership {
            commitment_hex: &prepared.commitment_hex,
            registry: prepared.req.scope.as_deref(),
        },
        &route,
        &prepared.req,
    )
    .map_err(|f| f.json(PEER_KEY))
}

pub fn submit(args_json: &str) -> Result<Value, Value> {
    let prepared = prepare_submit(args_json, "submit")?;
    let configured = prepared
        .configured
        .as_ref()
        .map(|(p, m)| (p.as_str(), m.as_str()));
    let route = Route {
        discover: prepared.discover,
        configured,
        spread: prepared.commitment_bytes[0] as usize,
        bootstrap_peers: &prepared.peers,
        found: prepared.found.as_deref(),
    };
    let outcome = engine::submit(
        &Membership {
            commitment_hex: &prepared.commitment_hex,
            registry: prepared.req.scope.as_deref(),
        },
        &route,
        &prepared.req,
    )
    .map_err(|f| f.json(PEER_KEY))?;
    Ok(match outcome {
        engine::Submission::Granted(_) => outcome.into_json(PEER_KEY),
        engine::Submission::Accepted(_) => annotate_accepted(
            outcome.into_json(PEER_KEY),
            &prepared.commitment_hex,
            prepared.req.scope.as_deref(),
        ),
    })
}

fn status_addrs(a: &Value) -> Result<Vec<String>, Value> {
    if let Some(addrs) = multiaddrs(a, "allocatorMultiaddrs")? {
        if addrs.is_empty() {
            return Err(invalid("allocatorMultiaddrs must not be empty"));
        }
        return Ok(addrs);
    }
    if let Some(addrs) = multiaddrs(a, "addrs")? {
        if addrs.is_empty() {
            return Err(invalid("addrs must not be empty"));
        }
        return Ok(addrs);
    }
    if let Some(single) = text(a, "allocatorMultiaddr") {
        return Ok(vec![single.to_owned()]);
    }
    Err(invalid(
        "status needs allocatorMultiaddrs (or addrs / allocatorMultiaddr)",
    ))
}

pub fn status(args_json: &str) -> Result<Value, Value> {
    let a: Value =
        serde_json::from_str(args_json).map_err(|e| invalid(format!("status args: {e}")))?;
    let peer_id =
        text(&a, "allocatorPeerId").ok_or_else(|| invalid("status needs allocatorPeerId"))?;
    let addrs = status_addrs(&a)?;
    let discovered = match a.get("discovered") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(invalid("discovered must be a boolean")),
    };
    let peers = bootstrap_peers(&a)?;
    let registry = match text(&a, "config") {
        Some(c) => Some(canonical_account(c).map_err(|e| invalid(format!("config: {e}")))?),
        None => None,
    };
    let (commitment_hex, commitment_bytes) = parse_commitment(&a, "status")?;
    let rate = a.get("rate").and_then(Value::as_u64).filter(|r| *r > 0);
    let req = SponsorRequest {
        request_id: format!("status-{}", &commitment_hex[..16]),
        authentication_type: Vec::new(),
        authentication_payload: Vec::new(),
        action_kind: ACTION_KIND.to_owned(),
        action: action::encode(&commitment_bytes, rate),
        scope: registry,
        async_submit: false,
        query_job_id: None,
    };
    let job_id = match text(&a, "jobId") {
        Some(j) => j.to_owned(),
        None => req.job_id(),
    };
    let outcome = engine::query_status(
        &Membership {
            commitment_hex: &commitment_hex,
            registry: req.scope.as_deref(),
        },
        peer_id,
        &addrs,
        discovered,
        &peers,
        &req,
        &job_id,
    )
    .map_err(|f| f.json(PEER_KEY))?;
    Ok(match outcome {
        engine::JobStatus::Granted(_) => outcome.into_json(PEER_KEY, peer_id, discovered),
        engine::JobStatus::Accepted(_) => annotate_accepted(
            outcome.into_json(PEER_KEY, peer_id, discovered),
            &commitment_hex,
            req.scope.as_deref(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use paymaster_wire::envelope::{SponsorResponse, Status};
    use paymaster_wire::service_data;

    use super::*;
    use crate::lp::b64;

    fn canonical() -> String {
        format!("{}0a", "ab".repeat(31))
    }

    fn registry() -> String {
        hex::encode([0xd; 32])
    }

    fn args(extra: &Value) -> String {
        let mut a = json!({
            "identityCommitment": canonical(),
            "rate": 100,
            "discover": false,
            "allocatorPeerId": "G",
            "allocatorMultiaddr": "/ip4/127.0.0.1/tcp/1",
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

    const PEER: &str = "/dns4/a.example/tcp/30303/p2p/PeerA";

    fn discovering(extra: &Value) -> String {
        let mut a = json!({
            "identityCommitment": canonical(),
            "config": registry(),
            "bootstrapPeers": [PEER],
        });
        for (k, v) in extra.as_object().into_iter().flatten() {
            a[k] = v.clone();
        }
        a.to_string()
    }

    type Answer = fn(&SponsorRequest) -> Result<SponsorResponse, String>;

    fn scripted(peers: usize, records: Value, answer: Answer) {
        lp::fake::install(Box::new(move |_, method, a| match method {
            "createNode" | "start" => Ok(json!(true)),
            "discoRegisterInterest" => Ok(json!(true)),
            "connectedPeers" => Ok(json!((0..peers)
                .map(|i| format!("P{i}"))
                .collect::<Vec<_>>())),
            "discoLookup" => Ok(records.clone()),
            "protocolRequest" => {
                let pr: Value = serde_json::from_str(a[0].as_str().unwrap()).unwrap();
                assert_eq!(pr["proto"], CODEC);
                let frame = lp::b64_decode(pr["requestB64"].as_str().unwrap()).unwrap();
                let req = SponsorRequest::decode(&frame).unwrap();
                answer(&req).map(|resp| json!({ "responseB64": b64(&resp.encode()) }))
            }
            auth_vector::PRODUCE_METHOD => {
                let req: Value = serde_json::from_str(a[0].as_str().unwrap()).unwrap();
                assert_eq!(req["domain"], AUTH_DOMAIN);
                Ok(json!({ "payload_hex": "c0de" }))
            }
            m => Err(format!("unscripted {m}")),
        }));
    }

    fn advertising(peer: &str, auth_type: &str) -> Value {
        let data = service_data(&[(registry().as_str(), auth_type)]).unwrap();
        json!([{ "peerId": peer, "seqNo": 1, "addrs": ["/ip4/127.0.0.1/tcp/1"],
                 "services": [{ "id": CODEC, "data": b64(data.as_bytes()) }] }])
    }

    fn reply(req: &SponsorRequest, status: Status, message: Option<&str>) -> SponsorResponse {
        SponsorResponse {
            request_id: req.request_id.clone(),
            status,
            message: message.map(str::to_owned),
            result: None,
            code: None,
            ..Default::default()
        }
    }

    fn granting(req: &SponsorRequest) -> Result<SponsorResponse, String> {
        assert_eq!(req.action_kind, ACTION_KIND);
        let (commitment, rate) = action::split(&req.action).unwrap();
        assert_eq!(hex::encode(commitment), canonical());
        assert!(matches!(rate, None | Some(100)), "{rate:?}");
        Ok(SponsorResponse {
            result: Some(
                Grant {
                    leaf_index: 4,
                    tx_hash: "7e".into(),
                    registry: req.scope.clone().unwrap_or_else(registry),
                }
                .encode(),
            ),
            ..reply(req, Status::Granted, None)
        })
    }

    fn granting_elsewhere(req: &SponsorRequest) -> Result<SponsorResponse, String> {
        Ok(SponsorResponse {
            result: Some(
                Grant {
                    leaf_index: 1,
                    tx_hash: String::new(),
                    registry: "bb".repeat(32),
                }
                .encode(),
            ),
            ..reply(req, Status::Granted, None)
        })
    }

    fn refusing(req: &SponsorRequest) -> Result<SponsorResponse, String> {
        Ok(SponsorResponse {
            code: Some("credential_used".into()),
            ..reply(req, Status::Refused, Some("credential already used: x"))
        })
    }

    fn not_submitting(req: &SponsorRequest) -> Result<SponsorResponse, String> {
        Ok(reply(
            req,
            Status::NotSubmitted,
            Some("register_member refused: insufficient_balance"),
        ))
    }

    fn unconfirming(req: &SponsorRequest) -> Result<SponsorResponse, String> {
        Ok(reply(req, Status::Unconfirmed, Some("not on chain")))
    }

    fn undialable(_: &SponsorRequest) -> Result<SponsorResponse, String> {
        Err("protocolRequest: dial failed".into())
    }

    fn read_timed_out(_: &SponsorRequest) -> Result<SponsorResponse, String> {
        Err(
            "protocolRequest: read failed: Failed to read LP from stream: timeout (355000ms limit)"
                .into(),
        )
    }

    #[test]
    fn bad_arguments_are_refused_before_any_io() {
        lp::fake::install(Box::new(|_, m, _| Err(format!("unscripted {m}"))));
        for (extra, needle) in [
            (
                json!({ "identityCommitment": "ff".repeat(32) }),
                "invalid_commitment: not a BN254",
            ),
            (
                json!({ "identityCommitment": "00".repeat(32) }),
                "invalid_commitment: zero",
            ),
            (json!({ "identityCommitment": "ab".repeat(31) }), "32 bytes"),
            (
                json!({ "identityCommitment": "zz" }),
                "identityCommitment hex",
            ),
            (
                json!({ "identityCommitment": null }),
                "needs identityCommitment",
            ),
            (json!({ "config": "nope" }), "config: account 'nope'"),
            (json!({ "allocatorMultiaddr": null }), "go together"),
            (
                json!({ "allocatorPeerId": null, "allocatorMultiaddr": null }),
                "needs discover or allocatorPeerId",
            ),
            (
                json!({ "discover": true, "allocatorPeerId": null, "allocatorMultiaddr": null }),
                "discovery needs config",
            ),
            (json!({ "discover": "no" }), "discover must be a boolean"),
            (
                json!({ "bootstrapPeers": "/ip4/10.0.0.2/tcp/1/p2p/P" }),
                "bootstrapPeers must be an array",
            ),
            (
                json!({ "bootstrapPeers": ["/ip4/10.0.0.2/tcp/1/p2p/P", 7] }),
                "bootstrapPeers must be multiaddr strings",
            ),
            (
                json!({ "authType": "t", "authPayload": "aa", "authProvider": "m" }),
                "mutually exclusive",
            ),
            (json!({ "authPayload": "aa" }), "need an explicit authType"),
            (json!({ "authProvider": "m" }), "need an explicit authType"),
            (
                json!({ "authType": "t", "authPayload": "zz" }),
                "authPayload hex",
            ),
            (
                json!({ "candidates": [{ "peerId": "A", "addrs": ["/m"] }] }),
                "they need discover",
            ),
            (
                json!({ "discover": true, "candidates": "A" }),
                "candidates must be a non-empty array",
            ),
            (
                json!({ "discover": true, "candidates": [] }),
                "candidates must be a non-empty array",
            ),
            (
                json!({ "discover": true, "candidates": [{ "peerId": "A" }] }),
                "candidates must be {peerId, addrs} objects",
            ),
            (
                json!({ "discover": true, "candidates": [{ "peerId": "A", "addrs": ["/m"] }] }),
                "candidates need config",
            ),
        ] {
            let f = request(&args(&extra)).unwrap_err();
            assert_eq!(f["kind"], "invalid_request", "{extra}: {f}");
            assert!(
                f["error"].as_str().unwrap().contains(needle),
                "{extra}: {f}"
            );
        }
        assert!(lp::fake::calls().is_empty(), "{:?}", lp::fake::methods());
        let f = discover("{}").unwrap_err();
        assert_eq!(f["kind"], "invalid_request");
        assert!(f["error"]
            .as_str()
            .unwrap()
            .contains("discover needs config"));
        assert!(discover(r#"{"config":"nope"}"#).unwrap_err()["error"]
            .as_str()
            .unwrap()
            .contains("config: account 'nope'"));
        lp::fake::clear();
    }

    #[test]
    fn a_grant_names_the_leaf_the_registry_and_the_allocator() {
        scripted(1, json!([]), granting);
        assert_eq!(
            request(&args(&json!({
                "identityCommitment": format!("0x{}", canonical().to_uppercase()),
                "config": registry().to_uppercase(),
            })))
            .unwrap(),
            json!({
                "leaf_index": 4,
                "id_commitment": canonical(),
                "config_account": registry(),
                "tx_hash": "7e",
                "allocatorPeerId": "G",
                "discovered": false,
            })
        );
        fn peer_any(req: &SponsorRequest) -> Result<SponsorResponse, String> {
            assert_eq!(req.authentication_type, b"peer-any");
            assert!(req.authentication_payload.is_empty());
            granting(req)
        }
        scripted(1, advertising("A", "peer-any"), peer_any);
        let granted = request(&discovering(&json!({ "authType": "peer-any" }))).unwrap();
        assert_eq!(granted["allocatorPeerId"], "A");
        assert_eq!(granted["discovered"], true);
        fn produced(req: &SponsorRequest) -> Result<SponsorResponse, String> {
            assert_eq!(req.authentication_payload, [0xc0, 0xde]);
            granting(req)
        }
        scripted(1, json!([]), produced);
        request(&args(&json!({ "authType": "t", "authProvider": "signer" }))).unwrap();
        scripted(1, json!([]), granting);
        assert_eq!(
            request(&args(&json!({}))).unwrap()["config_account"],
            registry()
        );
        lp::fake::clear();
    }

    #[test]
    fn candidates_of_a_discover_reply_are_asked_without_a_lookup() {
        scripted(1, advertising("X", "peer-any"), granting);
        let candidates = json!([{ "peerId": "A", "addrs": ["/ip4/127.0.0.1/tcp/1"] }]);
        let granted = request(&discovering(
            &json!({ "authType": "peer-any", "candidates": candidates }),
        ))
        .unwrap();
        assert_eq!(granted["allocatorPeerId"], "A");
        assert_eq!(granted["discovered"], true);
        assert_eq!(
            lp::fake::methods(),
            ["createNode", "start", "protocolRequest"]
        );
        lp::fake::clear();
    }

    #[test]
    fn a_failure_says_what_happened_in_a_field() {
        scripted(1, json!([]), refusing);
        assert_eq!(
            request(&args(&json!({}))).unwrap_err(),
            json!({
                "kind": "refused",
                "reason": "credential_used",
                "error": "credential already used: x",
                "allocatorPeerId": "G",
                "discovered": false,
            })
        );

        scripted(1, json!([]), not_submitting);
        let f = request(&args(&json!({}))).unwrap_err();
        assert_eq!(f["kind"], "not_submitted", "{f}");
        assert_eq!(f["allocatorPeerId"], "G");

        scripted(1, advertising("A", ""), unconfirming);
        assert_eq!(
            request(&discovering(&json!({}))).unwrap_err(),
            json!({
                "kind": "unconfirmed",
                "error": "A: not on chain",
                "allocatorPeerId": "A",
                "discovered": true,
                "unconfirmed": true,
            })
        );

        scripted(1, json!([]), granting_elsewhere);
        let f = request(&args(&json!({ "config": registry() }))).unwrap_err();
        assert_eq!(f["kind"], "failed", "{f}");
        assert_eq!(
            f["error"],
            format!(
                "allocator registered on {}, not the requested {}",
                "bb".repeat(32),
                registry()
            )
        );

        scripted(1, advertising("A", ""), undialable);
        assert_eq!(
            request(&discovering(&json!({}))).unwrap_err(),
            json!({
                "kind": "no_provider",
                "error": "no allocator granted and none is configured: A: protocolRequest: dial failed",
            })
        );

        scripted(1, advertising("A", ""), read_timed_out);
        assert_eq!(
            request(&discovering(&json!({}))).unwrap_err(),
            json!({
                "kind": "unconfirmed",
                "reason": "timeout",
                "unconfirmed": true,
                "error": "A: protocolRequest: read failed: Failed to read LP from stream: timeout (355000ms limit)",
            })
        );
        lp::fake::install(Box::new(|_, m, _| Err(format!("{m}: libp2p down"))));
        let f = request(&discovering(&json!({}))).unwrap_err();
        assert_eq!(f["discovery"], "unavailable");
        assert_eq!(
            discover(&discovering(&json!({}))).unwrap_err()["kind"],
            "no_provider"
        );

        let f = request(&args(&json!({ "authType": "t", "authProvider": "signer" }))).unwrap_err();
        assert_eq!(f["kind"], "auth_failed", "{f}");
        lp::fake::clear();
    }

    #[test]
    fn the_peer_id_is_read_from_a_node_brought_up_without_peers() {
        lp::fake::install(Box::new(|_, method, _| match method {
            "createNode" | "start" => Ok(json!(true)),
            "peerInfo" => Ok(json!({ "peerId": "16Uiu2Own", "addrs": ["/ip4/127.0.0.1/tcp/5"] })),
            m => Err(format!("unscripted {m}")),
        }));
        assert_eq!(peer_id().unwrap(), json!({ "peerId": "16Uiu2Own" }));
        assert_eq!(lp::fake::methods(), ["createNode", "start", "peerInfo"]);
        let config: Value =
            serde_json::from_str(lp::fake::calls()[0].1[0].as_str().unwrap()).unwrap();
        assert_eq!(config, json!({ "bootstrapNodes": [] }));

        lp::fake::install(Box::new(|_, m, _| Err(format!("{m}: no node"))));
        assert_eq!(
            peer_id().unwrap_err(),
            json!({ "kind": "failed", "error": "createNode: no node" })
        );
        lp::fake::clear();
    }

    #[test]
    fn bootstrap_peers_bring_the_node_up_before_discovery() {
        let peers = json!(["/dns4/a.example/tcp/30303/p2p/PeerA"]);
        lp::fake::install(Box::new(move |_, method, _| match method {
            "createNode" | "start" | "discoRegisterInterest" => Ok(json!(true)),
            "connectedPeers" => Ok(json!(["P0"])),
            "discoLookup" => Ok(advertising("A", "peer-any")),
            m => Err(format!("unscripted {m}")),
        }));
        let found = discover(
            &json!({ "config": registry(), "authType": "peer-any", "bootstrapPeers": peers })
                .to_string(),
        )
        .unwrap();
        assert_eq!(found["candidates"][0]["peerId"], "A");
        let calls = lp::fake::calls();
        assert_eq!(
            lp::fake::methods()[..3],
            ["createNode", "start", "discoRegisterInterest"]
        );
        let config: Value = serde_json::from_str(calls[0].1[0].as_str().unwrap()).unwrap();
        assert_eq!(
            config["bootstrapNodes"],
            json!([{ "peerId": "PeerA", "addrs": ["/dns4/a.example/tcp/30303"] }])
        );
        assert_eq!(config.as_object().unwrap().len(), 1);

        lp::fake::install(Box::new(|_, method, _| match method {
            "createNode" => Err("createNode: node already created".into()),
            "start" | "discoRegisterInterest" => Ok(json!(true)),
            "connectedPeers" => Ok(json!([])),
            m => Err(format!("unscripted {m}")),
        }));
        let f = request(&discovering(&json!({ "bootstrapPeers": peers }))).unwrap_err();
        assert_eq!(f["kind"], "no_provider", "{f}");
        assert_eq!(f["discovery"], "not_joined");
        assert_eq!(lp::fake::methods()[..2], ["createNode", "start"]);

        lp::fake::install(Box::new(|_, m, _| Err(format!("unscripted {m}"))));
        let f = request(&discovering(&json!({ "bootstrapPeers": [] }))).unwrap_err();
        assert_eq!(f["discovery"], "unavailable");
        assert!(lp::fake::methods().is_empty());
        lp::fake::clear();
    }

    #[test]
    fn discover_lists_the_allocators_advertising_the_pair() {
        scripted(1, advertising("A", "peer-any"), granting);
        assert_eq!(
            discover(
                &json!({ "config": registry(), "authType": "peer-any", "bootstrapPeers": [PEER] })
                    .to_string()
            )
            .unwrap(),
            json!({
                "serviceId": CODEC,
                "candidates": [{ "peerId": "A", "addrs": ["/ip4/127.0.0.1/tcp/1"] }],
                "joined": true,
                "peers": 1,
            })
        );
        assert_eq!(
            discover(&json!({ "config": registry(), "bootstrapPeers": [PEER] }).to_string())
                .unwrap()["candidates"],
            json!([])
        );
        lp::fake::clear();
    }

    #[test]
    fn submit_and_status_drive_two_phase_allocation_without_reproducing_auth() {
        let polls = std::sync::atomic::AtomicUsize::new(0);
        let auth_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let auth_calls_cb = std::sync::Arc::clone(&auth_calls);

        lp::fake::install(Box::new(move |_, method, a| match method {
            "createNode" | "start" | "discoRegisterInterest" => Ok(json!(true)),
            "connectedPeers" => Ok(json!(["P0"])),
            "discoLookup" => Ok(advertising("A", "t")),
            auth_vector::PRODUCE_METHOD => {
                auth_calls_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(json!({ "payload_hex": "c0de" }))
            }
            "protocolRequest" => {
                let pr: Value = serde_json::from_str(a[0].as_str().unwrap()).unwrap();
                let frame = lp::b64_decode(pr["requestB64"].as_str().unwrap()).unwrap();
                let req = SponsorRequest::decode(&frame).unwrap();
                let resp = if let Some(job_id) = req.query_job_id.clone() {
                    assert!(req.authentication_type.is_empty());
                    assert!(req.authentication_payload.is_empty());
                    let n = polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if n == 0 {
                        SponsorResponse {
                            request_id: req.request_id,
                            status: Status::Accepted,
                            job_id: Some(job_id),
                            poll_after_ms: Some(1_500),
                            stage: Some("submitted".into()),
                            tx_hash: Some("deadbeef".into()),
                            ..Default::default()
                        }
                    } else {
                        SponsorResponse {
                            result: Some(
                                Grant {
                                    leaf_index: 9,
                                    tx_hash: "deadbeef".into(),
                                    registry: registry(),
                                }
                                .encode(),
                            ),
                            ..reply(&req, Status::Granted, None)
                        }
                    }
                } else {
                    assert!(req.async_submit);
                    assert_eq!(req.authentication_payload, [0xc0, 0xde]);
                    SponsorResponse {
                        request_id: req.request_id.clone(),
                        status: Status::Accepted,
                        job_id: Some(req.job_id()),
                        poll_after_ms: Some(2_000),
                        stage: Some("queued".into()),
                        ..Default::default()
                    }
                };
                Ok(json!({ "responseB64": b64(&resp.encode()) }))
            }
            m => Err(format!("unscripted {m}")),
        }));

        let submitted = submit(&discovering(&json!({
            "authType": "t",
            "authProvider": "signer",
        })))
        .unwrap();
        assert_eq!(submitted["status"], "accepted");
        assert_eq!(submitted["allocatorPeerId"], "A");
        assert_eq!(submitted["discovered"], true);
        assert_eq!(submitted["id_commitment"], canonical());
        assert_eq!(submitted["config_account"], registry());
        assert_eq!(submitted["stage"], "queued");
        assert_eq!(auth_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let status_args = json!({
            "identityCommitment": canonical(),
            "config": registry(),
            "jobId": submitted["jobId"],
            "allocatorPeerId": submitted["allocatorPeerId"],
            "addrs": submitted["addrs"],
            "discovered": submitted["discovered"],
            "bootstrapPeers": [PEER],
        })
        .to_string();

        let first = status(&status_args).unwrap();
        assert_eq!(first["status"], "accepted");
        assert_eq!(first["stage"], "submitted");
        assert_eq!(first["txHash"], "deadbeef");
        assert_eq!(first["pollAfterMs"], 1_500);

        let second = status(&status_args).unwrap();
        assert_eq!(
            second,
            json!({
                "status": "granted",
                "leaf_index": 9,
                "id_commitment": canonical(),
                "config_account": registry(),
                "tx_hash": "deadbeef",
                "allocatorPeerId": "A",
                "discovered": true,
            })
        );
        assert_eq!(auth_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        assert_eq!(
            status(r#"{"identityCommitment":"00"}"#).unwrap_err()["kind"],
            "invalid_request"
        );
        assert_eq!(
            status(&json!({
                "identityCommitment": canonical(),
                "allocatorPeerId": "A",
                "addrs": [],
            }).to_string())
            .unwrap_err()["kind"],
            "invalid_request"
        );
        lp::fake::clear();
    }

    #[test]
    fn circuit_relay_multiaddrs_are_forwarded_verbatim_to_protocol_request() {
        let relayed_full = "/ip4/203.0.113.1/tcp/4001/p2p/16Uiu2Relay/p2p-circuit/p2p/16Uiu2Gifter";
        let relayed_dns = "/dns4/relay.example/tcp/4001/p2p/16Uiu2Relay/p2p-circuit";

        assert_eq!(
            multiaddrs(&json!({ "addrs": [relayed_full, relayed_dns] }), "addrs").unwrap(),
            Some(vec![relayed_full.to_owned(), relayed_dns.to_owned()])
        );

        let data = service_data(&[(registry().as_str(), "peer-any")]).unwrap();
        let records = json!([{
            "peerId": "16Uiu2Gifter",
            "seqNo": 1,
            "addrs": [relayed_full, relayed_dns],
            "services": [{ "id": CODEC, "data": b64(data.as_bytes()) }],
        }]);

        scripted(1, records.clone(), granting);
        let found = discover(
            &json!({ "config": registry(), "authType": "peer-any", "bootstrapPeers": [PEER] })
                .to_string(),
        )
        .unwrap();
        assert_eq!(
            found["candidates"],
            json!([{ "peerId": "16Uiu2Gifter", "addrs": [relayed_full, relayed_dns] }])
        );

        scripted(1, records, granting);
        let granted = request(&discovering(&json!({
            "authType": "peer-any",
            "candidates": found["candidates"],
        })))
        .unwrap();
        assert_eq!(granted["allocatorPeerId"], "16Uiu2Gifter");
        assert_eq!(granted["discovered"], true);
        let pr_call = lp::fake::calls()
            .into_iter()
            .find(|(m, _)| m == "protocolRequest")
            .unwrap();
        let pr: Value = serde_json::from_str(pr_call.1[0].as_str().unwrap()).unwrap();
        assert_eq!(pr["peerId"], "16Uiu2Gifter");
        assert_eq!(pr["multiaddrs"], json!([relayed_full, relayed_dns]));

        scripted(1, json!([]), granting);
        let granted = request(&args(&json!({
            "allocatorPeerId": "16Uiu2Gifter",
            "allocatorMultiaddr": relayed_full,
        })))
        .unwrap();
        assert_eq!(granted["allocatorPeerId"], "16Uiu2Gifter");
        let pr_call = lp::fake::calls()
            .into_iter()
            .find(|(m, _)| m == "protocolRequest")
            .unwrap();
        let pr: Value = serde_json::from_str(pr_call.1[0].as_str().unwrap()).unwrap();
        assert_eq!(pr["multiaddrs"], json!([relayed_full]));
        lp::fake::clear();
    }
}
