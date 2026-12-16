//! Render the generated report at actual size. A Windows print queue
//! need not accept raw PDF. Send the driver a raster for each selected
//! page and apply the choices from OpenMaker's Print dialog.

use std::io::Read;
use std::path::Path;

use exprim_core::print::{
    print_document_with, spool::windows::WindowsSpooler, ComposeOptions, Orientation, PaperSize,
    PrintOptions, PrintRequest, PrinterId, PrinterInfo, Scaling, Spooler,
};

use super::{print_error, Dispatcher, Options, PageRange, PageSize, ReportError};

pub(super) struct Windows;
const DPI: f64 = 300.0;
const MAX_PIXELS: u64 = 32_000_000;
const MAX_PDF: u64 = 128 * 1024 * 1024;

fn queues(spooler: &WindowsSpooler) -> Result<Vec<PrinterInfo>, ReportError> {
    spooler
        .printers()
        .map_err(|e| print_error(format!("Could not list Windows printers: {e}")))
}

// The queue may have disappeared while the dialog was open. Only a
// request for the default printer may use the current default.
fn destination(queues: Vec<PrinterInfo>, name: Option<&str>) -> Result<PrinterId, ReportError> {
    queues
        .into_iter()
        .find(|q| match name {
            Some(name) => q.id.as_str() == name,
            None => q.is_default,
        })
        .map(|q| q.id)
        .ok_or_else(|| match name {
            Some(_) => print_error("The selected Windows printer is no longer available"),
            None => print_error("Windows has no default printer"),
        })
}

fn settings(options: &Options, page: &PageSize) -> PrintOptions {
    let (w, h) = page.sheet();
    let (width, height) = (w.min(h), w.max(h));
    // Pro also writes ISO sizes rounded to whole points. Use the
    // driver's standard media code for either representation.
    let paper = [
        PaperSize::Letter,
        PaperSize::Legal,
        PaperSize::Tabloid,
        PaperSize::A3,
        PaperSize::A4,
        PaperSize::A5,
    ]
    .into_iter()
    .find(|size| {
        let (x, y) = size.size();
        (width - x).abs() <= 0.5 && (height - y).abs() <= 0.5
    })
    .unwrap_or(PaperSize::Custom { width, height });
    PrintOptions {
        paper,
        orientation: if w > h {
            Orientation::Landscape
        } else {
            Orientation::Portrait
        },
        // Page Setup's scale is already in the PDF.
        scaling: Scaling::ActualSize,
        copies: options.copies,
        range: match options.pages {
            PageRange::All => exprim_core::print::PageRange::All,
            PageRange::Range { from, to } => exprim_core::print::PageRange::Spans(vec![(from, to)]),
        },
        ..Default::default()
    }
}

impl Dispatcher for Windows {
    fn printers(&self) -> Result<Vec<String>, ReportError> {
        let mut names: Vec<_> = queues(&WindowsSpooler::new())?
            .into_iter()
            .map(|q| q.id.0)
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    fn submit(
        &self,
        pdf: &Path,
        options: &Options,
        page: &PageSize,
        title: &str,
    ) -> Result<(), ReportError> {
        options.validate()?;
        // The compositor holds the document and a sheet bitmap in
        // memory. Check both limits before the driver opens a job.
        let settings = settings(options, page);
        let (width, height) = settings.paper.size();
        let pixels = |pt: f64| (pt * DPI / 72.0).ceil();
        if pixels(width) * pixels(height) > MAX_PIXELS as f64 {
            return Err(ReportError::unsupported(
                "Windows print sheet exceeds 32 million pixels",
            ));
        }
        let spooler = WindowsSpooler::new();
        let printer = destination(queues(&spooler)?, options.printer.as_deref())?;
        let mut bytes = Vec::new();
        std::fs::File::open(pdf)
            .and_then(|file| file.take(MAX_PDF + 1).read_to_end(&mut bytes))
            .map_err(|e| ReportError {
                code: 801,
                message: format!("Could not read the temporary print report: {e}"),
            })?;
        if bytes.len() as u64 > MAX_PDF {
            return Err(ReportError::unsupported(
                "Windows print report exceeds 128 MiB",
            ));
        }
        let job = PrintRequest {
            printer: &printer,
            title,
            pdf_bytes: bytes.into(),
            password: None,
            options: &settings,
            compose: Some(ComposeOptions {
                dpi: DPI,
                max_pixels: MAX_PIXELS,
                ..Default::default()
            }),
        };
        print_document_with(&spooler, &job)
            .map(|_| ())
            .map_err(|e| print_error(format!("Windows could not print the report: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_selection_never_prints_on_the_default_queue() {
        let printer = PrinterInfo {
            id: PrinterId::new("Default"),
            description: None,
            location: None,
            is_default: true,
            accepting_jobs: true,
        };
        assert!(destination(vec![printer.clone()], Some("Removed")).is_err());
        assert_eq!(
            destination(vec![printer], None).unwrap().as_str(),
            "Default"
        );
    }

    #[test]
    fn a_scaled_landscape_report_uses_physical_sheets_and_page_numbers() {
        let page = PageSize {
            width: 1684.0,
            height: 1190.0,
            scale: 0.5,
            ..Default::default()
        };
        let options = Options {
            pages: PageRange::Range { from: 2, to: 2 },
            copies: 3,
            ..Default::default()
        };
        let job = settings(&options, &page);
        assert_eq!(job.paper, PaperSize::A4);
        assert_eq!(job.orientation, Orientation::Landscape);
        assert_eq!(job.scaling, Scaling::ActualSize);
        assert_eq!(job.copies, 3);
        assert_eq!(
            job.range,
            exprim_core::print::PageRange::Spans(vec![(2, 2)])
        );
    }
}
