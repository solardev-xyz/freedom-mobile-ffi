//! freedom-core's engine in the app's process (`freedom_core_*`,
//! include/freedom_core.h): the wallet's vault, approvals, names, chain
//! data and stores, as desktop runs them in `freedom-cored`. Swift speaks
//! the same frames as desktop's main process; freedom-core's design 0018
//! says what they are and how an engine ends.
//!
//! This is the C layer only. The engine is [`freedom_cored::embed`], which
//! has no `unsafe` of its own.
//!
//! **No pointer stands for an engine.** A process runs one at a time, so
//! this module holds it, and the app names it by the number `open` gave.
//! A call that comes late, for an engine that is gone, finds another number
//! and does nothing: there is nothing to free, and no use after it.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use freedom_cored::embed::{page_key, App, End, Engine, OpenError, Profile, SendError, Stores};
use serde::Deserialize;

pub const FREEDOM_CORE_OK: i32 = 0;
pub const FREEDOM_CORE_ERR_ARGUMENT: i32 = 1;
pub const FREEDOM_CORE_ERR_RUNNING: i32 = 2;
pub const FREEDOM_CORE_ERR_DIRECTORY: i32 = 3;
pub const FREEDOM_CORE_ERR_THREAD: i32 = 4;
pub const FREEDOM_CORE_ERR_ENDED: i32 = 5;
pub const FREEDOM_CORE_ERR_SIZE: i32 = 6;

pub const FREEDOM_CORE_END_CLOSED: i32 = 0;
pub const FREEDOM_CORE_END_INTERNAL: i32 = 1;
pub const FREEDOM_CORE_END_STORAGE: i32 = 2;
pub const FREEDOM_CORE_END_LOCK_HELD: i32 = 3;
pub const FREEDOM_CORE_END_PROTOCOL: i32 = 4;

/// What the engine calls, each with the `context` given beside them.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FreedomCoreCallbacks {
    pub frame: Option<unsafe extern "C" fn(*mut c_void, u8, *const u8, usize)>,
    pub log: Option<unsafe extern "C" fn(*mut c_void, *const c_char)>,
    pub ended: Option<unsafe extern "C" fn(*mut c_void, i32)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    identity_dir: PathBuf,
    lock_dir: PathBuf,
    freedom_root: PathBuf,
    bee_root: Option<PathBuf>,
    radicle_root: Option<PathBuf>,
}

/// The app's side: three C functions and what they are called with.
struct Host {
    frame: unsafe extern "C" fn(*mut c_void, u8, *const u8, usize),
    log: unsafe extern "C" fn(*mut c_void, *const c_char),
    ended: unsafe extern "C" fn(*mut c_void, i32),
    context: *mut c_void,
}

// SAFETY: the header asks for callbacks and a context that any thread may
// use, several at once.
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

impl App for Host {
    fn frame(&self, kind: u8, payload: &[u8]) {
        // SAFETY: `open`'s caller vouched for the function and its context
        // until `ended` returns, and `ended` is the last call. The payload
        // is valid for this call.
        unsafe { (self.frame)(self.context, kind, payload.as_ptr(), payload.len()) }
    }

    fn log(&self, line: &str) {
        // JSON holds no NUL.
        if let Ok(line) = CString::new(line) {
            // SAFETY: as in `frame`.
            unsafe { (self.log)(self.context, line.as_ptr()) }
        }
    }

    fn ended(&self, end: End) {
        let end = match end {
            End::Closed => FREEDOM_CORE_END_CLOSED,
            End::Internal => FREEDOM_CORE_END_INTERNAL,
            End::Storage => FREEDOM_CORE_END_STORAGE,
            End::LockHeld => FREEDOM_CORE_END_LOCK_HELD,
            End::Protocol => FREEDOM_CORE_END_PROTOCOL,
        };
        // SAFETY: as in `frame`.
        unsafe { (self.ended)(self.context, end) }
    }
}

/// This process's engine, and the number of the last one opened.
struct Slot {
    number: u64,
    engine: Option<Arc<Engine>>,
}

static SLOT: Mutex<Slot> = Mutex::new(Slot {
    number: 0,
    engine: None,
});

/// Where the engine keeps its keys, and the wallets' backup copies: the
/// Keychain, which it calls itself (freedom-core's design 0019). Swift has
/// no part in it.
fn stores() -> Stores {
    #[cfg(test)]
    return crate::nodes::tests::stores();
    #[cfg(all(target_os = "ios", not(test)))]
    return Stores::keychain();
    #[cfg(not(any(target_os = "ios", test)))]
    Stores::none()
}

fn slot() -> MutexGuard<'static, Slot> {
    SLOT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The engine with this number, unless it is over.
pub(crate) fn running(number: u64) -> Option<Arc<Engine>> {
    let slot = slot();
    slot.engine.clone().filter(|_| slot.number == number)
}

/// Starts the engine. See include/freedom_core.h.
///
/// # Safety
///
/// `config_json` is a NUL-terminated string, `out_engine` can be written to,
/// and `context` may be used from any thread until `ended` has returned.
#[no_mangle]
pub unsafe extern "C" fn freedom_core_open(
    config_json: *const c_char,
    callbacks: FreedomCoreCallbacks,
    context: *mut c_void,
    out_engine: *mut u64,
) -> i32 {
    if config_json.is_null() || out_engine.is_null() {
        return FREEDOM_CORE_ERR_ARGUMENT;
    }
    // SAFETY: not null, and the caller vouches for the rest.
    let config = unsafe { CStr::from_ptr(config_json) };
    let Ok(config) = serde_json::from_slice::<Config>(config.to_bytes()) else {
        return FREEDOM_CORE_ERR_ARGUMENT;
    };
    let FreedomCoreCallbacks {
        frame: Some(frame),
        log: Some(log),
        ended: Some(ended),
    } = callbacks
    else {
        return FREEDOM_CORE_ERR_ARGUMENT;
    };
    let profile = Profile {
        identity_dir: config.identity_dir,
        lock_dir: config.lock_dir,
        freedom_root: config.freedom_root,
        bee_root: config.bee_root,
        radicle_root: config.radicle_root,
    };
    let host = Host {
        frame,
        log,
        ended,
        context,
    };
    // Held until the number is out: the engine may end before this returns,
    // and `ended` may open the next one, which then waits here.
    let mut slot = slot();
    match Engine::open(profile, stores(), Arc::new(host)) {
        Ok(engine) => {
            slot.number += 1;
            slot.engine = Some(Arc::new(engine));
            // SAFETY: not null, and the caller vouches for the rest.
            unsafe { out_engine.write(slot.number) };
            FREEDOM_CORE_OK
        }
        Err(OpenError::Running) => FREEDOM_CORE_ERR_RUNNING,
        Err(OpenError::Directory) => FREEDOM_CORE_ERR_DIRECTORY,
        Err(OpenError::Thread) => FREEDOM_CORE_ERR_THREAD,
    }
}

/// Sends one frame. See include/freedom_core.h.
///
/// # Safety
///
/// `payload` points to `length` bytes, or `length` is 0.
#[no_mangle]
pub unsafe extern "C" fn freedom_core_send(
    engine: u64,
    kind: u8,
    payload: *const u8,
    length: usize,
) -> i32 {
    let payload = if length == 0 {
        &[]
    } else if payload.is_null() {
        return FREEDOM_CORE_ERR_ARGUMENT;
    } else {
        // SAFETY: not null, and the caller vouches for the rest.
        unsafe { std::slice::from_raw_parts(payload, length) }
    };
    // Not held while it sends: that may wait, and `close` ends the wait.
    match running(engine).map(|engine| engine.send(kind, payload)) {
        Some(Ok(())) => FREEDOM_CORE_OK,
        Some(Err(SendError::Size)) => FREEDOM_CORE_ERR_SIZE,
        Some(Err(SendError::Ended)) | None => FREEDOM_CORE_ERR_ENDED,
    }
}

/// Asks the engine to end, without waiting. See include/freedom_core.h.
#[no_mangle]
pub extern "C" fn freedom_core_close(engine: u64) {
    let mut slot = slot();
    if slot.number == engine {
        // Let go of too: a frame sent from here on is refused.
        if let Some(engine) = slot.engine.take() {
            engine.stop();
        }
    }
}

/// The permission key of the page at `url`. See include/freedom_core.h.
///
/// # Safety
///
/// `url` is a NUL-terminated string, or null.
#[no_mangle]
pub unsafe extern "C" fn freedom_core_page_key(url: *const c_char) -> *mut c_char {
    if url.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: not null, and the caller vouches for the rest.
    let url = unsafe { CStr::from_ptr(url) };
    url.to_str()
        .ok()
        .and_then(page_key)
        .and_then(|key| CString::new(key).ok())
        .map_or(std::ptr::null_mut(), CString::into_raw)
}
