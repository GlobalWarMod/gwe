//! `gwe-save-info` — read-only inspector for `GWESAVE\0` v1 save slots.
//!
//! ```text
//! gwe-save-info <file.gwesave> [--json]
//! gwe-save-info --list <saves-dir> [--json]
//! ```
//!
//! Prints the container header, metadata, the section table (name, version,
//! flags, length, payload offset, known-section lookup), the CRC32 trailer
//! check, the validation status and human-readable errors. The file is only
//! ever read: nothing is written, created or deleted.
//!
//! Exit codes: `0` valid (or every listed slot valid), `1` parse/CRC error (or
//! at least one invalid slot in `--list`), `2` usage or I/O error.

mod json;
mod render;
mod report;

use std::path::PathBuf;
use std::process::ExitCode;

use crate::json::{save_report_json, slot_list_json};
use crate::render::{save_report_text, slot_list_text};

const USAGE: &str = "usage: gwe-save-info <file.gwesave> [--json]
       gwe-save-info --list <saves-dir> [--json]

Read-only inspector for GWESAVE\\0 v1 save files.

Commands:
  <file.gwesave>      inspect one save slot file
  --list <saves-dir>  list every *.gwesave slot of a saves directory

Options:
  --json              deterministic JSON output
  -h, --help          show this help

Exit codes:
  0  the save (or every listed slot) is valid
  1  parse/CRC error (or at least one invalid slot in --list)
  2  usage error or I/O error (missing file, unreadable path)
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(err.exit_code())
        }
    }
}

#[derive(Debug)]
enum CliError {
    Usage(String),
    Message { code: u8, message: String },
}

impl CliError {
    fn exit_code(&self) -> u8 {
        match self {
            CliError::Usage(_) => 2,
            CliError::Message { code, .. } => *code,
        }
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::Usage(msg) => write!(f, "error: {msg}\n\n{USAGE}"),
            CliError::Message { message, .. } => write!(f, "error: {message}"),
        }
    }
}

enum Command {
    Inspect(PathBuf),
    List(PathBuf),
}

struct Args {
    command: Option<Command>,
    json: bool,
    help: bool,
}

fn parse_args(args: &[String]) -> Result<Args, CliError> {
    let mut out = Args {
        command: None,
        json: false,
        help: false,
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--json" => out.json = true,
            "-h" | "--help" => out.help = true,
            "--list" => {
                if i + 1 >= args.len() {
                    return Err(CliError::Usage("--list requires a saves directory".to_owned()));
                }
                if out.command.is_some() {
                    return Err(CliError::Usage(
                        "--list cannot be combined with a save file".to_owned(),
                    ));
                }
                i += 1;
                out.command = Some(Command::List(PathBuf::from(&args[i])));
            }
            other if other.starts_with("--") => {
                return Err(CliError::Usage(format!("unknown option '{other}'")));
            }
            other => {
                if out.command.is_some() {
                    return Err(CliError::Usage(format!(
                        "unexpected argument '{other}' (one save file or --list <dir>)"
                    )));
                }
                out.command = Some(Command::Inspect(PathBuf::from(other)));
            }
        }
        i += 1;
    }
    Ok(out)
}

fn run(args: &[String]) -> Result<u8, CliError> {
    let parsed = parse_args(args)?;
    if parsed.help {
        print!("{USAGE}");
        return Ok(0);
    }
    let command = match parsed.command {
        Some(command) => command,
        None => {
            return Err(CliError::Usage(
                "expected a save file or --list <saves-dir>".to_owned(),
            ))
        }
    };
    match command {
        Command::Inspect(path) => {
            let report = report::inspect_file(&path).map_err(|message| CliError::Message {
                code: 2,
                message,
            })?;
            if parsed.json {
                println!("{}", save_report_json(&report));
            } else {
                print!("{}", save_report_text(&report));
            }
            Ok(if report.valid { 0 } else { 1 })
        }
        Command::List(dir) => {
            let report = report::list_slots(&dir).map_err(|message| CliError::Message {
                code: 2,
                message,
            })?;
            if parsed.json {
                println!("{}", slot_list_json(&report));
            } else {
                print!("{}", slot_list_text(&report));
            }
            Ok(if report.invalid_count == 0 { 0 } else { 1 })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arg_parsing_accepts_file_and_list_forms() {
        let file = parse_args(&["quick.gwesave".to_owned()]).unwrap();
        assert!(matches!(file.command, Some(Command::Inspect(_))));
        assert!(!file.json);
        let json = parse_args(&["quick.gwesave".to_owned(), "--json".to_owned()]).unwrap();
        assert!(json.json);
        let list = parse_args(&["--list".to_owned(), "saves".to_owned()]).unwrap();
        assert!(matches!(list.command, Some(Command::List(_))));
        let help = parse_args(&["--help".to_owned()]).unwrap();
        assert!(help.help);
        assert!(parse_args(&["--weird".to_owned()]).is_err());
        assert!(parse_args(&["--list".to_owned()]).is_err());
        assert!(parse_args(&["a.gwesave".to_owned(), "b.gwesave".to_owned()]).is_err());
        assert!(parse_args(&[
            "--list".to_owned(),
            "saves".to_owned(),
            "a.gwesave".to_owned()
        ])
        .is_err());
    }
}
