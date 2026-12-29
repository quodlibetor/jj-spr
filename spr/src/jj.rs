/*
 * Copyright (c) Radical HQ Limited
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::{
    collections::HashMap,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::{
    config::Config,
    error::{Error, Result, ResultExt},
    message::{
        MessageSection, MessageSectionsMap, build_commit_message, has_legacy_labels, parse_message,
    },
};
use git2::Oid;

/// The changes to read a stack order out of: the ones `jj log` shows by
/// default, which for the usual configuration is every local change that has
/// not landed yet.
///
/// The commits `jj spr diff` pushes to the pull request branches are in the
/// repository too, and are mutable in the same sense, but they are built from
/// scratch by [`Jujutsu::create_derived_commit`] and so carry none of the
/// commit message's sections. Without a `Pull-Request` trailer they cannot be
/// mistaken for the local change they were made from.
const LOCAL_CHANGES_REVSET: &str = "mutable()";

/// What a run would do to a pull request's generated stack section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackChange {
    /// The pull request has no section and would gain one.
    Added,
    /// The pull request is no longer in a stack, so its section would go.
    Removed,
    /// The section is there but describes a different stack.
    Rewritten,
}

impl StackChange {
    pub fn describe(self) -> &'static str {
        match self {
            StackChange::Added => "would add the PR stack section",
            StackChange::Removed => "would remove the PR stack section",
            StackChange::Rewritten => "would rewrite the PR stack section",
        }
    }
}

#[derive(Debug)]
pub struct PreparedCommit {
    pub oid: Oid,
    pub short_id: String,
    pub parent_oid: Oid,
    pub message: MessageSectionsMap,
    pub pull_request_number: Option<u64>,
    pub message_changed: bool,
}

/// What jj knows about a change that its git commit does not say.
#[derive(Clone, Debug)]
pub struct ChangeDetails {
    /// Short, for display.
    pub change_id: String,
    /// Whether jj recorded a conflict in the change. The git tree of such a
    /// commit is not the change's files: jj stores each side of the conflict in
    /// a directory of its own, beside a note saying so.
    pub conflict: bool,
    /// Whether the same goes for the commit the change is on.
    pub parent_conflict: bool,
}

pub struct Jujutsu {
    repo_path: PathBuf,
    jj_bin: PathBuf,
    ignore_working_copy: bool,
    pub git_repo: git2::Repository,
}

impl Jujutsu {
    pub fn new(current_path: PathBuf) -> Result<Self> {
        let jj_bin = get_jj_bin();
        let workspace_root = discover_workspace_root(&jj_bin, &current_path)?;
        let git_repo = find_git_repo(&workspace_root)?;

        Ok(Self {
            repo_path: workspace_root,
            jj_bin,
            ignore_working_copy: false,
            git_repo,
        })
    }

    /// Only read: jj neither snapshots the working copy nor updates it, so edits
    /// made since the last jj command are not seen, and the operation log is left
    /// as it is even where jj commands that ran at the same time have forked it.
    /// Until a jj command joins such a fork, there is no one state to read, and
    /// reading fails.
    pub fn ignoring_working_copy(mut self) -> Self {
        self.ignore_working_copy = true;
        self
    }

    pub fn git_command(&self) -> tokio::process::Command {
        let git_repo_path = self.git_repo.path();
        let mut cmd = tokio::process::Command::new("git");
        cmd.arg("--git-dir").arg(git_repo_path);
        cmd
    }

    pub fn get_prepared_commit_for_revision(
        &self,
        config: &Config,
        revision: &str,
    ) -> Result<PreparedCommit> {
        let commit_oid = self.resolve_revision_to_commit_id(revision)?;
        self.prepare_commit(config, commit_oid)
    }

    pub fn get_master_base_for_commit(&self, config: &Config, commit_oid: Oid) -> Result<Oid> {
        // Find the merge base between the commit and master.
        // Use git2 to resolve the ref directly rather than jj CLI, since
        // config.master_ref.local() returns a git ref path (e.g.
        // "refs/remotes/origin/main") which is not a valid jj revset.
        let master_oid = self.resolve_reference(config.master_ref.local())?;
        let merge_base = self.git_repo.merge_base(commit_oid, master_oid)?;
        Ok(merge_base)
    }

    /// Get every commit in the stack that `top_change_id` belongs to, bottom-up.
    ///
    /// The stack is everything after `base_oid` up to that change, plus the
    /// change's descendants — which is what a reader of any one of its PRs
    /// wants to see, regardless of the revisions this run was asked to push.
    /// `base_oid` is the commit the stack sits on and is itself excluded.
    ///
    /// Both arguments are resolved identities rather than anything the user
    /// typed, which is what keeps this honest: a revision string would have to
    /// be re-parsed here, and could then disagree with the range the caller
    /// actually acted on. A change id is used for the top because it survives
    /// the commit rewriting that `rewrite_commit_messages` does — a commit id
    /// captured beforehand would be stale by the time this runs.
    ///
    /// Assumes the stack is linear. If the change has forked descendants they
    /// are all returned, and the caller will render them as one stack — a known
    /// limitation.
    pub fn get_stack_commits(
        &self,
        config: &Config,
        base_oid: Oid,
        top_change_id: &str,
    ) -> Result<Vec<PreparedCommit>> {
        self.get_prepared_commits_for_revset(
            config,
            &format!("(({base_oid})..({top_change_id})) | (({top_change_id})::)"),
        )
    }

    pub fn get_prepared_commits_from_to(
        &self,
        config: &Config,
        from_revision: &str,
        to_revision: &str,
        is_inclusive: bool,
    ) -> Result<Vec<PreparedCommit>> {
        // Get commit range using jj
        let operator = if is_inclusive { "::" } else { ".." };
        self.get_prepared_commits_for_revset(
            config,
            &format!("{}{}{}", from_revision, operator, to_revision),
        )
    }

    /// Prepare every commit a revset selects, oldest first.
    pub fn get_prepared_commits_for_revset(
        &self,
        config: &Config,
        revset: &str,
    ) -> Result<Vec<PreparedCommit>> {
        let output = self.run_captured_with_args([
            "log",
            "--no-graph",
            "-r",
            revset,
            "--template",
            "commit_id ++ \"\\n\"",
        ])?;

        let mut commits = Vec::new();
        for line in output.lines() {
            let line = line.trim();
            if !line.is_empty() {
                let commit_oid = Oid::from_str(line).map_err(|e| {
                    Error::new(format!("Failed to parse commit ID '{}': {}", line, e))
                })?;
                commits.push(self.prepare_commit(config, commit_oid)?);
            }
        }

        commits.reverse();

        Ok(commits)
    }

    /// Every local change that has not landed, in `jj log` order: newest first.
    pub fn get_local_changes(&self, config: &Config) -> Result<Vec<PreparedCommit>> {
        let mut changes = self.get_prepared_commits_for_revset(config, LOCAL_CHANGES_REVSET)?;
        changes.reverse();

        Ok(changes)
    }

    /// What only jj knows about each of `commit_oids`, asked once for all of
    /// them.
    pub fn get_change_details(&self, commit_oids: &[Oid]) -> Result<HashMap<Oid, ChangeDetails>> {
        if commit_oids.is_empty() {
            return Ok(HashMap::new());
        }

        let output = self.run_captured_with_args([
            "log",
            "--no-graph",
            "-r",
            &any_of(commit_oids),
            "--template",
            r#"commit_id ++ " " ++ change_id.short() ++ " " ++ if(conflict, "conflict", "-") ++ " " ++ parents.map(|parent| if(parent.conflict(), "conflict", "-")).join(" ") ++ "\n""#,
        ])?;

        Ok(output
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(' ');
                Some((
                    Oid::from_str(fields.next()?).ok()?,
                    ChangeDetails {
                        change_id: fields.next()?.to_string(),
                        conflict: fields.next()? == "conflict",
                        // jj lists parents in git's order, and a pull request
                        // is made from the diff against the first.
                        parent_conflict: fields.next() == Some("conflict"),
                    },
                ))
            })
            .collect())
    }

    /// The pull requests of `changes`, grouped into stacks.
    ///
    /// Each group is one stack, and holds the pull request numbers of that
    /// stack's changes in `jj log` order: newest change first, so a stack
    /// reads top down the way `jj log` prints it. Groups themselves are in the
    /// order their newest change appears in the log.
    ///
    /// A change that carries no pull request is left out, but it still joins
    /// the changes on either side of it into one stack, because the dependency
    /// between them is real whether or not the change between has been pushed.
    pub fn get_pull_request_stacks(&self, changes: &[PreparedCommit]) -> Result<Vec<Vec<u64>>> {
        let position: HashMap<Oid, usize> = changes
            .iter()
            .enumerate()
            .map(|(index, change)| (change.oid, index))
            .collect();

        let mut pull_requests = Vec::with_capacity(changes.len());
        let mut parents = Vec::with_capacity(changes.len());
        for change in changes {
            pull_requests.push(change.pull_request_number);
            parents.push(
                self.git_repo
                    .find_commit(change.oid)?
                    .parent_ids()
                    .filter_map(|parent| position.get(&parent).copied())
                    .collect(),
            );
        }

        Ok(group_into_stacks(&pull_requests, &parents))
    }

    /// The commits each of `commit_oids` and its earlier versions were
    /// rewritten from, as far back as jj remembers.
    pub fn get_predecessors(&self, commit_oids: &[Oid]) -> Result<HashMap<Oid, Vec<Oid>>> {
        if commit_oids.is_empty() {
            return Ok(HashMap::new());
        }

        let output = self.run_captured_with_args([
            "evolog",
            "--no-graph",
            "-r",
            &any_of(commit_oids),
            "--template",
            r#"commit.commit_id() ++ " " ++ predecessors.map(|commit| commit.commit_id()).join(" ") ++ "\n""#,
        ])?;

        Ok(output
            .lines()
            .filter_map(|line| {
                let mut oids = line.split_whitespace().map(Oid::from_str);
                Some((
                    oids.next()?.ok()?,
                    oids.filter_map(|oid| oid.ok()).collect(),
                ))
            })
            .collect())
    }

    pub fn check_no_uncommitted_changes(&self) -> Result<()> {
        let output = self.run_captured_with_args(["status"])?;

        // Check if there are any changes
        // Jujutsu reports "The working copy has no changes" when clean
        if output.trim().is_empty()
            || output.contains("No changes.")
            || output.contains("The working copy has no changes")
        {
            Ok(())
        } else {
            Err(Error::new(format!(
                "You have uncommitted changes:\n{}",
                output
            )))
        }
    }

    pub fn get_all_ref_names(&self) -> Result<std::collections::HashSet<String>> {
        // Use git for ref names since jj doesn't expose them directly
        let refs = self.git_repo.references()?;
        let mut ref_names = std::collections::HashSet::new();

        for reference in refs {
            let reference = reference?;
            if let Ok(name) = reference.name() {
                ref_names.insert(name.to_string());
            }
        }

        Ok(ref_names)
    }

    pub fn resolve_reference(&self, ref_name: &str) -> Result<Oid> {
        let reference = self.git_repo.find_reference(ref_name)?;
        reference
            .target()
            .ok_or_else(|| Error::new(format!("Reference {} has no target", ref_name)))
    }

    pub fn get_tree_oid_for_commit(&self, commit_oid: Oid) -> Result<Oid> {
        let commit = self.git_repo.find_commit(commit_oid)?;
        Ok(commit.tree()?.id())
    }

    pub fn create_derived_commit(
        &self,
        original_commit_oid: Oid,
        message: &str,
        tree_oid: Oid,
        parent_oids: &[Oid],
    ) -> Result<Oid> {
        let original_commit = self.git_repo.find_commit(original_commit_oid)?;
        let tree = self.git_repo.find_tree(tree_oid)?;

        let mut parents = Vec::new();
        for &oid in parent_oids {
            parents.push(self.git_repo.find_commit(oid)?);
        }
        let parent_refs: Vec<_> = parents.iter().collect();

        // Take the user/email from the existing commit but make a new signature which has a
        // timestamp of now.
        let committer = git2::Signature::now(
            String::from_utf8_lossy(original_commit.committer().name_bytes()).as_ref(),
            String::from_utf8_lossy(original_commit.committer().email_bytes()).as_ref(),
        )?;

        // The author signature should reference the same user as the original commit, but we set
        // the timestamp to now, so this commit shows up in GitHub's timeline in the right place.
        let author = git2::Signature::now(
            String::from_utf8_lossy(original_commit.author().name_bytes()).as_ref(),
            String::from_utf8_lossy(original_commit.author().email_bytes()).as_ref(),
        )?;

        Ok(self
            .git_repo
            .commit(None, &author, &committer, message, &tree, &parent_refs)?)
    }

    pub fn cherrypick(&self, commit_oid: Oid, onto_oid: Oid) -> Result<git2::Index> {
        let commit = self.git_repo.find_commit(commit_oid)?;
        let onto_commit = self.git_repo.find_commit(onto_oid)?;
        let _commit_tree = commit.tree()?;
        let _onto_tree = onto_commit.tree()?;
        let _base_tree = if commit.parents().count() > 0 {
            commit.parent(0)?.tree()?
        } else {
            // For initial commit, use empty tree
            let empty_tree_oid = self.git_repo.treebuilder(None)?.write()?;
            self.git_repo.find_tree(empty_tree_oid)?
        };

        let index = self.git_repo.cherrypick_commit(
            &commit,
            &onto_commit,
            0,
            Some(&git2::MergeOptions::new()),
        )?;
        Ok(index)
    }

    pub fn write_index(&self, mut index: git2::Index) -> Result<Oid> {
        Ok(index.write_tree_to(&self.git_repo)?)
    }

    pub fn rewrite_commit_messages(&self, commits: &mut [PreparedCommit]) -> Result<()> {
        if commits.is_empty() {
            return Ok(());
        }

        // Use jj describe to update commit messages, but only for commits that actually changed
        for prepared_commit in commits.iter_mut() {
            // Only update commits whose messages were actually modified
            if !prepared_commit.message_changed {
                continue;
            }

            let new_message = build_commit_message(&prepared_commit.message);

            // Get the change ID for this commit
            let change_id = self.get_change_id_for_commit(prepared_commit.oid)?;

            // Update the commit message using jj describe
            let mut cmd = Command::new(&self.jj_bin);
            cmd.args(["describe", "-r", &change_id, "-m", &new_message])
                .current_dir(&self.repo_path)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            let output = cmd.output()?;
            if !output.status.success() {
                return Err(Error::new(format!(
                    "Failed to update commit message: {}",
                    String::from_utf8_lossy(&output.stderr)
                )));
            }

            // Reset the flag after successful update
            prepared_commit.message_changed = false;
        }

        Ok(())
    }

    fn prepare_commit(&self, config: &Config, commit_oid: Oid) -> Result<PreparedCommit> {
        let commit = self.git_repo.find_commit(commit_oid)?;
        let short_id = format!("{:.7}", commit_oid);

        let parent_oid = if commit.parents().count() > 0 {
            commit.parent(0)?.id()
        } else {
            // For initial commit, use a null OID or the commit itself
            commit_oid
        };

        let message_text = commit.message().unwrap_or("").to_string();
        let message = parse_message(&message_text, MessageSection::Title);

        let pull_request_number = message
            .get(&MessageSection::PullRequest)
            .and_then(|url| config.parse_pull_request_field(url));

        Ok(PreparedCommit {
            oid: commit_oid,
            short_id,
            parent_oid,
            message,
            pull_request_number,
            // A description still labelled the old way is written back by
            // whichever command next rewrites messages, so it gets trailers.
            message_changed: has_legacy_labels(&message_text),
        })
    }

    fn resolve_revision_to_commit_id(&self, revision: &str) -> Result<Oid> {
        let output = self.run_captured_with_args([
            "log",
            "--no-graph",
            "-r",
            revision,
            "--template",
            "commit_id",
        ])?;

        let commit_id_str = output.trim();
        Oid::from_str(commit_id_str).map_err(|e| {
            Error::new(format!(
                "Failed to parse commit ID '{}' from jj output: {}",
                commit_id_str, e
            ))
        })
    }

    /// The change id of each of `commit_oids`, asked of jj once for all of
    /// them.
    pub fn get_change_ids(
        &self,
        commit_oids: &[Oid],
    ) -> Result<std::collections::HashMap<Oid, String>> {
        if commit_oids.is_empty() {
            return Ok(Default::default());
        }

        let output = self.run_captured_with_args([
            "log",
            "--no-graph",
            "-r",
            &any_of(commit_oids),
            "--template",
            r#"commit_id ++ " " ++ change_id ++ "\n""#,
        ])?;

        Ok(output
            .lines()
            .filter_map(|line| {
                let (commit, change) = line.split_once(' ')?;
                Some((Oid::from_str(commit).ok()?, change.to_string()))
            })
            .collect())
    }

    /// The shortest unambiguous change id and commit id each of `change_ids`
    /// has now, keyed by the change id given, asked of jj once for all of them.
    pub fn get_short_ids(
        &self,
        change_ids: &[String],
    ) -> Result<std::collections::HashMap<String, (String, String)>> {
        if change_ids.is_empty() {
            return Ok(Default::default());
        }

        let output = self.run_captured_with_args([
            "log",
            "--no-graph",
            "-r",
            &change_ids.join(" | "),
            "--template",
            r#"change_id ++ " " ++ change_id.shortest(8) ++ " " ++ commit_id.shortest(8) ++ "\n""#,
        ])?;

        Ok(output
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let (change, short_change, short_commit) =
                    (fields.next()?, fields.next()?, fields.next()?);
                Some((
                    change.to_string(),
                    (short_change.to_string(), short_commit.to_string()),
                ))
            })
            .collect())
    }

    pub fn get_change_id_for_commit(&self, commit_oid: Oid) -> Result<String> {
        // Get the change ID for a given commit OID
        let output = self.run_captured_with_args([
            "log",
            "--no-graph",
            "-r",
            &commit_oid.to_string(),
            "--template",
            "change_id",
        ])?;

        Ok(output.trim().to_string())
    }

    fn run_captured_with_args<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = Command::new(&self.jj_bin);
        // The output is parsed, so the user's settings must not colour or wrap
        // it.
        command.args([
            "--color=never",
            "--no-pager",
            "--config=ui.log-word-wrap=false",
        ]);
        if self.ignore_working_copy {
            // Naming the operation is what keeps jj from joining a forked
            // operation log, which it does by writing to it.
            command.args(["--ignore-working-copy", "--at-operation=@"]);
            command.stdin(Stdio::null());
            command.stderr(Stdio::piped());
        }
        command.args(args);
        command.current_dir(&self.repo_path);
        command.stdout(Stdio::piped());

        let run = |command: &mut Command| {
            command
                .spawn()
                .context("jj failed to spawn".to_string())?
                .wait_with_output()
                .context("failed to wait for jj to exit".to_string())
        };
        let mut output = run(&mut command)?;
        if self.ignore_working_copy && !output.status.success() {
            // For a moment while another jj command finishes, its operation and
            // the one before are both the latest.
            std::thread::sleep(std::time::Duration::from_millis(100));
            output = run(&mut command)?;
        }

        if output.status.success() {
            let output = String::from_utf8(output.stdout)
                .context("jujutsu output was not valid UTF-8".to_string())?;
            Ok(output)
        } else {
            Err(Error::new(format!(
                "jujutsu exited with code {}, stderr:\n{}",
                output
                    .status
                    .code()
                    .map_or_else(|| "(unknown)".to_string(), |c| c.to_string()),
                String::from_utf8_lossy(&output.stderr)
            )))
        }
    }
}

/// A revset of exactly these commits.
fn any_of(commit_oids: &[Oid]) -> String {
    commit_oids
        .iter()
        .map(Oid::to_string)
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Gather the pull requests of a set of changes into one list per stack.
///
/// A stack is a connected run of the local ancestry graph: `parents[i]` holds
/// the positions of change `i`'s parents that are themselves in the set, and
/// changes joined by such a parent link belong to the same stack. Changes
/// without a pull request are still linked through — the dependency they
/// create is real whether or not they have been pushed — but contribute
/// nothing to the result, so a stack that has no pull requests at all is
/// dropped.
///
/// The order of `pull_requests` is kept, both between stacks and within them.
fn group_into_stacks(pull_requests: &[Option<u64>], parents: &[Vec<usize>]) -> Vec<Vec<u64>> {
    // Ancestry matters here only as a connection, not as a direction: parent
    // and child are in the same stack whichever of them is reached first.
    let mut neighbours = vec![Vec::new(); pull_requests.len()];
    for (change, parents) in parents.iter().enumerate() {
        for &parent in parents {
            neighbours[change].push(parent);
            neighbours[parent].push(change);
        }
    }

    const UNGROUPED: usize = usize::MAX;
    let mut stack_of = vec![UNGROUPED; pull_requests.len()];
    let mut stack_count = 0;
    for start in 0..pull_requests.len() {
        if stack_of[start] != UNGROUPED {
            continue;
        }

        let mut to_visit = vec![start];
        stack_of[start] = stack_count;
        while let Some(change) = to_visit.pop() {
            for &neighbour in &neighbours[change] {
                if stack_of[neighbour] == UNGROUPED {
                    stack_of[neighbour] = stack_count;
                    to_visit.push(neighbour);
                }
            }
        }

        stack_count += 1;
    }

    // Reading the pull requests out in the order they came in, rather than
    // stack by stack, is what keeps that order inside each stack — and starts
    // each stack at the position of the first pull request in it.
    let mut stacks: Vec<Vec<u64>> = Vec::new();
    let mut position_of_stack = vec![None; stack_count];
    for (change, pull_request) in pull_requests.iter().enumerate() {
        let Some(number) = *pull_request else {
            continue;
        };

        let position = *position_of_stack[stack_of[change]].get_or_insert_with(|| {
            stacks.push(Vec::new());
            stacks.len() - 1
        });
        stacks[position].push(number);
    }

    stacks
}

fn get_jj_bin() -> PathBuf {
    std::env::var_os("JJ").map_or_else(|| "jj".into(), |v| v.into())
}

/// Discover the Jujutsu workspace root from the given directory by running `jj root`.
fn discover_workspace_root(jj_bin: &PathBuf, current_dir: &Path) -> Result<PathBuf> {
    let output = Command::new(jj_bin)
        .args(["--ignore-working-copy", "root"])
        .current_dir(current_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("jj failed to spawn".to_string())?;

    if output.status.success() {
        let root = String::from_utf8(output.stdout)
            .context("jj root output was not valid UTF-8".to_string())?;
        Ok(PathBuf::from(root.trim()))
    } else {
        Err(Error::new(
            "This command requires a Jujutsu repository. \
                 Could not find a Jujutsu workspace in the current directory."
                .to_string(),
        ))
    }
}

/// Resolve the `.jj/repo` path, handling the indirection used by non-default
/// workspaces where `.jj/repo` is a file containing a relative path to the
/// primary workspace's repo directory.
fn resolve_repo_dir(workspace_root: &Path) -> Result<PathBuf> {
    let repo_path = workspace_root.join(".jj").join("repo");
    if repo_path.is_file() {
        // Non-default workspace: .jj/repo is a file whose contents are a
        // path (relative to .jj/) pointing to the actual repo directory.
        let contents = std::fs::read(&repo_path)
            .context("failed to read .jj/repo pointer file".to_string())?;
        let relative = String::from_utf8(contents)
            .context(".jj/repo pointer was not valid UTF-8".to_string())?;
        let jj_dir = workspace_root.join(".jj");
        jj_dir
            .join(relative.trim())
            .canonicalize()
            .context("failed to resolve .jj/repo pointer".to_string())
    } else {
        Ok(repo_path)
    }
}

/// Find the git2::Repository backing a Jujutsu workspace.
///
/// Supports colocated repos (`.git` at the workspace root), non-colocated
/// repos (git backend inside `.jj/repo/store/`), and non-default workspaces
/// (where `.jj/repo` is a pointer file).
fn find_git_repo(workspace_root: &Path) -> Result<git2::Repository> {
    // First try colocated: .git at the root
    let dot_git = workspace_root.join(".git");
    if dot_git.exists() {
        return Ok(git2::Repository::open(workspace_root)?);
    }

    // Resolve .jj/repo (may be a file in non-default workspaces)
    let repo_dir = resolve_repo_dir(workspace_root)?;
    let store_dir = repo_dir.join("store");
    let git_target_path = store_dir.join("git_target");
    if git_target_path.exists() {
        let git_target = std::fs::read_to_string(&git_target_path)
            .context("failed to read .jj/repo/store/git_target".to_string())?;
        let git_path = git_target.trim();
        let git_path = if Path::new(git_path).is_absolute() {
            PathBuf::from(git_path)
        } else {
            store_dir.join(git_path).canonicalize()?
        };
        return Ok(git2::Repository::open(&git_path)?);
    }

    Err(Error::new(
        "Could not find Git backend for Jujutsu repository. \
         Ensure you have a Jujutsu repository with a Git backend."
            .to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};
    use tempfile::TempDir;

    /// Changes in the two lists `group_into_stacks` takes them as: the pull
    /// request each one carries, and the positions of its local parents.
    type Changes = (Vec<Option<u64>>, Vec<Vec<usize>>);

    /// A stack of changes, newest first: each carrying the pull request
    /// `numbers` names for it, and each one the parent of the change before it.
    ///
    /// `first_position` is where the stack's changes sit in the whole set,
    /// which is what its parent links are in terms of.
    fn stack(first_position: usize, numbers: &[Option<u64>]) -> Changes {
        let parents = (0..numbers.len())
            .map(|position| {
                let parent = first_position + position + 1;
                if position + 1 < numbers.len() {
                    vec![parent]
                } else {
                    // The oldest change's parent has landed, so it is not one
                    // of the local changes.
                    vec![]
                }
            })
            .collect();

        (numbers.to_vec(), parents)
    }

    /// Lay stacks out one after another, the way `jj log` prints them.
    fn changes(stacks: &[Changes]) -> Changes {
        let mut numbers = Vec::new();
        let mut parents = Vec::new();
        for (stack_numbers, stack_parents) in stacks {
            numbers.extend(stack_numbers.iter().copied());
            parents.extend(stack_parents.iter().cloned());
        }
        (numbers, parents)
    }

    /// A stack's changes come out in the order they went in, which is `jj
    /// log`'s: newest change first.
    #[test]
    fn a_stack_keeps_its_order() {
        let (numbers, parents) = stack(0, &[Some(3), Some(2), Some(1)]);
        assert_eq!(group_into_stacks(&numbers, &parents), vec![vec![3, 2, 1]]);
    }

    /// Stacks that share no ancestry are independent, and each gets a group.
    #[test]
    fn unrelated_stacks_are_separate() {
        let (numbers, parents) = changes(&[stack(0, &[Some(3), Some(2)]), stack(2, &[Some(1)])]);
        assert_eq!(
            group_into_stacks(&numbers, &parents),
            vec![vec![3, 2], vec![1]]
        );
    }

    /// A change that has not been pushed has no pull request to list, but the
    /// changes above it still depend on the ones below, so it must not break
    /// the stack in two.
    #[test]
    fn a_change_without_a_pull_request_still_joins_the_stack() {
        let (numbers, parents) = stack(0, &[Some(2), None, Some(1)]);
        assert_eq!(group_into_stacks(&numbers, &parents), vec![vec![2, 1]]);
    }

    /// A merge depends on every line it merges, so they are one stack.
    #[test]
    fn a_merge_joins_the_lines_it_merges() {
        let numbers = vec![Some(4), Some(3), Some(2), Some(1)];
        let parents = vec![vec![1, 2], vec![3], vec![3], vec![]];
        assert_eq!(
            group_into_stacks(&numbers, &parents),
            vec![vec![4, 3, 2, 1]]
        );
    }

    /// Two changes on the same parent are one stack for the same reason a
    /// merge is: they have a change in common, and cannot be landed in any
    /// order without regard for it.
    #[test]
    fn a_fork_is_one_stack() {
        let numbers = vec![Some(3), Some(2), Some(1)];
        let parents = vec![vec![2], vec![2], vec![]];
        assert_eq!(group_into_stacks(&numbers, &parents), vec![vec![3, 2, 1]]);
    }

    /// Local changes that were never pushed have no place in a listing of
    /// pull requests.
    #[test]
    fn a_stack_without_pull_requests_is_dropped() {
        let (numbers, parents) = changes(&[stack(0, &[None, None]), stack(2, &[Some(1)])]);
        assert_eq!(group_into_stacks(&numbers, &parents), vec![vec![1]]);
    }

    /// The stacks come out of the repository itself, so this checks the whole
    /// path: the revset the changes are read with, the pull request each
    /// change's message carries, and the ancestry that joins them.
    #[test]
    fn local_pull_request_stacks_are_read_from_the_repository() {
        let (_temp_dir, repo_path) = create_jujutsu_test_repo();
        let config = create_test_config();

        for number in [1, 2] {
            create_jujutsu_commit(
                &repo_path,
                &format!(
                    "Change {number}\n\nPull-Request: https://github.com/test_owner/test_repo/pull/{number}"
                ),
                &format!("content{number}"),
            );
        }
        // A change that has not been pushed sits on top of the stack, and
        // belongs to it without adding to it.
        create_jujutsu_commit(&repo_path, "Not pushed yet", "content3");

        let jj = Jujutsu::new(repo_path).expect("Failed to create Jujutsu instance");

        assert_eq!(
            jj.get_local_changes(&config)
                .and_then(|changes| jj.get_pull_request_stacks(&changes))
                .expect("Failed to read the local stacks"),
            vec![vec![2, 1]],
            "the stack should be one group, newest change first"
        );
    }

    fn create_test_config() -> Config {
        Config::new(
            "test_owner".into(),
            "test_repo".into(),
            "origin".into(),
            "main".into(),
            "spr/test/".into(),
            false,
        )
    }

    fn create_jujutsu_test_repo() -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().expect("Failed to create temp directory");
        let repo_path = temp_dir.path().to_path_buf();

        // Initialize a Jujutsu repository
        let output = std::process::Command::new("jj")
            .args(["git", "init", "--colocate"])
            .current_dir(&repo_path)
            .output()
            .expect("Failed to run jj git init");

        if !output.status.success() {
            panic!(
                "Failed to initialize jj repo: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        // Set up basic jj config
        let _ = std::process::Command::new("jj")
            .args(["config", "set", "--repo", "user.name", "Test User"])
            .current_dir(&repo_path)
            .output();

        let _ = std::process::Command::new("jj")
            .args(["config", "set", "--repo", "user.email", "test@example.com"])
            .current_dir(&repo_path)
            .output();

        (temp_dir, repo_path)
    }

    fn create_jujutsu_commit(repo_path: &Path, message: &str, file_content: &str) -> String {
        // Create a file
        let file_path = repo_path.join("test.txt");
        fs::write(&file_path, file_content).expect("Failed to write test file");

        // Create a commit using jj
        let output = std::process::Command::new("jj")
            .args(["commit", "-m", message])
            .current_dir(repo_path)
            .output()
            .expect("Failed to run jj commit");

        if !output.status.success() {
            panic!(
                "Failed to create jj commit: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        // Get the change ID of the created commit
        let output = std::process::Command::new("jj")
            .args(["log", "--no-graph", "-r", "@-", "--template", "change_id"])
            .current_dir(repo_path)
            .output()
            .expect("Failed to get change ID");

        String::from_utf8(output.stdout)
            .expect("Invalid UTF-8 in jj output")
            .trim()
            .to_string()
    }

    #[test]
    fn test_jujutsu_creation() {
        let (_temp_dir, repo_path) = create_jujutsu_test_repo();
        let jj = Jujutsu::new(repo_path.clone()).expect("Failed to create Jujutsu instance");
        assert!(jj.repo_path.exists());
        assert!(jj.repo_path.join(".jj").exists());
    }

    #[test]
    fn test_revision_resolution() {
        let (_temp_dir, repo_path) = create_jujutsu_test_repo();
        let config = create_test_config();

        // Create some commits
        let _commit1 = create_jujutsu_commit(&repo_path, "First commit", "content1");
        let _commit2 = create_jujutsu_commit(&repo_path, "Second commit", "content2");

        let jj = Jujutsu::new(repo_path.clone()).expect("Failed to create Jujutsu instance");

        // Test resolving current revision (@)
        let result = jj.get_prepared_commit_for_revision(&config, "@");
        assert!(
            result.is_ok(),
            "Failed to resolve @ revision: {:?}",
            result.err()
        );

        // Test resolving previous revision (@-)
        let result = jj.get_prepared_commit_for_revision(&config, "@-");
        assert!(
            result.is_ok(),
            "Failed to resolve @- revision: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_commit_range() {
        let (_temp_dir, repo_path) = create_jujutsu_test_repo();
        let config = create_test_config();

        // Create multiple commits
        let _commit1 = create_jujutsu_commit(&repo_path, "First commit", "content1");
        let _commit2 = create_jujutsu_commit(&repo_path, "Second commit", "content2");
        let _commit3 = create_jujutsu_commit(&repo_path, "Third commit", "content3");

        let jj = Jujutsu::new(repo_path.clone()).expect("Failed to create Jujutsu instance");

        // Test getting commit range
        let result = jj.get_prepared_commits_from_to(&config, "@----", "@-", false);
        assert!(
            result.is_ok(),
            "Failed to get commit range: {:?}",
            result.err()
        );

        if let Ok(commits) = result {
            // Should get 3 commits in the range
            assert_eq!(commits.len(), 3, "Should get exactly 3 commits in range");

            // Commits must be in bottom-to-top order (oldest to newest).
            let first_commit_title = commits[0]
                .message
                .get(&MessageSection::Title)
                .expect("First commit should have a title");
            let last_commit_title = commits[2]
                .message
                .get(&MessageSection::Title)
                .expect("Last commit should have a title");

            assert!(
                first_commit_title.contains("First commit"),
                "First element should be the oldest commit 'First commit', got: {}",
                first_commit_title
            );
            assert!(
                last_commit_title.contains("Third commit"),
                "Last element should be the newest commit 'Third commit', got: {}",
                last_commit_title
            );
        }
    }

    #[test]
    fn test_prepared_commits_for_children_revset() {
        let (_temp_dir, repo_path) = create_jujutsu_test_repo();
        let config = create_test_config();

        create_jujutsu_commit(&repo_path, "First commit", "content1");
        create_jujutsu_commit(&repo_path, "Second commit", "content2");

        let jj = Jujutsu::new(repo_path.clone()).expect("Failed to create Jujutsu instance");

        // The commit ID of the first commit, which `land` would be landing.
        let first = jj
            .resolve_revision_to_commit_id("@--")
            .expect("Failed to resolve @--");

        let children = jj
            .get_prepared_commits_for_revset(&config, &format!("children({})", first))
            .expect("Failed to get children");

        assert_eq!(children.len(), 1, "the first commit has one child");
        assert!(
            children[0]
                .message
                .get(&MessageSection::Title)
                .expect("child should have a title")
                .contains("Second commit"),
            "the child of the first commit is the second commit"
        );
    }

    #[test]
    fn test_status_check() {
        let (_temp_dir, repo_path) = create_jujutsu_test_repo();

        let jj = Jujutsu::new(repo_path.clone()).expect("Failed to create Jujutsu instance");

        // Should pass since new repo has no changes
        let result = jj.check_no_uncommitted_changes();
        assert!(
            result.is_ok(),
            "Status check should pass for clean repo: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_derived_commit_has_different_timestamp() {
        let (_temp_dir, repo_path) = create_jujutsu_test_repo();

        // Create a commit with some content
        let _commit1 = create_jujutsu_commit(&repo_path, "Original commit", "original content");

        let jj = Jujutsu::new(repo_path.clone()).expect("Failed to create Jujutsu instance");

        // Get the original commit
        let original_commit_oid = jj
            .resolve_revision_to_commit_id("@-")
            .expect("Failed to resolve @- revision");
        let original_commit = jj
            .git_repo
            .find_commit(original_commit_oid)
            .expect("Failed to find original commit");

        // Sleep briefly to ensure timestamp difference
        std::thread::sleep(std::time::Duration::from_secs(1));

        // Create a derived commit
        let tree_oid = original_commit.tree().expect("Failed to get tree").id();
        let parent_oids = if original_commit.parents().count() > 0 {
            vec![
                original_commit
                    .parent(0)
                    .expect("Failed to get parent")
                    .id(),
            ]
        } else {
            vec![]
        };

        let derived_commit_oid = jj
            .create_derived_commit(
                original_commit_oid,
                "Derived commit message",
                tree_oid,
                &parent_oids,
            )
            .expect("Failed to create derived commit");

        // Get the derived commit
        let derived_commit = jj
            .git_repo
            .find_commit(derived_commit_oid)
            .expect("Failed to find derived commit");

        // Verify that derived timestamps are newer than original
        let original_author_time = original_commit.author().when();
        let derived_author_time = derived_commit.author().when();
        let original_committer_time = original_commit.committer().when();
        let derived_committer_time = derived_commit.committer().when();

        assert!(
            derived_author_time.seconds() > original_author_time.seconds(),
            "Derived commit author timestamp should be newer than original"
        );

        assert!(
            derived_committer_time.seconds() > original_committer_time.seconds(),
            "Derived commit committer timestamp should be newer than original"
        );
    }
}
