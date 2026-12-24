# CI contribution flow

Use draft PRs while iterating. Run `python scripts/check.py --pr NUMBER --list`
to inspect exact local/hosted coverage. Prerequisites: Python 3.11+, Git,
authenticated GitHub CLI, nektos/act, and a running Docker Engine with Linux
containers. Review the official act installation documentation; no tool is
automatically installed by this script. The first replay downloads Linux runner
images and the workflow's pinned tools/dependencies. Do not use production
credentials. Personal `.actrc` files are refused; automatic .env/.secrets loading
is disabled. Run from a clean, committed checkout matching the remote PR head.

Run `python scripts/check.py --pr NUMBER --attest`, then `gh pr ready NUMBER`.
The script starts every Windows child hidden with redirected streams and no
shell. Container replay uses the same workflow commands, versions, services,
and matrix definitions; it does not prove GitHub-hosted OS, permissions,
secrets or event parity. Hosted-only jobs are enumerated below and remain GH
backstops. Never describe a partial replay as a full hosted-suite pass. If the
local prerequisites or replay are unavailable, leave the PR draft and report
the blocker instead of inventing evidence. Keep signed-in machine credentials
out of runner containers.

The attestation is audit evidence, not an independent security boundary. A PR
comment cannot replace required GitHub checks. Each head/base update requires
a fresh gate. Keep GitHub checks on ready_for_review and synchronize; preserve
existing integration push checks. Do not cancel deployments or release jobs.
Draft PRs run only the light suites; see "CI cost controls" below.

## CI cost controls (pilot, #535)

The full suite runs on the commit that is about to merge, not on every commit or PR edit on the way.
What any merge candidate is tested against doesn't change.

| Event | Content Gate, Frontend Tests (light) | Rust Tests, macOS Tests, Render Check (heavy) | Smoke |
|---|---|---|---|
| Draft PR: open or push | run | skipped | skipped |
| Ready PR: `opened`, `synchronize`, `reopened`, `ready_for_review` | run | run | run |
| PR title or body edited, base unchanged | Content Gate reruns (seconds); Frontend skipped | skipped | reruns |
| PR base changed (`edited` with `changes.base`) | run | run (Render Check gained the `edited` trigger for this) | run |
| A workflow's existing push trigger | full | full | full |

The push triggers are unchanged: Content Gate and macOS Tests run on pushes to `main` and `staging`;
Frontend Tests, Rust Tests and Smoke on pushes to `main`; Render Check on pushes to `feat/**` only
(it has never run on `main`). Release (tags, dispatch) and Smoke's dispatch are not gated.

- **Plan job.** Each gated workflow starts with a `plan (<suite>)` job (ubuntu, seconds). It runs
  `node scripts/ci-plan.mjs --suite <suite>`, which reads the event and the PR's changed files
  (`git diff --raw --no-renames HEAD^1 HEAD` on GitHub's PR merge commit, whose second parent must be the PR head, or else the full suite runs) and outputs `run` and `unaffected`.
  The rules and their unit tests are in `scripts/ci-plan.mjs` and `scripts/ci-plan.test.mjs`. The
  per-suite settings (does the suite run on drafts, which paths are inert) are in `.github/ci-plan.json`.
- **Unaffected still reports.** If every change is inert for the suite, the suite's job still runs under
  its **existing check name**, skips its steps and reports success, with the reason in the job summary.
  A change is inert only when **all** of these hold:
  - it is an in-place edit of an existing regular file (`git diff --raw` status `M`, mode unchanged);
  - its path matches an `inert` glob (now markdown and images under `docs/`, and root-level `*.md`; never code) and no `exclude` glob, and it is not under `.github/` or `scripts/ci-plan*`;
  - every runner OS can check it out.

  Adding, deleting or renaming a file always runs the suite: Rust tests resolve citations against the
  tracked file list (`git ls-files`), so the file inventory itself is test input. So does a mode change,
  a symlink or a gitlink.

  For an unaffected diff, Frontend, macOS and Render Check report success from ubuntu in seconds.
  Frontend's TypeScript Reachability step is advisory and never fails the job, so skipping it can't change
  the result. Rust Tests stays on Windows and skips only the cargo steps: its Python gates always run,
  because the Reachability gate (`tools/codegraph/codegraph_rs.py`) fails the job and reads markdown and
  `docs/` across the whole repo, so a doc edit can change its verdict. There are no workflow-level path
  filters, so no check is left pending, and no check is renamed or removed. Only treat a path as inert if
  nothing compiles, embeds or reads it:
  - `roles/*.md` is embedded with `include_str!` and `tools/role-contracts/README.md` is read by a Rust
    test, which is why `*.md` covers the repo root only.
  - `docs/wiki-starter/**`, `docs/pty-submit-sweep.md` and `docs/judgment-two-sided-qa.md` are named by
    Rust or Python tests, so they are in `exclude`.
- **Drift guard.** `scripts/ci-plan.test.mjs` fails Content Gate if any non-comment line of code names an
  inert file or one of its parent folders (for example `include_str!("../../../docs/x.md")` or
  `repo.join("docs/wiki-starter")`). Add the path to `exclude`, or stop reading it. Root-level files are
  only checked for `../NAME`. The heuristic can miss a path built at runtime, and the push run on `main`
  is the backstop.
- **Skipped never shadows a result.** A job skipped by `if:` posts a check under its literal name. The
  gated jobs are named `<existing name>${{ needs.plan.outputs.check_suffix }}`, and the suffix is
  always empty, so a running job reports the existing name. A skipped job's name is never evaluated, so
  it posts the raw template and can't hide an earlier failure on the same commit (`smoke.yml` already
  relies on this).
- **Fails toward testing.** If the plan job fails, the gated jobs run the full suite. If the diff can't
  be read or is empty, the suite runs too. So does a path Windows or macOS can't check out (`:`, `?`,
  a trailing dot, `con.md` and the like): the ubuntu stand-in would hide that failure.
- **Concurrency.** Each workflow keeps a per-workflow, per-ref group that cancels superseded runs.
  In the four gated workflows, a title or body edit gets a group of its own, so it can't cancel a real
  run of the same commit. Content Gate and Smoke keep their shared group: an edit still cancels and
  reruns them, which takes seconds and always reports. Release has no group and is never cancelled.
- **High risk.** `.github/ci-plan.json`, `scripts/ci-plan.mjs` and `scripts/ci-plan.test.mjs` are in
  `high_risk_paths`, like the workflows: changing them changes what CI tests.

### Working with it

- CI tests the PR merged with the base **as it was when the run started**. A title or body edit no longer
  reruns the suites, and GitHub never reruns them when the base advances. To test the merge candidate
  against the latest base before merging, update the branch (`gh pr update-branch N`). That is a
  `synchronize`, so the full suite runs. The push run on `main` tests the actual merge result.
- Iterate in draft, where only the light suites run. Mark the PR ready when its head is the one you
  intend to merge. That starts the full suite.
- **One push per review round.** When `review-gate` returns findings, put the PR back in draft
  (`gh pr ready --undo N`), fix every finding of the round, push once, then `gh pr ready N`. That is one
  full suite per round, not one per finding.
- Record gate evidence, review summaries and status in **PR comments**, not PR body edits. Body edits
  no longer rerun the heavy suites, but they still rerun Content Gate and Smoke.
- Measure it: `python scripts/ci_usage.py --since YYYY-MM-DD [--until YYYY-MM-DD]` prints runs,
  job-minutes and full suites per merged PR for the window. Compare it with the #535 baseline.

### Rolling this out to another repo

1. Copy `scripts/ci-plan.mjs`, its test and `.github/ci-plan.json`. Name one suite per gated workflow,
   start with inert lists of paths nothing builds or tests, and let the drift-guard test tell you
   what to `exclude`. Run the test in a light workflow.
2. In each gated workflow, follow `macos.yml`. Add:
   - the `plan` job, `needs: plan` and the job `if`;
   - the `check_suffix` name and the `runs-on` switch;
   - a first "Suite unaffected by this diff" step with `shell: bash`, plus `working-directory:
     ${{ github.workspace }}` when the job sets `defaults.run` (the stand-in has no checkout and may run
     on another OS);
   - `if: needs.plan.outputs.unaffected != 'true'` on every other step.

   Any step whose result can change from a non-code file (a repo-wide text scan such as Reachability)
   stays ungated, on the real runner, as in `rust-tests.yml`. Keep `edited` in the PR types, with the
   edit-aware concurrency group, so a base change reruns the suite.
3. Add all three files (`.github/ci-plan.json`, `scripts/ci-plan.mjs`, `scripts/ci-plan.test.mjs`) to that
   repo's `high_risk_paths`. Don't touch rulesets: the existing check names keep
   reporting.
4. **If the repo's ruleset requires these checks by name** (hive-manager's doesn't), verify one thing on
   a ready test PR before relying on the pattern: after a body edit, the required check must still show
   its earlier result, not "Expected". The edit run is a newer check suite for the same commit that
   doesn't contain the required job (it is skipped under the template name). If GitHub evaluates only
   the newest suite, drop `edited` from that repo's gated workflows instead. A retarget then gets no
   new run, and the gate has to rerun CI by hand (close and reopen, or push).

Known gaps, unchanged by this pilot: Render Check's `feat/**` push trigger still runs the full job on
every push to such a branch, including while its PR is a draft. Moving macOS Tests off PRs (option 4
in #535) was not done.

## Local job coverage

- .github/workflows/content-gate.yml / content-gate

## Hosted-only coverage

- .github/workflows/frontend.yml / frontend-test: credentials, hosted event policy, original conditional, or OS-specific runner
- .github/workflows/macos.yml / macos-test: credentials, hosted event policy, original conditional, or OS-specific runner
- .github/workflows/render-check.yml / all: active workflow collision; left untouched
- .github/workflows/rust-tests.yml / cargo-test: credentials, hosted event policy, original conditional, or OS-specific runner
- .github/workflows/release.yml / all: release/deploy/manual or unmodified hosted workflow
- .github/workflows/repo-scan.yml / all: report-only repo scan; installs Linux scanners and reads the PR event
- .github/workflows/smoke.yml / smoke: installs dependencies and builds the frontend; run scripts/smoke.py on the host for local evidence

## Promotion gate smoke

`.github/promotion-gate.yml` describes how this repo is released and rolled back.
`scripts/smoke.py` is the smoke it names. It exits 0 on pass, 1 on fail and 2 when
a check could not be evaluated, and its last stdout line is one JSON object. Exit 2
is a stop, never a pass.

- `python scripts/smoke.py --target staging --base-url .` checks a clean committed
  checkout after `npm ci`: version sources agree, the updater endpoint is unchanged,
  the committed pubkey still verifies the published release's signatures, the release
  tooling tests pass, and the frontend builds.
- `python scripts/smoke.py --target production --base-url https://github.com/rdfitted/hive-manager`
  validates the latest published release with read-only requests: it resolves the
  release tag to its commit, downloads the updater payloads, checks the release is
  published with every asset including the macOS installer, and verifies every
  signature in `latest.json` against the committed pubkey.

`.github/workflows/smoke.yml` reports `smoke/staging` on pull requests (for the head
commit) and pushes to `main`. After a release, dispatch it from the tag to get
`smoke/production` on the released commit:
`gh workflow run smoke.yml --ref vX.Y.Z -f target=production`. It asserts that this
tag and commit are the latest published release, and stops if dispatched from a branch.
The smoke does not compile the Rust app or launch it. Rust Tests, macOS Tests,
Render Check and a Release dry run cover that. No person runs the built app before a tag
is pushed (`human_runtime_check: false` in `.github/promotion-gate.yml`): a broken release
is fixed forward with a hotfix, except one that breaks startup or the updater, whose
installs need a manual reinstall of the fixed version.

## Local replay isolation

The launcher explicitly sets an empty GITHUB_TOKEN secret/environment value to
prevent act from importing the signed-in GitHub CLI credential. Job containers
do not receive the host Docker daemon socket. macOS and Windows user act config
locations are also refused. Verify this boundary with
`python -m unittest discover -s scripts -p test_check_isolation.py`. These
controls do not turn arbitrary dependency code into a security sandbox.

Replay runs from a temporary committed Git clone, not the workstation working
directory. Globally ignored files and local Git auth/configuration are excluded;
required committed history and the PR base ref are preserved. Symlinks block
local replay rather than allowing reads outside the snapshot.
