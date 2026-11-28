use std::{collections::HashMap, env, time::Duration};

use clap::Parser;
use futures::{StreamExt, TryStreamExt, stream};
use git2::Repository;
use github_stream::{
    cli::Args,
    github::{GithubOrigin, ReportState},
    socket::{EventLog, SocketServer},
};
use octocrab::{models::pulls::PullRequest, params::State};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    // Register before binding so every visible socket has shutdown handlers.
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let socket = args.socket.as_deref().map(SocketServer::bind).transpose()?;
    let socket_events = socket.as_ref().map(SocketServer::events);
    tokio::select! {
        result = watch(args, socket_events) => result,
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
        _ = hangup.recv() => Ok(()),
    }
}

async fn watch(
    args: Args,
    socket_events: Option<EventLog>,
) -> Result<(), Box<dyn std::error::Error>> {
    let cwd = args
        .cwd
        .or(env::current_dir().ok())
        .expect("Failed to read cwd")
        .canonicalize()?;

    let local_repo = Repository::open(cwd)?;
    let remote = local_repo.find_remote("origin")?;
    let GithubOrigin(owner, repo) = GithubOrigin::from_remote(&remote)?;

    let octocrab = octocrab::Octocrab::builder()
        .personal_token(env::var("GITHUB_TOKEN")?)
        .build()?;

    let mut states: HashMap<u64, ReportState> = HashMap::new();
    loop {
        let pulls: Vec<PullRequest> = match args.pr {
            Some(number) => {
                vec![octocrab.pulls(owner, repo).get(number).await?]
            }
            None => {
                let head = local_repo.head()?;
                if !head.is_branch() {
                    continue;
                }
                let branch = head.shorthand()?;

                octocrab
                    .all_pages(
                        octocrab
                            .pulls(owner, repo)
                            .list()
                            .state(State::All)
                            .head(format!("{owner}:{branch}"))
                            .per_page(100)
                            .send()
                            .await?,
                    )
                    .await?
            }
        };

        for pr in pulls {
            match states.entry(pr.number) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().maybe_update_pr(pr);
                    entry.into_mut()
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(ReportState::new(pr, socket_events.clone()))
                }
            };
        }

        stream::iter(
            states
                .values_mut()
                .map(|s| s.refresh(&octocrab, owner, repo)),
        )
        .buffer_unordered(4)
        .try_collect::<Vec<()>>()
        .await?;

        tokio::time::sleep(Duration::from_secs(args.interval)).await;
    }
}
