use std::io::Write;
use std::process::{Command, ExitCode, Stdio};
use sy::cli::Arguments;

/// Generate sy's manual, or print a native shell completion script.
#[derive(usage_rs::Cli)]
#[usage(bin = "man-gen", unknown_flags = "error", args_override_self = false)]
struct Args {
    /// Print completions instead of writing man/sy.1
    #[usage(long, choices("bash", "fish", "zsh", "powershell", "nu"))]
    completion: Option<String>,
}

fn main() -> ExitCode {
    let args = Args::parse();
    if let Some(shell) = args.completion {
        let Some(shell) = usage_rs::complete::Shell::from_name(&shell) else {
            eprintln!("man-gen: unsupported completion shell: {shell}");
            return ExitCode::FAILURE;
        };
        print!("{}", Arguments::completion_script(shell));
        return ExitCode::SUCCESS;
    }

    // usage-rs owns the declaration; usage's documentation generator consumes
    // its KDL. Generation is a development task, not a runtime dependency of sy.
    let mut child = match Command::new("usage")
        .args(["generate", "manpage", "--file", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("man-gen: man generation requires the usage v7 CLI on PATH: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    if let Err(error) = stdin.write_all(Arguments::to_kdl().as_bytes()) {
        eprintln!("man-gen: send CLI spec to usage generator: {error}");
        return ExitCode::FAILURE;
    }
    drop(stdin);
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(error) => {
            eprintln!("man-gen: wait for usage generator: {error}");
            return ExitCode::FAILURE;
        }
    };
    if !output.status.success() {
        eprintln!("man-gen: usage generator failed");
        return ExitCode::FAILURE;
    }
    match std::fs::create_dir_all("man").and_then(|()| std::fs::write("man/sy.1", &output.stdout)) {
        Ok(()) => {
            println!("wrote man/sy.1");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("man-gen: write man/sy.1: {error}");
            ExitCode::FAILURE
        }
    }
}
