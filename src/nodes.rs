//! The nodes in the app's process that start with a key the engine keeps
//! (`freedom_core_start_swarm`, `freedom_core_start_radicle`,
//! include/freedom_core.h; freedom-core's design 0020). The engine says which
//! identity a node has. A key goes from it to the node here, in Rust, and
//! Swift never has it.
//!
//! **A start is one step, and a stop waits for it.** Each node has one lock,
//! held from the question to the engine until the node runs with all that
//! belongs to it, and for the whole of a stop. A stop also ends the starts
//! that were asked for before it and still wait.

#[cfg(feature = "radicle")]
use std::ffi::CString;
use std::ffi::{c_char, c_void, CStr};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use ant_ffi::{ant_free_string, ant_init_with_config, ant_shutdown, ant_stop_gateway, AntHandle};
use freedom_cored::embed::{Node, NodeKey, NodeStart, NodeStartError};
use serde_json::{Map, Value};
use zeroize::Zeroizing;

use crate::freedom_core::{running, FREEDOM_CORE_ERR_ARGUMENT, FREEDOM_CORE_ERR_ENDED};

pub const FREEDOM_CORE_NODE_WALLET: i32 = 10;
pub const FREEDOM_CORE_NODE_OWN: i32 = 11;
pub const FREEDOM_CORE_NODE_AFTER_UNLOCK: i32 = 12;
pub const FREEDOM_CORE_NODE_STOPPED: i32 = 13;
pub const FREEDOM_CORE_NODE_RUNNING: i32 = 14;
pub const FREEDOM_CORE_NODE_NOT_READY: i32 = 15;
pub const FREEDOM_CORE_NODE_UNAVAILABLE: i32 = 16;
pub const FREEDOM_CORE_NODE_STORAGE: i32 = 17;
pub const FREEDOM_CORE_NODE_FAILED: i32 = 18;

/// What the app does with a Swarm node before anyone else has it.
pub type FreedomCoreSwarmSetup = unsafe extern "C" fn(*mut c_void, *mut AntHandle) -> bool;

/// A node's starts and stops, one at a time, over what is there of it.
struct Turns<T> {
    /// How many stops were asked for.
    stops: AtomicU64,
    node: Mutex<T>,
}

impl<T> Turns<T> {
    const fn new(node: T) -> Turns<T> {
        Turns {
            stops: AtomicU64::new(0),
            node: Mutex::new(node),
        }
    }

    fn lock(&self) -> MutexGuard<'_, T> {
        self.node.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What a start has to know of the stops, first of all it does: those
    /// from here on are after it.
    fn asked(&self) -> u64 {
        self.stops.load(Ordering::SeqCst)
    }

    /// `start`, in its turn. If there was a stop since it was [`asked`] for,
    /// it isn't done, or `end` ends what it made.
    ///
    /// [`asked`]: Turns::asked
    fn start(
        &self,
        asked: u64,
        start: impl FnOnce(&mut T) -> i32,
        end: impl FnOnce(&mut T),
    ) -> i32 {
        let mut node = self.lock();
        let stopped = || self.stops.load(Ordering::SeqCst) != asked;
        if stopped() {
            return FREEDOM_CORE_NODE_STOPPED;
        }
        let came = start(&mut node);
        if matches!(came, FREEDOM_CORE_NODE_WALLET | FREEDOM_CORE_NODE_OWN) && stopped() {
            end(&mut node);
            return FREEDOM_CORE_NODE_STOPPED;
        }
        came
    }

    fn stop<R>(&self, stop: impl FnOnce(&mut T) -> R) -> R {
        self.stops.fetch_add(1, Ordering::SeqCst);
        stop(&mut self.lock())
    }
}

/// The Swarm node that runs.
struct Swarm(*mut AntHandle);

// SAFETY: Ant's functions take the handle from any thread.
unsafe impl Send for Swarm {}

impl Swarm {
    fn end(self) {
        // SAFETY: Ant gave the handle to `freedom_core_start_swarm`, and
        // whoever ends the node takes this, so it is over once.
        unsafe {
            ant_stop_gateway(self.0);
            ant_shutdown(self.0);
        }
    }
}

static SWARM: Turns<Option<Swarm>> = Turns::new(None);
/// Whether it runs. The node itself is in libradicle's own slot.
#[cfg(feature = "radicle")]
static RADICLE: Turns<bool> = Turns::new(false);

/// What the engine says `node` starts with, or the number for why it
/// doesn't.
fn asked(engine: u64, node: Node) -> Result<Option<NodeKey>, i32> {
    let engine = running(engine).ok_or(FREEDOM_CORE_ERR_ENDED)?;
    match engine.node_start(node) {
        Ok(NodeStart::Wallet(key) | NodeStart::Kept(key)) => Ok(Some(key)),
        Ok(NodeStart::Own) => Ok(None),
        Ok(NodeStart::AfterUnlock) => Err(FREEDOM_CORE_NODE_AFTER_UNLOCK),
        Err(NodeStartError::NotReady) => Err(FREEDOM_CORE_NODE_NOT_READY),
        Err(NodeStartError::Ended) => Err(FREEDOM_CORE_ERR_ENDED),
        Err(NodeStartError::Unavailable) => Err(FREEDOM_CORE_NODE_UNAVAILABLE),
        Err(NodeStartError::Storage) => Err(FREEDOM_CORE_NODE_STORAGE),
    }
}

/// Ant's config, without an identity: that is the engine's to say. `None`:
/// it is no object, or it names one.
fn swarm_config(text: &str) -> Option<Map<String, Value>> {
    if text.is_empty() {
        return Some(Map::new());
    }
    let config: Map<String, Value> = serde_json::from_str(text).ok()?;
    (!config.contains_key("identity_json")).then_some(config)
}

/// `config` for Ant, NUL-terminated, with the wallet's key where there is
/// one. The nonce is 32 zero bytes, as on desktop, so the wallet has the same
/// overlay on both. The text is wiped, and has its room from the start, so
/// nothing of it is left behind by a buffer that grew.
fn with_identity(config: &Map<String, Value>, key: Option<&[u8; 32]>) -> Option<Zeroizing<Vec<u8>>> {
    let rest = serde_json::to_string(config).ok()?;
    let mut text = Zeroizing::new(Vec::with_capacity(rest.len() + 256));
    let room = text.capacity();
    text.push(b'{');
    if let Some(key) = key {
        text.extend_from_slice(br#""identity_json":"{\"signing_key\":\""#);
        for byte in key {
            text.push(digit(byte >> 4));
            text.push(digit(byte & 15));
        }
        text.extend_from_slice(br#"\",\"overlay_nonce\":\""#);
        text.extend_from_slice(&[b'0'; 64]);
        text.extend_from_slice(br#"\"}""#);
        if !config.is_empty() {
            text.push(b',');
        }
    }
    text.extend_from_slice(rest.strip_prefix('{')?.as_bytes());
    text.push(0);
    debug_assert_eq!(text.capacity(), room, "it grew, and left the key behind");
    Some(text)
}

fn digit(value: u8) -> u8 {
    match value {
        0..=9 => b'0' + value,
        _ => b'a' + value - 10,
    }
}

/// # Safety
///
/// `text` is null, or a NUL-terminated string that lives as long as `'a`.
unsafe fn text<'a>(text: *const c_char) -> Option<&'a str> {
    if text.is_null() {
        return None;
    }
    // SAFETY: not null, and the caller vouches for the rest.
    unsafe { CStr::from_ptr(text) }.to_str().ok()
}

/// Gives `message` to the caller, who frees it.
///
/// # Safety
///
/// `out` is null or can be written to, and `message` is null or this
/// library's to free.
unsafe fn give(out: *mut *mut c_char, message: *mut c_char) {
    if out.is_null() {
        // SAFETY: the caller vouches for it.
        unsafe { freedom_core_free_string(message) };
    } else {
        // SAFETY: not null, and the caller vouches for the rest.
        unsafe { out.write(message) };
    }
}

/// Starts the Swarm node. See include/freedom_core.h.
///
/// # Safety
///
/// `folder` is a NUL-terminated string, `config_json` is one or null,
/// `out_node` can be written to, `out_error` is null or can be, and `setup`
/// may be called with `context` on this thread.
#[no_mangle]
pub unsafe extern "C" fn freedom_core_start_swarm(
    engine: u64,
    folder: *const c_char,
    config_json: *const c_char,
    own: bool,
    setup: Option<FreedomCoreSwarmSetup>,
    context: *mut c_void,
    out_node: *mut *mut AntHandle,
    out_error: *mut *mut c_char,
) -> i32 {
    let turn = SWARM.asked();
    // SAFETY: the caller vouches for both, and null is nothing to free.
    unsafe {
        give(out_error, ptr::null_mut());
        if !out_node.is_null() {
            out_node.write(ptr::null_mut());
        }
    }
    // SAFETY: the caller vouches for both.
    let named = unsafe { text(folder) }.is_some_and(|folder| Path::new(folder).is_absolute());
    let config = match config_json.is_null() {
        true => Some(""),
        // SAFETY: as above.
        false => unsafe { text(config_json) },
    };
    let (true, Some(config), Some(setup), false) = (
        named,
        config.and_then(swarm_config),
        setup,
        out_node.is_null(),
    ) else {
        return FREEDOM_CORE_ERR_ARGUMENT;
    };
    // SAFETY: not null, and the caller vouches for the rest.
    let hand_out = |node: *mut AntHandle| unsafe { out_node.write(node) };
    let mut error = ptr::null_mut();
    let came = SWARM.start(
        turn,
        |node| {
            if node.is_some() {
                return FREEDOM_CORE_NODE_RUNNING;
            }
            let key = match own {
                true => None,
                false => match asked(engine, Node::Swarm) {
                    Ok(key) => key,
                    Err(why) => return why,
                },
            };
            let Some(config) = with_identity(&config, key.as_ref().map(NodeKey::expose)) else {
                return FREEDOM_CORE_ERR_ARGUMENT;
            };
            // SAFETY: both are NUL-terminated, and Ant only reads them.
            let started =
                unsafe { ant_init_with_config(folder, config.as_ptr().cast(), &mut error) };
            if started.is_null() {
                return FREEDOM_CORE_NODE_FAILED;
            }
            let started = Swarm(started);
            // SAFETY: the caller vouches for the function and its context.
            if !unsafe { setup(context, started.0) } {
                started.end();
                return FREEDOM_CORE_NODE_FAILED;
            }
            hand_out(started.0);
            *node = Some(started);
            match key {
                Some(_) => FREEDOM_CORE_NODE_WALLET,
                None => FREEDOM_CORE_NODE_OWN,
            }
        },
        |node| {
            hand_out(ptr::null_mut());
            if let Some(node) = node.take() {
                node.end();
            }
        },
    );
    // SAFETY: the caller vouches for the pointer, and the message is Ant's.
    unsafe { give(out_error, error) };
    came
}

/// Ends the Swarm node. See include/freedom_core.h.
#[no_mangle]
pub extern "C" fn freedom_core_stop_swarm() {
    SWARM.stop(|node| {
        if let Some(node) = node.take() {
            node.end();
        }
    });
}

/// Frees a string these functions gave out. See include/freedom_core.h.
///
/// # Safety
///
/// `string` is null, or came from one of them and is freed once.
#[no_mangle]
pub unsafe extern "C" fn freedom_core_free_string(string: *mut c_char) {
    // SAFETY: each is a `CString`'s, as Ant's are, and null is nothing to
    // Ant's function.
    unsafe { ant_free_string(string) }
}

/// An answer of libradicle's, for the caller to free.
#[cfg(feature = "radicle")]
fn answered(answer: String) -> *mut c_char {
    CString::new(answer).map_or(ptr::null_mut(), CString::into_raw)
}

/// Whether an answer of libradicle's says that it failed.
#[cfg(feature = "radicle")]
fn failed(answer: &str) -> bool {
    serde_json::from_str::<Map<String, Value>>(answer)
        .map_or(true, |answer| answer.contains_key("error"))
}

/// Starts the Radicle node. See include/freedom_core.h.
///
/// # Safety
///
/// `home` and `alias` are NUL-terminated strings, and `out_answer` is null or
/// can be written to.
#[cfg(feature = "radicle")]
#[no_mangle]
pub unsafe extern "C" fn freedom_core_start_radicle(
    engine: u64,
    home: *const c_char,
    alias: *const c_char,
    out_answer: *mut *mut c_char,
) -> i32 {
    let turn = RADICLE.asked();
    // SAFETY: the caller vouches for it, and null is nothing to free.
    unsafe { give(out_answer, ptr::null_mut()) };
    // SAFETY: the caller vouches for both.
    let (home, alias) = unsafe { (text(home), text(alias)) };
    let home = home.filter(|home| Path::new(home).is_absolute());
    let (Some(home), Some(alias)) = (home, alias) else {
        return FREEDOM_CORE_ERR_ARGUMENT;
    };
    let (home, alias) = (home.to_owned(), alias.to_owned());
    let mut answer = ptr::null_mut();
    let came = RADICLE.start(
        turn,
        |runs| {
            if *runs {
                return FREEDOM_CORE_NODE_RUNNING;
            }
            let key = match asked(engine, Node::Radicle) {
                Ok(key) => key,
                Err(why) => return why,
            };
            let (came, said) = match key {
                // libradicle wipes the bytes it is given.
                Some(key) => (
                    FREEDOM_CORE_NODE_WALLET,
                    libradicle_uniffi::start_with_key(home, alias, key.expose().to_vec()),
                ),
                None => (FREEDOM_CORE_NODE_OWN, libradicle_uniffi::start(home, alias)),
            };
            *runs = !failed(&said);
            answer = answered(said);
            match *runs {
                true => came,
                false => FREEDOM_CORE_NODE_FAILED,
            }
        },
        |runs| {
            *runs = false;
            let _ = libradicle_uniffi::shutdown();
        },
    );
    if came == FREEDOM_CORE_NODE_STOPPED {
        // Who the node was that is gone.
        // SAFETY: it is ours, and null from here on.
        unsafe { freedom_core_free_string(std::mem::replace(&mut answer, ptr::null_mut())) };
    }
    // SAFETY: the caller vouches for the pointer, and the answer is ours.
    unsafe { give(out_answer, answer) };
    came
}

/// Ends the Radicle node. See include/freedom_core.h.
#[cfg(feature = "radicle")]
#[no_mangle]
pub extern "C" fn freedom_core_stop_radicle() -> *mut c_char {
    let ended = RADICLE.stop(|runs| {
        let was = std::mem::replace(runs, false);
        was.then(libradicle_uniffi::shutdown)
    });
    ended.map_or(ptr::null_mut(), answered)
}

#[cfg(test)]
pub(crate) mod tests;
