use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Classification of a terraform module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleKind {
    /// Has backend/cloud/state signals — deployable. Shown by default.
    Root,
    /// Has configuration files but no backend/cloud/state signals — reusable library.
    Library,
}

/// A discovered terraform module directory.
#[derive(Debug, Clone)]
pub struct Module {
    /// Absolute path to the module directory.
    pub path: PathBuf,
    /// Human-friendly name: the path relative to the discovery root, `.` for
    /// the root itself. Control characters are escaped, because this is printed
    /// to the terminal and a directory name can hold anything but `/` and NUL.
    pub display_name: String,
    pub kind: ModuleKind,
}

impl Module {
    pub fn new(path: PathBuf, root: &Path, kind: ModuleKind) -> Self {
        let display_name = display_name(&path, root);
        Self {
            path,
            display_name,
            kind,
        }
    }

    pub fn is_root(&self) -> bool {
        self.kind == ModuleKind::Root
    }
}

/// The user's `TF_DATA_DIR`. Tests that don't pass one in never see it, so
/// they don't depend on the environment they run in.
pub fn tf_data_dir() -> Option<OsString> {
    std::env::var_os("TF_DATA_DIR").filter(|_| !cfg!(test))
}

/// Where terraform keeps what `init` sets up for the module at `path`, the
/// selected workspace included: `TF_DATA_DIR`, or `.terraform`.
pub fn data_dir(path: &Path) -> PathBuf {
    data_dir_in(path, tf_data_dir().as_deref())
}

/// Testable core of `data_dir`. A relative `TF_DATA_DIR` is relative to the
/// module, because that is the directory terraform runs in.
pub fn data_dir_in(path: &Path, tf_data_dir: Option<&OsStr>) -> PathBuf {
    let dir = tf_data_dir.filter(|dir| !dir.is_empty());
    path.join(dir.unwrap_or(OsStr::new(".terraform")))
}

/// How a directory under `root` is shown; see `Module::display_name`.
pub fn display_name(path: &Path, root: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    if relative.is_empty() {
        ".".to_string()
    } else {
        escape_controls(&relative)
    }
}

/// `s` with every control character written as its Rust escape (`\n`,
/// `\u{1b}`), so a hostile name can neither drive the terminal nor forge extra
/// lines in a confirmation prompt.
fn escape_controls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(path: &str) -> String {
        Module::new(PathBuf::from(path), Path::new("/r"), ModuleKind::Root).display_name
    }

    #[test]
    fn display_name_is_relative_and_never_empty() {
        assert_eq!(name("/r/infra/vpc"), "infra/vpc");
        assert_eq!(name("/r"), ".");
    }

    /// A directory name cannot put escapes or line breaks on the terminal.
    #[test]
    fn display_name_escapes_control_characters() {
        assert_eq!(
            name("/r/a\nb\x1b]52;c;eA==\x07é"),
            "a\\nb\\u{1b}]52;c;eA==\\u{7}é"
        );
    }
}
