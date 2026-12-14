use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use sy::engine::{sync, Options};

const USAGE: &str = "usage: sy [options] SOURCE[/] DEST
options:
  -a, --archive        preserve times and permissions
  -t, --times          preserve modification times
  -p, --perms          preserve permissions
  -n, --dry-run        report what would change, write nothing
  -v, --verbose        print each published file
  -h, --help           show this help
With a trailing slash on SOURCE, its contents are copied into DEST;
otherwise DEST gains a child named after SOURCE.
";

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(message) => {
            eprintln!("sy: {message}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<ExitCode, String> {
    let mut options = Options::default();
    let mut positional: Vec<OsString> = Vec::new();
    let mut only_positional = false;
    for arg in std::env::args_os().skip(1) {
        if only_positional {
            positional.push(arg);
            continue;
        }
        let Some(text) = arg.to_str() else {
            positional.push(arg);
            continue;
        };
        match text {
            "--" => only_positional = true,
            "-a" | "--archive" => {
                options.preserve_times = true;
                options.preserve_permissions = true;
            }
            "-t" | "--times" => options.preserve_times = true,
            "-p" | "--perms" | "--permissions" => options.preserve_permissions = true,
            "-n" | "--dry-run" => options.dry_run = true,
            "-v" | "--verbose" => options.verbose = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other
                if other.starts_with('-')
                    && other.len() > 1
                    && other[1..].chars().all(|c| "atpnvh".contains(c)) =>
            {
                for flag in other[1..].chars() {
                    match flag {
                        'a' => {
                            options.preserve_times = true;
                            options.preserve_permissions = true;
                        }
                        't' => options.preserve_times = true,
                        'p' => options.preserve_permissions = true,
                        'n' => options.dry_run = true,
                        'v' => options.verbose = true,
                        'h' => {
                            print!("{USAGE}");
                            return Ok(ExitCode::SUCCESS);
                        }
                        _ => unreachable!(),
                    }
                }
            }
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(format!("unknown option: {other}"));
            }
            _ => positional.push(arg),
        }
    }
    if positional.len() != 2 {
        return Err("expected exactly SOURCE and DEST\n".to_string() + USAGE.trim_end());
    }
    let source_raw = positional[0].clone();
    let source = PathBuf::from(&source_raw);
    let destination = PathBuf::from(&positional[1]);
    let contents = source_raw.to_str().is_some_and(|text| text.ends_with('/'));
    let outcome = sync(&source, &destination, contents, options);
    let stats = &outcome.stats;
    println!(
        "{} created, {} updated, {} skipped, {} dirs, {} bytes",
        stats.files_created,
        stats.files_updated,
        stats.files_skipped,
        stats.dirs_created,
        stats.bytes_transferred
    );
    match outcome.error {
        Some(error) => {
            eprintln!("sy: {error}");
            Ok(ExitCode::FAILURE)
        }
        None => Ok(ExitCode::SUCCESS),
    }
}
