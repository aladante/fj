//! The Actions runs for one commit, and whether any workflow could have run.
//! Used by `fj pr checks --watch` to find every job for a pull request's head.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode};
use serde::Deserialize;

use crate::api::workflow_logs::{parse_run_jobs, WorkflowRunJob};
use crate::client::{ApiError, Client};

/// The fields of a run that the wait judges on. Defaulted like `WorkflowRun`
/// because queued rows omit some of them.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ShaRun {
    #[serde(default)]
    pub id: u64,
    #[serde(default, alias = "index_in_repo")]
    pub run_number: u64,
    #[serde(default, alias = "commit_sha")]
    pub head_sha: String,
    #[serde(default, deserialize_with = "crate::api::serde_util::string_or_number")]
    pub workflow_id: String,
    #[serde(default, alias = "event_name")]
    pub event: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default, alias = "created")]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub need_approval: bool,
}

impl ShaRun {
    /// One status: Gitea reports `completed` beside a `conclusion`.
    pub fn outcome(&self) -> &str {
        match self.conclusion.as_deref() {
            Some(c) if !c.is_empty() && (self.status.is_empty() || self.status == "completed") => c,
            _ => &self.status,
        }
    }
}

/// Runs for one SHA. `complete` is false when the page cap was reached, or the
/// server ignored the `head_sha` filter and the matching runs may sit further
/// back than the pages read.
#[derive(Debug, Clone, Default)]
pub struct ShaRuns {
    pub runs: Vec<ShaRun>,
    pub complete: bool,
    /// The first page answered 404 or 403: Actions is off for the
    /// repository, the route does not exist, or the token cannot see runs.
    /// Commit statuses are then the only source.
    pub unavailable: bool,
}

#[derive(Deserialize)]
struct RunPage {
    #[serde(default)]
    workflow_runs: Vec<ShaRun>,
    #[serde(default)]
    total_count: u64,
}

/// Every run whose head is `sha`, newest first, reading at most `max_pages`
/// pages of 50. Rows for other commits are dropped here, so a server that
/// ignores the filter still yields only this commit's runs.
pub async fn runs_for_sha(
    client: &Client,
    owner: &str,
    name: &str,
    sha: &str,
    max_pages: u32,
) -> Result<ShaRuns> {
    let path = format!("{}/actions/runs", crate::api::repo_path(owner, name));
    let mut out = ShaRuns::default();
    let mut seen = std::collections::HashSet::new();
    let mut read = 0usize;
    for page in 1..=max_pages.max(1) {
        // `limit` is ignored without `page`, so both always go out.
        let query = vec![
            ("head_sha".to_string(), sha.to_string()),
            ("page".to_string(), page.to_string()),
            ("limit".to_string(), "50".to_string()),
        ];
        let list: RunPage = match client.json(Method::GET, &path, &query, None::<&()>).await {
            Ok(list) => list,
            // Actions off, the route missing, or runs hidden from this token.
            Err(err)
                if page == 1
                    && (is_status(&err, StatusCode::NOT_FOUND)
                        || is_status(&err, StatusCode::FORBIDDEN)) =>
            {
                out.unavailable = true;
                out.complete = true;
                return Ok(out);
            }
            Err(err) => return Err(err).context("listing workflow runs for the head commit"),
        };
        if list.workflow_runs.is_empty() {
            out.complete = true;
            return Ok(out);
        }
        let mut fresh = 0usize;
        let mut filtered = true;
        for run in list.workflow_runs {
            read += 1;
            if !sha_matches(&run.head_sha, sha) {
                filtered = false;
                continue;
            }
            if seen.insert(run.id) {
                fresh += 1;
                out.runs.push(run);
            }
        }
        // A filtering server answers everything it has for the SHA; the count
        // says whether more pages remain. A repeated page means `page` was
        // ignored, so stop without claiming completeness.
        if filtered && (read as u64) >= list.total_count {
            out.complete = true;
            return Ok(out);
        }
        if filtered && fresh == 0 {
            return Ok(out);
        }
    }
    Ok(out)
}

/// The jobs of one run by its API id. Errors keep their [`ApiError`], so a
/// caller can tell a server hiccup from a missing route.
pub async fn jobs_for_run(
    client: &Client,
    owner: &str,
    name: &str,
    run_id: u64,
) -> Result<Vec<WorkflowRunJob>> {
    let path = format!(
        "{}/actions/runs/{run_id}/jobs",
        crate::api::repo_path(owner, name)
    );
    let value: serde_json::Value = client.json(Method::GET, &path, &[], None::<&()>).await?;
    parse_run_jobs(value)
}

fn sha_matches(row: &str, wanted: &str) -> bool {
    !row.is_empty() && (row == wanted || (row.len() < wanted.len() && wanted.starts_with(row)))
}

fn is_status(err: &anyhow::Error, status: StatusCode) -> bool {
    err.chain()
        .find_map(|c| c.downcast_ref::<ApiError>())
        .is_some_and(|e| e.status == status)
}

/// Whether the commit `git_ref` carries any workflow file, which is what
/// Forgejo reads for a pull request's events. `None` when that cannot be read.
pub async fn has_workflows_at(
    client: &Client,
    owner: &str,
    name: &str,
    git_ref: &str,
) -> Option<bool> {
    #[derive(Deserialize)]
    struct Item {
        #[serde(default)]
        name: String,
        #[serde(default, rename = "type")]
        kind: String,
    }
    let query = vec![("ref".to_string(), git_ref.to_string())];
    for dir in [".forgejo/workflows", ".github/workflows"] {
        let path = format!("{}/contents/{dir}", crate::api::repo_path(owner, name));
        let res = client
            .request(Method::GET, &path, &query, None)
            .await
            .ok()?;
        if res.status() == StatusCode::NOT_FOUND {
            continue;
        }
        if !res.status().is_success() {
            return None;
        }
        let items: Vec<Item> = res.json().await.ok()?;
        if items.iter().any(|it| {
            it.kind == "file" && (it.name.ends_with(".yml") || it.name.ends_with(".yaml"))
        }) {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_prefers_a_gitea_conclusion_over_completed() {
        let run = ShaRun {
            status: "completed".into(),
            conclusion: Some("failure".into()),
            ..ShaRun::default()
        };
        assert_eq!(run.outcome(), "failure");
        let forgejo = ShaRun {
            status: "running".into(),
            ..ShaRun::default()
        };
        assert_eq!(forgejo.outcome(), "running");
    }

    #[test]
    fn run_decodes_forgejo_field_names() {
        let run: ShaRun = serde_json::from_value(serde_json::json!({
            "id": 78742, "index_in_repo": 673, "commit_sha": "b890acbe",
            "workflow_id": "ci.yml", "event": "push", "trigger_event": "push", "status": "success",
            "created": "2026-11-22T17:45:38Z", "need_approval": false
        }))
        .unwrap();
        assert_eq!((run.id, run.run_number), (78742, 673));
        assert_eq!(run.head_sha, "b890acbe");
        assert_eq!(run.event, "push");
        assert!(run.created_at.is_some());
    }

    async fn client(server: &wiremock::MockServer) -> Client {
        let base = url::Url::parse(&format!("{}/api/v1/", server.uri())).unwrap();
        Client::for_base_url(base, "t".into()).unwrap()
    }

    #[tokio::test]
    async fn a_server_ignoring_the_sha_filter_is_matched_client_side_within_the_page_cap() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let page = |ids: [u64; 2], sha: &str| {
            serde_json::json!({
                "workflow_runs": ids.iter().map(|id| serde_json::json!({
                    "id": id, "commit_sha": if *id == 7 { sha } else { "other" }
                })).collect::<Vec<_>>(),
                "total_count": 500
            })
        };
        for (n, ids) in [(1, [9, 8]), (2, [7, 6]), (3, [5, 4])] {
            Mock::given(method("GET"))
                .and(path("/api/v1/repos/o/r/actions/runs"))
                .and(wiremock::matchers::query_param("page", n.to_string()))
                .respond_with(ResponseTemplate::new(200).set_body_json(page(ids, "abc")))
                .mount(&server)
                .await;
        }
        let got = runs_for_sha(&client(&server).await, "o", "r", "abc", 2)
            .await
            .unwrap();
        assert_eq!(got.runs.iter().map(|r| r.id).collect::<Vec<_>>(), vec![7]);
        assert!(!got.complete);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_404_or_403_on_the_first_page_means_actions_is_unavailable() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        for code in [404, 403] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(code))
                .mount(&server)
                .await;
            let got = runs_for_sha(&client(&server).await, "o", "r", "abc", 4)
                .await
                .unwrap();
            assert!(got.unavailable && got.runs.is_empty(), "{code}");
        }
    }

    #[tokio::test]
    async fn a_404_on_a_later_page_is_an_error_for_the_caller_to_retry() {
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "workflow_runs": [{"id": 1, "commit_sha": "abc"}], "total_count": 60
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = runs_for_sha(&client(&server).await, "o", "r", "abc", 4)
            .await
            .unwrap_err();
        assert!(is_status(&err, StatusCode::NOT_FOUND));
    }

    #[test]
    fn sha_match_accepts_full_or_abbreviated_rows_only() {
        assert!(sha_matches("abc123", "abc123"));
        assert!(sha_matches("abc1", "abc123"));
        assert!(!sha_matches("", "abc123"));
        assert!(!sha_matches("def456", "abc123"));
    }
}
