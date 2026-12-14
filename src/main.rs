use anyhow::{Context as _, Result};
use colored::Colorize;
use std::io::{self, Write};
use sy::cli::{self, Cli, VerifyMode};
use sy::config::Config;
use sy::filter::FilterEngine;
use sy::path::SyncPath;
use sy::resource::{format_bytes, ProcessProfile};
use sy::sync;
use sy::sync::session::{EndpointPair, SyncSession};
use tracing_subscriber::{fmt, EnvFilter};

fn main() {
    // Set the environment before the runtime starts any threads.
    if std::env::var("RUST_BACKTRACE").is_err() {
        std::env::set_var("RUST_BACKTRACE", "0");
    }
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(ProcessProfile::current().worker_threads(available))
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Error: cannot start sync runtime: {error}");
            std::process::exit(1);
        }
    };
    runtime.block_on(main_async());
}

async fn main_async() {
    // The private SSH agent bypasses the parser and normal CLI setup so stdout
    // remains protocol-only from the first byte. The remote root is negotiated
    // in SessionOpen; it is deliberately not accepted as an argv pathname.
    let mut raw_args = std::env::args_os();
    let _program = raw_args.next();
    let first_arg = raw_args.next();
    #[cfg(unix)]
    if first_arg.as_deref() == Some(std::ffi::OsStr::new("__destination_serve")) {
        if raw_args.next().is_some() {
            eprintln!("Error: __destination_serve does not accept command-line arguments");
            std::process::exit(2);
        }
        let result =
            tokio::task::spawn_blocking(sy::remote::destination_slice::run_stdio_blocking).await;
        match result {
            Ok(Ok(())) => return,
            Ok(Err(error)) => {
                eprintln!("Error: {error}");
                std::process::exit(1);
            }
            Err(error) => {
                eprintln!("Error: destination slice agent failed: {error}");
                std::process::exit(1);
            }
        }
    }
    if first_arg.as_deref() == Some(std::ffi::OsStr::new("__serve")) {
        if raw_args.next().is_some() {
            eprintln!("Error: __serve does not accept command-line arguments");
            std::process::exit(2);
        }
        if let Err(error) = sy::remote::serve::run_stdio().await {
            eprintln!("Error: {error}");
            std::process::exit(1);
        }
        return;
    }

    // Parse user-facing CLI arguments only after private-agent dispatch.
    let (mut cli, parallel_explicit) = Cli::parse_with_parallel_origin();
    if let Err(e) = run(&mut cli, parallel_explicit).await {
        let mut message = String::new();
        for cause in e.chain() {
            let part = cause.to_string();
            if message.is_empty() {
                message.push_str(&part);
            } else if !message.ends_with(&part) {
                message.push_str(": ");
                message.push_str(&part);
            }
        }
        if cli.json {
            let event = sync::output::SyncEvent::Error {
                path: cli
                    .source
                    .as_ref()
                    .map_or_else(Default::default, |source| source.path().to_path_buf()),
                error: message.clone(),
                terminal: Some(true),
            };
            if let Err(error) = event.emit() {
                let _ = writeln!(io::stderr().lock(), "Error writing JSON event: {error}");
            }
        }
        let _ = writeln!(io::stderr().lock(), "Error: {message}");
        std::process::exit(1);
    }
}

async fn run(cli: &mut Cli, parallel_explicit: bool) -> Result<()> {
    // Load config file
    let config = Config::load()?;

    // Handle profile-only flags (print and exit)
    if cli.list_profiles {
        let profiles = config.list_profiles();
        if profiles.is_empty() {
            println!("No profiles configured");
            println!("\nCreate profiles in: {}", Config::config_path()?.display());
        } else {
            println!("Available profiles:");
            for name in profiles {
                println!("  {}", name);
            }
        }
        return Ok(());
    }

    if let Some(ref profile_name) = cli.show_profile {
        match config.show_profile(profile_name) {
            Some(output) => {
                println!("{}", output);
                return Ok(());
            }
            None => {
                anyhow::bail!("Profile '{}' not found", profile_name);
            }
        }
    }

    // Choose the lower-priority values before applying either. Equal values
    // don't imply equal origins: an explicit --exclude can match [defaults].
    let mut configured_parallel = config.defaults.parallel;
    let mut configured_excludes = config.defaults.exclude.as_deref();

    // Merge profile with CLI args if --profile is set
    if let Some(ref profile_name) = cli.profile {
        let profile = config
            .get_profile(profile_name)
            .ok_or_else(|| anyhow::anyhow!("Profile '{}' not found", profile_name))?;

        // Apply profile settings (CLI args take precedence)
        if cli.source.is_none() {
            if let Some(ref source_str) = profile.source {
                cli.source = Some(parse_profile_path(source_str));
            }
        }
        if cli.destination.is_none() {
            if let Some(ref dest_str) = profile.destination {
                cli.destination = Some(parse_profile_path(dest_str));
            }
        }

        // Merge other profile settings
        if profile.delete.is_some() && !cli.delete {
            cli.delete = profile.delete.unwrap_or(false);
        }
        if profile.dry_run.is_some() && !cli.dry_run {
            cli.dry_run = profile.dry_run.unwrap_or(false);
        }
        if profile.quiet.is_some() && !cli.quiet {
            cli.quiet = profile.quiet.unwrap_or(false);
        }
        if let Some(verbose) = profile.verbose {
            if cli.verbose == 0 {
                cli.verbose = verbose;
            }
        }
        configured_parallel = profile.parallel.or(configured_parallel);
        configured_excludes = profile.exclude.as_deref().or(configured_excludes);
        if let Some(ref bwlimit_str) = profile.bwlimit {
            if cli.bwlimit.is_none() {
                cli.bwlimit = Some(cli::parse_bandwidth_limit(bwlimit_str).map_err(|e| {
                    anyhow::anyhow!("Invalid bwlimit in profile '{}': {}", profile_name, e)
                })?);
            }
        }
        if let Some(ref min_size_str) = profile.min_size {
            if cli.min_size.is_none() {
                cli.min_size = Some(cli::parse_size(min_size_str).map_err(|e| {
                    anyhow::anyhow!("Invalid min_size in profile '{}': {}", profile_name, e)
                })?);
            }
        }
        if let Some(ref max_size_str) = profile.max_size {
            if cli.max_size.is_none() {
                cli.max_size = Some(cli::parse_size(max_size_str).map_err(|e| {
                    anyhow::anyhow!("Invalid max_size in profile '{}': {}", profile_name, e)
                })?);
            }
        }
    }
    if !parallel_explicit {
        cli.parallel = configured_parallel.unwrap_or(cli.parallel);
    }
    if cli.exclude.is_empty() {
        cli.exclude = configured_excludes.unwrap_or_default().to_vec();
    }

    // Setup logging (always write logs to stderr so stdout stays clean for piping/--json)
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(cli.log_level().as_str()));

    fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_target(false)
        .with_thread_ids(false)
        .with_file(false)
        .with_line_number(false)
        .compact()
        .init();

    // Validate arguments
    cli.validate()?;

    // After validation, source and destination must be present
    let (source, destination) = match (&cli.source, &cli.destination) {
        (Some(src), Some(dest)) => (src, dest),
        _ => return Err(anyhow::anyhow!("Source and destination paths are required")),
    };

    // Print header (skip if JSON mode or verify-only, which prints its own header)
    if !cli.quiet && !cli.json && cli.verify != VerifyMode::Only {
        println!("sy v{}", env!("CARGO_PKG_VERSION"));
        println!("Syncing {} → {}", source, destination);

        if cli.dry_run {
            println!("Mode: dry-run (no changes will be made)");
        }
    }

    // Get verification mode
    let verification_mode = cli.verification_mode();
    let verify_on_write = verification_mode.verify_blocks();

    // Get symlink mode
    let symlink_mode = cli.symlink_mode();

    // Build filter engine from CLI arguments
    let mut filter_engine = FilterEngine::new();

    // Process --filter rules first (explicit order matters)
    for rule in &cli.filter {
        if let Err(e) = filter_engine.add_rule(rule) {
            anyhow::bail!("Invalid filter rule '{}': {}", rule, e);
        }
    }

    // Process --include patterns
    for pattern in &cli.include {
        if let Err(e) = filter_engine.add_include(pattern) {
            anyhow::bail!("Invalid include pattern '{}': {}", pattern, e);
        }
    }

    // Load --include-from file (before --exclude, rsync-compatible ordering)
    if let Some(ref include_from) = cli.include_from {
        // Read as include patterns (not rsync rules)
        use std::io::BufRead;

        let reader = sy::filter::read_filter_file(include_from)?;

        for (line_num, line) in reader.lines().enumerate() {
            let line = line.with_context(|| {
                format!(
                    "Failed to read line {} from {}",
                    line_num + 1,
                    include_from.display()
                )
            })?;
            let line = line.trim();

            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if let Err(e) = filter_engine.add_include(line) {
                anyhow::bail!(
                    "Invalid include pattern at line {} in {}: {}",
                    line_num + 1,
                    include_from.display(),
                    e
                );
            }
        }
    }

    // Process --exclude patterns (after --include-from, rsync-compatible ordering)
    for pattern in &cli.exclude {
        if let Err(e) = filter_engine.add_exclude(pattern) {
            anyhow::bail!("Invalid exclude pattern '{}': {}", pattern, e);
        }
    }

    // --exclude-vcs: add .git (and .svn, .hg) to exclude list
    // This ensures the filter engine excludes VCS dirs in both local and streaming modes
    if cli.exclude_vcs {
        let _ = filter_engine.add_exclude(".git");
        let _ = filter_engine.add_exclude(".git/**");
        let _ = filter_engine.add_exclude(".svn");
        let _ = filter_engine.add_exclude(".svn/**");
        let _ = filter_engine.add_exclude(".hg");
        let _ = filter_engine.add_exclude(".hg/**");
        let _ = filter_engine.add_exclude(".bzr");
        let _ = filter_engine.add_exclude(".bzr/**");
    }

    // Load --exclude-from file
    if let Some(ref exclude_from) = cli.exclude_from {
        // Read as exclude patterns (not rsync rules)
        use std::io::BufRead;

        let reader = sy::filter::read_filter_file(exclude_from)?;

        for (line_num, line) in reader.lines().enumerate() {
            let line = line.with_context(|| {
                format!(
                    "Failed to read line {} from {}",
                    line_num + 1,
                    exclude_from.display()
                )
            })?;
            let line = line.trim();

            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if let Err(e) = filter_engine.add_exclude(line) {
                anyhow::bail!(
                    "Invalid exclude pattern at line {} in {}: {}",
                    line_num + 1,
                    exclude_from.display(),
                    e
                );
            }
        }
    }

    // Load ignore templates
    for template_name in &cli.exclude_template {
        filter_engine.add_template(template_name).map_err(|e| {
            anyhow::anyhow!("Failed to load exclude template '{}': {}", template_name, e)
        })?;
        if !cli.quiet && !cli.json {
            tracing::info!("Loaded ignore template: {}", template_name);
        }
    }

    // Load .syignore from source directory (if local)
    if source.is_local() {
        let source_dir =
            if std::fs::symlink_metadata(source.path()).is_ok_and(|metadata| !metadata.is_dir()) {
                source.path().parent().unwrap_or(source.path())
            } else {
                source.path()
            };

        let loaded = filter_engine
            .add_syignore_if_exists(source_dir)
            .with_context(|| format!("Failed to load .syignore from {}", source_dir.display()))?;
        if loaded && !cli.quiet && !cli.json {
            tracing::info!("Loaded .syignore from {}", source_dir.display());
        }
    }

    // Validate ACL feature
    #[cfg(not(all(unix, feature = "acl")))]
    if cli.preserve_acls {
        anyhow::bail!(
            r#"ACL preservation requires the 'acl' feature.
Install sy from crates.io with: cargo install sy --features acl
Or install from local source with: cargo install --path . --features acl"#
        );
    }

    // Extended attributes are descriptor-based and only compiled on Unix. The
    // flag is rejected up front rather than failing mid-sync on a platform
    // where no endpoint can preserve them.
    #[cfg(not(unix))]
    if cli.preserve_xattrs {
        anyhow::bail!("extended attribute preservation is only supported on Unix platforms");
    }

    // BSD file flags exist only on macOS (fchflags/st_flags). Reject up
    // front elsewhere rather than failing mid-sync or silently ignoring the
    // flag (the old help text called it a no-op; loud beats silent).
    #[cfg(not(target_os = "macos"))]
    if cli.preserve_flags {
        anyhow::bail!("BSD flag preservation is only supported on macOS");
    }

    let backup =
        (cli.backup || cli.backup_dir.is_some()).then(|| cli.backup_mode.unwrap_or_default());
    let config = sync::SyncConfig {
        dry_run: cli.dry_run,
        assume_exclusive_destination: cli.assume_exclusive_destination,
        diff_mode: cli.diff,
        delete: if cli.delete {
            let limit = sync::parse_delete_limit(&cli.max_delete).map_err(anyhow::Error::msg)?;
            sync::DeleteMode::Enabled {
                limit,
                force: cli.force_delete,
            }
        } else {
            sync::DeleteMode::Disabled
        },
        quiet: cli.quiet || cli.json,
        max_concurrent: cli.parallel,
        automatic_parallel: !parallel_explicit && configured_parallel.is_none(),
        min_size: cli.min_size,
        max_size: cli.max_size,
        filter_engine,
        bwlimit: cli.bwlimit,
        json: cli.json,
        verify_on_write,
        preserve: sync::PreserveConfig {
            xattrs: cli.preserve_xattrs,
            hardlinks: cli.preserve_hardlinks,
            acls: cli.preserve_acls,
            flags: cli.preserve_flags,
            symlink_mode,
            permissions: cli.should_preserve_permissions(),
            times: cli.should_preserve_times(),
        },
        comparison: sync::ComparisonConfig {
            ignore_times: cli.ignore_times,
            modify_window: cli.modify_window,
            size_only: cli.size_only,
            checksum: cli.checksum,
            update_only: cli.update,
            ignore_existing: cli.ignore_existing,
        },
        dest_is_remote: destination.is_remote(),
        perf: cli.perf,
        // rsync-compat flags
        remove_source_files: cli.remove_source_files,
        existing: cli.existing,
        dirs: cli.dirs,
        backup,
        backup_dir: cli.backup_dir.clone(),
        suffix: cli.suffix.clone(),
        timeout: cli.timeout,
        contimeout: cli.contimeout,
        compression_detection: cli.compress,
        itemize_changes: cli.itemize_changes,
        human_readable: cli.human_readable,
        stats: cli.stats,
    };

    let session = if source.is_local() && destination.is_local() {
        SyncSession::for_local_paths(
            source.path(),
            destination.path(),
            source.has_trailing_slash(),
            config.clone(),
        )
        .await?
    } else {
        SyncSession::new(
            EndpointPair::from_sync_path(source)?,
            EndpointPair::from_sync_path(destination)?,
            config.clone(),
        )
        .with_source_contents(source.has_trailing_slash())
    }
    .with_scan_options(cli.scan_options());

    // Verify-only mode
    if cli.verify == VerifyMode::Only {
        if !cli.quiet && !cli.json {
            println!("sy v{}", env!("CARGO_PKG_VERSION"));
            println!("Verifying {} ↔ {}\n", source, destination);
        }

        let result = session.verify().await?;

        let exit_code = result.exit_code();

        // JSON output
        if cli.json {
            use sy::sync::output::{SyncEvent, VerificationError};

            let errors_json: Vec<VerificationError> = result
                .errors
                .into_iter()
                .map(|e| VerificationError {
                    path: e.path,
                    error: e.error,
                    action: e.action,
                })
                .collect();

            let event = SyncEvent::VerificationResult {
                files_matched: result.files_matched,
                counts: result.counts,
                files_mismatched: result.files_mismatched,
                files_only_in_source: result.files_only_in_source,
                files_only_in_dest: result.files_only_in_dest,
                errors: errors_json,
                duration_secs: result.duration.as_secs_f64(),
                exit_code,
            };
            event.emit()?;
        } else if !cli.quiet {
            // Human-readable output
            if exit_code == 0 {
                println!("\n✓ Verification complete\n");
            } else {
                println!("\n✗ Verification failed\n");
            }
            println!("  Files matched:        {}", result.files_matched);

            if result.counts.files_mismatched > 0 {
                println!(
                    "  Files mismatched:     {} ✗",
                    result.counts.files_mismatched
                );
                for path in &result.files_mismatched {
                    println!("    - {}", path.display());
                }
                print_omitted(
                    result.counts.files_mismatched,
                    result.files_mismatched.len(),
                );
            }

            if result.counts.files_only_in_source > 0 {
                println!(
                    "  Only in source:       {}",
                    result.counts.files_only_in_source
                );
                for path in &result.files_only_in_source {
                    println!("    → {}", path.display());
                }
                print_omitted(
                    result.counts.files_only_in_source,
                    result.files_only_in_source.len(),
                );
            }

            if result.counts.files_only_in_dest > 0 {
                println!(
                    "  Only in destination:  {}",
                    result.counts.files_only_in_dest
                );
                for path in &result.files_only_in_dest {
                    println!("    ← {}", path.display());
                }
                print_omitted(
                    result.counts.files_only_in_dest,
                    result.files_only_in_dest.len(),
                );
            }

            if result.counts.errors > 0 {
                let noun = if result.counts.errors == 1 {
                    "error"
                } else {
                    "errors"
                };
                println!(
                    "\n{} {} occurred during verification:\n",
                    result.counts.errors, noun
                );
                for (i, error) in result.errors.iter().enumerate() {
                    println!("{}. [{}] {}", i + 1, error.action, error.path.display());
                    println!("   {}", error.error);
                }
                print_omitted(result.counts.errors, result.errors.len());
            }

            println!(
                "\n  Duration:             {}",
                format_duration(result.duration)
            );
        }

        std::process::exit(exit_code);
    }

    if !cli.quiet && !cli.json && !cli.dry_run {
        println!("Mode: {}", session.select_strategy());
    }
    let stats = session.sync().await?;

    // Print summary (skip if JSON mode - already emitted JSON summary)
    if !cli.json && (!cli.quiet || cli.stats) {
        if cli.dry_run {
            println!(
                "\n{}\n",
                "✓ Dry-run complete (no changes made)".green().bold()
            );
        } else {
            println!("\n{}\n", "✓ Sync complete".green().bold());
        }

        // File operations
        println!(
            "  Files scanned:     {}",
            stats.files_scanned.to_string().blue()
        );
        if cli.dry_run {
            println!(
                "  Would create:      {}",
                stats.files_created.to_string().yellow()
            );
            println!(
                "  Would update:      {}",
                stats.files_updated.to_string().yellow()
            );
            println!(
                "  Would skip:        {}",
                stats.files_skipped.to_string().bright_black()
            );
            if cli.delete {
                println!(
                    "  Would delete:      {}",
                    stats.files_deleted.to_string().red()
                );
            }

            // Dry-run byte statistics
            if stats.bytes_would_add > 0
                || stats.bytes_would_change > 0
                || stats.bytes_would_delete > 0
            {
                println!();
                if stats.bytes_would_add > 0 {
                    println!(
                        "  Bytes to add:      {}",
                        format_bytes(stats.bytes_would_add).yellow()
                    );
                }
                if stats.bytes_would_change > 0 {
                    println!(
                        "  Bytes to change:   {}",
                        format_bytes(stats.bytes_would_change).yellow()
                    );
                }
                if stats.bytes_would_delete > 0 && cli.delete {
                    println!(
                        "  Bytes to delete:   {}",
                        format_bytes(stats.bytes_would_delete).red()
                    );
                }
            }
        } else {
            if stats.files_created > 0 {
                println!(
                    "  Files created:     {}",
                    stats.files_created.to_string().green()
                );
            } else {
                println!(
                    "  Files created:     {}",
                    stats.files_created.to_string().bright_black()
                );
            }
            if stats.files_updated > 0 {
                println!(
                    "  Files updated:     {}",
                    stats.files_updated.to_string().yellow()
                );
            } else {
                println!(
                    "  Files updated:     {}",
                    stats.files_updated.to_string().bright_black()
                );
            }
            println!(
                "  Files skipped:     {}",
                stats.files_skipped.to_string().bright_black()
            );
            if cli.delete && stats.files_deleted > 0 {
                println!(
                    "  Files deleted:     {}",
                    stats.files_deleted.to_string().red()
                );
            } else if cli.delete {
                println!(
                    "  Files deleted:     {}",
                    stats.files_deleted.to_string().bright_black()
                );
            }
        }

        // Transfer stats
        println!();
        if !cli.dry_run {
            println!(
                "  Bytes transferred: {}",
                format_bytes(stats.bytes_transferred).cyan()
            );

            // Calculate and display transfer rate
            let duration_secs = stats.duration.as_secs_f64();
            if duration_secs > 0.0 && stats.bytes_transferred > 0 {
                let bytes_per_sec = stats.bytes_transferred as f64 / duration_secs;
                println!(
                    "  Transfer rate:     {}",
                    format!("{}/s", format_bytes(bytes_per_sec as u64)).cyan()
                );
            }
        }

        println!(
            "  Duration:          {}",
            format_duration(stats.duration).cyan()
        );

        // Delta sync stats (if used)
        if stats.files_delta_synced > 0 {
            println!();
            println!(
                "  {}        {} files, {} saved",
                "Delta sync:".bright_magenta(),
                stats.files_delta_synced.to_string().bright_magenta(),
                format_bytes(stats.delta_bytes_saved).bright_magenta()
            );
        }

        // Compression stats (if used)
        if stats.files_compressed > 0 {
            println!();
            println!(
                "  {}     {} files, {} saved",
                "Compression:".bright_cyan(),
                stats.files_compressed.to_string().bright_cyan(),
                format_bytes(stats.compression_bytes_saved).bright_cyan()
            );
        }

        // Verification stats (if enabled)
        if verification_mode == cli::VerificationMode::Verify {
            println!();
            if stats.verification_failures > 0 {
                println!(
                    "  {}      {} verified, {} failed",
                    "Verification:".red(),
                    stats.files_verified.to_string().red(),
                    stats.verification_failures.to_string().red().bold()
                );
            } else if stats.files_verified > 0 {
                println!(
                    "  {}      {} files (BLAKE3)",
                    "Verification:".green(),
                    stats.files_verified.to_string().green(),
                );
            }
        }
    }

    Ok(())
}

fn parse_profile_path(raw: &str) -> SyncPath {
    let parsed = SyncPath::parse(raw);
    match parsed {
        SyncPath::Local {
            path,
            has_trailing_slash,
        } => SyncPath::Local {
            path: expand_tilde(&path),
            has_trailing_slash,
        },
        other => other,
    }
}

fn expand_tilde(path: &std::path::Path) -> std::path::PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    if text == "~" {
        return dirs::home_dir().unwrap_or_else(|| path.to_path_buf());
    }
    if let Some(rest) = text.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            let mut expanded = home.join(rest);
            if text.ends_with('/') {
                let mut os = expanded.into_os_string();
                os.push("/");
                expanded = std::path::PathBuf::from(os);
            }
            return expanded;
        }
    }
    path.to_path_buf()
}

fn print_omitted(total: usize, shown: usize) {
    if total > shown {
        println!("    … {} additional entries not shown", total - shown);
    }
}

fn format_duration(duration: std::time::Duration) -> String {
    let secs = duration.as_secs();
    let millis = duration.subsec_millis();

    if secs >= 60 {
        let mins = secs / 60;
        let secs = secs % 60;
        if mins >= 60 {
            let hours = mins / 60;
            let mins = mins % 60;
            format!("{}h {}m {}s", hours, mins, secs)
        } else {
            format!("{}m {}s", mins, secs)
        }
    } else if secs > 0 {
        format!("{}.{:03}s", secs, millis)
    } else {
        format!("{}ms", millis)
    }
}
