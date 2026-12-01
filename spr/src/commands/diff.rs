/*
 * Copyright (c) Radical HQ Limited
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{HashMap, HashSet};
use std::iter::zip;

use crate::{
    config::BaseStrategy,
    error::{Error, Result, ResultExt, add_error},
    github::{
        GitHub, GitHubBranch, NewPullRequest, PullRequest, PullRequestRequestReviewers,
        PullRequestState, PullRequestUpdate,
    },
    jj::{PreparedCommit, StackChange},
    message::{MessageSection, build_stack_section, validate_commit_message},
    native_stacks::{
        ChainLink, DissolveReason, Reconciliation, StackSession, dissolve_any_stack_holding,
        numbers,
    },
    neighbourhood,
    output::output,
    replay,
    utils::{parse_name_list, remove_all_parens, run_command},
};
use git2::Oid;
use indoc::formatdoc;

mod report;

use report::{Outcome, Report, Row};

#[derive(Debug, clap::Parser)]
pub struct DiffOptions {
    /// Create/update pull requests for commits in range from base to revision
    #[clap(long, short = 'a')]
    all: bool,

    /// Update the pull request title and description on GitHub from the local
    /// commit message
    #[clap(long, short = 'u')]
    update_message: bool,

    /// Submit any new Pull Request as a draft
    #[clap(long)]
    draft: bool,

    /// Message to be used for commits updating existing pull requests (e.g.
    /// 'rebase' or 'review comments')
    #[clap(long, short = 'm')]
    message: Option<String>,

    /// Submit this commit as if it was cherry-picked on master. Do not base it
    /// on any intermediate changes between the master branch and this commit.
    #[clap(long)]
    cherry_pick: bool,

    /// Remove the "Cherry Pick:" marker from the commit description and ignore
    /// it for this invocation. Future `jj spr diff` invocations will behave
    /// as though --cherry-pick was not specified.
    #[clap(long, conflicts_with = "cherry_pick")]
    no_cherry_pick: bool,

    /// Base revision for --all mode (if not specified, uses trunk)
    #[clap(long)]
    base: Option<String>,

    /// Jujutsu revision(s) to operate on. Can be a single revision like '@' or a range like 'main..@' or 'a::c'.
    /// If a range is provided, behaves like --all mode. If not specified, uses '@-'.
    #[clap(short = 'r', long)]
    revision: Option<String>,

    /// Preview what would happen without pushing or creating PRs
    #[clap(long)]
    pub dry_run: bool,
}

/// Resolve the effective cherry-pick state from CLI flags and the "Cherry Pick:"
/// marker on the commit description.
///
/// When `--cherry-pick` is passed the marker is added (if absent); when
/// `--no-cherry-pick` is passed the marker is removed (if present). Returns
/// `(effective_cherry_pick, marker_was_changed)`.
fn resolve_cherry_pick(
    cherry_pick: bool,
    no_cherry_pick: bool,
    message: &mut crate::message::MessageSectionsMap,
) -> (bool, bool) {
    let stored = message
        .get(&MessageSection::CherryPick)
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    if no_cherry_pick {
        if stored {
            message.remove(&MessageSection::CherryPick);
            return (false, true);
        }
        (false, false)
    } else if cherry_pick {
        if !stored {
            message.insert(MessageSection::CherryPick, "true".to_string());
            return (true, true);
        }
        (true, false)
    } else {
        (stored, false)
    }
}

pub async fn diff(
    opts: DiffOptions,
    jj: &crate::jj::Jujutsu,
    gh: &impl crate::github::GitHubApi,
    config: &crate::config::Config,
) -> Result<()> {
    let mut result = Ok(());

    // Determine revision and whether to use range mode
    let (use_range_mode, base_rev, target_rev, is_inclusive) =
        crate::revision_utils::parse_revision_and_range(
            opts.revision.as_deref(),
            opts.all,
            opts.base.as_deref(),
        )?;

    // Get commits to process
    let mut prepared_commits = if use_range_mode {
        // Get range of commits from base to target
        jj.get_prepared_commits_from_to(config, &base_rev, &target_rev, is_inclusive)?
    } else {
        // Just get the single specified revision
        vec![jj.get_prepared_commit_for_revision(config, &target_rev)?]
    };

    if prepared_commits.is_empty() {
        output("👋", "No commits found - nothing to do. Good bye!")?;
        return result;
    }

    // Under a linear `spr.baseStrategy` a pull request is based on the branch of
    // the change below it, which is a fact about the local chain rather than
    // about the revisions this run was handed — so the run takes in its
    // neighbours. See [`crate::neighbourhood`] for what that reaches and why.
    //
    // `--cherry-pick` is the one thing that switches it off, and switches off
    // both halves: a cherry-picked change is deliberately against the master
    // branch rather than against what it sits on, so there is no chain for it to
    // join and nothing above it whose ground this run moves.
    let integrates_with_neighbours =
        config.base_strategy.bases_on_the_change_below() && !opts.cherry_pick;

    if integrates_with_neighbours {
        let above = descendants_to_push(jj, config, &prepared_commits)?;

        if !above.is_empty() {
            output(
                "🧵",
                &format!(
                    "Also pushing {}, stacked on what was asked for: this run may move what \
                     they are based on, and a pull request left behind would show the changes \
                     below it as its own.",
                    numbers(
                        &above
                            .iter()
                            .filter_map(|c| c.pull_request_number)
                            .collect::<Vec<_>>()
                    ),
                ),
            )?;
            prepared_commits.extend(above);
        }
    }

    let (first_commit, top_commit) = (
        prepared_commits.first().expect("a first commit"),
        prepared_commits.last().expect("a last commit"),
    );

    // The commit on the master branch that the local chain is based on, which is
    // what a change sitting on it has its pull request against and what a
    // `--cherry-pick` is cherry-picked onto.
    //
    // Always the merge base, never the bottom of the range. A run bounded
    // part-way up a stack — `jj spr diff -r 'B..D'`, or `--all --base B` — used
    // to take B for the master branch, so the change above B came out "directly
    // based on master" and its pull request was retargeted at the master branch,
    // taking it out of the stack it was in and putting everything below it into
    // its diff. Which revisions a run pushes and what those changes are based on
    // are different questions, and only the local chain answers the second.
    let master_base_oid = jj.get_master_base_for_commit(config, first_commit.oid)?;

    // Where the stack for the PR bodies starts. It runs back to the master branch
    // whatever revisions this run was asked to push, so that a PR is described
    // the same way however it was addressed. This is deliberately not
    // `master_base_oid`, which follows the range: a run bounded part-way up the
    // stack would then leave the PRs below the bound out of the section, even
    // though the pushed PRs are based on them and so genuinely are stacked on
    // them. Being on master, this commit is never rewritten, so an id for it
    // keeps.
    let stack_base_oid = jj.get_master_base_for_commit(config, top_commit.oid)?;

    // Identify the top of the stack now, while these commits still exist:
    // rewriting the messages below replaces them, so a commit id captured here
    // would be stale by the time the sections are worked out. A change id
    // survives that.
    let stack_top_change_id = jj.get_change_id_for_commit(top_commit.oid)?;
    let bottom_parent_oid = first_commit.parent_oid;

    // The chain of pull requests the run sits on but does not push. `below` is
    // the change immediately under the run offered to its bottom as a base, in
    // exactly the form a change this run pushed would be offered in, and
    // `below_links` is that chain as the stack registration sees it — without
    // which a change pushed on its own would be a chain of one and would start
    // an island instead of joining the stack it sits on.
    let below_commits = if integrates_with_neighbours {
        commits_below_the_run(jj, config, bottom_parent_oid, master_base_oid)?
    } else {
        Vec::new()
    };

    // Every pull request the run starts from — the chain below it and its own —
    // is read in one request before anything is pushed, rather than one at a
    // time as each change comes up. A run that pushed the change below while
    // the lookup for the change above it was still in flight could read that
    // pull request's base as the branch it had just moved, and so measure the
    // change against its own effects. Under `spr.baseStrategy = linear-rebase`
    // that is not a stale number but a wrong one: the base is what says where
    // the change's own commits start, and a branch below that was rewritten
    // shares no commit with the one the base names.
    let below_numbers: Vec<u64> = below_commits
        .iter()
        .map(|commit| {
            commit
                .pull_request_number
                .expect("`ancestors_below` only returns changes with a pull request")
        })
        .collect();
    let run_numbers: Vec<u64> = prepared_commits
        .iter()
        .filter_map(|commit| commit.pull_request_number)
        .collect();
    let mut read = gh
        .get_pull_requests(&[&below_numbers[..], &run_numbers[..]].concat())
        .await?
        .into_iter();
    let below_pull_requests: Vec<PullRequest> = read.by_ref().take(below_numbers.len()).collect();
    let pull_requests: Vec<Option<PullRequest>> = prepared_commits
        .iter()
        .map(|commit| commit.pull_request_number.and_then(|_| read.next()))
        .collect();

    let (below_links, below) = below_the_run(jj, &below_commits, below_pull_requests)?;

    // A change this run would open a pull request for has no number yet, and a
    // dry run opens nothing, so there is no number to give it. The stack it
    // ends up in is therefore one we cannot name, and a section worked out
    // without it would be wrong rather than merely incomplete — a change whose
    // neighbour is new would look like it was leaving the stack. So the
    // sections are only reported for a run that opens nothing.
    let would_create_pull_requests = prepared_commits
        .iter()
        .any(|commit| commit.pull_request_number.is_none());

    // Otherwise a dry run pushes nothing, so no pull request numbers appear
    // while it runs and the stack's shape is already settled. Working the
    // sections out before the loop rather than after it — the order a real run
    // has to use — lets each change weigh its own section before reporting
    // whether it is up to date. `--cherry-pick` writes no sections at all; see
    // below.
    let plan_sections = opts.dry_run && !opts.cherry_pick && !would_create_pull_requests;
    let stack_changes: HashMap<u64, StackChange> = if plan_sections {
        plan_stack_sections(jj, gh, config, stack_base_oid, &stack_top_change_id)
            .await?
            .into_iter()
            .map(|(number, _, change)| (number, change))
            .collect()
    } else {
        HashMap::new()
    };

    // Registering the run's pull requests as a stack GitHub draws itself is a
    // step around the loop rather than a way of running it: `None` is the whole
    // of "GitHub is not drawing the stack", so nothing below asks what mode this
    // is.
    let mut stacks = config
        .stack_display
        .draws_the_stack()
        .then(StackSession::new);

    // Which stack each of these pull requests is in, asked about all of them at
    // once: both the dissolving before a base moves and the registration at the
    // end would otherwise ask one pull request at a time.
    if let Some(session) = stacks.as_mut() {
        session
            .look_up(gh, &[&below_numbers[..], &run_numbers[..]].concat())
            .await?;
    }

    // A stack GitHub draws is a stack GitHub offers to merge, and under one of
    // the base strategies that offer destroys the pull requests above the one
    // merged. Said once for the run, before anything is registered.
    if let Some(warning) = config.stack_shape_warning() {
        output("⚠️", warning)?;
    }

    // The reviewers named by every change that is getting a pull request,
    // looked up together rather than change by change and name by name.
    let known_reviewers = look_up_reviewers(
        config,
        prepared_commits
            .iter()
            .filter(|commit| commit.pull_request_number.is_none())
            .filter_map(|commit| commit.message.get(&MessageSection::Reviewers))
            .flat_map(|reviewers| parse_name_list(reviewers)),
    )
    .await;

    let mut message_on_prompt = "".to_string();

    // The changes are planned bottom-up, so the change below the one being
    // planned has already been planned and can be offered to it as a base. See
    // [`linear_base`] for when that offer is taken up. Nothing is pushed until
    // every change is planned: the commits each would push are built locally,
    // and the change above builds on those.
    //
    // The run starts holding the change under its own bottom, where there is one
    // with a pull request whose branch still carries it: that change is below
    // this one in just the same sense, and the only difference is that this run
    // is not the thing that pushed it.
    let mut change_below: Option<PushedChange> = below;

    // The names of the branches this run is about to create. Pushing one used
    // to put it among the local refs before the next change chose a name, and
    // with the push deferred to the end of the run that has to be remembered
    // here, or two changes with one title would choose the same branch.
    let mut claimed_branches: HashSet<String> = HashSet::new();

    let mut plans: Vec<Planned> = Vec::with_capacity(prepared_commits.len());

    report::phase(
        "🧮",
        &format!(
            "Planning {} change{}",
            prepared_commits.len(),
            if prepared_commits.len() == 1 { "" } else { "s" }
        ),
    )?;

    for (prepared_commit, pull_request) in zip(prepared_commits.iter_mut(), pull_requests) {
        if result.is_err() {
            break;
        }

        // Planning is in a separate function. This makes it easier to run the
        // code to update the local commit message with all the changes that
        // planning makes at the end, even if it encounters an error or exits
        // early.
        let planned = plan_change(
            &opts,
            &mut message_on_prompt,
            jj,
            gh,
            config,
            prepared_commit,
            master_base_oid,
            pull_request,
            change_below.as_ref(),
            &stack_changes,
            &known_reviewers,
            &mut claimed_branches,
        )
        .await;

        match planned {
            Ok(planned) => {
                change_below = Some(planned.pushed.clone());
                plans.push(planned);
            }
            Err(error) => result = Err(error),
        }
    }

    // What planning had to say about each change comes first in the report,
    // ahead of what pushing and GitHub add to it.
    let mut report = Report::default();
    for (icon, text) in plans
        .iter_mut()
        .flat_map(|plan| std::mem::take(&mut plan.notes))
    {
        report.note(icon, text);
    }

    // A run that could not plan every change pushes nothing, so that a failure
    // part-way up a stack leaves GitHub as it found it — and has nothing to
    // report beyond the error that stopped it.
    let report_the_run = result.is_ok();

    if result.is_ok() && !opts.dry_run {
        add_error(
            &mut result,
            apply(
                jj,
                gh,
                config,
                prepared_commits.as_mut_slice(),
                &mut plans,
                stacks.as_mut(),
                &mut report,
            )
            .await,
        );
    }

    // The ordered pull requests of the run, which the registration needs and
    // which no revset can answer: whether one change's pull request is chained
    // to the one below is decided while planning, from trees and from what
    // GitHub already has, and the numbers of the pull requests this run opened
    // are only known once [`apply`] has opened them. Bottom-up, on top of the
    // chain the run already sits on.
    let mut links: Vec<ChainLink> = below_links;
    links.extend(plans.iter().map(|plan| plan.pushed.link()));

    let change_ids: Vec<Option<String>> = {
        let oids: Vec<Oid> = plans.iter().map(|plan| plan.pushed.local_oid).collect();
        let found = jj.get_short_change_ids(&oids).unwrap_or_default();
        oids.iter().map(|oid| found.get(oid).cloned()).collect()
    };

    // This updates the commit message in the local Jujutsu repository (if it was
    // changed by the implementation)
    if !opts.dry_run {
        add_error(
            &mut result,
            jj.rewrite_commit_messages(prepared_commits.as_mut_slice()),
        );
    }

    // A dry run opens no pull request, so a change that would get one has no
    // number, and a chain cannot be carried through a change it cannot name.
    // The chains such a run works out are therefore not the ones it would
    // register, and reporting them would be worse than reporting nothing: a
    // stack that would be appended to reads as unchanged, and a pull request
    // that would be registered again reads as one about to be left behind. So
    // the registration is only reported for a run that opens nothing.
    let plan_registration = !opts.dry_run || !would_create_pull_requests;

    // Now that every pull request the run pushed exists and is pointing where
    // it will end up, GitHub can be told that they are a stack.
    let mut registrations: Vec<Reconciliation> = Vec::new();
    if let Some(session) = stacks.as_mut()
        && result.is_ok()
        && plan_registration
        && let Some(outcomes) = add_error(
            &mut result,
            session.register(gh, &links, !opts.dry_run).await,
        )
    {
        registrations = outcomes;
    }

    // Asked however the run went, and after the registration either way: a run
    // that failed before it could register is exactly the one that may have
    // taken a stack apart and left it that way.
    if let Some(orphaned) = stacks
        .as_ref()
        .and_then(StackSession::orphaned_pull_requests)
    {
        registrations.push(orphaned);
    }

    // What the registration would do cannot be worked out without asking
    // GitHub — the run's own pull requests say nothing about what stack
    // already holds them — so `register` above made that call even for a dry
    // run, and a dry run reports every chain, including the ones that turn out
    // not to be stacks.
    for outcome in registrations
        .iter()
        .filter(|outcome| opts.dry_run || outcome.is_notable())
    {
        report.note("🧱", format!("GitHub stack: {}", outcome.describe()));
    }

    // Now that every commit this run touched has a PR, the stack's shape is
    // known and each PR can be told about it. This has to be a second pass:
    // until the run has opened them, the PRs for commits further up the stack
    // may not exist yet.
    //
    // Under `--cherry-pick` a PR keeps an existing base branch but is otherwise
    // based straight on master, so the run's PRs may or may not be stacked on
    // each other. There is no one stack shape to describe, so describe none.
    let mut sections_written = Vec::new();
    if !opts.dry_run && result.is_ok() && !opts.cherry_pick {
        sections_written = add_error(
            &mut result,
            update_stack_sections(jj, gh, config, stack_base_oid, &stack_top_change_id).await,
        )
        .unwrap_or_default();
    }

    // Change ids rather than the commit ids the run started from: rewriting
    // the messages above has replaced those commits, and a change id is what
    // `jj` takes anyway. Asked for before the rewrite, while the commits exist;
    // a lookup that fails leaves the commit id.
    report.rows = plans.iter().map(|plan| plan.row.clone()).collect();
    for (row, change_id) in report.rows.iter_mut().zip(&change_ids) {
        if let Some(change_id) = change_id {
            row.change = change_id.clone();
        }
    }
    for number in sections_written {
        match report.row_for(number) {
            Some(row) if row.outcome == Outcome::UpToDate => row.outcome = Outcome::SectionUpdated,
            Some(_) => (),
            // A pull request further along the local stack than this run went.
            None => report.note("📝", format!("#{number}'s stack section updated")),
        }
    }

    if opts.dry_run {
        // An absent registration line must not read as "there is no GitHub
        // stack to register".
        if !plan_registration && config.stack_display.draws_the_stack() {
            report.note(
                "ℹ️",
                "The GitHub stack is not shown: this run would open pull requests, and a \
                 stack cannot be worked out until they have numbers.",
            );
        }

        // The same for the sections: their absence must not read as "the
        // sections are all up to date".
        if !plan_sections && !opts.cherry_pick && config.stack_display.writes_a_section() {
            report.note(
                "ℹ️",
                "Stack sections are not shown: this run would open pull requests, and the \
                 stack cannot be described until they have numbers.",
            );
        }
    }

    if report_the_run {
        if opts.dry_run {
            output("📋", "Dry run: nothing was pushed or changed on GitHub")?;
        }
        add_error(&mut result, report.print());
    }

    result
}

/// A new branch, named by `name` from the refs that exist and the branches this
/// run has already claimed, and claimed in turn.
fn claim_branch(
    jj: &crate::jj::Jujutsu,
    config: &crate::config::Config,
    claimed: &mut HashSet<String>,
    name: impl FnOnce(&HashSet<String>) -> String,
) -> Result<GitHubBranch> {
    let mut taken = jj.get_all_ref_names()?;
    taken.extend(claimed.iter().cloned());

    let branch = config.new_github_branch(&name(&taken));
    claimed.insert(branch.local().to_string());

    Ok(branch)
}

/// A name in a change's Reviewers section that GitHub knows.
#[derive(Debug, Clone)]
enum KnownReviewer {
    Team { slug: String },
    User { login: String, name: Option<String> },
}

/// Look up every one of `names` on GitHub at once, answering with the ones it
/// knows. A name with a leading `#` is a team of the repository's owner.
///
/// A name that is not found is simply missing from the answer, and so is one
/// whose lookup failed for any other reason: the change naming it is refused
/// when it comes up, as it was when each name was looked up there.
async fn look_up_reviewers(
    config: &crate::config::Config,
    names: impl Iterator<Item = String>,
) -> HashMap<String, KnownReviewer> {
    let names: std::collections::BTreeSet<String> = names.collect();

    futures::future::join_all(names.into_iter().map(|name| async move {
        let known = match name.strip_prefix('#') {
            Some(slug) => GitHub::get_github_team((&config.owner).into(), slug.into())
                .await
                .ok()
                .map(|team| KnownReviewer::Team {
                    slug: team.slug.to_string(),
                }),
            None => GitHub::get_github_user(name.clone())
                .await
                .ok()
                .map(|user| KnownReviewer::User {
                    login: user.login,
                    name: user.name,
                }),
        };

        known.map(|known| (name, known))
    }))
    .await
    .into_iter()
    .flatten()
    .collect()
}

/// A change this run has already dealt with, offered to the change stacked on
/// top of it as the base its pull request could have.
///
/// Only [`plan_change`] makes one, and only for a change that has a pull request
/// or is about to get one, so "the change below has no pull request" — one of
/// the conditions that sends a change back to a base branch of its own — needs
/// no field: it is the absence of a `PushedChange`.
#[derive(Clone, Debug)]
struct PushedChange {
    /// The local commit that was pushed. The change above this one is the one
    /// whose parent this is.
    local_oid: Oid,
    /// The commit `branch` now points at, which is what a change based on this
    /// one has to merge to contain it.
    head_oid: Oid,
    /// The pull request's head branch.
    branch: GitHubBranch,
    /// Whether the pushed commit carries this change cherry-picked onto
    /// master rather than the change's own tree, which makes it the wrong base
    /// for the change above: the diff would then leave out everything between
    /// master and this change.
    pushed_as_cherry_pick: bool,
    /// Whether `branch` carries the change as GitHub has the chain below it
    /// rather than as it is locally: somewhere below, a pull request's branch
    /// had fallen behind its change, and this run built on that branch rather
    /// than move anything off it. The change above has to be built the same
    /// way, or its diff would carry what the branches below are missing.
    behind: bool,
    /// The change's pull request, once it has one.
    ///
    /// A pull request this run is opening has no number until GitHub answers
    /// with one, and a dry run never opens one, so this is `None` for a change
    /// whose pull request does not exist yet.
    pull_request_number: Option<u64>,
    /// The pull request this change's own is based on, where the base ref of
    /// this one is the head ref of that one. See [`chain_link`].
    based_on: Option<u64>,
    /// Whether this change's pull request is based on the head branch of the
    /// change below, which is `based_on` before the change below has a number.
    /// See [`is_chained`].
    chained: bool,
    /// Whether the run moves this change's pull request onto a different base
    /// branch, which no stack holding it can survive.
    retargeted: bool,
}

impl PushedChange {
    /// How the change looks to the stack registration.
    fn link(&self) -> ChainLink {
        ChainLink {
            pull_request: self.pull_request_number,
            based_on: self.based_on,
            retargeted: self.retargeted,
        }
    }
}

/// What planning one change leaves for [`apply`] to do.
struct Planned {
    /// What the change above is offered as a base, and what the stack
    /// registration is told about this change.
    pushed: PushedChange,
    /// What this change adds to the run's one push.
    push: Push,
    /// What this change asks of GitHub once everything is pushed.
    work: Work,
    /// The change's line in the report, saying what the run means to do with
    /// it; [`apply`] corrects it where GitHub refused.
    row: Row,
    /// Anything else worth reporting about the change.
    notes: Vec<(&'static str, String)>,
}

/// A change's share of the run's one `git push --atomic`.
#[derive(Default)]
struct Push {
    /// `--force-with-lease` arguments, one for each branch the change rewrites.
    leases: Vec<String>,
    refspecs: Vec<String>,
}

/// What a change asks of GitHub once the run's push has gone through.
enum Work {
    Nothing,
    /// A pull request with nothing to push whose title and body are rewritten,
    /// as `--update-message` asks.
    UpdateMessage {
        number: u64,
        updates: PullRequestUpdate,
    },
    /// A pull request whose branch the push moved.
    Update(Box<Update>),
    /// A pull request to open, on the branch the push created.
    Create {
        base: String,
        head: String,
        draft: bool,
        requested_reviewers: PullRequestRequestReviewers,
    },
}

/// What has to happen to an existing pull request after its branch is pushed.
struct Update {
    pull_request: PullRequest,
    /// Whether its base moves, which no stack holding it survives.
    retargeted: bool,
    /// The base it ends the run with; `None` is the master branch.
    base_branch: Option<GitHubBranch>,
    /// The base it is moving off, where it had one of its own.
    old_base: Option<GitHubBranch>,
    updates: PullRequestUpdate,
    /// The branch a repair put back so the pull request could be reopened.
    scaffold: Option<crate::reopen::Scaffold>,
}

/// Carry out what planning the run's changes left to do, in a fixed number of
/// rounds however many changes there are: one push for every branch, then the
/// dissolving of any GitHub stack in the way of a base that moves, then every
/// pull request's update and every new pull request at once, then the
/// reviewers of the new ones.
///
/// The push is atomic, so a run that fails there leaves every branch where it
/// was. Past the push, a failure on one pull request does not stop the others;
/// every failure is reported.
///
/// The order is GitHub's to set, not jj-spr's. A pull request's head branch,
/// and any base branch built for it, have to be on the remote in the state its
/// base assumes before GitHub is asked to diff it against that base — so the
/// push comes first. A stack refuses any base change while it holds the pull
/// request (`GitHubRule::StackLocksBaseRefs`), so the dissolving comes before
/// the retargeting; and it comes after the push, so that a push that fails
/// leaves the stack standing.
async fn apply(
    jj: &crate::jj::Jujutsu,
    gh: &impl crate::github::GitHubApi,
    config: &crate::config::Config,
    prepared_commits: &mut [PreparedCommit],
    plans: &mut [Planned],
    mut stacks: Option<&mut StackSession>,
    report: &mut Report,
) -> Result<()> {
    let leases: Vec<&String> = plans.iter().flat_map(|plan| &plan.push.leases).collect();
    let refspecs: Vec<&String> = plans.iter().flat_map(|plan| &plan.push.refspecs).collect();

    if !refspecs.is_empty() {
        report::phase(
            "⬆️",
            &format!(
                "Pushing {} branch{}",
                refspecs.len(),
                if refspecs.len() == 1 { "" } else { "es" }
            ),
        )?;

        let mut cmd = jj.git_command();
        cmd.arg("push")
            .arg("--atomic")
            .arg("--no-verify")
            .args(leases)
            .arg("--")
            .arg(&config.remote_name)
            .args(refspecs);

        if let Err(error) = run_command(&mut cmd).await {
            for plan in plans.iter_mut() {
                if !plan.push.refspecs.is_empty() || !matches!(plan.work, Work::Nothing) {
                    plan.row.outcome = Outcome::NotPushed;
                }
            }

            return Err(error).reword("git push failed".to_string());
        }
    }

    let mut updates: Vec<(usize, Update)> = Vec::new();
    let mut message_updates: Vec<(usize, u64, PullRequestUpdate)> = Vec::new();
    // By position in the run, bottom first, which is the order they are opened
    // in and so the order they are numbered in.
    let mut creates: Vec<(usize, Work)> = Vec::new();
    for (position, plan) in plans.iter_mut().enumerate() {
        match std::mem::replace(&mut plan.work, Work::Nothing) {
            Work::Nothing => (),
            Work::UpdateMessage { number, updates } => {
                message_updates.push((position, number, updates))
            }
            Work::Update(update) => updates.push((position, *update)),
            create @ Work::Create { .. } => creates.push((position, create)),
        }
    }

    // GitHub refuses to change the base of a pull request that is in a stack,
    // so any stack holding one this run retargets has to go first. Every path
    // in [`apply_update`] that sends a base does so only when `retargeted`, so
    // asking here rather than at each of them is what stops the condition
    // drifting from the calls it has to precede.
    for (_, update) in updates.iter().filter(|(_, update)| update.retargeted) {
        dissolve_any_stack_holding(
            stacks.as_deref_mut(),
            gh,
            update.pull_request.number,
            DissolveReason::ToMoveABase,
        )
        .await?;
    }

    let mut result = Ok(());

    let to_update = updates.len() + message_updates.len();
    if to_update + creates.len() > 0 {
        report::phase(
            "🐙",
            &format!(
                "Updating GitHub: {to_update} to update, {} to open",
                creates.len()
            ),
        )?;
    }

    let updated = futures::future::join_all(
        updates
            .into_iter()
            .map(|(position, update)| {
                futures::future::Either::Left(async move {
                    (position, apply_update(gh, config, update).await)
                })
            })
            .chain(
                message_updates
                    .into_iter()
                    .map(|(position, number, updates)| {
                        futures::future::Either::Right(async move {
                            let outcome = gh.update_pull_request(number, updates).await;
                            (position, outcome.map(|()| Vec::new()))
                        })
                    }),
            ),
    );

    let new: Vec<NewPullRequest> = creates
        .iter()
        .filter_map(|(position, create)| match create {
            Work::Create {
                base, head, draft, ..
            } => Some(NewPullRequest {
                message: &prepared_commits[*position].message,
                base_ref_name: base.clone(),
                head_ref_name: head.clone(),
                draft: *draft,
            }),
            _ => None,
        })
        .collect();

    let (updated, created) = futures::join!(updated, gh.create_pull_requests(&new));
    drop(new);

    for (position, outcome) in updated {
        match add_error(&mut result, outcome) {
            Some(notes) => {
                for (icon, text) in notes {
                    report.note(icon, text);
                }
            }
            None => plans[position].row.outcome = Outcome::Failed,
        }
    }

    let head_of = |create: &Work| match create {
        Work::Create { head, .. } => Some(head.clone()),
        _ => None,
    };

    // `None` for a create that failed with the request as a whole, whose error
    // is `failed_whole`.
    let mut failed_whole = None;
    let mut created: Vec<std::result::Result<u64, Option<Error>>> = match created {
        Ok(created) => created.into_iter().map(|c| c.map_err(Some)).collect(),
        Err(error) => {
            failed_whole = Some(error);
            creates.iter().map(|_| Err(None)).collect()
        }
    };

    // A request GitHub failed is no proof that it opened nothing: a mutation
    // that runs past GitHub's timeout keeps the pull requests it had opened
    // and answers with an error all the same. Each branch here was claimed by
    // this run, so an open pull request from it is the one this run asked for,
    // and recording it is what keeps the next run from opening it again.
    let unanswered: Vec<String> = creates
        .iter()
        .zip(&created)
        .filter(|(_, created)| created.is_err())
        .filter_map(|((_, create), _)| head_of(create))
        .collect();
    if !unanswered.is_empty() {
        match gh.get_open_pull_requests_by_head(&unanswered).await {
            Ok(found) => {
                for ((_, create), created) in creates.iter().zip(created.iter_mut()) {
                    if created.is_ok() {
                        continue;
                    }
                    if let Some(&number) = head_of(create).and_then(|head| found.get(&head)) {
                        report.note(
                            "⚠️",
                            format!(
                                "#{number} is open although GitHub answered the request opening it with an error"
                            ),
                        );
                        *created = Ok(number);
                    }
                }
            }
            Err(error) => report.note(
                "⚠️",
                format!(
                    "Could not check whether GitHub opened the pull requests it reported failing, \
                     so a pull request may be open that no change records: {}",
                    error.messages().join("; ")
                ),
            ),
        }
    }

    if let Some(error) = failed_whole
        && created.iter().any(|created| created.is_err())
    {
        add_error(&mut result, Err::<(), _>(error));
    }

    let mut reviewers_to_request = Vec::new();
    {
        // A batch of creates that failed together answers each with the same
        // error, which is worth saying once.
        let mut said = HashSet::new();
        for ((position, create), created) in creates.into_iter().zip(created) {
            let number = match created {
                Ok(number) => number,
                Err(error) => {
                    if let Some(error) = error
                        && said.insert(error.messages().clone())
                    {
                        add_error(&mut result, Err::<(), _>(error));
                    }
                    plans[position].row.outcome = Outcome::Failed;
                    continue;
                }
            };
            let pull_request_url = config.pull_request_url(number);

            plans[position].row.pull_request = Some(number);
            report.link(pull_request_url.clone());

            let commit = &mut prepared_commits[position];
            commit
                .message
                .insert(MessageSection::PullRequest, pull_request_url);
            commit.message_changed = true;
            plans[position].pushed.pull_request_number = Some(number);

            // Nothing to ask for is no reason for a request.
            if let Work::Create {
                requested_reviewers,
                ..
            } = create
                && (!requested_reviewers.reviewers.is_empty()
                    || !requested_reviewers.team_reviewers.is_empty())
            {
                reviewers_to_request.push((number, requested_reviewers));
            }
        }
    }

    // A change whose pull request is based on one this run has just opened is
    // chained to it, which could not be said until it had a number.
    for position in 1..plans.len() {
        if plans[position].pushed.chained && plans[position].pushed.based_on.is_none() {
            plans[position].pushed.based_on = plans[position - 1].pushed.pull_request_number;
        }
    }

    let requested = futures::future::join_all(
        reviewers_to_request
            .into_iter()
            .map(|(number, reviewers)| async move {
                (number, gh.request_reviewers(number, reviewers).await)
            }),
    )
    .await;
    for (number, outcome) in requested {
        if let Err(error) = outcome {
            report.note(
                "⚠️",
                format!(
                    "Requesting reviewers for #{number} failed: {}",
                    error.messages().join("; ")
                ),
            );
        }
    }

    result
}

/// Bring one existing pull request into line with its pushed branch: move its
/// base where that changed, taking away a base branch of ours it moves off, and
/// send whatever else changed.
async fn apply_update(
    gh: &impl crate::github::GitHubApi,
    config: &crate::config::Config,
    update: Update,
) -> Result<Vec<(&'static str, String)>> {
    let mut notes = Vec::new();
    let Update {
        pull_request,
        retargeted: _,
        base_branch,
        old_base,
        updates: mut pull_request_updates,
        scaffold,
    } = update;

    // The branch the pull request ends this run based on, named before
    // the branches below take `base_branch` apart, because what becomes
    // of a repair's scaffold is settled after them and by this.
    let final_base = base_branch
        .as_ref()
        .unwrap_or(&config.master_ref)
        .branch_name()
        .to_string();

    if let Some(base_branch) = base_branch {
        // We are using a base branch.

        // A base branch of ours that the Pull Request is moving off —
        // which is what a stack migrating to `spr.baseStrategy =
        // linear` does — is nobody's once it has moved, so it goes.
        // Retargeting and deleting have to happen in that order and the
        // retarget has to be confirmed first, which is why this does not
        // go through `pull_request_updates` with everything else.
        let obsolete_base = old_base.as_ref().filter(|old| {
            old.branch_name() != base_branch.branch_name()
                && config.is_synthetic_base_branch(old.branch_name())
        });

        if let Some(obsolete_base) = obsolete_base {
            let deleted = gh
                .retarget_pull_request(pull_request.number, &base_branch, obsolete_base)
                .await?;

            notes.push((
                "🎯",
                format!(
                    "#{} retargeted to {}{}",
                    pull_request.number,
                    base_branch.branch_name(),
                    deleted_note(deleted, obsolete_base)
                ),
            ));
        } else if pull_request.base.branch_name() != base_branch.branch_name() {
            // If the Pull Request's base is not set to the base branch
            // yet, change that now.
            pull_request_updates.base = Some(base_branch.branch_name().to_string());
        }
    } else {
        // The Pull Request is against the master branch (or we are
        // retargeting it to master), so there was no base branch of
        // ours in the run's push. There may still be one it is moving
        // off: retarget it to master and, where that branch was ours,
        // take it away — in that order, because a base branch deleted
        // while the pull request still points at it closes the pull
        // request.
        if let Some(ref old_base) = old_base {
            let deleted = gh
                .retarget_to_master_branch(pull_request.number, old_base)
                .await?;

            notes.push((
                "🎯",
                format!(
                    "#{} retargeted to {}{}",
                    pull_request.number,
                    config.master_ref.branch_name(),
                    deleted_note(deleted, old_base)
                ),
            ));
        }
    }

    if !pull_request_updates.is_empty() {
        gh.update_pull_request(pull_request.number, pull_request_updates)
            .await?;
    }

    // The branch a repair put back is the repair's to take away, and now
    // is when it may go: the retargeting above is done and GitHub has
    // confirmed it, so nothing points at the branch any more and taking
    // it away closes nothing. A branch this run went on to make the
    // pull request's real base is not a scaffold any more and stays.
    //
    // A run that fails between the repair and here leaves the branch
    // behind, and deliberately so — it is the base of an open pull
    // request by then, and taking it away would close the pull request
    // this run has just put back. It is left for the next run to
    // retarget off and delete, or for `jj spr cleanup` to sweep once
    // nothing is based on it.
    if let Some(scaffold) = scaffold {
        if scaffold.branch().branch_name() == final_base {
            // Kept, and deliberately not reported: the branch is where
            // the pull request lives now, so there is nothing left of
            // the repair to say.
        } else {
            let name = scaffold.branch().branch_name().to_string();

            if scaffold.take_away(gh).await? {
                notes.push(("🗑️", format!("Deleted {name}")));
            }
        }
    }

    Ok(notes)
}

/// ", deleting <branch>" where a retarget took its old base branch away.
fn deleted_note(deleted: bool, old_base: &GitHubBranch) -> String {
    if deleted {
        format!(", deleting {}", old_base.branch_name())
    } else {
        String::new()
    }
}

/// The changes stacked on top of the run that it should push as well.
///
/// The revset asks jj for every local descendant of the top of the run;
/// [`neighbourhood::descendants_to_push`] decides how far up of that the run
/// actually reaches, and says why.
///
/// A commit id rather than a change id, unlike the stack sections further down:
/// this runs before anything has been pushed or any message rewritten, so the
/// commit is still there to be named.
fn descendants_to_push(
    jj: &crate::jj::Jujutsu,
    config: &crate::config::Config,
    run: &[PreparedCommit],
) -> Result<Vec<PreparedCommit>> {
    let top = run.last().expect("a run of at least one change").oid;
    let descendants =
        jj.get_prepared_commits_for_revset(config, &format!("(({top})::) ~ ({top})"))?;

    Ok(neighbourhood::descendants_to_push(top, descendants))
}

/// The changes under the run's bottom whose pull requests [`below_the_run`]
/// works the chain below out of. `parent_oid` is the local parent of the run's
/// bottom change.
fn commits_below_the_run(
    jj: &crate::jj::Jujutsu,
    config: &crate::config::Config,
    parent_oid: Oid,
    master_base_oid: Oid,
) -> Result<Vec<crate::jj::PreparedCommit>> {
    if parent_oid == master_base_oid {
        // The run starts on the master branch, so there is nothing under it.
        return Ok(Vec::new());
    }

    let ancestors = jj
        .get_prepared_commits_for_revset(config, &format!("({master_base_oid})..({parent_oid})"))?;

    Ok(neighbourhood::ancestors_below(parent_oid, ancestors))
}

/// The chain of pull requests the run sits on, as `(the chain for the stack
/// registration, the change to offer the run's bottom as a base)`.
///
/// Nothing here is pushed. `below` is what [`commits_below_the_run`] found, and
/// `pull_requests` their pull requests, which are read together with the run's
/// own; what comes back describes the pull requests underneath the run that it
/// builds on but leaves alone.
///
/// The base is offered only where the pull request below could really serve as
/// one, which is one question beyond "is there a pull request there":
///
/// - **it has to be open.** A closed pull request's branch is not something to
///   base on and not something GitHub will hold in a new stack.
/// - **its branch has to carry the change as it is now, or the run has to build
///   on the branch rather than the change.** For a change this run pushed that
///   is guaranteed by the push; for one below the run it is not, and a branch
///   that has fallen behind its change — the change was amended, or the chain
///   rebased onto a newer master branch — would put that change's unpushed work
///   into the diff of everything above it. Moving the run off that branch would
///   keep the diffs clean, but a retarget takes apart any GitHub stack holding
///   the pull request, and a run that was asked to push the changes above has no
///   business reshaping the stack under them. So the base is offered marked
///   [`PushedChange::behind`], and the run builds on the branch as GitHub has it
///   instead of on the change as it is locally.
///
/// Where the base is not offered the chain is dropped with it, rather than being
/// returned on its own: the run's bottom then keeps or gets a base branch of its
/// own, so nothing it pushes is chained to what is below, and registering the
/// pull requests underneath as a stack would be reshaping a stack this run has
/// no part in.
fn below_the_run(
    jj: &crate::jj::Jujutsu,
    below: &[crate::jj::PreparedCommit],
    pull_requests: Vec<PullRequest>,
) -> Result<(Vec<ChainLink>, Option<PushedChange>)> {
    let nothing = (Vec::new(), None);

    let Some(parent) = below.last() else {
        return Ok(nothing);
    };

    let Some(parent_pull_request) = pull_requests
        .last()
        .filter(|pr| pr.state == PullRequestState::Open)
    else {
        return Ok(nothing);
    };

    let behind = jj.get_tree_oid_for_commit(parent_pull_request.head_oid)?
        != jj.get_tree_oid_for_commit(parent.oid)?;

    if behind {
        output(
            "⚠️",
            &format!(
                "The branch of #{number} does not carry that change as it is now, so what this \
                 run pushes is built on that branch as GitHub has it, leaving it where it is. \
                 Push #{number} too — `jj spr diff --all -r 'trunk()..@'` — to bring \
                 the whole stack up to date.",
                number = parent_pull_request.number,
            ),
        )?;
    }

    // How far down the chain reaches: from the parent, for as long as each pull
    // request is open and based on the branch of the one below it, which is the
    // very link GitHub checks when it is told these are a stack. A break below
    // is where somebody else's stack starts.
    let mut start = pull_requests.len() - 1;
    while start > 0 {
        let lower = &pull_requests[start - 1];

        if lower.state != PullRequestState::Open
            || pull_requests[start].base.branch_name() != lower.head.branch_name()
        {
            break;
        }

        start -= 1;
    }
    let chain = &pull_requests[start..];

    let links = chain
        .iter()
        .enumerate()
        .map(|(position, pull_request)| ChainLink {
            pull_request: Some(pull_request.number),
            based_on: position.checked_sub(1).map(|below| chain[below].number),
            // Nothing below the run is pushed, so nothing below it is
            // retargeted either.
            retargeted: false,
        })
        .collect();

    let base = PushedChange {
        local_oid: parent.oid,
        head_oid: parent_pull_request.head_oid,
        branch: parent_pull_request.head.clone(),
        // Not a cherry-pick onto the master branch: whatever the branch carries,
        // it is the head of the pull request the run's bottom is stacked on.
        pushed_as_cherry_pick: false,
        behind,
        pull_request_number: Some(parent_pull_request.number),
        based_on: chain.len().checked_sub(2).map(|below| chain[below].number),
        chained: chain.len() > 1,
        retargeted: false,
    };

    Ok((links, Some(base)))
}

/// The pull request below that this change's pull request is chained to, in the
/// sense GitHub's stacks mean: this pull request's base ref is that one's head
/// ref.
///
/// `linear_base` is not enough on its own to answer this. It says what the
/// change below *offers* to be, and the run may not take the offer up: a change
/// that needs no push exits before its base is looked at, so a stack migrating
/// to a linear `spr.baseStrategy` leaves pull requests whose trees are already
/// right still pointing at the synthetic base branches they had. Registering
/// those as a stack would be refused for not forming one. So the base branch
/// the pull request ends the run with is compared as well, which is the very
/// thing GitHub checks.
fn chain_link(
    linear_base: Option<&PushedChange>,
    base_branch: Option<&GitHubBranch>,
) -> Option<u64> {
    if !is_chained(linear_base, base_branch) {
        return None;
    }

    linear_base?.pull_request_number
}

/// Whether [`chain_link`] holds but for the number: this change's pull request
/// is based on the head branch of the change below, whose pull request may be
/// one this run has yet to open. The number is filled in once it is open.
fn is_chained(linear_base: Option<&PushedChange>, base_branch: Option<&GitHubBranch>) -> bool {
    linear_base
        .zip(base_branch)
        .is_some_and(|(below, base)| base.branch_name() == below.branch.branch_name())
}

/// The pull request branch that the change above `change_below` should be
/// based on, if it should be based on one at all.
///
/// `None` means the change gets a synthetic base branch of its own (or master,
/// where it sits directly on master). That is always the answer under
/// [`BaseStrategy::Synthetic`], and is the fallback under either linear strategy
/// when the change below cannot serve as a base:
///
/// - there is no change below in this run, so nothing was pushed that this
///   change could point at;
/// - the change below is not this change's parent, because this run was given
///   revisions that do not form one chain;
/// - the change below was pushed as a cherry-pick, so its branch does not
///   carry the tree this change is built on;
/// - this change is itself a cherry-pick, and so belongs on master rather than
///   on anything the stack below it built;
/// - this change sits directly on master, which is what it is against then,
///   whatever was pushed below it.
///
/// Falling back is per change and never rewrites anything: the change simply
/// gets the base branch it would have had under the synthetic strategy.
///
/// A `Some` answer means the whole of case 0 applies, so that the decision is
/// made in one place: the caller uses it both to choose the base branch and to
/// decide that no base commit is to be built or pushed.
// The two flags are in the same order as in `determine_base_branch`, which is
// asked the same two questions a few lines away: swapping them would compile
// and would quietly change the base of every pull request in a stack.
fn linear_base(
    strategy: BaseStrategy,
    change_below: Option<&PushedChange>,
    parent_oid: Oid,
    directly_based_on_master: bool,
    cherry_pick: bool,
) -> Option<&PushedChange> {
    if !strategy.bases_on_the_change_below() || cherry_pick || directly_based_on_master {
        return None;
    }

    change_below.filter(|below| below.local_oid == parent_oid && !below.pushed_as_cherry_pick)
}

/// Determine which branch the pull request should be based on, and which one it
/// is based on now. Returns `(base_branch, old_base)`.
///
/// - `base_branch`: the branch the pull request should end up targeting, if it
///   already has one to keep or has one below to take over. `None` says only
///   that there is no such branch, not that the pull request belongs on master:
///   a change that is not on master and has no branch to point at gets one made
///   for it further down, where the commit for it is built. Nor is a `Some`
///   answer the last word — a change that needs a base commit built for it and
///   whose branch may not be written to gets one made for it too; see
///   [`may_push_base_commit_to`].
/// - `old_base`: the non-master branch the pull request targets now, if any.
///   That may well be the branch it ends up on, so compare the two before
///   treating it as one the pull request is leaving. Whether a branch it *is*
///   leaving may then be taken away is a separate question again, and one only
///   [`crate::config::Config::is_synthetic_base_branch`] answers: the branch a
///   pull request left under a linear strategy is the head branch of the
///   pull request below, and deleting it would close that one.
///
/// `cherry_pick` is whether this diff is a cherry-pick at all, which the
/// `Cherry Pick:` marker on the commit message answers as much as `--cherry-pick`
/// does — so pass the resolved answer, not the flag.
fn determine_base_branch(
    pull_request: Option<&PullRequest>,
    linear_base: Option<&PushedChange>,
    directly_based_on_master: bool,
    cherry_pick: bool,
) -> (Option<GitHubBranch>, Option<GitHubBranch>) {
    let old_base = pull_request
        .map(|pr| pr.base.clone())
        .filter(|base| !base.is_master_branch());

    let base_branch = if directly_based_on_master || cherry_pick {
        // The change is on master, so that is what the pull request is against.
        None
    } else if let Some(below) = linear_base {
        Some(below.branch.clone())
    } else {
        // Keep the base branch the pull request already has. That includes the
        // head branch of the change below, which is what a pull request pushed
        // under a linear strategy is based on: this run may not have the
        // change below in it — the default `jj spr diff` is one revision — but
        // that is no reason to move the pull request off a base that is still
        // right. What may not happen is *writing* to such a branch; see
        // [`may_push_base_commit_to`], which is asked at the one place a base
        // commit is built.
        old_base.clone()
    };

    (base_branch, old_base)
}

/// Whether a base commit this run builds may be pushed to `branch`.
///
/// A base branch jj-spr generated belongs to the one pull request based on it,
/// so it can be written to freely, and a branch jj-spr did not make at all is
/// treated as it always has been: the base commit goes there, as it did before
/// there was more than one base strategy. In between is the head branch of
/// another pull request, which is what [`BaseStrategy::Linear`] makes a stacked
/// pull request's base: pushing there would put a commit jj-spr invented into
/// somebody's pull request. Such a change gets a base branch of its own.
fn may_push_base_commit_to(config: &crate::config::Config, branch: &GitHubBranch) -> bool {
    !config.is_spr_branch(branch.branch_name())
        || config.is_synthetic_base_branch(branch.branch_name())
}

/// The parents of the new commit for a pull request branch, under the two
/// strategies that merge rather than replay.
///
/// The branch's previous tip always comes first, which is what makes every
/// update to such a pull request branch a fast-forward: the new commit descends
/// from the old one, so jj-spr never has to force-push and GitHub never loses
/// the review history. Whatever the base moved to is merged in as a second
/// parent — under [`BaseStrategy::Linear`] that is the head commit of the change
/// below, which is exactly what makes the base's branch an ancestor of this
/// one and so keeps GitHub's diff to this change alone.
///
/// [`BaseStrategy::LinearRebase`] wants the opposite of the merge this makes,
/// and does not come through here at all: see [`crate::replay`].
fn pr_head_parents(pr_head_oid: Oid, pr_base_parent: Option<Oid>) -> Vec<Oid> {
    let mut parents = vec![pr_head_oid];

    if let Some(oid) = pr_base_parent
        && oid != pr_head_oid
    {
        parents.push(oid);
    }

    parents
}

/// Plan one change: build, locally, the commits its branches are to point at,
/// and work out what its pull request needs from GitHub once they are pushed.
/// Nothing is pushed here and, but for putting back a pull request GitHub
/// closed, nothing is asked of GitHub — [`apply`] does that for the whole run.
///
/// The plan carries what the change above it needs to know to be based on it:
/// see [`PushedChange`].
// Everything but `local_commit`, `pull_request`, `change_below` and
// `claimed_branches` is the same for every change in the run, and is only
// threaded through because there is nothing yet to hold it. Those want bundling into a struct; until then the
// lint has nothing to tell us that the call site does not.
#[allow(clippy::too_many_arguments)]
async fn plan_change(
    opts: &DiffOptions,
    message_on_prompt: &mut String,
    jj: &crate::jj::Jujutsu,
    gh: &impl crate::github::GitHubApi,
    config: &crate::config::Config,
    local_commit: &mut crate::jj::PreparedCommit,
    master_base_oid: Oid,
    mut pull_request: Option<PullRequest>,
    change_below: Option<&PushedChange>,
    stack_changes: &HashMap<u64, StackChange>,
    known_reviewers: &HashMap<String, KnownReviewer>,
    claimed_branches: &mut HashSet<String>,
) -> Result<Planned> {
    let mut notes: Vec<(&'static str, String)> = Vec::new();
    let short_id = local_commit.short_id.clone();

    // Parsed commit message of the local commit
    let message = &mut local_commit.message;

    let (effective_cherry_pick, marker_changed) =
        resolve_cherry_pick(opts.cherry_pick, opts.no_cherry_pick, message);
    if marker_changed {
        local_commit.message_changed = true;
    }

    // Check if the local commit is based directly on the master branch.
    let directly_based_on_master = local_commit.parent_oid == master_base_oid;

    // Whether the commit pushed for this change carries the change cherry-picked
    // onto master rather than the change's own tree. Cherry-picking a change
    // that is on master anyway gives that same tree, so it does not count.
    let pushed_as_cherry_pick = effective_cherry_pick && !directly_based_on_master;

    // The change below, if this change's pull request is to be based on it.
    let mut linear_base = linear_base(
        config.base_strategy,
        change_below,
        local_commit.parent_oid,
        directly_based_on_master,
        effective_cherry_pick,
    );

    // Where the branch below does not carry the change below as it is locally,
    // this change is carried onto that branch as GitHub has it — see
    // [`PushedChange::behind`]. Worked out before the trees below, because a
    // carry that conflicts sends the change back to a base branch of its own,
    // and that is a different base and different trees.
    let carried_tree = match linear_base.filter(|below| below.behind) {
        Some(below) => {
            let index = jj.cherrypick(local_commit.oid, below.head_oid)?;

            if index.has_conflicts() {
                output(
                    "⚠️",
                    &format!(
                        "{}: this change conflicts with {} as GitHub has it, so it cannot be \
                         built on that branch and gets a base branch of its own. That takes \
                         apart any GitHub stack holding its pull request.",
                        local_commit.short_id,
                        below.branch.branch_name(),
                    ),
                )?;
                linear_base = None;

                None
            } else {
                Some((
                    jj.write_index(index)?,
                    jj.get_tree_oid_for_commit(below.head_oid)?,
                ))
            }
        }
        None => None,
    };
    let behind = linear_base.is_some_and(|below| below.behind);

    // Determine the trees the Pull Request branch and the base branch should
    // have when we're done here.
    let (new_head_tree, new_base_tree) = if let Some(trees) = carried_tree {
        trees
    } else if !effective_cherry_pick || directly_based_on_master {
        // Unless the user tells us to --cherry-pick, these should be the trees
        // of the current commit and its parent.
        // If the current commit is directly based on master (i.e.
        // directly_based_on_master is true), then we can do this here even when
        // the user tells us to --cherry-pick, because we would cherry pick the
        // current commit onto its parent, which gives us the same tree as the
        // current commit has, and the master base is the same as this commit's
        // parent.
        let head_tree = jj.get_tree_oid_for_commit(local_commit.oid)?;
        let base_tree = jj.get_tree_oid_for_commit(local_commit.parent_oid)?;

        (head_tree, base_tree)
    } else {
        // Cherry-pick the current commit onto master
        let index = jj.cherrypick(local_commit.oid, master_base_oid)?;

        if index.has_conflicts() {
            return Err(Error::new(formatdoc!(
                "This commit cannot be cherry-picked on {master}.",
                master = config.master_ref.branch_name(),
            )));
        }

        // This is the tree we are getting from cherrypicking the local commit
        // on master.
        let cherry_pick_tree = jj.write_index(index)?;
        let master_tree = jj.get_tree_oid_for_commit(master_base_oid)?;

        (cherry_pick_tree, master_tree)
    };

    if local_commit.pull_request_number.is_none() || opts.update_message {
        validate_commit_message(message)?;
    }

    // A closed pull request is not necessarily one somebody closed. Deleting a
    // branch closes every pull request based on it
    // (`GitHubRule::DeletingABaseBranchClosesItsPullRequests`), so a landed
    // branch taken away before the pull requests above it were retargeted leaves
    // one closed in the middle of a stack, with nothing wrong with it but its
    // base. That is a repair, and `crate::reopen` is what makes it; anything
    // else is somebody's decision and is still refused.
    //
    // Done here, before any of the work below reads the pull request, for two
    // reasons that come to the same thing: everything downstream is entitled to
    // an open pull request whose branches exist, and the oids the pull request
    // carries are read from those branches — `get_pull_request` fetches them
    // both in one go, so a missing base leaves *both* stale or absent, and
    // `merge_base` on the result would fail below before the repair could
    // happen. So the repair is made and the pull request read again, after
    // which the run proceeds exactly as it would have had the branch never gone.
    //
    // `master_base_oid` is what the branch goes back at. Any commit reopens a
    // pull request, since a resurrected base ref is checked for existence and
    // not identity (`GitHubRule::AResurrectedBaseRefNeedsNoParticularCommit`),
    // and that one is on the master branch — so GitHub has it, this repository
    // has it, and the diff the pull request shows until it is retargeted is the
    // truthful "what this branch adds to master".
    let mut scaffold = None;

    // Decided before it is acted on, because acting on it replaces the pull
    // request this borrows.
    let missing_base = match pull_request.as_ref() {
        Some(closed) if closed.state == PullRequestState::Closed => {
            match crate::reopen::diagnose(gh, closed).await? {
                crate::reopen::Reopenable::ItsBaseBranchIsMissing => {
                    Some((closed.number, closed.base.clone()))
                }
                why => return Err(crate::reopen::cannot_be_put_back(closed.number, why)),
            }
        }
        _ => None,
    };

    if let Some((number, base)) = missing_base {
        if opts.dry_run {
            output(
                "🚑",
                &format!(
                    "#{number} is closed because {} is gone from the \
                     remote. This run would put the branch back, reopen the Pull \
                     Request and retarget it",
                    base.branch_name()
                ),
            )?;

            // The branch is not on the remote, so neither is the commit read off
            // it — and everything below works from that commit. A real run puts
            // the branch back at `master_base_oid` before anything looks at it,
            // so a dry run plans against the same commit or it plans against a
            // zero oid and fails to plan at all.
            if let Some(closed) = pull_request.as_mut() {
                closed.base_oid = master_base_oid;
            }
        } else {
            scaffold = crate::reopen::put_back(gh, number, &base, master_base_oid).await?;

            output(
                "🚑",
                &format!(
                    "Reopened #{number}, which was closed when {} was \
                     deleted out from under it",
                    base.branch_name()
                ),
            )?;

            // Read again rather than patched by hand: the reopen changed the
            // state, and the branch that has just come back is what the oids on
            // it are read from.
            pull_request = Some(gh.get_pull_request(number).await?);
        }
    }

    if let Some(ref pull_request) = pull_request
        && !opts.update_message
    {
        let mut pull_request_updates: PullRequestUpdate = Default::default();
        pull_request_updates.update_message(pull_request, message);

        if !pull_request_updates.is_empty() {
            output(
                "⚠️",
                &format!(
                    "#{}: the title/body on GitHub differ from the local commit \
                     message. `jj spr diff --update-message` overwrites GitHub's; \
                     `jj spr amend` overwrites the local one.",
                    pull_request.number
                ),
            )?;
        }
    }

    // Parse "Reviewers" section, if this is a new Pull Request
    let mut requested_reviewers = PullRequestRequestReviewers::default();

    if local_commit.pull_request_number.is_none()
        && let Some(reviewers) = message.get(&MessageSection::Reviewers)
    {
        let reviewers = parse_name_list(reviewers);
        let mut checked_reviewers = Vec::new();

        for reviewer in reviewers {
            match known_reviewers.get(&reviewer) {
                Some(KnownReviewer::Team { slug }) => {
                    requested_reviewers.team_reviewers.push(slug.clone());
                    checked_reviewers.push(reviewer);
                }
                Some(KnownReviewer::User { login, name }) => {
                    requested_reviewers.reviewers.push(login.clone());
                    if let Some(name) = name {
                        checked_reviewers.push(format!(
                            "{} ({})",
                            reviewer.clone(),
                            remove_all_parens(name)
                        ));
                    } else {
                        checked_reviewers.push(reviewer);
                    }
                }
                None => {
                    let kind = if reviewer.starts_with('#') {
                        "team"
                    } else {
                        "user"
                    };

                    return Err(Error::new(format!(
                        "Reviewers field contains unknown {kind} '{reviewer}'"
                    )));
                }
            }
        }

        message.insert(MessageSection::Reviewers, checked_reviewers.join(", "));
        local_commit.message_changed = true;
    }

    // Get the name of the existing Pull Request branch, or constuct one if
    // there is none yet.

    let title = message
        .get(&MessageSection::Title)
        .map(|t| &t[..])
        .unwrap_or("");

    let pull_request_branch = match &pull_request {
        Some(pr) => pr.head.clone(),
        None => claim_branch(jj, config, claimed_branches, |taken| {
            config.get_new_branch_name(taken, title)
        })?,
    };

    // Get the tree ids of the current head of the Pull Request, as well as the
    // base, and the commit id of the master commit this PR is currently based
    // on.
    // If there is no pre-existing Pull Request, we fill in the equivalent
    // values.
    let (pr_head_oid, pr_head_tree, pr_base_oid, pr_base_tree, pr_master_base) =
        if let Some(pr) = &pull_request {
            let pr_head_tree = jj.get_tree_oid_for_commit(pr.head_oid)?;

            let current_master_oid = jj.resolve_reference(config.master_ref.local())?;
            // Use git for merge base calculation since jj doesn't expose this directly
            let pr_base_oid = jj.git_repo.merge_base(pr.head_oid, pr.base_oid)?;
            let pr_base_tree = jj.get_tree_oid_for_commit(pr_base_oid)?;

            let pr_master_base = jj.git_repo.merge_base(pr.head_oid, current_master_oid)?;

            (
                pr.head_oid,
                pr_head_tree,
                pr_base_oid,
                pr_base_tree,
                pr_master_base,
            )
        } else {
            let master_base_tree = jj.get_tree_oid_for_commit(master_base_oid)?;
            (
                master_base_oid,
                master_base_tree,
                master_base_oid,
                master_base_tree,
                master_base_oid,
            )
        };
    // A change carried onto a branch that has fallen behind is on whatever
    // master that branch is on, not the one the local chain has moved to:
    // measured against the local chain it would count as needing a rebase on
    // every run until the branch below is pushed.
    let needs_merging_master = match linear_base.filter(|below| below.behind) {
        Some(below) => {
            let current_master_oid = jj.resolve_reference(config.master_ref.local())?;

            pr_master_base != jj.git_repo.merge_base(below.head_oid, current_master_oid)?
        }
        None => pr_master_base != master_base_oid,
    };

    // Whether the branch is the shape and in the place that
    // [`BaseStrategy::LinearRebase`] wants, which the trees below say nothing
    // about. Two ways for a branch with perfectly good trees to still need
    // pushing:
    //
    // - the change below was rewritten in this run, so the commit this branch
    //   sits on is no longer the tip of the branch it is based on. GitHub would
    //   then diff this pull request from where the two branches last agreed,
    //   which is below the change below, and its changes would show up here.
    //   `pr.base_oid` was read before this run pushed anything, so the branch
    //   below having moved is exactly this comparison coming out unequal;
    // - the branch carries merge commits, because it was pushed under one of
    //   the other strategies. Left alone it would stay that way for as long as
    //   its trees stay right, and a rebase — GitHub's, when a stack is merged
    //   from its interface — would discard the change along with them.
    //
    // Only the early exit below asks this, and only for a pull request that
    // exists; for one being opened the branch does not exist yet and the answer
    // means nothing.
    let branch_is_as_this_strategy_wants = !config.base_strategy.rebases_branches()
        || (linear_base.is_none_or(|below| below.head_oid == pr_base_oid)
            && replay::is_a_chain(&jj.git_repo, pr_head_oid, pr_base_oid)?);

    // At this point we can check if we can exit early because no update to the
    // existing Pull Request is necessary
    if let Some(ref pull_request) = pull_request {
        // So there is an existing Pull Request...
        if !needs_merging_master
            && pr_head_tree == new_head_tree
            && pr_base_tree == new_base_tree
            && branch_is_as_this_strategy_wants
        {
            // ...and it does not need a rebase, and the trees of both Pull
            // Request branch and base are all the right ones.
            //
            // The stack section is written to the body in a pass of its own, so
            // "nothing to push" is not "nothing to do": the stack around this
            // change may have moved even though the change itself has not. Only
            // a dry run consults this, because only a dry run has to say up
            // front what the later pass will do.
            let stack_change = stack_changes.get(&pull_request.number).copied();
            if opts.dry_run
                && let Some(change) = stack_change
            {
                notes.push((
                    "📝",
                    format!("#{} {}", pull_request.number, change.describe()),
                ));
            }

            let mut work = Work::Nothing;
            let mut wants_message_update = false;

            if opts.update_message {
                // However, the user requested to update the commit message on
                // GitHub

                let mut pull_request_updates: PullRequestUpdate = Default::default();
                pull_request_updates.update_message(pull_request, message);

                if !pull_request_updates.is_empty() {
                    wants_message_update = true;

                    if !opts.dry_run {
                        // ...and there are actual changes to the message
                        work = Work::UpdateMessage {
                            number: pull_request.number,
                            updates: pull_request_updates,
                        };
                    }
                }
            }

            // Nothing was pushed, so the branch still points where it did, and
            // that is what the change above this one has to build on. It is
            // still part of the stack the run is registering, though — a change
            // in the middle that needs no push must not sever the chain — so it
            // reports its pull request and what that is based on, which is the
            // base it already has rather than one this run chose.
            return Ok(Planned {
                pushed: PushedChange {
                    local_oid: local_commit.oid,
                    head_oid: pull_request.head_oid,
                    branch: pull_request.head.clone(),
                    pushed_as_cherry_pick,
                    behind,
                    pull_request_number: Some(pull_request.number),
                    based_on: chain_link(linear_base, Some(&pull_request.base)),
                    chained: is_chained(linear_base, Some(&pull_request.base)),
                    // Nothing was pushed, so nothing was retargeted either.
                    retargeted: false,
                },
                row: Row {
                    change: short_id,
                    title: title_of(message),
                    pull_request: Some(pull_request.number),
                    outcome: match (&work, opts.dry_run) {
                        (Work::UpdateMessage { .. }, _) => Outcome::MessageUpdated,
                        (_, true) if opts.update_message && wants_message_update => {
                            Outcome::WouldUpdateMessage
                        }
                        (_, true) if stack_change.is_some() => Outcome::WouldUpdateSection,
                        _ => Outcome::UpToDate,
                    },
                    base: pull_request.base.branch_name().to_string(),
                },
                notes,
                push: Push::default(),
                work,
            });
        }
    }

    let (base_branch, old_base) = determine_base_branch(
        pull_request.as_ref(),
        linear_base,
        directly_based_on_master,
        effective_cherry_pick,
    );

    // We are going to construct `pr_base_parent: Option<Oid>`.
    // The value will be the commit we have to merge into the new Pull Request
    // commit to reflect changes in the parent of the local commit (by rebasing
    // or changing commits between master and this one, although technically
    // that's also rebasing).
    // If it's `None`, then we will not merge anything into the new Pull Request
    // commit.
    // If we are updating an existing PR, then there are four cases here:
    // (0) the change below this one has been pushed and its pull request branch
    //     already carries the tree this change is built on (the linear base
    //     strategy): that branch is the base, and no base commit is derived at
    //     all. It comes before case 1 because the base may be changing even
    //     when the trees say nothing has to be merged — a pull request moving
    //     off a base branch onto the branch below it has to gain that branch's
    //     tip as an ancestor in the same push, or GitHub would diff it against
    //     the wrong commit. `needs_merging_master` is not consulted: the change
    //     below is this change's parent and is pushed by this run, so whatever
    //     master it needed is already in its head commit, and merging that
    //     commit brings master in with it.
    // (1) the parent tree of this commit is unchanged and we do not need to
    //     merge in master, which means that the local commit was amended, but
    //     not rebased. We don't need to merge anything into the Pull Request
    //     branch.
    // (2) the parent tree has changed, but the parent of the local commit is on
    //     master (or we are cherry-picking) and we are not using a base branch:
    //     in this case we can merge the master commit we are based on into the
    //     PR branch, without going via a base branch. This also applies when
    //     the PR previously had a base branch — a synthetic one, or under the
    //     linear strategy the head branch of the change below — but the commit
    //     is now directly on master (e.g. after the bottom of a stack was
    //     landed). The PR is retargeted to master, and the branch it leaves is
    //     deleted only if jj-spr generated it as a base branch.
    // (3) the parent tree has changed, and we need to use a base branch (either
    //     because one was already created earlier, or the one the PR has is not
    //     ours to write to, or we find that we are not
    //     directly based on master now): we need to construct a new commit for
    //     the base branch. That new commit's tree is always that of that local
    //     commit's parent (thus making sure that the difference between base
    //     branch and pull request branch are exactly the changes made by the
    //     local commit, thus the changes we want to have reviewed). The new
    //     commit may have one or two parents. The previous base is always a
    //     parent (that's either the current commit on an existing base branch,
    //     or the previous master commit the PR was based on if there isn't a
    //     base branch already). In addition, if the master commit this commit
    //     is based on has changed, (i.e. the local commit got rebased on newer
    //     master in the meantime) then we have to merge in that master commit,
    //     which will be the second parent.
    // If we are creating a new pull request then `pr_base_tree` (the current
    // base of the PR) was set above to be the tree of the master commit the
    // local commit is based one, whereas `new_base_tree` is the tree of the
    // parent of the local commit. So if the local commit for this new PR is on
    // master, those two are the same (and we want to apply case 1). If a change
    // below is serving as its base, that is case 0, exactly as for an existing
    // pull request — case 0 is chosen before the pull request is consulted at
    // all. Otherwise, if the commit is not directly based on master, we have to
    // create this new PR with a base branch, so that is case 3.
    //
    // `base_branch_commit` is the commit to push to the base branch. It is the
    // same commit as `pr_base_parent` wherever this run built one, and `None`
    // in case 0, where the base branch is the branch below and the push for
    // that change is what moved it: merging its tip is this change's business,
    // writing to it is not.

    let (pr_base_parent, base_branch, base_branch_commit) = if let Some(below) = linear_base {
        // Case 0
        //
        // `graph_descendant_of` says no when the two commits are the same, so
        // that has to be asked separately: a branch tip already at the change
        // below needs no merge.
        let contains_below = pr_head_oid == below.head_oid
            || jj
                .git_repo
                .graph_descendant_of(pr_head_oid, below.head_oid)?;

        (
            if contains_below {
                None
            } else {
                Some(below.head_oid)
            },
            // `determine_base_branch` has already answered with this branch,
            // being asked the same question. Saying so here rather than
            // trusting that keeps "case 0 targets the branch below" a fact
            // about these lines: were the two ever to disagree, the pull
            // request would be retargeted at master while its head merged the
            // branch below, and its diff would swallow the whole stack.
            base_branch.or_else(|| Some(below.branch.clone())),
            None,
        )
    } else if pr_base_tree == new_base_tree && !needs_merging_master {
        // Case 1
        (None, base_branch, None)
    } else if base_branch.is_none() && (directly_based_on_master || effective_cherry_pick) {
        // Case 2
        (Some(master_base_oid), None, None)
    } else {
        // Case 3

        // We are constructing a base branch commit.
        // One parent of the new base branch commit will be the current base
        // commit, that could be either the top commit of an existing base
        // branch, or a commit on master.
        let mut parents = vec![pr_base_oid];

        // If we need to rebase on master, make the master commit also a
        // parent (except if the first parent is that same commit, we don't
        // want duplicates in `parents`).
        if needs_merging_master && pr_base_oid != master_base_oid {
            parents.push(master_base_oid);
        }

        let new_base_branch_commit = if opts.dry_run {
            // Use a placeholder OID — this won't be pushed
            pr_base_oid
        } else {
            jj.create_derived_commit(
                local_commit.parent_oid,
                &format!(
                    "[spr] {}\n\n[skip ci]",
                    if pull_request.is_some() {
                        "changes introduced through rebase".to_string()
                    } else {
                        format!(
                            "changes to {} this commit is based on",
                            config.master_ref.branch_name()
                        )
                    },
                ),
                new_base_tree,
                &parents[..],
            )?
        };

        // The commit has to go somewhere: onto the base branch the pull request
        // already has, where that is a branch we may write to, and otherwise
        // onto a `GitHubBranch` with a new name for a base branch. The pull
        // request is retargeted at whichever it turns out to be.
        let base_branch = match base_branch {
            Some(base_branch) if may_push_base_commit_to(config, &base_branch) => base_branch,
            _ => claim_branch(jj, config, claimed_branches, |taken| {
                config.get_base_branch_name(taken, title)
            })?,
        };

        (
            Some(new_base_branch_commit),
            Some(base_branch),
            Some(new_base_branch_commit),
        )
    };

    // Worked out here because the branches below take `base_branch` apart, and
    // because a change that ends the run based on the one below it is part of
    // the stack whether or not this run was what put it there.
    let based_on = chain_link(linear_base, base_branch.as_ref());
    let chained = is_chained(linear_base, base_branch.as_ref());

    // Whether this run moves the pull request onto a different base branch.
    //
    // This is the one predicate for it, and the three places below that send a
    // base to GitHub are exactly the cases it covers: retargeting off a base
    // branch that has become obsolete, setting a base that has changed, and
    // going back to the master branch. Each of those requires the base to
    // differ from the one the pull request has, and no other path sends one.
    // Deriving them all from one expression is what keeps the unstacking below
    // from drifting out of step with the retargeting it has to precede.
    let retargeted = pull_request.as_ref().is_some_and(|pull_request| {
        let target = base_branch.as_ref().unwrap_or(&config.master_ref);

        pull_request.base.branch_name() != target.branch_name()
    });

    // The pull request the change ends the run with. One this run is opening
    // has no number until GitHub answers with one, below.
    let pull_request_number = local_commit.pull_request_number;

    // Under [`BaseStrategy::LinearRebase`] the branch is not written past but
    // rebuilt: the change's own commits are replayed onto whatever the base
    // moved to, so that the branch stays a chain of single-parent commits. That
    // is what `pr_base_parent` means to the other strategies too — the commit
    // the base moved to — and `pr_base_oid` is where the change's own commits
    // sit now, so a run that finds them already on it replays nothing.
    //
    // Done before the message for the new commit is asked for, because a rebuild
    // that already ends at the change's tree adds no commit and so needs no
    // message: a pure rebase under this strategy is the replay and nothing else.
    // A dry run rebuilds nothing at all, since building the commits is the work
    // it exists to not do.
    let rebuilt = if config.base_strategy.rebases_branches() && !opts.dry_run {
        let rebuilt = replay::rebuild(
            &jj.git_repo,
            pr_head_oid,
            pr_base_oid,
            pr_base_parent.unwrap_or(pr_base_oid),
        )?;

        if let Some(note) = rebuilt.describe(pull_request_branch.branch_name()) {
            notes.push(note);
        }

        Some(rebuilt)
    } else {
        None
    };

    // Whether the change's tree still has to be committed on top of what the
    // branch carries. Only a rebuild can answer no — the merging strategies
    // always make a commit, even for a pure rebase, since merging the new base
    // in *is* that commit.
    let commits_the_tree = rebuilt
        .as_ref()
        .is_none_or(|rebuilt| rebuilt.tip_tree != new_head_tree);

    let mut github_commit_message = opts.message.clone();
    if pull_request.is_some()
        && github_commit_message.is_none()
        && !opts.dry_run
        && commits_the_tree
    {
        // The prompt comes while the whole run is being planned, so it has to
        // say which change it is asking about.
        output("✏️", &format!("{short_id} {title}"))?;

        let input = {
            let message_on_prompt = message_on_prompt.clone();

            tokio::task::spawn_blocking(move || {
                dialoguer::Input::<String>::new()
                    .with_prompt("Message (leave empty to abort)")
                    .with_initial_text(message_on_prompt)
                    .allow_empty(true)
                    .interact_text()
            })
            .await??
        };

        if input.is_empty() {
            return Err(Error::new("Aborted as per user request".to_string()));
        }

        *message_on_prompt = input.clone();
        github_commit_message = Some(input);
    }

    // The commit the Pull Request branch will point at. Where the branch was
    // rebuilt, the change's tree goes on top of what the replay ended at — and
    // where the replay already ended at that tree, nothing is added and the
    // branch is the replay. Otherwise the new commit is written past the branch's
    // current tip, merging in whatever the base moved to; see
    // [`pr_head_parents`].
    let pr_commit = if opts.dry_run {
        // Use a placeholder OID — this won't be pushed
        pr_head_oid
    } else {
        let message = github_commit_message
            .as_ref()
            .map(|s| &s[..])
            .unwrap_or_else(|| title);

        match &rebuilt {
            Some(rebuilt) if !commits_the_tree => rebuilt.tip,
            Some(rebuilt) => {
                jj.create_derived_commit(local_commit.oid, message, new_head_tree, &[rebuilt.tip])?
            }
            None => jj.create_derived_commit(
                local_commit.oid,
                message,
                new_head_tree,
                &pr_head_parents(pr_head_oid, pr_base_parent)[..],
            )?,
        }
    };

    // A change can need both a push and a rewritten stack section.
    if opts.dry_run
        && let Some(pr) = &pull_request
        && let Some(change) = stack_changes.get(&pr.number)
    {
        notes.push(("📝", format!("#{} {}", pr.number, change.describe())));
    }

    let row = Row {
        change: short_id.clone(),
        title: title.to_string(),
        pull_request: pull_request.as_ref().map(|pr| pr.number),
        outcome: match (pull_request.is_some(), opts.dry_run) {
            (true, true) => Outcome::WouldUpdate,
            (true, false) => Outcome::Updated {
                rebased: needs_merging_master,
            },
            (false, true) => Outcome::WouldCreate { draft: opts.draft },
            (false, false) => Outcome::Created { draft: opts.draft },
        },
        base: base_branch
            .as_ref()
            .unwrap_or(&config.master_ref)
            .branch_name()
            .to_string(),
    };

    if opts.dry_run && pull_request.is_none() {
        notes.push((
            "🌱",
            format!(
                "{short_id} would be opened from {}",
                pull_request_branch.branch_name()
            ),
        ));
        let reviewers: Vec<&String> = requested_reviewers
            .reviewers
            .iter()
            .chain(&requested_reviewers.team_reviewers)
            .collect();
        if !reviewers.is_empty() {
            notes.push((
                "👀",
                format!(
                    "{short_id} would request reviews from {}",
                    reviewers
                        .iter()
                        .map(|r| r.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
    }

    // Nothing below this point is done here: the run's one push, and what it
    // asks of GitHub afterwards, wait until every change has been planned —
    // see [`apply`]. What this change contributes to them is worked out now.
    let mut push = Push::default();
    let mut work = Work::Nothing;

    if !opts.dry_run {
        // A branch whose commits were replayed no longer descends from what the
        // remote has, so this push cannot be a fast-forward. The lease names the
        // commit GitHub reported when this run read the pull request, so a push
        // that would overwrite anything else — a colleague's commit, a branch
        // GitHub rebased itself when a stack was merged — is refused rather than
        // quietly winning. Only the head branch is leased: a base commit goes to
        // a branch that is written past, never rewritten.
        if rebuilt.as_ref().is_some_and(|rebuilt| rebuilt.rewritten) {
            push.leases.push(format!(
                "--force-with-lease={}:{}",
                pull_request_branch.on_github(),
                pr_head_oid
            ));
        }

        push.refspecs
            .push(format!("{}:{}", pr_commit, pull_request_branch.on_github()));

        // Where this run prepared a new commit for a base branch, that goes in
        // the same push. Case 0 builds no such commit — the base is the branch
        // below, which the run's push moves — so the branch here is either one
        // generated for this pull request or one jj-spr did not make at all,
        // which it writes to as it did before there were base strategies. See
        // [`may_push_base_commit_to`], which draws that line.
        if let (Some(base_branch), Some(base_branch_commit)) = (&base_branch, base_branch_commit) {
            // Where a repair put this very branch back so the pull request could
            // be reopened, the commit it went back at was chosen to reopen the
            // pull request and nothing else, and it has no reason to be an
            // ancestor of the one being pushed now. Leased to the scaffold, so
            // the force applies to the commit this run put there and to no
            // other: a branch someone else has written to since is a rejected
            // push, exactly as it would have been without the repair.
            if let Some(scaffold) = scaffold
                .as_ref()
                .filter(|scaffold| scaffold.branch().branch_name() == base_branch.branch_name())
            {
                push.leases.push(format!(
                    "--force-with-lease={}:{}",
                    base_branch.on_github(),
                    scaffold.at()
                ));
            }

            push.refspecs.push(format!(
                "{}:{}",
                base_branch_commit,
                base_branch.on_github()
            ));
        }

        if let Some(pull_request) = pull_request {
            // We are updating an existing Pull Request

            // Things we want to update in the Pull Request on GitHub
            let mut updates: PullRequestUpdate = Default::default();

            if opts.update_message {
                updates.update_message(&pull_request, message);
            }

            work = Work::Update(Box::new(Update {
                pull_request,
                retargeted,
                base_branch: base_branch.clone(),
                old_base,
                updates,
                scaffold: scaffold.take(),
            }));
        } else {
            work = Work::Create {
                base: base_branch
                    .as_ref()
                    .unwrap_or(&config.master_ref)
                    .branch_name()
                    .to_string(),
                head: pull_request_branch.branch_name().to_string(),
                draft: opts.draft,
                requested_reviewers,
            };
        }
    }

    // `pr_commit` is where the pull request branch will point — or would, on a
    // dry run, where it still points, which is enough for the change above to
    // report the branch it would be based on.
    Ok(Planned {
        pushed: PushedChange {
            local_oid: local_commit.oid,
            head_oid: pr_commit,
            branch: pull_request_branch,
            pushed_as_cherry_pick,
            behind,
            pull_request_number,
            based_on,
            chained,
            retargeted,
        },
        push,
        work,
        row,
        notes,
    })
}

/// A change's title, for the report.
fn title_of(message: &crate::message::MessageSectionsMap) -> String {
    message
        .get(&MessageSection::Title)
        .cloned()
        .unwrap_or_else(|| "(untitled)".to_string())
}

/// Tell every PR in the stack above `stack_base_oid` what the stack looks like,
/// or take the section away where it is not what the repository wants.
///
/// The stack comes from the repository rather than from the revisions this run
/// was asked to push, and is deliberately wider than them: it runs from where
/// the stack leaves master up through the top change's descendants, so that
/// pushing one change still brings its neighbours' sections up to date, and so
/// that a PR is described the same way however it was addressed. Commits
/// without a PR — an empty working copy change, or one never diffed — are
/// simply not part of the list.
///
/// Under any [`StackDisplay`](crate::config::StackDisplay) but `section` this
/// writes `None`, which *removes* a section rather than skipping it. That is
/// what makes the setting switchable: a repository moving to `github`, or to
/// `none`, would otherwise leave every PR carrying a list that nothing updates
/// any more, and two descriptions of a stack that disagree are worse than one.
/// The removal costs a lookup per PR and no write at all where there is no
/// section to take away, since the update is then empty.
async fn update_stack_sections(
    jj: &crate::jj::Jujutsu,
    gh: &impl crate::github::GitHubApi,
    config: &crate::config::Config,
    stack_base_oid: Oid,
    stack_top_change_id: &str,
) -> Result<Vec<u64>> {
    let planned = plan_stack_sections(jj, gh, config, stack_base_oid, stack_top_change_id).await?;

    let numbers: Vec<u64> = planned.iter().map(|(number, ..)| *number).collect();

    // Sent together: each one touches only its own pull request's body.
    futures::future::join_all(
        planned
            .into_iter()
            .map(|(number, update, _)| gh.update_pull_request(number, update)),
    )
    .await
    .into_iter()
    .collect::<Result<()>>()?;

    Ok(numbers)
}

/// Work out which pull requests in the stack need their section rewritten.
///
/// Split out of [`update_stack_sections`] so that a dry run can report the
/// same work without doing it. Only pull requests that would actually change
/// are returned, so an empty result means every section is already right.
async fn plan_stack_sections(
    jj: &crate::jj::Jujutsu,
    gh: &impl crate::github::GitHubApi,
    config: &crate::config::Config,
    stack_base_oid: Oid,
    stack_top_change_id: &str,
) -> Result<Vec<(u64, crate::github::PullRequestUpdate, StackChange)>> {
    let commits = jj.get_stack_commits(config, stack_base_oid, stack_top_change_id)?;
    let numbers: Vec<u64> = commits
        .iter()
        .filter_map(|commit| commit.pull_request_number)
        .collect();

    // One request for the whole stack, however tall it is.
    let pull_requests = gh.get_pull_requests(&numbers).await?;

    let mut planned = Vec::new();
    for (number, pull_request) in numbers.iter().zip(pull_requests) {
        let section = config
            .stack_display
            .writes_a_section()
            .then(|| build_stack_section(&numbers, *number))
            .flatten();

        let mut update = crate::github::PullRequestUpdate::default();
        update.update_stack_section(&pull_request, section.as_deref());

        if !update.is_empty() {
            let had = pull_request.sections.get(&MessageSection::Stack);
            // The body is what decides whether there is anything to send, so a
            // section that reads the same either side is a re-render of one
            // that is already there, which is a rewrite like any other.
            let change = match (had, &section) {
                (None, Some(_)) => StackChange::Added,
                (Some(_), None) => StackChange::Removed,
                _ => StackChange::Rewritten,
            };
            planned.push((*number, update, change));
        }
    }

    Ok(planned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn create_test_config() -> crate::config::Config {
        crate::config::Config::new(
            "test_owner".into(),
            "test_repo".into(),
            "origin".into(),
            "main".into(),
            "spr/test/".into(),
            false,
        )
    }

    #[allow(dead_code)]
    fn create_test_git_repo() -> (TempDir, git2::Repository) {
        let temp_dir = TempDir::new().expect("Failed to create temp directory");
        let repo = git2::Repository::init(temp_dir.path()).expect("Failed to init git repo");

        // Create initial commit
        let signature = git2::Signature::now("Test User", "test@example.com")
            .expect("Failed to create signature");
        let tree_id = {
            let mut index = repo.index().expect("Failed to get index");
            index.write_tree().expect("Failed to write tree")
        };
        let tree = repo.find_tree(tree_id).expect("Failed to find tree");

        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "Initial commit",
            &tree,
            &[],
        )
        .expect("Failed to create initial commit");

        drop(tree); // Drop the tree reference before moving repo
        (temp_dir, repo)
    }

    #[allow(dead_code)]
    fn create_test_commit(repo: &git2::Repository, message: &str, content: &str) -> git2::Oid {
        let signature = git2::Signature::now("Test User", "test@example.com")
            .expect("Failed to create signature");

        // Write content to a test file
        let repo_path = repo.workdir().expect("Failed to get workdir");
        let file_path = repo_path.join("test.txt");
        fs::write(&file_path, content).expect("Failed to write test file");

        // Add file to index
        let mut index = repo.index().expect("Failed to get index");
        index
            .add_path(std::path::Path::new("test.txt"))
            .expect("Failed to add file to index");
        index.write().expect("Failed to write index");

        let tree_id = index.write_tree().expect("Failed to write tree");
        let tree = repo.find_tree(tree_id).expect("Failed to find tree");

        // Get HEAD commit as parent
        let parent_commit = repo
            .head()
            .expect("Failed to get HEAD")
            .peel_to_commit()
            .expect("Failed to peel to commit");

        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            message,
            &tree,
            &[&parent_commit],
        )
        .expect("Failed to create commit")
    }

    #[test]
    fn test_diff_options_default_values() {
        let opts = DiffOptions {
            all: false,
            update_message: false,
            draft: false,
            message: None,
            cherry_pick: false,
            no_cherry_pick: false,
            base: None,
            revision: None,
            dry_run: false,
        };

        assert!(!opts.all);
        assert!(!opts.update_message);
        assert!(!opts.draft);
        assert!(!opts.cherry_pick);
        assert!(opts.message.is_none());
        assert!(opts.base.is_none());
    }

    #[test]
    fn test_diff_options_with_base() {
        let opts = DiffOptions {
            all: true,
            update_message: false,
            draft: false,
            message: None,
            cherry_pick: false,
            no_cherry_pick: false,
            base: Some("main".to_string()),
            revision: None,
            dry_run: false,
        };

        assert_eq!(opts.base, Some("main".to_string()));
        assert!(opts.all);
    }

    #[test]
    fn test_jujutsu_integration() {
        // Test configuration for jj-spr
        let config = create_test_config();
        assert_eq!(config.owner, "test_owner");
        assert_eq!(config.remote_name, "origin");
    }

    #[test]
    fn test_base_option_parsing() {
        // Test that the base option can be parsed correctly
        let opts_with_base = DiffOptions {
            all: true,
            update_message: false,
            draft: false,
            message: None,
            cherry_pick: false,
            no_cherry_pick: false,
            base: Some("main".to_string()),
            revision: None,
            dry_run: false,
        };

        assert_eq!(opts_with_base.base.as_deref(), Some("main"));
        assert!(opts_with_base.all);

        let opts_with_trunk = DiffOptions {
            all: true,
            update_message: false,
            draft: false,
            message: None,
            cherry_pick: false,
            no_cherry_pick: false,
            base: Some("trunk()".to_string()),
            revision: None,
            dry_run: false,
        };

        assert_eq!(opts_with_trunk.base.as_deref(), Some("trunk()"));
    }

    #[test]
    fn test_all_flag_behavior() {
        let opts_with_all = DiffOptions {
            all: true,
            update_message: false,
            draft: false,
            message: None,
            cherry_pick: false,
            no_cherry_pick: false,
            base: Some("trunk()".to_string()),
            revision: None,
            dry_run: false,
        };

        // When --all is specified, it should work with base revisions
        assert!(opts_with_all.all);
        assert!(opts_with_all.base.is_some());
    }

    #[test]
    fn test_diff_options_combinations() {
        // Test various valid combinations of options
        let opts = DiffOptions {
            all: true,
            update_message: true,
            draft: true,
            message: Some("Update message".to_string()),
            cherry_pick: false,
            no_cherry_pick: false,
            base: Some("trunk()".to_string()),
            revision: None,
            dry_run: false,
        };

        assert!(opts.all);
        assert!(opts.update_message);
        assert!(opts.draft);
        assert_eq!(opts.message.as_deref(), Some("Update message"));
        assert!(!opts.cherry_pick);
        assert_eq!(opts.base.as_deref(), Some("trunk()"));
    }

    #[test]
    fn test_diff_options_dry_run_flag() {
        let opts = DiffOptions {
            all: false,
            update_message: false,
            draft: false,
            message: None,
            cherry_pick: false,
            no_cherry_pick: false,
            base: None,
            revision: None,
            dry_run: true,
        };

        assert!(opts.dry_run);
        assert!(!opts.all);
    }

    // -------------------------------------------------------------------------
    // resolve_cherry_pick unit tests

    fn make_map_with_cherry_pick(value: &str) -> crate::message::MessageSectionsMap {
        [(
            crate::message::MessageSection::CherryPick,
            value.to_string(),
        )]
        .into()
    }

    #[test]
    fn test_resolve_cherry_pick_default_no_marker() {
        let mut map = crate::message::MessageSectionsMap::new();
        let (effective, changed) = resolve_cherry_pick(false, false, &mut map);
        assert!(!effective);
        assert!(!changed);
        assert!(!map.contains_key(&crate::message::MessageSection::CherryPick));
    }

    #[test]
    fn test_resolve_cherry_pick_default_with_marker() {
        let mut map = make_map_with_cherry_pick("true");
        let (effective, changed) = resolve_cherry_pick(false, false, &mut map);
        assert!(effective);
        assert!(!changed);
    }

    #[test]
    fn test_resolve_cherry_pick_marker_case_insensitive() {
        let mut map = make_map_with_cherry_pick("TRUE");
        let (effective, _) = resolve_cherry_pick(false, false, &mut map);
        assert!(effective);
    }

    #[test]
    fn test_resolve_cherry_pick_marker_other_value() {
        for value in &["false", "yes", "1", ""] {
            let mut map = make_map_with_cherry_pick(value);
            let (effective, _) = resolve_cherry_pick(false, false, &mut map);
            assert!(!effective, "Expected false for marker value {:?}", value);
        }
    }

    #[test]
    fn test_resolve_cherry_pick_flag_inserts_marker() {
        let mut map = crate::message::MessageSectionsMap::new();
        let (effective, changed) = resolve_cherry_pick(true, false, &mut map);
        assert!(effective);
        assert!(changed);
        assert_eq!(
            map.get(&crate::message::MessageSection::CherryPick)
                .map(String::as_str),
            Some("true")
        );
    }

    #[test]
    fn test_resolve_cherry_pick_flag_idempotent() {
        let mut map = make_map_with_cherry_pick("true");
        let (effective, changed) = resolve_cherry_pick(true, false, &mut map);
        assert!(effective);
        assert!(!changed);
    }

    #[test]
    fn test_resolve_cherry_pick_no_flag_removes_marker() {
        let mut map = make_map_with_cherry_pick("true");
        let (effective, changed) = resolve_cherry_pick(false, true, &mut map);
        assert!(!effective);
        assert!(changed);
        assert!(!map.contains_key(&crate::message::MessageSection::CherryPick));
    }

    #[test]
    fn test_resolve_cherry_pick_no_flag_when_absent() {
        let mut map = crate::message::MessageSectionsMap::new();
        let (effective, changed) = resolve_cherry_pick(false, true, &mut map);
        assert!(!effective);
        assert!(!changed);
    }

    #[test]
    fn test_diff_options_parse_no_cherry_pick() {
        use clap::Parser;
        let opts = DiffOptions::try_parse_from(["test", "--no-cherry-pick"]).unwrap();
        assert!(opts.no_cherry_pick);
        assert!(!opts.cherry_pick);
    }

    #[test]
    fn test_diff_options_cherry_pick_no_cherry_pick_conflict() {
        use clap::Parser;
        let result = DiffOptions::try_parse_from(["test", "--cherry-pick", "--no-cherry-pick"]);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    fn make_test_pr(base_branch_name: &str) -> PullRequest {
        PullRequest {
            number: 42,
            node_id: "PR_test".to_string(),
            state: PullRequestState::Open,
            title: "test".to_string(),
            body: None,
            sections: Default::default(),
            base: crate::github::GitHubBranch::new_from_branch_name(
                base_branch_name,
                "origin",
                "main",
            ),
            head: crate::github::GitHubBranch::new_from_branch_name(
                "spr/test/my-feature",
                "origin",
                "main",
            ),
            base_oid: git2::Oid::ZERO_SHA1,
            head_oid: git2::Oid::ZERO_SHA1,
            merge_commit: None,
            reviewers: Default::default(),
            review_status: None,
        }
    }

    /// A change below that a linear base can be taken from: it is the parent of
    /// the change under test, and was pushed as itself rather than
    /// cherry-picked.
    fn make_change_below(branch_name: &str) -> PushedChange {
        PushedChange {
            local_oid: parent_oid(),
            head_oid: git2::Oid::from_str("2222222222222222222222222222222222222222").unwrap(),
            branch: crate::github::GitHubBranch::new_from_branch_name(
                branch_name,
                "origin",
                "main",
            ),
            pushed_as_cherry_pick: false,
            behind: false,
            pull_request_number: Some(41),
            based_on: None,
            chained: false,
            retargeted: false,
        }
    }

    /// The commit the change under test is stacked on.
    fn parent_oid() -> Oid {
        git2::Oid::from_str("1111111111111111111111111111111111111111").unwrap()
    }

    #[test]
    fn test_determine_base_branch_no_pr_returns_none() {
        let (base, old) = determine_base_branch(None, None, true, false);
        assert!(base.is_none());
        assert!(old.is_none());
    }

    #[test]
    fn test_determine_base_branch_pr_on_master_returns_none() {
        let pr = make_test_pr("main");
        let (base, old) = determine_base_branch(Some(&pr), None, true, false);
        assert!(base.is_none());
        assert!(old.is_none());
    }

    #[test]
    fn test_determine_base_branch_stacked_pr_not_on_master_keeps_the_base_it_has() {
        let pr = make_test_pr("spr/test/main.parent-feature");
        let (base, old) = determine_base_branch(Some(&pr), None, false, false);
        assert_eq!(base.unwrap().branch_name(), "spr/test/main.parent-feature");
        assert_eq!(old.unwrap().branch_name(), "spr/test/main.parent-feature");
    }

    #[test]
    fn test_determine_base_branch_drops_synthetic_when_directly_on_master() {
        let pr = make_test_pr("spr/test/main.parent-feature");
        let (base, old) = determine_base_branch(Some(&pr), None, true, false);
        assert!(
            base.is_none(),
            "should drop synthetic base when directly on master"
        );
        assert_eq!(
            old.unwrap().branch_name(),
            "spr/test/main.parent-feature",
            "should report the base it is leaving"
        );
    }

    #[test]
    fn test_determine_base_branch_drops_synthetic_when_cherry_pick() {
        let pr = make_test_pr("spr/test/main.parent-feature");
        let (base, old) = determine_base_branch(Some(&pr), None, false, true);
        assert!(base.is_none(), "should drop synthetic base on cherry-pick");
        assert!(old.is_some(), "should report the base it is leaving");
    }

    #[test]
    fn test_determine_base_branch_pr_on_master_not_directly_on_master() {
        let pr = make_test_pr("main");
        let (base, old) = determine_base_branch(Some(&pr), None, false, false);
        assert!(base.is_none(), "PR already on master stays on master");
        assert!(old.is_none(), "no synthetic base to clean up");
    }
    /// The whole point of the linear strategy: the pull request is based on the
    /// branch of the change below rather than on a branch of its own.
    #[test]
    fn a_linear_base_is_the_branch_of_the_change_below() {
        let below = make_change_below("spr/test/parent-feature");
        let (base, _) =
            determine_base_branch(Some(&make_test_pr("main")), Some(&below), false, false);

        assert_eq!(base.unwrap().branch_name(), "spr/test/parent-feature");
    }

    /// A change that has no pull request yet is based on the change below just
    /// the same, so that the first push of a stack is already linear.
    #[test]
    fn a_new_pull_request_takes_the_linear_base_too() {
        let below = make_change_below("spr/test/parent-feature");
        let (base, old) = determine_base_branch(None, Some(&below), false, false);

        assert_eq!(base.unwrap().branch_name(), "spr/test/parent-feature");
        assert!(old.is_none());
    }

    /// Moving a pull request off its synthetic base branch has to report that
    /// branch as the one it is leaving, or the branch would be left on the
    /// remote with nothing pointing at it.
    #[test]
    fn a_linear_base_replaces_a_synthetic_one() {
        let below = make_change_below("spr/test/parent-feature");
        let (base, old) = determine_base_branch(
            Some(&make_test_pr("spr/test/main.parent-feature")),
            Some(&below),
            false,
            false,
        );

        assert_eq!(base.unwrap().branch_name(), "spr/test/parent-feature");
        assert_eq!(old.unwrap().branch_name(), "spr/test/main.parent-feature");
    }

    /// A run that does not contain the change below — which the default
    /// `jj spr diff` never does, since it is given one revision — must leave a
    /// pull request based on the branch below where it is. It is still the
    /// right base; only writing to it is out of the question.
    #[test]
    fn a_run_without_the_change_below_keeps_the_base_it_has() {
        let (base, old) = determine_base_branch(
            Some(&make_test_pr("spr/test/parent-feature")),
            None,
            false,
            false,
        );

        assert_eq!(base.unwrap().branch_name(), "spr/test/parent-feature");
        assert_eq!(old.unwrap().branch_name(), "spr/test/parent-feature");
    }

    /// A branch jj-spr did not make is left alone: the pull request keeps it,
    /// as it did before there was more than one base strategy.
    #[test]
    fn a_base_branch_that_is_not_ours_is_kept() {
        let (base, old) = determine_base_branch(
            Some(&make_test_pr("someones-release-branch")),
            None,
            false,
            false,
        );

        assert_eq!(base.unwrap().branch_name(), "someones-release-branch");
        assert_eq!(old.unwrap().branch_name(), "someones-release-branch");
    }

    /// The head branch of the pull request below is what a stacked pull request
    /// is based on under the linear strategy. A base commit pushed there would
    /// turn up in that pull request, so the change gets a base branch of its
    /// own instead — this is what keeps turning the strategy back off from
    /// writing into somebody else's review.
    #[test]
    fn no_base_commit_is_pushed_to_a_pull_request_head_branch() {
        let config = create_test_config();
        let head_branch = config.new_github_branch("spr/test/parent-feature");

        assert!(!may_push_base_commit_to(&config, &head_branch));
    }

    /// The branch jj-spr generates for a stacked pull request to be based on
    /// is what the base commit is built for in the first place.
    #[test]
    fn a_base_commit_is_pushed_to_a_base_branch_of_ours() {
        let config = create_test_config();
        let base_branch = config.new_github_branch("spr/test/main.parent-feature");

        assert!(may_push_base_commit_to(&config, &base_branch));
    }

    /// A branch outside jj-spr's namespace is somebody's deliberate choice of
    /// base, and is treated as it always has been.
    #[test]
    fn a_base_commit_is_pushed_to_a_branch_that_is_not_ours() {
        let config = create_test_config();
        let branch = config.new_github_branch("someones-release-branch");

        assert!(may_push_base_commit_to(&config, &branch));
    }

    /// The default strategy builds each pull request a base branch of its own,
    /// so what was pushed below is nothing to it.
    #[test]
    fn the_synthetic_strategy_ignores_the_change_below() {
        let below = make_change_below("spr/test/parent-feature");

        assert!(
            linear_base(
                BaseStrategy::Synthetic,
                Some(&below),
                parent_oid(),
                false, // directly_based_on_master
                false, // cherry_pick
            )
            .is_none()
        );
    }

    /// The whole of the linear strategies in one assertion: the change below is
    /// what the pull request above is based on. Both of them, because they
    /// differ in how the head branch is built and not in what it is based on —
    /// a `linear-rebase` run that fell back to a base branch of its own would
    /// build the very merge commits it exists to avoid.
    #[test]
    fn the_linear_strategies_take_the_change_below() {
        for strategy in [BaseStrategy::Linear, BaseStrategy::LinearRebase] {
            let below = make_change_below("spr/test/parent-feature");
            let taken = linear_base(
                strategy,
                Some(&below),
                parent_oid(),
                false, // directly_based_on_master
                false, // cherry_pick
            )
            .unwrap_or_else(|| panic!("{strategy:?} should base on the change below"));

            assert_eq!(taken.branch.branch_name(), "spr/test/parent-feature");
        }
    }

    /// The bottom of a run has nothing below it, and so nothing to be based on.
    #[test]
    fn there_is_no_linear_base_without_a_change_below() {
        assert!(
            linear_base(
                BaseStrategy::Linear,
                None,
                parent_oid(),
                false, // directly_based_on_master
                false, // cherry_pick
            )
            .is_none()
        );
    }

    /// A run given revisions that do not form one chain would otherwise base a
    /// change on a branch that does not carry the tree it is built on.
    #[test]
    fn a_change_below_that_is_not_the_parent_is_not_a_base() {
        let mut below = make_change_below("spr/test/parent-feature");
        below.local_oid = git2::Oid::from_str("3333333333333333333333333333333333333333").unwrap();

        assert!(
            linear_base(
                BaseStrategy::Linear,
                Some(&below),
                parent_oid(),
                false, // directly_based_on_master
                false, // cherry_pick
            )
            .is_none()
        );
    }

    /// A cherry-picked change below was pushed as it would look on master, so
    /// its branch is the wrong tree to diff the change above against.
    #[test]
    fn a_cherry_picked_change_below_is_not_a_base() {
        let mut below = make_change_below("spr/test/parent-feature");
        below.pushed_as_cherry_pick = true;

        assert!(
            linear_base(
                BaseStrategy::Linear,
                Some(&below),
                parent_oid(),
                false, // directly_based_on_master
                false, // cherry_pick
            )
            .is_none()
        );
    }

    /// A change being cherry-picked belongs on master, whatever it is stacked
    /// on locally.
    #[test]
    fn a_cherry_picked_change_takes_no_linear_base() {
        let below = make_change_below("spr/test/parent-feature");

        assert!(
            linear_base(
                BaseStrategy::Linear,
                Some(&below),
                parent_oid(),
                false, // directly_based_on_master
                true,  // cherry_pick
            )
            .is_none()
        );
    }

    /// A change on master is against master, whatever was pushed below it.
    #[test]
    fn a_change_on_master_takes_no_linear_base() {
        let below = make_change_below("spr/test/parent-feature");

        assert!(
            linear_base(
                BaseStrategy::Linear,
                Some(&below),
                parent_oid(),
                true,  // directly_based_on_master
                false, // cherry_pick
            )
            .is_none()
        );
    }

    /// The link GitHub's stacks are made of: this pull request's base ref is
    /// the head ref of the pull request below.
    #[test]
    fn a_pull_request_based_on_the_one_below_is_chained_to_it() {
        let below = make_change_below("spr/test/parent-feature");
        let base = below.branch.clone();

        assert_eq!(chain_link(Some(&below), Some(&base)), Some(41));
    }

    /// The case `linear_base` alone gets wrong. A change whose trees are
    /// already right needs no push, so the run never moves it off the synthetic
    /// base branch it has — while the change below still offers itself as a
    /// base. Registering that as a stack would be refused for not forming one.
    #[test]
    fn a_pull_request_left_on_its_synthetic_base_is_not_chained() {
        let below = make_change_below("spr/test/parent-feature");
        let base = crate::github::GitHubBranch::new_from_branch_name(
            "spr/test/main.parent-feature",
            "origin",
            "main",
        );

        assert_eq!(chain_link(Some(&below), Some(&base)), None);
    }

    /// A pull request against the master branch has no base branch at all, and
    /// so is the bottom of whatever stack it is in.
    #[test]
    fn a_pull_request_on_master_is_chained_to_nothing() {
        let below = make_change_below("spr/test/parent-feature");

        assert_eq!(chain_link(Some(&below), None), None);
    }

    /// Nothing below means nothing to be chained to, whatever the base says.
    #[test]
    fn a_pull_request_with_nothing_below_is_chained_to_nothing() {
        let base = crate::github::GitHubBranch::new_from_branch_name(
            "spr/test/parent-feature",
            "origin",
            "main",
        );

        assert_eq!(chain_link(None, Some(&base)), None);
    }

    /// A change below whose pull request this run is opening has no number
    /// until GitHub answers with one, and a dry run never asks. There is
    /// nothing to name it by, so the chain stops.
    #[test]
    fn a_pull_request_that_does_not_exist_yet_chains_nothing_to_it() {
        let mut below = make_change_below("spr/test/parent-feature");
        below.pull_request_number = None;
        let base = below.branch.clone();

        assert_eq!(chain_link(Some(&below), Some(&base)), None);
    }

    /// Under the merging strategies a pull request branch only ever moves
    /// forward: every commit put on it descends from what was there before,
    /// whatever else it merges in, so the push needs no `--force` and GitHub
    /// keeps the review comments on every commit. `linear-rebase` gives this up
    /// deliberately and does not build its commits here at all — see
    /// [`crate::replay`] — so this stays a statement about the other two.
    #[test]
    fn a_merged_pull_request_branch_only_ever_moves_forward() {
        let head = git2::Oid::from_str("4444444444444444444444444444444444444444").unwrap();
        let base = git2::Oid::from_str("5555555555555555555555555555555555555555").unwrap();

        for merged in [None, Some(base), Some(head)] {
            let parents = pr_head_parents(head, merged);
            assert_eq!(
                parents.first(),
                Some(&head),
                "the branch tip must stay the first parent, merging {merged:?}"
            );
        }

        // ...and a merge of the commit that is already there is not a merge.
        assert_eq!(pr_head_parents(head, Some(head)), vec![head]);
        assert_eq!(pr_head_parents(head, Some(base)), vec![head, base]);
        assert_eq!(pr_head_parents(head, None), vec![head]);
    }
}
