//! `hatchzip cleanup`: which archives are already extracted.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anstream::{eprintln, println};
use anyhow::{Context, Result};

use hatchzip_core::archive::storage::Reads;
use hatchzip_core::extracted::{self, Look, Outcome, Report, Tally};
use hatchzip_core::{human, one_line, shown_path};

use crate::cli::{EXIT_FAILURE, EXIT_PAUSED, Secret};
use crate::{BOLD, DIM, GOOD, QUIET, Reading, STOP, count, json, progress_bar};

pub fn run(mut paths: Vec<PathBuf>, into: &[PathBuf], secret: &Secret, json: bool) -> Result<u8> {
    if paths.is_empty() {
        paths.push(PathBuf::from("."));
    }
    extracted::check_into(into)?;
    let (mut archives, failed) = extracted::find(&paths);
    // A path that can't be read is listed with the rest, and only fails the
    // command.
    let code = if failed.is_empty() { 0 } else { EXIT_FAILURE };
    // The smallest first, so that the first results come soon.
    archives.sort_by_cached_key(|a| std::fs::metadata(a).map_or(0, |m| m.len()));
    ctrlc::set_handler(|| {
        STOP.store(true, Ordering::Relaxed);
        eprintln!("\nStopped. Nothing was modified.");
        // Opening a compressed tar decodes it without looking at STOP, and
        // there is nothing to put in order before leaving.
        std::process::exit(EXIT_PAUSED.into());
    })
    .context("installing Ctrl+C handler")?;
    let mut reports = Vec::with_capacity(archives.len());
    for archive in &archives {
        match check(archive, into, secret) {
            Some(report) => reports.push(report),
            None => return Ok(EXIT_PAUSED),
        }
    }
    extracted::settle(&mut reports);
    reports.extend(failed);
    reports.sort_by_key(|r| (rank(r), std::cmp::Reverse(r.size)));

    if json {
        let all: Vec<json::CleanupArchive> = reports.iter().map(Into::into).collect();
        let mut out = io::stdout().lock();
        serde_json::to_writer(&mut out, &json::JsonDocument::new(all))?;
        writeln!(out)?;
        return Ok(code);
    }
    for report in &reports {
        show(report);
    }
    sum_up(&reports);
    Ok(code)
}

/// One archive from first look to verdict. `None` when stopped.
fn check(archive: &Path, into: &[PathBuf], secret: &Secret) -> Option<Report> {
    let reads = Arc::new(Reads::default());
    let reading = Reading::show(&reads);
    // A list of archives is no place for prompts, so only what was given is
    // tried.
    let mut saved = secret.saved.iter();
    let looked = extracted::look(
        archive,
        into,
        secret.name_encoding,
        secret.password.clone(),
        &reads,
        |_| saved.next().cloned(),
    );
    reading.finish();
    match looked {
        Look::Done(report) => Some(report),
        Look::Compare(comparison) => {
            let bar = progress_bar(comparison.total(), "Comparing");
            bar.set_message(name_of(archive));
            let b = bar.clone();
            let report = comparison.run(&move |n| b.inc(n), &STOP);
            bar.finish_and_clear();
            report
        }
    }
}

fn name_of(path: &Path) -> String {
    one_line(path.file_name().unwrap_or(path.as_os_str()))
}

fn rank(r: &Report) -> u8 {
    match r.outcome {
        Outcome::Identical if r.removable() => 0,
        Outcome::Identical => 1,
        Outcome::MacMetadata => 2,
        Outcome::Different => 3,
        Outcome::Skipped(_) => 4,
        Outcome::NotExtracted => 5,
    }
}

fn show(r: &Report) {
    let entries = |n: usize| count(n as u64, "entry", "entries");
    let more = match r.volumes.len() {
        0 | 1 => String::new(),
        n => format!(" (+{} more parts)", n - 1),
    };
    println!(
        "{BOLD}{}{BOLD:#}{more}  {}",
        name_of(&r.archive),
        human(r.size)
    );
    let line = match (&r.outcome, &r.tally) {
        (Outcome::Identical, Some(t)) => {
            let all = match t.matched {
                1 => "its 1 entry is".to_string(),
                n => format!("all {n} entries are"),
            };
            format!("{GOOD}identical:{GOOD:#} {all} {}", place(r, t))
        }
        (Outcome::MacMetadata, Some(t)) => format!(
            "identical but for {} of Mac metadata: the other {} {}. Apple's extractors turn \
             such ._ files into extended attributes, which were not compared, so the archive is \
             not offered",
            entries(t.mac),
            match t.matched {
                1 => "1 entry is".to_string(),
                n => format!("{n} entries are"),
            },
            place(r, t)
        ),
        (Outcome::Different, Some(t)) => differs(r, t),
        (Outcome::Skipped(_), _) => format!("skipped: {}", r.detail.as_deref().unwrap_or("")),
        _ => "not extracted here".to_string(),
    };
    println!("  {line}");
    if let Some(other) = &r.kept_for {
        println!(
            "  {DIM}kept: one of this archive and {} is among the files the other was compared \
             with, so only one of them can go{DIM:#}",
            name_of(other)
        );
    }
}

fn differs(r: &Report, t: &Tally) -> String {
    let mut parts = Vec::new();
    if t.different > 0 {
        parts.push(format!(
            "{} differ{}",
            t.different,
            if t.different == 1 { "s" } else { "" }
        ));
    }
    if t.missing > 0 {
        parts.push(format!("{} missing", t.missing));
    }
    let example = t
        .example
        .as_ref()
        .map(|p| format!(", such as {}", one_line(p)))
        .unwrap_or_default();
    // Without a comparison, what matches does so by name and size only.
    let rest = if t.compared {
        format!("{} identical", t.matched)
    } else {
        format!("{} of the right size, not compared", t.matched)
    };
    format!(
        "different: {}{example}; {rest}, {}",
        parts.join(" and "),
        place(r, t)
    )
}

/// Where the contents are, seen from the archive.
fn place(r: &Report, t: &Tally) -> String {
    let own = r.archive.parent().and_then(|p| p.canonicalize().ok());
    match own.as_deref().and_then(|own| t.root.strip_prefix(own).ok()) {
        Some(p) if p.as_os_str().is_empty() => "next to it".into(),
        Some(p) => format!("in {}", one_line(p)),
        None => format!("in {}", shown_path(&t.root)),
    }
}

fn sum_up(reports: &[Report]) {
    if QUIET.load(Ordering::Relaxed) {
        return;
    }
    if reports.is_empty() {
        println!("No archives found.");
        return;
    }
    println!();
    let going: Vec<&Report> = reports.iter().filter(|r| r.removable()).collect();
    if going.is_empty() {
        println!("No archive here is known to be extracted whole. Nothing was modified.");
        return;
    }
    let size = going.iter().map(|r| r.size).sum();
    println!(
        "{BOLD}{}{BOLD:#} in {}, whose contents are all on disk. Nothing was removed.",
        human(size),
        count(going.len() as u64, "archive", "archives"),
    );
}
