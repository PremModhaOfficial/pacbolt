# pacbolt Navigation

- Spec & invariants: `DESIGN.md`
- Authoritative Arch E2E harness & scorecard emitter: `e2e/run.sh` (`--rounds 3 --out-json ... --out-md ...`)
- Scorecard check: `scripts/check-scorecard.sh <scorecard.json> <CONTEST-LANG.md> <label>`
- Judgement-only audit rules: `CODING_STANDARDS.md`
- Blood 0.0.27 toolchain map: `blood/TOOLCHAIN.md`
- Pre-commit hook: `scripts/githooks/pre-commit` (`git config core.hooksPath scripts/githooks`)
- CPU caps: `GOMAXPROCS=4`, `CARGO_BUILD_JOBS=4`, `BLOOD_JOBS=4`, `E2E_CPUS=4`.
