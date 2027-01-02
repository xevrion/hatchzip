mod cleanup;
mod cli;
mod events;
mod json;
mod select;
mod watch;

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anstream::{eprint, eprintln, print, println};
use anstyle::{AnsiColor, Style};
use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser};
use indicatif::{ProgressBar, ProgressStyle};

use cli::{
    Cli, Command, EXIT_DAMAGED, EXIT_FAILURE, EXIT_NO_SPACE, EXIT_PASSWORD, EXIT_PAUSED,
    EXIT_SKIPPED, Replace, Secret, Space, Target,
};
use hatchzip_core::archive::names::NameEncoding;
use hatchzip_core::archive::storage::{Reads, Storage};
use hatchzip_core::archive::{
    BlockRestarts, DamageFound, Damaged, DamagedParts, Kind, MissingVolume, NameRefused,
    PasswordNeeded, Restarts, WrongPassword, nested_kind,
};
use hatchzip_core::engine::nested;
use hatchzip_core::engine::{self, Job, Outcome, Progress, Run};
use hatchzip_core::journal::{DamagedEntry, Journal, Paths};
use hatchzip_core::pack;
use hatchzip_core::saved::SavedPasswords;
use hatchzip_core::session::{self, State, Waited, display_name, locate};
use hatchzip_core::sha256::{ChecksumFile, Sha256Sum, Unread};
use hatchzip_core::writers::Writers;
use hatchzip_core::{human, one_line, shown_path};

const ERROR: Style = AnsiColor::Red.on_default().bold();
const GOOD: Style = AnsiColor::Green.on_default().bold();
const BOLD: Style = Style::new().bold();
const DIM: Style = Style::new().dimmed();

static STOP: AtomicBool = AtomicBool::new(false);
static QUIET: AtomicBool = AtomicBool::new(false);

/// Normal output, silenced by `--quiet`. Errors and prompts always show.
macro_rules! say {
    ($($t:tt)*) => {
        if !QUIET.load(Ordering::Relaxed) {
            tell!($($t)*);
        }
    };
}

/// Output that shows even with `--quiet`: on standard output, unless that
/// carries the `--progress-json` stream, which nothing else may write to.
macro_rules! tell {
    ($($t:tt)*) => {
        if events::on() {
            eprintln!($($t)*);
        } else {
            println!($($t)*);
        }
    };
}

// After the macros, which it uses.
mod convert;
mod edit;

fn main() -> ExitCode {
    let cli = Cli::parse();
    QUIET.store(cli.quiet, Ordering::Relaxed);
    if let Command::Extract {
        progress_json: true,
        ..
    } = &cli.command
    {
        events::enable();
    }
    name_state_dir();
    let code = match run(cli.command) {
        Ok(code) => code,
        Err(e) => fail(&e),
    };
    events::exit(code);
    ExitCode::from(code)
}

/// Names a folder for extraction and pack records where the system has
/// none, as on Android, where the core leaves that to the app. A shell
/// there (Termux) has a home folder, so the command keeps its records
/// where it would on Linux: `$XDG_STATE_HOME/hatchzip`, defaulting to
/// `~/.local/state/hatchzip`.
fn name_state_dir() {
    if session::has_state_dir() {
        return;
    }
    let absolute = |name| {
        let path = PathBuf::from(std::env::var_os(name)?);
        path.is_absolute().then_some(path)
    };
    let base = absolute("XDG_STATE_HOME").or_else(|| Some(absolute("HOME")?.join(".local/state")));
    if let Some(base) = base {
        session::set_state_dir(base.join("hatchzip"));
    }
}

/// Prints an error, and keeps it for the `--progress-json` stream.
fn error(e: &anyhow::Error) {
    eprintln!("{ERROR}error:{ERROR:#} {e:#}");
    events::note_error(format!("{e:#}"));
}

/// Prints an error and returns the exit status it calls for.
fn fail(e: &anyhow::Error) -> u8 {
    if e.is::<WrongPassword>() {
        // Saying how to pass one would repeat what the person just did.
        eprintln!(
            "{ERROR}error:{ERROR:#} {e:#}. The password given does not open this archive. \
             Check it and run again."
        );
        events::note_error(format!("{e:#}"));
        return EXIT_PASSWORD;
    }
    error(e);
    if e.is::<convert::ZipPasswordNeeded>() {
        eprintln!(
            "Pass --encrypt-password-file with a file that holds it. HATCHZIP_PASSWORD and the \
             other password options are for the archive, never for the ZIP."
        );
        EXIT_PASSWORD
    } else if e.is::<PasswordNeeded>() {
        if !io::stdin().is_terminal() {
            eprintln!(
                "Pass --password, --password-file or --password-stdin, or set HATCHZIP_PASSWORD \
                 when not running in a terminal."
            );
        }
        EXIT_PASSWORD
    } else if e.is::<Damaged>() {
        EXIT_DAMAGED
    } else {
        if e.chain()
            .filter_map(|c| c.downcast_ref::<NameRefused>())
            .any(NameRefused::trailing_hint)
        {
            eprintln!("Run with --rename-trailing to replace trailing spaces and dots with _.");
        }
        EXIT_FAILURE
    }
}

/// Turns --password-file, --password-stdin or HATCHZIP_PASSWORD into the
/// password itself, read once for every archive of the command. The
/// variable is read here rather than by clap, which would count it as
/// --password and refuse it next to the other two.
fn resolve(secret: &mut Secret) -> Result<()> {
    if secret.password.is_some() {
        // Given on the command line already.
    } else if let Some(file) = &secret.password_file {
        secret.password = Some(session::password_from_file(file)?);
    } else if secret.for_zip {
        // Standard input and the variable hold the archive's, if any.
    } else if secret.password_stdin {
        let mut line = String::new();
        io::stdin()
            .lock()
            .read_line(&mut line)
            .context("cannot read the password from standard input")?;
        let password = password_line(&line);
        if password.is_empty() {
            bail!("--password-stdin found no password on standard input");
        }
        secret.password = Some(password.to_string());
    } else if let Some(v) = std::env::var_os("HATCHZIP_PASSWORD").filter(|v| !v.is_empty()) {
        let Some(v) = v.to_str() else {
            bail!("HATCHZIP_PASSWORD is not valid UTF-8");
        };
        secret.password = Some(v.to_string());
    }
    load_saved(secret)
}

fn load_saved(secret: &mut Secret) -> Result<()> {
    if secret.saved_passwords {
        let list = SavedPasswords::system()
            .and_then(|s| s.load())
            .context("--saved-passwords cannot read the saved passwords. Nothing was modified")?;
        // The password given is tried first already.
        let list = list
            .into_iter()
            .filter(|p| Some(p) != secret.password.as_ref())
            .collect();
        secret.saved = std::rc::Rc::new(list);
    }
    Ok(())
}

/// --password, --password-file or --password-stdin was given.
fn given(secret: &Secret) -> bool {
    secret.password.is_some() || secret.password_file.is_some() || secret.password_stdin
}

/// The password a pack encrypts its first file with: as given, from
/// HATCHZIP_PASSWORD, or typed twice at the prompt, since nothing could tell
/// a mistyped one. Never echoed and never stored. `resuming` a pack that
/// was stopped before that file, it need not be the one it began with.
fn new_pack_password(mut secret: Secret, resuming: bool) -> Result<pack::Password> {
    resolve(&mut secret)?;
    if resuming {
        eprintln!("No encrypted file is committed yet, so every file gets the password given now.");
    }
    if let Some(p) = secret.password.take() {
        return pack::Password::new(&p);
    }
    if !can_prompt(&secret) {
        if resuming {
            return Err(pack_password_needed(&secret));
        }
        bail!(
            "--encrypt asks for the password on a terminal. Pass --password-file or \
             --password-stdin, or set HATCHZIP_PASSWORD. Nothing was written"
        );
    }
    let first = prompt_password_as("Password: ")
        .context("no password was typed, so nothing was written")?;
    let again = prompt_password_as("Password again: ")
        .context("no password was typed, so nothing was written")?;
    if first != again {
        bail!("the two passwords typed differ. Nothing was written");
    }
    pack::Password::new(&first)
}

/// The password of a pack that was begun is needed and cannot be asked for.
fn pack_password_needed(secret: &Secret) -> anyhow::Error {
    match secret.for_zip {
        true => convert::ZipPasswordNeeded.into(),
        false => PasswordNeeded.into(),
    }
}

/// The password of a pack that encrypts, for going on with it or putting
/// its files back: as given, from HATCHZIP_PASSWORD, or typed at the
/// prompt, up to three times while `check` says it is wrong. Nothing is
/// changed before `check` passes.
fn known_pack_password(
    mut secret: Secret,
    check: impl Fn(&pack::Password) -> Result<()>,
) -> Result<pack::Password> {
    resolve(&mut secret)?;
    if let Some(p) = secret.password.take() {
        let p = pack::Password::new(&p)?;
        check(&p)?;
        return Ok(p);
    }
    if !can_prompt(&secret) {
        return Err(pack_password_needed(&secret));
    }
    eprintln!("This pack encrypts its files. Enter the password it began with.");
    for tries in 1..=3 {
        let Some(typed) = prompt_password() else {
            return Err(pack_password_needed(&secret));
        };
        let p = pack::Password::new(&typed)?;
        match check(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.is::<WrongPassword>() && tries < 3 => {
                eprintln!("{ERROR}Incorrect password.{ERROR:#}");
            }
            Err(e) => return Err(e),
        }
    }
    Err(WrongPassword.into())
}

/// Whether a password can be asked for: on a terminal, never after
/// --password-stdin. Debug builds let the tests answer on standard input.
fn can_prompt(secret: &Secret) -> bool {
    !secret.password_stdin && (io::stdin().is_terminal() || answer_anyway())
}

fn answer_anyway() -> bool {
    cfg!(debug_assertions) && std::env::var_os("HATCHZIP_ASK_ANYWAY").is_some()
}

fn prompt_password() -> Option<String> {
    prompt_password_as("Password: ")
}

fn prompt_password_as(prompt: &str) -> Option<String> {
    if answer_anyway() && !io::stdin().is_terminal() {
        eprint!("{prompt}");
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line).ok()?;
        let line = line.trim_end_matches(['\r', '\n']);
        return (!line.is_empty()).then(|| line.to_string());
    }
    rpassword::prompt_password(prompt)
        .ok()
        .filter(|p| !p.is_empty())
}

enum Access {
    Read,
    Write,
    List(Option<nested::Options>),
}

/// Opens the archive, asking for a password when it is encrypted and none
/// was given, and again (up to three times) when one was wrong. A password
/// typed for an earlier archive of the same command is tried first, without
/// asking. Nothing is touched until the password is proven.
fn open(
    archive: &Path,
    output: Option<PathBuf>,
    only: Option<&[PathBuf]>,
    access: Access,
    secret: Secret,
    rename_trailing: bool,
    volumes: session::Volumes,
) -> Result<(State, Paths)> {
    open_guarded(
        archive,
        output,
        only,
        access,
        secret,
        rename_trailing,
        volumes,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn open_guarded(
    archive: &Path,
    output: Option<PathBuf>,
    only: Option<&[PathBuf]>,
    access: Access,
    secret: Secret,
    rename_trailing: bool,
    volumes: session::Volumes,
    watch: Option<Arc<hatchzip_core::archive::storage::Watch>>,
) -> Result<(State, Paths)> {
    // Opened as a file, a folder fails with "Is a directory" and no path.
    if archive.is_dir() {
        let path = shown_path(archive);
        bail!(
            "{path} is a folder, not an archive. To pack it into a ZIP, run `hatchzip pack {path}`"
        );
    }
    let (primary, paths) = locate(archive)?;
    let computed = watch.is_some();
    let reads = Arc::new(watch.map_or_else(Reads::default, Reads::watching));
    if let Access::List(Some(_)) = access {
        reads.set_budget(nested::scan_budget());
    }
    let mut reading = Some(Reading::show(&reads));
    let mut tries = 0;
    let mut earlier = secret.typed.borrow().clone();
    let mut trying_earlier = false;
    // Saved passwords are tried quietly, one after another, before the
    // prompt; each is proven like a typed one before anything is touched.
    let mut saved = secret.saved.iter();
    let mut trying_saved = false;
    let mut said_slow = false;
    let mut asked = false;
    let can_prompt = can_prompt(&secret);
    let output = match output {
        Some(path) if computed => session::Output::Computed(path),
        Some(path) => session::Output::Named(path),
        None => session::Output::Default,
    };
    let opened = session::open_encrypted_with(
        &primary,
        &paths,
        output,
        only,
        matches!(access, Access::Write),
        secret.password.clone(),
        session::OpenOptions {
            names: secret.name_encoding,
            rename_trailing,
        },
        volumes,
        &reads,
        |wrong| {
            // The bar would draw over the prompt.
            if let Some(r) = reading.take() {
                r.finish();
            }
            if trying_earlier {
                trying_earlier = false;
                eprintln!("The password typed for an earlier archive does not open this one.");
            } else if wrong && !trying_saved && can_prompt && tries < 3 {
                // Only before asking again: otherwise the error that ends
                // the run says it.
                eprintln!("{ERROR}Incorrect password.{ERROR:#}");
            }
            trying_saved = false;
            if let Some(p) = earlier.take() {
                trying_earlier = true;
                asked = true;
                return Some(p);
            }
            if let Some(p) = saved.next() {
                trying_saved = true;
                // The list is tried on every archive anyway; carrying one
                // as typed would only try it twice.
                asked = false;
                return Some(p.clone());
            }
            tries += 1;
            if tries > 3 || !can_prompt {
                return None;
            }
            let typed = prompt_password();
            asked = typed.is_some();
            typed
        },
        |file, size| {
            // Small files decode in a moment; say nothing then. Once per
            // archive: each saved password tried is checked the same way.
            if size >= 64 << 20
                && !QUIET.load(Ordering::Relaxed)
                && !std::mem::replace(&mut said_slow, true)
            {
                eprintln!(
                    "Checking the password by decoding '{}' ({}). Nothing in this archive \
                     proves it sooner, so this may take a while.",
                    shown_path(file),
                    human(size)
                );
            }
        },
    );
    if let Some(r) = reading {
        r.finish();
    }
    let (state, used) = opened.map_err(|e| match e.downcast_ref::<MissingVolume>() {
        // The core's advice is to gather the volumes in one folder; with
        // --parts there is a better one.
        Some(missing) if !volumes.given.is_empty() => anyhow::anyhow!(
            "{} is missing: no part of that name is among the parts given, next to the first \
             part or next to a part given. Give its path too. Nothing was modified",
            missing.expected.file_name().map_or_else(
                || shown_path(&missing.expected),
                |n| n.to_string_lossy().into_owned()
            )
        ),
        _ => e,
    })?;
    // Only a password that came from the prompt is carried to the next
    // archive; one given on the command line is given to each already.
    if asked && used.is_some() {
        *secret.typed.borrow_mut() = used;
    }
    Ok((state, paths))
}

/// A bar for a long read through the archive while it opens: a compressed
/// tar is decoded in full before anything else, which takes minutes for a
/// large one. It appears only once opening has taken a moment, and only on
/// a terminal without `--quiet`.
struct Reading {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Reading {
    const DELAY: Duration = Duration::from_millis(500);

    fn show(reads: &Arc<Reads>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = (io::stderr().is_terminal() && !QUIET.load(Ordering::Relaxed) && !events::on()).then(|| {
            let (stop, reads) = (stop.clone(), reads.clone());
            std::thread::spawn(move || {
                let start = std::time::Instant::now();
                let mut bar: Option<ProgressBar> = None;
                while !stop.load(Ordering::Relaxed) {
                    std::thread::park_timeout(Duration::from_millis(50));
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let total = reads.total.load(Ordering::Relaxed);
                    let done = reads.done.load(Ordering::Relaxed).min(total);
                    if bar.is_none() && start.elapsed() >= Self::DELAY && done < total {
                        // No speed or time left: the bar starts part way
                        // through, which throws the estimate off for its
                        // first seconds.
                        let b = ProgressBar::new(total).with_position(done);
                        b.set_style(
                            ProgressStyle::with_template(
                                "{prefix} [{bar:32}] {binary_bytes}/{binary_total_bytes}  {percent}%",
                            )
                            .expect("valid template")
                            .progress_chars("=> "),
                        );
                        b.set_prefix("Reading");
                        b.enable_steady_tick(Duration::from_millis(200));
                        bar = Some(b);
                    }
                    if let Some(b) = &bar {
                        b.set_length(total);
                        b.set_position(done);
                    }
                }
                if let Some(b) = bar {
                    b.finish_and_clear();
                }
            })
        });
        Self { stop, thread }
    }

    fn finish(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            // A short check need not wait for the next progress tick.
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

fn run(mut command: Command) -> Result<u8> {
    // Before any password is read: --password-stdin would take the
    // archive's first line.
    if let Command::Extract { target, .. } = &command
        && target.archives.iter().any(|a| a.as_os_str() == "-")
    {
        return extract_stdin(command);
    }
    match &mut command {
        Command::Extract {
            target, salvage, ..
        } if !*salvage => resolve(&mut target.secret)?,
        Command::Check { target, .. } => resolve(&mut target.secret)?,
        Command::List { secret, .. }
        | Command::Test { secret, .. }
        | Command::Cleanup { secret, .. } => resolve(secret)?,
        _ => {}
    }
    match command {
        Command::Watch(args) => watch::run(args),
        Command::Edit(args) => edit::run(args),
        Command::Extract {
            target,
            keep,
            replace,
            verify_first,
            sha256,
            no_checksum_file,
            space,
            yes,
            nested,
            only,
            exclude,
            skip_damaged,
            salvage,
            rename_trailing,
            wait_for_space,
            writers,
            progress_json: _,
        } => {
            if salvage && target.parts {
                bail!(
                    "--salvage reads one cut-off ZIP and cannot be combined with --parts. \
                     Nothing was modified"
                );
            }
            let (target, parts) = split_parts(target)?;
            if salvage {
                let archives = distinct(&target.archives)?;
                let out = target.output.as_deref();
                return Ok(each(&archives, true, |a| {
                    salvage_zip(a, out, space.keep_free)
                }));
            }
            let opts = Options {
                watch: None,
                // The entries left out stay in the archive, so it is kept.
                keep: keep.keep_archive || !only.is_empty() || !exclude.is_empty(),
                implied_keep: !keep.keep_archive && (!only.is_empty() || !exclude.is_empty()),
                only: (!only.is_empty()).then_some(only),
                exclude,
                replace: replace.replace,
                skip_existing: replace.skip_existing,
                keep_both: replace.keep_both,
                verify_first,
                sha256,
                no_checksum_file,
                keep_free: space.keep_free,
                yes,
                several: false,
                merge_tail: false,
                nested,
                skip_damaged,
                rename_trailing,
                wait_for_space,
                parts,
                writers: writers.unwrap_or_default(),
                converting: None,
            };
            extract_all(target, opts)
        }
        Command::Check {
            target,
            keep,
            replace,
            space,
            rename_trailing,
            json: as_json,
        } => {
            if as_json {
                check_json_all(target, keep.keep_archive, space, rename_trailing)
            } else {
                check_all(target, keep.keep_archive, replace, space, rename_trailing)
            }
        }
        Command::List {
            archives,
            secret,
            rename_trailing,
            nested,
            nested_all,
            json: as_json,
        } => {
            let archives = distinct(&archives)?;
            let nested = nested
                .or(nested_all.then_some(3))
                .map(|depth| nested::Options {
                    depth,
                    all: nested_all,
                });
            if as_json {
                list_json_all(&archives, secret, rename_trailing, nested)
            } else {
                Ok(each(&archives, true, |a| {
                    list(a, secret.clone(), rename_trailing, nested)
                }))
            }
        }
        Command::Test {
            archives,
            secret,
            rename_trailing,
        } => {
            let archives = distinct(&archives)?;
            let code = each(&archives, true, |a| {
                test_command(a, secret.clone(), rename_trailing)
            });
            if archives.len() > 1 && code == 0 {
                say!("{GOOD}All {} archives passed.{GOOD:#}", archives.len());
            }
            Ok(code)
        }
        Command::Cleanup {
            paths,
            into,
            secret,
            json,
        } => cleanup::run(paths, &into, &secret, json),
        Command::Restore {
            archive,
            output,
            password,
            password_file,
            password_stdin,
            saved_passwords,
        } => {
            let secret = Secret {
                password,
                password_file,
                password_stdin,
                typed: Default::default(),
                saved_passwords,
                saved: Default::default(),
                for_zip: false,
                name_encoding: None,
            };
            restore(&archive, output.as_deref(), secret)
        }
        Command::Pack {
            folder,
            more,
            format,
            output,
            level,
            store,
            check,
            keep_source,
            remove_sources,
            #[cfg(debug_assertions)]
            resume,
            yes,
            keep_free,
            keep_hard_links,
            drop_metadata,
            allow_sparse,
            restore,
            into,
            finish,
            salvage,
            encrypt,
            password,
            password_file,
            password_stdin,
        } => {
            let mut secret = Secret {
                password,
                password_file,
                password_stdin,
                typed: Default::default(),
                // Pack does not take --saved-passwords: its password is
                // typed or given each time.
                saved_passwords: false,
                saved: Default::default(),
                for_zip: false,
                name_encoding: None,
            };
            // A password given any way means to encrypt with it; one taken
            // from HATCHZIP_PASSWORD only when asked to, as that may be set
            // for extraction.
            let encrypt = encrypt || given(&secret);
            #[cfg(debug_assertions)]
            if format == "zst" && remove_sources {
                if !yes
                    || !more.is_empty()
                    || output.is_some()
                    || store
                    || level.is_some()
                    || encrypt
                    || check
                    || keep_hard_links
                    || drop_metadata
                    || allow_sparse
                    || restore
                    || finish
                    || into.is_some()
                {
                    bail!(
                        "the in-place zst lab takes one file with --format zst --remove-sources \
                         --yes, and only --keep-free and --resume besides. Nothing was modified"
                    );
                }
                let done = pack::inplace::run(
                    &folder,
                    keep_free.unwrap_or(2_000_000_000),
                    resume,
                    &mut |names| {
                        println!("Working source:  {}", names.work.display());
                        println!("Partial archive: {}", names.part.display());
                        println!("Final archive:   {}", names.output.display());
                        println!(
                            "The source is released as it is packed. If the run stops, run the \
                             same command with --resume to continue; keep the working files."
                        );
                    },
                )?;
                println!("Packed {} bytes into {} bytes.", done.input, done.archive);
                return Ok(0);
            }
            #[cfg(debug_assertions)]
            if resume {
                bail!("--resume is only available for the in-place zst lab");
            }
            if format == "zst" {
                if !keep_source
                    || yes
                    || keep_free.is_some()
                    || !more.is_empty()
                    || store
                    || level.is_some()
                    || encrypt
                {
                    bail!(
                        "--format zst takes one file with --keep-source, without removal options, --store, --level or encryption. Nothing was written"
                    );
                }
                return pack_folder(
                    &folder,
                    None,
                    output,
                    pack::Format::Zstd,
                    check,
                    false,
                    secret,
                );
            }
            let (folder, items) = if more.is_empty() {
                (folder, None)
            } else {
                if restore || finish {
                    bail!("--restore and --finish take one archive. Nothing was modified");
                }
                if output.is_none() {
                    bail!(
                        "packing several items into one archive needs its name: add -o NAME.zip. \
                         Nothing was written"
                    );
                }
                let (parent, items) = items_of(&folder, &more)?;
                (parent, Some(items))
            };
            let items = items.as_deref();
            if format == "7z" {
                if !keep_source || yes || keep_free.is_some() {
                    bail!(
                        "7z packing requires --keep-source without removal options. Nothing was written"
                    );
                }
                if store || level.is_some() {
                    bail!("--store and --level require ZIP. Nothing was written");
                }
                if given(&secret) {
                    resolve(&mut secret)?;
                }
                return pack_folder(
                    &folder,
                    items,
                    output,
                    pack::Format::SevenZ,
                    check,
                    encrypt,
                    secret,
                );
            }
            let keep_free = keep_free.unwrap_or(2_000_000_000);
            if given(&secret) {
                resolve(&mut secret)?;
            }
            if restore {
                return pack_restore(&folder, into.as_deref(), keep_free, secret);
            }
            if let Some(output) = salvage {
                let packed = pack::remove::salvage(&folder, &output, &STOP)?;
                say!(
                    "Copied {} to {}. The interrupted pack and its journal are unchanged.",
                    count(packed, "file or link", "files and links"),
                    shown_path(&output)
                );
                return Ok(0);
            }
            if finish {
                return pack_finish(&folder, into.as_deref(), secret);
            }
            if !keep_source && !remove_sources {
                bail!(
                    "pack needs --keep-source or --remove-sources. --keep-source writes a normal \
                     archive and leaves the folder as it is: `hatchzip pack {} --keep-source`. \
                     --remove-sources removes each file from the folder once it is safely in the \
                     archive, for a folder there is no room to copy; add --check to see what it \
                     would do. Nothing was written",
                    shown_path(&folder)
                );
            }
            let method = if store {
                pack::Method::Store
            } else {
                pack::Method::Deflate(level.unwrap_or(6))
            };
            if remove_sources {
                let opts = pack::remove::Options {
                    method,
                    encrypt,
                    keep_free,
                    keep_hard_links,
                    drop_metadata,
                    allow_sparse,
                };
                pack_remove(&folder, items, output, &opts, check, yes, secret)
            } else {
                pack_folder(
                    &folder,
                    items,
                    output,
                    method.into(),
                    check,
                    encrypt,
                    secret,
                )
            }
        }
        Command::Convert {
            archive,
            output,
            level,
            store,
            encrypt,
            no_encrypt,
            encrypt_password_file,
            mut secret,
            no_checksum_file,
            check,
            yes,
            space,
            restore,
        } => {
            resolve(&mut secret)?;
            let encrypt = if encrypt || encrypt_password_file.is_some() {
                Some(true)
            } else if no_encrypt {
                Some(false)
            } else {
                None
            };
            convert::convert(convert::Args {
                archive,
                output,
                method: match store {
                    true => Some(pack::Method::Store),
                    false => level.map(pack::Method::Deflate),
                },
                encrypt,
                encrypt_password_file,
                secret,
                no_checksum_file,
                check,
                yes,
                keep_free: space.keep_free,
                restore,
            })
        }
        Command::Passwords(action) => passwords(action),
        Command::Completions { shell } => {
            // Named after however we were called, so `hz completions bash`
            // completes the `hz` alias.
            let name = std::env::args_os()
                .next()
                .and_then(|a| {
                    Path::new(&a)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                })
                .filter(|n| n == "hz")
                .unwrap_or_else(|| "hatchzip".into());
            clap_complete::generate(shell, &mut Cli::command(), name, &mut io::stdout());
            Ok(0)
        }
        Command::Man => {
            clap_mangen::Man::new(Cli::command()).render(&mut io::stdout())?;
            Ok(0)
        }
    }
}

/// `hatchzip passwords`. Nothing here prints a password, only counts.
fn passwords(action: cli::Passwords) -> Result<u8> {
    let saved = SavedPasswords::system()?;
    match action {
        cli::Passwords::Add => {
            let password = read_secret()?;
            if saved.add(&password)? {
                say!("Password saved. {}.", saved_count(saved.count()?));
            } else {
                say!("That password was saved already. It is now tried first.");
            }
        }
        cli::Passwords::List { count } => {
            let n = saved.count()?;
            if count {
                println!("{n}");
            } else {
                println!("{}.", saved_count(n));
            }
        }
        cli::Passwords::Remove => {
            let password = read_secret()?;
            if !saved.remove(&password)? {
                bail!("that password is not among the saved ones. Nothing was removed");
            }
            say!("Password removed. {}.", saved_count(saved.count()?));
        }
        cli::Passwords::Clear => {
            let n = saved.clear()?;
            say!(
                "{}",
                match n {
                    1 => "Removed 1 saved password.".to_string(),
                    n => format!("Removed {n} saved passwords."),
                }
            );
        }
    }
    Ok(0)
}

fn saved_count(n: usize) -> String {
    match n {
        0 => "No passwords are saved".into(),
        1 => "1 password is saved".into(),
        n => format!("{n} passwords are saved"),
    }
}

/// A password for `passwords add` or `remove`: typed with hidden input on
/// a terminal, else the first line of standard input.
fn read_secret() -> Result<String> {
    let password = if io::stdin().is_terminal() {
        rpassword::prompt_password("Password: ").context("cannot read the password")?
    } else {
        let mut line = String::new();
        io::stdin()
            .lock()
            .read_line(&mut line)
            .context("cannot read the password from standard input")?;
        password_line(&line).to_string()
    };
    if password.is_empty() {
        bail!("no password was given. Nothing was changed");
    }
    Ok(password)
}

/// The password on a line of standard input: without the line ending, and
/// without the byte order mark that PowerShell and some editors write first.
fn password_line(line: &str) -> &str {
    let line = line.trim_end_matches(['\r', '\n']);
    line.strip_prefix('\u{feff}').unwrap_or(line)
}

/// With `--parts`, the first part as the one archive, and the other parts
/// given; without it, the target as it is and no parts.
fn split_parts(mut target: Target) -> Result<(Target, Vec<PathBuf>)> {
    if !target.parts {
        return Ok((target, Vec::new()));
    }
    let (first, rest) = session::first_of_parts(&target.archives)?;
    target.archives = vec![first];
    Ok((target, rest))
}

/// The archives as given, minus repeats. Volumes of one split set count
/// once, so `game.7z.*` from a shell glob means the one archive. The glob
/// also matches the progress files next to the first volume
/// (`game.z01.hatchzip`, ...), which are left out when their archive is
/// given too.
fn distinct(archives: &[PathBuf]) -> Result<Vec<PathBuf>> {
    // An absolute path can still reach one file two ways, through a linked
    // folder, so repeats are told apart by the path with links resolved.
    // The archive may be gone already (a resume after its last volume was
    // emptied), so its folder is resolved instead.
    let key = |a: &Path| -> Result<PathBuf> {
        let primary = locate(a)?.0;
        Ok(std::fs::canonicalize(&primary)
            .ok()
            .or_else(|| {
                let dir = std::fs::canonicalize(primary.parent()?).ok()?;
                Some(dir.join(primary.file_name()?))
            })
            .unwrap_or(primary))
    };
    let owner = |a: &Path| {
        let name = a.to_str()?;
        [
            ".hatchzip",
            ".hatchzip-tail",
            ".hatchzip-folders",
            ".hatchzip-state-0",
            ".hatchzip-state-1",
        ]
        .iter()
        .find_map(|s| name.strip_suffix(s))
        .map(PathBuf::from)
    };
    let mut given = std::collections::HashSet::new();
    for a in archives.iter().filter(|a| owner(a.as_path()).is_none()) {
        given.insert(key(a)?);
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for a in archives {
        if let Some(of) = owner(a.as_path())
            && given.contains(&key(&of)?)
        {
            continue;
        }
        if seen.insert(key(a)?) {
            out.push(a.clone());
        }
    }
    Ok(out)
}

/// Runs `f` on every archive, even after one fails, and returns the first
/// status that is not success. With several archives, each one's output is
/// headed by its name when `headed`.
fn each(archives: &[PathBuf], headed: bool, mut f: impl FnMut(&Path) -> Result<u8>) -> u8 {
    let mut first = 0;
    for (i, a) in archives.iter().enumerate() {
        if archives.len() > 1 {
            if i > 0 {
                say!();
            }
            if headed {
                say!("{BOLD}{}{BOLD:#}", shown_path(a));
            }
        }
        let code = f(a).unwrap_or_else(|e| fail(&e));
        if first == 0 {
            first = code;
        }
    }
    first
}

/// Prints the space plan and returns whether it fits. The verdict prints
/// even under `--quiet`, since it is the whole answer.
fn report(
    job: &Job,
    out: &Path,
    journal: Option<&Journal>,
    keep_free: u64,
    keep: bool,
) -> Result<bool> {
    report_short(job, out, journal, keep_free, keep).map(|p| p.fits)
}

struct Planned {
    fits: bool,
    /// How many bytes more the plan needs, 0 if it fits.
    more: u64,
    /// See [`session::SpacePlan::snapshot_only`].
    snapshot_only: bool,
}

/// [`report`], also giving what a run that has to wait for space asks for.
fn report_short(
    job: &Job,
    out: &Path,
    journal: Option<&Journal>,
    keep_free: u64,
    keep: bool,
) -> Result<Planned> {
    let refusal = job.in_place_refusal();
    // A refused mode has no useful peak. Preview the alternative without
    // changing which mode the caller may start.
    let preview_keep = keep || (journal.is_none() && refusal.is_some());
    let plan = session::plan(job, out, journal.is_some(), keep_free, preview_keep)?;
    let left = job.remaining_size();
    let more = plan.shortfall();
    events::planned(events::Plan {
        resuming: journal.is_some(),
        format: job.format_name,
        total: journal.map_or(left, |j| j.total_size),
        remaining: left,
        plan: &plan,
        refusal: refusal.clone(),
    });

    say!(
        "{BOLD}{}{BOLD:#}  {}, {} uncompressed in {}{}",
        display_name(job),
        archive_size(job, journal.is_some(), job.format_name),
        human(left),
        entries(job.item_count()),
        if journal.is_some() { " remaining" } else { "" }
    );
    if let Some(j) = journal {
        say!(
            "  resuming: {} of {} remaining",
            human(left),
            human(j.total_size)
        );
    }
    say_names(job);
    say_renamed(job);
    say!("  available                    {}", human(plan.free));
    say!("  freed on destination         {}", human(plan.freed));
    if keep && let Some(why) = &refusal {
        say!("  in-place unavailable         {why}");
    }
    if plan.keep_archive {
        say!(
            "  required                     {BOLD}{}{BOLD:#} peak {DIM}(+{} reserved){DIM:#}",
            human(plan.needed),
            human(plan.keep_free)
        );
        say!(
            "  {DIM}note: the archive is kept, so space is required for all extracted files{DIM:#}"
        );
    } else {
        say!(
            "  standard extraction needs    {}",
            human(plan.normal_needs)
        );
        say!(
            "  required                     {BOLD}{}{BOLD:#} peak {DIM}(+{} reserved){DIM:#}",
            human(plan.needed),
            human(plan.keep_free)
        );
        if plan.in_place_estimated {
            say!(
                "  {DIM}note: the required space is estimated; the extraction checks the free space again as it goes{DIM:#}"
            );
        }
        if !plan.reclaims {
            say!(
                "  {DIM}note: the destination is on another drive, so removing the archive does not free space there{DIM:#}"
            );
        }
        if plan.archive_kept_whole {
            say!(
                "  {DIM}note: this drive cannot release space inside a file, so the compressed archive remains whole until extraction completes and room is required for the archive and every extracted file{DIM:#}"
            );
        }
        if plan.shared > plan.snapshot {
            say!(
                "  {DIM}note: a copy of the archive or a snapshot shares {} of its data, so removing the archive does not free that space{DIM:#}",
                human(plan.shared - plan.snapshot)
            );
        }
        if plan.snapshot > 0 {
            say!(
                "  {DIM}note: a snapshot holds {} of the archive's data. macOS normally deletes it by itself when space runs short, so the required space does not count it{DIM:#}",
                human(plan.snapshot)
            );
        }
    }
    if plan.fits {
        say!(
            "  Does this fit?               {}",
            if plan.keep_archive {
                "Fits with a copy"
            } else {
                "Fits in place"
            }
        );
        say!("  available after              {}", human(plan.free_after));
        if !plan.keep_archive && plan.either && plan.normal_fits() {
            say!(
                "  {DIM}note: there is also enough space to keep the archive (--keep-archive){DIM:#}"
            );
        }
    } else {
        let short = human(more);
        say!("  Does this fit?               Does not fit ({short} short)");
        tell!(
            "{ERROR}Insufficient disk space:{ERROR:#} {short} more is required. Free up space or lower --keep-free."
        );
        events::note_error(format!("insufficient disk space: {short} more is required"));
        if refusal.is_none() && plan.keep_archive && plan.either && plan.in_place_fits() {
            tell!(
                "Without --keep-archive, the archive is removed during extraction and only {} is required.",
                human(plan.in_place_needs)
            );
        }
        if plan.shared_bound {
            tell!(
                "Without the copy or the snapshot that shares the archive's data, there would be \
                 enough space. Delete it, or extract to another drive."
            );
        }
        if plan.solid_block_bound {
            tell!(
                "{DIM}Most of the required space is one solid block, which can only be released after \
                 it is fully extracted. Archives created with smaller solid blocks require much \
                 less space.{DIM:#}"
            );
        }
        if let Some(file) = plan.file_bound {
            tell!("{}", file_bound_reason(file, &short));
        }
    }
    // Once the progress stream reports a shortfall, the caller must
    // return no_space even when keeping the archive is the only option.
    if journal.is_none() && (plan.fits || !events::on()) {
        in_place_possible(refusal.as_deref(), keep)?;
    }
    Ok(Planned {
        fits: plan.fits,
        more,
        snapshot_only: !plan.keep_archive && plan.snapshot_only(),
    })
}

/// Why one file holds the space, and what to do, in one line.
fn file_bound_reason(file: session::FileBound, short: &str) -> String {
    let size = human(file.size);
    let what = match (file.whole, file.parts) {
        (true, 1) => format!("This archive is one {size} file"),
        (false, 1) => format!("One file in this archive is {size}"),
        (true, n) => format!("This archive is one {size} file split across {n} parts"),
        (false, n) => format!("One {size} file in this archive is split across {n} parts"),
    };
    let held = if file.parts > 1 {
        "Parts can only be removed once that whole file is out"
    } else {
        "Its space in the archive is only released once all of it is out"
    };
    format!(
        "{what}. {held}, so it needs room for all of it. Free {short} more, or extract it to \
         another drive."
    )
}

fn check_all(
    target: Target,
    keep: bool,
    replace: Replace,
    space: Space,
    rename_trailing: bool,
) -> Result<u8> {
    let (target, parts) = split_parts(target)?;
    let archives = distinct(&target.archives)?;
    let code = each(&archives, false, |a| {
        check(
            a,
            target.output.clone(),
            target.secret.clone(),
            (keep, &replace),
            &space,
            rename_trailing,
            &parts,
        )
    });
    if archives.len() > 1 {
        say!();
        say!(
            "{DIM}Each archive is checked against the space available now. Extracting one changes \
             the space available for the next; extract checks each one again just before it \
             starts.{DIM:#}"
        );
    }
    Ok(code)
}

fn check_json_all(target: Target, keep: bool, space: Space, rename_trailing: bool) -> Result<u8> {
    let (target, parts) = split_parts(target)?;
    let archives = distinct(&target.archives)?;
    let mut results = Vec::with_capacity(archives.len());
    let mut first_code = 0;

    for archive in &archives {
        let (result, code) = match open(
            archive,
            target.output.clone(),
            None,
            Access::Read,
            target.secret.clone(),
            rename_trailing,
            session::Volumes {
                given: &parts,
                keep,
            },
        ) {
            Ok((State::Fresh(job, out), _)) => {
                let metadata = json::ArchiveMetadata {
                    archive_path: json::archive_path(archive),
                    state: Some(json::ArchiveState::Fresh),
                    format: Some(job.format_name.to_string()),
                    archive_size_bytes: Some(job.storage.original_len()),
                    entry_count: Some(job.item_count()),
                    remaining_uncompressed_size_bytes: Some(job.remaining_size()),
                };

                let refusal = job.in_place_refusal();

                match session::plan(
                    &job,
                    &out,
                    false,
                    space.keep_free,
                    keep || refusal.is_some(),
                ) {
                    Ok(plan) => {
                        // Only once there is a plan to report with it: the
                        // search reads the large blocks' packed data.
                        let blocks = solid_blocks(&job, keep);
                        let code = match in_place_possible(refusal.as_deref(), keep) {
                            Err(error) => fail(&error),
                            Ok(()) if plan.fits => 0,
                            Ok(()) => EXIT_NO_SPACE,
                        };

                        (
                            json::CheckArchive {
                                archive: metadata,
                                space_plan: Some(json::CheckSpacePlan {
                                    fit: json::Fit::new(
                                        &plan,
                                        job.remaining_size(),
                                        refusal.clone(),
                                    ),
                                    needed_bytes: plan.needed,
                                    in_place_needed_bytes: refusal
                                        .is_none()
                                        .then_some(plan.in_place_needs),
                                    archive_kept_needed_bytes: Some(plan.normal_needs),
                                    archive_shared_bytes: plan.shared,
                                    available_bytes: plan.free,
                                    reserved_bytes: plan.keep_free,
                                    fits_in_place: if refusal.is_some() {
                                        None
                                    } else {
                                        Some(plan.in_place_fits())
                                    },
                                    fits_with_archive_kept: Some(plan.normal_fits()),
                                    in_place_refusal_reason: refusal,
                                }),
                                solid_blocks: blocks,
                                damaged_entries: None,
                                error: None,
                            },
                            code,
                        )
                    }
                    Err(error) => check_json_failure(metadata, error, None),
                }
            }

            Ok((State::Resume(job, journal), _)) => {
                let metadata = json::ArchiveMetadata {
                    archive_path: json::archive_path(archive),
                    state: Some(json::ArchiveState::Resuming),
                    format: Some(journal.format.clone()),
                    archive_size_bytes: None,
                    entry_count: Some(job.item_count()),
                    remaining_uncompressed_size_bytes: Some(job.remaining_size()),
                };

                let refusal = job.in_place_refusal();

                let damaged_entries = Some(journal.damaged.iter().map(Into::into).collect());

                match session::keeps_archive(&journal, keep) {
                    Err(error) => check_json_failure(metadata, error, damaged_entries),

                    Ok(keep) => {
                        match session::plan(&job, &journal.output, true, space.keep_free, keep) {
                            Ok(plan) => {
                                let code = if plan.fits { 0 } else { EXIT_NO_SPACE };
                                let blocks = solid_blocks(&job, keep);

                                (
                                    json::CheckArchive {
                                        archive: metadata,
                                        space_plan: Some(json::CheckSpacePlan {
                                            fit: json::Fit::new(
                                                &plan,
                                                journal.total_size,
                                                refusal.clone(),
                                            ),
                                            needed_bytes: plan.needed,
                                            in_place_needed_bytes: (!keep).then_some(plan.needed),
                                            archive_kept_needed_bytes: keep.then_some(plan.needed),
                                            archive_shared_bytes: plan.shared,
                                            available_bytes: plan.free,
                                            reserved_bytes: plan.keep_free,
                                            fits_in_place: if keep {
                                                None
                                            } else {
                                                Some(plan.fits)
                                            },
                                            fits_with_archive_kept: if keep {
                                                Some(plan.fits)
                                            } else {
                                                None
                                            },
                                            in_place_refusal_reason: refusal,
                                        }),
                                        solid_blocks: blocks,
                                        damaged_entries,
                                        error: None,
                                    },
                                    code,
                                )
                            }
                            Err(error) => check_json_failure(metadata, error, damaged_entries),
                        }
                    }
                }
            }

            Ok((State::Orphan(journal), _)) => (
                json::CheckArchive {
                    archive: json::ArchiveMetadata {
                        archive_path: json::archive_path(archive),
                        state: Some(json::ArchiveState::Resuming),
                        format: Some(journal.format.clone()),
                        archive_size_bytes: None,
                        entry_count: Some(0),
                        remaining_uncompressed_size_bytes: Some(0),
                    },
                    space_plan: None,
                    solid_blocks: None,
                    damaged_entries: Some(journal.damaged.iter().map(Into::into).collect()),
                    error: None,
                },
                0,
            ),

            Err(error) => {
                let metadata = json::ArchiveMetadata {
                    archive_path: json::archive_path(archive),
                    state: None,
                    format: None,
                    archive_size_bytes: None,
                    entry_count: None,
                    remaining_uncompressed_size_bytes: None,
                };

                check_json_failure(metadata, error, None)
            }
        };

        if first_code == 0 && code != 0 {
            first_code = code;
        }

        results.push(result);
    }

    let stdout = io::stdout();
    let mut output = stdout.lock();

    serde_json::to_writer(&mut output, &json::JsonDocument::new(results))?;
    writeln!(output)?;

    Ok(first_code)
}

/// How long `check` searches one archive's large solid blocks for restart
/// points. The search reads the blocks' packed data from the start, and for
/// a block that is not in the page cache that takes as long as reading the
/// block does (docs/formats.md has what was measured). So it ends here, and
/// what it found until then is reported as a part. A second is short enough
/// to need no progress line.
const RESTART_SEARCH: Duration = Duration::from_secs(1);

/// What the large solid blocks of a 7z archive hold in the way of restart
/// points, searched for [`RESTART_SEARCH`] at most. Only `check` asks, in
/// its text and its JSON alike: an extraction has no use for the answer.
/// `None` for an archive that is kept, whose blocks are not searched: it is
/// never released at all, so there is nothing for the answer to bear on.
fn large_blocks(job: &Job, keep: bool) -> Option<Vec<BlockRestarts>> {
    if keep {
        return None;
    }
    let limit = Instant::now() + RESTART_SEARCH;
    Some(job.large_block_restarts(&|| Instant::now() >= limit))
}

fn solid_blocks(job: &Job, keep: bool) -> Option<Vec<json::CheckSolidBlock>> {
    Some(large_blocks(job, keep)?.iter().map(Into::into).collect())
}

/// One line on what the large solid blocks of a 7z archive hold in the way
/// of restart points. It reports what the archive is like: whether a block
/// is streamed is decided by the extraction, from a search of the whole
/// block, so the line only says when that happens. A block whose search
/// stopped at the time limit is reported
/// as searched in part: its count is of that part and no spacing is given.
fn restart_note(blocks: &[BlockRestarts]) -> Option<String> {
    // A BCJ2 block's spacing is a bound from its header, which says so.
    let spacing = |b: &BlockRestarts| match b.restarts {
        Restarts::Mapped {
            points: 1..,
            widest,
            estimated,
        } => Some((widest, estimated)),
        _ => None,
    };
    let apart = |(widest, estimated): (u64, bool)| {
        let about = if estimated { " (estimated)" } else { "" };
        format!("at most {} of output apart{about}", human(widest))
    };
    let what = match blocks {
        [] => return None,
        [block] => {
            let has = match block.restarts {
                Restarts::Mapped {
                    points: points @ 1..,
                    widest,
                    estimated,
                } => format!(
                    "has {}, {}",
                    count(points, "restart point", "restart points"),
                    apart((widest, estimated))
                ),
                Restarts::Partial {
                    points: points @ 1..,
                    output,
                } => format!(
                    "has at least {}: the search stopped at its time limit, {} of output into \
                     the block",
                    count(points, "restart point", "restart points"),
                    human(output)
                ),
                _ => no_restart_points(block),
            };
            format!("one solid block holds {} and {has}", human(block.unpacked))
        }
        _ => {
            let partial = |b: &&BlockRestarts| matches!(b.restarts, Restarts::Partial { .. });
            let partial = blocks.iter().filter(partial).count() as u64;
            let found = |b: &&BlockRestarts| {
                let (Restarts::Mapped { points, .. } | Restarts::Partial { points, .. }) =
                    b.restarts
                else {
                    return false;
                };
                points > 0
            };
            // A spacing is the widest only if every block was searched to
            // its end.
            let rest = if partial == 0 {
                let widest = blocks.iter().filter_map(spacing).max().map(apart);
                widest.map_or(String::new(), |w| format!(", {w}"))
            } else {
                format!(
                    "; the search stopped at its time limit before the end of {}",
                    count(partial, "block", "blocks")
                )
            };
            format!(
                "restart points were found in {} of {} large solid blocks{rest}",
                blocks.iter().filter(found).count(),
                blocks.len(),
            )
        }
    };
    Some(format!(
        "{what}. An LZMA2 block with restart points is extracted as a stream when it does not \
         fit whole, freeing its space as it goes; any other solid block is released only after \
         it is fully extracted."
    ))
}

/// What to say of a block [`restart_note`] has no restart points for.
fn no_restart_points(block: &BlockRestarts) -> String {
    use json::NoRestartPoints as Why;
    let unsearched = |why: &str| format!("was not searched for restart points: {why}");
    match Why::of(&block.restarts) {
        Some(Why::Lzma) => "has no restart points: LZMA data has none".into(),
        Some(Why::Filter) => unsearched(&format!(
            "a filter in {} sits in front of its LZMA2 data that a restart cannot carry",
            block.method
        )),
        Some(Why::Bcj2) => unsearched("it uses BCJ2 in a chain other than the one 7-Zip writes"),
        Some(Why::Encrypted) => unsearched("it is encrypted"),
        Some(Why::OtherMethod) => unsearched(&format!("it uses {}", block.method)),
        // All that is known: the bytes did not read as the header says they
        // should. Which of the two is wrong, nothing here can tell.
        Some(Why::InvalidChunks) => "could not be searched for restart points: its data does not \
                                     read as the LZMA2 stream the archive's header describes"
            .into(),
        Some(Why::TimeLimit) => match block.restarts {
            Restarts::Partial {
                output: output @ 1..,
                ..
            } => format!(
                "has no restart points in the {} of output searched from its start, where the \
                 search stopped at its time limit",
                human(output)
            ),
            _ => unsearched("the search had reached its time limit"),
        },
        Some(Why::TooManyChunks) => {
            "was not searched to its end for restart points: it has more LZMA2 chunks than are \
             followed"
                .into()
        }
        Some(Why::ReadError) => {
            "could not be searched for restart points: its data could not be read".into()
        }
        Some(Why::NoDictionaryResets) | None => {
            "has no restart points: its LZMA2 data was written in one piece".into()
        }
    }
}

fn check_json_failure(
    metadata: json::ArchiveMetadata,
    error: anyhow::Error,
    damaged_entries: Option<Vec<json::DamagedJson>>,
) -> (json::CheckArchive, u8) {
    let message = format!("{error:#}");
    let code = fail(&error);

    (
        json::CheckArchive {
            archive: metadata,
            space_plan: None,
            solid_blocks: None,
            damaged_entries,
            error: Some(message),
        },
        code,
    )
}

fn check(
    archive: &Path,
    output: Option<PathBuf>,
    secret: Secret,
    (keep, replace): (bool, &Replace),
    space: &Space,
    rename_trailing: bool,
    parts: &[PathBuf],
) -> Result<u8> {
    let volumes = session::Volumes { given: parts, keep };
    let (state, _) = open(
        archive,
        output,
        None,
        Access::Read,
        secret,
        rename_trailing,
        volumes,
    )?;
    let fits = match state {
        State::Fresh(job, out) => {
            let fits = report(&job, &out, None, space.keep_free, keep)?;
            say_restarts(&job, keep);
            // Anything that would stop replacing them, extract reports.
            if let Ok(found) = session::existing(&job, &out)
                && !found.is_empty()
            {
                if replace.skip_existing {
                    say!(
                        "  {DIM}note: {} will be kept instead of the archive's copies{DIM:#}",
                        existing_files(found.len())
                    );
                } else if replace.keep_both {
                    say!("  {DIM}note: {}{DIM:#}", keeping_both(found.len()));
                } else if replace.replace {
                    say!(
                        "  {DIM}note: {} will be replaced{DIM:#}",
                        existing_files(found.len())
                    );
                } else {
                    say!(
                        "  {DIM}note: {} in the destination; extract with --replace to replace existing files{DIM:#}",
                        already_exist(found.len())
                    );
                }
            }
            fits
        }
        State::Resume(job, journal) => {
            let keep = session::keeps_archive(&journal, keep)?;
            let fits = report(&job, &journal.output, Some(&journal), space.keep_free, keep)?;
            say!("  {DIM}{}{DIM:#}", finish_or_stop(&journal));
            say_restarts(&job, keep);
            say_damaged_so_far(&journal);
            fits
        }
        State::Orphan(journal) => {
            say!("All entries are already extracted. Run extract to complete the cleanup.");
            say_damaged_so_far(&journal);
            true
        }
    };
    Ok(if fits { 0 } else { EXIT_NO_SPACE })
}

/// What to run on a partly extracted archive. `restore` is offered only
/// when it would work: past the point where part of the archive's data is
/// released, it refuses, so finishing is the only way.
fn finish_or_stop(journal: &Journal) -> &'static str {
    if hatchzip_core::restore::can_restore(journal) {
        "Run `hatchzip extract` to finish, or `hatchzip restore` to stop."
    } else {
        "Run `hatchzip extract` to finish. It can no longer be restored, since part of the \
         archive's data is already released."
    }
}

/// The archive's size and `what` it is, for a summary line. Once extraction
/// has begun, the file on disk may be shorter than the archive was, so both
/// sizes are given.
fn archive_size(job: &Job, resuming: bool, what: &str) -> String {
    let original = job.storage.original_len();
    match job.storage.current_len() {
        Ok(now) if resuming && now != original => {
            format!("{} {what} ({} originally)", human(now), human(original))
        }
        _ => format!("{} {what}", human(original)),
    }
}

/// What names the archive does not mark as UTF-8 are read as, when that is
/// not CP437, what every ZIP tool reads them as without being told.
fn say_names(job: &Job) {
    if let Some(names) = job.name_encoding().filter(|&n| n != NameEncoding::Cp437) {
        say!("  names                        {names}");
    }
}

fn say_renamed(job: &Job) {
    let n = job.renamed_changes().count();
    if n > 0 {
        say!(
            "  renamed                      {}",
            count(n as u64, "name", "names")
        );
    }
}

/// On a partially extracted archive: how many entries an earlier run went
/// past as damaged. The run that completes the extraction lists them.
fn say_damaged_so_far(journal: &Journal) {
    if !journal.damaged.is_empty() {
        say!(
            "  {DIM}note: {} so far damaged and not extracted whole (--skip-damaged); extract \
             lists them when it completes{DIM:#}",
            entries(journal.damaged.len())
        );
    }
}

/// Says what [`restart_note`] has to say about the blocks [`large_blocks`]
/// searched. It comes after the plan, which is on screen by then.
fn say_restarts(job: &Job, keep: bool) {
    if QUIET.load(Ordering::Relaxed) {
        return;
    }
    if let Some(blocks) = large_blocks(job, keep)
        && let Some(note) = restart_note(&blocks)
    {
        say!("  {DIM}note: {note}{DIM:#}");
    }
}

/// Refuses, before anything is touched, an archive that can only be
/// extracted while it is kept, such as a solid RAR, unless it is.
fn in_place_possible(refusal: Option<&str>, keep: bool) -> Result<()> {
    match refusal {
        Some(why) if !keep => bail!(
            "{why}. Run the command again with --keep-archive to extract it and keep the archive, \
             or extract it with another program"
        ),
        _ => Ok(()),
    }
}

fn list(
    archive: &Path,
    secret: Secret,
    rename_trailing: bool,
    nested: Option<nested::Options>,
) -> Result<u8> {
    let (job, journal) = match open(
        archive,
        None,
        None,
        Access::List(nested),
        secret,
        rename_trailing,
        Default::default(),
    )?
    .0
    {
        State::Fresh(job, _) => (job, None),
        State::Resume(job, journal) => (job, Some(journal)),
        State::Orphan(_) => bail!("no entries remain in this archive"),
    };
    println!("{BOLD}{:>10}  Name{BOLD:#}", "Size");
    let print_item = |item: &hatchzip_core::archive::Item| {
        let path = one_line(&item.path);
        match &item.kind {
            Kind::Dir => println!("{:>10}  {path}/", ""),
            Kind::File | Kind::FileCopy(_) => println!("{:>10}  {path}", human(item.size)),
            Kind::Symlink => println!("{:>10}  {path} {DIM}(symlink){DIM:#}", ""),
            Kind::HardLink(t) => {
                println!("{:>10}  {path} {DIM}(link to {}){DIM:#}", "", one_line(t))
            }
        }
    };
    if let Some(options) = nested {
        for entry in job.list_nested(archive, options)? {
            if entry.unknown_kind {
                println!(
                    "{:>10}  {} {DIM}(unknown kind){DIM:#}",
                    human(entry.item.size),
                    one_line(&entry.item.path)
                );
            } else {
                print_item(&entry.item);
            }
            if let Some(reason) = entry.skipped {
                println!("            (skipped: {})", one_line(reason));
            }
        }
    } else {
        for item in job.units.iter().rev().flat_map(|u| &u.items) {
            print_item(item);
        }
    }
    say!(
        "{DIM}{}{}, {} uncompressed, {}{DIM:#}",
        entries(job.item_count()),
        if journal.is_some() { " remaining" } else { "" },
        human(job.remaining_size()),
        archive_size(
            &job,
            journal.is_some(),
            &format!("{} archive", job.format_name)
        )
    );
    if let Some(j) = &journal {
        say!(
            "{DIM}partly extracted: the other entries are already in {}. {}{DIM:#}",
            shown_path(&j.output),
            finish_or_stop(j)
        );
    }
    if let Some(names) = job.name_encoding().filter(|&n| n != NameEncoding::Cp437) {
        say!("{DIM}names read as {names}{DIM:#}");
    }
    let renamed = job.renamed_changes().count();
    if renamed > 0 {
        say!(
            "{DIM}{} renamed{DIM:#}",
            count(renamed as u64, "name", "names")
        );
    }
    if let Some(why) = job.extraction_refusal() {
        say!("{DIM}note: {why}{DIM:#}");
    }
    Ok(0)
}

fn list_json_all(
    archives: &[PathBuf],
    secret: Secret,
    rename_trailing: bool,
    nested: Option<nested::Options>,
) -> Result<u8> {
    let mut results = Vec::with_capacity(archives.len());
    let mut first_code = 0;

    for archive in archives {
        let (result, code) = match open(
            archive,
            None,
            None,
            Access::List(nested),
            secret.clone(),
            rename_trailing,
            Default::default(),
        ) {
            Ok((State::Fresh(job, _), _)) => {
                list_json_job(archive, job, json::ArchiveState::Fresh, nested)
            }
            Ok((State::Resume(job, _), _)) => {
                list_json_job(archive, job, json::ArchiveState::Resuming, nested)
            }
            Ok((State::Orphan(journal), _)) => {
                let error = anyhow::anyhow!("no entries remain in this archive");
                let message = format!("{error:#}");
                let code = fail(&error);

                (
                    json::ListArchive {
                        archive: json::ArchiveMetadata {
                            archive_path: json::archive_path(archive),
                            state: Some(json::ArchiveState::Resuming),
                            format: Some(journal.format.to_string()),
                            archive_size_bytes: None,
                            entry_count: Some(0),
                            remaining_uncompressed_size_bytes: Some(0),
                        },
                        entries: Some(Vec::new()),
                        error: Some(message),
                    },
                    code,
                )
            }
            Err(error) => {
                let message = format!("{error:#}");
                let code = fail(&error);

                (
                    json::ListArchive {
                        archive: json::ArchiveMetadata {
                            archive_path: json::archive_path(archive),
                            state: None,
                            format: None,
                            archive_size_bytes: None,
                            entry_count: None,
                            remaining_uncompressed_size_bytes: None,
                        },
                        entries: None,
                        error: Some(message),
                    },
                    code,
                )
            }
        };

        if first_code == 0 && code != 0 {
            first_code = code;
        }

        results.push(result);
    }

    let stdout = io::stdout();
    let mut output = stdout.lock();

    serde_json::to_writer(&mut output, &json::JsonDocument::new(results))?;
    writeln!(output)?;

    Ok(first_code)
}

fn list_json_job(
    archive: &Path,
    job: Job,
    state: json::ArchiveState,
    nested: Option<nested::Options>,
) -> (json::ListArchive, u8) {
    let mut error = None;
    let mut code = 0;
    let entries = if let Some(options) = nested {
        match job.list_nested(archive, options) {
            Ok(rows) => Some(
                rows.into_iter()
                    .map(|row| {
                        let mut entry = json::ListEntry::from_item(&row.item, row.encrypted);
                        if row.unknown_kind {
                            entry.kind = json::EntryKind::Unknown;
                        }
                        entry.depth = Some(row.depth);
                        entry.nested_skip = row.skipped;
                        entry
                    })
                    .collect(),
            ),
            Err(e) => {
                code = fail(&e);
                error = Some(format!("{e:#}"));
                None
            }
        }
    } else {
        Some(
            job.units
                .iter()
                .rev()
                .flat_map(|unit| {
                    unit.items
                        .iter()
                        .map(move |item| json::ListEntry::from_item(item, unit.encrypted))
                })
                .collect(),
        )
    };

    let archive_size_bytes = match state {
        json::ArchiveState::Fresh => Some(job.storage.original_len()),
        json::ArchiveState::Resuming => None,
    };

    (
        json::ListArchive {
            archive: json::ArchiveMetadata {
                archive_path: json::archive_path(archive),
                state: Some(state),
                format: Some(job.format_name.to_string()),
                archive_size_bytes,
                entry_count: Some(job.item_count()),
                remaining_uncompressed_size_bytes: Some(job.remaining_size()),
            },
            entries,
            error,
        },
        code,
    )
}

fn test_command(archive: &Path, secret: Secret, rename_trailing: bool) -> Result<u8> {
    let job = match open(
        archive,
        None,
        None,
        Access::Read,
        secret,
        rename_trailing,
        Default::default(),
    )?
    .0
    {
        State::Fresh(job, _) => job,
        _ => bail!(
            "this archive is partially extracted and cannot be tested. Run extract to resume it, or restore to undo it"
        ),
    };
    // Only one copy of a doubled name can be tested, so passing would say
    // nothing about what extraction gives.
    if let Some(why) = job.extraction_refusal() {
        bail!("{why}");
    }
    match check_sfv(&job.storage) {
        Ok(Some(sfv)) => {
            let name = sfv.file_name().unwrap_or_default().to_string_lossy();
            say!("{GOOD}Checksums match:{GOOD:#} volumes verified against {name}.");
        }
        Ok(None) => {}
        Err(e) => {
            error(&e);
            return Ok(if STOP.load(Ordering::Relaxed) {
                EXIT_PAUSED
            } else {
                EXIT_DAMAGED
            });
        }
    }
    if let Err(e) = verify(&job, false, "Verifying") {
        error(&e);
        parts_to_get_again(&e);
        return Ok(EXIT_DAMAGED);
    }
    say!(
        "{GOOD}Test passed:{GOOD:#} {} verified.",
        entries(job.item_count())
    );
    Ok(0)
}

fn check_sfv(storage: &Storage) -> Result<Option<PathBuf>> {
    let reads = storage.reads();
    reads.reset();
    let reading = Reading::show(&reads);
    let result = session::check_sfv(storage, &|| STOP.load(Ordering::Relaxed));
    reading.finish();
    result
}

/// Reads the whole archive, with the same bar as the `.sfv` check.
fn check_sha256(storage: &Storage, expected: &Sha256Sum) -> Result<()> {
    let reads = storage.reads();
    reads.reset();
    let reading = Reading::show(&reads);
    let result = session::check_sha256(storage, expected, &|| STOP.load(Ordering::Relaxed));
    reading.finish();
    result
}

/// The same check against a checksum file found next to the archive. Says
/// which file before the read starts, since nobody asked for it, and gives
/// back the algorithm, when one hash covers the whole archive, and what
/// matched.
fn check_checksum_file(
    storage: &Storage,
    file: &ChecksumFile,
) -> Result<(Option<&'static str>, String)> {
    let name = file.path().file_name().unwrap_or_default();
    let name = name.to_string_lossy();
    say!("Found {name}: checking the archive against it (--no-checksum-file skips this).");
    let reads = storage.reads();
    reads.reset();
    let reading = Reading::show(&reads);
    let result = file.check(storage, &|| STOP.load(Ordering::Relaxed));
    reading.finish();
    // The file was not asked for, and may be stale or for another download.
    if let Err(e) = &result
        && !STOP.load(Ordering::Relaxed)
    {
        bail!("{e:#}. If {name} is not for this archive, --no-checksum-file skips it");
    }
    result?;
    Ok(match file.whole() {
        Some(sum) => (
            Some(sum.algorithm()),
            format!("the archive is {sum}, as {name} lists it."),
        ),
        // Each volume has a hash of its own, so there may be more than one
        // algorithm.
        None => (
            None,
            format!(
                "{} of {} volumes checked against {name}.",
                file.volumes(),
                storage.parts().len()
            ),
        ),
    })
}

/// A resumed extraction has cut the archive already, so no hash of the
/// original can match it any more. `storage` is what is left of it.
fn skip_sha256_note(opts: &Options, storage: Option<&Storage>) {
    if opts.sha256.is_some() {
        say!(
            "Skipping --sha256: this extraction was started already, so the archive is no longer \
             as it was."
        );
    } else if !opts.no_checksum_file
        && let Some(file) = storage.and_then(session::find_checksum_file)
    {
        say!(
            "Skipping the check against {}: this extraction was started already, so the archive \
             is no longer as it was.",
            file.path()
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
        );
    }
}

/// Put the archive next to the folder, keeping any dots in its name.
fn default_pack_output(folder: &Path, extension: &str, follow_last: bool) -> PathBuf {
    let folder = if follow_last {
        std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf())
    } else {
        std::path::absolute(folder)
            .ok()
            .and_then(|p| {
                let parent = std::fs::canonicalize(p.parent()?).ok()?;
                Some(parent.join(p.file_name()?))
            })
            .unwrap_or_else(|| folder.to_path_buf())
    };
    let mut name = folder.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(extension);
    folder.with_file_name(name)
}

fn count(n: u64, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// The folder that holds every item given, and each item's name in it.
/// Items in different folders are refused: one archive of them would have
/// no folder to put them back into.
fn items_of(folder: &Path, more: &[PathBuf]) -> Result<(PathBuf, Vec<String>)> {
    let mut parent: Option<PathBuf> = None;
    let mut items = Vec::new();
    for item in std::iter::once(folder).chain(more.iter().map(PathBuf::as_path)) {
        let given =
            std::path::absolute(item).with_context(|| format!("resolving {}", shown_path(item)))?;
        let given: PathBuf = given.components().collect();
        let (Some(up), Some(name)) = (given.parent(), given.file_name()) else {
            bail!(
                "{} is not an item in a folder. Nothing was written",
                shown_path(item)
            );
        };
        let up = std::fs::canonicalize(up)
            .with_context(|| format!("cannot open the folder {}", shown_path(up)))?;
        match &parent {
            // Both are canonical, so the same folder has the same path.
            Some(p) if *p != up => bail!(
                "{} is not in {}, where the other items are. One archive takes items of one \
                 folder. Nothing was written",
                shown_path(item),
                shown_path(p)
            ),
            Some(_) => {}
            None => parent = Some(up),
        }
        let Some(name) = name.to_str() else {
            bail!(
                "{}: the name is not valid Unicode. Nothing was written",
                shown_path(item)
            );
        };
        items.push(name.to_owned());
    }
    Ok((parent.unwrap_or_default(), items))
}

#[allow(clippy::too_many_arguments)]
fn pack_folder(
    folder: &Path,
    items: Option<&[String]>,
    output: Option<PathBuf>,
    format: pack::Format,
    check: bool,
    encrypt: bool,
    secret: Secret,
) -> Result<u8> {
    let source_kind = if format == pack::Format::Zstd {
        "file"
    } else {
        "folder"
    };
    let archive = output.unwrap_or_else(|| {
        default_pack_output(folder, format.extension(), format != pack::Format::Zstd)
    });
    let plan = match items {
        Some(items) => pack::plan_items(folder, items, &archive, format, encrypt)?,
        None => pack::plan(folder, &archive, format, encrypt)?,
    };
    say!(
        "{BOLD}{}{BOLD:#}  {} in {}, {}, {}",
        what_goes(&plan.source, plan.items.as_deref()),
        human(plan.bytes),
        count(plan.files, "file", "files"),
        count(plan.folders, "folder", "folders"),
        count(plan.links, "link", "links"),
    );
    say!(
        "  archive                      {}",
        shown_path(&plan.archive)
    );
    match format {
        pack::Format::SevenZ => {
            say!("  method                       LZMA2, one block per non-empty file")
        }
        pack::Format::Zstd => say!("  method                       Zstandard, independent frames"),
        pack::Format::Zip(pack::Method::Store) => say!("  method                       stored"),
        pack::Format::Zip(pack::Method::Deflate(level)) => {
            say!("  method                       deflate, level {level}")
        }
    }
    if plan.encrypted {
        match format {
            pack::Format::SevenZ => {
                say!("  encryption                   AES-256, every file and the index")
            }
            pack::Format::Zstd => unreachable!("Zstandard cannot be encrypted"),
            pack::Format::Zip(_) => say!("  encryption                   AES-256, every file"),
        }
    }
    say!("  available                    {}", human(plan.available));
    say!(
        "  required at most             {BOLD}{}{BOLD:#}",
        human(plan.needed)
    );
    say!(
        "  {DIM}note: the {source_kind} is kept, so space is required for the whole archive{DIM:#}"
    );
    if !plan.same_disk {
        say!("  {DIM}note: the archive goes on another drive than the {source_kind}{DIM:#}");
    }
    if plan.leftover {
        say!(
            "  {DIM}note: {} is left from an earlier run that stopped, and is removed first{DIM:#}",
            shown_path(&plan.temp)
        );
    }
    note_outside(&plan.outside, plan.items.is_some());
    if check {
        if plan.fits() {
            say!("Nothing was written.");
            return Ok(0);
        }
        println!(
            "{ERROR}The archive may not fit:{ERROR:#} at most {} is required and {} is available. \
             Compressible files need less; if the disk fills, the partial archive is removed. \
             Nothing was written.",
            human(plan.needed),
            human(plan.available)
        );
        return Ok(EXIT_NO_SPACE);
    }
    if !plan.fits() {
        eprintln!(
            "{ERROR}warning:{ERROR:#} the archive may not fit. If the disk fills, the partial \
             archive is removed and the {source_kind} is unchanged."
        );
    }
    let password = if plan.encrypted {
        Some(new_pack_password(secret, false)?)
    } else {
        None
    };

    ctrlc::set_handler(move || {
        if STOP.swap(true, Ordering::Relaxed) {
            std::process::exit(EXIT_PAUSED.into());
        }
        eprintln!("\nStopping. The partial archive is removed; the {source_kind} is unchanged.");
    })
    .context("installing Ctrl+C handler")?;
    let bar = progress_bar(plan.bytes, "Packing");
    let b = bar.clone();
    let result = pack::pack(&plan, format, password.as_ref(), &STOP, &mut |n| b.inc(n));
    bar.finish_and_clear();
    let report = match result {
        Ok(report) => report,
        Err(e) if e.is::<pack::Stopped>() => {
            eprintln!(
                "Stopped. The partial archive was removed and the {source_kind} is unchanged."
            );
            return Ok(EXIT_PAUSED);
        }
        Err(e) if e.is::<pack::NoSpace>() => {
            error(&e);
            return Ok(EXIT_NO_SPACE);
        }
        Err(e) => return Err(e),
    };
    let size = report.size;
    let ratio = if plan.bytes == 0 || !report.left.is_empty() {
        String::new()
    } else {
        format!(
            ", {:.0}% of the files' size",
            size as f64 * 100.0 / plan.bytes as f64
        )
    };
    say!(
        "{GOOD}Packed{GOOD:#} {} into {} ({}{ratio}). The {source_kind} was not changed.",
        packed_counts(
            plan.files - report.left.len() as u64,
            plan.folders,
            plan.links
        ),
        shown_path(&plan.archive),
        human(size),
    );
    let heading = if report.left.len() == 1 {
        "was not packed and is still in the folder"
    } else {
        "were not packed and are still in the folder"
    };
    list_files(heading, &report.left);
    Ok(if report.left.is_empty() {
        0
    } else {
        EXIT_FAILURE
    })
}

/// What a pack put in the archive, worded the same with and without
/// --remove-sources.
fn packed_counts(files: u64, folders: u64, links: u64) -> String {
    format!(
        "{}, {} and {}",
        count(files, "file", "files"),
        count(folders, "folder", "folders"),
        count(links, "link", "links"),
    )
}

/// Links stored whose targets the archive does not hold.
fn note_outside(outside: &[pack::Outside], items: bool) {
    if outside.is_empty() {
        return;
    }
    eprintln!(
        "{DIM}note:{DIM:#} {} outside the {}. Stored as links, never followed; the \
         archive does not hold what they point to:",
        if outside.len() == 1 {
            "1 symbolic link points".to_string()
        } else {
            format!("{} symbolic links point", outside.len())
        },
        if items { "items packed" } else { "folder" }
    );
    for s in outside.iter().take(10) {
        eprintln!("  {} -> {}", s.name, shown_path(&s.target));
    }
    if outside.len() > 10 {
        eprintln!("  and {} more", outside.len() - 10);
    }
}

/// Up to ten of `items`, each with why, under a heading that counts them.
fn list_files(heading: &str, items: &[(String, String)]) {
    if items.is_empty() {
        return;
    }
    eprintln!(
        "{ERROR}warning:{ERROR:#} {} {heading}:",
        count(items.len() as u64, "file", "files")
    );
    for (name, why) in items.iter().take(10) {
        eprintln!("  {name}: {why}");
    }
    if items.len() > 10 {
        eprintln!("  and {} more", items.len() - 10);
    }
}

/// What a pack takes: the folder, or the items of it by name.
fn what_goes(source: &Path, items: Option<&[String]>) -> String {
    match items {
        Some(items) => format!("{} in {}", items.join(", "), shown_path(source)),
        None => shown_path(source).to_string(),
    }
}

/// Whether what was typed is the last name of `path`, which is what confirms
/// a pack that removes its sources. A `y` is not enough: the answer has to
/// show that the person read what goes, or where.
fn names_path(answer: &str, path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy());
    name.is_some_and(|name| answer.trim_end_matches(['\r', '\n']) == name)
}

fn confirm_pack(plan: &pack::remove::Plan) -> Result<()> {
    // Debug builds let the tests answer without a terminal.
    let asked = io::stdin().is_terminal()
        || (cfg!(debug_assertions) && std::env::var_os("HATCHZIP_ASK_ANYWAY").is_some());
    if !asked {
        bail!(
            "pack --remove-sources removes the folder's files as they go into the archive; \
             pass --yes to confirm, or --keep-source to keep them"
        );
    }
    // Several items can be at the top of a drive, which has no name to type,
    // and their folder stays: the archive's name is asked for instead.
    let (what, named) = match plan.items() {
        Some(_) => ("archive", &plan.archive),
        None => ("folder", &plan.source),
    };
    let name = named
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let from = what_goes(&plan.source, plan.items());
    print!(
        "\n{BOLD}This is not a backup.{BOLD:#} Each file is permanently removed from {from} as \
         it is packed, not moved to the trash, and {} becomes the only copy.\nTo go ahead, type \
         the {what}'s name ({BOLD}{name}{BOLD:#}): ",
        shown_path(&plan.archive),
    );
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    if !names_path(&answer, named) {
        bail!("that is not the {what}'s name, so the pack was cancelled. Nothing was modified");
    }
    Ok(())
}

/// `pack --remove-sources`: the plan, the question, the run and what it
/// left behind.
#[allow(clippy::too_many_arguments)]
fn pack_remove(
    folder: &Path,
    items: Option<&[String]>,
    output: Option<PathBuf>,
    opts: &pack::remove::Options,
    check: bool,
    yes: bool,
    secret: Secret,
) -> Result<u8> {
    let archive = output.unwrap_or_else(|| default_pack_output(folder, "zip", true));
    let plan = match items {
        Some(items) => pack::remove::plan_items(folder, items, &archive, opts)?,
        None => pack::remove::plan(folder, &archive, opts)?,
    };
    say!(
        "{BOLD}{}{BOLD:#}  {} in {}, {}, {}",
        what_goes(&plan.source, plan.items()),
        human(plan.bytes),
        count(plan.files, "file", "files"),
        count(plan.folders_listed, "folder", "folders"),
        count(plan.links, "link", "links"),
    );
    if plan.resuming() {
        say!(
            "  resuming: {} already in the archive, the rest listed above",
            count(plan.packed, "entry", "entries")
        );
    }
    say!(
        "  archive                      {}",
        shown_path(&plan.archive)
    );
    match plan.method {
        pack::Method::Store => say!("  method                       stored"),
        pack::Method::Deflate(level) => {
            say!("  method                       deflate, level {level}")
        }
    }
    if plan.encrypted {
        say!("  encryption                   AES-256, every file");
    }
    say!("  available                    {}", human(plan.available));
    say!(
        "  keeping the folder needs     {} at most",
        human(plan.whole)
    );
    say!(
        "  required                     {BOLD}{}{BOLD:#} {DIM}(+{} reserved){DIM:#}",
        human(plan.needed),
        human(plan.keep_free)
    );
    say!(
        "  {DIM}note: each file is removed from the folder once it is safely in the archive; \
         space is required for the largest file ({}), and for the index and the journal \
         ({}){DIM:#}",
        human(plan.largest),
        human(plan.reserve)
    );
    if plan.shared > 0 {
        say!(
            "  {DIM}note: copies of these files or a snapshot share {} of their data, so removing \
             the files does not free that space{DIM:#}",
            human(plan.shared)
        );
    }
    if plan.snapshot > 0 {
        say!(
            "  {DIM}note: a snapshot holds {} of these files' data. macOS normally deletes it by \
             itself when space runs short, so the required space does not count it{DIM:#}",
            human(plan.snapshot)
        );
    }
    for note in &plan.notes {
        say!("  {DIM}note: {note}{DIM:#}");
    }
    say!(
        "  {DIM}note: not kept for any file: {}. The folder's own permissions and time come \
         back with `pack --restore`, not with a later extraction{DIM:#}",
        pack::remove::NEVER_KEPT
    );
    // With --drop-metadata, said before anything is removed: this is what
    // the archive will not hold, and after the run nothing else holds it.
    if !plan.lost.is_empty() {
        eprintln!(
            "{ERROR}warning:{ERROR:#} --drop-metadata packs these without what a ZIP does not \
             hold, which is then gone for good:"
        );
        for (kind, items) in &plan.lost {
            eprintln!("  {}: {kind}", count(*items, "item", "items"));
        }
    }
    note_outside(&plan.outside, plan.items().is_some());
    let short = human(
        plan.needed
            .saturating_add(plan.keep_free)
            .saturating_sub(plan.available),
    );
    if check {
        if plan.fits() {
            say!("Nothing was modified.");
            return Ok(0);
        }
        println!(
            "{ERROR}Not enough free space:{ERROR:#} {short} more is required. Nothing was \
             modified."
        );
        return Ok(EXIT_NO_SPACE);
    }
    if !plan.fits() {
        let untouched = if plan.resuming() {
            "What is packed so far is kept; free up space and run the same command again."
        } else {
            "Nothing was modified."
        };
        println!("{ERROR}Not enough free space:{ERROR:#} {short} more is required. {untouched}");
        return Ok(EXIT_NO_SPACE);
    }
    // A resume goes on with a pack the person already confirmed.
    if !yes && !plan.resuming() {
        confirm_pack(&plan)?;
    }
    // A resume goes on with the password the pack began with, checked
    // against what it already packed. With nothing to check it against, it
    // is asked for twice, as for a new pack.
    let password = if plan.password_is_new() {
        Some(new_pack_password(secret, plan.resuming())?)
    } else if plan.needs_password() {
        Some(known_pack_password(secret, |p| plan.check_password(p))?)
    } else if let Some(p) = secret.password.as_deref().filter(|_| plan.resuming()) {
        // Refused by the run, before anything is changed, for a pack that
        // began without one.
        Some(pack::Password::new(p)?)
    } else {
        None
    };

    ctrlc::set_handler(|| {
        if STOP.swap(true, Ordering::Relaxed) {
            std::process::exit(EXIT_PAUSED.into());
        }
        eprintln!(
            "\nStopping. The batch being packed is dropped and its files stay in the folder; \
             what is packed so far is kept. Press Ctrl+C again to exit immediately."
        );
    })
    .or_else(already_handled)
    .context("installing Ctrl+C handler")?;
    let bar = progress_bar(plan.bytes, "Packing");
    let (b1, b2) = (bar.clone(), bar.clone());
    let result = pack::remove::run(
        plan,
        password,
        &STOP,
        &mut pack::remove::Progress {
            read: &mut |n| b1.inc(n),
            committed: &mut |len| b2.set_message(format!("archive: {}", human(len))),
        },
    );
    bar.finish_and_clear();
    let report = match result {
        Ok(pack::remove::Outcome::Finished(report)) => report,
        Ok(pack::remove::Outcome::Paused) => {
            eprintln!("Pack paused. Run the same command to go on.");
            return Ok(EXIT_PAUSED);
        }
        Err(e) if e.is::<pack::NoSpace>() => {
            error(&e);
            return Ok(EXIT_NO_SPACE);
        }
        Err(e) => return Err(e),
    };
    say!(
        "{GOOD}Packed{GOOD:#} {} into {} ({}). Free space went from {} to {}.",
        packed_counts(report.files, report.folders, report.links),
        shown_path(&report.archive),
        human(report.size),
        human(report.free_before),
        human(report.free_after),
    );
    list_files(
        "are in the archive and were also left in the folder",
        &report.kept,
    );
    list_files("were not packed and are still in the folder", &report.left);
    if report.others_count > 0 {
        eprintln!(
            "{ERROR}warning:{ERROR:#} {} in the folder now that appeared while it was packed, \
             and not in the archive:",
            if report.others_count == 1 {
                "1 item is".to_string()
            } else {
                format!("{} items are", report.others_count)
            }
        );
        for name in report.others.iter().take(10) {
            eprintln!("  {name}");
        }
        if report.others_count > 10 {
            eprintln!("  and {} more", report.others_count - 10);
        }
    }
    match (report.items, report.folder_removed) {
        (false, true) => say!("The folder was left empty and was removed."),
        (false, false) => say!("The folder still holds what is listed above, so it was kept."),
        (true, true) => say!("Every item was packed and removed; the folder they were in stays."),
        (true, false) => say!("Some items still hold what is listed above, so they were kept."),
    }
    // Anything listed means the folder was not packed whole.
    let whole = report.kept.is_empty() && report.left.is_empty() && report.others_count == 0;
    Ok(if whole { 0 } else { EXIT_FAILURE })
}

/// A Ctrl+C handler set already, by `convert`, which runs a pack after an
/// extraction in one process, is the one that stays.
fn already_handled(e: ctrlc::Error) -> Result<(), ctrlc::Error> {
    match e {
        ctrlc::Error::MultipleHandlers => Ok(()),
        e => Err(e),
    }
}

/// `pack --finish`: complete the archive as it is and remove nothing more.
fn pack_finish(archive: &Path, into: Option<&Path>, secret: Secret) -> Result<u8> {
    // A fully committed batch needs no password. Only ask when there
    // are encrypted bytes to compare with a source before cutting.
    let done = match pack::remove::finish(archive, into, &STOP) {
        Err(e) if e.is::<PasswordNeeded>() => {
            let password =
                known_pack_password(secret, |p| pack::remove::check_restore_password(archive, p))?;
            pack::remove::finish_with_password(archive, into, Some(&password), &STOP)?
        }
        other => other?,
    };
    if done.packed == 0 {
        say!(
            "{GOOD}Pack discarded.{GOOD:#} Nothing had been packed, and {} was not changed.",
            shown_path(&done.source)
        );
        return Ok(0);
    }
    say!(
        "{GOOD}Finished{GOOD:#} {} as it was: a normal ZIP of the {} packed so far ({}). \
         Nothing more was removed.",
        shown_path(&done.archive),
        count(done.packed, "file or link", "files and links"),
        human(done.size),
    );
    say!(
        "{} was not touched: what was not packed yet is still there, and so is any file of \
         the last batch that had not been removed, which is then in both places.",
        shown_path(&done.source)
    );
    Ok(0)
}

/// `pack --restore`: complete the archive as it is and extract it back.
fn pack_restore(archive: &Path, into: Option<&Path>, keep_free: u64, secret: Secret) -> Result<u8> {
    // Checked before anything is changed, as the restore checks it again.
    let password = if pack::remove::protected(archive) {
        Some(known_pack_password(secret, |p| {
            pack::remove::check_restore_password(archive, p)
        })?)
    } else {
        None
    };
    ctrlc::set_handler(|| {
        if STOP.swap(true, Ordering::Relaxed) {
            std::process::exit(EXIT_PAUSED.into());
        }
        eprintln!(
            "\nPausing after the current batch. Run the same command to go on. Press Ctrl+C \
             again to exit immediately."
        );
    })
    .or_else(already_handled)
    .context("installing Ctrl+C handler")?;
    let bar = if QUIET.load(Ordering::Relaxed) {
        ProgressBar::hidden()
    } else {
        // How much comes back is only known once the archive is complete.
        let bar = ProgressBar::new_spinner();
        bar.set_style(
            ProgressStyle::with_template("{prefix} {binary_bytes}  {binary_bytes_per_sec}")
                .expect("valid template"),
        );
        bar.set_prefix("Putting files back");
        bar.enable_steady_tick(Duration::from_millis(200));
        bar
    };
    let result = pack::remove::restore(
        archive,
        into,
        password.as_ref(),
        keep_free,
        &STOP,
        &mut || {
            let b = bar.clone();
            Progress {
                on_bytes: Box::new(move |n| b.inc(n)),
                on_commit: Box::new(|_| {}),
            }
        },
    );
    bar.finish_and_clear();
    let restored = match result {
        Ok(pack::remove::RestoreOutcome::Finished(restored)) => restored,
        Ok(pack::remove::RestoreOutcome::Paused) => {
            eprintln!("Paused. Run the same command to go on putting the files back.");
            return Ok(EXIT_PAUSED);
        }
        Err(e) if e.is::<pack::NoSpace>() => {
            error(&e);
            return Ok(EXIT_NO_SPACE);
        }
        Err(e) => return Err(e),
    };
    if let Some(warning) = &restored.warning {
        eprintln!("warning: {warning}");
    }
    if restored.entries == 0 {
        say!(
            "{GOOD}Pack discarded.{GOOD:#} Nothing had been packed, and {} was not changed.",
            shown_path(&restored.source)
        );
        return Ok(0);
    }
    say!(
        "{GOOD}Files put back:{GOOD:#} the {} that were packed are in {} again, and the \
         archive was removed.",
        count(restored.entries, "file or link", "files and links"),
        shown_path(&restored.source)
    );
    if restored.both > 0 {
        say!(
            "{} had changed in the folder after being packed, or was put there since. The \
             folder's own is under its name, untouched, and the archive's copy is next to it \
             with a number added.",
            count(restored.both, "file", "files")
        );
    }
    Ok(0)
}

fn entries(n: usize) -> String {
    if n == 1 {
        "1 entry".into()
    } else {
        format!("{n} entries")
    }
}

fn existing_files(n: usize) -> String {
    if n == 1 {
        "1 existing file".into()
    } else {
        format!("{n} existing files")
    }
}

/// The note for `--keep-both`, with the naming `hatchzip_core::replace`
/// uses for the archive's copies.
fn keeping_both(n: usize) -> String {
    format!(
        "{} will be kept, and the archive's {} added beside {} under a new name such as \
         name (2).ext",
        existing_files(n),
        if n == 1 { "copy" } else { "copies" },
        if n == 1 { "it" } else { "them" },
    )
}

fn report_volumes_left(volumes: &[PathBuf]) {
    for path in volumes {
        say!("Left {} in place.", shown_path(path));
    }
}

/// Where `--keep-both` put the archive's copies, by the names they got.
fn report_beside(beside: &[hatchzip_core::replace::Beside], output: &Path) {
    for b in beside.iter().take(10) {
        say!(
            "The archive's copy of {} was saved as {}.",
            shown_path(&output.join(&b.entry)),
            shown_path(&output.join(&b.beside))
        );
    }
    if beside.len() > 10 {
        say!("and {} more", beside.len() - 10);
    }
}

/// Symbolic links whose verbatim target still refers to a path that was
/// renamed during extraction.
fn report_renamed_symlinks(links: &[engine::RenamedSymlink], output: &Path) {
    if links.is_empty() {
        return;
    }
    say!(
        "Note: {} still {} to a path that was renamed (symbolic link targets are left unchanged):",
        count(links.len() as u64, "symbolic link", "symbolic links"),
        if links.len() == 1 { "points" } else { "point" },
    );
    for l in links.iter().take(10) {
        say!(
            "  {} -> {}",
            shown_path(&output.join(&l.path)),
            one_line(&l.target),
        );
    }
    if links.len() > 10 {
        say!("  and {} more", links.len() - 10);
    }
}

fn already_exist(n: usize) -> String {
    if n == 1 {
        "1 file already exists".into()
    } else {
        format!("{n} files already exist")
    }
}

/// Refuses files in the way of a run without `--replace`. Nothing was
/// touched yet.
fn refuse_existing(out: &Path, found: &[PathBuf], merge: bool) -> anyhow::Error {
    let first = hatchzip_core::replace::on_disk(out, &found[0]);
    let what = match found.len() {
        1 => format!("{} already exists", shown_path(&first)),
        n => format!(
            "{} and {} other {} already exist",
            shown_path(&first),
            n - 1,
            if n == 2 { "file" } else { "files" }
        ),
    };
    if merge {
        anyhow::anyhow!(
            "{what}. The contents do not match. Use --keep-both to keep both versions or choose another destination"
        )
    } else {
        anyhow::anyhow!(
            "{what}. Use --replace to replace existing files, or choose another destination"
        )
    }
}

/// Restores `archive`, asking for the password of a RAR with encrypted file
/// names as extract does: when none was given, and again (up to three
/// times) when one was wrong. Nothing is written until it is proven.
///
/// A password given is only handed over once the archive asks for one, so
/// restore can tell when it went unused. That is a warning, not a refusal:
/// extract never refuses a password an archive does not need either, since
/// one password serves every archive of a command.
fn restore(archive: &Path, output: Option<&Path>, mut secret: Secret) -> Result<u8> {
    let flagged =
        secret.password.is_some() || secret.password_file.is_some() || secret.password_stdin;
    resolve(&mut secret)?;
    let can_prompt = can_prompt(&secret);
    let mut given = secret.password.take();
    let mut password = None;
    let mut tries = 0;
    // Tried after the one given and before the prompt, quietly, as for
    // extract; restore proves each before it writes anything.
    let mut saved = secret.saved.iter();
    let mut trying_saved = false;
    let r = loop {
        let e = match hatchzip_core::restore::restore_with_password(
            archive,
            output,
            password.as_deref(),
        ) {
            Ok(r) => break r,
            Err(e) => e,
        };
        let wrong = e.is::<WrongPassword>();
        if e.is::<PasswordNeeded>()
            && let Some(p) = given.take()
        {
            password = Some(p);
            continue;
        }
        if (wrong || e.is::<PasswordNeeded>())
            && let Some(p) = saved.next()
        {
            password = Some(p.clone());
            trying_saved = true;
            continue;
        }
        if !(wrong || e.is::<PasswordNeeded>()) || !can_prompt || tries == 3 {
            return Err(e);
        }
        if wrong && !std::mem::take(&mut trying_saved) {
            eprintln!("{ERROR}Incorrect password.{ERROR:#}");
        }
        tries += 1;
        match prompt_password() {
            Some(p) => password = Some(p),
            None => return Err(e),
        }
    };
    let name = r.archive.file_name().unwrap_or_default().to_string_lossy();
    if flagged && given.is_some() {
        eprintln!(
            "warning: the password was not used. Restore only needs one for a RAR archive whose \
             file names are encrypted, or to check files it would remove that an encrypted entry \
             of {name} was extracted to, and there were none."
        );
    }
    if let Some(warning) = &r.link_warning {
        eprintln!("warning: {warning}");
    }
    if r.nothing_extracted {
        say!(
            "{GOOD}Extraction progress discarded.{GOOD:#} {name} was not modified, since nothing \
             had been extracted from it yet."
        );
    } else if r.kept {
        say!("{GOOD}Extraction progress discarded.{GOOD:#} {name} was kept and was not modified.");
    } else {
        say!(
            "{GOOD}Archive restored.{GOOD:#} {name} is a standard {} archive again and contains \
             the {} not yet extracted.",
            r.format,
            entries(r.entries)
        );
    }
    if !r.nothing_extracted {
        say!("Extracted files remain in {}.", shown_path(&r.output));
    }
    report_beside(&r.beside, &r.output);
    if !r.changed.is_empty() {
        let files = match r.changed.len() {
            1 => "1 file that changed after the run was left as it is".to_string(),
            n => format!("{n} files changed after the run were left as they are"),
        };
        say!("{files}:");
        for rel in &r.changed {
            say!("  {}", shown_path(&r.output.join(rel)));
        }
    }
    if !r.unchecked.is_empty() {
        let files = match r.unchecked.len() {
            1 => "1 file could not be checked against the archive, so it was left as it is"
                .to_string(),
            n => format!(
                "{n} files could not be checked against the archive, so they were left as they are"
            ),
        };
        // With a password given, the only reason left is damage.
        let why = match password.is_some() {
            true => "the entry could not be read, as when it is damaged",
            false => "an encrypted entry needs its password, or the entry is damaged",
        };
        say!("{files} ({why}):");
        for rel in &r.unchecked {
            say!("  {}", shown_path(&r.output.join(rel)));
        }
    }
    if r.set_aside > 0 {
        let one = r.set_aside == 1;
        let files = match one {
            true => "1 replaced file remains".to_string(),
            false => format!("{} replaced files remain", r.set_aside),
        };
        let listed = !r.changed.is_empty() || !r.unchecked.is_empty();
        let them = match (r.kept, listed, one) {
            (true, _, true) => "the file at its path is listed above",
            (true, _, false) => "the files at their paths are listed above",
            (false, false, true) => "the file extracted at its path is no longer in the archive",
            (false, false, false) => {
                "the files extracted at their paths are no longer in the archive"
            }
            (false, true, true) => {
                "the file at its path is listed above, or was extracted and is no longer in the \
                 archive"
            }
            (false, true, false) => {
                "the file at each one's path is listed above, or was extracted and is no longer \
                 in the archive"
            }
        };
        say!(
            "{files} in {}, since {them}.",
            shown_path(&hatchzip_core::replace::folder(&r.output))
        );
    }
    if !r.damaged.is_empty() {
        let one = r.damaged.len() == 1;
        let entries = match one {
            true => "1 damaged entry".to_string(),
            false => format!("{} damaged entries", r.damaged.len()),
        };
        let where_now = match (r.kept, one) {
            // A kept archive was never cut, so nothing is missing from it.
            (true, true) => "The archive was kept and still holds it as it was",
            (true, false) => "The archive was kept and still holds them as they were",
            // Restore succeeded, and this is still what it cannot give back.
            (false, true) => "It is not in the restored archive",
            (false, false) => "They are not in the restored archive",
        };
        eprintln!(
            "The extraction went past {entries} (--skip-damaged) before it was stopped. \
             {where_now}:"
        );
        list_damaged(&r.damaged);
        if let Some(list) = &r.damaged_list {
            eprintln!("This list is saved in {}.", shown_path(list));
        }
    }
    Ok(0)
}

/// `extract -`: a tar, compressed or not, read from standard input and
/// written as it arrives. Nothing is stored, journaled or resumed; a rerun
/// reads the stream again and keeps every file already there.
fn extract_stdin(command: Command) -> Result<u8> {
    let Command::Extract {
        target,
        keep,
        replace,
        verify_first,
        sha256,
        no_checksum_file: _,
        space,
        yes: _,
        nested,
        only,
        exclude,
        skip_damaged,
        salvage,
        rename_trailing,
        wait_for_space,
        writers,
        progress_json,
    } = command
    else {
        unreachable!("only extract reads an archive from standard input");
    };
    let secret = &target.secret;
    let refused = [
        (target.archives.len() > 1, "other archives"),
        (keep.keep_archive, "--keep-archive"),
        (replace.replace, "--replace"),
        (replace.keep_both, "--keep-both"),
        (verify_first, "--verify-first"),
        (sha256.is_some(), "--sha256"),
        (nested, "--nested"),
        (!only.is_empty(), "--only"),
        (!exclude.is_empty(), "--exclude"),
        (skip_damaged, "--skip-damaged"),
        (salvage, "--salvage"),
        (rename_trailing, "--rename-trailing"),
        (wait_for_space.is_some(), "--wait-for-space"),
        // Files from a pipe are written one at a time as they arrive.
        (writers.is_some(), "--writers"),
        // No space plan, no total: there is little a stream could report.
        (progress_json, "--progress-json"),
        (
            secret.password.is_some() || secret.password_file.is_some() || secret.password_stdin,
            "a password",
        ),
        (secret.saved_passwords, "--saved-passwords"),
        (secret.name_encoding.is_some(), "--name-encoding"),
        (target.parts, "--parts"),
    ];
    if let Some((_, what)) = refused.iter().find(|(on, _)| *on) {
        Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                format!(
                    "`extract -` reads one tar from standard input and cannot be combined with \
                     {what}. Save the archive to a file to use it"
                ),
            )
            .exit();
    }
    let stdin = io::stdin();
    if stdin.is_terminal() {
        bail!(
            "standard input is a terminal. Pipe an archive in, as in `curl -L URL | hatchzip \
             extract -`"
        );
    }
    let out = target.output.unwrap_or_else(|| PathBuf::from("."));
    let done = match hatchzip_core::stream::extract(stdin.lock(), &out, space.keep_free) {
        Ok(done) => done,
        Err(e) if e.is::<hatchzip_core::stream::NoSpace>() => {
            error(&e);
            return Ok(EXIT_NO_SPACE);
        }
        Err(e) => return Err(e),
    };
    say!(
        "{GOOD}Extracted {} ({}), {} and {} from a {} on standard input into {}.{GOOD:#}",
        count(done.files, "file", "files"),
        human(done.bytes),
        count(done.folders, "folder", "folders"),
        count(done.links, "link", "links"),
        done.packing.map_or("tar", |p| p.name()),
        shown_path(&done.output)
    );
    if !done.kept.is_empty() {
        say!(
            "{} already in the folder {} kept as {} and not extracted:",
            entries(done.kept.len()),
            if done.kept.len() == 1 { "was" } else { "were" },
            if done.kept.len() == 1 {
                "it was"
            } else {
                "they were"
            },
        );
        for p in done.kept.iter().take(10) {
            say!("  {}", shown_path(p));
        }
        if done.kept.len() > 10 {
            say!("  and {} more", done.kept.len() - 10);
        }
    }
    let lists = [
        (
            &done.skipped,
            format!(
                "Skipped {}, named like HatchZip's own working folders",
                entries(done.skipped.len())
            ),
        ),
        (
            &done.not_linked,
            format!(
                "Did not make {}, whose target this run did not write or changed after it was \
                 written",
                count(done.not_linked.len() as u64, "hard link", "hard links")
            ),
        ),
        (
            &done.copied,
            format!(
                "Made {} as copies of their target, checked byte for byte, because this volume \
                 could not link them",
                count(done.copied.len() as u64, "hard link", "hard links")
            ),
        ),
        (
            &done.folders_unset,
            format!(
                "Did not set the mode and time of {}, since another user can rename entries \
                 above them or they were replaced",
                count(done.folders_unset.len() as u64, "folder", "folders")
            ),
        ),
    ];
    for (paths, what) in lists {
        if paths.is_empty() {
            continue;
        }
        say!("{what}:");
        for p in paths.iter().take(10) {
            say!("  {}", shown_path(p));
        }
        if paths.len() > 10 {
            say!("  and {} more", paths.len() - 10);
        }
    }
    Ok(0)
}

/// `extract --salvage`: the complete entries of a ZIP without a sound
/// index. Status 6 when anything was lost or may be.
fn salvage_zip(archive: &Path, output: Option<&Path>, keep_free: u64) -> Result<u8> {
    let done = hatchzip_core::salvage::salvage_zip(archive, output, keep_free)?;
    say!(
        "{GOOD}Salvaged {} ({}) and {} into {}.{GOOD:#}",
        count(done.files, "file", "files"),
        human(done.bytes),
        count(done.folders, "folder", "folders"),
        shown_path(&done.output)
    );
    if done.already > 0 {
        say!(
            "{} already there from an earlier salvage, with the same size and CRC-32.",
            count(done.already, "file was", "files were")
        );
    }
    if done.links > 0 {
        say!(
            "Made {} the archive's index records.",
            count(done.links, "symbolic link", "symbolic links")
        );
    }
    if !done.lost.is_empty() {
        eprintln!(
            "{ERROR}{} could not be salvaged:{ERROR:#}",
            entries(done.lost.len())
        );
        for l in &done.lost {
            eprintln!("  {}", l.line());
        }
    }
    if !done.index_reached {
        eprintln!(
            "The archive ends at byte {} without its index (central directory), so entries \
             stored after that point are not in the file.",
            done.archive_len
        );
    }
    if let Some(list) = &done.list {
        eprintln!("This list is also in {}.", shown_path(list));
    }
    if let Some(warning) = &done.warning {
        eprintln!("warning: {warning}");
    }
    say!("The archive was not modified.");
    Ok(if done.complete() { 0 } else { EXIT_SKIPPED })
}

/// One line for each damaged entry: what was saved of it and where, and why
/// no more. Always printed, `--quiet` or not: it is what did not come out.
fn list_damaged(damaged: &[DamagedEntry]) {
    for d in damaged {
        eprintln!("  {}", d.line());
    }
}

/// The end of a run that went past damaged entries: every one of them,
/// that their archive bytes are gone unless the archive was kept, and
/// where the list was left.
fn report_damaged(done: &engine::Finished, keep: bool) {
    let damaged = &done.damaged;
    eprintln!(
        "{ERROR}{} damaged in the archive and {} not extracted whole:{ERROR:#}",
        if damaged.len() == 1 {
            "1 entry is".to_string()
        } else {
            format!("{} entries are", damaged.len())
        },
        if damaged.len() == 1 { "was" } else { "were" }
    );
    list_damaged(damaged);
    let saved = damaged.iter().filter(|d| d.saved > 0).count();
    if keep {
        eprintln!(
            "The archive was kept and still holds {} as {} {}.",
            if damaged.len() == 1 { "it" } else { "them" },
            if damaged.len() == 1 { "it" } else { "they" },
            if damaged.len() == 1 { "is" } else { "are" }
        );
    } else if damaged.len() == 1 && saved == 0 {
        eprintln!(
            "Its data was removed from the archive with the rest, and nothing of it was saved."
        );
    } else if damaged.len() == 1 {
        eprintln!(
            "Its data was removed from the archive with the rest, so the .damaged file is all \
             that is left of it."
        );
    } else if saved == 0 {
        eprintln!(
            "Their data was removed from the archive with the rest, and nothing of them was saved."
        );
    } else if saved == damaged.len() {
        eprintln!(
            "Their data was removed from the archive with the rest, so the .damaged files are \
             all that is left of them."
        );
    } else {
        eprintln!(
            "Their data was removed from the archive with the rest, so the .damaged files are \
             all that is left of them, and nothing is left of the {} with nothing saved.",
            damaged.len() - saved
        );
    }
    if let Some(list) = &done.list {
        eprintln!("This list is saved in {}.", shown_path(list));
    }
}

/// How one archive of a run ended, for the summary of several.
enum Ended {
    Extracted {
        output: PathBuf,
        /// Every file this run wrote and the person did not keep, as absolute
        /// paths: what `--nested` may pick archives from.
        written: Vec<PathBuf>,
        /// The extraction went past damaged entries (`--skip-damaged`), so
        /// it is complete without being everything the archive listed.
        damaged: bool,
        /// Bytes of archive the run freed: its size, unless it was kept.
        freed: u64,
    },
    /// Stopped with the given status; `saved` if a journal holds progress.
    Stopped { code: u8, saved: bool },
    /// Stopped for want of disk space, with progress saved, and
    /// [`extract_waiting`] may wait for it. `more` is how much is missing, if
    /// known, and `snapshot` says that it may come back by itself, as
    /// [`engine::snapshot_may_free`] does. Only [`extract_waiting`] sees
    /// this: it turns it into `Stopped` when it does not wait.
    Full {
        code: u8,
        more: Option<u64>,
        snapshot: bool,
        output: PathBuf,
    },
}

/// [`extract`], and with `--wait-for-space` a loop around it: when it stops
/// for want of space, wait until that much is free (Ctrl+C or the time limit
/// end it, with the progress saved, as if the option was not given) and run
/// it again, which resumes from the journal as running the command would.
/// Without the option it waits only for space a snapshot held, and not long:
/// the system gives that back by itself, some seconds after the snapshot is
/// gone, and by then the next attempt no longer sees one.
fn extract_waiting(
    archive: &Path,
    output: Option<PathBuf>,
    secret: Secret,
    opts: &Options,
) -> Result<Ended> {
    let mut held = false;
    loop {
        let (code, more, out) = match extract(archive, output.clone(), secret.clone(), opts)? {
            Ended::Full {
                code,
                more,
                snapshot,
                output,
            } => {
                held |= snapshot;
                (code, more, output)
            }
            ended => return Ok(ended),
        };
        let stopped = Ended::Stopped { code, saved: true };
        let asked = opts.wait_for_space;
        let Some(limit) = asked.or_else(|| held.then(session::snapshot_wait)) else {
            return Ok(stopped);
        };
        if asked.is_none() {
            eprintln!(
                "A snapshot held the archive's data. macOS normally deletes it by itself, and the \
                 space can take some seconds to come back."
            );
        }
        // Announced once the wait has read the free space it counts from,
        // so space freed on seeing this line counts as freed.
        let mut said = false;
        let mut announce = |_| {
            if std::mem::replace(&mut said, true) {
                return;
            }
            events::waiting_for_space(more, limit);
            match more {
                Some(more) => eprintln!(
                    "Waiting for {} more free space on the destination (Ctrl+C to stop; the run \
                     can be resumed). Giving up in {}.",
                    human(more),
                    wait_time(limit)
                ),
                None => eprintln!(
                    "Waiting for more free space on the destination (Ctrl+C to stop; the run can \
                     be resumed). Giving up in {}.",
                    wait_time(limit)
                ),
            }
        };
        let stop = || STOP.load(Ordering::Relaxed);
        // The limit is for this wait, not for the run: a long extraction
        // before the disk filled must not use it up.
        match session::wait_for_space(&out, more, Some(limit), &stop, &mut announce)? {
            Waited::Freed => {}
            Waited::Stopped => {
                // The shortfall that started the wait is not why it ends.
                events::clear_error();
                if !opts.several {
                    say!("Extraction paused. Run the same command to resume.");
                }
                return Ok(Ended::Stopped {
                    code: EXIT_PAUSED,
                    saved: true,
                });
            }
            Waited::GaveUp => {
                eprintln!(
                    "Gave up waiting for space. Progress is saved. Run the same command to resume."
                );
                // A wait nobody asked for leaves the reason of the stop.
                if asked.is_some() {
                    events::note_error("gave up waiting for free space".into());
                }
                return Ok(stopped);
            }
        }
        say!("Enough space is free again. Resuming.");
        // What stopped the last attempt is no longer how the archive ends.
        events::clear_error();
    }
}

fn wait_time(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=119 => format!("{s} s"),
        120..=7199 => format!("{} min", s / 60),
        _ => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

#[derive(Clone, Default)]
struct Options {
    watch: Option<Arc<hatchzip_core::archive::storage::Watch>>,
    keep: bool,
    /// The archive is kept because of `--only` or `--exclude`, not
    /// `--keep-archive`.
    implied_keep: bool,
    /// Only these entries, and the folders among them, are extracted.
    only: Option<Vec<PathBuf>>,
    /// Entries left out; with wildcards in `only`, they are matched by
    /// [`select`] first.
    exclude: Vec<PathBuf>,
    replace: bool,
    skip_existing: bool,
    /// Existing files stay, and the archive's copies go beside them.
    keep_both: bool,
    verify_first: bool,
    /// The SHA-256 the archive has to have before anything is modified.
    sha256: Option<Sha256Sum>,
    /// Checksum files next to the archive are not looked for.
    no_checksum_file: bool,
    keep_free: u64,
    yes: bool,
    /// Several archives: the summary says how to continue, not each one.
    several: bool,
    merge_tail: bool,
    /// After extracting, find the archives inside and extract them too.
    nested: bool,
    /// Save what decodes of a damaged entry as `NAME.damaged` and go on.
    skip_damaged: bool,
    /// Replace trailing spaces and dots in entry and folder names with `_`.
    rename_trailing: bool,
    /// Wait this long for space when the disk fills during a run.
    wait_for_space: Option<Duration>,
    /// With `--parts`, the parts given besides the first one.
    parts: Vec<PathBuf>,
    /// Threads that write the large files of a unit decoded on one.
    writers: Writers,
    /// The extraction is the first half of this conversion.
    converting: Option<Arc<convert::Converting>>,
}

fn extract_all(target: Target, mut opts: Options) -> Result<u8> {
    let archives = distinct(&target.archives)?;
    opts.several = archives.len() > 1;
    if opts.several && opts.only.is_some() {
        bail!("--only selects entries of one archive; give a single archive with it");
    }
    if opts.several && !opts.exclude.is_empty() {
        bail!("--exclude selects entries of one archive; give a single archive with it");
    }
    if opts.several && opts.sha256.is_some() {
        bail!("--sha256 is the hash of one archive; give a single archive with it");
    }
    // A mistyped name is cheap to catch before the first archive is
    // removed, rather than halfway through.
    if opts.several {
        for a in &archives {
            // A run that ended just before its cleanup has a journal left.
            let (primary, paths) = locate(a)?;
            if !primary.exists() && !paths.exists() {
                bail!("{} does not exist. No archive was extracted", shown_path(a));
            }
        }
    }
    // The switch is easy to leave set in a profile, so every run says so.
    if std::env::var_os("HATCHZIP_NO_READ_BACK").is_some_and(|v| v == "1") {
        eprintln!(
            "warning: HATCHZIP_NO_READ_BACK=1 is set, so files are not read back before \
             the archive is cut"
        );
    }
    // Installed once: a second handler can't be set in the same process.
    ctrlc::set_handler(|| {
        if STOP.swap(true, Ordering::Relaxed) {
            events::exit_now(EXIT_PAUSED);
            std::process::exit(EXIT_PAUSED.into());
        }
        eprintln!(
            "\nPausing after the current batch. Partly written files are redone on resume. \
             Press Ctrl+C again to exit immediately."
        );
    })
    .context("installing Ctrl+C handler")?;

    let merge_output = target
        .output
        .as_ref()
        .filter(|_| {
            !opts.replace
                && !opts.skip_existing
                && !opts.skip_damaged
                && opts.only.is_none()
                && opts.exclude.is_empty()
        })
        .cloned()
        .map(session::Output::Named);
    if let Some(output) = &merge_output {
        opts.merge_tail = session::prepare_merge_set(&archives, output)?;
    }
    let mut done = 0;
    let mut freed = 0;
    // Completed, but not with everything: the status says so at the end.
    let mut any_damaged = false;
    let mut outputs: Vec<PathBuf> = Vec::new();
    let mut nested_candidates: Vec<PathBuf> = Vec::new();
    for (i, archive) in archives.iter().enumerate() {
        // A large preceding archive may have taken hours to extract.
        if i > 0
            && let Some(output) = &merge_output
        {
            session::prepare_merge_set(std::slice::from_ref(archive), output)?;
        }
        if opts.several {
            if i > 0 {
                say!();
            }
            say!(
                "{BOLD}Archive {} of {}:{BOLD:#} {}",
                i + 1,
                archives.len(),
                shown_path(archive)
            );
        }
        let ended =
            match extract_waiting(archive, target.output.clone(), target.secret.clone(), &opts) {
                Ok(e) => e,
                Err(e) => Ended::Stopped {
                    code: fail(&e),
                    saved: locate(archive).is_ok_and(|(_, p)| p.exists()),
                },
            };
        match ended {
            Ended::Extracted {
                output,
                written,
                damaged,
                freed: f,
            } => {
                if cfg!(debug_assertions)
                    && std::env::var("HATCHZIP_CRASH_AT").as_deref() == Ok("between-archives")
                    && opts.several
                {
                    std::process::abort();
                }
                done += 1;
                freed += f;
                any_damaged |= damaged;
                if !outputs.contains(&output) {
                    outputs.push(output);
                }
                nested_candidates.extend(written);
            }
            Ended::Stopped { code, saved } => {
                events::stopped(code, saved);
                if opts.several {
                    summary(&archives, done, code, saved);
                }
                return Ok(code);
            }
            Ended::Full { .. } => unreachable!("extract_waiting turns a full stop into Stopped"),
        }
    }
    if opts.nested {
        let parents: Vec<PathBuf> = archives
            .iter()
            .filter_map(|a| locate(a).ok().map(|(p, _)| p))
            .collect();
        let written: std::collections::HashSet<PathBuf> =
            nested_candidates.iter().cloned().collect();
        let mut nested: Vec<PathBuf> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for path in nested_candidates {
            // Extracting a set in place removes every volume, so each one
            // must be a file this run wrote, never one the person had.
            let Some(primary) = hatchzip_core::session::nested_offer(&path, &written) else {
                continue;
            };
            // A split set counts once, by its first volume, and the parent
            // archives are never nested.
            if parents.contains(&primary) || !seen.insert(primary.clone()) {
                continue;
            }
            nested.push(primary);
        }
        if nested.is_empty() {
            say!("No archives among the extracted files.");
        } else {
            say!();
            say!("{BOLD}Archives inside:{BOLD:#}");
            for path in &nested {
                say!("  {}", shown_path(path));
            }
            if !opts.yes && !opts.keep {
                confirm_nested(nested.len())?;
            }
            let mut nested_opts = opts.clone();
            // Keeping the person's files, or keeping both, applies to the
            // nested archives too: either leaves every existing file as it
            // was, and a nested run's own check keeps them out of --nested.
            // Replacing is not carried, since it would overwrite files that
            // the parent run just wrote.
            nested_opts.replace = false;
            // The parts given were the parent's, never a nested archive's.
            nested_opts.parts.clear();
            // One summary for the phase, not one per archive.
            nested_opts.several = true;
            // The list above was the confirmation; each one is not asked
            // again.
            nested_opts.yes = true;
            // Going past damage was asked for the archives named, which the
            // person could look at beforehand. One found inside stops at
            // damage, and can be extracted on its own with the flag.
            nested_opts.skip_damaged = false;
            // The hash was of the archive given.
            nested_opts.sha256 = None;
            let mut nested_done = 0;
            for (i, archive) in nested.iter().enumerate() {
                say!();
                if nested.len() == 1 {
                    say!("{BOLD}Nested archive:{BOLD:#} {}", shown_path(archive));
                } else {
                    say!(
                        "{BOLD}Nested archive {} of {}:{BOLD:#} {}",
                        i + 1,
                        nested.len(),
                        shown_path(archive)
                    );
                }
                // A DMG cannot be extracted in place, so one found inside is
                // kept. Refusing it would stop the run here, with the parent
                // already gone and any archive after it not extracted.
                let mut nested_opts = nested_opts.clone();
                if !nested_opts.keep && nested_kind(archive) == Some("dmg") {
                    say!("A DMG can only be extracted with the image kept, so this one is kept.");
                    nested_opts.keep = true;
                }
                let ended =
                    match extract_waiting(archive, None, target.secret.clone(), &nested_opts) {
                        Ok(e) => e,
                        Err(e) => Ended::Stopped {
                            code: fail(&e),
                            saved: locate(archive).is_ok_and(|(_, p)| p.exists()),
                        },
                    };
                match ended {
                    Ended::Extracted { freed: f, .. } => {
                        nested_done += 1;
                        freed += f;
                    }
                    Ended::Stopped { code, saved } => {
                        events::stopped(code, saved);
                        nested_summary(&nested, nested_done, code, saved);
                        return Ok(code);
                    }
                    Ended::Full { .. } => {
                        unreachable!("extract_waiting turns a full stop into Stopped")
                    }
                }
            }
            say!();
            if nested.len() == 1 {
                say!("{GOOD}The nested archive was extracted.{GOOD:#}");
            } else {
                say!(
                    "{GOOD}All {} nested archives extracted.{GOOD:#}",
                    nested.len()
                );
            }
        }
    }
    if opts.several {
        say!();
        if any_damaged {
            say!(
                "All {} archives extracted, with the damaged entries listed above.",
                archives.len()
            );
        } else {
            say!("{GOOD}All {} archives extracted.{GOOD:#}", archives.len());
        }
    }
    thank(freed);
    Ok(if any_damaged { EXIT_SKIPPED } else { 0 })
}

/// One line on standard error after a run that freed a lot of space, at most
/// once every 30 days (shared with the app). Only for a person at a terminal:
/// never with `--quiet`, in CI, with `HATCHZIP_NO_SUPPORT=1`, or when
/// standard error goes to a file or a pipe, so scripts never see it.
fn thank(freed: u64) {
    if !for_a_person() || env_on("HATCHZIP_NO_SUPPORT") || !hatchzip_core::support::claim(freed) {
        return;
    }
    let language = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()))
        .unwrap_or_default();
    eprintln!(
        "{DIM}HatchZip saved you {}. Support it: {}{DIM:#}",
        human(freed),
        hatchzip_core::support::page(&language, "cli")
    );
}

fn env_on(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty() && v != "0")
}

/// A person reads standard error: not `--quiet`, not CI, and not a file or
/// a pipe, so scripts never see what is said only to people.
fn for_a_person() -> bool {
    // Debug builds let the tests stand in for a terminal; release builds
    // always ask the real one.
    let terminal = io::stderr().is_terminal()
        || (cfg!(debug_assertions) && env_on("HATCHZIP_TEST_STDERR_IS_TERMINAL"));
    !QUIET.load(Ordering::Relaxed) && terminal && !env_on("CI")
}

/// Before the first extraction that removes its archive, two lines on what
/// happens if the computer stops halfway, once ever (a record in the state
/// folder, written once the run has started), and only for a person at a
/// terminal, as [`thank`]. Says whether it printed it.
fn safety_note() -> bool {
    if !for_a_person() || !hatchzip_core::support::safety_note_due() {
        return false;
    }
    eprintln!(
        "{DIM}Archive data is deleted only after what was extracted from it is on disk and read \
         back. If the computer crashes or loses power, run the same command again to \
         continue.{DIM:#}"
    );
    eprintln!(
        "{DIM}To stop for good, `hatchzip restore` on the same archive turns what is left back \
         into a normal archive in most cases. When it can't, partway through a compressed tar, \
         a 7z solid block or a large file, it says so before changing anything, and the \
         extraction has to be finished. Shown once: https://hatchzip.dev/#crash{DIM:#}"
    );
    true
}

/// What the nested phase did when one archive stopped it. The command that
/// started the phase cannot be rerun to continue, since the parent archive is
/// gone, so this names the archive to run instead.
fn nested_summary(archives: &[PathBuf], done: usize, code: u8, saved: bool) {
    let stopped = if code == EXIT_PAUSED {
        "paused"
    } else {
        "not extracted"
    };
    tell!();
    tell!(
        "{ERROR}Stopped at nested archive {} of {}.{ERROR:#}",
        done + 1,
        archives.len()
    );
    for (i, a) in archives.iter().enumerate() {
        let state = match i.cmp(&done) {
            std::cmp::Ordering::Less => "extracted",
            std::cmp::Ordering::Equal if saved => &format!("{stopped}, progress saved"),
            std::cmp::Ordering::Equal => stopped,
            std::cmp::Ordering::Greater => "not started",
        };
        tell!("  {}  {DIM}({state}){DIM:#}", shown_path(a));
    }
    tell!(
        "To continue, run `hatchzip extract <archive>` on each one that is not extracted. An \
         archive with saved progress resumes where it stopped."
    );
}

/// The phase extracts and removes the archives by default, so it asks once
/// for all of them.
fn confirm_nested(count: usize) -> Result<()> {
    if !io::stdin().is_terminal() {
        bail!(
            "HatchZip removes each nested archive during extraction; pass --yes to confirm, \
             or --keep-archive to keep them"
        );
    }
    let what = if count == 1 {
        "the archive inside".to_string()
    } else {
        format!("{count} archives inside")
    };
    print!("\nExtract {what} and remove them during extraction? [y/N] ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        bail!("extraction cancelled. Nothing was modified");
    }
    Ok(())
}

/// What a run of several archives did, after `archives[done]` stopped it.
/// Shown even under `--quiet`, since it is the answer to what happened.
fn summary(archives: &[PathBuf], done: usize, code: u8, saved: bool) {
    let stopped = if code == EXIT_PAUSED {
        "paused"
    } else {
        "not extracted"
    };
    tell!();
    tell!(
        "{ERROR}Stopped at archive {} of {}.{ERROR:#}",
        done + 1,
        archives.len()
    );
    for (i, a) in archives.iter().enumerate() {
        let state = match i.cmp(&done) {
            std::cmp::Ordering::Less => "extracted",
            std::cmp::Ordering::Equal if saved => &format!("{stopped}, progress saved"),
            std::cmp::Ordering::Equal => stopped,
            std::cmp::Ordering::Greater => "not started",
        };
        tell!("  {}  {DIM}({state}){DIM:#}", shown_path(a));
    }
    tell!(
        "To continue, run extract again with the archives that are not extracted. An archive \
         with saved progress resumes where it stopped."
    );
}

/// The paths to hand to `Job::select`. Wildcards and --exclude are matched
/// against the entries the archive lists, read once without writing
/// anything, so the journal records plain paths as it always has. A resume
/// keeps the selection it recorded; patterns given again are only checked
/// against it.
fn chosen(
    archive: &Path,
    output: Option<&PathBuf>,
    secret: &Secret,
    volumes: session::Volumes,
    opts: &Options,
) -> Result<Option<Vec<PathBuf>>> {
    let given = opts.only.as_deref().unwrap_or_default();
    if opts.exclude.is_empty() && !select::has_wildcard(given) {
        return Ok(opts.only.clone());
    }
    let patterns = |given: &[PathBuf]| -> Result<Vec<select::Pattern>> {
        given.iter().map(|g| select::Pattern::new(g)).collect()
    };
    let (only, exclude) = (patterns(given)?, patterns(&opts.exclude)?);
    match open(
        archive,
        output.cloned(),
        None,
        Access::Read,
        secret.clone(),
        opts.rename_trailing,
        volumes,
    )?
    .0
    {
        State::Fresh(job, _) => {
            let name = session::display_name(&job);
            let (paths, unused) = select::expand(&job, &name, &only, &exclude)?;
            for given in unused {
                say!("'{given}' excludes nothing in {name}.");
            }
            Ok(Some(paths))
        }
        State::Resume(job, journal) => {
            select::check_resume(&job, &journal, &only, &exclude)?;
            Ok(None)
        }
        // Every entry is out; what is left needs no selection.
        State::Orphan(_) => Ok(None),
    }
}

fn extract(
    archive: &Path,
    output: Option<PathBuf>,
    secret: Secret,
    opts: &Options,
) -> Result<Ended> {
    events::archive(archive);
    let merge = (opts.several || opts.merge_tail)
        && output.is_some()
        && !opts.replace
        && !opts.skip_existing
        && !opts.skip_damaged;
    let keep_free = opts.keep_free;
    let no_space = Ok(Ended::Stopped {
        code: EXIT_NO_SPACE,
        saved: false,
    });
    // Refused before the writable open, which would finish a truncation
    // the last run left pending.
    if opts.keep {
        let (_, paths) = locate(archive)?;
        if paths.exists() {
            let journal = Journal::load(&paths)?.0;
            // --only keeps the archive without --keep-archive being typed,
            // so the advice is about --only.
            if opts.implied_keep && !journal.keep {
                bail!(
                    "this archive is partially extracted in place with every entry, and --only \
                     and --exclude need the archive kept. Resume without --only or --exclude, \
                     or run restore first. Nothing was modified"
                );
            }
            session::keeps_archive(&journal, true)?;
        }
    }
    let volumes = session::Volumes {
        given: &opts.parts,
        keep: opts.keep,
    };
    let only = chosen(archive, output.as_ref(), &secret, volumes, opts)?;
    let (state, paths) = open_guarded(
        archive,
        output,
        only.as_deref(),
        Access::Write,
        secret,
        opts.rename_trailing,
        volumes,
        opts.watch.clone(),
    )?;
    let mut kept = std::collections::HashSet::new();
    // With --verify-first the bar fills twice, so each pass is named and
    // the second doesn't read as a restart (issue #154).
    let mut checked_first = false;
    // Whether only a snapshot shares the archive's data as the run starts.
    let snapshot_only;
    let (job, journal) = match state {
        State::Orphan(mut journal) => {
            skip_sha256_note(opts, None);
            let done = engine::finish_orphaned(&mut journal, &paths)?;
            if let Some(warning) = &done.warning {
                eprintln!("warning: {warning}");
                events::warning(warning);
            }
            if journal.only.is_some() {
                say!("This extraction was started with --only; the archive is kept.");
            } else if journal.keep {
                say!("This extraction was started with --keep-archive; the archive is kept.");
            }
            if journal.rename_trailing && !opts.rename_trailing {
                say!("This extraction was started with --rename-trailing; renamed paths are kept.");
            }
            if done.damaged.is_empty() {
                say!(
                    "{GOOD}Extraction complete.{GOOD:#} Files are in {}.",
                    shown_path(&journal.output)
                );
            } else {
                report_damaged(&done, journal.keep);
                say!(
                    "Extraction complete except for the damaged entries. Files are in {}.",
                    shown_path(&journal.output)
                );
            }
            report_beside(&done.beside, &journal.output);
            report_renamed_symlinks(&done.renamed_symlinks, &journal.output);
            report_volumes_left(&done.volumes_left);
            events::done(&journal.output, journal.keep, done.damaged.len());
            return Ok(Ended::Extracted {
                output: journal.output,
                written: Vec::new(),
                damaged: !done.damaged.is_empty(),
                freed: 0,
            });
        }
        State::Resume(mut job, mut journal) => {
            skip_sha256_note(opts, Some(&job.storage));
            // As on a fresh run: the files the person kept are put back at
            // these paths, so --nested must not take them for extracted ones.
            if let Some(r) = &journal.replace {
                kept.extend(r.keep.iter().chain(&r.both).cloned());
            }
            let keep = session::keeps_archive(&journal, opts.keep)?;
            if journal.only.is_some() && opts.only.is_none() {
                say!(
                    "This extraction was started with --only; only the selected entries are \
                     extracted, and the archive is kept."
                );
            } else if keep && !opts.keep {
                say!("This extraction was started with --keep-archive; the archive is kept.");
            }
            if journal.rename_trailing && !opts.rename_trailing {
                say!("This extraction was started with --rename-trailing; renamed paths are kept.");
            }
            // Planned with room in the journal for damaged entries.
            if opts.skip_damaged {
                job.plan_skipping_damaged();
            }
            let plan = report_short(&job, &journal.output, Some(&journal), keep_free, keep)?;
            if !plan.fits {
                return Ok(Ended::Full {
                    code: EXIT_NO_SPACE,
                    more: Some(plan.more),
                    snapshot: plan.snapshot_only,
                    output: journal.output,
                });
            }
            snapshot_only = plan.snapshot_only;
            if opts.skip_damaged {
                // Asked about once for an extraction, before this run
                // deletes or writes anything.
                if !journal.skip_damaged {
                    session::check_skip_damaged(&job, &journal.output, journal.replace.is_some())?;
                    if !opts.yes && !keep {
                        confirm_skip_damaged(job.has_solid_units())?;
                    }
                }
                session::skip_damaged(&mut job, &mut journal, &paths)?;
            } else if journal.skip_damaged {
                let so_far = match journal.damaged.len() {
                    0 => "was allowed to go past damaged entries and has met none so far".into(),
                    1 => "went past 1 damaged entry".to_string(),
                    n => format!("went past {n} damaged entries"),
                };
                say!(
                    "An earlier run of this extraction {so_far} (--skip-damaged). This run stops \
                     at one unless --skip-damaged is given again."
                );
            }
            if let Err(e) = session::clear_uncommitted(&job, &journal.output, Some(&STOP)) {
                if STOP.load(Ordering::Relaxed) {
                    if !opts.several {
                        say!("Extraction paused. Run the same command to resume.");
                    }
                    return Ok(Ended::Stopped {
                        code: EXIT_PAUSED,
                        saved: true,
                    });
                }
                return Err(e);
            }
            (job, journal)
        }
        State::Fresh(mut job, out) => {
            if let Some(c) = &opts.converting {
                c.planned.check(&job)?;
            }
            if opts.implied_keep {
                say!(
                    "Only the selected entries are extracted, so the archive is kept ({} implies \
                     --keep-archive).",
                    if opts.only.is_some() {
                        "--only"
                    } else {
                        "--exclude"
                    }
                );
            }
            let found = session::existing(&job, &out)?;
            // The files at these paths are the person's, not the archive's,
            // so --nested must not take them for extracted archives.
            if merge || opts.skip_existing || opts.keep_both {
                kept.extend(found.iter().cloned());
            }
            if !found.is_empty() && !opts.replace && !opts.skip_existing && !opts.keep_both {
                // Replacing output cannot make an unsafe archive removable.
                in_place_possible(job.in_place_refusal().as_deref(), opts.keep)?;
                if !merge {
                    return Err(refuse_existing(&out, &found, false));
                }
                let different = session::differing(&job, &out, &found)?;
                if !different.is_empty() {
                    return Err(refuse_existing(&out, &different, true));
                }
            }
            if opts.skip_damaged {
                session::check_skip_damaged(&job, &out, !found.is_empty())?;
                job.plan_skipping_damaged();
            }
            if merge {
                job.plan_merge();
            }
            let plan = report_short(&job, &out, None, keep_free, opts.keep)?;
            if !plan.fits {
                return no_space;
            }
            snapshot_only = plan.snapshot_only;
            if !found.is_empty() && opts.skip_existing {
                say!(
                    "  {DIM}note: {} will be kept instead of the archive's copies{DIM:#}",
                    existing_files(found.len())
                );
            } else if !found.is_empty() && merge {
                say!("  Matching files are kept once. Different copies are kept side by side.");
            } else if !found.is_empty() && opts.keep_both {
                say!("  {DIM}note: {}{DIM:#}", keeping_both(found.len()));
            } else if !found.is_empty() {
                say!(
                    "  {DIM}note: {} will be replaced, and deleted when the extraction completes{DIM:#}",
                    existing_files(found.len())
                );
            }
            // A hash that was typed wins over a file that happens to be
            // there. Either can only stop the run here.
            let hashed = if let Some(expected) = &opts.sha256 {
                events::checking("sha256");
                Some(
                    check_sha256(&job.storage, expected)
                        .map(|()| (Some("SHA-256"), format!("the archive is {expected}."))),
                )
            } else if opts.no_checksum_file {
                None
            } else {
                let file = session::find_checksum_file(&job.storage);
                // A file named like a checksum file that can't be read, or
                // holds nothing readable (Get-FileHash's table, certutil's
                // spaced hex), would otherwise pass for one that was checked.
                if file.is_none()
                    && let Some(unread) = ChecksumFile::unread(&job.storage)
                {
                    let name = unread.path().file_name().unwrap_or_default();
                    let name = name.to_string_lossy();
                    match &unread {
                        Unread::NoLine(_) => say!(
                            "  {DIM}note: {name} was not read: no line in a format HatchZip \
                             reads{DIM:#}"
                        ),
                        Unread::Failed(_, e) => {
                            say!("  {DIM}note: {name} could not be read: {e}{DIM:#}")
                        }
                    }
                }
                file.map(|file| {
                    events::checking("checksum_file");
                    check_checksum_file(&job.storage, &file)
                })
            };
            match hashed {
                Some(Ok((algorithm, what))) => {
                    let algorithm = algorithm.unwrap_or("Checksum");
                    say!("{GOOD}{algorithm} matches:{GOOD:#} {what}");
                }
                Some(Err(e)) => {
                    error(&e);
                    return Ok(Ended::Stopped {
                        code: if STOP.load(Ordering::Relaxed) {
                            EXIT_PAUSED
                        } else {
                            EXIT_DAMAGED
                        },
                        saved: false,
                    });
                }
                None => {}
            }
            if opts.verify_first {
                events::checking("verify");
                if let Err(e) = verify(&job, opts.skip_damaged, "Step 1/2 checking") {
                    error(&e);
                    parts_to_get_again(&e);
                    return Ok(Ended::Stopped {
                        code: EXIT_DAMAGED,
                        saved: false,
                    });
                }
                say!("{GOOD}Archive checked.{GOOD:#} Nothing was changed. Step 2 extracts it.");
                checked_first = true;
            }
            if session::finds_sfv(&job.storage) {
                events::checking("sfv");
            }
            match check_sfv(&job.storage) {
                Ok(Some(sfv)) => {
                    let name = sfv.file_name().unwrap_or_default().to_string_lossy();
                    say!("{GOOD}Checksums match:{GOOD:#} volumes verified against {name}.");
                }
                Ok(None) => {}
                Err(e) => {
                    error(&e);
                    return Ok(Ended::Stopped {
                        code: if STOP.load(Ordering::Relaxed) {
                            EXIT_PAUSED
                        } else {
                            EXIT_DAMAGED
                        },
                        saved: false,
                    });
                }
            }
            let noted = !opts.keep && safety_note();
            // Nothing is removed when the archive is kept, so there is
            // nothing to confirm.
            if !opts.yes && !opts.keep {
                let skips = opts.skip_damaged.then(|| job.has_solid_units());
                confirm(&display_name(&job), &out, skips)?;
            }
            let (keep, both) = if opts.skip_existing {
                (found, Vec::new())
            } else if merge || opts.keep_both {
                (Vec::new(), found)
            } else {
                (Vec::new(), Vec::new())
            };
            let choices = hatchzip_core::replace::Choices { keep, both };
            let replace =
                (opts.replace || opts.skip_existing || opts.keep_both).then_some(&choices);
            let mut journal = if merge {
                session::begin_merge(&job, &paths, out, opts.keep, choices.both)?
            } else {
                session::begin(&job, &paths, out, opts.keep, replace)?
            };
            if noted {
                hatchzip_core::support::safety_note_seen();
            }
            if opts.skip_damaged
                && let Err(e) = session::skip_damaged(&mut job, &mut journal, &paths)
            {
                // Checked above already, so only something that changed in
                // the output folder since can refuse it here. Nothing was
                // extracted or cut yet, and the progress files just written
                // go again, so that the archive is as fresh as it was.
                paths.remove()?;
                return Err(e);
            }
            (job, journal)
        }
    };

    let keep = journal.keep;
    // What the run frees by the end, for the thank-you line. A kept
    // archive frees nothing.
    let freed = if keep { 0 } else { job.storage.original_len() };
    let bar = styled_bar(
        journal.total_size,
        if checked_first {
            "Step 2/2 extracting"
        } else {
            "Extracting"
        },
        "{prefix} [{bar:24}] {binary_bytes}/{binary_total_bytes}  {binary_bytes_per_sec}\n{msg}",
    );
    bar.set_position(journal.total_size.saturating_sub(job.remaining_size()));

    let output = journal.output.clone();
    let count = job.item_count();
    // What to say if the run stops at a damaged entry: whether going past
    // it is possible at all, and whether this run was already allowed to.
    let can_skip =
        !job.skips_damaged() && job.skip_refusal().is_none() && journal.replace.is_none();
    let solid = job.has_solid_units();
    // Every file this run may write, before the job moves into the run. Only
    // these are candidates for --nested: a folder scan would find archives
    // the person already had there.
    let candidates: Vec<PathBuf> = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .filter(|i| i.kind == hatchzip_core::archive::Kind::File)
        .map(|i| i.path.clone())
        .collect();
    let b1 = bar.clone();
    let ticker = Arc::new(events::Ticker::new(
        journal.total_size,
        journal.total_size.saturating_sub(job.remaining_size()),
        job.storage.original_len(),
        journal.committed_len,
        keep,
    ));
    let (t1, t2) = (ticker.clone(), ticker.clone());
    let mut job = job;
    job.monitor(ticker.activity.clone());
    job.set_writers(opts.writers);
    if opts.converting.is_some() {
        // The conversion gives it to the ZIP instead.
        job.without_download_mark();
    }
    let run = Run {
        job,
        journal,
        paths,
        stop: &STOP,
        progress: Progress {
            on_bytes: Box::new(move |n| {
                b1.inc(n);
                t1.bytes(n);
            }),
            on_commit: Box::new(move |len| {
                t2.commit(len);
            }),
        },
        keep_free,
    };
    let outcome = ticker.follow(&bar, || run.execute());
    bar.finish_and_clear();

    match outcome {
        Ok(Outcome::Finished(done)) => {
            ticker.finish();
            if let Some(warning) = &done.warning {
                eprintln!("warning: {warning}");
                events::warning(warning);
            }
            let archive = if keep {
                " The archive was kept."
            } else if !done.volumes_left.is_empty() {
                ""
            } else {
                " The archive was removed."
            };
            if done.damaged.is_empty() {
                say!(
                    "{GOOD}Extraction complete:{GOOD:#} {} in {}.{archive}",
                    entries(count),
                    shown_path(&output)
                );
            } else {
                report_damaged(&done, keep);
                say!(
                    "Extraction complete except for the damaged entries: the others are in {}.{archive}",
                    shown_path(&output)
                );
            }
            report_beside(&done.beside, &output);
            report_renamed_symlinks(&done.renamed_symlinks, &output);
            report_volumes_left(&done.volumes_left);
            events::done(&output, keep, done.damaged.len());
            // The archive's copies renamed beside the person's files were
            // written by this run under names the archive doesn't list.
            let written = candidates
                .into_iter()
                .filter(|p| !kept.contains(p))
                .chain(done.beside.iter().map(|b| b.beside.clone()))
                .filter_map(|p| std::path::absolute(output.join(p)).ok())
                .collect();
            Ok(Ended::Extracted {
                output,
                written,
                damaged: !done.damaged.is_empty(),
                freed,
            })
        }
        Ok(Outcome::Paused) => {
            if !opts.several {
                say!("Extraction paused. Run the same command to resume.");
            }
            Ok(Ended::Stopped {
                code: EXIT_PAUSED,
                saved: true,
            })
        }
        Err(e) => {
            // Where the damage is gets a line of its own, after the error.
            let (message, parts) = engine::damage_message(&e);
            eprintln!("{ERROR}error:{ERROR:#} {message}");
            events::note_error(message.clone());
            if let Some(parts) = &parts {
                damaged_part_kept(parts, keep);
            }
            if engine::is_damage(&e) && can_skip {
                // With part of the entry extracted and its archive data
                // released, there is a resume point, and no way back.
                let partly = locate(archive)
                    .and_then(|(_, paths)| Journal::load(&paths))
                    .is_ok_and(|(journal, _)| journal.resume.is_some());
                match &opts.converting {
                    Some(c) => convert::damaged_advice(archive, &c.zip, &output, partly),
                    None => damaged_advice(archive, &output, keep, partly, solid),
                }
            } else if !opts.several {
                eprintln!("Progress is saved. Run the same command to resume.");
            }
            // A file whose password differs from the one proven at the
            // start, possible in RAR 4, is still a password problem.
            let wrong = e.chain().any(|c| c.is::<WrongPassword>());
            if let Some(more) = engine::no_room(&e) {
                return Ok(Ended::Full {
                    code: EXIT_FAILURE,
                    more,
                    snapshot: engine::snapshot_may_free(&e, snapshot_only),
                    output,
                });
            }
            Ok(Ended::Stopped {
                code: if wrong {
                    EXIT_PASSWORD
                } else if e.is::<Damaged>() {
                    EXIT_DAMAGED
                } else {
                    EXIT_FAILURE
                },
                saved: true,
            })
        }
    }
}

/// Reads every entry before anything is changed. With `skip_damaged`,
/// damage the run is going to go past is listed instead of refused, so the
/// person sees it before confirming; anything the run would stop at is still
/// an error here.
fn verify(job: &Job, skip_damaged: bool, prefix: &'static str) -> Result<()> {
    let bar = progress_bar(job.remaining_size(), prefix);
    let b = bar.clone();
    let result = if skip_damaged {
        job.verify_skipping(&move |n| b.inc(n))
    } else {
        job.verify(&move |n| b.inc(n)).map(|()| Vec::new())
    };
    bar.finish_and_clear();
    let damaged = result.context("the archive is damaged; no files were extracted")?;
    if !damaged.is_empty() {
        eprintln!(
            "{ERROR}Damage found before extracting:{ERROR:#} {} {}. With --skip-damaged, what \
             decodes of each is saved as NAME.damaged, and in a solid block the entries after \
             one that cannot be decoded are lost with nothing saved:",
            damaged.len(),
            if damaged.len() == 1 {
                "entry does not verify"
            } else {
                "entries do not verify"
            }
        );
        for d in damaged.iter().take(50) {
            eprintln!("  {d}");
        }
        if damaged.len() > 50 {
            eprintln!("  and {} more", damaged.len() - 50);
        }
    }
    Ok(())
}

/// After a check that touched nothing found damage in a split set: the
/// parts to download again, which is all it takes where the damage is
/// pinned to them.
fn parts_to_get_again(e: &anyhow::Error) {
    let Some(found) = e.chain().find_map(|c| c.downcast_ref::<DamageFound>()) else {
        return;
    };
    let located = &found.parts;
    if located.iter().any(DamagedParts::whole_set) {
        eprintln!(
            "The damaged data could be in any part of the set. Download the whole set again. \
             Nothing was modified."
        );
    } else if !located.is_empty() {
        let named: Vec<String> = located
            .iter()
            .map(|p| match p.names.as_slice() {
                [one] => one.clone(),
                [first, .., last] => format!("one of {first} to {last}"),
                [] => String::new(),
            })
            .collect();
        eprintln!("Damaged parts: {}.", named.join(", "));
        let files: usize = located.iter().map(|p| p.names.len()).sum();
        let span = if located.iter().all(|p| p.pinned()) {
            ""
        } else {
            " Where the damaged data reaches across several parts, get each of them."
        };
        let (what, it, copy) = match files {
            1 => ("that part", "it", "copy"),
            _ => ("those parts", "them", "copies"),
        };
        eprintln!(
            "Download {what} again, put {it} in place of the damaged {copy}, and run this again; \
             the other parts can stay.{span} Nothing was modified."
        );
    }
}

/// After an extraction stopped at damage in a split set: where the damage
/// is. A part that holds data not yet extracted is never removed, but a
/// resume only goes on with the parts the extraction began with, so a new
/// copy can't be put in its place once the archive is being cut.
fn damaged_part_kept(parts: &DamagedParts, keep: bool) {
    let (where_, it) = if parts.whole_set() {
        (
            "The damaged data could be in any part of the set. None of them was removed."
                .to_string(),
            "them",
        )
    } else if parts.pinned() {
        (
            format!(
                "The damaged data is in part {} of {}, {}, which was not removed.",
                parts.first, parts.of, parts.names[0]
            ),
            "it",
        )
    } else {
        (
            format!(
                "The damaged data is in parts {} to {} of {}, {} to {}, and which of them holds \
                 it cannot be told. None of them was removed.",
                parts.first,
                parts.last(),
                parts.of,
                parts.names[0],
                parts.names[parts.names.len() - 1]
            ),
            "them",
        )
    };
    let swap = match keep {
        true => String::new(),
        false => format!(
            " A new copy of {it} can't be put in place to continue this extraction, since a \
             resume goes on only with the parts it began with. `hatchzip test` or \
             --verify-first finds damage like this before anything is removed."
        ),
    };
    eprintln!("{where_}{swap}");
}

/// What to do about an extraction that stopped at an entry whose data did
/// not decode. One failed decoding does not show that the archive is
/// damaged there, so this says what a second one would show. `--skip-damaged`
/// is named with what it costs, since it is never applied unasked. `partly`
/// says that part of the entry is already extracted with its archive data
/// released, which `restore` refuses. `solid` says the archive has blocks
/// of several files.
fn damaged_advice(archive: &Path, output: &Path, keep: bool, partly: bool, solid: bool) {
    let archive = shown_path(archive);
    if partly {
        // Only what follows the resume point is decoded again.
        eprintln!(
            "The data of this entry did not decode. Progress is saved. Part of the entry is \
             already extracted, so the same command decodes it again only from its last resume \
             point: if it stops at this entry again, its data from that point on does not \
             decode a second time either, and these are the ways on."
        );
    } else if solid {
        // A block may be decoded on several threads, and the entry being
        // written when one of them fails is not always the one it failed in.
        eprintln!(
            "The data of this entry, or of one after it in the same solid block, did not \
             decode. Progress is saved. Run the same command again: if it stops in this block \
             again, data in the block is damaged in the archive, and these are the ways on."
        );
    } else {
        eprintln!(
            "The data of this entry did not decode. Progress is saved. Run the same command \
             again: if it stops at this entry again, the entry is damaged in the archive, and \
             these are the ways on."
        );
    }
    if keep {
        eprintln!(
            "  To go on without it, run the command again with --skip-damaged: what decodes of \
             a damaged entry is saved as NAME.damaged. The archive is kept, so nothing is \
             removed from it."
        );
        eprintln!(
            "  To stop instead, run `hatchzip restore {archive}`, which discards the progress \
             and leaves the archive as it is."
        );
        return;
    }
    eprintln!(
        "  To go on without it, run the command again with --skip-damaged: what decodes of a \
         damaged entry is saved as NAME.damaged, and its data is then removed from the archive \
         like every other entry's, so no other program can try to read it again."
    );
    if partly {
        eprintln!(
            "  `hatchzip restore` cannot give the archive back at this point: part of this \
             entry is already extracted and its archive data released, which restore refuses. \
             To stop instead, leave everything as it is: the files extracted so far stay in \
             {}, with what was extracted of this entry in NAME.hatchzip-part, and the entries \
             not yet extracted stay in what is left of the archive.",
            shown_path(output)
        );
    } else {
        eprintln!(
            "  To stop instead, run `hatchzip restore {archive}`: the entries not yet \
             extracted, this one included, become a standard archive again that other programs \
             can open."
        );
    }
    eprintln!(
        "  With --keep-archive from the start, an extraction never removes anything from the \
         archive."
    );
}

/// What going past damage costs in an archive with solid blocks, for the
/// confirmations.
const SOLID_LOSS: &str = "This archive has solid blocks. If the data of one cannot be decoded at \
                          some point, the files after that point in the same block cannot be \
                          extracted either: they are lost with nothing saved of them.";

/// Asked when an extraction already under way is allowed to go past
/// damaged entries: from here on their data is removed from the archive.
/// `solid` says the archive has blocks of several files.
fn confirm_skip_damaged(solid: bool) -> Result<()> {
    if !io::stdin().is_terminal() {
        bail!(
            "--skip-damaged removes the data of damaged entries from the archive after saving \
             what decodes of them{}; pass --yes to confirm. The extraction was not continued",
            if solid {
                ", and in a solid block the files after data that cannot be decoded are lost \
                 with nothing saved"
            } else {
                ""
            }
        );
    }
    if solid {
        println!("\n{SOLID_LOSS}");
    }
    print!(
        "\nContinue, saving what decodes of damaged entries as NAME.damaged and removing their \
         data from the archive, so no other program can try them again? [y/N] "
    );
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        bail!("the extraction was not continued. Progress is saved as it was");
    }
    Ok(())
}

/// `skip_damaged` is given for a run that goes past damaged entries, and
/// says whether the archive has blocks of several files.
fn confirm(archive: &str, output: &Path, skip_damaged: Option<bool>) -> Result<()> {
    if !io::stdin().is_terminal() {
        if let Some(solid) = skip_damaged {
            bail!(
                "HatchZip removes the archive during extraction, and with --skip-damaged the \
                 data of damaged entries with it once what decodes of them is saved{}; pass \
                 --yes to confirm, or --keep-archive to keep it",
                if solid {
                    ". In a solid block the files after data that cannot be decoded are lost \
                     with nothing saved"
                } else {
                    ""
                }
            );
        }
        bail!(
            "HatchZip removes the archive during extraction; pass --yes to confirm, or \
             --keep-archive to keep it"
        );
    }
    if let Some(solid) = skip_damaged {
        println!(
            "\nWith --skip-damaged, what decodes of a damaged entry is saved as NAME.damaged and \
             its data is removed from the archive like the rest, so no other program can try \
             to read it again."
        );
        if solid {
            println!("{SOLID_LOSS}");
        }
    }
    print!(
        "\nExtract to {} and remove {BOLD}{archive}{BOLD:#} during extraction? [y/N] ",
        shown_path(output)
    );
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        bail!("extraction cancelled. The archive was not modified");
    }
    Ok(())
}

fn progress_bar(total: u64, prefix: &'static str) -> ProgressBar {
    styled_bar(
        total,
        prefix,
        "{prefix} [{bar:32}] {binary_bytes}/{binary_total_bytes}  {binary_bytes_per_sec}  eta {eta}  {msg}",
    )
}

fn styled_bar(total: u64, prefix: &'static str, template: &str) -> ProgressBar {
    if QUIET.load(Ordering::Relaxed) || events::on() {
        return ProgressBar::hidden();
    }
    let bar = ProgressBar::new(total);
    bar.set_style(
        ProgressStyle::with_template(template)
            .expect("valid template")
            .progress_chars("=> "),
    );
    bar.set_prefix(prefix);
    bar.enable_steady_tick(Duration::from_millis(200));
    bar
}

#[cfg(test)]
mod tests {
    use hatchzip_core::archive::Unmapped;

    use super::*;

    fn block(restarts: Restarts) -> BlockRestarts {
        BlockRestarts {
            packed: 2_000_000_000,
            unpacked: 5_000_000_000,
            method: "LZMA2".into(),
            restarts,
        }
    }

    fn note(restarts: &[Restarts]) -> String {
        let blocks: Vec<BlockRestarts> = restarts.iter().map(|r| block(*r)).collect();
        restart_note(&blocks).unwrap()
    }

    /// A search that stopped at its time limit is never worded as if it had
    /// seen the whole block: no "at most", no "has no restart points" for
    /// the block, and how far it got is said.
    #[test]
    fn the_note_claims_only_what_the_search_saw() {
        let end = ". An LZMA2 block with restart points is extracted as a stream when it does \
                   not fit whole, freeing its space as it goes; any other solid block is \
                   released only after it is fully extracted.";
        let whole = Restarts::Mapped {
            points: 37,
            widest: 134_217_728,
            estimated: false,
        };
        let part = |points, output| Restarts::Partial { points, output };
        assert!(restart_note(&[]).is_none());
        assert_eq!(
            note(&[whole]),
            format!(
                "one solid block holds 5.0 GB and has 37 restart points, at most 134.2 MB of \
                 output apart{end}"
            )
        );
        assert_eq!(
            note(&[part(22, 3_000_000_000)]),
            format!(
                "one solid block holds 5.0 GB and has at least 22 restart points: the search \
                 stopped at its time limit, 3.0 GB of output into the block{end}"
            )
        );
        assert_eq!(
            note(&[part(1, 3_000_000_000)]),
            format!(
                "one solid block holds 5.0 GB and has at least 1 restart point: the search \
                 stopped at its time limit, 3.0 GB of output into the block{end}"
            )
        );
        assert_eq!(
            note(&[part(0, 3_000_000_000)]),
            format!(
                "one solid block holds 5.0 GB and has no restart points in the 3.0 GB of output \
                 searched from its start, where the search stopped at its time limit{end}"
            )
        );
        assert_eq!(
            note(&[part(0, 0)]),
            format!(
                "one solid block holds 5.0 GB and was not searched for restart points: the \
                 search had reached its time limit{end}"
            )
        );
        assert_eq!(
            note(&[Restarts::Unmapped(Unmapped::Invalid)]),
            format!(
                "one solid block holds 5.0 GB and could not be searched for restart points: its \
                 data does not read as the LZMA2 stream the archive's header describes{end}"
            )
        );

        // Several blocks: a spacing only when every block was searched to
        // its end.
        let none = Restarts::Mapped {
            points: 0,
            widest: 5_000_000_000,
            estimated: false,
        };
        assert_eq!(
            note(&[whole, none, Restarts::Unmapped(Unmapped::Filter)]),
            format!(
                "restart points were found in 1 of 3 large solid blocks, at most 134.2 MB of \
                 output apart{end}"
            )
        );
        assert_eq!(
            note(&[whole, part(4, 1_000_000_000), part(0, 0)]),
            format!(
                "restart points were found in 2 of 3 large solid blocks; the search stopped at \
                 its time limit before the end of 2 blocks{end}"
            )
        );
        assert_eq!(
            note(&[whole, part(0, 1_000_000_000)]),
            format!(
                "restart points were found in 1 of 2 large solid blocks; the search stopped at \
                 its time limit before the end of 1 block{end}"
            )
        );
    }
}
