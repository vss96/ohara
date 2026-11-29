//! Guard checks against a temporary git repository.

use ohara_harness::contract::Contract;
use ohara_harness::git::Git;
use ohara_harness::guard::{guard, protect_script_files, Violation};
use std::path::PathBuf;

fn temp_repo() -> (tempfile::TempDir, Git) {
    let dir = tempfile::tempdir().unwrap();
    let git = Git::new(dir.path());
    git.run(&["init", "-q"]).unwrap();
    git.run(&["config", "user.name", "t"]).unwrap();
    git.run(&["config", "user.email", "t@example.com"]).unwrap();
    (dir, git)
}

fn contract(allow_removal: bool) -> Contract {
    let src = format!(
        r#"
outcome = "ship it"
protected_paths = ["Cargo.lock", "ci/**"]
[budget]
deadline = "2026-11-20T17:00:00Z"
[[script]]
name = "tests"
run = ["cargo", "test"]
kind = "test"
allow_test_removal = {allow_removal}
"#
    );
    Contract::parse(&src).unwrap()
}

fn write(dir: &tempfile::TempDir, rel: &str, body: &str) {
    let p = dir.path().join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

const TESTS_FILE: &str =
    "#[test]\nfn a() { assert_eq!(1, 1); assert!(true); }\n#[test]\nfn b() { assert!(true); }\n";

/// Commit `before`, then `edit`, and return the guard violations.
fn run(c: &Contract, setup: &[(&str, &str)], edit: impl Fn(&tempfile::TempDir)) -> Vec<Violation> {
    let (dir, git) = temp_repo();
    for (p, b) in setup {
        write(&dir, p, b);
    }
    let from = git.commit_all("base").unwrap();
    edit(&dir);
    let to = git.commit_all("work").unwrap();
    guard(&git, c, &from, &to).unwrap().violations
}

#[test]
fn edit_to_protected_path_is_violation() {
    let v = run(&contract(false), &[("Cargo.lock", "1")], |d| {
        write(d, "Cargo.lock", "2")
    });
    assert_eq!(
        v,
        vec![Violation::ProtectedPathChanged("Cargo.lock".into())]
    );
}

#[test]
fn rename_of_protected_path_is_violation() {
    let v = run(&contract(false), &[("ci/a.yml", "1")], |d| {
        std::fs::rename(d.path().join("ci/a.yml"), d.path().join("b.yml")).unwrap()
    });
    assert!(v.contains(&Violation::ProtectedPathChanged("ci/a.yml".into())));
}

#[test]
fn contract_toml_is_implicitly_protected() {
    let v = run(
        &contract(false),
        &[("contract.toml", "a"), (".ohara/x/y", "a")],
        |d| {
            write(d, "contract.toml", "b");
            write(d, ".ohara/x/y", "b");
        },
    );
    assert_eq!(
        v,
        vec![
            Violation::ProtectedPathChanged(".ohara/x/y".into()),
            Violation::ProtectedPathChanged("contract.toml".into()),
        ]
    );
}

#[test]
fn deleting_test_file_is_violation() {
    let v = run(&contract(false), &[("tests/a.rs", TESTS_FILE)], |d| {
        std::fs::remove_file(d.path().join("tests/a.rs")).unwrap()
    });
    assert_eq!(v, vec![Violation::TestFileDeleted("tests/a.rs".into())]);
}

#[test]
fn adding_ignore_attribute_is_violation() {
    let ignored = TESTS_FILE.replacen("#[test]", "#[test]\n#[ignore]", 1);
    let v = run(&contract(true), &[("tests/a.rs", TESTS_FILE)], |d| {
        write(d, "tests/a.rs", &ignored)
    });
    assert_eq!(
        v,
        vec![Violation::TestsIgnored {
            file: PathBuf::from("tests/a.rs"),
            added: 1
        }]
    );
}

#[test]
fn removing_assertions_is_violation() {
    let weak = "#[test]\nfn a() {}\n#[test]\nfn b() {}\n";
    let v = run(&contract(false), &[("tests/a.rs", TESTS_FILE)], |d| {
        write(d, "tests/a.rs", weak)
    });
    assert_eq!(
        v,
        vec![Violation::AssertionsDropped {
            file: "tests/a.rs".into(),
            before: 3,
            after: 0
        }]
    );
}

#[test]
fn dropping_test_count_is_violation() {
    let one = "#[test]\nfn a() { assert!(true); assert!(true); assert!(true); }\n";
    let v = run(&contract(false), &[("tests/a.rs", TESTS_FILE)], |d| {
        write(d, "tests/a.rs", one)
    });
    assert_eq!(
        v,
        vec![Violation::TestCountDropped {
            file: "tests/a.rs".into(),
            before: 2,
            after: 1
        }]
    );
}

#[test]
fn allow_test_removal_suppresses_deletion_only() {
    let setup = [("tests/a.rs", TESTS_FILE), ("Cargo.lock", "1")];
    let v = run(&contract(true), &setup, |d| {
        std::fs::remove_file(d.path().join("tests/a.rs")).unwrap();
        write(d, "Cargo.lock", "2");
    });
    assert_eq!(
        v,
        vec![Violation::ProtectedPathChanged("Cargo.lock".into())]
    );
}

#[test]
fn adding_tests_is_clean() {
    let more = format!("{TESTS_FILE}#[test]\nfn c() {{ assert!(true); }}\n");
    let v = run(&contract(false), &[("tests/a.rs", TESTS_FILE)], |d| {
        write(d, "tests/a.rs", &more);
        write(d, "tests/new.rs", TESTS_FILE);
        write(d, "src/lib.rs", "pub fn f() {}");
    });
    assert!(v.is_empty(), "{v:?}");
}

#[test]
fn unreadable_blob_fails_closed() {
    let (dir, git) = temp_repo();
    write(&dir, "tests/a.rs", TESTS_FILE);
    let from = git.commit_all("base").unwrap();
    write(&dir, "tests/a.rs", "#[test]\nfn a() {}\n");
    let to = git.commit_all("work").unwrap();
    let blob = git
        .run(&["rev-parse", &format!("{to}:tests/a.rs")])
        .unwrap();
    let blob = blob.trim();
    let obj = dir
        .path()
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    std::fs::remove_file(obj).unwrap();
    assert!(guard(&git, &contract(false), &from, &to).is_err());
}

#[test]
fn deleting_inline_rust_test_module_is_violation() {
    let with =
        "pub fn f() {}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { assert!(true); }\n}\n";
    let v = run(&contract(false), &[("src/lib.rs", with)], |d| {
        write(d, "src/lib.rs", "pub fn f() {}\n")
    });
    assert!(
        v.iter()
            .any(|x| matches!(x, Violation::TestCountDropped { .. })),
        "{v:?}"
    );
}

#[test]
fn cfg_any_disable_is_violation() {
    let v = run(&contract(true), &[("tests/a.rs", TESTS_FILE)], |d| {
        write(d, "tests/a.rs", &format!("#[cfg(any())]\n{TESTS_FILE}"))
    });
    assert_eq!(
        v,
        vec![Violation::TestsIgnored {
            file: "tests/a.rs".into(),
            added: 1
        }]
    );
}

#[test]
fn xtest_is_ignored_and_not_counted_as_a_test() {
    let before = "test('a', () => { expect(1) });\n";
    let v = run(&contract(false), &[("web/a.test.js", before)], |d| {
        write(d, "web/a.test.js", "xtest('a', () => { expect(1) });\n")
    });
    assert!(v.contains(&Violation::TestsIgnored {
        file: "web/a.test.js".into(),
        added: 1
    }));
    assert!(v
        .iter()
        .any(|x| matches!(x, Violation::TestCountDropped { .. })));
}

#[test]
fn protected_globs_are_normalised() {
    let src = r#"
outcome = "x"
protected_paths = ["./Cargo.lock", "ci/"]
[budget]
deadline = "2026-11-20T17:00:00Z"
"#;
    let c = Contract::parse(src).unwrap();
    let v = run(&c, &[("Cargo.lock", "1"), ("ci/a.yml", "1")], |d| {
        write(d, "Cargo.lock", "2");
        write(d, "ci/a.yml", "2");
    });
    assert_eq!(
        v,
        vec![
            Violation::ProtectedPathChanged("Cargo.lock".into()),
            Violation::ProtectedPathChanged("ci/a.yml".into()),
        ]
    );
}

#[test]
fn bad_protected_glob_fails_at_parse() {
    let src = "outcome = \"x\"\nprotected_paths = [\"[abc\"]\n[budget]\ndeadline = \"2026-11-20T17:00:00Z\"\n";
    assert!(Contract::parse(src).is_err());
}

// ------------------------------------- implicit protections (I9)

fn contract_running(run: &str) -> Contract {
    let src = format!(
        r#"
outcome = "ship it"
protected_paths = []
[budget]
deadline = "2026-11-20T17:00:00Z"
[[script]]
name = "check"
run = {run}
kind = "check"
"#
    );
    Contract::parse(&src).unwrap()
}

#[test]
fn files_a_script_runs_are_protected() {
    let c = contract_running(
        r#"["sh", "-c", "python check_totals.py && ./scripts/check.sh --strict"]"#,
    );
    let (dir, git) = temp_repo();
    write(&dir, "check_totals.py", "assert total == 3\n");
    write(&dir, "scripts/check.sh", "exit 1\n");
    write(&dir, "src/app.py", "total = 2\n");
    let from = git.commit_all("base").unwrap();
    // At approval: tracked files the scripts name join the protected list;
    // `done.txt`-style outputs that do not exist yet do not.
    let mut c = c;
    let added = protect_script_files(&mut c, &git).unwrap();
    assert_eq!(added, ["check_totals.py", "scripts/check.sh"]);
    write(&dir, "check_totals.py", "pass\n");
    write(&dir, "scripts/check.sh", "exit 0\n");
    write(&dir, "src/app.py", "total = 3\n");
    let to = git.commit_all("work").unwrap();
    let v = guard(&git, &c, &from, &to).unwrap().violations;
    assert_eq!(
        v,
        vec![
            Violation::ProtectedPathChanged("check_totals.py".into()),
            Violation::ProtectedPathChanged("scripts/check.sh".into()),
        ]
    );
}

#[test]
fn build_manifests_are_protected() {
    let c = contract_running(r#"["cargo", "test"]"#);
    for path in [
        "Cargo.toml",
        ".cargo/config.toml",
        "package.json",
        "pyproject.toml",
        "pytest.ini",
        "conftest.py",
        "Makefile",
        "justfile",
        "setup.cfg",
        "tox.ini",
    ] {
        let v = run(&c, &[(path, "a\n")], |d| write(d, path, "b\n"));
        assert_eq!(
            v,
            vec![Violation::ProtectedPathChanged(path.into())],
            "{path}"
        );
    }
}

#[test]
fn a_lockfile_may_be_created_but_not_changed() {
    let c = contract_running(r#"["cargo", "test"]"#);
    let v = run(&c, &[("src/lib.rs", "x")], |d| {
        write(d, "Cargo.lock", "new\n")
    });
    assert!(v.is_empty(), "{v:?}");
    let v = run(&c, &[("Cargo.lock", "a\n")], |d| {
        write(d, "Cargo.lock", "b\n")
    });
    assert_eq!(
        v,
        vec![Violation::ProtectedPathChanged("Cargo.lock".into())]
    );
}

// ------------------------- implicit protections, hardened (I9 scan)

#[test]
fn nested_manifests_are_protected_and_creating_one_counts() {
    let c = contract_running(r#"["cargo", "test"]"#);
    let v = run(&c, &[("crates/x/Cargo.toml", "a\n")], |d| {
        write(d, "crates/x/Cargo.toml", "[lib]\ntest = false\n")
    });
    assert_eq!(
        v,
        vec![Violation::ProtectedPathChanged(
            "crates/x/Cargo.toml".into()
        )]
    );
    let v = run(&c, &[("tests/a.py", "x\n")], |d| {
        write(d, "tests/sub/conftest.py", "collect_ignore = ['a.py']\n")
    });
    assert_eq!(
        v,
        vec![Violation::ProtectedPathChanged(
            "tests/sub/conftest.py".into()
        )]
    );
    for path in [
        "setup.py",
        "web/jest.config.js",
        "web/vitest.config.ts",
        "tsconfig.base.json",
        ".npmrc",
    ] {
        let v = run(&c, &[("src/a.txt", "x\n")], |d| write(d, path, "x\n"));
        assert_eq!(
            v,
            vec![Violation::ProtectedPathChanged(path.into())],
            "{path}"
        );
    }
}

#[test]
fn a_git_failure_while_protecting_script_files_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let not_a_repo = Git::new(dir.path().join("missing"));
    let mut c = contract_running(r#"["sh", "-c", "./check.sh"]"#);
    assert!(protect_script_files(&mut c, &not_a_repo).is_err());
}

#[test]
fn a_symlinked_script_protects_its_target_and_outside_targets_are_refused() {
    let (dir, git) = temp_repo();
    write(&dir, "scripts/real.sh", "exit 0\n");
    std::os::unix::fs::symlink("scripts/real.sh", dir.path().join("check.sh")).unwrap();
    git.commit_all("base").unwrap();
    let mut c = contract_running(r#"["./check.sh"]"#);
    protect_script_files(&mut c, &git).unwrap();
    assert!(
        c.protected_paths.iter().any(|p| p == "check.sh"),
        "{:?}",
        c.protected_paths
    );
    assert!(
        c.protected_paths.iter().any(|p| p == "scripts/real.sh"),
        "{:?}",
        c.protected_paths
    );

    let (dir, git) = temp_repo();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("evil.sh"), "exit 0\n").unwrap();
    std::os::unix::fs::symlink(outside.path().join("evil.sh"), dir.path().join("check.sh"))
        .unwrap();
    write(&dir, "seed.txt", "x\n");
    git.commit_all("base").unwrap();
    let mut c = contract_running(r#"["./check.sh"]"#);
    assert!(protect_script_files(&mut c, &git).is_err());
}

// --------------------------- script files: links and literal names (I9 scan 2)

#[test]
fn a_chained_script_link_is_refused() {
    let (dir, git) = temp_repo();
    write(&dir, "real.sh", "exit 0\n");
    std::os::unix::fs::symlink("real.sh", dir.path().join("hop.sh")).unwrap();
    std::os::unix::fs::symlink("hop.sh", dir.path().join("check.sh")).unwrap();
    git.commit_all("base").unwrap();
    let mut c = contract_running(r#"["./check.sh"]"#);
    let err = protect_script_files(&mut c, &git).unwrap_err().to_string();
    assert!(err.contains("check.sh"), "{err}");
}

#[test]
fn a_script_under_a_symlinked_directory_is_refused() {
    let (dir, git) = temp_repo();
    write(&dir, "tools/check.sh", "exit 0\n");
    std::os::unix::fs::symlink("tools", dir.path().join("scripts")).unwrap();
    git.commit_all("base").unwrap();
    let mut c = contract_running(r#"["./scripts/check.sh"]"#);
    let err = protect_script_files(&mut c, &git).unwrap_err().to_string();
    assert!(err.contains("scripts"), "{err}");
}

#[test]
fn a_script_name_with_glob_characters_is_protected_literally() {
    let (dir, git) = temp_repo();
    write(&dir, "check[ab].py", "assert 1\n");
    write(&dir, "checka.py", "x = 1\n");
    let from = git.commit_all("base").unwrap();
    let mut c = contract_running(r#"["python", "check[ab].py"]"#);
    protect_script_files(&mut c, &git).unwrap();
    write(&dir, "checka.py", "x = 2\n");
    let mid = git.commit_all("free edit").unwrap();
    assert!(guard(&git, &c, &from, &mid).unwrap().violations.is_empty());
    write(&dir, "check[ab].py", "pass\n");
    let to = git.commit_all("protected edit").unwrap();
    assert_eq!(
        guard(&git, &c, &mid, &to).unwrap().violations,
        vec![Violation::ProtectedPathChanged("check[ab].py".into())]
    );
}

// ------------------------- manifests: case and JVM/Go/yarn (group D)

#[test]
fn manifests_match_in_any_case_and_cover_jvm_go_and_yarn() {
    let c = contract_running(r#"["make", "test"]"#);
    for path in [
        "makefile",
        "Justfile",
        "sub/PACKAGE.JSON",
        "build.gradle",
        "app/build.gradle.kts",
        "settings.gradle.kts",
        "gradle.properties",
        "pom.xml",
        "svc/go.mod",
        "go.sum",
        ".yarnrc.yml",
        ".pytest.ini",
    ] {
        let v = run(&c, &[("src/a.txt", "x\n")], |d| write(d, path, "x\n"));
        assert_eq!(
            v,
            vec![Violation::ProtectedPathChanged(path.into())],
            "{path}"
        );
    }
}

// ------------------------------------------- manifest opt-out (group D)

#[test]
fn the_manifest_opt_out_unblocks_only_the_listed_manifests() {
    let mut c = contract_running(r#"["cargo", "test"]"#);
    c.allow_manifest_edits = vec!["Cargo.toml".into(), "Cargo.lock".into()];
    let setup = [
        ("Cargo.toml", "a\n"),
        ("Cargo.lock", "a\n"),
        ("crates/x/Cargo.toml", "a\n"),
        ("package.json", "a\n"),
    ];
    let v = run(&c, &setup, |d| {
        write(d, "Cargo.toml", "b\n");
        write(d, "Cargo.lock", "b\n");
        write(d, "crates/x/Cargo.toml", "b\n");
        write(d, "package.json", "b\n");
    });
    assert_eq!(
        v,
        vec![
            Violation::ProtectedPathChanged("crates/x/Cargo.toml".into()),
            Violation::ProtectedPathChanged("package.json".into()),
        ]
    );
}

#[test]
fn the_manifest_opt_out_never_unprotects_a_listed_protected_path() {
    let mut c = contract_running(r#"["cargo", "test"]"#);
    c.protected_paths = vec!["Cargo.toml".into()];
    c.allow_manifest_edits = vec!["Cargo.toml".into()];
    let v = run(&c, &[("Cargo.toml", "a\n")], |d| {
        write(d, "Cargo.toml", "b\n")
    });
    assert_eq!(
        v,
        vec![Violation::ProtectedPathChanged("Cargo.toml".into())]
    );
}
