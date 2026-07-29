---
name: claude-to-codex
description: "Mirror Claude Code skills and enabled plugin components into OpenAI Codex CLI, including managed sidecars for Claude plugin agents after native plugin enablement. Use to set up Claude→Codex porting, after changing a Claude skill/plugin/agent, to inspect compatibility degradation, force a re-sync, or troubleshoot. Requires the Rust toolchain. Auto-invoke on: claude skills missing in codex, port claude to codex, sync claude skills, claude plugin agent, agent porter bootstrap."
allowed-tools: Bash, Read
metadata:
  compatibility:
    - codex-cli
---

# claude-to-codex

Bring your **Claude Code** skills into **OpenAI Codex CLI** automatically. Author
a skill once in Claude; this plugin mirrors it into Codex so it is available
natively here — no second copy to maintain.

## How it works (and why it needs a one-time bootstrap)

Unlike Claude, the current Codex CLI does not load a session-start hook shipped
inside a plugin manifest, and it gates all hooks behind explicit user trust. So
enabling this is a **one-time bootstrap** that you run once:

1. Builds the `agent-porter` Rust binary (cached under the plugin data dir).
2. Registers a **user-level** `SessionStart` hook in `~/.codex/hooks.json` that
   runs the porter every session. The write is **merge-safe** — it never touches
   your other hooks.
3. Runs an initial sync so your Claude skills appear immediately.

**Codex will then ask you to _trust_ the new hook once** (on the next session, or
run `codex` and approve). This prompt is by design — the porter never bypasses
Codex's hook-trust mechanism. After that, syncing is automatic.

## Run the bootstrap

Ask the agent to run the bundled bootstrap script. If the plugin root is exposed
as `$CODEX_PLUGIN_ROOT`/`$PLUGIN_ROOT`, use it; otherwise discover the script:

```bash
BOOT="$(find "${CODEX_HOME:-$HOME/.codex}/plugins" -name porter-bootstrap.sh -path '*claude-to-codex*' 2>/dev/null | head -1)"
bash "$BOOT"
```

(On Windows, run `porter-bootstrap.ps1` the same way.)

## What the sync does

For each user skill in Claude (`$CLAUDE_CONFIG_DIR/skills/<name>/`, default
`~/.claude`), it writes a mirror into your Codex skills directory
(`$CODEX_HOME/skills`, default `~/.codex`) as `claude-<name>/` — the whole skill
directory, with the frontmatter translated to Codex's dialect. An optional
`agents/openai.yaml` is generated only when needed to preserve a non-default
invocation policy (Claude's `disable-model-invocation` becomes
`policy.allow_implicit_invocation: false`).
For large collections, implicitly invokable generated descriptions share a fair
8,000-character soft target to reduce pressure on Codex's dynamic
skills-context allocation; manual-only skills do not consume it. This cannot
guarantee a fit because Codex budgets the complete active catalog; set
`AGENT_PORTER_CODEX_DESCRIPTION_TARGET_CHARS` to a positive integer to tune the
target. The sync reports compaction when it writes affected mirrors.

Enabled Claude plugins are compiled into a porter-owned Codex marketplace.
Plugin skills are normalized into the target's canonical `skills/` layout from
either default or manifest-declared paths. The portable body, references,
scripts, assets, license, compatibility, and safe metadata are preserved;
Claude-only invocation and tool fields are retained in provenance and reported
when Codex cannot enforce them.

Legacy plugins with a root `SKILL.md` and `commands/` are lowered into one
canonical Codex skill. The command files remain progressive-disclosure
resources; Claude argument placeholders are interpreted from the current user
request, while command tool restrictions remain advisory. Secret-like metadata,
`.env` files, private keys, and credential stores are excluded with warnings.

Claude plugin agents are initially **pending**. Install and enable the generated
Codex plugin using the command printed by the porter; only then does a later
sync create owned TOML sidecars under `$CODEX_HOME/agents/`. The sidecars use
stable `claude-<marketplace>-<plugin>-<agent>` names, translate common reasoning
effort, and map explicit Claude model families by capability: Haiku to GPT-5.6
Luna, Sonnet to Terra, and Opus to Sol. Unknown families inherit Codex's parent
model with an explicit degradation warning. Defaults and bidirectional user
overrides are documented in the mechanism reference. Sidecars also apply
available Codex tool-policy
equivalents from Claude `tools` and `disallowedTools`: read-only sandboxing,
web-search and recursive-subagent disabling, plus MCP
`enabled_tools`/`disabled_tools` when the source plugin bundles a safe
standalone server definition. Scoped rules stay advisory when Codex cannot
express their scope. Codex custom agents inherit parent MCP servers and cannot
clear unlisted servers, so complete MCP isolation is never reported as
enforced. Parent live permission overrides can supersede sidecar defaults.
Remaining distinctions stay explicit binding instructions and provenance.
Disabling or removing the source/generated plugin prunes the sidecars.
Activation requires the exact generated marketplace path, and updates/pruning
require matching sidecar registry provenance; a marker comment alone never
establishes ownership. Codex discovers custom-agent roles at session startup,
so sidecars created during the current session become callable after one
restart. Portability notes also require preserved scripts that write through
`CLAUDE_HOME` to use a writable target-owned temporary path instead of
`~/.claude`.

The sync is one-way (Claude → Codex), **hash-gated** (only effective generated
changes are rewritten), **loop-safe** (mirrors carry a
`metadata.ported_by` marker and are
never re-ported), **non-destructive** (never overwrites a Codex skill it did not
create; mirrors are `claude-` prefixed), and **self-pruning** (deleting a Claude
skill removes its Codex mirror next sync).

## Requirements

- **Rust toolchain** (`cargo`) — the binary is built once and cached; the
  steady-state hook does not invoke `cargo`. Install from <https://rustup.rs>.
- Claude Code with skills under `$CLAUDE_CONFIG_DIR/skills` (default
  `~/.claude`).

## Documentation — load on demand

| When you're… | Load |
|---|---|
| Troubleshooting, or want the full mechanism / trust / marker details | [`references/mechanism.md`](references/mechanism.md) |
