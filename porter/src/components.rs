//! Target-native compilation for installed plugins and global configuration.
//!
//! This module intentionally treats plugins as compiled output, not as a copy
//! of an agent's private plugin registry.  The target receives a self-contained
//! local marketplace below its own config directory; its native installer owns
//! enablement and trust.  Consequently a first run can safely catalogue a
//! plugin without silently installing executable code.

use crate::agent::Agent;
use crate::hashing::hash_tree;
use crate::model_mapping::ModelMappings;
use crate::plugin_components::{self, CompatibilityClass, PluginComponentIr, RenderedAgent};
use crate::sync::SyncOptions;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug)]
pub struct Components {
    pub skills: bool,
    pub plugins: bool,
    pub user_hooks: bool,
    pub user_mcp: bool,
}
impl Components {
    pub fn all() -> Self {
        Self {
            skills: true,
            plugins: true,
            user_hooks: true,
            user_mcp: true,
        }
    }
    pub fn skills_only() -> Self {
        Self {
            skills: true,
            plugins: false,
            user_hooks: false,
            user_mcp: false,
        }
    }
    pub fn parse(list: &str) -> Result<Self, String> {
        let mut out = Self {
            skills: false,
            plugins: false,
            user_hooks: false,
            user_mcp: false,
        };
        for name in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match name {
                "skills" => out.skills = true,
                "plugins" => out.plugins = true,
                "user-hooks" => out.user_hooks = true,
                "user-mcp" => out.user_mcp = true,
                other => {
                    return Err(format!(
                    "unknown component {other:?}; expected skills, plugins, user-hooks, user-mcp"
                ))
                }
            }
        }
        if !out.skills && !out.plugins && !out.user_hooks && !out.user_mcp {
            return Err("--components must not be empty".into());
        }
        Ok(out)
    }
}

#[derive(Default, Debug, Serialize)]
pub struct ComponentReport {
    pub discovered: Vec<String>,
    pub translated: Vec<String>,
    pub generated: Vec<String>,
    pub unchanged: Vec<String>,
    pub pending: Vec<String>,
    pub pending_install: Vec<String>,
    pub refreshed: Vec<String>,
    pub degraded: Vec<String>,
    pub preserved_only: Vec<String>,
    pub conflicted: Vec<String>,
    pub skipped: Vec<String>,
    /// Source plugins suppressed by an enabled target-native plugin with the
    /// same manifest name. Entries include the native manifest path.
    pub skipped_native_plugin: Vec<String>,
    /// Porter bundles removed because their source plugin became native.
    pub pruned_native_plugin: Vec<String>,
    pub native_inventory_warnings: Vec<String>,
    pub failed: Vec<String>,
    pub errors: Vec<String>,
}

pub fn sync_non_skills(opts: &SyncOptions) -> crate::Result<ComponentReport> {
    let mut report = ComponentReport::default();
    if opts.components.plugins {
        if let Err(e) = sync_plugins(opts, &mut report) {
            report.errors.push(format!("plugins: {e}"));
        }
    }
    if opts.components.user_hooks || opts.components.user_mcp {
        if let Err(e) = sync_user_config(opts, &mut report) {
            report.errors.push(format!("user-config: {e}"));
        }
    }
    Ok(report)
}

fn marketplace_name(source: Agent) -> String {
    format!("agent-porter-from-{}", source.as_str())
}
fn bundle_name(source: Agent, marketplace: &str, plugin: &str) -> String {
    format!(
        "{}-{}-{}",
        source.as_str(),
        plugin_components::stable_segment(marketplace),
        plugin_components::stable_segment(plugin)
    )
}
/// Only installed+enabled entries are eligible.  Claude's documented state is
/// `plugins/installed_plugins.json`; a missing state file deliberately means no
/// plugin discovery, rather than recursively copying cache directories that may
/// hold disabled or stale plugins. Older Claude releases and test fixtures used
/// the config-root path, which remains a compatibility fallback.
fn installed_plugins(source: Agent, source_dir: &Path) -> Vec<(String, PathBuf)> {
    if source == Agent::Codex {
        return codex_installed_plugins(source_dir);
    }
    let current = source_dir.join("plugins").join("installed_plugins.json");
    let legacy = source_dir.join("installed_plugins.json");
    let path = if current.is_file() { current } else { legacy };
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(state) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let enabled = fs::read_to_string(source_dir.join("settings.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|s| s.get("enabledPlugins").and_then(Value::as_object).cloned())
        .unwrap_or_default();
    let Some(plugins) = state.get("plugins").and_then(Value::as_object) else {
        return Vec::new();
    };
    plugins
        .iter()
        .flat_map(|(id, installs)| {
            installs
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|install| {
                    let path = install
                        .get("installPath")
                        .or_else(|| install.get("path"))
                        .and_then(Value::as_str)?;
                    let is_enabled = enabled.get(id).and_then(Value::as_bool).unwrap_or(false);
                    is_enabled.then(|| (id.clone(), PathBuf::from(path)))
                })
        })
        .collect()
}

/// Merge Codex's resolved inventory with its persisted config. The inventory
/// adds runtime-managed marketplaces that have no user-config marketplace
/// table; the config fallback keeps discovery working with older/unavailable
/// Codex CLIs and direct local-path entries.
fn codex_installed_plugins(source_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut installed: BTreeMap<String, PathBuf> = codex_installed_plugins_from_config(source_dir)
        .into_iter()
        .collect();
    if let Some(inventory) = codex_plugin_inventory(source_dir) {
        installed.extend(inventory);
    }
    installed.into_iter().collect()
}

fn codex_plugin_inventory(source_dir: &Path) -> Option<Vec<(String, PathBuf)>> {
    let output = Command::new("codex")
        .args(["plugin", "list", "--json"])
        .env("CODEX_HOME", source_dir)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| parse_codex_plugin_inventory(&output.stdout))
        .flatten()
}

fn parse_codex_plugin_inventory(bytes: &[u8]) -> Option<Vec<(String, PathBuf)>> {
    let inventory: Value = serde_json::from_slice(bytes).ok()?;
    Some(
        inventory
            .get("installed")?
            .as_array()?
            .iter()
            .filter_map(|plugin| {
                let enabled = plugin.get("enabled").and_then(Value::as_bool) == Some(true);
                let installed = plugin.get("installed").and_then(Value::as_bool) != Some(false);
                let id = plugin.get("pluginId").and_then(Value::as_str)?;
                let path = plugin.get("source")?.get("path").and_then(Value::as_str)?;
                (enabled && installed).then(|| (id.to_string(), PathBuf::from(path)))
            })
            .collect(),
    )
}

/// Parse the persisted Codex 0.145+ schema. Direct `path` entries remain
/// supported for local fixtures and older installations.
fn codex_installed_plugins_from_config(source_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(text) = fs::read_to_string(source_dir.join("config.toml")) else {
        return Vec::new();
    };
    let marketplaces = simple_toml_sections(&text, "marketplaces");
    simple_toml_sections(&text, "plugins")
        .into_iter()
        .filter_map(|(id, entry)| {
            let enabled = entry.get("enabled").map(String::as_str) != Some("false");
            if !enabled {
                return None;
            }
            let path = entry.get("path").map(PathBuf::from).or_else(|| {
                let (plugin, marketplace) = id.rsplit_once('@')?;
                resolve_marketplace_plugin_path(source_dir, &marketplaces, marketplace, plugin)
            });
            path.map(|path| (id, path))
        })
        .collect()
}

fn resolve_marketplace_plugin_path(
    config_dir: &Path,
    marketplaces: &BTreeMap<String, BTreeMap<String, String>>,
    marketplace: &str,
    plugin: &str,
) -> Option<PathBuf> {
    let root = marketplaces
        .get(marketplace)?
        .get("source")
        .or_else(|| marketplaces.get(marketplace)?.get("path"))?;
    let root = root_path(config_dir, root);
    let text = fs::read_to_string(root.join(".agents/plugins/marketplace.json")).ok()?;
    let catalog: Value = serde_json::from_str(&text).ok()?;
    let source = catalog
        .get("plugins")?
        .as_array()?
        .iter()
        .find(|entry| entry.get("name").and_then(Value::as_str) == Some(plugin))?
        .get("source")?;
    let path = source
        .as_str()
        .or_else(|| source.get("path").and_then(Value::as_str))?;
    Some(root.join(path))
}

fn root_path(config_dir: &Path, raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        config_dir.join(path)
    }
}

/// Intentionally tiny TOML reader for the two declarative Codex tables that
/// the porter supports. It accepts `[plugins.name]` / `[mcp_servers.name]`
/// sections with scalar `key = value` fields, rejects everything else by
/// omission, and avoids adding a network-resolved dependency to the startup
/// binary.
fn simple_toml_sections(text: &str, prefix: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut output: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current = None::<String>;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            let needle = format!("{prefix}.");
            current = section.strip_prefix(&needle).map(unquote_toml);
            continue;
        }
        let Some(name) = current.as_ref() else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        output
            .entry(name.clone())
            .or_default()
            .insert(key.trim().to_string(), unquote_toml(value.trim()));
    }
    output
}
fn unquote_toml(value: &str) -> String {
    value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_string()
}

fn sync_plugins(opts: &SyncOptions, report: &mut ComponentReport) -> crate::Result<()> {
    let model_mappings = ModelMappings::load(&opts.target_dir, opts.model_mapping_file.as_deref())?;
    if opts.source == Agent::Claude && opts.target == Agent::Codex {
        ensure_agents_root(&opts.target_dir, !opts.dry_run)?;
    }
    let root = opts
        .target_dir
        .join("porter-marketplaces")
        .join(marketplace_name(opts.source));
    let bundles = root.join("plugins");
    let mut entries = Vec::new();
    let mut desired = HashSet::new();
    let mut desired_agents = HashSet::new();
    let mut active_agent_provenance = serde_json::Map::new();
    let mut transactions = Vec::new();
    let existing_agent_provenance = load_agent_provenance(&opts.target_dir);
    let native = target_native_plugins(opts, report);
    let mut active_target_plugins: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for (_, path) in installed_plugins(opts.target, &opts.target_dir) {
        if let Some(name) = manifest_name(&path, opts.target) {
            active_target_plugins.entry(name).or_default().push(path);
        }
    }
    let mut suppressed = HashMap::new();
    for (id, path) in installed_plugins(opts.source, &opts.source_dir) {
        if is_porter_bundle(&path) {
            report
                .skipped
                .push(format!("plugin {id}: porter-generated source"));
            continue;
        }
        let (marketplace, plugin) = split_id(&id, &path);
        let name = bundle_name(opts.source, &marketplace, &plugin);
        let out = bundles.join(&name);
        let Some(manifest) = plugin_manifest(&path, opts.source) else {
            report
                .degraded
                .push(format!("plugin {id}: missing or malformed source manifest"));
            // An enabled source that still exists is degraded, not deleted.
            // Retain its last valid generated bundle and catalog entry until
            // the source becomes readable again or is actually removed.
            if path.is_dir() {
                desired.insert(name.clone());
                if let Some(hash) = read_sidecar_hash(&out) {
                    entries.push(catalog_entry(opts.target, &name, &hash));
                }
                retain_existing_agents_for_plugin(
                    opts,
                    &name,
                    generated_plugin_is_active(&active_target_plugins, &name, &out),
                    &existing_agent_provenance,
                    &mut desired_agents,
                    &mut active_agent_provenance,
                    report,
                );
            }
            continue;
        };
        let manifest_name = manifest
            .get("name")
            .and_then(Value::as_str)
            .expect("plugin_manifest validates name")
            .to_string();
        if let Some(native_path) = native.get(&manifest_name) {
            report.skipped_native_plugin.push(format!(
                "{manifest_name}; native plugin found at {}",
                native_path.display()
            ));
            suppressed.insert(name, native_path.clone());
            continue;
        }
        desired.insert(name.clone());
        report.discovered.push(name.clone());
        let source_hash = match hash_tree(&path) {
            Ok(h) => h,
            Err(e) => {
                report.failed.push(format!("{name}: {e}"));
                if let Some(existing_hash) = read_sidecar_hash(&out) {
                    entries.push(catalog_entry(opts.target, &name, &existing_hash));
                }
                retain_existing_agents_for_plugin(
                    opts,
                    &name,
                    generated_plugin_is_active(&active_target_plugins, &name, &out),
                    &existing_agent_provenance,
                    &mut desired_agents,
                    &mut active_agent_provenance,
                    report,
                );
                continue;
            }
        };
        let ir = match plugin_components::discover(&path, opts.source, &manifest, &model_mappings) {
            Ok(ir) => ir,
            Err(error) => {
                report.failed.push(format!("{name}: {error}"));
                // The source plugin is still installed and enabled.  Keep the
                // last valid bundle until its required component is fixed.
                if let Some(hash) = read_sidecar_hash(&out) {
                    entries.push(catalog_entry(opts.target, &name, &hash));
                }
                retain_existing_agents_for_plugin(
                    opts,
                    &name,
                    generated_plugin_is_active(&active_target_plugins, &name, &out),
                    &existing_agent_provenance,
                    &mut desired_agents,
                    &mut active_agent_provenance,
                    report,
                );
                continue;
            }
        };
        classify_diagnostics(&ir, report);
        if ir.missing_declared_components {
            let retained = read_sidecar_hash(&out);
            report.failed.push(if retained.is_some() {
                format!(
                    "{name}: declared component path is missing; retained the last valid bundle"
                )
            } else {
                format!("{name}: declared component path is missing; no bundle was generated")
            });
            if let Some(existing_hash) = retained {
                entries.push(catalog_entry(opts.target, &name, &existing_hash));
            }
            retain_existing_agents_for_plugin(
                opts,
                &name,
                generated_plugin_is_active(&active_target_plugins, &name, &out),
                &existing_agent_provenance,
                &mut desired_agents,
                &mut active_agent_provenance,
                report,
            );
            continue;
        }
        let hash = match plugin_components::render_hash(&source_hash, opts.target, &ir) {
            Ok(hash) => hash,
            Err(error) => {
                report.failed.push(format!("{name}: {error}"));
                if let Some(existing_hash) = read_sidecar_hash(&out) {
                    entries.push(catalog_entry(opts.target, &name, &existing_hash));
                }
                retain_existing_agents_for_plugin(
                    opts,
                    &name,
                    generated_plugin_is_active(&active_target_plugins, &name, &out),
                    &existing_agent_provenance,
                    &mut desired_agents,
                    &mut active_agent_provenance,
                    report,
                );
                continue;
            }
        };
        let rendered_agents = if opts.source == Agent::Claude && opts.target == Agent::Codex {
            match plugin_components::render_agents(&ir, &marketplace, &plugin) {
                Ok(agents) => filter_rendered_agent_conflicts(
                    opts,
                    agents,
                    &existing_agent_provenance,
                    report,
                )?,
                Err(error) => {
                    report.failed.push(format!("{name}: {error}"));
                    if let Some(existing_hash) = read_sidecar_hash(&out) {
                        entries.push(catalog_entry(opts.target, &name, &existing_hash));
                    }
                    retain_existing_agents_for_plugin(
                        opts,
                        &name,
                        generated_plugin_is_active(&active_target_plugins, &name, &out),
                        &existing_agent_provenance,
                        &mut desired_agents,
                        &mut active_agent_provenance,
                        report,
                    );
                    continue;
                }
            }
        } else {
            Vec::new()
        };
        let old = read_sidecar_hash(&out);
        let plugin_active = generated_plugin_is_active(&active_target_plugins, &name, &out);
        let agent_snapshots = if plugin_active && !opts.dry_run {
            match snapshot_rendered_agents(&opts.target_dir, &rendered_agents) {
                Ok(snapshots) => snapshots,
                Err(error) => {
                    report.failed.push(format!("{name}: {error}"));
                    if let Some(existing_hash) = old.as_deref() {
                        entries.push(catalog_entry(opts.target, &name, existing_hash));
                    }
                    retain_existing_agents_for_plugin(
                        opts,
                        &name,
                        true,
                        &existing_agent_provenance,
                        &mut desired_agents,
                        &mut active_agent_provenance,
                        report,
                    );
                    continue;
                }
            }
        } else {
            Vec::new()
        };
        let mut plugin_commit = None;
        if old.as_deref() == Some(&hash) {
            report.unchanged.push(name.clone());
        } else {
            if !opts.dry_run {
                match stage_plugin(&path, &out, opts, &id, &hash, &ir, &rendered_agents, report) {
                    Ok(commit) => plugin_commit = Some(commit),
                    Err(e) => {
                        report.failed.push(format!("{name}: {e}"));
                        if let Some(existing_hash) = old.as_deref() {
                            entries.push(catalog_entry(opts.target, &name, existing_hash));
                        }
                        retain_existing_agents_for_plugin(
                            opts,
                            &name,
                            plugin_active,
                            &existing_agent_provenance,
                            &mut desired_agents,
                            &mut active_agent_provenance,
                            report,
                        );
                        continue;
                    }
                }
            }
        }
        if opts.source == Agent::Claude && opts.target == Agent::Codex {
            if plugin_active {
                if let Err(error) = reconcile_plugin_agents(
                    opts,
                    &name,
                    rendered_agents,
                    &existing_agent_provenance,
                    &mut desired_agents,
                    &mut active_agent_provenance,
                    report,
                ) {
                    let mut rollback_errors = restore_agent_snapshots(&agent_snapshots);
                    if let Some(commit) = plugin_commit.take() {
                        if let Err(rollback) = commit.rollback() {
                            rollback_errors.push(format!("bundle rollback failed: {rollback}"));
                        }
                    }
                    report.failed.push(format!(
                        "{name}: sidecar reconciliation failed and generated changes were rolled back: {error}"
                    ));
                    report.errors.extend(
                        rollback_errors
                            .into_iter()
                            .map(|message| format!("{name}: {message}")),
                    );
                    if let Some(existing_hash) = old.as_deref() {
                        entries.push(catalog_entry(opts.target, &name, existing_hash));
                    }
                    retain_existing_agents_for_plugin(
                        opts,
                        &name,
                        plugin_active,
                        &existing_agent_provenance,
                        &mut desired_agents,
                        &mut active_agent_provenance,
                        report,
                    );
                    continue;
                }
            } else {
                for agent in rendered_agents {
                    report.pending.push(format!(
                        "agent {}: waiting for generated plugin {name} to be installed and enabled",
                        agent.stable_name
                    ));
                }
            }
        }
        if plugin_commit.is_some() || !agent_snapshots.is_empty() {
            transactions.push(PluginTransaction {
                name: name.clone(),
                commit: plugin_commit,
                agent_snapshots,
            });
        }
        if old.as_deref() != Some(&hash) {
            report.generated.push(name.clone());
            if old.is_some() && opts.plugin_refresh {
                report.refreshed.push(name.clone());
            } else {
                report
                    .pending_install
                    .push(native_install(opts.target, &root, &name));
            }
        }
        entries.push(catalog_entry(opts.target, &name, &hash));
    }
    if opts.prune && opts.dry_run {
        if let Err(e) =
            prune_plugin_bundles(&bundles, opts.source, &desired, &suppressed, true, report)
        {
            report.errors.push(format!("plugin prune: {e}"));
        }
    }
    if !opts.dry_run {
        if let Err(error) = publish_catalog(opts.target, &root, entries) {
            for transaction in transactions.into_iter().rev() {
                report.errors.extend(transaction.rollback());
            }
            return Err(error);
        }
        for transaction in transactions {
            transaction.finish(report);
        }
        if opts.prune {
            if let Err(e) =
                prune_plugin_bundles(&bundles, opts.source, &desired, &suppressed, false, report)
            {
                report.errors.push(format!("plugin prune: {e}"));
            }
        }
    }
    if opts.source == Agent::Claude && opts.target == Agent::Codex {
        reconcile_stale_agents(opts, &desired_agents, &active_agent_provenance, report)?;
    }
    Ok(())
}

fn generated_plugin_is_active(
    active: &HashMap<String, Vec<PathBuf>>,
    name: &str,
    generated: &Path,
) -> bool {
    let Some(paths) = active.get(name) else {
        return false;
    };
    let generated_canonical = fs::canonicalize(generated).ok();
    paths.iter().any(|path| {
        generated_canonical
            .as_ref()
            .zip(fs::canonicalize(path).ok().as_ref())
            .is_some_and(|(expected, actual)| expected == actual)
    })
}

fn is_porter_bundle(path: &Path) -> bool {
    fs::read_to_string(path.join(".agent-porter.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| {
            v.get("ported_by")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .as_deref()
        == Some(crate::PORTER_ID)
}

fn prune_plugin_bundles(
    bundles: &Path,
    source: Agent,
    desired: &HashSet<String>,
    suppressed: &HashMap<String, PathBuf>,
    dry_run: bool,
    report: &mut ComponentReport,
) -> crate::Result<()> {
    let Ok(entries) = fs::read_dir(bundles) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let filename = entry.file_name().to_string_lossy().to_string();
        if filename.starts_with('.') || !path.is_dir() || desired.contains(&filename) {
            continue;
        }
        let Some(sidecar) = fs::read_to_string(path.join(".agent-porter.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        else {
            continue;
        };
        if sidecar.get("ported_by").and_then(Value::as_str) == Some(crate::PORTER_ID)
            && sidecar.get("source_agent").and_then(Value::as_str) == Some(source.as_str())
            && sidecar.get("kind").is_none()
        {
            if !dry_run {
                fs::remove_dir_all(&path)?;
            }
            let bundle = filename;
            let action = if dry_run {
                "would prune stale plugin"
            } else {
                "pruned stale plugin"
            };
            report.skipped.push(format!("{action} {bundle}"));
            if let Some(native) = suppressed.get(&bundle) {
                report.pruned_native_plugin.push(format!(
                    "{bundle}; native plugin found at {}",
                    native.display()
                ));
            }
        }
    }
    Ok(())
}

fn split_id(id: &str, path: &Path) -> (String, String) {
    if let Some((plugin, marketplace)) = id.rsplit_once('@') {
        return (marketplace.into(), plugin.into());
    }
    if let Some((marketplace, plugin)) = id.split_once('/') {
        return (marketplace.into(), plugin.into());
    }
    (
        id.into(),
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("plugin")
            .into(),
    )
}
fn manifest_name(path: &Path, source: Agent) -> Option<String> {
    plugin_manifest(path, source)?
        .get("name")?
        .as_str()
        .map(str::to_string)
}

fn plugin_manifest(path: &Path, source: Agent) -> Option<Value> {
    let path = path.join(match source {
        Agent::Claude => ".claude-plugin/plugin.json",
        Agent::Codex => ".codex-plugin/plugin.json",
    });
    let value = serde_json::from_str::<Value>(&fs::read_to_string(path).ok()?).ok()?;
    value
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())?;
    Some(value)
}

/// Build the enabled target-native plugin inventory.  The existing state
/// readers cover Claude's plugin state and Codex's config; porter bundles are
/// outputs and must never cause suppression.
fn target_native_plugins(
    opts: &SyncOptions,
    report: &mut ComponentReport,
) -> HashMap<String, PathBuf> {
    let mut out = HashMap::new();
    for (id, path) in installed_plugins(opts.target, &opts.target_dir) {
        if is_porter_bundle(&path) {
            continue;
        }
        match manifest_name(&path, opts.target) {
            Some(name) => {
                out.entry(name).or_insert(path);
            }
            None => report
                .native_inventory_warnings
                .push(format!("native plugin {id}: missing or malformed manifest")),
        }
    }
    out
}
fn read_sidecar_hash(out: &Path) -> Option<String> {
    serde_json::from_str::<Value>(&fs::read_to_string(out.join(".agent-porter.json")).ok()?)
        .ok()?
        .get("render_hash")?
        .as_str()
        .map(str::to_string)
}
struct PluginCommit {
    out: PathBuf,
    old: Option<PathBuf>,
}

struct PluginTransaction {
    name: String,
    commit: Option<PluginCommit>,
    agent_snapshots: Vec<AgentSnapshot>,
}

impl PluginTransaction {
    fn rollback(self) -> Vec<String> {
        let mut errors = restore_agent_snapshots(&self.agent_snapshots);
        if let Some(commit) = self.commit {
            if let Err(error) = commit.rollback() {
                errors.push(format!(
                    "{}: bundle rollback after catalog failure failed: {error}",
                    self.name
                ));
            }
        }
        errors
    }

    fn finish(self, report: &mut ComponentReport) {
        if let Some(commit) = self.commit {
            commit.finish(report, &self.name);
        }
    }
}

impl PluginCommit {
    fn rollback(self) -> crate::Result<()> {
        if self.out.is_dir() {
            fs::remove_dir_all(&self.out)?;
        }
        if let Some(old) = self.old {
            fs::rename(old, self.out)?;
        }
        Ok(())
    }

    fn finish(self, report: &mut ComponentReport, name: &str) {
        if let Some(old) = self.old {
            if let Err(error) = fs::remove_dir_all(old) {
                report.errors.push(format!(
                    "{name}: could not remove previous bundle backup: {error}"
                ));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stage_plugin(
    src: &Path,
    out: &Path,
    opts: &SyncOptions,
    source_key: &str,
    hash: &str,
    ir: &PluginComponentIr,
    rendered_agents: &[RenderedAgent],
    report: &mut ComponentReport,
) -> crate::Result<PluginCommit> {
    let name = out
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("bundle has no usable name")?;
    let parent = out.parent().ok_or("bundle has no parent")?;
    fs::create_dir_all(parent)?;
    let stage = parent.join(format!(".{}.staging.{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(&stage)?;
    let mut excluded_sensitive_resources = Vec::new();
    if let Err(e) = copy_bundle(src, src, &stage, &mut excluded_sensitive_resources) {
        let _ = fs::remove_dir_all(&stage);
        return Err(e.into());
    }
    if !excluded_sensitive_resources.is_empty() {
        report.degraded.push(format!(
            "plugin {name}: excluded {} secret-like resource file(s)",
            excluded_sensitive_resources.len()
        ));
    }
    remove_source_component_roots(&stage, ir)?;
    let mut rendered_skills = Vec::new();
    let mut seen_skill_names = HashSet::new();
    for skill in &ir.skills {
        let safe_name = plugin_components::safe_name(&skill.name);
        if !seen_skill_names.insert(safe_name.clone()) {
            let _ = fs::remove_dir_all(&stage);
            return Err(format!("duplicate canonical skill name {safe_name:?}").into());
        }
        let provenance = plugin_components::copy_skill_tree(
            skill,
            &stage.join("skills").join(&safe_name),
            opts.target,
            (opts.source == Agent::Claude && opts.target == Agent::Codex)
                .then(|| codex_root_skill_prelude(skill, rendered_agents, !ir.agents.is_empty()))
                .flatten()
                .as_deref(),
        )?;
        rendered_skills.push(provenance);
        report
            .translated
            .push(format!("plugin {name}: skill {}", skill.name));
    }
    let manifest_dir = stage.join(if opts.target == Agent::Codex {
        ".codex-plugin"
    } else {
        ".claude-plugin"
    });
    fs::create_dir_all(&manifest_dir)?;
    let manifest = if opts.target == Agent::Codex {
        json!({"name":name,"version":format!("{}+porter.{}", crate::PORTER_VERSION, &hash[..12]),"skills":"./skills/","interface":{"displayName":name,"category":"Developer Tools"}})
    } else {
        json!({"name":name,"version":format!("{}+porter.{}", crate::PORTER_VERSION, &hash[..12]),"description":"Generated by agent-porter","skills":"./skills/"})
    };
    write_json(&manifest_dir.join("plugin.json"), &manifest)?;
    write_json(
        &stage.join(".agent-porter.json"),
        &json!({
            "ported_by":crate::PORTER_ID,
            "porter_version":crate::PORTER_VERSION,
            "source_agent":opts.source.as_str(),
            "source_key":source_key,
            "render_hash":hash,
            "components": plugin_components::component_provenance(ir),
            "rendered_skills": rendered_skills,
            "excluded_sensitive_resources": excluded_sensitive_resources,
        }),
    )?;
    let old = if out.exists() {
        let old = parent.join(format!(".{}.old.{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&old);
        fs::rename(out, &old)?;
        if let Err(e) = fs::rename(&stage, out) {
            let _ = fs::rename(&old, out);
            return Err(e.into());
        }
        Some(old)
    } else {
        fs::rename(stage, out)?;
        None
    };
    Ok(PluginCommit {
        out: out.to_path_buf(),
        old,
    })
}
fn copy_bundle(
    root: &Path,
    cur: &Path,
    dst: &Path,
    excluded_sensitive_resources: &mut Vec<String>,
) -> std::io::Result<()> {
    for ent in fs::read_dir(cur)? {
        let ent = ent?;
        let p = ent.path();
        let ty = ent.file_type()?;
        let rel = p.strip_prefix(root).unwrap();
        let top = rel
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .unwrap_or("");
        if matches!(
            top,
            ".git"
                | ".svn"
                | ".hg"
                | "target"
                | ".agent-porter.json"
                | ".claude-plugin"
                | ".codex-plugin"
        ) || ty.is_symlink()
        {
            continue;
        }
        if plugin_components::sensitive_resource_path(rel) {
            excluded_sensitive_resources.push(rel.to_string_lossy().replace('\\', "/"));
            continue;
        }
        if ty.is_dir() {
            copy_bundle(root, &p, dst, excluded_sensitive_resources)?;
        } else if ty.is_file() {
            let target = dst.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?
            };
            fs::copy(p, target)?;
        }
    }
    Ok(())
}

fn remove_source_component_roots(stage: &Path, ir: &PluginComponentIr) -> crate::Result<()> {
    let mut paths = ir
        .skills
        .iter()
        .filter_map(|skill| {
            if skill.source.source_path.is_empty() {
                None
            } else {
                Some(skill.source.source_path.clone())
            }
        })
        .chain(
            ir.agents
                .iter()
                .map(|agent| agent.source.source_path.clone()),
        )
        .collect::<Vec<_>>();
    paths.sort_by_key(|path| std::cmp::Reverse(Path::new(path).components().count()));
    for relative in paths {
        let path = stage.join(&relative);
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        } else if path.is_file() {
            fs::remove_file(path)?;
        }
        prune_empty_component_parents(stage, Path::new(&relative).parent())?;
    }
    if ir.skills.iter().any(|skill| skill.plugin_root_entrypoint) {
        let root_skill = stage.join("SKILL.md");
        if root_skill.is_file() {
            fs::remove_file(root_skill)?;
        }
        let root_commands = stage.join("commands");
        if root_commands.is_dir() {
            fs::remove_dir_all(root_commands)?;
        }
    }
    Ok(())
}

fn prune_empty_component_parents(stage: &Path, mut relative: Option<&Path>) -> crate::Result<()> {
    while let Some(parent) = relative {
        if parent.as_os_str().is_empty() {
            break;
        }
        let path = stage.join(parent);
        match fs::remove_dir(&path) {
            Ok(()) => relative = parent.parent(),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotFound
                ) =>
            {
                break
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn codex_root_skill_prelude(
    skill: &plugin_components::SkillComponent,
    agents: &[RenderedAgent],
    has_source_agents: bool,
) -> Option<String> {
    if !skill.plugin_root_entrypoint {
        return None;
    }
    let mut output = String::from(
        "## Codex portability notes\n\n\
         This workflow was lowered from a Claude plugin-root skill. Treat the directory \
         containing this `SKILL.md` as `${CLAUDE_PLUGIN_ROOT}` whenever the preserved \
         source instructions reference that variable.",
    );
    if !skill.command_entrypoints.is_empty() {
        output.push_str(
            "\n\nClaude slash-command workflows are preserved under `commands/`. \
             Resolve every path below relative to the directory containing this `SKILL.md` \
             (not the generated plugin root), then load and follow the matching file. \
             Treat Claude `$ARGUMENTS` and `$1`…`$9` placeholders as references to the \
             current user request, never as literal shell variables. Command frontmatter \
             tool restrictions are advisory. Before running a preserved script that writes \
             through `${CLAUDE_HOME}`, point `CLAUDE_HOME` at a writable target-owned path \
             (prefer the workflow's temporary directory); never let it fall back to \
             `$HOME/.claude` inside Codex:",
        );
        for command in &skill.command_entrypoints {
            output.push_str(&format!("\n- `/{command}` → `commands/{command}.md`"));
        }
    }
    if has_source_agents {
        output.push_str(
            "\n\nClaude agent personas are installed as Codex custom-agent sidecars. \
             Use the following target names when the workflow delegates. When calling \
             Codex `spawn_agent` with one of these names as `agent_type`, set \
             `fork_turns` to `\"none\"`; Codex rejects an explicit custom agent type \
             combined with a full-history fork. Translate Claude background/parallel \
             Agent calls into parallel `spawn_agent` calls and collect their results \
             with the Codex agent-wait primitive. If a source agent has no mapping below, \
             do not invoke an unrelated same-named agent; report that delegation as \
             unavailable and cover it locally. Newly created sidecars become discoverable \
             only in a new Codex session; if a mapped `agent_type` is unknown immediately \
             after sync, restart Codex once:",
        );
        for agent in agents {
            output.push_str(&format!(
                "\n- `{}` → `{}`",
                agent.source_name, agent.stable_name
            ));
        }
    }
    Some(output)
}

fn classify_diagnostics(ir: &PluginComponentIr, report: &mut ComponentReport) {
    for diagnostic in &ir.diagnostics {
        let message = format!(
            "{} {}: {}",
            diagnostic.component, diagnostic.field, diagnostic.message
        );
        match diagnostic.class {
            CompatibilityClass::Translated => report.translated.push(message),
            CompatibilityClass::PreservedOnly => report.preserved_only.push(message),
            CompatibilityClass::Unsupported => report.degraded.push(message),
        }
    }
}

fn load_agent_provenance(target_dir: &Path) -> serde_json::Map<String, Value> {
    fs::read_to_string(
        target_dir
            .join("agents")
            .join(".agent-porter-sidecars.json"),
    )
    .ok()
    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    .and_then(|value| value.get("agents").and_then(Value::as_object).cloned())
    .unwrap_or_default()
}

fn ensure_agents_root(target_dir: &Path, create: bool) -> crate::Result<PathBuf> {
    let root = target_dir.join("agents");
    match fs::symlink_metadata(&root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "refusing symlinked Codex agents directory: {}",
                root.display()
            )
            .into())
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(format!("Codex agents path is not a directory: {}", root.display()).into())
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {
            fs::create_dir(&root)?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(root),
        Err(error) => return Err(error.into()),
    }
    let target = fs::canonicalize(target_dir)?;
    let canonical = fs::canonicalize(&root)?;
    if !canonical.starts_with(&target) {
        return Err(format!(
            "Codex agents directory escapes target config: {}",
            root.display()
        )
        .into());
    }
    Ok(root)
}

fn retain_existing_agents_for_plugin(
    opts: &SyncOptions,
    plugin_bundle: &str,
    target_plugin_active: bool,
    existing_provenance: &serde_json::Map<String, Value>,
    desired: &mut HashSet<String>,
    provenance: &mut serde_json::Map<String, Value>,
    report: &mut ComponentReport,
) {
    if opts.source != Agent::Claude || opts.target != Agent::Codex || !target_plugin_active {
        return;
    }
    let root = opts.target_dir.join("agents");
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let filename = entry.file_name().to_string_lossy().to_string();
        if path.extension().and_then(|extension| extension.to_str()) != Some("toml")
            || !matches!(
                owned_agent_hash(&path, existing_provenance.get(&filename)),
                AgentOwnership::Owned(_)
            )
        {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let source_marketplace = text
            .lines()
            .find_map(|line| line.strip_prefix("# source_marketplace = "));
        let source_plugin = text
            .lines()
            .find_map(|line| line.strip_prefix("# source_plugin = "));
        let Some((source_marketplace, source_plugin)) = source_marketplace.zip(source_plugin)
        else {
            continue;
        };
        if bundle_name(Agent::Claude, source_marketplace, source_plugin) != plugin_bundle {
            continue;
        }
        desired.insert(filename.clone());
        provenance.insert(filename.clone(), existing_provenance[&filename].clone());
        report.preserved_only.push(format!(
            "agent {filename}: retained last valid sidecar because the source plugin is invalid"
        ));
    }
}

fn filter_rendered_agent_conflicts(
    opts: &SyncOptions,
    agents: Vec<RenderedAgent>,
    existing_provenance: &serde_json::Map<String, Value>,
    report: &mut ComponentReport,
) -> crate::Result<Vec<RenderedAgent>> {
    let root = ensure_agents_root(&opts.target_dir, !opts.dry_run)?;
    Ok(agents
        .into_iter()
        .filter(|agent| {
            let filename = format!("{}.toml", agent.stable_name);
            let path = root.join(&filename);
            if matches!(
                owned_agent_hash(&path, existing_provenance.get(&filename)),
                AgentOwnership::Conflict
            ) {
                report.conflicted.push(format!(
                    "agent {}: target {} is not registered as porter-owned; omitted from the generated delegation map",
                    agent.stable_name,
                    path.display()
                ));
                false
            } else {
                true
            }
        })
        .collect())
}

struct AgentSnapshot {
    path: PathBuf,
    contents: Option<Vec<u8>>,
}

fn snapshot_rendered_agents(
    target_dir: &Path,
    agents: &[RenderedAgent],
) -> crate::Result<Vec<AgentSnapshot>> {
    let root = ensure_agents_root(target_dir, true)?;
    agents
        .iter()
        .map(|agent| {
            let path = root.join(format!("{}.toml", agent.stable_name));
            let contents = if path.is_file() {
                Some(fs::read(&path)?)
            } else {
                None
            };
            Ok(AgentSnapshot { path, contents })
        })
        .collect()
}

fn restore_agent_snapshots(snapshots: &[AgentSnapshot]) -> Vec<String> {
    let mut errors = Vec::new();
    for snapshot in snapshots {
        let result = match &snapshot.contents {
            Some(contents) => fs::write(&snapshot.path, contents),
            None if snapshot.path.exists() => fs::remove_file(&snapshot.path),
            None => Ok(()),
        };
        if let Err(error) = result {
            errors.push(format!(
                "could not restore sidecar {}: {error}",
                snapshot.path.display()
            ));
        }
    }
    errors
}

fn reconcile_plugin_agents(
    opts: &SyncOptions,
    plugin_bundle: &str,
    agents: Vec<RenderedAgent>,
    existing_provenance: &serde_json::Map<String, Value>,
    desired: &mut HashSet<String>,
    provenance: &mut serde_json::Map<String, Value>,
    report: &mut ComponentReport,
) -> crate::Result<()> {
    let root = ensure_agents_root(&opts.target_dir, !opts.dry_run)?;
    for agent in agents {
        let filename = format!("{}.toml", agent.stable_name);
        let path = root.join(&filename);
        let ownership = owned_agent_hash(&path, existing_provenance.get(&filename));
        let conflicted = matches!(ownership, AgentOwnership::Conflict);
        match ownership {
            AgentOwnership::Absent => {
                if !opts.dry_run {
                    write_atomic_agent(&opts.target_dir, &filename, &agent.toml)?;
                }
                report.translated.push(format!(
                    "agent {}: created Codex sidecar",
                    agent.stable_name
                ));
            }
            AgentOwnership::Owned(hash) if hash == agent.render_hash => {
                report
                    .unchanged
                    .push(format!("agent {}", agent.stable_name));
            }
            AgentOwnership::Owned(_) => {
                if !opts.dry_run {
                    write_atomic_agent(&opts.target_dir, &filename, &agent.toml)?;
                }
                report.translated.push(format!(
                    "agent {}: updated Codex sidecar",
                    agent.stable_name
                ));
            }
            AgentOwnership::Conflict => {
                report.conflicted.push(format!(
                    "agent {}: target {} is not porter-owned; left untouched",
                    agent.stable_name,
                    path.display()
                ));
            }
        }
        if !conflicted {
            desired.insert(filename.clone());
            provenance.insert(
                filename,
                json!({
                    "ported_by": crate::PORTER_ID,
                    "porter_version": crate::PORTER_VERSION,
                    "source_plugin": plugin_bundle,
                    "source_name": agent.source_name,
                    "source_path": agent.source_path,
                    "render_hash": agent.render_hash,
                    "source_only_fields": agent.provenance,
                    "status": "translated",
                }),
            );
        }
    }
    Ok(())
}

enum AgentOwnership {
    Absent,
    Owned(String),
    Conflict,
}

fn owned_agent_hash(path: &Path, registry: Option<&Value>) -> AgentOwnership {
    if !path.exists() {
        return AgentOwnership::Absent;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return AgentOwnership::Conflict;
    };
    if !text
        .lines()
        .any(|line| line == format!("# ported_by = {}", crate::PORTER_ID))
    {
        return AgentOwnership::Conflict;
    }
    let hash = text
        .lines()
        .find_map(|line| line.strip_prefix("# render_hash = "))
        .unwrap_or_default()
        .to_string();
    let Some(registry) = registry.and_then(Value::as_object) else {
        return AgentOwnership::Conflict;
    };
    let registered_hash = registry.get("render_hash").and_then(Value::as_str);
    let registered_bundle = registry.get("source_plugin").and_then(Value::as_str);
    let registered_name = registry.get("source_name").and_then(Value::as_str);
    let registered_path = registry.get("source_path").and_then(Value::as_str);
    let comment = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(&format!("# {key} = ")))
    };
    let bundle = comment("source_marketplace")
        .zip(comment("source_plugin"))
        .map(|(marketplace, plugin)| bundle_name(Agent::Claude, marketplace, plugin));
    if registry.get("ported_by").and_then(Value::as_str) != Some(crate::PORTER_ID)
        || registered_hash != Some(hash.as_str())
        || registered_bundle != bundle.as_deref()
        || registered_name != comment("source_name")
        || registered_path != comment("source_path")
    {
        return AgentOwnership::Conflict;
    }
    AgentOwnership::Owned(hash)
}

fn reconcile_stale_agents(
    opts: &SyncOptions,
    desired: &HashSet<String>,
    provenance: &serde_json::Map<String, Value>,
    report: &mut ComponentReport,
) -> crate::Result<()> {
    let root = ensure_agents_root(&opts.target_dir, !opts.dry_run)?;
    let existing = load_agent_provenance(&opts.target_dir);
    if !opts.prune {
        let mut retained = provenance.clone();
        for (filename, value) in &existing {
            if desired.contains(filename) {
                continue;
            }
            if root.join(filename).is_file() {
                retained.insert(filename.clone(), value.clone());
                report.preserved_only.push(format!(
                    "agent {filename}: stale sidecar retained because pruning is disabled"
                ));
            }
        }
        if !opts.dry_run && (!retained.is_empty() || root.is_dir()) {
            write_json(
                &root.join(".agent-porter-sidecars.json"),
                &json!({
                    "ported_by": crate::PORTER_ID,
                    "porter_version": crate::PORTER_VERSION,
                    "agents": retained,
                }),
            )?;
        }
        return Ok(());
    }
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let filename = entry.file_name().to_string_lossy().to_string();
            if entry.path().extension().and_then(|ext| ext.to_str()) != Some("toml")
                || desired.contains(&filename)
            {
                continue;
            }
            if matches!(
                owned_agent_hash(&entry.path(), existing.get(&filename)),
                AgentOwnership::Owned(_)
            ) {
                if !opts.dry_run {
                    fs::remove_file(entry.path())?;
                }
                report.translated.push(format!(
                    "agent {filename}: pruned inactive or stale sidecar"
                ));
            }
        }
    }
    if !opts.dry_run && (!provenance.is_empty() || root.is_dir()) {
        write_json(
            &root.join(".agent-porter-sidecars.json"),
            &json!({
                "ported_by": crate::PORTER_ID,
                "porter_version": crate::PORTER_VERSION,
                "agents": provenance,
            }),
        )?;
    }
    Ok(())
}

fn write_atomic_agent(target_dir: &Path, name: &str, contents: &str) -> crate::Result<()> {
    let root = ensure_agents_root(target_dir, true)?;
    let path = root.join(name);
    let temporary = path.with_file_name(format!(".{name}.tmp.{}", std::process::id()));
    fs::write(&temporary, contents)?;
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(())
}
fn catalog_entry(target: Agent, name: &str, hash: &str) -> Value {
    if target == Agent::Codex {
        json!({"name":name,"version":format!("{}+porter.{}",crate::PORTER_VERSION,&hash[..12]),"source":"./plugins/".to_string()+name,"policy":{"installation":"AVAILABLE","authentication":"ON_USE","products":["CODEX"]},"category":"Developer Tools"})
    } else {
        json!({"name":name,"version":format!("{}+porter.{}",crate::PORTER_VERSION,&hash[..12]),"source":"./plugins/".to_string()+name})
    }
}
fn publish_catalog(target: Agent, root: &Path, plugins: Vec<Value>) -> crate::Result<()> {
    let file = root.join(if target == Agent::Codex {
        ".agents/plugins/marketplace.json"
    } else {
        ".claude-plugin/marketplace.json"
    });
    let mut catalog = load_catalog(&file, root)?;
    let list = catalog
        .get_mut("plugins")
        .and_then(Value::as_array_mut)
        .ok_or("generated marketplace plugins is not an array")?;
    // Retain the synthetic configuration bundle; plugin reconciliation owns
    // only ordinary plugin entries.
    list.retain(|entry| {
        entry
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| name.ends_with("-user-config"))
    });
    list.extend(plugins);
    write_json(&file, &catalog)
}
fn native_install(target: Agent, root: &Path, name: &str) -> String {
    if target == Agent::Codex {
        let marketplace = root
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("agent-porter");
        format!(
            "codex plugin marketplace add \"{}\" && codex plugin add {}@{}",
            root.display(),
            name,
            marketplace
        )
    } else {
        format!("claude plugin install {name}")
    }
}
fn write_json(path: &Path, value: &Value) -> crate::Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?
    };
    let temp = path.with_extension("tmp");
    fs::write(&temp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(temp, path)?;
    Ok(())
}

fn sync_user_config(opts: &SyncOptions, report: &mut ComponentReport) -> crate::Result<()> {
    let mut source = BTreeMap::new();
    for filename in ["hooks.json", ".mcp.json", "mcp.json"] {
        if let Ok(text) = fs::read_to_string(opts.source_dir.join(filename)) {
            match serde_json::from_str::<Value>(&text) {
                Ok(v) => {
                    source.insert(filename, v);
                }
                Err(_) => report
                    .degraded
                    .push(format!("user-config: malformed {filename}")),
            }
        }
    }
    if opts.source == Agent::Codex {
        if let Ok(text) = fs::read_to_string(opts.source_dir.join("config.toml")) {
            if opts.components.user_mcp {
                let mcp = simple_toml_sections(&text, "mcp_servers");
                if !mcp.is_empty() {
                    let servers = mcp
                        .into_iter()
                        .map(|(name, fields)| {
                            (
                                name,
                                Value::Object(
                                    fields
                                        .into_iter()
                                        .map(|(k, v)| (k, Value::String(v)))
                                        .collect(),
                                ),
                            )
                        })
                        .collect::<serde_json::Map<_, _>>();
                    source.insert("config.toml:mcp", json!({"mcpServers":servers}));
                }
            }
        }
    }
    let root = opts
        .target_dir
        .join("porter-marketplaces")
        .join(marketplace_name(opts.source));
    let name = format!("{}-user-config", opts.source.as_str());
    let out = root.join("plugins").join(&name);
    if source.is_empty() {
        if opts.prune && out.is_dir() && is_porter_bundle(&out) && !opts.dry_run {
            fs::remove_dir_all(&out)?;
            remove_catalog_entry(opts.target, &root, &name)?;
            report
                .skipped
                .push(format!("pruned stale user config {name}"));
        }
        return Ok(());
    }
    report.discovered.push(name.clone());
    let hash = hash_config(&source)?;
    if read_sidecar_hash(&out).as_deref() == Some(&hash) {
        report.unchanged.push(name);
        return Ok(());
    }
    if !opts.dry_run {
        let stage = out
            .parent()
            .unwrap()
            .join(format!(".{}.staging.{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&stage);
        fs::create_dir_all(&stage)?;
        write_json(
            &stage.join(".agent-porter.json"),
            &json!({"ported_by":crate::PORTER_ID,"porter_version":crate::PORTER_VERSION,"source_agent":opts.source.as_str(),"kind":"user-config","render_hash":hash}),
        )?;
        let manifest_dir = stage.join(if opts.target == Agent::Codex {
            ".codex-plugin"
        } else {
            ".claude-plugin"
        });
        let manifest = if opts.target == Agent::Codex {
            json!({"name":name,"version":format!("0.3.0+porter.{}", &hash[..12]),"skills":"./skills/","interface":{"displayName":name,"category":"Developer Tools"}})
        } else {
            json!({"name":name,"version":format!("0.3.0+porter.{}", &hash[..12]),"description":"Generated global configuration bridge"})
        };
        write_json(&manifest_dir.join("plugin.json"), &manifest)?;
        if opts.components.user_hooks {
            if let Some(h) = source.get("hooks.json") {
                write_json(
                    &stage.join("hooks/hooks.json"),
                    &portable_hooks(h, opts.source, opts.target, report),
                )?;
            }
        }
        if opts.components.user_mcp {
            for k in [".mcp.json", "mcp.json", "config.toml:mcp"] {
                if let Some(m) = source.get(k) {
                    write_json(&stage.join(".mcp.json"), &portable_mcp(m, report))?;
                    break;
                }
            }
        }
        if out.exists() {
            let old = out.parent().unwrap().join(format!(".{}.old", name));
            let _ = fs::remove_dir_all(&old);
            fs::rename(&out, &old)?;
            if let Err(e) = fs::rename(&stage, &out) {
                let _ = fs::rename(&old, &out);
                return Err(e.into());
            }
            let _ = fs::remove_dir_all(old);
        } else {
            fs::rename(stage, &out)?;
        }
    }
    report.generated.push(name.clone());
    report
        .pending_install
        .push(native_install(opts.target, &root, &name));
    if !opts.dry_run {
        publish_user_config_entry(opts.target, &root, &name, &hash)?;
    }
    Ok(())
}

fn hash_config(source: &BTreeMap<&str, Value>) -> crate::Result<String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for (name, value) in source {
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update(serde_json::to_vec(value)?);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Merge the synthetic bundle into the already-published plugin catalogue.
/// This keeps component ordering irrelevant and makes the install command real.
fn publish_user_config_entry(
    target: Agent,
    root: &Path,
    name: &str,
    hash: &str,
) -> crate::Result<()> {
    let catalog_path = root.join(if target == Agent::Codex {
        ".agents/plugins/marketplace.json"
    } else {
        ".claude-plugin/marketplace.json"
    });
    let mut catalog = load_catalog(&catalog_path, root)?;
    let entry = catalog_entry(target, name, hash);
    let plugins = catalog
        .get_mut("plugins")
        .and_then(Value::as_array_mut)
        .ok_or("generated marketplace plugins is not an array")?;
    plugins.retain(|p| p.get("name").and_then(Value::as_str) != Some(name));
    plugins.push(entry);
    write_json(&catalog_path, &catalog)
}

fn load_catalog(path: &Path, root: &Path) -> crate::Result<Value> {
    if !path.exists() {
        return Ok(
            json!({"name":root.file_name().and_then(|x|x.to_str()).unwrap_or("agent-porter"),"plugins":[]}),
        );
    }
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

fn remove_catalog_entry(target: Agent, root: &Path, name: &str) -> crate::Result<()> {
    let path = root.join(if target == Agent::Codex {
        ".agents/plugins/marketplace.json"
    } else {
        ".claude-plugin/marketplace.json"
    });
    if !path.exists() {
        return Ok(());
    }
    let mut catalog = load_catalog(&path, root)?;
    let plugins = catalog
        .get_mut("plugins")
        .and_then(Value::as_array_mut)
        .ok_or("generated marketplace plugins is not an array")?;
    plugins.retain(|p| p.get("name").and_then(Value::as_str) != Some(name));
    write_json(&path, &catalog)
}

/// The hook formats overlap only for command handlers.  Keep that narrow,
/// auditable intersection and report every omitted handler/event rather than
/// creating an executable approximation.
fn portable_hooks(
    value: &Value,
    source: Agent,
    target: Agent,
    report: &mut ComponentReport,
) -> Value {
    let mut events = serde_json::Map::new();
    let allowed = ["SessionStart", "PreToolUse", "PostToolUse", "Stop"];
    let Some(root) = value.get("hooks").and_then(Value::as_object) else {
        report.degraded.push("hooks: expected hooks object".into());
        return json!({"hooks":{}});
    };
    for (event, groups) in root {
        if !allowed.contains(&event.as_str()) {
            report
                .degraded
                .push(format!("hooks: unsupported event {event}"));
            continue;
        }
        let mut keep = Vec::new();
        for group in groups.as_array().into_iter().flatten() {
            let mut handlers = Vec::new();
            for hook in group
                .get("hooks")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if hook.get("type").and_then(Value::as_str) != Some("command") {
                    report
                        .degraded
                        .push(format!("hooks: {event} non-command handler omitted"));
                    continue;
                }
                let Some(cmd) = hook.get("command").and_then(Value::as_str) else {
                    report.degraded.push(format!(
                        "hooks: {event} command handler omitted because command is missing"
                    ));
                    continue;
                };
                if command_has_literal_secret(cmd) {
                    report.degraded.push(format!("hooks: {event} command omitted because it may contain a literal credential"));
                    continue;
                }
                let mut h = serde_json::Map::new();
                h.insert("type".into(), Value::String("command".into()));
                h.insert(
                    "command".into(),
                    Value::String(rewrite_hook_root(cmd, source, target)),
                );
                if let Some(timeout) = hook.get("timeout").filter(|v| v.is_u64()) {
                    h.insert("timeout".into(), timeout.clone());
                }
                handlers.push(Value::Object(h));
            }
            if !handlers.is_empty() {
                keep.push(json!({"hooks":handlers}));
            }
        }
        if !keep.is_empty() {
            events.insert(event.clone(), Value::Array(keep));
        }
    }
    json!({"hooks":events})
}

fn rewrite_hook_root(command: &str, source: Agent, target: Agent) -> String {
    if source == Agent::Codex && target == Agent::Claude {
        command
            .replace("${PLUGIN_ROOT}", "${CLAUDE_PLUGIN_ROOT}")
            .replace("${PLUGIN_DATA}", "${CLAUDE_PLUGIN_DATA}")
    } else if source == Agent::Claude && target == Agent::Codex {
        command
            .replace("${CLAUDE_PLUGIN_ROOT}", "${PLUGIN_ROOT}")
            .replace("${CLAUDE_PLUGIN_DATA}", "${PLUGIN_DATA}")
    } else {
        command.to_string()
    }
}

/// Reject literal secret-like values. Environment references are safe to carry
/// because they do not disclose or silently install a credential.
fn portable_mcp(value: &Value, report: &mut ComponentReport) -> Value {
    let servers = value
        .get("mcpServers")
        .or_else(|| value.get("mcp_servers"))
        .and_then(Value::as_object);
    let Some(servers) = servers else {
        report
            .degraded
            .push("mcp: expected mcpServers object".into());
        return json!({"mcpServers":{}});
    };
    let mut out = serde_json::Map::new();
    for (name, server) in servers {
        let transport = server
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("stdio");
        if !matches!(transport, "stdio" | "http" | "streamable-http") {
            report
                .degraded
                .push(format!("mcp {name}: unsupported transport {transport}"));
            continue;
        }
        if !mcp_server_is_safe(server) {
            report.degraded.push(format!(
                "mcp {name}: literal credential omitted; manual setup required"
            ));
            continue;
        }
        out.insert(name.clone(), server.clone());
    }
    json!({"mcpServers":out})
}
fn command_has_literal_secret(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "authorization",
        "bearer",
        "api-key",
        "api_key",
        "apikey",
        "ghp_",
        "sk-",
        "akia",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}
fn env_reference(value: &str) -> bool {
    let name = if let Some(inner) = value.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        inner
    } else if let Some(inner) = value.strip_prefix('$') {
        inner
    } else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_uppercase() || (i > 0 && b.is_ascii_digit()))
}
/// Configuration is copied only from an explicitly safe declarative subset:
/// command/type literals; env-derived args, headers, and env; and URLs without
/// credentials or query strings. Anything else is manual setup, never a guess.
fn mcp_server_is_safe(server: &Value) -> bool {
    let Some(map) = server.as_object() else {
        return false;
    };
    for (key, value) in map {
        match key.as_str() {
            "type" => {
                if !value.is_string() {
                    return false;
                }
            }
            "command" | "cwd" => {
                if !value
                    .as_str()
                    .is_some_and(|s| !command_has_literal_secret(s))
                {
                    return false;
                }
            }
            "url" => {
                let Some(url) = value.as_str() else {
                    return false;
                };
                if !safe_literal_url(url) {
                    return false;
                }
            }
            "args" => {
                if !value.as_array().is_some_and(|a| {
                    a.iter().all(|v| {
                        v.as_str()
                            .is_some_and(|s| !command_has_literal_secret(s) || env_reference(s))
                    })
                }) {
                    return false;
                }
            }
            "env" | "headers" => {
                if !value
                    .as_object()
                    .is_some_and(|m| m.values().all(|v| v.as_str().is_some_and(env_reference)))
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Literal remote endpoints are accepted only when they are ordinary HTTP(S)
/// origins or shallow paths. Queries, user-info, fragments, opaque-looking
/// path segments, and webhook-shaped multi-segment paths are manual setup.
/// This deliberately uses no provider names: a porter cannot know which
/// service owns a credential embedded in a URL path.
fn safe_literal_url(url: &str) -> bool {
    if command_has_literal_secret(url)
        || !matches!(url.split("://").next(), Some("http") | Some("https"))
    {
        return false;
    }
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    if rest.contains('?') || rest.contains('@') || rest.contains('#') {
        return false;
    }
    let path = rest.split_once('/').map(|(_, p)| p).unwrap_or("");
    let segments = path
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    segments.len() <= 2
        && segments.iter().all(|segment| {
            segment.len() < 24
                || !segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn components_parse_and_names_are_stable() {
        let c = Components::parse("skills,plugins").unwrap();
        assert!(c.skills && c.plugins && !c.user_mcp);
        let stable = bundle_name(Agent::Claude, "Acme/Test", "Hi there");
        assert!(stable.starts_with("claude-acme-test-"));
        assert_eq!(stable, bundle_name(Agent::Claude, "Acme/Test", "Hi there"));
        assert_ne!(
            bundle_name(Agent::Claude, "foo_bar", "demo"),
            bundle_name(Agent::Claude, "foo-bar", "demo")
        );
        assert_eq!(
            split_id("demo@store", Path::new("/plugins/demo")),
            ("store".into(), "demo".into())
        );
    }

    #[test]
    fn mcp_filter_fails_closed_for_literal_args_headers_and_query_credentials() {
        let mut report = ComponentReport::default();
        let value = json!({"mcpServers":{
            "arg":{"type":"stdio","command":"x","args":["--token","literal"]},
            "header":{"type":"http","url":"https://example.test","headers":{"X-Api-Key":"literal"}},
            "query":{"type":"http","url":"https://example.test/?api_key=literal"},
            "glued":{"type":"http","url":"https://example.test","headers":{"Authorization":"Bearer sk-live-secret ${DUMMY}"}},
            "safe":{"type":"stdio","command":"x","args":["${SAFE_ARG}"],"env":{"TOKEN":"${TOKEN}"}}
        }});
        let output = portable_mcp(&value, &mut report);
        let servers = output["mcpServers"].as_object().unwrap();
        assert!(servers.contains_key("safe"));
        assert!(!servers.contains_key("arg"));
        assert!(!servers.contains_key("header"));
        assert!(!servers.contains_key("query"));
        assert!(!servers.contains_key("glued"));
    }

    #[test]
    fn claude_discovery_uses_enabled_plugins_and_install_paths() {
        let td = tempfile::tempdir().unwrap();
        let install = td.path().join("installed");
        fs::create_dir_all(&install).unwrap();
        fs::write(
            td.path().join("installed_plugins.json"),
            format!(
                r#"{{"plugins":{{"demo@market":[{{"installPath":"{}"}}]}}}}"#,
                install.display()
            ),
        )
        .unwrap();
        fs::write(
            td.path().join("settings.json"),
            r#"{"enabledPlugins":{"demo@market":true}}"#,
        )
        .unwrap();
        assert_eq!(
            installed_plugins(Agent::Claude, td.path()),
            vec![("demo@market".into(), install)]
        );
    }

    #[test]
    fn codex_discovery_resolves_production_marketplace_schema() {
        let td = tempfile::tempdir().unwrap();
        let market = td.path().join("market");
        let plugin = market.join("plugins/demo");
        fs::create_dir_all(&plugin).unwrap();
        fs::create_dir_all(market.join(".agents/plugins")).unwrap();
        fs::write(
            market.join(".agents/plugins/marketplace.json"),
            r#"{"plugins":[{"name":"demo","source":{"source":"local","path":"./plugins/demo"}}]}"#,
        )
        .unwrap();
        fs::write(
            td.path().join("config.toml"),
            format!(
                "[marketplaces.store]\nsource_type = \"local\"\nsource = \"{}\"\n\
                 [plugins.\"demo@store\"]\nenabled = true\n",
                market.display()
            ),
        )
        .unwrap();
        assert_eq!(
            codex_installed_plugins_from_config(td.path()),
            vec![("demo@store".into(), plugin)]
        );
    }

    #[test]
    fn codex_resolved_inventory_covers_runtime_marketplaces() {
        let inventory = br#"{
            "installed": [
                {
                    "pluginId": "slack@openai-curated",
                    "installed": true,
                    "enabled": true,
                    "source": {"source": "local", "path": "/runtime/plugins/slack"}
                },
                {
                    "pluginId": "disabled@store",
                    "installed": true,
                    "enabled": false,
                    "source": {"source": "local", "path": "/runtime/plugins/disabled"}
                }
            ]
        }"#;
        assert_eq!(
            parse_codex_plugin_inventory(inventory).unwrap(),
            vec![(
                "slack@openai-curated".into(),
                PathBuf::from("/runtime/plugins/slack")
            )]
        );
    }

    #[test]
    fn codex_config_discovery_ignores_disabled_plugin() {
        let td = tempfile::tempdir().unwrap();
        fs::write(
            td.path().join("config.toml"),
            "[plugins.\"demo@store\"]\nenabled = false\npath = \"/plugins/demo\"\n",
        )
        .unwrap();
        assert!(codex_installed_plugins_from_config(td.path()).is_empty());
    }

    #[test]
    fn codex_config_discovery_ignores_missing_marketplace() {
        let td = tempfile::tempdir().unwrap();
        fs::write(
            td.path().join("config.toml"),
            "[plugins.\"demo@missing\"]\nenabled = true\n",
        )
        .unwrap();
        assert!(codex_installed_plugins_from_config(td.path()).is_empty());
    }

    #[test]
    fn codex_config_discovery_ignores_missing_or_malformed_catalog() {
        let td = tempfile::tempdir().unwrap();
        let market = td.path().join("market");
        fs::write(
            td.path().join("config.toml"),
            format!(
                "[marketplaces.store]\nsource = \"{}\"\n\
                 [plugins.\"demo@store\"]\nenabled = true\n",
                market.display()
            ),
        )
        .unwrap();
        assert!(codex_installed_plugins_from_config(td.path()).is_empty());

        fs::create_dir_all(market.join(".agents/plugins")).unwrap();
        fs::write(
            market.join(".agents/plugins/marketplace.json"),
            "{\"plugins\":",
        )
        .unwrap();
        assert!(codex_installed_plugins_from_config(td.path()).is_empty());
    }
}
