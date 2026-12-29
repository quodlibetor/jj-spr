/*
 * Copyright (c) Radical HQ Limited
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Which branch each pull request was pushed to, kept in the repository.
//!
//! A change names its pull request in a trailer, and only GitHub knows the pull
//! request's branch. So that `list --local` can do without GitHub, the branch is
//! recorded as a symbolic ref, `refs/spr/<owner>/<name>/pull/<number>`, to the
//! remote-tracking branch. The repository is in the name because the numbers are
//! its own. Being symbolic it follows every fetch and push, and it dangles once
//! the branch is deleted and pruned. jj does not import refs from there, and
//! git shares them between worktrees.
//!
//! The links are a convenience that `list` can make again, so failing to write
//! or remove one is a warning and never fails the command that was doing it.

use git2::{ErrorCode, Oid, Reference, Repository};

use crate::{config::Config, error::Result, github::GitHubBranch};

/// Record the head branch of each of these pull requests, by number.
///
/// They have to be pull requests of the configured repository with their branch
/// in it: a fork's branch can have the name of another one here. A branch that
/// is not here yet is not recorded, since the link would dangle, but a link to
/// what was the branch before goes all the same.
pub fn record(repo: &Repository, config: &Config, heads: &[(u64, GitHubBranch)]) {
    for (number, head) in heads {
        warn_about(
            &format!("record the branch of pull request #{number}"),
            write(repo, config, *number, head),
        );
    }

    remove_superseded(repo, config, heads);
}

/// Forget every record of one of these branches but those of the pull requests
/// that have it.
///
/// A branch taken away can come back as another pull request's, and would bring
/// the old one's link back to life with it.
pub fn remove_superseded(repo: &Repository, config: &Config, heads: &[(u64, GitHubBranch)]) {
    if heads.is_empty() {
        return;
    }

    warn_about(
        "remove the records of branches that are another pull request's now",
        remove_where(repo, config, |link| {
            let Ok(Some(target)) = link.symbolic_target() else {
                return false;
            };
            let mut owners = heads
                .iter()
                .filter(|(_, head)| head.local() == target)
                .map(|(number, _)| link_name(config, *number))
                .peekable();

            owners.peek().is_some()
                && !owners.any(|owner| link.name().is_ok_and(|name| name == owner))
        }),
    );
}

/// Forget the branch of a pull request that is finished with.
pub fn remove(repo: &Repository, config: &Config, number: u64) {
    let name = link_name(config, number);
    warn_about(
        &format!("remove the record of pull request #{number}'s branch"),
        remove_where(repo, config, |link| {
            link.name().is_ok_and(|link| link == name)
        }),
    );
}

/// Forget every pull request recorded as having `branch`.
pub fn remove_branch(repo: &Repository, config: &Config, branch: &GitHubBranch) {
    warn_about(
        &format!("remove the record of {}", branch.branch_name()),
        remove_where(repo, config, |link| {
            link.symbolic_target()
                .is_ok_and(|target| target == Some(branch.local()))
        }),
    );
}

/// Forget the branches that are gone.
pub fn remove_dangling(repo: &Repository, config: &Config) {
    warn_about(
        "remove the records of branches that are gone",
        remove_where(repo, config, |link| {
            link.resolve()
                .is_err_and(|error| error.code() == ErrorCode::NotFound)
        }),
    );
}

/// The commit the recorded branch of a pull request is at, or `None` where no
/// branch is recorded or it is gone.
pub fn head(repo: &Repository, config: &Config, number: u64) -> Option<Oid> {
    let link = repo.find_reference(&link_name(config, number)).ok()?;
    // One left from before the remote was renamed says nothing about this one.
    link.symbolic_target()
        .ok()
        .flatten()
        .filter(|target| target.starts_with(&tracking_prefix(config)))?;

    link.resolve().ok()?.target()
}

fn write(repo: &Repository, config: &Config, number: u64, head: &GitHubBranch) -> Result<()> {
    let target = head.local();
    if !Reference::is_valid_name(target) || !target.starts_with(&tracking_prefix(config)) {
        return Err(crate::error::Error::new(format!(
            "'{}' is not a valid branch name",
            head.branch_name()
        )));
    }

    let name = link_name(config, number);
    let is_recorded = repo.find_reference(&name).is_ok_and(|link| {
        link.symbolic_target()
            .is_ok_and(|current| current == Some(target))
    });
    if is_recorded {
        return Ok(());
    }
    if is_missing(repo.find_reference(target))? {
        return remove_where(repo, config, |link| {
            link.name().is_ok_and(|link| link == name)
        });
    }
    repo.reference_symbolic(&name, target, true, "jj-spr: record the pull request")?;

    Ok(())
}

fn is_missing(found: std::result::Result<Reference, git2::Error>) -> Result<bool> {
    match found {
        Ok(_) => Ok(false),
        Err(error) if error.code() == ErrorCode::NotFound => Ok(true),
        Err(error) => Err(error.into()),
    }
}

fn remove_where(
    repo: &Repository,
    config: &Config,
    is_unwanted: impl Fn(&Reference) -> bool,
) -> Result<()> {
    // Read to the end first: deleting a ref rewrites what is being read.
    let links = repo
        .references_glob(&format!("{}*", links_of(config)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut result = Ok(());
    for mut link in links {
        if is_unwanted(&link)
            && let Err(error) = link.delete()
        {
            // The others are no less unwanted.
            result = Err(error.into());
        }
    }

    result
}

fn link_name(config: &Config, number: u64) -> String {
    format!("{}{number}", links_of(config))
}

/// What the links of the configured repository start with. GitHub does not tell
/// names apart by case, and a file system may not either.
fn links_of(config: &Config) -> String {
    format!(
        "refs/spr/{}/{}/pull/",
        ref_component(&config.owner),
        ref_component(&config.repo)
    )
}

/// `name` as one component of a ref. Where dots stand decides whether git allows
/// them, and `.github` is a repository like any other, so they are spelled out
/// in a name git would refuse. GitHub has no `%` in names to confuse that with.
fn ref_component(name: &str) -> String {
    let name = name.to_lowercase();
    if Reference::is_valid_name(&format!("refs/{name}/x")) {
        name
    } else {
        name.replace('.', "%2e")
    }
}

fn tracking_prefix(config: &Config) -> String {
    format!("refs/remotes/{}/", config.remote_name)
}

/// To stderr, since what `list` prints on stdout may be read by a program.
fn warn_about(attempt: &str, outcome: Result<()>) {
    if let Err(error) = outcome {
        eprintln!(
            "warning: could not {attempt}: {}",
            error.messages().join("; ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIP: &str = "refs/remotes/origin/spr/test/first";

    fn config() -> Config {
        Config::new(
            "acme".into(),
            "widgets".into(),
            "origin".into(),
            "main".into(),
            "spr/test/".into(),
            false,
        )
    }

    /// A repository where the remote has these branches, all at one commit.
    fn repo(branches: &[&str]) -> (tempfile::TempDir, Repository, Oid) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init_bare(dir.path()).unwrap();
        let tip = commit(&repo, "one");
        for branch in branches {
            repo.reference(&format!("refs/remotes/origin/{branch}"), tip, true, "")
                .unwrap();
        }
        (dir, repo, tip)
    }

    fn commit(repo: &Repository, message: &str) -> Oid {
        let tree = repo
            .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let author = git2::Signature::new("t", "t@example.com", &git2::Time::new(0, 0)).unwrap();
        repo.commit(None, &author, &author, message, &tree, &[])
            .unwrap()
    }

    fn branch(name: &str) -> GitHubBranch {
        config().new_github_branch(name)
    }

    fn links(repo: &Repository) -> Vec<String> {
        let mut names: Vec<String> = repo
            .references()
            .unwrap()
            .map(|link| link.unwrap().name().unwrap().to_string())
            .filter(|name| name.starts_with("refs/spr/"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_link_follows_its_branch_until_it_is_gone() {
        let (_dir, repo, tip) = repo(&["spr/test/first"]);
        assert_eq!(head(&repo, &config(), 1), None);

        record(&repo, &config(), &[(1, branch("spr/test/first"))]);
        assert_eq!(head(&repo, &config(), 1), Some(tip));

        let moved = commit(&repo, "two");
        repo.reference(TIP, moved, true, "").unwrap();
        assert_eq!(head(&repo, &config(), 1), Some(moved));

        repo.find_reference(TIP).unwrap().delete().unwrap();
        assert_eq!(head(&repo, &config(), 1), None);
    }

    #[test]
    fn a_link_to_another_branch_is_rewritten() {
        let (_dir, repo, _) = repo(&["spr/test/first", "spr/test/second"]);
        record(&repo, &config(), &[(1, branch("spr/test/second"))]);
        record(&repo, &config(), &[(1, branch("spr/test/first"))]);

        let link = repo.find_reference("refs/spr/acme/widgets/pull/1").unwrap();
        assert_eq!(link.symbolic_target().unwrap(), Some(TIP));
    }

    /// A name that is free again is given to the next change with that title.
    #[test]
    fn a_branch_that_comes_back_is_only_the_new_pull_requests() {
        let (_dir, repo, tip) = repo(&["spr/test/first"]);
        record(&repo, &config(), &[(1, branch("spr/test/first"))]);
        record(&repo, &config(), &[(2, branch("spr/test/first"))]);

        assert_eq!(head(&repo, &config(), 1), None);
        assert_eq!(head(&repo, &config(), 2), Some(tip));
    }

    #[test]
    fn what_cannot_be_a_link_is_not_written() {
        let (_dir, repo, _) = repo(&["spr/test/first"]);
        for name in ["", "../heads/main", "a..b", "a b", "not/fetched"] {
            record(&repo, &config(), &[(1, branch(name))]);
            assert!(links(&repo).is_empty(), "{name:?}");
        }
        assert!(write(&repo, &config(), 1, &branch("a..b")).is_err());

        // A ref in the way of the directory the links go in.
        let tip = repo.refname_to_id(TIP).unwrap();
        repo.reference("refs/spr/acme/widgets/pull", tip, false, "")
            .unwrap();
        assert!(write(&repo, &config(), 1, &branch("spr/test/first")).is_err());
        record(&repo, &config(), &[(1, branch("spr/test/first"))]);
        assert_eq!(links(&repo), ["refs/spr/acme/widgets/pull"]);
    }

    #[test]
    fn a_link_to_anything_but_the_remote_is_not_followed() {
        let (_dir, repo, tip) = repo(&[]);
        for elsewhere in ["refs/heads/main", "refs/remotes/upstream/main"] {
            repo.reference(elsewhere, tip, true, "").unwrap();
            repo.reference_symbolic("refs/spr/acme/widgets/pull/1", elsewhere, true, "")
                .unwrap();
            assert_eq!(head(&repo, &config(), 1), None, "{elsewhere}");
        }
        repo.find_reference("refs/spr/acme/widgets/pull/1")
            .unwrap()
            .delete()
            .unwrap();
        repo.reference("refs/spr/acme/widgets/pull/1", tip, true, "")
            .unwrap();
        assert_eq!(head(&repo, &config(), 1), None);
    }

    #[test]
    fn only_dangling_links_are_swept_and_nothing_else_is() {
        let (_dir, repo, _) = repo(&["spr/test/first"]);
        record(&repo, &config(), &[(1, branch("spr/test/first"))]);
        for dangling in [
            "refs/spr/acme/widgets/pull/2",
            "refs/spr/other/2",
            "refs/remotes/x/HEAD",
        ] {
            repo.reference_symbolic(dangling, "refs/remotes/origin/gone", true, "")
                .unwrap();
        }

        remove_dangling(&repo, &config());
        assert_eq!(
            links(&repo),
            ["refs/spr/acme/widgets/pull/1", "refs/spr/other/2"]
        );
        assert!(repo.find_reference("refs/remotes/x/HEAD").is_ok());
    }

    #[test]
    fn a_link_is_removed_by_number_or_by_branch() {
        let (_dir, repo, _) = repo(&["spr/test/first", "spr/test/second", "spr/test/third"]);
        let heads = [
            (1, branch("spr/test/first")),
            (2, branch("spr/test/second")),
            (12, branch("spr/test/third")),
        ];
        record(&repo, &config(), &heads);

        remove(&repo, &config(), 2);
        remove(&repo, &config(), 3);
        assert_eq!(
            links(&repo),
            [
                "refs/spr/acme/widgets/pull/1",
                "refs/spr/acme/widgets/pull/12"
            ]
        );
        remove_branch(&repo, &config(), &branch("spr/test/first"));
        assert_eq!(links(&repo), ["refs/spr/acme/widgets/pull/12"]);
    }

    /// The numbers mean something else in another repository.
    #[test]
    fn a_link_is_only_the_configured_repositorys() {
        let (_dir, repo, tip) = repo(&["spr/test/first"]);
        record(&repo, &config(), &[(1, branch("spr/test/first"))]);

        let configured = |owner: &str, name: &str, remote: &str| Config {
            owner: owner.into(),
            repo: name.into(),
            remote_name: remote.into(),
            ..config()
        };
        for (other, found) in [
            (configured("Acme", "Widgets", "origin"), Some(tip)),
            (configured("acme", "gadgets", "origin"), None),
            (configured("other", "widgets", "origin"), None),
            (configured("acme", "widgets", "upstream"), None),
        ] {
            assert_eq!(
                head(&repo, &other, 1),
                found,
                "{}/{}",
                other.owner,
                other.repo
            );
        }

        // Nor does another one's listing take it away.
        repo.find_reference(TIP).unwrap().delete().unwrap();
        remove_dangling(&repo, &configured("acme", "gadgets", "origin"));
        assert_eq!(links(&repo), ["refs/spr/acme/widgets/pull/1"]);
    }

    /// Neither another process holding a ref nor a directory that cannot be
    /// written to is a panic, and the rest is still recorded where it can be.
    #[cfg(unix)]
    #[test]
    fn a_repository_that_cannot_be_written_to_is_only_warned_about() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, repo, tip) = repo(&["spr/test/first", "spr/test/second"]);
        let heads = [
            (1, branch("spr/test/first")),
            (2, branch("spr/test/second")),
        ];
        let directory = dir.path().join("refs/spr/acme/widgets/pull");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("1.lock"), "").unwrap();
        assert!(write(&repo, &config(), 1, &heads[0].1).is_err());
        record(&repo, &config(), &heads);
        assert_eq!(head(&repo, &config(), 1), None);
        assert_eq!(head(&repo, &config(), 2), Some(tip));

        std::fs::remove_file(directory.join("1.lock")).unwrap();
        let allow = |mode| {
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        allow(0o555);
        record(&repo, &config(), &heads);
        remove(&repo, &config(), 2);
        allow(0o755);
        assert_eq!(head(&repo, &config(), 1), None);
        assert_eq!(head(&repo, &config(), 2), Some(tip));
    }

    /// The old branch is known not to be the pull request's any more, whether or
    /// not the new one is here.
    #[test]
    fn a_link_is_dropped_when_the_pull_requests_branch_is_one_not_fetched() {
        let (_dir, repo, _) = repo(&["spr/test/first"]);
        record(&repo, &config(), &[(1, branch("spr/test/first"))]);
        record(&repo, &config(), &[(1, branch("spr/test/renamed"))]);
        assert!(links(&repo).is_empty());
    }

    /// GitHub allows names that git does not allow in a ref.
    #[test]
    fn any_repository_name_has_links_of_its_own() {
        let (_dir, repo, tip) = repo(&["spr/test/first"]);
        let named = |owner: &str, name: &str| Config {
            owner: owner.into(),
            repo: name.into(),
            ..config()
        };
        let configs = [
            named("acme", ".github"),
            named("acme", "github"),
            named("acme", "a..b"),
            named("acme", "widgets.lock"),
            named("acme", "end."),
            named("acme", "next.js"),
            named("..", ".."),
        ];
        for (number, config) in (1..).zip(&configs) {
            record(&repo, config, &[(number, branch("spr/test/first"))]);
        }
        for (number, config) in (1..).zip(&configs) {
            for other in 1..=configs.len() as u64 {
                let found = head(&repo, config, other);
                assert_eq!(found, (other == number).then_some(tip), "{}", config.repo);
            }
        }
        assert!(links(&repo).contains(&"refs/spr/acme/next.js/pull/6".to_string()));
        for (number, config) in (1..).zip(&configs) {
            remove(&repo, config, number);
        }
        assert!(links(&repo).is_empty());
        assert!(repo.find_reference(TIP).is_ok());
    }

    #[test]
    fn one_link_that_cannot_be_removed_does_not_keep_the_others() {
        let (dir, repo, _) = repo(&["spr/test/first"]);
        for number in [1, 2, 3] {
            let name = format!("refs/spr/acme/widgets/pull/{number}");
            repo.reference_symbolic(&name, "refs/remotes/origin/gone", true, "")
                .unwrap();
        }
        std::fs::write(dir.path().join("refs/spr/acme/widgets/pull/1.lock"), "").unwrap();
        assert!(remove_where(&repo, &config(), |_| true).is_err());
        assert_eq!(links(&repo), ["refs/spr/acme/widgets/pull/1"]);
    }
}
