/*
 * Copyright (c) Radical HQ Limited
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use graphql_client::{GraphQLQuery, Response};
use serde::Deserialize;

use crate::{
    error::{Error, Result, ResultExt},
    github::pacing::Kind,
    message::{MessageSection, MessageSectionsMap, build_github_body, parse_message},
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

mod api;
pub mod pacing;
mod stacks;

pub use api::{GitHubApi, GitHubRule};
pub use stacks::{
    AsyncMerge, Stack, StackApiError, StackBase, StackGitRef, StackPullRequest,
    StackPullRequestState, StackResult, UnstackOutcome,
};

#[derive(Clone)]
pub struct GitHub {
    config: crate::config::Config,
    repo_path: PathBuf,
    graphql_client: reqwest::Client,
}

#[derive(Debug, Clone)]
pub struct PullRequest {
    pub number: u64,
    /// GitHub's own identifier for the pull request, which is what its GraphQL
    /// API takes where the REST API takes [`PullRequest::number`].
    pub node_id: String,
    pub state: PullRequestState,
    pub title: String,
    /// The body exactly as GitHub has it.
    pub body: Option<String>,
    /// The body parsed into sections. May include [`MessageSection::Stack`],
    /// which `build_commit_message` and `build_github_body_for_merging` both
    /// leave out, so it can reach neither a commit message nor a merge commit
    /// message.
    pub sections: MessageSectionsMap,
    pub base: GitHubBranch,
    pub head: GitHubBranch,
    /// Whether the head branch is in a fork, where [`PullRequest::head`] names a
    /// branch of the configured repository that is not the pull request's.
    pub is_cross_repository: bool,
    pub base_oid: git2::Oid,
    pub head_oid: git2::Oid,
    pub merge_commit: Option<git2::Oid>,
    pub reviewers: HashMap<String, ReviewStatus>,
    pub review_status: Option<ReviewStatus>,
}

/// The branch a retarget leaves behind that is jj-spr's to delete, or `None`
/// where nothing is to be deleted.
///
/// Two ways for the answer to be nothing: a pull request retargeted at the
/// branch it already points at has left nothing, and a base branch jj-spr did
/// not generate was never its to take away — deleting one of those would close
/// whatever else is based on it, and under a linear `spr.baseStrategy` the base
/// of a stacked pull request is the head branch of the pull request below.
///
/// A free function so that the rule has one statement rather than one per
/// caller: [`GitHub::retarget_pull_request`] applies it against GitHub, and the
/// fake GitHub the tests use applies it against a bare repository, so a test
/// asserting that a branch went away is asserting this and not a copy of it.
pub fn base_branch_to_take_away<'a>(
    config: &crate::config::Config,
    new_base: &GitHubBranch,
    old_base: &'a GitHubBranch,
) -> Option<&'a GitHubBranch> {
    (old_base.branch_name() != new_base.branch_name()
        && config.is_synthetic_base_branch(old_base.branch_name()))
    .then_some(old_base)
}

/// An open pull request that sits on top of another one, as far as the base
/// branch it targets goes.
///
/// Taking the pull request below out of the stack — landing it or closing it —
/// makes that base branch obsolete, and under a linear `spr.baseStrategy` also
/// doomed, since it is the head branch of the pull request below.
/// A closed, unmerged pull request and the two branches it names.
///
/// Enough to ask whether it is closed because a branch went missing, and no
/// more: `cleanup` walks every closed pull request in the repository, and
/// fetching each one in full to find the few that are broken would be a request
/// per pull request for a question two branch names answer.
#[derive(Debug, Clone)]
pub struct ClosedPullRequest {
    pub number: u64,
    pub head: GitHubBranch,
    pub base: GitHubBranch,
}

#[derive(Debug, Clone)]
pub struct StackedPullRequest {
    pub number: u64,
    /// The branch the pull request is based on right now.
    pub base: GitHubBranch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewStatus {
    Requested,
    Approved,
    Rejected,
}

/// A pull request to open, as [`GitHub::create_pull_requests`] takes it.
#[derive(Debug, Clone)]
pub struct NewPullRequest<'a> {
    pub message: &'a MessageSectionsMap,
    pub base_ref_name: String,
    pub head_ref_name: String,
    pub draft: bool,
}

#[derive(serde::Serialize, Default, Debug)]
pub struct PullRequestUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<PullRequestState>,
}

impl PullRequestUpdate {
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.body.is_none() && self.base.is_none() && self.state.is_none()
    }

    pub fn update_message(&mut self, pull_request: &PullRequest, message: &MessageSectionsMap) {
        let title = message.get(&MessageSection::Title);
        if title.is_some() && title != Some(&pull_request.title) {
            self.title = title.cloned();
        }

        // The Stack section is generated, so it is not in the local commit
        // message. Carry over whatever the PR already has, or updating the
        // message would drop it.
        let mut message = message.clone();
        if let Some(stack) = pull_request.sections.get(&MessageSection::Stack) {
            message.insert(MessageSection::Stack, stack.clone());
        }

        self.set_body_if_changed(pull_request, &message);
    }

    /// Render `sections` into the body, and stage it if GitHub's differs.
    ///
    /// Compared trimmed: `build_github_body` trims, while the body GitHub hands
    /// back does not — a body authored in the web UI typically carries a
    /// trailing newline, and that alone must not make a PR look modified.
    fn set_body_if_changed(&mut self, pull_request: &PullRequest, sections: &MessageSectionsMap) {
        let body = build_github_body(sections);
        if pull_request.body.as_deref().map(str::trim) != Some(body.as_str()) {
            self.body = Some(body);
        }
    }

    /// Rewrite the body with the Stack section replaced.
    ///
    /// Unlike the message, the stack is generated, so it is kept current
    /// whether or not the user asked to update the message.
    ///
    /// The body is re-rendered from the PR's own parsed sections, so a summary
    /// edited on GitHub survives — but only what the render emits does. Text
    /// the parser bound to a section the PR body does not carry, such as a
    /// `Reviewers:` line typed into it, is dropped.
    ///
    /// This and [`Self::update_message`] each render the body from scratch and
    /// so do not compose: call at most one of them per update.
    pub fn update_stack_section(&mut self, pull_request: &PullRequest, stack: Option<&str>) {
        let mut sections = pull_request.sections.clone();
        match stack {
            Some(stack) => sections.insert(MessageSection::Stack, stack.to_owned()),
            None => sections.remove(&MessageSection::Stack),
        };

        self.set_body_if_changed(pull_request, &sections);
    }
}

#[derive(serde::Serialize, Default, Debug)]
pub struct PullRequestRequestReviewers {
    pub reviewers: Vec<String>,
    pub team_reviewers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestState {
    Open,
    Closed,
}

#[derive(serde::Deserialize, Debug, Clone)]
pub struct UserWithName {
    pub login: String,
    pub name: Option<String>,
    #[serde(default)]
    pub is_collaborator: bool,
}

/// GitHub's verdict on whether a pull request satisfies what its base branch
/// requires: required checks, required reviews, and rules.
///
/// This is deliberately coarser than GitHub's `MergeStateStatus`, which
/// distinguishes several ways of being ready that landing does not care to
/// tell apart. What landing needs to know is only whether something stands in
/// the way — GitHub does not report *which* requirement is unmet in any case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeRequirements {
    /// Something the base branch requires is unmet.
    Unmet,
    /// Nothing required stands in the way.
    Met,
    /// GitHub has not worked out an answer yet, or gave one this build does
    /// not know. Landing waits for it rather than guessing either way.
    Unknown,
}

#[derive(Debug, Clone)]
pub struct PullRequestMergeability {
    pub base: GitHubBranch,
    pub head_oid: git2::Oid,
    pub mergeable: Option<bool>,
    pub merge_requirements: MergeRequirements,
    pub merge_commit: Option<git2::Oid>,
}

impl PullRequestMergeability {
    /// Whether GitHub has settled on a verdict about the base branch's
    /// requirements yet.
    ///
    /// It works this out lazily, and retargeting a pull request sends it back
    /// to undecided, so a caller that means to act on the verdict has to wait
    /// for one to arrive.
    pub fn requirements_known(&self) -> bool {
        self.merge_requirements != MergeRequirements::Unknown
    }

    /// Whether GitHub reports something the base branch requires as unmet.
    ///
    /// False while the verdict is still [`MergeRequirements::Unknown`], so
    /// pair it with [`Self::requirements_known`] rather than reading a `false`
    /// here as permission to merge.
    pub fn requirements_unmet(&self) -> bool {
        self.merge_requirements == MergeRequirements::Unmet
    }
}

/// Read [`MergeRequirements`] off GitHub's `mergeStateStatus`.
///
/// The doubtful case is `BEHIND`, which GitHub gives when the head ref is out
/// of date. That only bars merging when the base branch requires branches to
/// be up to date, and nothing in the response says whether it does. `jj spr
/// list` resolves that doubt towards reporting nothing, because a column that
/// wrongly claims a pull request cannot land is worse than a quiet one. Here
/// the doubt resolves the other way: a land refused in error costs a rebase or
/// a `--force`, while a land allowed in error cannot be taken back.
fn merge_requirements(
    status: &pull_request_mergeability_query::MergeStateStatus,
) -> MergeRequirements {
    use pull_request_mergeability_query::MergeStateStatus as Status;

    match status {
        // Something required is unmet; GitHub does not say what.
        Status::BLOCKED => MergeRequirements::Unmet,
        // A draft is not offered for merging at all.
        Status::DRAFT => MergeRequirements::Unmet,
        // Conflicting. `mergeable` reports this too, and reports it better,
        // but a land must not proceed on it either way.
        Status::DIRTY => MergeRequirements::Unmet,
        // Out of date — see above.
        Status::BEHIND => MergeRequirements::Unmet,
        // Ready. `HAS_HOOKS` is `CLEAN` with pre-receive hooks configured, and
        // `UNSTABLE` is GitHub's word for a failing check that nothing
        // requires — neither stands in the way of a merge.
        Status::CLEAN | Status::HAS_HOOKS | Status::UNSTABLE => MergeRequirements::Met,
        Status::UNKNOWN => MergeRequirements::Unknown,
        // A status this build does not know is not evidence of readiness.
        Status::Other(_) => MergeRequirements::Unknown,
    }
}

/// The merge queue GitHub keeps for one branch.
///
/// Its existence is the whole of what a caller has to know to decide how to
/// land: a branch that has one takes no other kind of merge. The two fields are
/// for saying so to whoever asked — where the queue is, and how long joining
/// the back of it looks like taking.
#[derive(Debug, Clone)]
pub struct MergeQueue {
    pub url: String,
    /// Seconds GitHub estimates a Pull Request queued now would wait, where it
    /// will estimate at all. It gives no answer for an empty queue, or for one
    /// it has not seen enough of to guess from.
    pub next_entry_estimated_time_to_merge: Option<i64>,
}

/// One Pull Request's place in a merge queue.
#[derive(Debug, Clone)]
pub struct MergeQueueEntry {
    /// Where GitHub says the entry sits in the queue, in GitHub's own
    /// numbering. Passed through as given: the API documents the field as "the
    /// position of this entry in the queue" and does not say what it counts
    /// from, so renumbering it would be inventing a fact.
    pub position: i64,
    /// Seconds GitHub estimates this entry will wait, where it will estimate at
    /// all.
    pub estimated_time_to_merge: Option<i64>,
}

/// What has become of a Pull Request that was put in a merge queue.
///
/// The three fields together say which of the three things has happened, and no
/// one of them says it alone. An entry and no merge commit is a Pull Request
/// still waiting. A merge commit is one the queue merged. Neither an entry nor
/// a merge commit means the queue let go of it without merging — its checks
/// failed on the merged result, or somebody took it out — and `state` tells
/// apart a Pull Request that is still open, and so could be queued again, from
/// one that was closed.
#[derive(Debug, Clone)]
pub struct QueuedPullRequest {
    pub state: PullRequestState,
    pub merge_commit: Option<git2::Oid>,
    pub entry: Option<MergeQueueEntry>,
}

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.docs.graphql",
    query_path = "src/gql/pullrequest_query.graphql",
    response_derives = "Debug"
)]
pub struct PullRequestQuery;

/// Make the REST request `attempt` makes through [`pacing::GITHUB`], retrying it
/// while GitHub rate-limits it.
async fn rest<T, Fut>(kind: Kind, attempt: impl Fn() -> Fut) -> octocrab::Result<T>
where
    Fut: std::future::Future<Output = octocrab::Result<T>>,
{
    pacing::GITHUB
        .send(kind, attempt, pacing::octocrab_backoff)
        .await
}

/// The alias the `index`th pull request is asked for under in
/// [`pull_requests_query_text`].
fn pull_request_alias(index: usize) -> String {
    format!("pr{index}")
}

/// A query asking for each of `numbers` under an alias of its own, with exactly
/// the selection [`PullRequestQuery`] makes for one — taken out of that query's
/// text rather than written out again, so that the batched answer deserialises
/// into the type `graphql_client` generated for the single one and the two
/// cannot drift apart.
///
/// The numbers go into the text rather than into variables because GraphQL has
/// no list form of `pullRequest`; they are integers, so there is nothing to
/// escape.
fn pull_requests_query_text(numbers: &[u64]) -> String {
    let selection = pull_request_selection();
    let fields: String = numbers
        .iter()
        .enumerate()
        .map(|(index, number)| {
            format!(
                "    {}: pullRequest(number: {number}) {selection}\n",
                pull_request_alias(index)
            )
        })
        .collect();

    format!(
        "query PullRequestsQuery($name: String!, $owner: String!) {{\n  \
         repository(owner: $owner, name: $name) {{\n{fields}  }}\n}}\n"
    )
}

/// The braced selection set under `pullRequest(number: $number)` in
/// [`PullRequestQuery`]'s text.
fn pull_request_selection() -> &'static str {
    let query = pull_request_query::QUERY;
    let field = query
        .find("pullRequest(number: $number)")
        .expect("PullRequestQuery asks for a pullRequest by number");
    let open = field
        + query[field..]
            .find('{')
            .expect("the pullRequest field has a selection");

    let mut depth = 0;
    for (offset, c) in query[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &query[open..=open + offset];
                }
            }
            _ => (),
        }
    }

    unreachable!("PullRequestQuery's braces balance")
}

/// The alias the `index`th pull request is opened under in
/// [`create_pull_requests_mutation_text`].
fn create_pull_request_alias(index: usize) -> String {
    format!("p{index}")
}

/// A mutation opening `count` pull requests, each from a variable of its own.
///
/// Put together at run time, so `graphql_client` never sees it; the text it
/// comes out as for two pull requests is checked in as
/// `src/gql/create_pull_requests_mutation.graphql`, which `graphql_client`
/// checks against GitHub's schema when the tests compile, and a test holds the
/// two to each other.
fn create_pull_requests_mutation_text(count: usize) -> String {
    let declarations = (0..count)
        .map(|index| {
            format!(
                "${}: CreatePullRequestInput!",
                create_pull_request_alias(index)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let fields: String = (0..count)
        .map(|index| {
            format!(
                "  {a}: createPullRequest(input: ${a}) {{\n    pullRequest {{\n      number\n    }}\n  }}\n",
                a = create_pull_request_alias(index)
            )
        })
        .collect();

    format!("mutation CreatePullRequests({declarations}) {{\n{fields}}}\n")
}

/// How many pull requests one `CreatePullRequests` mutation opens.
///
/// GitHub executes the fields of a mutation one after another, and opening a
/// pull request is slow enough that a long run of them outlasts GitHub's
/// request timeout. A request that times out has still opened the ones it got
/// through, and says nothing about which, so a batch is kept short enough to
/// finish well inside the timeout.
const CREATES_PER_REQUEST: usize = 5;

/// The alias the `index`th branch is looked up under in
/// [`open_pull_requests_by_head_query_text`].
fn head_alias(index: usize) -> String {
    format!("h{index}")
}

/// A query for the open pull request from each of `count` head branches, each
/// named by a variable of its own.
///
/// Built at run time like [`create_pull_requests_mutation_text`], and checked
/// against GitHub's schema the same way, through
/// `src/gql/open_pull_requests_by_head.graphql`.
fn open_pull_requests_by_head_query_text(count: usize) -> String {
    let declarations: String = (0..count)
        .map(|index| format!(", ${}: String!", head_alias(index)))
        .collect();
    let fields: String = (0..count)
        .map(|index| {
            format!(
                "    {a}: pullRequests(headRefName: ${a}, states: [OPEN], first: 1) {{\n      nodes {{\n        number\n      }}\n    }}\n",
                a = head_alias(index)
            )
        })
        .collect();

    format!(
        "query OpenPullRequestsByHead($owner: String!, $name: String!{declarations}) {{\n  repository(owner: $owner, name: $name) {{\n{fields}  }}\n}}\n"
    )
}

/// An error for a GraphQL answer that is not JSON, which is what GitHub sends
/// when it gives up on a request (a timeout, an outage): enough to tell which
/// request it was and to hand GitHub's request id to its support.
fn unreadable_answer(operation: &str, status: u16, request_id: Option<&str>, body: &str) -> String {
    const SHOWN: usize = 300;

    let body: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut shown: String = body.chars().take(SHOWN).collect();
    if shown.len() < body.len() {
        shown.push('…');
    }
    let request_id = request_id
        .map(|id| format!(", request id {id}"))
        .unwrap_or_default();

    format!(
        "GitHub answered {operation} with HTTP {status}{request_id} and a body that is not JSON: {shown}"
    )
}

/// "PR #1" or "PRs #1, #2", for an error about reading them.
fn describe_pull_requests(numbers: &[u64]) -> String {
    let list = numbers
        .iter()
        .map(|number| format!("#{number}"))
        .collect::<Vec<_>>()
        .join(", ");

    if numbers.len() == 1 {
        format!("PR {list}")
    } else {
        format!("PRs {list}")
    }
}

type GitObjectID = String;
// Named for GitHub's `URI` scalar, which is how `graphql_client` looks it up.
#[allow(clippy::upper_case_acronyms)]
type URI = String;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.docs.graphql",
    query_path = "src/gql/pullrequest_mergeability_query.graphql",
    response_derives = "Debug"
)]
pub struct PullRequestMergeabilityQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.docs.graphql",
    query_path = "src/gql/open_pull_request_branches.graphql",
    response_derives = "Debug"
)]
pub struct OpenPullRequestBranchesQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.docs.graphql",
    query_path = "src/gql/closed_pull_requests.graphql",
    response_derives = "Debug"
)]
pub struct ClosedPullRequestsQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.docs.graphql",
    query_path = "src/gql/pull_requests_with_base.graphql",
    response_derives = "Debug"
)]
pub struct PullRequestsWithBaseQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.docs.graphql",
    query_path = "src/gql/merge_queue_query.graphql",
    response_derives = "Debug"
)]
pub struct MergeQueueQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.docs.graphql",
    query_path = "src/gql/enqueue_pull_request_mutation.graphql",
    response_derives = "Debug"
)]
pub struct EnqueuePullRequestMutation;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.docs.graphql",
    query_path = "src/gql/merge_queue_entry_query.graphql",
    response_derives = "Debug"
)]
pub struct MergeQueueEntryQuery;

impl GitHub {
    pub fn new(
        config: crate::config::Config,
        repo_path: PathBuf,
        graphql_client: reqwest::Client,
    ) -> Self {
        Self {
            config,
            repo_path,
            graphql_client,
        }
    }

    pub async fn get_github_user(login: String) -> Result<UserWithName> {
        let route = format!("/users/{login}");

        let route = &route;
        rest(Kind::Read, || async move {
            octocrab::instance()
                .get::<UserWithName, _, _>(route, None::<&()>)
                .await
        })
        .await
        .map_err(Error::from)
    }

    pub async fn get_github_team(
        owner: String,
        team: String,
    ) -> Result<octocrab::models::teams::Team> {
        let (owner, team) = (&owner, &team);
        rest(Kind::Read, || async move {
            octocrab::instance().teams(owner).get(team).await
        })
        .await
        .map_err(Error::from)
    }

    pub async fn get_pull_request(self, number: u64) -> Result<PullRequest> {
        let mut pull_requests = self.get_pull_requests(&[number]).await?;

        Ok(pull_requests
            .pop()
            .expect("one pull request asked for, one answered"))
    }

    /// Pull requests `numbers`, in the order asked for, read in one GraphQL
    /// request and with their branches brought up to date in one fetch.
    ///
    /// The cost of a run is dominated by round trips rather than by what each
    /// one carries, so a run of any length reads what it needs at once rather
    /// than one pull request at a time. Anything not found fails the whole read,
    /// naming the pull request, exactly as reading it alone would have.
    pub async fn get_pull_requests(&self, numbers: &[u64]) -> Result<Vec<PullRequest>> {
        if numbers.is_empty() {
            return Ok(Vec::new());
        }

        let nodes = self.query_pull_requests(numbers).await?;

        let branches = nodes
            .iter()
            .map(|pr| {
                Ok((
                    self.config.new_github_branch_from_ref(&pr.base_ref_name)?,
                    self.config.new_github_branch_from_ref(&pr.head_ref_name)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;

        self.fetch_pull_request_branches(&branches).await;

        // Read back out of the refs the fetch wrote. A ref that cannot be read —
        // a branch deleted from the remote and never fetched — is reported as
        // the zero oid, which is what a closed pull request's repair looks for.
        let repo = git2::Repository::open(&self.repo_path)?;
        let read = |branch: &GitHubBranch| {
            repo.revparse_single(branch.local())
                .map(|object| object.id())
                .unwrap_or(git2::Oid::ZERO_SHA1)
        };

        Ok(nodes
            .into_iter()
            .zip(numbers)
            .zip(branches)
            .map(|((pr, &number), (base, head))| {
                let base_oid = read(&base);
                let head_oid = read(&head);

                self.pull_request_from_node(number, pr, base, head, base_oid, head_oid)
            })
            .collect())
    }

    /// The GraphQL half of [`Self::get_pull_requests`]: one request, each pull
    /// request under an alias of its own, every one asked the same fields
    /// [`PullRequestQuery`] asks for one.
    async fn query_pull_requests(
        &self,
        numbers: &[u64],
    ) -> Result<Vec<pull_request_query::PullRequestQueryRepositoryPullRequest>> {
        #[derive(Deserialize)]
        struct Data {
            repository: Option<
                HashMap<String, Option<pull_request_query::PullRequestQueryRepositoryPullRequest>>,
            >,
        }

        let response: Response<Data> = self
            .post_graphql(
                &pull_requests_query_text(numbers),
                "PullRequestsQuery",
                serde_json::json!({
                    "owner": self.config.owner,
                    "name": self.config.repo,
                }),
            )
            .await?;

        if let Some(errors) = response.errors {
            let error = Err(Error::new(format!(
                "fetching {} failed",
                describe_pull_requests(numbers)
            )));
            return errors
                .into_iter()
                .fold(error, |err, e| err.context(e.to_string()));
        }

        let mut by_alias = response
            .data
            .ok_or_else(|| Error::new("failed to fetch PR"))?
            .repository
            .ok_or_else(|| Error::new("failed to find repository"))?;

        numbers
            .iter()
            .enumerate()
            .map(|(index, number)| {
                by_alias
                    .remove(&pull_request_alias(index))
                    .flatten()
                    .ok_or_else(|| Error::new(format!("failed to find PR #{number}")))
            })
            .collect()
    }

    /// Send a GraphQL document put together at run time, which
    /// `graphql_client::QueryBody` cannot carry: it wants one known at compile
    /// time.
    async fn post_graphql<Data: serde::de::DeserializeOwned>(
        &self,
        query: &str,
        operation_name: &str,
        variables: serde_json::Value,
    ) -> Result<Response<Data>> {
        /// A request that failed, and whether that was GitHub rate-limiting it.
        struct Failed {
            error: Error,
            backoff: Option<pacing::Backoff>,
        }

        impl<E: Into<Error>> From<E> for Failed {
            fn from(error: E) -> Self {
                Failed {
                    error: error.into(),
                    backoff: None,
                }
            }
        }

        let body = serde_json::json!({
            "query": query,
            "operationName": operation_name,
            "variables": variables,
        });
        let kind = if query.trim_start().starts_with("mutation") {
            Kind::Write
        } else {
            Kind::Read
        };
        let (body, client) = (&body, &self.graphql_client);

        pacing::GITHUB
            .send(
                kind,
                || async move {
                    let response = client
                        .post("https://api.github.com/graphql")
                        .json(body)
                        .send()
                        .await?;

                    let header = |name: &str| {
                        response
                            .headers()
                            .get(name)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_string)
                    };
                    let status = response.status().as_u16();
                    let retry_after = header("retry-after");
                    let remaining = header("x-ratelimit-remaining");
                    let reset_in = header("x-ratelimit-reset")
                        .and_then(|reset| reset.parse::<u64>().ok())
                        .map(|reset| {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();
                            std::time::Duration::from_secs(reset.saturating_sub(now))
                        });

                    let request_id = header("x-github-request-id");
                    let text = response.text().await?;
                    let value: serde_json::Value = serde_json::from_str(&text).map_err(|_| {
                        Error::new(unreadable_answer(
                            operation_name,
                            status,
                            request_id.as_deref(),
                            &text,
                        ))
                    })?;

                    // Only a request GitHub turned away as a whole is retried: one
                    // that came back with data is one it acted on, and asking
                    // again could do the same thing twice.
                    if value.get("data").is_none_or(serde_json::Value::is_null) {
                        let messages: Vec<String> = value
                            .get("errors")
                            .and_then(serde_json::Value::as_array)
                            .into_iter()
                            .flatten()
                            .chain(value.get("message").into_iter().map(|_| &value))
                            .filter_map(|error| error.get("message")?.as_str())
                            .map(str::to_string)
                            .collect();

                        if let Some(backoff) = pacing::graphql_backoff(
                            status,
                            retry_after.as_deref(),
                            remaining.as_deref(),
                            reset_in,
                            &messages,
                        ) {
                            return Err(Failed {
                                error: Error::new(format!(
                                    "GitHub rate-limited the request: {}",
                                    messages.join("; ")
                                )),
                                backoff: Some(backoff),
                            });
                        }
                    }

                    Ok(serde_json::from_value(value)?)
                },
                |failed: &Failed| failed.backoff,
            )
            .await
            .map_err(|failed| failed.error)
    }

    /// Bring the local copies of `branches` up to date with the remote, each
    /// pair being a pull request's base and head.
    ///
    /// Forced, because the head and base commits are read back out of the
    /// local refs these write: a fetch that declined to move one because the
    /// remote branch no longer descends from it would leave this reporting a
    /// commit the branch has moved off. That happens whenever something rewrote
    /// the branch — jj-spr itself under `spr.baseStrategy = linear-rebase`, or
    /// GitHub when a stack is merged from its interface — and everything
    /// downstream would then be deciding what to push from history GitHub has
    /// already dropped.
    ///
    /// One fetch for all of them. A fetch is all-or-nothing, though, and a pull
    /// request whose base branch was deleted names a ref the remote no longer
    /// has; where the one fetch fails, each pull request's pair is fetched on
    /// its own, so that one missing branch leaves only its own pull request
    /// unread — which is what a closed pull request's repair goes on.
    async fn fetch_pull_request_branches(&self, branches: &[(GitHubBranch, GitHubBranch)]) {
        let refspecs = |pairs: &[(GitHubBranch, GitHubBranch)]| {
            let mut seen = HashSet::new();
            pairs
                .iter()
                .flat_map(|(base, head)| [head, base])
                .filter(|branch| seen.insert(branch.local().to_string()))
                .map(|branch| format!("+{}:{}", branch.on_github(), branch.local()))
                .collect::<Vec<_>>()
        };

        if self.fetch(&refspecs(branches)).await || branches.len() == 1 {
            return;
        }

        futures::future::join_all(
            branches
                .iter()
                .map(|pair| async move { self.fetch(&refspecs(std::slice::from_ref(pair))).await }),
        )
        .await;
    }

    /// Fetch `refspecs` from the remote, answering whether git succeeded.
    async fn fetch(&self, refspecs: &[String]) -> bool {
        tokio::process::Command::new("git")
            .arg("--git-dir")
            .arg(&self.repo_path)
            .args(["fetch", "--no-write-fetch-head", &self.config.remote_name])
            .args(refspecs)
            .output()
            .await
            .is_ok_and(|output| output.status.success())
    }

    fn pull_request_from_node(
        &self,
        number: u64,
        pr: pull_request_query::PullRequestQueryRepositoryPullRequest,
        base: GitHubBranch,
        head: GitHubBranch,
        base_oid: git2::Oid,
        head_oid: git2::Oid,
    ) -> PullRequest {
        let config = &self.config;

        let mut sections = parse_message(&pr.body, MessageSection::Summary);

        let title = pr.title.trim().to_string();
        sections.insert(
            MessageSection::Title,
            if title.is_empty() {
                String::from("(untitled)")
            } else {
                title
            },
        );

        sections.insert(MessageSection::PullRequest, config.pull_request_url(number));

        let reviewers: HashMap<String, ReviewStatus> = pr
            .latest_opinionated_reviews
            .iter()
            .flat_map(|all_reviews| &all_reviews.nodes)
            .flatten()
            .flatten()
            .flat_map(|review| {
                let user_name = review.author.as_ref()?.login.clone();
                let status = match review.state {
                    pull_request_query::PullRequestReviewState::APPROVED => ReviewStatus::Approved,
                    pull_request_query::PullRequestReviewState::CHANGES_REQUESTED => {
                        ReviewStatus::Rejected
                    }
                    _ => ReviewStatus::Requested,
                };
                Some((user_name, status))
            })
            .collect();

        let review_status = match pr.review_decision {
            Some(pull_request_query::PullRequestReviewDecision::APPROVED) => {
                Some(ReviewStatus::Approved)
            }
            Some(pull_request_query::PullRequestReviewDecision::CHANGES_REQUESTED) => {
                Some(ReviewStatus::Rejected)
            }
            Some(pull_request_query::PullRequestReviewDecision::REVIEW_REQUIRED) => {
                Some(ReviewStatus::Requested)
            }
            _ => None,
        };

        let requested_reviewers: Vec<String> = pr.review_requests
            .iter()
            .flat_map(|x| &x.nodes)
            .flatten()
            .flatten()
            .flat_map(|x| &x.requested_reviewer)
            .flat_map(|reviewer| {
              type UserType = pull_request_query::PullRequestQueryRepositoryPullRequestReviewRequestsNodesRequestedReviewer;
              match reviewer {
                UserType::User(user) => Some(user.login.clone()),
                UserType::Team(team) => Some(format!("#{}", team.slug)),
                _ => None,
              }
            })
            .chain(reviewers.keys().cloned())
            .collect::<HashSet<String>>() // de-duplicate
            .into_iter()
            .collect();

        sections.insert(
            MessageSection::Reviewers,
            requested_reviewers.iter().fold(String::new(), |out, slug| {
                if out.is_empty() {
                    slug.to_string()
                } else {
                    format!("{}, {}", out, slug)
                }
            }),
        );

        if review_status == Some(ReviewStatus::Approved) {
            sections.insert(
                MessageSection::ReviewedBy,
                reviewers
                    .iter()
                    .filter_map(|(k, v)| {
                        if v == &ReviewStatus::Approved {
                            Some(k)
                        } else {
                            None
                        }
                    })
                    .fold(String::new(), |out, slug| {
                        if out.is_empty() {
                            slug.to_string()
                        } else {
                            format!("{}, {}", out, slug)
                        }
                    }),
            );
        }

        PullRequest {
            number: pr.number as u64,
            node_id: pr.id,
            state: match pr.state {
                pull_request_query::PullRequestState::OPEN => PullRequestState::Open,
                _ => PullRequestState::Closed,
            },
            title: pr.title,
            body: Some(pr.body),
            sections,
            base,
            head,
            is_cross_repository: pr.is_cross_repository,
            base_oid,
            head_oid,
            reviewers,
            review_status,
            merge_commit: pr
                .merge_commit
                .and_then(|sha| git2::Oid::from_str(&sha.oid).ok()),
        }
    }

    pub async fn create_pull_request(
        &self,
        message: &MessageSectionsMap,
        base_ref_name: String,
        head_ref_name: String,
        draft: bool,
    ) -> Result<u64> {
        let number = octocrab::instance()
            .pulls(self.config.owner.clone(), self.config.repo.clone())
            .create(
                message
                    .get(&MessageSection::Title)
                    .unwrap_or(&String::new()),
                head_ref_name,
                base_ref_name,
            )
            .body(build_github_body(message))
            .draft(Some(draft))
            .send()
            .await?
            .number;

        Ok(number)
    }

    /// Open every one of `new`, answering with each one's number or why it
    /// was not opened, in the order given.
    ///
    /// One GraphQL document per [`CREATES_PER_REQUEST`] pull requests, sent one
    /// after another, with a `createPullRequest` per pull request. The
    /// fields of a mutation are executed one after another, in the order they
    /// are written, so the pull requests are numbered in the order given —
    /// bottom of a stack first — just as opening them one at a time did. A
    /// field that fails does not stop the ones after it, which is why the
    /// answer is one result per pull request: one that was opened has to be
    /// recorded locally even when its neighbour was refused, or the next run
    /// would open it again.
    pub async fn create_pull_requests(
        &self,
        new: &[NewPullRequest<'_>],
    ) -> Result<Vec<Result<u64>>> {
        if new.is_empty() {
            return Ok(Vec::new());
        }

        #[derive(Deserialize)]
        struct RepositoryData {
            repository: Option<RepositoryId>,
        }
        #[derive(Deserialize)]
        struct RepositoryId {
            id: String,
        }

        let repository: Response<RepositoryData> = self
            .post_graphql(
                "query RepositoryId($owner: String!, $name: String!) { \
                 repository(owner: $owner, name: $name) { id } }",
                "RepositoryId",
                serde_json::json!({
                    "owner": self.config.owner,
                    "name": self.config.repo,
                }),
            )
            .await?;
        let repository_id = repository
            .data
            .and_then(|data| data.repository)
            .ok_or_else(|| Error::new("failed to find repository"))?
            .id;

        let mut answers = Vec::with_capacity(new.len());
        for batch in new.chunks(CREATES_PER_REQUEST) {
            // A batch GitHub failed as a whole may still have opened some of
            // its pull requests; the caller finds out which by head branch.
            match self.create_pull_requests_batch(&repository_id, batch).await {
                Ok(batch_answers) => answers.extend(batch_answers),
                Err(error) => answers.extend(batch.iter().map(|_| Err(error.clone()))),
            }
        }

        Ok(answers)
    }

    /// One `CreatePullRequests` mutation for every one of `new`.
    async fn create_pull_requests_batch(
        &self,
        repository_id: &str,
        new: &[NewPullRequest<'_>],
    ) -> Result<Vec<Result<u64>>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Created {
            pull_request: Option<Number>,
        }
        #[derive(Deserialize)]
        struct Number {
            number: u64,
        }

        let alias = create_pull_request_alias;
        let variables: serde_json::Map<String, serde_json::Value> = new
            .iter()
            .enumerate()
            .map(|(index, pull_request)| {
                (
                    alias(index),
                    serde_json::json!({
                        "repositoryId": repository_id,
                        "baseRefName": pull_request.base_ref_name,
                        "headRefName": pull_request.head_ref_name,
                        "title": pull_request
                            .message
                            .get(&MessageSection::Title)
                            .map(|title| &title[..])
                            .unwrap_or(""),
                        "body": build_github_body(pull_request.message),
                        "draft": pull_request.draft,
                    }),
                )
            })
            .collect();

        let response: Response<HashMap<String, Option<Created>>> = self
            .post_graphql(
                &create_pull_requests_mutation_text(new.len()),
                "CreatePullRequests",
                serde_json::Value::Object(variables),
            )
            .await?;

        let mut created = response.data.unwrap_or_default();
        let errors = response.errors.unwrap_or_default();

        Ok(new
            .iter()
            .enumerate()
            .map(|(index, pull_request)| {
                let alias = alias(index);

                if let Some(number) = created
                    .remove(&alias)
                    .flatten()
                    .and_then(|created| created.pull_request)
                {
                    return Ok(number.number);
                }

                // An error GitHub did not place against any one field is about
                // the request as a whole, and so about this pull request too.
                let reasons: Vec<String> = errors
                    .iter()
                    .filter(|error| match error.path.as_deref() {
                        Some([graphql_client::PathFragment::Key(key), ..]) => *key == alias,
                        _ => true,
                    })
                    .map(|error| error.message.clone())
                    .collect();

                let mut error = Error::new(format!(
                    "opening a pull request for {} failed",
                    pull_request.head_ref_name
                ));
                for reason in reasons {
                    error.push(reason);
                }

                Err(error)
            })
            .collect())
    }

    /// The open pull request from each of `heads` that has one, in one
    /// request, keyed by head branch.
    pub async fn get_open_pull_requests_by_head(
        &self,
        heads: &[String],
    ) -> Result<HashMap<String, u64>> {
        if heads.is_empty() {
            return Ok(HashMap::new());
        }

        #[derive(Deserialize)]
        struct Data {
            repository: Option<HashMap<String, Connection>>,
        }
        #[derive(Deserialize)]
        struct Connection {
            nodes: Vec<Option<Number>>,
        }
        #[derive(Deserialize)]
        struct Number {
            number: u64,
        }

        let mut variables = serde_json::Map::new();
        variables.insert("owner".into(), self.config.owner.clone().into());
        variables.insert("name".into(), self.config.repo.clone().into());
        for (index, head) in heads.iter().enumerate() {
            variables.insert(head_alias(index), head.clone().into());
        }

        let response: Response<Data> = self
            .post_graphql(
                &open_pull_requests_by_head_query_text(heads.len()),
                "OpenPullRequestsByHead",
                serde_json::Value::Object(variables),
            )
            .await?;
        let mut found = response
            .data
            .and_then(|data| data.repository)
            .ok_or_else(|| {
                let mut error = Error::new("looking up pull requests by branch failed");
                for error_message in response.errors.into_iter().flatten() {
                    error.push(error_message.message);
                }
                error
            })?;

        Ok(heads
            .iter()
            .enumerate()
            .filter_map(|(index, head)| {
                let number = found
                    .remove(&head_alias(index))?
                    .nodes
                    .into_iter()
                    .flatten()
                    .next()?
                    .number;
                Some((head.clone(), number))
            })
            .collect())
    }

    pub async fn update_pull_request(&self, number: u64, updates: PullRequestUpdate) -> Result<()> {
        let route = format!(
            "/repos/{}/{}/pulls/{}",
            self.config.owner, self.config.repo, number
        );

        let (route, updates) = (&route, &updates);
        rest(Kind::Write, || async move {
            octocrab::instance()
                .patch::<octocrab::models::pulls::PullRequest, _, _>(route, Some(updates))
                .await
        })
        .await?;

        Ok(())
    }

    /// Set the base branch of pull request `number`, and report the base branch
    /// GitHub has for it afterwards.
    ///
    /// GitHub answers the request with the updated pull request, so the caller
    /// learns whether the change landed without asking again.
    async fn set_pull_request_base(
        &self,
        number: u64,
        base_branch: &GitHubBranch,
    ) -> Result<GitHubBranch> {
        let route = format!(
            "/repos/{}/{}/pulls/{}",
            self.config.owner, self.config.repo, number
        );
        let update = PullRequestUpdate {
            base: Some(base_branch.branch_name().to_string()),
            ..Default::default()
        };
        let (route, update) = (&route, &update);
        let updated = rest(Kind::Write, || async move {
            octocrab::instance()
                .patch::<octocrab::models::pulls::PullRequest, _, _>(route, Some(update))
                .await
        })
        .await?;

        self.config
            .new_github_branch_from_ref(&updated.base.ref_field)
    }

    /// Point pull request `number` at `new_base` and delete `old_base`, the
    /// base branch it targeted until now.
    ///
    /// GitHub closes a pull request whose base branch is deleted, so the branch
    /// only goes away once GitHub has confirmed the retargeting. Only a base
    /// branch jj-spr generated for this purpose is deleted: any other is either
    /// a branch someone wants to keep, or — under a linear `spr.baseStrategy` —
    /// the head branch of the pull request below, and deleting that would close
    /// *it*.
    ///
    /// Returns whether the old base branch was deleted from the remote.
    pub async fn retarget_pull_request(
        &self,
        number: u64,
        new_base: &GitHubBranch,
        old_base: &GitHubBranch,
    ) -> Result<bool> {
        let updated_base = self.set_pull_request_base(number, new_base).await?;

        if updated_base.branch_name() != new_base.branch_name() {
            return Err(Error::new(format!(
                "GitHub reports Pull Request #{number} targets '{}', not '{}'",
                updated_base.branch_name(),
                new_base.branch_name()
            )));
        }

        match base_branch_to_take_away(&self.config, new_base, old_base) {
            Some(old_base) => self.delete_remote_branch(old_base).await,
            None => Ok(false),
        }
    }

    /// Squash-merge pull request `number`, and hand back the commit it landed as.
    ///
    /// `head_oid` is a lease: GitHub merges only if that is still the head, so a
    /// pull request somebody pushed to since this land looked at it is refused
    /// rather than merged unseen. That is the difference from
    /// [`Self::merge_pull_request_async`], which accepts the field and ignores it.
    ///
    /// Squash, and only squash — the account of why the other two merge methods
    /// are not offered is at the call site in `commands::land`, next to what they
    /// did to a stacked pull request when they were tried.
    ///
    /// Here rather than at that call site because it was the one place in the
    /// crate reaching for `octocrab` from outside this module, which is also what
    /// made it the one call a test could not stand in for.
    pub async fn merge_pull_request(
        &self,
        number: u64,
        title: String,
        message: String,
        head_oid: git2::Oid,
    ) -> Result<Option<git2::Oid>> {
        let merge = octocrab::instance()
            .pulls(&self.config.owner, &self.config.repo)
            .merge(number)
            .method(octocrab::params::pulls::MergeMethod::Squash)
            .title(title)
            .message(message)
            .sha(format!("{head_oid}"))
            .send()
            .await
            .convert()
            .context(format!("squash-merging PR #{number} (head {head_oid})"))?;

        if !merge.merged {
            return Err(Error::new(format!(
                "GitHub Pull Request merge failed: {}",
                merge.message.unwrap_or_default()
            )));
        }

        Ok(merge
            .sha
            .as_deref()
            .and_then(|sha| git2::Oid::from_str(sha).ok()))
    }

    /// [`Self::retarget_pull_request`] to the master branch.
    pub async fn retarget_to_master_branch(
        &self,
        number: u64,
        old_base: &GitHubBranch,
    ) -> Result<bool> {
        self.retarget_pull_request(number, &self.config.master_ref, old_base)
            .await
    }

    /// Reopen pull request `number`.
    ///
    /// Sends `state` and nothing else, which is not fussiness: an update
    /// carrying a `base` is refused outright while a stack holds the pull
    /// request (`GitHubRule::StackLocksBaseRefs`), and refused again while the
    /// pull request is closed (`GitHubRule::AClosedPullRequestsBaseCannotMove`),
    /// so a reopen that took the opportunity to fix the base as well would fail
    /// for both reasons at once and reopen nothing.
    ///
    /// Both refs the pull request names have to be on the remote before this
    /// will do anything — `GitHubRule::ReopeningNeedsTheRefsBack`. See
    /// [`crate::reopen`], which is what puts them back.
    pub async fn reopen_pull_request(&self, number: u64) -> Result<()> {
        self.update_pull_request(
            number,
            PullRequestUpdate {
                state: Some(PullRequestState::Open),
                ..Default::default()
            },
        )
        .await
    }

    /// Whether the remote has `branch`.
    ///
    /// Asked of the remote rather than of a remote-tracking ref, because the
    /// question is only ever asked about a branch something is suspected to have
    /// deleted, and a remote-tracking ref is exactly what goes on claiming such
    /// a branch is there.
    pub async fn remote_branch_exists(&self, branch: &GitHubBranch) -> Result<bool> {
        let output = tokio::process::Command::new("git")
            .arg("--git-dir")
            .arg(&self.repo_path)
            .arg("ls-remote")
            .arg("--exit-code")
            .arg("--heads")
            .arg("--")
            .arg(&self.config.remote_name)
            .arg(branch.on_github())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .await?;

        Ok(output.status.success())
    }

    /// Put `branch` on the remote at `oid`.
    ///
    /// Not a force push: this is for a branch that is not supposed to be there,
    /// so one that turns out to be there is somebody else's and the push failing
    /// is the right answer.
    pub async fn create_remote_branch(&self, branch: &GitHubBranch, oid: git2::Oid) -> Result<()> {
        let output = tokio::process::Command::new("git")
            .arg("--git-dir")
            .arg(&self.repo_path)
            .arg("push")
            .arg("--no-verify")
            .arg("--")
            .arg(&self.config.remote_name)
            .arg(format!("{}:{}", oid, branch.on_github()))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .await?;

        if !output.status.success() {
            return Err(Error::new(format!(
                "Could not create {} on {}: {}",
                branch.branch_name(),
                self.config.remote_name,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }

        Ok(())
    }

    /// Delete `branch` from the remote, reporting whether the remote had it.
    ///
    /// A failure here is not an error: the branch may have been deleted
    /// already, either by someone else or by GitHub itself.
    pub async fn delete_remote_branch(&self, branch: &GitHubBranch) -> Result<bool> {
        let output = tokio::process::Command::new("git")
            .arg("--git-dir")
            .arg(&self.repo_path)
            .arg("push")
            .arg("--no-verify")
            .arg("--delete")
            .arg("--")
            .arg(&self.config.remote_name)
            .arg(branch.on_github())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .await?;

        Ok(output.status.success())
    }

    pub async fn request_reviewers(
        &self,
        number: u64,
        reviewers: PullRequestRequestReviewers,
    ) -> Result<()> {
        #[derive(Deserialize)]
        struct Ignore {}
        let route = format!(
            "/repos/{}/{}/pulls/{}/requested_reviewers",
            self.config.owner, self.config.repo, number
        );
        let (route, reviewers) = (&route, &reviewers);
        let _: Ignore = rest(Kind::Write, || async move {
            octocrab::instance().post(route, Some(reviewers)).await
        })
        .await?;

        Ok(())
    }

    pub async fn get_pull_request_mergeability(
        &self,
        number: u64,
    ) -> Result<PullRequestMergeability> {
        let variables = pull_request_mergeability_query::Variables {
            name: self.config.repo.clone(),
            owner: self.config.owner.clone(),
            number: number as i64,
        };
        let request_body = PullRequestMergeabilityQuery::build_query(variables);
        let res = self
            .graphql_client
            .post("https://api.github.com/graphql")
            .json(&request_body)
            .send()
            .await?;
        let response_body: Response<pull_request_mergeability_query::ResponseData> =
            res.json().await?;

        if let Some(errors) = response_body.errors {
            let error = Err(Error::new(format!(
                "querying PR #{number} mergeability failed"
            )));
            return errors
                .into_iter()
                .fold(error, |err, e| err.context(e.to_string()));
        }

        let pr = response_body
            .data
            .ok_or_else(|| Error::new("failed to fetch PR"))?
            .repository
            .ok_or_else(|| Error::new("failed to find repository"))?
            .pull_request
            .ok_or_else(|| Error::new("failed to find PR"))?;

        Ok::<_, Error>(PullRequestMergeability {
            base: self.config.new_github_branch_from_ref(&pr.base_ref_name)?,
            head_oid: git2::Oid::from_str(&pr.head_ref_oid)?,
            mergeable: match pr.mergeable {
                pull_request_mergeability_query::MergeableState::CONFLICTING => Some(false),
                pull_request_mergeability_query::MergeableState::MERGEABLE => Some(true),
                pull_request_mergeability_query::MergeableState::UNKNOWN => None,
                _ => None,
            },
            merge_requirements: merge_requirements(&pr.merge_state_status),
            merge_commit: pr
                .merge_commit
                .and_then(|sha| git2::Oid::from_str(&sha.oid).ok()),
        })
    }

    /// The open pull requests GitHub has based on `base`.
    ///
    /// This sees pull requests the local repository cannot — see
    /// [`crate::stacked`] for why that matters before a branch is deleted.
    pub async fn get_pull_requests_with_base(
        &self,
        base: &GitHubBranch,
    ) -> Result<Vec<StackedPullRequest>> {
        let mut pull_requests = Vec::new();
        let mut after: Option<String> = None;

        loop {
            let variables = pull_requests_with_base_query::Variables {
                owner: self.config.owner.clone(),
                name: self.config.repo.clone(),
                base_ref_name: base.branch_name().to_string(),
                first: 100,
                after: after.clone(),
            };
            let request_body = PullRequestsWithBaseQuery::build_query(variables);
            let res = self
                .graphql_client
                .post("https://api.github.com/graphql")
                .json(&request_body)
                .send()
                .await?;
            let response_body: Response<pull_requests_with_base_query::ResponseData> =
                res.json().await?;

            if let Some(errors) = response_body.errors {
                let error = Err(Error::new(format!(
                    "fetching the open Pull Requests based on '{}' failed",
                    base.branch_name()
                )));
                return errors
                    .into_iter()
                    .fold(error, |err, e| err.context(e.to_string()));
            }

            let prs = response_body
                .data
                .ok_or_else(|| {
                    Error::new(format!(
                        "failed to fetch the open PRs based on '{}'",
                        base.branch_name()
                    ))
                })?
                .repository
                .ok_or_else(|| Error::new("failed to find repository"))?
                .pull_requests;

            if let Some(nodes) = prs.nodes {
                for node in nodes.into_iter().flatten() {
                    pull_requests.push(StackedPullRequest {
                        number: node.number as u64,
                        base: self
                            .config
                            .new_github_branch_from_ref(&node.base_ref_name)?,
                    });
                }
            }

            if prs.page_info.has_next_page {
                after = prs.page_info.end_cursor;
            } else {
                break;
            }
        }

        Ok(pull_requests)
    }

    /// The merge queue GitHub keeps for `branch_name`, or `None` where it keeps
    /// none.
    ///
    /// `None` is the ordinary answer and not a failure: most branches have no
    /// merge queue, and GitHub says so by returning null for the queue rather
    /// than by refusing the question. A repository jj-spr cannot see at all
    /// still fails, because that is a different thing from a branch without a
    /// queue and a caller reading `None` as "merge it directly" must not be
    /// told it by a lookup that never reached GitHub.
    pub async fn get_merge_queue(&self, branch_name: &str) -> Result<Option<MergeQueue>> {
        let variables = merge_queue_query::Variables {
            name: self.config.repo.clone(),
            owner: self.config.owner.clone(),
            branch: branch_name.to_string(),
        };
        let request_body = MergeQueueQuery::build_query(variables);
        let res = self
            .graphql_client
            .post("https://api.github.com/graphql")
            .json(&request_body)
            .send()
            .await?;
        let response_body: Response<merge_queue_query::ResponseData> = res.json().await?;

        if let Some(errors) = response_body.errors {
            let error = Err(Error::new(format!(
                "querying the merge queue of branch '{branch_name}' failed"
            )));
            return errors
                .into_iter()
                .fold(error, |err, e| err.context(e.to_string()));
        }

        let merge_queue = response_body
            .data
            .ok_or_else(|| Error::new("failed to fetch the merge queue"))?
            .repository
            .ok_or_else(|| Error::new("failed to find repository"))?
            .merge_queue;

        Ok(merge_queue.map(|queue| MergeQueue {
            url: queue.url,
            next_entry_estimated_time_to_merge: queue.next_entry_estimated_time_to_merge,
        }))
    }

    /// Put the Pull Request `node_id` names in the merge queue of its base
    /// branch, and hand back the entry GitHub made for it.
    ///
    /// `head_oid` is the commit this enqueue is about. GitHub refuses the
    /// enqueue where the Pull Request has moved on from it, which is what makes
    /// this safe to ask for on the strength of a mergeability verdict taken a
    /// moment earlier: the queue merges later, on its own schedule, so a push
    /// that arrives in between would otherwise be queued by a land that never
    /// looked at it.
    pub async fn enqueue_pull_request(
        &self,
        node_id: &str,
        head_oid: git2::Oid,
    ) -> Result<MergeQueueEntry> {
        let variables = enqueue_pull_request_mutation::Variables {
            pull_request_id: node_id.to_string(),
            expected_head_oid: format!("{}", head_oid),
        };
        let request_body = EnqueuePullRequestMutation::build_query(variables);
        let res = self
            .graphql_client
            .post("https://api.github.com/graphql")
            .json(&request_body)
            .send()
            .await?;
        let response_body: Response<enqueue_pull_request_mutation::ResponseData> =
            res.json().await?;

        if let Some(errors) = response_body.errors {
            let error = Err(Error::new(
                "adding the Pull Request to the merge queue failed",
            ));
            return errors
                .into_iter()
                .fold(error, |err, e| err.context(e.to_string()));
        }

        // GitHub answers a successful mutation with the entry it made. An
        // answer without one means the mutation reported no error and did
        // nothing, which is not something to report as queued.
        response_body
            .data
            .and_then(|data| data.enqueue_pull_request)
            .and_then(|payload| payload.merge_queue_entry)
            .map(|entry| MergeQueueEntry {
                position: entry.position,
                estimated_time_to_merge: entry.estimated_time_to_merge,
            })
            .ok_or_else(|| {
                Error::new("GitHub did not say the Pull Request was added to the merge queue")
            })
    }

    /// Where Pull Request `number` has got to in the merge queue it was put in.
    ///
    /// Asked repeatedly by a land that waits, so it fetches what tells the
    /// three outcomes apart and nothing else.
    pub async fn get_queued_pull_request(&self, number: u64) -> Result<QueuedPullRequest> {
        let variables = merge_queue_entry_query::Variables {
            name: self.config.repo.clone(),
            owner: self.config.owner.clone(),
            number: number as i64,
        };
        let request_body = MergeQueueEntryQuery::build_query(variables);
        let res = self
            .graphql_client
            .post("https://api.github.com/graphql")
            .json(&request_body)
            .send()
            .await?;
        let response_body: Response<merge_queue_entry_query::ResponseData> = res.json().await?;

        if let Some(errors) = response_body.errors {
            let error = Err(Error::new(format!(
                "querying PR #{number} in the merge queue failed"
            )));
            return errors
                .into_iter()
                .fold(error, |err, e| err.context(e.to_string()));
        }

        let pr = response_body
            .data
            .ok_or_else(|| Error::new("failed to fetch PR"))?
            .repository
            .ok_or_else(|| Error::new("failed to find repository"))?
            .pull_request
            .ok_or_else(|| Error::new("failed to find PR"))?;

        Ok(QueuedPullRequest {
            state: match pr.state {
                merge_queue_entry_query::PullRequestState::OPEN => PullRequestState::Open,
                _ => PullRequestState::Closed,
            },
            merge_commit: pr
                .merge_commit
                .and_then(|sha| git2::Oid::from_str(&sha.oid).ok()),
            entry: pr.merge_queue_entry.map(|entry| MergeQueueEntry {
                position: entry.position,
                estimated_time_to_merge: entry.estimated_time_to_merge,
            }),
        })
    }

    /// Every closed, unmerged pull request in the repository, with the branches
    /// it names.
    ///
    /// `CLOSED` is not `MERGED`: GraphQL keeps them apart, where the REST API
    /// reports both as `closed` and leaves `merged_at` to tell them apart. So
    /// nothing here has been merged, and every one of them is a pull request
    /// somebody either closed or lost.
    pub async fn get_closed_pull_requests(&self) -> Result<Vec<ClosedPullRequest>> {
        let mut closed = Vec::new();
        let mut after: Option<String> = None;

        loop {
            let variables = closed_pull_requests_query::Variables {
                owner: self.config.owner.clone(),
                name: self.config.repo.clone(),
                first: 100,
                after: after.clone(),
            };
            let request_body = ClosedPullRequestsQuery::build_query(variables);
            let res = self
                .graphql_client
                .post("https://api.github.com/graphql")
                .json(&request_body)
                .send()
                .await?;
            let response_body: Response<closed_pull_requests_query::ResponseData> =
                res.json().await?;

            if let Some(errors) = response_body.errors {
                let error = Err(Error::new(
                    "fetching closed Pull Requests failed".to_string(),
                ));
                return errors
                    .into_iter()
                    .fold(error, |err, e| err.context(e.to_string()));
            }

            let prs = response_body
                .data
                .ok_or_else(|| Error::new("failed to fetch closed Pull Requests"))?
                .repository
                .ok_or_else(|| Error::new("failed to find repository"))?
                .pull_requests;

            if let Some(nodes) = prs.nodes {
                for node in nodes.into_iter().flatten() {
                    closed.push(ClosedPullRequest {
                        number: node.number as u64,
                        head: self.config.new_github_branch(&node.head_ref_name),
                        base: self.config.new_github_branch(&node.base_ref_name),
                    });
                }
            }

            if prs.page_info.has_next_page {
                after = prs.page_info.end_cursor;
            } else {
                break;
            }
        }

        Ok(closed)
    }

    pub async fn get_open_pr_branch_names(&self) -> Result<HashSet<String>> {
        let mut branch_names = HashSet::new();
        let mut after: Option<String> = None;

        loop {
            let variables = open_pull_request_branches_query::Variables {
                owner: self.config.owner.clone(),
                name: self.config.repo.clone(),
                first: 100,
                after: after.clone(),
            };
            let request_body = OpenPullRequestBranchesQuery::build_query(variables);
            let res = self
                .graphql_client
                .post("https://api.github.com/graphql")
                .json(&request_body)
                .send()
                .await?;
            let response_body: Response<open_pull_request_branches_query::ResponseData> =
                res.json().await?;

            if let Some(errors) = response_body.errors {
                let error = Err(Error::new("fetching open PR branches failed".to_string()));
                return errors
                    .into_iter()
                    .fold(error, |err, e| err.context(e.to_string()));
            }

            let prs = response_body
                .data
                .ok_or_else(|| Error::new("failed to fetch open PRs"))?
                .repository
                .ok_or_else(|| Error::new("failed to find repository"))?
                .pull_requests;

            if let Some(nodes) = prs.nodes {
                for node in nodes.into_iter().flatten() {
                    branch_names.insert(node.head_ref_name);
                    branch_names.insert(node.base_ref_name);
                }
            }

            if prs.page_info.has_next_page {
                after = prs.page_info.end_cursor;
            } else {
                break;
            }
        }

        Ok(branch_names)
    }
}

#[derive(Debug, Clone)]
pub struct GitHubBranch {
    ref_on_github: String,
    ref_local: String,
    is_master_branch: bool,
}

impl GitHubBranch {
    pub fn new_from_ref(ghref: &str, remote_name: &str, master_branch_name: &str) -> Result<Self> {
        let ref_on_github = if ghref.starts_with("refs/heads/") {
            ghref.to_string()
        } else if ghref.starts_with("refs/") {
            return Err(Error::new(format!(
                "Ref '{ghref}' does not refer to a branch"
            )));
        } else {
            format!("refs/heads/{ghref}")
        };

        // The branch name is `ref_on_github` with the `refs/heads/` prefix
        // (length 11) removed
        let branch_name = &ref_on_github[11..];
        let ref_local = format!("refs/remotes/{remote_name}/{branch_name}");
        let is_master_branch = branch_name == master_branch_name;

        Ok(Self {
            ref_on_github,
            ref_local,
            is_master_branch,
        })
    }

    pub fn new_from_branch_name(
        branch_name: &str,
        remote_name: &str,
        master_branch_name: &str,
    ) -> Self {
        Self {
            ref_on_github: format!("refs/heads/{branch_name}"),
            ref_local: format!("refs/remotes/{remote_name}/{branch_name}"),
            is_master_branch: branch_name == master_branch_name,
        }
    }

    pub fn on_github(&self) -> &str {
        &self.ref_on_github
    }

    pub fn local(&self) -> &str {
        &self.ref_local
    }

    pub fn is_master_branch(&self) -> bool {
        self.is_master_branch
    }

    pub fn branch_name(&self) -> &str {
        // The branch name is `ref_on_github` with the `refs/heads/` prefix
        // (length 11) removed
        &self.ref_on_github[11..]
    }
}

#[cfg(test)]
mod tests {
    // Note this useful idiom: importing names from outer (for mod tests) scope.
    use super::*;
    use crate::message::{build_commit_message, build_stack_section};

    /// Checked against GitHub's schema by `graphql_client` when the tests
    /// compile, which is the only check the run-time text gets short of
    /// GitHub itself.
    #[derive(GraphQLQuery)]
    #[graphql(
        schema_path = "src/gql/schema.docs.graphql",
        query_path = "src/gql/create_pull_requests_mutation.graphql",
        response_derives = "Debug"
    )]
    // Never built: only the derive's compile-time check and its `QUERY` are
    // wanted.
    #[allow(dead_code)]
    struct CreatePullRequests;

    /// See [`CreatePullRequests`].
    #[derive(GraphQLQuery)]
    #[graphql(
        schema_path = "src/gql/schema.docs.graphql",
        query_path = "src/gql/open_pull_requests_by_head.graphql",
        response_derives = "Debug"
    )]
    #[allow(dead_code)]
    struct OpenPullRequestsByHead;

    #[test]
    fn the_query_finding_pull_requests_by_branch_is_the_one_checked_against_the_schema() {
        assert_eq!(
            open_pull_requests_by_head_query_text(2),
            open_pull_requests_by_head::QUERY
        );
    }

    #[test]
    fn an_answer_that_is_not_json_names_the_request_and_shows_the_start_of_the_body() {
        let body = format!("<html>\n  <body>{}</body></html>", "x".repeat(1000));
        let error = unreadable_answer("CreatePullRequests", 502, Some("ABCD:1234"), &body);

        assert!(error.starts_with(
            "GitHub answered CreatePullRequests with HTTP 502, request id ABCD:1234 \
             and a body that is not JSON: <html> <body>xxx"
        ));
        assert!(error.ends_with('…') && error.len() < 500, "{error}");
        assert!(!unreadable_answer("Q", 200, None, "").contains("request id"));
    }

    #[test]
    fn the_mutation_opening_pull_requests_is_the_one_checked_against_the_schema() {
        assert_eq!(
            create_pull_requests_mutation_text(2),
            create_pull_requests::QUERY
        );
    }

    #[test]
    fn the_batched_query_asks_each_pull_request_what_the_single_one_does() {
        let selection = pull_request_selection();
        let query = pull_requests_query_text(&[7, 42]);

        assert!(selection.starts_with('{') && selection.ends_with('}'));
        assert!(selection.contains("headRefName") && selection.contains("reviewRequests"));
        assert!(
            query.contains(&format!("pr0: pullRequest(number: 7) {selection}")),
            "{query}"
        );
        assert!(
            query.contains(&format!("pr1: pullRequest(number: 42) {selection}")),
            "{query}"
        );
        assert_eq!(
            query.matches('{').count(),
            query.matches('}').count(),
            "{query}"
        );
    }

    fn stack_text() -> String {
        build_stack_section(&[121, 122], 122).unwrap()
    }

    /// A body as our own renderer would write it, so tests do not re-type how
    /// the stack section is delimited.
    fn body_with_stack(summary: &str, stack: &str) -> String {
        let mut sections = message(summary);
        sections.insert(MessageSection::Stack, stack.to_owned());
        build_github_body(&sections)
    }

    /// A PR as GitHub would hand it back: the body parsed into sections at the
    /// boundary, the way `get_pull_request` does. The Title and Pull Request
    /// sections it also inserts are not needed here.
    fn pull_request(body: &str) -> PullRequest {
        PullRequest {
            number: 122,
            node_id: "PR_node".to_string(),
            state: PullRequestState::Open,
            title: "a title".to_string(),
            body: Some(body.to_string()),
            sections: parse_message(body, MessageSection::Summary),
            base: GitHubBranch::new_from_branch_name("main", "origin", "main"),
            head: GitHubBranch::new_from_branch_name("spr/a-title", "origin", "main"),
            is_cross_repository: false,
            base_oid: git2::Oid::ZERO_SHA1,
            head_oid: git2::Oid::ZERO_SHA1,
            merge_commit: None,
            reviewers: HashMap::new(),
            review_status: None,
        }
    }

    fn message(summary: &str) -> MessageSectionsMap {
        [
            (MessageSection::Title, "a title".to_string()),
            (MessageSection::Summary, summary.to_string()),
        ]
        .into()
    }

    /// A body whose only difference from the commit message is the generated
    /// Stack section has not been modified.
    #[test]
    fn test_stack_section_alone_is_not_a_message_change() {
        let mut sections = message("the summary");
        sections.insert(MessageSection::Stack, stack_text());
        let body = build_github_body(&sections);
        let mut update = PullRequestUpdate::default();

        update.update_message(&pull_request(&body), &message("the summary"));

        assert!(update.is_empty(), "unexpected update: {:?}", update);
    }

    /// Updating the message must not drop the Stack section.
    #[test]
    fn test_updating_the_message_keeps_the_stack_section() {
        let body = body_with_stack("the old summary", &stack_text());
        let mut update = PullRequestUpdate::default();

        update.update_message(&pull_request(&body), &message("the new summary"));

        let new_body = update.body.expect("body should be updated");
        assert!(new_body.starts_with("the new summary"), "{new_body}");
        assert!(new_body.contains("- #122 <- you are here"), "{new_body}");
    }

    #[test]
    fn test_update_stack_section_adds_one_to_a_body_without_it() {
        let mut update = PullRequestUpdate::default();

        update.update_stack_section(&pull_request("the summary"), Some(&stack_text()));

        let body = update.body.expect("body should be updated");
        assert!(body.starts_with("the summary"), "{body}");
        assert!(body.contains("- #122 <- you are here"), "{body}");
    }

    /// The list is re-rendered with the new stack, and the summary survives.
    #[test]
    fn test_update_stack_section_replaces_the_stack_list() {
        let old = build_stack_section(&[121, 122], 122).unwrap();
        let new = build_stack_section(&[121, 122, 123], 122).unwrap();
        let body = body_with_stack("prose edited on GitHub", &old);
        let mut update = PullRequestUpdate::default();

        update.update_stack_section(&pull_request(&body), Some(&new));

        let body = update.body.expect("body should be updated");
        assert!(body.starts_with("prose edited on GitHub"), "{body}");
        assert!(body.contains("- #123"), "{body}");
    }

    /// A PR that is no longer stacked loses its section.
    #[test]
    fn test_update_stack_section_removes_it_when_unstacked() {
        let body = body_with_stack("the summary", &stack_text());
        let mut update = PullRequestUpdate::default();

        update.update_stack_section(&pull_request(&body), None);

        assert_eq!(update.body.as_deref(), Some("the summary"));
    }

    /// An unchanged section must not provoke a pointless PATCH.
    #[test]
    fn test_update_stack_section_is_a_no_op_when_current() {
        let body = body_with_stack("the summary", &stack_text());
        let mut update = PullRequestUpdate::default();

        update.update_stack_section(&pull_request(&body), Some(&stack_text()));

        assert!(update.is_empty(), "unexpected update: {:?}", update);
    }

    /// A body GitHub hands back with a trailing newline is not a modified
    /// body: the ⚠️ "message differs" warning and a PATCH would fire on every
    /// run for a PR that is identical.
    #[test]
    fn test_a_trailing_newline_is_not_a_message_change() {
        let mut update = PullRequestUpdate::default();

        update.update_message(&pull_request("the summary\n"), &message("the summary"));

        assert!(update.is_empty(), "unexpected update: {:?}", update);
    }

    /// The section parsed off a real PR body must not reach the commit message
    /// that `jj spr amend` writes from `pull_request.sections`.
    #[test]
    fn test_stack_section_from_a_pr_body_stays_out_of_the_commit_message() {
        let body = body_with_stack("the summary", &stack_text());

        let sections = pull_request(&body).sections;

        assert!(
            sections.contains_key(&MessageSection::Stack),
            "should parse"
        );
        let commit_message = build_commit_message(&sections);
        assert!(!commit_message.contains("Stack"), "{commit_message}");
        assert!(!commit_message.contains("#121"), "{commit_message}");
    }

    fn test_config() -> crate::config::Config {
        crate::config::Config::new(
            "acme".into(),
            "codez".into(),
            "origin".into(),
            "master".into(),
            "spr/foo/".into(),
            false,
        )
    }

    fn test_branch(name: &str) -> GitHubBranch {
        GitHubBranch::new_from_branch_name(name, "origin", "master")
    }

    /// A retarget leaves behind the base branch jj-spr generated for the pull
    /// request, and that one alone.
    #[test]
    fn a_generated_base_branch_a_pull_request_has_left_is_taken_away() {
        let config = test_config();
        let old = test_branch("spr/foo/master.a-feature");

        assert_eq!(
            base_branch_to_take_away(&config, &test_branch("master"), &old)
                .map(GitHubBranch::branch_name),
            Some("spr/foo/master.a-feature")
        );
    }

    /// Two branches a retarget must never take away: the head branch of the pull
    /// request below, which under a linear strategy is what a stacked pull request
    /// is based on, and a branch somebody chose by hand. Deleting either would
    /// close whatever is based on it.
    #[test]
    fn a_base_branch_that_is_not_ours_is_left_alone() {
        let config = test_config();

        for name in ["spr/foo/a-feature", "release-1.0", "master"] {
            assert!(
                base_branch_to_take_away(&config, &test_branch("master"), &test_branch(name))
                    .is_none(),
                "{name} is not this pull request's to delete"
            );
        }
    }

    /// Retargeting a pull request at the branch it already points at has left
    /// nothing behind — and deleting that branch would be deleting its base.
    #[test]
    fn a_base_branch_that_was_not_left_is_not_taken_away() {
        let config = test_config();
        let base = test_branch("spr/foo/master.a-feature");

        assert!(base_branch_to_take_away(&config, &base, &base).is_none());
    }

    /// The statuses that mean GitHub is holding the pull request back.
    #[test]
    fn unmet_requirements_are_read_off_merge_state_status() {
        use pull_request_mergeability_query::MergeStateStatus as Status;

        for status in [
            Status::BLOCKED,
            Status::DRAFT,
            Status::DIRTY,
            Status::BEHIND,
        ] {
            assert_eq!(
                merge_requirements(&status),
                MergeRequirements::Unmet,
                "expected {status:?} to be treated as an unmet requirement"
            );
        }
    }

    /// `UNSTABLE` belongs here rather than above: it is GitHub's word for a
    /// failing check that the base branch does not require, which it will
    /// merge quite happily.
    #[test]
    fn met_requirements_are_read_off_merge_state_status() {
        use pull_request_mergeability_query::MergeStateStatus as Status;

        for status in [Status::CLEAN, Status::HAS_HOOKS, Status::UNSTABLE] {
            assert_eq!(
                merge_requirements(&status),
                MergeRequirements::Met,
                "expected {status:?} to be treated as met"
            );
        }
    }

    /// GitHub computes this lazily, so a pull request it has not looked at yet
    /// — or has just had its base rewritten — answers `UNKNOWN`.
    #[test]
    fn uncomputed_requirements_are_unknown() {
        assert_eq!(
            merge_requirements(&pull_request_mergeability_query::MergeStateStatus::UNKNOWN),
            MergeRequirements::Unknown
        );
    }

    /// A status added to GitHub's schema after this build must not be read as
    /// permission to merge.
    #[test]
    fn unrecognised_status_is_not_met() {
        assert_eq!(
            merge_requirements(&pull_request_mergeability_query::MergeStateStatus::Other(
                "SOMETHING_NEW".to_string()
            )),
            MergeRequirements::Unknown
        );
    }

    #[test]
    fn test_new_from_ref_with_branch_name() {
        let r = GitHubBranch::new_from_ref("foo", "github-remote", "masterbranch").unwrap();
        assert_eq!(r.on_github(), "refs/heads/foo");
        assert_eq!(r.local(), "refs/remotes/github-remote/foo");
        assert_eq!(r.branch_name(), "foo");
        assert!(!r.is_master_branch());
    }

    #[test]
    fn test_new_from_ref_with_master_branch_name() {
        let r =
            GitHubBranch::new_from_ref("masterbranch", "github-remote", "masterbranch").unwrap();
        assert_eq!(r.on_github(), "refs/heads/masterbranch");
        assert_eq!(r.local(), "refs/remotes/github-remote/masterbranch");
        assert_eq!(r.branch_name(), "masterbranch");
        assert!(r.is_master_branch());
    }

    #[test]
    fn test_new_from_ref_with_ref_name() {
        let r =
            GitHubBranch::new_from_ref("refs/heads/foo", "github-remote", "masterbranch").unwrap();
        assert_eq!(r.on_github(), "refs/heads/foo");
        assert_eq!(r.local(), "refs/remotes/github-remote/foo");
        assert_eq!(r.branch_name(), "foo");
        assert!(!r.is_master_branch());
    }

    #[test]
    fn test_new_from_ref_with_master_ref_name() {
        let r =
            GitHubBranch::new_from_ref("refs/heads/masterbranch", "github-remote", "masterbranch")
                .unwrap();
        assert_eq!(r.on_github(), "refs/heads/masterbranch");
        assert_eq!(r.local(), "refs/remotes/github-remote/masterbranch");
        assert_eq!(r.branch_name(), "masterbranch");
        assert!(r.is_master_branch());
    }

    #[test]
    fn test_new_from_branch_name() {
        let r = GitHubBranch::new_from_branch_name("foo", "github-remote", "masterbranch");
        assert_eq!(r.on_github(), "refs/heads/foo");
        assert_eq!(r.local(), "refs/remotes/github-remote/foo");
        assert_eq!(r.branch_name(), "foo");
        assert!(!r.is_master_branch());
    }

    #[test]
    fn test_new_from_master_branch_name() {
        let r = GitHubBranch::new_from_branch_name("masterbranch", "github-remote", "masterbranch");
        assert_eq!(r.on_github(), "refs/heads/masterbranch");
        assert_eq!(r.local(), "refs/remotes/github-remote/masterbranch");
        assert_eq!(r.branch_name(), "masterbranch");
        assert!(r.is_master_branch());
    }

    #[test]
    fn test_new_from_ref_with_edge_case_ref_name() {
        let r = GitHubBranch::new_from_ref(
            "refs/heads/refs/heads/foo",
            "github-remote",
            "masterbranch",
        )
        .unwrap();
        assert_eq!(r.on_github(), "refs/heads/refs/heads/foo");
        assert_eq!(r.local(), "refs/remotes/github-remote/refs/heads/foo");
        assert_eq!(r.branch_name(), "refs/heads/foo");
        assert!(!r.is_master_branch());
    }

    #[test]
    fn test_new_from_edge_case_branch_name() {
        let r =
            GitHubBranch::new_from_branch_name("refs/heads/foo", "github-remote", "masterbranch");
        assert_eq!(r.on_github(), "refs/heads/refs/heads/foo");
        assert_eq!(r.local(), "refs/remotes/github-remote/refs/heads/foo");
        assert_eq!(r.branch_name(), "refs/heads/foo");
        assert!(!r.is_master_branch());
    }
}
