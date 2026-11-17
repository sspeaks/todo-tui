//! The assistant's jobs and Suggestions in the store (M15, ADR-0012): auto
//! refines queued with their capture, the runner's order and retries, a
//! person's request taking over a waiting one, the row's `has_suggestion`,
//! Claude's questions and the follow-up that answers them.

use jiff::Timestamp;
use jiff::civil::{Date, date};
use todo_core::suggestion::SuggestionState;
use todo_core::{CaptureDraft, CreatedVia, FieldValue, ItemField, ItemId, Priority, Topic};
use todo_store::assistant::{AnswerRefused, AutoRefine, JobEnd, JobState, Next, Refined, Trigger};
use todo_store::{ApplyInput, CaptureInput, Resource, Store, UndoInput};

const TODAY: Date = date(2026, 11, 16);

fn ts(seconds: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000 + seconds).unwrap()
}

fn open() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("todo.db")).unwrap();
    (dir, store)
}

fn capture(title: &str, at: i64, auto: Option<i64>) -> CaptureInput {
    CaptureInput {
        request_id: todo_core::new_ulid().to_string(),
        draft: CaptureDraft::from_title(title),
        created_via: CreatedVia::Tui,
        parent_id: None,
        spool_id: None,
        now: ts(at),
        today: TODAY,
        auto_refine: auto.map(|after| AutoRefine {
            after: ts(after),
            model: "m".into(),
        }),
    }
}

fn end() -> JobEnd {
    JobEnd {
        error: None,
        input_tokens: 10,
        output_tokens: 2,
        cached_tokens: 0,
        cost_usd: 0.001,
        duration_ms: 5,
    }
}

fn priority(item: ItemId, questions: &[&str], hash: &str) -> Refined {
    Refined {
        item,
        rationale: "clearer".into(),
        patches: vec![(
            ItemField::Priority,
            FieldValue::Priority(Priority::None),
            FieldValue::Priority(Priority::High),
        )],
        questions: questions.iter().map(|q| (*q).to_owned()).collect(),
        input_hash: Some(hash.into()),
    }
}

async fn has_suggestion(store: &Store, id: ItemId) -> bool {
    store
        .get_item(id, TODAY)
        .await
        .unwrap()
        .item
        .derived
        .has_suggestion
}

/// Runs the job `id` to done with `refined`.
async fn finish(store: &Store, id: &str, refined: Vec<Refined>, at: i64) -> Vec<String> {
    store.start_job(id.to_owned(), ts(at)).await.unwrap();
    store
        .finish_job(id.to_owned(), end(), refined, ts(at), TODAY)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_capture_queues_its_auto_refine_and_a_replay_queues_none() {
    let (_dir, store) = open();
    let input = capture("ping dana", 0, Some(30));
    let (item, _) = store.capture(input.clone()).await.unwrap();
    // The same request again is a replay: still one job.
    let (again, _) = store.capture(input).await.unwrap();
    assert_eq!(again.id, item.id);
    let jobs = store.jobs(10).await.unwrap();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert_eq!(
        (job.trigger, job.state, job.not_before, job.item_ids.clone()),
        (Trigger::Auto, JobState::Queued, Some(ts(30)), vec![item.id])
    );
    // It waits out the delay.
    assert_eq!(store.next_job(ts(10)).await.unwrap(), Next::At(ts(30)));
    assert_eq!(
        store.next_job(ts(30)).await.unwrap(),
        Next::Run(job.id.clone())
    );
    // A capture without one queues nothing.
    store.capture(capture("other", 1, None)).await.unwrap();
    assert_eq!(store.jobs(10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_persons_jobs_run_first_and_a_retry_waits() {
    let (_dir, store) = open();
    let (a, _) = store.capture(capture("a", 0, Some(0))).await.unwrap();
    let (b, _) = store.capture(capture("b", 1, None)).await.unwrap();
    let mine = store
        .queue_refine(vec![b.id], "m".into(), ts(2))
        .await
        .unwrap();
    // The person's job runs ahead of the older auto one.
    assert_eq!(
        store.next_job(ts(5)).await.unwrap(),
        Next::Run(mine.clone())
    );
    finish(&store, &mine, Vec::new(), 5).await;
    let auto = match store.next_job(ts(5)).await.unwrap() {
        Next::Run(id) => id,
        other => panic!("{other:?}"),
    };
    store.start_job(auto.clone(), ts(6)).await.unwrap();
    store
        .retry_job(
            auto.clone(),
            "Claude did not answer".into(),
            end(),
            ts(66),
            ts(6),
        )
        .await
        .unwrap();
    let job = store.job(auto.clone()).await.unwrap().unwrap();
    assert_eq!(
        (
            job.state,
            job.attempts,
            job.not_before,
            job.error.as_deref(),
            job.input_tokens
        ),
        (
            JobState::Queued,
            1,
            Some(ts(66)),
            Some("Claude did not answer"),
            10
        )
    );
    assert_eq!(store.next_job(ts(10)).await.unwrap(), Next::At(ts(66)));
    assert_eq!(store.next_job(ts(66)).await.unwrap(), Next::Run(auto));
    assert_eq!(job.item_ids, vec![a.id]);
}

#[tokio::test]
async fn a_persons_refine_takes_over_a_waiting_auto_refine() {
    let (_dir, store) = open();
    let (item, _) = store.capture(capture("x", 0, Some(30))).await.unwrap();
    let auto = store.jobs(1).await.unwrap()[0].id.clone();
    let mine = store
        .queue_refine(vec![item.id], "m".into(), ts(1))
        .await
        .unwrap();
    assert_eq!(mine, auto);
    let job = store.job(mine.clone()).await.unwrap().unwrap();
    assert_eq!((job.trigger, job.not_before), (Trigger::User, None));
    assert_eq!(store.next_job(ts(1)).await.unwrap(), Next::Run(mine));
}

#[tokio::test]
async fn a_restart_fails_a_persons_jobs_and_keeps_a_captures() {
    let (_dir, store) = open();
    let (a, _) = store.capture(capture("a", 0, Some(30))).await.unwrap();
    let (b, _) = store.capture(capture("b", 1, Some(0))).await.unwrap();
    let mine = store
        .queue_refine(vec![a.id, b.id], "m".into(), ts(2))
        .await
        .unwrap();
    // b's auto job was running when the daemon stopped.
    let running = store
        .jobs(10)
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.item_ids == vec![b.id])
        .unwrap()
        .id;
    store.start_job(running.clone(), ts(3)).await.unwrap();
    assert_eq!(store.abandon_jobs(ts(4)).await.unwrap(), 1);
    assert_eq!(
        store.job(mine).await.unwrap().unwrap().state,
        JobState::Failed
    );
    for job in store.jobs(10).await.unwrap() {
        if job.trigger == Trigger::Auto {
            assert_eq!(job.state, JobState::Queued, "{}", job.id);
        }
    }
    // Turning auto refine off fails those that wait.
    assert_eq!(
        store
            .drop_auto_jobs("auto refine was turned off".into(), ts(5))
            .await
            .unwrap(),
        2
    );
    assert_eq!(store.next_job(ts(100)).await.unwrap(), Next::Idle);
}

#[tokio::test]
async fn has_suggestion_comes_with_claudes_refine_and_goes_with_it() {
    let (_dir, store) = open();
    let (item, _) = store.capture(capture("x", 0, None)).await.unwrap();
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(1))
        .await
        .unwrap();
    let mut changes = store.subscribe();
    let made = finish(&store, &job, vec![priority(item.id, &[], "h1")], 2).await;
    assert_eq!(made.len(), 1);
    assert!(has_suggestion(&store, item.id).await);
    // The Item's marker is streamed, as is the Suggestion.
    let mut topics = Vec::new();
    while let Ok(row) = changes.try_recv() {
        if let Some(Resource::Item(i)) = &row.resource {
            assert!(i.derived.has_suggestion);
        }
        topics.push(row.topic);
    }
    assert_eq!(topics, [Topic::Suggestion, Topic::Item]);
    // The call is on record for skip-if-unchanged.
    assert!(store.asked(item.id, "h1".into()).await.unwrap());
    assert!(!store.asked(item.id, "h2".into()).await.unwrap());

    // Rejecting clears it.
    store
        .reject_suggestion(
            todo_core::new_ulid().to_string(),
            made[0].clone(),
            ts(3),
            TODAY,
        )
        .await
        .unwrap();
    assert!(!has_suggestion(&store, item.id).await);

    // Applying clears it too.
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(4))
        .await
        .unwrap();
    let made = finish(&store, &job, vec![priority(item.id, &[], "h2")], 5).await;
    assert!(has_suggestion(&store, item.id).await);
    let (all, _) = store.list_suggestions(Some(item.id)).await.unwrap();
    store
        .apply_suggestion_patches(ApplyInput {
            request_id: todo_core::new_ulid().to_string(),
            patch_ids: vec![all[0].patches[0].id.clone()],
            confirm_not_mine: false,
            now: ts(6),
            today: TODAY,
        })
        .await
        .unwrap();
    assert!(!has_suggestion(&store, item.id).await);
    assert_eq!(made.len(), 1);
}

#[tokio::test]
async fn a_newer_refine_replaces_the_older_and_questions_alone_are_kept() {
    let (_dir, store) = open();
    let (item, _) = store
        .capture(capture("sort out the thing", 0, None))
        .await
        .unwrap();
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(1))
        .await
        .unwrap();
    let only_questions = Refined {
        item: item.id,
        rationale: "Too vague to say.".into(),
        patches: Vec::new(),
        questions: vec!["Which thing?".into(), "Who is it with?".into()],
        input_hash: Some("h".into()),
    };
    let first = finish(&store, &job, vec![only_questions], 2).await;
    assert_eq!(first.len(), 1);
    let (all, _) = store.list_suggestions(Some(item.id)).await.unwrap();
    assert_eq!(all[0].questions, ["Which thing?", "Who is it with?"]);
    assert!(has_suggestion(&store, item.id).await);

    // A refine with nothing to say leaves the older one waiting.
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(3))
        .await
        .unwrap();
    let nothing = Refined {
        patches: Vec::new(),
        questions: Vec::new(),
        ..priority(item.id, &[], "h3")
    };
    assert!(finish(&store, &job, vec![nothing], 4).await.is_empty());
    assert_eq!(
        store.list_suggestions(Some(item.id)).await.unwrap().0.len(),
        1
    );

    // A newer one replaces it.
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(5))
        .await
        .unwrap();
    let second = finish(&store, &job, vec![priority(item.id, &[], "h4")], 6).await;
    let (all, _) = store.list_suggestions(Some(item.id)).await.unwrap();
    assert_eq!(all.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), second);
    let old = store.suggestion(first[0].clone()).await.unwrap().unwrap();
    assert_eq!(old.state, SuggestionState::Expired);
    assert!(has_suggestion(&store, item.id).await);
}

#[tokio::test]
async fn answering_queues_a_follow_up_with_the_answers() {
    let (_dir, store) = open();
    let (item, _) = store
        .capture(capture("sort out the thing", 0, None))
        .await
        .unwrap();
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(1))
        .await
        .unwrap();
    let asked = finish(
        &store,
        &job,
        vec![priority(item.id, &["Which thing?", "When?"], "h")],
        2,
    )
    .await;
    let sid = asked[0].clone();
    let refused = |r: Result<String, AnswerRefused>| r.unwrap_err();
    // None given, or more answers than questions.
    assert_eq!(
        refused(
            store
                .queue_answer(sid.clone(), vec![" ".into()], "m".into(), ts(3))
                .await
                .unwrap()
        ),
        AnswerRefused::NoAnswers
    );
    assert_eq!(
        refused(
            store
                .queue_answer(sid.clone(), vec!["a".into(); 3], "m".into(), ts(3))
                .await
                .unwrap()
        ),
        AnswerRefused::NoAnswers
    );
    let follow = store
        .queue_answer(
            sid.clone(),
            vec!["the login test".into(), "".into()],
            "m".into(),
            ts(3),
        )
        .await
        .unwrap()
        .unwrap();
    // A second answer while it waits joins it.
    assert_eq!(
        store
            .queue_answer(sid.clone(), vec!["x".into()], "m".into(), ts(4))
            .await
            .unwrap()
            .unwrap(),
        follow
    );
    let job = store.job(follow.clone()).await.unwrap().unwrap();
    assert_eq!(job.trigger, Trigger::User);
    assert_eq!(job.item_ids, vec![item.id]);
    assert_eq!(job.answers.len(), 1, "the skipped one is left out");
    assert_eq!(
        (
            job.answers[0].question.as_str(),
            job.answers[0].answer.as_str()
        ),
        ("Which thing?", "the login test")
    );
    // A person's plain refine meanwhile does not join the follow-up.
    let plain = store
        .queue_refine(vec![item.id], "m".into(), ts(5))
        .await
        .unwrap();
    assert_ne!(plain, follow);

    // Once replaced, the old Suggestion takes no answer.
    finish(&store, &follow, vec![priority(item.id, &[], "h2")], 6).await;
    assert_eq!(
        refused(
            store
                .queue_answer(sid, vec!["x".into()], "m".into(), ts(7))
                .await
                .unwrap()
        ),
        AnswerRefused::NoQuestions
    );
    // Nor does a Suggestion that asks nothing.
    let (all, _) = store.list_suggestions(Some(item.id)).await.unwrap();
    assert_eq!(
        refused(
            store
                .queue_answer(all[0].id.clone(), vec!["x".into()], "m".into(), ts(7))
                .await
                .unwrap()
        ),
        AnswerRefused::NoQuestions
    );
}

#[tokio::test]
async fn the_migration_marks_items_claude_waits_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("todo.db");
    let item_id;
    {
        let store = Store::open(&path).unwrap();
        let (item, _) = store.capture(capture("x", 0, None)).await.unwrap();
        item_id = item.id;
        let job = store
            .queue_refine(vec![item.id], "m".into(), ts(1))
            .await
            .unwrap();
        finish(&store, &job, vec![priority(item.id, &[], "h")], 2).await;
    }
    // As at version 12: the columns 0013 adds are gone, the flag unset.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP INDEX assistant_jobs_runnable; DROP TABLE assistant_calls;
         ALTER TABLE assistant_jobs DROP COLUMN trigger;
         ALTER TABLE assistant_jobs DROP COLUMN not_before;
         ALTER TABLE assistant_jobs DROP COLUMN attempts;
         ALTER TABLE assistant_jobs DROP COLUMN answers_for;
         ALTER TABLE assistant_jobs DROP COLUMN answers;
         ALTER TABLE suggestions DROP COLUMN questions;
         ALTER TABLE items DROP COLUMN has_suggestion;
         ALTER TABLE items DROP COLUMN waiting_others;",
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 12).unwrap();
    drop(conn);
    let store = Store::open(&path).unwrap();
    assert!(has_suggestion(&store, item_id).await);
}

fn undo_input(at: i64) -> UndoInput {
    UndoInput {
        request_id: todo_core::new_ulid().to_string(),
        expected_op_id: None,
        now: ts(at),
        today: TODAY,
    }
}

#[tokio::test]
async fn questions_alone_can_be_rejected() {
    // Review M15: a Suggestion with no patches has nothing pending to reject.
    let (_dir, store) = open();
    let (item, _) = store
        .capture(capture("sort out the thing", 0, None))
        .await
        .unwrap();
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(1))
        .await
        .unwrap();
    let asks = Refined {
        patches: Vec::new(),
        ..priority(item.id, &["Which thing?"], "h")
    };
    let made = finish(&store, &job, vec![asks], 2).await;
    assert!(has_suggestion(&store, item.id).await);
    store
        .reject_suggestion(
            todo_core::new_ulid().to_string(),
            made[0].clone(),
            ts(3),
            TODAY,
        )
        .await
        .unwrap();
    assert!(!has_suggestion(&store, item.id).await);
    assert!(
        store
            .list_suggestions(Some(item.id))
            .await
            .unwrap()
            .0
            .is_empty()
    );
    let s = store.suggestion(made[0].clone()).await.unwrap().unwrap();
    assert_eq!(s.state, SuggestionState::Rejected);
}

#[tokio::test]
async fn a_replaced_suggestion_stays_replaced_through_undo_and_redo() {
    // Review M15: an undo of its apply must not offer it again, nor a redo
    // set its value over the newer one's.
    let (_dir, store) = open();
    let (item, _) = store.capture(capture("x", 0, None)).await.unwrap();
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(1))
        .await
        .unwrap();
    let two = Refined {
        patches: vec![
            (
                ItemField::Priority,
                FieldValue::Priority(Priority::None),
                FieldValue::Priority(Priority::High),
            ),
            (
                ItemField::Title,
                FieldValue::String("x".into()),
                FieldValue::String("Clean".into()),
            ),
        ],
        ..priority(item.id, &[], "h1")
    };
    let first = finish(&store, &job, vec![two], 2).await;
    let (all, _) = store.list_suggestions(Some(item.id)).await.unwrap();
    // Apply the priority only: partly applied.
    store
        .apply_suggestion_patches(ApplyInput {
            request_id: todo_core::new_ulid().to_string(),
            patch_ids: vec![all[0].patches[0].id.clone()],
            confirm_not_mine: false,
            now: ts(3),
            today: TODAY,
        })
        .await
        .unwrap();
    // A newer refine replaces it.
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(4))
        .await
        .unwrap();
    let second = finish(&store, &job, vec![priority(item.id, &[], "h2")], 5).await;
    // Undo the apply: the first is not offered again.
    store.undo(undo_input(6)).await.unwrap();
    let (all, _) = store.list_suggestions(Some(item.id)).await.unwrap();
    assert_eq!(all.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), second);
    let old = store.suggestion(first[0].clone()).await.unwrap().unwrap();
    assert_eq!(old.state, SuggestionState::Expired);
}

#[tokio::test]
async fn a_replaced_suggestions_undone_apply_is_off_the_redo_stack() {
    let (_dir, store) = open();
    let (item, _) = store.capture(capture("x", 0, None)).await.unwrap();
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(1))
        .await
        .unwrap();
    finish(&store, &job, vec![priority(item.id, &[], "h1")], 2).await;
    let (all, _) = store.list_suggestions(Some(item.id)).await.unwrap();
    store
        .apply_suggestion_patches(ApplyInput {
            request_id: todo_core::new_ulid().to_string(),
            patch_ids: vec![all[0].patches[0].id.clone()],
            confirm_not_mine: false,
            now: ts(3),
            today: TODAY,
        })
        .await
        .unwrap();
    store.undo(undo_input(4)).await.unwrap();
    // Replaced while its apply waits to be redone.
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(5))
        .await
        .unwrap();
    finish(&store, &job, vec![priority(item.id, &[], "h2")], 6).await;
    let out = store.redo(undo_input(7)).await.unwrap();
    assert_eq!(
        store
            .get_item(item.id, TODAY)
            .await
            .unwrap()
            .item
            .core
            .priority,
        Priority::None,
        "{out:?}"
    );
}

#[tokio::test]
async fn a_persons_refine_makes_a_running_auto_one_theirs_and_a_restart_counts_as_a_try() {
    let (_dir, store) = open();
    let (item, _) = store.capture(capture("x", 0, Some(0))).await.unwrap();
    let auto = store.jobs(1).await.unwrap()[0].id.clone();
    store.start_job(auto.clone(), ts(1)).await.unwrap();
    let mine = store
        .queue_refine(vec![item.id], "m".into(), ts(2))
        .await
        .unwrap();
    assert_eq!(mine, auto);
    assert_eq!(
        store.job(mine).await.unwrap().unwrap().trigger,
        Trigger::User
    );

    // An auto job left running by a stopped daemon, again and again, ends.
    let (other, _) = store.capture(capture("y", 3, Some(0))).await.unwrap();
    let id = store
        .jobs(10)
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.item_ids == vec![other.id])
        .unwrap()
        .id;
    for n in 1..=4 {
        store.start_job(id.clone(), ts(10 + n)).await.unwrap();
        store.abandon_jobs(ts(10 + n)).await.unwrap();
    }
    let job = store.job(id).await.unwrap().unwrap();
    assert_eq!((job.state, job.attempts), (JobState::Failed, 3));
}

#[tokio::test]
async fn a_follow_up_that_finds_nothing_still_settles_the_questions() {
    // Review M15: else the answered questions wait on, to be paid again.
    let (_dir, store) = open();
    let (item, _) = store
        .capture(capture("sort out the thing", 0, None))
        .await
        .unwrap();
    let job = store
        .queue_refine(vec![item.id], "m".into(), ts(1))
        .await
        .unwrap();
    let asks = Refined {
        patches: Vec::new(),
        ..priority(item.id, &["Which thing?"], "h")
    };
    let sid = finish(&store, &job, vec![asks], 2).await.remove(0);
    let follow = store
        .queue_answer(
            sid.clone(),
            vec!["none, never mind".into()],
            "m".into(),
            ts(3),
        )
        .await
        .unwrap()
        .unwrap();
    let nothing = Refined {
        patches: Vec::new(),
        ..priority(item.id, &[], "h2")
    };
    assert!(finish(&store, &follow, vec![nothing], 4).await.is_empty());
    assert!(
        store
            .list_suggestions(Some(item.id))
            .await
            .unwrap()
            .0
            .is_empty()
    );
    assert!(!has_suggestion(&store, item.id).await);
    assert_eq!(
        store.suggestion(sid).await.unwrap().unwrap().state,
        SuggestionState::Expired
    );
}
