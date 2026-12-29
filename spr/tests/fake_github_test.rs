/*
 * What `jj spr diff`, `jj spr land` and `jj spr close` decide for themselves,
 * tested without a network.
 *
 * Two stand-ins make that possible, and they are stand-ins of different kinds:
 *
 * - **The remote is a real bare repository.** Every push goes to it, so every
 *   assertion about a branch — its shape, its commits, whether it was written
 *   past or rewritten — is about what git actually did. Nothing here fakes that,
 *   and the force-with-lease pushes are honoured for real.
 * - **GitHub is a fake**, holding pull requests and stacks in memory. It answers
 *   from its own state and from the bare repository, and records what it was
 *   asked so that a test can assert the calls as well as their result.
 *
 * The division of labour with `github_e2e_test.rs` is the thing to keep straight,
 * and it is not "fast tests here, slow tests there". A test against a fake can
 * only assert what jj-spr does; what GitHub does about it is what the end-to-end
 * suite is for, and that suite is also where the fake's rules are checked. If one
 * of those rules is ever wrong, the fake will be confidently wrong with it, and
 * only a live test says so.
 *
 * So the rules are not prose here: each one the fake applies is a `GitHubRule`,
 * named at the point it is applied, and the contract suite in
 * `github_e2e_test.rs` cannot compile unless every variant names the live test
 * that pins it. `cargo test --test github_e2e_test` with `E2E_TEST_REPO` set is
 * therefore the answer to "is this fake still telling the truth?".
 */

use std::{cell::RefCell, collections::HashMap, path::Path, path::PathBuf, process::Command};

use jj_spr::{
    commands::{
        cleanup::delete_branches,
        close::{CloseOptions, close},
        diff::{DiffOptions, diff},
        land::{LandOptions, land},
        list::{GraphQl, ListOptions, list_from},
    },
    config::{BaseStrategy, Config, LandStrategy, StackDisplay},
    error::{Error, Result},
    github::{
        AsyncMerge, GitHubApi, GitHubBranch, GitHubRule, MergeQueue, MergeQueueEntry,
        MergeRequirements, NewPullRequest, PullRequest, PullRequestMergeability,
        PullRequestRequestReviewers, PullRequestState, PullRequestUpdate, QueuedPullRequest, Stack,
        StackApiError, StackBase, StackGitRef, StackPullRequest, StackPullRequestState,
        StackResult, StackedPullRequest, UnstackOutcome, base_branch_to_take_away,
    },
    jj::Jujutsu,
    local_state::{Code, LocalState, Pushed, local_states},
    message::MessageSectionsMap,
    pull_links,
};

const BRANCH_PREFIX: &str = "spr/test/";
const MASTER: &str = "main";

// ---------------------------------------------------------------------------
// The fake GitHub

/// One pull request, as the fake holds it.
#[derive(Debug, Clone)]
struct FakePullRequest {
    number: u64,
    base: String,
    head: String,
    title: String,
    sections: MessageSectionsMap,
    state: PullRequestState,
    draft: bool,
    is_cross_repository: bool,
    /// The commit a merge landed this pull request as, where it has been merged.
    merged: Option<git2::Oid>,
    /// Where the head branch was when this pull request was closed.
    ///
    /// GitHub will not reopen a pull request whose head branch has come back at
    /// any other commit — `GitHubRule::AResurrectedBaseRefNeedsNoParticularCommit`,
    /// which is one rule about two refs and this is the half that bites. Nothing
    /// but the reopen reads it, so it is recorded only when a pull request is
    /// closed.
    head_oid_when_closed: Option<git2::Oid>,
}

/// One stack, as the fake holds it. Members are bottom first, and a merged one
/// stays in the list for ever — see [`FakeGitHub::unstack`].
#[derive(Debug, Clone)]
struct FakeStack {
    number: u64,
    open: bool,
    members: Vec<u64>,
}

/// A call the fake was asked to make, in the order it was asked.
///
/// The point of recording these is the questions a result cannot answer: whether
/// a base was moved at all, and whether the stack was taken apart *before* it —
/// which is the order GitHub requires and the ordinary way to get it wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Created {
        number: u64,
        base: String,
        head: String,
    },
    Updated {
        number: u64,
        base: Option<String>,
    },
    Retargeted {
        number: u64,
        to: String,
    },
    /// A pull request put back after a branch went missing under it. Recorded
    /// separately from `Updated` because the whole question about a repair is
    /// *when* it happened relative to the dissolve and the retarget, and an
    /// `Updated` carrying no base is indistinguishable from a title change.
    Reopened {
        number: u64,
    },
    /// A branch put back so a pull request could be reopened.
    BranchCreated {
        branch: String,
    },
    StackCreated {
        members: Vec<u64>,
    },
    AddedToStack {
        stack: u64,
        members: Vec<u64>,
    },
    Unstacked {
        stack: u64,
    },
    Merged {
        number: u64,
    },
    AsyncMerged {
        number: u64,
    },
    Enqueued {
        number: u64,
    },
}

#[derive(Debug, Default)]
struct FakeState {
    pull_requests: Vec<FakePullRequest>,
    stacks: Vec<FakeStack>,
    calls: Vec<Call>,
    /// How many requests were made to read pull requests, however many pull
    /// requests each one asked for. Kept apart from `calls`, which records what
    /// a run changed.
    reads: usize,
    next_number: u64,
    next_stack_number: u64,
    /// What GitHub says about the requirements the default branch sets. `None`
    /// means the fake answers `Met`; a test that wants a land refused sets it.
    /// Not a `MergeRequirements` with a default, because the library gives that
    /// type no default on purpose — there is no safe verdict to assume.
    merge_requirements: Option<MergeRequirements>,
    /// The merge queue the default branch keeps, where a test gives it one.
    merge_queue: Option<MergeQueue>,
    /// Where a test sets it, the request opening pull requests opens this many
    /// and then times out: every pull request it was asked for, opened or not,
    /// is answered with the same error, as the real client answers a batch
    /// GitHub gave up on.
    creates_before_a_timeout: Option<usize>,
    /// Whether a base sent on its own is refused, as by a rule of the repository.
    refuses_retargets: bool,
}

/// A GitHub that keeps its pull requests and stacks in memory and its branches in
/// a bare repository.
struct FakeGitHub {
    config: Config,
    /// The bare repository the pushes go to, which is where the fake reads every
    /// commit it reports.
    remote: PathBuf,
    state: RefCell<FakeState>,
    /// How long every request to GitHub takes, where a test asks for that. Paired
    /// with a paused clock, it turns the time a run takes into a count of the
    /// round trips it waits on one after another — which is what a run's wait is
    /// made of, and what requests sent together do not add to.
    latency: std::cell::Cell<Option<std::time::Duration>>,
}

impl FakeGitHub {
    fn new(config: Config, remote: PathBuf) -> Self {
        Self {
            config,
            remote,
            state: RefCell::new(FakeState {
                next_number: 1,
                next_stack_number: 100,
                ..Default::default()
            }),
            latency: Default::default(),
        }
    }

    /// Make every request take `latency`, from here on.
    fn with_latency(&self, latency: std::time::Duration) {
        self.latency.set(Some(latency));
    }

    /// Wait as a request to GitHub would.
    async fn round_trip(&self) {
        if let Some(latency) = self.latency.get() {
            tokio::time::sleep(latency).await;
        }
    }

    fn branch(&self, name: &str) -> GitHubBranch {
        GitHubBranch::new_from_branch_name(name, "origin", MASTER)
    }

    /// What `branch` points at on the remote, or the zero oid where the remote
    /// does not have it — which is what the real client reports when it cannot
    /// resolve the ref either.
    fn tip(&self, branch: &str) -> git2::Oid {
        let repo = git2::Repository::open(&self.remote).expect("the remote repository");

        repo.find_reference(&format!("refs/heads/{branch}"))
            .ok()
            .and_then(|reference| reference.target())
            .unwrap_or(git2::Oid::ZERO_SHA1)
    }

    fn calls(&self) -> Vec<Call> {
        self.state.borrow().calls.clone()
    }

    fn reads(&self) -> usize {
        self.state.borrow().reads
    }

    /// The base branch of a pull request, by number.
    fn base_of(&self, number: u64) -> String {
        self.state
            .borrow()
            .pull_requests
            .iter()
            .find(|pull_request| pull_request.number == number)
            .unwrap_or_else(|| panic!("the fake should hold PR #{number}"))
            .base
            .clone()
    }

    /// The `Stack` section of a pull request's body, as the fake holds it, or
    /// `None` where the body carries no section.
    ///
    /// Read out of the body rather than out of a parsed field, because the body
    /// is what GitHub stores and what a reviewer sees — a section that renders
    /// wrong is a section that is wrong.
    fn stack_section_of(&self, number: u64) -> Option<String> {
        let sections = self
            .state
            .borrow()
            .pull_requests
            .iter()
            .find(|pull_request| pull_request.number == number)
            .unwrap_or_else(|| panic!("the fake should hold PR #{number}"))
            .sections
            .clone();

        // Rendered and re-parsed rather than read straight out of the map, so
        // that a section which survives the map but not the body — the round
        // trip a reviewer actually sees — fails here.
        let body = jj_spr::message::build_github_body(&sections);
        jj_spr::message::parse_message(&body, jj_spr::message::MessageSection::Summary)
            .get(&jj_spr::message::MessageSection::Stack)
            .cloned()
    }

    fn head_of(&self, number: u64) -> String {
        self.state
            .borrow()
            .pull_requests
            .iter()
            .find(|pull_request| pull_request.number == number)
            .unwrap_or_else(|| panic!("the fake should hold PR #{number}"))
            .head
            .clone()
    }

    fn open_stacks(&self) -> Vec<FakeStack> {
        self.state
            .borrow()
            .stacks
            .iter()
            .filter(|stack| stack.open)
            .cloned()
            .collect()
    }

    /// The open stack holding `number`, as GitHub's shape.
    fn stack_holding(&self, number: u64) -> Option<Stack> {
        let state = self.state.borrow();
        let stack = state
            .stacks
            .iter()
            .find(|stack| stack.open && stack.members.contains(&number))?;

        Some(self.as_stack(&state, stack))
    }

    fn as_stack(&self, state: &FakeState, stack: &FakeStack) -> Stack {
        Stack {
            id: stack.number,
            number: stack.number,
            base: StackBase {
                ref_name: MASTER.to_string(),
            },
            open: stack.open,
            pull_requests: stack
                .members
                .iter()
                .filter_map(|number| {
                    let pull_request = state
                        .pull_requests
                        .iter()
                        .find(|pull_request| pull_request.number == *number)?;

                    Some(StackPullRequest {
                        number: *number,
                        state: match pull_request.state {
                            PullRequestState::Open => StackPullRequestState::Open,
                            PullRequestState::Closed => StackPullRequestState::Closed,
                        },
                        head: StackGitRef {
                            ref_name: pull_request.head.clone(),
                            sha: Some(format!("{}", self.tip(&pull_request.head))),
                        },
                        base: Some(StackGitRef {
                            ref_name: pull_request.base.clone(),
                            sha: None,
                        }),
                        draft: pull_request.draft,
                        merged_at: None,
                        title: Some(pull_request.title.clone()),
                    })
                })
                .collect(),
            created_at: None,
        }
    }

    /// GitHubRule::StackLocksBaseRefs — a stack owns its members' base refs, so
    /// any update carrying a base is refused while a stack holds the pull request,
    /// whether or not the value differs.
    ///
    /// jj-spr's whole dissolve-then-retarget order exists for this rule, so a fake
    /// that let a base move while stacked would be testing a jj-spr that does not
    /// need to exist.
    fn refuse_a_stacked_base_change(&self, number: u64) -> Result<()> {
        if self.stack_holding(number).is_some() {
            return Err(self.refusal(
                GitHubRule::StackLocksBaseRefs,
                format!(
                    "Pull Request #{number} is in a stack, so its base ref cannot be changed \
                     (this is GitHub's 403)"
                ),
            ));
        }

        Ok(())
    }

    /// GitHubRule::AClosedPullRequestsBaseCannotMove — a closed pull request's
    /// base is frozen, whether or not a stack holds it.
    ///
    /// Separate from the stack's lock and outliving it, which is the whole point
    /// of reproducing it: between the two, a repair cannot move the base out of
    /// the way and then reopen. It has to put the branch back, reopen, and only
    /// then move the base — and a fake that refused only the stacked case would
    /// let a jj-spr that got that order wrong pass.
    fn refuse_a_closed_base_change(&self, number: u64) -> Result<()> {
        let closed = self
            .state
            .borrow()
            .pull_requests
            .iter()
            .any(|pull_request| {
                pull_request.number == number && pull_request.state == PullRequestState::Closed
            });

        if closed {
            return Err(self.refusal(
                GitHubRule::AClosedPullRequestsBaseCannotMove,
                format!(
                    "Pull Request #{number} is closed, so its base branch cannot be \
                     changed (this is GitHub's 422)"
                ),
            ));
        }

        Ok(())
    }

    /// Set the base of a pull request, subject to the two rules above.
    fn set_base(&self, number: u64, base: &str) -> Result<()> {
        self.refuse_a_stacked_base_change(number)?;
        self.refuse_a_closed_base_change(number)?;

        let mut state = self.state.borrow_mut();
        let pull_request = state
            .pull_requests
            .iter_mut()
            .find(|pull_request| pull_request.number == number)
            .ok_or_else(|| Error::new(format!("fake GitHub: no Pull Request #{number}")))?;
        pull_request.base = base.to_string();

        Ok(())
    }

    /// Delete a branch from the remote, reporting whether it was there — and close
    /// every open pull request based on it.
    ///
    /// GitHubRule::DeletingABaseBranchClosesItsPullRequests. Reproduced rather
    /// than merely noted, because it is the rule every "retarget first, delete
    /// after" order in jj-spr exists for: without it here, a test would watch the
    /// branch go away and see nothing wrong with it going first.
    fn delete_branch(&self, branch: &GitHubBranch) -> bool {
        let name = branch.branch_name().to_string();

        // Read before the ref goes, because a pull request closed by losing its
        // own branch still has to record where that branch was: that commit is
        // the only one it can ever be reopened at.
        let was_at = self.tip(&name);

        let repo = git2::Repository::open(&self.remote).expect("the remote repository");

        let existed = match repo.find_reference(&format!("refs/heads/{name}")) {
            Ok(mut reference) => {
                reference.delete().expect("deleting a branch");
                true
            }
            Err(_) => false,
        };

        // Both sides, which is not a detail. A branch in the middle of a chain
        // is one pull request's head and the next one's base, so deleting it
        // closes *two* — and the one closed by losing its base is the one
        // nobody meant to close and the one `crate::reopen` exists to put back.
        // A fake that only closed the second would never produce the situation
        // the repair is for.
        let mut state = self.state.borrow_mut();
        for pull_request in state.pull_requests.iter_mut() {
            if pull_request.state != PullRequestState::Open {
                continue;
            }

            let head_oid = if pull_request.head == name {
                was_at
            } else if pull_request.base == name {
                self.tip(&pull_request.head)
            } else {
                continue;
            };

            pull_request.state = PullRequestState::Closed;
            pull_request.head_oid_when_closed = Some(head_oid);
        }

        existed
    }

    /// A refusal, naming the rule of GitHub's it stands for.
    ///
    /// Naming it is the point: a test that asserts a refusal can assert *which*
    /// rule refused, and the rule is a value the contract suite has to account
    /// for. A message alone would be a claim about GitHub with nothing keeping it
    /// true.
    /// Open a pull request, as GitHub does whichever way it is asked.
    fn open_pull_request(
        &self,
        message: &MessageSectionsMap,
        base_ref_name: String,
        head_ref_name: String,
        draft: bool,
    ) -> Result<u64> {
        let mut state = self.state.borrow_mut();
        let number = state.next_number;
        state.next_number += 1;

        state.pull_requests.push(FakePullRequest {
            number,
            base: base_ref_name.clone(),
            head: head_ref_name.clone(),
            title: message
                .get(&jj_spr::message::MessageSection::Title)
                .cloned()
                .unwrap_or_default(),
            sections: message.clone(),
            state: PullRequestState::Open,
            head_oid_when_closed: None,
            draft,
            is_cross_repository: false,
            merged: None,
        });
        state.calls.push(Call::Created {
            number,
            base: base_ref_name,
            head: head_ref_name,
        });

        Ok(number)
    }

    /// One pull request as the real client reports it.
    fn read_pull_request(&self, number: u64) -> Result<PullRequest> {
        let pull_request = self
            .state
            .borrow()
            .pull_requests
            .iter()
            .find(|pull_request| pull_request.number == number)
            .cloned()
            .ok_or_else(|| Error::new(format!("fake GitHub: no Pull Request #{number}")))?;

        Ok(PullRequest {
            number,
            node_id: format!("PR_fake{number}"),
            state: pull_request.state.clone(),
            title: pull_request.title.clone(),
            body: Some(jj_spr::message::build_github_body(&pull_request.sections)),
            sections: pull_request.sections.clone(),
            base: self.branch(&pull_request.base),
            head: self.branch(&pull_request.head),
            is_cross_repository: pull_request.is_cross_repository,
            // Read off the remote at the moment of the call, exactly as the real
            // client does: it fetches the two refs and reads them back. A test
            // that pushes between two calls sees the difference, which is what
            // makes the "read every pull request before pushing anything" rule
            // testable at all.
            base_oid: self.tip(&pull_request.base),
            head_oid: self.tip(&pull_request.head),
            merge_commit: None,
            reviewers: Default::default(),
            review_status: None,
        })
    }

    fn refusal(&self, rule: GitHubRule, why: String) -> Error {
        Error::new(format!("fake GitHub ({rule:?}): {why}"))
    }

    /// Make GitHub report the requirements the default branch sets as unmet, which
    /// is what a failing required check or a missing review looks like to `land`.
    fn set_merge_requirements(&self, requirements: MergeRequirements) {
        self.state.borrow_mut().merge_requirements = Some(requirements);
    }

    /// Give the default branch a merge queue.
    fn set_merge_queue(&self, queue: Option<MergeQueue>) {
        self.state.borrow_mut().merge_queue = queue;
    }

    fn title_of(&self, number: u64) -> String {
        self.state
            .borrow()
            .pull_requests
            .iter()
            .find(|pull_request| pull_request.number == number)
            .map(|pull_request| pull_request.title.clone())
            .unwrap_or_default()
    }

    /// Squash-merge a pull request: one commit on its base branch carrying the
    /// whole of it, and the pull request closed as merged.
    ///
    /// GitHubRule::SquashMergeLandsOneCommit. Really performed against the bare
    /// repository rather than recorded, so that what a test reads off the default
    /// branch afterwards — how many commits landed, and what each one changed —
    /// is git's answer. The tree is the pull request head's, which is what a
    /// squash of an up-to-date pull request produces; nothing here merges
    /// divergent branches, and a test that needed that would need GitHub.
    ///
    /// `base` is given rather than read off the pull request because the two merge
    /// endpoints differ on it. The ordinary one merges into the pull request's own
    /// base, which `land` has already moved onto the default branch by the time it
    /// merges. The stack merge puts *every* member onto the stack's base, which is
    /// why a stack of three lands three commits on the default branch rather than
    /// one commit and two branch updates.
    fn squash_merge(
        &self,
        number: u64,
        base: &str,
        title: &str,
        message: &str,
    ) -> Result<git2::Oid> {
        let (base, head) = (base.to_string(), self.head_of(number));
        let repo = git2::Repository::open(&self.remote).expect("the remote repository");

        let base_reference = format!("refs/heads/{base}");
        let base_commit = repo
            .find_reference(&base_reference)
            .and_then(|reference| reference.peel_to_commit())
            .map_err(|error| Error::new(format!("fake GitHub: no base branch {base}: {error}")))?;
        let head_commit = repo
            .find_reference(&format!("refs/heads/{head}"))
            .and_then(|reference| reference.peel_to_commit())
            .map_err(|error| Error::new(format!("fake GitHub: no head branch {head}: {error}")))?;

        let signature = git2::Signature::new(
            "fake GitHub",
            "github@example.com",
            &git2::Time::new(1_700_000_000, 0),
        )
        .expect("a signature");
        let squashed = repo
            .commit(
                Some(&base_reference),
                &signature,
                &signature,
                &format!("{title} (#{number})\n\n{message}"),
                &head_commit.tree().expect("the head tree"),
                &[&base_commit],
            )
            .expect("the squash commit");

        let mut state = self.state.borrow_mut();
        if let Some(pull_request) = state
            .pull_requests
            .iter_mut()
            .find(|pull_request| pull_request.number == number)
        {
            pull_request.merged = Some(squashed);
            pull_request.state = PullRequestState::Closed;
        }

        Ok(squashed)
    }

    /// Whether the pull requests chain base-to-head, bottom first, which is what
    /// GitHub's stacks require of their members.
    ///
    /// Pinned live by `a_stack_pushed_by_jj_spr_becomes_a_github_stack`: that a
    /// chain jj-spr pushes satisfies GitHub is the whole of what it asserts.
    fn is_a_chain(&self, state: &FakeState, pull_requests: &[u64]) -> bool {
        let of = |number: &u64| {
            state
                .pull_requests
                .iter()
                .find(|pull_request| pull_request.number == *number)
        };

        pull_requests
            .windows(2)
            .all(|pair| match (of(&pair[0]), of(&pair[1])) {
                (Some(below), Some(above)) => above.base == below.head,
                _ => false,
            })
    }
}

impl GitHubApi for FakeGitHub {
    async fn get_pull_requests(&self, numbers: &[u64]) -> Result<Vec<PullRequest>> {
        // The real client asks nothing of GitHub for no pull requests.
        if !numbers.is_empty() {
            self.round_trip().await;
            self.state.borrow_mut().reads += 1;
        }

        numbers
            .iter()
            .map(|number| self.read_pull_request(*number))
            .collect()
    }

    async fn get_pull_request(&self, number: u64) -> Result<PullRequest> {
        self.round_trip().await;
        self.state.borrow_mut().reads += 1;

        self.read_pull_request(number)
    }

    /// One at a time and in order, which is what GitHub does with the fields of
    /// one mutation: they are executed serially, as GraphQL requires. One round
    /// trip for all of them, as the real client's one request is — and none for
    /// none, since the real client sends nothing then.
    async fn create_pull_requests(&self, new: &[NewPullRequest<'_>]) -> Result<Vec<Result<u64>>> {
        if new.is_empty() {
            return Ok(Vec::new());
        }
        self.round_trip().await;

        let timeout = self.state.borrow().creates_before_a_timeout;
        let opened: Vec<Result<u64>> = new
            .iter()
            .take(timeout.unwrap_or(usize::MAX))
            .map(|pull_request| {
                self.open_pull_request(
                    pull_request.message,
                    pull_request.base_ref_name.clone(),
                    pull_request.head_ref_name.clone(),
                    pull_request.draft,
                )
            })
            .collect();

        if timeout.is_some() {
            return Ok(new
                .iter()
                .map(|_| {
                    Err(Error::new(
                        "GitHub answered CreatePullRequests with HTTP 502",
                    ))
                })
                .collect());
        }
        Ok(opened)
    }

    async fn get_open_pull_requests_by_head(
        &self,
        heads: &[String],
    ) -> Result<HashMap<String, u64>> {
        self.round_trip().await;
        self.state.borrow_mut().reads += 1;

        Ok(self
            .state
            .borrow()
            .pull_requests
            .iter()
            .filter(|pull_request| {
                pull_request.state == PullRequestState::Open && heads.contains(&pull_request.head)
            })
            .map(|pull_request| (pull_request.head.clone(), pull_request.number))
            .collect())
    }

    async fn create_pull_request(
        &self,
        message: &MessageSectionsMap,
        base_ref_name: String,
        head_ref_name: String,
        draft: bool,
    ) -> Result<u64> {
        self.round_trip().await;

        self.open_pull_request(message, base_ref_name, head_ref_name, draft)
    }

    async fn update_pull_request(&self, number: u64, updates: PullRequestUpdate) -> Result<()> {
        self.round_trip().await;
        if let Some(base) = &updates.base {
            self.set_base(number, base)?;
        }

        {
            let mut state = self.state.borrow_mut();
            if let Some(pull_request) = state
                .pull_requests
                .iter_mut()
                .find(|pull_request| pull_request.number == number)
            {
                if let Some(title) = updates.title.clone() {
                    pull_request.title = title;
                }
                if let Some(state) = updates.state.clone() {
                    pull_request.state = state;
                }
                // GitHub stores the body, not the sections jj-spr parsed it
                // from, so a body written here has to be read back the way
                // `get_pull_request` reads one — otherwise a section that only
                // survives in the map would look like it had been written.
                if let Some(body) = updates.body.clone() {
                    pull_request.sections = jj_spr::message::parse_message(
                        &body,
                        jj_spr::message::MessageSection::Summary,
                    );
                }
            }

            state.calls.push(Call::Updated {
                number,
                base: updates.base.clone(),
            });
        }

        Ok(())
    }

    /// GitHubRule::ReopeningNeedsTheRefsBack and
    /// GitHubRule::AResurrectedBaseRefNeedsNoParticularCommit — the two rules
    /// that fix what a repair has to do, and in what order.
    ///
    /// Both refs have to be on the remote, and the stack is not consulted:
    /// GitHub reopens a stacked pull request perfectly happily, and it is only
    /// the *base change* afterwards that a stack refuses. A fake that refused
    /// the reopen while stacked would let a jj-spr that dissolved the stack too
    /// early — before the reopen, when it is not needed — look correct.
    ///
    /// The head ref is checked for identity and the base ref only for existence,
    /// which is the asymmetry `crate::reopen` is built on: it is what lets a
    /// repair put a base branch back at whatever commit suits and never fetch
    /// the one that was there.
    async fn reopen_pull_request(&self, number: u64) -> Result<()> {
        self.round_trip().await;
        let pull_request = self
            .state
            .borrow()
            .pull_requests
            .iter()
            .find(|pull_request| pull_request.number == number)
            .cloned()
            .ok_or_else(|| Error::new(format!("fake GitHub: no Pull Request #{number}")))?;

        let head_oid = self.tip(&pull_request.head);

        if head_oid.is_zero() {
            return Err(self.refusal(
                GitHubRule::ReopeningNeedsTheRefsBack,
                format!(
                    "state cannot be changed. The {} branch has been deleted",
                    pull_request.head
                ),
            ));
        }

        if self.tip(&pull_request.base).is_zero() {
            return Err(self.refusal(
                GitHubRule::ReopeningNeedsTheRefsBack,
                format!(
                    "state cannot be changed. The {} branch has been deleted",
                    pull_request.base
                ),
            ));
        }

        if pull_request
            .head_oid_when_closed
            .is_some_and(|was| was != head_oid)
        {
            return Err(self.refusal(
                GitHubRule::AResurrectedBaseRefNeedsNoParticularCommit,
                format!(
                    "state cannot be changed. The {} branch was force-pushed or recreated",
                    pull_request.head
                ),
            ));
        }

        let mut state = self.state.borrow_mut();
        if let Some(pull_request) = state
            .pull_requests
            .iter_mut()
            .find(|pull_request| pull_request.number == number)
        {
            pull_request.state = PullRequestState::Open;
            pull_request.head_oid_when_closed = None;
        }

        state.calls.push(Call::Reopened { number });

        Ok(())
    }

    async fn remote_branch_exists(&self, branch: &GitHubBranch) -> Result<bool> {
        self.round_trip().await;
        Ok(!self.tip(branch.branch_name()).is_zero())
    }

    async fn create_remote_branch(&self, branch: &GitHubBranch, oid: git2::Oid) -> Result<()> {
        self.round_trip().await;
        let repo = git2::Repository::open(&self.remote).expect("the remote repository");

        // Not forced, as the real one is not: a branch that is already there
        // belongs to somebody else and the push failing is the answer.
        repo.reference(
            &format!("refs/heads/{}", branch.branch_name()),
            oid,
            false,
            "fake GitHub: a branch put back",
        )
        .map_err(|error| {
            Error::new(format!(
                "fake GitHub: could not create {}: {error}",
                branch.branch_name()
            ))
        })?;

        self.state.borrow_mut().calls.push(Call::BranchCreated {
            branch: branch.branch_name().to_owned(),
        });

        Ok(())
    }

    async fn delete_remote_branch(&self, branch: &GitHubBranch) -> Result<bool> {
        self.round_trip().await;
        Ok(self.delete_branch(branch))
    }

    async fn retarget_pull_request(
        &self,
        number: u64,
        new_base: &GitHubBranch,
        old_base: &GitHubBranch,
    ) -> Result<bool> {
        self.round_trip().await;
        if self.state.borrow().refuses_retargets {
            return Err(Error::new(format!("#{number} may not be retargeted")));
        }
        self.set_base(number, new_base.branch_name())?;
        self.state.borrow_mut().calls.push(Call::Retargeted {
            number,
            to: new_base.branch_name().to_string(),
        });

        // The same rule the real client applies, from the same function, so that
        // a test asserting a branch went away is asserting jj-spr's rule rather
        // than the fake's reading of it.
        Ok(
            match base_branch_to_take_away(&self.config, new_base, old_base) {
                Some(old_base) => self.delete_branch(old_base),
                None => false,
            },
        )
    }

    async fn retarget_to_master_branch(
        &self,
        number: u64,
        old_base: &GitHubBranch,
    ) -> Result<bool> {
        self.round_trip().await;
        let master = self.config.master_ref.clone();

        self.retarget_pull_request(number, &master, old_base).await
    }

    async fn request_reviewers(
        &self,
        _number: u64,
        _reviewers: PullRequestRequestReviewers,
    ) -> Result<()> {
        self.round_trip().await;
        Ok(())
    }

    async fn get_open_stack_for_pull_request(&self, number: u64) -> StackResult<Option<Stack>> {
        self.round_trip().await;
        Ok(self.stack_holding(number))
    }

    async fn create_stack(&self, pull_requests: &[u64]) -> StackResult<Stack> {
        self.round_trip().await;
        if pull_requests.len() < 2 {
            return Err(StackApiError::TooFewPullRequests);
        }

        let mut state = self.state.borrow_mut();

        let already: Vec<u64> = pull_requests
            .iter()
            .copied()
            .filter(|number| {
                state
                    .stacks
                    .iter()
                    .any(|stack| stack.open && stack.members.contains(number))
            })
            .collect();
        if !already.is_empty() {
            return Err(StackApiError::AlreadyStacked {
                pull_requests: already,
            });
        }

        if !self.is_a_chain(&state, pull_requests) {
            return Err(StackApiError::NotAChain);
        }

        let number = state.next_stack_number;
        state.next_stack_number += 1;
        let stack = FakeStack {
            number,
            open: true,
            members: pull_requests.to_vec(),
        };
        state.stacks.push(stack.clone());
        state.calls.push(Call::StackCreated {
            members: pull_requests.to_vec(),
        });

        Ok(self.as_stack(&state, &stack))
    }

    async fn add_to_stack(&self, stack_number: u64, pull_requests: &[u64]) -> StackResult<Stack> {
        self.round_trip().await;
        let mut state = self.state.borrow_mut();

        let Some(position) = state
            .stacks
            .iter()
            .position(|stack| stack.number == stack_number && stack.open)
        else {
            return Err(StackApiError::StackNotFound { stack_number });
        };

        // Appending has to keep the chain: the first of the new members is based
        // on the branch of the stack's current top.
        let mut chain = state.stacks[position].members.clone();
        chain.extend_from_slice(pull_requests);
        if !self.is_a_chain(&state, &chain) {
            return Err(StackApiError::NotAChain);
        }

        state.stacks[position].members = chain;
        let stack = state.stacks[position].clone();
        state.calls.push(Call::AddedToStack {
            stack: stack_number,
            members: pull_requests.to_vec(),
        });

        Ok(self.as_stack(&state, &stack))
    }

    async fn get_stack(&self, stack_number: u64) -> StackResult<Stack> {
        self.round_trip().await;
        let state = self.state.borrow();
        let stack = state
            .stacks
            .iter()
            .find(|stack| stack.number == stack_number)
            .ok_or(StackApiError::StackNotFound { stack_number })?;

        Ok(self.as_stack(&state, stack))
    }

    async fn get_pull_requests_with_base(
        &self,
        base: &GitHubBranch,
    ) -> Result<Vec<StackedPullRequest>> {
        self.round_trip().await;
        Ok(self
            .state
            .borrow()
            .pull_requests
            .iter()
            .filter(|pull_request| {
                pull_request.state == PullRequestState::Open
                    && pull_request.base == base.branch_name()
            })
            .map(|pull_request| StackedPullRequest {
                number: pull_request.number,
                base: self.branch(&pull_request.base),
            })
            .collect())
    }

    async fn get_pull_request_mergeability(&self, number: u64) -> Result<PullRequestMergeability> {
        self.round_trip().await;
        let state = self.state.borrow();
        let pull_request = state
            .pull_requests
            .iter()
            .find(|pull_request| pull_request.number == number)
            .ok_or_else(|| Error::new(format!("fake GitHub: no Pull Request #{number}")))?;

        Ok(PullRequestMergeability {
            base: self.branch(&pull_request.base),
            head_oid: self.tip(&pull_request.head),
            mergeable: Some(true),
            merge_requirements: state.merge_requirements.unwrap_or(MergeRequirements::Met),
            merge_commit: pull_request.merged,
        })
    }

    async fn get_merge_queue(&self, _branch_name: &str) -> Result<Option<MergeQueue>> {
        self.round_trip().await;
        Ok(self.state.borrow().merge_queue.clone())
    }

    async fn enqueue_pull_request(
        &self,
        node_id: &str,
        _head_oid: git2::Oid,
    ) -> Result<MergeQueueEntry> {
        self.round_trip().await;
        // The node id is how the real client addresses a pull request over
        // GraphQL; the fake mints them as `PR_fake<number>`, so this is the one
        // place that has to read one back.
        let number = node_id
            .strip_prefix("PR_fake")
            .and_then(|number| number.parse().ok())
            .ok_or_else(|| {
                Error::new(format!("fake GitHub: not one of its node ids: {node_id}"))
            })?;

        self.state
            .borrow_mut()
            .calls
            .push(Call::Enqueued { number });

        Ok(MergeQueueEntry {
            position: 1,
            estimated_time_to_merge: None,
        })
    }

    async fn get_queued_pull_request(&self, number: u64) -> Result<QueuedPullRequest> {
        self.round_trip().await;
        let state = self.state.borrow();
        let pull_request = state
            .pull_requests
            .iter()
            .find(|pull_request| pull_request.number == number)
            .ok_or_else(|| Error::new(format!("fake GitHub: no Pull Request #{number}")))?;

        Ok(QueuedPullRequest {
            state: pull_request.state.clone(),
            merge_commit: pull_request.merged,
            entry: pull_request.merged.is_none().then_some(MergeQueueEntry {
                position: 1,
                estimated_time_to_merge: None,
            }),
        })
    }

    async fn merge_pull_request(
        &self,
        number: u64,
        title: String,
        message: String,
        head_oid: git2::Oid,
    ) -> Result<Option<git2::Oid>> {
        self.round_trip().await;
        // GitHubRule::MergingAStackedPullRequestNeedsTheAsyncEndpoint — the
        // ordinary endpoint refuses a member of a stack, which is why `land`
        // dissolves the stack even when it moves no base.
        if self.stack_holding(number).is_some() {
            return Err(self.refusal(
                GitHubRule::MergingAStackedPullRequestNeedsTheAsyncEndpoint,
                format!(
                    "Pull Request #{number} is in a stack, so this endpoint will not merge it \
                     (this is GitHub's 403)"
                ),
            ));
        }

        // GitHubRule::MergeIsLeasedToTheHead — the merge is for the commit it was
        // given, so a pull request pushed to since is refused.
        let head = self.head_of(number);
        if self.tip(&head) != head_oid {
            return Err(self.refusal(
                GitHubRule::MergeIsLeasedToTheHead,
                format!(
                    "Pull Request #{number} has moved on: the merge was asked for {head_oid}, and \
                     {head} is at {}",
                    self.tip(&head)
                ),
            ));
        }

        let base = self.base_of(number);
        let sha = self.squash_merge(number, &base, &title, &message)?;
        self.state.borrow_mut().calls.push(Call::Merged { number });

        Ok(Some(sha))
    }

    async fn merge_pull_request_async(&self, number: u64) -> StackResult<AsyncMerge> {
        self.round_trip().await;
        self.state
            .borrow_mut()
            .calls
            .push(Call::AsyncMerged { number });

        // GitHubRule::AsyncMergeMergesDownwards — everything below the pull
        // request it is given goes too, bottom first, one commit each.
        let members: Vec<u64> = match self.stack_holding(number) {
            Some(stack) => {
                let position = stack
                    .pull_requests
                    .iter()
                    .position(|member| member.number == number)
                    .expect("the stack holding it holds it");

                stack.pull_requests[..=position]
                    .iter()
                    .filter(|member| !member.is_merged())
                    .map(|member| member.number)
                    .collect()
            }
            None => vec![number],
        };

        // Onto the stack's base, which is where GitHub was observed to put every
        // member of the chain it merges.
        let stack_base = self.config.master_ref.branch_name().to_string();
        for member in &members {
            let title = self.title_of(*member);
            self.squash_merge(*member, &stack_base, &title, "")
                .map_err(|error| StackApiError::Rejected {
                    status: 405,
                    message: format!("{error}"),
                })?;
        }

        // GitHubRule::AsyncMergeRebasesTheSurvivors — GitHub then puts the
        // members above onto the stack's base and force-pushes their branches
        // onto it, keeping the stack. The retarget is reproduced here because
        // `land` reads it back; the *rebase* is not, so no test here may assert a
        // survivor's branch shape — that is what the live test is for.
        let master = self.config.master_ref.branch_name().to_string();
        {
            let mut state = self.state.borrow_mut();
            let above: Vec<u64> = state
                .stacks
                .iter()
                .filter(|stack| stack.open && stack.members.iter().any(|m| members.contains(m)))
                .flat_map(|stack| stack.members.clone())
                .filter(|member| !members.contains(member))
                .collect();

            for member in above {
                if let Some(pull_request) = state
                    .pull_requests
                    .iter_mut()
                    .find(|pull_request| pull_request.number == member)
                {
                    pull_request.base = master.clone();
                }
            }
        }

        Ok(AsyncMerge::Enqueued)
    }

    async fn unstack(&self, stack_number: u64) -> StackResult<UnstackOutcome> {
        self.round_trip().await;
        let mut state = self.state.borrow_mut();

        let Some(position) = state
            .stacks
            .iter()
            .position(|stack| stack.number == stack_number)
        else {
            return Err(StackApiError::StackNotFound { stack_number });
        };

        state.calls.push(Call::Unstacked {
            stack: stack_number,
        });

        // Nothing here has merged anything, so every member is released and the
        // stack record goes. The other outcome — a stack retained because it
        // holds a merged member — belongs to `land`, and to the live suite.
        state.stacks.remove(position);

        Ok(UnstackOutcome::Dissolved)
    }
}

// ---------------------------------------------------------------------------
// The repository harness

/// A jj repository with a bare repository standing in for GitHub's remote.
struct Local {
    _dir: tempfile::TempDir,
    remote: PathBuf,
    repo: PathBuf,
}

fn run(program: &str, args: &[&str], dir: &Path) -> String {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    assert!(
        out.status.success(),
        "{program} {args:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );

    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

impl Local {
    /// A repository with one commit on the remote's `main`, and nothing else.
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a temp dir");
        let remote = dir.path().join("remote.git");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).expect("the repository directory");

        run(
            "git",
            &[
                "init",
                "--bare",
                "--initial-branch",
                MASTER,
                remote.to_str().unwrap(),
            ],
            dir.path(),
        );

        run("jj", &["git", "init", "--colocate"], &repo);
        for (key, value) in [
            ("user.name", "jj-spr test"),
            ("user.email", "test@example.com"),
        ] {
            run("jj", &["config", "set", "--repo", key, value], &repo);
        }
        run(
            "jj",
            &["git", "remote", "add", "origin", remote.to_str().unwrap()],
            &repo,
        );

        // Seed the remote's default branch, which is what every change here is
        // measured against.
        std::fs::write(repo.join("seed.txt"), "seed\n").expect("the seed file");
        run("jj", &["commit", "-m", "seed"], &repo);
        run("jj", &["bookmark", "create", MASTER, "-r", "@-"], &repo);
        run("jj", &["git", "push", "-b", MASTER], &repo);

        Self {
            _dir: dir,
            remote,
            repo,
        }
    }

    fn config(&self, base_strategy: BaseStrategy, stack_display: StackDisplay) -> Config {
        Config {
            base_strategy,
            stack_display,
            ..Config::new(
                "acme".into(),
                "widgets".into(),
                "origin".into(),
                MASTER.into(),
                BRANCH_PREFIX.into(),
                false,
            )
        }
    }

    fn github(&self, config: &Config) -> FakeGitHub {
        FakeGitHub::new(config.clone(), self.remote.clone())
    }

    fn jj(&self) -> Jujutsu {
        Jujutsu::new(self.repo.clone()).expect("a Jujutsu repository")
    }

    /// Stack one change per title on the default branch, each adding a file of
    /// its own, leaving the working copy on the top one.
    fn stack(&self, titles: &[&str]) {
        // The first change goes on the trunk rather than on the working copy,
        // which after seeding is an empty commit on it: a run given a range that
        // reached that commit would be asked to push a change with no message.
        for (position, title) in titles.iter().enumerate() {
            let mut args = vec!["new"];
            if position == 0 {
                args.push("trunk()");
            }
            let message = describe(title);
            args.extend_from_slice(&["-m", &message]);

            run("jj", &args, &self.repo);
            self.write(title, title);
        }
    }

    /// Give the change `title` new content, which is what an amend is here.
    fn write(&self, title: &str, content: &str) {
        std::fs::write(self.repo.join(slug(title)), format!("{content}\n")).expect("a test file");
    }

    /// Run `jj spr diff` over the whole local stack.
    ///
    /// No `-m`, which is what opening a pull request looks like: the first commit
    /// on a branch takes the local change's title and summary whatever `-m` says.
    async fn diff(&self, gh: &FakeGitHub, config: &Config) -> Result<()> {
        self.diff_with(gh, config, &["--all", "-r", "trunk()..@"])
            .await
    }

    /// Run `jj spr diff` over the whole local stack, wording the commits it adds
    /// to the branches — which is what an update to an existing pull request
    /// needs.
    async fn amend(&self, gh: &FakeGitHub, config: &Config, message: &str) -> Result<()> {
        self.diff_with(gh, config, &["--all", "-r", "trunk()..@", "-m", message])
            .await
    }

    async fn diff_with(&self, gh: &FakeGitHub, config: &Config, args: &[&str]) -> Result<()> {
        let opts = diff_options(args);

        diff(opts, &self.jj(), gh, config).await
    }

    /// Run `jj spr land` on a revision.
    async fn land(&self, gh: &FakeGitHub, config: &Config, args: &[&str]) -> Result<()> {
        use clap::Parser;

        let mut argv = vec!["land"];
        argv.extend_from_slice(args);

        land(
            LandOptions::try_parse_from(argv).expect("the options should parse"),
            &self.jj(),
            gh,
            config,
        )
        .await
    }

    /// Run `jj spr close` on a revision.
    async fn close(&self, gh: &FakeGitHub, config: &Config, args: &[&str]) -> Result<()> {
        use clap::Parser;

        let mut argv = vec!["close"];
        argv.extend_from_slice(args);

        close(
            CloseOptions::try_parse_from(argv).expect("the options should parse"),
            &self.jj(),
            gh,
            config,
        )
        .await
    }

    /// The commits the default branch has gained since `before`, oldest first,
    /// each as `<first line> :: <files it changed>`.
    ///
    /// What a land is for, read off the remote: one commit per pull request, each
    /// carrying that change and no other.
    fn landed_since(&self, before: git2::Oid) -> Vec<String> {
        let repo = git2::Repository::open(&self.remote).expect("the remote repository");
        let head = repo
            .find_reference(&format!("refs/heads/{MASTER}"))
            .expect("the default branch")
            .target()
            .expect("its target");

        let mut walk = repo.revwalk().expect("a revwalk");
        walk.push(head).expect("pushing the head");
        walk.hide(before).expect("hiding the starting point");
        walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::REVERSE)
            .expect("sorting");

        walk.map(|oid| {
            let commit = repo
                .find_commit(oid.expect("a commit id"))
                .expect("a commit");
            let tree = commit.tree().expect("its tree");
            let parent = commit
                .parent(0)
                .expect("its parent")
                .tree()
                .expect("the parent tree");
            let diff = repo
                .diff_tree_to_tree(Some(&parent), Some(&tree), None)
                .expect("a diff");
            let mut files: Vec<String> = diff
                .deltas()
                .filter_map(|delta| {
                    delta
                        .new_file()
                        .path()
                        .map(|path| path.to_string_lossy().to_string())
                })
                .collect();
            files.sort();

            format!(
                "{} :: {}",
                commit.summary().ok().flatten().unwrap_or_default(),
                files.join(", ")
            )
        })
        .collect()
    }

    /// The commits `head` carries on top of `base` on the remote, oldest first,
    /// each as `<number of parents> <first line>`.
    ///
    /// The same shape the end-to-end suite reads off GitHub's compare endpoint,
    /// and for the same reason: a `2` is a merge commit, and the messages say
    /// whether a rewritten branch kept its history.
    fn commits_ahead(&self, base: &str, head: &str) -> Vec<String> {
        let repo = git2::Repository::open(&self.remote).expect("the remote repository");
        let base = repo
            .revparse_single(&format!("refs/heads/{base}"))
            .expect("the base branch")
            .id();
        let head = repo
            .revparse_single(&format!("refs/heads/{head}"))
            .expect("the head branch")
            .id();

        let mut walk = repo.revwalk().expect("a revwalk");
        walk.push(head).expect("pushing the head");
        walk.hide(base).expect("hiding the base");
        walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::REVERSE)
            .expect("sorting");

        walk.map(|oid| {
            let commit = repo
                .find_commit(oid.expect("a commit id"))
                .expect("a commit");

            format!(
                "{} {}",
                commit.parent_count(),
                commit.summary().ok().flatten().unwrap_or_default()
            )
        })
        .collect()
    }

    /// The whole message of each commit `head` carries past `base`, oldest
    /// first.
    fn messages_ahead(&self, base: &str, head: &str) -> Vec<String> {
        let repo = git2::Repository::open(&self.remote).expect("the remote repository");
        let base = repo
            .revparse_single(&format!("refs/heads/{base}"))
            .expect("the base branch")
            .id();
        let head = repo
            .revparse_single(&format!("refs/heads/{head}"))
            .expect("the head branch")
            .id();

        let mut walk = repo.revwalk().expect("a revwalk");
        walk.push(head).expect("pushing the head");
        walk.hide(base).expect("hiding the base");
        walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::REVERSE)
            .expect("sorting");

        walk.map(|oid| {
            let commit = repo
                .find_commit(oid.expect("a commit id"))
                .expect("a commit");

            commit
                .message()
                .expect("a UTF-8 message")
                .trim()
                .to_string()
        })
        .collect()
    }

    /// The files a pull request from `base` to `head` shows as changed.
    ///
    /// GitHub works this out against the merge base of the two branches, so that
    /// is what this does — it is the assertion the end-to-end suite makes with
    /// `pulls/{n}/files`, and the one that says whether a stacked branch is
    /// still measured against the branch below rather than against something
    /// further down.
    fn files_changed(&self, base: &str, head: &str) -> Vec<String> {
        let repo = git2::Repository::open(&self.remote).expect("the remote repository");
        let base = repo
            .revparse_single(&format!("refs/heads/{base}"))
            .expect("the base branch")
            .id();
        let head = repo
            .revparse_single(&format!("refs/heads/{head}"))
            .expect("the head branch")
            .id();
        let merge_base = repo.merge_base(base, head).expect("a merge base");

        let old = repo
            .find_commit(merge_base)
            .expect("the merge base commit")
            .tree()
            .expect("its tree");
        let new = repo
            .find_commit(head)
            .expect("the head commit")
            .tree()
            .expect("its tree");

        let diff = repo
            .diff_tree_to_tree(Some(&old), Some(&new), None)
            .expect("a diff");

        let mut files: Vec<String> = diff
            .deltas()
            .filter_map(|delta| {
                delta
                    .new_file()
                    .path()
                    .map(|path| path.to_string_lossy().to_string())
            })
            .collect();
        files.sort();
        files
    }

    fn tip(&self, branch: &str) -> git2::Oid {
        let repo = git2::Repository::open(&self.remote).expect("the remote repository");

        repo.find_reference(&format!("refs/heads/{branch}"))
            .expect("the branch")
            .target()
            .expect("its target")
    }

    /// Whether `descendant` has `ancestor` in its history, which is the
    /// difference between a branch that was written past and one that was
    /// rewritten.
    fn descends_from(&self, descendant: git2::Oid, ancestor: git2::Oid) -> bool {
        let repo = git2::Repository::open(&self.remote).expect("the remote repository");

        descendant == ancestor
            || repo
                .graph_descendant_of(descendant, ancestor)
                .expect("an ancestry answer")
    }

    /// Every branch on the remote under the branch prefix, sorted.
    fn spr_branches(&self) -> Vec<String> {
        let repo = git2::Repository::open(&self.remote).expect("the remote repository");

        let mut branches: Vec<String> = repo
            .branches(Some(git2::BranchType::Local))
            .expect("the branches")
            .filter_map(|branch| {
                let (branch, _) = branch.ok()?;
                let name = branch.name().ok()??.to_string();

                name.starts_with(BRANCH_PREFIX).then_some(name)
            })
            .collect();

        branches.sort();
        branches
    }

    fn has_branch(&self, branch: &str) -> bool {
        let repo = git2::Repository::open(&self.remote).expect("the remote repository");

        repo.find_reference(&format!("refs/heads/{branch}")).is_ok()
    }
}

/// The options `jj spr diff <args>` would run with.
///
/// Parsed rather than built, because `DiffOptions` is what the command line hands
/// over and a test that constructed one by hand could ask for a combination the
/// parser refuses.
fn diff_options(args: &[&str]) -> DiffOptions {
    use clap::Parser;

    let mut argv = vec!["diff"];
    argv.extend_from_slice(args);

    DiffOptions::try_parse_from(argv).expect("the options should parse")
}

fn slug(title: &str) -> String {
    title.replace(' ', "-")
}

fn describe(title: &str) -> String {
    format!("{title}\n\nSummary:\nthe summary of {title}.")
}

/// Branch names in the order [`Local::spr_branches`] returns them, so that a test
/// can name the branches it expects in the order they were pushed.
fn sorted<const N: usize>(branches: [String; N]) -> Vec<String> {
    let mut branches = branches.to_vec();
    branches.sort();
    branches
}

// ---------------------------------------------------------------------------
// The tests

/// The harness itself: a push reaches the bare repository, and the fake opens a
/// pull request for it based on the default branch.
///
/// Everything below rests on this much working, and nothing else asserts it.
#[tokio::test]
async fn the_harness_pushes_a_branch_and_opens_a_pull_request() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Synthetic, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["one change"]);
    local
        .diff(&gh, &config)
        .await
        .expect("the diff should succeed");

    let branch = gh.head_of(1);
    assert_eq!(local.spr_branches(), vec![branch.clone()]);
    assert_eq!(gh.base_of(1), MASTER);
    assert_eq!(
        local.commits_ahead(MASTER, &branch),
        vec!["1 one change".to_string()]
    );
    assert_eq!(
        local.files_changed(MASTER, &branch),
        vec![slug("one change")]
    );
}

/// Under `spr.baseStrategy = linear-rebase` every pull request branch is a chain
/// of single-parent commits on the branch below it, and no base branches are
/// generated at all.
#[tokio::test]
async fn a_linear_rebase_stack_is_a_chain_of_single_parent_commits() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["rebase bottom", "rebase top"]);
    local
        .diff(&gh, &config)
        .await
        .expect("the diff should succeed");

    let (bottom, top) = (gh.head_of(1), gh.head_of(2));

    assert_eq!(gh.base_of(1), MASTER, "the bottom is on the default branch");
    assert_eq!(
        gh.base_of(2),
        bottom,
        "the top should be based on the branch of the one below"
    );
    assert_eq!(
        local.commits_ahead(MASTER, &bottom),
        vec!["1 rebase bottom".to_string()]
    );
    assert_eq!(
        local.commits_ahead(&bottom, &top),
        vec!["1 rebase top".to_string()],
        "the top's branch should be one ordinary commit on the branch below it"
    );

    let mut expected = vec![bottom, top];
    expected.sort();
    assert_eq!(
        local.spr_branches(),
        expected,
        "the strategy should have pushed the two head branches and nothing else"
    );
}

/// Amending the bottom of a `linear-rebase` stack replays the commits of the
/// pull request above onto the new tip of the branch below: rewriting them, which
/// is what the strategy trades away, while keeping their number and their
/// messages, which is what it keeps.
///
/// The files the pull request above shows are the assertion that the replay
/// landed on the right base — a branch left behind on the old tip would show the
/// change below as well as its own.
#[tokio::test]
async fn amending_below_a_linear_rebase_pull_request_replays_its_commits() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["replay bottom", "replay top"]);
    local.diff(&gh, &config).await.expect("the first push");

    let (bottom, top) = (gh.head_of(1), gh.head_of(2));

    // A second round of the top change, so that there is review history to lose.
    local.write("replay top", "a second round");
    local
        .diff_with(&gh, &config, &["-r", "@", "-m", "the second round"])
        .await
        .expect("the second round");
    assert_eq!(
        local.commits_ahead(&bottom, &top),
        vec!["1 replay top".to_string(), "1 the second round".to_string()],
        "the amend should have added a second commit to the top's branch"
    );

    let (before_bottom, before_top) = (local.tip(&bottom), local.tip(&top));

    // Amend the change at the bottom, which is what the one above is based on.
    run("jj", &["edit", "@-"], &local.repo);
    local.write("replay bottom", "amended bottom content");
    run("jj", &["edit", "@+"], &local.repo);
    local
        .amend(&gh, &config, "amend")
        .await
        .expect("the amending push");

    assert!(
        local.descends_from(local.tip(&bottom), before_bottom),
        "nothing moved under the bottom, so its own branch should have moved forward"
    );
    assert!(
        !local.descends_from(local.tip(&top), before_top),
        "the top's branch should have been rewritten rather than added to, which is what \
         this strategy gives up"
    );
    assert_eq!(
        local.commits_ahead(&bottom, &top),
        vec!["1 replay top".to_string(), "1 the second round".to_string()],
        "both rounds should have come along, still one parent each"
    );
    assert_eq!(
        local.files_changed(&bottom, &top),
        vec![slug("replay top")],
        "the top should still be reviewing its own change and nothing else"
    );
    assert_eq!(
        gh.base_of(2),
        bottom,
        "the base should not have moved, so no stack would have to be dissolved"
    );
    assert!(
        !gh.calls()
            .iter()
            .any(|call| matches!(call, Call::Retargeted { .. })),
        "a replay retargets nothing: {:?}",
        gh.calls()
    );
}

/// A branch pushed under one of the merging strategies is rebuilt as a chain the
/// next time it is pushed under `linear-rebase`.
///
/// The review history cannot come with it — a merge commit says nothing about
/// which of its ancestors were rounds of this change — so what this pins is that
/// the branch does not stay merge-shaped.
#[tokio::test]
async fn switching_to_linear_rebase_rebuilds_a_merge_shaped_branch() {
    let local = Local::new();
    let linear = local.config(BaseStrategy::Linear, StackDisplay::None);
    let gh = local.github(&linear);

    local.stack(&["migrate bottom", "migrate top"]);
    local.diff(&gh, &linear).await.expect("the push");

    let (bottom, top) = (gh.head_of(1), gh.head_of(2));

    // Amend the bottom under `linear`, so the branch above gains the merge
    // commit that strategy brings the new base in with.
    run("jj", &["edit", "@-"], &local.repo);
    local.write("migrate bottom", "amended once");
    run("jj", &["edit", "@+"], &local.repo);
    local.amend(&gh, &linear, "amend").await.expect("the amend");

    assert!(
        local
            .commits_ahead(&bottom, &top)
            .iter()
            .any(|commit| commit.starts_with("2 ")),
        "the linear strategy should have left a merge commit to migrate away from: {:?}",
        local.commits_ahead(&bottom, &top)
    );

    let rebasing = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    run("jj", &["edit", "@-"], &local.repo);
    local.write("migrate bottom", "amended twice");
    run("jj", &["edit", "@+"], &local.repo);
    local
        .amend(&gh, &rebasing, "amend again")
        .await
        .expect("the migrating push");

    for commit in local.commits_ahead(&bottom, &top) {
        assert!(
            commit.starts_with("1 "),
            "the branch should have been rebuilt without merge commits: {commit}"
        );
    }
    assert_eq!(
        local.files_changed(&bottom, &top),
        vec![slug("migrate top")],
        "the top should still be reviewing its own change and nothing else"
    );
}

/// The first commit on a pull request branch carries the local description,
/// whatever `--message` says: GitHub words a squash of a one-commit pull
/// request from it.
#[tokio::test]
async fn opening_a_pull_request_ignores_the_message() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["opened"]);
    local
        .diff_with(&gh, &config, &["-r", "@", "-m", "not the description"])
        .await
        .expect("the push");

    assert_eq!(
        local.messages_ahead("main", &gh.head_of(1)),
        vec!["opened\n\nthe summary of opened.".to_string()],
        "the first commit should carry the local description, not the message"
    );
}

/// A branch a rebuild has to start again from its base gets the local title
/// and summary on the one commit it carries, not the message the run was given:
/// that commit is all GitHub would squash.
#[tokio::test]
async fn a_rebuilt_branch_starts_again_with_the_local_description() {
    let local = Local::new();
    let linear = local.config(BaseStrategy::Linear, StackDisplay::None);
    let gh = local.github(&linear);

    local.stack(&["restart bottom", "restart top"]);
    local.diff(&gh, &linear).await.expect("the push");

    let (bottom, top) = (gh.head_of(1), gh.head_of(2));

    // A merge commit on the top's branch, which `linear-rebase` cannot replay.
    run("jj", &["edit", "@-"], &local.repo);
    local.write("restart bottom", "amended once");
    run("jj", &["edit", "@+"], &local.repo);
    local.amend(&gh, &linear, "amend").await.expect("the amend");

    let rebasing = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    run("jj", &["edit", "@-"], &local.repo);
    local.write("restart bottom", "amended twice");
    run("jj", &["edit", "@+"], &local.repo);
    local
        .amend(&gh, &rebasing, "not the description")
        .await
        .expect("the rebuilding push");

    assert!(
        run(
            "jj",
            &["log", "--no-graph", "-r", "@", "-T", "description"],
            &local.repo
        )
        .contains("Pull-Request:"),
        "the local change should carry a trailer for the branch to leave out"
    );
    assert_eq!(
        local.messages_ahead(&bottom, &top),
        vec!["restart top\n\nthe summary of restart top.".to_string()],
        "the rebuilt branch should be one commit carrying the title and summary, \
         and no trailers"
    );
}

/// Under `spr.baseStrategy = linear` a branch only ever moves forward: every
/// commit put on it descends from what was there before, so the push needs no
/// force and GitHub keeps the review comments on every commit.
#[tokio::test]
async fn amending_below_a_linear_pull_request_only_moves_branches_forward() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Linear, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["forward bottom", "forward top"]);
    local.diff(&gh, &config).await.expect("the push");

    let branches = [gh.head_of(1), gh.head_of(2)];
    let before: Vec<git2::Oid> = branches.iter().map(|branch| local.tip(branch)).collect();

    run("jj", &["edit", "@-"], &local.repo);
    local.write("forward bottom", "amended content");
    run("jj", &["edit", "@+"], &local.repo);
    local.amend(&gh, &config, "amend").await.expect("the amend");

    for (branch, before) in branches.iter().zip(&before) {
        let after = local.tip(branch);
        assert!(
            local.descends_from(after, *before),
            "{branch} was rewritten rather than moved forward"
        );
        assert_ne!(after, *before, "{branch} should have moved");
    }
}

/// Under `spr.baseStrategy = linear` a stacked pull request is based on the
/// branch of the one below, and no base branch is generated.
#[tokio::test]
async fn a_linear_stack_bases_each_pull_request_on_the_one_below() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Linear, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["linear bottom", "linear top"]);
    local.diff(&gh, &config).await.expect("the push");

    let (bottom, top) = (gh.head_of(1), gh.head_of(2));
    assert_eq!(gh.base_of(1), MASTER);
    assert_eq!(gh.base_of(2), bottom);

    let mut expected = vec![bottom, top];
    expected.sort();
    assert_eq!(
        local.spr_branches(),
        expected,
        "no base branches should have been generated"
    );
}

/// Under `spr.baseStrategy = synthetic` a stacked pull request gets a base branch
/// of its own, carrying the parent change's tree.
#[tokio::test]
async fn a_synthetic_stack_gives_each_pull_request_a_base_branch() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Synthetic, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["synthetic bottom", "synthetic top"]);
    local.diff(&gh, &config).await.expect("the push");

    let base_of_top = gh.base_of(2);
    assert!(
        base_of_top.starts_with(&format!("{BRANCH_PREFIX}{MASTER}.")),
        "the top should be based on a generated base branch, not {base_of_top}"
    );
    assert!(
        local.has_branch(&base_of_top),
        "the generated base branch should be on the remote"
    );
    assert_eq!(
        local.files_changed(&base_of_top, &gh.head_of(2)),
        vec![slug("synthetic top")],
        "the pull request should be reviewing its own change against its base branch"
    );
}

/// Adopting `spr.baseStrategy = linear` on a stack that already has pull requests
/// moves the one above onto the branch below and takes the base branch it left
/// away — in that order, since a base branch deleted while a pull request still
/// points at it closes that pull request.
#[tokio::test]
async fn migrating_a_stack_to_linear_retargets_it_and_takes_away_its_base_branch() {
    let local = Local::new();
    let synthetic = local.config(BaseStrategy::Synthetic, StackDisplay::None);
    let gh = local.github(&synthetic);

    local.stack(&["migrate2 bottom", "migrate2 top"]);
    local.diff(&gh, &synthetic).await.expect("the first push");

    let generated = gh.base_of(2);
    assert!(local.has_branch(&generated));

    let linear = local.config(BaseStrategy::Linear, StackDisplay::None);
    local.write("migrate2 top", "amended so it needs a push");
    local
        .amend(&gh, &linear, "amend")
        .await
        .expect("the migrating push");

    let bottom = gh.head_of(1);
    assert_eq!(
        gh.base_of(2),
        bottom,
        "the top should have moved onto the branch below"
    );
    assert!(
        !local.has_branch(&generated),
        "the base branch it left should have been taken away: {generated}"
    );

    // The order, which only the call log can show: the retarget comes first, and
    // the deletion is part of it — a branch deleted before the retarget would
    // have closed the pull request.
    assert_eq!(
        gh.calls()
            .iter()
            .filter(|call| matches!(call, Call::Retargeted { .. }))
            .collect::<Vec<_>>(),
        vec![&Call::Retargeted {
            number: 2,
            to: bottom
        }]
    );
}

/// Under `spr.stackDisplay = github` the pull requests a run pushes are registered as one
/// stack, bottom first.
///
/// What the fake checks is what GitHub checks: that the pull requests chain
/// base-to-head. So this asserts jj-spr built a chain GitHub would accept, and
/// registered it in one call.
#[tokio::test]
async fn a_run_registers_its_pull_requests_as_one_stack() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["stacked bottom", "stacked middle", "stacked top"]);
    local.diff(&gh, &config).await.expect("the push");

    let stacks = gh.open_stacks();
    assert_eq!(stacks.len(), 1, "one run should register one stack");
    assert_eq!(
        stacks[0].members,
        vec![1, 2, 3],
        "the stack should hold the run's pull requests, bottom first"
    );
    assert!(
        gh.calls()
            .iter()
            .any(|call| matches!(call, Call::StackCreated { .. })),
        "the run should have created the stack: {:?}",
        gh.calls()
    );
}

/// A single change is no stack: GitHub's stacks take at least two chained pull
/// requests, so a run that pushes one registers nothing at all.
#[tokio::test]
async fn a_single_pull_request_is_not_registered_as_a_stack() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["alone"]);
    local.diff(&gh, &config).await.expect("the push");

    assert!(
        gh.open_stacks().is_empty(),
        "a run of one should register no stack"
    );
    assert!(
        !gh.calls()
            .iter()
            .any(|call| matches!(call, Call::StackCreated { .. })),
        "nothing should have been sent to the stacks API: {:?}",
        gh.calls()
    );
}

/// A run that finds nothing to do does nothing: the branches stay exactly where
/// they are, and no pull request is touched.
///
/// Worth pinning under `spr.baseStrategy = linear-rebase` above all, because that
/// is the strategy with something to get wrong here — a branch it rebuilds is
/// force-pushed, so a run that decided it had work to do when it did not would
/// rewrite a branch and notify every reviewer for nothing.
///
/// What this does *not* establish is that the rebuild is repeatable. Deliberately
/// checked twice over: a run with nothing to do never gets as far as rebuilding
/// anything, so a rebuild that came out differently every time would slip past
/// this test — `replaying_twice_gives_the_same_commits`, in `replay`, is what
/// pins that.
#[tokio::test]
async fn a_second_run_with_nothing_to_do_changes_nothing() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["idempotent bottom", "idempotent top"]);
    local.diff(&gh, &config).await.expect("the first push");

    let branches = [gh.head_of(1), gh.head_of(2)];
    let before: Vec<git2::Oid> = branches.iter().map(|branch| local.tip(branch)).collect();
    let calls_before = gh.calls().len();

    local.diff(&gh, &config).await.expect("the second push");

    for (branch, before) in branches.iter().zip(&before) {
        assert_eq!(
            local.tip(branch),
            *before,
            "{branch} moved on a run that had nothing to do"
        );
    }
    assert_eq!(
        gh.calls().len(),
        calls_before,
        "a run with nothing to do should not touch a pull request: {:?}",
        &gh.calls()[calls_before..]
    );
}

/// How many requests a run makes to read pull requests does not grow with the
/// stack: the pull requests a run starts from are read in one request, and the
/// ones whose stack sections it rewrites afterwards in one more.
///
/// The chain below the run is read in the first request too, which is why the
/// second run here pushes only the top change.
#[tokio::test]
async fn reading_the_pull_requests_takes_the_same_requests_however_tall_the_stack() {
    async fn reads_for(titles: &[&str]) -> usize {
        let local = Local::new();
        let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Section);
        let gh = local.github(&config);

        local.stack(titles);
        local.diff(&gh, &config).await.expect("the first push");

        for title in titles {
            local.write(title, &format!("{title}, amended"));
        }
        let before = gh.reads();
        local
            .diff_with(&gh, &config, &["-r", "@", "-m", "amend"])
            .await
            .expect("the second push");

        gh.reads() - before
    }

    let short = reads_for(&["reads short bottom", "reads short top"]).await;
    let tall = reads_for(&[
        "reads tall 1",
        "reads tall 2",
        "reads tall 3",
        "reads tall 4",
        "reads tall 5",
    ])
    .await;

    assert_eq!(short, 2, "one read before pushing, one for the sections");
    assert_eq!(tall, short, "a taller stack should not make more requests");
}

/// How long a run waits on GitHub does not grow with the stack. Every request to
/// the fake takes the same time on a paused clock, so the time a run takes is the
/// number of round trips it waits on one after another; requests sent together
/// count once. Each case is run over a short stack and a tall one, which must
/// come out the same.
///
/// The branches are pushed for real, in one push, and a push takes no time on
/// this clock — so this pins what is asked of GitHub, not of git.
///
/// It pins what `diff` asks for together, not how fast the real client sends
/// it: that client lets a few requests out at a time and goes one at a time
/// once GitHub rate-limits it (see `jj_spr::github::pacing`), so past that cap a
/// round costs more than one round trip. The fake sends whatever it is given.
#[tokio::test(start_paused = true)]
async fn a_run_waits_on_github_as_long_however_tall_the_stack() {
    const LATENCY: std::time::Duration = std::time::Duration::from_millis(100);

    #[derive(Clone, Copy, Debug)]
    enum Case {
        /// Opening every pull request, each with a stack section.
        Open,
        /// Pushing an amendment to every pull request.
        Amend,
        /// Opening every pull request and registering them as a GitHub stack.
        RegisterAStack,
        /// Moving every pull request off its synthetic base branch onto the one
        /// below, which retargets each one and deletes its old base.
        MigrateToLinear,
    }

    async fn rounds(case: Case, height: usize) -> u128 {
        let titles: Vec<String> = (1..=height)
            .map(|position| format!("rounds {case:?} {height} {position}"))
            .collect();
        let titles: Vec<&str> = titles.iter().map(String::as_str).collect();

        let local = Local::new();
        let (first, second) = match case {
            Case::Open | Case::Amend => (
                local.config(BaseStrategy::LinearRebase, StackDisplay::Section),
                None,
            ),
            Case::RegisterAStack => (
                local.config(BaseStrategy::LinearRebase, StackDisplay::Github),
                None,
            ),
            Case::MigrateToLinear => (
                local.config(BaseStrategy::Synthetic, StackDisplay::None),
                Some(local.config(BaseStrategy::Linear, StackDisplay::None)),
            ),
        };
        let gh = local.github(&first);
        local.stack(&titles);

        if matches!(case, Case::Amend | Case::MigrateToLinear) {
            local.diff(&gh, &first).await.expect("the first push");
        }
        // A change whose trees are already right is not pushed, so it would not
        // be migrated either: every change gets something to push.
        if matches!(case, Case::Amend | Case::MigrateToLinear) {
            let top = run(
                "jj",
                &["log", "-r", "@", "--no-graph", "-T", "change_id"],
                &local.repo,
            );
            for (position, title) in titles.iter().enumerate().rev() {
                local.write(title, &format!("{title}, amended"));
                if position > 0 {
                    run("jj", &["edit", "@-"], &local.repo);
                }
            }
            run("jj", &["edit", top.trim()], &local.repo);
        }

        gh.with_latency(LATENCY);
        let started = tokio::time::Instant::now();
        match case {
            Case::Open | Case::RegisterAStack => local.diff(&gh, &first).await,
            Case::Amend => local.amend(&gh, &first, "amend").await,
            Case::MigrateToLinear => {
                local
                    .amend(&gh, second.as_ref().expect("a second config"), "migrate")
                    .await
            }
        }
        .expect("the run under test");

        started.elapsed().as_millis() / LATENCY.as_millis()
    }

    for case in [
        Case::Open,
        Case::Amend,
        Case::RegisterAStack,
        Case::MigrateToLinear,
    ] {
        let short = rounds(case, 2).await;
        let tall = rounds(case, 5).await;

        assert!(
            short > 0,
            "{case:?}: the run should have asked GitHub something"
        );
        assert_eq!(
            tall, short,
            "{case:?}: a stack of 5 waited on {tall} round trips, a stack of 2 on {short}"
        );
    }
}

/// A run that cannot plan one of its changes pushes none of them: every change
/// is planned before anything is pushed, so a change refused at the top of the
/// stack leaves the ones below it unpushed too, rather than leaving the stack
/// half-pushed.
#[tokio::test]
async fn a_change_that_cannot_be_planned_stops_the_whole_run_before_anything_is_pushed() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Section);
    let gh = local.github(&config);

    local.stack(&["planned bottom", "planned middle"]);
    // A change with no title cannot have a pull request opened for it.
    run("jj", &["new", "-m", ""], &local.repo);
    local.write("untitled", "untitled");

    local
        .diff(&gh, &config)
        .await
        .expect_err("a change with no title should be refused");

    assert_eq!(
        gh.calls(),
        vec![],
        "nothing should have been asked of GitHub"
    );
    assert_eq!(
        local.spr_branches(),
        Vec::<String>::new(),
        "nothing should have been pushed"
    );
}

/// Two changes with the same title opened in one run get branches of their own.
/// The branches are pushed together at the end of the run, so the second change
/// cannot learn that the first one's name is taken from the remote — the run has
/// to remember it.
#[tokio::test]
async fn two_new_changes_with_one_title_get_two_branches() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["same title", "same title"]);
    local.write("same title", "same title, again");
    local.diff(&gh, &config).await.expect("the push");

    assert_ne!(gh.head_of(1), gh.head_of(2));
    assert_eq!(
        gh.base_of(2),
        gh.head_of(1),
        "the top should be based on the bottom"
    );
}

/// A request to open pull requests that GitHub gives up on partway has still
/// opened the ones it got through, and the run records those rather than
/// reporting them failed: the next run opens only what is missing, not a
/// duplicate of everything.
#[tokio::test]
async fn pull_requests_github_opened_before_failing_the_request_are_recorded() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["timeout bottom", "timeout middle", "timeout top"]);
    gh.state.borrow_mut().creates_before_a_timeout = Some(2);
    local
        .diff(&gh, &config)
        .await
        .expect_err("the top pull request was never opened");
    let recorded = |number| local.recorded(number).is_some();
    assert_eq!([1, 2, 3].map(recorded), [true, true, false]);

    gh.state.borrow_mut().creates_before_a_timeout = None;
    local.diff(&gh, &config).await.expect("the retry");

    let created: Vec<Call> = gh
        .calls()
        .into_iter()
        .filter(|call| matches!(call, Call::Created { .. }))
        .collect();
    assert_eq!(
        created.len(),
        3,
        "the retry should open only the pull request the timeout cut off: {created:?}"
    );
    assert_eq!(gh.base_of(3), gh.head_of(2));
}

/// Moving a stacked pull request's base takes it out of its GitHub stack first.
///
/// GitHub owns a stacked pull request's base ref and refuses any update carrying
/// one, so the order is forced: dissolve, then retarget. The fake refuses it too —
/// that rule is pinned live by
/// `retargeting_a_pull_request_in_a_github_stack_takes_it_out_of_the_stack` — so a
/// run that got the order wrong fails here rather than merely looking odd.
///
/// Abandoning the change below is what makes the base move: the change above then
/// sits directly on the trunk, which is what its pull request has to be against.
#[tokio::test]
async fn moving_a_stacked_pull_requests_base_unstacks_it_first() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["interlock bottom", "interlock top"]);
    local.diff(&gh, &config).await.expect("the first push");
    assert_eq!(
        gh.open_stacks().len(),
        1,
        "the run should have registered a stack to be taken apart"
    );

    run("jj", &["abandon", "@-"], &local.repo);
    local
        .diff_with(&gh, &config, &["-r", "@", "-m", "now on the trunk"])
        .await
        .expect("the retargeting push");

    assert_eq!(
        gh.base_of(2),
        MASTER,
        "the pull request should now be against the default branch"
    );

    let calls = gh.calls();
    let unstacked = calls
        .iter()
        .position(|call| matches!(call, Call::Unstacked { .. }))
        .expect("the stack should have been dissolved");
    let retargeted = calls
        .iter()
        .position(|call| matches!(call, Call::Retargeted { .. }))
        .expect("the pull request should have been retargeted");
    assert!(
        unstacked < retargeted,
        "the stack has to be dissolved before the base moves: {calls:?}"
    );
    assert!(
        gh.open_stacks().is_empty(),
        "the stack should be gone, since only `diff` registers one and this run has \
         nothing left to chain"
    );
}

/// A dry run reports and does nothing: no branch on the remote, no pull request,
/// no stack.
#[tokio::test]
async fn a_dry_run_pushes_nothing_and_opens_nothing() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["dry bottom", "dry top"]);
    local
        .diff_with(&gh, &config, &["--all", "-r", "trunk()..@", "--dry-run"])
        .await
        .expect("the dry run");

    assert!(
        local.spr_branches().is_empty(),
        "a dry run should push no branch: {:?}",
        local.spr_branches()
    );
    assert!(
        gh.calls().is_empty(),
        "a dry run should change nothing on GitHub: {:?}",
        gh.calls()
    );
}

// ---------------------------------------------------------------------------
// Landing

/// Landing a pull request squash-merges it and takes its branch away.
///
/// The commit on the default branch is the whole of what a land is for, so it is
/// read off the remote rather than taken on trust: one commit, carrying that
/// change.
#[tokio::test]
async fn landing_a_pull_request_merges_it_and_removes_its_branch() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["land alone"]);
    local.diff(&gh, &config).await.expect("the push");
    let branch = gh.head_of(1);
    let before = local.tip(MASTER);

    local
        .land(&gh, &config, &["-r", "@"])
        .await
        .expect("the land");

    assert_eq!(
        local.landed_since(before),
        vec![format!("land alone (#1) :: {}", slug("land alone"))]
    );
    assert!(
        !local.has_branch(&branch),
        "the merged pull request's branch should have been taken away: {branch}"
    );
}

/// Landing the top of a stack lands every pull request below it first, bottom
/// first, each as its own commit carrying its own change.
///
/// The alternative — merging the one asked for on its own — would put every
/// change below it on the default branch inside that one squash, and leave their
/// pull requests open with nothing to show. That is the reason `land` walks the
/// chain, and this is the test of it.
#[tokio::test]
async fn landing_the_top_of_a_stack_lands_the_ones_below_it_first() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["chain bottom", "chain middle", "chain top"]);
    local.diff(&gh, &config).await.expect("the push");
    let before = local.tip(MASTER);

    local
        .land(&gh, &config, &["-r", "@"])
        .await
        .expect("the land");

    assert_eq!(
        local.landed_since(before),
        vec![
            format!("chain bottom (#1) :: {}", slug("chain bottom")),
            format!("chain middle (#2) :: {}", slug("chain middle")),
            format!("chain top (#3) :: {}", slug("chain top")),
        ],
        "one commit per pull request, bottom first, each carrying its own change"
    );
    assert_eq!(
        gh.calls()
            .iter()
            .filter_map(|call| match call {
                Call::Merged { number } => Some(*number),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![1, 2, 3],
        "the merges should have gone bottom first"
    );
}

/// A change below the one being landed that has no pull request refuses the land,
/// and nothing is merged.
///
/// Passing over it would not leave it unlanded — the branch above carries it — it
/// would land it with nothing on GitHub to say so.
#[tokio::test]
async fn landing_over_a_change_with_no_pull_request_is_refused() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["pushed bottom"]);
    local.diff(&gh, &config).await.expect("the push");

    // A change on top that was never pushed.
    local.stack(&["never pushed"]);
    let before = local.tip(MASTER);

    let refusal = local
        .land(&gh, &config, &["-r", "@"])
        .await
        .expect_err("landing over a change with no pull request should be refused");

    assert!(
        refusal
            .messages()
            .iter()
            .any(|message| message.contains("does not refer to a Pull Request")),
        "the refusal should say why: {refusal:?}"
    );
    assert_eq!(
        local.tip(MASTER),
        before,
        "a refused land should have merged nothing"
    );
}

/// Landing under `spr.stackDisplay = github` takes the stack apart before it merges
/// anything, because GitHub's ordinary merge endpoint refuses a pull request a
/// stack holds.
///
/// The fake refuses it too — `GitHubRule::MergingAStackedPullRequestNeedsTheAsyncEndpoint`
/// — so a land that skipped the dissolve fails here rather than looking merely
/// untidy.
#[tokio::test]
async fn landing_a_stacked_pull_request_dissolves_the_stack_first() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["dissolve bottom", "dissolve top"]);
    local.diff(&gh, &config).await.expect("the push");
    assert_eq!(
        gh.open_stacks().len(),
        1,
        "there should be a stack to take apart"
    );

    local
        .land(&gh, &config, &["-r", "@-"])
        .await
        .expect("the land");

    let calls = gh.calls();
    let unstacked = calls
        .iter()
        .position(|call| matches!(call, Call::Unstacked { .. }))
        .expect("the stack should have been dissolved");
    let merged = calls
        .iter()
        .position(|call| matches!(call, Call::Merged { .. }))
        .expect("the pull request should have been merged");
    assert!(
        unstacked < merged,
        "the stack has to be dissolved before the merge: {calls:?}"
    );
}

/// `--stack` hands the chain to GitHub's stacked pull requests: one request, no
/// dissolve, and the stack left standing.
///
/// What GitHub then does with the pull requests above is its own business and the
/// live suite's — `GitHubRule::AsyncMergeRebasesTheSurvivors`. What this asserts
/// is jj-spr's side: one asynchronous merge asked for, no ordinary merge, nothing
/// unstacked, and the merged branches taken away afterwards.
#[tokio::test]
async fn landing_with_the_stack_merge_asks_github_once_and_keeps_the_stack() {
    let local = Local::new();
    let config = Config {
        land_strategy: LandStrategy::Stack,
        ..local.config(BaseStrategy::LinearRebase, StackDisplay::Github)
    };
    let gh = local.github(&config);

    local.stack(&["stackland bottom", "stackland middle", "stackland top"]);
    local.diff(&gh, &config).await.expect("the push");
    let branches = [gh.head_of(1), gh.head_of(2), gh.head_of(3)];
    let before = local.tip(MASTER);

    local
        .land(&gh, &config, &["-r", "@-"])
        .await
        .expect("the land");

    assert_eq!(
        gh.calls()
            .iter()
            .filter(|call| matches!(call, Call::AsyncMerged { .. }))
            .count(),
        1,
        "the whole chain should have been one request: {:?}",
        gh.calls()
    );
    assert!(
        !gh.calls()
            .iter()
            .any(|call| matches!(call, Call::Merged { .. } | Call::Unstacked { .. })),
        "the stack merge neither merges one at a time nor dissolves anything: {:?}",
        gh.calls()
    );
    assert_eq!(
        local.landed_since(before).len(),
        2,
        "the pull request and the one below it should have landed, and nothing else"
    );
    assert_eq!(
        gh.open_stacks().len(),
        1,
        "the stack should have been left standing"
    );
    for branch in &branches[..2] {
        assert!(
            !local.has_branch(branch),
            "a merged pull request's branch should have been taken away: {branch}"
        );
    }
    assert!(
        local.has_branch(&branches[2]),
        "the branch of the pull request above must not be taken away: {}",
        branches[2]
    );
    assert_eq!((local.recorded(1), local.recorded(2)), (None, None));
    assert!(local.recorded(3).is_some());
}

/// `--stack` is refused where the branches would not survive the rebase GitHub
/// gives them, which is every strategy but `linear-rebase`.
///
/// The refusal is the feature: this is the land that would close the pull requests
/// above. Nothing may be merged, and nothing may be dissolved.
#[tokio::test]
async fn the_stack_merge_is_refused_where_the_branches_would_not_survive_it() {
    let local = Local::new();
    let config = Config {
        land_strategy: LandStrategy::Stack,
        ..local.config(BaseStrategy::Linear, StackDisplay::Github)
    };
    let gh = local.github(&config);

    local.stack(&["unsafe bottom", "unsafe top"]);
    local.diff(&gh, &config).await.expect("the push");
    let before = local.tip(MASTER);

    let refusal = local
        .land(&gh, &config, &["-r", "@-"])
        .await
        .expect_err("--stack under spr.baseStrategy = linear should be refused");

    assert!(
        refusal
            .messages()
            .iter()
            .any(|message| message.contains("linear-rebase")),
        "the refusal should name the strategy that makes it safe: {refusal:?}"
    );
    assert_eq!(local.tip(MASTER), before, "nothing should have landed");
    assert_eq!(
        gh.open_stacks().len(),
        1,
        "a refused land must not cost the stack"
    );
}

/// A stack merge is refused when GitHub would merge more than the land is for: a
/// stack holding an open pull request below the bottom of the local chain.
///
/// There is no asking a stack merge for less, so the alternative to refusing is
/// landing somebody's change without being asked. Abandoning the bottom change
/// locally is what makes the two disagree.
#[tokio::test]
async fn the_stack_merge_is_refused_when_it_would_land_more_than_asked() {
    let local = Local::new();
    let config = Config {
        land_strategy: LandStrategy::Stack,
        ..local.config(BaseStrategy::LinearRebase, StackDisplay::Github)
    };
    let gh = local.github(&config);

    local.stack(&["extra bottom", "extra top"]);
    local.diff(&gh, &config).await.expect("the push");
    let before = local.tip(MASTER);

    // The bottom change is gone locally, so the local chain is one change while
    // the stack still holds two.
    run("jj", &["abandon", "@-"], &local.repo);

    let refusal = local
        .land(&gh, &config, &["-r", "@"])
        .await
        .expect_err("a stack merge that would land an unasked-for pull request is refused");

    assert!(
        refusal
            .messages()
            .iter()
            .any(|message| message.contains("#1") && message.contains("#2")),
        "the refusal should name both chains: {refusal:?}"
    );
    assert_eq!(local.tip(MASTER), before, "nothing should have landed");
}

/// A land is refused where GitHub reports the requirements the base branch sets
/// as unmet, and `--force` lands anyway.
#[tokio::test]
async fn a_land_is_refused_while_a_requirement_is_unmet_unless_forced() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["blocked change"]);
    local.diff(&gh, &config).await.expect("the push");
    gh.set_merge_requirements(MergeRequirements::Unmet);
    let before = local.tip(MASTER);

    local
        .land(&gh, &config, &["-r", "@"])
        .await
        .expect_err("a blocked pull request should not land");
    assert_eq!(local.tip(MASTER), before, "nothing should have landed");

    local
        .land(&gh, &config, &["-r", "@", "--force"])
        .await
        .expect("--force should land it anyway");
    assert_eq!(local.landed_since(before).len(), 1);
}

/// Landing a chain through a merge queue needs `--wait`, and is refused without
/// it before anything is queued.
///
/// Each pull request has to be merged before the next can be queued, so a land
/// that will not wait cannot reach the second one — better refused up front than
/// part way up the stack.
#[tokio::test]
async fn landing_a_chain_through_a_queue_without_waiting_is_refused() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    gh.set_merge_queue(Some(MergeQueue {
        url: "https://github.com/acme/widgets/queue/main".to_string(),
        next_entry_estimated_time_to_merge: None,
    }));

    local.stack(&["queued bottom", "queued top"]);
    local.diff(&gh, &config).await.expect("the push");

    let refusal = local
        .land(&gh, &config, &["-r", "@"])
        .await
        .expect_err("landing a chain through a queue without --wait should be refused");

    assert!(
        refusal
            .messages()
            .iter()
            .any(|message| message.contains("--wait")),
        "the refusal should point at the flag: {refusal:?}"
    );
    assert!(
        !gh.calls()
            .iter()
            .any(|call| matches!(call, Call::Enqueued { .. })),
        "nothing should have been queued: {:?}",
        gh.calls()
    );
}

// ---------------------------------------------------------------------------
// Closing

/// Closing a pull request points the ones above it at its own base and only then
/// takes its branch away.
///
/// The order is what matters and what the call log shows: a branch deleted while a
/// pull request still points at it closes that pull request
/// (`GitHubRule::DeletingABaseBranchClosesItsPullRequests`). The new base is the
/// closed pull request's own, not the default branch — closing puts nothing on the
/// default branch, so sending the one above there would swallow everything below
/// it.
#[tokio::test]
async fn closing_a_pull_request_retargets_the_ones_above_it_first() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["close bottom", "close middle", "close top"]);
    local.diff(&gh, &config).await.expect("the push");
    let (bottom, middle) = (gh.head_of(1), gh.head_of(2));

    local
        .close(&gh, &config, &["-r", "@-"])
        .await
        .expect("the close");

    assert_eq!(
        gh.base_of(3),
        bottom,
        "the pull request above should have been moved onto the closed one's own base"
    );
    assert!(
        !local.has_branch(&middle),
        "the closed pull request's branch should have been taken away: {middle}"
    );
    assert!(
        local.has_branch(&bottom),
        "the branch below is not this one's to take away: {bottom}"
    );

    let calls = gh.calls();
    let retargeted = calls
        .iter()
        .position(|call| matches!(call, Call::Retargeted { number: 3, .. }))
        .expect("the pull request above should have been retargeted");
    let closed = calls
        .iter()
        .position(|call| matches!(call, Call::Updated { number: 2, .. }))
        .expect("the pull request should have been closed");
    assert!(
        closed < retargeted,
        "the close comes first, and the retarget of the one above after it: {calls:?}"
    );
}

/// A pull request GitHub closed when its base branch was deleted is put back by
/// the next `diff`, and the branch that was put back to do it is taken away
/// again.
///
/// The situation a merge queue leaves when it deletes a landed branch before it
/// has retargeted what sits on it. Until this, `diff` refused to touch the pull
/// request at all and said to open a new one — which throws away the review.
#[tokio::test]
async fn diff_puts_back_a_pull_request_closed_by_a_deleted_base_branch() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Linear, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["repair bottom", "repair top"]);
    local.diff(&gh, &config).await.expect("the push");

    // The branch below is both the bottom pull request's head and the top one's
    // base, so deleting it closes both — which is exactly what makes the top one
    // a pull request nobody meant to close.
    let shared = gh.head_of(1);
    assert_eq!(gh.base_of(2), shared, "a linear stack chains base to head");
    gh.delete_branch(&gh.branch(&shared));

    // The change below is gone the way a landed one is, leaving one change on the
    // trunk whose pull request is closed for no reason of its own.
    run("jj", &["abandon", "@-"], &local.repo);
    local
        .diff_with(&gh, &config, &["-r", "@", "-m", "put back"])
        .await
        .expect("the repair");

    let pull_request = gh.get_pull_request(2).await.expect("the pull request");
    assert_eq!(
        pull_request.state,
        PullRequestState::Open,
        "the pull request should have been put back"
    );
    assert_eq!(
        gh.base_of(2),
        MASTER,
        "and retargeted onto the branch its change now sits on"
    );
    assert!(
        !local.has_branch(&shared),
        "the branch put back to reopen it is a scaffold and should be gone: {shared}"
    );

    // And in that order. Putting the branch back is what makes the reopen
    // possible, and the reopen is what makes the retarget possible; a repair that
    // did any of it in another order would be refused by the rules above rather
    // than merely look untidy.
    let calls = gh.calls();
    let created = calls
        .iter()
        .position(|call| matches!(call, Call::BranchCreated { branch } if *branch == shared))
        .expect("the branch should have been put back");
    let reopened = calls
        .iter()
        .position(|call| matches!(call, Call::Reopened { number: 2 }))
        .expect("the pull request should have been reopened");
    let retargeted = calls
        .iter()
        .position(|call| matches!(call, Call::Retargeted { number: 2, .. }))
        .expect("the pull request should have been retargeted");
    assert!(
        created < reopened && reopened < retargeted,
        "branch back, then reopen, then retarget: {calls:?}"
    );
}

/// A dry run over a pull request closed by a deleted base branch plans the
/// repair and makes none of it.
///
/// Worth its own test because the dry run cannot simply skip the work: the
/// commit everything below is planned against is read off the base branch, and
/// that branch is the one that is missing. So a dry run has to plan against the
/// commit a real run would put the branch back at — and one that did not would
/// not print a smaller plan, it would fail outright on a zero oid.
#[tokio::test]
async fn a_dry_run_plans_the_repair_and_changes_nothing() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Linear, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["dryrepair bottom", "dryrepair top"]);
    local.diff(&gh, &config).await.expect("the push");

    let shared = gh.head_of(1);
    gh.delete_branch(&gh.branch(&shared));
    run("jj", &["abandon", "@-"], &local.repo);

    let calls_before = gh.calls().len();
    local
        .diff_with(&gh, &config, &["-r", "@", "--dry-run"])
        .await
        .expect("the dry run");

    let pull_request = gh.get_pull_request(2).await.expect("the pull request");
    assert_eq!(
        pull_request.state,
        PullRequestState::Closed,
        "a dry run should not have reopened anything"
    );
    assert!(
        !local.has_branch(&shared),
        "and should not have put a branch back: {shared}"
    );
    assert_eq!(
        gh.calls().len(),
        calls_before,
        "a dry run should have asked GitHub to do nothing: {:?}",
        &gh.calls()[calls_before..]
    );
}

/// The repair reopens the pull request *before* it dissolves the stack holding
/// it, because the stack was never what stopped the reopen.
///
/// `GitHubRule::ReopeningNeedsTheRefsBack` from the side that is easy to get
/// wrong: everything else jj-spr does to a stacked pull request needs the stack
/// gone first, so dissolving up front looks like the safe habit. It is not — it
/// destroys a stack a run might have left alone, and the reopen would have worked
/// anyway.
#[tokio::test]
async fn a_repair_reopens_before_it_dissolves_the_stack() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&[
        "stackrepair bottom",
        "stackrepair middle",
        "stackrepair top",
    ]);
    local.diff(&gh, &config).await.expect("the push");
    assert_eq!(
        gh.open_stacks().len(),
        1,
        "the run should have made a stack"
    );

    let shared = gh.head_of(1);
    gh.delete_branch(&gh.branch(&shared));

    run("jj", &["abandon", "@--"], &local.repo);
    local
        .diff_with(
            &gh,
            &config,
            &["--all", "-r", "trunk()..@", "-m", "put back"],
        )
        .await
        .expect("the repair");

    let calls = gh.calls();
    let reopened = calls
        .iter()
        .position(|call| matches!(call, Call::Reopened { number: 2 }))
        .expect("the pull request should have been reopened");
    let unstacked = calls
        .iter()
        .position(|call| matches!(call, Call::Unstacked { .. }))
        .expect("the stack should have been dissolved to move the base");
    let retargeted = calls
        .iter()
        .position(|call| matches!(call, Call::Retargeted { number: 2, .. }))
        .expect("the pull request should have been retargeted");

    assert!(
        reopened < unstacked,
        "the reopen needs no stack dissolved and should come first: {calls:?}"
    );
    assert!(
        unstacked < retargeted,
        "and the dissolve still has to precede the retarget: {calls:?}"
    );
}

/// A pull request whose own branch is gone is not put back, and the run says why
/// rather than opening a new pull request behind the reviewer's back.
///
/// The other half of `GitHubRule::AResurrectedBaseRefNeedsNoParticularCommit`: a
/// head branch has to come back at the exact commit the closed pull request
/// records, and jj-spr has no claim to still have that commit. So this is a real
/// loss and is reported as one.
#[tokio::test]
async fn a_pull_request_whose_own_branch_is_gone_is_not_put_back() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Linear, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["ownbranch only"]);
    local.diff(&gh, &config).await.expect("the push");

    let head = gh.head_of(1);
    gh.delete_branch(&gh.branch(&head));

    local.write("ownbranch only", "amended");
    let refused = local
        .diff_with(&gh, &config, &["-r", "@", "-m", "amended"])
        .await
        .expect_err("the run should refuse");

    let said = refused.messages().join(" ");
    assert!(
        said.contains("its own branch is gone"),
        "the refusal should say which loss this is: {said}"
    );

    let pull_request = gh.get_pull_request(1).await.expect("the pull request");
    assert_eq!(
        pull_request.state,
        PullRequestState::Closed,
        "and nothing should have reopened it"
    );
}

/// A pull request somebody closed on purpose stays closed, and the run says so.
///
/// The repair is for a pull request closed *by* something, and the difference is
/// whether the branches it names are still there. Both of this one's are, so
/// reopening it is a decision and not a repair — and quietly making it would undo
/// what the person who closed it asked for.
#[tokio::test]
async fn a_pull_request_closed_on_purpose_is_left_closed() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Linear, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["onpurpose only"]);
    local.diff(&gh, &config).await.expect("the push");

    gh.update_pull_request(
        1,
        PullRequestUpdate {
            state: Some(PullRequestState::Closed),
            ..Default::default()
        },
    )
    .await
    .expect("the close");

    local.write("onpurpose only", "amended");
    let refused = local
        .diff_with(&gh, &config, &["-r", "@", "-m", "amended"])
        .await
        .expect_err("the run should refuse");

    let said = refused.messages().join(" ");
    assert!(
        said.contains("closed deliberately"),
        "the refusal should tell this apart from a branch going missing: {said}"
    );

    let calls = gh.calls();
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::Reopened { .. })),
        "nothing should have been reopened: {calls:?}"
    );
}

/// Closing a pull request that has a generated base branch takes that branch away
/// too, since nothing else was ever based on it.
#[tokio::test]
async fn closing_a_synthetic_pull_request_takes_away_its_base_branch() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Synthetic, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["synthclose bottom", "synthclose top"]);
    local.diff(&gh, &config).await.expect("the push");
    let (generated, head) = (gh.base_of(2), gh.head_of(2));
    assert!(local.has_branch(&generated));

    local
        .close(&gh, &config, &["-r", "@"])
        .await
        .expect("the close");

    assert!(
        !local.has_branch(&generated),
        "the generated base branch should have gone with it: {generated}"
    );
    assert!(
        !local.has_branch(&head),
        "and so should the head branch: {head}"
    );
}

/// Closing a pull request a GitHub stack holds dissolves the stack, because the
/// pull requests above it have to be retargeted and a stack owns their bases.
///
/// `GitHubRule::StackLocksBaseRefs` again, from the other side: the fake refuses
/// the retarget while stacked, so a close that skipped the dissolve fails here.
#[tokio::test]
async fn closing_in_a_stack_dissolves_it_before_retargeting() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["stackclose bottom", "stackclose middle", "stackclose top"]);
    local.diff(&gh, &config).await.expect("the push");
    assert_eq!(gh.open_stacks().len(), 1);

    local
        .close(&gh, &config, &["-r", "@-"])
        .await
        .expect("the close");

    let calls = gh.calls();
    let unstacked = calls
        .iter()
        .position(|call| matches!(call, Call::Unstacked { .. }))
        .expect("the stack should have been dissolved");
    let retargeted = calls
        .iter()
        .position(|call| matches!(call, Call::Retargeted { .. }))
        .expect("the pull request above should have been retargeted");
    assert!(
        unstacked < retargeted,
        "the stack has to go before a base moves: {calls:?}"
    );
}

/// The section names every pull request in the stack, top-down the way a stack
/// is drawn, and marks the one whose body it is.
#[tokio::test]
async fn the_stack_section_lists_the_stack_and_marks_the_pull_request_being_read() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Synthetic, StackDisplay::Section);
    let gh = local.github(&config);

    local.stack(&["bottom", "middle", "top"]);
    local
        .diff(&gh, &config)
        .await
        .expect("the diff should succeed");

    // Asserted by content rather than byte-for-byte: the delimiters and the
    // preamble around the list are the marker change's business, not this one's.
    for (number, expected) in [
        (1, "- #3\n- #2\n- #1 <- you are here"),
        (2, "- #3\n- #2 <- you are here\n- #1"),
        (3, "- #3 <- you are here\n- #2\n- #1"),
    ] {
        let section = gh
            .stack_section_of(number)
            .unwrap_or_else(|| panic!("PR #{number} should carry a stack section"));

        assert!(
            section.contains(expected),
            "PR #{number} should list the stack top-down and mark itself, but reads:\n{section}"
        );
    }
}

/// A stack of one is not a stack: a list with a single entry says nothing the
/// pull request does not already say, so there is no section at all.
#[tokio::test]
async fn a_lone_pull_request_gets_no_stack_section() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Synthetic, StackDisplay::Section);
    let gh = local.github(&config);

    local.stack(&["alone"]);
    local
        .diff(&gh, &config)
        .await
        .expect("the diff should succeed");

    assert_eq!(gh.stack_section_of(1), None);
}

/// The section is what `spr.stackDisplay = section` selects, and nothing else
/// writes it — this is the disjointness, seen from the outside.
#[tokio::test]
async fn the_other_stack_displays_write_no_section() {
    for display in [StackDisplay::None, StackDisplay::Github] {
        let local = Local::new();
        let config = local.config(BaseStrategy::LinearRebase, display);
        let gh = local.github(&config);

        local.stack(&["bottom", "top"]);
        local
            .diff(&gh, &config)
            .await
            .expect("the diff should succeed");

        assert_eq!(
            gh.stack_section_of(1),
            None,
            "{display:?} should not write a stack section"
        );
        assert_eq!(gh.stack_section_of(2), None, "{display:?} likewise");
    }
}

/// Switching away from the section takes it off the pull requests that have
/// one, rather than leaving a list nothing updates any more. This is what makes
/// the setting safe to change your mind about.
#[tokio::test]
async fn moving_off_the_section_takes_the_existing_ones_away() {
    let local = Local::new();
    let with_section = local.config(BaseStrategy::LinearRebase, StackDisplay::Section);
    let gh = local.github(&with_section);

    local.stack(&["bottom", "top"]);
    local
        .diff(&gh, &with_section)
        .await
        .expect("the diff should succeed");
    assert!(
        gh.stack_section_of(1).is_some(),
        "the first run should have written a section to take away"
    );

    let without = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    local
        .diff(&gh, &without)
        .await
        .expect("the second diff should succeed");

    assert_eq!(gh.stack_section_of(1), None);
    assert_eq!(gh.stack_section_of(2), None);
}

/// A pull request pushed as a cherry-pick carries its change alone and is based
/// straight on the master branch, so the run's pull requests may or may not be
/// stacked on each other. There is no one shape to describe, so none is.
#[tokio::test]
async fn a_cherry_picked_run_writes_no_stack_section() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Synthetic, StackDisplay::Section);
    let gh = local.github(&config);

    local.stack(&["bottom", "top"]);
    local
        .diff_with(
            &gh,
            &config,
            &["--all", "-r", "trunk()..@", "--cherry-pick"],
        )
        .await
        .expect("the diff should succeed");

    assert_eq!(gh.stack_section_of(1), None);
    assert_eq!(gh.stack_section_of(2), None);
}

/// A change added on top of a stack and pushed on its own is based on the pull
/// request below it, and joins the GitHub stack that already holds it.
///
/// The case that made the neighbourhood walks exist. Which change a pull request
/// is stacked on is a fact about the local chain, not about the revisions a run
/// was named, so a run of one has a change below it just as much as a run of
/// three does — it simply is not the thing that pushed it. Without that, the new
/// pull request took a base branch of its own and formed a chain of one, which
/// GitHub has no stack for, so it sat outside the stack it was visibly on top of.
#[tokio::test]
async fn a_change_added_on_top_of_a_stack_joins_it() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["joining bottom", "joining middle"]);
    local.diff(&gh, &config).await.expect("the first push");

    // A change on top of the stack, pushed without naming what is under it.
    run("jj", &["new", "-m", &describe("joining top")], &local.repo);
    local.write("joining top", "joining top");
    local
        .diff_with(&gh, &config, &["-r", "@"])
        .await
        .expect("the second push");

    assert_eq!(
        gh.base_of(3),
        gh.head_of(2),
        "the new pull request should be based on the branch of the change below it"
    );
    assert_eq!(
        local.files_changed(&gh.base_of(3), &gh.head_of(3)),
        vec![slug("joining top")],
        "and should be reviewing its own change and nothing else"
    );
    assert_eq!(
        local.spr_branches(),
        sorted([gh.head_of(1), gh.head_of(2), gh.head_of(3)]),
        "no base branch should have been generated for it"
    );

    let stacks = gh.open_stacks();
    assert_eq!(stacks.len(), 1, "there should still be the one stack");
    assert_eq!(stacks[0].number, 100, "and it should have kept its number");
    assert_eq!(
        stacks[0].members,
        vec![1, 2, 3],
        "with the new pull request added to it"
    );
    assert!(
        gh.calls()
            .iter()
            .any(|call| matches!(call, Call::AddedToStack { .. })),
        "and added rather than the stack being taken apart and rebuilt: {:?}",
        gh.calls()
    );
}

/// A run also pushes the pull requests stacked on top of what it was asked for.
///
/// Amending the bottom of a stack moves the ground under everything above it:
/// under `linear-rebase` the branch above has to be replayed onto the new
/// bottom, and left alone it would show the amended change's edits as its own
/// once GitHub next compared the two. So the run reaches upwards and does it,
/// rather than leaving a stack half-pushed and saying nothing.
#[tokio::test]
async fn a_run_pushes_the_pull_requests_stacked_on_what_it_was_asked_for() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["reaching bottom", "reaching top"]);
    local.diff(&gh, &config).await.expect("the first push");

    let (bottom, top) = (gh.head_of(1), gh.head_of(2));

    // Amend the bottom, and ask for the bottom alone.
    run("jj", &["edit", "@-"], &local.repo);
    local.write("reaching bottom", "an amended bottom");
    local
        .diff_with(&gh, &config, &["-r", "@", "-m", "amend"])
        .await
        .expect("the second push");

    assert!(
        local.descends_from(local.tip(&top), local.tip(&bottom)),
        "the branch above should have been replayed onto what the bottom became, which is \
         what a run that stopped at the revision it was given would have left undone"
    );
    assert_eq!(
        local.commits_ahead(&bottom, &top),
        vec!["1 reaching top".to_string()],
        "and should still be a chain carrying its own change"
    );
    assert_eq!(
        local.files_changed(&bottom, &top),
        vec![slug("reaching top")],
        "and should still be reviewing that change and nothing else"
    );
    assert_eq!(
        gh.base_of(2),
        bottom,
        "nothing was retargeted, so the stack has no reason to come apart"
    );
    let stacks = gh.open_stacks();
    assert_eq!(stacks.len(), 1, "there should still be the one stack");
    assert_eq!(stacks[0].number, 100, "with the same number as before");
    assert_eq!(stacks[0].members, vec![1, 2], "holding the same two");
}

/// A change inserted into the middle of a stack is woven into it: the pull
/// request above moves onto the new one, which is based on what it displaced.
///
/// Both walks at once, and the case where reaching upwards is the whole of the
/// work — the inserted change's own pull request could be opened without
/// touching anything above, and the stack would then say the two neighbours are
/// adjacent when the local chain no longer has them so.
#[tokio::test]
async fn a_change_inserted_into_a_stack_is_woven_into_it() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["weaving bottom", "weaving top"]);
    local.diff(&gh, &config).await.expect("the first push");

    run(
        "jj",
        &[
            "new",
            "--insert-before",
            "@",
            "-m",
            &describe("weaving middle"),
        ],
        &local.repo,
    );
    local.write("weaving middle", "weaving middle");
    local
        .diff_with(&gh, &config, &["-r", "@"])
        .await
        .expect("the second push");

    assert_eq!(
        gh.base_of(3),
        gh.head_of(1),
        "the inserted pull request should be based on the one it was put on top of"
    );
    assert_eq!(
        gh.base_of(2),
        gh.head_of(3),
        "and the one above should have moved onto it"
    );
    assert_eq!(
        local.files_changed(&gh.base_of(2), &gh.head_of(2)),
        vec![slug("weaving top")],
        "which is what keeps the top reviewing its own change rather than both"
    );
    assert_eq!(
        local.spr_branches(),
        sorted([gh.head_of(1), gh.head_of(2), gh.head_of(3)]),
        "no base branch should have been generated for the inserted change"
    );

    let stacks = gh.open_stacks();
    assert_eq!(stacks.len(), 1, "one stack should be left standing");
    assert_eq!(
        stacks[0].members,
        vec![1, 3, 2],
        "holding all three in the order the local chain has them. Its number is not the \
         one it had: retargeting #2 means taking apart the stack that held it, and a stack \
         cannot be reshaped in place"
    );
}

/// A branch below that has fallen behind its change is built on as GitHub has
/// it, rather than moved off.
///
/// The one thing a run cannot take on trust about a change it did not push: the
/// branch below might not carry that change as it is now. Basing the new change
/// on the local chain would put the unpushed edits into its diff, and giving it a
/// base branch of its own would leave it out of the stack. So it is carried onto
/// the branch as GitHub has it, and joins the stack there.
#[tokio::test]
async fn a_change_on_a_branch_that_has_fallen_behind_is_built_on_that_branch() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["stale bottom", "stale top"]);
    local.diff(&gh, &config).await.expect("the first push");

    // Amend the top without pushing it, so its branch no longer carries it, and
    // then stack a new change on it.
    local.write("stale top", "an amendment that was never pushed");
    run(
        "jj",
        &["new", "-m", &describe("stale newcomer")],
        &local.repo,
    );
    local.write("stale newcomer", "stale newcomer");
    local
        .diff_with(&gh, &config, &["-r", "@"])
        .await
        .expect("the second push");

    assert_eq!(
        gh.base_of(3),
        gh.head_of(2),
        "the new pull request should be based on the branch below it, stale or not"
    );
    assert_eq!(
        local.files_changed(&gh.base_of(3), &gh.head_of(3)),
        vec![slug("stale newcomer")],
        "and should be reviewing its own change, without the unpushed edits below"
    );
    let stacks = gh.open_stacks();
    assert_eq!(stacks.len(), 1, "the stack below should be left standing");
    assert_eq!(stacks[0].number, 100, "with the number it had");
    assert_eq!(
        stacks[0].members,
        vec![1, 2, 3],
        "and the new pull request added on top of it"
    );
}

/// Pushing the middle of a stack whose bottom has fallen behind leaves the stack
/// standing.
///
/// Rebasing a stack onto a newer trunk rewrites every change in it, so the
/// bottom's branch no longer carries the bottom as it is locally. A run asked
/// for the middle used to take the middle off that branch onto a base branch of
/// its own — and a retarget takes apart the stack holding it, leaving the bottom
/// out of the one registered in its place. The run was not asked to touch the
/// bottom, and the stack is not its to reshape.
///
/// Under both linear strategies: `linear` writes a commit on every push rather
/// than replaying to the same one, so it is the one where a run that wrongly
/// thinks it has work to do shows up as a branch that moved.
#[tokio::test]
async fn pushing_above_a_branch_that_has_fallen_behind_keeps_the_stack() {
    for strategy in [BaseStrategy::LinearRebase, BaseStrategy::Linear] {
        keeps_the_stack_above_a_branch_that_has_fallen_behind(strategy).await;
    }
}

async fn keeps_the_stack_above_a_branch_that_has_fallen_behind(strategy: BaseStrategy) {
    let local = Local::new();
    let config = local.config(strategy, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["behind bottom", "behind middle", "behind top"]);
    local.diff(&gh, &config).await.expect("the first push");

    let bottom = gh.head_of(1);
    let bottom_before = local.tip(&bottom);
    let id = |revset: &str| {
        run(
            "jj",
            &["log", "--no-graph", "-r", revset, "-T", "change_id"],
            &local.repo,
        )
    };
    let (bottom_change, middle_change) = (id("@--"), id("@-"));

    // Move the trunk on, and rebase the stack onto it.
    run(
        "jj",
        &["new", MASTER, "-m", "the trunk moves on"],
        &local.repo,
    );
    std::fs::write(local.repo.join("elsewhere.txt"), "elsewhere\n").expect("a test file");
    run("jj", &["bookmark", "set", MASTER, "-r", "@"], &local.repo);
    run("jj", &["git", "push", "-b", MASTER], &local.repo);
    run(
        "jj",
        &["rebase", "-s", &bottom_change, "-d", MASTER],
        &local.repo,
    );

    // Amend the middle, and ask for the middle alone.
    run("jj", &["edit", &middle_change], &local.repo);
    local.write("behind middle", "an amended middle");
    local
        .diff_with(&gh, &config, &["-r", "@", "-m", "amend"])
        .await
        .expect("the second push");

    assert_eq!(
        local.tip(&bottom),
        bottom_before,
        "the bottom was not asked for, so its branch should not have been pushed"
    );
    assert_eq!(
        gh.base_of(2),
        bottom,
        "the middle should still be based on the bottom's branch"
    );
    assert_eq!(
        local.files_changed(&gh.base_of(2), &gh.head_of(2)),
        vec![slug("behind middle")],
        "and should be reviewing its own change, without the trunk's"
    );
    assert_eq!(
        local.files_changed(&gh.base_of(3), &gh.head_of(3)),
        vec![slug("behind top")],
        "as should the top, which the run pushed because its ground moved"
    );
    assert!(
        !gh.calls()
            .iter()
            .any(|call| matches!(call, Call::Unstacked { .. })),
        "nothing should have been unstacked: {:?}",
        gh.calls()
    );
    let stacks = gh.open_stacks();
    assert_eq!(stacks.len(), 1, "the one stack should be left standing");
    assert_eq!(stacks[0].number, 100, "with the number it had");
    assert_eq!(stacks[0].members, vec![1, 2, 3], "holding all three");

    // The bottom is still behind, and still on the old trunk. Measured against
    // the trunk the local chain has moved to, the middle would look in need of
    // a rebase on every run until the bottom is pushed.
    let tips = [local.tip(&gh.head_of(2)), local.tip(&gh.head_of(3))];
    let calls_before = gh.calls().len();
    local
        .diff_with(&gh, &config, &["-r", "@", "-m", "again"])
        .await
        .expect("the third push");

    assert_eq!(
        [local.tip(&gh.head_of(2)), local.tip(&gh.head_of(3))],
        tips,
        "a run with nothing to do should push nothing"
    );
    assert_eq!(
        gh.calls().len(),
        calls_before,
        "and touch no pull request: {:?}",
        &gh.calls()[calls_before..]
    );
}

/// A change that conflicts with the stale branch below it cannot be built on
/// that branch, and gets a base branch of its own as it would have before.
///
/// That takes the stack apart, which is the price of the change's diff being
/// right: the only other base is the stale branch, and the change does not apply
/// to it.
#[tokio::test]
async fn a_change_that_conflicts_with_the_stale_branch_below_gets_its_own_base() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["clash bottom", "clash top"]);
    local.diff(&gh, &config).await.expect("the first push");

    // The bottom rewrites its file without pushing it, and the top rewrites it
    // again on top of that, so the top's edit does not apply to the file as the
    // bottom's branch has it.
    run("jj", &["edit", "@-"], &local.repo);
    local.write("clash bottom", "the bottom, unpushed");
    run("jj", &["edit", "@+"], &local.repo);
    local.write("clash bottom", "the top's take on the bottom");
    local
        .diff_with(&gh, &config, &["-r", "@", "-m", "clash"])
        .await
        .expect("the second push");

    assert!(
        config.is_synthetic_base_branch(&gh.base_of(2)),
        "the top should have a base branch of its own: {}",
        gh.base_of(2)
    );
    assert_eq!(
        local.files_changed(&gh.base_of(2), &gh.head_of(2)),
        sorted([slug("clash bottom"), slug("clash top")]),
        "reviewing everything it changes, and nothing the bottom changed"
    );
    assert!(
        gh.calls()
            .iter()
            .any(|call| matches!(call, Call::Unstacked { stack: 100 })),
        "the retarget should have taken the stack apart first: {:?}",
        gh.calls()
    );
}

/// A run that names the middle and the top together keeps the stack too: the
/// revisions given make no difference to what the middle is built on.
#[tokio::test]
async fn pushing_a_range_above_a_branch_that_has_fallen_behind_keeps_the_stack() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["range bottom", "range middle", "range top"]);
    local.diff(&gh, &config).await.expect("the first push");

    // Amend the bottom without pushing it, then amend the middle.
    run("jj", &["edit", "@--"], &local.repo);
    local.write("range bottom", "an amendment that was never pushed");
    run("jj", &["edit", "@+"], &local.repo);
    local.write("range middle", "an amended middle");
    local
        .diff_with(&gh, &config, &["--all", "-r", "@::", "-m", "amend"])
        .await
        .expect("the second push");

    assert_eq!(gh.base_of(2), gh.head_of(1));
    assert_eq!(
        local.files_changed(&gh.base_of(2), &gh.head_of(2)),
        vec![slug("range middle")],
        "the middle should be reviewing its own change, without the bottom's unpushed edits"
    );
    let stacks = gh.open_stacks();
    assert_eq!(stacks.len(), 1, "the one stack should be left standing");
    assert_eq!(stacks[0].number, 100, "with the number it had");
    assert_eq!(stacks[0].members, vec![1, 2, 3], "holding all three");
}

/// `--cherry-pick` turns the neighbourhood off, in both directions.
///
/// A cherry-picked change is against the master branch rather than against what
/// it sits on, so there is no chain for it to join — and nothing above it has
/// had its ground moved, because the run built nothing that the changes above
/// are based on.
#[tokio::test]
async fn a_cherry_pick_takes_in_no_neighbours() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["picked bottom", "picked middle", "picked top"]);
    local.diff(&gh, &config).await.expect("the first push");

    let before = local.tip(&gh.head_of(3));

    run("jj", &["edit", "@-"], &local.repo);
    local
        .diff_with(&gh, &config, &["-r", "@", "--cherry-pick", "-m", "cherry"])
        .await
        .expect("the cherry-picked push");

    assert_eq!(
        gh.base_of(2),
        MASTER,
        "the cherry-picked change should be against the default branch"
    );
    assert_eq!(
        local.tip(&gh.head_of(3)),
        before,
        "and the change above it should have been left alone"
    );
}

/// The synthetic strategy takes in no neighbours either: it bases nothing on the
/// change below, so a run has no reason to reach past what it was given.
#[tokio::test]
async fn the_synthetic_strategy_pushes_only_what_it_was_asked_for() {
    let local = Local::new();
    let config = local.config(BaseStrategy::Synthetic, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["untouched bottom", "untouched top"]);
    local.diff(&gh, &config).await.expect("the first push");

    let before = local.tip(&gh.head_of(2));

    run("jj", &["edit", "@-"], &local.repo);
    local.write("untouched bottom", "an amended bottom");
    local
        .diff_with(&gh, &config, &["-r", "@", "-m", "amend"])
        .await
        .expect("the second push");

    assert_eq!(
        local.tip(&gh.head_of(2)),
        before,
        "the pull request above should not have been pushed"
    );
}

/// A range bounded part-way up a stack does not mistake its own bottom for the
/// master branch.
///
/// `jj spr diff -r 'B..D'` and `--all --base B` say which changes to push. They
/// used to be read as saying what those changes are based on as well: the change
/// above B came out "directly based on master", so its pull request was
/// retargeted at the master branch — which took it out of its stack, put every
/// change below it into its own diff, and left the pull requests under it
/// unstacked. Only the local chain says what a change is stacked on.
#[tokio::test]
async fn a_range_bounded_inside_a_stack_keeps_what_it_pushes_stacked() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::Github);
    let gh = local.github(&config);

    local.stack(&["bounded bottom", "bounded middle", "bounded top"]);
    local.diff(&gh, &config).await.expect("the first push");

    local.write("bounded middle", "an amended middle");
    local
        .diff_with(&gh, &config, &["-r", "@--..@-", "-m", "amend"])
        .await
        .expect("the bounded push");

    assert_eq!(
        gh.base_of(2),
        gh.head_of(1),
        "the bottom of the range should still be based on the change under it, which the \
         range excluded but the local chain still has"
    );
    assert_eq!(
        local.files_changed(&gh.base_of(2), &gh.head_of(2)),
        vec![slug("bounded middle")],
        "so its diff is its own change and not everything below it too"
    );

    let stacks = gh.open_stacks();
    assert_eq!(stacks.len(), 1, "one stack should be left standing");
    assert_eq!(stacks[0].number, 100, "the one that was already there");
    assert_eq!(
        stacks[0].members,
        vec![1, 2, 3],
        "still holding all three: nothing was retargeted, so nothing had to come apart"
    );
}

/// A description jj-spr labelled before its labels took dashes is still read —
/// the run finds the pull request it names rather than opening another — and is
/// written back with the dashes, so that jj reads it as a trailer.
#[tokio::test]
async fn a_description_with_the_old_pull_request_label_is_rewritten_as_a_trailer() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);

    local.stack(&["old label"]);
    local.diff(&gh, &config).await.expect("the first push");

    let trailers = |local: &Local| {
        run(
            "jj",
            &[
                "log",
                "-r",
                "@",
                "--no-graph",
                "-T",
                r#"trailers.map(|t| t.key() ++ ": " ++ t.value()).join("\n")"#,
            ],
            &local.repo,
        )
    };
    let url = config.pull_request_url(1);
    assert_eq!(trailers(&local), format!("Pull-Request: {url}"));

    run(
        "jj",
        &[
            "describe",
            "-m",
            &format!("{}\n\nPull Request: {url}", describe("old label")),
        ],
        &local.repo,
    );
    assert_eq!(trailers(&local), "", "jj does not read the old label");

    let calls_before = gh.calls().len();
    local.diff(&gh, &config).await.expect("the second push");

    assert_eq!(trailers(&local), format!("Pull-Request: {url}"));
    assert_eq!(
        gh.calls().len(),
        calls_before,
        "the pull request the old label names is the one the run kept: {:?}",
        &gh.calls()[calls_before..]
    );
}

// ---------------------------------------------------------------------------
// Where the local change stands against what is pushed
//
// Every state is worked out twice, once with the branches GitHub reports and
// once from the ones recorded in the repository, and the two have to agree: the
// second is what `jj spr list --local` prints.

const STRATEGIES: [BaseStrategy; 3] = [
    BaseStrategy::Synthetic,
    BaseStrategy::Linear,
    BaseStrategy::LinearRebase,
];

/// The pushed change with this title, as a revset. The commits on the pull
/// request branches can have the title too, but not the trailer.
fn titled(title: &str) -> String {
    format!("subject(exact:\"{title}\") & description(substring:\"Pull-Request:\")")
}

impl Local {
    fn run_jj(&self, args: &[&str]) {
        run("jj", args, &self.repo);
    }

    /// Commit a file on the default branch and push it, as someone else's work
    /// landing would leave it.
    fn advance_master(&self, file: &str, content: &str) {
        self.run_jj(&["new", &format!("{MASTER}@origin"), "-m", "landed by others"]);
        std::fs::write(self.repo.join(file), content).expect("a test file");
        self.run_jj(&["bookmark", "set", MASTER, "-r", "@"]);
        self.run_jj(&["git", "push", "-b", MASTER]);
        self.run_jj(&["new", "root()"]);
    }

    /// The remote-tracking branch recorded for a pull request.
    fn recorded(&self, number: u64) -> Option<String> {
        let out = std::process::Command::new("git")
            .args([
                "symbolic-ref",
                "-q",
                &format!("refs/spr/acme/widgets/pull/{number}"),
            ])
            .current_dir(&self.repo)
            .output()
            .expect("git");
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// Forget a branch as a fetch does once it is deleted on the remote.
    fn prune(&self, branch: &str) {
        let tracking = format!("refs/remotes/origin/{branch}");
        run("git", &["update-ref", "-d", &tracking], &self.repo);
    }

    fn assert_unknown(&self, config: &Config, number: u64) {
        let state = &self.states_offline(config)[&number];
        assert_eq!((state.code, &state.pushed_head), (Code::Unknown, &None));
        let reason = state.reason.expect("a reason");
        assert!(reason.contains("run `jj git fetch`, then `jj-spr list`"));
    }

    fn states_online(&self, gh: &FakeGitHub, config: &Config) -> HashMap<u64, LocalState> {
        let jj = self.jj();
        let pushed = gh
            .state
            .borrow()
            .pull_requests
            .iter()
            .map(|pull_request| {
                (
                    pull_request.number,
                    Pushed {
                        head_oid: gh.tip(&pull_request.head),
                        base_oid: gh.tip(&pull_request.base),
                        base_branch: pull_request.base.clone(),
                    },
                )
            })
            .collect();

        local_states(
            &jj,
            config,
            &jj.get_local_changes(config).expect("the local changes"),
            Some(&pushed),
        )
        .expect("the states")
    }

    fn states_offline(&self, config: &Config) -> HashMap<u64, LocalState> {
        let jj = self.jj().ignoring_working_copy();

        local_states(
            &jj,
            config,
            &jj.get_local_changes(config).expect("the local changes"),
            None,
        )
        .expect("the states")
    }

    /// The code of each pull request, lowest number first, and proof that it is
    /// the same with GitHub and without.
    fn codes(&self, gh: &FakeGitHub, config: &Config) -> Vec<Code> {
        let sorted = |states: HashMap<u64, LocalState>| {
            let mut states: Vec<_> = states.into_iter().collect();
            states.sort_by_key(|&(number, _)| number);
            states
        };
        let online = sorted(self.states_online(gh, config));
        let offline = sorted(self.states_offline(config));
        assert_eq!(offline, online, "GitHub and the refs should agree");

        online.into_iter().map(|(_, state)| state.code).collect()
    }
}

#[tokio::test]
async fn a_stack_just_pushed_is_the_same_under_every_strategy() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::Section);
        let gh = local.github(&config);
        local.stack(&["first", "second", "third"]);
        local.diff(&gh, &config).await.expect("the push");

        assert_eq!(
            local.codes(&gh, &config),
            [Code::Same, Code::Same, Code::Same],
            "{strategy:?}"
        );

        let state = &local.states_offline(&config)[&2];
        assert_eq!(
            state.pushed_head,
            Some(local.tip(&gh.head_of(2)).to_string())
        );
        assert_eq!(state.title.as_deref(), Some("second"));
        assert_eq!(state.body, "the summary of second.");
        assert_eq!(state.reason, None);
        assert_eq!(state.copies, None);
    }
}

/// The change below being amended gives the one above another base, and no
/// change of its own.
#[tokio::test]
async fn amending_the_bottom_changes_it_and_only_rebases_the_one_above() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second", "third"]);
        local.diff(&gh, &config).await.expect("the push");

        local.run_jj(&["edit", &titled("first")]);
        local.write("first", "amended");
        local.run_jj(&["status"]);
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Changed, Code::Rebased, Code::Rebased],
            "{strategy:?}"
        );

        // And pushing it settles all three.
        local.run_jj(&["edit", &titled("third")]);
        local.amend(&gh, &config, "amend").await.expect("the push");
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Same, Code::Same, Code::Same],
            "{strategy:?}"
        );
    }
}

#[tokio::test]
async fn amending_the_top_leaves_the_bottom_the_same() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");

        local.write("second", "amended");
        local.run_jj(&["status"]);
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Same, Code::Changed],
            "{strategy:?}"
        );
    }
}

#[tokio::test]
async fn moving_a_stack_to_a_newer_trunk_only_rebases_it() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");

        local.advance_master("landed.txt", "landed\n");
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Same, Code::Same],
            "a trunk nobody moved to changes nothing, {strategy:?}"
        );

        local.run_jj(&["rebase", "-s", &titled("first"), "-o", "main@origin"]);
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Rebased, Code::Rebased],
            "{strategy:?}"
        );
    }
}

/// Once the bottom has landed, the branch above still carries its commits, so
/// the pull request's diff takes them in until it is pushed again. They are not
/// something the local change lost.
#[tokio::test]
async fn landing_the_bottom_only_rebases_the_one_above() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");

        local
            .land(&gh, &config, &["-r", &titled("first")])
            .await
            .expect("the land");
        local.run_jj(&["git", "fetch"]);
        local.run_jj(&["rebase", "-r", &titled("second"), "-o", "main@origin"]);

        assert_eq!(
            local.states_online(&gh, &config)[&2].code,
            Code::Rebased,
            "{strategy:?}"
        );
        assert_eq!(
            local.states_offline(&config)[&2].code,
            Code::Rebased,
            "{strategy:?}"
        );
    }
}

/// A hunk squashed from one change of a stack into the next leaves the top's
/// tree as it was, and both diffs different.
#[tokio::test]
async fn moving_content_between_two_changes_changes_both() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        std::fs::write(local.repo.join("extra"), "extra\n").expect("a test file");
        local.diff(&gh, &config).await.expect("the push");

        local.run_jj(&[
            "squash",
            "--from",
            &titled("second"),
            "--into",
            &titled("first"),
            "extra",
        ]);
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Changed, Code::Changed],
            "{strategy:?}"
        );
    }
}

/// What moved down may be all the change held when it was first pushed. Its own
/// earlier commit is then what the change below looks like now, and is still no
/// base of it.
#[tokio::test]
async fn moving_the_first_round_of_a_change_below_changes_both() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");
        std::fs::write(local.repo.join("extra"), "extra\n").expect("a test file");
        local
            .amend(&gh, &config, "more")
            .await
            .expect("the second round");
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Same, Code::Same],
            "{strategy:?}"
        );

        local.run_jj(&[
            "squash",
            "--from",
            &titled("second"),
            "--into",
            &titled("first"),
            "second",
        ]);
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Changed, Code::Changed],
            "{strategy:?}"
        );
    }
}

/// A conflict is jj's to report: the git tree of a conflicted commit is not its
/// files. The change above inherits it until it resolves it, and then has a
/// parent there is no diff from.
#[tokio::test]
async fn a_conflicted_change_is_a_conflict() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first", "second"]);
    local.diff(&gh, &config).await.expect("the push");

    local.advance_master("first", "landed first\n");
    local.run_jj(&["rebase", "-s", &titled("first"), "-o", "main@origin"]);
    assert_eq!(local.codes(&gh, &config), [Code::Conflict, Code::Conflict]);

    // It is one whatever was pushed, so not finding the branch hides nothing.
    let branch = format!("refs/remotes/origin/{}", gh.head_of(1));
    let tip = local.tip(&gh.head_of(1)).to_string();
    run("git", &["update-ref", "-d", &branch], &local.repo);
    let state = &local.states_offline(&config)[&1];
    assert_eq!(state.code, Code::Conflict);
    assert_eq!(state.pushed_head, None);
    assert_eq!(state.reason, None);
    run("git", &["update-ref", &branch, &tip], &local.repo);

    local.run_jj(&["edit", &titled("second")]);
    local.write("first", "resolved");
    local.run_jj(&["status"]);
    assert_eq!(local.codes(&gh, &config), [Code::Conflict, Code::Unknown]);
    assert_eq!(
        local.states_offline(&config)[&2].reason,
        Some("the change below has conflicts")
    );
}

/// Without its remote-tracking ref the recorded branch leads nowhere, and with
/// GitHub's answer but not the commit there is nothing to compare with.
#[tokio::test]
async fn a_head_that_is_not_here_is_unknown() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first", "second"]);
    local.diff(&gh, &config).await.expect("the push");

    local.prune(&gh.head_of(2));
    assert_eq!(local.states_offline(&config)[&1].code, Code::Same);
    local.assert_unknown(&config, 2);

    let jj = local.jj();
    let elsewhere = git2::Oid::from_str(&"1".repeat(40)).expect("an oid");
    let pushed = HashMap::from([(
        1,
        Pushed {
            head_oid: elsewhere,
            base_oid: elsewhere,
            base_branch: MASTER.to_string(),
        },
    )]);
    let changes = jj.get_local_changes(&config).expect("the local changes");
    let states = local_states(&jj, &config, &changes, Some(&pushed)).expect("the states");
    assert_eq!(states.len(), 1, "only what GitHub listed: {states:?}");
    assert_eq!(states[&1].code, Code::Unknown);
    assert_eq!(states[&1].pushed_head, Some(elsewhere.to_string()));
}

/// The branch keeps the name of the title the pull request was opened with.
#[tokio::test]
async fn a_retitled_change_is_still_compared_with_its_branch() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");

    local.write("first", "amended");
    let message = run(
        "jj",
        &["log", "-r", "@", "--no-graph", "-T", "description"],
        &local.repo,
    );
    local.run_jj(&["describe", "-m", &message.replacen("first", "renamed", 1)]);

    assert_eq!(local.codes(&gh, &config), [Code::Changed]);
    assert_eq!(
        local.states_offline(&config)[&1].title.as_deref(),
        Some("renamed")
    );
}

/// Two pull requests with one title differ only in the number on the branch.
#[tokio::test]
async fn changes_with_one_title_keep_to_their_own_branches() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    for content in ["one", "two"] {
        local.run_jj(&["new", "trunk()", "-m", &describe("twin")]);
        local.write("twin", content);
        local.diff(&gh, &config).await.expect("the push");
    }
    assert_ne!(gh.head_of(1), gh.head_of(2));

    local.write("twin", "amended");
    local.run_jj(&["status"]);
    assert_eq!(local.codes(&gh, &config), [Code::Same, Code::Changed]);

    // The other one's branch is no stand-in for one that is gone.
    local.prune(&gh.head_of(2));
    assert_eq!(local.states_offline(&config)[&1].code, Code::Same);
    local.assert_unknown(&config, 2);
}

/// GitHub's "Update branch" merges the default branch into the pull request's,
/// which moves the merge base and leaves the diff alone.
#[tokio::test]
async fn a_trunk_merged_into_the_branch_is_not_a_change() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    local.advance_master("landed.txt", "landed\n");

    let clone = local.repo.parent().unwrap().join("clone");
    let head = gh.head_of(1);
    run(
        "git",
        &[
            "clone",
            "-b",
            &head,
            local.remote.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
        &local.remote,
    );
    for args in [
        &["config", "user.name", "GitHub"][..],
        &["config", "user.email", "github@example.com"],
        &[
            "merge",
            "--no-ff",
            "-m",
            "Merge branch 'main'",
            "origin/main",
        ],
        &["push", "origin", "HEAD"],
    ] {
        run("git", args, &clone);
    }
    local.run_jj(&["git", "fetch"]);
    assert_eq!(local.codes(&gh, &config), [Code::Rebased]);

    local.run_jj(&["rebase", "-s", &titled("first"), "-o", "main@origin"]);
    assert_eq!(local.codes(&gh, &config), [Code::Same]);
}

/// A change with the marker is pushed as it would be on the default branch, so
/// that is what its branch is compared with.
#[tokio::test]
async fn a_cherry_picked_change_is_compared_on_the_default_branch() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first", "second"]);
    local
        .diff_with(&gh, &config, &["-r", "@", "--cherry-pick"])
        .await
        .expect("the push");
    assert_eq!(gh.base_of(1), MASTER);
    assert_eq!(local.codes(&gh, &config), [Code::Same]);

    local.write("second", "amended");
    local.run_jj(&["status"]);
    assert_eq!(local.codes(&gh, &config), [Code::Changed]);
}

/// Carrying the change onto the default branch follows a file the change below
/// renamed, so the pull request edits it under its old name.
#[tokio::test]
async fn a_cherry_picked_edit_of_a_file_renamed_below_is_the_same() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    let lines = "1\n2\n3\n4\n5\n6\n7\n8\n";
    local.advance_master("old-name", lines);
    local.stack(&["first"]);
    std::fs::rename(local.repo.join("old-name"), local.repo.join("new-name")).expect("the rename");
    local.run_jj(&["new", "-m", &describe("second")]);
    std::fs::write(local.repo.join("new-name"), lines.replace("8", "eight")).expect("a test file");
    local
        .diff_with(&gh, &config, &["-r", "@", "--cherry-pick"])
        .await
        .expect("the push");
    assert_eq!(local.codes(&gh, &config), [Code::Same]);

    std::fs::write(local.repo.join("new-name"), lines.replace("8", "ate")).expect("a test file");
    local.run_jj(&["status"]);
    // What this makes on the default branch is in no commit yet.
    let objects = || run("git", &["count-objects", "-v"], &local.repo);
    let stored = objects();
    assert_eq!(local.codes(&gh, &config), [Code::Changed]);
    assert_eq!(objects(), stored, "a comparison should store nothing");
}

#[tokio::test]
async fn a_change_emptied_since_it_was_pushed_is_changed() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first", "second"]);
    local.diff(&gh, &config).await.expect("the push");

    local.run_jj(&["restore"]);
    assert_eq!(local.codes(&gh, &config), [Code::Same, Code::Changed]);
}

/// An empty change has the tree of the one below it, which must not pass for
/// its own.
#[tokio::test]
async fn an_empty_change_pushed_as_it_is_is_the_same() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.run_jj(&["restore"]);
        local.diff(&gh, &config).await.expect("the push");

        assert_eq!(
            local.codes(&gh, &config),
            [Code::Same, Code::Same],
            "{strategy:?}"
        );
    }
}

impl Local {
    /// Push a release line that left the default branch before the one commit
    /// `advance_master` gives it here, and has a commit of its own. jj counts the
    /// commits of a branch it tracks among the local changes.
    fn release_line(&self, is_tracked: bool) {
        self.run_jj(&["new", "main@origin", "-m", "release"]);
        std::fs::write(self.repo.join("release"), "release\n").expect("a test file");
        self.run_jj(&["bookmark", "create", "release", "-r", "@"]);
        self.run_jj(&["git", "push", "-b", "release"]);
        if !is_tracked {
            // What a fetch leaves of a branch nobody here works on.
            self.run_jj(&["bookmark", "untrack", "release", "--remote", "origin"]);
        }
        self.run_jj(&["new", "root()"]);
        self.advance_master("landed", "landed\n");
    }

    fn id(&self, revset: &str, template: &str) -> String {
        run(
            "jj",
            &["log", "--no-graph", "-r", revset, "-T", template],
            &self.repo,
        )
    }

    /// Copy a change onto the release line, trailer and all, and edit the copy.
    /// Returns the change id of the copy.
    fn backport(&self, change: &str) -> String {
        self.run_jj(&["duplicate", change, "-o", "release@origin"]);
        self.run_jj(&["edit", "children(release@origin)"]);
        self.write("first", "for the release");
        self.run_jj(&["status"]);
        self.id("@", "change_id.short()")
    }

    /// Give the change being edited an id in the lower or the upper half of all
    /// ids, so that a tie the id would settle is not settled by chance. Returns
    /// the new id.
    fn renamed(&self, is_lower: bool) -> String {
        loop {
            self.run_jj(&["metaedit", "--update-change-id", "-r", "@"]);
            let id = self.id("@", "change_id.short()");
            // jj writes ids in the letters from `k` to `z`.
            if (id.as_str() < "s") == is_lower {
                return id;
            }
        }
    }

    /// The change reported for the first pull request, once it is known to be
    /// the same with GitHub and without.
    fn reported(&self, gh: &FakeGitHub, config: &Config) -> LocalState {
        self.codes(gh, config);
        self.states_offline(config)
            .remove(&1)
            .expect("the first pull request")
    }
}

/// A backport is another change that kept the trailer. It differs from what was
/// pushed for a reason of its own, and says nothing about whether the pull
/// request's own change is up to date, whether or not jj tracks the release line.
#[tokio::test]
async fn a_backport_does_not_speak_for_the_change_it_copies() {
    for is_tracked in [false, true] {
        let local = Local::new();
        let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
        let gh = local.github(&config);
        local.release_line(is_tracked);
        local.stack(&["first"]);
        local.diff(&gh, &config).await.expect("the push");
        // The id would settle it for the backport.
        let original = local.renamed(false);
        local.backport(&original);
        let backport = local.renamed(true);

        let check = |code: Code| {
            let state = local.reported(&gh, &config);
            assert_eq!((state.code, &state.change), (code, &original));
            assert_eq!(state.commit, local.id(&original, "commit_id"));
            assert_eq!(state.title.as_deref(), Some("first"));
            assert_eq!(state.body, "the summary of first.");
            assert_eq!(state.copies, Some(2));
        };
        // The backport is retitled, so that whose title is reported shows.
        let message = local.id("@", "description");
        local.run_jj(&["describe", "-m", &message.replace("first", "backport")]);
        check(Code::Same);

        local.advance_master("newer", "newer\n");
        local.run_jj(&["rebase", "-r", &original, "-o", "main@origin"]);
        check(Code::Rebased);

        // Both differ now, and only one is where the pull request is going.
        local.run_jj(&["edit", &original]);
        local.write("first", "amended");
        local.run_jj(&["status"]);
        check(Code::Changed);

        // The one of them jj lists first is the other way about.
        local.run_jj(&["edit", &backport]);
        local.write("first", "for the release again");
        local.run_jj(&["status"]);
        check(Code::Changed);
    }
}

/// A pull request into a release line has its own change there, and the copy is
/// the one on the default branch.
#[tokio::test]
async fn a_copy_on_the_default_branch_does_not_speak_for_a_change_on_a_release_line() {
    for is_tracked in [false, true] {
        let local = Local::new();
        let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
        local.release_line(is_tracked);
        let into_release = Config {
            master_ref: config.new_github_branch("release"),
            ..config.clone()
        };
        let gh = local.github(&into_release);
        local.stack(&["first"]);
        local.run_jj(&["rebase", "-r", "@", "-o", "release@origin"]);
        local
            .diff_with(&gh, &into_release, &["-r", "@"])
            .await
            .expect("the push");
        local.write("first", "amended");
        // The id would settle it for the copy.
        let original = local.renamed(false);

        local.run_jj(&["duplicate", "@", "-o", "main@origin"]);
        local.run_jj(&["edit", "children(main@origin) ~ empty()"]);
        local.write("first", "for the default branch");
        let copy = local.renamed(true);
        assert_ne!(original, copy);

        let state = local.reported(&gh, &config);
        assert_eq!((state.code, state.copies), (Code::Changed, Some(2)));
        assert_eq!(state.change, original);
    }
}

/// A copy that was not edited is closer than an original that was.
#[tokio::test]
async fn the_copy_closest_to_what_is_pushed_is_the_one_reported() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    local.run_jj(&["duplicate", "@"]);

    for other in ["", " ~ @"] {
        local.run_jj(&["edit", &format!("latest({}{other})", titled("first"))]);
        let edited = local.id("@", "change_id.short()");
        local.write("first", "amended");
        local.run_jj(&["status"]);
        let state = local.reported(&gh, &config);
        assert_eq!((state.code, state.copies), (Code::Same, Some(2)));
        assert_ne!(state.change, edited);
        local.write("first", "first");
        local.run_jj(&["status"]);
    }
}

/// Nothing tells two such copies apart, so the choice has to be one that touching
/// either does not change: jj lists the last one touched first.
#[tokio::test]
async fn a_tie_between_copies_is_settled_the_same_way_every_time() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    let original = local.id("@", "change_id.short()");
    local.run_jj(&["duplicate", "@"]);
    let copy = local.id(&format!("{} ~ @", titled("first")), "change_id.short()");

    local.run_jj(&["edit", &copy]);
    local.write("first", "amended");
    local.run_jj(&["status"]);

    let mut listed_first = Vec::new();
    let mut reported = Vec::new();
    for (round, change) in [&original, &copy, &original, &copy].into_iter().enumerate() {
        local.run_jj(&["edit", change]);
        local.write("first", &format!("amended {round}"));
        local.run_jj(&["status"]);
        let jj = local.jj();
        let changes = jj.get_local_changes(&config).expect("the local changes");
        listed_first.push(changes[0].oid);
        let state = local.reported(&gh, &config);
        assert_eq!((state.code, state.copies), (Code::Changed, Some(2)));
        reported.push(state.change);
    }
    listed_first.dedup();
    assert_eq!(listed_first.len(), 4, "the log order should have changed");
    reported.dedup();
    assert_eq!(reported.len(), 1, "{reported:?}");
}

/// Either side of a divergent change may hold the edit, so there the one with
/// work that is not pushed is reported, next to a backport too.
#[tokio::test]
async fn the_edited_side_of_a_divergent_change_is_reported() {
    for edited_first in [true, false] {
        let local = Local::new();
        let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
        let gh = local.github(&config);
        local.release_line(false);
        local.stack(&["first"]);
        local.diff(&gh, &config).await.expect("the push");
        let change = local.id("@", "change_id.short()");
        let before = run(
            "jj",
            &["op", "log", "-n1", "--no-graph", "-T", "id.short()"],
            &local.repo,
        );

        let message = local.id("@", "description");
        local.write("first", "one way");
        local.run_jj(&["status"]);
        let reworded = message.replace("the summary", "another summary");
        local.run_jj(&["--at-op", &before, "describe", "-m", &reworded]);
        local.run_jj(&["log"]);
        let side = |is: &str| {
            let reworded = "description(substring:\"another summary\")";
            local.id(&format!("{} {is} {reworded}", titled("first")), "commit_id")
        };

        // jj lists the side touched last first.
        if edited_first {
            local.run_jj(&["edit", &side("~")]);
            local.write("first", "one way or another");
            local.run_jj(&["status"]);
        } else {
            let again = reworded.replace("another summary", "yet another summary");
            local.run_jj(&["describe", "-r", &side("&"), "-m", &again]);
        }
        let edited = side("~");
        let jj = local.jj();
        let changes = jj.get_local_changes(&config).expect("the local changes");
        assert_eq!(changes[0].oid.to_string() == edited, edited_first);

        let check = |copies| {
            let state = local.reported(&gh, &config);
            assert_eq!((state.code, state.copies), (Code::Changed, Some(copies)));
            assert_eq!(
                (state.change, state.commit),
                (change.clone(), edited.clone())
            );
        };
        check(2);
        local.backport(&side("&"));
        check(3);
    }
}

/// `jj spr diff` does not push past a fork, so amending below one leaves both
/// branches above on a commit the branch below no longer has.
#[tokio::test]
async fn a_branch_left_behind_by_a_rewritten_base_is_only_rebased() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");
        local.run_jj(&["new", &titled("first"), "-m", &describe("other")]);
        local.write("other", "other");
        local.diff(&gh, &config).await.expect("the second push");

        local.run_jj(&["edit", &titled("first")]);
        local.write("first", "amended");
        local
            .diff_with(&gh, &config, &["-r", "@", "-m", "amend"])
            .await
            .expect("the push of the bottom alone");
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Same, Code::Rebased, Code::Rebased],
            "{strategy:?}"
        );
    }
}

/// Swapping two changes gives each another base. The branch now below was
/// pushed above this one, so it meets this one's at this one's own commit.
#[tokio::test]
async fn swapping_two_changes_only_rebases_them() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");

        local.run_jj(&[
            "rebase",
            "-r",
            &titled("second"),
            "--before",
            &titled("first"),
        ]);
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Rebased, Code::Rebased],
            "{strategy:?}"
        );
    }
}

/// A change split off another shares its past but not its branch.
#[tokio::test]
async fn a_change_split_off_a_pushed_one_has_its_own_branch() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    std::fs::write(local.repo.join("extra"), "extra\n").expect("a test file");
    local.diff(&gh, &config).await.expect("the push");

    local.run_jj(&["split", "-m", &describe("split off"), "extra"]);
    local.run_jj(&["edit", &titled("first")]);
    local.amend(&gh, &config, "split").await.expect("the push");
    assert_eq!(local.codes(&gh, &config), [Code::Same, Code::Same]);
}

/// Binary files, modes and renames go through real commits here; the merge
/// rules themselves are unit tests.
#[cfg(unix)]
#[tokio::test]
async fn binary_files_modes_and_renames_survive_a_rebase() {
    use std::os::unix::fs::PermissionsExt;

    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    let path = |name: &str| local.repo.join(name);

    local.advance_master("script", "echo\n");
    local.stack(&["first"]);
    std::fs::rename(path("seed.txt"), path("moved.txt")).expect("the rename");
    std::fs::write(path("image"), b"\0\x01\x02").expect("a binary file");
    std::fs::set_permissions(path("script"), std::fs::Permissions::from_mode(0o755))
        .expect("the mode");
    local.diff(&gh, &config).await.expect("the push");
    assert_eq!(local.codes(&gh, &config), [Code::Same]);

    local.advance_master("landed.txt", "landed\n");
    local.run_jj(&["rebase", "-s", &titled("first"), "-o", "main@origin"]);
    assert_eq!(local.codes(&gh, &config), [Code::Rebased]);

    local.run_jj(&["edit", &titled("first")]);
    std::fs::set_permissions(path("script"), std::fs::Permissions::from_mode(0o644))
        .expect("the mode");
    local.run_jj(&["status"]);
    assert_eq!(local.codes(&gh, &config), [Code::Changed]);
}

/// A branch pushed on two versions of the one below keeps both as commits.
/// Only the later is its base: taking the change below back to the earlier one
/// by moving content up is an edit to both.
#[tokio::test]
async fn moving_the_second_round_of_the_change_below_up_changes_both() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");
        local.run_jj(&["edit", &titled("first")]);
        std::fs::write(local.repo.join("extra"), "extra\n").expect("a test file");
        local.run_jj(&["status"]);
        local.run_jj(&["edit", &titled("second")]);
        local
            .amend(&gh, &config, "more below")
            .await
            .expect("the second round");
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Same, Code::Same],
            "{strategy:?}"
        );

        local.run_jj(&[
            "squash",
            "--from",
            &titled("first"),
            "--into",
            &titled("second"),
            "extra",
        ]);
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Changed, Code::Changed],
            "{strategy:?}"
        );
    }
}

/// Folding one change into another leaves the other pull request's branch with a
/// tree and a title from this one's past, which do not make it this one's.
#[tokio::test]
async fn a_folded_change_is_compared_with_no_branch_but_its_own() {
    for (from, into, kept) in [("first", "second", 2), ("second", "first", 1)] {
        let local = Local::new();
        let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");
        local.run_jj(&[
            "squash",
            "--from",
            &titled(from),
            "--into",
            &titled(into),
            "--use-destination-message",
        ]);
        assert_eq!(
            local.states_offline(&config)[&kept].pushed_head,
            Some(local.tip(&gh.head_of(kept)).to_string())
        );

        local.prune(&gh.head_of(kept));
        local.assert_unknown(&config, kept);
    }
}

/// A branch named after the change's title and holding exactly what it holds
/// is still only a guess where nothing is recorded.
#[tokio::test]
async fn a_pull_request_opened_elsewhere_is_unknown_until_its_branch_is_recorded() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    run(
        "git",
        &["symbolic-ref", "-d", "refs/spr/acme/widgets/pull/1"],
        &local.repo,
    );
    local.assert_unknown(&config, 1);

    let head = config.new_github_branch(&gh.head_of(1));
    pull_links::record(&local.jj().git_repo, &config, &[(1, head)]);
    assert_eq!(local.codes(&gh, &config), [Code::Same]);
}

/// The branch below is behind its change, so the one above goes onto it as it
/// is on GitHub, and holds no tree the change ever had.
#[tokio::test]
async fn a_change_pushed_onto_a_branch_that_is_behind_is_still_matched() {
    for strategy in [BaseStrategy::Linear, BaseStrategy::LinearRebase] {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");
        local.run_jj(&["edit", &titled("first")]);
        local.write("first", "amended");
        local.run_jj(&["status"]);
        local.run_jj(&["edit", &titled("second")]);
        local.write("second", "amended");
        local
            .diff_with(&gh, &config, &["-r", "@", "--no-cherry-pick", "-m", "top"])
            .await
            .expect("the push of the top alone");
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Changed, Code::Rebased],
            "{strategy:?}"
        );

        local.write("second", "amended again");
        local.run_jj(&["status"]);
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Changed, Code::Changed],
            "{strategy:?}"
        );
    }
}

/// Somebody else's commit on the branch, or one from another machine, is a
/// difference once it is fetched.
#[tokio::test]
async fn a_commit_pushed_from_elsewhere_is_a_change() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first", "second"]);
    local.diff(&gh, &config).await.expect("the push");

    let clone = local.repo.parent().unwrap().join("clone");
    let (remote, head) = (local.remote.to_str().unwrap(), gh.head_of(2));
    run(
        "git",
        &["clone", "-b", &head, remote, clone.to_str().unwrap()],
        &local.remote,
    );
    std::fs::write(clone.join("theirs"), "theirs\n").expect("a test file");
    for args in [
        &["add", "theirs"][..],
        &[
            "-c",
            "user.name=them",
            "-c",
            "user.email=them@example.com",
            "commit",
            "-m",
            "theirs",
        ],
        &["push", "origin", "HEAD"],
    ] {
        run("git", args, &clone);
    }
    local.run_jj(&["git", "fetch"]);
    assert_eq!(local.codes(&gh, &config), [Code::Same, Code::Changed]);
}

/// A file that cannot be read, as in a partial clone, is a gap in what is known
/// about one pull request and no reason to say nothing about the rest.
#[tokio::test]
async fn an_object_that_is_not_here_leaves_the_other_pull_requests_alone() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.advance_master("shared", "1\n2\n3\n4\n5\n6\n7\n8\n");
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    local.run_jj(&["new", "trunk()", "-m", &describe("second")]);
    let edit = |content: &str| {
        std::fs::write(local.repo.join("shared"), content).expect("a test file");
    };
    edit("1\n2\n3\n4\n5\n6\n7\neight\n");
    local.diff(&gh, &config).await.expect("the second push");
    let pushed = run(
        "git",
        &["rev-parse", &format!("origin/{}:shared", gh.head_of(2))],
        &local.repo,
    );
    local.advance_master("shared", "one\n2\n3\n4\n5\n6\n7\n8\n");
    local.run_jj(&["rebase", "-r", &titled("second"), "-o", "main@origin"]);
    assert_eq!(local.codes(&gh, &config), [Code::Same, Code::Rebased]);

    let object = format!(".git/objects/{}/{}", &pushed[..2], &pushed[2..]);
    std::fs::remove_file(local.repo.join(object)).expect("the pushed file");
    let states = local.states_online(&gh, &config);
    assert_eq!(states[&1].code, Code::Same);
    assert_eq!(states[&2].code, Code::Unknown);
    assert!(states[&2].reason.is_some());
}

/// Whatever is on the recorded branch is what was pushed.
#[tokio::test]
async fn a_recorded_branch_with_unrelated_content_is_a_change() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    local.advance_master("theirs", "theirs\n");
    local.advance_master("more", "more\n");
    let refspec = format!("main~1:refs/heads/{}", gh.head_of(1));
    run("git", &["push", "-f", "origin", &refspec], &local.repo);
    assert_eq!(local.codes(&gh, &config), [Code::Changed]);
}

/// A pull request made by hand has whatever branch its author gave it, and can
/// be the base of one that was not.
#[tokio::test]
async fn a_branch_without_the_prefix_is_compared_like_any_other() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");

        let (old, new) = (gh.head_of(1), "by-hand");
        let refspec = format!("origin/{old}:refs/heads/{new}");
        run("git", &["push", "origin", &refspec], &local.repo);
        run("git", &["push", "origin", "--delete", &old], &local.repo);
        for pull_request in &mut gh.state.borrow_mut().pull_requests {
            for branch in [&mut pull_request.head, &mut pull_request.base] {
                if *branch == old {
                    *branch = new.to_string();
                }
            }
        }
        local.assert_unknown(&config, 1);
        let head = config.new_github_branch(new);
        pull_links::record(&local.jj().git_repo, &config, &[(1, head)]);
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Same, Code::Same],
            "{strategy:?}"
        );

        local.run_jj(&["edit", &titled("first")]);
        local.write("first", "amended");
        local.run_jj(&["status"]);
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Changed, Code::Rebased],
            "{strategy:?}"
        );
    }
}

/// Which of two branches a commit is on cannot be told from the commit.
#[tokio::test]
async fn two_pull_requests_on_one_commit_keep_to_their_own_changes() {
    for strategy in [BaseStrategy::Linear, BaseStrategy::LinearRebase] {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");
        let refspec = format!("origin/{}:refs/heads/{}", gh.head_of(1), gh.head_of(2));
        run("git", &["push", "-f", "origin", &refspec], &local.repo);
        assert_eq!(local.tip(&gh.head_of(1)), local.tip(&gh.head_of(2)));

        assert_eq!(
            local.codes(&gh, &config),
            [Code::Same, Code::Changed],
            "{strategy:?}"
        );
        local.run_jj(&["restore"]);
        assert_eq!(
            local.codes(&gh, &config),
            [Code::Same, Code::Same],
            "{strategy:?}"
        );
    }
}

/// The branch of a pull request that is finished with can come back as that of
/// the next change with its title, holding just what it held.
#[tokio::test]
async fn a_reused_branch_is_not_the_old_pull_requests() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["twin"]);
    local.diff(&gh, &config).await.expect("the push");
    let branch = gh.head_of(1);
    run("git", &["push", "origin", "--delete", &branch], &local.repo);
    local.run_jj(&["git", "fetch"]);

    local.stack(&["twin"]);
    local.diff(&gh, &config).await.expect("the second push");
    assert_eq!(gh.head_of(2), branch);
    assert_eq!(local.recorded(1), None);
    local.assert_unknown(&config, 1);
    assert_eq!(local.states_offline(&config)[&2].code, Code::Same);
}

/// A remote of another name can be another repository.
#[tokio::test]
async fn a_branch_recorded_for_another_remote_is_unknown() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    let config = Config {
        remote_name: "upstream".to_string(),
        ..config
    };
    local.assert_unknown(&config, 1);
}

/// The trailer says which pull request a change is, whatever it was before.
#[tokio::test]
async fn a_change_given_another_trailer_is_compared_with_the_pull_request_it_names() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    local.stack(&["second"]);
    local.diff(&gh, &config).await.expect("the second push");
    let give = |number: u64| {
        let message = run(
            "jj",
            &["log", "-r", "@", "--no-graph", "-T", "description"],
            &local.repo,
        );
        let (rest, _) = message.rsplit_once("/pull/").expect("a trailer");
        local.run_jj(&["describe", "-m", &format!("{rest}/pull/{number}")]);
    };

    // The change that was the first pull request's is out of the way.
    local.run_jj(&["abandon", &titled("first")]);
    give(1);
    assert_eq!(local.codes(&gh, &config), [Code::Changed]);
    assert_eq!(
        local.states_offline(&config)[&1].pushed_head,
        Some(local.tip(&gh.head_of(1)).to_string())
    );

    give(99);
    local.assert_unknown(&config, 99);
}

// ---------------------------------------------------------------------------
// The recorded branches

#[tokio::test]
async fn a_run_records_the_branches_of_its_pull_requests() {
    for strategy in STRATEGIES {
        let local = Local::new();
        let config = local.config(strategy, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);

        local
            .diff_with(
                &gh,
                &config,
                &["--all", "-r", "trunk()..@", "--dry-run", "-m", "try"],
            )
            .await
            .expect("the dry run");
        assert_eq!(local.recorded(1), None);

        local.diff(&gh, &config).await.expect("the push");
        let tracking = |number| Some(format!("refs/remotes/origin/{}", gh.head_of(number)));
        assert_eq!(local.recorded(1), tracking(1), "{strategy:?}");
        assert_eq!(local.recorded(2), tracking(2), "{strategy:?}");

        // One that points elsewhere, and one that is missing, are put right by
        // the next run, but not by a dry one.
        let wrong = tracking(2).unwrap();
        run(
            "git",
            &["symbolic-ref", "refs/spr/acme/widgets/pull/1", &wrong],
            &local.repo,
        );
        run(
            "git",
            &["symbolic-ref", "-d", "refs/spr/acme/widgets/pull/2"],
            &local.repo,
        );
        local.write("second", "amended");
        local
            .diff_with(
                &gh,
                &config,
                &["--all", "-r", "trunk()..@", "--dry-run", "-m", "try"],
            )
            .await
            .expect("the second dry run");
        assert_eq!(local.recorded(1), Some(wrong));
        assert_eq!(local.recorded(2), None);
        local.amend(&gh, &config, "amend").await.expect("the push");
        assert_eq!(local.recorded(1), tracking(1), "{strategy:?}");
        assert_eq!(local.recorded(2), tracking(2), "{strategy:?}");
    }
}

/// A fork's branch only shares its name with the one here.
#[tokio::test]
async fn the_branch_of_a_fork_is_not_recorded() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    run(
        "git",
        &["symbolic-ref", "-d", "refs/spr/acme/widgets/pull/1"],
        &local.repo,
    );

    gh.state.borrow_mut().pull_requests[0].is_cross_repository = true;
    local.write("first", "amended");
    local.amend(&gh, &config, "amend").await.expect("the push");
    assert_eq!(local.recorded(1), None);
}

/// The pull request is what was asked for; the record is not worth its failure.
#[tokio::test]
async fn a_branch_that_cannot_be_recorded_does_not_fail_the_run() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    let in_the_way = ["update-ref", "refs/spr/acme/widgets/pull", "HEAD"];
    run("git", &in_the_way, &local.repo);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    assert_eq!(gh.head_of(1), format!("{BRANCH_PREFIX}first"));
    local.assert_unknown(&config, 1);
}

#[tokio::test]
async fn landing_and_closing_forget_the_branches_they_delete() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    for title in ["landed", "closed", "open"] {
        local.stack(&[title]);
        local.diff(&gh, &config).await.expect("the push");
    }

    let landed = titled("landed");
    local
        .land(&gh, &config, &["-r", &landed])
        .await
        .expect("the land");
    assert_eq!(local.recorded(1), None);
    assert!(local.recorded(2).is_some());

    let closed = titled("closed");
    local
        .close(&gh, &config, &["-r", &closed])
        .await
        .expect("the close");
    assert_eq!(local.recorded(2), None);
    assert!(local.recorded(3).is_some());
}

/// Workspaces and worktrees have refs of their own only for what they have
/// checked out.
#[tokio::test]
async fn a_branch_recorded_from_another_workspace_is_recorded_for_all() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    let head = config.new_github_branch(&gh.head_of(1));
    let outside = local.repo.parent().unwrap();
    let workspace = outside.join("workspace");
    local.run_jj(&["workspace", "add", workspace.to_str().unwrap()]);
    let worktree = outside.join("worktree");
    let add = ["worktree", "add", "--detach", worktree.to_str().unwrap()];
    run("git", &add, &local.repo);

    let from_workspace = Jujutsu::new(workspace).expect("a workspace").git_repo;
    let from_worktree = git2::Repository::open(&worktree).expect("a worktree");
    assert!(from_worktree.is_worktree());
    for repo in [from_workspace, from_worktree] {
        pull_links::remove(&repo, &config, 1);
        assert_eq!(local.recorded(1), None);
        pull_links::record(&repo, &config, &[(1, head.clone())]);
        assert_eq!(local.codes(&gh, &config), [Code::Same]);
        assert!(
            local
                .repo
                .join(".git/refs/spr/acme/widgets/pull/1")
                .is_file()
        );
    }
}

/// jj reads the refs of the repository it shares with git, and must not take
/// these for bookmarks or push them.
#[tokio::test]
async fn jj_does_not_see_the_records() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    local.run_jj(&["git", "import"]);

    let bookmarks = run("jj", &["bookmark", "list", "-a"], &local.repo);
    assert!(!bookmarks.contains("pull/1"), "{bookmarks}");

    // Nor does one that dangles stop anything.
    local.prune(&gh.head_of(1));
    local.run_jj(&["git", "fetch"]);
    local.stack(&["second"]);
    local.diff(&gh, &config).await.expect("the second push");
    assert!(local.recorded(2).is_some());
}

/// The pull request above could not be moved off the branch, so the branch is
/// kept, and so is the record of it.
#[tokio::test]
async fn a_branch_that_is_kept_stays_recorded() {
    for command in ["land", "close"] {
        let local = Local::new();
        let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second"]);
        local.diff(&gh, &config).await.expect("the push");
        let recorded = local.recorded(1);
        assert!(recorded.is_some());

        gh.state.borrow_mut().refuses_retargets = true;
        let first = titled("first");
        match command {
            "land" => local.land(&gh, &config, &["-r", &first]).await,
            _ => local.close(&gh, &config, &["-r", &first]).await,
        }
        .unwrap_or_else(|error| panic!("{command}: {error}"));

        assert_ne!(
            gh.state.borrow().pull_requests[0].state,
            PullRequestState::Open,
            "{command}"
        );
        assert!(local.has_branch(&gh.head_of(1)), "{command}");
        assert_eq!(local.recorded(1), recorded, "{command}");
    }
}

/// Whether the branch is deleted here or was gone from the remote already.
#[tokio::test]
async fn cleaning_up_a_branch_forgets_it() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first", "second", "third"]);
    local.diff(&gh, &config).await.expect("the push");
    let (here, gone, kept) = (gh.head_of(1), gh.head_of(2), gh.head_of(3));
    let elsewhere = ["update-ref", "-d", &format!("refs/heads/{gone}")];
    run("git", &elsewhere, &local.remote);

    delete_branches(&local.jj(), &config, &[&here, &gone])
        .await
        .expect("the cleanup");
    assert!(!local.has_branch(&here));
    assert!(local.has_branch(&kept));
    assert_eq!((local.recorded(1), local.recorded(2)), (None, None));
    assert!(local.recorded(3).is_some());
}

impl FakeGitHub {
    /// Answer GraphQL queries over HTTP with the pull requests as they are now,
    /// and return where. The table's own columns are answered with nothing.
    fn serve(&self) -> String {
        use std::io::{BufRead, BufReader, Read, Write};

        let nodes: Vec<serde_json::Value> = self
            .state
            .borrow()
            .pull_requests
            .iter()
            .map(|pull_request| {
                serde_json::json!({
                    "__typename": "PullRequest",
                    "number": pull_request.number,
                    "title": pull_request.title,
                    "url": self.config.pull_request_url(pull_request.number),
                    "headRefOid": self.tip(&pull_request.head).to_string(),
                    "baseRefOid": self.tip(&pull_request.base).to_string(),
                    "baseRefName": pull_request.base,
                    "headRefName": pull_request.head,
                    "isCrossRepository": pull_request.is_cross_repository,
                    "reviewDecision": null,
                    "stackEntry": null,
                    "reviews": null,
                })
            })
            .collect();
        let found = serde_json::json!({"data": {"search": {
            "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": nodes,
        }}});
        let nothing = serde_json::json!({"data": {"repository": null}});

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let address = listener.local_addr().expect("its address");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("a connection");
                let mut request = BufReader::new(stream.try_clone().expect("the stream"));
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    request.read_line(&mut line).expect("a header");
                    let line = line.trim().to_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.strip_prefix("content-length:") {
                        length = value.trim().parse().expect("a length");
                    }
                }
                let mut body = vec![0; length];
                request.read_exact(&mut body).expect("the query");
                let query: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
                let answer = match query["operationName"].as_str() {
                    Some("SearchQuery") => &found,
                    _ => &nothing,
                }
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .expect("the answer");
            }
        });

        format!("http://{address}/graphql")
    }
}

impl Local {
    /// Run `jj spr list`, with GitHub answering as `gh` is now.
    async fn list(&self, gh: &FakeGitHub, config: &Config, args: &[&str]) -> Result<()> {
        use clap::Parser;

        let mut argv = vec!["list"];
        argv.extend_from_slice(args);
        let github = GraphQl {
            client: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("a client"),
            endpoint: gh.serve(),
        };

        list_from(
            &github,
            ListOptions::try_parse_from(argv).expect("the options should parse"),
            &self.jj(),
            config,
        )
        .await
    }
}

/// `list` is where a repository learns the branches it did not push itself, and
/// drops the ones that are gone, whatever it is asked to print.
#[tokio::test]
async fn listing_records_the_branches_github_names() {
    for format in ["table", "json", "slack"] {
        let local = Local::new();
        let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
        let gh = local.github(&config);
        local.stack(&["first", "second", "third", "fourth"]);
        local.diff(&gh, &config).await.expect("the push");
        let recorded = |number| local.recorded(number);
        let right = [recorded(1), recorded(2)];

        // One is missing, one points elsewhere, one is a fork's, one has no local
        // change, and one is for a branch that is gone.
        let link = |args: &[&str]| run("git", &[&["symbolic-ref"], args].concat(), &local.repo);
        let name = |number: u64| format!("refs/spr/acme/widgets/pull/{number}");
        link(&["-d", &name(1)]);
        link(&[&name(2), right[0].as_ref().unwrap()]);
        link(&["-d", &name(3)]);
        gh.state.borrow_mut().pull_requests[2].is_cross_repository = true;
        link(&["-d", &name(4)]);
        local.run_jj(&["abandon", &titled("fourth")]);
        link(&[&name(99), "refs/remotes/origin/gone"]);

        local
            .list(&gh, &config, &["--format", format])
            .await
            .expect("the listing");
        assert_eq!([recorded(1), recorded(2)], right, "{format}");
        assert_eq!(
            [recorded(3), recorded(4), recorded(99)],
            [None, None, None],
            "{format}"
        );
        assert_eq!(local.states_offline(&config)[&2].code, Code::Same);
        local.assert_unknown(&config, 3);
    }
}

/// The listing is what was asked for, and is given all the same.
#[tokio::test]
async fn a_listing_that_cannot_record_a_branch_still_succeeds() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    pull_links::remove(&local.jj().git_repo, &config, 1);
    let directory = local.repo.join(".git/refs/spr/acme/widgets/pull");
    std::fs::create_dir_all(&directory).expect("the directory");
    std::fs::write(directory.join("1.lock"), "").expect("the lock");

    local
        .list(&gh, &config, &["--format", "json"])
        .await
        .expect("the listing");
    assert_eq!(local.recorded(1), None);
}

/// The pull request that has a reused branch now can be one no local change
/// names, and the old one's record is no less wrong for that.
#[tokio::test]
async fn listing_drops_the_record_of_a_branch_that_is_another_pull_requests() {
    let local = Local::new();
    let config = local.config(BaseStrategy::LinearRebase, StackDisplay::None);
    let gh = local.github(&config);
    local.stack(&["first"]);
    local.diff(&gh, &config).await.expect("the push");
    local.stack(&["second"]);
    local.diff(&gh, &config).await.expect("the second push");
    local.run_jj(&["abandon", &titled("second")]);
    {
        let pull_requests = &mut gh.state.borrow_mut().pull_requests;
        pull_requests[1].head = pull_requests[0].head.clone();
        pull_requests.remove(0);
    }

    local.list(&gh, &config, &[]).await.expect("the listing");
    assert_eq!(local.recorded(1), None);
    local.assert_unknown(&config, 1);
}

/// What `list` prints is for a program to read. Another test is run as a
/// process of its own, to see where its warning goes.
#[test]
fn a_warning_about_a_record_is_not_part_of_the_listing() {
    let out = Command::new(std::env::current_exe().expect("this program"))
        .args([
            "--exact",
            "a_listing_that_cannot_record_a_branch_still_succeeds",
            "--nocapture",
        ])
        .output()
        .expect("the test");
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "{stderr}");
    let warning = "warning: could not record the branch of pull request #1";
    assert!(stderr.contains(warning), "{stderr}");
    assert!(!stdout.contains("warning:"), "{stdout}");
    assert!(
        stdout
            .lines()
            .any(|line| serde_json::from_str::<serde_json::Value>(line)
                .is_ok_and(|listing| listing["pull_requests"][0]["number"] == 1)),
        "{stdout}"
    );
}
