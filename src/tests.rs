//! Exercise both sides of the bridge, from the input artifact to the final GitLab update.
use std::io::{Cursor, Write};
use std::time::Duration;

use gitlab_runner::{GitlabLayer, RunnerBuilder};
use gitlab_runner_mock::{
    GitlabRunnerMock, MockJob, MockJobState, MockJobStepName, MockJobStepWhen,
};
use serde_json::{Value, json};
use tracing::instrument::WithSubscriber;
use tracing_subscriber::prelude::*;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zip::{ZipWriter, write::SimpleFileOptions};

const TOKEN: &str = "masked-lava-token";

async fn run_job(lava: &MockServer, command: &str) -> MockJob {
    let gitlab = GitlabRunnerMock::start().await;
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    for (path, data) in [
        ("job.yaml", "job_name: test"),
        ("jobs.json", r#"{"jobids":[1,2]}"#),
    ] {
        archive
            .start_file(path, SimpleFileOptions::default())
            .unwrap();
        archive.write_all(data.as_bytes()).unwrap();
    }
    let inputs = gitlab.add_completed_job("inputs".into(), archive.finish().unwrap().into_inner());
    let mut builder = gitlab.job_builder("test".into());
    builder.dependency(inputs);
    builder.add_variable("LAVA_URL".into(), lava.uri(), false, false);
    builder.add_variable("LAVA_TOKEN".into(), TOKEN.into(), false, true);
    builder.add_step(
        MockJobStepName::Script,
        vec![command.into()],
        60,
        MockJobStepWhen::Always,
        false,
    );
    let job = builder.build();
    gitlab.enqueue_job(job.clone());

    let dir = tempfile::tempdir().unwrap();
    let (layer, jobs) = GitlabLayer::new();
    let mut runner = RunnerBuilder::new(gitlab.uri(), gitlab.runner_token(), dir.path(), jobs)
        .build()
        .await;
    async {
        assert!(runner.request_job(super::new_job).await.unwrap());
        tokio::time::timeout(Duration::from_secs(10), runner.drain())
            .await
            .unwrap();
    }
    .with_subscriber(tracing_subscriber::Registry::default().with(layer))
    .await;
    job
}

fn finished(id: i64, health: &str) -> Value {
    json!({
        "id": id, "submitter": "test", "viewing_groups": [], "description": "test",
        "health_check": false, "tags": [], "submit_time": "2026-01-01T00:00:00Z",
        "state": "Finished", "health": health, "priority": 0, "definition": "",
        "original_definition": "", "multinode_definition": "", "failure_tags": [],
    })
}

async fn page(lava: &MockServer, suffix: &str, rows: Vec<Value>) {
    Mock::given(method("GET"))
        .and(path(format!("/api/v0.2/jobs/{suffix}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "count": rows.len(), "next": null, "results": rows
        })))
        .mount(lava)
        .await;
}

async fn junit(lava: &MockServer, id: i64, failures: u32) {
    Mock::given(method("GET"))
        .and(path(format!("/api/v0.2/jobs/{id}/junit/")))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            r#"<testsuites tests="1" errors="0" failures="{failures}"/>"#
        )))
        .mount(lava)
        .await;
}

#[tokio::test]
async fn submit_checks_the_second_job_even_when_the_first_passed() {
    let lava = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v0.2/jobs/"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "message": "Created", "job_ids": [1, 2]
        })))
        .mount(&lava)
        .await;
    page(
        &lava,
        "",
        vec![finished(1, "Complete"), finished(2, "Complete")],
    )
    .await;
    junit(&lava, 1, 0).await;
    junit(&lava, 2, 1).await;
    page(&lava, "2/tests/", vec![]).await;

    let job = run_job(&lava, "submit job.yaml").await;
    assert_eq!(job.state(), MockJobState::Failed);
    assert_eq!(job.failure_reason().as_deref(), Some("script_failure"));
    assert_eq!(job.exit_code(), Some(1));
}

#[tokio::test]
async fn monitor_reports_infrastructure_without_a_retry_reason_and_masks_the_summary() {
    let lava = MockServer::start().await;
    page(
        &lava,
        "",
        vec![finished(1, "Incomplete"), finished(2, "Complete")],
    )
    .await;
    junit(&lava, 2, 0).await;
    let metadata = json!({
        "definition": "lava", "case": "job", "result": "fail",
        "error_type": "Infrastructure", "error_msg": format!("boot failed {TOKEN}"),
    });
    page(
        &lava,
        "1/tests/",
        vec![json!({
            "id": 1, "name": "job", "result": "fail", "unit": "", "suite": 1,
            "logged": "2026-01-01T00:00:00Z", "resource_uri": "", "metadata": metadata.to_string(),
        })],
    )
    .await;

    let job = run_job(&lava, "monitor-file jobs.json").await;
    assert_eq!(job.state(), MockJobState::Failed);
    assert_eq!(job.failure_reason(), None);
    assert_eq!(job.exit_code(), Some(3));
    let trace = String::from_utf8(job.log()).unwrap();
    assert!(trace.contains("[Infrastructure]: boot failed [MASKED]"));
    assert!(!trace.contains(TOKEN));
}

#[tokio::test]
async fn submission_outage_uses_the_older_gitlab_fallback() {
    let lava = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v0.2/jobs/"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&lava)
        .await;

    // The mock coordinator does not advertise runner_external_dependency_failure.
    let job = run_job(&lava, "submit job.yaml").await;
    assert_eq!(job.state(), MockJobState::Failed);
    assert_eq!(
        job.failure_reason().as_deref(),
        Some("runner_system_failure")
    );
    assert_eq!(job.exit_code(), Some(4));
}
