//! Typed plugin-component discovery and target-aware lowering.
//!
//! Plugin manifests are target-specific build inputs.  This module normalizes
//! their bundled skills and Claude agents into a small IR before rendering
//! canonical target layouts.  Unsupported extensions are retained in
//! provenance and surfaced as diagnostics; they are never silently treated as
//! portable behavior.

use crate::agent::Agent;
use crate::frontmatter;
use crate::model_mapping::{ModelMappingDecision, ModelMappings, ModelResolution};
use serde::Serialize;
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use serde_yaml::{Mapping, Value as YamlValue};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompatibilityClass {
    Translated,
    PreservedOnly,
    Unsupported,
}

#[derive(Clone, Debug, Serialize)]
pub struct CompatibilityDiagnostic {
    pub component: String,
    pub field: String,
    pub class: CompatibilityClass,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ComponentSource {
    pub manifest_path: String,
    pub source_path: String,
}

#[derive(Clone, Debug)]
pub struct SkillComponent {
    pub name: String,
    pub description: String,
    pub body: String,
    pub source_dir: PathBuf,
    pub source: ComponentSource,
    pub portable_frontmatter: Mapping,
    pub provenance: BTreeMap<String, JsonValue>,
    pub implicit_allowed: bool,
    pub plugin_root_entrypoint: bool,
    pub command_entrypoints: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct AgentComponent {
    pub name: String,
    pub description: String,
    pub body: String,
    pub source_file: PathBuf,
    pub source: ComponentSource,
    pub provenance: BTreeMap<String, JsonValue>,
    pub model: Option<String>,
    pub model_mapping: Option<ModelMappingDecision>,
    pub reasoning_effort: Option<String>,
    pub read_only: bool,
    pub disable_web_search: bool,
    pub disable_subagents: bool,
    pub mcp_tool_policies: Vec<AgentMcpToolPolicy>,
    pub tool_policy_present: bool,
    pub advisory_tools: Vec<String>,
    pub advisory_disallowed_tools: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentMcpToolPolicy {
    pub server: String,
    pub enabled_tools: Option<Vec<String>>,
    pub disabled_tools: Vec<String>,
    pub server_config: BTreeMap<String, JsonValue>,
}

#[derive(Clone, Debug)]
struct UnresolvedMcpToolPolicy {
    tools: Vec<String>,
    reason: String,
}

#[derive(Clone, Debug)]
pub struct PluginComponentIr {
    pub manifest_name: String,
    pub skills: Vec<SkillComponent>,
    pub agents: Vec<AgentComponent>,
    pub diagnostics: Vec<CompatibilityDiagnostic>,
    pub missing_declared_components: bool,
}

#[derive(Clone, Debug)]
pub struct RenderedAgent {
    pub stable_name: String,
    pub source_name: String,
    pub source_path: String,
    pub render_hash: String,
    pub toml: String,
    pub provenance: BTreeMap<String, JsonValue>,
}

const SAFE_SKILL_KEYS: &[&str] = &["license", "compatibility"];
const SOURCE_ONLY_METADATA_KEYS: &[&str] = &[
    "dependencies",
    "dependency",
    "icon",
    "requires",
    "ui",
    "ui_color",
];
const CLAUDE_SKILL_EXTENSIONS: &[&str] = &[
    "allowed-tools",
    "argument-hint",
    "context",
    "disable-model-invocation",
    "hooks",
    "model",
    "user-invocable",
    "when_to_use",
];
const DYNAMIC_PATTERNS: &[&str] = &["${CLAUDE_SESSION_ID}", "${CLAUDE_SKILL_DIR}", "!`"];

pub fn discover(
    plugin_root: &Path,
    source_agent: Agent,
    manifest: &JsonValue,
    model_mappings: &ModelMappings,
) -> crate::Result<PluginComponentIr> {
    let plugin_root = fs::canonicalize(plugin_root)?;
    let manifest_name = manifest
        .get("name")
        .and_then(JsonValue::as_str)
        .ok_or("plugin manifest is missing a string name")?
        .to_string();
    let manifest_rel = match source_agent {
        Agent::Claude => ".claude-plugin/plugin.json",
        Agent::Codex => ".codex-plugin/plugin.json",
    };
    let mut diagnostics = Vec::new();
    let mut missing_declared_components = false;
    let mut skill_roots = component_roots(
        &plugin_root,
        manifest,
        "skills",
        "skills",
        &mut diagnostics,
        &mut missing_declared_components,
    )?;
    if source_agent == Agent::Claude
        && manifest.get("skills").is_none()
        && plugin_root.join("SKILL.md").is_file()
    {
        skill_roots.push(plugin_root.clone());
        diagnostics.push(diag(
            &manifest_name,
            "SKILL.md",
            CompatibilityClass::Translated,
            "discovered a legacy plugin-root skill entrypoint and lowered it into the canonical target skills layout",
        ));
    }
    let agent_roots = if source_agent == Agent::Claude {
        component_roots(
            &plugin_root,
            manifest,
            "agents",
            "agents",
            &mut diagnostics,
            &mut missing_declared_components,
        )?
    } else {
        Vec::new()
    };
    let bundled_mcp_servers = if source_agent == Agent::Claude {
        discover_bundled_mcp_servers(&plugin_root, manifest, &manifest_name, &mut diagnostics)?
    } else {
        BTreeMap::new()
    };

    let mut skills = Vec::new();
    let mut seen_skills = HashSet::new();
    for root in skill_roots {
        for dir in discover_skill_dirs(&root)? {
            let canonical = fs::canonicalize(&dir)?;
            if !seen_skills.insert(canonical) {
                continue;
            }
            skills.push(parse_skill(
                &plugin_root,
                &dir,
                source_agent,
                manifest_rel,
                &mut diagnostics,
            )?);
        }
    }

    let mut agents = Vec::new();
    let mut seen_agents = HashSet::new();
    for root in agent_roots {
        for file in discover_agent_files(&root)? {
            let canonical = fs::canonicalize(&file)?;
            if !seen_agents.insert(canonical) {
                continue;
            }
            agents.push(parse_agent(
                &plugin_root,
                &file,
                manifest_rel,
                &bundled_mcp_servers,
                model_mappings,
                &mut diagnostics,
            )?);
        }
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    agents.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(PluginComponentIr {
        manifest_name,
        skills,
        agents,
        diagnostics,
        missing_declared_components,
    })
}

fn discover_bundled_mcp_servers(
    plugin_root: &Path,
    manifest: &JsonValue,
    component: &str,
    diagnostics: &mut Vec<CompatibilityDiagnostic>,
) -> crate::Result<BTreeMap<String, JsonValue>> {
    let mut servers = BTreeMap::new();
    for filename in [".mcp.json", "mcp.json"] {
        let path = plugin_root.join(filename);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            diagnostics.push(diag(
                component,
                filename,
                CompatibilityClass::Unsupported,
                "bundled MCP configuration is a symlink and was not mapped",
            ));
            break;
        }
        if !metadata.is_file() {
            continue;
        }
        let contained = contained_component_path(plugin_root, filename)?;
        match read_mcp_server_map(&contained) {
            Ok(found) => servers.extend(found),
            Err(error) => diagnostics.push(diag(
                component,
                filename,
                CompatibilityClass::Unsupported,
                &format!("bundled MCP configuration is malformed and was not mapped: {error}"),
            )),
        }
        break;
    }
    if let Some(value) = manifest
        .get("mcpServers")
        .or_else(|| manifest.get("mcp_servers"))
    {
        match value {
            JsonValue::Object(values) => {
                servers.extend(
                    values
                        .iter()
                        .map(|(name, config)| (name.clone(), config.clone())),
                );
            }
            JsonValue::String(relative) => match contained_component_path(plugin_root, relative) {
                Ok(path) => match read_mcp_server_map(&path) {
                    Ok(found) => servers.extend(found),
                    Err(error) => diagnostics.push(diag(
                        component,
                        "mcpServers",
                        CompatibilityClass::Unsupported,
                        &format!(
                            "manifest-declared MCP configuration is malformed and was not mapped: {error}"
                        ),
                    )),
                },
                Err(error) => diagnostics.push(diag(
                    component,
                    "mcpServers",
                    CompatibilityClass::Unsupported,
                    &format!("manifest-declared MCP path was rejected: {error}"),
                )),
            },
            _ => diagnostics.push(diag(
                component,
                "mcpServers",
                CompatibilityClass::Unsupported,
                "manifest MCP configuration must be an object or a contained JSON path",
            )),
        }
    }
    Ok(servers)
}

fn read_mcp_server_map(path: &Path) -> crate::Result<BTreeMap<String, JsonValue>> {
    let text = fs::read_to_string(path)?;
    let value: JsonValue = serde_json::from_str(&text)?;
    let values = value
        .get("mcpServers")
        .or_else(|| value.get("mcp_servers"))
        .unwrap_or(&value)
        .as_object()
        .ok_or_else(|| format!("{} must contain an MCP server object", path.display()))?;
    Ok(values
        .iter()
        .map(|(name, config)| (name.clone(), config.clone()))
        .collect())
}

fn component_roots(
    plugin_root: &Path,
    manifest: &JsonValue,
    field: &str,
    default: &str,
    diagnostics: &mut Vec<CompatibilityDiagnostic>,
    missing_declared_components: &mut bool,
) -> crate::Result<Vec<PathBuf>> {
    let declared = manifest.get(field).is_some();
    let values = match manifest.get(field) {
        None => vec![default.to_string()],
        Some(JsonValue::String(value)) => vec![value.clone()],
        Some(JsonValue::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("manifest `{field}` entries must be strings"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => {
            return Err(format!("manifest `{field}` must be a string or string array").into())
        }
    };
    let mut roots = Vec::new();
    for raw in values {
        match contained_component_path(plugin_root, &raw) {
            Ok(path) if path.exists() => roots.push(path),
            Ok(_) if !declared => {}
            Ok(path) => {
                *missing_declared_components = true;
                diagnostics.push(CompatibilityDiagnostic {
                    component: "plugin".into(),
                    field: field.into(),
                    class: CompatibilityClass::Unsupported,
                    message: format!("declared component path does not exist: {}", path.display()),
                });
            }
            Err(error) => return Err(error),
        }
    }
    Ok(roots)
}

fn contained_component_path(root: &Path, raw: &str) -> crate::Result<PathBuf> {
    let relative = Path::new(raw);
    if relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(format!("component path must stay inside the plugin: {raw:?}").into());
    }
    let root = fs::canonicalize(root)?;
    let joined = root.join(relative);
    if joined.exists() {
        let resolved = fs::canonicalize(&joined)?;
        if !resolved.starts_with(&root) {
            return Err(format!("component path escapes plugin through a symlink: {raw:?}").into());
        }
        Ok(resolved)
    } else {
        Ok(joined)
    }
}

fn discover_skill_dirs(root: &Path) -> crate::Result<Vec<PathBuf>> {
    if root.join("SKILL.md").is_file() {
        return Ok(vec![root.to_path_buf()]);
    }
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut dirs = Vec::new();
    let mut entries = fs::read_dir(root)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let ty = entry.file_type()?;
        if ty.is_symlink() {
            return Err(format!(
                "refusing symlinked skill component: {}",
                entry.path().display()
            )
            .into());
        }
        if ty.is_dir() && entry.path().join("SKILL.md").is_file() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

fn discover_agent_files(root: &Path) -> crate::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if root.is_file() {
        if root.extension().and_then(|ext| ext.to_str()) == Some("md") {
            files.push(root.to_path_buf());
        }
        return Ok(files);
    }
    if !root.is_dir() {
        return Ok(files);
    }
    walk_agent_files(root, &mut files)?;
    files.sort();
    Ok(files)
}

fn walk_agent_files(dir: &Path, files: &mut Vec<PathBuf>) -> crate::Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let ty = entry.file_type()?;
        if ty.is_symlink() {
            return Err(format!(
                "refusing symlinked agent component: {}",
                entry.path().display()
            )
            .into());
        }
        if ty.is_dir() {
            walk_agent_files(&entry.path(), files)?;
        } else if ty.is_file()
            && entry.path().extension().and_then(|ext| ext.to_str()) == Some("md")
        {
            files.push(entry.path());
        }
    }
    Ok(())
}

fn parse_skill(
    plugin_root: &Path,
    dir: &Path,
    source_agent: Agent,
    manifest_path: &str,
    diagnostics: &mut Vec<CompatibilityDiagnostic>,
) -> crate::Result<SkillComponent> {
    let path = dir.join("SKILL.md");
    let text = fs::read_to_string(&path)?;
    let (frontmatter_text, body) = frontmatter::split(&text)
        .ok_or_else(|| format!("{} has no usable frontmatter", path.display()))?;
    let plugin_root_entrypoint = dir == plugin_root;
    let input = match frontmatter::parse_mapping(frontmatter_text) {
        Ok(input) => input,
        Err(_) if source_agent == Agent::Claude && plugin_root_entrypoint => {
            let normalized = normalize_legacy_root_description(frontmatter_text);
            let input = frontmatter::parse_mapping(&normalized)?;
            diagnostics.push(diag(
                path.to_string_lossy().as_ref(),
                "description",
                CompatibilityClass::Translated,
                "normalized a legacy unquoted plugin-root description for strict target parsing",
            ));
            input
        }
        Err(error) => return Err(error),
    };
    let name = frontmatter::get_str(&input, "name")
        .ok_or_else(|| format!("{} is missing `name`", path.display()))?;
    let mut description = frontmatter::get_str(&input, "description")
        .ok_or_else(|| format!("{} is missing `description`", path.display()))?;
    if source_agent == Agent::Claude {
        if let Some(when) = frontmatter::get_str(&input, "when_to_use") {
            if !description.contains(&when) {
                description = format!("{} {}", description.trim(), when.trim());
            }
            diagnostics.push(diag(
                &name,
                "when_to_use",
                CompatibilityClass::Translated,
                "combined Claude when_to_use with the target description",
            ));
        }
    }
    let codex_openai_yaml = if source_agent == Agent::Codex {
        load_codex_openai_yaml(dir)?
    } else {
        None
    };
    let implicit_allowed = skill_implicit_allowed(source_agent, &input, codex_openai_yaml.as_ref());
    if source_agent == Agent::Codex && !implicit_allowed {
        diagnostics.push(diag(
            &name,
            "agents/openai.yaml.policy.allow_implicit_invocation",
            CompatibilityClass::Translated,
            "mapped Codex invocation policy to Claude disable-model-invocation",
        ));
    }
    let mut portable = Mapping::new();
    for key in SAFE_SKILL_KEYS {
        if let Some(value) = input.get(*key) {
            portable.insert(YamlValue::String((*key).into()), value.clone());
        }
    }
    let (metadata, mut provenance) = sanitized_metadata(input.get("metadata"), &name, diagnostics);
    if let Some(metadata) = metadata {
        portable.insert(YamlValue::String("metadata".into()), metadata);
    }
    if source_agent == Agent::Codex {
        preserve_codex_openai_metadata(
            codex_openai_yaml.as_ref(),
            &name,
            &mut provenance,
            diagnostics,
        );
    }
    if source_agent == Agent::Codex {
        if let Some(value) = input.get("allowed-tools") {
            portable.insert(YamlValue::String("allowed-tools".into()), value.clone());
        }
    }

    for (key, value) in &input {
        let Some(key) = key.as_str() else {
            continue;
        };
        if matches!(
            key,
            "name" | "description" | "license" | "compatibility" | "metadata"
        ) {
            continue;
        }
        if let Some(value) = sanitized_provenance_value(&name, key, value, diagnostics) {
            provenance.insert(key.to_string(), value);
        }
        if CLAUDE_SKILL_EXTENSIONS.contains(&key) {
            if key == "disable-model-invocation" {
                diagnostics.push(diag(
                    &name,
                    key,
                    CompatibilityClass::Translated,
                    "mapped Claude invocation policy to Codex allow_implicit_invocation",
                ));
                continue;
            }
            if key == "when_to_use" {
                continue;
            }
            let class = if source_agent == Agent::Codex && key == "allowed-tools" {
                CompatibilityClass::Translated
            } else {
                CompatibilityClass::PreservedOnly
            };
            diagnostics.push(diag(
                &name,
                key,
                class,
                if source_agent == Agent::Codex && key == "allowed-tools" {
                    "preserved Codex allowed-tools in Claude skill frontmatter"
                } else {
                    "retained in provenance; the target has no equivalent plugin-skill field"
                },
            ));
        } else {
            diagnostics.push(diag(
                &name,
                key,
                CompatibilityClass::PreservedOnly,
                "unknown source extension retained in provenance",
            ));
        }
    }
    if DYNAMIC_PATTERNS
        .iter()
        .any(|pattern| body.contains(pattern))
    {
        diagnostics.push(diag(
            &name,
            "body",
            CompatibilityClass::Unsupported,
            "runtime substitution or dynamic injection was preserved verbatim and may not execute on the target",
        ));
    }
    let command_entrypoints = if plugin_root_entrypoint {
        discover_command_entrypoints(dir)?
    } else {
        Vec::new()
    };
    if !command_entrypoints.is_empty() {
        provenance.insert(
            "legacy_command_entrypoints".into(),
            JsonValue::Array(
                command_entrypoints
                    .iter()
                    .cloned()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        diagnostics.push(diag(
            &name,
            "commands",
            CompatibilityClass::Translated,
            "preserved legacy Claude command workflows as progressive-disclosure resources of the canonical Codex skill",
        ));
        diagnostics.push(diag(
            &name,
            "commands.frontmatter",
            CompatibilityClass::PreservedOnly,
            "Claude command permissions and invocation metadata are advisory on Codex",
        ));
        if command_entrypoints.iter().any(|command| {
            fs::read_to_string(dir.join("commands").join(format!("{command}.md"))).is_ok_and(
                |text| {
                    text.contains("$ARGUMENTS")
                        || (1..=9).any(|index| text.contains(&format!("${index}")))
                },
            )
        }) {
            diagnostics.push(diag(
                &name,
                "commands.arguments",
                CompatibilityClass::Unsupported,
                "Claude command argument placeholders were preserved for runtime interpretation; literal substitution is unavailable on Codex",
            ));
        }
    }
    Ok(SkillComponent {
        name,
        description,
        body: body.to_string(),
        source_dir: dir.to_path_buf(),
        source: ComponentSource {
            manifest_path: manifest_path.into(),
            source_path: relative_slash(plugin_root, dir)?,
        },
        portable_frontmatter: portable,
        provenance,
        implicit_allowed,
        plugin_root_entrypoint,
        command_entrypoints,
    })
}

fn normalize_legacy_root_description(frontmatter: &str) -> String {
    frontmatter
        .lines()
        .map(|line| {
            line.strip_prefix("description:")
                .map(|value| {
                    format!(
                        "description: {}",
                        serde_json::to_string(value.trim())
                            .expect("description string serialization cannot fail")
                    )
                })
                .unwrap_or_else(|| line.to_string())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn discover_command_entrypoints(plugin_root: &Path) -> crate::Result<Vec<String>> {
    let root = plugin_root.join("commands");
    let Ok(entries) = fs::read_dir(&root) else {
        return Ok(Vec::new());
    };
    let mut commands = Vec::new();
    for entry in entries {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_symlink() {
            return Err(format!(
                "refusing symlinked command component: {}",
                entry.path().display()
            )
            .into());
        }
        if ty.is_file() && entry.path().extension().and_then(|ext| ext.to_str()) == Some("md") {
            if let Some(stem) = entry.path().file_stem().and_then(|stem| stem.to_str()) {
                commands.push(stem.to_string());
            }
        }
    }
    commands.sort();
    Ok(commands)
}

fn sanitized_metadata(
    value: Option<&YamlValue>,
    component: &str,
    diagnostics: &mut Vec<CompatibilityDiagnostic>,
) -> (Option<YamlValue>, BTreeMap<String, JsonValue>) {
    let Some(source) = value.and_then(YamlValue::as_mapping) else {
        return (None, BTreeMap::new());
    };
    let mut safe = Mapping::new();
    let mut source_only = BTreeMap::new();
    for (key, value) in source {
        let Some(name) = key.as_str() else {
            continue;
        };
        if matches!(
            name,
            "ported_by" | "porter_version" | "source_agent" | "source_name" | "render_hash"
        ) {
            diagnostics.push(diag(
                component,
                &format!("metadata.{name}"),
                CompatibilityClass::Unsupported,
                "reserved porter metadata was not propagated",
            ));
            continue;
        }
        let path = format!("metadata.{name}");
        if let Some(value) = sanitized_provenance_value(component, &path, value, diagnostics) {
            if SOURCE_ONLY_METADATA_KEYS.contains(&name) {
                source_only.insert(path.clone(), value);
                diagnostics.push(diag(
                    component,
                    &path,
                    CompatibilityClass::PreservedOnly,
                    "target-specific UI or dependency metadata was retained in provenance",
                ));
            } else if let Ok(value) = serde_yaml::to_value(value) {
                safe.insert(key.clone(), value);
            }
        }
    }
    (
        (!safe.is_empty()).then_some(YamlValue::Mapping(safe)),
        source_only,
    )
}

fn load_codex_openai_yaml(dir: &Path) -> crate::Result<Option<YamlValue>> {
    let path = dir.join("agents/openai.yaml");
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(path)?;
    Ok(Some(serde_yaml::from_str(&text)?))
}

fn preserve_codex_openai_metadata(
    value: Option<&YamlValue>,
    component: &str,
    provenance: &mut BTreeMap<String, JsonValue>,
    diagnostics: &mut Vec<CompatibilityDiagnostic>,
) {
    let Some(value) = value else {
        return;
    };
    for key in ["interface", "dependencies"] {
        let Some(field) = value.get(key) else {
            continue;
        };
        let provenance_key = format!("agents/openai.yaml.{key}");
        if let Some(value) =
            sanitized_provenance_value(component, &provenance_key, field, diagnostics)
        {
            provenance.insert(provenance_key.clone(), value);
            diagnostics.push(diag(
                component,
                &provenance_key,
                CompatibilityClass::PreservedOnly,
                "Codex skill metadata has no behavioral Claude equivalent and was retained in provenance",
            ));
        }
    }
}

fn skill_implicit_allowed(
    source: Agent,
    input: &Mapping,
    codex_openai_yaml: Option<&YamlValue>,
) -> bool {
    if frontmatter::get_bool(input, "disable-model-invocation") == Some(true) {
        return false;
    }
    if source == Agent::Codex
        && codex_openai_yaml
            .and_then(|value| value.get("policy"))
            .and_then(YamlValue::as_mapping)
            .and_then(|policy| policy.get("allow_implicit_invocation"))
            .and_then(YamlValue::as_bool)
            == Some(false)
    {
        return false;
    }
    true
}

fn parse_agent(
    plugin_root: &Path,
    file: &Path,
    manifest_path: &str,
    bundled_mcp_servers: &BTreeMap<String, JsonValue>,
    model_mappings: &ModelMappings,
    diagnostics: &mut Vec<CompatibilityDiagnostic>,
) -> crate::Result<AgentComponent> {
    let text = fs::read_to_string(file)?;
    let (frontmatter_text, body) = frontmatter::split(&text)
        .ok_or_else(|| format!("{} has no usable frontmatter", file.display()))?;
    let input = frontmatter::parse_mapping(frontmatter_text)?;
    let name = frontmatter::get_str(&input, "name")
        .or_else(|| {
            file.file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
        })
        .ok_or_else(|| format!("{} has no usable name", file.display()))?;
    let description = frontmatter::get_str(&input, "description")
        .ok_or_else(|| format!("{} is missing `description`", file.display()))?;
    let has_allowlist = input.get("tools").is_some();
    let tools = agent_tools(input.get("tools"));
    let disallowed_tools = agent_tools(
        input
            .get("disallowedTools")
            .or_else(|| input.get("disallowed-tools")),
    );
    let has_tool_policy = has_allowlist
        || input.get("disallowedTools").is_some()
        || input.get("disallowed-tools").is_some();
    let effective_tools = tools
        .iter()
        .filter(|tool| {
            !disallowed_tools
                .iter()
                .any(|denied| denied == *tool || is_bare_tool_rule(denied, tool_rule_base(tool)))
        })
        .collect::<Vec<_>>();
    let read_only = has_allowlist
        && effective_tools
            .iter()
            .filter(|tool| !tool.starts_with("mcp__"))
            .all(|tool| {
                matches!(
                    tool_rule_base(tool),
                    "Read" | "Grep" | "Glob" | "LSP" | "WebFetch" | "WebSearch"
                )
            });
    let allows_web_search = effective_tools
        .iter()
        .any(|tool| tool_rule_base(tool) == "WebSearch");
    let denies_web_search = disallowed_tools
        .iter()
        .any(|tool| is_bare_tool_rule(tool, "WebSearch"));
    let disable_web_search = denies_web_search || (has_allowlist && !allows_web_search);
    let allows_subagents = effective_tools
        .iter()
        .any(|tool| matches!(tool_rule_base(tool), "Agent" | "Task"));
    let denies_subagents = disallowed_tools
        .iter()
        .any(|tool| is_bare_tool_rule(tool, "Agent") || is_bare_tool_rule(tool, "Task"));
    let disable_subagents = denies_subagents || (has_allowlist && !allows_subagents);
    let (mcp_tool_policies, unresolved_mcp_tools) = agent_mcp_tool_policies(
        &tools,
        &disallowed_tools,
        has_allowlist,
        bundled_mcp_servers,
    );
    let reasoning_effort = ["low", "medium", "high"]
        .iter()
        .find(|value| {
            frontmatter::get_str(&input, "effort").as_deref() == Some(**value)
                || frontmatter::get_str(&input, "reasoning_effort").as_deref() == Some(**value)
        })
        .map(|value| (*value).to_string());
    let source_model = frontmatter::get_str(&input, "model");
    let (model, model_mapping) = match source_model.as_deref() {
        Some(source_model) => match model_mappings.resolve(Agent::Claude, source_model) {
            ModelResolution::Mapped(decision) => {
                diagnostics.push(diag(
                    &name,
                    "model",
                    CompatibilityClass::Translated,
                    &format!(
                        "mapped Claude model {} to Codex model {} using the {} capability tier ({:?} mapping)",
                        decision.source_model,
                        decision.target_model,
                        decision.capability_tier.as_deref().unwrap_or("unspecified"),
                        decision.origin,
                    ),
                ));
                (Some(decision.target_model.clone()), Some(decision))
            }
            ModelResolution::Inherit => {
                diagnostics.push(diag(
                    &name,
                    "model",
                    CompatibilityClass::Translated,
                    "preserved Claude model inheritance by omitting an explicit Codex model",
                ));
                (None, None)
            }
            ModelResolution::Unmapped => {
                diagnostics.push(diag(
                    &name,
                    "model",
                    CompatibilityClass::Unsupported,
                    &format!(
                        "no Claude→Codex mapping exists for {source_model}; the Codex parent/default model is inherited"
                    ),
                ));
                (None, None)
            }
        },
        None => (None, None),
    };
    let tool_diagnostics_key = if input.get("tools").is_some() {
        "tools"
    } else if input.get("disallowedTools").is_some() {
        "disallowedTools"
    } else {
        "disallowed-tools"
    };

    let mut provenance = BTreeMap::new();
    for (key, value) in &input {
        let Some(key) = key.as_str() else {
            continue;
        };
        if matches!(key, "name" | "description") {
            continue;
        }
        if let Some(value) = sanitized_provenance_value(&name, key, value, diagnostics) {
            provenance.insert(key.to_string(), value);
        }
        match key {
            "effort" | "reasoning_effort" if reasoning_effort.is_some() => diagnostics.push(diag(
                &name,
                key,
                CompatibilityClass::Translated,
                "mapped to Codex model_reasoning_effort",
            )),
            "tools" | "disallowedTools" | "disallowed-tools" => {
                if key != tool_diagnostics_key {
                    diagnostics.push(diag(
                        &name,
                        key,
                        CompatibilityClass::PreservedOnly,
                        "combined with the Claude tool policy; exact target controls were applied where available and the source rule was retained in provenance",
                    ));
                    continue;
                }
                if read_only {
                    diagnostics.push(diag(
                        &name,
                        "tools.filesystem",
                        CompatibilityClass::Translated,
                        "mapped the read-only built-in tool set to sandbox_mode = read-only",
                    ));
                }
                if disable_web_search {
                    diagnostics.push(diag(
                        &name,
                        "tools.web",
                        CompatibilityClass::Translated,
                        "disabled Codex web search because Claude does not allow WebSearch",
                    ));
                }
                if disable_subagents {
                    diagnostics.push(diag(
                        &name,
                        "tools.agents",
                        CompatibilityClass::Translated,
                        "disabled Codex subagent tools because the explicit Claude allowlist omits Agent and Task",
                    ));
                }
                if !mcp_tool_policies.is_empty() {
                    diagnostics.push(diag(
                        &name,
                        "tools.mcp",
                        CompatibilityClass::PreservedOnly,
                        "applied supported per-server MCP controls, but Codex still inherits unrelated parent MCP servers",
                    ));
                }
                for unresolved in &unresolved_mcp_tools {
                    diagnostics.push(diag(
                        &name,
                        "tools.mcp",
                        CompatibilityClass::PreservedOnly,
                        &format!(
                            "MCP restriction for {} was retained as advisory: {}",
                            unresolved.tools.join(", "),
                            unresolved.reason
                        ),
                    ));
                }
                if has_allowlist
                    || disallowed_tools
                        .iter()
                        .any(|tool| tool.starts_with("mcp__"))
                {
                    diagnostics.push(diag(
                        &name,
                        "tools.mcp.inheritance",
                        CompatibilityClass::PreservedOnly,
                        "Codex custom agents inherit parent MCP servers and cannot clear unlisted servers; the complete Claude MCP policy remains advisory",
                    ));
                }
                for rule in tools.iter().chain(&disallowed_tools) {
                    if tool_rule_scope(rule).is_some()
                        && matches!(
                            tool_rule_base(rule),
                            "Agent" | "Task" | "WebFetch" | "WebSearch"
                        )
                    {
                        diagnostics.push(diag(
                            &name,
                            "tools.scoped",
                            CompatibilityClass::PreservedOnly,
                            &format!(
                                "Claude scoped tool rule {rule} has no exact Codex equivalent and remains advisory"
                            ),
                        ));
                    }
                }
                diagnostics.push(diag(
                    &name,
                    key,
                    CompatibilityClass::PreservedOnly,
                    "Codex has no generic per-agent allowlist for built-in tool names; unrepresentable distinctions were retained as advisory instructions",
                ));
            }
            "model" => {}
            _ => diagnostics.push(diag(
                &name,
                key,
                CompatibilityClass::PreservedOnly,
                "Claude agent extension retained in provenance",
            )),
        }
    }
    Ok(AgentComponent {
        name,
        description,
        body: body.to_string(),
        source_file: file.to_path_buf(),
        source: ComponentSource {
            manifest_path: manifest_path.into(),
            source_path: relative_slash(plugin_root, file)?,
        },
        provenance,
        model,
        model_mapping,
        reasoning_effort,
        read_only,
        disable_web_search,
        disable_subagents,
        mcp_tool_policies,
        tool_policy_present: has_tool_policy,
        advisory_tools: tools,
        advisory_disallowed_tools: disallowed_tools,
    })
}

fn agent_tools(value: Option<&YamlValue>) -> Vec<String> {
    match value {
        Some(YamlValue::String(value)) => value
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect(),
        Some(YamlValue::Sequence(values)) => values
            .iter()
            .filter_map(YamlValue::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn tool_rule_scope(value: &str) -> Option<&str> {
    value
        .split_once('(')
        .and_then(|(_, scope)| scope.strip_suffix(')'))
}

fn tool_rule_base(value: &str) -> &str {
    value
        .split_once('(')
        .filter(|(_, scope)| scope.ends_with(')'))
        .map(|(base, _)| base.trim())
        .unwrap_or(value)
}

fn is_bare_tool_rule(value: &str, expected: &str) -> bool {
    tool_rule_scope(value).is_none() && tool_rule_base(value) == expected
}

fn agent_mcp_tool_policies(
    tools: &[String],
    disallowed_tools: &[String],
    has_allowlist: bool,
    bundled_mcp_servers: &BTreeMap<String, JsonValue>,
) -> (Vec<AgentMcpToolPolicy>, Vec<UnresolvedMcpToolPolicy>) {
    let mut requested: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut denied: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for tool in tools {
        if let Some((server, tool_name)) = parse_mcp_tool_rule(tool) {
            requested.entry(server).or_default().insert(tool_name);
        }
    }
    for tool in disallowed_tools {
        if let Some((server, tool_name)) = parse_mcp_tool_rule(tool) {
            denied.entry(server).or_default().insert(tool_name);
        }
    }
    let mut policies = Vec::new();
    let mut unresolved = Vec::new();
    let servers = requested
        .keys()
        .chain(denied.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    for server in servers {
        let enabled_tools = requested.get(&server).cloned().unwrap_or_default();
        let disabled_tools = denied.get(&server).cloned().unwrap_or_default();
        let raw_tools = enabled_tools
            .iter()
            .map(|tool| format!("mcp__{server}__{tool}"))
            .chain(
                disabled_tools
                    .iter()
                    .map(|tool| format!("mcp__{server}__{tool}")),
            )
            .collect::<Vec<_>>();
        if disabled_tools.contains("*") {
            unresolved.push(UnresolvedMcpToolPolicy {
                tools: raw_tools,
                reason: "server-wide MCP deny rules have no safe standalone Codex lowering".into(),
            });
            continue;
        }
        let Some(config) = bundled_mcp_servers.get(&server) else {
            unresolved.push(UnresolvedMcpToolPolicy {
                tools: raw_tools,
                reason: "no safe bundled server definition is available".into(),
            });
            continue;
        };
        match normalize_mcp_server_config(config) {
            Ok(server_config) => policies.push(AgentMcpToolPolicy {
                server,
                enabled_tools: if has_allowlist && !enabled_tools.contains("*") {
                    Some(enabled_tools.into_iter().collect())
                } else {
                    None
                },
                disabled_tools: disabled_tools.into_iter().collect(),
                server_config,
            }),
            Err(reason) => unresolved.push(UnresolvedMcpToolPolicy {
                tools: raw_tools,
                reason,
            }),
        }
    }
    (policies, unresolved)
}

fn parse_mcp_tool_rule(value: &str) -> Option<(String, String)> {
    let rest = value.strip_prefix("mcp__")?;
    let (server, tool_name) = rest.split_once("__")?;
    if server.is_empty() || tool_name.is_empty() {
        return None;
    }
    Some((server.to_string(), tool_name.to_string()))
}

fn normalize_mcp_server_config(value: &JsonValue) -> Result<BTreeMap<String, JsonValue>, String> {
    let config = value
        .as_object()
        .ok_or_else(|| "MCP server definition must be an object".to_string())?;
    let supported = [
        "type",
        "command",
        "args",
        "env",
        "cwd",
        "url",
        "headers",
        "http_headers",
        "env_http_headers",
        "bearer_token_env_var",
        "bearerTokenEnvVar",
        "enabled",
        "required",
        "startup_timeout_sec",
        "startup_timeout_ms",
        "tool_timeout_sec",
    ];
    if let Some(key) = config.keys().find(|key| !supported.contains(&key.as_str())) {
        return Err(format!(
            "unsupported MCP server field {key}; exact behavior cannot be preserved"
        ));
    }
    let transport =
        config
            .get("type")
            .and_then(JsonValue::as_str)
            .unwrap_or(if config.contains_key("url") {
                "http"
            } else {
                "stdio"
            });
    let mut output = BTreeMap::new();
    match transport {
        "stdio" => {
            let command = config
                .get("command")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "stdio MCP server is missing command".to_string())?;
            if text_has_literal_secret("command", command) {
                return Err("MCP command may contain a literal credential".into());
            }
            if unstable_standalone_command(command) {
                return Err(
                    "MCP command path or runtime substitution cannot be resolved from a standalone agent"
                        .into(),
                );
            }
            output.insert("command".into(), json!(command));
            if let Some(args) = config.get("args") {
                let args = string_array(args, "args")?;
                if mcp_args_have_literal_secret(&args) {
                    return Err("MCP arguments may contain a literal credential".into());
                }
                if args
                    .iter()
                    .any(|argument| unstable_standalone_argument(argument))
                {
                    return Err(
                        "MCP argument path or runtime substitution cannot be resolved from a standalone agent"
                            .into(),
                    );
                }
                output.insert("args".into(), json!(args));
            }
            if let Some(cwd) = config.get("cwd") {
                let cwd = cwd
                    .as_str()
                    .ok_or_else(|| "MCP cwd must be a string".to_string())?;
                if unstable_standalone_cwd(cwd) {
                    return Err(
                        "MCP cwd must be an absolute, non-dynamic path for a standalone agent"
                            .into(),
                    );
                }
                output.insert("cwd".into(), json!(cwd));
            }
            if let Some(env) = config.get("env") {
                normalize_mcp_env(env, &mut output)?;
            }
        }
        "http" | "streamable-http" | "streamable_http" => {
            let url = config
                .get("url")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "HTTP MCP server is missing url".to_string())?;
            if url_has_literal_credentials(url) {
                return Err("MCP URL may contain a literal credential".into());
            }
            output.insert("url".into(), json!(url));
            if let Some(headers) = config.get("headers").or_else(|| config.get("http_headers")) {
                normalize_mcp_headers(headers, &mut output)?;
            }
            if let Some(headers) = config.get("env_http_headers") {
                let headers = string_map(headers, "env_http_headers")?;
                output.insert("env_http_headers".into(), json!(headers));
            }
            if let Some(variable) = config
                .get("bearer_token_env_var")
                .or_else(|| config.get("bearerTokenEnvVar"))
            {
                let variable = variable
                    .as_str()
                    .filter(|value| valid_env_name(value))
                    .ok_or_else(|| "bearer token env var is invalid".to_string())?;
                output.insert("bearer_token_env_var".into(), json!(variable));
            }
        }
        other => return Err(format!("unsupported MCP transport {other}")),
    }
    for key in ["enabled", "required"] {
        if let Some(value) = config.get(key) {
            if !value.is_boolean() {
                return Err(format!("MCP {key} must be boolean"));
            }
            output.insert(key.into(), value.clone());
        }
    }
    for key in [
        "startup_timeout_sec",
        "startup_timeout_ms",
        "tool_timeout_sec",
    ] {
        if let Some(value) = config.get(key) {
            if !value.is_number() {
                return Err(format!("MCP {key} must be numeric"));
            }
            output.insert(key.into(), value.clone());
        }
    }
    Ok(output)
}

fn normalize_mcp_env(
    value: &JsonValue,
    output: &mut BTreeMap<String, JsonValue>,
) -> Result<(), String> {
    let values = string_map(value, "env")?;
    let mut literal = BTreeMap::new();
    let mut forwarded = BTreeSet::new();
    for (key, value) in values {
        if let Some(variable) = environment_reference(&value) {
            if variable != key {
                return Err(format!(
                    "MCP env remapping {key} from {variable} has no exact Codex equivalent"
                ));
            }
            forwarded.insert(variable);
        } else {
            if text_has_literal_secret(&key, &value) {
                return Err(format!("MCP env {key} may contain a literal credential"));
            }
            literal.insert(key, value);
        }
    }
    if !literal.is_empty() {
        output.insert("env".into(), json!(literal));
    }
    if !forwarded.is_empty() {
        output.insert("env_vars".into(), json!(forwarded));
    }
    Ok(())
}

fn normalize_mcp_headers(
    value: &JsonValue,
    output: &mut BTreeMap<String, JsonValue>,
) -> Result<(), String> {
    let values = string_map(value, "headers")?;
    let mut literal = BTreeMap::new();
    let mut forwarded = BTreeMap::new();
    for (header, value) in values {
        if let Some(variable) = environment_reference(&value) {
            forwarded.insert(header, variable);
        } else if header.eq_ignore_ascii_case("authorization") {
            if let Some(reference) = value
                .strip_prefix("Bearer ")
                .and_then(environment_reference)
            {
                output.insert("bearer_token_env_var".into(), json!(reference));
            } else {
                return Err("literal Authorization header was rejected".into());
            }
        } else {
            if text_has_literal_secret(&header, &value) {
                return Err(format!(
                    "MCP header {header} may contain a literal credential"
                ));
            }
            literal.insert(header, value);
        }
    }
    if !literal.is_empty() {
        output.insert("http_headers".into(), json!(literal));
    }
    if !forwarded.is_empty() {
        output.insert("env_http_headers".into(), json!(forwarded));
    }
    Ok(())
}

fn string_array(value: &JsonValue, field: &str) -> Result<Vec<String>, String> {
    value
        .as_array()
        .ok_or_else(|| format!("MCP {field} must be an array"))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("MCP {field} entries must be strings"))
        })
        .collect()
}

fn string_map(value: &JsonValue, field: &str) -> Result<BTreeMap<String, String>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("MCP {field} must be an object"))?
        .iter()
        .map(|(key, value)| {
            value
                .as_str()
                .map(|value| (key.clone(), value.to_string()))
                .ok_or_else(|| format!("MCP {field}.{key} must be a string"))
        })
        .collect()
}

fn environment_reference(value: &str) -> Option<String> {
    value
        .strip_prefix("${")
        .and_then(|value| value.strip_suffix('}'))
        .filter(|value| valid_env_name(value))
        .map(str::to_string)
}

fn valid_env_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn text_has_literal_secret(key: &str, value: &str) -> bool {
    secret_like(key, &JsonValue::String(value.to_string()))
}

fn mcp_args_have_literal_secret(args: &[String]) -> bool {
    args.iter().enumerate().any(|(index, argument)| {
        if text_has_literal_secret("", argument) {
            return true;
        }
        if let Some((key, value)) = argument.split_once('=') {
            if sensitive_field_name(key) && text_has_literal_secret(key, value) {
                return true;
            }
        }
        sensitive_field_name(argument)
            && args
                .get(index + 1)
                .is_some_and(|value| text_has_literal_secret(argument, value))
    })
}

fn plugin_runtime_reference(value: &str) -> bool {
    [
        "${CLAUDE_PLUGIN_ROOT}",
        "${CLAUDE_PLUGIN_DATA}",
        "${PLUGIN_ROOT}",
        "${PLUGIN_DATA}",
    ]
    .iter()
    .any(|pattern| value.contains(pattern))
}

fn dynamic_runtime_reference(value: &str) -> bool {
    value.contains("${") || value.contains("$(") || value.contains('`')
}

fn looks_target_absolute(value: &str) -> bool {
    Path::new(value).is_absolute()
        || value.starts_with("\\\\")
        || value.as_bytes().get(1) == Some(&b':')
            && value
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
}

fn unstable_standalone_command(value: &str) -> bool {
    plugin_runtime_reference(value)
        || dynamic_runtime_reference(value)
        || (!looks_target_absolute(value)
            && (value.starts_with('.') || value.contains('/') || value.contains('\\')))
}

fn unstable_standalone_argument(value: &str) -> bool {
    if plugin_runtime_reference(value) || dynamic_runtime_reference(value) {
        return true;
    }
    let candidate = value
        .strip_prefix('-')
        .and_then(|value| value.split_once('=').map(|(_, path)| path))
        .unwrap_or(value);
    !candidate.contains("://")
        && !looks_target_absolute(candidate)
        && (candidate.starts_with('.') || candidate.contains('/') || candidate.contains('\\'))
}

fn unstable_standalone_cwd(value: &str) -> bool {
    plugin_runtime_reference(value)
        || dynamic_runtime_reference(value)
        || !looks_target_absolute(value)
}

fn url_has_literal_credentials(value: &str) -> bool {
    let without_scheme = value
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(value);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if percent_decode_repeated(authority).contains('@') {
        return true;
    }
    value
        .split_once('?')
        .map(|(_, query)| {
            query.split('&').any(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                let key = percent_decode_repeated(key);
                let value = percent_decode_repeated(value);
                text_has_literal_secret(&key, &value)
            })
        })
        .unwrap_or(false)
}

fn percent_decode_repeated(value: &str) -> String {
    let mut decoded = value.to_string();
    for _ in 0..3 {
        let next = percent_decode_once(&decoded);
        if next == decoded {
            break;
        }
        decoded = next;
    }
    decoded
}

fn percent_decode_once(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                output.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex_value(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

pub fn render_skill(
    skill: &SkillComponent,
    target: Agent,
    porter_version: &str,
    body_prefix: Option<&str>,
) -> crate::Result<(String, Option<String>, JsonValue)> {
    let mut output = skill.portable_frontmatter.clone();
    output.insert(
        YamlValue::String("name".into()),
        YamlValue::String(skill.name.clone()),
    );
    output.insert(
        YamlValue::String("description".into()),
        YamlValue::String(skill.description.clone()),
    );
    if target == Agent::Claude && !skill.implicit_allowed {
        output.insert(
            YamlValue::String("disable-model-invocation".into()),
            YamlValue::Bool(true),
        );
    }
    let body = match body_prefix {
        Some(prefix) => format!("{}\n\n{}", prefix.trim_end(), skill.body.trim_start()),
        None => skill.body.clone(),
    };
    let skill_md = frontmatter::render(&output, &body)?;
    let openai_yaml = if target == Agent::Codex && !skill.implicit_allowed {
        Some(frontmatter::build_openai_yaml(
            &skill.name,
            &skill.description,
        )?)
    } else {
        None
    };
    let provenance = json!({
        "kind": "skill",
        "name": skill.name,
        "source": skill.source,
        "source_only_fields": skill.provenance,
        "implicit_invocation": skill.implicit_allowed,
        "rendered_by": porter_version,
    });
    Ok((skill_md, openai_yaml, provenance))
}

pub fn render_agents(
    ir: &PluginComponentIr,
    marketplace: &str,
    plugin: &str,
) -> crate::Result<Vec<RenderedAgent>> {
    let mut rendered = Vec::new();
    let mut names = HashSet::new();
    for agent in &ir.agents {
        let stable_name = format!(
            "claude-{}-{}-{}",
            stable_segment(marketplace),
            stable_segment(plugin),
            stable_segment(&agent.name)
        );
        if !names.insert(stable_name.clone()) {
            return Err(format!("duplicate canonical agent name {stable_name:?}").into());
        }
        let mut instructions = agent.body.trim().to_string();
        if agent.tool_policy_present {
            instructions.push_str("\n\nCompatibility advisory: ");
            if !agent.advisory_tools.is_empty() {
                instructions.push_str("the source Claude agent allows only: ");
                instructions.push_str(&agent.advisory_tools.join(", "));
                instructions.push_str(". ");
            } else if agent.advisory_disallowed_tools.is_empty() {
                instructions.push_str("the source Claude agent has an empty tool allowlist. ");
            }
            if !agent.advisory_disallowed_tools.is_empty() {
                instructions.push_str("The source Claude agent denies: ");
                instructions.push_str(&agent.advisory_disallowed_tools.join(", "));
                instructions.push_str(". ");
            }
            instructions.push_str(
                "Codex equivalents were applied where exact controls exist. Codex custom agents inherit parent MCP servers and cannot clear unlisted servers, and Codex has no generic per-agent allowlist for remaining built-in distinctions; treat every unrepresentable source rule as a binding instruction.",
            );
        }
        let unhashed = render_agent_toml(
            &stable_name,
            &agent.description,
            &instructions,
            agent.read_only,
            agent.disable_web_search,
            agent.disable_subagents,
            &agent.mcp_tool_policies,
            agent.model.as_deref(),
            agent.reasoning_effort.as_deref(),
            marketplace,
            plugin,
            &agent.name,
            &agent.source.source_path,
            "",
        );
        let render_hash = sha256(unhashed.as_bytes());
        let toml = render_agent_toml(
            &stable_name,
            &agent.description,
            &instructions,
            agent.read_only,
            agent.disable_web_search,
            agent.disable_subagents,
            &agent.mcp_tool_policies,
            agent.model.as_deref(),
            agent.reasoning_effort.as_deref(),
            marketplace,
            plugin,
            &agent.name,
            &agent.source.source_path,
            &render_hash,
        );
        let mut provenance = agent.provenance.clone();
        if let Some(mapping) = &agent.model_mapping {
            provenance.insert(
                "porter.model_mapping".into(),
                serde_json::to_value(mapping)?,
            );
        }
        rendered.push(RenderedAgent {
            stable_name,
            source_name: agent.name.clone(),
            source_path: agent.source.source_path.clone(),
            render_hash,
            toml,
            provenance,
        });
    }
    Ok(rendered)
}

#[allow(clippy::too_many_arguments)]
fn render_agent_toml(
    stable_name: &str,
    description: &str,
    instructions: &str,
    read_only: bool,
    disable_web_search: bool,
    disable_subagents: bool,
    mcp_tool_policies: &[AgentMcpToolPolicy],
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    marketplace: &str,
    plugin: &str,
    source_name: &str,
    source_path: &str,
    render_hash: &str,
) -> String {
    let mut output = format!(
        "# ported_by = {}\n# porter_version = {}\n# source_agent = claude\n# source_marketplace = {}\n# source_plugin = {}\n# source_name = {}\n# source_path = {}\n# render_hash = {}\nname = {}\ndescription = {}\ndeveloper_instructions = {}\n",
        crate::PORTER_ID,
        crate::PORTER_VERSION,
        comment_value(marketplace),
        comment_value(plugin),
        comment_value(source_name),
        comment_value(source_path),
        render_hash,
        toml_string(stable_name),
        toml_string(description),
        toml_string(instructions),
    );
    if read_only {
        output.push_str("sandbox_mode = \"read-only\"\n");
    }
    if disable_web_search {
        output.push_str("web_search = \"disabled\"\n");
    }
    if let Some(model) = model {
        output.push_str(&format!("model = {}\n", toml_string(model)));
    }
    if let Some(effort) = reasoning_effort {
        output.push_str(&format!(
            "model_reasoning_effort = {}\n",
            toml_string(effort)
        ));
    }
    if disable_subagents {
        output.push_str("\n[agents]\nenabled = false\n");
    }
    for policy in mcp_tool_policies {
        output.push_str(&format!(
            "\n[mcp_servers.{}]\n",
            toml_string(&policy.server)
        ));
        for (key, value) in &policy.server_config {
            output.push_str(&format!("{key} = {}\n", toml_value(value)));
        }
        if let Some(enabled_tools) = &policy.enabled_tools {
            output.push_str(&format!(
                "enabled_tools = {}\n",
                toml_value(&json!(enabled_tools))
            ));
        }
        if !policy.disabled_tools.is_empty() {
            output.push_str(&format!(
                "disabled_tools = {}\n",
                toml_value(&json!(policy.disabled_tools))
            ));
        }
    }
    output
}

pub fn copy_skill_tree(
    skill: &SkillComponent,
    destination: &Path,
    target: Agent,
    body_prefix: Option<&str>,
) -> crate::Result<JsonValue> {
    fs::create_dir_all(destination)?;
    let mut excluded_sensitive_resources = Vec::new();
    copy_tree_filtered(
        &skill.source_dir,
        &skill.source_dir,
        destination,
        skill.plugin_root_entrypoint,
        &mut excluded_sensitive_resources,
    )?;
    let (skill_md, openai_yaml, mut provenance) =
        render_skill(skill, target, crate::PORTER_VERSION, body_prefix)?;
    if !excluded_sensitive_resources.is_empty() {
        if let Some(object) = provenance.as_object_mut() {
            object.insert(
                "excluded_sensitive_resources".into(),
                json!(excluded_sensitive_resources),
            );
        }
    }
    fs::write(destination.join("SKILL.md"), skill_md)?;
    let openai_path = destination.join("agents/openai.yaml");
    if let Some(openai_yaml) = openai_yaml {
        fs::create_dir_all(openai_path.parent().unwrap())?;
        fs::write(openai_path, openai_yaml)?;
    } else if openai_path.exists() {
        fs::remove_file(openai_path)?;
    }
    Ok(provenance)
}

fn copy_tree_filtered(
    root: &Path,
    current: &Path,
    destination: &Path,
    plugin_root_entrypoint: bool,
    excluded_sensitive_resources: &mut Vec<String>,
) -> crate::Result<()> {
    let mut entries = fs::read_dir(current)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let ty = entry.file_type()?;
        if ty.is_symlink() {
            return Err(
                format!("refusing symlink in skill tree: {}", entry.path().display()).into(),
            );
        }
        let relative = entry.path().strip_prefix(root)?.to_path_buf();
        let slash = relative.to_string_lossy().replace('\\', "/");
        let top = relative
            .components()
            .next()
            .and_then(|component| component.as_os_str().to_str())
            .unwrap_or("");
        if slash == "SKILL.md" || slash == ".agent-porter.json" || slash == "agents/openai.yaml" {
            continue;
        }
        if sensitive_resource_path(&relative) {
            excluded_sensitive_resources.push(slash);
            continue;
        }
        if plugin_root_entrypoint
            && matches!(
                top,
                ".git"
                    | ".svn"
                    | ".hg"
                    | ".in_use"
                    | ".claude-plugin"
                    | ".codex-plugin"
                    | "agents"
                    | "hooks"
                    | "target"
            )
        {
            continue;
        }
        if ty.is_dir() {
            copy_tree_filtered(
                root,
                &entry.path(),
                destination,
                plugin_root_entrypoint,
                excluded_sensitive_resources,
            )?;
        } else if ty.is_file() {
            let output = destination.join(&relative);
            if let Some(parent) = output.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), output)?;
        }
    }
    Ok(())
}

pub fn sensitive_resource_path(relative: &Path) -> bool {
    let name = relative
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let extension = relative
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    (name == ".env" || (name.starts_with(".env.") && name != ".env.example"))
        || matches!(
            extension.as_str(),
            "pem" | "key" | "p12" | "pfx" | "jks" | "keystore"
        )
        || matches!(
            name.as_str(),
            "credentials" | "credentials.json" | "secrets.json"
        )
}

pub fn component_provenance(ir: &PluginComponentIr) -> JsonValue {
    let skills = ir
        .skills
        .iter()
        .map(|skill| {
            json!({
                "kind": "skill",
                "name": skill.name,
                "source": skill.source,
                "source_only_fields": skill.provenance,
                "plugin_root_entrypoint": skill.plugin_root_entrypoint,
                "command_entrypoints": skill.command_entrypoints,
            })
        })
        .collect::<Vec<_>>();
    let agents = ir
        .agents
        .iter()
        .map(|agent| {
            json!({
                "kind": "agent",
                "name": agent.name,
                "source": agent.source,
                "source_only_fields": agent.provenance,
                "model_mapping": agent.model_mapping,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "skills": skills,
        "agents": agents,
        "diagnostics": ir.diagnostics,
        "missing_declared_components": ir.missing_declared_components,
    })
}

pub fn render_hash(
    source_hash: &str,
    target: Agent,
    ir: &PluginComponentIr,
) -> crate::Result<String> {
    let value = json!({
        "source_hash": source_hash,
        "target": target.as_str(),
        "porter_version": crate::PORTER_VERSION,
        "components": component_provenance(ir),
    });
    Ok(sha256(&serde_json::to_vec(&value)?))
}

pub fn safe_name(value: &str) -> String {
    let output = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    let collapsed = output
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if collapsed.is_empty() {
        "component".into()
    } else {
        collapsed
    }
}

/// Keep conventional lowercase-hyphen identifiers readable while making lossy
/// normalization injective enough for global filenames. Non-canonical source
/// segments receive a digest of their exact identity, so `foo_bar`, `foo/bar`,
/// and `foo-bar` cannot silently share one managed output.
pub fn stable_segment(value: &str) -> String {
    let safe = safe_name(value);
    if value == safe {
        safe
    } else {
        format!("{}-{}", safe, &sha256(value.as_bytes())[..12])
    }
}

fn relative_slash(root: &Path, path: &Path) -> crate::Result<String> {
    Ok(path
        .strip_prefix(root)?
        .to_string_lossy()
        .replace('\\', "/"))
}

fn diag(
    component: &str,
    field: &str,
    class: CompatibilityClass,
    message: &str,
) -> CompatibilityDiagnostic {
    CompatibilityDiagnostic {
        component: component.into(),
        field: field.into(),
        class,
        message: message.into(),
    }
}

fn yaml_to_json(value: &YamlValue) -> JsonValue {
    match value {
        YamlValue::Null => JsonValue::Null,
        YamlValue::Bool(value) => JsonValue::Bool(*value),
        YamlValue::Number(value) => serde_json::to_value(value).unwrap_or(JsonValue::Null),
        YamlValue::String(value) => JsonValue::String(value.clone()),
        YamlValue::Sequence(values) => JsonValue::Array(values.iter().map(yaml_to_json).collect()),
        YamlValue::Mapping(values) => {
            let mut output = JsonMap::new();
            for (key, value) in values {
                if let Some(key) = key.as_str() {
                    output.insert(key.into(), yaml_to_json(value));
                }
            }
            JsonValue::Object(output)
        }
        YamlValue::Tagged(value) => yaml_to_json(&value.value),
    }
}

fn sanitized_provenance_value(
    component: &str,
    path: &str,
    value: &YamlValue,
    diagnostics: &mut Vec<CompatibilityDiagnostic>,
) -> Option<JsonValue> {
    match value {
        YamlValue::Mapping(mapping) => {
            let mut output = JsonMap::new();
            for (key, value) in mapping {
                let Some(key) = key.as_str() else {
                    continue;
                };
                let child = format!("{path}.{key}");
                if let Some(value) =
                    sanitized_provenance_value(component, &child, value, diagnostics)
                {
                    output.insert(key.into(), value);
                }
            }
            Some(JsonValue::Object(output))
        }
        YamlValue::Sequence(sequence) => Some(JsonValue::Array(
            sequence
                .iter()
                .filter_map(|value| sanitized_provenance_value(component, path, value, diagnostics))
                .collect(),
        )),
        _ => {
            let value = yaml_to_json(value);
            if secret_like(path, &value) {
                diagnostics.push(diag(
                    component,
                    path,
                    CompatibilityClass::Unsupported,
                    "secret-like metadata was excluded from generated output and provenance",
                ));
                None
            } else {
                Some(value)
            }
        }
    }
}

fn secret_like(key: &str, value: &JsonValue) -> bool {
    let sensitive_key = sensitive_field_name(key);
    value.as_str().is_some_and(|value| {
        let trimmed = value.trim();
        let environment_reference = trimmed.starts_with("${")
            || trimmed.starts_with("$env:")
            || trimmed.starts_with("env:");
        !environment_reference
            && !trimmed.is_empty()
            && (sensitive_key
                || trimmed.to_ascii_lowercase().starts_with("bearer ")
                || trimmed.contains(concat!("-----BEGIN ", "PRIVATE KEY-----"))
                || trimmed.contains(concat!("-----BEGIN RSA ", "PRIVATE KEY-----"))
                || (trimmed.starts_with("AKIA")
                    && trimmed.len() >= 16
                    && trimmed.bytes().all(|byte| byte.is_ascii_alphanumeric())))
    })
}

fn sensitive_field_name(key: &str) -> bool {
    let key = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    [
        "token",
        "secret",
        "password",
        "apikey",
        "credential",
        "authorization",
        "cookie",
        "privatekey",
        "accesskey",
        "session",
        "bearer",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

fn toml_string(value: &str) -> String {
    serde_json::to_string(value).expect("string serialization cannot fail")
}

fn toml_value(value: &JsonValue) -> String {
    match value {
        JsonValue::String(value) => toml_string(value),
        JsonValue::Bool(value) => value.to_string(),
        JsonValue::Number(value) => value.to_string(),
        JsonValue::Array(values) => format!(
            "[{}]",
            values.iter().map(toml_value).collect::<Vec<_>>().join(", ")
        ),
        JsonValue::Object(values) => {
            let mut values = values.iter().collect::<Vec<_>>();
            values.sort_by_key(|(key, _)| *key);
            format!(
                "{{ {} }}",
                values
                    .into_iter()
                    .map(|(key, value)| format!("{} = {}", toml_string(key), toml_value(value)))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
        JsonValue::Null => "\"\"".into(),
    }
}

fn comment_value(value: &str) -> String {
    value.replace(['\r', '\n'], " ")
}

fn sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_names_are_deterministic_and_namespaced() {
        assert_eq!(safe_name("Acme / Demo"), "acme-demo");
        assert_eq!(safe_name("---"), "component");
        assert_eq!(stable_segment("acme-demo"), "acme-demo");
        assert_ne!(stable_segment("foo_bar"), stable_segment("foo-bar"));
        assert_eq!(stable_segment("foo_bar"), stable_segment("foo_bar"));
    }

    #[test]
    fn toml_strings_escape_instructions() {
        assert_eq!(toml_string("a\n\"b\""), "\"a\\n\\\"b\\\"\"");
    }

    #[test]
    fn traversal_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        assert!(contained_component_path(root.path(), "../escape").is_err());
        assert!(contained_component_path(root.path(), "/absolute").is_err());
    }

    #[test]
    fn codex_component_discovery_does_not_parse_claude_agent_mcp_inputs() {
        let plugin = tempfile::tempdir().unwrap();
        fs::create_dir_all(plugin.path().join("skills/manual")).unwrap();
        fs::write(
            plugin.path().join("skills/manual/SKILL.md"),
            "---\nname: manual\ndescription: Manual workflow\n---\nRun manually.\n",
        )
        .unwrap();
        fs::write(plugin.path().join(".mcp.json"), "{ malformed").unwrap();
        let mappings = ModelMappings::builtin().unwrap();
        let ir = discover(
            plugin.path(),
            Agent::Codex,
            &json!({"name": "demo", "skills": "./skills"}),
            &mappings,
        )
        .unwrap();
        assert_eq!(ir.skills.len(), 1);
        assert!(!ir
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("bundled MCP")));
    }

    #[test]
    fn secret_like_values_are_detected_but_env_references_are_safe() {
        assert!(secret_like("api_token", &json!("literal")));
        assert!(secret_like("authorization", &json!("Bearer abc123")));
        assert!(secret_like("metadata", &json!("Bearer abc123")));
        assert!(secret_like(
            "material",
            &json!(["-----BEGIN PRIVATE ", "KEY-----\nabc"].concat())
        ));
        assert!(secret_like(
            "access_key",
            &json!(concat!("AKIA", "1234567890ABCDEF"))
        ));
        assert!(secret_like("X-Api-Key", &json!("literal")));
        assert!(!secret_like("api_token", &json!("${TOKEN}")));
        assert!(!secret_like("color", &json!("literal")));

        let value: YamlValue =
            serde_yaml::from_str("config:\n  api_token: literal\n  safe_token: ${TOKEN}\n")
                .unwrap();
        let mut diagnostics = Vec::new();
        let sanitized =
            sanitized_provenance_value("skill", "metadata", &value, &mut diagnostics).unwrap();
        assert!(sanitized["config"].get("api_token").is_none());
        assert_eq!(sanitized["config"]["safe_token"], "${TOKEN}");
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn mcp_tool_policy_requires_safe_self_contained_server_config() {
        let tools = vec![
            "Read".to_string(),
            "mcp__docs__search".to_string(),
            "mcp__global__lookup".to_string(),
        ];
        let servers = BTreeMap::from([(
            "docs".to_string(),
            json!({
                "command": "docs-server",
                "env": {"DOCS_TOKEN": "${DOCS_TOKEN}"}
            }),
        )]);
        let (policies, unresolved) = agent_mcp_tool_policies(&tools, &[], true, &servers);
        assert_eq!(policies.len(), 1);
        assert_eq!(policies[0].server, "docs");
        assert_eq!(policies[0].enabled_tools, Some(vec!["search".into()]));
        assert!(policies[0].disabled_tools.is_empty());
        assert_eq!(policies[0].server_config["env_vars"], json!(["DOCS_TOKEN"]));
        assert_eq!(unresolved.len(), 1);
        assert_eq!(unresolved[0].tools, vec!["mcp__global__lookup"]);
        assert!(unresolved[0].reason.contains("no safe bundled"));
    }

    #[test]
    fn mcp_tool_policy_maps_wildcard_allows_and_specific_denies() {
        let tools = vec!["mcp__docs__*".to_string()];
        let denied = vec!["mcp__docs__delete".to_string()];
        let servers = BTreeMap::from([("docs".to_string(), json!({"command": "docs-server"}))]);
        let (policies, unresolved) = agent_mcp_tool_policies(&tools, &denied, true, &servers);
        assert!(unresolved.is_empty());
        assert_eq!(policies.len(), 1);
        assert_eq!(policies[0].enabled_tools, None);
        assert_eq!(policies[0].disabled_tools, vec!["delete"]);
    }

    #[test]
    fn scoped_tool_rules_preserve_the_base_capability() {
        assert_eq!(tool_rule_base("Agent(worker)"), "Agent");
        assert_eq!(tool_rule_scope("Agent(worker)"), Some("worker"));
        assert_eq!(tool_rule_base("WebFetch(domain:example.com)"), "WebFetch");
        assert!(!is_bare_tool_rule("Agent(worker)", "Agent"));
        assert!(is_bare_tool_rule("Agent", "Agent"));
    }

    #[test]
    fn mcp_tool_policy_rejects_literal_credentials_and_unsupported_transports() {
        assert!(normalize_mcp_server_config(&json!({
            "command": "server",
            "env": {"API_TOKEN": "literal"}
        }))
        .is_err());
        assert!(normalize_mcp_server_config(&json!({
            "type": "sse",
            "url": "https://example.test/sse"
        }))
        .is_err());
        assert!(normalize_mcp_server_config(&json!({
            "type": "http",
            "url": concat!("https://user:", "password@example.test/mcp")
        }))
        .is_err());
        for args in [
            json!(["--token", "literal-secret"]),
            json!(["--api-key=literal-secret"]),
            json!(["--password", "literal-secret"]),
        ] {
            assert!(normalize_mcp_server_config(&json!({
                "command": "server",
                "args": args
            }))
            .is_err());
        }
        assert!(normalize_mcp_server_config(&json!({
            "type": "http",
            "url": "https://example.test/mcp",
            "headers": {"X-Api-Key": "literal-secret"}
        }))
        .is_err());
        for url in [
            "https://example.test/mcp?api%5Fkey=literal-secret",
            "https://example.test/mcp?api%255Fkey=literal-secret",
        ] {
            assert!(normalize_mcp_server_config(&json!({
                "type": "http",
                "url": url
            }))
            .is_err());
        }
    }

    #[test]
    fn mcp_config_rejects_unstable_paths_and_wrong_scalar_types() {
        for config in [
            json!({"command": "./server"}),
            json!({"command": "server", "args": ["scripts/server.js"]}),
            json!({"command": "server", "args": ["--config=scripts/config.json"]}),
            json!({"command": "server", "cwd": "."}),
            json!({"command": "server", "enabled": 1}),
            json!({"command": "server", "required": 1}),
            json!({"command": "server", "startup_timeout_sec": true}),
        ] {
            assert!(normalize_mcp_server_config(&config).is_err(), "{config}");
        }
        assert!(normalize_mcp_server_config(&json!({
            "command": "/usr/bin/server",
            "args": ["--mode", "read"],
            "cwd": "/tmp",
            "enabled": true,
            "required": false,
            "startup_timeout_sec": 2
        }))
        .is_ok());
    }

    #[test]
    fn mcp_http_environment_headers_map_without_secret_material() {
        let config = normalize_mcp_server_config(&json!({
            "type": "http",
            "url": "https://example.test/mcp",
            "headers": {
                "Authorization": "Bearer ${MCP_TOKEN}",
                "X-Tenant": "${TENANT_ID}",
                "X-Mode": "readonly"
            }
        }))
        .unwrap();
        assert_eq!(config["bearer_token_env_var"], "MCP_TOKEN");
        assert_eq!(config["env_http_headers"]["X-Tenant"], "TENANT_ID");
        assert_eq!(config["http_headers"]["X-Mode"], "readonly");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_default_mcp_config_is_rejected() {
        use std::os::unix::fs::symlink;

        let plugin = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            outside.path(),
            r#"{"mcpServers":{"docs":{"command":"docs-server"}}}"#,
        )
        .unwrap();
        symlink(outside.path(), plugin.path().join(".mcp.json")).unwrap();
        let mut diagnostics = Vec::new();
        let servers = discover_bundled_mcp_servers(
            plugin.path(),
            &json!({"name": "demo"}),
            "demo",
            &mut diagnostics,
        )
        .unwrap();
        assert!(servers.is_empty());
        assert!(diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("symlink")));
    }
}
