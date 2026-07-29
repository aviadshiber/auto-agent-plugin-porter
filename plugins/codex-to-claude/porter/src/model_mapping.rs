//! Configurable, bidirectional model-family mapping.
//!
//! Provider model identifiers turn over faster than the component IR. The
//! porter therefore maps through durable capability tiers and keeps the
//! researched defaults in data, while allowing an exact-ID or family override
//! without recompiling the binary.

use crate::agent::Agent;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const DEFAULT_MAPPINGS: &str = include_str!("../default-model-mappings.json");
const CONFIG_FILENAME: &str = "agent-porter-models.json";
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum MappingValue {
    Target(String),
    Detailed(DetailedMapping),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DetailedMapping {
    target: String,
    #[serde(default)]
    tier: Option<String>,
}

impl MappingValue {
    fn target(&self) -> &str {
        match self {
            Self::Target(target) => target,
            Self::Detailed(mapping) => &mapping.target,
        }
    }

    fn tier(&self) -> Option<&str> {
        match self {
            Self::Target(_) => None,
            Self::Detailed(mapping) => mapping.tier.as_deref(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MappingFile {
    schema_version: u32,
    #[serde(default = "default_true")]
    extends_defaults: bool,
    #[serde(default)]
    researched_at: Option<String>,
    #[serde(default)]
    evidence: Vec<String>,
    #[serde(default)]
    claude_to_codex: BTreeMap<String, MappingValue>,
    #[serde(default)]
    codex_to_claude: BTreeMap<String, MappingValue>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MappingOrigin {
    Default,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ModelMappingDecision {
    pub source_model: String,
    pub target_model: String,
    pub matched_key: String,
    pub capability_tier: Option<String>,
    pub origin: MappingOrigin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelResolution {
    Inherit,
    Mapped(ModelMappingDecision),
    Unmapped,
}

#[derive(Clone, Debug)]
pub struct ModelMappings {
    defaults: MappingFile,
    user: Option<MappingFile>,
}

impl ModelMappings {
    pub fn builtin() -> crate::Result<Self> {
        let defaults = parse_mapping_file(DEFAULT_MAPPINGS, "embedded defaults")?;
        validate_defaults(&defaults)?;
        Ok(Self {
            defaults,
            user: None,
        })
    }

    /// Load optional user mappings. An explicit path is strict; otherwise the
    /// target-local `<config>/agent-porter-models.json` is loaded when present.
    pub fn load(target_dir: &Path, explicit: Option<&Path>) -> crate::Result<Self> {
        let mut mappings = Self::builtin()?;
        let (path, required) = match explicit {
            Some(path) => (path.to_path_buf(), true),
            None => (target_dir.join(CONFIG_FILENAME), false),
        };
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if !required && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(mappings)
            }
            Err(error) => {
                return Err(format!("model mapping file {}: {error}", path.display()).into())
            }
        };
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "model mapping file may not be a symlink: {}",
                path.display()
            )
            .into());
        }
        if !metadata.is_file() {
            return Err(format!("model mapping path is not a file: {}", path.display()).into());
        }
        if metadata.len() > MAX_CONFIG_BYTES {
            return Err(format!(
                "model mapping file exceeds {} bytes: {}",
                MAX_CONFIG_BYTES,
                path.display()
            )
            .into());
        }
        let text = fs::read_to_string(&path)?;
        let user = parse_mapping_file(&text, path.to_string_lossy().as_ref())?;
        validate_user(&user, &path)?;
        mappings.user = Some(user);
        Ok(mappings)
    }

    pub fn resolve(&self, source: Agent, model: &str) -> ModelResolution {
        let normalized = normalize(model);
        if normalized == "inherit" {
            return ModelResolution::Inherit;
        }
        if let Some(user) = &self.user {
            if let Some(decision) = lookup(user, source, model, &normalized, MappingOrigin::User) {
                return ModelResolution::Mapped(decision);
            }
            if !user.extends_defaults {
                return ModelResolution::Unmapped;
            }
        }
        lookup(
            &self.defaults,
            source,
            model,
            &normalized,
            MappingOrigin::Default,
        )
        .map(ModelResolution::Mapped)
        .unwrap_or(ModelResolution::Unmapped)
    }
}

fn lookup(
    file: &MappingFile,
    source: Agent,
    source_model: &str,
    normalized: &str,
    origin: MappingOrigin,
) -> Option<ModelMappingDecision> {
    let table = table(file, source);
    let exact = table
        .iter()
        .find(|(key, _)| normalize(key) == normalized)
        .map(|(key, value)| (key.clone(), value));
    let family = model_family(source, normalized).and_then(|family| {
        table
            .iter()
            .find(|(key, _)| normalize(key) == family)
            .map(|(key, value)| (key.clone(), value))
    });
    let (matched_key, value) = exact.or(family)?;
    Some(ModelMappingDecision {
        source_model: source_model.to_string(),
        target_model: value.target().to_string(),
        matched_key,
        capability_tier: value.tier().map(str::to_string),
        origin,
    })
}

fn table(file: &MappingFile, source: Agent) -> &BTreeMap<String, MappingValue> {
    match source {
        Agent::Claude => &file.claude_to_codex,
        Agent::Codex => &file.codex_to_claude,
    }
}

fn model_family(source: Agent, normalized: &str) -> Option<&'static str> {
    let families: &[&str] = match source {
        Agent::Claude => &["haiku", "sonnet", "opus"],
        Agent::Codex => &["luna", "terra", "sol"],
    };
    families
        .iter()
        .copied()
        .find(|family| identifier_has_segment(normalized, family))
}

fn identifier_has_segment(identifier: &str, segment: &str) -> bool {
    identifier
        .split(|character: char| !character.is_ascii_alphanumeric())
        .any(|part| part == segment)
}

fn normalize(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn parse_mapping_file(text: &str, source: &str) -> crate::Result<MappingFile> {
    serde_json::from_str(text)
        .map_err(|error| format!("malformed model mapping file {source}: {error}").into())
}

fn validate_defaults(file: &MappingFile) -> crate::Result<()> {
    if file.researched_at.as_deref().unwrap_or_default().is_empty() || file.evidence.is_empty() {
        return Err("embedded model mappings must include research date and evidence".into());
    }
    validate_mapping_file(file, "embedded defaults")
}

fn validate_user(file: &MappingFile, path: &Path) -> crate::Result<()> {
    validate_mapping_file(file, path.to_string_lossy().as_ref())
}

fn validate_mapping_file(file: &MappingFile, source: &str) -> crate::Result<()> {
    if file.schema_version != 1 {
        return Err(format!(
            "unsupported model mapping schema_version {} in {source}; expected 1",
            file.schema_version
        )
        .into());
    }
    for (direction, values) in [
        ("claude_to_codex", &file.claude_to_codex),
        ("codex_to_claude", &file.codex_to_claude),
    ] {
        let mut normalized_keys = std::collections::BTreeSet::new();
        for (key, value) in values {
            validate_model_identifier(key, &format!("{source} {direction} key"))?;
            if !normalized_keys.insert(normalize(key)) {
                return Err(format!(
                    "{source} {direction} contains duplicate case-insensitive key {key:?}"
                )
                .into());
            }
            validate_model_identifier(
                value.target(),
                &format!("{source} {direction}.{key} target"),
            )?;
            if let Some(tier) = value.tier() {
                if !matches!(tier, "fast" | "balanced" | "frontier") {
                    return Err(format!(
                        "{source} {direction}.{key} has unsupported tier {tier:?}"
                    )
                    .into());
                }
            }
        }
    }
    Ok(())
}

fn validate_model_identifier(value: &str, field: &str) -> crate::Result<()> {
    if value.is_empty()
        || value.len() > 128
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'/')
        })
    {
        return Err(format!("{field} is not a safe model identifier").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_map_durable_families_in_both_directions() {
        let mappings = ModelMappings::builtin().unwrap();
        for (source, target, tier) in [
            ("claude-haiku-4-5-20251001", "gpt-5.6-luna", "fast"),
            ("claude-sonnet-5", "gpt-5.6-terra", "balanced"),
            ("claude-opus-4-8", "gpt-5.6-sol", "frontier"),
        ] {
            let ModelResolution::Mapped(decision) = mappings.resolve(Agent::Claude, source) else {
                panic!("{source} should map");
            };
            assert_eq!(decision.target_model, target);
            assert_eq!(decision.capability_tier.as_deref(), Some(tier));
            assert_eq!(decision.origin, MappingOrigin::Default);
        }
        for (source, target, tier) in [
            ("gpt-5.6", "opus", "frontier"),
            ("gpt-5.6-luna", "haiku", "fast"),
            ("gpt-5.6-terra", "sonnet", "balanced"),
            ("gpt-5.6-sol", "opus", "frontier"),
        ] {
            let ModelResolution::Mapped(decision) = mappings.resolve(Agent::Codex, source) else {
                panic!("{source} should map");
            };
            assert_eq!(decision.target_model, target);
            assert_eq!(decision.capability_tier.as_deref(), Some(tier));
            assert_eq!(decision.origin, MappingOrigin::Default);
        }
    }

    #[test]
    fn exact_user_mapping_precedes_family_and_records_origin() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(CONFIG_FILENAME),
            r#"{
              "schema_version": 1,
              "claude_to_codex": {
                "sonnet": {"target":"gpt-6-terra-family","tier":"balanced"},
                "claude-sonnet-6": {"target":"gpt-6-terra","tier":"balanced"}
              },
              "codex_to_claude": {
                "terra": {"target":"sonnet","tier":"balanced"},
                "gpt-6-terra": {"target":"opus","tier":"frontier"}
              }
            }"#,
        )
        .unwrap();
        let mappings = ModelMappings::load(dir.path(), None).unwrap();
        let ModelResolution::Mapped(decision) = mappings.resolve(Agent::Claude, "claude-sonnet-6")
        else {
            panic!("override should map");
        };
        assert_eq!(decision.target_model, "gpt-6-terra");
        assert_eq!(decision.origin, MappingOrigin::User);
        assert_eq!(decision.matched_key, "claude-sonnet-6");
        let ModelResolution::Mapped(reverse) = mappings.resolve(Agent::Codex, "gpt-6-terra") else {
            panic!("reverse override should map");
        };
        assert_eq!(reverse.target_model, "opus");
        assert_eq!(reverse.origin, MappingOrigin::User);
        assert_eq!(reverse.matched_key, "gpt-6-terra");
    }

    #[test]
    fn user_can_replace_defaults_and_unknown_models_remain_unmapped() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(CONFIG_FILENAME),
            r#"{
              "schema_version": 1,
              "extends_defaults": false,
              "claude_to_codex": {"haiku":"custom-fast"},
              "codex_to_claude": {"luna":"haiku"}
            }"#,
        )
        .unwrap();
        let mappings = ModelMappings::load(dir.path(), None).unwrap();
        assert!(matches!(
            mappings.resolve(Agent::Claude, "claude-opus-4-8"),
            ModelResolution::Unmapped
        ));
        assert!(matches!(
            mappings.resolve(Agent::Claude, "inherit"),
            ModelResolution::Inherit
        ));
        assert!(matches!(
            mappings.resolve(Agent::Codex, "gpt-5.6-sol"),
            ModelResolution::Unmapped
        ));
        let ModelResolution::Mapped(reverse) = mappings.resolve(Agent::Codex, "gpt-6-luna") else {
            panic!("replacement reverse mapping should resolve");
        };
        assert_eq!(reverse.target_model, "haiku");
        assert_eq!(reverse.origin, MappingOrigin::User);
    }

    #[cfg(unix)]
    #[test]
    fn default_user_mapping_rejects_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        fs::write(&real, r#"{"schema_version":1}"#).unwrap();
        symlink(&real, dir.path().join(CONFIG_FILENAME)).unwrap();
        let error = ModelMappings::load(dir.path(), None).unwrap_err();
        assert!(error.to_string().contains("may not be a symlink"));
    }

    #[test]
    fn malformed_and_unsafe_overrides_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mapping.json");
        for (contents, expected) in [
            ("{", "malformed model mapping file"),
            (
                r#"{"schema_version":2}"#,
                "unsupported model mapping schema_version",
            ),
            (
                r#"{"schema_version":1,"unexpected":true}"#,
                "malformed model mapping file",
            ),
            (
                r#"{"schema_version":1,"claude_to_codex":{"haiku":"bad\nmodel"}}"#,
                "not a safe model identifier",
            ),
            (
                r#"{"schema_version":1,"claude_to_codex":{"haiku":{"target":"gpt-5.6-luna","typo":true}}}"#,
                "malformed model mapping file",
            ),
            (
                r#"{"schema_version":1,"claude_to_codex":{"haiku":"a","HAIKU":"b"}}"#,
                "duplicate case-insensitive key",
            ),
            (
                r#"{"schema_version":1,"claude_to_codex":{"haiku":{"target":"gpt-5.6-luna","tier":"premium"}}}"#,
                "unsupported tier",
            ),
        ] {
            fs::write(&path, contents).unwrap();
            let error = ModelMappings::load(dir.path(), Some(&path)).unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "expected {expected:?} in {error}"
            );
        }

        let missing = dir.path().join("missing.json");
        assert!(ModelMappings::load(dir.path(), Some(&missing))
            .unwrap_err()
            .to_string()
            .contains("model mapping file"));

        let directory = dir.path().join("mapping-dir");
        fs::create_dir(&directory).unwrap();
        assert!(ModelMappings::load(dir.path(), Some(&directory))
            .unwrap_err()
            .to_string()
            .contains("is not a file"));

        fs::write(&path, vec![b' '; MAX_CONFIG_BYTES as usize + 1]).unwrap();
        assert!(ModelMappings::load(dir.path(), Some(&path))
            .unwrap_err()
            .to_string()
            .contains("exceeds"));
    }

    #[test]
    fn model_identifier_length_boundary_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mapping.json");
        let maximum = "a".repeat(128);
        fs::write(
            &path,
            format!(r#"{{"schema_version":1,"claude_to_codex":{{"haiku":"{maximum}"}}}}"#),
        )
        .unwrap();
        assert!(ModelMappings::load(dir.path(), Some(&path)).is_ok());

        let oversized = "a".repeat(129);
        fs::write(
            &path,
            format!(r#"{{"schema_version":1,"claude_to_codex":{{"haiku":"{oversized}"}}}}"#),
        )
        .unwrap();
        assert!(ModelMappings::load(dir.path(), Some(&path))
            .unwrap_err()
            .to_string()
            .contains("not a safe model identifier"));
    }

    #[test]
    fn embedded_defaults_require_research_metadata() {
        let defaults = parse_mapping_file(
            r#"{"schema_version":1,"claude_to_codex":{"haiku":"gpt-5.6-luna"}}"#,
            "test defaults",
        )
        .unwrap();
        assert!(validate_defaults(&defaults)
            .unwrap_err()
            .to_string()
            .contains("research date and evidence"));
    }
}
