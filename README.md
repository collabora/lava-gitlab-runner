# Lava gitlab runner

A gitlab runner implementation intended to bridge gitlab to
[Lava](https://lavasoftware.org/).


# Installation

The lava gitlab runner only requires network (https) access to both the gitlab
server and the lava server(s), so can pretty much run anywhere.

The runner requires a runner token to connect to the gitlab server and pick up
jobs. The lava url and token are provided by the gitlab-ci jobs so don't have
to be configured on the runner.

## Registering a new runner

The runner cannot register itself with the gitlab server, so this has to be
done by hand using the gitlab
[runner registration API](https://docs.gitlab.com/ee/api/runners.html#register-a-new-runner).

The registration token can be retrieved from the runners section in the Gitlab
administration area. With that token the runner can be register using a curl
command like:
```
curl --request POST "https://GITLAB_URL/api/v4/runners"  \
  --form "description=Lava runner" \
  --form "run_untagged=false" \
  --form "tag_list=lava-runner" \
  --form "token=REGISTRATION_TOKEN"
```

As a response to this command a new token for the registered runner will be
provided, this token should be provided to the runner for it's gitlab
connection.

One thing to key parameter provided here is `run_untagged=false`, which will
make the runner *only* pickup jobs which matches its tag. This is important to
prevent the runner from picking up "normal" jobs which it will not be able to
process.

## Running the runner from the source tree

The runner can be build using Cargo like any Rust program. To run it the url to
the gitlab server and the token have to be either provided on the command line
or in the `GITLAB_URL` and `GITLAB_TOKEN` environment variables. For example to
run directly from source `cargo run https://gitlab.myserver.org RUNNER_TOKEN`.

## Running from a docker image

A pre-built docker image can be found at
registry.gitlab.collabora.com/lava/lava-gitlab-runner/main. To connect to the
gitlab server, `GITLAB_URL` and `GITLAB_TOKEN` should be set in the docker
environment when running the container.

## Running in a Kubernetes cluster

A helm chart is provided in the repository for the runner (in the `chart`
directory). The main values in this chart that should be set are `gitlab.url` to
set the gitlab url and `gitlab.token` to set the gitlab token.

# Runner Usage

The runner is used with normal gitlab runner jobs in the same way as other
runners. The main difference is that rather then the script commands being run
inside a shell they're directly executed by the runner itself.

## Runner variables usage

* `LAVA_URL`: This lava server the job should work with
* `LAVA_TOKEN`: The lava authentication token

These variables will typically be set as (masked) CI variables, but they could
also be provided directly in the job.

## Accessing GitLab CI job variables inside LAVA job definition file

GitLab CI job variables are exposed as fields of a ``job`` template variable
inside the LAVA job definition file. Example:

```
job_name: Automated test submitted from GitLab CI Job {{ job.CI_JOB_ID }}
```

## Runner supported commands

Both commands read their input file from the GitLab job's dependencies.

* `submit <filename>` submits a LAVA definition and follows the first job's
  log. If the submission creates multiple jobs, the runner waits for them all.
* `monitor-file <filename>` reads a JSON file such as
  `{"jobids": [1, 2, 3, 4]}` and reports each job's state without streaming
  its log.

Both commands require every job to finish with health `Complete` and no
failures or errors in its JUnit report. This means `monitor-file` can now
fail on a test failure even when LAVA reports the job as complete.

## Failure summary

When a LAVA job fails, the runner prints a short summary in the GitLab trace.

```
LAVA job 1234 [Infrastructure]: matched a bootloader error message: 'File not found' (7)
See https://lava.example.com/scheduler/job/1234
```

The text in brackets is the LAVA error type. The runner lists up to ten failed
or unknown test cases. If LAVA recorded no error, the runner uses the failure
comment or job health. It shortens long messages and masks CI secrets.

The runner allows up to 60 seconds per job to read the test cases after it
gets a request permit. It reports partial results if a page fails or time runs
out. It skips this lookup for cancelled LAVA jobs and stops it if GitLab
cancels the job.

## GitLab failure codes

| Exit code | GitLab failure reason | Cause |
| --- | --- | --- |
| 1 | `script_failure` | Failed JUnit report, failed or unknown test case, or LAVA error type `Test` |
| 2 | `script_failure` | Invalid command, configuration or job definition, missing input file, or LAVA error type `Job` |
| 3 | Omitted | LAVA error type `Infrastructure` with complete diagnostics and no failed tests |
| 4 | `runner_system_failure` | Runner setup or input artifact retrieval failure |
| 4 | `runner_external_dependency_failure` | Connection failure or HTTP 5xx during submission, or failure to retrieve JUnit results |
| Omitted | Omitted | Cancelled or missing LAVA job, indeterminate submission, or other unclassified failure |

If GitLab does not advertise `runner_external_dependency_failure`, the runner
sends `runner_system_failure` with the same exit code. Existing `retry:when`
rules can match these reasons.

LAVA can classify a download error as `Job`, which gives code 2. Some
`Infrastructure` errors persist across retries, so code 3 leaves the reason
unset. A partial lookup alone cannot establish an infrastructure failure.

For several failed IDs, the runner prints every failure and sends GitLab one
result. Test failures take precedence, followed by invalid inputs, unclassified
failures, infrastructure failures and finally code 4.

A project can opt into retries with `retry: {max: 1, exit_codes: [3, 4]}`.
GitLab retries the entire script, so `submit` may create duplicate LAVA jobs.
Retrying `monitor-file` only checks the same IDs again.

## Runner artifacts

When the gitlab job definition defines artifacts, the log file(s) of the
submitted or monitor jobs will be uploaded as an artifact by the runner.

## Example jobs

To submit a job to lava, monitor it and retrieve the raw log as a job artifact
the following snippet can be used. The referred `lava-job.yaml` should be a file
available in one of the artifacts from the job's dependencies.

```
lava submission:
  stage: lava
  timeout: 1d
  tags:
    - lava-runner
  script:
    - submit lava-job.yaml
  artifacts:
    when: always
    paths:
      - "*.yaml"
```

To monitor a set of jobs and retrieve their log files the following snippet can
be used. The referred `tests.json` should be a file available in one of the
artifacts from the job's dependencies.

```
lava submission:
  stage: lava
  timeout: 1d
  tags:
    - lava-runner
  script:
    - monitor-file tests.json
  artifacts:
    when: always
    paths:
      - "*.yaml"
```
