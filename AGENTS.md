## Language

Everything outside direct chat with the user must be written in English: all source code, comments, tests, documentation (`README.md`, `GLOSSARY.md`, `docs/adr/`, research notes), commit messages, GitHub issues/PRs, and user-facing application strings (TUI, CLI, notifications).

## Agent skills

### Issue tracker

Read `docs/agents/issue-tracker.md` before running `gh` (enforces `GH_PAGER=cat` and `--json`). Issues and specs are tracked in GitHub Issues (`umutaktepe/BPMute`).

- **Blocker gate before `/implement`**: Before starting `/implement` on a ticket, check its blockers (`blockedBy` / `issue_dependencies_summary.blocked_by`). If any blocking ticket is still `OPEN`, ask the user via the `ask_question` tool whether that blocking ticket has already been completed. If the user answers that it has not been completed, warn the user that the blocking ticket must be completed first and do not proceed.
- **Closing after `/implement`**: When `/implement` work on a ticket is finished and verified by the user, always close the ticket (run `./scripts/check.sh` or `./scripts/check.sh --staged`, post the resolution comment, and run `gh issue close`).
- **Assignees on `/to-spec` and `/to-tickets`**: Always assign the user (`--assignee @me`) as the assignee on every ticket published via `/to-spec` or `/to-tickets`.

### Domain docs

Single-context layout (`GLOSSARY.md` and `docs/adr/` at the repo root). See `docs/agents/domain.md`.

### Testing

Testing conventions, concurrency pitfalls, and virtual-time execution. See `docs/agents/testing.md`.

### Architecture

Runtime actor ownership (`DaemonCore`, `MonitoringContext`, `GraceCoordinator`, `LedgerStore`) and cross-actor reset boundaries. See `docs/agents/architecture.md`.

### Coding standards

Read `CODING_STANDARDS.md` during code review.

## Verification

Run targeted iterative tests with `./scripts/test.sh --test <target> [filter]` (compiles first, then enforces 30 s execution timeout and hermetic D-Bus isolation), fast format/static/clippy checks with `./scripts/check.sh --lint`, and `./scripts/check.sh` (or `./scripts/check.sh --staged` when unrelated dirty files remain in the working tree) before finishing any change.
