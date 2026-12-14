use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use sy::engine::{FilterRule, Options};
use sy::wire::{run_pull, run_pull_file, run_push, RemoteOperand};

const USAGE: &str = "usage: sy [options] SOURCE... DEST
options:
  -a, --archive        preserve times and permissions
  -t, --times          preserve modification times
  -p, --perms          preserve permissions
  -H, --hard-links     preserve hardlink groups
  -X, --xattrs         preserve extended attributes
  -n, --dry-run        report what would change, write nothing
  -v, --verbose        print each published file
  -l, --links          copy symlinks as symlinks (the default)
  -u, --update         skip files newer at the destination
  -I, --ignore-times   compare by size only
      --size-only      skip files of equal size
      --ignore-existing   never overwrite existing files
      --existing-only  never create new files
      --modify-window=SEC  tolerate timestamps within SEC seconds
      --delete           remove destination-only entries (mirror)
      --delete-excluded  delete even filter-excluded entries
      --max-delete=N     refuse to delete more than N entries
      --no-delta         never use delta transfer for large files
  -b, --backup         back up replaced or deleted files
      --backup-dir=DIR   put backups under DIR (relative to DEST)
      --suffix=SUFFIX    backup suffix (default: tilde)
      --remove-source-files  delete each source file after it is sent
  -z, --compress       compress file data on remote transfers
      --exclude=PATTERN   exclude matching paths (first match wins)
      --include=PATTERN   include matching paths (first match wins)
  -h, --help           show this help
With a trailing slash on SOURCE, its contents are copied into DEST;
otherwise DEST gains a child named after SOURCE.
One operand may be remote: [user@]host:path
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
    if raw_args.first().and_then(|arg| arg.to_str()) == Some("__serve") {
        return sy::wire::run_stdio_blocking()
            .map(|()| ExitCode::SUCCESS)
            .map_err(|error| error.to_string());
    }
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
            "-H" | "--hard-links" => options.preserve_hardlinks = true,
            "-X" | "--xattrs" => options.preserve_xattrs = true,
            "-n" | "--dry-run" => options.dry_run = true,
            "-v" | "--verbose" => options.verbose = true,
            "-l" | "--links" => {}
            "-u" | "--update" => options.update_only = true,
            "-z" | "--compress" => options.compress = true,
            "-b" | "--backup" => options.backup = true,
            "--backup-dir" => {
                options.backup = true;
                let value = raw_args
                    .get(arg_index)
                    .cloned()
                    .ok_or_else(|| "option --backup-dir requires a value".to_string())?;
                arg_index += 1;
                options.backup_dir = Some(PathBuf::from(value));
            }
            other if other.strip_prefix("--backup-dir=").is_some() => {
                options.backup = true;
                options.backup_dir = Some(PathBuf::from(&other["--backup-dir=".len()..]));
            }
            other if other.strip_prefix("--suffix=").is_some() => {
                options.backup_suffix = other["--suffix=".len()..].to_string();
            }
            "--suffix" => {
                let value = raw_args
                    .get(arg_index)
                    .cloned()
                    .ok_or_else(|| "option --suffix requires a value".to_string())?;
                arg_index += 1;
                options.backup_suffix = value
                    .to_str()
                    .ok_or_else(|| "invalid --suffix value".to_string())?
                    .to_string();
            }
            "-I" | "--ignore-times" => options.ignore_times = true,
            "--size-only" => options.size_only = true,
            "--delete" => options.delete = true,
            "--remove-source-files" => options.remove_source_files = true,
            "--no-delta" => options.delta = false,
            "--delete-excluded" => options.delete_excluded = true,
            "--max-delete" => {
                let value = raw_args
                    .get(arg_index)
                    .cloned()
                    .ok_or_else(|| "option --max-delete requires a value".to_string())?;
                arg_index += 1;
                options.max_delete = Some(
                    value
                        .to_str()
                        .and_then(|text| text.parse().ok())
                        .ok_or_else(|| "invalid --max-delete value".to_string())?,
                );
            }
            other if other.strip_prefix("--max-delete=").is_some() => {
                options.max_delete = Some(
                    other["--max-delete=".len()..]
                        .parse()
                        .map_err(|_| "invalid --max-delete value".to_string())?,
                );
            }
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
                    && other[1..].chars().all(|c| "atpnvluhIHXzb".contains(c)) =>
            {
                for flag in other[1..].chars() {
                    match flag {
                        'a' => {
                            options.preserve_times = true;
                            options.preserve_permissions = true;
                        }
                        't' => options.preserve_times = true,
                        'p' => options.preserve_permissions = true,
                        'H' => options.preserve_hardlinks = true,
                        'X' => options.preserve_xattrs = true,
                        'z' => options.compress = true,
                        'b' => options.backup = true,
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
    if positional.len() < 2 {
        return Err("expected at least SOURCE and DEST\n".to_string() + USAGE.trim_end());
    }
    let (source_raws, dest_tail) = positional.split_at(positional.len() - 1);
    let dest_raw = &dest_tail[0];
    let dest_operand = parse_operand(dest_raw)?;
    let mut source_operands: Vec<Operand> = Vec::with_capacity(source_raws.len());
    for raw in source_raws {
        source_operands.push(parse_operand(raw)?);
    }
    let outcome = match dest_operand {
        Operand::Local(destination) => {
            if source_operands
                .iter()
                .all(|operand| matches!(operand, Operand::Local(_)))
            {
                let mut sources: Vec<PathBuf> = Vec::new();
                let mut contents_flags: Vec<bool> = Vec::new();
                for (operand, raw) in source_operands.iter().zip(source_raws.iter()) {
                    if let Operand::Local(path) = operand {
                        sources.push(path.clone());
                        contents_flags.push(raw.to_str().is_some_and(|text| text.ends_with('/')));
                    }
                }
                sy::engine::sync_many(&sources, &contents_flags, &destination, &options)
            } else if source_operands.len() == 1 && matches!(source_operands[0], Operand::Remote(_))
            {
                let Operand::Remote(source) = &source_operands[0] else {
                    unreachable!()
                };
                if source.path.ends_with('/') {
                    run_pull(source, &destination, options)
                } else {
                    match std::fs::symlink_metadata(&destination) {
                        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                            run_pull_file(source, &destination, None, options)
                        }
                        _ => {
                            let name = destination
                                .file_name()
                                .ok_or_else(|| "destination has no final component".to_string())?
                                .to_os_string();
                            let parent = destination
                                .parent()
                                .map(|parent| parent.to_path_buf())
                                .unwrap_or_else(|| PathBuf::from("."));
                            run_pull_file(source, &parent, Some(name), options)
                        }
                    }
                }
            } else {
                return Err("multiple sources with a remote operand are not supported".to_string());
            }
        }
        Operand::Remote(destination) => {
            if source_operands.len() != 1 {
                return Err("multiple sources with a remote operand are not supported".to_string());
            }
            match &source_operands[0] {
                Operand::Remote(_) => {
                    return Err(
                        "both operands are remote; copying between two remote hosts is not supported"
                            .to_string(),
                    );
                }
                Operand::Local(source) => {
                    let contents = source_raws[0]
                        .to_str()
                        .is_some_and(|text| text.ends_with('/'));
                    let is_dir = std::fs::symlink_metadata(source)
                        .map(|meta| meta.is_dir() && !meta.file_type().is_symlink())
                        .unwrap_or(false);
                    if is_dir {
                        let dest_root = if contents {
                            PathBuf::from(&destination.path)
                        } else {
                            let name = source
                                .file_name()
                                .ok_or_else(|| "local source has no final component".to_string())?;
                            PathBuf::from(&destination.path).join(name)
                        };
                        run_push(source, &destination, &dest_root, options, None)
                    } else {
                        let file_name = source
                            .file_name()
                            .ok_or_else(|| "local source has no final component".to_string())?
                            .to_os_string();
                        let serve_root = source
                            .parent()
                            .map(|parent| parent.to_path_buf())
                            .unwrap_or_else(|| PathBuf::from("."));
                        let (dest_root, dest_name) = if destination.path.ends_with('/') {
                            (PathBuf::from(&destination.path), None)
                        } else {
                            let dest_path = PathBuf::from(&destination.path);
                            let name = dest_path
                                .file_name()
                                .ok_or_else(|| {
                                    "remote destination has no final component".to_string()
                                })?
                                .to_os_string();
                            let parent = dest_path
                                .parent()
                                .map(|parent| parent.to_path_buf())
                                .unwrap_or_else(|| PathBuf::from("."));
                            (parent, Some(name))
                        };
                        run_push(
                            &serve_root,
                            &destination,
                            &dest_root,
                            options,
                            Some((file_name, dest_name)),
                        )
                    }
                }
            }
        }
    };
    let stats = &outcome.stats;
    println!(
        "{} created, {} updated, {} skipped, {} deleted, {} backups, {} dirs, {} bytes, {} sources removed",
        stats.files_created,
        stats.files_updated,
        stats.files_skipped,
        stats.entries_deleted,
        stats.backups,
        stats.dirs_created,
        stats.bytes_transferred,
        stats.sources_removed
    );
    match outcome.error {
        Some(error) => {
            eprintln!("sy: {error}");
            Ok(ExitCode::FAILURE)
        }
        None => Ok(ExitCode::SUCCESS),
    }
}

enum Operand {
    Local(PathBuf),
    Remote(RemoteOperand),
}

fn parse_operand(raw: &OsString) -> Result<Operand, String> {
    let Some(text) = raw.to_str() else {
        return Ok(Operand::Local(PathBuf::from(raw)));
    };
    let Some(colon) = text.find(':') else {
        return Ok(Operand::Local(PathBuf::from(raw)));
    };
    let head = &text[..colon];
    if head.is_empty() || head.contains('/') {
        return Ok(Operand::Local(PathBuf::from(raw)));
    }
    let path = &text[colon + 1..];
    if path.is_empty() {
        return Err(format!("remote operand '{text}' has no path after ':'"));
    }
    let (user, alias) = match head.split_once('@') {
        Some((user, alias)) => (Some(user.to_string()), alias.to_string()),
        None => (None, head.to_string()),
    };
    if alias.is_empty() {
        return Err(format!("remote operand '{text}' has no host"));
    }
    Ok(Operand::Remote(RemoteOperand {
        alias,
        user,
        path: path.to_string(),
    }))
}
