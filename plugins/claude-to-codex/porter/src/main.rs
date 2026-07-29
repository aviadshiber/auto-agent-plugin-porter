//! agent-porter CLI — a thin shell over the `agent_porter` library.
//!
//! Subcommands:
//!   sync --source <a> --target <b> [--source-dir D] [--target-dir D]
//!        [--dry-run] [--no-prune] [--quiet]
//!   install-codex-hook [--codex-home D] [--porter-bin P] [--dry-run]
//!   doctor
//!
//! `sync` is the hot path run at every session start: it exits 0 even when
//! individual skills fail to port (a session must not be blocked by one bad
//! skill), reporting failures on stderr.

use agent_porter::agent::Agent;
use agent_porter::components::Components;
use agent_porter::hooks::{self, InstallOptions};
use agent_porter::sync::{self, SyncOptions};
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("agent-porter: error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> agent_porter::Result<ExitCode> {
    match args.first().map(String::as_str) {
        Some("sync") => cmd_sync(&args[1..]),
        Some("install-codex-hook") => cmd_install_codex_hook(&args[1..]),
        Some("doctor") => cmd_doctor(&args[1..]),
        Some("--version") | Some("-V") => {
            println!("agent-porter {}", agent_porter::PORTER_VERSION);
            Ok(ExitCode::SUCCESS)
        }
        Some("--help") | Some("-h") | Some("help") | None => {
            print_help();
            Ok(ExitCode::SUCCESS)
        }
        Some(other) => {
            eprintln!("agent-porter: unknown command {other:?}\n");
            print_help();
            Ok(ExitCode::FAILURE)
        }
    }
}

fn cmd_sync(args: &[String]) -> agent_porter::Result<ExitCode> {
    let source = Agent::parse(&require_opt(args, "source")?)?;
    let target = Agent::parse(&require_opt(args, "target")?)?;
    if source == target {
        return Err("--source and --target must be different agents".into());
    }

    let source_dir = match get_opt(args, "source-dir") {
        Some(d) => PathBuf::from(d),
        None => source.config_dir()?,
    };
    let target_dir = match get_opt(args, "target-dir") {
        Some(d) => PathBuf::from(d),
        None => target.config_dir()?,
    };

    let opts = SyncOptions {
        source,
        target,
        source_dir,
        target_dir,
        dry_run: has_flag(args, "dry-run"),
        prune: !has_flag(args, "no-prune"),
        components: match get_opt(args, "components") {
            Some(list) => {
                Components::parse(&list).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?
            }
            None => Components::all(),
        },
        plugin_refresh: !has_flag(args, "no-plugin-refresh"),
        model_mapping_file: model_mapping_file(args, std::env::var("AGENT_PORTER_MODEL_MAP").ok()),
        native_skill_roots: native_skill_roots(args),
    };

    let report = sync::sync(&opts)?;

    if !has_flag(args, "quiet") {
        eprintln!("{}", report.summary(source, target));
        if let Some(notice) = report.description_compaction_notice() {
            eprintln!("{notice}");
        }
    }
    for e in &report.errors {
        eprintln!("agent-porter: warning: {e}");
    }
    for warning in &report.native_inventory_warnings {
        eprintln!("agent-porter: warning: {warning}");
    }
    for skipped in &report.skipped_native_skill {
        eprintln!("agent-porter: warning: skipped skill {skipped}");
    }
    for pruned in &report.pruned_native_skill {
        let action = if opts.dry_run {
            "would prune generated skill"
        } else {
            "pruned generated skill"
        };
        eprintln!("agent-porter: warning: {action} {pruned}");
    }
    for component in &report.components {
        for install in &component.pending_install {
            eprintln!("agent-porter: install: {install}");
        }
        for pending in &component.pending {
            eprintln!("agent-porter: pending: {pending}");
        }
        for degraded in &component.degraded {
            eprintln!("agent-porter: warning: degraded {degraded}");
        }
        for preserved in &component.preserved_only {
            eprintln!("agent-porter: warning: preserved-only {preserved}");
        }
        for conflicted in &component.conflicted {
            eprintln!("agent-porter: warning: conflicted {conflicted}");
        }
        for failed in &component.failed {
            eprintln!("agent-porter: warning: {failed}");
        }
        for warning in &component.native_inventory_warnings {
            eprintln!("agent-porter: warning: {warning}");
        }
        for skipped in &component.skipped_native_plugin {
            eprintln!("agent-porter: warning: skipped plugin {skipped}");
        }
        for pruned in &component.pruned_native_plugin {
            let action = if opts.dry_run {
                "would prune generated plugin"
            } else {
                "pruned generated plugin"
            };
            eprintln!("agent-porter: warning: {action} {pruned}");
        }
    }
    // Session-start resilience: never fail the session on per-skill errors.
    Ok(ExitCode::SUCCESS)
}

fn cmd_install_codex_hook(args: &[String]) -> agent_porter::Result<ExitCode> {
    let codex_home = match get_opt(args, "codex-home") {
        Some(d) => PathBuf::from(d),
        None => Agent::Codex.config_dir()?,
    };
    let porter_bin = match get_opt(args, "porter-bin") {
        Some(p) => p,
        None => std::env::current_exe()?.to_string_lossy().into_owned(),
    };

    let outcome = hooks::install_codex_session_hook(&InstallOptions {
        codex_home: codex_home.clone(),
        porter_bin,
        dry_run: has_flag(args, "dry-run"),
    })?;

    println!(
        "install-codex-hook: {:?} → {}",
        outcome,
        codex_home.join("hooks.json").display()
    );
    println!(
        "Note: Codex requires you to trust this hook once (it will prompt on the \
         next session, or run `codex` and approve). The porter never bypasses \
         hook trust."
    );
    Ok(ExitCode::SUCCESS)
}

fn cmd_doctor(args: &[String]) -> agent_porter::Result<ExitCode> {
    let mut rows = Vec::new();
    for a in [Agent::Claude, Agent::Codex] {
        match a.config_dir() {
            Ok(d) => rows.push(serde_json::json!({"agent":a.as_str(),"config":d,"skills_present":d.join("skills").is_dir(),"plugins_state_present":d.join("plugins/installed_plugins.json").is_file() || d.join("installed_plugins.json").is_file(),"hooks_present":d.join("hooks.json").is_file(),"mcp_present":d.join(".mcp.json").is_file() })),
            Err(e) => rows.push(serde_json::json!({"agent":a.as_str(),"error":e})),
        }
    }
    if has_flag(args, "json") {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &serde_json::json!({"porter_version":agent_porter::PORTER_VERSION,"components":["skills","plugins","user-hooks","user-mcp"],"agents":rows})
            )?
        );
    } else {
        println!("agent-porter {}", agent_porter::PORTER_VERSION);
        for row in rows {
            println!("  {}", row);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_help() {
    println!(
        "agent-porter {} — port skills between Claude Code and OpenAI Codex CLI\n\
         \n\
         USAGE:\n\
         \x20 agent-porter sync --source <claude|codex> --target <claude|codex> [options]\n\
         \x20 agent-porter install-codex-hook [--codex-home DIR] [--porter-bin PATH] [--dry-run]\n\
         \x20 agent-porter doctor [--json]\n\
         \n\
         SYNC OPTIONS:\n\
         \x20 --source-dir DIR   override the source agent config dir (default: resolved from env)\n\
         \x20 --target-dir DIR   override the target agent config dir\n\
         \x20 --dry-run          compute the plan, write nothing\n\
         \x20 --no-prune         keep mirrors whose source skill was deleted\n\
         \x20 --components LIST  comma-separated: skills,plugins,user-hooks,user-mcp\n\
         \x20 --no-plugin-refresh  catalogue generated plugins without refresh requests\n\
         \x20 --model-map FILE  override model-tier mappings (default: target config/agent-porter-models.json)\n\
         \x20 AGENT_PORTER_MODEL_MAP  environment equivalent of --model-map\n\
         \x20 --native-skill-root DIR  active target-native skill root (repeatable)\n\
         \x20 AGENT_PORTER_NATIVE_SKILL_ROOTS  platform-separated native skill roots\n\
         \x20 --quiet            suppress the summary line",
        agent_porter::PORTER_VERSION
    );
}

fn native_skill_roots(args: &[String]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--native-skill-root" {
            if let Some(path) = it.next() {
                roots.push(PathBuf::from(path));
            }
        } else if let Some(path) = arg.strip_prefix("--native-skill-root=") {
            roots.push(PathBuf::from(path));
        }
    }
    if let Some(paths) = std::env::var_os("AGENT_PORTER_NATIVE_SKILL_ROOTS") {
        roots.extend(std::env::split_paths(&paths));
    }
    roots
}

// ── tiny arg helpers (no external CLI dep → faster first build) ──

fn get_opt(args: &[String], name: &str) -> Option<String> {
    let long = format!("--{name}");
    let eq = format!("--{name}=");
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == &long {
            return it.next().cloned();
        }
        if let Some(v) = a.strip_prefix(&eq) {
            return Some(v.to_string());
        }
    }
    None
}

fn require_opt(args: &[String], name: &str) -> agent_porter::Result<String> {
    get_opt(args, name).ok_or_else(|| format!("--{name} is required").into())
}

fn has_flag(args: &[String], name: &str) -> bool {
    let long = format!("--{name}");
    args.iter().any(|a| a == &long)
}

fn model_mapping_file(args: &[String], environment: Option<String>) -> Option<PathBuf> {
    get_opt(args, "model-map")
        .or(environment)
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn get_opt_space_and_equals_forms() {
        let a = args(&["--source", "codex", "--target=claude"]);
        assert_eq!(get_opt(&a, "source").as_deref(), Some("codex"));
        assert_eq!(get_opt(&a, "target").as_deref(), Some("claude"));
        assert_eq!(get_opt(&a, "missing"), None);
    }

    #[test]
    fn has_flag_matches_exact_long() {
        let a = args(&["--dry-run", "--source", "codex"]);
        assert!(has_flag(&a, "dry-run"));
        assert!(!has_flag(&a, "no-prune"));
    }

    #[test]
    fn require_opt_errors_when_absent() {
        assert!(require_opt(&args(&["--target", "claude"]), "source").is_err());
        assert!(require_opt(&args(&["--source", "codex"]), "source").is_ok());
    }

    #[test]
    fn model_mapping_file_prefers_cli_then_environment_then_default_discovery() {
        assert_eq!(
            model_mapping_file(
                &args(&["--model-map", "/cli/models.json"]),
                Some("/env/models.json".into()),
            ),
            Some(PathBuf::from("/cli/models.json"))
        );
        assert_eq!(
            model_mapping_file(&args(&[]), Some("/env/models.json".into())),
            Some(PathBuf::from("/env/models.json"))
        );
        assert_eq!(model_mapping_file(&args(&[]), None), None);
    }
}
