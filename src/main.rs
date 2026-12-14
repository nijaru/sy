use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use sy::engine::{sync, FilterRule, Options};

const USAGE: &str = "usage: sy [options] SOURCE[/] DEST
options:
  -a, --archive        preserve times and permissions
  -t, --times          preserve modification times
  -p, --perms          preserve permissions
  -n, --dry-run        report what would change, write nothing
  -v, --verbose        print each published file
  -l, --links          copy symlinks as symlinks (the default)
  -u, --update         skip files newer at the destination
  -I, --ignore-times   compare by size only
      --size-only      skip files of equal size
      --ignore-existing   never overwrite existing files
      --existing-only  never create new files
      --modify-window=SEC  tolerate timestamps within SEC seconds
      --exclude=PATTERN   exclude matching paths (first match wins)
      --include=PATTERN   include matching paths (first match wins)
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
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut arg_index = 0usize;
    while arg_index < raw_args.len() {
        let arg = raw_args[arg_index].clone();
        arg_index += 1;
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
            "-l" | "--links" => {}
            "-u" | "--update" => options.update_only = true,
            "-I" | "--ignore-times" => options.ignore_times = true,
            "--size-only" => options.size_only = true,
            "--ignore-existing" => options.ignore_existing = true,
            "--existing-only" => options.existing_only = true,
            "--exclude" | "--include" => {
                let include = text == "--include";
                let value = raw_args
                    .get(arg_index)
                    .cloned()
                    .ok_or_else(|| format!("option {text} requires a value"))?;
                arg_index += 1;
                let pattern = value
                    .to_str()
                    .ok_or_else(|| "filter pattern is not valid UTF-8".to_string())?
                    .to_string();
                options.rules.push(FilterRule { include, pattern });
            }
            "--modify-window" => {
                let value = raw_args
                    .get(arg_index)
                    .cloned()
                    .ok_or_else(|| "option --modify-window requires a value".to_string())?;
                arg_index += 1;
                options.modify_window_seconds =
                    value
                        .to_str()
                        .and_then(|text| text.parse().ok())
                        .ok_or_else(|| "invalid --modify-window value".to_string())?;
            }
            other if other.strip_prefix("--exclude=").is_some() => {
                options.rules.push(FilterRule {
                    include: false,
                    pattern: other["--exclude=".len()..].to_string(),
                });
            }
            other if other.strip_prefix("--include=").is_some() => {
                options.rules.push(FilterRule {
                    include: true,
                    pattern: other["--include=".len()..].to_string(),
                });
            }
            other if other.strip_prefix("--modify-window=").is_some() => {
                options.modify_window_seconds = other["--modify-window=".len()..]
                    .parse()
                    .map_err(|_| "invalid --modify-window value".to_string())?;
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other
                if other.starts_with('-')
                    && other.len() > 1
                    && other[1..].chars().all(|c| "atpnvluhI".contains(c)) =>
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
                        'l' => {}
                        'u' => options.update_only = true,
                        'I' => options.ignore_times = true,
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
