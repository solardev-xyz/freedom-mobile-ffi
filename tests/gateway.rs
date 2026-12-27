//! `freedom_gateway_*` through its C functions: what is never dialed, and
//! that each request is answered once.
#![cfg(feature = "core")]

use std::ffi::{c_void, CString};
use std::net::TcpListener;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use freedom_mobile_ffi::gateway::*;

type Answer = (i32, Vec<u8>);

unsafe extern "C" fn done(context: *mut c_void, status: i32, body: *const u8, length: usize) {
    let told = unsafe { Box::from_raw(context.cast::<Sender<Answer>>()) };
    let body = unsafe { std::slice::from_raw_parts(body, length) }.to_vec();
    told.send((status, body)).unwrap();
}

fn ask(url: &str, body: Option<&[u8]>) -> (u64, Receiver<Answer>) {
    let (told, answer) = channel();
    let url = CString::new(url).unwrap();
    let (body, length) = body.map_or((std::ptr::null(), 0), |b| (b.as_ptr(), b.len()));
    let context = Box::into_raw(Box::new(told)).cast();
    let number =
        unsafe { freedom_gateway_fetch(url.as_ptr(), body, length, 1 << 20, context, Some(done)) };
    (number, answer)
}

fn answer(asked: (u64, Receiver<Answer>)) -> i32 {
    let (status, body) = asked.1.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(body.is_empty());
    status
}

#[test]
fn nothing_local_is_dialed() {
    let here = TcpListener::bind("127.0.0.1:0").unwrap();
    here.set_nonblocking(true).unwrap();
    let port = here.local_addr().unwrap().port();
    for url in [
        format!("https://localhost:{port}/"),
        format!("https://127.0.0.1:{port}/"),
        format!("https://2130706433:{port}/"),
        format!("https://[::1]:{port}/"),
        format!("https://[::ffff:127.0.0.1]:{port}/"),
        format!("http://localhost:{port}/"),
        format!("https://user@localhost:{port}/"),
        "https://expyuzz4wqqyqhjn.onion/".into(),
        "ftp://example.com/".into(),
        "example.com".into(),
        String::new(),
    ] {
        assert_eq!(answer(ask(&url, None)), FREEDOM_GATEWAY_REFUSED, "{url}");
        assert_eq!(
            answer(ask(&url, Some(b"{}"))),
            FREEDOM_GATEWAY_REFUSED,
            "{url}"
        );
    }
    assert!(here.accept().is_err());
}

#[test]
fn a_cancelled_request_is_answered_once() {
    let asked = ask("https://gateway.example/", None);
    freedom_gateway_cancel(asked.0);
    freedom_gateway_cancel(asked.0);
    freedom_gateway_cancel(0);
    // Its name may have been found not to exist first.
    let status = answer(asked);
    assert!([FREEDOM_GATEWAY_CANCELLED, FREEDOM_GATEWAY_NETWORK].contains(&status));
}

/// Needs the network: `cargo test -- --ignored`.
#[test]
#[ignore = "asks a public server"]
fn a_public_gateway_answers() {
    let (_, answer) = ask("https://example.com/", None);
    let (status, body) = answer.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(status, 200);
    assert!(!body.is_empty());
    // A public name for a private address, unless this network's own
    // resolver already hides it.
    let (_, answer) = ask("https://localtest.me/", None);
    let (status, _) = answer.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!([FREEDOM_GATEWAY_REFUSED, FREEDOM_GATEWAY_NETWORK].contains(&status));
}
