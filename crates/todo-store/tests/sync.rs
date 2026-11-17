//! The sync engine's writes (design 5.4, 5.5): pulled pages, the scope
//! reconciliation, cursors, and the read-only guard on linked Items.

use std::collections::BTreeMap;

use jiff::Timestamp;
use jiff::civil::{Date, date};
use todo_core::remote::{RemoteIssue, RemoteUser};
use todo_core::{
    Actor, ArchiveReason, FieldUpdate, FieldValue, ItemField, LinkState, Mutation, MutationError,
    MutationOp, Priority, Status, StatusCategory, new_ulid,
};
use todo_store::{MutateInput, OpKind, PullPage, Reconcile, Store, StoreError, UndoInput};

fn ts(s: i64) -> Timestamp {
    Timestamp::from_second(s).unwrap()
}

const TODAY: Date = date(2026, 11, 4);

/// What migration 0013 added, taken away, for tests that run the migrations
/// since an older version again.
const UNDO_0013: &str = "DROP INDEX assistant_jobs_runnable; DROP TABLE assistant_calls;
    ALTER TABLE assistant_jobs DROP COLUMN trigger; ALTER TABLE assistant_jobs DROP COLUMN not_before;
    ALTER TABLE assistant_jobs DROP COLUMN attempts; ALTER TABLE assistant_jobs DROP COLUMN answers_for;
    ALTER TABLE assistant_jobs DROP COLUMN answers; ALTER TABLE suggestions DROP COLUMN questions;
    ALTER TABLE items DROP COLUMN has_suggestion; ALTER TABLE items DROP COLUMN waiting_others;";

fn open() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("todo.db")).unwrap();
    (dir, store)
}

fn issue(n: u32, title: &str) -> RemoteIssue {
    RemoteIssue {
        tracker_kind: "jira".into(),
        instance_id: "work-jira".into(),
        remote_id: format!("{}", 10_000 + n),
        key: format!("PLAT-{n}"),
        url: format!("https://jira.example.com/browse/PLAT-{n}"),
        title: title.into(),
        description: String::new(),
        item_type: "Task".into(),
        status_category: StatusCategory::Todo,
        resolution_kind: None,
        remote_status_name: "Open".into(),
        resolution: None,
        priority: Priority::Medium,
        assignee: Some(RemoteUser {
            id: "JIRAUSER1".into(),
            display_name: "Dana Example".into(),
            ..RemoteUser::default()
        }),
        reporter: None,
        labels: vec![],
        components: vec![],
        fix_versions: vec![],
        due_date: None,
        parent_remote_id: None,
        sprint: None,
        story_points: None,
        original_estimate: None,
        remaining_estimate: None,
        created_at: ts(100),
        updated_at: ts(200),
        extras: BTreeMap::new(),
        is_mine: true,
    }
}

fn page(issues: Vec<RemoteIssue>, cursor: Option<i64>) -> PullPage {
    PullPage {
        instance_id: "work-jira".into(),
        issues: issues
            .into_iter()
            .map(|i| (i, vec!["mine".into()]))
            .collect(),
        cursor: cursor.map(|s| ("mine".into(), ts(s))),
        replace_scopes: false,
        now: ts(1_000),
        today: TODAY,
    }
}

async fn by_key(store: &Store, key: &str) -> todo_core::Item {
    let tracked = store.tracked("work-jira".into()).await.unwrap();
    for todo_store::Tracked { id, .. } in tracked {
        let item = store.get_item(id, TODAY).await.unwrap().item;
        if item.remote_link.as_ref().is_some_and(|l| l.key == key) {
            return item;
        }
    }
    panic!("no {key}");
}

fn user_edit(id: todo_core::ItemId, field: ItemField, value: FieldValue) -> MutateInput {
    MutateInput {
        request_id: new_ulid().to_string(),
        actor: Actor::User,
        kind: OpKind::Update,
        mutations: vec![Mutation {
            id,
            expected_revision: None,
            op: MutationOp::Update(vec![FieldUpdate { field, value }]),
        }],
        now: ts(2_000),
        today: TODAY,
        confirm_not_mine: false,
    }
}

#[tokio::test]
async fn a_page_imports_updates_and_moves_the_cursor() {
    let (_dir, store) = open();
    let mut parent = issue(1, "Release 2.3");
    parent.status_category = StatusCategory::InProgress;
    let mut child = issue(2, "Write the notes");
    child.parent_remote_id = Some(parent.remote_id.clone());
    // The subtask comes first; the parent is still found.
    let out = store
        .apply_pull(page(vec![child.clone(), parent.clone()], Some(200)))
        .await
        .unwrap();
    assert_eq!((out.imported.len(), out.updated.len()), (2, 0));
    assert_eq!(
        store
            .sync_cursor("work-jira".into(), "mine".into())
            .await
            .unwrap(),
        Some(ts(200))
    );
    let p = by_key(&store, "PLAT-1").await;
    let c = by_key(&store, "PLAT-2").await;
    assert_eq!(p.status(), Status::InProgress);
    assert_eq!(c.status(), Status::Next);
    assert_eq!(c.core.parent_id, Some(p.id));
    assert_eq!(p.derived.subtasks_total, 1);
    assert_eq!(
        c.remote_link.as_ref().unwrap().url,
        "https://jira.example.com/browse/PLAT-2"
    );
    // The same page again changes nothing and writes no op.
    let again = store
        .apply_pull(page(vec![child.clone(), parent.clone()], Some(200)))
        .await
        .unwrap();
    assert_eq!(
        (again.imported.len(), again.updated.len(), again.result),
        (0, 0, None)
    );
    // A remote edit lands; Overlay set locally survives it.
    store
        .mutate(user_edit(
            c.id,
            ItemField::PrivateNotes,
            FieldValue::Markdown("mine".into()),
        ))
        .await
        .unwrap();
    child.title = "Write the release notes".into();
    child.status_category = StatusCategory::Done;
    child.updated_at = ts(300);
    let edit = store
        .apply_pull(page(vec![child], Some(300)))
        .await
        .unwrap();
    assert_eq!(edit.updated, [c.id]);
    let c = by_key(&store, "PLAT-2").await;
    assert_eq!(
        (c.core.title.as_str(), c.status()),
        ("Write the release notes", Status::Done)
    );
    assert_eq!(c.overlay.private_notes, "mine");
    // The cursor never goes back.
    store.apply_pull(page(vec![], Some(100))).await.unwrap();
    assert_eq!(
        store
            .sync_cursor("work-jira".into(), "mine".into())
            .await
            .unwrap(),
        Some(ts(300))
    );
}

#[tokio::test]
async fn a_linked_item_refuses_core_edits_but_takes_overlay_ones() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "PLAT one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    let err = store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::Mutation {
                error: MutationError::LinkedReadOnly(ItemField::Title),
                ..
            }
        ),
        "{err:?}"
    );
    store
        .mutate(user_edit(
            item.id,
            ItemField::Energy,
            FieldValue::Energy(todo_core::Energy::Low),
        ))
        .await
        .unwrap();
    // Sync ops are never undo entries; the energy edit is.
    let undone = store
        .undo(UndoInput {
            request_id: new_ulid().to_string(),
            expected_op_id: None,
            now: ts(3_000),
            today: TODAY,
        })
        .await
        .unwrap();
    assert!(undone.entry.is_some());
    let again = store
        .undo(UndoInput {
            request_id: new_ulid().to_string(),
            expected_op_id: None,
            now: ts(3_001),
            today: TODAY,
        })
        .await
        .unwrap();
    assert!(again.entry.is_none(), "the import is not undoable");
    assert!(
        store
            .get_item(item.id, TODAY)
            .await
            .unwrap()
            .item
            .is_linked()
    );
}

#[tokio::test]
async fn a_deleted_item_is_left_alone_by_pulls() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    let mut del = user_edit(item.id, ItemField::Title, FieldValue::Cleared);
    del.kind = OpKind::Delete;
    del.mutations[0].op = MutationOp::Delete;
    store.mutate(del).await.unwrap();
    let mut edited = issue(1, "renamed");
    edited.updated_at = ts(900);
    let out = store.apply_pull(page(vec![edited], None)).await.unwrap();
    assert_eq!((out.skipped_deleted, out.imported.len()), (1, 0));
    assert_eq!(
        store
            .get_item(item.id, TODAY)
            .await
            .unwrap()
            .item
            .core
            .title,
        "one"
    );
    // Undeleted (an undo here), it is stale: the pass reads it again by id.
    store
        .undo(UndoInput {
            request_id: new_ulid().to_string(),
            expected_op_id: None,
            now: ts(3_000),
            today: TODAY,
        })
        .await
        .unwrap();
    let tracked = store.tracked("work-jira".into()).await.unwrap();
    assert_eq!(tracked.len(), 1);
    assert!(tracked[0].stale);
}

#[tokio::test]
async fn reconciliation_archives_what_left_scope_and_breaks_what_is_gone() {
    let (_dir, store) = open();
    let mut done = issue(3, "resolved elsewhere");
    store
        .apply_pull(page(
            vec![issue(1, "moved away"), issue(2, "deleted"), done.clone()],
            None,
        ))
        .await
        .unwrap();
    let (a, b, c) = (
        by_key(&store, "PLAT-1").await,
        by_key(&store, "PLAT-2").await,
        by_key(&store, "PLAT-3").await,
    );
    done.status_category = StatusCategory::Done;
    done.updated_at = ts(500);
    let out = store
        .reconcile(Reconcile {
            instance_id: "work-jira".into(),
            out_of_scope: vec![
                (a.id, Some(issue(1, "moved away"))),
                (b.id, None),
                (c.id, Some(done)),
            ],
            now: ts(1_500),
            today: TODAY,
        })
        .await
        .unwrap();
    assert_eq!((out.left_scope, out.broken), (vec![a.id], vec![b.id]));
    let a = store.get_item(a.id, TODAY).await.unwrap().item;
    assert_eq!(
        a.overlay.archived.map(|x| x.reason),
        Some(ArchiveReason::LeftScope)
    );
    assert!(a.derived.scopes.is_empty());
    let b = store.get_item(b.id, TODAY).await.unwrap().item;
    assert_eq!(
        b.remote_link.as_ref().unwrap().link_state,
        LinkState::Broken
    );
    assert_eq!(
        b.overlay.archived.map(|x| x.reason),
        Some(ArchiveReason::RemoteUnavailable)
    );
    // Resolved in Jira: done, not archived for leaving scope.
    let c = store.get_item(c.id, TODAY).await.unwrap().item;
    assert_eq!((c.status(), c.overlay.archived), (Status::Done, None));
    // Back in scope: unarchived.
    let mut back = issue(1, "moved away");
    back.updated_at = ts(2_000);
    store.apply_pull(page(vec![back], None)).await.unwrap();
    let a = store.get_item(a.id, TODAY).await.unwrap().item;
    assert_eq!(
        (a.overlay.archived, a.derived.scopes.clone()),
        (None, vec!["mine".to_owned()])
    );
}

#[tokio::test]
async fn parents_resolve_at_any_depth_in_any_order_but_never_to_a_tombstone() {
    let (_dir, store) = open();
    let epic = issue(1, "epic");
    let mut story = issue(2, "story");
    story.parent_remote_id = Some(epic.remote_id.clone());
    let mut sub = issue(3, "sub-task");
    sub.parent_remote_id = Some(story.remote_id.clone());
    store
        .apply_pull(page(vec![sub.clone(), story.clone(), epic], None))
        .await
        .unwrap();
    let (e, s, t) = (
        by_key(&store, "PLAT-1").await,
        by_key(&store, "PLAT-2").await,
        by_key(&store, "PLAT-3").await,
    );
    assert_eq!(
        (s.core.parent_id, t.core.parent_id),
        (Some(e.id), Some(s.id))
    );
    // A subtask whose parent was deleted here lands at the top level.
    let mut del = user_edit(e.id, ItemField::Title, FieldValue::Cleared);
    del.kind = OpKind::Delete;
    del.mutations[0].op = MutationOp::Delete;
    store.mutate(del).await.unwrap();
    let mut late = issue(4, "late child");
    late.parent_remote_id = Some("10001".into());
    store.apply_pull(page(vec![late], None)).await.unwrap();
    assert_eq!(by_key(&store, "PLAT-4").await.core.parent_id, None);
}

#[tokio::test]
async fn a_subtask_finds_a_parent_that_comes_in_a_later_page() {
    let (_dir, store) = open();
    let story = issue(1, "story");
    let mut sub = issue(2, "sub-task");
    sub.parent_remote_id = Some(story.remote_id.clone());
    store.apply_pull(page(vec![sub], Some(200))).await.unwrap();
    assert_eq!(by_key(&store, "PLAT-2").await.core.parent_id, None);
    let out = store
        .apply_pull(page(vec![story], Some(300)))
        .await
        .unwrap();
    let (s, t) = (
        by_key(&store, "PLAT-1").await,
        by_key(&store, "PLAT-2").await,
    );
    assert_eq!(t.core.parent_id, Some(s.id));
    assert!(
        !t.remote_extras
            .contains_key(todo_core::remote::PENDING_PARENT)
    );
    assert_eq!(s.derived.subtasks_total, 1);
    assert!(out.updated.contains(&t.id));
}

#[tokio::test]
async fn an_unavailable_item_comes_back_when_readable_again() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let a = by_key(&store, "PLAT-1").await;
    store
        .reconcile(Reconcile {
            instance_id: "work-jira".into(),
            out_of_scope: vec![(a.id, None)],
            now: ts(1_500),
            today: TODAY,
        })
        .await
        .unwrap();
    // Unreadable: read again by id on every pass until it answers.
    let stale = |t: Vec<todo_store::Tracked>| t.iter().filter(|t| t.stale).count();
    assert_eq!(stale(store.tracked("work-jira".into()).await.unwrap()), 1);
    let mut back = issue(1, "one");
    back.updated_at = ts(3_000);
    store.apply_pull(page(vec![back], None)).await.unwrap();
    assert_eq!(stale(store.tracked("work-jira".into()).await.unwrap()), 0);
    let a = store.get_item(a.id, TODAY).await.unwrap().item;
    assert_eq!(
        (
            a.overlay.archived,
            a.remote_link.as_ref().unwrap().link_state
        ),
        (None, LinkState::Ok)
    );
    // A person's own archive is never lifted by sync.
    let mut z = user_edit(a.id, ItemField::Title, FieldValue::Cleared);
    z.kind = OpKind::Archive;
    z.mutations[0].op = MutationOp::Archive(ArchiveReason::User);
    store.mutate(z).await.unwrap();
    let mut again = issue(1, "one");
    again.updated_at = ts(4_000);
    store.apply_pull(page(vec![again], None)).await.unwrap();
    let a = store.get_item(a.id, TODAY).await.unwrap().item;
    assert_eq!(
        a.overlay.archived.map(|x| x.reason),
        Some(ArchiveReason::User)
    );
}

#[tokio::test]
async fn an_export_carries_the_cursors_and_replaces_what_sync_pulled_first() {
    let (_a, source) = open();
    source
        .apply_pull(page(vec![issue(1, "One")], Some(300)))
        .await
        .unwrap();
    source
        .apply_pull(PullPage {
            cursor: Some(("\u{0}outside".into(), ts(400))),
            ..page(vec![], None)
        })
        .await
        .unwrap();
    let export = source.export(true).await.unwrap();
    // A new home whose config syncs: a pass pulled before the import.
    let (_b, target) = open();
    target
        .apply_pull(page(vec![issue(2, "Two")], Some(250)))
        .await
        .unwrap();
    target.import(export.revision, export.rows).await.unwrap();
    let keys: Vec<String> = {
        let mut out = Vec::new();
        for todo_store::Tracked { id, .. } in target.tracked("work-jira".into()).await.unwrap() {
            let item = target.get_item(id, TODAY).await.unwrap().item;
            out.push(item.remote_link.unwrap().key);
        }
        out
    };
    assert_eq!(keys, ["PLAT-1"]);
    assert_eq!(
        target
            .sync_cursor("work-jira".into(), "mine".into())
            .await
            .unwrap(),
        Some(ts(300))
    );
    assert_eq!(
        target
            .sync_cursor("work-jira".into(), "\u{0}outside".into())
            .await
            .unwrap(),
        Some(ts(400))
    );
    // Once a person has written, the home is not empty.
    let (_c, used) = open();
    used.apply_pull(page(vec![issue(3, "Three")], None))
        .await
        .unwrap();
    let three = by_key(&used, "PLAT-3").await;
    used.mutate(user_edit(
        three.id,
        ItemField::PrivateNotes,
        FieldValue::Markdown("mine".into()),
    ))
    .await
    .unwrap();
    let export = source.export(true).await.unwrap();
    assert!(matches!(
        used.import(export.revision, export.rows).await,
        Err(StoreError::NotEmpty)
    ));
}

#[tokio::test]
async fn a_scope_pull_adds_its_scope_and_only_reconciliation_replaces_them() {
    let (_d, store) = open();
    let scoped = |name: &str, replace: bool, n: i64| PullPage {
        issues: vec![(
            RemoteIssue {
                updated_at: ts(200 + n),
                ..issue(1, "In both")
            },
            vec![name.to_owned()],
        )],
        replace_scopes: replace,
        ..page(vec![], None)
    };
    store.apply_pull(scoped("mine", false, 0)).await.unwrap();
    store.apply_pull(scoped("sprint", false, 1)).await.unwrap();
    assert_eq!(
        by_key(&store, "PLAT-1").await.derived.scopes,
        ["mine", "sprint"]
    );
    // Changed again: each scope's pull leaves the other's membership.
    store.apply_pull(scoped("mine", false, 2)).await.unwrap();
    assert_eq!(
        by_key(&store, "PLAT-1").await.derived.scopes,
        ["mine", "sprint"]
    );
    // Reconciliation, which listed every scope, says what it is in now.
    store.apply_pull(scoped("sprint", true, 3)).await.unwrap();
    assert_eq!(by_key(&store, "PLAT-1").await.derived.scopes, ["sprint"]);
}

/// The outbox rows of `item`: (field number, state, base, new).
async fn outbox(store: &Store, item: todo_core::ItemId) -> Vec<(u32, String, String, String)> {
    store
        .read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT field, state, base_json, new_json FROM outbox WHERE item_id = ?1 ORDER BY created_at, field",
            )?;
            let rows = stmt
                .query_map([item.to_string()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap()
}

fn status_edit(id: todo_core::ItemId, status: Status) -> MutateInput {
    MutateInput {
        kind: OpKind::SetStatus,
        mutations: vec![Mutation {
            id,
            expected_revision: None,
            op: MutationOp::SetStatus(status),
        }],
        ..user_edit(id, ItemField::Title, FieldValue::Cleared)
    }
}

#[tokio::test]
async fn with_pushes_on_a_pushed_edit_queues_and_the_rest_stays_jiras() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "PLAT one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    let title = ItemField::Title.number();
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap();
    let rows = outbox(&store, item.id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].0, rows[0].1.as_str()), (title, "pending"));
    assert!(
        rows[0].2.contains("PLAT one") && rows[0].3.contains("mine"),
        "{rows:?}"
    );
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(
        (got.core.title.as_str(), got.derived.pending_fields.clone()),
        ("mine", vec![ItemField::Title])
    );
    // A second edit replaces the new value and keeps the base.
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine 2".into()),
        ))
        .await
        .unwrap();
    let rows = outbox(&store, item.id).await;
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].2.contains("PLAT one") && rows[0].3.contains("mine 2"),
        "{rows:?}"
    );
    // Back to Jira's value: nothing left to push.
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("PLAT one".into()),
        ))
        .await
        .unwrap();
    assert_eq!(outbox(&store, item.id).await[0].1, "cancelled");
    assert!(
        store
            .get_item(item.id, TODAY)
            .await
            .unwrap()
            .item
            .derived
            .pending_fields
            .is_empty()
    );
    // Done is a transition: the category and the resolution kind.
    store
        .mutate(status_edit(item.id, Status::Done))
        .await
        .unwrap();
    let pending: Vec<u32> = outbox(&store, item.id)
        .await
        .into_iter()
        .filter(|r| r.1 == "pending")
        .map(|r| r.0)
        .collect();
    assert_eq!(
        pending,
        [
            ItemField::StatusCategory.number(),
            ItemField::ResolutionKind.number()
        ]
    );
    // The description pushes too (ADR-0009), as Markdown.
    store
        .mutate(user_edit(
            item.id,
            ItemField::Description,
            FieldValue::Markdown("## Steps".into()),
        ))
        .await
        .unwrap();
    let rows = outbox(&store, item.id).await;
    let row = rows
        .iter()
        .find(|r| r.0 == ItemField::Description.number())
        .unwrap();
    assert_eq!(
        (row.1.as_str(), row.3.as_str()),
        ("pending", r###"{"markdown":"## Steps"}"###)
    );
    // What does not push is still Jira's.
    let err = store
        .mutate(user_edit(
            item.id,
            ItemField::ItemType,
            FieldValue::String("Bug".into()),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::Mutation {
                error: MutationError::LinkedReadOnly(ItemField::ItemType),
                ..
            }
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn undo_of_a_pushed_edit_queues_the_old_value_and_delete_cancels() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "PLAT one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(user_edit(
            item.id,
            ItemField::Priority,
            FieldValue::Priority(Priority::High),
        ))
        .await
        .unwrap();
    store
        .undo(UndoInput {
            request_id: new_ulid().to_string(),
            expected_op_id: None,
            now: ts(3_000),
            today: TODAY,
        })
        .await
        .unwrap();
    // Undone back to Jira's value: the queued change is cancelled.
    assert_eq!(outbox(&store, item.id).await[0].1, "cancelled");
    // Redo queues it again.
    store
        .redo(UndoInput {
            request_id: new_ulid().to_string(),
            expected_op_id: None,
            now: ts(3_001),
            today: TODAY,
        })
        .await
        .unwrap();
    assert_eq!(
        outbox(&store, item.id)
            .await
            .iter()
            .filter(|r| r.1 == "pending")
            .count(),
        1
    );
    // A delete cancels what waits.
    let mut del = user_edit(item.id, ItemField::Title, FieldValue::Cleared);
    del.kind = OpKind::Delete;
    del.mutations[0].op = MutationOp::Delete;
    store.mutate(del).await.unwrap();
    assert!(
        outbox(&store, item.id)
            .await
            .iter()
            .all(|r| r.1 == "cancelled")
    );
    // Undone at once, before any pull: the edit it dropped is not shown as
    // if it stood. The Item is read again by id, and Jira's value comes back.
    store.undo(undo_input()).await.unwrap();
    let back = store.get_item(item.id, TODAY).await.unwrap().item;
    assert!(!back.is_deleted());
    assert!(back.derived.pending_fields.is_empty());
    let tracked = store.tracked("work-jira".into()).await.unwrap();
    assert!(
        tracked.iter().any(|t| t.id == item.id && t.stale),
        "{tracked:?}"
    );
    store
        .apply_pull(page(
            vec![RemoteIssue {
                updated_at: ts(400),
                ..issue(1, "PLAT one")
            }],
            None,
        ))
        .await
        .unwrap();
    let back = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(
        back.core.priority, item.core.priority,
        "Jira's, not the dropped High"
    );
}

#[tokio::test]
async fn pushes_off_or_a_broken_link_keeps_every_core_field_read_only() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "PLAT one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    let title = || user_edit(item.id, ItemField::Title, FieldValue::String("mine".into()));
    assert!(store.mutate(title()).await.is_err(), "off by default");
    store.set_pushes(Some("work-jira"));
    store
        .reconcile(Reconcile {
            instance_id: "work-jira".into(),
            out_of_scope: vec![(item.id, None)],
            now: ts(1_500),
            today: TODAY,
        })
        .await
        .unwrap();
    assert!(store.mutate(title()).await.is_err(), "a broken link");
    assert!(outbox(&store, item.id).await.is_empty());
}

#[tokio::test]
async fn a_pull_keeps_a_waiting_edit_drops_a_landed_one_and_lets_jira_win_otherwise() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "PLAT one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap();
    let pulled = |title: &str, at: i64| RemoteIssue {
        updated_at: ts(at),
        ..issue(1, title)
    };
    let title = |s: &Store| {
        let s = s.clone();
        async move { s.get_item(item.id, TODAY).await.unwrap().item }
    };
    // Jira still at the base (another field changed): the local title stays.
    let mut other = pulled("PLAT one", 300);
    other.priority = Priority::High;
    store.apply_pull(page(vec![other], None)).await.unwrap();
    let got = title(&store).await;
    assert_eq!(
        (got.core.title.as_str(), got.core.priority),
        ("mine", Priority::High)
    );
    assert_eq!(got.derived.pending_fields, [ItemField::Title]);
    // Jira at the local value: the push landed (or someone made it).
    store
        .apply_pull(page(vec![pulled("mine", 400)], None))
        .await
        .unwrap();
    let got = title(&store).await;
    assert!(got.derived.pending_fields.is_empty());
    assert_eq!(outbox(&store, item.id).await[0].1, "done");
    // A new edit, then Jira changes it otherwise: Jira wins, yours is kept.
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine again".into()),
        ))
        .await
        .unwrap();
    store
        .apply_pull(page(vec![pulled("theirs", 500)], None))
        .await
        .unwrap();
    let got = title(&store).await;
    assert_eq!(got.core.title, "theirs");
    assert!(got.derived.pending_fields.is_empty());
    assert!(got.derived.has_conflict);
    let suggestion: (String, String, String, String) = store
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT s.kind, s.rationale, p.expected_old_json, p.new_json
                 FROM suggestions s JOIN suggestion_patches p ON p.suggestion_id = s.id
                 WHERE s.item_id = ?1",
                [item.id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(suggestion.0, "sync_conflict");
    assert!(
        suggestion.1.contains("the title on PLAT-1"),
        "{suggestion:?}"
    );
    assert!(
        suggestion.2.contains("theirs") && suggestion.3.contains("mine again"),
        "{suggestion:?}"
    );
}

#[tokio::test]
async fn an_export_carries_what_waits_to_push_and_the_suggestions() {
    let (_a, source) = open();
    source
        .apply_pull(page(vec![issue(1, "PLAT one")], None))
        .await
        .unwrap();
    let item = by_key(&source, "PLAT-1").await;
    source.set_pushes(Some("work-jira"));
    // A conflict on the title, and a priority still waiting.
    source
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap();
    source
        .apply_pull(page(
            vec![RemoteIssue {
                updated_at: ts(500),
                ..issue(1, "theirs")
            }],
            None,
        ))
        .await
        .unwrap();
    source
        .mutate(user_edit(
            item.id,
            ItemField::Priority,
            FieldValue::Priority(Priority::High),
        ))
        .await
        .unwrap();
    for history in [true, false] {
        let export = source.export(history).await.unwrap();
        let (_b, target) = open();
        target.import(export.revision, export.rows).await.unwrap();
        let again = target.export(history).await.unwrap();
        let back = source.export(history).await.unwrap();
        let pick = |rows: &[todo_store::ExportRow]| {
            rows.iter()
                .filter_map(|r| match r {
                    todo_store::ExportRow::Outbox(o) => {
                        Some(format!("o {} {} {}", o.field, o.state, o.op_id.is_some()))
                    }
                    todo_store::ExportRow::Suggestion(s) => {
                        Some(format!("s {} {} {}", s.kind, s.state, s.patches.len()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(pick(&again.rows), pick(&back.rows), "history {history}");
        let ours = pick(&back.rows);
        assert!(
            ours.iter()
                .any(|r| r.starts_with("s sync_conflict pending 1")),
            "{ours:?}"
        );
        assert!(
            ours.iter()
                .any(|r| r == &format!("o {} pending {history}", ItemField::Priority.number())),
            "{ours:?}"
        );
        let got = target.get_item(item.id, TODAY).await.unwrap().item;
        assert_eq!(got.derived.pending_fields, [ItemField::Priority]);
        assert!(got.derived.has_conflict);
    }
}

/// The pending Suggestions of `item`: kind and each patch's field number.
async fn suggestions(store: &Store, item: todo_core::ItemId) -> Vec<(String, Vec<u32>)> {
    store
        .read(move |conn| {
            let mut s = conn.prepare("SELECT id, kind FROM suggestions WHERE item_id = ?1 AND state = 'pending' ORDER BY created_at")?;
            let rows: Vec<(String, String)> = s
                .query_map([item.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let mut out = Vec::new();
            for (id, kind) in rows {
                let mut p = conn.prepare("SELECT field FROM suggestion_patches WHERE suggestion_id = ?1 ORDER BY ord")?;
                let fields = p.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
                out.push((kind, fields));
            }
            Ok(out)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_status_is_judged_as_one_pair() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(status_edit(item.id, Status::Done))
        .await
        .unwrap();
    // Jira moved it to In Progress meanwhile: Jira wins the whole status.
    let mut doing = issue(1, "one");
    doing.status_category = StatusCategory::InProgress;
    doing.updated_at = ts(500);
    store.apply_pull(page(vec![doing], None)).await.unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(
        (got.status(), got.core.resolution_kind),
        (Status::InProgress, None)
    );
    assert!(
        got.derived.pending_fields.is_empty(),
        "{:?}",
        got.derived.pending_fields
    );
    assert_eq!(
        suggestions(&store, item.id).await,
        [(
            "sync_conflict".to_owned(),
            vec![
                ItemField::StatusCategory.number(),
                ItemField::ResolutionKind.number()
            ]
        )]
    );
}

#[tokio::test]
async fn done_to_cancelled_keeps_a_conflict_when_jira_reopens() {
    let (_dir, store) = open();
    let mut done = issue(1, "one");
    done.status_category = StatusCategory::Done;
    done.resolution_kind = Some(todo_core::ResolutionKind::Done);
    store.apply_pull(page(vec![done], None)).await.unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(status_edit(item.id, Status::Cancelled))
        .await
        .unwrap();
    // Only the resolution kind waits; Jira reopens.
    let reopened = RemoteIssue {
        updated_at: ts(500),
        ..issue(1, "one")
    };
    store.apply_pull(page(vec![reopened], None)).await.unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.status(), Status::Next);
    assert!(got.derived.has_conflict);
    assert_eq!(suggestions(&store, item.id).await.len(), 1);
}

#[tokio::test]
async fn labels_compare_as_a_set() {
    let (_dir, store) = open();
    let mut tagged = issue(1, "one");
    tagged.labels = vec!["a".into(), "b".into()];
    store
        .apply_pull(page(vec![tagged.clone()], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    // A reorder is no change to push.
    store
        .mutate(user_edit(
            item.id,
            ItemField::Labels,
            FieldValue::StringSet(vec!["b".into(), "a".into()]),
        ))
        .await
        .unwrap();
    assert!(outbox(&store, item.id).await.is_empty());
    // A new label lands; Jira gives them back sorted: done, not a conflict.
    store
        .mutate(user_edit(
            item.id,
            ItemField::Labels,
            FieldValue::StringSet(vec!["b".into(), "a".into(), "0".into()]),
        ))
        .await
        .unwrap();
    let landed = RemoteIssue {
        labels: vec!["0".into(), "a".into(), "b".into()],
        updated_at: ts(500),
        ..tagged
    };
    store.apply_pull(page(vec![landed], None)).await.unwrap();
    assert_eq!(outbox(&store, item.id).await[0].1, "done");
    assert!(suggestions(&store, item.id).await.is_empty());
}

#[tokio::test]
async fn with_pushes_turned_off_undo_and_delete_still_settle_what_waits() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap();
    store.set_pushes(None);
    store
        .undo(UndoInput {
            request_id: new_ulid().to_string(),
            expected_op_id: None,
            now: ts(3_000),
            today: TODAY,
        })
        .await
        .unwrap();
    assert_eq!(outbox(&store, item.id).await[0].1, "cancelled");
    // And the next pull does not bring the undone title back.
    store
        .apply_pull(page(
            vec![RemoteIssue {
                updated_at: ts(500),
                ..issue(1, "one")
            }],
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        store
            .get_item(item.id, TODAY)
            .await
            .unwrap()
            .item
            .core
            .title,
        "one"
    );
}

#[tokio::test]
async fn with_pushes_off_an_undo_of_a_pushed_edit_waits_for_pushes() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap();
    // Jira took it: the row is done.
    send(&store, item.id).await;
    store
        .apply_pull(page(vec![titled(1, "mine", 300)], None))
        .await
        .unwrap();
    assert_eq!(outbox(&store, item.id).await[0].1, "done");
    // Pushes off, then undo: "one" is shown, and waits to push, rather than
    // leave the Item apart from Jira with nothing to say so.
    store.set_pushes(None);
    store.undo(undo_input()).await.unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.core.title, "one");
    assert_eq!(got.derived.pending_fields, [ItemField::Title]);
    let rows = outbox(&store, item.id).await;
    assert_eq!(rows.last().unwrap().1, "pending", "{rows:?}");
    // Pushes on again: it goes.
    store.set_pushes(Some("work-jira"));
    let sent = send(&store, item.id).await;
    assert_eq!(sent[0].new, FieldValue::String("one".into()));
}

#[tokio::test]
async fn reconciliation_keeps_a_waiting_edit_as_a_pull_does() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap();
    store
        .reconcile(Reconcile {
            instance_id: "work-jira".into(),
            out_of_scope: vec![(item.id, Some(issue(1, "one")))],
            now: ts(1_500),
            today: TODAY,
        })
        .await
        .unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(
        (got.core.title.as_str(), got.derived.pending_fields.clone()),
        ("mine", vec![ItemField::Title])
    );
}

#[tokio::test]
async fn only_the_pushing_instance_takes_pushed_edits() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("other-jira"));
    assert!(
        store
            .mutate(user_edit(
                item.id,
                ItemField::Title,
                FieldValue::String("mine".into())
            ))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_import_over_one_that_brought_waiting_pushes_replaces_it() {
    let (_a, source) = open();
    source
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&source, "PLAT-1").await;
    source.set_pushes(Some("work-jira"));
    source
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap();
    let (_b, target) = open();
    let woken = target.pushes_queued();
    for _ in 0..2 {
        // Without the history: only sync's rows and the outbox remain.
        let export = source.export(false).await.unwrap();
        target.import(export.revision, export.rows).await.unwrap();
    }
    assert_eq!(outbox(&target, item.id).await.len(), 1);
    // What it brought to push wakes the worker, not the next poll.
    tokio::time::timeout(std::time::Duration::from_secs(1), woken.notified())
        .await
        .expect("an import wakes the push worker");
}

#[tokio::test]
async fn a_pull_while_a_status_push_waits_leaves_the_item_as_it_was() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(status_edit(item.id, Status::Done))
        .await
        .unwrap();
    let before = store.get_item(item.id, TODAY).await.unwrap().item;
    // The same issue again (the cursor's overlap): nothing to write.
    let out = store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    assert_eq!(out.result, None);
    let after = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(after.revision, before.revision);
    assert_eq!(
        after.derived.staleness.status_entered_at,
        before.derived.staleness.status_entered_at
    );
}

/// The worker's steps for `item`, as the daemon runs them: what is due,
/// marked in flight with `send` (its new value when `None`).
async fn send(store: &Store, item: todo_core::ItemId) -> Vec<todo_store::outbox::Waiting> {
    let due = store
        .due_pushes("work-jira".into(), ts(5_000), 50)
        .await
        .unwrap();
    let rows = due.into_iter().find(|d| d.item_id == item).unwrap().rows;
    let sends = rows.iter().map(|w| (w.clone(), w.new.clone())).collect();
    let begun = store.begin_push(sends, ts(5_000)).await.unwrap();
    rows.into_iter()
        .filter(|w| begun.contains(&w.id))
        .map(|mut w| {
            w.sent = Some(w.new.clone());
            w
        })
        .collect()
}

fn titled(n: u32, title: &str, updated: i64) -> RemoteIssue {
    RemoteIssue {
        updated_at: ts(updated),
        ..issue(n, title)
    }
}

#[tokio::test]
async fn an_edit_while_its_push_is_in_flight_goes_next_not_lost_or_a_conflict() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    let edit = |t: &str| user_edit(item.id, ItemField::Title, FieldValue::String(t.into()));
    store.mutate(edit("two")).await.unwrap();
    let rows = send(&store, item.id).await;
    // While "two" is on its way, the person types "three".
    store.mutate(edit("three")).await.unwrap();
    store
        .record_push(
            item.id,
            "PLAT-1".into(),
            rows,
            todo_store::outbox::PushResult::Sent,
            ts(5_001),
        )
        .await
        .unwrap();
    // Jira read back at "two": the push landed, and "three" goes next.
    store
        .apply_pull(page(vec![titled(1, "two", 300)], None))
        .await
        .unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.core.title, "three");
    assert!(!got.derived.has_conflict);
    let rows = outbox(&store, item.id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "pending");
    assert!(
        rows[0].2.contains("two") && rows[0].3.contains("three"),
        "{rows:?}"
    );

    // An edit back to the old value while a push is in flight is pushed
    // too (Jira will have the sent one), not dropped.
    let rows = send(&store, item.id).await;
    store.mutate(edit("two")).await.unwrap();
    store
        .record_push(
            item.id,
            "PLAT-1".into(),
            rows,
            todo_store::outbox::PushResult::Sent,
            ts(5_002),
        )
        .await
        .unwrap();
    store
        .apply_pull(page(vec![titled(1, "three", 400)], None))
        .await
        .unwrap();
    let rows = outbox(&store, item.id).await;
    let waiting: Vec<_> = rows.iter().filter(|r| r.1 == "pending").collect();
    assert_eq!(waiting.len(), 1, "{rows:?}");
    assert!(waiting[0].2.contains("three") && waiting[0].3.contains("two"));
    assert_eq!(
        store
            .get_item(item.id, TODAY)
            .await
            .unwrap()
            .item
            .core
            .title,
        "two"
    );
}

#[tokio::test]
async fn a_refusal_fails_only_what_was_sent_and_reads_the_item_again() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("bad".into()),
        ))
        .await
        .unwrap();
    let rows = send(&store, item.id).await;
    store
        .record_push(
            item.id,
            "PLAT-1".into(),
            rows,
            todo_store::outbox::PushResult::Refused {
                error: "refused (400)".into(),
                jira: vec![(ItemField::Title, FieldValue::String("one".into()))],
            },
            ts(5_001),
        )
        .await
        .unwrap();
    assert_eq!(outbox(&store, item.id).await[0].1, "failed");
    // Read again by id next pass, should the read-back fail.
    let tracked = store.tracked("work-jira".into()).await.unwrap();
    assert!(tracked.iter().any(|t| t.id == item.id && t.stale));

    // Sent, edited meanwhile, then refused: the new value waits for its own
    // try, and no Suggestion is made for it.
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("bad again".into()),
        ))
        .await
        .unwrap();
    let rows = send(&store, item.id).await;
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("good".into()),
        ))
        .await
        .unwrap();
    store
        .record_push(
            item.id,
            "PLAT-1".into(),
            rows,
            todo_store::outbox::PushResult::Refused {
                error: "refused (400)".into(),
                jira: vec![(ItemField::Title, FieldValue::String("one".into()))],
            },
            ts(5_002),
        )
        .await
        .unwrap();
    let rows = outbox(&store, item.id).await;
    assert_eq!(rows.last().unwrap().1, "pending", "{rows:?}");
    assert!(rows.last().unwrap().3.contains("good"));
}

#[tokio::test]
async fn with_pushes_off_a_pull_shows_jiras_value_and_the_edit_waits() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap();
    // The kill switch: read-only as M9, Jira's value shows.
    store.set_pushes(None);
    store
        .apply_pull(page(vec![titled(1, "jira's", 300)], None))
        .await
        .unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.core.title, "jira's");
    assert!(!got.derived.has_conflict);
    assert_eq!(outbox(&store, item.id).await[0].1, "pending");
}

#[tokio::test]
async fn a_retry_due_is_when_the_loop_wakes() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    assert_eq!(store.next_push_at("work-jira".into()).await.unwrap(), None);
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap();
    let rows = send(&store, item.id).await;
    store
        .record_push(
            item.id,
            "PLAT-1".into(),
            rows,
            todo_store::outbox::PushResult::Retry {
                at: ts(5_010),
                error: "rate limited".into(),
            },
            ts(5_000),
        )
        .await
        .unwrap();
    assert_eq!(
        store.next_push_at("work-jira".into()).await.unwrap(),
        Some(ts(5_010))
    );
}

/// PLAT-1 with a sync_conflict on its title: "mine" waited, Jira made it
/// "theirs". Returns the Item's id and the Suggestion.
async fn title_conflict(store: &Store) -> (todo_core::ItemId, todo_core::suggestion::Suggestion) {
    store
        .apply_pull(page(vec![issue(1, "PLAT one")], None))
        .await
        .unwrap();
    let item = by_key(store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap();
    store
        .apply_pull(page(vec![titled(1, "theirs", 500)], None))
        .await
        .unwrap();
    let (mut all, _) = store.list_suggestions(Some(item.id)).await.unwrap();
    assert_eq!(all.len(), 1);
    (item.id, all.remove(0))
}

fn apply_input(patches: &[&str]) -> todo_store::ApplyInput {
    todo_store::ApplyInput {
        request_id: new_ulid().to_string(),
        patch_ids: patches.iter().map(|p| (*p).to_owned()).collect(),
        confirm_not_mine: false,
        now: ts(6_000),
        today: TODAY,
    }
}

fn undo_input() -> UndoInput {
    UndoInput {
        request_id: new_ulid().to_string(),
        expected_op_id: None,
        now: ts(7_000),
        today: TODAY,
    }
}

#[tokio::test]
async fn applying_a_conflict_sets_yours_again_and_pushes_it_and_undo_offers_it_again() {
    use todo_core::suggestion::{PatchState, SuggestionState};
    let (_dir, store) = open();
    let (item, s) = title_conflict(&store).await;
    let patch = s.patches[0].id.clone();
    assert_eq!(
        s.patches[0].expected_old,
        FieldValue::String("theirs".into())
    );
    let out = store
        .apply_suggestion_patches(apply_input(&[&patch]))
        .await
        .unwrap();
    assert!(out.skipped.is_empty());
    assert_eq!(out.suggestions[0].state, SuggestionState::Applied);
    assert_eq!(out.suggestions[0].patches[0].state, PatchState::Applied);
    let got = store.get_item(item, TODAY).await.unwrap().item;
    assert_eq!(got.core.title, "mine");
    assert!(!got.derived.has_conflict);
    // An edit like any other: it is queued for Jira, from Jira's value.
    assert_eq!(got.derived.pending_fields, [ItemField::Title]);
    let waiting: Vec<_> = outbox(&store, item)
        .await
        .into_iter()
        .filter(|r| r.1 == "pending")
        .collect();
    assert!(waiting[0].2.contains("theirs") && waiting[0].3.contains("mine"));
    assert!(store.list_suggestions(None).await.unwrap().0.is_empty());
    // One undo entry, named for the Suggestion.
    let undo = store.undo_state().await.unwrap().undo.unwrap();
    assert_eq!(undo.kind, OpKind::ApplySuggestion);
    assert_eq!(undo.description, "apply suggestion \"mine\"");

    // Undo: Jira's title again, nothing to push, and the Suggestion waits.
    store.undo(undo_input()).await.unwrap();
    let got = store.get_item(item, TODAY).await.unwrap().item;
    assert_eq!(got.core.title, "theirs");
    assert!(got.derived.pending_fields.is_empty());
    assert!(got.derived.has_conflict);
    let (all, _) = store.list_suggestions(None).await.unwrap();
    assert_eq!(all[0].state, SuggestionState::Pending);
    // Redo applies it again.
    store.redo(undo_input()).await.unwrap();
    let got = store.get_item(item, TODAY).await.unwrap().item;
    assert_eq!(
        (got.core.title.as_str(), got.derived.has_conflict),
        ("mine", false)
    );
    assert!(store.list_suggestions(None).await.unwrap().0.is_empty());
}

#[tokio::test]
async fn a_stale_patch_is_skipped_and_its_suggestion_expires() {
    use todo_core::suggestion::{PatchState, SuggestionState};
    let (_dir, store) = open();
    let (item, s) = title_conflict(&store).await;
    // Jira changed it again since the Suggestion was made.
    store
        .apply_pull(page(vec![titled(1, "theirs 2", 600)], None))
        .await
        .unwrap();
    let patch = s.patches[0].id.clone();
    let out = store
        .apply_suggestion_patches(apply_input(&[&patch]))
        .await
        .unwrap();
    assert_eq!(out.skipped, std::slice::from_ref(&patch));
    assert_eq!(out.suggestions[0].state, SuggestionState::Expired);
    assert_eq!(out.suggestions[0].patches[0].state, PatchState::Stale);
    let got = store.get_item(item, TODAY).await.unwrap().item;
    assert_eq!(got.core.title, "theirs 2");
    assert!(!got.derived.has_conflict, "nothing waits for it any more");
    // Not an undo entry: it changed no field.
    assert_ne!(
        store.undo_state().await.unwrap().undo.map(|u| u.kind),
        Some(OpKind::ApplySuggestion)
    );
    // Again: already stale, skipped, nothing changes.
    let out = store
        .apply_suggestion_patches(apply_input(&[&patch]))
        .await
        .unwrap();
    assert_eq!(out.skipped, [patch]);
    // An unknown patch is an error, and nothing is applied.
    let err = store
        .apply_suggestion_patches(apply_input(&["nope"]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::PatchNotFound(ref p) if p == "nope"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_status_conflict_applies_as_one_pair_and_queues_one_transition() {
    use todo_core::suggestion::SuggestionState;
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(status_edit(item.id, Status::Done))
        .await
        .unwrap();
    let mut doing = issue(1, "one");
    doing.status_category = StatusCategory::InProgress;
    doing.updated_at = ts(500);
    store.apply_pull(page(vec![doing], None)).await.unwrap();
    let (all, _) = store.list_suggestions(Some(item.id)).await.unwrap();
    assert_eq!(all[0].patches.len(), 2);
    // Naming the category alone applies the resolution kind with it.
    let category = all[0]
        .patches
        .iter()
        .find(|p| p.field == ItemField::StatusCategory)
        .unwrap()
        .id
        .clone();
    let out = store
        .apply_suggestion_patches(apply_input(&[&category]))
        .await
        .unwrap();
    assert!(out.skipped.is_empty());
    assert_eq!(out.suggestions[0].state, SuggestionState::Applied);
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.status(), Status::Done);
    assert_eq!(
        got.derived.pending_fields,
        [ItemField::StatusCategory, ItemField::ResolutionKind]
    );
    // One change waiting: the transition.
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (1, 0)
    );
    let entries = store.outbox(None).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .all(|e| e.state == "pending" && e.key == "PLAT-1")
    );
}

#[tokio::test]
async fn rejecting_drops_the_marker_and_lets_a_refusal_go() {
    use todo_core::suggestion::SuggestionState;
    let (_dir, store) = open();
    let (item, s) = title_conflict(&store).await;
    let before = store.get_item(item, TODAY).await.unwrap().item;
    let out = store
        .reject_suggestion(new_ulid().to_string(), s.id.clone(), ts(6_000), TODAY)
        .await
        .unwrap();
    assert_eq!(out.suggestion.state, SuggestionState::Rejected);
    let got = store.get_item(item, TODAY).await.unwrap().item;
    assert!(!got.derived.has_conflict);
    assert!(
        got.revision > before.revision,
        "the marker's change is streamed"
    );
    assert_eq!(got.core.title, "theirs", "Jira's value stands");
    assert!(store.list_suggestions(None).await.unwrap().0.is_empty());
    // Never an undo entry.
    assert_ne!(
        store.undo_state().await.unwrap().undo.map(|u| u.kind),
        Some(OpKind::RejectSuggestion)
    );
    // Rejecting again changes nothing; an unknown one is an error.
    let again = store
        .reject_suggestion(new_ulid().to_string(), s.id.clone(), ts(6_001), TODAY)
        .await
        .unwrap();
    assert_eq!(again.suggestion.state, SuggestionState::Rejected);
    assert!(matches!(
        store
            .reject_suggestion(new_ulid().to_string(), "nope".into(), ts(6_002), TODAY)
            .await,
        Err(StoreError::SuggestionNotFound(_))
    ));

    // A refusal counts as failed while its push_failed Suggestion waits.
    store
        .mutate(user_edit(
            item,
            ItemField::Title,
            FieldValue::String("bad".into()),
        ))
        .await
        .unwrap();
    let rows = send(&store, item).await;
    store
        .record_push(
            item,
            "PLAT-1".into(),
            rows,
            todo_store::outbox::PushResult::Refused {
                error: "refused (400)".into(),
                jira: vec![(ItemField::Title, FieldValue::String("theirs".into()))],
            },
            ts(6_100),
        )
        .await
        .unwrap();
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (0, 1)
    );
    let failed = store.outbox(None).await.unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].state, "failed");
    assert_eq!(failed[0].last_error.as_deref(), Some("refused (400)"));
    let (all, _) = store.list_suggestions(None).await.unwrap();
    store
        .reject_suggestion(new_ulid().to_string(), all[0].id.clone(), ts(6_200), TODAY)
        .await
        .unwrap();
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (0, 0)
    );
    assert!(store.outbox(None).await.unwrap().is_empty());
    assert!(
        !store
            .get_item(item, TODAY)
            .await
            .unwrap()
            .item
            .derived
            .has_push_failure
    );
}

#[tokio::test]
async fn reapplying_a_refused_value_queues_it_again() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("two".into()),
        ))
        .await
        .unwrap();
    let rows = send(&store, item.id).await;
    store
        .record_push(
            item.id,
            "PLAT-1".into(),
            rows,
            todo_store::outbox::PushResult::Refused {
                error: "refused (400)".into(),
                jira: vec![(ItemField::Title, FieldValue::String("one".into()))],
            },
            ts(5_001),
        )
        .await
        .unwrap();
    // The read-back puts Jira's value back.
    store
        .apply_pull(page(vec![titled(1, "one", 300)], None))
        .await
        .unwrap();
    let (all, _) = store.list_suggestions(None).await.unwrap();
    assert_eq!(
        all[0].kind,
        todo_core::suggestion::SuggestionKind::PushFailed
    );
    assert_eq!(all[0].error.as_deref(), Some("refused (400)"));
    let patch = all[0].patches[0].id.clone();
    store
        .apply_suggestion_patches(apply_input(&[&patch]))
        .await
        .unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.core.title, "two");
    assert!(!got.derived.has_push_failure);
    // A try of its own: waiting, and the old refusal no longer counts.
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (1, 0)
    );
}

#[tokio::test]
async fn applying_is_guarded_as_a_direct_edit_and_skips_a_deleted_item() {
    let (_dir, store) = open();
    let (item, s) = title_conflict(&store).await;
    let patch = s.patches[0].id.clone();
    // The kill switch: the title no longer pushes, so it is Jira's.
    store.set_pushes(None);
    let err = store
        .apply_suggestion_patches(apply_input(&[&patch]))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::PatchRefused {
                error: MutationError::LinkedReadOnly(ItemField::Title),
                ..
            }
        ),
        "{err:?}"
    );
    store.set_pushes(Some("work-jira"));
    // Deleted: its Suggestions are not listed, and its patches wait.
    let mut del = user_edit(item, ItemField::Title, FieldValue::Cleared);
    del.kind = OpKind::Delete;
    del.mutations[0].op = MutationOp::Delete;
    store.mutate(del).await.unwrap();
    assert!(store.list_suggestions(None).await.unwrap().0.is_empty());
    let out = store
        .apply_suggestion_patches(apply_input(&[&patch]))
        .await
        .unwrap();
    assert_eq!(out.skipped, [patch]);
    assert_eq!(
        out.suggestions[0].state,
        todo_core::suggestion::SuggestionState::Pending
    );
}

#[tokio::test]
async fn someone_elses_issue_needs_the_say_so_and_a_replay_answers_the_same() {
    let (_dir, store) = open();
    let mut theirs = issue(1, "PLAT one");
    theirs.is_mine = false;
    store
        .apply_pull(page(vec![theirs.clone()], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    let mut edit = user_edit(item.id, ItemField::Title, FieldValue::String("mine".into()));
    edit.confirm_not_mine = true;
    store.mutate(edit).await.unwrap();
    store
        .apply_pull(page(
            vec![RemoteIssue {
                title: "theirs".into(),
                updated_at: ts(500),
                ..theirs
            }],
            None,
        ))
        .await
        .unwrap();
    let (all, _) = store.list_suggestions(None).await.unwrap();
    let patch = all[0].patches[0].id.clone();
    let err = store
        .apply_suggestion_patches(apply_input(&[&patch]))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::PatchRefused {
                error: MutationError::NotMine(ItemField::Title),
                ..
            }
        ),
        "{err:?}"
    );
    let mut confirmed = apply_input(&[&patch]);
    confirmed.confirm_not_mine = true;
    let first = store
        .apply_suggestion_patches(confirmed.clone())
        .await
        .unwrap();
    let replay = store.apply_suggestion_patches(confirmed).await.unwrap();
    assert_eq!(replay.result, first.result);
    assert!(replay.skipped.is_empty());
    assert_eq!(replay.items[0].core.title, "mine");
}

/// Refuses what `send` begins for `item`, Jira staying at `jira`.
async fn refuse(
    store: &Store,
    item: todo_core::ItemId,
    field: ItemField,
    jira: FieldValue,
    at: i64,
) {
    let rows = send(store, item).await;
    store
        .record_push(
            item,
            "PLAT-1".into(),
            rows,
            todo_store::outbox::PushResult::Refused {
                error: "refused (400)".into(),
                jira: vec![(field, jira)],
            },
            ts(at),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_redo_clears_only_the_refusals_of_what_it_restored() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    // The title and labels go in one PUT, and Jira refuses both.
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("bad".into()),
        ))
        .await
        .unwrap();
    store
        .mutate(user_edit(
            item.id,
            ItemField::Labels,
            FieldValue::StringSet(vec!["x".into()]),
        ))
        .await
        .unwrap();
    let rows = send(&store, item.id).await;
    store
        .record_push(
            item.id,
            "PLAT-1".into(),
            rows,
            todo_store::outbox::PushResult::Refused {
                error: "refused (400)".into(),
                jira: vec![
                    (ItemField::Title, FieldValue::String("one".into())),
                    (ItemField::Labels, FieldValue::StringSet(vec![])),
                ],
            },
            ts(5_001),
        )
        .await
        .unwrap();
    store
        .apply_pull(page(vec![titled(1, "one", 300)], None))
        .await
        .unwrap();
    let refused = || async { store.outbox_counts("work-jira".into()).await.unwrap().1 };
    assert_eq!(refused().await, 2);
    // Both re-applied, then undone: both count again.
    let (all, _) = store.list_suggestions(None).await.unwrap();
    let ids: Vec<String> = all[0].patches.iter().map(|p| p.id.clone()).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    store
        .apply_suggestion_patches(apply_input(&refs))
        .await
        .unwrap();
    assert_eq!(refused().await, 0);
    store.undo(undo_input()).await.unwrap();
    assert_eq!(refused().await, 2);
    // Jira moves the title; the redo restores the labels only, so the
    // title's patch still waits, and its refusal still counts.
    store
        .apply_pull(page(vec![titled(1, "jira's", 400)], None))
        .await
        .unwrap();
    store.redo(undo_input()).await.unwrap();
    assert_eq!(refused().await, 1, "the title's refusal stands");
}

#[tokio::test]
async fn a_refusal_counts_once_and_not_after_it_is_dealt_with() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    let title = |t: &str| user_edit(item.id, ItemField::Title, FieldValue::String(t.into()));
    let jira_title = || FieldValue::String("one".into());
    store.mutate(title("bad")).await.unwrap();
    refuse(&store, item.id, ItemField::Title, jira_title(), 5_001).await;
    store
        .apply_pull(page(vec![titled(1, "one", 300)], None))
        .await
        .unwrap();
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (0, 1)
    );
    // Re-applied and refused again: one refusal of the title, not two.
    let (all, _) = store.list_suggestions(None).await.unwrap();
    store
        .apply_suggestion_patches(apply_input(&[&all[0].patches[0].id]))
        .await
        .unwrap();
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (1, 0)
    );
    refuse(&store, item.id, ItemField::Title, jira_title(), 5_002).await;
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (0, 1)
    );
    assert_eq!(store.outbox(None).await.unwrap().len(), 1);
    // Rejected: dealt with. A later refusal of another field counts alone.
    let (all, _) = store.list_suggestions(None).await.unwrap();
    store
        .reject_suggestion(new_ulid().to_string(), all[0].id.clone(), ts(5_003), TODAY)
        .await
        .unwrap();
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (0, 0)
    );
    store
        .mutate(user_edit(
            item.id,
            ItemField::Priority,
            FieldValue::Priority(Priority::High),
        ))
        .await
        .unwrap();
    refuse(
        &store,
        item.id,
        ItemField::Priority,
        FieldValue::Priority(Priority::Medium),
        5_004,
    )
    .await;
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (0, 1)
    );
    let listed = store.outbox(None).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].field, ItemField::Priority);
}

#[tokio::test]
async fn a_deleted_items_outbox_does_not_count() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one"), issue(2, "two")], None))
        .await
        .unwrap();
    let one = by_key(&store, "PLAT-1").await;
    let two = by_key(&store, "PLAT-2").await;
    store.set_pushes(Some("work-jira"));
    // One refused, one in flight.
    store
        .mutate(user_edit(
            one.id,
            ItemField::Title,
            FieldValue::String("bad".into()),
        ))
        .await
        .unwrap();
    refuse(
        &store,
        one.id,
        ItemField::Title,
        FieldValue::String("one".into()),
        5_001,
    )
    .await;
    store
        .mutate(user_edit(
            two.id,
            ItemField::Title,
            FieldValue::String("flying".into()),
        ))
        .await
        .unwrap();
    send(&store, two.id).await;
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (1, 1)
    );
    for id in [one.id, two.id] {
        let mut del = user_edit(id, ItemField::Title, FieldValue::Cleared);
        del.kind = OpKind::Delete;
        del.mutations[0].op = MutationOp::Delete;
        store.mutate(del).await.unwrap();
    }
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (0, 0)
    );
    assert!(store.outbox(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_status_half_in_flight_counts_once_and_a_reopen_meanwhile_is_not_a_conflict() {
    let (_dir, store) = open();
    let mut done = issue(1, "one");
    done.status_category = StatusCategory::Done;
    done.resolution_kind = Some(todo_core::ResolutionKind::Done);
    store
        .apply_pull(page(vec![done.clone()], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    // Done to cancelled: only the kind queues, and goes in flight.
    store
        .mutate(status_edit(item.id, Status::Cancelled))
        .await
        .unwrap();
    let rows = send(&store, item.id).await;
    // Reopened while the cancel is on its way: the category queues.
    store
        .mutate(status_edit(item.id, Status::Next))
        .await
        .unwrap();
    assert_eq!(
        store.outbox_counts("work-jira".into()).await.unwrap(),
        (1, 0)
    );
    store
        .record_push(
            item.id,
            "PLAT-1".into(),
            rows,
            todo_store::outbox::PushResult::Sent,
            ts(5_001),
        )
        .await
        .unwrap();
    // Jira took the cancel: the reopen goes next, no conflict.
    let cancelled = RemoteIssue {
        resolution_kind: Some(todo_core::ResolutionKind::Cancelled),
        updated_at: ts(400),
        ..done
    };
    store.apply_pull(page(vec![cancelled], None)).await.unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert!(!got.derived.has_conflict);
    assert_eq!(got.status(), Status::Next);
    assert!(
        !got.derived.pending_fields.is_empty(),
        "the reopen still waits"
    );
    assert!(store.list_suggestions(None).await.unwrap().0.is_empty());
}

#[tokio::test]
async fn undo_of_an_apply_reopens_only_what_it_restored_and_reject_drops_its_redo() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("mine".into()),
        ))
        .await
        .unwrap();
    store
        .mutate(user_edit(
            item.id,
            ItemField::Priority,
            FieldValue::Priority(Priority::High),
        ))
        .await
        .unwrap();
    // Jira changes both: two conflicts.
    let mut theirs = titled(1, "theirs", 500);
    theirs.priority = Priority::Low;
    store.apply_pull(page(vec![theirs], None)).await.unwrap();
    let (all, _) = store.list_suggestions(None).await.unwrap();
    assert_eq!(all.len(), 2);
    let ids: Vec<String> = all.iter().map(|s| s.patches[0].id.clone()).collect();
    store
        .apply_suggestion_patches(apply_input(&[&ids[0], &ids[1]]))
        .await
        .unwrap();
    // A pull changes the priority under the apply (sync is never an undo
    // entry, so the apply stays on top): its undo restores the title and
    // skips the priority, changed since.
    let mut later = titled(1, "theirs", 600);
    later.priority = Priority::Lowest;
    store.apply_pull(page(vec![later], None)).await.unwrap();
    let out = store.undo(undo_input()).await.unwrap();
    assert_eq!(out.entry.map(|e| e.kind), Some(OpKind::ApplySuggestion));
    assert_eq!(out.skipped.len(), 1, "{:?}", out.skipped);
    // The title's Suggestion waits again; the priority's stays applied (the
    // pull's own conflict over the waiting priority is a new one).
    let (waiting, _) = store.list_suggestions(None).await.unwrap();
    let title = all
        .iter()
        .find(|s| s.patches[0].field == ItemField::Title)
        .unwrap();
    let priority = all
        .iter()
        .find(|s| s.patches[0].field == ItemField::Priority)
        .unwrap();
    assert!(waiting.iter().any(|s| s.id == title.id), "{waiting:?}");
    assert!(!waiting.iter().any(|s| s.id == priority.id), "{waiting:?}");
    // Rejected now: a redo of the apply would set it again, so it is gone.
    store
        .reject_suggestion(new_ulid().to_string(), title.id.clone(), ts(8_000), TODAY)
        .await
        .unwrap();
    assert!(store.undo_state().await.unwrap().redo.is_none());
    let (left, _) = store.list_suggestions(None).await.unwrap();
    assert!(left.iter().all(|s| s.id != title.id));
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.core.title, "theirs");
}

#[tokio::test]
async fn a_stale_refusal_stops_counting_and_undo_of_an_apply_counts_it_again() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    let refused = |s: &Store| {
        let s = s.clone();
        async move { s.outbox_counts("work-jira".into()).await.unwrap().1 }
    };
    // Refused, read back to Jira's value; then applied, and undone.
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("bad".into()),
        ))
        .await
        .unwrap();
    refuse(
        &store,
        item.id,
        ItemField::Title,
        FieldValue::String("one".into()),
        5_001,
    )
    .await;
    store
        .apply_pull(page(vec![titled(1, "one", 300)], None))
        .await
        .unwrap();
    let (all, _) = store.list_suggestions(None).await.unwrap();
    let patch = all[0].patches[0].id.clone();
    store
        .apply_suggestion_patches(apply_input(&[&patch]))
        .await
        .unwrap();
    assert_eq!(refused(&store).await, 0, "applied: dealt with");
    store.undo(undo_input()).await.unwrap();
    assert_eq!(
        refused(&store).await,
        1,
        "undone: it waits, and counts, again"
    );
    assert!(
        store
            .get_item(item.id, TODAY)
            .await
            .unwrap()
            .item
            .derived
            .has_push_failure
    );
    store.redo(undo_input()).await.unwrap();
    assert_eq!(refused(&store).await, 0, "redone: dealt with again");
    store.undo(undo_input()).await.unwrap();
    assert_eq!(refused(&store).await, 1);
    // Jira moves the title (a pull keeps the redo stack): a redo restores
    // nothing, so the Suggestion still waits, and its refusal still counts.
    store
        .apply_pull(page(vec![titled(1, "jira's", 400)], None))
        .await
        .unwrap();
    let _ = store.redo(undo_input()).await;
    assert_eq!(refused(&store).await, 1, "a redo that restored nothing");
    store
        .apply_pull(page(vec![titled(1, "one", 500)], None))
        .await
        .unwrap();
    // The field moves on (a person's edit): applying finds the patch stale,
    // and the refusal, with nothing left to apply or reject, stops counting.
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("other".into()),
        ))
        .await
        .unwrap();
    let out = store
        .apply_suggestion_patches(apply_input(&[&patch]))
        .await
        .unwrap();
    assert_eq!(out.skipped, std::slice::from_ref(&patch));
    assert_eq!(refused(&store).await, 0);
    assert!(
        !store
            .get_item(item.id, TODAY)
            .await
            .unwrap()
            .item
            .derived
            .has_push_failure
    );
}

#[tokio::test]
async fn a_local_due_date_is_the_persons_never_pushed_and_kept_over_pulls() {
    let (_dir, store) = open();
    store.set_local("work-jira", &[ItemField::DueDate]);
    // Jira has a due date: an import does not take it.
    let mut dated = issue(1, "one");
    dated.due_date = Some(date(2026, 1, 1));
    let mut theirs = issue(2, "two");
    theirs.is_mine = false;
    store
        .apply_pull(page(vec![dated.clone(), theirs], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    assert_eq!(item.core.due_date, None);
    let due = |d| user_edit(item.id, ItemField::DueDate, FieldValue::Date(d));
    // Pushes off (the kill switch): still the person's to set.
    store.mutate(due(date(2026, 11, 20))).await.unwrap();
    // Pushes on: taken, and nothing queued for Jira.
    store.set_pushes(Some("work-jira"));
    store.mutate(due(date(2026, 11, 21))).await.unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.core.due_date, Some(date(2026, 11, 21)));
    assert!(got.derived.pending_fields.is_empty());
    assert!(outbox(&store, item.id).await.is_empty());
    // A pull, Jira's due date changed or not, leaves it alone.
    let mut later = titled(1, "one", 300);
    later.due_date = Some(date(2026, 2, 2));
    store.apply_pull(page(vec![later], None)).await.unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.core.due_date, Some(date(2026, 11, 21)));
    assert!(!got.derived.has_conflict);
    // Undo restores the earlier one, still nothing queued.
    store.undo(undo_input()).await.unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.core.due_date, Some(date(2026, 11, 20)));
    assert!(outbox(&store, item.id).await.is_empty());
    // Someone else's issue: no question, Jira is not touched.
    let two = by_key(&store, "PLAT-2").await;
    store
        .mutate(user_edit(
            two.id,
            ItemField::DueDate,
            FieldValue::Date(date(2026, 12, 1)),
        ))
        .await
        .unwrap();
    // The title still pushes, and still asks for someone else's issue.
    store
        .mutate(user_edit(
            item.id,
            ItemField::Title,
            FieldValue::String("renamed".into()),
        ))
        .await
        .unwrap();
    assert_eq!(outbox(&store, item.id).await.len(), 1);
    let err = store
        .mutate(user_edit(
            two.id,
            ItemField::Title,
            FieldValue::String("x".into()),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::Mutation {
                error: MutationError::NotMine(ItemField::Title),
                ..
            }
        ),
        "{err:?}"
    );
    // Another instance's Items: Jira's, as before.
    store.set_local("other-jira", &[ItemField::DueDate]);
    let err = store.mutate(due(date(2026, 11, 22))).await;
    assert!(
        err.is_ok(),
        "pushes still on for work-jira: the due date pushes"
    );
    let dated = |rows: Vec<(u32, String, String, String)>| {
        rows.into_iter()
            .filter(|r| r.0 == ItemField::DueDate.number())
            .map(|r| r.1)
            .collect::<Vec<_>>()
    };
    assert_eq!(dated(outbox(&store, item.id).await), ["pending"]);
    // Kept local once more: the row queued meanwhile is not sent, the title is.
    store.set_local("work-jira", &[ItemField::DueDate]);
    let sent = send(&store, item.id).await;
    assert_eq!(
        sent.iter().map(|w| w.field).collect::<Vec<_>>(),
        [ItemField::Title]
    );
    assert_eq!(dated(outbox(&store, item.id).await), ["cancelled"]);
}

#[tokio::test]
async fn a_due_date_kept_local_cancels_what_it_queued_before() {
    let (_dir, store) = open();
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    let due = |d| user_edit(item.id, ItemField::DueDate, FieldValue::Date(d));
    store.mutate(due(date(2026, 11, 5))).await.unwrap();
    // Pushes off and the due date local, then edited again: the old row,
    // which no worker will reach, does not keep the old value.
    store.set_pushes(None);
    store.set_local("work-jira", &[ItemField::DueDate]);
    store.mutate(due(date(2026, 11, 20))).await.unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert!(got.derived.pending_fields.is_empty());
    assert_eq!(outbox(&store, item.id).await[0].1, "cancelled");
    // Pushed again later: nothing old comes back, the person's date stands.
    store.set_local("work-jira", &[]);
    store.set_pushes(Some("work-jira"));
    store
        .apply_pull(page(vec![titled(1, "one", 300)], None))
        .await
        .unwrap();
    assert!(
        store
            .due_pushes("work-jira".into(), ts(5_000), 50)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_local_due_date_left_empty_stays_empty_over_pulls() {
    let (_dir, store) = open();
    store.set_local("work-jira", &[ItemField::DueDate]);
    store
        .apply_pull(page(vec![issue(1, "one")], None))
        .await
        .unwrap();
    let mut dated = titled(1, "one", 300);
    dated.due_date = Some(date(2026, 2, 2));
    store.apply_pull(page(vec![dated], None)).await.unwrap();
    assert_eq!(by_key(&store, "PLAT-1").await.core.due_date, None);
}

#[tokio::test]
async fn the_markdown_migration_reads_linked_items_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("todo.db");
    let gone_id;
    {
        let store = Store::open(&path).unwrap();
        store
            .apply_pull(page(vec![issue(1, "one"), issue(2, "two")], None))
            .await
            .unwrap();
        let gone = by_key(&store, "PLAT-2").await;
        gone_id = gone.id;
        let mut del = user_edit(gone.id, ItemField::Title, FieldValue::Cleared);
        del.kind = OpKind::Delete;
        del.mutations[0].op = MutationOp::Delete;
        store.mutate(del).await.unwrap();
        let stale = store.tracked("work-jira".into()).await.unwrap();
        assert!(stale.iter().all(|t| !t.stale));
    }
    // As at version 8: the migrations since run again on the next open
    // (0010's and 0012's tables dropped, as they would not yet exist).
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", 8).unwrap();
    conn.execute_batch(&format!(
        "{UNDO_0013} DROP TABLE assistant_jobs; DROP TABLE person_identities; DROP TABLE people;"
    ))
    .unwrap();
    drop(conn);
    let store = Store::open(&path).unwrap();
    let tracked = store.tracked("work-jira".into()).await.unwrap();
    // The live one is read again by id; the deleted one is not tracked.
    assert_eq!(tracked.len(), 1);
    assert!(tracked[0].stale);
    // Undeleted, the deleted one is read again too: its description was
    // still wiki text (review M11).
    let mut back = user_edit(gone_id, ItemField::Title, FieldValue::Cleared);
    back.kind = OpKind::Undelete;
    back.mutations[0].op = MutationOp::Undelete;
    store.mutate(back).await.unwrap();
    let tracked = store.tracked("work-jira".into()).await.unwrap();
    assert_eq!(tracked.len(), 2);
    assert!(tracked.iter().all(|t| t.stale));
    // Until it is read again its description is wiki text: an edit of it
    // waits (it would have the wiki as its base); the title does not.
    store.set_pushes(Some("work-jira"));
    let one = by_key(&store, "PLAT-1").await;
    let err = store
        .mutate(user_edit(
            one.id,
            ItemField::Description,
            FieldValue::Markdown("x".into()),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::Mutation {
                error: MutationError::LinkedReadOnly(ItemField::Description),
                ..
            }
        ),
        "{err:?}"
    );
    store
        .mutate(user_edit(
            one.id,
            ItemField::Title,
            FieldValue::String("t".into()),
        ))
        .await
        .unwrap();
    // Read again: the description takes edits.
    store
        .apply_pull(page(vec![titled(1, "t", 900)], None))
        .await
        .unwrap();
    store
        .mutate(user_edit(
            one.id,
            ItemField::Description,
            FieldValue::Markdown("x".into()),
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_description_changed_in_jira_meanwhile_is_a_conflict_with_yours_kept() {
    let (_dir, store) = open();
    let mut first = issue(1, "one");
    first.description = "## Steps".into();
    store.apply_pull(page(vec![first], None)).await.unwrap();
    let item = by_key(&store, "PLAT-1").await;
    store.set_pushes(Some("work-jira"));
    let md = |s: &str| FieldValue::Markdown(s.into());
    store
        .mutate(user_edit(item.id, ItemField::Description, md("## Mine")))
        .await
        .unwrap();
    // Jira at the base: yours still waits, and shows.
    let mut same = titled(1, "one", 401);
    same.description = "## Steps".into();
    store.apply_pull(page(vec![same], None)).await.unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.core.description, "## Mine");
    assert_eq!(got.derived.pending_fields, [ItemField::Description]);
    // Jira elsewhere: Jira's stands, yours is kept as a Suggestion.
    let mut theirs = titled(1, "one", 500);
    theirs.description = "## Theirs".into();
    store.apply_pull(page(vec![theirs], None)).await.unwrap();
    let got = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(got.core.description, "## Theirs");
    assert!(got.derived.has_conflict);
    let (all, _) = store.list_suggestions(Some(item.id)).await.unwrap();
    let p = &all[0].patches[0];
    assert_eq!(
        (p.field, &p.expected_old, &p.new),
        (ItemField::Description, &md("## Theirs"), &md("## Mine"))
    );
}

#[tokio::test]
async fn the_assistant_migration_keeps_sync_suggestions_and_takes_claudes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("todo.db");
    let item_id;
    {
        let store = Store::open(&path).unwrap();
        let (id, _) = title_conflict(&store).await;
        item_id = id;
    }
    // As at version 9: 0010 rebuilds suggestions with what it holds.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", 9).unwrap();
    conn.execute_batch(&format!(
        "{UNDO_0013} DROP TABLE assistant_jobs; DROP TABLE person_identities; DROP TABLE people;"
    ))
    .unwrap();
    drop(conn);
    let store = Store::open(&path).unwrap();
    let (all, _) = store.list_suggestions(Some(item_id)).await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(
        all[0].kind,
        todo_core::suggestion::SuggestionKind::SyncConflict
    );
    // A refine job and its Suggestion.
    let job = store
        .queue_refine(vec![item_id], "m".into(), ts(9_000))
        .await
        .unwrap();
    // A second request for the same Item joins the waiting job.
    assert_eq!(
        store
            .queue_refine(vec![item_id], "m".into(), ts(9_001))
            .await
            .unwrap(),
        job
    );
    store.start_job(job.clone(), ts(9_002)).await.unwrap();
    let made = store
        .finish_job(
            job.clone(),
            todo_store::assistant::JobEnd {
                error: None,
                input_tokens: 10,
                output_tokens: 2,
                cached_tokens: 0,
                cost_usd: 0.0,
                duration_ms: 5,
            },
            vec![todo_store::assistant::Refined {
                item: item_id,
                rationale: "clearer".into(),
                patches: vec![(
                    ItemField::Priority,
                    FieldValue::Priority(Priority::None),
                    FieldValue::Priority(Priority::High),
                )],
                questions: Vec::new(),
                input_hash: None,
            }],
            ts(9_003),
            TODAY,
        )
        .await
        .unwrap();
    assert_eq!(made.len(), 1);
    assert_eq!(store.job_suggestions(job.clone()).await.unwrap(), made);
    let (all, _) = store.list_suggestions(Some(item_id)).await.unwrap();
    assert_eq!(all.len(), 2);
    assert!(
        all.iter()
            .any(|s| s.kind == todo_core::suggestion::SuggestionKind::Refine)
    );
    // Done, a new request queues a new job; one left running is failed at start.
    let next = store
        .queue_refine(vec![item_id], "m".into(), ts(9_004))
        .await
        .unwrap();
    assert_ne!(next, job);
    assert_eq!(store.abandon_jobs(ts(9_005)).await.unwrap(), 1);
    let jobs = store.jobs(10).await.unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].state, todo_store::assistant::JobState::Failed);
}

/// A local todo with `labels`, a due date and a description, under `parent`.
async fn local_todo(
    store: &Store,
    title: &str,
    parent: Option<todo_core::ItemId>,
) -> todo_core::Item {
    let mut draft = todo_core::CaptureDraft::from_title(title);
    draft.labels = vec!["zeta".into(), "alpha".into()];
    draft.due_date = Some(date(2026, 11, 20));
    let (item, _) = store
        .capture(todo_store::CaptureInput {
            request_id: new_ulid().to_string(),
            draft,
            created_via: todo_core::CreatedVia::Cli,
            parent_id: parent,
            spool_id: None,
            now: ts(500),
            today: TODAY,
            auto_refine: None,
        })
        .await
        .unwrap();
    let mut edit = user_edit(
        item.id,
        ItemField::Description,
        FieldValue::Markdown("*soon*".into()),
    );
    edit.now = ts(600);
    store.mutate(edit).await.unwrap();
    store.get_item(item.id, TODAY).await.unwrap().item
}

fn link_input(
    item: todo_core::ItemId,
    issue: RemoteIssue,
    sent: Option<&str>,
) -> todo_store::LinkInput {
    todo_store::LinkInput {
        item,
        instance_id: "work-jira".into(),
        issue,
        promote: sent.is_some(),
        sent_description: sent.map(str::to_owned),
        now: ts(1_000),
        today: TODAY,
    }
}

#[tokio::test]
async fn a_promote_keeps_local_fields_and_what_jira_took_as_sent() {
    let (_dir, store) = open();
    store.set_local("work-jira", &[ItemField::DueDate]);
    let parent = local_todo(&store, "the parent", None).await;
    let todo = local_todo(&store, "Ship it", Some(parent.id)).await;
    // Jira took it as sent: labels sorted, the description in its own form,
    // and no due date (a local field is never sent).
    let mut made = issue(5, "Ship it");
    made.labels = vec!["alpha".into(), "zeta".into()];
    made.description = "_soon_".into();
    let out = store
        .link(link_input(todo.id, made.clone(), Some("_soon_")))
        .await
        .unwrap();
    assert_eq!(out.suggestion, None, "nothing was lost");
    let item = out.item;
    assert_eq!(item.core.due_date, Some(date(2026, 11, 20)));
    assert_eq!(item.core.parent_id, Some(parent.id));
    assert!(!item.derived.has_conflict);
    // A pull of the issue, which has no parent, keeps the local one.
    let mut later = made.clone();
    later.updated_at = ts(300);
    store.apply_pull(page(vec![later], None)).await.unwrap();
    let pulled = store.get_item(todo.id, TODAY).await.unwrap().item;
    assert_eq!(pulled.core.parent_id, Some(parent.id));
    assert_eq!(pulled.core.due_date, Some(date(2026, 11, 20)));
    // Another Item cannot take the same issue.
    let other = local_todo(&store, "other", None).await;
    assert!(matches!(
        store.link(link_input(other.id, made, None)).await,
        Err(StoreError::AlreadyLinked(k)) if k == "PLAT-5"
    ));
}

#[tokio::test]
async fn an_attach_offers_back_what_jira_replaced_and_a_pull_keeps_the_marker() {
    let (_dir, store) = open();
    let todo = local_todo(&store, "look at it", None).await;
    let theirs = issue(7, "Fix the login test");
    let out = store
        .link(link_input(todo.id, theirs.clone(), None))
        .await
        .unwrap();
    let sid = out.suggestion.expect("a link_conflict");
    assert!(out.item.derived.has_conflict);
    let s = suggestions(&store, todo.id).await;
    assert_eq!(s.len(), 1, "{s:?}");
    let fields = &s[0].1;
    for f in [
        ItemField::Title,
        ItemField::Labels,
        ItemField::DueDate,
        ItemField::Description,
    ] {
        assert!(fields.contains(&f.number()), "{f:?} in {fields:?}");
    }
    // The pull after the link leaves the marker while the Suggestion waits.
    let mut later = theirs;
    later.updated_at = ts(300);
    store.apply_pull(page(vec![later], None)).await.unwrap();
    let pulled = store.get_item(todo.id, TODAY).await.unwrap().item;
    assert!(pulled.derived.has_conflict, "{sid}");
}

fn user(id: &str, name: &str, username: &str, email: &str) -> RemoteUser {
    RemoteUser {
        id: id.into(),
        display_name: name.into(),
        username: username.into(),
        email: email.into(),
    }
}

#[tokio::test]
async fn a_pull_makes_people_once_and_keeps_them_current() {
    let (_dir, store) = open();
    let mut rx = store.subscribe();
    let mut one = issue(1, "One");
    one.assignee = Some(user(
        "JIRAUSER1",
        "Dana Example",
        "dana",
        "dana@example.com",
    ));
    one.reporter = Some(user("JIRAUSER2", "Sam Example", "sam", ""));
    let mut two = issue(2, "Two");
    two.assignee = Some(user(
        "JIRAUSER1",
        "Dana Example",
        "dana",
        "dana@example.com",
    ));
    store
        .apply_pull(page(vec![one.clone(), two.clone()], None))
        .await
        .unwrap();
    let (people, _) = store.list_people().await.unwrap();
    assert_eq!(
        people
            .iter()
            .map(|p| (p.display_name.as_str(), p.emails.clone()))
            .collect::<Vec<_>>(),
        [
            ("Dana Example", vec!["dana@example.com".to_owned()]),
            ("Sam Example", vec![])
        ]
    );
    let dana = &people[0];
    assert_eq!(
        dana.identities,
        [todo_core::Identity {
            instance_id: "work-jira".into(),
            account_id: "JIRAUSER1".into()
        }]
    );
    let a = by_key(&store, "PLAT-1").await;
    let b = by_key(&store, "PLAT-2").await;
    assert_eq!(a.core.assignee, Some(todo_core::PersonRef::Person(dana.id)));
    assert_eq!(a.core.assignee, b.core.assignee);
    assert_eq!(
        a.core.reporter,
        Some(todo_core::PersonRef::Person(people[1].id))
    );
    // Each person a change of their own, before the Items naming them.
    let mut topics = Vec::new();
    while let Ok(c) = rx.try_recv() {
        topics.push(c.topic);
    }
    assert_eq!(
        topics,
        [
            todo_core::Topic::Person,
            todo_core::Topic::Person,
            todo_core::Topic::Item,
            todo_core::Topic::Item
        ]
    );
    // The same users again change no one; a new name or address does, and
    // an address the tracker stops sending is kept.
    store
        .apply_pull(page(vec![one.clone()], None))
        .await
        .unwrap();
    assert!(rx.try_recv().is_err(), "nothing changed");
    one.assignee = Some(user("JIRAUSER1", "Dana Q. Example", "dana", ""));
    one.updated_at = ts(300);
    store.apply_pull(page(vec![one], None)).await.unwrap();
    let renamed = store.get_person(dana.id).await.unwrap().unwrap();
    assert_eq!(renamed.display_name, "Dana Q. Example");
    assert_eq!(renamed.emails, ["dana@example.com"]);
    assert_eq!(rx.try_recv().unwrap().topic, todo_core::Topic::Person);
    // Still the same person: the Item's assignee did not change.
    assert_eq!(
        by_key(&store, "PLAT-1").await.core.assignee,
        Some(todo_core::PersonRef::Person(dana.id))
    );
}

#[tokio::test]
async fn capture_links_waiting_on_to_the_one_person_it_names() {
    let (_dir, store) = open();
    let mut one = issue(1, "One");
    one.assignee = Some(user(
        "JIRAUSER1",
        "Dana Example",
        "dana",
        "dana@example.com",
    ));
    one.reporter = Some(user("JIRAUSER2", "Alex One", "aone", ""));
    let mut two = issue(2, "Two");
    two.assignee = Some(user("JIRAUSER3", "Alex Two", "atwo", ""));
    store.apply_pull(page(vec![one, two], None)).await.unwrap();
    let (people, _) = store.list_people().await.unwrap();
    let dana = people.iter().find(|p| p.username == "dana").unwrap().id;
    let capture = |text: &str| todo_store::CaptureInput {
        request_id: new_ulid().to_string(),
        draft: todo_core::parse_capture(text, TODAY),
        created_via: todo_core::CreatedVia::Cli,
        parent_id: None,
        spool_id: None,
        now: ts(2_000),
        today: TODAY,
        auto_refine: None,
    };
    let (item, _) = store.capture(capture("ping ~dana")).await.unwrap();
    assert_eq!(
        item.overlay.waiting.unwrap().on,
        todo_core::PersonRef::Person(dana)
    );
    let (item, _) = store.capture(capture("ping ~alex")).await.unwrap();
    assert_eq!(
        item.overlay.waiting.unwrap().on,
        todo_core::PersonRef::FreeText("alex".into())
    );
    let (item, _) = store
        .capture(capture("ping ~\"the vendor\""))
        .await
        .unwrap();
    assert_eq!(
        item.overlay.waiting.unwrap().on,
        todo_core::PersonRef::FreeText("the vendor".into())
    );
    // M15 follow-up: a meeting waits on several, each linked on its own,
    // stored and read back, and exported and imported with them.
    let (item, _) = store
        .capture(capture("meet ~alex ~dana ~\"the vendor\""))
        .await
        .unwrap();
    let w = item.overlay.waiting.clone().unwrap();
    assert_eq!(w.on, todo_core::PersonRef::FreeText("alex".into()));
    assert_eq!(
        w.others,
        [
            todo_core::PersonRef::Person(dana),
            todo_core::PersonRef::FreeText("the vendor".into())
        ]
    );
    let read = store.get_item(item.id, TODAY).await.unwrap().item;
    assert_eq!(read.overlay.waiting, Some(w.clone()));
    let export = store.export(true).await.unwrap();
    let (_b, target) = open();
    target.import(export.revision, export.rows).await.unwrap();
    assert_eq!(
        target
            .get_item(item.id, TODAY)
            .await
            .unwrap()
            .item
            .overlay
            .waiting,
        Some(w)
    );
}

#[tokio::test]
async fn people_export_and_import_before_the_items_naming_them() {
    let (_a, source) = open();
    let mut one = issue(1, "One");
    one.assignee = Some(user(
        "JIRAUSER1",
        "Dana Example",
        "dana",
        "dana@example.com",
    ));
    source.apply_pull(page(vec![one], None)).await.unwrap();
    let export = source.export(true).await.unwrap();
    assert!(matches!(
        export.rows.first(),
        Some(todo_store::ExportRow::Person(p)) if p.display_name == "Dana Example"
    ));
    let (_b, target) = open();
    target.import(export.revision, export.rows).await.unwrap();
    let (people, _) = target.list_people().await.unwrap();
    let (before, _) = source.list_people().await.unwrap();
    assert_eq!(people, before);
    assert_eq!(
        by_key(&target, "PLAT-1").await.core.assignee,
        Some(todo_core::PersonRef::Person(people[0].id))
    );
}

/// Migration 0012 (People): linked Items are read again, so the assignee a
/// version 11 database holds as a name becomes a Person on the next pass.
#[tokio::test]
async fn migration_12_reads_linked_items_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("todo.db");
    {
        let store = Store::open(&path).unwrap();
        store
            .apply_pull(page(vec![issue(1, "One")], None))
            .await
            .unwrap();
    }
    {
        // Back to version 11: no people tables, the assignee as text.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "{UNDO_0013} DROP TABLE person_identities; DROP TABLE people;
             UPDATE items SET assignee_person_id = NULL, assignee_text = 'Dana Example',
                              remote_last_pulled_version = 200000000000;
             PRAGMA user_version = 11;"
        ))
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    let tracked = store.tracked("work-jira".into()).await.unwrap();
    assert_eq!(tracked.len(), 1);
    let before = store.get_item(tracked[0].id, TODAY).await.unwrap().item;
    assert_eq!(
        before.core.assignee,
        Some(todo_core::PersonRef::FreeText("Dana Example".into()))
    );
    assert_eq!(before.remote_link.unwrap().last_pulled_version, None);
    store
        .apply_pull(page(vec![issue(1, "One")], None))
        .await
        .unwrap();
    let (people, _) = store.list_people().await.unwrap();
    assert_eq!(people.len(), 1);
    assert_eq!(
        by_key(&store, "PLAT-1").await.core.assignee,
        Some(todo_core::PersonRef::Person(people[0].id))
    );
}
