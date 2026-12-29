//! The feed and the download against a local HTTP server, with keys made
//! for each test. Everything a release key signs is signed here the same
//! way, with the `minisign` crate.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Cursor, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use hatchzip_updater::feed::{self, Asset, Decision, Envelope, Feed};
use hatchzip_updater::fetch::Client;
use hatchzip_updater::version::Version;
use hatchzip_updater::{Error, Keys};
use minisign::{KeyPair, PublicKey as SigningPublicKey, SecretKey};
use sha2::{Digest, Sha256};

struct Key {
    pk: SigningPublicKey,
    sk: SecretKey,
}

impl Key {
    fn new() -> Self {
        let pair = KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519).unwrap();
        Self {
            pk: pair.pk,
            sk: pair.sk,
        }
    }

    fn verifier(&self) -> minisign_verify::PublicKey {
        minisign_verify::PublicKey::from_base64(&self.pk.to_base64()).unwrap()
    }

    fn keys(&self) -> Keys {
        Keys::new(vec![self.verifier()])
    }

    fn sign(&self, data: &[u8]) -> String {
        minisign::sign(Some(&self.pk), &self.sk, Cursor::new(data), None, None)
            .unwrap()
            .into_string()
    }
}

fn asset(key: &Key, name: &str, data: &[u8]) -> Asset {
    Asset {
        name: name.to_owned(),
        size: data.len() as u64,
        sha256: Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        signature: key.sign(data),
    }
}

fn feed(version: &str, published: u64, assets: Vec<Asset>) -> Feed {
    Feed {
        product: "hatchzip".into(),
        version: version.into(),
        published,
        notes: "### Fixed\n\n- Something.".into(),
        assets,
    }
}

fn envelope(key: &Key, feed: &Feed) -> Vec<u8> {
    let text = serde_json::to_string(feed).unwrap();
    let signature = key.sign(text.as_bytes());
    serde_json::to_vec(&Envelope {
        feed: text,
        signature,
    })
    .unwrap()
}

type Requests = Arc<Mutex<Vec<String>>>;

/// Serves `files` by path until the test ends, and records each request's
/// head.
fn serve(files: HashMap<String, Vec<u8>>) -> (String, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests: Requests = Arc::default();
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let path = head.split(' ').nth(1).unwrap_or("").to_owned();
            seen.lock().unwrap().push(head);
            let response = match files.get(&path) {
                Some(body) => {
                    let mut r = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    r.extend_from_slice(body);
                    r
                }
                None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            };
            let _ = stream.write_all(&response);
        }
    });
    (base, requests)
}

/// The tests' "now": a day after the feeds they sign were published.
const NOW: u64 = 1_766_086_400;

const FEED_PATH: &str = "/releases/latest/download/hatchzip-update.json";

fn current(v: &str) -> Version {
    Version::parse(v).unwrap()
}

#[test]
fn offers_a_newer_signed_release_and_downloads_it() {
    let key = Key::new();
    let setup = b"pretend setup".repeat(1000);
    let f = feed(
        "0.2.1",
        1_766_000_000,
        vec![asset(&key, "HatchZip-x64-setup.exe", &setup)],
    );
    let (base, requests) = serve(HashMap::from([
        (FEED_PATH.to_owned(), envelope(&key, &f)),
        (
            "/releases/download/v0.2.1/HatchZip-x64-setup.exe".to_owned(),
            setup.clone(),
        ),
    ]));
    let client = Client::local(&base);
    let verified = client.fetch_feed(&key.keys()).unwrap();
    let Decision::Update(release) =
        feed::decide(verified, &current("0.2.0"), Some(1_765_000_000), NOW).unwrap()
    else {
        panic!("0.2.1 is newer than 0.2.0");
    };
    assert_eq!(release.feed.version, "0.2.1");
    assert_eq!(
        client.release_page(&release.version),
        format!("{base}/releases/tag/v0.2.1")
    );

    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("HatchZip-x64-setup.exe");
    let asset = release.asset("HatchZip-x64-setup.exe").unwrap().clone();
    let mut last = (0, 0);
    client
        .download(&release, &asset, &key.keys(), &to, |done, total| {
            last = (done, total)
        })
        .unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), setup);
    assert_eq!(last, (setup.len() as u64, setup.len() as u64));

    // Two plain GETs: no query string, no cookie, nothing about the machine.
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "{requests:?}");
    for head in requests.iter() {
        let first = head.lines().next().unwrap();
        assert!(first.starts_with("GET /releases/"), "{first}");
        assert!(!first.contains('?'), "{first}");
        let lower = head.to_ascii_lowercase();
        assert!(!lower.contains("cookie"), "{head}");
        assert!(lower.contains("user-agent: hatchzip-updater\r\n"), "{head}");
    }
}

#[test]
fn the_same_or_an_older_version_is_never_offered() {
    let key = Key::new();
    for (running, feed_version) in [
        ("0.2.1", "0.2.1"),
        ("0.2.1", "0.2.0"),
        ("0.2.1", "0.2.1-rc.1"),
        // A release candidate is offered only to someone running one.
        ("0.2.1", "0.3.0-rc.1"),
    ] {
        let f = feed(feed_version, 1_766_000_000, vec![]);
        let verified = feed::open(&envelope(&key, &f), &key.keys()).unwrap();
        let decision = feed::decide(verified, &current(running), None, NOW).unwrap();
        assert!(
            matches!(
                decision,
                Decision::Current {
                    published: 1_766_000_000
                }
            ),
            "{running} offered {feed_version}"
        );
    }
    for (running, feed_version) in [("0.3.0-rc.1", "0.3.0-rc.2"), ("0.3.0-rc.2", "0.3.0")] {
        let f = feed(feed_version, 1, vec![]);
        let verified = feed::open(&envelope(&key, &f), &key.keys()).unwrap();
        let decision = feed::decide(verified, &current(running), None, NOW).unwrap();
        assert!(
            matches!(decision, Decision::Update(_)),
            "{running} not offered {feed_version}"
        );
    }
}

#[test]
fn a_feed_older_than_one_seen_is_refused() {
    let key = Key::new();
    let f = feed("0.2.1", 1_766_000_000, vec![]);
    let verified = feed::open(&envelope(&key, &f), &key.keys()).unwrap();
    let err = feed::decide(
        verified.clone(),
        &current("0.2.0"),
        Some(1_766_000_001),
        NOW,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Stale { .. }), "{err}");
    // The same feed again is fine: the app checks every day.
    assert!(feed::decide(verified, &current("0.2.0"), Some(1_766_000_000), NOW).is_ok());
}

#[test]
fn a_feed_signed_by_another_key_is_refused() {
    let ours = Key::new();
    let theirs = Key::new();
    let f = feed("9.9.9", 1_766_000_000, vec![]);
    let err = feed::open(&envelope(&theirs, &f), &ours.keys()).unwrap_err();
    assert!(matches!(err, Error::Signature(_)), "{err}");
}

#[test]
fn a_changed_feed_is_refused() {
    let key = Key::new();
    let f = feed("0.2.1", 1_766_000_000, vec![]);
    let mut env: Envelope = serde_json::from_slice(&envelope(&key, &f)).unwrap();
    env.feed = env.feed.replace("0.2.1", "0.2.9");
    let err = feed::open(&serde_json::to_vec(&env).unwrap(), &key.keys()).unwrap_err();
    assert!(matches!(err, Error::Signature(_)), "{err}");

    // A signature line swapped for garbage, and no envelope at all.
    let mut env: Envelope = serde_json::from_slice(&envelope(&key, &f)).unwrap();
    env.signature = "untrusted comment: x\nnot a signature\n".into();
    assert!(feed::open(&serde_json::to_vec(&env).unwrap(), &key.keys()).is_err());
    let plain = serde_json::to_vec(&f).unwrap();
    assert!(feed::open(&plain, &key.keys()).is_err());
}

#[test]
fn signed_but_unsafe_feeds_are_refused() {
    let key = Key::new();
    let data = b"x";
    let mut cases = Vec::new();
    let mut other_product = feed("0.2.1", 1, vec![]);
    other_product.product = "hatchzip-link".into();
    cases.push(other_product);
    cases.push(feed("../../0.2.1", 1, vec![]));
    let mut bad_name = asset(&key, "HatchZip.exe", data);
    bad_name.name = "../HatchZip.exe".into();
    cases.push(feed("0.2.1", 1, vec![bad_name]));
    let mut bad_sha = asset(&key, "HatchZip.exe", data);
    bad_sha.sha256 = "00".into();
    cases.push(feed("0.2.1", 1, vec![bad_sha]));
    let mut huge = asset(&key, "HatchZip.exe", data);
    huge.size = u64::MAX;
    cases.push(feed("0.2.1", 1, vec![huge]));
    for f in cases {
        let err = feed::open(&envelope(&key, &f), &key.keys()).unwrap_err();
        assert!(matches!(err, Error::Malformed(_)), "{f:?}: {err}");
    }
}

#[test]
fn a_download_that_does_not_match_is_removed() {
    let key = Key::new();
    let other = Key::new();
    let real = b"the real setup".to_vec();
    let name = "HatchZip-x64-setup.exe";
    let path = format!("/releases/download/v0.2.1/{name}");

    let changed = {
        let mut c = real.clone();
        c[0] ^= 1;
        c
    };
    let resigned = {
        // Same bytes as served, signed by another key, with a hash to match.
        let mut a = asset(&other, name, &changed);
        a.signature = other.sign(&changed);
        a
    };
    let cases: Vec<(&str, Asset, Vec<u8>)> = vec![
        ("changed byte", asset(&key, name, &real), changed.clone()),
        ("short", asset(&key, name, &real), real[..5].to_vec()),
        (
            "long",
            asset(&key, name, &real),
            [&real[..], b"more"].concat(),
        ),
        ("other key", resigned, changed),
    ];
    for (what, a, served) in cases {
        let f = feed("0.2.1", 1, vec![a.clone()]);
        let (base, _) = serve(HashMap::from([(path.clone(), served)]));
        let client = Client::local(&base);
        let release = feed::open(&envelope(&key, &f), &key.keys()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join(name);
        let result = client.download(&release, &a, &key.keys(), &to, |_, _| {});
        assert!(result.is_err(), "{what} was accepted");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "{what} left a file"
        );
    }
}

#[test]
fn a_missing_or_oversized_feed_is_an_error() {
    let key = Key::new();
    let (base, _) = serve(HashMap::new());
    let err = Client::local(&base).fetch_feed(&key.keys()).unwrap_err();
    assert!(matches!(err, Error::Network(_)), "{err}");

    let huge = vec![b' '; (feed::MAX_FEED_BYTES + 1) as usize];
    let (base, _) = serve(HashMap::from([(FEED_PATH.to_owned(), huge)]));
    let err = Client::local(&base).fetch_feed(&key.keys()).unwrap_err();
    assert!(matches!(err, Error::Network(_)), "{err}");
}

#[test]
fn a_second_built_in_key_is_accepted_for_a_change_of_key() {
    let old = Key::new();
    let new = Key::new();
    let both = Keys::new(vec![old.verifier(), new.verifier()]);
    let data = b"setup".to_vec();
    let f = feed(
        "0.2.1",
        1,
        vec![asset(&new, "HatchZip-x64-setup.exe", &data)],
    );
    let release = feed::open(&envelope(&new, &f), &both).unwrap();
    let (base, _) = serve(HashMap::from([(
        "/releases/download/v0.2.1/HatchZip-x64-setup.exe".to_owned(),
        data,
    )]));
    let dir = tempfile::tempdir().unwrap();
    let asset = release.feed.assets[0].clone();
    Client::local(&base)
        .download(
            &release,
            &asset,
            &both,
            &dir.path().join("x.exe"),
            |_, _| {},
        )
        .unwrap();
    // And only the old key: the new one's feed is refused.
    assert!(feed::open(&envelope(&new, &f), &old.keys()).is_err());
}

#[test]
fn a_feed_from_the_future_is_refused() {
    // Accepting it would make every real feed after it look replayed.
    let key = Key::new();
    let f = feed("0.2.1", NOW + 3 * 24 * 3600, vec![]);
    let verified = feed::open(&envelope(&key, &f), &key.keys()).unwrap();
    let err = feed::decide(verified, &current("0.2.0"), None, NOW).unwrap_err();
    assert!(matches!(err, Error::Malformed(_)), "{err}");
}

#[test]
fn a_preexisting_partial_file_is_not_removed_on_error() {
    let key = Key::new();
    let data = b"setup".to_vec();
    let f = feed(
        "0.2.1",
        1,
        vec![asset(&key, "HatchZip-x64-setup.exe", &data)],
    );
    let release = feed::open(&envelope(&key, &f), &key.keys()).unwrap();
    let (base, _) = serve(HashMap::from([(
        "/releases/download/v0.2.1/HatchZip-x64-setup.exe".to_owned(),
        data,
    )]));
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("x.exe");
    let partial = to.with_extension("partial");
    std::fs::write(&partial, b"keep").unwrap();
    let asset = release.feed.assets[0].clone();
    let err = Client::local(&base)
        .download(&release, &asset, &key.keys(), &to, |_, _| {})
        .unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err}");
    assert_eq!(std::fs::read(&partial).unwrap(), b"keep");
}
