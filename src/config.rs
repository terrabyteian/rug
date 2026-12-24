use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
// Unknown keys are errors: ignoring a misspelt `parallelism` or `ignore_dirs`
// would run with a default the user meant to change. No released key has ever
// been removed; one that is needs a message of its own here.
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Path to the terraform/tofu binary.
    pub binary: String,
    /// Maximum number of concurrent terraform processes.
    pub parallelism: usize,
    /// Directories to ignore during module discovery.
    pub ignore_dirs: Vec<String>,
    /// Also list library modules (those without backend/lock signals) in
    /// `rug list`. The TUI and the run subcommands only ever act on root modules.
    pub show_library_modules: bool,
    /// Let `rug ctl` talk to the TUI over a local socket.
    pub control: bool,
    /// Path of the `rug.toml` this config came from; `None` when using defaults.
    #[serde(skip)]
    pub source: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            binary: String::new(), // populated by resolve_binary()
            parallelism: 4,
            ignore_dirs: vec![
                ".terraform".into(),
                ".git".into(),
                "node_modules".into(),
                ".terragrunt-cache".into(),
            ],
            show_library_modules: false,
            control: true,
            source: None,
        }
    }
}

impl Config {
    /// Load config from the nearest `rug.toml` at or above `dir`, falling back to
    /// the nearest one at or above the current directory, then to defaults; detect
    /// the binary if the file didn't set one.
    pub fn load(dir: &Path) -> Result<Self> {
        let env_override = std::env::var("TF_BINARY").ok();
        Self::load_with(dir, env_override.as_deref())
    }

    /// Testable core of `load`: takes the `TF_BINARY` override as a parameter
    /// so tests never depend on the real environment.
    fn load_with(dir: &Path, env_override: Option<&str>) -> Result<Self> {
        // Paired with the directory each walk started from: whose tree this is
        // decides whose config is trusted (`check_owner`).
        let found = find_config_file(dir)
            .map(|path| (path, dir.to_path_buf()))
            .or_else(|| {
                let cwd = std::env::current_dir().ok()?;
                find_config_file(&cwd).map(|path| (path, cwd))
            });

        let mut cfg = match &found {
            Some((path, start)) => Self::from_file(path, start)?,
            None => Self::default(),
        };
        cfg.source = found.map(|(path, _)| path);

        cfg.binary = resolve_binary(env_override, &cfg.binary, binary_on_path)?;
        Ok(cfg)
    }

    /// Read and parse a `rug.toml` that is known to exist. Unlike discovery, a file
    /// that is present but unreadable or malformed is an error rather than a miss —
    /// otherwise a typo would silently hand the run to an ancestor's config.
    fn from_file(path: &Path, start: &Path) -> Result<Self> {
        let mut file = std::fs::File::open(path).with_context(|| path.display().to_string())?;
        // Checked on the open file, so it cannot be swapped before the read.
        check_owner(path, &file, start)?;
        let mut content = String::new();
        file.read_to_string(&mut content)
            .with_context(|| path.display().to_string())?;
        let cfg: Self = toml::from_str(&content).with_context(|| path.display().to_string())?;
        // Zero permits would park every task on the semaphore forever.
        if cfg.parallelism == 0 {
            bail!("{}: parallelism must be at least 1", path.display());
        }
        Ok(cfg)
    }
}

/// Refuse a `rug.toml` that belongs to some other user.
///
/// `binary` names a program rug runs with the caller's credentials, and outside
/// a repo and `$HOME` the walk goes all the way to `/`. On a shared host that
/// would let anyone who can write to `/tmp` pick the binary for every project
/// below it. An error rather than a skip: silently ignoring a config the user
/// can see would be just as surprising.
#[cfg(unix)]
fn check_owner(path: &Path, file: &std::fs::File, start: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let owner = file
        .metadata()
        .with_context(|| path.display().to_string())?
        .uid();
    let start_owner = std::fs::metadata(start).ok().map(|m| m.uid());
    // SAFETY: geteuid is a plain syscall that cannot fail.
    let user = unsafe { libc::geteuid() };
    if !owner_is_trusted(owner, user, start_owner) {
        bail!(
            "{}: owned by another user (uid {owner}), refusing to use it; \
            put a rug.toml of your own nearer to the modules",
            path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_owner(_path: &Path, _file: &std::fs::File, _start: &Path) -> Result<()> {
    Ok(())
}

/// Trusted owners are the user, root, and whoever owns the directory the walk
/// started from. The last keeps a repo bind-mounted into a container (files
/// owned by the host's uid, rug running as root or a CI user) working, and
/// gives nothing away: running terraform there already runs that owner's code.
fn owner_is_trusted(owner: u32, user: u32, start_owner: Option<u32>) -> bool {
    owner == user || owner == 0 || Some(owner) == start_owner
}

/// Walk up from `start` to the nearest `rug.toml`, using `$HOME` as the ceiling.
fn find_config_file(start: &Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    find_config_file_in(start, home.as_deref())
}

/// Testable core of config discovery: takes the home directory as a parameter so
/// tests can pin the ceiling inside a tempdir instead of depending on the real
/// `$HOME` (a tempdir lives outside `$HOME` with no repo above it, so an unbounded
/// walk would escape into the real filesystem).
///
/// The walk is bounded so a `rug.toml` in an unrelated ancestor can never silently
/// configure a run: it stops after the directory holding `.git` (the repo root),
/// after `home`, or at the filesystem root, whichever comes first. Each boundary
/// check runs *after* that directory's own candidate check, so the repo root's (or
/// home's) own `rug.toml` still counts.
fn find_config_file_in(start: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let start = canonical(start);
    let home = home.map(canonical);

    for dir in start.ancestors() {
        let candidate = dir.join("rug.toml");
        if candidate.is_file() {
            return Some(candidate);
        }
        // `.git` is a file, not a directory, in worktrees and submodules.
        if dir.join(".git").exists() || home.as_deref() == Some(dir) {
            break;
        }
    }
    None
}

/// `Path::new(".").ancestors()` yields only `"."`, so a relative start would never
/// walk.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Resolve which terraform binary to use.
///
/// Priority:
/// 1. `TF_BINARY` env var
/// 2. `rug.toml` `binary` field
/// 3. `tofu` if on PATH
/// 4. `terraform` if on PATH
/// 5. Error
///
/// Takes the env override, the configured value, and a PATH predicate as
/// parameters so tests never need to mutate real env vars or touch the real
/// PATH. An empty override or configured value counts as unset.
fn resolve_binary(
    env_override: Option<&str>,
    configured: &str,
    on_path: impl Fn(&str) -> bool,
) -> Result<String> {
    for explicit in [env_override.unwrap_or(""), configured] {
        if !explicit.is_empty() {
            return Ok(explicit.to_string());
        }
    }

    for candidate in &["tofu", "terraform"] {
        if on_path(candidate) {
            return Ok(candidate.to_string());
        }
    }

    bail!(
        "Neither 'tofu' nor 'terraform' found on PATH. \
        Install one or set TF_BINARY env var."
    );
}

/// Pure PATH scan for an executable named `bin` — replaces shelling out to
/// `which`. On unix, requires a regular file with any exec bit set; on other
/// platforms, just checks the file exists (no exec-bit concept via std).
fn binary_on_path(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };

    std::env::split_paths(&path_var).any(|dir| is_executable(&dir.join(bin)))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_override_wins() {
        let result = resolve_binary(Some("custom-tf"), "from-file", |_| true);
        assert_eq!(result.unwrap(), "custom-tf");
    }

    #[test]
    fn empty_env_override_ignored() {
        let result = resolve_binary(Some(""), "", |bin| bin == "terraform");
        assert_eq!(result.unwrap(), "terraform");
    }

    #[test]
    fn configured_binary_beats_path_detection() {
        let result = resolve_binary(None, "from-file", |_| true);
        assert_eq!(result.unwrap(), "from-file");
    }

    #[test]
    fn tofu_preferred_over_terraform() {
        let result = resolve_binary(None, "", |_| true);
        assert_eq!(result.unwrap(), "tofu");
    }

    #[test]
    fn nothing_found_errors() {
        let result = resolve_binary(None, "", |_| false);
        assert!(result.is_err());
    }

    /// Every discovery test pins `home` inside the tempdir; see
    /// `find_config_file_in` for why the real `$HOME` won't do.
    fn find(start: &Path, home: &Path) -> Option<PathBuf> {
        find_config_file_in(start, Some(home))
    }

    fn mkdir(base: &Path, rel: &str) -> PathBuf {
        let path = base.join(rel);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_config(dir: &Path) -> PathBuf {
        let path = dir.join("rug.toml");
        std::fs::write(&path, "parallelism = 3\n").unwrap();
        canonical(&path)
    }

    #[test]
    fn finds_config_in_start_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = write_config(tmp.path());

        assert_eq!(find(tmp.path(), tmp.path()), Some(cfg));
    }

    #[test]
    fn walks_up_to_nearest_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = write_config(tmp.path());
        let start = mkdir(tmp.path(), "a/b/c");

        assert_eq!(find(&start, tmp.path()), Some(cfg));
    }

    #[test]
    fn nearest_ancestor_wins() {
        let tmp = tempfile::tempdir().unwrap();
        write_config(tmp.path());
        let nearer = write_config(&mkdir(tmp.path(), "a"));
        let start = mkdir(tmp.path(), "a/b");

        assert_eq!(find(&start, tmp.path()), Some(nearer));
    }

    #[test]
    fn stops_at_repo_root() {
        let tmp = tempfile::tempdir().unwrap();
        write_config(tmp.path());
        let repo = mkdir(tmp.path(), "repo");
        std::fs::create_dir(repo.join(".git")).unwrap();
        let start = mkdir(tmp.path(), "repo/envs");

        assert_eq!(find(&start, tmp.path()), None);
    }

    #[test]
    fn repo_root_own_config_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = mkdir(tmp.path(), "repo");
        std::fs::create_dir(repo.join(".git")).unwrap();
        let cfg = write_config(&repo);
        let start = mkdir(tmp.path(), "repo/envs");

        assert_eq!(find(&start, tmp.path()), Some(cfg));
    }

    #[test]
    fn git_file_is_a_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        write_config(tmp.path());
        let repo = mkdir(tmp.path(), "repo");
        // Worktrees and submodules use a `.git` file rather than a directory.
        std::fs::write(repo.join(".git"), "gitdir: /elsewhere\n").unwrap();
        let start = mkdir(tmp.path(), "repo/envs");

        assert_eq!(find(&start, tmp.path()), None);
    }

    #[test]
    fn stops_at_home() {
        let tmp = tempfile::tempdir().unwrap();
        write_config(tmp.path());
        let home = mkdir(tmp.path(), "h");
        let start = mkdir(tmp.path(), "h/x");

        assert_eq!(find(&start, &home), None);
    }

    #[test]
    fn home_own_config_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let home = mkdir(tmp.path(), "h");
        let cfg = write_config(&home);
        let start = mkdir(tmp.path(), "h/x");

        assert_eq!(find(&start, &home), Some(cfg));
    }

    #[test]
    fn no_config_anywhere() {
        let tmp = tempfile::tempdir().unwrap();
        let start = mkdir(tmp.path(), "a/b");

        assert_eq!(find(&start, tmp.path()), None);
    }

    #[test]
    fn load_reads_config_from_start_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = write_config(tmp.path());
        std::fs::write(&cfg_path, "binary = \"from-dir\"\n").unwrap();

        let cfg = Config::load_with(tmp.path(), None).unwrap();
        assert_eq!(cfg.binary, "from-dir");
        assert_eq!(cfg.source, Some(cfg_path.clone()));

        // TF_BINARY outranks the file's `binary`, as the README documents.
        let cfg = Config::load_with(tmp.path(), Some("from-env")).unwrap();
        assert_eq!(cfg.binary, "from-env");
        assert_eq!(cfg.source, Some(cfg_path));
    }

    /// A stranger's config is refused; the user's own, root's, and one owned by
    /// whoever owns the tree (a repo mounted into a container) are not.
    #[test]
    fn only_a_strangers_config_is_untrusted() {
        assert!(owner_is_trusted(501, 501, Some(501)));
        assert!(owner_is_trusted(0, 501, Some(501)));
        assert!(owner_is_trusted(1000, 0, Some(1000)));
        assert!(!owner_is_trusted(666, 501, Some(501)));
        assert!(!owner_is_trusted(666, 0, Some(1000)));
        assert!(!owner_is_trusted(666, 501, None));
    }

    /// `parallelism = 0` would park every task on a zero-permit semaphore.
    #[test]
    fn zero_parallelism_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("rug.toml"), "parallelism = 0\n").unwrap();

        let err = Config::load_with(tmp.path(), Some("tf")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("parallelism"), "error should say why: {msg}");
    }

    #[test]
    fn control_is_on_unless_turned_off() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = write_config(tmp.path());
        assert!(Config::load_with(tmp.path(), Some("tf")).unwrap().control);
        std::fs::write(cfg_path, "control = false\n").unwrap();
        assert!(!Config::load_with(tmp.path(), Some("tf")).unwrap().control);
    }

    /// A misspelt key must not leave the default in force. `source` is a field
    /// of `Config` but not a key, so it is refused and not offered as one.
    #[test]
    fn unknown_key_is_an_error_that_says_where_and_what_is_valid() {
        let tmp = tempfile::tempdir().unwrap();
        for key in ["paralellism", "source"] {
            let content = format!("binary = \"tf\"\n{key} = 1\n");
            std::fs::write(tmp.path().join("rug.toml"), content).unwrap();

            let err = Config::load_with(tmp.path(), Some("tf")).unwrap_err();
            let msg = format!("{err:#}");
            for part in ["rug.toml", "line 2", &format!("`{key}`"), "`parallelism`"] {
                assert!(msg.contains(part), "no {part} in: {msg}");
            }
            let (_, valid) = msg.split_once("expected").unwrap();
            assert!(!valid.contains("source"), "offers `source`: {msg}");
        }
    }

    /// Every documented key, so that none is refused by mistake.
    #[test]
    fn every_documented_key_is_accepted() {
        let readme = include_str!("../README.md");
        let (_, rest) = readme.split_once("```toml\n").unwrap();
        let (example, _) = rest.split_once("```").unwrap();
        let cfg: Config = toml::from_str(example).unwrap();
        assert_eq!(cfg.binary, "tofu");
    }

    #[test]
    fn malformed_config_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("rug.toml"), "parallelism = \"four\"\n").unwrap();

        let err = Config::load_with(tmp.path(), Some("tf")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("rug.toml"),
            "error should name the file: {msg}"
        );
    }
}
