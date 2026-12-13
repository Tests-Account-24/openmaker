# Sliding objects and resizing parts in reports

Preview, Save Records as PDF and desktop Print close up blank space the way
FileMaker's "Sliding & Visibility" options describe, for objects that slide
**up** or **left**. All three use the same planning and drawing code
(`report::plan_report`, `report::prepare_page`). A calculation can give
different results in different modes. For example, a format that depends
on `Get ( WindowMode )` can change the font size and page breaks between
Preview (2) and PDF or Print (3). Using 3 for saved PDFs is inferred.
Sliding applies to printed pages only.

## Decoded options

The options are bits of `LayoutObject.flags` (protobuf field 3). They were
decoded from FileMaker Pro 26.0.3 ([layout model 5.8](re/layout-model.md#58-printing-and-sliding)):

| Option (Inspector) | Bit | OpenMaker |
|---|---|---|
| Sliding up | `0x10` | supported |
| Sliding up based on: Only objects directly above | `0x8000` set | supported |
| Sliding up based on: All objects above | `0x8000` clear | supported |
| Also resize enclosing part | `0x40` | supported |
| Sliding left | `0x20` | supported in body and summary parts, alone in its part |
| Hide when printing | `0x200` | supported: the object and what it holds are left out |

`0x8000` and `0x40` mean nothing without `0x10`. FMEngine's slide record reads
them only when `0x10` is set, so OpenMaker ignores them on objects that do not
slide up. `om_layout::sliding` names the bits, and `LayoutObject::slide_up`
reads them.

## Portable model

The rules follow Claris's
[Removing blank spaces in printouts](https://help.claris.com/en/pro-help/content/removing-blank-spaces.html)
and [Troubleshooting layouts](https://help.claris.com/archive/help/13/fmp/en/html/create_layout.9.68.html).
Each printed part (one record's body, one group's sub-summary, a grand
summary) is laid out on its own:

- **Fields shrink.** A field set to slide up shrinks to the height its
  wrapped text needs, including padding. Its fill and borders shrink with it.
  An empty sliding field collapses to nothing and paints nothing. Field
  objects that do not slide never shrink. Other objects (text, merge text,
  shapes, lines, pictures) slide but never shrink.
- **Objects rise.** An object set to slide up rises by the least that its
  nearest objects above it rose (moved plus shrank). "Nearest" means not
  separated from it by another such object. With *All objects above* these
  are the nearest objects across the whole part. With *Only objects directly
  above* they are the nearest objects that overlap it horizontally. So:
  - the gap between neighbours stays, and an empty field's own height is
    removed, so a column closes up as a whole;
  - an object that does not slide rises by nothing, so it holds the objects
    below it ("a line that is not set to slide" blocks them);
  - with nothing above it, an object does not move;
  - *All objects above* keeps rows level across columns, while *Only
    objects directly above* lets each column close up on its own.
- **A caption beside a field.** A shorter plain label on the left of a
  taller field can start level with it or up to 5 pt lower and must end
  above its bottom. Both slide up based on all objects above and resize
  the part. The gap can range from a 9 pt overlap to 10 pt of space.
  OpenMaker uses the range tested in
  [FileMaker](re/layout-model.md#58-printing-and-sliding). FileMaker's
  actual thresholds are unknown. The field clips
  overflowing text at its original height. When these two are the only
  nearest neighbours above an object, it follows the lower printed edge
  of the pair. An empty field still leaves the caption's height. The same
  rule applies if the pair alone determines the part's bottom.
  Measurements cover a horizontal rule below one pair. Intermediate
  spacings, a gap combined with a vertical offset, other followers and
  part resizing are inferred. Larger sets of
  neighbours still use the least movement above. Font metrics can change
  the resulting heights.
- **No new overlaps.** An object stops at the printed edge of a neighbour
  above it that overlaps it horizontally. Two aligned horizontal rows of
  repetitions can keep a saved 1 pt overlap. They must have the same left
  and right edges and cell count. The upper row must slide up based on
  all objects above and resize its part. The lower one can do the same
  or stay fixed. No other object in the part may have its top or bottom
  on or within the shared strip, even in another column. If the upper
  row collapses, a sliding lower row stops at its top. The overlap never
  grows.
- **Parts shrink.** A body, sub-summary or grand-summary part shrinks by the
  least that its lowest *resize enclosing part* objects rose. The gap below
  them stays. For the overlapping rows above, a fixed lower row keeps
  the part at its saved height when the upper row is one of the lowest
  resizing objects. This holds even when every upper cell is empty.
  An unrelated object that would be cut off still stops the report.
- **Sliding left** closes up a line the same way across, from Claris's
  description ("Reduce the width of the selected fields to the minimum
  needed for their data", the selected objects shifting left by "the amount
  of space that the fields to the left of" them shrink). Everything below is
  inferred from it; no FileMaker output with a sliding-left object was
  compared:
  - a field set to slide left narrows to the width its text needs on one
    line, including side padding and room for ink that extends beyond
    the glyph advances after alignment; an empty field, an empty container
    field among them, collapses to nothing and paints nothing, as one that
    slides up does; a container field holding data keeps its width; other
    objects move but never narrow;
  - an object set to slide left moves left by the least that its nearest
    objects on its left on the same line (overlapping it vertically) moved
    and narrowed, so the gaps between them stay; an object that does not
    slide holds what is on its right, and with nothing on its left on its
    line an object does not move;
  - an object never moves over an object on its left on its line;
  - parts keep their height (sliding left resizes nothing), so pagination is
    unchanged.
- **Fixed parts.** Claris: "Headers, footers, title headers, title footers,
  and top navigation and bottom navigation parts never shrink or slide up."
  An object in a header, footer, title header or title footer set to slide
  up, or to resize its part, prints where it is placed, as one that does not
  slide: none of the sliding refusals below apply to it, and a field there
  whose text does not fit is cut at its box like any field that does not
  slide. (Navigation parts do not print at all, so their objects are left
  out whatever they are set to.) That FileMaker ignores the options
  there, rather than refusing them in some other way, is read from that
  sentence; no FileMaker output with a sliding header object was compared.

Pagination (`om_layout::pagination::paginate_with`) places each part at its
printed height. A part is measured with the record and the physical page it
lands on. If it moves to a new page, it is measured again there, so content
such as `Get ( PageNumber )` measures as it prints. Group anchors, group
summaries, title/grand parts, current-record output, Get ( PageNumber ) and
Print page ranges keep their existing meaning ([report sections](report-sections.md)).
When a page is drawn, each part's layout must produce the height it was
planned with. Content that changed in between refuses the page; it is never
drawn overlapping.

## Refusals

Each refusal returns error 3 with a reason. PDF and Print refuse before any
file is staged or job spooled. Preview shows the reason instead of a page.

- An object that slides left in a header, footer, title header or title
  footer: Claris says only that those never slide up.
- A part where objects slide both left and up (or one object does both):
  which FileMaker applies first is unmeasured.
- A field that slides left whose text takes more than one line, or is wider
  than the field (so that it would wrap): how a field of several lines
  narrows is unmeasured.
- Centered or right-aligned text whose ink needs more than the field's
  original width, or whose right edge extends beyond its advance when
  right-aligned. That right edge cannot fit by widening the field.
- An object that slides up or left in a part with an object hidden when
  printing, one beyond the printable width or a label or field omitted
  below a portal's first row. The [exception for fixed fields above
  the first sliding object](portable-pdf.md#wide-layouts) applies only
  beyond the printable width. With Hide when printing set on any object,
  OpenMaker still refuses sliding in that part. Whether FileMaker lets
  an object slide into the space of the other omitted objects is
  unmeasured.
- A part with both a hide condition and sliding, with one exception.
  A body or trailing grand summary may have fixed objects hidden by a
  condition if only labels or lines slide. They must slide up without
  resizing the part and have no hide condition themselves. No field
  can shrink to move them. FileMaker Pro kept the signature labels
  and lines in place in [both kinds of part](re/layout-model.md#58-printing-and-sliding).
  Other layouts, including labels with merge fields, lines at other
  angles and sliding based only on objects directly above, are inferred.
- An object that slides and overlaps another object in its part, except
  the caption and field above, the aligned rows of repetitions above and
  overlaps among plain labels, lines and rectangles or fixed fields when
  only sliding up and the part has no sliding field or sliding merge text.
  These objects stay in place.
  This is inferred from a
  leading sub-summary with labels and lines over a fixed rectangle and
  a line across a fixed field. A third object with an edge at the join
  of the rows of repetitions, as described above, rules out their
  exception. Other overlaps are unmeasured.
- An object that would be cut off by its resized part. For example, a fixed
  object near the bottom of a part whose higher objects resize it. Set it to
  slide up and resize the part too.
- The [ordinary report limits](portable-pdf.md) still apply. A field
  showing multiple repetitions cannot slide left. Only a horizontal
  row can slide up. A fixed field's
  overflowing text and a left-sliding field's vertical overflow print cut. Groups
  and portals print only when they do not slide.

## Costs and limits

- If no part resizes, the plan is still made from the record count. Sliding
  then moves objects within fixed-height parts on the pages being prepared,
  and nothing more is read.
- If a part resizes, its height depends on each record. The report is then
  measured over the whole selected found set, and is limited to 10,000 records
  (`MAX_GROUPED_RECORDS`, shared with grouped reports).
  - Measurement reads the shrinking fields' values and active conditional
    formats for the record and page. Drawing reads both again. This lets a
    font change affect line breaks, field height and pagination. If the
    part's height differs from the plan when drawn, output stops with
    error 3. A page move or a look ahead to the next group can evaluate
    a condition again. Time-dependent formulas can give different
    results on each pass. A shrinking field's conditions read a snapshot
    of the report variables and discard changes made during evaluation.
  - Preview reads the found set's record ids once, through the window's
    calculation cache, as it does for grouped reports. It requests every
    record's data at once, and measures while values are pending so that one
    pass requests everything. It shows "Loading report…" until the plan is
    complete.
  - When a shrinking field's condition depends on an unanswered request,
    such as a failed related read or an unavailable `Get` selector,
    Preview, PDF, Print and script page movement refuse it with error 3.
    This also applies when the field can move other objects within a
    fixed-height part. Slide flags in headers and footers have no effect.
  - The plan is kept until the found set, data generation or paper changes.
    Measuring does not depend on Browse's record pages.
  - Script page movement in Preview, PDF and Print measure synchronously
    through the script host.
- Geometry tolerances are 0.01 point. FMEngine's vertical slide calculation
  (`SlideDeltaCalculator::GetSlideDV`) compares edges with 4-point margins
  whose role is not decoded, so objects within 4 points of each other may
  slide differently natively.
- Portal row omission, panel controls,
  merge-field line collapse and part page breaks are not implemented.

FileMaker Pro printed a horizontal row of repetitions at a common height
and recovered the space above it ([layout model 5.4](re/layout-model.md#54-field-control-styles-fieldlayoutobjectdisplaytype)).
Increasing one repetition's point size with a conditional format
moved the following row down. OpenMaker measures each cell in its
active style and infers that the tallest cell sets the row height.
A wholly empty row collapses. Unequal line counts and exact heights in OpenMaker
have not been compared with FileMaker.

Native observations cover the caption and stationary summary above.
FileMaker Pro kept the same row spacing in two exports of a
[wide report](re/layout-model.md#58-printing-and-sliding) with fixed
fields beyond the printable width.
FileMaker PDF trials showed that enabling a different font size in a
conditional format can move the next object
([layout-model.md 6.7](re/layout-model.md#67-cascade-how-local-overrides-combine-with-theme-styles)).
Exact heights and the evaluation order in Pro remain unverified.
FileMaker Pro printed a horizontal row of repetitions at a common height
and recovered the space above it ([layout model 5.4](re/layout-model.md#54-field-control-styles-fieldlayoutobjectdisplaytype)).
With a 1 pt overlap, touching edges and a 1 pt gap, a sliding row
followed a 12 pt high row at distances of 11, 12 and 13 pt. The empty
upper row collapsed and the lower row stopped at the upper row's top.
The PDF clips showed that one or six pairs with fixed lower rows kept
the full body height. With one empty upper row and both rows sliding
and resizing, the body shrank from 553 to 71 pt. OpenMaker infers that
the tallest cell sets the row height and that the lower row determines
how much space the pair gives up at the bottom of the part. Applying
this to summaries, other body flags or parts with unrelated resizing
objects is inferred. A lower row that slides without resizing the part
still refuses at a 1 pt overlap.

Other cell counts, longer stacks, the "nearest objects" reading of
*All objects above* and *Only objects directly above*, the general
rule that an object stops at its neighbour's printed edge, the shrinking
of borders and fill, and the refusals are inferred. Unequal line counts
and exact heights in OpenMaker have not been compared with FileMaker.

## Acceptance

All fixtures are synthetic. `sliding_document` is an address block grouped by
Region:

- Name, Street, Suite and Notes fields slide up based on the objects directly
  above them, and resize the body. Suite is empty for even ids; Notes has
  0-3 lines. A condition sets Notes to 10 pt on record 9 and leaves
  the other records at 12 pt.
- A fixed label holds the blue patch below it.
- A separator line slides based on all objects above it and resizes the body.

Its tests are:

- `sliding_address_blocks_close_up_and_resize_parts_in_pdf_print_and_preview_pages`
  (script host):
  - saves two pages where fixed bodies need three, and the fake Print job is
    byte-identical;
  - Preview page movement reaches page 2;
  - each Name, Street, Suite and Notes line sits at the expected PDF text
    origin, and empty Suites leave no text;
  - group headings and Get ( PageNumber ) stay on their pages;
  - rasterized pixels show the fixed patch in place and the rule risen with
    Notes;
  - a slide-left variant keeps the earlier PDF and spools nothing.
- `sliding_preview_measures_shrunk_parts_like_the_pdf_and_keeps_browse_state`
  (headless Preview, record ranges of two): shows the same two pages, body
  heights and object offsets, then keeps the Browse record and found set
  without writes.
- `conditional_formatting_and_hide_conditions_follow_the_printed_record`
  checks the spacing of signature labels when fixed fields above them
  hide on the first record.
- `sliding_refuses_unsupported_options_overlaps_and_cut_off_objects`:
  - the overlap clamp (a 60-point body);
  - an overlapping caption beside an empty field and an overflowing one;
  - a merge variable excluded from the caption rule and an overlapping
    rule and fixed field that print unchanged;
  - refusals of sliding left and up in one part, sliding beside a hidden
    object, overlap, cut-off and rotation;
  - header and footer objects set to slide up, one of them overlapping
    another, print byte for byte as the same objects without the option,
    and a sliding header field whose text does not fit prints cut.
- `sliding_left_closes_up_a_line_of_fields`: two fields and a label set to
  slide left close up behind a narrowed first field, keeping their 5-point
  gaps; a first field that does not slide holds the line; and sliding left
  in a header, in a part that also slides up, and in a field of two lines
  each refuse.
- `measured_parts_flow_by_printed_height_and_remeasure_on_their_new_page`
  (om-layout): measured pagination, re-measurement on the next page, and
  refusal of out-of-bounds heights.

`OM_PDF_ARTIFACT_DIR` keeps `sliding.pdf` and its `sliding-hayro-page-*.png`
renders. `OM_PREVIEW_ARTIFACT_DIR` keeps `sliding-first.png` and
`sliding-last.png`.

Preview remeasures cached pages when script variables or the window's calculation context change, including updates to other windows of that file. A targeted object refresh also expires the plan so newly measured text does not retain an old part height. This does not alter the found set or current record.
