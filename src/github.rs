use std::collections::HashMap;

use chrono::{Local, Utc};
use git2::Remote;
use octocrab::{
    Octocrab,
    models::{
        Status,
        checks::CheckRun,
        issues,
        pulls::{Comment, PullRequest, Review},
        repos::RepoCommit,
    },
    params::repos::Commitish,
};
use serde::Serialize;

use crate::socket::EventLog;

#[derive(Debug, PartialEq, Eq, Hash)]
pub enum EventKey {
    ReviewComment(u64),
    ConversationComment(u64),
    CheckRun(u64),
    HeadCommit,
    Review(u64),
    Status(u64),
}

#[derive(serde::Serialize, Debug, PartialEq)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum Event {
    ReviewComment(Comment),
    ConversationComment(issues::Comment),
    CheckRun(CheckRun),
    HeadCommit(RepoCommit),
    Review(Review),
    Status(Status),
}

#[derive(serde::Serialize, Debug, PartialEq)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
enum PR<'a> {
    PullRequest(&'a PullRequest),
}

impl Event {
    pub fn key(&self) -> EventKey {
        match self {
            Event::ReviewComment(e) => EventKey::ReviewComment(e.id.0),
            Event::ConversationComment(e) => EventKey::ConversationComment(e.id.0),
            Event::CheckRun(e) => EventKey::CheckRun(e.id.0),
            Event::Review(e) => EventKey::Review(e.id.0),
            Event::Status(e) => EventKey::Status(e.id.map_or(0, |id| id.0)),
            Event::HeadCommit(_) => EventKey::HeadCommit,
        }
    }
}

macro_rules! impl_event_from {
    ($($ty:ty => $variant:ident),* $(,)?) => {
        $(
            impl From<$ty> for Event {
                fn from(value: $ty) -> Self {
                    Self::$variant(value)
                }
            }
        )*
    };
}

impl_event_from! {
    Comment => ReviewComment,
    issues::Comment => ConversationComment,
    CheckRun => CheckRun,
    RepoCommit => HeadCommit,
    Review => Review,
    Status => Status,
}

#[derive(Debug)]
pub struct ReportState {
    pr: PullRequest,
    fetched_at: Option<chrono::DateTime<Utc>>,
    events: HashMap<EventKey, Event>,
    socket_events: Option<EventLog>,
}

impl ReportState {
    pub fn new(pr: PullRequest, socket_events: Option<EventLog>) -> Self {
        let ret = Self {
            pr,
            fetched_at: None,
            events: HashMap::with_capacity(6),
            socket_events,
        };
        ret.emit(&PR::PullRequest(&ret.pr));
        ret
    }

    pub fn maybe_update_pr(&mut self, pr: PullRequest) {
        if self.pr == pr {
            return;
        }

        self.emit(&PR::PullRequest(&pr));
        self.pr = pr;
    }

    fn emit<T: Serialize>(&self, event: &T) {
        let json = serde_json::to_string(event).expect("Unable to write json");
        println!("{json}");
        if let Some(events) = &self.socket_events {
            events.push(format!("{json}\n"));
        }
    }

    pub fn maybe_set_event(&mut self, event: Event) {
        if self.events.get(&event.key()).is_some_and(|e| e == &event) {
            return;
        }
        self.emit(&event);
        self.events.insert(event.key(), event);
    }

    pub async fn refresh(
        &mut self,
        octocrab: &Octocrab,
        owner: &str,
        repo: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let loop_start = Local::now().to_utc();

        let (reviews, comments, checks, issue_comments, commit, statuses) = tokio::try_join!(
            async {
                octocrab
                    .all_pages(
                        octocrab
                            .pulls(owner, repo)
                            .list_reviews(self.pr.number)
                            .per_page(100)
                            .send()
                            .await?,
                    )
                    .await
            },
            async {
                octocrab
                    .all_pages(
                        octocrab
                            .pulls(owner, repo)
                            .list_comments(Some(self.pr.number))
                            .per_page(100)
                            .since(self.fetched_at.or(self.pr.created_at).expect("No date"))
                            .send()
                            .await?,
                    )
                    .await
            },
            async { fetch_check_runs(octocrab, owner, repo, &self.pr.head.sha).await },
            async {
                octocrab
                    .all_pages(
                        octocrab
                            .issues(owner, repo)
                            .list_comments(self.pr.number)
                            .per_page(100)
                            .since(self.fetched_at.or(self.pr.created_at).expect("No date"))
                            .send()
                            .await?,
                    )
                    .await
            },
            async { octocrab.commits(owner, repo).get(&self.pr.head.sha).await },
            async {
                octocrab
                    .all_pages(
                        octocrab
                            .repos(owner, repo)
                            .list_statuses(self.pr.head.sha.to_owned())
                            .per_page(100)
                            .send()
                            .await?,
                    )
                    .await
            }
        )?;

        self.fetched_at = Some(loop_start);
        self.maybe_set_event(commit.into());
        for review in reviews {
            self.maybe_set_event(review.into());
        }

        for status in statuses {
            self.maybe_set_event(status.into());
        }

        for comment in comments {
            self.maybe_set_event(comment.into());
        }

        for check in checks {
            self.maybe_set_event(check.into());
        }

        for issue_comment in issue_comments {
            self.maybe_set_event(issue_comment.into());
        }

        Ok(())
    }
}

pub struct GithubOrigin<'a>(pub &'a str, pub &'a str);
impl<'a> GithubOrigin<'a> {
    pub fn from_remote(remote: &'a Remote) -> Result<Self, Box<dyn std::error::Error>> {
        let url = remote.url().expect("Unable to read remote");
        let slug = url
            .strip_prefix("https://github.com/")
            .or_else(|| url.strip_prefix("git@github.com:"))
            .or_else(|| url.strip_prefix("ssh://git@github.com/"))
            .ok_or("unsupported GitHub remote URL")?;

        let slug = slug.strip_suffix(".git").unwrap_or(slug);
        let (owner, repo) = slug.split_once('/').ok_or("invalid remote URL")?;

        Ok(GithubOrigin(owner, repo))
    }
}

pub async fn fetch_check_runs(
    octocrab: &octocrab::Octocrab,
    owner: &str,
    repo: &str,
    sha: &str,
) -> octocrab::Result<Vec<CheckRun>> {
    let mut checks = Vec::new();
    let mut page_number = 1u32;
    loop {
        let page = octocrab
            .checks(owner, repo)
            .list_check_runs_for_git_ref(Commitish(sha.to_owned()))
            .per_page(100)
            .page(page_number)
            .send()
            .await?;
        let is_empty = page.check_runs.is_empty();
        checks.extend(page.check_runs);
        if is_empty || checks.len() as u64 >= page.total_count {
            return Ok(checks);
        }
        page_number += 1;
    }
}
