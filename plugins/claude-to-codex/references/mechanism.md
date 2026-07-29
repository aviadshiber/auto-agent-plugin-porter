# claude-to-codex — mechanism, trust, markers, troubleshooting

## Native bundled hook and legacy fallback

Codex 0.145+ discovers this plugin's `hooks/hooks.json` and reviews its command
using native, hash-based trust. The bundled hook runs the full component
pipeline; changed hook content is deliberately re-reviewed by Codex. The porter
never writes a trust store or passes a bypass flag.

The older bootstrap remains a deprecated fallback for older Codex releases. It
only merges a porter-owned user hook and never replaces unrelated user hooks.

## Pipeline

```
Bundled SessionStart hook: hooks/hooks.json
  → scripts/porter-sync.sh --source claude --target codex
  → agent-porter sync (skills, plugins, user-hooks, user-mcp)

Every session after trust: the bundled hook runs the cached binary. New
generated plugins are catalogued in a porter-owned marketplace and must be
installed with the printed native command; later source changes refresh on the
following session.
```

Plugin components pass through a typed intermediate representation before they
are rendered. Discovery covers `skills/` and `agents/` plus string or string
array paths declared in the Claude manifest. Output always uses the canonical
Codex plugin `skills/` layout; source component directories are not retained as
inactive duplicates.

The deprecated fallback points at the **cached binary** (a stable path under
the plugin data dir), not at a versioned plugin script.

## Config-dir resolution (cross-platform)

| Agent | Env override | Default (macOS/Linux) | Default (Windows) |
|---|---|---|---|
| Claude | `CLAUDE_CONFIG_DIR` | `~/.claude` | `%USERPROFILE%\.claude` |
| Codex | `CODEX_HOME` | `~/.codex` | `%USERPROFILE%\.codex` |

## Identity marker

Every generated Codex mirror carries this in its SKILL.md frontmatter:

```yaml
metadata:
  ported_by: auto-agent-plugin-porter
  porter_version: <crate version>
  source_agent: claude
  source_name: <original skill dir name>
  render_hash: <sha-256 of the effective generated mirror inputs>
```

`render_hash` is the sole incremental fast-path key and covers the copied
files, body, translated policy, and compacted description. It is computed from
the same typed render plan used by the writer, so there is no separate hash
contract that can drift from generated output. A change beyond a compacted
description's visible prefix is a true no-op, while any effective output change
forces a rewrite. `ported_by` drives loop-safety (skip already-ported sources)
and non-clobber (never overwrite a Codex skill we did not create). A Claude
skill `foo` becomes the Codex skill `claude-foo`.

## Frontmatter translation

| Concept | Claude source | Codex mirror |
|---|---|---|
| identity | `name`, `description` | `name` (prefixed), `description` |
| auto-invocation off | `disable-model-invocation: true` | `agents/openai.yaml` → `policy.allow_implicit_invocation: false` |
| body + `references/` etc. | copied verbatim | copied verbatim |

`agents/openai.yaml` is optional and is emitted only for the non-default
auto-invocation-off case. Ordinary Codex mirrors use `SKILL.md` alone. Keeping
this metadata sparse reduces the number of files Codex opens concurrently when
it hot-reloads a large user skill collection.

Codex exposes complete skill entries under a dynamic percentage of the active
model context. The porter cannot observe that model, context window, or the
native/plugin skills sharing the allocation from a session hook. It therefore
uses a best-effort 8,000-character **soft target for generated, implicitly
invokable descriptions**, configurable with the positive-integer environment variable
`AGENT_PORTER_CODEX_DESCRIPTION_TARGET_CHARS`. This reduces pressure but does
not guarantee that Codex will avoid its own shortening warning. Manual-only
skills are excluded because Codex does not put them in the implicit-discovery
catalog.

The target is distributed fairly: short descriptions keep their full text,
while longer descriptions receive equal remaining shares. At least one
model-visible character is retained per valid skill, so a corpus larger than
the configured target may exceed that soft target. If a source is malformed,
the description size of its retained porter-owned mirror is reserved before
allocating the rest. The compacted description participates in `render_hash`,
so adding or removing a source skill updates only existing mirrors whose
effective allocation changes. When sync writes a compacted mirror, it reports
how many compacted mirrors were written now plus the current corpus-wide
shortened count, before/after totals, soft target, and retained malformed-mirror
characters; ordinary no-op session starts remain quiet.

## Troubleshooting

- **Nothing syncs after install** — you must run the bootstrap once (see
  SKILL.md), then approve the hook when Codex prompts.
- **"Rust toolchain not found"** — install from <https://rustup.rs> and re-run
  the bootstrap.
- **Hook not firing** — confirm `~/.codex/hooks.json` has a `SessionStart` entry
  whose command ends in `--source claude --target codex`, and that you approved
  the trust prompt.
- **After a plugin upgrade** — re-run the bootstrap to rebuild + refresh.
- **Codex reports `Too many open files` or shortened skill descriptions after
  upgrading from an earlier release** — run the bootstrap again so porter `0.2.0+`
  rebuilds the mirrors with sparse Codex metadata and budgeted descriptions,
  then restart Codex once. If Codex still shortens the complete catalog, lower
  `AGENT_PORTER_CODEX_DESCRIPTION_TARGET_CHARS` and bootstrap again.
- **Remove the hook** — edit `~/.codex/hooks.json` and delete the porter
  `SessionStart` entry.

## Components and compatibility

`sync` defaults to `skills,plugins,user-hooks,user-mcp`; restrict it with
`--components` or inspect available state with `doctor --json`. Source plugins
must be explicit installed/enabled entries, never merely cache files. The
compiler excludes symlinks and source manifests, creates target-native
manifests plus `.agent-porter.json` provenance, and publishes its catalogue
only after complete staged bundles are in place.

Only shared command-hook events and command handlers are portable. MCP stdio,
HTTP/streamable HTTP and environment references are retained; literal secret
values and unsupported transports are omitted with a degradation report.

### Plugin skill lowering

- Preserve identity, description, Markdown body, `references/`, `scripts/`,
  `assets/`, license, compatibility, and safe metadata.
- Combine Claude `when_to_use` with the target description.
- Map `disable-model-invocation: true` to
  `agents/openai.yaml` → `policy.allow_implicit_invocation: false`.
- Keep Claude-only invocation, arguments, tools, hooks, model/context, UI, and
  dependency fields in `.agent-porter.json` provenance. They are reported as
  translated, preserved-only, or unsupported.
- Preserve dynamic substitutions verbatim and warn; never guess a replacement.
- A legacy plugin-root `SKILL.md` is lowered into `skills/<name>/SKILL.md`.
  Root `commands/*.md` files become progressive-disclosure resources of that
  skill instead of inactive top-level command components. `$ARGUMENTS` and
  positional placeholders refer to the current request; command tool
  frontmatter is advisory and reported as such.
- Secret-like metadata and resource files (`.env`, private keys, credential
  stores) are excluded with a degradation report.

### Claude agent sidecars

Codex plugins do not currently expose an agent component, so Claude agents are
managed sidecars under `$CODEX_HOME/agents/`. They remain pending until the
corresponding generated plugin is installed and enabled. Stable names follow
`claude-<marketplace>-<plugin>-<agent>.toml`; each file has ownership, source,
porter-version, and render-hash comments, with detailed provenance in
`agents/.agent-porter-sidecars.json`.

The printed Codex command first registers the generated local marketplace and
then installs the plugin:

```bash
codex plugin marketplace add "<generated-marketplace>" &&
  codex plugin add <plugin>@agent-porter-from-claude
```

The Markdown body becomes `developer_instructions`. The source description and
common `low`/`medium`/`high` reasoning effort are mapped. Explicit Claude model
families map through researched capability tiers: Haiku → GPT-5.6 Luna (fast),
Sonnet → GPT-5.6 Terra (balanced), and Opus → GPT-5.6 Sol (frontier). `inherit`
remains inheritance. Unknown model families omit the Codex `model` field and
warn rather than making a speculative substitution. Claude `tools`
allowlists and `disallowedTools` denylists map to Codex controls where the
target can preserve their enforcement strength:

- read-only built-ins (`Read`, `Grep`, `Glob`, `LSP`, and optional web tools)
  map to `sandbox_mode = "read-only"`;
- an omitted or denied `WebSearch` maps to `web_search = "disabled"`. A
  `WebFetch`-only source policy is narrowed because Codex does not expose fetch
  separately from search;
- omission or bare denial of `Agent`/`Task` maps to
  `[agents] enabled = false`; scoped rules such as `Agent(worker)` keep the
  capability enabled and remain advisory because Codex cannot express the
  narrower agent-type scope;
- `mcp__<server>__<tool>` entries map to agent-scoped
  `[mcp_servers.<server>] enabled_tools` or `disabled_tools` only when the source
  plugin bundles a safe standalone stdio or HTTP definition. A source
  `mcp__<server>__*` allow means all tools on that server and therefore emits no
  literal `"*"` entry. Environment references are forwarded without copying
  values; literal credentials (including command arguments, headers, and
  encoded URL query keys), unsupported transports, symlinked configuration,
  dynamic or relative launch paths, and unbundled/global servers remain
  advisory with their rejection reason.

Codex custom agents inherit parent `mcp_servers` when the sidecar omits them and
there is no supported per-agent operation that clears all unlisted servers.
Per-server controls are therefore useful narrowing but never proof that the
complete Claude MCP allowlist is enforced. Codex also has no generic per-agent
allowlist for remaining built-in tool names. Every unrepresentable distinction
is retained in provenance and appended to the developer instructions as a
binding compatibility advisory. A parent turn's live permission overrides can
supersede custom-agent sandbox defaults.

#### Model mapping configuration

The defaults are versioned data in `porter/default-model-mappings.json`, with
the research date and primary evidence URLs alongside both direction tables.
They pair provider tiers, not raw benchmark scores: Anthropic documents Haiku
as fast, Sonnet as the capability/speed balance, and Opus as highest-capability;
OpenAI documents Luna as efficient/high-volume, Terra as balanced, and Sol as
frontier.

Users may add exact IDs or replace family mappings in
`$CODEX_HOME/agent-porter-models.json`. `--model-map FILE` takes precedence,
followed by `AGENT_PORTER_MODEL_MAP`; both are strict paths. The schema is:

```json
{
  "schema_version": 1,
  "extends_defaults": true,
  "claude_to_codex": {
    "claude-sonnet-6": { "target": "gpt-6-terra", "tier": "balanced" },
    "haiku": "gpt-6-luna"
  },
  "codex_to_claude": {
    "gpt-6-terra": { "target": "sonnet", "tier": "balanced" }
  }
}
```

Exact, case-insensitive IDs win over family segments. `extends_defaults: false`
disables fallback to bundled mappings. Identifiers are restricted to safe model
ID characters and 128 bytes; the file must be regular, non-symlinked, valid
JSON, schema version 1, and at most 1 MiB. Invalid configuration stops the
plugin-component pass before the agent directory or generated marketplace is
created. The mapping decision—including tier, matched key, source and target
IDs, and default-versus-user origin—is included in component and sidecar
provenance and therefore participates in render hashes.

Writes are atomic and hash-gated. Ownership requires both the TOML marker and a
matching registry record; marker-only files, symlinked agent roots, and
canonical-name conflicts are rejected. Conflicting agents are omitted from
root-skill delegation maps so the workflow cannot invoke an unrelated native
agent. Codex discovers custom agents at session startup, so a sidecar first
created by the session-start hook becomes callable in the next session. Root
skill portability notes make that restart boundary explicit. They also direct
preserved command scripts that write through `CLAUDE_HOME` to a writable
target-owned temporary path, preventing a Codex run from falling back to
`~/.claude`. Before updating an active plugin, the porter snapshots its sidecars and
retains the previous bundle; any sidecar write failure restores both and keeps
the previous catalog entry. Sidecars are pruned when either the source plugin
or generated installed plugin is removed/disabled. `--dry-run` reports the
same plan without writing or pruning.
