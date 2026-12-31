use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Value};

// The last argument is how long the caller waits, in ms; 0 leaves it to the shim.
pub type Shim = Arc<dyn Fn(&str, &Value, i32) -> Result<Value, String> + Send + Sync>;

pub struct Keeper {
    shim: Shim,
    // The bootstrap nodes of the node that is up. Once up it stays up for the life of
    // the process: on a populated DHT nim-libp2p does not finish stopping it, and the
    // half-stopped node keeps its connections; a new node of its id then reaches nobody.
    live: Option<Vec<Value>>,
    calls_in_flight: usize,
}

fn lock(keeper: &Mutex<Keeper>) -> MutexGuard<'_, Keeper> {
    keeper.lock().unwrap_or_else(|e| e.into_inner())
}

fn wanted_nodes(args: &Value) -> Result<Vec<Value>, String> {
    let config = match args.get(0) {
        Some(Value::String(text)) => {
            serde_json::from_str(text).map_err(|e| format!("createNode: config: {e}"))?
        }
        Some(other) => other.clone(),
        None => json!({}),
    };
    Ok(config
        .get("bootstrapNodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

impl Keeper {
    pub fn new(shim: Shim) -> Self {
        Keeper {
            shim,
            live: None,
            calls_in_flight: 0,
        }
    }

    fn spawn(&mut self, bootstrap_nodes: Vec<Value>) -> Result<Value, String> {
        let config = json!({ "bootstrapNodes": bootstrap_nodes });
        match (self.shim)("createNode", &json!([config.to_string()]), 0) {
            Ok(_) => {}
            Err(e) if e.contains("already created") => {}
            Err(e) => return Err(e),
        }
        self.live = Some(bootstrap_nodes);
        Ok(Value::Null)
    }

    fn create(&mut self, wanted: Vec<Value>) -> Result<Value, String> {
        let Some(live) = &self.live else {
            return self.spawn(wanted);
        };
        let mut all = live.clone();
        for node in wanted {
            if !all.iter().any(|known| known["peerId"] == node["peerId"]) {
                all.push(node);
            }
        }
        if all.len() == live.len() || self.calls_in_flight > 0 {
            return Ok(Value::Null);
        }
        self.retire();
        self.spawn(all)
    }

    // The shim drops its node at destroyNode whatever the library answers: a failed
    // teardown means nim-ffi's threads did not stop in time, not that the node is
    // still there. So the keeper drops it too, and the next call creates one again.
    fn retire(&mut self) {
        if let Err(e) = (self.shim)("destroyNode", &json!([]), 0) {
            eprintln!(
                "membership_allocation_client: the allocation node did not stop cleanly: {e}"
            );
        }
        self.live = None;
    }
}

pub fn call(
    keeper: &Mutex<Keeper>,
    method: &str,
    args: &Value,
    timeout_ms: i32,
) -> Result<Value, String> {
    if method == "createNode" {
        let wanted = wanted_nodes(args)?;
        return lock(keeper).create(wanted);
    }
    let shim = {
        let mut keeper = lock(keeper);
        keeper.calls_in_flight += 1;
        Arc::clone(&keeper.shim)
    };
    let reply = shim(method, args, timeout_ms);
    lock(keeper).calls_in_flight -= 1;
    reply
}

#[cfg(not(test))]
mod own {
    use std::ffi::{c_char, CStr, CString};
    use std::sync::{Arc, Mutex, OnceLock};

    use serde_json::Value;

    use super::{call, Keeper};
    use crate::lp;

    extern "C" {
        fn allocation_node_call(
            method: *const c_char,
            args_json: *const c_char,
            wait_ms: i64,
        ) -> *mut c_char;
        fn allocation_node_free(reply: *mut c_char);
    }

    static KEEPER: OnceLock<Mutex<Keeper>> = OnceLock::new();

    fn shim(method: &str, args: &Value, wait_ms: i32) -> Result<Value, String> {
        let (Ok(method_c), Ok(args_c)) = (CString::new(method), CString::new(args.to_string()))
        else {
            return Err(format!("{method}: args not CString-safe"));
        };
        // SAFETY: both arguments are NUL-terminated and outlive the call, which
        // copies what it keeps; the reply is a heap string this side frees below.
        let raw =
            unsafe { allocation_node_call(method_c.as_ptr(), args_c.as_ptr(), i64::from(wait_ms)) };
        if raw.is_null() {
            return Err(format!("{method}: no reply"));
        }
        // SAFETY: a non-null reply is a NUL-terminated string that stays valid
        // until `allocation_node_free`.
        let text = unsafe { CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: `raw` came from `allocation_node_call` and is freed exactly once.
        unsafe { allocation_node_free(raw) };
        let mut envelope: Value =
            serde_json::from_str(&text).map_err(|e| format!("{method}: reply parse: {e}"))?;
        if envelope.get("success").and_then(Value::as_bool) == Some(true) {
            return Ok(envelope
                .get_mut("value")
                .map(Value::take)
                .unwrap_or(Value::Null));
        }
        let error = envelope
            .get("error")
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty())
            .unwrap_or("libp2p call failed");
        Err(format!("{method}: {error}"))
    }

    fn through_keeper(method: &str, args: &Value, timeout_ms: i32) -> Result<Value, String> {
        match KEEPER.get() {
            Some(keeper) => call(keeper, method, args, timeout_ms),
            None => Err(format!("{method}: the allocation node is not installed")),
        }
    }

    pub fn install() {
        if KEEPER.set(Mutex::new(Keeper::new(Arc::new(shim)))).is_err() {
            return;
        }
        lp::set_node(through_keeper);
    }
}

#[cfg(not(test))]
pub use own::install;

#[cfg(test)]
pub fn install() {}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use super::*;

    type Calls = Arc<StdMutex<Vec<(String, Value, i32)>>>;

    fn recording() -> (Mutex<Keeper>, Calls) {
        recording_with(false)
    }

    fn recording_with(teardown_fails: bool) -> (Mutex<Keeper>, Calls) {
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let shim: Shim = Arc::new(move |method, args, wait_ms| {
            seen.lock()
                .unwrap()
                .push((method.to_owned(), args.clone(), wait_ms));
            match method {
                "destroyNode" if teardown_fails => {
                    Err("destroyNode: libp2p_ctx_destroy failed (rc=1)".to_owned())
                }
                _ => Ok(Value::Null),
            }
        });
        (Mutex::new(Keeper::new(shim)), calls)
    }

    fn methods(calls: &StdMutex<Vec<(String, Value, i32)>>) -> Vec<String> {
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(m, _, _)| m.clone())
            .collect()
    }

    fn config_of(calls: &StdMutex<Vec<(String, Value, i32)>>, at: usize) -> Value {
        let text = calls.lock().unwrap()[at].1[0].as_str().unwrap().to_owned();
        serde_json::from_str(&text).unwrap()
    }

    fn create_with(keeper: &Mutex<Keeper>, peers: &[&str]) -> Result<Value, String> {
        let nodes: Vec<Value> = peers
            .iter()
            .map(|p| json!({ "peerId": p, "addrs": ["/ip4/10.0.0.1/tcp/1"] }))
            .collect();
        call(
            keeper,
            "createNode",
            &json!([json!({ "bootstrapNodes": nodes }).to_string()]),
            30_000,
        )
    }

    #[test]
    fn a_node_is_created_once_with_ephemeral_identity_and_recreated_only_for_a_peer_it_lacks() {
        let (keeper, calls) = recording();
        create_with(&keeper, &["A"]).unwrap();
        create_with(&keeper, &["A"]).unwrap();
        assert_eq!(methods(&calls), ["createNode"]);
        assert_eq!(config_of(&calls, 0).get("privKey"), None);

        create_with(&keeper, &["B", "A"]).unwrap();
        assert_eq!(methods(&calls), ["createNode", "destroyNode", "createNode"]);
        let recreated = config_of(&calls, 2);
        assert_eq!(recreated.get("privKey"), None);
        let peers: Vec<&str> = recreated["bootstrapNodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["peerId"].as_str().unwrap())
            .collect();
        assert_eq!(peers, ["A", "B"]);
    }

    #[test]
    fn a_node_is_kept_between_calls_and_not_recreated_under_one() {
        let (keeper, calls) = recording();
        create_with(&keeper, &["A"]).unwrap();
        for _ in 0..2 {
            call(&keeper, "discoLookup", &json!(["s", ""]), 0).unwrap();
            create_with(&keeper, &["A"]).unwrap();
        }
        assert_eq!(
            methods(&calls),
            ["createNode", "discoLookup", "discoLookup"]
        );

        lock(&keeper).calls_in_flight = 1;
        create_with(&keeper, &["B"]).unwrap();
        assert_eq!(methods(&calls).len(), 3);
        lock(&keeper).calls_in_flight = 0;
        create_with(&keeper, &["B"]).unwrap();
        assert_eq!(methods(&calls)[3..], ["destroyNode", "createNode"]);
    }

    #[test]
    fn a_call_held_in_the_node_neither_blocks_another_nor_lets_the_node_be_recreated() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (entered_tx, release_rx) = (StdMutex::new(entered_tx), StdMutex::new(release_rx));
        let calls: Calls = Arc::default();
        let seen = Arc::clone(&calls);
        let shim: Shim = Arc::new(move |method, args, wait_ms| {
            seen.lock()
                .unwrap()
                .push((method.to_owned(), args.clone(), wait_ms));
            if method == "discoLookup" {
                entered_tx.lock().unwrap().send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
            Ok(Value::Null)
        });
        let keeper = Arc::new(Mutex::new(Keeper::new(shim)));
        create_with(&keeper, &["A"]).unwrap();

        let walking = {
            let keeper = Arc::clone(&keeper);
            std::thread::spawn(move || call(&keeper, "discoLookup", &json!(["s", ""]), 0))
        };
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        call(&keeper, "peerInfo", &json!([]), 0).unwrap();
        create_with(&keeper, &["B"]).unwrap();
        assert_eq!(methods(&calls), ["createNode", "discoLookup", "peerInfo"]);

        release_tx.send(()).unwrap();
        walking.join().unwrap().unwrap();
        create_with(&keeper, &["B"]).unwrap();
        assert_eq!(methods(&calls)[3..], ["destroyNode", "createNode"]);
    }

    #[test]
    fn a_node_whose_teardown_failed_is_created_again() {
        let (keeper, calls) = recording_with(true);
        create_with(&keeper, &["A"]).unwrap();
        create_with(&keeper, &["A", "B"]).unwrap();
        create_with(&keeper, &["A", "B"]).unwrap();
        assert_eq!(methods(&calls), ["createNode", "destroyNode", "createNode"]);
    }

    #[test]
    fn a_call_reaches_the_node_with_its_callers_wait() {
        let (keeper, calls) = recording();
        create_with(&keeper, &["A"]).unwrap();
        call(&keeper, "discoLookup", &json!(["s", ""]), 30_000).unwrap();
        let waits: Vec<(String, i32)> = calls
            .lock()
            .unwrap()
            .iter()
            .map(|(m, _, w)| (m.clone(), *w))
            .collect();
        assert_eq!(
            waits,
            [
                ("createNode".to_owned(), 0),
                ("discoLookup".to_owned(), 30_000)
            ]
        );
    }
}
