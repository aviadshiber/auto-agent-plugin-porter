//! End-to-end sync tests over real temp directories.

use agent_porter::agent::Agent;
use agent_porter::components::Components;
use agent_porter::frontmatter;
use agent_porter::sync::{sync, SyncOptions};
use std::fs;
use std::path::{Path, PathBuf};

/// Create a source skill `<config>/skills/<name>/SKILL.md` (+ optional extra
/// files) and return the config dir.
fn make_skill(config: &Path, name: &str, frontmatter: &str, body: &str, extra: &[(&str, &str)]) {
    let dir = config.join("skills").join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        format!("---\n{frontmatter}\n---\n{body}"),
    )
    .unwrap();
    for (rel, content) in extra {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }
}

fn opts(source: Agent, target: Agent, sdir: &Path, tdir: &Path) -> SyncOptions {
    SyncOptions {
        source,
        target,
        source_dir: sdir.to_path_buf(),
        target_dir: tdir.to_path_buf(),
        dry_run: false,
        prune: true,
        components: Components::skills_only(),
        plugin_refresh: true,
        model_mapping_file: None,
        native_skill_roots: Vec::new(),
    }
}

fn read(p: PathBuf) -> String {
    fs::read_to_string(p).unwrap()
}

fn plugin_components_only(
    source: Agent,
    target: Agent,
    source_dir: &Path,
    target_dir: &Path,
) -> SyncOptions {
    let mut options = opts(source, target, source_dir, target_dir);
    options.components = Components {
        skills: false,
        plugins: true,
        user_hooks: false,
        user_mcp: false,
    };
    options
}

fn install_claude_plugin(config: &Path, id: &str, plugin: &Path) {
    fs::create_dir_all(config.join("plugins")).unwrap();
    fs::write(
        config.join("plugins/installed_plugins.json"),
        format!(
            r#"{{"plugins":{{"{id}":[{{"installPath":"{}"}}]}}}}"#,
            plugin.display()
        ),
    )
    .unwrap();
    fs::write(
        config.join("settings.json"),
        format!(r#"{{"enabledPlugins":{{"{id}":true}}}}"#),
    )
    .unwrap();
}

fn mirror_frontmatter(path: &Path) -> serde_yaml::Mapping {
    let text = read(path.join("SKILL.md"));
    let (yaml, _) = frontmatter::split(&text).unwrap();
    frontmatter::parse_mapping(yaml).unwrap()
}

#[test]
fn codex_to_claude_creates_prefixed_mirror_with_marker() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "artifacts",
        "name: artifacts\ndescription: Build dashboards",
        "# Artifacts\n\nBody here.\n",
        &[("references/guide.md", "detailed guide")],
    );

    let report = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(report.created, vec!["codex-artifacts".to_string()]);

    let mirror = dst.path().join("skills/codex-artifacts");
    let skill = read(mirror.join("SKILL.md"));
    assert!(skill.contains("name: codex-artifacts"));
    assert!(skill.contains("ported_by: auto-agent-plugin-porter"));
    assert!(skill.contains("source_agent: codex"));
    assert!(skill.contains("source_name: artifacts"));
    assert!(
        skill.contains("# Artifacts"),
        "body must be copied verbatim"
    );
    // Referenced files are copied too.
    assert_eq!(read(mirror.join("references/guide.md")), "detailed guide");
    // Codex→Claude must NOT emit an openai.yaml.
    assert!(!mirror.join("agents/openai.yaml").exists());
}

#[test]
fn second_run_is_unchanged_then_update_on_source_change() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "foo",
        "name: foo\ndescription: d",
        "body\n",
        &[],
    );

    let r1 = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(r1.created.len(), 1);

    let r2 = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(r2.unchanged, vec!["codex-foo".to_string()]);
    assert!(r2.created.is_empty() && r2.updated.is_empty());

    // Change the source → next run updates.
    fs::write(
        src.path().join("skills/foo/SKILL.md"),
        "---\nname: foo\ndescription: d2\n---\nnew body\n",
    )
    .unwrap();
    let r3 = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(r3.updated, vec!["codex-foo".to_string()]);
    assert!(read(dst.path().join("skills/codex-foo/SKILL.md")).contains("new body"));
}

#[test]
fn loop_safety_skips_source_that_is_itself_a_mirror() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    // A "skill" in Codex that was itself ported there by the other direction.
    make_skill(
        src.path(),
        "claude-bar",
        "name: claude-bar\ndescription: d\nmetadata:\n  ported_by: auto-agent-plugin-porter\n  source_agent: claude\n  source_name: bar\n  source_hash: deadbeef",
        "body\n",
        &[],
    );

    let report = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(
        report.skipped_source_is_mirror,
        vec!["claude-bar".to_string()]
    );
    assert!(report.created.is_empty());
    assert!(
        !dst.path().join("skills/codex-claude-bar").exists(),
        "must not double-port"
    );
}

#[test]
fn non_clobber_leaves_user_authored_target_untouched() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "foo",
        "name: foo\ndescription: d",
        "ported body\n",
        &[],
    );
    // A pre-existing, hand-authored target skill occupying the mirror name.
    make_skill(
        dst.path(),
        "codex-foo",
        "name: codex-foo\ndescription: mine",
        "user body — do not touch\n",
        &[],
    );

    let report = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(
        report.skipped_target_conflict,
        vec!["codex-foo".to_string()]
    );
    assert!(read(dst.path().join("skills/codex-foo/SKILL.md")).contains("do not touch"));
}

#[test]
fn prune_removes_mirror_when_source_deleted() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "foo",
        "name: foo\ndescription: d",
        "body\n",
        &[],
    );
    sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert!(dst.path().join("skills/codex-foo").exists());

    // Delete the source skill, sync again → mirror is pruned.
    fs::remove_dir_all(src.path().join("skills/foo")).unwrap();
    let report = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(report.pruned, vec!["codex-foo".to_string()]);
    assert!(!dst.path().join("skills/codex-foo").exists());
}

#[test]
fn exact_native_skill_match_skips_and_prunes_only_porter_mirror() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let native = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "candlekeep",
        "name: candlekeep\ndescription: source",
        "body\n",
        &[],
    );
    let mut options = opts(Agent::Claude, Agent::Codex, src.path(), dst.path());
    sync(&options).unwrap();
    assert!(dst.path().join("skills/claude-candlekeep").is_dir());

    // The exact canonical name, not the description, establishes native
    // identity. The unrelated native directory remains completely untouched.
    make_skill(
        native.path(),
        "candlekeep",
        "name: candlekeep\ndescription: native",
        "native body\n",
        &[],
    );
    options
        .native_skill_roots
        .push(native.path().join("skills"));
    let report = sync(&options).unwrap();
    assert_eq!(report.skipped_native_skill.len(), 1);
    assert!(report.skipped_native_skill[0].contains("candlekeep"));
    assert_eq!(report.pruned, vec!["claude-candlekeep"]);
    assert_eq!(report.pruned_native_skill.len(), 1);
    assert!(!dst.path().join("skills/claude-candlekeep").exists());
    assert!(native.path().join("skills/candlekeep/SKILL.md").exists());
}

#[test]
fn canonical_native_name_prunes_mirror_when_source_directory_name_differs() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let native = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "source-dir",
        "name: native-name\ndescription: source",
        "body\n",
        &[],
    );
    let mut options = opts(Agent::Claude, Agent::Codex, src.path(), dst.path());
    sync(&options).unwrap();
    let mirror = dst.path().join("skills/claude-source-dir");
    assert!(mirror.is_dir());

    make_skill(
        native.path(),
        "native-name",
        "name: native-name\ndescription: native",
        "native body\n",
        &[],
    );
    options
        .native_skill_roots
        .push(native.path().join("skills"));
    let report = sync(&options).unwrap();

    assert_eq!(report.skipped_native_skill.len(), 1);
    assert_eq!(report.pruned, vec!["claude-source-dir"]);
    assert_eq!(report.pruned_native_skill.len(), 1);
    assert!(!mirror.exists());
}

#[test]
fn malformed_native_skill_does_not_suppress_source() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let native = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "portable",
        "name: portable\ndescription: source",
        "body\n",
        &[],
    );
    let bad = native.path().join("skills/portable");
    fs::create_dir_all(&bad).unwrap();
    fs::write(bad.join("SKILL.md"), "not frontmatter").unwrap();
    let mut options = opts(Agent::Claude, Agent::Codex, src.path(), dst.path());
    options
        .native_skill_roots
        .push(native.path().join("skills"));
    let report = sync(&options).unwrap();
    assert_eq!(report.created, vec!["claude-portable"]);
    assert_eq!(report.skipped_native_skill.len(), 0);
    assert_eq!(report.native_inventory_warnings.len(), 1);
}

#[test]
fn porter_mirror_in_native_root_is_not_native_evidence() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let native = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "portable",
        "name: portable\ndescription: source",
        "body\n",
        &[],
    );
    make_skill(
        native.path(),
        "portable",
        "name: portable\ndescription: mirror\nmetadata:\n  ported_by: auto-agent-plugin-porter\n  source_agent: claude\n  source_name: portable",
        "mirror body\n",
        &[],
    );
    let mut options = opts(Agent::Claude, Agent::Codex, src.path(), dst.path());
    options
        .native_skill_roots
        .push(native.path().join("skills"));

    let report = sync(&options).unwrap();

    assert_eq!(report.created, vec!["claude-portable"]);
    assert!(report.skipped_native_skill.is_empty());
}

#[test]
fn native_name_directory_mismatch_warns_without_suppressing() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let native = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "portable",
        "name: portable\ndescription: source",
        "body\n",
        &[],
    );
    make_skill(
        native.path(),
        "different-dir",
        "name: portable\ndescription: native",
        "native body\n",
        &[],
    );
    let mut options = opts(Agent::Claude, Agent::Codex, src.path(), dst.path());
    options
        .native_skill_roots
        .push(native.path().join("skills"));

    let report = sync(&options).unwrap();

    assert_eq!(report.created, vec!["claude-portable"]);
    assert!(report.skipped_native_skill.is_empty());
    assert_eq!(report.native_inventory_warnings.len(), 1);
    assert!(report.native_inventory_warnings[0].contains("does not match its directory"));
}

#[test]
fn native_skill_roots_use_first_match_deterministically() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "portable",
        "name: portable\ndescription: source",
        "body\n",
        &[],
    );
    make_skill(
        first.path(),
        "portable",
        "name: portable\ndescription: first",
        "first body\n",
        &[],
    );
    make_skill(
        second.path(),
        "portable",
        "name: portable\ndescription: second",
        "second body\n",
        &[],
    );
    let mut options = opts(Agent::Claude, Agent::Codex, src.path(), dst.path());
    options
        .native_skill_roots
        .extend([first.path().join("skills"), second.path().join("skills")]);

    let report = sync(&options).unwrap();

    assert_eq!(report.skipped_native_skill.len(), 1);
    assert!(report.skipped_native_skill[0].contains(&first.path().display().to_string()));
    assert!(!report.skipped_native_skill[0].contains(&second.path().display().to_string()));
}

#[test]
fn invalid_explicit_native_skill_roots_are_reported() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "portable",
        "name: portable\ndescription: source",
        "body\n",
        &[],
    );
    let invalid = tempfile::tempdir().unwrap();
    let not_a_directory = invalid.path().join("root-file");
    fs::write(&not_a_directory, "not a directory").unwrap();
    let mut options = opts(Agent::Claude, Agent::Codex, src.path(), dst.path());
    options
        .native_skill_roots
        .extend([invalid.path().join("missing"), not_a_directory.clone()]);

    let report = sync(&options).unwrap();

    assert_eq!(report.created, vec!["claude-portable"]);
    assert_eq!(report.native_inventory_warnings.len(), 2);
    assert!(report.native_inventory_warnings[0].contains("explicit native skill root"));
    assert!(report.native_inventory_warnings[1].contains("explicit native skill root"));
    assert!(report.native_inventory_warnings[0].contains("missing"));
    assert!(report.native_inventory_warnings[1].contains("root-file"));
}

#[test]
fn exact_native_plugin_match_skips_and_prunes_generated_bundle() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let source_plugin = src.path().join("source-plugin");
    fs::create_dir_all(source_plugin.join(".codex-plugin")).unwrap();
    fs::create_dir_all(source_plugin.join("skills")).unwrap();
    fs::write(
        source_plugin.join(".codex-plugin/plugin.json"),
        r#"{"name":"same-plugin","version":"1.0.0","skills":"./skills/"}"#,
    )
    .unwrap();
    fs::write(
        src.path().join("config.toml"),
        format!(
            "[plugins.source]\npath = \"{}\"\nenabled = true\n",
            source_plugin.display()
        ),
    )
    .unwrap();
    let mut options = opts(Agent::Codex, Agent::Claude, src.path(), dst.path());
    options.components = Components {
        skills: false,
        plugins: true,
        user_hooks: false,
        user_mcp: false,
    };
    let initial = sync(&options).unwrap();
    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-codex/plugins/codex-source-source-plugin");
    assert!(
        bundle.is_dir(),
        "initial component report: {:?}",
        initial.components[0]
    );
    assert!(initial
        .summary(Agent::Codex, Agent::Claude)
        .contains("1 created"));

    let native = dst.path().join("native-plugin");
    fs::create_dir_all(native.join(".claude-plugin")).unwrap();
    fs::write(
        native.join(".claude-plugin/plugin.json"),
        r#"{"name":"same-plugin"}"#,
    )
    .unwrap();
    fs::write(
        dst.path().join("installed_plugins.json"),
        format!(
            r#"{{"plugins":{{"native@local":[{{"installPath":"{}"}}]}}}}"#,
            native.display()
        ),
    )
    .unwrap();
    fs::write(
        dst.path().join("settings.json"),
        r#"{"enabledPlugins":{"native@local":true}}"#,
    )
    .unwrap();
    let report = sync(&options).unwrap();
    let component = &report.components[0];
    assert_eq!(component.skipped_native_plugin.len(), 1);
    assert_eq!(component.pruned_native_plugin.len(), 1);
    assert!(!bundle.exists());
}

#[test]
fn malformed_source_plugin_manifest_preserves_last_valid_bundle_and_catalog() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let source_plugin = src.path().join("source-plugin");
    fs::create_dir_all(source_plugin.join(".codex-plugin")).unwrap();
    fs::create_dir_all(source_plugin.join("skills")).unwrap();
    let manifest = source_plugin.join(".codex-plugin/plugin.json");
    fs::write(
        &manifest,
        r#"{"name":"durable-plugin","version":"1.0.0","skills":"./skills/"}"#,
    )
    .unwrap();
    fs::write(
        src.path().join("config.toml"),
        format!(
            "[plugins.source]\npath = \"{}\"\nenabled = true\n",
            source_plugin.display()
        ),
    )
    .unwrap();
    let mut options = opts(Agent::Codex, Agent::Claude, src.path(), dst.path());
    options.components = Components {
        skills: false,
        plugins: true,
        user_hooks: false,
        user_mcp: false,
    };

    sync(&options).unwrap();
    let marketplace = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-codex");
    let bundle = marketplace.join("plugins/codex-source-source-plugin");
    let catalog = marketplace.join(".claude-plugin/marketplace.json");
    assert!(bundle.is_dir());
    let original_catalog = read(catalog.clone());

    fs::write(&manifest, "{\"name\":").unwrap();
    let report = sync(&options).unwrap();
    let component = &report.components[0];

    assert!(bundle.is_dir());
    assert_eq!(read(catalog), original_catalog);
    assert_eq!(component.degraded.len(), 1);
    assert!(component.degraded[0].contains("malformed source manifest"));
    assert!(component.pruned_native_plugin.is_empty());
}

#[test]
fn malformed_native_plugin_manifest_warns_without_suppressing_source() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let source_plugin = src.path().join("source-plugin");
    fs::create_dir_all(source_plugin.join(".codex-plugin")).unwrap();
    fs::create_dir_all(source_plugin.join("skills")).unwrap();
    fs::write(
        source_plugin.join(".codex-plugin/plugin.json"),
        r#"{"name":"same-plugin","version":"1.0.0","skills":"./skills/"}"#,
    )
    .unwrap();
    fs::write(
        src.path().join("config.toml"),
        format!(
            "[plugins.source]\npath = \"{}\"\nenabled = true\n",
            source_plugin.display()
        ),
    )
    .unwrap();
    let native = dst.path().join("native-plugin");
    fs::create_dir_all(native.join(".claude-plugin")).unwrap();
    fs::write(native.join(".claude-plugin/plugin.json"), "{\"name\":").unwrap();
    let missing = dst.path().join("missing-manifest-plugin");
    fs::create_dir_all(missing.join(".claude-plugin")).unwrap();
    fs::write(
        dst.path().join("installed_plugins.json"),
        format!(
            r#"{{"plugins":{{"native@local":[{{"installPath":"{}"}}],"missing@local":[{{"installPath":"{}"}}]}}}}"#,
            native.display(),
            missing.display()
        ),
    )
    .unwrap();
    fs::write(
        dst.path().join("settings.json"),
        r#"{"enabledPlugins":{"native@local":true,"missing@local":true}}"#,
    )
    .unwrap();
    let mut options = opts(Agent::Codex, Agent::Claude, src.path(), dst.path());
    options.components = Components {
        skills: false,
        plugins: true,
        user_hooks: false,
        user_mcp: false,
    };

    let report = sync(&options).unwrap();
    let component = &report.components[0];
    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-codex/plugins/codex-source-source-plugin");

    assert!(bundle.is_dir());
    assert_eq!(component.native_inventory_warnings.len(), 2);
    assert!(component.skipped_native_plugin.is_empty());
}

#[test]
fn dry_run_reports_native_plugin_prune_without_deleting_bundle() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let source_plugin = src.path().join("source-plugin");
    fs::create_dir_all(source_plugin.join(".codex-plugin")).unwrap();
    fs::create_dir_all(source_plugin.join("skills")).unwrap();
    fs::write(
        source_plugin.join(".codex-plugin/plugin.json"),
        r#"{"name":"same-plugin","version":"1.0.0","skills":"./skills/"}"#,
    )
    .unwrap();
    fs::write(
        src.path().join("config.toml"),
        format!(
            "[plugins.source]\npath = \"{}\"\nenabled = true\n",
            source_plugin.display()
        ),
    )
    .unwrap();
    let mut options = opts(Agent::Codex, Agent::Claude, src.path(), dst.path());
    options.components = Components {
        skills: false,
        plugins: true,
        user_hooks: false,
        user_mcp: false,
    };
    sync(&options).unwrap();
    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-codex/plugins/codex-source-source-plugin");
    assert!(bundle.is_dir());

    let native = dst.path().join("native-plugin");
    fs::create_dir_all(native.join(".claude-plugin")).unwrap();
    fs::write(
        native.join(".claude-plugin/plugin.json"),
        r#"{"name":"same-plugin"}"#,
    )
    .unwrap();
    fs::write(
        dst.path().join("installed_plugins.json"),
        format!(
            r#"{{"plugins":{{"native@local":[{{"installPath":"{}"}}]}}}}"#,
            native.display()
        ),
    )
    .unwrap();
    fs::write(
        dst.path().join("settings.json"),
        r#"{"enabledPlugins":{"native@local":true}}"#,
    )
    .unwrap();
    options.dry_run = true;

    let report = sync(&options).unwrap();
    let component = &report.components[0];

    assert!(bundle.is_dir());
    assert_eq!(component.pruned_native_plugin.len(), 1);
    assert!(component
        .skipped
        .iter()
        .any(|message| message.contains("would prune stale plugin")));
}

#[test]
fn claude_to_codex_emits_openai_yaml_with_policy() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "manual",
        "name: manual\ndescription: A manual-only skill\ndisable-model-invocation: true",
        "body\n",
        &[],
    );

    let report = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(report.created, vec!["claude-manual".to_string()]);

    let mirror = dst.path().join("skills/claude-manual");
    let oy = read(mirror.join("agents/openai.yaml"));
    // disable-model-invocation: true → allow_implicit_invocation: false
    assert!(oy.contains("allow_implicit_invocation: false"));
    assert!(oy.contains("display_name: claude-manual"));
}

#[test]
fn claude_to_codex_omits_redundant_openai_yaml_for_default_policy() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "ordinary",
        "name: ordinary\ndescription: An ordinary implicitly invokable skill",
        "body\n",
        &[],
    );

    let report = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(report.created, vec!["claude-ordinary".to_string()]);

    let mirror = dst.path().join("skills/claude-ordinary");
    assert!(mirror.join("SKILL.md").is_file());
    assert!(
        !mirror.join("agents/openai.yaml").exists(),
        "default Codex policy must not create optional metadata"
    );
}

#[test]
fn claude_to_codex_large_corpus_emits_sparse_policy_metadata() {
    const SKILL_COUNT: usize = 64;
    const POLICY_STRIDE: usize = 16;

    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();

    for index in 0..SKILL_COUNT {
        let name = format!("skill-{index:02}");
        let routing = format!(
            "Use this corpus skill for workflow {index}. {}",
            "Detailed routing context and trigger guidance. ".repeat(12)
        );
        let frontmatter = if index % POLICY_STRIDE == 0 {
            format!("name: {name}\ndescription: {routing}\ndisable-model-invocation: true")
        } else {
            format!("name: {name}\ndescription: {routing}")
        };
        make_skill(src.path(), &name, &frontmatter, "body\n", &[]);
    }

    let report = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(report.created.len(), SKILL_COUNT);
    assert!(
        report.errors.is_empty(),
        "unexpected errors: {:?}",
        report.errors
    );

    let mut metadata_count = 0;
    let mut description_chars = 0;
    for index in 0..SKILL_COUNT {
        let mirror = dst
            .path()
            .join("skills")
            .join(format!("claude-skill-{index:02}"));
        assert!(
            mirror.join("SKILL.md").is_file(),
            "missing mirror for corpus skill {index}"
        );
        let fm = mirror_frontmatter(&mirror);
        let description = frontmatter::get_str(&fm, "description").unwrap();
        assert!(
            !description.is_empty(),
            "routing description must remain non-empty"
        );
        description_chars += description.chars().count();
        if mirror.join("agents/openai.yaml").is_file() {
            metadata_count += 1;
        }
    }
    assert_eq!(metadata_count, SKILL_COUNT / POLICY_STRIDE);
    assert!(
        description_chars > 8_000,
        "manual-only descriptions are intentionally outside the discovery target"
    );
    let notice = report.description_compaction_notice().unwrap();
    assert!(notice.contains("60 synced Codex mirror(s) use compacted descriptions"));
    assert!(notice.contains("corpus has 60 shortened descriptions"));
    assert!(notice.contains("soft target: 8000"));
    let compaction = report.description_compaction.as_ref().unwrap();
    assert_eq!(
        compaction.shortened_count,
        SKILL_COUNT - SKILL_COUNT / POLICY_STRIDE
    );
    assert!(compaction.original_chars > compaction.rendered_chars);
    assert_eq!(compaction.rendered_chars, 8_000);
    assert_eq!(compaction.target_chars, 8_000);
    assert_eq!(compaction.retained_chars, 0);
    assert_eq!(
        compaction.written_count,
        SKILL_COUNT - SKILL_COUNT / POLICY_STRIDE
    );
}

#[test]
fn manual_only_skills_do_not_consume_implicit_description_target() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let long_description = "routing ".repeat(900);
    for name in ["alpha", "beta"] {
        make_skill(
            src.path(),
            name,
            &format!("name: {name}\ndescription: {long_description}"),
            "body\n",
            &[],
        );
    }
    make_skill(
        src.path(),
        "manual",
        &format!("name: manual\ndescription: {long_description}\ndisable-model-invocation: true"),
        "body\n",
        &[],
    );

    let report = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    let alpha = frontmatter::get_str(
        &mirror_frontmatter(&dst.path().join("skills/claude-alpha")),
        "description",
    )
    .unwrap();
    let beta = frontmatter::get_str(
        &mirror_frontmatter(&dst.path().join("skills/claude-beta")),
        "description",
    )
    .unwrap();
    let manual = frontmatter::get_str(
        &mirror_frontmatter(&dst.path().join("skills/claude-manual")),
        "description",
    )
    .unwrap();

    assert_eq!(alpha.chars().count(), 4_000);
    assert_eq!(beta.chars().count(), 4_000);
    assert_eq!(manual, long_description.trim());
    let compaction = report.description_compaction.unwrap();
    assert_eq!(compaction.shortened_count, 2);
    assert_eq!(compaction.rendered_chars, 8_000);
    assert_eq!(compaction.written_count, 2);
}

#[test]
fn codex_description_budget_changes_participate_in_render_hash() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let long_description = "routing ".repeat(900);

    for name in ["alpha", "beta"] {
        make_skill(
            src.path(),
            name,
            &format!("name: {name}\ndescription: {long_description}"),
            "body\n",
            &[],
        );
    }

    let first = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(first.created.len(), 2);
    let alpha_before = mirror_frontmatter(&dst.path().join("skills/claude-alpha"));
    let marker_before = frontmatter::marker(&alpha_before).unwrap();
    let description_before = frontmatter::get_str(&alpha_before, "description").unwrap();

    // A sibling skill changes alpha's fair share without changing alpha's
    // source directory. The render hash must therefore force alpha to update.
    make_skill(
        src.path(),
        "gamma",
        &format!("name: gamma\ndescription: {long_description}"),
        "body\n",
        &[],
    );
    let second = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(second.created, vec!["claude-gamma".to_string()]);
    assert_eq!(
        second.updated,
        vec!["claude-alpha".to_string(), "claude-beta".to_string()]
    );

    let alpha_after = mirror_frontmatter(&dst.path().join("skills/claude-alpha"));
    let marker_after = frontmatter::marker(&alpha_after).unwrap();
    let description_after = frontmatter::get_str(&alpha_after, "description").unwrap();
    assert_ne!(marker_before.render_hash, marker_after.render_hash);
    assert!(description_after.chars().count() < description_before.chars().count());
}

#[test]
fn claude_policy_false_true_false_updates_exact_codex_outputs_and_hashes() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "toggle",
        "name: toggle\ndescription: A toggleable skill",
        "body\n",
        &[],
    );

    let first = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(first.created, vec!["claude-toggle".to_string()]);
    let mirror = dst.path().join("skills/claude-toggle");
    assert!(!mirror.join("agents/openai.yaml").exists());
    let first_hash = frontmatter::marker(&mirror_frontmatter(&mirror))
        .unwrap()
        .render_hash;

    fs::write(
        src.path().join("skills/toggle/SKILL.md"),
        "---\nname: toggle\ndescription: A toggleable skill\ndisable-model-invocation: true\n---\nbody\n",
    )
    .unwrap();
    let second = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(second.updated, vec!["claude-toggle".to_string()]);
    assert_eq!(
        read(mirror.join("agents/openai.yaml")),
        "interface:\n  display_name: claude-toggle\n  short_description: A toggleable skill\npolicy:\n  allow_implicit_invocation: false\n"
    );
    let second_hash = frontmatter::marker(&mirror_frontmatter(&mirror))
        .unwrap()
        .render_hash;
    assert_ne!(first_hash, second_hash);

    fs::write(
        src.path().join("skills/toggle/SKILL.md"),
        "---\nname: toggle\ndescription: A toggleable skill\ndisable-model-invocation: false\n---\nbody\n",
    )
    .unwrap();
    let third = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(third.updated, vec!["claude-toggle".to_string()]);
    assert!(!mirror.join("agents/openai.yaml").exists());
    let third_hash = frontmatter::marker(&mirror_frontmatter(&mirror))
        .unwrap()
        .render_hash;
    assert_eq!(first_hash, third_hash);
}

#[test]
fn changes_beyond_compacted_description_are_hash_noop() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let original = "routing ".repeat(900);

    for name in ["alpha", "beta"] {
        make_skill(
            src.path(),
            name,
            &format!("name: {name}\ndescription: {original}"),
            "body\n",
            &[],
        );
    }
    sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();

    // Keep alpha's allocated prefix and output body identical, but alter source
    // description text well beyond the 4,000-character fair share.
    let changed_tail = format!("{}changed ", "routing ".repeat(899));
    fs::write(
        src.path().join("skills/alpha/SKILL.md"),
        format!("---\nname: alpha\ndescription: {changed_tail}\n---\nbody\n"),
    )
    .unwrap();

    let report = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(
        report.unchanged,
        vec!["claude-alpha".to_string(), "claude-beta".to_string()]
    );
    assert!(report.created.is_empty() && report.updated.is_empty());
    assert!(
        report.description_compaction_notice().is_none(),
        "an effective no-op must not warn or rewrite"
    );
}

#[test]
fn malformed_source_reserves_retained_mirror_description_budget() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let long_description = "routing ".repeat(900);
    for name in ["alpha", "broken"] {
        make_skill(
            src.path(),
            name,
            &format!("name: {name}\ndescription: {long_description}"),
            "body\n",
            &[],
        );
    }

    let first = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(first.created.len(), 2);
    let alpha_path = dst.path().join("skills/claude-alpha");
    let broken_path = dst.path().join("skills/claude-broken");
    let alpha_before = read(alpha_path.join("SKILL.md"));
    let broken_before = read(broken_path.join("SKILL.md"));
    assert_eq!(
        frontmatter::get_str(&mirror_frontmatter(&alpha_path), "description")
            .unwrap()
            .chars()
            .count(),
        4_000
    );

    fs::write(
        src.path().join("skills/broken/SKILL.md"),
        "not valid skill frontmatter\n",
    )
    .unwrap();
    let second = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert!(second.errors.iter().any(|error| error.contains("broken")));
    assert_eq!(second.unchanged, vec!["claude-alpha".to_string()]);
    assert_eq!(read(alpha_path.join("SKILL.md")), alpha_before);
    assert_eq!(read(broken_path.join("SKILL.md")), broken_before);
    let compaction = second.description_compaction.as_ref().unwrap();
    assert_eq!(compaction.retained_chars, 4_000);
    assert_eq!(compaction.rendered_chars, 8_000);
    assert!(
        second.description_compaction_notice().is_none(),
        "a retained no-op must not print a sync warning"
    );
}

#[test]
fn prune_only_change_does_not_print_compaction_notice() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let long_description = "routing ".repeat(900);
    for name in ["alpha", "beta"] {
        make_skill(
            src.path(),
            name,
            &format!("name: {name}\ndescription: {long_description}"),
            "body\n",
            &[],
        );
    }
    sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();

    make_skill(
        dst.path(),
        "claude-gone",
        "name: claude-gone\ndescription: stale\nmetadata:\n  ported_by: auto-agent-plugin-porter\n  porter_version: 0.2.0\n  source_agent: claude\n  source_name: gone\n  render_hash: stale",
        "body\n",
        &[],
    );
    let report = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(report.pruned, vec!["claude-gone".to_string()]);
    assert_eq!(
        report.unchanged,
        vec!["claude-alpha".to_string(), "claude-beta".to_string()]
    );
    assert_eq!(
        report
            .description_compaction
            .as_ref()
            .unwrap()
            .written_count,
        0
    );
    assert!(
        report.description_compaction_notice().is_none(),
        "pruning alone must not claim compacted mirrors were written"
    );
}

#[test]
fn upgrade_rerender_removes_stale_default_openai_yaml() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "ordinary",
        "name: ordinary\ndescription: An ordinary implicitly invokable skill",
        "body\n",
        &[],
    );

    sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    let mirror = dst.path().join("skills/claude-ordinary");
    let skill_path = mirror.join("SKILL.md");

    // Simulate the 0.1.0 rendering: every Codex mirror carried openai.yaml,
    // and the marker's old porter version forces an upgrade re-render.
    fs::create_dir_all(mirror.join("agents")).unwrap();
    fs::write(
        mirror.join("agents/openai.yaml"),
        "policy:\n  allow_implicit_invocation: true\n",
    )
    .unwrap();
    let stale = read(skill_path.clone()).replace(
        &format!("porter_version: {}", env!("CARGO_PKG_VERSION")),
        "porter_version: 0.1.0",
    );
    fs::write(&skill_path, stale).unwrap();

    let report = sync(&opts(Agent::Claude, Agent::Codex, src.path(), dst.path())).unwrap();
    assert_eq!(report.updated, vec!["claude-ordinary".to_string()]);
    assert!(
        !mirror.join("agents/openai.yaml").exists(),
        "upgrade re-render must remove redundant 0.1.0 metadata"
    );
    assert!(read(skill_path).contains(&format!("porter_version: {}", env!("CARGO_PKG_VERSION"))));
}

#[test]
fn missing_source_skills_dir_is_a_noop() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let report = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(report.changed(), 0);
    assert!(report.errors.is_empty());
}

#[test]
fn rejects_overlapping_source_and_target_dirs() {
    // Target config dir sits INSIDE the source's skills tree, so the target's
    // own skills dir (`.../skills/inner/skills`) is nested under the source
    // skills dir (`.../skills`). sync() must refuse before writing anything
    // (no recursive self-copy / disk exhaustion).
    let src = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "foo",
        "name: foo\ndescription: d",
        "body\n",
        &[],
    );
    // target_dir inside src/skills → dst_skills = src/skills/inner/skills.
    let nested_target = src.path().join("skills").join("inner");
    std::fs::create_dir_all(&nested_target).unwrap();

    let err = sync(&opts(
        Agent::Codex,
        Agent::Claude,
        src.path(),
        &nested_target,
    ))
    .unwrap_err();
    assert!(err.to_string().contains("overlap"), "got: {err}");
    // Source must be untouched — no mirror written into it.
    assert!(!nested_target.join("skills/codex-foo").exists());
}

#[test]
fn rejects_identical_source_and_target_dirs() {
    let dir = tempfile::tempdir().unwrap();
    make_skill(
        dir.path(),
        "foo",
        "name: foo\ndescription: d",
        "body\n",
        &[],
    );
    let err = sync(&opts(Agent::Codex, Agent::Claude, dir.path(), dir.path())).unwrap_err();
    assert!(err.to_string().contains("overlap"), "got: {err}");
}

#[test]
fn successful_sync_leaves_no_temp_dirs() {
    // The transactional write must clean up its staging/backup dirs on success,
    // on both create and update, leaving only the mirror.
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "foo",
        "name: foo\ndescription: d",
        "body\n",
        &[],
    );
    sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    // Change source and re-sync to exercise the replace (old moved aside) path.
    std::fs::write(
        src.path().join("skills/foo/SKILL.md"),
        "---\nname: foo\ndescription: d2\n---\nnew\n",
    )
    .unwrap();
    sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();

    let entries: Vec<String> = std::fs::read_dir(dst.path().join("skills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec!["codex-foo".to_string()],
        "no staging/backup left behind"
    );
}

#[cfg(unix)]
#[test]
fn refuses_to_replace_symlinked_target() {
    use std::os::unix::fs::symlink;
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "foo",
        "name: foo\ndescription: d",
        "body\n",
        &[],
    );

    // Pre-plant a symlink at the mirror path pointing elsewhere, carrying a
    // forged marker so it isn't treated as a user conflict.
    let elsewhere = tempfile::tempdir().unwrap();
    make_skill(
        elsewhere.path(),
        "target",
        "name: target\ndescription: d\nmetadata:\n  ported_by: auto-agent-plugin-porter\n  source_agent: codex\n  source_name: foo\n  source_hash: stale\n  porter_version: 0.0.0",
        "b\n",
        &[],
    );
    std::fs::create_dir_all(dst.path().join("skills")).unwrap();
    symlink(
        elsewhere.path().join("skills/target"),
        dst.path().join("skills/codex-foo"),
    )
    .unwrap();

    let report = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert!(
        report.errors.iter().any(|e| e.contains("symlink")),
        "expected a symlink-refusal error, got: {:?}",
        report.errors
    );
}

#[test]
fn codex_openai_yaml_policy_translates_to_claude_disable() {
    // Reverse of claude_to_codex_emits_openai_yaml_with_policy: a Codex source
    // whose agents/openai.yaml disables implicit invocation must produce a
    // Claude mirror with disable-model-invocation: true.
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "manual",
        "name: manual\ndescription: A manual-only Codex skill",
        "body\n",
        &[(
            "agents/openai.yaml",
            "interface:\n  display_name: Manual\npolicy:\n  allow_implicit_invocation: false\n",
        )],
    );

    let report = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(report.created, vec!["codex-manual".to_string()]);
    let skill = read(dst.path().join("skills/codex-manual/SKILL.md"));
    assert!(skill.contains("disable-model-invocation: true"));
    // Codex→Claude never emits an openai.yaml in the mirror.
    assert!(!dst
        .path()
        .join("skills/codex-manual/agents/openai.yaml")
        .exists());
}

#[test]
fn prune_only_touches_its_own_direction() {
    // A single Claude skills dir holds BOTH a codex-* mirror (from codex→claude)
    // and a claude-* mirror (the other direction's artifact). Pruning the
    // codex→claude direction with an empty Codex source must remove the codex-*
    // mirror but leave the claude-* mirror (different source_agent) untouched.
    let src = tempfile::tempdir().unwrap(); // empty Codex source
    let dst = tempfile::tempdir().unwrap(); // Claude target
    std::fs::create_dir_all(src.path().join("skills")).unwrap();

    // Our own codex→claude mirror (should be prunable).
    make_skill(
        dst.path(),
        "codex-gone",
        "name: codex-gone\ndescription: d\nmetadata:\n  ported_by: auto-agent-plugin-porter\n  source_agent: codex\n  source_name: gone\n  source_hash: x",
        "b\n",
        &[],
    );
    // The other direction's mirror living in the same dir (must survive).
    make_skill(
        dst.path(),
        "claude-keep",
        "name: claude-keep\ndescription: d\nmetadata:\n  ported_by: auto-agent-plugin-porter\n  source_agent: claude\n  source_name: keep\n  source_hash: y",
        "b\n",
        &[],
    );

    let report = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(report.pruned, vec!["codex-gone".to_string()]);
    assert!(!dst.path().join("skills/codex-gone").exists());
    assert!(
        dst.path().join("skills/claude-keep").exists(),
        "other direction's mirror must survive"
    );
}

#[test]
fn porter_version_change_forces_rerender() {
    // A mirror whose source is byte-identical but whose recorded porter_version
    // is stale must be re-rendered (so upgrades never leave stale mirrors).
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "foo",
        "name: foo\ndescription: d",
        "body\n",
        &[],
    );
    sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();

    // Rewrite only the porter_version line in the mirror to an old value.
    let p = dst.path().join("skills/codex-foo/SKILL.md");
    let stale = read(p.clone()).replace(
        &format!("porter_version: {}", env!("CARGO_PKG_VERSION")),
        "porter_version: 0.0.0",
    );
    std::fs::write(&p, stale).unwrap();

    let report = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(report.updated, vec!["codex-foo".to_string()]);
    assert!(read(p).contains(&format!("porter_version: {}", env!("CARGO_PKG_VERSION"))));
}

#[test]
fn crlf_frontmatter_is_ported() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let dir = src.path().join("skills").join("winskill");
    std::fs::create_dir_all(&dir).unwrap();
    // CRLF line endings, as a Windows editor would save.
    std::fs::write(
        dir.join("SKILL.md"),
        "---\r\nname: winskill\r\ndescription: saved with CRLF\r\n---\r\n# Body\r\nhi\r\n",
    )
    .unwrap();

    let report = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(report.created, vec!["codex-winskill".to_string()]);
    let skill = read(dst.path().join("skills/codex-winskill/SKILL.md"));
    assert!(skill.contains("name: codex-winskill"));
    assert!(skill.contains("# Body"));
}

#[test]
fn skill_without_frontmatter_is_reported_not_aborted() {
    // A bad skill must be recorded as an error but NOT abort the whole run —
    // a good sibling skill still ports.
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let bad = src.path().join("skills").join("bad");
    std::fs::create_dir_all(&bad).unwrap();
    std::fs::write(bad.join("SKILL.md"), "no frontmatter here\n").unwrap();
    make_skill(
        src.path(),
        "good",
        "name: good\ndescription: d",
        "body\n",
        &[],
    );

    let report = sync(&opts(Agent::Codex, Agent::Claude, src.path(), dst.path())).unwrap();
    assert_eq!(report.created, vec!["codex-good".to_string()]);
    assert!(report.errors.iter().any(|e| e.contains("bad")));
    assert!(dst.path().join("skills/codex-good").exists());
}

#[test]
fn cli_rejects_same_source_and_target() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_agent-porter"))
        .args(["sync", "--source", "claude", "--target", "claude"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("different agents"), "stderr was: {stderr}");
}

#[test]
fn cli_warns_only_when_compacted_mirrors_are_written_and_respects_quiet() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    for name in ["alpha", "beta"] {
        make_skill(
            src.path(),
            name,
            &format!("name: {name}\ndescription: {}", "routing ".repeat(20)),
            "body\n",
            &[],
        );
    }

    let run = |quiet: bool| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_agent-porter"));
        command
            .env("AGENT_PORTER_CODEX_DESCRIPTION_TARGET_CHARS", "40")
            .args([
                "sync",
                "--source",
                "claude",
                "--target",
                "codex",
                "--source-dir",
                src.path().to_str().unwrap(),
                "--target-dir",
                dst.path().to_str().unwrap(),
            ]);
        if quiet {
            command.arg("--quiet");
        }
        command.output().unwrap()
    };

    let first = run(false);
    assert!(first.status.success());
    let first_stderr = String::from_utf8_lossy(&first.stderr);
    assert!(
        first_stderr.contains("2 synced Codex mirror(s)"),
        "stderr was: {first_stderr}"
    );
    assert!(first_stderr.contains("corpus has 2 shortened descriptions"));
    assert!(first_stderr.contains("soft target: 40"));

    let second = run(false);
    assert!(second.status.success());
    let second_stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        !second_stderr.contains("compacted"),
        "unchanged sync warned: {second_stderr}"
    );

    fs::write(
        src.path().join("skills/alpha/SKILL.md"),
        format!(
            "---\nname: alpha\ndescription: {}\n---\nchanged body\n",
            "routing ".repeat(20)
        ),
    )
    .unwrap();
    let third = run(false);
    assert!(third.status.success());
    let third_stderr = String::from_utf8_lossy(&third.stderr);
    assert!(
        third_stderr.contains("1 synced Codex mirror(s)"),
        "body-only update warning was: {third_stderr}"
    );
    assert!(third_stderr.contains("corpus has 2 shortened descriptions"));

    fs::write(
        src.path().join("skills/alpha/SKILL.md"),
        format!(
            "---\nname: alpha\ndescription: {}\n---\nquiet body\n",
            "routing ".repeat(20)
        ),
    )
    .unwrap();
    let fourth = run(true);
    assert!(fourth.status.success());
    assert!(
        String::from_utf8_lossy(&fourth.stderr).is_empty(),
        "--quiet emitted stderr: {}",
        String::from_utf8_lossy(&fourth.stderr)
    );
}

#[test]
fn cli_reports_native_skip_even_when_quiet() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let native = tempfile::tempdir().unwrap();
    make_skill(
        src.path(),
        "same",
        "name: same\ndescription: source",
        "body\n",
        &[],
    );
    make_skill(
        native.path(),
        "same",
        "name: same\ndescription: native",
        "body\n",
        &[],
    );
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-porter"))
        .args([
            "sync",
            "--source",
            "claude",
            "--target",
            "codex",
            "--source-dir",
            src.path().to_str().unwrap(),
            "--target-dir",
            dst.path().to_str().unwrap(),
            "--native-skill-root",
            native.path().join("skills").to_str().unwrap(),
            "--quiet",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("skipped skill same; native skill found at"),
        "stderr: {stderr}"
    );
}

#[test]
fn plugin_skills_use_manifest_paths_and_target_aware_metadata() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("custom-skills/manual/references")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0","skills":"./custom-skills"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("custom-skills/manual/SKILL.md"),
        "---\nname: manual\ndescription: Base routing.\nwhen_to_use: Use for release checks.\ndisable-model-invocation: true\nuser-invocable: true\nallowed-tools: Read, Bash\nmetadata:\n  ui_color: blue\n---\n# Manual\n\nRead ${CLAUDE_SKILL_DIR}/references/guide.md.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("custom-skills/manual/references/guide.md"),
        "progressive detail",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);

    let report = sync(&plugin_components_only(
        Agent::Claude,
        Agent::Codex,
        src.path(),
        dst.path(),
    ))
    .unwrap();
    let component = &report.components[0];
    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo");
    assert!(
        bundle.is_dir(),
        "component report: {:?}",
        report.components[0]
    );
    let rendered = read(bundle.join("skills/manual/SKILL.md"));
    assert!(rendered.contains("description: Base routing. Use for release checks."));
    assert!(!rendered.contains("when_to_use:"));
    assert!(!rendered.contains("allowed-tools:"));
    assert!(!rendered.contains("ui_color:"));
    assert!(bundle.join("skills/manual/references/guide.md").is_file());
    assert!(bundle.join("skills/manual/agents/openai.yaml").is_file());
    assert!(!bundle.join("custom-skills").exists());
    let provenance = read(bundle.join(".agent-porter.json"));
    assert!(provenance.contains("\"user-invocable\""));
    assert!(provenance.contains("\"allowed-tools\""));
    assert!(provenance.contains("\"metadata.ui_color\""));
    assert!(component
        .preserved_only
        .iter()
        .any(|message| message.contains("allowed-tools")));
    assert!(component
        .degraded
        .iter()
        .any(|message| message.contains("runtime substitution")));
}

#[test]
fn codex_plugin_skill_policy_lowers_back_to_claude() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".codex-plugin")).unwrap();
    fs::create_dir_all(plugin.join("commands/manual/agents")).unwrap();
    fs::write(
        plugin.join(".codex-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0","skills":"./commands"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("commands/manual/SKILL.md"),
        "---\nname: manual\ndescription: Manual Codex workflow\nlicense: MIT\nallowed-tools: Read, mcp__docs__search\n---\nbody\n",
    )
    .unwrap();
    fs::write(
        plugin.join("commands/manual/agents/openai.yaml"),
        "interface:\n  display_name: Manual workflow\ndependencies:\n  tools:\n    - type: mcp\n      value: docs\n      description: Documentation server\npolicy:\n  allow_implicit_invocation: false\n",
    )
    .unwrap();
    fs::write(
        src.path().join("config.toml"),
        format!(
            "[plugins.demo]\npath = \"{}\"\nenabled = true\n",
            plugin.display()
        ),
    )
    .unwrap();

    let report = sync(&plugin_components_only(
        Agent::Codex,
        Agent::Claude,
        src.path(),
        dst.path(),
    ))
    .unwrap();
    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-codex/plugins/codex-demo-demo");
    assert!(
        bundle.is_dir(),
        "component report: {:?}",
        report.components[0]
    );
    let rendered = read(bundle.join("skills/manual/SKILL.md"));
    assert!(rendered.contains("disable-model-invocation: true"));
    assert!(rendered.contains("license: MIT"));
    assert!(rendered.contains("allowed-tools: Read, mcp__docs__search"));
    assert!(!bundle.join("skills/manual/agents/openai.yaml").exists());
    assert!(!bundle.join("commands").exists());
    let provenance = read(bundle.join(".agent-porter.json"));
    assert!(provenance.contains("agents/openai.yaml.interface"));
    assert!(provenance.contains("agents/openai.yaml.dependencies"));
    assert!(provenance.contains("Documentation server"));
    assert!(report.components[0]
        .translated
        .iter()
        .any(|message| message.contains("allowed-tools")));
    assert!(report.components[0]
        .preserved_only
        .iter()
        .any(|message| message.contains("agents/openai.yaml.dependencies")));
}

#[test]
fn claude_plugin_agents_are_pending_then_activated_as_owned_codex_sidecars() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("agents/review")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0","agents":"./agents"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("agents/review/reader.md"),
        "---\nname: reader\ndescription: Read and report\ntools: Read, Grep, Glob\nmodel: claude-opus-4-1\neffort: high\nmaxTurns: 4\n---\nInspect the requested files.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());

    let first = sync(&options).unwrap();
    assert!(
        first.components[0]
            .pending
            .iter()
            .any(|message| message.contains("claude-store-demo-reader")),
        "component report: {:?}",
        first.components[0]
    );
    let sidecar = dst.path().join("agents/claude-store-demo-reader.toml");
    assert!(!sidecar.exists());

    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo");
    fs::write(
        dst.path().join("config.toml"),
        format!(
            "[plugins.generated]\npath = \"{}\"\nenabled = true\n",
            bundle.display()
        ),
    )
    .unwrap();
    let second = sync(&options).unwrap();
    assert!(sidecar.is_file());
    let toml = read(sidecar.clone());
    assert!(toml.contains("name = \"claude-store-demo-reader\""));
    assert!(toml.contains("sandbox_mode = \"read-only\""));
    assert!(toml.contains("web_search = \"disabled\""));
    assert!(toml.contains("[agents]\nenabled = false"));
    assert!(toml.contains("source Claude agent allows only: Read, Grep, Glob"));
    assert!(toml.contains("Codex equivalents were applied where exact controls exist"));
    assert!(toml.contains("model = \"gpt-5.6-sol\""));
    assert!(toml.contains("model_reasoning_effort = \"high\""));
    assert!(!toml.contains("claude-opus-4-1"));
    let registry = read(dst.path().join("agents/.agent-porter-sidecars.json"));
    assert!(registry.contains("\"maxTurns\""));
    assert!(registry.contains("\"target_model\": \"gpt-5.6-sol\""));
    assert!(registry.contains("\"capability_tier\": \"frontier\""));
    assert!(second.components[0]
        .translated
        .iter()
        .any(|message| message.contains("mapped Claude model claude-opus-4-1")));
    assert!(!second.components[0]
        .degraded
        .iter()
        .any(|message| message.contains("reader model")));
    assert!(second.components[0]
        .translated
        .iter()
        .any(|message| message.contains("created Codex sidecar")));

    let third = sync(&options).unwrap();
    assert!(third.components[0]
        .unchanged
        .iter()
        .any(|message| message.contains("reader")));
}

#[test]
fn user_model_mapping_override_updates_sidecar_and_unknown_models_inherit() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0","agents":"./agents"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("agents/reviewer.md"),
        "---\nname: reviewer\ndescription: Review changes\nmodel: claude-sonnet-6\n---\nReview.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/specialist.md"),
        "---\nname: specialist\ndescription: Handle a provider-specific task\nmodel: claude-specialist-1\n---\nInspect.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    fs::write(
        dst.path().join("agent-porter-models.json"),
        r#"{
          "schema_version": 1,
          "claude_to_codex": {
            "claude-sonnet-6": {"target":"gpt-6-terra","tier":"balanced"}
          },
          "codex_to_claude": {
            "gpt-6-terra": {"target":"sonnet","tier":"balanced"}
          }
        }"#,
    )
    .unwrap();
    let options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    sync(&options).unwrap();
    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo");
    fs::write(
        dst.path().join("config.toml"),
        format!(
            "[plugins.generated]\npath = \"{}\"\nenabled = true\n",
            bundle.display()
        ),
    )
    .unwrap();

    let activated = sync(&options).unwrap();
    let reviewer = read(dst.path().join("agents/claude-store-demo-reviewer.toml"));
    let specialist = read(dst.path().join("agents/claude-store-demo-specialist.toml"));
    assert!(reviewer.contains("model = \"gpt-6-terra\""));
    assert!(!specialist.lines().any(|line| line.starts_with("model = ")));
    assert!(activated.components[0]
        .degraded
        .iter()
        .any(|message| message.contains("no Claude→Codex mapping exists for claude-specialist-1")));
    let registry = read(dst.path().join("agents/.agent-porter-sidecars.json"));
    assert!(registry.contains("\"origin\": \"user\""));

    let bundle_provenance_path = bundle.join(".agent-porter.json");
    let bundle_provenance_before = read(bundle_provenance_path.clone());
    fs::write(
        dst.path().join("agent-porter-models.json"),
        r#"{
          "schema_version": 1,
          "claude_to_codex": {
            "claude-sonnet-6": {"target":"gpt-6-terra","tier":"frontier"}
          }
        }"#,
    )
    .unwrap();
    let metadata_updated = sync(&options).unwrap();
    let bundle_provenance_after = read(bundle_provenance_path.clone());
    assert_ne!(bundle_provenance_after, bundle_provenance_before);
    assert!(bundle_provenance_after.contains("\"capability_tier\": \"frontier\""));
    assert!(metadata_updated.components[0]
        .refreshed
        .iter()
        .any(|message| message.contains("claude-store-demo")));
    assert!(read(dst.path().join("agents/.agent-porter-sidecars.json"))
        .contains("\"capability_tier\": \"frontier\""));

    let unchanged = sync(&options).unwrap();
    assert_eq!(read(bundle_provenance_path), bundle_provenance_after);
    assert!(unchanged.components[0]
        .unchanged
        .iter()
        .any(|message| message.contains("claude-store-demo")));

    fs::write(
        dst.path().join("agent-porter-models.json"),
        r#"{
          "schema_version": 1,
          "claude_to_codex": {
            "claude-sonnet-6": {"target":"gpt-6-sol","tier":"frontier"}
          }
        }"#,
    )
    .unwrap();
    let updated = sync(&options).unwrap();
    assert!(
        read(dst.path().join("agents/claude-store-demo-reviewer.toml"))
            .contains("model = \"gpt-6-sol\"")
    );
    assert!(updated.components[0]
        .translated
        .iter()
        .any(|message| message.contains("updated Codex sidecar")));
}

#[test]
fn malformed_explicit_model_mapping_fails_before_plugin_or_sidecar_writes() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0","agents":"./agents"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("agents/reviewer.md"),
        "---\nname: reviewer\ndescription: Review changes\nmodel: sonnet\n---\nReview.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let mapping = src.path().join("bad-models.json");
    fs::write(&mapping, "{ malformed").unwrap();
    let mut options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    options.model_mapping_file = Some(mapping);

    let report = sync(&options).unwrap();
    assert!(report.components[0]
        .errors
        .iter()
        .any(|message| message.contains("malformed model mapping file")));
    assert!(!dst.path().join("agents").exists());
    assert!(!dst.path().join("porter-marketplaces").exists());
}

#[test]
fn malformed_explicit_model_mapping_preserves_prior_plugin_outputs() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0","agents":"./agents"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("agents/reviewer.md"),
        "---\nname: reviewer\ndescription: Review changes\nmodel: sonnet\n---\nReview.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);

    let mapping = src.path().join("models.json");
    fs::write(&mapping, r#"{"schema_version":1}"#).unwrap();
    let mut options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    options.model_mapping_file = Some(mapping.clone());

    sync(&options).unwrap();
    let marketplace = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude");
    let bundle = marketplace.join("plugins/claude-store-demo");
    fs::write(
        dst.path().join("config.toml"),
        format!(
            "[plugins.generated]\npath = \"{}\"\nenabled = true\n",
            bundle.display()
        ),
    )
    .unwrap();
    sync(&options).unwrap();

    let bundle_provenance_path = bundle.join(".agent-porter.json");
    let catalog_path = marketplace.join(".agents/plugins/marketplace.json");
    let sidecar_path = dst.path().join("agents/claude-store-demo-reviewer.toml");
    let registry_path = dst.path().join("agents/.agent-porter-sidecars.json");
    let before = [
        read(bundle_provenance_path.clone()),
        read(catalog_path.clone()),
        read(sidecar_path.clone()),
        read(registry_path.clone()),
    ];

    fs::write(&mapping, "{ malformed").unwrap();
    let report = sync(&options).unwrap();
    assert!(report.components[0]
        .errors
        .iter()
        .any(|message| message.contains("malformed model mapping file")));
    assert_eq!(
        [
            read(bundle_provenance_path),
            read(catalog_path),
            read(sidecar_path),
            read(registry_path),
        ],
        before
    );
}

#[test]
fn claude_agent_tools_map_codex_controls_and_safe_bundled_mcp_allowlists() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{
          "name":"demo",
          "version":"1.0.0",
          "mcpServers":{
            "docs":{
              "command":"docs-server",
              "args":["--mode","read"],
              "env":{"MODE":"readonly","DOCS_TOKEN":"${DOCS_TOKEN}"}
            },
            "unsafe":{
              "command":"unsafe-server",
              "env":{"API_TOKEN":"literal-secret"}
            },
            "unsafeArgs":{
              "command":"unsafe-server",
              "args":["--api-key","literal-secret"]
            }
          }
        }"#,
    )
    .unwrap();
    fs::write(
        plugin.join("agents/restricted.md"),
        "---\nname: restricted\ndescription: Restricted reviewer\ntools: Read, Grep, LSP, mcp__docs__search, mcp__docs__lookup\n---\nReview docs.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/global.md"),
        "---\nname: global\ndescription: Global MCP reviewer\ntools: Read, mcp__global__lookup\n---\nReview globally.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/unsafe.md"),
        "---\nname: unsafe\ndescription: Unsafe MCP reviewer\ntools: Read, mcp__unsafe__lookup\n---\nReview unsafely.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/unsafe-args.md"),
        "---\nname: unsafe-args\ndescription: Unsafe argument reviewer\ntools: Read, mcp__unsafeArgs__lookup\n---\nReview unsafely.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/permissive.md"),
        "---\nname: permissive\ndescription: Permissive reviewer\ntools: Read, WebSearch, Agent, mcp__docs__*\n---\nReview broadly.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/scoped.md"),
        "---\nname: scoped\ndescription: Scoped reviewer\ntools: Read, WebSearch, WebFetch(domain:example.com), Agent(worker)\n---\nReview within scope.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/denied.md"),
        "---\nname: denied\ndescription: Denied reviewer\ntools: Read, WebSearch, Agent\ndisallowedTools: WebSearch, Agent\n---\nReview without web or delegation.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/mcp-denied.md"),
        "---\nname: mcp-denied\ndescription: MCP deny reviewer\ndisallowedTools: mcp__docs__delete\n---\nReview without deletion.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/no-policy.md"),
        "---\nname: no-policy\ndescription: Inherited policy reviewer\n---\nReview with inherited defaults.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/empty-policy.md"),
        "---\nname: empty-policy\ndescription: Empty policy reviewer\ntools: []\n---\nReview without tools.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/fetch-only.md"),
        "---\nname: fetch-only\ndescription: Fetch-only reviewer\ntools: Read, WebFetch(domain:example.com)\n---\nFetch only from the allowed domain.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    let first = sync(&options).unwrap();
    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo");
    fs::write(
        dst.path().join("config.toml"),
        format!(
            "[plugins.generated]\npath = \"{}\"\nenabled = true\n",
            bundle.display()
        ),
    )
    .unwrap();
    let second = sync(&options).unwrap();

    let restricted = read(dst.path().join("agents/claude-store-demo-restricted.toml"));
    assert!(restricted.contains("sandbox_mode = \"read-only\""));
    assert!(restricted.contains("web_search = \"disabled\""));
    assert!(restricted.contains("[agents]\nenabled = false"));
    assert!(restricted.contains("[mcp_servers.\"docs\"]"));
    assert!(restricted.contains("command = \"docs-server\""));
    assert!(restricted.contains("args = [\"--mode\", \"read\"]"));
    assert!(restricted.contains("\"MODE\" = \"readonly\""));
    assert!(restricted.contains("env_vars = [\"DOCS_TOKEN\"]"));
    assert!(restricted.contains("enabled_tools = [\"lookup\", \"search\"]"));
    let restricted_toml: toml::Value = toml::from_str(&restricted).unwrap();
    assert_eq!(
        restricted_toml["mcp_servers"]["docs"]["enabled_tools"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(restricted.contains("inherit parent MCP servers"));

    let global = read(dst.path().join("agents/claude-store-demo-global.toml"));
    assert!(!global.contains("[mcp_servers."));
    assert!(global.contains("mcp__global__lookup"));
    let unsafe_agent = read(dst.path().join("agents/claude-store-demo-unsafe.toml"));
    assert!(!unsafe_agent.contains("[mcp_servers."));
    assert!(!unsafe_agent.contains("literal-secret"));
    let unsafe_args = read(dst.path().join("agents/claude-store-demo-unsafe-args.toml"));
    assert!(!unsafe_args.contains("[mcp_servers."));
    assert!(!unsafe_args.contains("literal-secret"));

    let permissive = read(dst.path().join("agents/claude-store-demo-permissive.toml"));
    let permissive_toml: toml::Value = toml::from_str(&permissive).unwrap();
    assert!(permissive_toml.get("web_search").is_none());
    assert!(permissive_toml.get("agents").is_none());
    assert!(permissive_toml.get("sandbox_mode").is_none());
    assert!(permissive_toml["mcp_servers"]["docs"]
        .get("enabled_tools")
        .is_none());

    let scoped = read(dst.path().join("agents/claude-store-demo-scoped.toml"));
    let scoped_toml: toml::Value = toml::from_str(&scoped).unwrap();
    assert!(scoped_toml.get("web_search").is_none());
    assert!(scoped_toml.get("agents").is_none());
    assert!(scoped.contains("WebFetch(domain:example.com)"));
    assert!(scoped.contains("Agent(worker)"));

    let denied = read(dst.path().join("agents/claude-store-demo-denied.toml"));
    let denied_toml: toml::Value = toml::from_str(&denied).unwrap();
    assert_eq!(denied_toml["web_search"].as_str(), Some("disabled"));
    assert_eq!(denied_toml["agents"]["enabled"].as_bool(), Some(false));
    assert_eq!(denied_toml["sandbox_mode"].as_str(), Some("read-only"));
    assert!(denied.contains("The source Claude agent denies: WebSearch, Agent"));

    let mcp_denied = read(dst.path().join("agents/claude-store-demo-mcp-denied.toml"));
    let mcp_denied_toml: toml::Value = toml::from_str(&mcp_denied).unwrap();
    assert_eq!(
        mcp_denied_toml["mcp_servers"]["docs"]["disabled_tools"][0].as_str(),
        Some("delete")
    );

    let no_policy = read(dst.path().join("agents/claude-store-demo-no-policy.toml"));
    let no_policy_toml: toml::Value = toml::from_str(&no_policy).unwrap();
    assert!(no_policy_toml.get("sandbox_mode").is_none());
    assert!(no_policy_toml.get("web_search").is_none());
    assert!(no_policy_toml.get("agents").is_none());
    assert!(!no_policy.contains("Compatibility advisory"));

    let empty_policy = read(
        dst.path()
            .join("agents/claude-store-demo-empty-policy.toml"),
    );
    let empty_policy_toml: toml::Value = toml::from_str(&empty_policy).unwrap();
    assert_eq!(
        empty_policy_toml["sandbox_mode"].as_str(),
        Some("read-only")
    );
    assert_eq!(empty_policy_toml["web_search"].as_str(), Some("disabled"));
    assert_eq!(
        empty_policy_toml["agents"]["enabled"].as_bool(),
        Some(false)
    );
    assert!(empty_policy.contains("empty tool allowlist"));

    let fetch_only = read(dst.path().join("agents/claude-store-demo-fetch-only.toml"));
    let fetch_only_toml: toml::Value = toml::from_str(&fetch_only).unwrap();
    assert_eq!(fetch_only_toml["web_search"].as_str(), Some("disabled"));
    assert!(fetch_only.contains("WebFetch(domain:example.com)"));

    assert!(first.components[0]
        .pending
        .iter()
        .any(|message| message.contains("restricted")));
    assert!(second.components[0]
        .preserved_only
        .iter()
        .any(|message| message.contains("parent MCP servers")));
    assert!(second.components[0]
        .preserved_only
        .iter()
        .any(|message| message.contains("literal credential")));
}

#[test]
fn copied_porter_markers_do_not_spoof_generated_plugin_activation() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("agents/reader.md"),
        "---\nname: reader\ndescription: Read\n---\nRead.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    sync(&options).unwrap();
    let generated = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo");
    let spoof = dst.path().join("spoof");
    fs::create_dir_all(spoof.join(".codex-plugin")).unwrap();
    fs::write(
        spoof.join(".codex-plugin/plugin.json"),
        r#"{"name":"claude-store-demo","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::copy(
        generated.join(".agent-porter.json"),
        spoof.join(".agent-porter.json"),
    )
    .unwrap();
    fs::write(
        dst.path().join("config.toml"),
        format!(
            "[plugins.spoof]\npath = \"{}\"\nenabled = true\n",
            spoof.display()
        ),
    )
    .unwrap();

    let report = sync(&options).unwrap();
    assert!(!dst
        .path()
        .join("agents/claude-store-demo-reader.toml")
        .exists());
    assert!(report.components[0]
        .pending
        .iter()
        .any(|message| message.contains("waiting for generated plugin")));
}

#[test]
fn plugin_agent_sidecars_update_prune_and_respect_native_conflicts() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0"}"#,
    )
    .unwrap();
    let agent = plugin.join("agents/writer.md");
    fs::write(
        &agent,
        "---\nname: writer\ndescription: Write carefully\ntools: Read, Write\n---\nOriginal.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    sync(&options).unwrap();
    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo");
    fs::write(
        dst.path().join("config.toml"),
        format!(
            "[plugins.generated]\npath = \"{}\"\nenabled = true\n",
            bundle.display()
        ),
    )
    .unwrap();

    let sidecar = dst.path().join("agents/claude-store-demo-writer.toml");
    fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
    fs::write(&sidecar, "name = \"native\"\n").unwrap();
    let conflict = sync(&options).unwrap();
    assert_eq!(read(sidecar.clone()), "name = \"native\"\n");
    assert!(
        conflict.components[0]
            .conflicted
            .iter()
            .any(|message| message.contains("omitted from the generated delegation map")),
        "component report: {:?}",
        conflict.components[0]
    );

    let forged = "# ported_by = auto-agent-plugin-porter\n# source_marketplace = store\n# source_plugin = demo\n# source_name = writer\n# source_path = agents/writer.md\n# render_hash = forged\nname = \"native\"\n";
    fs::write(&sidecar, forged).unwrap();
    let forged_conflict = sync(&options).unwrap();
    assert_eq!(read(sidecar.clone()), forged);
    assert!(forged_conflict.components[0]
        .conflicted
        .iter()
        .any(|message| message.contains("not registered as porter-owned")));

    fs::remove_file(&sidecar).unwrap();
    sync(&options).unwrap();
    assert!(read(sidecar.clone()).contains("Original."));
    fs::write(
        &agent,
        "---\nname: writer\ndescription: Write carefully\ntools: Read, Write\n---\nUpdated.\n",
    )
    .unwrap();
    sync(&options).unwrap();
    assert!(read(sidecar.clone()).contains("Updated."));

    fs::write(&agent, "malformed agent\n").unwrap();
    let invalid = sync(&options).unwrap();
    assert!(read(sidecar.clone()).contains("Updated."));
    assert!(invalid.components[0]
        .preserved_only
        .iter()
        .any(|message| message.contains("retained last valid sidecar")));

    fs::write(
        src.path().join("settings.json"),
        r#"{"enabledPlugins":{"demo@store":false}}"#,
    )
    .unwrap();
    sync(&options).unwrap();
    assert!(!sidecar.exists());
}

#[cfg(unix)]
#[test]
fn sidecar_write_failure_rolls_back_bundle_and_prior_sidecars() {
    use std::os::unix::fs::PermissionsExt;

    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("skills/demo")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0"}"#,
    )
    .unwrap();
    let skill = plugin.join("skills/demo/SKILL.md");
    let agent = plugin.join("agents/reviewer.md");
    fs::write(
        &skill,
        "---\nname: demo\ndescription: Demo\n---\nOriginal skill.\n",
    )
    .unwrap();
    fs::write(
        &agent,
        "---\nname: reviewer\ndescription: Review\n---\nOriginal agent.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    sync(&options).unwrap();
    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo");
    fs::write(
        dst.path().join("config.toml"),
        format!(
            "[plugins.generated]\npath = \"{}\"\nenabled = true\n",
            bundle.display()
        ),
    )
    .unwrap();
    sync(&options).unwrap();
    let rendered_skill = bundle.join("skills/demo/SKILL.md");
    let sidecar = dst.path().join("agents/claude-store-demo-reviewer.toml");
    let catalog = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude/.agents/plugins/marketplace.json");
    let before_skill = read(rendered_skill.clone());
    let before_sidecar = read(sidecar.clone());
    let before_catalog = read(catalog.clone());

    fs::write(
        &skill,
        "---\nname: demo\ndescription: Demo\n---\nUpdated skill.\n",
    )
    .unwrap();
    fs::write(
        &agent,
        "---\nname: reviewer\ndescription: Review\n---\nUpdated agent.\n",
    )
    .unwrap();
    let agents_root = dst.path().join("agents");
    fs::set_permissions(&agents_root, fs::Permissions::from_mode(0o500)).unwrap();
    let report = sync(&options).unwrap();
    fs::set_permissions(&agents_root, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(read(rendered_skill), before_skill);
    assert_eq!(read(sidecar), before_sidecar);
    assert_eq!(read(catalog), before_catalog);
    assert!(report.components[0]
        .failed
        .iter()
        .any(|message| message.contains("generated changes were rolled back")));
}

#[cfg(unix)]
#[test]
fn catalog_write_failure_rolls_back_bundle_and_sidecars() {
    use std::os::unix::fs::PermissionsExt;

    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("skills/demo")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0"}"#,
    )
    .unwrap();
    let skill = plugin.join("skills/demo/SKILL.md");
    let agent = plugin.join("agents/reviewer.md");
    fs::write(
        &skill,
        "---\nname: demo\ndescription: Demo\n---\nOriginal skill.\n",
    )
    .unwrap();
    fs::write(
        &agent,
        "---\nname: reviewer\ndescription: Review\n---\nOriginal agent.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    sync(&options).unwrap();
    let marketplace = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude");
    let bundle = marketplace.join("plugins/claude-store-demo");
    fs::write(
        dst.path().join("config.toml"),
        format!(
            "[plugins.generated]\npath = \"{}\"\nenabled = true\n",
            bundle.display()
        ),
    )
    .unwrap();
    sync(&options).unwrap();
    let rendered_skill = bundle.join("skills/demo/SKILL.md");
    let sidecar = dst.path().join("agents/claude-store-demo-reviewer.toml");
    let catalog = marketplace.join(".agents/plugins/marketplace.json");
    let before_skill = read(rendered_skill.clone());
    let before_sidecar = read(sidecar.clone());
    let before_catalog = read(catalog.clone());

    fs::write(
        &skill,
        "---\nname: demo\ndescription: Demo\n---\nUpdated skill.\n",
    )
    .unwrap();
    fs::write(
        &agent,
        "---\nname: reviewer\ndescription: Review\n---\nUpdated agent.\n",
    )
    .unwrap();
    let catalog_root = catalog.parent().unwrap();
    fs::set_permissions(catalog_root, fs::Permissions::from_mode(0o500)).unwrap();
    let report = sync(&options).unwrap();
    fs::set_permissions(catalog_root, fs::Permissions::from_mode(0o700)).unwrap();

    assert!(
        bundle.is_dir(),
        "bundle rollback failed: {:?}",
        report.components[0]
    );
    assert_eq!(read(rendered_skill), before_skill);
    assert_eq!(read(sidecar), before_sidecar);
    assert_eq!(read(catalog), before_catalog);
    assert!(report.components[0]
        .errors
        .iter()
        .any(|message| message.contains("plugins:")));
}

#[cfg(unix)]
#[test]
fn catalog_write_failure_does_not_prune_stale_bundle() {
    use std::os::unix::fs::PermissionsExt;

    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("skills/demo")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: Demo\n---\nOriginal skill.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    sync(&options).unwrap();
    let marketplace = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude");
    let bundle = marketplace.join("plugins/claude-store-demo");
    let catalog = marketplace.join(".agents/plugins/marketplace.json");
    let before_catalog = read(catalog.clone());

    fs::write(
        src.path().join("settings.json"),
        r#"{"enabledPlugins":{"demo@store":false}}"#,
    )
    .unwrap();
    let catalog_root = catalog.parent().unwrap();
    fs::set_permissions(catalog_root, fs::Permissions::from_mode(0o500)).unwrap();
    let report = sync(&options).unwrap();
    fs::set_permissions(catalog_root, fs::Permissions::from_mode(0o700)).unwrap();

    assert!(
        bundle.is_dir(),
        "stale bundle was pruned before catalog publication: {:?}",
        report.components[0]
    );
    assert_eq!(read(catalog), before_catalog);
    assert!(report.components[0]
        .errors
        .iter()
        .any(|message| message.contains("plugins:")));
}

#[test]
fn dry_run_reports_plugin_agent_activation_without_writing() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("agents/reader.md"),
        "---\nname: reader\ndescription: Read\n---\nBody.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let mut options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    sync(&options).unwrap();
    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo");
    fs::write(
        dst.path().join("config.toml"),
        format!(
            "[plugins.generated]\npath = \"{}\"\nenabled = true\n",
            bundle.display()
        ),
    )
    .unwrap();
    options.dry_run = true;
    let report = sync(&options).unwrap();
    assert!(
        report.components[0]
            .translated
            .iter()
            .any(|message| message.contains("created Codex sidecar")),
        "component report: {:?}",
        report.components[0]
    );
    assert!(!dst
        .path()
        .join("agents/claude-store-demo-reader.toml")
        .exists());
}

#[test]
fn malformed_plugin_skill_retains_last_valid_generated_bundle() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("skills/good")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0"}"#,
    )
    .unwrap();
    let skill = plugin.join("skills/good/SKILL.md");
    fs::write(
        &skill,
        "---\nname: good\ndescription: Valid\n---\nOriginal.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    let initial = sync(&options).unwrap();
    let output = dst.path().join(
        "porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo/skills/good/SKILL.md",
    );
    assert!(
        output.is_file(),
        "component report: {:?}",
        initial.components[0]
    );
    let before = read(output.clone());

    fs::write(&skill, "malformed\n").unwrap();
    let report = sync(&options).unwrap();
    assert_eq!(read(output), before);
    assert!(report.components[0]
        .failed
        .iter()
        .any(|message| message.contains("no usable frontmatter")));
}

#[test]
fn plugin_component_path_traversal_is_rejected_without_writes() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0","skills":"../escape"}"#,
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let report = sync(&plugin_components_only(
        Agent::Claude,
        Agent::Codex,
        src.path(),
        dst.path(),
    ))
    .unwrap();
    assert!(report.components[0]
        .failed
        .iter()
        .any(|message| message.contains("must stay inside")));
    assert!(!dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo")
        .exists());
}

#[cfg(unix)]
#[test]
fn plugin_skill_symlink_is_rejected() {
    use std::os::unix::fs::symlink;

    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    let external = src.path().join("external");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("skills")).unwrap();
    fs::create_dir_all(&external).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        external.join("SKILL.md"),
        "---\nname: escaped\ndescription: Escaped\n---\nbody\n",
    )
    .unwrap();
    symlink(&external, plugin.join("skills/escaped")).unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let report = sync(&plugin_components_only(
        Agent::Claude,
        Agent::Codex,
        src.path(),
        dst.path(),
    ))
    .unwrap();
    assert!(report.components[0]
        .failed
        .iter()
        .any(|message| message.contains("symlinked skill")));
}

#[cfg(unix)]
#[test]
fn symlinked_codex_agents_root_is_rejected_without_external_writes() {
    use std::os::unix::fs::symlink;

    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("agents/reader.md"),
        "---\nname: reader\ndescription: Read\n---\nRead.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    symlink(external.path(), dst.path().join("agents")).unwrap();

    let report = sync(&plugin_components_only(
        Agent::Claude,
        Agent::Codex,
        src.path(),
        dst.path(),
    ))
    .unwrap();
    assert!(report.components[0]
        .errors
        .iter()
        .any(|message| message.contains("symlinked Codex agents directory")));
    assert_eq!(fs::read_dir(external.path()).unwrap().count(), 0);
}

#[test]
fn claude_plugin_root_skill_and_commands_lower_into_runnable_codex_layout() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("ensemble");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("commands")).unwrap();
    fs::create_dir_all(plugin.join("scripts")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"review-ensemble","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("SKILL.md"),
        "---\nname: review-ensemble\ndescription: Run an ensemble review for large pull requests. Auto-invoke on: ensemble review.\nallowed-tools: Read, Grep, Agent\n---\n# Review Ensemble\n\nUse `/review-ensemble` for code review. Run `${CLAUDE_PLUGIN_ROOT}/scripts/aggregate.sh` after the reviewers finish.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("commands/review-ensemble.md"),
        "---\nname: review-ensemble\ndescription: Review in parallel\nallowed-tools: Read, Agent\n---\nReview $ARGUMENTS and spawn the correctness reviewer.\n",
    )
    .unwrap();
    fs::write(plugin.join("scripts/aggregate.sh"), "#!/bin/sh\n").unwrap();
    fs::write(plugin.join(".env"), "API_TOKEN=literal\n").unwrap();
    fs::write(
        plugin.join("scripts/private.pem"),
        ["-----BEGIN PRIVATE ", "KEY-----\nsecret\n"].concat(),
    )
    .unwrap();
    fs::write(
        plugin.join("agents/correctness-reviewer.md"),
        "---\nname: correctness-reviewer\ndescription: Check correctness\ntools: Read, Grep\n---\nReview changed code.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "review-ensemble@deeperdive", &plugin);

    let options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    let first = sync(&options).unwrap();
    let component = &first.components[0];
    let bundle = dst.path().join(
        "porter-marketplaces/agent-porter-from-claude/plugins/claude-deeperdive-review-ensemble",
    );
    let skill = bundle.join("skills/review-ensemble");

    assert!(skill.join("SKILL.md").is_file());
    assert!(skill.join("commands/review-ensemble.md").is_file());
    assert!(skill.join("scripts/aggregate.sh").is_file());
    assert!(!skill.join(".env").exists());
    assert!(!skill.join("scripts/private.pem").exists());
    assert!(!bundle.join(".env").exists());
    assert!(!bundle.join("scripts/private.pem").exists());
    assert!(!bundle.join("SKILL.md").exists());
    assert!(!bundle.join("commands").exists());
    assert!(!bundle.join("agents").exists());
    let rendered = read(skill.join("SKILL.md"));
    assert!(rendered.contains("Auto-invoke on: ensemble review."));
    assert!(rendered.contains("Treat the directory containing this `SKILL.md`"));
    assert!(rendered.contains("set `fork_turns` to `\"none\"`"));
    assert!(rendered.contains("parallel `spawn_agent` calls"));
    assert!(rendered.contains("`$ARGUMENTS` and `$1`…`$9`"));
    assert!(rendered.contains("not the generated plugin root"));
    assert!(rendered.contains("point `CLAUDE_HOME` at a writable target-owned path"));
    assert!(rendered.contains("Newly created sidecars become discoverable"));
    assert!(rendered.contains(
        "`correctness-reviewer` → `claude-deeperdive-review-ensemble-correctness-reviewer`"
    ));
    assert!(component.pending_install.iter().any(|command| {
        command.contains("codex plugin marketplace add")
            && command.contains(
                "codex plugin add claude-deeperdive-review-ensemble@agent-porter-from-claude",
            )
            && !command.contains("codex plugin install")
    }));
    assert!(component
        .preserved_only
        .iter()
        .any(|message| message.contains("commands.frontmatter")));
    assert!(component
        .degraded
        .iter()
        .any(|message| message.contains("commands.arguments")));
    assert!(component
        .degraded
        .iter()
        .any(|message| message.contains("secret-like resource")));

    fs::write(
        dst.path().join("config.toml"),
        format!(
            "[plugins.generated]\npath = \"{}\"\nenabled = true\n",
            bundle.display()
        ),
    )
    .unwrap();
    sync(&options).unwrap();
    assert!(dst
        .path()
        .join("agents/claude-deeperdive-review-ensemble-correctness-reviewer.toml")
        .is_file());
}

#[test]
fn conflicting_agent_is_omitted_from_root_skill_delegation_map() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("ensemble");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("agents")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"review-ensemble","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("SKILL.md"),
        "---\nname: review-ensemble\ndescription: Review with agents\n---\nDelegate to correctness-reviewer.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("agents/correctness-reviewer.md"),
        "---\nname: correctness-reviewer\ndescription: Check correctness\n---\nReview.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "review-ensemble@deeperdive", &plugin);
    fs::create_dir_all(dst.path().join("agents")).unwrap();
    let sidecar = dst
        .path()
        .join("agents/claude-deeperdive-review-ensemble-correctness-reviewer.toml");
    fs::write(&sidecar, "name = \"native\"\n").unwrap();

    let report = sync(&plugin_components_only(
        Agent::Claude,
        Agent::Codex,
        src.path(),
        dst.path(),
    ))
    .unwrap();
    let rendered = read(dst.path().join(
        "porter-marketplaces/agent-porter-from-claude/plugins/claude-deeperdive-review-ensemble/skills/review-ensemble/SKILL.md",
    ));
    assert!(!rendered.contains(
        "`correctness-reviewer` → `claude-deeperdive-review-ensemble-correctness-reviewer`"
    ));
    assert!(rendered.contains("source agent has no mapping below"));
    assert_eq!(read(sidecar), "name = \"native\"\n");
    assert!(report.components[0]
        .conflicted
        .iter()
        .any(|message| message.contains("omitted from the generated delegation map")));
}

#[test]
fn missing_declared_plugin_component_retains_last_valid_bundle() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::create_dir_all(plugin.join("custom/good")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0","skills":"./custom"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("custom/good/SKILL.md"),
        "---\nname: good\ndescription: Valid\n---\nOriginal.\n",
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);
    let options = plugin_components_only(Agent::Claude, Agent::Codex, src.path(), dst.path());
    sync(&options).unwrap();
    let output = dst.path().join(
        "porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo/skills/good/SKILL.md",
    );
    let before = read(output.clone());

    fs::remove_dir_all(plugin.join("custom")).unwrap();
    let report = sync(&options).unwrap();

    assert_eq!(read(output), before);
    assert!(report.components[0]
        .failed
        .iter()
        .any(|message| message.contains("declared component path is missing")));
}

#[test]
fn missing_declared_plugin_component_blocks_first_bundle() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let plugin = src.path().join("demo");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo","version":"1.0.0","skills":"./missing"}"#,
    )
    .unwrap();
    install_claude_plugin(src.path(), "demo@store", &plugin);

    let report = sync(&plugin_components_only(
        Agent::Claude,
        Agent::Codex,
        src.path(),
        dst.path(),
    ))
    .unwrap();
    let bundle = dst
        .path()
        .join("porter-marketplaces/agent-porter-from-claude/plugins/claude-store-demo");
    assert!(!bundle.exists());
    assert!(report.components[0]
        .failed
        .iter()
        .any(|message| message.contains("no bundle was generated")));
    let catalog = read(
        dst.path()
            .join("porter-marketplaces/agent-porter-from-claude/.agents/plugins/marketplace.json"),
    );
    assert!(!catalog.contains("claude-store-demo"));
}
