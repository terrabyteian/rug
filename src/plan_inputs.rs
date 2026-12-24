//! What a plan was made from: a hash of the files terraform reads by itself,
//! taken when the plan starts, so that the apply dialog can say when they have
//! changed since.
//!
//! Contents are compared, not timestamps: a `touch`, or a checkout away and
//! back, is not a change. Only the hash is kept, as tfvars can hold secrets.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::discovery::is_config_file_name;
use crate::module::data_dir;
use crate::state::normalize_path;

/// How much of one directory's files is read. What is over it is compared by
/// size and modification time, so that no file can hold up the event loop.
const READ_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
pub struct PlanInputs {
    /// The module's directory, then those of the local modules it calls, each
    /// with the hash of its files. A module it calls only since shows up as a
    /// change to a file in one of these.
    dirs: Vec<(PathBuf, u64)>,
}

/// Directories already hashed during one check: modules in a repo tend to
/// call the same local ones. The flag is whether it was read as the module
/// itself, which takes more files.
pub type Hashed = HashMap<(PathBuf, bool), u64>;

impl PlanInputs {
    pub fn read(module: &Path) -> Self {
        Self::read_in(module, &data_dir(module))
    }

    /// Testable core of `read`.
    fn read_in(module: &Path, data_dir: &Path) -> Self {
        let mut dirs = vec![(module.to_path_buf(), hash_dir(module, true))];
        for dir in local_modules(module, data_dir) {
            let hash = hash_dir(&dir, false);
            dirs.push((dir, hash));
        }
        Self { dirs }
    }

    /// Whether any of the files is different now, gone, or new.
    pub fn changed(&self, hashed: &mut Hashed) -> bool {
        self.dirs.iter().enumerate().any(|(i, (dir, then))| {
            let is_module = i == 0;
            let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            let now = hashed
                .entry((real, is_module))
                .or_insert_with(|| hash_dir(dir, is_module));
            now != then
        })
    }
}

/// The directories of the local modules that `module` calls, directly or not,
/// as the last `init` recorded them. What it downloaded is left out: only
/// another `init` changes that.
fn local_modules(module: &Path, data_dir: &Path) -> BTreeSet<PathBuf> {
    #[derive(serde::Deserialize)]
    struct Manifest {
        #[serde(rename = "Modules")]
        modules: Vec<Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        #[serde(rename = "Dir")]
        dir: PathBuf,
    }

    let manifest = read_file(&data_dir.join("modules/modules.json"), READ_LIMIT);
    let Some(manifest) = manifest.and_then(|m| serde_json::from_slice::<Manifest>(&m).ok()) else {
        return BTreeSet::new();
    };
    let downloaded = normalize_path(&data_dir.join("modules"));
    let dirs = manifest.modules.into_iter().map(|m| m.dir);
    dirs.filter(|dir| dir != Path::new("."))
        .map(|dir| module.join(dir))
        .filter(|dir| !normalize_path(dir).starts_with(&downloaded))
        .collect()
}

/// Whether terraform reads this file of the module it runs in without being
/// told to, besides the configuration.
fn is_module_input(name: &str) -> bool {
    let name = name.strip_suffix(".json").unwrap_or(name);
    name == "terraform.tfvars" || name.ends_with(".auto.tfvars") || name == ".terraform.lock.hcl"
}

/// Hash the names and contents of the files terraform reads in `dir`. What
/// can't be read hashes as just that, so it only counts once it changes.
fn hash_dir(dir: &Path, is_module: bool) -> u64 {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut names: Vec<OsString> = entries
        .map(|e| e.file_name())
        .filter(|name| {
            let name = name.to_string_lossy();
            is_config_file_name(&name) || (is_module && is_module_input(&name))
        })
        .collect();
    names.sort();

    let mut hasher = DefaultHasher::new();
    let mut left = READ_LIMIT;
    for name in names {
        let path = dir.join(&name);
        let meta = fs::metadata(&path).ok();
        // Opening anything else, such as a named pipe, could block.
        if meta.as_ref().is_some_and(|m| !m.is_file()) {
            continue;
        }
        name.hash(&mut hasher);
        let size = meta.as_ref().map_or(0, |m| m.len());
        if size > left {
            let modified = meta.and_then(|m| m.modified().ok());
            (size, modified).hash(&mut hasher);
        } else {
            read_file(&path, left).hash(&mut hasher);
            left -= size;
        }
    }
    hasher.finish()
}

/// At most `limit` bytes of a file, or `None` if it can't be read.
fn read_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let file = fs::File::open(path).ok()?;
    file.take(limit).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `app`, which calls `lib` and a downloaded module.
    fn tree() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("app/.terraform/modules/dl")).unwrap();
        fs::create_dir_all(root.join("lib")).unwrap();
        for file in [
            "app/main.tf",
            "app/extra.tofu",
            "app/.terraform/modules/dl/main.tf",
            "lib/main.tf",
        ] {
            fs::write(root.join(file), "a").unwrap();
        }
        fs::write(
            root.join("app/.terraform/modules/modules.json"),
            r#"{"Modules":[{"Key":"","Source":"","Dir":"."},
                {"Key":"l","Source":"../lib","Dir":"../lib"},
                {"Key":"dl","Source":"x/y/z","Dir":".terraform/modules/dl"}]}"#,
        )
        .unwrap();
        tmp
    }

    fn read(module: &Path) -> PlanInputs {
        PlanInputs::read_in(module, &module.join(".terraform"))
    }

    fn changed(inputs: &PlanInputs) -> bool {
        inputs.changed(&mut Hashed::new())
    }

    /// Every kind of file terraform picks up by itself counts, in the module
    /// and in the local modules it calls: edited, added and removed.
    #[test]
    fn notices_edited_added_and_removed_files() {
        let tmp = tree();
        let path = |file: &str| tmp.path().join(file);
        let inputs = read(&path("app"));
        assert!(!changed(&inputs));
        for file in ["app/main.tf", "app/extra.tofu", "lib/main.tf"] {
            fs::write(path(file), "b").unwrap();
            assert!(changed(&inputs), "edited {file}");
            fs::remove_file(path(file)).unwrap();
            assert!(changed(&inputs), "removed {file}");
            fs::write(path(file), "a").unwrap();
            assert!(!changed(&inputs), "restored {file}");
        }
        for file in [
            "app/new.tf",
            "app/new.tf.json",
            "app/new.tofu.json",
            "app/terraform.tfvars",
            "app/terraform.tfvars.json",
            "app/x.auto.tfvars",
            "app/x.auto.tfvars.json",
            "app/.terraform.lock.hcl",
            "lib/new.tf",
        ] {
            fs::write(path(file), "").unwrap();
            assert!(changed(&inputs), "added {file}");
            fs::remove_file(path(file)).unwrap();
        }
        assert!(!changed(&inputs));
    }

    /// With `TF_DATA_DIR` set, the modules a plan calls are listed there, and
    /// the downloaded ones are the ones in it.
    #[test]
    fn follows_a_custom_data_dir() {
        let tmp = tree();
        let path = |file: &str| tmp.path().join(file);
        fs::create_dir_all(path("data/modules/dl")).unwrap();
        fs::write(path("data/modules/dl/main.tf"), "a").unwrap();
        fs::write(
            path("data/modules/modules.json"),
            r#"{"Modules":[{"Key":"l","Source":"../lib","Dir":"../lib"},
                {"Key":"dl","Source":"x/y/z","Dir":"../data/modules/dl"}]}"#,
        )
        .unwrap();
        fs::remove_dir_all(path("app/.terraform")).unwrap();
        let inputs = PlanInputs::read_in(&path("app"), &path("app/../data"));
        fs::write(path("data/modules/dl/main.tf"), "b").unwrap();
        assert!(!changed(&inputs));
        fs::write(path("lib/main.tf"), "b").unwrap();
        assert!(changed(&inputs));
    }

    /// No warning about what a plan does not read, nor about files whose
    /// contents are the same.
    #[test]
    fn ignores_what_does_not_change_the_plan() {
        let tmp = tree();
        let path = |file: &str| tmp.path().join(file);
        let inputs = read(&path("app"));
        for file in [
            "app/README.md",
            "app/prod.tfvars",
            "app/terraform.tfstate",
            // Editors' lock and backup files.
            "app/.#main.tf",
            "app/main.tf~",
            // Only read in the module that runs.
            "lib/terraform.tfvars",
            "lib/.terraform.lock.hcl",
            "app/.terraform/modules/dl/main.tf",
        ] {
            fs::write(path(file), "b").unwrap();
            assert!(!changed(&inputs), "{file}");
        }
        fs::write(path("app/main.tf"), "a").unwrap();
        let file = fs::File::open(path("app/main.tf")).unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        fs::remove_dir_all(path("app/.terraform")).unwrap();
        assert!(!changed(&inputs));
    }

    /// Two modules that call the same one share its hash, and a directory
    /// that is both a module and called by one is read as each.
    #[test]
    fn a_check_hashes_a_shared_directory_once() {
        let tmp = tree();
        let app = read(&tmp.path().join("app"));
        let lib = read(&tmp.path().join("lib"));
        let mut hashed = Hashed::new();
        assert!(!app.changed(&mut hashed) && !app.changed(&mut hashed));
        assert_eq!(hashed.len(), 2);
        fs::write(tmp.path().join("lib/terraform.tfvars"), "").unwrap();
        assert!(lib.changed(&mut hashed));
        assert_eq!(hashed.len(), 3);
    }

    /// A file too big to read is still watched, and a named pipe, a dangling
    /// link or a missing directory neither blocks nor fails.
    #[cfg(unix)]
    #[test]
    fn odd_files_never_get_in_the_way() {
        let tmp = tree();
        let app = tmp.path().join("app");
        let big = app.join("big.auto.tfvars");
        let resize = |len| {
            let file = fs::File::create(&big).unwrap();
            file.set_len(len).unwrap();
        };
        resize(READ_LIMIT + 1);
        std::os::unix::fs::symlink("nowhere", app.join("dangling.tf")).unwrap();
        let pipe = std::ffi::CString::new(app.join("pipe.tf").to_str().unwrap()).unwrap();
        // SAFETY: a plain syscall on a path that lives through it.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);

        let inputs = read(&app);
        assert!(!changed(&inputs));
        resize(READ_LIMIT + 2);
        assert!(changed(&inputs));

        fs::remove_dir_all(&app).unwrap();
        assert!(changed(&inputs));
        assert!(!changed(&read(&app)));
    }
}
