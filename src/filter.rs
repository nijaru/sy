use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// Filter rule action
#[derive(Debug, Clone, PartialEq)]
pub enum FilterAction {
    /// Include the file
    Include,
    /// Exclude the file
    Exclude,
}

/// A single filter rule
#[derive(Debug, Clone)]
pub struct FilterRule {
    /// Action to take if pattern matches
    pub action: FilterAction,
    /// Compiled glob pattern
    pub pattern: glob::Pattern,
    #[cfg(unix)]
    native_glob: Option<regex::bytes::Regex>,
    /// Original pattern string (for debugging)
    pub pattern_str: String,
    /// Whether pattern contains '/' or was anchored with leading '/'
    pub has_slash: bool,
    /// Whether pattern was explicitly anchored to the transfer root with leading '/'
    pub anchored: bool,
    /// Whether pattern ends with '/' (directory-only pattern)
    pub is_dir_only: bool,
}

impl FilterRule {
    /// Create a new filter rule from a pattern string
    pub fn new(action: FilterAction, pattern: &str) -> Result<Self> {
        let pattern_str = pattern.to_string();
        let anchored = pattern.starts_with('/');
        let without_leading = if anchored {
            pattern.trim_start_matches('/')
        } else {
            pattern
        };
        let is_dir_only = !without_leading.is_empty() && without_leading.ends_with('/');

        // Strip trailing slash for glob matching (we'll handle directory logic separately)
        let pattern_for_glob = if is_dir_only {
            without_leading.trim_end_matches('/')
        } else {
            without_leading
        };

        let has_slash = anchored || pattern_for_glob.contains('/');
        let pattern = glob::Pattern::new(pattern_for_glob)
            .with_context(|| format!("Invalid filter pattern: {}", pattern))?;

        #[cfg(unix)]
        let native_glob = native_glob(pattern_for_glob, anchored);

        Ok(Self {
            action,
            #[cfg(unix)]
            native_glob,
            pattern,
            pattern_str,
            has_slash,
            anchored,
            is_dir_only,
        })
    }

    fn matches_str(&self, value: &str) -> bool {
        if self.anchored {
            let options = glob::MatchOptions {
                require_literal_separator: true,
                ..glob::MatchOptions::new()
            };
            self.pattern.matches_with(value, options)
        } else {
            self.pattern.matches(value)
        }
    }

    fn matches_native(&self, value: &OsStr) -> bool {
        if let Some(value) = value.to_str() {
            return self.matches_str(value);
        }
        #[cfg(unix)]
        {
            if let Some(pattern) = &self.native_glob {
                use std::os::unix::ffi::OsStrExt;
                return pattern.is_match(value.as_bytes());
            }
            // Keep a non-UTF-8 name out of deletion scope if the legacy glob
            // syntax cannot be represented by the native matcher.
            self.action == FilterAction::Exclude && self.pattern.as_str().contains(['*', '?', '['])
        }
        #[cfg(not(unix))]
        false
    }

    fn matches_name(&self, path: &Path) -> bool {
        if self.has_slash {
            self.matches_native(path.as_os_str())
        } else {
            path.file_name()
                .is_some_and(|name| self.matches_native(name))
        }
    }

    /// Directory-only rules match a directory and its descendants.
    /// The wildcard-only directory rule `*/` matches only the directory itself.
    pub fn matches(&self, path: &Path, is_dir: bool) -> bool {
        if !self.is_dir_only {
            return self.matches_name(path);
        }
        (is_dir && self.matches_name(path))
            || (self.pattern.as_str() != "*" || self.has_slash)
                && path
                    .ancestors()
                    .skip(1)
                    .any(|ancestor| !ancestor.as_os_str().is_empty() && self.matches_name(ancestor))
    }
}

#[cfg(unix)]
fn native_glob(pattern: &str, anchored: bool) -> Option<regex::bytes::Regex> {
    if !pattern.contains(['*', '?', '[']) {
        // An exact UTF-8 literal cannot equal a non-UTF-8 name.
        return None;
    }
    let options = glob::MatchOptions {
        require_literal_separator: anchored,
        ..glob::MatchOptions::new()
    };
    let mut expression = String::from(r"(?s-u:\A");
    let mut chars = pattern.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        match character {
            '*' if chars.next_if(|&(_, next)| next == '*').is_some() => {
                if chars.next_if(|&(_, next)| next == '/').is_some() {
                    expression.push_str("(?:.*/)?");
                } else {
                    expression.push_str(".*");
                }
            }
            '*' => expression.push_str(if anchored { "[^/]*" } else { ".*" }),
            '?' => expression.push_str(if anchored { "[^/]" } else { "." }),
            '[' => {
                let negated = chars.next_if(|&(_, next)| next == '!').is_some();
                // The legacy grammar accepts a literal ']' as the first member.
                chars.next()?;
                let (end, _) = chars.find(|&(_, next)| next == ']')?;
                let class = &pattern[index..=end];
                if !class.is_ascii() {
                    // Unicode classes do not have an equivalent one-byte class.
                    return None;
                }
                let class = glob::Pattern::new(class).ok()?;
                // NUL cannot occur in a filesystem path and keeps an otherwise
                // empty byte class valid.
                expression.push_str(r"[\x00");
                for byte in 1..=127 {
                    let mut buffer = [0];
                    if class.matches_with(char::from(byte).encode_utf8(&mut buffer), options) {
                        expression.push_str(&format!(r"\x{byte:02x}"));
                    }
                }
                if negated {
                    expression.push_str(r"\x80-\xff");
                }
                expression.push(']');
            }
            literal => {
                let mut bytes = [0; 4];
                for byte in literal.encode_utf8(&mut bytes).as_bytes() {
                    expression.push_str(&format!(r"\x{byte:02x}"));
                }
            }
        }
    }
    expression.push_str(r"\z)");
    regex::bytes::Regex::new(&expression).ok()
}

fn open_filter_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "filter must be a regular file",
        ));
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "filter must be a regular file",
        ));
    }
    Ok(file)
}

/// Open an explicitly requested filter file without following symlinks or
/// waiting for a special-file writer.
pub fn read_filter_file(path: &Path) -> Result<BufReader<File>> {
    open_filter_file(path).map(BufReader::new).with_context(|| {
        format!(
            "Cannot open filter file as a regular non-symlink file: {}",
            path.display()
        )
    })
}

/// Filter engine that processes include/exclude rules
#[derive(Debug, Clone)]
pub struct FilterEngine {
    /// Ordered list of filter rules (first match wins)
    rules: Vec<FilterRule>,
}

impl FilterEngine {
    /// Create a new empty filter engine
    pub fn new() -> Self {
        Self { rules: Vec::new() }
    }

    /// Add a filter rule from rsync-style syntax
    ///
    /// Rules can be:
    /// - "+ pattern" - Include rule
    /// - "- pattern" - Exclude rule
    /// - "include pattern" and "exclude pattern" are long forms
    /// - "!" clears the current rule list
    /// - "pattern" defaults to exclude
    pub fn add_rule(&mut self, rule: &str) -> Result<()> {
        self.parse_rule(rule, false)
    }

    fn parse_rule(&mut self, rule: &str, file_patterns: bool) -> Result<()> {
        let rule = rule.trim();

        if rule.is_empty() || rule.starts_with('#') {
            // Skip empty lines and comments
            return Ok(());
        }

        if rule == "!" {
            self.rules.clear();
            return Ok(());
        }
        let prefix = rule.split_whitespace().next().unwrap_or_default();
        let (action, pattern) = match prefix {
            "+" | "include" => (FilterAction::Include, rule[prefix.len()..].trim()),
            "-" | "exclude" => (FilterAction::Exclude, rule[prefix.len()..].trim()),
            "merge" | "dir-merge" | "protect" | "risk" | "hide" | "show" | "clear" | "P" | "R"
            | "H" | "S" | "C" | "p" | "r" | "h" | "s" | "." | ":" => {
                anyhow::bail!(
                    "Unsupported rsync filter prefix '{prefix}'; use '+ PATTERN' or '- PATTERN'"
                );
            }
            _ if rule.starts_with('!')
                || (prefix.len() < rule.len()
                    && (!file_patterns
                        || prefix.len() == 1 && prefix.as_bytes()[0].is_ascii_alphabetic()
                        || prefix.starts_with(['+', '-', ':'])
                        || prefix.contains(','))) =>
            {
                anyhow::bail!(
                    "Unsupported rsync filter prefix '{prefix}'; use '+ PATTERN' or '- PATTERN'"
                );
            }
            _ => match rule.as_bytes()[0] {
                b'+' => (FilterAction::Include, &rule[1..]),
                b'-' => (FilterAction::Exclude, &rule[1..]),
                _ => (FilterAction::Exclude, rule),
            },
        };

        if pattern.is_empty() {
            anyhow::bail!("Empty filter pattern");
        }

        let rule = FilterRule::new(action, pattern)?;
        self.rules.push(rule);
        Ok(())
    }

    /// Add an include rule
    pub fn add_include(&mut self, pattern: &str) -> Result<()> {
        let rule = FilterRule::new(FilterAction::Include, pattern)?;
        self.rules.push(rule);
        Ok(())
    }

    /// Add an exclude rule
    pub fn add_exclude(&mut self, pattern: &str) -> Result<()> {
        let rule = FilterRule::new(FilterAction::Exclude, pattern)?;
        self.rules.push(rule);
        Ok(())
    }

    /// Serialize rules to rsync-style strings for protocol transmission.
    /// Returns `Vec` of `"+ pattern"` or `"- pattern"` strings.
    pub fn to_rule_strings(&self) -> Vec<String> {
        self.rules
            .iter()
            .map(|r| {
                let prefix = match r.action {
                    FilterAction::Include => "+ ",
                    FilterAction::Exclude => "- ",
                };
                format!("{}{}", prefix, r.pattern_str)
            })
            .collect()
    }

    /// Reconstruct a `FilterEngine` from rsync-style rule strings.
    pub fn from_rule_strings(rules: &[String]) -> Result<Self> {
        let mut engine = Self::new();
        for rule in rules {
            engine.add_rule(rule)?;
        }
        Ok(engine)
    }

    /// Load filter rules from a file
    pub fn add_rules_from_file(&mut self, file_path: &Path) -> Result<()> {
        self.add_rules_from_reader(file_path, read_filter_file(file_path)?)
    }

    fn add_rules_from_reader(&mut self, file_path: &Path, reader: BufReader<File>) -> Result<()> {
        let mut parsed = Self::new();

        for (line_num, line) in reader.lines().enumerate() {
            let line = line.with_context(|| {
                format!(
                    "Failed to read line {} from {}",
                    line_num + 1,
                    file_path.display()
                )
            })?;

            parsed.parse_rule(&line, true).with_context(|| {
                format!(
                    "Invalid rule at line {} in {}",
                    line_num + 1,
                    file_path.display()
                )
            })?;
        }

        self.rules.extend(parsed.rules);
        Ok(())
    }

    /// Load ignore template from ~/.config/sy/templates/
    ///
    /// Template names are resolved to ~/.config/sy/templates/{name}.syignore
    /// Example: "rust" -> ~/.config/sy/templates/rust.syignore
    pub fn add_template(&mut self, template_name: &str) -> Result<()> {
        let config_dir = dirs::config_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not determine config directory"))?;

        let template_dir = config_dir.join("sy").join("templates");
        let template_file = template_dir.join(format!("{}.syignore", template_name));

        if !template_file.exists() {
            anyhow::bail!(
                "Template '{}' not found at {}",
                template_name,
                template_file.display()
            );
        }

        self.add_rules_from_file(&template_file)
            .with_context(|| format!("Failed to load template '{}'", template_name))
    }

    /// Load .syignore file if it exists in the given directory
    ///
    /// Returns Ok(true) if file was loaded, Ok(false) if file doesn't exist
    pub fn add_syignore_if_exists(&mut self, directory: &Path) -> Result<bool> {
        let syignore_path = directory.join(".syignore");

        let file = match open_filter_file(&syignore_path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Cannot open {} as a regular non-symlink file",
                        syignore_path.display()
                    )
                });
            }
        };
        self.add_rules_from_reader(&syignore_path, BufReader::new(file))?;
        Ok(true)
    }

    /// Check if a path should be included (not excluded)
    ///
    /// Returns true if the file should be synced, false if it should be excluded.
    /// First matching rule wins. If no rules match, default is to include.
    pub fn should_include(&self, path: &Path, is_dir: bool) -> bool {
        if self.rules.is_empty() {
            // No rules = include everything
            return true;
        }

        // Find first matching rule
        for rule in &self.rules {
            if rule.matches(path, is_dir) {
                return rule.action == FilterAction::Include;
            }
        }

        // No rules matched - default is to include
        true
    }

    /// Check if a path should be excluded
    pub fn should_exclude(&self, path: &Path, is_dir: bool) -> bool {
        !self.should_include(path, is_dir)
    }

    /// Get number of rules
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Check if filter has any rules
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
}

impl Default for FilterEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_filter_includes_all() {
        let filter = FilterEngine::new();
        assert!(filter.should_include(Path::new("foo.txt"), false));
        assert!(filter.should_include(Path::new("bar/baz.rs"), false));
    }

    #[test]
    fn test_exclude_pattern() {
        let mut filter = FilterEngine::new();
        filter.add_exclude("*.log").unwrap();

        assert!(!filter.should_include(Path::new("test.log"), false));
        assert!(filter.should_include(Path::new("test.txt"), false));
    }

    #[test]
    fn test_include_pattern() {
        let mut filter = FilterEngine::new();
        // Exclude all .log files
        filter.add_exclude("*.log").unwrap();
        // But include important.log
        filter.add_include("important.log").unwrap();

        // First rule matches (exclude)
        assert!(!filter.should_include(Path::new("test.log"), false));
        // No rules match (default include)
        assert!(filter.should_include(Path::new("test.txt"), false));
        // Second rule matches (include) - but first rule already matched!
        // This shows order matters
        assert!(!filter.should_include(Path::new("important.log"), false));
    }

    #[test]
    fn test_rule_order_matters() {
        let mut filter = FilterEngine::new();
        // Include important.log first
        filter.add_include("important.log").unwrap();
        // Then exclude all .log files
        filter.add_exclude("*.log").unwrap();

        // First rule matches (include)
        assert!(filter.should_include(Path::new("important.log"), false));
        // Second rule matches (exclude)
        assert!(!filter.should_include(Path::new("test.log"), false));
        // No rules match (default include)
        assert!(filter.should_include(Path::new("test.txt"), false));
    }

    #[test]
    fn test_rsync_style_syntax() {
        let mut filter = FilterEngine::new();
        // Test rsync-style + and - prefixes
        filter.add_rule("+ *.rs").unwrap();
        filter.add_rule("- *.log").unwrap();
        filter.add_rule("*.tmp").unwrap(); // No prefix = exclude

        assert!(filter.should_include(Path::new("foo.rs"), false));
        assert!(!filter.should_include(Path::new("bar.log"), false));
        assert!(!filter.should_include(Path::new("baz.tmp"), false));
        assert!(filter.should_include(Path::new("qux.txt"), false));
    }

    #[test]
    fn test_directory_patterns() {
        let mut filter = FilterEngine::new();
        filter.add_exclude("target/*").unwrap();
        filter.add_exclude("node_modules/*").unwrap();

        assert!(!filter.should_include(Path::new("target/debug"), false));
        assert!(!filter.should_include(Path::new("node_modules/foo"), false));
        assert!(filter.should_include(Path::new("src/main.rs"), false));
    }

    #[test]
    fn test_root_anchored_patterns() {
        let mut filter = FilterEngine::new();
        filter.add_exclude("/root.txt").unwrap();
        filter.add_exclude("/*.log").unwrap();
        filter.add_exclude("/build/").unwrap();

        assert!(!filter.should_include(Path::new("root.txt"), false));
        assert!(filter.should_include(Path::new("sub/root.txt"), false));
        assert!(!filter.should_include(Path::new("top.log"), false));
        assert!(filter.should_include(Path::new("sub/nested.log"), false));
        assert!(!filter.should_include(Path::new("build"), true));
        assert!(!filter.should_include(Path::new("build/out.o"), false));
        assert!(filter.should_include(Path::new("sub/build"), true));
        assert!(filter.should_include(Path::new("sub/build/out.o"), false));
    }

    #[test]
    fn test_comments_and_empty_lines() {
        let mut filter = FilterEngine::new();
        filter.add_rule("# This is a comment").unwrap();
        filter.add_rule("").unwrap();
        filter.add_rule("   ").unwrap();
        filter.add_rule("*.log").unwrap();

        // Should only have one rule (the *.log pattern)
        assert_eq!(filter.rule_count(), 1);
        assert!(!filter.should_include(Path::new("test.log"), false));
    }

    #[test]
    fn test_invalid_pattern() {
        let mut filter = FilterEngine::new();
        // Invalid glob pattern with unbalanced brackets
        let result = filter.add_exclude("[invalid");
        assert!(result.is_err());
    }

    #[test]
    fn test_default_action() {
        let mut filter = FilterEngine::new();
        // Pattern without prefix defaults to exclude
        filter.add_rule("*.log").unwrap();

        assert!(!filter.should_include(Path::new("test.log"), false));
        assert!(filter.should_include(Path::new("test.txt"), false));
    }

    #[test]
    fn test_glob_wildcards() {
        let mut filter = FilterEngine::new();
        filter.add_exclude("**/*.log").unwrap();
        filter.add_exclude("temp/**").unwrap();

        assert!(!filter.should_include(Path::new("foo/bar/test.log"), false));
        assert!(!filter.should_include(Path::new("temp/foo/bar"), false));
        assert!(filter.should_include(Path::new("src/main.rs"), false));
    }

    #[test]
    fn test_rsync_basename_matching() {
        let mut filter = FilterEngine::new();
        // Pattern without '/' should match basename only (rsync behavior)
        filter.add_include("important.rs").unwrap();
        filter.add_exclude("*.rs").unwrap();

        // Should include important.rs even in subdirectory
        assert!(filter.should_include(Path::new("dir/important.rs"), false));
        assert!(filter.should_include(Path::new("deep/nested/important.rs"), false));

        // Should exclude other .rs files
        assert!(!filter.should_include(Path::new("code.rs"), false));
        assert!(!filter.should_include(Path::new("dir/code.rs"), false));
    }

    #[test]
    fn test_rsync_path_matching() {
        let mut filter = FilterEngine::new();
        // Pattern with '/' should match full path
        filter.add_exclude("dir1/*.rs").unwrap();
        filter.add_exclude("**/temp/*.log").unwrap();

        // Should exclude .rs files in dir1/ only
        assert!(!filter.should_include(Path::new("dir1/code.rs"), false));
        assert!(filter.should_include(Path::new("dir2/code.rs"), false)); // different dir

        // Should exclude .log files in any temp/ directory
        assert!(!filter.should_include(Path::new("temp/test.log"), false));
        assert!(!filter.should_include(Path::new("foo/temp/test.log"), false));
        assert!(filter.should_include(Path::new("temp/test.txt"), false)); // not .log
    }

    #[test]
    fn test_directory_only_patterns() {
        let mut filter = FilterEngine::new();
        // Pattern ending with '/' matches directory and all contents
        filter.add_exclude("dir1/").unwrap();
        filter.add_include("*.txt").unwrap();
        filter.add_exclude("*").unwrap();

        // dir1/ should be excluded along with all its contents
        assert!(!filter.should_include(Path::new("dir1/keep.txt"), false));
        assert!(!filter.should_include(Path::new("dir1/subdir/file.rs"), false));

        // *.txt in root or other directories should be included
        assert!(filter.should_include(Path::new("keep.txt"), false));
        assert!(filter.should_include(Path::new("dir2/keep.txt"), false));

        // Non-.txt files should be excluded by the wildcard
        assert!(!filter.should_include(Path::new("exclude.log"), false));
    }

    #[test]
    fn test_rsync_exact_scenario() {
        // Test the exact rsync scenario: --exclude="dir1/" --include="*.txt" --exclude="*"
        let mut filter = FilterEngine::new();
        filter.add_exclude("dir1/").unwrap();
        filter.add_include("*.txt").unwrap();
        filter.add_exclude("*").unwrap();

        // These should match rsync behavior
        assert!(
            filter.should_include(Path::new("keep.txt"), false),
            "keep.txt should be included"
        );
        assert!(
            !filter.should_include(Path::new("dir1"), true),
            "dir1 directory should be excluded"
        );
        assert!(
            !filter.should_include(Path::new("dir1/keep.txt"), false),
            "dir1/keep.txt should be excluded"
        );
        assert!(
            !filter.should_include(Path::new("dir1/subdir/file.txt"), false),
            "dir1/subdir/file.txt should be excluded"
        );
        assert!(
            filter.should_include(Path::new("dir2/keep.txt"), false),
            "dir2/keep.txt should be included"
        );
        assert!(
            !filter.should_include(Path::new("exclude.log"), false),
            "exclude.log should be excluded"
        );
    }

    #[test]
    fn test_directory_pattern_vs_file_pattern() {
        let mut filter = FilterEngine::new();
        // Pattern WITH trailing slash - directory only
        filter.add_exclude("build/").unwrap();

        // Should exclude the directory and everything in it
        assert!(!filter.should_include(Path::new("build/output.txt"), false));
        assert!(!filter.should_include(Path::new("build/nested/file.rs"), false));

        // Pattern WITHOUT trailing slash - matches file or directory basename
        let mut filter2 = FilterEngine::new();
        filter2.add_exclude("build").unwrap();

        // Should exclude anything named "build" (file or dir) - basename matching
        assert!(!filter2.should_include(Path::new("build"), false)); // file named "build"
        assert!(!filter2.should_include(Path::new("build"), true)); // directory named "build"
        assert!(!filter2.should_include(Path::new("other/build"), false)); // basename is "build"
        assert!(filter2.should_include(Path::new("build/output.txt"), false)); // basename is "output.txt", not "build"
        assert!(filter2.should_include(Path::new("building"), false)); // basename is "building", not "build"
    }

    #[test]
    fn long_filter_prefixes_and_clear_use_rule_order() {
        let mut filter = FilterEngine::new();
        filter.add_rule("exclude obsolete").unwrap();
        filter.add_rule("!").unwrap();
        filter.add_rule("include important.log").unwrap();
        filter.add_rule("exclude *.log").unwrap();
        assert!(filter.should_include(Path::new("obsolete"), false));
        assert!(filter.should_include(Path::new("important.log"), false));
        assert!(filter.should_exclude(Path::new("ordinary.log"), false));
        assert!(filter.add_rule("bogus pattern").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn wildcard_filters_match_opaque_unix_path_bytes() {
        use std::os::unix::ffi::OsStrExt;

        let path = |bytes: &'static [u8]| Path::new(OsStr::from_bytes(bytes));
        let mut filter = FilterEngine::new();
        filter.add_exclude("/logs/*.log").unwrap();
        filter.add_exclude("**/cache-?/").unwrap();
        assert!(filter.should_exclude(path(b"logs/\xff.log"), false));
        assert!(filter.should_include(path(b"logs/nested/\xff.log"), false));
        assert!(filter.should_include(path(b"logs/\xff.txt"), false));
        assert!(filter.should_exclude(path(b"deep/cache-\xff/child"), false));
        let mut literal = FilterEngine::new();
        literal.add_exclude("�.log").unwrap();
        assert!(literal.should_include(path(b"\xff.log"), false));
    }

    #[test]
    fn test_filter_engine_serialization_roundtrip() {
        let mut filter = FilterEngine::new();
        filter.add_exclude(".git").unwrap();
        filter.add_exclude(".git/**").unwrap();
        filter.add_include("*.rs").unwrap();
        filter.add_exclude("target/**").unwrap();

        let rules = filter.to_rule_strings();
        assert_eq!(rules.len(), 4);
        assert_eq!(rules[0], "- .git");
        assert_eq!(rules[1], "- .git/**");
        assert_eq!(rules[2], "+ *.rs");
        assert_eq!(rules[3], "- target/**");

        let restored = FilterEngine::from_rule_strings(&rules).unwrap();
        assert!(!restored.should_include(Path::new(".git/config"), true));
        assert!(restored.should_include(Path::new("src/main.rs"), false));
        assert!(!restored.should_include(Path::new("target/debug/sy"), false));
    }

    #[test]
    fn test_filter_engine_empty_serialization() {
        let filter = FilterEngine::new();
        let rules = filter.to_rule_strings();
        assert!(rules.is_empty());

        let restored = FilterEngine::from_rule_strings(&rules).unwrap();
        assert!(restored.should_include(Path::new("anything.txt"), false));
    }

    // === Proptest: filter engine properties ===

    use proptest::prelude::*;
    use proptest::string::string_regex;

    proptest! {
        /// Adding a pattern should never panic
        #[test]
        fn prop_filter_add_no_panic(
            pattern in string_regex("[a-zA-Z0-9/_.*-]{1,30}").unwrap(),
        ) {
            let mut filter = FilterEngine::new();
            // May return Err for invalid globs, but must not panic
            let _ = filter.add_exclude(&pattern);
            let _ = filter.add_include(&pattern);
        }

        /// Empty filter engine should include everything
        #[test]
        fn prop_empty_filter_includes_all(
            path in string_regex("[a-zA-Z0-9/_.-]{1,50}").unwrap(),
            is_dir in any::<bool>(),
        ) {
            let filter = FilterEngine::new();
            prop_assert!(filter.should_include(Path::new(&path), is_dir));
        }

        /// Serialization round-trip: filter rules should survive to_rule_strings -> from_rule_strings
        #[test]
        fn prop_filter_serialization_roundtrip(
            patterns in prop::collection::vec(string_regex("[a-zA-Z0-9/*_.-]{1,20}").unwrap(), 0..6),
        ) {
            let mut filter = FilterEngine::new();
            for (i, p) in patterns.iter().enumerate() {
                if i % 2 == 0 {
                    let _ = filter.add_exclude(p);
                } else {
                    let _ = filter.add_include(p);
                }
            }

            // Serialize and restore
            let rules = filter.to_rule_strings();
            if let Ok(restored) = FilterEngine::from_rule_strings(&rules) {
                // Test on a few paths
                for test_path in &["src/main.rs", "target/debug/sy", ".git/config", "file.txt"] {
                    let p = Path::new(test_path);
                    // Both filters should agree on test paths
                    prop_assert_eq!(
                        filter.should_include(p, false),
                        restored.should_include(p, false),
                        "disagreement on {}", test_path
                    );
                }
            }
        }
    }
}
