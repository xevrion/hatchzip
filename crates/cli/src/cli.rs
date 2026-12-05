//! Command line definition. Also the source of the shell completions and the
//! man page, so the three never disagree.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;

pub const EXIT_FAILURE: u8 = 1;
pub const EXIT_NO_SPACE: u8 = 3;
pub const EXIT_DAMAGED: u8 = 4;
pub const EXIT_PASSWORD: u8 = 5;
pub const EXIT_SKIPPED: u8 = 6;
pub const EXIT_PAUSED: u8 = 130;

const ABOUT: &str = "Extract large archives in place, removing the archive progressively.";

/// The long help, ending with the formats this build reads.
macro_rules! long_about {
    ($formats:literal) => {
        concat!(
            "\
Extract large archives in place, removing the archive progressively.

HatchZip extracts an archive from its end and truncates each completed part from \
the archive file, so the released space is reused for the next files. Free space \
is required for the extracted files only, not for the files and the archive. The \
space plan is checked before the archive is modified, and an interrupted \
extraction resumes where it stopped when the same command is run again.

With --keep-archive, HatchZip extracts like any other tool and leaves the archive \
unchanged; free space is then required for all extracted files.

Supported: ZIP (including ZIP64 and self-extracting .exe), 7z, uncompressed tar, \
gzip-compressed tar (.tar.gz, .tgz), bzip2-compressed tar (.tar.bz2, .tbz2, .tbz), \
xz-compressed tar (.tar.xz, .txz), zstd-compressed tar (.tar.zst, .tzst), split archives (.001, .002, ...) of any of those",
            $formats
        )
    };
}

#[cfg(feature = "rar")]
const LONG_ABOUT: &str = long_about!(
    ", and RAR, single files and volume sets (.part1.rar, .part2.rar, ... or .rar, \
     .r00, ...). A solid RAR archive is extracted only with --keep-archive."
);

#[cfg(not(feature = "rar"))]
const LONG_ABOUT: &str = long_about!(
    ". This build does not include RAR support; the release builds from hatchzip.dev \
     and github.com/xevrion/hatchzip/releases do."
);

const AFTER_LONG_HELP: &str = "\
Examples:
  hatchzip check game.zip              Show the space plan without modifying anything
  hatchzip extract game.zip            Extract to ./game, removing game.zip during extraction
  hatchzip extract game.zip --keep-archive
                                       Extract to ./game and keep game.zip unchanged
  hatchzip check game.zip --keep-archive
                                       Show whether a standard extraction fits
  hatchzip x game.7z.001 -o D:\\Games   Extract a split archive from any of its parts
  hatchzip extract patch.zip -o Game --replace
                                       Extract over an existing folder, replacing its files
  hatchzip extract a.zip b.7z c.tar.gz Extract several archives, one after another
  hatchzip extract game.zip --only docs --only bin/tool.exe
                                       Extract only those entries, keeping game.zip
  hatchzip extract big.zip --verify-first --keep-free 10GB
  hatchzip extract old.zip --skip-damaged
                                       Save what decodes of damaged entries as NAME.damaged
  hatchzip test game.7z                Verify every entry without writing files
  hatchzip restore game.zip            Restore a partially extracted archive
  hatchzip pack old-site -o old-site.zip
                                       Pack a folder into a new ZIP; the folder is kept

To resume an interrupted extraction, run the same command again. Progress is \
stored in files next to the archive (<archive>.hatchzip, <archive>.hatchzip-tail \
and, for an archive with folder entries, <archive>.hatchzip-folders); do not \
delete them while an extraction is incomplete. \
To stop permanently instead, run restore: the entries not yet extracted become a \
standard archive again. An extraction with --keep-archive resumes the same way and \
keeps the archive when resumed.

Several archives are processed one after another. extract checks the space for each \
one just before it starts and stops at the first one that does not complete, then \
lists what was extracted and what was not. check, test and list process every archive.

Exit status:
  0    success
  1    failure (progress, if any, is saved)
  2    invalid command line
  3    insufficient disk space; the archive was not modified
  4    the archive is damaged; no files were removed
  5    the archive is password protected and no correct password was provided
  6    the extraction completed, but with --skip-damaged it went past damaged entries,
       which are listed and were not extracted whole
  130  paused with Ctrl+C; run the same command to resume
With several archives, the status is that of the first archive that did not succeed.

Encrypted archives (ZIP with ZipCrypto or AES, 7z with AES): HatchZip prompts for \
the password, or reads --password or the HATCHZIP_PASSWORD environment variable. The \
password is verified on one file before the archive is modified. It is never \
stored, so resuming an interrupted extraction prompts again.";

#[derive(Parser)]
#[command(
    name = "hatchzip",
    version,
    about = ABOUT,
    long_about = LONG_ABOUT,
    after_long_help = AFTER_LONG_HELP,
    propagate_version = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// Print only errors and prompts
    #[arg(short, long, global = true)]
    pub quiet: bool,
}

#[derive(Subcommand)]
pub enum Command {
    /// Extract an archive, removing it progressively
    #[command(
        visible_alias = "x",
        long_about = "Extract an archive, removing it progressively.\n\n\
            Prints the space plan and asks for confirmation before starting. After an \
            interruption by Ctrl+C, a crash or a full disk, run the same command to resume.\n\n\
            With --keep-archive the archive is not modified and no confirmation is needed; \
            free space is required for all extracted files.\n\n\
            Files already in the destination folder are never overwritten unless --replace \
            is given. Then they are moved into a .hatchzip-replaced folder there before \
            anything is extracted, and deleted when the extraction completes. restore moves \
            them back, except where a file extracted in place, and no longer in the archive, \
            took their path. A folder is never replaced.\n\n\
            Several archives are extracted one after another. The space for each one is \
            checked just before it starts, and the first one that does not complete stops \
            the run.\n\n\
            With --nested, once the archives given are done, the files each one wrote are \
            checked by name and signature for archives, and those are extracted too, each in \
            its own folder next to it. One level only: archives inside those are not scanned. \
            A split set counts once, by its first volume, and only names with an archive \
            extension are considered, so a .jar or a .docx is left alone.\n\n\
            With --only, only the entries given, and everything inside the folders among \
            them, are extracted, with paths as list shows them. The archive is kept, as with \
            --keep-archive, which --only implies: the entries left out remain in it. A hard \
            link given brings its target along. An interrupted extraction resumes with the \
            same entries.\n\n\
            An entry whose data does not decode stops the extraction where it is. With \
            --skip-damaged it does not: what decoded of the entry is saved under its name plus \
            .damaged, never under its own name, the extraction continues, and the end of the \
            run lists every such entry with how many bytes were saved, leaves the list in the \
            output folder as hatchzip-damaged-entries.txt, and exits with status 6. A solid \
            7z block goes on past a file that decodes to its end and only fails its checksum, \
            so every other file of the block is still extracted. Where the block's decoder \
            itself fails, nothing after that point can be decoded: the files after it in the \
            same block are lost with nothing saved. This cannot be undone: the data of such \
            entries is removed from the archive like every other entry's, so no other program \
            can try to read it again, and restore cannot bring it back. It is never the \
            default, it is asked about with the confirmation, and an interrupted extraction \
            goes past damage only when --skip-damaged is given again. With --keep-archive \
            nothing is removed, so nothing is lost by it.\n\n\
            Before an entry is given up on, it is decoded a second time and has to fail at the \
            same byte in the same way. That rules out a fault that happened once on the way. \
            It does not rule out one that repeats: the second pass reads through the \
            operating system's cache, which may answer with the same wrong bytes, and a \
            failing drive can return the same wrong bytes every time.\n\n\
            It covers ZIP entries that are stored or deflated, and 7z blocks that are stored \
            or in LZMA, LZMA2, bzip2, Deflate or PPMd, with or without a BCJ or Delta filter. \
            Other methods are never taken for damaged, and stop the extraction as without it. \
            A tar has no checksums to find damage with. A compressed tar, a RAR archive and an \
            encrypted archive refuse it, and it cannot be combined with --replace or \
            --skip-existing. Damage to the archive's index or headers is refused before \
            anything is extracted, as without it."
    )]
    Extract {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        keep: Keep,
        #[command(flatten)]
        replace: Replace,
        /// Verify every entry before modifying the archive
        #[arg(long)]
        verify_first: bool,
        #[command(flatten)]
        space: Space,
        /// Skip the confirmation prompt (required outside a terminal, unless
        /// --keep-archive is given)
        #[arg(short, long)]
        yes: bool,
        /// After extracting, extract the archives among the files it wrote,
        /// one level deep
        #[arg(long)]
        nested: bool,
        /// Extract only this entry, or everything inside this folder, as list
        /// shows it. Repeat for several. Implies --keep-archive
        #[arg(long, value_name = "PATH", conflicts_with = "nested")]
        only: Vec<PathBuf>,
        /// Go past damaged entries instead of stopping: save what decodes of
        /// each as NAME.damaged and continue. Their bytes are removed from the
        /// archive like the rest, so no other program can try them again
        #[arg(long, conflicts_with_all = ["replace", "skip_existing"])]
        skip_damaged: bool,
    },
    /// Show the space plan for an archive without modifying it
    #[command(visible_alias = "c")]
    Check {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        keep: Keep,
        #[command(flatten)]
        replace: Replace,
        #[command(flatten)]
        space: Space,
        /// Emit the space plan as JSON
        #[arg(long)]
        json: bool,
    },
    /// List the entries of an archive
    #[command(visible_alias = "l")]
    List {
        /// The archive, or any part of a split archive. Several can be given
        #[arg(required = true, value_name = "ARCHIVE")]
        archives: Vec<PathBuf>,
        #[command(flatten)]
        secret: Secret,
        /// Emit the archive inventory as JSON
        #[arg(long)]
        json: bool,
    },
    /// Verify every entry of an archive without writing files
    #[command(visible_alias = "t")]
    Test {
        /// The archive, or any part of a split archive. Several can be given
        #[arg(required = true, value_name = "ARCHIVE")]
        archives: Vec<PathBuf>,
        #[command(flatten)]
        secret: Secret,
    },
    /// Restore a partially extracted archive to a standard archive
    #[command(
        long_about = "Restore a partially extracted archive to a standard archive.\n\n\
            An interrupted extraction leaves the archive containing only the entries not yet \
            extracted, with its index saved alongside, so only HatchZip can open it. restore \
            appends a new index for those entries, so 7-Zip, WinRAR, unzip and tar can open it \
            again. No data is moved; only the space for the new index is required. Files \
            already extracted remain in the destination folder. If restore is interrupted, run \
            it again, or run extract to resume the extraction instead.\n\n\
            An extraction started with --keep-archive never modified the archive, so restore \
            only discards its progress."
    )]
    Restore {
        /// The partially extracted archive, or any part of a split archive
        archive: PathBuf,
        /// The destination folder the extraction was started with, if it was
        /// not the default one
        #[arg(short, long, value_name = "DIR")]
        output: Option<PathBuf>,
    },
    /// Pack a folder into a new ZIP archive, keeping the folder (--keep-source)
    #[command(
        long_about = "Pack a folder into a new ZIP archive. The folder is kept unchanged, so \
            free space is required for the whole archive; one archive on the same disk as its \
            files is not a backup.\n\n\
            This release only makes archives that keep the source, and --keep-source is \
            required: removing each file once it is safely in the archive is planned, and \
            plain `pack` is kept free for it.\n\n\
            Every file, folder and symbolic link inside the folder becomes an entry, with its \
            path relative to the folder, its modification time and its Unix permissions. Files \
            are compressed with deflate, or stored with --store; a file deflate would make \
            larger is stored. ZIP64 is used where a file, the archive or the number of entries \
            needs it. Before the archive gets its name it is read back with HatchZip's own \
            reader, so it extracts in place like any other ZIP; 7-Zip, unzip and bsdtar open \
            it too.\n\n\
            The archive is written under its name plus .hatchzip-pack-part, flushed to disk, \
            its index read back, and only then renamed, so an interrupted run never leaves a \
            partial archive under the name given; the next run removes the leftover. An \
            existing file is never overwritten.\n\n\
            Refused before anything is written: an archive inside the folder, a drive's root, \
            a mount point, system folders and the home folder taken whole, or a folder holding \
            one of them, another drive mounted inside the folder, devices, pipes and sockets, \
            junctions and other reparse points, cloud placeholders, names that are not valid \
            Unicode, names with a backslash or a colon, names extraction would refuse on this \
            system, and HatchZip's own progress files. A symbolic link is stored as a link, \
            never followed; links whose targets are outside the folder are stored too and \
            listed. Hard links are packed as separate files.\n\n\
            --check prints what would be packed and the most space the archive can take, and \
            writes nothing."
    )]
    Pack {
        /// The folder to pack
        folder: PathBuf,
        /// The archive to create [default: the folder's name plus .zip, next to it]
        #[arg(short, long, value_name = "ARCHIVE")]
        output: Option<PathBuf>,
        /// Deflate level, from 1 (fastest) to 9 (smallest) [default: 6]
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=9))]
        level: Option<u32>,
        /// Store the files without compressing them
        #[arg(long, conflicts_with = "level")]
        store: bool,
        /// Show what would be packed and the space required, without writing anything
        #[arg(long)]
        check: bool,
        /// Keep the folder's files. Required: this release never removes them
        #[arg(long)]
        keep_source: bool,
    },
    /// Print a shell completion script
    #[command(long_about = "Print a shell completion script.\n\n\
        bash:        hatchzip completions bash > ~/.local/share/bash-completion/completions/hatchzip\n\
        zsh:         hatchzip completions zsh > \"${fpath[1]}/_hatchzip\"\n\
        fish:        hatchzip completions fish > ~/.config/fish/completions/hatchzip.fish\n\
        PowerShell:  hatchzip completions powershell >> $PROFILE")]
    Completions { shell: Shell },
    /// Print the man page (roff)
    #[command(long_about = "Print the man page in roff format.\n\n\
        hatchzip man > ~/.local/share/man/man1/hatchzip.1")]
    Man,
}

#[derive(Args)]
pub struct Target {
    /// The archive, or any part of a split archive. Several can be given
    #[arg(required = true, value_name = "ARCHIVE")]
    pub archives: Vec<PathBuf>,
    /// Destination folder [default: a folder named after the archive, next to it].
    /// With several archives, each one is extracted into this folder
    #[arg(short, long, value_name = "DIR")]
    pub output: Option<PathBuf>,
    #[command(flatten)]
    pub secret: Secret,
}

#[derive(Args)]
pub struct Keep {
    /// Keep the archive: extract without removing anything, like a standard
    /// extraction. Free space is required for all extracted files
    #[arg(long)]
    pub keep_archive: bool,
}

#[derive(Args)]
pub struct Replace {
    /// Replace files that already exist in the destination folder. They are
    /// moved into a .hatchzip-replaced folder there and deleted when the
    /// extraction completes
    #[arg(long)]
    pub replace: bool,
    /// Keep files that already exist in the destination folder. The
    /// archive's copies of them are extracted and then discarded, so when
    /// the archive is removed, they are not kept anywhere
    #[arg(long, conflicts_with = "replace")]
    pub skip_existing: bool,
}

#[derive(Args, Clone)]
pub struct Secret {
    /// Password for an encrypted archive. If omitted, HatchZip prompts for it
    /// with hidden input, which is preferred: this value is visible to other programs
    #[arg(
        short,
        long,
        env = "HATCHZIP_PASSWORD",
        hide_env_values = true,
        value_name = "PASSWORD"
    )]
    pub password: Option<String>,
}

#[derive(Args)]
pub struct Space {
    /// Disk space reserved during extraction, so the disk never fills completely
    #[arg(long, value_name = "SIZE", default_value = "2GB", value_parser = parse_size)]
    pub keep_free: u64,
}

/// Sizes like `500MB`, `2GB` or `1.5TB`, in powers of 1000 to match what
/// HatchZip prints.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num
        .parse()
        .map_err(|_| format!("'{s}' is not a valid size, such as 500MB or 2GB"))?;
    let mult = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1.0,
        "K" | "KB" => 1e3,
        "M" | "MB" => 1e6,
        "G" | "GB" => 1e9,
        "T" | "TB" => 1e12,
        _ => return Err(format!("unknown unit in '{s}'. Use B, KB, MB, GB or TB")),
    };
    let bytes = num * mult;
    // Saturating to u64::MAX would overflow every space check that adds
    // the value, so a size that does not fit one is refused here.
    if bytes >= u64::MAX as f64 {
        return Err(format!("'{s}' is too large a size"));
    }
    Ok(bytes as u64)
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn command_line_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn sizes_parse() {
        assert_eq!(parse_size("0"), Ok(0));
        assert_eq!(parse_size("500MB"), Ok(500_000_000));
        assert_eq!(parse_size("2gb"), Ok(2_000_000_000));
        assert_eq!(parse_size("1.5 TB"), Ok(1_500_000_000_000));
        assert!(parse_size("ten").is_err());
        assert!(parse_size("5PB").is_err());
        // A value that saturates would overflow every space check that
        // adds it, so it is refused here instead.
        for absurd in ["18446744073709551615", "99999999999999999999999", "19EB"] {
            assert!(parse_size(absurd).is_err(), "{absurd}");
        }
    }
}
