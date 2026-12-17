# Portable Save Records as PDF (desktop first slice)

Script step 144 now writes an actual, searchable vector PDF from the current
layout. It supports the current record or the current found set in provider order.
It does not navigate the user's window to render records. A header uses the first
record on its page; a footer uses the last. Fields (including related fields,
calculations, globals and summaries) use the existing calculation host and the
same number/date/time display formatter as Browse. Calculation failures refuse
output rather than substituting blank fields. Record values use their calculated
text representation; preservation of the original numeric/date input spelling and
per-character record-value styles is not implemented.

`om_layout::pagination` plans physical pages in points, independently of the GUI
and of PDF encoding. Each placement identifies its source part, selected-record
index and physical top edge. The PDF backend consumes those placements, not a
screen image. [Preview](preview.md) consumes the same selected-page scene, including object
stacking, field bindings and measured text lines. Calculated Get(PageNumber) uses
the physical page context, and a text object's or button's `{{PageNumber}}`
(in its label, or in each of a merge text's literal runs, in any case or as
`{{1015}}`) prints page *n*'s number on page *n*, as FileMaker Pro 26.0.3's
Save Records as PDF wrote it ([calc functions](re/calc-functions.md), O4).

The other symbols Browse shows, `{{RecordNumber}}`, `{{CurrentDate}}`,
`{{CurrentTime}}`, `{{UserName}}` and `{{AccountName}}` (by name or by their selectors' numbers,
[calc values](re/calc-values.md), layout calculations), print as Browse shows
them (`om_data::host::layout::merge_text`): each the value of its `Get`
function, evaluated on the record the part prints, as a calculation field there
would be. So do layout calculations (`<<ƒ:formula>>`), compiled from their
text as Browse compiles them ([desktop client](desktop-client.md)), and merge
variables (`<<$$name>>`, `<<$name>>`, with an optional `[n]`) in Preview, with
the window's variables. Merge variables in Save
Records as PDF and Print still return error 3. `{{RecordNumber}}` is the
record's position in the found set, or the
row's number in a portal row. In a header, footer, title or summary part the
record is the one the part's fields read ([report sections](report-sections.md):
a header the page's first, a footer its last), so the symbol prints what a
`Get ( RecordNumber )` calculation field there prints [I: FileMaker Pro's report
output for these symbols is unmeasured; Claris documents only that they show
their values in Preview and in print]. They print in the file's default format.

A symbol is read within one literal run, never across a merged field, never
inside a merge variable, and a `{{` with no closing `}}` prints as it is, as
Browse reads them. Refused with 3:

- `{{PageCount}}`, as FileMaker Pro left `Get ( PageCount )` empty in every
  mode it was measured in, and any other symbol Browse keeps as written:
  FileMaker shows another `Get` function's result for one (Claris, "Inserting
  the date, page number, or other variable").
- A `<<$...>>` Browse shows as written because it is no variable reference
  OpenMaker reads, such as a name with a space, which Set Variable accepts
  ([script runtime](re/script-runtime.md) 13.6).
- A merge variable, a layout calculation, or a symbol other than
  `{{PageNumber}}`, in an object whose data format presents numbers, dates or
  times (other than General or as entered): FileMaker formats an object's
  merge fields with it ([data formats](re/data-format.md)), but whether it
  formats variables, calculations and symbols is unmeasured. Browse formats
  only a symbol's or a layout calculation's date or time result, with the
  object's date or time format, and never a number or a merge variable.

A symbol, variable or layout calculation whose evaluation fails, waits for data
that cannot be read, or gives `?` refuses the report too, as a field does, where
Browse shows `?`. That refusal carries the evaluation's own error code, such as
1204 for a layout calculation that does not compile; Save Records as PDF and
Print return 3 only when the evaluation gives no code, as for `?` or a pending
read.

## Supported layout and output contract

- One column, one body part, optional ordinary header/footer repeated on each
  page, first-page title replacements, once-only leading/trailing grand
  summaries and leading/trailing sub-summaries of sorted break-field groups,
  including nested breaks. See [report sections](report-sections.md) for
  anchors, group summaries, costs and limits.
  Summary parts and ordinary bodies move to a fresh page when needed.
  One [fixed body](report-sections.md#fixed-body-continuation) can span
  two pages when the break falls between objects. One sliding body
  without part flag `0x80` keeps its saved height on blank
  [continuation pages](report-sections.md#sliding-body-continuation).
  Objects that slide up and parts they resize print at their measured heights
  ([report sliding](report-sliding.md)).
- An object may extend below the part that holds its top. It prints at
  its saved position ([Objects below their part](#objects-below-their-part)).
- Objects set to Hide when printing (bit `0x200` of their flags,
  [report sliding](report-sliding.md)) do not print, nor does anything they
  hold; like an object beyond the printable width they are not read or
  checked, and they make no part resize. A sliding object that prints, in
  the same part, refuses the report, and so does a tab control with a panel
  hidden when printing (whether its tab still prints is unmeasured).
- Navigation parts do not print. A layout with Layout Setup's "Use fixed page
  margins" checked (bit `0x40` of its flags, [layout model](re/layout-model.md#42-views-form-list-table))
  prints within its stored margins (`customMargins`); fixed margins that
  leave no printable area refuse output. Every other layout prints within the
  printer's margins: 18 / 40 / 18 / 18 points (top, bottom, left, right) on
  US Letter, and the paper's own on the others, those FileMaker Pro for
  macOS stores for Any Printer ([Page Setup](page-setup.md)). A layout wider
  than the printable width prints what fits
  ([wide layouts](#wide-layouts)). FileMaker stores the margins with the box
  unchecked too: the starter layouts keep 36 points and FileMaker Pro 26
  prints them at the printer's margins on US Letter with Any Printer. With
  fixed 36-point margins, Pro moved the same Task List text 18 points right
  and down, as OpenMaker does (#609). Pro's output on other papers, other
  printers and Windows was not compared; OpenMaker has no printer. A layout
  with the box checked and no stored rectangle prints at the printer's
  margins; that is OpenMaker's choice.
  [Page Setup](page-setup.md) supplies shared file-session paper/orientation.
  Before explicit settings, paper defaults to US Letter; layout orientation 0
  or 1 is portrait and 2 is landscape.
  Print Setup (42) restores supported common key `87` settings; opaque native
  records remain unapplied. At a Page Setup scale other than 100% each page
  is in layout points, the sheet divided by the scale, with the layout at its
  own size, as FileMaker Pro writes it; Print's PDF keeps the sheet and
  scales the content onto it ([Page Setup](page-setup.md),
  [#954](https://github.com/OpenMaker-Dev/openmaker/issues/954)).
- Top-level static text, ordinary text/number/date/time fields, merge
  fields, rectangles, [rounded rectangles](#rounded-frames), straight lines,
  plain ovals,
  [static layout pictures](#static-layout-pictures), and
  [buttons, their icons, and groups](#buttons-and-groups). Geometry is in layout points.
  Solid colors/borders, font size, regular, bold and italic faces (italic in
  Arial, Helvetica and Optima only), horizontal/vertical alignment,
  padding and measured line wrapping are supported. Header/footer/body backgrounds
  use the layout style cascade. When the body's normal style turns on
  property 616 and the part stores an alternate style, every second
  record prints its body with the alternate style's fill (property 7)
  in place of the normal fill, as FileMaker Pro 26.1.1 does
  (layout-model.md 4.3). The count runs over the selected records in
  print order across groups and pages, and both pieces of a body split
  across pages take its record's fill. Only the fill was compared with
  Pro, so the alternate style's borders and other properties are not
  used: the body keeps its normal borders. Keeping a split body in one
  fill and counting a print of the current record only as its first
  record are OpenMaker's inferences. An alternate style with a nonzero,
  relative or elliptical corner radius (properties 32-35) refuses with
  error 3, as a rounded part does ([rounded frames](#rounded-frames)).
  Fonts are
  covered in [report fonts](#report-fonts).
- Calculations the report evaluates when a script prints it, with Save Records
  as PDF or Print (unstored calculation fields and ExecuteSQL's own reads in
  them), read the running script's `$` variables and
  its file's `$$` variables as the script set them before the step
  ([#596](https://github.com/OpenMaker-Dev/openmaker/issues/596)). A hide
  condition or conditional format that reads a variable refuses that output
  instead ([Hide object when](#hide-object-when)). A Print a
  trigger held reads the initiating script's live variables when the
  trigger lets it print. If that scope has ended, the held Print is
  canceled ([#616](https://github.com/OpenMaker-Dev/openmaker/issues/616)). The
  script runtime lends copies to the desktop's script worker for the step
  (`ScriptHost::other_step_with`, `trigger_action_with`) and takes back what
  they hold after it, so a step that unwinds loses no variable. Report
  grouping and summaries read snapshots of the lent variables
  ([report sections](report-sections.md)).
  Print preflight calculations,
  such as Browse portal filters, use the worker's scratch store. A related
  file's formula does not yet read that file's `$$` variables
  ([#613](https://github.com/OpenMaker-Dev/openmaker/issues/613)). Claris says
  a variable on a layout shows its value "when you print the layout"; which `$`
  variables FileMaker Pro's report sees is unmeasured [I: the running
  script's, as its own steps see them].
- Output paths use the transfer steps' platform path lists, variable expansion,
  relative Documents paths and Create folders convention. With dialog On (or no
  output path), a desktop modal offers the file as a save panel does (Save As
  and Where, opening on the step's own output file or Untitled.pdf in
  Documents), the record scope, Save and Cancel. The file chosen is the
  native path the step saves to, as the system names it. Its FileMaker path,
  which is text, is made only for the checks below, never to save to: a
  name that is not UTF-8 would become one with U+FFFD and save over another
  file. It is not resolved either: a path that is not absolute
  (`C:report.pdf` on Windows) or has a `..` part is 826, since `..` folded on the text can leave the folder a symbolic
  link led the panel to, so Where `A/link/..` saves nothing. What a typed
  path refuses (a NUL, a `:` in a Windows name, a macOS volume that is not
  mounted) is refused too (script-runtime.md, Files). The panel is
  OpenMaker's own chooser, not the platform's, and was not compared with
  FileMaker Pro's; how FileMaker Pro treats a chosen name that
  is not UTF-8 is unmeasured (macOS refuses such names, and FileMaker Pro
  does not run on Linux).
  File > Save/Send Records As > PDF and the toolbars' Save as PDF run this step
  with its dialog ([desktop client](desktop-client.md#export-records-and-savesend-records-as)).
  Automatically open uses the existing system-open helper after successful saving.
- The report is fully calculated, planned and encoded before creating a staging
  file beside the destination. Only a completed file replaces the destination.
  Cancellation returns error 1, no records returns 401, unsupported content/options
  return 3, and save failures return 800. Other calculation/provider errors retain
  their codes. Normal script alerts include the reason; error capture suppresses
  the alert as for other script steps.

Three nonzero part flags print when set alone (layout-model.md 4.3).
Body bit `0x400` occurs in the starter solutions' Details layouts.
Bit `0x80` prints on a header, body, leading sub-summary or trailing
grand summary. Bit `0x8` prints on a body. A body or summary with
`0x80` or `0x8` normally has to fit at its stored height between the
header and footer on both first and ordinary pages. For a single
record with a `0x80` body and no other parts except an optional ordinary
header and footer, OpenMaker checks the height after sliding. The whole
body must still fit. FileMaker Pro printed all 42 dates and six entries
of one such report on a single page ([layout model 4.3](re/layout-model.md#43-parts)).
A combined desktop build printed the same text at 90% on landscape
Letter paper. The last row started about 5.4 pt higher in OpenMaker
after normalizing the pages to the same width. Support for other layouts,
including ones with a header, is inferred. Without the bit, FileMaker Pro
printed the same body on six pages and OpenMaker
[continues it](report-sections.md#sliding-body-continuation) in the same way.

In a grouped report, clearing the leading sub-summary's `0x80` or the
body's `0x8` left the pages unchanged. Treating the flags as having no
effect on whole parts in other files is inferred. None enables splitting.

An edit box can show several repetitions across or down. The magnitude
of `numOfReps` gives the count and a negative sign means horizontal
([layout model 5.4](re/layout-model.md#54-field-control-styles-fieldlayoutobjectdisplaytype)). Zero and
`-1` still print one cell. Each cell takes its value from the field
and its display format from the layout object. The first cell shows
the first repetition the layout specifies.
Empty values leave their cells in place. As in Browse, OpenMaker divides
the frame equally and draws each cell with the field's style. FileMaker
Pro's printed order and blank cells were checked on macOS. Its clips
left 0.75 pt gaps for one style. The equal divisions, divider strokes
and text insets are approximations and can change wrapping.

For multiple cells, Preview, PDF and Print support repetitions 1 through
255 within the field's declared count, with at most 4,096 repeated cells
per part. They refuse containers, summaries, other control styles, portal
rows, sliding left and vertical stacks that slide up. A hide condition
covers the whole field ([Hide object when](#hide-object-when)).
A horizontal row can [shrink as a unit](report-sliding.md) and keep a 1 pt overlap
with another aligned row under the conditions described there.
An unsupported combination makes Preview unavailable and returns error 3
from Save Records as PDF or Print.

The supported slice refuses bodyless reports, responsive layouts, layouts set
to print in columns (Layout Setup's "Print in 2 columns", bit `0x400` of the
layout's flags; the column count and width FileMaker Pro keeps with it off
print in one column, #925),
other part flags and combinations,
malformed or unsupported sub-summary breaks and sorts, break
keys on other parts, unknown part options or explicit part breaks,
oversized parts outside the fixed and sliding body cases, objects inside any
container but a group, a portal or a tab control's front panel,
the tab controls [Tab controls](#tab-controls) lists,
the portals [Portals](#portals) lists, dynamic pictures, the button icons
[Buttons and groups](#buttons-and-groups) lists, radio button sets, checkbox sets outside the limits in
[Checkbox sets](#checkbox-sets), rotations outside the scope of
[Turned labels and buttons](#turned-labels-and-buttons) and [Container fields](#container-fields), the rounded frames
[Rounded frames](#rounded-frames) lists,
label calculations, the hide conditions outside the scope of
[Hide object when](#hide-object-when), the conditional formatting
[Conditional formatting](#conditional-formatting) lists, the layout symbols and merge
variables listed above, mixed rich text outside the cases below,
unsupported character faces in the runs described below, italic text in a
family other than Arial, Helvetica or Optima,
colors outside 0-1, unsupported glyphs/shaping, text overflow outside the
[field text](#field-text) cases. Ordinary
flat character and paragraph styles, including uniform paragraph leading, can
be used. A text object's or button's character runs that differ in nothing but
their color print each in its own: a run's color, else the object's text color,
else black, as Browse colors them. Stored runs compare every byte but the color's
(layout-model.md 8.1), so an explicit size 0 differs from an unset size. A line
keeps its wrapping, positions and baseline, and changes color where its runs do.
A conditional format's color replaces every run's, as in Browse. Refused with 3,
rather than colored at the wrong characters
([#106](https://github.com/OpenMaker-Dev/openmaker/issues/106)):
runs that are not their text's partition in order on character boundaries (the
layout decoder always gives one), a field's layout runs (its record value
carries its own styles), and a merged or calculated value, a `{{PageNumber}}` or
a case transform in several colors.

A text object can change between regular and bold at paragraph breaks.
Each weight can use one font ID in the same family. Font IDs must
stay the same within a displayed paragraph. Size, color,
other faces and paragraph style must stay the same. A run without a bold
override inherits the object's weight. A conditional weight overrides all
runs. Preview, Print and PDF measure and wrap each paragraph in its own
face. A change within a displayed paragraph, a case transform with
mixed weights or mixed weights in condensed Optima (one stroke applies
to the whole object) returns error 3.

A merge field takes the opening delimiter's character style. For a
single field filling the object this also allows different sizes or
colors inside the reference. For several fields or surrounding literal
text, the renderer uses the byte ranges recorded during substitution
to place the weight changes. Empty and multiline values keep the next
run on its own text. Missing ranges or changed literal text refuse
mixed weights. The scorecard measures with empty values, so it can miss
an inline weight change that appears only when a field has a value.
FileMaker Pro's Browse color choice was observed
([layout-model.md 8.2](re/layout-model.md#82-styled-merge-values)).
Extending it to weight, size and printed output is inferred.

**A caption followed by one merge field.** Preview, PDF and Print can
place two different sizes on one baseline in a fixed, top-aligned,
right-aligned text object. The first character run sets only font and
size on a literal caption. The second covers exactly one stored field
reference without overrides. Its value uses the object's font and size,
with Helvetica as the fallback family when none is set. The caption
ends where the value starts. An empty value leaves only the caption,
which must still fit. Otherwise both runs share the text box clip.
The pair must fit on one line, and the value's ink must fit vertically
on the caption's baseline.
Conditional formatting, case transforms, symbols in the caption and
other mixtures of fonts, sizes or faces across the caption and value
still refuse output.

[FileMaker Pro's PDF](re/layout-model.md#82-styled-merge-values) showed
an 11 pt Arial caption and a 12 pt Helvetica value in a trailing grand
summary. Their ascents round to 10 and 9 pt respectively. With the
bundled Liberation Sans they round to 10 and 11 pt. OpenMaker uses
the caption's rounded ascent for a merge to keep the measured baseline
10 pt below the text box top. Applying that choice to other sizes,
empty values, Preview and physical printing is inferred.

**Two sizes in a literal label.** In a fixed, top-aligned,
right-aligned label, the first run can override just the point size
and the second can return to the object's style. Preview, PDF and Print
place the second run against the right inset and end the first where
the second starts. The greater rounded ascent sets the shared baseline.
The runs must cover the unchanged literal text, fit on one line and
leave their ink inside the vertical limits of the text box. A merge,
symbol, case transform or conditional format falls outside this case.

[FileMaker Pro's PDF text positions](re/layout-model.md#65-properties)
showed 7, 9, 10 and 11 pt text followed by 10 pt punctuation in
Optima-Bold. The bundled fonts can place the baseline and the start
of the line differently. Applying this rule to other sizes and fonts,
longer suffixes, Preview and physical printing is inferred.

A text object's, button's or field's underlined (face `0x0400`) and
struck-through (`0x0001`) runs, the faces their
mask sets, print a stroke under or through each line, each part in its color,
from the line's start through its last non-whitespace character. The strokes use
the bundled face's `post` underline and OS/2 strikeout metrics, with the position
giving the stroke's top above the baseline [I: FileMaker Pro's positions,
thicknesses and treatment of trailing spaces are unmeasured]. A container
field's file name prints in the same faces. Strokes are clipped to the text
box on all four sides. Reports refuse word and double underline, case,
superscript, subscript, condense, extend and other unsupported faces in these
runs with error 3. Tab captions print without their character runs, as in
Browse. Reports also omit style-level underline and strikethrough
([#644](https://github.com/OpenMaker-Dev/openmaker/issues/644)). Reports
accept the Layout mode lock (`kLocked`), saved selection (`kSelected`) and
tab-order omission (`kTabOrderOmit`) on printable objects. Their lack of
effect on paper is inferred (layout-model.md 5.2.1 and 10.5).
Reports also accept the anchor, conditional formatting, tooltip, sliding
and `kFixedPart` bits and, on a line, its start corner.
Text and field objects can also carry the two visibility flags
described under [Hide object when](#hide-object-when). Other flags refuse
output. A line runs between the corners its start bits name
(layout-model.md 5.3.1), without Browse's half-width
extension of its ends. [Report sliding](report-sliding.md) describes how
sliding up and left and Hide when printing work and what they refuse.
The supported slice does not silently clip oversized
objects or drop records returned incompletely by the provider.

Target/container/variable/currently-open-PDF destinations, blank records,
email attachment creation, encryption/restricted permissions, metadata,
page ranges and page layouts and magnifications other than Default are
explicitly refused. With Restore On, slots 0-7 accept only their decoded
neutral numeric defaults. The other options:
- **Append to existing PDF** (`kOption`) writes the existing file's pages
  followed by the report's. With no file at the path it writes the report
  alone [I: FileMaker's answer there is unmeasured]. With a file to append to,
  the PDF worker accepts the bounded page-only format OpenMaker emits. Its
  PDF 1.7 binary marker identifies a candidate for validation. The worker
  verifies the terminal footer, the classic cross-reference table, and every
  indexed object at its exact offset. It requires a minimal catalog and
  trailer, a flat page tree with matching page parents and count, and each
  page's own media box. Extra revisions, unindexed objects, metadata,
  encryption, annotations, comments outside strings or streams, and other
  syntax outside this format are refused with error 3 before saving.

  The copy remaps indirect references and writes a new page tree and
  cross-reference table. It copies other object bytes, including literal
  strings, numbers and encoded streams, verbatim. References to missing
  objects or to discarded structural objects fail the append, as do
  indexed objects unreachable from the pages. The worker does not use a
  repaired PDF to assemble the result. Reports saved with Page Only can
  be appended repeatedly. The existing file is read up to 512 MiB and
  both reports together can have at most 100,000 pages.

  The staged result replaces the destination only after comparing the
  destination with the bytes read. A changed file or a file that appeared
  after an absent-path check results in error 800. OpenMaker serializes
  appends within one process. A writer in another process can still race
  the comparison, including the reread, through the rename. FileMaker's
  own append was not compared.
- **Initial view (slot 8)** is honored in the PDF's catalog (script-steps.md
  11.7, 12.5):
  - 0 Page Only writes no `/PageMode`, the PDF default;
  - 1 Bookmarks Panel and Page writes `/UseOutlines`; the PDF has no
    bookmarks;
  - 2 Pages Panel and Page writes `/UseThumbs`.
- **Page layout (slot 9) and magnification (slot 10)** are accepted only at
  0 Default, which writes nothing.
- **The page-from calculation.** A step keeps it in slot 4 beside the print
  permission while All pages is chosen. It is accepted unused and not
  evaluated [I: FileMaker keeps From's default with All pages; its use then
  is unmeasured]. With a page range it still refuses output.
- **Everything else refuses output:** other values, the page-to position,
  and calculations at the metadata and password positions.

Restore Off ignores stale option slots, as native storage does. [Desktop Print](printing.md) reuses
this complete builder. New PDF building steps and a complete native printing UI
remain outside this feature. A privilege set that denies printing
disables Print, Page Setup and Save as PDF, and a script's Print and Save
Records as PDF then fail with 3, as in FileMaker Pro 26.0.3
([privilege sets](desktop-client.md#privilege-sets)).

This is synthetic acceptance, not a measurement of native FileMaker desktop
printing parity. FileMaker Pro 26's Preview and PDF of the starters' Task List
and Meeting List were compared, each with one record
([preview](preview.md#starter-list-pages-compared-with-filemaker)). Other layouts,
multi-page reports, native paper/printer acceptance and advanced typography
remain unmeasured.

## Turned labels and buttons

A fixed Text object or button outside a portal can store a quarter or
half turn in its local style (property 613, layout-model.md 6.5): 900,
1800 or 2700. Preview, PDF and Print turn it as Browse draws it
([desktop client](desktop-client.md)). The object is laid out upright,
with its frame's width and height exchanged for a quarter turn (a half
turn keeps them), then turned about the frame's center: 900
counterclockwise and 2700 clockwise. The text turns with its clip. A
button's icon and label are placed in the upright frame as
[Buttons and groups](#buttons-and-groups) describes, and the icon turns
in its square. A button's frame sides turn with it: turned
counterclockwise, its right border shows on top. A Text object's fill
and borders stay in place.

FileMaker Pro 26.1.1 showed a Text caption at 900 counterclockwise in
Browse and Preview. The clockwise turn at 2700, the half turn and
keeping a Text object's frame are inferred. For buttons everything is
inferred from that caption: the direction, the icon's position and
turn, the frame sides and the clipping were not compared with FileMaker
Pro ([#2138](https://github.com/OpenMaker-Dev/openmaker/issues/2138)).
The [container pictures](#container-fields) below also turn in reports.
Reports refuse turns on sliding objects and portal children, other
angles, a turned group and a separate nonzero object rotation. Popover
buttons and button bars do not print at all. Browse leaves unsupported
turns upright.

## Page background

Each page is painted as FileMaker Pro 26's PDFs paint it (layout-model.md 4.3):
1. The layout background's fill covers the printable area.
2. The parts are drawn over it.
3. From the bottom of the last part down to the bottom of the printable area,
   the body part's fill continues, without its borders. OpenMaker uses
   the normal fill there even after a row in the alternate fill
   (inferred; the alternate-fill trial records only the rows).

So a starter Details page is gray down to its bottom margin, as in Pro, and a
list page is white below its last row.

A header object that extends below the header paints over the fills of
the parts it reaches ([Objects below their part](#objects-below-their-part)).

A part edge whose border style is unset draws no line, in Preview, PDF, Print
and Browse. The starter lists' headers and sub-summaries store a width and
color on all four sides but a style only on the top and bottom, and Pro
strokes only those two (layout-model.md 4.3). Browse following Pro here is
inferred. Text objects and portal rows omit edges with no resolved line
style, even when a width and color remain. This follows FileMaker Pro's
Browse behavior (layout-model.md 6.5). Its application to print is inferred.
A rounded Text frame with only some edges styled refuses output under
the equal-sides rule. Other layout objects keep their existing border rules.

On a page with a footer, OpenMaker stops the body fill at the footer and
uses the body's fill even if a summary part ends the page. Both choices are inferred, since Pro was measured only on pages
that end with a body.

### Objects below their part

An object belongs to the part that holds its top and may extend below
it. Preview, PDF and Print keep its saved frame, so its text stays where
it was placed, and the part keeps its height. What shows below the edge
depends on the part:

- **Headers.** A top-level object in a header or title header keeps its
  ink below the header, down to the bottom of the printable area, where
  it is cut. It paints in order with the other header
  objects, over the fills of the parts it reaches and under their
  objects, and over the body fill below the last part. A group, portal
  or tab control is cut at the header with what it holds, and a portal's
  object keeps its row clip ([Portals](#portals)).
- **Other parts.** The part clips the object at its lower edge. The
  clipped text stays in the PDF.
- **Below the page.** An object that extends below the printable area,
  and more than 2 pt below its part, does not print, nor does anything
  it holds. The 2 pt are measured from the part's edge or, if lower, from
  that edge rounded to the nearest point. The whole frame decides, so a
  repeating field prints or is left out with all its repetitions.

These rules follow [FileMaker Pro's saved PDFs](re/layout-model.md#43-parts).
Captions starting at y=62 in a 76 pt header printed. Ink from captions
moved lower continued below the header until a filled body field
covered it. Pro cut a body label and a trailing grand-summary total at
their part's edge, both at the end of a page. It left out body labels
whose frames ended 1 pt or more below where the printable area probably
ended, and printed one ending there. Pro was measured with plain labels
in a header followed by a body row. Other objects, other following parts,
title headers, repeated headers, painting the following parts' borders
after the object, clipping where another part follows on the same page,
the printable area as the limit, and Preview are inferred.

The body labels and summary totals Pro printed ended at most 2 pt below
their part, or below the part's edge rounded to the nearest point, and
OpenMaker printed such labels before it could leave any out. Pro was
never measured with a part ending at the bottom of the printable area,
so OpenMaker keeps printing these small overhangs there, cut at the
part's edge. Whether Pro does is unknown.

Pro also left out a total extending 9 pt below a trailing grand summary
that met the footer, well inside the printable area, while one extending
2 pt printed. That rule is unknown, and OpenMaker prints such a total
cut at the summary's edge
([#2071](https://github.com/OpenMaker-Dev/openmaker/issues/2071)).
If sliding shortens a part, an object below its new edge still refuses
the report ([#108](https://github.com/OpenMaker-Dev/openmaker/issues/108)).

## Field borders and fill

A layout that delineates fields on the current record only (Layout Setup,
layout option bit `0x1`, layout-model.md 4.2) prints its fields without
their borders or fill. Claris documents that with this option a field's
borders and fill show on the current record in List View, "but not when you
print, print to PDF, or preview the records being browsed"
([Showing field borders and fill for the current record](https://help.claris.com/en/pro-help/content/field-borders-fill.html)).
The field's text, a container's picture, and its content box (inset by the
borders) stay. A conditional format's fill or border, and an image fill,
are left out too. That FileMaker leaves those out is inferred.

Measured in FileMaker Pro 26.0.3's PDFs (#263, [#201](https://github.com/OpenMaker-Dev/openmaker/issues/201)), on starter layouts, all of
which set the option:
- the starter lists' field underlines do not print;
- Task Details' Priority, Status and Category pop-ups print no fill or border
  (their `fill-secondary-popup` style sets a light fill);
- the Details layouts' empty photo fields (`fill-container`) print no fill.

Claris also documents that fields in header, footer, summary and navigation
parts never show borders and fill. OpenMaker does not apply that rule yet. No
starter layout depends on it, since all of them delineate.

## Checkbox sets

A fixed-size checkbox set on a text or number field prints the choices of
a custom value list in the file, in list order. The field and list must
both be readable. Each portal row uses its own related record. As in
Browse, a cross marks each choice equal to a whole line of the value,
before applying any layout number format. An empty value leaves the boxes
clear. Lines absent from the list add no item. Whether FileMaker Pro
prints such values is unverified.

Preview and PDF share the positions, marker styles and labels. They use
Browse's column layout and omit a label that does not fit beside its box.
Reports measure the labels in the embedded fonts, so column breaks can
differ from Browse. FileMaker Pro was measured printing one 9 point set:
its marker is an 8 point square 2 points from the field's top left,
whatever the field's height (layout-model.md 5.4). OpenMaker does not
print that geometry yet
([#1353](https://github.com/OpenMaker-Dev/openmaker/issues/1353)); other
sizes, spacing and clipping are unmeasured.

Reports refuse sliding sets, repeated fields, fields from another file,
tables with restricted record visibility, the single unlabelled option,
Other or Edit commands, lists with dividers, empty lists and lists supplied
by fields, calculations or other files. OpenMaker limits a printed set to
256 choices and 16 KiB of label text to bound the work of measuring a set.

## Field text

A field's text is laid out inside its border widths and then its text
component's padding and margins (properties 101-104 and 105-108,
layout-model.md 6.5). Margins in em are
multiplied by the font size; absolute units are converted to points, and a
margin in percent or lines, or given as an automatic keyword, refuses the
report.

The starter lists' row fields set 0.875 em above, 0.625 em below and 0.25 em at
the sides: at 16 points, 14 / 10 / 4 points. FileMaker Pro prints that row text
lower than OpenMaker did before the margins applied (the walkthrough, [#201](https://github.com/OpenMaker-Dev/openmaker/issues/201));
that these margins are the whole difference is inferred.

Text too tall for a field that does not slide prints cut at its text box,
instead of refusing the report. The text box is the field's frame less the
border widths, padding and text margins above and below, across the field's
width.
- The text is laid out from the top of its box, whatever its vertical
  alignment.
- A line that runs past the text box's bottom is cut there. Its text stays in
  the PDF.
- Lines that start below the field are left out, also from the PDF's text.
- A glyph wider than the text box takes a line of its own and is cut at the
  field's sides.
- Text whose exact metrics fit is still cut where its
  [rounded baseline](#where-text-sits) carries the last line's descent past
  the box.

Claris documents that only the data that fits within a field's boundaries
prints, and that sliding only shrinks a field
([Printing records](https://help.claris.com/en/pro-help/content/printing-records.html)).

Measured in FileMaker Pro 26.0.3 ([#201](https://github.com/OpenMaker-Dev/openmaker/issues/201), 2026-11-13):
- **Task List.** With the task "Prepare the quarterly budget review for the
  marketing team", Pro prints "…review for" on the first line and shows
  nothing of the second. Its PDF text still contains "the marketing team".
- **The clip path.** Pro's PDF of Task Details clips a field's text to the
  frame inset by the field's border and then by its text margins. The Task
  field's frame is (50, 137)-(341, 181), with a 1-point border and margins of
  14 / 4 / 10 / 4 points. Its text clip is (55, 152)-(336, 170).

So a 44-point starter field has a text box that ends 33 points down. The
second line's tallest glyphs start lower than that, so none of them shows.

On that field Pro's inset counts the border width stored for every side,
whatever the side's style says (layout-model.md 6.5). The starter edit boxes
store 1 point on all four sides but a style on the bottom only, and Pro's clip
is inset 1 point on all four. OpenMaker insets every field's text this way.

That this rule holds beyond the edit boxes measured is inferred: other widths
and styles, sliding fields, and borders a conditional format changes.

With Liberation Sans ([report fonts](#report-fonts)) OpenMaker breaks the first
line where Pro does, after "…review for". Lines Pro keeps in its text below the
second are unmeasured.
Text objects and button labels are cut the same way
([where text sits](#where-text-sits)). A field beside its
[sliding caption](report-sliding.md#portable-model) also clips at its box.
FileMaker kept a hidden fourth line in the measured PDF's text. OpenMaker
omits lines starting below the box. Other fields that slide up still
refuse overflow with error 3. A container's picture and file name keep
their earlier insets: text margins do not move them.

## Where text sits

OpenMaker places report text as FileMaker Pro 26 does on the starters
(layout-model.md 6.5, "Where text sits"):
- **Text boxes.**
  - A field's text box is its frame less its border widths, then its margins
    ([field text](#field-text)).
  - A pop-up menu counts only the sides whose border draws a line.
  - A field that shows its arrow or calendar icon (pop-up menu, drop-down list
    or calendar) also keeps the icon's stored width clear at the right: 30
    points on the starters. The icon itself does not print, as in Pro. So a
    starter list's Status value wraps and is cut 30 points sooner than an edit
    box's would be: Task List's Status text box is 192 points wide, not 220.
  - An icon width in em is multiplied by the font size; absolute units are
    converted to points. Any other relative unit, or an automatic keyword,
    refuses the report (error 3), as a text margin does.
  - A text object's is its frame less 1 point on every side.
  - A button label's is its label box ([Buttons and groups](#buttons-and-groups)),
    less 2 points at the top and 1 at the left on the sides where the
    button's inner border stores no padding. When its text padding and
    these points leave no width or height, the label does not print and
    the button's icon still does. Browse has no such inset, so where it
    leaves a strip of at most 1 point Browse still draws a clipped sliver
    of the label that the report leaves out. A label stacked above or
    below its icon (types 2 and 3) is still measured when only its height
    is used up, so a character the report cannot shape still refuses it
    there (error 3).
- **The first baseline** sits the font's ascent, rounded to a whole point,
  below the text box's top: 12 points for 13-point Arial, 14 for 16-point.
  Later lines follow at the same pitch as before.

Measured against Pro's PDFs of five starter layouts, 13- and 16-point Arial:
- every edit-box value, pop-up, drop-down and calendar value, label, group
  heading and header button label now starts where Pro's does, to 0.01 point;
- before, labels were 1 point left and 1.23 points high, button labels 1 point
  left and 2.23 high, and values 0.48 point low. Pop-up values were a further
  1 point right and low, and their text boxes 30 points too wide.

**Inferred:**
- the rule at other sizes and in other fonts, Inter included;
- where a long pop-up, drop-down or calendar value wraps. Pro's text box was
  measured, but no long value in one was printed;
- labels that are centered or right-aligned;
- button labels that are centered, bottom-aligned or beside an icon;
- that a button's stored inner padding replaces those 2 and 1 points.
  Most of the starters' label-only buttons store exactly that padding
  ([#1922](https://github.com/OpenMaker-Dev/openmaker/pull/1922)), so the
  measured inset is taken to be it. Whether the three measured header
  buttons store it was not checked; either way they print as before.

**Vertical alignment flags.** In Preview, PDF and Print, a Text label
or edit box with `kVertCenter` or `kVertBottom` uses its text style
(property 611) and defaults to top. A conflicting flag does not move
the text. In saved PDFs, FileMaker Pro showed this behavior for a
single line in each kind of object
([layout model 5.2.1](re/layout-model.md#521-layoutobjectflags-bits)).
Applying the rule in Preview, to wrapped text and to other fonts is
inferred. OpenMaker's font metrics can place the baseline differently
from FileMaker Pro's.

Other field controls still need the style to agree with the flag.
OpenMaker refuses both flags together and a conditional format that
changes vertical alignment on a flagged object. A container displayed
as an edit box also accepts a single flag even when the style is absent
or disagrees. Its picture uses graphic alignment. The effect of these
flags on containers in FileMaker Pro is unmeasured.

**A label that overflows its text box** wraps within its insets and
is clipped to the box. FileMaker Pro kept one overflowing Text caption
on a single line and clipped the right edge, even with room for a
second line. OpenMaker moved two words to a second line. In a short
box this can hide a word that Pro shows
([#1343](https://github.com/OpenMaker-Dev/openmaker/issues/1343)).

## Report fonts

Reports set text in one of two bundled font families and embed the whole font
file in the PDF:
- Text whose style's first font family is Arial or Helvetica prints in
  **Liberation Sans 2.1.5**, Regular, Bold, Italic or Bold Italic. It is
  designed to be metric-compatible with Arial. The 39 character widths in Pro's embedded ArialMT
  (Task Details, [#201](https://github.com/OpenMaker-Dev/openmaker/issues/201)) match Liberation Sans to within 1/1000 em. One wrap point
  was compared: Task List's long task name breaks after "…review for" in both.
  That other lines wrap and cut where Pro's do is inferred from those
  measurements. The starters' text is "arial,sans-serif" or "Arial" (405
  objects, 11 of them bold).
- For upright Optima at its normal width, OpenMaker uses **Liberation Sans** Regular or Bold.
  At 9 pt, the caption measured in [layout-model.md 6.5](re/layout-model.md#65-properties)
  takes 48.519 pt in Optima, 49.531 pt in Liberation Sans and 54.053 pt
  in Inter. The first two fit the inferred 50 pt width. This substitution is
  OpenMaker's choice. Other strings and bold widths can still differ from
  Pro's, so a line may break earlier or later. If Liberation Sans lacks
  a glyph, the whole value stays in Inter. Rows in a column can therefore
  use different faces.
- For upright text with Optima as the first family and font stretch 6
  (property 66), OpenMaker chooses **Liberation Sans Regular** at 90% of
  its normal width. If it lacks a glyph, the whole text uses Inter
  Regular at the same scale. Bold adds a 0.5 pt stroke. Wrapping,
  alignment, clipping and sliding use the narrower widths. Only the
  horizontal measurements scale. The chosen font sets the ascent and
  line pitch, so switching from Inter can move the baseline and
  change the space between lines even at the same point size.
  [FileMaker Pro's PDFs](re/layout-model.md#65-properties) used that
  scale and stroke with Optima-Regular in one label and one edit box.
  Pro kept both baselines fixed when the stretch changed.
  Substitute glyph widths can still make a line break earlier or later.
  Other weights than 1 and 2, style overrides, Preview and physical
  printing are inferred. [Other stretch values and families](https://github.com/OpenMaker-Dev/openmaker/issues/1395)
  retain their ordinary width, as does [Browse and Layout text](https://github.com/OpenMaker-Dev/openmaker/issues/1396).
- A merge value after a styled caption uses Helvetica when the object
  supplies no family. The same Liberation Sans substitute applies.
- Other upright text prints in **Inter**, Regular or SemiBold. This includes
  text with no resolved family outside the caption case. The starters
  have 24 objects with no stored family. FileMaker's general default
  remains [unmeasured](https://github.com/OpenMaker-Dev/openmaker/issues/1399).

Bold is weight 2, or 600 and up. Italic is a font-style of italic or oblique
(property 67, 2 or 3), or a character run's italic face (`0x0200` under mask
`0x0020`, layout-model.md 8.1), which a run can also turn off. A run's own
font, as Browse reads it, chooses the family. Italic Arial, Helvetica and
Optima print in Liberation Sans Italic or Bold Italic. The PDF's font
descriptor carries its italic flag and -12 degree angle. The substitutes
are metric-compatible with Arial Italic and Arial Bold Italic. FileMaker
Pro's italic Arial widths remain inferred and no starter text is italic.

On macOS, Pro printed three portal fields in 9 pt Optima Bold Italic
([layout-model.md 6.5](re/layout-model.md#65-properties)). Liberation
Sans is OpenMaker's approximation for Optima, including regular-weight
italic. In first-page crops at four pixels per point, the ink in two
59 pt fields was 46.5 pt wide against 42.75 pt in Pro. In the third it
was 14 pt against 12.5 pt. All three values fit. Other values can wrap
or clip differently. An unavailable glyph
in italic text or an unsupported italic family still refuses the report
with error 3. There is no italic Inter fallback.

A line whose glyph outlines extend beyond the text box, as an italic
overhang can even when the advances fit, is cut at the sides. For a label,
the box is its frame less the 1-point inset (layout-model.md 6.5).
Except for the two-run caption above, only a line that overflows the box
is also cut at its top and bottom, so an accent above the box is not cut
for a bearing at its side. Liberation Sans matched the measured Helvetica
value's advance. Other strings may differ. Browse is unchanged: it uses
the system Arial where macOS ships it and Inter elsewhere. Preview draws the
same bundled faces the PDF embeds.

## Wide layouts

Claris documents that only objects within the margins print, and that the
fix for a layout too wide for the page is to move its objects left of the
page edge or to print landscape
([FileMaker 12 help, troubleshooting layouts](https://help.claris.com/archive/help/12/fmp/en/html/create_layout.9.61.html)).
The starter solutions' layouts are 1024 pt wide (two are 668 pt), so on US
Letter they need this:

- An object whose left edge is at or beyond the printable width does not
  print, nor does anything it holds. A line on the edge itself prints the
  half of its stroke inside. It is not read or checked, so an object
  reports refuse (a portal, say) does not refuse the report there.
- An object that crosses the printable width prints cut at it, by the part's
  clip. Its text is still laid out in its whole frame, and the cut glyphs stay
  in the PDF's text.
- A part with fields beyond the printable width can print if every
  sliding object slides up based on all objects above and none slides
  left. Each omitted field must be fixed, at the top level or in a
  group, with no children or hide condition, and end above the first
  sliding object. Other combinations of sliding and off-page objects in
  one part still refuse with error 3.
  [FileMaker Pro's PDFs](re/layout-model.md#58-printing-and-sliding)
  showed the same spacing between six rows with the fields on and off
  the page. Applying this rule to summary parts or to sliding objects
  that do not resize the part is inferred, as are Preview and physical
  printing.

The layout is not printed across extra pages. FileMaker cuts an object that
crosses the edge rather than leaving it out: Task List's Category heading
(layout x 547-772) prints cut at the 594-point printable edge in its Preview and
PDF (measured, #263), and OpenMaker cuts it there too. Cutting objects on
other layouts has not been compared with FileMaker.

## Static layout pictures

A top-level Graphic object (type 3) shows the file-library image named by its
`libraryKey`, from the same `Layout.library_images` bytes Browse uses
([library images](re/library-images.md)). Preview, Save Records as PDF and Print
prepare one shared scene: no record, field or container content is fetched for a
static picture.

- Formats: embedded PNG, JPEG, GIF, BMP, TIFF and WebP through `image` 0.25;
  GIF/TIFF/WebP use the first static image, not animation or multiple pages.
  EXIF orientation is applied and samples become 8-bit RGBA with straight alpha.
  Embedded ICC profiles and gamma are ignored, as in Browse. Each side is at
  most 8192 pixels; encoded data and decoded samples are limited to 256 MiB.
- Static SVG has a separate `resvg` rasterizer: its own colors and alpha are
  preserved, without the button-icon tint path. It targets 288 dpi at the
  object's printed size, capped at 8192 pixels a side and 16 megapixels.
  Text uses the bundled fonts only: Inter where the SVG names no family, and
  Liberation Sans for any family that is not bundled (usvg falls back to a
  generic family, which would otherwise draw nothing). Browse draws the same
  SVG text in the same fonts [I, OpenMaker; FileMaker unmeasured].
- SVG is drawn in a worker process, never in om-gui's: usvg and resvg
  allocate and recurse in ways no check before them bounds (reference
  cycles through clip paths, masks, filters and patterns; pattern content
  cloned per shape; arcs flattened into billions of segments; filter
  results at the filter's whole region). `om-gui-pdf-worker --svg`, the PDF
  worker's executable (#566), draws one picture with its allocator capped
  512 MiB past its input. On Linux it turns off its own core dumps: an
  SVG it cannot bound ends it with an abort, and a dump would first copy
  up to that memory to the system's crash handler, which the kernel can
  wait for before the worker exits. om-gui kills it after 30 seconds,
  reads back at most the picture's pixels, runs one at a time, and takes
  any failure for an SVG that does not draw (error 3). Without the worker beside om-gui,
  SVG pictures refuse. Preview waits for none of this: a picture or button
  icon not drawn yet is drawn on OpenMaker's one Preview drawing thread
  while the page shows "Loading report pictures…" and the window keeps
  painting and taking input; each drawing that ends asks its window for a
  repaint, and the page is drawn then (the picture kept with Preview's other
  pictures). The thread draws one picture at a time, oldest request first,
  and runs only while some wait. At most eight wait, all windows together,
  a newer request dropping the oldest (whose window is told, and asks again
  if it still shows it), and each window keeps at most eight finished
  pictures waiting to be taken. A drawing is not started for a window that
  is closed or whose pictures were cleared (another snapshot of the layout)
  since it asked, and one under way then is not kept; the same picture
  asked for after a clear is drawn anew. A drawing that fails, panics
  included, is the picture's error. An SVG past the picture limit is
  refused in line, without copying it, and a drawn picture past the
  static-picture budget is kept to be refused again rather than drawn again.
  Save Records as PDF and Print, which run in the script worker, draw in
  line. Before building the tree the worker refuses input
  past 4 MiB (expanded for SVGZ) or 50,000 XML nodes, XML entity
  declarations, `<image>` (resvg is built without raster decoding) and
  `use`/`feImage` references outside the picture; for Browse and button
  icons it refuses none of those and leaves images out, within its memory
  and time limits. No network or filesystem resolver runs.
- Geometry: like Browse (egui 0.37 `Image::paint_at`), the picture stretches
  over the object's whole frame, without keeping its aspect ratio, cropping or
  centering. Root stacking, part clipping, part placement and page repetition are
  those of every report object. The object's own fill and borders paint below it.
- PDF: each distinct picture is embedded once per document as an 8-bit
  DeviceRGB, Flate-compressed image XObject, with a DeviceGray soft mask when any
  pixel is transparent; it is drawn with `cm`/`Do` into its frame, top row
  first. Preview uploads the same decoded samples as a texture (premultiplied
  once by egui). Resampling of enlarged pictures is viewer-dependent; Preview
  filters linearly like Browse.
- Decoded pictures are cached per owner: once per generated document, and per
  Preview session for the displayed layout snapshot (cleared on layout changes).
  The retained static-picture cache is capped at 512 MiB of encoded bytes and RGBA. SVG entries
  also include their raster size. Entries are reused only for identical encoded bytes, so a library key reused by
  another file, layout or snapshot never shows stale pixels.
- Refusals (error 3, before any output file or print job): a missing library
  entry, damaged or oversized image data or an SVG resource/budget refusal, a zero library
  key, a nonzero `mixColor` or undecoded GraphicLayoutObject fields, and the
  existing rotation, nesting/group, hide/label/conditional and object-flag
  guards. As in Browse, `pictFormat` is not interpreted (it appears to name the
  stored stream format, which is unverified); the stream signature decides.
  Preview reports a picture larger than the display's texture limit as
  unavailable.

Popover button icons and FileMaker's fit, crop and tint of a
static picture remain outside this slice. Native FileMaker output acceptance
for pictures is unmeasured.

## Style image fills

A style can fill an object or a part with library images
(`background-image`, property 1, layout-model.md 6.5 and 6.6), as
[Browse draws them](desktop-client.md#browse-mode). Preview, Save Records
as PDF and Print draw the same layers
(`ResolvedStyle::background_images`: a property's first 16, none whose
type is none) between the frame's fill and its border, the first layer on
top. Each is stretched over the frame and clipped to its rounded corners
([rounded frames](#rounded-frames)). A conditional format's image fill
applies with its fill option, as in Browse.

- The objects and parts are Browse's: every printed object but lines and
  ovals, and each printed part. The layout background, the body's fill
  below the last part, tabs and portal rows draw no image, and a turned
  object's image stays upright. A field under "Delineate fields on current
  record only" prints no image fill, as it prints no fill
  ([field borders and fill](#field-borders-and-fill)). A body split across
  pages stretches its image over the whole body, and each page shows its
  piece. A body's alternate rows print the body's image fill, as they take
  only the alternate fill color.
- Each image is read like a [static picture](#static-layout-pictures),
  from the same cache and with the same formats, size caps, SVG worker and
  budget: an SVG is rasterized for the frame's printed size, and a raster
  image is decoded once and embedded once per document, whichever frames
  and pages show it.
- A layer whose library image is missing or does not decode refuses
  every page that draws it, as a static picture's does. Save Records as
  PDF and Print then refuse the whole job (error 3). Preview refuses only
  those pages, so when the fill is on a part or object only some pages
  print, or comes from a conditional format only some records meet, the
  other pages still show ([page by page](preview.md)). Browse treats the
  two cases differently. It leaves out a layer whose image is missing: no
  library item has the key, or the item has no stream with a known
  signature. A layer whose image has a known signature but does not
  decode (a truncated PNG, for example) reaches egui's image painter,
  which paints its error mark in the frame, as it does for a graphic's
  picture that does not decode. A frame with no area draws no image.

This drawing is inferred: it follows OpenMaker's Browse, whose drawing is
itself OpenMaker's choice. FileMaker Pro's printing of image fills is
unmeasured, and background-size, -position and -repeat (properties 2 to 4)
are not decoded, so a tiled, cropped or original-size image prints
stretched too ([#2436](https://github.com/OpenMaker-Dev/openmaker/issues/2436)).

## Container fields

The object's [graphic format](re/data-format.md#graphic-format) places
its picture inside the field's content box. In an upright field a file
without a picture prints as a document icon above its name. A picture
that does not decode leaves the field empty.

For a centered proportional fit with reduction and enlargement (format
7), a uniform solid border, uniform inner padding and no frame padding,
reports use the inner border's padding instead of the text padding. A
positive border narrower than a point contributes one point. This
matches the PDF clip of a PNG in FileMaker Pro 26.1.1 on macOS. Other
image formats and Preview are inferred. Inner padding must resolve on
all four sides, including when a theme supplies zero. For missing values,
other styles and file icons the content box still uses
[Browse's rule](desktop-client.md#browse-mode),
the border width and text padding. This can differ from FileMaker when
the outer frame also has padding. Other picture alignments, file icons
and filenames have not been compared with FileMaker's PDF.

- The data is read for the printed record: Save Records as PDF and Print read
  the library member through the script host, waiting for it; Preview reads it
  through the window's calculation cache and shows "Loading report values…"
  until it arrives. A read that fails refuses the report (error 3 or the
  provider's code); it never prints an empty field in its place.
- Pictures (PNG, JPEG, GIF, BMP, TIFF, WebP and the preview FileMaker stores
  beside a PDF or HEIC picture, containers.md 6.2) are decoded with Browse's
  limits (16,384 pixels a side, 256 MiB), turned by their EXIF orientation,
  and kept at most at 300 pixels an inch of their printed size and 8,192
  pixels a side, once per data, frame, format and turn in a document or Preview
  session. One picture pixel is one point before scaling, as in Browse.
- Save Records as PDF and Print keep at most 512 MiB of decoded container
  pictures, since a Page Setup scale above 100% multiplies what each one
  holds. Past that budget the least recently used picture goes: once the
  page that shows it is written, it is embedded and its samples are freed.
  A picture shown again after it went is decoded again and refers to the
  image already embedded, so the document still holds each picture once.
  A page draws all its pictures, however large. A document within the
  budget is written as before, byte for byte. Preview keeps every
  container picture it showed until its pictures are cleared.
- A container field keeps its frame when it slides: it does not shrink.

For a fixed field outside a portal, Preview, PDF and Print also turn a
picture clockwise when local property 613 is 2700, graphic format 7
centers and fits it proportionally, and the content box has equal insets.
Fit uses the exchanged dimensions. The turn follows EXIF correction
and resampling. An empty field stays empty. A turned field containing
a file without a picture or an undecodable picture refuses output.

FileMaker Pro 26.1.1 printed a PNG in this direction (layout-model.md
6.5). Centering can still differ by a fraction of a point.
Other image formats, EXIF with a turn and the orientation of the frame
decorations are inferred. Browse and Layout still draw fields upright.
A GIF prints its first frame in either orientation. In upright fields,
PDFs without a stored preview, movies and sounds print as files.

## Buttons and groups

An ordinary button (layout object type 10) prints its style's frame and
fill, then its icon, then its label, laid out and measured like a text
object's (the label may hold merge fields). A group
(type 8, including a group that acts as a button) prints its own frame, then
its members, depth first in `childkey` order, each at its group's origin
plus its own bounds, as Browse stacks them. Groups may hold groups. The
button's script step and the group's are not used when printing.

A button's icon (its `libraryKey`'s library image) prints for display
types 1 to 5 (layout-model.md 5.6.1). The starter solutions' 30 icon
buttons within US Letter's printable width use 1 and 4: 29 have 1, Button
Setup's "Image only", and Add Assignee's labelled button has 4, "Icon at
left, text at right".

The icon and label are placed as Browse and Layout mode place them, by
the same code (`button_inner_box` and `button_icon_and_label` in
`document.rs`):

- A button whose label shows first reserves its inner border's padding
  (component 2, properties 101-104, absolute lengths), and its icon and
  label go in the box that leaves. When the padding leaves nothing,
  neither prints (the icon is still looked up: see the refusals below).
- The icon is a square of the icon size, at most that box's smaller side.
- **Type 1:** the square sits alone in the middle of the frame, and a label the
  object stores does not print. FileMaker Pro 26 prints Task Details' "Add
  Assignee" button this way: the "+" alone ([#201](https://github.com/OpenMaker-Dev/openmaker/issues/201)).
- **Types 4 and 5:** the square is centered down the box, at its left (4)
  or right (5) edge, inset 6 points, or not at all when the padding
  stores that edge (it is already reserved). The label is laid out beside
  it, from 4 points past the icon. A box narrower than the icon and its
  inset takes the inset in so the icon stays inside, and then no label
  prints, as in Browse (OpenMaker's choice; FileMaker Pro unmeasured,
  [#2372](https://github.com/OpenMaker-Dev/openmaker/issues/2372)).
- **Types 2 and 3:** the square is centered across the box, above (2) or
  below (3) the label, 8 points from it. The label's box spans the box's
  width and is as high as its lines, at most what the icon and the gap
  leave, and its text sits at the top of it. The pair is centered down the
  box.
- An SVG is tinted as Browse tints it (the icon component's color, else
  the frame's top border color, fills its `fm_fill` shapes) and drawn as
  Browse draws it (in the SVG worker, images left out), stretched into
  the square. It is embedded as a picture at 4 pixels a point, not as
  vectors. A PNG, JPEG, GIF, BMP, TIFF or WebP icon is decoded as a static
  picture, untinted.
- Conditional formatting colors the frame and label, not the icon, as in
  Browse.

Still refused (error 3, before any output file or print job):

- an icon with a display type other than 1 to 5, an icon missing from
  the library or that does not decode, a button that contains objects,
  and a button or group with fields this version does not decode;
- popover buttons, button bars and every other container: an object inside
  anything but a group, a portal or a tab control's front panel refuses
  the report ([Portals](#portals), [Tab controls](#tab-controls)), as does
  an object no container walk reaches (a containment cycle);
- a group, or a group's member, set to slide up, and a member whose top is
  in another part than its group's: how FileMaker slides grouped objects is
  unmeasured;
- hide conditions on buttons and groups, turns outside
  [Turned labels and buttons](#turned-labels-and-buttons), label
  calculations, unknown flags, the rounded frames
  [Rounded frames](#rounded-frames) lists and the conditional formatting
  [Conditional formatting](#conditional-formatting) lists.

FileMaker Pro's Preview and PDFs of the starters show a type 1 icon alone
and a type 4 icon left of its label (layout-model.md 5.6.1). The rest is
inferred from the model and the Browse rendering, not compared
with FileMaker's printed output: the inner padding (FileMaker Pro was
compared in Browse only, layout-model.md 5.6.1), types 2, 3 and 5, the
6 and 4 point spacing, the 8 point gap, and groups.

## Portals

A portal prints the rows it shows without scrolling, as Claris documents
for printing ("Printing records": only the data visible without
scrolling prints), laid out as Browse lays them out:

- Row height is the frame height less the top and bottom insets,
  divided by the number of rows. A solid edge and style 0 reserve space.
  Only the solid edge draws a line. An unset style and styles 1 and 2
  leave no gap. These rules come from Browse. FileMaker Pro's printed
  output for those edges is unmeasured. The first row shows the related
  record the portal's initial row names. The scroll bar does not print.
- Each row is filled in the portal's row style (component 12), an
  alternate row also in its alternate style (component 13) when property
  610 is set, and its borders in that style are drawn after every row and
  its objects; a row with no related record prints its fill and borders
  only.
- Objects that overlap the first row repeat in each row with a related
  record. Preview, PDF and Print place each object at its saved size and
  offset from the row's top left inside the frame borders. They clip the
  drawing to the visible portion of that row, including a partial last
  row. This keeps a field's wrapping and alignment even when its edges
  cross a row boundary or the edge of the portal's part. Fields,
  container fields, merge fields, conditional formatting and
  `LayoutObjectUUID` read the row's record (`Context::with_portal`,
  row number from 1), as a Browse portal row does.
- A label or field saved at or below the first row's bottom is left out
  of every row, including PDF text selection. This applies to a box with
  positive width and height that overlaps the first row horizontally,
  ends within the portal's height and has no children. The first row's
  bottom uses the same border inset as the clip. For example, with
  14 rows in 476 pt and two 0.25 pt borders, OpenMaker uses a row height
  of about 33.96 pt. FileMaker Pro printed two rows 34 pt apart
  ([#1406](https://github.com/OpenMaker-Dev/openmaker/issues/1406)).
  Other object checks still apply. OpenMaker refuses sliding in the
  same part because an omitted child might still hold back a slider.
- PDF and Print skip records the account cannot view before numbering
  rows and applying the initial row and row count. When the account has
  a record view limit, the client checks access even for an unsorted
  portal and refuses output if it cannot read a candidate. This follows
  [FileMaker Pro's Browse behavior](re/session-identity.md#25-what-openmaker-reads-and-answers)
  and is inferred for printed output.
- Related rows follow the relationship's order unless the portal has
  Sort portal records on (flag `0x8`, layout-model.md 5.3.2). A stored
  order alone has no effect. Preview, PDF and Print sort the full set of
  visible related records before taking the initial row and row count.
  A missing sort row holds Preview while loading. A failed read refuses
  the report even if Browse has cached the relationship order as a fallback.
- The usual order uses one ordinary stored data field of the
  portal's occurrence, first repetition, ascending or descending, with
  the field's collation and the stored empty-values option. Reports use
  Browse's sorter and its record ID tie break. A sorted portal can have
  up to 10,000 related records, the same bound as a grouped report.
- If the single key names a stored Date or Number on another table
  with no relationship path from the portal, the rows keep their
  relationship order. A field with the same number on the portal's
  table has no effect. This exception requires a known local occurrence,
  a direct equality join from the layout to the portal and no sort on
  that join. An unreadable relationship prevents OpenMaker from ruling
  out a path, so the exception does not apply. Other disconnected keys,
  including Text, Time, Timestamp and globals, still refuse. So do
  missing keys, keys on reachable occurrences other than the portal's
  own and sorting a related draft by another occurrence.

Refused (error 3, before any output file or print job):

- a portal with a filter, a missing or unreadable enabled sort, a
  noncanonical sort stream or a sort outside those options, including
  containers, global fields, calculations, custom orders and summary fields.
- a portal of the layout's own table, which shows the found set;
- a portal or a portal's object set to slide up, a group or portal inside
  a portal, other objects wholly outside the first row, and portal
  options this version does not decode.

FileMaker Pro's PDFs omitted a label and a text field below the first
row while keeping an adjacent label in both populated rows
([layout-model.md 5.3.2](re/layout-model.md#532-portal-options-portalflags)).
FileMaker Pro's PDF also showed a label following the related record that
made it visible (see [Hide object when](#hide-object-when)).
The rule for other field types, border widths, Preview and physical
printing is inferred. Clipping objects that straddle the row edge is
also inferred from Claris Help, saved child positions and Browse.

In ten [FileMaker Pro PDF exports](re/layout-model.md#532-portal-options-portalflags),
both directions of a disconnected Date or Number key printed the same
rows as sorting off. Descending sorts on the portal's own occurrence
changed the first ten rows. Other layouts, Preview, physical printing
and the remaining ordering rules are inferred.

## Tab controls

A tab control prints the panel its window shows, as FileMaker prints the
front tab: the one picked in Browse (Preview, its page plan included, reads
the window's choice, Print and Save Records as PDF the script's window
snapshot; a window New Window opens starts with none picked), else, as
Browse first shows it, its default panel, else its current one, else its
first, among the control's own panels
([desktop-client.md](desktop-client.md#browse-mode)).

- The control's frame, then the front panel in its active state (7), what
  the panel holds, and then every tab: each at its stored left edge and
  width, the control's tab height high, in its panel's style, active for
  the front tab and normal for the others, rounded by the panel's equal
  corner radii as other frames are, its label centered in the panel's
  text style (else the control's size and color).
- Other panels and what they hold are neither printed nor checked, as
  Browse paints only the shown panel: an object a report would refuse
  there does not refuse it.

Refused (error 3, before any output file or print job): slide controls, a
tab control or panel that slides up, a tab control inside a portal, a
control holding anything but panels, and tab control or panel options this
version does not decode.

That FileMaker prints the window's front tab is inferred from its
display; a panel a script brings to the front with Go to Object is the
front one from that step on. FileMaker's printed tab output has not been
compared.

## Hide object when

Preview, Save Records as PDF and Print evaluate a text or field object's
hide condition on each printed instance of its part. The record is the
one used for [conditional formatting](#conditional-formatting), including
the first or last record of a page or group. The condition sees the
physical page number and the object's UUID. When needed, `Self` reads
the field value in its repetition or the text with its merges resolved.
A true condition (including a FileMaker `?` result) leaves the object
out of the page entirely, including its frame, text and container data.
Its space remains. Hide when printing still takes precedence.

A field object evaluates its condition once, in its first displayed
repetition, before its cells are drawn, so a hidden field skips the
reads only drawing needs (`Self` and the condition's own references
are still read to decide). There `Get ( CalculationRepetitionNumber )`
is that repetition, `Self` and an unsubscripted reference to the
repeating field read it, and other fields keep their values. A true
condition leaves out every cell. For an ordinary (non-repeating) field
the repetition number is 1, as in its conditional formatting (5.4);
for hiding that is inferred, not measured: before #1388 OpenMaker
gave 0, so a field hidden by `Get ( CalculationRepetitionNumber ) = 0`
now prints. Other objects (a text object's merge fields) keep
repetition 0. In FileMaker Pro's saved PDFs, two horizontal
rows starting at repetition 2 compared the repetition number, the
unsubscripted field and a non-repeating global, and only the row whose
condition was false printed
([layout model 5.4](re/layout-model.md#54-field-control-styles-fieldlayoutobjectdisplaytype)).
Single fields bound to a later repetition, vertical stacks and `Self`
follow Browse's rule, unmeasured in print.

Inside a portal, the condition runs separately in each populated row.
It sees that row's related record and row number. Hiding an object
leaves the row background and spacing intact. In FileMaker Pro's PDF,
a label hidden when a related field was empty appeared only beside
the populated value, whether it was in the first or second row.
The flag and mode checks and the label comparison are in
[layout-model.md 5.5.2](re/layout-model.md#552-hide-object-when-and-apply-in-find-mode).
Apply in Find mode has no effect here. Spacing was compared with
FileMaker Pro in one trailing grand summary (layout-model.md 5.8).
Other record contexts, spacing elsewhere, sorted rows, field objects,
`Self`, row numbers, Preview and physical printing are inferred.
OpenMaker's Preview follows this. Its PDF and Print output support
less: a rule that reads a related field, such as that label's, refuses
output with error 3 (see the checks below).

In Preview, each hide condition reads a snapshot of the report's
variables. Assignments within that evaluation stay local to it. This
lets a calculation that waits for data run again without applying side
effects twice. FileMaker's handling of these assignments is unmeasured.
In PDF and Print output, a rule that reads or assigns a variable
refuses instead.
An unanswered `Get` selector, such as `Get ( ScriptName )` in Preview
([#2325](https://github.com/OpenMaker-Dev/openmaker/issues/2325)), leaves
visibility unknown. As in Browse, nested ExecuteSQL evaluations do not
report their own unknown answers.

When a script step saves or prints the report, its hide conditions and
conditional formats read the step's script `Get` answers as the step's
own calculations read them: `Get ( ScriptName )`,
`Get ( ScriptParameter )`, `Get ( ScriptResult )`, `Get ( LastError )`
and the other selectors the script runtime answers
([#1366](https://github.com/OpenMaker-Dev/openmaker/issues/1366)). They
are taken when the step runs. A Print that an OnRecordCommit trigger held
takes them when the trigger lets it print: the name and parameter of the
script whose variables it reads, and the result and trigger answers of
the frame that ran Print, even when the trigger's exit started another
script. Save Records as PDF or Print chosen from a menu while no script
runs answers `Get ( ScriptName )` and `Get ( ScriptParameter )` empty, as
Browse does, and the other selectors as the runtime does outside a
script (`Get ( LastError )` is 0). The report's text, merge fields,
calculation fields and grouping, and Preview, do not take these answers.
FileMaker's answers and when it takes them are unmeasured.

Before PDF or Print output, every hide condition and conditional format
on the layout is checked, in every branch, whether or not its object
prints. A rule may use only literals, comparisons, `not`, `and`, `or`,
`xor`, `&`, `If`, `IsEmpty`, `LayoutObjectUUID` on an object with a UUID,
`Get` of the record ID, record number, page number, window mode or
calculation repetition number, a script selector the step answers, and
stored data fields of the report's table occurrence that are not
containers (also globals and repetitions). `Self` is allowed only on a
field object bound to such a field. Anything else refuses output with
error 3 before the file is replaced or a job is submitted: a calculated,
summary, related or container field, `Self` on any other object,
ExecuteSQL, GetSummary, GetNthRecord, Evaluate, custom and plug-in
functions, `Let`, and any `$` or `$$` variable. So does a script selector
the step does not answer (`Get ( TriggerKeystroke )` outside a trigger),
`Get ( SessionIdentifier )`, and a script parameter or result that a
calculation other than a single literal produced, whose calculation is
stored in a form OpenMaker cannot decode, or that read a field the
account cannot read. These limits are OpenMaker's own: the host that
checks a rule cannot otherwise be sure it sees what prints. They refuse
some reports FileMaker presumably prints
([#2510](https://github.com/OpenMaker-Dev/openmaker/issues/2510)).

Preview waits for pending reads. A failed read, an unknown answer
reported by the calculation host or an unreadable condition refuses
the report (error 3 for PDF and Print). In PDF and Print, a rule
refuses when it reads a field the account cannot read, a record deleted
since the found set was read, a row the account may not view or a
global the host marks unavailable, even inside `IsEmpty`, where such a
read would otherwise err or read empty. So does a field object's own
value that a conditional format reads as `Self`, read from any of
these, unless reading the field's content already fails: on a record
deleted since the found set was read, output stops with that read's
error 101 before the format is checked. Either way nothing is written
or submitted. A field that is merely empty still reads as empty. As a
precaution, a mismatch
between flag `0x4` and the stored formula also refuses output, even
though FileMaker shows an object with the flag alone. Hide conditions
on objects other than text and fields are unsupported.
A body or trailing grand summary can combine fixed objects with hide
conditions and [stationary labels and lines](report-sliding.md) marked
Slide up without resizing the part.
Other combinations of hide conditions and sliding remain unmeasured
and refuse output.

## Conditional formatting

A text object's, field's or button's conditional formats print as Browse
shows them, record by record:

- Each condition is evaluated on the record the object prints for (in a
  header the page's first record, in a footer its last, in a sub-summary
  part its group's first or last record), with the report's page number.
  `Self` is the field's value for a field, otherwise the object's printed
  text, and `LayoutObjectUUID` is the object's, as in Browse.
- Each field cell evaluates its own conditions. `Self` is that cell's
  value. `Get ( CalculationRepetitionNumber )` gives 1 for an ordinary
  field and the bound repetition for a repeating field, even when only
  one cell is visible. If the visible range starts at 2, the third
  cell reads 4. An unindexed repeating field reads that repetition.
  A non-repeating field keeps its value in every cell without `Extend`.
  FileMaker Pro showed this for horizontal rows and single cells in
  saved PDFs ([layout model 5.4](re/layout-model.md#54-field-control-styles-fieldlayoutobjectdisplaytype)).
  Vertical stacks, references to other repeating fields and single cells
  bound to a later repetition in a portal row are inferred.
- Matching formats apply in stored order. A rule can keep a text color,
  fill or point size even when that option is off. Only enabled options
  replace those values from the object, a character style or an earlier
  rule. Other properties, including borders, font family and weight, still
  apply as stored. A condition that gives an error or `?` holds, as in
  Browse.
- Preview evaluates them with the window's calculations, PDF and Print with
  the script host's: the same formulas on the same records. In PDF and
  Print every conditional format is checked as hide conditions are, with
  the same script answers and limits ([Hide object when](#hide-object-when)).
  The field is still evaluated once for its formats' `Self` and again to
  print it, so an assignment in it runs twice. `Get (
  WindowMode )` is 2 in Preview and 3 in PDF and Print output (Claris: 3
  while printing is in progress; that a PDF counts as printing is
  inferred), so a format such as the starter solutions' `Get ( WindowMode )
  = 0` shows in Browse only.
- A [sliding field](report-sliding.md) uses its active formats when
  measuring the text as well as when drawing it. If the field resizes
  its part, its conditions can change the page breaks. In Preview,
  shrinking fields and fields showing several repetitions, even at a
  fixed height, use the same snapshot and read checks as hide conditions.
  A failed read or an unknown answer, including an unavailable script
  selector, stops output with error 3 even if the formula returns a value.

Refused (error 3, before any output file or print job):

- conditional formatting on any other object (a rectangle, line, oval,
  picture or group);
- a condition whose style sets corner radii;
- what a condition makes unsupported elsewhere, such as italic text in a
  family other than Arial, Helvetica or Optima.

FileMaker Pro's saved PDFs showed which flags enable text color, fill
and point size for a field with a formula condition
([layout-model.md 6.7](re/layout-model.md#67-cascade-how-local-overrides-combine-with-theme-styles)).
A predefined equality condition gave the same color and fill behavior.
Size on predefined conditions, other conditions and properties, other
object types and the behavior in Preview and Print are inferred.

## Web viewers

OpenMaker does not print a web viewer's page (#278). So that a layout with a
web viewer still prints, and the gap shows on the page rather than as a blank
box, a web viewer prints:
- its own frame and fill;
- the caption "Web viewer: OpenMaker does not print web pages." on a plate,
  styled as Browse labels a viewer it shows no page in: 12-point caption gray
  text on a light plate with a hairline border, 6 by 3 points of padding, 4
  points above the viewer's bottom edge, wrapped to the viewer's width.

The plate is centered on the part of the viewer within the printable width,
so a viewer that crosses the page edge still shows it. That is the case for
Contact Details in the Contacts starter on US Letter. A viewer too small for
the caption refuses the report (error 3). So does a web viewer in a portal
row. Charts and plug-in objects, the other external objects, stay refused.

What FileMaker prints for a web viewer (presumably the page it shows) has
not been measured. The caption is OpenMaker's own, not FileMaker behavior.

## Rounded frames

A frame's corner radii are style properties 32-35, one per corner
(layout-model.md 6.5), each a length or a horizontal and vertical pair
(`coordVal`, which the starter solutions' themes use; a pair of equal radii
is one circular radius). A missing radius counts as 0. When all four corners
share one absolute radius (pt, px, cm, in, mm or pica), the report rounds
the fill and strokes the border once along the rounded outline, inside the
bounds. The radius is capped at half the frame's smaller side, as in CSS.
This applies to
text objects, fields, rectangles, rounded rectangles, buttons and groups.
Rounded rectangles (type 6) use their own `rounded` style (52), so the
layout's style cascade supplies the radius, fill and border. Preview rounds
the scaled radius to whole points, up to 255.

Refused (error 3, before any output file or print job):

- corners of different radii;
- an elliptical corner (a pair of different radii);
- a radius in `%`, `em` or `line`, or an automatic value;
- a rounded frame whose border is not the same width, color and solid style
  on every side;
- a rounded frame whose border is as wide as, or wider than, its smaller
  dimension (OpenMaker refuses a collapsed or reversed inset);
- a rounded frame on a picture, and a rounded part, including a body's
  alternate style when it prints.

This print geometry is inferred from the layout model. FileMaker Pro's
printed and PDF output for rounded frames is unmeasured. OpenMaker's
[Browse mode](desktop-client.md#browse-mode) also draws uniform solid
borders inside rounded frames. It uses the top-left radius throughout.

## Translucent colors

A translucent fill, border, line or text color prints blended over what is
beneath it, as Browse draws it. Browse's colors keep 8 bits of opacity, and so
do reports: the alpha is rounded to 255ths.
- **PDF and Print.** Each translucent paint operation runs in its own saved
  graphics state, with an `ExtGState` setting that opacity (`/ca` and `/CA`).
  The page lists one such state per opacity it uses. Later drawing is opaque
  again.
- **Preview** paints the same colors with egui's alpha blending.
- Fully transparent colors draw nothing, as before. A color with a component
  outside 0-1 still refuses (error 3).

The starters' case is Meetings > Meeting Details: its DURATION button fills at
50% while `IsEmpty ( Duration )` holds (#622). That FileMaker prints it blended
is inferred from Browse; its printed output has not been compared.

## Focused acceptance

`cargo test -p om-gui --lib pdf_` exercises the real desktop runtime/host, generates
found-set (three pages) and current-record (one page) output from synthetic data,
keeps the selected record/index, and verifies cancellation, an append
without the PDF worker and unsupported security options preserve existing
output (`tests/script_engine.rs` appends with the worker). The found set is deliberately shuffled;
fields include a calculation using `Get ( RecordNumber )` and a formatted currency
value. A second check refuses text overflow and a summary part. A small pagination
unit check verifies repeated parts, whole-record transitions and oversize refusal.
The grouped check saves `grouped-sub-summaries.pdf` (and a `grouped-sorted.pdf`
copy of its sorted three-page output) before the unsorted and refused runs.

`cargo test -p om-gui --lib pictures` covers static pictures with anonymous
pixels generated in the test: a transparent PNG over a colored frame below a
label and a stacked patch, an asymmetric JPEG stretched into every body, and the
PNG repeated in each page's footer. The three-page PDF and the fake Print job are
byte-identical, embed one PNG (with soft mask) and one JPEG, and are rasterized
in-process with `hayro` to check known pixels for alpha, orientation, stacking
and placement; headless Preview checks the same points on its first and last
pages. Damaged and missing pictures leave the saved PDF unchanged and spool
nothing; tinted and nested pictures refuse, as do SVGs with images, outside
references or entities, while SVG text in a family that is not bundled still
draws (unit tests draw SVG in-process). `cargo test -p om-gui --test
svg_worker` drives the worker executable: an SVG comes back drawn at the
size asked for and at its own, and a clip-path cycle, nested pattern
clones and a huge filter region each fail in the worker while the test
process carries on; through Browse's loader, an SVG declaring
entities draws without the image it names on the local disk, a raster
past the limits is drawn smaller, and the four SVGs of
[#303](https://github.com/OpenMaker-Dev/openmaker/issues/303) fail in the
worker. Decoding is compared with
Browse's loader, including an EXIF-rotated JPEG, and reused library keys with
other bytes are decoded again.

Set `OM_PDF_ARTIFACT_DIR` to retain those PDFs; otherwise the test uses an owned
temporary directory. Render every page with `pdftoppm`, inspect the page transitions
and repeated parts, and use `pdfinfo`/`pdftotext -layout` to confirm page count,
record order, calculated values and embedded Unicode text. No customer layouts or
records are used. GUI/workspace tests require the normal xvfb environment on Linux.

## Primary references and dependencies

- [Claris Save Records as PDF](https://help.claris.com/en/pro-help/content/save-records-as-pdf.html)
  describes current layout formatting, record scope, paths, dialog/cancel and output
  options. Native slot/chunk evidence is in `docs/re/script-steps.md` sections 11.6-11.7;
  this feature deliberately does not reinterpret platform PrintSpec chunks.
- [pdf-writer 0.15.0](https://docs.rs/pdf-writer/0.15.0/pdf_writer/),
  [font API](https://docs.rs/pdf-writer/0.15.0/pdf_writer/writers/struct.Type0Font.html)
  and [license manifest](https://docs.rs/crate/pdf-writer/0.15.0/source/Cargo.toml.orig):
  MIT OR Apache-2.0. Writes page trees, paths, content streams and embedded CID fonts.
- [ttf-parser 0.25.1](https://docs.rs/ttf-parser/0.25.1/ttf_parser/struct.Face.html):
  MIT OR Apache-2.0. Measures the same glyph advances used by the PDF font widths.
- [tempfile 3.27.0 persist](https://docs.rs/tempfile/3.27.0/tempfile/struct.NamedTempFile.html#method.persist):
  MIT OR Apache-2.0. Stages output in the destination directory and atomically replaces
  it. The output file is synced before replacement; directory crash durability is
  not promised.
- Bundled Inter font license: `crates/om-gui/assets/fonts/Inter-LICENSE.txt` (OFL 1.1).
- Bundled Liberation Sans font license: `crates/om-gui/assets/fonts/LiberationSans-LICENSE.txt` (OFL 1.1).
