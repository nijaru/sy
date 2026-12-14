use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use sy::engine::{FilterRule, Options};
use sy::wire::{run_pull, run_pull_file, run_push, RemoteOperand};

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
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if raw_args.first().and_then(|arg| arg.to_str()) == Some("__serve") {
        return sy::wire::run_stdio_blocking()
            .map(|()| ExitCode::SUCCESS)
            .map_err(|error| error.to_string());
    }
    let args = sy::cli::Arguments::parse();
    let mut options = Options {
        preserve_times: args.archive || args.times,
        preserve_permissions: args.archive || args.perms,
        preserve_hardlinks: args.hard_links,
        preserve_xattrs: args.xattrs,
        preserve_acls: args.acls,
        dry_run: args.dry_run,
        verbose: args.verbose,
        update_only: args.update,
        compress: args.compress,
        backup: args.backup || args.backup_dir.is_some(),
        backup_dir: args.backup_dir,
        ignore_times: args.ignore_times,
        size_only: args.size_only,
        ignore_existing: args.ignore_existing,
        existing_only: args.existing_only,
        delete: args.delete,
        delete_excluded: args.delete_excluded,
        max_delete: args.max_delete,
        delta: !args.no_delta,
        remove_source_files: args.remove_source_files,
        ..Options::default()
    };
    if let Some(suffix) = args.suffix {
        options.backup_suffix = suffix;
    }
    if let Some(window) = args.modify_window {
        options.modify_window_seconds = window;
    }
    options.rules = ordered_filter_rules(&raw_args)?;
    let positional: Vec<OsString> = args
        .operands
        .iter()
        .map(|path| path.as_os_str().to_os_string())
        .collect();
    if positional.len() < 2 {
        return Err("expected at least SOURCE and DEST".to_string());
    }
    let (source_raws, dest_tail) = positional.split_at(positional.len() - 1);
    let dest_raw = &dest_tail[0];
    let dest_operand = parse_operand(std::path::Path::new(dest_raw))?;
    let mut source_operands: Vec<Operand> = Vec::with_capacity(source_raws.len());
    for raw in source_raws {
        source_operands.push(parse_operand(std::path::Path::new(raw))?);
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

/// Re-derive filter rules in argv order: first match wins across
/// `--include` and `--exclude`, which two independent vectors
/// cannot express.
fn ordered_filter_rules(raw_args: &[OsString]) -> Result<Vec<FilterRule>, String> {
    const VALUE_OPTIONS: [&str; 4] = [
        "--backup-dir",
        "--suffix",
        "--max-delete",
        "--modify-window",
    ];
    let mut rules = Vec::new();
    let mut index = 0usize;
    while index < raw_args.len() {
        let Some(text) = raw_args[index].to_str() else {
            index += 1;
            continue;
        };
        if text == "--" {
            break;
        }
        if text == "--exclude" || text == "--include" {
            let value = raw_args
                .get(index + 1)
                .and_then(|value| value.to_str())
                .ok_or_else(|| "filter pattern is not valid UTF-8".to_string())?;
            rules.push(FilterRule {
                include: text == "--include",
                pattern: value.to_string(),
            });
            index += 2;
            continue;
        }
        if VALUE_OPTIONS.contains(&text) {
            index += 2;
            continue;
        }
        if let Some(pattern) = text.strip_prefix("--exclude=") {
            rules.push(FilterRule {
                include: false,
                pattern: pattern.to_string(),
            });
        } else if let Some(pattern) = text.strip_prefix("--include=") {
            rules.push(FilterRule {
                include: true,
                pattern: pattern.to_string(),
            });
        }
        index += 1;
    }
    Ok(rules)
}

fn parse_operand(raw: &std::path::Path) -> Result<Operand, String> {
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
