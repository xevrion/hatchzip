//! Command line definition. Also the source of the shell completions and the
//! man page, so the three never disagree.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use clap::{Args, Parser, Subcommand, ValueHint};
use clap_complete::Shell;
use hatchzip_core::archive::names::NameEncoding;
use hatchzip_core::sha256::Sha256Sum;
use hatchzip_core::writers::Writers;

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
xz-compressed tar (.tar.xz, .txz), zstd-compressed tar (.tar.zst, .tzst), a single file \
compressed with xz, zstd, gzip or bzip2 (.img.xz, .iso.zst, .sql.gz, .bz2), split archives (.001, .002, ...) of any of those, \
native split ZIP (.z01, .z02, ..., .zip)",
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
  hatchzip extract --parts C:\\Dl\\game.7z.001 E:\\More\\game.7z.003
                                       Extract a split archive whose parts are on several
                                       drives; each part is freed on its own drive
  hatchzip extract patch.zip -o Game --replace
                                       Extract over an existing folder, replacing its files
  hatchzip extract a.zip b.7z c.tar.gz Extract several archives, one after another
  curl -L URL | hatchzip extract - -o src
                                       Extract a tar or compressed tar from a pipe; the
                                       archive is never stored on disk
  hatchzip extract game.zip --only docs --only bin/tool.exe
                                       Extract only those entries, keeping game.zip
  hatchzip extract game.zip --only '**/*.txt' --exclude 'docs/**'
                                       Extract the .txt files outside docs, keeping game.zip
  hatchzip extract big.zip --verify-first --keep-free 10GB
  hatchzip extract old.zip --skip-damaged
                                       Save what decodes of damaged entries as NAME.damaged
  hatchzip extract partial.zip --salvage
                                       Recover the complete entries of a cut-off ZIP
  hatchzip list old.zip --name-encoding cp932
                                       Read names not marked as UTF-8 as Shift-JIS
  hatchzip test game.7z                Verify every entry without writing files
  hatchzip restore game.zip            Restore a partially extracted archive
  hatchzip cleanup Downloads           List the archives that are already extracted, each
                                       compared byte for byte with its files
  hatchzip pack old-site --keep-source Pack a folder into old-site.zip; the folder is kept
  hatchzip pack old-site --remove-sources --check
                                       Show what packing in place would do and need
  hatchzip pack old-site --remove-sources
                                       Pack a folder there is no room to copy: each file is
                                       removed once it is safely in the archive
  hatchzip pack --restore old-site.zip Stop such a pack and put the files back
  hatchzip pack --finish old-site.zip  Stop such a pack where it is; nothing more is removed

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
  1    failure (progress, if any, is saved), including a disk that fills or a damaged
       entry found during an extraction
  2    invalid command line
  3    not enough free space. This run changed nothing; a resumed extraction keeps
       its saved progress. With pack --remove-sources, a disk that fills during the
       run leaves the batches before it packed and their files removed from the
       folder: that progress is saved, and the same command goes on once space is free.
       extract - keeps the files it wrote before the one that did not fit
  4    the archive is damaged, found by check, test or the checks before an extraction
       starts; nothing was removed. extract - also exits 4 when the stream ends early
       or does not decode, keeping the files before that point
  5    the archive is password protected and no correct password was provided
  6    the extraction completed, but with --skip-damaged it went past damaged entries,
       which are listed and were not extracted whole; with --salvage, entries were lost
       or the archive ends before its index
  130  paused with Ctrl+C or declined an edit. For edit, list the ZIP before retrying.
       Resume an extraction with the same command (cleanup starts over)
With several archives, the status is that of the first archive that did not succeed.

Encrypted archives (ZIP with ZipCrypto or AES, 7z with AES): HatchZip prompts for \
the password, or takes it from --password, the HATCHZIP_PASSWORD environment \
variable, the first line of the file named by --password-file, or the first line of \
standard input with --password-stdin; only one of these can be given. The password is \
verified on one file before the archive is modified. With several archives, a password \
typed at the prompt is tried first on each next encrypted archive, and the prompt comes \
back only if it does not open one. It is kept in memory only and never stored, so \
resuming an interrupted extraction prompts again. With --saved-passwords, the passwords \
saved with `hatchzip passwords add` in the system's password store are tried before the \
prompt, each checked the same way.";

// Each subcommand's own examples, in the same layout as AFTER_LONG_HELP:
// the command, then what it does from column 40, or on the next line when
// the command is longer.
const EDIT_EXAMPLES: &str = "\
Examples:
  hatchzip edit photos.zip --add cover.jpg=album/cover.jpg
                                       Add cover.jpg inside the album folder
  hatchzip edit photos.zip --remove old.jpg --dry-run
                                       Preview the removal without changing the ZIP
  hatchzip edit photos.zip --rename draft.jpg=final.jpg
                                       Rename an entry and verify the new ZIP before replacement";

const WATCH_EXAMPLES: &str = "\
Examples:
  hatchzip watch Downloads             Extract completed downloads and keep the archives
  hatchzip watch Downloads --once      Record changes and process ready archives on a timer
  hatchzip watch Downloads -o Unpacked --settle 60
                                       Wait a minute and use one folder per archive";

const EXTRACT_EXAMPLES: &str = "\
Examples:
  hatchzip extract game.zip            Extract to ./game, removing game.zip during extraction
  hatchzip extract game.zip -o Games --keep-archive
                                       Extract into Games and keep game.zip unchanged
  hatchzip extract game.zip --yes --wait-for-space=30m
                                       Do not ask, and if the disk fills, wait up to 30
                                       minutes for space before giving up";

const CHECK_EXAMPLES: &str = "\
Examples:
  hatchzip check game.zip              Show the space plan without modifying anything
  hatchzip check game.zip --keep-archive
                                       Show whether a standard extraction fits
  hatchzip check game.zip --json --keep-free 500MB
                                       Print the plan as JSON, keeping 500 MB free";

const LIST_EXAMPLES: &str = "\
Examples:
  hatchzip list game.zip               List the entries, with their sizes
  hatchzip list game.zip --json        Print the entries as JSON
  hatchzip list old.zip --name-encoding cp932
                                       Read names not marked as UTF-8 as Shift-JIS";

const TEST_EXAMPLES: &str = "\
Examples:
  hatchzip test game.7z                Verify every entry without writing files
  hatchzip test a.zip b.7z c.tar.gz    Verify several archives, one after another
  hatchzip test secret.zip --password-file pw.txt
                                       Take the password from the first line of pw.txt";

const CLEANUP_EXAMPLES: &str = "\
Examples:
  hatchzip cleanup                     Check the archives in the current folder
  hatchzip cleanup Downloads --into Games
                                       Also look for their contents in Games
  hatchzip cleanup game.zip --json     Check one archive and print the result as JSON";

const PASSWORDS_EXAMPLES: &str = "\
Examples:
  hatchzip passwords add               Save a password, typed with hidden input
  hatchzip passwords list --count      Print how many passwords are saved
  hatchzip extract game.rar --saved-passwords
                                       Try the saved passwords before asking for one
  hatchzip passwords clear             Remove every saved password";

const RESTORE_EXAMPLES: &str = "\
Examples:
  hatchzip restore game.zip            Make a partially extracted game.zip a standard
                                       archive again
  hatchzip restore game.zip -o Games   The same, for an extraction started with -o Games";

const PACK_EXAMPLES: &str = "\
Examples:
  hatchzip pack old-site --keep-source Pack a folder into old-site.zip; the folder is kept
  hatchzip pack dump.sql --keep-source --format zst
                                       Write dump.sql.zst and keep dump.sql
  hatchzip pack old-site --keep-source --format 7z
                                       Pack old-site.7z with one block per non-empty file
  hatchzip pack old-site --keep-source --format 7z --encrypt
                                       Pack old-site.7z encrypted with a password
  hatchzip pack old-site --keep-source --level 9 -o site.zip
                                       Pack it into site.zip, compressing as much as possible
  hatchzip pack old-site --remove-sources --check
                                       Show what packing in place would do and need
  hatchzip pack old-site --keep-source --encrypt
                                       Pack it with every file protected by a password";

const CONVERT_EXAMPLES: &str = "\
Examples:
  hatchzip convert game.7z             Turn game.7z into game.zip next to it, removing game.7z
  hatchzip convert game.tar.gz --check Show what converting would need, without changing anything
  hatchzip convert game.rar --store -o /data/game.zip
                                       Convert it into an uncompressed /data/game.zip
  hatchzip convert secret.7z --encrypt Convert an encrypted archive into a ZIP with a password
  hatchzip convert game.7z --restore   Stop a conversion for good and get the files back";

const COMPLETIONS_EXAMPLES: &str = "\
Examples:
  hatchzip completions zsh > _hatchzip Write the zsh completion script to _hatchzip
  hatchzip completions bash > hatchzip.bash
                                       Write the bash completion script to hatchzip.bash";

const MAN_EXAMPLES: &str = "\
Examples:
  hatchzip man > hatchzip.1            Write the man page to hatchzip.1
  hatchzip man > ~/.local/share/man/man1/hatchzip.1
                                       Install it for the current user";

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
    /// Edit a single ZIP, replacing it only after verifying the new copy
    #[command(after_long_help = EDIT_EXAMPLES)]
    Edit(Edit),
    /// Extract completed downloads in a folder, always keeping archives
    #[command(after_long_help = WATCH_EXAMPLES)]
    Watch(Watch),
    /// Extract an archive, removing it progressively
    #[command(
        visible_alias = "x",
        after_long_help = EXTRACT_EXAMPLES,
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
            With --wait-for-space, an extraction that has started and then runs out of space \
            (or is resumed with too little) prints how much more is needed and waits, \
            checking the free space every few seconds, and resumes when it is there, exactly \
            as running the same command again would. It gives up when one wait has lasted the time given, \
            1 hour by default, and exits as it would without the option. Ctrl+C stops \
            waiting; the progress stays saved. A fresh extraction whose plan does not fit \
            still exits with status 3 at once.\n\n\
            Several archives are extracted one after another. The space for each one is \
            checked just before it starts, and the first one that does not complete stops \
            the run.\n\n\
            With --parts, the archives given are the parts of one split archive (.7z.001, \
            .zip.001, .z01 and .zip, or RAR volumes) whose parts are in different folders or \
            on different drives, in any order. The first part must be among them; a part not \
            given is found by name next to the first part or next to a part given. A part \
            found nowhere, or found twice, stops the run before anything is modified. Each \
            part is freed on its own drive as the extraction passes it, and the space check \
            counts only what is freed on the destination's drive. Progress files stay next to \
            the first part, and a resume uses the parts where the run found them, with or \
            without --parts. A compressed tar split across folders is refused.\n\n\
            With --nested, once the archives given are done, the files each one wrote are \
            checked by name and signature for archives, and those are extracted too, each in \
            its own folder next to it. One level only: archives inside those are not scanned. \
            A split set counts once, by its first volume, and only names with an archive \
            extension are considered, so a .jar or a .docx is left alone. A bare .xz, .zst, .gz or \
            .bz2 is left alone; a .tar.xz and the like must hold a tar.\n\n\
            With --sha256, the archive is read once in full before anything is modified, and \
            the run stops with nothing changed if its SHA-256 differs from the one given, \
            which usually means a partial or different download. For a single file it is the \
            file's hash; for a split set it is the hash of all volumes joined in order, as \
            `cat game.7z.* | sha256sum` gives it. An extraction that is being resumed has \
            already cut the archive, so its hash can no longer match: the check is skipped \
            with a note.\n\n\
            Without --sha256, a checksum file next to the archive is used the same way when \
            it lists the archive by name. These are looked for in order, and the first that \
            lists the archive is used: ARCHIVE.sha256, ARCHIVE.sha512, then SHA256SUMS, \
            sha256sums.txt, SHA256SUMS.txt and sha256sums, then SHA512SUMS, sha512sums.txt, \
            SHA512SUMS.txt and sha512sums. Lines are as sha256sum or sha512sum writes them \
            (`HEX  NAME`, `HEX *NAME`, or `SHA256 (NAME) = HEX` as with --tag; ARCHIVE.sha256 \
            and ARCHIVE.sha512 may hold the hash alone), and each hash is read as SHA-256 or SHA-512 by its length. For a split \
            set, a line for a volume is that volume's hash, and a line for the name without \
            the volume number (game.7z for game.7z.001) is the hash of all volumes joined, \
            which game.7z.sha256 or game.7z.sha512 may also hold, each looked for right after \
            the first volume's file of the same kind. Volumes the file does not list are not \
            checked. The file can only stop a run: nothing else is skipped because it \
            matched. --no-checksum-file turns this off.\n\n\
            Whatever the options, a new extraction also checks an .sfv file next to the \
            archive, named after it (ARCHIVE.sfv, or its name with the last one or two \
            extensions replaced by .sfv, as game.sfv for game.part1.rar) and listing one of \
            its volumes. The run stops with nothing modified if a volume of the set it lists \
            is missing, if one of the archive's volumes is not in it, or if a volume's CRC-32 \
            differs.\n\n\
            With --only, only the entries given, and everything inside the folders among \
            them, are extracted, with paths as list shows them. A path may hold wildcards: * \
            and ? match within one name, and ** matches any number of folders, so '*.txt' is \
            the .txt files at the top and '**/*.txt' those in every folder. Folders are \
            separated by /, matching is case-sensitive, [ and ] are plain characters, and * \
            and ? cannot be escaped. --exclude leaves out what its paths match, from \
            everything or from what --only picks. Quote patterns so the shell does not expand \
            them. An --only pattern that matches nothing is refused before anything is \
            written; an --exclude that matches nothing is noted. The archive is kept, as with --keep-archive, \
            which --only and --exclude imply: the entries left out remain in it. A hard link \
            given brings its target along. An interrupted extraction resumes with the same \
            entries.\n\n\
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
            same byte in the same way. That rules out a fault that does not repeat on a second \
            read, including a misread the operating system's cache kept: on a local drive \
            the second pass reads the archive from the disk, past the cache. On a network \
            share, a FUSE or overlay file system, or where the system refuses to read past \
            its cache, it cannot, so an entry that fails there stops the run with nothing \
            cut. It does not rule out a failing drive that returns the same wrong bytes \
            every time.\n\n\
            It covers ZIP entries that are stored or deflated, and 7z blocks that are stored \
            or in LZMA, LZMA2, bzip2, Deflate or PPMd, with or without a BCJ or Delta filter. \
            Other methods are never taken for damaged, and stop the extraction as without it. \
            A tar has no checksums to find damage with. A compressed tar, a RAR archive and an \
            encrypted archive refuse it, and it cannot be combined with --replace, \
            --skip-existing or --keep-both. Damage to the archive's index or headers is refused before \
            anything is extracted, as without it.\n\n\
            With --salvage, a ZIP whose index (central directory) is missing or damaged, such \
            as a download that stopped early, is read from the front, entry by entry, instead \
            of being refused. Stored, Deflate, Bzip2 and Zstandard entries are written only \
            when complete and their CRC-32 and sizes match. If the header omits the sizes, \
            they are checked against the data descriptor after the entry. \
            Entries that are cut off, damaged, encrypted or in another method are skipped and \
            listed, on screen and in hatchzip-damaged-entries.txt in the output folder, and \
            the run exits with status 6; so does a run on an archive that ends before its \
            index, since entries stored after the end cannot be named. The archive is only \
            read, never modified, and nothing in the output folder is replaced. Names that \
            would leave the output folder are refused as in any extraction.\n\n\
            With - as the archive, a tar, .tar.gz, .tar.bz2, .tar.xz or .tar.zst is read from \
            standard input and each entry is written as it arrives, as in `curl -L URL | \
            hatchzip extract -`, so the archive is never stored on disk. HatchZip itself does \
            not use the network. The format is told from the first bytes. Without -o the \
            files go into the current folder. A ZIP or 7z keeps its index at its end, which \
            a pipe delivers last, so it is refused with nothing written: save it to a file \
            and extract that. A pipe cannot be resumed and nothing of it is journaled. Each \
            file is flushed before it gets its own name, so a file under its own name is \
            always whole: on Linux it has no name at all until then, elsewhere it is written \
            under its name plus .hatchzip-pipe and renamed. Anything already at an \
            entry's path is kept as it is and listed at the end. A run that stops leaves the \
            files it finished, and running the same command again reads the whole stream \
            again and adds only what is missing. The size of a stream is not known before it \
            ends, so there is no space plan: before each file, its size from the tar header \
            plus --keep-free is checked against the free space, and the run stops with \
            status 3 at the first file that does not fit, or when the disk fills while one is \
            written, keeping the files before it. A stream that ends before the tar's end \
            marker, or whose compression does not decode to its end, exits with status 4. It \
            takes no other archive and none of --parts, --keep-archive, --replace, --keep-both, \
            --only, --exclude, --nested, --verify-first, --sha256, --skip-damaged, --salvage, \
            --wait-for-space, --writers, --progress-json, a password, --saved-passwords, \
            --name-encoding or --rename-trailing.\n\n\
            With --rename-trailing, trailing spaces and dots at the end of any entry or folder \
            name are replaced with _ (one _ per trailing character), so archives such as Google \
            Takeout can be extracted on Windows. Entry paths and hard link targets are renamed; \
            symbolic link targets are left unchanged. --only and --exclude match the renamed \
            names. Every resulting name is checked for clashes before anything is modified, and \
            the journal remembers the renamed paths so resuming uses the same names with or \
            without the flag."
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
        /// Read the whole archive first and stop, with nothing modified, unless its
        /// SHA-256 is HEX. For a split set, the hash of all volumes joined in
        /// order. Skipped when resuming. Takes one archive
        #[arg(long, value_name = "HEX")]
        sha256: Option<Sha256Sum>,
        /// Do not look for ARCHIVE.sha256, ARCHIVE.sha512, SHA256SUMS,
        /// sha256sums.txt, SHA512SUMS, sha512sums.txt and the like next to the
        /// archive, which is otherwise checked like --sha256 when it lists the
        /// archive. An .sfv file is still checked
        #[arg(long)]
        no_checksum_file: bool,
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
        /// shows it. Takes wildcards: * and ? within one name, ** for any
        /// number of folders. Repeat for several. Implies --keep-archive
        #[arg(long, value_name = "PATH", conflicts_with = "nested")]
        only: Vec<PathBuf>,
        /// Leave out the entries this path or pattern matches, as --only
        /// takes them. Repeat for several. Implies --keep-archive
        #[arg(long, value_name = "PATTERN", conflicts_with = "nested")]
        exclude: Vec<PathBuf>,
        /// Go past damaged entries instead of stopping: save what decodes of
        /// each as NAME.damaged and continue. Their bytes are removed from the
        /// archive like the rest, so no other program can try them again
        #[arg(long, conflicts_with_all = ["replace", "skip_existing", "keep_both"])]
        skip_damaged: bool,
        /// Recover the complete entries of a ZIP whose end is missing or
        /// whose index is damaged, such as a download that stopped early.
        /// The archive is only read, as with --keep-archive
        #[arg(
            long,
            conflicts_with_all = [
                "replace",
                "skip_existing",
                "keep_both",
                "skip_damaged",
                "only",
                "exclude",
                "nested",
                "verify_first",
                "sha256",
                "no_checksum_file",
                "wait_for_space",
                "password",
                "password_file",
                "password_stdin",
                "saved_passwords",
                "name_encoding",
                "rename_trailing",
            ]
        )]
        salvage: bool,
        /// Replace trailing spaces and dots in entry and folder names with _
        /// (needed on Windows for archives such as Google Takeout). --only and
        /// --exclude match the renamed names. Clashes are refused before the
        /// archive is modified, and a resumed run remembers the renamed paths
        #[arg(long)]
        rename_trailing: bool,
        /// When the disk fills during a run, wait for free space and resume
        /// instead of exiting. Give a time limit as `=30m`, `=2h` or seconds
        /// [default: 1h]. Ctrl+C stops waiting; the run stays resumable
        #[arg(
            long,
            value_name = "DURATION",
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "1h",
            value_parser = parse_duration
        )]
        wait_for_space: Option<std::time::Duration>,
        /// Threads that write files of 1 MiB or more when one decoder hands
        /// them over in turn, as in a solid 7z block, a compressed tar or a
        /// RAR: auto, off, or
        /// 2 to 16. auto, the default, is 4 on Android's primary shared
        /// storage and off elsewhere
        #[arg(long, value_name = "N")]
        writers: Option<Writers>,
        /// Write progress as JSON lines on standard output, for a program
        /// that runs HatchZip (docs/embedding.md). Everything else goes to
        /// standard error. Requires --yes
        #[arg(long, requires = "yes", conflicts_with = "salvage")]
        progress_json: bool,
    },
    /// Show the space plan for an archive without modifying it
    #[command(
        visible_alias = "c",
        after_long_help = CHECK_EXAMPLES,
        long_about = "Show the space plan for an archive without modifying it.\n\n\
            available is the free space on the destination drive. standard extraction needs \
            is what any other extractor needs: room for every extracted file while the whole \
            archive stays.\n\n\
            required is the peak: the most free space the extraction needs at any one moment. \
            In place, space is released from the archive as entries are extracted, so the peak \
            is usually close to the largest entry or solid block, not the whole archive. The \
            reserved amount in brackets is --keep-free (2GB by default), space left free on top \
            of the peak so the disk never fills completely.\n\n\
            When the peak plus the reserve fits in the available space, the plan ends with \
            available after, the free space once the extraction is finished, and the exit status \
            is 0. When it does not fit, it ends with \"Insufficient disk space\", how much more \
            is required, and exit status 3. Free up space or lower --keep-free.\n\n\
            --keep-archive shows the plan for an extraction that keeps the archive: required is \
            then room for every extracted file, as for any other extractor. Without it, a note \
            says when there is also enough space to keep the archive.\n\n\
            Some archives are refused in place: check stops with an error that names the reason, \
            for example a solid RAR, a .tar.xz or .tar.zst compressed as one block, or an archive \
            with another hard link. Nothing is modified. Such an archive can still be extracted with \
            --keep-archive, and check --keep-archive shows its plan."
    )]
    Check {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        keep: Keep,
        #[command(flatten)]
        replace: Replace,
        #[command(flatten)]
        space: Space,
        /// Replace trailing spaces and dots in entry and folder names with _
        /// (needed on Windows for archives such as Google Takeout). Clashes
        /// are refused before the archive is modified
        #[arg(long)]
        rename_trailing: bool,
        /// Emit the space plan as JSON
        #[arg(long)]
        json: bool,
    },
    /// List the entries of an archive
    #[command(visible_alias = "l", after_long_help = LIST_EXAMPLES)]
    List {
        /// The archive, or any part of a split archive. Several can be given
        #[arg(required = true, value_name = "ARCHIVE", value_hint = ValueHint::FilePath)]
        archives: Vec<PathBuf>,
        #[command(flatten)]
        secret: Secret,
        /// Replace trailing spaces and dots in entry and folder names with _
        /// when listing entries
        #[arg(long)]
        rename_trailing: bool,
        /// Look inside archives without extracting (default depth 3, maximum 8)
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "3",
            value_name = "DEPTH", value_parser = clap::value_parser!(u8).range(1..=8))]
        nested: Option<u8>,
        /// Also look inside DOCX, XLSX, JAR, APK and EPUB files (implies --nested)
        #[arg(long)]
        nested_all: bool,
        /// Emit the archive inventory as JSON
        #[arg(long)]
        json: bool,
    },
    /// Verify every entry of an archive without writing files
    #[command(visible_alias = "t", after_long_help = TEST_EXAMPLES)]
    Test {
        /// The archive, or any part of a split archive. Several can be given
        #[arg(required = true, value_name = "ARCHIVE", value_hint = ValueHint::FilePath)]
        archives: Vec<PathBuf>,
        #[command(flatten)]
        secret: Secret,
        /// Replace trailing spaces and dots in entry and folder names with _
        /// before checking names
        #[arg(long)]
        rename_trailing: bool,
    },
    /// Find archives that are already extracted, by comparing every byte
    #[command(
        after_long_help = CLEANUP_EXAMPLES,
        long_about = "Find archives that are already extracted, by comparing every byte.\n\n\
            For every archive in the folder, whatever program extracted it, HatchZip looks \
            for its contents and compares each entry, decoded from the archive, byte for byte \
            with the file on disk. An archive is listed as identical only when every entry \
            passed. Nothing is modified and nothing is removed.\n\n\
            In a folder, the archives directly inside it are checked, not those in folders \
            below. They are told by name, as extract --nested does, so a .jar, a .docx or a \
            bare .gz is left alone; an archive given by its path is always checked. The \
            contents are looked for in the folder extract would use (game for game.zip), then \
            in the archive's own folder, then in each --into folder and the folder named after \
            the archive inside it. When a file is missing or has another size, the archive is \
            reported as different without being decoded.\n\n\
            Files besides the archive's own do not matter. A file changed since it was \
            extracted makes the archive different: the archive may be the only original copy. \
            Not compared, and gone with the archive if it is removed: times, permissions, \
            owners, access control lists and comments.\n\n\
            Archives made on a Mac can hold ._ files, which carry extended attributes and \
            resource forks. Apple's extractors turn them back into attributes, so they are not \
            on disk as files. An archive identical but for those is listed on its own: what \
            they hold was not compared.\n\n\
            Skipped with a reason: an archive or files that are only in the cloud (reading them \
            would download them), an archive changed within the last minute or with a partial \
            download next to it, one HatchZip is extracting, a link, one with another hard \
            link, an encrypted one no password given opens, a damaged one, one that holds data \
            besides the files it lists, a tar with extended attributes in its headers, and \
            anything that changes while it is compared. An .iso and an .rpm are always skipped: \
            HatchZip can't tell what all of their bytes are.\n\n\
            When one archive is among the files another was compared with, only the larger one \
            counts as space to free: the other one is then the copy that stays.\n\n\
            A comparison decodes the whole archive and reads every extracted file, and a \
            compressed tar is decoded once more to list it. Ctrl+C stops at once. The exit \
            status is 0 whatever was found, 1 when a path cannot be read and 130 when stopped.",
        // The shared texts speak of a prompt, which cleanup has none of.
        mut_arg("password", |a| a.help(
            "Password to try on every encrypted archive, which is skipped when none given \
             opens it. Visible to other programs, unlike --password-file. The \
             HATCHZIP_PASSWORD environment variable is read when no password option is given"
        )),
        mut_arg("password_stdin", |a| a.help(
            "Read the password from the first line of standard input"
        )),
        mut_arg("saved_passwords", |a| a.help(
            "Also try the passwords saved with `hatchzip passwords add`"
        ))
    )]
    Cleanup {
        /// Folders to look in, and archives to check. The current folder if
        /// none is given
        #[arg(value_name = "PATH", value_hint = ValueHint::AnyPath)]
        paths: Vec<PathBuf>,
        /// Also look for the contents in this folder. Can be given several
        /// times
        #[arg(long, value_name = "FOLDER", value_hint = ValueHint::DirPath)]
        into: Vec<PathBuf>,
        #[command(flatten)]
        secret: Secret,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Restore a partially extracted archive to a standard archive
    #[command(
        after_long_help = RESTORE_EXAMPLES,
        long_about = "Restore a partially extracted archive to a standard archive.\n\n\
            An interrupted extraction leaves the archive containing only the entries not yet \
            extracted, with its index saved alongside, so only HatchZip can open it. restore \
            appends a new index for those entries, so 7-Zip, WinRAR, unzip and tar can open it \
            again. No data is moved; only the space for the new index is required. Files \
            already extracted remain in the destination folder. If restore is interrupted, run \
            it again, or run extract to resume the extraction instead.\n\n\
            An extraction started with --keep-archive never modified the archive, so restore \
            only discards its progress.\n\n\
            A RAR archive made with encrypted file names needs its password, taken as extract \
            takes it, to list what is left and to encrypt the new end header like its other \
            headers. The password is checked before anything is written and is never stored."
    )]
    Restore {
        /// The partially extracted archive, or any part of a split archive
        #[arg(value_hint = ValueHint::FilePath)]
        archive: PathBuf,
        /// The destination folder the extraction was started with, if it was
        /// not the default one
        #[arg(short, long, value_name = "DIR", value_hint = ValueHint::DirPath)]
        output: Option<PathBuf>,
        /// Password of a RAR archive with encrypted file names. If omitted,
        /// HatchZip prompts for it with hidden input, which is preferred: this
        /// value is visible to other programs. The HATCHZIP_PASSWORD
        /// environment variable is read when no password option is given
        #[arg(
            short,
            long,
            value_name = "PASSWORD",
            conflicts_with_all = ["password_file", "password_stdin"]
        )]
        password: Option<String>,
        /// Read the password from the first line of this file. On Linux and
        /// macOS a file that every user can read is refused (chmod 600 it)
        #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath, conflicts_with = "password_stdin")]
        password_file: Option<PathBuf>,
        /// Read the password from the first line of standard input. HatchZip
        /// then never prompts for one, so a wrong password ends the run with
        /// status 5
        #[arg(long)]
        password_stdin: bool,
        /// Try the passwords saved with `hatchzip passwords add` before
        /// prompting, as extract does
        #[arg(long)]
        saved_passwords: bool,
    },
    /// Pack a folder into ZIP or 7z, or compress one file with Zstandard
    #[command(
        after_long_help = PACK_EXAMPLES,
        group(clap::ArgGroup::new("restore_or_finish").args(["restore", "finish"])),
        long_about = "Pack a folder into a new archive (ZIP by default) or compress one file with \
            Zstandard. One of --keep-source and --remove-sources is required.\n\n\
            Several files or folders of one folder go into one archive, each at its top level, \
            when they are named together with -o; the folder they are in stays. A symbolic link \
            named alone is followed and the folder it leads to is packed; one named among \
            several is packed as the link it is.\n\n\
            With --keep-source the folder is kept unchanged, so free space is required for the \
            whole archive. With --remove-sources each file is removed from the folder once it \
            is safely in the archive, so a folder larger than the free space can be packed: \
            free space is required for the largest file, the archive's index and the journal. \
            Neither is a backup: one archive on the same disk as its files is one copy of \
            them, and with --remove-sources it is the only copy.\n\n\
            With --format zst, give one regular file and --keep-source. The output is a \
            .zst stream of independent checksummed frames. It holds the bytes of the file, \
            without its name or metadata. Encryption is not supported.\n\n\
            With --format 7z, use --keep-source. Each non-empty file gets its own LZMA2 \
            block so extraction can free its space as it goes. Empty files and folders are \
            kept. Links, --store, --level and --remove-sources require ZIP. A password \
            encrypts every block and the index with AES-256, so names, sizes, modes and \
            times need the password too.\n\n\
            In a ZIP every file, folder and symbolic link becomes an entry, with its \
            path relative to the folder, its modification time and its Unix permissions. Files \
            are compressed with deflate, or stored with --store; a file deflate would make \
            larger is stored. ZIP64 is used where a file, the archive or the number of entries \
            needs it. Before the archive gets its name its index is read back with HatchZip's \
            own reader, so it extracts in place like any other ZIP; 7-Zip, unzip and bsdtar \
            open it too.\n\n\
            --keep-source writes the archive under its name plus .hatchzip-pack-part, flushes \
            it, reads its index back, and only then renames it, so an interrupted run never \
            leaves a partial archive under the name given; the next run removes the leftover. \
            An existing file is never overwritten. When writing a ZIP with --keep-source, \
            HatchZip skips files that change while they are packed or cannot be read. It \
            packs the rest, lists the skipped files at the end and exits with status 1.\n\n\
            --remove-sources works in batches sized to the free space. A batch of files is \
            compressed into <archive>.hatchzip-packing and flushed to disk; every entry of it \
            is read back, decoded and compared byte for byte with its file, read again; the \
            journal <archive>.hatchzip-pack records the batch; and only then are its files \
            removed, each only if it is still the file that was compared. So every file is \
            read twice. Files are removed directly, not moved to the trash. When everything \
            is packed, the index is written, the archive gets its name, and the folders left \
            empty are removed. After Ctrl+C, a crash or a full disk, run the same command \
            again: it resumes from the journal, and compares each file a batch had not yet \
            removed with the archive before removing it. A file that changes while it is \
            packed, cannot be read, or that another program holds open on Windows is left in \
            the folder and listed at the end. The exit status is then 1, as it is for a file \
            --keep-hard-links kept: 0 only says the folder went into the archive whole. \
            Outside a terminal --yes is required; in one, the folder's name is typed to \
            confirm, or the archive's name for several items.\n\n\
            --restore stops such a pack for good: the archive is completed with the files \
            packed so far and extracted in place back into the folder. Give it the archive's \
            name. If it is interrupted, run it again. A file that is in the folder where the \
            archive has one is never deleted or written over: if it is not byte for byte the \
            archive's, it keeps its name and the archive's copy is put next to it with a \
            number added.\n\n\
            --finish stops such a pack where it is and removes nothing more: the archive \
            becomes a normal ZIP of the files packed so far, and whatever is still in the \
            folder stays there.\n\n\
            A resume removes files, so it only follows a journal that this computer recorded \
            starting, in the profile of whoever started it. When that record is gone (the \
            drive moved to another computer, another user, a profile that was reset), \
            --finish still works, and so does --restore with --into <folder>, which names the \
            folder to put the files back into. Neither deletes, writes over or changes anything \
            already in a folder: --restore --into only adds the archive's files, and sets \
            permissions and times only on folders it creates. If the folder was moved, \
            --finish --into <folder> names where it is now.\n\n\
            Refused before anything is written: an archive inside the folder, a drive's root, \
            a mount point, system folders and the home folder taken whole, or a folder holding \
            one of them, another drive mounted inside the folder, devices, pipes and sockets, \
            junctions and other reparse points, cloud placeholders, names that are not valid \
            Unicode, names with a backslash or a colon, names extraction would refuse on this \
            system, and HatchZip's own progress files. ZIP stores a symbolic link as a link, \
            without following it. Links outside the folder are stored too and \
            listed. With --keep-source, hard links are packed as separate files.\n\n\
            --remove-sources also refuses, before anything is touched: an archive on another \
            drive than the folder, a folder on a network or FUSE file system, on FAT or exFAT, \
            on Windows on anything but NTFS and ReFS, or inside a cloud-synced folder it can \
            tell, files with other hard links (--keep-hard-links packs them and keeps them), \
            files, folders and links, the folder itself included, with extended attributes \
            (resource forks, Finder tags and comments, the mark of a downloaded file), access \
            control lists, file flags, Windows attributes or alternate data streams, which a \
            ZIP does not hold (--drop-metadata packs them without, and says how many items \
            lose what), files that take much less room on disk than they hold \
            (--allow-sparse), names in one folder that differ only in case where extraction \
            would refuse them, and too little free space for the largest file. Never kept, \
            for any file: creation and access times, the fraction of a second of a \
            modification time, and owners and groups; setuid, setgid and sticky bits are not \
            set again. The folder's own permissions and time come back with --restore, not \
            with a later extraction, which makes the folder anew.\n\n\
            Not guaranteed: on Linux and macOS another program can write to a file while it \
            is packed; a change that alters the file's size or times is noticed and the file \
            kept, a change that alters neither is not. A flush is as good as the drive's own \
            promise that the data is on it.\n\n\
            --encrypt protects every file with a password: in a ZIP each file is a WinZip \
            AES-256 (AE-2) entry, the encryption 7-Zip and WinZip write for ZIP, which \
            HatchZip and 7-Zip open; in a 7z archive every block and the index are AES-256 \
            encrypted, which 7-Zip and HatchZip open. ZIP names, link targets, sizes and \
            times stay readable, as in any encrypted ZIP; a 7z archive encrypts its names \
            and metadata too. The password is \
            asked twice on a terminal, or taken from --password, --password-file, \
            --password-stdin or the HATCHZIP_PASSWORD environment variable, as extract takes \
            one; giving it any of the first three ways implies --encrypt. With \
            --remove-sources each entry is decrypted with the password and compared with its \
            file before the file is removed. The password is never stored: the journal only \
            says the pack encrypts, so resuming the pack or putting the files back with \
            --restore asks for it again, and a password that does not decrypt a file already \
            packed is refused before anything is changed. Before the first encrypted entry is written, a new password \
            is requested twice. An unfinished encrypted batch needs the original password.\n\n\
            --check prints what would be packed and the space required, and writes nothing."
    )]
    Pack {
        /// The folder to pack, or a single file for zst. With --restore or --finish, the archive of
        /// the pack to stop
        #[arg(value_name = "PATH", value_hint = ValueHint::AnyPath)]
        folder: PathBuf,
        /// More files or folders in the same folder as PATH, packed with it
        /// into one archive, each at its top level. A symbolic link among
        /// several is packed as a link; PATH alone is followed. Requires -o
        #[arg(value_name = "ITEM", value_hint = ValueHint::AnyPath)]
        more: Vec<PathBuf>,
        /// Archive format. 7z and zst require --keep-source. zst takes one regular file
        #[arg(long, default_value = "zip", value_parser = ["zip", "7z", "zst"])]
        format: String,
        /// The archive to create [default: the source name plus .zip, .7z or .zst, next to it]
        #[arg(short, long, value_name = "ARCHIVE", value_hint = ValueHint::FilePath)]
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
        /// Keep the source and write a new archive next to it
        #[arg(long, conflicts_with = "remove_sources")]
        keep_source: bool,
        /// Remove each file from the folder once it is safely in the archive
        #[arg(long)]
        remove_sources: bool,
        /// Debug builds only: continue an interrupted in-place zst pack
        #[cfg(debug_assertions)]
        #[arg(long)]
        resume: bool,
        /// With --remove-sources: do not ask. Without it the folder's name,
        /// or the archive's for several items, has to be typed to confirm,
        /// which needs a terminal
        #[arg(short, long)]
        yes: bool,
        /// Disk space left free while packing with --remove-sources, and
        /// while --restore extracts [default: 2GB]
        #[arg(long, value_name = "SIZE", value_parser = parse_size)]
        keep_free: Option<u64>,
        // `requires` alone lets these through with --keep-source: clap
        // counts a missing argument as fine when it conflicts with one
        // that is present, and --keep-source conflicts with
        // --remove-sources. The conflict has to be named on its own.
        /// With --remove-sources: pack files that have other hard links,
        /// and keep them in the folder
        #[arg(long, requires = "remove_sources", conflicts_with = "keep_source")]
        keep_hard_links: bool,
        /// With --remove-sources: pack items whose extended attributes,
        /// access control lists, flags or alternate data streams a ZIP
        /// does not hold, losing those. What is lost is counted by kind
        /// before anything is removed
        #[arg(long, requires = "remove_sources", conflicts_with = "keep_source")]
        drop_metadata: bool,
        /// With --remove-sources: pack files that take much less room on
        /// disk than they hold, which extract back in full
        #[arg(long, requires = "remove_sources", conflicts_with = "keep_source")]
        allow_sparse: bool,
        /// Stop a pack that removes its sources for good and put the files
        /// back in the folder. Takes the archive's name
        #[arg(
            long,
            conflicts_with_all = ["keep_source", "remove_sources", "check", "store", "level", "output"]
        )]
        restore: bool,
        /// With --restore, for a pack this computer has no record of
        /// starting: the folder to put the files back into. With --finish,
        /// for a pack whose folder was moved: where that folder is now,
        /// which is only looked at
        #[arg(long, value_name = "FOLDER", value_hint = ValueHint::DirPath, requires = "restore_or_finish")]
        into: Option<PathBuf>,
        /// Stop a pack that removes its sources where it is: the archive
        /// becomes a normal ZIP of the files packed so far, and nothing
        /// more is removed. Takes the archive's name
        #[arg(
            long,
            conflicts_with_all = ["keep_source", "remove_sources", "check", "store", "level", "output", "restore"]
        )]
        finish: bool,
        /// With --finish, copy verified committed files to a separate new ZIP.
        /// Leave the interrupted pack and its journal intact, even with a torn tail
        #[arg(long, requires = "finish", conflicts_with = "into", value_name = "NEW_ZIP", value_hint = ValueHint::FilePath)]
        salvage: Option<PathBuf>,
        /// Protect every file with a password (WinZip AES-256 for ZIP, 7z AES-256 for 7z).
        /// Asked twice on a terminal unless given another way
        #[arg(long, conflicts_with_all = ["restore", "finish"])]
        encrypt: bool,
        /// Password to encrypt with; implies --encrypt. If omitted,
        /// HatchZip prompts for it with hidden input, which is preferred:
        /// this value is visible to other programs. The HATCHZIP_PASSWORD
        /// environment variable is read when no password option is given
        #[arg(
            short,
            long,
            value_name = "PASSWORD",
            conflicts_with_all = ["password_file", "password_stdin"]
        )]
        password: Option<String>,
        /// Read the password from the first line of this file; implies
        /// --encrypt. On Linux and macOS a file that every user can read is
        /// refused (chmod 600 it)
        #[arg(
            long,
            value_name = "PATH",
            value_hint = ValueHint::FilePath,
            conflicts_with_all = ["password_stdin"]
        )]
        password_file: Option<PathBuf>,
        /// Read the password from the first line of standard input; implies
        /// --encrypt. HatchZip then never prompts for one, so a wrong
        /// password ends the run with status 5; --remove-sources needs --yes
        #[arg(long)]
        password_stdin: bool,
    },
    /// Re-pack an archive into a ZIP, removing the archive as it goes
    #[command(
        after_long_help = CONVERT_EXAMPLES,
        long_about = "Re-pack an archive into a ZIP, removing the archive as it goes.\n\n\
            convert extracts the archive in place into a work folder next to the ZIP \
            (ZIP.hatchzip-converting), removing the archive as its files come out, then packs \
            that folder into the ZIP, removing each file once it is safely in the ZIP, as \
            `pack --remove-sources` does. The disk never has to hold the archive, the files and \
            the ZIP at once: it needs the larger of what each half needs, which --check \
            prints. Every archive extract reads in place can be converted; the result is \
            always a ZIP, and an existing file is never written over.\n\n\
            Each half keeps its own progress, and a conversion stopped at any point, by \
            Ctrl+C, a full disk or a crash, goes on when the same command is run again. \
            --restore stops it for good: the original archive cannot come back once \
            extraction has begun, so restore gives what `hatchzip extract` would have given: \
            the files, in a folder named after the archive, and the archive with the entries \
            not yet extracted if there are any. Nothing is lost either way.\n\n\
            For an encrypted archive, the password is taken as extract takes it. Choose \
            whether the ZIP gets a password too: --encrypt asks for a new one (twice, or \
            from --encrypt-password-file), and --no-encrypt makes a ZIP anyone can open. \
            The ZIP's password is never taken from HATCHZIP_PASSWORD or the archive's \
            password options, and it is not stored, so a conversion that is run again asks \
            for it. \
            The extracted files are not encrypted while they wait in the work folder."
    )]
    Convert {
        /// The archive, or any part of a split archive
        #[arg(value_name = "ARCHIVE", value_hint = ValueHint::FilePath)]
        archive: PathBuf,
        /// The ZIP to create [default: the archive's name with .zip, next to
        /// it]. It has to be on the archive's drive
        #[arg(short, long, value_name = "ZIP", value_hint = ValueHint::FilePath)]
        output: Option<PathBuf>,
        /// Deflate level, from 1 (fastest) to 9 (smallest) [default: 6]
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=9))]
        level: Option<u32>,
        /// Store the files without compressing them
        #[arg(long, conflicts_with = "level")]
        store: bool,
        /// Protect every file of the ZIP with a new password (WinZip
        /// AES-256), asked twice on a terminal
        #[arg(long)]
        encrypt: bool,
        /// Make a ZIP without a password from an encrypted archive
        #[arg(long, conflicts_with_all = ["encrypt", "encrypt_password_file"])]
        no_encrypt: bool,
        /// Read the ZIP's new password from the first line of this file;
        /// implies --encrypt. On Linux and macOS a file that every user can
        /// read is refused (chmod 600 it)
        #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
        encrypt_password_file: Option<PathBuf>,
        #[command(flatten)]
        secret: Secret,
        /// Do not check the archive against a checksum file next to it,
        /// such as archive.sha256
        #[arg(long)]
        no_checksum_file: bool,
        /// Show what would be converted and the space required, without
        /// changing anything
        #[arg(long)]
        check: bool,
        /// Do not ask before removing the archive
        #[arg(short, long)]
        yes: bool,
        #[command(flatten)]
        space: Space,
        /// Stop a conversion for good and get its files back. If its ZIP is
        /// encrypted, this may ask for the ZIP's password, which
        /// --encrypt-password-file gives too
        #[arg(
            long,
            conflicts_with_all = ["check", "level", "store", "encrypt", "no_encrypt"]
        )]
        restore: bool,
    },
    /// Manage the saved passwords that --saved-passwords tries
    #[command(
        subcommand,
        after_long_help = PASSWORDS_EXAMPLES,
        long_about = "Manage the saved passwords that --saved-passwords tries.\n\n\
            The list is kept in the system's password store: the login keychain on macOS, \
            Credential Manager on Windows and the Secret Service (GNOME Keyring, KWallet) on \
            Linux. It is never written to a file, and no command prints a saved password. \
            The desktop app uses the same list, under Settings, Passwords.\n\n\
            add and remove read the password with hidden input, or from the first line of \
            standard input when it is not a terminal."
    )]
    Passwords(Passwords),
    /// Print a shell completion script
    #[command(after_long_help = COMPLETIONS_EXAMPLES, long_about = "Print a shell completion script.\n\n\
        bash:        hatchzip completions bash > ~/.local/share/bash-completion/completions/hatchzip\n\
        zsh:         hatchzip completions zsh > \"${fpath[1]}/_hatchzip\"\n\
        fish:        hatchzip completions fish > ~/.config/fish/completions/hatchzip.fish\n\
        PowerShell:  hatchzip completions powershell >> $PROFILE")]
    Completions { shell: Shell },
    /// Print the man page (roff)
    #[command(after_long_help = MAN_EXAMPLES, long_about = "Print the man page in roff format.\n\n\
        hatchzip man > ~/.local/share/man/man1/hatchzip.1")]
    Man,
}

#[derive(Subcommand)]
pub enum Passwords {
    /// Save a password. Saving one already saved moves it to the front, where
    /// it is tried first
    Add,
    /// Say how many passwords are saved. The passwords themselves are never
    /// shown
    List {
        /// Print only the number
        #[arg(long)]
        count: bool,
    },
    /// Remove one saved password
    Remove,
    /// Remove every saved password
    Clear,
}

#[derive(Args)]
pub struct Target {
    /// The archive, or any part of a split archive. Several can be given.
    /// For extract, - reads a tar or compressed tar from standard input
    #[arg(required = true, value_name = "ARCHIVE", value_hint = ValueHint::FilePath)]
    pub archives: Vec<PathBuf>,
    /// Destination folder [default: a folder named after the archive, next to it; for a single compressed file such as game.img.xz, the archive's own folder].
    /// With several archives, each one is extracted into this folder
    #[arg(short, long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    pub output: Option<PathBuf>,
    /// The ARCHIVE arguments are the parts of one split archive, kept in
    /// different folders or on different drives, in any order. Parts not
    /// given are found next to the first part or next to a part given
    #[arg(long)]
    pub parts: bool,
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
    /// Keep files that already exist in the destination folder, and put the
    /// archive's copies beside them with a number added, as name (2).ext or
    /// the first such name not taken
    #[arg(long, conflicts_with_all = ["replace", "skip_existing"])]
    pub keep_both: bool,
}

#[derive(Args, Clone, Default)]
pub struct Secret {
    /// Password for an encrypted archive. If omitted, HatchZip prompts for it
    /// with hidden input, which is preferred: this value is visible to other
    /// programs. The HATCHZIP_PASSWORD environment variable is read when no
    /// password option is given
    #[arg(
        short,
        long,
        value_name = "PASSWORD",
        conflicts_with_all = ["password_file", "password_stdin"]
    )]
    pub password: Option<String>,
    /// Read the password from the first line of this file. On Linux and
    /// macOS a file that every user can read is refused (chmod 600 it)
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath, conflicts_with = "password_stdin")]
    pub password_file: Option<PathBuf>,
    /// Read the password from the first line of standard input. HatchZip
    /// then never prompts for one, so a wrong password ends the run with
    /// status 5; extract needs --yes or --keep-archive
    #[arg(long)]
    pub password_stdin: bool,
    /// A password typed at the prompt that opened an archive, tried first
    /// on the next encrypted archive of the same command. Shared by every
    /// clone and held in memory only.
    #[arg(skip)]
    pub typed: Rc<RefCell<Option<String>>>,
    /// Try the passwords saved with `hatchzip passwords add` when an archive
    /// needs one, before prompting. Each is checked on one encrypted file
    /// before the archive is modified. Off unless given, so scripts behave
    /// the same as before
    #[arg(long)]
    pub saved_passwords: bool,
    /// The saved list, read once for the whole command when
    /// --saved-passwords is given.
    #[arg(skip)]
    pub saved: Rc<Vec<String>>,
    /// This is the password of the ZIP `convert` makes. The environment and
    /// standard input give the archive's, so it is never read from them.
    #[arg(skip)]
    pub for_zip: bool,
    /// How to read ZIP entry names that are not marked as UTF-8: cp437,
    /// cp932 (Shift-JIS), gbk, big5, euc-kr, cp866, cp1251, cp857 or utf-8.
    /// Detected from the names when omitted. An interrupted extraction
    /// resumes with the encoding it started with
    #[arg(long, value_name = "ENCODING", value_parser = parse_name_encoding)]
    pub name_encoding: Option<NameEncoding>,
}

fn parse_name_encoding(s: &str) -> Result<NameEncoding, String> {
    s.parse()
}

#[derive(Args)]
pub struct Watch {
    /// Download folder to scan, without descending into subfolders
    #[arg(value_hint = ValueHint::DirPath)]
    pub folder: PathBuf,
    /// Parent folder for one subfolder per archive
    #[arg(short, long, value_hint = ValueHint::DirPath)]
    pub output: Option<PathBuf>,
    /// Seconds all volumes must stay unchanged since first seen or last change
    #[arg(long, default_value_t = 30)]
    pub settle: u64,
    /// Record observations, extract ready archives and exit
    #[arg(long)]
    pub once: bool,
    /// Read a password from this file. Watch never prompts
    #[arg(long, value_hint = ValueHint::FilePath)]
    pub password_file: Option<PathBuf>,
    /// Try passwords saved with hatchzip passwords add
    #[arg(long)]
    pub saved_passwords: bool,
    #[command(flatten)]
    pub space: Space,
}

#[derive(Args)]
pub struct Space {
    /// Disk space reserved during extraction, so the disk never fills completely
    #[arg(long, value_name = "SIZE", default_value = "2GB", value_parser = parse_size)]
    pub keep_free: u64,
}

/// Sizes like `500MB`, `2GB` or `1.5TB`, in powers of 1000 to match what
/// HatchZip prints, or `500MiB` and `2GiB` in powers of 1024.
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
        "KIB" => 1024.0,
        "MIB" => 1024.0 * 1024.0,
        "GIB" => 1024.0 * 1024.0 * 1024.0,
        "TIB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => {
            return Err(format!(
                "unknown unit in '{s}'. Use B, KB, MB, GB, TB, KiB, MiB, GiB or TiB"
            ));
        }
    };
    let bytes = num * mult;
    // Saturating to u64::MAX would overflow every space check that adds
    // the value, so a size that does not fit one is refused here.
    if bytes >= u64::MAX as f64 {
        return Err(format!("'{s}' is too large a size"));
    }
    Ok(bytes as u64)
}

/// Time limits like `30m`, `2h`, `1d` or `90s`; a bare number is seconds.
pub fn parse_duration(s: &str) -> Result<std::time::Duration, String> {
    let s = s.trim();
    let bad = || format!("'{s}' is not a valid time, such as 30m, 2h or 90 (seconds)");
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: u64 = num.parse().map_err(|_| bad())?;
    let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err(bad()),
    };
    match num.checked_mul(mult) {
        Some(secs) if secs > 0 && secs <= 365 * 86400 => Ok(std::time::Duration::from_secs(secs)),
        _ => Err(format!("'{s}' must be between 1 second and 365 days")),
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn times_parse() {
        let secs = |s| parse_duration(s).map(|d| d.as_secs());
        assert_eq!(secs("90"), Ok(90));
        assert_eq!(secs("30m"), Ok(1800));
        assert_eq!(secs("2H"), Ok(7200));
        assert_eq!(secs("1d"), Ok(86400));
        for bad in ["", "0", "m", "1.5h", "5w", "-3", "99999999999999999999d"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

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
        assert_eq!(parse_size("1KiB"), Ok(1024));
        assert_eq!(parse_size("500MiB"), Ok(500 << 20));
        assert_eq!(parse_size("2GiB"), Ok(2 << 30));
        assert_eq!(parse_size("2gib"), Ok(2 << 30));
        assert_eq!(parse_size("1.5 TiB"), Ok(3 << 39));
        assert!(parse_size("2GI").is_err());
        assert!(parse_size("ten").is_err());
        assert!(parse_size("5PB").is_err());
        // A value that saturates would overflow every space check that
        // adds it, so it is refused here instead.
        for absurd in ["18446744073709551615", "99999999999999999999999", "19EB"] {
            assert!(parse_size(absurd).is_err(), "{absurd}");
        }
    }
}

#[derive(Args)]
pub struct Edit {
    /// A single-volume ZIP. Leave room beside it for the edited ZIP
    pub zip: PathBuf,
    /// Append regular files, defaulting to each file's last path component
    #[arg(long, value_name="PATH[=NAME]", num_args=1..)]
    pub add: Vec<String>,
    /// Remove matching entries and folder contents. Quote * and ? within names, ** across folders
    #[arg(long, value_name="NAME_OR_GLOB", num_args=1..)]
    pub remove: Vec<PathBuf>,
    /// Change an exact entry name, using / between components
    #[arg(long, value_name="OLD=NEW", num_args=1..)]
    pub rename: Vec<String>,
    /// Check the input and print the plan without writing anything
    #[arg(long)]
    pub dry_run: bool,
    /// Confirm replacement or cleanup without prompting
    #[arg(short, long)]
    pub yes: bool,
    /// Disk space to leave free while writing the replacement
    #[arg(long, value_name = "SIZE", default_value = "2GB", value_parser = parse_size)]
    pub keep_free: u64,
    /// Delete the .hatchzip-edit file left by an interrupted edit
    #[arg(long, conflicts_with_all=["add","remove","rename","dry_run"])]
    pub cleanup: bool,
    /// Unlock encrypted entries and encrypt additions to encrypted ZIPs. Visible to other programs
    #[arg(short,long, conflicts_with_all=["password_file","password_stdin"])]
    pub password: Option<String>,
    /// Read the ZIP password from a file
    #[arg(long, conflicts_with = "password_stdin")]
    pub password_file: Option<PathBuf>,
    /// Read the ZIP password from standard input
    #[arg(long)]
    pub password_stdin: bool,
}
