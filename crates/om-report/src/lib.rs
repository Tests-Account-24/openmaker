//! The interface between a host's data and OpenMaker's report renderer:
//! what a report asks of the records it prints ([`ReportContent`]), in
//! which record, page, group and portal row it asks ([`ContentContext`]),
//! and what rendering gives back ([`PdfReport`], [`ReportError`]).
//!
//! The renderer itself is the desktop client's (`om_gui::report`), for
//! the layout styles it draws with. This crate holds only what does not
//! depend on it, so that a host other than the desktop, OpenMaker Server's
//! Save Records as PDF, can give its own content
//! ([#104](https://github.com/OpenMaker-Dev/openmaker/issues/104)).

use std::sync::Arc;

use om_layout::pagination::ReportPlan;
use om_layout::{BreakField, LayoutObject};

#[derive(Clone, Debug)]
pub struct ReportError {
    pub code: i32,
    pub message: String,
}
impl ReportError {
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self {
            code: 3,
            message: message.into(),
        }
    }
}

/// What a viewer shows beside the page when it opens the PDF: Save Records
/// as PDF's restored Initial View option (script-steps.md 11.7, its values
/// as Create PDF's `View` names them in 12.5), written as the catalog's
/// `/PageMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PdfView {
    /// 0 Page Only: no `/PageMode`, the PDF default (`/UseNone`).
    #[default]
    PageOnly,
    /// 1 Bookmarks Panel and Page: `/UseOutlines`.
    Bookmarks,
    /// 2 Pages Panel and Page: `/UseThumbs`.
    Pages,
}

/// The planned document and its complete, validated PDF. No file I/O is done.
#[derive(Debug)]
pub struct PdfReport {
    pub plan: ReportPlan,
    pub bytes: Vec<u8>,
}

/// Independent coordinates for content evaluation. A once-only part or footer
/// may reuse a record on a different physical page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentContext {
    /// Index in the selected records, in found-set order. A sub-summary
    /// part's is its group's first (leading) or last (trailing) record.
    pub record: usize,
    /// Zero-based physical page, independent of the record's first placement.
    pub page: usize,
    /// A sub-summary part's break field: its summary fields read the
    /// record's group (`GetSummary`) rather than the whole found set.
    pub group: Option<BreakField>,
    /// The portal row an object prints in: its fields read the row's
    /// related record.
    pub portal: Option<PortalRowContext>,
}

/// `context` in portal row `row`, as Browse evaluates a portal row's
/// objects: the row's record of the portal's occurrence, and its number.
pub fn in_row(
    context: om_data::calc::eval::Context,
    row: Option<PortalRowContext>,
) -> om_data::calc::eval::Context {
    match row {
        Some(row) => context
            .with_portal(row.occurrence, row.record)
            .with_portal_row_number(row.number as u64),
        None => context,
    }
}

/// A portal row's related record: what Browse's portal rows evaluate in
/// (`Context::with_portal`, row number from 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortalRowContext {
    pub occurrence: u64,
    pub record: u64,
    pub number: usize,
}

/// Display text and the UTF-8 byte range of each merge field's replacement,
/// in stored order (including empty replacements). A plain text source
/// supplies no ranges and cannot render changes of weight across fields.
#[derive(Default)]
pub struct ReportText {
    pub value: String,
    pub fields: Vec<std::ops::Range<usize>>,
}

impl From<String> for ReportText {
    fn from(value: String) -> Self {
        Self {
            value,
            fields: Vec::new(),
        }
    }
}

/// What a report shows of its objects for a record: the text of a text,
/// button or field object, the data of a container field, whether an
/// object is hidden and the conditional formats that hold for it. A
/// closure gives text only. It refuses hide conditions and conditional
/// formatting and prints container fields as their text.
pub trait ReportContent {
    /// For a checkbox set return the field's value before layout formatting.
    /// Each complete line selects a stored choice.
    fn text(
        &mut self,
        object: &LayoutObject,
        context: ContentContext,
    ) -> Result<String, ReportError>;

    /// Keep replacement boundaries for character styles on merged text.
    fn text_with_fields(
        &mut self,
        object: &LayoutObject,
        context: ContentContext,
    ) -> Result<ReportText, ReportError> {
        self.text(object, context).map(Into::into)
    }

    /// The data a field object shows when it is a container field holding
    /// data, its streams loaded; `None` for other objects and empty fields.
    /// A missing or pending value is an error, as for text.
    fn container(
        &mut self,
        _object: &LayoutObject,
        _context: ContentContext,
    ) -> Result<Option<Arc<om_data::calc::eval::StoredContainer>>, ReportError> {
        Ok(None)
    }

    /// Called only for an active Hide object when calculation. A source
    /// that cannot decide must refuse before the object enters the page.
    fn hidden(
        &mut self,
        _object: &LayoutObject,
        _context: ContentContext,
    ) -> Result<bool, ReportError> {
        Err(ReportError::unsupported(
            "This report source cannot evaluate hide conditions",
        ))
    }

    /// The conditional formats of `object` whose condition holds for the
    /// record and page, as indexes into `calcs.conditions` in stored order;
    /// `None` when this source does not evaluate them.
    fn conditions(
        &mut self,
        _object: &LayoutObject,
        _context: ContentContext,
    ) -> Result<Option<Vec<usize>>, ReportError> {
        Ok(None)
    }

    /// Formats for shrinking fields and fields showing several repetitions.
    /// Sources that can give fallback answers must refuse incomplete reads here.
    fn checked_conditions(
        &mut self,
        object: &LayoutObject,
        context: ContentContext,
    ) -> Result<Option<Vec<usize>>, ReportError> {
        self.conditions(object, context)
    }

    /// The related records `portal` shows for the record in `context`, in
    /// display order, before applying the initial row and visible row count.
    /// `None` when this source does not read
    /// them. A pending read is an error, as for text.
    fn portal_records(
        &mut self,
        _portal: &LayoutObject,
        _context: ContentContext,
    ) -> Result<Option<Vec<u64>>, ReportError> {
        Ok(None)
    }

    /// The accessible custom list of a checkbox set, in display order.
    /// Its labels are the stored choices. A text-only source cannot
    /// substitute the field's value for the list.
    fn checkbox_values(&self, _object: &LayoutObject) -> Result<Vec<&str>, ReportError> {
        Err(ReportError::unsupported(
            "This report source cannot read checkbox choices",
        ))
    }

    /// The panel tab control `control` shows in the window the report is
    /// for; `None` to print the one it first shows.
    fn front_panel(&mut self, _control: &LayoutObject) -> Option<u64> {
        None
    }
}

impl<F> ReportContent for F
where
    F: FnMut(&LayoutObject, ContentContext) -> Result<String, ReportError>,
{
    fn text(
        &mut self,
        object: &LayoutObject,
        context: ContentContext,
    ) -> Result<String, ReportError> {
        self(object, context)
    }
}

impl From<String> for ReportError {
    fn from(message: String) -> Self {
        Self::unsupported(message)
    }
}
