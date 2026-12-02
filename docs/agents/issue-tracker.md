# Issue tracker: GitHub

Issues and specs for this repo live as GitHub issues. Use the `gh` CLI for all operations.

## Conventions

- **Create an issue**: `gh issue create --assignee @me --title "..." --body "..."`. Use a heredoc for multi-line bodies. Every ticket published via `/to-spec` or `/to-tickets` must assign the repository owner/user (`--assignee @me`, or `gh issue edit <number> --add-assignee @me`).
- **Read an issue**: `GH_PAGER=cat gh issue view <number> --json number,title,labels,body,comments --jq '{number, title, labels: [.labels[].name], body, comments: [.comments[].body]}'`. Always fetch the target child ticket alone first and run non-interactive reads with `GH_PAGER=cat` to avoid pager/TTY noise. Never concatenate large parent spec epics (such as `#14`, ~54 KB, or `#40`, ~21 KB) in the same command; when extra context or sibling boundaries are needed beyond the child ticket, read `docs/adr/` and `docs/research/` first or list open sub-issues via `gh issue list --state open --json number,title`, or query the parent with a single `rg` alternation / cache its body once in the session scratch directory.
- **List issues**: `gh issue list --state open --json number,title,body,labels,comments --jq '[.[] | {number, title, body, labels: [.labels[].name], comments: [.comments[].body]}]'` with appropriate `--label` and `--state` filters.
- **Make an issue a sub-issue of a parent**: `gh issue create --parent <parent> ...`, or `gh issue edit <parent> --add-sub-issue <child>` afterwards (`gh` 2.94+). Older `gh`: `gh api --method POST repos/<owner>/<repo>/issues/<parent>/sub_issues -F sub_issue_id=<child-db-id>` (database id, as in **Blocking** below). Without sub-issues, put `Part of #<parent>` at the top of the child body.
- **Blocking**: GitHub's **native issue dependencies**, the canonical, UI-visible representation. Add an edge with `gh issue create --blocked-by <n>,<n> ...` or `gh issue edit <child> --add-blocked-by <blocker>` (`gh` 2.94+). Older `gh`: `gh api --method POST repos/<owner>/<repo>/issues/<child>/dependencies/blocked_by -F issue_id=<blocker-db-id>`, where `<blocker-db-id>` is the blocker's numeric **database id** (`gh api repos/<owner>/<repo>/issues/<n> --jq .id`, _not_ the `#number` or `node_id`). Where dependencies aren't available, fall back to a `Blocked by: #<n>, #<n>` line at the top of the child body. A ticket is unblocked when every blocker is closed.
- **Count open blockers & `/implement` gate**: `gh api repos/<owner>/<repo>/issues/<n> --jq .issue_dependencies_summary.blocked_by` (open blockers only; 0 means startable). `gh issue view <n> --json blockedBy` also lists closed blockers, so filter it: `--jq '[.blockedBy.nodes[] | select(.state == "OPEN")] | length'`. Always run this check when starting `/implement` on a ticket; if any blocking ticket is still `OPEN`, ask the user via the `ask_question` tool whether that blocking ticket has already been completed. If the user responds that it is not completed, warn the user that the blocking ticket must be completed first and stop without implementing the blocked ticket.
- **Comment on an issue**: `gh issue comment <number> --body "..."`
- **Apply / remove labels**: `gh issue edit <number> --add-label "..."` / `--remove-label "..."`
- **Close**: When `/implement` work on a ticket is finished and verified by the user, always close the ticket (leave it open only while awaiting `/code-review` resolution or user verification). When closing, run `./scripts/check.sh` (or `./scripts/check.sh --staged` when unrelated dirty files remain in the working tree), post the resolution explanation with `gh issue comment <number> --body "..."`, then `gh issue close <number>`. On an already-closed issue, `gh issue close --comment` drops the comment and still exits 0.

Infer the repo from `git remote -v`; `gh` does this automatically when run inside a clone.

File issues only into the user's own repo. Never file into `mattpocock/skills` (the repo these skills come from) unless the user owns it. In a fork, `gh` can default to the upstream parent, so before the first `gh issue create` of a session, check the target with `gh repo view --json nameWithOwner` and confirm it with the user if it is not their repo.

## Pull requests as a triage surface

**PRs as a request surface: no.**

## When a skill says "publish to the issue tracker"

Create a GitHub issue.

## When a skill says "fetch the relevant ticket"

Read it as in **Read an issue** above.
