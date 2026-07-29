# codex-to-claude — mechanism, markers, troubleshooting

## Pipeline

```
Claude SessionStart hook  (hooks/hooks.json)
  → bash scripts/porter-sync.sh --source codex --target claude
      → scripts/porter-build.sh   (ensure the binary is built + cached)
          → cargo build --release   (ONLY on first run or crate-source change)
      → <data>/bin/agent-porter sync --source codex --target claude
```

`<data>` is the first set of `CLAUDE_PLUGIN_DATA`, `PLUGIN_DATA`,
`XDG_CACHE_HOME`, or `$HOME/.cache`, plus `/auto-agent-plugin-porter`. The plugin
install directory itself is treated as read-only, so the binary is never built
there.

## Config-dir resolution (cross-platform)

| Agent | Env override | Default (macOS/Linux) | Default (Windows) |
|---|---|---|---|
| Claude | `CLAUDE_CONFIG_DIR` | `~/.claude` | `%USERPROFILE%\.claude` |
| Codex | `CODEX_HOME` | `~/.codex` | `%USERPROFILE%\.codex` |

Skills are read from `<config>/skills/<name>/SKILL.md`.

## Identity marker

Every generated mirror carries this in its SKILL.md frontmatter:

```yaml
metadata:
  ported_by: auto-agent-plugin-porter
  porter_version: <crate version>
  source_agent: codex
  source_name: <original skill dir name>
  render_hash: <sha-256 of the effective generated mirror inputs>
```

- **`render_hash`** drives the incremental fast path: unchanged effective
  generated output → skip. It covers the canonical generated frontmatter,
  translated policy, body, and copied files in one source-tree pass.
- **`ported_by`** drives loop-safety and non-clobber: the enumerator skips any
  *source* carrying it (so a claude→codex mirror is never re-ported), and the
  writer refuses to overwrite a *target* that lacks it (so your own skills are
  safe).

## Naming

A Codex skill `foo` becomes the Claude skill `codex-foo` (invoked `/codex-foo`).
The prefix guarantees no collision with a native Claude `foo` and makes the
provenance obvious.

## Frontmatter translation

| Concept | Codex source | Claude mirror |
|---|---|---|
| identity | `name`, `description` | `name` (prefixed), `description` |
| auto-invocation off | `agents/openai.yaml` → `policy.allow_implicit_invocation: false` (or `disable-model-invocation: true`) | `disable-model-invocation: true` |
| portable `allowed-tools` | preserved when present | preserved as `allowed-tools` |
| `agents/openai.yaml` UI/tool dependencies | target-specific | retained in `.agent-porter.json` provenance; not misrepresented as a Claude allowlist |
| body + `references/` etc. | copied verbatim | copied verbatim |

## Model mapping contract

The shared resolver is intentionally bidirectional. Its researched reverse
defaults are GPT-5.6 Luna → Claude `haiku` (fast), Terra → `sonnet` (balanced),
and Sol → `opus` (frontier). User mappings use the same schema shown in the
Claude→Codex mechanism guide and may be loaded from
`$CLAUDE_CONFIG_DIR/agent-porter-models.json`, `AGENT_PORTER_MODEL_MAP`, or
`--model-map`.

Codex's documented plugin schema does not currently expose an agent component,
so this release does not fabricate a reverse plugin-agent file merely to apply
the model field. The reverse resolver, validation, precedence, and provenance
contract are tested now and can be consumed by a future documented Codex agent
emitter without changing the IR or configuration format.

## Troubleshooting

- **"Rust toolchain not found"** — install from <https://rustup.rs>, then start a
  new session (or run the manual command in SKILL.md).
- **A skill didn't appear** — confirm it lives at `~/.codex/skills/<name>/SKILL.md`
  with valid `---`-fenced frontmatter. Run the `--dry-run` manual command to see
  the plan and any per-skill warnings.
- **Force a full rebuild of the binary** — delete
  `<data>/auto-agent-plugin-porter/bin/` and start a new session.
- **Stop a skill from being ported** — delete it in Codex (its mirror is pruned),
  or move it out of `~/.codex/skills/`.
- **A mirror you edited reverted** — expected: mirrors are generated. Edit the
  Codex source instead.

## Scope (this release)

- Ports user-level skills and compiles skills from explicitly installed,
  enabled Codex plugins. Both default and manifest-declared skill paths are
  normalized into the generated Claude plugin's canonical `skills/` layout.
- Preserves the portable `SKILL.md` core, license/compatibility/safe metadata,
  and progressive-disclosure files. Codex
  `policy.allow_implicit_invocation: false` maps to Claude
  `disable-model-invocation: true`.
- Records target-specific and unknown fields in `.agent-porter.json`
  provenance, with translated, preserved-only, unsupported, conflicted,
  pending, and failed compatibility reporting.
- Excludes literal secret-like metadata and credential resource files instead
  of duplicating them into the generated marketplace; environment references
  remain portable.
- Codex plugins have no documented bundled-agent component to lower in this
  direction. Shared command hooks and safe MCP subsets continue through the
  existing component compiler; the skill/agent IR does not redundantly parse
  Claude-agent MCP declarations during Codex → Claude conversion.
