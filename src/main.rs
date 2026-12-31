use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
#[cfg(unix)]
use sy::engine::parent_or_current;
use sy::engine::{FilterRule, Options};
#[cfg(unix)]
use sy::wire::{run_pull, run_pull_file, run_push, RemoteOperand};

static CANCELLED: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static CANCEL_PRESSES: AtomicU8 = AtomicU8::new(0);

/// First SIGINT/SIGTERM asks the engine to stop at the next
/// entry/chunk boundary (already-published work stays, staging
/// files are cleaned up). A second signal exits immediately with
/// the conventional 128+2 status; `_exit` is async-signal-safe.
#[cfg(unix)]
extern "C" fn on_cancel_signal(_signal: libc::c_int) {
    if CANCEL_PRESSES.fetch_add(1, Ordering::SeqCst) >= 1 {
        unsafe { libc::_exit(130) };
    }
    if let Some(flag) = CANCELLED.get() {
        flag.store(true, Ordering::SeqCst);
    }
}

#[cfg(windows)]
unsafe extern "system" fn on_console_event(event: u32) -> i32 {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    if !matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT)
        || CANCEL_PRESSES.fetch_add(1, Ordering::SeqCst) != 0
    {
        return 0;
    }
    if let Some(flag) = CANCELLED.get() {
        flag.store(true, Ordering::SeqCst);
    }
    1
}

fn install_cancel_handler() -> Result<Arc<AtomicBool>, String> {
    let flag = Arc::new(AtomicBool::new(false));
    let _ = CANCELLED.set(flag.clone());
    let registered = CANCELLED.get().cloned().unwrap_or_else(|| flag.clone());
    #[cfg(windows)]
    // SAFETY: the callback and cancellation flag live for the process lifetime.
    if unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console_event), 1)
    } == 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    #[cfg(unix)]
    unsafe {
        libc::signal(
            libc::SIGINT,
            on_cancel_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            on_cancel_signal as *const () as libc::sighandler_t,
        );
    }
    Ok(registered)
}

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
        #[cfg(windows)]
        return Err("SSH transfers are not supported on Windows".into());
        #[cfg(unix)]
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
        cancelled: install_cancel_handler()?,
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
    #[cfg(windows)]
    let outcome = {
        for raw in &positional {
            let path = std::path::Path::new(raw);
            if path.components().any(|part| matches!(part, std::path::Component::Normal(name) if name.as_encoded_bytes().contains(&b':'))) {
                return Err("SSH operands and named streams are not supported on Windows".into());
            }
        }
        let sources: Vec<_> = source_raws.iter().map(PathBuf::from).collect();
        let flags: Vec<_> = source_raws
            .iter()
            .map(|raw| matches!(raw.as_encoded_bytes().last(), Some(b'/' | b'\\')))
            .collect();
        sy::engine::sync_many(
            &sources,
            &flags,
            std::path::Path::new(&dest_tail[0]),
            &options,
        )
    };
    #[cfg(unix)]
    let outcome = {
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
                            contents_flags.push(raw.as_bytes().ends_with(b"/"));
                        }
                    }
                    sy::engine::sync_many(&sources, &contents_flags, &destination, &options)
                } else if source_operands.len() == 1
                    && matches!(source_operands[0], Operand::Remote(_))
                {
                    let Operand::Remote(source) = &source_operands[0] else {
                        unreachable!()
                    };
                    if source.path.ends_with('/') {
                        run_pull(source, &destination, options)
                    } else {
                        let destination_is_dir = destination.as_os_str().as_bytes().ends_with(b"/")
                            || std::fs::symlink_metadata(&destination)
                                .map(|meta| meta.is_dir() && !meta.file_type().is_symlink())
                                .unwrap_or(false);
                        if destination_is_dir {
                            run_pull_file(source, &destination, None, options)
                        } else {
                            let name = destination
                                .file_name()
                                .ok_or_else(|| "destination has no final component".to_string())?
                                .to_os_string();
                            let parent = parent_or_current(&destination).to_path_buf();
                            run_pull_file(source, &parent, Some(name), options)
                        }
                    }
                } else {
                    return Err(
                        "multiple sources with a remote operand are not supported".to_string()
                    );
                }
            }
            Operand::Remote(destination) => {
                if source_operands.len() != 1 {
                    return Err(
                        "multiple sources with a remote operand are not supported".to_string()
                    );
                }
                match &source_operands[0] {
                    Operand::Remote(_) => {
                        return Err(
                        "both operands are remote; copying between two remote hosts is not supported"
                            .to_string(),
                    );
                    }
                    Operand::Local(source) => {
                        let contents = source_raws[0].as_bytes().ends_with(b"/");
                        let is_dir = std::fs::symlink_metadata(source)
                            .map(|meta| meta.is_dir() && !meta.file_type().is_symlink())
                            .unwrap_or(false);
                        if is_dir {
                            let dest_root = if contents {
                                PathBuf::from(&destination.path)
                            } else {
                                let name = source.file_name().ok_or_else(|| {
                                    "local source has no final component".to_string()
                                })?;
                                PathBuf::from(&destination.path).join(name)
                            };
                            run_push(source, &destination, &dest_root, options, None)
                        } else {
                            let file_name = source
                                .file_name()
                                .ok_or_else(|| "local source has no final component".to_string())?
                                .to_os_string();
                            let serve_root = parent_or_current(source).to_path_buf();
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
                                let parent = parent_or_current(&dest_path).to_path_buf();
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
        outcome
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

#[cfg(unix)]
enum Operand {
    Local(PathBuf),
    Remote(RemoteOperand),
}

/// Re-derive filter rules in argv order: first match wins across
/// `--include` and `--exclude`, which two independent vectors
/// cannot express.
fn load_pattern_file(
    path: &std::path::Path,
    default_include: bool,
) -> Result<Vec<FilterRule>, String> {
    let bytes = std::fs::read(path)
        .map_err(|error| format!("cannot read filter file {}: {error}", path.display()))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| format!("filter file {} is not valid UTF-8", path.display()))?;
    let mut rules = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (include, pattern) = match line.strip_prefix('!') {
            Some(rest) => (!default_include, rest.trim_start()),
            None => (default_include, line),
        };
        if pattern.is_empty() {
            return Err(format!("empty pattern in filter file {}", path.display()));
        }
        rules.push(FilterRule {
            include,
            pattern: pattern.to_string(),
            scope: PathBuf::new(),
        });
    }
    Ok(rules)
}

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
                scope: PathBuf::new(),
            });
            index += 2;
            continue;
        }
        if text == "--exclude-from" || text == "--include-from" {
            let value = raw_args
                .get(index + 1)
                .ok_or_else(|| format!("{text} requires a file argument"))?;
            rules.extend(load_pattern_file(
                std::path::Path::new(value),
                text == "--include-from",
            )?);
            index += 2;
            continue;
        }
        if VALUE_OPTIONS.contains(&text) {
            index += 2;
            continue;
        }
        if let Some(path) = text.strip_prefix("--exclude-from=") {
            rules.extend(load_pattern_file(std::path::Path::new(path), false)?);
        } else if let Some(path) = text.strip_prefix("--include-from=") {
            rules.extend(load_pattern_file(std::path::Path::new(path), true)?);
        } else if let Some(pattern) = text.strip_prefix("--exclude=") {
            rules.push(FilterRule {
                include: false,
                pattern: pattern.to_string(),
                scope: PathBuf::new(),
            });
        } else if let Some(pattern) = text.strip_prefix("--include=") {
            rules.push(FilterRule {
                include: true,
                pattern: pattern.to_string(),
                scope: PathBuf::new(),
            });
        }
        index += 1;
    }
    Ok(rules)
}

#[cfg(unix)]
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
        Some((user, alias)) => {
            if user.is_empty() {
                return Err(format!("remote operand '{text}' has no user before '@'"));
            }
            (Some(user.to_string()), alias.to_string())
        }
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
