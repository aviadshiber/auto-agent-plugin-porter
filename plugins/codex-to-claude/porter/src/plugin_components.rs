//! Typed plugin-component discovery and target-aware lowering.
//!
//! Plugin manifests are target-specific build inputs.  This module normalizes
//! their bundled skills and Claude agents into a small IR before rendering
//! canonical target layouts.  Unsupported extensions are retained in
//! provenance and surfaced as diagnostics; they are never silently treated as
//! portable behavior.

use crate::agent::Agent;
use crate::frontmatter;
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
    pub reasoning_effort: Option<String>,
    pub read_only: bool,
    pub disable_web_search: bool,
    pub disable_subagents: bool,
    pub mcp_tool_policies: Vec<AgentMcpToolPolicy>,
    pub advisory_tools: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentMcpToolPolicy {
    pub server: String,
    pub enabled_tools: Vec<String>,
    pub server_config: BTreeMap<String, JsonValue>,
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
    let bundled_mcp_servers =
        discover_bundled_mcp_servers(&plugin_root, manifest, &manifest_name, &mut diagnostics)?;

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
        if !path.is_file() {
            continue;
        }
        match read_mcp_server_map(&path) {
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
    let implicit_allowed = skill_implicit_allowed(source_agent, &input, dir)?;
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
        preserve_codex_openai_metadata(dir, &name, &mut provenance, diagnostics)?;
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

fn preserve_codex_openai_metadata(
    dir: &Path,
    component: &str,
    provenance: &mut BTreeMap<String, JsonValue>,
    diagnostics: &mut Vec<CompatibilityDiagnostic>,
) -> crate::Result<()> {
    let path = dir.join("agents/openai.yaml");
    if !path.is_file() {
        return Ok(());
    }
    let text = fs::read_to_string(path)?;
    let value: YamlValue = serde_yaml::from_str(&text)?;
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
    Ok(())
}

fn skill_implicit_allowed(source: Agent, input: &Mapping, dir: &Path) -> crate::Result<bool> {
    if frontmatter::get_bool(input, "disable-model-invocation") == Some(true) {
        return Ok(false);
    }
    if source == Agent::Codex {
        let path = dir.join("agents/openai.yaml");
        if path.exists() {
            let text = fs::read_to_string(&path)?;
            let value: YamlValue = serde_yaml::from_str(&text)?;
            if value
                .get("policy")
                .and_then(YamlValue::as_mapping)
                .and_then(|policy| policy.get("allow_implicit_invocation"))
                .and_then(YamlValue::as_bool)
                == Some(false)
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn parse_agent(
    plugin_root: &Path,
    file: &Path,
    manifest_path: &str,
    bundled_mcp_servers: &BTreeMap<String, JsonValue>,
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
    let has_tool_policy = input.get("tools").is_some();
    let tools = agent_tools(input.get("tools"));
    let read_only = has_tool_policy
        && tools
            .iter()
            .filter(|tool| !tool.starts_with("mcp__"))
            .all(|tool| {
                matches!(
                    tool.as_str(),
                    "Read" | "Grep" | "Glob" | "LSP" | "WebFetch" | "WebSearch"
                )
            });
    let disable_web_search = has_tool_policy
        && !tools
            .iter()
            .any(|tool| matches!(tool.as_str(), "WebFetch" | "WebSearch"));
    let disable_subagents = has_tool_policy
        && !tools
            .iter()
            .any(|tool| matches!(tool.as_str(), "Agent" | "Task"));
    let (mcp_tool_policies, unresolved_mcp_tools) =
        agent_mcp_tool_policies(&tools, bundled_mcp_servers);
    let reasoning_effort = ["low", "medium", "high"]
        .iter()
        .find(|value| {
            frontmatter::get_str(&input, "effort").as_deref() == Some(**value)
                || frontmatter::get_str(&input, "reasoning_effort").as_deref() == Some(**value)
        })
        .map(|value| (*value).to_string());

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
            "tools" => {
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
                        "disabled Codex web search because the explicit Claude allowlist omits web tools",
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
                        CompatibilityClass::Translated,
                        "mapped bundled MCP tool restrictions to agent-scoped Codex enabled_tools allowlists",
                    ));
                }
                if !unresolved_mcp_tools.is_empty() {
                    diagnostics.push(diag(
                        &name,
                        "tools.mcp",
                        CompatibilityClass::PreservedOnly,
                        "MCP tool restrictions without a safe bundled server definition were retained as advisory instructions",
                    ));
                }
                diagnostics.push(diag(
                    &name,
                    key,
                    CompatibilityClass::PreservedOnly,
                    "Codex has no generic per-agent allowlist for built-in tool names; unrepresentable distinctions were retained as advisory instructions",
                ));
            }
            "model" => diagnostics.push(diag(
                &name,
                key,
                CompatibilityClass::Unsupported,
                "Claude model identifier omitted so the Codex parent/default model is inherited",
            )),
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
        reasoning_effort,
        read_only,
        disable_web_search,
        disable_subagents,
        mcp_tool_policies,
        advisory_tools: tools,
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

fn agent_mcp_tool_policies(
    tools: &[String],
    bundled_mcp_servers: &BTreeMap<String, JsonValue>,
) -> (Vec<AgentMcpToolPolicy>, Vec<String>) {
    let mut requested: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for tool in tools {
        let Some(rest) = tool.strip_prefix("mcp__") else {
            continue;
        };
        let Some((server, tool_name)) = rest.split_once("__") else {
            continue;
        };
        if !server.is_empty() && !tool_name.is_empty() {
            requested
                .entry(server.to_string())
                .or_default()
                .insert(tool_name.to_string());
        }
    }
    let mut policies = Vec::new();
    let mut unresolved = Vec::new();
    for (server, enabled_tools) in requested {
        let Some(config) = bundled_mcp_servers.get(&server) else {
            unresolved.extend(
                enabled_tools
                    .iter()
                    .map(|tool| format!("mcp__{server}__{tool}")),
            );
            continue;
        };
        match normalize_mcp_server_config(config) {
            Ok(server_config) => policies.push(AgentMcpToolPolicy {
                server,
                enabled_tools: enabled_tools.into_iter().collect(),
                server_config,
            }),
            Err(_) => unresolved.extend(
                enabled_tools
                    .iter()
                    .map(|tool| format!("mcp__{server}__{tool}")),
            ),
        }
    }
    (policies, unresolved)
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
            if standalone_agent_path_reference(command) {
                return Err(
                    "plugin-root MCP command cannot be resolved from a standalone agent".into(),
                );
            }
            output.insert("command".into(), json!(command));
            if let Some(args) = config.get("args") {
                let args = string_array(args, "args")?;
                if args
                    .iter()
                    .any(|argument| text_has_literal_secret("args", argument))
                {
                    return Err("MCP arguments may contain a literal credential".into());
                }
                if args
                    .iter()
                    .any(|argument| standalone_agent_path_reference(argument))
                {
                    return Err(
                        "plugin-root MCP argument cannot be resolved from a standalone agent"
                            .into(),
                    );
                }
                output.insert("args".into(), json!(args));
            }
            if let Some(cwd) = config.get("cwd") {
                let cwd = cwd
                    .as_str()
                    .ok_or_else(|| "MCP cwd must be a string".to_string())?;
                if standalone_agent_path_reference(cwd) {
                    return Err(
                        "plugin-root MCP cwd cannot be resolved from a standalone agent".into(),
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
    for key in [
        "enabled",
        "required",
        "startup_timeout_sec",
        "startup_timeout_ms",
        "tool_timeout_sec",
    ] {
        if let Some(value) = config.get(key) {
            if !value.is_boolean() && !value.is_number() {
                return Err(format!("MCP {key} must be boolean or numeric"));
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

fn standalone_agent_path_reference(value: &str) -> bool {
    [
        "${CLAUDE_PLUGIN_ROOT}",
        "${CLAUDE_PLUGIN_DATA}",
        "${PLUGIN_ROOT}",
        "${PLUGIN_DATA}",
    ]
    .iter()
    .any(|pattern| value.contains(pattern))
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
    if authority.contains('@') {
        return true;
    }
    value
        .split_once('?')
        .map(|(_, query)| {
            query.split('&').any(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                text_has_literal_secret(key, value)
            })
        })
        .unwrap_or(false)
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
        if !agent.advisory_tools.is_empty() {
            instructions.push_str(
                "\n\nCompatibility advisory: the source Claude agent restricts tools to: ",
            );
            instructions.push_str(&agent.advisory_tools.join(", "));
            instructions.push_str(
                ". Codex equivalents were enforced where available (sandbox, web search, subagents, and safely bundled MCP allowlists). Codex has no generic per-agent allowlist for remaining built-in tool distinctions; honor those as instructions.",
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
            agent.reasoning_effort.as_deref(),
            marketplace,
            plugin,
            &agent.name,
            &agent.source.source_path,
            &render_hash,
        );
        rendered.push(RenderedAgent {
            stable_name,
            source_name: agent.name.clone(),
            source_path: agent.source.source_path.clone(),
            render_hash,
            toml,
            provenance: agent.provenance.clone(),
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
        output.push_str(&format!(
            "enabled_tools = {}\n",
            toml_value(&json!(policy.enabled_tools))
        ));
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
    let key = key.to_ascii_lowercase();
    let sensitive_key = [
        "token",
        "secret",
        "password",
        "api_key",
        "apikey",
        "credential",
        "authorization",
        "cookie",
        "private_key",
        "privatekey",
        "access_key",
        "accesskey",
        "session",
        "bearer",
    ]
    .iter()
    .any(|needle| key.contains(needle));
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
        let (policies, unresolved) = agent_mcp_tool_policies(&tools, &servers);
        assert_eq!(policies.len(), 1);
        assert_eq!(policies[0].server, "docs");
        assert_eq!(policies[0].enabled_tools, vec!["search"]);
        assert_eq!(policies[0].server_config["env_vars"], json!(["DOCS_TOKEN"]));
        assert_eq!(unresolved, vec!["mcp__global__lookup"]);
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
}
