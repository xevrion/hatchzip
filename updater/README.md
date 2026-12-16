# hatchzip-updater

The only HatchZip program that uses the network. The desktop app starts it
when the person has turned on **Check for updates automatically** (the app
asks once, and the answer is no until they say yes) and reads the one line
of JSON it prints. The extractor, the `hatchzip` command and the desktop app
itself still have no networking code: this crate is a workspace of its own,
with its own `Cargo.lock` and [deny.toml](deny.toml), so the repository's
[deny.toml](../deny.toml) ban on networking crates and the release check in
`.github/scripts/no-network.py` keep applying to them unchanged.

## What it does on the network

- `check`: one HTTPS GET of
  `https://github.com/xevrion/hatchzip/releases/latest/download/hatchzip-update.json`,
  following GitHub's redirect to its download host.
- Installing an update (later pull requests): one HTTPS GET of the release
  download that replaces this install, such as `HatchZip-x64-setup.exe`.

No query string, cookie, account or identifier is sent. The user agent is
`hatchzip-updater`, without a version or system. Certificates are checked by
the system's own verifier (rustls-platform-verifier), TLS is rustls with
aws-lc, and plain HTTP is refused, redirects included.

## What it checks

- The feed is a JSON envelope: `{"feed": "<description>", "signature": "<minisign signature>"}`.
  The signature is checked against the Ed25519 public key in
  [hatchzip-update.pub](hatchzip-update.pub), compiled into the program,
  before anything in the description is read.
- The description must be for `hatchzip`, name a valid version, and list
  each desktop download with its size, SHA-256 and its own minisign
  signature.
- A version equal to or older than the running one is never offered
  (no downgrades), nor a release candidate to someone on a release.
- A feed published before the newest one already accepted is refused. The
  app keeps the `published` time and passes it back as `--seen`, so an old
  signed feed served again can't hide a newer release.
- A download is checked as it arrives against the size in the feed, and at
  the end against its SHA-256 and its signature; a download that fails any
  of them is deleted.

```text
hatchzip-updater check --current 0.2.0 [--seen 1765800000] [--asset HatchZip-x64-setup.exe]
```

prints `{"status":"update",...}`, `{"status":"current",...}`,
`{"status":"disabled"}` (a build without a key) or `{"status":"error",...}`.
See `src/main.rs`.

## The release key

The release workflow signs every download (`<file>.minisig` next to it) and
writes the feed when the repository secret `HATCHZIP_UPDATE_KEY` is set. It
skips both, with a note in the log, when the secret is not set and
`hatchzip-update.pub` has no key; a release where only one of the two is
set fails, so an updater can never ship with a key that signs nothing, or a
feed go out that the shipped updater refuses.

Making the key, once:

1. On your own machine, from the repository root:

   ```sh
   cargo run --manifest-path updater/Cargo.toml --example keygen -- ~/hatchzip-update.key
   ```

   This writes the secret key to `~/hatchzip-update.key` (readable only by
   you, not encrypted, since the workflow signs without anyone typing a
   password) and its public half into `updater/hatchzip-update.pub`.
2. Add the secret: GitHub, the repository, **Settings**, **Secrets and
   variables**, **Actions**, **New repository secret**, name
   `HATCHZIP_UPDATE_KEY`, value the whole content of `~/hatchzip-update.key`
   (`pbcopy < ~/hatchzip-update.key` puts it on the clipboard). Or
   `gh secret set HATCHZIP_UPDATE_KEY < ~/hatchzip-update.key`.
3. Commit `updater/hatchzip-update.pub` in a pull request.
4. Keep an offline copy of `~/hatchzip-update.key` (a password manager or
   an encrypted drive), then delete it from the machine. Without it, a
   lost secret means a new key, and every installed updater refuses
   releases signed with the new one until people update by hand.

The key signs releases only; it is not the Windows or macOS code signing
certificate, and the two are checked separately.

Anyone can check a download by hand with
[minisign](https://jedisct1.github.io/minisign/):

```sh
minisign -Vm HatchZip-x64-setup.exe -p updater/hatchzip-update.pub
```

## Development

```sh
cargo test --manifest-path updater/Cargo.toml
cargo clippy --manifest-path updater/Cargo.toml --all-targets -- -D warnings
cargo deny --manifest-path updater/Cargo.toml --locked check
```

The tests serve feeds and downloads from a local HTTP server, signed with
keys made for each test. `Client::local` is the only way to reach plain
HTTP, and only on 127.0.0.1.
