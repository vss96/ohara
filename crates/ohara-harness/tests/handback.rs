//! Hand-back increments and stacked branches against temporary repos.

use std::path::Path;
use std::sync::Mutex;

use chrono::Utc;
use ohara_core::task::{CostCents, Deadline, Outcome, TaskId, TaskRecord, TaskState};
use ohara_harness::git::Git;
use ohara_harness::handback::{cut_increments, publish, Increment, Outward, PrMode};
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
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl Outward for Recorder {
    fn run(&self, program: &str, args: &[String], _cwd: &Path) -> Result<String> {
        self.0
            .lock()
            .unwrap()
            .push(format!("{program} {}", args.join(" ")));
        Ok("https://github.com/x/y/pull/1\n".into())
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

#[test]
fn local_only_creates_branches_no_push() {
    let (_d, git, base, rounds) = three_rounds();
    let incs = stack(&git, &base, &rounds);
    let id = TaskId::new();
    let rec = Recorder::default();
    let got = publish(&git, &task(id, true), &incs, PrMode::LocalOnly, &rec).unwrap();
    assert!(
        rec.0.lock().unwrap().is_empty(),
        "nothing leaves the machine"
    );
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
    assert!(rec.0.lock().unwrap().is_empty());
}

#[test]
fn each_increment_stacks_on_previous() {
    let (_d, git, base, rounds) = three_rounds();
    git.run(&["remote", "add", "origin", "https://github.com/x/y.git"])
        .unwrap();
    let incs = stack(&git, &base, &rounds);
    let id = TaskId::new();
    let low = id.to_string().to_lowercase();
    let rec = Recorder::default();
    let got = publish(&git, &task(id, true), &incs, PrMode::Draft, &rec).unwrap();
    for pair in got.windows(2) {
        git.run(&[
            "merge-base",
            "--is-ancestor",
            &pair[0].branch,
            &pair[1].branch,
        ])
        .unwrap();
    }
    let calls = rec.0.lock().unwrap().clone();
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
