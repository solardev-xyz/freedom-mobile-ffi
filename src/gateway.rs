//! Requests to the gateways that contracts name (`freedom_gateway_*`,
//! include/freedom_gateway.h): the host's half of freedom-core's
//! `shell.gateway` (its design 0004, CCIP-Read). An app's own HTTP client
//! can't judge the address it connects to, and a check before the request
//! would leave DNS rebinding open. So the judgment is this client's resolver.

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use freedom_ipfs_addr::{
    check_address, classify_url, parse_url, Nat64Prefix, Nat64State, Target, UrlTarget,
};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

pub const FREEDOM_GATEWAY_NETWORK: i32 = -1;
pub const FREEDOM_GATEWAY_REFUSED: i32 = -2;
pub const FREEDOM_GATEWAY_TOO_LARGE: i32 = -3;
pub const FREEDOM_GATEWAY_CANCELLED: i32 = -4;

/// The name whose IPv6 answers show a network's NAT64 prefixes (RFC 7050).
const IPV4_ONLY: &str = "ipv4only.arpa.";

/// A name's addresses, the public ones only.
struct PublicOnly;

#[derive(Debug, thiserror::Error)]
#[error("no public address")]
struct NotPublic;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let (found, prefixes) = tokio::join!(
                tokio::net::lookup_host((name.as_str(), 0)),
                tokio::net::lookup_host((IPV4_ONLY, 0)),
            );
            let public = public(found?, &nat64(prefixes.ok()));
            if public.is_empty() {
                return Err(NotPublic.into());
            }
            Ok(Box::new(public.into_iter()) as Addrs)
        })
    }
}

fn nat64(answer: Option<impl Iterator<Item = SocketAddr>>) -> Nat64State {
    let Some(answer) = answer else {
        return Nat64State::unknown([]);
    };
    Nat64State::known(answer.flat_map(|found| match found.ip() {
        IpAddr::V6(ip) => Nat64Prefix::in_ipv4only_answer(ip),
        IpAddr::V4(_) => Vec::new(),
    }))
}

fn public(found: impl Iterator<Item = SocketAddr>, nat64: &Nat64State) -> Vec<SocketAddr> {
    found
        .filter_map(|found| check_address(found.ip(), nat64).ok())
        .map(|ip| SocketAddr::new(ip, 0))
        .collect()
}

struct Gateways {
    runtime: Runtime,
    client: reqwest::Client,
}

/// Made with the first request. `None` where the system has no thread or no
/// randomness left.
static GATEWAYS: LazyLock<Option<Gateways>> = LazyLock::new(|| {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("gateway")
        .enable_all()
        .build()
        .ok()?;
    let client = reqwest::Client::builder()
        .dns_resolver(Arc::new(PublicOnly))
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .no_proxy()
        .pool_idle_timeout(Duration::from_secs(30))
        .build()
        .ok()?;
    Some(Gateways { runtime, client })
});

/// One request's answer: its status, with a 2xx one's body.
async fn fetch(
    client: &reqwest::Client,
    url: &str,
    body: Option<Vec<u8>>,
    limit: usize,
) -> Result<(i32, Vec<u8>), i32> {
    let url = parse_url(url).map_err(|_| FREEDOM_GATEWAY_REFUSED)?;
    let Ok(UrlTarget {
        secure: true,
        target: Target::Name(_),
        ..
    }) = classify_url(&url)
    else {
        return Err(FREEDOM_GATEWAY_REFUSED);
    };
    let request = match body {
        Some(body) => client
            .post(url)
            .header(CONTENT_TYPE, "application/json")
            .body(body),
        None => client.get(url),
    };
    let mut answer = request
        .header(ACCEPT, "application/json")
        .send()
        .await
        .map_err(failure)?;
    let status = i32::from(answer.status().as_u16());
    let mut body = Vec::new();
    if answer.status().is_success() {
        while let Some(chunk) = answer.chunk().await.map_err(failure)? {
            if chunk.len() > limit - body.len() {
                return Err(FREEDOM_GATEWAY_TOO_LARGE);
            }
            body.extend_from_slice(&chunk);
        }
    }
    Ok((status, body))
}

fn failure(error: reqwest::Error) -> i32 {
    let mut cause: Option<&dyn std::error::Error> = Some(&error);
    while let Some(error) = cause {
        if error.is::<NotPublic>() {
            return FREEDOM_GATEWAY_REFUSED;
        }
        cause = error.source();
    }
    FREEDOM_GATEWAY_NETWORK
}

/// Who is told, once.
struct Asker {
    context: *mut c_void,
    done: unsafe extern "C" fn(*mut c_void, i32, *const u8, usize),
}

// SAFETY: the header says that `done` may be called from another thread.
unsafe impl Send for Asker {}

impl Asker {
    fn tell(self, answer: Result<(i32, Vec<u8>), i32>) {
        let (status, body) = answer.unwrap_or_else(|failure| (failure, Vec::new()));
        // SAFETY: the caller vouched for the function and its context until
        // this one call, and the body lives through it.
        unsafe { (self.done)(self.context, status, body.as_ptr(), body.len()) }
    }
}

/// The requests under way, each with what cancels it, and the last number.
#[derive(Default)]
struct Running {
    last: u64,
    requests: HashMap<u64, oneshot::Sender<()>>,
}

static RUNNING: LazyLock<Mutex<Running>> = LazyLock::new(Mutex::default);

fn running() -> MutexGuard<'static, Running> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Asks a gateway. See include/freedom_gateway.h.
///
/// # Safety
///
/// `url` is a NUL-terminated string, `body` is null or points to `length`
/// bytes, and `context` may be used from another thread until `done` has
/// returned.
#[no_mangle]
pub unsafe extern "C" fn freedom_gateway_fetch(
    url: *const c_char,
    body: *const u8,
    length: usize,
    limit: usize,
    context: *mut c_void,
    done: Option<unsafe extern "C" fn(*mut c_void, i32, *const u8, usize)>,
) -> u64 {
    let (false, Some(done)) = (url.is_null(), done) else {
        return 0;
    };
    // SAFETY: not null, and the caller vouches for the rest.
    let url = unsafe { CStr::from_ptr(url) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: as above.
    let body =
        (!body.is_null()).then(|| unsafe { std::slice::from_raw_parts(body, length) }.to_vec());
    let asker = Asker { context, done };
    let (cancel, cancelled) = oneshot::channel();
    let number = {
        let mut running = running();
        running.last += 1;
        let number = running.last;
        running.requests.insert(number, cancel);
        number
    };
    let Some(gateways) = GATEWAYS.as_ref() else {
        running().requests.remove(&number);
        asker.tell(Err(FREEDOM_GATEWAY_NETWORK));
        return number;
    };
    gateways.runtime.spawn(async move {
        let answer = tokio::select! {
            _ = cancelled => Err(FREEDOM_GATEWAY_CANCELLED),
            answer = fetch(&gateways.client, &url, body, limit) => answer,
        };
        // Whoever has cancelled it hears that, whatever came meanwhile.
        let is_wanted = running().requests.remove(&number).is_some();
        asker.tell(match is_wanted {
            true => answer,
            false => Err(FREEDOM_GATEWAY_CANCELLED),
        });
    });
    number
}

/// Ends a request. See include/freedom_gateway.h.
#[no_mangle]
pub extern "C" fn freedom_gateway_cancel(request: u64) {
    // Dropped or told, its receiver hears it.
    running().requests.remove(&request);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(ip: [u8; 4]) -> SocketAddr {
        SocketAddr::from((ip, 0))
    }

    fn v6(ip: &str) -> SocketAddr {
        SocketAddr::new(IpAddr::V6(ip.parse().unwrap()), 0)
    }

    #[test]
    fn only_public_addresses_are_dialed() {
        let none = nat64(Some([v4([192, 0, 0, 170])].into_iter()));
        let found = [
            v4([192, 168, 1, 1]),
            v4([127, 0, 0, 1]),
            v4([1, 1, 1, 1]),
            v6("::1"),
            v6("fe80::1"),
            v6("fd00::1"),
            v6("2002:a00:1::1"),
            v6("2606:4700::1111"),
        ];
        let public = public(found.into_iter(), &none);
        assert_eq!(public, [v4([1, 1, 1, 1]), v6("2606:4700::1111")]);
    }

    #[test]
    fn a_networks_own_nat64_prefix_hides_no_private_address() {
        let learned = nat64(Some([v6("2a00:1:2:3::192.0.0.170")].into_iter()));
        let found = || [v6("2a00:1:2:3::10.0.0.1"), v6("2a00:1:2:3::1.1.1.1")].into_iter();
        assert_eq!(public(found(), &learned), [v6("2a00:1:2:3::1.1.1.1")]);
        // While the prefixes aren't known, neither of them can be judged.
        let unknown = nat64(None::<std::vec::IntoIter<SocketAddr>>);
        assert_eq!(public(found(), &unknown), []);
    }

    unsafe extern "C" fn told(context: *mut c_void, status: i32, _: *const u8, _: usize) {
        let told = unsafe { Box::from_raw(context.cast::<std::sync::mpsc::Sender<i32>>()) };
        told.send(status).unwrap();
    }

    /// Both are there when its turn comes: that it was cancelled, and what
    /// came of it.
    #[test]
    fn whoever_cancelled_a_request_hears_that() {
        let (go, goes_on) = std::sync::mpsc::channel::<()>();
        let runtime = &GATEWAYS.as_ref().unwrap().runtime;
        runtime.spawn(async move { goes_on.recv().unwrap() });
        let (told_to, statuses) = std::sync::mpsc::channel();
        for _ in 0..64 {
            let context = Box::into_raw(Box::new(told_to.clone())).cast();
            let (url, none) = (c"no address", std::ptr::null());
            let request =
                unsafe { freedom_gateway_fetch(url.as_ptr(), none, 0, 1, context, Some(told)) };
            freedom_gateway_cancel(request);
        }
        drop(told_to);
        go.send(()).unwrap();
        let statuses: Vec<i32> = statuses.iter().collect();
        assert_eq!(statuses, [FREEDOM_GATEWAY_CANCELLED; 64]);
    }
}
