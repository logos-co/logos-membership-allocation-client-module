use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Value};

const KEY_FILE: &str = "allocation_node.key";
const KEY_FILE_BEING_WRITTEN: &str = "allocation_node.key.tmp";

// The last argument is how long the caller waits, in ms; 0 leaves it to the shim.
pub type Shim = Arc<dyn Fn(&str, &Value, i32) -> Result<Value, String> + Send + Sync>;

pub struct Keeper {
    shim: Shim,
    key_dir: Option<PathBuf>,
    // The bootstrap nodes of the node that is up. Once up it stays up for the life of
    // the process: on a populated DHT nim-libp2p does not finish stopping it, and the
    // half-stopped node keeps its connections; a new node of its id then reaches nobody.
    live: Option<Vec<Value>>,
    calls_in_flight: usize,
}

fn lock(keeper: &Mutex<Keeper>) -> MutexGuard<'_, Keeper> {
    keeper.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_key(text: &str) -> bool {
    hex::decode(text).is_ok_and(|bytes| !bytes.is_empty())
}

fn store_key(path: &Path, key: &str) -> Result<(), String> {
    let told = |e: std::io::Error| format!("{}: {e}", path.display());
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir).map_err(told)?;
    let being_written = dir.join(KEY_FILE_BEING_WRITTEN);
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&being_written).map_err(told)?;
    file.write_all(key.as_bytes()).map_err(told)?;
    file.sync_all().map_err(told)?;
    fs::rename(&being_written, path).map_err(told)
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
    pub fn new(shim: Shim, key_dir: Option<PathBuf>) -> Self {
        Keeper {
            shim,
            key_dir,
            live: None,
            calls_in_flight: 0,
        }
    }

    fn key(&self) -> Result<Option<String>, String> {
        let Some(dir) = &self.key_dir else {
            return Ok(None);
        };
        let path = dir.join(KEY_FILE);
        match fs::read_to_string(&path) {
            Ok(text) if is_key(text.trim()) => return Ok(Some(text.trim().to_owned())),
            Ok(_) => return Err(format!("{}: not a hex key", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
        let key = (self.shim)("newPrivateKey", &json!([]), 0)?
            .as_str()
            .filter(|k| is_key(k))
            .map(str::to_owned)
            .ok_or("newPrivateKey: not a hex key")?;
        store_key(&path, &key)?;
        Ok(Some(key))
    }

    fn spawn(&mut self, bootstrap_nodes: Vec<Value>) -> Result<Value, String> {
        let mut config = json!({ "bootstrapNodes": bootstrap_nodes });
        if let Some(key) = self.key()? {
            config["privKey"] = json!(key);
        }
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
    use std::path::PathBuf;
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

    pub fn install(persistence_path: &str) {
        let key_dir = (!persistence_path.is_empty()).then(|| PathBuf::from(persistence_path));
        if key_dir.is_none() {
            eprintln!(
                "membership_allocation_client: host provided no instance_persistence_path — the allocation node takes a new peer id at every start"
            );
        }
        if KEEPER
            .set(Mutex::new(Keeper::new(Arc::new(shim), key_dir)))
            .is_err()
        {
            return;
        }
        lp::set_node(through_keeper);
    }
}

#[cfg(not(test))]
pub use own::install;

#[cfg(test)]
pub fn install(_persistence_path: &str) {}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use super::*;

    type Calls = Arc<StdMutex<Vec<(String, Value, i32)>>>;

    fn recording(key_dir: Option<PathBuf>) -> (Mutex<Keeper>, Calls) {
        recording_with(key_dir, false)
    }

    fn recording_with(key_dir: Option<PathBuf>, teardown_fails: bool) -> (Mutex<Keeper>, Calls) {
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let shim: Shim = Arc::new(move |method, args, wait_ms| {
            seen.lock()
                .unwrap()
                .push((method.to_owned(), args.clone(), wait_ms));
            match method {
                "newPrivateKey" => Ok(json!("0a0b0c")),
                "destroyNode" if teardown_fails => {
                    Err("destroyNode: libp2p_ctx_destroy failed (rc=1)".to_owned())
                }
                _ => Ok(Value::Null),
            }
        });
        (Mutex::new(Keeper::new(shim, key_dir)), calls)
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

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("allocation-node-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_node_is_created_once_and_recreated_only_for_a_peer_it_lacks() {
        let (keeper, calls) = recording(None);
        create_with(&keeper, &["A"]).unwrap();
        create_with(&keeper, &["A"]).unwrap();
        assert_eq!(methods(&calls), ["createNode"]);
        assert_eq!(config_of(&calls, 0).get("privKey"), None);

        create_with(&keeper, &["B", "A"]).unwrap();
        assert_eq!(methods(&calls), ["createNode", "destroyNode", "createNode"]);
        let recreated = config_of(&calls, 2);
        let peers: Vec<&str> = recreated["bootstrapNodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["peerId"].as_str().unwrap())
            .collect();
        assert_eq!(peers, ["A", "B"]);
    }

    #[test]
    fn the_key_is_made_once_and_kept_private() {
        let dir = scratch("key");
        let (keeper, calls) = recording(Some(dir.clone()));
        create_with(&keeper, &["A"]).unwrap();
        assert_eq!(methods(&calls), ["newPrivateKey", "createNode"]);
        assert_eq!(config_of(&calls, 1)["privKey"], "0a0b0c");
        assert_eq!(fs::read_to_string(dir.join(KEY_FILE)).unwrap(), "0a0b0c");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(dir.join(KEY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let (again, later) = recording(Some(dir.clone()));
        create_with(&again, &["A"]).unwrap();
        assert_eq!(methods(&later), ["createNode"]);
        assert_eq!(config_of(&later, 0)["privKey"], "0a0b0c");

        fs::write(dir.join(KEY_FILE), "not hex").unwrap();
        let (spoiled, none) = recording(Some(dir.clone()));
        let e = create_with(&spoiled, &["A"]).unwrap_err();
        assert!(e.contains("not a hex key"), "{e}");
        assert!(methods(&none).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_node_is_kept_between_calls_and_not_recreated_under_one() {
        let (keeper, calls) = recording(None);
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
        let keeper = Arc::new(Mutex::new(Keeper::new(shim, None)));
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
        let (keeper, calls) = recording_with(None, true);
        create_with(&keeper, &["A"]).unwrap();
        create_with(&keeper, &["A", "B"]).unwrap();
        create_with(&keeper, &["A", "B"]).unwrap();
        assert_eq!(methods(&calls), ["createNode", "destroyNode", "createNode"]);
    }

    #[test]
    fn a_call_reaches_the_node_with_its_callers_wait() {
        let (keeper, calls) = recording(None);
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
