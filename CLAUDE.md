@AGENTS.md

Hooks in `.claude/settings.json`: the Stop hook runs the fast verify command; the PreToolUse guard blocks risky git and gh commands and checks the merge rules. A block is final: say what was blocked and ask.

## Agent skills

### Issue tracker

GitHub Issues on VictoryTek/DriveDock, via `gh`. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: root `GLOSSARY.md` + `docs/adr/`, created lazily. See `docs/agents/domain.md`.
