use std::borrow::Cow;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashSet};
use std::io::{IsTerminal, Read};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use bytes::{Buf, Bytes};
use clap::Parser;
use colored::{Color, Colorize};
use futures::stream::{Stream, TryStreamExt};
use futures::{AsyncRead, AsyncReadExt, FutureExt, StreamExt};
use gitlab_runner::job::Job;
use gitlab_runner::{CancellableJobHandler, JobResult, Phase, UploadableFile};
use gitlab_runner::{GitlabLayer, RunnerBuilder, outputln};
use handlebars::Handlebars;
use lava_api::job::Health;
use lava_api::joblog::{JobLogError, JobLogLevel, JobLogMsg};
use lava_api::{Lava, job};
use masker::Masker;
use rand::random;
use serde::{Deserialize, Serialize};
use strum::{Display, EnumString};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::Level;
use tracing::{debug, info};
use tracing_subscriber::filter;
use tracing_subscriber::prelude::*;
use url::Url;

mod failure;
use failure::{Diagnostic, LavaFailure, collect_diagnostic, failure_summary};

#[cfg(test)]
mod tests;

mod throttled;
use throttled::{ThrottledLava, Throttler};

const MASK_PATTERN: &str = "[MASKED]";
const DIAGNOSTIC_TIMEOUT: Duration = Duration::from_secs(60);
const PAGE_RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
struct MonitorTimeout {
    next: Duration,
    max: Duration,
}

impl MonitorTimeout {
    fn new(initial: Duration, max: Duration) -> Self {
        MonitorTimeout { next: initial, max }
    }

    fn next_timeout(&mut self) -> Duration {
        self.next().unwrap()
    }
}

impl Iterator for MonitorTimeout {
    type Item = Duration;

    fn next(&mut self) -> Option<Self::Item> {
        let t = self.next.min(self.max);
        self.next = self.max.min(t * 2);

        /* Give a 25% random interval */
        let delta = t / 4;
        Some(t - delta / 2 + delta.mul_f32(random::<f32>()))
    }
}

#[test]
fn monitor_timeout() {
    let max = Duration::from_secs(600);
    let m = MonitorTimeout::new(Duration::from_secs(1), max);

    for (i, current) in m.take(20).enumerate() {
        // The expectation is that for each iteration the timeout median doubles and we start from
        // 1 second; maxing out at the maximum value
        let expected = Duration::from_secs(2u64.pow(i as u32)).min(max);
        assert!(
            current >= expected.mul_f32(0.75) && current < expected.mul_f32(1.25),
            "expected {:?} (+/- 25%), actual {:?}",
            expected,
            current
        );
    }
}

#[derive(Copy, Clone, Display, EnumString)]
#[strum(serialize_all = "lowercase")]
enum LogFormat {
    Pretty,
    Full,
    Compact,
    Json,
}

#[derive(Parser)]
struct Opts {
    #[clap(env = "GITLAB_URL")]
    server: Url,
    #[clap(env = "GITLAB_TOKEN")]
    token: String,
    #[clap(short, long, env = "RUNNER_LOG")]
    log: Option<String>,
    #[clap(long, env = "RUNNER_LOG_FORMAT")]
    log_format: Option<LogFormat>,
    #[clap(
        short,
        long,
        default_value = "4",
        env = "RUNNER_MAX_CONCURRENT_REQUESTS"
    )]
    max_concurrent_requests: usize,
}

#[derive(Deserialize, Debug, Clone)]
struct MonitorJobs {
    jobids: Vec<i64>,
}

#[derive(Clone, Debug, Serialize)]
struct TransformVariables<'a> {
    pub job: BTreeMap<&'a str, &'a str>,
}

#[derive(Debug)]
struct DisplayBox {
    width: usize,
    fg: Color,
}

impl DisplayBox {
    pub fn new(width: usize, fg: Color) -> Self {
        Self::edge(width, true, fg);
        Self { width, fg }
    }

    pub fn line<S, T>(&self, key: S, value: T)
    where
        S: AsRef<str>,
        T: AsRef<str>,
    {
        let kl = key.as_ref().len();
        let vl = value.as_ref().len();
        let total = kl + vl + 6; // two vertical bars, two edge spaces, colon space in centre
        let spacing = self.width.saturating_sub(total);
        let mut spacer = String::new();
        for _ in 0..spacing {
            spacer.push(' ');
        }
        let line = format!("| {}: {}{} |", key.as_ref(), value.as_ref(), spacer).color(self.fg);
        outputln!("{}", line);
    }

    pub fn end(self) {
        Self::edge(self.width, false, self.fg);
    }

    fn edge(width: usize, top: bool, fg: Color) {
        let mut line = String::new();
        let hyphens = width.saturating_sub(2);
        if top {
            line.push('/');
        } else {
            line.push('\\');
        }

        for _ in 0..hyphens {
            line.push('-');
        }

        if top {
            line.push('\\');
        } else {
            line.push('/');
        }
        outputln!("{}", line.color(fg));
    }
}

fn format_value(v: &serde_norway::Value) -> String {
    match v {
        serde_norway::Value::Null => "null".to_string(),
        serde_norway::Value::Bool(b) => b.to_string(),
        serde_norway::Value::Number(n) => n.to_string(),
        serde_norway::Value::String(s) => format!("\"{}\"", s),
        serde_norway::Value::Sequence(seq) => {
            let mut s = String::new();
            s.push_str("[ ");
            let mut first = true;
            for item in seq.iter() {
                if !first {
                    s.push_str(", ");
                    first = false;
                }
                s.push_str(&format_value(item));
            }
            s.push_str(" ]");
            s
        }
        serde_norway::Value::Mapping(map) => {
            let mut s = String::new();
            s.push_str("{ ");
            let mut first = true;
            for (k, v) in map.iter() {
                if !first {
                    s.push_str(", ");
                    first = false;
                }
                s = format!("{}{}: {}", s, format_value(k), format_value(v));
            }
            s.push_str(" }");
            s
        }
        serde_norway::Value::Tagged(t) => format!("{}: {}", t.tag, format_value(&t.value)),
    }
}

fn abbreviate_level(lvl: &JobLogLevel) -> &'static str {
    match lvl {
        JobLogLevel::Debug => "debug =>",
        JobLogLevel::Info => " info =>",
        JobLogLevel::Warning => " WARN =>",
        JobLogLevel::Error => "ERROR =>",
        JobLogLevel::Results => "  res =>",
        JobLogLevel::Target => "  OUT =>",
        JobLogLevel::Input => "   IN <=",
        JobLogLevel::Feedback => "fdbak =>",
        JobLogLevel::Exception => "EXCPT =>",
    }
}

fn color_for_level(lvl: &JobLogLevel) -> Color {
    match lvl {
        JobLogLevel::Debug => Color::Cyan,
        JobLogLevel::Info => Color::BrightBlue,
        JobLogLevel::Warning => Color::Yellow,
        JobLogLevel::Error => Color::Red,
        JobLogLevel::Results => Color::Green,
        JobLogLevel::Target => Color::White,
        JobLogLevel::Input => Color::BrightMagenta,
        JobLogLevel::Feedback => Color::Green,
        JobLogLevel::Exception => Color::BrightRed,
    }
}

#[derive(Clone, Copy, Debug)]
enum JobCancelBehaviour {
    CancelLava,
    LeaveRunning,
}

#[derive(Clone, Copy)]
enum Command {
    /// Follow the first job's log, but wait for every submitted ID.
    Submit {
        log_id: i64,
    },
    MonitorFile,
}

struct AvailableArtifactStore {
    lava: Arc<ThrottledLava>,
    masker: Arc<Masker>,
}

impl AvailableArtifactStore {
    pub fn new(lava: Arc<ThrottledLava>, masker: Arc<Masker>) -> Self {
        Self { lava, masker }
    }

    pub fn get_log(
        &self,
        id: i64,
    ) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Unpin + Send + '_ {
        self.masker.mask_stream(Box::pin(
            self.lava
                .log(id)
                .map(|x| x.raw())
                .flatten_stream()
                .map_err(std::io::Error::other),
        ))
    }

    pub fn get_junit(
        &self,
        id: i64,
    ) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Unpin + Send + '_ {
        Box::pin(
            self.lava
                .job_results_as_junit(id)
                .map(|res| match res {
                    Ok(s) => s.map_err(std::io::Error::other).boxed(),
                    Err(e) => {
                        futures::stream::once(async move { Err(std::io::Error::other(e)) }).boxed()
                    }
                })
                .flatten_stream(),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Ord, PartialOrd)]
enum LavaUploadableFileType {
    Log { id: i64 },
    Junit { id: i64 },
}

#[derive(Clone)]
struct LavaUploadableFile {
    store: Arc<AvailableArtifactStore>,
    which: LavaUploadableFileType,
}

impl core::fmt::Debug for LavaUploadableFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        self.which.fmt(f)
    }
}

impl core::cmp::PartialEq for LavaUploadableFile {
    fn eq(&self, other: &Self) -> bool {
        self.which.eq(&other.which)
    }
}

impl core::cmp::Eq for LavaUploadableFile {}

impl core::cmp::PartialOrd for LavaUploadableFile {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl core::cmp::Ord for LavaUploadableFile {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.which.cmp(&other.which)
    }
}

impl LavaUploadableFile {
    pub fn log(id: i64, store: Arc<AvailableArtifactStore>) -> Self {
        Self {
            which: LavaUploadableFileType::Log { id },
            store,
        }
    }

    pub fn junit(id: i64, store: Arc<AvailableArtifactStore>) -> Self {
        Self {
            which: LavaUploadableFileType::Junit { id },
            store,
        }
    }
}

#[async_trait::async_trait]
impl UploadableFile for LavaUploadableFile {
    type Data<'a> = Box<dyn AsyncRead + Send + Unpin + 'a>;

    fn get_path(&self) -> Cow<'_, str> {
        match self.which {
            LavaUploadableFileType::Log { id } => format!("{}_log.yaml", id).into(),
            LavaUploadableFileType::Junit { id } => format!("{}_junit.xml", id).into(),
        }
    }

    async fn get_data(&self) -> Result<Self::Data<'_>, ()> {
        outputln!("Uploading {}", self.get_path());
        match &self.which {
            LavaUploadableFileType::Log { id } => {
                Ok(Box::new(self.store.get_log(*id).into_async_read()))
            }
            LavaUploadableFileType::Junit { id } => {
                Ok(Box::new(self.store.get_junit(*id).into_async_read()))
            }
        }
    }
}

struct Run {
    lava: Arc<ThrottledLava>,
    store: Arc<AvailableArtifactStore>,
    job: Job,
    url: Url,
    masker: Arc<Masker>,
    ids: Vec<i64>,
    cancel_behaviour: Option<JobCancelBehaviour>,
}

impl Run {
    pub fn new(
        lava: Arc<ThrottledLava>,
        url: Url,
        job: Job,
        cancel_behaviour: Option<JobCancelBehaviour>,
    ) -> Self {
        let masked = job
            .variables()
            .filter(|v| v.masked())
            .map(|v| v.value())
            .collect::<Vec<_>>();
        let masker = Arc::new(Masker::new(&masked, MASK_PATTERN));

        Self {
            lava: lava.clone(),
            store: Arc::new(AvailableArtifactStore::new(lava, masker.clone())),
            url,
            job,
            masker,
            ids: Vec::new(),
            cancel_behaviour,
        }
    }

    async fn find_file(&self, filename: &str) -> Result<Vec<u8>, LavaFailure> {
        let mut missing = LavaFailure::InvalidJob;
        for d in self.job.dependencies() {
            let artifact = match d.download().await {
                Ok(a) => a,
                Err(e) => {
                    outputln!(
                        "Failed to get artifact from {}: {}",
                        self.mask_variables(d.name()),
                        self.mask_variables(&e.to_string())
                    );
                    missing = LavaFailure::Runner;
                    continue;
                }
            };
            if let Some(mut artifact) = artifact {
                let data = if let Some(mut file) = artifact.file(filename) {
                    let mut data = Vec::new();
                    file.read_to_end(&mut data).map(|_| data)
                } else {
                    continue;
                };

                return match data {
                    Ok(data) => Ok(data),
                    Err(e) => {
                        outputln!(
                            "Failed to read file from artifact: {}",
                            self.mask_variables(&e.to_string())
                        );
                        Err(LavaFailure::Runner)
                    }
                };
            }
        }
        outputln!("{} not found in artifacts", self.mask_variables(filename));
        Err(missing)
    }

    fn url_for_id(&self, id: i64) -> String {
        // Resolve relative to the same base as lava-api and keep credentials out of the trace.
        let path = format!("scheduler/job/{id}");
        if self
            .job
            .variable("LAVA_URL")
            .is_some_and(|url| url.masked())
        {
            return format!("{MASK_PATTERN}/{path}");
        }
        let mut url = self.url.join(&path).expect("valid LAVA base URL");
        let _ = url.set_password(None);
        let _ = url.set_username("");
        self.mask_variables(url.as_str())
    }

    async fn submit_definition(&self, definition: &str) -> Result<Vec<i64>, LavaFailure> {
        match self.lava.submit_job(definition).await {
            Ok(ids) => {
                for i in &ids {
                    outputln!("Scheduled job: {}", self.url_for_id(*i));
                }
                Ok(ids)
            }
            Err(e) => {
                outputln!(
                    "Failed to submit job: {}",
                    self.mask_variables(&e.to_string())
                );
                Err(match e {
                    job::SubmissionError::InvalidJob(_) => LavaFailure::InvalidJob,
                    job::SubmissionError::Request(e) if e.is_connect() => LavaFailure::Dependency,
                    job::SubmissionError::UnexpectedReply(status) if status.is_server_error() => {
                        LavaFailure::Dependency
                    }
                    _ => LavaFailure::Unknown,
                })
            }
        }
    }

    fn mask_variables(&self, msg: &str) -> String {
        self.masker.mask_str(msg)
    }

    async fn update_log(&self, id: i64, offset: &mut u64) {
        let mut log = self.lava.log(id).await.start(*offset).log();
        while let Some(entry) = log.next().await {
            match entry {
                Ok(entry) => {
                    match entry.msg {
                        JobLogMsg::Msg(s) => {
                            let fg = color_for_level(&entry.lvl);
                            outputln!(
                                "{} {}",
                                entry.dt.format("%Y-%m-%d %H:%M:%S%.6f"),
                                format!(
                                    "{} {}",
                                    abbreviate_level(&entry.lvl),
                                    self.mask_variables(&s)
                                )
                                .color(fg)
                            );
                        }
                        JobLogMsg::Msgs(ss) => {
                            let fg = color_for_level(&entry.lvl);
                            for s in ss {
                                outputln!(
                                    "{} {}",
                                    entry.dt.format("%Y-%m-%d %H:%M:%S%.6f"),
                                    format!(
                                        "{} {}",
                                        abbreviate_level(&entry.lvl),
                                        self.mask_variables(&s)
                                    )
                                    .color(fg)
                                );
                            }
                        }
                        JobLogMsg::Result(res) => {
                            let fg = match res.result.as_str() {
                                "pass" => color_for_level(&JobLogLevel::Results),
                                "fail" => color_for_level(&JobLogLevel::Error),
                                _ => color_for_level(&JobLogLevel::Warning),
                            };

                            let b = DisplayBox::new(70, fg);
                            b.line("case", self.mask_variables(&res.case));
                            b.line("definition", self.mask_variables(&res.definition));
                            if let Some(ns) = res.namespace {
                                b.line("namespace", self.mask_variables(&ns));
                            }
                            if let Some(level) = res.level {
                                b.line("level", self.mask_variables(&level));
                            }
                            b.line("result", self.mask_variables(&res.result));
                            if let Some(duration) = res.duration {
                                b.line(
                                    "duration",
                                    format!(
                                        "{}.{:0>9}",
                                        duration.as_secs(),
                                        duration.subsec_nanos()
                                    ),
                                );
                            }
                            for (k, v) in res.extra.iter() {
                                b.line(
                                    self.mask_variables(k),
                                    self.mask_variables(&format_value(v)),
                                );
                            }
                            b.end();
                        }
                    }
                    *offset += 1;
                }
                Err(JobLogError::NoData) => (),
                Err(JobLogError::ParseError(s, e)) => {
                    outputln!(
                        "{}",
                        format!(
                            "Couldn't parse {} - {}",
                            self.mask_variables(s.trim_end()),
                            self.mask_variables(&e.to_string())
                        )
                        .bright_red()
                    );
                    *offset += 1;
                }
                Err(e) => {
                    debug!("failed to get update from log: {:?}", e);
                    break;
                }
            }
        }
    }

    async fn cancel_job(
        &self,
        default_behaviour: JobCancelBehaviour,
        job_id: i64,
    ) -> Result<(), job::CancellationError> {
        match self.cancel_behaviour.unwrap_or(default_behaviour) {
            JobCancelBehaviour::CancelLava => {
                info!("Cancelling LAVA job {}", job_id);
                self.lava.cancel_job(job_id).await?;
                outputln!("Cancelled LAVA job {}", job_id);
                Ok(())
            }
            JobCancelBehaviour::LeaveRunning => {
                outputln!("Leaving LAVA job {} running", job_id);
                Ok(())
            }
        }
    }

    /// Print where to find a LAVA job that failed
    fn print_job_link(&self, id: i64) {
        let line = format!("See {}", self.url_for_id(id));
        outputln!("{}", line.bright_red().bold());
    }

    /// Print why a LAVA job failed and where to find it
    ///
    /// Partial results can establish a test failure. Infrastructure requires a complete lookup
    /// so that an unread page cannot hide a failed test.
    async fn report_failure(
        &self,
        id: i64,
        health: Health,
        failure_comment: Option<&str>,
        cancel_token: &CancellationToken,
    ) -> LavaFailure {
        let mut diagnostic = Diagnostic::default();
        let mut complete = false;
        if health != Health::Canceled {
            let lookup = async {
                // Get the request permit first: time spent queueing behind other requests of
                // this runner says nothing about LAVA and must not use up the time allowed for
                // the lookup.
                let cases = self.lava.test_cases(id).await;
                timeout(
                    DIAGNOSTIC_TIMEOUT,
                    collect_diagnostic(cases, &mut diagnostic, PAGE_RETRY_DELAY),
                )
                .await
            };
            match cancel_token.run_until_cancelled(lookup).await {
                None => {}
                Some(Ok(Ok(()))) => complete = true,
                Some(Ok(Err(e))) => {
                    outputln!(
                        "Failed to get all test results of LAVA job {}, the summary may be incomplete: {}",
                        id,
                        self.mask_variables(&e.to_string())
                    );
                }
                Some(Err(_)) => {
                    outputln!(
                        "Timed out getting test results of LAVA job {}, the summary may be incomplete",
                        id
                    );
                }
            }
        }

        let url = self.url_for_id(id);
        let mask = |text: &str| self.mask_variables(text);
        for line in failure_summary(id, &url, health, failure_comment, &diagnostic, mask) {
            outputln!("{}", line.bright_red().bold());
        }
        LavaFailure::from_diagnostic(&diagnostic, complete)
    }

    async fn finished_job(
        &self,
        id: i64,
        health: Health,
        comment: Option<&str>,
        cancel_token: &CancellationToken,
    ) -> Result<(), LavaFailure> {
        if health == Health::Complete {
            let Some(result) = cancel_token
                .run_until_cancelled(self.all_tests_passed(id))
                .await
            else {
                return Ok(());
            };
            match result {
                Ok(true) => {
                    outputln!("{} successfully finished", self.url_for_id(id));
                    return Ok(());
                }
                Ok(false) => {
                    self.report_failure(id, health, comment, cancel_token).await;
                    return Err(LavaFailure::Test);
                }
                Err(failure) => {
                    self.print_job_link(id);
                    return Err(failure);
                }
            }
        }
        Err(self.report_failure(id, health, comment, cancel_token).await)
    }

    async fn wait_for_jobs(
        &self,
        mut ids: HashSet<i64>,
        cancel_token: &CancellationToken,
        command: Command,
    ) -> Result<(), LavaFailure> {
        let cancel_behaviour = match command {
            Command::Submit { .. } => JobCancelBehaviour::CancelLava,
            Command::MonitorFile => JobCancelBehaviour::LeaveRunning,
        };
        let mut offset = 0;
        let mut running = HashSet::new();
        let mut failure: Option<LavaFailure> = None;
        let mut timeout = MonitorTimeout::new(Duration::from_secs(30), Duration::from_secs(600));
        while !ids.is_empty() {
            let cancelling = cancel_token.is_cancelled();
            let mut builder = self.lava.jobs().await;
            for id in &ids {
                builder = builder.id(*id);
            }

            let mut jobs = builder.query();
            let mut seen = HashSet::new();
            let mut complete = true;
            let mut finished = Vec::new();
            let mut to_cancel = Vec::new();
            while let Some(job) = jobs.next().await {
                let job = match job {
                    Ok(job) => job,
                    Err(e) => {
                        // The paginator repeats a failed request when polled again and so never
                        // ends while LAVA is unreachable. Leave that to the next poll, after
                        // the usual wait.
                        outputln!(
                            "Failed to check status: {}",
                            self.mask_variables(&e.to_string())
                        );
                        complete = false;
                        break;
                    }
                };
                if !ids.contains(&job.id) || !seen.insert(job.id) {
                    continue;
                }
                if job.state == job::State::Running && running.insert(job.id) {
                    outputln!("{} is running", self.url_for_id(job.id));
                }
                if job.state == job::State::Finished {
                    ids.remove(&job.id);
                    finished.push((job.id, job.health, job.failure_comment));
                }
                if cancel_token.is_cancelled() {
                    match job.state {
                        job::State::Finished | job::State::Canceling => {}
                        _ => to_cancel.push(job.id),
                    }
                }
            }

            // The job query holds a request permit, release it before making further requests:
            // holding two permits at once can deadlock.
            drop(jobs);

            // Only a complete query tells us that a requested ID is missing.
            if complete {
                ids.retain(|id| {
                    if seen.contains(id) {
                        return true;
                    }
                    outputln!("LAVA did not return job {}", id);
                    failure = failure.into_iter().chain([LavaFailure::Unknown]).min();
                    false
                });
            }

            // Cancelling goes first, it shouldn't have to wait for the failure reports.
            for id in to_cancel {
                match self.cancel_job(cancel_behaviour, id).await {
                    Ok(_) => {
                        ids.remove(&id);
                    }
                    Err(e) => {
                        outputln!(
                            "Error cancelling LAVA job {}: {}",
                            id,
                            self.mask_variables(&e.to_string())
                        );
                    }
                }
            }

            if let Command::Submit { log_id } = command
                && seen.contains(&log_id)
            {
                cancel_token
                    .run_until_cancelled(self.update_log(log_id, &mut offset))
                    .await;
            }

            // Look the failures up concurrently so that many jobs failing at once don't hold up
            // the next poll for long; the throttler limits how many lookups run at a time. Each
            // report prints its lines in one go, so they don't mix.
            let outcomes =
                futures::future::join_all(finished.iter().map(|(id, health, comment)| {
                    self.finished_job(*id, *health, comment.as_deref(), cancel_token)
                }))
                .await;

            failure = failure
                .into_iter()
                .chain(outcomes.into_iter().filter_map(Result::err))
                .min();
            if !ids.is_empty() {
                let delay = match command {
                    Command::Submit { .. } => Duration::from_secs(20),
                    Command::MonitorFile => timeout.next_timeout(),
                };
                if cancelling {
                    // Only back off if we were already cancelling when this poll began.
                    sleep(delay).await;
                } else {
                    cancel_token.run_until_cancelled(sleep(delay)).await;
                }
            }
        }

        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn all_tests_passed(&self, id: i64) -> Result<bool, LavaFailure> {
        let mut bytes = Vec::new();
        Box::pin(
            self.lava
                .job_results_as_junit(id)
                .await
                .map_err(|e| {
                    outputln!(
                        "Failed to get job results: {}",
                        self.mask_variables(&e.to_string())
                    );
                    LavaFailure::Dependency
                })?
                .map_err(std::io::Error::other),
        )
        .into_async_read()
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| {
            outputln!(
                "Failed to get job results: {}",
                self.mask_variables(&e.to_string())
            );
            LavaFailure::Dependency
        })?;

        let ts = junit_parser::from_reader(bytes.reader()).map_err(|e| {
            outputln!(
                "Failed to parse job results: {}",
                self.mask_variables(&e.to_string())
            );
            LavaFailure::Unknown
        })?;

        Ok(ts.errors == 0 && ts.failures == 0)
    }

    fn transform(&self, definition: String) -> Result<String, ()> {
        let mut handlebars = Handlebars::new();
        handlebars.set_strict_mode(true);
        handlebars
            .register_template_string("definition", definition)
            .map_err(|e| {
                outputln!(
                    "Failed to parse template: {}",
                    self.mask_variables(&e.to_string())
                );
            })?;

        let mappings = TransformVariables {
            job: self
                .job
                .variables()
                .map(|var| (var.key(), var.value()))
                .collect(),
        };
        handlebars.render("definition", &mappings).map_err(|e| {
            outputln!(
                "Failed to substitute in template: {}",
                self.mask_variables(&e.to_string())
            );
        })
    }

    async fn command(
        &mut self,
        command: &str,
        cancel_token: &CancellationToken,
    ) -> Result<(), LavaFailure> {
        outputln!("> {}", self.mask_variables(command));
        let mut parts = command.split_whitespace();
        let Some(cmd) = parts.next() else {
            outputln!("Empty command");
            return Err(LavaFailure::InvalidJob);
        };
        if !matches!(cmd, "submit" | "monitor-file") {
            outputln!("Unknown command");
            return Err(LavaFailure::InvalidJob);
        }
        let Some(filename) = parts.next() else {
            outputln!("Missing input file for {}", cmd);
            return Err(LavaFailure::InvalidJob);
        };

        let Some(data) = cancel_token
            .run_until_cancelled(self.find_file(filename))
            .await
        else {
            return Ok(());
        };
        let data = data?;
        let (ids, command) = if cmd == "submit" {
            let data = String::from_utf8(data).map_err(|_| {
                outputln!("Job definition is not UTF-8");
                LavaFailure::InvalidJob
            })?;
            let definition = self.transform(data).map_err(|()| LavaFailure::InvalidJob)?;
            let ids = self.submit_definition(&definition).await?;
            let Some(&log_id) = ids.first() else {
                outputln!("LAVA accepted the submission but returned no job IDs");
                return Err(LavaFailure::Unknown);
            };
            (ids, Command::Submit { log_id })
        } else {
            let jobs = serde_json::from_slice::<MonitorJobs>(&data).map_err(|e| {
                outputln!(
                    "Failed to parse job file: {}",
                    self.mask_variables(&e.to_string())
                );
                LavaFailure::InvalidJob
            })?;
            if jobs.jobids.is_empty() {
                outputln!("No job IDs in JSON file");
                return Err(LavaFailure::InvalidJob);
            }
            outputln!("Waiting for jobs:");
            for id in &jobs.jobids {
                outputln!("\t* {}", self.url_for_id(*id));
            }
            (jobs.jobids, Command::MonitorFile)
        };
        self.ids.extend(&ids);
        self.wait_for_jobs(ids.into_iter().collect(), cancel_token, command)
            .await
    }
}

#[async_trait::async_trait]
impl CancellableJobHandler<LavaUploadableFile> for Run {
    async fn step(
        &mut self,
        script: &[String],
        _phase: Phase,
        cancel_token: &CancellationToken,
    ) -> JobResult {
        for command in script {
            if cancel_token.is_cancelled() {
                break;
            }
            self.command(command, cancel_token).await?;
        }

        Ok(())
    }

    async fn get_uploadable_files(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = LavaUploadableFile> + Send>, ()> {
        let mut available_files = Vec::new();
        for id in &self.ids {
            available_files.push(LavaUploadableFile::log(*id, self.store.clone()));
            available_files.push(LavaUploadableFile::junit(*id, self.store.clone()));
        }
        Ok(Box::new(available_files.into_iter()))
    }
}

type LavaMap = Arc<Mutex<BTreeMap<(String, String), Arc<ThrottledLava>>>>;

static LAVA_MAP: LazyLock<LavaMap> = LazyLock::new(|| Arc::new(Mutex::new(BTreeMap::new())));
static MAX_CONCURRENT_REQUESTS: LazyLock<Arc<Mutex<usize>>> =
    LazyLock::new(|| Arc::new(Mutex::new(20)));

async fn new_job(job: Job) -> JobResult<Run> {
    info!("Creating new run for job: {}", job.id());
    let lava_url = match job.variable("LAVA_URL") {
        Some(u) => u,
        None => {
            outputln!("Missing LAVA_URL");
            return Err(LavaFailure::InvalidJob.into());
        }
    };

    let lava_token = match job.variable("LAVA_TOKEN") {
        Some(t) => t,
        None => {
            outputln!("Missing LAVA_TOKEN");
            return Err(LavaFailure::InvalidJob.into());
        }
    };

    let url = match lava_url.value().parse::<Url>() {
        Ok(u) if matches!(u.scheme(), "http" | "https") => u,
        Ok(_) => {
            outputln!("LAVA_URL must be an HTTP(S) base URL");
            return Err(LavaFailure::InvalidJob.into());
        }
        Err(e) => {
            outputln!("LAVA_URL is invalid: {}", e);
            return Err(LavaFailure::InvalidJob.into());
        }
    };

    let cancel_behaviour = match job
        .variable("LAVA_CANCELLATION")
        .map(|v| match v.value().to_lowercase().as_str() {
            "cancel" => Ok(JobCancelBehaviour::CancelLava),
            "ignore" => Ok(JobCancelBehaviour::LeaveRunning),
            _ => {
                outputln!("LAVA_CANCELLATION must be 'ignore' or 'cancel'");
                Err(())
            }
        })
        .transpose()
    {
        Ok(v) => v,
        Err(_) => return Err(LavaFailure::InvalidJob.into()),
    };

    let max_requests = {
        let m = MAX_CONCURRENT_REQUESTS.lock().unwrap();
        *m
    };

    let lava = match LAVA_MAP
        .lock()
        .unwrap()
        .entry((lava_url.value().to_string(), lava_token.value().to_string()))
    {
        Entry::Occupied(o) => o.get().clone(),
        Entry::Vacant(v) => {
            match Lava::new(lava_url.value(), Some(lava_token.value().to_string())) {
                Ok(lava) => {
                    let throttled =
                        Arc::new(ThrottledLava::new(lava, Throttler::new(max_requests)));
                    v.insert(throttled.clone());
                    throttled
                }
                Err(e) => {
                    outputln!("Failed to setup lava: {}", e);
                    let failure = match e {
                        lava_api::LavaError::ReqwestError(_) => LavaFailure::Runner,
                        _ => LavaFailure::InvalidJob,
                    };
                    return Err(failure.into());
                }
            }
        }
    };

    Ok(Run::new(lava, url, job, cancel_behaviour))
}

#[tokio::main]
async fn main() {
    let opts = Opts::parse();
    let dir = tempfile::tempdir().unwrap();

    let (layer, jobs) = GitlabLayer::new();

    let log_targets = if let Some(log) = opts.log {
        log.parse::<filter::Targets>()
            .unwrap()
            .with_target("gitlab_runner::gitlab::job", Level::ERROR)
    } else {
        filter::Targets::new().with_default(Level::INFO)
    };

    let log_format = opts.log_format.unwrap_or_else(|| {
        if std::io::stdout().is_terminal() {
            LogFormat::Pretty
        } else {
            LogFormat::Json
        }
    });

    let fmt = tracing_subscriber::fmt::Layer::new();
    let fmt = match log_format {
        LogFormat::Full => fmt.boxed(),
        LogFormat::Pretty => fmt.pretty().boxed(),
        LogFormat::Compact => fmt.compact().boxed(),
        LogFormat::Json => fmt.json().boxed(),
    };

    tracing_subscriber::Registry::default()
        .with(layer)
        .with(fmt.with_filter(log_targets))
        .init();

    {
        let mut max_requests = MAX_CONCURRENT_REQUESTS.lock().unwrap();
        *max_requests = opts.max_concurrent_requests;
        info!(
            "Setting max concurrent requests to {}",
            opts.max_concurrent_requests
        );
    }

    let mut runner = RunnerBuilder::new(opts.server, opts.token, dir.path(), jobs)
        .version(env!("CARGO_PKG_VERSION"))
        .revision(
            option_env!("VERGEN_GIT_SHA")
                .map(|sha| {
                    if option_env!("VERGEN_GIT_DIRTY") == Some("true") {
                        format!("{}-dirty", sha)
                    } else {
                        sha.to_string()
                    }
                })
                .unwrap_or_else(|| "-".to_string()),
        )
        .architecture("gitlab-runner-rs")
        .platform(env!("CARGO_BIN_NAME"))
        .build()
        .await;

    runner
        .run(new_job, 64)
        .await
        .expect("Couldn't pick up jobs");
}
