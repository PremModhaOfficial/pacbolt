# Coding & Audit Standards

Mechanical checks (`git diff --check`, formatting, lint, `9/9` pass, SHA-256 snapshotting, timings, RSS, and scorecard JSON/Markdown) come exclusively from `e2e/run.sh`, `scripts/check-scorecard.sh`, and `scripts/githooks/pre-commit`. Reviewers enforce only the judgement calls below.

- **Same-flag binary size**: Compare binary sizes only at matching optimization/strip flags; label unstripped defaults separately when mentioning them.
- **Process-tree memory primary**: Judge memory by `wait4` process-tree peak RSS (`diagnose_tree_rss_kib`); treat own `VmHWM` as secondary context.
- **Noise floor**: Treat network-bound wall differences under `5%` (or overlapping min..max ranges) as noise, not wins.
- **Cost disclosure**: Report regressions, warm-build time, LOC, and new dependencies alongside every win.
- **Tests as evidence**: Cite tests to prove fixes or regressions; keep test counts, test LOC, and coverage out of headline score claims.
- **Single-source metrics**: Reference the authoritative `scorecard.json` / Markdown emitted by `e2e/run.sh --rounds 3 --out-json ... --out-md ...` instead of hand-editing tables.
- **Workspace hygiene**: Contestants stay on their own branch/worktree and keep `git status` clean before submitting a commit SHA.
