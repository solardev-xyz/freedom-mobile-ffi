//! The nodes as the app starts them: a real Ant and a real Radicle, with an
//! engine whose key store is in memory. Here and not under `tests/`, for no
//! C function takes a key store.
//!
//! Both join their networks, as in `tests/smoke.rs` and
//! `tests/radicle_smoke.rs`, with keys nobody uses.

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use ant_ffi::{ant_account_info, ant_start_gateway};
use fc_keystore::{
    Backend, Capabilities, ItemId, KeyStore, KeyStoreError, Label, OldAppStore, OldItem, Place,
    Policy, Reason, Sealed, UnavailableReason, WrapKey,
};
use freedom_cored::embed::Stores;
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::freedom_core::*;

const LONG: Duration = Duration::from_secs(60);

// abandon ... about, a published test phrase: its Swarm address and its DID.
const PHRASE: &str = "YWJhbmRvbiBhYmFuZG9uIGFiYW5kb24gYWJhbmRvbiBhYmFuZG9uIGFiYW5kb24gYWJhbmRvbiBhYmFuZG9uIGFiYW5kb24gYWJhbmRvbiBhYmFuZG9uIGFib3V0";
const WALLET_KEY: &str = "9a983cb3d832fbde5ab49d692b7a8bf5b5d232479c99333d0fc8e1d21f1b55b6";
const WALLET_ADDRESS: &str = "0x6fac4d18c912343bf86fa7049364dd4e424ab9c0";

/// One engine and one node of each kind at a time in a process.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The key store of every engine in these tests.
pub(crate) fn stores() -> Stores {
    Stores {
        keys: PHONE.clone(),
        old_app: PHONE.clone(),
        ..Stores::none()
    }
}

static PHONE: LazyLock<Arc<Phone>> = LazyLock::new(Arc::default);

#[derive(Default)]
struct Phone {
    items: Mutex<BTreeMap<ItemId, [u8; 32]>>,
    locked: AtomicBool,
    /// The Radicle key the app before this one kept.
    radicle: Mutex<Option<[u8; 32]>>,
}

impl OldAppStore for Phone {
    fn get(&self, item: OldItem, place: Place) -> Result<Zeroizing<Vec<u8>>, KeyStoreError> {
        let radicle = *self.radicle.lock().unwrap();
        match (item, place) {
            (OldItem::RadicleKey, Place::Device) => radicle
                .map(|key| Zeroizing::new(key.to_vec()))
                .ok_or(KeyStoreError::NotFound),
            _ => Err(KeyStoreError::NotFound),
        }
    }
    fn remove(&self, _: OldItem, _: Place) -> Result<(), KeyStoreError> {
        Ok(())
    }
}

impl KeyStore for Phone {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: Some(Backend::IosKeychain),
            unattended: true,
            user_presence: true,
        }
    }
    fn create(&self, policy: Policy, label: &Label) -> Result<(WrapKey, Sealed), KeyStoreError> {
        let mut key = [0; 32];
        key[..16].copy_from_slice(label.item().as_bytes());
        self.items.lock().unwrap().insert(label.item(), key);
        let sealed = Sealed::new(Backend::IosKeychain, policy, label.item(), None).unwrap();
        Ok((WrapKey::take(&mut key), sealed))
    }
    fn open(&self, sealed: &Sealed, _: Option<Reason>) -> Result<WrapKey, KeyStoreError> {
        if self.locked.load(Ordering::SeqCst) {
            let locked = UnavailableReason::new("locked");
            return Err(KeyStoreError::Unavailable(locked));
        }
        let items = self.items.lock().unwrap();
        let mut key = *items.get(&sealed.item()).ok_or(KeyStoreError::NotFound)?;
        Ok(WrapKey::take(&mut key))
    }
    fn forget(&self, sealed: &Sealed) -> Result<(), KeyStoreError> {
        self.items.lock().unwrap().remove(&sealed.item());
        Ok(())
    }
}

type Frames = Mutex<Sender<Value>>;

unsafe extern "C" fn frame(context: *mut c_void, _: u8, payload: *const u8, length: usize) {
    let frames = unsafe { &*context.cast::<Frames>() };
    let payload = unsafe { std::slice::from_raw_parts(payload, length) };
    let _ = frames
        .lock()
        .unwrap()
        .send(serde_json::from_slice(payload).unwrap());
}

unsafe extern "C" fn log(_: *mut c_void, _: *const c_char) {}

unsafe extern "C" fn ended(context: *mut c_void, _: i32) {
    drop(unsafe { Box::from_raw(context.cast::<Frames>()) });
}

/// An app: an engine on a profile of its own, and the folders of its nodes.
struct App {
    engine: u64,
    frames: Receiver<Value>,
    id: u64,
    folder: TempDir,
}

impl App {
    fn new() -> App {
        // Radicle's socket has no room for a longer path.
        let folder = tempfile::Builder::new()
            .prefix("fc")
            .tempdir_in("/tmp")
            .unwrap();
        let root = folder.path().canonicalize().unwrap();
        std::env::set_var("RAD_SOCKET", root.join("rad.sock"));
        let config = json!({
            "identity_dir": root.join("identity"), "lock_dir": root.join("locks"),
            "freedom_root": root.join("freedom"), "bee_root": null, "radicle_root": null,
        });
        let config = CString::new(config.to_string()).unwrap();
        let callbacks = FreedomCoreCallbacks {
            frame: Some(frame),
            log: Some(log),
            ended: Some(ended),
        };
        let (sender, frames) = mpsc::channel();
        let context = Box::into_raw(Box::new(Frames::new(sender)));
        let mut engine = 0;
        let opened =
            unsafe { freedom_core_open(config.as_ptr(), callbacks, context.cast(), &mut engine) };
        assert_eq!(opened, FREEDOM_CORE_OK);
        App {
            engine,
            frames,
            id: 0,
            folder,
        }
    }

    fn root(&self) -> PathBuf {
        self.folder.path().canonicalize().unwrap()
    }

    fn call(&mut self, caller: &str, method: &str, params: Value) -> Value {
        self.id += 1;
        let request = json!({
            "type": "request", "id": self.id, "method": method, "params": params,
            "context": { "caller": caller },
        });
        let request = request.to_string();
        let sent = unsafe { freedom_core_send(self.engine, 1, request.as_ptr(), request.len()) };
        assert_eq!(sent, FREEDOM_CORE_OK);
        loop {
            let message = self.frames.recv_timeout(LONG).unwrap();
            if message["type"] == "response" && message["id"] == self.id {
                assert!(message["error"].is_null(), "{method}: {message}");
                return message["result"].clone();
            }
        }
    }

    fn hello(&mut self) {
        let root = self.root();
        self.call(
            "shell",
            "core.hello",
            json!({
                "protocol": 2, "shell_version": "test", "auto_lock_ms": 900_000,
                "frames": ["fragment", "stream"], "grant_root": root.join("freedom"),
                "grant_moved": ["dapp"], "store_moved": ["vault_meta"], "swarm_dir": root.join("swarm"),
                "old_app": false,
            }),
        );
    }

    fn imports(&mut self) {
        let import = json!({ "mnemonic_b64": PHRASE, "policy": "user_presence", "copy": false });
        self.call("chrome", "vault.import", import);
    }

    fn deletes(&mut self) {
        let status = self.call("chrome", "vault.status", json!({}));
        let params = json!({ "fingerprint": status["fingerprint"] });
        self.call("chrome", "quick_unlock.delete", params);
    }

    /// Closes the engine, whose frames then end.
    fn closes(&self) {
        freedom_core_close(self.engine);
        while self.frames.recv_timeout(LONG).is_ok() {}
    }

    /// Starts Swarm: what came of it, and who it is.
    fn swarm(&self, own: bool) -> (i32, Value) {
        starts_swarm(
            self.engine,
            &self.root().join("swarm"),
            own,
            serves,
            ptr::null_mut(),
        )
    }

    fn radicle(&self) -> (i32, Value) {
        let home = CString::new(self.root().join("rad").to_str().unwrap()).unwrap();
        let mut answer = ptr::null_mut();
        let came = unsafe {
            freedom_core_start_radicle(self.engine, home.as_ptr(), c"test".as_ptr(), &mut answer)
        };
        (came, said(answer))
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root().join("swarm").join(name)
    }
}

impl Drop for App {
    fn drop(&mut self) {
        freedom_core_stop_swarm();
        said(freedom_core_stop_radicle());
        freedom_core_close(self.engine);
        while self.frames.recv_timeout(LONG).is_ok() {}
    }
}

/// The JSON in a string of the library's, which is freed.
fn said(answer: *mut c_char) -> Value {
    if answer.is_null() {
        return Value::Null;
    }
    let text = unsafe { CStr::from_ptr(answer) }.to_str().unwrap();
    let value = serde_json::from_str(text).unwrap_or_else(|_| text.into());
    unsafe { freedom_core_free_string(answer) };
    value
}

fn starts_swarm(
    engine: u64,
    folder: &Path,
    own: bool,
    setup: FreedomCoreSwarmSetup,
    context: *mut c_void,
) -> (i32, Value) {
    let folder = CString::new(folder.to_str().unwrap()).unwrap();
    let config = c"{\"cache_capacity_bytes\":67108864}";
    let (mut node, mut error) = (ptr::null_mut(), ptr::null_mut());
    let came = unsafe {
        freedom_core_start_swarm(
            engine,
            folder.as_ptr(),
            config.as_ptr(),
            own,
            Some(setup),
            context,
            &mut node,
            &mut error,
        )
    };
    let runs = matches!(came, FREEDOM_CORE_NODE_WALLET | FREEDOM_CORE_NODE_OWN);
    assert_eq!(runs, !node.is_null(), "{came}");
    if !runs {
        return (came, said(error));
    }
    let who = unsafe { ant_account_info(node, ptr::null_mut()) };
    (came, said(who))
}

const GATEWAY: &CStr = c"127.0.0.1:21633";

/// The gateway, as the app starts it.
unsafe extern "C" fn serves(_: *mut c_void, node: *mut AntHandle) -> bool {
    unsafe {
        let served = ant_start_gateway(node, GATEWAY.as_ptr(), false, ptr::null(), ptr::null_mut());
        assert!(served);
        served
    }
}

fn gateway_is_free() -> bool {
    TcpListener::bind(GATEWAY.to_str().unwrap()).is_ok()
}

/// Its own identity, the wallet's, and its own again, for both nodes: each
/// time with what it had, and nobody's files changed. Then a folder as the
/// app before this one left it.
#[test]
fn each_identity_has_what_it_had() {
    let _alone = alone();
    let mut app = App::new();
    app.hello();

    let (came, own) = app.swarm(false);
    assert_eq!(came, FREEDOM_CORE_NODE_OWN, "{own}");
    assert_eq!(app.swarm(false).0, FREEDOM_CORE_NODE_RUNNING);
    freedom_core_stop_swarm();
    assert!(gateway_is_free());
    let identity = std::fs::read(app.file("identity.json")).unwrap();
    std::fs::create_dir_all(app.file("postage")).unwrap();
    std::fs::write(app.file("postage/of-its-own"), "a").unwrap();
    let (came, radicle) = app.radicle();
    assert_eq!(came, FREEDOM_CORE_NODE_OWN, "{radicle}");
    assert_eq!(app.radicle(), (FREEDOM_CORE_NODE_RUNNING, Value::Null));
    assert_eq!(said(freedom_core_stop_radicle())["ok"], true);
    assert_eq!(said(freedom_core_stop_radicle()), Value::Null);

    // The app before this one kept a key for it. That one is the engine's to
    // give, too.
    *PHONE.radicle.lock().unwrap() = Some([7; 32]);
    let (came, old) = app.radicle();
    said(freedom_core_stop_radicle());
    let identities = app.call("chrome", "nodes.identities", json!({}));
    *PHONE.radicle.lock().unwrap() = None;
    assert_eq!(came, FREEDOM_CORE_NODE_WALLET, "{old}");
    assert_eq!(
        identities["radicle"],
        json!({ "from": "old_app", "did": old["did"] })
    );

    app.imports();
    let (came, wallets) = app.swarm(false);
    assert_eq!(came, FREEDOM_CORE_NODE_WALLET, "{wallets}");
    assert_eq!(wallets["eth_address"], WALLET_ADDRESS);
    assert_ne!(wallets["overlay"], own["overlay"]);
    freedom_core_stop_swarm();
    assert!(!app.file("postage/of-its-own").exists());
    std::fs::create_dir_all(app.file("postage")).unwrap();
    std::fs::write(app.file("postage/of-the-wallet"), "b").unwrap();
    let (came, did) = app.radicle();
    assert_eq!(came, FREEDOM_CORE_NODE_WALLET, "{did}");
    assert_ne!(did["did"], radicle["did"]);
    said(freedom_core_stop_radicle());
    let identities = app.call("chrome", "nodes.identities", json!({}));
    assert_eq!(identities["radicle"]["did"], did["did"]);
    let address = identities["swarm"]["address"].as_str().unwrap();
    assert_eq!(address.to_lowercase(), WALLET_ADDRESS);

    // As the user may choose, whatever the engine says.
    let (came, chosen) = app.swarm(true);
    assert_eq!((came, &chosen), (FREEDOM_CORE_NODE_OWN, &own));
    freedom_core_stop_swarm();
    assert!(app.file("postage/of-its-own").exists());

    app.deletes();
    assert_eq!(app.swarm(false), (FREEDOM_CORE_NODE_OWN, own));
    freedom_core_stop_swarm();
    assert!(app.file("postage/of-its-own").exists());
    assert!(!app.file("postage/of-the-wallet").exists());
    assert_eq!(std::fs::read(app.file("identity.json")).unwrap(), identity);
    assert_eq!(app.radicle(), (FREEDOM_CORE_NODE_OWN, radicle));
    said(freedom_core_stop_radicle());

    // The app before this one wrote the wallet's key there itself.
    let zeros = "0".repeat(64);
    let old = json!({ "signing_key": WALLET_KEY, "overlay_nonce": zeros });
    std::fs::write(app.file("identity.json"), old.to_string()).unwrap();
    assert_eq!(app.swarm(false), (FREEDOM_CORE_NODE_OWN, wallets.clone()));
    assert!(app.file("postage/of-the-wallet").exists());
    app.imports();
    assert!(!app.file("identity.json").exists());
    freedom_core_stop_swarm();
    assert_eq!(app.swarm(false), (FREEDOM_CORE_NODE_WALLET, wallets));
    assert!(app.file("postage/of-the-wallet").exists());
}

/// What a start says when no node comes of it.
#[test]
fn a_node_without_an_identity_does_not_start() {
    let _alone = alone();
    let mut app = App::new();
    assert_eq!(app.swarm(false).0, FREEDOM_CORE_NODE_NOT_READY);
    assert_eq!(app.radicle().0, FREEDOM_CORE_NODE_NOT_READY);
    app.hello();
    app.imports();
    PHONE.locked.store(true, Ordering::SeqCst);
    let locked = (app.swarm(false).0, app.radicle().0);
    PHONE.locked.store(false, Ordering::SeqCst);
    assert_eq!(
        locked,
        (FREEDOM_CORE_NODE_UNAVAILABLE, FREEDOM_CORE_NODE_UNAVAILABLE)
    );

    // The phone has lost the key the nodes' keys are under.
    PHONE.items.lock().unwrap().clear();
    assert_eq!(app.swarm(false).0, FREEDOM_CORE_NODE_AFTER_UNLOCK);
    assert_eq!(app.radicle().0, FREEDOM_CORE_NODE_AFTER_UNLOCK);

    app.closes();
    assert_eq!(app.swarm(false).0, FREEDOM_CORE_ERR_ENDED);
    assert_eq!(app.radicle().0, FREEDOM_CORE_ERR_ENDED);
    // Not one of them started with an identity of its own instead.
    assert!(!app.file("identity.json").exists());
    assert!(!app.root().join("rad").exists());
}

unsafe extern "C" fn refuses(_: *mut c_void, _: *mut AntHandle) -> bool {
    false
}

#[test]
fn what_the_app_got_wrong_starts_nothing() {
    let _alone = alone();
    let app = App::new();
    // What a caller has in its slots is overwritten each time.
    let stale = || ptr::NonNull::<c_char>::dangling().as_ptr();
    let start = |folder: *const c_char, config: *const c_char, setup| unsafe {
        let (mut node, mut error) = (stale().cast(), stale().cast());
        let null = ptr::null_mut();
        let came =
            freedom_core_start_swarm(0, folder, config, true, setup, null, &mut node, &mut error);
        assert!(node.is_null() && error.is_null());
        came
    };
    let mut answer: *mut c_char = stale();
    let came =
        unsafe { freedom_core_start_radicle(0, c"rad".as_ptr(), c"test".as_ptr(), &mut answer) };
    assert_eq!(came, FREEDOM_CORE_ERR_ARGUMENT);
    assert!(answer.is_null());
    let folder = CString::new(app.file("").to_str().unwrap()).unwrap();
    for (folder, config, setup) in [
        (ptr::null(), c"{}".as_ptr(), Some(serves as _)),
        (c"swarm".as_ptr(), c"{}".as_ptr(), Some(serves as _)),
        (folder.as_ptr(), c"{}".as_ptr(), None),
        (folder.as_ptr(), c"[]".as_ptr(), Some(serves as _)),
        (
            folder.as_ptr(),
            c"{\"identity_json\":null}".as_ptr(),
            Some(serves as _),
        ),
    ] {
        assert_eq!(start(folder, config, setup), FREEDOM_CORE_ERR_ARGUMENT);
    }
    // Ant's own refusal, and its message.
    let mut error = ptr::null_mut();
    let mut node = ptr::null_mut();
    let came = unsafe {
        let config = c"{\"cache\":1}".as_ptr();
        let null = ptr::null_mut();
        let setup = Some(serves as _);
        freedom_core_start_swarm(
            0,
            folder.as_ptr(),
            config,
            true,
            setup,
            null,
            &mut node,
            &mut error,
        )
    };
    assert_eq!(came, FREEDOM_CORE_NODE_FAILED);
    assert!(said(error).as_str().unwrap().contains("cache"));

    // One the app's part failed for is over, and its folder free.
    let swarm = app.root().join("swarm");
    let failed = starts_swarm(0, &swarm, true, refuses, ptr::null_mut());
    assert_eq!(failed.0, FREEDOM_CORE_NODE_FAILED);
    assert_eq!(app.swarm(true).0, FREEDOM_CORE_NODE_OWN);
    freedom_core_stop_swarm();
    freedom_core_stop_swarm();
    assert!(gateway_is_free());
}

struct Held {
    up: Sender<()>,
    goes_on: Receiver<()>,
}

/// Says that it is there, and waits.
unsafe extern "C" fn holds(context: *mut c_void, node: *mut AntHandle) -> bool {
    let held = unsafe { &*context.cast::<Held>() };
    held.up.send(()).unwrap();
    held.goes_on.recv().unwrap();
    unsafe { serves(ptr::null_mut(), node) }
}

/// A stop while one start is under way and another one waits: neither has a
/// node afterwards. A start that is asked for later has.
#[test]
fn a_stop_ends_the_starts_before_it() {
    let _alone = alone();
    let app = App::new();
    let swarm = app.root().join("swarm");
    let (up, is_up) = mpsc::channel();
    let (go, goes_on) = mpsc::channel();
    let held = Held { up, goes_on };
    let stops = || SWARM.stops.load(Ordering::SeqCst);
    std::thread::scope(|threads| {
        let context = ptr::from_ref(&held) as usize;
        let first = threads.spawn({
            let swarm = &swarm;
            move || starts_swarm(0, swarm, true, holds, context as *mut c_void).0
        });
        is_up.recv_timeout(LONG).unwrap();
        // It waits for the first one's turn to end, with a setup that would
        // fail the test.
        let entered = Arc::new(AtomicBool::new(false));
        let second = threads.spawn({
            let (swarm, entered) = (&swarm, Arc::clone(&entered));
            move || {
                entered.store(true, Ordering::SeqCst);
                starts_swarm(0, swarm, true, serves, ptr::null_mut()).0
            }
        });
        while !entered.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(200));
        let before = stops();
        let stop = threads.spawn(|| freedom_core_stop_swarm());
        while stops() == before {
            std::thread::yield_now();
        }
        go.send(()).unwrap();
        assert_eq!(first.join().unwrap(), FREEDOM_CORE_NODE_STOPPED);
        assert_eq!(second.join().unwrap(), FREEDOM_CORE_NODE_STOPPED);
        stop.join().unwrap();
    });
    assert!(SWARM.lock().is_none());
    assert!(gateway_is_free());
    assert_eq!(app.swarm(true).0, FREEDOM_CORE_NODE_OWN);
}

/// A stop that comes while a start still reads its arguments is after it, too.
#[test]
fn a_stop_ends_a_start_from_its_first_step_on() {
    let turns = Turns::new(false);
    let asked = turns.asked();
    turns.stop(|_| ());
    let came = turns.start(asked, |_| panic!("it starts"), |_| ());
    assert_eq!(came, FREEDOM_CORE_NODE_STOPPED);
    let came = turns.start(turns.asked(), |_| FREEDOM_CORE_NODE_OWN, |_| ());
    assert_eq!(came, FREEDOM_CORE_NODE_OWN);

    // Eight megabytes to read, and a stop as soon as the start has asked.
    let _alone = alone();
    let app = App::new();
    let folder = CString::new(app.file("").to_str().unwrap()).unwrap();
    let config = CString::new(format!("{{}}{}", " ".repeat(8 << 20))).unwrap();
    let is_in = AtomicBool::new(false);
    std::thread::scope(|threads| {
        let start = threads.spawn(|| unsafe {
            let (mut node, null) = (ptr::null_mut(), ptr::null_mut());
            let (folder, config) = (folder.as_ptr(), config.as_ptr());
            is_in.store(true, Ordering::SeqCst);
            let setup = Some(serves as _);
            freedom_core_start_swarm(0, folder, config, true, setup, null, &mut node, null.cast())
        });
        while !is_in.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(2));
        freedom_core_stop_swarm();
        assert_eq!(start.join().unwrap(), FREEDOM_CORE_NODE_STOPPED);
    });
    assert!(gateway_is_free());
}

/// Ant reads the text as meant, and the buffer that has the key never moved.
#[test]
fn the_config_carries_the_key_and_nothing_is_left_of_it() {
    let config = swarm_config(r#"{"source_root":"/a \"b\"","cache_capacity_bytes":null}"#).unwrap();
    for config in [Map::new(), config] {
        let without = with_identity(&config, None).unwrap();
        let read: Value = serde_json::from_slice(without.strip_suffix(&[0]).unwrap()).unwrap();
        assert_eq!(read, Value::Object(config.clone()));
        // It checks itself that it had the room.
        let with = with_identity(&config, Some(&[0xa7; 32])).unwrap();
        let mut read: Map<String, Value> =
            serde_json::from_slice(with.strip_suffix(&[0]).unwrap()).unwrap();
        let identity = read.remove("identity_json").unwrap();
        let identity: Value = serde_json::from_str(identity.as_str().unwrap()).unwrap();
        let expected =
            serde_json::json!({ "signing_key": "a7".repeat(32), "overlay_nonce": "0".repeat(64) });
        assert_eq!(identity, expected);
        assert_eq!(read, config);
    }
    assert!(swarm_config("").unwrap().is_empty());
    for wrong in [
        "[]",
        "{",
        r#"{"identity_json":"{}"}"#,
        r#"{"identity_\u006ason":null}"#,
    ] {
        assert!(swarm_config(wrong).is_none(), "{wrong}");
    }
}
