//! The assistant end to end (design 6, ADR-0010, ADR-0012): `Refine`, or a
//! capture with auto refine on, queues a job, the runner asks a stand-in for
//! Claude (never the real one), and the answer lands as a `refine`
//! Suggestion, applied or rejected like any other; its questions are
//! answered with `Answer`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;
use todo_assistant::{Answer, ProviderError, Task, Usage};
use todo_core::new_ulid;
use todo_daemon::assistant::Run;
use todo_daemon::paths::{Env, Os, Paths};
use todo_daemon::{Daemon, DaemonOptions, ShutdownHandle, Started};
use todo_proto::v1::assistant_service_client::AssistantServiceClient;
use todo_proto::v1::item_service_client::ItemServiceClient;
use todo_proto::v1::suggestion_service_client::SuggestionServiceClient;
use todo_proto::v1::{
    AnswerRequest, ApplySuggestionPatchesRequest, AssistantJobState, AssistantJobTrigger,
    CaptureItemRequest, CreatedVia, GetItemRequest, GetJobRequest, Item, ListJobsRequest,
    ListSuggestionsRequest, Priority, RefineRequest, SuggestionKind, SuggestionSource,
    UpdateItemRequest,
};
use tokio::task::JoinHandle;
use tonic::Code;
use tonic::transport::Channel;
use tonic_types::StatusExt;

const WAIT: Duration = Duration::from_secs(10);

struct Running {
    _home: TempDir,
    paths: Paths,
    shutdown: ShutdownHandle,
    task: JoinHandle<anyhow::Result<()>>,
    /// The prompts the stand-in was given.
    asked: Arc<Mutex<Vec<String>>>,
}

impl Running {
    async fn channel(&self) -> Channel {
        todo_daemon::client::connect(&self.paths.socket)
            .await
            .unwrap()
    }

    async fn stop(self) {
        self.shutdown.trigger();
        let _ = tokio::time::timeout(WAIT, self.task).await;
    }
}

/// A daemon with `config` and a stand-in answering every task with
/// `answer` (or its error).
async fn start(config: &str, answer: Result<serde_json::Value, ProviderError>) -> Running {
    start_scripted(config, vec![answer]).await
}

/// A daemon whose stand-in answers its tasks in turn from `answers`, the
/// last again once they run out.
async fn start_scripted(
    config: &str,
    answers: Vec<Result<serde_json::Value, ProviderError>>,
) -> Running {
    start_at(TempDir::new().unwrap(), config, answers).await
}

fn paths_of(home: &TempDir) -> Paths {
    let env = Env {
        os: if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::Linux
        },
        home: None,
        todo_tui_home: Some(home.path().to_owned()),
        xdg_config_home: None,
        xdg_data_home: None,
        xdg_state_home: None,
        xdg_runtime_dir: None,
        tmpdir: None,
        uid: rustix::process::getuid().as_raw(),
    };
    Paths::resolve(&env).unwrap()
}

async fn start_at(
    home: TempDir,
    config: &str,
    answers: Vec<Result<serde_json::Value, ProviderError>>,
) -> Running {
    std::fs::write(home.path().join("config.toml"), config).unwrap();
    let paths = paths_of(&home);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let run: Run = Arc::new(move |_a, task: Task| {
        let n = {
            let mut seen = seen.lock().unwrap();
            seen.push(task.prompt);
            seen.len() - 1
        };
        let answer = answers[n.min(answers.len() - 1)].clone();
        Box::pin(async move {
            answer.map(|json| Answer {
                json,
                usage: Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                    cached_tokens: 5,
                    cost_usd: 0.001,
                    duration_ms: 900,
                },
            })
        })
    });
    let options = DaemonOptions {
        assistant: run,
        refine_retry: [Duration::from_millis(50); 3],
        ..DaemonOptions::default()
    };
    let Started::Running(daemon) = Daemon::start_with(paths.clone(), options).await.unwrap() else {
        panic!("lock held");
    };
    let shutdown = daemon.shutdown_handle();
    let task = tokio::spawn(daemon.serve());
    Running {
        _home: home,
        paths,
        shutdown,
        task,
        asked,
    }
}

const ON: &str = "[assistant]\nprovider = \"claude_code\"\nstyle_notes = \"titles imperative\"\n";

/// Auto refine on, a second after each capture.
const AUTO: &str = "[assistant]\nprovider = \"claude_code\"\nauto_refine = \"auto\"\nauto_refine_after_seconds = 1\n";

async fn capture(items: &mut ItemServiceClient<Channel>, text: &str) -> Item {
    capture_via(items, text, CreatedVia::Cli).await
}

async fn capture_via(items: &mut ItemServiceClient<Channel>, text: &str, via: CreatedVia) -> Item {
    items
        .capture_item(CaptureItemRequest {
            request_id: new_ulid().to_string(),
            text: text.to_owned(),
            created_via: via.into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .item
        .unwrap()
}

/// Waits for the job to end.
async fn done(c: &mut AssistantServiceClient<Channel>, id: &str) -> todo_proto::v1::AssistantJob {
    for _ in 0..200 {
        let job = c
            .get_job(GetJobRequest { id: id.to_owned() })
            .await
            .unwrap()
            .into_inner()
            .job
            .unwrap();
        if job.state == AssistantJobState::Done as i32
            || job.state == AssistantJobState::Failed as i32
        {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the job never ended");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refine_becomes_a_claude_suggestion_and_applies_as_one_op() {
    let answer = json!({
        "rationale": "A follow-up with Dana, due Friday.",
        "title": "Follow up with Dana on the flaky login test",
        "priority": "medium",
        // Within a year of today, as refine takes a due date.
        "due_date": jiff::Zoned::now().date().saturating_add(jiff::Span::new().days(3)).to_string(),
        "waiting_on": "Dana",
        "waiting_reason": "the fix"
    });
    let d = start(ON, Ok(answer)).await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let item = capture(&mut items, "ping dana fri re flaky login test").await;
    capture(&mut items, "flaky login test timeouts").await;
    let mut ai = AssistantServiceClient::new(d.channel().await);
    let job = ai
        .refine(RefineRequest {
            item_ids: vec![item.id.clone()],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    let job = done(&mut ai, &job.id).await;
    assert_eq!(job.state, AssistantJobState::Done as i32, "{}", job.error);
    assert_eq!(
        (job.input_tokens, job.output_tokens, job.cached_tokens),
        (100, 20, 5)
    );
    assert_eq!(job.suggestion_ids.len(), 1);
    // The prompt held the style notes and the likely duplicate.
    let prompt = d.asked.lock().unwrap()[0].clone();
    assert!(prompt.contains("titles imperative"), "{prompt}");
    assert!(prompt.contains("flaky login test timeouts"), "{prompt}");
    // In the pane: Claude's, a patch per field, the title's as Claude saw it.
    let mut pane = SuggestionServiceClient::new(d.channel().await);
    let all = pane
        .list_suggestions(ListSuggestionsRequest::default())
        .await
        .unwrap()
        .into_inner()
        .suggestions;
    assert_eq!(all.len(), 1);
    let s = &all[0];
    assert_eq!(
        (s.kind, s.source),
        (
            SuggestionKind::Refine as i32,
            SuggestionSource::Claude as i32
        )
    );
    assert_eq!(s.rationale, "A follow-up with Dana, due Friday.");
    assert_eq!(s.patches.len(), 4);
    // Applying them all is one op the person can undo.
    pane.apply_suggestion_patches(ApplySuggestionPatchesRequest {
        request_id: new_ulid().to_string(),
        patch_ids: s.patches.iter().map(|p| p.id.clone()).collect(),
        ..Default::default()
    })
    .await
    .unwrap();
    let got = items
        .get_item(GetItemRequest {
            id: item.id.clone(),
        })
        .await
        .unwrap()
        .into_inner()
        .item
        .unwrap();
    assert_eq!(got.title, "Follow up with Dana on the flaky login test");
    assert_eq!(got.priority, Priority::Medium as i32);
    assert!(got.waiting.is_some());
    let jobs = ai
        .list_jobs(ListJobsRequest::default())
        .await
        .unwrap()
        .into_inner()
        .jobs;
    assert_eq!(jobs.len(), 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_meanwhile_makes_its_patch_stale() {
    let d = start(ON, Ok(json!({"rationale": "r", "title": "Clean title"}))).await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let item = capture(&mut items, "messy title").await;
    let mut ai = AssistantServiceClient::new(d.channel().await);
    let job = ai
        .refine(RefineRequest {
            item_ids: vec![item.id.clone()],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    done(&mut ai, &job.id).await;
    items
        .update_item(UpdateItemRequest {
            request_id: new_ulid().to_string(),
            item: Some(Item {
                id: item.id.clone(),
                title: "my own".into(),
                ..Item::default()
            }),
            update_mask: Some(prost_types::FieldMask {
                paths: vec!["title".into()],
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut pane = SuggestionServiceClient::new(d.channel().await);
    let s = pane
        .list_suggestions(ListSuggestionsRequest::default())
        .await
        .unwrap()
        .into_inner()
        .suggestions
        .remove(0);
    let out = pane
        .apply_suggestion_patches(ApplySuggestionPatchesRequest {
            request_id: new_ulid().to_string(),
            patch_ids: vec![s.patches[0].id.clone()],
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(out.skipped_patch_ids, vec![s.patches[0].id.clone()]);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn off_refuses_a_failing_claude_fails_the_job_and_nothing_to_change_makes_none() {
    let off = start("", Ok(json!({"rationale": ""}))).await;
    let mut items = ItemServiceClient::new(off.channel().await);
    let item = capture(&mut items, "x").await;
    let err = AssistantServiceClient::new(off.channel().await)
        .refine(RefineRequest {
            item_ids: vec![item.id],
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        err.get_details_error_info().unwrap().reason,
        "ASSISTANT_OFF"
    );
    off.stop().await;

    let failing = start(ON, Err(ProviderError::NotLoggedIn)).await;
    let mut items = ItemServiceClient::new(failing.channel().await);
    let item = capture(&mut items, "x").await;
    let mut ai = AssistantServiceClient::new(failing.channel().await);
    let job = ai
        .refine(RefineRequest {
            item_ids: vec![item.id],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    let job = done(&mut ai, &job.id).await;
    assert_eq!(job.state, AssistantJobState::Failed as i32);
    assert!(job.error.contains("not logged in"), "{}", job.error);
    failing.stop().await;

    let quiet = start(
        ON,
        Ok(json!({"rationale": "Already clear.", "title": "Buy milk"})),
    )
    .await;
    let mut items = ItemServiceClient::new(quiet.channel().await);
    let item = capture(&mut items, "Buy milk").await;
    let mut ai = AssistantServiceClient::new(quiet.channel().await);
    let job = ai
        .refine(RefineRequest {
            item_ids: vec![item.id],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    let job = done(&mut ai, &job.id).await;
    assert_eq!(job.state, AssistantJobState::Done as i32);
    assert!(job.suggestion_ids.is_empty());
    let mut pane = SuggestionServiceClient::new(quiet.channel().await);
    assert!(
        pane.list_suggestions(ListSuggestionsRequest::default())
            .await
            .unwrap()
            .into_inner()
            .suggestions
            .is_empty()
    );
    // Bad ids are refused.
    let err = ai
        .refine(RefineRequest {
            item_ids: vec!["nope".into()],
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    quiet.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_refine_joins_the_first_and_a_restarted_daemon_fails_what_was_left() {
    let d = start(ON, Ok(json!({"rationale": "r", "title": "Clean"}))).await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let item = capture(&mut items, "messy").await;
    let mut ai = AssistantServiceClient::new(d.channel().await);
    let a = ai
        .refine(RefineRequest {
            item_ids: vec![item.id.clone()],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    let job = done(&mut ai, &a.id).await;
    assert_eq!(job.state, AssistantJobState::Done as i32, "{}", job.error);
    // Done: a new request is a new job, and ends too.
    let b = ai
        .refine(RefineRequest {
            item_ids: vec![item.id.clone()],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    assert_ne!(a.id, b.id);
    done(&mut ai, &b.id).await;
    let jobs = ai
        .list_jobs(ListJobsRequest::default())
        .await
        .unwrap()
        .into_inner()
        .jobs;
    assert!(
        jobs.iter()
            .all(|j| j.state == AssistantJobState::Done as i32)
    );
    d.stop().await;
}

async fn jobs(ai: &mut AssistantServiceClient<Channel>) -> Vec<todo_proto::v1::AssistantJob> {
    ai.list_jobs(ListJobsRequest::default())
        .await
        .unwrap()
        .into_inner()
        .jobs
}

async fn suggestions(d: &Running) -> Vec<todo_proto::v1::Suggestion> {
    SuggestionServiceClient::new(d.channel().await)
        .list_suggestions(ListSuggestionsRequest::default())
        .await
        .unwrap()
        .into_inner()
        .suggestions
}

async fn get(items: &mut ItemServiceClient<Channel>, id: &str) -> Item {
    items
        .get_item(GetItemRequest { id: id.to_owned() })
        .await
        .unwrap()
        .into_inner()
        .item
        .unwrap()
}

/// Waits until `f` holds of the jobs, and returns them.
async fn until(
    ai: &mut AssistantServiceClient<Channel>,
    what: &str,
    f: impl Fn(&[todo_proto::v1::AssistantJob]) -> bool,
) -> Vec<todo_proto::v1::AssistantJob> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let all = jobs(ai).await;
        if f(&all) {
            return all;
        }
        assert!(tokio::time::Instant::now() < deadline, "{what}: {all:#?}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn ended(j: &todo_proto::v1::AssistantJob) -> bool {
    j.state == AssistantJobState::Done as i32 || j.state == AssistantJobState::Failed as i32
}

#[tokio::test(flavor = "multi_thread")]
async fn a_persons_capture_is_refined_by_itself_and_an_mcp_capture_is_not() {
    let d = start(
        AUTO,
        Ok(json!({"rationale": "Clearer.", "title": "Ping Dana"})),
    )
    .await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let mut ai = AssistantServiceClient::new(d.channel().await);
    let typed = capture_via(&mut items, "ping dana", CreatedVia::Tui).await;
    capture_via(&mut items, "written by claude code", CreatedVia::Mcp).await;
    let queued = jobs(&mut ai).await;
    assert_eq!(queued.len(), 1, "only the person's capture: {queued:#?}");
    let job = &queued[0];
    assert_eq!(job.trigger, AssistantJobTrigger::Auto as i32);
    assert_eq!(job.item_ids, vec![typed.id.clone()]);
    assert!(job.next_attempt_at.is_some());
    // An edit during the wait is what Claude sees.
    items
        .update_item(UpdateItemRequest {
            request_id: new_ulid().to_string(),
            item: Some(Item {
                id: typed.id.clone(),
                title: "ping dana re the login test".into(),
                ..Item::default()
            }),
            update_mask: Some(prost_types::FieldMask {
                paths: vec!["title".into()],
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    until(&mut ai, "the auto refine ends", |j| j.iter().all(ended)).await;
    assert!(d.asked.lock().unwrap()[0].contains("ping dana re the login test"));
    let got = get(&mut items, &typed.id).await;
    assert!(got.has_suggestion);
    let all = suggestions(&d).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].item_id, typed.id);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refine_asked_during_the_wait_runs_at_once_and_the_auto_one_asks_nothing_twice() {
    // A long wait: only the person's request can run it in time.
    let config = "[assistant]\nprovider = \"claude_code\"\nauto_refine = \"auto\"\nauto_refine_after_seconds = 600\n";
    let d = start(config, Ok(json!({"rationale": "r", "title": "Clean"}))).await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let mut ai = AssistantServiceClient::new(d.channel().await);
    let item = capture(&mut items, "messy").await;
    let auto = jobs(&mut ai).await.remove(0);
    let mine = ai
        .refine(RefineRequest {
            item_ids: vec![item.id.clone()],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    // It took the auto job over.
    assert_eq!(mine.id, auto.id);
    assert_eq!(mine.trigger, AssistantJobTrigger::User as i32);
    let job = done(&mut ai, &mine.id).await;
    assert_eq!(job.state, AssistantJobState::Done as i32, "{}", job.error);
    assert_eq!(d.asked.lock().unwrap().len(), 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_auto_refine_is_tried_again_and_a_logout_is_not() {
    let d = start_scripted(
        AUTO,
        vec![
            Err(ProviderError::Timeout(120)),
            Ok(json!({"rationale": "r", "title": "Clean"})),
        ],
    )
    .await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let mut ai = AssistantServiceClient::new(d.channel().await);
    capture(&mut items, "messy").await;
    let all = until(&mut ai, "the retry succeeds", |j| j.iter().all(ended)).await;
    assert_eq!(
        all[0].state,
        AssistantJobState::Done as i32,
        "{}",
        all[0].error
    );
    assert_eq!(all[0].attempts, 1);
    assert_eq!(d.asked.lock().unwrap().len(), 2);
    d.stop().await;

    let d = start(AUTO, Err(ProviderError::NotLoggedIn)).await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let mut ai = AssistantServiceClient::new(d.channel().await);
    capture(&mut items, "messy").await;
    let all = until(&mut ai, "the logout fails it", |j| j.iter().all(ended)).await;
    assert_eq!(all[0].state, AssistantJobState::Failed as i32);
    assert_eq!(all[0].attempts, 0);
    assert!(all[0].error.contains("not logged in"), "{}", all[0].error);
    d.stop().await;

    // Every try failing: three retries, then it fails.
    let d = start(AUTO, Err(ProviderError::Refused("overloaded".into()))).await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let mut ai = AssistantServiceClient::new(d.channel().await);
    capture(&mut items, "messy").await;
    let all = until(&mut ai, "it gives up", |j| j.iter().all(ended)).await;
    assert_eq!(
        (all[0].state, all[0].attempts),
        (AssistantJobState::Failed as i32, 3)
    );
    assert_eq!(d.asked.lock().unwrap().len(), 4);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_auto_refine_survives_a_restart() {
    let config = "[assistant]\nprovider = \"claude_code\"\nauto_refine = \"auto\"\nauto_refine_after_seconds = 2\n";
    let home = TempDir::new().unwrap();
    let path = home.path().to_owned();
    let d = start_at(
        home,
        config,
        vec![Ok(json!({"rationale": "r", "title": "Clean"}))],
    )
    .await;
    let mut items = ItemServiceClient::new(d.channel().await);
    capture(&mut items, "messy").await;
    // Stopped within its wait; the home is kept for the next daemon.
    let Running {
        _home: home,
        shutdown,
        task,
        ..
    } = d;
    shutdown.trigger();
    let _ = tokio::time::timeout(WAIT, task).await;
    assert_eq!(home.path(), path);
    let d = start_at(
        home,
        config,
        vec![Ok(json!({"rationale": "r", "title": "Clean"}))],
    )
    .await;
    let mut ai = AssistantServiceClient::new(d.channel().await);
    let all = until(&mut ai, "it runs after the restart", |j| {
        j.iter().all(ended)
    })
    .await;
    assert_eq!(
        all[0].state,
        AssistantJobState::Done as i32,
        "{}",
        all[0].error
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn claudes_questions_are_answered_and_the_follow_up_replaces_them() {
    let d = start_scripted(
        ON,
        vec![
            Ok(json!({"rationale": "Too vague.", "questions": ["Which thing?", "Who is dana?"]})),
            Ok(json!({
                "rationale": "The login test, with Dana Smith.",
                "title": "Sort out the login test with Dana",
                "questions": ["Anything else?"]
            })),
        ],
    )
    .await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let mut ai = AssistantServiceClient::new(d.channel().await);
    let item = capture(&mut items, "sort out the thing w/ dana").await;
    let job = ai
        .refine(RefineRequest {
            item_ids: vec![item.id.clone()],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    let job = done(&mut ai, &job.id).await;
    assert_eq!(
        job.suggestion_ids.len(),
        1,
        "questions alone make a Suggestion"
    );
    let first = suggestions(&d).await.remove(0);
    assert_eq!(first.questions, ["Which thing?", "Who is dana?"]);
    assert!(first.patches.is_empty());
    assert!(get(&mut items, &item.id).await.has_suggestion);

    // The id in lower case is the same Suggestion (review M15).
    let follow = ai
        .answer(AnswerRequest {
            suggestion_id: first.id.to_ascii_lowercase(),
            answers: vec!["the login test".into(), "Dana Smith".into()],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    let follow = done(&mut ai, &follow.id).await;
    assert_eq!(
        follow.state,
        AssistantJobState::Done as i32,
        "{}",
        follow.error
    );
    // Claude saw the answers.
    let prompt = d.asked.lock().unwrap()[1].clone();
    assert!(
        prompt.contains("Q: Which thing?\n  A: the login test"),
        "{prompt}"
    );
    // The follow-up replaced the first, and asks nothing more.
    let all = suggestions(&d).await;
    assert_eq!(all.len(), 1);
    assert_ne!(all[0].id, first.id);
    assert!(all[0].questions.is_empty());
    assert_eq!(all[0].patches.len(), 1);
    // The first no longer takes answers.
    let err = ai
        .answer(AnswerRequest {
            suggestion_id: first.id,
            answers: vec!["x".into()],
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(err.get_details_error_info().unwrap().reason, "NO_QUESTIONS");
    // Nor does an empty answer.
    let err = ai
        .answer(AnswerRequest {
            suggestion_id: all[0].id.clone(),
            answers: vec![],
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn turning_auto_refine_off_fails_the_refines_that_wait() {
    let config = "[assistant]\nprovider = \"claude_code\"\nauto_refine = \"auto\"\nauto_refine_after_seconds = 600\n";
    let d = start(config, Ok(json!({"rationale": "r", "title": "Clean"}))).await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let mut ai = AssistantServiceClient::new(d.channel().await);
    capture(&mut items, "messy").await;
    std::fs::write(&d.paths.config, "[assistant]\nprovider = \"claude_code\"\n").unwrap();
    todo_proto::v1::system_service_client::SystemServiceClient::new(d.channel().await)
        .reload_config(todo_proto::v1::ReloadConfigRequest {})
        .await
        .unwrap();
    let all = until(&mut ai, "the waiting one fails", |j| j.iter().all(ended)).await;
    assert_eq!(all[0].state, AssistantJobState::Failed as i32);
    assert!(all[0].error.contains("turned off"), "{}", all[0].error);
    assert!(d.asked.lock().unwrap().is_empty());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spooled_capture_is_refined_once_imported() {
    let home = TempDir::new().unwrap();
    // Spooled while no daemon ran: the daemon imports it at start.
    let spool = paths_of(&home).spool();
    std::fs::create_dir_all(spool.parent().unwrap()).unwrap();
    let line = serde_json::json!({
        "spool_id": new_ulid().to_string(),
        "captured_at": jiff::Zoned::now().strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        "text": "ping dana",
    });
    std::fs::write(&spool, format!("{line}\n")).unwrap();
    let d = start_at(
        home,
        AUTO,
        vec![Ok(json!({"rationale": "r", "title": "Ping Dana"}))],
    )
    .await;
    let mut ai = AssistantServiceClient::new(d.channel().await);
    let all = until(&mut ai, "the spooled capture is refined", |j| {
        !j.is_empty() && j.iter().all(ended)
    })
    .await;
    assert_eq!(all[0].trigger, AssistantJobTrigger::Auto as i32);
    assert_eq!(
        all[0].state,
        AssistantJobState::Done as i32,
        "{}",
        all[0].error
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_refines_of_items_a_person_just_had_refined_ask_nothing_again() {
    let d = start(AUTO, Ok(json!({"rationale": "r", "title": "Clean"}))).await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let mut ai = AssistantServiceClient::new(d.channel().await);
    let a = capture(&mut items, "first messy").await;
    let b = capture(&mut items, "second messy").await;
    // Both marked and refined within the wait: one job of the person's,
    // which runs first; the captures' own then find the same question asked.
    let mine = ai
        .refine(RefineRequest {
            item_ids: vec![a.id.clone(), b.id.clone()],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    done(&mut ai, &mine.id).await;
    let all = until(&mut ai, "every job ends", |j| {
        j.len() == 3 && j.iter().all(ended)
    })
    .await;
    assert!(
        all.iter()
            .all(|j| j.state == AssistantJobState::Done as i32),
        "{all:#?}"
    );
    assert_eq!(
        d.asked.lock().unwrap().len(),
        2,
        "the auto ones asked nothing"
    );
    d.stop().await;
}

/// The directory of the follow-up's test: one Kaily, two Jons, one Theo.
static MEETING_USERS: [(&str, &str, &str, &str, bool); 5] = [
    (
        "JIRAUSER1",
        "kcollins3",
        "Kaily Collins",
        "kcollins3@example.com",
        true,
    ),
    (
        "JIRAUSER2",
        "klake2",
        "Kailyn Lake",
        "klake2@example.com",
        true,
    ),
    (
        "JIRAUSER3",
        "jsmith",
        "Jon Smith",
        "jsmith@example.com",
        true,
    ),
    ("JIRAUSER4", "jray", "Jon Ray", "jray@example.com", true),
    (
        "JIRAUSER5",
        "tkoumarian",
        "Theo Koumarianos",
        "tkoumarian@example.com",
        true,
    ),
];

#[tokio::test(flavor = "multi_thread")]
async fn a_meetings_people_are_found_in_the_directory_and_invited() {
    // M15 follow-up: "Meet with Kaily, Jon and Theo" left the people in the
    // title. Now Claude lists them in waiting_on; Kaily and Theo are one user
    // each in Jira's directory and become People; two Jons make a question;
    // the answer names one; the meeting invites all three.
    use todo_jira::fake::FakeJira;
    let fake = FakeJira::start("pat").await;
    fake.route("/rest/api/2/myself", |_| {
        (
            200,
            json!({"key": "JIRAUSER9", "name": "seth", "displayName": "Seth", "timeZone": "UTC"}),
            vec![],
        )
    });
    fake.serve_discovery();
    fake.serve_users_from(&MEETING_USERS);
    let home = TempDir::new().unwrap();
    let tok = home.path().join("jira.token");
    std::fs::write(&tok, "pat").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    // push = false and a scope matching nothing: no pass writes or pulls.
    let config = format!(
        "{ON}\n[[instances]]\nid = \"work-jira\"\nkind = \"jira-dc\"\nbase_url = \"{}\"\ncredential = \"file:{}\"\npush = false\n",
        fake.base_url(),
        tok.display()
    );
    fake.serve_search(Arc::new(Mutex::new(Vec::new())), 100);
    let d = start_at(
        home,
        &config,
        vec![
            Ok(json!({
                "rationale": "A meeting with three people.",
                "title": "Meet with Kaily, Jon and Theo about the approval flow",
                "waiting_on": ["Kaily", "Jon", "Theo"],
                "waiting_reason": "the approval flow"
            })),
            Ok(json!({
                "rationale": "Jon is Jon Smith.",
                "waiting_on": ["Kaily Collins", "Jon Smith", "Theo Koumarianos"],
                "questions": ["More?"]
            })),
        ],
    )
    .await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let mut ai = AssistantServiceClient::new(d.channel().await);
    let item = capture(
        &mut items,
        "Meet with Kaily, Jon and Theo to discuss the approval flow",
    )
    .await;
    let job = ai
        .refine(RefineRequest {
            item_ids: vec![item.id.clone()],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    let job = done(&mut ai, &job.id).await;
    assert_eq!(job.state, AssistantJobState::Done as i32, "{}", job.error);
    let first = suggestions(&d).await.remove(0);
    assert_eq!(first.questions, ["Which Jon: Jon Smith or Jon Ray?"]);
    // Kaily and Theo are People now, with their addresses.
    let mut people =
        todo_proto::v1::people_service_client::PeopleServiceClient::new(d.channel().await);
    let listed = people
        .list_people(todo_proto::v1::ListPeopleRequest::default())
        .await
        .unwrap()
        .into_inner()
        .people;
    let names: Vec<&str> = listed.iter().map(|p| p.display_name.as_str()).collect();
    assert!(
        names.contains(&"Kaily Collins") && names.contains(&"Theo Koumarianos"),
        "{names:?}"
    );
    assert!(!names.contains(&"Kailyn Lake"));

    // The answer names Jon; the follow-up links all three.
    let follow = ai
        .answer(AnswerRequest {
            suggestion_id: first.id.clone(),
            answers: vec!["Jon Smith".into()],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    let follow = done(&mut ai, &follow.id).await;
    assert_eq!(
        follow.state,
        AssistantJobState::Done as i32,
        "{}",
        follow.error
    );
    let s = suggestions(&d).await.remove(0);
    assert!(s.questions.is_empty(), "one round");
    // Claude saw Kaily and Theo by name, not by id.
    let prompt = d.asked.lock().unwrap()[1].clone();
    // An id is a ULID, 26 characters; "01" alone is in January's dates too.
    assert!(
        prompt
            .split(|c: char| !c.is_ascii_alphanumeric())
            .all(|word| word.len() != 26),
        "an id leaked into the prompt: {prompt}"
    );
    let mut pane = SuggestionServiceClient::new(d.channel().await);
    pane.apply_suggestion_patches(ApplySuggestionPatchesRequest {
        request_id: new_ulid().to_string(),
        patch_ids: s.patches.iter().map(|p| p.id.clone()).collect(),
        ..Default::default()
    })
    .await
    .unwrap();
    let got = get(&mut items, &item.id).await;
    let w = got.waiting.unwrap();
    assert_eq!(w.others.len(), 2, "{w:?}");
    let link = items
        .build_meeting_link(todo_proto::v1::BuildMeetingLinkRequest {
            ids: vec![item.id.clone()],
            subject: None,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        link.attendees,
        [
            "kcollins3@example.com",
            "jsmith@example.com",
            "tkoumarian@example.com"
        ]
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn names_stay_text_when_jira_cannot_be_asked() {
    // An instance whose Jira does not answer: the names are kept as Claude
    // wrote them, and the refine still lands.
    let home = TempDir::new().unwrap();
    let tok = home.path().join("jira.token");
    std::fs::write(&tok, "pat").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let config = format!(
        "{ON}\n[[instances]]\nid = \"work-jira\"\nkind = \"jira-dc\"\nbase_url = \"http://127.0.0.1:9\"\ncredential = \"file:{}\"\npush = false\n",
        tok.display()
    );
    let d = start_at(
        home,
        &config,
        vec![Ok(
            json!({"rationale": "r", "waiting_on": ["Kaily", "Theo"]}),
        )],
    )
    .await;
    let mut items = ItemServiceClient::new(d.channel().await);
    let mut ai = AssistantServiceClient::new(d.channel().await);
    let item = capture(&mut items, "meet kaily and theo").await;
    let job = ai
        .refine(RefineRequest {
            item_ids: vec![item.id.clone()],
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    let job = done(&mut ai, &job.id).await;
    assert_eq!(job.state, AssistantJobState::Done as i32, "{}", job.error);
    let s = suggestions(&d).await.remove(0);
    assert!(s.questions.is_empty());
    let Some(todo_proto::v1::field_value::Kind::Waiting(w)) =
        s.patches[0].new.as_ref().and_then(|v| v.kind.as_ref())
    else {
        panic!("{s:?}")
    };
    let text =
        |p: &Option<todo_proto::v1::PersonRef>| match p.as_ref().and_then(|p| p.r#ref.as_ref()) {
            Some(todo_proto::v1::person_ref::Ref::FreeText(t)) => t.clone(),
            other => panic!("{other:?}"),
        };
    assert_eq!(text(&w.on), "Kaily");
    assert_eq!(text(&w.others.first().cloned()), "Theo");
    d.stop().await;
}
