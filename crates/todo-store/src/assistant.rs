//! What the assistant leaves in the store (design 6.3, ADR-0010, ADR-0012):
//! the jobs it runs and what they cost, and the Suggestions it makes. A
//! refine is never an op: the person applies it, or not, in the Suggestions
//! pane. Jobs are rows the runner polls: a person's run first, a capture's
//! after its wait (auto refine), each tried again after a failure while
//! `not_before` says.

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};
use todo_core::{FieldValue, ItemField, ItemId, new_ulid};

use crate::codec::{self, ts_from_sql, ts_to_sql};
use crate::{Result, WriteTx};

/// A job's place: queued, then running, then done or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Done,
    Failed,
}

impl JobState {
    fn as_sql(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Failed => "failed",
        }
    }

    fn from_sql(s: &str) -> Self {
        match s {
            "queued" => JobState::Queued,
            "running" => JobState::Running,
            "done" => JobState::Done,
            _ => JobState::Failed,
        }
    }
}

/// Tries an auto refine gets after its first: then it fails (ADR-0012).
pub const MAX_ATTEMPTS: u32 = 3;

/// Who asked for a job: a person (Refine, Answer), or a capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    User,
    Auto,
}

impl Trigger {
    fn as_sql(self) -> &'static str {
        match self {
            Trigger::User => "user",
            Trigger::Auto => "auto",
        }
    }

    fn from_sql(s: &str) -> Self {
        match s {
            "auto" => Trigger::Auto,
            _ => Trigger::User,
        }
    }
}

/// A question Claude asked and the person's answer, for a follow-up.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Answered {
    pub question: String,
    pub answer: String,
}

/// One request to Claude, as `todo assistant usage` lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: String,
    pub item_ids: Vec<ItemId>,
    pub state: JobState,
    pub trigger: Trigger,
    /// Tries that failed and wait to be tried again.
    pub attempts: u32,
    /// A queued job runs from then on; `None` at once.
    pub not_before: Option<Timestamp>,
    /// A follow-up: the questions answered, else empty.
    pub answers: Vec<Answered>,
    pub error: Option<String>,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cost_usd: f64,
    pub duration_ms: u64,
    pub created_at: Timestamp,
}

/// How a job ended, to record.
#[derive(Debug, Clone, PartialEq)]
pub struct JobEnd {
    pub error: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cost_usd: f64,
    pub duration_ms: u64,
}

/// A refine for one Item: the rationale, the fields it would change, each
/// as `(field, the value Claude saw, the value proposed)`, and what Claude
/// asks. `input_hash` is what it was asked, for skip-if-unchanged; `None`
/// when Claude was not asked (an Item gone by then).
#[derive(Debug, Clone, PartialEq)]
pub struct Refined {
    pub item: ItemId,
    pub rationale: String,
    pub patches: Vec<(ItemField, FieldValue, FieldValue)>,
    pub questions: Vec<String>,
    pub input_hash: Option<String>,
}

/// A capture's refine (ADR-0012): queued with the capture, to run from
/// `after`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoRefine {
    pub after: Timestamp,
    pub model: String,
}

/// A new job, queued; its id.
pub(crate) struct NewJob<'a> {
    pub items: &'a [ItemId],
    pub model: &'a str,
    pub trigger: Trigger,
    pub not_before: Option<Timestamp>,
    /// A follow-up: the Suggestion answered, and the answers.
    pub answers: Option<(&'a str, &'a [Answered])>,
}

pub(crate) fn queue_tx(conn: &Connection, job: NewJob<'_>, at: Timestamp) -> Result<String> {
    let id = new_ulid().to_string();
    let ids: Vec<String> = job.items.iter().map(ToString::to_string).collect();
    let now = ts_to_sql(at)?;
    let (answers_for, answers) = match job.answers {
        Some((s, a)) => (
            Some(s),
            Some(serde_json::to_string(a).map_err(codec::corrupt)?),
        ),
        None => (None, None),
    };
    conn.prepare_cached(
        "INSERT INTO assistant_jobs (id, kind, item_ids, state, model, trigger, not_before,
                                     answers_for, answers, created_at, updated_at)
         VALUES (?1, 'refine', ?2, 'queued', ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
    )?
    .execute(params![
        id,
        serde_json::to_string(&ids).map_err(codec::corrupt)?,
        job.model,
        job.trigger.as_sql(),
        job.not_before.map(ts_to_sql).transpose()?,
        answers_for,
        answers,
        now
    ])?;
    Ok(id)
}

/// The next job to run at `now` (a person's first, then the oldest), or,
/// when none may run yet, when the first waiting one may.
pub(crate) fn next_tx(conn: &Connection, now: Timestamp) -> Result<Next> {
    let at = ts_to_sql(now)?;
    let ready: Option<String> = conn
        .prepare_cached(
            "SELECT id FROM assistant_jobs
             WHERE state = 'queued' AND (not_before IS NULL OR not_before <= ?1)
             ORDER BY trigger = 'auto', created_at, id LIMIT 1",
        )?
        .query_row([at], |r| r.get(0))
        .optional()?;
    if let Some(id) = ready {
        return Ok(Next::Run(id));
    }
    let first: Option<i64> = conn
        .prepare_cached(
            "SELECT MIN(not_before) FROM assistant_jobs WHERE state = 'queued' AND not_before IS NOT NULL",
        )?
        .query_row([], |r| r.get(0))?;
    Ok(match first {
        Some(t) => Next::At(ts_from_sql(t)?),
        None => Next::Idle,
    })
}

/// What the runner does next.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    /// Run the job with this id.
    Run(String),
    /// Nothing may run before this time.
    At(Timestamp),
    /// Nothing waits.
    Idle,
}

/// The job `id` failed a try and is tried again from `at`; `error` says
/// why the last try failed. The usage of the failed try is kept.
pub(crate) fn retry_tx(
    conn: &Connection,
    id: &str,
    error: &str,
    usage: &JobEnd,
    at: Timestamp,
    now: Timestamp,
) -> Result<()> {
    conn.prepare_cached(
        "UPDATE assistant_jobs SET state = 'queued', attempts = attempts + 1, error = ?2,
                not_before = ?3, input_tokens = input_tokens + ?4,
                output_tokens = output_tokens + ?5, cached_tokens = cached_tokens + ?6,
                cost_usd = cost_usd + ?7, duration_ms = duration_ms + ?8, updated_at = ?9
         WHERE id = ?1",
    )?
    .execute(params![
        id,
        error,
        ts_to_sql(at)?,
        usage.input_tokens as i64,
        usage.output_tokens as i64,
        usage.cached_tokens as i64,
        usage.cost_usd,
        usage.duration_ms as i64,
        ts_to_sql(now)?
    ])?;
    Ok(())
}

/// Whether Claude was asked exactly `hash` for `item` before, by a job that
/// finished: an auto refine then has nothing new to ask.
pub(crate) fn asked_tx(conn: &Connection, item: ItemId, hash: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM assistant_calls c JOIN assistant_jobs j ON j.id = c.job_id
                            WHERE c.item_id = ?1 AND c.input_hash = ?2 AND j.state = 'done')",
        )?
        .query_row(params![item.to_string(), hash], |r| r.get(0))?)
}

/// The job `id` is running.
pub(crate) fn start_tx(conn: &Connection, id: &str, at: Timestamp) -> Result<()> {
    conn.prepare_cached(
        "UPDATE assistant_jobs SET state = 'running', updated_at = ?2 WHERE id = ?1",
    )?
    .execute(params![id, ts_to_sql(at)?])?;
    Ok(())
}

/// The job `id` ended, done or failed, with what it cost; and the refines it
/// made, each a pending `refine` Suggestion (design 3.11) streamed as one.
/// Returns the Suggestions' ids.
pub(crate) fn finish_tx(
    tx: &mut WriteTx<'_>,
    id: &str,
    end: JobEnd,
    refined: Vec<Refined>,
    at: Timestamp,
    today: jiff::civil::Date,
) -> Result<Vec<String>> {
    let now = ts_to_sql(at)?;
    let state = if end.error.is_some() {
        JobState::Failed
    } else {
        JobState::Done
    };
    tx.conn()
        .prepare_cached(
            "UPDATE assistant_jobs SET state = ?2, error = ?3, input_tokens = input_tokens + ?4,
                    output_tokens = output_tokens + ?5, cached_tokens = cached_tokens + ?6,
                    cost_usd = cost_usd + ?7, duration_ms = duration_ms + ?8, updated_at = ?9
             WHERE id = ?1",
        )?
        .execute(params![
            id,
            state.as_sql(),
            end.error,
            end.input_tokens as i64,
            end.output_tokens as i64,
            end.cached_tokens as i64,
            end.cost_usd,
            end.duration_ms as i64,
            now
        ])?;
    for r in &refined {
        if let Some(hash) = &r.input_hash {
            tx.conn()
                .prepare_cached(
                    "INSERT OR REPLACE INTO assistant_calls (job_id, item_id, input_hash, at)
                     VALUES (?1, ?2, ?3, ?4)",
                )?
                .execute(params![id, r.item.to_string(), hash, now])?;
        }
    }
    // A follow-up has answered its Suggestion's questions, whatever it
    // found: that one is done with, even when nothing replaces it.
    let answered: Option<(String, String)> = tx
        .conn()
        .prepare_cached(
            "SELECT j.answers_for, s.item_id FROM assistant_jobs j
             JOIN suggestions s ON s.id = j.answers_for
             WHERE j.id = ?1 AND s.state IN ('pending', 'partially_applied')",
        )?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    if end.error.is_none()
        && let Some((sid, item)) = answered
    {
        expire(tx, &sid, now)?;
        crate::suggestion::mark(tx, codec::item_id_from_str(&item)?, today)?;
    }
    let mut made = Vec::new();
    for r in refined
        .into_iter()
        .filter(|r| !r.patches.is_empty() || !r.questions.is_empty())
    {
        // The newer refine replaces what an older one left waiting: as a
        // reject lets it go, so neither a redo of its undone apply nor an
        // undo of its done one brings it back.
        for old in waiting_of(tx.conn(), r.item)? {
            expire(tx, &old, now)?;
        }
        let sid = new_ulid().to_string();
        let questions = (!r.questions.is_empty())
            .then(|| serde_json::to_string(&r.questions))
            .transpose()
            .map_err(codec::corrupt)?;
        tx.conn()
            .prepare_cached(
                "INSERT INTO suggestions (id, item_id, kind, source, rationale, state, questions,
                                          created_at, updated_at)
                 VALUES (?1, ?2, 'refine', 'claude', ?3, 'pending', ?4, ?5, ?5)",
            )?
            .execute(params![
                sid,
                r.item.to_string(),
                r.rationale,
                questions,
                now
            ])?;
        for (ord, (field, old, new)) in r.patches.iter().enumerate() {
            tx.conn()
                .prepare_cached(
                    "INSERT INTO suggestion_patches (id, suggestion_id, ord, field, expected_old_json, new_json, state)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending')",
                )?
                .execute(params![
                    new_ulid().to_string(),
                    sid,
                    ord as i64,
                    field.number(),
                    codec::value_to_sql(old)?,
                    codec::value_to_sql(new)?
                ])?;
        }
        crate::outbox::record_suggestion(tx, &sid)?;
        crate::suggestion::mark(tx, r.item, today)?;
        made.push(sid);
    }
    tx.conn()
        .prepare_cached("UPDATE assistant_jobs SET suggestion_ids = ?2 WHERE id = ?1")?
        .execute(params![
            id,
            serde_json::to_string(&made).map_err(codec::corrupt)?
        ])?;
    Ok(made)
}

/// The Suggestion `id` expired: replaced, or its questions answered. Let go
/// as a reject would be (ADR-0012), and streamed.
fn expire(tx: &mut WriteTx<'_>, id: &str, now: i64) -> Result<()> {
    crate::suggestion::let_go(tx.conn(), id)?;
    tx.conn()
        .prepare_cached("UPDATE suggestions SET state = 'expired', updated_at = ?2 WHERE id = ?1")?
        .execute(params![id, now])?;
    crate::outbox::record_suggestion(tx, id)?;
    Ok(())
}

/// Claude's Suggestions that wait on `item`.
fn waiting_of(conn: &Connection, item: ItemId) -> Result<Vec<String>> {
    let rows = conn
        .prepare_cached(
            "SELECT id FROM suggestions WHERE item_id = ?1 AND source = 'claude'
             AND state IN ('pending', 'partially_applied')",
        )?
        .query_map([item.to_string()], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(rows)
}

/// A person's refine of one Item, when a job holds it (queued or running):
/// a waiting auto refine becomes theirs and runs at once; any other is
/// joined rather than asked twice. A follow-up is never joined, nor taken
/// over: it asks with answers.
pub(crate) fn join_tx(conn: &Connection, item: ItemId, at: Timestamp) -> Result<Option<String>> {
    let like = format!("%\"{item}\"%");
    let found: Option<(String, String)> = conn
        .prepare_cached(
            "SELECT id, trigger FROM assistant_jobs
             WHERE state IN ('queued', 'running') AND item_ids LIKE ?1 AND answers_for IS NULL
             ORDER BY trigger = 'auto', created_at LIMIT 1",
        )?
        .query_row([like], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((id, trigger)) = found else {
        return Ok(None);
    };
    // Theirs from now on: run at once, not retried, not dropped when auto
    // refine is turned off, and asking what it asked before. A running one
    // the runner reads again before each Item.
    if trigger == "auto" {
        conn.prepare_cached(
            "UPDATE assistant_jobs SET trigger = 'user', not_before = NULL, updated_at = ?2
             WHERE id = ?1",
        )?
        .execute(params![id, ts_to_sql(at)?])?;
    }
    Ok(Some(id))
}

/// Why an answer is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerRefused {
    /// No such Suggestion, or not Claude's, or no longer waiting, or it asks
    /// nothing.
    NoQuestions,
    /// Not one answer was given, or more answers than questions.
    NoAnswers,
}

/// Queues the follow-up that answers the Suggestion `suggestion` (M15): a
/// person's refine of its Item, with the questions and their answers. A
/// second answer while one waits joins it.
pub(crate) fn answer_tx(
    conn: &Connection,
    suggestion: &str,
    answers: &[String],
    model: &str,
    at: Timestamp,
) -> Result<std::result::Result<String, AnswerRefused>> {
    let Some(s) = crate::outbox::load_suggestion(conn, suggestion)? else {
        return Ok(Err(AnswerRefused::NoQuestions));
    };
    use todo_core::suggestion::SuggestionState as S;
    if !s.kind.from_claude()
        || !matches!(s.state, S::Pending | S::PartiallyApplied)
        || s.questions.is_empty()
    {
        return Ok(Err(AnswerRefused::NoQuestions));
    }
    if answers.len() > s.questions.len() || answers.iter().all(|a| a.trim().is_empty()) {
        return Ok(Err(AnswerRefused::NoAnswers));
    }
    let joined: Option<String> = conn
        .prepare_cached(
            "SELECT id FROM assistant_jobs WHERE state IN ('queued', 'running') AND answers_for = ?1
             ORDER BY created_at LIMIT 1",
        )?
        .query_row([suggestion], |r| r.get(0))
        .optional()?;
    if let Some(id) = joined {
        return Ok(Ok(id));
    }
    let answered: Vec<Answered> = s
        .questions
        .iter()
        .zip(answers)
        .filter(|(_, a)| !a.trim().is_empty())
        .map(|(q, a)| Answered {
            question: q.clone(),
            answer: a.trim().to_owned(),
        })
        .collect();
    let job = NewJob {
        items: &[s.item_id],
        model,
        trigger: Trigger::User,
        not_before: None,
        answers: Some((suggestion, &answered)),
    };
    Ok(Ok(queue_tx(conn, job, at)?))
}

/// The job `id`.
pub(crate) fn job_tx(conn: &Connection, id: &str) -> Result<Option<Job>> {
    let mut stmt = conn.prepare_cached(&format!("{SELECT_JOB} WHERE id = ?1"))?;
    stmt.query_row([id], read_job).optional()?.transpose()
}

/// The latest `limit` jobs, newest first.
pub(crate) fn jobs_tx(conn: &Connection, limit: usize) -> Result<Vec<Job>> {
    let mut stmt =
        conn.prepare_cached(&format!("{SELECT_JOB} ORDER BY created_at DESC LIMIT ?1"))?;
    let rows = stmt.query_map([limit as i64], read_job)?;
    rows.map(|r| r?).collect()
}

/// Jobs left by a daemon that stopped. A person's, queued or running, are
/// failed, so a new request is not joined to one they no longer watch; a
/// capture's are queued again, to run as they would have. How many failed.
pub(crate) fn abandon_tx(conn: &Connection, at: Timestamp) -> Result<usize> {
    let at = ts_to_sql(at)?;
    // One left running counts as a failed try, so one that stops the daemon
    // every time it runs ends after the retries, as any other failure.
    conn.prepare_cached(
        "UPDATE assistant_jobs SET state = 'failed', updated_at = ?1,
                error = 'the daemon stopped while it ran, each time'
         WHERE state = 'running' AND trigger = 'auto' AND attempts >= ?2",
    )?
    .execute(params![at, MAX_ATTEMPTS])?;
    conn.prepare_cached(
        "UPDATE assistant_jobs SET state = 'queued', attempts = attempts + 1, updated_at = ?1,
                error = 'the daemon stopped while it ran'
         WHERE state = 'running' AND trigger = 'auto'",
    )?
    .execute([at])?;
    Ok(conn
        .prepare_cached(
            "UPDATE assistant_jobs SET state = 'failed', error = 'the daemon stopped before it ran',
                    updated_at = ?1
             WHERE state IN ('queued', 'running') AND trigger = 'user'",
        )?
        .execute([at])?)
}

/// The jobs left running, whatever their age, oldest first.
pub(crate) fn running_tx(conn: &Connection) -> Result<Vec<Job>> {
    let mut stmt = conn.prepare_cached(&format!(
        "{SELECT_JOB} WHERE state = 'running' ORDER BY created_at"
    ))?;
    let rows = stmt.query_map([], read_job)?;
    rows.map(|r| r?).collect()
}

/// The job `id` failed as `why`, without reading it: for one whose row
/// cannot be read, so the runner does not take it again.
pub(crate) fn fail_tx(conn: &Connection, id: &str, why: &str, at: Timestamp) -> Result<()> {
    conn.prepare_cached(
        "UPDATE assistant_jobs SET state = 'failed', error = ?2, updated_at = ?3 WHERE id = ?1",
    )?
    .execute(params![id, why, ts_to_sql(at)?])?;
    Ok(())
}

/// The capture's auto jobs that wait, failed with `why`: auto refine was
/// turned off. How many.
pub(crate) fn drop_auto_tx(conn: &Connection, why: &str, at: Timestamp) -> Result<usize> {
    Ok(conn
        .prepare_cached(
            "UPDATE assistant_jobs SET state = 'failed', error = ?1, updated_at = ?2
             WHERE state = 'queued' AND trigger = 'auto'",
        )?
        .execute(params![why, ts_to_sql(at)?])?)
}

/// What a refine shows Claude besides the Item (design 6.3): the labels in
/// use, and Items that may be the same thing as `(key or short id, title)`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RefineContext {
    pub labels: Vec<String>,
    pub candidates: Vec<(String, String)>,
}

/// What a refine of `item` shows Claude besides the Item (design 6.3): the
/// labels live Items use, and up to `limit` live Items whose title or key
/// shares a word with it, best first, as `(key or short id, title)`.
pub(crate) fn context_tx(
    conn: &Connection,
    item: &todo_core::Item,
    limit: usize,
) -> Result<RefineContext> {
    let mut labels: Vec<String> = Vec::new();
    let mut stmt = conn
        .prepare_cached("SELECT labels FROM items WHERE deleted_at IS NULL AND labels != '[]'")?;
    for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
        let set: Vec<String> = serde_json::from_str(&row?).map_err(codec::corrupt)?;
        labels.extend(set);
    }
    labels.sort();
    labels.dedup();
    // Words of three letters or more, any of them: an OR, ranked.
    let words: Vec<String> = item
        .core
        .title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
        .collect();
    let mut candidates = Vec::new();
    if !words.is_empty() {
        let query = format!("{{title remote_key}} : ({})", words.join(" OR "));
        let mut stmt = conn.prepare_cached(
            "SELECT i.id, i.remote_key, i.title FROM items_fts f JOIN items i ON i.seq = f.rowid
             WHERE items_fts MATCH ?1 AND i.id != ?2 AND i.deleted_at IS NULL
             ORDER BY bm25(items_fts) LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![query, item.id.to_string(), limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (id, key, title) = row?;
            let short = id[id.len().saturating_sub(8)..].to_owned();
            candidates.push((key.unwrap_or(short), title));
        }
    }
    Ok(RefineContext { labels, candidates })
}

/// The Suggestions the job `id` made (it finished done).
pub(crate) fn suggestions_tx(conn: &Connection, id: &str) -> Result<Vec<String>> {
    let mut stmt =
        conn.prepare_cached("SELECT suggestion_ids FROM assistant_jobs WHERE id = ?1")?;
    let ids: Option<String> = stmt.query_row([id], |r| r.get(0)).optional()?.flatten();
    match ids {
        Some(json) => serde_json::from_str(&json).map_err(codec::corrupt),
        None => Ok(Vec::new()),
    }
}

const SELECT_JOB: &str = "SELECT id, item_ids, state, error, model, input_tokens, output_tokens,
        cached_tokens, cost_usd, duration_ms, created_at, trigger, attempts, not_before, answers
        FROM assistant_jobs";

fn read_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Job>> {
    let ids: String = r.get(1)?;
    let state: String = r.get(2)?;
    let created: i64 = r.get(10)?;
    let n = |i: usize| r.get::<_, i64>(i).map(|v| v.max(0) as u64);
    let (input_tokens, output_tokens, cached_tokens, duration_ms) = (n(5)?, n(6)?, n(7)?, n(9)?);
    let id: String = r.get(0)?;
    let error: Option<String> = r.get(3)?;
    let model: String = r.get(4)?;
    let cost_usd: f64 = r.get(8)?;
    let trigger: String = r.get(11)?;
    let attempts: i64 = r.get(12)?;
    let not_before: Option<i64> = r.get(13)?;
    let answers: Option<String> = r.get(14)?;
    Ok((|| {
        let ids: Vec<String> = serde_json::from_str(&ids).map_err(codec::corrupt)?;
        Ok(Job {
            trigger: Trigger::from_sql(&trigger),
            attempts: attempts.max(0) as u32,
            not_before: not_before.map(ts_from_sql).transpose()?,
            answers: match answers {
                Some(json) => serde_json::from_str(&json).map_err(codec::corrupt)?,
                None => Vec::new(),
            },
            id,
            item_ids: ids
                .iter()
                .map(|i| codec::item_id_from_str(i))
                .collect::<Result<_>>()?,
            state: JobState::from_sql(&state),
            error,
            model,
            input_tokens,
            output_tokens,
            cached_tokens,
            cost_usd,
            duration_ms,
            created_at: ts_from_sql(created)?,
        })
    })())
}
