/*
 * Copyright (c) Radical HQ Limited
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Whether the local change behind a pull request is what the pull request
//! has.
//!
//! The commits jj-spr pushes are never the local ones, so nothing here compares
//! ids. What is compared is the change itself: the pushed diff, from the pull
//! request's merge base with its base branch to its head, against the local
//! one, from the change's parent to the change.
//!
//! Two diffs on different bases are the same where carrying either onto the
//! other's base gives the other, which is the question a rebase answers: see
//! [`is_rebased`]. It holds for a change moved to a newer trunk and for one
//! whose neighbour below was amended. Comparing patch texts would get those
//! wrong wherever context lines moved, and git's patch ids ignore whitespace,
//! which is a change like any other.
//!
//! Everything here reads: jj without a snapshot where the caller asked for
//! that, and git objects and refs directly. Nothing is written to the object
//! store either, which is why files are merged one by one rather than with
//! `git2`'s tree merge, and why a cherry-pick keeps what it makes in memory.

use std::{
    cell::OnceCell,
    collections::{BTreeSet, HashMap, HashSet},
};

use git2::{ObjectType, Oid, Repository, Tree};

use crate::{
    config::Config,
    error::{Error, Result},
    jj::{ChangeDetails, Jujutsu, PreparedCommit},
    message::{MessageSection, MessageSectionsMap, build_github_body, parse_message},
    pull_links,
};

/// Where a local change stands against what its pull request has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Code {
    /// The local diff and its base are what is pushed.
    Same,
    /// The same diff, on another base.
    Rebased,
    /// The change could not be compared. [`LocalState::reason`] says why.
    Unknown,
    /// The diffs differ. Which one is newer is not worked out.
    Changed,
    /// The local change has conflicts jj has recorded in it.
    Conflict,
}

impl Code {
    /// How much a code asks of the reader, for choosing between the commits of
    /// a divergent change.
    fn urgency(self) -> u8 {
        match self {
            Code::Same => 0,
            Code::Rebased => 1,
            Code::Unknown => 2,
            Code::Changed => 3,
            Code::Conflict => 4,
        }
    }

    /// How far a change is from what is pushed, for choosing between changes
    /// that name one pull request. One that could not be compared may be any
    /// distance away, so whatever is known of another is better.
    fn distance(self) -> u8 {
        match self {
            Code::Same => 0,
            Code::Rebased => 1,
            Code::Changed => 2,
            Code::Conflict => 3,
            Code::Unknown => 4,
        }
    }
}

/// The local side of one pull request, as `list --format json` prints it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct LocalState {
    pub code: Code,
    /// The pull request head compared with. `None` only where it is not known,
    /// and the code is then `unknown` or `conflict`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pushed_head: Option<String>,
    pub commit: String,
    pub change: String,
    /// The title `jj spr diff --update-message` would write.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The body `jj spr diff --update-message` would write, without the stack
    /// section, which is generated.
    pub body: String,
    /// Why the code is `unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// How many local commits name the pull request, where it is more than one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copies: Option<usize>,
}

/// What GitHub says a pull request's branches are.
#[derive(Clone, Debug)]
pub struct Pushed {
    pub head_oid: Oid,
    pub base_oid: Oid,
    pub base_branch: String,
}

/// Compare every local change that names a pull request with what is pushed.
///
/// `pushed` holds what GitHub answered, by pull request number; `None` means
/// GitHub was not asked, and the branches are the recorded ones instead: see
/// [`crate::pull_links`].
///
/// Where several local commits name one pull request, one is reported: see
/// [`choose`].
pub fn local_states(
    jj: &Jujutsu,
    config: &Config,
    changes: &[PreparedCommit],
    pushed: Option<&HashMap<u64, Pushed>>,
) -> Result<HashMap<u64, LocalState>> {
    let comparison = Comparison::new(jj, config, changes, pushed)?;

    let mut named: HashMap<u64, Vec<&PreparedCommit>> = HashMap::new();
    for change in changes {
        let Some(number) = change.pull_request_number else {
            continue;
        };
        // GitHub did not list it, so nothing will be printed about it.
        if pushed.is_some_and(|pushed| !pushed.contains_key(&number)) {
            continue;
        }

        named.entry(number).or_default().push(change);
    }

    let mut states = HashMap::new();
    for (number, commits) in named {
        let state = if let [change] = commits[..] {
            Some(comparison.state(change, number)?)
        } else {
            let copies = commits
                .into_iter()
                .map(|change| {
                    Ok(LocalCopy {
                        state: comparison.state(change, number)?,
                        base: comparison.base_line(change, number),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            choose(copies)
        };
        states.extend(state.map(|state| (number, state)));
    }

    Ok(states)
}

/// One of the local commits that name a pull request.
struct LocalCopy {
    state: LocalState,
    base: BaseLine,
}

/// Where the local changes a copy is stacked on start, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum BaseLine {
    /// At a commit the pull request's branch was built on.
    Pushed,
    /// Further along the default branch, where a rebase takes a change.
    Newer,
    /// On another branch, such as a release line, or before the pull request.
    Elsewhere,
}

/// Which copy speaks for the pull request.
///
/// Different changes that name it are the pull request's own and copies made of
/// it that kept the trailer, a backport say. Those differ for reasons of their
/// own, so the change closest to what is pushed is the one it was pushed from.
///
/// The commits of one divergent change are the same work, and either may hold
/// an edit that is not pushed. There the furthest is taken, first.
///
/// Neither goes by the order jj lists them in, which every edit alters.
fn choose(copies: Vec<LocalCopy>) -> Option<LocalState> {
    let count = copies.len();
    let mut changes: HashMap<String, Vec<LocalCopy>> = HashMap::new();
    for copy in copies {
        changes
            .entry(copy.state.change.clone())
            .or_default()
            .push(copy);
    }

    let mut chosen = changes
        .into_values()
        .filter_map(|commits| {
            commits.into_iter().min_by_key(|copy| {
                let urgency = std::cmp::Reverse(copy.state.code.urgency());
                (urgency, copy.base, copy.state.commit.clone())
            })
        })
        .min_by_key(|copy| {
            let distance = copy.state.code.distance();
            (distance, copy.base, copy.state.change.clone())
        })?
        .state;
    chosen.copies = Some(count).filter(|&count| count > 1);

    Some(chosen)
}

/// The title and body `jj spr diff --update-message` would write for `message`,
/// without the stack section it carries over from the pull request.
pub fn authored_message(message: &MessageSectionsMap) -> (Option<String>, String) {
    let mut message = message.clone();
    message.remove(&MessageSection::Stack);

    (
        message
            .get(&MessageSection::Title)
            .filter(|title| !title.is_empty())
            .cloned(),
        build_github_body(&message),
    )
}

struct Comparison<'a> {
    jj: &'a Jujutsu,
    repo: &'a Repository,
    config: &'a Config,
    changes: &'a [PreparedCommit],
    /// For the changes that name a pull request.
    details: HashMap<Oid, ChangeDetails>,
    pushed: Option<&'a HashMap<u64, Pushed>>,
    master: Option<Oid>,
    /// The tips of the branches jj-spr pushed.
    branch_tips: Vec<Oid>,
    evolution: OnceCell<HashMap<Oid, Vec<Oid>>>,
}

impl<'a> Comparison<'a> {
    fn new(
        jj: &'a Jujutsu,
        config: &'a Config,
        changes: &'a [PreparedCommit],
        pushed: Option<&'a HashMap<u64, Pushed>>,
    ) -> Result<Self> {
        let carrying: Vec<Oid> = changes
            .iter()
            .filter(|change| change.pull_request_number.is_some())
            .map(|change| change.oid)
            .collect();

        Ok(Self {
            jj,
            repo: &jj.git_repo,
            config,
            changes,
            details: jj.get_change_details(&carrying)?,
            pushed,
            master: jj.resolve_reference(config.master_ref.local()).ok(),
            branch_tips: branch_tips(&jj.git_repo, config)?,
            evolution: OnceCell::new(),
        })
    }

    fn state(&self, change: &PreparedCommit, number: u64) -> Result<LocalState> {
        let details = self
            .details
            .get(&change.oid)
            .ok_or_else(|| Error::new(format!("jj said nothing about commit {}", change.oid)))?;
        let head = self.head(number);
        let (code, reason) = match head {
            // Said before anything about the branch is: a conflict wants
            // resolving whatever was pushed.
            _ if details.conflict => (Code::Conflict, None),
            None => (
                Code::Unknown,
                Some(
                    "the pull request's branch is not recorded, or is gone: \
                     run `jj git fetch`, then `jj-spr list`",
                ),
            ),
            // A conflicted commit's git tree holds jj's record of the conflict,
            // not files, so there is no diff from it to compare.
            Some(_) if details.parent_conflict => {
                (Code::Unknown, Some("the change below has conflicts"))
            }
            // An object that is missing, as in a partial clone, says nothing about
            // the other pull requests.
            Some(head) => self.compare(change, number, head).unwrap_or((
                Code::Unknown,
                Some("the files to compare could not be read from the repository"),
            )),
        };
        let (title, body) = authored_message(&change.message);

        Ok(LocalState {
            code,
            pushed_head: head.map(|head| head.to_string()),
            commit: change.oid.to_string(),
            change: details.change_id.clone(),
            title,
            body,
            reason,
            copies: None,
        })
    }

    fn head(&self, number: u64) -> Option<Oid> {
        match self.pushed {
            Some(pushed) => pushed.get(&number).map(|pushed| pushed.head_oid),
            None => pull_links::head(self.repo, self.config, number),
        }
    }

    /// Where the stack `change` is in starts, next to where the pull request
    /// does.
    ///
    /// The commits of a release line jj tracks are local changes like any other,
    /// so a stack on one seems to start where that line left the default branch.
    /// That is before the pull request does, unless the line is newer.
    fn base_line(&self, change: &PreparedCommit, number: u64) -> BaseLine {
        let base = self
            .changes_below(change)
            .last()
            .map_or(change.parent_oid, |bottom| bottom.parent_oid);
        let contains = |tip: Oid, commit: Oid| {
            self.repo
                .merge_base(tip, commit)
                .is_ok_and(|common| common == commit)
        };
        let (Some(head), Some(master)) = (self.head(number), self.master) else {
            return BaseLine::Elsewhere;
        };
        let is_before_the_pull_request = self
            .repo
            .merge_base(head, master)
            .map_or(true, |start| !contains(base, start));

        if is_before_the_pull_request {
            BaseLine::Elsewhere
        } else if contains(head, base) {
            BaseLine::Pushed
        } else if contains(master, base) {
            BaseLine::Newer
        } else {
            BaseLine::Elsewhere
        }
    }

    fn compare(
        &self,
        change: &PreparedCommit,
        number: u64,
        head: Oid,
    ) -> Result<(Code, Option<&'static str>)> {
        let unknown = |reason| Ok((Code::Unknown, Some(reason)));

        if self.repo.find_commit(head).is_err() {
            return unknown("the pull request's head has not been fetched");
        }
        let Some(master) = self.master else {
            return unknown("the default branch has not been fetched");
        };
        let Some(pushed_base) = self.pushed_base(change, number, head, master) else {
            return unknown("the pull request's base has not been fetched");
        };

        let code = self.compare_from(change, head, pushed_base, master)?;
        if code != Code::Changed {
            return Ok((code, None));
        }

        // A branch below that was rewritten and pushed on its own no longer
        // meets this one where it used to, so the merge base falls to before
        // the change below and the pushed diff takes that change in. The commit
        // this branch was really built on is still in it.
        if let Some(base) = self.former_base(change, head, master)
            && base != pushed_base
            && self.compare_from(change, head, base, master)? != Code::Changed
        {
            return Ok((Code::Rebased, None));
        }

        Ok((Code::Changed, None))
    }

    /// Compare the change with the pushed diff from `pushed_base` to `head`.
    fn compare_from(
        &self,
        change: &PreparedCommit,
        head: Oid,
        pushed_base: Oid,
        master: Oid,
    ) -> Result<Code> {
        let local = self.tree(change.oid)?;
        // A root commit is its own parent in a `PreparedCommit`.
        let parent = match change.parent_oid {
            parent if parent == change.oid => None,
            parent => Some(self.tree(parent)?),
        };
        let pushed_head = self.tree(head)?;
        let pushed_parent = self.tree(pushed_base)?;

        let master_base = self.repo.merge_base(change.oid, master).ok();
        let on_the_same_master = master_base == self.repo.merge_base(head, master).ok();

        let master_tree = master_base.map(|base| self.tree(base)).transpose()?;

        let local = Diff {
            from: parent.as_ref(),
            to: &local,
        };
        let pushed = Diff {
            from: Some(&pushed_parent),
            to: &pushed_head,
        };

        // Whether what is pushed is what `jj spr diff` would push: the change's
        // own trees or, with the cherry-pick marker, the change carried onto
        // the default branch.
        let is_cherry_picked = change.message.contains_key(&MessageSection::CherryPick)
            && master_base.is_some_and(|base| base != change.parent_oid);
        let is_carried =
            is_cherry_picked && self.cherry_pick(change.oid, pushed_base) == Some(pushed.to.id());
        let is_pushed_as_is = if is_cherry_picked {
            is_carried && master_tree.as_ref().map(Tree::id) == Some(pushed_parent.id())
        } else {
            local.from.map(Tree::id) == Some(pushed_parent.id()) && local.to.id() == pushed.to.id()
        };

        Ok(if is_pushed_as_is && on_the_same_master {
            Code::Same
        } else if is_pushed_as_is
            || is_carried
            || is_rebased(self.repo, pushed, local, master_tree.as_ref())?
        {
            Code::Rebased
        } else {
            Code::Changed
        })
    }

    /// The tree `jj spr diff --cherry-pick` makes of `commit` on `onto`, or
    /// `None` where it cannot make one.
    ///
    /// Made the way [`Jujutsu::cherrypick`] makes it, which follows a file that
    /// was renamed, but in a repository handle of its own whose new objects stay
    /// in memory.
    fn cherry_pick(&self, commit: Oid, onto: Oid) -> Option<Oid> {
        let pick = || -> std::result::Result<Option<Oid>, git2::Error> {
            let repo = Repository::open(self.repo.path())?;
            let objects = repo.odb()?;
            // Ahead of the backends that write to disk.
            objects.add_new_mempack_backend(1000)?;

            let mut index = repo.cherrypick_commit(
                &repo.find_commit(commit)?,
                &repo.find_commit(onto)?,
                0,
                Some(&git2::MergeOptions::new()),
            )?;
            if index.has_conflicts() {
                return Ok(None);
            }

            index.write_tree_to(&repo).map(Some)
        };

        pick().ok().flatten()
    }

    /// The commit the pull request's diff starts at.
    fn pushed_base(
        &self,
        change: &PreparedCommit,
        number: u64,
        head: Oid,
        master: Oid,
    ) -> Option<Oid> {
        if let Some(pushed) = self.pushed.and_then(|pushed| pushed.get(&number)) {
            // GitHub's own answer for the base may be a commit nobody fetched,
            // where the tracking ref is a slightly older one that will do.
            let base = Some(pushed.base_oid)
                .filter(|&oid| self.repo.find_commit(oid).is_ok())
                .or_else(|| {
                    let branch = self.config.new_github_branch(&pushed.base_branch);
                    self.jj.resolve_reference(branch.local()).ok()
                });
            if let Some(base) = base {
                return self.repo.merge_base(head, base).ok();
            }
        }

        self.likely_base(change, head, master)
    }

    /// The base of a pull request GitHub was not asked about.
    ///
    /// Whichever base strategy pushed it, the branch was built on its base, so
    /// of the branches it could be based on the right one is the one it left
    /// last. The candidates are the default branch, every jj-spr branch whose
    /// tip is in this one's history (a generated base branch, or the branch
    /// below), and the branches of the changes below, which may have moved on
    /// since.
    fn likely_base(&self, change: &PreparedCommit, head: Oid, master: Oid) -> Option<Oid> {
        let own: HashSet<Oid> = self.commits_since(head, master).into_iter().collect();
        let mut candidates: Vec<Oid> = self
            .branch_tips
            .iter()
            .copied()
            // The change's own branch is among them.
            .filter(|&tip| tip != head && own.contains(&tip))
            .collect();

        // A branch below that was pushed while it was still above meets this one
        // at an earlier version of this very change, which is not its base.
        let own_trees = self.own_trees(change);
        candidates.extend(
            self.changes_below(change)
                .into_iter()
                .filter_map(|below| self.head(below.pull_request_number?))
                .filter_map(|tip| self.repo.merge_base(head, tip).ok())
                .filter(|&base| {
                    self.repo
                        .find_commit(base)
                        .is_ok_and(|commit| !own_trees.contains(&commit.tree_id()))
                }),
        );
        candidates.extend(self.repo.merge_base(head, master).ok());

        candidates.into_iter().min_by_key(|&base| {
            self.repo
                .graph_ahead_behind(head, base)
                .map_or(usize::MAX, |(ahead, _)| ahead)
        })
    }

    /// The last commit of a pull request branch that holds a version of the
    /// change directly below. Earlier ones are what it was built on before: a
    /// diff from there takes in what the change below gained since.
    ///
    /// One that also holds an earlier version of this change is not a base of it:
    /// that is content which moved from this change into the one below.
    fn former_base(&self, change: &PreparedCommit, head: Oid, master: Oid) -> Option<Oid> {
        let below = self.change_at(change.parent_oid)?;
        let trees: HashSet<Oid> = self
            .versions(below)
            .into_iter()
            .filter_map(|version| self.repo.find_commit(version).ok())
            .map(|commit| commit.tree_id())
            .collect();
        let own_trees = self.own_trees(change);

        self.commits_since(head, master)
            .into_iter()
            .filter(|&oid| oid != head)
            .find(|&oid| {
                self.repo
                    .find_commit(oid)
                    .map(|commit| commit.tree_id())
                    .is_ok_and(|tree| trees.contains(&tree) && !own_trees.contains(&tree))
            })
    }

    /// The trees of the versions of a change, leaving out the ones where the
    /// change was empty: those are the tree of what it was on.
    fn own_trees(&self, change: &PreparedCommit) -> HashSet<Oid> {
        self.versions(change)
            .into_iter()
            .filter_map(|version| self.repo.find_commit(version).ok())
            .filter(|commit| {
                let parent = commit.parent(0).ok().map(|parent| parent.tree_id());
                parent != Some(commit.tree_id())
            })
            .map(|commit| commit.tree_id())
            .collect()
    }

    fn change_at(&self, commit: Oid) -> Option<&'a PreparedCommit> {
        self.changes.iter().find(|change| change.oid == commit)
    }

    /// The local changes under `change`, nearest first.
    fn changes_below(&self, change: &PreparedCommit) -> Vec<&'a PreparedCommit> {
        let mut below = Vec::new();
        let mut next = change.parent_oid;
        while let Some(change) = self.change_at(next) {
            below.push(change);
            // A root commit is its own parent in a `PreparedCommit`.
            if change.parent_oid == next {
                break;
            }
            next = change.parent_oid;
        }

        below
    }

    /// The commits of `head` that the default branch does not have, newest
    /// first.
    fn commits_since(&self, head: Oid, master: Oid) -> Vec<Oid> {
        let walk = || -> std::result::Result<Vec<Oid>, git2::Error> {
            let mut walk = self.repo.revwalk()?;
            walk.set_sorting(git2::Sort::TOPOLOGICAL)?;
            walk.push(head)?;
            walk.hide(master)?;
            walk.collect()
        };

        walk().unwrap_or_default()
    }

    fn tree(&self, commit: Oid) -> Result<Tree<'a>> {
        Ok(self.repo.find_commit(commit)?.tree()?)
    }

    /// The versions a change has had, newest first, going no further back than
    /// one that carried another pull request: a change split off another, or
    /// that took another in, shares that one's past, and what came before the
    /// trailer was as much the other's.
    fn versions(&self, change: &PreparedCommit) -> Vec<Oid> {
        let evolution = self.evolution.get_or_init(|| self.read_evolution());

        let mut versions = vec![change.oid];
        let mut seen: HashSet<Oid> = versions.iter().copied().collect();
        let is_another = |version: Oid| {
            let number = self
                .message(version)
                .and_then(|message| message.get(&MessageSection::PullRequest).cloned())
                .and_then(|link| self.config.parse_pull_request_field(&link));
            number.is_some() && number != change.pull_request_number
        };
        let mut next = 0;
        while let Some(version) = versions.get(next) {
            for predecessor in evolution.get(version).cloned().unwrap_or_default() {
                if seen.insert(predecessor) && !is_another(predecessor) {
                    versions.push(predecessor);
                }
            }
            next += 1;
        }

        versions
    }

    /// Read how the changes with a pull request, and the changes they sit on,
    /// came to be. A jj that cannot say only makes a pull request's base harder
    /// to find, so it is a warning rather than a failure.
    fn read_evolution(&self) -> HashMap<Oid, Vec<Oid>> {
        let commits: BTreeSet<Oid> = self
            .changes
            .iter()
            .filter(|change| change.pull_request_number.is_some())
            .flat_map(|change| {
                let below = self.change_at(change.parent_oid);
                std::iter::once(change.oid).chain(below.map(|below| below.oid))
            })
            .collect();

        self.jj
            .get_predecessors(&commits.into_iter().collect::<Vec<_>>())
            .unwrap_or_else(|error| {
                eprintln!(
                    "warning: could not read the earlier versions of the local changes: {}",
                    error.messages().join("; ")
                );
                HashMap::new()
            })
    }

    fn message(&self, commit: Oid) -> Option<MessageSectionsMap> {
        let commit = self.repo.find_commit(commit).ok()?;

        Some(parse_message(
            commit.message().unwrap_or(""),
            MessageSection::Title,
        ))
    }
}

fn branch_tips(repo: &Repository, config: &Config) -> Result<Vec<Oid>> {
    let tracking = format!("refs/remotes/{}/", config.remote_name);
    let mut tips = Vec::new();
    for reference in repo.references()? {
        let reference = reference?;
        if let Ok(name) = reference.name()
            && let Some(branch) = name.strip_prefix(&tracking)
            && config.is_spr_branch(branch)
            && let Some(tip) = reference.target()
        {
            tips.push(tip);
        }
    }

    Ok(tips)
}

/// A file, link or submodule in a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    oid: Oid,
    mode: i32,
}

impl Entry {
    fn is_file(self) -> bool {
        self.mode & 0o170000 == 0o100000
    }
}

/// A path as the names of the directories down to it and its own, in bytes
/// since git does not promise they are text.
type TreePath = Vec<Vec<u8>>;

/// A diff from one tree to another. No tree at all is what a root commit
/// starts from.
#[derive(Clone, Copy)]
struct Diff<'t> {
    from: Option<&'t Tree<'t>>,
    to: &'t Tree<'t>,
}

/// Whether `local` is what a rebase makes of `pushed`.
///
/// Carrying the pushed diff onto the local parent has to give the local change.
/// That alone also holds where the local diff has less in it because the parent
/// has the rest, which is a rebase only if the default branch is where the rest
/// went: `trunk` is what the local change has of it. Content moved into the
/// change below is an edit to both.
fn is_rebased(repo: &Repository, pushed: Diff, local: Diff, trunk: Option<&Tree>) -> Result<bool> {
    for path in &changed_in_either(repo, pushed, local)? {
        let pushed_from = entry_at(repo, pushed.from, path)?;
        let pushed_to = entry_at(repo, Some(pushed.to), path)?;
        let local_from = entry_at(repo, local.from, path)?;
        let local_to = entry_at(repo, Some(local.to), path)?;
        if !merge(repo, pushed_from, local_from, pushed_to)?.contains(&local_to) {
            return Ok(false);
        }
        if merge(repo, local_from, pushed_from, local_to)?.contains(&pushed_to) {
            continue;
        }

        let trunk = entry_at(repo, trunk, path)?;
        let local_on_trunk = merge(repo, local_from, trunk, local_to)?;
        if !merge(repo, pushed_from, trunk, pushed_to)?
            .iter()
            .any(|pushed_on_trunk| local_on_trunk.contains(pushed_on_trunk))
        {
            return Ok(false);
        }
    }

    Ok(true)
}

/// What a three-way merge can make of one path, `None` being no file: nothing
/// where it conflicts, and more than one answer where algorithms differ.
///
/// A rename is a file gone and a file added, as it is to jj, and binary files
/// are never merged, only taken whole.
fn merge(
    repo: &Repository,
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
) -> Result<Vec<Option<Entry>>> {
    if let Some(whole) = changed_side(base, ours, theirs) {
        return Ok(vec![whole]);
    }
    let (Some(base), Some(ours), Some(theirs)) = (base, ours, theirs) else {
        return Ok(Vec::new());
    };
    let Some(mode) = changed_side(base.mode, ours.mode, theirs.mode)
        .filter(|_| [base, ours, theirs].into_iter().all(Entry::is_file))
    else {
        return Ok(Vec::new());
    };
    if let Some(oid) = changed_side(base.oid, ours.oid, theirs.oid) {
        return Ok(vec![Some(Entry { oid, mode })]);
    }

    let blobs = [
        repo.find_blob(base.oid)?,
        repo.find_blob(ours.oid)?,
        repo.find_blob(theirs.oid)?,
    ];
    if blobs.iter().any(git2::Blob::is_binary) {
        return Ok(Vec::new());
    }
    let [base, ours, theirs] = blobs.each_ref().map(|blob| {
        let mut input = git2::MergeFileInput::new();
        input.content(blob.content());
        input
    });

    // jj lines files up its own way, so a rebase it made without a conflict can
    // look like one to a single diff algorithm.
    let mut merges = Vec::new();
    for patience in [false, true] {
        let mut options = git2::MergeFileOptions::new();
        options.patience(patience);
        let merge = git2::merge_file(&base, &ours, &theirs, Some(&mut options))?;
        if merge.is_automergeable() {
            // Named, not stored: the name is all a comparison needs.
            let oid = Oid::hash_object(ObjectType::Blob, merge.content())?;
            merges.push(Some(Entry { oid, mode }));
        }
    }

    Ok(merges)
}

/// A three-way merge of values that cannot be combined: whichever side changed,
/// or `None` where both did and differ.
fn changed_side<T: Copy + PartialEq>(base: T, ours: T, theirs: T) -> Option<T> {
    if ours == theirs || base == theirs {
        Some(ours)
    } else if base == ours {
        Some(theirs)
    } else {
        None
    }
}

fn changed_in_either(repo: &Repository, one: Diff, other: Diff) -> Result<BTreeSet<TreePath>> {
    let mut paths = BTreeSet::new();
    for diff in [one, other] {
        changed_paths(repo, diff.from, Some(diff.to), &mut Vec::new(), &mut paths)?;
    }

    Ok(paths)
}

/// Collect the path of every file that differs between two trees.
fn changed_paths(
    repo: &Repository,
    old: Option<&Tree>,
    new: Option<&Tree>,
    directory: &mut TreePath,
    paths: &mut BTreeSet<TreePath>,
) -> Result<()> {
    let names: BTreeSet<Vec<u8>> = old
        .into_iter()
        .chain(new)
        .flat_map(|tree| tree.iter().map(|entry| entry.name_bytes().to_vec()))
        .collect();

    for name in names {
        let old = old.and_then(|tree| tree.get_name_bytes(&name));
        let new = new.and_then(|tree| tree.get_name_bytes(&name));
        let identity =
            |entry: &Option<git2::TreeEntry>| entry.as_ref().map(|e| (e.id(), e.filemode()));
        if identity(&old) == identity(&new) {
            continue;
        }

        let subtree = |entry: &Option<git2::TreeEntry>| {
            entry
                .as_ref()
                .filter(|entry| entry.kind() == Some(ObjectType::Tree))
                .map(|entry| repo.find_tree(entry.id()))
                .transpose()
        };
        let (old_tree, new_tree) = (subtree(&old)?, subtree(&new)?);

        directory.push(name);
        // Either side may be a file where the other is a directory.
        if (old.is_some() && old_tree.is_none()) || (new.is_some() && new_tree.is_none()) {
            paths.insert(directory.clone());
        }
        changed_paths(repo, old_tree.as_ref(), new_tree.as_ref(), directory, paths)?;
        directory.pop();
    }

    Ok(())
}

fn entry_at(repo: &Repository, tree: Option<&Tree>, path: &[Vec<u8>]) -> Result<Option<Entry>> {
    let (Some(tree), Some((name, rest))) = (tree, path.split_first()) else {
        return Ok(None);
    };
    let Some(entry) = tree.get_name_bytes(name) else {
        return Ok(None);
    };

    match (entry.kind() == Some(ObjectType::Tree), rest.is_empty()) {
        (true, false) => entry_at(repo, Some(&repo.find_tree(entry.id())?), rest),
        (false, true) => Ok(Some(Entry {
            oid: entry.id(),
            mode: entry.filemode(),
        })),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: i32 = 0o100644;
    const EXECUTABLE: i32 = 0o100755;

    fn repo() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init_bare(dir.path()).unwrap();
        (dir, repo)
    }

    /// A tree of top-level files, each with its content and mode.
    fn tree<'r>(repo: &'r Repository, files: &[(&str, &[u8], i32)]) -> Tree<'r> {
        let mut builder = repo.treebuilder(None).unwrap();
        for (name, content, mode) in files {
            let blob = repo.blob(content).unwrap();
            builder.insert(name, blob, *mode).unwrap();
        }
        repo.find_tree(builder.write().unwrap()).unwrap()
    }

    fn rebased(
        repo: &Repository,
        pushed: (&Tree, &Tree),
        local: (&Tree, &Tree),
        trunk: &Tree,
    ) -> bool {
        let diff = |(from, to)| Diff {
            from: Some(from),
            to,
        };
        is_rebased(repo, diff(pushed), diff(local), Some(trunk)).unwrap()
    }

    /// The same local diff, with the rest of what was pushed in the parent.
    /// Whether that is a rebase turns on how it got there.
    #[test]
    fn a_diff_may_shrink_by_what_landed_but_not_by_what_moved_below() {
        let (_dir, repo) = repo();
        let base = tree(&repo, &[("z", b"z\n", FILE)]);
        let some = tree(&repo, &[("a", b"a\n", FILE), ("z", b"z\n", FILE)]);
        let all = tree(
            &repo,
            &[
                ("a", b"a\n", FILE),
                ("b", b"b\n", FILE),
                ("z", b"z\n", FILE),
            ],
        );

        assert!(rebased(&repo, (&base, &all), (&some, &all), &some));
        assert!(!rebased(&repo, (&base, &all), (&some, &all), &base));
    }

    #[test]
    fn a_text_change_is_carried_past_a_change_elsewhere_in_the_file() {
        let (_dir, repo) = repo();
        let base = tree(&repo, &[("a", b"1\n2\n3\n4\n5\n6\n7\n8\n", FILE)]);
        let to = tree(&repo, &[("a", b"1\n2\n3\n4\n5\n6\n7\neight\n", FILE)]);
        let onto = tree(&repo, &[("a", b"one\n2\n3\n4\n5\n6\n7\n8\n", FILE)]);
        let both = tree(&repo, &[("a", b"one\n2\n3\n4\n5\n6\n7\neight\n", FILE)]);

        assert!(rebased(&repo, (&base, &to), (&onto, &both), &base));
        assert!(!rebased(&repo, (&base, &to), (&onto, &onto), &base));
    }

    /// git's patch ids would call these the same.
    #[test]
    fn a_whitespace_change_is_a_change() {
        let (_dir, repo) = repo();
        let base = tree(&repo, &[("a", b"x\n", FILE)]);
        let to = tree(&repo, &[("a", b"y z\n", FILE)]);
        let spaced = tree(&repo, &[("a", b"y  z\n", FILE)]);

        assert!(!rebased(&repo, (&base, &to), (&base, &spaced), &base));
    }

    #[test]
    fn a_binary_change_is_taken_whole() {
        let (_dir, repo) = repo();
        let base = tree(&repo, &[("a", b"\0one", FILE), ("b", b"b\n", FILE)]);
        let to = tree(&repo, &[("a", b"\0two", FILE), ("b", b"b\n", FILE)]);
        let onto = tree(&repo, &[("a", b"\0one", FILE), ("b", b"c\n", FILE)]);
        let same = tree(&repo, &[("a", b"\0two", FILE), ("b", b"c\n", FILE)]);
        let other = tree(&repo, &[("a", b"\0three", FILE), ("b", b"c\n", FILE)]);

        assert!(rebased(&repo, (&base, &to), (&onto, &same), &base));
        assert!(!rebased(&repo, (&base, &to), (&onto, &other), &base));
    }

    #[test]
    fn a_mode_change_is_carried_past_a_content_change() {
        let (_dir, repo) = repo();
        let base = tree(&repo, &[("a", b"x\n", FILE)]);
        let to = tree(&repo, &[("a", b"x\n", EXECUTABLE)]);
        let onto = tree(&repo, &[("a", b"y\n", FILE)]);
        let both = tree(&repo, &[("a", b"y\n", EXECUTABLE)]);

        assert!(rebased(&repo, (&base, &to), (&onto, &both), &base));
        assert!(!rebased(&repo, (&base, &to), (&onto, &onto), &base));
    }

    #[test]
    fn a_rename_is_carried_where_the_file_was_left_alone() {
        let (_dir, repo) = repo();
        let base = tree(&repo, &[("a", b"x\n", FILE), ("z", b"1\n", FILE)]);
        let to = tree(&repo, &[("b", b"x\n", FILE), ("z", b"1\n", FILE)]);
        let onto = tree(&repo, &[("a", b"x\n", FILE), ("z", b"2\n", FILE)]);
        let both = tree(&repo, &[("b", b"x\n", FILE), ("z", b"2\n", FILE)]);
        let copied = tree(
            &repo,
            &[
                ("a", b"x\n", FILE),
                ("b", b"x\n", FILE),
                ("z", b"2\n", FILE),
            ],
        );

        assert!(rebased(&repo, (&base, &to), (&onto, &both), &base));
        assert!(!rebased(&repo, (&base, &to), (&onto, &copied), &base));
    }

    #[test]
    fn a_file_replaced_by_a_directory_is_seen_on_both_sides() {
        let (_dir, repo) = repo();
        let inner = tree(&repo, &[("f", b"x\n", FILE)]).id();
        let mut builder = repo.treebuilder(None).unwrap();
        builder.insert("a", inner, 0o040000).unwrap();
        let directory = repo.find_tree(builder.write().unwrap()).unwrap();
        let file = tree(&repo, &[("a", b"x\n", FILE)]);

        let mut paths = BTreeSet::new();
        changed_paths(
            &repo,
            Some(&file),
            Some(&directory),
            &mut Vec::new(),
            &mut paths,
        )
        .unwrap();
        assert_eq!(
            paths.into_iter().collect::<Vec<_>>(),
            vec![vec![b"a".to_vec()], vec![b"a".to_vec(), b"f".to_vec()]]
        );
    }

    /// The commit chosen out of copies given as `(code, base, change, commit)`,
    /// whichever order they come in.
    fn chosen(copies: &[(Code, BaseLine, &str, &str)]) -> (String, Option<usize>) {
        let choose = |copies: &mut dyn Iterator<Item = &(Code, BaseLine, &str, &str)>| {
            let copies = copies
                .map(|&(code, base, change, commit)| LocalCopy {
                    state: LocalState {
                        code,
                        pushed_head: None,
                        commit: commit.to_string(),
                        change: change.to_string(),
                        title: None,
                        body: String::new(),
                        reason: None,
                        copies: None,
                    },
                    base,
                })
                .collect();
            let state = choose(copies).unwrap();
            (state.commit, state.copies)
        };
        let forwards = choose(&mut copies.iter());
        assert_eq!(choose(&mut copies.iter().rev()), forwards);
        forwards
    }

    #[test]
    fn the_closest_change_is_chosen_and_the_furthest_of_its_commits() {
        use BaseLine::*;
        use Code::*;

        let order = [Same, Rebased, Changed, Conflict, Unknown];
        for (position, &closer) in order.iter().enumerate() {
            for &further in &order[position + 1..] {
                // However good its base and early its id.
                let copies = [(further, Pushed, "a", "1"), (closer, Elsewhere, "b", "2")];
                assert_eq!(chosen(&copies), ("2".to_string(), Some(2)));
            }
        }
        let order = [Conflict, Changed, Unknown, Rebased, Same];
        for (position, &further) in order.iter().enumerate() {
            for &closer in &order[position + 1..] {
                let copies = [(closer, Pushed, "a", "1"), (further, Elsewhere, "a", "2")];
                assert_eq!(chosen(&copies), ("2".to_string(), Some(2)));
            }
        }

        // The change is as far away as the furthest of its commits, which here
        // puts the backport ahead of it.
        let copies = [
            (Same, Pushed, "a", "1"),
            (Changed, Pushed, "a", "2"),
            (Rebased, Elsewhere, "b", "3"),
        ];
        assert_eq!(chosen(&copies), ("3".to_string(), Some(3)));
    }

    #[test]
    fn a_tie_goes_to_the_better_base_and_then_to_the_lower_id() {
        use BaseLine::*;

        let order = [Pushed, Newer, Elsewhere];
        for (position, &better) in order.iter().enumerate() {
            for &worse in &order[position + 1..] {
                let copies = [
                    (Code::Changed, worse, "a", "1"),
                    (Code::Changed, better, "b", "2"),
                ];
                assert_eq!(chosen(&copies), ("2".to_string(), Some(2)));
            }
        }
        let copies = [
            (Code::Changed, Newer, "a", "2"),
            (Code::Changed, Newer, "b", "1"),
        ];
        assert_eq!(chosen(&copies), ("2".to_string(), Some(2)));
        let copies = [
            (Code::Changed, Newer, "a", "2"),
            (Code::Changed, Newer, "a", "1"),
        ];
        assert_eq!(chosen(&copies), ("1".to_string(), Some(2)));
        assert_eq!(chosen(&copies[..1]), ("2".to_string(), None));
    }

    #[test]
    fn the_authored_message_leaves_out_what_jj_spr_adds() {
        let message = parse_message(
            "a title\n\nThe summary.\n\nPR Stack: #1\n\nReviewers: someone\n\
             Pull-Request: https://github.com/acme/widgets/pull/1",
            MessageSection::Title,
        );
        assert_eq!(
            authored_message(&message),
            (Some("a title".to_string()), "The summary.".to_string())
        );
    }
}
