# OpenMaker Server storage

How OpenMaker Server keeps hosted files: its two storage engines, the
interface between them and the rest of the server, and what is built on the
store engine (replication, design history and deploys, SQL). All of it is
OpenMaker's own design. FileMaker Server works differently inside
([hbam-writer.md](re/hbam-writer.md) 6.1), and nothing here is compared with
it except the contract in section 2.

**Status: design.** The file engine (`crates/om-server/src/store.rs`)
hosts every file. Of the engine interface, the write
operations are built: every change the server makes to a hosted file or
its lock table goes through them, and every save's outcome is reported
(section 5). Views are built, and every reader outside the operations'
own reads reads through them: downloads, finds, logins, thumbnails,
op88's check of a library, Describe Security, the desktop's private
host, a schedule's login and server scripts, whose finds inside a
transaction read an overlay view. `export` is built, and backups and the
desktop's Save a Copy as make their copies with it. What the engine says
of a file that is not a version's (whether it takes changes, its file on
disk) it offers itself. The operations' own reads still hold the file
engine's store (section 5, "Moving the other readers"). Still to come:
`import` and `capabilities` (section 5). Of the store engine, `om-store`
holds the `state` file (section 6.1), the log with its segments and the
entries applied to the state's trees (6.2, 6.3), the page trees (6.4),
the page file with its checkpoints, restore points and the open that
chooses a checkpoint (6.7), groups (6.9), the consensus core and a
cluster member's store for a fixed set of members (7.1, "As built"),
and the simulators (12); `om-server` reads a file's tree in it as a
view, imports an `.fmp12` into one and exports it again (section 5,
"The store engine's file"), and the server hosts its files from it
read-only when started with `--engine store` (section 11): a store of
`om-store`'s whose open replays its log, each file imported into it at
start by a group of the log's entries and read through its views, every
change refused. The store's write side behind the engine
interface, clones, repair and the rest of replication (7.2 to 7.6), and
everything else in sections 6 to 12 not named here are specified here
and not built.
[#673](https://github.com/OpenMaker-Dev/openmaker/issues/673) lists the
work. A section is rewritten in place when its part is built.

## 1. Why a second engine

The file engine loads each hosted `.fmp12` whole into memory as its key
tree and writes every change back as a complete new file, renamed over the
old one, while it holds the file's write lock (`Store::save`,
`Hosted::save_change`). That is simple and never leaves a half-written file.
Its costs grow with the file:

- a commit costs a rebuild and a flush of the whole file, and every other
  client of the file waits for it;
- a hosted file takes about three times its size in memory;
- the only thing to replicate, back up or keep as history is a whole file.

The measurements are in
[#673](https://github.com/OpenMaker-Dev/openmaker/issues/673). They are
of synthetic files (one table, eight 64-byte text cells per record, no
indexes), with the save timed outside the server; the factor of three is
the tree held in memory against the file's size, not the peak during a
save, which is higher. The store engine removes these costs. The file
engine stays: it serves local files in the desktop client
(`om_server::LocalHost`, [architecture.md](architecture.md), "Local files
use the hosted path"), it is the default until the maintainer switches it,
and the store engine is tested against it (section 12).

## 2. The contract

Both engines keep these, and a difference between them is a bug:

1. **The wire.** For the same sequence of requests, a client gets the same
   bytes: downloads, find results, record ids, serial numbers, modification
   counts, lock grants and refusals with their error codes, and
   notifications. FileMaker Pro cannot tell which engine it talks to. This
   covers requests that succeed and refusals the protocol defines. What a
   client sees when storage itself fails is specified in section 5.
2. **Always an `.fmp12`.** A hosted file can be exported at any time as an
   `.fmp12` that FileMaker opens. It holds what the file engine's save of
   the same tree holds: every node with its kind and value, empty lists
   included, written as the file writer writes it (a value over 1,000
   bytes in pieces, a list with an empty value as a bare list, section 5,
   "The refusal before logging"). Its page 0 is
   the imported one except for the fields a writer maintains, the
   clean-close flag and the change number
   ([hbam-writer.md](re/hbam-writer.md) 5.1). Container data FileMaker
   keeps in files beside the `.fmp12` is exported beside it (section 8).
   One exception: a file hosted read-only because it holds content the
   writer cannot write is exported as the bytes it was imported from
   (section 6.10), and opens in FileMaker only if those did.
3. **Nothing dropped.** Keys and values the server does not understand are
   kept and exported as they came.
4. **Stored means durable.** A reply that says a change is stored is sent
   only after the change is on disk (on a cluster: once it is committed,
   which rests on a majority of servers each having acknowledged it
   durable, section 7.1). An operation has one of three outcomes: stored, and the reply
   says so; not stored, with nothing of it left, and the reply says so; or
   unknown to the client, when the server stopped, lost its place in the
   cluster or could not confirm a flush before it could answer. In the
   third case the client gets no success reply, and the change is there
   whole or not at all.
5. **Explicit refusals.** What an engine cannot do fails with an error,
   never as a silent success (AGENTS.md rule 4).

Rule 4 is about what the engine does before it answers. A single server
finds damage its disk does to what it confirmed (section 6.12) but cannot
repair it; backups and a cluster do.

What is OpenMaker's own and may differ from FileMaker Server: everything
on disk, how many servers hold a file, what the Admin Console and
`om-author` offer on top.

## 3. Overview

```text
 FileMaker Pro, OpenMaker clients       SQL clients        Admin Console, om-author
        | RCFMP12                           | Postgres protocol     | commands
 +------v-----------------------------------v-----------------------v---------+
 | Sessions: sign-in, privileges, staged uploads, paging        (om-server)   |
 | Reads from a view            Write operations, one at a time per file      |
 +----------------------------------------------------------------------------+
 | Engine interface (section 5)                                               |
 +-----------------------------+----------------------------------------------+
 | File engine                 | Store engine (om-store, section 6)           |
 | one .fmp12 per file,        | change log, copy-on-write page trees,        |
 | whole in memory,            | views, checkpoints, clones;                  |
 | whole-file save             | replicated by consensus (section 7)          |
 +-----------------------------+----------------------------------------------+
```

The engine is chosen for the whole server when it starts (section 11).

## 4. The data model

A hosted file is its **key tree** ([file-format.md](re/file-format.md) 3):
nodes addressed by a path of byte-string segments, each node a leaf with a
value or a list of children. No file FileMaker wrote has a node that is
both ([hbam-writer.md](re/hbam-writer.md) 2.2), and the writer refuses one.
Siblings sort by the plain byte order of their segments, a shorter segment
before a longer one it begins (file-format.md 3.6). What a file can hold is
defined once, by `om_hbam::writer` (`MAX_SEGMENT`, `MAX_DEPTH`, items a
4,096-byte page can hold; architecture.md, "What the file can hold").
Large values are already split by the format into pieces of 1,000 bytes
that are children of the value's node (file-format.md 3.6).

Both engines keep this model. The store engine does not convert a file
into tables of its own:

- the protocol works on it: FileMaker Pro downloads subtrees by path in the
  file's own slot encoding ([network-protocol.md](re/network-protocol.md)
  5.6.6), and uploads record subtrees ([write-path.md](re/write-path.md));
- rule 3 of the contract holds without a codec for every catalog;
- export is a walk of the tree.

Besides its tree, a file has its **page 0** and its name. Tables, columns
and SQL types are views computed from the tree (section 10), never the
stored form.

**Path groups.** For history and deploys (section 9) the paths of a file
are sorted into groups. The grouping is OpenMaker's and changes nothing
about how a file is stored.

| Group | Holds | Changed by |
|---|---|---|
| Design | tables, table occurrences, relationships, field definitions, layouts, themes, scripts, custom functions, custom menus and menu sets, value lists, privilege sets, extended privileges, fonts, the file library, data sources, base directories; each catalog's display order and settings, and the entries its index keeps per member of what a tool shows of it | developers |
| Data | each table's records, indexes, record list, counters and global values; container data and library reference counts; the data keys inside design members: a serial field's next value, a table's and a field's data version, pending field work; each catalog's last issued id; an occurrence's saved found set | users, and the host for them |
| Access | accounts, file access authorizations | administrators |
| Secret | a credential stored inside a design member: a password, a private key, a client secret or an API key a script step or a button's step keeps, and the account name beside it in a step that signs in | developers |
| Derived | what FileMaker computes from other paths and no tool shows or lets a person set: checksums (a privilege set's also covers the file's creation stamp), digests, name lists, counts, routes and dependency lists | whoever writes what they come from |

The rules are one table in code, `om_hbam::design_paths::rules()`, each
with what its paths hold and the `docs/re/` section that says so. They
are by path, not by catalog member, because a member can hold both: a
serial field's next value is a key inside its field definition
([write-path.md](re/write-path.md) 3.2) and is Data. A rule covers its
path and everything below it, and the longest rule that matches a path
decides. Paths are written with hex segments, as schema-path.md writes
them (scripts are `[11]`, the security catalogs `[17]`). A catalog that
is one group as a whole has one rule. A Design catalog has one rule per
key of its index `[cat, 1]` and per first-level key of its members
`[cat, 5, id]`, those every catalog shares
([schema-path.md](re/schema-path.md) 5.1, 8.1) and those its spec names.
A table's data key `T` is a serial key ([query-program.md](re/query-program.md)
2.6) of any length with an id from 128 up to 1,065,088 (`d0 00 00`), an
occurrence's `O` one from 1,065,088 on: tables are numbered from `80 01`
and occurrences from `d0 00 01` (schema-path.md 5.2, 5.3), and the
boundary between them is inferred from those first ids. At catalog
level, with the keys of Design catalogs that are another group (`*` a
member's id; a test keeps this table equal to the code's):

| Paths | Holds | Group | Objects | Spec |
|---|---|---|---|---|
| `[cat, 01, 00]` | the last issued member id, in every catalog's index | Data |  | schema-path.md 5.1 |
| `[cat, 01, 01]` | the name list, keyed by the members' names, in every catalog's index | Derived |  | schema-path.md 5.1, 5.6 |
| `[cat, 01, 04]` | the member count, in every catalog's index | Derived |  | schema-path.md 5.1 |
| `[03, 10]` | base tables | Design | table | schema-path.md 5.2 |
| `[03, 10, 05, *, fb]` | the table's data version, raised when a change affects stored values | Data |  | schema-path.md 5.8 |
| `[03, 11]` | table occurrences | Design | occurrence | schema-path.md 5.3 |
| `[03, 11, 01, 08]` | the routes between occurrences, computed by the client | Derived |  | schema-path.md 5.3 |
| `[03, 11, 01, 0e]` | the fields' dependencies through relationships (DBDepend) | Derived |  | schema-path.md 5.3 |
| `[03, fb]` | relationships | Design | relationship | schema-path.md 5.4 |
| `[04]` | layouts | Design | layout | layout-model.md 10.5, 10.6 |
| `[04, 01, 07]` | each layout's entry: its occurrence, menu set, name and flags; each entry is part of its member's object for edits, of the catalog's for design revisions (section 9) | Design |  | layout-model.md 10.6, 10.11 |
| `[06]` | themes | Design | theme | layout-model.md 7.5 |
| `[06, 01, 07]` | an empty entry for each theme; each entry is part of its member's object for edits, of the catalog's for design revisions (section 9) | Design |  | layout-model.md 7.5 |
| `[10]` | custom functions | Design | custom_function | calc-encoding.md 8 |
| `[11]` | scripts | Design | script | scripts.md; script-steps.md 1 |
| `[11, 01, 07]` | each script's name and flags as Script Workspace shows them (its full-access badge); each entry is part of its member's object for edits, of the catalog's for design revisions (section 9) | Design |  | scripts.md, "The catalog index" |
| `[11, 01, 08]` | the digest of the member cache | Derived |  | scripts.md, "The catalog index" |
| `[17, 01]` | accounts | Access |  | session-identity.md 1, 3; local-files.md 3 |
| `[17, 02]` | privilege sets | Design | privilege_set | session-identity.md 2 |
| `[17, 02, 01, 07]` | a member list: an empty leaf per member, keyed by its key | Derived |  | file-format.md 3.7 |
| `[17, 02, 01, 08]` | the sets by checksum | Derived |  | session-identity.md 4.1 |
| `[17, 02, 05, *, 04]` | the checksum, over the set and the file's creation stamp | Derived |  | session-identity.md 4.1, 4.4 |
| `[17, 03]` | extended privileges | Design | extended_privilege | session-identity.md 4.2 |
| `[17, 03, 01, 07]` | a member list: an empty leaf per member, keyed by its key | Derived |  | file-format.md 3.7 |
| `[17, 03, 05, *, 04]` | the checksum | Derived |  | session-identity.md 4.2, 4.4 |
| `[17, 04]` | file access | Access |  | session-identity.md 4.3 |
| `[19]` | fonts | Design | font | layout-model.md 8 |
| `[19, 01, 07]` | a member list: an empty leaf per member, keyed by its key | Derived |  | file-format.md 3.7 |
| `[1f]` | file library | Design | library_item | containers.md 1 |
| `[1f, 01, 06]` | the glyph index: the members that are glyphs; each entry is part of its member's object for edits, of the catalog's for design revisions (section 9) | Design |  | containers.md 1.2 |
| `[1f, 01, 07]` | the member list; each entry is part of its member's object for edits, of the catalog's for design revisions (section 9) | Design |  | containers.md 1.2 |
| `[1f, 01, 08]` | the MD5 index | Derived |  | containers.md 1.2 |
| `[1f, 05, *, 04]` | the MD5 of the data | Derived |  | containers.md 1.3, 2.2 |
| `[1f, 05, *, 12]` | the reference count | Data |  | containers.md 1.3, 5 |
| `[20]` | data sources | Design | data_source | file-metadata.md 1.1 |
| `[21]` | value lists | Design | value_list | file-metadata.md 6 |
| `[21, 01, 06]` | the name list by type: the list's type, then its name's sort key, holding its key | Derived |  | file-metadata.md 6.1; file-format.md 3.7 |
| `[21, 01, 07]` | a member list: an empty leaf per member, keyed by its key | Derived |  | file-format.md 3.7 |
| `[26]` | base directories | Design | base_directory | containers.md 8.1 |
| `[40]` | custom menu sets | Design | custom_menu_set | file-format.md 3.4 [I] |
| `[40, 01, 07]` | a member list: an empty leaf per member, keyed by its key | Derived |  | file-format.md 3.7 |
| `[41]` | custom menus | Design | custom_menu | calc-encoding.md 8 |
| `[41, 01, 07]` | a member list: an empty leaf per member, keyed by its key | Derived |  | file-format.md 3.7 |
| `[T, 03]` | fields | Design | field | schema-path.md 5.5 |
| `[T, 03, 01, 06]` | the name list by type | Derived |  | schema-path.md 5.5 |
| `[T, 03, 01, 0e]` | the fields' triggers and dependencies | Derived |  | schema-path.md 5.5, 5.10 |
| `[T, 03, 01, fd]` | work pending on the table's records, which the host does and deletes | Data |  | schema-path.md 7.2 |
| `[T, 03, 05, *, 0c]` | the next serial number | Data |  | schema-path.md 5.5; write-path.md 3.2 |
| `[T, 03, 05, *, fb]` | the field's data version, raised when a change affects stored values | Data |  | schema-path.md 5.5, 5.8 |
| `[T, 1f]` | table libraries | Data |  | containers.md 1.1 |
| `[02]` | the file's status: format, version, history, locale, File Options, icons, page setup, creation stamp | none |  | file-format.md 3.4; file-metadata.md 2, 3 |
| `[1a]` | the file's own icon image (KOrigThumbImg) | none |  | file-format.md 3.4; containers.md 2.3 |
| `[T, 00]` | the table's last issued record id | Data |  | write-path.md 5.1 |
| `[T, 01]` | the field value indexes | Data |  | write-path.md 5.5 |
| `[T, 05]` | the records | Data |  | write-path.md 5.2, 5.4 |
| `[T, 08]` | the global fields' stored values | Data |  | calc-values.md, "Global values"; script-runtime.md, "Globals" |
| `[T, 0d]` | the record list | Data |  | write-path.md 5.3 |
| `[O, 07]` | the saved found set, sort, current record and last find | Data |  | file-metadata.md 11 |

A step's credentials are found by step rules, which need the member: the
slot `[00 n]` (script-steps.md 4.2) of a step's data that holds a
password depends on the step, whose id is in the script's step list
`[11, 5, S, 04]` or the button's object in the layout's object store
`[4, 5, L, 07]` (layout-model.md 5.3.3). A step keeps its data at
`[11, 5, S, 05, K]`, a button at `[4, 5, L, 05, O, 11]`. Of a credential
slot its calculation `05` is Secret (the specs name these credentials as
calculations), and its text `01` if it has one; the slot's number `03` is
another setting (Create PDF's slot 7 also holds "allow screen reader"). A
credential slot holds no value of its own (no spec gives one); one that
does is not in its shape. A profile is Secret whole, whatever its type
word: an ODBC profile holds a user name and password beside its query
(11.5), and profiles are not read here. A path whose subtree holds a
Secret path (the slot, the member) is Secret too. "Not Secret" means
identified and known not to hold a credential: when a step is not
identified with certainty, every slot of its data is Secret whole. The
step rules mark the two-byte slots of a step's data and its profile; the
own value of a data node, or a key in it that is neither, is not marked
and keeps its path rule. The classifier sits below the decoders
(`om-scripts`, `om-layout`) and cannot call them, so it reads as they do
or more strictly where it reads, and what it cannot read as they do is
Secret (`om_hbam::design_paths::STEP_SECRETS`; a test keeps this table
equal to the code's). This reading is for the report and for deploys;
design revisions and comparisons do not look into step data at all
(section 9):

| Step | Slots whose calculation `05` (and text `01`) is Secret | Spec |
|---|---|---|
| 63 Send Mail | 10 the SMTP user name; 11 the SMTP password; 16 the Google OAuth service account; 17 the Google OAuth private key; 20 the Microsoft OAuth client id; 21 the Microsoft OAuth client secret | script-steps.md 12.3; catalogs/script-step-params.csv |
| 83 Change Password | 0 the old password; 1 the new password | catalogs/script-step-params.csv |
| 134 Add Account | 1 the password | catalogs/script-step-params.csv |
| 136 Reset Account Password | 1 the new password | catalogs/script-step-params.csv |
| 138 Re-Login | 0 the account name; 1 the password | catalogs/script-step-params.csv |
| 144 Save Records as PDF | 7 the password to open [I]; 8 the password to control [I] | script-steps.md 11.7, 12.2 [I] |
| 211 Trigger Claris Connect Flow | 3 the authentication | catalogs/script-step-params.csv |
| 212 Configure AI Account | 3 the API key | script-steps.md 12.2; catalogs/script-step-params.csv |
| 227 Configure RAG Account | 3 the API key | script-steps.md 12.2; catalogs/script-step-params.csv |
| 242 Print PDF | 1 the password | catalogs/script-step-params.csv |
| 243 Create PDF | 7 the password to open; 8 the password to control | script-steps.md 12.2 |
| 244 Append PDF | 7 the PDF's password | script-steps.md 12.2 |
| 246 Open PDF | 7 the PDF's password | script-steps.md 12.2 |
| any step | its profile `86`, whole, whatever its type word (an ODBC connection profile holds the user name and password, and profiles are not read here) | script-steps.md 11.0, 11.5 |
| a step not identified with certainty | every slot, whole: no step list or object store, one that does not decode to its end (a protobuf field om-layout's reader refuses or reads otherwise included), a data key that is no serial key or that two descriptors or buttons give different steps, a button whose step fields disagree, a step id the step catalog does not have (0 included), a data key no step names, a credential slot not shaped as script-steps.md 4.2 gives (a value of its own included); and a script or layout member or attribute record, whole, with a key of more than one byte that reads by number as one the decoders look up there (`[00 04]` as the step list `04`) | script-steps.md 2, 4.2; catalogs/script-steps.csv |

There is no grouping by path alone: `om_hbam::design_paths::group_in`
takes the tree, since a path-only answer of Design for a stored password
could be taken as final.

What the rules cannot see is not Secret. The rules reach the first-level
keys of members and catalog indexes and the slots above; below them
everything is that rule's. A password typed into a calculation, a URL
with credentials in Insert from URL's options or a cURL option, or a key
in a custom function is ordinary formula text and Design. A credential
under a key no spec names (a data source's connection settings, if a
file has them) is in no group: like every path in no group it stays in
its object's edit token, and the object has no design revision (section
9). A custom menu item that runs a step, and a button in a table view
`[4, 5, L, 0d]`, are not looked into; a custom menu's items are under its
unexplained key `02`, in no group.

A path in no group is the file as a whole (`[2]`, `[1a]`), or a key no
rule names: no spec says what it is, so it is not guessed. Neither is an
error. `[2, 18]`, File Options, holds file-level design (the layout and
the script triggers a file opens with) beside local preferences; it is
left with the file as a whole on purpose, so history does not record it
and deploys do not carry it. A path in no group is exported, and never
deployed; a member that holds one is not deployed over an existing one
(section 9). A path above the rules (a catalog, a member, a table's data
key) holds paths of several groups and has no group of its own: a write
that replaces one is classified by the paths below it. The report
(`cargo run -p om-hbam --example design_paths -- <file>`) lists the
paths no rule covers by shape, and the catalog members that are no
design object; the keys of FileMaker Pro 26's starter files that no spec
explains are listed in [file-format.md](re/file-format.md) 3.7. Two
index keys there are grouped Derived because the files show they hold
nothing the members do not: a member list `07` in six catalogs, whose
keys are exactly the members' keys, and the value lists' name list by
type `06`. That FileMaker rebuilds them from the members rather than
reading them is inferred.

## 5. The engine interface

The rest of the server reaches a file's contents only through this
interface. It has three parts.

**Status.** The write operations are built, with the file engine behind
them (`crates/om-server/src/engine/`), and every change the server makes
to a hosted file or its lock table is one: a client's op70, op71, op72,
op60, op61, op62, op65, op13, op73, op86's schema instructions and stored
indexes, op87, op88, and op240's edits and its Save; a server script's
reservations, serials, stored indexes, commit (with the container data it
stores and counts), Set Next Serial Value, locks on a record and on the
accounts catalog and their releases, account steps and the save at its
end; the release of a session's locks when its connection ends, it logs
out of a file or closes it, or a server script's session ends; the
desktop's own Change Password and its saved found sets; and the deferred
field work a file is opened with, with its save. Only the engine can take
a file's store for writing or change its lock table (`engine::Writer`),
and code elsewhere that tries does not compile; everyone else gets the
lock table to read (`Hosted::lock_table`), and a whole-file copy is an
export (`engine::export`, below), which opens the file on disk only to
read it (`Store::open_saved`). The exceptions:

- test switches: `Hosted::fail_commit_saves` and `Hosted::fail_saves`
  (debug builds, behind `ServerHandle::failing_commit_saves` and
  `ServerHandle::failing_saves`), which set a flag of the store and never
  its tree, and `engine::Writer::for_tests` (test builds);
- reads that hold the lock table: a connection's count of its locks, and
  a debug-build test that holds every lock table to panic on purpose;
- the file's path and folder, which no type can keep from being opened
  for writing: `Hosted::path` is read for log lines, `Get ( FilePath )`,
  the file's size, the Documents folder of a server script and the
  folders backups resolve; `Hosted::at` (and `Slot::file_at`) is read by
  backups, which look up the file's entry, by exports, which open the file
  read-only (`Store::open_saved`), and by the engine's saves. Nothing
  outside the engine's saves writes through either.

Views are built, with the file engine's behind them, and these readers
read through them: downloads (op90, op15, op92), finds (op86), logins
(op80), thumbnails (op96), op88's check of the library it stores into,
Describe Security (op240), the desktop's private host (its suggested
account, stored login and logged-in account) and a schedule's login.
What the engine says of a file that is not a version's (whether it takes
changes and why, which file on disk it last read or saved) it offers
itself ("The engine's state of a file", below). `export` is built
("Exports", below): it copies the file on disk where that holds the
version and walks a view otherwise, and backup schedules and the
desktop's Save a Copy as make their copies with it. Every operation
reads and writes through its transaction alone ("The operations'
transaction", below); op73's field work and the deferred work a file is
opened with were the last to move
([#808](https://github.com/OpenMaker-Dev/openmaker/issues/808); "Moving
the other readers", item 5). The server runs one engine for all
its files, chosen when it starts (`--engine`, section 11): the file
engine, or the store engine, which hosts each file read-only from a tree
in its store folder, imported from the `.fmp12` when the server starts
("The engine" and "The store engine's file", below).

**Views.** A view (`engine::View`) is one fixed version of one file's
tree. Nothing a view returned changes later. It answers:

- `node(path)`: one node without what is below it (`engine::Head`):
  whether it opens a list (it was written as a push, or it has children)
  and its own value. A node that opens a list and holds a value is both
  (section 4);
- `subtree(path, limit)`: a node and everything below it, as an owned
  tree's form, refused (`ReadError::TooLarge`) when it would take more
  than the limit its caller states, counted as `om_hbam::tree::memory`
  counts an owned tree. `NO_LIMIT` says that the caller holds it whole
  whatever its size;
- `children_page` and `subtrees_page`: up to a number of the children of
  a node, each alone or with its subtree, in key order or against it,
  from a segment included or excluded (or from the first or the last),
  and whether more may follow. A view may give fewer than asked;
- `walk_page`: up to a number of the nodes of a depth-first walk of a
  subtree, each with its depth below the walk's own node (`Step`), from
  the start or after the node a page ended with, and that node's path
  when more may follow;
- `version()`, and `changed_since(path, version)`: whether anything at or
  below the path changed after that version, never false when something
  did.

Readers use the iterators `children`, `subtrees` and `walk` (on
`dyn View`), which ask the view for the next page when they reach the end
of one: a call through the trait per page of 256, not per node, and no
reader holds more of a list than a page. Every read returns a `Result`.
`ReadError::Unreadable` names a part of the version the engine could not
read (section 6.12); the file engine never answers it.

What a read returns borrows the view (`Cow<'v, _>` for `&'v self`): it
never outlives the view, and a reader that keeps something past the view
copies it. The file engine lends its tree, so it copies nothing a reader
does not ask to own; an engine that reads pages gives owned values, and
between calls holds no more than its version's root page and the pages
from it to one leaf, where its last listing or subtree read stood, never
what it has returned.

A reader takes a reading of a file (`FileEngine::read(file) ->
engine::Reading`), which holds one version for as long as the reader
keeps it, and reads through `engine::Read`: the view, the state derived
from it (below), what reads leave waiting for a write (`engine::Waiting`:
the member keys GenerateMemberKey issued and the indexes finds built on
demand, which the file engine takes into a draft, module doc of `engine`,
"Drafts"), and whether the file is hosted read-only. On the file engine
the view (`engine::FileView`, over `engine::TreeView`) holds the store's
read lock, as `Hosted::read_store` did, so a reading costs what that lock
costs and lends the store's own tree. Its version counts the times the
store was taken for writing, and it answers `changed_since` for the whole
file. Versions compare only within one load of a file: a file closed and
opened again is a new store, counting from 0 again, and its derived state
says which load it belongs to (`Derived::instance`). On the store engine a view will never wait for a writer. Downloads
(op90) are plain reads of a view in both engines. That they take no
lock, where FileMaker Server takes a read lock that waits (schema-path.md
4.5), is how OpenMaker Server works today and is not part of this design.

The readers that read through views:

- op90 and op15 (`connection::downloaded`). A list no privilege filter
  applies to is written in the wire form as the view walks it
  (`engine::wire`, `om_hbam::tree::WireWriter`, which gives the bytes
  `Node::to_wire` gives), never held as a tree. A node a filter applies to
  (an account's view limits, `views::ViewFilter`; a restricted account's
  own account member) is copied whole and filtered under the lock and
  written after it, as every download was before, its view limits taken
  once it is copied, as before, so that a limit's formula reads the clock
  at the same point. A key that holds a value is answered with it;
- op92 (`connection::selected`): the parent's own node, and each key of
  the list looked up and copied whole. A key no larger than one before it
  in the list is passed over, so that a list out of order or repeating a
  key selects what walking it beside the children did before;
- op86 (`connection::run_query`, `QuerySource`): `om_query::Source` over
  a read. Its catalog is the derived state's; a node is the view's
  subtree, filtered as before; a field's index is listed (below); an
  index built on demand reads each record as the view lists it
  (`derived::index_on_demand`); GenerateMemberKey reads the catalog's
  index nodes (`derived::issue_member_key`). `Source` gained
  `record_ids`, a table's record list read entry by entry (`[T, 0d]`;
  its default, which `HbamFile` keeps, decodes `Source::node`'s node), and
  `children`: a node's children listed a page of keys at a time in key
  order from a bound, and a child with what is below it only by its key
  (`om_query::Listing`, through `View::children_page`, heads only, and
  `View::subtree` of the one entry: `connection::ViewListing`), where no
  account filter reaches the node (`QuerySource::filtered`), and the node
  whole through `Source::node` otherwise; and `head`, a node without its
  children, always from `View::node`: where a filter reaches the node,
  from what the filter would leave of it (`ViewFilter::head`: missing, or
  without its value where the filter empties it; a node with children is
  a pushed list in either engine, so removing children leaves it one),
  never from its subtree, but for the record a view limit at or below a
  record is evaluated on. A record is noted withheld for the session (the
  guard of #670 on its later edits, `views::Withheld`) when it is served
  that record without its values: by a read of the record or of anything
  below it whose limit is false, a head read of the record included (its
  own node is what it is served). A head read of the records list, the
  table or the root serves no record and notes none, where a whole read
  of them notes each record it withholds; OpenMaker's choice.
  `om_query::Index` reads a field's index so: a lookup by key is one page
  of one key and reads no entry's records, a range or a full read pages
  through the keys it passes (8 a page, growing to 256), an entry's
  records are read only when an instruction takes that entry, within the
  work the program has left (`View::subtree_within`: the store engine
  counts each node as the program counts it and refuses at the first past
  either counter, so that an entry past the work left is never built
  whole, and the program fails at its work limit; the file engine lends
  the entry and the program's count refuses it; `Noted` keeps no such
  refusal as a failed read), and no instruction needs an entry by its
  position (the module doc of `om-query`'s `index`). An index held
  whole (a file on disk, a source without listings, an index built on
  demand) is read as before, its order checked once, its keys found by
  binary search, and its work counted as before, instruction for
  instruction (`exec::tests::whole_indexes_count_what_they_counted_before_listings`).
  What a view limit hides (a view-limited table's indexes and container
  library, below the file's own library: `ViewFilter::withholds`) is not
  read at all. NodeExists and GetKey read the node they name alone
  (`Source::head`; `exec::file_node`). What `om-query` still asks of
  `Source::node` whole: a record's cell (`Indexes::stored_text`), a node a
  filter reaches, and each node on the destination of UploadMultiple,
  read whole (a long value's pieces included) to refuse a write beneath a
  value and counted as one node and its own key and value
  (`exec::upload_multiple`). The view filter evaluates a view limit on
  the record as stored (`ViewFilter::viewable`, a record whole);
- a server script's find (`scripts::host::FindSource`): `om_query::Source`
  over a read, its catalog the derived state's, a node the view's
  subtree, a field's index and a table's record list listed as op86's
  (no account filter applies), an index built on demand as op86's, and
  no GenerateMemberKey;
  a find inside a transaction reads an overlay of the version ("The
  overlay view", below);
- op80 (`connection::login`): the account the login names, looked up in
  the derived state's accounts (`Derived::account`, "Derived state"
  below) as it was looked up before, by its name in any case. Its password
  is checked (`hosting::check_password`) once the reading is let go, so a
  login holds the store's read lock only for the lookup. What is checked
  and in which order is as before: the login limits, the account, its
  password, hashed once whether or not the name is an account's, and then
  whether the account may log in;
- op96 (`connection::thumbnail`): whether the account's view limits
  withhold the table's container data, and whether the library holds the
  member (`containers::thumbnail_key`, the member's own node); then, when
  no thumbnail of it in that box is cached, its master image
  (`containers::thumbnail_image`, `thumbnail::master`: each image stream
  in turn, read whole, until one is there). The cache is looked up
  between the two reads, outside both. The image is rendered and cached
  after the reading is let go, as before, and the cache still forgets a
  library's thumbnails when a write releases or empties the library. A
  thumbnail read before such a write and cached after it outlives that,
  as it did before
  ([#741](https://github.com/OpenMaker-Dev/openmaker/issues/741)); keyed
  by the version each member was read at, as an engine whose views do not
  wait for writers needs it anyway, the cache would not keep it;
- op88's check that the session may store into the file's own library
  (`connection::container_library_writable`): the base tables of the
  derived state's catalog;
- Describe Security (op240, `security::catalog`): each record of the
  accounts `[23, 1, 5]`, privilege sets `[23, 2, 5]` and extended
  privileges `[23, 3, 5]`, listed one key at a time and decoded as it is
  read, one record held at a time, with only the members it decodes, each
  read as its decoder reads it: heads and keys first, a member's subtree
  only where a decoder uses it, and nothing the reply discards. A value
  its decoder takes as one (an account's kind `02`, status `0a` and set
  `0b`, a set's record flags `02` and lifetime `0c`) is read as the
  member's own value, and its children, a value in pieces that decodes as
  none, never; a name or keyword as its own value or else its pieces; an
  extended privilege's sets `05` as the keys of its children, all the
  reply takes of them, nothing below those keys. A name, a keyword or the
  sets of one record may take what one reply carries (1 MiB,
  `MEMBER_LIMIT`), as stored: the keys and values of what the decoder is
  given of it (a text member's own value or its pieces, each set's key
  and own value), not the probe for a first child or the rest of the page
  a listing fetched. One past it refuses the request. The limit is on the
  stored bytes read for a member the reply uses, input from a file (rule
  6 of AGENTS.md), not on the reply: a name stored in pieces past it
  refuses the whole catalog even where its text would be short (SCSU) or
  not decode at all (a bad chunk header), where reading it whole left that
  one name out. FileMaker's own security editor is not known to write a
  member of that size (unmeasured). Never an
  account's password `06` or its `04`. Before, it borrowed the three lists
  whole from the store;
- the desktop's private host (`LocalHost`): the account its account
  catalog's header names (`[23, 1, 1, 16]`, one node), looked up in the
  reading's accounts, which a client suggests (`suggested_account`); the
  same name and the stored password `06` (one node each) of File
  Options' "Log in using" (`stored_login`); and the facts of the account
  a desktop logged in as, from the reading's accounts
  (`authenticated_account`), which it read from the published accounts
  before. The stored password is read as before: lent by the file
  engine's view, which copies nothing, and a value in parts assembled
  into a copy that is wiped when dropped; a view that hands over its own
  copy (the test view) has it wiped when dropped too;
- a schedule's login (`schedules::log_in`): its account, looked up in the
  reading's accounts, which it read from the published accounts before.

Every write request's check of whether the file is hosted read-only
(`connection::writable`, and op72's), and the desktop host's read-only
reasons and its Change Password, ask the engine for the file's state
("The engine's state of a file", below), as a server script's account
steps do.

Every subtree these readers ask for whole is asked for with `NO_LIMIT`:
each was read whole and without a limit before, and a limit would refuse
what was served.

A read that fails reaches the client as an error, never as a reply that
looks whole. A download (op90, op15, op92) is answered with the CORBA
system exception `PERSIST_STORE`: its reply has no field for it, since its
lock error is reported apart from its data, and a missing node tells the
client the key does not exist. A thumbnail (op96) is answered with the
same exception: its status says only that there is no thumbnail
(`THUMBNAIL_MISSING`), as for a member the library does not hold. A find
fails as a program that cannot read the file fails
(`om_query::QueryError::File`, the error slot's code `ffff`). A login to a
file whose accounts could not be read ("Derived state" below) is
answered with FileMaker's error 802, "Unable to open file"
(`connection::LOGIN_UNREADABLE_FILE`): not 212, which a client takes for
a wrong account or password and counts toward locking the account out,
and not a success. Its password is not checked, it does not count toward
the server's login limits (as a right password for an account the file
does not admit does not), and no failed login is recorded in the event
log, since no credentials were refused. Describe Security is refused with
802 too (`om_protocol::authoring::status::UNREADABLE`, with the message
"The file's security catalog could not be read."), never answered with a
catalog that lacks what could not be read; a member larger than one reply
carries refuses it with status 3, as a reply past that size is. A schedule's run whose file's
accounts cannot be read is aborted with 802, its event "Schedule "…"
aborted; its file's accounts could not be read (error 802).", as the
client's login is answered, not as an account that cannot log in (212).
The desktop's private host returns the error from each of its reads
(`std::io::Error`), and the desktop's provider answers it with 802, "The
file could not be read: …": opening the file, which reads the suggested
account and, unless the user asks, the stored login, fails with it, as
does loading a file that just logged in, which reads its account's facts.
The read is logged as an error. All of these are OpenMaker's choice; what
FileMaker Server answers when it cannot read its file is unmeasured.

These readers hold the store's read lock as long as they did, with two
differences, both shorter and both within one hold, so each still reads
one version: a download no filter applies to is written in the wire form
under the lock, where its subtree was copied under it and written after
it, and op92 looks up each key it was asked for, where it walked every
child of the parent. A find's check before it runs of whether the file
is hosted read-only (for a program that changes the file), and its
question afterwards of whether it left work waiting, each take a reading
of their own, as each took the store before. Both read the file's state,
not its view, so they are read once and not through `Reading::serve`
(below), whose two runs other readers could change it between. op96
takes one reading for what it took the store twice for (the view limits,
then the member), and so reads one version.

A login takes the store's read lock, which it did not before: it read a
copy of the accounts that had a lock of its own. So a login now waits
while a write holds the store (an operation and its save of the file), as
the client's next request after it, a download, already did. An unknown
account and a wrong password wait alike, and their logins still differ
only by the outcome: each is one lookup in the same list and one hash.
A schedule's login and the desktop host's account facts take the store's
read lock too, which they did not: they read the published accounts. The
desktop host's suggested account and stored login, and Describe
Security, took it before. So do a server script's account facts and
Change Password's check of the account's kind now, the last readers of
the published accounts, which are gone ("A script session's reads",
below).

Each of these reads may run twice (`Reading::serve`, below): the login's
lookup, op96's two reads, op88's list of tables, Describe Security's
lists, the desktop host's three reads and a schedule's lookup change
nothing they read. GenerateMemberKey's read alone runs once
(`Reading::serve_once`), since it issues keys.

A second view, for tests only (`engine::copies`, debug builds), shows
that readers do not lean on the file engine's: it serves the same tree but
hands out every node as an owned copy, gives children and walks three at
a time, and fails every read that reaches a path it was told to fail (the
node at the path and everything below it, and a listing or walk of such
a node whether it is there or not, as a damaged page fails the reads
that reach it). A server switched to it (`Server::checking_reads`, and
`LocalHost::checking_reads` for a desktop's private host) answers each
read above through the file engine's view and then through this one,
from the same version, and panics when the answers differ; it computes
its derived state through this view, once for each load of a file and
its catalog again each time the file engine reads it again, and checks it
against the file engine's, failing the check when it cannot compute it.
The accounts it reads through itself only for a reader of them
(`Reading::serve_with_accounts`: a login, a schedule's login, the desktop
host's suggested account and account facts), for that read alone, wiping
its copies of the account records once decoded (`engine::Wiped`); for any
other reader its derived state holds no accounts, so one that read them
without asking would fail its check
(`engine::tests::the_test_view_reads_the_accounts_only_for_a_reader_of_them`),
and the test view copies no password verifier for it (Describe Security
included). For a find (`Reading::serve_find`: op86's program, a server
script's find and its related records' lookup) it also refuses a subtree
at or above a field's index `[T, 01, F, kind]`, a page of subtrees that
would give one, and a page of an index's entries each with its records
(a find lists the keys and reads an entry by its key), so that a find
that read an index whole, or the records of entries it does not take,
answers otherwise than the file engine and fails the test that made it
(`engine::copies::tests::the_test_view_refuses_a_find_an_index_read_whole`).
The test servers of `om-server`, `om-provider` and
`om-author` and of `om-gui`'s hosted-file tests, and the private hosts
`om-server`'s local-file tests open, are switched to it; the private
hosts the desktop opens for itself in `om-provider`'s and `om-gui`'s
local-file tests are not. A
read it was told to fail (`ServerHandle::failing_reads`) is answered
through it alone, so that a test sees what the client gets
(`tests/indexes.rs`, `a_failed_read_reaches_the_client_as_an_error`;
`tests/psos_containers.rs`, `thumbnails_read_through_views_and_fail_as_downloads_do`;
`tests/local.rs`, `the_local_hosts_failed_reads_are_errors`, through
`LocalHost::failing_reads`; `tests/schedules.rs`,
`a_run_whose_accounts_cannot_be_read_is_aborted_unable_to_open`;
`om-author`'s `security_that_cannot_be_read_is_refused`);
there a derived state it cannot compute is the file engine's, since
derived state is computed when a file is loaded and when its schema
changes, not by the read that fails. Accounts it cannot read for a reader
of them are unreadable instead, as an engine holds them ("Derived state"
below), and every login is answered as for a file whose accounts could
not be read
(`tests/logins.rs`,
`a_login_whose_accounts_cannot_be_read_is_answered_unable_to_open`).

The same switch checks the store engine's reads (`engine::copies::StoreCopy`).
A file's copy holds the version its first read reads: the file engine's
tree written as an `.fmp12` and imported into a store of `om-store`'s on
a simulated disk in memory (`om_store::sim`), as the store engine imports a
file it hosts (`StoreFolder::hold`: a group of the store's log, section
11, "The import"), read through the store's view, with its derived
state computed from that view as the store engine computes it
(`store::derived_of`, with the page 0 the file engine loaded, which the
store engine records from the source it imports; the rewrite the copy
imports has a page 0 of its own) and checked against the file engine's.
The switch makes it when the file is hosted, before any client can read it
(`Server::checking_reads` for the files hosted then, and each file loaded
or opened again under the switch): made inside the first read, a debug
import of a 60,000-record file took 20 of the 30 seconds its client waits
for a reply ([#916](https://github.com/OpenMaker-Dev/openmaker/issues/916)).
The first read takes that copy when it is the one it would make itself
(the same version, made from the same name, page 0 and desktop flag), and
otherwise makes its own, so which reads are compared does not depend on
when the copy was made; a copy made in advance while a first read made its
own is dropped. A load's copies, read or not, go when its close completes.
Every read at that version is then answered a
third time, through a `PagedView` of the copy, and must give the same
answer, byte for byte where the answer is a reply. In the middle of those
reads the copy's store is stopped and opened again: before its second
compared read after the compaction a clean stop takes, after which the
open must replay nothing (a stop that took no checkpoint fails it), and
every later read is answered by the store as that stop and open left it.
In one test in eight (by an FNV-1a hash of the test's name, so the same
tests at every run) the first copy read twice, and on a server that asks
for it (`Server::replaying_store_copies`, which `tests/store_engine.rs`
does) every copy, is first stopped without a checkpoint before its second
read, so that its open replays the import's entries, and stopped cleanly
before its third. The file is then held again by its name
and never imported anew (`ServerHandle::store_comparisons` counts the
reads after each, `replayed` for an open that replayed entries and
`checkpointed`): a restart, a clean stop's checkpoint and a replay change
no answer. A restart that replays costs about the import again, and one
after a clean stop little; before every copy's second and third of every
four compared reads they took half again the processor time of
`om-server`'s debug suite (review of
[#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872), round 3,
P2-2). A server that asks for it (`Server::keeping_store_copies`) keeps
every copy as its import left it, never restarted: `om-author`'s
`source_allocation`, which caps its process's allocations during one
request, does, as a restart inside that request grows the copy's
simulated disk past the cap. The third read takes
the file engine's state of the file that is not a version's (read-only,
the work reads leave waiting), not the store engine's.

What the switch counts (`ServerHandle::store_comparisons`) is its own
calls: each repeatable read through it is counted once, as compared, as
at a later version than the copy's (the file changed since the copy was
made, by the test's own write or another's: the count says the version
moved, not who moved it), or as told to fail; a read that may run only
once (`Reading::serve_once`: an export's, a program that issues member
keys) has a count of its own; a read of a file whose copy cannot be made
(its tree cannot be written as an `.fmp12` or the import refuses it) is
counted and fails its test. Reads made straight through a reading, not
through the switch (a server script's schema version, a backup's load
id), are in no count, and nor is anything in a build without debug
assertions. A fault a test configures for one file and path marks every
repeatable read of that switch as told to fail, also those of other files
and paths: they are answered through the test view alone and not
compared. With `OM_STORE_CHECK_LOG` each counted read notes its kind with
its test's name. In a run of `om-server`'s tests at `a8ef74b0e` (not
repeated since), 6,053 calls were compared, 70,859 came at a later
version, 83 were told to fail, 17 ran once, and none was of a file
without a copy: of the 248 tests whose servers read through the switch,
89 had every counted read compared, 152 some (144 with reads at a later
version, 5 with reads told to fail, 4 with reads that run once), and 7
none (5 export tests, whose reads run once, and 2 tests of reads told to
fail). The store engine's answers to writes are tested on it directly
(section 11), and the test that claims the comparison
(`a_file_hosted_from_the_store_reads_as_from_the_file_engine`) fails when
it compared nothing, when its file got no copy, and when any counted read
was of another kind.

**Write operations.** Every change the server makes is a value of one
type, a write operation (`engine::Operation`):

- records: commit records (op70, `CommitRecords`), reserve record ids
  (op71, `ReserveRecordIds`), advance a serial (op72, `AdvanceSerial`), a
  server script's commit (`CommitScriptRecords`) and Set Next Serial Value
  (`SetNextSerial`);
- locks: take, upgrade and release them (op60, op61, op62, op65:
  `TakeLock`, `UpgradeLock`, `ReleaseLock`, `ReleaseLocks`), a server
  script's lock on a record or on the accounts catalog and its release
  (`TakeScriptLock`, `ReleaseScriptLock`), and the release of a session's
  locks when it ends (`ReleaseSessionLocks`);
- schema: upload to a catalog (op13, `UploadToCatalog`; op86's
  UploadMultiple and DeleteTable, `ChangeSchema`), update a table (op73,
  `UpdateTable`), store an index built for a find (`StoreIndexes`), and
  finish the deferred field work a file records as pending
  (`FinishDeferredWork`);
- container data: store it (op88, `StoreContainerData`) and adjust a
  member's reference count, which releases it at 0 (op87,
  `AdjustContainerCount`);
- design: an authoring edit (op240, `EditDesign`, one variant carrying the
  decoded edit), the authoring extension's Save (op240, `SaveFile`, which
  a server script's end and the save of deferred work at opening submit
  too) and a deploy (section 9);
- accounts: Change Password, Reset Account Password, Enable Account and
  Delete Account (`ChangePassword`, `ResetPassword`, `EnableAccount`,
  `DeleteAccount`);
- the desktop's saved found set (`SaveFoundSet`).

An operation owns its data and names who asks: the lock user (connection
and transaction), the name other users see for it, for op70 the account,
its privilege set at login and those of the listed records the session
was served without their values, for op73 the account its calculations
see, for an authoring edit the connection, session name and account its
locks and stamps name, for a server script's operations its session's
lock user, whose connection no client has, so that its notices reach
every client registered on the file, and for an account edit whether it
may manage the account and the names its stamps carry. A server script's
lock is not op60: it reads nothing of the store, no cap applies, and the
script host answers a conflict with the step's error (301 for a record,
as a client's lock is refused; 310 for the accounts catalog,
script-runtime.md 2.3). Its commit carries its records as the script
host finished them, with the container data its steps set: the host
applied the records' rules and checked the session's privileges before,
so the operation names no account. The release of the accounts catalog
carries the notices of the change the account step made (schema-path.md
9), as op62 names the change its release tells of; the account edit
itself raises none. The record ids a server script reserves wait unsaved
for its commit, so its end submits op240's Save, which saves those of
records it did not commit.

The passwords an account edit was given are not part of its operation:
they travel beside it to `run` alone (`engine::Credentials`,
`FileEngine::submit_with`), and appear in no log line or `Debug` output.
So whatever keeps operations (a recording, a log, another server) never
has them, and a replay supplies them again. The engine clears what it
holds: the `engine::Password` wrapper each password is copied into when
the caller builds the edit, which is never copied again and is wiped
when dropped, the old one once checked and the new one once hashed. The
text the caller copied it from stays the caller's to clear. On the
desktop that is the Change Password dialog's fields and the request
that carries them to the provider (`om_gui`'s `ChangePasswordDialog`
and `PasswordPair`), and the old password the provider keeps for a
change due at sign-in (`om_provider`), all wiped when dropped. In a
server script it is the step's calculation results and any variable
that held them (`om_scripts`), which are not wiped. A log will keep an account edit's effects
(the account member as rewritten, with its salted verifier, as the file
holds it) and its history only the fact of the change (section 9). A
salt the random source cannot give refuses the edit as unwritten, as
before.

op70's staged records travel in it: the session's temporary area lends
them (`writes::TempArea::lend`) and takes back those the commit did not
take. A commit that was not stored has still taken the records it reached,
as before the interface: the file is put back, the staged edits are gone,
and the client uploads them again to retry; the same op70 sent again
without them is refused, the uploads it took being kept as lost ("Writes
to a file hosted read-only", below). op88's container data is read
from the upload before its operation, within the memory the client may
hold (`--upload-memory-mib`), and travels in it, or, when it is not valid
binary data, why not; the request keeps the charge until `submit` returns.
An authoring edit's request travels as it was decoded, its definition
charged the same way.

Finds and op86 programs run before their operation, as reads of the file
under its read lock, and leave state of the running server outside the
file's tree: the indexes they built on demand (query-program.md 7.1) and
the member keys GenerateMemberKey issued (schema-path.md 3.4) wait in the
store until a write stores them. Whichever write first holds the store
stores all that waits then, whoever left it. So the request that stores
them submits a draft (`engine::Draft`) that names none of them, and the
file engine completes it under the store's write lock, taking what waits
into the operation it runs (`ChangeSchema`, `StoreIndexes`). A recording is
offered each operation by reference, completed and before it runs; that is
what it holds, and a replay submits it as it is. The running server records
nothing, so submitting an operation copies none of its uploaded trees or
staged records. What it does copy is small: what a draft took of what
reads left waiting (a catalog path and two numbers for each member key, a
table, a field and a kind for each index), kept so that it goes back to
waiting if the operation is not stored or its run is left by a panic. The
store engine will have to make issuing a member key and building an index
operations of their own.

One function, `engine::run`, runs an operation against a transaction (a
view plus put, delete and replace-subtree), the file's lock table
(`engine::Locks`) and an environment (`engine::Environment`), from which
it takes the clock and randomness: an authoring edit's modification
stamps and the UUIDs of what it adds, an account edit's stamps, status
time and password salt, the unique ids of the container data op73, op88
and a server script's commit store, and what the formulas it evaluates
read (below). Each operation draws from it in a fixed order, written down
in the module doc of `engine` ("The environment"), so that a seeded
replay draws the same. It returns the
**reply** and the **notices** for other clients (`engine::Outcome`); the
**effects** (edits to the tree and to the lock table) are what it did to
the transaction and the lock table, which keep what the engine needs to
take them back. An operation that does not change the tree gets less than
a transaction (`engine::Hold`): op60 a view, op61, op62 and op65 nothing of
the tree, so that these three do not wait for the store, as before. What
the transaction (`engine::Transaction`) reads and writes, and how the
file engine carries its writes out, is under "The operations'
transaction", below. The
reply is typed, one shape per operation (`engine::Reply`); the caller
encodes it for the wire. Operations on one file run one at a time, in one
order; how far the file engine does that today is under "The file engine
behind it".

**Formulas.** The formulas an operation evaluates (a privilege set's
record limits in op70, the stored calculations op73 and the deferred work
finished at opening recompute) read the world through their record
environment (`recalc::record_environment_in`). It is drawn from the
operation's environment in this order:

- a UUID;
- one clock reading. It answers the date and time `Get` selectors, and
  its UTC date gives the year a date without one takes. A reading outside
  FileMaker's dates answers those selectors with error 500, as an
  out-of-range date is (calc-values.md 4.1), never with the system clock;
- eight bytes of the random source, which seed a generator for `Random`,
  FileMaker's (calc-functions.md 3.9), so that each operation draws its own
  sequence;
- a stopwatch, on which a record limit's 100 ms budget is measured. The
  host's measures the monotonic time that elapsed. A seeded environment's
  answers virtual time that advances by a fixed step at each reading, so
  that the budget is met after the same number of the evaluator's checks
  on every machine.

op70 draws them once, when it checks the first listed record that exists
or that it creates, also for an account whose access is unconditional. An
empty commit, or one that lists only deletions of records that do not
exist, draws nothing. A recalculation over a table (op73, and the
deferred work finished at opening, table by table) draws once. When its
calculations read `Get ( UUID )`, each record gets its own UUID and clock
reading, but the first record's generator, date for conversions and
stopwatch serve the whole recalculation.

What runs before an operation, outside it, builds the same record
environment from the host's clock and random source
(`recalc::record_environment`, `engine::HostEnvironment`): the script
host's own calculations and the rules it applies to a server script's
records before it submits their commit, and a download's view filter, a
read, which takes its date for conversions once for the filter.

Formulas still read the process in these places
([#702](https://github.com/OpenMaker-Dev/openmaker/issues/702)):

- `CryptEncrypt` and `CryptEncryptBase64` draw their salt from the system.
  A record limit may call them, so one that compares their output need
  not replay to the same reply.
- The size and attributes of a PDF that a formula makes
  (`GetWidth ( Base64Decode ( ... ; "a.pdf" ) )`) come from a worker with a
  wall-clock deadline. A record limit may read them, so on a slow machine
  such a limit can fail.
- `CryptGenerateSignature` blinds with the system's randomness. Its result
  does not depend on it.
- A server script's own calculations are answered by the script's host
  from the system clock and the process's `Random`, among them an unstored
  match key that a script's lookup reads.
- Text typed outside a formula (lookups' related values and keys, held
  records, typed entry) takes today from the system clock, which matters
  only for a year the text leaves out.

Reply and effects are separate, because the protocol separates them. A
refusal can keep effects: op71 refused for a lock another user holds on a
reserved id has still used up the ids, as on FileMaker Server
(write-path.md 3.1). What an engine guarantees is about effects. This is
the contract of the finished interface; what the file engine does for each
operation today, where it still falls short, is listed under "The file
engine behind it":

- the effects an operation returned are stored whole or not at all;
- when the engine knows they were not stored, none is, and the reply is
  the operation's storage error in place of the one it returned;
- when the engine cannot tell (contract rule 4), it sends no success
  reply and takes no further write to the file until it can;
- the reply and the notices go out only after the effects are stored. One
  exception: on a single server, an operation whose only effects are edits
  to the lock table is answered before they are durable (section 7.3).

Of the lock table's edits, a lock an operation took is released again when
its other effects are not stored, and a commit's release of the records it
wrote waits until they are: a commit that is not stored leaves its records
locked. The edits of an operation that only edits the lock table are made
at once.

Writes are values, and not closures over the store, so that they can be
sent to another server (section 7.2), recorded with their result
(section 7.3) and replayed in tests (section 12). A test records a
sequence of operations with their outcomes and replays it against a fresh
load of the same file, to the same replies, notices and tree
(`engine::tests`).

**The engine.** The server runs one engine for all its files, chosen
when it starts (`engine::Engine`, `File(FileEngine)` or
`Store(StoreEngine)`, from `EngineSettings`, section 11). It is an enum,
not a trait: the server holds one value of it and every caller asks it
the same things, the smallest surface both engines serve:

```text
read(file)                            -> Reading       one version, held as long as the reading
read_only(file), writes_refused(file),
file_on_disk(file)                                     the engine's state of a file (below)
export(file, kind, target, progress)  -> Exported      an .fmp12 of the version it holds now
submit(file, operation)               -> Outcome       reply and notices, once the effects are durable
capabilities()                        -> Capabilities  writes, copies_files_on_disk
```

`submit` has three companions: `submit_with` (with the credentials an
account edit needs), `try_submit` (only when no one holds the file, for
the desktop's found sets) and `submit_draft` (completed with what reads
left waiting). The caller encodes the reply and delivers the notices only
after it returns. The hosting's functions take the engine by reference
(`EngineRef`, from `Engine::as_ref`), or anything that gives one
(`AsEngine`: the server's `Engine`, or a `FileEngine` alone, which the
engine's own tests host files with). Import is no call of the surface:
the file engine loads a file when it hosts it, and the store engine
holds one by its name (`StoreFolder::hold`, at start and when the Admin
Console opens the file again): it imports one its store does not hold,
or holds as imported from other bytes with no change since, and serves
its own copy otherwise (section 11, "Moving to the store engine").
Clones, history, replication and point-in-time restore are no capability
yet. What an engine lacks answers a typed "unavailable": on the store
engine every operation that would change a file (section 11, "What the
store engine answers"); and a backup, which copies the file engine's
file on disk, is written from the store engine's view
(`Capabilities::copies_files_on_disk`). An operation runs over one
transaction whichever engine holds the file (`engine::Transaction`), which
reads and writes through a backing of that engine's ("The operations'
transaction", below): the file engine's store and journal, or the store
engine's draft, which so far runs only as the tests' shadow of the file
engine.

**Exports** (`engine::export`). An export writes one version of a file as
an `.fmp12`, in one of two ways; the engine says which
(`engine::Source`, from `Reading::export_source`):

- **The file on disk**, when the disk holds the version. It is opened
  under the store's read lock, which is let go at once, and copied after
  it. On the file engine that is a version a save wrote, or the file as it
  was loaded, with nothing changed since, opened where the store can tell
  it is that file (the descriptor a desktop's host holds locked, or the
  entry at the file's path while it is the one the server read or last
  saved there,
  [#468](https://github.com/OpenMaker-Dev/openmaker/issues/468)).
  "Nothing changed since" is the store's record of unsaved changes, clear
  only while memory is known to equal the disk ("The record of unsaved
  changes", below): exact after a save that is not written, the change
  taken back whole, the parents it created and a record held as a value
  included (`engine::tests::an_export_after_a_failed_save_holds_what_memory_holds`,
  `a_deletion_taken_back_puts_the_record_back_as_it_was`), and set after
  a panic, whatever it left
  (`a_panic_in_deferred_container_work_leaves_nothing_and_counts_as_changed`). A file
  hosted read-only for content the writer cannot write is always its file
  on disk, the bytes it was loaded from (section 2, rule 2); while changes
  its refused saves left wait in memory, an export of the version held is
  refused before anything is written (`ExportError::Unsaved`), and a
  backup copies the file on disk with a warning, as it always did. The
  copy goes from descriptor to descriptor, by the kernel where the system
  can (`copy_file_range`), as backups always copied, and is checked
  to be as long as the file was when it was opened, the file not having
  grown past that. It is not read back: that is what FileMaker Server's
  Verify option of a backup schedule adds
  ([#158](https://github.com/OpenMaker-Dev/openmaker/issues/158)). No view
  is read: the file is what a checked save wrote, or what the server
  loaded.
- **Written from the view**, when the disk lacks the version (changes in
  memory that no save wrote) and for a compacted copy
  (`engine::export::Kind::Compacted`): a depth-first walk of the view, in
  key order, into `om_hbam::writer::NodeWriter`, every node with its kind
  and value, empty lists included, and page 0 as the file was loaded
  (derived state, below) with the clean-close flag set and the change
  number counted on from the one the next save starts from
  (hbam-writer.md 5.1), so that it is what that save would write. It is
  read back with `om_hbam`'s streaming reader (`stream::NodeStream`) and
  compared with a second walk of the view, node by node (path, kind and
  value, a value over 1,000 bytes as the writer splits it) and page 0 as
  written. A store that cannot tell its file on disk is the one it holds
  (no lock, no identity) writes every version, a saved one from the
  change number its save started from, so that it is the saved file byte
  for byte.

A difference, a file that does not read back, a file on disk that changed
while it was copied, a read of the view that fails (`ReadError`) or a
refusal of the writer is a typed error (`engine::ExportError`).

**Where an export goes** (`crate::staged`, which the desktop's Save a Copy
as shares). Into a folder, one of two ways:

- **Unnamed, then linked.** On Linux with `/proc` mounted, on a file system
  that makes unnamed files (`O_TMPFILE`: ext2, ext3, ext4, XFS, Btrfs,
  tmpfs and others), the export is an unnamed file, written, given its
  permissions, flushed, then linked to its name from its descriptor, which
  fails when the name is taken. It is complete under its name or absent,
  and never replaces an entry.
- **Under its name**, everywhere else, as copies were made before exports:
  the file is created under its final name, only where nothing is, and
  written there. That covers other Unix systems (macOS), file systems
  without unnamed files, and, for an export, a file system that refuses
  the link because it has no hard links, where the complete unnamed file
  is copied into the newly created name, a part at a time, stopping when
  asked (a backup's cancel). A crash, a stop or a failure while it is
  written can leave a partial file under its name, as before exports. The
  desktop's copy is never made this way: a refused link is its error, and
  nothing is under the name, as before exports.

Nothing removes a name. After the name is given the folder is flushed;
when that fails the export is complete under its name, the file stays,
and the export says so (`ExportError::NotFlushed`): whether the name
survives a crash is not established; if the file's length or identity
cannot then be read, the export reports that instead, and the file stays
complete under its name either way. A backup then goes on: it flushes
every folder of the backup before naming the backup and fails if one
cannot be, as it always did. The desktop logs it and keeps the copy, as
it always did. What else a failure leaves:

- before the name is given, on the unnamed way: nothing;
- the name taken: the entry there, untouched, and nothing else;
- on the way under its name: what was written of the file, under its
  name, as before exports (a backup's run removes its unfinished backup
  folder, with the file in it).

A file that fails while the view is walked is dropped after the store's
read lock is let go. An export can also fill a file its caller made
(`engine::export::Target::File`, the desktop's): it must be empty, open
for reading and writing at any position, and held by the caller alone.
A walk writes pages at offsets. Before writing, Unix checks for
`O_APPEND` and Windows checks the access granted to the open handle.
Windows refuses a handle with `FILE_APPEND_DATA` but no `FILE_WRITE_DATA`.
If the query fails, the export stops with the I/O error. The export starts
at the first byte and checks the final length. On Windows the backup
writer creates each file exclusively through its open directory handle
inside the unfinished backup. It flushes the file and its directory.
Other Windows folder exports remain unsupported.
Memory is what the kernel's copy takes, or what the writer
and reader hold (a few pages and the open key path) and a page of the
view's walk. It does not grow with file size.

**The file engine's limit.** Its view holds the store's read lock for as
long as the view lives, so a written export holds up every write to the
file while the view is walked, written and checked: 740 ms for a file of
105 MB and 3.5 s for one of 524 MB (medians of three,
[performance/export.md](performance/export.md)). A copy holds it for an
open (12 µs). That is why a version the disk holds is copied and never
walked, and why backups copy the file on disk whatever memory holds. An
engine whose views do not hold up writes will not have this limit. A
change committed during an export is in it whole or not at all: a copy
reads the file it opened, which a later save renames a new file over, and
a walk holds the store, so the commit waits for it.

Exports are made by backup schedules (`backups`: each file's copy is the
file on disk as its last save left it, `FileEngine::stored` then
`engine::export::copy`, as backups copied it before, with a check) and the
desktop's Save a Copy as (`LocalHost::prepare_copy`, into its unnamed
destination: the current version, or a compacted copy). Not yet: an export
at any time from a running server, at a clean stop, and `om-server export`
(section 6.10).

**Limits of exports.**

- Another program that writes into the hosted file in place, keeping its
  length, gives a copy that passes the length check: OpenMaker's saves never
  write in place, but nothing stops another program, as before exports
  ([#724](https://github.com/OpenMaker-Dev/openmaker/issues/724)).
- Under the store's read lock, a copy opens the file's folder by its path,
  the file in it without following a link, and reads the file's identity,
  length and permissions: calls that can wait on a slow file system. The
  server's store holds no descriptor of its file to clone instead; the
  desktop's holds the locked one, which a copy could clone and read by
  position, where it now opens the path again (a permissions change since
  the file was opened fails that open).
- What another holder of a caller's file writes while an export fills it
  cannot be seen: it can be overwritten, or make the export wrong.
- Outside Unix and Windows the caller must check for append mode itself.

**The store engine's file** (`engine::paged`). One file held in a tree of
`om-store`'s pages, read as a view, filled from an `.fmp12` and written
back as one: what the store engine hosts (`engine::store`, section 11).
Nothing of its write side is built.

- **The view** (`PagedView`) reads one version of a tree, named by its
  root, through any page store (`om_store::page::PageStore`): the page
  file, through the roots a pin hands over, or a store in memory. Every
  page it reads is checked by the hash its parent holds; one that does
  not read or check fails the read that reached it with
  `ReadError::Unreadable`, naming the path read, and is never data. It
  holds its version's root page, read and checked when it opens, and the
  pages from the root to the leaf where its last listing or subtree read
  stood (`om_store::tree::Place`): the next is sought from there rather
  than from the root, below the deepest page that is on the way to both,
  so that an index entry read at a key a listing has just given, and the
  listing's next page, read none of the pages on the way again
  ([#767](https://github.com/OpenMaker-Dev/openmaker/issues/767)).
  After a page of children that is the first child's place, where a
  reader of their entries starts; after a subtree, where its walk ended,
  at the next key. Each choice is the one a descent from the root makes,
  so a place changes no answer and no error. Every other page is read
  when a call needs it (the page store's cache answers); what it returns
  is owned. It answers every call as the file engine's view of the same
  file does, page for page: the same children and walk steps in a page,
  the same "more may follow" (a full page of children looks one child
  further to say), and subtrees built with exactly as many places as
  they hold, so that a limit counts them as it counts the file engine's
  tree of the same file (`om_hbam::tree::memory` counts capacity). A
  listing or walk that meets a read that fails at any step of a page
  fails the call, and what the page had gathered is not given: a fault
  of order (an item that would go back, or a leaf whose keys lie outside
  the range its separators give it, in a stored tree whose pages
  disagree) is not met again by a later seek, so a page that gave what
  came before it could end the read without what follows the fault
  ([#998](https://github.com/OpenMaker-Dev/openmaker/issues/998),
  [#1149](https://github.com/OpenMaker-Dev/openmaker/issues/1149),
  [#1180](https://github.com/OpenMaker-Dev/openmaker/issues/1180)). The
  look past a full page of children or subtrees, which asks only whether
  more follow, fails for the child it looks at and not for those before
  it ([#1200](https://github.com/OpenMaker-Dev/openmaker/issues/1200)).
  It is the seek the next child's read starts with, and reads no value
  (`tree::Children::more`), so a value that cannot be read fails the
  page that gives its child. When that seek cannot read a page (one the
  store does not have or could not read, one damaged, or not the page and
  version its parent names; one the range check of a leaf it enters
  reads among them), the page gives its children and says more
  follow: the next call starts with the same seek, whose choices are
  those of a descent from the root wherever it starts, and reads that
  page again before it gives anything: it fails there, or, after a read
  that failed once and not again, reads on to that child. A fault of
  order, or of any other of the tree's own checks (a malformed page), met
  by the look still fails the call. A walk in pages looks past nothing: a
  full page says more may follow. Its version is the index of the
  last entry that changed the tree, its root page's stamp, read when the
  view is made; `changed_since` is the tree's own
  ([server-storage-format.md](server-storage-format.md) 2.8). The `View`
  trait needed no change.
- **Import** (`paged::import_parts`) reads an `.fmp12` with
  `stream::NodeStream` and puts every node, with its kind and value,
  empty lists included, into a new tree, in batches of at most 4,096
  nodes and 4 MiB (checked before a node joins a batch; a node larger
  than the byte limit alone is a batch of its own), each one unit of work
  handed to its caller on its own, so that what it holds does not grow
  with the file. The store engine hands each batch to its store's log as
  a part of the group that makes the file (`paged::import_parts`;
  sections 6.9, 6.10 and 11, "The import"). `paged`'s own tests keep a
  form of it outside any log, its batches units of work of a page store in
  memory (`paged::import`, built in tests only). What it accepts, an
  export gives
  back: an export can be written, for a file whose export numbers fewer
  than 2^32 pages (the writer's page numbers are 32 bits, and an export
  can number more pages than its source, which matters only near the
  format's 16 TiB) and whose change number has the room for them; it
  holds the same nodes, kinds and values; and imported at the same entry
  in the same batches, it has the same root hash (a page's hash covers
  the entry that wrote it, so other entries or batches give another root
  hash over the same nodes). That second import has two boundaries:
  page 0's change number, which an export advances by the pages it
  writes, so the export of a file within that many of the bound below
  may itself be refused; and the entries, whose check is worked out from
  the file's length, while an export can be a page or more longer than
  its source, so at a first entry within a few pages' worth of the last
  index an entry can have, the export's re-import may be refused. Accepted
  means exportable once. So it refuses, typed (`paged::ImportError`) and
  with the tree it made dropped again:
  - a file that does not read, an encrypted one among them, whose pages
    do not decode, and five shapes `om_hbam`'s streaming reader refuses
    and the file engine's reader (`HbamFile`) reads: a leaf chain that
    ends before its stream closes the root list (a file cut short), one
    that goes on after it closed the root list, a page that does not push
    again the path left open before it, a value given to a key after its
    children, and a page larger than 64 KiB (`om_hbam::stream`). The file
    engine hosts such a file from the tree its reader reads, exports the
    file's own bytes while nothing changed, and a save writes the tree in
    the writer's form. None of FileMaker's 66 templates is refused;
  - a file holding what the file writer cannot write, or writes in
    another shape: a list that carries an empty value
    ([#754](https://github.com/OpenMaker-Dev/openmaker/issues/754)),
    which the file engine keeps in memory and its writer writes as a bare
    list, and a value over 1,000 bytes held whole, which the writer writes
    in pieces. The file engine hosts such a file, read-only where its
    writer cannot write it, and the store is to keep it as its original
    image (section 6.10, not built);
  - a node whose entry in an export's index could cost more than 1,019
    bytes (section 6.11): past it the file writer's index can grow past
    the 16 levels it writes, and an export would fail. The bound is
    conservative, so some files past it could be written (a chain of five
    empty lists with 219-byte segments). The file engine hosts such a
    file, and its saves fail only where the index does;
  - a page 0 the writer does not write: not one 4,096-byte page, or a
    change number above `u64::MAX - u32::MAX`, which leaves no room for
    the 2^32 pages an export may number from it. That is a worst case: a
    file whose export numbers fewer pages is refused too. The file engine
    hosts such a file, and a save of it fails, before it writes anything,
    only when its pages pass the room the change number leaves;
  - an item past the bounds of section 6.11, which no file the reader
    reads holds.
- **Page 0** comes back with the import (`Imported::page_zero`), as read.
  The file engine keeps it in its derived state; the store engine gives
  it to the group's publication, which writes it in the file's row of the
  store's tree (server-storage-format.md 5.3), and the file's derived
  state carries it, read from that row when the file is held.
- **Export** (`paged::export`) is the file engine's written export
  (`export::write_checked`, which `write_walked` calls with a reading's
  view and page 0): a walk into the streaming writer with the imported
  page 0 and the change number it holds, read back and compared with a
  second walk. It is the file engine's compacted copy of the same file,
  byte for byte. A read that fails fails it; what is then left under the
  export's name is what every export leaves ("Where an export goes",
  above, and `engine::ExportError`;
  [#761](https://github.com/OpenMaker-Dev/openmaker/issues/761)).

**Derived state.** What readers need of a file besides its tree is one
value, `derived::Derived`: the decoded catalog, the file's accounts, the
file's locale and the order of its stored dates, whether its locale
record is there and does not decode (its language is then unknown,
`Derived::file_language`), the calculation schema a server script's
record rules and calculations read (`derived::CalcCatalogs`), two facts
not in the tree that compiling its calculations needs, the file's name
and whether it is served to a desktop client, and one an export needs,
the file's page 0 as it was loaded (`Derived::page_zero`; its change
number is the engine's, per version). It is computed from a view
(`Derived::new`, `derived::read_catalog`, `derived::read_accounts`) and
carries the version it was computed from. It is not part of an engine; an
engine decides when to compute it. The file engine computes it when it
loads a file and reads the catalog again after each change of the schema,
at the moments the store always read its catalog again
(`Store::reread_catalog`); the locale and the date order stay those the
file was loaded with, as before. The store engine computes it once, from
the view of the version it hosts, when it hosts the file
(`store::derived_of`): its files do not change. That took 1.3 to 2.1 ms
for the Tasks fixture's schema, whatever its number of records
([store-engine-file.md](performance/store-engine-file.md), "Hosting on
the store engine"): it reads the catalogs, the accounts and the locale.
A file whose locale record is missing or does not read has its date
order detected instead (`derived::detect_date_order`): for each date and
timestamp field with a value index, every key of that index and one
record's stored value for each key, once for each of the three orders, so
that cost grows with the distinct dates the file indexes.

The calculation schema is the catalogs a script's rules and calculations
read, the schema `[3]`, the custom functions `[16]`, the value lists
`[21]` and each table's field catalog `[T, 03]`, as one slot list, and the
schema compiled from it with the file's locale (`calc_schema`, without
the functions FileMaker Server's engine lacks). Each session compiled it
for itself before, when it started and after each move of the schema
generation. It is computed with the rest of derived state, at the same
moments, so each version's sessions share one, and a roll-back puts back
the derived state from before whole, this with it
(`engine::tests::the_calculation_schema_follows_the_schema_and_is_put_back_with_it`).
It leaves out what changes without a change of the schema and neither the
rules nor the calculations read: a table's deferred field work `[T, 03,
01, fd]` and each field's next serial value `[T, 03, 05, F, 0c]` (the
Design functions read the stored one from their own catalogs). So it is
the same between changes of the schema whenever it is computed, and the
test view's own, computed later, equals the file engine's. A write to a
catalog the decoded schema does not hold, a script `[17]` or a layout,
replaces the derived state too ("The operations' transaction", below),
kept in the journal, so that a session keyed by its version reads it
again.

Every reading shares the store's current
value (`Arc`), and the catalog within it is shared too, so replacing the
accounts copies no catalog. An engine with versions keeps it by version,
and gives it to a later view when `changed_since` says no path it was
computed from changed.

The accounts are each account record of `[23, 1, 5]`, its key from a
`children` listing and the record then read whole on its own, one at a
time, with the privilege set it names from `[23, 2, 5]`, read whole once,
decoded as before (`hosting::read_accounts`,
`hosting::FileAccount`). The file engine decodes them again at the end of
each operation that moved the schema generation, before its save, under
the store's write lock (`Store::follow_accounts`): the moments a copy of
the accounts beside the store was decoded again before, when a write let
go of a store whose generation had moved, but before the save rather
than after it. So an account edit (Change Password, Reset Account
Password, Enable Account, Delete Account), an op13 upload or op86 schema
change of the security catalog, and an authoring edit (op240, none of
which changes an account or a privilege set yet) replace the accounts in
the step that changes the file, and a save that is not written puts back
the accounts from before the operation with the rest of the derived state
(the journal keeps it, `Journal::schema_from`), where before they were
decoded again from the tree put back. A write outside an operation (the setup of a file, a
test's) has them decoded when it lets go of the store. Accounts that
cannot be read are held as such (`Derived::accounts` is a `Result`), not
replaced by the last ones read, which could admit an account since
deleted or a password since changed; every login to the file is then
refused (Views, above). The file engine reads them from its tree, which
never fails.

Every reader of the accounts reads them through a reading, a server
script's account facts and Change Password's check of the account's kind
too (`ServerHost::read_accounts`). Before, those two read the derived
state of the last version a write let go, published beside the store
(`hosting::Published`, `Hosted::accounts`), because a calculation could
ask for them while the script host held the store; the session holds no
reading while it asks now, and the published state is gone. Tests read
the accounts the store holds (`Hosted::accounts`, test builds only).

The reads of a file through a view and derived state are functions beside
it (`derived`): the catalogs, an index built on demand
(`index_on_demand`, `written_form`, `index_entries`), the next member key
of a catalog (`stored_member_key`, `issue_member_key`, `issued_keys`,
`member_key_refusal`), and the inputs
of a calculation and a privilege set's record limit (`with_calc_inputs`,
`record_limit`). The store's own work calls them with a view of its tree,
so readers and operations share one implementation.

Still kept by the store, outside the tree and outside derived state: the
bases of stored calculations, a version's own state ("The basis of stored
calculations", below), the store's generation (which says when the
accounts are decoded again; server scripts cached by it before, and cache
by the derived state's version now), and the read-only flag and the
file's identity on disk.

**The verified-index marks.** A commit keeps a table's stored indexes
current only where they agree with its records (`engine::records`;
write-path.md 5): an index without a mark is checked against every record
once (`engine::records::check_index`: an index built from the records,
compared with the stored one in one walk that stops at the first
difference) and the answer kept as its mark. The
marks are derived state: whether an index agrees can always be checked
again from the version's tree, so a mark may be missing (after a load,
once forgotten) but is never wrong. They are kept in the derived state of
the version (`Derived::marks`) and read and kept only through it, so they
are carried to the next version with it, and the derived state the
journal keeps from before the change's first change of it
(`Journal::schema_from`) puts them back on a roll-back. They are
forgotten by what can make them wrong: every mark by a write the derived
state reads and by op73's field work that changed the file
(`Transaction::forget_marks`, with the generation, as the store's own
work always forgot them); a table's, a field's or an index's by a write at, above
or below its records, its record list or its index postings
(`Store::forget_verified`; "The operations' transaction", below); an
index's when a save that failed took the index out
(`Store::drop_unwritable_indexes`). A commit's own upkeep keeps them true
(its writes forget none, "The operations' transaction", below): the check
and a commit's plan of index moves take a record's keys from
one rule (`derived::record_keys`), which also says whether the keys
account for its value, and a commit of a value the rules key to nothing
(a date that does not parse, a time past the hour's minutes) leaves the
index without the record, which the check would then find, so it marks
that index as disagreeing; a later write that changes the value back
leaves that mark stale, which costs only a sweep that changes nothing. A
roll-back puts back the marks from before the change, where the
generation's advance forgot them all. Nothing a client sees depends on a
mark, only whether a commit checks an index whole: the first commit
after a load that changes a record's value in an indexed field checks
that index once, and a commit checks it again only after a write forgot
its mark
(a write the derived state reads, op73's field work, an upload into the
index or the records, a failed save that took the index out), before and
after this change ([index-checks](performance/index-checks.md)). The
store engine keeps
them the same way, as a cache each server holds for itself: they are not
logged, a restart begins without them, and a version an entry makes
carries them, forgotten by the entry's writes by the same rules.

**The kept counts.** Each commit that changes an index writes its counts
leaf `[T, 01, F, 10 | 11]` anew: the records its entries hold together
and its entries (write-path.md 5.5; FileMaker Server's own counts drift,
so they are never taken from the leaf). Counting them read the whole
index on every such commit: of a commit of one changed record in a table
of 1,000,000 records, 55 of its 61 ms went to counting the value index of
a field every record holds another value of
([commit-records-on-the-transaction](performance/commit-records-on-the-transaction.md)).
So each index's counts are kept by version beside the marks
(`Derived::counts`), the same kind of cache: a commit that knows an
index's counts adds to them what its own moves change, and one that does
not counts the index whole, in one walk, and keeps the counts from then
on (`engine::records::recount_index`). A commit knows an index's counts
when the version keeps them, when it checked the index without a mark
and the check walked all of it (the index agrees, or is not there), or
when it swept the index, which walks every entry; it adds to them only
the moves of a record between entries it checked plain beforehand (each
a record list in the form OpenMaker writes, `store::plain_entry`), so
that every entry's records before and after are exact. An entry that is
there and holds no record (an upload can leave one) counts as an entry:
a move or a sweep that removes or replaces it takes it out of the counts,
whatever it held, and one that makes an entry where there was none adds
one. Anything else
that writes an index's postings forgets its counts, by the rules that
forget its mark: an upload into the index or the records, a stored
index (a find's), a write the derived state reads, op73's field work, a
failed save that took the index out. A commit taken back takes its
counts back with the derived state that holds them. The checking
transaction counts each kept count again (`checking::counts_hold`) where
it checks the marks. That the counts leaf a commit writes is still the
one it wrote before the counts were kept was compared, not proved: the
commit oracle of
[#1239](https://github.com/OpenMaker-Dev/openmaker/issues/1239)
(`engine::tests::commit_oracle`) ran 20,000 seeds (240,000 operations,
among them entries an upload left empty, swept and moved into) on `main`
and on the change, with the same replies, trees, marks and files on both.
The review of [#1241](https://github.com/OpenMaker-Dev/openmaker/pull/1241) found the one case its first 96 seeds had missed, a
sweep that filled an entry left empty counting it twice, now counted once
(`engine::tests::a_sweep_that_fills_an_empty_entry_counts_it_once`).

**The basis of stored calculations.** The basis is a version's own state,
not derived from its tree. It is what each table's stored values were
last computed with, per field: kind, data type, the options that change
stored values, repetitions, and a calculation's context and formula
(schema-path.md, "Implementation notes (recalculation)"). Between a change
of the field catalog (op13, op86) and the op73 that does its work, the
tree holds the new definitions and the stored values the old ones gave,
and only the basis says what those were: the deferred list `[T, 03, 01,
fd]` names a formula change (`0x40`) but not the old formula, kind or type
that op73 compares with (`recalc::changed_fields`,
`recalc::retyped_to_container`, and `engine::field_work`'s check of a
value removal against the old storage), and a new stored calculation is
named by nothing. So the bases are kept by version as state of their own
(`Store::bases`), changed only by writes of them, as the tree is by its
writes: op73 and the deferred work set a table's when they finish its
work (`Transaction::set_basis`, after the values they drop and before
the calculations they recompute), Create Field adds a
new field's (op240, `Transaction::add_field_basis` through
`Transaction::set_basis`), and a write of a table's own node `[T]`, its
delete or an upload that replaces it whole, forgets the table's basis
(`Transaction::replace` and `remove`), so the table is as one an upload
makes, without a basis until op73 or a load makes one, and a table
uploaded at a deleted one's key is not compared with the deleted one's
storage. A basis is only ever of a table the version holds: a table the
catalog names without its tree (FileMaker Pro's DeleteTable sends the
physical delete before the catalog write, and a stop between them leaves
the catalog's entry) gets none from a load or from op73. The journal
keeps the bases from before the change's first write of them, so a
roll-back puts them back; a write that sets a basis to what it is
changes nothing. They are taken from the file when it is loaded, except
for a table with deferred field work, which gets none and has every
stored calculation recomputed (`engine::field_work::recover`).
So an `UpdateTable` replays to the same result from the same bases, and
the file engine, which keeps them in memory only, loses them when it
stops between op13 and op73: deferred work names a formula change, which
recovery at load still recomputes, but a new stored calculation is then
never computed
([#707](https://github.com/OpenMaker-Dev/openmaker/issues/707)). The store
engine is to keep them the same way, by version in memory, computed when
it hosts a file as the file engine's load computes them, so that #707
arises alike on both engines (decided 2026-12-15,
[#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600)). Bases
kept across a restart would need a field the entry's payload does not
have (server-storage-format.md 5.2) and a row of the store's tree for
them: a payload of a second version, after the store engine's first
writes.

**The engine's state of a file.** Some of what the server asks of a
hosted file is not a version's: whether it takes changes from its
clients and why not, whether it takes no more changes at all, and which
file on disk the engine last read or saved for it. The engine offers them
itself (`engine::state`, on `FileEngine`), not through a view or `Store`:
`read_only(file)` (the first cause: opened read-only, content the writer
cannot write, deferred work refused, a file the server's user may not
write or whose folder does not allow a save's new copy),
`writes_refused(file)` (a save
whose outcome was unknown) and `file_on_disk(file)` (its device and
inode). They describe the engine's hold of the file on disk and of its
clients, not the content of a version. Two versions with the same tree
can differ in them: a save renames a new copy over the file and changes
its identity on disk and nothing in the tree. And a reader holding an
older version must be told how they stand now: a backup protects the file
on disk now, and a client is refused a change by the file as it is now,
whatever version it read. An engine with versions keeps them once for
each file. The file engine keeps the read-only cause and the identity in
its store and reads them under the store's read lock, as `Hosted` did
before; whether the file takes no more changes it keeps beside the store
(`Hosted::writes_refused`), read without waiting for a writer. Their
writes outside an operation are the engine's too: the identity of the
file it loaded, set before anyone can reach the file
(`FileEngine::loaded_from`), and the read-only hold of a file whose
deferred work a panic left part way (`FileEngine::hold_read_only`). The
read-only hold for deferred work comes from an operation only through its
outcome: deferred field work that cannot be done (op73's or the file's at
opening: an unknown work bit or field key, a value removal or conversion
whose old type is unknown, a work list that is not a list) is decided from
what the version holds, its tree and its bases, with the field catalog
decoded from that tree, before anything changes, and comes back as the
outcome (`store::WorkKept`, `store::NotUpdated::Kept`;
`Outcome::holds_read_only`), not set by the store while it runs; and a save
of finished deferred work that definitely failed (its work taken back) asks
the same. The engine applies it in one place, after the operation's save
(`FileEngine::submit`). Every server applying the same operation to the same
version decides alike, as long as the decoded catalog is the tree's: a
catalog that fails to decode leaves the previous one in place
(`Store::reread_catalog`), so two stores with one tree and one set of bases
can hold different catalogs and decide an op73 differently
([#847](https://github.com/OpenMaker-Dev/openmaker/issues/847)). The rest
of a save's outcome does not go through the operation's outcome: a save
whose outcome is unknown (its copy renamed over the file, the folder's
flush failed) records that the file takes no more changes, and the
hosting publishes it, during the save itself (`Hosted::save_change`),
before the engine applies the operation's outcome; and a save records
the identity of the file it renamed into place as it renames it.
On the store engine every file is read-only
(`ReadOnlyCause::StoreEngine`), no operation's outcome holds it read-only
for deferred work (it takes no changes), no write's outcome is ever
unknown (`writes_refused` is none), and its file on disk is the `.fmp12`
it imported, or checked against what it holds, when it hosted the file.

The callers: the desktop host's read-only reasons (`LocalHost::read_only`,
in the same order of precedence: the reason it was opened with, then no
more changes, then the engine's cause) and its Change Password, a server
script's account steps, every write request's read-only check
(`connection::writable`, op72), the event a file's opening
records, a slot's file on disk for backups (`Slot::saved_file`) and for a close
(`Slot::finish_close_if_drained`), and the check that no other slot hosts
the same file (`hosting::hosted_as`). Whether a file is closing, and which
slot serves it, are the hosting's (`Slot`), as before.

**A file the server may not write.** A save writes a new copy beside the
file and renames it over the file, which needs write access to the folder
only, so a file the server's user may not write (mode 444 in a writable
folder) would be replaced all the same. An engine that saves to the file
it loaded (the file engine; `EngineRef::saves_to_source`) asks, as it hosts
a file and before anything is saved (deferred work included), the
two questions the desktop's host asks as it opens one
(`store::save_refused`, `local::open_file`), of the file's folder and its
entry as a save finds them, never through a link and without opening the
file (so nothing is copied up from a lower layer, no lease is broken and no
time changes): whether the entry may be read and written
(`ReadOnlyCause::NotWritable` when refused or on a read-only file system),
and whether the folder allows the new copy
(`ReadOnlyCause::FolderNotWritable`), each on Unix by the process's
effective ids, as the save's writes are checked (`faccessat`, with
`AT_EACCESS` only when the real and effective ids differ, so that the
ordinary case needs no `faccessat2`); a file named without a folder is in
the current folder. The
entry must first be the regular file just read (its device and inode).
When it is another file, or a question could not be asked (an `faccessat`
that answers neither yes nor no, as `ENOSYS` from a kernel before 5.8 when
the real and effective ids differ), the file is held read-only all the
same, for a cause that says so (`ReadOnlyCause::Unchecked`), the detail in
the log and the alert, with no second try. So with differing real and
effective ids, a kernel without `faccessat2` leaves the check unmade
(`Unchecked`), and a seccomp profile that refuses it with `EPERM` makes it
answer "may not" (`NotWritable`): either holds the file read-only. Any of these holds the file
read-only, with an error in the log, an alert (`Database "<name>" is
served read-only: <why>.`), the startup event 18 `Opened database "<name>"
read only.`, and the cause in the Admin Console's list of files, which
reads it without the store's lock (`Hosted::read_only_cause`), as it reads
whether a file takes no more changes. It is decided when the file is
hosted, as the other causes are: a file whose permissions change while it
is hosted is served as it was hosted until it is closed and opened again
or the server restarts (a file made unwritable is still replaced by the
next save; a folder made unwritable fails the next save, as any save that
cannot write its copy does). On Windows the hosted file check uses the
file's read-only attribute and does not verify its identity or file access
control list ([#851](https://github.com/OpenMaker-Dev/openmaker/issues/851)).
For both hosted and local files, Windows checks the right to
create a file in the folder when OpenMaker opens the directory requesting
`FILE_ADD_FILE`. This creates no entry and works even when the folder
itself has the read-only attribute. The check has not been verified with
backup or restore privileges enabled.
Serving read-only a file the server's user may not write is what FileMaker
Server does [O]: FileMaker Server 26.0.3 opened a file of mode 444 owned by
its user with event 18 `Opened database "<name>" read only.`, listed it
with status `Normal`, and left its bytes unchanged, where the same file
writable opened with event 184 (re/server-logs.md 4,
[#790](https://github.com/OpenMaker-Dev/openmaker/issues/790#issuecomment-7176757453)).
The store engine never writes its source (section 11): it answers no, so a
source the server's user may not write raises no alert there, nothing at
the save's copy name is warned about, and its files keep their own cause
(`ReadOnlyCause::StoreEngine`), which the list shows the same way. The
folder cause (`FolderNotWritable`) and the `Unchecked` cause are
OpenMaker's own, for its own way of saving, a new copy renamed over the
file. FileMaker Server writes a file in place, and a folder its user may
not write does not matter to it as it opens the file [O]: FileMaker Server
26.0.3 opened a writable file in such a folder with event 184 and status
`Normal`, as it opens any writable file (re/server-logs.md 4); a client's
change to that file was not tried. The Read-only mark in the Admin
Console's list is OpenMaker's own too. FileMaker Server also writes the
`fmapp` extended privilege into a file no account of which has it as it
opens the file (event 655), and on a file it may not write cannot, says so
(654) and opens it unshared; OpenMaker does neither
([#863](https://github.com/OpenMaker-Dev/openmaker/issues/863)).

**A file hosted read-only at Open.** The Open reply says that the file is
hosted read-only, whatever holds it so (`Engine::read_only`), as FileMaker
Server says it (re/network-protocol.md 5.6.4). FileMaker Pro then refuses
each change itself and sends none (re/write-path.md 1.6), and OpenMaker's
desktop client refuses them as for a read-only local file
([desktop-client.md](desktop-client.md), "Hosts and their files"). Its
second Open of such a file, before any Login on it and carrying the first
reply's session value, is answered with the first reply as it was, nonce
and read-only bit included, as FileMaker Server answers it. The server
repeats that reply once per incarnation, and a successful Login ends
repeat eligibility. Other Opens of an open file end what the session
held in the file, its Login, locks and staged records, and start a fresh
incarnation (FileMaker Server's answer there is unmeasured). A
file that becomes read-only after a client opened it is not announced to
that client: the Open reply is the only place the protocol is known to
say it, so the client's writes meet the refusals below. No lock is
refused for it: FileMaker Server granted the one lock FileMaker Pro took
on a file it hosts read-only.

**Writes to a file hosted read-only.** No request that would change a
file hosted read-only is answered with the reply of a change that
happened. A write request is admitted once (`connection::writable`, which
says why it refused: the session, or the file hosted read-only), and a
file that becomes read-only after that, as another connection's op73 can
make it, is refused by the engine, which decides again under the write
lock; the request answers either refusal alike, and leaves the session as
either leaves it (a commit's staged records stay staged: the engine checks
before the commit takes any, `writes::commit`). A request whose reply has
no status to carry the refusal fails with the system exception a write
whose save failed gets (MARSHAL, COMPLETED_NO): op13 and op14 into the
file; op70; op73. A part of an upload (op13, op14, op70's list, op88)
admitted before its file became read-only is held as any part is and
answered with its continuation, still charged; the refusal comes with the
next part, or with the last, whose request the engine refuses. A later
part refused so ends the upload it belongs to, the parts held and their
charge given back. An upload into a session's own temporary area (op14,
or op13 with the flag) changes no file: it is refused with that exception
on a file already read-only at admission, to save the work, and staged
when the file becomes read-only after, as its reply says; the op70 that
would commit it is where the file would change, and is refused. The
engine refuses an op13 upload on a read-only file with its own error
(`Reply::UploadToCatalog(Err(..))`), not as an upload that had nothing to
change, and so it refuses one the file cannot hold where it is sent (what
the file writer cannot write there, a change to a value the upload does
not name, or the whole file, an empty destination), on any file. The
others answer their own refusal: op71, op72 and op88 status 200 (access
denied), op87 a failed count, op86 with schema instructions or a key it
reserves the error slot with 200 (at admission, when the program runs,
and when the engine refuses its draft; a key-only program whose file
becomes read-only after it issued its key and before its draft is
submitted answers 800 when the key stayed waiting, which stays queued, or
the program's own answer when another writer had saved it before),
op240's edits a save error (810, or 800 when the edit was made and taken
back) and its Save status 3. In a server script, a step that would open,
create or delete a record answers 6, "File is read-only", where the
script sees it, before it holds anything for the edit (a container's
data, a lock), and a Commit Records after it has nothing to commit and
answers 0, as FileMaker Server answers Set Field, New Record, Delete
Record and Commit Records there (re/script-runtime.md 13.28; 6 for the
other supported steps that reach the check, Relookup among them, is
inferred). Every step the server implements that would change the file
answers 6 there, whether or not it enforces the table's rules, which
matter only once it would write: FileMaker Server's measured answer. A
step it does not implement as written answers 3, as on a writable file,
before the 6: Insert File, an import from a source or with options it
does not import (`import_request`); that is OpenMaker's own answer, and
FileMaker Server's is unmeasured. Set Next Serial Value and the account
steps answer 6 before anything is written (inferred), and the engine
refuses Set Next Serial Value first too, so no save is tried and none
fails. A file that
becomes read-only between a script's steps is not measured: a commit then
fails with the save's error, New Record with 301 from its id reservation,
Set Next Serial Value with 6; a script whose last record
is not stored when it ends has that commit's error as the run's result,
never 0 (op30's reply when it waits; one that does not wait answers only
that the script started). A script sets a global field all the same: its
value is the session's, and needs no record, lock or save. On the
desktop, Change Password answers an unwritten error and a window's saved
found set is not kept, which only the log says. These answers are
OpenMaker's choice; what FileMaker Server answers to such a write on a
file it serves read-only is unmeasured, since FileMaker Pro, told at Open,
sends none, and so is what FileMaker Pro does with each refusal on a file
that became read-only after it opened it
([#790](https://github.com/OpenMaker-Dev/openmaker/issues/790)).

Nor do op13, op14 and op70 answer done for what they did not store or
stage, on any file: a request refused for the session (the file not open
in it, no Login, a set that reads records only, op13 into the file without
[Full Access], op70 with no privilege set or for a record its set
refuses) and a list that is not a slot list each fail with the system
exception. An op70 stores every record its list names or none
(`writes::unstorable`, as a server script's commit checks its records):
each is checked under the write lock before anything is written, and a
record it cannot store refuses the whole commit, with that exception, its
staged records left staged and charged as they were: a table the file
does not have, a record another lock user holds (another connection's,
or the session's own under another transaction id), a new record whose
id was not issued or that a record already has, an entry in the edit form
for a record the file does not hold (deleted, or never created: only an
entry marked new creates a record; OpenMaker's choice, write-path.md 3.4,
[#840](https://github.com/OpenMaker-Dev/openmaker/issues/840)), a staged
record whose modification count is not one, a record whose upload an
earlier commit of the same transaction took and could not save, and a
new record named with nothing uploaded for it (below). FileMaker Server
half-writes a record another lock user holds and answers done
(write-path.md 3.4); OpenMaker refuses.

A record the list names in the edit form with nothing staged for it, and
the deletion of one that is not there, ask for nothing: the commit is
answered done with nothing stored for that entry, and the log says
`commit of record … skipped: nothing is staged for it` (before
[#839](https://github.com/OpenMaker-Dev/openmaker/issues/839) was fixed,
`commit of record … that was never uploaded`). Two such entries
are refused instead, with the whole commit, nothing written and its
staged records left staged
([#839](https://github.com/OpenMaker-Dev/openmaker/issues/839)):

- A record whose upload a commit of this connection took and did not
  store: its save failed and was taken back, or the engine gave no
  commit's answer, and the upload went with it. Answered done, the same
  commit sent again would report as stored what is not, which FileMaker
  Pro's user then believes. The connection's temporary area keeps such a
  record's path with the commit's transaction, one entry for each record
  and transaction (`writes::TempArea`), recorded once the commit's outcome
  is known, so that each record the commit was lent ends up staged again,
  stored, or kept there; a commit of that transaction naming it with
  nothing staged is refused. The entry is forgotten only:
  - when a commit of that transaction that stores an upload of the record
    is saved;
  - when the transaction is given up: op65 for it, or the op65 that
    releases all of the connection's locks;
  - when a commit of that transaction naming it for deletion is saved;
  - with the session (the file closed, logout, the session's end).

  Uploading the record again forgets nothing: until it is stored, that
  upload can be lost too, to another transaction's failed save, and the
  first transaction's commit sent again would then be answered done
  ([#1113](https://github.com/OpenMaker-Dev/openmaker/issues/1113)). A
  store by another transaction forgets nothing either: that transaction's
  upload is not the one this transaction's commit lost.

  op65 forgets whether or not the transaction held a lock: it is the
  client giving the transaction up (FileMaker Pro sends it when its user
  leaves the record, and starts the next change in a new transaction,
  write-path.md 1.1, 4.4), so no commit of it is to come that the lost
  upload was part of. An op62 forgets nothing, whoever sends it and
  whatever it releases: it speaks of one lock, a commit may store a record
  its transaction never locked, and every mistake in forgetting gives back
  the "done" a lost upload must not get, where refusing too long only asks
  the client to upload the record again. The price: after a failed save of
  a record, a later commit of that record in the same transaction with
  nothing uploaded is refused until the transaction stores an upload of
  the record or is given up, even if the client unlocked it meanwhile; no
  client is known to send one (OpenMaker's choice). A deletion by another
  session forgets nothing: the refusal stays true.
  Each entry is charged to the client's upload memory, at most what its
  record was.
- A record marked new (`01`) with nothing uploaded: a record is asked for
  and nothing makes one, so done cannot be true, and a staged edit in the
  same commit would be stored without it. OpenMaker's choice; what
  FileMaker Server answers is unmeasured
  ([#1008](https://github.com/OpenMaker-Dev/openmaker/issues/1008)).

Only these are refused, because an entry in the edit form with nothing
uploaded might come from a stock client, and answered done it says
nothing false (nothing changed): what FileMaker Server answers such an
entry is unmeasured, and so is what FileMaker Pro sends when it has locked
a record and leaves it without a change (the Open Record/Request script
step and then Commit Records; a character typed and deleted, then the
record left; Revert Record)
([#1008](https://github.com/OpenMaker-Dev/openmaker/issues/1008)). The
capture of FileMaker Pro 26.0.3 against FileMaker Server 26.0.3 written out
request by request
([#829](https://github.com/OpenMaker-Dev/openmaker/issues/829#issuecomment-7183624871))
shows five op70, each the request directly after an op14, over a field
edit, New Record, Replace Field Contents over the found set, Import
Records, and a script's Set Field and Commit Records, and nothing else.
A record whose upload a failed save took has no FileMaker counterpart to
measure: the failure is OpenMaker's own.

op73 for a path that is not one table fails too; op73 refused for the
session still answers its empty reply
([#801](https://github.com/OpenMaker-Dev/openmaker/issues/801)).

A continuation whose cursor the connection does not hold (never issued,
finished, or for another operation) answers as its request does. A
download's (op90, op92, op86's results) gets the empty last page
FileMaker Server's code gives (network-protocol.md 5.6.6c, step 1,
derived and not exercised live), which a client reads as the end of the
stream. An upload's (op13, op14, op70, op88, and op86 for a part of its
program) fails with the system exception: nothing of it is held, and the
empty last page would read as the upload done, a program run. That is
OpenMaker's choice against FileMaker's code, unverified. The last part of
an upload this connection completed, sent again, is such a continuation
too and fails, although the first sending was done and stored: the
connection keeps no memory of the uploads it completed. A memory that
answered such a repeat done was built and taken out again: its answer
could not vouch for the work once the session's staging was dropped, the
file had become read-only or the part's bytes were other ones, and no
client is known to send a part twice on one connection (FileMaker Pro
26.0.3 answers a failed request by opening a new session, which holds
none of the old one's cursors). A cursor evicted or refused (an upload
past a limit, a continuation refused) fails with IMP_LIMIT.
`tests/recalc.rs` sends each request first to a writable copy, where it
makes its change, read back, then to a file hosted read-only, and each that
reaches the engine also to a file made read-only between its admission and
the engine's write (`ServerHandle::read_only_before_next_write`).

**A script session's reads.** A server script session reads its file
through readings of its own (`ServerHost::read`), at the points where it
took the store's read lock before: the schema when the session starts and
before a step when the derived state's version moved (`SchemaParts`), a
record, a cell, a table's record ids, a global value, the entries of a
value index a validation checks (unique, existing, a value list from a
field), each batch of a find's finders (`FindSource`), the Design
functions' catalogs and a field's next serial value, a container's
library member, the privilege set, a related-record lookup, and the
account facts. Every read of the file goes through `SessionReads::begin`,
where a test fails it (`Hosted::read_fault`). Two more readings read
nothing of the file, so the test does not fail them: one reads which
cells of a record are containers', from derived state, for the data a
commit uploads (`ServerHost::uploads`); the other adds the indexes a find
built to the file's waiting set, the store's own coordination state
(`ServerHost::store_built_indexes`).

Three reads are kept to one version, because their answer was otherwise
wrong: the Design functions compile from the wire, the catalogs, the
locale and the file's language of one reading, and keep the compiled
schema by that reading's version (`ServerHost::with_design`); a committed
row is read with its containers' file names (`SessionSource::record_values`,
for ExecuteSQL); and a Design call reads the account facts of its session
information in its own reading. `scripts::tests::the_design_functions_read_one_version`
and `scripts::tests::the_reads_kept_to_one_version_take_one_reading` (which
counts the readings through the test hook) check them. Every other read
takes a reading of its own, as each took the store's guard of its own
before, so one call can read two versions when another client commits
between its readings: a statement's rows, a walk over related records (a
reading for each record and each index lookup), a value list over a
field, a layout object's content. What FileMaker does is unmeasured
([#770](https://github.com/OpenMaker-Dev/openmaker/issues/770)).

A reading is let go when its read returns, owning what it read, and the
work after it is done with none held: the find over a transaction's own
records ("The overlay view", below), compiling the Design functions'
schema (but for GetNextSerialValue's first call in a version, which
resolves its field in the version whose serial value it reads), and the
account facts, which check an empty password against the account's
verifier, as a login does (`FileAccount::authenticated_info` checks in
debug builds that no reading is held; the desktop's private host works
its facts out the same way). Other work is still done while a reading is
held, as it was under the store's guard
([#771](https://github.com/OpenMaker-Dev/openmaker/issues/771)): the
schema read again before a step is loaded in its reading
(`ServerHost::refresh_schema`, `Schema::load`); a container member's
streams are hashed and inflated in the reading that read it
(`load_member`, `om_data::containers::read_with`); a check against a
value list from a field without a value index scans and keys the stored
records' values in one reading, until one matches
(`ServerHost::field_holds`), where a unique or existing-value check
without one reads the record ids, then each record in a reading of its
own (`ServerHost::value_held_elsewhere`); the Design functions write the
catalogs they captured to wire in theirs
(`design_catalogs`); and a find runs in its reading
(`ServerHost::query`), also on stored indexes.

The session never holds a reading across a write it submits (every write
is submitted with none held), so a read after its commit, reservation or
account edit reads the version that write made: the session sees what it
wrote (`scripts::tests::a_session_reads_what_it_committed`). Its schema
is cached by the version of the derived state it was read from, and read
again before a step whenever the engine's is another (a schema change, a
script or layout edit, a roll-back that put one back). The account facts,
Change Password's check and a Design call read the reading's accounts
(`Reading::serve_with_accounts`, `derived::Accounts`), and three cases
differ. A security catalog that could not be read is a read that failed
("A read that fails ends the run", below). An account record whose name
does not decode, or whose key is too long for a login reply, is left out
(`hosting::read_accounts`), and answers as no account does: the account
facts read as none and Change Password is refused with 3. An account
record kept with a part that does not decode holds `None` for that part
(its kind, its status, its privilege set, the days its password lasts)
or an unavailable password, and each answer reads only what decoded
(`FileAccount::authenticated_info`): the account type is given only for
a kind that decodes as a FileMaker file account, and a password's expiry
only from what decodes. Change Password is refused with 3 when the kind
does not decode so; with the kind decoded and another part not (a
privilege set it cannot read), it passes that check and goes on to the
account edit's own checks, as before. The privilege set is read through
the security catalog's names and set references alone (each account's
`10` and `0b`, a set's member, each extended privilege's `10` and its set
keys); before, it borrowed the catalog `[23]` whole, the passwords' `06`
with it. How long the store's lock is held, before and after, is in the
pull request that moved them
([#755](https://github.com/OpenMaker-Dev/openmaker/issues/755)).

Lock order: a reading holds the store's read lock. An operation takes
what it needs (`engine::file::needs`): the lock table alone for a lock or
its release (`TakeScriptLock`, `ReleaseScriptLock`, `ReleaseSessionLocks`,
`ReleaseLocks`, `UpgradeLock`, `ReleaseLock`); the store's read lock,
then the lock table, for a client's `TakeLock`; the store's write lock,
then the lock table, for every write. A thread that took a second reading
while it held one, or submitted a write while it held one, would wait
behind a writer queued meanwhile, which waits for the first (#421). In
debug builds every reading and every submitted operation checks that the
thread holds no reading, and fails at once if it does
(`engine::reading::assert_no_reading_held`), so a test that would take the
store's lock twice on one thread fails rather than hang only when a writer
happens to queue. `FileEngine::try_submit` is not checked: for a write it
only tries the store's write lock and gives up when someone holds it,
though it may then wait for the lock table; its other operations go
through the checked `FileEngine::submit`. The check tracks readings, not
a write lock or a store guard taken directly. Every test of `om-server`
runs with it, and the test view answers every read of the fixtures'
servers and of the in-crate script sessions.

**A read that fails ends the run.** A read of the file that fails is
fatal to the script run. This is OpenMaker's own rule for a storage
failure; what FileMaker does when it cannot read part of a file in a
script is unmeasured. The file engine's reads are of memory and fail only
in tests, so no user meets it today. From the moment a read fails, the
session has no effect outside itself but releasing what it holds:

- Nothing reaches the file or the other sessions: a commit, a record id,
  a serial number, Set Next Serial Value, an account edit and a record
  lock are refused with 802 (`ServerHost::refuse_after_failed_read`), and
  a find adds no index to the file's waiting set: it builds into a set
  of its own and adds that only when it ended without a failed read
  (`ServerHost::store_built_indexes`). An index added before the failure
  stays waiting. An index added is not sure to be stored: a client's
  query refused for an index it cannot key takes back what it built,
  which can take back the same index a script added
  ([#729](https://github.com/OpenMaker-Dev/openmaker/issues/729)).
- Nothing reaches the world outside the session and the file engine:
  Export Records, Export Field Contents, Create Data File, Write to Data
  File, Delete File, Rename File, Insert from URL and Send Mail are
  refused with 802 before their effect (`ServerHost::refuse_outside_effect`,
  which each such host method calls first;
  `scripts::tests::a_failed_read_stops_every_effect_outside_the_file`
  lists them). Open, read, position and close a data file, and whether a
  file exists or its size, change nothing outside the session. The other
  steps with such effects (Save a Copy as, Open URL, Perform Script on
  Server from a server script, and the like) are refused on this host
  anyway.
- The step the read failed in runs on with what it read as missing, but
  can change only the session's own state (its globals and variables, a
  record's draft, a find's criteria, a found set, a data file's
  position), all of which goes with the session.
- The script halts after that step, control steps included, before any
  further step or trigger, so that a value read as missing steers
  nothing. The run's error, `Get ( LastError )` and what the caller of
  Perform Script on Server gets are 802, "Unable to open file", as a
  login, Describe Security and a schedule answer one; the run has no
  result (a result an Exit Script gave in the failing step, at the top
  or for a caller, is dropped). The host tells the runtime through
  `ScriptHost::take_step_error`. The runtime asks it before a step
  begins, again once the session was brought up to date for the step
  (`ScriptHost::before_step`, where the schema is read again), and after
  the step, once the step's own handling is done (its error, error
  capture, a transaction reverted on error) and before trigger actions
  and triggers. A step that left the run waiting has its finishing and
  trigger actions run before the runtime next asks; a server session has
  no such step and no runtime triggers. A host that never fails a read,
  the desktop's among them, leaves the hook at `None`. A read that fails
  in the session's close, after the runtime returned, changes the reply
  there (`scripts::run`): its error becomes 802 and its result is
  dropped. At the session's start, a failed read of the schema runs
  nothing.
- What is uncommitted is reverted when the run ends: the drafts of the
  records the session holds and an open transaction. The commit a
  session's close makes otherwise does not happen.

`scripts::tests::a_failed_read_ends_the_run_and_writes_nothing` runs a
corpus of scripts that between them read in every way: Set Field from a
field, a global and a related value; If and Loop conditions; finds, also
in a transaction; Go to Record; Commit and Revert; transactions with and
without Revert Transaction on Error; Delete; Replace Field Contents;
ExecuteSQL; the Design functions; Exit Script with a global, at the top
and in a subscript; Reset Account Password; an edit held across an
account edit, which the schema read again rebases; Change Password, then
Set Next Serial Value; a subscript. It fails the k-th reading of each run
that goes through `SessionReads::begin`, for every k up to the run's
(`Hosted::read_fault`). From the failure on it records each step the
session enters and each operation it submits, and keeps the file's tree
and waiting set as they were; each run must then show no step entered,
nothing submitted but releases (so no lock taken), the tree and the
waiting set as they were at the failure, error 802 and no result. An
ignored run repeats it with every reading from the k-th on failing, as
storage that stays broken. A security catalog that cannot be read inside
derived state is not a reading the hook fails;
`scripts::tests::each_kind_of_read_that_fails_is_802` fails it, with each
other kind of path, through the test view, and checks that Set Next
Serial Value after it changes nothing. `runtime::host_error_tests` in
`om-scripts` checks that a run its host ends has no result. The sweep
does not see an index added to the waiting set and taken back without a
submission, a step body the runtime reaches by a path that does not pass
`before_step`, or an effect outside the file engine other than those the
table of `a_failed_read_stops_every_effect_outside_the_file` covers.

**The overlay view.** A view of one version with some subtrees covered
(`engine::Overlay`). A covered path is read from the node laid over it,
or as missing when nothing is, never from the version; a path neither at
nor above a cover is the version's. The tree it gives is the version's
with each cover applied as `OwnedNode::put` and `OwnedNode::remove` apply
it, and every read gives that tree's answer for a node: one with
something laid below it is a list, with no value when the version lacks
it, without the empty value of a leaf it was, with any other value it
held; one with only removals below it is the version's. A cover with the
empty path changes nothing, as `put` and `remove` change nothing there.

A page of the children of a node above covers merges the version's
children with those the covers decide (a covered child, laid or removed,
and a child on the way to a deeper cover), in key order. Each request it
makes of the version starts within the page's bound and asks for no more
children than the page still needs; a laid child's head is lent from
what lies over it, not copied. Its work can still grow with the covers:
it walks every cover below the node for each page, and it can fetch
heads of the version it then drops, of children the covers decide or
that come after decided ones the page gives first
([#774](https://github.com/OpenMaker-Dev/openmaker/issues/774)). A
covered child the version cannot read does not fail the listing. A child
of the version that cannot be read, and that no cover hides, fails the
page only when the page reaches it. A subtree above covers is built from
that listing: it charges a head, as `om_hbam::tree::memory` counts it,
before it copies it, and with a limit takes one child at a time,
charging each before it reads the next, so a child that alone passes
the limit is refused as too large whatever follows it. A page of
subtrees above covers reads one child's subtree, refused at its limit,
before it asks for the next child. A walk across covered and uncovered nodes gives them in the key
order of that tree. The overlay reads the version's version, and
anything at, above or below a cover counts as changed since any other.
It answers every view operation with the same paging and limits as the
others. `engine::overlay::tests` compares each read with the reference
tree, also through the test view failing what the covers hide, and runs
every page over a view that refuses requests outside the page's bound or
beyond its size.

A server script's find inside an open transaction is two finds, as
before: one over the reading's version for the records the transaction
did not change, the records it changed or deleted taken out of its
answer, and one for the records it wrote, run once the reading is let
go. The second needs nothing of the version but the table's field catalog
`[T, 03]`, copied in the same reading, and the derived state: it runs
over an overlay of a tree that holds that catalog alone, which takes no
lock (`scripts::host::transaction_cover`). The overlay covers the table's
record list `[T, 05]` with the transaction's records alone, its record-id
list `[T, 0d]` with their ids, and its indexes `[T, 01]` with nothing, so
that a find builds each index it reads from those records alone, into a
list of what waits of its own, none of which is stored: what it read from
a store that held those records alone before (`Store::scratch`, kept in
the tests as the reference,
`scripts::tests::a_find_in_a_transaction_answers_as_the_scratch_store_did`).
A covered record's entries in the version's indexes are not seen. Laying
the transaction's records into the version's indexes instead would have
answered a find for duplicates (`!`) and the form checks of a text
field's language otherwise than before.

**The operations' transaction.** An operation reads the file through its
transaction (`engine::Transaction`), which is a view (`engine::View`) of
the version the operation started on with the operation's own writes
applied, and the derived state of that tree (`Transaction::derived`). It
changes the tree with three writes, in the store engine's vocabulary
(`om_store::tree::Edit`, section 6.3), so that the store engine applies
them to its draft with the function that applies an entry: put a node
without its children (`Transaction::put`), remove a node and everything
under it (`Transaction::remove`), and replace a subtree
(`Transaction::replace`: the node, then each node under it in key order,
as an entry holds it). A put creates missing parents and turns a parent
that holds an empty value into an empty list, as `OwnedNode::put` does.
No operation that moved needed a fourth. The entry that stores an
operation does not carry these writes as they were made but the
operation's net change: the draft's net edits against the version it
started on (section 6.5, "The draft"), in which a node written many times
is once and one written as it was is not. Besides the tree, a
transaction writes the version's own state, the bases of stored
calculations (`Transaction::set_basis`; "The basis of stored
calculations", above), which the store engine's entry has to carry as
well.

**Its backing** (`engine::backing`). A transaction reads and writes
through a backing, which holds the file and what a change keeps to be
stored or taken back. The transaction keeps what is its own whatever holds
the file:
- the log lines waiting to be stored;
- the libraries released or emptied;
- the paths it wrote (`Changed`);
- the upkeep scope;
- the guard of a loan;
- a debug build's checks.

Through the backing go:
- the reads of the tree as written so far;
- the writes;
- the change's own record (a write refused, whether the tree was written,
  whether the file counts as changed);
- the state beside the tree (the derived state with its marks and kept
  counts, the bases);
- savepoints (begun, then kept, taken back or left by an unwind);
- the loan of a subtree.

The file engine's backing (`FileBacking`) is its store and the change's
journal, each call what the transaction made of them before the backing
was drawn:
- a write is `Store::write_in` under the journal;
- a savepoint is a journal of its own, taken back or absorbed;
- a loan is the node moved out of the tree and put back;
- the file engine takes the journal back at the end of the operation to
  save or take back.

The store engine's backing (`StoreBacking`, `engine::backing::store`) is
a draft of the file's tree over one version of it in a page store
(section 6.5, "The draft"), with the version's state beside it, and
answers every call as the file engine's does:
- **A write waits for a read.** It becomes the edits that make the tree
  as written: a put of each node that differs from the one there or is
  new, in key order, and a delete of each node that goes. A subtree
  replaced by one that differs in one value puts that value alone, and a
  write that leaves the tree as it was is no edit and no change, as on the
  file engine. The edits wait, in order, and are applied to the draft as
  one batch only:
  - when a read reaches one: a node, a subtree, a listing, a walk or a
    count at, above or beneath the path of a waiting write, through the
    transaction or by a write's own read of the node it replaces;
  - when a checked put asks what the file can hold, and a waiting write is
    at, above or beneath the put's top-level node;
  - when the derived state is read again from the tree, a savepoint or a
    loan begins, or the net edits are asked for;
  - when the waiting edits pass 16,384 edits or 8 MiB, which bounds what
    they hold in memory.

  Three reads that reach waiting writes are answered from the draft
  without applying them, as the writes cannot change them: a node's own
  kind and value with waiting writes beneath it alone (a waiting put
  beneath makes it a list, a leaf's empty value gone; deletes beneath
  leave it as it is, but at the root, whose list flag is its children's);
  a listing or a count of a node's children with waiting writes deeper
  than its children alone, each child on their way a list in the draft
  already; and a full forward page of children before every waiting
  child, when a child after the page survives them. A put asks the same
  of each of its
  ancestors, whether it is a
  list. So a commit's records, each written beneath the table's records
  node, wait together until something reads where one of them is.
- **Its savepoint** is a mark of the draft and a record of its own,
  nested as the file engine's journals nest: kept, the record goes into
  the one around it; taken back, the draft and the state beside the tree
  are put back as `Store::roll_back` puts them back.
- **A read that fails** beneath its draft, where the backing made the read
  for itself (a write's own read, the derived state's or the accounts'
  read again) or a batch or a take-back left the draft broken, is the
  change's, not a savepoint's: no savepoint taken back or unwound forgets
  it, and the change is refused from then on and never stored, while a
  refusal of what the file cannot hold stays with its savepoint, as in the
  file engine's journal. A write whose own read fails answers it as such
  (`WriteError::Unread`), so op73's per-record container store ends the
  work there rather than taking it for a library refusal
  ([#1833](https://github.com/OpenMaker-Dev/openmaker/issues/1833)).
- **Its loan** is a frozen version taken once the waiting writes are
  applied, read at the lent path. A read that fails as the backing looks
  for the lent node fails the loan before any work runs; a read of the
  loan that fails later is noted and answered as nothing there, and the
  loan then fails as a read that failed. A read that fails while the
  derived state or the accounts are read again refuses the change. While a
  loan lasts the file engine's tree lacks the lent node, which it moved
  out, and the store engine's holds it: a listing, a count, a walk or a
  subtree at a proper ancestor of the lent path would differ, and a
  replacement or a removal of an ancestor would take the lent node with it
  on the store engine alone; a debug build panics on any of them
  (`Transaction::lend`). A head read of an ancestor answers the same on
  both.
- **The state beside the tree** (the derived state with its marks and
  kept counts, the bases, and the count of changes against which the
  accounts were last decoded) is kept by each savepoint level as the
  journal keeps it, so that both backings give the same.
- **A value over 65,535 bytes**, more than a node of the store holds
  (section 6.11), is held as the file writer saves it: a list of its
  length (key `00`, four bytes big-endian) and its pieces of 1,000 bytes
  keyed 1, 2, ... (`om_hbam::writer::MAX_INLINE_VALUE`), so that the
  version exports as the file engine's save of the same tree, byte for
  byte (the writer writes a whole value and that list alike). The file
  engine holds the value whole until it saves, refusing only one past 4
  GiB, and reads the pieces once it loads the file again, as the store
  holds them. Lifting the store's bound instead would need another page
  format (its value lengths are two bytes) for one value no client can
  send. No request carries such a value in one node: op13's terminal value
  has a two-byte length (`om_protocol::write::Upload`), and so has every
  slot of an op13, op14, op70 or op88 payload (`om_hbam::slot`, value
  class 7). The server's own values are put in pieces above 1,000 bytes as
  they are made (`om_scripts::text_node` and `bytes_node`,
  `om_data::containers::stream_node`), and a record-id list's entries hold
  at most 496 bytes (`om_hbam::RidList`). One is not: Set Next Serial
  Value stores a field's next serial value whole
  (`writes::set_next_serial`), and a server script can give it any text.
  Within the change that writes it, the backing reads such a value as the
  file engine's tree holds it, a leaf of the whole value with nothing
  beneath it (`engine::backing::store::AsFileEngine`): the change's reads,
  a checked put's look for a value on its path, the catalog and accounts
  it reads again and a loan, so that a value in pieces whose piece is
  itself over 65,535 bytes is a value to both (review of #1838, round 3).
  A write in the upkeep beneath such a value, which the file engine makes
  a list holding it and its save refuses, is not made in the store: what
  is read there differs until the change is refused on both. After the
  change, the engines differ only in memory, until the file engine loads
  the file again: a later change reads the pieces on the store engine,
  and a download of that node gives an empty stream on the file engine
  (`to_wire` cannot write the value) and the pieces on the store engine,
  which is what the file engine sends once it has loaded its save. The
  shadow counts it as a stated difference
  ([#764](https://github.com/OpenMaker-Dev/openmaker/issues/764)).
- **A read with a limit** (a subtree or a page of subtrees asked for
  with a limit of bytes) is not answered as the file engine answers it:
  the store counts the subtree it builds, the file engine the memory of
  the tree it holds, whose room depends on how it was built, and the
  store's page is whole or nothing on an error where the file engine's
  keeps what came before. No operation reads with a limit through its
  transaction; the backing counts any such read, the shadow reports it,
  and a debug build warns of it.
- **A node with children and no list flag** is one the two backings
  answer otherwise. A file can hold one: the file engine's reader keeps a
  key that slots beneath it made a parent without a push of its own as it
  found it (`om_hbam::tree::read_owned`), from the shapes the store
  engine's import refuses
  ([#792](https://github.com/OpenMaker-Dev/openmaker/issues/792)). The
  store holds every node with children as a list. So a put beneath such a
  node of the node there is a change on the file engine alone (the put
  makes its parent a list), and the delete of its last child leaves the
  file engine's node neither a list nor a value and the store's a list
  (pinned by `a_node_with_children_and_no_list_flag_answers_otherwise_on_each_backing`).
  What the store engine holds of such a file is decided with the other
  shapes its import refuses (#792).

**The refusal before logging.** The store engine's version is one its
export can always write: the import checks every node
(`engine::paged::check`), and before a change would be logged the store
engine's backing checks what the change made (`StoreBacking::refusal`), so
that it refuses exactly the changes whose save fails on content on the
file engine: those `om_hbam::writer::rebuild` refuses, and those with a
write the transaction refused (`SaveError::NotWritten` of `InvalidData`).
It checks, over the change's net edits (`StoreBacking::net`):

1. every node put, and every ancestor a put makes or turns into a list:
   `om_hbam::writer::unwritable_key` (a segment over 219 bytes, a path
   deeper than 16, a list holding a value, a list or a value in pieces at
   the deepest level, an item no page holds);
2. every list an operation gave whole to `Transaction::replace`, as the
   file engine's tree holds it after the change's later writes: its
   children in strictly increasing key order, without repeats, as the
   writer requires (an op13 upload out of order fails the file engine's
   save, [#1244](https://github.com/OpenMaker-Dev/openmaker/issues/1244)),
   where the store's tree would put them in order and hold them;
3. a write the transaction refused (`Transaction::refuse`), as on the file
   engine;
4. the store's own bounds (`om_store::tree::check_edits`: 64 segments and
   65,535 bytes of path), checked as each write is made, since the draft
   cannot hold more; the writer's bounds are tighter (16 segments of at
   most 219 bytes), so check 1 refuses such a path at the latest;
5. the export index's bound for every new path, counted as the writer
   writes the node (`om_hbam::writer::written_entry_cost` at most
   `MAX_INDEX_ENTRY`, 1,019 bytes): a value over 1,000 bytes is written as
   a list of its pieces, whose fences and piece keys under the node's path
   can begin a page, so it costs its path's keys and 7 bytes more (8 from
   16,512 pieces on, whose last key takes three bytes, and 10 from
   2,113,664 pieces on, whose last key takes four bytes and a length
   byte), where a shorter value costs them and 4. A value held in pieces is counted once, by its
   length, whenever the change puts a piece of it: also where a list stood
   at its path before the change, which is the same list after it, so that
   no net edit puts the node itself (round 4). That is what the import
   checks of every node of the file the writer writes, so the store
   refuses a change exactly where its own import would refuse the export
   of it (review of #1838, round 3).

What the change holds otherwise than the file engine (a value held in
pieces; what lies past the store's bounds, with the writer's verdict on
it) is kept by each savepoint level, and settled by every later write at,
above or beneath its path as the file engine's tree there then is: also
by a write that changes nothing in the store, so that a node the store
could not hold, then removed, is forgotten. Where a write gives a list out
of key order or with a key repeated, the backing keeps the file engine's
tree there for the rest of the change (`engine::backing::store::Given`):
the file engine finds a child in such a list by a binary search of the
order given, which can find another node than the store's search of key
order, or none, so a later write there changes another node, a put's
check (`put_refusals`) can take a put the store refuses, and a savepoint
taken back puts each node back by the same search, elsewhere than it was
or with the list in key order again. Each write at, above or beneath it
is made there as the file engine makes it and kept in a journal of the
savepoint level as the file engine's journal keeps it, and a level taken
back is rolled back there the same way. While that tree is out of order
the check is the writer's walk of it; once it is in key order the store
is given it, so that a list given out of order and then put in order, by
a write or by a take-back, is stored on both. Under a key such a list
repeats the store holds the node given last, each put replacing the one
before it with everything beneath: a value over 65,535 bytes at or beneath
an earlier node under that key is not noted as held in pieces, since the
store holds none of it, and reads beside it join no pieces (round 4).
A write past the store's bounds makes in the store the ancestors the file
engine's put makes (lists, a value among them a list holding it), so that
only the part past the bounds differs, and its verdict is kept where that
part begins (`engine::backing::store::Held`).

A refused change is not stored: nothing of it is kept, and the reply is
the failed save's, from the same code (`Outcome::not_stored` with
storage error 800, the locks taken back, staged uploads as a failed save
leaves them). What the writer accepts and writes in another shape is
held as the file engine holds it in memory and exported as its save
writes it: a list with an empty value as a bare list
([#754](https://github.com/OpenMaker-Dev/openmaker/issues/754)), a value
of 1,001 to 65,535 bytes in pieces. The one stated difference is check
5: the file engine fails its save only when its whole index passes 16
levels, which no check of one path can know, so a path past the bound is
refused where the file engine may store it. It does store the measured
cases: a value of 1,001 to 131,073 bytes under keys that cost 1,013 to
1,015 bytes, which the store engine refuses, is saved by the file engine
(`the_index_bound_is_where_the_store_engines_import_refuses_the_export`). No request FileMaker Pro
sends reaches it: FileMaker's 66 templates reach 155 bytes against
1,019, and a catalog's keys are short ids; only an op13 upload of many
keys of up to 219 bytes each does. The shapes oracle
(`engine::tests::export_refusal_oracle`: the shaped trees of
[#751](https://github.com/OpenMaker-Dev/openmaker/pull/751), every kind
of operation and hostile op13 uploads, each saved for real) and the
shadow compare every other case and count that one, and the oracle
exports every version both store, from the change number the file
engine's save started from, and compares it with the file that save
wrote, byte for byte.

The shapes the import refuses
([#792](https://github.com/OpenMaker-Dev/openmaker/issues/792)), on the
write side:

- **A list with an empty value** ([#754](https://github.com/OpenMaker-Dev/openmaker/issues/754)) can be uploaded (op13: a push slot
  with a zero-length value). The store engine's backing holds it as the
  file engine holds it in memory, so every read of the transaction, and a
  write at, beneath or above it, answers alike, and its export writes a
  bare list, as the file engine's save does. Once the file engine has
  loaded that save again it reads a bare list where the store keeps the
  empty value: a download of the node then differs in that one value, on
  the first load after the save that wrote it and from then on. That is a
  stated difference, which the shadow counts at the operation that stores
  it (below); no FileMaker Pro 26 template holds such a list, and what
  FileMaker does with one is unmeasured
  ([#754](https://github.com/OpenMaker-Dev/openmaker/issues/754)).
- **A value of 1,001 to 65,535 bytes held whole** comes from any upload or
  commit with a value over 1,000 bytes. It is held whole on both, and
  exported in pieces as the save writes it; after a load the file engine
  reads the pieces, which every reader of a value reads alike
  (`OwnedNode::assembled`, `om_scripts::node_bytes`).
- **A value over 65,535 bytes**: held in the writer's pieces (above).
- **A path whose export index entry could pass 1,019 bytes**: refused
  before logging, check 5, the stated difference above.
- **What the writer cannot write** (a segment over 219 bytes or empty, a
  path deeper than 16, a list holding a value, a value under a value):
  refused before logging by check 1, where the file engine's save fails on
  it, with the same reply.
- **Children out of order or repeated**: refused before logging by check
  2, as the file engine's save fails.
- **A node with children and no list flag**, and **a node neither a list
  nor a value**, are not written by any operation: an upload pushes every
  node that has children, a write beneath a node makes it a list on both
  engines, and the second arises only on the file engine, from the first,
  when its last child goes. A file holding the first is one the import
  refuses: the store engine does not host it, and the shadow makes no twin
  of it and counts it (above).
- **Page 0 the writer does not write, and the five shapes
  `om_hbam::stream` refuses**: no operation writes page 0 or the page
  chain.

It logs nothing yet: the store engine hosts its files read-only, and
`View::changed_since` answers by the version, as the file engine's tree
does, not by the stamps of the draft's pages
([#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600)).

**The shadow** (`engine::shadow`, debug builds). Each operation the file
engine runs over a transaction is run again on a twin of the file in a
page store in memory, over the store engine's backing, with the same
draws of the clock and the random source, and what the two runs give is
compared; a difference panics once the file engine's operation is done,
failing the test that made it. The twin is made from the file engine's
tree at a load's first operation, and after each operation the net edits
of its draft are applied to it in one unit, the entry the store engine
will log, or nothing when the file engine took the change back. It is
made again when the file engine's tree changed outside a shadowed
operation (a debug build counts the tree's changes), when a save that
failed took out an index, and after a counted difference, once the file
engine's tree holds nothing past what the store holds: after a value it
accepted past that, not until the file is hosted again, the value then
in pieces, each operation of that load counted as not run until then.
Each operation starts from the file engine's state beside the tree as it
is then.
Compared for each operation:
- its outcome (reply, notices, read-only hold);
- what the transaction keeps beside its writes (a commit begun, ids
  reserved, member keys written, log lines for once stored, libraries
  released or emptied), and whether the change wrote the tree, has
  effects, or had a write refused;
- the calls it makes of the lock table: recorded on the file engine's run
  with their answers and given the same answers on the twin's, which
  touches no table, so the twin must make the same calls in the same
  order; and what the operation keeps of its locks to release or take
  back;
- the draws, in number, kind and order;
- how the change ended against the store engine's refusal before logging:
  a save that failed on content (`InvalidData`) is refused by the store
  engine with the same error, whose text the reply carries, so the reply
  is the same (counted as refused alike); a change the file engine stored,
  the store engine would store; a change the file engine keeps unsaved (a
  file hosted read-only, an operation that saves nothing) and the store
  engine refuses is counted, as are the stated differences (a path past
  the index bound, a value held in pieces); `shadow::FileEnd`;
- once the file engine stored the change or took it back, the tree node
  for node and kind for kind at and beneath every path either backing
  changed (the trees being equal elsewhere since the twin was made,
  compared whole then), the derived state, the verified-index marks, the
  kept counts and the bases.

A test that fails a read of the file engine's transaction (`READ_FAULT`)
fails the same read of the twin's: the fault tests run every failed read
on both backings, and the number of reads and what the failed read found
(past the first write, beside the tree) are compared too. Not run on the
twin, and counted with the reason: an account edit that carries
passwords, which are never copied; and the operations of a file whose
tree holds a value or a path past what the store holds, or a node with
children and no list flag, each counted apart. Counted differences: a
value over 65,535 bytes, which the store holds in the writer's pieces and
the file engine whole until it loads its save again (above); a list
carrying an empty value, stored, which the file engine's next load reads
as a bare list (above); and a write past what the store holds, which no
operation is known to make. Each is counted only when the file engine
kept the change, which is known once its save ended: a change it refused
on content is compared with the refusal before logging as any other (a
list carrying an empty value and a key repeated, refused alike; review
of #1838, round 3).
Counted too: net edits past one entry's bounds, which this store does
not log yet; and an operation whose failed save took an index the file
cannot hold out of the file engine's tree, whose outcome is compared and
whose tree, state and end are not. That is one of the three ways a save
can fail on content already in the tree before the change, which the
refusal before logging, checking what the change made, does not see: a
file loaded with content its writer cannot write is hosted read-only
(`ReadOnlyCause::Unwritable`), so none of its changes is saved; an index
a read left waiting, dropped by the save (counted, as above); and a change
the file engine kept unsaved (a server script's op71), refused before
logging where it was made (counted, `UNSAVED_REFUSED`). Every version the
store engine holds is one its writer writes (its import refuses the
rest, and every entry is checked), so none arises there. The oracles print what was compared,
taken back, refused alike, not run and counted at their end when the
shadow is on. A difference panics with where it is and no content of the
file: kinds, counts, short digests, and paths whose segments that can hold
content (anything beneath a field's index, whose keys are the text
indexed, and any segment longer than an id) are printed as their length.
The write check (`Server::checking_reads`) and the oracles switch the
shadow on when
`OM_STORE_SHADOW` is set to anything but `0`; it is off otherwise, as it
made om-server's suite take 1.9 times as long
(docs/performance/transaction-backings.md). `OM_STORE_SHADOW_LOG` notes
each operation's kind, what became of it and the hosted file's name in a
file, a line of tab-separated columns for each. A debug build of
the server switches the shadow on at its start too when the variable is
set, without a test server's read and write checks, so that what real
clients send is run on both backings. There a difference is written to
the log as an error and never panics: the operation answers as the file
engine answered it, and what follows its answer (the staged records
settled, the notices to other clients) happens as without the shadow.
The notes go to a file the server makes new at its start and keeps open:
a name that exists, a database's, the name a save makes a hosted
file's new copy under (`<file>.omsave`), or one that is not plain ASCII
(which a folder may fold onto one of those) is refused, and the server
does not start, so that nothing it hosts is written to and no save is kept
from its copy. A twin whose store has
grown past twice the pages it was made with and 4,096 more is made
again from the file engine's tree, since a twin's pages are held in
memory and none is freed. The comparison runs while the operation holds
the file for writing, so the file's other clients wait for it, longest
while a twin is made; and the deferred work a file is opened with at the
server's start runs before the shadow is on, so it is not compared (the
same work after a file is closed and opened again is).

Three more things the transaction offers, for op73's field work and the
deferred work a file is opened with (`engine::field_work`), each what the
store's own work did beside its writes:

- **A loan** (`Transaction::lend`): a subtree lent, whole and read-only,
  to what cannot borrow the transaction (the calculations' container
  reader, which the evaluator holds as `'static`) for a stretch in which
  the operation writes elsewhere, and taken back when the stretch ends or
  unwinds. op73's recalculation reads its table's library this way while
  it rewrites the table's records: every calculation of the
  recalculation reads the library as it stood before any of the
  recalculation's own stores, which come after every record was
  recomputed. The file engine moves the node out of its tree, uncopied,
  and puts it back where it was, as the store's work always lent its
  library; nothing of it is a change or goes into the journal. The
  checking transaction takes the same node out of its tree for the loan.
  While it lasts nothing writes or reads at or beneath the lent path
  through the transaction (a debug build panics if anything does). The
  store engine will give an owned, read-only view of the subtree as the
  transaction holds it at the loan: the version's pages with the
  transaction's earlier writes beneath the path laid over (op73 releases
  container data before its recalculation lends the library), frozen for
  the loan. A read of it that fails there is noted by the loan and
  answered as a member the library does not hold, and the operation then
  counts it as a read that failed, which takes its change back ("Moving
  the other readers", item 5). A loan ends with the closure that holds
  it, so it cannot outlive the operation, and loans do not nest.
- **A savepoint** (`Transaction::savepoint`): a part of the change that
  an error takes back to where it began, in the tree and beside it (the
  derived state with its marks and kept counts, the bases, whether the
  file counts as changed, the log lines waiting for the change to be
  stored, the libraries released or emptied, whether the derived state is
  to be read again), while the rest of the change stands. op73 and the
  deferred work at opening run whole from one, so that a read that fails
  takes back whatever they changed ("Moving the other readers", item 5),
  and op73 stores each record's recomputed container data from one, so
  that a refusal of the library's leaves that record's container values
  as they were and the work goes on. It is the store's nesting of
  journals, which its work always used for it: the writes go into a
  journal begun at the savepoint, which `Store::roll_back` takes back or
  the change's journal takes in (`Journal::absorb`), a node written before
  the savepoint and again after it kept by both.
  `Transaction::past_first_write` counts the writes made before the
  savepoint. The checking transaction checks a change taken back to a
  savepoint as it checks a roll-back: the tree, the bases, the marks, the
  kept counts and whether the file counts as changed must be those at the
  savepoint. In the store engine's entry the writes taken back are not
  there.
- **The file counted as changed** (`Transaction::count_as_changed`), and
  **every mark and kept count forgotten** (`Transaction::forget_marks`):
  op73 that changed the file always counted it as changed since its save,
  whether or not a write changed the tree (an index it could not build in
  its language, values it found nothing to remove from), so its save
  writes the file and a save that fails answers that it was not stored;
  and it forgot every verified-index mark and kept count of the file and
  advanced the generation, so the accounts are decoded again. Both are
  kept in the journal; the store engine has no unsaved count (its change
  is the entry, empty or not) and keeps the marks as each server's own
  cache.

What the transaction answers about its own writes is the contract every
engine's transaction keeps: every read gives the tree as written so far;
a write that leaves the tree as it was (the same node put where it is, a
missing node removed) is no change, with nothing to store or take back;
`Transaction::derived` is the state of the tree as written, its catalog
and its accounts both; `changed_since` is true for a path at, above or
below one the transaction changed, a parent a put created or turned into
a list included (so for that parent's other children too) (it may be
true where nothing changed, never false where something did); and the
transaction's version stays the one the operation started on. The
transaction keeps the paths it changed in path order with a count of
those beneath each ancestor (`Transaction::wrote`, `Changed`): a write
costs a lookup of its path's prefixes, whatever the number of writes
before it, and at most 1,024 paths are kept; past that, the paths beneath
the deepest ancestor of the newest one with two or more beneath it are
kept as that ancestor (a table's records `[T, 05]` once over a thousand
records were written, a library's members `[T, 1f, 05]`, at worst the
root), so `changed_since` grows coarser, never wrong. Nothing but tests
asks a transaction `changed_since` today; the store engine will, where a
coarse answer costs a read again.

In the file engine each write is applied to the store's tree at once,
under the commit's journal (`Store::write_in`), so a failed operation or
save puts every node and flag of the tree back as before
(`engine::tests::every_change_not_stored_leaves_every_node_and_flag_as_it_was`,
the seeded test of [#751](https://github.com/OpenMaker-Dev/openmaker/pull/751),
unchanged); a roll-back puts back the derived state from before the
change, with its decoded accounts and its verified-index marks, and
advances the store's generation, counting those accounts as current, so
they are not decoded again; and a save
that failed on content the tree held before the change takes the field
indexes among it out (`Store::drop_unwritable_indexes`). Whether a write
changes nothing is decided on the tree's content: the root's own list
flag is not content (the writer writes only its children, and a tree
loaded from a file has it clear, as no slot names the root). A put the
file cannot hold there (`om_hbam::writer::put_refusals`, checked on the
node where it is: beneath a value, or a node the writer cannot write) is
refused and changes nothing; an operation logs it as before, or, where its
own checks leave no refusal to expect (op87, op88, op240), fails its
commit with it (`Transaction::refuse`). Two kinds of write are not
checked so, each made as the operation always made it, in place, its
questions asked before: the writes of the upkeep scope
(`Transaction::upkeep`), which a commit's upkeep of its records, record
lists, index entries and counts opens, its questions asked of the tree as
it stands before each record is written, and op73's field work and the
deferred work at opening, every write of theirs, their questions asked
where the store's own work asked them; and a server script's commit's
change to a container library, beneath whatever the library holds,
asking only the library's own rules (`Transaction::replace_unchecked`;
all in "Moving the other readers", item 5). Whether a write reaches the
derived state is decided by its path (`store::feeds_derived`): everything
outside the tables and the file's container library `[1f]` does, and in a
table its root and its field catalog `[T, 03]` do, but for a field's next
serial value `[T, 03, 05, F, 0c]` and the deferred field work `[T, 03, 01,
fd]`, which the derived state leaves out; a put that creates a parent or
turns one that is not a list yet into one counts by that parent's path
too, but in a commit's upkeep, whose parents (a table's node the tree
lacked among them) hold no catalog the derived state reads, and for which
the commit never read the schema again. Such a write advances the
store's generation, which the accounts follow, forgets every
verified-index mark, and has the schema and the accounts read again
before the derived state is next used, or when the operation ends
(`Transaction::settle`). A write forgets the
verified-index marks it can make wrong (`Store::forget_verified`): at,
above or below a table's records `[T, 05]` or its record list `[T, 0d]`,
or at or above its indexes `[T, 01]` and a field's `[T, 01, F]`, those
of the table or the field; at or below a field's postings, value `[T, 01,
F, 00]` or word `[T, 01, F, 01]`, that index's. The agreement check reads
the postings and the records alone, so a field's counts `[T, 01, F, 10]`
and `[T, 01, F, 11]` touch no mark, nor does a serial value, a library
member or the rest of a table; the kept counts ("The kept counts",
above) are forgotten with the marks. Two kinds of operation write in a
scope of their own (`Transaction::upkeep`), whose writes forget no mark
and no count by their paths: inside it the operation answers for them. A
commit's upkeep of its records, their record list and their indexes
(`engine::records`) keeps the mark of an index it kept current entry by
entry and says the others itself (`Transaction::mark_index`: a value the
rules key to nothing marks its index as disagreeing, and an index marked
so stays so, swept rather than kept), and keeps the counts it knows
(`Transaction::keep_counts`). op73's field work and the deferred work at
opening (`engine::field_work`) keep none: when they changed anything they
forget every mark and count of the file at their end
(`Transaction::forget_marks`), as the store's own work always did, and
nothing they do in between reads a mark or a count. An upload into an
index or a record does not open the scope. Every write that changed the tree counts it
as changed since its save, and a record a commit writes counts as a
change even when it is the record there (`Transaction::replace_counted`):
the commit is saved, and a save that fails answers that it was not
stored, as a commit always answered for the records it wrote. That is
OpenMaker's behaviour kept: what FileMaker Server does with a record
uploaded as it is stored is unmeasured
([#1008](https://github.com/OpenMaker-Dev/openmaker/issues/1008)). The
store engine's entry would carry it as any put of the record, the
record's node and then each node under it.

Before, each operation changed the tree through the store's own helpers,
which read the schema again after any upload or schema write, whatever
its path, and advanced the generation with it. What that did as a side
effect, and which writes do it now:

| Side effect | Before, after | Now, after |
| --- | --- | --- |
| The derived state read again (the catalog, the calculation catalogs, whether the locale record is there; the locale, date order and file language stay those the file was loaded with), and with it the server script sessions' schema, which they keep by the derived state's version | every op13 upload, op86 write and op240 edit, and the account edits (not saved found sets, op71, op72, op87, op88, member keys) | a write at a path the derived state reads, or one that creates or turns such a parent; read at `Transaction::settle` |
| The verified-index marks forgotten (`engine::records`) | each of those and a saved found set (the generation), op73's field work, a roll-back | all of them: a write the derived state reads, op73's field work; a table's: a write at, above or below `[T, 05]` or `[T, 0d]`, or at `[T, 01]`; a field's: a write at `[T, 01, F]`; an index's: a write at or below `[T, 01, F, 00]` or `[T, 01, F, 01]`, not the counts `[T, 01, F, 10]`, `[T, 01, F, 11]` (`Store::forget_verified`), and a failed save that took the index out. They are kept with the derived state ("The verified-index marks", above), so a roll-back puts back those from before the change instead of forgetting them |
| The accounts decoded again (`Store::follow_accounts`) | after the operation, when the generation moved | at `Transaction::settle` with the schema, so `derived()` gives an account as written; after the operation when a later write moved the generation |
| The tree counted as changed | every such write, one equal to what was there included, and an op86 batch of writes even when every one was refused (op13 returned before it on a refusal) | a write that changed the tree |
| The derived state kept for a roll-back (`Journal::schema_from`) | at each such write | at `Transaction::settle`, before it changes |

No reply changes, but for these cases, each OpenMaker's own and not
compared with FileMaker: a write equal to what is there (op13 uploading
what the file holds, an op86 put of it) was a change before, saved, and
answered with the storage error when the save failed, and is none now, so
the file is not rewritten and the request is answered as one with nothing
to store; op72 giving the value a field holds kept nothing to take back
before (it kept the serial only when it changed) but counted the tree as
changed, so its save was tried, and a failed one raised an alert that
the changes are kept, its reply unchanged, and now it changes nothing and
a clean file is not saved; Set Next Serial Value giving the value held
kept the serial always, so with saves failing the step failed with the
storage error and an alert that the change was taken back, and now the
step succeeds (with older unsaved changes the save is still tried, and a
failed one alerts that they are kept); an op86 whose every
put is refused counted the tree as changed and so rewrote a clean file,
and changes nothing now; the index a find stores, when its put is refused
(the field's `[T, 01, F]` a leaf with a value), was kept in the journal
before the store refused it, so with older unsaved changes and a save
that failed the request was answered with the storage error and an alert
that the change was taken back, and now the refused put writes nothing,
the save of the older changes is still tried, its failure alerts that
they are kept, and the request succeeds (the find's own result is the
same either way); a saved found set no longer advances the
generation (an account edit still does: the accounts catalog `[23]` is
read by the derived state); and Delete Account removes the account's
member and writes the index instead of rewriting the whole catalog, so a
catalog that holds something the file cannot write elsewhere no longer
refuses it.

The library's rules (`library::Reads`, `store_changes`, `adjust_changes`)
read a library through a small interface and say their changes as puts
and removals: op87 and op88 write them through the transaction, a commit
applies them to the library in memory, and both refuse through the same
check read through a view (`library::refusal`). The header's member count
is the number of entries in the member list `[L, 01, 07]`, and a deleted
table's library members are counted the same way, which a view gives
(`View::count_children`): the file engine's tree, its readings and its
transaction from the node's length, as before, and other views by
listing.

The checking transaction (`engine::checking`, debug builds, switched on
with the test view: `Server::checking_reads`, `LocalHost::checking_reads`,
`FileEngine::check_writes`) keeps the tree the operation started on and
applies the writes to it as they are recorded, as edits, in order. What
it compares: every structural read through the transaction (a node, a
subtree, a page of children or subtrees, a walk, a count) is answered
again from that tree and must be the file engine's answer; at the end,
that tree must be the file engine's tree node for node and kind for kind,
and the derived state must be what the tree decodes to; and, when a write
was recorded, the tree must count as changed. It does not compare
`changed_since`, which the transaction answers from its own record of
what it wrote (its own tests cover it), nor whether a write that it did
not record (one that changed nothing) left the tree counted as changed.
A difference
panics, naming paths only (an account's node holds its password's
verifier). It checks the version's own state and the marks too: the
bases must be those the transaction's basis writes made; whatever of the
bases, the verified-index marks and the kept counts changed, the journal
must keep as it was, to put back; every mark that an index agrees must
hold for the tree, and every kept count must be what its index holds, at
the end (but for a change with a refused write, which its save takes back
part way as it may be: its roll-back is checked), and again once the
change is stored or kept with a save whose outcome is unknown
(`Settled::after_stored`); no basis
may be of a table the tree does not hold; and after a save that failed,
whether or not the operation had anything of its own to take back, the
bases must be those the operation started with, and the marks and the
counts exactly those it started with, less those of the indexes the
failed save took out, which the store lists for it
(`Store::dropped_indexes`, debug builds; `Settled::after_roll_back`). The server's,
`om-author`'s and `om-gui`'s tests run with it, every operation's writes
checked: no operation changes the tree through the store's helpers any
more. A loan (`Transaction::lend`) takes the lent node out of the check's
tree too, and a savepoint taken back must leave the tree, the bases, the
marks, the kept counts and whether the file counts as changed as they
were there (`Check::taken_back`). It found
one write that bypassed the derived state while the operations moved:
op13's upload to `[T, 03, 01, fd]` created the missing `[T, 03, 01]`,
which the calculation catalogs read, without reading the schema again.
What it cannot catch, besides what it does not compare: a write and a
reply that agree with each other but are wrong (it compares the file
engine with itself, not with the base or with FileMaker); the order of
notices and locks; the tree a roll-back leaves (the seeded test covers
it); the generation; a mark that an index disagrees, which may be stale
without harm; a mark between writes (one a commit consumed while wrong
and forgot before the end, or one wrong in the middle of an operation and
true again by its end), since it checks marks at the end, after the save
and after a roll-back only; the derived state between writes, which it compares only at the end, and not at all when the
catalog does not decode; and whatever the
test suite does not run.

**Moving the other readers.** The readers below are all moved: none holds
the store (`Hosted::read_store`) or reaches the store's helpers from inside
`run` any more. Each is listed
with the `Store` helpers it reads through, what it reads (one node, a
list a node's children make, or a subtree whole), and what it needs that
views and derived state do not give yet. No connection handler is among
them, nor anything of the hosting, the desktop's private host, the
authoring extension, schedules or server scripts: outside the file
engine itself (`engine`, `Hosted`'s store and its guard), only the
operations' own reads take `Store`. They move in this order, the smaller
first, each with the test view's runs of its tests:

1. The security catalog, the desktop's private host and schedules: moved
   (Views, above).
2. Server scripts and their host: moved ("A script session's reads",
   above).
3. Backups and exports: moved ("Exports", above). A backup takes one
   reading for one open of the file on disk (`FileEngine::stored`), as it
   opened the file under the store before, and copies it after;
   `LocalHost`'s `prepare_copy` is an export of the current version or a
   compacted copy.
4. Admin commands and the hosting state: moved. They read the engine's
   state of a file ("The engine's state of a file", above), not a view.
5. The operations' own reads and writes inside `engine::run`: moved for
   op60's modification count, op71's and op72's counters and Set Next
   Serial Value, op13's upload, op86's member keys and schema writes,
   op87's and op88's library members, op240's edits, the account edits,
   the desktop's saved found sets, the indexes a find stores (op86's
   `StoreIndexes` and its program's indexes, `schema::store_indexes`:
   the table's records read through the transaction, each index written
   whole), and a commit's records (op70 and a server script's commit,
   `engine::records`) ("The operations' transaction", above). A commit
   reads a record's presence from its head and the record whole
   (`View::subtree`), the last issued id from `[T, 00]`'s head, a
   privilege set's record limits (`derived::record_limit`) and hidden
   fields from the derived state; which fields have which indexes from
   the heads of `[T, 01]`'s and each `[T, 01, F]`'s children; the entries
   a move changes by their keys (`om_query::upkeep::entries_at`), each
   written by its key, and whether an index is left without entries from
   a page of one child; an index node's own value from its head, and a
   value in pieces along a path from its children's heads
   (`derived::value_on_path`, which reads no subtree to rule one out);
   the record list `[T, 0d]` from a listing of its heads, written whole;
   and every pass over a whole index (the check of an index without a
   mark, a sweep, a count it does not know, "The kept counts", above) in
   one walk of the index (`View::walk`), reading each entry as the walk
   lends it and copying none, not through the listing a find reads an
   index through. On the file engine a walk of a value index of
   1,000,000 keys took 122 ms, listing its keys and reading each entry by
   its key (`om_query::upkeep::entries`) 624 ms, and the index read
   whole, as before, 59.5 ms; the store engine's own measurements give
   2.3 to 2.6 s for a walk of such an index against 3.7 to 4.2 s for the
   check through the listing ([store-engine-file.md](performance/store-engine-file.md),
   "Hosting on the store engine"). A server script's container data is
   stored, counted and released as the library's rules decide it
   (`library::store_changes`, `adjust_changes`), as op87's and op88's
   are, a refusal of `library::refusal` refusing the commit; and written as
   the commit always wrote it, in place, beneath whatever the library
   holds, without the transaction's check of what the file can hold
   (`Transaction::replace_unchecked`): a release beneath a header held as
   a value is made as before, and fails the save where the file cannot
   hold what it leaves, as before, with the save's error, where the check
   would have refused it with another text
   ([#1242](https://github.com/OpenMaker-Dev/openmaker/issues/1242)). The
   commit's other writes, its upkeep (its records, record lists, index
   entries and counts, `Transaction::upkeep`), are made the same way, in
   place, without that check: before it writes a record the commit asks
   the questions it always asked, of the tree as it stands then (the
   record's own and each index's, `engine::records::record_refusal`),
   and none of its writes after them is asked again, so that none is
   refused part way by a shape the commit's own writes left a moment
   before. A move that takes a record out of the last entry beside a
   length header leaves the index node reading as a value of length zero
   (`OwnedNode::assembled`); the entry it joins is put beneath it all the
   same, as when the commit edited the store's tree in place, where the
   check refused it (the second review of
   [#1241](https://github.com/OpenMaker-Dev/openmaker/pull/1241)). A record that a later
   record of the same commit, or a later commit, would write beneath
   such a node is refused by its own questions, as before. A node the
   file cannot hold fails the save, as before. What a commit's save did before
   it wrote the file (each table's record list, the sweeps, the counts)
   is the end of the operation now, so the checking transaction checks
   it and an entry would carry it, and the save writes only the file.
   Nothing a client or a script can see changed: the operation and its
   save run under one hold of the store's write lock, one journal for
   each operation, and no reading can be taken between them; and the
   bookkeeping writes what it wrote, after every record, as before. A
   read that fails (the store engine's; the file engine's never fail)
   refuses the commit. Before its first write, as the transaction's
   journal tells it (`Transaction::past_first_write`: a write made, or a
   write refused, as a record its own questions refused), wherever the
   read is (in the checks before the commit begins or among its writes
   before the first), it is refused as one that cannot be stored and not
   saved, its journal let go rather than taken back: before its first
   write a commit has changed nothing beside the tree but verified-index
   marks of the checks it completed, true of the tree as it is (it sets
   no basis, keeps counts only at its end, after its records, and logs
   only once stored; `Transaction::withdraw_commit`, which a debug build
   checks):
   nothing written, every upload of op70's left staged (the one a record
   write had taken out put back), op70 answering with its system
   exception and a server script's step with 802, as a read that fails
   ends a script run ("A read that fails ends the run", above). After
   it, the commit is taken back whole and answered as not stored, op70's
   system exception and the step's 800, and an upload it had taken out
   is lost with those it wrote, as a save that fails loses them; a write
   refused before the read keeps its reason, which the failed save logs
   and answers with, as it does without the read.
   That is OpenMaker's own rule: FileMaker has no such failure to compare
   (`engine::tests::a_read_that_fails_refuses_the_commit_and_changes_nothing`
   fails each read of a commit in turn).

   op73's field work and the deferred work a file is opened with
   (`engine::field_work`, [#808](https://github.com/OpenMaker-Dev/openmaker/issues/808))
   moved last. They read the work list `[T, 03, 01, fd]` whole (it holds
   one entry per field the change named, as op13 uploaded it), the bases
   (`Transaction::basis`) and each field's formula for the basis the work
   leaves (`recalc::field_basis`), the table's global values `[T, 08]`
   whole, the catalogs a calculation reads (`[3]`, `[16]`, `[T, 03]`,
   `derived::with_calc_inputs`), the heads of the field definitions and of
   their indexes, and the records in pages of 512 of a listing of `[T, 05]`
   (`View::subtrees_page`; FileMaker Server's own walk commits every 512
   records, schema-path.md 7.2), each record whole and each that changes
   written whole, in passes as the store's work made them (values of a
   deleted or retyped field dropped, values converted to dates or
   timestamps, stored calculations recomputed), each pass seeing what the
   passes before it wrote. A container library is read by member, by key:
   its reference counts for a release (`library::reference_count_at`), a
   member a recomputed value names, of any table's library, by its key and
   its MD5, and the library's own rules over it (`library::refusal`,
   `plan`, `store_changes`, `adjust_changes`). An index is built from the
   records (`derived::index_entries`, as a find's on demand), whole in
   memory, and written whole with its counts. Every write is made in the
   upkeep scope, in place as the store's work made it, asking only the
   questions it asked, where it asked them, of the tree as it stood then:
   none before the work list's removal, a global's or a record's values
   dropped or converted, an index dropped, or a recomputed value (but
   whether the record holds a value of its own, which is passed over);
   the library's own question before each release, each store of a
   recomputed value's data and each count it adjusts (a release refused is
   logged and not made; a store or count refused takes that record's
   stores back to their savepoint and the record keeps its container
   values, logged); and before an index is written, with the field's old
   index removed, whether its counts leaf and then its node can go beneath
   the field's node (`put_refusals`, read through the transaction), a
   refusal logged and nothing written. A record whose modification count
   is the largest a serial key holds keeps its values, as before, with
   one exception, also as before: where a field's type changed to
   container, its cells hold values of the old type, which are no
   container values, and such a record loses them without counting the
   change, logged (`field_work::drop_retyped_cells`). A value rewritten
   as a date or a timestamp is written to the cell it was read from: a
   record that held no modification count gets one, before the cells
   whose keys follow the count's, and the rewrite is made where its cell
   then lies (written at the place noted before, it replaced another
   cell: the review of
   [#1513](https://github.com/OpenMaker-Dev/openmaker/pull/1513)). The
   calculations read their table's library lent to them for the whole of
   the recomputation (`Transaction::lend`), as it stands before any of the
   recomputation's stores: a calculation reads a member by its key,
   whatever text named it (a container cell, a global, a text value in a
   reference's form, text a formula built), and the results are stored
   after every record was recomputed, record by record in record order,
   each from a savepoint, so that what a later record's calculation reads
   does not depend on an earlier record's results. The environment is
   drawn as the store's work drew it: one record environment for a
   conversion, one for a recomputation (none for a table without its
   records node) or one per record for `Get ( UUID )`, and the unique ids
   of new members in record order; the log lines that say what changed are
   written once the change is stored, in the same order. When the work
   changed the file, it counts the file as changed and forgets every mark
   and kept count of the file (`Transaction::count_as_changed`,
   `Transaction::forget_marks`). Compared with the store's helpers: the
   seeded field-work oracle (`engine::tests::field_work_oracle`, one seed
   in fifty a table of 500 to 1,100 records) over 20,000 seeds on `main`
   and on the change; op73 over 1,025 records, unusual records either side
   of the first page's end, against the digest `main` left
   (`field_work_oracle::field_work_over_pages`); and every op73 and
   deferred work of the suites of `om-server`, `om-author` and `om-gui`
   run again with the store's helpers on a copy and compared at the end of
   the operation (docs/performance/field-work-on-the-transaction.md).

   A read that fails (the store engine's; the file engine's never fail)
   ends the work and takes back everything it changed, wherever the read
   came: the work runs whole from a savepoint (`Transaction::savepoint`),
   which puts back the tree and what the change keeps beside it, the
   bases, the derived state with its marks and kept counts, whether the
   file counts as changed, the log lines waiting for the change to be
   stored and the libraries released. Nothing is saved. op73 answers the
   client with its refusal (the reply's error text says a read failed, and
   that nothing changed and the work stays pending), logged as a warning;
   the deferred work at opening is kept and the file held read-only, as
   work that cannot be done is, logged. Run again, the work does what it
   would have done. Whether the read came before the work's first write
   does not matter: a change beside the tree before any tree write (the
   table's basis, set before its records are read; the log line of the
   deferred work at opening, noted before its first table's work) is
   taken back as a tree write is. The schema generation, by which readers
   know to read the schema again, only advances: a change taken back
   advances it, as a failed save's does, and a reader then reads the same
   schema again. A read of the library lent to the calculations that fails
   (the store engine's) counts as such a read. That is OpenMaker's own
   rule (`engine::tests::a_read_that_fails_ends_field_work_and_changes_nothing`
   fails each read of one op73 and of its work pending at opening in turn;
   `engine::tests::field_work_faults` fails each read of every op73 and
   every opening of the field-work oracle's seeds 0 to 299, each file
   compared after the failure with itself before and, run again, with a
   twin that saw no failure).

   Every other operation that runs over a transaction follows one rule,
   OpenMaker's own, on both engines: a transaction that met a read of the
   file that failed is never stored, and nothing of it is kept in memory
   (`engine::file::unread_rule`), whether the operation saves at once or
   leaves its change for a later save, as a server script's op71 leaves its
   reservation for its commit: otherwise a counter or a lock put after the
   failed read would be saved by that later save. The transaction notes the
   first such read (`Transaction::failed_read`): one of its reads, its
   loan's, a write's own (`WriteError::Unread`, so that a write's error
   tells a read that failed from a refusal of what the file cannot hold,
   and op73's container stores end the work there,
   [#1833](https://github.com/OpenMaker-Dev/openmaker/issues/1833)), and
   those the store engine's backing makes for itself. Everything the
   operation changed is taken back, and its reply is its storage error
   800, "a read of the file failed", and no more (`Outcome::unread`),
   whatever its run answered: an account edit answers that it was not
   written; an authoring edit (op240) answers 800, "The file could not be
   saved (a read of the file failed)", and what the file keeps (nothing
   changed), where its run may have answered the read's own error, whose
   text names what it read
   ([#1864](https://github.com/OpenMaker-Dev/openmaker/issues/1864));
   the others as a save that failed (op71, a server script's too, and op72
   with status 800 and no id or value, op13 and op86's schema instructions with the storage
   error, a find's indexes not stored, op88 with status 800, op87 with its
   failure count, op240's Save as failed, a found set as not kept). The
   rule goes by the operation's kind, so it also answers a request that
   only reads: op72 with flags 0, op87 with a delta of 0 and op240's Save
   answer 800 on a failed read, where op72 answered from what the failed
   read left (status 0 and a value) before the rule. OpenMaker's choice:
   FileMaker's answer to a failed read is unmeasured. Some of
   these operations read through `.ok()`, which turns a failed read into
   something else: op86's member-key counter
   (`schema::write_member_keys`), which would put a counter lower than the
   stored one; Set Next Serial Value's serial and field definition
   (`writes::set_next_serial`), which would set the serial counting from
   1; and the account edits' reads of the accounts, their index and a
   privilege set (`hosting`), which answered an account missing or not
   allowed. Under the rule none of these is stored. The file engine's
   reads never fail, so on it the rule is met only in a test:
   `engine::tests::every_operation_that_meets_a_failed_read_stores_nothing`
   fails each read of every kind of operation in turn on both engines'
   backings, and
   `every_operation_that_meets_a_failed_page_read_on_the_store_engine_stores_nothing`
   each read of a page beneath the store engine's backing, once and for
   good.

   What the store engine will need of this: no step holds a table's
   records or its library whole, but three things are held in memory
   whole, as they were before: an index built for the work (about 730 MB
   at 1,000,000 records of distinct keys), the container results of every
   record until the walk ends (within the 256 MB budget of
   `recalc::CONTAINER_BUDGET`; bounding them otherwise would change which
   references a release sees), and the count of each member named, for the
   releases ([#1525](https://github.com/OpenMaker-Dev/openmaker/issues/1525)).
   An op73 that recomputes a calculation on every record of a table writes
   every record, so its entry is as large as the table; FileMaker Server's
   own walk commits every 512 records. The store engine will need entries
   that large or the walk split into groups.

For finds, what `om-query` still asks whole (see "Views") moves with the
store engine: a measure of a subtree for UploadMultiple's work without
holding it ([#810](https://github.com/OpenMaker-Dev/openmaker/issues/810)).
A field's index is read through listings, and NodeExists and GetKey read
a head (`Source::head`; "Views", op86).

**The file engine behind it.** `FileEngine::submit` takes what each request
took before the interface: the store's write lock for op70, op71, op72,
op13, op73, op86's schema instructions and stored indexes, op87, op88,
op240, a server script's commit and its Set Next Serial Value, the
account edits and finishing deferred work, its read lock for op60, and
for op61, op62, op65, a server script's lock and its release and the
release of a session's locks only the lock table. A saved found set
takes the store's write lock only when no one holds it
(`FileEngine::try_submit`), so that a window closing never waits on a
request; otherwise it is not kept, as before. It takes the store first
and the lock table when the operation first uses it (op13, op73, op86's
operations, op87, op88, op240's Save, Set Next Serial Value, the account
edits, deferred work and a found set never do; a server script's commit
takes it at its start, as it always held both), and completes a draft
right after taking the store. op70, a client's op71 and a server script's
commit, which take the lock table, hold it with the store while they save
and let go of it first. The caller then delivers the notices, taking the
file's registrations and then the mailboxes (the order is in the module
doc of `engine`). An authoring edit holds its locks as op240 always did:
it takes the lock table only while it takes them (and again while it
releases them when it is refused after that), saves under the store alone
while the locks keep other clients out of what it changes, and its locks
are released after the store is let go and before the reply goes out.
op13, op73, op86, op87 and op88 raise no notices: the other clients
learn of a schema change when the client releases its lock
(schema-path.md 9). An authoring edit raises the notices the releases of
its locks would raise. A server script's account step takes its lock on
the account catalog (`TakeScriptLock`) before it submits the edit and
releases it (`ReleaseScriptLock`) after `submit` returns, as it always
did; the release carries the notices of a catalog change when the edit
changed it, built before the lock was taken, and the edit raises none.
The desktop's own Change Password is not stamped and tells no one. When
the store's write guard is let go, the file's accounts are decoded again
from the store, so a changed password counts from the next login on.

Operations that change the tree therefore run one at a time. op61, op62
and op65, a server script's locks and their releases, and the release of
a session's locks run under the lock table alone: they wait for an op70,
an op71 or a server script's commit that holds the lock table while it
saves, and can run beside an op72 or any other operation that holds only
the store. Beside an authoring edit's
save they see the edit's locks, so a lock request on what the edit
changes is refused with the conflict, as it was before. op60 also reads
the store, so it waits for every operation that holds the store for
writing. A request that
takes a lock first counts the locks its connection holds in every file it
has open, so it can also wait for such a save of another of those files.

**Overlapping requests.** Each operation takes what its request took and
saves as it saved, so a request that overlaps another sees what it could
see before, except in the cases below, one paragraph per part of the
work.

op71 now holds the lock table while it saves, as op70 always did, because
the locks it took must be released again if the save fails. That changes
what two overlapping requests can get. Before, op71 saved first and locked
its ids afterwards, so an exclusive lock on the table's records requested
during the save (op61) was granted, and op71 was then refused with its ids
used up. Now the lock request waits for the save and is refused, and op71
gets its ids. Both are orders the two requests could have run in;
FileMaker Server's behaviour here is unmeasured.

`submit` saves at the points each request saved before, so that with
saves succeeding the file is written as often as before, and reads every
save's outcome ("Failed saves", below):

- op70: its commit. A save that fails takes the commit back and its
  records stay locked; the staged records the commit did not reach go
  back to the session's temporary area, as when it is refused (those it
  reached are gone, and the client uploads them again; the op70 sent again
  without them, in its transaction, is refused, its uploads kept as lost);
- a client's op71: the new last issued id, before the ids are answered
  (#927); on a read-only file the save fails. A failed save takes back
  the reservation and the locks it took. A server script's op71 saves
  nothing: its commit, or the Save at its end, saves it;
- op72, op13, op86's schema instructions and the indexes a find built (a
  client's or a server script's), op87 and op88: the file, when it holds
  changes the disk lacks and is not hosted read-only (op88 also when the
  upload was not valid binary data, as after every op88 that was read).
  A failed save takes the operation back;
- op73: the same, only when its work changed the file;
- an authoring edit that changed the file: its commit. A failed save
  takes the edit back, the reply is the storage error (status 800, 809 or
  810) saying what the file keeps, and its locks are released all the
  same;
- op240's Save: the file, when it may be written, the reply then saying
  whether the disk holds every change the file holds (status 800, 809 or
  810 when it does not), or that it is hosted read-only. A server
  script's end submits it, and a failed save there is the script's
  error;
- a server script's commit and its Set Next Serial Value: their commit, as
  op70. A failed save takes the change back, a commit's records stay
  locked, and the step fails with the save's FileMaker error
  (`hosting::save_error`);
- an account edit that changed the file: its commit. A failed save takes
  the edit back and the reply is the edit's "not written" error with the
  save's message (3 for a script step);
- a saved found set: its commit, as the desktop saved it. A failed save
  takes it back and is logged as a warning, with no alert;
- finishing deferred work: the work and its save are one operation, which
  saves when the work changed the file (`Hosted::recover`). A server runs
  it as it loads the file, before the file is served; a local file when
  an account it admits first logs in, so that a local file closed before
  that is left as it was. A failed save takes the work back: the file is
  served as its disk holds it, the work list there and the stored values
  as stored, read-only, as when the work cannot be done
  (`engine::field_work::recover`), and the failure is logged and alerted. Hosting the
  file again tries again. Where the work stands is one state, under a
  mutex of its own: due, begun, or ended with an outcome (saved, nothing
  to do, taken back, or unknown). Checking it and doing the work are one
  step under that mutex, so a login that comes while another login's work
  runs waits for it to end before it is answered: no login to a local
  file is answered, and no record served to it, before the work ended.
  The work is marked ended only once the operation has an outcome. A run
  a panic left (the engine took back what it did, so the file is as its
  disk holds it, the work pending) leaves the state begun; the next login
  finds it so and gets the file read-only, as when the work cannot be
  done, logged and alerted, never as if it were recovered. On the
  desktop a failed save of the work makes the file read-only with a
  reason of its own (`local::ReadOnly::DeferredWork`), and a save whose
  outcome is unknown (this one or any later one) with another
  (`ReadOnly::NoMoreChanges`): what the desktop is told when the login
  that opened the file ends, and at every later check of the provider, is
  the file's state then (`LocalHost::read_only`). The window shows the
  reason given when it opened and does not change after a later save
  freezes the file; the provider refuses the writes all the same. A
  compacted copy
  saved before any login (Save a Copy As, which needs no login) is the
  file as its disk holds it, its work list included, so the copy finishes
  the work when an account first logs in to it. (Before, the work was
  finished in memory and saved by a separate Save, whose failure left it
  served and unsaved, and a local file finished it when it opened.);
- the lock requests, a server script's locks and their releases, and the
  release of a session's locks save nothing.

A server script's commit, lock, release and end, and a session's end,
take what they took, in the same order, and save as they did, so a
request that overlaps one of them sees what it could see before. One
thing is timed differently. The log lines that say a change was made are
written once it is stored (`Transaction::once_stored`), after the engine
lets go of the lock table and before it lets go of the store. op70, op71
and a server script's commit wrote theirs before they let go of the lock
table, op70 and the script's commit one per record right after releasing
that record's lock. So a request that takes only the lock table (op61,
op62, op65, a server script's lock or release, the release of a session's
locks) can now run while those lines are written, where it waited for
them. It finds the change stored and the records released either way; a
request that takes the store still waits for the lines. The commit's
container data takes its new members' unique ids from the engine's
environment, which on the running server is the system's random source
it took them from before. The release of a server script's locks at its
end, which was op65's for all of its connection's locks, is now the
release of a session's locks, which does the same.

op86's schema instructions and stored indexes, and a server script's
stored indexes, were made under one hold of the store and saved under a
second one; `submit` does both under one, so a request that overlaps sees
the file before them or after the save, as it could before. The
thumbnails of a library DeleteTable took are forgotten under that hold,
before the save, where they were forgotten between the two.

op87 and op88 took the store once for their change or refusal and again
for the save, op240's Save saved under one hold and asked whether the file
still held unsaved changes under a second, and every authoring edit but
ReplaceScriptSteps and CreateField asked whether the file is hosted
read-only under a hold of its own before it took the store for writing
(Field Control also read the object's field and value list under
another). `submit` does each under one hold, so a request that overlaps
sees the file before the operation or after its save, as it could before,
with these differences in a narrow overlap:

- A change another request left unsaved between the Save's save and its
  question (a server script's reserved record ids, which wait for its
  commit, or a change whose own save failed) made the Save answer 800
  though its save had succeeded; now it answers for its own save.
- The other way round, a Save whose save failed was answered Saved when
  another request's save succeeded between its save and its question; now
  it answers 800 for its own failed save, and a later save may still
  write the change.
- An edit that asked first, of a file that op73 left hosted read-only
  between the edit's question and its hold, was made in memory and
  refused at its save, with status 800 ("could not be saved: the file is
  open read-only") and a save-failure alert; now it is refused with
  status 810 ("open read-only") and no alert, as when the file was
  read-only before the request. ReplaceScriptSteps and CreateField never
  asked first: they try the save and are refused with 800 and the alert,
  as before.

The checks of the request alone that ReplaceScriptSteps, CreateField,
CreateLayout, PlaceField, PlaceText, PlaceButton, PlaceButtonStep and
ChangeParts made before taking the store (decoding a script definition, a
name, a label, a button's step or parameter, a kind of part) are now made
under the store's write lock, which is held that much longer; their
replies are the same. op240 is OpenMaker's own; what FileMaker Server does
with overlapping op87 and op88 is unmeasured. An op88 upload's encoded
bytes are freed once they are read, before the operation is submitted,
where they were freed after the data was stored. What the upload is
charged (`--upload-memory-mib`), the encoded bytes and the tree read from
them, was given back once the data was stored, before the save; it is now
given back once the save is done, so another upload during that save
finds that much less of the budget left.

An account edit read the clock before it took the store, once for its
stamps and once for its status time, and refused a new password of more
than 100 characters before it took the store. It now reads the clock
once, under the store's write lock, and refuses an overlong password
there too. The replies and what the file holds are the same; a stamp or
status time can be later by as long as the edit waited for the store. A
server script's account step now builds the edit, with the passwords it
was given, before it takes its lock on the account catalog, as it builds
the notices its release carries, so the lock is held for the edit alone.
The deferred work finished at opening and a saved found set are as
before: the first runs before anyone can reach the file, the second only
when no one holds the store.

**Failed saves.** Each save has one of the three outcomes of contract
rule 4 (section 2), and `submit` reads it for every operation
(`FileEngine::submit`, `Hosted::save_change`, `Store::save`):

- *stored*: the outcome is the operation's own;
- *not stored*: the save stopped before it renamed its new copy over the
  file (`store::SaveError::NotWritten`), so the file on disk is as it was
  and the copy the save made is gone. Everything the operation changed is
  taken back, and the reply is its storage error, with no notices
  (`Outcome::not_stored`). The store engine refuses before logging exactly
  what this save fails on content, with the same error, and so the same
  reply ("The refusal before logging", above), and a change that met a
  read that failed is not stored on either engine ("A read that fails");
- *unknown*: the rename succeeded and flushing the folder after it failed
  (`store::SaveError::Unknown`). The renamed file holds the change, which
  may or may not survive a crash. The reply is the storage error, with no
  notices; the tree keeps the change, as the renamed file holds it, and so
  does everything that follows from it (a commit's records are released);
  and the file takes no more changes (below).

On Windows the server reopens the directory by path with
`FILE_FLAG_BACKUP_SEMANTICS` and requests the same `FILE_ADD_FILE`
right as the check at open. In a local Windows trial, a directory that
allowed new files but denied new subdirectories could be flushed with
this right. Asking for generic write access failed with error 5.
If opening the directory or calling `sync_all` fails, the outcome is
unknown even when flushing the file itself succeeded. Durability across
a crash has not been measured on Windows.

After the rename nothing takes the change back. The save records that it
replaced the file, and that its outcome is unknown until the folder's
flush confirms it, at the rename, before anything that can fail or unwind,
a log line included (`Store::save`): the save is counted, the store counts
nothing as unsaved, and the file takes no more changes until the flush
succeeds. A guard that handles an unwind takes a change back only when no
save replaced the file since the change began (`Store::roll_back_unwound`,
which compares the saves the journal began with): a save left by a panic
after its rename leaves memory as the file holds it, and the file taking
no more changes.

An operation that changed nothing of the tree (op72 reading a serial,
op87 with a delta of 0, an account edit that leaves the account as it
was) still saves where its request saved before, which writes the changes
others left waiting: a server script's reserved record ids, the deferred
work of a local file before its first login. When that save fails it is
answered as it would have been, the waiting changes wait on, and the event
log says so; op240's Save answers that the disk lacks them.

*Taking a change back.* Every operation that changes the tree writes into
one journal (`store::Journal`, which `engine::Transaction` holds), which
keeps what each change replaced; `Store::roll_back` puts it back, newest
first, byte for byte and kind for kind, the root's list flag included: a
record as it was kept too, never through the checks of a client's write
(a commit's record write, which makes a record a list and refuses one
held as a value, would leave it deleted), the index entries, record
lists and counts it moved being nodes the journal kept before it. Each entry keeps,
with the node a change writes, the first of its parents the change
creates (as absent), so that taking it back removes what it created: the
first record of a table takes its record list `[T, 05]` back with it.
Whenever a change puts a child under a node that exists, the journal keeps
that node's own kind and value: a key that is not a list yet (one holding
an empty value, or nothing) becomes one as the child goes beneath it, so
the first such key on the way is kept whole (`Journal::save_parents`), and
taking the change back puts it back as that key. Every writer keeps its
changes this way, op72's and Set Next Serial Value's serial node under its
field definition too (`Store::kept_before`). A key that becomes a list
drops an empty value of its own (`OwnedNode::ensure`), as the writer
writes such a list: memory holds what the file will. A key that already is
a list and carries an explicit empty value (a push slot with a zero-length
value, which the page format can hold and the reader gives as an empty
value, from a file or an op13 upload) is kept so in memory, while a save
writes a bare list: that one form differs between memory and the file
([#754](https://github.com/OpenMaker-Dev/openmaker/issues/754); no
FileMaker Pro 26 template holds it). The
journal keeps what the change itself decided, never a second account of
it: op88's choice between the member that already holds the data and a
new one is made once (`library::store_plan`), and so is op87's between
counting and deleting (`library::adjust_keys`). What it keeps:

| Operation | What the journal keeps |
|---|---|
| op70, a server script's commit | each record as it was, the record lists and index entries and counts it changed, a script's library entries (as before) |
| op71 | the last issued id `[T, 00]` |
| op72, Set Next Serial Value | the field's serial node, and its definition whole when it is not a list yet |
| op13, op86's UploadMultiple and DeleteTable | the subtree each write replaced or deleted, moved, not copied, and the first parent a write created |
| op86's GenerateMemberKey | the catalog index keys it advanced |
| a find's indexes | the index nodes it put, absent as a rule |
| op88 | the library header and the new member's absence, or the counts of the member that already held the data; a new library's absence |
| op87 | the member's counts, or, when it is deleted, the member and the header |
| op73, the deferred work finished at opening | each record before its first change, the work list, the global values it drops, the indexes it rebuilds or drops (moved), the library entries it releases or stores, and the bases of stored calculations before its first write of them |
| an authoring edit, an account edit, a found set | the catalog members and nodes it replaced, and the parents it created (as before, the parents added); Create Field also the bases before it counted the new field's |

What follows from the tree is taken back with it: the decoded schema the
store reads is put back as it was before the operation's first change to
a catalog (`Journal::schema_from`), not read again from the tree put back
(a catalog that does not decode is served with the schema last read, and
reading it again would keep the one the operation decoded), with the
accounts and the verified-index marks in it; the bases of stored
calculations are put back too, and the store's generation advances, so
the accounts follow it. The locks
the operation took are released and the releases that waited for it
dropped (`Locks::take_back`); an authoring edit's locks are released all
the same. The member keys and indexes a draft took from what reads left
waiting wait again, for the next write. Thumbnails of the libraries a
deleted table took or a script's commit emptied are forgotten and the
log lines that say a change was made are written only for a change the
file holds (stored or unknown). A run left
by a panic is taken back the same way, its locks released and what it
took of what waits put back, and so is one left by a panic as its accounts
are decoded after it (`engine::file::unwound`); the store then counts as
changed since its last save (below).

One seeded test checks this invariant alone
(`engine::tests::every_change_not_stored_leaves_every_node_and_flag_as_it_was`):
it generates trees whose records, field definitions, library and account
entries, their lists and catalogs' indexes take every shape a file admits
(missing, an empty value, a value, a value in pieces, an empty list), runs
every kind of operation on each, first with a panic injected at each
change it keeps in a journal, then with its save failing before its
rename, and compares the whole tree and every flag (the schema, the
accounts, what waits, the locks, the record of unsaved changes, the
read-only and no-more-changes states, the saves, the file on disk) with
what they were before; and while the store counts nothing as changed,
memory with the file on disk. Nine trees run by default, 2,000 seeded ones
in an ignored run. Its trees are written by OpenMaker's writer, so none
holds a list with an explicit empty value (#754).

*The record of unsaved changes.* The store keeps whether memory may hold
what the file on disk lacks (`Store::has_unsaved_changes`). Clear, it
means that memory is known to equal the file on disk, and an export then
copies that file rather than walk the tree ("Exports", above); but for a
list that carries an explicit empty value, which memory keeps and a save
writes as a bare list ([#754](https://github.com/OpenMaker-Dev/openmaker/issues/754)). Every
change of the tree sets it, and a save that renamed its new copy over the
file clears it, its folder flush confirmed or not. A roll-back of a change
whose save was not written puts back what it was before the change: the
change is taken back exactly, each node and record as it was kept, and
every change of the operation is in its journal (the journal of each
record's container stores that op73 begins at a savepoint is taken back
with it when the work is left by a panic, and absorbed into it
otherwise, `Transaction::savepoint`). A run left
by an unwind is taken back the same way but leaves the record set,
whatever it was (`Store::roll_back_unwound`, in every unwind handler: the
engine's, `Transaction::guarded`, `Transaction::savepoint`,
`Store::guarded`): a panic can leave
what no journal holds, so memory is no longer known to equal the disk;
the next save writes the tree, and an export walks it. A member-key draft
whose keys a write already passed changes nothing and sets nothing.

What a journal costs, on the file of a million records measured in
[#673](https://github.com/OpenMaker-Dev/openmaker/issues/673) (522 MB on
disk, 1.6 GB of tree in memory, 3.8 s to rebuild and 0.9 s to write a
save): a record commit keeps the records it writes, as before; op71, op72,
op87 and op13 a node or two of their own size; op86's DeleteTable of that
table keeps the table, moved, so its 1.6 GB are freed after the save
rather than at once; a find's index nothing; op88 a copy of the library's
header (a key and an MD5 per member). The largest is op73: each record
whose values it rewrites is copied before its change, so recomputing a
stored calculation on every record, or dropping or converting a field's
values in every record, holds a second copy of the records changed, about
1.5 GB on that file, until the save returns, beside the tree and the
save's 0.5 GB image; building or dropping an index copies nothing. Taking
the change back costs a put per kept node.

The other way to take a change back, discarding the tree and loading the
file again from disk, costs nothing while an operation runs but a full
load on each failure (2.2 s on that file, all readers waiting, and the
memory of the load), and is exact only when the file on disk holds the
tree as it was before the operation. It does not while changes wait
unsaved (a server script's reserved record ids until its commit, the
field indexes taken out after a save failed on content the file cannot
hold), and it reads the disk that
just failed a write. A journal needs neither, op70 and the edits kept one
already, and a commit refused part way (a write the file cannot hold) is
taken back without a load: one mechanism for every operation.

*The reply.* What FileMaker Server answers when it cannot write a hosted
file is unmeasured (it would need a server whose disk fails), so each
reply is OpenMaker's choice, made from what the request's reply can
carry. The FileMaker error is the save's (`hosting::save_error`): 809
"Disk/volume is full" for a full disk, a quota or a size limit, 810
"Disk/volume is locked" for a read-only file system, else 800 "Unable to
create file on disk".

| Request | Not stored, or unknown | What the reply can carry |
|---|---|---|
| op70 | a system exception (MARSHAL), as before; not stored, the records stay locked and the staged records the commit did not reach go back to the temporary area | no status (write-path.md 3.4) |
| op71 | status 800, 809 or 810, the key `[00]` | a status (write-path.md 3.1) |
| op72 | status 800, 809 or 810, an empty value | a status (write-path.md 3.2) |
| op13 | a system exception (MARSHAL), as op70; the log says it was not stored, or, unknown, that it may or may not be stored (`connection::upload_not_stored`) | no status (schema-path.md 3.3) |
| op73 | a system exception (MARSHAL), as its refusals | an empty reply (write-path.md 3.6) |
| op86 with schema instructions (UploadMultiple, GenerateMemberKey, DeleteTable) | the error slot `[00] = 02 <800, 809 or 810>` alone | the error slot (query-program.md 11.2) |
| op86 without them, a server script's find | the program's answer: what it found waiting and could not store (indexes finds built, member keys other programs reserved) waits again for the next write, logged | (a program that changes nothing stores nothing of its own) |
| op86 with GenerateMemberKey, once its own write was submitted | the file taking no more changes: the error slot with 800; a key it issued not in its catalog's index: the error slot with its own write's code (800 when it had none to fail); else the program's answer (below, "Keys a request issued") | the error slot |
| op87 | `ffffffff` | the failure count (containers.md 5.3) |
| op88 | status 800, 809 or 810, the save's message as the error text, no member | a status and a text (containers.md 3.2) |
| op240, an edit | status 800, 809 or 810 with what the file keeps; unknown: status 65535 (`OUTCOME_UNKNOWN`), which `om-author` reports as `outcome_unknown` | OpenMaker's own extension (docs/authoring.md) |
| op240, Save | status 800, 809 or 810; unknown: status 65535 | as above |
| a server script's commit, Set Next Serial Value, and the serial numbers New Record and Duplicate Record take | the step's error 800, 809 or 810 | Get ( LastError ) |
| a server script's end | its result's error 800, 809 or 810 (op30's reply, a schedule's last error), whatever its last step's was | op30's error |
| an account edit | "not written" with the save's message; unknown: an outcome-unknown error, which a script's log and the desktop's message say may or may not be in the file (3 for a script step either way) | as its refusals |
| the desktop's found set | not kept, a warning in the log | — |

*Keys a request issued.* GenerateMemberKey issues a key while the
program reads the tree (`derived::issue_member_key`), and the key waits
until a write takes it (`engine::Waiting`): the program's own draft, or
another request's write that held the store first and stores it with its
own. The request keeps the ids it issued, with their catalogs, and once it
has submitted its own draft it answers from one look at the file, under
one reading of it (`derived::issued_keys`, `IssuedKeysAre::error`):

- the file takes no more changes (a save's outcome was unknown, the one
  that wrote the keys or any other): the error slot with 800, whether or
  not its keys are on disk;
- else a key it issued is above its catalog index's last id
  (`[C, 01, 00]`): no save stored it (one failed and the key waits again,
  or the file became read-only and no write takes it), or a write dropped
  it (its catalog no longer able to take it) or put the counter back below
  it: the error slot a key not stored answers, with its own draft's
  error, or 800 when it had none that failed;
- else the index covers its keys: a program whose only write is its keys
  answers its own answer, also when its own draft failed and another
  request's write stored the keys before the look; a program with catalog
  writes of its own that failed keeps that failure.

This is enough for what it has to show, that no outcome that must not be
answered as success passes unseen. An unknown outcome freezes the file
for good (until it is hosted again), so the look at the end sees it,
whoever's save it was and whenever it came before. Any save that stored
nothing leaves the index below the key (a save that fails puts back what
it took), so the look sees a key not stored, whoever's write it was. It
reads only the index and the file's state, so no state per request is
kept in the store, and a request that ends by a panic leaves nothing
behind. What it establishes is that the catalog's counter covers the key,
not that no one else was given the id: op240's Create Layout allocates
layout ids from the index and the members without seeing the keys that
wait, so it can give out an id a request reserved, and the look then
answers stored
([#738](https://github.com/OpenMaker-Dev/openmaker/issues/738)); a write
whose own catalog changes put the counter back below a stored key lets
the same id be issued again
([#736](https://github.com/OpenMaker-Dev/openmaker/issues/736)). Both
allocations are older than this.

*No more changes.* After an unknown outcome the store refuses every later
save (`Store::writes_refused`), and `submit` refuses every operation that
would change the file before running it, so nothing is drawn from its
environment, with its storage error (code 800) saying that the file takes
no more changes until it is hosted again; op240's Save answers status
65535, as whether the disk holds what the file holds is what is unknown.
Whether an operation would change the file is decided from its value: an
op72 that neither replaces nor advances the serial (flags 0), an op87
with a delta of 0 and a find's draft with no index to store read, and
are answered (`engine::file`, `changes_file`). An op86 program with
schema instructions is refused before it runs, with its error slot, so
that it reserves no key that could never be stored; one without them
runs. What a draft took waits again. Reads, op60 and the operations that
change only the lock table go on. One alert is raised (`Event::save_failed`: the
file may or may not keep the change and takes no more until it is hosted
again), and the administrator's list of files gives the reason in the
file's `error` with its status unchanged (`FileInfo::error`;
admin-console.md). Closing the file and opening it again, or a restart,
loads it from the renamed file, which clears the state. The no-more-changes
state is held in the store (checked under its write lock) and once more in
the file (`Hosted::writes_refused`, copied from the store's as each write
lets go of the store, an unwound one too, and read without a lock), so that
the list of files does not wait for a busy store.

*A leftover copy.* A save that stops part way (the process or the machine
stopped) leaves `<file>.omsave`. A save creates its new copy only where
nothing is (an exclusive create through the file's folder), so while
anything is at that name every save of the file fails before its rename:
the change is not stored, it is taken back, the reply is the storage
error (800) and the log line and the alert say which entry is in the way
of the save's new copy. Nothing in OpenMaker removes the entry, or
anything else at that name: a file it did not create in the same call is
never unlinked.

- OpenMaker Server's file engine hosts a file opened with anything at its
  save's copy name as it hosts any file, and raises an alert that names
  the entry's path (`Event::save_copy_in_the_way`; `hosting::load_file`,
  `store::copy_beside`, which looks in the file's folder without
  following a link, and counts an entry it cannot look at). Every change
  then fails at its save as above, loudly, and that ends by itself when
  the administrator removes the entry: the next save works, with no need
  to close and open the file. Deferred field work found as the file is
  opened ends as the recovery rule says: its save fails, the work is
  taken back and the file is served read-only, as its disk holds it
  (above, "finishing deferred work"). The store engine never saves to the
  file it hosts (`EngineRef::saves_to_source`, section 11): it has neither
  the alert nor these save failures.
- The desktop opens such a file read-only (`ReadOnly::CopyInTheWay`), as
  at #715's head, says why in the window and logs the entry's path. It
  looks with `symlink_metadata` on the path, so an entry it cannot look
  at counts as nothing there (its save would then fail as above).

What a save checks of its own copy is the base's, unchanged here: after
writing and before renaming, and again before removing the copy after a
failure, it checks that the copy is still the entry it created (the same
device and inode; where there is no file identity, as on Windows, only
that a regular file is there), and then renames or removes it in a
second call, so a replacement between the two is not seen.

OpenMaker Server holds no lock on the files it hosts, as before: another
OpenMaker that opens the same file is not kept out
([#724](https://github.com/OpenMaker-Dev/openmaker/issues/724)).

## 6. The store engine

Crate `om-store`. It knows paths, values, files, entries and pages. It
knows nothing of records, catalogs or the protocol.

### 6.1 On disk

One store folder per server, used by one process at a time. It holds no
symbolic links, and its names are lowercase ASCII, so that no two can be
one file on a file system that ignores case (`om_store::sys`):

```text
<store>/lock       locked by the running server (flock on Unix), never removed
<store>/log/       the change log, in segments
<store>/pages      the page file: superblock slots, then pages
<store>/blobs/     container data by content hash (section 8)
<store>/state      this server's id, its start count, its term and vote,
                   the run of log segments in use, the marker and the cut
                   count (section 6.3), whether it is in repair
                   (section 7.5), and the mark of a copy passed over
<store>/incidents  what the store was approved to give up, each recorded
                   before it acted (so a record can describe an act
                   that never ran), until an administrator acknowledges
                   it (section 6.12)
```

The start count is raised by one and flushed each time the server starts,
before it writes or sends anything else but a flush of the store folder
and the copy of `state` it read, written back unchanged (below); an open
cut short can skip a
value, and no value is issued twice. `state` holds two copies in fixed
slots, each with a number and a hash, and the valid copy with the highest
number counts. A marker advance writes the next number in place over the
slot that does not hold the current copy and flushes: one write and one
flush per commit batch. Every other change - the start count, the term
and vote, the segment run, the cut count, the repair record, a marker
that goes back - is written to both slots, one after the other, each
flushed, before it counts. Losing either slot therefore costs at most one marker advance:
step 3 of section 6.7 re-establishes its index and hash from the log when
the log's tail is whole, and its committed position equals the durable
one on a single server and is learned again from the leader in a cluster
(step 4, section 7.1). Losing a slot and the log's tail together can lose
that batch, which the open below records as possibly lost, and one slot changed on the device while a write to the
other is cut short can leave no valid copy. An open first writes the
copy it read back into its slot and flushes it, because an earlier
process's failed write or flush can leave the system's cache showing a
copy the device does not hold. When an open had to pass over a copy
(damaged, or not readable), it cannot tell whether that copy held a newer
marker. After the flush above, which leaves the copy it read as it was,
it writes into the slot it passed over a copy that says one was passed
over, with the raised start count, flushes it, and then writes the same
into the first slot. Every
later start honors that mark, however whole the two copies then are,
until the update of `state` that settles it, which is written to both
slots: the marker moved over a whole batch that followed the later of it
and the checkpoint's entry in the log, or, when the open finds none, the
server recorded in repair on a cluster (section 7.5) and the loss
reported on a single server (section 6.12). An open that cannot reach the
marker fails before any of this, and the mark stays. The open changes nothing in
the log before the mark is durable. While the mark is set, an open first
walks the log writing nothing, only to decide whether it must record a
possible loss first; what it then writes and publishes comes from its
own walk, as any open's does. A
crash therefore cannot hide that a copy was lost (server-storage-format.md
1.3). On a single server the loss is reported by recording it in the
incident journal (section 6.12) before the mark is settled. On a cluster
member it is recorded instead as the repair record of section 7.5, in
repair with a required end not yet known, written to both slots while
the mark is still set (section 7.1, "Repair, as built"). A server
without a valid copy does not know what it confirmed, and does not start
(section 7.5). The format and what the copies protect against are in
[server-storage-format.md](server-storage-format.md) section 1
(`om_store::state`).

### 6.2 State and positions

The **state** of a store at an entry is everything it answers from:

- for each file: its tree, its page 0, its name and id (the index of the
  entry that added it), whether it is read-only and the image kept for
  it (section 6.10), the list of its container files stored outside the
  `.fmp12` (section 8), and its design history (section 9);
- the lock table and the session table, with each server's highest start
  count (section 7.3);
- the number of references to each blob (section 8);
- the cluster's members and the tree format version (section 7.6);
- the groups that are open, with the effects of their parts (section 6.9);
- the index, term and hash of the last entry applied.

All of it is kept in trees in the page file, one per file and one for the
rest ([server-storage-format.md](server-storage-format.md) section 5.3).
A checkpoint names every root in one superblock (section 6.7), so a
checkpoint is the whole state at one entry, and nothing the state needs
lives only in memory or only in the log. Each server's map of its own free
pages (section 6.7) is not part of the state: servers place pages
differently.

Each server has four positions in its log, each at or before the one
above it:

| Position | Meaning |
|---|---|
| appended | the last entry written |
| durable | the last entry a flushed marker covers (section 6.3) |
| committed | the last entry that can never be replaced (section 7.1). On one server it equals durable |
| published | the last entry applied to the state that views read |

### 6.3 The log

Every change is first an **entry** in the log. An entry has an index (its
position, counted from 1), a term (section 7.1), a kind, the file it
belongs to (by id), a payload, and a SHA-256 hash over the previous
entry's hash and its own content. The chain of hashes shows a missing,
reordered or altered entry.

| Kind | Payload |
|---|---|
| change | one write operation's effects on one file: tree edits (put a leaf, a list or a list with a value in place of what was there; delete a subtree), lock table edits (set, remove, release a session's locks on the file), notices, the operation's session and sequence number, and its reply. It may be part of a group (section 6.9) |
| session | a session opened or closed, or a server started (section 7.3) |
| file | a file added, removed, renamed or cloned |
| members | the cluster's servers, or the tree format version (section 7.6) |
| mark | a named point: a restore point, a release, a comparison of servers (section 7.5) |
| empty | a new leader's first entry, and a restart's when groups were left open: it discards every open group (section 6.9) |
| group | a group discarded (section 6.9) |

An entry holds **effects**, not the request: the edits the operation made,
as computed by the server that ran it (section 7.2). Applying an entry is a
function of the state before it and the entry alone. Each entry is applied
once: lock counts and share counts are not safe to apply twice.

**Segments.** The log is a sequence of files of one fixed size
(`om_store::log`; the byte formats and the order of every write are in
[server-storage-format.md](server-storage-format.md) section 3). The size
is a setting, 64 MiB by default; a segment keeps the size it was made
with, so after the setting changes, segments of other sizes remain in the
log. A segment's space is allocated when it is created, ahead of need, so
that an append never waits for an allocation where that can be avoided
and never fails half way for lack of space: an append that needs a
segment the disk has no room for is refused before anything of it is
kept. A segment is used only after its header and its folder are flushed
and `state` lists it. The header holds the store's id, the segment's
first index and the term and hash of the entry before it. A listed
segment that is missing, or has no valid header, is damage (section
6.12), whatever the other segments hold. An entry never spans segments.
Its payload is bounded by another setting, 16 MiB by default, which must
fit in an empty segment, and in any case by the format, 64 MiB; a batch
that does not fit in what is left of a segment is written as two batches,
the second at the start of the next segment.

**Batches and the marker.** The entries appended between two flushes are
a batch: a header with its first index, its entry count, its length and a
hash, then the entries. Appends wait for no timer: one flush covers every
entry appended while the previous flush ran. After a batch's flush
succeeds, the server records the **marker** in `state` (section 6.1) and
flushes it: the index and hash of the batch's last entry, and its
committed position: the last entry of its own log known to be committed.
An entry is **durable** when the
marker covers it. Only then is it acknowledged to a client or to another
server, or counted in a vote. A commit waits for two flushes, one of the
log and one of `state`; a batch that reaches a new segment waits for two
writes to the log and for both slots of `state`, since the new segment is
listed with the marker. When a leader's log requires a follower to cut
entries the marker covers (section 7.1), the follower records the lower
marker and a raised **cut count** in both slots of `state`; from then the
cut is done. Every batch carries the cut count it was written under, and
no batch written before a cut is read after it, even when the cut entries
are sent again exactly and what followed them on disk chains again. A
follower cuts only with a committed position given since it last
started: after a restart the one its marker recorded can be one advance
behind (a lost copy of `state`, section 6.1), so until the leader gives
it again the log refuses every cut, and then any at or before it. What
the caller supplies is never a value of the follower's own choosing, and
never past its own log: on a cluster the lower of the current leader's
committed position and the last entry of the follower's log known to match
the leader's (Raft's rule for a follower's commit index); on a single
server the last entry of the flush. The log refuses a committed position
past its own entries. The bound is what lets a follower cut stale entries
it holds from an old term: had it recorded the leader's committed
position while they were in its log, it would refuse the cut that removes
them for good. On a single server nothing cuts.

**An unreadable end.** When the log cannot read a place after its marker,
it ends there for that start, cuts nothing and takes no appends
([server-storage-format.md](server-storage-format.md) section 3.6). On a
cluster the leader's consistency check has the follower cut from the entry
after the last one it read, under the rule above; a cut from further on
removes nothing. What followed that place may have been acknowledged, so
the member is in repair until it holds the leader's log again (section
7.5), and makes the cut once it has recorded its required end (section
7.1, "Repair, as built"). On a single server the store stops and reports (section
6.12), and the administrator opens it again later, restores, or accepts
the loss of whatever may follow that place. Accepting it discards only what
lies after the last entry the start verified, never an entry the marker
covers, so it needs no committed position. The confirmation rule keeps a
cut from reaching entries the server confirmed before a restart made it
forget; past the marker such entries exist only when a lost copy of
`state` took the marker back one advance (section 6.1). Giving them up is
then the loss the administrator accepts: a single server has no leader to
give a committed position, and the one it recorded is at or behind the
marker. A cluster member never gives up an unreadable end on its own:
its leader has it cut (section 7.1).

The marker says "everything through here was written and flushed", and it
is kept outside the log on purpose: a segment, or the end of one, can be
lost without taking the record of what it held. That is what lets a
damaged log be read correctly (section 6.12). A log that does not hold,
whole, every entry through the marker has lost something confirmed,
however cleanly it ends. Whatever follows the marker was never
acknowledged to anyone, unless the marker itself is one advance behind,
which a lost copy of `state` can make it (section 6.1): the batch after
it may then have been acknowledged, whether or not the log still holds
it.

Segments are written with synchronous writes (`O_DSYNC` on Linux;
elsewhere each write is followed by a flush of the file's data), and that
write is the log's flush: it returns once the device holds the batch, and
a failure is reported by the write itself, so that it cannot be hidden by
the system's cache. What follows the marker at a start is kept or cut by
whole batches (section 6.7).

Entries of different files share the log, so they share flushes, and a
cluster has one election and one replication stream. Each entry names its
file, so one file can be restored or replayed without the others.
FileMaker Pro commits a transaction across files as one op70 per file with
a reply to each, and FileMaker Server answers the op103 that lists the
files "not supported" (write-path.md 1.5 and 3.5). The capture does not
show whether FileMaker Server undoes the first commit when a later one is
refused. OpenMaker Server sees separate requests and stores them as
separate entries; the shared log would let an extension of OpenMaker's own
commit them together.

### 6.4 Trees and pages

Each tree is a B+tree of fixed-size pages (16 KiB) in the page file,
built by `om_store::tree` over the page store interface
`om_store::page::PageStore`; the byte format and the shape rules are in
[server-storage-format.md](server-storage-format.md) section 2. A
file's keys are paths in an encoding that sorts as the key tree does: each
segment's bytes with `00` written as `00 ff`, followed by `00 01`. A
subtree is then one contiguous key range, in depth-first order. An item's
value is a kind byte (list, value, or both) and the node's value. A path
has at most 64 segments, which bounds the ancestors one edit can create.
An item too large for a quarter of a page keeps its first 1,024 bytes in
the page and the rest in overflow pages, hashed like any page. An index
page holds, for each child, the shortest key that separates it from the
child before, and that key spills to overflow pages by the same rule.

Pages are **copy-on-write**: a change writes new pages for the leaf and
for every page above it, and the old pages stay as they were. An index
page also holds, for each child, its page number, its hash and the index
of the entry that last wrote it. A page's hash is SHA-256 over its items
and, for an index page, over its children's hashes, without their page
numbers. Each page also carries a checksum of all its bytes, page numbers
included (SHA-256 over the page's hash and the bytes the hash leaves out,
cut to 64 bits), so damage to a pointer is found in the page that holds
it. So:

- reading a page recomputes its hash from its bytes and checks it against
  the hash its parent holds, which finds damaged pages, pages written to
  the wrong place and pages never written. The `.fmp12` format has no such
  check (file-format.md 5);
- the store can tell from a few pages whether anything under a path changed
  since a given entry: from the index pages along the two ends of the
  path's key range, at most two a level, and no leaf. The answer is never
  "no" when something under the path changed, and can be "yes" when only
  another path in the same page did. The cache of section 6.6 and the
  check of section 6.9 rely only on the first: a false "yes" costs a cache
  miss or another pass;
- a tree's root hash depends on its content and its shape, and not on
  where a server put its pages.

**One shape per entry.** How pages split, merge and pack is fixed by the
**tree format version**, which is part of the state. Every server applies
entries with the same version, and the version changes only by a `members`
entry once every member supports the new one (section 7.6). Applying an
entry is deterministic: the shape is a function of the sequence of edits
alone, never of page numbers, timing or what is cached, so every server
has the same root hashes at the same entry. Every page an entry writes
carries the entry's index, and an entry that changes a tree writes its
root. A tree is never rebuilt in another shape except by an entry.

The trees keep their pages in the **page file** (`om_store::pagefile`;
[server-storage-format.md](server-storage-format.md) section 4). Pages
committed and not yet written by a checkpoint are held in memory apart
from the **page cache**, which cannot evict them. The cache holds pages
read from disk, up to a configured size, least recently used first out.
It is keyed by page number and hash, so a page number that is reused
never returns the page that was there before; a page never changes once
it is on disk, and a number freed for reuse is dropped from the cache.

The **superblock** names, for a checkpoint (section 6.7), the entry it
covers, the tree format version and the first page of the checkpoint's
**meta stream**, by number and hash. The meta stream holds the roots of
the state's trees by name, the restore points that are kept (each with
its own meta stream) and the server's own map of free pages, and every
page of it is checked by the hash that names it, so a copy of the
superblock has a fixed size however many files the server hosts. A copy
carries the checkpoint's number and its own hash, and is written twice.
There are four slots in two pairs: a new checkpoint's two copies go into
the pair the newest checkpoint does not hold, over the older
checkpoint's copies when there is one.

### 6.5 Writing

1. A connection's handler checks what it can against a view and builds a
   write operation.
2. The file's executor runs operations one at a time against the
   **working state**: the published state plus the effects of every entry
   appended and not yet published. Before it appends an operation's entry
   it reserves the page space that applying the entry will need, and
   applies the entry to the working state in its one unit of work; an
   operation that cannot reserve is refused with nothing appended. Then
   the entry is appended to the log.
3. The entry becomes durable (section 6.3). On a cluster it is also
   replicated until it is committed (section 7).
4. The entry is **published**: views taken from now on include it, its
   notices go out and its reply is sent. Entries appended before one
   flush are all published by it, or none.

If anything fails after an entry's unit of work committed (its append,
the flush, the marker), the working state is ahead of what is durable and
cannot be taken back: the store stops and is opened again, which rebuilds
the state from the durable log. `om_store::store` does these steps for
one server, driven by its caller
([server-storage-format.md](server-storage-format.md) section 6).

A view never shows an entry that is not committed, so no client acts on
data a crash or a change of leader can take away. Operations of different
files run in parallel. An operation that must be all-or-nothing is one
entry, or one group (section 6.9).

New pages stay in memory until a checkpoint writes them, so a commit costs
its share of two flushes and the pages on its path.

**The draft** (`om_store::draft`; server-storage-format.md 6.7). What an
operation reads while it runs is a draft of its file's tree: a working
copy over a view of the published version, which the operation's writes
change by `tree::apply` itself into pages of the draft's own, in memory,
and which changes nothing the store holds. So what the operation reads
is what its entry will make. A mark of the draft keeps its version while
it is held, which a savepoint puts back; a frozen draft is a version a
loan holds while the operation writes elsewhere. A draft holds exactly
the pages its present version, its marks and its frozen versions reach,
and releases each as the last of them lets it go. The entry the
operation appends carries the draft's net edits: the deletes and puts
that make the view's version into the draft's, a function of the two
versions alone, found by a walk that skips every subtree the two share
(by page number and hash) and so reads what the operation changed, not
the file. A node the operation wrote many times is in the entry once,
and one it wrote as it was is not in it, unless it lies under a node
whose kind or value changed: the put of a node that had children
removes them, so each node still under it is put again. A write holds
the pages it enters to a read's rules (section 6.6) and fails as
malformed where they disagree, as a read of the keys it touches does, so
that its net edits are the change it made
([server-storage-format.md](server-storage-format.md) 2.6, "What a write
sees"; [#1656](https://github.com/OpenMaker-Dev/openmaker/issues/1656)). The server's
operations read and write it through the store engine's backing of their
transaction (section 5, "The operations' transaction"), which applies
their writes to it in batches, when a read reaches them; debug builds run
every operation of the file engine's tests on it too, as a shadow. No
entry is appended yet: the store engine still hosts its files read-only
([#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600)).

### 6.6 Reading

A view is a reference to a file's root at a published entry, with a pin
that keeps that version's pages while the view lives. Published pages
never change, so the page cache never invalidates anything: it only
evicts, and its size is fixed by configuration. A hosted file larger than
memory is served from disk. A view never reads the working state.

Encoded download replies are cached by file, path and the entry that last
changed anything under the path. A layout or script that many clients
download is encoded once per version.

Long reads hold their view: an export, a backup, a paged download, a
large find or a SQL query sees one version while writes go on.

A view's pages are checked one by one when they are read (section 6.4),
and a page file can come from outside this process: a restored backup, a
copied store, a file made to look valid. So the tree's reads also hold
the pages to what the writer keeps across them, as far as a read reaches
([server-storage-format.md](server-storage-format.md) 2.6): every leaf a
read enters lies in the range its ancestors' separators give it, at every
level (its first key at or above the separator before it, its last below
the one after it), and a read's items only move on. A read gives the
items it reaches in key order, from such leaves, or fails as malformed;
a listing or a walk in pages ends on any tree, and never ends early
without an error because the first or the last key of a leaf lies
outside the leaf's range
([#998](https://github.com/OpenMaker-Dev/openmaker/issues/998),
[#1149](https://github.com/OpenMaker-Dev/openmaker/issues/1149),
[#1180](https://github.com/OpenMaker-Dev/openmaker/issues/1180)). The
check costs at most two key comparisons a level for each leaf a read
enters, and nothing while it stays in one; where a key and a separator
agree in the bytes their pages hold it reads their overflow pages, of
keys the read may not return, and a page that cannot be read there
fails the read (a paged read's look past a full page leaves it to its
next call, as section 5 says). Listing a million records makes 242,841
more comparisons, 1.6% of 15.2 million, in no more time than the spread
of the runs. Among keys longer than 1,024 bytes that begin alike, where
the check reads those overflow pages, a read of one key reads 1.5 to
1.6 times the pages in about twice the time, and a read of a short key
that lies between such keys, which read no overflow page before, takes
19 times as long
([store-engine-file.md](performance/store-engine-file.md),
[#1237](https://github.com/OpenMaker-Dev/openmaker/issues/1237)). It does not
make a damaged tree whole: a lookup routed past a misplaced key, and a
read that never
enters its leaf, answer that it is absent; within a leaf whose bytes
cannot prove its keys in order only its first and last key are held to
the range, and a key between them that lies past it can still end a
listing or a walk in pages without the keys after it, those of the
leaves that follow included
([#1228](https://github.com/OpenMaker-Dev/openmaker/issues/1228));
and only a check of the whole tree (section 6.12) finds every key where
a search will find it
([#1181](https://github.com/OpenMaker-Dev/openmaker/issues/1181)).

### 6.7 Checkpoints, space and recovery

A **checkpoint** writes the pages of the published state that are not on
disk yet and the server's map of free pages, flushes them, then writes
and flushes its superblock copies. Only published entries are ever
checkpointed: the page file checkpoints its newest version, so the
engine applies an entry to the trees when it publishes it, or pins the
published version while it applies ahead and checkpoints only once
everything applied is published. A checkpoint is of one exact version:
it covers every change of its entry and of those before, and none after
(the page file refuses the rest; server-storage-format.md 4.6). The
engine calls the page file as 4.6 sets out: one caller applies entries
in order, one at a time, with one open reservation and one unit of work
an entry (everything the entry changes, in every tree, committed once;
the page file holds each tree's root and changes it only then), and
another checkpoints and reclaims. The one that checkpoints
has the applier take no new entry for the moment of a checkpoint's first
check and plan, and keeps a restore point only while no reservation is
open; otherwise the page file refuses the checkpoint, or the keep, for
as long as the applier does not pause. The order of the writes and
flushes, and what a crash at each step leaves, are in
server-storage-format.md 4.6.

**What is kept.** The two newest checkpoints are kept whole, and so is
every checkpoint held as a restore point (section 11), which each
superblock lists. A checkpoint is retired when its superblock copies are
overwritten, and a restore point when no superblock on disk lists it (a
dropped restore point is no longer listed by the next checkpoint, and is
retired by the one after it). A page is reused only when no superblock on
disk names a checkpoint or restore point that uses it, and no clone, no
state copy in progress and no view open in the process refers to it:
every page that leaves the newest version is recorded with the version
that wrote it and the one that released it, and is reused only when no
checkpoint on disk, restore point listed, checkpoint being written or
**pin** lies between the two. The engine pins the version a view, a
state copy or a restore point reads, for as long as it uses it: the
newest (`pin_newest`, also for an entry that changed nothing, which has
no version of its own), or a checkpoint or restore point on disk. Pins
are in memory, so after a restart only what the superblocks on disk name
is kept. The log is kept from the oldest
kept checkpoint, and further back while another server needs it
(section 7.5). So when the newest checkpoint cannot be used, the one
before it still has every page it names and every entry after it, as far
as the device kept them. An open on the newest checkpoint does not need
the entries before it, and reaches it past them; it checks those it walks
(the ones in the segment that holds the entry after it) and reports where
they stop checking, and whether the checkpoint before could replay past
that place, without failing (server-storage-format.md 3.6). The segments
wholly before that one are not read at open: the background check of
section 6.12 ("Slow damage") is what finds damage there. The
page file keeps a reserve that only recovery, checkpoints and the discard
of a group may use, so that a store whose writes have run out of space can
still start, checkpoint and free space; the room a checkpoint's meta
stream needs is set aside beyond it. A reservation the disk cannot hold
is refused before anything is written.

The **map of free pages** records which pages are free, which are dying
and from when to when they were reached, and how many trees share each
page (section 6.8). It is each server's own, and is written whole in
each checkpoint's meta stream, as of that checkpoint. A subtree dropped
whole is released by its root and taken down lazily, a page at a time.
Changes to the map since a checkpoint are rebuilt by applying the log:
the same entries applied from the same checkpoint, with the same
checkpoints, pins and reclaims between them, give the same map, page
numbers included. A dying page that a map on disk still records as
needing its bytes keeps them until every checkpoint on disk records it
settled (server-storage-format.md 4.5).

**Starting up.**

1. Read `state`. With no valid copy the server does not start.
2. Take the newest checkpoint on disk: the one with the highest-numbered
   valid superblock copy, whose meta stream reads back and agrees with it
   and whose tree roots read back with the hashes it names. The open
   gives nothing up (#750). If the device fails a read of a slot or of
   that checkpoint, or that checkpoint's bytes do not check, it writes
   nothing and reports which checkpoint (or slot), why, and what giving
   it up would lose: the restore points it lists that the checkpoint
   before it does not. A read the device fails says nothing of the bytes,
   which a later read may return whole, so the server is started again
   later. Giving a checkpoint up and opening on the one before it is a
   separate, explicit call, given the approval the report carries: what
   to give up, what goes with it, and the checkpoint to land on, each
   checkpoint named by an identity that differs when a number comes again
   (unless the contents are the same in every byte, and then so is the
   loss). The call does exactly
   that or nothing, so the server records the report durably before it
   makes the call, and the loss it recorded is the loss that can happen.
   The store makes that call by itself for damage, after recording the
   approval, with the restore points that go with it, in its incident
   journal (section 6.12); for a read that keeps failing it stops and
   reports, and an administrator's explicit call records the approval and
   then makes it. The
   checkpoint used has its copy written into both of its slots, and the
   other pair keeps only its predecessor's copy: what an open writes over
   is a slot that held nothing usable (bytes that do not check, or a copy
   of a checkpoint whose pages are free), and the explicit call writes
   over the slots of what it gave up, before any of its pages can be
   written over. Deeper damage is page damage (section 6.12), found when
   a page is read, and does not send the server back to an older
   checkpoint.
3. Read the log from that checkpoint and check it against the marker: the
   entry at the marker's index must be there, whole, with the marker's
   hash, and so must every entry between the checkpoint and it. A
   checkpoint that covers the marker's entry answers for it, as after an
   installed state (section 7.5). What follows the marker and is whole is
   kept: it is flushed and the marker moved over it before anything is
   published from it. What is damaged or incomplete after the marker is
   cut; a place after the marker that cannot be read ends the log there
   for this start instead, with nothing cut (section 6.3). A cluster
   member whose log ended so, or whose start had passed over a copy of
   `state` (or found the mark of an earlier start that had) and found no
   whole batch after the marker, is in repair (section 7.5).
4. Apply the entries after the checkpoint, each once, in order, as far as
   the committed position. On one server that is every durable entry. A
   member of a cluster applies as far as the committed position its
   marker recorded and learns the rest from the leader (section 7.1).
5. Free nothing in the log before step 4 is done. The page file frees
   during step 4 what normal running frees, which is only what no
   checkpoint or restore point on disk reaches, so applying the entries
   again never needs more space than the first time
   (server-storage-format.md 4.8). When the pages waiting for a
   checkpoint pass their budget during step 4, the last entry applied,
   which is durable, is checkpointed and step 4 goes on.
6. Write this start's own `session` entry (section 7.3), the first write
   of every start, and publish it. It is part of the recovery for space:
   when the pages waiting for a checkpoint or the disk refuse it, the
   recovered version, which is durable, is checkpointed first, which
   frees what the checkpoints and restore points on disk no longer need;
   unless the newest checkpoint on disk is of that version already, when
   the open fails for room instead of replacing the older checkpoint
   with a copy of the newest (server-storage-format.md 6.6).
   A member of a cluster writes no entry at its open, since only the
   leader appends; how its start reaches the log is section 7.3's, which
   is not built (OpenMaker's reading, section 7.1, "As built").

If the log does not hold every entry through the marker, or neither
checkpoint can be used, the server cannot produce what it confirmed. A
single server stops and reports (section 6.12). A cluster member is **in
repair** (section 7.5), as is one that `state` already records as in
repair. As built, a member's open fails for these two, and does not come
up in repair (section 7.1, "Repair, as built").

### 6.8 Clones

A clone is a new file that starts as another file's tree and shares its
pages. A `file` entry makes it, and the clone is the source as it is at
that entry, so applying the log again makes the same clone. Shared pages
are counted in the map of free pages, and counts are passed down lazily
when a shared index page is copied (the method of Rodeh, "B-trees,
Shadowing, and Clones", 2008). Environments (section 9) are clones.

### 6.9 Groups

Some work must appear all at once and is too large for one entry: op73's
deferred field work on a table, an index built for a find, a deploy's
changes to records, an import, a restore. Such work is a **group**: change
entries that name the group as its parts, and a last entry that closes it.
Nothing observed of FileMaker works this way (it commits such work in
pieces, below): groups, their entries, their rules and their bounds are
OpenMaker's own design. The entries and what they do to the state are
built (format sections 5.2 to 5.8, and 4.8 for space). The store engine's
import is built on a new file group (section 6.10, and section 11, "The
import"); no operation uses a staged group yet, and what is marked *not
built* below is not. A staged group, as built, stages no more than one
entry of the largest payload carries (below), so it holds nothing one
such entry could not: work larger than that, op73's on a large table
among it, needs the staged copy of a file's tree described below, which
needs one tree to share pages with another.

- **Two kinds.** A group either changes existing files, a **staged**
  group, or makes a new file, a **new file** group. Changes inside an
  existing file cannot show before the group ends unless they are kept
  aside, so the first kind stages them and its close applies them. A new
  file is shown by nothing until it is published, so the second kind
  writes its parts straight into the file's tree and its close only
  publishes the file. An import (6.10), a restore and a clone are of the
  second kind; op73's field work, an index built for a find and a
  deploy's changes to records are of the first.
- **Entries.** A staged group's first part opens it: the group's id is
  the part's own index, and the part declares the paths the group
  changes, one or more, in one or more files. Later parts add edits.
  Parts carry tree edits only. The closing entry carries no edits of its
  own: it applies the staged ones and may carry the operation it
  completes, with its reply and notices. A new file group is opened by a
  `group` entry (*new file*) whose index is the id of the group and of
  the file; its parts are changes to that file; a `group` entry
  (*publish*) closes it, giving the file its name, flags and page 0. A
  `group` entry discards a group of either kind, and an `empty` entry
  discards every open group.
- **Staged, then applied.** A staged group's part is written, replicated
  and committed like any entry. Applying it adds its edits to the
  group's staging tree in the state, not to the file's tree. The close
  applies each file's staged edits, in order, with one tree apply, and
  drops the staging tree, all in its one unit of work. Every view shows
  the file as it was before the group or as it is after it. Because the
  parts are in the state, a checkpoint taken while a group is open has
  all of it, and a reopen finds the group whole or not at all. A staged
  group has at most 65,536 parts and stages at most 1,048,576 edits and
  64 MiB of them as they encode: the most edits one change carries and
  the largest payload, so that the edits its close decodes are no more
  than the largest change's. The close's memory is measured, not
  bounded: for the worst shape found, a million puts at paths of 26
  segments, the decoded edits peaked at 971 MiB and the whole apply at
  1,086 MiB. A part past a bound is refused, typed, naming it (format
  5.6).
- **Written in place, then published.** A new file group's open makes
  the file's tree, empty, under the group's name, `group:<id>`, which no
  reader of files asks for, and no catalog row or name. Each part is
  applied to that tree as any change is, reserving only its own
  application, and keys that arrive in order take the append path. The
  publication writes the catalog rows and the name, and renames the tree
  `file:<id>`, in one unit, a fixed amount of work whatever the group's
  size; a name taken refuses it, typed, with nothing changed. Until then
  the file is no file to any reader, by its tree's name: the version has
  no `file:<id>`. A discard, by an entry or a restart, drops the tree,
  whose pages go back to the free pages. The group's declared path is the
  whole new file, and no entry but the group's parts reaches it.
- **What a view shows of an open group.** A view, current or a restore
  point's, lists only the store's tree and the files' trees
  (`View::roots`); a group's tree is not among them, and `View::root`
  gives no root for it. Of an open group a view shows the rows of the
  store's tree: that the group is open, its kind, how many parts it has,
  the bytes and edits it staged, the pages it holds, and its declared
  paths (for a new file, the whole file under its future id). Not its
  staged edits, and not the file it is making.
- **The staging is the parts' edits.** The staging tree, `group:` and the
  group's id, keeps each part's edits as the change carries them, keyed
  by file, part and chunk (format 5.3): a part appends at the end of its
  file's items, and the close reads them back in order. A staged copy of
  each file's tree, to which the parts would apply their edits and whose
  declared subtrees the close would put in place of the file's, would
  make the close cheapest: it would write only the paths down to those
  subtrees. It needs one tree to share pages with another (a clone, 6.8,
  whose shared pages no entry records yet) and a graft of key ranges
  between trees, and neither is built; clones are outside this work. So
  the close applies every staged edit. It writes what one entry with all
  of the group's edits writes, each page once (format 2.7), which is
  less than the parts' edits applied one entry at a time would write,
  and it holds them all in memory while it does.
- **Cost, measured** ([performance/store-groups.md](performance/store-groups.md)).
  For N parts of one 4 KiB put each, a staged group's close wrote 3
  pages for N = 1, 109 for 100 and 10,672 for 10,000, about one page a
  part, in 0.9, 2.9 and 325 ms, and the group held 431, 6,272 and 590,372
  pages. A new file group's publication wrote 5 pages in 107 ms or less
  at every size up to 110 MB (26,856 parts), and the group held 509 pages
  whatever its size. Its parts wrote what the same changes to an
  existing file write: the page file at 110 MB was 132 MiB with
  4,000-byte values, and 483 MiB with 4 KiB values, each of which takes
  an overflow page of its own
  ([#802](https://github.com/OpenMaker-Dev/openmaker/issues/802)).
- **What it changes.** A group declares the paths it changes. While it is
  open, an entry that changes one of them, or anything above or below
  one, is refused when it is applied, with a typed refusal, the same on
  every server (format 5.6); so is the removal of a file it declared a
  path in, and another group's open that declares a path meeting one of
  its paths. An ancestor that a put makes, or that it changes from a
  value to both, is not counted: it changes nothing at or below a
  declared path. The leader is to produce no such entry; the refusal is
  the check that it did not.
- **What it read.** *Not built.* A group also declares the paths its
  result depends on, which other operations may still change: an index
  built for a find depends on its table's records, and a record can be
  committed while it is built. Before the leader appends the last entry
  it checks, in the same step, whether anything under those paths changed
  since the group began (section 6.4). If so it adds parts that bring the
  result up to date and checks again, or discards the group and starts it
  over.
- **Locks.** *Not built*: a close's lock edits are refused in this build.
  A group's first part takes the protocol locks its work needs, in the
  lock table, for the session that owns the group: for op73 the table's
  exclusive lock (schema-path.md 7.2), for a deploy the locks of
  section 9. They are held until the group's last entry or its discard,
  each of which releases what the group took in the same entry. No other
  session can take a conflicting lock in between, and the last entry
  checks the group's preconditions in the same step that appends it.
- **One leader, one term.** A group is opened and closed by one leader in
  one term. A new leader's `empty` entry discards every group left open,
  and so does a restart: the store's open, when the state it recovered
  has groups open, appends an `empty` entry before its start's entry
  (format 6.2). The restart begins a new term, one above every term the
  store recorded, in which that entry and the start's are written;
  `state`'s term, which replication's votes use (section 7.1), is not
  raised by it. The leader can also discard a
  group by an entry; doing so when the session that owns the group is
  closed is not built.
- **One reply.** Only the last entry completes the operation: it carries
  the reply and the notices and advances the session's sequence number
  (section 7.3). A discarded group leaves nothing, so the same request
  sent again runs again. Work without a session, such as finishing
  deferred field work, starts again from what the file records as
  pending: for op73, the deferred list at `[T, 3, 1, fd]`, which the
  group's last entry removes. The close's reply is built; the operations
  are not.
- **Space.** The entry that opens a group holds the room for the entry
  that will end it, and a staged group's part holds the room for its
  later application (format 4.8), before it is appended; a part's own
  writes are reserved as any entry's are. The end's room counts what
  that entry writes in the store's tree: for a staged close, the
  session's sequence and a reply of the largest size; for a
  publication, the catalog rows of the largest size and the tree's new
  name; it is a bound at the store tree's height when the group opens,
  plus one, and an ending entry that finds that tree taller extends past
  it as any entry does, and can be refused as full on a disk with no
  room left ([#787](https://github.com/OpenMaker-Dev/openmaker/issues/787)'s
  kind of limit). The entry that ends a group (a close, a publication, a
  discard, an `empty` entry) takes what the group holds as its
  reservation, so a discard is funded by what it releases and runs on a
  disk that cannot grow, within that bound: past it, it extends as the
  other ending entries do and can be refused as full; what it writes past
  the hold may take the reserve.
  What it does not take, and the dropped tree's pages, go back to the
  free pages. The log keeps room at the end of its segment too, while
  groups are open, for a discard of each and the next start's `empty`
  entry and its own (format 6.3): an entry that only gives back never
  needs a segment a full disk cannot give, and every other entry, a
  close and a publication included, leaves that room and is refused for
  the disk when only it is left. The holds are recorded in the group's
  row, so a reopen holds them again before it replays, and the
  accounting holds across checkpoints and reopens with a group left
  open. The bound a
  staged part holds is `entry_bound` of its edits at the file tree's
  height plus one: our own choice, loose, and not a proof
  ([#787](https://github.com/OpenMaker-Dev/openmaker/issues/787)). It
  covers the close while the file's tree grows at most a level beyond
  what the parts' own edits are counted to add; a close that needs more
  extends from free pages and the reserve as any entry does, and can be
  refused as full. One 4 KiB put holds 59 pages, about 55 times what its
  share of the close writes
  ([#786](https://github.com/OpenMaker-Dev/openmaker/issues/786)), so a
  staged group of 10,000 such parts grows the page file to 9.9 GiB while
  it is open, and staging it took 18 to 21 s against 6.3 s with no holds.
  The close holds the staged edits in memory, within the bounds above
  ([#788](https://github.com/OpenMaker-Dev/openmaker/issues/788)). A new
  file group holds only the room for its publication or discard.

FileMaker Server commits such a walk every 512 records under an exclusive
lock (schema-path.md 7.2), so a crash can leave a table partly converted
with its deferred list still present. OpenMaker shows the change at once.
The file engine already does, since op73 runs under the
write lock, and an export or backup taken from a view then never holds a
half-converted table.

Work that FileMaker itself commits record by record is not a group: a
script's loop, Replace Field Contents and an import of records are
separate operations, and other operations run between them.

### 6.10 Import and export

**Import** reads an `.fmp12` through `om-hbam`, walking the slot stream of
its leaf pages in order without loading the file, and writes every node
with its kind and value, empty lists included, as the parts of a group
that makes a new file (6.9, the second kind), whose publication makes the
file visible: the parts write the file's tree in key order, on the append
path, and nothing is staged or written twice. It refuses what the server
refuses to host today (encrypted files, `crates/om-hbam/src/container.rs`)
and a file with an item beyond the store's bounds (section 6.11). Built:
the store engine's import of each file it hosts, at a start or when the
Admin Console opens a file again, as such a group in its store's log:
the walk's batches (`engine::paged::import_parts`, section 5) as its
parts, a publication with the name clients open the file by, flushed
before the file is served, and a stop part way discarded by the next
open, so a file is imported whole or not at all (section 11, "The
import"). The store folder that holds it is no format promise.

A file holding content the writer cannot write (section 4) is hosted
read-only, as today. The store keeps such a file's original image whole,
checked by its hash, and its export is that image. That is not built:
import refuses such a file, and the store engine does not host it
([#792](https://github.com/OpenMaker-Dev/openmaker/issues/792)). A file
that cannot be read to its end is refused.

**Export** walks a view in key order into the bulk writer of
[hbam-writer.md](re/hbam-writer.md) 7.2, which writes leaves, then index
levels, then the root, to a file it can seek in, with memory bounded by
the tree's depth and not its size. It writes page 0 as imported, with the
clean-close flag set and the change number advanced as the writer does
(hbam-writer.md 5.1). The result is checked by reading it back and
comparing it with the view node by node, kinds included. `om-hbam` reads
a file a page at a time (`stream::NodeStream`, which gives its nodes in
key order, kinds included) and writes one a page at a time
(`writer::NodeWriter`, which takes its nodes in key order, kinds included,
and writes the bytes of `writer::rebuild`). Built for one file's view
(`engine::paged::export`, section 5); none of the offers below is.

Export is offered:

- at any time from a running server, from a view, without holding up
  writes;
- by backup schedules: a backup keeps FileMaker Server's layout
  ([admin-console.md](admin-console.md), "Backups"), and each file's copy
  in it is an export from one view;
- when the server stops cleanly, into a configured folder;
- by `om-server export`, which reads a store folder with no server
  running.

### 6.11 Bounds

Input is hostile (AGENTS.md rule 6), and no client or file may make the
store take unbounded memory or disk:

- an item's encoded path and its value are each at most 64 KiB, the
  largest value the format's length fields allow; import refuses a file
  beyond that, and a value an operation writes past it is held as the
  file writer saves it, in pieces of 1,000 bytes (section 5, "A value
  over 65,535 bytes");
- a file's paths are held to the smaller of the store's bound above and
  what the file writer writes (`om_hbam::writer`): segments of at most 219
  bytes, 16 deep, and an entry of at most 1,019 bytes in the writer's
  index (`MAX_INDEX_ENTRY`, a slot for each segment and 4 bytes, and 3
  more for a list). Within that last bound every index page but the last
  of its level holds four entries or more, since the writer closes a page
  only when the next entry does not fit and four entries of 1,019 bytes
  fill its 4,076 bytes, so 16 levels index 4^16 = 2^32 pages, every page
  a file can number (the derivation is at `MAX_INDEX_ENTRY`). For four
  entries it is tight: at 1,020 bytes four entries no longer fit a page.
  For a file it is conservative: past it an index page may hold fewer
  than four entries, and a file fails only when its index's fan-out is
  too small for its pages (at two entries a page, 16 levels index 2^16
  pages), so some files past it could be written. FileMaker's 66
  templates reach 155 bytes,
  the tests' fixtures 34. Import refuses a file past it, so that what the
  store holds can always be exported; the store's write path will have to
  keep every change within it too
  ([#764](https://github.com/OpenMaker-Dev/openmaker/issues/764));
- an entry is at most as large as the request limits the server already
  enforces allow (`ConnectionLimits::upload_memory`), and at most what one
  log segment holds (section 6.3); larger work is a group, whose parts
  have a fixed largest size;
- the entries appended and not yet published, the groups open at once and
  the size staged in them each have a limit; an operation past one waits
  or is refused;
- space to apply an entry is reserved before the entry is appended
  (section 6.5). A server that applies another's entries and runs out of
  space cannot refuse them: it stops and reports, and is in repair until
  it has space;
- pages waiting for a checkpoint have a budget. Past it the page file
  refuses reservations as "checkpoint needed", a checkpoint is forced and
  operations wait. Pages a group's last entry creates may be written
  before the checkpoint that names them;
- views have a limit in number, and one held longer than a configured
  time by a SQL query is ended, so that old pages can be reused;
- a server too far behind for the log to be worth sending gets the state
  (section 7.5).

### 6.12 Storage faults

| Fault | Found by | Response |
|---|---|---|
| The log after the marker is damaged or incomplete | entry and batch hashes | cut after the last entry of the last whole batch kept, or at the later of the marker and the checkpoint's entry when none is (which can be before the first bad entry), and log the cut. Nothing after the marker was acknowledged, unless the same start passed over a copy of `state`, or found the mark of an earlier start that did (below) |
| The log does not hold, whole, every entry through the marker: an entry is damaged, the log ends early, or a segment `state` lists is missing | the hash chain, against the marker and the segment list | never cut. A cluster member is in repair (section 7.5); as built, its open fails and it does not come up (section 7.1, "Repair, as built"). A single server stops the store and reports; the administrator restores (section 11) or explicitly accepts the loss: first shown what would be kept and given up (a plan that writes nothing to the log; making it runs an open's first steps, which raise the start count and can give up a damaged newest checkpoint, recording it first), then that plan done exactly, recorded first, or refused. It can be refused at two points. Before anything is written: a fresh plan differs (the log changed since), or the journal cannot take the record; nothing of the acceptance remains, and the start's first steps do. After the decision is durable: the record, the files set aside, the tail copied, the files lengthened and `state` holding the decision remain, and the open that follows fails when its own walk does not find the log as planned (`AfterGivingUp`, with the decision recorded); the next open starts from that decision. The plan is made from the checkpoint the store opens on: the chain from it through every segment that still reads is kept, only what cannot be checked is given up, and every file given up is kept, set aside under a name no open removes (server-storage-format.md 6.2) |
| The log cannot be read at a place after the marker | the device's error | the log ends there for that start, cuts nothing and takes no appends (section 6.3). A cluster member is in repair, recorded before it answers anyone; once it has recorded its required end, its leader's consistency check reaching its last readable entry has it cut there, giving up what may follow, and it leaves repair only after that cut is made (sections 7.1 and 7.5). A single server stops the store and reports; the administrator opens it again, restores (section 11), or explicitly accepts the loss of what may follow |
| One copy of `state` is damaged or cannot be read, and the other is valid | its hash, the device's error | the valid copy counts and is written to both slots with a mark that one was passed over (section 6.1). Its marker can be one advance behind, which the server cannot tell. The open first walks the log writing nothing, to decide. When it finds a whole batch after `N`, the later of the marker and the checkpoint's entry, the marker is moved over it, and no entry the lost advance can have covered is lost (a committed position recorded alone can still be forgotten, and is learned again). Otherwise, whether the log's tail was cut or it ends at the marker, a cluster member records that it is in repair, its required end not yet known, before it writes anything else to `state` (section 7.5; a member already in repair keeps the record it has, a known required end included), and a single server records in its incident journal that no whole batch was found after `N` (a read that failed there counts as not found), so whatever it confirmed after `N` may be lost, before it writes `state`, and reports it until acknowledged. That record covers whatever the open then finds after `N`, which can be a whole batch a read failed to find before. An open whose first walk found a whole batch there and whose own walk does not fails before writing `state`, having written again only bytes it had just read and checked (a checked prefix of the batch it then finds incomplete), and the loss is recorded. A marked open that cannot reach the marker fails before any of this, and records nothing |
| `state` has no valid copy | its hashes | the server does not start: it does not know what it confirmed. A cluster member comes back only as a new server (section 7.5). A single server is restored (section 11). A folder that holds a store's log or page file and no `state` at all is the same fault, and is never created over; only what a creation cut short left is (server-storage-format.md 6.1) |
| A page is damaged, misplaced or missing | its parent's hash | on a cluster, fetch it (section 7.5). On one server, reads of that range fail, the file is marked damaged and the event is logged |
| A blob or a kept original image is damaged or missing | the hashes in its reference, checked whenever it is read (section 8) | on a cluster, fetch it. On one server, the read or export fails and the event is logged; damaged bytes are never served or exported |
| The newest checkpoint's meta stream or roots do not check | hashes | the page file's open writes nothing and reports the checkpoint and the restore points giving it up would lose; the store records that in its incident journal and then gives it up by itself, opening on the checkpoint before, which is kept whole (section 6.7); when the damage changed meanwhile, it records and gives up what the page file reports then (at most eight rounds), or the open fails |
| The device fails a read of a slot or of the checkpoint the open is choosing | the system's error | the open fails and writes nothing to the page file (its first steps have raised `state`'s start count, and, when the journal was lost, recorded that); start again later. A read that keeps failing is given up only by an administrator's explicit call, which records what it gives up and then opens on the checkpoint before (section 6.7) |
| A flush fails | the system's error | stop the server at once and recover on restart. Never retry the flush: the system may already have dropped the data (PostgreSQL's 2018 finding). An entry the failed flush covered may be found whole on restart; its outcome was unknown to its client (section 2) |
| The disk is full | a segment, page or reservation that cannot be allocated | refuse writes before appending anything, keep serving reads. A start whose own entry finds no room after a checkpoint does not open, and says to free space |
| Slow damage | a background job that reads every page and entry and recomputes its hash | as for the fault found |

**At the server's start** (OpenMaker's decisions,
[#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600); section
11, "What a start does"): an open that fails, for any of the faults
above, stops the start, with what happened and what to do on standard
error (section 11, "What a start does"); an open that succeeds reporting incidents not
acknowledged, or that the last batch it confirmed may be lost, is an
error line and an alert for the store at every start. What is printed
names the store folder's files, log segments, page numbers and kinds,
never a key of a file's tree. FileMaker Server keeps each file in an
`.fmp12` of its own: it checks one that was not closed cleanly as it
opens it (events 194 and 633, measured on the lab server), a file that
fails that check is damaged, error 805 (measured with FileMaker's
checker, `FMDeveloperTool --checkConsistency`; the server's own refusal
to open it is inferred), and its other files are opened
([hbam-writer.md](re/hbam-writer.md) 6.1, 8.1, 9.4). The store holds
every file in one log and one page file, so a store that does not open
is every file at once, and the server does not start; the nearer
equivalent of FileMaker's damaged `.fmp12` is a damaged page of one
file's tree, whose reads fail (the table above). What FileMaker Server
does with a file replaced on disk while it hosts it is unmeasured.

**Recorded first, reported until acknowledged.** Everything the store
gives up is written to its incident journal (`<store>/incidents`,
server-storage-format.md section 7), flushed, before it is given up: a
checkpoint of the page file and the restore points that go with it, by
the store or by an administrator's call; entries of the log, and the
segment files set aside, by an accepted loss; whatever may follow an
unreadable end; and the last batch confirmed after a passed-over copy of
`state`. One act is one record, which says what was approved and about to
be done: a crash, or a call that then does nothing, leaves a record of an
act that never ran. Every start that opens reports every incident no
administrator has acknowledged; a start that fails reports the incidents
it recorded itself before failing (`OpenError::AfterIncidents`), and the
others are read with the store closed (`Store::read_incidents`). A start
that must record and cannot (the journal full of incidents not
acknowledged, a record too large, a write that fails) stops with the
journal's error, having done nothing of the act it would have recorded;
its first steps may have run (the start count raised, the page file's
slots settled, a damaged newest checkpoint given up and recorded). A lost
journal at its size limit has no room for the record of its loss: the
start fails as full until an administrator reads the journal and
acknowledges it. A record that says the same as one not acknowledged is
not written again: an act stopped after its record, and tried again at
every start, is recorded once. Acknowledging is an explicit call that
acknowledges everything a read showed the administrator, and is refused
when the journal reads otherwise now (an incident recorded since, a
change the read can see). What the read could not see goes with it,
unseen: a place the device failed to read at both reads, with any record
there, and the bytes past the read's limit. The journal is the store's own and is read without the log or
the page file; one that is missing, holds no record, or is cut short or
damaged does not stop a start that can record, which says what it found.

**What is not found.** The store finds writes a crash interrupted, damage
to any byte it stored, the loss of a file it listed, and a log that ends
before its marker. It cannot find a device that reported both flushes as
done and then holds neither the end of the log nor the marker that
recorded it: the log and `state` have then gone back together to an
earlier pair that agrees. On a single server such a device loses confirmed
changes without a sign. On a cluster the server concerned believes its
log ends earlier than it does, and nothing on its disk says so: the
repair rule of section 7.5 does not apply to it. Section 7.1's last rule
narrows what it can do. The comparison of section 7.5 shows the loss
only while that server's state still differs from the others'; once it
has caught up again, or has helped elect a leader without the entry,
the hashes agree.

## 7. Replication

A cluster is a set of servers with the same log. One server is a cluster
of one, and everything below holds for it trivially.

### 7.1 Consensus

The log is replicated with Raft (Ongaro and Ousterhout, 2014), implemented
in `om-store`, with these rules as the paper gives them:

- A term has at most one leader. A server's term and vote are flushed
  before it answers a vote or an append.
- A server votes only for a candidate whose log is at least as up to date
  as its own durable log, and asks the others whether they would vote
  before it starts an election.
- A follower whose entry at an index differs from the leader's cuts its
  log from there: never at or before its committed position or the entry
  of the checkpoint it started from, and only once it has heard a
  committed position from the leader since it started, because the one
  its marker recorded can be one advance behind (section 6.1). The
  position it records is the lower of the leader's and the last entry of
  its own log it has checked against the leader's (section 6.3).
- A follower whose log ended at a place it could not read (section 6.3)
  has nothing readable there to compare. Once the leader has checked the
  follower's last readable entry against its own log, the follower cuts
  from the entry after it, under the same conditions, whether or not the
  leader has an entry to send for that index. Such a follower is in
  repair (section 7.5): it makes this cut only once it has recorded its
  required end, as it stores nothing from a leader before (section 7.1,
  "Repair, as built").
- The leader counts servers only for entries of its own term. An entry is
  **committed** when the leader holds acknowledgements for it from a
  majority, its own durable copy counting as one, and it is of the
  leader's term, or when a later entry is committed. An acknowledgement
  says that the sender's marker covered the entry when it was sent. A
  server can lose the copy afterwards, so a majority of copies need not
  exist at one moment; the fence of section 7.5 keeps a server that sees
  such a loss from helping to elect a leader without the entry.
- Beyond the paper: every message between servers carries the sender's
  start count (section 6.1). When the leader sees a higher count from a
  follower than it had seen, it forgets what it had recorded that
  follower to hold, learns it again from the follower's answers, and
  ignores messages of a lower count from then on. An entry already
  committed stays committed. This shortens the time in which a leader
  counts a copy that a restart has lost; it cannot end it, since an
  acknowledgement sent before a restart can arrive before the leader
  hears of the restart. Safety does not rest on it but on the fence of
  section 7.5.
- A new leader's first entry is `empty`. It runs no operation and answers
  no client's request until that entry is committed and published, so
  that its state, with the session and lock tables, holds everything
  committed before its term. Replication, and its answers to a server in
  repair (section 7.5), do not wait for that: the acknowledgement that
  commits the entry may have to come from a server that is leaving
  repair.
- A leader that cannot reach a majority steps down.
- The members in force for a server are those of the latest `members`
  entry in its log, committed or not (section 7.6).
- Beyond the paper: a server records, in its marker, its committed
  position: the last entry of its own log known to be committed (section
  6.3). It does not stand for election, and does not vote for a candidate,
  whose log ends before that position.

A server that restarts publishes only what it knows is committed
(section 6.7). Entries after that may be replaced by a later leader.

Raft assumes that what a server acknowledged stays on its disk. When a
server can see that its disk broke that assumption, or may have, section
7.5's repair rule keeps it from voting and acknowledging until it holds
the leader's log again. A loss the server cannot see is outside that
rule (section 6.12, "What is not found").

Servers talk to each other over TLS with certificates both ends check, on
a port of its own.

**As built.** `om_store::consensus` holds the core: a state machine with
no I/O, given ticks, messages, a leader's client entries and the results
of its own log operations, which returns the operations to perform and
the messages to send, in order. A member (`consensus::Member`) runs them
one at a time on its store and takes its next message or tick only once
the last one's operations are done, so that a simulator can stop it
between any two. Whatever drives a member must give it a tick it refused
while busy once it is idle: a leader whose ticks are lost behind a
stream of client entries sends no heartbeats, and a follower it probes,
which only heartbeats feed, then waits. The simulator's steady phase
ticks a member only when it is idle, as the server's driver must; its
fault phase drops a tick a busy member refuses, as one more fault (a
slow clock; section 12). A member's store is reached only through it: it is made
with `Store::create_member`, opened with `Member::open`, and everything
that changes it is the crate's own; `Member` gives out its core, a view
and its published entry to read, and nothing that can write, not even
the store's file system. After any error a member drops what it had
queued and takes nothing more until it is opened again.

**Trust** (OpenMaker's rule). Members will authenticate each other; the
transport, and the parsing of messages off it, are not built. The core
does not defend against a member that lies within the protocol, as Raft
does not. On any decoded message, from anyone, it never panics, never
overflows, never allocates by a number the message gives, and never acts
outside what it asked for. One rule holds for every kind of message: a
malformed message changes nothing, neither the term nor the sender's
start count, because its shape is checked before anything else. Malformed
is a term past 2^62 or an index past the log's largest (2^54 - 1), so
that no addition on a term or an index can overflow (a member whose term
reaches 2^62 no longer stands), and any message whose fields contradict
each other where the protocol relates them, as listed below. Of a
well-formed message, two things count before it is matched to anything:
a start count of its sender higher than the last heard makes a leader
forget what it held of that member (its match, what it sent, its probe),
and a higher term is taken and recorded before anything else (Raft's
rule), for a vote request together with the vote in one write.
Everything else of a reply counts only against the request it answers,
which the reply names by repeating it, as below.

The fields the protocol relates, message by message (OpenMaker's list;
the term is the envelope's, the sender's own):
- Every log position (a vote request's last entry, an append's `prev`):
  index 0 has term 0 and no other position has (no entry is of term 0).
  Checked.
- Pre-vote: its round is the sender's term plus one, and the last entry
  it gives is of no later term than the sender's. Checked.
- Pre-vote reply: a grant is for a round past the granter's term (it
  grants nothing at or below its own). Checked. A refusal relates to
  nothing: the refuser may be at any term.
- Vote: the last entry it gives is of no later term than the candidate's.
  Checked. Vote reply: nothing to relate.
- Append: at most `batch` entries and `batch_bytes` of payload in more
  than one entry; entries that follow `prev` one by one, with terms that
  never go down from `prev`'s and never pass the leader's. Checked. Its
  committed position relates to nothing in it: the leader's may lie past
  what it sends, and the follower bounds it by what it checked (section
  6.3).
- Append reply: its term is at least the term it repeats, since the
  follower records an append's term before it answers. A success checked
  at least the entry it names, and the log it reports (`hint`) reaches
  what it acknowledges. A refusal in the term it repeats names where to
  try next before the entry the append named; a refusal of a later term
  (the follower is ahead of the leader) may name any entry, and the
  leader steps down on its term. Checked. The start it repeats relates to
  nothing in the message: matching it to the leader's own is correlation,
  below.
- Size refusal: its term is at least the term it repeats; the entry it
  refuses is after the one the append named, and larger than the limit
  it gives. Checked. Whether the entry was one the append carried is
  correlation, below.
- Fenced (a member in repair answers the append it repeats, and
  acknowledges nothing): its term is at least the term it repeats, since
  the member records an append's term before it answers. When it says
  what the append's check found (a member that stores, section 7.5), that
  finding keeps the relations of an append reply's: a success checked at
  least the entry the append named and its log reaches it, and a refusal
  in the term it repeats names where to try next before that entry.
  Checked. Whether it answers an append the leader sent is correlation,
  below, as for any reply.
- End (a member in repair asks its leader for its required end, section
  7.5): the index it asks about relates to nothing. End reply: the entry
  it gives is at or before the leader's last durable entry it gives, and
  is of no later term than the leader's. Checked. That it answers a
  request of the member's start is what the start it repeats says;
  matching it to the member's own start is the member's (section 7.5).
- State offer (section 7.5, "State, as built"): its entry is past entry
  0, before the log's largest index (a member that installs it begins its
  log after it) and of no later term than the leader's, and the pages it
  declares are at least its trees. Checked as it arrives. Its digest
  relates to the table of trees the answers give, with its entry, format
  and count: checked as soon as the member holds every row, and a copy
  that breaks it is dropped then. Its entry relates to the state it
  offers too, whose store tree records its own last entry applied, and
  the table relates to the trees that store tree accounts for. The member
  holds that state only once its copy is complete, so it checks both
  relations then, before its install writes anything, and a copy that
  breaks one is dropped and changes nothing. State answer: rows of the
  table in order of position and of name. Checked.
- Left to members that follow the protocol, because no field of the
  message can show it: that a reply answers the very append it names
  (below), that a hint is where the follower's log really diverges, and
  that the limit a size refusal gives is the follower's setting.

Beyond the rules above, these are OpenMaker's own choices:

- The ask before an election is Raft's pre-vote (Ongaro's thesis, 9.6):
  it changes no term or vote, and a server that heard from its leader
  within an election timeout refuses it, as a leader does. A member that
  is granted it stands, and standing restarts its election timer (a new
  timeout drawn), as a candidate's does in Raft: the pre-vote ran on the
  timeout drawn when it began, and the vote gets one of its own. A leader
  steps down at the first tick at which it has not heard from a majority
  within an election timeout, each follower's last answer timed on its
  own; a new leader takes every follower as heard when it begins.
- What timing elections need. A round trip is the ask delivered,
  answered and the answer delivered, for the vote with the voter's flush
  of its term and vote; a timeout is counted from when it was drawn, for
  the pre-vote the tick on which the member asked, for the vote when it
  stood.
  - The vote: a candidate leads only if the votes of a quorum are
    processed before the tick on which its timeout falls due. On that
    tick it turns to a new pre-vote, and votes processed after it are
    lost. Winning needs the vote's round trip to take fewer ticks than
    that timeout.
  - The pre-vote: an attempt ends on the tick its timeout falls due, when
    the member asks again for the same round and forgets the grants it
    had. Grants of a quorum processed before that tick make it stand
    within the attempt, which a round trip of fewer ticks than the
    timeout gives. Grants processed after it count toward the new
    attempt, with the answers to its own asks: a quorum of grants all
    processed after the tick still makes it stand, and one split across
    the tick does not (five members, a timeout of 4: both grants
    processed after the fourth tick, it stands; one after the third and
    one after the fourth, it does not). So the bound is what one attempt
    needs to finish within its own timeout; a pre-vote whose round trip
    is longer may still stand on a later attempt, depending on how its
    grants fall across the ticks.

  The shortest timeout is the configured election timeout, so it must be set
  well above the slowest round trip; when it is not, members time out
  before their answers arrive and no leader may ever be elected, though
  every message arrives. (Before round 5 the vote shared the pre-vote's timeout, and
  two round trips had to fit in one: the second review by experiment found
  a network delivering every message two ticks late, with a timeout of 4,
  on which no leader was ever elected.) The other transitions leave no
  member waiting for answers without a full timeout ahead: a pre-vote
  begins on a fresh timeout, a member that grants a vote or hears its
  leader restarts its timer, a leader that steps down restarts it, and a
  candidate or pre-candidate that hears a higher term becomes a follower,
  which waits for no answer.
- Every member passes over a message of an earlier start of its sender,
  whatever its role. The first start count a member hears from another
  is not a rise: only a later, higher one makes the leader forget what it
  recorded that member to hold.
- An append's reply repeats the leader's term and start count as the
  append gave them, and the entry the append named for its consistency
  check (its `prev`), with the last entry it checked or, refused, where
  to try next. The leader keeps of each follower, in its term and since
  the start of the follower it last heard: the entry it next sends
  (`next`), the last the follower acknowledged (`matched`), `sent` (the
  highest entry any append to it named or carried: all an append to it
  can have checked), `carried` (the highest entry any append to it
  carried), the entry the last append to it named (its probe), and
  whether it probes the follower.
  - A reply is taken only if it repeats the leader's own term and start
    and names an entry no later than `sent` and not before the leader's
    log base when it took office (no append of its term named an earlier
    one). Anything else changes nothing: not the time the leader last
    heard from the follower, its probe, or whether it is behind.
  - A success counts no further than `sent` and the leader's durable
    entry, and only if what it counts then still reaches the entry it
    names. `matched` takes the larger, so a duplicate or a late success is
    harmless whatever its age.
  - A refusal of an entry the follower has acknowledged (its `prev` at or
    before `matched`) is old news and changes nothing.
  - While appends follow one another (`next` moving on with each one
    sent), any other refusal puts the follower to probing at once,
    whatever went out since: `next = max(matched, min(hint, prev - 1)) +
    1`.
  - While it is probed, one probe position is out at a time: a client's
    entry sends that follower nothing new, and each heartbeat sends an
    append naming the probe's `prev` again, carrying what the log holds
    from there, so repetitions of one position may carry different
    entries as the log grows. Only the refusal of that position moves
    `next` back. The core does not bound how many such appends are
    unanswered: whatever carries the messages must keep at most one per
    follower queued, the newer replacing the older (part 2, below). A
    success moves `matched` on as always; the follower leaves probing only
    on a success that reaches the probe's `prev` or beyond, and then `next
    = matched + 1`, never an older `next`.
  - A follower is behind only when it refuses a probe at the leader's log
    base as the base is when the refusal arrives (and the refusal is not
    old news).

  What `sent` and `carried` bound: each is one number per follower. No
  success counts past `sent`, and no reply naming an entry past it is
  taken; no size refusal of an entry past `carried`, or at or before
  `matched` (old news), is taken. They do not tell which append a reply
  answers: a reply naming any entry up to `sent` is taken as the answer
  to an append that named it. That correlation is left to honest
  followers, which report only what the append they answer checked. With
  honest followers it is enough: a success reports what its own append
  checked, a success for a later checked prefix proves the earlier prefix
  too, and taking the larger keeps that evidence in either order.

  Why a follower catches up while writes go on, given a leader that
  stays, every message delivered, and a follower within the leader's
  retained log: a refusal of any append above `matched` puts it to
  probing; while it is probed only the probe's position goes to it, each
  heartbeat sending it again, so the probe is answered; each refusal of
  the probe
  moves its `prev` strictly back and never before `matched`, which the
  follower holds (in one term nothing cuts what the leader of that term
  sent it), so a probe at `matched` at the latest succeeds; that success
  ends probing, and appends follow one another from `matched + 1`. Round
  2's rule, a refusal counted only if it answered the last append sent,
  let a newer append overtake each refusal for as long as writes went on,
  leaving a follower behind while the others kept committing (round 3,
  finding 1). The probe state also keeps out the loop round 2 found
  (seed 190), in which a heartbeat probed past a step back so that the
  step back's refusal answered nothing: a probed follower's `next` stays
  until a success.

  A late success can make the leader believe a follower holds more than
  it does now: a leader of a higher term may have cut the follower's
  entries since (round 3's review argued this; it is OpenMaker's reading,
  checked by the simulator, not proved). It does not commit anything a
  majority does not hold. The leader counts only successes of its own
  term and start. If a majority really acknowledged an entry of its term,
  any later leader was elected by a majority that meets that one in a
  voter which held the entry and voted only for a log at least as up to
  date, so the later leader holds the entry and never cuts it. If only a
  minority acknowledged it (of five, A leading and B, while C, D and E
  elect a leader that replaces B's entries before B's old reply reaches
  A), A counts B but reaches two of five. A restart that loses a flushed
  write breaks the premise; the fence of section 7.5 keeps the argument
  whole where the restart can see the loss (below, "A restart that loses
  a flushed, acknowledged entry").
  This is how "a reply counts only against the request it answers" is
  kept, with no request numbers to age out, repeat or run out (round 1's
  numbered requests did all three, and were replaced).
- An append carries at most `batch` entries and `batch_bytes` bytes of
  payload, or a single entry of any size up to `max_entry`. `max_entry`
  is a cluster setting, the largest entry: no member proposes, sends or
  takes a larger one. A member opens only if its log takes entries that
  large (`log::Config::max_payload`, a setting) and retains none larger:
  `MemberError::EntryTooLarge` names the entry, its size and the limit
  asked for. Raising `max_entry` is always allowed; lowering it below an
  entry a member's log still retains is refused at that member's open,
  so a leader never holds an entry it may not send. Every member of a
  cluster must be given the same value; in part 1 that is the operator's
  duty, and nothing checks it. A follower given a lower value refuses a
  larger entry past its log's base with a refusal of its own
  (`AppendTooLarge`: the entry, its size and the follower's limit) and
  takes nothing of that append; an entry at or before its base is
  retired, is not taken anyway, and is never refused for its size, so a
  replay of an old append cannot block a follower that checkpointed the
  entry. The leader takes the refusal only for an entry it carried to
  that follower and the follower has not acknowledged (above). It then
  reports the follower blocked (`Core::blocked`), apart from behind
  (`Core::behind`, what it needs is retired), and sends it only empty
  heartbeats, which read nothing from the log, until the follower starts
  again with another limit or another leader leads. A follower whose log
  cannot take an append in one write flushes it in pieces before it
  acknowledges it, so a follower behind by large entries catches up.
- A leader flushes its own entries before it sends them: a member sends
  only durable entries, so the leader's copy counts as soon as it is
  sent.
- On a mismatch the follower names where to try next: before its run of
  entries of the mismatched term, never before what it knows is
  committed.
- Every member, the leader too, applies and publishes an entry only once
  it knows it is committed: the leader's working state is its published
  state. The store bounds a publication by the committed position its
  marker records, whatever it is asked, and applies committed entries in
  pieces of at most 64 entries or 4 MiB of payload, a single larger entry
  in a piece of its own.
- A leader serves (`Core::serving`) once its `empty` entry is committed and
  published: its state then holds everything committed before its term.
  It does not mean the state holds everything committed: a leader deposed
  without having heard yet still serves. A read that must see every
  committed change will need a round to a majority or a lease (section
  7.4), which are not built.
- A member's open replays as far as the committed position its marker
  recorded (section 6.7, step 4), keeps the term and vote `state`
  recorded (a single server starts a new term at each open instead), and
  writes no entry.
- Election timeouts are drawn from a stream seeded by the whole member
  id, the start count and a seed a server takes from the operating
  system's randomness once at its start (the simulator: from its seed),
  so that the core stays free of I/O. The timeout must be from 2 ticks to
  2^32, and the heartbeat from 1 tick to below the timeout: members could
  not draw different timeouts from a timeout of 1, and a larger one could
  overflow the draw.
- On a member, the single server's own appends and flushes, its
  checkpoints with restore points, dropping a restore point, freeing
  pages on demand and acknowledging incidents are refused. A member's
  checkpoint frees what it can as any checkpoint does.

**Repair, as built** (section 7.5). What a member's open does for each
way into repair that section names:

- A start that passed over a copy of `state`, or found the mark of an
  earlier start that did, and whose first walk of the log found no whole
  batch after the later of the marker and the checkpoint's entry
  (`LogError::LossNotRecorded`): the open records in `state` that the
  member is in repair with its required end not yet known, both slots
  flushed, while the mark is still set, and only then opens the log as
  `Log::open_settling` does, whose update settles the mark. A crash
  before the record leaves the mark, and the next start decides again
  from its own walk; a crash after it leaves the record. A single server
  records the same finding in its incident journal instead (section
  6.12); a member records no incident for it: the repair record says it,
  and a running member's incidents cannot be acknowledged.
- A log that ended at a place it could not read (`Opened::unreadable_end`),
  whatever `state` showed: the open records the same, both slots
  flushed, before it returns, so before the member answers anyone. The
  log keeps refusing appends. A crash before the record leaves the place
  for the next start to find, or to read. The sign is where the log ends
  as the open opens it: a place that failed to read in the first walk of
  a marked open, after a whole batch that settled the mark, and reads in
  the open's own walk, is read (section 7.5).
- A member that `state` records in repair opens fenced, whatever its
  open finds, with the required end the record holds, known or not: an
  open keeps a known required end as it is, whatever the marker or the
  log now say, and a sign it finds does not make a known end unknown
  again (the member acknowledged nothing since it was recorded).
- A log that does not hold, whole, every entry through the marker
  (`LogError::Damaged`), or no usable checkpoint: the open fails, as
  before, and the member does not run, which keeps it from voting or
  acknowledging as surely, but it does not come up in repair. Section 7.5
  puts such a member in repair with its required end at its marker, and
  does not say what its log is meanwhile: the log cannot be opened short
  of its marker, and section 6.12 says a member's log is never cut there.
  Coming up would need a member's own giving up of what does not check,
  which that rule would have to allow, or, with no checkpoint, a state
  copied from the leader (section 7.5, "State, as built"). Both are left open
  ([#1227](https://github.com/OpenMaker-Dev/openmaker/issues/1227)).
- No space to apply a committed entry: the member stops, and an open
  that cannot replay as far as its recorded committed position fails and
  says to free space, as before. It is not fenced: its log holds what it
  acknowledged.
- No valid copy of `state`: the member does not start (section 7.5).

Both signs give a required end "not yet known" (section 7.5), which
`state` records as a state of its own (server-storage-format.md 1.2). The
member's core (`Core::repair`) is fenced from that open on, until it
leaves repair:

- It casts no vote and grants no pre-vote: a grant promises the vote it
  would cast, and it casts none.
- It does not stand: its election timer runs out without a pre-vote.
  It never leads, so it never serves; `Core::serving` says no for a
  fenced member all the same.
- It takes a higher term from any message and records it before it
  answers, as any member does.
- It answers every append of its leader's term with `Fenced`, which
  repeats the append as a reply does (`echo`), and acknowledges nothing.
  It follows that leader, its timer restarted, as any follower. An append
  of an earlier term is refused as any member refuses one, which is no
  acknowledgement.

**Learning the required end** (section 7.5, the request and the answer).
A fenced member that takes an append of its leader's term and has no
answer of that term yet sends that leader `End`, which carries its term
and start count as every message does, and the index it asks about: none
while its required end is not yet known, otherwise the later of its
required end and its log's base. A leader answers a request of its own
term at once, whatever its state (`EndReply`, built by the member from its
store, `Action::SendEnd`): the start count the request carried, the index
of its last durable entry (`last`), and the index, term and hash of the
entry it holds at the index asked, at its base when that index is
retired, at its last durable entry when its log ends before it or nothing
was asked. The member takes an answer only while it is in repair, of its
own term once it has taken any higher one, from the leader it follows in
that term (so from the one leader of that term: it follows only the
member whose append of that term it took), naming its start count; any
other answer changes nothing, its term apart, which any message raises.
Of an answer it takes:

- when its required end is not yet known, or `last` is before it, `last`
  becomes its required end (`Action::RecordEnd`, both slots of `state`
  flushed), before anything else the answer leads to and before it stores
  anything from that leader. Nothing else changes a known required end:
  not a restart, not a marker it writes, not a checkpoint, not a cut, not
  a sign found at a later start (`state` refuses to make a known end
  unknown again);
- the entry it gives, when it is at or after the required end and the
  member holds an entry of the same index and term durable, is compared
  with that entry by its hash (`Action::Compare`): equal, the member's log
  through it is that leader's log, by the hash chain. A member whose entry
  of the same index and term has another hash stops with an error: the
  logs of honest members never differ so.

Only an answer whose entry the member compares counts as its term's
answer; it asks again with the next append it takes otherwise, at the
later of its required end and its log's base. The entry can be beyond
comparing three ways: its own checkpoint retired it since it asked (an
idle leader, which sends no entry, would otherwise leave a member that
holds its whole log in repair for good: `answer_past_own_checkpoint`,
section 12);
it lies past the member's durable log; or the member holds another term
there. In each the next request names a place the member holds or the
leader's entries reach it, and none loops: a request goes out at most once
per append taken, and in the last two the leader's appends bring the
evidence of the hash chain meanwhile.

An answer to a request of the member's start comes from a leader of a
term at least the one the request carried, since a leader steps down on a
higher term before it answers; the member's own rule, a term at least its
current one, is stricter, and costs at most another request.

**Storing while fenced** (OpenMaker's decision; section 7.5). Once its
required end is recorded the member takes its leader's appends as a
follower does: the consistency check, the cut of entries that differ from
the leader's and the cut past an unreadable end once the leader has
checked its last readable entry, under the follower's rules (never at or
before its committed position or its checkpoint's entry, and only with a
committed position heard from the leader since it started: the cut's own
record of that position gives it), the committed position the leader
gives within what it checked, and the publication of what is committed.
None of it lowers its required end. An entry past its largest is refused
with `AppendTooLarge`, which acknowledges nothing, and the leader reports
it blocked as any follower. It answers every other append with `Fenced`,
which then also says what the append's check found, as an append reply
would: the last entry checked, stored and durable, or where to try next.
It acknowledges nothing. Before its required end is known it takes
nothing of an append and answers `Fenced` with no finding.

The leader takes `Fenced` as any reply (below), and reports the member
(`Core::fenced`, beside `Core::behind` and `Core::blocked`) from its first
`Fenced` of a start until its first acknowledgement of that start: an
acknowledgement says the member left repair for the rest of that start,
so a `Fenced` of the same start that arrives after it is old and changes
nothing. A `Fenced` with no finding keeps the member on empty heartbeats,
which read nothing from the log. A `Fenced` with a finding moves the
entry the leader sends it next as an append reply would, probing and
replicating alike, against what the member said it holds (`held` in its
record of the member, which an acknowledgement sets too), and the leader
sends it entries as to any follower. None of it counts: not toward a
commit (only acknowledgements set `matched`), not as hearing from the
member, and a reported member not toward staying in office, however
recently it answered before (OpenMaker's decision): a leader stays in
office on the word of members that could elect another, so that one that
cannot reach such a majority gives way to one that can, and a fenced
member votes for no one and grants no pre-vote, so its answer says
nothing either way. Counted, it would keep in office a leader that cannot
commit and block the election that would let another commit: of five, two
fenced, a leader that heard only one member that may vote and the two
fenced ones would stay, unable to commit, while the member it could not
hear stood in vain, the other refusing its pre-vote for still hearing the
leader (the review by experiment's cut link). Not counted, that leader
steps down after an election timeout and the member that still heard it
is elected with the other two's votes. What it costs: a leader whose
majority is fenced steps down, and no leader can be elected after it, so
the cluster waits for an administrator, which is what section 7.5 says of
a majority fenced: the fenced members cannot recover without a leader in
office. With one member of three fenced the other two commit and the
fenced one recovers from their leader; with a majority fenced no leader
is in office (fenced members neither vote nor stand).

A member's start count rises when it restarts, and a leader that sees the
rise forgets what it held of the member (above); it keeps, until it next
sends the member an append, what it had sent before the rise
(`before_rise` in its record of the member). A `Fenced` that brings the
rise, or that arrives after another message of the same start brought it
and before the leader sent the member anything since, is tested against
that bound instead of what the leader sent since the rise: it reports the
member though it repeats an append sent before the restart. Its finding,
of a log before the restart's, moves nothing. Two rises with nothing sent
between keep the higher of the two bounds.

**Leaving** (section 7.5). The member's core leaves repair when its
required end `E` is known, its durable log reaches `E`, its log takes
appends, and its log through at least `E` is known to be the log of the
leader of its current term by the hash chain (`chain`). A log that ends
at a place it could not read takes none until its leader's check reaches
its last readable entry and the cut that gives the place up is made: a
member that left before would be elected with a log whose first entry of
its own, its `empty`, the log refuses (`unreadable_end_left_behind`,
section 12). What
it compared is kept across that cut, which is queued ahead of whatever
follows it, so the cut and its flush finish the repair without another
answer. The evidence of the hash chain: it appended, from that leader in that
term, an entry at or after `E` (the log takes an entry from a leader only
if the hash it computes over its own previous entry and the entry's
content is the hash the leader sent, which covers every entry before
it), or a check point of that leader's answer at or after `E` compared
equal, or a state that leader offered in that term, at or past `E`,
installed (section 7.5, "State, as built": the install sets the log's
base at the state's entry, a discarded log takes appends, and a copy is
dropped at a higher term, so a state of an earlier term's leader never
counts). A higher term discards that evidence (section 7.5); a restart does
too, since it is kept in memory only, and the member asks again. It then
clears the record (`Action::Leave`: `state` without the repair, both slots
flushed; the store refuses it unless its durable log reaches the recorded
required end), before its first vote or acknowledgement, which its
actions after the clearing carry: the append that completed its log is
answered with an acknowledgement. From then it answers as any follower,
and the leader's report ends at its first acknowledgement. A member whose
log no longer reaches the leader's base copies the leader's state once
its required end is recorded, and leaves on the install when the state
is at or past that end; the clearing then comes right after the install,
before anything else the member does.

**A restart that loses a flushed, acknowledged entry.** The leader keeps
counting a follower's acknowledgements across its restart until it hears
the new start count (above), so it can count a copy the restart lost. A
restart loses a flushed entry in one of two ways. Either the copy of
`state` that holds the marker advance over it is lost with it, damaged
or unreadable at the start, beside a log whose tail is cut, damaged or
ends at the older marker: the start passes over the copy and finds no
whole batch after the marker, a sign, and the member is fenced from that
open, before it answers anyone, and at every start after until it leaves
repair holding its leader's log through its required end. Or the device
reported both flushes done and holds neither the batch nor the advance,
both copies of `state` whole and agreeing with the shortened log: no
sign, the loss section 6.12 says cannot be found ("What is not found").
In the first case the count stands for what Raft counts, an
acknowledgement sent while the copy existed, and the fence keeps the
majority argument whole: a later leader needs the votes of a majority,
which meets every majority that acknowledged a committed entry in a
member that votes, and a member that lost its copy does not vote until
it holds again every entry committed with its acknowledgement (section
7.5, the required end), so the member met holds the entry. The cluster
simulator injects the first and never the second (section 12).

Not built yet, and what stands in for it:

- Checking an operation against the leader's working state before it is
  proposed (section 7.2). Until it is built, proposing is not offered
  outside `om-store`; an entry that cannot be applied would stop every
  member that learns it is committed
  ([#862](https://github.com/OpenMaker-Dev/openmaker/issues/862)).
- Coming up in repair with a damaged log (section 7.5). A member whose
  log does not hold every entry through its marker, or that has no usable
  checkpoint, does not come up in repair: its open fails (Repair, as
  built, above;
  [#1227](https://github.com/OpenMaker-Dev/openmaker/issues/1227)).
- Members (section 7.6). The members are a fixed set given when the
  cluster is made (`consensus::Config::members`); `Core::members` is
  where the latest `members` entry will take their place for elections,
  votes and counting. Nothing on disk records that a store is a member:
  `Member::open` opens it as one, and `Store::open` on a member's folder
  would apply entries that are not committed
  ([#850](https://github.com/OpenMaker-Dev/openmaker/issues/850)).
- Blobs in a copy of the leader's state (section 7.5, "State, as
  built"): `om-store` holds no blobs yet (section 8's container data is
  not in the store engine), so a state names none and a copy fetches
  none.
- Resuming a copy of the leader's state across a restart of the member
  (section 7.5, "State, as built"): the copy starts over
  ([#1901](https://github.com/OpenMaker-Dev/openmaker/issues/1901)).
- Keeping what a copy took when the leader's next offer is of a later
  state (section 7.5, "The pin"): the copy begins again, so under a
  leader that checkpoints at least once every 64 election timeouts a copy
  must complete within one pin, and a state larger than that allows is
  never copied
  ([#1913](https://github.com/OpenMaker-Dev/openmaker/issues/1913)).
- Dropping client connections when a member installs a state (section
  7.5): a duty of whatever runs the member, which nothing does yet.
- The transport between servers and sessions in the log (sections 7.3,
  7.4). The transport must keep at most one unanswered append per
  follower queued, a newer one replacing an older repetition, because the
  core sends a probed follower one more at every heartbeat and does not
  count them (part 2). What serves clients must ask `Core::serving`
  before it reads: `Member::view` is the member's own published state,
  for inspection and comparison, and gives it of a follower and of a
  member in repair too, which `Core::serving` answers no.

### 7.2 Who executes

Only the leader runs write operations. It runs them against its working
state (section 6.5), appends each one's effects, and the other servers
apply effects. A server that received a client's request sends the
operation to the leader, which checks it against its own working state:
the sending server's checks only save a round trip. A leader that loses
its place drops its working state back to its published state.

So the servers need not compute the same result from the same request,
which they could not promise across a rolling upgrade: calculation,
collation and index-key code may differ between versions, and clocks
differ. They only need to apply edits the same way (section 6.4).

### 7.3 Sessions, locks and notices

- **Sessions.** A session is named by its server, that server's start count
  (section 6.1) and its connection; within a start a server numbers its
  connections upward. A `session` entry opens it and one closes it; one
  that closes a session not open does nothing. A server writes a
  `session` entry when it starts, which closes every session of its
  earlier starts and records the start count as that server's highest;
  one that names no higher count does nothing. The state
  keeps, for each server, that count and the highest connection number
  opened in it. An entry that opens a session is applied only when it names
  that count and a higher connection number, so a delayed or repeated entry
  can never open a session again. When a server is lost, the leader closes
  its sessions after the time a silent session is kept (FileMaker Server
  drops a silent session after 125 s; that a lost transport counts as
  silence is inferred, network-protocol.md 6.3). Closing a session releases
  its locks and discards its groups (section 6.9). The leader checks that
  an operation's session is open in the same step in which it runs the
  operation, and refuses it otherwise. A server that learns its sessions
  were closed drops those connections. A client that reconnects is a new
  session.
- **Locks.** A lock belongs to a lock user as today (connection, session
  id and transaction, write-path.md 4.1) within a session as above, and
  lock counts are kept per lock; the store keeps each lock under its
  session and file, with its key, user and value as bytes it does not
  interpret, so that closing a session, or removing a file, releases
  them in the same entry (server-storage-format.md 5.3). Locks change
  only by entries, so every server holds the same lock table and a new
  leader starts with it. On a
  cluster a lock is granted when its entry is committed. A single server
  grants a lock when its entry is appended, without waiting for it to be
  durable, and views do not depend on it: if the server stops, every
  session ends, and the entry written at its next start releases their
  locks. This is the one exception to section 5's rule.
- **Notices.** A change entry carries the notices its operation raised:
  the path, the attention code, the session that caused it and whether
  that session is left out (write-path.md 6, schema-path.md 9). Each
  server delivers them, in entry order, to the connections registered with
  it (op63), applying each registration's mask as `writes::notify` does. A
  registration takes effect between two published entries: it receives
  the notices of every later entry, and what came before is in what the
  client reads. After a reconnect FileMaker Pro asks which of its cached
  items changed (op89, network-protocol.md 5.6.11).
- **Exactly once.** A session submits one operation at a time, each with
  the next sequence number, and the session table holds the last
  completed number and its reply. The leader runs the next number,
  answers the last number again with the recorded reply once its entry is
  committed, joins a request to one that is still waiting, and refuses
  anything older. A group completes its operation only by its last entry
  (section 6.9). So an operation a server sends again after a leader
  change is not run twice. This holds within a session. When a session is
  closed its recorded reply goes with it, and its client, whose
  connection is dropped, has the unknown outcome of section 2. A request
  FileMaker Pro repeats after it reconnects comes from a new session and
  is a new operation, as it is after a dropped connection on one server.

### 7.4 Clients

FileMaker's protocol has no redirect (network-protocol.md 8), and
FileMaker Pro recovers from a lost host by opening the file afresh
(network-protocol.md 6.3, from its code).

**One identity.** Every server of a cluster gives the same server name, id
and version string in its Connect reply, and a certificate valid for the
address clients dial. FileMaker Pro tells hosts apart by name and id
(network-protocol.md 8) and reopens a file only when its creation value
matches (6.3); that value is part of the file.

**Read barrier.** Before a server answers a request, it makes sure it has
published every entry that was committed when the request arrived. After
the request arrives, the leader confirms that it still leads by an
exchange with a majority of the members in force. Another server asks the
leader for its committed position, which the leader gives after such an
exchange, and waits until it has published through it. Requests waiting
at the same moment share one exchange. The view a request reads, or pages
through, is taken after the barrier and kept for the whole reply. So every
answer includes every change that was answered before its request
arrived, and a server cut off from the majority answers nothing. Two
requests in flight at once may be answered in either order. A download
continued over several requests, and a read-only SQL transaction, keep
the view of their first request on purpose; the guarantee is for that
first request. No clock is involved. On one server the barrier needs no
exchange: the server waits only until it has published what was committed
when the request arrived.

**Leader only.** Clients are served by the leader. Every other server
relays an incoming client connection to the leader unread, so a client may
dial any server, or one address in front of them. A leader change drops
every client, and each reconnects. This is the first mode built.

**Every server.** Each server takes clients, reads from its own views
behind the barrier, and sends write operations to the leader. It answers
an operation only after it has published the entry itself. Losing a
server then drops only that server's clients, and a leader change is a
pause in writes for the others.

### 7.5 Catching up, repair and comparison

**Entries.** A server that is behind gets entries from the leader's log.

**State.** When the log no longer reaches back far enough, or the server
is new, it copies a checkpoint the leader pins, and only from the leader
of the current term.

- The two walk the trees from the roots down, and a page is sent only
  when the receiver has no page with that hash at that place. The
  receiver checks the bytes of every page it keeps or receives against
  its hash, and writes index pages with its own page numbers, which the
  hash does not cover. Blobs the state names are fetched too.
- The copy is installed like a checkpoint: its pages and blobs are
  flushed and checked, then its superblock is written. Until that
  superblock, the receiver's old checkpoints stand.
- That superblock retires the receiver's older checkpoints. They hold
  the state the install replaces, and unless the receiver keeps its log,
  its log no longer leads from them to the installed entry. The
  receiver keeps its own later entries only when its log holds the
  installed entry with the same term and hash; otherwise it discards its
  log.
  Entries after the installed one follow from the leader.
- A server that is not in repair never installs a state older than the
  one it has published. After an install its marker is the installed
  entry, or a later entry of its own that it kept.
- A server that installs a state has skipped the entries before it, and
  their notices. It drops its client connections before it serves from
  the installed state; clients that reconnect ask what changed (op89).

**State, as built** (`om_store::consensus`, `om_store::copy`,
`PageFile::install`). Replication is OpenMaker's own design, so nothing
here is compared with FileMaker. Each choice the rules above leave open
is marked as OpenMaker's decision, with its reason.

- **Who needs a state.** A member needs one when the leader's log no
  longer holds the entry after its last one. The leader learns this as
  before: the member refuses its probe at the leader's log base (section
  7.1), and the leader reports it in `Core::behind`. Two kinds of member
  get there:
  - a follower;
  - a member in repair that stores the leader's entries. Its `Fenced`
    finding says the same thing. A member in repair whose required end
    is not yet recorded stores nothing, so it copies nothing either: it
    asks for its end first (OpenMaker's decision: an install counts
    toward leaving repair only against a recorded end).

  A new member is section 7.6's, not this.
- **Who asks.** The member cannot see for itself that the leader's log no
  longer reaches it, so the leader offers and the member asks (OpenMaker's
  decision). At each heartbeat to a member it reports behind, the leader
  sends `Body::StateOffer`, after that heartbeat's append. The offer
  gives:
  - the entry the state is at: its index, term and hash;
  - the tree format version and the number of trees;
  - the most pages the state can have: the pages in use in the leader's
    file when it pinned the state, whatever versions hold them, and at
    least one per tree (OpenMaker's decision: counting the pinned trees'
    own pages would read nearly every page of them, while the file's
    count costs nothing and never falls short);
  - the member's start count as the leader last heard it;
  - a copy number;
  - the digest of the state's table (OpenMaker's decision): SHA-256 over
    the state's entry (its index, term and hash), the tree format, the
    number of trees, and each row in order, its name's length, its name
    and its root's hash, which the leader computes from its pin. The
    member checks it as soon as it holds the whole table (below, "The
    walk").

  The member takes an offer only when all of these hold:
  - it comes from the leader the member follows in its current term;
  - it names the member's own start;
  - it is in a tree format the member reads;
  - its state is past the member's published entry;
  - its state lies at or before the highest committed position that
    leader has sent the member in its appends of this term (OpenMaker's
    decision: a check that the offer agrees with the offering leader's
    own appends. A leader offers only its checkpoint, an entry it has
    committed, and its heartbeat's append carries its committed position
    before the offer, so an honest offer always lies within it. The
    check catches a leader's own mistake, and an offer weighed against
    what another leader, or the same one in another term, has said. It
    does not stop a leader of the term that lies in its appends and its
    offer alike: an append that the member refuses but that claims a
    committed position of 10^12, then an offer at 10^12, is taken.
    Replication trusts the leader a majority elected, as Raft does
    (section 7.1, "Trust"));
  - in repair, the member has recorded its required end.

  As for `End`, any other offer changes nothing. So does a page answer
  that does not name the member's copy, its term, the leader's start and
  the copy number (OpenMaker's decision: a copy is named by all four, so
  that an answer of an earlier or a crossed copy changes nothing). A new offer that the member takes replaces its copy.
- **The pin.** For an offer, the leader pins its newest checkpoint
  (section 6.7; OpenMaker's decision: its log holds the entries after
  it, so the member catches up by entries once it has installed). While the pin holds:
  - the checkpoint's pages are neither reused nor retired, wherever the
    leader's own checkpoints go meanwhile; those go on as before;
  - the leader's log is retired no further than the pinned entry, so the
    entries after it are there once the copy is installed.

  A pin ends at the first of these:
  - the member's probe succeeds: the copy is installed, or the member
    reached the leader's log some other way;
  - the member's start count rises;
  - the leader leaves office, by a higher term or by stepping down;
  - the leader restarts, since pins live in memory;
  - no request for the copy arrives within two election timeouts;
  - the copy has been open for 64 election timeouts.

  The leader holds at most one pin per member, so no member, slow or
  hostile, holds the leader's space or log for more than 64 election
  timeouts at a time (OpenMaker's bounds). Once a pin has ended, the
  leader's next heartbeat to a member that is still behind offers a new
  copy, of its newest checkpoint then. When that is the state the member
  is copying (the same entry, hash, number of trees and digest), from the same
  leader and leader start, the member goes on with every row and page it
  took, under the new copy's number, and asks for nothing again
  (OpenMaker's decision: the same digest names the same table, so what it
  took is that state's, and a re-pin of the leader's newest checkpoint
  holds nothing a pin of an older one would not). An offer of the same
  entry with another digest is another state. Otherwise the member begins
  again from its own published state, and gives back what the copy took.
  Round 4 of #1896's review had a continued copy ask for its rows again
  from the first; a table that takes longer than a pin to give then never
  got past the rows its first pin took (the narrow re-check of round 4: at
  40,960 trees and a five-tick round trip, 160 answers of rows against a
  pin of 128). A row damaged on the way holds no later copy back: a row
  that breaks the order of the rows taken drops the copy, and so does the
  digest once the table is whole (below, "The walk"); the next offer
  begins again from the first row.

  What a copy needs, and the limit left. The member keeps one request
  outstanding. Its table of `T` trees takes `T / 256` answers; the pages
  go with the rows, at most `min(64, batch_bytes / 16 KiB)` an answer (at
  least one), and each level of a tree costs a round trip at least. So a
  copy of `P` pages takes about `max(T / 256, P / pages per answer)` round
  trips, plus one for each level. A copy of a checkpoint that does not
  move completes across any number of pins, each going on with all the
  last took. A leader that checkpoints at least once every 64 election
  timeouts, as one under writes does, offers another state after each
  pin, so there a copy must complete within one pin: a state that differs
  from the member's by more than about `64 × election timeout / round trip
  × pages per answer` pages, or whose table passes `64 × election timeout
  / round trip × 256` trees, is never copied from such a leader, and the
  member stays behind: about 82,000 pages (1.3 GB) with a 1 s election
  timeout, a 50 ms round trip and 1 MiB answers, and more trees than a
  page file holds
  ([#1913](https://github.com/OpenMaker-Dev/openmaker/issues/1913)). A
  change of leader, or of its term or start, drops the copy and the new
  leader's offer begins another, even of the same state, so a cluster
  whose leader changes more often than a copy takes never completes one
  ([#2303](https://github.com/OpenMaker-Dev/openmaker/issues/2303)); and a
  member's restart begins it again
  ([#1901](https://github.com/OpenMaker-Dev/openmaker/issues/1901)).
- **The walk.** The member asks for what it lacks (`Body::StateWant`):
  - the table of the state's trees, each tree's name with its root's
    hash;
  - pages by **place**. A place is a tree and the path from its root.
    Each step of the path is the page's position among its parent's
    references (`Page::references`): an index page's children, then its
    separators' overflow pages; a leaf's items' overflow pages. A path
    has at most 41 steps: 40 levels and an overflow page.

  The leader answers with `Body::StateGive`. It gives each page's region
  (server-storage-format.md 2.2), the bytes its hash covers, read from
  the pinned version by walking down from the root. Each page on the way
  is checked against the hash its parent holds. A place the pinned
  version does not have is not answered.

  The member compares each page the state names with its own page at the
  same place in its published state, which it pins for the copy
  (OpenMaker's decision: by place, it needs no index of its pages by
  hash; a page that moved is sent again, below):
  - **Same hash:** it keeps its page and the whole subtree under it. It
    reads every page of that subtree from the device and checks each
    against the hash its parent holds, and the page it keeps against what
    the state's parent says of it, as a received page is (OpenMaker's
    decision: a page on its disk may have been damaged since it was
    written; each is read once, before it is kept). A page that fails is asked for instead, and the pages
    under it are compared again.
  - **Another hash, or no page of its own there:** it asks for the page.

  For each page it receives, the member:
  - rebuilds the page with page numbers of its own, in the pointer array,
    which the hash does not cover;
  - checks the region as a read checks a page, with the read's own checks
    (`tree::Below`): format version, kind, counts and the order of its
    keys; a child one level below its parent, written by the entry its
    parent names, and never an empty leaf; an overflow page of the length
    its owner's stream gives, written no later than its owner;
  - checks its hash against the one its parent names;
  - writes it to a free page of its page file, held for the copy.

  The table is bound to the state by the offer's digest (OpenMaker's
  decision). A page is bound to its row's root hash by its parents'
  hashes, but a row's root hash that equals a root the member holds under
  that name is bound by nothing: the member keeps its own tree and asks
  for nothing of it, and the store tree accounts for trees by name, not
  by hash. Without the digest a row changed in flight to the member's own
  root of its name, or an answer of an earlier copy of another state
  taken under the copy's number, installed the member's own stale tree in
  the new state, past both checks of the install (the narrow re-check of
  #1896's round 4). So as soon as it holds every row, the member computes
  the digest over the offer's entry, format and count and the rows it
  took, and a digest other than the offer's drops the copy, what it took
  given back; the leader's next offer begins again from the first row.
  Before that, a row given for the position the member asks for next
  whose name does not sort after the rows it took drops the copy the same
  way: those rows, or that row, are not the offer's table. Passed over,
  the member asked for that position for ever, and never held the whole
  table to compare: a row's name changed on the way, still in order within
  its answer and past the next answer's first row, held a continued copy
  back across every pin (the re-check of #1896's round 6). The digest
  holds against a row or an answer changed, delayed, replayed or mixed
  from another copy on the way, from an honest leader. It does
  not hold against a leader that computes it over a wrong table or entry
  (section 7.1, "Trust"): the install's checks of the staged state do
  (below).

  The bounds on each message:
  - a request names at most 64 places;
  - an answer carries at most 64 pages, within the append's byte bound
    (`batch_bytes`, at least one page);
  - an answer carries at most 256 rows of the table.

  The member asks again for whatever is not answered within two
  heartbeats, so a lost message or a delay costs a repetition, not the
  copy. A page it has already received is not asked for again.

  What a copy may take on the member is bounded by the offer's page
  count (OpenMaker's decision: a leader's answers are input from the
  network):
  - Before it asks anything, the member sets aside the pages the copy
    needs even if it keeps every page it holds: the declared count less
    the pages in use in its own file, its page file grown for them if
    need be. A state that cannot fit is refused there, the page file as
    it was, and the leader's next offer is refused the same way. A
    growth whose allocation fails otherwise than for room, here or as the
    copy takes more pages, latches the page file's failure, and the store
    stops, as for any latched failure; it is not taken as a copy that
    could not go on, which would leave the member answering with a page
    file that refuses every write.
  - It asks for no more pages than the declared count. An index page
    that would take it past that ends the copy, which gives back
    everything it took.
  - Until the install, the copy holds in memory an entry for every page
    it asks for (its place and path, the hash its parent names, its
    number) and the page file's sets of the numbers it took and wrote:
    about 160 bytes a page by count, so the declared count bounds it too
    (measured below, under "What it costs"). On the leader a copy holds
    its pin, which keeps pages on disk, and the table of the state's
    trees.

  What this leaves: the count is the leader's word. A leader that lies
  can declare as many pages as the member's disk can just hold, and send
  index pages that name that many children, so that the member grows its
  page file that far before the copy ends; the file keeps its size, the
  pages free in it. A member trusts its leader with the entries it
  commits all the same.

  A restart of the member ends the copy and it starts over (OpenMaker's
  decision: resuming would need what the copy wrote to be recorded on
  disk). The copy's pages were never part of a version, and the map on
  disk counts them free.
- **The install** (`Store::install`) is like a checkpoint, in this order.
  Before step 0 the complete copy's staged state is read, from the table
  of trees the copy took and the pages it kept or wrote, and the install
  is refused, with nothing written, when:
  - the member has committed past the state's entry (OpenMaker's
    decision): it reaches that state by its own log. Installed, it kept
    its log, and every open after it replayed the committed entries past
    the state from the install's checkpoint, the older one retired, with
    no room the install had set aside for them: on a full disk the member
    opened before the install and never after it (the fourth review by
    experiment of #1896). The core never asks for such an install, so the
    store refuses it rather than budget for it: the core takes an offer
    only past its published entry, and a member publishes through its
    committed position in the step that records it (a publish that cannot
    apply an entry stops the member, and an open replays through that
    position or fails), so when the core installs, the committed position
    is at most the published entry, before the state's;
  - its store tree's own last entry applied (index, term and hash) is not
    the entry the offer named, or a state past entry 0 has no store tree
    (OpenMaker's decision: the offer's entry and the state's are fields
    the protocol relates, section 7.1, "Trust", and the install records
    the offer's as its log's base and the member's last entry. Unchecked,
    an offer whose entry's term was raised within its bounds, every page
    honest, made the member record a base of a later term than the
    state's, and a member that lacked a committed entry could then win a
    vote over one that held it: the fourth review by reading of #1896);
  - the table does not name exactly the trees its store tree accounts
    for: the store tree itself, a file's tree (`file:` and its id) for
    each file of its catalog, and a group's tree (`group:` and its id) for
    each open group (server-storage-format.md 5.3; OpenMaker's decision:
    pages are asked for by a tree's position in the table, so a row whose
    name was changed, its hash and every page honest, would install a
    tree under another name, and the store tree would name a file with no
    tree. The offer's digest holds against a table changed on the way;
    this check holds against a sender whose own table is wrong too, which
    its digest, computed over that table, agrees with);
  - its open groups' rows do not read, or the pages they hold together
    pass a 64-bit count (OpenMaker's decision: a count a state gives is
    not room the member has; added unchecked, two rows of `2^64 - 1` and 1
    pages overflowed after the older checkpoint was retired, and at every
    open after it. An open adds them with the same check, and a state on
    disk that holds such rows fails to open with an error);
  - the page file's own rules of the install do not hold: every page the
    copy took written, the table in order with roots the copy wrote or the
    member's own unchanged, the releases of pages the newest version holds
    once each (a refusal here is the store's own defect, and stops it, as
    it did after the record before);
  - the log is to be discarded and cannot be: the state is at the log's
    largest index, after which no segment can begin, or no number is left
    for that segment, or the disk has no room for it: the segment the
    discard begins is made here, its room allocated and flushed
    (OpenMaker's decision: unchecked, an offer at the largest index was
    installed, retired the older checkpoint, and then had its discard
    refused at the install and at every open; and a disk with room for
    the copy and less than one segment ran out after the older checkpoint
    was retired, and every open needed that segment again until the disk
    had room);
  - the page file cannot set aside the room those groups hold past what
    the member's own open groups hold now (the copy's pages set aside and
    not taken given back first), and keep free besides what the installed
    state and the open after it need: the install's checkpoint's meta
    stream for the new table, and the floor an open computes from the new
    table (OpenMaker's decision: measured against the table now, the
    install held its groups' room, succeeded, and left every open after it
    short of the new table's floor once its checkpoint had taken its own
    pages, the older checkpoint retired: the narrow re-check of #1896's
    round 4). A full disk refuses the install there, the page file as it
    was, and from the record on the groups' room only goes back. The
    leader's next offer is walked whole again and refused again while the
    disk stays full
    ([#2302](https://github.com/OpenMaker-Dev/openmaker/issues/2302)).

  A refused copy is dropped, what it took given back, and the member goes
  on as it was; the leader's next offer begins another. The checks run in
  this order: the member's committed position, then the staged state's
  entry, its table and its groups' rows, read before anything is written,
  so that those refusals leave the member's disk byte for byte as it was; then, the published state
  checkpointed first if pages of it wait in memory (as any checkpoint of
  it), the page file's rules, the log's discard and its segment, and the
  room, which may make the log's next segment (the log makes one ahead of
  need in its own course) and grows the page file only when it then holds
  all it needs. A member with that room on its disk installs, opens
  again on the installed state, replaying nothing past it (step 5 leaves
  its committed position at the installed entry), and takes a checkpoint
  of its own; one with less is refused and opens again on its old state
  (`store::tests::every_install_on_a_full_disk_is_refused_or_opens_again`,
  page by page across that room, for few large trees and 1,024 small
  ones, with a group open and without; and
  `store::tests::an_install_over_a_member_that_has_committed_past_its_state_is_refused`,
  page by page across a group's room, for a member that keeps its log,
  its committed position at its published entry or past the state). From
  the record on, nothing the install does can fail for a reason known
  before it: what remains is the device's (a write or flush that fails, a power
  loss, a new root that does not read back), and the open finishes the
  install by its record or clears it (below).
  0. The install takes the number of the checkpoint it will write, one
     no other checkpoint of its process is given, and is recorded in
     `state`, both slots flushed: that number, the state's entry, and
     whether the log is kept. It is kept when it holds the state's entry
     durable with the same term and hash, and discarded otherwise
     (OpenMaker's decision: the open after a crash must know that an
     install was under way, and what it decided, from a record, since
     the shape of the disk alone can be the same as a loss's; and the
     record must name what only the install writes, since a checkpoint
     the member takes itself at the same entry has the same index, term
     and hash).
  1. Every page of the copy is written and the file flushed. Each tree's
     new root is read back and checked.
  2. One unit at the state's entry gives the trees their new roots. Trees
     the state does not hold are dropped and new ones added. What the
     unit releases of the old trees, everything not kept, is freed as any
     release is.
  3. A checkpoint of that version, at the entry and under the number
     step 0 took, writes its meta stream and its superblock into the pair
     the newest checkpoint does not hold.
  4. The other pair is cleared. This retires the older checkpoint,
     whether the log is kept or discarded (OpenMaker's decision: an open
     must never come up on it):
     - with the log discarded, the log no longer leads from it to the
       installed entry. An open that fell back on it, the install's
       checkpoint damaged, would find a gap after it, and the only route
       left, accepting the gap as damage, would give up every entry from
       the older checkpoint on, committed ones among them;
     - with the log kept, the log does lead from it, and a fallback would
       replay to the same entry. It goes all the same: it holds the
       member's own state, which the install replaces. A member that
       copies because its own state is the one in doubt (below,
       "Comparison") holds the same entries as its leader, so it keeps its
       log, and a fallback on its older checkpoint would bring back the
       state found wrong. One rule for both also lets the open that
       finishes an install repeat the step without asking which it is.

     A write of this step that the device drops after reporting it done
     brings the older checkpoint back at the open after the next power
     loss, and nothing retires it then
     ([#2069](https://github.com/OpenMaker-Dev/openmaker/issues/2069)).

     The groups the installed state has open then hold the room for their
     later application, as at an open (section 6.9): what they hold past
     the old state's groups was set aside before step 0, and what the old
     state's held past theirs goes back now.
  5. The log, as the record says. Kept, it keeps what follows, and an
     update of `state` clears the record. Discarded:
     - the segment made before step 0 is begun after the installed entry;
     - one update of `state`, written to both slots, lists that segment
       alone, with the marker and the committed position at the installed
       entry, and clears the record;
     - then the old segment files are removed.
  6. The published entry becomes the installed one.

  Until the superblock of step 3, the old checkpoints stand and the
  copy's pages are free pages.

  The install is refused, before anything is written, while a batch of
  the log is open; while pages of the published version wait in memory
  unwritten, the store checkpoints the published state first
  (OpenMaker's decision: the log discards no batch it has not flushed,
  and the install's checkpoint writes only what its new trees reach).

  The open acts on the record, never on the shape of the disk
  (server-storage-format.md 6.8). With the newest checkpoint of the
  recorded number, the install took effect, and the open does every step
  the install had left, in its order. Step 4: the other pair cleared by
  the install's own code, whatever the page file's open wrote there (it
  writes the older checkpoint back into both slots while one still shows
  it, as a cut from step 3's first superblock copy to the end of step 4
  leaves them). Then step 5, as the record says. The record stays until
  step 5's update of `state`, and each try writes the same, so a crash at
  any call of that open leaves a disk the next open finishes the same way.
  With any other checkpoint the newest, the install never took effect:
  the open clears the record, in both slots, before it touches the log or
  takes any checkpoint, and comes up on the old state. A record is
  cleared when an install fails before its checkpoint, but one left in
  place would still never be obeyed: no checkpoint but the install's
  carries the number of a record that a copy of `state` an open can still
  read holds. No other checkpoint of the same process carries it; after
  a restart, the open clears a record it reads before any checkpoint, and
  has written over a copy it did not read before that (`State::open`),
  after which the member's own next checkpoint may carry the number,
  which nothing names any more. A record that keeps the
  log raises the committed position to the entry and is cleared before
  the open judges the log; neither a plan nor an acceptance of damage
  refuses it, which is what lets a log damaged after the crash be planned
  and accepted as any log is. Settling it first is a choice of order
  (OpenMaker's decision; settled after the log, the same disks open the
  same way): every route then judges the log with no record left, as it
  does without an install. A record that discards the log is finished by
  the plain open, which never reads that log, and a plan or acceptance of
  damage to it is refused, saying so.
  The discard settles a mark of a passed-over copy with no repair
  recorded: a log the record discards did not hold the state's entry with
  its hash, so nothing it held past that entry was ever committed, and
  the state holds everything committed through it. A newest checkpoint
  whose entry the log does not hold with no record is damage, as before
  state transfer: the open fails, and coming up in repair there is
  [#1227](https://github.com/OpenMaker-Dev/openmaker/issues/1227)'s.
- **One checkpoint after an install.** From an install until the
  member's next checkpoint of its own, the member holds one checkpoint,
  the install's, however the install ended: step 4 retired the older
  one, at the install or at the open that finished it. Damage to that
  checkpoint then leaves no route: the open fails with no checkpoint to
  fall back on, a plan of damage has none to plan from, and nothing is
  offered to give up. A store that never installed falls back on its
  older checkpoint and replays its log; this one cannot. A second
  checkpoint at the installed entry would not help: it would name the
  same pages. The member's next checkpoint of its own makes the
  install's its predecessor, and from then on it has a fallback again.
  The administrator removes such a member from its cluster and adds it
  again as a new server, which has acknowledged nothing (section 7.6; not
  built yet:
  [#850](https://github.com/OpenMaker-Dev/openmaker/issues/850)). A
  member with no usable checkpoint coming back by itself, in repair, by a
  copy of its leader's state, is
  [#1227](https://github.com/OpenMaker-Dev/openmaker/issues/1227)'s.
- **Never at or before the published entry.** A member never installs a
  state at or before its published entry, in repair too (OpenMaker's
  decision). A member whose next entry is at or before the leader's base
  has published less than that base, and the page file's versions only
  move on. After an install, the member's marker is the installed entry,
  or a later entry of its own that it kept. A copy is dropped the moment
  the member publishes anything past the entry it had published when the
  copy began: the copy is compared with that version, and the store
  installs it only over it, so from that publish on it can never be
  installed (OpenMaker's decision: drop it at once rather than refuse
  the install, which would stop the member). A member whose leader's
  probe succeeds after all, as after the open that finishes an install
  cut short, catches up by entries while a later offer's copy is still
  open, whether or not they reach the copy's state.
- **Blobs.** `om-store` holds no blobs yet: section 8's container data is
  not in the store engine. A state names no blobs, and a copy fetches
  none.
- **After an install.** Before it serves from an installed state, a
  server drops its client connections, and clients that reconnect ask
  what changed (op89). That is a duty of whatever runs the member
  (`consensus::Member`). It is not built here, since `om-server` does not
  use the member yet.
- **What it costs.** Measured between two simulated disks held in memory,
  so without a device's latency (`store::tests::copy_cost` with
  `OM_COPY_MB=310`, release build). The leader's state is 20,566 pages
  of trees, 321 MB; its offer declares 21,068 pages.
  - To a member with nothing in common: 20,566 pages, 308 MB of
    regions, in 324 answers of up to 1 MB. The walk took 4.0 s and the
    install 0.6 s. Before the install the copy held about 3.3 MB of
    memory on the member by count (163 bytes a page received).
  - To a member that holds the state from before its last 2% of entries
    (198 changes of eight values each, spread over the whole key range):
    492 pages, 7 MB, in 11 answers, with 19,645 places kept. The walk
    took 1.0 s, reading and checking every kept page included, and the
    install 0.2 s. The copy held about 1.5 MB, most of it the places
    kept.
  - On the leader a copy held 267 bytes of memory, and its pin: while
    the leader changes 2% more of the state the same way and checkpoints
    twice, the pin keeps 499 pages, 7.8 MB, that the changes released.
    Without the pin they are free.
- **A page that moved.** The walk compares by place, so a page that a
  change moved to another place, under a split or a join, is sent again
  though the member holds it.

**In repair.** A server that cannot produce what it confirmed - its log
does not hold every entry through its marker, neither checkpoint on disk
can be used, or it has no space to apply a committed entry - is in repair.
So is one that may have lost what it confirmed without its marker showing
it.

- **The required end.** Before anything else it records in `state`,
  flushed, that it is in repair and its **required end**: the marker's
  index as it was when it entered repair. The marker is outside the log,
  so the required end is known however much of the log is gone. The next
  point is the case in which the marker itself cannot be trusted.
- **May have lost what it acknowledged.** The marker can be one advance
  behind what a server confirmed when a copy of `state` was damaged or
  could not be read at a start (section 6.1). The log's tail normally
  makes up for it: a whole batch after the marker is kept and the marker
  moved over it (section 6.7, step 3). A server is in repair when it
  cannot rule out that this failed:
  - a start passed over a copy of `state`, or found the mark of an
    earlier start that did (section 6.1), and the log held no whole batch
    after the marker: its tail was cut as damaged or incomplete, or it
    ended at the marker;
  - or the log ended at a place it could not read (section 6.3),
    whatever `state` showed.

  Neither sign says that an entry was lost. A crash that tears a write of
  `state` which covers no new batch (a term, a vote, a start count, a
  committed position recorded alone) can leave a damaged copy beside a
  log that ends at the marker, with nothing lost.
  So does damage to the older of the two copies, and so can an earlier
  start's cut tail whose bytes are still in the segment. A place that
  cannot be read may be one where nothing was written. The server cannot
  tell these from a lost advance whose batch is damaged, gone, or reads
  as never written, so it is fenced in all of them. That costs
  availability, never an entry: one fenced server of three recovers from
  the other two without anyone's help when they can reach each other and
  it, and with two of three fenced the cluster waits for an
  administrator.

  A batch that was flushed and is gone without a trace, with both copies
  of `state` whole and agreeing with the shortened log, shows no sign.
  That is the loss section 6.12 says cannot be found.

  The marker of such a server does not give its required end. A server
  is fenced, as below, from the open that finds a sign, and what must
  outlast a crash differs for the two. A passed-over copy would leave no
  trace once the copies are whole again, so its mark in `state` is
  durable before the open changes anything in the log (section 6.1), and
  every later start honors it. A place that cannot be read is still
  there for the next start to find; if a crash comes before the record
  below is durable and the place then reads, that start judges the log
  as it reads it, and nothing was passed over unseen. The sign is where
  the log ends as the start opens it. A start whose copy was passed over
  first walks the log writing nothing, to decide whether it must record
  a possible loss; a place that failed to read in that walk and reads in
  the walk the open then makes is read, and is no sign. Nor can that
  walk's failure hide what the server acknowledged: when it came after a
  whole batch after the marker, that batch makes up for the one advance a
  passed-over copy can lose, and nothing past it was acknowledged; when
  it came before one, no whole batch was found, and the server is in
  repair anyway. The
  update of `state` that removes the mark is the one that settles it: it
  moves the marker over a whole batch the log held, or records the server
  in repair with its required end not yet known. A log that ended at a
  place it could not read is recorded the same way before the server
  answers any other server. "Not yet known" is a state of its own, not an
  index. A server so recorded sends the leader a request
  that carries its start count. It takes an answer only from a leader of
  a term at least its own, given to that request: the last entry of the
  leader's durable log at the answer (a leader sends only durable
  entries, section 7.1). It records that as its required end before it
  stores anything from the leader. The answer follows this start, so
  whatever this server acknowledged in an earlier start and that was
  committed before that leader's term, or by that leader, is in that log:
  a leader's log holds every such entry, and this server, fenced since
  the start, gave no vote that could elect one that does not. The answer
  proves no more than that. An entry committed later, or by a leader of
  a higher term that neither of the two has heard of yet, is protected by
  the servers that acknowledged it to that leader, not by this one. What
  this server acknowledged and was never committed needs no protection,
  so the end can lie before entries it once acknowledged. An answer to a
  request of an earlier start proves nothing of what this server
  acknowledged after it: it may have left repair, acknowledged entries
  and lost them again since.
- **Nothing the server does lowers it.** Installing a checkpoint,
  discarding or replacing its log, a restart, a sign found at a later
  start, and any marker written while in repair leave the required end as
  it is. Only a leader can replace it. The log of the leader a server
  recovers from can end before the required end, when the entries up to
  it were never committed and that leader does not have them: the server
  would wait for an index that may never come. It then takes as its
  required end the last entry of that leader's log, given in answer to a
  request that carried its start count, by a leader of a term at least
  its own, by the argument above. So the server asks every leader it
  follows while in repair, and an answer replaces the required end only
  when the leader's log ends before it. A server that learns of a higher
  term while it recovers records that term first and begins again with
  that term's leader: what it had checked against the earlier one no
  longer counts toward leaving. That is OpenMaker's conservative choice,
  stricter than safety needs: every acknowledgement the server gave in an
  earlier start was in a term at most the one it held, so an entry
  committed with it is in both leaders' logs at the same index, at or
  before the later leader's last entry, which its end then is at most,
  and the server already holds the earlier leader's log there. Checking
  again against the later leader costs a round trip at most; the schedule
  across two leaders of section 12 holds the rule.
- **The term it records.** That argument needs the server's term never
  to go back: a term it held back would let it take an answer of a leader
  whose term is below one it acknowledged in, or leave against a leader
  that is no longer the current term's. A term, and a vote, recorded
  alone are written to both slots of `state`, each flushed, before they
  count (section 6.1), so a copy damaged or unreadable at a later start
  never loses one; only a marker advance is written to one slot, and it
  changes nothing but the marker.
- **Fenced.** It casts no vote, grants no pre-vote, does not stand for
  election, acknowledges no entry and serves no client, across restarts.
  A pre-vote grant promises the vote the server would cast (section 7.1),
  and a fenced server casts none: granting it would only let a candidate
  stand, raising the term, on a vote it cannot have. It takes a higher
  term from any message and records it before it answers, as every server
  does, so that it holds back no term and leaves repair against the leader
  of the term it is in. It stores nothing from a leader until it has
  recorded its required end. From then on it stores the leader's entries
  as a follower does, cutting what differs under the follower's rules of
  section 7.1, without acknowledging them (OpenMaker's decision), which
  is safe: an entry it holds counts for nothing, no vote and no
  acknowledgement, until it leaves, and leaving checks every entry against
  the leader's log by the hash chain. It answers its leader's appends with
  an answer of its own that says it is in repair (section 7.1, `Fenced`),
  so that the leader can report it to whatever runs the cluster, and, once
  it stores, what the append's check found, so that the leader sends it
  what it lacks. The leader counts that answer for nothing: not as an
  acknowledgement, not toward a commit, not as hearing from the server.
- **Leaving.** It clears the record only when it holds a usable state
  and, durable, the log of the current term's leader through at least the
  required end, each entry checked by the hash chain against what the
  leader holds; a state installed from that leader at or past the
  required end counts for the entries it covers. The check is made
  against the leader of the term the server is in when it leaves, not
  the one that gave the required end. Whatever was committed with its
  acknowledgement before that leader's term, or by that leader, is in
  that leader's log, so it then holds what its vote must protect; what a
  leader of a higher term has committed since is protected by that
  leader's own majority. The hash chain is checked one of two ways
  (OpenMaker's decision): the server takes, from that leader in its term,
  an entry at or after the required end, which its log appends only if
  the hash it computes over its own previous entry and the entry matches
  the leader's, a hash that covers every entry before it; or the leader's
  answer gives its entry at an index at or after the required end, with
  its hash, and the server's entry there has the same. A log that takes
  no append, one that ends at a place it could not read until its
  leader's cut gives the place up, is not a usable log to leave with,
  whatever it holds: elected, the server could not write its first entry.
  The clearing is an update of `state`, both slots flushed, before the
  server's first vote or acknowledgement.
- **No valid `state`.** A server without a valid copy of `state` does not
  know its required end, and no evidence on its own disk can establish
  it. It does not start. It comes back only when an administrator removes
  it from the cluster and adds it again as a new server, which has
  acknowledged nothing.

A cluster with a majority in repair waits for an administrator, as a
single server does.

**Page repair.** A page whose bytes do not match the hash its parent
holds is damaged on this server. It is fetched from another server by its
place in the tree and checked the same way. Damage is found by
recomputing hashes from bytes, on reads and by the background job
(section 6.12), never by comparing stored hashes, which a damaged page
leaves unchanged.

**Comparison.** The leader writes a `mark` entry from time to time. Each
full server computes, at that entry, the root hash of every file's tree
and of the state's own tree, and reports them. Maps of free pages are not
compared. A server whose hashes differ first checks its own pages and
repairs any that are damaged. If its pages are sound, the difference is a
defect, and the hashes alone do not say which copy is right:

- servers in a majority that agree keep serving. A server outside it
  stops serving, keeps its files for inspection, raises an alert and is in
  repair. If it is the leader it steps down first. It copies the state
  from the leader, which is then a server of the majority;
- with no majority for either result, as between two full servers, the
  files concerned are closed on all of them until an administrator
  chooses a copy.

### 7.6 Members and witnesses

Servers are added and removed one at a time by a `members` entry, each
committed before the next, from the Admin Console or the command line. A
new server first follows without a vote, and is given its vote by a second
entry once it has caught up. A server uses the latest `members` entry in
its log from the moment it is appended, for elections and for counting a
majority.

A **witness** is a member that keeps the log and the blobs its entries
name, and votes. It holds no trees and serves no clients, so two full
servers and a witness survive the loss of any one of them.

- A witness applies `members` entries and nothing else. It keeps, flushed,
  the members in force and the index, term and hash of the entry before
  the first one it still holds.
- It can win an election, by the ordinary rules, when it holds entries the
  remaining full server lacks. As leader it runs no operation and answers
  no client. It writes its `empty` entry, sends the full server what it
  lacks, and hands leadership to it (Raft's leadership transfer) once
  that server has every entry durable. Clients wait meanwhile.
- For a witness, committing its `empty` entry is all that section 7.1
  asks of a new leader: it has no state to publish.
- It discards an entry, and the blobs only that entry names, once the
  entry is committed and every full member has it durable.
- A witness too far behind for the log gets, from the leader, the index,
  term and hash of a committed entry and the members in force there, and
  the entries after it.

## 8. Container data

A large value is a node with a header child and pieces of 1,000 bytes
(file-format.md 3.6). The store moves such a node out of the tree into
`blobs/`, named by the SHA-256 of its content, when it is larger than a
threshold and has exactly that layout. The tree keeps a reference with the
length and the header, and a view shows the node's children as they were.
A value with any other layout stays in the tree. Export writes the pieces
back.

- **Before the entry.** A blob is written and flushed, its folder is
  flushed, and it is read back against its hash, before the entry that
  names it is appended. A server acknowledges an entry only when it holds
  every blob the entry names in that way; blobs travel beside the log,
  not in it.
- **Counted in the state.** Identical content is stored once across files,
  clones and versions, and the state counts the references to it.
- **Checked when read.** A reference holds the blob's hash and a hash of
  each part of it. Every part is checked as it is served or exported, the
  background job (section 6.12) reads every blob and kept original image,
  and a part that fails is fetched from another server or fails the read.
- **Removed late.** A blob is removed only at a checkpoint, and only when
  no kept checkpoint, clone, kept entry, open group, open view, state copy
  or operation in progress names it. Operations register a blob in a
  table of blobs in use before they rely on it, and the collector removes
  only what that table does not hold, under the same lock.

**Container files beside the `.fmp12`.** A field with external storage
keeps its data in files in a folder beside the file, and the tree holds
references to them ([containers.md](re/containers.md) 3.4 and 8). They are
part of the hosted file. Import takes the folder's files into `blobs/` and
records each one's path in the file's state, as of the same entry as the
tree. Export and backups write them back where FileMaker Server puts them
(admin-console.md, "Backups"). The store does not interpret them;
serving them to clients is
[#21](https://github.com/OpenMaker-Dev/openmaker/issues/21).

## 9. Design history, analysis and deploys

These are commands (AGENTS.md rule 3) in `om-author`'s catalog. The Admin
Console, the CLI and MCP tools call the same operations.

**Objects and revisions.** A design object is a member `[cat, 5, id]` of
a Design catalog (section 4), decoded by OpenMaker or not: a table, a
table occurrence, a relationship, a field, a layout, a theme, a custom
function, a script, a privilege set, an extended privilege, a font, a
file library item, a data source, a value list, a base directory, a
custom menu set or a custom menu; and each Design catalog as a whole
(`om_hbam::design_paths::objects`). A member is identified by its kind
and its key (and a field by its table's key), a catalog by its kind (and
a field catalog by its table). For edits, a member object is its member
and the entries its catalog's index keeps for it of what a tool shows (a
script's cached name and flags, with the full-access badge Script
Workspace shows, scripts.md), and a catalog object is its index. An
emptied member, a deletion, is no object.

An object has two revisions. Its **edit token** (`Object::edit_token`)
is the `sha256:` of its whole member or index, stored passwords
included, without modification stamps: what `om-author` reports and the
host checks to guard an edit ([authoring.md](authoring.md),
"Revisions"), exchanged only between a client that holds the member and
the host. Its **design revision** (`Checked::design_revision`) is the
revision history, comparisons, the text form and a mirror show and keep:
the SHA-256 of its Design pieces alone.

Design revisions and comparisons are given only for the objects of a
checked inventory (`om_hbam::design_paths::inventory`), the one way to
them. Before anything is read from an object, it checks that the sibling
keys on the way to and within each design catalog are in order and
unique, as a file's are; that every key under a design catalog's member
list has the shape its catalog's spec gives (a font's two bytes, a base
directory's four, a serial key elsewhere), a member object's and a
member's with no children alike, whose key is in its catalog's object;
that no two objects of one kind (and table) report one id; that no key
on the way to a design catalog, or at its first level (its index `01`
and member list `05`), is one the decoders, which look these keys up by
number, could take for a key the design reading spells otherwise (`00
11` for the scripts' `11`, `00 80 01` for table `80 01`), whether that
key is there too or not; and that no member is one the decoders could
read differently: a key of more than
one byte that reads by number as one they look up (a script's step list
`04` and step data `05`; a layout's attribute records `05`, object store
`07` and table view `0d`; the table view's records `05`; a button's step
data `11` in an attribute record of either), so that where its step data
is would be in doubt. A tree that fails is refused as a whole, naming the
kind, the table and, when the key has its specified shape, the id; never
a key's bytes.

For design revisions and comparisons a member object is its member, a
member with children, and a catalog object is everything in its catalog
that is in no member object: the catalog's own value, its index with
every entry (its members' entries too), any branch beside the index and
the members, the member list's own value, and the members with no
children. Every catalog has one. No index entry ever moves between
objects; a member that gains its first child or loses its last becomes,
or stops being, an object, and its own node and value pass between it
and its catalog. The cost: a script's cached name is an entry of its
catalog's index, so renaming a script changes the script and its
catalog. An object's pieces are each node's being there and each node's
own value, as the tree holds them, and each piece's group is decided by
its own path, never by what lies below or beside it:

- **Step data** is one opaque piece of a group of its own, with everything
  below it: a script's `[11, 5, S, 05]`, a button's `[4, 5, L, 05, O,
  11]`, and [I] the same place in a layout's table view `[4, 5, L, 0d, 05,
  O, 11]`, which keeps a layout's own structure (layout-model.md 10.14; no
  starter file holds one). Each key of these places but the member's and
  `O` is matched by number, as the decoders look it up (a key of 1 to 8
  bytes read big-endian, so `[00 05]` is `05`): the script's `05`; the
  layout's `05` and `11`; the table view's `0d`, `05` and `11`. A key any
  decoder could read as the place is so step data, never Design, even
  where the inventory would not refuse it. Nothing looks inside it: which
  of its bytes are a stored password depends on the step, and two rounds
  of review showed that no reading of it below the decoders could be
  trusted. So an object holding step data has no design revision: every
  script, and every layout with a button that has step data. These are the
  places the specs name for a step's stored credentials; the comparison
  does not claim that no other key of a design catalog holds one (section
  4, "What the rules cannot see").
- Design, Data and Derived by the path rules of section 4; a node above
  the rules (a member, an index, a catalog) is there as Design, the
  object's shape, and its own value, which no rule names, is not
  identified.
- A key no rule names, with everything below it, is **not identified**.

The tree is written as it is held: a value the file keeps in pieces
(file-format.md 3.6) is its header and its pieces, never joined, so one
piece's encoding never depends on its siblings. Read from disk, a value
has one stored form, so equal content compares equal. A tree in memory
that holds inline a value the file would store in pieces has another
design revision than the file written from it, and compares as
different; the history will bring such a tree to the stored form first
([#777](https://github.com/OpenMaker-Dev/openmaker/issues/777)). Edit
tokens, which join values in pieces, differ from design revisions in
this. Modification stamps are left out at exactly two places, where
schema-path.md 8 places them: the direct stamp keys of a member object's
own node and of a catalog's index, each with everything below it,
whatever its shape: decided by its key alone. The cost: content below a
stamp key at those two places is not compared, which a file FileMaker
wrote never has (8.1: a stamp is a key string or text, a leaf or a value
in pieces). A stamp still counts as a member's child, so a member whose
only child is a stamp is an object. A stamp-shaped key anywhere else is a
piece like any other. The design revision is built by walking the object
and adding its Design pieces, in the edit token's general form (segments,
values and child counts, framed, without list flags), each node written
with only its children that lead to Design pieces, so that no value,
length, count or being there of another group reaches it; a difference
only in whether a node is stored as a list is no difference. The hashed
bytes start with eight `ff` bytes, which no edit token's input can start
with (they would be a segment length of 2^64 - 1), then the form's
version, 1: a design revision is comparable only with one of the same
version. Its text is `design-sha256:` and 64 hex digits, which no command
takes as an edit token.

An object has **no design revision** when it holds step data or a piece
that is not identified. Neither is ever hashed into one. In FileMaker Pro
26's 66 starter files 6,138 of 7,091 objects have a design revision;
every script, 220 of 418 layouts (those with a button that has step
data), and every font and custom menu have none, the fonts and custom
menus for a key no spec explains (file-format.md 3.7,
[#765](https://github.com/OpenMaker-Dev/openmaker/issues/765)). Giving
objects with step data a design revision needs step data identified
exactly, per step
([#775](https://github.com/OpenMaker-Dev/openmaker/issues/775)). Derived
paths are recomputed by whoever writes the paths they come from, a deploy
too: a privilege set's checksum covers the file's creation stamp, so one
copied from another file would fail FileMaker's check at open
(session-identity.md 4.4).

**Comparison.** `compare_designs` (`om_hbam::design_paths::compare_files`,
an `om-author` command) compares the designs of two files on this
computer, a source and a target, with or without a base. Each file is
read whole and every slot decoded, as the file reader reads files; only
its design catalogs are kept in the tree, so a comparison holds each file
in memory once and the tree of its design catalogs, several times their
stored size. The inventories of all its inputs are checked first;
nothing of any input is classified, named or hashed until every one has
passed.

Objects are then matched. With a base, by kind and id when the base has
the object too; two new objects that share an id are listed as new on
each side. Without a base, two objects of one kind and id are matched
when their names, decoded on both sides, are equal byte for byte, or
when neither has a name and every group of their pieces is equal. That
match of unnamed objects by equal content is no proof that they share a
history, and a deploy must not rely on it. A field (and a field catalog)
is matched only when its table is, by the same test: a field whose id and
name agree, under a table that is not matched, is a possible match by
id, and with a base it is listed in each file as only there. Every
object matched with none is listed once, in the file it is in; among
them, one agreeing with another in id alone is listed as a possible
match, and without a base so is one agreeing in name alone (up to 8 per
source object, the rest counted). A possible match is never matched.

Every matched object is compared by its pieces group by group inside the
process: each group's projection is hashed there and compared, and none
of these hashes but the design revision is given out. A comparison
reports which parts differ: Design, step data, unidentified pieces, Data,
Derived, or none (the same; modification stamps may differ). With a base
each side is also compared with the base, and a side changed an object
when its Design, its step data or its unidentified pieces differ from the
base's: a serial number taken or a checksum over the file's creation
stamp is no change. Both sides changing an object is a conflict only when
the two still differ in one of those; the same change made on both sides,
with a serial number taken on one, is no conflict. A comparison reports
kinds, ids, names (only where the name is Design throughout), these parts
and design revisions; never an edit token, a hash covering other content,
or any content. In the starter files 143 relationships, 528 file library
items and 66 custom menu sets have no name.

Where the comparison differs from what a deploy (below) will need: it
matches unnamed objects without a base by equal content, which a deploy
must not take for identity; it does not class a difference by what every
record must do; it holds no source as of a point in time; it gives step
data no reading, where a deploy will need to keep the target's stored
credentials while taking the source's other changes; and it writes trees
as held, where a deploy taking a source held in memory will need it in
the stored form first.

**History.** The entry that changes a Design or Access path also writes,
into the file's state, an event: the entry, the time, the account, the
operation and each object's design revision before and after (for an
object without one, that it changed, by its content). Each revision's
content is kept once, by its hash; two events that reach the same content
stay two events. History is part of the state, so it does not depend on
how long the log is kept. That covers deploys, `om-author` edits and a
developer's edits from FileMaker Pro alike. For Access paths only the fact
of the change is kept, never account content. History answers: what
changed between two points, who last changed an object, and an object's
content at any revision.

**Text form.** One text file per object: readable text where OpenMaker
decodes the object (scripts in the form `get_script` returns), the rest as
hex under its path, stamps left out. Text must read back to the same
revision; an object for which it does not is written as hex only. Access
paths and Data paths inside a member are never written. Secret paths are
never written either. The text form is
for diffs, review and an optional mirror that writes each revision into a
folder for git. The store's history is the master copy, since live edits
arrive there.

**Analysis.** From the decoded references between objects, for any
revision: where an object is used, references whose target was not found,
objects no reference was found for, references made by name at run time (scripts run by name,
ExecuteSQL text, `Evaluate`), script call chains, and a security review
(accounts without a password, scripts that run with full access). For a
file's current design, `om-author`'s `find_uses`, `broken_references`,
`unused_objects` and `script_calls` exist ([authoring.md](authoring.md),
"Design analysis"); every result lists the references made by name at run
time and the places not read. They build the reference graph with
`om_data::design_refs` from the catalogs as a key tree holds them, so the
store can build it for a revision. Analysis of a past revision and the
security review are not built yet.

**Deploy.** Bringing selected design changes from a source into a hosted
file without closing it:

1. **Source and base.** The source is an uploaded `.fmp12`, another file
   in the store, or a revision of the text form; it is held as it is from
   preview to apply. The **base** is the target's state the source was
   made from: the export or clone it started as, which the store recorded,
   or one the administrator names.
2. **Identity.** With a base, an object of the source is the target's
   object of the same kind with the same id when the base has that object
   too, and an object absent from the base is new in the source. Two
   environments can give the same id to unrelated new objects: a new
   object whose id the target has used for another object is given a new
   id, with every reference to it rewritten, when OpenMaker decodes every
   place that can refer to it. Otherwise it is refused. Without a base,
   an object of the source is the target's only when kind, id and name all
   agree; one that agrees in id or in name alone is shown to the
   administrator, who says which it is, and is never matched
   automatically.
3. **Differences** are found against the base: changed in the source,
   changed in the target, or changed in both, which is a conflict the
   administrator settles per object when the two still differ. Without a
   base every difference is shown as one. Putting an object back to an earlier revision is a
   change like any other. Each difference is classed: a member replaced; a
   table's fields changed; or a change every record must follow (a field's
   type, a stored calculation, an index, a deleted field), which runs as a
   group (section 6.9).
4. **Selection.** The administrator selects. The selection is widened by
   what it needs and refused if it would leave a reference broken. Access
   paths are never deployed. A member is written path by path: its Design
   paths from the source, its Data paths kept from the target (a serial
   field keeps its next value). Stored credentials of the target are kept
   unless the administrator chooses otherwise. A member holding a path
   that is in no
   group is not deployed over an existing one. A changed privilege set is
   shown with the accounts it affects, and one that accounts use cannot be
   deleted.
5. **Apply** is one write operation, in a sequence of OpenMaker's own, as
   the authoring extension's edits are today (authoring.md, "How writes
   reach the file"). It does not replay FileMaker Pro's requests. For each
   kind of object it takes, all at once, the locks FileMaker Pro holds
   while it saves that kind - Manage Database's for tables, fields,
   occurrences and relationships (schema-path.md 4), the Script
   Workspace's for scripts ([scripts.md](re/scripts.md), "Saving scripts
   to a host") - and fails with their errors when a client holds one.
   Under those locks it checks again everything the preview relied on:
   each target object's revision, the references the selection needs, and
   the accounts bound to its privilege sets. It fails with a conflict if
   any changed. It writes the members and catalog indexes with new
   modification stamps (schema-path.md 8) in one entry, and raises the
   notices FileMaker's releases of those locks raise (schema-path.md 9). A
   kind whose locks and notices have no spec in `docs/re/` is not deployed
   until it has one.

That clients fetch a catalog again on its notice is inferred from
FileMaker Pro's code (schema-path.md 9), and whether a deploy looks to
FileMaker Pro like a developer's live edit is unmeasured (section 14).

**Environments.** A development or test copy of a hosted file is a clone
(section 6.8) under another name. Design moves between environments by
deploy; data and accounts stay where they are.

## 10. SQL

One executor serves FileMaker Pro's finds (op86, `om-query`) and SQL
(`om-sql`). Both read a view and use the file's own indexes.

- **Comparison follows the dialect.** FileMaker's SQL compares text
  exactly and case-sensitively, in UTF-16 code unit order, whatever the
  field's index language ([execute-sql.md](re/execute-sql.md) 6.1), where
  a find matches by the index's language. An index is used only when the
  rows it gives are certain to include every row the SQL comparison
  accepts, as for equality; each is then checked again with the SQL
  comparison (execute-sql.md 10.1, inferred there). An index's order is
  not SQL's, so a range comparison scans.
- **Two dialects, one planner.** FileMaker's SQL for `ExecuteSQL`, and a
  Postgres-compatible dialect for the endpoint below, because clients of
  that protocol send Postgres syntax. Both use sections 5 and 6 of
  execute-sql.md for types, nulls, comparison and order, so one statement
  gives the same rows in either.
- **Endpoint.** The Postgres wire protocol over TLS on its own port, off
  by default. The database is a hosted file. Sign-in is with the file's
  accounts, needs the `fmxdbc` extended privilege, and the account's
  privilege set applies: record access formulas and per-field access.
  Enough of the Postgres system catalogs is answered for common clients
  and drivers. A global field has the value a new session sees.
- **Types.** A FileMaker field holds whatever was typed. A typed column
  gives the value when it parses as the field's type and null when it does
  not; the stored text is always available as text.
- **Reads.** A statement, or a read-only transaction, runs on one view, on
  any server, behind the read barrier (section 7.4). A table with
  deferred field work pending (section 6.9) is refused with an error
  until the work is done.
- **Writes.** INSERT, UPDATE and DELETE are write operations, so they run
  on the leader: the statement's rows are found again in the leader's
  working state, never taken from the view a follower planned with. A
  statement is all-or-nothing. It fails whole when a row is locked by
  another session, as a script's edit of that record would. The server
  runs auto-enter options, validation and stored calculations (`om-calc`,
  `om_data::rules`), keeps indexes and modification counts, and notifies
  clients, as for a record a server script writes. Script triggers do not
  run. Container, calculation and summary fields cannot be written. Each
  write is its own transaction: a write inside BEGIN, and a statement
  that changes the schema, are refused with an error.
- **OpenMaker's client.** A protocol extension of OpenMaker's own
  (architecture.md, "OpenMaker's own protocol extensions") lets the
  desktop client have the server sort, summarize and run `ExecuteSQL`,
  where FileMaker runs `ExecuteSQL` in the client and fetches through
  finds (execute-sql.md 10.2, inferred there).

## 11. Running it

| Setting | Meaning |
|---|---|
| `--engine file` or `store` | the engine for the whole server, chosen when it starts; `file` by default |
| `--store-dir` | the store folder (default `Store` in the state folder, which is made if missing, as the TLS identity makes it); one server at a time holds it (`om_store::sys::FolderLock`). Its parent must exist: the folder the server uses is the parent resolved (links in it followed) and its own name, which must be a plain one (a trailing separator is dropped), and the server makes at most that one folder, for its own user only (mode 700), flushing the parent after. Refused, with what to do: a parent that does not exist (make it first), a name that is not plain, a link or a file, a folder that is a database folder, is inside one or holds one, compared resolved, and on Unix a folder its group or others can reach, or another user owns, checked on the directory opened (never a link), one holding another program's files (no marker), and a store folder of another mark, an earlier one included ("A store folder of mark 0", below). Every one of these checks runs before the server makes anything else (`om_server::check_store_dir`, before the TLS identity is chosen and a default database folder made), so a refused start makes nothing but, with the default store folder, the state folder, which is the store folder's parent and is made to look. The engine checks again where it opens the folder (`StoreFolder::open_dir`, which `Server::bind_on` calls with the database folders of its `EngineSettings`), and on Unix looks at the path once more after the store opened it: the same device, inode, owner and mode. Those are two looks at the path with the store's own opens by path between them: the second detects a folder replaced, or its owner or mode changed, and left so, and refuses the start, but only after the store wrote its marker, lock and page file into whatever the path led to, a link to a folder outside the store folder included; and neither sees a swap and a swap back by someone who can rename entries in its parent ([#814](https://github.com/OpenMaker-Dev/openmaker/issues/814)). So the store folder's parent must be a folder only the server's user, or root, can change. Other systems take the folder as it is |
| `--store-cache-mib` | the page cache's size (default 256): the store's pages kept in memory. What else the store engine holds is below ("Memory") |
| `--export-on-stop` | a folder that gets an export of every file at a clean stop (not built) |

Built (#779, and the store folder as a store of `om-store`'s,
[#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600)): the
store engine hosts files read-only, from a store with a log, each file
put there by entries. What follows says what it does now; what it does
not do yet is at the end of the section. The file engine, the default,
is as before but for three things this work changed on both engines: a
backup links a file's earlier copy only when the file holds what it held
then, its load and saves included (a file closed, replaced and opened
again is copied anew, "Backups" below); a server script on a file hosted
read-only fails where it would open a record or set a field's next
serial value, and still sets a global ("What the store engine answers");
and a script whose last record is not stored when it ends reports the
commit's error, not 0.

- **The store folder** is a store of `om-store`'s
  (`om_store::store::Store`, server-storage-format.md 6.1): its `state`,
  its log (`log/`), its page file (`pages`) and its incident journal
  (`incidents`), with two files of the server's own: the marker
  `om-server-store`, whose line is the folder's mark, "om-server store
  folder 1: files in om-store's log and trees; not a format promise", and
  the source file `om-server-sources` ("The source file", below). The
  server writes nothing else in it: every file the store holds was put
  there by entries of its log, and is read through the store's views.
  Nothing is written or removed in a folder before it is known to be this
  server's (`engine::store::claim`, before the store takes the folder's
  lock): an empty folder is given the marker first, made durable, and a
  store is then created in it (`Store::create`); a folder with the marker
  of mark 1 is opened (`Store::open`), or a store created in it when it
  holds nothing of one yet (a start stopped after the marker, before or
  during the store's creation: `OpenError::Missing`); a marker a stop cut
  short, alone in the folder, is written again; a folder of mark 0 is
  refused (next item); any other folder (another mark, or no marker and
  anything in it) is refused untouched, the server does not start, and
  the message names what the folder holds and says to give an empty or
  new folder. The folder is not a format promise (section 6.10): a later
  server that finds another mark refuses it. It is input like a file:
  what it holds is read with bounds and checked by hash (sections 6.11
  and 6.12), and a read that fails is an error, never a panic. Its reads
  go through cursors, which hold each page to the pages around it
  (server-storage-format.md 2.6); the store's open replays the log's
  entries with `om_store::tree::apply`, which does not
  ([#1656](https://github.com/OpenMaker-Dev/openmaker/issues/1656)): on a
  folder whose pages disagree with each other, one made outside this
  server, a replay can make a version other than the one the log says,
  which those reads then refuse as malformed where they meet it. An import
  writes new trees only.
- **A store folder of mark 0**, the earlier format (one page file holding
  the files imported outside any log, its marker's line "om-server store
  folder 0: files imported outside the log, hosted read-only; not a
  format promise"), is refused untouched (decided 2026-12-15,
  [#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600)): the
  server does not start (exit status 1) and says on standard error, after
  `error: `, with the folder's path (the check runs before the server
  writes a log or makes anything):

  ```text
  the store folder <folder> is of an earlier format (mark 0), which this
  server does not open; nothing in it was changed. It holds only imports
  of .fmp12 files, which no client changed: the store engine took no
  changes then. Move that folder aside or remove it, and start the server
  again with an empty or new store folder (--store-dir, or the default
  one, which is made again when it is missing): it imports every hosted
  .fmp12 again.
  ```

  Nothing is lost by that: the store engine took no change while folders
  had mark 0, so each file in one is an import of its `.fmp12`. The
  folder is not converted in place: its trees were written outside any
  log, so no entry can make them, and `Store::create` refuses a page file
  without its creation's marker (a store whose `state` is lost,
  server-storage-format.md 6.1).
- **What a start does** (OpenMaker's,
  [#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600)), in
  order:
  1. The store folder is checked and claimed (above), and the store
     opened (section 6.7): the open replays the durable entries after the
     newest checkpoint it can use, discards with an `empty` entry every
     group a stop left open (an import cut short, whose tree goes,
     section 6.9), and writes this start's `session` entry. The log says
     what the open did: the checkpoint's entry, the entries replayed, the
     groups discarded. When it discarded a group (a start killed during an
     import), the store folder's compaction then takes a checkpoint of the
     open's last entry, before any file is held, and frees what it lets go
     ("Checkpoints", below), and the log says what it did. An open that
     discarded nothing takes no checkpoint; it frees, writing nothing, the
     pages waiting to die that no kept checkpoint reaches (a map on disk
     records pages free only as of its checkpoint, so what the last stop's
     compaction freed after its checkpoint comes back as waiting).
  2. **An open that fails** (`om_store::store::OpenError`: a damaged log,
     an end it cannot read, no valid `state`, a page file it cannot open,
     a full disk; section 6.12): the server does not start (exit status
     1). Its standard error says, after `error: ` and in the server's own
     words (`folder::open_words`), what happened, that nothing of the
     files the store holds was changed (the open may have written the
     store's own `state` and incident journal: `State::open` writes
     before the page file is opened,
     [#1964](https://github.com/OpenMaker-Dev/openmaker/issues/1964)),
     and the one remedy that
     works while no file takes a change: move the folder aside, which
     imports every hosted `.fmp12` again; where something else can help
     first (a full disk, a disk that failed, other settings), that comes
     first. A part of the store folder the system refused to open or read
     (its page file, `state`, a log segment, the incident journal, the
     lock file, and the server's own source file and marker: a mode or an
     owner) is named as such, with the system's error, and checking that
     file's and the folder's owner and mode comes first: a `chmod` needs
     no import again (review of
     [#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872), round
     2, P3-1, and round 3, P3-2: the lock file's refusal is
     `OpenError::Lock`, with the system's error, no longer the disk's
     failure). The source file is read after the store opened, so its
     refusal says that the open wrote the store's own state file, log and
     incident journal; the marker is read before anything is written. The
     store's own words follow as the detail, without their
     remedies: a backup, a cluster, the store's recovery calls and what
     giving a checkpoint or the log's end up would lose are no command of
     this server's. For the log damaged:

     ```text
     the store folder <folder> does not open: its log is damaged. Nothing
     of the files it holds was changed (the open may have written the
     store's own state file and incident journal). No file has taken a
     change in the store yet, so nothing is lost by starting it over: move
     that folder aside or remove it, and start the server again with an
     empty or new store folder (--store-dir, or the default one, which is
     made again when it is missing): it imports every hosted .fmp12 again.
     The store's own words: the log is damaged (Header(Magic) in segment 1
     at offset 0, entry 0): it cannot produce everything it confirmed.
     ```

     These words change with the store engine's first write (PR 5): once
     a file holds changes no `.fmp12` has, moving the folder aside loses
     them
     ([#1957](https://github.com/OpenMaker-Dev/openmaker/issues/1957)).
     Nothing the open could not do is worked around: accepting a loss
     is the administrator's explicit call (section 6.12), not yet a
     command of the server's. A compaction that fails after the open (a
     full disk, or a write or a flush the disk failed, at its checkpoint)
     stops the start the same way, in words of its own
     (`StoreError::NotCompacted`): the store opened, the checkpoint after
     its open failed and why, nothing of the files changed, and for a full
     disk "make room on that disk and start the server again"; otherwise
     start again, and if it fails the same way check that disk, or move
     the folder aside as above (review of
     [#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872), round
     2, P3-2; `a_compaction_that_fails_at_an_open_refuses_the_start`). A
     real full disk rarely reaches it: the checkpoint writes into free
     pages of the page file, whose space is taken when the file grows. A
     store folder whose lock another process
     holds (`OpenError::Locked`: most likely another server started with
     it) is not the folder's fault, and its words send the operator to
     that process, never to move or remove a folder another server is
     using (review of
     [#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872), round
     2, P2-2). Two servers started at once on a new folder can both find
     no store; `Store::create` lets the folder's lock go between making
     `state` and opening the store, so the second can find the first's
     store there (`OpenError::Exists`): it then opens it as any other,
     refused in these words while the first holds it (round 3, P3-2;
     `a_store_another_process_makes_while_this_one_creates_it_is_opened_or_left_to_it`):

     ```text
     the store folder <folder> is in use by another process, most likely
     another OpenMaker Server started with it as its store folder; nothing
     in it was changed. Stop that server first, or start this one with
     another store folder (--store-dir)
     ```
  3. **Incidents.** An open that reports incidents no administrator has
     acknowledged (`Opened::incidents`; section 6.12, "Recorded first,
     reported until acknowledged"), or that the last batch confirmed
     after a passed-over copy of `state` may be lost
     (`Opened::last_batch_may_be_lost`), writes an error line for each
     and raises one alert for the store, at every start until they are
     acknowledged. The alert counts incidents only: a last batch that may
     be lost is recorded as an incident that says so, and the open's own
     note of it is said again, uncounted, only when no incident does. The
     Admin Console shows it with the server's other
     alerts: a line for the store, not for a file. Acknowledging the
     incidents (`Store::acknowledge`) is not yet a command of the
     server's ([#1871](https://github.com/OpenMaker-Dev/openmaker/issues/1871)):
     acknowledging the Admin Console's alert removes it until the next
     start.
  4. Each file the server hosts is held from the store by its name (the
     next items), one after the other; after each import's publication, a
     checkpoint when the pages waiting for one pass half the page file's
     budget ("Checkpoints", below).
- **Moving to the store engine; an `.fmp12` after its import.** Each file
  the server hosts (named on the command line or found in a
  `--database-folder`) is held by the name clients open it by
  (`StoreFolder::hold`). Which files are hosted is still decided by the
  `.fmp12`s found: one the store holds whose `.fmp12` is no longer named
  is not hosted, and the store keeps it
  ([#853](https://github.com/OpenMaker-Dev/openmaker/issues/853)). The
  `.fmp12` is opened read-only, never written, and read whole for its
  digest (below). What is then served, by what the store holds under that
  name (decided 2026-12-15,
  [#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600); FileMaker
  Server hosts the `.fmp12` itself, so a file replaced while the server
  is stopped is what it opens next, and what it does with one replaced
  while it hosts it is unmeasured):
  - **No file**: the `.fmp12` is imported ("The import", below) and
    served.
  - **A file whose source is known and whose tree no change reached since
    its import** (the source file records the entry that last changed the
    tree when the import ended, and the tree's root still carries it):
    served when the `.fmp12`'s digest is the one recorded. When it
    differs, the `.fmp12` is imported again, the new import replaces the
    store's file in one entry, its publication, and it is served: the `.fmp12`'s bytes are
    newer than a copy no change reached, and nothing is lost. In this
    step no file takes changes, so that is every file the store holds
    with a known source: a changed `.fmp12` is imported again at the next
    start, as before mark 1.
  - **A file whose source is known and whose tree a change reached**
    (from the store engine's first write on): the store's copy is served
    whatever the `.fmp12` holds, and never imported over. When the
    `.fmp12`'s digest is not the one recorded, an error line and an alert
    at each start say that it changed after its import, that the store's
    copy was served, and that nothing was imported.
  - **A file whose source is unknown** (the source file missing, damaged,
    or without that file's record): the store's copy is served, never
    imported over, and an error line and an alert at each start say that
    its source is unknown, so its `.fmp12` was not compared. In this step
    no file takes changes, so an empty store folder imports every file
    again with nothing lost.

  Whether a change reached a file's tree is decided by its stamp: the
  record's entry against the index of the last entry that changed the
  tree, which its root page carries (`Tree::last_entry`). The record's
  entry is filled only while it is empty, before the file is first
  served. Every entry that changes a tree writes its path to the root
  anew, so the store engine's first write (PR 5) moves the stamp; a
  replay makes the same stamps, a checkpoint writes no page of a tree,
  and a group's discard brings back the earlier root, with no change
  left. A restore of a file, which does not exist yet, will have to say
  what it does to the stamp.

  The `.fmp12`'s stamp is taken first: the file's length, modification
  time and, on Unix, its change time and inode (other systems give the
  length and modification time only). The file is then read whole for its
  length and SHA-256, no further than the stamp's length, and it must end
  there; the stamp is taken again. A file whose stamp moved during that
  reading is refused (`StoreError::SourceChanged`), logged, and not hosted
  at this start, where what is served depends on its bytes (no file, or
  one no change reached), even when its digest is the one recorded; where
  the store's copy is served whatever the `.fmp12` holds, it is served,
  and the alert says the `.fmp12` could not be compared. The stamp moves
  with a change of the file's metadata alone too: a `chmod`, a new hard
  link (a backup tool's), a rename over the file during a reading refuses
  a file whose bytes did not change, at this start. A server that is left
  no file to host does not start (it exits with an error, as when no file
  opens); the administrator starts it again once nothing touches the
  file. After an import the file is read whole once more: the import is
  published only when that digest is the first and the stamp is still the
  one taken first; a file that changed or grew meanwhile is refused as
  above, the import discarded, and imported again at the next start. So
  every byte the import used was read between two whole readings of the
  file that found the same bytes: unless a byte was changed and changed
  back between them while the stamp stayed the same, the imported tree is
  the tree of the bytes the file held whole at one moment. That limit can
  be met on a real file: a write through a shared memory mapping of the
  file can change a byte with neither time moving, and change it back.
  The tree then published is of bytes the file held only for a moment,
  under the digest of the file's true bytes, so every later start finds
  that digest and serves that tree, until the file's bytes change or the
  store folder is removed. Importing through the log does not close it;
  a private copy of the source, read once, would
  ([#853](https://github.com/OpenMaker-Dev/openmaker/issues/853)), which
  a store folder holding only the store and the server's two files leaves
  out. A file being written while the server starts is for the
  administrator to avoid. The readings hold one buffer, whatever the
  file's size, and a first start reads the file three times. The import
  reads the file it opened: one replaced at its path after the last look
  at its stamp is read as the one opened, and one replaced during the
  readings is refused, as its change time moves. The store reads a
  source when it holds the file, at a start or at the Admin Console's
  open of a closed file: what is written to the `.fmp12` later is found
  the next time. The store keeps every file it ever held: one the server
  no longer hosts keeps its tree, and its place in every later version's
  table of roots, until the store folder is removed
  ([#853](https://github.com/OpenMaker-Dev/openmaker/issues/853)); a file
  imported again replaces the one it was imported over. A file imported
  again needs room for both copies while it is imported, the old one
  serving until the new one's publication. The old copy's pages die at
  the publication, and the older of the two kept checkpoints, taken before
  it, still reaches them: they go once a later checkpoint replaces that
  one ("Checkpoints"). A start after a clean stop takes no checkpoint, so
  during a run the older kept checkpoint is the stop's before last, which
  still reaches the copy the run before replaced. So a file imported again
  at every start has three copies in the page file at its import's peak:
  the live one, the new one, and the one the run before replaced, which
  the fallback keeps; that is what the fallback costs (review of
  [#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872), round 3,
  P0-1). The page file levels off there. The clean stop's compaction
  settles the copy its run replaced before its checkpoint (a pass reads
  the pages whose references are not known yet, a level of the dropped
  tree at a time, server-storage-format.md 4.5), and that checkpoint,
  which replaces the one that reached the copy the run before replaced,
  lets that one go. A map on disk records pages free only as of its
  checkpoint, so the next open finds that copy waiting again and frees it,
  writing nothing, before the import, which reuses it. An import that
  passes half the page budget checkpoints at its publication; the store
  folder settles the pages waiting to die before that checkpoint too, as
  the compaction does, or the copy the import replaced is recorded
  unsettled and held one checkpoint longer (server-storage-format.md 4.5,
  "Holds"). Without either, a 99 MB file imported again at every start
  grew the page file to 809.6 MB, as before round 1, and with the open's
  freeing alone to 568.6 MB, four copies (review of
  [#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872), round 3,
  release builds of this round's intermediate heads). In the simulator's test,
  `a_file_imported_again_at_every_start_keeps_its_page_file_level`, a copy
  is 111 pages, each open from the fourth frees the copy two runs back
  and only the run before's waits after it, and the page file holds 1,216
  pages from the fifth start, also on a budget each import passes half of
  (where without the settling before the import's checkpoint it grew to
  1,368), where round 2, whose every open took a checkpoint that freed it
  before the import, kept it at 961. On a real disk a 99 MB file levels at
  449.3 MB from the third start, and a 10 MB file at 60.7 MB, where round 2
  kept 280.7 and 42.68 MB ([store-folder.md](performance/store-folder.md)).
  A compaction's checkpoint frees what it lets go among the 4,096 dying
  pages it examines, and the compaction's passes after it free the rest
  for the rest of the run, which matters after an open that discarded a
  group (`a_compaction_frees_every_page_its_checkpoint_lets_go`). A start
  killed during an import leaves them to the open that discards its
  group, whose checkpoint lets them go. Round 1's compaction settled them
  only after its checkpoints, and a page that a map on disk records
  unsettled, settled after it, keeps its bytes until every checkpoint on
  disk was taken after it was settled (server-storage-format.md 4.5,
  "Holds"); a stop that took no checkpoint after the settling left a later
  compaction to settle it again. So the copy waited for several starts
  (review of [#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872),
  round 2, P2-1: of a 200,000-record file replaced, 7,834 pages still
  waited after the stop's compaction and 7,830 after the next open's, gone
  at the third and fifth start), and the page file held a copy more.
- **The import** is a group that makes a new file (sections 6.9 and
  6.10): a `group` entry *new file*, whose index is the file's id; the
  walk's batches as the group's parts (`paged::import_parts`, at most
  4,096 nodes and 4 MiB each, so within one payload), each a `change` of
  the new file; and a `group` entry *publish* with the name clients open
  the file by, flags 0 (the store's own read-only flag is not set: the
  engine hosts every file read-only for its own cause,
  `ReadOnlyCause::StoreEngine`) and the imported page 0. The parts are
  appended as the log takes them, and flushed once 16 MiB wait or the log
  calls its open batch full (`BatchFull`, two segments); when the pages
  waiting for a checkpoint pass their budget (`CheckpointNeeded`) the
  store flushes, checkpoints and appends the part again. After the parts
  the source is read whole once more: when it moved, a `group` entry
  *discard* ends the group, and the file is not hosted at this start
  (`StoreError::SourceChanged`). Otherwise the source file records the new
  file's id and the source's digest, and the publication is appended and
  flushed before the file is served. When the import replaces the store's
  file, the publication carries the *replaces* flag
  (server-storage-format.md 5.2): applying it removes the file the name
  names and gives the name to the new one, in the one entry, so the name
  never lacks its file and never names two, wherever the log's boundaries
  fall. Two entries would not do: a flush is not whole or nothing, as one
  whose entries reach past a segment's end keeps those before the end
  when a stop cuts it before the rest (server-storage-format.md 3.8), and
  the folder's own retries (a full batch flushed, a checkpoint taken), or
  a discard after the next segment's creation failed, flush between two
  entries too. Until round 5 of the review of
  [#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872) a
  replacement was a `file` entry *removed* followed by the publication,
  and the boundary tests (`engine::store::folder::tests::boundaries`,
  which place a segment's end, a full batch and a needed checkpoint
  before each append of each of the folder's sequences in turn, and cut
  at every disk call) found the name empty after such a cut, and after a
  full disk or a write error at the next segment's creation without any
  cut (round 5, finding 1). A server built before the flag refuses to
  replay it (format 5.2): a store folder this server wrote opens there
  only while no replacement waits in the log after the newest checkpoint,
  as after a clean stop. A server built before state transfer
  ([#1896](https://github.com/OpenMaker-Dev/openmaker/pull/1896)) opens
  no folder this one has opened at all, whatever its log holds: `state`
  is of format version 5 since then, which it does not read, and it
  refuses the folder before it reads an entry. An import the
  walk or the store refuses (`paged::ImportError`) discards its group at
  once; a discard that fails leaves the group to the next open's `empty`
  entry.
- **The source file** (`om-server-sources`) records, for each file the
  store holds, its id, the length and SHA-256 of the `.fmp12` it was
  imported from, and the entry that last changed its tree when the import
  ended (its root's stamp). It is this server's own, outside the store's
  replicated state: it says only what a start does with an `.fmp12`, and
  which local file was imported. It is written whole under a name of its
  own (`om-server-sources.new`), flushed, renamed over the old one and the
  folder flushed, so a stop leaves the old or the new. A record is
  written before its import's publication, with the new file's id, which
  no other file ever has, its digest, and no entry yet: an import whose
  publication does not become durable leaves the record of an id the
  store never publishes, which counts for nothing and goes at the next
  write. The entry is recorded after the publication, or, when a stop or
  a failure came first, at the next hold of the file, before it is
  served: nothing reaches a file's tree before the server serves it. The
  file is read with bounds (65,536 records, so at most 3,670,088 bytes:
  `sources::MAX_LEN`) and checked by its first line and its SHA-256: one that is missing, cut short, damaged or
  of another format counts as no record (every file's source unknown,
  never "import again"), and the next import writes it anew with its own
  record alone.
- **A stop or a failure at any point.** Until the batch with its
  publication is durable an import is a group's tree, which no view
  shows and the next open discards; after it the file is the store's. So
  the store holds each file whole, as imported or as before, never part
  of an import, and serves only what is durable
  (`engine::store::folder::tests::an_import_stopped_at_any_step_leaves_the_file_whole_or_as_it_was`,
  which stops an import, and a start, at every call of `om_store::sim`'s
  disk). An import stopped part way and done again leaves no page of the
  first in use: the discard gives its tree's pages back, freed as
  checkpoints let them go (each examines 4,096 dying pages, and the
  compactions all of them), and each start logs the page file's pages, how
  many are free and how many wait to be;
  the page file does not shrink, and reuses what it frees
  ([store-folder.md](performance/store-folder.md)). The store stops
  (section 6.12) on a failure after a unit committed and on a flush or a
  checkpoint that fails: the hold fails, every later hold in the process
  fails with the store's reason, and the files already hosted are still
  read from their views, which outlive the store; a restart opens the
  store again from what is durable. A source file that cannot be written
  fails the hold before the publication, its group discarded, or after
  it leaves the record without its entry, which the next hold completes.
- **Checkpoints** (section 6.7) are taken when an append finds the pages
  waiting for one past their budget (`CheckpointNeeded`: flush,
  checkpoint, append again); after a flush that leaves them past half the
  budget (8,192 of 16,384 pages by default); and by the store folder's
  compaction (`Folder::compact`) at a clean stop and at an open that
  discarded a group a stop left open (a start killed during an import),
  before the first file is held. An open after a clean stop takes none,
  and neither does one that replayed only whole, published entries. The
  store keeps two checkpoints on disk: an open uses the newest, and when
  its meta stream or the root page of one of its trees does not check, it
  falls back to the older one and replays the log from it, recording an
  incident (server-storage-format.md 4.7 and 6.2; a deeper page is
  checked only when it is read, and has no fallback). Each new checkpoint
  replaces the older kept one, and it is always of an entry later than
  the newest kept one, so the two are never at one entry: the store
  refuses a single server's checkpoint of the newest kept one's entry,
  whoever asks for it (`Store::checkpoint`, server-storage-format.md 6.6).
  Where the checkpoints are taken, and at which entry: the compaction at
  most one, of the published entry, and only when the newest is older;
  an import's own after entries it published (a page budget passed is
  passed by pages those entries wrote); the open's replay, of a replayed
  entry; the open's own entries, when the page budget or the disk refuse
  them, of the version the open published, which is the newest kept
  one's only when the open replayed and appended nothing. That last one,
  before round 5 of the review of
  [#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872), was
  taken anyway: a start whose `session` entry found no room for the log's
  next segment after a clean stop checkpointed the stop's entry again,
  replaced the fallback with it, and went on, so that a root page damaged
  before the next clean stop refused the store (finding 2). Now that
  start fails with "the disk has no room to open it" and "make room on
  that disk and start the server again", the two kept checkpoints where
  they were and nothing of a file changed: what such a start writes is
  its `state` and journal, and at times it leaves, or removes, the log's
  next segment, made ahead of need, which holds no entry
  (`engine::store::folder::tests::boundaries::a_start_without_room_for_its_entry_keeps_the_fallback`).
  Before an import's own checkpoint, as before the compaction's, the
  pages waiting to die are settled.

  **What the fallback covers, and when.** What an open checks falls back
  to the older kept checkpoint, the log from it replayed, only where the
  older holds an earlier copy of it: always the newest checkpoint's own
  pages (its superblock copies and meta stream), and every root page
  written since the older kept checkpoint (the store's own tree's, which
  every start's `session` entry rewrites, and that of every file
  published since). A root page written before the older kept checkpoint
  is named by both and has one copy on disk: when it does not check, the
  open is refused, and that is what a backup is for. The window, from the
  older kept checkpoint to the newest, moves only with a checkpoint: an
  import's own, a clean stop's, and an open's after a killed import. So
  during a run the older kept checkpoint is the stop's before last, and a
  file imported in the run before the last clean stop, or in a first
  run, keeps the fallback of its root page through the next run, killed
  or not, until that run's clean stop; after two clean stops, whatever
  was imported between them, a file imported before the first has none:
  what decides is two checkpoints taken since its root page was written
  (`engine::store::folder::tests::a_damaged_root_page_falls_back_wherever_the_older_checkpoint_has_an_earlier_copy`:
  the histories of round 3's review, each ending as before round 1,
  `198862c4a`). The open that discards a killed import's group is the one
  place where the fallback covers less than before round 1: its checkpoint
  replaces the older kept one, so a file published before the clean stop
  before the killed run has no earlier copy left, where before round 1,
  which took no checkpoint at an open and whose log grew with every kill
  for it, the checkpoint before that stop kept one. What that open still
  covers is the store's own tree and every root page written since the
  checkpoint before its own. After one killed start that is every file
  published since the clean stop before it. Every further start killed
  during an import moves the window again, since its open takes a
  checkpoint too: after two such starts in a row, a file published in the
  first of them, before its import was cut, is named by both kept
  checkpoints and has no fallback either, where before round 1 it had
  (`an_open_that_discarded_an_import_keeps_a_fallback_for_what_was_written_since_the_checkpoint_before_its_own`,
  with one such start and with two; review of #1872, round 4). That is
  what bounding the log across kills costs: the log from an older
  checkpoint is what a fallback replays, and a log that does not grow
  with the kills cannot reach back past them.
  Round 2 took a checkpoint at every open, which made the last stop's the
  older kept checkpoint: from a run's first open on, both named every
  file's root page, and only the store's own tree kept a fallback (review
  of [#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872), round
  3, P0-1: opens `198862c4a` recovered were refused). Round 1 took a
  second checkpoint at the same entry, and both kept checkpoints named the
  same pages for everything (round 2, P0-1). Once files take changes (PR
  5), such a refusal loses what was changed since the last backup
  ([#1957](https://github.com/OpenMaker-Dev/openmaker/issues/1957)).

  A start replays what was published after the newest checkpoint. After
  a clean stop, nothing. After a start killed during an import, the
  attempt the kill cut and what that run published before it, never an
  earlier start's attempts, since the open that discards a group
  checkpoints what it replayed and discarded before the first hold (before
  round 1, every start killed during an import left its attempt for every
  later start to replay, P1-1). The one exception is a start whose own
  checkpoint, after its discard, is cut in turn: the next open replays
  its `empty` entry, finds no group open, and takes none, so the log keeps
  that attempt until the next checkpoint, an import's own or a clean
  stop's (found in round 5 of the review; each name is whole all the
  same, `an_open_after_a_kill_cut_at_every_boundary_leaves_each_name_whole`). After starts killed with no import in
  flight, what was published since the newest checkpoint: one `session`
  entry for each start since it, and what those starts imported, until a
  clean stop's checkpoint, or an import's own past half the budget, ends
  it
  (`starts_killed_with_no_import_in_flight_replay_what_was_published_since_the_newest_checkpoint`:
  ten such starts replay 0 to 10 entries; with an import of 43 entries
  published by the eleventh start, the next three replay 54 to 56; on a
  budget that import passes, its own checkpoint ends it, and they replay 0
  to 2). A start after a clean stop takes no checkpoint, as before round 1:
  with a page file of 1.02 GB it writes 1,614 bytes to the store folder,
  and its clean stop takes the one checkpoint, 49,456 bytes
  ([store-folder.md](performance/store-folder.md)).
- **The log's size.** Its segments are files of 64 MiB, made whole when
  begun (`om_store::log::Config::segment_size`). A checkpoint retires the
  segments whose entries all come before the entry after the older of the
  two kept checkpoints (server-storage-format.md 3.10; section 6.7, "What
  is kept"), never the last. The older kept checkpoint is the one before the
  newest, so the log holds what was published since the checkpoint before
  the newest:
  - after a clean stop: what was published since the checkpoint before
    the stop's (the run's imports, and when no checkpoint came between,
    those of the runs since);
  - after an open that followed a clean stop: the same, since it takes no
    checkpoint, until the run's own clean stop lets it go; a run that
    imported nothing then leaves its last segment alone;
  - after an open that discarded a group: what that open replayed (the
    attempt the kill cut, and what the run published before it) and its
    own entries;
  - while the server runs: that, and what is published since, until the
    next checkpoint (an import's own, past half the budget, or the
    compaction at a clean stop) lets the earlier part go;
  - across starts killed again and again during an import: at each kill
    the segments of the last two attempts, after each open those of the
    last one, however many kills there were. In the simulator's test (an
    import whose log spans 3 segments of 256 KiB, each start killed half
    way through it): 2 segments after each open and 3 at each kill from
    the second, for 2 kills and for 10; after the clean start that imports
    it and its clean stop, 3, still 3 after the next start, and one after
    that start's clean stop
    (`a_start_killed_during_an_import_again_and_again_replays_one_attempt_at_most`).
    On a real disk (a 99 MB file's import, each start killed 6 s after it
    began, twelve times): 2 to 4 segment files in `log/` at the kills, 3
    at most of them (64 MiB each, a spare made ahead of need counted);
    after the clean start that imported it and its clean stop, 3 or 4, and
    one after the next start's clean stop
    ([store-folder.md](performance/store-folder.md)).

  Before round 1, a clean stop's one checkpoint made a pair with the
  checkpoint before it, at a first stop the creation's, which still
  needed every segment since (a maintainer's live test: 192 MiB, three
  segments, after a clean stop), and abandoned imports stayed until a
  later stop. The start's and the stop's space lines say the log's
  segments and their size on disk. The page file keeps what it frees for
  reuse and does not shrink ("Moving to the store engine"). Measured:
  [store-folder.md](performance/store-folder.md).
- **A file the import refuses** (`engine::paged::ImportError`, section 5,
  "The store engine's file") is not hosted: the log names the file and the
  typed reason, an alert is raised, and the other files are hosted, as for
  a file the file engine cannot open. The file engine hosts some files the
  import refuses ([#792](https://github.com/OpenMaker-Dev/openmaker/issues/792)).
  A disk that fills during an import is not the file's fault and is not
  reported as a refusal: whatever write of the store's it fills, the hold
  fails with `StoreError::DiskFull`, "the disk that holds the store folder
  is full (...): nothing of the file was published; make room on that
  disk and start the server again" (or, when the store stopped for it,
  that no file is held until then), and the source file's own write says
  "the disk is full" in its error. That sentence is said only where it
  is true: a full disk at the flush of the publication itself leaves it
  unsettled (`StoreError::PublicationUnsettled`), since the log's batch
  can be whole on the disk though the store's update after it failed,
  and an open keeps a whole batch. The hold then says that the disk
  "filled as the file's import was made durable", that the file is not
  hosted at this start, and that the next start "serves the file as
  imported if its publication reached the disk, and imports it again if
  not"; the test holds every such message against what the next start
  does. A full disk at the checkpoint after
  the publication, once the file is the store's, fails the hold in words
  of its own (`StoreError::ImportedUncheckpointed`): "the file was
  imported and the store holds it, but the checkpoint after its import
  failed: the disk that holds the store folder is full (...)", that the
  file is not hosted at this start (or, when the store stopped, no other
  file either), and "make room on that disk and start the server again,
  which serves the file as imported, without importing it again", which
  the next start does (review of
  [#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872), round 5,
  its note and the narrow review after it;
  `a_disk_that_fills_during_an_import_says_so`).
  A file with deferred field work pending is hosted with the work pending,
  logged ([#794](https://github.com/OpenMaker-Dev/openmaker/issues/794)).
- **Reads.** Each file is read through a `PagedView` of the store's view
  (`om_store::store::View`) published when the file was held, kept for as
  long as it is hosted (`engine::StoreFile`), which keeps that version's
  pages from reuse; its derived state is computed from that view
  then (section 5, "Derived state"), what that reads whole within a limit
  (`HOSTING_LIMIT`, "Memory" below). A read that reaches a page that does
  not read or check fails with `ReadError::Unreadable`, as section 6.12
  says. When the version's root itself no longer opens, every reading of
  the file is broken: every read of the tree fails, and the broken reading
  holds the accounts unreadable while it keeps the catalog, so what is
  answered from the accounts fails too, and what is answered from the
  catalog alone (a query's catalog, `QuerySource::catalog`) still answers
  (`Reading::of_store`). What a client then sees
  depends on whether the request reads the tree. Failing: a login that
  reaches the account lookup, also with a right password, answered 802
  "unable to open" (`LOGIN_UNREADABLE_FILE`), as a file whose accounts
  cannot be read; a schedule's lookup, so its run is aborted, and a server
  script, which fails its first read with 802; a new download, a status
  download or a thumbnail that reaches the tree, with the system exception
  of a read that fails; a query that meets the failure, with its error
  slot; op60, with or without a modification count, refused, as the store
  engine opens the file's tree for it. Still answered, as they read no
  tree: the file list and Open (the file's name and internal creation are
  the hosting's), the next page of a download already read and buffered,
  op61 and op62 on the lock table, a query or program that needs no tree,
  and writes, refused as on any file hosted read-only. A session logged in before keeps its login.
  The Admin Console still shows the file open until the administrator
  closes it, and an export of it fails
  (`a_file_whose_root_does_not_open_fails_its_logins_too` checks a new
  download and a login).
- **Exports and backups** are written from the view (`paged::export`),
  whatever the kind asked: a backup schedule's copy of a file, and the
  Admin Console's. A backup links an earlier backup's copy, as on the file
  engine, only when the file holds what that copy holds: on the store
  engine, the same file of the store (its id) with its tree last changed
  by the same entry (its root's stamp). A file whose `.fmp12` was replaced
  by other bytes and that is imported again is a new file, with a new id,
  and is copied anew; one held again, its `.fmp12` the same bytes, is the
  same file (`tests/backups.rs`,
  `a_backup_after_a_file_was_replaced_and_opened_again_copies_the_new_file`,
  on both engines).

**What the store engine answers.** Every file is hosted read-only. A
client's write requests are refused before they reach the engine, as
those to any file the server hosts read-only are, byte for byte
(`tests/store_engine.rs`,
`a_clients_writes_are_refused_as_on_a_file_hosted_read_only`): the
refusals of section 5, "Writes to a file hosted read-only". What FileMaker
Server answers for a file it hosts read-only is unmeasured
([#790](https://github.com/OpenMaker-Dev/openmaker/issues/790), for the
live test):

| Request | Answer |
|---|---|
| op71 create a record | status 200 (access denied) |
| op72 a serial | status 200, no value |
| op13 or op14, into the file or into the temporary area; op70 commit; op73 update a table | a MARSHAL system exception, as a write whose save failed, never the completion reply ([#737](https://github.com/OpenMaker-Dev/openmaker/issues/737), [#800](https://github.com/OpenMaker-Dev/openmaker/issues/800)) |
| op88 container data | status 200 |
| op87 a reference count | `ffffffff`, the count failed |
| op86 a program with schema instructions | the error slot with 200 |
| op86 a find that builds an index | answered; the index is not stored ([#793](https://github.com/OpenMaker-Dev/openmaker/issues/793)) |
| op60, op61, op62 locks | as on any file; op60's modification count is read from the view |

A server script, on a file hosted read-only on either engine, opens no
record for editing and creates or deletes none: the step that would
(Set Field, New Record, Delete Record, Replace Field Contents, Import
Records and the rest that edit records) fails with 6, "File is
read-only", where the script sees it (`ServerHost::require_edit`),
before it holds anything for the edit (a container's data, a lock), as
FileMaker Server answers Set Field, New Record and Delete Record
(re/script-runtime.md 13.28; inferred for the rest), also into a table
whose rules the server does not enforce. A step it does not implement as
written (Insert File, an import from a folder) answers 3 as on a
writable file, before the 6 (section 5). So no edit waits for
a commit that would be refused later, the explicit Commit Records, which
then answers 0 as on FileMaker Server, or the one when the session ends.
Set Next Serial Value fails with 6 before anything is written, on both
engines (inferred); Set Field on a
global sets it, as its value is the session's and needs no record, lock
or save (`server_scripts_that_would_write_fail_alike_on_both_engines`).
A Perform Find on a field without an index builds one: the file engine
keeps it in memory and does not save it on a file hosted read-only, and
the store engine keeps none. Whatever makes that last commit
fail (on a writable file, a save that fails), the script's result is its
error, never 0 (`ServerHost::close`; `tests/saves.rs`,
`a_script_whose_last_record_is_not_stored_reports_the_error`). What the
engine cannot do yet and still reaches it answers a typed "unavailable",
FileMaker's error 3 (OpenMaker's choice), and changes nothing
(`StoreEngine::submit_with`); a server script's steps meet the script
host's 6 before they reach it:

| What | Answer |
|---|---|
| a server script's step that opens, creates or deletes a record; a script that sets a field and ends | 6, the same on both engines; a Commit Records after it 0 (`server_scripts_that_would_write_fail_alike_on_both_engines`), whatever the table's rules; 3 for a step the server does not implement as written, on any file (section 5) |
| a server script's Set Next Serial Value | 6, before anything is written, the same on both engines (inferred) |
| a server script's Set Field on a global | done: the session's own value, the same on both engines |
| a server script's account steps | 6 (inferred) |
| an authoring edit (op240: a script's steps, a field, a layout and the rest) | refused, status 3, "nothing was changed" |
| op240 Save | refused, status 3, the file being read-only, as on any file hosted read-only (`authoring_edits_answer_unavailable`) |
| the Admin Console's close and open of a file | done; the open holds the file again by a start's rules ("Moving to the store engine"): the store's copy when the `.fmp12`'s digest is the one recorded (the same bytes, also in a file replaced by a copy), the `.fmp12` imported again when its digest changed and no change reached the store's copy (`a_file_opened_again_is_imported_again_once_it_changed`) |

**Memory.** The page cache (`--store-cache-mib`) bounds the store's pages
in memory. Outside that bound, the store engine also holds:

- each file's derived state (section 5): its decoded schema and layout
  catalogs, field catalogs, accounts, privilege sets and calculation
  schema, for as long as the file is hosted, as the file engine does.
  What hosting reads whole to compute it, each catalog, the privilege sets
  and each account, is read within `HOSTING_LIMIT` (256 MiB, counted as an
  owned tree's memory, charged as it is built, so a read refused holds up
  to about the limit before it stops); a file past it, its accounts
  included, is not hosted (`HostingError::TooLarge`; OpenMaker's choice),
  rather than hosted with every login failing. The accounts are read one
  at a time, never a page of them at once. What the decoded accounts would
  keep together is held under the same limit, counted from the tree before
  any account is decoded (`hosting::kept_by_accounts`): each account keeps
  its own copy of its custom privilege set's rules, so many small accounts
  on one large custom set keep that set once for each, counted as the
  set's tree (FileMaker's built-in sets keep no rules and are not counted);
  past the limit the file is not hosted, refused before any account is
  decoded, its message saying that its accounts would keep too much
  (`HostingError::AccountsTooLarge`), however small each tree is. Without `--allow-insecure-files`, the check
  for an insecure file reads the accounts and the privilege sets each
  whole, as one tree within the limit: a file whose accounts each fit and
  together do not is refused as too large. The file engine has none of
  these limits, so a file may be hostable on the file engine and refused
  on the store engine;
- while a file is imported, one read buffer (64 KiB) for each reading of
  the source, whatever its size;
- one roots table for each version a file is pinned at: every tree of the
  page file then. Files held at one start without an import share one
  table; a start that imports n files keeps n tables, about n²/2 entries
  (41 MB for 1,000 files;
  [#804](https://github.com/OpenMaker-Dev/openmaker/issues/804));
- the pages written and waiting for a checkpoint, up to the page file's
  budget, and the log's batch not yet flushed, up to 16 MiB of parts,
  during an import;
- what each find, sort and download holds while it runs: a find through a
  stored index reads that index whole
  ([#783](https://github.com/OpenMaker-Dev/openmaker/issues/783)), a find
  on a field without one builds its index whole, and builds it again at
  each find ([#793](https://github.com/OpenMaker-Dev/openmaker/issues/793)),
  a sort holds a key per record for each of its fields, and a download
  holds the pages it has not sent, up to `--download-memory-mib`.

Measured on files of 110 and 548 MB, against the file engine:
[store-engine-file.md](performance/store-engine-file.md), "Hosting on the
store engine".

**Not yet on the store engine:** any change to a file (the log, groups
and the write side, sections 6.3, 6.9), indexes kept for later finds
([#793](https://github.com/OpenMaker-Dev/openmaker/issues/793)), finds
and sorts that read an index through a listing rather than whole
([#783](https://github.com/OpenMaker-Dev/openmaker/issues/783)), the files
the import refuses ([#792](https://github.com/OpenMaker-Dev/openmaker/issues/792)),
deferred field work ([#794](https://github.com/OpenMaker-Dev/openmaker/issues/794)),
the desktop's own files (its private host runs the file engine), and
`--export-on-stop`.

- **Moving back.** Start with `--engine file` on the `.fmp12`s: the store
  engine never writes them. Once it takes changes: export, then start
  with `--engine file` on the exports.
- **Backups.** Schedules, retention and layout as today; copies are
  exports from a view (section 6.10).
- **Restore points.** The store keeps a checkpoint whole, with the log
  after it, at a configured interval and for a configured time (section
  6.7). A file is restored by the leader as a **new file with a new id and
  a name of its own**, in a group: the file as the restore point holds it,
  then its kept entries up to the chosen one. Where the file was made by a
  clone after the restore point, its source is rebuilt the same way first.
  What is rebuilt is the file's whole state: its tree, page 0, container
  file list, kept original image and history, and no session, lock or
  notice. The new file is visible only by the group's last entry. A time is
  turned into an entry by taking the last entry before the first one the
  leader stamped later than that time; where a clock jumped, that is the
  order of the log, not of the clocks. Giving the restored file the old
  file's name is the administrator's step, after removing the old file,
  which closes its sessions; it is what replacing a file with a backup is
  on FileMaker Server, and clients that open it ask what changed (op89).
- **Formats.** Entries, pages and the superblock carry a format version. A
  newer server reads older formats. Until the format is declared stable,
  moving between versions may need export and import.
- **Secrets.** The store folder is readable by the server's account only.
  The store is not encrypted at rest (section 14).

**Administration is commands** (AGENTS.md rule 3), defined in `om-server`,
which owns the store. Each has a stable id, typed parameters and a typed
result, needs the administrator's sign-in, and is unavailable, with the
reason, on an engine that lacks its capability. The Admin Console
(`om-admin`), the Admin API and the command line call the same operation.

| Command | Runs as |
|---|---|
| import, export, clone, rename and remove a file; set a restore point; restore a file | entries, run by the leader from any server |
| add, remove or promote a member; hand over leadership; raise the tree format version | `members` entries, run by the leader |
| check every page and entry now; repair a page; copy the leader's state | on one server |
| accept the loss of entries after damage, or of what may follow a place the log cannot read, or give up a checkpoint whose read keeps failing, on a single server (section 6.12): for damage, the plan of what would be kept and given up is shown first and accepted as shown, or refused when the log changed since; each is recorded in the store's incident journal before it is done; acknowledge the incidents a start reports; choose a copy after a comparison no majority settles (section 7.5) | on the servers concerned, with the entries or files named |
| export from a store folder with no server running | the command line only |

## 12. Testing

Reliability is decided here more than in any structure above.

**The engine runs in a simulator.** `om-store` reaches disk, network,
clock and randomness only through traits. The simulator implements them in
memory and runs a whole cluster in one thread from a seed, injecting:
crashes at any point, half-written and lost writes, failed flushes, damaged
and misplaced pages, entries and markers, a full disk, delayed, dropped,
repeated and reordered messages, split networks and clocks that jump. A
failing seed replays exactly. After every step it checks:

1. every published version equals a reference model, an in-memory map of
   paths with a lock table, given the same operations;
2. no operation that was answered as stored is ever lost, and none runs
   twice within its session;
3. servers at the same entry have the same root hashes;
4. a view never changes, and never shows an entry that is not committed;
5. every answer to a single request, and to the first request of a
   continued download or read-only transaction, includes every change
   answered before it arrived;
6. no two sessions hold locks that conflict, and no closed session's
   operation runs;
7. an export of a view, imported again, equals the view node by node;
8. a group is seen whole or not at all, and its result agrees with what
   it depended on at the entry that closed it;
9. a restore to an entry equals the reference model at that entry;
10. a server in repair never votes or acknowledges: from the open that
    found the sign, and across a crash from the moment the mark of a
    passed-over copy or the repair record is durable (section 7.5). It
    leaves repair only as section 7.5 says, also when the leader changes
    after its required end was given. No leader is ever elected whose log
    lacks a committed entry;
11. every server starts from any state the faults above can leave, or
    says why not;
12. no damaged blob or page is ever served or exported;
13. a group never completes while another session holds a lock that
    conflicts with the ones it took.

Clusters with a witness, members joining and leaving, state copies, and a
leader lost at each step of each of these are part of the generated
schedules. Checks 2 and 10 are promised for the faults the store finds
(section 6.12), and check 2 only while a copy of the change survives on
a server that the others can reach: finding a loss does not bring an
entry back. When too few copies survive, what is checked is that no
leader is elected without the entry and that the servers concerned stay
in repair and say why. A schedule that injects a fault the store cannot
find (a flushed write that leaves no trace, together with the marker
that recorded it) is checked only against what section 6.12 says of it.

**As built for a cluster** (`om_store::consensus`'s tests): 3 and 5
members, each a store on its own simulated disk, with the network and
the clock simulated in one thread from a seed. A schedule has calm and
stormy phases. The network delays messages by up to an election timeout,
drops, repeats and reorders them, and splits the members; work keeps up
with the clock, the members busy and the messages due drawing steps in
proportion, so that messages arrive when their delay says. On purpose
some do not: one schedule in six runs a network that delivers one message
a step whatever is due, so that deliveries fall far behind their time,
and in storms a message is now and then held back for several election
timeouts. The faults are power losses between steps and inside disk
calls, a process that stops with its cache kept, and failed writes and
flushes: none breaks what a flush promised. A tick a busy member refuses
is dropped in this phase, as one more fault (a slow clock). One schedule
in five gives one member a smaller largest entry (512 bytes) than the
others, and its client writes, now and then, an entry twice that size:
the member refuses it for its size and the leader reports it blocked.
Five election timeouts into the steady phase below, the member starts
again with the cluster's value (the operator's mistake and its
correction, section 7.1), and must catch up. Faults are also drawn where a
rule is at stake: a power loss right after an answer, and a leader cut
off right after it sends its term's first entry, right after a commit,
and whenever another member ends its log with entries of a later term
than the leader's at their place (Raft's figure 8). One schedule in three
churns leaders, with short timeouts and one entry per append. Half the
five-member schedules make a leader return: it is cut off with one
follower whose acknowledgements are held back, the rest elect a leader
that cuts its entries, and it leads again, with one real follower, before
the held acknowledgements arrive.

One schedule in three, drawn from a stream of its own so that the others
are the schedules they would be without it, also draws the faults that
lead to repair (section 7.5), each on a member's disk as it starts and
each leaving what a real disk could leave (they reuse the store's own
test machinery: its damage of the newest copy of `state`, and its disk
with a place that fails every read): the newest copy of `state` damaged,
or unreadable, alone; either with the batch after the marker the other
copy holds damaged, cut short or emptied; and a place right after the
marker's batch that fails every read, alone or with a damaged copy. One
start in ten draws one, one in two right after the member acknowledged
an entry, and then half the time a lost advance with its batch, where a
lost write matters. A place that fails reads stays for the next start
half the time where nothing writes over it, in the log of a fenced member
that stored nothing in that start; it heals in a running member once its
log changes (the place is then past a cut, and a later write over it
would remap it, as a device does); one in `state` lasts a start, since
the open writes a new copy over the slot it passed over (kept longer,
with the other slot torn by a crash, it left no valid copy: seed 1000202
of the review's). Never drawn: a flushed batch lost with both copies whole
and agreeing (section 6.12, "What is not found"), both copies at once (no
valid copy: the member would not start), and anything at or before the
marker or the member's published entry, where the log, or its checkpoint,
cannot be opened short of it (#1227's case, not built). The other faults
make a sign too, now and then: a crash that tears a write of `state` that
covers no new batch leaves a damaged copy beside a log that ends at the
marker, and the member is fenced though it lost nothing (section 7.5).
Where a rule of leaving repair is at stake the schedules draw, in the
fault phase, wherever a member is in repair: a power loss of that member
right before and right after it records its required end, right after
the first entry it stores, and right before and right after it clears its
record (one in eight each), and right after it asks for its required end
(one in twenty: it asks with every append until an answer comes); that
member cut off with its leader from the others right after it asks (one
in eight), so that what the leader writes meanwhile reaches only a member
whose copies count for nothing; its leader cut off alone, for at least
two election timeouts, right after the member took an answer (one in
eight), and one time in two when the end the answer gave, or the entry
the member stores toward it, lies past what every other member holds, so
that the next leader's log may end before it; and an answer held back
(one in three): one time in three its member loses power meanwhile and
the answer arrives once the member, started again, follows that leader
(an answer to a request of an earlier start), in five members otherwise
its leader is cut off and the answer arrives once the member took a
higher term (an answer of an earlier term), and else it arrives up to two
election timeouts late. A fenced member leaves repair only with a leader
in office, so a schedule can still end with a majority fenced. Of 240
seeds, 82 draw the faults that lead to repair: 108 copies damaged and 64
unreadable at a start, 23 tails after them (7 damaged, 8 cut short, 8
emptied) and 74 places at a log's end that fail reads (none is drawn on a
disk whose cache shows other bytes than the device, after a stop with a
write pending, since the open reads the cache); 161 opens found a
passed-over copy with no whole batch after the marker and 117 an
unreadable end (the first count includes signs the crashes made on their
own, in every kind of schedule), and 693 opens came up fenced. Members in
repair sent 2,137 requests for their required end (one at most per
append taken: a member asks again after an answer it cannot compare) and
leaders 1,748 answers; 98 required ends were recorded and 5 lowered by
a later answer whose leader's log ended before them, 6 check points
compared equal, 16 unreadable ends were given up by a leader's cut, and
83 members left repair, 55 of them in a steady phase and 2 on an install
of their leader's state. The faults drawn where those rules
are at stake: 135 power losses of a member in repair, 90 members cut
off with their leader after asking, 91 leaders cut off after an answer
(53 of them while the end they gave, or the entry stored toward it, lay
past what every other member held), and 180 answers held back; 82
answers of an earlier start and 18 of an earlier term reached a member in
repair, each changing nothing. 30 runs ended with a majority fenced,
skipping the steady phase's election and the minority phase, all of them
schedules that draw the faults; before state transfer, in 3 more (seeds
71, 74 and 169) members stayed in repair because their logs no longer
reached their leader's base. Of the 158 schedules that draw none
of the faults, none ends with a member in repair: a member the crashes
alone fenced recovers. No run ends with a leader that cannot commit. Of
the minority phases judged, all 210 took the leader down.

**State copies** (section 7.5, "State, as built"). A member that is down
or cut off while its leader's checkpoints retire the log comes back
behind the leader's base, and copies the leader's state; so does a
member in repair there, once its required end is recorded. Besides what
every schedule draws (power losses, restarts, splits, messages held back,
repeated and out of order, leader changes), the schedules draw where a
copy is at stake:
- a power loss of the member that copies, right before it takes an answer
  (one in thirty) and right before it installs (one in four), and of the
  leader right before it gives an answer (one in thirty);
- a power loss at one of an install's own disk calls (one install in two
  of those that go ahead), drawn among the first 64 calls after it begins
  or, half the time, the first 256 (most installs of these states take
  fewer than 64, one that discards a long log of its own up to 216 seen),
  so that the next open finds the install at any of its steps;
- a deposed leader with a tail of its own (one schedule in three, from a
  step drawn in the first three quarters of the run): a serving leader is
  cut off alone and the client writes to it, while it still leads, as
  many as 16 to 63 entries past where it was cut off; the rest elect a
  leader, which checkpoints as it publishes until its log begins past
  that place; then the split heals, and the deposed leader comes back
  behind, its own log often past the state it is offered.
- a page of an answer damaged in flight (one answer in twenty);
- in one schedule in two, drawn from a stream of its own, the copy's
  messages damaged in flight, after the simulator has checked what their
  sender sent. Half the answers that carry rows of the table have a row's
  root hash replaced by the receiving member's own root of that name,
  where it holds one: the value that passes every check of pages, since
  the member keeps its own tree and asks for nothing of it. One other
  message in three has one field changed, drawn among all of them: an
  offer's member start, copy number, entry (its index, term or hash),
  tree format, number of trees, declared pages or digest; a request's
  copy number, rows or places; an answer's copy number, a row's position,
  name or hash, a row left out, or a page's place; or the envelope's term
  raised or lowered by one, or its start lowered (a start raised makes the
  receiver pass over its sender until the sender's next start passes it,
  a rule of every message that the transport's authentication guards,
  section 7.1, and is not drawn). An answer may instead be sent again
  from an earlier copy to the same member, of any pin, under the current
  copy's number; have its rows replaced by an earlier answer's of another
  copy at the same positions; or be doubled. A member must never install
  a state other than the one its leader pinned, nor elect on one;
- a request held back for three election timeouts, longer than a pin
  lasts unasked (one in forty), so that the pin ends and the leader
  offers a new copy.

What the simulator checks of a copy and an install:
- **Only a copy the rule allows** (copy check, after every step). A
  member holds a copy only of the leader it follows in its term, of a
  state past its published entry.
- **The disk after an install** (install check). The installed entry is
  the committed entry at its index, with its term and hash. Every page of
  the installed trees reads back and checks against the hash its parent
  holds. Both copies of `state` have the marker at or after the installed
  entry. The log begins after the installed entry, or holds it with its
  hash.
- **A committed state.** An install is an applied entry for the record:
  it must be committed (check 4), and its root hashes must be every other
  member's at that entry (check 3).
- **The leader's state** (install check, after every install and again
  at the end of every schedule). A member that installed the state at an
  entry holds, tree by tree, the name and root hash of the checkpoint its
  leader pinned there, as the leader's disk holds it; two leaders' pinned
  checkpoints at one entry are the same state. At the end, every member's
  state at its published entry has the root hashes a member held right
  after applying that entry.
- **Leaving repair by an install** (leave check). A member in repair
  leaves on an install only at or past its required end.
- **Nothing between the install and the clearing** (fenced answer check,
  by both copies). The member votes and acknowledges nothing until its
  clearing is durable.
- **Pins** (pin check). A leader holds a pin only while its core holds
  the copy, for a member it reports behind, asked within the bound, and
  no longer than 64 election timeouts after the copy began. It gives
  pages only from a state it pins and its log still reaches.
- **Pages held** (held check, after every step). A member's page file
  holds pages for a copy only while the member takes one: a copy dropped
  or replaced has given back every page it took.
- **Progress.** The progress check excuses no member behind, and neither
  does the end of a run or the minority phase: a member behind copies the
  leader's state and catches up within its deadline. That deadline adds
  four ticks for every page of the leader's state, and eight election
  timeouts for a copy that has to begin again.

Before the drawn damage of offers and rows (at `fc12ef4d0`, round 3 of
#1896's review), of the 240 seeds, the members made 123 copies from 614
offers. Leaders
gave 584 pages, and 57 copies were installed, 2 of them by members that
left repair on the install. Along the way, 45 power losses hit either
side part way, 13 of them inside an install (in 12 seeds), 6 pages were
damaged in flight, 9 requests were held past a pin's bound, and 31 pins
ended while their member was still behind. Two copies were pinned at
once at most. 22 seeds left a deposed leader behind with a tail of its
own, and in 8 a member began a copy with its own durable log at or past
the offered entry. The longest install took 168 disk calls. With it (at
`a5722d261`), the 240 seeds changed 34 offers and 7 rows of a table in
flight, and 2 complete copies were refused before their install wrote
anything; every member that was behind still caught up.

On `main` before this, 32 runs of the 240 ended with a member behind, 3
(seeds 71, 74 and 169) with a member in repair and behind, and 28
minority phases were passed only because a barrier excused them. Now
none: every member behind recovers, and all 210 minority phases commit.

Over 3,000 seeds not run before (11000000 to 11002999, at `8d43d6472`,
before the drawn damage of offers and rows) the counts were:
- 6,541 offers, 1,334 copies, 6,373 pages given and 672 installs, 23 of
  them leaving repair;
- 28 pages damaged in flight, 390 power losses part way (114 of them
  inside an install, in 103 seeds), 63 requests held past a pin's bound
  and 208 pins ended early;
- 288 deposed leaders left behind with a tail of their own, and copies
  over the member's own log in 98 seeds; the longest install took 213
  disk calls;
- no run ended with a member behind, and all 2,622 minority phases
  committed.

A fixed schedule plays the copies by hand (`copy_behind`), and fails with
none planted if any of its nine cases goes wrong. Of three members, A
leads, M stops while A and B commit 30 entries and checkpoint twice, and
M comes back behind. The cases:
- a page below a root damaged in flight, which M must not take;
- M in repair, A checkpointing at M's required end, so that M leaves on
  the install;
- M in repair, A's state before M's required end, so that M leaves by
  A's entries after the install;
- B elected in term 2 with M's vote while M copies A's state of term 1,
  so that M drops that copy and copies B's;
- every answer of a copy lost for 70 election timeouts, M asking all the
  while, so that A ends its pin at 64 election timeouts and offers a new
  copy of the same state; then the answers flow and M catches up;
- every answer of a copy delivered 25 election timeouts late, so that the
  copy outlasts its pin: A offers the same state again, M goes on with
  what it took under the new copy's number, and installs with one copy
  begun;
- A giving its table with its first row's name changed by a bit and its
  digest computed over it, every page honest (a leader's own mistake,
  which the digest does not hold against): M refuses the install before
  its record; A then gives its honest table, and M catches up;
- the first answer that carries the table's rows reaching M with the
  file's row given M's own root of that name (the narrow re-check of
  round 4, its first case): M drops the copy as it takes the table, its
  digest not the offer's, copies again from the first row and catches up;
- half way through the pages, every request M sends lost for two
  election timeouts, so that A's pin ends unasked and A offers a new copy
  of the same state: M goes on with every row and page it took, asks for
  no row again, and catches up.

Two more play the re-check's other cases. `rows_of_an_earlier_copy`: 256
files, so that the table's first answer carries the files' rows alone,
all M's own; that answer is held back, A changes a file and checkpoints,
and the answer reaches M under copy 3, one bit of its copy number
flipped: M drops the copy by its digest and catches up.
`table_past_a_pin`: 4,095 files (4,096 trees, the most a page file of the
crate's tests holds), an election timeout of 10 ticks, a round trip of
four or five, and a pin scaled from 64 election timeouts to 6, so that
the table takes 16 answers of rows where a pin allows at most 15 (at the
production limit, 160 against 128): under round 4's rule, which asked
for the rows again from the first under each new pin, the copy never
completes in 40 pins; fixed, it completes across several.

Another (`offer_against_its_state`, the fourth review by reading's first
finding) plays an offer whose entry contradicts its state: of three, L
leads term 1; M stops while L and A commit through 36 and checkpoint at
36; L and A make 37 durable and L commits it, A never hearing the
commit; L starts again and wins term 2 with A's vote, its appends to A
lost from then on; M comes back behind, and L offers its checkpoint with
its entry's term raised to 2, a bit of its hash flipped, or its index
raised to 37 (three cases), its table's digest computed over that entry
(a leader's own mistake: changed in flight, the digest drops the copy),
every page honest. M refuses each install before its record; then L is
cut off, and the leader A and M elect holds 37. Planted
(`OfferUnchecked`), M installs: with the term raised, A grants M its
vote, since (term 2, 36) outranks (1, 37), and M leads without committed
entry 37.

A second fixed schedule (`copy_over_own_tail`, the review by
experiment's) copies over a member's own log past the state: M leads
term 1 and, cut off, appends 60 entries of its own; A leads term 2 with
B, commits 30 and both checkpoint twice; M comes back behind, and its
install discards its log while its marker lies past the state. Whole,
and with M's power lost at each of the last 60 disk calls of its copy
and install, M starts again and catches up.

A third (`copy_overtaken`, the second review by experiment's) has the
member's own publishing pass a copy part way: of three, A leads term 1,
entries through 27 are committed everywhere, M is cut off while A and B
go on through 40 and A checkpoints at 37. By hand, an append of A's that
M refuses shows committed 40; A's offer of its checkpoint reaches M,
which begins the copy and takes A's first answer; A's next answer is
held while A's entries 28 to 30, 35, 36, 37 or 40 reach M first. At
each, M drops the copy at its first publish past 27, takes the held
answers as answers of no copy, asks its store to install nothing, and
then catches up by A's entries.

The store's own tests cover ten more things:
- **A crash at every disk call** of a copy's pages and of an install,
  under every fate of what was not flushed, for three members: one whose
  log ends before the installed entry, one whose own log runs past it
  (its marker past it until the install's last step), and one whose log
  holds it and is kept. After each, the member opens on its old state or
  on the installed one, each whole, with the root hashes of its entry and
  no record left. Without the record, a crash after the install's
  checkpoint leaves a member that cannot open.
- **A crash at every disk call of the open that finishes an install**,
  under every fate, for a record that discards the log (61 calls) and one
  that keeps it (154). The install is cut after its checkpoint, before its
  step 4, both copies of the older checkpoint still on disk. After each,
  the next open comes up on the installed state, whole, with no record
  left and only the install's checkpoint on disk. Cuts land inside the
  open's step 4, and between it and the log's step with the record still
  in `state`. Without the open's step 4, the older checkpoint stays.
- **Damage after a cut install ends as after a whole one.** The install
  is cut at every disk call, by a power loss under every fate or a failed
  write or flush, in the three members' shapes. Where the next open comes
  up on the installed state, the member acknowledges entries after it,
  then the install's checkpoint is damaged: both copies of its
  superblock, or its first meta stream page. Each of the 588 ends equals
  the same damage's after an install that ran whole: the open and the
  plan refused, nothing offered to give up. Without the open's step 4, a
  cut from the install's first superblock copy to the end of its step 4
  left the older checkpoint: the plan and acceptance the messages name
  brought a member whose log the install discarded up at 13, out of
  repair, its entries 13 to 35 given up (112 ends), and a member that
  kept its log fell back and replayed it (56).
- **No record, no install.** A member that loses, with the newest copy
  of `state`, the batch after the surviving marker, its newest
  checkpoint past that marker, fails to open as before state transfer,
  rather than discarding its log and forgetting what it acknowledged.
  With the open's finishing planted to go by that shape, the same disk
  comes up out of repair at the checkpoint, having forgotten 22 to 25.
- **A failed install's record is never obeyed.** An install whose read
  of a new root fails drops its copy; the member then appends the
  leader's entries 13 to 40 itself, checkpoints at 30, the state's own
  entry, and restarts, and opens at 40 with every entry. So it does with
  the record left in place, and with a restart right after the failure:
  no checkpoint of the install's process takes the number the record
  names, and the open after a restart clears the record before any
  checkpoint can.
  Planted with that number shared too, the member's own checkpoint
  matches the record, and the open comes up at 30 out of repair, having
  lost 31 to 40, which were committed.
- **A damaged log after a crash in its install still opens.** At every
  disk call of a copy and install that leaves its record, the log's last
  batch damaged after the crash: under a record that keeps the log, the
  open that fails points to the acceptance, and the acceptance opens the
  store (on the installed checkpoint at the crash points after it), then
  the next open; under a record that discards it, the plain open
  finishes the install, and a plan or acceptance of damage to that log is
  refused, saying so.
- **Abandoned copies give back their pages.** Copies dropped after each
  of their first answers leave the page file's end, held and promised
  pages where they were; planted, the pages stay held and the file grows.
- **Kept pages are read.** A page the copy would keep of the member's
  own, damaged on its disk before the copy, is asked for, and the
  installed trees read back whole from the device; planted to keep it
  unread, a tree of the installed state fails to read.
- **Hostile answers.** The member refuses each of them:
  - a page that does not hash to what its parent names;
  - an unknown format version;
  - a level past 40, or not one below its parent's;
  - a page of the wrong kind for its place;
  - an empty or short region;
  - a row out of its turn, or a page not asked for.

  The copy then completes from honest answers.
- **Places the pin does not hold.** The leader answers no place its
  pinned state does not have.

A core-level test holds the rule for taking an offer: its bound by the
committed position the offering leader has sent in its own term (not
another leader's), a new copy of the same state going on with what was
taken while one of another state begins again, and a copy dropped at
the member's first publish past the version it began on. A store test
holds a copy's declared pages at their edge: exactly the pages the copy
asks for complete it, one fewer drops it. Another core test holds the
messages' bounds.

What is committed is the simulator's own record, taken from the disks
and not from any member's core. Each term has one chain: every entry of
term `t` that any member's disk held while its `state` recorded `t`,
read from that disk when the member gained it; two different entries of
one term at one index are a breach. The record also keeps how far each
member was seen to hold each term's chain while its `state` recorded no
repair (what a member in repair stores counts for nothing, section 7.5),
and keeps it after the member goes down, is cut or enters repair. A member's position is counted only when what its
disk reads shows the entry there (the checkpoint's entry, when it is the
log's base), with the hash counted. An entry of term `t` is committed
once a majority have held that chain through it, and so is every entry
before it. A position a majority reaches inside the record must have its
counted hash and be the recorded entry; past the record, the record
grows from a disk that holds the chain that far, its entry there
compared with the hash counted. Its limit: a member is seen only
when a step involves it, so an entry held for less than a step is not
counted, which can only delay what the record calls committed. After
every step it checks:
- that a term has at most one leader;
- that a leader decides an entry is committed only once the disks show
  it, and that it is the entry they show;
- that no leader is elected whose log lacks a committed entry;
- that a leader keeps every entry of its log while it leads;
- that two logs agree wherever they hold an entry of the same index and
  term, compared each time either gains durable entries: walking down
  from the top of the range they share to the highest index where both
  hold an entry of the same term, whose chain hash covers everything
  below; an entry the walk meets that cannot be read, or is missing, is a
  failure, and an empty shared range a pass;
- that the committed position a member records, and every entry it
  applies and publishes, is a committed entry (check 4);
- that every member's state after the same entry has the same root
  hashes, compared after every entry applied, while running and while
  an open replays (check 3);
- that a held view reads what it read;
- that whatever a member sends agrees with what its disk records: the
  term `state` holds; the vote it holds when it grants one; the last
  entry a vote or pre-vote request gives, which must be the sender's
  durable entry; and an acknowledgement, which must lie within what the
  append it answers checked (from the entry it named to the last it
  carried), at or before the durable entry, and be that append's entry
  (the one it carried, or for the entry it named, of the term it gave):
  on the disk, at the log's base the checkpoint's entry, and before the
  base the entry the record holds committed;
- that a vote is granted only in answer to a request the voter received
  from that candidate in that term, and only to a log as up to date as
  the voter's durable log and not ending before its committed position,
  as the two disks say;
- that a leader that serves, after every step, has as its `empty` entry
  an entry of its own term that the record holds committed, and has
  published it, and that its term opens with that entry and it is of
  the `empty` kind (as the disks showed the term's first entry when it
  was written, which the record keeps after logs retire it); and that
  the leader of the newest term serves only with
  a state that holds every entry committed before its term (a deposed
  leader that has not heard yet may serve with less, section 7.1);
- that while the network is healthy (no fault drawn, no split, every
  member up, delivery keeping up) and one leader leads the newest term,
  every follower comes to hold the leader's durable entry, as it was when
  the watch began (its target), by a deadline fixed then, which later
  writes do not move, and a follower in repair must also have left it
  by then (its `state` records no repair). A follower the leader reports
  blocked is exempt only once the disks confirm it: the entry it refused
  is in the leader's log and larger than its own largest. Being behind or
  in repair exempts nothing: a member behind copies the leader's state,
  and a member in repair recovers from the leader in office (section
  7.5). The deadline is six
  election timeouts and ten ticks, plus a round trip of the slowest
  healthy network (four ticks) for each entry of the follower's log past
  where the two logs meet on the disks, which a probe may have to step
  back over one at a time, and for each batch it lacks from there, and
  for a follower in repair a heartbeat and one more round trip, its
  request for its required end, and for a follower whose log meets the
  leader's nowhere the leader still holds, four ticks for each page of the
  leader's state and eight election timeouts for a copy that begins
  again; the watch arms a new target from each target reached, so it
  holds while writes go on (the progress check);
- that in the steady phase below a leader is in office within an
  election's bound (the election check);
- that every server starts (check 11);
- that every error a member's store returns follows a fault its disk
  injected during that very call;
- that a member in repair (section 7.5), as its core says, as it came up
  at a start it has not left repair since, or as either copy of `state`
  on its disk records, sends no vote grant, no pre-vote grant and no
  acknowledgement, and answers an append of its own term only with
  `Fenced` or, for an entry past its largest, `AppendTooLarge` (the
  fenced answer check), seen as it sends, the copies read from the device
  whatever the member and the simulator's bookkeeping say: a member that
  leaves repair sends its first vote or acknowledgement only once both
  copies are cleared, and a clearing that returns has cleared both;
- that a member in repair stores nothing, its log ending where its start
  left it, until both copies of `state` record a known required end (the
  store check);
- that a member in repair takes only the answers the rule allows and
  records the required end they give (section 7.5): an answer of its term
  from the leader the simulator's record names for that term, which the
  member follows, naming its start, leaves its core with that answer's
  end when the end was not yet known or the leader's log ends before it,
  and an answer of an earlier term or start, or not of that leader,
  changes nothing in it, neither its end, what it checked, nor its
  actions (the end check, seen as the answer is taken);
- that a member clears its record only as section 7.5 says, judged
  before the clearing runs, by the simulator's own record and the disks,
  not the member's word (the leave check): both copies of `state` record
  a known required end; that end is no lower than the simulator's own,
  the lowest end of the answers delivered to the member since it entered
  repair that the rule allows (of a term at least the member's when
  delivered, from the leader the record names for that term, naming the
  member's start then); the member's durable log reaches it; and its
  log, at the later of that end and the two logs' bases, holds the entry
  the record holds there of the log of the leader of the member's term,
  read from that leader's disk while it led that term (by the hash chain,
  every entry before it too);
- that the term a member's open reads is never below one its `state`
  recorded before (the term check: a term is in both copies once its
  update returned, section 6.1);
- that a leader counts, toward a commit, no more of a follower than the
  acknowledgements of its own term and start, from the follower's latest
  start, said: what a member in repair says it stored counts for nothing,
  and neither does a stale acknowledgement (the count check, after every
  step of a leader);
- that the first message a member releases after a start that found a
  sign, or came up fenced, finds the repair in both copies of `state` on
  its disk (the record check: recorded before the member answers
  anyone);
- that a fenced member asks for no vote or pre-vote, and is never a
  pre-candidate, candidate or leader, and never serves (the fenced role
  check);
- that a member's open that found a sign, a passed-over copy with no
  whole batch after the marker or an unreadable end, comes up fenced (the
  sign check);
- that a member that came up fenced at a start comes up fenced at every
  later one, across stops, power losses and crashes inside its opens,
  until it has cleared its record (the fence kept check); a clearing a
  crash cut short may land or not, and either is accepted at the next
  start. A member counts as fenced for the first two checks from the
  start at which it came up so until the clearing has run, whatever its
  core says;
- that a member holds a copy of its leader's state only as the rule
  allows, that an install leaves the disk as server-storage-format.md 6.8
  says, and that a leader pins and gives a state only as section 7.5 says
  (the copy, install and pin checks, "State copies" above).

The progress check needs writes while the network is healthy: in a calm
phase the client writes only now and then, and the settle phase below
writes nothing, so a follower left behind only while writes go on would
not show. After the faults stop, every run therefore has a steady phase:
every member starts, every member that believes it leads stops and
starts again (a deposed leader that has not heard yet too), and until a
leader is in office whose whole campaign, pre-vote and vote, ran after
that, every message takes the same number of ticks, as long as it may be
for a vote's round trip to take fewer ticks than the shortest timeout
(half the timeout, less half a tick, rounded down: 1, 4 and 7 ticks for
timeouts of 4, 10 and 16). The simulator marks each message sent under
that timing, an answer to a vote or pre-vote request only when the
request went under it too. A leader ends the opening election only if
it stood on pre-vote grants that were all marked. One whose campaign
counted anything of the faults' network (votes asked before the phase,
or a pre-vote grant asked or answered before it, which a pre-vote asked
again for the same round still counts) stops and starts again, and the
election goes on. Each steady phase thus judges an election near the
limit of the timing section 7.1 states, and checks that no candidate's
timer runs out while a marked grant of its vote is on its way, which
that timing rules out: the grant arrives two delays after its candidate
stood, fewer ticks than any timeout. The check goes on after the
opening election has ended, for a candidate that lost the race while
such a grant was on its way. A request or an answer sent outside that
timing, before the phase or after its opening election, is not judged.
At a timeout of 4 the delay is one
tick: one round trip takes two ticks, the pre-vote's and the vote's
together four, so a member that does not restart its timer on standing
has its votes processed after the tick a timeout drawn at 4 falls due,
and the seeded runs find it there too: of 240 seeds with that plant, 115
fail, all by this timing check, 50 of the 142 schedules with a timeout
of 4, 31 of 52 with 10 and 34 of 46 with 16 (106 while fenced members
could not leave repair, 126 before part 2's faults: where members are
fenced, fewer elections run). The fixed test below holds it on a
network that delays every message two ticks. Then
the client writes on every tick for twenty election timeouts (after five
more for the member with a smaller largest entry, which then starts
again with the cluster's), on a network that drops nothing and delays
every message by one or two ticks. So appends to one follower cross, and no
answer arrives before the next entry's append has gone out: the history
in which round 2's rule left a follower behind. The phase must also have
a leader: a leader of the highest term any member has must be in office
within an election's bound of the phase's start and of any leader's fall
(the election check). The bound is measured, and depends on how many
members may vote, those free of a repair, since fewer voters leave fewer
to break a tie: with two voters of three, or three of five, any second
member that stands within a delay of the first splits the vote. Bare
cores (`election_ticks_by_voters`), a leader in office that its
followers have heard for a while, then restarted as the phase restarts a
leader, its messages in flight still delivered, every message taking the
phase's longest delay at the timing (the opening election's, 4 and 7
ticks at timeouts of 10 and 16; at 4, whose opening delay is one tick,
the later network's one or two), and the cores carrying their timers and
messages from one attempt to the next: over 200,000 elections of each
case, the ticks from the restart to a leader in office (a leader of the
highest term any member has, the election check's own condition, by one
shared predicate), largest seen,
exceeded by 1 in 10,000 and by 1 in 100,000 elections, at timeouts of 4,
10 and 16, are 79/62/71, 329/215/284 and 600/391/497 with three voters of
three; 231/141/169, 651/465/569 and 1189/827/1019 with two of three;
92/66/88, 292/202/252 and 595/354/470 with five of five; 140/105/124,
382/319/376 and 776/569/699 with four of five; 315/221/273,
1063/760/878 and 2308/1361/1682 with three of five. Each case's deadline
is half again the largest seen, rounded up to ten ticks: 120, 500 and 900
ticks with three of three; 350, 980 and 1790 with two of three; 140, 440
and 900 with five of five; 210, 580 and 1170 with four of five; 480, 1600
and 3470 with three of five: an empirical choice, which says nothing of
how rare a longer election is. The bound it replaces (eight
attempts of a timeout and two round trips each, more for fewer voters, by
the share of failed attempts raised to the number of attempts) was a rule
of thumb: a failed pre-vote uses time without raising a term, and a split
vote leaves the next attempt the timers and messages of the one before.
With all members voting it was passed by 3 and 4 of the 200,000 elections
of three at timeouts of 10 and 16 (a seed of the review by experiment,
1001340, failed it with two voters of three). A tie-break between
concurrent pre-candidates would remove most of the splits
([#1238](https://github.com/OpenMaker-Dev/openmaker/issues/1238)). The longest time without a leader the runs measure,
in attempts, is given with them. At the phase's close the writes go on until every member has
its verdict under a leader in office: a target reached, or the disks
confirming it behind, blocked or fenced (a target dropped because the
leader changed is armed again under the next one). A steady phase that
opens with a majority of members fenced, as their disks say, has no
leader to elect (fenced members neither vote nor stand) and nothing to
judge but what every step checks. The election and progress
deadlines bound the close, so every steady phase ends with a verdict on
every member or the run fails; none is excused. The deadline is the
simulator's, not a measured latency. It first counted only the entries a
follower lacked, and a long run found a follower whose log diverged for
a dozen entries of a dozen terms (leaders churning): each refusal could
step back one entry, slower than that bound but not stuck.

At the end the faults stop: one leader must serve, and every member must
leave repair and hold and publish everything committed. A member behind
the leader's base copies the leader's state on the way; a member behind
and in repair leaves repair by the copy. With a
majority fenced no leader is asked for, and the run passes on the checks
every step made, the fenced counted. Where the leader in office and the
members not fenced are fewer than a majority, the leader
cannot commit its last entries, its `empty` perhaps among them, so that
it may not serve: each of those members must hold its log and what it
committed, and no more is asked. Then a minority goes down for
good: the fenced members first, as part of the minority the cluster can
lose, then the leader if the number allows, then the lowest-numbered
others; the rest must elect a leader that serves, or keep the one in
office, and commit a new entry. With as many fenced as may go down (one
of three, two of five) the leader stays up, and the run checks that the
cluster goes on committing without the fenced, but not an election after
the leader's loss; the runs of each kind are counted. A survivor behind
the base of the log that would have to send it what it lacks copies that
leader's state, so no run is passed on such a barrier any more.
Only where more members are fenced than may go down, as their disks
record, is the phase skipped, counted: whoever goes down, what is left
cannot elect.

Fifty-seven planted defects (`consensus::Plant`) each name the checks they
must break, and each must be found by one of them: thirty-eight by a seed
of the default run, and nineteen by a case of a fixed schedule (below):
seven of leaving repair and twelve of copies. A leader counting a success of an earlier term needs
the returning-leader history and then an acknowledgement past the new
`empty`; since the count check bounds a leader's count by the
acknowledgements of its own term and start, it sees the wrong count
itself, and 20 seeds of 240 find it (the first 5), where 5 did (the first
15) when only a commit before the disks showed it. Its guard is still the
fixed returning-leader test, which plays that history by hand and fails
with the plant in. Seven plants of leaving repair need a history the
seeded runs draw too rarely to rest on, though the faults drawn where
their rules are at stake make it likelier: an answer of an earlier term
taken (3 seeds of 240), and one of an earlier start (11, the first
21), a required end left as it was when the leader's
log ends before it (5), leaving with nothing checked against the leader
(9), what was checked against an earlier term's leader kept after a
higher term (none: it needs a later leader on another branch of the log,
whose first append the member refuses), leaving while the log ends at a
place it could not read (none) and an answer it cannot compare counted
(none). The seeded runs only measure them; each must be found by a case
of its fixed schedule, whatever the seeds find. That schedule (`across_two_leaders`), the first review's,
runs five members A, B, C, D and M with real stores, appends of two
entries, a timeout of 40 and every message delivered by hand: A leads term
1, its `empty` entry committed everywhere; M starts again with a place
after its marker that cannot be read; A writes entries 2 to 6, which reach
no one else; M asks twice, takes one answer (its end 6) and the other is
held back, given before A's writes (end 1) or after them (6); A stores 2
to 5 at M; B leads term 2 alone, starts again and leads term 3 with C and
D, M taking term 3 from B's vote; then, in each of the 20 orders of B's
first append to M, M's request, B's answer (in that order among
themselves), A's held answer and a restart of M, both ways, everything
flows until M leaves. B's first append is refused at M, whose entry 2 is
A's, so what M checked against A is still there when B's answer lowers its
end to 3. With nothing planted every order leaves, M holding B's log
through 3, every check holding; four plants are found by 10, 40, 20 and
10 of the 40 orders (an answer of an earlier term, an end not replaced,
leaving unchecked, an earlier term's evidence kept), by the end check,
the end check, the leave check and the leave check. An answer of an
earlier start has a schedule of its own (`answer_of_earlier_start`):
three members, M started again with a place after entry 1 it cannot read
asks, its leader's answer is held, M starts again, hears that leader and
asks again, and the held answer then arrives; it must change nothing, and
planted the end check sees M take it. A sixth, a member that leaves while its log still
ends at a place it could not read, has a schedule of its own (the
schedule of a review by reading, `unreadable_end_left_behind`): three members, entry 1 committed
everywhere, M started again with a place right after it that cannot be
read; A's heartbeat gets M to ask, and A's answer gives the end 1 and the
entry 1, which M compares equal before any cut. Either A's next
heartbeat checks M's last readable entry, and the cut and its flush let M
leave without another answer, or A stops right there: in repair M stands
for nothing and nobody is elected until A returns, while planted M leaves
at the comparison, is elected with B's vote and its store refuses its
`empty` entry. Both cases find the plant: the election by that refusal,
the other by the schedule's own check that M stays in repair until the
cut. A seventh, an answer whose entry the member cannot compare counted as
its term's answer, has one too (`answer_past_own_checkpoint`): three
members; M, started again with a place after entry 1 it cannot read,
records the end 2 it does not hold yet; A writes 3 to 10, large enough to
fill M's first segment, B commits them, A sends M 2 to 10 in one append,
and M loses power after its flush, before its clearing; it opens with its
log through 10 and nothing checked in memory, asks at 2, and that answer
is held while M checkpoints twice and retires entry 2. Delivered then, it
names an entry M no longer holds; with the leader idle M must ask again
and leave, and planted it stays in repair, which the progress check finds
(the leader in office on a healthy network, M short of leaving by its
deadline). The seeded runs draw each step of that history but hardly
their order: an answer held past the member's own checkpoint, with no
entry written after it. Nine plants of copies are required of a case of
the copy schedule (`copy_behind`, "State copies" above), each found by
the case of its own, and by few seeds of 240 or none:
- a copy kept across a higher term (22 seeds, the first 16, case 3);
- an install of what is taken before the copy is complete (1, case 0);
- a page taken without its hash compared (none: the seeds damage a page in
  flight 6 times in 240 runs; case 0);
- leaving repair on a state before the required end (2, case 2);
- leaving on a state of an earlier term's leader (22, case 3: the copy
  kept across the term is the copy check's finding before any leaving);
- the acknowledgement that follows the install before the clearing (2,
  case 1);
- a copy dropped that keeps the pages it took (12, the first 16, case 3,
  once M's copy has taken pages);
- a pin with no bound on its age (none, case 4);
- a copy of the same state begun again from nothing after its pin ended
  (none, case 5: M never catches up).

Two more are required of `copy_over_own_tail`: an install that writes
no record before its checkpoint (by the start check at 17 of its 61
crash points: M does not open; and by 4 seeds of 240, the first 32, now
that the seeds cut installs short and leave deposed leaders behind), and
a log kept across an install because it reaches the state's index,
though it holds another entry there (the install check; 6 seeds of 240,
the first 32, five by the install check and one by the start check).
Round 5 of #1896's review added four plants of copies. A copy whose
table is taken without its digest compared (`DigestUnchecked`) is
required of the seeds, through their drawn damage of copies, and of
`copy_behind`'s case 7 and `rows_of_an_earlier_copy`, both of which find
it by the leader's-state check: the member installs its own stale tree.
A copy continued under a new pin that asks for its rows again from the
first (`RowsComparedAgain`, round 4's rule) is required of
`copy_behind`'s case 8, and `table_past_a_pin` shows it never completing
its copy. The install's room measured against the member's table now
(`RoomOfOldTable`) and held only after the record (`RoomAfterRecord`)
are held by the store's tests of an install's room, which find both.
One more is required of `copy_overtaken`: a copy kept while the member
publishes short of its state, dropped only once publishing reaches it,
whose install its store then refuses and the member stops (by the store
check at 3 of its 5 orders: the member publishing through 30, 35 and 36
before the copy's last answers; none of the seeds).

The other five plants of copies are found by 41 to 50 seeds of 240, the
first 10, and are required of the seeds. The plants:
- a vote answered before it is recorded; the term recorded with a vote
  but not the vote; a follower answering an append without recording the
  leader's term; an acknowledgement sent before its flush (what a member
  sends against its disk);
- a vote granted without the up-to-date rule, and with only its last
  index or only its last term compared (the grant check);
- a leader committing an earlier term's entry by counting; a leader
  counting a success of an earlier term (a commit before the disks show
  it, a leader elected without a committed entry, or a follower never
  sent what it lacks);
- a follower acknowledging its last entry, not the last the append
  checked (what a member sends against its disk: the acknowledgement
  against the append's interval and chain);
- a leader taking a refusal only if it answers the last append sent,
  round 2's rule (the progress check, in the steady phase);
- a follower recording a committed position past what it checked (the
  recorded committed position);
- a follower cutting from the entry before the first that differs (a
  refusal by its store);
- a follower publishing what is only durable, and as far as the
  leader's committed position (what it applies);
- a leader serving before its `empty` entry is committed, and a new
  leader opening its term with an ordinary entry in place of its `empty`
  one (the serving check);
- a member that stands without restarting its election timer (the
  election check);
- a leader that keeps a follower blocked when it starts again with a
  larger limit (the progress check, in the steady phase);
- a fenced member that grants a vote, that grants a pre-vote, and that
  takes its leader's entries and refuses or acknowledges them as any
  follower does, its required end known or not (the fenced answer check,
  as it answers, or the store check, as it takes them);
- a fenced member that stands when its timer runs out (the fenced role
  check);
- a passed-over copy with no whole batch after the marker whose mark is
  removed with no record and no fence (the sign check);
- a repair recorded only after the start's first answer has gone out
  (the record check, at that answer: 73 seeds of 240; in 6 more the
  member starts again before answering anyone, the late record never
  comes, and only the fence kept check sees it, which counts as not found
  by the plant's own check);
- a record cleared by a start that finds no sign (the fence kept check);
- an unreadable end that fences its own start and is never recorded (the
  record check at the member's first answer, or, when it starts again
  before answering anyone and the place then reads, the fence kept
  check);
- a required end taken from an answer of a term below the member's, and
  from an answer to a request of an earlier start (the end check as the
  answer is taken, or the leave check: an end lower than the rule
  allows), recorded only after the first entry stored (the store check),
  lowered by a restart to the marker's index (the leave check), and left
  as it was when the leader's log ends before it (the end check);
- a member that leaves repair once its appended log reaches its required
  end, before it is durable, that leaves once its durable log reaches it,
  with nothing checked against the leader, and that keeps what it checked
  against the leader of an earlier term after a higher term (the leave
  check); and one that leaves while its log still ends at a place it could
  not read (a refusal by its store, of its own `empty` entry once it is
  elected); and an answer it cannot compare taken as its term's answer
  (the progress check: behind an idle leader it never leaves);
- a member that sends the acknowledgement that follows its leaving before
  the clearing has run (the fenced answer check);
- a leader that counts what a member in repair says it stored as an
  acknowledgement (the count check, or a commit before the disks show
  it: what a member in repair holds is not counted there);
- a term recorded alone in one slot of `state`, as a marker advance is
  (the term check);
- of copies (section 7.5, "State, as built"):
  - a copy taken of a state not past the published entry, and one kept
    across a higher term (the copy check);
  - an install of what is taken before the copy is complete (the install
    check, or the page file's refusal of a tree whose root was never
    received);
  - a page taken without its hash compared with its parent's, a log kept
    across an install it does not connect to, and an install that leaves
    the marker where it was (the install check; a log kept that does not
    connect fails the member's next start in 9 seeds of 240 too, which
    counts as not found by its own check);
  - a pin released as soon as the copy is offered, pins never released,
    and a pin with no bound on its age (the pin check);
  - a copy dropped that keeps the pages it took (the held check);
  - a copy of the same state begun again after its pin ended (the
    schedule's own check: the member never catches up);
  - an install that writes no record before its checkpoint (the start
    check, after a power loss part way), and a log kept across an
    install by the state's index alone, not its term and hash (the
    install check);
  - leaving repair on a state before the required end (the leave check),
    or on a state of an earlier term's leader (the copy check, the copy
    being kept across the term);
  - the acknowledgement that follows the install sent before the clearing
    has run (the fenced answer check).

Eleven are measured but not required, and a fixed test holds each: an
open that finishes an install by the shape of the disk with no record
of one, and a page a copy keeps of the member's own without reading it,
which no seed reaches (none loses a batch past a checkpoint with the
only copy of `state` that records it, or damages a member's own page
before a copy keeps it) and a store test holds (above); an offer taken
past the committed position its leader has sent, and a copy past the
pages its offer declared, which only a lying leader makes, held by the
core test of taking an offer and the store test of a copy's declared
pages; an install's record
left on a failed install, alone and with its checkpoint number shared,
which needs a read that fails at a new root's read-back and the member
catching up by itself, and the store test of that history holds (the
first alone loses nothing: no checkpoint of the install's process takes
the number the record names, and the next open clears the record before
any checkpoint can); a
leader counting a success past what it sent (only a member that lies
claims more than it was sent), and a leader taking a size refusal of an
entry the follower acknowledged (a follower that follows the protocol
refuses before it takes anything, and a new start makes the leader forget
what it acknowledged, so it never sends one), each held at the level of
the core; a fenced member that serves, which no seed can reach, since a
fenced core never leads, and which a core-level test holds; the fence
taken away whole (the member's open records the possible loss as a single
server does and goes on, as before part 2), run with the fence's own
checks off so that the checks of consensus must find what it costs, which
needs a double fault followed by the right election and is found by 5
seeds of 240, the first 75, by the completeness check (its guard is the
fixed schedule below); and a leader that counts a fenced
member's answer as hearing from it, which costs nothing on a network
split in two sides, the only kind the simulator draws, and which the
fixed test of one cut link holds. The checks that a leader keeps
its entries, that logs match, that states are equal, that held views
keep reading and that every server starts have no planted defect. Nor
are four rules checked whose breach only disturbs on these disks: a
pre-vote that raises the asker's term, a pre-vote granted while hearing
from a leader, a leader that keeps leading without a majority, and the
start count ignored, which only lengthens the time a leader counts a copy
a restart lost: safety rests on the fence (section 7.1, "A restart that
loses a flushed, acknowledged entry"). Fixed schedules check, at the level of the core or on
the members themselves, a reply that answers no request or claims more
than was sent, every check of a message's shape (one message breaking
each relation of section 7.1's list alone, which changes nothing, the
receiver's start record included; random schedules send no malformed
message, so this test is their only guard), a refusal that
arrives twice, a follower behind by entries larger than its log takes in
one write, a member's refusal of everything after a failed operation, a
leader that returns after it was cut and must not count an
acknowledgement of its earlier term, and round 3's schedules: a follower
whose every refusal is overtaken by a newer append while writes go on
(it catches up; under the planted round 2 rule it stays where it was), the
same with the other follower stopped once the first is left behind
(commits go on; planted, they stop), an old refusal at the leader's base
(not behind), a heartbeat between each step back and its refusal (seed
190's loop does not return), a follower given a lower `max_entry`
(blocked, sent only empty heartbeats), and a member refusing to open
below the largest entry its log holds; and later rounds' schedules: a
size refusal counted only for an entry carried and not acknowledged, a
blocked follower that starts again with the cluster's limit and catches
up, elections on a network that delivers every message two ticks late
(a leader within 100 ticks; with the timer not restarted on standing,
none in 400), the timing rule of section 7.1 at its boundary (five
members, a timeout of 4, one tick a leg, answers on either side of the
tick the timeout falls due), a steady phase opening while a deposed
leader still believes it leads, while a campaign is under way, and with
a pre-vote's grants from before it due when it opens or after the
member asked again for the same round (each time a new election runs
under the phase's timing), a vote asked just before the phase whose
grant comes back after its candidate's timer ran out (not judged, and
every check holds), two candidates of one term in the opening election
where the first wins and the other's timer runs out with a grant on its
way (caught with the timer not restarted on standing; without that
plant every check holds), and the checker's own hand-built
cases for the commit record, an acknowledgement at the base and an unconfirmed report of
behind; and part 2's: a member that acknowledged entry 3, which its
leader committed with it, loses its newest copy of `state` and entry 3's
batch at a restart while the leader is down; without the fence it is
elected with the third member's vote, neither holding entry 3 (the
completeness check), and with it no leader is elected until the old
leader returns, which then leads and commits with the third member (one
fenced member of three costs nothing), and the member recovers from it:
it asks for its required end, records it before it stores anything,
stores the leader's log, and leaves repair holding entry 3 again, both
copies of its `state` cleared, its first acknowledgement ending the
leader's report; and in the same history, the third member's start
finding an unreadable end before the old leader returns, two of three
are fenced: no leader is elected once it starts again, neither fenced
member recovers, nothing more is committed and nothing committed is
lost. The repair outlasts a crash at every step of
the open that records it, each settled three ways: after a passed-over
copy with no whole batch the copy the next open reads holds the mark or
the record and that open is fenced; after an unreadable end the next open
is fenced while the place cannot be read, and once it reads, exactly
when the crashed open had made its record durable, judging the log as it
reads it otherwise. A fenced core refuses a vote and a pre-vote, records
a higher term, answers an append with `Fenced` taking nothing while its
required end is not yet known and asks its leader for it, does not stand
and does not serve; a leader takes `Fenced` only for an append it sent,
reports the member and sends it only empty heartbeats, across its
restarts, until it acknowledges an entry; a member that restarts into
repair is reported by its first `Fenced`, also when another message of
the restart reached the leader first (#1506); a member reported in repair
counts not toward staying in office, however recently it answered (the
leader steps down at its next tick; with round 0's rule planted it
stays), and a `Fenced` of a start in which it acknowledged an entry is
old and changes nothing. A member in repair takes an answer for its
required end only from the leader it follows, of its term and start,
records it first, replaces it only by a lower one, and leaves on a check
point compared equal; what it checked against an earlier term's leader
counts for nothing in a later term (planted, it leaves on it). A member's
store records a required end only in repair, in both copies of `state`,
keeps it across a restart, and clears the record only once the log is
durable through it; `state` writes a known, lowered and cleared end to
both slots and refuses to make a known end unknown again, and a term
recorded alone to both (planted, one). The relations test plays each
relation of `Fenced`'s finding and of `EndReply` broken alone. The schedule
across two leaders (above) holds, in all 40 of its orders with nothing
planted, that a member in repair leaves holding the current leader's log
through its lowered end. And the simulator's own placement of a fault
right after the marker's entry follows the batches as the log's walk
finds them: on a segment a cut wrote into, the place after an entry is
where the next batch the walk reads begins (the first review found the
helper stepping over a batch a cut had written inside an earlier one,
on `main`, so that a fault could land inside the live batch and fail a
member's open). Of five bare cores, two fenced, a leader cut off from one
unfenced follower, on a link cut both ways, steps down, and the follower
that still heard it is elected and commits (the review by experiment's
cut link; with the fenced members' answers counted as hearing, the old
leader stays and nothing more is committed). And a measurement, not a
test that fails: elections of bare cores by the members free of a repair,
the ticks they take to elect, from which the bound above is set. Checks 1, 2, 5 to 9, 12 and 13 are not run on a cluster
yet.

**Both engines behind one server.** Every server test runs against both
engines, and generated request sequences are sent to both through the real
connection code, with replies compared byte for byte. Both runs take the
host clock, connection ids and nonces from the same seeded source, so
replies that carry them are comparable. Built so far, while the store
engine only reads: the reads of `om-server`'s test servers are answered
also through a store copy of the file and compared, each at the version
the copy holds and where a copy can be made (section 5, "Views", the test
view, which counts what it compared and what not), so its tests that
only read run their reads against both engines; and
`tests/store_engine.rs` hosts files on the store engine itself and
compares its answers to a client's writes with a read-only file's on the
file engine, byte for byte. Generated sequences are not built.

**FileMaker.** Exports pass FileMaker's consistency check
(hbam-writer.md 8) and open in FileMaker Pro. The runs of section 14 use
FileMaker Pro against a cluster.

**Measurements** go to `docs/performance/` with their method: commit
latency and throughput by file size, memory, restart time, and the same
for the file engine.

## 13. Alternatives not taken

| Alternative | Why not |
|---|---|
| PostgreSQL or another outside database as the store | The maintainer wants no dependency on an outside project for storage; the protocol needs the file's own bytes and key order, which an outside store would hold as opaque values anyway |
| Writing changed pages into the `.fmp12` in place (hbam-writer.md 7.1) | Every page write must satisfy FileMaker's checks, the format has no checksums, and atomic commits need a journal beside the file. The bulk writer is simpler and already proven; the file engine keeps it |
| The key tree in memory with a log, and an `.fmp12` as each checkpoint | Memory, restart time and checkpoint cost still grow with the file |
| Pages updated in place with a redo log, as PostgreSQL does | Readers then need row versions and a cleanup job. One writer and copy-on-write pages give readers a fixed version without either |
| A log-structured merge tree | Reads and range scans dominate here; compaction makes latency uneven |
| A hash of each tree that does not depend on its shape | Comparing servers and copying only pages that differ need hashes of pages. Fixing the shape by the entry sequence and a format version gives both |
| One flush per commit, with the next batch's header as the only record that a flush succeeded | The last confirmed batch would have no record, so damage to it could not be told from a write a crash interrupted, and a cluster member could cut an entry it had acknowledged |
| Checking every page of a checkpoint at each start | Restart time would grow with the store. Roots are checked at start, every page when it is read, and all of them by the background job |
| A primary with one standby fed by log shipping | No protection against two primaries, and a failover can lose confirmed commits |
| Every server running each operation itself | Needs identical calculation, collation and clock behaviour on every server and across versions |
| Locks kept only in the leader's memory | A failover would empty the lock table while clients still edit records |
| Reads without the barrier, or under a lease kept by clocks | A server that is behind, or a leader that was replaced without knowing, would answer from an old state. A lease is safe only while clocks run at nearly the same rate |
| A table update published as it goes | A view, an export or a backup could hold a table partly converted (section 6.9) |
| A group's parts kept only in the log | A checkpoint or a state copy taken while the group is open would lack them |
| A full server that copies a witness's entries before standing for election | A new election rule to prove. A witness that wins by the ordinary rules and hands over needs none |

## 14. Limits and unknowns

- **FileMaker Pro after its host is gone.** That it opens the file afresh
  and keeps a list of its locks is from its code (network-protocol.md
  6.3); what it does with unsaved edits and locks has not been run, and
  where it gets a host's standby addresses is not known. Until it has
  been run, a cluster serves clients from the leader only (section 7.4).
- **FileMaker Pro when a layout it shows, or a script it runs, changes.**
  Unmeasured. Deploys raise FileMaker's own notices, so they are no worse
  than a developer's live edit, which is also unmeasured.
- **A transaction across files.** Whether FileMaker Server undoes one
  file's commit when another's is refused is not shown by the capture
  (write-path.md 1.5).
- **A file with deferred field work pending.** Between a field catalog's
  upload and the end of its op73, a view holds the new field definitions
  with the old records and the deferred list, as the protocol leaves the
  file then. SQL refuses such a table (section 10). An export taken then
  holds the deferred list; OpenMaker finishes that work when it hosts the
  file (`engine::field_work::recover`), and what FileMaker does on opening such a file
  is unmeasured.
- **Identity of catalog members.** Deploys match objects by kind and id
  against a base (section 9). Whether a member carries an id of its own
  that survives copying between files, which FileMaker's XML export
  suggests, is not specified in `docs/re/`.
- **Encrypted files** cannot be opened
  (`crates/om-hbam/src/container.rs`), so they cannot be imported, and the
  store has no encryption at rest of its own.
- **FileMaker's ODBC and JDBC protocol** is not studied; section 10's
  endpoint is not it.
- **Host time** (op82) comes from each server's clock. Servers of a
  cluster need synchronized clocks; a rule for refusing to serve when they
  drift is not designed. Nothing in sections 6 and 7 depends on clocks
  agreeing.
- **A single server finds damage and cannot repair it.** It stops or
  fails the reads concerned (section 6.12); backups and a cluster are the
  remedy. A server script whose read fails ends with 802 (section 5, "A
  read that fails ends the run"), OpenMaker's own rule; FileMaker's
  answer is unmeasured.
- **A server script's call across a commit.** A call from the
  calculation engine that reads more than once (a statement's rows, a
  related walk, a value list over a field, a layout object's content) can
  read two versions when another client commits between its readings, as
  before the file engine's readings; whether FileMaker evaluates one
  calculation against one state of the file is unmeasured (section 5,
  [#770](https://github.com/OpenMaker-Dev/openmaker/issues/770)).
- **A device that loses writes it confirmed**, with every record of them,
  is outside what the store can find (section 6.12).
- **Two developers' parallel changes** merge by section 9's rules.
  Objects OpenMaker does not decode cannot be given new ids, so such a
  merge can be refused.
- **Copies of production data for development** with records masked or
  sampled are not designed.
