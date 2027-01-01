//! `hatchzip convert`: extract in place into a work folder, then pack that
//! folder with its files removed as they go in. Both halves are the ones
//! `extract` and `pack --remove-sources` run, called as they are; this only
//! routes between them and checks up front what either would refuse.

use anstream::{eprintln, print, println};
use hatchzip_core::convert::{self as core, Journal, Phase, Places, Zip};

use super::*;

pub(crate) struct Args {
    pub archive: PathBuf,
    pub output: Option<PathBuf>,
    /// How to pack, if that was chosen.
    pub method: Option<pack::Method>,
    /// Whether the ZIP is encrypted, if that was chosen.
    pub encrypt: Option<bool>,
    pub encrypt_password_file: Option<PathBuf>,
    /// The archive's password, resolved.
    pub secret: Secret,
    pub no_checksum_file: bool,
    pub check: bool,
    pub yes: bool,
    pub keep_free: u64,
    pub restore: bool,
}

/// The conversion an extraction is the first half of.
pub(crate) struct Converting {
    pub planned: core::Planned,
    pub zip: PathBuf,
}

/// The ZIP's password is needed and cannot be asked for.
#[derive(Debug)]
pub(crate) struct ZipPasswordNeeded;

impl std::fmt::Display for ZipPasswordNeeded {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(
            "the ZIP is to be protected with a password, which cannot be asked for here. Nothing \
             was modified",
        )
    }
}

impl std::error::Error for ZipPasswordNeeded {}

pub(crate) fn convert(mut args: Args) -> Result<u8> {
    let (primary, _) = locate(&args.archive)?;
    let out = core::out_path(&primary, args.output.as_deref())?;
    let places = Places::new(&primary, &out);
    let journal = Journal::load(&places)?;
    // Only where the ZIP's name is ours to choose: no -o, or -o with a folder.
    if journal.is_none() && args.output.as_deref().is_none_or(Path::is_dir) {
        refuse_under_earlier_name(&places)?;
    }
    if args.restore {
        return restore(&places, journal, &args);
    }
    stop_on_ctrl_c()?;
    match journal {
        Some(journal) => {
            same_choices(&journal, &args)?;
            // Read as they were at first, given again or not. `same_choices`
            // refused any other encoding, so one given now only repeats the
            // record. Detected names are detected again, which the planned
            // listing proves gives the same names; read as given, they would
            // turn valid UTF-8 names into others. Names read as nothing stay
            // as they are, whatever is given, as `extract` does on resume.
            args.secret.name_encoding = journal
                .planned
                .names
                .filter(|_| !journal.planned.names_auto);
            if args.check {
                say!(
                    "{} is being converted into {}. Run the command without --check to go on. \
                     Nothing was modified.",
                    shown_path(&places.archive),
                    shown_path(&places.out)
                );
                return Ok(0);
            }
            go_on(&places, journal, &args, None)
        }
        None => start(&places, &args),
    }
}

/// Refuses to begin again, under today's name for the ZIP, a conversion
/// that is stopped under the name an earlier HatchZip gave it.
fn refuse_under_earlier_name(places: &Places) -> Result<()> {
    let Some(name) = core::earlier_default_name(&places.archive) else {
        return Ok(());
    };
    let earlier = Places::new(&places.archive, &places.out.with_file_name(name));
    if Journal::load(&earlier)?.is_none() {
        return Ok(());
    }
    bail!(
        "a conversion of {archive} into {out} is stopped here; an earlier HatchZip named the ZIP \
         that way. Run `hatchzip convert {archive} -o {out}` to go on, or add --restore to stop \
         it. Nothing was modified",
        archive = shown_path(&earlier.archive),
        out = shown_path(&earlier.out)
    )
}

/// Refuses a run that asks for another ZIP than the conversion it would go
/// on with is making.
fn same_choices(journal: &Journal, args: &Args) -> Result<()> {
    let began = match (journal.method(), journal.encrypt, journal.planned.names) {
        (method, ..) if args.method.is_some_and(|m| m != method) => match method {
            pack::Method::Store => "with --store".to_string(),
            pack::Method::Deflate(level) => format!("with --level {level}"),
        },
        (_, true, _) if args.encrypt == Some(false) => "with a password for the ZIP".into(),
        (_, false, _) if args.encrypt == Some(true) => "without a password for the ZIP".into(),
        (_, _, Some(names)) if args.secret.name_encoding.is_some_and(|n| n != names) => {
            format!("reading the archive's names as {names}")
        }
        _ => return Ok(()),
    };
    bail!(
        "this conversion began {began}, and it goes on as it began. Leave the option out to go \
         on, or run the command with --restore to stop it and start again. Nothing was modified"
    )
}

fn stop_on_ctrl_c() -> Result<()> {
    ctrlc::set_handler(|| {
        if STOP.swap(true, Ordering::Relaxed) {
            std::process::exit(EXIT_PAUSED.into());
        }
        eprintln!(
            "\nPausing after the current batch. Run the same command to go on. Press Ctrl+C \
             again to exit immediately."
        );
    })
    .context("installing Ctrl+C handler")
}

/// A new conversion: everything either half would refuse is refused here,
/// the space for the busier half is checked, and then the record and the
/// journal are written and the extraction starts.
fn start(places: &Places, args: &Args) -> Result<u8> {
    // Said again by `core::check`, but the archive need not be opened, nor
    // its password asked, to say it.
    core::check_names_free(places)?;
    let volumes = session::Volumes {
        given: &[],
        keep: false,
    };
    let (state, _) = open(
        &places.archive,
        Some(places.work.clone()),
        None,
        Access::Read,
        args.secret.clone(),
        false,
        volumes,
    )?;
    let job = match state {
        State::Fresh(job, _) => job,
        State::Resume(..) | State::Orphan(..) => bail!(
            "{} is partly extracted already. If a conversion into another ZIP name started \
             it, run that same convert command to go on, or add --restore to stop it. If \
             `hatchzip extract` started it, stop it with `hatchzip restore`, then convert the \
             archive. Nothing was modified",
            shown_path(&places.archive)
        ),
    };
    core::check(places, &job, args.encrypt)?;
    let encrypt = args.encrypt.unwrap_or(false);
    let space = session::plan(&job, &places.work, false, args.keep_free, false)?;
    let method = args.method.unwrap_or(pack::Method::Deflate(6));
    let plan = core::plan(&job, &space, method, encrypt);
    say!(
        "{BOLD}{}{BOLD:#}  {} {}, {} in {}",
        display_name(&job),
        human(job.storage.original_len()),
        job.format_name,
        human(job.remaining_size()),
        entries(job.item_count())
    );
    say!("  zip                          {}", shown_path(&places.out));
    match method {
        pack::Method::Store => say!("  method                       stored"),
        pack::Method::Deflate(level) => {
            say!("  method                       deflate, level {level}")
        }
    }
    if encrypt {
        say!("  encryption                   AES-256, every file");
    }
    say!("  available                    {}", human(plan.free));
    say!(
        "  extracting needs             {}",
        human(plan.extract_needs)
    );
    say!(
        "  packing needs                {} {DIM}(+{} once the files are out){DIM:#}",
        human(plan.pack_needs),
        human(plan.grows)
    );
    say!(
        "  required                     {BOLD}{}{BOLD:#} {DIM}(+{} reserved){DIM:#}",
        human(plan.needed),
        human(plan.keep_free)
    );
    say!(
        "  {DIM}note: not kept in the ZIP for any file: {}{DIM:#}",
        pack::remove::NEVER_KEPT
    );
    let short = human(
        plan.needed
            .saturating_add(plan.keep_free)
            .saturating_sub(plan.free),
    );
    if !plan.fits() {
        println!(
            "{ERROR}Not enough free space:{ERROR:#} {short} more is required. Nothing was \
             modified."
        );
        return Ok(EXIT_NO_SPACE);
    }
    if args.check {
        say!("Nothing was modified.");
        return Ok(0);
    }
    if !args.yes {
        confirm(places)?;
    }
    // Asked before anything is touched, so a run left alone does not stop
    // at the question once the extraction is over.
    let zip_password = if encrypt {
        Some(new_zip_password(args)?)
    } else {
        None
    };
    let journal = core::begin(places, &job, method, encrypt)?;
    let id = journal.id().to_owned();
    drop(job);
    let ended = go_on(places, journal, args, zip_password);
    if !matches!(ended, Ok(0)) {
        // Refused by a check only the extraction makes, such as a checksum
        // file that does not match.
        if let Err(e) = core::undo_start(places, &id) {
            eprintln!("warning: {e:#}");
        }
    }
    ended
}

fn fs_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn confirm(places: &Places) -> Result<()> {
    if !io::stdin().is_terminal() && !answer_anyway() {
        bail!(
            "convert removes the archive while it extracts it, then each extracted file as it \
             goes into the ZIP; pass --yes to confirm. Nothing was modified"
        );
    }
    print!(
        "\nConvert into {} and remove {BOLD}{}{BOLD:#} during the conversion? [y/N] ",
        shown_path(&places.out),
        shown_path(&places.archive)
    );
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        bail!("conversion cancelled. Nothing was modified");
    }
    Ok(())
}

/// The ZIP's password: from --encrypt-password-file, or typed twice. Never
/// from HATCHZIP_PASSWORD, which may be the archive's.
fn new_zip_password(args: &Args) -> Result<String> {
    if let Some(file) = &args.encrypt_password_file {
        return session::password_from_file(file);
    }
    if !can_prompt(&zip_secret(args, None)) {
        return Err(ZipPasswordNeeded.into());
    }
    eprintln!("Choose a password for the ZIP.");
    let first =
        prompt_password_as("Password: ").context("no password was typed. Nothing was modified")?;
    let again = prompt_password_as("Password again: ")
        .context("no password was typed. Nothing was modified")?;
    if first != again {
        bail!("the two passwords typed differ. Nothing was modified");
    }
    Ok(first)
}

/// The ZIP's password for the pack: the one chosen in this run, the file
/// given, or else the pack asks for it itself.
fn zip_secret(args: &Args, chosen: Option<String>) -> Secret {
    Secret {
        password: chosen,
        password_file: args.encrypt_password_file.clone(),
        // Then standard input was read for the archive's.
        password_stdin: args.secret.password_stdin,
        typed: Default::default(),
        saved_passwords: false,
        saved: Default::default(),
        for_zip: true,
        name_encoding: None,
    }
}

fn pack_journal(places: &Places) -> PathBuf {
    let mut p = places.out.as_os_str().to_owned();
    p.push(pack::remove::JOURNAL_SUFFIX);
    PathBuf::from(p)
}

/// The extraction `extract -o <work> --yes` runs, as the first half of the
/// conversion.
fn extract_options(places: &Places, journal: &Journal, args: &Args) -> Options {
    Options {
        watch: None,
        keep: false,
        implied_keep: false,
        only: None,
        exclude: Vec::new(),
        replace: false,
        skip_existing: false,
        keep_both: false,
        verify_first: false,
        sha256: None,
        no_checksum_file: args.no_checksum_file,
        keep_free: args.keep_free,
        yes: true,
        several: false,
        merge_tail: false,
        nested: false,
        skip_damaged: false,
        rename_trailing: false,
        wait_for_space: None,
        parts: Vec::new(),
        writers: Writers::default(),
        converting: Some(Arc::new(Converting {
            planned: journal.planned.clone(),
            zip: places.out.clone(),
        })),
    }
}

/// What to do about a conversion whose extraction stopped at an entry that
/// did not decode, in place of `extract`'s advice: convert goes past none,
/// since its ZIP would lack part of the archive. `partly` says that part of
/// the entry is released already, so the extraction cannot be undone.
pub(crate) fn damaged_advice(archive: &Path, zip: &Path, work: &Path, partly: bool) {
    let restore = format!(
        "hatchzip convert {} -o {} --restore",
        shown_path(archive),
        shown_path(zip)
    );
    eprintln!(
        "The data of this entry, or of one after it in the same solid block, did not decode. \
         Progress is saved. Run the same command again: if it stops here again, the archive is \
         damaged, and convert makes no ZIP that lacks part of it. These are the ways on."
    );
    eprintln!(
        "  To get every other file, first run `hatchzip extract {} -o {} --skip-damaged`: what \
         decodes of a damaged entry is saved as NAME.damaged, and its data is then removed from \
         the archive like every other entry's. Then run `{restore}`, which puts the files in a \
         folder named after the archive. `hatchzip pack` makes a ZIP of it.",
        shown_path(archive),
        shown_path(work)
    );
    if !partly {
        eprintln!(
            "  To stop instead, run `{restore}` now: the files extracted so far are put in a \
             folder, and the entries not yet extracted, this one included, become a standard \
             archive again."
        );
    }
}

/// The ZIP a run of `pack --finish` made of part of the files.
fn only_part(places: &Places) -> anyhow::Error {
    anyhow::anyhow!(
        "the pack into {} was finished before every file was in it, so it is not the whole \
         archive. Run the command with --restore to stop the conversion: that ZIP stays as it \
         is, and the files not in it are put in a folder",
        shown_path(&places.out)
    )
}

/// Runs whichever half the journal is in, then the next, then finishes.
fn go_on(
    places: &Places,
    mut journal: Journal,
    args: &Args,
    mut zip_password: Option<String>,
) -> Result<u8> {
    if journal.restoring(places) {
        bail!(
            "a --restore of this conversion was started and did not complete. Run the command \
             with --restore again to complete it. Nothing was modified"
        );
    }
    match journal.zip(places) {
        Zip::Part => return Err(only_part(places)),
        Zip::Gone => bail!(
            "the conversion finished {}, and the file it made is not there any more. Put it back \
             and run the same command again, or run it with --restore to end the conversion \
             without it. Nothing was modified",
            shown_path(&places.out)
        ),
        // With nothing packed yet, any password will do; asked for now, as
        // on the first run, and not once the extraction is over.
        Zip::None
            if journal.encrypt && zip_password.is_none() && !fs_exists(&pack_journal(places)) =>
        {
            eprintln!(
                "The ZIP's password was not stored. No file is encrypted yet, so every file gets \
                 the password given now."
            );
            zip_password = Some(new_zip_password(args)?);
        }
        Zip::None | Zip::Whole => {}
    }
    if journal.phase == Phase::Extracting {
        let (_, paths) = locate(&places.archive)?;
        // The extraction writes into the work folder only while it is the
        // one this conversion made.
        journal.ready_work(places)?;
        let archive_there = fs_exists(&places.archive);
        if paths.exists() || (archive_there && !journal.all_extracted(places)) {
            match extract_waiting(
                &places.archive,
                Some(places.work.clone()),
                args.secret.clone(),
                &extract_options(places, &journal, args),
            )? {
                Ended::Extracted { .. } => {}
                Ended::Stopped { code, saved } => {
                    if code != EXIT_PAUSED && saved {
                        eprintln!(
                            "The conversion stopped while extracting. Run the same command to go on."
                        );
                    }
                    return Ok(code);
                }
                // Only `extract` itself gives this.
                Ended::Full { code, .. } => return Ok(code),
            }
        } else {
            // The extraction removed its archive and its journal, and
            // stopped before this journal said so.
            journal.check_extracted(places)?;
            if archive_there {
                say!(
                    "Every entry is extracted already, so {}, put back since, is left as it is.",
                    shown_path(&places.archive)
                );
            }
        }
        journal.set_packing(places)?;
    }
    let mut code = 0;
    let packing = journal.zip(places) == Zip::None;
    if packing {
        if !fs_exists(&pack_journal(places)) {
            // A pack that starts afresh removes every file in the folder it
            // is given, so it is given only this conversion's own.
            journal.check_unpacked(places)?;
        }
        let opts = pack::remove::Options {
            method: journal.method(),
            encrypt: journal.encrypt,
            keep_free: args.keep_free,
            keep_hard_links: false,
            // Extraction writes no extended attributes, access control
            // lists or flags, so any a file has came from its folder (a
            // default ACL, an inheritable macOS ACL, btrfs +C/+c) and an
            // extraction elsewhere gets it again. Refusing them here, with
            // the archive already gone, would only strand the files.
            drop_metadata: true,
            // Extraction leaves runs of zeros as holes.
            allow_sparse: true,
        };
        code = pack_remove(
            &places.work,
            None,
            Some(places.out.clone()),
            &opts,
            false,
            true,
            zip_secret(args, zip_password),
        )?;
        // The pack notes in the journal what it finished.
        journal = Journal::load(places)?.with_context(|| {
            format!(
                "{} is gone, so another run ended this conversion",
                shown_path(&places.journal)
            )
        })?;
        match journal.zip(places) {
            Zip::Whole => {}
            Zip::Part => return Err(only_part(places)),
            Zip::None | Zip::Gone => {
                if code != EXIT_PAUSED {
                    eprintln!(
                        "The conversion stopped while packing. Run the same command to go on."
                    );
                }
                return Ok(if code == 0 { EXIT_FAILURE } else { code });
            }
        }
    } else {
        journal.remove_emptied(places);
    }
    if let Some(warning) = journal.finish(places)? {
        eprintln!("warning: {warning}");
    }
    if fs_exists(&places.work) {
        // Only a pack in this run listed what it left.
        let what = if packing {
            "still holds what is listed above; it was not removed."
        } else {
            "was not removed, since it is not empty. The ZIP holds every file of the archive; \
             look at what is left before you delete it."
        };
        say!("{} {what}", shown_path(&places.work));
        if code == 0 {
            code = EXIT_FAILURE;
        }
    }
    say!(
        "{GOOD}Converted:{GOOD:#} {} is now {}.",
        shown_path(&places.archive),
        shown_path(&places.out)
    );
    Ok(code)
}

/// `convert --restore`: stops the conversion for good. Whichever half it is
/// in is undone as that half's own restore does it, and the files end in a
/// folder named after the archive.
fn restore(places: &Places, journal: Option<Journal>, args: &Args) -> Result<u8> {
    let Some(mut journal) = journal else {
        bail!(
            "no conversion of {} into {} is in progress here. Nothing was modified",
            shown_path(&places.archive),
            shown_path(&places.out)
        );
    };
    let working = fs_exists(&places.work);
    let mut damaged = false;
    match journal.phase {
        // Killed before there was a work folder to extract into.
        Phase::Extracting if !journal.made_work() => {}
        Phase::Extracting => {
            let (_, paths) = locate(&places.archive)?;
            if working {
                journal.check_work(places)?;
            }
            if paths.exists() {
                // Past the point where the archive can be given back (all of
                // it extracted, or part of a block released), the extraction
                // is completed instead: either way the files end up whole.
                let undoable = hatchzip_core::journal::Journal::load(&paths)
                    .is_ok_and(|(j, _)| hatchzip_core::restore::can_restore(&j));
                let code = if undoable {
                    super::restore(&places.archive, Some(&places.work), args.secret.clone())?
                } else {
                    say!(
                        "Part of the archive is already released, so the extraction is \
                         completed instead of undone."
                    );
                    match extract_waiting(
                        &places.archive,
                        Some(places.work.clone()),
                        args.secret.clone(),
                        &extract_options(places, &journal, args),
                    )? {
                        Ended::Extracted { .. } => {
                            damaged = journal.went_past_damage(places);
                            0
                        }
                        Ended::Stopped { code, .. } | Ended::Full { code, .. } => code,
                    }
                };
                if code != 0 {
                    return Ok(code);
                }
            } else if working && !fs_exists(&places.archive) {
                damaged = journal.went_past_damage(places);
                if !damaged {
                    journal.check_extracted(places)?;
                }
            }
        }
        Phase::Packing if fs_exists(&pack_journal(places)) => {
            let code = pack_restore(&places.out, None, args.keep_free, zip_secret(args, None))?;
            if code != 0 {
                return Ok(code);
            }
            // The pack may have made the work folder again, and noted it.
            journal = Journal::load(places)?.context("another run ended this conversion")?;
        }
        Phase::Packing if working => {
            journal.check_work(places)?;
            // Those that are in a ZIP of part of the files are not missing.
            damaged = journal.zip(places) == Zip::None && journal.went_past_damage(places);
        }
        Phase::Packing if journal.zip(places) == Zip::Whole => bail!(
            "the conversion is complete: {} holds every file. Run the command without --restore \
             to finish it. Nothing was modified",
            shown_path(&places.out)
        ),
        Phase::Packing => {}
    }
    let missing: Vec<String> = journal.missing(places, false).map(shown_path).collect();
    let zip = journal.zip(places);
    let (to, warning) = journal.give_back(places)?;
    journal.discard(places)?;
    if let Some(warning) = warning {
        eprintln!("warning: {warning}");
    }
    let archive_there = fs_exists(&places.archive);
    let rest_in_archive =
        archive_there && journal.phase == Phase::Extracting && !missing.is_empty();
    let rest_in_zip = matches!(zip, Zip::Part | Zip::Whole);
    match &to {
        Some(to) if rest_in_archive || rest_in_zip => say!(
            "{GOOD}Conversion stopped.{GOOD:#} The files taken out so far are in {}.",
            shown_path(to)
        ),
        Some(to) => say!(
            "{GOOD}Conversion stopped.{GOOD:#} The files are in {}.",
            shown_path(to)
        ),
        None => say!("{GOOD}Conversion stopped.{GOOD:#} There were no extracted files to keep."),
    }
    if rest_in_archive {
        say!(
            "{} holds the entries not extracted yet.",
            shown_path(&places.archive)
        );
    } else if archive_there {
        say!(
            "{} was left as it is: it was put there after every entry was extracted.",
            shown_path(&places.archive)
        );
    }
    if rest_in_zip {
        say!("{} holds the files packed so far.", shown_path(&places.out));
    } else if fs_exists(&places.out) {
        say!(
            "{} was left as it is: this conversion did not make it.",
            shown_path(&places.out)
        );
    }
    if damaged && !missing.is_empty() {
        eprintln!(
            "{ERROR}Not among them:{ERROR:#} {}, which could not be extracted whole:",
            entries(missing.len())
        );
        for name in missing.iter().take(10) {
            eprintln!("  {name}");
        }
        if missing.len() > 10 {
            eprintln!("  and {} more", missing.len() - 10);
        }
    }
    Ok(0)
}
