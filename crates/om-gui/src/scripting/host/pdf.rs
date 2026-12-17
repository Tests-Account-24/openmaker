//! Save Records as PDF (144): generic runtime call, portable report backend.

use om_data::calc::eval::{evaluate, CalcHost, Context};
use om_data::calc::{Ctx, Value, ValueType};
use om_data::formula::{Expr, Field};
use om_data::runtime::{Arg, ErrorCode, FieldRef, HostError, HostResult, Mode, StepCall};
use om_data::scripts::save_records::{self, Records};
use om_data::{flag, ScriptStep};
use om_layout::{LayoutObject, ObjectKind};

use super::transfer::export_target;
use super::{forget_failure, note_failure, WorkerHost};
use crate::report::{self, ReportError};
use crate::scripting::{files, Answer, PdfDialog, Prompt};

/// The restored options' view (slot 8), after refusing requested options
/// whose semantics this slice cannot implement. Restore-off option slots
/// are stale native storage and are not requests.
fn pdf_options(step: &ScriptStep) -> Result<report::PdfView, ReportError> {
    if step.has_flag(flag::CREATE_EMAIL) {
        return Err(ReportError::unsupported(
            "Creating an email with a PDF attachment is unsupported",
        ));
    }
    if !matches!(step.list_value(11), None | Some(1)) || step.has_flag(flag::FIELD_SPEC) {
        return Err(ReportError::unsupported(
            "PDF output to a target or currently open PDF is unsupported",
        ));
    }
    if !matches!(step.value, 0..=2) {
        return Err(ReportError::unsupported(
            "Blank-record PDF output is unsupported",
        ));
    }
    if !step.has_flag(flag::RESTORE) {
        return Ok(report::PdfView::default());
    }
    if step.data_leaf(0x83).is_some() {
        return Err(ReportError::unsupported(
            "Legacy PDF option blobs are unsupported",
        ));
    }
    // The page-from calculation kept beside the print permission while All
    // pages is chosen: the runtime does not evaluate it, and it is accepted
    // when it is stored as a calculation.
    let unused_page_from = |slot: u16| save_records::unused_pdf_calculation(step, slot);
    if let Some(data) = &step.data {
        for (slot, value) in data.slots().filter(|(slot, _)| *slot <= 10) {
            let unexpected = value.child_keys().any(|key| {
                key != 3 && !(slot == 0 && key == 0x82) && !(key == 5 && unused_page_from(slot))
            });
            let malformed = unused_page_from(slot)
                && value
                    .child(5)
                    .is_some_and(|node| !well_formed_calculation(node));
            if unexpected
                || malformed
                || (value.child(3).is_some() && step.number(slot).is_none())
                || value.value().is_some()
                || !value.other().is_empty()
            {
                return Err(ReportError::unsupported(
                    "Unsupported or malformed restored PDF option storage",
                ));
            }
        }
    }
    for slot in 0..=10 {
        if step.calculation(slot).is_some() && !unused_page_from(slot) {
            return Err(ReportError::unsupported(
                "PDF metadata, passwords and page-range calculations are unsupported",
            ));
        }
        if let Some(n) = step.number(slot) {
            let supported = match slot {
                0 => n == 2,
                1 => n == 1,
                2 | 3 => n == 0,
                4 => n == 2,
                5 => n == 4,
                6 | 7 => n == 1,
                // The initial view (script-steps.md 12.5): 0 Page Only,
                // 1 Bookmarks Panel and Page, 2 Pages Panel and Page.
                8 => (0..=2).contains(&n),
                // Page layout and magnification: 0 Default only.
                9 | 10 => n == 0,
                _ => false,
            };
            if !supported {
                return Err(ReportError::unsupported(format!("Unsupported PDF option in slot {slot}: security, page ranges, and page layouts and magnifications other than Default are not implemented")));
            }
        }
    }
    let view = match step.number(8) {
        Some(1) => report::PdfView::Bookmarks,
        Some(2) => report::PdfView::Pages,
        _ => report::PdfView::PageOnly,
    };
    // An appended document is a new one of both files' pages, with no
    // page mode of its own (`appended`).
    if step.has_flag(flag::OPTION) && view != report::PdfView::PageOnly {
        return Err(ReportError::unsupported(
            "Appending to a PDF with an initial view other than Page Only is unsupported",
        ));
    }
    Ok(view)
}

/// The most of an existing PDF read to append to: with the report, within
/// what one request to the PDF worker carries (1 GiB).
const MAX_APPENDED: u64 = 512 << 20;

/// Append the report's pages after the existing page-only PDF. The worker
/// validates both sources and copies the object bytes while remapping their
/// references. Unsupported inputs fail before the destination is changed.
fn appended(existing: &[u8], report: &[u8], report_pages: usize) -> Result<Vec<u8>, ReportError> {
    use om_data::calc::functions::pdf_worker;
    let unavailable =
        || ReportError::unsupported("Appending to a PDF needs the PDF worker (om-gui-pdf-worker)");
    let info = pdf_worker::info_whole(existing)
        .map_err(|_| unavailable())?
        .ok_or_else(|| {
            ReportError::unsupported("The file to append to is not a PDF OpenMaker reads")
        })?;
    if !info.optional_content_kept || info.document_kept != Some(true) {
        return Err(ReportError::unsupported(
            "The PDF to append to is outside the supported page-only format",
        ));
    }
    // Both documents' pages within one request's, before the plan is made.
    let report_pages = u32::try_from(report_pages)
        .ok()
        .filter(|&pages| info.pages as usize + pages as usize <= pdf_worker::MAX_PAGES)
        .ok_or_else(|| {
            ReportError::unsupported("The PDF and the report have too many pages to append")
        })?;
    let plan: Vec<(u32, u32)> = (0..info.pages)
        .map(|page| (0, page))
        .chain((0..report_pages).map(|page| (1, page)))
        .collect();
    pdf_worker::assemble_whole(&[existing, report], &plan)
        .map_err(|_| unavailable())?
        .ok_or_else(|| ReportError::unsupported("The PDF could not be appended to"))
}

/// Appends in this process run one at a time, each reading, assembling
/// and saving its file before the next reads one, so two scripts appending
/// to one file both keep their pages.
static APPENDING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The existing PDF an append reads, at most [`MAX_APPENDED`] bytes of it.
fn read_existing(path: &std::path::Path) -> Result<Vec<u8>, ReportError> {
    use std::io::Read as _;
    let unreadable = |e: std::io::Error| ReportError {
        code: 800,
        message: format!("The PDF to append to could not be read: {e}"),
    };
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_APPENDED + 1).read_to_end(&mut bytes))
        .map_err(unreadable)?;
    if bytes.len() as u64 > MAX_APPENDED {
        return Err(ReportError::unsupported(
            "The PDF to append to is larger than OpenMaker appends to (512 MiB)",
        ));
    }
    Ok(bytes)
}

/// A stored calculation as FileMaker writes one: only its context,
/// formatted and Polish streams, with a Polish stream that decodes. It is
/// not evaluated.
fn well_formed_calculation(node: &om_data::runtime::OwnedNode) -> bool {
    node.children
        .iter()
        .all(|child| matches!(child.segment.as_slice(), [4] | [5] | [6]))
        && om_data::Calculation::decode(node)
            .and_then(|calculation| calculation.polish)
            .is_some_and(|polish| om_data::formula::polish::decode(&polish).is_ok())
}

impl WorkerHost<'_> {
    pub(super) fn report_error(&mut self, error: ReportError) -> HostError {
        note_failure(error.message);
        HostError::Error(ErrorCode(error.code))
    }

    pub(super) fn save_records_pdf(&mut self, call: &StepCall<'_>) -> HostResult {
        forget_failure();
        let view = pdf_options(call.step).map_err(|e| self.report_error(e))?;
        if self.s.file.window.state.mode == Mode::Find {
            return Err(self.report_error(ReportError::unsupported(
                "Save Records as PDF is unavailable in Find mode",
            )));
        }
        let paths: Vec<String> = match call.arg("File paths") {
            Some(Arg::Text(text)) => text.lines().map(str::to_owned).collect(),
            _ => Vec::new(),
        };
        let mut current = Records::of(call.step) == Records::Current;
        let mut chosen = None;
        if !call.step.has_flag(flag::NO_INTERACT) || paths.is_empty() {
            // The panel opens on the step's own output file, or
            // Untitled.pdf in the Documents folder.
            let documents = self.s.file.data_files.folders.documents.clone();
            let stored = files::candidates(&paths, &documents)
                .ok()
                .and_then(|found| found.into_iter().next())
                .and_then(|path| Some((path.parent()?.to_owned(), path.file_name()?.to_owned())));
            let (folder, name) = stored.unwrap_or_else(|| (documents, "Untitled.pdf".into()));
            let dialog = PdfDialog {
                chooser: crate::open_file::SaveChooser::new(
                    folder,
                    name.to_string_lossy().into_owned(),
                    "pdf",
                ),
                path: std::path::PathBuf::new(),
                current_record: current,
            };
            let Some(Answer::Pdf(Some(dialog))) = self.ask(Prompt::Pdf(dialog)) else {
                return Err(ErrorCode::CANCELED.into());
            };
            // The native path chosen is where the report goes, as it is
            // (`files::chosen_file`): made a FileMaker path (text), a name
            // that is not UTF-8 would name another file.
            chosen = Some(dialog.path);
            current = dialog.current_record;
        }
        // No output is opened before the report has been validated.
        self.commit_window()?;
        let report = self.build_report(current, None, view, report::PdfPage::Layout)?;
        let create_folders = call.step.has_flag(flag::OPTION2);
        let path = match chosen {
            Some(chosen) => export_target([files::chosen_file(&chosen)?], create_folders)?,
            None => self.export_path(&paths, create_folders)?,
        };
        // Without a file to append to, the report is the new file [I]. An
        // append saves only over what it read, or where there still is no
        // file: one that changed or appeared meanwhile is kept, and the
        // step fails.
        let append = call.step.has_flag(flag::OPTION);
        let _turn = append.then(|| APPENDING.lock().unwrap_or_else(|e| e.into_inner()));
        let existing = if append && path.is_file() {
            Some(read_existing(&path).map_err(|e| self.report_error(e))?)
        } else {
            None
        };
        let (bytes, expected) = match &existing {
            Some(existing) => {
                let bytes = appended(existing, &report.bytes, report.plan.pages.len())
                    .map_err(|e| self.report_error(e))?;
                (bytes, Some(report::Expected::Read(existing)))
            }
            None => (report.bytes, append.then_some(report::Expected::Absent)),
        };
        report::save_pdf_if(&path, &bytes, expected.as_ref()).map_err(|e| {
            self.report_error(ReportError {
                code: 800,
                message: format!("The PDF could not be saved: {e}"),
            })
        })?;
        if call.step.has_flag(flag::OPEN_AUTOMATICALLY) {
            super::transfer::open_with_system(&path);
        }
        Ok(())
    }

    /// One owned vector report builder for PDF export and desktop Print,
    /// whose pages differ only at a Page Setup scale ([`report::PdfPage`]).
    pub(super) fn build_report(
        &mut self,
        current: bool,
        override_paper: Option<&om_layout::paper::PaperSettings>,
        view: report::PdfView,
        page: report::PdfPage,
    ) -> HostResult<report::PdfReport> {
        let layout_id = self
            .s
            .file
            .window
            .state
            .layout
            .ok_or(ErrorCode::RECORD_MISSING)?;
        let document = self.render(layout_id).ok_or(HostError::Unsupported)?;
        let occurrence = self.occurrence().ok_or(ErrorCode::RECORD_MISSING)?;
        let schema = self.schema().cloned().ok_or(HostError::Unsupported)?;
        // A layout whose records the set gives no access is not printed or
        // saved as PDF (3) [I: unmeasured in FileMaker Pro, #707].
        let masked = schema
            .authenticated_account
            .set_access
            .as_ref()
            .is_some_and(|access| {
                access.layout_records(u64::from(layout_id))
                    == om_data::host::privilege_set::AccessLevel::No
            });
        if masked {
            return Err(HostError::Unsupported);
        }
        let (found, selected) = {
            let (window, provider) = self.wp();
            let count = window.found_count(provider).map_err(super::data_error)?;
            let found = window.found_ids(provider).map_err(super::data_error)?;
            if found.len() as u64 != count || found.iter().any(|id| *id <= 0) {
                return Err(self.report_error(ReportError::unsupported(
                    "The provider returned an incomplete report found set",
                )));
            }
            let selected = if current {
                window
                    .record_id(provider)
                    .map_err(super::data_error)?
                    .into_iter()
                    .collect()
            } else {
                found.clone()
            };
            (found, selected)
        };
        if selected.is_empty() {
            return Err(ErrorCode(401).into());
        }
        let paper = override_paper
            .map_or_else(
                || self.report_paper(&document.layout),
                |paper| paper.for_layout(&document.layout),
            )
            .map_err(|e| self.report_error(ReportError::unsupported(e)))?;
        // Before any part of it renders, refuse a report whose rules may
        // read what its checks cannot see
        // ([#1366](https://github.com/OpenMaker-Dev/openmaker/issues/1366)).
        admit_rules(
            &document.layout,
            occurrence,
            &schema,
            self.lent_script.as_ref(),
        )
        .map_err(|e| self.report_error(e))?;
        let selected_ids: Vec<u64> = selected.iter().map(|id| *id as u64).collect();
        let breaks = self
            .report_groups(&document.layout, occurrence, &schema, &selected_ids, true)
            .map_err(|e| self.report_error(e))?;
        // Claris: Get ( WindowMode ) is 3 while printing is in progress; a
        // PDF is printed output too (inferred). Layout calculations such as
        // a field's `Get ( WindowMode ) = 0` format read it.
        let mut info = self.session_info();
        info.window_mode = om_data::host::WindowMode::Printing;
        self.report_session = Some(info);
        let result = report::render_pdf_viewed(
            &document.layout,
            selected.len(),
            paper,
            &breaks,
            &mut HostContent {
                panels: (self.s.file.window.state.panels.iter())
                    .filter(|((layout, _), _)| *layout == u64::from(layout_id))
                    .map(|((_, control), panel)| (*control, *panel))
                    .collect(),
                host: self,
                found: &found,
                selected: &selected,
                occurrence,
                schema: &schema,
                output: true,
            },
            view,
            page,
        );
        self.report_record = None;
        self.report_session = None;
        result.map_err(|e| self.report_error(e))
    }

    /// One report object's text for `selected[context.record]` on its
    /// physical page, with Get ( RecordNumber ) at its found-set position:
    /// what output and Preview page movement read alike. The caller sets
    /// `report_session` around the report and clears it afterwards.
    pub(super) fn report_content(
        &mut self,
        found: &[i64],
        selected: &[i64],
        occurrence: u64,
        schema: &om_data::host::CalcSchema,
        object: &LayoutObject,
        context: report::ContentContext,
    ) -> Result<report::ReportText, ReportError> {
        let record = self.report_at(found, selected, context);
        let (text, _) = self.pdf_text(object, occurrence, record, context, schema)?;
        Ok(text)
    }

    /// The conditional formats of `object` that hold for
    /// `selected[context.record]` on its physical page, as
    /// [`Self::report_content`] reads it. `Self` is a field object's value,
    /// otherwise the object's text, as in Browse.
    fn report_conditions(
        &mut self,
        found: &[i64],
        selected: &[i64],
        occurrence: u64,
        schema: &om_data::host::CalcSchema,
        object: &LayoutObject,
        context: report::ContentContext,
    ) -> Result<Vec<usize>, ReportError> {
        if object.calcs.conditions.is_empty() {
            return Ok(Vec::new());
        }
        let record = self.report_at(found, selected, context);
        let (text, own) = self.pdf_text(object, occurrence, record, context, schema)?;
        let context = report::in_row(Context::record(occurrence, record), context.portal)
            .with_self(own.unwrap_or_else(|| Value::text(text.value)));
        let context = report::format_context(object, context);
        // `LayoutObjectUUID` is the object's, as in Browse.
        self.report_object = (object.uuid.as_ref()).map(om_data::host::layout_objects::uuid_text);
        let held = om_data::host::layout::conditions(self, object, &context);
        self.report_object = None;
        Ok(held)
    }

    /// The records of `portal`'s occurrence related to
    /// `selected[context.record]`, in the portal's display order.
    fn report_portal_records(
        &mut self,
        found: &[i64],
        selected: &[i64],
        occurrence: u64,
        portal: &LayoutObject,
        context: report::ContentContext,
    ) -> Result<Vec<u64>, ReportError> {
        let record = self.report_at(found, selected, context);
        let related = (portal.portal.as_ref())
            .and_then(|p| om_layout::occurrence_id(p.table_alias_key))
            .ok_or_else(|| ReportError::unsupported("A report portal's table is invalid"))?;
        let records =
            CalcHost::related_records(self, occurrence, record, related).map_err(|e| {
                ReportError {
                    code: if e.code() == 0 { 3 } else { e.code() },
                    message: "A report portal's related records could not be read".into(),
                }
            })?;
        let Some(sort) = report::portal_sort(portal)? else {
            return self.unsorted_report_rows(related, records);
        };
        // A related draft has no stored id to fetch. Keep the exemption
        // for its own fields, without bypassing the cross-occurrence guard.
        if matches!(records.as_slice(), [id] if super::is_begun(*id)) {
            if sort
                .fields
                .iter()
                .any(|key| key.field.occurrence.unwrap_or(related) != related)
            {
                return Err(ReportError::unsupported(
                    "A report portal cannot sort a draft on another occurrence",
                ));
            }
            return Ok(records);
        }
        self.file(|file| report::sorted_portal_rows(file, occurrence, related, &records, &sort))
            .ok_or_else(|| ReportError::unsupported("Missing schema for a sorted report portal"))?
    }

    /// Relationship ids alone do not say which rows the account may
    /// view. As in Go to Portal Row, check before numbering the rows.
    fn unsorted_report_rows(
        &self,
        related: u64,
        records: Vec<u64>,
    ) -> Result<Vec<u64>, ReportError> {
        // A new related draft has no record on the host to check.
        if records.is_empty() || matches!(records.as_slice(), [id] if super::is_begun(*id)) {
            return Ok(records);
        }
        let failed =
            || ReportError::unsupported("A report portal's row access could not be checked");
        self.file(|file| {
            let table = file.schema.table_of(related).ok_or_else(failed)?.id;
            let limited = super::portals::limits_viewing(file.schema, table);
            let mut visible = Vec::new();
            for batch in records.chunks(256) {
                if limited {
                    file.source.prefetch(table, batch).map_err(|_| failed())?;
                }
                for &id in batch {
                    if limited || file.source.has_record(table, id) {
                        let row = file
                            .source
                            .record(table, id)
                            .map_err(|_| failed())?
                            .ok_or_else(failed)?;
                        if row.no_access {
                            continue;
                        }
                    }
                    visible.push(id);
                }
            }
            Ok(visible)
        })
        .ok_or_else(failed)?
    }

    /// Make `selected[context.record]` the report's record, at its found-set
    /// position, on its physical page; its id.
    fn report_at(
        &mut self,
        found: &[i64],
        selected: &[i64],
        context: report::ContentContext,
    ) -> u64 {
        let index = context.record;
        let record = selected[index] as u64;
        self.report_record = Some((
            record,
            found
                .iter()
                .position(|r| *r == selected[index])
                .unwrap_or(index),
            context.page,
        ));
        if let Some(info) = &mut self.report_session {
            info.report_page_number = Some(context.page as u64 + 1);
        }
        record
    }

    /// The sorted groups of the layout's sub-summary parts for `selected`
    /// (record ids in output order); empty, without reading any data, for
    /// a layout without them. Output uses the script's lent variables
    /// before there is a report row. Preview navigation uses the host store.
    pub(super) fn report_groups(
        &mut self,
        layout: &om_layout::Layout,
        occurrence: u64,
        schema: &om_data::host::CalcSchema,
        selected: &[u64],
        printing: bool,
    ) -> Result<Vec<om_layout::pagination::BreakGroups>, ReportError> {
        let breaks = report::report_breaks(layout, schema, occurrence)?;
        if breaks.is_empty() {
            return Ok(Vec::new());
        }
        let count = {
            let (window, provider) = self.wp();
            window
                .found_count(provider)
                .map_err(|e| ReportError::unsupported(e.message))?
        };
        if count > report::MAX_GROUPED_RECORDS {
            return Err(ReportError::unsupported(format!(
                "Grouped reports support at most {} records",
                report::MAX_GROUPED_RECORDS
            )));
        }
        let snapshot = self.variable_snapshot(printing);
        let found = self
            .file(|f| {
                f.with_variables(snapshot.as_ref())
                    .found_groups(occurrence, &breaks.sort_fields)
            })
            .ok_or_else(|| {
                ReportError::unsupported("This provider has no report calculation context")
            })?
            .map_err(report::group_error)?;
        report::selected_groups(&breaks, &found, selected)
    }

    #[allow(clippy::too_many_arguments)]
    fn pdf_field(
        &mut self,
        origin: u64,
        record: u64,
        group: Option<om_layout::BreakField>,
        row: Option<report::PortalRowContext>,
        target: FieldRef,
        object: &LayoutObject,
        schema: &om_data::host::CalcSchema,
    ) -> Result<(Value, String), ReportError> {
        let FieldRef {
            occurrence,
            field,
            repetition,
        } = target;
        let def = report::field_def(schema, target, object)?;
        // A container field object prints its data ([`Self::report_container`]).
        if def.value_type == ValueType::Container {
            return Ok((Value::text(String::new()), String::new()));
        }
        let expr = Expr::Field(Field::new(occurrence, field, true));
        let context = report::in_row(
            Context {
                repetition,
                ..Context::record(origin, record)
            },
            row,
        );
        let incomplete = |code: i32| ReportError {
            code: if code == 0 { 3 } else { code },
            message: "A report field could not be calculated completely".into(),
        };
        let value = match report::group_summary(def, target, origin, group)? {
            Some((summary, by)) => CalcHost::summary(self, &context, summary, by)
                .map_err(|e| incomplete(e.code()))
                .and_then(|v| match v.is_invalid() {
                    true => Err(incomplete(3)),
                    false => Ok(v),
                })?,
            None => {
                let evaluated = evaluate(&expr, self, &context);
                if evaluated.pending_execution
                    || evaluated.error.is_some()
                    || evaluated.value.is_invalid()
                {
                    return Err(incomplete(evaluated.code()));
                }
                evaluated.value
            }
        };
        let text = self.text(&value);
        if report::checkbox::is_set(object) {
            return Ok((value, text));
        }
        let cx = Ctx::new(self.locale_for(&context), self.today);
        let text = crate::document::data_format::display(
            &text,
            def.value_type,
            object.data_format.as_ref(),
            &cx,
        )
        .into_owned();
        Ok((value, text))
    }

    /// The data a container field object shows for `selected[context.record]`,
    /// its streams read from the library; `None` for other objects and an
    /// empty field.
    #[allow(clippy::too_many_arguments)]
    fn report_container(
        &mut self,
        found: &[i64],
        selected: &[i64],
        origin: u64,
        schema: &om_data::host::CalcSchema,
        object: &LayoutObject,
        context: report::ContentContext,
    ) -> Result<Option<std::sync::Arc<om_data::calc::eval::StoredContainer>>, ReportError> {
        let Some(spec) = object.field_spec() else {
            return Ok(None);
        };
        let (Some(occurrence), Some(field)) =
            (om_layout::occurrence_id(spec.table_key), spec.field_id())
        else {
            return Ok(None);
        };
        if schema
            .field(occurrence, field)
            .is_none_or(|def| def.value_type != ValueType::Container)
        {
            return Ok(None);
        }
        let record = selected[context.record] as u64;
        self.report_record = Some((
            record,
            found
                .iter()
                .position(|r| *r == selected[context.record])
                .unwrap_or(context.record),
            context.page,
        ));
        // In a portal row, the row's record.
        let calc_context = report::in_row(
            Context {
                repetition: spec.repetition.max(1) as u32,
                ..Context::record(origin, record)
            },
            context.portal,
        );
        let incomplete = |code: i32| ReportError {
            code: if code == 0 { 3 } else { code },
            message: "A report container could not be read".into(),
        };
        let evaluated = evaluate(
            &Expr::Field(Field::new(occurrence, field, true)),
            self,
            &calc_context,
        );
        if evaluated.pending_execution || evaluated.error.is_some() {
            return Err(incomplete(evaluated.code()));
        }
        let om_data::calc::Value::Container(data) = evaluated.value else {
            return Ok(None);
        };
        if data.streams.is_empty() && data.library.is_none() {
            return Ok(None);
        }
        if !data.is_unloaded() {
            return Ok(Some(std::sync::Arc::new(
                om_data::calc::eval::StoredContainer {
                    data,
                    intact: true,
                    external: false,
                },
            )));
        }
        let mut stored = CalcHost::container_data(self, &data, &calc_context)
            .map_err(|e| incomplete(e.code()))?;
        stored.data.library = data.library;
        Ok(Some(std::sync::Arc::new(stored)))
    }

    /// The object's text and, for a field object, its field's value, in
    /// the portal row `context` names, if any.
    fn pdf_text(
        &mut self,
        object: &LayoutObject,
        origin: u64,
        record: u64,
        context: report::ContentContext,
        schema: &om_data::host::CalcSchema,
    ) -> Result<(report::ReportText, Option<Value>), ReportError> {
        let mut own = None;
        let (group, row) = (context.group, context.portal);
        let text = report::object_text(object, origin, schema, |piece| {
            let field = match piece {
                report::Piece::Field(field) => field,
                report::Piece::Literal(text) if !report::merges(text) => return Ok(text.into()),
                // Symbols on the record, as Browse shows them. Script
                // output still uses the renderer's merge-variable refusal.
                report::Piece::Literal(text) => {
                    report::script_printed(text)?;
                    let context = report::in_row(Context::record(origin, record), row);
                    return om_data::host::layout::merge_text_checked(self, text, &context)
                        .map_err(|code| ReportError {
                            code: if code == 0 { 3 } else { code },
                            message: "A report symbol could not be calculated completely".into(),
                        });
                }
            };
            let (value, text) =
                self.pdf_field(origin, record, group, row, field, object, schema)?;
            if object.kind() == ObjectKind::Field {
                own = Some(value);
            }
            Ok(text)
        })?;
        Ok((text, own))
    }
}

/// Refuse a report whose hide conditions or conditional formats may read
/// what the checked host cannot see, before it renders
/// ([#1366](https://github.com/OpenMaker-Dev/openmaker/issues/1366)).
/// The checked host answers a rule from a copy of the variables and the
/// step's script answers, while the report prints on the step's host;
/// only what both answer alike, and what cannot carry a failed or
/// unanswered read, is admitted. Every branch of every object's rules
/// counts, whether or not it is reached or the object prints.
///
/// Admitted: literals, comparisons, `not`, `and`, `or`, `xor`, `&`, `If`,
/// `IsEmpty`, `LayoutObjectUUID` on an object with a UUID, `Get` of the
/// record's ID and number, the page number, the window mode and the
/// calculation's repetition, a script selector the step's script answers
/// without a failed read and from a known origin
/// ([`ScriptState::proven`](om_data::runtime::ScriptState::proven)), a
/// stored data field of the report's occurrence that is not a container
/// (also global, repeating or subscripted), and `Self` on a field object
/// bound to such a field. Everything else refuses (3): calculated,
/// summary, related and container fields, ExecuteSQL, GetSummary,
/// GetNthRecord, Evaluate, custom and plug-in functions, Let and any `$`
/// or `$$` variable.
fn admit_rules(
    layout: &om_layout::Layout,
    occurrence: u64,
    schema: &om_data::host::CalcSchema,
    script: Option<&om_data::runtime::ScriptState>,
) -> Result<(), ReportError> {
    use om_data::formula::Opcode;
    use om_data::host::session::selector::{PAGE_NUMBER, RECORD_ID, RECORD_NUMBER, WINDOW_MODE};
    const CALCULATION_REPETITION_NUMBER: u8 = 68;
    const IS_EMPTY: Opcode = Opcode(0x4e);
    const LAYOUT_OBJECT_UUID: Opcode = Opcode(2911);
    let data = |table: Option<u64>, field: Option<u64>| {
        table == Some(occurrence)
            && field
                .and_then(|field| schema.field(occurrence, field))
                .is_some_and(|def| {
                    def.class == om_data::host::FieldClass::Data
                        && def.value_type != ValueType::Container
                })
    };
    let answered = |selector: u8| {
        let Some(script) = script else {
            return false;
        };
        let failed = std::cell::Cell::new(false);
        let answer = script.get(selector, Some(&failed));
        answer.is_some_and(|value| !value.is_invalid()) && !failed.get() && script.proven(selector)
    };
    for object in &layout.objects.objects {
        let own = object.kind() == ObjectKind::Field
            && object.field_spec().is_some_and(|spec| {
                data(om_layout::occurrence_id(spec.table_key), spec.field_id())
            });
        let hide = (object.calcs.hide.iter()).map(|f| (f, "hide condition"));
        let formats = (object.calcs.conditions.iter())
            .filter_map(|c| c.formula.as_ref())
            .map(|f| (f, "conditional format"));
        for (formula, kind) in hide.chain(formats) {
            let mut stack = vec![&formula.polish];
            while let Some(expr) = stack.pop() {
                let admitted = match expr {
                    Expr::Empty | Expr::Number(_) | Expr::Boolean(_) | Expr::Text(_) => true,
                    Expr::Field(field) => data(field.occurrence.id(), field.field.id()),
                    Expr::Get(selector) => {
                        matches!(
                            *selector,
                            RECORD_ID
                                | RECORD_NUMBER
                                | PAGE_NUMBER
                                | WINDOW_MODE
                                | CALCULATION_REPETITION_NUMBER
                        ) || answered(*selector)
                    }
                    Expr::Call { op, args } => match *op {
                        Opcode::NOT
                        | Opcode::AND
                        | Opcode::OR
                        | Opcode::XOR
                        | Opcode::LESS
                        | Opcode::LESS_OR_EQUAL
                        | Opcode::LESS_OR_EQUAL_SIGN
                        | Opcode::EQUAL
                        | Opcode::NOT_EQUAL
                        | Opcode::NOT_EQUAL_SIGN
                        | Opcode::GREATER_OR_EQUAL
                        | Opcode::GREATER_OR_EQUAL_SIGN
                        | Opcode::GREATER
                        | Opcode::CONCAT
                        | Opcode::IF
                        | IS_EMPTY => true,
                        // `Rows::Cells[2]` names its field in the operand:
                        // a direct read, checked as one. The index is walked.
                        Opcode::GET_REPETITION => match args.split_first() {
                            Some((Expr::FieldRef(field) | Expr::Field(field), index))
                                if data(field.occurrence.id(), field.field.id()) =>
                            {
                                stack.extend(index);
                                continue;
                            }
                            _ => false,
                        },
                        Opcode::SELF => own,
                        LAYOUT_OBJECT_UUID => object.uuid.is_some(),
                        _ => false,
                    },
                    _ => false,
                };
                if !admitted {
                    return Err(ReportError::unsupported(format!(
                        "Report object {}'s {kind} reads what OpenMaker cannot check before printing",
                        object.id
                    )));
                }
                expr.for_each_child(|child| stack.push(child));
            }
        }
    }
    Ok(())
}

/// Save Records as PDF's report content: the host's text, container data
/// and conditional formatting for the selected records.
pub(super) struct HostContent<'h, 'a, 'r> {
    pub host: &'h mut WorkerHost<'a>,
    /// The panel each tab control shows in the window, by control.
    pub panels: std::collections::BTreeMap<u64, u64>,
    pub found: &'r [i64],
    pub selected: &'r [i64],
    pub occurrence: u64,
    pub schema: &'r om_data::host::CalcSchema,
    /// Save Records as PDF or Print, whose rules [`admit_rules`] admitted:
    /// every conditional format is checked, with the step's script
    /// answers, and a rule's failed read refuses. Preview's page movement
    /// keeps its evaluation.
    pub output: bool,
}

impl HostContent<'_, '_, '_> {
    /// Visibility and the height of a shrinking field must not depend
    /// on a fallback answer from an incomplete read. In output, the
    /// printing step's script answers its `Get` selectors
    /// ([`WorkerHost::lend`]); Preview's page movement has none.
    fn checked_calculation<T>(
        &self,
        unresolved: fn() -> ReportError,
        evaluate: impl Fn(&mut om_data::host::FileHost<'_>) -> Result<T, ReportError>,
    ) -> Result<T, ReportError> {
        let session = self.host.report_session.as_ref().ok_or_else(unresolved)?;
        self.host
            .file_with_source(|file, source| {
                // A schema fetch may cause this evaluation to be repeated.
                // Read the script's variables without changing them on retry.
                let (mut locals, mut globals) = self.host.lent.clone().unwrap_or_else(|| {
                    let vars = &self.host.s.file.variables;
                    (vars.clone(), vars.clone())
                });
                let mut host =
                    om_data::host::FileHost::new(*file, session, &mut locals, &mut globals);
                if let (true, Some(script)) = (self.output, self.host.lent_script.as_ref()) {
                    host.answer_script(script);
                }
                // In output, a rule's read of a deleted record, a row the
                // account may not view or an unavailable global refuses,
                // even where `IsEmpty` turned it into an answer.
                host.withheld_unknown = self.output;
                let result = evaluate(&mut host);
                if source.has_missing() || host.read_provenance().unknown {
                    return Err(unresolved());
                }
                result
            })
            .ok_or_else(unresolved)?
    }

    /// Run `read` with the step's failed-read flag set aside, and say
    /// whether a read in it failed: a field the account cannot read, or a
    /// script answer calculated from one. Only these reads count, not the
    /// step's earlier ones; the step keeps its flag with these added.
    fn failed_reads<T>(&mut self, read: impl FnOnce(&mut Self) -> T) -> (T, bool) {
        let earlier = self.host.unavailable_read.replace(false);
        let result = read(self);
        let failed = self.host.unavailable_read.get();
        self.host.unavailable_read.set(earlier || failed);
        (result, failed)
    }
}

impl report::ReportContent for HostContent<'_, '_, '_> {
    fn text(
        &mut self,
        object: &LayoutObject,
        context: report::ContentContext,
    ) -> Result<String, ReportError> {
        self.text_with_fields(object, context)
            .map(|text| text.value)
    }

    fn text_with_fields(
        &mut self,
        object: &LayoutObject,
        context: report::ContentContext,
    ) -> Result<report::ReportText, ReportError> {
        self.host.report_content(
            self.found,
            self.selected,
            self.occurrence,
            self.schema,
            object,
            context,
        )
    }

    fn container(
        &mut self,
        object: &LayoutObject,
        context: report::ContentContext,
    ) -> Result<Option<std::sync::Arc<om_data::calc::eval::StoredContainer>>, ReportError> {
        self.host.report_container(
            self.found,
            self.selected,
            self.occurrence,
            self.schema,
            object,
            context,
        )
    }

    fn hidden(
        &mut self,
        object: &LayoutObject,
        context: report::ContentContext,
    ) -> Result<bool, ReportError> {
        use report::visibility;
        let record = self.host.report_at(self.found, self.selected, context);
        let occurrence = self.occurrence;
        let (hidden, failed) = self.failed_reads(|content| {
            content.checked_calculation(visibility::unresolved, |host| {
                visibility::hidden(host, object, occurrence, record, context)
            })
        });
        // In output, even where `IsValid` or `IsEmpty` turned it into an
        // answer.
        match hidden {
            Ok(_) if failed && self.output => Err(visibility::unresolved()),
            hidden => hidden,
        }
    }

    fn conditions(
        &mut self,
        object: &LayoutObject,
        context: report::ContentContext,
    ) -> Result<Option<Vec<usize>>, ReportError> {
        if self.output {
            return self.checked_conditions(object, context);
        }
        self.host
            .report_conditions(
                self.found,
                self.selected,
                self.occurrence,
                self.schema,
                object,
                context,
            )
            .map(Some)
    }

    fn checked_conditions(
        &mut self,
        object: &LayoutObject,
        context: report::ContentContext,
    ) -> Result<Option<Vec<usize>>, ReportError> {
        let unresolved = || {
            ReportError::unsupported("A report field's conditional format could not be evaluated")
        };
        let record = self.host.report_at(self.found, self.selected, context);
        let (occurrence, schema) = (self.occurrence, self.schema);
        let (text, text_failed) = self.failed_reads(|content| {
            (content.host).pdf_text(object, occurrence, record, context, schema)
        });
        let (text, own) = text?;
        let at = report::in_row(Context::record(self.occurrence, record), context.portal)
            .with_self(own.unwrap_or_else(|| Value::text(text.value)));
        let at = report::format_context(object, at);
        let uuid = || {
            object
                .uuid
                .as_ref()
                .map(om_data::host::layout_objects::uuid_text)
        };
        let (held, failed) = self.failed_reads(|content| {
            content.checked_calculation(unresolved, |host| {
                host.layout_object = uuid();
                Ok(Some(om_data::host::layout::conditions(host, object, &at)))
            })
        });
        // In output, as for hide conditions. The text read above is Self:
        // its failed read counts when a condition may read it, and so does
        // a read of what the source withholds.
        let reads_self = (object.calcs.conditions.iter())
            .filter_map(|c| c.formula.as_ref())
            .any(|f| f.polish.may_read_self());
        let withheld = || {
            let bound = object.field_spec().and_then(|spec| {
                Some((om_layout::occurrence_id(spec.table_key)?, spec.field_id()?))
            });
            bound.is_some_and(|(occurrence, field)| {
                let withheld = self
                    .host
                    .file(|file| file.withheld(occurrence, record, field));
                withheld.unwrap_or(true)
            })
        };
        match held {
            Ok(_) if self.output && (failed || (reads_self && (text_failed || withheld()))) => {
                Err(unresolved())
            }
            held => held,
        }
    }

    fn checkbox_values(&self, object: &LayoutObject) -> Result<Vec<&str>, ReportError> {
        report::checkbox::values(self.schema, object)
    }

    fn front_panel(&mut self, control: &LayoutObject) -> Option<u64> {
        self.panels.get(&control.id).copied()
    }

    fn portal_records(
        &mut self,
        portal: &LayoutObject,
        context: report::ContentContext,
    ) -> Result<Option<Vec<u64>>, ReportError> {
        self.host
            .report_portal_records(self.found, self.selected, self.occurrence, portal, context)
            .map(Some)
    }
}
