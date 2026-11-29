//! Hand-back increments and stacked branches against temporary repos.

use std::path::Path;
use std::sync::Mutex;

use chrono::Utc;
use ohara_core::task::{CostCents, Deadline, Outcome, TaskId, TaskRecord, TaskState};
use ohara_harness::git::Git;
use ohara_harness::handback::{cut_increments, publish, publish_with, Increment, Outward, PrMode};
use ohara_harness::Result;

fn repo() -> (tempfile::TempDir, Git) {
    let dir = tempfile::tempdir().unwrap();
    let git = Git::new(dir.path());
    git.run(&["init", "-q", "-b", "main"]).unwrap();
    git.run(&["config", "user.name", "t"]).unwrap();
    git.run(&["config", "user.email", "t@example.com"]).unwrap();
    std::fs::write(dir.path().join("seed.txt"), "seed\n").unwrap();
    git.commit_all("seed").unwrap();
    (dir, git)
}

/// Commit a file of `lines` new lines; returns the checkpoint sha.
fn checkpoint(dir: &Path, git: &Git, name: &str, lines: usize) -> String {
    std::fs::write(dir.join(name), "x\n".repeat(lines)).unwrap();
    git.commit_all(name).unwrap()
}

fn task(id: TaskId, push: bool) -> TaskRecord {
    TaskRecord {
        id,
        outcome: Outcome("o".into()),
        workflow: "bug".into(),
        repo_root: "/tmp/r".into(),
        base_sha: "b".into(),
        branch: format!("ohara/{}", id.to_string().to_lowercase()),
        state: TaskState::Succeeded,
        deadline: Deadline(Utc::now()),
        cost_ceiling: None,
        cost_spent: CostCents(0),
        contract_hash: None,
        heartbeat_at: None,
        round: 0,
        created_at: Utc::now(),
        finished_at: None,
        detail: None,
        push,
        source_branch: None,
    }
}

struct Recorder {
    calls: Mutex<Vec<String>>,
    reply: String,
    fail_on: Option<&'static str>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            calls: Mutex::default(),
            reply: "https://github.com/x/y/pull/1\n".into(),
            fail_on: None,
        }
    }
}

impl Recorder {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl Outward for Recorder {
    fn run(&self, program: &str, args: &[String], _cwd: &Path) -> Result<String> {
        let line = format!("{program} {}", args.join(" "));
        self.calls.lock().unwrap().push(line.clone());
        if self.fail_on.is_some_and(|f| line.contains(f)) {
            return Err(ohara_harness::Error::Runtime("boom".into()));
        }
        Ok(self.reply.clone())
    }
}

/// base plus three rounds of 60, 60 and 300 changed lines.
fn three_rounds() -> (tempfile::TempDir, Git, String, Vec<(u32, String)>) {
    let (dir, git) = repo();
    let base = git.head().unwrap();
    let r1 = checkpoint(dir.path(), &git, "a.txt", 60);
    let r2 = checkpoint(dir.path(), &git, "b.txt", 60);
    let r3 = checkpoint(dir.path(), &git, "c.txt", 300);
    (dir, git, base, vec![(1, r1), (2, r2), (3, r3)])
}

#[test]
fn cuts_by_diff_budget() {
    let (_d, git, base, rounds) = three_rounds();
    let got = cut_increments(&git, &base, &rounds, 150).unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0].rounds, vec![1, 2]);
    assert_eq!(
        (got[0].n, got[0].lines, got[0].over_budget),
        (1, 120, false)
    );
    assert_eq!(got[0].from, base);
    assert_eq!(got[0].to, rounds[1].1);
    assert_eq!(
        got[1].from, rounds[1].1,
        "next increment starts where the last ended"
    );
    // No budget: the whole run is one increment, never flagged.
    let all = cut_increments(&git, &base, &rounds, 0).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!((all[0].lines, all[0].over_budget), (420, false));
    assert_eq!(all[0].rounds, vec![1, 2, 3]);
    assert!(cut_increments(&git, &base, &[], 150).unwrap().is_empty());
}

#[test]
fn oversized_round_is_own_increment_flagged() {
    let (_d, git, base, rounds) = three_rounds();
    let got = cut_increments(&git, &base, &rounds, 100).unwrap();
    let shape: Vec<_> = got
        .iter()
        .map(|i| (i.rounds.clone(), i.over_budget))
        .collect();
    assert_eq!(
        shape,
        vec![(vec![1], false), (vec![2], false), (vec![3], true)]
    );
    assert_eq!(got[2].lines, 300);
}

fn stack(git: &Git, base: &str, rounds: &[(u32, String)]) -> Vec<Increment> {
    cut_increments(git, base, rounds, 100).unwrap()
}

/// Record `base` as already on `origin` (`origin/main`, the default).
fn on_origin(git: &Git, base: &str) {
    git.run(&["update-ref", "refs/remotes/origin/main", base])
        .unwrap();
    git.run(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ])
    .unwrap();
}

/// A `--push` task whose base is the first increment's start.
fn pushable(id: TaskId, incs: &[Increment]) -> TaskRecord {
    TaskRecord {
        base_sha: incs[0].from.clone(),
        ..task(id, true)
    }
}

#[test]
fn local_only_creates_branches_no_push() {
    let (_d, git, base, rounds) = three_rounds();
    let incs = stack(&git, &base, &rounds);
    let id = TaskId::new();
    let rec = Recorder::default();
    let got = publish(&git, &task(id, true), &incs, PrMode::LocalOnly, &rec).unwrap();
    assert!(rec.calls().is_empty(), "nothing leaves the machine");
    let low = id.to_string().to_lowercase();
    assert_eq!(got.len(), 3);
    for (i, d) in got.iter().enumerate() {
        assert_eq!(d.branch, format!("ohara/{low}/{}", i + 1));
        assert_eq!(d.pr_url, None);
        assert_eq!(git.resolve(&d.branch).unwrap(), incs[i].to);
        assert!(d
            .commands
            .iter()
            .any(|c| c == &format!("git push -u origin {}", d.branch)));
        assert!(d
            .commands
            .iter()
            .any(|c| c.starts_with("gh pr create --draft --base")));
    }
    // Draft without --push at creation is still local only.
    let rec = Recorder::default();
    publish(&git, &task(id, false), &incs, PrMode::Draft, &rec).unwrap();
    assert!(rec.calls().is_empty());
}

#[test]
fn each_increment_stacks_on_previous() {
    let (_d, git, base, rounds) = three_rounds();
    git.run(&["remote", "add", "origin", "https://github.com/x/y.git"])
        .unwrap();
    on_origin(&git, &base);
    let incs = stack(&git, &base, &rounds);
    let id = TaskId::new();
    let low = id.to_string().to_lowercase();
    let rec = Recorder::default();
    let got = publish(&git, &pushable(id, &incs), &incs, PrMode::Draft, &rec).unwrap();
    for pair in got.windows(2) {
        git.run(&[
            "merge-base",
            "--is-ancestor",
            &pair[0].branch,
            &pair[1].branch,
        ])
        .unwrap();
    }
    let calls = rec.calls();
    let b = |n: u32| format!("ohara/{low}/{n}");
    assert_eq!(calls.len(), 6, "{calls:?}");
    assert!(
        calls[0].ends_with(&format!("push -u origin {}", b(1))),
        "{calls:?}"
    );
    assert!(
        calls[1].starts_with("gh pr create --draft --base main"),
        "{calls:?}"
    );
    assert!(calls[1].contains(&format!("--head {}", b(1))), "{calls:?}");
    assert!(
        calls[3].contains(&format!("--base {} --head {}", b(1), b(2))),
        "{calls:?}"
    );
    assert!(
        calls[5].contains(&format!("--base {} --head {}", b(2), b(3))),
        "{calls:?}"
    );
    assert_eq!(
        got[0].pr_url.as_deref(),
        Some("https://github.com/x/y/pull/1")
    );
    assert!(got[0].commands.is_empty());
}

#[test]
fn working_branch_makes_way_for_increment_branches() {
    let (dir, git, base, rounds) = three_rounds();
    // The task worktree: its branch ohara/<id> sits at the last checkpoint.
    let id = TaskId::new();
    let low = id.to_string().to_lowercase();
    let wt = dir.path().join("wt");
    git.worktree_add(&wt, &format!("ohara/{low}"), &rounds[2].1)
        .unwrap();
    let wgit = Git::new(&wt);
    let incs = stack(&wgit, &base, &rounds);
    publish(
        &wgit,
        &task(id, false),
        &incs,
        PrMode::LocalOnly,
        &Recorder::default(),
    )
    .unwrap();
    assert!(git.resolve(&format!("ohara/{low}")).is_none());
    assert_eq!(git.resolve(&format!("ohara/{low}/3")).unwrap(), rounds[2].1);
    assert_eq!(
        wgit.head().unwrap(),
        rounds[2].1,
        "worktree stays at the checkpoint"
    );
}

fn github_task() -> (tempfile::TempDir, Git, Vec<Increment>, TaskId) {
    let (d, git, base, rounds) = three_rounds();
    git.run(&["remote", "add", "origin", "https://github.com/x/y.git"])
        .unwrap();
    on_origin(&git, &base);
    let incs = stack(&git, &base, &rounds);
    (d, git, incs, TaskId::new())
}

#[test]
fn draft_pr_body_carries_the_summary() {
    let (_d, git, incs, id) = github_task();
    let rec = Recorder::default();
    let summary = "## Outcome\n\nsummary-marker\n";
    publish_with(
        &git,
        &pushable(id, &incs),
        &incs,
        PrMode::Draft,
        &rec,
        Some(summary),
    )
    .unwrap();
    let gh = &rec.calls()[1];
    assert!(gh.contains("Rounds: 1"), "{gh}");
    assert!(gh.contains("summary-marker"), "{gh}");
}

#[test]
fn draft_pr_body_is_capped() {
    let (_d, git, incs, id) = github_task();
    let rec = Recorder::default();
    let huge = "x".repeat(200_000);
    publish_with(
        &git,
        &pushable(id, &incs),
        &incs,
        PrMode::Draft,
        &rec,
        Some(&huge),
    )
    .unwrap();
    let gh = &rec.calls()[1];
    assert!(gh.len() < 55_000, "{}", gh.len());
    assert!(
        gh.contains("see summary.md"),
        "tail points at the full summary"
    );
}

#[test]
fn draft_pr_text_is_built_by_the_harness() {
    let (_d, git, incs, id) = github_task();
    let rec = Recorder::default();
    publish(&git, &pushable(id, &incs), &incs, PrMode::Draft, &rec).unwrap();
    let calls = rec.calls();
    assert!(calls.iter().all(|c| !c.contains("--fill")), "{calls:?}");
    let gh = &calls[1];
    assert!(gh.contains("--title ohara: o (part 1/3)"), "{gh}");
    assert!(gh.contains("--body o\n"), "{gh}");
    assert!(gh.contains("Rounds: 1"), "{gh}");
    assert!(gh.contains("Diff: 60 lines"), "{gh}");
    assert!(gh.contains("handback.txt"), "{gh}");
    assert!(
        calls[5].contains("Over the diff budget: yes"),
        "{}",
        calls[5]
    );
}

#[test]
fn only_real_github_remotes_are_published_to() {
    for (url, expect_calls) in [
        ("https://evil-github.com/x/y.git", false),
        ("https://github.com.evil/x/y.git", false),
        ("https://github.com@evil.com/x/y.git", false),
        ("git@github.com:x/y.git", true),
        ("ssh://git@github.com/x/y.git", true),
    ] {
        let (_d, git, base, rounds) = three_rounds();
        git.run(&["remote", "add", "origin", url]).unwrap();
        on_origin(&git, &base);
        let incs = stack(&git, &base, &rounds);
        let rec = Recorder::default();
        publish(
            &git,
            &pushable(TaskId::new(), &incs),
            &incs,
            PrMode::Draft,
            &rec,
        )
        .unwrap();
        assert_eq!(!rec.calls().is_empty(), expect_calls, "{url}");
    }
}

#[test]
fn failing_push_keeps_commands_and_is_not_an_error() {
    let (_d, git, incs, id) = github_task();
    let rec = Recorder {
        fail_on: Some("push"),
        ..Recorder::default()
    };
    let got = publish(&git, &pushable(id, &incs), &incs, PrMode::Draft, &rec).unwrap();
    assert_eq!(rec.calls().len(), 1, "stops after the first failure");
    assert!(got
        .iter()
        .all(|d| d.pr_url.is_none() && d.commands.len() == 2));
}

#[test]
fn gh_output_that_is_not_an_https_url_is_not_recorded() {
    let (_d, git, incs, id) = github_task();
    let rec = Recorder {
        reply: "rm -rf /\n".into(),
        ..Recorder::default()
    };
    let got = publish(&git, &pushable(id, &incs), &incs, PrMode::Draft, &rec).unwrap();
    assert!(got
        .iter()
        .all(|d| d.pr_url.is_none() && !d.commands.is_empty()));
}

#[test]
fn republishing_is_idempotent() {
    let (_d, git, incs, id) = github_task();
    let t = task(id, false);
    let first = publish(&git, &t, &incs, PrMode::LocalOnly, &Recorder::default()).unwrap();
    let second = publish(&git, &t, &incs, PrMode::LocalOnly, &Recorder::default()).unwrap();
    assert_eq!(first, second);
    assert_eq!(git.resolve(&first[2].branch).unwrap(), incs[2].to);
}

#[test]
fn working_branch_elsewhere_falls_back_to_flat_names() {
    let (dir, git, base, rounds) = three_rounds();
    let id = TaskId::new();
    let low = id.to_string().to_lowercase();
    let wt = dir.path().join("wt");
    // The working branch is NOT at the last increment.
    git.worktree_add(&wt, &format!("ohara/{low}"), &rounds[0].1)
        .unwrap();
    let wgit = Git::new(&wt);
    let incs = stack(&wgit, &base, &rounds);
    let rec = Recorder::default();
    let got = publish(&wgit, &task(id, true), &incs, PrMode::LocalOnly, &rec).unwrap();
    assert_eq!(got.len(), 3, "work is never withheld");
    for (i, d) in got.iter().enumerate() {
        assert_eq!(d.branch, format!("ohara/{low}-{}", i + 1));
        assert_eq!(git.resolve(&d.branch).unwrap(), incs[i].to);
        assert!(d
            .note
            .as_deref()
            .unwrap()
            .contains("not at the last checkpoint"));
    }
    assert_eq!(
        git.resolve(&format!("ohara/{low}")).unwrap(),
        rounds[0].1,
        "kept"
    );
    assert!(rec.calls().is_empty());
}

// ------------------------------------------------ outward gating (I10)

#[test]
fn push_is_refused_when_the_base_is_not_on_origin() {
    let (_d, git, base, rounds) = three_rounds();
    git.run(&["remote", "add", "origin", "https://github.com/x/y.git"])
        .unwrap();
    // origin holds only an unrelated commit: the base is unpushed work.
    let empty = git.run_with_stdin(&["mktree"], Some("")).unwrap();
    let other = git
        .run(&["commit-tree", empty.trim(), "-m", "elsewhere"])
        .unwrap();
    on_origin(&git, other.trim());
    let incs = stack(&git, &base, &rounds);
    let rec = Recorder::default();
    let got = publish(
        &git,
        &pushable(TaskId::new(), &incs),
        &incs,
        PrMode::Draft,
        &rec,
    )
    .unwrap();
    assert!(rec.calls().is_empty(), "{:?}", rec.calls());
    assert!(got.iter().all(|d| !d.commands.is_empty()));
    let note = got[0].note.clone().unwrap_or_default();
    assert!(note.contains("not on origin"), "{note}");
}

#[test]
fn first_pr_targets_the_source_branch_upstream() {
    let (_d, git, base, rounds) = three_rounds();
    git.run(&["remote", "add", "origin", "https://github.com/x/y.git"])
        .unwrap();
    on_origin(&git, &base);
    git.run(&["branch", "feature", &base]).unwrap();
    git.run(&["update-ref", "refs/remotes/origin/feature", &base])
        .unwrap();
    git.run(&["config", "branch.feature.remote", "origin"])
        .unwrap();
    git.run(&["config", "branch.feature.merge", "refs/heads/feature"])
        .unwrap();
    let incs = stack(&git, &base, &rounds);
    let rec = Recorder::default();
    let t = TaskRecord {
        source_branch: Some("feature".into()),
        ..pushable(TaskId::new(), &incs)
    };
    publish(&git, &t, &incs, PrMode::Draft, &rec).unwrap();
    let calls = rec.calls();
    assert!(calls[1].contains("--base feature --head"), "{calls:?}");
}
