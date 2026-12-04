use super::args::{ParsedArguments, PathError};
use super::Cli;
use std::ffi::OsStr;

/// Public parser boundary. usage v6 currently discards values attached to
/// valueless switches; reject them rather than interpreting --delete=false as
/// deletion authorization. All flag vocabulary still belongs to the usage spec.
#[derive(Debug)]
pub struct Arguments {
    parsed: ParsedArguments,
    parallel_explicit: bool,
}

impl Arguments {
    pub fn parse() -> Self {
        let argv: Vec<_> = std::env::args_os().skip(1).collect();
        let words: Vec<_> = argv.iter().map(|word| word.as_os_str()).collect();
        let parallel_explicit = if usage::is_spec_request(ParsedArguments::command(), &words)
            || usage::complete::CompletionRequest::parse(&argv).is_some()
        {
            false
        } else {
            validate_and_record_parallel(&words).unwrap_or_else(|error| {
                eprint!("{}", usage::render_failure(Self::spec(), &words, &error));
                std::process::exit(2);
            })
        };
        Self {
            parsed: ParsedArguments::parse(),
            parallel_explicit,
        }
    }

    pub fn parse_from<'v>(words: &[&'v OsStr]) -> Result<Self, usage::Error<'static, 'v>> {
        let parallel_explicit = validate_and_record_parallel(words)?;
        let parsed = ParsedArguments::parse_from(words)?;
        Ok(Self {
            parsed,
            parallel_explicit,
        })
    }

    pub fn parallel_is_explicit(&self) -> bool {
        self.parallel_explicit
    }

    pub fn into_cli(self) -> Result<Cli, PathError> {
        self.parsed.into_cli()
    }

    pub fn spec() -> &'static usage::spec::Spec<'static> {
        ParsedArguments::spec()
    }

    pub fn to_kdl() -> String {
        ParsedArguments::to_kdl()
    }

    pub fn completion_script(shell: usage::complete::Shell) -> String {
        ParsedArguments::completion_script(shell)
    }
}

fn validate_and_record_parallel<'v>(
    words: &[&'v OsStr],
) -> Result<bool, usage::Error<'static, 'v>> {
    let mut parallel_explicit = false;
    let mut values = Vec::new();
    let mut action = None;
    // Let the real grammar identify values, including --filter's hyphen values
    // and paths after --. A textual scan alone would reject those incorrectly.
    let mut parser = usage::Parser::new(ParsedArguments::command(), words);
    while let Some(event) = parser.next_event() {
        match event {
            Ok(usage::Event::Arg { value, .. }) => values.push(value.as_ptr()),
            Ok(usage::Event::Flag {
                flag,
                value: Some(value),
                ..
            }) => {
                parallel_explicit |= flag.longs.contains(&"parallel");
                values.push(value.as_ptr());
            }
            Ok(usage::Event::Flag { flag, .. })
                if usage::is_help_flag(flag) || usage::is_version_flag(flag) =>
            {
                action = Some(flag);
                break;
            }
            Err(usage::Error::UnknownFlag { token }) if removed_delete_short(token) => {
                return Err(usage::Error::InvalidValue(Box::new(usage::InvalidValue {
                    name: "-d",
                    value: String::from("-d"),
                    reason: String::from(
                        "-d is no longer an alias for --delete. Use --delete explicitly to mirror; rsync uses -d for non-recursive directories (sy: --dirs).",
                    ),
                })));
            }
            Err(_) => break, // The derived parser owns its normal diagnostics.
            _ => {}
        }
    }
    for word in words {
        let token = word.as_encoded_bytes();
        if values.contains(&token.as_ptr()) {
            continue;
        }
        if let Some(body) = token.strip_prefix(b"--") {
            let name = body.split(|&byte| byte == b'=').next().unwrap_or(body);
            let flag = ParsedArguments::command()
                .flags
                .iter()
                .find(|flag| flag.longs.iter().any(|long| long.as_bytes() == name));
            let builtin = name == b"help" || name == b"version";
            if body.contains(&b'=') && (builtin || flag.is_some_and(|flag| !flag.takes_value)) {
                return Err(usage::Error::UnexpectedArg { token });
            }
            if action.is_some_and(|flag| flag.longs.iter().any(|long| long.as_bytes() == name)) {
                break;
            }
        } else if let Some(body) = token.strip_prefix(b"-") {
            if action.is_some_and(|flag| flag.shorts.iter().any(|short| body.contains(short))) {
                break;
            }
        }
    }
    Ok(parallel_explicit)
}

fn removed_delete_short(token: &[u8]) -> bool {
    let Some(shorts) = token
        .strip_prefix(b"-")
        .filter(|shorts| !shorts.starts_with(b"-"))
    else {
        return false;
    };
    for short in shorts {
        if *short == b'd' {
            return true;
        }
        if !ParsedArguments::command()
            .flags
            .iter()
            .any(|flag| flag.shorts.contains(short) && !flag.takes_value)
        {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_destination_accepts_all_receiver_locations() {
        let parse = |words: &[&str]| {
            let words: Vec<_> = words.iter().map(OsStr::new).collect();
            Arguments::parse_from(&words).unwrap().into_cli()
        };
        assert!(!parse(&["src", "dst"]).unwrap().assume_exclusive_destination);
        assert!(
            parse(&["--assume-exclusive-destination", "src", "dst"])
                .unwrap()
                .assume_exclusive_destination
        );
        assert!(
            parse(&["--assume-exclusive-destination", "host:/src", "dst"])
                .unwrap()
                .assume_exclusive_destination
        );
        assert!(
            parse(&["--assume-exclusive-destination", "src", "host:/dst"])
                .unwrap()
                .assume_exclusive_destination
        );
    }
}
