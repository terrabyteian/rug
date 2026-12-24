use serde::Deserialize;
use std::path::{Path, PathBuf};

use crate::module::data_dir;

/// A single addressable resource instance from terraform state.
///
/// Matches one line of `terraform state list` output, e.g.:
///   "aws_vpc.main"
///   "null_resource.worker[0]"
///   "null_resource.zone[\"us-east-1\"]"
///   "module.net.module.subnets.null_resource.private[2]"
#[derive(Debug, Clone)]
pub struct StateResource {
    pub address: String,
    /// Full raw instance object (attributes, schema_version, sensitive_attributes, …).
    /// Used to power the resource detail view.
    pub instance: serde_json::Value,
}

impl StateResource {
    /// Returns true when the instance carries `"status": "tainted"`.
    pub fn is_tainted(&self) -> bool {
        self.instance.get("status").and_then(|v| v.as_str()) == Some("tainted")
    }

    /// The instance with every value its `sensitive_attributes` lists replaced
    /// by [`SENSITIVE_PLACEHOLDER`], plus how many values were hidden.
    pub fn masked_instance(&self) -> (serde_json::Value, usize) {
        let mut instance = self.instance.clone();
        let paths = self
            .instance
            .get("sensitive_attributes")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let hidden = match instance.get_mut("attributes") {
            Some(attributes) => {
                let (masked, hidden) = mask_sensitive(attributes, &paths);
                *attributes = masked;
                hidden
            }
            None => 0,
        };
        (instance, hidden)
    }
}

// ── Sensitive values ────────────────────────────────────────────────────────

/// What a sensitive value is replaced with in the resource detail view.
pub const SENSITIVE_PLACEHOLDER: &str = "(sensitive)";

/// One step of a `sensitive_attributes` path.
enum PathStep {
    /// An object attribute or a map key.
    Key(String),
    /// A list or tuple position.
    Index(usize),
}

/// Parse one `sensitive_attributes` step. State v4 (verified against tofu
/// 1.13) writes `{"type":"get_attr","value":"name"}` and
/// `{"type":"index","value":{"value":<key>,"type":"string"|"number"}}`; a
/// bare key under `index` is accepted too. `None` means a shape we don't
/// know, which the caller treats conservatively.
fn parse_step(step: &serde_json::Value) -> Option<PathStep> {
    let value = step.get("value")?;
    match step.get("type")?.as_str()? {
        "get_attr" => Some(PathStep::Key(value.as_str()?.to_string())),
        "index" => {
            let key = value.get("value").unwrap_or(value);
            match key {
                serde_json::Value::String(s) => Some(PathStep::Key(s.clone())),
                serde_json::Value::Number(n) => Some(PathStep::Index(n.as_u64()? as usize)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A dynamically-typed attribute (e.g. `terraform_data.input`) is stored as
/// `{"value": …, "type": …}`, but the sensitive path addresses the value
/// itself, so a step that misses on the wrapper has to look inside it.
fn dynamic_inner(node: &serde_json::Value) -> Option<&serde_json::Value> {
    let obj = node.as_object()?;
    (obj.len() == 2 && obj.contains_key("type"))
        .then(|| obj.get("value"))
        .flatten()
}

/// Replace every value in `attributes` that a `sensitive_attributes` path
/// (the instance's own list, verbatim) points at with
/// [`SENSITIVE_PLACEHOLDER`], returning the masked copy and how many values
/// were hidden.
///
/// Masking errs towards hiding too much: a step we can't parse, or one that
/// indexes into a scalar, hides the deepest value reached so far rather than
/// risk leaving the secret visible. A path to a key that simply isn't there
/// hides nothing, as there is no value to leak.
///
/// This only knows what the state file records. tofu 1.13 records both
/// config-derived sensitivity (a `sensitive = true` variable flowing into an
/// attribute) and provider-schema sensitivity (`random_password.result`,
/// `tls_private_key.private_key_pem`), but a state writer that leaves an
/// attribute out of `sensitive_attributes` leaves it visible here, exactly as
/// `tofu state show` does — e.g. `terraform_data.output` echoing a sensitive
/// `input` is not marked.
pub fn mask_sensitive(
    attributes: &serde_json::Value,
    sensitive_attributes: &serde_json::Value,
) -> (serde_json::Value, usize) {
    let mut out = attributes.clone();
    let Some(raw_paths) = sensitive_attributes.as_array() else {
        return (out, 0);
    };

    // Resolve every path to JSON locations first, then mask shortest first,
    // so a masked parent swallows its listed children instead of counting
    // them again.
    // Resolved against the original: masking one value must not change how the
    // next path reads its surroundings.
    let mut locations: Vec<Vec<String>> = Vec::new();
    for raw in raw_paths.iter().filter_map(|p| p.as_array()) {
        resolve_path(attributes, raw, Vec::new(), &mut locations);
    }
    locations.sort_by_key(Vec::len);

    let mut masked: Vec<Vec<String>> = Vec::new();
    for location in locations {
        if masked
            .iter()
            .any(|m| location.len() >= m.len() && location[..m.len()] == m[..])
        {
            continue;
        }
        if let Some(node) = pointer_mut(&mut out, &location) {
            *node = serde_json::Value::String(SENSITIVE_PLACEHOLDER.to_string());
            masked.push(location);
        }
    }
    (out, masked.len())
}

/// Walk `steps` down from `node` (which sits at `location`), pushing onto `out`
/// the JSON location (object keys and array positions as strings) of each value
/// to hide. Nothing is pushed when the path names a value that isn't present.
///
/// More than one location is possible because a dynamic attribute's
/// `{"value", "type"}` wrapper looks just like a user's own object with those
/// two keys, and a step named `value` or `type` fits both readings. Hiding what
/// either one points at is the only choice that cannot show the secret.
fn resolve_path(
    node: &serde_json::Value,
    steps: &[serde_json::Value],
    location: Vec<String>,
    out: &mut Vec<Vec<String>>,
) {
    use serde_json::Value;

    let Some((raw, rest)) = steps.split_first() else {
        out.push(location);
        return;
    };
    let Some(step) = parse_step(raw) else {
        out.push(location);
        return;
    };
    let below = |segment: String| {
        let mut l = location.clone();
        l.push(segment);
        l
    };

    let wrapped = dynamic_inner(node);
    if let Some(inner) = wrapped {
        resolve_path(inner, steps, below("value".to_string()), out);
    }
    match (&step, node) {
        (PathStep::Key(k), Value::Object(obj)) => {
            if let Some(child) = obj.get(k) {
                resolve_path(child, rest, below(k.clone()), out);
            }
        }
        (PathStep::Index(i), Value::Array(arr)) => {
            if let Some(child) = arr.get(*i) {
                resolve_path(child, rest, below(i.to_string()), out);
            }
        }
        (_, Value::Null) => {}
        // A position into a dynamic wrapper only makes sense inside it.
        (PathStep::Index(_), Value::Object(_)) if wrapped.is_some() => {}
        // A key into a list, a position into an object, or any step into a
        // scalar is a shape we don't understand, so hide what we have.
        _ => out.push(location),
    }
}

fn pointer_mut<'a>(
    root: &'a mut serde_json::Value,
    location: &[String],
) -> Option<&'a mut serde_json::Value> {
    location.iter().try_fold(root, |node, segment| match node {
        serde_json::Value::Object(obj) => obj.get_mut(segment),
        serde_json::Value::Array(arr) => arr.get_mut(segment.parse::<usize>().ok()?),
        _ => None,
    })
}

// ── Address helpers ─────────────────────────────────────────────────────────

/// Split `addr` into top-level `.`-separated segments, ignoring `.`s that are
/// inside a `[...]` index (which can itself hold a quoted string with dots and
/// backslash escapes, e.g. `module.net["us.east"].aws_vpc.x`).
fn split_top_segments(addr: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut start = 0;
    for (i, c) in addr.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            '[' if !in_string => depth += 1,
            ']' if !in_string => depth -= 1,
            '.' if depth == 0 && !in_string => {
                segments.push(&addr[start..i]);
                start = i + 1; // '.' is one byte
            }
            _ => {}
        }
    }
    segments.push(&addr[start..]);
    segments
}

/// The full module prefix of a resource address, or `None` for a root resource.
///
/// Consumes leading (`module`, name) segment pairs while the segment is
/// `module` and at least two segments remain after the pair (the leaf, which is
/// `type.name` for a managed resource or `data.type.name` for a data source).
/// Bracketed indices ride along with the name segment because the splitter is
/// bracket-aware.
pub fn module_prefix(addr: &str) -> Option<String> {
    let segments = split_top_segments(addr);
    let mut consumed = 0;
    // Pair (2 segments) + leaf (>= 2 segments) ⇒ need >= consumed + 4 total.
    while segments.get(consumed) == Some(&"module") && segments.len() >= consumed + 4 {
        consumed += 2;
    }
    if consumed == 0 {
        None
    } else {
        Some(segments[..consumed].join("."))
    }
}

/// True if `addr` is `prefix` itself, or a descendant of it (`prefix` followed
/// by `.` or `[`). So `module.net` does NOT cover `module.net2.x`, but it DOES
/// cover `module.net["a"].x` (a keyed instance of the same module call).
pub fn is_covered_by(addr: &str, prefix: &str) -> bool {
    if addr == prefix {
        return true;
    }
    match addr.strip_prefix(prefix) {
        Some(rest) => rest.starts_with('.') || rest.starts_with('['),
        None => false,
    }
}

/// True if the leaf part (after any module prefix) names a data source.
pub fn is_data_address(addr: &str) -> bool {
    let leaf = match module_prefix(addr) {
        Some(prefix) => addr[prefix.len()..].trim_start_matches('.'),
        None => addr,
    };
    leaf.starts_with("data.")
}

/// The result of reading a module's terraform state.
#[derive(Debug, Clone)]
pub enum StateContent {
    /// A background load is in flight; no content to show yet.
    Loading,
    /// Module has no data directory and no local state file.
    NotInitialized,
    /// Module is initialized but has no resources in state.
    NoState,
    /// Resources found in state.
    Resources(Vec<StateResource>),
    /// State could not be read or parsed; message is shown to the user.
    Error(String),
}

/// Read the terraform state for a module directory.
///
/// Initialization check: the data directory (`module::data_dir`) must exist, OR
/// a local state file must be present (handles modules whose `.terraform/` was
/// cleaned up).
///
/// For remote backends (S3, GCS, Azure, Terraform Cloud, etc.) runs `<binary>
/// state pull` to fetch the state, even when a local state file is lying
/// around: that is what a migration leaves behind, and the explorer's taint,
/// `state rm` and targeted commands would act on the remote one.
///
/// A local file that doesn't list its resources goes the same way. OpenTofu
/// encrypts state, which only the binary can undo, and for a format rug doesn't
/// know the binary either converts it or says what is wrong.
pub fn read_state(module_path: &Path, binary: &str) -> StateContent {
    let tf_workspace = std::env::var("TF_WORKSPACE").ok();
    let data_dir = data_dir(module_path);
    read_state_in(module_path, &data_dir, tf_workspace.as_deref(), binary)
}

/// Testable core of `read_state`.
fn read_state_in(
    module_path: &Path,
    data_dir: &Path,
    tf_workspace: Option<&str>,
    binary: &str,
) -> StateContent {
    if let Some(path) = resolve_state_path_in(module_path, data_dir, tf_workspace) {
        return match std::fs::read_to_string(path) {
            Ok(content) => {
                parse_state_from_str(&content).unwrap_or_else(|| pull_state(module_path, binary))
            }
            Err(e) => StateContent::Error(format!("failed to read state file: {e}")),
        };
    }
    if initialized_backend_in(data_dir).is_some_and(|b| b.is_remote()) {
        return pull_state(module_path, binary);
    }
    if data_dir.exists() {
        return StateContent::NoState;
    }
    StateContent::NotInitialized
}

/// The backend recorded by the module's last `init`; `None` when it has none
/// (terraform's implicit local backend) or was never initialized.
fn initialized_backend(module_path: &Path) -> Option<BackendConfig> {
    initialized_backend_in(&data_dir(module_path))
}

/// Testable core of `initialized_backend`.
fn initialized_backend_in(data_dir: &Path) -> Option<BackendConfig> {
    let content = std::fs::read_to_string(data_dir.join("terraform.tfstate")).ok()?;
    serde_json::from_str::<BackendMeta>(&content).ok()?.backend
}

/// Whether the module's last `init` recorded a backend other than the local
/// one. `init` records nothing for a module without a `backend` block, whose
/// state is local too.
pub(crate) fn has_remote_backend(module_path: &Path) -> bool {
    initialized_backend(module_path).is_some_and(|b| b.is_remote())
}

/// Whether the module's last `init` recorded the Postgres backend.
pub(crate) fn has_pg_backend(module_path: &Path) -> bool {
    initialized_backend(module_path).is_some_and(|b| b.backend_type == "pg")
}

/// Whether the module's last `init` recorded the backend that refuses
/// `plan -out`. It is only `remote`, in terraform and OpenTofu alike
/// (`internal/backend/remote/backend_plan.go`); `cloud` saves plans, in
/// terraform since 1.6. A `remote` workspace set to local execution would save
/// them too, but only its server knows that setting.
pub(crate) fn refuses_saved_plans(module_path: &Path) -> bool {
    initialized_backend(module_path).is_some_and(|b| b.backend_type == "remote")
}

/// The workspace terraform would use for a module: `TF_WORKSPACE`, else the
/// one `workspace select` recorded, else `None` for the default. The variable
/// is passed in so tests need not touch the process environment.
fn active_workspace(data_dir: &Path, tf_workspace: Option<&str>) -> Option<String> {
    let selected = match tf_workspace {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => std::fs::read_to_string(data_dir.join("environment")).ok()?,
    };
    let name = selected.trim();
    (!name.is_empty() && name != "default").then(|| name.to_string())
}

/// Get the module's state, decrypted, by running `<binary> state pull`.
///
/// Like a task's child, this one must not reach the terminal the TUI is
/// drawing on: stdin is null and the binary is told not to prompt, so a
/// backend that wants input fails with its error instead of waiting on
/// keystrokes meant for rug. Unlike a task it is short, read-only and takes
/// no state lock, so it stays in rug's process group and gets no cancel path.
fn pull_state(module_path: &Path, binary: &str) -> StateContent {
    let mut cmd = std::process::Command::new(binary);
    cmd.args(["state", "pull"])
        .current_dir(module_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some((key, value)) =
        crate::runner::no_prompt_env(std::env::var_os("TF_INPUT").as_deref())
    {
        cmd.env(key, value);
    }
    let child = crate::runner::spawn_alone(|| cmd.spawn());
    let output = child.and_then(|child| child.wait_with_output());

    match output {
        Ok(out) if out.status.success() => {
            let json = String::from_utf8_lossy(&out.stdout);
            parse_state_from_str(&json).unwrap_or_else(|| {
                StateContent::Error("`state pull` printed no list of resources".to_string())
            })
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            StateContent::Error(if stderr.is_empty() {
                "`state pull` failed".to_string()
            } else {
                stderr
            })
        }
        Err(e) => StateContent::Error(format!("failed to run `state pull`: {e}")),
    }
}

/// The local state file terraform would use for this module, if it exists.
/// Always `None` for a remote backend.
pub(crate) fn resolve_state_path(module_path: &Path) -> Option<PathBuf> {
    let tf_workspace = std::env::var("TF_WORKSPACE").ok();
    resolve_state_path_in(module_path, &data_dir(module_path), tf_workspace.as_deref())
}

/// Testable core of `resolve_state_path`. Follows the local backend: `path`
/// (default `terraform.tfstate`) for the default workspace, and
/// `<workspace_dir>/<name>/terraform.tfstate` for any other.
fn resolve_state_path_in(
    module_path: &Path,
    data_dir: &Path,
    tf_workspace: Option<&str>,
) -> Option<PathBuf> {
    let backend = initialized_backend_in(data_dir);
    if backend.as_ref().is_some_and(|b| b.is_remote()) {
        return None;
    }
    let setting = |key: &str| backend.as_ref()?.config.get(key)?.as_str();

    let relative = match active_workspace(data_dir, tf_workspace) {
        Some(name) => Path::new(setting("workspace_dir").unwrap_or("terraform.tfstate.d"))
            .join(name)
            .join("terraform.tfstate"),
        None => PathBuf::from(setting("path").unwrap_or("terraform.tfstate")),
    };
    let path = normalize_path(&module_path.join(relative));
    path.exists().then_some(path)
}

/// Parse terraform state JSON (from a file or `state pull` stdout).
///
/// count/for_each resources with N instances produce N addresses, matching
/// `terraform state list` output exactly.
///
/// Empty content is an empty state, as it is to terraform: `state pull` prints
/// nothing for a workspace that was never applied.
///
/// `None` for a state without a list of resources. That is not one without
/// resources: terraform writes the list even when it is empty.
fn parse_state_from_str(content: &str) -> Option<StateContent> {
    if content.trim().is_empty() {
        return Some(StateContent::NoState);
    }
    let state = match serde_json::from_str::<TfState>(content) {
        Ok(s) => s,
        Err(e) => return Some(StateContent::Error(format!("failed to parse state: {e}"))),
    };

    let resources: Vec<StateResource> = state
        .resources?
        .into_iter()
        .flat_map(expand_resource)
        .collect();

    Some(if resources.is_empty() {
        StateContent::NoState
    } else {
        StateContent::Resources(resources)
    })
}

/// Expand a resource block into one `StateResource` per instance.
///
/// Instances are stored as raw `serde_json::Value` so the detail view can
/// display the full body without re-reading the state file.
///
/// A replacement that failed half-way (`create_before_destroy`) leaves the old
/// object in the state as a *deposed* entry beside the current one, at the same
/// address. `state list` prints that address once, and so must this: a second
/// row would stand for something no command can address. The current object is
/// the one kept; a deposed one shows only if there is nothing else.
fn expand_resource(mut r: TfResource) -> Vec<StateResource> {
    let base = build_base_address(&r);
    let is_deposed = |inst: &serde_json::Value| inst.get("deposed").is_some_and(|d| !d.is_null());
    let (deposed, current): (Vec<_>, Vec<_>) = r.instances.into_iter().partition(is_deposed);
    r.instances = current;
    for inst in deposed {
        let same_address =
            |other: &serde_json::Value| other.get("index_key") == inst.get("index_key");
        if !r.instances.iter().any(same_address) {
            r.instances.push(inst);
        }
    }

    // Single unindexed instance → plain resource, no suffix.
    if r.instances.len() == 1 {
        let inst = &r.instances[0];
        let has_index = inst.get("index_key").map(|v| !v.is_null()).unwrap_or(false);
        if !has_index {
            return vec![StateResource {
                address: base,
                instance: r.instances.into_iter().next().unwrap(),
            }];
        }
    }

    r.instances
        .into_iter()
        .map(|inst| {
            let suffix = match inst.get("index_key") {
                Some(serde_json::Value::Number(n)) => format!("[{}]", n),
                Some(serde_json::Value::String(s)) => format!("[{}]", quote_key(s)),
                Some(v) if !v.is_null() => format!("[{}]", v),
                _ => String::new(),
            };
            StateResource {
                address: format!("{}{}", base, suffix),
                instance: inst,
            }
        })
        .collect()
}

/// Quote a `for_each` key the way `terraform state list` prints it, which is
/// also how `-target=` needs it: an HCL string, where a bare `${` or `%{` starts
/// a template and a line break is an error.
fn quote_key(key: &str) -> String {
    let mut out = String::from("\"");
    let mut chars = key.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '"' | '\\' => out.extend(['\\', c]),
            '$' | '%' if chars.peek() == Some(&'{') => out.extend([c, c]),
            _ if is_printable(c) => out.push(c),
            _ if c <= '\u{ffff}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push('"');
    out
}

/// Whether `c` shows: not a control character, a space other than the usual
/// one, or one of the invisible characters that join, hide or reorder text. An
/// escape means the same to terraform, so one missing here only looks different.
/// Not `escape_debug`: what that escapes depends on the Rust version.
fn is_printable(c: char) -> bool {
    let invisible = matches!(
        c,
        '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}'
    );
    c == ' ' || !(c.is_control() || c.is_whitespace() || invisible)
}

/// Build the base address for a resource block (without instance index suffix).
fn build_base_address(r: &TfResource) -> String {
    let leaf = if r.mode == "data" {
        format!("data.{}.{}", r.resource_type, r.name)
    } else {
        format!("{}.{}", r.resource_type, r.name)
    };
    match &r.module {
        Some(m) => format!("{}.{}", m, leaf),
        None => leaf,
    }
}

/// Resolve `..` components in a path without requiring it to exist on disk.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

// ── Serde types ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct BackendMeta {
    backend: Option<BackendConfig>,
}

#[derive(Deserialize)]
struct BackendConfig {
    #[serde(rename = "type")]
    backend_type: String,
    config: serde_json::Value,
}

impl BackendConfig {
    /// Whether state lives anywhere but in a local file.
    fn is_remote(&self) -> bool {
        self.backend_type != "local"
    }
}

#[derive(Deserialize)]
struct TfState {
    resources: Option<Vec<TfResource>>,
}

#[derive(Deserialize)]
struct TfResource {
    mode: String,
    #[serde(rename = "type")]
    resource_type: String,
    name: String,
    module: Option<String>,
    /// Raw instance objects; each carries index_key, attributes, etc.
    #[serde(default)]
    instances: Vec<serde_json::Value>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// What `init` leaves behind in a module with a `backend` block.
    pub(crate) fn record_backend(module_path: &Path, backend_type: &str) {
        let data_dir = module_path.join(".terraform");
        std::fs::create_dir_all(&data_dir).unwrap();
        let meta = json!({"backend": {"type": backend_type, "config": {}}});
        std::fs::write(data_dir.join("terraform.tfstate"), meta.to_string()).unwrap();
    }

    fn addresses(content: StateContent) -> Vec<String> {
        match content {
            StateContent::Resources(rs) => rs.into_iter().map(|r| r.address).collect(),
            other => panic!("expected Resources, got {other:?}"),
        }
    }

    #[test]
    fn corrupt_json_is_error_not_no_state() {
        let content = parse_state_from_str("{ not valid json").unwrap();
        match content {
            StateContent::Error(_) => {}
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn empty_resources_is_no_state() {
        let content = parse_state_from_str(r#"{"resources": []}"#).unwrap();
        assert!(matches!(content, StateContent::NoState));
    }

    #[test]
    fn unindexed_instance_has_no_suffix() {
        let r = TfResource {
            mode: "managed".to_string(),
            resource_type: "aws_vpc".to_string(),
            name: "main".to_string(),
            module: None,
            instances: vec![json!({"schema_version": 0})],
        };
        let addrs: Vec<String> = expand_resource(r).into_iter().map(|s| s.address).collect();
        assert_eq!(addrs, vec!["aws_vpc.main"]);
    }

    #[test]
    fn count_instances_get_numeric_index_suffix() {
        let r = TfResource {
            mode: "managed".to_string(),
            resource_type: "aws_instance".to_string(),
            name: "web".to_string(),
            module: None,
            instances: vec![json!({"index_key": 0}), json!({"index_key": 1})],
        };
        let addrs: Vec<String> = expand_resource(r).into_iter().map(|s| s.address).collect();
        assert_eq!(addrs, vec!["aws_instance.web[0]", "aws_instance.web[1]"]);
    }

    #[test]
    fn for_each_instance_gets_string_key_suffix() {
        let r = TfResource {
            mode: "managed".to_string(),
            resource_type: "null_resource".to_string(),
            name: "zone".to_string(),
            module: None,
            instances: vec![json!({"index_key": "us-east-1"})],
        };
        let addrs: Vec<String> = expand_resource(r).into_iter().map(|s| s.address).collect();
        assert_eq!(addrs, vec!["null_resource.zone[\"us-east-1\"]"]);
    }

    /// Each pair is a key and what `tofu state list` (1.13) printed for it.
    #[test]
    fn string_keys_are_quoted_as_state_list_prints_them() {
        for (key, printed) in [
            ("", r#"[""]"#),
            ("a\"b\\c", r#"["a\"b\\c"]"#),
            ("a${b}", r#"["a$${b}"]"#),
            ("a%{b}", r#"["a%%{b}"]"#),
            ("$$${z}", r#"["$$$${z}"]"#),
            // Only a `{` right after makes it a template.
            ("$", r#"["$"]"#),
            ("$x%", r#"["$x%"]"#),
            ("x\ny", r#"["x\ny"]"#),
            ("t\tr\r", r#"["t\tr\r"]"#),
            ("e\u{1b}c", r#"["e\u001bc"]"#),
            ("del\u{7f}", r#"["del\u007f"]"#),
            ("nb\u{a0}sp", r#"["nb\u00a0sp"]"#),
            ("bidi\u{202e}x", r#"["bidi\u202ex"]"#),
            ("tag\u{e0001}", r#"["tag\U000e0001"]"#),
            ("it's", r#"["it's"]"#),
            ("é", r#"["é"]"#),
            ("emoji😀", r#"["emoji😀"]"#),
            ("q\u{302}", "[\"q\u{302}\"]"),
        ] {
            let r = TfResource {
                mode: "managed".to_string(),
                resource_type: "null_resource".to_string(),
                name: "zone".to_string(),
                module: None,
                instances: vec![json!({ "index_key": key })],
            };
            let address = expand_resource(r).remove(0).address;
            assert_eq!(address, format!("null_resource.zone{printed}"));
        }
    }

    #[test]
    fn module_and_data_address_forms() {
        let data = TfResource {
            mode: "data".to_string(),
            resource_type: "aws_ami".to_string(),
            name: "ubuntu".to_string(),
            module: Some("module.net".to_string()),
            instances: vec![json!({})],
        };
        let addrs: Vec<String> = expand_resource(data)
            .into_iter()
            .map(|s| s.address)
            .collect();
        assert_eq!(addrs, vec!["module.net.data.aws_ami.ubuntu"]);
    }

    #[test]
    fn module_prefix_root_and_data_are_none() {
        assert_eq!(module_prefix("aws_vpc.main"), None);
        assert_eq!(module_prefix("data.aws_ami.u"), None);
    }

    #[test]
    fn module_prefix_single_and_nested() {
        assert_eq!(
            module_prefix("module.net.null_resource.a[0]"),
            Some("module.net".to_string())
        );
        assert_eq!(
            module_prefix("module.a.module.b.res.x"),
            Some("module.a.module.b".to_string())
        );
    }

    #[test]
    fn module_prefix_indexed_and_dotted_key() {
        assert_eq!(
            module_prefix(r#"module.net["a"].res.x"#),
            Some(r#"module.net["a"]"#.to_string())
        );
        assert_eq!(
            module_prefix(r#"module.net["us.east"].aws_vpc.x"#),
            Some(r#"module.net["us.east"]"#.to_string())
        );
    }

    #[test]
    fn module_prefix_stops_before_data_leaf() {
        assert_eq!(
            module_prefix("module.net.data.aws_ami.u"),
            Some("module.net".to_string())
        );
    }

    #[test]
    fn is_covered_by_boundaries() {
        assert!(is_covered_by("module.net", "module.net"));
        assert!(is_covered_by("module.net.res.x", "module.net"));
        assert!(is_covered_by(r#"module.net["a"].res.x"#, "module.net"));
        // Sibling with a shared string prefix is not covered.
        assert!(!is_covered_by("module.net2.res.x", "module.net"));
    }

    #[test]
    fn is_data_address_leaf_check() {
        assert!(is_data_address("data.aws_ami.u"));
        assert!(is_data_address("module.net.data.aws_ami.u"));
        assert!(!is_data_address("module.net.null_resource.a"));
        assert!(!is_data_address("aws_vpc.main"));
    }

    #[test]
    fn parse_state_from_str_expands_multiple_resources() {
        let json_str = r#"{
            "resources": [
                {
                    "mode": "managed",
                    "type": "aws_vpc",
                    "name": "main",
                    "instances": [{"schema_version": 0}]
                }
            ]
        }"#;
        let addrs = addresses(parse_state_from_str(json_str).unwrap());
        assert_eq!(addrs, vec!["aws_vpc.main"]);
    }

    // ── Which state file ────────────────────────────────────────────────────

    /// A module dir holding `files`, given as (relative path, content).
    fn module_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for (rel, content) in files {
            let path = tmp.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        tmp
    }

    /// The state file picked, relative to the module.
    fn picked(module: &tempfile::TempDir, tf_workspace: Option<&str>) -> Option<String> {
        picked_in(module, ".terraform", tf_workspace)
    }

    fn picked_in(
        module: &tempfile::TempDir,
        data_dir: &str,
        tf_workspace: Option<&str>,
    ) -> Option<String> {
        let data_dir = module.path().join(data_dir);
        resolve_state_path_in(module.path(), &data_dir, tf_workspace).map(|p| {
            let rel = p.strip_prefix(module.path()).unwrap();
            rel.to_string_lossy().into_owned()
        })
    }

    /// The explorer must show the workspace its commands would act on: the
    /// selected one, overridden by `TF_WORKSPACE`, and never a fallback to the
    /// default workspace's file.
    #[test]
    fn state_path_follows_the_workspace() {
        let m = module_with(&[
            ("terraform.tfstate", "{}"),
            ("terraform.tfstate.d/prod/terraform.tfstate", "{}"),
            (".terraform/environment", "prod"),
        ]);
        let prod = Some("terraform.tfstate.d/prod/terraform.tfstate".to_string());
        assert_eq!(picked(&m, None), prod);
        assert_eq!(picked(&m, Some("")), prod);
        assert_eq!(
            picked(&m, Some("default")),
            Some("terraform.tfstate".to_string())
        );
        assert_eq!(picked(&m, Some("staging")), None);
    }

    /// With `TF_DATA_DIR` set, the workspace and the backend are the ones
    /// recorded there. What an `init` without it left in `.terraform` is not
    /// what terraform goes by.
    #[test]
    fn state_path_follows_a_custom_data_dir() {
        let meta = r#"{"backend":{"type":"local","config":{"path":"custom.tfstate"}}}"#;
        let m = module_with(&[
            ("terraform.tfstate", "{}"),
            ("custom.tfstate", "{}"),
            ("terraform.tfstate.d/dev/terraform.tfstate", "{}"),
            (".terraform/environment", "prod"),
            ("ws/environment", "dev"),
            ("local/terraform.tfstate", meta),
        ]);
        let dev = Some("terraform.tfstate.d/dev/terraform.tfstate".to_string());
        assert_eq!(picked_in(&m, "ws", None), dev);
        let default = Some("terraform.tfstate".to_string());
        assert_eq!(picked_in(&m, "ws", Some("default")), default);
        let custom = Some("custom.tfstate".to_string());
        assert_eq!(picked_in(&m, "local", None), custom);

        // Initialized means that directory is there, not `.terraform`.
        let m = module_with(&[(".terraform/x", ""), ("data/x", "")]);
        let read = |dir: &str| read_state_in(m.path(), &m.path().join(dir), None, "false");
        assert!(matches!(read("data"), StateContent::NoState));
        assert!(matches!(read("gone"), StateContent::NotInitialized));
    }

    /// The local backend's own `path` and `workspace_dir` are honoured, with
    /// no fallback to a stray `terraform.tfstate` when they are missing.
    #[test]
    fn state_path_follows_the_local_backend_config() {
        let meta =
            r#"{"backend":{"type":"local","config":{"path":"s/a.tfstate","workspace_dir":"ws"}}}"#;
        let m = module_with(&[
            (".terraform/terraform.tfstate", meta),
            ("terraform.tfstate", "{}"),
            ("ws/prod/terraform.tfstate", "{}"),
        ]);
        assert_eq!(picked(&m, None), None);
        assert_eq!(
            picked(&m, Some("prod")),
            Some("ws/prod/terraform.tfstate".to_string())
        );
        std::fs::create_dir(m.path().join("s")).unwrap();
        std::fs::write(m.path().join("s/a.tfstate"), "{}").unwrap();
        assert_eq!(picked(&m, None), Some("s/a.tfstate".to_string()));
    }

    /// A state file left behind by a migration to a remote backend is not the
    /// module's state: it is pulled instead (here by a binary that prints
    /// nothing, i.e. an empty state).
    #[cfg(unix)]
    #[test]
    fn remote_backend_ignores_a_leftover_local_state() {
        let meta = r#"{"backend":{"type":"s3","config":{"bucket":"b"}}}"#;
        let old = r#"{"resources":[{"mode":"managed","type":"t","name":"old","instances":[{}]}]}"#;
        let m = module_with(&[
            (".terraform/terraform.tfstate", meta),
            ("terraform.tfstate", old),
        ]);
        assert_eq!(picked(&m, None), None);
        assert!(matches!(
            read_state_in(m.path(), &m.path().join(".terraform"), None, "true"),
            StateContent::NoState
        ));
    }

    /// A state file that lists no resources, such as one OpenTofu encrypted, is
    /// not an empty state. The binary reads it instead, or says why it can't.
    #[cfg(unix)]
    #[test]
    fn a_state_file_rug_cannot_read_is_left_to_the_binary() {
        let list = r#"{"resources":[{"mode":"managed","type":"t","name":"n","instances":[{}]}]}"#;
        // The binary is `sh`, so `state pull` runs the script `state`.
        let read = |script: &str| {
            let m = module_with(&[
                (
                    "terraform.tfstate",
                    r#"{"serial":1,"encrypted_data":"eA=="}"#,
                ),
                ("state", script),
            ]);
            read_state_in(m.path(), &m.path().join(".terraform"), None, "sh")
        };
        let decrypts = format!("[ $1 = pull ] && echo '{list}'");
        assert_eq!(addresses(read(&decrypts)), vec!["t.n"]);
        let fails = read("echo 'no passphrase' >&2; exit 1");
        assert!(matches!(fails, StateContent::Error(e) if e == "no passphrase"));
        assert!(matches!(read("echo '{}'"), StateContent::Error(_)));
    }

    // ── Sensitive masking ───────────────────────────────────────────────────
    // Path shapes below are copied from a state file written by tofu 1.13.

    fn attr(name: &str) -> serde_json::Value {
        json!({"type": "get_attr", "value": name})
    }

    fn key(k: &str) -> serde_json::Value {
        json!({"type": "index", "value": {"value": k, "type": "string"}})
    }

    fn idx(i: u64) -> serde_json::Value {
        json!({"type": "index", "value": {"value": i, "type": "number"}})
    }

    const P: &str = SENSITIVE_PLACEHOLDER;

    /// A top-level attribute marked sensitive (by a variable or the provider
    /// schema) is replaced; its unmarked siblings are untouched.
    #[test]
    fn mask_top_level_attribute() {
        let attrs = json!({"result": "s3cret", "length": 16, "bcrypt_hash": "$2a$"});
        let paths = json!([[attr("bcrypt_hash")], [attr("result")]]);
        let (masked, hidden) = mask_sensitive(&attrs, &paths);
        assert_eq!(masked, json!({"result": P, "length": 16, "bcrypt_hash": P}));
        assert_eq!(hidden, 2);
    }

    /// A step whose kind doesn't fit the container (a key into a list) hides
    /// the whole container rather than leaving its contents visible.
    #[test]
    fn mask_shape_mismatch_hides_container() {
        let attrs = json!({"users": [{"password": "hunter2"}], "plain": "visible"});
        let paths = json!([[attr("users"), attr("password")]]);
        let (masked, hidden) = mask_sensitive(&attrs, &paths);
        assert_eq!(masked, json!({"users": P, "plain": "visible"}));
        assert_eq!(hidden, 1);
    }

    /// A map key (`triggers["password"]`) is masked without hiding the map.
    #[test]
    fn mask_map_key() {
        let attrs = json!({"triggers": {"password": "hunter2", "plain": "visible"}});
        let paths = json!([[attr("triggers"), key("password")]]);
        let (masked, hidden) = mask_sensitive(&attrs, &paths);
        assert_eq!(
            masked,
            json!({"triggers": {"password": P, "plain": "visible"}})
        );
        assert_eq!(hidden, 1);
    }

    /// Nested object attributes and list positions inside a dynamically
    /// typed attribute: the path addresses the value, the state wraps it in
    /// `{"value", "type"}`, and the mask must land inside the wrapper.
    #[test]
    fn mask_nested_and_indexed_inside_dynamic_wrapper() {
        let ty = json!(["object", {"creds": ["object", {}], "tokens": ["tuple", []]}]);
        let attrs = json!({
            "input": {
                "value": {
                    "creds": {"password": "hunter2", "user": "admin"},
                    "tokens": ["public", "tok-abc"]
                },
                "type": ty
            }
        });
        let paths = json!([
            [attr("input"), attr("creds"), attr("password")],
            [attr("input"), attr("tokens"), idx(1)]
        ]);
        let (masked, hidden) = mask_sensitive(&attrs, &paths);
        assert_eq!(
            masked,
            json!({
                "input": {
                    "value": {
                        "creds": {"password": P, "user": "admin"},
                        "tokens": ["public", P]
                    },
                    "type": ty
                }
            })
        );
        assert_eq!(hidden, 2);
    }

    /// User keys named like the wrapper's own (`value`, `type`) are masked
    /// inside the wrapper, where the secret is, not just on it.
    #[test]
    fn mask_user_keys_that_look_like_the_dynamic_wrapper() {
        let attrs = json!({"input": {
            "value": {"type": "s3cret", "name": "n"},
            "type": ["object", {"type": "string", "name": "string"}]
        }});
        let (masked, _) = mask_sensitive(&attrs, &json!([[attr("input"), attr("type")]]));
        assert_eq!(masked["input"]["value"], json!({"type": P, "name": "n"}));

        let attrs = json!({"input": {
            "value": {"value": {"sub": "s3cret"}},
            "type": ["object", {"value": ["object", {"sub": "string"}]}]
        }});
        let paths = json!([[attr("input"), attr("value"), attr("sub")]]);
        let (masked, hidden) = mask_sensitive(&attrs, &paths);
        assert_eq!(masked["input"]["value"], json!({"value": {"sub": P}}));
        assert_eq!(hidden, 1);

        // A plain nested block with exactly those two attributes.
        let attrs = json!({"setting": [{"type": "db", "value": "s3cret"}]});
        let paths = json!([[attr("setting"), idx(0), attr("value")]]);
        let (masked, hidden) = mask_sensitive(&attrs, &paths);
        assert_eq!(masked, json!({"setting": [{"type": "db", "value": P}]}));
        assert_eq!(hidden, 1);
    }

    /// A whole dynamic attribute marked sensitive hides the wrapper, type
    /// included.
    #[test]
    fn mask_whole_dynamic_attribute() {
        let attrs = json!({"input": {"value": "tok-abc", "type": "string"}, "id": "x"});
        let (masked, hidden) = mask_sensitive(&attrs, &json!([[attr("input")]]));
        assert_eq!(masked, json!({"input": P, "id": "x"}));
        assert_eq!(hidden, 1);
    }

    /// A parent listed alongside its own child counts once.
    #[test]
    fn mask_parent_swallows_child() {
        let attrs = json!({"conn": {"password": "p", "host": "h"}});
        let paths = json!([[attr("conn"), attr("password")], [attr("conn")]]);
        let (masked, hidden) = mask_sensitive(&attrs, &paths);
        assert_eq!(masked, json!({"conn": P}));
        assert_eq!(hidden, 1);
    }

    /// Unknown step shapes and steps that index into a scalar hide the
    /// deepest value reached rather than leaving the secret visible.
    #[test]
    fn mask_unrecognised_step_hides_the_parent() {
        let attrs = json!({"conn": {"password": "p"}, "token": "t", "id": "x"});
        let paths = json!([
            [attr("conn"), {"type": "some_future_step", "value": 1}],
            [attr("token"), attr("inner")]
        ]);
        let (masked, hidden) = mask_sensitive(&attrs, &paths);
        assert_eq!(masked, json!({"conn": P, "token": P, "id": "x"}));
        assert_eq!(hidden, 2);
    }

    /// Paths to values that aren't there (absent keys, steps through a null,
    /// out-of-range positions) hide nothing; no sensitive list is a no-op.
    #[test]
    fn mask_missing_values_are_noops() {
        let attrs = json!({"list": ["a"], "maybe": null});
        let paths = json!([
            [attr("gone")],
            [attr("list"), idx(5)],
            [attr("maybe"), attr("inner")]
        ]);
        assert_eq!(mask_sensitive(&attrs, &paths), (attrs.clone(), 0));
        assert_eq!(mask_sensitive(&attrs, &json!(null)), (attrs.clone(), 0));
        assert_eq!(mask_sensitive(&attrs, &json!([])), (attrs, 0));
    }

    /// `masked_instance` masks under `attributes` and leaves the rest of the
    /// instance (including the path list itself, which holds no values) as is.
    #[test]
    fn masked_instance_masks_attributes_only() {
        let r = StateResource {
            address: "random_password.pw".to_string(),
            instance: json!({
                "schema_version": 3,
                "attributes": {"result": "s3cret", "length": 16},
                "sensitive_attributes": [[attr("result")]]
            }),
        };
        let (masked, hidden) = r.masked_instance();
        assert_eq!(masked["attributes"], json!({"result": P, "length": 16}));
        assert_eq!(
            masked["sensitive_attributes"],
            r.instance["sensitive_attributes"]
        );
        assert_eq!(hidden, 1);
    }

    /// One row per address, as `state list` has it: the current object if
    /// there is one, whatever order the state file lists them in.
    #[test]
    fn a_deposed_object_adds_no_second_row() {
        let r = TfResource {
            mode: "managed".to_string(),
            resource_type: "null_resource".to_string(),
            name: "a".to_string(),
            module: None,
            instances: vec![
                json!({"index_key": 0, "deposed": "aa"}),
                json!({"index_key": 0, "status": "tainted"}),
                json!({"index_key": 1}),
                json!({"index_key": 2, "deposed": "bb"}),
                json!({"index_key": 2, "deposed": "cc"}),
            ],
        };
        let rows = expand_resource(r);
        let addrs: Vec<&str> = rows.iter().map(|r| r.address.as_str()).collect();
        assert_eq!(
            addrs,
            [
                "null_resource.a[0]",
                "null_resource.a[1]",
                "null_resource.a[2]"
            ]
        );
        assert!(rows[0].is_tainted());
    }
}
