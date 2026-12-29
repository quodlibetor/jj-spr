/*
 * Copyright (c) Radical HQ Limited
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A Jujutsu subcommand for submitting and updating GitHub Pull Requests from
//! local Jujutsu commits that may be amended and rebased. Pull Requests can be
//! stacked to allow for a series of code reviews of interdependent code.

use clap::{Parser, Subcommand};
use jj_spr::{
    commands,
    config::{get_auth_token, get_config_bool, get_config_value},
    error::{Error, Result, ResultExt},
    output::output,
};
use reqwest::{self, header};

#[derive(Parser, Debug)]
#[clap(
    name = "jj-spr",
    version = env!("JJ_SPR_VERSION"),
    about = "Jujutsu subcommand: Submit pull requests for individual, amendable, rebaseable commits to GitHub"
)]
pub struct Cli {
    /// GitHub personal access token (if not given taken from jj config
    /// spr.githubAuthToken)
    #[clap(long)]
    github_auth_token: Option<String>,

    /// GitHub repository ('org/name', if not given taken from config
    /// spr.githubRepository)
    #[clap(long)]
    github_repository: Option<String>,

    /// prefix to be used for branches created for pull requests (if not given
    /// taken from jj config spr.branchPrefix, defaulting to
    /// 'spr/<GITHUB_USERNAME>/')
    #[clap(long)]
    branch_prefix: Option<String>,

    #[clap(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Interactive assistant for configuring spr in a local GitHub-backed Git
    /// repository
    Init,

    /// Create a new or update an existing Pull Request on GitHub from the
    /// current HEAD commit
    Diff(commands::diff::DiffOptions),

    /// Reformat commit message
    Format(commands::format::FormatOptions),

    /// Land a reviewed Pull Request
    Land(commands::land::LandOptions),

    /// Update local commit message with content on GitHub
    Amend(commands::amend::AmendOptions),

    /// List open Pull Requests on GitHub and their review decision
    List(commands::list::ListOptions),

    /// Create a new branch with the contents of an existing Pull Request
    Patch(commands::patch::PatchOptions),

    /// Close a Pull request
    Close(commands::close::CloseOptions),

    /// Remove orphan SPR branches from the remote
    Cleanup(commands::cleanup::CleanupOptions),
}

#[derive(Debug, thiserror::Error)]
pub enum OptionsError {
    #[error("GitHub repository must be given as 'OWNER/REPO', but given value was '{0}'")]
    InvalidRepository(String),
}

pub async fn spr(cli: Cli) -> Result<()> {
    if let Commands::Init = cli.command {
        return commands::init::init().await;
    }

    // Discover the Jujutsu workspace root and find its Git backend
    let current_dir = std::env::current_dir()?;
    let jj = jj_spr::jj::Jujutsu::new(current_dir)
        .context("could not initialize Jujutsu backend".to_owned())?;
    let jj = match &cli.command {
        Commands::List(opts) if opts.is_local() => jj.ignoring_working_copy(),
        _ => jj,
    };

    let git_config = jj.git_repo.config()?;

    // Try to get config from jj first, fall back to git config
    let github_repository = match cli.github_repository {
        Some(v) => Ok(v),
        None => {
            // Try jj config first
            if let Ok(output) = std::process::Command::new("jj")
                .args([
                    "--ignore-working-copy",
                    "config",
                    "get",
                    "spr.githubRepository",
                ])
                .output()
            {
                if output.status.success() {
                    Ok(String::from_utf8(output.stdout)?.trim().to_string())
                } else {
                    git_config.get_string("spr.githubRepository")
                }
            } else {
                git_config.get_string("spr.githubRepository")
            }
        }
    }?;

    let (github_owner, github_repo) = {
        let captures = lazy_regex::regex!(r#"^([\w\-\.]+)/([\w\-\.]+)$"#)
            .captures(&github_repository)
            .ok_or_else(|| OptionsError::InvalidRepository(github_repository.clone()))?;
        (
            captures.get(1).unwrap().as_str().to_string(),
            captures.get(2).unwrap().as_str().to_string(),
        )
    };

    let github_remote_name = get_config_value("spr.githubRemoteName", &git_config)
        .unwrap_or_else(|| "origin".to_string());
    let github_master_branch = get_config_value("spr.githubMasterBranch", &git_config)
        .unwrap_or_else(|| "main".to_string());
    let branch_prefix = get_config_value("spr.branchPrefix", &git_config)
        .ok_or_else(|| Error::new("spr.branchPrefix must be configured".to_string()))?;
    let require_approval = get_config_bool("spr.requireApproval", &git_config).unwrap_or(false);
    let land_with_unmet_requirements =
        get_config_bool("spr.landWithUnmetRequirements", &git_config).unwrap_or(false);
    let stack_display = get_config_value("spr.stackDisplay", &git_config)
        .map(|value| value.parse())
        .transpose()?
        .unwrap_or_default();
    // The two settings are not independent — see `resolve_base_strategy`, which
    // is where that is said, so that nothing downstream has to ask about the
    // combination.
    let base_strategy = jj_spr::config::resolve_base_strategy(
        stack_display,
        get_config_value("spr.baseStrategy", &git_config)
            .map(|value| value.parse())
            .transpose()?,
    )?;
    let land_strategy = get_config_value("spr.landStrategy", &git_config)
        .map(|value| value.parse())
        .transpose()?
        .unwrap_or_default();

    let config = jj_spr::config::Config {
        land_with_unmet_requirements,
        base_strategy,
        stack_display,
        land_strategy,
        ..jj_spr::config::Config::new(
            github_owner,
            github_repo,
            github_remote_name,
            github_master_branch,
            branch_prefix,
            require_approval,
        )
    };

    if let Commands::Format(opts) = cli.command {
        return commands::format::format(opts, &jj, &config).await;
    }

    // Before the token is looked for, because this needs none.
    if let Commands::List(opts) = &cli.command
        && opts.is_local()
    {
        return commands::list::list_local(opts, &jj, &config);
    }

    let github_auth_token = match cli.github_auth_token {
        Some(v) => v,
        None => get_auth_token(&git_config)
            .ok_or_else(|| Error::new("GitHub auth token must be configured".to_string()))?,
    };

    octocrab::initialise(
        octocrab::OctocrabBuilder::default()
            .personal_token(github_auth_token.clone())
            .build()?,
    );

    let mut headers = header::HeaderMap::new();
    headers.insert(header::ACCEPT, "application/json".parse()?);
    headers.insert(
        header::USER_AGENT,
        format!("spr/{}", env!("CARGO_PKG_VERSION")).try_into()?,
    );
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {}", github_auth_token).parse()?,
    );

    let graphql_client = reqwest::Client::builder()
        .default_headers(headers)
        .build()?;

    let gh = jj_spr::github::GitHub::new(
        config.clone(),
        jj.git_repo.path().to_owned(),
        graphql_client.clone(),
    );

    match cli.command {
        Commands::Diff(opts) => commands::diff::diff(opts, &jj, &gh, &config).await?,
        Commands::Land(opts) => commands::land::land(opts, &jj, &gh, &config).await?,
        Commands::Amend(opts) => commands::amend::amend(opts, &jj, &gh, &config).await?,
        Commands::List(opts) => commands::list::list(opts, graphql_client, &jj, &config).await?,
        Commands::Patch(opts) => commands::patch::patch(opts, &jj, &gh, &config).await?,
        Commands::Close(opts) => commands::close::close(opts, &jj, &gh, &config).await?,
        Commands::Cleanup(opts) => commands::cleanup::cleanup(opts, &jj, &gh, &config).await?,
        // The following commands are executed above and return from this
        // function before it reaches this match.
        Commands::Init | Commands::Format(_) => (),
    };

    Ok::<_, Error>(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    // What `list` prints may be read by a program, which must not find an error
    // in it.
    let errors_to_stderr = matches!(cli.command, Commands::List(_));

    if let Err(error) = spr(cli).await {
        for message in error.messages() {
            if errors_to_stderr {
                eprintln!("error: {message}");
            } else {
                output("🛑", message)?;
            }
        }
        std::process::exit(1);
    }

    Ok(())
}
