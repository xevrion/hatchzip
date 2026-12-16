//! The proxy variables are honoured, NO_PROXY included. A file of its own,
//! so changing the environment can't affect another test running at the
//! same time.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

use hatchzip_updater::fetch::Client;
use hatchzip_updater::{Error, Keys};

/// Answers every request with a body that is not a feed, so a request that
/// got here fails as malformed, and one that went to the proxy fails as a
/// network error.
fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                line.clear();
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        }
    });
    base
}

#[test]
fn proxy_variables_are_used_and_no_proxy_bypasses_them() {
    let base = serve();
    let keys = Keys::new(Vec::new());
    // Nothing listens on port 9: anything sent to this proxy fails.
    // SAFETY: the only test in this process, so no other thread reads the
    // environment meanwhile.
    unsafe {
        for name in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "no_proxy",
        ] {
            std::env::remove_var(name);
        }
        std::env::set_var("ALL_PROXY", "http://127.0.0.1:9");
        std::env::set_var("NO_PROXY", "127.0.0.1");
    }
    let err = Client::local(&base).fetch_feed(&keys).unwrap_err();
    assert!(
        matches!(err, Error::Malformed(_)),
        "NO_PROXY ignored: {err}"
    );

    // SAFETY: as above.
    unsafe { std::env::remove_var("NO_PROXY") };
    let err = Client::local(&base).fetch_feed(&keys).unwrap_err();
    assert!(matches!(err, Error::Network(_)), "proxy not used: {err}");
}
