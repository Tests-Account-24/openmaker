# Field auto-entry and validation metadata

Status: metadata recognition is implemented in `om-hbam::FieldOptions`;
`om_data::rules` (used by `om-provider` and by OpenMaker Server's scripts)
evaluates auto-entry, stored calculations and validation for native
creation and text updates with `om-calc`. It supports
auto-enter calculations and stored calculations of any result type but
container (recomputed when a field they read changes, honoring "do not
evaluate if all referenced fields are empty", option `0x20`), clock, account,
user and UUID `Get` selectors, constants (`0d`), account and date/time audit
variables, required values, maximum length, validation by calculation with
the field's message, and uniqueness of text fields. Contacts' actual stored
Initial formula is decoded from its compiled stream without field-name
special cases. Lookups are performed only in the exact-match form below
(Lookups); serial numbers as below (Serial numbers), reserved on the host.
A container field a formula reads is read as its data, through the
write's container reader. An auto-entered or validation calculation may
read one repetition of a non-container global of its own table. Other
global reads, entry from the last visited record, summary fields, plug-in
functions, custom functions that read fields outside the measured named
Text case, and dependency cycles fail
preflight. The supported lookups, related reads and unstored calculations
are listed in docs/record-writes.md, Limits.

The provider preserves creation metadata on updates, refreshes modification
variables, checks unique values with the server under a lock on the field's
index (write-path.md 1.3), uploads the complete record, commits it and verifies
generated values and the modification count by reading the record back.
Local dates/timestamps use the observed US storage form; user-name variables
use the desktop's user name (Settings' User Name, calc-functions.md 6.1.3),
separately from the authenticated account. Full locale, expression and validation coverage remains
incomplete. The static observations below supplied the implementation boundary.

## Evidence boundary

Read-only corroboration used the user's local `test project.fmp12` capture
copy. Static evidence comes from the installed FileMaker Pro 26.0.3.307 arm64
frameworks, before ASLR:

| Thin image | SHA-256 |
| --- | --- |
| DBEngine | `43ddff25a568fe3843b1aaadf4f295ca1c1a20c87ce91add75b990f0175bdb61` |
| FMEngine | `a134427e0d7294403c1e0a903a12ab02b3ea665f28ee11bfa6f137efd7e80921` |

Focused LLVM disassembly and exported symbols supplied these observations.
The shared REA large-image Ghidra startup timed out, so this investigation has
no REA Evidence IDs. Those static observations alone establish neither a
successful native write nor the server's behavior after a raw op70 commit.

## Assigning the stored text again

[O] Two local copies in FileMaker Pro 26.1.1 on macOS had a saved
record, blank Text fields (one repetition, option and validation words
zero) and a modification Timestamp. Each script saved the initial
modification count and timestamp in variables and reported the change
after Commit Records. Scripts ran more than a second apart. The first
copy used the same field throughout, starting blank. All assignments
used Set Field by Name except the last one on the first copy, which
used Set Field ([#1518](https://github.com/OpenMaker-Dev/openmaker/issues/1518)).

| Copy | Assignments before Commit Records | Count increase |
| --- | --- | ---: |
| 1 | Clear the blank field | 1 |
| 1 | Set six characters | 1 |
| 1 | Set the same six characters again | 1 |
| 1 | Set the same six characters again by field reference | 1 |
| 2 | None | 0 |
| 2 | Set six characters and clear the field | 1 |
| 2 | Clear two blank fields | 1 |
| 2 | Clear, commit, clear again and commit | 2 |

All reported errors were zero. RecordOpenState was 2 after assignment,
0 before the untouched commit and 0 after each script's final commit.
The timestamp changed in every script with an assignment and stayed
put in the untouched control. The closed files both had four more
modifications (write-path.md 5.4). The second still had blank fields.

[O] In a third copy, four scripts each cleared a blank field twice
with Set Field by Name, committing after each clear. Each script
compared the modification Timestamp after the first commit with the
one after the second. All four pairs matched at one-second resolution. Each
script reported a count increase of two and the closed record had
eight more modifications.

[I] A script assignment can make the commit refresh modification fields
even when the final text matches the stored text.

[U] Styled text, tables without modification fields, other field
definitions, typing, import, related records, explicit transactions,
hosted files and mobile clients.

### Assigning a stored Number again

[O] In [two more local copies](https://github.com/OpenMaker-Dev/openmaker/issues/1523)
in FileMaker Pro 26.1.1 on macOS, Set Field by Name cleared an already
blank Number in one file and assigned a Number its own two-digit value
in the other. The Text and Number fields each had one repetition and
zero option and validation words. Each script ran more than a second
after the previous one on the same record. Both files gave these
readings.

| Assignments before Commit Records | RecordOpenState before commit | Count increase | Modification timestamp |
| --- | ---: | ---: | --- |
| None | 0 | 0 | Unchanged |
| Number alone | 2 | 1 | Changed |
| Clear blank Text, then Number | 2 | 1 | Changed |
| Number, then clear blank Text | 2 | 1 | Changed |

The last step before commit and the commit itself reported error 0.
Each commit left RecordOpenState at 0. The Text stayed empty. The
Number's length stayed at zero and two respectively. Each closed
record had three more modifications (write-path.md 5.4).

[I] The assignment counts once per commit, including a mix of plain
Text and Number fields in either order.

[U] Set Field by reference on a Number, other numeric spellings,
multiple Number fields, two commits within a second on a Number,
and the unmeasured cases above.

## Stored Text fallback on an empty input

[O] In FileMaker Pro 26.1.1 on macOS, a startup script in a disposable
local copy deleted six records and created six new ones. A stored Text
calculation with options
`0xa0000000` had the form
`If ( IsEmpty ( Input ) ; "Default" ; List ( "Default" ; Input ) )`
(names and literal changed). Its only input was an ordinary Text field
with one repetition. In the closed copy all six new records had empty
inputs and the literal in the calculated field. A read of the starting
file before startup also found the literal on all six original records.
[Closed-file comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1374).

[I] The initial `IsEmpty` forces the result even with option `0x20` clear,
as for a [field inspection](calc-values.md#implementation-notes-client-calculations).
[U] Clearing a previously filled input, other index settings and hosted
creation were not compared in this trial.

## Auto-entered calculations reading their own field

Claris's [Self reference](https://help.claris.com/en/pro-help/content/self.html)
says that `Self` returns the associated object's content and is allowed in
field auto-enter calculations. Its [automatic entry help](https://help.claris.com/en/pro-help/content/automatic-data-entry.html)
describes self-modifying auto-entry with replacement enabled.

**Inference (#1156):** a named reference to the auto-entered field itself
reads its current value, just as `Self` does, rather than forming a stored
calculation cycle. Keep the reference for change triggers and omit
its ordering edge. The empty-input guard has a measured exception below.
An explicit change to that field can therefore evaluate its replacement
formula once, using the entered value. A stored calculation referencing
itself, or a dependency cycle involving different fields, is outside this
inference and remains refused. Other named-reference formulas are
unmeasured for ordinary fields. For a global Date, see [the named and
Self trials](#a-global-date-defaulting-to-today).

### A Number default testing its own field by name

[O] In the first eight local files, FileMaker Pro 26.1.1 on macOS started
unsorted on one blank row
([#1490](https://github.com/OpenMaker-Dev/openmaker/issues/1490)).
The Number field Units had a nonreplacing calculated value
`If ( IsEmpty ( Units ) ; 1 )`. OpenMaker's schema writer prepared
the definitions with `Self`. Seven copies substituted the named
reference in the formatted formula and polish, keeping the creation
and field triggers. The eighth kept `Self`.

The named tests used Set Field with option words `0x00000008`,
`0x80000008` and `0x80000028`. Another used Set Field by Name with
`0x80000008`. These four and the value-indexed `Self` control gave the
same 14 script readings. Every LastError was 0.

| Read immediately after | Units in order |
| --- | --- |
| Start, New Record, set unrelated text, Commit | empty, 1, 1, 1 |
| Set 25, Commit, clear, Commit | 25, 25, 1, 1 |
| New Record, set 7, Commit, set 8, change layout, Commit | 1, 7, 7, 8, 8, 8 |

The last three named trials used `0x80000008` and Set Field. With
literal 0 or 2.5 each 1 in the table became that literal. Clearing
instead of setting 7 gave 1 immediately and after Commit. In each
closed file the first record had no Units cell, the second held the
default and the third held 8.

[O] A ninth copy with `0x80000008` replaced just the first New Record
with Set Field assigning empty text to the already blank Units. Units
immediately read 1 with RecordOpenState 2, before setting unrelated
text. All 14 Units readings were as in the table and LastError stayed 0.
The two saved rows held 1 and 8.

[I] For this formula a named reference alone does not suppress the
default when the proposed value is empty, even with option `0x20` clear.
[U] Other literals, more inputs, replacement, validation, sorted windows,
typed entry, imports, duplication, related creation, explicit transactions
and hosted files.

### Self in an ordinary Text field

FileMaker Pro 26.1.1 stored the literal default at New Record for
`If ( IsEmpty ( Self ) ; "Draft" ; Self )`. Set Field kept nonempty
text unchanged and restored the default immediately on a clear. This
held in unsorted and sorted local windows, with no validation and one
repetition. The sorted comparison used "Keep records in sorted order".
The option word was `0x00000088` without indexes and `0xa0000088`
with All indexing. In Browse mode the cleared field showed Draft when
Tab moved to the next field, with the record still open. Commit kept
that value. Exact Finds and closed value and word indexes matched the
stored result, and the previous text's index key disappeared on clear.
[Indexed comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1135#issuecomment-7214357479)

[O] Three local files generated by OpenMaker for
[#1135](https://github.com/OpenMaker-Dev/openmaker/issues/1135)
gave identical script readings in FileMaker Pro 26.1.1 on macOS.
Each started unsorted with one blank record. Two used Minimal
indexing (`0x80000088`), one with Set Field and one with Set Field
by Name. The control used All and Set Field. At all 14 points in
each run, LastError was 0 and CurrentDate was `12/13/2026`.

| After | RecordOpenState | Text |
| --- | --- | --- |
| Start on record 1 | 0 | Empty |
| New Record (2) | 1 | `Draft` |
| Set another field | 1 | `Draft` |
| Commit | 0 | `Draft` |
| Assign `proof` | 2 | `proof` |
| Commit | 0 | `proof` |
| Clear | 2 | `Draft` |
| Commit | 0 | `Draft` |
| New Record (3) | 1 | `Draft` |
| Assign `007` | 1 | `007` |
| Commit | 0 | `007` |
| Assign `two words` | 2 | `two words` |
| Go to Layout | 0 | `two words` |
| Commit | 0 | `two words` |

The closed value indexes mapped empty to record 1, `Draft` to 2 and
`two words` to 3. Only All had word keys, for `Draft`, `two` and
`words`.

[O] In two more files with Minimal indexing, record 1 started
blank. In Browse, typing `proof` and pressing Tab kept the text.
In one file the record stayed open, and in the other it was
committed. Clearing the field left the editor empty until Tab.
Both fields then showed `Draft`, and both closed value indexes
mapped `Draft` to record 1.
[Browse comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1475)

[I] Sorted creation with Minimal was not measured. The same default
is expected because the [index bits](#index-bits) do not change how
the calculation runs.

[U] The order of validation and exit triggers on a clear, the editor
contents on a refused exit and the exact option word that Manage
Database writes for this formula with Minimal indexing.

The unindexed scripted suffix variant, `Self & "!"` on nonempty
input, also ran in a sorted local window. The indexed and Browse
comparisons used the identity formula.
[Unindexed comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1135#issuecomment-7204266848)

### Date Self clamped to the current date

In a local English MDY FileMaker Pro 26.1.1 file, a one-repetition Date
field with options `0x00000088` and no validation ran
`If ( Self > Get ( CurrentDate ) ; Get ( CurrentDate ) ; Self )`.
An earlier date or today's date persisted as supplied. A future date
became today at scripted Set Field or when Tab left the Browse editor,
before Commit. New Record left the field blank. Clearing it and editing
only the unrelated Note field left no stored Date cell.

The rule produced the same Date in the sorted trials. In the corrected
blanks-last trial, the newly clamped row was at position 2 immediately
after Commit and position 3 after the script ended and after reopen.
The measurement does not locate the reorder within that interval.
[Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1210#issuecomment-7232048701)

[O] A Set Field by Name control for [#1467](https://github.com/OpenMaker-Dev/openmaker/issues/1467)
used this same If in an unsorted local file. New Record and clear left
the Date empty. Yesterday stayed yesterday. Tomorrow became today before
Commit. On a new record, a date two days ahead also became today and
stayed today on disk. All 23 readings returned last error 0.

### Date Self with today as a minimum

[O] For [#1467](https://github.com/OpenMaker-Dev/openmaker/issues/1467)
OpenMaker generated local English MDY files with a single-repetition
Date, options `0x00000088`, no validation and this replacing calculation:

```
Case ( IsEmpty ( Self ) ; Get ( CurrentDate ) ;
       Self < Get ( CurrentDate ) ; Get ( CurrentDate ) ;
       Self )
```

[O] In FileMaker Pro 26.1.1 on macOS, one script used Set Field for
the record edits and another used Set Field by Name. In unsorted
windows all 23 readings per file agreed on the Date, record state,
current date and last error (0). The clock read 12/13/2026.

| Operation | Date immediately afterwards | After Commit |
|---|---|---|
| Edit only a note on a row seeded with 2/1/2024 | 2/1/2024 | 2/1/2024 |
| New Record, then edit the note | 12/13/2026 at both steps | 12/13/2026 |
| Assign yesterday, then today, committing each | 12/13/2026 each time | 12/13/2026 |
| Assign tomorrow | 12/14/2026 | 12/14/2026 |
| Assign the text `02/03/2031` | 2/3/2031 | 2/3/2031 |
| Clear the Date | 12/13/2026 | 12/13/2026 |
| New Record, assign two days ahead | 12/15/2026 | 12/15/2026 |
| New Record, assign three days ago, change layouts | 12/13/2026 | 12/13/2026 |

[O] The layout change took the open state from 1 to 0. The four
closed Date cells in each file held February 1, 2024, today, two days
ahead and today, in that order. In a third file, Browse showed
`12/11/2026`, `02/03/2031` and a blank while typing. Tab changed
them to `12/13/2026`, `2/3/2031` and `12/13/2026` respectively.
The last value was still present on disk after close.

[I] Creation and direct assignment use the later of the proposed day
and today, with today for empty input. Editing only another field
leaves an older date alone.

[U] Sorted windows, held edits across midnight, invalid input, imports,
related writes, hosted files and other date formats.

### Date Self with a same-table Date dependency

[O] In a local English MDY FileMaker Pro 26.1.1 file, the unindexed,
single-repetition Date `EventDate` had no validation and used replacing
auto-entry (`0x00000088`). Its calculation was
`Case ( IsEmpty ( Self ) ; Get ( CurrentDate ) ; Self < ReferenceDate ; ReferenceDate ; 1 ; Self )`.
`ReferenceDate` was an ordinary unindexed Date (`0x00000000`) on the
same occurrence.

- New Record stored today's date in `EventDate` while `ReferenceDate`
  was empty. A Note-only write and Commit kept the default. The record
  stayed open (state 1) through the Note and closed (0) at Commit.
- With yesterday in `ReferenceDate`, Set Field raised an earlier
  `EventDate` to yesterday, kept an equal or later date, and restored
  today on clear. In Browse, the earlier text and the clear stayed in
  the editor until Tab, which showed yesterday and today respectively.
  The calculated value was visible with the record still open and
  persisted at commit.
- Changing `ReferenceDate` to tomorrow on a committed row with an
  earlier `EventDate` raised `EventDate` to tomorrow in the same Set
  Field. Clearing `ReferenceDate` and changing only Note kept that
  `EventDate`.
- In a second fixture `ReferenceDate` itself used the replacing
  current-date clamp above (`0x00000088`). Setting it to a future date
  produced today in both fields immediately. Setting `EventDate` to an
  earlier date afterwards also gave today. Clearing `ReferenceDate`
  removed its cell and kept `EventDate` at today.

All sampled script steps returned 0. Closed-file inspection confirmed
the final Date cells and no Date value indexes. The comparison covers
unsorted local records and this one dependency. [Native comparison and closed-file evidence](https://github.com/OpenMaker-Dev/openmaker/issues/1217#issuecomment-7266203567)

[I] Tab in Browse evaluates the Case once with the typed text, and
Commit keeps the result.

[U] Typing into `ReferenceDate` in Browse
([#2313](https://github.com/OpenMaker-Dev/openmaker/issues/2313)), a
clear of `EventDate` while `ReferenceDate` is later than today
([#2314](https://github.com/OpenMaker-Dev/openmaker/issues/2314)),
sorted windows, hosted files and other locales.

### A Date dependency that leaves blanks empty

[O] Five local files generated by OpenMaker for
[#1469](https://github.com/OpenMaker-Dev/openmaker/issues/1469)
had ordinary unindexed single-repetition Dates in one occurrence, no
validation and this replacing calculation (`0x00000088`) on EventDate:

```
Case ( IsEmpty ( Self ) ; "" ;
       Self < ReferenceDate ; ReferenceDate ;
       Self )
```

In the first file ReferenceDate was ordinary. In the other four it
used the [preceding Case](#date-self-with-a-same-table-date-dependency)
with an ordinary AnchorDate as its reference. The clock read 12/13/2026.
FileMaker Pro 26.1.1 ran the scripts in unsorted windows on macOS.
The script recorded all three dates, record state and last error at
each step. All 154 readings gave last error 0. In the four files with
two calculations each sequence ran once with Set Field and once with
Set Field by Name. Both pairs agreed at every reading and on disk.

[O] In the first three runs (32 readings each) EventDate was blank at
New Record. Assigning January 2, 2031 to ReferenceDate left it blank.
Assigning January 1, 2 and 5 in turn to EventDate gave January 2, 2
and 5 immediately and after each commit. Clearing EventDate removed
its value. Setting ReferenceDate to January 3 left EventDate empty.
With January 4 in EventDate, moving ReferenceDate to January 7
raised EventDate to January 7. Clearing ReferenceDate left that
EventDate in place. Only the calculated ReferenceDate became today.
On the last row the cleared EventDate had no cell in any closed file.

[O] In two more runs with both calculations (29 readings each), lowering
an input before committing left intermediate results in place. All dates
in this table except today are in 2031. Each row shows successive
assignments before one commit.

| Assignments in order | AnchorDate | ReferenceDate | EventDate |
|---|---|---|---|
| New Record, anchor Feb 10, clear reference | Feb 10 | today | empty |
| Reference Feb 12, event Feb 1, reference Feb 11 | Feb 10 | Feb 11 | Feb 12 |
| Anchor Feb 18, then Feb 8 | Feb 8 | Feb 18 | Feb 18 |
| Clear reference, edit a note | Feb 8 | today | Feb 18 |
| Clear event, anchor Feb 22 | Feb 22 | Feb 22 | empty |
| Clear anchor, event Feb 24, go to another layout | empty | Feb 22 | Feb 24 |
| New Record, anchor Mar 2, reference and event Mar 1, anchor Mar 8 then Mar 1 | Mar 1 | Mar 8 | Mar 8 |

The last two rows also matched the closed record cells. On the first
row, clearing the reference returned today even with a later anchor.

[I] Each assignment uses the previous result of a dependent Date
as its proposed value. A blank takes the first Case branch alone.
A nonempty Date rises to its reference when earlier and stays raised
if the reference subsequently decreases.

[U] Longer chains, import, sorted windows, changes across midnight,
other locales, invalid dates, remote files and related edits.

### Ordered Date limits

[O] In five more synthetic local English MDY files for
[#1471](https://github.com/OpenMaker-Dev/openmaker/issues/1471),
OpenMaker generated ordinary single-repetition Dates with no validation
on one occurrence. FileMaker Pro 26.1.1 on macOS ran a script in each
unsorted window. Each recorded five dates, record state and last error
56 times, including after each assignment, after commits and after
changing layouts. All 280 readings returned error 0.

Two files compared these options on EndDate, with a plain StartDate:

```
If ( Self < StartDate ; StartDate ; Self )
```

[O] Replacing auto-entry with the empty-input check on (`0x88`) and
off (`0xa8`) agreed at all 56 readings. Both Dates started empty.
Setting StartDate to January 2, 2031 also filled EndDate with January 2.
Assigning January 1, 2 and 5 in turn to EndDate gave January 2, 2
and 5. Clearing it gave January 2. Clearing StartDate left a nonempty
EndDate in place. With both cleared, EndDate stayed empty. In the last
new record, setting StartDate to January 9 and clearing EndDate left
January 9 in both cells on disk.

[O] A third file had plain StartDate and EndDate. BetweenDay used
this replacing calculation (`0x88`):

```
Case ( IsEmpty ( Self ) ; "" ;
       Self < StartDate ; StartDate ;
       Self > EndDate ; EndDate ; Self )
```

[O] These are days of January 2031. Each row shows the result before
Commit. The subsequent commits kept the last values of each sequence.

| Assignment | StartDate | EndDate | BetweenDay |
|---|---|---|---|
| BetweenDay 3, 8 and 14 in turn | 4 | 12 | 4, 8 and 12 |
| Lower EndDate, then restore it | 4 | 7 then 12 | 7 then 7 |
| Raise StartDate above EndDate | 20 | 12 | 20 |
| Lower StartDate before Commit | 6 | 12 | 12 |
| Clear EndDate | 6 | empty | empty |
| Clear StartDate and assign BetweenDay 8 | empty | empty | empty |

[O] The last two files combined the rules. An upper limit of today
on BaseDate fed the same-table minimum with today on blank, which fed
the blank-preserving minimum on StartDate. EndDate used the If with
`0xa8`. BetweenDay used the Case above. One script used Set Field
and the other Set Field by Name. All 56 readings and the closed cells
agreed. Raising StartDate to 20 raised EndDate and BetweenDay to 20.
Lowering StartDate to 6 before Commit left both at 20. Clearing
EndDate then gave 6 in both. Clearing StartDate and then EndDate
left both and BetweenDay empty.

[I] The If treats an empty input as earlier than a nonempty Date.
The two-sided Case checks the lower limit first, then the upper limit.
An empty upper limit is earlier than any nonempty Date. Each assignment
propagates in dependency order before the next assignment. The results
fit propagating a recalculated limit only when its value changes.

[U] Other combinations of these rules, repeated fields, invalid input,
typing into linked fields, sorting, import, hosted writes, clock
changes during an edit and propagation through an unchanged result
when an existing row already violates a limit.

### Self in an ordinary Number field

FileMaker Pro 26.1.1 [measured the `Self` token](https://github.com/OpenMaker-Dev/openmaker/issues/1059)
in a local Number field. A formula with an empty branch returning 0 stores
0 at New Record and after an explicit clear. With replacement enabled,
`Self + 1` in the nonempty branch stores 26 after Set Field of 25. With
replacement disabled the same assignment stores 25. An unrelated edit
keeps the value. The result is visible immediately and survives commit.
Inferred: `Self` reads the proposed field value. This comparison covers
local Number fields.

In a [sorted local desktop trial](https://github.com/OpenMaker-Dev/openmaker/issues/1059#issuecomment-7203492423)
with "Keep records in sorted order" on, New Record inserted at position 2
after the selected first record in the two-row found set. The field read
0 at creation, 26 immediately after Set Field to 25 with replacing
`Self + 1`, and 26 after Commit and reopen. The found set remained
sorted. The replacing identity and nonreplacing identity both kept 25
after the write, as did the replacing identity in a new window that
inherited the sorted found set. Every script step returned 0.

The [unsorted option trial](https://github.com/OpenMaker-Dev/openmaker/issues/1059#issuecomment-7203492423)
toggled "Do not evaluate if all referenced fields are empty" for the
replacing Number formula `If ( IsEmpty ( Self ) ; 0 ; Self )`. The two
closed baselines and written copies stored option words `0x88` (on)
and `0xa8` (off). Both cases showed 0 at New Record, 25 after an explicit
assignment, and 0 immediately on clear, with the last value stored.
Writing an unrelated field left Amount alone. Every step returned 0.
The off option was unmeasured in a sorted window.

In a local scripted related create with a global Text match and an indexed
replacing UUID key on the child, FileMaker Pro 26.1.1 kept the copied key.
The child Number field with value-indexed, nonreplacing
`If ( IsEmpty ( Self ) ; 0 ; Self )` (`0x80000008`) showed 0 immediately
after Set Field on another child field. Setting the Number field to 25
before Commit showed and stored 25. An unindexed, replacing
`If ( IsEmpty ( Self ) ; 0 ; Self + 1 )` (`0x00000088`) showed and stored
26 after the assignment, with or without an intermediate Commit. The
tested steps all returned 0 without alerts.
[Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1059#issuecomment-7204905093)

### GetField in a local custom auto-enter helper

FileMaker Pro 26.1.1 evaluated a Text field with the formula
`Trigger & ":" & ReadNamed ( FieldName )`, where the one-parameter
helper was exactly `GetField ( name )`. The closed replacing and
keep-existing definitions held `0x000000a8` and `0x00000028`.
Ordinary New Record produced `:` in both cases. In the replacing
case, changing a directly named field recalculated the result at once.
Changing a field reached only by GetField did not recalculate it. The
next direct change read that field's new value. The keep-existing case
retained its creation value through both pre-Commit and later edits.
The results persisted across reopen. Both scripts returned 0 at every
step. Other helper bodies and dynamic target types were not part of
this run.
[Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/39#issuecomment-7205073084)

In a second local run, a same-value Set Field on Trigger changed
`one:A1` to `one:A2` immediately. Starting with Alpha at `A2`, setting
Trigger to `three` then Alpha to `A3` kept `three:A2`. Reversing those
steps gave `three:A3`. Both results survived Commit and reopen. On a new
record, setting FieldName, Trigger, then Alpha kept `one:`, the value
produced by the Trigger step. A change only to the field reached through
GetField left the result alone before and after Commit. This measured
scripted Set Field. Interactive edits were outside the run.
[Set Field ordering](https://github.com/OpenMaker-Dev/openmaker/issues/39#issuecomment-7209664301)

### A modification timestamp and a recursive GetField helper

In a separate local FileMaker Pro 26.1.1 test, a replacing Text calculation
(`0x88`) read its previous value and a Modification Timestamp (`0x01`).
It appended a snapshot from a recursive helper reading two ordinary Text
fields by name. A control read just one of them without recursion.
Both appended at New Record with empty inputs. Set Field left the
timestamp and history alone while the record was open. Commit after an
assignment appended again with the final values, even on the first
commit, an assignment of the same value or a change to an unrelated
field. Opening an existing record and committing without an edit left
both cells unchanged. The saved results survived reopening.
[Recursive and single-read comparison](https://github.com/OpenMaker-Dev/openmaker/issues/39#issuecomment-7209355245)
and [commit timing](https://github.com/OpenMaker-Dev/openmaker/issues/39#issuecomment-7209580266).

The observations are consistent with a modification trigger. Comparing
the displayed timestamps alone cannot identify it as two appends can
occur in the same second. Neither run established which script variables
a helper sees, or the ordering of reads of other calculated auto-entries.

### A styled previous value

[O] On two separate disposable copies in FileMaker Pro 26.1.1 on macOS,
a replacing Text rule (`0x88`) passed its previous result, a modification
timestamp and a list of four Number field names to a recursive helper.
Before each trial the stored cell held 145 characters in three history entries.
Child `00` held a 12-byte header, `01` held the text and `ff/01` held a
single character run. Each trial set one cell by AppleScript and compared
the text and timestamp before and after, then decoded the closed file.

| Assignment | Timestamp | Stored text after close |
| --- | --- | --- |
| An ID field outside the list set to its current value | Changed | All 145 characters unchanged |
| A different Number in the list | Changed | One new entry followed by all 145 original characters |

Both results still had one character run. Its font and size slots changed
in both trials, including the one that kept the same text. The run's mask
`0x3fb4` enabled neither slot
([character masks](layout-model.md#81-stored-character-style-masks)).
See [#1427](https://github.com/OpenMaker-Dev/openmaker/issues/1427).

[O] On a fresh copy, four scripts ran in order on one record. Each
assigned new values to two of the listed Number fields with Set Field
by Name, then committed the record.
The helper reads a script-local `$` variable. A value of 1 suppresses
logging in this formula and a value of 0 tags the new entries. Each script
set the variable as shown. AppleScript read both fields and the history
after each script. Both fields kept the new values in all four trials.

| Variable at both assignments | Variable at Commit | History after Commit |
| --- | --- | --- |
| 1 | 0 | Two tagged entries, then the original three |
| 0 | 1 | Same five entries |
| Unset | 1 | Same five entries |
| Unset | Unset | Two untagged entries, then the previous five |

The two newest entries used the first script's values as their old
values. The edits in the second and third scripts were absent from the
history. The helper applied TextColor and TextStyleAdd to new text.
[Trial and control](https://github.com/OpenMaker-Dev/openmaker/issues/1427#issuecomment-7668394349).

[O] The original and final closed cells had 12-byte headers. The words
were the masked SCSU length, the UTF-16 length and 5 (145, 145, 5 and
337, 337, 5). The character stream at raw `ff/01` used the run table
in layout-model.md section 8.1. Both streams ended with style index 0
at the text length, a 13-byte style with no mask bits set. The original
had one visible run. The final record had seven entries, seven visible
runs and no paragraph runs. Two untagged entries shared a black run
(mask `0x3fb4`). The gray italic text used face `0x0200`, RGB 179 in
each channel, and masks `0x0024` and `0x3fb4` within the same entry.
The run at offset 192 covered the original 145 UTF-16 units.

[O] FileMaker Pro reopened a separate copy saved by the OpenMaker
desktop client after the same four scripts. AppleScript read both final
numbers, the seven entries in the same order and the two tags. The
comparison omitted account and time information. The closed cell kept
the three runs written by OpenMaker. Their colors and italic settings
matched the seven native runs on the corresponding lines.

[O] In a separate sample, six cells of a stored Text calculation had
one color over the whole value. Each `ff/01` stream was 37 bytes long.
One run at UTF-16 offset zero selected style 0, with no terminal run.
The only style had use count 1, length 13, mask `0x0004`, RGBA
`00 00 00 ff` and no extension. The font and size slots varied (4
and 12, or 8 and 14) with their mask bits clear.

[O] Another stored Text calculation in those six records had three
visible runs and no terminal run. Each style had length 13, use count
1 and no extension. The first used mask `0x3fb2`, faces zero and size
24, the second mask zero and the third mask `0x0002` and size 16.
The middle run covered one UTF-16 unit. The first covered one or two.

[I] From the [character masks](layout-model.md#81-stored-character-style-masks),
`0x3fb2` sets the point size and explicitly resets the faces to Plain,
whereas `0x0002` leaves the faces inherited.

[I] The same color mask and opaque alpha apply to a `TextColor` run
within mixed text. A reader can ignore the masked-out slots when
comparing colors. The exact stream FileMaker Pro writes for a new
auto-entry combining a color with existing runs is unmeasured.

[O] On a separate copy AppleScript assigned 23 successive integers to
one listed Number field. Each result ended with the entire previous
history. The length grew from 145 to 992 characters at edit 16, 1045 at
edit 17 and 1363 at edit 23. In the closed file, child `00` held the
three big-endian words (1363, 1363, 5). Children `01` and `02` held
1000 and 363 bytes of masked SCSU. The character stream at `ff/01`
was 66 bytes with one visible run. All 26 entries decoded. A separate
43-edit trial gave 46 entries, header (2423, 2423, 5), pieces of 1000,
1000 and 423 bytes, and again one visible run.

[O] With the same assignments on another copy, OpenMaker wrote
(1360, 1360, 5) and pieces of 1000 and 360 bytes. FileMaker Pro
opened that copy and accepted a further change to the Number field.
AppleScript read one new entry followed by all 26 previous entries
unchanged. After close the header was (1413, 1413, 5) with pieces of
1000 and 413 bytes and a 66-byte character stream. This checks the
stored format and retained text. It does not compare generated dates,
times or accounts between the two writers.

[O] A script cleared the history with the suppression variable set to
1. After FileMaker Pro closed the copy, the record had no history cell.
An OpenMaker local edit of a listed Number inserted three entries in
one visible run with a 66-byte character stream and header (146, 146, 5).
FileMaker Pro opened a copy of that result. After one more Number edit
AppleScript read a fourth entry followed by the original three unchanged.
The closed cell had header (199, 199, 5), again with one visible run.

[O] On another fresh copy, the same four scripts ran Sort Records
with a stored order and no dialog just before Commit Records. After
sorting, each script saved `Get ( LastError )` and
`Get ( RecordOpenState )` in a global, then changed the local variable
again (1 became 0, 0 or unset became 1). AppleScript read 0 for both
selectors in all four trials. The history counts were 5, 5, 5 and 7,
with two tagged entries throughout, as in the table.

[I] Sort Records committed the edits with the variable as it stood at
the sort. This replacing calculation reads its prior text even with formatting
and sees the script's local variable at Commit. The tags and suppression
come from the formula. [U] How FileMaker combines character runs, other
trigger times, more than three text pieces, a split inside a multibyte
character, and which scope supplies the variable on a paused script's
interactive save or if a different script commits the edit.

#### Direct assignment to the history

[O] In two more local copies in FileMaker Pro 26.1.1 on macOS,
Set Field assigned a styled snapshot directly to the replacing Text
field ([#1492](https://github.com/OpenMaker-Dev/openmaker/issues/1492)).
The helper above logs changes with its script variable at 0 and
suppresses them at 1. Each copy started with three entries.

In the first copy a script changed a tracked Number from empty to
`-1`. The history still had its three entries. With the variable at 0,
Set Field calculated and assigned a fresh snapshot. A read immediately
after that step found five entries, including one for the changed Number.
The script set the variable to 1 and committed. The text stayed identical.
After a second edit brought the Number to 0, a third script assigned
the snapshot without editing the Number first. The record went from
closed to open (state 0 to 2) at Set Field. The text changed but kept
five entries, then stayed identical at Commit (state 0). A fourth script
changed the Number without assigning the snapshot. With logging suppressed
at Commit, the history stayed unchanged.

In the second copy each of four scripts changed the same Number and
calculated a snapshot into a separate variable with logging on. Each
snapshot had four entries and omitted that Number. The script then set
the logging variable as below, assigned the snapshot with Set Field,
read the history, set the variable again and ran Commit Records.
The last three columns count entries.

| Number | Variable at Set Field | At Commit | Before Set Field | After Set Field | After Commit |
| --- | --- | --- | --- | --- | --- |
| -1 | 0 | 1 | 3 | 5 | 5 |
| 0 | 1 | 1 | 5 | 4 | 4 |
| -1 | 0 | 0 | 4 | 5 | 5 |
| 0 | 1 | 0 | 5 | 4 | 5 |

The four supplied entries were an exact suffix of every assigned and
committed result. The extra entry, when present, came first and recorded
the new Number. Each Set Field left the record open (state 2). Each
commit closed it (state 0). Both steps returned 0 throughout. Both
closed copies ended with five entries in one italic run (mask `0x0024`).

[O] FileMaker Pro reopened a copy saved by OpenMaker and read all five
entries with their account and timestamp text intact. Another scripted
edit changed the Number and left five entries in one italic run after
close.

[I] The replacing calculation sees the assigned text and the script
variable at Set Field. The modification timestamp can trigger it again
at Commit using the latest history and the variable then in scope.
The helper itself decides whether to log a change. [U] Other ways of
assigning the history, a snapshot with several styles, which timestamp
the helper gets at assignment, a variable changed within Set Field's
own calculation, a one-step button with or without a paused script,
a later edit to a tracked input and a different script committing the
change.

### Number history on a new record

[O] In two local copies in FileMaker Pro 26.1.1 on macOS the
same four-Number helper ran on a table with one existing record
([#1473](https://github.com/OpenMaker-Dev/openmaker/issues/1473)).
Each copy ran four scripts in order. Each script recorded the error,
record state, record ID, four inputs and history at New Record, before
finishing the record and after Commit or Revert. The edits assigned
41.5 and 26.5 to two ordinary Numbers by name. The other two Numbers
had replacing calculations and stayed blank. All 24 reads gave error
zero. All new records started with four blank inputs and no history.
After Set Field by Name the two values were visible and the history
was still empty.

| Copy | Action | Variable at New Record | At finish | History on disk |
| --- | --- | --- | --- | --- |
| 1 | Commit blank | Unset | Unset | Absent |
| 1 | Edit and commit | 1 | 0 | Two tagged entries |
| 1 | Edit and commit | 0 | 1 | Absent |
| 1 | Edit and revert | Unset | Unset | No record |
| 2 | Commit blank | 0 | 0 | Absent |
| 2 | Edit and commit | Unset | Unset | Two untagged entries |
| 2 | Edit and commit | 0 | 0 | Two tagged entries |
| 2 | Edit and revert | Unset | Unset | No record |

The record state went from 1 to 0. Each Revert returned to the third
saved new record. Both files closed with four records. The existing
history cell was byte-for-byte unchanged. Each new history matched
the text read after Commit and had one character run.

[O] In a third local copy, with no script running, choosing Records >
New Record twice showed empty history both times. The file closed
with three records. Neither new record had a history cell and the
original 145-character history cell was byte-for-byte unchanged.

[I] This helper adds no entry for blank Numbers. A helper that logs
blanks could produce history at creation instead. At the
first commit after editing, the helper sees the committing script's
variable. The absence of history alone cannot tell whether the helper
ran at New Record.

[U] Nonempty Number defaults, other file locales, which time the
modification timestamp records, a script committing another script's
creation, typed edits, buttons, toolbar and shortcut creation, menu
creation with level-zero variables set, scripts in another file,
sorted creation and duplication.

## Fixed field definition

The definition is at `<base-table>/3/5/<field>/2`. The decoder accepts exactly
26 bytes and preserves all of them. `DBField::FieldDefinition::Read`
(`0x17e7eb4`) reads the structure and byte-swaps the five words at offsets
4, 8, 12, 16 and 20 and the final halfword at 24. `Write` (`0x17e7f54`) reverses
that transformation. Bytes 0..3 are not swapped.

| Offset | Size | Meaning |
| --- | ---: | --- |
| 0 | 1 | Field kind: normal 1, calculation 2, summary 3 |
| 1 | 1 | Data type, using the existing `DataType` identifiers |
| 2 | 1 | Opaque |
| 3 | 1 | Selected `EntryVariable`; it is active only with option bit 0 |
| 4 | 4 | Big-endian index-language identifier; retained raw |
| 8 | 4 | Big-endian option word |
| 12 | 4 | Big-endian validation word |
| 16, 20 | 4 each | Opaque |
| 24 | 2 | Big-endian maximum repetitions |

`SetOptions` (`0x17ead9c`), `SetValidationOptions` (`0x17eb1a4`),
`SetEntryVariable` (`0x17eb1d4`), and `GetIndexLanguage` (`0x17eacac`)
independently confirm their offsets.

For normal fields, the supported option masks are:

| Mask | Meaning | Static evidence |
| --- | --- | --- |
| `0x1` | Auto-enter selected variable | `AutoEnterData`, `0x17552c4` |
| `0x2` | Auto-enter serial | Same; `DoAutoEnterSerial`, `0x175598c` |
| `0x4` | Auto-enter constant | Same; FMEngine XML attribute `constant` |
| `0x8` | Auto-enter calculation | Same; XML attribute `calculation` at `0x2eb04` |
| `0x80` | Calculation replaces an existing value | Existing-value guard at `0x17555d0`; XML `overwriteExistingValue` at `0x2ec18` |
| `0x100` | Prohibit editing auto-entered value | XML `allowEditing` is the inverse at `0x2ecec` |
| `0x10` | Auto-enter the value from the last visited record | FileMaker Pro 26's own save (schema-path.md 5.9, E30) |
| `0x200` | Auto-enter serial generated on commit, set instead of `0x2` | FileMaker Pro 26's own save (schema-path.md 5.9, E41) |

The validation word masks `0x4`, `0x8`, `0x10` correspond to XML children
`StrictValidation`, `NotEmpty`, `Unique`, respectively, in
`XMLField::GetValidationNode` (`0x2f2dc`, `0x2f0fc`, `0x2f150`). Other bits
remain raw. In particular, timestamp validation `0x2000` is not interpreted.
These flags describe requirements; recognizing them does not perform them.

When the Data checkbox is on and its Text box is blank, FileMaker Pro
26.1.1 saves the constant bit with no member `0d`. In a local,
single-repetition field with validation off, New Record leaves its cell
absent and keeps later explicit text. This holds with indexing None
(`0x00000004`) and All (`0xa0000004`). With All, a closed copy made before
any Find held the blank row under the value index's empty key. An
explicit value appeared in both indexes, and an exact Find for it
returned that row without changing the file.
[Unindexed comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1132#issuecomment-7204266062),
[Indexed comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1132#issuecomment-7209355458)

## Index bits

schema-path.md 5.5 names the option word's index bits: `0x80000000` value
index, `0x20000000` word index, `0x10000000` and `0x08000000` their relaxed
forms, `0x40000000` prevent index. The files agree [O]: `0x80000000` is set
exactly when the field has a value index (`<table>/1/<field>` holds its counts
leaf `0x10`), `0x20000000` exactly when it has a word index (leaf `0x11`);
query-program.md 7.1 describes both indexes. Checked on all 4,750 fields of
test project and the 132 `.fmp12` files shipped with FileMaker Pro and
FileMaker Server (templates and samples), with no exception. No shipped file
sets any other bit of the top byte. FileMaker Server sets the bits when it
builds an index on demand (query-program.md 7.1); they do not change entry or
calculation behavior. `0x40000000` ("Automatically create indexes as needed"
off, schema-path.md E38) is set in a solution FileMaker Server hosts, whose
data entry is in production use, on four fields of one table: two
auto-entered calculations (`0xc0000008`) and the modification date and time
(`0x40000001`) [O, #994]. That it changes nothing but indexing is [I] from
its name and E38; OpenMaker's record planner reads it as an index bit, and
reads whether a field has a value index from `0x80000000` alone. Bytes 4..7 hold the index language (query-program.md
7.2): 21 (English) in test project and the English templates; each localized
template uses its own (20, 24, 25, 30, 31, 34, 39, 41, 45 or 76).

For a nonglobal calculation field, option `0x20000` disables stored calculation
results: `XMLField::GetStorageNode` tests kind 2, excludes global fields, and
exports `storeCalculationResults` as the inverse of this bit at `0x2f898`.
Contacts::Initial has kind 2 and option word 0, so its result is stored.

`0x80` (`kOverwriteExisting`, the auto-entry "replace existing value" bit)
is set on an unstored Date calculation (`0x00060080`) in a solution FileMaker
Server hosts, in production use [O, PM relay, sanitized]. The earlier
survey found no other instances among the 110 calculation fields in the
66 `.fmp12` files shipped with FileMaker Pro 26 for macOS or the 402
calculation fields in the maintainer's other test files [O]. The unstored
field has no auto-entry for the bit to qualify. That the bit survived
an earlier definition of this field is [I]. Its dialog behavior is
unmeasured.

FileMaker Pro 26.1.1 converted a replacing Number auto-enter calculation
`Year ( Issued )` (`0x00000088`) to a stored indexed Number calculation.
The converted field kept the replacement bit (`0x80000080`), while the
fresh stored calculation had `0x80000000`. Both had one repetition and
no validation flags. Both accepted New Record, an unrelated Text
assignment, and Date assignments with the calculated years 2024 and
2025 visible before commit and retained on reopen. [Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1133#issuecomment-7204266349)

The same conversion with a Text result and `MonthName ( Issued )`
retained `0x80`. The converted option word was `0x80000080` with
automatic indexes on and `0xc0000080` with them off. The fresh control
with automatic indexes off used `0xc0000000`. All three had one
repetition, zero validation flags, a value index and no word index.
Assigning the date immediately produced December and then January, and
each result survived commit and reopen. The closed copies confirm that
`0x40000000` can coexist with an existing value index. [Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1133#issuecomment-7204722695)

## Built-in variables and Get() expressions

| Byte 3 | Variable | Byte 3 | Variable |
| ---: | --- | ---: | --- |
| 0 | Creation date | 5 | Modification date |
| 1 | Creation time | 6 | Modification time |
| 2 | Creation timestamp | 7 | Modification timestamp |
| 3 | Creation user name | 8 | Modification user name |
| 4 | Creation account name | 9 | Modification account name |

`DBDependencyList::DoAutoEnterVariable` (`0x1755b18`) selects these pairs and
requests `kDBCurrentDateOp`, `kDBCurrentTimeOp`, `kDBLocalTimeStampOp`,
`kDBUserNameOp`, or `kDBAccountNameOp` from the expression environment. Account
name and user name are distinct variables. The table describes the selected
variable; it does not establish when creation and modification defaults are
scheduled, including initialization of modification fields on creation.

FileMaker Pro 26.1.1 allows Creation Time on a Text field and retains the
option when a Time field is converted to Text. Both Text fields use the
creation selector `01` and option word `0x00000001`. With a local English
12-hour file and system locale, New Record stored the same time-of-day
string as a Time field's stored text, including seconds and the AM/PM
suffix. An unrelated edit, a later commit, reopen and the Time field's
24-hour layout display kept that Text value. A 24-hour file or system
locale remains unmeasured.
[Native results](https://github.com/OpenMaker-Dev/openmaker/issues/1035#issuecomment-7185794163).

On FileMaker Pro 26.1.1, a local Text field with the calculated
auto-enter `$$Marker` read the current file's variable at New Record.
The two Text assignments produced two corresponding stored values. An
unset variable produced empty and left out the stored cell. Set Field on
an unrelated field, Commit and reopening kept those results. The check
did not change the variable between New Record and Commit.
[Native results](https://github.com/OpenMaker-Dev/openmaker/issues/1037#issuecomment-7185794811).
Compound formulas, local script variables and hosted variable reads were
not part of this comparison.

In this file, a field calculation subtree is `<base-table>/3/5/<field>/5`.
Child 4 contains its context, child 5 the formatted stream and child 6 the
unformatted stream. `DBGetFunction::WriteAsPolish` (`0x16c6930`) writes
opcode `9b` followed by a one-byte selector. `DBCalcSolver::SolveGetFunction`
(`0x17032c8`) reads that byte, adds 1000 and requests the corresponding value
from the expression environment. `DBCalcScan::LoadGetFunctionRow`
(`0x1a54934`) maps the same selector to DBResource131; the names are in
[`catalogs/get-selectors.csv`](catalogs/get-selectors.csv).

| Unformatted bytes | Expression |
| --- | --- |
| `9b 02` | `Get(CurrentDate)` |
| `9b 1d` | `Get(CurrentTime)` |
| `9b 1f` | `Get(UserName)` |
| `9b 20` | `Get(AccountName)` |
| `9b 3e` | `Get(ScriptParameter)` |
| `9b 3f` | `Get(CurrentTimestamp)` |
| `9b 65` | `Get(UUID)` |

`SimpleGetSelector` recognizes only an entire two-byte expression. A longer
calculation beginning with those bytes is not classified as a simple Get().
Unknown selectors stay explicit. The parser does not generate UUIDs, convert
timestamps, execute formulas, or interpret the formatted source stream.

### Script locals at New Record

[O, FileMaker Pro 26.1.1 on macOS, [#1455](https://github.com/OpenMaker-Dev/openmaker/issues/1455)]
A test program built three local files with single-repetition Text and
Date fields, replacing calculated auto-entry (`0x88`) and no validation.
In two copies it replaced the formatted and compiled constants with
`$mark` and `$day`, keeping both the calculation bit (`0x08`) and the
replacement bit (`0x80`). The control kept the constants. Scripts
recorded both values, record open state and last error
after each step. All 54 readings returned error zero.

In the first file the script created four records in order. Each pair
below was visible at New Record, before any Set Field by Name. An
unrelated edit and Commit did not replace the captured values.

| Text and Date at creation | Later steps | Closed record |
|---|---|---|
| Both variables unset | Edit unrelated text | Neither cell present |
| initial, 2/28/2024 | Change the variables to later and 12/31/2025, edit unrelated text, commit, edit again and commit | initial, 2/28/2024 |
| later, 12/31/2025 | Assign explicit and 1/2/2026 to the fields | explicit, 1/2/2026 |
| later, 12/31/2025 | Clear both variables before Commit | later, 12/31/2025 |

The control gave the same two constants on every creation. The explicit
field assignments still won. Each script took 20 readings.

The third file gave 14 readings. A parent created a record with
`parent` and 3/3/2003. A child with different values committed it and the
parent's pair remained. Another child created a record with `child-create`
and 2/2/2002. The parent committed it and that pair remained. A child with
neither variable set created a record with neither cell. The parent's
next creation again held its own pair. The closed file matched all four.

Two more files used the same definitions. Starting on record 1, each
script repeated these steps three times. Set Field by Name assigned a
date as text to the current record, then the script committed it. Set
Variable read that Date field into `$day`. New Record created the next
record and the script committed it. The first file used
`02/28/2024`, `12/31/2025` and `01/02/26`. The control used
`2/28/2024`, `12/31/2025` and `1/2/2026`. Both scripts returned the
control spellings immediately after assignment, at New Record and
after Commit. The two traces matched at all 18 readings, with error zero.
On disk, records 1 to 3 held the three assigned dates in control spelling.
Record 4 kept the last date copied through `$day`, `1/2/2026`.

[O, [#1480](https://github.com/OpenMaker-Dev/openmaker/issues/1480)]
Two more local files started with one blank record. In each, Records >
New Record created record 2. A script set `$day` and `$mark` to
`2/28/2024` and `at-pause`, paused, then changed them to `12/31/2025`
and `after-pause` on Continue. It set a separate memo, committed, created
record 3, set its memo and committed. After the script ended, the same
menu command created record 4. On disk the two variable defaults were
absent on records 2 and 4. Record 2 kept its memo and record 3 held both
post-pause values and its memo. In the control all three new records
had the constant defaults `1/1/2000` and `literal`.

[I] A direct script-local reference in these rules reads the creating
script's scope once. A script that commits later supplies neither value.
With no script running and no variables set at script level 0, the
menu command acts as if both locals are unset. The trials set variables
only inside a script. Outside a script, variables can persist between
evaluations (calc-values.md 8.3).
Since Pro normalized each source before the read, we infer that a Date
default takes the day in the file's format even for other stored spellings.

[U] Stored date text that differs from the file's format, other types
and conversions, repeated variables, indexed definitions,
sorted windows, script transactions, buttons, duplicate, import, related
creation, toolbar and shortcut creation, menu creation with variables
set at level 0, creation during a pause and hosted files.

## Actual Contacts requirements

Contacts is base table `0x8002`. All fields below have one repetition.

| ID | Field | Options | Validation | Generated value |
| ---: | --- | --- | --- | --- |
| 8 | Initial | `0` | `0` | Stored calculation of names; not auto-entry |
| 9 | PrimaryKey | `0x80000188` | `0x1c` | Auto-entry calculation `Get(UUID)` |
| 10 | CreatedBy | `0x101` | `0xc` | Variable 4, creation account name |
| 11 | ModifiedBy | `0x101` | `0xc` | Variable 9, modification account name |
| 12 | CreationTimestamp | `0x101` | `0x200c` | Variable 2, creation timestamp |
| 13 | ModificationTimestamp | `0x101` | `0x200c` | Variable 7, modification timestamp |

All five fields 9..13 prohibit manual editing and require nonempty values with
strict validation. PrimaryKey also requires uniqueness. Its complete
unformatted calculation is exactly `9b 65`; context child 4 is `03 d0 00 02`.
The formatted stream is 20 bytes and must not be confused with that two-byte
code. The high option bit in PrimaryKey is preserved, not treated as an
auto-entry flag. Fields 1..7 have none of the four supported auto-entry modes.

## Filenames from a repeating Container

FileMaker Pro 26.1.1 on a disposable local file saved a 24-repetition Text
field with option word `0x88` and `GetContainerAttribute ( Attachment ;
"Filename" )`, where Attachment was a 24-repetition Container of the
same occurrence. "Do not evaluate if all referenced fields are empty"
was on. Creating and committing a record with Attachment empty left no
stored Text cells. Inserting or replacing a container affected only the
matching Text repetition. Clearing the second container removed the
second Text cell and kept the first. A separate Text edit left both
repetitions as they were. Each write returned 0 with no alert, and
closed copies confirmed the stored cells.
[Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/39)

FileMaker Pro 26.1.1 also accepted 4 and 25 repetitions on both fields
in local files. The embedded Container had option word zero and the
Text field had `0x88`, both with no validation flags. Empty creation and
an unrelated Label edit left all filename cells absent. Inserting,
replacing or clearing the last attachment affected only its matching
filename cell. Earlier filenames remained stored after reopen. Every
step returned 0. [Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1134#issuecomment-7204266608)

Entering a value directly in the result field, preparing a new record
with a nonempty source, other formulas and hosted writes are unmeasured.

## Lookups

Option `0x400` auto-enters a looked-up value. Its definition is the
field member's `08` (schema-path.md 5.5): the occurrence the lookup
starts from, the occurrence it looks up from and the field it copies,
and "don't copy contents if empty".

**A replacement bit without a calculation
([#1423](https://github.com/OpenMaker-Dev/openmaker/issues/1423)).**
[O] FileMaker Pro 26.1.1 on macOS, two disposable local copies. The same
two lookups used one unsorted equality between stored Text keys. The
local key was an ordinary field with one repetition, no validation and
no calculation member (`05`). The original file already held
`0x80000080`. Both copies were rebuilt from the same prepared file.
One kept that word and the other had just bit `0x80` cleared in the
field definition before opening in Pro. One lookup copied a stored
Number into a Number field and the other copied a stored Text
calculation result into a Text field. Both definitions began
with `00 00` (no fallback, skip empty source values). Each related key
was unique and the two records had distinct values for both fields.

Three scripts edited the same existing record in order. Each set the
key, recorded the results in a variable, committed, then recorded them
again. Both copies gave these results before and after Commit. Set Field
and Commit each returned 0 in all six runs.

| Key set by the script | Number | Text calculation result |
| --- | ---: | --- |
| First match | 316 | First record's text |
| Second match | 752 | Second record's text |
| No match | 752 | Second record's text |

The closed files kept their respective option words, the unmatched key
and both values from the second match. The related keys and copied
source cells were unchanged.

[I] With no calculation to replace a value, bit `0x80` leaves the key
usable as ordinary Text. [U] A retained inactive formula, other index
settings, sorted or compound matches, other source and destination
types, fallback and copy-empty settings, creation, relookup and
hosted writes with this bit.

**Calculated match fields (#1194).** Claris's primary
[relationship help](https://help.claris.com/en/pro-help/content/relationships.html)
allows calculation results as match fields and requires the related-side
match field to be indexable. Its
[Relookup Field Contents help](https://help.claris.com/en/pro-help/content/relookup-field-contents.html)
says that, when the matching value is calculated, a relookup targets an
editable input of that calculation. See the [stored Number-key trial](#text-to-date-lookup-over-stored-number-calculations)
for New Record and scripted Relookup using a literal calculation key.

**Number key against a stored Text calculation
([#1424](https://github.com/OpenMaker-Dev/openmaker/issues/1424)).**
[O] FileMaker Pro 26.1.1 on macOS, three new local files built with
OpenMaker's schema writer with its Text-only lookup check relaxed for
the trial. One unsorted equality joined an ordinary Number with a
non-replacing auto-enter calculation `5` (`0x00000008`) to an indexed
Text calculation (`0x80000000`) returning its row's code. Both had
one repetition and no validation. An ordinary Text field (`0x00000400`)
looked up a stored Text label, skipping empty values and keeping the
old value on a miss (definition prefix `00 00`).

The related records in creation order were:

| File | Code and label |
| --- | --- |
| A | `05` Zero, `5.0` Dot, `5` Exact, empty Blank |
| B | `5.0` Dot, `05` First, `05` Second, empty Blank |
| C | `5` Exact, `5.00` Double, `6` Six, empty Blank |

Each script made a record, then assigned text literals to its Number
field in the order below. After each New Record or Set Field the script
read the key and label into a variable, committed and read them again.
Both reads agreed, including the spelling of the Number. Each step and
commit returned 0. The closed files held the last key and label.

| Action | A | B | C |
| --- | --- | --- | --- |
| New Record (key `5`) | Exact | empty | Exact |
| Set `5` | Exact | empty | Exact |
| Set `05` | Zero | First | Exact |
| Set `5.0` | Dot | Dot | Exact |
| Set `5.00` | Dot | Dot | Double |
| Set `6` | Dot | Dot | Six |
| Clear | Dot | Dot | Six |
| Set `5` | Exact | Dot | Exact |

[O] A fourth disposable file used a related Number as the auto-enter
formula instead of `5`. The fixture generator also allowed rebuilding
the new table's dependency index. The script made seven records,
setting an ordinary Text key to select a Number through one unsorted
equality. The lookup then matched that Number against the third
table's Text calculation. Its codes in creation order were `0316`,
`316` and `752`. All four reads of 316 copied the second label, both
reads of 752 copied the third and the missing related record left both
fields empty. The script read the same results immediately after
setting the key and after Commit. The closed records agreed.

[I] This lookup compares the Number's text with the related Text key.
The first matching record supplies the label. An empty key matches
nothing. [U] Other formulas and numeric spellings, other locales,
sorted or compound relationships, other lookup settings, Relookup,
imports, other files and hosted writes.

**Relookup from the Records menu (documented, unmeasured).** Claris's
[lookups help](https://help.claris.com/en/pro-help/content/lookups.html):
"In Browse mode in the current table, select the match field, then choose
Records menu > Relookup Field Contents"; it "updates all fields looked up
by the match field across all records in the current found set", and "You
can't undo your actions when you update lookup values". Neither the
command nor the step commits the active record: uncommitted records the
lookup affects stay uncommitted until the active record is committed
([Committing data in records](https://help.claris.com/en/pro-help/content/committing-data.html)).
Not measured:
- the confirmation's wording and buttons;
- whether the item is enabled with no field entered, or in a field that
  is not a match field, and what that field answers;
- what the open record holds afterwards.

**Observed, bounded local case (#1194):** in FileMaker Pro 26.0.3, one
new record in a two-table fixture used stored Text calculation match
fields with option word `0xa0000020`. After an input field lost focus,
the key and looked-up Text changed to the uniquely matching payload,
first for one input value and then for its replacement. While the
replacement was still focused, the previous key and copied value remained
visible. The second field exit updated both before one deliberate blank
layout click. The closed source contained the replacement key and payload;
the target's entire active branch and field/layout/hook definitions were
byte-identical. The private result, raw delta and screenshots are sealed
by manifest `e609e98b5116b5192630a2839bdf4ae489a4318b77354d3e5809f51cd81b5011`.

**Inference and limits:** OpenMaker orders the copied field after the
calculated key and its consumers after the copy. A missing or deferred
key is not an empty match value. The native case does not isolate any
implicit commit during field exit or establish same-value input writes,
hosted behavior, general related calculations, or keys with option
`0xa0000000` and all inputs empty. Those conditions remain unmeasured;
the C126 aggregate observations do not establish them. A private read-only
complete-table planning check established a source-key type refusal,
not runtime creation or successful lookups in that application.

What FileMaker Pro 26.0.3.307 does [O, local, one A record over two B
records, `A::k = B::k`, both lookups "if no exact match: do not copy"]:

| A::k becomes | empty OFF | empty ON |
|---|---|---|
| a key B holds with `x` = `COPIED_VALUE` (new A record) | `COPIED_VALUE` | `COPIED_VALUE` |
| a key no B record holds, after both were typed over by hand | the typed value | the typed value |
| a key B holds with an empty `x` | empty | the typed value |

- The copy is made when the match field gets its new value: the value is
  visible once Tab leaves the field, before the commit, and stays after
  the commit and after closing and reopening the file.
- The copied value replaces what the field held, including a value typed
  by hand. With no matching record, "do not copy" leaves the field as it
  is.
- With a matching record whose value is empty, the lookup copies the
  empty value, unless "don't copy contents if empty" is on.
- The dialog says the lookup "will copy the value from the first matching
  related record in the table" [O, dialog text]. Through a sorted
  relationship that is the first in its sort order (s42, below); which
  record is first through an unsorted one is not measured.

**From a parent table** [O-run: script harness battery s41 on contacts-en
with Contacts::L2 added by FMUpgradeTool, looked up from
`Phone Numbers::Number` starting from Contacts, "Do not copy", "Don't copy
contents if empty" off; Contacts::PrimaryKey, an auto-entered and
replacing `Get ( UUID )`, = Phone Numbers::ForeignKey, creation allowed on
the Phone Numbers side]. Each step is Set Field and Commit Records in one
Contacts record:

| step | L2 after it |
|---|---|
| new record, PrimaryKey auto-entered, nothing related | empty |
| a related record made through the relationship, Number "555" | empty |
| First Name set (not a match field) | empty |
| PrimaryKey set to its own value | `555` |
| L2 typed over with "typed" | `typed` |
| PrimaryKey set to its own value | `555` |

- FileMaker Server's engine performs the lookup when the starting match
  field is set, as from a child table, even to the value it had. Making
  a related record does not perform it. The calculated values of
  "Calculations over related fields" below behave the same.
- So a lookup keyed on a parent's auto-entered `Get ( UUID )` is performed
  when the record is created. Nothing can match a new key, so it copies
  nothing, and it is performed again only when the key is set again.

**Through a sorted relationship** [O-run: script harness battery s42 on
assets-en with Assets::LA added by FMUpgradeTool, looked up from
`Assignments::Note` starting from Assets, "Do not copy"; the starter's
relationship Assets::PrimaryKey = Assignments::AssetForeignKey, sorted by
Assignments::Sort By descending (`If ( IsEmpty ( Date Returned ) ;
1/1/2099 ; Date Returned )`), creation allowed on the Assignments side].
Two assignments are made for one asset, one returned on 1/1/2020 and one
not returned, and then the asset's key is set to its own value:

| made first | made second | first in the sort | LA after the key is set |
|---|---|---|---|
| `first` (returned) | `second` (not returned) | `second` | `second` |
| `early` (not returned) | `late` (returned) | `early` | `early` |

- The lookup copies the first related record in the relationship's sort
  order, whichever was made first.
- Neither related record made performs the lookup; setting the key does,
  as in s41.

**Other data types** [O-run: FileMaker Server script harness battery s43 on assets-en
with, added by FMUpgradeTool, Assets::AT (Time) and eight Assignments
lookups from Assets through the starter's relationship, "Do not copy",
"Don't copy contents if empty" off]. Each asset gets one assignment made
through the relationship, which sets its foreign key and performs the
lookups; the values are then read through it:

| lookup | from | asset 1 | asset 2 |
|---|---|---|---|
| LN, Number | Price (Number) | `12.50` (+1: 13.5) | `7 units` (+1: 8) |
| LD, Date | Purchase Date | `1/2/2020` (+1: 1/3/2020) | empty |
| LT, Time | AT (Time) | `13:45:30` (+60: 13:46:30) | empty |
| LTS, Timestamp | CreationTimestamp | the asset's own | |
| LXN, Text | Price | `12.50` (length 5) | `7 units` |
| LXD, Text | Purchase Date | `1/2/2020` | |
| LNT, Number | Name | `Widget 42` (+1: 43) | `1/2/2020` (+1: 122021) |
| LDT, Date | Name | `Widget 42` (+1: 1/1/0001) | `1/2/2020` (+1: 1/3/2020) |

- In those trials, a price entered as `12.50` copied as `12.50`, and
  a date copied into a text field used its stored text.
- The target keeps text that is not of its type ("Widget 42" in a date
  field, "7 units" in a number field) and reads it as its type does
  elsewhere: the number of its digits, an invalid date. In this FileMaker
  Server run the lookup kept the copied text. The run included no dates
  with short years.
- Unmeasured: how such an invalid date compares, reads as a number
  (`GetAsNumber`, `*`), as a condition, or in date functions, and what
  `+` and `-` give with a time, a timestamp or another date. Set Field
  of `abc` into a date field reads `?` before the commit (battery s18,
  script-runtime.md 13.21); why that differs from the copied text here,
  and what such a Set Field stores, is unmeasured
  ([#1944](https://github.com/OpenMaker-Dev/openmaker/issues/1944)).
- An empty related value is copied as empty (asset 2's date and time).
- Unmeasured: what a lookup copies from a time or timestamp whose stored
  text is not in the file's own form (`13:30` or `1/2/2026 13:30`, which
  Browse entry stores, write-path.md 1.4), and what it copies from a time
  or timestamp into a text field. This run copied a time into a time
  field only.

In a local English MDY FileMaker Pro 26.1.1 file, a value-indexed Date
lookup from stored Text expanded `2/3/24` to `2/3/2024`, copied
`3/14/2025`, and stored `not-a-date` verbatim. The index used a
numeric date key for each valid date and `feff` for the invalid text.
The lookup copied nothing when the source was empty or the single
Text equality found no match. The Date was updated at Set Field or
when Tab left the typed key. The option word was `0x80000400`, with
mode and empty-copy bytes `00 00`. On the stored invalid Date,
`IsValid` returned 0 and adding 1 returned `1/1/0001`. The short-year
pivot, other input forms and digit-bearing invalid text were outside the
measurement.
[Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1207#issuecomment-7214621999)

A local Text equality check in FileMaker Pro 26.1.1 used a regular Text
key with calculated auto-enter. A constant formula produced its key and
copied value at New Record. A formula that read a Text input left the
new key and copy empty until Set Field supplied the input. With "Do not
replace existing value" off (option word `0x00000088`), changing the input
changed the key and copied value at Set Field. With it on
(`0x00000008`), the original key and copied value stayed. The values
survived commit and reopen.
[Native steps and results](https://github.com/OpenMaker-Dev/openmaker/issues/1036#issuecomment-7185794524).

FileMaker Pro 26.1.1, a local two-table Text lookup over an equality
relationship with "If no exact match: Use" selected
([native steps and results](https://github.com/OpenMaker-Dev/openmaker/issues/1020#issuecomment-7185793871)):

- New Record and Commit with the key untouched and empty leave the target
  empty. Setting the key to a missing match copies the fallback immediately.
  A blank fallback clears the target.
- An exact match copies the related value. If that value is empty, "Don't
  copy contents if empty" preserves the prior value. Neither empty-match
  setting copies the fallback.
- Explicitly clearing an existing key copies a nonempty fallback. The
  results survived commit and reopen, with LastError 0 and no alert.
- Lookup definition `08` stores mode byte `03`. FileMaker writes member
  `0b` for a nonempty fallback and omits it for a blank fallback.

Unmeasured for this option: explicit clear with a blank fallback, a replacing
`Get ( UUID )` match key, hosting, imports and other field types. More generally,
copying the next lower or higher value, container fields, unsorted match
order beyond the cases observed, and additional scripted and import cases
remain unmeasured here.

### Text-to-Date lookup over stored Number calculations

In local English MDY FileMaker Pro 26.1.1, one unsorted equality joined
two stored, value-indexed Number calculations returning `1`. Their option
words were `0x80080000` and `0x80080020`. The Date target had `0x80000400`
and lookup bytes `00 00` for no copy on miss and skip empty source.

- At New Record, the local key already read `1`. With no related row or
  an empty source, the target stayed blank. With two matching rows
  inserted in order, the relationship and the lookup both read the first
  row in this trial. The copied result was visible before any Set Field
  or Commit.
- With one source row, `2/3/24` was stored as `02/03/2024` in this file's
  date format. `not-a-date` was stored verbatim. The closed Date index
  held numeric keys for valid dates, `feff` for invalid text, and `01`
  for rows with no Date cell. The Number index keyed `1` as `800120`.
- Changing the source and then editing only the destination's Note kept
  the old copy. Scripted Relookup Field Contents with the calculation key
  focused prompted for all five records in the found set. Confirmation
  kept existing copies with an empty source. With a nonempty source it
  refreshed all five cells and their Date index in the closed file.

The measured script steps returned 0. Other calculation expressions,
relationship sort orders and hosted writes were outside the trial.
[Native comparison and closed-file evidence](https://github.com/OpenMaker-Dev/openmaker/issues/1213#issuecomment-7266203324)

## Reading a global from an unrelated table

Claris documents that a calculation can read a global field from any
context of the same file, including an unrelated table occurrence.
[Global fields](https://help.claris.com/en/pro-help/content/global-fields.html) and
[calculation context](https://help.claris.com/en/pro-help/content/calculation-evaluation-context.html).
In FileMaker Pro 26.1.1, a local Text field with calculated auto-enter
copied an unrelated table's Text global at New Record. An unrelated edit
kept that value. Changing the global affected subsequent new records,
and the earlier record kept its stored value. The same read and copy
worked with a saved global and zero records in its source table.
[Native Browse check](https://github.com/OpenMaker-Dev/openmaker/issues/1051).

## Calculations over related fields

**A second equality to a global Text field
([#1425](https://github.com/OpenMaker-Dev/openmaker/issues/1425)).**
[O] FileMaker Pro 26.1.1 on macOS, four disposable local files.
The first equality of an unsorted relationship joined ordinary Text
fields. The second joined an indexed stored Text calculation (the
contents of another Text field) to a Text field on the related side.
The two related records held K1 and 316, K2 and 752. An ordinary
Number field auto-entered that related Number without replacing an
existing value (`0x00000008`).

The control used an indexed Text field holding Match in both related
records. In three other copies a fixture writer set the second target
field to global Text with a constant Match (`0x00010004`) and seeded
its value with Match, Miss or nothing. A script made seven records
per file, setting the calculation's input and then the first key.
The table gives the related Number and the auto-entered value, which
agreed both after Set Field and after Commit. Both steps returned 0.
Slashes separate lines joined by carriage returns.

| First key | Calculation input | Indexed control | All three globals |
| --- | --- | --- | --- |
| K1 | Match | 316 | 316 |
| K2 | Match | 752 | 752 |
| K1 | Miss | empty | 316 |
| K1 | empty | empty | 316 |
| K1 | One / Match / Three | 316 | 316 |
| K2 | Match / Two | 752 | 752 |
| K3 | Match | empty | empty |

The script read each global's initial value even for K3. The closed
files retained both predicates and the amounts above.

[O] Two further files varied the first key and kept the calculation
input at Match. One used the indexed control, the other the global
holding Match. K1 was created before K2. In both files the related
Number and the auto-entered Number agreed after Set Field and after
Commit, both steps returned 0 and the closed file held the same amounts.
Here `¶` denotes a carriage return.

| First key | Number in both files |
| --- | --- |
| `K1¶K2` or `K2¶K1` | 316 |
| `K3¶K2` | 752 |
| `¶K1` | 316 |
| `K2¶` or `K2¶¶K2` | 752 |
| `K3¶K4` | empty |

[I] In these reads only the first equality selects records when the
second target is global. Either local Text key can match by a line
when its equality applies. The first related record in creation order
wins even if its key comes later in the list.
[U] Duplicate first keys on the related side with a global second
target, other predicate orders and types, a global as the only target,
an edit to the second key alone, replacement, other formulas, sorted
relationships and hosted files. Also the relationship stored from the
related table to the local one, and a local first key with option bits
other than index and bookkeeping ones, such as the replacement bit without a formula
([#1444](https://github.com/OpenMaker-Dev/openmaker/issues/1444)).

**Lines on the related side
([#1437](https://github.com/OpenMaker-Dev/openmaker/issues/1437)).**
[O] FileMaker Pro 26.1.1 on macOS, two more disposable local files
with the two indexed Text targets of the control above. In the first,
the related records in creation order held `A¶K1¶Z` and `B¶K2¶Z`,
with Numbers 316 and 752. Both second targets held `Third¶Match`.
The local calculation returned Match. The script created seven records
with these first keys. Each separator in angle brackets is one character.

| First key | Related and auto-entered Number |
| --- | --- |
| `K1` | 316 |
| `B` | 752 |
| `Z` | 316 |
| `K2¶A` | 316 |
| `K3<LF>K2` | 752 |
| `K3<U+2028>K1` | 316 |
| `K3<U+2029>K2` | 752 |

[O] In the second file the script first created a third related
record with Number 864, second key Match and first key
`LF1<LF>LF2<U+2028>LS3<U+2029>PS4¶Tail¶<LF>End`. Each of LF1, LF2,
LS3, PS4, Tail and End alone returned 864. The literal word `None`
returned empty. The [value index](query-program.md#71-where-indexes-live-high)
held all six keys for that record. In both files each related read
and auto-entry agreed immediately after Set Field and after Commit,
with error 0 at both steps. Closed-file reads confirmed the amounts
and the stored separators.

[I] A Text equality holds when the two fields share a nonempty line.
The order of lines does not reorder the related records.
[U] Other separators, other operators, whitespace, repetitions, mixed
field types, other index languages and hosted files.

**Stored calculated match fields (#1204).** Claris's
[relationship help](https://help.claris.com/en/pro-help/content/relationships.html)
permits calculated match values. A private complete-table static planning
check independently established a local kind-1 restriction as a refusal
for a general related-field read: both keys were stored Text calculations,
nonglobal and one repetition, with own stored inputs. The related Number
was stored; reading it does not imply evaluating its auto-entry formula.
This is separate from the lookup path described above.

**Inference:** compute a stored source key after its inputs, then evaluate
the general related read with that final key, followed by its consumers.
An input edit can recompute the key and reader. A stale prefetched answer
or a key whose calculation has not settled is not a successful empty read.
Native automatic timing, replacement and pending-value order for this
specific calculated-key related-read case remain unmeasured. These facts
do not establish all calculated joins or application creation support.

What FileMaker Server 26.0.3's script engine does with an auto-entered
calculation and a validation calculation that read a related field
[O-run: script harness battery s40 on contacts-en with three Contacts
fields added by FMUpgradeTool: A1 = `Phone Numbers::Number`, A2 the same
with "Do not replace existing value of field", V1 validated Always by
`Phone Numbers::Number ≠ ""`; `Contacts::PrimaryKey =
Phone Numbers::ForeignKey`, creation allowed on the Phone Numbers side].
Each step is Set Field and Commit Records in a Contacts record:

| step | A1 / A2 after it |
|---|---|
| new record, PrimaryKey "K1", nothing related | empty / empty |
| a related record made through the relationship, Number "555" | empty / empty |
| First Name set (not read by the formulas) | empty / empty |
| PrimaryKey set again to "K1" | `555` / `555` |
| PrimaryKey "K2", nothing related | empty / `555` |
| PrimaryKey "K1" | `555` / `555` |
| the related record's Number set to "777" | `555` / `555` |
| PrimaryKey "K2" then "K1" in one commit | `777` / `555` |

- The formula is evaluated when the record's match field of the
  relationship it reads through is set, even to the value it had, and
  then reads the related record as it is. These are the triggers
  schema-path.md 5.13 derives from the field's `fb` node. Making or
  changing the related record does not evaluate it.
- "Do not replace existing value" keeps a value the field has; the
  replacing formula writes what it reads, empty with nothing related.
- V1: a commit with V1 set and nothing related fails with 507; once a
  related record exists the same record commits (0). The validation
  calculation reads the related record as it is at the commit.

Not measured: several related records (which is first), sorted
relationships, paths of more than one relationship, aggregates of related
fields, and FileMaker Pro's own data entry.

## Record writes with global calculation fields

[O] FileMaker Pro 26.1.1 on macOS edited an existing record and created
another in seven disposable local files for [#1246](https://github.com/OpenMaker-Dev/openmaker/issues/1246).
OpenMaker's schema writer made ordinary Date and Text inputs and four
unstored calculations. A test program rebuilt the closed files with
the Date input set to global. It also changed the calculations to
global storage in six files and updated the dependency listings in four
of those (schema-path.md 5.10). Pro evaluated these definitions.

| Storage and dependency listing | Files | Results after closing |
|---|---|---|
| Unstored, `0x42` | 1 | Results visible during the script, no stored results |
| Global, still `0x42` | 2 | Blank results, no stored results |
| Global, `0x82` | 4 | Results at `[T, 08, F]`, none in record cells |

[O] A script set the Date to 2/28/2024 on the existing record. Its
RecordOpenState stayed 0. Setting the Text to `alpha` gave 2. On New
Record the state was 1. The script set the Date to 12/31/2025 and the
Text to `beta`. Both commits returned 0. With listing `0x82`, the
files with one repetition showed the Date as Text, day number 31,
next day 1/1/2026 and uppercase `BETA` after the second commit. The rebuilt
definitions used `0x10000` and `0x10020`, or `0xd0000`, `0xd0020` and
`0x50020` with bookkeeping bits.

[O] In one file the Date and uppercase Text calculations used 42
repetitions. Each added or appended `Get ( CalculationRepetitionNumber )`
to its extended input. The closed global values ran from 1/1/2026 to
2/11/2026 and from `BETA1` to `BETA42`. Under `[T, 08]` the keys were
`F` for the first repetition and `F 02` through `F 2a` for the rest.
Neither record held any of the 84 results.

[O] In another file navigating back to `alpha` still showed
`BETA`. Editing that record to `gamma` and committing left `GAMMA` visible
on the record containing `beta` and stored in the global cell
([#1452](https://github.com/OpenMaker-Dev/openmaker/issues/1452)).

[O] In a copy of a single-repetition file with listing `0x82` and the
uppercase result `BETA`, OpenMaker changed the inputs to `delta` and
`omega` and left global storage intact. On reopening the copy in Pro,
a script read `omega` and `BETA` on record 2. Changing the unrelated Date
still gave `BETA`. Setting the Text to `alpha` gave `ALPHA` before and
after commit.

[I] The global result is shared across records. Reopening a local file
can reuse that result even if the input changed outside Pro.
[U] The option words and dependency listings Pro writes when choosing
global storage in Manage Database, other result types and repetition
counts, validation, reverting an edit, other sessions, hosted writes
and FileMaker Go.

## Formulas over an unstored calculation or a summary field

What FileMaker Server 26.0.3's script engine does with auto-entered
calculations and a validation calculation that read an unstored
calculation or a summary field of their own table [O-run: script harness
battery s44 on contacts-en with six Contacts fields that
`tools/fms-script-harness/s44_unstored_schema.py` adds (`SCHEMA=`): U =
`First Name & "!"`, unstored, "Do not evaluate if all referenced fields
are empty" on; A1 = `U & "?"`, replacing; A2 the same with "Do not replace
existing value of field"; V1 validated Always by `U ≠ "x!"`, also when not
modified; S = Count of First Name, a summary; A3 = `S & "#"`, replacing].
Each step is in one new record, Commit Records after it unless said:

| step | U / A1 / A2 / A3 after it |
|---|---|
| New Record, nothing set (before and after the commit) | empty / empty / empty / `0#` |
| First Name set to "a", before the commit | `a!` / `a!?` / `a!?` / `1#` |
| the same after the commit (error 0) | `a!` / `a!?` / `a!?` / `1#` |
| First Name "b" | `b!` / `b!?` / `a!?` / `1#` |
| Last Name "z" (read by no formula) | `b!` / `b!?` / `a!?` / `1#` |
| First Name "x" | the commit fails with 507 (V1) |

A second run, in a new record of a table holding the first run's record:
First Name "x" fails with 507, then "y" commits with 0, U `y!`, A1 `y!?`,
A3 `2#`.

- The unstored calculation is evaluated on the record as it is,
  committed or not, with its own "Do not evaluate if all referenced
  fields are empty": U is empty while First Name is.
- A formula reading it is evaluated again when one of the
  calculation's inputs is set, at the Set Field, before the commit: A1
  follows First Name, as if it read First Name itself. Its own "Do not
  evaluate if all referenced fields are empty" looks at U's value, which
  is empty while First Name is [I: no step separates the two].
- "Do not replace existing value" keeps the value A2 was given first.
- V1 reads U as the record holds it at the commit.
- A3's summary counts the records of the window's found set, the new
  record among them (1, then 2 in the second run), and is evaluated again
  when the summarized field is set.

Not measured: an unstored calculation over a related or global field, a
chain of unstored calculations, a summary of another kind or over a
sorted found set, and FileMaker Pro's own data entry.

## A changed input before the first commit

[O, FileMaker Pro 26.1.1 on macOS, a disposable local file,
[#1451](https://github.com/OpenMaker-Dev/openmaker/issues/1451)]
SourceTime is a Timestamp with the creation timestamp option.
OriginalYear and LiveYear are Number fields that auto-enter
`Year ( SourceTime )`, OriginalYear with "Do not replace existing value"
on (option word `0x8`), LiveYear with it off (`0x88`). A script ran New
Record, Set Field by Name on SourceTime and Commit Records, and read the
fields after each step. Both fields held 2026 after New Record.

| Set Field by Name before the first commit | OriginalYear / LiveYear |
|---|---|
| Clear SourceTime | 2026 / empty |
| Set SourceTime to 1/2/2020 3:45 PM | 2026 / 2020 |

Each step returned 0, and the closed file's cells agreed with the values
read right after Set Field.

- A non-replacing auto-entry keeps the nonempty value New Record gave it
  when an input changes before the first commit, as it does after one.
  A replacing one follows the input; clearing the input clears it.
- [I] Set Field on the non-replacing field itself still sets it.

Not measured: a non-replacing value that was empty after New Record (in
the FileMaker Server s44 run above, A2 was filled by a Set Field before
the first commit), formulas reading related records, lookups or
`Random`, the user's typing, Duplicate Record and a hosted file.

## Creation Date with a calculated auto-entry value

FileMaker Pro 26.1.1 kept both options on one local Date field after
reopening, in either authoring order. New Record yielded the creation
date, including with a calculation that yields a different date and
with replacement enabled. An explicit date assigned before the first
commit survived reopening. The conditional formula reads its own field
and returns that value when present. It does not read `Note`, so the
unchanged date after editing `Note` does not establish re-evaluation.
Closed copies store option words `0x00000009` (keep an existing value)
and `0x00000089` (replace), both with Creation Date selector `0x00`
and a saved calculation member. In a subsequent local run, changing a
referenced `Start` date after reopening immediately replaced the creation
date with `Start + 30` when replacement was enabled. With replacement off,
clearing the target left it empty until a later `Start` edit calculated a
new date. The latter formula did not read the target itself. The timing
of a dependency edit before the first commit, the internal evaluation
order at creation, the always-evaluate option, Prohibit modification and
hosted behavior remain unmeasured.
[Native measurements](https://github.com/OpenMaker-Dev/openmaker/issues/39#issuecomment-7184309937).
[Closed-file readback](https://github.com/OpenMaker-Dev/openmaker/issues/39#issuecomment-7185113183).
[Post-creation measurements](https://github.com/OpenMaker-Dev/openmaker/issues/39#issuecomment-7185359635).

## A new record's own self-join

A new record's auto-entered calculation, reading its own table through a
self-join that no other record matches, reads the relationship as empty
[O, #1035's two native runs: FileMaker Pro 26.0.3, a local file, one portal
creation each].

- **Count/List case.** The witness `v & "|" & Count ( S::k ) & "|" &
  List ( S::v ) & "|" & List ( S::w )` is entered on a new portal row
  (k given by the portal, v typed 5) with no other record. It stores
  `5|0||`.
- **First-record case.** The witness reads the first related record's `g`
  and `r` through a self-join on `k` and `g`, both given. It shows them
  empty, while the same evaluation shows the record's own `k`, `g` and
  `r`. The table's only other record does not match.

**Computed non-empty key (C126).** A third local FileMaker Pro 26.0.3
portal-creation case starts with an empty child table. Typing `e=E1`
auto-enters `kk=KE1`; entering `v=5` and saving leaves the witness
`kk=KE1|n=0|vs=` (Count of the self-join's key and List of its value).
The closed file has exactly one child record with those values. This
observes an empty self-join at the witness's last stored evaluation,
including with a computed non-empty key; it does not establish a general
evaluation order. The only changed field-definition bit activates the
key's value index; other field definitions, formulas and relationship
catalogs are unchanged. Evidence: retained private C126 relay, four
checksum-verified artifacts, including closed-cell and raw-delta reports.

**One existing match (C126 matching follow-up).** The next disposable
local case starts with that committed row (`e=E1`, `kk=KE1`, `v=5`). A
new portal row is given `e=E1`; after Tab, before `v` is typed, its witness
shows `kk=KE1|n=1|vs=5`. It stays so while `v=7` has focus, after one
blank-layout click to save, and in the closed file. The old row and the
parent's active record leaves remain byte-equal. Thus at the witness's
last stored evaluation it saw the older matching row, without the new
row's value. This is a timing-bound observation, not proof of persistent
self-exclusion or its internal cause.

Evidence: five checksum-verified matching-relay files, including a closed
audit and all 28 raw deltas (11 new record paths, 9 index changes, 8
system/table-metadata or unclassified paths). Field definitions, graph,
layouts and trigger caches, scripts and file options are unchanged;
globals are absent. Base-catalog/table-version counters change: neither
the whole file nor every metadata byte is unchanged.

The first three cases had no other related record; the fourth has exactly
one older match.

**Records a script makes or edits** [O: FileMaker Server 26.0.3's engine,
script oracle `s47-self-join-ae`, 2026-11-19]. Contacts got an occurrence
Mates joined on `Contacts::Company = Mates::Company` (equality, unsorted)
and a text field SJ auto-entering, replacing, the witness `Company | First
Name | Count ( Mates::PrimaryKey ) | List ( Mates::First Name ) |
Mates::First Name` (List's returns as commas), each evaluation also
appended to a variable. Each run line is a server session; each record
was made or edited by Set Field and committed. Stored witnesses:

| Probe | Records of the group before | Stored SJ |
|---|---|---|
| New a1, Company G2 then First Name | none | `G2\|a1\|0\|\|` |
| New a2, the same | a1 | `G2\|a2\|1\|a1\|a1` |
| New n3, the same | a1, a2 | `G2\|n3\|2\|a1,a2\|a1` |
| New k4, First Name then Company | a1, a2, n3 | `G2\|k4\|3\|a1,a2,n3\|a1` |
| Stored c moved from G0 into G2 | a1, a2, n3, k4 | `G2\|c\|4\|a1,a2,n3,k4\|a1` |
| Stored a1 (in G2) renamed a1x | a1, a2, n3, k4, c | `G2\|a1x\|5\|a1x,a2,c,n3,k4\|a1x` |
| New h1 and h2 (G5) in one Open Transaction ... Commit Transaction | none | h1 `G5\|h1\|0\|\|`, h2 `G5\|h2\|0\|\|` |

Each Set Field of a field the witness reads evaluated it again, and the
stored value is the last evaluation's (a2: `G2||1|a1|a1` after Company,
then `G2|a2|1|a1|a1`; k4: `|k4|0||` with Company still empty). A later
change to the group did not change the stored witnesses (the final dump
read a2's as stored).

**The reading.** The self-join finds the records whose committed key
matches the record's key as it is being written: the others committed
before it, in creation order. A record not yet committed is not among
them, whether it is the record being written (new, or moved into the
group by this edit: its committed key is G0's) or another record held in
the same transaction (h2 does not see h1). A stored record whose
committed key already matches is among them, in its creation place, read
with the values being written (a1x, not a1). Aggregates and the first
related record read that set.

**Unsorted group join with unequal row keys.** FileMaker Pro 26.1.1
measured two predicates on the same table: equal Text group keys and
unequal Text record keys, with no relationship sort. The Time field's
do-not-replace formula read fields of the first related row directly.
New Record, setting the date and time, and the first commit left the
result empty while the group key was empty. After assigning the group
key on the second and third rows, the result became `0:00:10` and
`0:00:30` during Set Field. Commit and reopen retained those values.
The two intervals identify the oldest matching row in this setup. The
first row retained an empty result after the later rows joined its group.
[Native measurements](https://github.com/OpenMaker-Dev/openmaker/issues/297#issuecomment-7184309703).

A second FileMaker Pro 26.1.1 run used the same unsorted join with an
ordinary Text group key and a replacing Text `Get ( UUID )` row key
(low option word `0x88`). A Number field had the replacing calculation
`If ( Peer::Primary = 1 ; 0 ; 1 )`, where the related field is itself
(low option word `0xa8`). New Record assigned `1` with the group key
unset. After assigning group A, the first row kept `1`, and the next
two, each of which read the first row, became `0` at Set Field. Assigning
the first row to group B later changed it to `0` at Set Field, reading
B's first row. A Note edit and reassigning the same group preserved
the value. An explicit row key in a new record survived its group
assignment and commit. Other committed rows retained their stored
values throughout. All actions returned zero and reopened with the
observed values.
[Replacing native measurements](https://github.com/OpenMaker-Dev/openmaker/issues/297#issuecomment-7191674029).

The follow-up isolated a row whose stored value, `0`, differed from
the value its current first peer would give, `1`. Changing Note or
opening and committing without a write preserved `0`. Assigning the
same group key entered `1` during Set Field. Commit and reopen kept
the result and the other rows were unchanged.
[Native trigger check](https://github.com/OpenMaker-Dev/openmaker/issues/297#issuecomment-7192013761).

Still unmeasured:
- sorted joins and other non-equality and multi-predicate joins,
  stored calculations and validation, and portal rows created in one
  commit (the transaction case is a script's);
- other stored outcomes for auto-entry that keeps its first value,
  including additional writes between the group assignment and commit;
- whether FileMaker Pro reads the same in a local file for these cases (the
  one-older-match case above agrees). Applying the reading to keys the
  record auto-enters itself is inference.

## Auto-entered value checked against a value list

One local FileMaker Pro 26.0.3 synthetic portal-creation case (C125,
outcome B) saved an auto-entered value absent from its custom value list
without a validation dialog. The closed record stores that value and a
second witness field that reads it. Its field-definition/formula subtree,
including auto-entry `0x8` and validation `0x8180`, is unchanged across
166 keys; relationship and list catalogs are unchanged too (retained
private relay, closed raw differential).

This is a native-authored calculated-literal-message `0x8180` variant.
It does not directly measure the legacy `0x180` plain-message definition
or related-values lists. Carry-over to them is inference, and this case
does not distinguish validation being skipped from other internal timing
that saves without a dialog. Hosted behavior is unmeasured.

## Stored Evaluate with explicit dependencies

FileMaker Pro 26.1.1 stored a Text calculation of the form
`Evaluate ( "Given & Char ( 32 ) & Family" ; [ Given ; Family ] )`.
New Record left it empty. Changing either listed field recomputed it at
Set Field. A field the text also read and the list omitted did not trigger
recalculation. The next listed change read its current value. The
results persisted through commit and reopen. Reading the expression
from a field was also allowed. Setting the source before the other fields
stored a space from the expression's separator. Changing the source
later recalculated against the current field values, including the
unlisted input. In the closed copies, the listed dependency entries are
`00` and the source's entry is `01`. The literal definitions used
option word `0x00080000`; the field-source definition used `0x00000000`.
Both stored the result. Clearing the source and hosted files were not compared.
[Native results](https://github.com/OpenMaker-Dev/openmaker/issues/1072)

## Get ( CurrentTimeUTCMilliseconds )

FileMaker Pro 26.1.1 in a local file displayed the UTC millisecond value
of a Text auto-enter calling a custom function at New Record. Its value
fell inside a bracket around that operation and survived an unrelated
Text edit and close. A direct Number auto-enter was stored as well. With
replacement enabled, one record stored the direct and custom results
one millisecond apart, so different field evaluations can take different
samples. These checks did not change an input the calculation reads.
[Native Browse check](https://github.com/OpenMaker-Dev/openmaker/issues/1055).

**Timestamp destination** ([#1055](https://github.com/OpenMaker-Dev/openmaker/issues/1055)). [O] In a disposable local file made with
OpenMaker's schema writer, FileMaker Pro 26.1.1 on macOS auto-entered a
creation Timestamp (option 1, variable 2). A second Timestamp field
(option 8, no validation) had
`Case ( SourceTime ; Get ( CurrentTimeUTCMilliseconds ) )`, where
SourceTime was the first field. A script bracketed New Record with clock
reads. It read the result as text and as a number before and after an
unrelated Set Field, at Commit Records and again after another edit and
commit. All recorded errors were 0. The values stayed the same. The closed
file held the time strings below, without a date.

| Clock before and after New Record | Stored Timestamp text | GetAsNumber |
|---|---|---|
| 63932758268407 to 63932758268411 | 11:00:10 PM | 82810 |
| 63932758268414 to 63932758268415 | 11:00:15 PM | 82815 |
| 63932758268415 to 63932758268416 | 11:00:15 PM | 82815 |

[O] With no auto-entry on the source and that field empty, three more
creations left both cells absent. In a third file, four additional
Timestamp calculations used the same condition with fixed numbers in
place of the clock. Closed-file values were as follows.

| Number | Stored text |
|---|---|
| 63932758185599 | 11:59:59 PM |
| 63932758185600 | 12:00 AM |
| 63932758185601 | 12:00:01 AM |
| 63932758185 | 12/13/2026 11:29:45 AM |

[O] FileMaker Pro reopened a copy with three records created by
OpenMaker. On the first, `GetAsText` of the second Timestamp field
returned `9:41:43 AM` and `GetAsNumber` returned 34903. After three
more native creations the three time strings written by OpenMaker
were intact.

[O] In a fourth disposable file a script created eight records with
three replacing auto-entries reading the stamp as text, as a number and
as text after `GetAsTimestamp` ([#1448](https://github.com/OpenMaker-Dev/openmaker/issues/1448)).
On all eight, the initial text was the time alone and the explicit
conversion included 1/1/0001. The script read the values before and
after Set Field by Name and after Commit Records. The closed cells agreed.

| Set Field by Name before the first commit | Stamp and dependent text after commit | Number | After GetAsTimestamp |
|---|---|---|---|
| Change unrelated text | 7:46:58 AM | 28018 | 1/1/0001 7:46:58 AM |
| Clear SourceTime | 7:47:04 AM | 28024 | 1/1/0001 7:47:04 AM |
| Set stamp to 9:41:43 AM, 09:41:43 or 1/1/0001 9:41:43 AM | 1/1/0001 9:41:43 AM | 34903 | 1/1/0001 9:41:43 AM |
| Set stamp to 12:00 AM or 12:00:00 PM | 1/1/0001 12:00 AM or 1/1/0001 12:00 PM | 0 or 43200 | Same as stamp |
| Set stamp to 12/13/2026 9:41:43 AM | 12/13/2026 9:41:43 AM | 63932751703 | Same as stamp |

[O] Clearing SourceTime left it empty on disk and kept the stamp and
all three dependent values from New Record. `GetAsDate` of each initial
stamp returned 1/1/0001.

[O] A fifth disposable file added a replacing Timestamp auto-entry
whose entire formula was the stamp field. It also used the same Case
with non-replacing Text and Number destinations (option 8). A script
created four records and read the fields at New Record, after Set Field
by Name and after Commit Records. The replacing Timestamp always had
the stamp's time with the date 1/1/0001. The original kept just its
time. The script assigned a separate, initially empty Timestamp field
on the first three records. The values below agreed immediately after
the action, after commit and in the closed file.

| Action before commit | Original stamp | Separate assignment target |
|---|---|---|
| Copy the stamp | 4:45:18 AM | 1/1/0001 4:45:18 AM |
| Copy GetAsText of the stamp | 4:45:23 AM | 1/1/0001 4:45:23 AM |
| Assign Get ( CurrentTime ) | 4:45:23 AM | 1/1/0001 6:04:36 AM |
| Clear SourceTime | 4:45:24 AM | Empty |

[O] On the last record both the Text and Number clock fields kept
63932760276324 after the clear and commit. SourceTime was absent on disk.

[O] A sixth file had the same stamp, dependents and clock fields as
the fifth. A script committed one new record, duplicated it and then
duplicated the copy. All three records gave the same values
before commit, after commit and on disk. The stamp and its Text
dependent held `3:44:33 AM`, the numeric dependent held 13473 and the
explicit conversion and replacing Timestamp held `1/1/0001 3:44:33 AM`.
Both millisecond counts stayed at 63932761136673.

[I] The Timestamp destination treats the number as seconds. At current
UTC millisecond magnitudes the date is out of range and the time alone
survives, with seconds since midnight equal to the number modulo 86400.
[U] The exact cutoff, other formulas, other changes to the source, other
clock formats, import, portal-row creation and hosted files.

## Get ( RecordNumber )

FileMaker Pro 26.1.1 [measured sorted ordinary New Record](https://github.com/OpenMaker-Dev/openmaker/issues/1011)
with a stored Number calculation consisting of `Get ( RecordNumber )`.
When sorted, a new row initially follows the current row. When unsorted,
it goes at the end. A new window kept the found set, sort and current
record. The stored value held the insertion position across commit and
later reordering. The live record number changed from 3 to 2 in one
sorted case while the stored value remained 3.

**Stored Number calculation.** [O: FileMaker Pro 26.1.1, local disposable
file, [#1011](https://github.com/OpenMaker-Dev/openmaker/issues/1011#issuecomment-7184565879).]
FileMaker lets a Number calculation whose entire formula is
`Get ( RecordNumber )` store its results (option word `0x00080000`).
After scripted New Record in an unsorted found set, the field showed the
record's position immediately. A later Set Field on another field and Commit
kept that number. Omitting an earlier row before making a record gave the
new row's position in the reduced found set. A later sort or omit changed
the window position while the stored result stayed as first evaluated. In
one descending sorted set, New Record produced a stored 2 and window
position 2. The closed copies held the stored numbers across unrelated
edits and reopening. All script steps returned 0 with no alerts. Timing
before the first read remains unmeasured, as do duplicates, portals and
hosted files for this stored formula.

Two cases [O: FileMaker Pro 26.0.3, a local disposable pair made in the
native UI, #1038, relayed sanitized].

**The setup.**
- Root has two records, and its current record is at position 2.
- B has five records.
- `Root::MatchKey = B::MatchKey`, with creation allowed in B.
- Root's layout has a portal on B that neither sorts nor filters.
- B's Number field auto-enters `Get ( RecordNumber )`, with "Do not
  replace existing value" on.
- The two cases differ in what was related before:
  - none of B's records;
  - B's records 1 and 2, shown as the portal's first two rows.

**What happened.** A value was typed into the portal's creation row (the
first row, then the third), then an ordinary commit (a click on the
layout):
- **While typing,** the field stayed empty. OnObjectEnter and
  OnObjectModify scripts reading `B::Number & "|" & Get ( RecordNumber )`
  gave `|2`.
- **At the commit,** the row showed `1`, then `3`. An OnObjectSave
  script gave `1|2`, then `3|2`.
- **The closed file's new B record 6** stores `1`, then `3`.
- Schema, field options, layouts and relationships were unchanged by the
  second case [O: raw catalog comparison].

**The reading.**
- **The value is entered at the save,** and an OnObjectSave script
  already sees it. The script's own `Get ( RecordNumber )` is Root's
  position, 2.
- **The value is the new row's place among the portal's related records,**
  after those related before. It is not Root's position (2) or B's record
  count (6).
- **That a hosted file answers the same** is [I], OpenMaker's choice
  (parity-unverified).

**Records a script makes** [O: FileMaker Server 26.0.3's engine, script
oracle `s46-record-number-ae`, 2026-11-19]. Each run line is a server
session, as Perform Script on Server or a schedule runs one. Contacts got
two text fields auto-entering `Get ( RecordNumber )` and `Get (
FoundCount )`, both replacing an existing value ("Do not replace existing
value" off). Each probe made one record in its window's found set (most
then set its First Name), committed it and read both fields and the
window's own selectors:

| Probe | Found set before | Stored (both fields) |
|---|---|---|
| New Record after Show All Records (3 records) | 3 | 4 |
| the same, the current record moved to the first | 4 | 5 |
| Show All Records (5), the first two omitted | 3 | 4 |
| a find that matched nothing (error 401) | 0 | 1 |
| two New Records in a row (7 shown); the first one's read right after its New Record, before its commit | 7, then 8 | 8, then 9 |
| Duplicate Record of the first (9 shown) | 9 | 10, not the copied record's 1 |

**The reading.** A record a script makes joins the end of an unsorted
found set, wherever the current record is, and its auto-entry reads that
position: n + 1 over the n records found before, whatever the table holds
(6 records when the omitted probe stored 4). It is entered when the record
is made: the first of two new records read 8 before its commit. A
duplicate's replacing auto-entry is evaluated again, not copied; one that
does not replace an existing value is not measured. FileMaker Pro's own
New Record command runs the same window operation, so it is inferred to
store the same [I].

Unmeasured [U]:
- portals that sort or filter their rows;
- more than one new row in one commit;
- a sorted found set's new record, and one whose place changes before its
  commit (an earlier record omitted in a transaction);
- New Record from FileMaker Pro's menu or toolbar (inferred above, not
  run).

**Stored Number calculation on a related create** [O: FileMaker Pro
26.1.1, local macOS file,
[#1011](https://github.com/OpenMaker-Dev/openmaker/issues/1011#issuecomment-7204449570)].
Parent's global Text key matched Child's stored Text key in one unsorted
equality relationship with creation enabled. The key had no matches.
Set Field on a non-key Child field made one related row and exposed its
stored `Get ( RecordNumber )` value, 1, immediately. Commit and reopen
kept 1, including with the parent at position 2 and the child table
already containing two unrelated records. A separate sorted Child window
did not change the answer. The calculation was unindexed (option word
`0x00080000`). Each step returned 0 without an alert. Other relationship
shapes, portal creation and hosted writes were not measured here.

A follow-up used a value index on the Number calculation
(`0x80080000`). Set Field still made Position 1 visible immediately,
and Commit and reopen kept it. An exact Find for Position `==1`
returned the new row and the seed with that value. The same result
held for a plain value-indexed Text key or an indexed Text key with
replacing `Get ( UUID )` auto-entry. Both related creates kept the
copied match value. Ordinary New Record in the Child table generated
a UUID and stored its own position, 3.
[FileMaker Pro 26.1.1 comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1011#issuecomment-7204904879)

FileMaker Pro also combined the indexed Position and replacing UUID
key with a value-indexed Number using the nonreplacing
`If ( IsEmpty ( Self ) ; 0 ; Self )` (`0x80000008`). The first related
write showed Position 1 and Number 0, and setting the Number to 25
showed and stored 25. An intermediate Commit did not change either
result. Exact Finds after reopen returned the new row from both indexes.
The closed indexes already contained the new entries before the Finds.
[Combined comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1011#issuecomment-7205174459)

With those two indexed Number fields, the replacing UUID key also kept
its copied value when the key validated Always, Not empty and Unique
with override disabled (validation word `0x0000041c`). Both a fresh UUID
and distinct plain text worked as the copied key. Position 1 and Amount 0
were visible at creation, and assigning 25 persisted. The UUID tests with
and without an intermediate Commit both returned 0 and gave the same
exact Find results after reopen. The comparison did not time validation
on a duplicate edit.
[Validated-key comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1011#issuecomment-7205531644)

## Serial numbers

Option `0x2` generates a serial number when the record is created, `0x200`
(set instead) when it is committed; the increment is `mSerialIncrement`
and the next value is the field member's `0c`, text (schema-path.md 5.5,
5.9 E41). What FileMaker does:

- The client takes each value from the host: op72 with `kIncrement` and
  the field's increment returns the next value and stores the one after
  it (write-path.md 3.2) [O, cap:916]. On creation, FileMaker Pro sends it
  right after New Record's op71, before the user sees the record [O,
  cap:914-916]. On commit, the value is taken when the record is
  committed [doc: `automatic-data-entry.html`]; its op72 was not captured.
- The host advances the text's last run of digits and keeps the run's
  width ("INV0099" + 1 = "INV0100") [Med, write-path.md 3.2].
- Duplicate Record does not copy an auto-entered value: the copy gets a
  new one, a lookup's or a calculation that does not replace an existing
  value excepted [doc: `duplicate-record-request.html`].
- Revert Transaction does not take back a serial number's increment [doc:
  `revert-transaction.html`].

For serials generated on commit, it remains unknown whether a later
edit fills an empty serial or a value set before generation survives.
Text without digits and increments below 1 are also unmeasured.

### Unique Number serials

[O] For [#39](https://github.com/OpenMaker-Dev/openmaker/issues/39),
FileMaker Pro 26.1.1 on macOS ran a script with error capture on in
three disposable local files made by OpenMaker's schema writer.
Each file had an indexed Number serial generated on creation with
increment 1, required and unique with no override. The script read
the serial after each New Record. On attempts 2 through 7
it set the field from a text literal. It recorded the error and field
value after Set Field and after Commit Records, then ran Revert Record.

| Options | Validation | First serial | Serials and overrides saved in order | Next at close |
|---|---|---|---|---|
| `0x80000002` | Always, `0x41c` | 1 | 1, 27, 8 | 9 |
| `0x80000002` | Always, `0x41c` | ABC01 | ABC01, 27, ABC08 | ABC09 |
| `0x80000102` | During entry, `0x1c` | 1 | 1, 27, 8 | 9 |

Each Set Field returned 0, including with Prohibit modification on.
For `1`, `01`, `1.0`, `ABC01` and `XYZ1`, Commit returned 504 and
RecordOpenState stayed 1. For `27` and the two unchanged serials it
returned 0 and RecordOpenState became 0. New Record gave consecutive
serials even after the failed commits and reverts. Closed-file reads
of the record cells and member `0c` gave the values above.

[O] OpenMaker repeated the prefixed trial on a fresh copy. FileMaker
Pro opened the result and ran the same script. It saved `ABC09` and
`ABC16` and refused all six explicit values with 504, including the
previously saved `27`. After close, the three values OpenMaker wrote
were intact and member `0c` held `ABC17`.

[I] Uniqueness compares Number index keys even when the serial has a
letter prefix.
[U] Other number formats, edits of committed records, imports, explicit
transactions, skipped validation, hosted files and reverting a new
record before any commit attempt.

## Auto-entry into global storage

Disabling replacing calculated auto-entry on a global Text field can
retain the replacement bit `0x80` and the inactive calculation. FileMaker
Pro 26.1.1 saved that definition as `0x00010080` after disabling the
calculation either before or after enabling global storage. In both
cases the local single-repetition field had no validation. New Record,
an ordinary field edit and an explicit global assignment behaved like
the plain `0x00010000` control. A second New Record kept the explicitly
assigned global.
[Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1137#issuecomment-7204267381)

FileMaker Pro 26.1.1 kept a Text field's Auto-Enter setting when its
storage changed to global. In each disposable file the option word gained
only `0x10000`. The constant-data member `0d`, calculation member `05`,
or next-serial member `0c` remained, according to the option used.
With the global initially empty, New Record set it to `X` for the
constant and calculation cases, and to `1` for the serial case. Editing
another field and committing kept that value. Set Field on the global
then replaced it with `Y`, which survived a local reopen. All scripted
steps returned 0 and continued without alerts. The hosted constant
case on FileMaker Server 26.0.3 followed the same sequence in the open
session. After reopening, the hosted global was empty again.
[O, disposable FileMaker Pro runs](https://github.com/OpenMaker-Dev/openmaker/issues/987#issuecomment-7183655256).

A second local run started each variant with an empty global, created
and committed a record, set the global to `Y`, then created and committed
another record. The second New Record entered `X` for a constant or a
replacing calculation, retained `Y` for a calculation with replacement
off, and entered `2` for the creation serial with an increment of 1.
All steps returned 0 and the resulting globals survived a local reopen.
[O, second New Record](https://github.com/OpenMaker-Dev/openmaker/issues/987#issuecomment-7184310177).

Closed copies read back the serial's next-value member `0c` as `1`
before creation, `2` after one creation, and `3` after two. The resulting
records had no cell for the global field. This measures the counter
persisted at close. The timing of the counter write and the result of
reverting a record with a global serial were not measured.
[O, closed-file readback](https://github.com/OpenMaker-Dev/openmaker/issues/987#issuecomment-7185027447).

In FileMaker Pro 26.1.1 on macOS, a local single-repetition global
Text field with options `0x00010004` and no validation held a value
different from its Data constant. In separate disposable files, scripted
Duplicate Record and New Record both replaced it with the exact constant
(member `0d`, including literal quotes). The next step observed error 0,
record open state 1 and three records instead of two. Commit and Revert
both returned 0 and left the constant in place, with record open state 0
and three or two records respectively. Records > Duplicate Record also
applied the constant. After close, all five files held the constant at
`[T, 08, F]`, no row held a cell for it and both source rows were unchanged.
[O, five local trials](https://github.com/OpenMaker-Dev/openmaker/issues/1314#issuecomment-7659379724).
[U] Duplication with global calculations, serials or hosted files.

**Global Number constant** [O, local AppleScript trial and closed-file
readback for [#987](https://github.com/OpenMaker-Dev/openmaker/issues/987)].
FileMaker Pro 26.1.1 on macOS opened a disposable copy with one record.
The global Number had one repetition, options `0x00010004`, no validation
and a one-digit positive integer in member `0d`. Each read below used
the cell as text and compared it with the empty string, 73 or the
decoded constant.

| AppleScript operation | Observed value |
|---|---|
| Clear the field on record 1 | Empty on record 1 |
| Create a record at the end of the table | Constant on record 2 |
| Set the field to 73 on record 1 | 73 on record 2 |
| Create another record at the end | Constant on records 3 and 1 |

After close, none of the three records contained a cell for the global.
[I] Local New Record replaces any previous Number with the constant.
[U] Other numeric forms, sorted windows, Duplicate Record, portal
creation, Revert Record, the value after reopening and hosted behavior.

### A global calculation discarding an Evaluate result

FileMaker Pro 26.1.1 tested a local global Text field with the rule
`Let ( result = Evaluate ( ExpressionText ) ; "" )` and option words
`0x00010088` (replace) and `0x00010008` (keep). An unrelated field
edit leaves the global and file variables alone. On New Record with
no input default, the replacing rule clears a prior global and the
keeping rule preserves it. Neither changes the trace variable.

With a valid input default or a scripted assignment to the input,
the trace changed immediately when the rule ran, even though the
outer calculation returned empty text. Keeping a nonempty global
suppressed the side effect. A malformed default persisted as text
without a trace change or an error. The trial's scripted global
assignments did not survive reopen, unlike the separate global-input
trial below. The cause was not measured.
[Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1057#issuecomment-7209580006)

With plain global Text input (`0x00010000`), an explicit Set Field
recalculates immediately with RecordOpenState 0, even when assigned the
same text. Ordinary New Record uses the current global input. An unrelated
edit does neither. A valid expression set the trace when replacement was
enabled or the output was empty. A nonempty keep-existing output suppressed
the trace. On a clear or malformed input, Replace cleared the output and
Keep preserved it, with no trace change. These runs returned 0. Nonempty
input and output globals persisted across reopen.
[Global-input comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1057#issuecomment-7209893983)

### A calculated global reading another global

FileMaker Pro 26.1.1 on a local file measured global Text `Input` with
option word `0x00010000` and replacing calculated global Text `Output`
with word `0x00010088`. Both had one repetition and no validation.
The calculation read `Input` into one `Let` binding, then returned the
binding or an empty Text literal.

Set Field on Input updates Output at once, including a same-value
assignment or a clear. The record stays closed. An edit to a separate
ordinary field opens the record and keeps both globals. Ordinary unsorted
New Record re-evaluates Output from the current Input before commit.
The input stays as it was. The global values appear in the file-global
cells on close, and an empty output has no stored cell. No row contains
either global. Each tested step returned 0 with no alert.
[Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1138#issuecomment-7204722907)

### Self in a calculated global Text auto-entry

[O, FileMaker Pro 26.1.1] A local single-repetition global Text field
stores option `0x00010088` for a replacing calculation and `0x00010008`
with replacement off. The measured formulas were
`If ( IsEmpty ( Self ) ; "Initial" ; Self )` and the same formula with
`Self & "!"` as the final branch. The empty-input control was left on.
New Record sees the current global through Self. Set Field sees its
proposed text through Self. With replacement off, a nonempty value
survives either operation. Clearing the field re-enters the default.
Writing an unrelated field leaves the global unchanged.
These scripts all continued with LastError 0. The local global persisted
across reopen. Hosted files, Browse typing and Duplicate Record were
not tested.
[Native comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1095#issuecomment-7191245589)

[O, FileMaker Pro 26.1.1 on macOS] Two more local copies tested
[creating a portal line](https://github.com/OpenMaker-Dev/openmaker/issues/1613).
The line table had the first form above, with a plain Text literal,
option word `0x00010088`, one repetition and no validation. A script
set the global to a nonempty marker different from its default. The
marker remained during keyboard entry on the blank row, after leaving
the quantity field, after setting a price and after Commit Records on
one copy or Revert Record on the other. The commit added one linked
line. Revert added none. Both files kept all 78 earlier business records.
After reopening, both globals were nonempty and differed from the default.

[U] Whether portal creation evaluates this formula again or leaves the
global alone. Both yield the same text. An empty global, a formula that
changes nonempty text and creation by script alone remain unmeasured.

[U] Set Field on a global whose formula reads it only indirectly: through
a custom function whose body names the field, or through `GetField` or
`Evaluate` text that names it
([#2053](https://github.com/OpenMaker-Dev/openmaker/issues/2053)).
Two related runs suggest that names resolved at run time are not change
triggers. An ordinary field did not recalculate when a field reached
only through `GetField` changed
([GetField in a local custom auto-enter helper](#getfield-in-a-local-custom-auto-enter-helper)).
A replacing global with the [discarded Evaluate rule](#a-global-calculation-discarding-an-evaluate-result)
kept text assigned to it directly, but the evaluated text there did not
name the global. Whether a field named in a custom function's body
triggers its caller has not been compared.

### A global Date defaulting to today

[O, FileMaker Pro 26.1.1 on macOS, [#1454](https://github.com/OpenMaker-Dev/openmaker/issues/1454)]
A test program rebuilt three local files with an unvalidated,
single-repetition global Date. Two used replacing calculated auto-entry
(`0x00010088`). One named the field in
`If ( D = "?" or IsEmpty ( D ) ; Get ( CurrentDate ) ; D )`.
The other used `Self` in all three places. The control had no rule
(`0x00010000`). A script used Set Field by Name and read the Date as
text, the current date, record open state and last error at 18 points
in each file. All errors were zero. The two calculations agreed throughout.

| Operation in order | Both calculations | Control |
|---|---|---|
| Edit unrelated text on the existing row and commit | Empty | Empty |
| New Record, before and after editing text and committing | 12/13/2026 (today) | Empty |
| Assign 2/28/2024 and commit | 2/28/2024 | 2/28/2024 |
| New Record, then Revert | 2/28/2024 | 2/28/2024 |
| Assign empty text and commit | Today | Empty |
| Assign `?` and commit | Today | `?` |
| Edit row text, assign 12/31/2025, revert and commit | 12/31/2025 | 12/31/2025 |

The assignments took effect before Commit and did not open a closed
record. Revert discarded the last text edit. In each closed file the
global at `[T, 08, F]` held 12/31/2025 and neither record had a Date cell.

[I] New Record tests the current session value. Assignment tests the
proposed value. A reference by name in this formula acts like Self.

[U] Reverting a creation that filled a blank global, when dependent
formulas see that default, other formulas, invalid dates besides `?`,
typing, sorted windows, duplicate, portal creation, import, other
locales and hosted files.

## A stored calculation before the commit

A stored calculation of the record being edited reads its new inputs
before the record is committed [O, #1104's native run: FileMaker Pro
26.0.3, a local file, one script run]. A script on a new record does Set
Field `Count` to 4. Then, before any commit, it reads `Doubled` (a stored
`Count * 2` in the same table, own context) as 8, with
`Get ( RecordOpenState )` 1. It then reverts. The closed file holds no
record, and its schema is unchanged.

The run covers only this: a script's Set Field, a local file, a stored
calculation of the record's own table over its own field. The user's
typing, OnObjectModify, a hosted file, related or lookup inputs, and
auto-entered calculations are not measured.

## Client versus server: what is established

The desktop DBEngine implements default evaluation, not just metadata
forwarding. `DBDependencyList::EvalOneRep` (`0x1754de4`) calls
`AutoEnterData`; its calculation branch reads the calculation code, calls
`DBCalcFormula::Solve` (`0x17556d4`) and writes the resulting typed value
through the record cursor. `DoAutoEnterSerial` explicitly calls
`DBField::GenerateSerialValue` for a newly created record. Serial reservation
must not be replaced by a local counter.

This supports treating auto-entry, dependency recalculation and validation as
client responsibilities until an official-client capture and a native
round trip establish otherwise. It does **not** prove that the server never
evaluates them in other execution contexts, or that the server repairs an
incomplete raw upload. The op70 commit framing alone provides no such promise.

Creating a row with a blank PrimaryKey or blank required audit fields is
therefore not a valid CRUD implementation. Updating First Name or Last Name
also requires the stored Initial result to be recalculated. Creation values
are preserved by the bounded planner during later updates; the hosted round
trip verifies account/timestamp generation, UUID uniqueness, stored Initial
recalculation and exact version advancement. General formula coverage,
additional validation and storage conversions remain unsupported and fail
schema preflight. A successful string upload alone is insufficient to expose
editing on an unsupported schema.

## Reproduction

`cargo run -p om-provider --example field_options -- <owned-local-file>` prints
only field metadata and recognized selectors, without record values or full
calculation bodies. The opt-in real-file test is:

```sh
OPENMAKER_CONTACTS_TEMPLATE='<owned-local-file>' cargo test -p om-hbam --test auto_entry -- --ignored
```

Unit tests cover inactive variable 0, unknown bits/codes, exact definition
length, validation masks and complete-expression recognition. The real-file
test checks all definitions, the five actual generated fields, UUID code and
Initial's stored-calculation flag without making changes.
