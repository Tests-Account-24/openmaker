# Paginated Preview

Preview displays the found set as physical pages for the same ordinary,
one-column body reports supported by [portable PDF](portable-pdf.md), including
[title, grand-summary and sorted sub-summary parts](report-sections.md).
Form, List and Table have the same printed page plan. Headers and footers
repeat. A body normally moves intact to the next page. A single
[fixed body](report-sections.md#fixed-body-continuation) can span two
pages, both showing the same record, and a single
[sliding body](report-sections.md#sliding-body-continuation) without part
flag `0x80` keeps its saved height on blank pages. Navigation parts and
field placeholders do not print. Layout orientation, the printer's margins
(see [list pages](#starter-list-pages-compared-with-filemaker)), root stacking,
text wrapping, field calculations, merge fields and display formatting use the
shared report preparation contract. Preview uses the same
[report fonts](portable-pdf.md#report-fonts) and advances as the PDF.
Arial, Helvetica and
Optima use Liberation Sans, including italic and bold italic. Upright
Optima text missing a glyph in Liberation Sans and other upright families
use Inter. Unsupported italic text refuses Preview.
For upright Optima with stretch 6, it narrows each glyph to 90% and
approximates the bold stroke with offset copies. It omits the stroke
on translucent text to preserve its opacity. A dotted outline marks
the printable margins.

The toolbar's page number, slider and Previous/Next buttons, Records > Go to
Record > First/Previous/Next/Last, keyboard navigation, and script Go to
Record/Request/Page move through physical pages in Preview. They do not select a
Browse record or change the found set/sort. Script By Calculation selects a page;
end-of-report movement retains the runtime's error 101 and Exit after last loop
behavior. Entering Preview retains the existing commit and mode-trigger/veto
boundary; preparation, painting and page movement are read-only. Each window/file
owns its page position. New layout/Preview entry starts on the first page.

Scrollbars and wheel movement stay within the displayed page. Each page starts
at its top on first display and retains its own scroll position when revisited.
View > Zoom In/Out/Actual Size and zoom shortcuts scale paper and content together;
application chrome retains its size. Zoom is the existing per-window zoom level.

The shared pagination plan uses the found count. Objects that slide up and the
parts they resize ([report sliding](report-sliding.md)) follow the same plan
as PDF and Print. A part that resizes needs the found set's record ids and
its shrinking fields' values and conditional formats. A layout with
sub-summary parts also needs the found set's groups: they are read once per found
set through the window's asynchronous calculation cache and kept with the plan
until a refresh, write or new found set (bounded to 10,000 records; see
[report sections](report-sections.md#costs-and-limits)). Page records must match
the grouped found set, otherwise Preview reports that the found set changed. Only
record fetch windows intersecting the selected physical page are requested through
the normal worker, with its window/file routing, epoch and Session revision checks. Field
calculation data is requested asynchronously; calculations such as summaries or
Get(RecordNumber) may require found-set IDs or dependent record values. No complete
report-body download or PDF/screen capture is used as the Preview model. Incomplete
provider ranges, failed reloads, missing calculation contexts, unsupported layouts,
and calculation errors display an explicit unavailable state, inset from the
window's edges as Browse's loading and empty states are. A page that cannot be
drawn is named, and navigation stays usable while another page might draw.
When none can, the report is unavailable: the toolbar, Records menu and
keyboard offer no pages until a page draws again, or another layout, found set,
data generation or tab panel is shown
([#1368](https://github.com/OpenMaker-Dev/openmaker/issues/1368)). Scripts and
Get(PageNumber) still see the page the window is on. Preview prepares only the
page shown, never the others to find out whether they draw: that would read
their records' values and stall the frame. Once a page fails, it checks the
layout against the schema without reading a record. No page can draw when the
layout's printed objects are refused, or when every page prints, whole, a part
with an object whose field bindings are refused whatever the record, such as a
field showing more repetitions than its field has
([#2073](https://github.com/OpenMaker-Dev/openmaker/issues/2073)). Otherwise
the report is unavailable only once every page was shown and failed: a report
that fails on every page for its records' values, or for an object some page
may leave out (one a hide condition can hide, one in a portal's rows, or one in
a part not every page places whole, such as a title header or a sub-summary),
shows each failure page by page. This presentation is OpenMaker's own; FileMaker
Pro's for an equivalent report is unmeasured. Loading never keeps the previous
page's scene on screen.
Get(PageNumber) in calculated report fields uses the physical page context in
both Preview and PDF, including nested summary calculations. Exporting does not
change the user's window mode or
leave the report page in subsequent script calculations. `{{PageNumber}}` in a
text object or button prints the page's number, and the other symbols Browse
shows and merge variables print on each record as Browse shows them (Save
Records as PDF and Print refuse merge variables,
[#596](https://github.com/OpenMaker-Dev/openmaker/issues/596));
`{{PageCount}}` and other symbols remain explicitly refused
([layout symbols](portable-pdf.md)).

The portable PDF refusal contract also applies to Preview: bodyless reports,
unsupported sub-summary sorts/breaks, advanced part options,
[unsupported sliding](report-sliding.md), split parts outside the
[fixed](report-sections.md#fixed-body-continuation) and
[sliding](report-sections.md#sliding-body-continuation) body cases,
layouts set to print in columns, responsive layouts, filtered or sliding portals, sorts outside the [supported portal orders](portable-pdf.md#portals), slide controls, objects inside any container but a group, a portal or a tab control's front panel,
dynamic pictures, the button icons portable-pdf.md lists, unsupported text/styles and overflow remain
unavailable, except a field's text, which shows cut at the field
([field text](portable-pdf.md#field-text)) as it prints. A layout wider than the page shows what fits
([wide layouts](portable-pdf.md#wide-layouts)). Buttons, their icons, and groups show as they print
([buttons and groups](portable-pdf.md#buttons-and-groups)). Rounded rectangles
and other frames use the same rules for corner radii, fill and borders as
Print and PDF ([rounded frames](portable-pdf.md#rounded-frames)).
A web viewer shows its frame and the caption "Web viewer: OpenMaker does not
print web pages." instead of its page, as Print and the PDF do
([web viewers](portable-pdf.md#web-viewers), #278); charts and plug-in objects
remain unavailable.
[Hide object when](portable-pdf.md#hide-object-when) omits text and field
objects per record. Preview waits for data the condition needs and refuses
the page if it cannot determine visibility.
Conditional formatting on text, fields and buttons shows record by record
and, for a repeating field, cell by cell
([conditional formatting](portable-pdf.md#conditional-formatting)). Static PNG/JPEG/GIF/BMP/TIFF/WebP/SVG layout pictures and container fields are shown from the same decoded scene
as PDF and Print ([static layout pictures](portable-pdf.md#static-layout-pictures),
[container fields](portable-pdf.md#container-fields)), including the clockwise turn of a centered, proportionally fitted container picture,
and so are [style image fills](portable-pdf.md#style-image-fills).
Pages show the layout background behind the parts and the body's fill below
the last part, as Pro's PDFs do ([page background](portable-pdf.md#page-background)).
Translucent colors show blended over what is beneath them. The PDF and Print
get the same blend from a graphics state with the color's opacity, not a color
flattened over an assumed backdrop
([translucent colors](portable-pdf.md#translucent-colors)).
There is no exact-print field-list fallback. [Page Setup](page-setup.md) now supplies
shared file-session paper/orientation for Preview and PDF; scale stays at 100%.
Preview's Print button runs desktop [Print](printing.md), which a privilege set that denies
printing disables ([privilege sets](desktop-client.md#privilege-sets)); native printer settings
remain outside this slice. Data exports
retain their existing behavior. This is synthetic functional acceptance. Apart
from the two starter list pages [below](#starter-list-pages-compared-with-filemaker),
native FileMaker desktop acceptance and advanced event parity remain unmeasured.

Screen readers read each printed line of text as a label. A line printed
in two sizes, a caption beside its merged value or a literal in two sizes,
is one label, its runs joined as written with no separator added; a caption
whose value is empty reads alone. Another object on the same baseline keeps
its own label. Each label covers its line where it is drawn: from the
line's start across its characters' advances, and from the face's ascent
above the baseline to its descent below, turned with a turned label, and
only what of it the box its text is cut at, the portal row and the part
leave. A line cut away entirely keeps its label with an empty box on an
edge it is cut at; whether such a line should stay exposed at all is
[#1302](https://github.com/OpenMaker-Dev/openmaker/issues/1302). These
per-line bounds are OpenMaker's choice. A
[checkbox set](portable-pdf.md#checkbox-sets) reads as its drawn choices
instead: each is a checkbox where it is drawn, in its own portal row, named
by its value, checked when its box is crossed, and disabled, as Browse
exposes a set the user may not change. A choice whose label does not fit
beside its box is still named by its value. A checkbox covers only what of
its choice the field, the portal row and the printable width leave; a choice
cut away entirely, outside the field, in the next portal row or past the
printable width, draws nothing and is not exposed. How FileMaker Pro's
Preview exposes its pages to assistive technologies is unmeasured.

Focused checks use the existing synthetic PDF fixture: nine shuffled records on
three pages, repeated parts, per-record calculations, formatted currency and a
page-number calculation. The headless GUI test shrinks the provider fetch window
to two rows, renders first/last physical pages, navigates toolbar and Records menu,
and preserves the Browse record. It then shows a second layout whose field
shows two repetitions of a one-repetition field: the report is unavailable
from its first page. A fourth layout hides that field by a condition that holds
on no record; with every record loaded, its pages fail one by one with the
navigator usable, then the report is unavailable and offers no pages, while a
script still reads page 3. The third layout refuses its default tab panel on
every page; after Browse brings the other panel to the
front, only the first page fails. The first layout then draws again. Separate
checks exercise script movement/loop exit and window/file isolation plus
stale-range/reload-failure handling. A
grouped check renders the three Region group pages of the grouped PDF fixture,
including a group crossing pages, and keeps the Browse record. Set
`OM_PREVIEW_ARTIFACT_DIR` to retain first/last, unavailable (and `grouped-*`)
PNG renders. The existing PDF tests
continue to check searchable output, refusal/cancellation and root stacking.

## Starter list pages compared with FileMaker

Task List and Meeting List, one record each, were read in FileMaker Pro 26.0.3
for macOS on US Letter with Any Printer, in Layout Setup, the Inspector,
Preview and a saved PDF (#263, [#107](https://github.com/OpenMaker-Dev/openmaker/issues/107), 2026-11-13). OpenMaker's pages were
rendered from the same starter layouts through the shared report builder.

Measured in FileMaker, and what OpenMaker does:

| FileMaker | OpenMaker |
|---|---|
| One 612 x 792 point portrait page at 100% | Same |
| Row text sits lower in its field than OpenMaker drew it (walkthrough, [#201](https://github.com/OpenMaker-Dev/openmaker/issues/201)) | The fields' stored text margins now apply: 14 points from the top at 16 points ([field text](portable-pdf.md#field-text)) |
| The row fields' 1-point gray bottom border, shown in Browse, prints in neither Preview nor the PDF | Same: fields print without borders or fill on layouts that delineate fields on the current record only ([field borders and fill](portable-pdf.md#field-borders-and-fill)) |
| A thin full-width line at each body's bottom prints | Same |
| "Use fixed page margins" is unchecked; content starts 18 points from the left and top, and Task List's Category heading (layout x 547-772) is cut at the printable edge, 594 points | Same: a layout with fixed margins off prints within the printer's 18 / 40 / 18 / 18 points ([portable PDF](portable-pdf.md#supported-layout-and-output-contract), #609) |
| The "Task" heading's ink starts about 33 points from the left and 30 from the top | Same, to about a point |

Inferred, not measured:
- That the text margins are the whole row text difference. Where FileMaker
  cuts text too long for its field is measured: at the text box, read from
  its PDF's clip path, which also insets by the field's border
  ([field text](portable-pdf.md#field-text)).
- That "Delineate fields on current record only" is why FileMaker leaves the
  field borders out; a report has no current record.
- Where page breaks fall. FileMaker was not measured with more than one page.
  OpenMaker breaks both lists at 11 bodies a page with either margins: their
  parts are multiples of 30 points, so 720- and 734-point printable heights
  hold the same parts.
- The bottom margin with fixed margins off, 40 points on US Letter. It is
  what Layout Setup and Page Setup show for Any Printer on US Letter; other
  papers' margins are what Pro stores for them ([Page Setup](page-setup.md)),
  and their output and other printers are unmeasured.

Primary semantics: [Preview](https://help.claris.com/en/pro-help/content/previewing-data.html),
[Go to Record/Request/Page](https://help.claris.com/archive/fm20/en/pro-help/content/go-to-record-request-page.html),
[fixed margins](https://help.claris.com/en/pro-help/content/page-margins.html).
