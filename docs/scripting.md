# OpenMaker scripting: calculation and script engines

Goal: a 1:1 compatible clean-room implementation of FileMaker's calculation
language (every function in the Claris functions reference, every `Get`
selector) and script engine (every script step), usable by the desktop
client, OpenMaker Server and the tools.

## Where FileMaker runs scripting

From architecture.md section 7: the client links the whole engine. Stored,
unstored, auto-enter and validation calculations, portal filters, ExecuteSQL
planning and scripts run on the client. The host runs Perform Script on
Server (PSOS), schedules, Data API scripts and the recalculation of stored
calculations after a schema change. OpenMaker therefore needs the same
engines on both sides, with a host abstraction for what differs (windows,
dialogs, `Get` selectors that describe the session).

## Crates

```
om-formula  formula syntax: the expression tree, the stored codec (Polish
  |           and formatted streams, byte for byte), the source tokenizer,
  |           parser and compiler, the printer, and a name-resolution trait
  |           (fields, table occurrences, custom functions, plug-ins)
om-calc     value model (text with styles, decimal numbers, date, time,
  |           timestamp, container), operators, the evaluator over
  |           om-formula trees, the function library, and a CalcHost trait
  |           the host implements (fields, related records, variables, Get)
om-scripts  script catalog codec, per-step parameter schemas, the runtime
  |           (control flow, error capture, variables, results, triggers,
  |           transactions) and a ScriptHost trait for steps that touch
  |           windows, records, files or the network
om-transfer Import Records, Export Records and Save Records as Excel: stored
  |           specs, file formats and character sets, with source and sink
  |           traits the hosts implement
om-server   PSOS and server-side recalculation on top of both
om-gui      calculation dialog, Script Workspace editing and the desktop
            ScriptHost
```

`om-formula` and `om-calc` have no dependency on the protocol or GUI crates.
`om-formula` knows nothing about values: number literals stay in their
stored decimal form, and `om-calc` converts them.
When showing a formula, OpenMaker escapes a
[full-width backslash](https://github.com/OpenMaker-Dev/openmaker/issues/1114)
in a text literal so recompiling preserves it and any preceding ASCII
backslash. FileMaker Pro's display of this pair is unmeasured.

In `om-scripts`, a [variable target](https://github.com/OpenMaker-Dev/openmaker/issues/1820)
uses text slot 32 for its name when the field spec is inline. Trigger
Claris Connect Flow can store a literal in slot 0 with no Target set.
If no parameter accounts for text in slot 0, OpenMaker preserves it as
unclassified data. This can make design analysis report incomplete
references and prevent placing the step on a button.

For a [long stored concatenation](re/calc-encoding.md#long-concatenations),
the decoder reads each run of consecutive prefix `&` operators whole,
wherever it sits in the formula. It keeps the run's binary joins when they
fit within the nesting limit of 150 from the run's position, counting the
depth of each operand, so a formula within the limit decodes to binary joins
alone. Otherwise it represents the run, of up to 1,000 operators, as one
call one level deep, whose operands nest as they would under any other
function. The evaluator joins the values from left to right and checks the
text size after each join. The encoder restores the binary operators. The
upper bound is OpenMaker's own limit. Other operators and formulas compiled
from source still have the usual nesting limit of 150. A caller requesting
a lower depth limit gets the binary tree or a decode error. Only the local
global Text trials of runs at the top of a formula were compared with
FileMaker. Runs nested in another expression, and other uses of the shared
decoder and evaluator, are inferred.

## Oracles

- `tools/fms-calc-harness`: FileMaker Server's own engine in a network-less
  Docker container (fast; file context, no records).
- `tools/calc-oracle`: FileMaker Pro 26.0.3 on this Mac, driven through an
  isolated capture copy (client behavior, field context).
- `tools/fms-script-harness`: FileMaker Server's own script engine in the
  same container, running probe scripts as a schedule does and reporting
  each step's error, `Get(LastError)`, `$$` values and the result.
- `tools/fms-sql`: ExecuteSQL batteries and the FQL grammar dump on the
  same engine.
- `tools/fms-transfer-oracle`: Import and Export Records on a real
  FileMaker Server, because the harness cannot load the steps' handlers.
  It runs on the lab FileMaker Server with a separate probe database
  only, which is removed afterwards. The maintainer approved this on
  2026-10-29. It logs every action, and credentials stay in the
  development machine's `.env`.

## Specifications (docs/re)

| Spec | Covers |
|---|---|
| `calc-encoding.md` | stored formulas: opcodes, operands, function tokens, formatted stream, context, source grammar |
| `calc-values.md` | value model, decimal arithmetic and precision, conversions, comparisons, dates and times, errors, evaluation rules and limits |
| `calc-functions.md` | every function and `Get` selector: signature, behavior, edge cases, client/server availability, test vectors |
| `script-steps.md` | every step: parameter schema, storage, options |
| `script-runtime.md` | control flow, errors and `Get(LastError)`, variables, script results, triggers, transactions, PSOS |

## Verification

Every claim is checked against FileMaker itself:

- Codec: decode, and re-encode byte for byte, every formula in the 66
  shipped templates and test project.
- Semantics: a differential oracle runs expressions through FileMaker Pro
  and compares its results with `om-calc` (tools/calc-oracle).
- Scripts: script catalogs in the same files decode and re-encode exactly;
  step behavior is checked against FileMaker Pro runs.

## Status (2026-10-29)

Done, verified against FileMaker:

- `om-formula`: all 5,304 template formulas (and 55,269 MBS example
  formulas) decode, re-encode, print and compile back byte for byte.
- `om-calc`: the value core with FileMaker's own decimal arithmetic and
  transcendental algorithms (calc-values.md 14), every pure function
  category (text, text formatting, number, trigonometric, financial,
  aggregate, date, time, timestamp, Japanese, JSON, container encoding,
  embedding), and the evaluator with the `CalcHost` boundary. All 2,179
  value vectors run through compile and evaluate and match FileMaker
  Server's engine exactly; of 8,198 engine result lines (incl. 7,504
  arithmetic battery lines at precisions 16-400), 8,179 match and 7 are
  known deviations (a glibc near-tie in `Sin(1529)`, cartesian `Lookup`,
  one `While`/`Let` slot case). Per-category fixtures pass apart from
  listed known rows.
- `om-scripts`: lossless, typed step parameters for every step and an edit
  API (3,639 definitions in 746 sample files re-encode exactly), and the
  runtime with `ScriptHost`; all 200 template scripts run to the end
  against the in-memory host. The desktop client runs scripts on its
  provider worker (dialogs, alerts, pause/abort, layout and object
  triggers, finds with every find operator and sorts by value list, summary
  or language, transactions, data files, windows, PSOS, Insert from URL)
  and evaluates unstored calculations and layout calculations; record
  writes use om-calc for auto-enter, stored calculations and validation.
- OpenMaker Server answers Perform Script on Server (op30, op105 callback)
  with a server script host over the hosted file: record rules,
  transactions that commit atomically, privilege checks, limits (which
  also stop a calculation in the middle of a step), related records, Go to
  Related Record, stored sorts and finds, repetitions and the file's
  locale. It recomputes stored calculations after a Manage
  Database save changes them (op73), as FileMaker Server does. It reads
  op30's script key as FileMaker Pro sends it, a length byte before the
  script's serial key, and as OpenMaker's client sends it, the serial key
  alone; whether FileMaker Server reads the second form is unmeasured
  ([#831](https://github.com/OpenMaker-Dev/openmaker/issues/831)).
- `om-sql`: FileMaker's SQL engine behind `ExecuteSQL`/`ExecuteSQLe`: the
  FQL grammar with FileMaker's error messages and positions, execution over
  an `SqlSource`, the system tables, and a local `.fmp12` source; 1,617 of
  1,625 engine vectors match (8 text-order rows for `ı` and `Œ` remain).
  The desktop client (layouts, record pages, scripts) and server scripts
  answer it through one source over hosted data (batched reads, host-side
  finds for indexed `field = constant`); all 1,244 runnable sample-file
  vectors match on the hosted path.

For Insert File (131), the Target parameter includes the inline field's
[repetition calculation](re/script-steps.md#10-corpus-answers-implementation)
in slot 10. Design analysis reads its references and button placement
checks its calculation streams. OpenMaker still refuses a button step
with unreadable calculations or unexplained data.

In Insert File, Go to Field and Set Field, Specify Field or Specify Target
shows the stored repetition formula. Enter a positive whole number to
[replace it with a fixed repetition](https://github.com/OpenMaker-Dev/openmaker/issues/1826).
In Insert File, switching between Field and Variable keeps the repetition.
For example, switching to `$out` with `$i` as the repetition gives
`$out[$i]`. The picker can keep a formula or replace it with a number.
It cannot write a new formula. Saving without a change preserves the
step, including any inactive calculation. Unknown data inside a formula
is kept even when the new fixed repetition makes that formula inactive.
The comparison with FileMaker Pro covered editing local scripts. Running
Insert File on a calculated field repetition remains unverified.

Perform Script on Server with Callback reads the slots FileMaker Pro
writes (script-steps.md 12.2): the callback by name (`[00 6]` = 1, slot 7)
or from the list (the key literal in slot 3), and its parameter in slot 4;
the step text shows and writes the same. These are OpenMaker's choices,
not compared with FileMaker: a callback script the file does not have is
error 104 and the server is not called, and a callback in another file is
error 3 ([#372](https://github.com/OpenMaker-Dev/openmaker/issues/372)). The step text writes the list key's hex digits
a-f in upper case ([#371](https://github.com/OpenMaker-Dev/openmaker/issues/371)), and pasting the step as FileMaker XML
refuses its callback ([#370](https://github.com/OpenMaker-Dev/openmaker/issues/370)).

On Windows, Send Event (57) asks Windows to open one document or application,
or to print one document with its registered application. A File source
uses the first existing drive path in the step's list after variable
expansion. Text and Calculation take an absolute Windows path. Enclose it
in double quotes if it contains spaces. A missing file or an unquoted
space gives error 100 ([Windows trials](re/script-steps.md) 12.3).

OpenMaker always shows the path and asks before handing the file to
Windows, even with error capture on. Cancel gives 1. Printing requires
printing privileges. The foreground option asks Windows to activate the
application or leave it in the background. A successful step means Windows
accepted the request. It does not establish that the application opened the
document or completed a print job.

OpenMaker uses the user's file type selection, falling back to the registered
extension class when there is no selection. It passes the class and file
separately so that opening the Windows app chooser alone cannot count as a
successful handoff. Policy overrides and the user selection's hash are
not checked. Unknown handlers, unsupported events, wait or copy requests,
command arguments and network share paths are outside this implementation
([#92](https://github.com/OpenMaker-Dev/openmaker/issues/92)). OpenMaker
does not run a command line. File and Calculation sources, successful
printing, application launch and foreground behavior have not been
compared with FileMaker Pro. Other desktops and the server return error 3.

Send Mail (63) through the email client, with dialog, opens a new message
in the system's mail client on the desktop: a `mailto:` URL (RFC 6068,
`om_url::mailto`) with the To, CC, BCC, subject and message the step's
calculations give in the current record, for the user to look over and
send. OpenMaker uses the registered `mailto:` application. On Linux
it queries `xdg-mime` for the default handler of `x-scheme-handler/mailto`
and runs the command in its desktop entry. Using `xdg-open` could hide
a failed launch or fall back to a browser. On macOS it uses `open`.

On Windows it reads the user's explicit `mailto` choice and looks up
that class's open command. It passes the URL as one argument to a
desktop executable. A shell launch can report success even when only
the app chooser or account setup opened. Missing choices, DDE, delegated
activation ([#2257](https://github.com/OpenMaker-Dev/openmaker/issues/2257))
and commands without a single separate URL argument return error 3.
Machine-wide defaults and policy overrides are unverified.

OpenMaker waits up to 10 seconds for the handler to exit. It takes a
zero exit as confirmation of the handoff. This cannot establish that
the user sent the message. A nonzero exit or no answer in time gives
error 3. A client still running is left open, so a compose window can
still appear after the step returned 3.

Address lists split at returns, semicolons and commas outside a quoted
local part (`"Sales, West"@example.org` stays one address). FileMaker Pro
hands the message to the email client too; a URL is OpenMaker's means,
which cannot carry the rest, so through the email client these fail with
3: no dialog (sending unseen), and a URL longer than 32,000 characters
(OpenMaker's limit), no registered mail client, and a client that refuses
the message or cannot be started.

Send Mail by SMTP sends the message itself, on the desktop and on
OpenMaker Server (`om_url::send_smtp`), with the step's SMTP options
(script-steps.md 12.3): the sender's name and address, Reply-To, the
server and port, Encryption (none; SSL, TLS from the start; TLS,
STARTTLS) and Authentication (none; plain password, AUTH PLAIN or else
LOGIN; CRAM-MD5), the calculations evaluated in the current record. An
empty port is 25: Claris documents 25 as the
[SMTP Options](https://help.claris.com/en/pro-help/content/smtp-options.html)
dialog's default, and that an empty calculated port means it is
OpenMaker's reading. A stored option calculation that does not decode is
3. TLS checks the server's certificate against the webpki roots, as
Insert from URL does. For a certificate it cannot verify, Claris
documents ([Send Mail](https://help.claris.com/en/pro-help/content/send-mail.html))
that FileMaker Pro offers to connect anyway or cancel, that with error
capture on the step behaves as if the server were unavailable, and that
a server-side script behaves as if the user cancelled. OpenMaker offers
no choice: the desktop answers as with error capture on, 1502 (which
code FileMaker gives is unmeasured), and OpenMaker Server 1. With
Encryption none a plain password goes in clear, as the step says.

Esc, Cmd-. and a closing window end the session on the desktop (1), and
the script's time limit and abort on the server. Either shuts the
connection where it is, during the message's body too, unless the
message's final `.` is already sent. From then on the server's answer to
it is the step's result, and the step waits up to ten minutes for it, RFC
5321's timeout for that reply, as a shorter wait could report a message
the server took as unsent and a retry send it twice. No answer by then,
or a closed connection, is 1506 with the message possibly sent. A
deadline already passed when the `.` would be committed withholds it; one
passing after the commit, even before the `.` is written, does not. On
OpenMaker Server a script that ends past its time limit reports 1 unless
an earlier error stands, as any script that runs past it does, also when
its last step was a Send Mail the server took. The result is given before
QUIT's reply. Connecting, each other reply, each
write and the TLS handshake have a minute each, every socket read and
write within it. The system resolver has no limit of its own here, so a
lookup that does not answer holds its session until the resolver gives
up.

The message is plain text in UTF-8. A non-ASCII name or subject becomes
RFC 2047 encoded words of at most 76 characters a line, and the body is
base64 unless it is ASCII without NUL in short lines. BCC addresses go in
the envelope only. One recipient the server refuses stops the message
for all before DATA (FileMaker's behavior is unmeasured). Addresses must
be RFC 5321 mailboxes in ASCII (an address literal an IPv4 or IPv6
address). The client names itself to the server by its address
(`EHLO [address]`), not by the computer's name. The server's replies are
parsed strictly (one code per reply, CRLF lines without CR or NUL inside),
and a reply already received before the command it would answer is
refused, the message's final `.` withheld for it; one still in transit
then cannot be told from the answer. Its reply to a login is reported by
its code only, since a server may echo what it was sent.

The codes are FileMaker's SMTP codes matched by their names, OpenMaker's
reading ([#89](https://github.com/OpenMaker-Dev/openmaker/issues/89)):
- 1501: the server refused the user name or password (535).
- 1502: no connection, the greeting refused one, or (desktop) a
  certificate TLS cannot verify.
- 1503: TLS failed, or the server offers no STARTTLS for TLS.
- 1504: the server asks for encryption first: 538, or a 530 that names
  TLS or encryption. A plain connection whose server lists STARTTLS and
  no usable AUTH is read as one too [I].
- 1505: none of the mechanisms the step's authentication can use is
  offered, or the server finds it too weak (534).
- 1507: another login failure, or a login the server wants (530) and the
  step does not make.
- 1506: the server refused the sender, a recipient or the message, did
  not answer in time, or ended the session; also a message whose end was
  sent and never confirmed, which may have been sent.
How FileMaker composes its message, and which code it gives for which
reply, were not compared.

Either way these fail with 3
([#89](https://github.com/OpenMaker-Dev/openmaker/issues/89)):
- OAuth;
- attachments;
- one email per record;
- addresses collected across a found set of more than one record;
- an address with characters beyond ASCII (no SMTPUTF8);
- a stored option or attachment list OpenMaker cannot read;
- an address whose quote does not end.
On OpenMaker Server the email client is 3, as a server has none.

The desktop host answers the Get selectors, layout-object attributes
and Design functions for other files as FileMaker Pro 26.0.3 does
(calc-functions.md 6.3, measured on local files in the isolated capture
copy with `tools/calc-oracle/runner.py --scripts`): window and machine
selectors from the desktop's usable area, focus and selection, find
requests, sort and open state, `ModifiedFields`, and layout objects in
screen points at every zoom and toolbar state. Battery `s33` settled the
server's focus, `ModifiedFields`, `RequestCount` and extended privilege
answers.

The desktop client uses the file's clock format for `Get ( CurrentTime )`
in text and script assignments. The local comparison used en-US for
both file and system. Afternoon times included PM and omitted zero
seconds. Other formats, client scripts on hosted files and mobile use
are inferred. Scripts running on OpenMaker Server still use elapsed
time ([#1517](https://github.com/OpenMaker-Dev/openmaker/issues/1517)).
Adding a number to CurrentTime or subtracting one from it keeps the
clock format, as measured for `+ 0`, `+ 1` and `- Seconds ( t )`.
With the number on the left, or for the time of a timestamp, the sum
is elapsed ([FileMaker comparison](re/calc-functions.md#614-currenttime-as-text)).
OpenMaker gives the clock reading its own time style, which displays as
a time of day. Not measured: the style also survives a chained sum
(`t + 1 + 1`) and `GetAsTime ( t )`, while sums with text or another
time and `Abs ( t )` stay elapsed, and so does a sum that leaves the
day (`24:00:00`, `-0:00:01`), whose clock form would read back as
another time.

Insert Current Date, Insert Current Time, Insert Current User Name,
Insert Text and Insert Calculated Result resolve a
[variable repetition](https://github.com/OpenMaker-Dev/openmaker/issues/1824)
before evaluating the value to insert. For `$v[$i]`, the target stores
the name in text slot 32 and the calculation in slot 10. Pasting step
text or XML with repetition position 32 writes the calculation at 10.
This mapping follows [local Pro runs](re/script-runtime.md#136-variables-s03-u11-in-part).
An older stored step with repetition 0 and a calculation only at 32
keeps those bytes as unclassified data. It returns error 5 and leaves
the variable untouched. A calculated index that truncates to zero or
below gives 102. Insert Text and Insert Calculated Result gave this
error for zero and negative one in Pro. Other nonpositive cases, XML
import in Pro, hosted files and mobile are unverified.

Get File Exists, Get File Size, Open Data File, Write to Data File,
Read from Data File and Get Data File Position use the same slot 10
for a [calculated variable repetition](https://github.com/OpenMaker-Dev/openmaker/issues/1827).
A missing or empty calculation or a result of `?` gives error 5.
For zero and negative indices, Write to Data File gives 3 and the
other five steps give 102. A failed source leaves the file unchanged.
When a target index fails, the variable stays unchanged but a successful
read has already advanced the file position. Open Data File leaves the
file open. Its ID is available in `Get ( OpenDataFileInfo )`.

For field repetitions, all six data file steps truncate the calculated
index toward zero. If the result is positive, they use its low 16 bits.
For example,
[65537 selects repetition 1](https://github.com/OpenMaker-Dev/openmaker/issues/1846)
and 65538.7 selects repetition 2. With three repetitions, 65539 selects
the third. **A read can replace the first value and a write can
export it.** A positive multiple of 65536 selects no repetition.
OpenMaker infers this rule for any repetition count from local
FileMaker Pro trials with three repetitions. Variable indices keep
their full range.

The desktop allows a wrapped index to select an existing repetition
on global Text data fields. In Browse mode on a local file, it also
allows [stored Text, stored Number and global Number](https://github.com/OpenMaker-Dev/openmaker/issues/1851)
data fields on the layout's table occurrence. For other fields,
including [global calculations](https://github.com/OpenMaker-Dev/openmaker/issues/1854)
and summaries, the desktop returns 3 if wrapping would redirect the
operation to an existing value.

Write to Data File evaluates a [field repetition](https://github.com/OpenMaker-Dev/openmaker/issues/1835)
after the file ID. Fixed 2 and a calculation of 2 in slot 10 both
export the second value. A missing, empty or invalid (`?`) calculation
or a positive index that selects no repetition supplies empty data.
Append line feed still writes LF. An index that truncates to zero
or below gives 3 and writes nothing.

Get File Exists, Get File Size, Open Data File, Get Data File Position
and Read from Data File [replace the selected field repetition](https://github.com/OpenMaker-Dev/openmaker/issues/1840).
For a 12-byte file, Get File Size replaces 11 with 12.
An absent, empty or invalid index calculation gives 111, as does a
positive integer that selects no repetition after wrapping. An index
error leaves the field unchanged. The file stays open after Open Data
File and a successful read still advances the position. The desktop
refuses non-global related targets.

When the calculated index truncates to zero or is
[negative](https://github.com/OpenMaker-Dev/openmaker/issues/1842),
the five result steps give 102 on a closed record. In local Browse
mode, [a pending edit on an existing record](https://github.com/OpenMaker-Dev/openmaker/issues/1853)
changes the error to 408 for Text and Number data fields on the
layout's occurrence. Editing a different stored field counts, even
for a global target. Set Field on a global alone leaves the record
closed. OpenMaker counts direct assignments to the record's stored
fields and pending typing on the current record, including
[typing in a later repetition](https://github.com/OpenMaker-Dev/openmaker/issues/1862).
An assignment through a self-join alone does not count, even if it
reaches the same record. The trials with a different edited field
covered Read and Get File Exists after Set Field. Applying that result
to the other three steps, keyboard input and global Text targets is
inferred. Typing into a global field was not tested.

Starting a script from OpenMaker's Scripts menu leaves the editor.
Whether FileMaker Pro's Scripts menu does the same is unmeasured.
If an [editor is still active](https://github.com/OpenMaker-Dev/openmaker/issues/1865),
OpenMaker keeps the error and leaves the text alone. In FileMaker Pro
an AppleScript call started a script with the editor still active
after Insert Text entered 7. Get File Exists at -1 or 0 appended 1
there and returned 0. The specified Number field stayed empty.

Without a [calculation schema](https://github.com/OpenMaker-Dev/openmaker/issues/1841),
the desktop knows a field's name but cannot tell how many repetitions
it has. The desktop checks the index before wrapping. For any later
repetition, [including 2³² and above](https://github.com/OpenMaker-Dev/openmaker/issues/1844),
Write to Data File returns 3 before writing any bytes, including LF.
The five result steps return 3 after the operation and leave the field
unchanged. This is an OpenMaker safeguard.

The [comparison](re/script-runtime.md#136-variables-s03-u11-in-part)
used local files, UTF-8 and Text and Number data fields. On the five result
steps, OpenMaker looks up the target field and evaluates its index
after the operation succeeds. A missing field then gives 102.
This order for missing fields and competing errors is inferred, as
is the order of the argument and index expressions on the five result
steps. On the four file information steps, empty, invalid (`?`) and
slot-32-only index cases are inferred. Other field types, other
encodings, hosted execution, mobile and XML import in Pro are unverified.

Insert File, Insert from URL and Execute FileMaker Data API use
calculation slot 10 for a [variable result](https://github.com/OpenMaker-Dev/openmaker/issues/1829).
A missing index calculation, an empty result or `?` gives 5. An index
that truncates to zero or below gives 102. A URL or Data API request
expression can change the index variable without changing the target
already chosen. The expression runs even when the index is missing.
As a precaution, OpenMaker skips the host call on an invalid index.
The local Pro trials did not establish whether Pro began the operation
in that case.

OpenMaker infers slot 10 for Trigger Claris Connect Flow. For that
step and other generic host results, an invalid variable index stops
the step before it evaluates the arguments. An unknown storage location
for a calculated variable index gives error 3. Host support, including
the [Data API](https://github.com/OpenMaker-Dev/openmaker/issues/94),
is separate. The comparison used Select and local files. Remote
requests, XML import in Pro and mobile are unverified.

For these other results, when the Target parameter lists calculation
slot 10, the runtime resolves a field repetition before calling the host.
An unindexed field with no slot uses repetition 1. A stored calculation
that fails or gives a value outside 1 through 4,294,967,295 after
truncation gives 102. When the desktop can address a field only by
name, it stops the script as unsupported (3) for a later repetition.
These field rules are OpenMaker safeguards, unmeasured in Pro.

Go to Related Record's "Table by Calculation" (FileMaker Pro 26.1: step
flag `0x400` with the occurrence's name in calculation slot 8,
script-steps.md 12.4) goes to the occurrence that name gives, found as
calculations find one, then as the step does with a stored occurrence; a
name no occurrence of the file has is 106. The step text shows the
calculation in place of a quoted occurrence name. The 106, the text and the
layout choices kept as they are stored for other steps are OpenMaker's,
since no step FileMaker Pro 26.1.1 wrote has been read
([#352](https://github.com/OpenMaker-Dev/openmaker/issues/352)). The Script
Workspace's options do not offer the choice yet, and keep a stored one as it
is, with no table picker. As for every Go to Related Record step, OpenMaker
Server shows the records on the stored layout or the related table's first
([#481](https://github.com/OpenMaker-Dev/openmaker/issues/481)), and the step
text does not show a layout chosen by calculation
([#482](https://github.com/OpenMaker-Dev/openmaker/issues/482)).

Desktop scripts have portal rows, a script's own write rules, real windows
and OnWindowTransaction, as FileMaker Server's engine answered them
(script-runtime.md 13.24-13.27, batteries `s35-*`):
- Go to Portal Row, Go to Object, Delete Portal Row, Set Field into the
  active row (or a new related record), and `Get` of the active row; a
  parent's related edits commit and revert with it.
  Go to Portal Row keeps the active portal. With none active it uses
  the [first portal in stacking order](https://github.com/OpenMaker-Dev/openmaker/issues/1867),
  visiting children before the next object. On a local invoice with
  prices 33 and 7, selecting row 2 and setting the price to 11 gave
  11 and 7 with the found-set portal first, and 33 and 11 with the
  price portal first. Both matched FileMaker Pro. OpenMaker includes
  hidden objects and inactive panels in this search. That choice is
  inferred. See the [layout tests](re/script-runtime.md#1324-portal-rows-s35-portals).

  In a [found-set portal](https://github.com/OpenMaker-Dev/openmaker/issues/1873)
  on a saved record in Browse, Go to Portal Row makes the requested
  record current. With Select on, the script selects the whole row.
  With Select off, the script activates a field. During a pause, the
  desktop gives [keyboard focus](https://github.com/OpenMaker-Dev/openmaker/issues/1879)
  to an editable text box on the current row when its record ID and
  position match the current record. This covers the first repetition
  of a field on the layout's own occurrence. Continue passes the typed
  text to the script for Commit or Revert. FileMaker Pro activated a
  field in the local comparison. Typing during a pause is unmeasured.
  Next and Previous count from the current record. Selecting it leaves an
  edit open. A number outside the found set returns 101 and keeps the
  selection. Moving to another record commits pending edits. In the
  local comparison, a refusing OnRecordCommit returned 20 and cleared
  the whole-row selection, leaving the edit open.

  [Go to Record](https://github.com/OpenMaker-Dev/openmaker/issues/1881)
  moves an active found-set row to the new current record. A whole-row
  selection stays a whole-row selection. With a field active, the script
  keeps that field and its repetition. In the local comparison both clients
  kept a field active. The exact field and repetition are inferred.
  In a related portal the row number stays the same.

  Go to Record and Commit Records skip
  [OnRecordCommit](https://github.com/OpenMaker-Dev/openmaker/issues/1883)
  when they stage changes in a script transaction. Field exit triggers
  still run. Outside a transaction a refusing OnRecordCommit can block
  the move with error 20. See the [local comparison](re/script-runtime.md#1310-transactions-u9-s05-s07).
  OpenMaker still runs OnRecordCommit on a modified record when Go to
  Portal Row changes records or a separate record session commits.
  Those cases, field exit triggers, hosted files and mobile are inferred.
  After Commit Records inside the transaction, a
  [field reference](https://github.com/OpenMaker-Dev/openmaker/issues/1889)
  reads the staged value, as in FileMaker Pro. In the window that opened
  the transaction, the script's other calculations read it too,
  including unstored calculations and summaries over the record, and so
  does a return to the record later in the transaction. Only the field
  reference was compared with FileMaker; the rest is inferred.
  For existing records, another window's calculations read the saved
  values until Commit Transaction, as FileMaker keeps a transaction to its window
  (script-runtime.md 8.5; inferred). That holds for a change the other
  window itself made, which [joins the transaction](https://github.com/OpenMaker-Dev/openmaker/issues/282).
  Record pages differ: every window's Browse display shows
  [the staged values](https://github.com/OpenMaker-Dev/openmaker/issues/2014).
  For existing records, a page computes [unstored calculations and summaries](https://github.com/OpenMaker-Dev/openmaker/issues/2015)
  over staged values in the window that opened the transaction and
  saved values in another window, as that window's script calculations
  do. When [Import Records updates an existing record](https://github.com/OpenMaker-Dev/openmaker/issues/2423),
  those calculations and SQL queries use the imported values with any
  later edits or clears applied. A page reads records
  [created in the transaction](https://github.com/OpenMaker-Dev/openmaker/issues/2376)
  from the transaction, including new imports. In any window whose
  found set includes them, they show their unstored calculations and
  count toward summaries even when offscreen. Page calculations on a new
  record use its staged match fields to find
  [related records](https://github.com/OpenMaker-Dev/openmaker/issues/2425)
  before commit.
  This Browse behavior is inferred and has not been measured in FileMaker Pro.
  For an existing record edited in that transaction, a script's
  [indexed `ExecuteSQL` query](https://github.com/OpenMaker-Dev/openmaker/issues/2382)
  checks the staged value in the window that opened the transaction,
  just as a scan does. In every window of the file, both script and
  page queries include [new records](https://github.com/OpenMaker-Dev/openmaker/issues/2396)
  and skip [deleted records](https://github.com/OpenMaker-Dev/openmaker/issues/2387)
  in the script transaction. A script's SQL scan gets its own list when
  a transaction adds or removes records. Portal navigation still uses
  the original table list to rebuild a relationship, so inserting a file
  in a new portal row leaves the next creation row available.
  A page query sees the additions and deletions even when it reads
  another table before the window has displayed it. A new record in an
  ordinary record session stays in its own window. These query results
  are unmeasured in FileMaker Pro.
  Until Commit Transaction, an existing record's
  [stored calculations](https://github.com/OpenMaker-Dev/openmaker/issues/2007)
  keep their stored values, and its related sets follow its stored match
  fields.

  Two differences remain in the portal trial. OpenMaker kept the field
  active on [Open Transaction](https://github.com/OpenMaker-Dev/openmaker/issues/1884),
  where FileMaker Pro cleared it. On returning to an edited record,
  [RecordOpenState](https://github.com/OpenMaker-Dev/openmaker/issues/1885)
  gave 0 in OpenMaker and 2 in FileMaker Pro.

  OpenMaker checks the record at the requested position again after
  triggers run. A replacement returns 101. Calculations reuse the
  current record when its position matches the selected row. Otherwise
  they look up the position without rechecking the selected record's ID
  [after a peer moves rows](https://github.com/OpenMaker-Dev/openmaker/issues/1882).
  The step uses found-set order and starts at row 1 even if the portal
  specifies a [sort, filter or later initial row](https://github.com/OpenMaker-Dev/openmaker/issues/1880).
  Those choices, retaining a field across moves, hosted files and
  mobile are inferred. On a new record or outside Browse the step
  still uses Go to Record. In a transaction,
  [deleting row 1 of 2](https://github.com/OpenMaker-Dev/openmaker/issues/1877)
  left row 1 active in FileMaker Pro and cleared the row in OpenMaker.
  Rollback restored both records and made record 2 current in both clients.

  In a related portal with a known order, Set Field and Delete Portal
  Row check a numbered position before acting. Both keep the
  old number and return 101 if the position has disappeared
  ([write](https://github.com/OpenMaker-Dev/openmaker/issues/1749),
  [delete](https://github.com/OpenMaker-Dev/openmaker/issues/1754))
  or the selected record has moved or been replaced
  ([write](https://github.com/OpenMaker-Dev/openmaker/issues/1752),
  [delete](https://github.com/OpenMaker-Dev/openmaker/issues/1769)).
  This also protects a [blank creation row](https://github.com/OpenMaker-Dev/openmaker/issues/1772)
  and a [draft](https://github.com/OpenMaker-Dev/openmaker/issues/1773).
  Once Set Field starts a draft on the blank row, further assignments
  and deletion target [that draft](https://github.com/OpenMaker-Dev/openmaker/issues/1778).
  Go to Object on the [same portal](https://github.com/OpenMaker-Dev/openmaker/issues/1777)
  and [Go to Field or Go to Object on one of its fields](https://github.com/OpenMaker-Dev/openmaker/issues/1771)
  find the saved record, draft or blank row at its new position.
  If the field's exit trigger starts a draft on the blank row, the
  move follows that draft. If the trigger also
  [commits it](https://github.com/OpenMaker-Dev/openmaker/issues/1785),
  the move finds the saved record by its assigned ID. If the row
  disappears or the trigger reverts the draft, the move and a
  following Set Field both return 101 if the trigger stays on the
  same parent and layout without redirecting focus.
  Go to Portal Row can explicitly select a replacement. If it chooses
  the blank row and the exit trigger starts a draft there, it follows
  the new blank row with or without Select. That blank-row case is
  unmeasured in FileMaker Pro. For a discarded draft, see
  [portal focus between desktop scripts](#portal-focus-between-desktop-scripts).
- If a numbered row in a related portal
  [disappears](https://github.com/OpenMaker-Dev/openmaker/issues/1753)
  or [now shows a different record](https://github.com/OpenMaker-Dev/openmaker/issues/1782),
  a direct field reference gives `?` with calculation error 3, not
  empty (see [Desktop buttons in portal rows](#desktop-buttons-in-portal-rows)).
  Go to Related Record from the current record reports the stale
  position with its own error, 101, and stays on the source layout.
  Explicitly choosing the position again selects its new occupant.
  A focused editor follows its record or the blank creation row by
  identity. With no active row or a valid blank creation row, the
  step still opens the first match if there is one. "Match all
  records in current found set" ignores the active row. The concurrent
  cases are OpenMaker safety choices, unmeasured in FileMaker Pro.
- If OnObjectExit [refuses a move into a portal](https://github.com/OpenMaker-Dev/openmaker/issues/1710),
  Go to Field returns 20. The original field keeps its caret or
  selection even when the destination requests Select/perform.
  Insert Text without Select inserts at the caret or replaces the
  selected text. This was measured on a local Number field in
  FileMaker Pro 26.1.1. Other field types are inferred.
- [Close Popover](https://github.com/OpenMaker-Dev/openmaker/issues/1807)
  runs OnObjectExit on an unchanged portal field even when another
  row has an edit. Only unsaved input in the focused cell adds
  OnObjectValidate and OnObjectSave before exit. The same rule applies
  to later repetitions. FileMaker Pro was checked on a
  [local Number field](re/layout-model.md#53-object-type-catalog-wire-layoutobjecttype)
  using Insert Text. OpenMaker still reports a missing field for
  [Insert Text without a target in a portal](https://github.com/OpenMaker-Dev/openmaker/issues/2150).
  The trigger order with keyboard input, other field types, later
  repetitions and hosted files is inferred.
- Insert Text reads its [literal from slot 0](https://github.com/OpenMaker-Dev/openmaker/issues/1712).
  With only slot 1 present, the insert uses empty text. This can
  clear a field or variable with Select on. The script workspace
  shows and edits slot 0 and preserves any slot 1 data. The display
  is inferred from FileMaker's XML export and the local script runs.
  OpenMaker treats the extra text in slot 1 as unclassified data.
  With that data present, design analysis reports incomplete references
  and button placement refuses the step.
- A step into a field of a portal row gives that row's control the
  keyboard: its edit box, or its pop-up menu with the list closed (also
  after Go to Field [Select/perform]), as FileMaker Pro 26 leaves the
  Assets starter's Used By menu (#866). What Pro does with keys typed
  into the closed pop-up menu then was not measured. Go to Object brings
  the tab panel holding its object to the front, and a tab panel it names,
  as Pro does (#903). [Go to Field](https://github.com/OpenMaker-Dev/openmaker/issues/1685)
  brings the editor's tab panel forward when it enters a portal field
  or a [field of the layout's own table](https://github.com/OpenMaker-Dev/openmaker/issues/1687),
  with or without Select/perform (inferred without it for a portal).
  If [an exit trigger changes layouts](https://github.com/OpenMaker-Dev/openmaker/issues/1688)
  before Go to Field enters a portal, OpenMaker looks for the field
  on the new layout. An empty layout gives error 102. A duplicate
  layout brings the portal's panel forward and enters its first row.
  These cases matched FileMaker Pro. Matching by occurrence and field
  when object IDs are reused is inferred. If the step already chose
  a related record or draft, changing layouts still gives 101.
  OpenMaker stops the script with error 3 if the move has only an
  object ID from the old layout or if the new layout shows the field
  outside a matching portal. These refusals are unmeasured in FileMaker Pro.
  In Browse, Go to Field selects a [calendar date](https://github.com/OpenMaker-Dev/openmaker/issues/1702)
  of the layout's own table when it enters the field. The script sees
  the selection before the editor is drawn. The trials used calendars
  without icons and Select/perform off. The same result with an icon
  or Select/perform on is inferred. The selection belongs to that field.
  A later move to an edit box does not carry it over (inferred).
  [Set Selection](https://github.com/OpenMaker-Dev/openmaker/issues/1691)
  also reveals a field of the layout's own table and selects the
  requested text when the editor gets focus. With a named field, or
  with no field while a field of the layout's own table has the focus
  in its first repetition, it keeps the range inside the field's text,
  as Pro does ([#1695](https://github.com/OpenMaker-Dev/openmaker/issues/1695)).
  With no field while the focus is in a portal row or a later
  repetition, the step leaves the selection as it is and returns 0, as
  before. A field whose value cannot be read returns the read's error,
  not 5, and leaves the focus, the selection and the tab panels as
  they were.
  An end past the text stops at its last character, and a start past
  it puts the insertion point after the text. In an empty field the
  step returns 5 with the insertion point at 1. The field still takes
  the focus, as [script-runtime.md 13.24](re/script-runtime.md#1324-portal-rows-s35-portals)
  reports for the range 1 through 2; the other ranges did not record it. A start of 0 puts
  the insertion point after the requested end, a rule inferred from
  one trial (0 through 2 gave 3). A negative start counts as 1
  (unmeasured). Characters are counted as Unicode scalar values, as
  the editor counts them; Pro's unit is unmeasured. Whether an empty
  field's options affect error 5, and what Insert Text does after
  the selection is read, were not measured.
  In Browse, Go to Next Field and Go to Previous Field follow the
  layout's stored field order on the visible panels. For tab and slide
  controls, both steps use the window's selection. Without a valid
  selection they use the default panel, then the saved current panel,
  then the first panel in child order, as Browse does. This
  [initial choice](https://github.com/OpenMaker-Dev/openmaker/issues/2348)
  is inferred.
  A parent field can sit between two columns of a portal. Moving past the portal's last
  column goes to its first column on the next row, including the
  creation row. Previous reverses the route. At the end of the rows,
  the step resumes the layout's order. These moves leave the selected
  tab in front ([script-runtime.md 13.24](re/script-runtime.md#1324-portal-rows-s35-portals)).
  A scripted move to a checkbox, radio button or pop-up menu waits
  for the portal to finish refreshing. The earlier editor can keep
  focus during that wait. This timing is inferred.
  Without stored positions OpenMaker uses field positions on the
  visible panels, top to bottom and left to right (inferred). Other
  modes still use field positions across panels. The steps do not
  evaluate Hide Object When or visit buttons. Duplicate editors, a
  field that cannot be entered, and exits that change panels are
  unverified. Traversal through a portal of the layout's own occurrence
  or with an unreadable sort or filter returns error 3.
  OpenMaker waits for exit triggers to allow a move by Go to Field
  or Set Selection. It also reveals the panel when Go to Portal Row enters
  a field and brings nested tabs forward together. The trigger timing,
  nested tabs and Go to Portal Row are inferred. Slide panels stay as
  they are (unmeasured). Go to Object on a portal leaves no
  visible focus, where Pro focuses the portal as a whole ([#259](https://github.com/OpenMaker-Dev/openmaker/issues/259)).
- Set Field fails on the rules checked at entry, only for fields validated
  Always. Typing into a global and Set Field By Name into one work.
  Set Field By Name returns 102 without writing if its calculated target
  flag is clear, even with a saved field-name formula
  ([script-steps.md 5.1](re/script-steps.md#51-selected-schemas-in-prose)).
  OpenMaker skips both formulas and applies the same refusal if an inline
  field is present. These two details are unverified. Editing the target
  formula sets or clears the flag. Editing only the value leaves it alone.
- Set Field keeps a color alone or a point size alone on new text of the
  current record's Text field, and the commit stores it as a
  calculation's result is stored. Insert Calculated Result puts such
  text in at the insertion point or over the selection, the field's own
  text keeping its colors and sizes, and writes the result the same way
  ([#2389](https://github.com/OpenMaker-Dev/openmaker/issues/2389)).
  Other styles, the field's own text included, an insert that keeps
  stored text in formatting its value does not carry exactly (a color's
  alpha), and styled text into a global, a related field or portal row
  (even its own value), a non-Text field (a container among them) or
  inside a script's transaction, return 3 with the field unchanged
  ([record-writes.md](record-writes.md),
  [#1990](https://github.com/OpenMaker-Dev/openmaker/issues/1990),
  [#2390](https://github.com/OpenMaker-Dev/openmaker/issues/2390);
  inferred, FileMaker is unmeasured). Before the commit a script reads
  that text with its styles. A stored Text calculation or auto-entered
  Text formula the commit computes from it, and styled text an
  auto-entered value replaces at the commit, return 3 instead; the
  refusal is conservative, covering results with no styles too
  ([#2391](https://github.com/OpenMaker-Dev/openmaker/issues/2391);
  FileMaker is unmeasured).
- In a desktop script calculation, a direct reference to a record's
  stored Text field fails with error 3 if OpenMaker cannot decode its
  text. An absent cell is still empty. Once the window replaces every
  unreadable repetition of a field, the next step can read the new
  value before Commit Records. Revert restores the stored bytes and
  the refusal. A separate refusal from a pending calculation still
  applies.
  Set Field, Set Field By Name and Insert Calculated Result refuse to
  write a field from such a read, even if the formula handles the error.
  Replace Field Contents by calculation stops at that record. Earlier
  replacements stay committed. The refusal covers all repetitions of the
  field. If Set Variable, Let or an insert assigns a variable after
  such a read in the same step, OpenMaker remembers the failure for
  that variable repetition, even for an empty result. A later step
  that reads it, directly or through a copy, gets the same protection.
  A fresh assignment without a failed read clears it for that repetition
  alone ([#2332](https://github.com/OpenMaker-Dev/openmaker/issues/2332)).
  A desktop script also remembers the failure with a calculated
  parameter or an Exit Script result. The protection applies when a
  step reads Get ( ScriptParameter ) or Get ( ScriptResult ). If the
  script exits without a result, the caller keeps its previous result
  and any failure that went with it. A new result replaces both
  ([#2342](https://github.com/OpenMaker-Dev/openmaker/issues/2342)).
  Perform Script on Server, with or without a callback, refuses a
  parameter from a failed read with error 3 before sending it. The
  client cannot tell whether a result received from the server came
  from a failed read there.
  This is OpenMaker's safeguard
  ([#2291](https://github.com/OpenMaker-Dev/openmaker/issues/2291)).
  FileMaker Pro's behavior on these bytes is unmeasured.
- New Window opens an OS window with its own layout, found set, mode and
  record; Select Window and Close Window work by name.
- If a script leaves an edit before the desktop loads the record's page,
  Close Window, File > Close and Quit (including the root window's close
  box) still save that window's edit by record ID. If the layout is still
  loading, the command waits for its triggers. The same check applies to
  a move that saves first, Commit and Revert. While a command waits,
  OpenMaker ignores later moves, Refresh and Commit. A user close can
  replace a waiting move or Commit. A close taken over by a trigger
  stops instead. Repeating the same close keeps its pending commit.
  Revert cancels a close in either order, even if Quit has started saving
  another window. If that job prevents Revert, both commands stop and
  the edit stays pending. The job that interrupted Revert cannot then
  close that file with Close File or quit with Exit Application. If
  Quit was running another file's OnWindowClose, that trigger's Close
  File also stops. Both files stay open and the trigger runs only once
  ([#1902](https://github.com/OpenMaker-Dev/openmaker/issues/1902)).
  A separate File > Close on the other file can still finish.
  A veto or a refused save stops the close. A failed layout read, a
  new layout request (even a reload), a different current record or
  a script busy when the layout arrives cancels the waiting command.
  The wait is an OpenMaker safeguard, unmeasured in FileMaker Pro
  ([#207](https://github.com/OpenMaker-Dev/openmaker/issues/207)).
- If OpenMaker's data worker stops during a script, the desktop cancels
  the script, queued jobs and any close in progress. It keeps edits
  already shown in each window. After dismissing the alert, the user
  can [quit with clean records](https://github.com/OpenMaker-Dev/openmaker/issues/2307)
  without running close triggers. If a record needs saving, the window
  stays open and the alert returns. The desktop cannot tell whether a
  save in progress reached storage. Keep a copy of the changes before
  restarting OpenMaker and checking the record.
- While a connected window still holds a script edit for a different
  record, the user's Close Window, File > Close and Quit commands stop.
  This includes a close waiting for the layout or for a close or commit
  trigger. The alert names the window, layout and record ID. Return to
  that record on the original layout to save or revert the edit
  ([#1900](https://github.com/OpenMaker-Dev/openmaker/issues/1900)).
  When any of these commands raises the alert, it also cancels an
  earlier Close Window still waiting for its trigger or for the script
  to finish. Returning to the edited record and resuming the trigger
  cannot restart that close. A later Close File or Exit Application
  step starts a separate close and can run the close triggers again.
  This safeguard is unmeasured in FileMaker Pro
  ([#1908](https://github.com/OpenMaker-Dev/openmaker/issues/1908)).
  If the record is unreachable, choose **Discard Changes** in the close
  alert to revert just that record's edit. This also removes an unsaved
  new record. **Keep Changes** is the default (Return or Escape). Neither
  choice resumes the close. Try closing again after the discard succeeds.
  While a script runs or pauses, or a save or recovery needs attention,
  finish that work first. A changed edit needs fresh confirmation and a
  refused discard keeps the edit. This is an OpenMaker safeguard,
  unmeasured in FileMaker Pro
  ([#1907](https://github.com/OpenMaker-Dev/openmaker/issues/1907)).
- Before the Close Window script step switches windows, commits a
  record or closes a card, it checks the target window and all its
  cards. A [layout draft or a layout save in progress](https://github.com/OpenMaker-Dev/openmaker/issues/978)
  in any of them gives error 3. The desktop checks at the time of the
  step, so this includes changes made while a script was paused.
  The script receives the result even when another file's window
  is in front and has lost its connection.

  The step also returns 3 if the desktop left a hidden record edit out
  of the script's copy of any of those windows. Both checks apply to
  the current window, a named window and the last window of a file.
  At the start of a new run, the worker also checks windows in other
  files. If either copy of a window marks an edit as hidden, the
  worker takes the desktop's copy before a script in that file can
  update or close the window
  ([#1916](https://github.com/OpenMaker-Dev/openmaker/issues/1916)).
  A change during the run can still leave the hidden edit check out
  of date.
  This is an OpenMaker safeguard, unmeasured in FileMaker Pro
  ([#1912](https://github.com/OpenMaker-Dev/openmaker/issues/1912)).
- A script that starts without the hidden edit can still read and
  navigate. The desktop keeps the edit and the related field buffers
  for both records
  ([#1905](https://github.com/OpenMaker-Dev/openmaker/issues/1905)).
  While the edit is missing from the script's copy of the window,
  OpenMaker refuses competing record edits with error 3. This includes
  setting stored fields and portal values, creating, duplicating or
  deleting records, Import Records, Relookup Field Contents and Replace
  Field Contents. Find requests and direct assignments to global
  fields do not need the record's edit. Commit Records and Revert
  Record cannot settle the hidden edit. Even if the script returns to
  the original record or freezes the window, it must receive the edit
  from the desktop before it can change it
  ([#1910](https://github.com/OpenMaker-Dev/openmaker/issues/1910)).
  When typing requires the provider to prepare an edit, the desktop
  checks for a pending edit on another layout or record before sending
  the request and again when the reply arrives. If the two edits
  conflict, it keeps the pending script edit and refuses the typed input. Choose
  **Discard Input** to clear the refused text, then return to the
  original record to save or revert its changes
  ([#1906](https://github.com/OpenMaker-Dev/openmaker/issues/1906)).
  This check does not run when the window holds a new record or
  the provider accepts input without preparation.
  These are OpenMaker behaviors, unmeasured in FileMaker Pro.
- [Allow Formatting Bar](https://github.com/OpenMaker-Dev/openmaker/issues/93)
  controls whether the current window can show the bar. Off hides it
  and disables the View menu item and layout bar toggle. On restores
  the user's choice. A new window inherits the permission and can then
  change it independently. `Get ( AllowFormattingBarState )` reads the
  permission. This was measured in local Browse mode on macOS
  ([13.25](re/script-runtime.md#1325-windows-s35-windows)). Other
  modes and hosted files are inferred. The formatting controls on
  the bar itself still do not style text.
- New Window's Card style opens a card over its parent window's layout
  area (dimmed, and taking no input until the card closes; other windows
  stay usable), and Dialog a window in front that blocks every other one;
  closing either returns to its parent or opener, and closing a parent
  closes its card first (script-runtime.md, Window styles). Floating
  Document and unmapped styles stop the script with a message.
- OnWindowTransaction runs after the script that committed, with
  FileMaker's JSON.

Show Custom Dialog's "Close after (seconds)" (FileMaker Pro 26.1, numeric
slot 6 and calculation slot 13, script-steps.md 12.4) closes the desktop's
dialog by itself once the time is up, as no button: `Get ( LastMessageChoice )`
is 0, as Claris documents, and no input is stored. A time that is not a
positive number leaves the dialog to the user (OpenMaker's choice). No step
FileMaker Pro 26.1.1 wrote has been read
([#348](https://github.com/OpenMaker-Dev/openmaker/issues/348)), so the
Boolean's byte width is unknown: the Script Workspace's options show the
option and its seconds as stored and take no input, and pasting the step as
FileMaker XML refuses the option, whose XML shape is not recorded.

Root-file layouts backed by a readable related hosted table can edit existing
records. Browse and Set Field write their ordinary stored text, number, date,
time, timestamp and container fields, a container's data going to the owning
file's library (record-writes.md, Limits). Set Field and Browse also write
each repetition of such a text, number, date, time or timestamp field that
repeats, up to the 255th, as on a local table: Browse enters a later
repetition by its cell, and the owning file checks and writes it with the
record. A container's later repetitions are not written, as on a local
table; nor is a field whose later repetition's cell is another field's id,
as a malformed file can make it. The
owning provider supplies field rules, auto-entry, custom functions, stored
calculations, version checks, locks, commit and verified readback. The root
layout and script remain the caller's context, and returned calculations and
related caches refresh through the owning route. A refused or unverifiable
save reports the owning file and retains the GUI draft for correction/revert.
When the owning table's field rules are supported, New Record and Duplicate
Record (Records menu, toolbar and script steps) create the record with the
same owning engine: the owner issues the record id, enters its auto-entry
values and stores the ordinary scalar values; the new record joins the
caller window's found set and becomes current, as a local creation does.
Duplicate Record copies a container reference too: the copy's reference is
counted in the owning file's library, as a local duplicate counts it in its
own. Inside a script's transaction the reference is the owning file's part
of it, as the copy is: Commit Transaction keeps it and Revert Transaction
gives it back. A copy that fails gives its references back; one whose answer is lost
counts as given back, so that no later transaction's revert gives it back
again. When the owner did not apply it, or the connection was lost in
between, the member keeps one reference too many: its data is kept longer,
never lost. Its auto-entered values are copied as the window's duplicate copies them
([#473](https://github.com/OpenMaker-Dev/openmaker/issues/473)). A script's transaction includes these layouts and commits all or
none: Commit Transaction prepares every file before any record data goes, and
a refusal in any file reverts every file's part; only a connection lost, or a
host refusing a later file, after an earlier file's commit leaves that earlier
file committed (record-writes.md, "A script's transaction across files").
A script's Delete Record inside one is held there too; the user's own edits
and deletions on such a layout while the script is paused are refused
([#411](https://github.com/OpenMaker-Dev/openmaker/issues/411)), except that
a save holding a related record's edits, and the Records menu's New Record
and Duplicate Record, are held in the transaction (record-writes.md, "A
script's transaction across files"); refused too is the
user's typing into a later repetition there when its save would enter a
script's open transaction; the draft is kept.
The layout's related records in other tables, of this file or of a related
file, are edited in Browse and written by a script (Set Field into a related
field, a portal row's creation, Delete Portal Row) as on a layout of this
file's table: each goes to the file that owns it
([#43](https://github.com/OpenMaker-Dev/openmaker/issues/43)). Insert into
the container of such a related record of another file's table can fail
with 3 there outside a transaction
([#957](https://github.com/OpenMaker-Dev/openmaker/issues/957)).
Import Records on such a layout imports into its table through the owning
file, as that file's own Import Records would, and a new row's record joins
the window's found set. The layout is none of the owning file's, so an
auto-entry reading `Get ( LayoutNumber )` has no number there and refuses the
row, as for the owning file's other writes from this file. Inside a script's
transaction each row is refused (3) before anything is written, so Import
Records counts every row as skipped and adds none (729), for now
([#933](https://github.com/OpenMaker-Dev/openmaker/issues/933)). A global of
another file's table, set by Set Field from any layout or typed on such a
layout, is that file's session value (record-writes.md, "A related file's
globals"). The owning file
is reached through its data source's paths, on its own host
(desktop-files.md); native FileMaker acceptance is unmeasured.

Go to List of Records reads record IDs from calculation slot 7
(script-steps.md 12.2). On the desktop, a move in the same window waits
for field and record triggers and commits pending edits before replacing
the found set, even on the current layout. If a trigger vetoes the move
or validation fails, the step returns the error and leaves the edits
available for correction
([#2305](https://github.com/OpenMaker-Dev/openmaker/issues/2305)).
FileMaker Pro's handling of pending edits here is unmeasured. Show in
new window (`0x20000`) opens a window with the step's name, bounds and
style first, as Go to Related Record does.

OpenMaker Server uses the step's name and opens the window once its
layout and records have been resolved. When no listed IDs match, Go to
List of Records returns 101. In the same window it applies the destination
layout and clears the found set. With Show in new window it keeps the
opener and its found set. Go to Related Record with Show in
new window returns error 3 while a record is open. Committing can change
the join result, so the script must commit or revert explicitly before
using this option. FileMaker behavior for these options is unmeasured.

OpenMaker Server allows up to 256 windows per script session. It checks
a 128 MiB budget for found sets, sort orders, Find state, window names and
active portal names. Opening a window checks the prepared state's retained
capacity before committing the opener's record. An active window can
grow during ordinary script operations and is checked again before it is
parked. FileMaker Server's window limits are unmeasured.

Fixes from a review of import data safety:
- Each imported row is checked once with the import's own auto-enter and
  validation options, and neither the import's commit nor Commit
  Transaction re-plans it.
- Imports and exports stop at a script's abort or time limit, and an
  aborted import writes nothing.
- Commits and grouped exports are linear: a 20,000-row import takes
  0.73 s, and a 4,000-record grouped export 42 ms.
- The desktop imports through a write path of its own, with every field
  type and repetition.
- Matching ignores case and compares numbers by value (oracle x04).
- A non-repeating field reads its value in every repetition's validation
  (script-runtime.md 13.22).
- A panic holding the store rolls back and leaves the file usable.

Performance fixes from the maintainer's agent (#3-#6): indexed SQL lookups,
value-list sorts, unmatched import rows, typed `UniqueValues`.

Design, layout object and Get functions answer as FileMaker Server's
engine does (calc-functions.md 5.8 and 6, batteries `s30`-`s32`). The
desktop and server-script hosts both replay:
- 4,199 Design-function answers over seven files;
- 324 `GetLayoutObjectAttribute` answers.

On the desktop and in OpenMaker Go, `GetLayoutObjectAttribute` for
`isFrontTabPanel` and `isFrontPanel` uses the window's selection for
that control on the current layout. This applies to scripts, field
calculations and hide conditions. Before the first paint or without
a valid selection, it uses the default panel, then the saved current
panel, then the first panel in child order, as Browse does. Only the
control's own panels count
([desktop-client.md](desktop-client.md#browse-mode)). The
window keeps explicit choices by layout when navigating away and
back. Changing the selection expires cached session results. These
client rules are inferred. Server calculations still check the saved
current panel first.

`GetLayoutObjectAttribute`, `Get ( ActiveLayoutObjectName )`, and
`FieldNames` and `FieldIDs` with an empty layout name read the layout
the window shows by its id, so a layout that shares its name with
another answers for itself. A host without a window id reads the first
listed layout of that name. Another open file has no window layout
there, so `FieldNames ( other file ; "" )` lists nothing. How FileMaker
treats layouts with the same name, and an empty layout name for another
file, is unmeasured.

All 140 Get selectors were measured on the server across 19 script
states and in file context, where every Design function but
`DatabaseNames` answers empty. calc-functions.md 6 holds the host matrix:
the desktop, server and file-context answer for each selector. Catalogs
follow their stored display order, and layout objects with ids from 128
on keep their names, labels, calculations and triggers.

Server scripts open files only beneath their folders' handles
(`om-server` `scripts/host/files.rs`):
- Each name is walked with `openat` and `O_NOFOLLOW`, so any symbolic link
  is refused, and the file opened is the file checked.
- Exports write a new file and rename it over the name, so a hard link's
  other names keep their contents.
- Imports refuse files with more than one link (error 100).
- Session temporary folders are created 0700 and used only when they are
  real folders owned by the server's user.

Every import reader is bounded against hostile sources and returns its
format's error (708, 718 or 730) instead of panicking. The limits cover
file size, parsed memory, columns, worksheet references, zip entries and
inflation, XML depth and entities, and dBase headers, and are
OpenMaker's choices (script-steps.md, "Implementation notes
(import/export)"). A fuzz test feeds truncated and mutated copies of
every fixture through every reader.

Server scripts read container data from the hosted file's library:
- `GetAsText` shows the file name, and `VerifyContainer` checks the stored
  MD5; ExecuteSQL returns the file name.
- A script's commit keeps the library's reference counts: deleted records
  release their data, and copies take a reference, in the same saved
  commit.

Validation in the shared planner covers every rule, with FileMaker's
codes and timing (script-runtime.md 13.21, 291 engine runs):
- Rules checked on entry fail Set Field itself, and only for fields
  validated Always: maximum characters 511, numeric 502, 4-digit year
  500, time 501, range 503, value list 506.
- They read the value as given, then the spelling the server stores (a
  date, time or timestamp in the file's format). The commit's planner
  repeats the entry checks on that stored text; a field-based value
  list is looked up only by Set Field (and again at commit only for an
  import), and the commit's other rules, such as a validation
  calculation (507), are checked independently. When the entry checks
  and list lookup refuse only the stored spelling, the field keeps the
  given text if it reads as the same date, time or timestamp and has
  the same index keys (`13:30` for `13:30:00`, `01/02/2026` for
  `1/2/2026`). Otherwise the stored spelling's refusal is Set Field's,
  and the field keeps its value: `1/2/26` under a six-character limit
  is 511, since the value index keys no two-digit year, and so is the
  number 60 set into a Time field with a five-character limit, whose
  text would read as 60 hours
  ([#2002](https://github.com/OpenMaker-Dev/openmaker/issues/2002);
  OpenMaker's choice, FileMaker is unmeasured).
- Existing value is Commit's 505.
- Text with character styles set or inserted into a record's field, a
  container field included, is 3, since the server's writes store text
  alone; a global keeps the styled value for the session, and Insert
  Calculated Result without Select appends it to the global's own
  styled text, with or without a current record
  ([#1990](https://github.com/OpenMaker-Dev/openmaker/issues/1990),
  [#2389](https://github.com/OpenMaker-Dev/openmaker/issues/2389)).

Replace Field Contents (91) visits the found records in order and applies
Set Field's checks to each replacement (script-runtime.md, "Steps"). The
first failure stops the step. Earlier replacements stay written or staged
in the open transaction, subject to that transaction's error handling.
The server visits repeated record IDs once, in first-seen order, for
serial numbering and writes. It locks each record before computing its
replacement and uses the starting portal row only where that row exists.
If a row fails, the server drops that row's draft. The step restores the
original cursor and keeps its portal row if the row still exists.
Outside a transaction it releases the failed draft's lock. Inside one,
the transaction keeps its earlier staged changes and locks until it ends.
On the desktop the failed record stays current, and a change that failed
its commit stays uncommitted. An abort stops the server's step before the
next row is replaced. The server skips the confirmation dialog.

Both clients refuse Entry Options' serials, updating the next serial
value, and Skip auto-enter options with error 3 before changing records
([#500](https://github.com/OpenMaker-Dev/openmaker/issues/500)). A serial
run outside 0 through `i128::MAX` returns 3 before replacing a row and,
on the desktop, before confirmation. The server also refuses container,
global and related fields and Find mode (3), and calculation and summary
fields (201). FileMaker's behavior with repeated IDs, portal rows, these
server refusals, and mid-step lock or validation failures is unmeasured.
FileMaker leaves the active record uncommitted (Claris). The desktop
commits it before checking the serial run. The server supports one open
record and refuses the step (3)
when that record is new or edited, leaving the draft available to
calculations and to Commit or Revert Record
([#513](https://github.com/OpenMaker-Dev/openmaker/issues/513)).

Server Find mode:
- An unstored calculation with all-empty references reads empty, on the
  desktop too.
- A find without criteria (400) returns to Browse.
- Perform Quick Find (150) searches the window's layout by the
  desktop's rules ([Quick Find](desktop-client.md#quick-find)), among
  all the table's records, reading dates in the file's date order as
  the server's other finds do. A word that a Quick Find field of another
  occurrence would be searched for fails with 3, as a related find
  criterion does on the server
  ([#101](https://github.com/OpenMaker-Dev/openmaker/issues/101)). What
  FileMaker Server does is not measured.
- Find Matching Records (155), here and on the desktop, finds the records
  whose field holds the current record's whole value: `=` for an empty
  value, else `==` and the value, a text value's find operators taken
  literally (`om_data::found::matching_criterion`), so `a*b` finds only
  `a*b`. This request is OpenMaker's reading of Claris's description; the
  one FileMaker builds is not captured. On the server a number is written
  out in full with `.` (`1000000000`, not `1.0E+9`) and a time or
  timestamp with its seconds, so the criterion is that second, not the
  whole minute. The server's criteria compare whole seconds: a record
  holding a fraction of a second within it is found too (`9:05:00` finds
  `9:05:00.250`), and a value with a fraction of a second fails with 3,
  as no criterion holds it. A number is matched by its index key, which
  keeps 200 digits as FileMaker's does (query-program.md 7.3), so numbers
  whose keys are equal (the same sign, count of integer digits and first
  200 digits) match each other; whether FileMaker then compares the
  stored values is not measured. From Find mode the
  server switches to Browse first, as
  Claris documents, and reads the record current when Find mode was
  entered (inferred: FileMaker's record after Find mode is not measured).
  A field of another occurrence, a global and a summary field fail with 3
  on the server.
- Globals read their value with no current record, and sessions start
  from the file's stored globals.
- A criterion longer than 10,000 characters cannot be read (3), on the
  desktop too. This limit is OpenMaker's choice; FileMaker's is not
  measured. It bounds what one criterion costs (`om_query::criteria`).
- A find checks the script's abort and time limit at every record it
  tests and between batches of its index finders (one per word of a
  criterion).

The desktop keeps a script's global values for the session over the
stored ones, as Claris documents for hosted files.

ExecuteSQL builds cross products row by row behind WHERE, under a memory
budget (256 MiB by default; past it, error 2). A statement nested more
than 500 levels deep (about 100 parentheses, 24 to 44 subqueries or a
chain of 485 operators) is a syntax error, OpenMaker's limit, so that
hostile text cannot overflow a script thread's stack (execute-sql.md,
"Implementation notes (om-sql)").

Import Records, Export Records and Save Records as Excel (`om-transfer`)
run in server scripts and the desktop client. Formats: tab- and
comma-separated, merge, HTML table, FMPXMLRESULT, Excel `.xlsx` and
dBase, and for imports Excel 97-2004 `.xls` too.
- Exports cover related fields, repetitions, group-by summaries, every
  export character set and FileMaker's line endings and quoting.
- On the desktop, Export Records and Save Records as Excel evaluate
  unstored fields (including related fields) and summary inputs with a
  copy of the running script's `$` and `$$` variables. Calculations share
  that copy during the export. Assignments to it do not change the
  script's variables. FileMaker Pro's behavior here is unmeasured.
  Server scripts have a [separate limitation](https://github.com/OpenMaker-Dev/openmaker/issues/1999).
- Without grouping, ordinary summary columns show each record's values,
  read in one pass over the found set (`om_data::summary::Summary::values`).
  The total or count repeats on every row. A running summary shows the
  result so far and can restart at each sorted break. A fraction uses
  the found set's total, or the group's total when subtotaled by a
  sorted break field. For an empty source value, an ordinary fraction
  shows 0 on the first record of a sorted found set. A subtotaled
  fraction shows 0 on the first record of each sorted group. Other
  empty values stay blank.
  This matches FileMaker Server 26.0.3's x05 exports.
- An ungrouped export can also include a [summary by a break field](https://github.com/OpenMaker-Dev/openmaker/issues/195).
  For example, a total by Company stays blank when the records are
  unsorted or Company is in the sort order. Sorted by Name alone, it
  shows the grand total on every row. This matches FileMaker Server
  26.0.3's x05 tab exports. Other formats follow the same rule by
  inference. FileMaker Pro's behavior here is unmeasured.
- In a grouped export a summary without a break field shows the grand
  summary on the first row only. Running totals and counts cover every
  group, even when the running values restart. A fraction of a nonzero
  total is 1, including a subtotaled fraction, whether its break field
  is in the sort or missing from it. These rules match FileMaker Server
  26.0.3's x05 results. Grouped exports with restart or subtotal remain
  unmeasured in FileMaker Pro.
- If the [requested group field is missing from the sort](https://github.com/OpenMaker-Dev/openmaker/issues/194),
  the export omits columns summarized by it. With no remaining groups,
  each record gets a row. An unsorted found set keeps the grand summaries
  on the first row only. A different sort gives each record its own
  summary values. These cases match FileMaker Server 26.0.3's x05 tab
  exports. Mixed matching and missing group fields and other formats
  follow the same rule by inference. FileMaker Pro's behavior with a
  missing group field is unmeasured.
- A group's summary its values cannot give (the sample standard
  deviation of a group with one value) is `?` in that group only, written
  as FileMaker Server writes it: nothing in tab, an unquoted empty field
  in comma-separated text, a `COL` without `DATA` in FMPXMLRESULT, `?` in
  HTML and a text cell `?` in Excel (script-steps.md, Exports). Without
  groups the same summary is empty on every row, as FileMaker Pro 26.0.3
  wrote it in Excel. Unmeasured and OpenMaker's inference: merge files
  (as comma), dBase (empty), the grand summary of a grouped export (`?`),
  a calculation field whose value is `?` (as a summary), and a `?` among a
  field's repetitions or related values in FMPXMLRESULT (an empty `DATA`,
  so the values after it keep their places).
- Imports cover every action, mapping by position or name, field names
  rows, and auto-enter and validation through `om_data::rules`. A row
  whose rule OpenMaker does not support checking (a value list it cannot
  key, #571) ends the import with 3 rather than being skipped (729):
  OpenMaker Server then imports none of its rows; the desktop keeps the
  rows it committed before it (outside a transaction, where each row is
  committed as it is imported). A row's other errors, 3 among them (a
  record changed meanwhile, a lookup it cannot read), skip that row.
- Stored specs decode and re-encode byte for byte.
- On FileMaker Server: export probes match byte for byte, except
  Shift-JIS, Big-5 and EUC-KR and `.xlsx` time cells; 49 of 51 import
  probes match (script-steps.md, "Implementation notes (import/export)").
- Server paths are limited to the Documents and per-session temporary
  folders, and Save Records as Excel returns 3 there, as on FileMaker
  Server. Server scripts run the data file steps in the same folders;
  a session's data files close when its script ends or is aborted
  (script-steps.md, Paths on OpenMaker Server).
  On Windows, use `file:` or `filewin:` with the path from
  `Get ( DocumentsPath )` or `Get ( TemporaryPath )`. Relative names
  use the session's temporary folder. Its volume must support persistent
  access lists. The server refuses links, including junctions and cloud
  placeholders marked as reparse points. It also refuses UNC paths,
  streams and device names. A hard-linked file cannot be opened for
  reading or editing. An export can replace its name without changing
  the other links. Use the folder spelling returned by Get. Matching
  the root after the drive letter is case-sensitive. A rename, including
  publication of an export, requires listing each ancestor from the
  volume root. An inaccessible ancestor or a mounted folder can prevent
  it. These Windows rules have not been compared with FileMaker Server.
- The desktop shows FileMaker's export, import mapping and summary
  dialogs. The export dialog's Save as shows the step's first stored path
  this machine reads (another platform's line is skipped), or the file's
  name with the type's extension. It takes a native absolute path, which it
  passes on in FileMaker's form (on macOS `/Macintosh HD/...`), a path
  relative to Documents, or a path list line; the line it showed, left as
  it was or with only its type changed, is passed on as it is.
- In Browse mode, File > Import Records > File opens a source chooser
  before the shared import mapping dialog. Enter a native absolute path
  or a path relative to Documents, choose TSV, CSV or XLSX explicitly,
  then choose the text character set or one-based worksheet number.
  Mapping supports adding, updating the found set in order, and updating
  matching records with separate match keys and imported columns. The
  current window's file, table and found set own the import. Pending edits
  pass through the normal commit/veto boundary before source selection;
  canceling either dialog imports no rows. Provider refusals and row
  validation errors use the existing script error/summary path.
  This chooser does not offer folder, ODBC, FileMaker, legacy XLS, named
  ranges, new-table creation, custom delimiters or remembered per-file
  options. Other stored script profiles retain their existing reader paths.
- Step path lists are read as FileMaker stores them: a binary stream, not
  text. This also fixes paths in the data-file steps and Export Field
  Contents.

A review's five server-script bugs are fixed, each with a test that
reproduced it:
- Every edit is checked against the privileges of the step making it.
- A commit counts only once the hosted file is saved. A failed save puts
  memory back and gives the script an error: 809 disk full, 810 read-only,
  otherwise 800. These codes are OpenMaker's choice, since FileMaker's are
  not observed.
- Validation applies to every repetition, as FileMaker Server's engine
  answered (script-runtime.md 13.20).
- Script sessions reload the schema after a Manage Database save.
- ExecuteSQL, finds and sorts stop when a script is aborted, and shutdown
  waits robustly.

Duplicate Record now takes its own reference to container data, so
clearing either copy no longer deletes the other's data.

The desktop client runs OnLayoutEnter's script before OnRecordLoad's, as
FileMaker's engine does. The client and server share one summary module
(`om_data::summary`) for every kind. ExecuteSQL summary columns summarize
the whole table without a WHERE and the records the WHERE leaves otherwise.
In a join only the first table's conditions count (execute-sql.md 8.1).
On the desktop, ExecuteSQL and ExecuteSQLe in a script use the script's
`$` and `$$` variables for calculated columns and summary inputs. If a
calculated column changes a variable, the next summary reads the new
value. This behavior is inferred and unmeasured in FileMaker Pro.

Finds on unstored calculations are evaluated record
by record over the candidates, on the client and in server scripts. Summary
fields are never criteria (error 201), and Set Field into a global in Find
mode sets its value (script-runtime.md 13.19). An unstored calculation whose
referenced fields are all empty reads empty, as in FileMaker.

The runtime replays 256 of 258 probe runs of FileMaker Server's script
engine exactly (`crates/om-scripts/tests/oracle.rs`; the other 2 need the
FileMaker Server sample's own file triggers). Collation matches FileMaker
for Han and Hangul in Chinese, Korean, Japanese and English files and for
every named sort locale but Catalog, Vietnamese and Japanese kana; lone
surrogates behave as FileMaker's UTF-16 units. The container analysis
functions (`GetHeight`, `GetWidth`, `GetThumbnail`,
`GetContainerAttribute`, `ReadQRCode`, `GetTextFromPDF`, ...) match the
engine. PDF data is read in a separate worker process (#566), on the
desktop and on OpenMaker Server alike, because the PDF decoder has no size
limit of its own: the worker may allocate 256 MiB beyond its input (its
allocator then refuses and it stops), it is killed after 15 s (a page
size) or 30 s (a page or the text), its answer is size-checked (a page's
pixels, at most 64 MiB of text), and at most two run at once. A worker
that stops, is killed or answers badly counts as a PDF that does not read
(`?`, or 0 for `GetWidth`). Without a worker (see development.md) these
functions fail with error 3; nothing reads the PDF in the program itself.
A legitimate PDF whose first page needs more than the budget does not
read either. Server scripts evaluate unstored calculations and every summary
kind, and FileMaker's ~1 GiB script stack guard (error 2) is in place.

File metadata (file-metadata.md) is decoded once (`om_data::meta`,
`om_calc::Locale::from_record`, `om_layout::triggers`) for every host: the
desktop client uses the file's locale, every relationship operator and
sort, every summary kind, file triggers and layout/object trigger records,
and answers the Design functions it can from the schema; script ids are
FileMaker's serial ids.

A local desktop window can evaluate a repeating global Date key for a
whole-field aggregate such as `List ( Related::Label )`. This lets a
calculated date range follow a change of week. See the
[FileMaker comparison](re/calc-values.md#implementation-notes-client-calculations).
The way OpenMaker obtains the related rows is inferred.

- The window evaluates the key's repetitions in order on private copies
  of both variable scopes. Each repetition sees the previous one's
  assignments. The caller keeps its own values. The window requests a
  pending layout before answering a panel test. The lookup does not
  reuse a related set computed under another date, panel or script.
- This applies to one equality relationship in the same file. One source
  field is a global Date calculation with 2 to 255 repetitions in its own
  occurrence. It must use a variable. OpenMaker accepts a limited set of
  calendar and logic operations, ordinary globals, the current date,
  layout name, repetition number, a literal `isFrontTabPanel` query and
  `Evaluate` of a `Quote` result. The other keys have a single value.
  The destination keys and sort fields must be stored, non-global
  fields. There is no summary or value-list sort.
- The window requires access to every record and the fields it uses.
  Missing data waits for the provider. Unavailable rows, failed key
  evaluations and scans over 4,096 target records fail the lookup.
  OpenMaker also limits this path to 16 predicates, 16 sort fields and
  512 visited expression nodes. These are local limits.
- Ordinary field references, portal membership, writes, server and
  mobile calculations, and hosted files still use their existing
  relationship reads. The window does not apply this rule over draft
  overlays or in a script transaction. FileMaker's handling of drafts,
  variable side effects, and the exact order of evaluation are unmeasured.

Open items:

- Value core: `Sin(1529)` follows a glibc near-tie (glibc's code is not
  reused: LGPL); Japanese kana sort order details, Catalog and Vietnamese
  residuals, Persian index keys; FileMaker's per-session font-name
  spelling; Live Text (Apple Vision) and HEIC in container analysis.
- Functions:
  - Desktop Get: the privilege selectors answer the file's privilege set,
    but LayoutAccess and RecordAccess ignore its layout entries and
    per-table rules ([#182](https://github.com/OpenMaker-Dev/openmaker/issues/182));
    while a report page is drawn, PageNumber, RecordNumber and RecordID
    answer that page and its record; GetLayoutObjectAttribute gives no
    live page's `source` or `content` (layout-model.md 9.6); the desktop
    area is read on X11 only. Still unmeasured: the hosted-only selectors,
    Shift for `ActiveModifierKeys`, and `isActive` with the window in
    front.
  - Server: per-account privilege metadata is decoded; a set's layout
    entries and per-table rules (re/session-identity.md 2) are not applied
    to LayoutAccess and RecordAccess, and FileMaker Server's answers under
    them are unmeasured.
  - `FieldAnnotation` and `FieldDisplayNames` answer empty text, as for a
    field without them: no file read so far stores either, so their
    storage is unknown.
  - OpenMaker Server answers `GetAddonInfo`, `GetSensor`,
    `GetAVPlayerAttribute`, `Furigana`, `Location`, `LocationValues` and
    `RangeBeacons` as FileMaker Server's script engine answered them
    (calc-functions.md, s45 and s48): the add-on interface's version for
    any add-on name (error 3 for empty text); empty for a sensor the
    engine lists, whatever its case and options, and error 1208 for any
    other name; empty for any player attribute; Furigana's text unchanged
    whatever its option, the engine's answer without its reading
    dictionary; error 1208 for the three location functions, which
    `Evaluate` text fails to compile, also where the call is in a branch
    never taken: every name table OpenMaker Server compiles text against
    withholds them (a step's, a sort's read, ExecuteSQL, value lists and
    privilege formulas; `om_data::host::device::withhold_server_lacks`).
    A file the desktop opens locally, served by the same engine
    (`LocalHost`), keeps them in its privilege formulas and stored
    recalculation, as FileMaker Pro has them.
    Arguments not run get the same answers [I].
  - The desktop answers `Location` and `LocationValues` empty, as Claris
    documents FileMaker Pro, and `GetSensor` as the server's engine does
    [I] (`om_data::host::device`). `GetAddonInfo`, `GetAVPlayerAttribute`,
    `Furigana` and `RangeBeacons` still answer error 1225 there: FileMaker
    Pro's answers are unmeasured ([#79](https://github.com/OpenMaker-Dev/openmaker/issues/79)).
  - On OpenMaker Server an unstored calculation read outside a step's own
    evaluation (a sort's, say) answers these functions as the step does.
  - Record rules (auto-entry, validation, stored recalculation and record
    privilege formulas) still refuse a formula that calls `Location`,
    `LocationValues` or `RangeBeacons` while they are planned, on either
    side, as they refuse plug-in functions; a write that needs one is
    refused. `GetSensor` answers there as above.
  - Also open: AI (`GetEmbedding`, `GetTokenCount`) and the TextEncode
    transliteration table.
- Import and export:
  - Shift-JIS, Big-5 and EUC-KR differ for some letters, and `.xlsx`
    times match to about 15 digits.
  - Import Records with "Split repeating values into separate records"
    or into a new table fails with error 3 and imports nothing: the split
    is not reproduced (script-steps.md, Implementation notes
    (import/export)), and OpenMaker creates no table. How FileMaker stores
    a new-table import's target table is not observed.
  - FileMaker 26.1's "Preserve target field data if source field is
    empty" (import flag `0x40`) keeps a field an update's source leaves
    empty. Unmeasured on FileMaker and OpenMaker's inference: a value
    counts as empty repetition by repetition, a missing column counts as
    empty, and a record the import adds is written in full. Neither import
    dialog offers the option (FileMaker Pro 26.1's), but both keep it.
    With "Perform auto-enter options" on too, an update fails with error 3
    and imports nothing: a field left unwritten would no longer be kept
    from auto-entry, and which FileMaker applies first is unmeasured. An
    import with a flag past `0x40` fails with error 3 and imports nothing.
  - A stored XML import did not run on FileMaker Server (717), so XML
    imports are checked by round trip only.
  - Not probed: the layout data-formatting option, non-English files and
    Save Records as Excel's stored options.
  - An export order saved by FileMaker Pro 26.1.1 (one more byte, "Use
    field names as column names in first row", script-steps.md 12.4) is
    read and kept. With it on, comma-separated and Excel output start with
    a row of the field names, as merge files name them (quoted in CSV);
    other formats ignore it. Both are inferred from Claris's description;
    no 26.1.1 order has been read or run in FileMaker. Neither export
    dialog shows the option, and the orders OpenMaker makes are 26.0's.
  - The desktop writes a modification count of 0 in XML.
  - `.xls` imports (`om_transfer::import`, the `xls` reader) read BIFF8
    workbooks only, as an `.xlsx` sheet is read: numbers as the shortest
    decimal of their value, formulas as their cached results, dates as
    their serial numbers. How FileMaker spells an `.xls` number, and
    whether FileMaker Server imports `.xls` at all, are unmeasured.
    Excel 5.0/95 and encrypted workbooks fail with 730. File > Import
    Records does not offer `.xls` (its type menu is FileMaker Pro's);
    stored steps do.
  - An import reads its whole source and stages every row in one
    transaction; only the import limits bound its memory.
  - No `Import.log` (FileMaker Server writes none; FileMaker Pro's format
    is unknown).
  - dBase exports with more than 2,046 fields or records over 65,535
    bytes fail with error 3 and write no file, OpenMaker's choice where
    the header's 16-bit lengths would wrap. `.xlsx` exports past column
    `XFD` write invalid references. FileMaker's behavior past either
    limit is unknown.
- Steps: the step catalog is FileMaker Pro 26.1.1's (valid ids below 251).
  Its new steps 249 Replace Field Contents by Name and 250 Set Variable by
  Name ([#349](https://github.com/OpenMaker-Dev/openmaker/issues/349)) are
  editable in the Script Workspace. Step 250 takes the variable name
  from calculation slot 3. The step text, an unknown field name's
  error 102, an invalid variable name's error 5 and the evaluation
  order are inferred. On the desktop the unnamed id 248 fails with
  error 3 because FileMaker Pro 26.1.1's step table gives it no client.
  OpenMaker Server uses FileMaker Server 26.0.3's step table. Step
  ids from 248 on, including 249 and 250, fail there with error 4.
  Save a Copy as Add-on Package (96) fails there with error 3 without
  evaluating its options.
- [Replace Field Contents by Name](https://github.com/OpenMaker-Dev/openmaker/issues/1336)
  uses an inline field first, then the field name in calculation slot 1
  if enabled. Otherwise it replaces the active field throughout the
  found set, just like Replace Field Contents without a target. If
  either step needs the active field and none has focus, it returns
  5 and leaves the records alone. This was
  [measured on local Number fields](re/script-steps.md#124-filemaker-pro-2611-additions)
  with the dialog off. OpenMaker shows the effective target in the
  step line. Copying keeps an inactive name. Entering a name selects
  it in place of any inline field. The editor presentation, portal
  fields and hosted cases were not compared with FileMaker.
- Replace Field Contents and Replace Field Contents by Name: serial numbers
  with "Use Entry Options" (`[00 5, 03]`, the field's own serial settings)
  fail with error 3 before any record is written; the field's settings are
  not read there. Other serial numbers count up the initial value's last
  run of digits, keeping its width, on every host; one past an `i128` or
  below zero fails with error 3 (how FileMaker spells a negative serial
  is not measured).
- In Browse, text inserts with "Select entire contents" into a self-join's
  field use the active portal row or first related record, as Set Field
  does. The write commits with the current record. Partial insertion,
  implicit creation of a related record, and clipboard, index and last
  visited steps with explicit related record targets fail with error 3.
  For a field in another table, only Insert Calculated Result and
  Insert Text with Select can enter a portal row's Number (see
  [portal focus](#portal-focus-between-desktop-scripts)). Other inserts
  fail with error 3.
  The exception is a field entered on a saved portal row, in any
  table. Insert Text or Insert Calculated Result with no target, or
  naming that field, writes it through the same related editor
  ([#2150](https://github.com/OpenMaker-Dev/openmaker/issues/2150)).
  With Select it replaces the field's contents. Without Select the
  text goes in at the field's selection, or at the end when there is
  none. A saved Number 7 became 79 in FileMaker Pro 26.1.1, and the
  same is inferred for other types. An empty value, such as Insert
  Calculated Result with no calculation, is refused as on the
  selected row's editor: OpenMaker stops the script with error 3
  rather than erase the saved value or a selection in it. So is the
  invalid result of a calculation OpenMaker cannot read (one with no
  formula stream, or one that does not decode), whose text is `?`;
  literal text `?` is inserted as usual. On a row
  being created or the creation row, an insert with no target fails
  with error 3, and a named field follows the rules above. Other steps
  that take the active field when they have no target fail in a
  portal row's field with error 3, not 102 (field missing). Set Field,
  Insert Current Date, Time and User Name, the data file steps'
  results, the clipboard steps, Insert from Index, Relookup Field
  Contents and Sort Records by Field are among them. They leave the
  field unchanged, and error capture catches the 3 so the script goes
  on. A data file step still does its own work first, as for an index
  error above: Open Data File leaves the file open and Read from Data
  File advances the position before its result fails.
  Shared globals still address the session's value. The related insertion
  limits are OpenMaker's. FileMaker Pro 26.1.1 has not been compared for
  these cases ([#531](https://github.com/OpenMaker-Dev/openmaker/issues/531)).
- For Insert Calculated Result on a selected creation row in another
  table, see [the first related row](#aggregates-on-the-first-new-related-row).
- In Browse on a local file, Set Field can store calculated binary data
  such as a named Base64Decode result in the first repetition of an
  embedded container one relationship away in another table of that file.
  The active portal row or first related record takes the value, even if
  the layout omits the field. Commit and Revert include this change.
  A missing match gives 101 when creation is disabled and 3 when enabled.
  The step gives 200 if the layout disallows record changes or the account
  cannot view and edit every record of the target table. A view-only field
  gives 201 and a read-only file gives 6. The step gives 3 for external
  storage, later repetitions within the field's range, unsaved new records,
  self-joins, stored source references, text, hosted targets and script
  transactions. These limits are OpenMaker's. The combination of related
  record selection and container storage is inferred from
  [separate script probes](re/containers.md) and remains unverified in
  FileMaker Pro.
- If a script [deletes the parent record](https://github.com/OpenMaker-Dev/openmaker/issues/1309)
  before saving an attachment on a related row, OpenMaker releases
  the reference held by the discarded edit. A saved copy on a surviving
  row keeps its reference. If a lock blocks the deletion, the edit
  can still be saved. If you [delete the edited portal row](https://github.com/OpenMaker-Dev/openmaker/issues/1308)
  with Records > Delete Record and then revert, the row returns with
  its saved contents. OpenMaker releases the pending attachment's
  reference and keeps any saved copies. These cases are unmeasured in
  FileMaker Pro.
- On the desktop Replace Field Contents and Replace Field Contents by Name
  refuse with error 3 a field reached through a relationship from the
  layout's occurrence, a self-join's too, whose related records Set Field
  would write; they replaced the found set's own field instead. Inside a
  transaction this refusal and Use Entry Options' are the transaction's
  error, as other writes OpenMaker cannot make are (script-runtime.md
  8.4), where FileMaker would have written. Names given to Set Field By
  Name and Replace Field Contents by Name match without regard to case,
  as on the server.
- In server scripts Print Setup with neither Restore nor its dialog sets
  nothing and gives 0, as on the desktop. A restored setup gives 3, since
  it would configure PDF output OpenMaker Server cannot make yet: Save
  Records as PDF and Print are 3 there, as the report builder is part of
  the desktop client
  ([#104](https://github.com/OpenMaker-Dev/openmaker/issues/104)). With
  its dialog on, Print Setup gives 3 as well, since a server shows no
  dialog. FileMaker Server's answer is unmeasured in every one of these
  cases, the 0 included, and so is how long a restored setup lasts there.
- Sort Records and Sort Records by Field in server scripts refuse with 3
  a sort by a self join's field: another occurrence of the layout's table
  that a relationship leads to. FileMaker sorts it by its first related
  record's value (inferred from Claris and calc-values.md 12.1), and the
  summaries a sorted found set feeds would have to follow
  ([#610](https://github.com/OpenMaker-Dev/openmaker/issues/610)). Before,
  it sorted by the record's own value. Sort Records [Restore] run again
  on another layout is checked against that layout's occurrence, so a
  stored sort can be refused there. A found set's sort carried to another
  layout is not run again: its order stays, and summaries read its fields
  from the record itself, as do relationship sorts, on both hosts (#610).
  A sort entry whose field is in another table's occurrence that no
  relationship reaches from the layout's is left out, and the rest of the
  order applies, on both hosts and in relationship and Browse portal
  sorts (`om_data::host::unreachable_sort_field`), as Claris documents
  (script-steps.md 11.1.4). A Browse portal's remaining keys then order
  its related records before its filter, initial row and row count
  apply, so they can change which rows it shows [I]. A report
  portal takes a single key and keeps the relationship order only for a
  disconnected stored Date or Number; other disconnected keys refuse the
  report with 3 ([Portals](portable-pdf.md#portals)). The step gives 0,
  OpenMaker's reading of "ignored"; FileMaker's error then is unmeasured.
  The entry is judged once, when the sort runs, against the occurrence
  it sorts. The window keeps the order without the entries left out, on
  both hosts (on the desktop its found set and last sort order,
  `om_data::host::kept_sort_order`), and summaries' break fields, a
  grouped export and the layouts the found set is carried to use it: an
  entry left out stays out on a layout whose occurrence reaches its
  field, so that the found set is never grouped by a key that did not
  order it [I]
  ([#2120](https://github.com/OpenMaker-Dev/openmaker/issues/2120)). On
  the desktop, Sort Records without a stored order sorts by that kept
  order again, and the Sort Records dialog shows the stored order as it
  was accepted, the entry left out included [I]. OpenMaker Server's
  window also keeps the occurrence it was sorted on, and summaries' break
  fields and a grouped export's group keys read the order's entries
  through it, on any layout the found set is carried to: an entry the sort used is not
  left out later on a layout whose occurrence cannot reach it, and a
  related entry is read through the relationships from that occurrence,
  even where the new layout's occurrence reaches that table differently.
  The window keeps the occurrence the sort started from, not the keys it
  read: each read follows the relationships and values current then.
  While they are unchanged the groups follow the order the records are
  in. A peer's change to a join or a related value between the sort and
  the read can reach another related record or value, and a relationship
  removed since fails with 103. Leaving such an entry out of
  the groups instead would group the records by fewer keys than ordered
  them, so one group could gather records the order keeps apart. This is
  OpenMaker's choice, following the rule that an entry is judged once;
  what FileMaker does is unmeasured (script-steps.md 11.10)
  ([#2149](https://github.com/OpenMaker-Dev/openmaker/issues/2149)). An
  export reads the sort fields up to the last one it groups by this way,
  as group keys and as columns; its other columns read from the current
  layout's occurrence. Such a column of another occurrence of the
  window's table is read from the record itself, as on the layout sorted
  on, and keeps its repetitions. FMPXMLRESULT still names it with its
  occurrence (`Linked tasks::Status`), as any column of another
  occurrence than the layout's, so that an import matching names does
  not take it for the layout's own field [I]. The export matches a sort
  field to a group-by field only when both name the same occurrence, so
  after a layout change it does not group by an entry named through the
  earlier layout's occurrence, although summaries do
  ([#2196](https://github.com/OpenMaker-Dev/openmaker/issues/2196)). With
  every entry left out the records keep their order and the window counts
  as sorted, by no field, on both hosts: summaries have no break field
  but read the found set as sorted (a fraction of total is 0 on an empty
  first record), and on the desktop Sort Records without a stored order
  repeats that sort [I]. An
  entry that is reachable but fails (a path the sort cannot read, a value
  that cannot be read) still fails the sort, as do relationships that did
  not all decode, where a missing path does not show the tables unrelated
  ([#628](https://github.com/OpenMaker-Dev/openmaker/issues/628)). Sorts
  nested more than 16 deep inside one another, through related sort
  fields whose relationships sort by related fields, a finite chain as
  well as a loop, stop with 3. That ends a looping relationship sort,
  which overflowed the server's stack before. The bound is OpenMaker's;
  FileMaker's handling of a loop is unmeasured.
- In server scripts a relationship with a global match field matches by
  the session's value of each repetition: the one a step set, an empty
  one included, else the file's stored one (file-metadata.md 4.3,
  inferred, unmeasured on FileMaker Server;
  [#2103](https://github.com/OpenMaker-Dev/openmaker/issues/2103)).
  Stored values are read for repetitions 1 to 255; above, the server
  knows no cell id
  ([#2260](https://github.com/OpenMaker-Dev/openmaker/issues/2260)), so
  only a value a step set counts there. When the stored value of a
  repetition no step has set does not read as text (it does not decode,
  or has character styles), a hop that compares that global fails with 3
  before any record is compared, whatever the hop's other keys hold, even
  an empty key that would relate nothing. This over-refusal is
  OpenMaker's choice, unverified against FileMaker Server. A calculation
  still reads such a value as empty
  ([#2250](https://github.com/OpenMaker-Dev/openmaker/issues/2250)).
- Scripts: desktop steps still missing include the account steps
  ([#83](https://github.com/OpenMaker-Dev/openmaker/issues/83)) and the PDF
  steps other than Save Records as PDF
  ([#96](https://github.com/OpenMaker-Dev/openmaker/issues/96)). Set
  Web Viewer and Perform JavaScript in Web Viewer need a native web viewer
  (the `web-viewer` feature on Linux, macOS or Windows, in Browse in Form
  or List view, or in Table view in a part its Table View Properties
  include, layout-model.md 9.6). Without a live viewer the steps fail
  with 116. On macOS and Windows, a `data:text/html,` address that
  starts with literal markup after the comma keeps its hashes in the HTML
  when the viewer loads it (layout-model.md 9.6). The error codes for a
  page still loading (5), a missing or throwing function (5) and a viewer
  that is not shown (116) are inferred, not measured on FileMaker Pro. A page's
  `FileMaker.PerformScript` works in its main frame, and in a frame of the
  page's own origin through `parent.FileMaker`; another site's frame in the
  page cannot start a script (layout-model.md 9.6; FileMaker Pro's scope
  for frames is unmeasured). On the desktop:
  - Set Field two or more relationships away creates the far record under
    the first available stored record at each hop. FileMaker's s49 runs
    measured two hops with at most one middle record. A missing middle
    record gives 415 when creation through its relationship is off. When
    creation is on, FileMaker creates it too. OpenMaker stops the script
    as unsupported. It also stops if the middle record exists only as a
    pending draft, even with an explicit key
    ([#41](https://github.com/OpenMaker-Dev/openmaker/issues/41)).
    OpenMaker skips records pending deletion by base table and record ID.
    Set Field returns 415 when no candidate survives that check. If the
    selected parent is marked for deletion after the draft was made,
    Commit Records returns 415 and keeps both changes pending.
    Inside a script transaction, the dependency survives a successful
    Commit Records. Commit Transaction returns 415 and rolls back if
    the transaction would delete the parent while keeping the new child.
    A rollback discards transaction drafts in each window of the file
    that joined the transaction, including related edits and deletions.
    Ordinary drafts still on their original record and record sessions
    held apart keep their edits.
  - At creation, OpenMaker reads an unstored equality key in the source
    record's occurrence with the relationship evaluator. It copies a
    single nonempty, single-line text value into an ordinary text match
    field. CR, LF, U+2028 and U+2029 count as line breaks, as for
    [relationship matches](re/auto-entry.md#calculations-over-related-fields).
    Unsupported key shapes and failed reads refuse creation.
    Browse shows already-staged rows in a multi-hop portal, as script
    navigation does. A blank creation row still requires a direct
    relationship. FileMaker parity for these cases is unmeasured.
  - A running summary or
  fraction on a record outside the found set reads empty (unconfirmed);
  related-field criteria in server scripts; sorts by a value list of
  related values only, by one whose second field is in another table, or
  by a calculated or external list (a list sorted by its second field
  orders by it); desktop
  transactions validate at Commit Transaction (FileMaker Pro's timing
  unknown); Insert from URL
  verifies certificates even when a script turns that off (deliberate),
  refuses with 3 cURL options that could split the request (a method
  or header with CR or LF, framing headers that disagree with the body),
  which cURL would send, sends a variable named in its data (`-d @$var`)
  as its text in the file's formats, as `GetAsText` gives it (the text
  FileMaker sends for a number, date or time is unmeasured), refuses with
  3 one holding a container (what FileMaker sends is unmeasured), reads
  `@$v[2]` as repetition 2 and `"@$my file"` as the variable `$my file`
  (whether FileMaker takes either there is unmeasured), refuses with 3 any
  other reference (`@$v[$i]`, `@$v//x`), a file
  (`--data-urlencode n@file`) and data whose variables add more than
  256 MiB as sent (each use, percent-encoded for `--data-urlencode`), and
  a cancelled transfer keeps its connection
  until the server answers or the transfer's time limit passes (the step
  itself ends at once).
- Script Workspace does not save to FileMaker Server. It saves step edits
  through OpenMaker's authoring extension on OpenMaker Server or a file
  opened from this computer. On those hosts, it saves script catalog
  changes (create, rename, move, duplicate, delete and options) with
  FileMaker Pro's lock and upload sequence (scripts.md, "Saving scripts
  to a host"), then confirms the disk save through the extension and
  reads the catalog back (desktop-client.md, Script Workspace).
- Server: Go to Portal Row, Go to Object and Go to Next/Previous Field
  run as FileMaker Server's engine answered them (re/script-runtime.md
  13.24), and a step's direct reference to a portal's related field reads
  the active row's record (`GetNthRecord`, aggregates and field
  calculations read the related set from the parent; Go to Object on a
  button or text makes no object active; see that section's limits).
  Each script window keeps its own active portal row. On return to a
  parked window, the server clears the selection if the portal or row
  no longer exists. A new window starts with none. These window behaviors
  are unmeasured in FileMaker Server.
  Set Field into a related field, Delete Portal Row and portals that sort
  or filter their rows are still 3
  ([#100](https://github.com/OpenMaker-Dev/openmaker/issues/100)).
- Server Go to Field still focuses repetition 1 and returns 0 for a schema
  field with no object on the layout. An Insert without a target writes to
  that repetition. FileMaker Server returns 102 for the unshown field
  ([#575](https://github.com/OpenMaker-Dev/openmaker/issues/575)).
- Server: auto-enter calculations are not recomputed after a schema
  change (by design, as FileMaker). Schedules run (#11).
  - Account steps: Change Password sets the password of the account the
    session logged in with (found by its record key, so a rename does not
    redirect it), as FileMaker's `DoChangePassword` and `SetPassword` do
    (re/local-files.md 2.4), with their errors. A step with full access
    skips the set's checks. With its dialog, for [Guest] or for an
    account of another kind it fails with 3. It holds the account
    catalog's lock while it writes (310 when another user holds it,
    inferred), raises the catalog's modification count and tells the
    other clients. Reset Account Password and Enable Account change an
    account found by name, for a session with full access (else 9), in
    the same way; a name no account has gives 213 (inferred). Reset
    Account Password with "Expire password" gives 3 until a hosted login
    can set a new password
    ([#248](https://github.com/OpenMaker-Dev/openmaker/issues/248)), and
    Enable Account gives 3 for OAuth and Claris ID accounts and rather
    than make a [Full Access] account inactive. Delete Account removes an
    account and its entries in the account catalog's index; it gives 3
    for [Guest] and for [Full Access], OAuth and Claris ID accounts. The
    steps that rewrite an account (all but Delete Account) leave alone one
    whose stored checksum OpenMaker does not reproduce (3). Add Account and Re-Login fail with error 3
    ([#83](https://github.com/OpenMaker-Dev/openmaker/issues/83)).
    The Script Workspace reads Expire password and Deactivate from the
    step value. Older OpenMaker steps that stored the option only in flag
    `0x100` keep their stored bytes and show Off or Activate. Set the option
    again to store the intended choice ([#525](https://github.com/OpenMaker-Dev/openmaker/issues/525)).
  - The recompute after a schema change reads container inputs from the
    table's library, computes repeating calculations in each repetition,
    stores container results in the library as a server script's commit
    does, and answers Design functions as FileMaker Server's file context
    does (empty, but `DatabaseNames`). With "do not evaluate if all
    referenced fields are empty", which inputs count in a repetition above
    1 is OpenMaker's reading, and how FileMaker Server stores a recomputed
    container result is unmeasured. It still skips these, leaving their
    values as they were and logging the field: calculations of more than
    255 repetitions; a calculation reading a container result recomputed
    in the same change; plug-in functions and `Get` selectors that need a
    window, whose FileMaker Server answers there are unmeasured
    ([#385](https://github.com/OpenMaker-Dev/openmaker/issues/385)).
  - FileMaker Pro clients: op77 GetFileList (Home's host pages)
    and op89 CompareModCounts (reopening a cached file) are unsupported;
    an op13 with node state `00` (FileMaker Pro deleting a script) leaves
    an empty node (scripts.md, "Saving scripts to a host").
  - External container storage is not read (containers.md 8).
  - Unique and existing-value rules need a text field with a value index
    in English, System, Unicode standard, Unicode raw, the file's own
    language (0) when it is one of those and its locale record can be
    read, or a language FileMaker leaves untailored (record-writes.md).
    Field-backed value-list rules check their source in the same forms;
    a text source in a tailored language refuses the check with 3
    ([#571](https://github.com/OpenMaker-Dev/openmaker/issues/571)). Lists from another file, a calculation, related
    values or a second field still make the table read-only.
  - OpenMaker's own choices, not settled by the oracle: numeric forms
    beyond those tested, value-list dividers, ranges on text and date
    fields, and the year position for non-US date orders.
  - FileMaker enforced validation only in files it had generated itself,
  which points to bookkeeping of its own for validated fields. This
  matters if the server ever edits field definitions.
- SQL: summary columns ignore DISTINCT, and conditions with subqueries do
  not narrow their found set. FETCH and OFFSET cut a summary's found set
  to the result's records, and with a WHERE and an ORDER BY running
  summaries follow the ORDER BY. Both apply only to one ungrouped table
  whose columns and ORDER BY are plain reads, not to joins, CASE,
  subqueries or an ORDER BY on a summary. A running summary's order under
  ORDER BY with FETCH or OFFSET is inferred (execute-sql.md implementation
  notes). The memory budget makes a huge unfiltered product fail with
  error 2 where FileMaker would finish it.

## Show/Hide Menubar on the desktop

On macOS a script that runs [Show/Hide Menubar](https://github.com/OpenMaker-Dev/openmaker/issues/1715)
(166) continues without an alert. Show, Hide and Toggle leave the menu
bar unchanged and return 3 in `Get ( LastError )`, even with error capture
off. Linux follows the Mac behavior. Only a local script in Browse was
[compared with FileMaker Pro](re/script-runtime.md#44-error-capture-and-dialogs).
The silent error rule does not apply to a button's standalone step or to
Windows, where the step can change the menu bar.

## Enable Touch Keyboard on Windows

Enable Touch Keyboard (174) sets the current window's touch keyboard
setting to On or Off, or toggles it. `Get ( TouchKeyboardState )` returns
1 for On and 0 for Off. OpenMaker starts each file with the setting off.
New Window copies it, then each window keeps its own value. The setting
lasts across script runs.
Other desktop platforms still return error 3 for the step.

The [FileMaker Pro comparison](re/script-runtime.md#1325-windows-s35-windows)
used a Windows desktop without a touch screen. The initial value on a
touch device is unmeasured. The setting is independent
of whether a keyboard is visible. OpenMaker does not yet use it to show
or suppress the system keyboard when a user taps a field
([#2306](https://github.com/OpenMaker-Dev/openmaker/issues/2306)).

## Install Menu Set on the desktop

Install Menu Set (142) can select standard menus. They are already
displayed, with the account's menu restrictions still in effect. When
the step selects File Default, the provider reads the file's menu set
index at `[40, 1, 18]` (hex). Only the exact standard menu key `01 01`
allows the step to continue. The interpretation of this key and the
zero reference is inferred from the catalog and the Database Design
Report ([script-steps.md 4.1](re/script-steps.md#41-inline-references-in-mreserved)).

Custom sets, malformed references, an unreadable or missing default
when needed, and Use as file default still stop the script with error 3.
The step writes nothing to disk. OpenMaker Go shares this host decision.
Native Go and hosted behavior are unmeasured. Applying custom menus to
a file or layout remains open ([#57](https://github.com/OpenMaker-Dev/openmaker/issues/57)).

Script Workspace displays the two built-in choices as `[File Default]`
and `[Standard FileMaker Menus]`. Pasting either label as step text
writes its explicit menu key (0 or 1). For a new step or a pasted
step with no options, OpenMaker chooses key 1 with zero padding.
FileMaker's insertion default and padding are unmeasured. An older
step with no key displays as standard and carries its original form
in Stored options. Pasting from another file clears unused reference
bytes, as for other steps. The labels are inferred
from the Database Design Report and OpenMaker's existing spelling for
the standard set. The native editor wording remains unverified.
Custom menu names are not yet read and display as `<unknown>`.
[XML paste](https://github.com/OpenMaker-Dev/openmaker/issues/1316)
handles menu references separately.

## Script Debugger

`om-scripts`'s runtime has the Script Debugger's control of the run loop
(`runtime/debug.rs`; FileMaker's behavior is in script-runtime.md 6.4).
The desktop's Tools > Script Debugger, Debugging Controls and Data Viewer,
and the Script Workspace's Debug button, are still disabled
([#74](https://github.com/OpenMaker-Dev/openmaker/issues/74)). No window
uses it yet.

- `Runtime::start_debugging` opens the debugger, `stop_debugging` closes
  it. A stopped script then runs to its end, and script triggers are
  enabled again. A Pause/Resume Script pause stays, as without the
  debugger.
- While it is open, `Runtime::run` returns `RunState::Debugger` before a
  step at which it stops:
  - the first step of a script started while no script runs (scripts
    queued to run after the current ones do not count as running until
    those have ended; a script started with Exit on top, in place of the
    current one, keeps them queued after it, but one queued at the bottom
    or one that cannot start lets them run; a trigger on top of a script
    waiting for its first step is no new script);
  - a step with a breakpoint (flag `0x100000`);
  - the next step after a finished Step Over, Step Into or Step Out;
  - with `set_pause_on_error`, the next step after a step whose error is
    stored or reported, a failed Commit Transaction included, or the
    script's end when that step was its last.
- `Runtime::debug` continues with Run, Step Over, Step Into or Step Out,
  from a stop or from a Pause/Resume Script pause in a script it shows.
  It does not stop again at the step it continued from, so Run from a
  breakpoint passes it, also when a trigger runs on top of the script
  first and stops and continues there itself.
- A stop belongs to its script and step. A trigger that runs on top of it
  follows the same rules, and its own stops and commands leave the lower
  stop, which holds again when its script is back on top there. A stop
  whose script ended (Halt, or another script started with Exit) is
  forgotten, so no other script takes it over.
- A failed step's error belongs to the script whose step it was, also
  when a trigger let the step run, or the debugger opened while it was
  waiting. It stops that script, not one that runs on top first, and the
  error of a step of that one does not replace it.
- `Runtime::set_next_step` moves the current script's pointer while
  stopped. It is refused while a script transaction is open, since a jump
  could pass its Commit Transaction or reach another one. `Runtime::halt`
  is Halt Script. `Runtime::debug_stack` is the Call Stack: each running
  script's name and step, the innermost last.
- The debugger stops only in a script the host lets it show
  (`ScriptHost::script_debuggable`, none by default). Another script runs
  whole, its errors do not pause, and the Call Stack lists it by name
  without a step. This is how FileMaker treats an Executable Only script.
  A button's single step never stops or pauses on its error.

Choices not compared with FileMaker (script-runtime.md U17):
- the stop before a new script's first step;
- that disabled steps and comments are never stopped at;
- that Pause on error stops after a step's alert, with error capture on
  or off, and at the end after a failed last step;
- that a trigger script fired by a step counts as a sub-script for Step
  Over and Step Out;
- that a script queued after the current ones is a caller of a trigger
  once it runs, and not of a script started with Exit in place of the
  current one;
- that the Call Stack lists an Executable Only script's name;
- what Set Next Step does across a block's boundaries (If, Loop), where
  OpenMaker follows the cached jump indexes as for any step; and that it
  is refused in a transaction;
- that closing the debugger leaves a Pause/Resume Script pause waiting.

The desktop host and OpenMaker Server close a debugger the runtime has
open: neither opens one yet.

## Calculation limits

What one evaluation may do, and whose limit each is. Past any of them the
evaluation ends with error 7, "Running out of memory", its result `?`,
which `EvaluationError` does not catch.

| Limit | Value | Whose |
|---|---|---|
| `While` iterations per loop; custom function calls per evaluation (`Evaluate` and `SetRecursion` count their own) | 50,000, or `SetRecursion`'s n | FileMaker's (calc-values.md 8.4, 8.5) |
| Bytes of one text value the evaluation builds (UTF-8 and style runs, `Text::size`) | 2 GiB on the desktop; 256 MiB in OpenMaker Server's scripts (`--calc-text-mib`) | FileMaker documents 2 GB for text, unmeasured in a calculation (calc-values.md U15); the server's is OpenMaker's |
| Text `Evaluate`, `GetField` and `IsValidExpression` compile | a 64th of the text limit (32 MiB; 4 MiB on the server) | OpenMaker's: a compiled tree takes up to about fifty times its text |
| Custom function calls and `Evaluate`s nested in each other | 100,000 | OpenMaker's: FileMaker's engine recursed 60,000 deep; its `Evaluate` nesting is unmeasured |

The limits are a host's (`om_calc::eval::CalcLimits`, `CalcHost::limits`)
and cover everything one top-level evaluation runs, `Evaluate` text and
custom functions included. Functions that can build text many times their
input refuse before they allocate it: `&`, `Substitute`, `Replace`,
`List`, `JSONFormatElements`, `GetAsCSS`, `GetAsSVG`, `GetAsURLEncoded`,
`Base64Encode`, `Base64EncodeRFC` and `HexEncode`. Any other result, at
most a few times its input (case mapping, `Quote`, `TextDecode`, a host
function's), is checked once built. FileMaker has no repetition or padding
function; `SetPrecision` (at most 400 digits) and `^` (error 14 past about
10^400) bound numbers.

Limits:

- Joining two values near the limit can take about three times the limit
  before it is refused.
- What one evaluation keeps in many values is not bounded: `$v[i]` set in a
  `While`, or a deep recursion passing large text, holds a copy each.
- The server's recalculation after a schema change, outside any script,
  uses the desktop's limits; the record rules a script's commit evaluates
  (auto-enter, stored calculations, validation) have the script's.
- Container data a function builds (`Base64Decode`, `TextEncode`) is not
  counted; it is at most a few times its input.

## Desktop Refresh Window

Refresh Window expires cached record bodies in both the worker and native
provider, including records read through imported owning-file routes. The
active window reloads its page and recalculates object visibility. It resumes
painting after Freeze Window and retains its record, layout, mode, found-set
order, focus, scroll and uncommitted edits. It does not commit or revert, reload
schema, reconnect, or resume other frozen windows.

Ordinary refresh can reuse cached relationship IDs. Flush cached join results
also expires relationship IDs, table lists and lookup candidates so a warm
relationship query is evaluated again. Cache generations make subsequent
provider answers replace earlier client data; page revisions reject superseded
page replies. Existing page-size, library-budget and volatile-key rules still
apply, so cache retention is an optimization rather than a lifetime guarantee.

Flush cached external data refers to **related ODBC data**, as specified in the
[Claris Refresh Window help](https://help.claris.com/archive/fm22/en/pro-help/content/refresh-window.html).
The native backend supports hosted FileMaker peer files and has no ODBC query
backend. Selecting this option therefore succeeds with no additional ODBC work;
it does not treat peer-file joins as ODBC queries. ODBC refresh remains
unsupported along with that backend. Targeted Refresh Object/Portal is a
separate feature. These semantics have synthetic regression coverage; native
FileMaker acceptance has not been measured for this slice.

## Desktop targeted refresh (C38)

In Browse Form or List view, Refresh Object (167) looks for an exact
object name on the current layout, then tries again ignoring ASCII letter
case. An empty or omitted name and a name with no match return 116 in
`Get ( LastError )`. The script continues without an alert, even with
error capture off. Focus stays where it was.
The step never falls back to the active object. A failure to load the
layout or refresh data still follows the usual error alert rules.

A match expires the object's contents, conditional formatting, hide
condition and other calculated display attributes. A target inside a portal
is invalidated in every displayed row. Container targets include their
decoded descendant objects.

The runtime retains the stored repetition expression: an explicit 1 selects
repetition 1, while zero or an absent expression selects all repetitions. The
native/editor parameter reader does not synthesize a missing slot. A different
selected repetition retains the displayed field content; hidden-condition
visibility is always recomputed. Nonfields ignore repetition selection.

Refresh Portal (180) rebuilds the target portal's relationship IDs and contents,
including its sort and filter evaluation on fresh globals. It uses the active
layout instance if no name is supplied; a nonportal target follows Refresh
Object. Provider requests use hydrated calculation-schema occurrence IDs and
the source record, including imported/peer-file routes. Both steps reuse the
Refresh Window cache generation and refusal boundaries, without committing,
reverting, thawing a frozen window, or broadcasting a record write. Cached
results for unrelated objects/portals and other windows' view/draft state remain
in place; an independent provider change notification can still invalidate data.

Targeted updates retain the record page. Refreshed stored field objects read
fresh calculation data until the next page/data replacement. Pending replies
from an older provider generation cannot reinstate pre-refresh inputs.
Refresh Portal looks up the active record or draft again. If it moved,
the script sees its new row number. If a related record disappeared,
OpenMaker keeps the last number with no target. This covers a
[row selected during a pause](https://github.com/OpenMaker-Dev/openmaker/issues/1745)
and a [scripted position that no longer resolves](https://github.com/OpenMaker-Dev/openmaker/issues/1755).
A direct related Set Field then returns 101 when the order is known,
even after another refresh.
Go to Portal Row can choose a new target by position. A portal showing
the layout's own occurrence still drops a missing position. These are
OpenMaker safety choices, unmeasured in FileMaker Pro.

If OpenMaker cannot decode the [portal sort](https://github.com/OpenMaker-Dev/openmaker/issues/1748),
Refresh Portal keeps the last active row number but clears its target,
even the creation row's. The number may be stale. A field on that row,
or on an item reached through it, gives `?` with calculation error 3
(see [Desktop buttons in portal rows](#desktop-buttons-in-portal-rows)).
Set Field and Go to Related Record return error 3 for the line and for
an item reached through it. A portal with no active row still has row
number zero.
An undecodable filter prevents the refresh itself. These are OpenMaker
safety choices, unmeasured in FileMaker Pro.

Limits are explicit: targeted refresh uses Browse Form/List layout painting.
Table view and non-Browse screens report unsupported because their column,
request or authoring displays do not use the layout object evaluation path.
External or unknown object contents, undecodable target calculations and
fields showing several repetitions across or down report unsupported.
Separate objects displaying individual repetitions are supported.
Refresh Portal still requires an exact name when supplied and returns
116 for a missing named or active object.
A repetition past the field definition returns 102.

[FileMaker Pro trials](re/script-runtime.md#refresh-object-on-the-desktop)
covered Refresh Object errors, focus and an ASCII case variant in local
Browse scripts. Preferring an exact match and otherwise the first match in
layout order is OpenMaker's choice. Other scripts and buttons, hosted files,
non-ASCII case differences, cache invalidation and Refresh Portal remain
unverified against FileMaker Pro. OpenMaker Go shares the scripting code.
These cases have not been checked against FileMaker Go.

References: [Refresh Object](https://help.claris.com/en/pro-help/content/refresh-object.html)
and [Refresh Portal](https://help.claris.com/en/pro-help/content/refresh-portal.html).
Synthetic regressions live in the existing GUI calculation, scripting, and
window-update unit tests, plus `om-provider/tests/lazy_related.rs`.

## Desktop button bars

A button bar's segments are layout buttons (layout-model.md 5.3): a click
on a segment runs its single step, Perform Script included, with its
parameter, through the same Browse action and script runtime as any
button (`om-gui` `app/portal_clicks.rs`). The window's file, layout and
record are the script's context; in List view the row's record becomes
current first. The focused field's exit triggers run first and a veto
cancels the click and keeps the typing; the user's typing is saved before
a segment's step runs. A segment's hide condition hides it alone (its
bar's hides the bar and every segment), an undecidable one shows the
disabled stand-in, and a segment without an action takes no clicks, as
for any button. Popover button segments open their popovers as other
popover buttons do.

The active segment paints in the theme's active state and is announced as
selected (layout-model.md 5.5.1): the segment Button Bar Setup chose, or
the segment whose object name the active segment calculation gives. The
calculation runs with the bar's other layout calculations
([conditional-visibility.md](conditional-visibility.md)): on the bar's
record (the row's record in List view), in its window, cached by layout,
object and record, evaluated again when the data, the variables, the
window context it read (`Get`) or a Refresh Object of the bar changes. Its
result names a segment as `GetLayoutObjectAttribute` names objects, so
both answer for the same object. Until its data arrives no segment is
active; when it reads what this window lacks, does not decode, or the
bar stores what the corpus does not explain, no segment is active and a
dashed outline with a note says why.

Limits:

- In a portal row, a calculated active segment is not evaluated (the bar
  says so); a chosen segment shows. Segment clicks in portal rows go
  through the portal row path below; no test covers a bar in a portal.
- Find mode does not show the active segment; Browse does.
- `GetLayoutObjectAttribute ( segment ; "isActive" )` keeps its measured
  answer (focus in the active window); whether FileMaker Pro answers 1 for
  the active segment is unmeasured.
- When FileMaker Pro re-evaluates the calculation (Claris advises Refresh
  Object after changing what it reads) is unmeasured: OpenMaker shows the
  result for the current context. Native acceptance is unmeasured.

## Aggregates on the first new related row

In a local desktop script, Count and Sum of a related Number can read
the [first new row](https://github.com/OpenMaker-Dev/openmaker/issues/1528)
before commit when there are no saved matches. Set Field on an untouched
row makes its value available immediately. A typed amount contributes during its
OnObjectSave and after field save. Revert removes the draft. Choosing a
second creation row does not add that amount to Count or Sum. See the
[FileMaker readings](re/script-runtime.md#aggregates-before-the-first-related-commit).

This applies in Browse to a saved parent and another table in the same
file, through one unsorted equality between single stored Text keys
with creation enabled. The parent key must be nonempty, unchanged and
single-valued. The child key and Number must have no auto-enter
calculation. The account must be able to view all child records.
A different child key excludes the draft. The Number must have
one repetition and an explicit value in the draft. Other auto-entry
options are inferred. Transactions, mobile and hosted files keep
their existing behavior.

Under these conditions, select the creation row without entering a
field, then use [Insert Calculated Result](https://github.com/OpenMaker-Dev/openmaker/issues/1533)
with Select on and the Number as its target. The step enters the field
and RecordOpenState becomes 2. A direct read sees the amount immediately.
The first amount joins Count and Sum during OnObjectSave, whether the
script moves to another field or commits directly. Revert discards it.

This requires one matching field object in a portal without its own
sort or filter. OpenMaker checks that the account can create the row
and change both the Number and the copied key. OpenMaker refuses an
empty or invalid result (3) before creating a row. If the layout
does not permit editing the related field, an otherwise valid insert
returns 201. If the script ends in the field, the editor keeps the amount
for the user's save. The step does not fire OnObjectEnter or
OnObjectModify. These choices and validation as typed input are inferred.
Select off remains unsupported in another table (3). Inserting
from an entered field requires a line already begun, with an
[assigned input](https://github.com/OpenMaker-Dev/openmaker/issues/1622)
or by an [earlier insert](https://github.com/OpenMaker-Dev/openmaker/issues/2017)
into the same field.

With no portal row selected, a [direct reference](https://github.com/OpenMaker-Dev/openmaker/issues/1530)
to the Number also sees the first match created by Set Field before
commit. Revert removes it. This applies under the same conditions as
Count and Sum. The field must be visible to the account and the user
must not have typed in that cell. Other script assignments and reads
after leaving the row are inferred. GetNthRecord and Lookup can still
miss the new row with no selection. That case is unmeasured.

Average, Min and Max also read the first Number draft. With one related
field as its argument, [List](https://github.com/OpenMaker-Dev/openmaker/issues/1529)
includes each matching draft after any saved rows, in creation order.
This includes the first and second [Text values](https://github.com/OpenMaker-Dev/openmaker/issues/1547)
under the same conditions as Numbers. The first Number appears only
once. The new-line trials below cover List while typing quantity
or price. Timing on saved rows and for Text, more than two rows
and two unsaved Text rows together are inferred.

Other functions that expand a related field use the same rows as the
numeric aggregates (inferred). Deleting the only saved match can let
the first draft supply a direct read or an aggregate before commit.
FileMaker's behavior in that case is unmeasured. Timing for unindexed
fields, Set Field by Name and sorted or filtered portals is inferred.

When Set Field [replaces the first visible amount](https://github.com/OpenMaker-Dev/openmaker/issues/1535)
before commit, List shows the replacement immediately. Count, Sum,
Min and Max each keep their first reading of the amount until commit
or revert. Average uses Count and Sum. For example, if OnObjectSave
reads only Sum at 10 and the script then sets 7, Sum and Average
give 10 while Min and Max give 7. A read before the inserted amount
contributes does not keep a result. Setting 7 before leaving the
field makes 7 available immediately and still runs OnObjectSave on
exit. See the [replacement trials](re/script-runtime.md#replacing-the-first-amount-before-commit).

The trials used script steps. A new keyboard edit discards the previous
readings for that cell. Keyboard input, further replacements, multiple
new matches and carrying readings across scripts are inferred.

## Aggregates on a saved related row

Under the same local relationship and field conditions, if the
[first Sum](https://github.com/OpenMaker-Dev/openmaker/issues/1818)
is read after Set Field on a saved Number, it includes that edit.
With saved prices 33 and 7, replacing 7 with 11 gives 44. Clearing
the 7 gives 33.
Reading Sum before the edit keeps it at 40, even if the read was
in the [preceding script](https://github.com/OpenMaker-Dev/openmaker/issues/1534)
in the same window after its last commit or revert. A script copying
that Sum to the parent can therefore save the earlier total.

Count, Sum, Min and Max each keep their first reading. Average uses
Count and Sum. Reading Min before the edit keeps Min at 7 while Sum
gives 44. Reading Sum at 44 and then replacing 11 with 17 keeps Sum
at 44 while a first Min gives 17. Changing the other price from 33
to 17 instead also keeps Sum at 44. Direct references and List see
the edit immediately. Reverting the edit starts the readings over.

Use Go to Field to enter the price portal before selecting row 2.
With no portal active, Go to Portal Row uses the
[first portal in stacking order](https://github.com/OpenMaker-Dev/openmaker/issues/1867).
In the [invoice comparison](re/script-runtime.md#aggregates-while-editing-a-saved-portal-row),
the found-set portal came first. When the script skipped Go to Field,
Set Field changed 33 to 11 in both clients, so the first Sum was 18.
When the script entered the price portal, the same assignment
changed 7 to 11 and gave 44.

[Delete Portal Row](https://github.com/OpenMaker-Dev/openmaker/issues/1808)
starts those readings over for Number inputs in the same related
occurrence when it removes a saved line or a draft. With saved prices
33 and 7, reading Sum before changing 7 to 11 keeps it at 40 until
the deletion. Deleting the 33 then gives 11. Keeping the 33 and
creating then deleting a draft gives 44. Deleting an untouched
creation row leaves 40.

The first reading after deletion includes assignments up to that read.
After deleting the 33, reading Sum before replacing 11 with 17 keeps
Sum at 11. Waiting until after the replacement gives 17. Revert restores
the original total of 40.

The local price trials agreed with the lookup enabled and disabled.
With a new line of 13, changing 7 to 11 and then 33 to 17 gives
Sum 57 if first read between the edits and 41 if first read afterwards.
Reading Sum before changing either price keeps it at 53 with the new
line, or at 40 with only a change to another field on a saved line.
Set Field by Name, separate reads across a deletion, other defaults
such as serial numbers and constants, validation, repeated deletions,
deleting a typed draft and commit are inferred. OpenMaker also assumes
surviving new lines keep their earlier readings. The rule excludes
typed inputs, calculated fields, auto-enter calculations, full-access
and report reads, and hosted files.

Switching to [keyboard or dialog input](https://github.com/OpenMaker-Dev/openmaker/issues/1870)
on the same cell can make a later total use the stored price again.
This is unmeasured in both clients.
[Insert Calculated Result](https://github.com/OpenMaker-Dev/openmaker/issues/1869)
with Select on that same cell after Set Field is an entry over the
assignment. In FileMaker Pro 26.1.1, after Set Field changed 7 to 11
and Sum gave 44, inserting 17 returned 0. Sum stayed at 44 while a
first Min gave 17 and List showed 33 and 17, before and after moving
to row 1. Revert restored the stored prices. OpenMaker gives the same
readings. Only a Sum read between the two steps was measured. For
other reading orders, and for Count, Max and Average after the
insert, OpenMaker infers the rule above: a total read before the
insert keeps that reading, also in OnObjectSave, and one first read
after it takes the inserted value. Commit storing the 17, Insert Text
with Select in place of the step, and typing after the insert are
inferred. After such typing, a total first read takes the typed
value. An insert equal to the stored price is still a change from
the assignment, so the window keeps it and a commit stores it. A
clear before the insert is refused (below). A keyboard clear after
the insert leaves Sum and Count at their earlier readings but drops
the row's Sum from Average, which then reads 13 where sharing Sum and
Count would give 17
([#2452](https://github.com/OpenMaker-Dev/openmaker/issues/2452)).
Deleting a row from the
[Records menu](https://github.com/OpenMaker-Dev/openmaker/issues/1817)
does not restart the readings. That case is unmeasured in FileMaker Pro.
See the [saved-row readings](re/script-runtime.md#aggregates-while-editing-a-saved-portal-row).

[Insert Calculated Result](https://github.com/OpenMaker-Dev/openmaker/issues/1555)
with Select on can enter the Number on a selected saved row. The
same portal and editor conditions apply as on the creation row. On a
saved row it can also replace a [Number with a default](https://github.com/OpenMaker-Dev/openmaker/issues/1578)
of the form `If ( IsEmpty ( Units ) ; 1 )` that names its own field.
This case requires a nonreplacing default and no validation. Other
numeric constants and option words accepted by the
[default rule](re/auto-entry.md#a-number-default-testing-its-own-field-by-name)
are inferred. For this field, Sum, Count, Average, Min and Max use
the edited value immediately.

The parent's RecordOpenState becomes 2 and returns to 0 on commit or
revert. OnObjectSave sees the inserted amount directly. For a plain
Number with no earlier Set Field to the same field, it sees the saved
amount in Sum. After such an assignment Sum follows the inferred
first-reading rule above instead: with 6 set to 12, Sum read at 51 and
5 inserted, OnObjectSave sees 51 rather than the stored total of 45.
OpenMaker requires the account to be able to edit every child record
and the target field.

On the same saved row, [Insert Calculated Result](https://github.com/OpenMaker-Dev/openmaker/issues/1581)
can follow a Set Field assignment to one other Number, or a nonempty
assignment to the
[same Number](https://github.com/OpenMaker-Dev/openmaker/issues/1869).
The assigned field must be editable, non-global and reached through
the same occurrence. It must have one repetition, no validation and
either no auto-enter calculation or the default above. The same
Number must have no auto-enter calculation, since the default's
readings after both steps are unmeasured. OpenMaker also refuses the
insert after Set Field cleared the same Number (3), which is
unmeasured in FileMaker Pro. A Sum read after the clear and a Count
read after the insert would need Average to keep the row out of its
sum but in its count. A saved row gives Average a single value, so
OpenMaker cannot keep the two apart
([#2452](https://github.com/OpenMaker-Dev/openmaker/issues/2452)).
Both edits commit or revert together. OpenMaker refuses other
existing drafts (3), such as assignments to two fields, a
[second insert](https://github.com/OpenMaker-Dev/openmaker/issues/2317)
into the row after a script selects it again, or a value the user
typed there. A second insert into the field the first left entered
writes through that field's editor instead, as an insert into a field
entered on a saved portal row does ([status](#status-2026-10-29)). It
clears the assignment, so later typing is compared with the stored
price. It also refuses a
changed match key or a row whose position no longer matches its
identity (3).

On a selected portal row, OpenMaker refuses an empty or
[invalid result](https://github.com/OpenMaker-Dev/openmaker/issues/2261)
before leaving another field or changing a draft (3). This keeps an
unreadable calculation from replacing a saved value with `?`. A formula
that returns the text `"?"` still follows the usual field checks.
This safeguard is OpenMaker's choice. FileMaker Pro's behavior with
an unreadable calculation is unmeasured.

If the script ends in the field, the editor keeps the changed amount
for the user to save or revert. After a
[custom dialog](https://github.com/OpenMaker-Dev/openmaker/issues/1556)
the visible edit box takes focus once the dialog releases the keyboard.
Saving by hand then runs OnObjectSave. The restrictions, focus after
a dialog and saving by hand are inferred.

The child key must be untouched. With [Number keys or child creation off](https://github.com/OpenMaker-Dev/openmaker/issues/1538),
totals can still include the edit. Exact trigger timing with keyboard
input, other combinations of edits and unindexed amounts are inferred.
StDev, StDevP, Variance, VarianceP and a Sum with a second argument
still see the edit. [Last](#last-in-a-desktop-portal) reads the selected
row's value, even when the edit cleared it.

## Stored calculations on a saved portal row

In desktop scripts, a [stored Number calculation](re/script-runtime.md#a-stored-calculation-on-a-saved-portal-row)
such as quantity times price keeps its old value while Insert
Calculated Result has the input entered. Direct reads, List, Last
and GetNthRecord see the new result in OnObjectSave. Set Field
makes the result available immediately.

When a save script copies Sum to the parent, an earlier Sum in the
editor can leave the parent with the previous total even after
commit. A first Sum in the save script uses the new amount.

A [total read before the first related edit](https://github.com/OpenMaker-Dev/openmaker/issues/1590)
can also come from an earlier script in the same window. If two
lines have amounts 33 and 17, reading Sum and then doubling the
first quantity gives 66 on the line but keeps Sum at 50 and
Average at 25. With no earlier total they give 83 and 41.5.
Min and Max keep their own readings. Commit or Revert with no edits
keeps the readings, as does going to the same record again.
Committing or reverting an edit in a script clears the readings
for every parent in that window.

OpenMaker remembers which totals ran for each parent record and
table occurrence. For those readings it uses the stored amount of
an edited line and omits a newly added line.
[Going to another record and back](https://github.com/OpenMaker-Dev/openmaker/issues/1595)
keeps the earlier Sum even if the script reads Sum on the other
record. Switching layouts on the same occurrence or entering Find
and returning to Browse in the script also keeps it.

A new window starts without these readings. Changing base tables
or replacing the found set in a script clears them. Starting the
next script on a different record, layout or mode also clears them.
A [manual save or revert](https://github.com/OpenMaker-Dev/openmaker/issues/1603)
of just the parent in Browse can keep them. To limit memory use
during scans, OpenMaker keeps up to 4,096 combinations of parent
occurrence, record and line field per window. Adding another
combination clears the earlier readings.
Reports and full-access steps do not start these readings.
A full-access step can use an earlier reading. These boundaries,
Count across a change from empty and the exact sharing with Average
are inferred.

This uses the same local relationship as the saved-row totals above.
The account must be able to read the result and its inputs, all
single-repetition Numbers on that line. Inputs can include a data
field with a calculated default, as in the quantity trial. While
editing a second input, the preview keeps earlier assignments and
values saved on field exit. If the provider cannot preview the
calculation, scripts keep reading the stored result.

For a Number that meets the field and relationship conditions of
the saved-row insert above, the editor opens with the value assigned
by Set Field or Set Field By Name if the account can modify the field.
When the user [types over the assignment](https://github.com/OpenMaker-Dev/openmaker/issues/1582),
the field reads the typed value and RecordOpenState is 2 during
entry. After Set Field By Name, RecordOpenState during entry,
reads in OnObjectSave and Revert are inferred. The calculation
uses the assignment until OnObjectSave, even if an earlier field
save had a different value. Revert discards both changes.
Typing the original stored value still replaces the
assignment. Typing back to the assignment keeps that value for
commit and can return RecordOpenState to 0. Both cases, other
formulas and auto-entry rules, several lines and refused saves
are inferred.

On the same local relationship, a saved line's [Text editor](re/script-runtime.md#typing-over-a-text-assignment-on-a-saved-portal-row)
also opens with the value from either Set Field step. This requires
a single repetition, no auto-enter calculation and permission to
modify the field. A lookup is allowed. If the stored text was "1"
and the script assigned "2", typing "1" saves "1". Revert discards
both edits. Typing back to the assignment, validation and other
auto-entry options are inferred.

With [other auto-enter calculations](https://github.com/OpenMaker-Dev/openmaker/issues/1597)
or [outside these conditions](https://github.com/OpenMaker-Dev/openmaker/issues/1599),
the editor can still open with the stored text. Retyping that
text can leave the script's value in the record.

When a script leaves a qualifying assignment on a saved row, the
[portal displays the calculated amount](https://github.com/OpenMaker-Dev/openmaker/issues/1585)
using the same preview as a direct read. Assigning only a Text
field also enables the preview when the user edits a Number on
that line (inferred).
Typing over a Number assignment keeps that amount until field
save. Displaying it takes no first reading for Sum or the other
totals. The preview applies to field objects in the current
record's portal. It refreshes when a script updates its current
window under the account's own access rights.
Background updates and updates sent during a full-access step skip
the preview. A later update can show it again under the account's
own rights.

Between script steps, the current window can [reuse a saved line's
display values](performance/portal-line-previews.md) if all its preview
fields had results. OpenMaker checks the draft, the parent match key,
field save timing, account access, schema, layout, file variables and
the provider's calculation generation. This reuse excludes new lines,
separate record sessions, direct script reads and totals.

[Tab without a save trigger](https://github.com/OpenMaker-Dev/openmaker/issues/1591)
refreshes the displayed amounts on a saved line
[even without a script assignment](https://github.com/OpenMaker-Dev/openmaker/issues/1604).
For example, typing a quantity leaves cost and price unchanged
until Tab. Both then reflect the new quantity, whether the unit
price was stored or set by a script. The preview requires a
readable, unchanged parent match key.
The previous amount can show briefly while the worker recalculates
it. Revert restores the stored amounts. Leaving by click, typing
back to the stored or assigned value after an earlier field save
and editing during a pause are inferred. Switching the script's
window can delay the refresh until another script update or commit.

[Typing in a portal](https://github.com/OpenMaker-Dev/openmaker/issues/1559)
opens the saved parent for script calculations even without a
prior assignment. RecordOpenState is 2 while a saved or new
related row has a typed change, including after leaving the field.
Set Field alone does not count as typing. If it replaces the last
typed change, the state can return to 0 before commit (inferred).
Revert returns it to 0. The trials used a Number in a local portal.
Other field types, related fields outside a portal, hosted files,
transactions and mobile are inferred.

On a [new line begun by typing](https://github.com/OpenMaker-Dev/openmaker/issues/1606),
the stored Number calculation starts empty. Direct reads, Last and
List see the result by the start of the input's
[OnObjectSave](https://github.com/OpenMaker-Dev/openmaker/issues/1617).
Quantity 3 with an empty price gives 0. The result stays visible
even if the trigger refuses the exit.

[List of the input](https://github.com/OpenMaker-Dev/openmaker/issues/1620)
omits the new quantity or price during the first entry. It includes
that Number when OnObjectSave starts and keeps it after a refused
exit. The quantity had a named auto-enter calculation that supplies
1 when empty. The first exits used Go to Field or a background
click. The same timing for a first Tab and other qualifying Numbers
is inferred. [Other edits and assignments during entry](https://github.com/OpenMaker-Dev/openmaker/issues/1635)
remain unverified.

When the user types price first, a script sees the
[default quantity](https://github.com/OpenMaker-Dev/openmaker/issues/1642)
from the start of OnObjectSave. This requires a saved parent in
local desktop Browse mode outside a transaction. Before the save,
a direct reference and Last are empty and List omits the line.
All three see 1 even if the trigger refuses Go to Field. The same
timing on a first Tab and without a save trigger is inferred.
Typing again after a refused Go to Field can hide the default until
the next save. A Text entry alone does not expose it. Both cases
are unverified.

With saved matches, [input totals on a line begun by typing](https://github.com/OpenMaker-Dev/openmaker/issues/1643)
include the typed Number and an untouched quantity default when
first read in OnObjectSave. Count, Sum, Min and Max read during
entry omit the line and keep that reading through field exit.
Average uses Sum and Count independently. With saved price 33
and typed price 3, an early Sum alone gives Average 16.5 at field
save and 18 after commit. An early Count alone gives 36 at field
save. The same rule applies to other eligible Numbers under the
same relationship and field checks (inferred). A further edit of
the input can reset its readings. With no saved matches the
[first new row](#aggregates-on-the-first-new-related-row) rule applies.

When OnObjectSave refuses Go to Field, the step returns error 20
and the input keeps focus. [Repeating the move](https://github.com/OpenMaker-Dev/openmaker/issues/1630)
to the same column with the same value skips OnObjectSave.
OpenMaker still runs validation and exit normally (inferred).
The exception applies to the next save stage in the same uninterrupted
script run on a new portal line in a local desktop file. The
input must be a nonempty Number with
one repetition, outside a transaction, on a saved parent. Other
steps that make the same field move are inferred. A different
destination, a changed value, a user exit or Commit Records gets
the usual save check. FileMaker's behavior there is unmeasured.

If Set Field assigns price 41.25 while quantity 3 is still entered,
the amount already reads 123.75 before the trigger runs. Further
typing keeps that amount until OnObjectSave starts.

With a saved line, [the first reading](https://github.com/OpenMaker-Dev/openmaker/issues/1637)
of each numeric total of the calculated amount lasts until commit
or revert. A total read while the amount is still blank omits the
new line. A first read in OnObjectSave includes it, even when the
amount is zero. Average uses Sum and Count independently. With a
saved amount of 33 and a new price of 3, Average in OnObjectSave
gives 18 without an earlier read, 16.5 after an early Sum alone,
and 36 after an early Count alone. List follows the current amount.

When the user types a price on a new line and
[clicks the layout background](https://github.com/OpenMaker-Dev/openmaker/issues/1649),
OnObjectSave sees that price, the default quantity and the amount
in totals and List. OpenMaker uses the values prepared for the
save. If OnObjectSave refuses the save, the user stays on the line
and the next script can still read those values. Once the field
exit succeeds, the background click clears the
[active portal row](https://github.com/OpenMaker-Dev/openmaker/issues/1519)
before OnRecordCommit runs. If that trigger refuses the save,
the record stays open with row 0. After a successful save a
direct reference reads the first related record again. The same
timing for a keyboard save or an existing line is inferred.

If the user [replaces price 3 with 7](https://github.com/OpenMaker-Dev/openmaker/issues/1658)
after OnObjectSave refuses the background click, scripts and List
see price 7 and quantity 1 during entry. The amount, Last of the
amount and List of the amount still use 3. On Tab or Go to Field,
OnObjectSave runs again and all three use 7. Each total keeps its
first reading. With one saved line of 33, Sum first read during
replacement gives 40 for price and 36 for amount. Sum first read
in the second trigger gives 40 for both.

The same readings apply if OnObjectSave accepts 3 but
[OnRecordCommit refuses the save](https://github.com/OpenMaker-Dev/openmaker/issues/1668).
Clicking the price again and typing 7 keeps the amount at 3 until
the next field save. See [Last in OnRecordCommit](#last-in-a-desktop-portal).

After Tab accepts 7, the user can [edit the line again](https://github.com/OpenMaker-Dev/openmaker/issues/1667).
Typing price 4 changes the input, Last of price and its List at
once. The portal and scripts still show amount 7 during entry.
OnObjectSave reads 4 and the portal shows 4 after Tab. With one
saved line of 33, Sum first read during entry gives 37 for price
and 40 for amount. Earlier sums still hold. Typing 4 over the
default quantity instead leaves the amount at 7 during entry and
gives 28 on field save. Last of quantity gives 4 and List includes
4 while typing. [Editing a Text field](https://github.com/OpenMaker-Dev/openmaker/issues/1671)
instead keeps the amount at 7. List still gives 33/7. Sum keeps
36 if read in the refused trigger or gives 40 if first read
during the Text edit.

When [Set Field starts the line](https://github.com/OpenMaker-Dev/openmaker/issues/1621)
by assigning price 41.25, a script can read the default quantity 1
and amount 41.25. While the user types 3, List includes the typed
quantity. The amount stays at 41.25 until OnObjectSave starts, then
direct reads, Last and List see 123.75. With a saved line of 33,
Count first read during entry includes both lines. Sum first read
during entry keeps 74.25 until commit or revert. Sum first read in
OnObjectSave gives 156.75. Min and Max keep their own first readings.
Average uses Sum and Count.

On that line, [totals of the inputs](https://github.com/OpenMaker-Dev/openmaker/issues/1633)
can include the assigned price and default quantity immediately. With
saved quantity 1, Sum of quantity first read while typing 3 gives
4. If read before typing, it keeps 2 through field exit even as
List shows 1 and 3. Commit releases the reading and Sum gives 4.
The rule covers the Number that started the line and fields with
the named Number default. Other inputs and lines started by Set
Field By Name stay out of these totals (unverified).

A [total read before Set Field starts the line](https://github.com/OpenMaker-Dev/openmaker/issues/1632)
omits it until commit or revert. If an earlier script reads Sum of
the amount as 33, assigning price 41.25 leaves Sum at 33. A first
Count then gives 2 and Average gives 16.5. Reading only Count
before the assignment instead gives Count 1, Sum 74.25 and Average
74.25 during quantity entry. Reading Average first keeps both Sum
and Count for that field. The price and quantity each keep their
own readings.

This applies to script reads in local desktop Browse mode on a saved
parent. The active portal must allow creation through the same simple
Text match as above. The first assignment must meet the saved-line
Number editor checks. The quantity uses the nonreplacing Number
default described above. Other qualifying inputs are inferred.
Several new lines, other defaults and totals without saved lines
remain unverified.

On a [new payment begun by typing](https://github.com/OpenMaker-Dev/openmaker/issues/1686),
OpenMaker ignores Sum and Count readings taken before typing starts.
Each function keeps its first reading during entry or at field save.
This rule covers script reads of typed Number inputs without
auto-entry under the same local desktop and relationship checks.

In OpenMaker's local desktop test, an invoice for 33 had a payment
of 10. Typing 7 in the next row and pressing Tab left 17 paid and
16 due. If a script read Sum while the user was typing, OnObjectSave
still saw 10 and copied it into two stored fields. Both payments
were saved. After reopening, Count was 2 and Sum was 17, but both
fields still held 10 and the invoice showed 23 due.

OpenMaker follows the earlier FileMaker result of 17 paid and 16
due when a script reads Sum alone before typing and nothing during
entry. In a [later FileMaker Pro comparison](https://github.com/OpenMaker-Dev/openmaker/issues/1693),
all four copies with those reads stored 10 paid and 23 due. Three
more copies read Count and Sum before typing, then nothing, Count
alone or the amount directly during entry. FileMaker stored 10 paid
and 23 due in all three. OpenMaker stored 17 paid and 16 due in
each case.

OpenMaker keeps earlier totals for calculations and auto-entered
fields, including lookup prices. This distinction is inferred.
A prior Average still holds both Sum and Count. Earlier Min and
Max also stay in effect. If Set Field replaces the typed input,
a total first requested after the replacement can again use the
reading from before entry. That case is unverified.

The [new portal line](https://github.com/OpenMaker-Dev/openmaker/issues/1631)
shows the default quantity and the calculated amounts. With price
41.25 set first, the editor starts at 1. The amount stays at 41.25
while typing 3 and changes to 123.75 on Tab. Typing quantity 3 on
a blank line leaves cost and amount blank until Tab, then both
show 0.00. Typing unit price 3 instead reveals quantity 1, cost
0.00 and amount 3.00 on Tab. If OnObjectSave refuses a background
click, [replacing the price](https://github.com/OpenMaker-Dev/openmaker/issues/1665)
with 7 leaves the amount at 3.00 until Tab. After the second save
the portal shows 7.00. Revert clears the line.
Displaying these values neither writes them to the draft
nor takes a first aggregate reading. The same timing for other
qualifying Numbers and leaving by click is inferred.

On a new line, [Set Field or Set Field By Name](https://github.com/OpenMaker-Dev/openmaker/issues/1618)
can replace a typed input. Under the same relationship and Number
checks as for saved lines, the calculation uses the assignment even
before field exit. Set Field By Name before the first exit is
inferred. If quantity 3 was saved on field exit and the script sets
price to 5 and quantity to 2, the amount reads 10. Typing 7 over
the 2 keeps the amount at 10 until OnObjectSave starts, when it becomes
35. Typing the earlier 3 instead gives 15 on field exit.

[Insert Calculated Result](https://github.com/OpenMaker-Dev/openmaker/issues/1622)
with Select on can replace the assigned 2 with 7 on that same
new line. As with typing, the input changes immediately and the
amount stays 10 until field save. Commit saves the line once.
Revert discards it. The step requires a valid, nonempty result, a single
matching Number editor in an unsorted, unfiltered portal and
permission to create the row and edit the input and match key.
OpenMaker refuses a draft already prepared for commit. When
moving from another column, the insert waits for that column's
exit triggers and checks the row again before writing. These
restrictions and the handling of exit triggers are inferred.

The relationship, access and formula limits for saved lines apply.
After a refused background save, the calculation can use the last
field save of the retyped Number while the user edits one more
field, either a Number with the named default or a Text field
that passes the same editor checks. The reserved record and serial
stay in place. Editing a [constant Number default](https://github.com/OpenMaker-Dev/openmaker/issues/1676)
can still bring back the refused amount and omit the line from
totals. Other qualifying fields and typing the original price
back are inferred. Repeated refusals, editing a different field after
OnRecordCommit refuses the save, other combinations of inputs
and totals without saved lines remain unverified. A
[nonempty global with a calculated default](https://github.com/OpenMaker-Dev/openmaker/issues/1613)
can still cause error 3 on commit. See [record writes](record-writes.md)
for the supported global rules.

## Portal focus between desktop scripts

When a script enters a portal field, a [second script](https://github.com/OpenMaker-Dev/openmaker/issues/1508)
starting before the next redraw takes that row in the same window,
layout and parent record. Layout calculations can read the row number but
cannot read the new editor's text until it is available. If the field is
[offscreen](https://github.com/OpenMaker-Dev/openmaker/issues/1515), the
first redraw can drop the request while the old editor still has focus.

When a script leaves a portal field and its old editor still has focus,
a [queued script](https://github.com/OpenMaker-Dev/openmaker/issues/1522)
and layout calculations see the script's last selection before the
next redraw. Leaving the portal gives row 0. Selecting just a row
keeps that row with no active field. An exit trigger on a portal
field sees the row the user left. If the user entered a portal field
from another row or a local field, its queued enter trigger sees the
new editor even if the exit script committed. This also applies if
that script itself entered and left the same target field before
the redraw. This timing is inferred from
the [portal observations](re/script-runtime.md#1324-portal-rows-s35-portals).

When a script puts the focus in a field of the layout's own table, a
[script starting before that field's editor draws](https://github.com/OpenMaker-Dev/openmaker/issues/1527)
on the same layout and record starts in that field with no active
portal row. This holds whether a portal field, another field or no
field had the focus before. The field's selection is unknown until its
editor draws. Text the script put in the field with an insert step
counts as typed, as in the drawn editor, so a step that leaves the
field runs its OnObjectValidate and OnObjectSave triggers first. A
redraw that shows the record without the field (hidden, or not on the
layout) ends the request, and so does the user putting the keyboard in
another field. From then on the editor with the keyboard determines the
active field and row. When a script leaves such a field with Go to
Field and no field, or by selecting just a portal row, the field's
editor gives up the focus at the next redraw without running its exit
triggers again. A script starting before or after that redraw sees no
active field and the selected row, if any. FileMaker's timing here is
unmeasured. OpenMaker follows the focus the script asked for, as for
portal fields above.

Entering a field outside the portal supersedes the row. An
[exit trigger](https://github.com/OpenMaker-Dev/openmaker/issues/1516)
can put the old row back in the window's state, where a later script
may see it once the outside field loses focus. Behavior with intervening
clicks, triggers, other windows and hosted files is inferred.

In the [local comparison](re/script-runtime.md#1324-portal-rows-s35-portals)
with unchanged positions, Delete Portal Row on a saved line changed
the totals and set the parent's
[RecordOpenState](https://github.com/OpenMaker-Dev/openmaker/issues/1774)
to 2. Revert restored the totals and returned the state to 0.
The pending deletion counts as two open records, the parent and
the saved line. Deleting the untouched blank row leaves both the
state and count at 0.

[RecordOpenCount](https://github.com/OpenMaker-Dev/openmaker/issues/1805)
counts each related record with pending changes once, plus the parent
if it is open. Set Field can change a saved line or start a draft
while RecordOpenState stays 0. Repeating the assignment on the same
line leaves the count at 1. Changing another line brings it to 2.
Changing one line and deleting another brings it to 3. The desktop
uses the current window's edits for both scripts and layout calculations.
Counts during typing, across windows and through multiple relationships
are inferred.

[Insert Text with Select](https://github.com/OpenMaker-Dev/openmaker/issues/1809)
on a selected saved row enters the related Number as Insert Calculated
Result does, under the same conditions (see
[a saved related row](#aggregates-on-a-saved-related-row)). As in the
local comparison, inserts on saved rows 2 then 1 each return 0 and
give state and count 2/2 then 2/3. Revert returns them to 0/0 and
leaves the stored records unchanged. On the blank creation row the
step [begins a line](https://github.com/OpenMaker-Dev/openmaker/issues/2017)
as Insert Calculated Result does. As in the local comparison, the
first insert there gives 2/1. Selecting the new line again leaves
the price, and a second insert into it gives 2/2. Count and Sum
keep the saved prices, and Revert returns to 0/0 with the stored
records unchanged. OpenMaker counts such a line once its field is left, when
a step or the user saves its value, and keeps counting it until it is
committed or discarded, even after a later Set Field replaces the
saved value. FileMaker was read only before and after that point, and
not for Set Field on such a line, so this rule is inferred. Insert
Calculated Result begins lines through the same draft and follows the
same rule, but its count was not compared with FileMaker. A later
insert into the line must name the field the line began with, or a
field a later Set Field assigned on the line once the window shows it,
which follows the rule for an
[assigned input](https://github.com/OpenMaker-Dev/openmaker/issues/1622)
on a line the user began. Into another field of the line, even one the
user typed into, it returns 3 and keeps what was typed.
Insert Text into a line begun by Set Field follows Insert Calculated
Result's rule for that case, which is inferred for Insert Text. Empty
text on a portal row is refused (3). Commit after these inserts, the
OnRecordRevert timing and aggregates on a line entered again are
unmeasured.

[Deleting the only draft](https://github.com/OpenMaker-Dev/openmaker/issues/1803)
leaves the parent open with state 2 and count 1. Commit Records or
Revert Record runs its record trigger and returns the state and count
to 0. With no other changes there is nothing to write. The record
trigger does not run for an untouched blank row. The behavior with
a refusing trigger, across a pause after deletion, in transactions,
on mobile, in hosted files and for deletion from the menu is inferred.

After Go to Field enters a portal field, Go to Portal Row with Select
releases that editor. [Continuing a paused script](https://github.com/OpenMaker-Dev/openmaker/issues/1780)
keeps the selected row unless the user changes the target. In the local
comparison, assigning a price twice and deleting the draft on blank
row 3 left both saved prices intact. FileMaker Pro resumed on a timer.
The same behavior with the Continue button is inferred.

A step that [leaves the portal](https://github.com/OpenMaker-Dev/openmaker/issues/1789)
releases that editor too: Go to Field with no target, or Go to Object
naming a missing object with error capture on. After Continue,
`Get ( ActivePortalRowNumber )` stays 0 unless the user entered a row
during the pause. This was not compared with FileMaker Pro and is
inferred.

In a related portal with a known order, Go to Portal Row
[without Select](https://github.com/OpenMaker-Dev/openmaker/issues/1798)
keeps the active field and repetition when the requested row number
still shows the same record, draft or blank row. No exit trigger runs.
In the local invoice comparison, both clients stayed in cost on row 3
and changed the draft price from 11 to 13. Saved and blank rows,
text selections and hosted files are inferred. A different record
at the same number still counts as a move.

When the step leaves the field, it chooses its destination before
the exit trigger runs. In a related portal with a known order, if the trigger
commits the chosen draft, the step follows the saved record. If the
trigger [discards the draft or deletes the chosen record](https://github.com/OpenMaker-Dev/openmaker/issues/1795)
and clears the row, OpenMaker keeps the number without a write target.
The move and a following Set Field return 101. Next and Previous count
from the retained number. The script can also choose another row
explicitly. This assumes the trigger stays on the same
parent and layout without redirecting focus.

This protects the first saved line. In the local invoice comparison
with Select, FileMaker Pro also returned 101 after the trigger discarded
the draft, but left row 0 active. Set Field then changed the first
saved price from 33 to 13. OpenMaker deliberately refuses that write.
Relative moves after the failure, a trigger that commits the draft
and deletion of a saved destination are unmeasured in Pro.

## Last in a desktop portal

For a non-repeating Text or Number data field on the portal row or on
an [item reached through it](re/script-runtime.md#a-related-item-beyond-the-portal-row),
[Last](https://github.com/OpenMaker-Dev/openmaker/issues/1537) follows
the active row. Selecting the row is enough. A blank creation row
gives empty. A row the window cannot identify gives `?` with error 3
(see [Desktop buttons in portal rows](#desktop-buttons-in-portal-rows)).
After leaving the portal, Last searches the related set for the last
nonempty value.

When a background click leaves a new line, [Last in OnRecordCommit](https://github.com/OpenMaker-Dev/openmaker/issues/1672)
includes the pending price and stored amount even though the active
row is 0. A direct reference reads the first saved line. Last
uses the relationship and field checks for List in local desktop
Browse mode. It requires a single new line for that occurrence,
prepared for commit with its inputs unchanged after field save.
Other eligible Numbers and the search past an empty value are
inferred. Reports and full-access scripts keep the ordinary
related set.

On a saved line, Last and a direct reference both see the typed
quantity or price immediately. On a line begun by typing, only the
direct reference does. [Last of that input](https://github.com/OpenMaker-Dev/openmaker/issues/1644)
stays empty until OnObjectSave starts, then sees the entry even
if the trigger refuses Go to Field. This applies to the first entry
of a Number under the saved-line editor checks, on a saved parent
in local desktop Browse mode outside a transaction. The trials used
a quantity with a named default and a price with a lookup. Other
eligible Numbers and exits without triggers are inferred. After
a retry, Last follows the replacement of a default quantity at
once. The same behavior for other Number defaults is inferred.
Other later edits and assignments during entry are unverified.

On the portal line itself, [Last of a stored Number calculation](https://github.com/OpenMaker-Dev/openmaker/issues/1588)
with one repetition also follows the selection. It reads the
recalculated amount after Set Field and gives empty on the blank
creation row. Last on a line begun by a script and other formulas
are inferred. Globals, other calculated fields, other types and repeating
fields keep their usual evaluation.
See the [portal trials](re/script-runtime.md#1324-portal-rows-s35-portals).

With several items per line Last reads the line's first related item
(inferred). Other relationships, longer paths, unstored calculations on
the parent, sorted and filtered portals, transactions, hosted files and
mobile use are also inferred.

## Desktop buttons in portal rows

A button in a portal row runs as a button outside portals does: its single
step, Perform Script included, with its parameter, in the same script runtime
(`om-gui` `app/portal_clicks.rs`, `scripting/host/portals.rs`). The click
carries the portal object, the record whose portal it is, and the row's
related record and number as Browse drew them, in the portal's own sort and
filter. The window's layout, record and file stay the script's context; the
related record never stands in for the parent record or for a record with
the same id in another table or file.

Before the parameter is evaluated, the worker makes that row the active
portal row, without a field. It finds the row again by its related record
among the portal's rows: in a portal of the relationship's order the row is
numbered where the record is now; in a portal that sorts or filters its rows
the number is the one Browse showed. `Get ( ActivePortalRowNumber )`, the
parameter, related field reads, Set Field into the portal's occurrence,
Delete Portal Row and Go to Related Record then use that record, through the
existing relationship routing, script write rules and commit. A row begun in
the creation row has no record yet. Related field reads in its context answer
what was typed or set into it (the window's draft): empty for a field it was
given nothing for, with no auto-entry or stored calculations, until an
ordinary commit previews them. The OnObjectSave script of the field the
user leaves by clicking the layout's background, the commit FileMaker Pro
26.0.3 was measured in, reads the row with what its own rules enter: its
match fields, and its auto-entered values and stored calculations as its
file's provider previews them (record-writes.md, "A new record's preview";
[#277](https://github.com/OpenMaker-Dev/openmaker/issues/277)). Browse shows them under what was typed from then on, and the commit
stores what the script read. A Tab or a click into another field previews
nothing [I: when FileMaker enters them then is unmeasured]. Its unstored
calculations evaluate over those values. Its own relationships find no
record, and its `Get` selectors answer as for no record. Nothing about it is
asked of the host (#1014). In a portal
that sorts or filters its rows, a clicked row and the row the user is in
are the record the window painted there: a stored record, a record begun in
the creation row, or the creation row itself. The triggers of the field the
user is in read it (#1027). Rows a script moves to (Go to Portal Row, Go to
Record) are numbered as Browse shows them, by the portal's sort and filter,
and keep their record from then on (#192). Browse and scripts skip a
portal sort key on another table when no relationship reaches its
occurrence. If no keys remain, both apply the [portal filter](https://github.com/OpenMaker-Dev/openmaker/issues/1421)
in relationship order. FileMaker Pro PDF exports showed that order for
an [unfiltered portal with a disconnected Date or Number key](portable-pdf.md#portals).
Filtered portals and script navigation are unmeasured in FileMaker Pro.
A portal or relationship sort also skips a key that explicitly names a
missing table occurrence. The remaining keys still apply. A key with no occurrence
uses the table being sorted, and a pending catalog delays the sort.
FileMaker Pro's handling of a missing occurrence is unmeasured
([#1420](https://github.com/OpenMaker-Dev/openmaker/issues/1420)).
Go to Related Record with
"Show only related records" and "Match current record only" keeps the
active row's record current in the destination found set when the set
contains it. A scrolling filtered portal contributes all saved filter
matches, including those before Initial Row. A non-scrolling filtered
portal contributes matches before Initial Row and the saved matches
within its visible rows. The effect of Initial Row and the non-scrolling
row limit on this found set are unmeasured in FileMaker. Only a sort or
filter that does not decode leaves the rows' order unknown, and steps
reaching the active row's record are refused (3).

When the path to an item goes through the active portal, a direct script
field reference reads the first item related to that line. Set Field
targets that same item, subject to the usual write checks. Go to Related
Record matching the current record selects that item. With "Show only
related records" the found set includes the other lines' items too.

In desktop scripts, [Count and List](https://github.com/OpenMaker-Dev/openmaker/issues/1545)
of a line field use the parent's related lines. On an item field they
use only the active line's items. A blank line gives zero and an empty
list. A draft line also has no items. A line whose record cannot be
identified fails instead (below). The [comparison](re/calc-values.md#portal-rows-on-an-intermediate-relationship-hop)
covered stored Text keys on saved lines and the blank creation row.
Other fields, draft lines, pending deletions and other functions that
expand a single related field are inferred.

On the blank creation row a direct read gives empty. With no saved line
or matching item, navigation returns 101 without leaving the parent.
Set Field also returns 101 if the last relationship disallows creation.
If it allows creation, OpenMaker refuses the write (3) because creating
an item through the active line is unverified
([#41](https://github.com/OpenMaker-Dev/openmaker/issues/41)).
The client refuses to write an item that has left the parent's related
set (3). If a portal's order is unknown and the row cannot be identified,
the read fails (below) and both steps refuse (3).

In desktop scripts [GetNthRecord](https://github.com/OpenMaker-Dev/openmaker/issues/1498)
numbers portal lines from the parent's related set, even on a blank row.
When that set is empty, a selected first row begun by Set Field supplies
position 1 before commit. A later draft does not replace the first match.
Other draft positions and an unselected draft are unverified.
For items reached through that portal it numbers only the selected line's
items. A blank creation row has none. A missing position gives error 14
and `?`. If the line is still a draft, the item set is empty (inferred).
A line that cannot be identified fails (below).
Only positions 1 and 2 on stored Text keys were compared for
the two-hop path. Other fields, more items per line and pending edits are
inferred.

In desktop scripts [Lookup](https://github.com/OpenMaker-Dev/openmaker/issues/1546)
and LookupNext give error 103 for a field of the active portal line,
even on the blank creation row. An item field reads the selected line's
first related item. A blank line has no item (401). A draft line also
gives 401 on an item field (inferred). A line the script cannot identify
gives 3 (below). Lookup uses its fallback when supplied for any of these
errors. Without an active row the search starts at the parent. Other
field types and multiple matches are inferred.
OpenMaker's [LookupNext](https://github.com/OpenMaker-Dev/openmaker/issues/1573)
still needs an exact match. [Layout calculations and portal filters](https://github.com/OpenMaker-Dev/openmaker/issues/1574)
can read the row directly and were not compared with FileMaker.

An active row the window [cannot identify](https://github.com/OpenMaker-Dev/openmaker/issues/1549),
in a portal whose sort or filter does not decode or at a position a
peer's change made stale, is not the blank creation row. Reads of its
own fields and of the items reached through it (direct reads and Last,
and on items Count, List, GetNthRecord and Lookup) give `?` with error
3 rather than empty or zero, so a script cannot take a failed read for
an empty line. At a stale position Set Field and Go to Related Record
give their own error, 101. A clicked row keeps its record until Refresh
Object forgets it. The blank creation row still reads empty and counts
zero, whether a click or Go to Portal Row chose it. In a portal whose
order does not decode, the row Go to Portal Row chose counts as the
creation row only where that order cannot move it. In a scrolling portal
it follows the saved rows: a sort that does not decode leaves its number
known, but a filter can change how many saved rows come before it (even
a filter that decodes can read the row number, which follows the sort).
There it counts only when no related record is left past the initial
row. In a portal that does not scroll it comes before the saved rows.
Each read checks that it is still at that number and fails (3) if not.
Set Field and Go to Related Record still refuse that row (3). What
FileMaker reads in these cases is unmeasured.

[FileMaker Pro trials](re/script-runtime.md#a-related-item-beyond-the-portal-row)
covered one item per line, two relationships in a local file and "Show
only related records" on. The Set Field trials reverted the assignments.
Committing them, other field steps including container inserts, longer
paths, multiple or missing matches, sorted or filtered portals, pending
edits, unstored calculations on the parent, other window and layout
options, hosted files and OpenMaker Go are inferred. Matching the whole
found set ignores the active line.

Hidden objects, undecidable stand-ins, objects whose hide condition is still
being calculated and the creation row's template take no clicks, as before.
A click that waits first (the focused field's exit triggers, the save of the
user's typing, or the move to another record's row in List view with its
triggers) is matched again to its row by the related record when its button
next paints shown. It never uses the old row number. It is dropped, without
running, when the trigger refuses, when the row, the button or the portal is
gone, hidden or replaced, when the layout, record, mode or window changes, or
when the user does anything else first. The worker then refuses, before
anything runs, a row whose record is no longer one of the portal's related
records, a portal no longer on the layout, and a click outside Browse mode.

In Browse, Revert Record leaves the [active portal row](https://github.com/OpenMaker-Dev/openmaker/issues/1499)
and its field even when there is no edit to undo. Go to Field then
enters the first displayed row. A failed move past the end keeps that
row. OpenMaker runs the entered field's OnObjectExit. That trigger
behavior, other initial rows, hosted files and Revert with a dialog
are inferred. An unchanged record keeps focus on a field outside a
portal or a portal object with no active row. FileMaker's behavior in
those cases is unmeasured. See [portal focus between desktop scripts](#portal-focus-between-desktop-scripts).

Limits:

- A portal of the layout's own table occurrence (the found set) refuses
  its row buttons.
- Popover buttons in portal rows and nested portals still take no clicks.
  Segments of a button bar in a portal row take clicks as buttons there
  do ("Desktop button bars").
- In a portal that sorts or filters its rows, the worker checks that a
  clicked row's record is still related, not that the portal's filter
  still admits it, and keeps the number Browse showed for the rest of the
  script.
- What FileMaker reports in a portal button's script for `Get (
  ActiveLayoutObjectName )`, `Get ( RecordNumber )` in the parameter, and
  whether the row stays active after the script, has not been measured.
  In OpenMaker the Commit Records step clears the remembered row. A
  user save alone can leave it active (inferred). See the
  [portal focus rules](#portal-focus-between-desktop-scripts).
- Native FileMaker acceptance is unmeasured. The Claris pages of `Get (
  ActivePortalRowNumber )`, Delete Portal Row and Go to Related Record
  describe the active row but not a button click in a row. Verification
  uses synthetic fixtures (`om-gui/tests/client_portals.rs`,
  `browse_portals.rs`).
