# Task configuration

`ohara task` reads `$OHARA_HOME/config.toml` (`~/.ohara/config.toml` by
default; a relative `OHARA_HOME` is resolved against the current
directory). The file is optional: without it, one `claude` runtime serves
every role and there is no default cost ceiling.

The harness never picks a runtime on its own. Which agent CLI does which
job is set here, and a workflow may override it.

## Runtimes

Each `[runtimes.<name>]` table names an agent CLI the harness can run.

```toml
[runtimes.claude]
kind = "claude-code"

[runtimes.codex]
kind = "codex"
model = "<model id>"           # optional model override

[runtimes.agy]
kind = "agy"

[runtimes.local]
kind = "generic"
command = ["my-agent", "--yes", "{prompt}"]
prompt = "arg"                 # or "stdin"
done = { exit_code = 0, output_contains = "DONE" }
```

| Key | Applies to | Meaning |
|-----|-----------|---------|
| `kind` | all | `claude-code`, `codex`, `agy` or `generic`. |
| `model` | all | Model passed to the CLI, if it takes one. |
| `command` | `generic` | Argv to run. `{prompt}` is replaced by the prompt when `prompt = "arg"`. Required for `generic`. |
| `prompt` | `generic` | `arg` (substituted into `command`) or `stdin` (written to the process's stdin). |
| `done` | `generic` | When a run counts as completed: `exit_code`, plus optionally text the output must contain. |

`claude-code`, `codex` and `agy` are first-class adapters: they know each
CLI's flags and read its event stream. A `generic` runtime is any other
CLI; it gets no tool restrictions (the guard still checks its work) and
reports no cost.

**Cost.** Only `claude-code` reports what a run cost. `codex`, `agy` and
`generic` runs have an unknown cost: the task's spend and its cost ceiling
do not count them, and the hand-back summary lists the runtimes of those
kinds that ran. A `claude-code` run killed before it ends (by `stop`, the
deadline or a crash) reports nothing either, but it is not listed as
unknown cost.

## Roles

`[roles]` lists, per role, the runtimes to use in order. The first is the
primary; the rest are the failover order, used when a run crashes, is rate
limited or fails to authenticate. Each failover attempt starts from the
same clean checkpoint, and any decisions the failed attempt proposed are
rejected as "attempt failed over".

```toml
[roles]
contract = ["claude"]            # drafts the contract
builder  = ["codex", "claude"]   # builds each round
planner  = ["claude"]
judge    = ["claude"]
reviewer = ["claude"]
```

Phase 1 uses `contract` and `builder`; the other roles are accepted for
later phases. A role that is not listed falls back to a runtime named
`claude` when one is configured; otherwise it is an error. Every runtime a
role names must be defined under `[runtimes]`.

A workflow (`$OHARA_HOME/workflows/<name>.toml`) can carry its own
`[roles]` table, which replaces these for tasks of that workflow, during
drafting and building alike. A workflow file that exists but does not
parse stops the task rather than silently falling back.

## Cost ceiling

```toml
[budget]
cost_ceiling_cents = 500         # default ceiling for new tasks: $5.00
```

`[budget] cost_ceiling_cents` is the ceiling every new task gets unless
`ohara task --max-cost` says otherwise. It must be positive; unknown keys
under `[budget]` are an error, so a typo is not silently ignored.

`--max-cost` takes cents (`--max-cost 250`) or dollars with up to two
decimals (`--max-cost '$2.50'`; quote the `$` in your shell). The ceiling
is written into the drafted contract's `[budget]`; if you lower it at
`approve --edit`, the tighter of the two applies.

What counts toward it:

- the drafting run's reported cost;
- every build attempt's reported cost, failovers included.

When does it stop the task: between phases, and during a build every
5 seconds (the spend so far plus what the round's finished attempts
reported). A runtime reports its cost only when its run ends, so one long
run can overshoot the ceiling by its own cost. The task then ends
`timed_out` with detail `cost ceiling`, and hands back the last checkpoint.
