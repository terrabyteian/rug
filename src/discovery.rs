use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::config::Config;
use crate::module::{Module, ModuleKind};

/// Walk `root` and return discovered terraform modules.
///
/// Root modules: directories with configuration files AND backend/cloud/lock
/// signals. Library modules: directories with configuration files but no
/// signals (excluded unless `config.show_library_modules` is true).
///
/// Directories that can't be read are passed over, except the root: without it
/// a project that is gone would look like one with no modules.
pub fn discover(root: &Path, config: &Config) -> Result<Vec<Module>> {
    std::fs::read_dir(root).with_context(|| format!("reading {}", root.display()))?;
    let ignore: HashSet<&str> = config.ignore_dirs.iter().map(|s| s.as_str()).collect();
    let mut modules = Vec::new();

    let walker = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            // Skip ignored directories, but never the root: it was asked for.
            if e.depth() > 0 && e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                return !ignore.contains(name.as_ref());
            }
            true
        });

    for entry in walker.flatten() {
        if !entry.file_type().is_dir() {
            continue;
        }
        let dir = entry.path().to_path_buf();
        let Some(kind) = classify_dir(&dir) else {
            continue;
        };

        if kind == ModuleKind::Library && !config.show_library_modules {
            continue;
        }

        modules.push(Module::new(dir, root, kind));
    }

    modules.sort_by(|a, b| a.display_name.cmp(&b.display_name));
    Ok(modules)
}

/// Classify a directory as Root, Library, or None (not a tf module).
fn classify_dir(dir: &Path) -> Option<ModuleKind> {
    let config_files = collect_config_files(dir);
    if config_files.is_empty() {
        return None;
    }

    // Check for lock file or state file (strong signals).
    if dir.join(".terraform.lock.hcl").exists()
        || dir.join("terraform.tfstate").exists()
        || dir.join("terraform.tfstate.d").exists()
    {
        return Some(ModuleKind::Root);
    }

    // Check for a backend or cloud block in any configuration file.
    if config_files
        .iter()
        .any(|f| file_declares_backend_or_cloud(f))
    {
        return Some(ModuleKind::Root);
    }

    Some(ModuleKind::Library)
}

/// File-name suffixes terraform/tofu load as configuration. `.tofu` and
/// `.tofu.json` are OpenTofu-only, but they are accepted whatever binary is
/// configured: only a repo written for OpenTofu contains them, so gating on
/// the binary would only hide modules, never correct a classification.
/// Matched on the whole name because `Path::extension` of `main.tf.json` is
/// `json`.
const CONFIG_SUFFIXES: [&str; 4] = [".tf", ".tf.json", ".tofu", ".tofu.json"];

/// Whether a configuration file is in JSON syntax (vs native HCL).
fn is_json_config(name: &str) -> bool {
    name.ends_with(".json")
}

/// Whether terraform/tofu would load `name` as a configuration file.
fn is_config_file_name(name: &str) -> bool {
    // terraform skips dotfiles and editor backup/lock files (`~` suffix,
    // `#...#`); mirroring that also keeps a bare `.tf` from matching.
    if name.starts_with('.') || name.ends_with('~') || name.starts_with('#') {
        return false;
    }
    CONFIG_SUFFIXES.iter().any(|s| name.ends_with(s))
}

fn collect_config_files(dir: &Path) -> Vec<PathBuf> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .flatten()
            .filter(|e| {
                // `Path::is_file` follows symlinks, as terraform does when it
                // loads configuration (`DirEntry::file_type` does not).
                is_config_file_name(&e.file_name().to_string_lossy()) && e.path().is_file()
            })
            .map(|e| e.path())
            .collect(),
        Err(_) => vec![],
    }
}

/// Returns true if the file declares a `backend` or `cloud` block, either of
/// which makes the directory a deployable root before its first `init`.
fn file_declares_backend_or_cloud(path: &Path) -> bool {
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    if is_json_config(&name) {
        json_declares_backend_or_cloud(&content)
    } else {
        hcl_declares_backend_or_cloud(&content)
    }
}

/// Line heuristic for a `backend "type" { ... }` or `cloud { ... }` block
/// directly inside a top-level `terraform { ... }` block, the only place
/// terraform accepts one.
///
/// Both are common words, so this tracks brace depth: the line counts only at
/// depth 1 of a block opened by a top-level `terraform` line. That rules out
/// `backend = "s3"` in a `terraform_remote_state` data source (which would
/// turn a library module into one `apply` runs on), `cloud = ...` arguments,
/// and blocks nested in resources, providers or modules. Braces inside
/// `"..."` strings and after `#` / `//` comments are ignored. Not covered:
/// heredocs and `/* */` comments containing unbalanced braces, and a
/// `terraform { cloud {` written on a single line.
fn hcl_declares_backend_or_cloud(content: &str) -> bool {
    let mut depth: usize = 0;
    let mut in_terraform = false;
    for line in content.lines() {
        let code = strip_hcl_comment(line);
        let trimmed = code.trim();
        // A `{` alone on the next line still opens the block named above it.
        if depth == 0 && !trimmed.is_empty() && !trimmed.starts_with('{') {
            in_terraform = first_word(trimmed) == "terraform";
        } else if depth == 1 && in_terraform {
            let word = first_word(trimmed);
            let after = trimmed[word.len()..].trim_start();
            match word {
                "cloud" if after.starts_with('{') => return true,
                "backend" if !after.is_empty() && !after.starts_with('=') => return true,
                _ => {}
            }
        }
        for c in unquoted_chars(code) {
            match c {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    false
}

/// The leading identifier of an HCL line (up to whitespace or `{`).
fn first_word(trimmed: &str) -> &str {
    let end = trimmed
        .find(|c: char| c.is_whitespace() || c == '{')
        .unwrap_or(trimmed.len());
    &trimmed[..end]
}

/// The characters of `line` that are outside double-quoted strings.
fn unquoted_chars(line: &str) -> impl Iterator<Item = char> + '_ {
    let mut in_string = false;
    let mut escaped = false;
    line.chars().filter(move |&c| {
        if in_string {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_string = false,
                _ => {}
            }
            false
        } else if c == '"' {
            in_string = true;
            false
        } else {
            true
        }
    })
}

/// `line` up to its first `#` or `//` comment outside a string.
fn strip_hcl_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    let mut prev_slash = false;
    for (i, c) in line.char_indices() {
        if in_string {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '#' => return &line[..i],
            '/' if prev_slash => return &line[..i - 1],
            _ => {}
        }
        prev_slash = c == '/';
    }
    line
}

/// Whether a JSON-syntax configuration file has a `backend` or `cloud` key
/// under its top-level `terraform` key. JSON syntax lets a block be written
/// as an object or as an array of objects, so both are accepted.
fn json_declares_backend_or_cloud(content: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
        return false;
    };
    let has_key = |v: &serde_json::Value| {
        v.as_object()
            .is_some_and(|o| o.contains_key("backend") || o.contains_key("cloud"))
    };
    match value.get("terraform") {
        Some(serde_json::Value::Array(blocks)) => blocks.iter().any(has_key),
        Some(block) => has_key(block),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_tf_files_is_not_a_module() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(classify_dir(tmp.path()), None);
    }

    #[test]
    fn tf_with_lock_file_is_root() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("main.tf"), "").unwrap();
        std::fs::write(tmp.path().join(".terraform.lock.hcl"), "").unwrap();
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Root));
    }

    #[test]
    fn tf_with_tfstate_is_root() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("main.tf"), "").unwrap();
        std::fs::write(tmp.path().join("terraform.tfstate"), "").unwrap();
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Root));
    }

    #[test]
    fn tf_with_backend_block_is_root() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("main.tf"),
            "terraform {\n  backend \"s3\" {}\n}\n",
        )
        .unwrap();
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Root));
    }

    /// `backend` as an argument (every `terraform_remote_state` has one) is not
    /// a backend declaration.
    #[test]
    fn remote_state_backend_argument_is_library() {
        let tmp = dir_with(
            "main.tf",
            concat!(
                "data \"terraform_remote_state\" \"net\" {\n",
                "  backend = \"s3\"\n",
                "  config = {\n",
                "    bucket = \"b\"\n",
                "  }\n",
                "}\n",
            ),
        );
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Library));
    }

    /// Symlinked configuration files count, as they do for terraform; a
    /// dangling link does not.
    #[cfg(unix)]
    #[test]
    fn symlinked_config_files_are_read() {
        let shared = dir_with("backend.tf", "terraform {\n  backend \"s3\" {}\n}\n");
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("backend.tf");
        std::os::unix::fs::symlink(shared.path().join("backend.tf"), &link).unwrap();
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Root));

        std::fs::remove_file(shared.path().join("backend.tf")).unwrap();
        assert_eq!(classify_dir(tmp.path()), None);
    }

    #[test]
    fn tf_only_is_library() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("main.tf"), "resource \"x\" \"y\" {}\n").unwrap();
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Library));
    }

    /// A temp dir holding one file `name` with `content`.
    fn dir_with(name: &str, content: &str) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(name), content).unwrap();
        tmp
    }

    #[test]
    fn tf_json_only_is_a_module() {
        let tmp = dir_with("main.tf.json", r#"{"resource": {}}"#);
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Library));
    }

    #[test]
    fn tofu_only_is_a_module() {
        let tmp = dir_with("main.tofu", "resource \"x\" \"y\" {}\n");
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Library));
    }

    #[test]
    fn tofu_json_only_is_a_module() {
        let tmp = dir_with("main.tofu.json", "{}");
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Library));
    }

    #[test]
    fn unrelated_json_and_hidden_files_are_not_modules() {
        let tmp = dir_with("package.json", "{}");
        std::fs::write(tmp.path().join(".tf"), "").unwrap();
        std::fs::write(tmp.path().join(".hidden.tf"), "").unwrap();
        std::fs::write(tmp.path().join("main.tf~"), "").unwrap();
        assert_eq!(classify_dir(tmp.path()), None);
    }

    #[test]
    fn tofu_with_backend_block_is_root() {
        let tmp = dir_with("main.tofu", "terraform {\n  backend \"s3\" {}\n}\n");
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Root));
    }

    #[test]
    fn tf_with_cloud_block_is_root() {
        let tmp = dir_with(
            "main.tf",
            "terraform {\n  required_version = \">= 1.1\"\n  cloud {\n    organization = \"acme\"\n    workspaces {\n      name = \"prod\"\n    }\n  }\n}\n",
        );
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Root));
    }

    #[test]
    fn cloud_block_with_brace_on_next_line_is_root() {
        let tmp = dir_with("main.tf", "terraform\n{\n  cloud{\n  }\n}\n");
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Root));
    }

    #[test]
    fn cloud_outside_terraform_block_is_library() {
        // `cloud` as an argument, as a block nested in a resource, as a
        // provider name, inside a string and in a comment: none declare a
        // cloud backend.
        let tmp = dir_with(
            "main.tf",
            concat!(
                "# cloud {\n",
                "provider \"cloud\" {}\n",
                "resource \"x\" \"y\" {\n",
                "  cloud = \"aws\"\n",
                "  name  = \"}{\"\n",
                "  cloud {\n",
                "    region = \"us\"\n",
                "  }\n",
                "}\n",
                "terraform {\n",
                "  required_providers {\n",
                "    cloud {\n",
                "    }\n",
                "  }\n",
                "  // cloud {\n",
                "  cloud_thing = {}\n",
                "}\n",
            ),
        );
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Library));
    }

    #[test]
    fn tf_json_with_backend_is_root() {
        let tmp = dir_with(
            "main.tf.json",
            r#"{"terraform": {"backend": {"s3": {"bucket": "b"}}}}"#,
        );
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Root));
    }

    #[test]
    fn tf_json_with_cloud_in_block_array_is_root() {
        let tmp = dir_with(
            "main.tf.json",
            r#"{"terraform": [{"required_version": ">= 1.1"}, {"cloud": {"organization": "acme"}}]}"#,
        );
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Root));
    }

    #[test]
    fn tofu_json_with_backend_is_root() {
        let tmp = dir_with(
            "backend.tofu.json",
            r#"{"terraform": {"backend": {"local": {}}}}"#,
        );
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Root));
    }

    #[test]
    fn tf_json_backend_outside_terraform_is_library() {
        // A `backend`/`cloud` key anywhere but directly under `terraform`
        // (here: a resource attribute) is not a backend declaration.
        let tmp = dir_with(
            "main.tf.json",
            r#"{"resource": {"x": {"y": {"backend": "s3", "cloud": "aws"}}}}"#,
        );
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Library));
    }

    #[test]
    fn malformed_tf_json_is_library() {
        let tmp = dir_with("main.tf.json", "{ not json");
        assert_eq!(classify_dir(tmp.path()), Some(ModuleKind::Library));
    }

    /// `ignore_dirs` prunes the walk; it does not veto where the walk starts.
    #[test]
    fn a_root_named_like_an_ignored_directory_is_still_searched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("legacy");
        for dir in [root.join("app"), root.join("app/legacy")] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("main.tf"), "").unwrap();
            std::fs::write(dir.join(".terraform.lock.hcl"), "").unwrap();
        }
        let config = Config {
            ignore_dirs: vec!["legacy".to_string()],
            ..Default::default()
        };
        let names: Vec<String> = discover(&root, &config)
            .unwrap()
            .into_iter()
            .map(|m| m.display_name)
            .collect();
        assert_eq!(names, ["app"]);
    }
}
