//! Every subcommand's --help ends with examples, and every example is a
//! command line the current flags accept, so the examples cannot go stale
//! when a flag is renamed or removed.

// The binary has no library target, so the definition is compiled in here
// to parse the examples with the same clap tree the program uses.
#[allow(dead_code)]
#[path = "../src/cli.rs"]
mod cli;

use std::process::Command;

use clap::CommandFactory;

/// Where an example's description starts when it shares the command's line.
const DESCRIPTION_COLUMN: usize = 39;

fn long_help(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_hatchzip"))
        .args(args)
        .arg("--help")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?} --help failed");
    String::from_utf8(out.stdout).unwrap()
}

/// The command lines of the Examples section, without descriptions,
/// redirections or what is piped into hatchzip.
fn examples(help: &str) -> Vec<Vec<String>> {
    let section = help
        .split_once("Examples:\n")
        .map(|(_, rest)| rest)
        .unwrap_or_default();
    let mut found = Vec::new();
    for line in section.lines().take_while(|l| !l.trim().is_empty()) {
        // Lines indented to the description column continue a description.
        if line.starts_with(&" ".repeat(DESCRIPTION_COLUMN)) {
            continue;
        }
        // A description starts with a capital letter after a space at its
        // column; a long command can have a space there too.
        let bytes = line.as_bytes();
        let command = if bytes.len() > DESCRIPTION_COLUMN
            && bytes[DESCRIPTION_COLUMN - 1] == b' '
            && bytes[DESCRIPTION_COLUMN].is_ascii_uppercase()
        {
            &line[..DESCRIPTION_COLUMN - 1]
        } else {
            line
        };
        let start = command
            .find("hatchzip ")
            .unwrap_or_else(|| panic!("no hatchzip command in {line:?}"));
        let words: Vec<String> = command[start..]
            .split_whitespace()
            .take_while(|w| !matches!(*w, ">" | ">>" | "|"))
            .map(String::from)
            .collect();
        found.push(words);
    }
    found
}

fn assert_examples_parse(help: &str, at: &str) {
    let examples = examples(help);
    assert!(
        examples.len() >= 2,
        "{at}: expected at least 2 examples, found {examples:?}"
    );
    for words in examples {
        if let Err(e) = cli::Cli::command().try_get_matches_from(&words) {
            panic!("{at}: example {words:?} does not parse:\n{e}");
        }
    }
}

#[test]
fn every_subcommand_has_examples_that_parse() {
    let subcommands: Vec<String> = cli::Cli::command()
        .get_subcommands()
        .map(|s| s.get_name().to_string())
        .filter(|name| name != "help")
        .collect();
    assert!(subcommands.len() >= 8, "{subcommands:?}");

    for sub in &subcommands {
        let help = long_help(&[sub]);
        assert!(
            help.contains("Examples:"),
            "hatchzip {sub} --help has no examples"
        );
        assert_examples_parse(&help, sub);
    }
}

#[test]
fn top_level_examples_parse() {
    assert_examples_parse(&long_help(&[]), "hatchzip");
}
