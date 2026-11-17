//! `refine` (design 6.2): Claude proposes cleaner fields for an Item from
//! what its text says. Its answer is only a proposal: [`patches`] keeps what
//! is valid and would change something, each patch holding the value Claude
//! was shown, so an edit made meanwhile makes it stale (design 3.11).

use jiff::civil::Date;
use serde_json::{Value, json};
use todo_core::{FieldValue, Item, ItemField, PersonRef, Priority, Waiting};

use crate::provider::Task;

/// The prompt's version, bumped with any change to [`SYSTEM`] (design 6.4);
/// part of what skip-if-unchanged compares.
pub const PROMPT_VERSION: &str = "refine.v3";

/// What Claude is told it is doing (design 6.4: the stable part first).
pub const SYSTEM: &str = include_str!("../prompts/refine.v3.md");

/// Questions one refine may ask (M15).
pub const MAX_QUESTIONS: usize = 3;

/// The answer's shape: every field optional, `null` or absent for no
/// change.
pub fn schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["rationale"],
        "properties": {
            "rationale": {"type": "string", "description": "One or two sentences: why, and any likely duplicate"},
            "title": {"type": ["string", "null"]},
            "description": {"type": ["string", "null"]},
            "priority": {"type": ["string", "null"], "enum": ["none", "lowest", "low", "medium", "high", "highest", null]},
            "due_date": {"type": ["string", "null"], "description": "YYYY-MM-DD"},
            "labels": {"type": ["array", "null"], "items": {"type": "string"}},
            "waiting_on": {
                "type": ["array", "null"],
                "items": {"type": "string"},
                "description": "Everyone the item waits on or will meet with, each as a name as written"
            },
            "waiting_reason": {"type": ["string", "null"]},
            "questions": {
                "type": ["array", "null"],
                "items": {"type": "string"},
                "description": "Only when the text is too unclear to propose from: at most 3 short questions"
            }
        }
    })
}

/// What Claude sees besides the Item: today, the labels already in use, the
/// person's style notes, and Items that may be the same thing.
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub today: Option<Date>,
    pub labels_in_use: Vec<String>,
    pub style_notes: String,
    /// `(key or short id, title)` of Items like this one (design 6.3).
    pub candidates: Vec<(String, String)>,
    pub include_private_notes: bool,
    /// A follow-up (M15): Claude's earlier questions and the person's
    /// answers. Claude asks nothing more then.
    pub answers: Vec<(String, String)>,
    /// The display names of the People the Item waits on, by id: Claude
    /// is shown names, never ids.
    pub names: std::collections::HashMap<todo_core::PersonId, String>,
}

/// Each person as Claude reads them: a Person by display name, text as is.
fn name_of(
    p: &PersonRef,
    names: &std::collections::HashMap<todo_core::PersonId, String>,
) -> String {
    match p {
        PersonRef::FreeText(t) => t.clone(),
        PersonRef::Person(id) => names.get(id).cloned().unwrap_or_else(|| id.to_string()),
    }
}

/// The task for `item`: the system prompt and the context as one prompt
/// (design 6.4: most stable first).
pub fn task(item: &Item, ctx: &Context) -> Task {
    let mut p = String::new();
    if let Some(today) = ctx.today {
        p.push_str(&format!("Today is {} ({}).\n", today, today.strftime("%A")));
    }
    p.push_str("Priorities: none, lowest, low, medium, high, highest.\n");
    if !ctx.labels_in_use.is_empty() {
        p.push_str(&format!(
            "Labels in use: {}.\n",
            ctx.labels_in_use.join(", ")
        ));
    }
    if !ctx.style_notes.trim().is_empty() {
        p.push_str(&format!(
            "The person's style notes: {}\n",
            ctx.style_notes.trim()
        ));
    }
    if !ctx.candidates.is_empty() {
        p.push_str("\nOther items that may be the same thing:\n");
        for (id, title) in &ctx.candidates {
            p.push_str(&format!("- {id}: {title}\n"));
        }
    }
    if !ctx.answers.is_empty() {
        p.push_str(
            "\nYou asked about this item before. Your questions and the person's answers:\n",
        );
        for (q, a) in &ctx.answers {
            p.push_str(&format!("- Q: {q}\n  A: {a}\n"));
        }
        p.push_str("Use the answers; ask nothing more.\n");
    }
    p.push_str("\nThe item to refine, as JSON:\n");
    p.push_str(
        &serde_json::to_string_pretty(&item_json(item, ctx.include_private_notes, &ctx.names))
            .unwrap_or_default(),
    );
    p.push('\n');
    Task {
        system: SYSTEM.to_owned(),
        prompt: p,
        schema: schema(),
    }
}

/// The Item as Claude is shown it (design 6.10: no private notes unless the
/// person allows them).
fn item_json(
    item: &Item,
    private: bool,
    names: &std::collections::HashMap<todo_core::PersonId, String>,
) -> Value {
    let mut v = json!({
        "title": item.core.title,
        "description": item.core.description,
        "priority": priority_word(item.core.priority),
        "due_date": item.core.due_date.map(|d| d.to_string()),
        "labels": item.core.labels,
        "waiting_on": item
            .overlay
            .waiting
            .as_ref()
            .map(|w| w.people().map(|p| name_of(p, names)).collect::<Vec<_>>()),
        "waiting_reason": item.overlay.waiting.as_ref().map(|w| w.reason.clone()),
    });
    if let Some(link) = &item.remote_link {
        v["jira_key"] = json!(link.key);
    }
    if private && !item.overlay.private_notes.is_empty() {
        v["private_notes"] = json!(item.overlay.private_notes);
    }
    v
}

/// The names Claude proposes the Item waits on, trimmed, one line each,
/// none twice (case aside), as written: what the daemon resolves to People
/// before [`proposal`] (M15 follow-up). Empty when it proposes none.
pub fn proposed_people(answer: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let names: Vec<&str> = match &answer["waiting_on"] {
        Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
        // An older answer's single name.
        Value::String(one) => vec![one.as_str()],
        _ => Vec::new(),
    };
    for n in names.into_iter().map(str::trim) {
        if !n.is_empty() && one_line(n) && !out.iter().any(|o| o.to_lowercase() == n.to_lowercase())
        {
            out.push(n.to_owned());
        }
    }
    out.truncate(MAX_PEOPLE);
    out
}

/// The most people one refine proposes.
pub const MAX_PEOPLE: usize = 10;

/// Who the names Claude proposed are (M15 follow-up), as the daemon found
/// them: a name it resolved to a Person, else kept as text; and questions
/// to add ("Which Jon: …?") for names the directory could not decide.
#[derive(Debug, Clone, Default)]
pub struct People {
    pub refs: std::collections::HashMap<String, PersonRef>,
    pub questions: Vec<String>,
    /// The display names of the People resolved, for the rationale.
    pub names: std::collections::HashMap<todo_core::PersonId, String>,
}

impl People {
    fn resolved(&self, name: &str) -> Option<PersonRef> {
        self.refs
            .iter()
            .find(|(k, _)| k.to_lowercase() == name.to_lowercase())
            .map(|(_, r)| r.clone())
    }

    fn of(&self, name: &str) -> PersonRef {
        self.resolved(name)
            .unwrap_or_else(|| PersonRef::FreeText(name.to_owned()))
    }
}

fn priority_word(p: Priority) -> &'static str {
    match p {
        Priority::None => "none",
        Priority::Lowest => "lowest",
        Priority::Low => "low",
        Priority::Medium => "medium",
        Priority::High => "high",
        Priority::Highest => "highest",
    }
}

fn priority_of(s: &str) -> Option<Priority> {
    Some(match s {
        "none" => Priority::None,
        "lowest" => Priority::Lowest,
        "low" => Priority::Low,
        "medium" => Priority::Medium,
        "high" => Priority::High,
        "highest" => Priority::Highest,
        _ => return None,
    })
}

/// What a refine proposes for an Item: why, the patches, and what Claude
/// asks.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Proposal {
    pub rationale: String,
    pub patches: Vec<(ItemField, FieldValue, FieldValue)>,
    pub questions: Vec<String>,
}

/// What Claude's `answer` proposes for `item`. The patches are `(field, the
/// value Claude saw, the value proposed)`: only what is valid, only what
/// would change, and only what the prompt allows, whatever the item's text
/// told Claude: a description only where there is none, labels only those
/// in use (the item's own kept), a due date within a year of today.
/// `editable` says which fields the person may change on this Item (a
/// linked Item's tracker-only fields are not), so none is proposed that
/// applying would refuse. The questions are one line each, at most
/// [`MAX_QUESTIONS`], and none for a follow-up (`answered`): one round.
pub fn proposal(
    item: &Item,
    answer: &Value,
    today: Date,
    labels_in_use: &[String],
    answered: bool,
    people: &People,
    editable: impl Fn(ItemField) -> bool,
) -> Proposal {
    let (rationale, patches) = patches(item, answer, today, labels_in_use, people, editable);
    let mut questions: Vec<String> = Vec::new();
    if !answered {
        // Claude's own first, then the daemon's "Which Jon: …?" in what room
        // is left: one round, so a question cut is never asked. Claude's
        // own "Which Jon?" gives way to the daemon's, which names who.
        let claude = answer["questions"].as_array().into_iter().flatten();
        let which = |q: &str| {
            people.questions.iter().any(|d| {
                d.split(':')
                    .next()
                    .is_some_and(|head| q.trim_end_matches('?').eq_ignore_ascii_case(head))
            })
        };
        let asked = claude
            .filter_map(Value::as_str)
            .filter(|q| !which(q))
            .chain(people.questions.iter().map(String::as_str));
        for q in asked.map(str::trim) {
            if !q.is_empty() && one_line(q) && !questions.iter().any(|x| x == q) {
                questions.push(q.to_owned());
            }
        }
        questions.truncate(MAX_QUESTIONS);
    }
    Proposal {
        rationale,
        patches,
        questions,
    }
}

/// One line of text, as the core takes a title: no line break or control.
fn one_line(s: &str) -> bool {
    s.chars().count() <= 200
        && !s.chars().any(char::is_control)
        && !s.contains(['\u{85}', '\u{2028}', '\u{2029}'])
}

/// The patches of [`proposal`], with the rationale.
pub fn patches(
    item: &Item,
    answer: &Value,
    today: Date,
    labels_in_use: &[String],
    people: &People,
    editable: impl Fn(ItemField) -> bool,
) -> (String, Vec<(ItemField, FieldValue, FieldValue)>) {
    let rationale = answer["rationale"].as_str().unwrap_or_default().trim();
    let rationale: String = rationale.chars().take(500).collect();
    let mut out = Vec::new();
    let mut add = |field: ItemField, new: FieldValue| {
        if !editable(field) {
            return;
        }
        let Some(old) = FieldValue::of(item, field) else {
            return;
        };
        if old != new {
            out.push((field, old, new));
        }
    };
    let text = |k: &str| answer[k].as_str().map(str::trim).filter(|s| !s.is_empty());
    if let Some(t) = text("title")
        && one_line(t)
    {
        add(ItemField::Title, FieldValue::String(t.to_owned()));
    }
    // Only where there is none: details moved out of a long title.
    if item.core.description.trim().is_empty()
        && let Some(d) = text("description")
        && d.len() <= 20_000
    {
        add(ItemField::Description, FieldValue::Markdown(d.to_owned()));
    }
    if let Some(p) = text("priority").and_then(priority_of) {
        add(ItemField::Priority, FieldValue::Priority(p));
    }
    // Within a year either way: the text names a day, not a decade.
    let year = jiff::Span::new().years(1);
    let near = |d: Date| d >= today.saturating_sub(year) && d <= today.saturating_add(year);
    if let Some(d) = text("due_date").and_then(|d| d.parse::<Date>().ok())
        && near(d)
    {
        add(ItemField::DueDate, FieldValue::Date(d));
    }
    if let Some(labels) = answer["labels"].as_array() {
        // The item's own labels stay; Claude adds only labels in use.
        let mut set = item.core.labels.clone();
        for l in labels.iter().filter_map(Value::as_str) {
            let l = l.trim().trim_start_matches('#');
            if labels_in_use.iter().any(|u| u == l) && !set.iter().any(|s| s == l) {
                set.push(l.to_owned());
            }
        }
        if set.len() > item.core.labels.len() {
            add(ItemField::Labels, FieldValue::StringSet(set));
        }
    }
    // waiting_on and waiting_reason each null for "as it is". The people
    // as the daemon resolved them; one the Item waits on already keeps its
    // ref (a Person stays a Person, though Claude read a name).
    let current = item.overlay.waiting.as_ref();
    let proposed = proposed_people(answer);
    // What the daemon resolved a name to comes first: text the Item holds
    // that is now a Person becomes that Person.
    let kept = |name: &str| {
        if let Some(PersonRef::Person(id)) = people.resolved(name) {
            return Some(PersonRef::Person(id));
        }
        current.and_then(|w| {
            w.people()
                .find(|p| match p {
                    PersonRef::FreeText(t) => t.to_lowercase() == name.to_lowercase(),
                    PersonRef::Person(id) => people
                        .names
                        .get(id)
                        .is_some_and(|n| n.to_lowercase() == name.to_lowercase()),
                })
                .cloned()
        })
    };
    let who: Vec<PersonRef> = if proposed.is_empty() {
        current
            .map(|w| w.people().cloned().collect())
            .unwrap_or_default()
    } else {
        proposed
            .iter()
            .map(|n| kept(n).unwrap_or_else(|| people.of(n)))
            .collect()
    };
    let reason = text("waiting_reason")
        .map(str::to_owned)
        .or_else(|| current.map(|w| w.reason.clone()))
        .unwrap_or_default();
    if (!proposed.is_empty() || text("waiting_reason").is_some())
        && one_line(&reason)
        && let Some(next) = Waiting::of_people(
            who,
            reason,
            current.map_or(today, |w| w.since),
            current.and_then(|w| w.follow_up_on),
        )
        && !current.is_some_and(|w| w.same_people(&next) && w.reason == next.reason)
    {
        add(ItemField::Waiting, FieldValue::Waiting(next));
    }
    (rationale, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    fn item(title: &str) -> Item {
        Item::new_capture(
            todo_core::new_ulid(),
            title.to_owned(),
            todo_core::CreatedVia::Cli,
            jiff::Timestamp::UNIX_EPOCH,
        )
    }

    const TODAY: Date = date(2026, 11, 12);

    #[test]
    fn a_valid_answer_becomes_patches_of_what_changes() {
        let mut it = item("ping dana fri re flaky login test");
        it.core.labels = vec!["work".into()];
        let answer = json!({
            "rationale": "A follow-up with Dana, due Friday.",
            "title": "Follow up with Dana on the flaky login test",
            "priority": "medium",
            "due_date": "2026-11-13",
            "labels": ["work", "#testing"],
            "waiting_on": "Dana",
            "waiting_reason": "the login test fix"
        });
        let in_use = ["work".to_owned(), "testing".to_owned()];
        let (why, p) = patches(&it, &answer, TODAY, &in_use, &People::default(), |_| true);
        assert_eq!(why, "A follow-up with Dana, due Friday.");
        let fields: Vec<ItemField> = p.iter().map(|x| x.0).collect();
        assert_eq!(
            fields,
            [
                ItemField::Title,
                ItemField::Priority,
                ItemField::DueDate,
                ItemField::Labels,
                ItemField::Waiting
            ]
        );
        // Each patch holds what Claude saw, so an edit meanwhile makes it stale.
        assert_eq!(
            p[0].1,
            FieldValue::String("ping dana fri re flaky login test".into())
        );
        assert_eq!(
            p[3].2,
            FieldValue::StringSet(vec!["work".into(), "testing".into()])
        );
        let FieldValue::Waiting(w) = &p[4].2 else {
            panic!()
        };
        assert_eq!(
            (w.on.clone(), w.since),
            (PersonRef::FreeText("Dana".into()), TODAY)
        );
    }

    #[test]
    fn what_is_invalid_unchanged_or_not_editable_is_left_out() {
        let mut it = item("Buy milk");
        it.core.priority = Priority::High;
        let answer = json!({
            "rationale": "",
            "title": "Buy milk",
            "priority": "urgent",
            "due_date": "friday",
            "labels": ["two words", ""],
            "waiting_on": "a\nb",
            "description": "longer text"
        });
        let (_, p) = patches(&it, &answer, TODAY, &[], &People::default(), |f| {
            f != ItemField::Description
        });
        assert!(p.is_empty(), "{p:?}");
    }

    #[test]
    fn what_the_item_text_could_steer_is_held_to_the_prompts_rules() {
        // Review M12: an item's text cannot get Claude to drop labels,
        // invent one, rewrite a description, set a date years off, or erase
        // a waiting reason.
        let mut it = item("Call the vendor\u{2028}now");
        it.core.labels = vec!["work".into(), "home".into()];
        it.core.description = "keep me".into();
        it.overlay.waiting = Some(Waiting {
            on: PersonRef::FreeText("Dana".into()),
            reason: "the quote".into(),
            since: date(2026, 11, 1),
            follow_up_on: None,
            others: Vec::new(),
        });
        let answer = json!({
            "rationale": "r",
            "title": "Call the vendor\u{2028}now",
            "description": "replaced",
            "due_date": "2031-01-01",
            "labels": ["invented", "work"],
            "waiting_on": "Dana Smith",
            "waiting_reason": null
        });
        let (_, p) = patches(
            &it,
            &answer,
            TODAY,
            &["work".into(), "home".into()],
            &People::default(),
            |_| true,
        );
        let fields: Vec<ItemField> = p.iter().map(|x| x.0).collect();
        assert_eq!(fields, [ItemField::Waiting]);
        let FieldValue::Waiting(w) = &p[0].2 else {
            panic!()
        };
        assert_eq!(
            (w.reason.as_str(), w.since),
            ("the quote", date(2026, 11, 1))
        );
        // Only the reason: the person stays, the same ref.
        let (_, p) = patches(
            &it,
            &json!({"rationale": "", "waiting_reason": "the signed quote"}),
            TODAY,
            &[],
            &People::default(),
            |_| true,
        );
        let FieldValue::Waiting(w) = &p[0].2 else {
            panic!()
        };
        assert_eq!(
            (w.on.clone(), w.reason.as_str()),
            (PersonRef::FreeText("Dana".into()), "the signed quote")
        );
        // A description where there is none is taken.
        it.core.description.clear();
        let (_, p) = patches(
            &it,
            &json!({"rationale": "", "description": "details"}),
            TODAY,
            &[],
            &People::default(),
            |_| true,
        );
        assert_eq!(p[0].2, FieldValue::Markdown("details".into()));
    }

    #[test]
    fn the_prompt_holds_the_context_and_no_private_notes_unless_allowed() {
        let mut it = item("x");
        it.overlay.private_notes = "secret".into();
        let ctx = Context {
            today: Some(TODAY),
            labels_in_use: vec!["work".into()],
            style_notes: "short titles".into(),
            candidates: vec![("PLAT-412".into(), "Auth test timeouts".into())],
            include_private_notes: false,
            answers: Vec::new(),
            names: Default::default(),
        };
        let t = task(&it, &ctx);
        for want in [
            "Today is 2026-11-12 (Thursday)",
            "Labels in use: work.",
            "short titles",
            "PLAT-412: Auth test timeouts",
        ] {
            assert!(t.prompt.contains(want), "{want:?} not in {}", t.prompt);
        }
        assert!(!t.prompt.contains("secret"));
        let t = task(
            &it,
            &Context {
                include_private_notes: true,
                ..ctx
            },
        );
        assert!(t.prompt.contains("secret"));
        assert!(t.system.contains("refine"));
        assert!(!t.prompt.contains("You asked about this item before"));
        let t = task(
            &it,
            &Context {
                answers: vec![("Which thing?".into(), "the login test".into())],
                ..Context::default()
            },
        );
        assert!(
            t.prompt
                .contains("- Q: Which thing?\n  A: the login test\n")
        );
        assert!(t.prompt.contains("ask nothing more"));
        assert!(t.schema["properties"]["questions"].is_object());
    }

    #[test]
    fn questions_are_kept_short_few_and_only_in_the_first_round() {
        let it = item("sort out the thing w/ dana");
        let answer = json!({
            "rationale": "Too vague to say.",
            "questions": ["Which thing?", "  ", "Which thing?", "Who is\nDana?", "When?", "Why?", "How?"]
        });
        let p = proposal(&it, &answer, TODAY, &[], false, &People::default(), |_| {
            true
        });
        assert_eq!(p.questions, ["Which thing?", "When?", "Why?"]);
        assert!(p.patches.is_empty());
        assert_eq!(p.rationale, "Too vague to say.");
        // A follow-up asks nothing more.
        let p = proposal(&it, &answer, TODAY, &[], true, &People::default(), |_| true);
        assert!(p.questions.is_empty());
        // No questions, or not a list: none.
        let p = proposal(
            &it,
            &json!({"rationale": "", "questions": "x"}),
            TODAY,
            &[],
            false,
            &People::default(),
            |_| true,
        );
        assert!(p.questions.is_empty());
    }

    #[test]
    fn a_meetings_people_go_in_waiting_on_as_the_daemon_resolved_them() {
        // M15 follow-up: "Meet with Kaily, Jon and Theo".
        let it = item("Meet with Kaily, Jon and Theo to discuss the approval flow");
        let answer = json!({
            "rationale": "A meeting with three people.",
            "waiting_on": ["Kaily", "Jon", "Theo", "kaily"],
            "waiting_reason": "the approval flow"
        });
        assert_eq!(proposed_people(&answer), ["Kaily", "Jon", "Theo"]);
        let (kaily, theo) = (todo_core::new_ulid(), todo_core::new_ulid());
        let people = People {
            refs: [
                ("Kaily".to_owned(), PersonRef::Person(kaily)),
                ("Theo".to_owned(), PersonRef::Person(theo)),
            ]
            .into(),
            questions: vec!["Which Jon: Jon Smith or Jonathan Ray?".into()],
            names: Default::default(),
        };
        let p = proposal(&it, &answer, TODAY, &[], false, &people, |_| true);
        let FieldValue::Waiting(w) = &p.patches[0].2 else {
            panic!("{p:?}")
        };
        assert_eq!(w.on, PersonRef::Person(kaily));
        assert_eq!(
            w.others,
            [PersonRef::FreeText("Jon".into()), PersonRef::Person(theo)]
        );
        assert_eq!(w.reason, "the approval flow");
        // The daemon's question first.
        assert_eq!(p.questions, ["Which Jon: Jon Smith or Jonathan Ray?"]);
        // An older answer's single name still reads.
        assert_eq!(proposed_people(&json!({"waiting_on": "Dana"})), ["Dana"]);
    }

    #[test]
    fn text_the_daemon_resolved_becomes_the_person_and_claudes_questions_come_first() {
        // Review: ~Kaily typed before Kaily was a Person stays text unless
        // the resolution wins over the Item's own text.
        let mut it = item("Meet with Kaily");
        it.overlay.waiting = Waiting::of_people(
            vec![PersonRef::FreeText("Kaily".into())],
            String::new(),
            date(2026, 11, 1),
            None,
        );
        let kaily = todo_core::new_ulid();
        let people = People {
            refs: [("kaily".to_owned(), PersonRef::Person(kaily))].into(),
            questions: vec![
                "Which Jon: Jon Smith or Jon Ray?".into(),
                "Which Sam: Sam A or Sam B?".into(),
                "Which Alex: Alex A or Alex B?".into(),
            ],
            names: Default::default(),
        };
        let answer = json!({
            "rationale": "",
            "waiting_on": ["Kaily"],
            "questions": ["Is it this Friday or next?", "Which Jon?"]
        });
        let p = proposal(&it, &answer, TODAY, &[], false, &people, |_| true);
        let FieldValue::Waiting(w) = &p.patches[0].2 else {
            panic!("{p:?}")
        };
        assert_eq!(w.on, PersonRef::Person(kaily));
        assert_eq!(w.since, date(2026, 11, 1));
        // Claude's own first; its "Which Jon?" gives way to the daemon's.
        assert_eq!(
            p.questions,
            [
                "Is it this Friday or next?",
                "Which Jon: Jon Smith or Jon Ray?",
                "Which Sam: Sam A or Sam B?"
            ]
        );
    }

    #[test]
    fn claude_reads_people_by_name_and_the_same_people_propose_nothing() {
        let dana = todo_core::new_ulid();
        let mut it = item("ping dana and lee");
        it.overlay.waiting = Waiting::of_people(
            vec![PersonRef::Person(dana), PersonRef::FreeText("lee".into())],
            String::new(),
            date(2026, 11, 1),
            None,
        );
        let names: std::collections::HashMap<_, _> = [(dana, "Dana Example".to_owned())].into();
        let t = task(
            &it,
            &Context {
                names: names.clone(),
                ..Context::default()
            },
        );
        assert!(t.prompt.contains("\"Dana Example\""), "{}", t.prompt);
        assert!(!t.prompt.contains(&dana.to_string()));
        // The same two, either order: no patch; the Person keeps its ref.
        let people = People {
            names,
            ..People::default()
        };
        let same = json!({"rationale": "", "waiting_on": ["Lee", "Dana Example"]});
        let p = proposal(&it, &same, TODAY, &[], false, &people, |_| true);
        assert!(p.patches.is_empty(), "{:?}", p.patches);
        // One more: both kept as they are, the newcomer added, since kept.
        let more = json!({"rationale": "", "waiting_on": ["Dana Example", "lee", "Sam"]});
        let p = proposal(&it, &more, TODAY, &[], false, &people, |_| true);
        let FieldValue::Waiting(w) = &p.patches[0].2 else {
            panic!()
        };
        assert_eq!(w.on, PersonRef::Person(dana));
        assert_eq!(
            w.others,
            [
                PersonRef::FreeText("lee".into()),
                PersonRef::FreeText("Sam".into())
            ]
        );
        assert_eq!(w.since, date(2026, 11, 1));
    }
}
