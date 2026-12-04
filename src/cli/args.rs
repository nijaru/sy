use super::{parse_bandwidth_limit, parse_size, Cli, CompressionDetection};
use crate::engine::backup::BackupMode;
use crate::path::{requires_directory, SyncPath};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::str::FromStr;

/// Native argv binding. The application fields skipped by `Cli` are resolved
/// here so custom UTF-8 conversions never touch filesystem path bytes.
#[derive(usage::Cli, Debug)]
#[usage(
    bin = "sy",
    version,
    about = "Fast file synchronization in Rust",
    completion,
    unknown_flags = "error",
    args_override_self = false
)]
#[usage(after_help = "For more information: https://github.com/nijaru/sy")]
#[usage(example("sy /source /destination", header = "Basic sync"))]
#[usage(example(
    "sy /source /destination --dry-run",
    header = "Preview changes without applying"
))]
#[usage(example(
    "sy /source /destination --delete",
    header = "Mirror mode (delete extra destination files)"
))]
#[usage(example(
    "sy /source /destination -j 20",
    header = "Parallel transfers (20 workers)"
))]
#[usage(example("sy /path/to/file.txt /dest/file.txt", header = "Sync single file"))]
#[usage(example("sy /local user@host:/remote", header = "Remote sync (SSH push)"))]
#[usage(example("sy user@host:/remote /local", header = "Remote sync (SSH pull)"))]
#[usage(example("sy /source /destination --quiet", header = "Quiet mode (only errors)"))]
#[usage(example(
    "sy /source /destination --verify=after",
    header = "Verify staged integrity before commit"
))]
pub(super) struct ParsedArguments {
    /// Source path (local: /path or remote: user@host:/path); optional with --profile
    #[usage(value_hint = usage::ValueHint::FilePath)]
    source: Option<PathBuf>,

    /// Destination path (local: /path or remote: user@host:/path); optional with --profile
    #[usage(value_hint = usage::ValueHint::FilePath)]
    destination: Option<PathBuf>,

    /// Minimum file size to sync (e.g., "1MB", "500KB")
    #[usage(long, display_order = 320)]
    min_size: Option<ByteSize>,

    /// Maximum file size to sync (e.g., "100MB", "1GB")
    #[usage(long, display_order = 330)]
    max_size: Option<ByteSize>,

    /// Bandwidth limit in bytes per second (e.g., "1MB", "500KB")
    #[usage(long, display_order = 380)]
    bwlimit: Option<BandwidthLimit>,

    #[usage(flatten)]
    options: Cli,
}

impl ParsedArguments {
    pub(super) fn into_cli(self) -> Result<Cli, PathError> {
        let destination = self.destination.map(sync_path).transpose()?;
        if self.options.assume_exclusive_destination
            && destination.as_ref().is_some_and(SyncPath::is_remote)
        {
            return Err(PathError::ExclusiveSshPush);
        }
        Ok(Cli {
            source: self.source.map(sync_path).transpose()?,
            destination,
            min_size: self.min_size.map(|size| size.0),
            max_size: self.max_size.map(|size| size.0),
            bwlimit: self.bwlimit.map(|size| size.0),
            ..self.options
        })
    }
}

#[derive(Debug)]
struct ByteSize(u64);

impl FromStr for ByteSize {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_size(value).map(Self)
    }
}

#[derive(Debug)]
struct BandwidthLimit(NonZeroU64);

impl FromStr for BandwidthLimit {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_bandwidth_limit(value).map(Self)
    }
}

// Keep CLI vocabulary out of the compression implementation. This is also the
// sole source for accepted compression values in parsing, help and completions.
impl usage::spec::ValueEnum for CompressionDetection {
    const CHOICES: &'static [&'static str] = &["auto", "extension", "always", "never"];

    fn from_choice(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "extension" => Some(Self::Extension),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

impl usage::spec::ValueEnum for BackupMode {
    const CHOICES: &'static [&'static str] = &["simple", "numbered"];

    fn from_choice(value: &str) -> Option<Self> {
        match value {
            "simple" => Some(Self::Simple),
            "numbered" => Some(Self::Numbered),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PathError {
    #[error("--assume-exclusive-destination requires a local destination (local copy or SSH pull); SSH push does not negotiate it")]
    ExclusiveSshPush,
    #[error("object-store URLs require UTF-8: {0:?}")]
    ObjectUrl(PathBuf),
    #[error("remote host/user must be UTF-8 (use ./ for a local path): {0:?}")]
    RemoteAuthority(PathBuf),
}

fn sync_path(path: PathBuf) -> Result<SyncPath, PathError> {
    if let Some(text) = path.to_str() {
        return Ok(SyncPath::parse(text));
    }
    if path.as_os_str().as_encoded_bytes().starts_with(b"s3://")
        || path.as_os_str().as_encoded_bytes().starts_with(b"gs://")
    {
        return Err(PathError::ObjectUrl(path));
    }

    let has_trailing_slash = requires_directory(&path);
    // Remote roots are native paths too. Parse only the UTF-8 host prefix;
    // retain the bytes after ':' and the original trailing-slash semantics.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let bytes = path.as_os_str().as_bytes();
        if let Some(remote) = split_bracketed_ipv6_remote(bytes)? {
            return Ok(SyncPath::Remote {
                user: remote.user,
                host: remote.host,
                path: PathBuf::from(std::ffi::OsString::from_vec(remote.path.to_vec())),
                has_trailing_slash,
            });
        }
        if let Some(colon) = bytes.iter().position(|&byte| byte == b':') {
            let prefix = &bytes[..colon];
            if !prefix.is_empty() && !prefix.contains(&b'/') {
                if let Ok(prefix) = std::str::from_utf8(prefix) {
                    let (user, host) = match prefix.split_once('@') {
                        Some((user, host)) => (Some(user.to_owned()), host.to_owned()),
                        None => (None, prefix.to_owned()),
                    };
                    return Ok(SyncPath::Remote {
                        user,
                        host,
                        path: PathBuf::from(std::ffi::OsString::from_vec(
                            bytes[colon + 1..].to_vec(),
                        )),
                        has_trailing_slash,
                    });
                }
                return Err(PathError::RemoteAuthority(path));
            }
        }
        Ok(SyncPath::Local {
            path,
            has_trailing_slash,
        })
    }
    #[cfg(not(unix))]
    {
        Ok(SyncPath::Local {
            path,
            has_trailing_slash,
        })
    }
}

#[cfg(unix)]
struct BracketedRemote<'a> {
    user: Option<String>,
    host: String,
    path: &'a [u8],
}

#[cfg(unix)]
fn split_bracketed_ipv6_remote(bytes: &[u8]) -> Result<Option<BracketedRemote<'_>>, PathError> {
    use std::os::unix::ffi::OsStringExt;
    let (user_bytes, rest) = if let Some(rest) = bytes.strip_prefix(b"[") {
        (None, rest)
    } else if let Some(at_pos) = bytes.windows(2).position(|w| w == b"@[") {
        let user = &bytes[..at_pos];
        if user.is_empty() || user.contains(&b'/') || user.contains(&b':') {
            return Ok(None);
        }
        (Some(user), &bytes[at_pos + 2..])
    } else {
        return Ok(None);
    };
    let Some(close_pos) = rest.windows(2).position(|w| w == b"]:") else {
        return Ok(None);
    };
    let host_bytes = &rest[..close_pos];
    if host_bytes.is_empty() || host_bytes.contains(&b'/') {
        return Ok(None);
    }
    let user = match user_bytes {
        Some(raw) => Some(
            std::str::from_utf8(raw)
                .map_err(|_| {
                    PathError::RemoteAuthority(PathBuf::from(std::ffi::OsString::from_vec(
                        bytes.to_vec(),
                    )))
                })?
                .to_owned(),
        ),
        None => None,
    };
    let host = std::str::from_utf8(host_bytes)
        .map_err(|_| {
            PathError::RemoteAuthority(PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec())))
        })?
        .to_owned();
    Ok(Some(BracketedRemote {
        user,
        host,
        path: &rest[close_pos + 2..],
    }))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn one_letter_ssh_alias_preserves_native_remote_path_bytes() {
        let path = |bytes: &[u8]| PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()));
        let parsed = sync_path(path(b"b:back\xffup/")).unwrap();
        assert_eq!(
            parsed,
            SyncPath::Remote {
                host: "b".to_owned(),
                user: None,
                path: path(b"back\xffup/"),
                has_trailing_slash: true,
            }
        );
    }
}
