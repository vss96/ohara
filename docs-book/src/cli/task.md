# `ohara task`

Hand an outcome to agents, bounded by a time budget and a contract you
approve first. Phase 1 covers creating, approving, running, stopping,
resuming, listing and showing tasks.

> **Phase 1: agents run with your permissions; no sandbox.** They work in
> a private git worktree, never in your checkout, but they are not
> confined to it.

## Usage

```
ohara task "<outcome>" (--for <DURATION> | --until <TIME>) [--workflow <NAME>] [--repo <PATH>]
           [--max-cost <CENTS|$DOLLARS>] [--push] [--detach]
ohara task approve <ID> [--edit]
ohara task stop <ID>
ohara task resume <ID>
ohara task list [--json]
ohara task show <ID> [--json]
ohara task review <ID> [--json <FILE>]
```

Runtimes, roles and the default cost ceiling are set in
`$OHARA_HOME/config.toml`: see [Task configuration](./task-config.md).

| Flag | Default | Description |
|------|---------|-------------|
| `--for` | | Time budget counted from approval: `90m`, `2h`, `1h30m` (units `s`, `m`, `h`, `d`). |
| `--until` | | Absolute deadline: an RFC 3339 timestamp, or `HH:MM` today in local time. A time in the past is an error. |
| `--workflow` | `feature` | Workflow template (`$OHARA_HOME/workflows/<name>.toml`; starters `feature`, `bug`, `research` are seeded on first use). |
| `--repo` | `.` | Repository to work on. |
| `--max-cost` | `[budget] cost_ceiling_cents` from the config, else none | Cost ceiling: cents (`500`) or dollars (`'$5'`, `'$5.25'`). See [Task configuration](./task-config.md#cost-ceiling). |
| `--push` | off | Let hand-back push the increment branches and open draft PRs (see [Hand-back](#hand-back)). Without it nothing leaves your machine. |
| `--detach` | off | Draft the contract and exit; approve later with `ohara task approve <ID>`. |

## What creating a task does

1. Records the task (with the branch your checkout is on) and creates a
   worktree at `$OHARA_HOME/tasks/<ID>/worktree` on branch `ohara/<id>`,
   starting at the repo's current `HEAD`.
2. Has the configured contract agent adapt the workflow's template to the
   repo, inside that worktree. If the draft is unusable, the template is
   used and the task's detail says so. Anything the agent changes in the
   worktree is discarded, including a switch to another branch (even one
   at the same commit). The drafting run's reported cost counts toward the
   task's spend.
3. Prints the contract (TOML) and waits for `Approve? [y/e(dit)/n]`:
   `y` approves, `e` opens `$EDITOR` and re-validates on save, `n` leaves
   the task awaiting approval.

Ctrl-C, SIGTERM or SIGHUP while the contract is drafted kills the drafting
agent and every process it started, marks the task `aborted` (detail
`create failed: interrupted while drafting`) and removes its worktree and
branch.

## Approving

`ohara task approve <ID>` freezes the contract under
`refs/ohara/tasks/<ID>/contract`, stores its hash, sets the final
deadline (`--for` counts from this moment), and moves the task to
`running`. The contract's own `budget.deadline` is always set to the
task's final deadline. A contract with no scripts is refused unless the
workflow is `research`: with nothing to run, nothing could verify the
work. Supply scripts with `--edit`.

Approval also protects the files the scripts run: every tracked file a
script names (`python check_totals.py`, `./scripts/check.sh`, the value of
`--manifest-path=sub/Cargo.toml`) is added to the frozen contract's
`protected_paths`, so a builder cannot pass a check by rewriting it. Names
are protected literally (`check[ab].py` protects only that file). A tracked
symlink protects its target too. Approval fails, naming the file, when a
script file is a link to another link, to a directory or to something
outside the worktree, or is reached through a symlinked directory: name
the real file instead. Files that do not exist yet (outputs such as
`done.txt`) are not added.

**Letting the builder edit manifests.** A task that has to add a
dependency or a workspace member needs to change a manifest. At
`ohara task approve <ID> --edit` (or `e` at the prompt), add a top-level
list to the contract:

```toml
allow_manifest_edits = ["Cargo.toml", "Cargo.lock"]
```

Entries are globs like `protected_paths`: `Cargo.toml` is the root
manifest only; `**/Cargo.toml` is every one. Only the listed manifests and
lockfiles become editable; anything in `protected_paths` stays protected,
and an entry that matches everything (`**`) is refused. The list is frozen
with the contract and is part of its hash. Only you can set it: the
contract-drafting agent's draft (and the workflow template) always has it
cleared.

Script arguments are read exactly. Inside a shell's `-c` string
(`sh -c "…"`) file names are picked out on a best-effort basis only (there
is no shell parser, and a `cd` in the string is not followed), so name the
files a check depends on as their own argv elements where you can.

`approve` (without `--edit`) refuses a contract that differs from the one
that was shown at creation; use `--edit` to review it. It prints the
frozen contract, its hash and the sandbox warning. If a previous approve
froze the contract but could not update the task, re-running it adopts
that freeze.

If creation fails after the worktree exists, the task is marked
`aborted` and its worktree and branch are removed. `ohara task` also
refuses to run when `$OHARA_HOME` is inside the repository, and warns if
the checkout has uncommitted changes (they are not part of the task's
starting point).

## Running

Approving starts the supervisor in the foreground (run
`ohara task resume <ID> &` to background it). It works in rounds, each
starting from the last checkpoint on the task branch:

1. **Build.** The configured builder agent gets the outcome, the frozen
   contract (read-only), what failed at the last check (head and tail of
   each failing script's log, 40 lines each) and the decisions settled so
   far, and is asked to record each choice the contract did not force with
   `propose_decision`.
2. **Guard.** The round is discarded (`guard: …`): the worktree is reset to
   the checkpoint, tainted git metadata is restored and the round's
   decisions are rejected, when the builder
   - changed a protected path: the contract's own list, the contract
     itself, `.ohara/`, a build manifest or test-runner config at any
     depth and in any letter case (so `makefile` counts as `Makefile`),
     whether edited, deleted or newly created (`Cargo.toml`, `.cargo/`,
     `rust-toolchain[.toml]`, `package.json`, `pnpm-workspace.yaml`,
     `.npmrc`, `.yarnrc*`, `tsconfig*.json`, `jest.config.*`,
     `vitest.config.*`, `vite.config.*`, `babel.config.*`, `.babelrc*`,
     `pyproject.toml`, `setup.py`, `setup.cfg`, `tox.ini`, `pytest.ini`,
     `.pytest.ini`, `conftest.py`, `noxfile.py`, `build.gradle*`,
     `settings.gradle*`, `gradle.properties`, `pom.xml`, `go.mod`,
     `go.sum`, `go.work`, `Makefile`, `GNUmakefile`, `justfile`,
     `.justfile`, `CMakeLists.txt`), or an existing lockfile
     (`Cargo.lock`, `package-lock.json`, `yarn.lock`, `pnpm-lock.yaml`,
     `poetry.lock`, `uv.lock`, `Pipfile.lock`; creating one is allowed).
     To let the builder change some of them (a task that must add a
     dependency), list them under `allow_manifest_edits` when you approve
     (see below);
   - weakened tests;
   - changed `info/exclude`, or an execution-relevant key of the shared
     repository `config` or the worktree's `config.worktree`: hooks,
     fsmonitor, pager, editor, `sshCommand`, `askPass`, attributes and
     excludes files, filter / diff / merge drivers, `include` /
     `includeIf`, aliases, credential helpers, signing programs, `url.*`
     rewrites, `protocol.*` and remote upload/receive-pack programs. The
     task's worktree shares `config` with your own checkout, so anything
     else you change there while a task runs (`git push -u`, `git remote
     add`, `gh repo set-default`, …) is left alone and does not discard
     the round; when a round is discarded, only those keys are restored;
   - moved `HEAD` off the task branch (`git switch`, `git checkout`).
3. **Commit.** The checkpoint `ohara: round <n>` is a harness commit of the
   guarded tree on top of the previous checkpoint (`git commit-tree`), and
   the task branch is moved to it with a compare-and-set `update-ref`. A
   builder's own commits never become part of the task's history, and the
   harness never commits to, or resets, a branch other than its own. A
   worktree that is not clean afterwards, or files hidden from git with
   `skip-worktree`/`assume-unchanged`, also discard the round.
4. **Check.** Ignored files the builder created are removed first (caches
   under `target/`, `node_modules/` and `.venv/` are kept), so the check
   sees the checkpoint. The contract's scripts then run against it and the
   round's decisions are settled with their results. When every script
   passes the task `succeeded`; otherwise the next round starts.

The task ends `timed_out` when its deadline passes (detail `deadline`; a
builder still running then is killed, with every process it started) or
when reported agent cost reaches the cost ceiling, the tighter of the
task's and the contract's (detail `cost ceiling`). The ceiling is checked
between phases and every 5 seconds during a build; see
[Task configuration](./task-config.md#cost-ceiling) for what counts. Either way the branch is
left at the last checkpoint and any unfinished round is discarded. A check
that cannot run, or a frozen contract that no longer matches its approved
hash, ends the task `aborted` with the reason in its detail.

The supervisor writes a heartbeat every 10 seconds while it runs and clears
it when it hands back.

## Stop and resume

Every git command the harness itself runs disables repository hooks and
fsmonitor, so a hook an agent planted never runs inside the harness.

`ohara task stop <ID>` marks the task `stopped`. A running supervisor
notices within about 5 seconds, even in the middle of a long build: it
kills the builder and every process it started, discards the unfinished
round and hands back at the last checkpoint. When no supervisor is running
the task (it shows `interrupted`), `stop` hands it back itself: it undoes
the round that was cut short and delivers the last checkpoint, without
starting a round or running any agent. If an agent from the dead
supervisor is still running, `stop` marks the task `stopped`, prints the
`kill -- -<pgid>` command, and hands back when you run `stop` again.
Stopping a task that was never approved just ends it.

Ctrl-C, SIGTERM (`kill`) or SIGHUP (the terminal closed) in the foreground
supervisor stops the task at once: the builder and every process it
started are killed and the task is marked `stopped` (detail
`interrupted`). Nothing is handed back then; run `ohara task stop <ID>` to
hand back its last checkpoint, or `ohara task resume <ID>` to carry on.

The same signals at the `Approve? [y/e(dit)/n]` prompt end `ohara task`
and leave the task `awaiting_approval` with the note `approval prompt
interrupted`; approve it later with `ohara task approve <ID>`.

While an agent runs, its process group id is kept in a `<log>.pgid` file
next to its transcript under the task directory.

> **Phase 1 limitation:** if `ohara` itself is killed with SIGKILL (or
> crashes hard), it cannot clean up, and an agent it started may keep
> running as an orphan. The task then shows `interrupted` after 60 seconds.
> `resume` refuses while such an agent's process group is still alive and
> prints the `kill -- -<pgid>` command that ends it.

`ohara task resume <ID>` continues an `interrupted` task (its supervisor
died) or a `stopped` one. It first undoes the round that was cut short
(git metadata restored, ignored files it created removed, from the
baseline saved at that round's start), resets the worktree to the newest
checkpoint, and marks steps the dead supervisor left running as aborted.
If the newest checkpoint was committed but its check never finished, that
checkpoint is checked first and its decisions are settled; otherwise a new
round starts. Completed rounds are never re-run. A task whose deadline has
passed (for example an overnight run whose supervisor died) is resumed
straight into hand-back: its last checkpoint is delivered and it ends
`timed_out`. A task that was never approved cannot be resumed. `resume`
starts new rounds, so to end a task use `stop`, not `resume`. It refuses
any task, stopped or not, whose heartbeat is younger
than 60 seconds: a stopped supervisor may still be finishing a build. A
supervisor that handed back cleanly has cleared its heartbeat, so its task
can be resumed at once.

### Phase 1 limitations

- Anything under the kept caches `target/`, `node_modules/` and `.venv/`
  survives into the check; other ignored files the builder created are
  removed, including new files inside directories that were already
  ignored.
- After Ctrl-C, a heartbeat write already in flight can land just after
  the supervisor clears it; `resume` may then refuse the task for up to
  60 seconds.
- Agents are not sandboxed (see the warning at the top).
- **Git hook managers (husky).** `core.hooksPath` is one of the guarded
  keys, and the task worktree shares its git config with your checkout.
  A builder that runs `npm install` in a repository using husky sets
  `core.hooksPath`, and every such round is discarded. Run `npm install`
  (so husky is already set up) before you create the task.
- The per-round baseline (`round-baseline.json` under the task directory) is
  trusted only under phase 1's no-sandbox model: an agent running as you
  could rewrite it.

## List and show

`list` and `show` read the task log. A `running` task whose heartbeat is
older than 60 seconds is shown as `interrupted`: its supervisor is gone,
and `ohara task resume <ID>` picks it up.

## Hand-back

When a task ends (succeeded, timed out, aborted or stopped), the supervisor
hands back. Everything it writes lands under `$OHARA_HOME/tasks/<ID>/`:

- **Branches.** The committed checkpoints are cut into stacked increments,
  each within the diff budget, as branches `ohara/<id>/1`, `ohara/<id>/2`, …
  git cannot hold both `ohara/<id>` and `ohara/<id>/<n>`, so when the working
  branch `ohara/<id>` sits exactly at the last checkpoint, the task worktree
  is detached and the working branch is deleted; its commits live on in the
  increment branches (`ohara task show` lists them). If `ohara/<id>` is
  somewhere else, it is kept and the increments are named `ohara/<id>-<n>`
  instead; `handback.txt` says why. Your work is never withheld. Re-running
  hand-back is idempotent.
- `branches.txt`: the increment branch names, one per line.
- `handback.txt`: what hand-back did and the exact `git push` /
  `gh pr create --draft` commands to publish each branch yourself.
- `summary.md`: the hand-back summary, built from the task's records
  (outcome and state, time and cost, script results, rubric criteria marked
  "not scored in phase 1", the decision trail most consequential first,
  rejected decisions with reasons, failovers, runtimes whose cost was
  unknown, and what was not done on a timeout).
- `review.html`: a self-contained page (inline CSS and JS, no network
  access, light and dark themes) showing the same records. Open it in a
  browser; it is read-only.
- `last-check.json`: the newest contract check, saved at every check with
  the round and checkpoint commit it ran on. The summary and page use it
  only when it covers the final checkpoint; otherwise they say "no check
  result for the final checkpoint". Like `round-baseline.json`, the file is
  trusted only under phase 1's no-sandbox model: an agent running as you
  could rewrite it.
- `deliveries.json`: what was published (branches, PR URLs), so `ohara task
  review` can regenerate the reports.

Nothing leaves your machine unless the task was created with `--push`. Then
hand-back pushes each increment branch to `origin` and opens a draft PR,
provided `origin` is on github.com, `git` and `gh` credentials work, and
the task's base commit is already on `origin` (some remote-tracking branch
`origin/…` contains it). The PRs are stacked: the first targets the remote
branch holding the base (the upstream of the branch you created the task
from, else the repository's default branch), each later one the previous
increment. If the base is not on `origin`, pushing increment 1 would also
publish your unpushed commits below it, so nothing is pushed: the commands
stay in `handback.txt` with a note, for you to run once the base is pushed.
If a push or `gh` call fails, the remaining commands are left in
`handback.txt`.

PR text is built by the harness, not by agents: the title is
`ohara: <outcome first line> (part n/N)` and the body is the increment's
rounds and diff size followed by `summary.md`, cut to about 50 KB with a
pointer to the full `summary.md`. No agent commit message is used (no
`--fill`). Decision questions and choices in the summary are agent-proposed
(validated and size-capped by the supervisor); they are flattened to one
line, markdown-escaped and truncated, `@` mentions are defused, URLs
(`://`) and `GH-<n>` references are broken with an invisible character, and
a closing keyword (`fixes`, `closes`, `resolves` and their forms) directly
before a reference is broken too, so merging the PR cannot close or link an
issue an agent named. The time line in the summary is measured from the
first build step (approval time is not recorded).

## Review

```text
ohara task review <ID>
ohara task review <ID> --json verdicts.json
```

`review` records your verdict on each settled decision. Interactively it
walks the decisions most consequential first (`cost_if_wrong` high to low,
then by how many later decisions build on it) and asks `[u]pheld /
[o]verturned / [s]kip`, then an optional note. An empty or unrecognised
answer skips.

With `--json` the verdicts are applied without prompting. The file is a list:

```json
[
  {"decision_id": "01J...", "verdict": "upheld"},
  {"decision_id": "01J...", "verdict": "overturned", "note": "wrong store"}
]
```

`verdict` is `upheld` or `overturned`; `note` is optional. The whole file is
validated first and nothing is written if an id is not a settled decision of
the task, an id repeats, a verdict is unknown or there is an unknown field.
`review` only works on a task that has finished (succeeded, timed out,
aborted or stopped). Verdicts are written to the task log, and `summary.md`
and `review.html` are regenerated afterwards so they show them (rubrics are
read from the frozen contract; the check and deliveries are the ones
hand-back saved). Agent text shown at the prompt has control characters
stripped.
