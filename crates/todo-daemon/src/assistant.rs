//! The assistant's job runner (design 6.3, ADR-0010, ADR-0012): refines a
//! person asks for, and those a capture queues (auto refine), one at a time,
//! through the person's own Claude Code CLI (or, in tests, a stand-in). The
//! jobs are rows in the store: the runner takes the next one that may run (a
//! person's first), and sleeps until one may, or it is woken. A job reads
//! the Items, builds the context, asks Claude, keeps what is valid, and
//! leaves a `refine` Suggestion per Item, which replaces any older one.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp, Zoned};
use sha2::{Digest as _, Sha256};
use todo_assistant::{Answer, ClaudeCode, Provider, ProviderError, Task, refine};
use todo_core::{CreatedVia, ItemField, ItemId, PersonId, PersonRef};
use todo_store::Store;
use todo_store::assistant::{AutoRefine, Job, JobEnd, JobState, Next, Refined, Trigger};
use tokio::sync::Notify;

use crate::config::{Assistant, ConfigHandle};
use crate::shutdown::ShutdownSignal;

/// Runs a task: the configured CLI, or a stand-in for tests.
pub type Run = Arc<
    dyn Fn(Assistant, Task) -> Pin<Box<dyn Future<Output = Result<Answer, ProviderError>> + Send>>
        + Send
        + Sync,
>;

/// The person's Claude Code CLI, as `[assistant]` names it.
pub fn claude_code() -> Run {
    Arc::new(|a: Assistant, task: Task| {
        Box::pin(async move {
            let cc = ClaudeCode {
                bin: a.claude_bin,
                model: a.model,
                timeout: a.timeout,
            };
            cc.run(task).await
        })
    })
}

/// How long a capture's refine waits after each failed try before the next
/// (ADR-0012); after the last it fails.
pub const RETRY: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(5 * 60),
    Duration::from_secs(30 * 60),
];

/// Wakes the runner: a job was queued, or the config changed. Cheap to
/// clone; wakes coalesce.
#[derive(Clone, Default)]
pub(crate) struct Queue(Arc<Notify>);

impl Queue {
    pub(crate) fn wake(&self) {
        self.0.notify_one();
    }
}

/// The auto refine a capture made through `via` queues, as `[assistant]`
/// has it at `now`: only with `auto_refine = "auto"`, and only for what a
/// person typed (not MCP, which Claude Code writes, nor what the daemon
/// makes).
pub(crate) fn auto_refine(
    config: &ConfigHandle,
    via: CreatedVia,
    now: Timestamp,
) -> Option<AutoRefine> {
    let config = config.current();
    let a = config.assistant.as_ref().filter(|a| a.auto_refine)?;
    if !matches!(via, CreatedVia::Tui | CreatedVia::Cli | CreatedVia::Mobile) {
        return None;
    }
    let wait = SignedDuration::try_from(a.auto_refine_after).unwrap_or(SignedDuration::ZERO);
    Some(AutoRefine {
        after: now.saturating_add(wait).unwrap_or(now),
        model: a.model.clone(),
    })
}

/// Candidates shown for duplicate detection (design 6.3).
const CANDIDATES: usize = 20;

/// The longest the runner sleeps without a wake: a clock that jumps is
/// noticed at the latest then.
const LONGEST_SLEEP: Duration = Duration::from_secs(300);

/// The runner: each job in turn, while the daemon runs. Restarted after a
/// panic, it takes up the queue where it was (the daemon dealt with what an
/// earlier daemon left before it served any call).
pub(crate) async fn run(
    store: Store,
    config: ConfigHandle,
    run: Run,
    queue: Queue,
    retry: [Duration; 3],
    mut stop: ShutdownSignal,
) {
    let mut changes = config.subscribe();
    // A job this daemon ran that a panic left running: a person's ends as
    // failed, a capture's runs again, as a failed try (so one that panics
    // every time ends after its retries).
    if let Ok(left) = store.running_jobs().await {
        for j in &left {
            match j.trigger {
                Trigger::Auto if j.attempts < todo_store::assistant::MAX_ATTEMPTS => {
                    let _ = store
                        .retry_job(
                            j.id.clone(),
                            "the assistant stopped while it ran".into(),
                            no_usage(),
                            Timestamp::now(),
                            Timestamp::now(),
                        )
                        .await;
                }
                _ => {
                    let end = JobEnd {
                        error: Some("the assistant stopped while it ran; ask again".into()),
                        ..no_usage()
                    };
                    let _ = store
                        .finish_job(j.id.clone(), end, Vec::new(), Timestamp::now(), today())
                        .await;
                }
            }
        }
    }
    drop_auto_if_off(&store, &config).await;
    loop {
        let next = match store.next_job(Timestamp::now()).await {
            Ok(next) => next,
            Err(e) => {
                tracing::warn!(error = %e, "reading the assistant's jobs failed");
                Next::At(Timestamp::now() + SignedDuration::from_secs(5))
            }
        };
        let sleep = match next {
            Next::Run(id) => {
                let Err(e) = one(&store, &config, &run, &retry, &id).await else {
                    continue;
                };
                tracing::warn!(job = %id, error = %e, "an assistant job failed to record");
                // Not taken again: a row that cannot be read or written
                // would otherwise be the next job forever. If even that
                // fails, the store is in trouble: wait before the next.
                let why = format!("the job could not be recorded: {e}");
                if store.fail_job(id, why, Timestamp::now()).await.is_ok() {
                    continue;
                }
                Duration::from_secs(5)
            }
            Next::At(at) => Timestamp::now()
                .duration_until(at)
                .unsigned_abs()
                .min(LONGEST_SLEEP),
            Next::Idle => LONGEST_SLEEP,
        };
        tokio::select! {
            () = tokio::time::sleep(sleep) => {}
            () = queue.0.notified() => {}
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
                drop_auto_if_off(&store, &config).await;
            }
            () = stop.wait() => return,
        }
    }
}

/// With auto refine off, the capture refines that wait fail: they would
/// otherwise run once it is on again, long after.
async fn drop_auto_if_off(store: &Store, config: &ConfigHandle) {
    let on = config
        .current()
        .assistant
        .as_ref()
        .is_some_and(|a| a.auto_refine);
    if !on
        && let Err(e) = store
            .drop_auto_jobs("auto refine was turned off".into(), Timestamp::now())
            .await
    {
        tracing::warn!(error = %e, "failing the waiting auto refines failed");
    }
}

fn no_usage() -> JobEnd {
    JobEnd {
        error: None,
        input_tokens: 0,
        output_tokens: 0,
        cached_tokens: 0,
        cost_usd: 0.0,
        duration_ms: 0,
    }
}

fn today() -> jiff::civil::Date {
    Zoned::now().date()
}

/// One job, start to finish. Whatever happens once it starts, it ends:
/// done, failed with why, or (a capture's, after a failure that may pass)
/// queued for its next try; never left running.
async fn one(
    store: &Store,
    config: &ConfigHandle,
    run: &Run,
    retry: &[Duration; 3],
    id: &str,
) -> todo_store::Result<()> {
    let Some(job) = store.job(id.to_owned()).await? else {
        return Ok(());
    };
    if job.state != JobState::Queued {
        return Ok(());
    }
    store.start_job(id.to_owned(), Timestamp::now()).await?;
    let mut end = no_usage();
    let mut refined = Vec::new();
    match items(store, config, run, &job, &mut end, &mut refined).await {
        Ok(()) => {}
        Err(Failed { why, again }) => {
            let wait = retry.get(job.attempts as usize);
            if trigger_now(store, &job).await == Trigger::Auto
                && again
                && let Some(&wait) = wait
            {
                let now = Timestamp::now();
                let at = now + SignedDuration::try_from(wait).unwrap_or(SignedDuration::ZERO);
                return store.retry_job(id.to_owned(), why, end, at, now).await;
            }
            end.error = Some(why);
        }
    }
    store
        .finish_job(id.to_owned(), end, refined, Timestamp::now(), today())
        .await?;
    Ok(())
}

/// Why a job's run failed, and whether a later try may do better (a
/// timeout, an outage) or not (no CLI, not logged in).
struct Failed {
    why: String,
    again: bool,
}

impl From<String> for Failed {
    fn from(why: String) -> Self {
        Failed { why, again: false }
    }
}

/// The job's Items, one Claude request each (an answer for one is never
/// applied to another), until one fails. The config is read before each, so
/// a reload that turns the assistant off, or private notes out, holds from
/// the next Item on. A capture's refine leaves an Item that is gone or
/// closed by then, and does not ask again what it asked before
/// (skip-if-unchanged, design 6.3).
async fn items(
    store: &Store,
    config: &ConfigHandle,
    run: &Run,
    job: &Job,
    end: &mut JobEnd,
    refined: &mut Vec<Refined>,
) -> Result<(), Failed> {
    let today = today();
    let answers: Vec<(String, String)> = job
        .answers
        .iter()
        .map(|a| (a.question.clone(), a.answer.clone()))
        .collect();
    // The tracker's directory, asked only for a name no Person has.
    let mut directory =
        crate::directory::Directory::new(store, config.current().instances.first().cloned());
    for item_id in &job.item_ids {
        let Some(assistant) = config.current().assistant.clone() else {
            return Err(String::from("the assistant was turned off ([assistant] provider)").into());
        };
        // A person who asked for it meanwhile made it theirs.
        let auto = trigger_now(store, job).await == Trigger::Auto;
        if auto && !assistant.auto_refine {
            return Err(String::from("auto refine was turned off").into());
        }
        let item = match store.get_item(*item_id, today).await {
            Ok(got) if !got.item.is_deleted() => got.item,
            Ok(_) | Err(todo_store::StoreError::NotFound(_)) => continue,
            Err(e) => return Err(format!("reading the item failed: {e}").into()),
        };
        if auto && item.status().is_closed() {
            continue;
        }
        let found = store
            .refine_context(item.clone(), CANDIDATES)
            .await
            .map_err(|e| format!("reading the context failed: {e}"))?;
        let (known, _) = store
            .list_people()
            .await
            .map_err(|e| format!("reading the people failed: {e}"))?;
        let names: HashMap<PersonId, String> = known
            .iter()
            .map(|p| (p.id, p.display_name.clone()))
            .collect();
        let ctx = refine::Context {
            today: Some(today),
            labels_in_use: found.labels.clone(),
            style_notes: assistant.style_notes.clone(),
            candidates: found.candidates,
            include_private_notes: assistant.include_private_notes,
            answers: answers.clone(),
            names: names.clone(),
        };
        let task = refine::task(&item, &ctx);
        let hash = input_hash(&assistant.model, &task);
        if auto
            && store
                .asked(*item_id, hash.clone())
                .await
                .map_err(|e| format!("reading what was asked failed: {e}"))?
        {
            continue;
        }
        let answer = run(assistant.clone(), task).await.map_err(|e| Failed {
            again: !matches!(
                e,
                ProviderError::NotInstalled(_) | ProviderError::NotLoggedIn
            ),
            why: e.to_string(),
        })?;
        let u = answer.usage;
        end.input_tokens += u.input_tokens;
        end.output_tokens += u.output_tokens;
        end.cached_tokens += u.cached_tokens;
        end.cost_usd += u.cost_usd;
        end.duration_ms += u.duration_ms;
        let people = resolve(
            &refine::proposed_people(&answer.json),
            &known,
            &item,
            names,
            &mut directory,
            !answers.is_empty(),
        )
        .await;
        let p = refine::proposal(
            &item,
            &answer.json,
            today,
            &found.labels,
            !answers.is_empty(),
            &people,
            |f| editable(store, &item, f),
        );
        refined.push(Refined {
            item: *item_id,
            rationale: p.rationale,
            patches: p.patches,
            questions: p.questions,
            input_hash: Some(hash),
        });
    }
    Ok(())
}

/// Who the names Claude proposed are (M15 follow-up): exactly one known
/// Person; else, in the tracker's directory, exactly one user (now a
/// Person); else the name as text. A name the directory finds several users
/// for asks which, on a first refine ("Which Jon: Jon Smith or Jonathan
/// Ray?"); a follow-up keeps it as text, as one round asks nothing more.
async fn resolve(
    proposed: &[String],
    known: &[todo_core::Person],
    item: &todo_core::Item,
    mut names: HashMap<PersonId, String>,
    directory: &mut crate::directory::Directory<'_>,
    answered: bool,
) -> refine::People {
    use crate::directory::Who;
    let mut out = refine::People::default();
    // The People the Item waits on already: a name one of them answers to
    // (by the tiers ~name uses, so "Dana" is Dana Example) is them, before
    // anyone else of that name.
    let own: Vec<todo_core::Person> = known
        .iter()
        .filter(|p| {
            item.overlay
                .waiting
                .as_ref()
                .is_some_and(|w| w.names(&PersonRef::Person(p.id)))
        })
        .cloned()
        .collect();
    for name in proposed {
        if let Some(id) = crate::directory::known(name, &own) {
            out.refs.insert(name.clone(), PersonRef::Person(id));
            continue;
        }
        if let Some(id) = crate::directory::known(name, known) {
            out.refs.insert(name.clone(), PersonRef::Person(id));
            continue;
        }
        // Several known People: text, as ~name would keep it.
        if todo_core::person::count_matches(name, known) > 1 {
            continue;
        }
        match directory.who(name).await {
            Who::One(person) => {
                names.insert(person.id, person.display_name.clone());
                out.refs.insert(name.clone(), PersonRef::Person(person.id));
            }
            Who::Several(users) if !answered => {
                let shown: Vec<&str> = users
                    .iter()
                    .take(3)
                    .map(|u| u.display_name.as_str())
                    .collect();
                let more = if users.len() > 3 {
                    " or someone else"
                } else {
                    ""
                };
                let list = match shown.as_slice() {
                    [one] => (*one).to_owned(),
                    [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
                    [] => continue,
                };
                out.questions.push(format!("Which {name}: {list}{more}?"));
            }
            Who::Several(_) | Who::Unknown => {}
        }
    }
    out.names = names;
    out
}

/// Who the job is for now: a person's refine may have taken a capture's
/// over since it started.
async fn trigger_now(store: &Store, job: &Job) -> Trigger {
    match store.job(job.id.clone()).await {
        Ok(Some(now)) => now.trigger,
        _ => job.trigger,
    }
}

/// What Claude is asked, as a hash: the model, the prompt's version and the
/// whole task. The same hash is the same question.
fn input_hash(model: &str, task: &Task) -> String {
    let mut h = Sha256::new();
    for part in [
        model,
        refine::PROMPT_VERSION,
        &task.system,
        &task.prompt,
        &task.schema.to_string(),
    ] {
        h.update(part.as_bytes());
        h.update([0]);
    }
    hex::encode(h.finalize())
}

/// Whether applying a patch of `field` on `item` would be taken, as the
/// edit guard has it (ADR-0007, ADR-0009): an unlinked Item takes any of
/// them, a linked one its Overlay (waiting) and the fields it keeps local;
/// of the rest, only what pushes, on a whole link while its instance pushes,
/// on the person's own issue (someone else's would ask, and Claude is not
/// the person), and a description only once it has been read as Markdown.
/// A refused one is not proposed.
fn editable(store: &Store, item: &todo_core::Item, field: ItemField) -> bool {
    let Some(link) = &item.remote_link else {
        return true;
    };
    if field == ItemField::Waiting || store.keeps_local(item, field) {
        return true;
    }
    let read = field != ItemField::Description || link.last_pulled_version.is_some();
    link.link_state == todo_core::LinkState::Ok
        && store.pushes_now(&link.instance_id)
        && item.derived.is_mine
        && todo_core::mutation::pushed(field)
        && read
}

/// Turns ids into Item ids, for Refine.
pub(crate) fn item_ids(ids: &[String]) -> Option<Vec<ItemId>> {
    ids.iter().map(|i| i.parse::<ItemId>().ok()).collect()
}
