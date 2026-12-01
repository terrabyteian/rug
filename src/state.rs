use serde::Deserialize;
use std::path::{Path, PathBuf};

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

    // Resolve every path to a JSON location first (shortest first, so a
    // masked parent swallows its listed children instead of counting them
    // again), then mask.
    let mut paths: Vec<&Vec<serde_json::Value>> =
        raw_paths.iter().filter_map(|p| p.as_array()).collect();
    paths.sort_by_key(|p| p.len());

    let mut masked: Vec<Vec<String>> = Vec::new();
    for raw in paths {
        let Some(location) = resolve_path(&out, raw) else {
            continue;
        };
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

/// Walk `raw` steps through `root`, returning the JSON location (object keys
/// and array positions as strings) of the value to hide, or `None` when the
/// path names a value that isn't present.
fn resolve_path(root: &serde_json::Value, raw: &[serde_json::Value]) -> Option<Vec<String>> {
    let mut node = root;
    let mut location: Vec<String> = Vec::new();
    for step in raw {
        let Some(step) = parse_step(step) else {
            return Some(location);
        };
        loop {
            let next = match (&step, node) {
                (PathStep::Key(k), serde_json::Value::Object(obj)) => {
                    obj.get(k).map(|v| (v, k.clone()))
                }
                (PathStep::Index(i), serde_json::Value::Array(arr)) => {
                    arr.get(*i).map(|v| (v, i.to_string()))
                }
                // Indexing into a scalar: not a shape the path can describe,
                // so hide what we have.
                (_, serde_json::Value::Object(_) | serde_json::Value::Array(_)) => None,
                (_, serde_json::Value::Null) => return None,
                _ => return Some(location),
            };
            if let Some((child, segment)) = next {
                node = child;
                location.push(segment);
                break;
            }
            match dynamic_inner(node) {
                Some(inner) => {
                    node = inner;
                    location.push("value".to_string());
                }
                // A key into a list or a position into an object is a shape
                // we don't understand, so hide the container. A key or
                // position that is merely absent has no value to leak.
                None => {
                    let mismatch = matches!(
                        (&step, node),
                        (PathStep::Key(_), serde_json::Value::Array(_))
                            | (PathStep::Index(_), serde_json::Value::Object(_))
                    );
                    return mismatch.then_some(location);
                }
            }
        }
    }
    Some(location)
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
    /// Module has no `.terraform/` dir and no local state file.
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
/// Initialization check: `.terraform/` must exist, OR a local `terraform.tfstate`
/// file must be present (handles modules whose `.terraform/` was cleaned up).
///
/// For remote backends (S3, GCS, Azure, Terraform Cloud, etc.) where no local
/// state file is available, runs `<binary> state pull` to fetch the state.
pub fn read_state(module_path: &Path, binary: &str) -> StateContent {
    let initialized = module_path.join(".terraform").exists();
    let local_tfstate = module_path.join("terraform.tfstate");

    if initialized {
        if let Some(path) = resolve_state_path(module_path) {
            return parse_state_content(&path);
        }
        // No local state file found — if this is a remote backend, pull it.
        if is_remote_backend(module_path) {
            return pull_remote_state(module_path, binary);
        }
        return StateContent::NoState;
    }

    // Not initialized via init, but has a local state file (legacy / CI cleanup).
    if local_tfstate.exists() {
        return parse_state_content(&local_tfstate);
    }

    StateContent::NotInitialized
}

/// Returns true if the module's initialized backend is not a local backend.
fn is_remote_backend(module_path: &Path) -> bool {
    let backend_meta = module_path.join(".terraform").join("terraform.tfstate");
    if let Ok(content) = std::fs::read_to_string(&backend_meta) {
        if let Ok(meta) = serde_json::from_str::<BackendMeta>(&content) {
            if let Some(backend) = meta.backend {
                return backend.backend_type != "local";
            }
        }
    }
    false
}

/// Fetch state from a remote backend by running `<binary> state pull`.
///
/// Like a task's child, this one must not reach the terminal the TUI is
/// drawing on: stdin is null and the binary is told not to prompt, so a
/// backend that wants input fails with its error instead of waiting on
/// keystrokes meant for rug. Unlike a task it is short, read-only and takes
/// no state lock, so it stays in rug's process group and gets no cancel path.
fn pull_remote_state(module_path: &Path, binary: &str) -> StateContent {
    let mut cmd = std::process::Command::new(binary);
    cmd.args(["state", "pull"])
        .current_dir(module_path)
        .stdin(std::process::Stdio::null());
    if let Some((key, value)) =
        crate::runner::no_prompt_env(std::env::var_os("TF_INPUT").as_deref())
    {
        cmd.env(key, value);
    }
    let output = cmd.output();

    match output {
        Ok(out) if out.status.success() => {
            let json = String::from_utf8_lossy(&out.stdout);
            parse_state_from_str(&json)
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

/// Resolve which state file to read for an initialized module.
///
/// Priority:
/// 1. Backend-configured local path from `.terraform/terraform.tfstate`
/// 2. `terraform.tfstate` in the module directory
pub(crate) fn resolve_state_path(module_path: &Path) -> Option<PathBuf> {
    let backend_meta = module_path.join(".terraform").join("terraform.tfstate");
    if let Ok(content) = std::fs::read_to_string(&backend_meta) {
        if let Ok(meta) = serde_json::from_str::<BackendMeta>(&content) {
            if let Some(backend) = meta.backend {
                if backend.backend_type == "local" {
                    if let Some(path_str) = backend.config.get("path").and_then(|v| v.as_str()) {
                        let resolved = normalize_path(&module_path.join(path_str));
                        if resolved.exists() {
                            return Some(resolved);
                        }
                    }
                }
            }
        }
    }

    let default = module_path.join("terraform.tfstate");
    if default.exists() {
        return Some(default);
    }

    None
}

/// Parse a state file and return one `StateResource` per instance.
fn parse_state_content(path: &Path) -> StateContent {
    match std::fs::read_to_string(path) {
        Ok(content) => parse_state_from_str(&content),
        Err(e) => StateContent::Error(format!("failed to read state file: {e}")),
    }
}

/// Parse terraform state JSON (from a file or `state pull` stdout).
///
/// count/for_each resources with N instances produce N addresses, matching
/// `terraform state list` output exactly.
fn parse_state_from_str(content: &str) -> StateContent {
    let state = match serde_json::from_str::<TfState>(content) {
        Ok(s) => s,
        Err(e) => return StateContent::Error(format!("failed to parse state: {e}")),
    };

    let resources: Vec<StateResource> = state
        .resources
        .unwrap_or_default()
        .into_iter()
        .flat_map(expand_resource)
        .collect();

    if resources.is_empty() {
        StateContent::NoState
    } else {
        StateContent::Resources(resources)
    }
}

/// Expand a resource block into one `StateResource` per instance.
///
/// Instances are stored as raw `serde_json::Value` so the detail view can
/// display the full body without re-reading the state file.
fn expand_resource(r: TfResource) -> Vec<StateResource> {
    let base = build_base_address(&r);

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
                // Quoted the way `terraform state list` prints it, so a key
                // holding `"` or `\` still round-trips through `-target=`.
                Some(serde_json::Value::String(s)) => {
                    format!("[\"{}\"]", s.replace('\\', "\\\\").replace('"', "\\\""))
                }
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
fn normalize_path(path: &Path) -> PathBuf {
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
mod tests {
    use super::*;
    use serde_json::json;

    fn addresses(content: StateContent) -> Vec<String> {
        match content {
            StateContent::Resources(rs) => rs.into_iter().map(|r| r.address).collect(),
            other => panic!("expected Resources, got {other:?}"),
        }
    }

    #[test]
    fn corrupt_json_is_error_not_no_state() {
        let content = parse_state_from_str("{ not valid json");
        match content {
            StateContent::Error(_) => {}
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn empty_resources_is_no_state() {
        let content = parse_state_from_str(r#"{"resources": []}"#);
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

    #[test]
    fn string_key_quotes_and_backslashes_are_escaped() {
        let r = TfResource {
            mode: "managed".to_string(),
            resource_type: "null_resource".to_string(),
            name: "zone".to_string(),
            module: None,
            instances: vec![json!({"index_key": "a\"b\\c"})],
        };
        let addrs: Vec<String> = expand_resource(r).into_iter().map(|s| s.address).collect();
        assert_eq!(addrs, vec![r#"null_resource.zone["a\"b\\c"]"#]);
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
        let addrs = addresses(parse_state_from_str(json_str));
        assert_eq!(addrs, vec!["aws_vpc.main"]);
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
}
