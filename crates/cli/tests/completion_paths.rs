//! The generated shell completions complete files where a file is expected
//! and only folders where a folder is expected.

use std::process::Command;

fn completions(shell: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_hatchzip"))
        .args(["completions", shell])
        .output()
        .unwrap();
    assert!(out.status.success(), "completions {shell} failed");
    String::from_utf8(out.stdout).unwrap()
}

/// The `_arguments` spec zsh uses for a subcommand.
fn zsh_section<'a>(script: &'a str, sub: &str) -> &'a str {
    let head = format!("({sub})\n_arguments");
    let start = script
        .match_indices(&head)
        .map(|(i, _)| i)
        .find(|&i| script[..i].ends_with(['\n', ' ']))
        .unwrap_or_else(|| panic!("no zsh section for {sub}"));
    let rest = &script[start..];
    &rest[..rest.find("&& ret=0").unwrap()]
}

/// What zsh completes for a flag or positional, the text after its last `:`.
fn zsh_action<'a>(section: &'a str, spec_start: &str) -> &'a str {
    let line = section
        .lines()
        .find(|l| l.starts_with(spec_start))
        .unwrap_or_else(|| panic!("no zsh spec starting {spec_start}:\n{section}"));
    let line = line.trim_end_matches(" \\").trim_end_matches('\'');
    &line[line.rfind(':').unwrap() + 1..]
}

#[test]
fn zsh_completes_files_and_folders() {
    let script = completions("zsh");
    for sub in ["extract", "x", "check", "list", "test", "restore"] {
        let s = zsh_section(&script, sub);
        assert_eq!(
            zsh_action(s, "'(--password-stdin)--password-file="),
            "_files",
            "{sub} --password-file"
        );
        let positional = if sub == "restore" {
            "':archive -- "
        } else {
            "'*::archives -- "
        };
        assert_eq!(zsh_action(s, positional), "_files", "{sub} ARCHIVE");
        if !matches!(sub, "list" | "test") {
            assert_eq!(zsh_action(s, "'--output="), "_files -/", "{sub} --output");
            assert_eq!(zsh_action(s, "'-o+"), "_files -/", "{sub} -o");
        }
    }
    let pack = zsh_section(&script, "pack");
    assert_eq!(zsh_action(pack, "':folder -- "), "_files");
    assert_eq!(zsh_action(pack, "'--output="), "_files");
    assert_eq!(zsh_action(pack, "'--into="), "_files -/");
}

/// The fish `complete` line for a subcommand's long flag.
fn fish_line<'a>(script: &'a str, sub: &str, flag: &str) -> &'a str {
    let using = format!("\"__fish_hatchzip_using_subcommand {sub}\" ");
    let long = format!(" -l {flag} ");
    script
        .lines()
        .find(|l| l.contains(&using) && l.contains(&long))
        .unwrap_or_else(|| panic!("no fish completion for {sub} --{flag}"))
}

#[test]
fn fish_completes_files_and_folders() {
    let script = completions("fish");
    let folders = "-r -f -a \"(__fish_complete_directories)\"";
    for sub in ["extract", "x", "check", "list", "test", "restore"] {
        assert!(
            fish_line(&script, sub, "password-file").ends_with(" -r -F"),
            "{sub} --password-file"
        );
        if !matches!(sub, "list" | "test") {
            assert!(
                fish_line(&script, sub, "output").ends_with(folders),
                "{sub} --output"
            );
        }
    }
    assert!(fish_line(&script, "pack", "output").ends_with(" -r -F"));
    assert!(fish_line(&script, "pack", "into").ends_with(folders));
    // Fish completes files for positionals unless told not to; the
    // subcommands themselves are the only arguments marked -f.
    for line in script.lines().filter(|l| l.contains(" -f ")) {
        assert!(
            line.contains("__fish_complete_directories") || line.contains(" -a \""),
            "a fish completion turns off file completion: {line}"
        );
    }
}

/// The bash `case` branch for a flag inside a subcommand's branch.
fn bash_branch<'a>(script: &'a str, sub: &str, flag: &str) -> &'a str {
    let start = script
        .find(&format!("\n        hatchzip__subcmd__{sub})\n"))
        .unwrap_or_else(|| panic!("no bash branch for {sub}"));
    let section = &script[start + 1..];
    let section = &section[..section
        .find("\n        hatchzip__")
        .unwrap_or(section.len())];
    let at = section
        .find(&format!("\n                {flag})\n"))
        .unwrap_or_else(|| panic!("no bash branch for {sub} {flag}"));
    let branch = &section[at..];
    &branch[..branch.find(";;").unwrap()]
}

fn bash_files(branch: &str) -> bool {
    branch.contains("compgen -f") && branch.contains("compopt -o filenames")
}

fn bash_folders(branch: &str) -> bool {
    branch.contains("compopt -o plusdirs") && !branch.contains("compgen -f")
}

#[test]
fn bash_completes_files_and_folders() {
    let script = completions("bash");
    // Positionals (ARCHIVE, pack FOLDER) fall back to bash's file completion.
    assert!(
        script.contains("-o bashdefault -o default hatchzip"),
        "bash completion does not fall back to file names"
    );
    for sub in ["extract", "check", "list", "test", "restore"] {
        assert!(
            bash_files(bash_branch(&script, sub, "--password-file")),
            "{sub} --password-file"
        );
        if !matches!(sub, "list" | "test") {
            for flag in ["--output", "-o"] {
                assert!(
                    bash_folders(bash_branch(&script, sub, flag)),
                    "{sub} {flag}"
                );
            }
        }
    }
    assert!(bash_files(bash_branch(&script, "pack", "--output")));
    assert!(bash_folders(bash_branch(&script, "pack", "--into")));
}
