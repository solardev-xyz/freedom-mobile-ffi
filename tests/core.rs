//! freedom-core's engine through its C functions (`freedom_core_*`), as
//! Swift calls them: opened, asked, ended, and opened again. What the engine
//! does itself is freedom-core's to test (its `tests/embed.rs`). Only iOS
//! has the key store a wallet needs, so there is none here;
//! `src/nodes/tests.rs` has one in memory.
//!
//! Run: `cargo test --test core`

#![cfg(feature = "core")]

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::Path;
use std::ptr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use freedom_mobile_ffi::freedom_core::*;
use freedom_mobile_ffi::nodes::*;
use serde_json::{json, Value};

const LONG: Duration = Duration::from_secs(60);

/// One engine at a time in a process, so one test at a time.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Call {
    Frame(u8, Vec<u8>),
    Log(String),
    Ended(i32),
}

/// `ended` frees its context, as Swift does: a call after it would be a use
/// after free.
unsafe extern "C" fn frame(context: *mut c_void, kind: u8, payload: *const u8, length: usize) {
    let calls = unsafe { &*context.cast::<Mutex<Sender<Call>>>() };
    let payload = unsafe { std::slice::from_raw_parts(payload, length) }.to_vec();
    let _ = calls.lock().unwrap().send(Call::Frame(kind, payload));
}

unsafe extern "C" fn log(context: *mut c_void, line: *const c_char) {
    let calls = unsafe { &*context.cast::<Mutex<Sender<Call>>>() };
    let line = unsafe { CStr::from_ptr(line) }.to_str().unwrap().to_owned();
    let _ = calls.lock().unwrap().send(Call::Log(line));
}

unsafe extern "C" fn ended(context: *mut c_void, end: i32) {
    let calls = unsafe { Box::from_raw(context.cast::<Mutex<Sender<Call>>>()) };
    let _ = calls.lock().unwrap().send(Call::Ended(end));
}

const CALLBACKS: FreedomCoreCallbacks = FreedomCoreCallbacks {
    frame: Some(frame),
    log: Some(log),
    ended: Some(ended),
};

fn config(root: &Path) -> CString {
    let config = json!({
        "identity_dir": root.join("identity"),
        "lock_dir": root.join("locks"),
        "freedom_root": root.join("freedom"),
        "bee_root": null,
        "radicle_root": root.join("radicle"),
    });
    CString::new(config.to_string()).unwrap()
}

struct Core {
    engine: u64,
    calls: Receiver<Call>,
    id: u64,
}

impl Core {
    fn open(root: &Path) -> Result<Core, i32> {
        let (sender, calls) = mpsc::channel();
        let context = Box::into_raw(Box::new(Mutex::new(sender)));
        let mut engine = 0;
        let opened = unsafe {
            freedom_core_open(
                config(root).as_ptr(),
                CALLBACKS,
                context.cast(),
                &mut engine,
            )
        };
        if opened != FREEDOM_CORE_OK {
            // Nothing is ever called: the context is the caller's still.
            drop(unsafe { Box::from_raw(context) });
            return Err(opened);
        }
        Ok(Core {
            engine,
            calls,
            id: 0,
        })
    }

    fn send(&self, kind: u8, payload: &[u8]) -> i32 {
        unsafe { freedom_core_send(self.engine, kind, payload.as_ptr(), payload.len()) }
    }

    fn call(&mut self, caller: &str, method: &str, params: Value) -> Value {
        self.id += 1;
        let request = json!({
            "type": "request", "id": self.id, "method": method, "params": params,
            "context": { "caller": caller },
        });
        assert_eq!(
            self.send(1, request.to_string().as_bytes()),
            FREEDOM_CORE_OK
        );
        loop {
            match self.calls.recv_timeout(LONG).unwrap() {
                Call::Frame(1, payload) => {
                    let message: Value = serde_json::from_slice(&payload).unwrap();
                    if message["type"] == "response" && message["id"] == self.id {
                        return message;
                    }
                }
                Call::Frame(..) => {}
                Call::Log(line) => {
                    let line: Value = serde_json::from_str(&line).unwrap();
                    assert!(line["msg"].is_string());
                }
                Call::Ended(end) => panic!("ended ({end}) before {method} was answered"),
            }
        }
    }

    fn hello(&mut self, root: &Path) {
        let hello = self.call(
            "shell",
            "core.hello",
            json!({
                "protocol": 2, "shell_version": "test", "auto_lock_ms": 900_000,
                "frames": ["fragment", "stream"], "grant_root": root.join("freedom"),
                "grant_moved": ["dapp"], "store_moved": ["vault_meta"],
                "swarm_dir": root.join("swarm"), "old_app": false,
            }),
        );
        assert!(hello["result"].is_object(), "{hello}");
    }

    /// What `ended` said, whatever came before it, and nothing after.
    fn ended(&self) -> i32 {
        loop {
            if let Call::Ended(end) = self.calls.recv_timeout(LONG).unwrap() {
                assert!(self.calls.recv().is_err());
                return end;
            }
        }
    }
}

#[test]
fn an_engine_runs_ends_and_runs_again() {
    let _alone = alone();
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();

    let mut core = Core::open(&root).unwrap();
    core.hello(&root);
    let create = json!({ "words": 12, "policy": "user_presence", "copy": false });
    let refused = core.call("chrome", "vault.create", create);
    let code = &refused["error"]["code"];
    assert_eq!(code, "key_store_unavailable", "{refused}");
    // One at a time.
    assert_eq!(Core::open(&root).err(), Some(FREEDOM_CORE_ERR_RUNNING));
    freedom_core_close(core.engine);
    assert_eq!(core.ended(), FREEDOM_CORE_END_CLOSED);
    assert_eq!(core.send(1, b"{}"), FREEDOM_CORE_ERR_ENDED);

    let mut next = Core::open(&root).unwrap();
    assert_ne!(next.engine, core.engine);
    // The last one's number reaches nothing.
    assert_eq!(core.send(1, b"{}"), FREEDOM_CORE_ERR_ENDED);
    freedom_core_close(core.engine);
    next.hello(&root);
    let status = next.call("chrome", "vault.status", json!({}));
    assert_eq!(status["result"]["exists"], false, "{status}");
    // A frame it can't take ends it, and nothing else.
    assert_eq!(next.send(0x0f, b""), FREEDOM_CORE_OK);
    assert_eq!(next.ended(), FREEDOM_CORE_END_PROTOCOL);
}

#[test]
fn what_is_no_engine_starts_nothing() {
    let _alone = alone();
    let root = tempfile::tempdir().unwrap();
    let mut number = 7;
    let mut open = |config: *const c_char, callbacks| unsafe {
        freedom_core_open(config, callbacks, ptr::null_mut(), &mut number)
    };
    assert_eq!(open(ptr::null(), CALLBACKS), FREEDOM_CORE_ERR_ARGUMENT);
    for text in ["", "{}", "[]", r#"{"identity_dir":"/a"}"#] {
        let text = CString::new(text).unwrap();
        assert_eq!(open(text.as_ptr(), CALLBACKS), FREEDOM_CORE_ERR_ARGUMENT);
    }
    let unknown = config(root.path())
        .into_string()
        .unwrap()
        .replace("bee_root", "bee_rot");
    let unknown = CString::new(unknown).unwrap();
    assert_eq!(open(unknown.as_ptr(), CALLBACKS), FREEDOM_CORE_ERR_ARGUMENT);
    let half = FreedomCoreCallbacks {
        ended: None,
        ..CALLBACKS
    };
    assert_eq!(
        open(config(root.path()).as_ptr(), half),
        FREEDOM_CORE_ERR_ARGUMENT
    );
    assert_eq!(
        open(config(Path::new("relative")).as_ptr(), CALLBACKS),
        FREEDOM_CORE_ERR_DIRECTORY
    );
    assert_eq!(number, 7);

    let send = |engine, payload, length| unsafe { freedom_core_send(engine, 1, payload, length) };
    assert_eq!(send(0, ptr::null(), 0), FREEDOM_CORE_ERR_ENDED);
    assert_eq!(send(0, ptr::null(), 1), FREEDOM_CORE_ERR_ARGUMENT);
    freedom_core_close(0);
    freedom_core_close(u64::MAX);
}

/// Which rules there are is freedom-core's to test. Needs no engine.
#[test]
fn a_page_has_a_key() {
    let key = |url: &CStr| {
        let key = unsafe { freedom_core_page_key(url.as_ptr()) };
        if key.is_null() {
            return None;
        }
        let text = unsafe { CStr::from_ptr(key) }.to_str().unwrap().to_owned();
        unsafe { freedom_core_free_string(key) };
        Some(text)
    };
    assert_eq!(
        key(c"https://App.example/swap?a=1#b").as_deref(),
        Some("https://app.example")
    );
    assert_eq!(key(c"ens://vitalik.eth/x").as_deref(), Some("vitalik.eth"));
    assert_eq!(key(c""), None);
    assert_eq!(key(c"about:blank"), None);
    assert_eq!(key(c"https://\xff.example"), None);
    assert!(unsafe { freedom_core_page_key(ptr::null()) }.is_null());
}

/// The header's numbers are this library's.
#[test]
fn the_header_says_the_same() {
    let header = include_str!("../include/freedom_core.h");
    let value = |name: &str| -> i32 {
        let define = format!("#define {name} ");
        let at = header.find(&define).unwrap_or_else(|| panic!("no {name}"));
        let rest = &header[at + define.len()..];
        rest.split_whitespace().next().unwrap().parse().unwrap()
    };
    let numbers = [
        ("FREEDOM_CORE_OK", FREEDOM_CORE_OK),
        ("FREEDOM_CORE_ERR_ARGUMENT", FREEDOM_CORE_ERR_ARGUMENT),
        ("FREEDOM_CORE_ERR_RUNNING", FREEDOM_CORE_ERR_RUNNING),
        ("FREEDOM_CORE_ERR_DIRECTORY", FREEDOM_CORE_ERR_DIRECTORY),
        ("FREEDOM_CORE_ERR_THREAD", FREEDOM_CORE_ERR_THREAD),
        ("FREEDOM_CORE_ERR_ENDED", FREEDOM_CORE_ERR_ENDED),
        ("FREEDOM_CORE_ERR_SIZE", FREEDOM_CORE_ERR_SIZE),
        ("FREEDOM_CORE_END_CLOSED", FREEDOM_CORE_END_CLOSED),
        ("FREEDOM_CORE_END_INTERNAL", FREEDOM_CORE_END_INTERNAL),
        ("FREEDOM_CORE_END_STORAGE", FREEDOM_CORE_END_STORAGE),
        ("FREEDOM_CORE_END_LOCK_HELD", FREEDOM_CORE_END_LOCK_HELD),
        ("FREEDOM_CORE_END_PROTOCOL", FREEDOM_CORE_END_PROTOCOL),
        ("FREEDOM_CORE_NODE_WALLET", FREEDOM_CORE_NODE_WALLET),
        ("FREEDOM_CORE_NODE_OWN", FREEDOM_CORE_NODE_OWN),
        (
            "FREEDOM_CORE_NODE_AFTER_UNLOCK",
            FREEDOM_CORE_NODE_AFTER_UNLOCK,
        ),
        ("FREEDOM_CORE_NODE_STOPPED", FREEDOM_CORE_NODE_STOPPED),
        ("FREEDOM_CORE_NODE_RUNNING", FREEDOM_CORE_NODE_RUNNING),
        ("FREEDOM_CORE_NODE_NOT_READY", FREEDOM_CORE_NODE_NOT_READY),
        (
            "FREEDOM_CORE_NODE_UNAVAILABLE",
            FREEDOM_CORE_NODE_UNAVAILABLE,
        ),
        ("FREEDOM_CORE_NODE_STORAGE", FREEDOM_CORE_NODE_STORAGE),
        ("FREEDOM_CORE_NODE_FAILED", FREEDOM_CORE_NODE_FAILED),
    ];
    assert_eq!(
        header.matches("#define FREEDOM_CORE_").count(),
        numbers.len() + 1
    );
    for (name, number) in numbers {
        assert_eq!(value(name), number, "{name}");
    }
}
