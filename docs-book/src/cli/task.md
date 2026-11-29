# `ohara task`

Hand an outcome to agents, bounded by a time budget and a contract you
approve first. Phase 1 covers creating, approving, running, stopping,
resuming, listing and showing tasks.

> **Phase 1: agents run with your permissions; no sandbox.** They work in
> a private git worktree, never in your checkout, but they are not
> confined to it.

## Usage

```
ohara task "<outcome>" (--for <DURATION> | --until <TIME>) [--workflow <NAME>] [--repo <PATH>] [--detach]
ohara task approve <ID> [--edit]
ohara task stop <ID>
ohara task resume <ID>
ohara task list [--json]
ohara task show <ID> [--json]
```

| Flag | Default | Description |
|------|---------|-------------|
| `--for` | | Time budget counted from approval: `90m`, `2h`, `1h30m` (units `s`, `m`, `h`, `d`). |
| `--until` | | Absolute deadline: an RFC 3339 timestamp, or `HH:MM` today in local time. A time in the past is an error. |
| `--workflow` | `feature` | Workflow template (`$OHARA_HOME/workflows/<name>.toml`; starters `feature`, `bug`, `research` are seeded on first use). |
| `--repo` | `.` | Repository to work on. |
| `--detach` | off | Draft the contract and exit; approve later with `ohara task approve <ID>`. |

## What creating a task does

1. Records the task and creates a worktree at
   `$OHARA_HOME/tasks/<ID>/worktree` on branch `ohara/<id>`, starting at
   the repo's current `HEAD`.
2. Has the configured contract agent adapt the workflow's template to the
   repo, inside that worktree. If the draft is unusable, the template is
   used and the task's detail says so.
3. Prints the contract (TOML) and waits for `Approve? [y/e(dit)/n]`:
   `y` approves, `e` opens `$EDITOR` and re-validates on save, `n` leaves
   the task awaiting approval.

## Approving

`ohara task approve <ID>` freezes the contract under
`refs/ohara/tasks/<ID>/contract`, stores its hash, sets the final
deadline (`--for` counts from this moment), and moves the task to
`running`. The contract's own `budget.deadline` is always set to the
task's final deadline. A contract with no scripts is refused unless the
workflow is `research`: with nothing to run, nothing could verify the
work. Supply scripts with `--edit`.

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
2. **Guard.** Changes to protected paths or the contract, weakened tests,
   or changes to git metadata (`info/exclude`, the repository `config`,
   the worktree's `config.worktree`) discard the round: the metadata is
   restored, the worktree is reset to the checkpoint and the round's
   decisions are rejected (`guard: …`).
3. **Commit.** The work becomes the checkpoint commit `ohara: round <n>`.
   A worktree that is not clean afterwards, or files hidden from git with
   `skip-worktree`/`assume-unchanged`, also discard the round.
4. **Check.** Ignored files the builder created are removed first (caches
   under `target/`, `node_modules/` and `.venv/` are kept), so the check
   sees the checkpoint. The contract's scripts then run against it and the
   round's decisions are settled with their results. When every script
   passes the task `succeeded`; otherwise the next round starts.

The task ends `timed_out` when its deadline passes (detail `deadline`; a
builder still running then is killed, with every process it started) or
when reported agent cost reaches the cost ceiling, the tighter of the
task's and the contract's (detail `cost ceiling`). Either way the branch is
left at the last checkpoint and any unfinished round is discarded. A check
that cannot run, or a frozen contract that no longer matches its approved
hash, ends the task `aborted` with the reason in its detail.

The supervisor writes a heartbeat every 10 seconds while it runs and clears
it when it hands back.

## Stop and resume

Every git command the harness itself runs disables repository hooks and
fsmonitor, so a hook an agent planted never runs inside the harness.

`ohara task stop <ID>` marks the task `stopped`. A running supervisor
notices between phases, discards the unfinished round and hands back at
the last checkpoint. Ctrl-C in the foreground supervisor stops the task at
once: the builder and every process it started are killed and the task is
marked `stopped` (detail `interrupted`).

> **Phase 1 limitation:** if `ohara` itself is killed with SIGKILL (or
> crashes hard), it cannot clean up, and an agent it started may keep
> running as an orphan. The task then shows `interrupted` after 60 seconds;
> check for leftover agent processes before resuming.

`ohara task resume <ID>` continues an `interrupted` task (its supervisor
died) or a `stopped` one whose deadline has not passed. It first undoes
the round that was cut short (git metadata restored, ignored files it
created removed, from the baseline saved at that round's start), resets
the worktree to the newest checkpoint, marks steps the dead supervisor left
running as aborted, and starts a new round; completed rounds are never
re-run. It refuses any task, stopped or not, whose heartbeat is younger
than 60 seconds: a stopped supervisor may still be finishing a build. A
supervisor that handed back cleanly has cleared its heartbeat, so its task
can be resumed at once.

### Phase 1 limitations

- Ignored files are tracked per path as `git ls-files --directory` reports
  them, so new files inside a directory that was already ignored before
  the round (and anything under the kept caches `target/`,
  `node_modules/`, `.venv/`) are not removed before the check.
- After Ctrl-C, a heartbeat write already in flight can land just after
  the supervisor clears it; `resume` may then refuse the task for up to
  60 seconds.
- Agents are not sandboxed (see the warning at the top).
- The per-round baseline (`round-baseline.json` under the task directory) is
  trusted only under phase 1's no-sandbox model: an agent running as you
  could rewrite it.

## List and show

`list` and `show` read the task log. A `running` task whose heartbeat is
older than 60 seconds is shown as `interrupted`: its supervisor is gone,
and `ohara task resume <ID>` picks it up.
