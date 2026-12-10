# HatchZip Pro: architecture sketch

Status: proposal, nothing built. It needs a decision on the options at the end before any code is written.

## Goal

The goal is a paid tier that adds new features while the engine and every existing feature stay free under MIT OR Apache-2.0. The paid build is the Microsoft Store package. Pro features exist only in paid builds, the way Aseprite and other open-core tools work. The public repository must build, test and ship the free app without the Pro code, and no contributor's code moves into a closed crate.

Starting point (from the request, not re-measured here): 10.9k site visitors in 30 days (China 50%, India 30%), 14k downloads of 0.1.14 in 5 days, $0 revenue.

## 1. Which features are worth paying for

### Demand found

Sources read on 2026-12-10: `TODO.md`, all 47 GitHub issues (`gh issue list --state all`), the open discussions (none), and the vault note `Ideas/1796457287-windows-paid-dec-2026.md`.

| Candidate | Demand evidence | Already free? | Verdict |
|---|---|---|---|
| Windows 11 top-level menu ("Extract here and free space" without "Show more options") | `TODO.md:43` and `TODO.md:74`: "needs a packaged shell extension". No user issue. | No. The classic submenu is free (`crates/shell/src/platform/windows.rs:51`). | **Pick.** Only an MSIX package can carry it, so it belongs with the Store build. |
| Queue for a multi-select in Explorer | `TODO.md:34`: "Explorer still starts one window per file, so queueing there needs a single-instance app". | Partly. The CLI takes several archives, the Linux menus queue a selection, and the GUI already has a queue (`crates/gui/src/runner.rs:150`). | **Pick, narrowly.** Pro adds the single-instance handoff on Windows. The queue itself stays in the public `Runner`. |
| Watch folders (auto-extract finished downloads) | No issue asks for it. Indirect: users unpack 50 to 150 GB downloads on nearly full disks (vault note), and #108 (nested archives) shows a wish to skip manual steps. | No. | **Pick, second wave.** It is the most "Pro-shaped" feature but has the weakest evidence. |
| Priority support | No request. `GOVERNANCE.md:18` says sponsorship buys no priority support. | n/a | **Optional.** If offered, word it as "email support", and say it buys no roadmap or security priority, to stay consistent with `GOVERNANCE.md`. |
| Faster multithreaded paths | None. | **Yes.** The engine already runs on `rayon` (`crates/core/src/engine.rs:50`, `:1939`). | **Reject.** Speed in the engine is the free product, and a closed engine fork would split the code that deletes user data. |
| Scheduled cleanup | None found. | No. | **Reject** until someone asks. |
| Parts on different drives (#192) | Open user request. | Being done free: #324 "extract a split archive whose parts are in several folders". | **Free.** It is core engine work. |

The demand for any of these is thin. Nobody asked for watch folders or scheduling, and the strongest signal, Explorer multi-select, is a gap in the maintainer's own TODO. The most demonstrated thing people want is the Store build itself: a signed package with automatic updates and no SmartScreen warning. Option A below leans on that.

### Picks

1. Windows 11 top-level menu (Store MSIX only).
2. Single-instance handoff, so one Explorer selection becomes one queued run.
3. Watch folders (later, behind a request).
4. Optional: email support.

Before shipping 1 and 2 as Pro, edit `TODO.md:43` and `TODO.md:74` so the public TODO does not still promise them as free work.

## 2. Code boundary

Two read-only sketches were drafted independently, one by Claude Opus 5.5 and one by Codex GPT-6.2. Both reached the same structure:

- The seam is a trait in `hatchzip-gui`.
- The private crate depends on the public crates, never the other way round.
- `hatchzip-core` gets no Pro hooks.
- The public workspace never names the private crate.

They differ on who owns the queue.

| | Sketch A (Claude) | Sketch B (Codex) |
|---|---|---|
| Entry point | `app_main(ext: Rc<dyn Extension>)`, one path for both builds | `desktop::run` and a second `desktop::run_pro` |
| Queue owner | The public `Runner`; Pro calls `Host::enqueue` | The private `ProDesktop` owns pending jobs (`claim_next`, `record_outcome`), and the `Runner` owns the active one |
| Seam size | 4 hooks with no-op defaults, plus a 3-method `Host` | 8 methods, plus job IDs and outcomes |
| Strong points | One owner per piece of state; the free build runs the same code path | Careful watch-folder safety rules; flags the MSIX state-folder redirection risk |

**Chosen: sketch A's shape, with sketch B's watch-folder rules and risks.** In sketch B the queue has two owners: pending jobs live in Pro, the active job lives in `Runner`. Every state change crosses the seam, and Pro would have to mirror the Retry and Restore flows. Sketch A keeps the queue where it already is (`crates/gui/src/runner.rs:27-41`). Pro only feeds paths into it.

### Why there is no `pro` cargo feature

CI and the release build use `--locked` (`.github/workflows/ci.yml:79`, `:117`). Cargo records optional dependencies in `Cargo.lock` even when their feature is off. An optional `path` or `git` dependency on `hatchzip-pro` would therefore do two harmful things:

- It would put the private crate's name and source into the public lockfile.
- It would break `cargo metadata` for every checkout without the private source.

The private repository builds its own binary on top of the public GUI library instead. `hatchzip-gui` is already a library with a thin binary (`crates/gui/src/lib.rs`, `crates/gui/src/main.rs`).

### Callers

```rust
// public: crates/gui/src/main.rs (whole file)
fn main() -> ExitCode {
    hatchzip_gui::app_main(Rc::new(hatchzip_gui::ext::NoExtension))
}

// private: hatchzip-pro/bin/main.rs
fn main() -> ExitCode {
    hatchzip_gui::app_main(hatchzip_pro::extension())
}
```

`app_main` is today's `main` and `run` (`crates/gui/src/main.rs:12-51`) moved into `lib.rs`, with one new parameter:

```rust
pub fn app_main(ext: Rc<dyn Extension>) -> ExitCode {
    let launch = Args::parse().launch();                      // args.rs:83
    if let Handoff::Forwarded = ext.before_window(&launch) {  // single instance
        return ExitCode::SUCCESS;
    }
    // RegisterShell / UnregisterShell as today
    match launch {
        Launch::Main(a) => main_window::run(a, drops, ext),
        Launch::Task(t) => task_window::run(t, ext),
        // ...
    }
}
```

### The seam: `crates/gui/src/ext.rs` (public, about 80 lines)

```rust
/// What a paid build adds. Every method has a no-op default, so the free
/// build's implementation is empty and a new hook never breaks it.
pub trait Extension {
    /// Before any window. `Forwarded`: a running HatchZip took these
    /// archives and this process exits.
    fn before_window(&self, _launch: &Launch) -> Handoff { Handoff::Run }
    /// Once, on the UI thread, after the window's Runner is installed.
    fn started(&self, _host: Rc<dyn Host>) {}
    /// A button in Settings that opens the extension's own window.
    fn settings_entry(&self) -> Option<SettingsEntry> { None }
}

pub enum Handoff { Run, Forwarded }

pub struct SettingsEntry {
    pub label: slint::SharedString, // already translated
    pub open: Box<dyn Fn()>,
}

/// What an extension may ask of the running window. UI thread only.
pub trait Host {
    /// Appends to the queue, or starts it when idle. Builds jobs the same
    /// way a right-click does, from the user's saved Settings.
    fn enqueue(&self, kind: TaskKind, archives: Vec<PathBuf>, keep_archive: bool);
    fn busy(&self) -> bool;
    /// A Send handle for the IPC listener and the folder watcher. It hops
    /// to the event loop with slint::invoke_from_event_loop.
    fn remote(&self) -> RemoteHost;
}

#[derive(Clone)]
pub struct RemoteHost(Arc<dyn Fn(TaskKind, Vec<PathBuf>, bool) + Send + Sync>);

pub struct NoExtension;
impl Extension for NoExtension {}
```

Public changes the seam needs:

- **`Runner::append(jobs)`** goes next to `start_queue` (`runner.rs:150`). It extends the waiting queue and grows "N of M". Unlike `start_queue`, it never replaces jobs that are still waiting.
- **A shared `jobs(kind, archives, keep, &Settings)`** is lifted out of `task_window.rs`. Right-click runs and `Host::enqueue` then build `Request::Extract` in one place.
- **Public tests** in `crates/gui/tests/` use a fake `Extension`. They check that two `enqueue` calls run in order, and that `Forwarded` exits before any window opens. The seam's contract is tested in public, so a refactor cannot break Pro silently.

`TaskKind`, `Launch` and `TaskArgs` are already `pub` (`crates/gui/src/args.rs:52-80`). The seam has no Slint components, no `Request`, no `Runner` and no `dyn Any`.

### Who owns what

| State | Owner | Stored in |
|---|---|---|
| Run queue, "N of M", current task | public `Runner` | memory |
| Settings (reserve, verify first, keep archive) | public `Settings` (`settings.rs:105`) | `settings.json` |
| Watch rules, single-instance switch | private `ProConfig` | `pro.json` next to `settings.json`, never inside `Settings` |
| Entitlement | private `entitlement.rs` | Store: the OS. Key: `pro.json` |
| IPC endpoint, watcher threads | private | process lifetime |

### Private repository layout

```text
hatchzip-pro/                 private repo, own workspace and Cargo.lock
  upstream/                   git submodule: public xevrion/hatchzip at a release tag
  crates/pro/src/
    lib.rs                    pub fn extension() -> Rc<dyn Extension>
    entitlement.rs            the only license check
    pro.rs                    struct Pro, impl Extension
    instance.rs               before_window: claim the endpoint or forward to it
    watch.rs                  finished-file detection, then RemoteHost
    config.rs                 ProConfig and pro.json
    ui/                       Pro window and license entry (.slint)
    platform/                 all cfg(target_os) here, same rule as the public repo
    translations/             catalogs for Pro strings only
  crates/menu-win/            IExplorerCommand COM DLL (cdylib)
  packaging/msix/             AppxManifest with the desktop4 file explorer menu
  bin/main.rs                 the 3 lines above
```

`crates/pro/Cargo.toml` depends on `hatchzip-gui = { path = "../../upstream/crates/gui" }` and forwards `rar`. Every crate has `publish = false`.

### Feature notes

- **Single instance.** `before_window` binds a per-user local endpoint: a named pipe on Windows, a socket in `$XDG_RUNTIME_DIR` on Unix.
  - If another instance already holds the endpoint, the new process sends `(TaskKind, archives, keep)` and exits.
  - Only right-click task launches are forwarded. Opening the app normally still opens a window.
  - Messages are bounded, the sender is checked, and the receiver acknowledges each one. If the handoff fails, the process reports an error and does not start a second run.
- **Windows 11 menu.** `IExplorerCommand::Invoke` receives the whole selection. It runs one `hatchzip-gui --extract-here a b c` (`args.rs:28-30`), which removes the one-window-per-file problem at the source. The classic registry menu in `crates/shell` stays free.
- **Watch folders** (rules from sketch B):
  - The output root is outside every watched folder.
  - A file counts as finished on its final rename, or when its size and modified time stay stable and it has no `.crdownload` or `.part` sibling.
  - The candidate is checked again just before it runs.
  - A watched run keeps the archive by default and refuses name collisions.
  - A task window always opens, so no destructive run happens unseen.
  - In-place removal for a watched folder is a separate opt-in. It needs its own crash test with a download still being written.

### Risks

- **`Runner` is `Rc` and thread-local** (`runner.rs:21-25`). Threads use `RemoteHost`, never `Rc<dyn Host>`. A second installed `Runner` in the same event loop would route updates to the wrong task, so the paid app keeps a single `Runner`.
- **MSIX state redirection.** A packaged app's per-user AppData writes can be redirected. Interrupt a paid extraction, then resume or restore it with the free build (and the other way round) before shipping. The `.hatchzip` journal sits next to the archive, but the state folder from `session::set_state_dir` (`crates/core/src/session.rs:22`) may not.
- **Update check.** `install_kind` and `update_url` (`crates/core/src/platform/windows.rs:57`, `:84`) must recognize a Store install and offer no download link. That detection belongs in the public `platform/` code, since it applies to any MSIX.
- **Translations.** Two crates in one binary each bundling Slint translations has not been tried. Prototype this first. The fallback is an English-only Pro window.
- **Launch flags become a contract.** The MSIX menu and the IPC payload reuse the `args.rs` forms. The public seam tests cover the IPC path, not the menu DLL.

## 3. Licensing

HatchZip makes no network connections. `deny.toml:97-124` bans every HTTP, TLS and socket crate, and the README says so ("The app itself makes no network connections", "HatchZip itself never touches the network"). That rules out calling a license server from the app. Every direct-sale option below therefore has to work offline in the app.

| Mechanism | How the app checks | Network from HatchZip | Bypass difficulty | Source |
|---|---|---|---|---|
| Microsoft Store paid app or durable add-on | `StoreContext.GetAppLicenseAsync()`, then `StoreAppLicense.IsActive` or `.IsTrial` or `.AddOnLicenses`; `OfflineLicensesChanged` fires on change. A Win32 app passes its window to `IInitializeWithWindow`. | None by HatchZip: the Store service answers locally from its license cache. | Medium. The package is Store-signed and its license is tied to the account, but a patched, re-signed sideload of the binary works. | [StoreAppLicense](https://learn.microsoft.com/en-us/uwp/api/windows.services.store.storeapplicense), [trials](https://learn.microsoft.com/en-us/windows/uwp/monetize/implement-a-trial-version-of-your-app), [in-app purchases, desktop](https://learn.microsoft.com/en-us/windows/uwp/monetize/in-app-purchases-and-trials) |
| Store fee | 15% of net receipts for apps (12% games). Non-game in-app products may use a third-party commerce engine instead. | n/a | n/a | [App Developer Agreement](https://learn.microsoft.com/en-us/legal/windows/agreements/app-developer-agreement) v8.11, sections 5(d) and 6(b) |
| Lemon Squeezy license keys | `POST /v1/licenses/activate` and `/v1/licenses/validate` with `license_key` and `instance_id`; activation limit per key. | Yes. Not allowed in the app. | Easy if the check is only online: block the domain or patch the result. | [validate](https://docs.lemonsqueezy.com/api/license-api/validate-license-key), [activate](https://docs.lemonsqueezy.com/api/license-api/activate-license-key) |
| Polar license keys | `POST /v1/customer-portal/license-keys/validate` (and `/activate`), no auth, "safe on a public client". | Yes. Not allowed in the app. | Same as above. | [validate](https://polar.sh/docs/api-reference/2027-01/customer_portal/validate-license-key), [license keys](https://polar.sh/docs/features/benefits/license-keys) |
| Dodo Payments license keys | `POST /licenses/validate` with `license_key` and `license_key_instance_id`; public, no API key. | Yes. Not allowed in the app. | Same as above. | [validate](https://docs.dodopayments.com/api-reference/licenses/validate-license) |
| Gumroad license keys | `POST https://api.gumroad.com/v2/licenses/verify` with `product_id` and `license_key`; reports refunds and disputes. | Yes. Not allowed in the app. | Same as above. | [license keys](https://gumroad.com/help/article/76-license-keys) |
| Offline signed license file | A small serverless function receives the seller's purchase webhook (any of the four above) and signs `{name, email hash, issued, major version}` with Ed25519. The app checks it against an embedded public key. Perpetual for the major version, as Aseprite does. | None. | Medium-low. No key generator is possible without the private key, but a patched binary skips the check, and a leaked file can be shared (the name in it discourages that). | Design, not a vendor API; signing via an Ed25519 crate, chosen at build time |

**No license check stops a determined user, and nobody should spend effort trying.** The engine is public, and a paid binary can be patched. What sells is convenience: the Store install, signing, automatic updates, the Windows 11 menu. The check exists to keep honest users honest.

The entitlement check sits in one place, `hatchzip-pro/src/entitlement.rs`:

```rust
pub enum Entitlement { Store, Key(LicenseKey), None }
impl Entitlement {
    pub fn current(cfg: &ProConfig) -> Self; // once at startup, no network
}
pub fn extension() -> Rc<dyn Extension> {
    let cfg = ProConfig::load();
    match Entitlement::current(&cfg) {
        Entitlement::None => Rc::new(Locked { cfg }), // only "Enter license key"
        e => Rc::new(Pro::new(cfg, e)),
    }
}
```

The gate is chosen once, at construction. `Pro`'s methods never check the license again. `Locked` implements no hooks, so the app behaves exactly like the free build plus one Settings button.

## 4. Build and CI

**Public CI:**
- No change. `cargo test --workspace --locked` builds `NoExtension`.
- Add the public seam tests from section 2.
- Optionally add a grep step that fails if `hatchzip-pro` appears in any public `Cargo.toml` or `Cargo.lock`.
- `release.yml` keeps shipping the free builds as it does today.

**Private CI** runs in the private repository's own Actions:
1. `actions/checkout` with `submodules: true`. The submodule is the public repo, so no deploy key is needed. Only the private repo itself is private, and its own Actions token can read it.
2. `cargo test --workspace --locked --features rar` against the private `Cargo.lock`.
3. For each public release tag: bump the submodule to the tag, build the Pro binary and `menu-win`, run `makeappx`, and submit to Partner Center. The Store signs the package.
4. Optionally, build key-licensed macOS and Linux artifacts with copies of the existing signing secrets.
5. The package ships the MIT and Apache license texts, `LICENSE-UNRAR` and third-party notices, as the Apache-2.0 notice terms require.

**Rejected:**
- A private git dependency or deploy key in the public repo: it leaks into the lockfile, and fork PRs fail.
- A vendored tarball: opaque, and it can't be reviewed.
- Link-time registration (`inventory`, `linkme`): the public binary would still have to link the private crate.

## 5. Legal check

- **CLA or DCO: neither.** There is no CLA file. `CONTRIBUTING.md:26` and `GOVERNANCE.md:22` state inbound equals outbound: contributions are accepted as MIT OR Apache-2.0. 16 commits carry a `Signed-off-by` trailer by habit; nothing requires it.
- **Who wrote the merged code** (`git shortlog -sne HEAD`, 2026-12-10):
  - Yash Bavadiya: 298 commits.
  - 011010 / Husari Orozco: 42 (one GitHub account, `57052296`).
  - Garv Rao: 18.
  - dependabot: 12.
  - Samarth Lad: 11.
  - Jay Hemnani: 5.
  - Martin Pluskal: 4.
  - 22 others: 1 to 3 each.
  - In the GUI and shell crates that the seam touches (2026 history), the non-bot commits are: Yash 45, 011010 / Husari Orozco 16, Garv Rao 8, and 1 each from seven others.
- **No contributor's code moves into Pro.**
  - The private crate holds only new code written for it.
  - It calls the public crates as a dependency, and their files stay in the public repo under MIT OR Apache-2.0.
  - The seam changes themselves (`ext.rs`, `Runner::append`, the shared `jobs` helper) are public too.
  - Both licenses are permissive, so linking contributors' MIT/Apache code into a closed binary is allowed, provided the notices ship with it.
- **Follow-ups.** None of these block a decision:
  - Say in `CONTRIBUTING.md` and `GOVERNANCE.md` that a paid Store build exists, and that contributions stay MIT/Apache and never go into it.
  - Fix the `GOVERNANCE.md:18` wording if support is sold.
  - Pro code written by anyone other than Yash would need a contract or assignment, since it is not covered by the public inbound license.

Not verified: whether an MSIX full-trust app can hold a per-user named pipe across instances started by Explorer, the Slint API for two translation bundles, and current Lemon Squeezy, Polar, Dodo and Gumroad fees (pricing data is expected from the separate money research note, which did not exist in the vault when this was written).

## Options

### A. Paid Store build, no Pro features yet

- List the existing app on the Microsoft Store at an impulse price ($8 to $10 band in the vault note's price ladder), with exactly the free features.
- GitHub, winget and the site stay free.
- Code needed: Store detection in `install_kind` and `update_url` only. No seam, no private repo.
- Gain: revenue starts with the Store listing the other thread is already packaging.
- Risk: some users will see it as "paying for free software". Say so plainly on the listing.

### B. A plus a thin Pro seam with two Windows features

- Add the `Extension` seam (public, about 80 lines plus tests), a private `hatchzip-pro` repo, the Windows 11 top-level menu and the single-instance queue.
- Store entitlement only: no license keys and no direct sales yet.
- First edit `TODO.md:43` and `TODO.md:74`.
- Cost: roughly one to two weeks, most of it the COM menu DLL, MSIX work and the Windows 11 test pass.

### C. B plus watch folders and direct sales

- Add watch folders and offline Ed25519 license files, sold through Lemon Squeezy, Polar, Dodo or Gumroad, with a small signing webhook, plus macOS and Linux Pro builds.
- Widest reach, including India and China buyers outside the Store, but the most to build and support.
- Weakest demand evidence of the three.

### Recommendation

**A now, then B once the Store listing has sold anything.** A costs almost nothing and tests whether anyone pays at all. B's features are the only ones with a concrete Windows gap behind them (`TODO.md:34`, `TODO.md:74`), and they fit the Store package for technical reasons. They are not an arbitrary paywall. Hold C until a user asks for watch folders or a non-Windows Pro build.
