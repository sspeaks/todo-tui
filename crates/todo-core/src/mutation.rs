//! Applying mutations to one Item (design 3.2, 3.4, 3.7, 3.10, 4.8).
//!
//! [`apply`] validates and computes the new Item and its per-field changes.
//! The store owns everything that needs the database: revisions,
//! `expected_revision`, and references to other rows.
//!
//! [`MutationOp::Restore`] is the op undo and redo apply (see
//! [`crate::inverse`]): guarded writes of recorded values that skip, rather
//! than fail, what no longer applies.

use std::collections::HashSet;

use jiff::Timestamp;
use jiff::civil::{Date, ISOWeekDate, Weekday};
use ulid::Ulid;

use crate::capture::MAX_CAPTURE_BYTES;
use crate::field::ItemField;
use crate::ids::{ItemId, Revision};
use crate::item::{ArchiveReason, Archived, Item, ItemRecurrence, PersonRef, Priority, Waiting};
use crate::recurrence::{Rule, first_on_or_after};
use crate::status::Status;
use crate::value::{FieldValue, duration_in_range, timestamp_in_range};

/// The stored fields behind the derived status, in `SetStatus` event order.
pub(crate) const STATUS_TRIPLE: [ItemField; 3] = [
    ItemField::StatusCategory,
    ItemField::ResolutionKind,
    ItemField::TodoRefinement,
];

/// The staleness signals, which only `Restore` writes directly.
pub(crate) const STALENESS_SIGNALS: [ItemField; 4] = [
    ItemField::StalenessLastUserTouchAt,
    ItemField::StalenessLastRemoteChangeAt,
    ItemField::StalenessStatusEnteredAt,
    ItemField::StalenessWaitingSince,
];

/// Who performs an op (design 3.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Actor {
    User,
    Sync,
    System,
    /// Applying patches of this Suggestion.
    Suggestion(Ulid),
}

/// Sets one field (`UpdateItem` mask path, `set_field` patch).
#[derive(Debug, Clone, PartialEq)]
pub struct FieldUpdate {
    pub field: ItemField,
    pub value: FieldValue,
}

/// What a mutation does to its Item.
#[derive(Debug, Clone, PartialEq)]
pub enum MutationOp {
    /// Fields in order; each at most once, and not together with its parent.
    Update(Vec<FieldUpdate>),
    /// Moving to an open status also unarchives an Item archived
    /// [`ArchiveReason::AutoDone`] (design 3.7).
    SetStatus(Status),
    /// Keeps an existing archive, whatever its reason.
    Archive(ArchiveReason),
    Unarchive,
    /// Sets, replaces or clears the recurrence rule (design 3.8). Setting a
    /// rule on an Item without recurrence starts the series `series_id`; on
    /// one that recurs it keeps its series. A fixed rule's
    /// `occurrence_date` is its first date on or after the due date (else
    /// `today`), which becomes the due date if there is none; an
    /// after-completion rule's is the due date, which is kept. Setting a
    /// rule on a done or cancelled Item fails with
    /// [`MutationError::Closed`]; clearing one does not.
    SetRecurrence {
        rule: Option<Rule>,
        series_id: Ulid,
        today: Date,
    },
    /// Soft delete (design 3.7).
    Delete,
    Undelete,
    /// Undo and redo (design 3.10): units of guarded restores, in order. It
    /// applies to deleted Items too and never fails; a unit that cannot apply
    /// is reported in [`Applied::skipped`] and later units still run.
    Restore(Vec<RestoreUnit>),
}

/// Writes `value` into `field` if the field still holds `expected`
/// ([`FieldValue::matches`]).
///
/// Besides the fields `Update` sets, a restore writes the status triple,
/// `archived`, `recurrence` (whole: its nested fields stay read-only),
/// `deleted_at` and the nested `staleness.*` signals. Values are still
/// validated, as by `Update` (types, the title limit, `focus_week`, nested
/// waiting fields need `waiting` set, a recurrence rule's invariants).
#[derive(Debug, Clone, PartialEq)]
pub struct FieldRestore {
    pub field: ItemField,
    pub expected: FieldValue,
    pub value: FieldValue,
}

/// Restores applied together, all or nothing, in order.
///
/// Each restore is checked against the Item as the unit's earlier restores
/// left it, so one unit can hold the reverse of a run of events on a field
/// and its nested children (`waiting.reason`, then `waiting`). The unit is
/// skipped if any restore does not match or does not validate, or if it
/// leaves the status triple inconsistent.
///
/// On a deleted Item only units that restore `deleted_at` run; the rest skip
/// with [`SkipReason::ItemDeleted`], staleness signals included, so a
/// tombstone is never edited. The inverse builder keeps `deleted_at` in a
/// unit of its own and puts staleness units where the Item is live.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RestoreUnit {
    pub restores: Vec<FieldRestore>,
}

/// Why a [`RestoreUnit`] was skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// A field no longer holds the expected value.
    ChangedSince,
    /// The Item is deleted and the unit does not restore `deleted_at`.
    ItemDeleted,
    /// A value is not valid on the Item as it is now.
    Invalid(String),
}

/// A skipped [`RestoreUnit`]: its fields, in unit order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreSkip {
    pub fields: Vec<ItemField>,
    pub reason: SkipReason,
}

/// One single-item mutation, as requested.
#[derive(Debug, Clone, PartialEq)]
pub struct Mutation {
    pub id: ItemId,
    pub expected_revision: Option<Revision>,
    pub op: MutationOp,
}

/// The clock and actor a mutation is applied with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyCtx {
    pub now: Timestamp,
    pub actor: Actor,
    /// The instances whose linked Items take a person's edit of a pushed
    /// field (ADR-0007): they are queued for the tracker. Elsewhere every
    /// Core field stays read-only (ADR-0006).
    pub pushes: Pushes,
    /// The person confirmed changing, in the tracker, an Item assigned to
    /// someone else (design 5.9); without it such an edit is refused.
    pub confirm_not_mine: bool,
    /// The fields an instance keeps local on its linked Items
    /// (`local_fields`): a person edits them, pushes or not, and they never
    /// reach the tracker.
    pub local: Local,
}

/// The Core fields an instance keeps local (config `local_fields`): a
/// tracker without them on its screens (BRME has no due date) would refuse
/// every push. Copy, as [`Pushes`] is: the instance id's hash and a set of
/// top-level field numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Local {
    instance: u64,
    fields: u64,
}

/// The fields `local_fields` may name: one with no other field tied to it,
/// so a push of the rest never needs it.
pub const LOCALIZABLE: [ItemField; 1] = [ItemField::DueDate];

impl Local {
    /// `fields` of the instance `id` are local.
    pub fn instance(id: &str, fields: &[ItemField]) -> Self {
        Local {
            instance: instance_hash(id),
            fields: fields
                .iter()
                .filter(|f| LOCALIZABLE.contains(f))
                .fold(0, |set, f| set | 1 << f.number()),
        }
    }

    /// Whether `field` is local on `item`: it is linked to the instance,
    /// and the instance keeps `field` local.
    pub fn has(&self, item: &Item, field: ItemField) -> bool {
        item.remote_link
            .as_ref()
            .is_some_and(|l| self.on(&l.instance_id, field))
    }

    /// Whether `field` is local on the instance `id`'s Items.
    pub fn on(&self, id: &str, field: ItemField) -> bool {
        field.number() < 64
            && self.fields & (1 << field.number()) != 0
            && instance_hash(id) == self.instance
    }

    /// The local fields, if the instance `id` is this one's.
    pub fn fields_of(&self, id: &str) -> Vec<ItemField> {
        LOCALIZABLE
            .into_iter()
            .filter(|&f| self.on(id, f))
            .collect()
    }
}

/// Which instance pushes (ADR-0007), as the store knows it: one syncs
/// today. Copy, so it holds the instance id's hash ([`Pushes::instance`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Pushes {
    /// None: read-only sync.
    #[default]
    None,
    /// The linked Items of this instance whose link is whole.
    Instance(u64),
}

impl Pushes {
    /// The instance `id` pushes.
    pub fn instance(id: &str) -> Self {
        Pushes::Instance(instance_hash(id))
    }
}

/// FNV-1a: stable across runs (unlike the std hasher's seed).
fn instance_hash(id: &str) -> u64 {
    id.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

/// One field's change, recorded as an event.
///
/// Staleness signals never appear as `FieldChange`s, for any op: the store
/// records them as one `derived` event per touched Item, from the Items
/// before and after the op.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldChange {
    pub field: ItemField,
    pub old: FieldValue,
    pub new: FieldValue,
}

/// The Item after a mutation, with its field changes in the order they
/// were made. When nothing changed, `changes` is empty and `item` is the
/// input unchanged, so `item != input` tells whether the Item was touched.
/// A `Restore` can touch only the staleness signals, with no `changes`.
#[derive(Debug, Clone, PartialEq)]
pub struct Applied {
    pub item: Item,
    pub changes: Vec<FieldChange>,
    /// The units a `Restore` skipped, in order; empty for other ops.
    pub skipped: Vec<RestoreSkip>,
}

/// Why a mutation was rejected. Nothing is applied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MutationError {
    #[error("{0:?} is read-only")]
    ReadOnly(ItemField),
    #[error("{0:?} changes only through SetStatus")]
    UseSetStatus(ItemField),
    #[error("{0:?} changes only through Archive and Unarchive")]
    UseArchive(ItemField),
    #[error("{field:?} does not take a {got} value")]
    WrongType {
        field: ItemField,
        /// The value's variant.
        got: &'static str,
    },
    #[error("{field:?}: {reason}")]
    Invalid { field: ItemField, reason: String },
    #[error("{0:?} cannot be set while waiting is unset")]
    ParentUnset(ItemField),
    #[error("{0:?} is updated more than once")]
    Duplicate(ItemField),
    #[error("the Item is deleted")]
    Deleted,
    /// A recurrence rule set on a done or cancelled Item.
    #[error("the Item is done or cancelled: reopen it first")]
    Closed,
    #[error("{field:?}: {reason}")]
    Unsupported { field: ItemField, reason: String },
    /// A Core field of a linked Item that does not push (ADR-0006,
    /// ADR-0007): the tracker owns it, and the next pull would undo the edit.
    #[error("{0:?} is the tracker's: change it there")]
    LinkedReadOnly(ItemField),
    /// A pushed edit of an issue assigned to someone else, unconfirmed
    /// (design 5.9).
    #[error("{0:?}: the issue is assigned to someone else; confirm to change it in the tracker")]
    NotMine(ItemField),
}

impl MutationError {
    /// The offending field, if the error is about one.
    pub fn field(&self) -> Option<ItemField> {
        match self {
            MutationError::ReadOnly(field)
            | MutationError::UseSetStatus(field)
            | MutationError::UseArchive(field)
            | MutationError::ParentUnset(field)
            | MutationError::Duplicate(field)
            | MutationError::WrongType { field, .. }
            | MutationError::Invalid { field, .. }
            | MutationError::Unsupported { field, .. }
            | MutationError::LinkedReadOnly(field)
            | MutationError::NotMine(field) => Some(*field),
            MutationError::Deleted | MutationError::Closed => None,
        }
    }
}

/// Applies `op` to `item`. Never touches `revision`. Setting a field to its
/// current value (after normalisation) is not a change. When anything
/// changed, `updated_at` and the staleness signals are maintained without
/// their own [`FieldChange`]s. A `Restore` never fails.
pub fn apply(item: &Item, op: &MutationOp, ctx: &ApplyCtx) -> Result<Applied, MutationError> {
    if item.is_deleted()
        && !matches!(
            op,
            MutationOp::Delete | MutationOp::Undelete | MutationOp::Restore(_)
        )
    {
        return Err(MutationError::Deleted);
    }
    let mut next = item.clone();
    let fields: Vec<ItemField> = match op {
        MutationOp::Update(updates) => {
            let mut fields: Vec<ItemField> = Vec::with_capacity(updates.len());
            for update in updates {
                let field = update.field;
                if fields
                    .iter()
                    .any(|&f| f == field || field.parent() == Some(f) || f.parent() == Some(field))
                {
                    return Err(MutationError::Duplicate(field));
                }
                set_field(&mut next, field, &update.value)?;
                fields.push(field);
            }
            fields
        }
        MutationOp::SetStatus(target) => {
            if item.status() != *target {
                next.set_status_fields(item.status_fields().with_status(*target));
            }
            if !target.is_closed()
                && item
                    .overlay
                    .archived
                    .is_some_and(|a| a.reason == ArchiveReason::AutoDone)
            {
                next.overlay.archived = None;
            }
            let mut fields = STATUS_TRIPLE.to_vec();
            fields.push(ItemField::Archived);
            fields
        }
        MutationOp::Archive(reason) => {
            next.overlay.archived.get_or_insert(Archived {
                at: ctx.now,
                reason: *reason,
            });
            vec![ItemField::Archived]
        }
        MutationOp::SetRecurrence {
            rule,
            series_id,
            today,
        } => {
            set_recurrence(&mut next, rule.as_ref(), *series_id, *today)?;
            vec![ItemField::Recurrence, ItemField::DueDate]
        }
        MutationOp::Unarchive => {
            next.overlay.archived = None;
            vec![ItemField::Archived]
        }
        MutationOp::Delete => {
            next.derived.deleted_at.get_or_insert(ctx.now);
            vec![ItemField::DeletedAt]
        }
        MutationOp::Undelete => {
            next.derived.deleted_at = None;
            vec![ItemField::DeletedAt]
        }
        MutationOp::Restore(units) => return Ok(restore(item, units, ctx)),
    };
    let changes: Vec<FieldChange> = fields
        .into_iter()
        .filter_map(|field| {
            let old = FieldValue::of(item, field)?;
            let new = FieldValue::of(&next, field)?;
            (old != new).then_some(FieldChange { field, old, new })
        })
        .collect();
    if changes.is_empty() {
        return Ok(Applied {
            item: item.clone(),
            changes,
            skipped: Vec::new(),
        });
    }
    // On a linked Item a person changes Overlay fields, and the pushed
    // ones while its instance pushes and its link is whole (ADR-0006,
    // ADR-0007). Sync writes Core; undo restores what it recorded.
    // A field the instance keeps local is the person's alone.
    let local = |f: ItemField| ctx.local.has(item, f);
    // A description not read since it was wiki text (an Item not pulled
    // since migration 0009, ADR-0009) waits for that read: an edit of it
    // would have the wiki as its base and read back as a conflict.
    let unread = |f: ItemField| {
        f == ItemField::Description
            && item
                .remote_link
                .as_ref()
                .is_some_and(|l| l.last_pulled_version.is_none())
    };
    if item.is_linked()
        && matches!(ctx.actor, Actor::User | Actor::Suggestion(_))
        && let Some(c) = changes.iter().find(|c| {
            is_core(c.field)
                && !local(c.field)
                && (!(pushed(c.field) && pushes(item, ctx)) || unread(c.field))
        })
    {
        return Err(MutationError::LinkedReadOnly(c.field));
    }
    // Not theirs (design 5.9): a pushed edit of someone else's issue needs
    // the person's say-so, as it changes the ticket the assignee sees. A
    // local field does not change it.
    if item.is_linked()
        && !item.derived.is_mine
        && !ctx.confirm_not_mine
        && matches!(ctx.actor, Actor::User | Actor::Suggestion(_))
        && let Some(c) = changes.iter().find(|c| is_core(c.field) && !local(c.field))
    {
        return Err(MutationError::NotMine(c.field));
    }
    maintain_derived(item, &mut next, ctx);
    Ok(Applied {
        item: next,
        changes,
        skipped: Vec::new(),
    })
}

/// Whether a person's edit of `item`'s pushed fields goes to the tracker.
fn pushes(item: &Item, ctx: &ApplyCtx) -> bool {
    item.remote_link.as_ref().is_some_and(|l| {
        l.link_state == crate::item::LinkState::Ok && ctx.pushes == Pushes::instance(&l.instance_id)
    })
}

/// A Core field a push sends (ADR-0007): the status (category and
/// resolution kind, through SetStatus) and the title, description (as wiki
/// markup, ADR-0009), priority, labels and due date. The rest stay the
/// tracker's alone.
pub fn pushed(field: ItemField) -> bool {
    use ItemField as F;
    matches!(
        field,
        F::Title
            | F::Description
            | F::Priority
            | F::Labels
            | F::DueDate
            | F::StatusCategory
            | F::ResolutionKind
    )
}

/// A Core field (design 3.2): the tracker's once the Item is linked. The
/// status category and resolution kind are Core; the refinement is not.
pub fn is_core(field: ItemField) -> bool {
    use ItemField as F;
    matches!(
        field,
        F::Title
            | F::Description
            | F::ItemType
            | F::StatusCategory
            | F::ResolutionKind
            | F::Priority
            | F::Assignee
            | F::Labels
            | F::Components
            | F::FixVersions
            | F::DueDate
            | F::ParentId
            | F::StoryPoints
            | F::OriginalEstimate
            | F::RemainingEstimate
    )
}

/// The `SetRecurrence` op on `item`.
fn set_recurrence(
    item: &mut Item,
    rule: Option<&Rule>,
    series_id: Ulid,
    today: Date,
) -> Result<(), MutationError> {
    let Some(rule) = rule else {
        item.overlay.recurrence = None;
        return Ok(());
    };
    if item.status().is_closed() {
        return Err(MutationError::Closed);
    }
    rule.check().map_err(|e| MutationError::Invalid {
        field: ItemField::Recurrence,
        reason: e.reason().to_owned(),
    })?;
    let due = item.core.due_date;
    let occurrence_date = if rule.is_fixed() {
        let first = first_on_or_after(rule, due.unwrap_or(today));
        item.core.due_date = due.or(first);
        first
    } else {
        due
    };
    let series_id = item
        .overlay
        .recurrence
        .as_ref()
        .map_or(series_id, |r| r.series_id);
    item.overlay.recurrence = Some(ItemRecurrence {
        series_id,
        occurrence_date,
        rule: Some(rule.clone()),
    });
    Ok(())
}

/// Applies the units of a `Restore` in order. Only `updated_at` is
/// maintained: an undo is not a user touch, and the staleness signals are
/// restored by their own units instead (design 3.10).
fn restore(item: &Item, units: &[RestoreUnit], ctx: &ApplyCtx) -> Applied {
    let mut next = item.clone();
    let mut changes = Vec::new();
    let mut skipped = Vec::new();
    for unit in units {
        match restore_unit(&next, unit) {
            Ok((after, unit_changes)) => {
                next = after;
                changes.extend(unit_changes);
            }
            Err(reason) => skipped.push(RestoreSkip {
                fields: unit.restores.iter().map(|r| r.field).collect(),
                reason,
            }),
        }
    }
    if changes.is_empty() && next.derived.staleness == item.derived.staleness {
        return Applied {
            item: item.clone(),
            changes,
            skipped,
        };
    }
    next.updated_at = ctx.now;
    Applied {
        item: next,
        changes,
        skipped,
    }
}

/// One [`RestoreUnit`] on `item`: the Item after it and its changes, one per
/// restore that changed a field other than a staleness signal.
fn restore_unit(item: &Item, unit: &RestoreUnit) -> Result<(Item, Vec<FieldChange>), SkipReason> {
    let fields = || unit.restores.iter().map(|r| r.field);
    if item.is_deleted() && !fields().any(|f| f == ItemField::DeletedAt) {
        return Err(SkipReason::ItemDeleted);
    }
    let invalid = |e: MutationError| SkipReason::Invalid(e.to_string());
    let mut next = item.clone();
    let mut changes = Vec::new();
    for FieldRestore {
        field,
        expected,
        value,
    } in &unit.restores
    {
        let field = *field;
        let Some(old) = FieldValue::of(&next, field) else {
            return Err(invalid(MutationError::ReadOnly(field)));
        };
        if !old.matches(expected) {
            return Err(SkipReason::ChangedSince);
        }
        restore_field(&mut next, field, value).map_err(invalid)?;
        let new = FieldValue::of(&next, field).unwrap_or(FieldValue::Cleared);
        if old != new && !STALENESS_SIGNALS.contains(&field) {
            changes.push(FieldChange { field, old, new });
        }
    }
    if fields().any(|f| STATUS_TRIPLE.contains(&f)) && !next.status_fields().is_consistent() {
        return Err(SkipReason::Invalid(
            "a resolution kind is only valid in the done category".to_owned(),
        ));
    }
    Ok((next, changes))
}

/// Writes `value` into `item`'s `field` as a restore does, with no events
/// and no derived upkeep: for the sync engine, which keeps a pushed
/// field's local value over a pull while its push waits (design 5.6).
pub fn write_field(
    item: &mut Item,
    field: ItemField,
    value: &FieldValue,
) -> Result<(), MutationError> {
    restore_field(item, field, value)
}

/// Like [`set_field`], and also writes the fields only `Restore` may write.
fn restore_field(
    item: &mut Item,
    field: ItemField,
    value: &FieldValue,
) -> Result<(), MutationError> {
    use FieldValue as V;
    use ItemField as F;
    let wrong_type = || MutationError::WrongType {
        field,
        got: value.kind(),
    };
    // The store keeps i64 nanoseconds.
    let out_of_range = || MutationError::Invalid {
        field,
        reason: "must be between 1677-09-21T00:12:44Z and 2262-04-11T23:47:16Z".to_owned(),
    };
    let timestamp = || match value {
        V::Timestamp(at) if !timestamp_in_range(*at) => Err(out_of_range()),
        V::Timestamp(at) => Ok(Some(*at)),
        V::Cleared => Ok(None),
        _ => Err(wrong_type()),
    };
    let staleness = &mut item.derived.staleness;
    match (field, value) {
        (F::StatusCategory, V::StatusCategory(category)) => item.core.status_category = *category,
        (F::ResolutionKind, V::ResolutionKind(kind)) => item.core.resolution_kind = Some(*kind),
        (F::ResolutionKind, V::Cleared) => item.core.resolution_kind = None,
        (F::TodoRefinement, V::TodoRefinement(refinement)) => {
            item.overlay.todo_refinement = *refinement;
        }
        (F::Archived, V::Archived(archived)) if !timestamp_in_range(archived.at) => {
            return Err(out_of_range());
        }
        (F::Archived, V::Archived(archived)) => item.overlay.archived = Some(*archived),
        (F::Archived, V::Cleared) => item.overlay.archived = None,
        (F::Recurrence, V::Recurrence(recurrence)) => {
            if let Some(rule) = &recurrence.rule {
                rule.check().map_err(|e| MutationError::Invalid {
                    field,
                    reason: e.reason().to_owned(),
                })?;
            }
            item.overlay.recurrence = Some(recurrence.clone());
        }
        (F::Recurrence, V::Cleared) => item.overlay.recurrence = None,
        (
            F::StatusCategory | F::ResolutionKind | F::TodoRefinement | F::Archived | F::Recurrence,
            _,
        ) => {
            return Err(wrong_type());
        }
        (F::DeletedAt, _) => item.derived.deleted_at = timestamp()?,
        (F::StalenessLastUserTouchAt, _) => staleness.last_user_touch_at = timestamp()?,
        (F::StalenessLastRemoteChangeAt, _) => staleness.last_remote_change_at = timestamp()?,
        (F::StalenessStatusEnteredAt, _) => staleness.status_entered_at = timestamp()?,
        (F::StalenessWaitingSince, _) => staleness.waiting_since = timestamp()?,
        // Derived from the fields above; restores write those instead.
        (F::Status | F::ArchivedAt | F::ArchivedReason, _) => {
            return Err(MutationError::ReadOnly(field));
        }
        _ => return set_field(item, field, value),
    }
    Ok(())
}

/// The derived bookkeeping of a change (design 3.10). Its staleness changes
/// are not [`FieldChange`]s; see there.
fn maintain_derived(before: &Item, after: &mut Item, ctx: &ApplyCtx) {
    let status_changed = before.status() != after.status();
    let waiting = (
        before.overlay.waiting.is_some(),
        after.overlay.waiting.is_some(),
    );
    after.updated_at = ctx.now;
    let staleness = &mut after.derived.staleness;
    if matches!(ctx.actor, Actor::User | Actor::Suggestion(_)) {
        staleness.last_user_touch_at = Some(ctx.now);
    }
    if status_changed {
        staleness.status_entered_at = Some(ctx.now);
    }
    match waiting {
        (false, true) => staleness.waiting_since = Some(ctx.now),
        (true, false) => staleness.waiting_since = None,
        _ => {}
    }
}

/// Validates `value` for `field` and writes it, normalised, into `item`.
fn set_field(item: &mut Item, field: ItemField, value: &FieldValue) -> Result<(), MutationError> {
    use FieldValue as V;
    use ItemField as F;
    let wrong_type = || MutationError::WrongType {
        field,
        got: value.kind(),
    };
    let invalid = |reason: &str| MutationError::Invalid {
        field,
        reason: reason.to_owned(),
    };
    match field {
        F::Title => {
            let V::String(title) = value else {
                return Err(wrong_type());
            };
            let title = title.trim();
            if title.is_empty() {
                return Err(invalid("must not be empty"));
            }
            if title.len() > MAX_CAPTURE_BYTES {
                let limit = MAX_CAPTURE_BYTES / 1024;
                return Err(invalid(&format!("is longer than {limit} KiB")));
            }
            if title.contains(is_line_break) {
                return Err(invalid("must be a single line"));
            }
            item.core.title = title.to_owned();
        }
        F::ItemType => {
            let V::String(item_type) = value else {
                return Err(wrong_type());
            };
            let item_type = item_type.trim();
            if item_type.is_empty() {
                return Err(invalid("must not be empty"));
            }
            item.core.item_type = item_type.to_owned();
        }
        F::Description | F::PrivateNotes => {
            let V::Markdown(text) = value else {
                return Err(wrong_type());
            };
            match field {
                F::Description => item.core.description.clone_from(text),
                _ => item.overlay.private_notes.clone_from(text),
            }
        }
        F::Priority => match value {
            V::Priority(priority) => item.core.priority = *priority,
            V::Cleared => return Err(invalid("no priority is priority none, never cleared")),
            _ => return Err(wrong_type()),
        },
        F::Energy => match value {
            V::Energy(energy) => item.overlay.energy = *energy,
            V::Cleared => return Err(invalid("no energy is energy none, never cleared")),
            _ => return Err(wrong_type()),
        },
        F::LocalPriorityOverride => {
            item.overlay.local_priority_override = match value {
                V::Priority(Priority::None) => {
                    return Err(invalid(
                        "remove the override with cleared, not priority none",
                    ));
                }
                V::Priority(priority) => Some(*priority),
                V::Cleared => None,
                _ => return Err(wrong_type()),
            }
        }
        F::Assignee => {
            item.core.assignee = match value {
                V::Person(PersonRef::Person(id)) => Some(PersonRef::Person(*id)),
                V::Person(PersonRef::FreeText(_)) => {
                    return Err(invalid("free text is only valid for waiting.on"));
                }
                V::Cleared => None,
                _ => return Err(wrong_type()),
            }
        }
        F::Labels => {
            let V::StringSet(labels) = value else {
                return Err(wrong_type());
            };
            if labels
                .iter()
                .any(|l| l.is_empty() || l.contains(|c: char| c.is_whitespace() || c.is_control()))
            {
                return Err(invalid(
                    "labels must be non-empty and contain no whitespace or control characters",
                ));
            }
            item.core.labels = dedup(labels.iter().cloned());
        }
        F::Components | F::FixVersions => {
            if !item.is_linked() {
                return Err(MutationError::Unsupported {
                    field,
                    reason: "a tracker field, and the Item is not linked".to_owned(),
                });
            }
            let V::StringSet(names) = value else {
                return Err(wrong_type());
            };
            if names.iter().any(|n| n.trim().is_empty()) {
                return Err(invalid("names must not be empty"));
            }
            let names = dedup(names.iter().map(|n| n.trim().to_owned()));
            match field {
                F::Components => item.core.components = names,
                _ => item.core.fix_versions = names,
            }
        }
        F::DueDate | F::DeferUntil => {
            let date = match value {
                V::Date(date) => Some(*date),
                V::Cleared => None,
                _ => return Err(wrong_type()),
            };
            match field {
                F::DueDate => item.core.due_date = date,
                _ => item.overlay.defer_until = date,
            }
        }
        F::ParentId => {
            item.core.parent_id = match value {
                V::ItemId(id) if *id == item.id => {
                    return Err(invalid("an Item cannot be its own parent"));
                }
                V::ItemId(id) => Some(*id),
                V::Cleared => None,
                _ => return Err(wrong_type()),
            }
        }
        F::StoryPoints => {
            item.core.story_points = match value {
                V::Number(n) if n.is_finite() && *n >= 0.0 => Some(*n),
                V::Number(_) => return Err(invalid("must be a finite number >= 0")),
                V::Cleared => None,
                _ => return Err(wrong_type()),
            }
        }
        F::OriginalEstimate | F::RemainingEstimate => {
            let estimate = match value {
                V::Duration(d) if d.is_negative() => return Err(invalid("must not be negative")),
                // The store keeps i64 nanoseconds.
                V::Duration(d) if !duration_in_range(*d) => {
                    return Err(invalid("must be shorter than about 292 years"));
                }
                V::Duration(d) => Some(*d),
                V::Cleared => None,
                _ => return Err(wrong_type()),
            };
            match field {
                F::OriginalEstimate => item.core.original_estimate = estimate,
                _ => item.core.remaining_estimate = estimate,
            }
        }
        F::Waiting => {
            item.overlay.waiting = match value {
                V::Waiting(waiting) => Some(waiting_people(waiting)?),
                V::Cleared => None,
                _ => return Err(wrong_type()),
            }
        }
        F::WaitingOn | F::WaitingReason | F::WaitingSince | F::WaitingFollowUpOn => {
            let Some(waiting) = item.overlay.waiting.as_mut() else {
                return Err(MutationError::ParentUnset(field));
            };
            match (field, value) {
                // The first person only; the others stay. One of them made
                // the first swaps places with it, so no one is lost and the
                // change is the first's alone: undo, which sets the old
                // first back, swaps them back.
                (F::WaitingOn, V::Person(on)) => {
                    let on = waiting_on(on)?;
                    if let Some(at) = waiting
                        .others
                        .iter()
                        .position(|p| crate::item::same_person(p, &on))
                    {
                        waiting.others[at] = waiting.on.clone();
                    }
                    waiting.on = on;
                }
                (F::WaitingOn, V::Cleared) => return Err(invalid("clear waiting instead")),
                (F::WaitingReason, V::String(reason)) => waiting.reason.clone_from(reason),
                (F::WaitingSince, V::Date(since)) => waiting.since = *since,
                (F::WaitingFollowUpOn, V::Date(date)) => waiting.follow_up_on = Some(*date),
                (F::WaitingFollowUpOn, V::Cleared) => waiting.follow_up_on = None,
                _ => return Err(wrong_type()),
            }
        }
        F::FocusWeek => {
            item.overlay.focus_week = match value {
                V::IsoWeek(week) if is_iso_week(week) => Some(week.clone()),
                V::IsoWeek(_) => return Err(invalid("must be an ISO week, YYYY-Www")),
                V::Cleared => None,
                _ => return Err(wrong_type()),
            }
        }
        F::Status | F::StatusCategory | F::ResolutionKind | F::TodoRefinement => {
            return Err(MutationError::UseSetStatus(field));
        }
        F::Archived | F::ArchivedAt | F::ArchivedReason => {
            return Err(MutationError::UseArchive(field));
        }
        F::Id
        | F::CreatedVia
        | F::CreatedAt
        | F::UpdatedAt
        | F::Revision
        | F::RemoteLink
        | F::RemoteLinkTrackerKind
        | F::RemoteLinkInstanceId
        | F::RemoteLinkRemoteId
        | F::RemoteLinkKey
        | F::RemoteLinkUrl
        | F::RemoteLinkLastPulledVersion
        | F::RemoteLinkLinkState
        | F::RemoteLinkPinned
        | F::RemoteStatusName
        | F::Reporter
        | F::Sprint
        | F::Resolution
        | F::RemoteCreatedAt
        | F::RemoteUpdatedAt
        | F::Recurrence
        | F::RecurrenceSeriesId
        | F::RecurrenceOccurrenceDate
        | F::RemoteExtras
        | F::EffectivePriority
        | F::IsMine
        | F::PendingFields
        | F::HasConflict
        | F::HasPushFailure
        | F::HasSuggestion
        | F::DescriptionLossy
        | F::DescriptionDirty
        | F::Staleness
        | F::StalenessLastUserTouchAt
        | F::StalenessLastRemoteChangeAt
        | F::StalenessStatusEnteredAt
        | F::StalenessWaitingSince
        | F::Scopes
        | F::DeletedAt
        | F::MergedInto
        | F::IsOverdue => return Err(MutationError::ReadOnly(field)),
    }
    Ok(())
}

/// `waiting` with each person checked as [`waiting_on`] does, and the
/// others without repeats or the first.
fn waiting_people(waiting: &Waiting) -> Result<Waiting, MutationError> {
    let people = waiting
        .people()
        .map(waiting_on)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Waiting::of_people(
        people,
        waiting.reason.clone(),
        waiting.since,
        waiting.follow_up_on,
    )
    .expect("on is always one"))
}

/// A person id, or non-empty free text (stored trimmed).
fn waiting_on(on: &PersonRef) -> Result<PersonRef, MutationError> {
    match on {
        PersonRef::Person(id) => Ok(PersonRef::Person(*id)),
        PersonRef::FreeText(text) if text.trim().is_empty() => Err(MutationError::Invalid {
            field: ItemField::WaitingOn,
            reason: "free text must not be empty".to_owned(),
        }),
        PersonRef::FreeText(text) => Ok(PersonRef::FreeText(text.trim().to_owned())),
    }
}

fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Drops repeats, keeping the first appearance.
fn dedup(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| seen.insert(value.clone()))
        .collect()
}

/// `YYYY-Www` naming a week that exists in that ISO year.
pub(crate) fn is_iso_week(s: &str) -> bool {
    let Some((year, week)) = s.split_once("-W") else {
        return false;
    };
    if year.len() != 4
        || week.len() != 2
        || !year.bytes().chain(week.bytes()).all(|b| b.is_ascii_digit())
    {
        return false;
    }
    match (year.parse(), week.parse()) {
        (Ok(year), Ok(week)) => ISOWeekDate::new(year, week, Weekday::Monday).is_ok(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use jiff::SignedDuration;
    use jiff::civil::date;

    use super::*;
    use crate::item::{CreatedVia, LinkState, RemoteLink};
    use crate::status::{ResolutionKind, StatusCategory, TodoRefinement};

    use FieldValue as V;
    use ItemField as F;

    fn ts(seconds: i64) -> Timestamp {
        Timestamp::from_second(seconds).unwrap()
    }

    fn id(n: u128) -> Ulid {
        Ulid::from(n)
    }

    fn now() -> Timestamp {
        ts(5_000)
    }

    fn ctx(actor: Actor) -> ApplyCtx {
        ApplyCtx {
            now: now(),
            actor,
            pushes: Pushes::None,
            confirm_not_mine: false,
            local: Local::default(),
        }
    }

    fn item() -> Item {
        let mut item = Item::new_capture(id(1), "call dentist".into(), CreatedVia::Tui, ts(1_000));
        item.revision = 7;
        item
    }

    fn linked() -> Item {
        let mut item = item();
        item.remote_link = Some(RemoteLink {
            tracker_kind: "jira".into(),
            instance_id: "work-jira".into(),
            remote_id: "10001".into(),
            key: "PLAT-530".into(),
            url: "https://jira.example.com/browse/PLAT-530".into(),
            last_pulled_version: None,
            link_state: LinkState::Ok,
            pinned: false,
        });
        item
    }

    fn waiting(on: PersonRef) -> Waiting {
        Waiting {
            on,
            reason: "quote".into(),
            since: date(2026, 10, 20),
            follow_up_on: None,
            others: Vec::new(),
        }
    }

    fn waiting_item() -> Item {
        let mut item = item();
        item.overlay.waiting = Some(waiting(PersonRef::FreeText("the vendor".into())));
        item.derived.staleness.waiting_since = Some(ts(900));
        item
    }

    fn run(item: &Item, op: MutationOp) -> Result<Applied, MutationError> {
        apply(item, &op, &ctx(Actor::User))
    }

    fn update(item: &Item, updates: &[(ItemField, FieldValue)]) -> Result<Applied, MutationError> {
        let updates = updates
            .iter()
            .map(|(field, value)| FieldUpdate {
                field: *field,
                value: value.clone(),
            })
            .collect();
        run(item, MutationOp::Update(updates))
    }

    fn set(item: &Item, field: ItemField, value: FieldValue) -> Result<Applied, MutationError> {
        update(item, &[(field, value)])
    }

    fn change(field: ItemField, old: FieldValue, new: FieldValue) -> FieldChange {
        FieldChange { field, old, new }
    }

    fn invalid(field: ItemField, value: FieldValue) {
        match set(&item(), field, value.clone()) {
            Err(MutationError::Invalid { field: f, .. }) if f == field => {}
            other => panic!("{field:?} = {value:?}: {other:?}"),
        }
    }

    const READ_ONLY: &[ItemField] = &[
        F::Id,
        F::CreatedVia,
        F::CreatedAt,
        F::UpdatedAt,
        F::Revision,
        F::RemoteLink,
        F::RemoteLinkTrackerKind,
        F::RemoteLinkInstanceId,
        F::RemoteLinkRemoteId,
        F::RemoteLinkKey,
        F::RemoteLinkUrl,
        F::RemoteLinkLastPulledVersion,
        F::RemoteLinkLinkState,
        F::RemoteLinkPinned,
        F::RemoteStatusName,
        F::Reporter,
        F::Sprint,
        F::Resolution,
        F::RemoteCreatedAt,
        F::RemoteUpdatedAt,
        F::Recurrence,
        F::RecurrenceSeriesId,
        F::RecurrenceOccurrenceDate,
        F::RemoteExtras,
        F::EffectivePriority,
        F::IsMine,
        F::PendingFields,
        F::HasConflict,
        F::HasPushFailure,
        F::HasSuggestion,
        F::DescriptionLossy,
        F::DescriptionDirty,
        F::Staleness,
        F::StalenessLastUserTouchAt,
        F::StalenessLastRemoteChangeAt,
        F::StalenessStatusEnteredAt,
        F::StalenessWaitingSince,
        F::Scopes,
        F::DeletedAt,
        F::MergedInto,
        F::IsOverdue,
    ];
    const SET_STATUS: &[ItemField] = &[
        F::Status,
        F::StatusCategory,
        F::ResolutionKind,
        F::TodoRefinement,
    ];
    const ARCHIVE: &[ItemField] = &[F::Archived, F::ArchivedAt, F::ArchivedReason];
    const WRITABLE: &[ItemField] = &[
        F::Title,
        F::Description,
        F::ItemType,
        F::Priority,
        F::Assignee,
        F::Labels,
        F::Components,
        F::FixVersions,
        F::DueDate,
        F::ParentId,
        F::StoryPoints,
        F::OriginalEstimate,
        F::RemainingEstimate,
        F::Waiting,
        F::DeferUntil,
        F::PrivateNotes,
        F::FocusWeek,
        F::LocalPriorityOverride,
        F::Energy,
        F::WaitingOn,
        F::WaitingReason,
        F::WaitingSince,
        F::WaitingFollowUpOn,
    ];

    #[test]
    fn every_field_is_classified() {
        let classes = [READ_ONLY, SET_STATUS, ARCHIVE, WRITABLE];
        for &field in ItemField::ALL {
            let n = classes.iter().filter(|c| c.contains(&field)).count();
            assert_eq!(n, 1, "{field:?} is in {n} classes");
        }
        assert_eq!(
            classes.iter().map(|c| c.len()).sum::<usize>(),
            ItemField::ALL.len()
        );

        let mut item = linked();
        item.overlay.waiting = Some(waiting(PersonRef::Person(id(2))));
        item.overlay.focus_week = Some("2026-W43".into());
        for &field in ItemField::ALL {
            let value = FieldValue::of(&item, field).unwrap_or(V::Cleared);
            let result = set(&item, field, value);
            if READ_ONLY.contains(&field) {
                assert_eq!(result, Err(MutationError::ReadOnly(field)));
            } else if SET_STATUS.contains(&field) {
                assert_eq!(result, Err(MutationError::UseSetStatus(field)));
            } else if ARCHIVE.contains(&field) {
                assert_eq!(result, Err(MutationError::UseArchive(field)));
            } else {
                // Writable: setting the current value is a no-op.
                let applied = result.unwrap_or_else(|e| panic!("{field:?}: {e}"));
                assert_eq!(applied.changes, [], "{field:?}");
                assert_eq!(applied.item, item, "{field:?}");
            }
        }
    }

    /// The fields `Update` refuses that a `Restore` writes, whole.
    const RESTORE_ONLY: &[ItemField] = &[
        F::StatusCategory,
        F::ResolutionKind,
        F::TodoRefinement,
        F::Archived,
        F::Recurrence,
        F::DeletedAt,
        F::StalenessLastUserTouchAt,
        F::StalenessLastRemoteChangeAt,
        F::StalenessStatusEnteredAt,
        F::StalenessWaitingSince,
    ];

    #[test]
    fn restore_also_writes_the_restore_only_fields() {
        let mut item = linked();
        item.overlay.waiting = Some(waiting(PersonRef::Person(id(2))));
        item.overlay.focus_week = Some("2026-W43".into());
        item.overlay.recurrence = Some(ItemRecurrence {
            series_id: id(5),
            occurrence_date: Some(date(2026, 10, 26)),
            rule: Some(Rule::Daily),
        });
        for &field in ItemField::ALL {
            let Some(value) = FieldValue::of(&item, field) else {
                continue;
            };
            let unit = vec![restore(field, value.clone(), value)];
            let skipped = restore_units(&item, vec![unit]).skipped;
            let restorable = WRITABLE.contains(&field) || RESTORE_ONLY.contains(&field);
            assert_eq!(skipped.is_empty(), restorable, "{field:?}: {skipped:?}");
        }
        for &field in RESTORE_ONLY {
            assert!(!WRITABLE.contains(&field), "{field:?}");
        }
    }

    #[test]
    fn read_only_wins_over_value_type() {
        for &field in READ_ONLY {
            assert_eq!(
                set(&item(), field, V::Bool(true)),
                Err(MutationError::ReadOnly(field))
            );
        }
        assert_eq!(
            set(&item(), F::Status, V::Status(Status::Done)),
            Err(MutationError::UseSetStatus(F::Status))
        );
        assert_eq!(
            set(&item(), F::ArchivedReason, V::Cleared),
            Err(MutationError::UseArchive(F::ArchivedReason))
        );
    }

    #[test]
    fn wrong_types() {
        let rows = [
            (F::Title, V::Markdown("x".into())),
            (F::Title, V::Cleared),
            (F::ItemType, V::Cleared),
            (F::Description, V::String("x".into())),
            (F::PrivateNotes, V::Cleared),
            (F::Priority, V::Uint(1)),
            (F::LocalPriorityOverride, V::String("high".into())),
            (F::Assignee, V::String("dana".into())),
            (F::Labels, V::String("a".into())),
            (F::DueDate, V::Timestamp(now())),
            (F::DeferUntil, V::String("fri".into())),
            (F::ParentId, V::String(id(2).to_string())),
            (F::StoryPoints, V::Uint(3)),
            (F::OriginalEstimate, V::Number(1.0)),
            (F::RemainingEstimate, V::Uint(60)),
            (F::Waiting, V::Person(PersonRef::Person(id(2)))),
            (F::FocusWeek, V::String("2026-W43".into())),
            (F::WaitingOn, V::String("dana".into())),
            (F::WaitingReason, V::Cleared),
            (F::WaitingSince, V::Cleared),
            (F::WaitingFollowUpOn, V::Timestamp(now())),
        ];
        let item = waiting_item();
        for (field, value) in rows {
            assert_eq!(
                set(&item, field, value.clone()),
                Err(MutationError::WrongType {
                    field,
                    got: value.kind()
                }),
                "{field:?}"
            );
        }
        let linked = linked();
        assert_eq!(
            set(&linked, F::Components, V::String("api".into())),
            Err(MutationError::WrongType {
                field: F::Components,
                got: "string"
            })
        );
    }

    #[test]
    fn title_and_item_type_are_trimmed_single_line_text() {
        let applied = set(&item(), F::Title, V::String("  Fix flaky test \t".into())).unwrap();
        assert_eq!(applied.item.core.title, "Fix flaky test");
        assert_eq!(
            applied.changes,
            [change(
                F::Title,
                V::String("call dentist".into()),
                V::String("Fix flaky test".into())
            )]
        );
        for bad in ["", "   ", "a\nb", "a\r\nb", "a\u{2028}b", "a\u{85}b"] {
            invalid(F::Title, V::String(bad.into()));
        }
        // Surrounding line breaks are trimmed away.
        let applied = set(&item(), F::Title, V::String("\nx\n".into())).unwrap();
        assert_eq!(applied.item.core.title, "x");
        // At most 64 KiB of UTF-8, counted after trimming.
        let longest = "é".repeat(MAX_CAPTURE_BYTES / 2);
        let applied = set(&item(), F::Title, V::String(format!(" {longest} "))).unwrap();
        assert_eq!(applied.item.core.title, longest);
        assert_eq!(
            set(&item(), F::Title, V::String(format!("{longest}x"))),
            Err(MutationError::Invalid {
                field: F::Title,
                reason: "is longer than 64 KiB".into()
            })
        );

        let applied = set(&item(), F::ItemType, V::String(" Bug ".into())).unwrap();
        assert_eq!(applied.item.core.item_type, "Bug");
        invalid(F::ItemType, V::String("  ".into()));
    }

    #[test]
    fn markdown_fields_take_any_text() {
        let applied = update(
            &item(),
            &[
                (F::Description, V::Markdown("# Steps\n\n1. a\n".into())),
                (F::PrivateNotes, V::Markdown("  keep spacing  ".into())),
            ],
        )
        .unwrap();
        assert_eq!(applied.item.core.description, "# Steps\n\n1. a\n");
        assert_eq!(applied.item.overlay.private_notes, "  keep spacing  ");
        assert_eq!(applied.changes.len(), 2);

        let applied = set(&applied.item, F::Description, V::Markdown(String::new())).unwrap();
        assert_eq!(applied.item.core.description, "");
    }

    #[test]
    fn priority_and_override() {
        let applied = set(&item(), F::Priority, V::Priority(Priority::High)).unwrap();
        assert_eq!(
            applied.changes,
            [change(
                F::Priority,
                V::Priority(Priority::None),
                V::Priority(Priority::High)
            )]
        );
        let back = set(&applied.item, F::Priority, V::Priority(Priority::None)).unwrap();
        assert_eq!(back.item.core.priority, Priority::None);
        invalid(F::Priority, V::Cleared);

        let applied = set(
            &item(),
            F::LocalPriorityOverride,
            V::Priority(Priority::Lowest),
        )
        .unwrap();
        assert_eq!(
            applied.item.overlay.local_priority_override,
            Some(Priority::Lowest)
        );
        assert_eq!(
            applied.changes,
            [change(
                F::LocalPriorityOverride,
                V::Cleared,
                V::Priority(Priority::Lowest)
            )]
        );
        let cleared = set(&applied.item, F::LocalPriorityOverride, V::Cleared).unwrap();
        assert_eq!(cleared.item.overlay.local_priority_override, None);
        invalid(F::LocalPriorityOverride, V::Priority(Priority::None));
    }

    #[test]
    fn energy_is_a_value_never_cleared() {
        use crate::item::Energy;
        let applied = set(&item(), F::Energy, V::Energy(Energy::Low)).unwrap();
        assert_eq!(applied.item.overlay.energy, Energy::Low);
        assert_eq!(
            applied.changes,
            [change(
                F::Energy,
                V::Energy(Energy::None),
                V::Energy(Energy::Low)
            )]
        );
        let none = set(&applied.item, F::Energy, V::Energy(Energy::None)).unwrap();
        assert_eq!(none.item.overlay.energy, Energy::None);
        invalid(F::Energy, V::Cleared);
        assert!(set(&item(), F::Energy, V::Priority(Priority::High)).is_err());
    }

    #[test]
    fn assignee_is_a_person_or_cleared() {
        let applied = set(&item(), F::Assignee, V::Person(PersonRef::Person(id(2)))).unwrap();
        assert_eq!(applied.item.core.assignee, Some(PersonRef::Person(id(2))));
        let cleared = set(&applied.item, F::Assignee, V::Cleared).unwrap();
        assert_eq!(cleared.item.core.assignee, None);
        invalid(F::Assignee, V::Person(PersonRef::FreeText("dana".into())));
    }

    #[test]
    fn labels_are_validated_and_deduplicated() {
        let labels = |v: &[&str]| V::StringSet(v.iter().map(|&s| s.to_owned()).collect());
        let applied = set(&item(), F::Labels, labels(&["b", "a", "b", "A"])).unwrap();
        assert_eq!(applied.item.core.labels, ["b", "a", "A"]);
        assert_eq!(
            applied.changes,
            [change(F::Labels, labels(&[]), labels(&["b", "a", "A"]))]
        );
        // Equal after deduplication: no change.
        let again = set(&applied.item, F::Labels, labels(&["b", "b", "a", "A"])).unwrap();
        assert_eq!(again.changes, []);
        // Order is significant.
        let reordered = set(&applied.item, F::Labels, labels(&["a", "b", "A"])).unwrap();
        assert_eq!(reordered.changes.len(), 1);
        let cleared = set(&applied.item, F::Labels, labels(&[])).unwrap();
        assert!(cleared.item.core.labels.is_empty());
        for bad in [
            &[""][..],
            &["a b"],
            &["ok", " x"],
            &["tab\t"],
            &["bell\u{7}"],
            &["ok", "\u{1b}[31m"],
            &["del\u{7f}"],
            &["c1\u{85}"],
        ] {
            invalid(F::Labels, labels(bad));
        }
        assert!(set(&item(), F::Labels, labels(&["tiếng", "c++", "#a"])).is_ok());
    }

    #[test]
    fn many_labels_are_deduplicated_in_linear_time() {
        let labels = (0..100_000).map(|i| format!("l{}", i % 50_000)).collect();
        let started = std::time::Instant::now();
        let applied = set(&item(), F::Labels, V::StringSet(labels)).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(applied.item.core.labels.len(), 50_000);
        assert_eq!(applied.item.core.labels[49_999], "l49999");
        assert!(elapsed < std::time::Duration::from_secs(10), "{elapsed:?}");
    }

    #[test]
    fn tracker_set_fields_need_a_link() {
        let names = |v: &[&str]| V::StringSet(v.iter().map(|&s| s.to_owned()).collect());
        // On a linked Item only sync writes them for now (ADR-0006); its
        // values are checked as a person's will be once pushes arrive.
        let set = |item: &Item, field: ItemField, value: FieldValue| {
            if item.is_linked() {
                let ctx = ApplyCtx {
                    now: Timestamp::from_second(10).unwrap(),
                    actor: Actor::Sync,
                    pushes: Pushes::None,
                    confirm_not_mine: false,
                    local: Local::default(),
                };
                apply(
                    item,
                    &MutationOp::Update(vec![FieldUpdate { field, value }]),
                    &ctx,
                )
            } else {
                set(item, field, value)
            }
        };
        for field in [F::Components, F::FixVersions] {
            assert!(matches!(
                set(&item(), field, names(&["api"])),
                Err(MutationError::Unsupported { field: f, .. }) if f == field
            ));
            let applied = set(&linked(), field, names(&[" Backend API ", "web", "web"])).unwrap();
            let want = ["Backend API", "web"];
            match field {
                F::Components => assert_eq!(applied.item.core.components, want),
                _ => assert_eq!(applied.item.core.fix_versions, want),
            }
            assert!(matches!(
                set(&linked(), field, names(&["ok", "  "])),
                Err(MutationError::Invalid { field: f, .. }) if f == field
            ));
        }
    }

    #[test]
    fn dates() {
        for field in [F::DueDate, F::DeferUntil] {
            let applied = set(&item(), field, V::Date(date(2026, 10, 24))).unwrap();
            assert_eq!(
                applied.changes,
                [change(field, V::Cleared, V::Date(date(2026, 10, 24)))]
            );
            let cleared = set(&applied.item, field, V::Cleared).unwrap();
            assert_eq!(
                cleared.changes,
                [change(field, V::Date(date(2026, 10, 24)), V::Cleared)]
            );
            assert_eq!(cleared.item.core.due_date, None);
            assert_eq!(cleared.item.overlay.defer_until, None);
        }
    }

    #[test]
    fn parent_id() {
        let applied = set(&item(), F::ParentId, V::ItemId(id(2))).unwrap();
        assert_eq!(applied.item.core.parent_id, Some(id(2)));
        let cleared = set(&applied.item, F::ParentId, V::Cleared).unwrap();
        assert_eq!(cleared.item.core.parent_id, None);
        invalid(F::ParentId, V::ItemId(id(1)));
    }

    #[test]
    fn story_points_and_estimates() {
        for points in [0.0, 2.5, 13.0] {
            let applied = set(&item(), F::StoryPoints, V::Number(points)).unwrap();
            assert_eq!(applied.item.core.story_points, Some(points));
        }
        for bad in [-1.0, -0.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            invalid(F::StoryPoints, V::Number(bad));
        }
        let mut pointed = item();
        pointed.core.story_points = Some(3.0);
        let cleared = set(&pointed, F::StoryPoints, V::Cleared).unwrap();
        assert_eq!(
            cleared.changes,
            [change(F::StoryPoints, V::Number(3.0), V::Cleared)]
        );

        for field in [F::OriginalEstimate, F::RemainingEstimate] {
            let hours = SignedDuration::from_hours(4);
            let applied = set(&item(), field, V::Duration(hours)).unwrap();
            assert_eq!(
                applied.changes,
                [change(field, V::Cleared, V::Duration(hours))]
            );
            assert!(set(&item(), field, V::Duration(SignedDuration::ZERO)).is_ok());
            assert!(set(&applied.item, field, V::Cleared).is_ok());
            invalid(field, V::Duration(SignedDuration::from_secs(-1)));
            // The store keeps i64 nanoseconds, about 292 years.
            let longest = SignedDuration::from_nanos(i64::MAX);
            assert!(set(&item(), field, V::Duration(longest)).is_ok());
            let next = longest + SignedDuration::from_nanos(1);
            invalid(field, V::Duration(next));
            invalid(field, V::Duration(SignedDuration::from_hours(300 * 8766)));
        }
    }

    #[test]
    fn focus_week() {
        for week in ["2026-W43", "2026-W01", "2026-W53", "2020-W53"] {
            let applied = set(&item(), F::FocusWeek, V::IsoWeek(week.into())).unwrap();
            assert_eq!(applied.item.overlay.focus_week.as_deref(), Some(week));
        }
        for bad in [
            "2025-W53",
            "2026-W00",
            "2026-W54",
            "2026-W1",
            "2026-W001",
            "2026-w43",
            "26-W43",
            "2026W43",
            "2026-43",
            "2026-W4x",
            "+202-W43",
            "2026-W43 ",
            "",
        ] {
            invalid(F::FocusWeek, V::IsoWeek(bad.into()));
        }
        let mut focused = item();
        focused.overlay.focus_week = Some("2026-W43".into());
        let cleared = set(&focused, F::FocusWeek, V::Cleared).unwrap();
        assert_eq!(cleared.item.overlay.focus_week, None);
    }

    #[test]
    fn whole_waiting() {
        let set_to = waiting(PersonRef::FreeText("  the vendor  ".into()));
        let applied = set(&item(), F::Waiting, V::Waiting(set_to)).unwrap();
        let stored = applied.item.overlay.waiting.clone().unwrap();
        assert_eq!(stored.on, PersonRef::FreeText("the vendor".into()));
        assert_eq!(
            applied.changes,
            [change(F::Waiting, V::Cleared, V::Waiting(stored.clone()))]
        );
        let cleared = set(&applied.item, F::Waiting, V::Cleared).unwrap();
        assert_eq!(
            cleared.changes,
            [change(F::Waiting, V::Waiting(stored), V::Cleared)]
        );
        assert!(
            set(
                &item(),
                F::Waiting,
                V::Waiting(waiting(PersonRef::Person(id(2))))
            )
            .is_ok()
        );
        assert!(matches!(
            set(
                &item(),
                F::Waiting,
                V::Waiting(waiting(PersonRef::FreeText(" ".into())))
            ),
            Err(MutationError::Invalid {
                field: F::WaitingOn,
                ..
            })
        ));
    }

    #[test]
    fn waiting_on_several() {
        // M15 follow-up: each person checked and trimmed, the first not
        // among the others, none twice.
        let mut set_to = waiting(PersonRef::FreeText(" Dana ".into()));
        set_to.others = vec![
            PersonRef::FreeText("dana".into()),
            PersonRef::Person(id(2)),
            PersonRef::FreeText(" Lee".into()),
            PersonRef::Person(id(2)),
        ];
        let applied = set(&item(), F::Waiting, V::Waiting(set_to.clone())).unwrap();
        let w = applied.item.overlay.waiting.clone().unwrap();
        assert_eq!(w.on, PersonRef::FreeText("Dana".into()));
        assert_eq!(
            w.others,
            [PersonRef::Person(id(2)), PersonRef::FreeText("Lee".into())]
        );
        set_to.others.push(PersonRef::FreeText(" ".into()));
        assert!(matches!(
            set(&item(), F::Waiting, V::Waiting(set_to)),
            Err(MutationError::Invalid {
                field: F::WaitingOn,
                ..
            })
        ));
        // waiting.on replaces the first only; one of the others made the
        // first swaps places with it (review: else undo lost them).
        let swapped = set(
            &applied.item,
            F::WaitingOn,
            V::Person(PersonRef::Person(id(2))),
        )
        .unwrap();
        let w = swapped.item.overlay.waiting.clone().unwrap();
        assert_eq!(w.on, PersonRef::Person(id(2)));
        assert_eq!(
            w.others,
            [
                PersonRef::FreeText("Dana".into()),
                PersonRef::FreeText("Lee".into())
            ]
        );
        // Setting the old first back is the old waiting again.
        let back = set(
            &swapped.item,
            F::WaitingOn,
            V::Person(PersonRef::FreeText("Dana".into())),
        )
        .unwrap();
        assert_eq!(back.item.overlay.waiting, applied.item.overlay.waiting);
    }

    #[test]
    fn nested_waiting() {
        let item = waiting_item();
        let applied = set(&item, F::WaitingReason, V::String("contract".into())).unwrap();
        assert_eq!(
            applied.changes,
            [change(
                F::WaitingReason,
                V::String("quote".into()),
                V::String("contract".into())
            )]
        );
        let applied = set(&item, F::WaitingOn, V::Person(PersonRef::Person(id(3)))).unwrap();
        assert_eq!(
            applied.item.overlay.waiting.as_ref().unwrap().on,
            PersonRef::Person(id(3))
        );
        let applied = set(
            &item,
            F::WaitingOn,
            V::Person(PersonRef::FreeText(" dana ".into())),
        )
        .unwrap();
        assert_eq!(
            applied.changes,
            [change(
                F::WaitingOn,
                V::Person(PersonRef::FreeText("the vendor".into())),
                V::Person(PersonRef::FreeText("dana".into()))
            )]
        );
        let applied = set(&item, F::WaitingSince, V::Date(date(2026, 10, 1))).unwrap();
        assert_eq!(
            applied.item.overlay.waiting.as_ref().unwrap().since,
            date(2026, 10, 1)
        );
        let applied = set(&item, F::WaitingFollowUpOn, V::Date(date(2026, 10, 30))).unwrap();
        assert_eq!(
            applied.changes,
            [change(
                F::WaitingFollowUpOn,
                V::Cleared,
                V::Date(date(2026, 10, 30))
            )]
        );
        let cleared = set(&applied.item, F::WaitingFollowUpOn, V::Cleared).unwrap();
        assert_eq!(cleared.item.overlay.waiting, item.overlay.waiting);

        assert!(matches!(
            set(&item, F::WaitingOn, V::Cleared),
            Err(MutationError::Invalid {
                field: F::WaitingOn,
                ..
            })
        ));
        assert!(matches!(
            set(
                &item,
                F::WaitingOn,
                V::Person(PersonRef::FreeText("".into()))
            ),
            Err(MutationError::Invalid {
                field: F::WaitingOn,
                ..
            })
        ));
    }

    #[test]
    fn nested_waiting_needs_waiting() {
        let rows = [
            (F::WaitingOn, V::Person(PersonRef::Person(id(2)))),
            (F::WaitingReason, V::String("x".into())),
            (F::WaitingSince, V::Date(date(2026, 10, 1))),
            (F::WaitingFollowUpOn, V::Cleared),
        ];
        for (field, value) in rows {
            assert_eq!(
                set(&item(), field, value),
                Err(MutationError::ParentUnset(field))
            );
        }
    }

    #[test]
    fn duplicates() {
        let title = |s: &str| V::String(s.into());
        assert_eq!(
            update(&item(), &[(F::Title, title("a")), (F::Title, title("b"))]),
            Err(MutationError::Duplicate(F::Title))
        );
        let item = waiting_item();
        let whole = V::Waiting(item.overlay.waiting.clone().unwrap());
        assert_eq!(
            update(
                &item,
                &[(F::Waiting, whole.clone()), (F::WaitingReason, title("x"))]
            ),
            Err(MutationError::Duplicate(F::WaitingReason))
        );
        assert_eq!(
            update(
                &item,
                &[(F::WaitingReason, title("x")), (F::Waiting, whole)]
            ),
            Err(MutationError::Duplicate(F::Waiting))
        );
        let applied = update(
            &item,
            &[
                (F::WaitingReason, title("x")),
                (F::WaitingFollowUpOn, V::Date(date(2026, 11, 1))),
            ],
        )
        .unwrap();
        assert_eq!(applied.changes.len(), 2);
    }

    #[test]
    fn update_records_changes_in_order_and_skips_unchanged_fields() {
        let applied = update(
            &item(),
            &[
                (F::DueDate, V::Date(date(2026, 10, 24))),
                (F::Title, V::String("call dentist".into())),
                (F::Priority, V::Priority(Priority::Medium)),
            ],
        )
        .unwrap();
        assert_eq!(
            applied.changes,
            [
                change(F::DueDate, V::Cleared, V::Date(date(2026, 10, 24))),
                change(
                    F::Priority,
                    V::Priority(Priority::None),
                    V::Priority(Priority::Medium)
                ),
            ]
        );
        assert_eq!(applied.item.revision, 7);
        assert_eq!(
            run(&item(), MutationOp::Update(vec![])).unwrap().changes,
            []
        );
    }

    #[test]
    fn a_failing_update_fails_whole() {
        assert!(matches!(
            update(
                &item(),
                &[
                    (F::Title, V::String("ok".into())),
                    (F::StoryPoints, V::Number(-1.0)),
                ],
            ),
            Err(MutationError::Invalid {
                field: F::StoryPoints,
                ..
            })
        ));
    }

    #[test]
    fn no_op_returns_the_item_unchanged() {
        let item = waiting_item();
        let ops = [
            MutationOp::Update(vec![FieldUpdate {
                field: F::Title,
                value: V::String(" call dentist ".into()),
            }]),
            MutationOp::SetStatus(Status::Inbox),
            MutationOp::Unarchive,
            MutationOp::Undelete,
            MutationOp::Restore(vec![]),
            MutationOp::Restore(vec![RestoreUnit {
                restores: vec![restore(
                    F::Title,
                    V::String("call dentist".into()),
                    V::String("call dentist".into()),
                )],
            }]),
        ];
        for op in ops {
            let applied = apply(&item, &op, &ctx(Actor::User)).unwrap();
            assert_eq!(applied.changes, [], "{op:?}");
            assert_eq!(applied.item, item, "{op:?}");
        }
    }

    #[test]
    fn status_transitions() {
        use ResolutionKind as R;
        use StatusCategory as C;
        use TodoRefinement as T;
        let mut item = item();
        let mut step = |target: Status, want: Vec<FieldChange>| {
            let applied = run(&item, MutationOp::SetStatus(target)).unwrap();
            assert_eq!(applied.changes, want, "-> {target:?}");
            assert_eq!(applied.item.status(), target);
            item = applied.item;
        };
        step(
            Status::Next,
            vec![change(
                F::TodoRefinement,
                V::TodoRefinement(T::Inbox),
                V::TodoRefinement(T::Next),
            )],
        );
        step(
            Status::InProgress,
            vec![change(
                F::StatusCategory,
                V::StatusCategory(C::Todo),
                V::StatusCategory(C::InProgress),
            )],
        );
        step(
            Status::Done,
            vec![
                change(
                    F::StatusCategory,
                    V::StatusCategory(C::InProgress),
                    V::StatusCategory(C::Done),
                ),
                change(F::ResolutionKind, V::Cleared, V::ResolutionKind(R::Done)),
            ],
        );
        step(
            Status::Cancelled,
            vec![change(
                F::ResolutionKind,
                V::ResolutionKind(R::Done),
                V::ResolutionKind(R::Cancelled),
            )],
        );
        step(Status::Cancelled, vec![]);
        step(
            Status::Someday,
            vec![
                change(
                    F::StatusCategory,
                    V::StatusCategory(C::Done),
                    V::StatusCategory(C::Todo),
                ),
                change(
                    F::ResolutionKind,
                    V::ResolutionKind(R::Cancelled),
                    V::Cleared,
                ),
                change(
                    F::TodoRefinement,
                    V::TodoRefinement(T::Next),
                    V::TodoRefinement(T::Someday),
                ),
            ],
        );
        step(
            Status::InProgress,
            vec![change(
                F::StatusCategory,
                V::StatusCategory(C::Todo),
                V::StatusCategory(C::InProgress),
            )],
        );
        // The refinement is retained outside todo.
        assert_eq!(item.overlay.todo_refinement, T::Someday);
    }

    #[test]
    fn archive_and_unarchive() {
        let applied = run(&item(), MutationOp::Archive(ArchiveReason::User)).unwrap();
        let archived = Archived {
            at: now(),
            reason: ArchiveReason::User,
        };
        assert_eq!(applied.item.overlay.archived, Some(archived));
        assert_eq!(
            applied.changes,
            [change(F::Archived, V::Cleared, V::Archived(archived))]
        );
        let again = run(&applied.item, MutationOp::Archive(ArchiveReason::User)).unwrap();
        assert_eq!(again.changes, []);
        assert_eq!(again.item, applied.item);

        let mut left_scope = item();
        left_scope.overlay.archived = Some(Archived {
            at: ts(100),
            reason: ArchiveReason::LeftScope,
        });
        assert_eq!(
            run(&left_scope, MutationOp::Archive(ArchiveReason::User))
                .unwrap()
                .changes,
            []
        );

        let unarchived = run(&applied.item, MutationOp::Unarchive).unwrap();
        assert_eq!(unarchived.item.overlay.archived, None);
        assert_eq!(
            unarchived.changes,
            [change(F::Archived, V::Archived(archived), V::Cleared)]
        );
        assert_eq!(
            run(&unarchived.item, MutationOp::Unarchive)
                .unwrap()
                .changes,
            []
        );
    }

    #[test]
    fn archive_keeps_its_reason() {
        for reason in [ArchiveReason::User, ArchiveReason::AutoDone] {
            let applied = run(&item(), MutationOp::Archive(reason)).unwrap();
            assert_eq!(
                applied.item.overlay.archived,
                Some(Archived { at: now(), reason })
            );
            // An archived Item keeps its archive, whatever the reason.
            let other = match reason {
                ArchiveReason::User => ArchiveReason::AutoDone,
                _ => ArchiveReason::User,
            };
            let again = run(&applied.item, MutationOp::Archive(other)).unwrap();
            assert_eq!(again.changes, []);
        }
    }

    #[test]
    fn reopening_clears_only_an_auto_done_archive() {
        let mut done = item();
        done.set_status_fields(done.status_fields().with_status(Status::Done));
        let auto_done = Archived {
            at: ts(100),
            reason: ArchiveReason::AutoDone,
        };
        done.overlay.archived = Some(auto_done);
        for open in [
            Status::Inbox,
            Status::Next,
            Status::Someday,
            Status::InProgress,
        ] {
            let applied = run(&done, MutationOp::SetStatus(open)).unwrap();
            assert_eq!(applied.item.status(), open);
            assert_eq!(applied.item.overlay.archived, None, "{open:?}");
            assert_eq!(
                applied.changes.last(),
                Some(&change(F::Archived, V::Archived(auto_done), V::Cleared)),
                "{open:?}"
            );
        }
        // Closing again, or staying closed, keeps it.
        let cancelled = run(&done, MutationOp::SetStatus(Status::Cancelled)).unwrap();
        assert_eq!(cancelled.item.overlay.archived, Some(auto_done));
        let same = run(&done, MutationOp::SetStatus(Status::Done)).unwrap();
        assert_eq!(same.changes, []);
        // Another reason is the user's (or the tracker's) choice.
        for reason in [
            ArchiveReason::User,
            ArchiveReason::LeftScope,
            ArchiveReason::RemoteUnavailable,
        ] {
            let mut item = done.clone();
            item.overlay.archived = Some(Archived {
                at: ts(100),
                reason,
            });
            let applied = run(&item, MutationOp::SetStatus(Status::Next)).unwrap();
            assert_eq!(applied.item.overlay.archived, item.overlay.archived);
            assert_eq!(applied.changes.len(), 3, "{reason:?}");
        }
        // An open Item archived auto_done (a stale archive) heals too.
        let mut open = item();
        open.overlay.archived = Some(auto_done);
        let applied = run(&open, MutationOp::SetStatus(Status::Inbox)).unwrap();
        assert_eq!(applied.item.overlay.archived, None);
        assert_eq!(
            applied.changes,
            [change(F::Archived, V::Archived(auto_done), V::Cleared)]
        );
    }

    // ---- SetRecurrence ------------------------------------------------------

    /// A Thursday.
    const TODAY: Date = date(2026, 10, 22);

    fn set_recurrence(item: &Item, rule: Option<Rule>) -> Result<Applied, MutationError> {
        run(
            item,
            MutationOp::SetRecurrence {
                rule,
                series_id: id(50),
                today: TODAY,
            },
        )
    }

    fn mondays() -> Rule {
        Rule::Weekly {
            days: vec![crate::recurrence::Weekday::Monday],
        }
    }

    fn recurrence(series: u128, occurrence_date: Option<Date>, rule: Rule) -> ItemRecurrence {
        ItemRecurrence {
            series_id: id(series),
            occurrence_date,
            rule: Some(rule),
        }
    }

    #[test]
    fn a_fixed_rule_starts_a_series_on_its_first_date() {
        // No due date: the first Monday on or after today, which becomes
        // the due date.
        let monday = date(2026, 10, 26);
        let applied = set_recurrence(&item(), Some(mondays())).unwrap();
        let want = recurrence(50, Some(monday), mondays());
        assert_eq!(applied.item.overlay.recurrence, Some(want.clone()));
        assert_eq!(applied.item.core.due_date, Some(monday));
        assert_eq!(
            applied.changes,
            [
                change(F::Recurrence, V::Cleared, V::Recurrence(want)),
                change(F::DueDate, V::Cleared, V::Date(monday)),
            ]
        );
        assert_eq!(applied.item.updated_at, now());
        assert_eq!(
            applied.item.derived.staleness.last_user_touch_at,
            Some(now())
        );

        // A due date is kept, and the slot is the first date on or after it.
        let mut due = item();
        due.core.due_date = Some(date(2026, 11, 4));
        let applied = set_recurrence(&due, Some(mondays())).unwrap();
        assert_eq!(applied.item.core.due_date, Some(date(2026, 11, 4)));
        let recurrence = applied.item.overlay.recurrence.unwrap();
        assert_eq!(recurrence.occurrence_date, Some(date(2026, 11, 9)));
        assert_eq!(applied.changes.len(), 1);

        // A past due date: the slot is on or after it, not today.
        due.core.due_date = Some(date(2026, 10, 1));
        let applied = set_recurrence(&due, Some(Rule::Daily)).unwrap();
        let recurrence = applied.item.overlay.recurrence.unwrap();
        assert_eq!(recurrence.occurrence_date, Some(date(2026, 10, 1)));
        assert_eq!(applied.item.core.due_date, Some(date(2026, 10, 1)));
    }

    #[test]
    fn an_after_completion_rule_takes_the_due_date_as_its_slot() {
        let three_days = Rule::AfterCompletion { days: 3 };
        let applied = set_recurrence(&item(), Some(three_days.clone())).unwrap();
        assert_eq!(
            applied.item.overlay.recurrence,
            Some(recurrence(50, None, three_days.clone()))
        );
        assert_eq!(applied.item.core.due_date, None);
        assert_eq!(applied.changes.len(), 1);

        let mut due = item();
        due.core.due_date = Some(date(2026, 11, 4));
        let applied = set_recurrence(&due, Some(three_days.clone())).unwrap();
        assert_eq!(
            applied.item.overlay.recurrence,
            Some(recurrence(50, Some(date(2026, 11, 4)), three_days))
        );
        assert_eq!(applied.item.core.due_date, Some(date(2026, 11, 4)));
    }

    #[test]
    fn a_new_rule_keeps_the_series() {
        let mut recurring = item();
        recurring.core.due_date = Some(date(2026, 10, 26));
        recurring.overlay.recurrence = Some(recurrence(7, Some(date(2026, 10, 26)), mondays()));
        let applied = set_recurrence(&recurring, Some(Rule::Monthly { day: 30 })).unwrap();
        assert_eq!(
            applied.item.overlay.recurrence,
            Some(recurrence(
                7,
                Some(date(2026, 10, 30)),
                Rule::Monthly { day: 30 }
            ))
        );
        assert_eq!(applied.item.core.due_date, Some(date(2026, 10, 26)));

        // The same rule again changes nothing.
        let same = set_recurrence(&recurring, Some(mondays())).unwrap();
        assert_eq!(same.changes, []);
        assert_eq!(same.item, recurring);

        // A legacy instance without a rule gets one, in its series.
        let mut legacy = item();
        legacy.overlay.recurrence = Some(ItemRecurrence {
            series_id: id(8),
            occurrence_date: None,
            rule: None,
        });
        let applied = set_recurrence(&legacy, Some(Rule::Daily)).unwrap();
        assert_eq!(
            applied.item.overlay.recurrence,
            Some(recurrence(8, Some(TODAY), Rule::Daily))
        );
    }

    #[test]
    fn no_rule_ends_the_series() {
        let mut recurring = item();
        recurring.core.due_date = Some(date(2026, 10, 26));
        let was = recurrence(7, Some(date(2026, 10, 26)), mondays());
        recurring.overlay.recurrence = Some(was.clone());
        let applied = set_recurrence(&recurring, None).unwrap();
        assert_eq!(applied.item.overlay.recurrence, None);
        // The due date stays.
        assert_eq!(applied.item.core.due_date, Some(date(2026, 10, 26)));
        assert_eq!(
            applied.changes,
            [change(F::Recurrence, V::Recurrence(was), V::Cleared)]
        );
        let none = set_recurrence(&item(), None).unwrap();
        assert_eq!(none.changes, []);
    }

    #[test]
    fn a_rule_on_a_closed_item_needs_it_reopened() {
        for closed in [Status::Done, Status::Cancelled] {
            let mut item = item();
            item.set_status_fields(item.status_fields().with_status(closed));
            assert_eq!(
                set_recurrence(&item, Some(Rule::Daily)),
                Err(MutationError::Closed),
                "{closed:?}"
            );
            // Clearing is allowed.
            item.overlay.recurrence = Some(recurrence(7, None, Rule::Daily));
            let applied = set_recurrence(&item, None).unwrap();
            assert_eq!(applied.item.overlay.recurrence, None, "{closed:?}");
        }
        let mut deleted = item();
        deleted.derived.deleted_at = Some(ts(10));
        assert_eq!(set_recurrence(&deleted, None), Err(MutationError::Deleted));
        assert_eq!(MutationError::Closed.field(), None);
        assert_eq!(
            MutationError::Closed.to_string(),
            "the Item is done or cancelled: reopen it first"
        );
    }

    #[test]
    fn a_broken_rule_is_invalid() {
        let rows = [
            (
                Rule::Weekly { days: vec![] },
                "a weekly rule needs at least one day",
            ),
            (
                Rule::Monthly { day: 0 },
                "the day of the month must be 1 to 31",
            ),
            (
                Rule::AfterCompletion { days: 4000 },
                "after completion must be 1 to 3650 days",
            ),
        ];
        for (rule, reason) in rows {
            let want = Err(MutationError::Invalid {
                field: F::Recurrence,
                reason: reason.into(),
            });
            assert_eq!(set_recurrence(&item(), Some(rule.clone())), want);
            let unit = vec![restore(
                F::Recurrence,
                V::Cleared,
                V::Recurrence(recurrence(7, None, rule)),
            )];
            let skipped = restore_units(&item(), vec![unit]).skipped;
            assert_eq!(
                skipped,
                [skip(
                    &[F::Recurrence],
                    SkipReason::Invalid(format!("Recurrence: {reason}"))
                )]
            );
        }
    }

    #[test]
    fn restore_writes_recurrence_whole() {
        let was = recurrence(7, Some(date(2026, 10, 26)), mondays());
        let applied = restore_units(
            &item(),
            vec![vec![restore(
                F::Recurrence,
                V::Cleared,
                V::Recurrence(was.clone()),
            )]],
        );
        assert_eq!(applied.skipped, []);
        assert_eq!(applied.item.overlay.recurrence, Some(was.clone()));
        let back = restore_units(
            &applied.item,
            vec![vec![restore(
                F::Recurrence,
                V::Recurrence(was.clone()),
                V::Cleared,
            )]],
        );
        assert_eq!(back.item.overlay.recurrence, None);
        // A legacy value without a rule restores too.
        let legacy = ItemRecurrence { rule: None, ..was };
        let applied = restore_units(
            &item(),
            vec![vec![restore(
                F::Recurrence,
                V::Cleared,
                V::Recurrence(legacy.clone()),
            )]],
        );
        assert_eq!(applied.item.overlay.recurrence, Some(legacy));
        // Nested fields stay read-only.
        let unit = vec![restore(F::RecurrenceOccurrenceDate, V::Cleared, V::Cleared)];
        assert_eq!(
            restore_units(&item(), vec![unit]).skipped,
            [skip(
                &[F::RecurrenceOccurrenceDate],
                SkipReason::Invalid("RecurrenceOccurrenceDate is read-only".into())
            )]
        );
        let unit = vec![restore(F::Recurrence, V::Cleared, V::Date(TODAY))];
        assert_eq!(
            restore_units(&item(), vec![unit]).skipped,
            [skip(
                &[F::Recurrence],
                SkipReason::Invalid("Recurrence does not take a date value".into())
            )]
        );
    }

    #[test]
    fn delete_and_undelete() {
        let deleted = run(&item(), MutationOp::Delete).unwrap();
        assert_eq!(deleted.item.derived.deleted_at, Some(now()));
        assert_eq!(
            deleted.changes,
            [change(F::DeletedAt, V::Cleared, V::Timestamp(now()))]
        );
        let again = apply(
            &deleted.item,
            &MutationOp::Delete,
            &ApplyCtx {
                now: ts(9_000),
                actor: Actor::User,
                pushes: Pushes::None,
                confirm_not_mine: false,
                local: Local::default(),
            },
        )
        .unwrap();
        assert_eq!(again.changes, []);
        assert_eq!(again.item, deleted.item);

        let rejected = [
            MutationOp::Update(vec![FieldUpdate {
                field: F::Title,
                value: V::String("x".into()),
            }]),
            MutationOp::Update(vec![]),
            MutationOp::SetStatus(Status::Done),
            MutationOp::Archive(ArchiveReason::User),
            MutationOp::Unarchive,
        ];
        for op in rejected {
            assert_eq!(
                run(&deleted.item, op.clone()),
                Err(MutationError::Deleted),
                "{op:?}"
            );
        }

        let undeleted = run(&deleted.item, MutationOp::Undelete).unwrap();
        assert_eq!(undeleted.item.derived.deleted_at, None);
        assert_eq!(
            undeleted.changes,
            [change(F::DeletedAt, V::Timestamp(now()), V::Cleared)]
        );
        assert_eq!(
            run(&undeleted.item, MutationOp::Undelete).unwrap().changes,
            []
        );
    }

    #[test]
    fn bookkeeping_per_actor() {
        let actors = [
            (Actor::User, true),
            (Actor::Suggestion(id(9)), true),
            (Actor::Sync, false),
            (Actor::System, false),
        ];
        for (actor, touches) in actors {
            let before = item();
            let op = MutationOp::Update(vec![FieldUpdate {
                field: F::Title,
                value: V::String("x".into()),
            }]);
            let after = apply(&before, &op, &ctx(actor)).unwrap().item;
            assert_eq!(after.updated_at, now(), "{actor:?}");
            assert_eq!(after.revision, before.revision);
            let staleness = after.derived.staleness;
            let touched = touches.then_some(now());
            assert_eq!(staleness.last_user_touch_at, touched, "{actor:?}");
            assert_eq!(staleness.status_entered_at, None, "{actor:?}");
            assert_eq!(staleness.waiting_since, None, "{actor:?}");

            for op in [
                MutationOp::SetStatus(Status::Next),
                MutationOp::Archive(ArchiveReason::User),
                MutationOp::Delete,
            ] {
                let after = apply(&before, &op, &ctx(actor)).unwrap().item;
                assert_eq!(after.updated_at, now(), "{op:?}");
                assert_eq!(
                    after.derived.staleness.last_user_touch_at, touched,
                    "{op:?}"
                );
            }
        }
    }

    #[test]
    fn status_entered_at_follows_the_derived_status() {
        let applied = run(&item(), MutationOp::SetStatus(Status::Next)).unwrap();
        assert_eq!(
            applied.item.derived.staleness.status_entered_at,
            Some(now())
        );
        let mut item = item();
        item.derived.staleness.status_entered_at = Some(ts(10));
        let archived = run(&item, MutationOp::Archive(ArchiveReason::User)).unwrap();
        assert_eq!(
            archived.item.derived.staleness.status_entered_at,
            Some(ts(10))
        );
    }

    #[test]
    fn waiting_since_follows_waiting() {
        let set_to = V::Waiting(waiting(PersonRef::Person(id(2))));
        let applied = set(&item(), F::Waiting, set_to.clone()).unwrap();
        assert_eq!(applied.item.derived.staleness.waiting_since, Some(now()));

        let item = waiting_item();
        let replaced = set(&item, F::Waiting, set_to).unwrap();
        assert_eq!(replaced.changes.len(), 1);
        assert_eq!(replaced.item.derived.staleness.waiting_since, Some(ts(900)));
        let nested = set(&item, F::WaitingReason, V::String("x".into())).unwrap();
        assert_eq!(nested.item.derived.staleness.waiting_since, Some(ts(900)));
        let cleared = set(&item, F::Waiting, V::Cleared).unwrap();
        assert_eq!(cleared.item.derived.staleness.waiting_since, None);
    }

    // ---- Restore -----------------------------------------------------------

    fn restore(field: ItemField, expected: FieldValue, value: FieldValue) -> FieldRestore {
        FieldRestore {
            field,
            expected,
            value,
        }
    }

    fn restore_units(item: &Item, units: Vec<Vec<FieldRestore>>) -> Applied {
        let units = units
            .into_iter()
            .map(|restores| RestoreUnit { restores })
            .collect();
        apply(item, &MutationOp::Restore(units), &ctx(Actor::User)).unwrap()
    }

    fn skip(fields: &[ItemField], reason: SkipReason) -> RestoreSkip {
        RestoreSkip {
            fields: fields.to_vec(),
            reason,
        }
    }

    fn deleted_item() -> Item {
        let mut item = item();
        item.derived.deleted_at = Some(ts(200));
        item.derived.staleness.last_user_touch_at = Some(ts(200));
        item
    }

    #[test]
    fn restore_units_are_all_or_nothing_and_later_units_still_run() {
        let title = |s: &str| V::String(s.into());
        let applied = restore_units(
            &item(),
            vec![
                vec![
                    restore(F::Title, title("call dentist"), title("x")),
                    restore(
                        F::Priority,
                        V::Priority(Priority::High),
                        V::Priority(Priority::Low),
                    ),
                ],
                vec![restore(
                    F::Priority,
                    V::Priority(Priority::None),
                    V::Priority(Priority::Medium),
                )],
            ],
        );
        assert_eq!(
            applied.skipped,
            [skip(&[F::Title, F::Priority], SkipReason::ChangedSince)]
        );
        assert_eq!(applied.item.core.title, "call dentist");
        assert_eq!(
            applied.changes,
            [change(
                F::Priority,
                V::Priority(Priority::None),
                V::Priority(Priority::Medium)
            )]
        );
    }

    #[test]
    fn restore_skip_reasons() {
        use StatusCategory as C;
        let title = |s: &str| V::String(s.into());
        let invalid = |reason: &str| SkipReason::Invalid(reason.to_owned());
        let rows: Vec<(Item, FieldRestore, SkipReason)> = vec![
            (
                item(),
                restore(F::Title, title("other"), title("x")),
                SkipReason::ChangedSince,
            ),
            (
                deleted_item(),
                restore(F::Title, title("call dentist"), title("x")),
                SkipReason::ItemDeleted,
            ),
            (
                deleted_item(),
                restore(F::Archived, V::Cleared, V::Cleared),
                SkipReason::ItemDeleted,
            ),
            (
                item(),
                restore(F::Title, title("call dentist"), title("a\nb")),
                invalid("Title: must be a single line"),
            ),
            (
                item(),
                restore(
                    F::Title,
                    title("call dentist"),
                    title(&"x".repeat(MAX_CAPTURE_BYTES + 1)),
                ),
                invalid("Title: is longer than 64 KiB"),
            ),
            (
                item(),
                restore(F::FocusWeek, V::Cleared, V::IsoWeek("2025-W53".into())),
                invalid("FocusWeek: must be an ISO week, YYYY-Www"),
            ),
            (
                item(),
                restore(F::StoryPoints, V::Cleared, V::Number(-1.0)),
                invalid("StoryPoints: must be a finite number >= 0"),
            ),
            (
                item(),
                restore(
                    F::Components,
                    V::StringSet(vec![]),
                    V::StringSet(vec!["api".into()]),
                ),
                invalid("Components: a tracker field, and the Item is not linked"),
            ),
            (
                item(),
                restore(F::StatusCategory, V::StatusCategory(C::Todo), V::Cleared),
                invalid("StatusCategory does not take a cleared value"),
            ),
            (
                item(),
                restore(F::DeletedAt, V::Cleared, V::Date(date(2026, 1, 1))),
                invalid("DeletedAt does not take a date value"),
            ),
            (
                item(),
                restore(F::DeletedAt, V::Cleared, V::Timestamp(Timestamp::MAX)),
                invalid("DeletedAt: must be between 1677-09-21T00:12:44Z and 2262-04-11T23:47:16Z"),
            ),
            (
                item(),
                restore(
                    F::Archived,
                    V::Cleared,
                    V::Archived(Archived {
                        at: Timestamp::MIN,
                        reason: ArchiveReason::User,
                    }),
                ),
                invalid("Archived: must be between 1677-09-21T00:12:44Z and 2262-04-11T23:47:16Z"),
            ),
            (
                item(),
                restore(F::Status, V::Status(Status::Inbox), V::Status(Status::Done)),
                invalid("Status is read-only"),
            ),
            (
                item(),
                restore(F::ArchivedReason, V::Cleared, V::Cleared),
                invalid("ArchivedReason is read-only"),
            ),
            (
                item(),
                restore(F::Revision, V::Uint(7), V::Uint(8)),
                invalid("Revision is read-only"),
            ),
            (
                item(),
                restore(F::RemoteExtras, V::Cleared, V::Cleared),
                invalid("RemoteExtras is read-only"),
            ),
            (
                item(),
                restore(
                    F::WaitingFollowUpOn,
                    V::Cleared,
                    V::Date(date(2026, 10, 30)),
                ),
                invalid("WaitingFollowUpOn cannot be set while waiting is unset"),
            ),
        ];
        for (item, r, reason) in rows {
            let field = r.field;
            let applied = restore_units(&item, vec![vec![r]]);
            assert_eq!(applied.skipped, [skip(&[field], reason)], "{field:?}");
            assert_eq!(applied.changes, [], "{field:?}");
            assert_eq!(applied.item, item, "{field:?}");
        }
    }

    #[test]
    fn restore_on_a_deleted_item_runs_only_deleted_at_units() {
        let item = deleted_item();
        let title = |s: &str| V::String(s.into());
        let rename = || vec![restore(F::Title, title("call dentist"), title("x"))];
        let touch = || {
            vec![restore(
                F::StalenessLastUserTouchAt,
                V::Timestamp(ts(200)),
                V::Timestamp(ts(100)),
            )]
        };
        let applied = restore_units(
            &item,
            vec![
                rename(),
                touch(),
                vec![restore(F::DeletedAt, V::Timestamp(ts(200)), V::Cleared)],
                rename(),
                touch(),
            ],
        );
        assert_eq!(
            applied.skipped,
            [
                skip(&[F::Title], SkipReason::ItemDeleted),
                skip(&[F::StalenessLastUserTouchAt], SkipReason::ItemDeleted),
            ]
        );
        assert_eq!(
            applied.changes,
            [
                change(F::DeletedAt, V::Timestamp(ts(200)), V::Cleared),
                change(F::Title, title("call dentist"), title("x")),
            ]
        );
        assert!(!applied.item.is_deleted());
        assert_eq!(applied.item.core.title, "x");
        assert_eq!(
            applied.item.derived.staleness.last_user_touch_at,
            Some(ts(100))
        );

        // A tombstone's staleness signals are never edited.
        let applied = restore_units(&item, vec![touch()]);
        assert_eq!(applied.item, item);
    }

    #[test]
    fn restore_writes_recorded_values_exactly() {
        let auto_done = Archived {
            at: ts(100),
            reason: ArchiveReason::AutoDone,
        };
        let applied = restore_units(
            &item(),
            vec![vec![restore(
                F::Archived,
                V::Cleared,
                V::Archived(auto_done),
            )]],
        );
        assert_eq!(applied.item.overlay.archived, Some(auto_done));
        assert_eq!(
            applied.changes,
            [change(F::Archived, V::Cleared, V::Archived(auto_done))]
        );

        // Re-deleting keeps the original deleted_at, and the deleted Item
        // can be restored again.
        let applied = restore_units(
            &item(),
            vec![vec![restore(
                F::DeletedAt,
                V::Cleared,
                V::Timestamp(ts(200)),
            )]],
        );
        assert_eq!(applied.item.derived.deleted_at, Some(ts(200)));
        let back = restore_units(
            &applied.item,
            vec![vec![restore(
                F::DeletedAt,
                V::Timestamp(ts(200)),
                V::Cleared,
            )]],
        );
        assert_eq!(back.item.derived.deleted_at, None);
    }

    #[test]
    fn restore_keeps_the_status_triple_consistent() {
        use ResolutionKind as R;
        use StatusCategory as C;
        let inconsistent =
            SkipReason::Invalid("a resolution kind is only valid in the done category".into());
        let cat = |from, to| {
            restore(
                F::StatusCategory,
                V::StatusCategory(from),
                V::StatusCategory(to),
            )
        };
        let res = |from: Option<R>, to: Option<R>| {
            let v = |r: Option<R>| r.map_or(V::Cleared, V::ResolutionKind);
            restore(F::ResolutionKind, v(from), v(to))
        };

        let done = restore_units(
            &item(),
            vec![vec![cat(C::Todo, C::Done), res(None, Some(R::Done))]],
        );
        assert_eq!(done.skipped, []);
        assert_eq!(done.item.status(), Status::Done);
        // Status side effects are not maintained by a restore.
        assert_eq!(done.item.derived.staleness, item().derived.staleness);

        let rows = [
            (item(), vec![res(None, Some(R::Done))]),
            (done.item.clone(), vec![cat(C::Done, C::Todo)]),
            (done.item.clone(), vec![cat(C::Done, C::InProgress)]),
        ];
        for (item, unit) in rows {
            let fields: Vec<_> = unit.iter().map(|r| r.field).collect();
            let applied = restore_units(&item, vec![unit]);
            assert_eq!(applied.skipped, [skip(&fields, inconsistent.clone())]);
            assert_eq!(applied.item, item);
        }
        // Done without a resolution is allowed.
        let applied = restore_units(&done.item, vec![vec![res(Some(R::Done), None)]]);
        assert_eq!(applied.skipped, []);
        assert_eq!(applied.item.status(), Status::Done);
    }

    #[test]
    fn restore_matches_reordered_labels_and_floats_from_json() {
        let labels = |v: &[&str]| V::StringSet(v.iter().map(|&s| s.to_owned()).collect());
        let mut item = item();
        item.core.labels = vec!["b".into(), "a".into()];
        item.core.story_points = Some(0.1 + 0.2);
        let points: FieldValue =
            serde_json::from_str(&serde_json::to_string(&V::Number(0.1 + 0.2)).unwrap()).unwrap();
        let applied = restore_units(
            &item,
            vec![
                vec![restore(F::Labels, labels(&["a", "b"]), labels(&["c"]))],
                vec![restore(F::StoryPoints, points, V::Cleared)],
            ],
        );
        assert_eq!(applied.skipped, []);
        assert_eq!(applied.item.core.labels, ["c"]);
        assert_eq!(applied.item.core.story_points, None);
    }

    #[test]
    fn restore_of_nested_waiting_after_waiting_was_cleared_is_skipped() {
        let applied = restore_units(
            &item(),
            vec![vec![restore(
                F::WaitingReason,
                V::String("contract".into()),
                V::String("quote".into()),
            )]],
        );
        assert_eq!(
            applied.skipped,
            [skip(&[F::WaitingReason], SkipReason::ChangedSince)]
        );
        assert_eq!(applied.item, item());
    }

    #[test]
    fn restore_sees_earlier_restores_of_its_unit() {
        let item = waiting_item();
        let quote = V::Waiting(item.overlay.waiting.clone().unwrap());
        let mut with_contract = item.clone();
        with_contract.overlay.waiting.as_mut().unwrap().reason = "contract".into();
        let contract = V::Waiting(with_contract.overlay.waiting.clone().unwrap());
        let reason = |s: &str| V::String(s.into());

        // The reverse of [set waiting, set waiting.reason].
        let applied = restore_units(
            &with_contract,
            vec![vec![
                restore(F::WaitingReason, reason("contract"), reason("quote")),
                restore(F::Waiting, quote.clone(), V::Cleared),
            ]],
        );
        assert_eq!(applied.skipped, []);
        assert_eq!(applied.item.overlay.waiting, None);
        assert_eq!(
            applied.changes,
            [
                change(F::WaitingReason, reason("contract"), reason("quote")),
                change(F::Waiting, quote.clone(), V::Cleared),
            ]
        );
        // The restore does not clear waiting_since; a staleness unit does.
        assert_eq!(applied.item.derived.staleness.waiting_since, Some(ts(900)));

        // In the other order the parent no longer matches.
        let applied = restore_units(
            &with_contract,
            vec![vec![
                restore(F::Waiting, quote, V::Cleared),
                restore(F::WaitingReason, reason("contract"), reason("quote")),
            ]],
        );
        assert_eq!(
            applied.skipped,
            [skip(
                &[F::Waiting, F::WaitingReason],
                SkipReason::ChangedSince
            )]
        );
        // And a child after its parent was cleared does not validate.
        let applied = restore_units(
            &with_contract,
            vec![vec![
                restore(F::Waiting, contract, V::Cleared),
                restore(F::WaitingFollowUpOn, V::Cleared, V::Date(date(2026, 11, 1))),
            ]],
        );
        assert_eq!(
            applied.skipped,
            [skip(
                &[F::Waiting, F::WaitingFollowUpOn],
                SkipReason::Invalid(
                    "WaitingFollowUpOn cannot be set while waiting is unset".into()
                )
            )]
        );
    }

    #[test]
    fn restore_maintains_only_updated_at() {
        let mut item = item();
        item.derived.staleness.last_user_touch_at = Some(ts(10));
        for actor in [Actor::User, Actor::Suggestion(id(9)), Actor::System] {
            let applied = apply(
                &item,
                &MutationOp::Restore(vec![RestoreUnit {
                    restores: vec![
                        restore(
                            F::TodoRefinement,
                            V::TodoRefinement(TodoRefinement::Inbox),
                            V::TodoRefinement(TodoRefinement::Next),
                        ),
                        restore(
                            F::Waiting,
                            V::Cleared,
                            V::Waiting(waiting(PersonRef::Person(id(2)))),
                        ),
                    ],
                }]),
                &ctx(actor),
            )
            .unwrap();
            assert_eq!(applied.item.status(), Status::Next);
            assert_eq!(applied.item.updated_at, now());
            assert_eq!(applied.item.derived.staleness, item.derived.staleness);
        }
    }

    #[test]
    fn restore_of_staleness_alone_touches_the_item_without_changes() {
        let item = item();
        let applied = restore_units(
            &item,
            vec![vec![restore(
                F::StalenessStatusEnteredAt,
                V::Cleared,
                V::Timestamp(ts(50)),
            )]],
        );
        assert_eq!(applied.skipped, []);
        assert_eq!(applied.changes, []);
        assert_eq!(
            applied.item.derived.staleness.status_entered_at,
            Some(ts(50))
        );
        assert_eq!(applied.item.updated_at, now());
        assert_ne!(applied.item, item);
    }

    #[test]
    fn errors_name_their_field() {
        let rows = [
            (MutationError::ReadOnly(F::Id), Some(F::Id)),
            (MutationError::UseSetStatus(F::Status), Some(F::Status)),
            (
                MutationError::UseArchive(F::ArchivedAt),
                Some(F::ArchivedAt),
            ),
            (
                MutationError::WrongType {
                    field: F::Title,
                    got: "bool",
                },
                Some(F::Title),
            ),
            (
                MutationError::Invalid {
                    field: F::FocusWeek,
                    reason: "x".into(),
                },
                Some(F::FocusWeek),
            ),
            (MutationError::ParentUnset(F::WaitingOn), Some(F::WaitingOn)),
            (MutationError::Duplicate(F::Labels), Some(F::Labels)),
            (MutationError::Deleted, None),
            (MutationError::Closed, None),
            (
                MutationError::Unsupported {
                    field: F::Components,
                    reason: "x".into(),
                },
                Some(F::Components),
            ),
        ];
        for (error, field) in rows {
            assert_eq!(error.field(), field, "{error}");
        }
        assert_eq!(
            set(&item(), F::Title, V::Bool(true))
                .unwrap_err()
                .to_string(),
            "Title does not take a bool value"
        );
        assert_eq!(
            set(&item(), F::Title, V::String(" ".into()))
                .unwrap_err()
                .to_string(),
            "Title: must not be empty"
        );
    }
}

#[cfg(test)]
mod linked_tests {
    use super::*;
    use crate::item::{CreatedVia, LinkState, RemoteLink};
    use crate::status::Status;

    fn linked() -> Item {
        let mut item = Item::new_capture(
            crate::new_ulid(),
            "PLAT-1".into(),
            CreatedVia::RemoteImport,
            Timestamp::UNIX_EPOCH,
        );
        item.remote_link = Some(RemoteLink {
            tracker_kind: "jira".into(),
            instance_id: "w".into(),
            remote_id: "1".into(),
            key: "PLAT-1".into(),
            url: String::new(),
            last_pulled_version: None,
            link_state: LinkState::Ok,
            pinned: false,
        });
        item
    }

    fn user() -> ApplyCtx {
        ApplyCtx {
            now: Timestamp::from_second(10).unwrap(),
            actor: Actor::User,
            pushes: Pushes::None,
            confirm_not_mine: false,
            local: Local::default(),
        }
    }

    fn set(field: ItemField, value: FieldValue) -> MutationOp {
        MutationOp::Update(vec![FieldUpdate { field, value }])
    }

    #[test]
    fn a_linked_item_takes_overlay_edits_only_from_a_person() {
        let item = linked();
        use FieldValue as V;
        use ItemField as F;
        for (field, value) in [
            (F::Title, V::String("x".into())),
            (F::Priority, V::Priority(crate::item::Priority::High)),
            (F::Labels, V::StringSet(vec!["a".into()])),
            (F::DueDate, V::Date(jiff::civil::date(2026, 1, 1))),
        ] {
            assert_eq!(
                apply(&item, &set(field, value), &user()),
                Err(MutationError::LinkedReadOnly(field))
            );
        }
        // Done and in progress are the tracker's; next and someday are the
        // refinement, which is local.
        assert_eq!(
            apply(&item, &MutationOp::SetStatus(Status::Done), &user()),
            Err(MutationError::LinkedReadOnly(F::StatusCategory))
        );
        assert!(apply(&item, &MutationOp::SetStatus(Status::Someday), &user()).is_ok());
        for (field, value) in [
            (F::PrivateNotes, V::Markdown("n".into())),
            (
                F::LocalPriorityOverride,
                V::Priority(crate::item::Priority::Low),
            ),
            (F::Energy, V::Energy(crate::item::Energy::Low)),
            (F::DeferUntil, V::Date(jiff::civil::date(2026, 1, 1))),
        ] {
            assert!(
                apply(&item, &set(field, value), &user()).is_ok(),
                "{field:?}"
            );
        }
        assert!(apply(&item, &MutationOp::Archive(ArchiveReason::User), &user()).is_ok());
        assert!(apply(&item, &MutationOp::Delete, &user()).is_ok());
        // An edit that changes nothing is no edit.
        assert!(apply(&item, &set(F::Title, V::String("PLAT-1".into())), &user()).is_ok());
        // Sync writes Core.
        let sync = ApplyCtx {
            actor: Actor::Sync,
            ..user()
        };
        assert!(apply(&item, &set(F::Title, V::String("x".into())), &sync).is_ok());
    }
}
