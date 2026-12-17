# Desktop Print

File > Print (Cmd/Ctrl+P), Preview's Print toolbar button and script Print (43)
share one owned print flow. On macOS and Linux it submits the vector PDF
to a PDF-capable CUPS queue using `/usr/bin/lp`. On Windows it renders the
PDF's selected pages and submits them through the Windows printer driver.

The portable dialog offers the default printer, destinations reported by
`lpstat -e` or the Windows spooler, 1-999 copies, paper size, orientation, scale,
records being browsed or the current record, All pages or a contiguous
inclusive From/To range, and Cancel. Choices apply to this job only.
Selecting a printer leaves the system default unchanged. CUPS resolves its
usual `LPDEST`/`PRINTER`/user/system default. Windows looks up its default
when submitting the job. If the user selected a specific printer and it
is unavailable, submission fails without falling back to another printer.

Print offers the same sheets, unrotated custom dimensions in points,
orientation and 1% to 1000% scale as [Page Setup](page-setup.md).
Changing them leaves the file's paper settings, [Preview](preview.md)
and the stored script unchanged. Print applies the scale once when
building the [vector PDF](portable-pdf.md), before counting physical
pages. Its pages are the sheet, with the layout scaled onto them, where
Save Records as PDF's are in layout points ([Page Setup](page-setup.md));
how FileMaker Pro prints at a scale is unmeasured. Layout margins and the usual report checks still apply. Print
keeps the found-set order and current Browse record.
[Title and grand-summary sections](report-sections.md) use that same
plan, including grand-only pages. Print submits the complete PDF
with an explicit physical-page selection, one page per sheet, explicit
media/orientation and no further scaling. CUPS requests strict IPP attribute
fidelity so unsupported job attributes can fail rather than be substituted. Standard paper sizes use CUPS media
names; other dimensions use CUPS's point-based `Custom.WIDTHxLENGTH` notation and
require a queue that supports that custom paper. CUPS defaults govern finishing
such as duplex, trays and collation; there are no controls suggesting those
options are decoded from saved native settings.

On Windows, the experimental Windows backend in `exprim-core` composes
the report at 300 dpi and submits the sheets through GDI. OpenMaker
requests one-sided color output and collation. It renders each selected
page once and leaves the copy count to the driver. A successful submission
does not confirm that the driver honored that count
([#2299](https://github.com/OpenMaker-Dev/openmaker/issues/2299)).

OpenMaker recognizes both whole-point and exact ISO dimensions when
matching standard paper. Other dimensions request custom paper. The
backend centers the page in the printable area at actual size. Hardware
margins can clip content. Unequal opposite margins can also shift it by
half their difference
([#2298](https://github.com/OpenMaker-Dev/openmaker/issues/2298)).
The report itself uses fallback margins when the layout has none. On
Microsoft Print to PDF, that moved a starter's header 18 points down
and right compared with Pro
([#2262](https://github.com/OpenMaker-Dev/openmaker/issues/2262)).

OpenMaker refuses a PDF over 128 MiB or a sheet over 32 million pixels.
These limits do not bound the number of sheets. FileMaker's native
printer records never go to the driver.

The Windows dependency `exprim-core` 0.5.0 (MIT OR Apache-2.0) includes
PDFium Unicode tables with a BSD three-clause notice in
`upstream/pdfium/LICENSE`. Its `jpeg-encoder` dependency lists
`(MIT OR Apache-2.0) AND IJG`.

## Physical page selection

All pages is the default for each new job. Page range accepts positive whole
From/To numbers with From <= To (up to CUPS's positive signed integer limit).
Malformed, zero or reversed bounds show an inline error and cannot submit,
including through Enter. All pages ignores inactive range inputs. Cancel and
Escape remain available with invalid inputs.

The range refers to physical pages of the complete current-record or found-set
report, after pagination and calculation. The worker checks the upper bound
against the shared report plan before creating a temporary PDF or submitting.
Out-of-document ranges return error 3 with the report's actual page count; they
are never silently clipped. This check follows the existing pending-edit commit
and trigger-veto flow, so a successful record commit is retained if the range
then fails. The generated PDF retains all records, original Get(PageNumber)
values, title parts and once-only full-found-set grand summaries. Records are
never sliced to implement a page range.

This dialog selection does not decode ranges from saved native Restore records.
Discontiguous selections, odd/even pages and numbering offsets remain unsupported.

## Scripts and ownership

With dialog On opens the portable dialog. Off submits directly only when
no native settings need confirmation. The defaults are the current file's
paper settings, the default printer, one copy and the records being browsed.
Restore Off ignores stale keys 87/88 and the stored record choice: Print takes
the records being browsed, as FileMaker Pro 26 opens its Print dialog on them
for such a step even when it stores Current record (#843; that Pro then prints
them is inferred from the dialog). With Restore On, value 1 (and the
unconfigured menu/default value 0) means found set; value 2 means current
record. Values 3–6 (blank forms) and other record variants return 3 before
committing or submitting.

Restore On requires key 88 to start with an 11-byte `Comm` chunk. The
supported values are numbering offset 0, from 0 or 1, to 65535 or 9999,
all-pages byte 1, copies 1-999 and a final word of 1. With a macOS ticket
in this key the final word may also be 0, as observed in stored steps
([script-steps.md 11.6](re/script-steps.md)). Its meaning is
unknown. Restored ranges and other option values return 3. If key 87
coexists, its common page format normally supplies the starting sheet
for this job.

Either common chunk can stand alone or be followed by one macOS `M_PM`
ticket and matching `MMod` copies of the common payload (up to two in
87 and one in 88). OpenMaker checks the ticket's XML declaration prefix
and closing plist tag only. It never interprets the driver data or sends
it to a printer.

Key 88 also accepts `Comm`, `PrNm`, `M_PM`, `M_PD` in that order, with
at most one matching `MMod`. The name must have one of the two header
prefixes in [11.6](re/script-steps.md), an exact character count and
nonblank UTF-32BE text without control characters. The descriptor must
match the observed 56-byte PostScript descriptor exactly. OpenMaker
neither displays the saved name nor uses it to select a destination.

When replacing a named printer, Print starts with the last Page Setup
or Print Setup accepted in this session. Before either, it uses the
file's stored setup if readable, otherwise the script's paper. If the script restores
different paper settings, **Page Setup** and **Script paper** let the
user return to either set of values before printing. The sheet size
follows two named settings observed in FileMaker Pro 26.1.1 for macOS
([script-steps.md 11.6](re/script-steps.md#116-print-setup-42-print-43-87-88-o-4646-re-encode)).
Using the file's stored setup before an explicit choice, and starting
with the setup's orientation and scale, are OpenMaker's choices.
One of the two settings printed portrait in Pro after a landscape
setup ([#1361](https://github.com/OpenMaker-Dev/openmaker/issues/1361)).

All these macOS tickets require the dialog and explicit agreement to
use printer defaults for unsupported settings. With a saved name, the
checkbox also asks to replace the saved printer with the destination
shown for this job. The user must then activate Print. The portable
paper, copies, page and record choices still apply. Return on a focused
control operates that control alone. With no control focused, Return
activates the default button except when replacing a printer. This
fallback is an OpenMaker choice. Native printer selection and finishing
remain unmeasured.

With dialog Off, macOS tickets return 3 before printer discovery or
record commit. Other name or descriptor forms, conflicting mirrors,
unknown or extra chunks, truncated streams and records over 1 MiB return 3.
Print preserves the script bytes. Only Script Workspace edits the
records choice in `M_PM`'s `printStyleSetting` (script-steps.md,
Implementation notes). Print Setup (42) controls the shared portable
paper preference and has no printer selection. Its opaque source data
does not request a particular printer.

Cancel returns 1 before any record commit, file creation or job submission.
After acceptance, owning-window object-exit/record-commit triggers can veto;
their normal error 20 prevents submission. An external trigger resumes the
held request in its owning file/window. A change of layout, record or mode
before the held action resumes refuses rather than printing a different context.
Record validation/provider failures retain the existing dirty-record rules.
An accepted commit remains committed if later report rendering or spooling fails;
printing never reverts a successful data commit. Unsupported reports fail before
creating a temporary file or submitting a job. Browse and Preview are supported;
Find/Layout printing refuses.

## Submission and lifetime

The worker writes the fully validated vector report to a private temporary PDF,
flushes it, keeps it alive throughout synchronous submission, and removes it
on success, failure or cancellation before dispatch. CUPS arguments use `Command`,
with separate values and `--` before the path; printer names, titles and paths
never pass through a shell. Nonzero command exit or spawn failure returns Print
error 600 with a diagnostic through the normal capture/alert path. Temporary
file failures return 801, unsupported requests 3, and no records 203.

On CUPS, all-pages jobs explicitly send `page-ranges=1-2147483647`, overriding a saved
destination range without changing the user's defaults. CUPS encodes this as the
full positive page range. Selected ranges send `page-ranges=FROM-TO`, including
`N-N` for a single page. Both default and explicit destinations receive exactly
one range override; finishing defaults remain in effect.

Success means the spooler accepted the job. Cancel in OpenMaker stops
before submission. On Windows, once submission starts, OpenMaker cannot
interrupt rendering or sending the remaining pages
([#2300](https://github.com/OpenMaker-Dev/openmaker/issues/2300)).
A Windows virtual printer can also ask for an output
file. Cancelling that driver prompt failed job creation in the Microsoft
Print to PDF probe, indistinguishable from a driver error (600).
Manage queued jobs in the OS print queue. The macOS comparison used PDF >
Save as PDF in the Print sheet. On Windows the driver produced Letter
portrait and A4 landscape sheets. Physical printing remains unmeasured. No real
printer job or hardware dialog is used in automated validation: the dispatcher
is injected in the Print regressions, and unit-test builds also default to a
recording fake.

Focused checks cover common Restore/literal argument encoding for All and
selected pages with default/explicit destinations, script-to-vector report
identity and owned file/window paper, cancel/refusal/error cleanup, range bounds
and job-local defaults, external commit-veto/resume, and actual dialog input
through menu/shortcut/Preview-toolbar dispatch. The range UI check uses a
multi-page title/grand-summary fixture and verifies complete report context.
Existing report tests supply the detailed content/fit/page-context coverage.

Primary references, consulted 2026-11-02:

- [Claris Print](https://help.claris.com/en/pro-help/content/print.html): dialog,
  stored printer/options, per-step printer scope. OpenMaker's refusal of missing
  requested printers is deliberately stricter than Claris's default fallback.
- [Claris printer and paper options](https://help.claris.com/en/pro-help/content/printer-paper-options.html):
  paper is per file; native printer preference behavior differs from this slice.
- [Claris error codes](https://help.claris.com/en/pro-help/content/error-codes.html):
  cancellation, unavailable, trigger veto, print and temporary-file failures.
- [CUPS lp](https://www.cups.org/doc/man-lp.html) and
  [lpstat](https://www.cups.org/doc/man-lpstat.html): submission, copies,
  destination discovery, `--`, and synchronous transfer to the scheduler.
- [CUPS printing options](https://openprinting.github.io/cups/doc/options.html) and
  [IPP implementation](https://www.cups.org/doc/spec-ipp.html): media,
  orientation, one page per sheet and physical-size output.
- [CUPS option encoder](https://github.com/OpenPrinting/cups/blob/master/cups/encode.c):
  `ipp-attribute-fidelity` is a boolean operation attribute; `page-ranges` is an
  IPP integer range.
- [CUPS lp source](https://github.com/OpenPrinting/cups/blob/master/systemv/lp.c):
  destination defaults are merged only when the option was not explicitly set.
- [OpenPrinting filter documentation](https://github.com/OpenPrinting/cups-filters/blob/master/README.md):
  `print-scaling=none` (also sent with `fit-to-page=false`).
- Repository evidence: `docs/re/script-steps.md` 11.0/11.6 and
  `crates/om-scripts/examples/stored_specs.rs` (tagged-stream preservation).
