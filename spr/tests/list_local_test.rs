/*
 * `jj spr list --local` run as a program: what it prints and where, and what it
 * leaves alone. How each state is decided is tested in `fake_github_test.rs`.
 */
#![cfg(unix)]

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const PULL_REQUEST: &str = "https://github.com/acme/widgets/pull/7";

/// A repository with one pushed change, and a `PATH` on which `jj` writes down
/// how it was called and `gh` has no token to give.
struct Checkout {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

impl Checkout {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a temp dir");
        let checkout = Self {
            repo: dir.path().join("repo"),
            dir,
        };
        let remote = checkout.path("remote.git");
        for made in ["repo", "bin", "home"] {
            std::fs::create_dir_all(checkout.path(made)).expect("a directory");
        }
        checkout.script(
            "jj",
            &format!(
                "printf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"",
                checkout.path("jj-calls").display(),
                find("jj").display()
            ),
        );
        checkout.script("gh", "exit 1");

        let bare = remote.to_str().unwrap();
        checkout.run("git", &["init", "--bare", "-b", "main", bare]);
        checkout.run("jj", &["git", "init", "--colocate"]);
        for (key, value) in [
            ("user.name", "jj-spr test"),
            ("user.email", "test@example.com"),
            ("spr.githubRepository", "acme/widgets"),
            ("spr.branchPrefix", "spr/test/"),
        ] {
            checkout.run("jj", &["config", "set", "--repo", key, value]);
        }
        checkout.run("jj", &["git", "remote", "add", "origin", bare]);
        checkout.write("seed\n");
        checkout.run("jj", &["commit", "-m", "seed"]);
        checkout.run("jj", &["bookmark", "create", "main", "-r", "@-"]);
        checkout.run("jj", &["git", "push", "-b", "main"]);

        checkout
    }

    /// Push the working copy the way `jj spr diff` does, as a commit of its own
    /// on a branch of its own, record that, and link it to the pull request.
    fn push_change(&self) {
        self.write("pushed\n");
        self.run("jj", &["describe", "-m", "a change"]);
        let tree = self.run("git", &["rev-parse", &format!("{}^{{tree}}", self.at())]);
        let pushed = self.run(
            "git",
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit-tree",
                "-p",
                "main",
                "-m",
                "a change",
                &tree,
            ],
        );
        let refspec = format!("{pushed}:refs/heads/spr/test/a-change");
        self.run("git", &["push", "origin", &refspec]);
        self.run(
            "git",
            &[
                "symbolic-ref",
                "refs/spr/acme/widgets/pull/7",
                "refs/remotes/origin/spr/test/a-change",
            ],
        );
        self.run(
            "jj",
            &[
                "describe",
                "-m",
                &format!("a change\n\nWhat it does.\n\nPull-Request: {PULL_REQUEST}"),
            ],
        );
    }

    fn at(&self) -> String {
        self.run("jj", &["log", "--no-graph", "-r", "@", "-T", "commit_id"])
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.path("bin").join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("a script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("its mode");
    }

    fn write(&self, content: &str) {
        std::fs::write(self.repo.join("file.txt"), content).expect("a test file");
    }

    fn command(&self, program: &str, args: &[&str], dir: &Path) -> Output {
        let path = std::env::var("PATH").expect("PATH");
        Command::new(program)
            .args(args)
            .current_dir(dir)
            .env("PATH", format!("{}:{path}", self.path("bin").display()))
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("home"))
            .env_remove("JJ")
            .env_remove("JJ_CONFIG")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            // Nothing here is to reach a network, so make sure it would show.
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .output()
            .unwrap_or_else(|error| panic!("failed to run {program}: {error}"))
    }

    fn run(&self, program: &str, args: &[&str]) -> String {
        let out = self.command(program, args, &self.repo);
        assert!(
            out.status.success(),
            "{program} {args:?} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn list(&self, args: &[&str], dir: &Path) -> Output {
        let mut argv = vec!["list"];
        argv.extend_from_slice(args);
        self.command(env!("CARGO_BIN_EXE_jj-spr"), &argv, dir)
    }

    /// What `list --local --format json` printed, which has to be all it
    /// printed.
    fn json(&self, dir: &Path) -> serde_json::Value {
        let out = self.list(&["--local", "--format", "json"], dir);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert_eq!(stderr, "");
        serde_json::from_slice(&out.stdout).expect("one JSON object")
    }

    fn operation(&self) -> String {
        self.run(
            "jj",
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "-n1",
                "--no-graph",
                "-T",
                "id",
            ],
        )
    }

    /// Every file under `.git` and `.jj`, with its size.
    fn stored(&self) -> Vec<(PathBuf, u64)> {
        let mut files = Vec::new();
        let mut directories = vec![self.repo.join(".git"), self.repo.join(".jj")];
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(directory).expect("a directory") {
                let entry = entry.expect("an entry");
                let kind = entry.file_type().expect("its type");
                if kind.is_dir() {
                    directories.push(entry.path());
                } else {
                    files.push((entry.path(), entry.metadata().expect("its size").len()));
                }
            }
        }
        files.sort();
        files
    }
}

fn find(program: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{program} should be on PATH"))
}

#[test]
fn the_object_is_what_a_program_is_promised() {
    let checkout = Checkout::new();
    checkout.push_change();
    let commit = checkout.at();
    let pushed = checkout.run("git", &["rev-parse", "origin/spr/test/a-change"]);
    let change = checkout.run(
        "jj",
        &["log", "--no-graph", "-r", "@", "-T", "change_id.short()"],
    );

    assert_eq!(
        checkout.json(&checkout.repo),
        serde_json::json!({
            "version": 1,
            "generated_sections": [["<!-- spr-stack -->", "<!-- /spr-stack -->"]],
            "pull_requests": [{
                "url": PULL_REQUEST,
                "number": 7,
                "local": {
                    "code": "same",
                    "pushed_head": pushed,
                    "commit": commit,
                    "change": change,
                    "title": "a change",
                    "body": "What it does.",
                },
            }],
        })
    );
}

#[test]
fn nothing_to_list_is_an_object_with_nothing_in_it() {
    let checkout = Checkout::new();
    assert_eq!(
        checkout.json(&checkout.repo),
        serde_json::json!({
            "version": 1,
            "generated_sections": [["<!-- spr-stack -->", "<!-- /spr-stack -->"]],
            "pull_requests": [],
        })
    );
}

/// The edit is on disk and jj has not been told: the listing must describe the
/// change as jj last saw it, and leave the telling to somebody else.
#[test]
fn a_dirty_working_copy_is_neither_read_nor_snapshotted() {
    let checkout = Checkout::new();
    checkout.push_change();
    checkout.write("edited since\n");
    let operation = checkout.operation();
    std::fs::remove_file(checkout.path("jj-calls")).expect("the calls so far");
    let stored = checkout.stored();

    let listing = checkout.json(&checkout.repo);
    assert_eq!(listing["pull_requests"][0]["local"]["code"], "same");

    assert_eq!(checkout.stored(), stored, "nothing should be written");
    let calls = std::fs::read_to_string(checkout.path("jj-calls")).expect("jj was called");
    for call in calls.lines() {
        assert!(call.contains("--ignore-working-copy"), "jj {call}");
    }
    assert_eq!(checkout.operation(), operation);

    // Once jj has seen it, so does the listing.
    checkout.run("jj", &["status"]);
    let listing = checkout.json(&checkout.repo);
    assert_eq!(listing["pull_requests"][0]["local"]["code"], "changed");
}

/// Finding the branch gone is no reason to tidy up here.
#[test]
fn a_branch_that_is_gone_is_said_to_be_and_left_recorded() {
    let checkout = Checkout::new();
    checkout.push_change();
    checkout.run("git", &["push", "origin", "--delete", "spr/test/a-change"]);
    let stored = checkout.stored();

    let listing = checkout.json(&checkout.repo);
    let local = &listing["pull_requests"][0]["local"];
    assert_eq!(local["code"], "unknown");
    assert_eq!(local.get("pushed_head"), None);
    let reason = local["reason"].as_str().expect("a reason");
    assert!(reason.contains("`jj-spr list`"), "{reason}");
    assert_eq!(checkout.stored(), stored, "nothing should be written");
}

#[test]
fn only_the_listing_that_asks_github_needs_a_token() {
    let checkout = Checkout::new();
    checkout.push_change();

    let out = checkout.list(&["--format", "json"], &checkout.repo);
    assert!(!out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "",
        "an error is not output"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("GitHub auth token"));

    let out = checkout.list(&["--local"], &checkout.repo);
    assert!(out.status.success());
}

#[test]
fn it_works_from_a_subdirectory_and_from_another_workspace() {
    let checkout = Checkout::new();
    checkout.push_change();
    let listing = checkout.json(&checkout.repo);

    let subdirectory = checkout.repo.join("some/directory");
    std::fs::create_dir_all(&subdirectory).expect("a subdirectory");
    assert_eq!(checkout.json(&subdirectory), listing);

    let workspace = checkout.path("workspace");
    checkout.run("jj", &["workspace", "add", workspace.to_str().unwrap()]);
    assert_eq!(checkout.json(&workspace), listing);
    let subdirectory = workspace.join("directory");
    std::fs::create_dir_all(&subdirectory).expect("a subdirectory");
    assert_eq!(checkout.json(&subdirectory), listing);
}

#[test]
fn every_format_leaves_out_what_only_github_knows() {
    let checkout = Checkout::new();
    checkout.push_change();
    let print = |format: &str| {
        let out = checkout.list(&["--local", "--format", format], &checkout.repo);
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let table = print("table");
    for shown in ["Local", "Same", "a change", PULL_REQUEST] {
        assert!(table.contains(shown), "{table}");
    }
    for left_out in ["Merge", "Reviews", "Comments"] {
        assert!(!table.contains(left_out), "{table}");
    }
    assert_eq!(print("slack"), format!("- a change\n  {PULL_REQUEST}\n"));
    assert!(print("slack-links").contains(PULL_REQUEST));
}

/// What jj prints is parsed, so it must not be dressed up the way the user
/// likes to read it.
#[test]
fn settings_for_reading_jj_in_a_terminal_do_not_matter() {
    let checkout = Checkout::new();
    checkout.push_change();
    let listing = checkout.json(&checkout.repo);

    for (key, value) in [
        ("ui.color", "always"),
        ("ui.log-word-wrap", "true"),
        ("ui.paginate", "auto"),
    ] {
        checkout.run("jj", &["config", "set", "--repo", key, value]);
    }
    assert_eq!(checkout.json(&checkout.repo), listing);
}

/// jj commands that run at the same time each add an operation to the one they
/// started from, and the next one joins the two by writing a third. That is not
/// for a listing to do.
#[test]
fn a_forked_operation_log_is_left_for_jj_to_join() {
    let checkout = Checkout::new();
    checkout.push_change();
    let listing = checkout.json(&checkout.repo);
    let operation = checkout.operation();
    checkout.run("jj", &["bookmark", "create", "one", "-r", "@"]);
    checkout.run(
        "jj",
        &[
            "--at-operation",
            &operation,
            "bookmark",
            "create",
            "two",
            "-r",
            "@",
        ],
    );
    let stored = checkout.stored();

    let out = checkout.list(&["--local", "--format", "json"], &checkout.repo);
    assert_eq!(checkout.stored(), stored, "nothing should be written");
    assert!(!out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    assert!(String::from_utf8_lossy(&out.stderr).contains("operation"));

    checkout.run("jj", &["status"]);
    assert_eq!(checkout.json(&checkout.repo), listing);
}
