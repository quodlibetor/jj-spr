# Commands Reference

This page provides a complete reference for all SPR commands.

## Global Options

All commands support the following global options:

- `-h, --help` - Show help information
- `-V, --version` - Show version information

## Commands

### `jj spr init`

Initialize SPR in the current repository. This command prompts for your GitHub Personal Access Token and configures the repository.

**Usage:**
```bash
jj spr init
```

**What it does:**
- Detects GitHub repository from git remotes
- Prompts for GitHub Personal Access Token
- Stores configuration in git config

---

### `jj spr diff`

Create or update a pull request for one or more changes.

**Usage:**
```bash
jj spr diff [OPTIONS]
```

**Options:**
- `-r, --revision <REV>` - Revision(s) to operate on (default: `@-`)
  - Single revision: `-r @-`, `-r <change-id>`
  - Range: `-r main..@`, `-r a::c`
- `-a, --all` - Create/update PRs for all changes from base to current
- `--base <REV>` - Base revision for `--all` mode (default: trunk)
- `-m, --message <MSG>` - Message for PR update commits
- `-u, --update-message` - Update PR title/description from local commit
- `--draft` - Create PR as draft
- `--cherry-pick` - Create PR as if cherry-picked onto main

**Examples:**
```bash
# Create PR for parent of working copy (default)
jj spr diff

# Create PR for specific change
jj spr diff -r <change-id>

# Create PRs for all changes in range
jj spr diff -r main..@

# Create independent PR
jj spr diff --cherry-pick

# Update PR with new changes and message
jj spr diff -m "Address review comments"
```

Under a linear [`spr.baseStrategy`](configuration.md#basestrategy) a run reaches
past the revisions you named, because which change a pull request is stacked on
is a fact about your local chain rather than about what you happened to type: it
bases the bottom of the run on the pull request below it and counts that chain as
part of the stack, and it pushes the changes above the run that already have pull
requests, reporting them as `Also pushing #…`. Both walks stop at the first change
without a pull request, so nothing you did not ask for is ever opened, and
`--cherry-pick` turns them off. See
[a linear run takes in its neighbours](configuration.md#a-linear-run-takes-in-its-neighbours).

---

### `jj spr land`

Land an approved pull request: squash-merge it, or put it in the merge queue of
the default branch where that branch has one.

**Usage:**
```bash
jj spr land [OPTIONS]
```

**Options:**
- `-r, --revision <REV>` - Revision to land (default: `@`)
- `--cherry-pick` - Land PR independently (for use with stacks)
- `--queue` - Put the PR in the merge queue, whatever `spr.landStrategy` says
- `--no-queue` - Squash-merge the PR now, whatever `spr.landStrategy` says
- `--stack` - Land the PR and every one below it in its GitHub stack in one
  request, letting GitHub rebase the ones above, whatever `spr.landStrategy` says
- `--no-stack` - Merge the PRs one at a time rather than through GitHub's stacked
  pull requests, whatever `spr.landStrategy` says
- `--wait` - Stay until the merge queue has merged the PR, then clean up after it

**Examples:**
```bash
# Land PR for parent of working copy
jj spr land -r @-

# Land specific change
jj spr land -r <change-id>

# Land independently (with --cherry-pick)
jj spr land --cherry-pick -r <change-id>
```

**Stacks:** Landing a pull request lands every pull request below it that has
not landed, bottom first, and then that one. A pull request branch carries the
local stack under it, so merging one from the middle of a stack on its own would
put all of those changes on the default branch inside a single squash under a
single title, and leave their pull requests open with nothing left to show.
Landing them in their own right gives one commit per pull request, and closes
each one with the merge that carried it — the same thing GitHub's own
`gh stack merge` does with a stack. jj-spr says which pull requests a land is
going to merge before it starts.

A change below the one you asked for that has no pull request refuses the land:
passing over it would not leave it unlanded — the branch above carries it — it
would only land it with nothing on GitHub to say so. Run `jj spr diff` over the
stack first. A pull request pushed with `--cherry-pick` carries its change onto
the default branch by itself, so landing one lands nothing below it.

Landing a pull request also retargets the pull requests stacked on top of
it at the default branch, so the rest of the stack is ready to land without
another `jj spr diff`. The base branches they pointed at are deleted, except
under a linear [`spr.baseStrategy`](configuration.md#basestrategy), where what
they pointed at is the landed pull request's own branch and taking it away
would close them. Until you rebase and run `jj spr diff` again, though, a
retargeted pull request's diff on GitHub still includes the changes that just
landed.

**GitHub stacks:** With
[`spr.stackDisplay = github`](configuration.md#stackdisplay), landing takes the
GitHub stack holding the pull request apart before it merges anything, and then
merges that pull request on its own. It has to: GitHub refuses to merge a pull
request a stack holds, and offers its own stack merge instead. Run `jj spr diff`
afterwards to register what is left as a stack again; it gets a new number and a
new URL, and any pull request that was in the dissolved stack but is not in the
run you push is left unstacked — jj-spr says which.

Taking a stack apart cannot be undone, so landing asks GitHub whether it will
merge before it dissolves anything, wherever it can. Landing the bottom pull
request of a stack moves no base branch, so that answer is the same before the
stack comes apart as after it, and a land GitHub turns down — a required check
still running, a conflict, an unmet requirement — leaves the stack standing.
Higher up the stack the base has to move onto the default branch first, and
moving it is what needs the stack gone, so there a refusal still costs the
stack.

Landing does not take GitHub up on that stack merge
(`PUT /pulls/{n}/merge-async`) unless you ask it to with `--stack`, and not
because of what it lands: merging everything below the pull request you asked for
is right, and `jj spr land` does it too. The reason is what GitHub does
afterwards. It rebases the head branch of the pull request *above* onto its new
base, and under [`spr.baseStrategy`](configuration.md#basestrategy) `synthetic` or
`linear` the branches jj-spr pushes are merge commits that a rebase discards: the
branch collapses onto its base and GitHub closes the pull request as having no
changes, review and all. For the same reason, under those two strategies, do not
merge a stacked pull request from GitHub's own interface.

Under `linear-rebase` — what `spr.stackDisplay = github` chooses when you have not — the
branches are chains of ordinary commits and survive that rebase. There, merging
from GitHub's interface is safe, and so is `jj spr land --stack`, which is the
same merge asked for from here: one request lands the pull request and everything
below it, GitHub moves the ones above onto the default branch and rebases their
branches, and the stack stays as it was. What it costs is that GitHub words each
squash commit from the repository's settings rather than from your commit
message, which is why it is opt-in — see
[`landStrategy = stack`](configuration.md#landstrategy--stack) for the whole
trade and for the three things it refuses to do without.

**Important:** After landing, you must manually rebase your working copy:
```bash
jj git fetch
jj rebase -r @ -d main@origin
```

#### Merge queues

A branch with a merge queue takes no merge that does not go through the queue,
so `jj spr land` asks GitHub whether the default branch has one and queues the
pull request where it does. Nothing needs configuring for that;
[`spr.landStrategy`](./configuration.md) is for saying so explicitly, or for
merging directly as somebody entitled to bypass the queue.

A queued land ends as soon as the pull request is in the queue. GitHub merges it
later, so unlike a squash-merge, `jj spr land` does not delete the pull request
branches — the queue merges the pull request branch, and deleting it would take
the pull request out of the queue. Fetch and rebase once GitHub has merged it,
and use `jj spr cleanup --confirm` to remove the branches left behind, which it
sees as orphans once GitHub has closed the pull request.

`--wait` does that for you instead: it stays until GitHub has merged the pull
request, then deletes the branches and fetches what landed, the way a
squash-merging land does. It waits for as long as the queue takes, and stopping
it leaves the pull request queued.

Landing a pull request with unlanded ones below it needs `--wait` where the
default branch has a queue, and is refused without it. Each pull request has to
be merged before the next can be queued, so a land that will not wait cannot
reach the second one — it is refused up front rather than part way up the
stack.

```bash
# Queue the PR and return
jj spr land -r <change-id>

# Queue the PR and stay until the queue has merged it
jj spr land --wait -r <change-id>
```

A merge queue exists for the default branch and takes a pull request based on
it, so a stacked pull request is retargeted at the default branch before it is
queued, exactly as it is before a squash-merge. Where the local change has
parents that have not landed, that means the queue merges those parents'
commits too, and `jj spr land` warns before it queues. Land the pull requests
below it first to avoid that.

---

### `jj spr list`

List open pull requests and their status.

**Usage:**
```bash
jj spr list [OPTIONS]
```

**Options:**
- `--format <FORMAT>` - How to print the listing: `table` (the default),
  `slack`, `slack-links`, or `json`. Taken from the `spr.listFormat` setting when the
  flag is not given.
- `--copy` - Also put the listing on the clipboard, as rich text where the
  format has links to carry.
- `--local` - List only the pull requests local changes name, without asking
  GitHub. See below.

**Output includes:**
- Title and URL
- Whether the local change is what is pushed. See below.
- Review status (approved, changes requested, etc.)
- CI status
- Whether the conversation is waiting on your reply. Reacting to a comment
  counts as answering it, so a thumbs-up settles a thread you have nothing to
  add to.

Pull requests are grouped by stack, top of each stack first, so a stack reads
the way `jj log` prints it. GitHub's stacked pull requests come first, where
the repository has them: a pull request in one of GitHub's stacks is listed in
that stack's order, whatever the local changes say. The rest follow in the
order of the local changes that carry them. Each stack is a table of its own,
separated from the next by a blank line, and a `Stack` column marks where each
one starts and ends when there is more than one. A pull request in no stack —
landed elsewhere, or opened from another machine — is listed last, each on its
own.

**Asking for reviews:** `--format slack` prints the listing as a Markdown
bullet list to paste into a chat message — one bullet per pull request, its
title under an emoji for where the review stands (⏳ pending, 💬 commented on,
🔴 changes requested, ✅ accepted), and its URL on the line below:

```
- ⏳ Add the widget cache
  https://github.com/acme/codez/pull/12
- 💬 Rework the parser
  https://github.com/acme/codez/pull/11
```

`--format slack-links` prints the same list with each title made a terminal
hyperlink to its pull request instead of the URL being printed underneath, so
every pull request is one short line. Terminals that do not understand the
escape show the title alone, and so, at the time of writing, does a paste into
Slack — which is what the plain `slack` format is for.

Both formats separate stacks with a blank line, and leave out the merge and
comment columns: what a reviewer needs from the message is which pull requests
are waiting on them.

**Getting the links into Slack:** no terminal turns a hyperlink back into a
link when you copy it — every copy path writes plain text, so the URL behind a
`slack-links` title is dropped on the way to the clipboard. `--copy` goes
around that by putting the listing on the clipboard itself, as HTML with a
real link per pull request alongside a plain-text version. Pasting that into
Slack gives live links, the way pasting from a browser does. Both chat formats
put the same HTML there — a linked title is what each was reaching for — and
both fall back to the same spelled-out plain text, since the escapes that draw
a hyperlink on screen paste as rubbish anywhere else.

`--copy` works on the machine jj-spr runs on, so it does nothing useful over
SSH. On X11 and Wayland the clipboard belongs to the process that set it, so
what is copied outlives `jj spr list` only where a clipboard manager is
running — most desktops run one.

#### Where the local change stands

The `Local` column compares each pull request with the local change that names
it in its `Pull-Request` trailer. The commits jj-spr pushes are not the local
ones, so it is the diffs that are compared: the pull request's, from its merge
base with its base branch, and the change's, from its parent.

| Table      | JSON       | Meaning |
|------------|------------|---------|
| `Same`     | `same`     | The diff and its base are what is pushed. |
| `Rebased`  | `rebased`  | The same diff on another base: a newer trunk, or a change below that was amended. |
| `Changed`  | `changed`  | The diffs differ. Which one is newer is not worked out. |
| `Conflict` | `conflict` | The local change has conflicts, whatever is pushed. |
| `?`        | `unknown`  | There is a local change, but it could not be compared. In JSON, `reason` says why. |
| `—`        | no `local` | No local change names the pull request. |

- Only the diff counts. A change whose description alone was edited is `Same`.
- What is pushed is read from the local repository. A pull request somebody
  else pushed to is `?` until `jj git fetch` brings the commit in.
- A change with the `Cherry-Pick` trailer is compared as it would be pushed,
  carried onto the default branch.
- A change is not `Changed` for having less in it because the rest has landed.
  Content moved between two changes of a stack makes both `Changed`.
- A rename is a file removed and a file added. Where the base edited the file a
  change renames, rebasing it takes an edit by hand and the change is `Changed`.
- A change with no conflict of its own on top of one that has them is `?`: its
  parent has no files to take a diff from.
- Where several local changes name one pull request, as a backport made with
  `jj duplicate` does until its trailer is taken out, the one closest to what is
  pushed is reported, in the order `Same`, `Rebased`, `Changed`, `Conflict`, `?`.
  Of two equally close, it is the one on what the pull request was pushed from,
  then one further along the default branch, then one anywhere else.
- The commits of a divergent change are one change. The one furthest from what
  is pushed stands for it, in the order `Conflict`, `Changed`, `?`, `Rebased`,
  `Same`, since either side may hold work that is not pushed.
- `(2 copies)` after the state counts all of them.

#### Listing without GitHub

`--local` works from the repository alone. It needs no network and no token,
and it only reads: it takes no snapshot and adds nothing to the operation log,
so edits made since the last `jj` command are not seen. Where `jj` commands that
ran at the same time have forked the operation log, it prints an error and exits
with a nonzero status until the next `jj` command joins the fork. A program that
asks often should keep its last answer and try again.

It works with every format, and leaves out what only GitHub knows: the merge,
review and comment columns, the emoji, and GitHub's own stacks. It cannot tell
that a pull request was merged or closed, so one is listed for as long as a
local change names it.

Which branch a pull request has is read from
`refs/spr/<owner>/<name>/pull/<number>`, a symbolic ref to its remote-tracking
branch that follows every fetch and push. The owner and name are those of
`spr.githubRepository`, in lower case, with the dots of one like `.github`, which
git does not allow in a ref, written `%2e`.
`jj` does not show these refs or push them, and every workspace of a repository
shares them.

- `jj spr diff` records the branch of each pull request it pushes or finds up to
  date.
- `jj spr list` records those of your open pull requests local changes name. Run
  it once for pull requests opened on another machine, or before branches were
  recorded. This is all `jj spr list` writes, and where it cannot, it warns and
  still prints the listing.
- `jj spr land`, `close` and `cleanup` remove the record along with the branch.
  `jj spr list` removes those whose branch is gone.

A pull request whose branch is not recorded, or is gone, is `?` unless the
change has conflicts. `jj git fetch` and then `jj spr list` puts that right for
an open one. A branch in a fork is never recorded, and one that has not been
fetched is recorded by the first `jj spr list` after it has. A branch is
recorded for one pull request at a time, the last to have it. After changing
`spr.githubRepository` or `spr.githubRemoteName`, run `jj spr list` again.

#### JSON

`--format json` prints one object on one line, and nothing else, on stdout.
Warnings and errors go to stderr. An exit status of 0 means the object is
whole. With nothing to list, `pull_requests` is empty.

```json
{
  "version": 1,
  "generated_sections": [["<!-- spr-stack -->", "<!-- /spr-stack -->"]],
  "pull_requests": [
    {
      "url": "https://github.com/acme/codez/pull/12",
      "number": 12,
      "title": "Add the widget cache",
      "stack": { "id": 1, "position": 2, "size": 3 },
      "merge": "passing",
      "reviews": "pending",
      "comments": "quiet",
      "local": {
        "code": "changed",
        "pushed_head": "57935f007c1c2c0f6b8d5a4e0b3a1f9e8d7c6b5a",
        "commit": "7657936e1b7b43cdd9653377c40f33b6a1eeaff7",
        "change": "npsmskrwzryo",
        "title": "Add the widget cache",
        "body": "Keeps widgets between requests."
      }
    }
  ]
}
```

A field with nothing to say is left out, and more may be added without
`version` going up.

- `generated_sections` - The first and last line of each section jj-spr adds to
  a pull request's body. Always given, whether or not any body has one.
- `title` - The title on GitHub.
- `stack` - Left out for a pull request that is in no stack. `id` is shared by
  the pull requests of one stack and means nothing outside this listing;
  `position` counts from the one nearest the default branch.
- `merge` - `draft`, `unknown`, `conflicts`, `failing`, `optional_failing`,
  `running`, `passing` or `no_checks`.
- `reviews` - `accepted`, `changes_requested`, `commented` or `pending`, or a
  verdict jj-spr does not know, as GitHub spells it.
- `comments` - `awaiting_reply`, `replied` or `quiet`.
- `local.pushed_head` - The pull request head that was compared with. Left out
  only where it is not known, and the code is then `unknown` or `conflict`.
- `local.commit`, `local.change` - The local commit and its short change id.
- `local.title`, `local.body` - What `jj spr diff --update-message` would write
  to the pull request, without the stack section.
- `local.reason` - Why the code is `unknown`.
- `local.copies` - How many local commits name the pull request, where it is
  more than one. The other `local` fields are those of the one reported.

To compare `local.body` with the body on GitHub, take the last complete section
of each `generated_sections` pair out of the latter first. Under `spr.stackDisplay = section` it is the last thing in the
body, between two lines of its own:

```
<!-- spr-stack -->
---
PR stack, review from the bottom up:
- #13
- #12 <- you are here
<!-- /spr-stack -->
```

Then turn CRLF line ends, which GitHub's editor writes, into LF, drop the spaces
at the end of each line, and trim both ends. `local.body` is already like that.

---

### `jj spr close`

Close a pull request without merging.

**Usage:**
```bash
jj spr close [OPTIONS]
```

**Options:**
- `-r, --revision <REV>` - Revision, or revision range, whose PRs to close
  (default: `@-`)
- `-a, --all` - Close the PRs of every commit from the base to the revision
- `--base <REV>` - Base revision for `--all` (default: trunk)

**Examples:**
```bash
# Close PR for the parent of the working copy
jj spr close

# Close PR for specific change
jj spr close -r <change-id>
```

**Stacks:** Closing a pull request retargets the pull requests based on it at
*its* base, not at the default branch — closing puts nothing on the default
branch, so sending them there would pull in the changes of every pull request
below, which are still under review. Each retargeted pull request's diff does
grow to include the closed pull request's changes, which is reported when it
happens: those changes are no longer under review anywhere else.

The closed pull request's branch is only deleted once every pull request based
on it has been moved, because GitHub closes a pull request whose base branch
disappears. If one of them cannot be moved, the branch is kept and said so.
Its base branch is deleted only where jj-spr generated that branch for this
pull request alone, and only while nothing has been pointed at it. So a base
branch you set yourself is never deleted, and neither is the one a stacked pull
request has under a linear
[`spr.baseStrategy`](configuration.md#basestrategy), which is the branch of the
pull request below. Where a linear strategy fell back to generating a base
branch after all,
that branch *is* deleted — unless some open pull request still targets it,
which the pull requests just retargeted onto it are the usual reason for.

**GitHub stacks:** With
[`spr.stackDisplay = github`](configuration.md#stackdisplay), the close itself
needs nothing special: GitHub allows a stacked pull request to be closed, and
keeps it in the stack in place with the stack still open. What a stack refuses
is the retargeting that follows, because a stack owns its members' base refs.
So closing takes apart whatever stack holds each pull request it has to move —
usually the single stack they were all in, but a pull request based on the
closed one's branch that jj-spr never pushed drags its stack in too. Run
`jj spr diff` afterwards to register what is left as a stack again; it gets a
new number and a new URL, and any pull request that was in the dissolved stack
but is not in the run you push is left unstacked — jj-spr says which, not
counting the one it just closed.

Take the closed change out of the local chain before that `jj spr diff` —
abandon it, or fold it into a neighbour. Closing takes the pull request number
off the change but leaves the change where it was, so a run that pushes it
opens a *new* pull request rather than putting the old one back. Merely
skipping it in the revset does not work either: jj-spr does not step over a
change, it builds around it. It chains a change onto the one below only when
that one is its local parent, so whatever sat on the closed change gets a base
branch of its own carrying that change's work — the chain breaks across the
gap, and the changes you closed drop back out of the diffs above, which is the
opposite of what the retargeting just reported.

Closing a pull request with nothing stacked on it moves no base, so it takes
no stack apart and the stack keeps its number. The closed pull request stays in
it, which is what GitHub does with a closed member; there is no way to remove
one pull request from a stack short of destroying the stack for every other
member.

---

### `jj spr amend`

Update local commit message with content from GitHub PR.

**Usage:**
```bash
jj spr amend [OPTIONS]
```

**Options:**
- `-r, --revision <REV>` - Revision to update (default: `@`)

**Use case:** When PR title/description has been updated on GitHub and you want to sync those changes back to your local commit.

---

## Revision Syntax

SPR supports Jujutsu's revision syntax:

- `@` - Current working copy
- `@-` - Parent of working copy
- `<change-id>` - Specific change by ID (e.g., `qpvuntsm`)
- `main@origin` - Remote tracking branch
- `main..@` - Range from main to current
- `a::c` - Inclusive range from a to c

See [Jujutsu revset documentation](https://martinvonz.github.io/jj/latest/revsets/) for more details.
