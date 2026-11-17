use jiff::civil::Date;
use jiff::{Timestamp, Zoned};
use todo_core::view::ViewId;
use todo_core::{
    Actor, CreatedVia, ItemId, MAX_CAPTURE_BYTES, Mutation, parse_capture, parse_date,
};
use todo_proto::convert::{
    ConvertError, EnumField, date_from_proto, date_to_proto, filter_from_proto,
    parse_recurrence_response, sort_from_proto, timestamp_from_proto, timestamp_to_proto,
    undo_skip_to_proto,
};
use todo_proto::request;
use todo_proto::v1::item_service_server::ItemService;
use todo_proto::v1::{
    self, AddRelationRequest, AddRelationResponse, ArchiveItemRequest, ArchiveItemResponse,
    BatchMutateRequest, BatchMutateResponse, BuildMeetingLinkRequest, BuildMeetingLinkResponse,
    CaptureItemRequest, CaptureItemResponse, DeleteItemRequest, DeleteItemResponse,
    GetActivityReportRequest, GetActivityReportResponse, GetItemRequest, GetItemResponse,
    GetStatusCountsRequest, GetStatusCountsResponse, GetUndoStateRequest, GetUndoStateResponse,
    ListItemsRequest, ListItemsResponse, ParseCaptureRequest, ParseCaptureResponse,
    ParseDateRequest, ParseDateResponse, ParseRecurrenceRequest, ParseRecurrenceResponse,
    RedoRequest, RedoResponse, RemoveRelationRequest, RemoveRelationResponse, SetRecurrenceRequest,
    SetRecurrenceResponse, SetStatusRequest, SetStatusResponse, UnarchiveItemRequest,
    UnarchiveItemResponse, UndeleteItemRequest, UndeleteItemResponse, UndoRequest, UndoResponse,
    UpdateItemRequest, UpdateItemResponse,
};
use todo_store::{
    CaptureInput, EndProblem, ListInput, MutateInput, MutateOutput, OpKind, OpSummaryRow,
    RelationInput, RelationOutput, ReportInput, StoreError, UndoInput, UndoSkipRow,
};
use tonic::{Request, Response, Status};
use ulid::Ulid;

use super::Ctx;
use crate::error::{self, Shape};

/// The most mutations one `BatchMutate` may carry.
const MAX_BATCH: usize = 1000;

pub(crate) struct Items(pub(crate) Ctx);

impl Items {
    /// The draft of `text` as capture stores it (design 2.3): `~name` naming
    /// exactly one known person is that person, and the answer says who, or
    /// how many it named.
    async fn draft(&self, text: &str, today: Date) -> Result<v1::CaptureDraft, Status> {
        let mut draft = parse_capture(text, today);
        let (people, _) = self.0.store.list_people().await.map_err(error::store)?;
        todo_core::resolve_waiting(&mut draft, &people);
        let waiting = draft.waiting.clone();
        let mut out = v1::CaptureDraft::from(&draft);
        describe_waiting(&mut out, text, today, waiting.as_ref(), &people);
        Ok(out)
    }
}

/// Says in `out` who each `~` person is: a Person, or how many people the
/// free text could have meant. `waiting_on`, `waiting_person` and
/// `waiting_matches` describe the first, `waiting_people` everyone.
/// CaptureItem passes the stored Item's waiting, so a replay or a person
/// added meanwhile never contradicts it.
fn describe_waiting(
    out: &mut v1::CaptureDraft,
    text: &str,
    today: Date,
    waiting: Option<&todo_core::Waiting>,
    people: &[todo_core::Person],
) {
    out.waiting_person = None;
    out.waiting_matches = 0;
    out.waiting_people.clear();
    let Some(waiting) = waiting else {
        return;
    };
    // The names as typed (the parse's), not as stored: a matched name is
    // replaced, a kept one is the same text.
    let typed: Vec<String> = parse_capture(text, today)
        .waiting
        .map(|w| {
            w.people()
                .filter_map(|p| match p {
                    todo_core::PersonRef::FreeText(t) => Some(t.clone()),
                    todo_core::PersonRef::Person(_) => None,
                })
                .collect()
        })
        .unwrap_or_default();
    for who in waiting.people() {
        let mut one = v1::WaitingPerson {
            on: Some(v1::PersonRef::from(who)),
            ..Default::default()
        };
        match who {
            todo_core::PersonRef::Person(id) => {
                one.person = people.iter().find(|p| p.id == *id).map(v1::Person::from);
            }
            todo_core::PersonRef::FreeText(t) => {
                let as_typed = typed
                    .iter()
                    .find(|x| x.trim().eq_ignore_ascii_case(t.trim()))
                    .unwrap_or(t);
                let n = todo_core::person::count_matches(as_typed, people);
                if n > 1 {
                    one.matches = n as u32;
                }
            }
        }
        out.waiting_people.push(one);
    }
    if let Some(first) = out.waiting_people.first() {
        out.waiting_on.clone_from(&first.on);
        out.waiting_person.clone_from(&first.person);
        out.waiting_matches = first.matches;
    }
}

#[tonic::async_trait]
impl ItemService for Items {
    async fn capture_item(
        &self,
        request: Request<CaptureItemRequest>,
    ) -> Result<Response<CaptureItemResponse>, Status> {
        let req = request.into_inner();
        let request_id = check_request_id(&req.request_id)?;
        check_capture_length(&req.text)?;
        if req.text.trim().is_empty() {
            return Err(error::bad_request("text", "must not be empty"));
        }
        let created_via =
            CreatedVia::from_i32("created_via", req.created_via).map_err(error::convert)?;
        if !matches!(
            created_via,
            CreatedVia::Tui | CreatedVia::Cli | CreatedVia::Mcp | CreatedVia::Mobile
        ) {
            return Err(error::bad_request(
                "created_via",
                "must be TUI, CLI, MCP or MOBILE; the other values are reserved for the daemon",
            ));
        }
        let now = Zoned::now();
        let reference = reference_time(req.reference_time.as_ref(), &now)?;
        let parent_id = req
            .parent_id
            .as_deref()
            .map(|s| {
                s.parse::<ItemId>()
                    .map_err(|_| error::bad_request("parent_id", "must be a ULID"))
            })
            .transpose()?;
        let spool_id = req
            .spool_id
            .filter(|s| !s.is_empty())
            .map(|s| {
                canonical_ulid(&s).ok_or_else(|| error::bad_request("spool_id", "must be a ULID"))
            })
            .transpose()?;

        let draft = parse_capture(&req.text, reference.date());
        let input = CaptureInput {
            request_id,
            draft,
            created_via,
            parent_id,
            spool_id,
            now: reference.timestamp(),
            today: now.date(),
            auto_refine: crate::assistant::auto_refine(
                &self.0.config,
                created_via,
                now.timestamp(),
            ),
        };
        let (item, result) = self
            .0
            .store
            .capture(input)
            .await
            .map_err(|e| error::mutation(e, &Shape::Capture, &[]))?;
        self.0.wake.poke();
        self.0.assistant.wake();
        // A replay returns the Item the original request created at its
        // reference time, so the draft is the text as parsed then; who it
        // waits on is the Item's own, matched in the capture's transaction.
        let created = item.created_at.to_zoned(now.time_zone().clone()).date();
        let mut parsed = v1::CaptureDraft::from(&parse_capture(&req.text, created));
        let (people, _) = self.0.store.list_people().await.map_err(error::store)?;
        let waiting = item.overlay.waiting.clone();
        describe_waiting(&mut parsed, &req.text, created, waiting.as_ref(), &people);
        Ok(Response::new(CaptureItemResponse {
            item: Some(v1::Item::from(item)),
            result: Some(result.into()),
            draft: Some(parsed),
        }))
    }

    async fn parse_capture(
        &self,
        request: Request<ParseCaptureRequest>,
    ) -> Result<Response<ParseCaptureResponse>, Status> {
        let req = request.into_inner();
        check_capture_length(&req.text)?;
        let reference = reference_time(req.reference_time.as_ref(), &Zoned::now())?;
        Ok(Response::new(ParseCaptureResponse {
            draft: Some(self.draft(&req.text, reference.date()).await?),
        }))
    }

    async fn parse_date(
        &self,
        request: Request<ParseDateRequest>,
    ) -> Result<Response<ParseDateResponse>, Status> {
        let req = request.into_inner();
        check_capture_length(&req.text)?;
        let today = reference_time(req.reference_time.as_ref(), &Zoned::now())?.date();
        let typed = req.text.trim();
        let expr = typed.strip_prefix('^').unwrap_or(typed);
        let response = match parse_date(expr, today) {
            Ok(date) => ParseDateResponse {
                date: Some(date_to_proto(date)),
                warning: String::new(),
            },
            // As ParseCapture words a ^ token that is not a date.
            Err(e) if typed.is_empty() => ParseDateResponse {
                date: None,
                warning: e.reason,
            },
            Err(e) => ParseDateResponse {
                date: None,
                warning: format!("{typed}: {}", e.reason),
            },
        };
        Ok(Response::new(response))
    }

    async fn get_item(
        &self,
        request: Request<GetItemRequest>,
    ) -> Result<Response<GetItemResponse>, Status> {
        let req = request.into_inner();
        let id = req
            .id
            .parse::<ItemId>()
            .map_err(|_| error::bad_request("id", "must be a ULID"))?;
        let out = self
            .0
            .store
            .get_item(id, Zoned::now().date())
            .await
            .map_err(error::store)?;
        Ok(Response::new(GetItemResponse {
            item: Some(v1::Item::from(out.item)),
            revision: out.revision,
            resolved_from: out.resolved_from.map(|id| id.to_string()),
        }))
    }

    async fn update_item(
        &self,
        request: Request<UpdateItemRequest>,
    ) -> Result<Response<UpdateItemResponse>, Status> {
        let req = request.into_inner();
        let (item, result, _) = self
            .single(
                &req.request_id,
                OpKind::Update,
                Shape::Update,
                req.confirm_not_mine,
                |today| request::update_item_from_proto(&req, today),
            )
            .await?;
        Ok(Response::new(UpdateItemResponse { item, result }))
    }

    async fn set_status(
        &self,
        request: Request<SetStatusRequest>,
    ) -> Result<Response<SetStatusResponse>, Status> {
        let req = request.into_inner();
        let (item, result, generated) = self
            .single(
                &req.request_id,
                OpKind::SetStatus,
                Shape::SetStatus,
                req.confirm_not_mine,
                |_| request::set_status_from_proto(&req),
            )
            .await?;
        // Closing an instance creates at most one next instance (design 3.8).
        Ok(Response::new(SetStatusResponse {
            item,
            result,
            generated: generated.into_iter().next(),
        }))
    }

    async fn set_recurrence(
        &self,
        request: Request<SetRecurrenceRequest>,
    ) -> Result<Response<SetRecurrenceResponse>, Status> {
        let req = request.into_inner();
        let (item, result, _) = self
            .single(
                &req.request_id,
                OpKind::SetRecurrence,
                Shape::SetRecurrence,
                req.confirm_not_mine,
                |today| request::set_recurrence_from_proto(&req, today),
            )
            .await?;
        Ok(Response::new(SetRecurrenceResponse { item, result }))
    }

    async fn parse_recurrence(
        &self,
        request: Request<ParseRecurrenceRequest>,
    ) -> Result<Response<ParseRecurrenceResponse>, Status> {
        let req = request.into_inner();
        check_capture_length(&req.text)?;
        let today = reference_time(req.reference_time.as_ref(), &Zoned::now())?.date();
        let anchor = req
            .anchor
            .as_ref()
            .map(|d| date_from_proto("anchor", d))
            .transpose()
            .map_err(error::convert)?;
        Ok(Response::new(parse_recurrence_response(
            &req.text, anchor, today,
        )))
    }

    async fn archive_item(
        &self,
        request: Request<ArchiveItemRequest>,
    ) -> Result<Response<ArchiveItemResponse>, Status> {
        let req = request.into_inner();
        let (item, result, _) = self
            .single(
                &req.request_id,
                OpKind::Archive,
                Shape::ItemOp,
                false,
                |_| request::archive_item_from_proto(&req),
            )
            .await?;
        Ok(Response::new(ArchiveItemResponse { item, result }))
    }

    async fn unarchive_item(
        &self,
        request: Request<UnarchiveItemRequest>,
    ) -> Result<Response<UnarchiveItemResponse>, Status> {
        let req = request.into_inner();
        let (item, result, _) = self
            .single(
                &req.request_id,
                OpKind::Unarchive,
                Shape::ItemOp,
                false,
                |_| request::unarchive_item_from_proto(&req),
            )
            .await?;
        Ok(Response::new(UnarchiveItemResponse { item, result }))
    }

    async fn delete_item(
        &self,
        request: Request<DeleteItemRequest>,
    ) -> Result<Response<DeleteItemResponse>, Status> {
        let req = request.into_inner();
        let (item, result, _) = self
            .single(
                &req.request_id,
                OpKind::Delete,
                Shape::ItemOp,
                false,
                |_| request::delete_item_from_proto(&req),
            )
            .await?;
        Ok(Response::new(DeleteItemResponse { item, result }))
    }

    async fn undelete_item(
        &self,
        request: Request<UndeleteItemRequest>,
    ) -> Result<Response<UndeleteItemResponse>, Status> {
        let req = request.into_inner();
        let (item, result, _) = self
            .single(
                &req.request_id,
                OpKind::Undelete,
                Shape::ItemOp,
                false,
                |_| request::undelete_item_from_proto(&req),
            )
            .await?;
        Ok(Response::new(UndeleteItemResponse { item, result }))
    }

    async fn batch_mutate(
        &self,
        request: Request<BatchMutateRequest>,
    ) -> Result<Response<BatchMutateResponse>, Status> {
        let req = request.into_inner();
        let request_id = check_request_id(&req.request_id)?;
        if !(1..=MAX_BATCH).contains(&req.mutations.len()) {
            return Err(error::bad_request(
                "mutations",
                format!("must hold 1 to {MAX_BATCH} mutations"),
            ));
        }
        let now = Zoned::now();
        let mutations = req
            .mutations
            .iter()
            .enumerate()
            .map(|(i, m)| {
                request::mutation_from_proto(m, now.date())
                    .map_err(|e| e.within(format!("mutations[{i}]")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(error::convert)?;
        let shape = Shape::Batch(&req.mutations);
        let out = self
            .mutate(
                &request_id,
                OpKind::Batch,
                mutations,
                &now,
                &shape,
                req.confirm_not_mine,
            )
            .await?;
        Ok(Response::new(BatchMutateResponse {
            items: out.items.into_iter().map(v1::Item::from).collect(),
            result: Some(out.result.into()),
            generated: out.generated.into_iter().map(v1::Item::from).collect(),
        }))
    }

    async fn list_items(
        &self,
        request: Request<ListItemsRequest>,
    ) -> Result<Response<ListItemsResponse>, Status> {
        let req = request.into_inner();
        let today = reference_time(req.reference_time.as_ref(), &Zoned::now())?.date();
        // Errors in document order: the filter, then the sort; and only
        // when neither is invalid, the filter's UNIMPLEMENTED (filter.proto).
        let no_filter = v1::Filter::default();
        let filter = req.filter.as_ref().unwrap_or(&no_filter);
        let filter = match filter_from_proto(filter, Some(today)) {
            Err(e) if !matches!(e, ConvertError::Unimplemented(..)) => {
                return Err(error::convert(e));
            }
            filter => filter,
        };
        let sort = sort_from_proto(&req.sort).map_err(error::convert)?;
        let filter = filter.map_err(error::convert)?;
        let page_size = u32::try_from(req.page_size)
            .map_err(|_| error::bad_request("page_size", "must not be negative"))?;
        let view_id = req
            .view_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| {
                id.parse::<ViewId>()
                    .map_err(|_| error::bad_request("view_id", "must be a ULID"))
            })
            .transpose()?;

        let input = ListInput {
            filter,
            sort,
            view_id,
            page_size,
            page_token: Some(req.page_token).filter(|t| !t.is_empty()),
            today: Some(today),
        };
        let page = self.0.store.list_items(input).await.map_err(error::store)?;
        Ok(Response::new(ListItemsResponse {
            items: page.items.into_iter().map(v1::Item::from).collect(),
            next_page_token: page.next_page_token.unwrap_or_default(),
            revision: page.revision,
        }))
    }

    async fn get_activity_report(
        &self,
        request: Request<GetActivityReportRequest>,
    ) -> Result<Response<GetActivityReportResponse>, Status> {
        let req = request.into_inner();
        let now = reference_time(req.reference_time.as_ref(), &Zoned::now())?;
        let today = now.date();
        let since = match req.since.trim() {
            "" => None,
            text => Some(
                todo_core::parse_past_date(text, today)
                    .map_err(|e| error::bad_request("since", e.reason))?,
            ),
        };
        let window = self.0.config.current().l48.window(today, since);
        // L48 counts from the start of its first day, in the daemon's zone;
        // the store keeps i64 nanoseconds, from 1677 on.
        let start = window
            .since
            .to_zoned(now.time_zone().clone())
            .map(|z| z.timestamp())
            .ok()
            .filter(|&t| storable(t))
            .ok_or_else(|| error::bad_request("since", "must be after 1677-09-22"))?;
        let days_ahead = (window.until - today).get_days();
        let report = self
            .0
            .store
            .activity_report(ReportInput {
                since: start,
                today,
                days_ahead,
            })
            .await
            .map_err(error::store)?;
        let lines = |lines: Vec<todo_store::ReportLine>| {
            lines
                .into_iter()
                .map(|l| v1::ReportLine {
                    item_id: l.item_id.to_string(),
                    text: l.text,
                })
                .collect()
        };
        Ok(Response::new(GetActivityReportResponse {
            last: lines(report.last),
            next: lines(report.next),
            text: report.text,
            since: Some(date_to_proto(window.since)),
            until: Some(date_to_proto(window.until)),
            today: Some(date_to_proto(today)),
            revision: report.revision,
        }))
    }

    async fn build_meeting_link(
        &self,
        request: Request<BuildMeetingLinkRequest>,
    ) -> Result<Response<BuildMeetingLinkResponse>, Status> {
        let req = request.into_inner();
        if !self.0.config.current().meetings {
            return Err(error::error_info(
                tonic::Code::FailedPrecondition,
                "MEETINGS_OFF",
                "meetings are off: [meetings] provider = \"none\"",
                [],
            ));
        }
        if req.ids.is_empty() || req.ids.len() > MAX_BATCH {
            return Err(error::bad_request(
                "ids",
                format!("must hold 1 to {MAX_BATCH} ids"),
            ));
        }
        let today = Zoned::now().date();
        let mut items = Vec::with_capacity(req.ids.len());
        for (i, id) in req.ids.iter().enumerate() {
            let id = id
                .parse::<ItemId>()
                .map_err(|_| error::bad_request(&format!("ids[{i}]"), "must be a ULID"))?;
            let item = self
                .0
                .store
                .get_item(id, today)
                .await
                .map_err(error::store)?
                .item;
            if item.is_deleted() {
                return Err(error::store(todo_store::StoreError::NotFound(id)));
            }
            items.push(item);
        }
        let (people, _) = self.0.store.list_people().await.map_err(error::store)?;
        let emails = |id: todo_core::PersonId| {
            people
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.emails.clone())
                .unwrap_or_default()
        };
        let m = todo_core::meeting::meeting(&items, req.subject.as_deref(), &emails);
        Ok(Response::new(BuildMeetingLinkResponse {
            url: m.teams_url(),
            subject: m.subject,
            content: m.content,
            attendees: m.attendees,
        }))
    }

    async fn get_status_counts(
        &self,
        request: Request<GetStatusCountsRequest>,
    ) -> Result<Response<GetStatusCountsResponse>, Status> {
        let req = request.into_inner();
        let today = reference_time(req.reference_time.as_ref(), &Zoned::now())?.date();
        let counts = self
            .0
            .store
            .status_counts(today, req.include_views)
            .await
            .map_err(error::store)?;
        Ok(Response::new(GetStatusCountsResponse {
            counts: Some(v1::StatusCounts {
                inbox: counts.inbox,
                due: counts.due,
                overdue: counts.overdue,
            }),
            views: counts
                .views
                .into_iter()
                .map(|(id, count)| v1::ViewCount {
                    view_id: id.to_string(),
                    count,
                })
                .collect(),
            revision: counts.revision,
            today: Some(date_to_proto(today)),
        }))
    }

    async fn undo(&self, request: Request<UndoRequest>) -> Result<Response<UndoResponse>, Status> {
        let req = request.into_inner();
        let out = self
            .undo_or_redo(&req.request_id, req.expected_op_id.as_deref(), false)
            .await?;
        Ok(Response::new(UndoResponse {
            result: out.result,
            entry: out.entry,
            items: out.items,
            skipped: out.skipped,
        }))
    }

    async fn redo(&self, request: Request<RedoRequest>) -> Result<Response<RedoResponse>, Status> {
        let req = request.into_inner();
        let out = self
            .undo_or_redo(&req.request_id, req.expected_op_id.as_deref(), true)
            .await?;
        Ok(Response::new(RedoResponse {
            result: out.result,
            entry: out.entry,
            items: out.items,
            skipped: out.skipped,
        }))
    }

    async fn get_undo_state(
        &self,
        _request: Request<GetUndoStateRequest>,
    ) -> Result<Response<GetUndoStateResponse>, Status> {
        let state = self.0.store.undo_state().await.map_err(error::store)?;
        Ok(Response::new(GetUndoStateResponse {
            undo: state.undo.map(op_summary),
            redo: state.redo.map(op_summary),
        }))
    }

    async fn add_relation(
        &self,
        request: Request<AddRelationRequest>,
    ) -> Result<Response<AddRelationResponse>, Status> {
        let req = request.into_inner();
        let out = self
            .relation(&req.request_id, req.relation.as_ref(), true)
            .await?;
        Ok(Response::new(AddRelationResponse {
            from_item: Some(out.from_item.into()),
            to_item: Some(out.to_item.into()),
            result: Some(out.result.into()),
        }))
    }

    async fn remove_relation(
        &self,
        request: Request<RemoveRelationRequest>,
    ) -> Result<Response<RemoveRelationResponse>, Status> {
        let req = request.into_inner();
        let out = self
            .relation(&req.request_id, req.relation.as_ref(), false)
            .await?;
        Ok(Response::new(RemoveRelationResponse {
            from_item: Some(out.from_item.into()),
            to_item: Some(out.to_item.into()),
            result: Some(out.result.into()),
        }))
    }
}

/// What a single-item RPC answers: the Item, the op, and the Items the op
/// generated.
type Single = (Option<v1::Item>, Option<v1::MutationResult>, Vec<v1::Item>);

/// The fields `UndoResponse` and `RedoResponse` share.
struct Undone {
    result: Option<v1::MutationResult>,
    entry: Option<v1::OpSummary>,
    items: Vec<v1::Item>,
    skipped: Vec<v1::UndoSkip>,
}

impl Items {
    /// A single-item RPC: checks `request_id`, converts the request with
    /// `convert` (given today) and runs it as one op of kind `kind`.
    async fn single(
        &self,
        request_id: &str,
        kind: OpKind,
        shape: Shape<'static>,
        confirm_not_mine: bool,
        convert: impl FnOnce(Date) -> Result<Mutation, ConvertError>,
    ) -> Result<Single, Status> {
        let request_id = check_request_id(request_id)?;
        let now = Zoned::now();
        let mutation = convert(now.date()).map_err(error::convert)?;
        let out = self
            .mutate(
                &request_id,
                kind,
                vec![mutation],
                &now,
                &shape,
                confirm_not_mine,
            )
            .await?;
        let item = out.items.into_iter().next().map(v1::Item::from);
        let generated = out.generated.into_iter().map(v1::Item::from).collect();
        Ok((item, Some(out.result.into()), generated))
    }

    /// `Undo`, or `Redo` when `redo`, by the user now.
    async fn undo_or_redo(
        &self,
        request_id: &str,
        expected_op_id: Option<&str>,
        redo: bool,
    ) -> Result<Undone, Status> {
        let request_id = check_request_id(request_id)?;
        let expected_op_id = expected_op_id
            .map(|id| {
                id.parse::<Ulid>()
                    .map_err(|_| error::bad_request("expected_op_id", "must be a ULID"))
            })
            .transpose()?;
        let now = Zoned::now();
        let input = UndoInput {
            request_id,
            expected_op_id,
            now: now.timestamp(),
            today: now.date(),
        };
        let store = &self.0.store;
        let out = if redo {
            store.redo(input).await
        } else {
            store.undo(input).await
        }
        .map_err(error::store)?;
        // Undoing a completion reopens an Item the scheduler may have
        // archived, which it unarchives.
        self.0.wake.poke();
        Ok(Undone {
            result: Some(out.result.into()),
            entry: out.entry.map(op_summary),
            items: out.items.into_iter().map(v1::Item::from).collect(),
            skipped: out.skipped.iter().map(undo_skip).collect(),
        })
    }

    /// `AddRelation`, or `RemoveRelation` unless `add`, by the user now.
    async fn relation(
        &self,
        request_id: &str,
        relation: Option<&v1::Relation>,
        add: bool,
    ) -> Result<RelationOutput, Status> {
        let request_id = check_request_id(request_id)?;
        let now = Zoned::now();
        let canonical = match request::relation_from_proto(relation) {
            Ok(canonical) => canonical,
            // An Item related to itself has a wrong to_id; when its from_id
            // is wrong too, that is the end named, as when both ends are.
            Err(e) => {
                if let Some(asked) = relation
                    && let Some(from) = request::self_relation(asked)
                    && let Some(problem) = self.end_problem(from, add, now.date()).await?
                {
                    let end = StoreError::RelationEnd {
                        item_id: from,
                        problem,
                    };
                    return Err(error::mutation(end, &Shape::Relation(asked), &[]));
                }
                return Err(error::convert(e));
            }
        };
        let input = RelationInput {
            request_id,
            relation: canonical,
            now: now.timestamp(),
            today: now.date(),
        };
        let store = &self.0.store;
        let out = if add {
            store.add_relation(input).await
        } else {
            store.remove_relation(input).await
        };
        // Converted above, so `relation` is set.
        let unset = v1::Relation::default();
        let asked = relation.unwrap_or(&unset);
        // The store checks the ends as stored, so for a RELATES_TO the
        // request names the other way round it blames the request's to_id
        // first. The request's from_id comes first, as for every kind.
        let out = match out {
            Err(e @ StoreError::RelationEnd { item_id, .. })
                if item_id == canonical.from()
                    && asked.from_id.parse::<ItemId>().ok() != Some(item_id) =>
            {
                match self.end_problem(canonical.to(), add, now.date()).await? {
                    Some(problem) => Err(StoreError::RelationEnd {
                        item_id: canonical.to(),
                        problem,
                    }),
                    None => Err(e),
                }
            }
            other => other,
        };
        let out = out.map_err(|e| error::mutation(e, &Shape::Relation(asked), &[]))?;
        self.0.wake.poke();
        Ok(out)
    }

    /// What makes `id` unfit as a relation end, for an add (`add`) or a
    /// remove: it names no Item or, for an add, a deleted one.
    async fn end_problem(
        &self,
        id: ItemId,
        add: bool,
        today: Date,
    ) -> Result<Option<EndProblem>, Status> {
        match self.0.store.get_item(id, today).await {
            Ok(out) if add && out.item.is_deleted() => Ok(Some(EndProblem::Deleted)),
            Ok(_) => Ok(None),
            Err(StoreError::NotFound(_)) => Ok(Some(EndProblem::Missing)),
            Err(e) => Err(error::store(e)),
        }
    }

    /// Runs `mutations` as one op by the user at `now`, then wakes the
    /// scheduler, which may have Items to archive or unarchive; store errors
    /// name the request fields laid out by `shape`.
    async fn mutate(
        &self,
        request_id: &str,
        kind: OpKind,
        mutations: Vec<Mutation>,
        now: &Zoned,
        shape: &Shape<'_>,
        confirm_not_mine: bool,
    ) -> Result<MutateOutput, Status> {
        let ids: Vec<ItemId> = mutations.iter().map(|m| m.id).collect();
        let input = MutateInput {
            request_id: request_id.to_owned(),
            actor: Actor::User,
            kind,
            mutations,
            now: now.timestamp(),
            today: now.date(),
            confirm_not_mine,
        };
        let out = self
            .0
            .store
            .mutate(input)
            .await
            .map_err(|e| error::mutation(e, shape, &ids))?;
        self.0.wake.poke();
        Ok(out)
    }
}

/// An undo stack entry.
fn op_summary(row: OpSummaryRow) -> v1::OpSummary {
    v1::OpSummary {
        op_id: row.op_id.to_string(),
        kind: op_kind(row.kind) as i32,
        item_ids: row.item_ids.iter().map(ItemId::to_string).collect(),
        at: Some(timestamp_to_proto(row.at)),
        description: row.description,
    }
}

fn op_kind(kind: OpKind) -> v1::OpKind {
    match kind {
        OpKind::Capture => v1::OpKind::Capture,
        OpKind::Update => v1::OpKind::Update,
        OpKind::SetStatus => v1::OpKind::SetStatus,
        OpKind::Archive => v1::OpKind::Archive,
        OpKind::Unarchive => v1::OpKind::Unarchive,
        OpKind::Delete => v1::OpKind::Delete,
        OpKind::Undelete => v1::OpKind::Undelete,
        OpKind::Batch => v1::OpKind::Batch,
        OpKind::Undo => v1::OpKind::Undo,
        OpKind::Redo => v1::OpKind::Redo,
        OpKind::AddRelation => v1::OpKind::AddRelation,
        OpKind::RemoveRelation => v1::OpKind::RemoveRelation,
        OpKind::SetRecurrence => v1::OpKind::SetRecurrence,
        OpKind::AutoArchive => v1::OpKind::AutoArchive,
        OpKind::Sync => v1::OpKind::Sync,
        OpKind::CreateView => v1::OpKind::CreateView,
        OpKind::UpdateView => v1::OpKind::UpdateView,
        OpKind::DeleteView => v1::OpKind::DeleteView,
        OpKind::MoveView => v1::OpKind::MoveView,
        OpKind::ApplySuggestion => v1::OpKind::ApplySuggestion,
        OpKind::RejectSuggestion => v1::OpKind::RejectSuggestion,
        OpKind::Promote => v1::OpKind::Promote,
        OpKind::Attach => v1::OpKind::Attach,
    }
}

/// A change an undo or redo left alone.
fn undo_skip(skip: &UndoSkipRow) -> v1::UndoSkip {
    undo_skip_to_proto(
        skip.item_id,
        &skip.fields,
        &skip.reason,
        skip.relation.as_ref(),
    )
}

/// Every mutating request carries a client ULID (design 4.3 rule 4),
/// returned in canonical form.
pub(crate) fn check_request_id(request_id: &str) -> Result<String, Status> {
    canonical_ulid(request_id).ok_or_else(|| error::bad_request("request_id", "must be a ULID"))
}

/// `s` as the ULID's canonical (upper-case) spelling, so that every spelling
/// of one ULID is one idempotency key; `None` if it is not a ULID.
pub(crate) fn canonical_ulid(s: &str) -> Option<String> {
    s.parse::<Ulid>().ok().map(|ulid| ulid.to_string())
}

/// Refuses capture text over [`MAX_CAPTURE_BYTES`], without echoing it.
fn check_capture_length(text: &str) -> Result<(), Status> {
    if text.len() > MAX_CAPTURE_BYTES {
        let limit = MAX_CAPTURE_BYTES / 1024;
        return Err(error::bad_request(
            "text",
            format!("is longer than {limit} KiB"),
        ));
    }
    Ok(())
}

/// A request's reference time in `now`'s zone: `reference_time` if set and
/// storable, else `now`.
pub(crate) fn reference_time(
    t: Option<&prost_types::Timestamp>,
    now: &Zoned,
) -> Result<Zoned, Status> {
    let Some(t) = t else {
        return Ok(now.clone());
    };
    let t = timestamp_from_proto("reference_time", t).map_err(error::convert)?;
    if !storable(t) {
        return Err(error::bad_request(
            "reference_time",
            "must be between 1677-09-21T00:12:44Z and 2262-04-11T23:47:16Z",
        ));
    }
    Ok(t.to_zoned(now.time_zone().clone()))
}

/// Whether the store can record `t`: its timestamps are i64 nanoseconds.
pub(crate) fn storable(t: Timestamp) -> bool {
    todo_core::value::timestamp_in_range(t)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn every_op_kind_has_its_own_proto_kind() {
        let kinds = [
            OpKind::Capture,
            OpKind::Update,
            OpKind::SetStatus,
            OpKind::Archive,
            OpKind::Unarchive,
            OpKind::Delete,
            OpKind::Undelete,
            OpKind::Batch,
            OpKind::Undo,
            OpKind::Redo,
            OpKind::AddRelation,
            OpKind::RemoveRelation,
            OpKind::SetRecurrence,
            OpKind::AutoArchive,
            OpKind::CreateView,
            OpKind::UpdateView,
            OpKind::DeleteView,
            OpKind::MoveView,
            OpKind::Sync,
            OpKind::ApplySuggestion,
            OpKind::RejectSuggestion,
            OpKind::Promote,
            OpKind::Attach,
        ];
        let proto: HashSet<i32> = kinds.iter().map(|&k| op_kind(k) as i32).collect();
        assert_eq!(proto.len(), kinds.len());
        assert!(!proto.contains(&(v1::OpKind::Unspecified as i32)));
        // Every proto kind but UNSPECIFIED is one of them.
        assert!((1..=kinds.len() as i32).all(|n| proto.contains(&n)));
        assert!(v1::OpKind::try_from(kinds.len() as i32 + 1).is_err());
        // The names match: OP_KIND_<the store's snake_case kind>.
        assert_eq!(
            op_kind(OpKind::AddRelation).as_str_name(),
            "OP_KIND_ADD_RELATION"
        );
        assert_eq!(
            op_kind(OpKind::SetStatus).as_str_name(),
            "OP_KIND_SET_STATUS"
        );
        assert_eq!(
            op_kind(OpKind::AutoArchive).as_str_name(),
            "OP_KIND_AUTO_ARCHIVE"
        );
    }
}
