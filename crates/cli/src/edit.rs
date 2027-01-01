use super::{
    Context, IsTerminal, Ordering, Path, PathBuf, QUIET, Result, STOP, Secret, Write, cli, events,
    io, resolve, select, shown_path,
};
use anstream::{eprintln, print, println};
use anyhow::ensure;
use hatchzip_core::archive::edit;

static PROMPT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn confirm(yes: bool, action: &str, path: &Path) -> Result<()> {
    if yes {
        return Ok(());
    }
    ensure!(io::stdin().is_terminal(), "pass --yes to confirm");
    PROMPT.store(true, Ordering::SeqCst);
    if STOP.load(Ordering::SeqCst) {
        return Err(super::pack::Stopped.into());
    }
    print!("{action} {}? [y/N] ", shown_path(path));
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    PROMPT.store(false, Ordering::SeqCst);
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        return Err(super::pack::Stopped.into());
    }
    Ok(())
}

/// Every way of reading `value` as `LEFT=RIGHT`.
fn splits(value: &str) -> impl Iterator<Item = (&str, &str)> {
    value
        .match_indices('=')
        .map(|(at, _)| (&value[..at], &value[at + 1..]))
}

pub fn run(args: cli::Edit) -> Result<u8> {
    ctrlc::set_handler(|| {
        if STOP.swap(true, Ordering::SeqCst) || PROMPT.load(Ordering::SeqCst) {
            std::process::exit(super::EXIT_PAUSED.into());
        }
        eprintln!("Stopping the ZIP edit.");
    })
    .context("installing Ctrl+C handler")?;
    match run_edit(args) {
        Err(e) if e.is::<super::pack::Stopped>() => Ok(super::EXIT_PAUSED),
        other => other,
    }
}

fn run_edit(args: cli::Edit) -> Result<u8> {
    let path = &args.zip;
    if args.cleanup {
        confirm(args.yes, "Delete", &edit::temporary(path))?;
        edit::cleanup(path)?;
        return Ok(0);
    }
    ensure!(
        !args.add.is_empty() || !args.remove.is_empty() || !args.rename.is_empty(),
        "choose --add, --remove or --rename"
    );
    let mut secret = Secret {
        password: args.password,
        password_file: args.password_file,
        password_stdin: args.password_stdin,
        ..Default::default()
    };
    resolve(&mut secret)?;
    let result = edit::edit(
        path,
        secret.password.as_deref(),
        args.keep_free,
        &STOP,
        |entries| {
            let mut names: Vec<_> = entries.iter().map(|s| Some(s.to_string())).collect();
            for given in &args.remove {
                let pattern = select::Pattern::new(given)?;
                let mut matched = false;
                for (i, name) in entries.iter().enumerate() {
                    let parts: Vec<_> = name
                        .trim_end_matches('/')
                        .split('/')
                        .map(String::from)
                        .collect();
                    if pattern.picks(&parts) {
                        matched = true;
                        if names[i].take().is_some() {
                            say!("Remove {name:?}");
                        }
                    }
                }
                ensure!(matched, "no entry matches {given:?}");
            }
            let mut renamed = std::collections::HashSet::new();
            for pair in &args.rename {
                // An entry's name may hold "=" too, as in "year=2024/a.csv":
                // split where the left side names an entry.
                let (old, new) = splits(pair)
                    .find(|(old, _)| entries.contains(old))
                    .or_else(|| pair.split_once('='))
                    .context("use --rename OLD=NEW")?;
                let i = entries
                    .iter()
                    .position(|&s| s == old)
                    .with_context(|| format!("no entry named {old:?}"))?;
                ensure!(
                    names[i].is_some() && renamed.insert(old),
                    "conflicting changes for {old:?}"
                );
                names[i] = Some(new.to_owned());
                say!("Rename {old:?} to {new:?}");
            }
            let mut add = Vec::new();
            for spec in &args.add {
                // A path may hold "=": split where the left side is a file,
                // and take the whole value when only that is one.
                let pair = splits(spec)
                    .find(|(path, _)| Path::new(path).is_file())
                    .or_else(|| spec.split_once('=').filter(|_| !Path::new(spec).is_file()));
                let (path, name) = if let Some(pair) = pair {
                    pair
                } else {
                    (
                        spec.as_str(),
                        Path::new(spec)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .context("use --add PATH=NAME")?,
                    )
                };
                say!("Add {path:?} as {name:?}");
                add.push((PathBuf::from(path), name.to_owned()));
            }
            Ok(edit::Changes { names, add })
        },
        || {
            if args.dry_run {
                return Ok(false);
            }
            confirm(args.yes, "Replace", path)?;
            Ok(true)
        },
    );
    match result {
        Ok(()) => Ok(0),
        Err(e) if e.is::<super::pack::NoSpace>() => {
            super::error(&e);
            Ok(super::EXIT_NO_SPACE)
        }
        Err(e) => Err(e),
    }
}
