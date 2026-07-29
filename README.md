# auto-agent-plugin-porter

**Author a skill once — use it in both Claude Code and OpenAI Codex CLI.**

This marketplace ships two porter plugins that keep user skills and installed
plugin components in sync across both CLIs automatically, from a single source
of truth, with no duplicate authoring:

| Plugin | Install it in… | On session start it… |
|---|---|---|
| **`codex-to-claude`** | Claude Code | mirrors your **Codex** skills into Claude |
| **`claude-to-codex`** | OpenAI Codex CLI | mirrors your **Claude** skills into Codex |

Each porter runs the *other* agent's skills into the one you're using, so you
edit a skill in one place and it shows up natively in both. You typically install
only the porter for the agent you use most (or both, one in each CLI — the sync
is loop-safe, see below).

## Install

**Claude Code** — bring your Codex skills in:

```
/plugin marketplace add aviadshiber/auto-agent-plugin-porter
/plugin install codex-to-claude@auto-agent-plugin-porter
```

**OpenAI Codex CLI** — bring your Claude skills in:

```
codex plugin marketplace add aviadshiber/auto-agent-plugin-porter
codex plugin add claude-to-codex@auto-agent-plugin-porter
```

Codex discovers the bundled session-start hook and reviews it using its native
hash-based trust flow. Newly generated ported plugins are only catalogued: the
porter prints the exact `codex plugin install …` command for your review.

## Two things to know before you install

1. **The Rust toolchain is required.** The porter is a small Rust binary that
   runs at every session start, so it must be fast — it is built **once** on
   first run (cached thereafter; the steady-state path never invokes `cargo`).
   Install from <https://rustup.rs>. If Rust is missing, the porter prints a note
   and exits cleanly — your session is never blocked.
2. **Hooks retain native trust.** Codex reviews the bundled hook by content
   hash; the porter never writes a trust store. Legacy user-level porter hooks
   remain supported as a deprecated fallback and never replace unrelated hooks.

## How it works

Each porter runs `agent-porter sync --source <a> --target <b>` at session start.
For every user skill in the source agent (`<config>/skills/<name>/`) it writes a
mirror into the target agent, translating the frontmatter to the target's
dialect (Claude `disable-model-invocation` ⇄ Codex
`agents/openai.yaml: policy.allow_implicit_invocation`) and copying the rest of
the skill directory verbatim. Codex metadata is sparse by design: ordinary
skills need only `SKILL.md`; `agents/openai.yaml` is emitted only when it must
carry a non-default invocation policy. Generated, implicitly invokable Codex
descriptions share an 8,000-character soft target, distributed fairly across
the mirrored discovery corpus, to reduce pressure on Codex's dynamic
skills-context allocation. Manual-only skills are excluded because Codex does
not expose them for implicit discovery. This is not a guarantee: Codex budgets
the complete active skill catalog as a percentage of the current model context,
which the session hook cannot observe. Override the porter target with
`AGENT_PORTER_CODEX_DESCRIPTION_TARGET_CHARS`.

Installed, enabled plugins are compiled rather than copied. The compiler
discovers default and manifest-declared skill paths, preserves the portable
`SKILL.md` core plus progressive-disclosure files, lowers invocation policy to
the target dialect, and records source-only extensions as compatibility
provenance. Claude `when_to_use` text is folded into the target description;
unsupported runtime substitutions are preserved verbatim with a warning.
Legacy Claude plugins that expose a root `SKILL.md` plus `commands/` are
normalized into one canonical Codex skill. Command files remain
progressive-disclosure resources, with Claude argument placeholders interpreted
from the current request and command permissions reported as advisory.

Claude plugin agents have no Codex plugin-manifest equivalent. For a generated
Codex plugin they are therefore reported as pending until that plugin is
installed and enabled through Codex's native flow. The next sync creates owned
sidecars under `$CODEX_HOME/agents/` named
`claude-<marketplace>-<plugin>-<agent>.toml`. Common reasoning effort values
are lowered. Explicit model selections map by durable capability tier:
Claude Haiku → GPT-5.6 Luna (fast), Sonnet → Terra (balanced), and Opus → Sol
(frontier). Unknown model families still inherit the Codex parent/default and
produce a degradation warning instead of guessing.
Claude `tools` allowlists and `disallowedTools` denylists use enforceable Codex
equivalents where available: read-only sandboxing, disabled web search, disabled
recursive subagents, and per-server MCP `enabled_tools`/`disabled_tools` when
the source plugin bundles a safe standalone server definition. Scoped Claude
rules remain advisory when Codex cannot express their scope. Codex custom
agents also inherit parent MCP servers and cannot clear unlisted servers, so
the porter never reports the complete Claude MCP allowlist as enforced.
Remaining distinctions are preserved in provenance and appended as binding
advisory instructions. Parent live permission overrides can still supersede
sidecar defaults. Sidecars are hash-gated, atomic,
non-clobbering, and pruned when their source plugin is removed or disabled.
Activation requires the exact generated marketplace path; sidecar updates and
pruning require matching ownership-registry provenance, not a forgeable file
comment alone. Because Codex discovers custom-agent roles at session startup,
sidecars created by a session-start sync become callable in the next session.
Preserved Claude workflows that write through `CLAUDE_HOME` are redirected by
their portability guidance to a writable target-owned temporary path rather
than falling back to `~/.claude`.

Model routing is data-driven and bidirectional. The researched defaults live in
`porter/default-model-mappings.json`; the reverse table maps Luna → `haiku`,
Terra → `sonnet`, and Sol → `opus`. To add a newer exact model ID or replace a
family default without rebuilding the porter, create
`agent-porter-models.json` in the target config directory (`$CODEX_HOME` for a
Claude→Codex run, `$CLAUDE_CONFIG_DIR` for Codex→Claude), set
`AGENT_PORTER_MODEL_MAP`, or pass `--model-map`:

```json
{
  "schema_version": 1,
  "extends_defaults": true,
  "claude_to_codex": {
    "claude-sonnet-6": { "target": "gpt-6-terra", "tier": "balanced" }
  },
  "codex_to_claude": {
    "gpt-6-terra": { "target": "sonnet", "tier": "balanced" }
  }
}
```

Exact identifiers take precedence over family keys. Each decision records the
source ID, target ID, capability tier, matched key, and whether it came from
the researched default or a user override. Set `extends_defaults` to `false`
for an allowlist-style replacement. Malformed, symlinked, oversized, or unsafe
mapping files fail the plugin-component pass before bundle or sidecar writes.

The sync is safe by construction:

- **One-way & generated.** The mirror is a build artifact — never hand-edit it;
  edit the source skill and let the next session re-sync.
- **Hash-gated.** A skill is rewritten only when its effective generated output
  changes. The render hash covers copied files, the body, translated policy,
  model-routing decisions, and the budgeted description. Adding or removing a
  sibling skill therefore
  re-renders only mirrors whose fair share changed, while an edit beyond an
  already-compacted description prefix remains a true no-op.
- **Loop-safe.** Every mirror carries a `metadata.ported_by` marker; the porter
  skips any source already carrying it, so installing *both* directions never
  creates an A→B→A duplicate spiral.
- **Non-destructive.** The porter never overwrites a skill it did not create;
  your own hand-authored skills are untouched. Mirrors are namespaced with a
  `codex-` / `claude-` prefix so they cannot collide.
- **Self-pruning.** Delete a source skill and its mirror is removed next sync.
- **Cross-platform.** Config dirs are resolved from `CLAUDE_CONFIG_DIR` /
  `CODEX_HOME` (falling back to `~/.claude` / `~/.codex`, or `%USERPROFILE%` on
  Windows).

After upgrading from an earlier release, run the `claude-to-codex` bootstrap
once more. The `0.2.0` porter re-renders existing mirrors with sparse Codex
metadata, a single output-derived hash, and configurable compacted
descriptions, reducing file-descriptor and skills-context pressure when Codex
reloads a large skill collection. When compaction causes mirror writes, the
sync warns with the number of compacted mirrors written now plus the current
corpus-wide shortened count, before/after character totals, soft target, and
any budget retained for malformed sources; unchanged session starts stay quiet.

## Scope of this release

The default pipeline reconciles `skills`, enabled installed `plugins`,
`user-hooks`, and `user-mcp`. Generated plugins live in a porter-owned local
marketplace under the target config directory; source registries are never
modified. Compatibility reports classify translated, pending, preserved-only,
conflicted, degraded, and failed components. Unsupported-but-valid metadata
does not block a plugin; a malformed required component leaves the last valid
generated bundle in place.
- Windows: the Rust binary and PowerShell wrappers are cross-platform; the
  Claude hook wiring is verified on macOS/Linux and uses the bash wrapper (Git
  Bash on Windows).

## For contributors

This is a **dual-target marketplace**: every plugin is authored once as a
tool-agnostic IR (`registry/plugins.json`) and compiled into per-target
artifacts for both CLIs. The Rust porter lives once at `porter/` and is vendored
into each plugin by `scripts/sync-porter.sh`. See [`AGENTS.md`](AGENTS.md) for
the full contributor guide, and the per-plugin `references/mechanism.md` for the
porter internals. CI (`.github/workflows/ci.yml`) runs the marketplace gates
plus the Rust gates (`fmt`, `clippy -D warnings`, `test`, `build`), and requires
a lockstep marketplace/plugin/crate version bump whenever canonical `porter/`
sources change.

## License

MIT — see [`LICENSE`](LICENSE).
