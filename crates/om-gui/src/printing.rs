//! Portable print choices and the synchronous OS spool boundary. The caller
//! owns the temporary PDF until `submit` returns; success means queued, not
//! physically printed. A virtual printer can prompt for an output file.
use std::path::Path;
#[cfg(any(not(windows), test))]
use std::process::Command;
#[cfg(not(windows))]
use std::process::Stdio;
use std::sync::Arc;

use crate::report::ReportError;
use om_layout::{pagination::PageSize, paper::PaperSettings};

#[cfg(windows)]
mod windows;

/// Inclusive physical pages in the complete, calculated report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PageRange {
    #[default]
    All,
    Range {
        from: u32,
        to: u32,
    },
}
impl PageRange {
    fn validate(self) -> Result<(), ReportError> {
        if let Self::Range { from, to } = self {
            if from == 0 || from > to || to > i32::MAX as u32 {
                return Err(ReportError::unsupported(
                    "Enter positive whole page numbers with From <= To (maximum 2147483647)",
                ));
            }
        }
        Ok(())
    }

    pub fn validate_for_pages(self, pages: usize) -> Result<(), ReportError> {
        self.validate()?;
        if let Self::Range { to, .. } = self {
            if to as usize > pages {
                return Err(ReportError::unsupported(format!(
                    "The report has {pages} physical pages; choose a range within 1-{pages}"
                )));
            }
        }
        Ok(())
    }

    #[cfg(any(not(windows), test))]
    fn cups_option(self) -> String {
        // lp merges destination defaults, so All also needs an explicit range.
        match self {
            Self::All => "page-ranges=1-2147483647".into(),
            Self::Range { from, to } => format!("page-ranges={from}-{to}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Options {
    pub printer: Option<String>,
    pub copies: u16,
    pub current_record: bool,
    pub pages: PageRange,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            printer: None,
            copies: 1,
            current_record: false,
            pages: PageRange::All,
        }
    }
}
impl Options {
    pub fn validate(&self) -> Result<(), ReportError> {
        if !(1..=999).contains(&self.copies) {
            return Err(ReportError::unsupported("Print supports 1–999 copies"));
        }
        if self
            .printer
            .as_ref()
            .is_some_and(|p| p.is_empty() || p.chars().any(char::is_control))
        {
            return Err(ReportError::unsupported("Invalid printer destination"));
        }
        self.pages.validate()
    }

    pub fn restored(bytes: &[u8], current_record: bool) -> Result<(Self, Consent), ReportError> {
        let (common, consent) = PrintRecord::Settings.read(bytes)?;
        if common.len() != 11 {
            return Err(ReportError::unsupported("Invalid common print settings"));
        }
        let word = |n| u16::from_be_bytes([common[n], common[n + 1]]);
        // The final Comm word can also be 0 when a macOS ticket follows
        // (script-steps.md 11.6). Only offer that value for review.
        if word(0) != 0
            || !matches!(word(2), 0 | 1)
            || !matches!(word(4), 9999 | 65535)
            || common[8] != 1
            || !(word(9) == 1 || (consent != Consent::None && word(9) == 0))
        {
            return Err(ReportError::unsupported(
                "Restored Print page ranges, numbering offsets and undecoded common options are unsupported",
            ));
        }
        let options = Self {
            copies: word(6),
            current_record,
            ..Default::default()
        };
        options.validate()?;
        Ok((options, consent))
    }
}

/// Which departures from a saved job the user must approve. No native
/// settings or saved destination cross the dialog or dispatch boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Consent {
    None,
    PrinterDefaults,
    ReplacePrinter,
}

pub(crate) enum PrintRecord {
    Settings,
    Paper,
}

impl PrintRecord {
    /// Return the common settings and whether the user must explicitly
    /// choose portable settings. Never hand the native payload to a driver.
    pub fn read(self, bytes: &[u8]) -> Result<(&[u8], Consent), ReportError> {
        if bytes.len() > 1024 * 1024 {
            return Err(ReportError::unsupported("Print record exceeds 1 MiB"));
        }
        let mut rest = bytes;
        let common = print_chunk(&mut rest, b"Comm")?;
        if rest.is_empty() {
            return Ok((common, Consent::None));
        }
        // Named tickets in 11.6 have both PrNm and M_PD, only in 88.
        let named = matches!(self, Self::Settings) && rest.starts_with(b"PrNm");
        if named && !valid_printer_name(print_chunk(&mut rest, b"PrNm")?) {
            return Err(ReportError::unsupported("Unsupported saved printer name"));
        }
        let ticket = print_chunk(&mut rest, b"M_PM")?;
        if !ticket.starts_with(b"<?xml ") || !ticket.trim_ascii_end().ends_with(b"</plist>") {
            return Err(ReportError::unsupported(
                "Unsupported saved printer or print settings",
            ));
        }
        let consent = if named {
            if !postscript_descriptor(print_chunk(&mut rest, b"M_PD")?) {
                return Err(ReportError::unsupported(
                    "Unsupported saved printer descriptor",
                ));
            }
            Consent::ReplacePrinter
        } else {
            Consent::PrinterDefaults
        };
        let copies = match self {
            Self::Settings => 1,
            Self::Paper => 2,
        };
        for _ in 0..copies {
            if rest.is_empty() {
                break;
            }
            if print_chunk(&mut rest, b"MMod")? != common {
                return Err(ReportError::unsupported(
                    "Unsupported or conflicting native print settings",
                ));
            }
        }
        if !rest.is_empty() {
            return Err(ReportError::unsupported("Unexpected extra print settings"));
        }
        Ok((common, consent))
    }
}

// Only the two observed header prefixes. Check the inferred count and
// UTF-32BE scalars in place, without ever constructing a destination.
fn valid_printer_name(bytes: &[u8]) -> bool {
    let (words, tail) = bytes.as_chunks::<4>();
    let mut words = words.iter().copied().map(u32::from_be_bytes);
    let prefix = match words.next() {
        Some(3) => words.by_ref().take(4).eq([3, 3, 0, 0]),
        Some(2) => words.by_ref().take(3).eq([1, 1, 0]),
        _ => false,
    };
    let count = words.next();
    if !tail.is_empty() || !prefix || count != Some(words.len() as u32) {
        return false;
    }
    let mut nonblank = false;
    for word in words {
        let Some(ch) = char::from_u32(word).filter(|c| !c.is_control()) else {
            return false;
        };
        nonblank |= !ch.is_whitespace();
    }
    nonblank
}

fn postscript_descriptor(bytes: &[u8]) -> bool {
    let Some(text) = bytes
        .strip_prefix(b"\0\x01\0\0\0\x2e\xff\xfe")
        .and_then(|b| b.strip_suffix(&[0; 4]))
    else {
        return false;
    };
    text.iter().copied().eq("application/postscript"
        .encode_utf16()
        .flat_map(u16::to_le_bytes))
}

fn print_chunk<'a>(bytes: &mut &'a [u8], tag: &[u8; 4]) -> Result<&'a [u8], ReportError> {
    let truncated = || ReportError::unsupported("Truncated print chunk");
    let rest = bytes.strip_prefix(tag).ok_or_else(|| {
        ReportError::unsupported("Unsupported saved printer or unexpected print chunk")
    })?;
    let (length, rest) = rest.split_first_chunk().ok_or_else(truncated)?;
    let (payload, rest) = rest
        .split_at_checked(u32::from_be_bytes(*length) as usize)
        .ok_or_else(truncated)?;
    *bytes = rest;
    Ok(payload)
}

/// The bytes of a step's stored print record (`87`, `88`), with its
/// declared and stored sizes checked before they are put together: a
/// hostile record can declare 4 GiB in a few bytes.
pub(crate) fn stored_record(
    node: &om_data::runtime::OwnedNode,
) -> Result<std::borrow::Cow<'_, [u8]>, ReportError> {
    let declared = node
        .children
        .first()
        .and_then(|n| n.value.as_deref())
        .and_then(|v| v.get(..4))
        .map(|v| u32::from_be_bytes(v.try_into().unwrap()) as usize);
    let actual = node.value.as_ref().map_or_else(
        || {
            node.children
                .iter()
                .filter_map(|n| n.value.as_ref())
                .map(Vec::len)
                .sum()
        },
        Vec::len,
    );
    if actual > 1024 * 1024 || declared.is_some_and(|n| n > 1024 * 1024) {
        return Err(ReportError::unsupported("Print record exceeds 1 MiB"));
    }
    om_data::scripts::node_bytes(node)
        .ok_or_else(|| ReportError::unsupported("Malformed print record storage"))
}

/// Where a stored Print record (`88`, script-steps.md 11.6) keeps the
/// records to print besides the step value: the digit of
/// `printStyleSetting` in the macOS `M_PM` property list, 1 records being
/// browsed, 2 current record [O: #843's FileMaker Pro twins]. Its offset in
/// `bytes` and the choice; `None` unless the chunks read and one `M_PM`
/// holds exactly one such key, set to 1 or 2, and no comment or CDATA
/// section that could hold a key that is not the setting (Pro's have none).
pub(crate) fn print_style(bytes: &[u8]) -> Option<(usize, u8)> {
    const KEY: &[u8] = b"<key>printStyleSetting</key>";
    const INTEGER: &[u8] = b"<integer>";
    let mut rest = bytes;
    let mut at = 0;
    let mut found = None;
    while !rest.is_empty() {
        let header = rest.get(..8)?;
        let len = u32::from_be_bytes(header[4..8].try_into().ok()?) as usize;
        let payload = rest.get(8..)?.get(..len)?;
        if &header[..4] == b"M_PM" {
            let has = |text: &[u8]| payload.windows(text.len()).any(|w| w == text);
            if has(b"<!--") || has(b"<![CDATA[") {
                return None;
            }
            let mut keys = (0..payload.len()).filter(|&i| payload[i..].starts_with(KEY));
            let (Some(key), None, None) = (keys.next(), keys.next(), found) else {
                return None;
            };
            let mut i = key + KEY.len();
            while payload.get(i).is_some_and(u8::is_ascii_whitespace) {
                i += 1;
            }
            let value = payload.get(i..)?.strip_prefix(INTEGER)?;
            let digit = *value.first()?;
            if !matches!(digit, b'1' | b'2') || !value[1..].starts_with(b"</integer>") {
                return None;
            }
            found = Some((at + 8 + i + INTEGER.len(), digit - b'0'));
        }
        at += 8 + len;
        rest = &rest[8 + len..];
    }
    found
}

/// `node`, a step's stored Print record, with its `printStyleSetting`
/// ([`print_style`]) set to `choice`, 1 or 2: one byte changes, in the
/// piece of the stored value that holds it, and the rest stays as stored.
pub(crate) fn with_print_style(
    node: &om_data::runtime::OwnedNode,
    choice: u8,
) -> Option<om_data::runtime::OwnedNode> {
    if !matches!(choice, 1 | 2) {
        return None;
    }
    let (offset, _) = print_style(&stored_record(node).ok()?)?;
    let digit = b'0' + choice;
    let mut out = node.clone();
    if let Some(value) = &mut out.value {
        *value.get_mut(offset)? = digit;
        return Some(out);
    }
    // A long value: a header piece, then its bytes in order.
    let mut start = 0;
    for piece in out.children.iter_mut().skip(1) {
        let value = piece.value.as_mut()?;
        if offset < start + value.len() {
            value[offset - start] = digit;
            return Some(out);
        }
        start += value.len();
    }
    None
}

/// The settings accepted for one job. They never go through the file's
/// Page Setup save path, even when the script restored its own sheet.
#[derive(Clone, Debug)]
pub(crate) struct Selection {
    pub options: Options,
    pub paper: PaperSettings,
    pub consent: Consent,
}

#[derive(Clone, Debug)]
pub(crate) struct Dialog {
    pub paper: PaperSettings,
    paper_choices: Option<PaperChoices>,
    pub options: Options,
    pub printers: Vec<String>,
    consent: Consent,
    agreed: bool,
    all_pages: bool,
    from: String,
    to: String,
}

#[derive(Clone, Debug)]
struct PaperChoices {
    setup: PaperSettings,
    saved: PaperSettings,
}

impl Dialog {
    pub fn new(
        options: Options,
        printers: Vec<String>,
        consent: Consent,
        paper: PaperSettings,
    ) -> Self {
        let (all_pages, from, to) = match options.pages {
            PageRange::All => (true, 1, 1),
            PageRange::Range { from, to } => (false, from, to),
        };
        Self {
            options,
            printers,
            paper,
            paper_choices: None,
            consent,
            agreed: false,
            all_pages,
            from: from.to_string(),
            to: to.to_string(),
        }
    }

    /// When replacing a printer, the session and the step can describe
    /// different sheets. Keep both available after edits to the job.
    pub fn use_setup(&mut self, setup: &PaperSettings) {
        if *setup != self.paper {
            self.paper_choices = Some(PaperChoices {
                saved: std::mem::replace(&mut self.paper, setup.clone()),
                setup: setup.clone(),
            });
        }
    }

    fn accepted_options(&self) -> Result<Options, ReportError> {
        self.paper.validate().map_err(ReportError::unsupported)?;
        let mut options = self.options.clone();
        options.pages = if self.all_pages {
            PageRange::All
        } else {
            let parse = |text: &str| {
                text.trim().parse::<u32>().map_err(|_| {
                    ReportError::unsupported("Enter positive whole page numbers in From and To")
                })
            };
            PageRange::Range {
                from: parse(&self.from)?,
                to: parse(&self.to)?,
            }
        };
        options.validate()?;
        Ok(options)
    }
}

pub(crate) fn dialog(ui: &mut egui::Ui, dialog: &mut Dialog) -> Option<crate::scripting::Answer> {
    use crate::{scripting::Answer, widgets};
    // A focused control can consume Return and give up focus or close a
    // popup during this pass. Decide before drawing any of those controls.
    let default_print = dialog.consent != Consent::ReplacePrinter
        && !ui.ctx().egui_wants_keyboard_input()
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.input(|i| i.key_pressed(egui::Key::Enter));
    ui.heading("Print");
    ui.label("All choices apply to this print job only.");
    let toggled = egui::ScrollArea::vertical()
        .max_height((ui.ctx().content_rect().height() - 150.0).max(100.0))
        .auto_shrink([false, true])
        .show(ui, |ui| print_controls(ui, dialog))
        .inner;
    let accepted = dialog.accepted_options();
    if let Err(error) = &accepted {
        ui.colored_label(ui.visuals().error_fg_color, &error.message);
    }
    ui.label("Cancel stops before submission. Manage queued jobs in your OS print queue.");
    let ready = accepted.is_ok() && (dialog.consent == Consent::None || dialog.agreed) && !toggled;
    let mut answer = None;
    ui.horizontal(|ui| {
        if widgets::dialog_button(ui, "Cancel", false, true).clicked()
            || ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            answer = Some(Answer::Print(None));
        }
        if (widgets::dialog_button(ui, "Print", true, ready).clicked() || default_print)
            && ready
            && answer.is_none()
        {
            if let Ok(options) = accepted {
                answer = Some(Answer::Print(Some(Selection {
                    options,
                    paper: dialog.paper.clone(),
                    consent: dialog.consent,
                })));
            }
        }
    });
    answer
}

/// Keep the action buttons in view on smaller windows. Return whether
/// consent changed so the same keypress cannot also submit the job.
fn print_controls(ui: &mut egui::Ui, dialog: &mut Dialog) -> bool {
    egui::ComboBox::from_label("Printer")
        .selected_text(
            dialog
                .options
                .printer
                .as_deref()
                .unwrap_or("System default"),
        )
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut dialog.options.printer, None, "System default");
            for printer in &dialog.printers {
                ui.selectable_value(&mut dialog.options.printer, Some(printer.clone()), printer);
            }
        });
    ui.horizontal(|ui| {
        let label = ui.label("Copies");
        ui.add(egui::DragValue::new(&mut dialog.options.copies).range(1..=999))
            .labelled_by(label.id);
    });
    ui.separator();
    if let Some(choices) = &dialog.paper_choices {
        ui.horizontal(|ui| {
            ui.label("Start with");
            ui.selectable_value(&mut dialog.paper, choices.setup.clone(), "Page Setup");
            ui.selectable_value(&mut dialog.paper, choices.saved.clone(), "Script paper");
        });
    }
    crate::page_setup::paper_controls(ui, &mut dialog.paper);
    ui.separator();
    ui.radio_value(
        &mut dialog.options.current_record,
        false,
        "Records being browsed",
    );
    ui.radio_value(&mut dialog.options.current_record, true, "Current record");
    ui.separator();
    ui.radio_value(&mut dialog.all_pages, true, "All pages");
    ui.radio_value(&mut dialog.all_pages, false, "Page range");
    ui.add_enabled_ui(!dialog.all_pages, |ui| {
        ui.horizontal(|ui| {
            let from = ui.label("From");
            ui.add(egui::TextEdit::singleline(&mut dialog.from).desired_width(75.0))
                .labelled_by(from.id);
            let to = ui.label("To");
            ui.add(egui::TextEdit::singleline(&mut dialog.to).desired_width(75.0))
                .labelled_by(to.id);
        });
    });
    ui.label("Count pages after applying the selected paper and scale.");
    ui.label("The range must fit the report generated after record commit.");
    #[cfg(windows)]
    ui.label("This job requests single-sided color printing and collated copies.");
    match dialog.consent {
        Consent::None => {
            #[cfg(not(windows))]
            ui.label("Driver finishing options use the queue defaults.");
            false
        }
        Consent::PrinterDefaults => {
            ui.label("OpenMaker can’t restore this script’s macOS printer settings.");
            ui.checkbox(
                &mut dialog.agreed,
                "Keep the choices above and use printer defaults for other settings",
            )
            .changed()
        }
        Consent::ReplacePrinter => {
            ui.label("OpenMaker can’t restore the saved printer or its macOS settings.");
            ui.label("The printer above will use its defaults for unsupported settings.");
            ui.checkbox(
                &mut dialog.agreed,
                "Replace the saved printer and discard unsupported settings for this job",
            )
            .changed()
        }
    }
}

pub(crate) trait Dispatcher: Send + Sync {
    fn printers(&self) -> Result<Vec<String>, ReportError>;
    fn submit(
        &self,
        pdf: &Path,
        options: &Options,
        paper: &PageSize,
        title: &str,
    ) -> Result<(), ReportError>;
}

pub(crate) fn default_dispatcher() -> Arc<dyn Dispatcher> {
    // Every unit/headless test is hardware-isolated even if it accidentally
    // exercises Print. Integration tests inject their own recording fake.
    #[cfg(test)]
    if cfg!(test) {
        return Arc::new(tests::Fake::default());
    }
    #[cfg(windows)]
    let dispatcher = windows::Windows;
    #[cfg(not(windows))]
    let dispatcher = Cups;
    Arc::new(dispatcher)
}
#[cfg(not(windows))]
struct Cups;
fn print_error(message: impl Into<String>) -> ReportError {
    ReportError {
        code: 600,
        message: message.into(),
    }
}
#[cfg(not(windows))]
fn run(command: &mut Command) -> Result<Vec<u8>, ReportError> {
    let output = command
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| print_error(format!("Could not run the CUPS printing command: {e}")))?;
    if !output.status.success() {
        return Err(print_error(format!(
            "CUPS failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}
#[cfg(any(not(windows), test))]
fn lp_command(pdf: &Path, options: &Options, paper: &PageSize, title: &str) -> Command {
    let mut command = Command::new("/usr/bin/lp");
    if let Some(printer) = &options.printer {
        command.arg("-d").arg(printer);
    }
    command
        .arg("-n")
        .arg(options.copies.to_string())
        .arg("-t")
        .arg(title);
    // The sheet, not the page in layout points (Page Setup's scale).
    let (sheet_width, sheet_height) = paper.sheet();
    let (w, h) = (sheet_width.min(sheet_height), sheet_width.max(sheet_height));
    let media = [
        (612.0, 792.0, "Letter"),
        (612.0, 1008.0, "Legal"),
        (792.0, 1224.0, "Tabloid"),
        (595.2756, 841.8898, "A4"),
        (841.8898, 1190.5512, "A3"),
        (419.5276, 595.2756, "A5"),
    ]
    .into_iter()
    .find(|(a, b, _)| (w - a).abs() < 0.1 && (h - b).abs() < 0.1)
    .map_or_else(
        || format!("Custom.{w:.4}x{h:.4}"),
        |(_, _, name)| name.into(),
    );
    command.arg("-o").arg(format!("media={media}"));
    command.arg("-o").arg(if sheet_width > sheet_height {
        "orientation-requested=4"
    } else {
        "orientation-requested=3"
    });
    // Override inherited ranges for both default and explicit destinations.
    command.arg("-o").arg(options.pages.cups_option());
    for option in [
        "print-scaling=none",
        "fit-to-page=false",
        "number-up=1",
        "ipp-attribute-fidelity=true",
    ] {
        command.arg("-o").arg(option);
    }
    command.arg("--").arg(pdf);
    command
}
#[cfg(not(windows))]
impl Dispatcher for Cups {
    fn printers(&self) -> Result<Vec<String>, ReportError> {
        if !cfg!(any(target_os = "macos", target_os = "linux")) {
            return Err(ReportError::unsupported(
                "Desktop printing is supported only on macOS/Linux with CUPS",
            ));
        }
        let output = String::from_utf8(run(Command::new("/usr/bin/lpstat").arg("-e"))?)
            .map_err(|_| print_error("CUPS returned invalid destination text"))?;
        let mut names: Vec<_> = output
            .lines()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }
    fn submit(
        &self,
        pdf: &Path,
        options: &Options,
        paper: &PageSize,
        title: &str,
    ) -> Result<(), ReportError> {
        if !cfg!(any(target_os = "macos", target_os = "linux")) {
            return Err(ReportError::unsupported(
                "Desktop printing is supported only on macOS/Linux with CUPS",
            ));
        }
        options.validate()?;
        // lp synchronously transfers the file to the spooler before exiting.
        // Never shell-expand destination names, titles or temporary paths.
        run(&mut lp_command(pdf, options, paper, title))?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;
    #[derive(Clone, Debug)]
    pub struct Job {
        pub path: std::path::PathBuf,
        pub bytes: Vec<u8>,
        pub options: Options,
        pub title: String,
    }
    #[derive(Default)]
    pub struct Fake {
        pub jobs: Mutex<Vec<Job>>,
        pub fail: Mutex<bool>,
    }
    impl Dispatcher for Fake {
        fn printers(&self) -> Result<Vec<String>, ReportError> {
            Ok(vec!["Synthetic;$(literal)".into()])
        }
        fn submit(
            &self,
            pdf: &Path,
            options: &Options,
            _: &PageSize,
            title: &str,
        ) -> Result<(), ReportError> {
            self.jobs.lock().unwrap().push(Job {
                path: pdf.into(),
                bytes: std::fs::read(pdf).unwrap(),
                options: options.clone(),
                title: title.into(),
            });
            if *self.fail.lock().unwrap() {
                Err(print_error("Synthetic spooler rejection"))
            } else {
                Ok(())
            }
        }
    }
    pub const COMMON: &[u8] = b"Comm\x00\x00\x00\x0b\x00\x00\x00\x01\xff\xff\x00\x02\x01\x00\x01";
    /// Common words from the unnamed-printer step in script-steps.md
    /// 11.6. Replace the machine-specific ticket with a synthetic plist.
    pub fn mac_print_step() -> om_data::ScriptStep {
        let mut step = om_data::ScriptStep::new(43);
        step.flags = om_data::flag::RESTORE;
        step.value = 2;
        let settings = b"Comm\0\0\0\x0b\0\0\0\x01\x27\x0f\0\x01\x01\0\0";
        let paper = &crate::page_setup::tests::A4[..37];
        for (key, common) in [(0x87, paper), (0x88, settings.as_slice())] {
            let mut bytes = common.to_vec();
            let xml = br#"<?xml version="1.0"?><plist><dict/></plist>"#;
            bytes.extend_from_slice(b"M_PM");
            bytes.extend_from_slice(&(xml.len() as u32).to_be_bytes());
            bytes.extend_from_slice(xml);
            if key == 0x87 {
                for _ in 0..2 {
                    bytes.extend_from_slice(b"MMod");
                    bytes.extend_from_slice(&common[4..]);
                }
            }
            step.set_data_leaf(key, Some(om_data::scripts::bytes_node(&[key], &bytes)));
        }
        step
    }

    fn named_mac_settings(mirror: bool) -> Vec<u8> {
        let mut bytes = COMMON.to_vec();
        bytes[18] = 0;
        let common = bytes[8..].to_vec();
        let mut chunk = |tag: &[u8; 4], payload: &[u8]| {
            bytes.extend_from_slice(tag);
            bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            bytes.extend_from_slice(payload);
        };
        let header: &[u32] = if mirror {
            &[3, 3, 3, 0, 0, 15]
        } else {
            &[2, 1, 1, 0, 23]
        };
        let name = header
            .iter()
            .copied()
            .chain(std::iter::repeat_n(
                'X' as u32,
                *header.last().unwrap() as usize,
            ))
            .flat_map(u32::to_be_bytes)
            .collect::<Vec<_>>();
        chunk(b"PrNm", &name);
        chunk(b"M_PM", br#"<?xml version="1.0"?><plist><dict/></plist>"#);
        let mut descriptor = b"\0\x01\0\0\0\x2e\xff\xfe".to_vec();
        descriptor.extend(
            "application/postscript"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        descriptor.extend_from_slice(&[0; 4]);
        chunk(b"M_PD", &descriptor);
        if mirror {
            chunk(b"MMod", &common);
        }
        bytes
    }

    pub fn named_mac_print_step() -> om_data::ScriptStep {
        let mut step = mac_print_step();
        step.value = 1;
        step.set_data_leaf(
            0x88,
            Some(om_data::scripts::bytes_node(
                &[0x88],
                &named_mac_settings(true),
            )),
        );
        step
    }

    #[test]
    fn named_tickets_require_the_complete_settings_envelope() {
        for mirror in [true, false] {
            let bytes = named_mac_settings(mirror);
            let (options, consent) = Options::restored(&bytes, false).unwrap();
            assert_eq!(consent, Consent::ReplacePrinter);
            assert_eq!(options.printer, None);
            assert!(PrintRecord::Paper.read(&bytes).is_err());
            let ticket = bytes.windows(4).position(|tag| tag == b"M_PM").unwrap();
            let descriptor = bytes.windows(4).position(|tag| tag == b"M_PD").unwrap();
            let count = COMMON.len() + 8 + if mirror { 20 } else { 16 };
            assert!(Options::restored(&bytes[..descriptor], false).is_err());
            // Unknown header, mismatched count, invalid scalar, bad XML
            // envelope, altered media type, and conflicting mirror or tail.
            for index in [
                COMMON.len() + 8,
                count + 3,
                count + 4,
                ticket + 8,
                descriptor + 16,
                bytes.len() - 1,
            ] {
                let mut invalid = bytes.clone();
                invalid[index] ^= 0xff;
                assert!(Options::restored(&invalid, false).is_err());
            }
        }
    }

    #[test]
    fn print_common_options_and_cups_arguments_are_literal_and_bounded() {
        let (mut options, consent) = Options::restored(COMMON, true).unwrap();
        assert_eq!(consent, Consent::None);
        assert_eq!(options.copies, 2);
        assert!(options.current_record);
        let mut opaque = COMMON.to_vec();
        opaque.extend_from_slice(b"PrNm\0\0\0\x03raw");
        assert!(Options::restored(&opaque, false).is_err());
        let mut range = COMMON.to_vec();
        range[16] = 0;
        assert!(Options::restored(&range, false).is_err());
        assert!(Options::restored(&COMMON[..18], false).is_err());
        options.printer = Some("Synthetic;$(literal)".into());
        let cmd = lp_command(
            Path::new("/tmp/a b;$(literal).pdf"),
            &options,
            &PageSize::default(),
            "Title;$(literal)",
        );
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        assert_eq!(cmd.get_program(), "/usr/bin/lp");
        assert_eq!(
            args,
            [
                "-d",
                "Synthetic;$(literal)",
                "-n",
                "2",
                "-t",
                "Title;$(literal)",
                "-o",
                "media=Letter",
                "-o",
                "orientation-requested=3",
                "-o",
                "page-ranges=1-2147483647",
                "-o",
                "print-scaling=none",
                "-o",
                "fit-to-page=false",
                "-o",
                "number-up=1",
                "-o",
                "ipp-attribute-fidelity=true",
                "--",
                "/tmp/a b;$(literal).pdf"
            ]
        );
        // Both lp destination-default merge paths must receive exactly one
        // explicit override, including a one-page inclusive selection.
        for (selection, pages, expected) in [
            ("all", PageRange::All, "page-ranges=1-2147483647"),
            (
                "range",
                PageRange::Range { from: 2, to: 4 },
                "page-ranges=2-4",
            ),
            (
                "single",
                PageRange::Range { from: 3, to: 3 },
                "page-ranges=3-3",
            ),
        ] {
            options.pages = pages;
            for (label, printer) in [("default", None), ("explicit", Some("Synthetic".into()))] {
                options.printer = printer;
                let command = lp_command(
                    Path::new("/synthetic/report.pdf"),
                    &options,
                    &PageSize::default(),
                    "Synthetic",
                );
                let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
                assert!(args.windows(2).any(|a| a == ["-o", expected]));
                assert_eq!(
                    args.iter()
                        .filter(|a| a.starts_with("page-ranges="))
                        .count(),
                    1
                );
                if let Some(dir) = std::env::var_os("OM_PRINT_OPTIONS_ARTIFACT_DIR") {
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(
                        Path::new(&dir).join(format!("{selection}-{label}-args.txt")),
                        args.join("\n"),
                    )
                    .unwrap();
                }
            }
        }
    }
}
