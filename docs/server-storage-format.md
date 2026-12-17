# OpenMaker Server store formats

The byte formats of the store engine (`om-store`), whose design is in
[server-storage.md](server-storage.md). All of it is OpenMaker's own.
Every structure carries a format version; until the format is declared
stable it may change between versions of OpenMaker Server
(server-storage.md section 11).

Integers are little-endian.

## 1. The state file

`<store>/state` (server-storage.md section 6.1), read and written by
`om_store::state`. The file is 8192 bytes: two slots of 4096 bytes, slot 0
at offset 0 and slot 1 at offset 4096. Each slot holds one copy at its
start. The creation writes the rest of each slot as zeros; later writes
cover only the copy, and what follows a copy's hash is not read.

### 1.1 A copy

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | `OMSTATE` followed by a zero byte |
| 8 | 2 | format version, 5 (versions 1 to 4 are read too, 1.2) |
| 10 | 2 | zero (reserved) |
| 12 | 4 | body length `L` |
| 16 | 8 | copy number |
| 24 | `L` | body (1.2) |
| 24 + `L` | 32 | SHA-256 of bytes 0 to 24 + `L` |

These fields keep their places in every version, so that a server can
check the hash of a copy of any version. `L` is at most 4040, so that a
copy fits its slot. Bytes after the hash are not read.

A copy is **valid** when it begins with the mark, its length fits, its
hash matches and its body keeps the rules of its version. A copy whose
hash matches and whose version is newer than the server reads makes the
open fail ("newer format"): the server does not pass over it as damaged
and fall back to an older copy.

### 1.2 The body, version 5

`L` is 196. Version 4 is the same body without the install record, its
last five fields (`L` is 139); it is read with no install under way.
Version 5 takes a new number so that code that reads only version 4
refuses a copy with the record as newer, rather than passing it over and
opening on a checkpoint whose log it does not finish. Version 3 is
version 4's body with the repair flag 0 or 1 only: version 4 adds the
flag's value 2, in repair with a required end not yet known
(server-storage.md 7.5), and took a new number so that code that reads
only version 3 refuses such a copy as newer, rather than passing it over
as malformed and falling back to the other slot, which can hold the copy
before the repair was recorded (1.1). Version 2 is version 3's body
without its last two fields, the mark (`L` is 130); it is read with no
mark. Version 1 is version 2's body without the cut count (`L` is 122);
it is read with a cut count of 0 and no mark. The next copies an open
writes are of version 5 (1.3, "A format change"), so code that reads only
an earlier version cannot open a store this code has opened once: it
refuses it as newer. No store of this engine is in use yet.

| Offset | Size | Field |
|---:|---:|---|
| 0 | 16 | this server's id, random, drawn when the store is created |
| 16 | 8 | start count: raised by one at each open, the creation counting as 1 (1.3) |
| 24 | 8 | term (server-storage.md 7.1) |
| 32 | 1 | 1 when the server has voted in this term, otherwise 0 |
| 33 | 16 | the id it voted for, or zeros |
| 49 | 8 | the number of the oldest log segment in use; with none in use, the number the next one gets |
| 57 | 8 | how many log segments are in use |
| 65 | 8 | marker: the index of the last entry of the last flushed batch (section 6.3) |
| 73 | 32 | marker: that entry's hash |
| 105 | 8 | marker: the committed position: the last entry of this server's log known to be committed, never past the marker's index (3.8) |
| 113 | 1 | 0 when the server is not in repair; 1 while it is in repair with a required end; 2 while it is in repair with its required end not yet known (server-storage.md 7.5; versions 4 and 5 only) |
| 114 | 8 | with 1, the repair's required end; otherwise zero |
| 122 | 8 | the cut count: how many times the log was cut back over entries the marker covered (section 3.9); it never goes down |
| 130 | 1 | the mark: 1 from an open that passed over a copy until the update that settles it, otherwise 0 (1.3) |
| 131 | 8 | with the mark, the marker's index in the copy that open read; otherwise zero |
| 139 | 1 | the install record (6.8): 0 with no install of a copied state under way; 1 while one is, keeping the log; 2 while one is, discarding the log (version 5 only) |
| 140 | 8 | with the record, the number of the checkpoint the install writes (4.2), reserved for it: no other checkpoint of the process that wrote the record is given that number (6.8); otherwise zero |
| 148 | 8 | with the record, the index of the installed state's entry; otherwise zero |
| 156 | 8 | with the record, that entry's term; otherwise zero |
| 164 | 32 | with the record, that entry's hash; otherwise zeros |

A flag byte other than 0 or 1 (the repair flag: 0 to 2 in versions 4
and 5, 0 or 1 before; the install record's: 0 to 2), an id, marked index
or recorded entry that is not zero where its flag is 0, a required end that is not zero where the repair flag is not 1, a
reserved field that is not zero, or a segment number and count whose sum
overflows, makes the copy malformed. "Not yet known" is a state of its
own, not an index: a required end of zero is a known one (a leader whose
log was empty gave it, or the marker's index of a server whose log was
empty).

The repair record goes through these values, each change an update
written to both slots (1.3): 0 to 2 when an open finds a sign
(server-storage.md 7.5); 2 to 1, with the end a leader's answer gave,
before the server stores anything from that leader; 1 to 1 with a lower
end, when a later answer says the leader's log ends before it; and 1 to
0 when the server leaves repair. An update that makes a known end not yet
known again (1 to 2) is refused, and an open keeps the record it read as
it is. Flag 1 with a version 3 copy's meaning (in repair, with that
required end) is the same, so code that reads only version 3 reads such a
copy as a member in repair, which it is.

The install record goes through these values, each change an update
written to both slots: 0 to 1 or 2 when an install, its copy complete, is
about to write its checkpoint (6.8); back to 0 in the install's last
update of `state` (with the new run and the marker, when it discards the
log), or when the install never took effect: an error before its
checkpoint, or an open that finds another checkpoint the newest. A record
that is not cleared is never obeyed but by its own checkpoint: no other
checkpoint carries the number of a record that a copy of `state` an open
can still read holds (6.8).

**The segments in use** are a contiguous run of numbered files: the log
retires segments from its front and cuts them from its back
(server-storage.md 6.3 and 6.7), so the list is held as its first number
and its length. A copy's size does not grow with the log; the run can be
as long as 64-bit numbers allow, however long a restore point keeps the
log.

### 1.3 Writing and reading

- **Creation.** Both copies, numbered 1 and 2 and holding the same values
  (start count 1, term 0, no vote, segments from 1 with none in use,
  marker index 0 with a zero hash, cut count 0, not in repair), are
  written to
  `state.new`, which is flushed, renamed to `state`, and the store folder
  flushed. So `state` exists only whole. A `state.new` left by a creation
  that did not finish is removed first. A store folder whose `state` is
  missing makes the open fail with an error that says so; creating a new
  one is the caller's decision.
- **A marker advance** - an update that changes only the marker, lowers
  neither its index nor its committed position, and keeps the hash when
  the index is the same - writes the next copy number into the slot that
  does not hold the current copy and flushes the file (`fdatasync`): one
  write of 252 bytes in place (a version 5 copy: the 24-byte header, the
  196-byte body and the 32-byte hash) and one flush. `state` is rewritten once
  per commit batch (server-storage.md 6.3), so this is never a new file
  and a rename.
- **Any other update** - the term, the vote, the segments, the cut count,
  the repair record and its required end, the install record, the mark
  settled, a marker that goes back - is written twice before it counts: as
  the next number into the other slot,
  flushed, then as the number after into the first slot, flushed. What
  such an update confirmed is then in both slots.
- **An update that changes nothing** writes nothing.
- **An open** flushes the store folder, reads the two slots one at a
  time, and takes the valid copy with the highest number (slot 0 between
  equal numbers). It writes that copy back into its own slot, as the very
  bytes it read, and flushes it; then it writes the same values with the
  start count raised by one as the next number into the other slot and
  flushes, and as the number after into the first slot and flushes,
  before it returns. So an open costs three writes, three file flushes
  and a folder flush.
  - **A copy passed over** (the other slot gave no valid copy: damaged,
    or not readable) may have held a newer marker, which the open cannot
    tell (server-storage.md 6.1). The two copies it writes then carry the
    **mark**, with the marker's index of the copy it read (or that copy's
    own mark, when it carried one, unchanged). The first of them goes into
    the slot passed over, and only after its flush is the copy read
    written over: one durable copy exists at every point, and from the
    moment the first lands, every later open reads a copy that carries the
    mark, or passes over a slot again and marks it again. A mark is kept,
    however whole the two copies are, until an update settles it: an
    update that clears it, written to both slots. Only an open sets a
    mark; an update that sets or changes one is refused. Who settles it is
    the log (the marker moved over a whole batch after it, 3.6) or the
    store, once it has recorded that the last batch confirmed may be lost
    (section 7; server-storage.md 6.12), or, on a cluster member, that
    the member is in repair (server-storage.md 7.5).
  - The folder flush makes `state`'s own name durable, in case an earlier
    creation stopped between its rename and its folder flush.
  - The write back is there because an earlier process may have stopped
    between a write and its flush, or seen a flush fail, and the system's
    cache can then show a copy the device does not hold
    (server-storage.md 6.12). Only once the copy read is on the device
    does the open write over the other slot.
  - **A format change** never rewrites a copy in place in the new form.
    The write back is the bytes read, so a write cut short there leaves
    the copy as it was, of whatever version; the new form reaches the
    disk only as new copies, through the two writes that follow (next
    number into the other slot, flushed, then the first slot, flushed).
    Version 1 to 4 copies become version 5 this way at the first open by
    this code. Every later version keeps this rule.
  - A slot the device fails to read is read again, up to three times in
    all; one that fails every time is passed over like an invalid one,
    and written over before the open returns, so that its copy is lost:
    with a marker advance in it, that advance (1.5).
  - An open cut short may have written a raised start count that no start
    used; the next open raises from it. So start counts can skip values,
    and are never issued twice.
- **No copy**: when neither slot gives a valid copy, the open fails. If
  both were read and neither holds a valid copy, the error says the server
  does not know what it confirmed; if one could not be read, the error
  says the disk failed to read it. The server does not start either way
  (server-storage.md 6.12); the caller decides what follows.
- **After a failed write or flush** nothing more is written to the file
  until it is opened again: what reached the device is unknown.
- **One writer.** What writes `state` holds the store folder's lock for
  as long as it can write, and refuses a lock that the store folder's
  `Fs` did not give out or that is no longer held.

### 1.4 Cost and bounds

- A copy is at most one slot, 4096 bytes; version 5 uses 252 of them.
- A marker advance is one 252-byte write in place and one flush of the
  file. Any other update is two such writes and two flushes. An open is
  three writes, three file flushes and one folder flush. Before it, the
  server makes sure of the store folder itself (`Fs::create_root`): it
  makes the folder if it is missing, inside a folder above that must
  exist, and flushes that folder above at every start, one more folder
  flush, so that a store folder an interrupted first start made is
  durable too.

### 1.5 What the two copies protect against

Crashes, failed or partial writes, failed flushes and a full disk put at
most one slot at risk at a time: the state code writes a slot only while
the other holds a copy that it, or the update before, flushed itself.
Against those, and against the device losing or damaging one slot at
any time:

- **No start count is issued twice**: the raised count is in both slots
  before an open returns.
- **The term and vote, the segment run, the cut count, the repair record
  and its required end** are in both slots once their update has
  returned, so losing either slot loses none of them. An update of both
  slots counts from the moment the first slot's flush returns: an open
  takes the higher-numbered copy and writes it to both slots.
- **That a copy was passed over** is not forgotten: the mark is in the
  slot passed over before anything is written over the copy read, and in
  both slots once the open returns, until an update settles it.
- **The marker** goes back by at most one advance: an advance is in one
  slot, and the other holds the copy before it. Recovery re-establishes
  the lost advance's index and hash from the log, whose entries through
  that advance were flushed before it was written, when the log's tail
  is whole (server-storage.md 6.7, step 3). The committed position the
  marker carries is not in the log: on one server it equals the durable
  position, so it comes back with the index; a member of a cluster
  learns it again from the leader (server-storage.md 6.7 step 4, 7.1).
  Until it has, the committed position recorded is not to be trusted as
  high as it was: the log refuses to cut until it is given one again
  (section 3.9).
- **Damage to both slots, or one slot lost together with the other
  failing to read**: no copy, and the open fails.

What is not covered:

- **One slot lost and the log's tail damaged at once**: the marker goes
  back one advance and the log no longer holds the entries of that
  advance whole, so the batch it confirmed may be lost. The open finds
  the mark, and no whole batch after the later of the marker and the
  checkpoint's entry; before it settles the mark it records, in the
  incident journal, that the last batch confirmed may be lost (section
  7, `LastBatch`), and every open that succeeds reports that until it is
  acknowledged. A cluster member records instead that it is in repair,
  its required end not yet known, and is fenced (server-storage.md 7.5). An open that cannot get that far (the log does not reach
  the marker read, for one) records nothing and fails.
  What the batch held is not known. This is a double fault; a single one
  of them is found.
- **One slot changed on the device while a write to the other is cut
  short**: this can leave neither slot with a valid copy, and then the
  server does not start (server-storage.md 6.12); a cut that leaves the
  older copy in the other slot whole does not. This is a double fault
  too; a crash alone, or damage alone, leaves a valid copy.
- **A write the device misplaces or drops after reporting it done**: the
  copy read is one that was written, never a mixture, but it can be older
  than the last one confirmed, and the guarantees above do not hold
  (server-storage.md 6.12, "What is not found").

The seeded tests (`crates/om-store/src/state/tests.rs`) check each of
these: every open against the copies each slot can hold, and every
confirmed value against what the open returns.

A cluster member that may have lost what it acknowledged (server-storage.md
7.5) settles the mark by recording itself in repair, in an update written
to both slots before the one that clears the mark: with its required end
not yet known (flag 2) when it was not in repair, while one already in
repair keeps the record it has (flag 1 and its known end, or flag 2), as
every open keeps it; a single server settles it by the store's record of
the possible loss (section 7). The required end it then records, and the
clearing of the record when it leaves repair, are updates written to both
slots too (1.2; server-storage.md 7.1, "Repair, as built"), as is every
term and vote it records meanwhile: a copy damaged or unreadable at a
later start loses none of them.

## 2. Pages and trees

The trees of server-storage.md section 6.4, as `om_store::tree` and
`om_store::page` build them. This is **tree format version 1**: the page
layouts of 2.2 to 2.5 and the shape rules of 2.7. A change to either is a
new version. The test `format_version_1_is_pinned`
(`crates/om-store/tests/trees.rs`) pins the root hash a fixed sequence of
edits gives, so that a change cannot go unnoticed.

### 2.1 Keys and nodes

A tree holds one key tree: nodes addressed by paths of byte strings
(segments). The key of a path is each segment's bytes with `00` written as
`00 ff`, followed by `00 01`. The root, the empty path, has the empty key
and is not stored: it always exists and is always a list.

Plain byte order of keys is the key tree's order
([file-format.md](re/file-format.md) 3.6): a node before its children,
siblings by the bytes of their segments, a shorter segment before a longer
one it begins. A node's key is a prefix of every key below it, and no
segment's encoding contains `00 01`, so the subtree of a node with key `k`
is exactly the keys in `[k, k')`, where `k'` is `k` with its last byte
(`01`) replaced by `02`. A subtree is one contiguous range, in depth-first
order.

A node is a **list** (kind 1, no value), a **value** (kind 2, possibly
empty) or **both** (kind 3: a list that also carries a value). No file
FileMaker wrote has the third kind (server-storage.md section 4); the
store keeps it so that nothing is dropped.

Bounds, checked for every edit before any of an entry is applied (an entry
with an edit beyond them is refused whole, with the edit's number and the
bound):

| Bound | Value |
|---|---|
| encoded path of a node | at most 65,535 bytes |
| value of a node | at most 65,535 bytes |
| segments in a path | at most 64 |
| level of an index page | at most 40 |

The first two are the 64 KiB of server-storage.md section 6.11, taken as
the largest a 16-bit length holds, so a page cannot state more. Pages are
held to the others when read: a key of more than 64 segments, whether its
page holds it whole or only its start, or an index page above level 40,
is malformed (2.6). The depth bound is the store's own: an
edit creates its missing ancestors (2.6), each a prefix of its path, so
without it one 64 KiB path of empty segments would create 32,767 items
totalling about 1 GiB of keys. With it, one edit creates at most 64 items
of at most 64 KiB each.

### 2.2 Pages

Every page is 16,384 bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | checksum (2.5) |
| 8 | 8 | the page's own number |
| 16 | H | the region: everything the page's hash covers |
| 16 + H | 8 × P | page numbers the region refers to, in order |
| 16 + H + 8P | rest | zero |

The region begins with a 24-byte header:

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | tree format version: 1 |
| 1 | 1 | kind: 1 leaf, 2 index, 3 overflow |
| 2 | 1 | level: 0 for leaves and overflow pages; an index page is one above its children (1 to 40) |
| 3 | 1 | zero |
| 4 | 2 | count: items (leaf), children (index) or data bytes (overflow) |
| 6 | 2 | H, the region's length, this header included |
| 8 | 2 | P, the number of page numbers after the region |
| 10 | 6 | zero |
| 16 | 8 | the index of the entry that wrote the page |

Page numbers are kept out of the region, so that nothing a hash covers
depends on where a server put a page.

### 2.3 Leaf pages

After the header, `count` items in key order, each:

| Size | Field |
|---|---|
| 1 | the node's kind (2.1) |
| 2 | K, the key's length (at least 2) |
| 2 | V, the value's length (0 for a list) |
| K + V | the key, then the value, when 5 + K + V is at most 4,096 (a quarter of a page) |

An item larger than that **spills**: the page holds its first 1,024 bytes
(of the key followed by the value), then the 32-byte hashes of the
overflow pages that hold the rest, `ceil((K + V - 1024) / 16344)` of them.
Their numbers are in the page's pointer array, item by item, in order.

An item's **footprint**, what it takes of a page, is `5 + K + V`, or
`5 + 1024 + 40n` when it spills with `n` overflow pages.

### 2.4 Index pages and overflow pages

An index page holds `count` children (at least one), each:

| Size | Field |
|---|---|
| 32 | the child's hash |
| 8 | the child's stamp: the index of the entry that wrote it |
| 2 | L, the separator's length, for every child but the first |
| L | the separator, when 2 + L is at most 4,096 |

A separator spills by the rule of items: the page holds its first 1,024
bytes and the hashes of its overflow pages. The pointer array holds the
children's numbers first, then the separators' overflow pages, in order.
A child entry's footprint is 48 bytes (hash, stamp and number), plus the
separator's `2 + L` or `2 + 1024 + 40n`.

Child `i` holds the keys from its separator (child 0: from its parent's
lower bound) up to, and not including, the next child's separator (the
last child: up to its parent's upper bound); a key equal to a separator
belongs to the child that separator begins, where a search sends it. A
separator made by a
leaf split (2.7) is the shortest prefix of the right side's first key `r`
that is above the left side's last key `l`: `r` cut just after the first
byte where the two differ, or, when `l` is a proper prefix of `r`, just
after the byte of `r` that follows `l` (`l` = `7a 00 01`, `r` =
`7a 00 01 61 00 01` gives `7a 00 01 61`). It need not be a whole key, and
can end inside a segment, but as it begins a key it is a whole key or the
start of one, with at most 64 segment ends and none followed by more
bytes after the 64th; a page with any other separator is malformed.
Separators of index pages are not made: they move up from a split or
down into a join (2.7). So the writer keeps every leaf in the range its
ancestors give it: a split puts its separator `s` above every key on its
left and at or below every key on its right (`l < s <= r`), a key set
later goes to the child whose range holds it, a delete only removes keys,
and a join or a range delete only drops separators, which widens a range;
a separator stale after deletions still bounds its leaf, if loosely. For
keys that are well formed the cut never gives `r` itself (that would need
`l` to hold `00 00`), so no separator the writer makes equals a key; the
rule above still settles one that does.

An overflow page holds `count` data bytes after its header and refers to
no page. The overflow pages of an item or separator hold the bytes after
its first 1,024, 16,344 to a page, the last one holding the rest.

A page fits when the footprints of its items or children total at most
16,344 bytes (the page less its two headers).

### 2.5 Hash and checksum

A page's **hash** is SHA-256 over its region, bytes `16 .. 16 + H`: its
kind, level and writing entry, its items, or for an index page its
children's hashes, stamps and separators, and the hashes of its overflow
pages. Page numbers, its own included, are outside it. A tree's root hash
therefore covers the whole tree, content and shape, and two stores that
place pages differently have the same root hashes.

A page's **checksum** is the first 8 bytes, as a little-endian integer, of
SHA-256 over the page's hash, then bytes `8 .. 16` (its own number), then
the pointer array. With the rule that every byte after the pointer array
is zero, every byte of the page is covered: the region through the hash,
the numbers directly, the rest by being zero. Damage to a pointer is
found in the page that holds it.

Truncated SHA-256, rather than a CRC implemented in the crate, because:

- the hash is computed on every read and every write anyway, and chaining
  the checksum through it costs one more SHA-256 over at most a few
  kilobytes, where a CRC would be a second pass over all 16 KiB. On the
  development VM (no SHA instructions), SHA-256 of 16 KiB takes 39 µs;
- it is not more code to get right. A CRC fast enough to matter needs
  table-driven or carry-less-multiply code of the crate's own (no
  third-party crate may be added for it);
- 64 bits leave a chance of 2^-64 that a damaged page passes, against
  2^-32 for CRC-32. A CRC's guarantee to find every short burst matters
  little here: the parent's hash finds any change to the region with
  certainty short of a SHA-256 collision, and a nonzero byte in the zero
  fill is always found.

### 2.6 Reading and writing

**Reading.** A page is read by its number and the hash its parent holds
(a root, by the number and hash that name the version). Before any of it
is used, `om_store::page::Page::verify` checks, in order, and names the
page in the error:

1. the headers fit the page (otherwise *damaged*);
2. the checksum matches and the bytes after the pointer array are zero
   (otherwise *damaged*);
3. the page names the number it was read at (otherwise *misplaced*, with
   the number it names);
4. its hash is the one the parent holds (otherwise *stale*: an intact page
   that is not the version the parent names, as a lost write leaves);
5. its content follows the format: lengths within the page and the
   bounds, keys well formed, within 64 segments and in order, separators
   that begin such keys and in order, stamps no later than the page's own
   entry, the number of page references equal to P (otherwise
   *malformed*).

The tree then checks that a child has the level and kind its parent
implies, was written by the entry its stamp names and, if a leaf, is not
empty, and that an overflow page holds the bytes its item expects.
A read finds what a descent from the root finds: it goes where the
separators route a key, one that seeks from pages it holds included.
Pages are not checked against each other's keys as a whole, but a
cursor (`tree::Cursor`, through which every range, walk and listing
reads) holds what it reads to two rules, and fails as *malformed* where
the pages break them:

- **Every leaf it enters lies in the range its ancestors give it**
  ([#1180](https://github.com/OpenMaker-Dev/openmaker/issues/1180)).
  Entering a leaf, by a seek's descent or by stepping on into the next
  leaf, it compares the leaf's first key with the separator of the child
  it took, at every level from the leaf's parent to the root where that
  child has one, and the leaf's last key with the next child's separator,
  at every level where there is a next child (2.4: at or above the one,
  below the other), before it gives anything of the leaf: at most two
  comparisons a level, by bytes as every comparison here. Where the bytes
  the two pages hold do not decide one (a spilled key's first 1,024 bytes
  equal to the start of the separator), it reads the key's overflow pages
  while they are equal, and a spilled separator's whole; so entering a
  leaf can read pages of keys the read does not return (below), and a
  fault reading one fails the read that enters the leaf. A seek that
  stays in the leaf the cursor holds, below the same pages, does not
  compare it again. A root leaf has no range to check.
- **Its items only move on**: the first item after a seek must lie past
  the bound sought (as one the leaf's own search found does, that search
  having compared it with the bound; one reached through the next leaf is
  compared), and each item after it must follow the one before (it does
  by construction within a leaf whose bytes prove its keys in order, and
  is compared within any other and into the next leaf, which two leaves
  in their ranges always pass).

So a read gives the items it reaches in key order, from leaves that lie
in their ancestors' range, or fails. A listing, which seeks each child
past the one before, and a walk in pages, each page sought past its last
item, end on any tree
([#998](https://github.com/OpenMaker-Dev/openmaker/issues/998),
[#1149](https://github.com/OpenMaker-Dev/openmaker/issues/1149)), and
neither ends early, without an error, because the first or the last key
of a leaf lies outside the leaf's range: a key placed in a leaf left of
its range was given where
the leaf was read, and the seek past it, routed beyond it, found nothing
after it and ended the read, the keys after it left out; that leaf now
fails the read on entering it. What the rules do not reach: a
lookup (`Tree::get`), which descends once, and a read that never enters
the leaf holding a misplaced key, find it absent; and in a leaf whose
bytes cannot prove its keys in order, the keys between the first and
the last are bounded only by the cursor's checks of order, so one out of
order there, which can lie past the leaf's range, can still end a
listing or a walk in pages without the keys after it, in that leaf and
in the leaves that follow
([#1228](https://github.com/OpenMaker-Dev/openmaker/issues/1228)). Only a
check of the whole tree (`tree::check`, section 6.12 of the design) finds
every key where a search will find it. A page the store cannot find is
*missing*. Nothing is allocated by a size the bytes give before
it is checked against the page size or the bounds, and no read recurses
deeper than the tree's levels.

A read touches only the pages on the way to what it returns: a lookup,
range or walk the pages from the root to the items it returns and those
items' overflow pages (a range or walk started from the place another
read of the same version left, `tree::Place`, only those below the
deepest page that place shares with the way to its first item); a
listing of children the keys of the items it passes and the children's
own values (asked only whether another child follows,
`tree::Children::more`, the keys its seek compares and no value), each
child sought from where the one before it was found,
in the same leaf when it is there and otherwise below the deepest page
on the way to both, never from the root again; "changed since" index
pages only (2.8). Every comparison with a stored key or separator uses the bytes its
page holds first, and reads its overflow pages one at a time only while
the bytes so far are equal to the other key (a spilled separator compared
with a stored key, read whole). That is how a read reaches overflow pages
of keys it does not return, in three places:

- a comparison on its way: a search, or an item compared with a bound;
- the range check of each leaf it enters (above), which compares that
  leaf's first and last keys with the separators around it at every
  level, whatever the read returns from the leaf: with the leaves `a,
  P m` and `P z` under the separator `P z`, `P` a start of 4,200 bytes,
  a range that ends at `a` still reads the overflow pages of `P m` and of
  the separator to show the leaf's upper bound;
- a reverse listing, which finds each child from the last key under it:
  when the child's own key is longer than the 1,024 bytes a spilled key
  keeps in its page, it reads that last key's overflow pages as far as
  the child's key goes, and no further.

A page that cannot be read there (missing, unreadable, damaged, or not
the page and version its parent names) fails the read where it is met,
as any page on a read's way does: for the range check, before the read
gives anything of the leaf. The store engine's paged reads keep their
rule for the look past a full page (`tree::Children::more`,
[#1200](https://github.com/OpenMaker-Dev/openmaker/issues/1200)): a page
fault the look meets, a page its range check reads included, is left to
the next call, which makes the same seek, enters the same leaf below the
same separators and makes the same comparisons, so it reads that page
again before it gives anything. A leaf outside its range is a fault of
order (*malformed*) and fails the call at once.

**Writing.** An entry applies its edits (2.7) to a working copy of the
pages it reaches, reading the store and changing nothing in it. The copy
keeps items and separators in their pages and compares them as reads do;
it reads a key whole only for the two keys at a leaf split's boundary and
the first and last keys a delete removes. Then, into the entry's unit of
work of the page store (`om_store::page::EntryPages`), which the caller
opens once for the whole entry, it writes every page of the working
copy, children before parents, each stamped with the entry's index, and
releases every page the old version reached and the new one does not
(replaced by a copy, or dropped with everything under it); it returns
the new root and commits nothing. A tree the entry makes starts empty
and is always written, if only as one empty leaf. The unit names the
trees too: the caller gives it each changed tree's new root and the
trees the entry makes, drops and renames, and commits once; the store
holds each tree's name and root and changes them only then. Within one
unit a tree's root is given at most once (made, or given a new root),
and only a page the unit wrote; a tree dropped is one that existed when
the unit began and that the unit gave no root; the old root of a tree
given a new one is released by the unit, either way; and no page the
unit writes refers to a page that is a tree's root once the unit takes
effect (a root it gives, or the root of a tree it leaves alone), since a
page two trees reach would be freed with the one dropped while the other
still reached it (clones will share pages with a share the store
records; until one is recorded, such a reference is refused). The tree
code never writes one: a page it writes refers only to pages of its own
tree below the root, and the root is written last. A root the unit
gives cannot be referred to by a page already committed: it is a page
the unit wrote under a number it allocated, which was free, and a page
is freed only once no version reaches it and what referred to it was
taken down. One unit is open
at a time: a second is refused while one is open, so nothing changes the
trees between a unit's begin and its commit. A unit that breaks any of
this is refused whole, by the page file and by the store in memory
alike. A failure at
any point leaves the store as it was once the unit is dropped, so the
entry can be applied again. An entry that changes an existing tree in
nothing writes nothing and keeps its root. An entry's index must be
above the last entry that changed the tree (the root page's), so stamps
only grow. The page store's guarantees, including what clones need, are
in the documentation of `PageStore` and `EntryPages`.

**What a write sees** ([#1656](https://github.com/OpenMaker-Dev/openmaker/issues/1656)).
A page file can come from outside the process, so the pages a write
reads can disagree with each other, each passing its own checks, as a
read's can (above). A write holds the pages it enters to a read's rules,
with the read's own functions, and fails as *malformed*, naming the page,
where they break them: the batch or the net edits of a draft (6.7) fail,
the draft is as it was, and no entry is made of it. The pages it enters:

- **An entry's edits** (`tree::apply`). For each edit, the leaves a
  cursor's seek of each key the edit names enters (each ancestor of a
  put's path, the path itself, and the start of the subtree a put
  replaces or a delete removes): the leaf where the separators route
  the key, and, where that leaf holds nothing at or after it, the next
  leaf, reached by the first child at every level; and the leaves a
  backward seek of the subtree's end enters, when the subtree holds a
  key. Then the leaves it copies: those a set or a delete changes, those
  on the way to the first and last keys a delete removes, and those a
  join of a page that shrank takes in. Each leaf of the version the
  entry read, entered by a search or to copy it, is held to the range
  that version's pages give it, at every level, as a cursor reading that
  version holds a leaf it enters; and a leaf it copies whose bytes cannot
  prove its keys in order, each item to the one before it, as a cursor
  stepping across the leaf compares them (the copy's searches, splits and
  joins rely on that order). Each page the entry has not copied
  keeps where it lies in that version, so what the entry's working copy
  has made of the pages above by then does not enter into it (a page
  that comes to the top as the pages above it give way, one after
  another, keeps its place through each, and is read as the page below
  the root that the version holds it as, which is never an empty leaf): a delete
  widens ranges there (the children it drops whole leave their range to
  the child left of them; a join takes in the range of a sibling it
  emptied, and a root left with one child gives way to it), and a leaf
  the version holds outside its range can lie inside a widened one.
  Where a join of index pages takes in an emptied sibling, the entry
  also holds the edge it widens: every separator the version holds of
  every index page down that edge (the last child at each level, or the
  first where the range widens downward) at or below the separator the
  join removes (at or above it), so that no leaf the version held past
  that separator comes into range on a path no key of the entry enters.
  A separator the entry made itself is not compared: it lies between
  keys of leaves the entry held to their ranges. The leaf at the end of
  the edge is the one the delete copies next, on the way to the last key
  it removed (the first, downward), held to its range as above. Where a
  delete drops children whole, the entry holds the separator that stays
  above the child left of them to the first it removes: on an index
  page whose separators are out of order, which its bytes cannot always
  prove, the one that stays can lie below it, and that child's range
  would then shrink and leave keys the entry does not name out of a
  read's reach; the entry fails as malformed, naming the index page
  ("separators out of order"), and a drop so only widens. It does not
  enter a child a delete drops whole, nor a leaf no search of its keys
  reaches. A page the entry copies or drops at two
  places (one the version reaches twice) it would release twice: before
  it writes anything, the entry fails as malformed, naming the page ("a
  page its tree reaches at two places"). A page is here its number and
  its hash, as a read names it: a draft's own page and a page beneath it
  that share a number (6.7) are two pages. A page it copies or drops at
  one of its places only it releases once, and the new version still
  refers to the page at the other: an entry alone does not see that,
  and a draft's walk only where it passes the page at both places
  (below).
- **A draft's net edits** (6.7, "What the walk reads"). Every leaf of
  the two versions outside the subtrees they share: those the draft
  wrote, and those of the view's version it replaced or removed, the
  children a delete dropped whole included. Each is held to the range
  the pages above it give it in its own version; each item it reads to
  the one it read before (the merge that finds the net edits needs
  both versions' items in key order), across leaves and the subtrees it
  passes as well; and a subtree it passes at a second place fails as one
  page at two places, since the items it holds would then count once in
  one version and twice in the other.

What a write touches is the pages it enters for the keys its edits name
and the pages it copies. So wherever a cursor's read of what a write
touches fails as malformed (a seek of each key an edit names, and of the
first and last nodes of the subtree it replaces or removes, on the
version the edits before it made; a leaf it copies, read in the version
it read it from), the write fails as malformed too; and the net edits of
a draft whose batches and walk succeed are the change it made, the
difference between the items the two versions hold outside what they
share. That is said of what a read holds the pages it enters to on its
way to a key: each page's place below its parent, a leaf's range, the
order of its keys. It is not said of a value: a cursor that reads a
spilled value reads its overflow pages and fails where one does not fit
its item, and a write that removes or replaces the item drops those
pages by the references its leaf holds, unread. A
disagreement among pages the write does not enter is not seen, as a read
of the same keys does not see it: with the leaves `a d` and `b c` under
the separator `b`, a put of `e` enters only `b c`, as a read of `e`
does, and its net edits are the one put it made; a put of `aa` enters `a
d` and fails. Nor does a write see what no read checks: a node without
its parent, or keys out of order inside a leaf whose bytes cannot prove
their order and which the write searches without copying (a cursor
compares only the items it steps across; a leaf the write copies it
holds to their order, above). `tree::check` reads the whole tree and
finds every disagreement among its leaves and index pages; an overflow
page that two items refer to it does not see
([#2522](https://github.com/OpenMaker-Dev/openmaker/issues/2522)): a
write that removes both items fails as a page reached at two places,
above, and one that removes one of them releases a page the other still
refers to. On a tree whose pages agree the
checks change nothing a write does, and cost comparisons: at most two
keys a level for each leaf entered; for a leaf it copies whose bytes do
not prove its keys' order, each key read whole once and compared with
the one before; one comparison of two separators where a delete drops
children whole; where a join takes in
an emptied index page, the index pages down the edge it widens read and
each of their separators compared; and in the walk one key where it
crosses into a leaf and one for each item of a leaf whose bytes do not
prove its keys' order; a shared subtree is marked passed in the lookup
the walk makes of it anyway. Keys and separators a page holds whole are
compared by its own bytes. Those that spill and share what their pages
hold of them (their first 1,024 bytes) are read from their overflow
pages to be compared, and on a tree of such keys the checks cost a
write about half as much again
([#2523](https://github.com/OpenMaker-Dev/openmaker/issues/2523)); a
hosted file's keys are short paths, held whole. A seek past a leaf that holds nothing at
or after its key reads the next leaf, which the lookup before did not.

### 2.7 The shape rules

The shape of a tree, and so its root hash, is a function of the sequence
of edits it was given, entry by entry, and of nothing else: not page
numbers, timing, what is cached, or the order of a hash map. The rules
below fix the shape, which pages an entry copies (so which carry its
stamp), and which overflow pages are kept.

Terms: a node *fits* when its footprint (2.3, 2.4) is at most 16,344
bytes. A node is *underfull* below a quarter of that, 4,086 bytes. A
node *shrank* in a primitive when its footprint after the primitive (and
the fixes below it) is smaller than before. A *unit* is an item of a
leaf or a child entry of an index page; the units of a node have
positions 0 to `n - 1` in key order, and splitting *before* unit `s`
puts units 0 to `s - 1` on the left and `s` to `n - 1` on the right. The
child of an index page for a key is the child whose range holds it: the
number of separators at or below the key.

**Edits.** An entry's edits are applied in order, each as primitives:

- *Put a node* at a path with key `k`: for each proper ancestor,
  shallowest first, a missing one is set as an empty list (kind 1, no
  value), one that holds a value is changed to hold both (kind 3, same
  value), and one that holds an empty value is set as an empty list, as
  `om_hbam::OwnedNode::put` does (the file writer writes a list's empty
  value as nothing); then the range
  `[k 00, k')` is deleted (`k 00`: `k` followed by one zero byte; the keys
  strictly under the path); then the node is set, unless the item with key
  `k` already has that kind and value.
- *Delete a subtree* at a path with key `k`: the range `[k, k')` is
  deleted; for the root, every key.

A primitive that would change nothing is skipped and touches no page:
setting an item that already exists with that kind and value, or
deleting a range that holds no key. The shape after a primitive is a
function of the shape before it and the primitive.

**Copies and stamps.** A page is copied into the working copy when a set
or a kind change goes through it (from the root to the leaf), when a
delete goes into it (the root, and each child it goes into), when it is
one side of a join, and when a delete's last step (below) goes through
it. Pages read only to decide something (whether a primitive changes
anything, what a root's only child is) are not copied. At the end of an
entry that changed anything the root is copied if it is not already. The
pages written are the copies, and the new pages splits and joins make,
still in the tree at the end of the entry; each carries the entry's
index.

**Overflow pages.** An item set by a primitive is written anew, and if it
spills its overflow pages are new pages stamped with the entry. Every
other item keeps the overflow pages it has, through copies, splits,
joins and a change of kind. A separator made by a leaf split is new, and
gets new overflow pages if it spills; a separator that moves up or down
keeps its own.

**Set an item.** Descend from the root to the leaf, at each index page to
the child for the key. Insert the item in its leaf where it keeps the
keys in order, or replace the item with that key (a kind change only
changes the kind). Then fix the path bottom-up, each index page fixing
the child the primitive went through (below), then the root rule.

**Fixing a child.** A child that does not fit is split (with its hint, if
it has one). Otherwise, if it shrank and is underfull or empty: when its
parent has another child, it is joined (below); when it is empty and its
parent's only child, it is removed (and the parent is then empty); an
underfull only child is left as it is.

**Delete a range** `[lo, hi)`. Before it, note the smallest and the
largest key in the range. Starting at the root, in each index page: the child `i` for
`lo`, and the last child `j` whose range starts below `hi` (the number of
separators below `hi`; the last child when the range has no end).
Children strictly between them are removed whole, unread, with their
separators; child `j` keeps its separator, so child `i`'s range reaches
to it. Then the primitive goes into child `i` if it holds a key in the
range, and into child `j` (when `j > i`) if it does. In a leaf, the keys
in the range are removed. On the way back, child `i` is fixed if the
primitive went into it, then child `j` (the same page, wherever fixing
`i` moved it) if the primitive went into it, unless fixing `i` joined it
into `i`. Then the root rule. Last, the paths from the root to the leaves
for the two keys noted (each found as in a set) are copied, so that the
pages covering the deleted keys' places carry the entry's stamp (2.8).

**Split.** A node of `n` units that does not fit is split before unit
`s`, `1 <= s < n`, and each side is split again in the same way, left
side first and without a hint, until every part fits:

- the *hint* `h` exists only in a set, and is found for each node on the
  set's path from the leaf up. In the leaf, `h` is the position of the
  item set, after its insertion. In an index page, `h` exists only when
  fixing the child the set went through split that child: then `h` is
  the child's own position plus one, which is, in the index page's
  children after the child is replaced by the parts of its split, the
  position of the second part, however many parts there are. When the
  fix joined the child or left it as it was, the index page has no hint.
  A set goes through one child of each index page, so each has at most
  one hint; the root has its own, found the same way. A delete gives no
  hint. When there is a hint, `1 <= h < n`, units 0 to `h - 1` take at
  least seven eighths of 16,344 bytes (14,301), and both sides fit, `s`
  is `h`. Items appended in key order therefore fill their pages;
- otherwise `s` is where the two sides' footprints are nearest equal, the
  smallest such `s` on a tie.

The footprints of an index page's sides count each child entry, and the
separators of every child but each side's first; the separator of child
`s` moves up to the parent as the separator of the right side. A leaf's
right side gets a new separator, made from the last key on its left and
its own first key (2.4).

*Example* (pinned by the test
`an_index_page_splits_at_the_second_part_of_its_split_child`). After the
empty tree of entry 1, entry 2 puts 21 empty lists at one-segment paths
whose segment is 3,600 bytes of `42` and one byte, 1 to 21 in that order.
An item takes 3,608 bytes, so a leaf holds four: the fifth item splits
the root leaf before position 4 (the four before take 14,432 bytes)
under a new index root, and each later fifth item splits the last leaf
the same way. Each separator is 3,601 bytes, the right side's first key
cut after its last segment byte, so a child entry after the first takes
48 + 2 + 3,601 = 3,651 bytes. The 21st
item splits the fifth leaf (position 4) into parts at positions 4 and 5,
and the index, now of six children and 18,303 bytes, does not fit. Its
hint is 5: positions 0 to 4 take 5 × 48 + 4 × 3,603 = 14,652 bytes, at
least 14,301, and both sides fit, so it splits 5 and 1 under a new root.
At its middle it would have split 3 and 3.

**Join.** A child is joined with its right sibling, or with its left one
when it is the last child. The joined node takes the place of the left
one of the two. Two leaves join into the left one's items followed by
the right one's, and the separator between them goes. Two index pages
join with that separator moved down between their children, unless one
of them has no children, when the other is the result and the separator
goes. A joined node that does not fit is split, without a hint. A joined
node that is empty is joined again by the same rule, or removed when it
is its parent's only child, so no page below the root is ever empty.

**Root rule.** After each primitive, repeatedly: a root that does not fit
is split, with the root's hint in a set, and its parts become the
children of a new root one level up; an index root with no child becomes an empty
leaf; an index root with one child is replaced by that child, whether or
not the entry copied either of them. It stops at a leaf, or at an index
root with more than one child that fits. An empty tree is one empty leaf.

**Why it is deterministic.** Every choice above is a function of the
tree's content (keys, values, kinds, separators, stamps and levels) and
of the primitive. Page numbers are only used to read a page, never to
choose anything; the working copy is kept in vectors in key order; and
the code has no clock, randomness or hash map.

### 2.8 Stamps and "changed since"

Each child entry carries the index of the entry that wrote the child, and
every page written by an entry carries that index, so the stamp of a
child is never below the last entry that changed anything in the child's
range of keys. That holds because a primitive copies every page on its
way to what it changes, every page a split or join makes is new, and a
delete copies the paths to the pages whose ranges grow over the deleted
keys' places (2.7).

`Tree::changed_since(path, n)` answers whether anything at or under
`path` changed after entry `n`. It reads index pages only: at each level,
of the children whose ranges overlap the subtree's range `[k, k')` (from
the child for `k` to the last child whose range starts below `k'`), those
stamped after `n` either lie wholly inside the range (the answer is yes),
or are at one of the range's two ends, where an index page is looked into
and a leaf counts as a change without being read. Whether a child lies
inside is decided by comparing its separators with `k` and `k'`, which
reads a spilled separator's overflow pages only while its bytes are equal
to the key. It reads at most two pages per level, and no leaf.

The answer is never no when something changed. It can be yes when
nothing under the path changed but another path in a leaf at one of the
range's ends did, or when a deletion in such a leaf was of keys outside
the path. For the root path it is exact: yes exactly when an entry after
`n` changed the tree.

### 2.9 Limits

- Pages are not compressed, and leaves keep each key whole (no prefix
  compression), so deep paths repeat their ancestors' segments in every
  key.
- Items are not split across leaves: a large value is one item, with its
  overflow pages.
- An index page with spilled separators can hold as few as about 14
  children, so a tree whose neighbouring keys share prefixes of more than
  about 4 KiB is tall.
- The "changed since" answer has the granularity of the leaves at a
  range's ends (2.8).
- A tree this code did not write can hold an empty leaf below the root,
  which these rules never make. Every read and edit that reaches it
  refuses it; an edit elsewhere in the tree keeps it, and only
  `om_store::tree::check`, which reads every page, finds it.
- Keys longer than 1,024 bytes are compared and listed with reads of
  their overflow pages, as far as the comparison or the child's key goes
  (2.6).

## 3. The log

`<store>/log/` (server-storage.md section 6.3), read and written by
`om_store::log`. Every entry is first written here, in batches; the
marker in `state` (section 1.2) records which of them are durable, and the
cut count there which batches are still part of the log. All the hashes
are SHA-256. The log owns the store's `state`, and with it the store
folder's lock, for as long as it is open: one store has one log.

### 3.1 Files

- **Segments** are files named by their number as 16 lowercase hex digits
  (`log/0000000000000001`). The segments in use are the contiguous run
  `state` lists (section 1.2); entries are written only to the last of
  them.
- **A segment's size** is fixed when it is made, 64 MiB by default
  (`Config::segment_size`, from 512 bytes to 1 GiB), and recorded in its
  header; segments made earlier keep theirs when the setting changes. Its
  space is taken when it is made (`File::allocate`), so writes into it
  never need more space.
- **The spare** is the next segment, made ahead of need (3.7): its number
  follows the run, its space is taken and flushed, its name is durable,
  and `state` does not list it. It holds only zeros until it is used.
- **Any other segment file** `state` does not list - a segment retired or
  cut by a process that stopped before removing it, or a spare - is
  removed by the next open. Files whose names are not segment numbers are
  left alone.

A segment holds its header (3.2) and then batches (3.3), one after the
other, each a batch header followed by its entries (3.4). What follows the
last batch is zeros, or batches written before a cut (3.9), which carry an
older cut count and are never part of the log again.

### 3.2 A segment's header

At offset 0, 128 bytes:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | `OMLOGSG` followed by a zero byte |
| 8 | 2 | format version, 1 |
| 10 | 6 | zero |
| 16 | 16 | the store's id: the server id in `state` |
| 32 | 8 | the segment's number, as in its name |
| 40 | 8 | the segment's size in bytes |
| 48 | 8 | the index of its first entry (of the next entry, while it holds none) |
| 56 | 8 | the term of the entry before that one, 0 before the first |
| 64 | 32 | the hash of the entry before that one, zeros before the first |
| 96 | 32 | SHA-256 of bytes 0 to 96 |

A header is **valid** when it begins with the mark, its hash matches, its
reserved bytes are zero, its first index is from 1 to the largest index
(3.4) and its size is within bounds. A valid header of a newer version
makes the open fail ("newer format") rather than count as damage. A listed
segment's header must also name this store and the number in the file's
name, and the file must be at least as long as the size; the segments'
first indexes must not go back along the run. Two segments may have the
same first index: a cut back to a segment's first entry leaves it empty
(3.9), and the next one begins where it would have.

### 3.3 A batch

The entries one batch flush writes to one segment. Its header, 136 bytes:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | `OMBATCH` followed by a zero byte |
| 8 | 2 | format version, 1 (the segment's) |
| 10 | 2 | zero |
| 12 | 4 | entry count, at least 1 |
| 16 | 8 | the index of its first entry |
| 24 | 8 | the bytes its entries take |
| 32 | 8 | the cut count `state` held when the batch was written (1.2) |
| 40 | 32 | the hash of the entry before its first, which that entry chains from |
| 72 | 32 | the hash of its last entry |
| 104 | 32 | SHA-256 of bytes 0 to 104 |

A batch header is valid when it begins with the mark, its hash matches,
its version is the segment's, the reserved bytes are zero, the count is not
0, the first index is from 1 to the largest index, the length leaves at
least 64 bytes for each entry, and the batch ends within the segment. A
batch is **whole** when its header is valid, all `count` of its entries
follow it whole and chained (3.4), they fill exactly its length, and the
last one has the hash the header names. The header names the last hash so
that a batch whose write was cut short, or one whose header survived an
overwrite that did not, is never taken for whole, even when every entry
read under it chains. It names the cut count so that a batch written before
a cut is never taken for part of the log after it, even when its entries
chain from entries appended again after the cut, byte for byte (3.9). It
names the entry before its first so that a header that does not continue
the chain is passed over without anything of its entries being read.

**Segment boundaries.** An entry never spans segments. A batch flush
writes the entries that fit in what is left of the current segment as one
batch there, and the rest as a second batch at the start of the next
segment, after its header. So an append's payload is bounded by what an
empty segment holds (`Config::max_payload`, 16 MiB by default; it must
fit in a segment with its headers, and be at most the format's bound,
3.4), and a batch never spans more than two segments: an append that would
make it do so is refused (`LogError::BatchFull`) until the batch is
flushed. While the log keeps room at a segment's end (3.7), an entry that
fits an empty segment alone but not beside that room is refused
(`LogError::BesideKeptRoom`, naming its size and the room kept), even
with space on the disk for a new segment: with the store's default 64 MiB
segments and 16 MiB payloads that cannot happen (the room is at most
54,050 bytes), but a configuration whose largest payload nearly fills a
segment meets it while groups are open.

### 3.4 An entry

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | index, counted from 1 |
| 8 | 8 | term |
| 16 | 8 | the file it belongs to (0: none); not interpreted by the log |
| 24 | 2 | kind (server-storage.md 6.3); not interpreted by the log |
| 26 | 2 | zero |
| 28 | 4 | payload length `P` |
| 32 | `P` | payload |
| 32 + `P` | 32 | SHA-256 of the previous entry's hash followed by bytes 0 to 32 + `P` |

The previous entry's hash of entry 1 is 32 zero bytes. An entry is
**whole and chained** when its index is the one expected, its reserved
bytes are zero, it fits in its batch and segment, and its hash matches.
Terms do not go down along the log (the append refuses a lower one).

**Bounds the format sets, whatever the configuration.** A payload is at
most 64 MiB, and an index at most 2^54 - 1. An entry's first 8 bytes are
its index, and the batch mark `OMBATCH\0` read as a little-endian number
is about 2.03 * 10^16, above the bound: so no valid entry begins with the
mark, and a walk never takes an entry for a batch header (3.5, rule 2) or
reads past an entry to rule one out. The bound also leaves the index after
every entry representable. An entry whose fixed fields declare more is not
valid, and nothing is read for its payload: the fixed fields are checked
before anything else is read. An entry written under a larger
`Config::max_payload` than the current one stays readable within the
format's bound. The bound holds wherever an index enters the log: the
append refuses an index past it, a segment header or batch header that
names one is not valid, and an open refuses a start or a marker past it.

### 3.5 Walking the log

Opening, reading and cutting all walk the log the same way, from the start
of a listed segment, expecting the index its header names and chaining
from the hash it names. At each place, in this order:

1. **The next segment.** If the next listed segment's header names the
   index expected next, with the hash and term of the entry just read, the
   writer moved to it at this point: the walk continues at its first
   batch, and nothing more of the current segment is read.
2. **Inside a batch** that has entries left: a valid batch header whose
   first index is the one expected, and that names the entry just read
   as the one before it, ends the batch (a cut, 3.9, and the batch written
   after it); otherwise the next entry must be whole and chained, or the
   walk ends there.
3. **Between batches**: a valid batch header whose first index is the one
   expected, and that names the entry just read as the one before it,
   begins a batch; otherwise the walk ends.

The walk itself takes batches of any cut count. Up to the marker that is
right: what the marker covers was written and flushed, and is chained to
the marker's hash, whatever cut count its batch carries. After the marker,
only batches of the current cut count count (3.6).

**What the walk reads.** Each place the walk decides on is read once,
into one buffer, in steps that each go only as far as the decision at hand
needs, and nothing ahead of it (3.11, "Whatever is checked is what is
used"):

- where a batch may begin (rule 3, and rule 2's header): nothing when
  fewer bytes are left in the segment than a header and one entry of no
  payload (200); else the 8-byte mark; only if it is there, the rest of
  the header's start, to byte 72 (version, count, first index, length,
  cut count, the previous hash); only if those name the index expected and
  the entry just read, and the batch fits in the segment, the rest, to
  byte 136, and the header's hash. At an open, a header of another cut
  count after the firm position is settled by its start alone (3.6);
- where an entry is expected (rule 2): its 32 fixed bytes, which also hold
  a header's mark if a header begins there (the rest of the header is then
  read as above, into the same buffer); then, once the fixed fields are
  checked, the rest of the entry, once. Its hash is checked over the bytes
  the fields were decoded from, and every field returned comes from them.
  Where the batch has no room left for an entry, only a header can be
  there, and only its mark is read first.

So a place the device cannot read is met only by a decision that needs it,
and a read error is that decision's: no error in bytes the walk does not
need (a stale payload, the rest of a batch it has judged, the bytes past a
whole batch that a header's mark already rules out) can fail a decision
about the records before them.

**Anchored walks.** A walk that begins before the entry the log was
opened from (the start, a checkpoint's entry) reaches it by the framing
alone: an entry's fixed fields (its index must be the one expected, its
length within the batch), a batch header's start and its own hash, the
lengths of entries and batches; not the chain, since nothing before the
start is needed after it. A batch whose last entry comes before the start
is crossed by its header when its entries do not frame or its framing does
not end where the header says: the header, checked by its own hash, says
where the batch ends, the hash of its last entry and so the index the next
batch must name, which is all the walk needs from it (the term of that last
entry it does not say; the next entry's bytes, or the next segment's header,
which must continue from that hash, give it). Inside the start's own batch
the entries are framed one by one, since the start's end must be placed.
The start's entry takes the start's hash and term, whatever its bytes say,
and the entry after it is checked by the chain from that hash: a batch that
begins there names the start's index and hash, which anchors it without
the start's own bytes. On the way, the entries before the start are still
checked by the chain from the segment's header, through each batch header,
as far as it holds; where it stops is noted (an entry that does not frame
in a batch crossed by its header, too), and a read the device fails of an
entry's bytes past its fixed fields is noted the same way rather than
ending the walk. The open, a read and a cut walk so; so does accepting a
loss (6.2), which refuses when the framing breaks before the start where
no header crosses it (a batch's mark or header, an entry in the start's
own batch), so that where the start's successor begins cannot be
established (`LogError::FramingBroken`).

**Reading** (`Log::read`) walks from the segment that holds the first
entry asked for, through the entries before it in that segment (anchored
at the start when the entry asked for comes after it), and returns the
durable entries from it on; a walk that ends before the durable entry is
damage, reported to the reader. An entry larger than 64 KiB is read into a
buffer of its own, which becomes the payload returned, so a read holds at
most one copy of a payload.

### 3.6 Opening

`Log::open` (server-storage.md 6.7 step 3) is given `state` and the entry
the checkpoint it starts from covers (index, term and hash; index 0 for the
start of the log). The **firm** position is the later of that entry and
the marker.

1. Every segment `state` lists is opened and its header checked (3.2).
   One missing, or with no valid header, is damage, whatever the others
   hold.
2. The walk starts at the last segment whose first index is at or before
   the entry after the start. A log whose first segment begins later has a
   gap, which is damage. The entry at the start's index, and the entry at
   the marker's index, wherever the walk meets them (a segment header's
   previous hash counts), must have the hashes those name, or the log is
   damaged.
3. Entries up to the firm position are taken one by one: each after the
   start must be whole and chained. A walk that ends before the marker's
   index, or before the start's, is damage. Entries before the start in
   the first segment walked are read through by their framing alone, since
   the log keeps no index of where entries are (3.5, "Anchored walks"):
   the checkpoint covers them, and damage to them does not stop the open
   unless it breaks the framing. They are still checked by the chain from
   that segment's header, and the first place it stops holding, bytes that
   do not check or a read the device fails past an entry's fixed fields,
   is reported (`Opened::before_start`: the segment, the offset, the first
   entry from which it does not hold, and whether the read failed; and
   `Opened::walked_before_start`, the segment so walked): an open
   from a checkpoint before that place could not replay past it. Nothing
   is given up for it. Segments listed wholly before that segment are not
   read at open beyond their headers (step 1); damage in them is found when
   they are read, or by the background check of server-storage.md 6.12
   ("Slow damage"), which is not built.
4. After the firm position, an entry counts only once its whole batch has
   been read, found whole (3.3), and found to carry the cut count `state`
   holds. What its header settles is settled before anything else is
   read: of a batch with an older count, no entry past the firm position
   is read at all. The first batch that is not whole, or carries an older
   count, and everything after it, is **cut**; so is anything after a walk
   that ended.
5. **Where the log ends** after the firm position is decided from what
   must be there, reading only what decides it (3.5, "What the walk
   reads"). After a whole batch, the log ends there when fewer bytes are
   left in the segment than a header and one entry of no payload, or when
   the bytes that would hold the next header's start can be read and do
   not begin a valid header that follows the entry just read and carries
   the current cut count (a wrong mark settles it in 8 bytes). Inside a
   batch, the next entry's own bytes decide, or a header's. Only when the
   bytes a decision needs cannot be read is the end unreadable.
6. After the firm position, a read the device fails ends the log **for
   this open only** (`Opened::unreadable_end`: the segment, the offset of
   the read that failed and the index expected there). Nothing past it is
   cut, dropped or written over, and the cut count stays: the log may
   continue past it, and the caller can tell that from an end the open
   found. The log refuses appends (`LogError::EndUnreadable`) until it is
   opened again, or until a cut (3.9) or giving it up (3.9, "Giving up an
   unreadable end") discards what may follow. An open that can read it
   takes what follows as any whole tail of the current cut count. At or
   before the firm position a read the device fails is
   `LogError::Unreadable`, which the caller tells apart from damage.

On damage the open returns it (`LogError::Damaged`: what, the segment, the
offset and the index expected there) and writes nothing: nothing is cut,
and the marker and the segment run stand. It hands `state` back
(`OpenFailed`), so that the caller can record what it decides
(server-storage.md 6.12): in repair on a cluster, stop on a single server.
It hands `state` back on every other error too, so that the open can be
tried again in the same process; a `state` whose own write failed refuses
every update until it is opened again.

Every batch kept after the firm position is **written again** as the
walk goes, with synchronous writes, from the buffers the walk verified it
in (3.11): its entries as they are read, held up to 1 MiB and written in
runs, and its header last, once the batch is found whole and current
(header and entries in one write when they were held together). Nothing is
read for it a second time. An earlier process may have written the batch
and stopped without a power failure, or seen a flush of it fail, leaving it
whole in the system's cache only: a flush would find nothing to do and
vouch for bytes the device does not hold. A batch that is not kept has its
header never written, and the entries of it already written are the bytes
the walk read there, so the next walk finds it as this one did. Entries at
or before the firm position are not written again: what the marker covers
was written by a synchronous write that returned, and what the start
covers is in a checkpoint, which covers only published entries, published
only once a marker covered them (server-storage.md 6.5 and 6.7); the
marker is behind the start only when a lost copy of `state` took it back
(1.5), after those entries were on the device. Then, in this order:

1. `log/` is made if it is missing, and the store folder flushed, on every
   open: an earlier open may have made `log/` and failed to flush, and a
   later one that finds it must not take its name for durable. The same
   rule holds for every name the log makes: its folder is flushed after
   it, whoever made it and whenever (3.7).
2. One `state` update moves the marker to the last entry kept (its
   committed position unchanged) and drops the listed segments after the
   one the log ends in (none when the log ends at an unreadable place): a
   marker advance in one slot when only the marker moves, both slots
   otherwise.
3. Segment files `state` does not list are removed, and `log/` is flushed,
   on every open.

A crash at any point leaves a log that the next open reads to the same end:
what is written again during the walk is what the walk found, as it found
it; until step 2 the marker is where it was, and the dropped segments are
after the end; step 3 removes only what `state` no longer lists. Nothing
after the end is changed at the open (what was written again of a batch
that is not kept is the bytes the walk read there, and never its header):
a torn batch stays torn, and a batch of an older cut count stays older,
however a later crash settles the system's cache, so nothing there decides
the end differently. The next batch is written where the log ends.

**A tail that comes back is harmless.** A later open keeps what follows
an earlier open's end when it finds it whole, chained and of the current
cut count. Only an unreadable end can give that: a torn batch cannot
become whole (the device holds a subset of what was written), and a batch
of an older count stays older. Such a batch was written by this server
after the marker the earlier open ended at:

- On a single server nothing after the marker was confirmed, unless the
  marker itself went back with a lost copy of `state` (1.5); then the
  batch is one that was confirmed, and getting it back is what is wanted.
  An open that ended at an unreadable place takes no appends, so nothing
  is written over such a batch before an open can read it.
- On a member of a cluster, a log longer than it last reported is an
  ordinary case for the leader: its consistency check keeps the entries
  that match, and has the follower cut those that do not (7.1), which the
  cut count then keeps out for good.

**What appends leave behind.** Appends write at the end the open found.
After an open that ended at an unreadable place they are refused, so they
never write over a batch a lost marker may have confirmed; after a cut
that moved the end before that place (which raises the cut count), after
what may follow it was given up (which lists a fresh segment, 3.9), or
after an open that read past it, they go on. What remains past a new batch
is never read as part of the log unless it truly continues it: a batch
counts after the marker only if its header names the entry just read as
the one before its first (a SHA-256 hash, so an old batch cannot name an
entry written after it) and carries the current cut count, and an entry is
read only inside such a batch. Old bytes inside a new batch's span are
overwritten, or end the walk where they do not chain.

A part of a batch written to a new segment whose `state` update was lost is
not kept: the segment is not listed, so it is not part of the log. Its
entries were never reported durable.

The open returns the committed position the marker recorded as
**unconfirmed** (`Opened::recorded_committed`): a lost or unreadable copy
of `state` can have taken it back one advance (1.5).

### 3.7 Making the next segment

`Log::prepare`, called by the caller ahead of need, and by an append that
needs the next segment and finds it missing:

1. create the file (or open the one a refused attempt left), take its space
   (`File::allocate`), flush it;
2. flush the folder, so that its name is durable before `state` can list
   it;
3. open it for synchronous writes.

A disk too full for it refuses the append (`LogError::NoSpace`) before
anything of the entry is kept, and so does an allocation that fails part
way; neither stops the log, since nothing listed changed, and a later call
finishes the file: it opens the file the refused call made, and flushes it
and the folder as if it had made it. A failed flush stops the log. A
segment number whose run `state` could not list (the run's end past the
largest number, 1.2) is refused before anything is made, so that no batch
is written into a segment `state` would then refuse. A crash at any point
leaves an unlisted file, which the next open removes.

**Room kept at a segment's end.** The caller can ask the log to keep a
number of bytes free at the end of the segment entries go to
(`Log::keep`). An entry appended with `Log::append` leaves them free: one
that would reach into them goes to the next segment instead, as one that
does not fit at all does, and is refused for the disk like any such
entry when the next segment cannot be made (`LogError::NoSpace`, nothing
kept). An entry appended with `Log::append_kept` may take them. The log
writes nothing for the room: it is a rule on where entries go, so a
segment can end short by up to that many bytes. The store keeps the room
the entries that end its open groups need (6.3); with no group open it
keeps none. An entry that cannot fit in an empty segment beside the room
kept is refused (`LogError::BesideKeptRoom`), so that a caller can tell it
from an entry that cannot be right.

### 3.8 A batch flush

`Log::flush_batch` writes the open batch (3.3), every batch carrying the
current cut count:

1. the entries that fit in the current segment, as one batch, with one
   synchronous write after the last batch there;
2. the rest, if any, as one synchronous write at offset 0 of the spare:
   its header (first index: the batch's first entry there; previous hash
   and term: the entry before) followed by the second batch;
3. one `state` update: the marker (the last entry's index and hash, and the
   committed position, which never goes down) and, when step 2 ran, the
   run with the spare added. The marker alone is a marker advance (one
   write and one flush of `state`); with the run, both slots.

A synchronous write is on the device when it returns (`O_DSYNC` on Linux;
elsewhere each write is followed by `sync_data`), so that it is the log's
flush: steps 1 and 2 are durable before step 3 begins, and a failed write
is reported by the write itself. The entries become durable when step 3
returns. A batch that stays in one segment costs one synchronous write and
one write and flush of `state`; one that reaches the next segment costs two
synchronous writes and both slots of `state`, two writes and two flushes.

| A crash | leaves |
|---|---|
| before or during step 1 | the old marker; the batch absent, torn, or (if the write landed whole) whole after the marker, kept by the next open |
| during step 2 | the same, for the part in the current segment; the spare unlisted, removed by the next open: the entries of one flush that reached the spare are lost while those before them in the current segment are kept, so a flush is not whole or nothing across a segment's end, and what must be (a file replaced under its name) is one entry (5.2) |
| during step 3 | the old copy of `state` or the new one: the batch is durable on the device either way, and the next open moves the marker over it if the copy is the old one (a part in the spare is lost with the old copy, 3.6) |
| after step 3 | the batch durable |

Any failure stops the log. An entry the failed call wrote may be found
whole at the next open; the failed call reported nothing durable.

`Log::set_committed` records a higher committed position on its own: a
marker advance in `state`. Giving a committed position, through either
call, confirms it for cuts (3.9).

**The committed position is bounded by the log's own entries.** What a
caller gives is the last entry of this log known to be committed: on a
single server the last entry of the flush; on a cluster the lower of the
leader's committed position and the last entry of this log known to match
the leader's (Raft's rule for a follower's commit index). `flush_batch`
refuses one past the last entry it makes durable, and `set_committed` one
past the durable entry, with nothing written and the log going on. The
bound matters because a cut is refused at or before the committed
position: a follower that recorded its leader's committed position while
its own log held stale entries from before it (never committed, from an
old term) would refuse, for good, the cut that removes them; and a
position past the log's end would protect entries the log does not hold
while letting a cut after it remove what lies between. So every `state`
update keeps the committed position at or before the marker's index, when
the copy it starts from does: a flush and `set_committed` by the bound; a
cut lowers the marker only to the entry before an index past the
committed position; an open, giving up and retiring move the marker
forward or leave it; the first open of a version 1 copy writes its values
unchanged. A copy this log did not write may hold a committed position
past its marker: the open keeps it as it is, nothing repairs it, and the
cut guard protects every entry through it. With the durable entry at 6
and a recorded committed position of 7, `set_committed(6)` confirms and 7
stays; a cut from 7 or before is refused, and a cut from 8 finds nothing
to remove.

### 3.9 A cut

`Log::cut` removes the entries from an index on (server-storage.md 7.1).

**What it refuses**, with nothing changed: every cut until the caller has
given a committed position since the log was opened
(`LogError::CommittedUnconfirmed`), because the one the marker recorded
can be one advance behind (1.5); then an index at or before the committed
position recorded (3.8), at or before the entry the log was opened from,
or at or before the one before the oldest entry its last retirement still
needed, which are all committed; and an index before the first entry the
log holds. On a single server nothing cuts; on a cluster the caller learns
the committed position from the current leader before it cuts.

Entries of the open batch are dropped in memory. When the marker covers
entries that are cut:

1. the walk finds the first cut entry: the place the log will continue
   from is its batch's header when it is its batch's first entry, else the
   entry itself;
2. one `state` update, written to both slots, lowers the marker to the
   entry before it, raises the cut count by one and drops the listed
   segments after the one that holds it. **The cut is done from the moment
   the first slot's flush returns**: an open takes that copy (1.3);
3. the files of the dropped segments, and of the spare if segments were
   dropped (its number changed), are removed, and `log/` is flushed, on
   every cut.

Nothing is written to the segments. The batches written before the cut
stay where they were, after the lowered marker, and carry the old cut
count, so no walk takes them for part of the log again (3.6), even when
the cut entries are appended again, byte for byte, and the batch after
them chains from them. Appends continue from the place found in step 1:
the next batch is written over it, and a walk then meets that batch's
header where the cut entry was, which ends the batch the cut entry was in
(3.5 rule 2).

| A crash | leaves |
|---|---|
| before step 2 | the old marker, cut count and run; nothing was cut |
| during step 2, before the first slot's flush returns | the old copy of `state`, or the new one if its write landed: nothing cut, or the cut done |
| after the first slot's flush returns | the cut done: the next open reads the new copy, writes it to both slots, ends the log at the entry before the cut and removes the dropped segments' files. Unless that slot, the only one with the new copy, is lost or cannot be read before that open: the open then takes the old copy, and the cut is undone, as one slot lost costs the update it held alone (1.5) |
| after step 2 | the cut done; dropped files still there are removed by the next open |

**What it returns** (`CutDone`) says what it did: the last entry left, how
many entries of the open batch were dropped, how many durable entries were
cut, the cut count `state` recorded (none when nothing was written), the
unreadable end it discarded what may follow, if the log had one, the fresh
segment it listed, and the segment files it removed. A cut that finds
nothing at or after its index changes nothing and says so.

**A log that ends at an unreadable place** (3.6) has no durable entry past
its end, and takes no appends. A cut at or before its durable entry is the
cut above: the log then ends before the place, the batch that follows the
new end carries an older cut count, and appends go on from the new end. A
cut from the entry after the durable one gives up what may follow the
place, as below; it is judged by the same refusals as any cut, and once a
committed position is confirmed it always passes them (the committed
position is at or before the durable entry, 3.8). A cut from an index
further on removes nothing, as on any log that holds nothing there, and
the log still ends unreadable: a cut never removes anything before its
index.

**After a cut of durable entries that ends the log before a place that
failed to read** (whether the place was given up behind a fresh segment,
which the cut drops, or the cut was the first thing done about it), what
is certain is that nothing written before that cut is part of the log
again: it carries an older cut count. The place itself is not settled.
Appends continue in that segment from the cut. When it has room for the
next batch, batches are written over the place in time, with synchronous
writes like every batch; when it has too little, the writer starts the
next segment (3.3), and walks move to it before they reach the old range
(3.5, rule 1). Wherever a later walk still needs bytes at the place, an
open that cannot read them at or before the marker fails
`LogError::Unreadable`, as for any place, and one whose end falls on them
ends unreadable again, and it is given up again.

**Giving up an unreadable end** (`Log::give_up_unreadable_end`, and a cut
from the entry after the durable one of a log that ends at an unreadable
place) discards whatever may follow the place, for good, whatever an open
can read there later: it carries an older cut count. Raising the cut count
alone would not do: the next open
would still read the bytes after the last entry to decide whether a batch
begins there, and fail on the same place. So the log continues in a fresh
segment that a walk moves to from the last entry, by rule 1 of 3.5, before
it reads anything more of the segment it ended in:

1. the next segment is made as in 3.7, and its header, naming the entry
   after the last verified one as its first and that entry's hash and term
   as the previous ones, is written with a synchronous write;
2. one `state` update, written to both slots, lists it and raises the cut
   count by one; the marker stays at the last verified entry. **It is
   done from the moment the first slot's flush returns**, as a cut is.

Appends then go to the fresh segment, and walks read nothing more of the
segment the log ended in past the last verified entry, until a later cut
of durable entries drops the fresh segment and takes the log back into
that segment (above, "After a cut of durable entries"). The operation is
refused, with nothing written, when the log does not end at
an unreadable place, when the entry the caller names (index and hash) is
not the last one the open verified, and when `state` lists segments after
the one the log ends in. No write of this log leaves that. Every `state`
update keeps the marker's entry in the last listed segment, or just before
its first entry: a batch flush lists a segment only with the marker in it
(3.8); a cut keeps the run to the segment that holds the place it cuts at;
an open moves the marker to the entry it ends at and keeps the run to the
segment that holds that end; retiring never drops the last segment (3.10);
giving up lists one that begins right after the marker. A lost copy of
`state` goes back to an older copy, made under the same rule. So a walk is
in the last listed segment once it has passed the marker, and an open can
end unreadable only there. A disk too full for the segment refuses it as it
refuses an append (`LogError::NoSpace`, 3.7). It needs no committed
position: it removes nothing at or before the durable entry
(server-storage.md 6.3).

| A crash | leaves |
|---|---|
| before step 2 | the old copy of `state`: nothing given up; the fresh segment is unlisted, removed by the next open, which ends at the unreadable place again |
| during step 2, before the first slot's flush returns | the old copy, or the new one if its write landed: nothing given up, or given up |
| after the first slot's flush returns | given up, unless that slot is lost or cannot be read before the next open (1.5) |

### 3.10 Retiring

`Log::retire` is given the oldest entry still needed (the entry after the
oldest kept checkpoint, or older for another server, server-storage.md 6.7
and 7.5). It retires, from the front, every segment whose next segment
begins at or before that entry, never the last:

1. one `state` update, written to both slots, drops them from the run;
2. their files are removed and the folder flushed.

A crash between the steps leaves unlisted files, removed by the next open;
`state` never lists a segment that is gone. No cut reaches back before the
oldest entry needed afterwards.

### 3.11 Faults and bounds

- **What is read back is never made durable by a flush alone.** After a
  flush fails the system can drop the unwritten bytes and still show them
  from its cache; a later flush, by this process or another, finds nothing
  to do and succeeds. So what must become durable is written again by
  this process with a synchronous write, and only that write's success
  counts. Where it applies:
  - the tail an open keeps after the firm position is written again, from
    the buffers the walk verified it in, before the marker moves over it;
    what is at or before the firm position is on the device already (3.6);
  - `state`'s open writes the copy it chose back, as the bytes it read,
    before it writes over the other slot (1.3);
  - every batch and segment header is written with synchronous writes, so
    nothing the log writes waits on a flush;
  - `Log::prepare` may find a file a refused call of this log made; its
    pending writes were never dropped, since a failed flush stops the log,
    and it is flushed after it is finished. An open removes such files, so
    no later process uses one;
  - segment headers are read back at an open and never flushed by it:
    they were written synchronously before their segment was listed;
  - for folders, the same rule is a flush of the folder after every
    change the log makes and at every open, whoever made the change and
    whenever (3.6, 3.7, 3.9, 3.10).
- **Whatever is checked is what is used.** A range of a file is read once
  into memory, and every decision about it (hashes, counts, lengths, the
  fields returned to the caller) and every write-back of it uses that
  buffer; nothing is read a second time to be acted on. A second read can
  return other bytes than the first (a cache that dropped what a failed
  flush left, a device that misreads), and bytes that were not checked are
  not known. Every read of the log and of `state`:
  - the walk (3.5), for an open, a read and a cut: each place once, in
    steps that each read only bytes not read before; a header's fields
    and hash, and an entry's fields, hash and payload, from one buffer.
    `Log::read` returns the fields and payloads of that buffer;
  - the open's write-back of the tail: the walk's buffers (3.6);
  - segment headers at an open: each read once, 128 bytes, checked and
    decoded from them, and not read again: the walk starts after them, from
    the header decoded at the open;
  - a cut's walk to its first cut entry is the walk above; the cut writes
    only `state`. Giving up an unreadable end reads nothing: it uses the
    last entry the open verified;
  - `Log::prepare` reads nothing of a file it finds;
  - `state`'s open reads each slot once (again only after a read that
    failed, which gave no bytes), and decodes the copy it chooses, and
    writes it back, from that buffer (1.3).
- **After a failed write, flush or `state` update** the log refuses every
  call (`LogError::Poisoned`): what reached the device is unknown, the
  failed flush is never retried, and the store stops and opens again
  (server-storage.md 6.12). The refusals of 3.7 are the exceptions: they
  touch only the unlisted spare. A `state` update `state` refuses writes
  nothing to `state`; it stops the log when the call had already written
  to a segment (a batch flush, giving up), since what reached the segment
  is then not recorded and the log's memory no longer matches it. Calls
  that write nothing before their update (`Log::set_committed`, a flush of
  an empty batch, `Log::update_state`, a cut, a refused `Log::prepare`) go
  on after a refusal. A segment number `state` could not list is refused
  by `Log::prepare` before anything is written (3.7); a copy number at its
  limit is refused only at the update.
- **Everything the log reads is checked before it is used**: headers by
  their hashes, lengths against the batch, the segment and the format's
  bounds (3.4), entries by the chain. No length read from disk makes the
  log hold more than one record in memory, a payload of at most 64 MiB or
  a header, besides what an open holds of a batch it writes again: at most
  1 MiB of its entries and one more entry (3.6).
- **One owner.** The log owns `state` and the store folder's lock from its
  open until it is dropped (`Log::into_state` hands `state` back). Every
  call that writes checks that the lock is still held, so a log of a
  process that has stopped writes nothing. The other fields of `state`
  (the term and vote, the repair record) change through
  `Log::update_state`, which refuses to touch the segment run, the marker
  and the cut count.
- **The open batch** is at most what is left of the current segment and one
  more segment.
- Every listed segment is kept open while the log is.

## 4. The page file

`<store>/pages` (server-storage.md sections 6.4 to 6.8), read and
written by `om_store::pagefile`. Its first 16 KiB are four superblock
slots of 4,096 bytes; page `n` (from 1) is the 16,384 bytes at byte
`n * 16384`. The pages of the trees (section 2), the meta streams of
checkpoints (4.3) and free pages share the same numbers.

### 4.1 Versions

What the page file holds is a line of **versions**, each a pair (entry,
step), ordered by entry, then step:

- the changes an entry makes are version `(entry, 0)`: every page a tree
  writes for the entry is born at it;
- the pages a checkpoint writes for itself (its meta stream) are born at
  `(entry, number)`, where `entry` is the last entry it covers and
  `number` the checkpoint's number. A checkpoint **is** version `(entry,
  number)`: its trees, and its own meta stream.

A page leaves the newest version when a tree releases it (or the subtree
it was in) for an entry `E`: it **dies** at `(E, 0)`. Between its birth
and its death every version reaches it; no version at or after its
death does. Two checkpoints at the same entry are told apart by their
steps, and a checkpoint's meta stream is reached by that checkpoint's
version alone (the next checkpoint's version is at or after the meta
stream's death).

### 4.2 A superblock copy

Each copy is written at the start of its slot; the rest of the slot is
not read. Slots 0 and 2 form one pair, slots 1 and 3 the other: a
checkpoint's two copies are in one pair, 8 KiB apart, so that a run of
damaged bytes shorter than 4 KiB reaches at most one copy of each
checkpoint.

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | `OMPAGES` followed by a zero byte |
| 8 | 2 | superblock format version, 1 |
| 10 | 2 | zero |
| 12 | 4 | body length `L`, 96 in version 1 |
| 16 | 8 | the checkpoint's number |
| 24 | `L` | body |
| 24 + `L` | 32 | SHA-256 of bytes 0 to 24 + `L` |

The body, version 1:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | the index of the last entry the checkpoint covers |
| 8 | 8 | that entry's term |
| 16 | 32 | that entry's hash |
| 48 | 1 | the tree format version of its trees (section 2) |
| 49 | 7 | zero |
| 56 | 8 | the number of the first page of its meta stream |
| 64 | 32 | that page's hash (section 2.5) |

A copy is **valid** when the mark, the length and the hash check, the
zero fields are zero, and neither the number nor the meta page is 0. A
valid copy of a newer superblock or tree format version makes the open
fail rather than pass over it. A copy whose first 8 bytes are zero is a
slot never written, or cleared.

A checkpoint's **number** is one more than the highest number of a valid
copy the last open saw, or of the last checkpoint written since. A number
whose copies never reached the disk can be used again; an open overwrites
every other copy that could hold it first (4.6), and a checkpoint is
identified, where it matters, by its number and its meta stream's first
page together (4.4, the predecessor). A valid copy at the highest number
there is (2^64 - 1) makes the open fail before it writes anything: no
checkpoint could follow it.

### 4.3 The meta stream's pages

A checkpoint's meta stream (4.4) is a byte stream kept in pages of the
overflow kind (section 2.4), each stamped with the checkpoint's number:

- **data pages** hold the stream, 16,344 bytes each except the last;
- **directory pages** each hold, as their data, a reference to the next
  directory page (its number and hash, 8 + 32 bytes; all zero for the
  last) and then 1 to 407 references to data pages, in order.

The superblock names the first directory page. Each page is read with
the hash that names it (section 2.5), so every byte of the stream is
checked before it is used; a stream longer than the file's pages, one
that names a page twice, or a directory page of another kind or length,
is malformed, so a stream can never take more memory than the pages it
occupies. The stream is written whole at every checkpoint: a checkpoint
shares no meta page with another.

### 4.4 The meta stream, version 1

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | `OMMETA` followed by two zero bytes |
| 8 | 2 | meta format version, 1 |
| 10 | 6 | zero |
| 16 | 8 | the checkpoint's number |
| 24 | 48 | the entry: index, term (8 each) and hash (32) |
| 72 | 1 | the tree format version |
| 73 | 7 | zero |
| 80 | 8 | the predecessor's number: the newest checkpoint on disk when this one was written; 0 for none |
| 88 | 16 | the predecessor's version: entry and step (8 each); zero for none |
| 104 | 40 | the predecessor's meta stream: its first page's number (8) and hash (32); zero for none. With the number, this identifies the predecessor at open |
| 144 | 8 | `end`: the file's pages, page 0 counted; pages `1..end` exist |

Then, in order:

1. **The trees**: a count (4 bytes), then for each tree in the order of
   its name's bytes, each name once: the name's length (1 byte, 1 to
   255), the name, and the root's page number (8) and hash (32). The page
   file gives names no meaning; the engine names a tree per hosted file
   and one for the rest of the state (server-storage.md 6.2). At most
   65,536 trees: an open reads and checks every root, one 16 KiB page at
   a time, and holds the table (at most 19 MiB) in memory, so a store at
   the limit opens with any cache size.
2. **The restore points listed**: a count (4 bytes), then for each: the
   name's length (1 byte, 1 to 64), the name (UTF-8), the checkpoint's
   number (8), its entry (48), its version (16), and its meta stream's
   first page, number (8) and hash (32). A checkpoint kept as a restore
   point lists itself with page 0 and a zero hash: its own stream is the
   one being read. At most 65,536.
3. **The restore points retiring**: the same layout. These are the
   restore points the predecessor lists and this checkpoint does not,
   told apart by their versions, never by their names (a name dropped
   and kept again names a new restore point, and the old one retires by
   this rule); they are kept while the predecessor is on disk.
4. **The free pages**: a length (8 bytes), which is `ceil(end / 8)`, and
   a bitmap: bit `n % 8` of byte `n / 8` is set when page `n` is free.
   Page 0 and bits past `end` are clear.
5. **The dying pages**: a count (8 bytes), then 81 bytes each, in page
   order:

   | Offset | Size | Field |
   |---:|---:|---|
   | 0 | 8 | the page's number |
   | 8 | 32 | its hash |
   | 40 | 16 | its death: entry and step |
   | 56 | 1 | bit 0: its birth is known; bit 1: it was dropped with what it refers to, which has not been taken down yet; other bits zero |
   | 57 | 16 | its birth, when known; zero otherwise |
   | 73 | 8 | its hold: the number of the first checkpoint whose map records it settled, when an older map on disk records it unsettled; 0 for none (4.5) |

6. **The shared pages**: a count (8 bytes), then 28 bytes each, in page
   order: the page's number (8), how many trees reach it (4, at least 1),
   and the latest version (16) at which a tree stopped reaching it.

The stream ends there. Every count is checked against the bytes left
before anything is allocated for it; a dying page born at or after its
death, a dying or shared page that is free or outside `1..end`, records
out of order, or a root, meta page or restore point outside `1..end` make
the stream malformed. Every page the meta stream occupies must be in use
in its own map, and so must every tree root.

**The map** (items 4 to 6) is the state of the file's pages at the
checkpoint's version. A page that is neither free nor dying is in use: a
page of the checkpoint's trees, of its meta stream, of an older
checkpoint's meta stream that is still dying, or reached by a dying page
that has not been taken down yet. Pages that units of later entries had
taken when the checkpoint was written are recorded free; the map is
rebuilt for them when those entries are applied again (4.7).

### 4.5 The map's rules

- **Reuse.** A dying page becomes free when it is **settled** (its birth
  is known and, if it was dropped, its references taken down), no **kept
  version** lies in `[birth, death)`, and its hold is at most the lowest
  number of a checkpoint on disk. The kept versions are the two
  checkpoints on disk (and the one being written), every restore point a
  superblock on disk lists (a checkpoint's own list and, while its
  predecessor is on disk, the retiring list), and the pins. A pin is of
  the trees at an entry, `(entry, 0)`, and only of a version the page
  file has: the newest (its entry is the last entry whose unit
  committed, or the newest checkpoint's when that is later), a
  checkpoint or restore point on disk, or a version another pin keeps. A
  pin of any other entry is refused: an entry that changed nothing has
  no version of its own, and the page file cannot tell it from an entry
  whose unit has not committed yet, whose commit could free the pages
  such a pin had been handed. A reader of such an entry pins the newest
  version (`PageFile::pin_newest`, which reports the entry it pinned).
  A pin keeps no meta page (birth step above 0), so it takes the roots
  of its version as it is taken and keeps them: from memory for the
  newest version, the newest checkpoint's and a version another pin
  holds; from the meta stream of an older checkpoint or a restore
  point, read while the I/O lock is held, which a reclaim, a checkpoint
  and a restore point's drop hold too, so that none of them frees,
  reuses or retires those pages first. Two pins of one entry are of one
  version and carry the same roots; a pin whose roots cannot be had is
  refused: the version a checkpoint is writing, or a meta stream that
  does not read back (with the page's fault, so a read the device failed
  is told from bytes that do not check) or that breaks the format or the
  open's rule on shared roots. A birth not known yet counts as the earliest.
- **Settling** needs the page's bytes: its birth is its stamp (section
  2.2), and an index page's children carry theirs; a dropped page's
  references are what `Page::references` lists. The bytes are at hand
  for a page not written yet; otherwise they are read, a page at a time,
  by `PageFile::reclaim`, which takes at most a given number of dying
  pages per call, and by a reservation or a checkpoint short of free
  pages. A reclaim reads a dying page from the file, never from the
  cache, so whether its read fails does not depend on what readers
  cached; a read that fails leaves the page dying and unsettled, and
  what it refers to untouched, is reported, and is met again by the next
  pass, which goes on past it to the other pages. (A read the trees make
  while applying an entry may still be served from the cache, and so
  miss a read error a cold read would meet; that makes the apply fail or
  not, never the map different.)
- **Holds.** A map on disk can record a page unsettled, or in use below a
  dropped page it records unsettled. Opening that checkpoint will need
  the page's bytes again, so when the running process settles such a page
  it sets the hold to the next checkpoint's number, and the page is not
  reused until every checkpoint on disk is at least that one: two
  checkpoints later. The pages a held page refers to are held the same
  way when they settle in turn: such a map records them in use below it.
- **Shares** (section 6.8, Rodeh's method). A page reached by more than
  one tree has a count; a page without a record is reached by one. A
  clone raises its root's count. A unit that copies a page whose count is
  above 1 (counting what the unit's earlier releases raise) reads the
  page and raises the count of everything it refers to, since the copy
  refers to it too, and lowers the page's own. A page whose count reaches
  0 dies, at the latest version at which a tree stopped reaching it; if
  it was dropped, what it refers to loses one count each when it is
  taken down, and dies the same way at 0.
- **A function of the changes.** The map after a sequence of calls from a
  checkpoint is a function of the map the checkpoint names and the calls:
  the units committed (in order), the reservations, the checkpoints, the
  pins and the reclaims. It takes nothing from a clock, randomness, the
  order of a hash map, or the page cache: a commit and a reclaim learn
  births and references only from pages not written yet and from the
  pages a reclaim examines (whose bytes are the same whether they were
  cached or read), and pages are taken lowest number first. So applying
  the same entries twice from the same checkpoint, with the same
  checkpoints, pins and reclaims between them, gives the same map, byte
  for byte, and the same page numbers. Recovery applies the entries
  after the checkpoint with the pins gone; the first run's pins and
  reclaims may have differed, and the map recovery rebuilds is then
  another correct one for the same trees.

### 4.6 Writing and reading

- **Creation.** Checkpoint 1, at entry 0 with no trees, is written to
  `pages.new` (its superblock copies in slots 0 and 2, its meta stream in
  pages 1 and 2), which is flushed, renamed to `pages`, and the store
  folder flushed. So `pages` exists only whole. A `pages.new` left by a
  creation that did not finish is removed first.
- **The callers' contract.** One caller applies entries, in order, one
  entry at a time: it reserves the entry, runs the entry's one unit of
  work (every tree's pages and releases, the trees made, dropped and
  renamed, and each changed tree's new root, committed once), and is done
  with the entry before it starts the next; it may reserve later entries
  ahead. Another caller checkpoints and reclaims; readers come at any
  time. The page file refuses what falls outside this, and makes each
  check in the same hold of its lock as the change the check guards:
  1. an entry has one open reservation at a time: a second, while the
     first is open, is refused (one after the first is dropped is not);
  2. an entry has one unit of work, and one unit is open at a time: a
     unit while another is open is refused, and so is one for an entry
     that has committed one (or one before it); a unit dropped, or whose
     commit was refused, may be begun again;
  3. a reservation is checked, its pages promised and it is opened in one
     hold, so a checkpoint sees it open or it sees the checkpoint's entry
     fixed;
  4. a checkpoint at `E` fixes `E` at its first check, in that check's
     hold: it is refused while a reservation for an entry at or before
     `E` is open, and from then until it is installed or fails, a
     reservation, unit or commit at or before `E` is refused; a unit of a
     later entry committed before it plans refuses it. So it covers every
     unit committed at or before `E` and none after. A refusal, not a
     wait: the two callers may be one thread, and a covered unit arriving
     late is a defect of the caller to be reported, not a race to be
     hidden;
  5. every way out of a checkpoint clears what it fixed, an unwind
     included; a checkpoint left by a panic makes the page file refuse
     every later write until it is opened again, since its plan may have
     changed the map in memory;
  6. the page file holds each tree's name and root, and only a unit's
     commit changes them. A root a unit names, for a tree it makes or
     gives a new root, must be a tree's page (not an overflow page) the
     unit wrote, and a tree's root is given at most once in a unit; a
     tree given a new root must have had its old root released by the
     unit (either way), and a page the unit releases that is a tree's
     root must be the old root of a tree it gives a new one; a tree
     dropped is one that existed when the unit began and that it gave no
     root, and the page file releases the root it holds for it; a page
     released that is still in memory must have the hash it is released
     with; no page the unit writes refers to a page that is a tree's root
     once the unit takes effect, beyond the share the map counts for it.
     A unit that breaks any of this is refused whole;
  7. the restore point a checkpoint keeps counts in the floor (4.8) from
     its first check, and a checkpoint that keeps one is refused while
     any reservation is open.

  Since a unit of a later entry committed between a checkpoint's first
  check and its plan refuses the checkpoint (4), and a keep is refused
  while any reservation is open (7), the caller that checkpoints has the
  caller that applies take no new entry for the moment of a checkpoint's
  first check and plan, and holds no reservation open when it keeps a
  restore point; otherwise both refusals repeat for as long as the
  applier does not pause.
- **A checkpoint** of the newest version, at entry `E` (every unit
  committed so far is of `E` or earlier), of the trees as the page file
  holds them: it takes no roots from its caller. Its copies replace the
  older checkpoint's, so the newest must be usable first, or both
  checkpoints left on disk would be refused at open. So before it reads
  or writes anything it refuses a root the reader would refuse: one not
  in use in the newest version (free, dying, or a page of the newest
  checkpoint's meta stream), and one page named by more trees than the
  map counts sharing it. A unit cannot leave either, but a table #719
  wrote from roots its caller gave can (a tree's root that is a page
  inside another tree passes the open, which would have to walk every
  tree to see it, and dies when that tree is dropped and taken down).
  Such a table can also leave a page of the newest checkpoint's meta
  stream dying ("An open", below), which refuses the checkpoint too,
  before the plan would mark that page dying again. Then it reads back from the file every tree's root that is not in
  memory, and checks it, and is refused, naming the tree, when one does
  not read back. The writer keeps every limit the reader enforces
  (trees, restore points, names, numbers), and the meta stream goes
  through the reader's own decoding before any byte of it is written.
  Short of free pages for its meta stream, it reclaims first.
  1. the pages the roots reach that are only in memory are found (a page
     on disk never refers to one in memory); a page in memory of the
     newest version that no root reaches (a unit wrote a page no tree
     names) refuses the checkpoint, with nothing written;
  2. the dying pages in memory that were dropped are taken down (after a
     restart only the disk is left to read them from), the newest
     checkpoint's meta pages die at the new version, and the meta stream
     is laid out in pages taken from the free ones (growing the file if
     it must, drawing on the reserve; 4.8);
  3. the tree pages and the meta pages are written in page order, in
     runs of up to 64 pages, and the file is flushed;
  4. the superblock copy is written into the first slot of the pair the
     newest checkpoint does not hold, and flushed;
  5. then into the second slot of that pair, and flushed. The checkpoint
     that pair held is retired, and so is every restore point only it
     listed.

  A crash before step 4 leaves both checkpoints on disk as they were:
  step 3 wrote only pages that neither reaches nor their maps need
  (4.5). A crash during step 4 leaves the first slot holding the older
  checkpoint's copy, a torn copy, or the new one; the second slot holds
  the older checkpoint's other copy. A crash during step 5 leaves the new
  checkpoint's first copy whole, with its pages flushed before it. A
  write or flush that fails makes the page file refuse every later write
  until it is opened again (section 6.12); a refusal writes nothing.
- **An open** (section 6.7, step 2) flushes the store folder and reads
  the four slots one at a time. It opens on the checkpoint with the
  highest-numbered valid copy when that checkpoint's meta stream reads
  back, decodes, and agrees with its superblock (number, entry, tree
  format), and its tree roots read back with the hashes it names, are not
  overflow pages, were written at or before its entry, and are in use in
  its map, no root page named by more trees than its map counts sharing
  it (a clone shares its root; a table #719 wrote from roots its caller
  gave could name one page for two trees with no share, and dropping one
  of them would mark the page dying while the other still names it). It
  does not look for a root that is a page inside another tree, which a
  table #719 wrote could hold too: that would take a walk of every tree. A
  unit cannot make one (rule 6). In such a table, dropping the tree whose
  root is the inner page frees that page while the other tree still
  reaches it; once the page is taken again, the other tree's reads under
  it fail their hash check (reported as damaged or stale, never returned
  as good), and if the other tree is then dropped too, the map takes the
  page down by its number under the old hash: whatever now holds it is
  marked dying and never freed (its bytes never check), a unit releasing
  it is refused, and a checkpoint is refused when it is a root or a page
  of the newest meta stream. Dropping the outer tree first leaves the
  inner tree's root dying and refuses every later checkpoint.

  **An open gives nothing up** (#750). Whatever would make it give
  something up stops it, with an error, before it writes anything, and
  leaves every slot as it was:
  - a read the device fails, of any slot (it could hold a checkpoint
    newer than any read, even when the other slot of its pair shows an
    older one: the checkpoint between can have lost both of its copies)
    or of the newest checkpoint's meta stream or roots
    (`OpenError::Unreadable`, naming the slot, or the checkpoint and the
    page). A read the device fails says nothing of the bytes, which a
    later read may return whole; the store opens again later;
  - the newest checkpoint's bytes that are not there or do not check
    (`OpenError::Damaged`).

  Either error says what giving it up would lose: the restore points the
  checkpoint lists that were kept after the checkpoint the open would fall
  back to (the next valid copy), which that one cannot list, or that they
  are unknown when its own table could not be read. Each checkpoint lists
  the points of the one before it that were not dropped and the one it
  keeps, so that is exactly what it lists and the older one does not.
  Either error also carries the approval that gets past it
  (`OpenError::give_up`, a `GiveUp`): the checkpoints to give up and the
  slots to write over unread, and the checkpoint the open would then be
  on. Each checkpoint in it is named by its identity: its number and its
  meta stream's first page and hash, from its superblock copy. The hash
  covers the whole stream, so a checkpoint whose number comes again (the
  next checkpoint after one is given up takes the given-up one's number)
  has another identity, unless its contents are the same in every byte, at
  the same pages: then it describes the same loss and the same landing,
  and nothing needs to tell them apart. The approval also carries what
  goes with it: for each checkpoint it gives up, the restore points lost
  with it (or that they cannot be known), and for each slot it writes over
  unread, that anything kept after the landing may go with it. An
  approval is offered only when its landing opens (the open reads the
  checkpoint it would fall back to, on this error path only); otherwise
  there is none, and the error says why that checkpoint cannot be used
  either. Giving up is an explicit call
  (`PageFile::open_giving_up`) for damage and for a read that keeps
  failing alike, given such an approval; its caller records the error
  durably first. The call learns, writing nothing, what it would give up
  (every slot the device fails to read, and the two newest checkpoints
  with a valid copy until one opens) and where it would land, and goes on
  only when that is exactly the approval. Otherwise it writes nothing: it
  is refused when nothing stops the open any more, and otherwise returns
  the error for what the approval does not cover (or for the last
  checkpoint it would give up), carrying the approval for what is so now.
  So the loss the caller recorded is the loss that can happen, whatever
  was damaged in between (another landing) and whatever was written since
  (a number that came again), and a stop during the call loses no report.
  It reports what it gave up (`Opened::passed_over` with what was lost,
  `Opened::given_up_slots`). Any other failure of a read (the process
  stopping) fails either call. Then, before it returns:
  1. the checkpoint's copy is written into both slots of its pair, each
     flushed: the device may not hold a copy the system's cache showed
     (an earlier process's failed write or flush), and a crash during a
     checkpoint's step 5 leaves an older copy in the second slot. An open
     never writes over a copy of the predecessor here (a file this code
     wrote never holds one in this pair: pairs take checkpoints in turn);
  2. in the other pair, if a slot holds a valid copy of the predecessor
     its meta stream names, that copy is written into both slots of the
     pair, each flushed; otherwise zeros are written over both (a copy's
     length), each flushed. Both are written whatever they show, as the
     opened checkpoint's pair is: after an earlier process's failed flush
     the system's cache can show a copy, or zeros, that the device does
     not hold, and drop it later, so that a cleared checkpoint's copy
     would come back. Either way a slot that held anything else is
     overwritten before any page is: a checkpoint whose pages the store
     may now reuse must never be taken later;
  3. if the file is shorter than the map's `end`, it is extended to it
     and flushed.

  What an open's writes keep: the checkpoint opened and the predecessor
  its meta stream names keep every copy they have. What goes is what the
  opened checkpoint had already retired: bytes that do not check (taken as
  damage that stays: they will not check on a later read either), and
  copies of older checkpoints, such as the one a crash between the opened
  checkpoint's two copies leaves in its second slot. Such an older
  checkpoint's pages may still check, and its table may list a restore
  point the opened one dropped; but the opened checkpoint no longer keeps
  it. Its pages are retired with its last superblock copy and become
  reusable under the ordinary rules (an old meta page may still be dying,
  an unchanged tree page still in use), which is why it must never be
  taken later.
  Every slot was read and no checkpoint with a valid copy is newer than
  the one opened, so nothing written over is newer than it. The explicit
  call writes over what it was approved to give up too: the slots of the
  checkpoints passed over and the slots it could not read, which is what
  it reports.

  The predecessor is the checkpoint whose number and meta stream the
  chosen one names, and is kept only when a copy of it was found. The
  open frees nothing. Applying the entries after the checkpoint again
  (section 6.7, step 4) then frees what normal running frees (4.8).
- **Reading a page** returns it from memory when no checkpoint has
  written it yet, from the cache when the cache holds that number with
  that hash, and otherwise reads the 16 KiB at its place and checks them
  with `Page::verify` against the hash its parent names. A number 0 or at
  or past `end` is missing; a read that fails, or a file that ends inside
  the page, is reported as unreadable (with the bytes read); bytes that
  do not check are reported as damaged, misplaced, stale or malformed
  (section 2.5). Nothing that does not check is ever returned.

### 4.7 What a crash, a fault and a restart leave

- **The two checkpoints on disk are whole**, and so is every restore
  point a superblock on disk lists: a page is reused only when no kept
  version reaches it (4.5), and a checkpoint's own meta stream is kept by
  its version. When the newest checkpoint's meta stream or roots do not
  check, the open reports it, with the approval to give it up, and the
  explicit call given that approval takes the one before it (4.6). When
  both of its superblock copies do not check, the open takes the one
  before it as the newest, and nothing reports the restore points only
  the newest listed: the open cannot tell those copies from a checkpoint
  that never finished writing them. Either way that one's pages and its
  log (section 6.7, "What is kept") are all there.
- **Pins are gone after a restart**; what the superblocks on disk name is
  what is kept. The pages a pin kept are free or dying in the maps on
  disk, and are reused once no kept version reaches them.
- **The map is never applied twice.** The map on disk is the one of its
  checkpoint's version; the changes of later entries are in memory only,
  and are made again, once, when those entries are applied after the
  restart. A page those entries had taken is free in the map on disk,
  and a page they had released is in use there.
- **A page a failed checkpoint wrote** was free in both checkpoints on
  disk and needed by neither map (4.5), so a crash or a failed flush at
  any step costs at most that checkpoint.
- **A device that drops or misplaces a write it reported done** can leave
  a checkpoint whose superblock is valid and whose deeper pages are not
  what it names. Those pages fail their checks when read (section 6.12:
  page damage, found when a page is read), and the open does not go back
  to an older checkpoint for them.

### 4.8 Space

- **The file grows** in steps of at least 256 pages (4 MiB, configured),
  or an eighth of its size when that is more, up to 65,536 pages (1 GiB)
  a step, through `File::allocate`, so that the space is taken when the
  file grows and a later write into it cannot fail for lack of space.
- **Reservations.** Before an entry is appended, the caller reserves the
  pages applying it can take (section 6.5). A reservation succeeds when
  the free pages, less those already promised to other reservations,
  cover it and the **floor**; short of them, it first reclaims (one pass
  over the dying pages at most), then grows the file. The floor is room
  for two checkpoints' meta streams of the largest size the next
  checkpoints can need: the trees that exist now, the restore points of
  the newest checkpoint together with those listed for the next (a
  dropped point is still on disk, so a drop does not lower the floor,
  and a reopen, which lists them again, does not raise it) and one more,
  and a map in which every page of the file is dying (81 bytes a page,
  more than a shared page's record or a free bit). Two, because the next
  checkpoint retires nothing when the other pair is empty, and the one
  after frees the first's meta stream only once it is on disk. From a
  checkpoint's first check until it is installed or fails, the point it
  keeps counts too. Recovery needs this: a reopened page file never
  judges an entry against a higher floor than the one the running page
  file judged that entry's reservation against. A reopen takes a
  checkpoint `C` on disk and judges the entries after `C`'s entry. Each
  such entry's reservation was judged either while `C` was the newest
  checkpoint (`C`'s points are among those counted, and drops since do
  not lower the count), or while `C` was being written, from its first
  check on (its kept point counted then), or before `C`'s first check:
  then the reservation was open at that check, so `C` kept no point (a
  keep is refused while a reservation is open) and lists only points
  counted already. Of the rest of what the running page file knows and a
  reopened one does not, pins and the reclaim cursor do not enter the
  floor, and the map's end, which the running file may have grown past
  the checkpoint's, only raises the running floor; the trees differ only
  by those made and renamed by the entries in between, whose room their
  reservations moved into the floor (below). The cases this does not
  cover are under "Recovery fits". Commits, the taking down of dropped
  subtrees and reclaims never make a map larger than one in which every
  page is dying, so the room stays enough whatever is applied meanwhile;
  it is about 1% of the file. An ordinary entry also leaves the
  **reserve** (256 pages by default), which recovery, a follower's
  entries and the discard of a group may take. Making a tree takes its
  root page and a fixed 4 pages of room for its record in the tables
  (one more record adds at most a data page and a directory page to each
  of the two meta streams), 5 pages to reserve; a rename takes 4. The
  charge is fixed so that an entry takes the same pages each time it is
  applied (`Reservation::taken` counts it). When the file cannot grow
  enough, the reservation is refused with "full" and nothing is
  reserved: the store keeps reading and can checkpoint.
- **Recovery fits, within what is proved here.** Applying the entries
  after a checkpoint again frees exactly what normal running frees: a
  page that leaves the newest version is freed at once when it never
  reached the disk and no kept version reaches it, and the rest when a
  reclaim, a reservation or a checkpoint settles it. When the replay
  takes no checkpoint the first run did not, the versions kept during
  recovery are a subset of those the first run kept at the same point
  (the pins are gone; the checkpoints and restore points are those of
  the superblocks on disk, which the first run kept too), so no page
  recovery holds was free in the first run, and the file the first run
  grew is still there. So, for the caller 4.6 describes, when the store
  is reopened on the newest checkpoint on disk or on the one being
  written, each entry was reserved once (not extended), and the replay
  takes no checkpoint the first run did not take, recovery, reserving
  exactly the pages each entry took (`Reservation::taken`) against a
  floor no higher than the one the first run judged it against (above),
  never needs more free pages than the first run had. Three cases are
  not covered ([#734](https://github.com/OpenMaker-Dev/openmaker/issues/734));
  recovery may take the reserve (256 pages by default) for them, and
  beyond it a replay is refused as full:
  - a reopen on the older checkpoint because the newest was given up
    (4.6): the older one can list restore points the newest retired,
    which the running floor no longer counted;
  - an entry that was extended (`Reservation::extend`): the replay
    reserves the entry's whole count at its start, while the first run
    was judged for the extension later, after the entry's own units had
    freed pages;
  - a replay that the budget of pages waiting for a checkpoint forces to
    checkpoint where the first run did not (the first run reserved
    entries ahead, before the pages that fill the budget were written):
    that checkpoint keeps pages the first run freed at once.
- **The configuration** is checked when the page file is created or
  opened: a growth step of 1 to 65,536 pages, a budget of at least one
  page, a reserve of at most 2^32 pages, so that no sum the page file
  makes with them can overflow.
- **Failures latch.** After a failed write or flush, and after an
  allocation that failed other than for a full disk (an allocation can
  write), every later write, growth and checkpoint is refused until the
  page file is opened again. A full disk refuses a growth and leaves the
  page file as it was.
- **What an entry may take.** `pagefile::entry_bound(edits, height)` is
  an upper bound for tree format version 1: a put at depth `d` is at
  most `d` sets and one range delete, a delete one range delete; at each
  level a set copies a page and splits off at most one part, and a range
  delete reaches at most the two pages at its ends, a sibling for each to
  join with, and a part each join splits off; the levels are the tree's
  height plus at most `1 + log2(sets)` new ones; leaf splits and joins add
  the overflow pages of a new separator, and new items theirs. The bound
  is loose, and looser for larger entries: one put of a node at depth 1
  into a tree of height 3 is bounded by 45 pages, one at depth 3 by 82,
  and either writes 3; a thousand puts at depth 3 are bounded by about
  200,000 pages. The exact count is a
  function of the tree and the edits (section 2.7), so a reservation
  reports the pages its units took (`Reservation::taken`): an entry can
  carry it, and recovery and followers reserve exactly that.
  `Reservation::extend` adds to a reservation whose units ran out (the
  apply that ran out changed nothing).
- **Holds for groups** (server-storage.md 6.9). Before the entry that
  opens a group is applied, the store holds the room for the entry that
  will end it (`PageFile::hold`): `entry_bound` of that entry's
  store-tree edits, the group's rows and index rows deleted and the last
  entry's position written; for a staged group, the session row of the
  operation its close may complete, with a reply of the largest size
  (65,535 bytes); for a new file, its catalog rows with a name and a page
  0 of the largest size, and the table room of its tree's new name. The
  bound is at the store tree's height when the group opens, plus one: an
  ending entry that finds that tree taller takes what it needs past the
  hold as any entry extends its reservation, from free pages and the
  reserve, and can be refused as full on a disk with neither, the same
  kind of limit as the close's below. Before a staged group's part is applied, the
  store holds, for the close that will apply it, the pages section 5.8
  says. Holds are set aside as a reservation's pages are, judged against
  the same floor and grown for the same way, but kept past the entry,
  counted in `Space::groups` and recorded in the group's row. The entry
  that ends groups (a close, a publication, a discard, an `empty` entry
  for every open group) takes what they hold as its reservation
  (`PageFile::reserve_held`, which the budget of pages waiting for a
  checkpoint judges as any reservation), extended like any; what it
  writes past that may take the reserve (`Purpose::Discard`). What it
  does not take goes back to the free pages when it is done, so a
  discard is funded by the hold it ends and needs no room the disk does
  not have, within the hold's bound: an ending entry, a discard
  included, that finds the store tree taller than at the group's open
  plus one level takes what it needs past the hold from free pages and
  the reserve, and can be refused as full on a disk with neither (above,
  and #787's kind of limit). An entry not applied leaves the holds as they
  were. A page file keeps no holds on
  disk: the store's recovery holds again, before the replay, what the
  checkpoint's state records for its open groups (6.2 step 4), so the
  replay's parts and closes find what the first run held. The bound
  is our own and not a proof: it covers the close when the file's tree
  at the close is at most one level taller than at each part, beyond the
  `1 + log2(sets)` levels each part's own edits are counted to add. A
  close that needs more takes it as any entry extends, from free pages
  and the reserve, and can be refused as full. It is loose: a 4 KiB put
  holds 59 pages and its close writes about one, so a group of 10,000
  such parts grows the page file by 9 GiB while it is open, and that
  space stays in the file.
- **Pages waiting for a checkpoint** have a budget (16,384 pages, 256 MiB,
  by default): once as many pages of the newest version wait in memory,
  a reservation is refused with "checkpoint needed" until a checkpoint
  writes them. Pages that left the newest version and stay in memory for
  a pin do not count, and the entries reserved for before the budget was
  reached can take memory past it by what they write, and by what they
  add with `Reservation::extend`, which the budget does not judge (an
  entry that has committed a unit could otherwise not finish: no
  checkpoint can be taken while it is half applied).

### 4.9 Limits and unknowns

- Each checkpoint writes its whole meta stream: the free bitmap (one bit
  per page: 128 KiB for 16 GiB of pages) and every dying and shared page
  (81 and 28 bytes each). A restore point that keeps many pages keeps
  their records in every checkpoint's map while it is listed.
- The trees' roots are a table in the meta stream, not a tree: a
  checkpoint rewrites about 50 bytes and the name per tree, and an open
  reads every root.
- The floor (4.8) keeps about 1% of the file free for checkpoints.
- What an open and a checkpoint hold in memory grows with the trees and
  restore points: at an open, the meta stream and its decoded tables, the
  set of tree names, and two copies of the restore points (the newest
  checkpoint's lists and the next one's); at a checkpoint, a copy of the
  tree table, the set of root numbers, the restore point lists, the
  encoded stream, its decoding for the reader's checks and its pages. A
  tree's record takes 41 bytes and its name (at most 255), a restore
  point's 113 and its name (at most 64): at the limits, with the
  longest names, about 19 MiB of tree table and 11 MiB of restore points
  per list in a stream, somewhat more decoded. Estimated, not measured:
  an open then holds some 120 MiB at its peak and 80 MiB after, and a
  checkpoint some 250 MiB while it plans, beyond the map. With short
  names it is a few MiB: 65,536 trees named in 13 bytes opened in 23 MiB
  of process memory (measured).
- The page file holds no lock: `create` and `open` check that the caller
  holds the store folder's, and the caller keeps it while the page file
  is open.
- The superblock carries no store id, so a `pages` file from another
  store folder is not recognized as foreign.
- A device that damages a page after it is written is found only when
  the page is read; the scrubbing job of section 6.12 is not built.
- Whether a cluster's servers place pages alike does not matter and is
  not checked: maps are each server's own (section 7.5).

## 5. Entries and the state

What a log entry holds, where the state of server-storage.md section 6.2
lives in trees, and what applying an entry does, as `om_store::entry`
and `om_store::apply` implement them. `om_store::model` is the reference
model of server-storage.md section 12 (check 1): the same rules written a
second time over plain maps, sharing with `apply` only the decoding, the
hash and the error types.

### 5.1 An entry

The log (section 3.4) stores an entry's index, term, kind, file and
payload without interpreting them. Here they mean:

| Field | Meaning |
|---|---|
| index | its place in the log, counted from 1 |
| term | the leader's term; never below the previous entry's |
| kind | 1 change, 2 session, 3 file, 4 members, 5 mark, 6 empty, 7 group. Any other code is refused |
| file | the **id** of the file the entry belongs to, or 0 for none. A file's id is the index of the `file` entry that added it, so ids are never reused, and every server gives a file the same id |
| payload | 5.2 |
| hash | SHA-256 over the previous entry's hash and the entry's bytes before the hash, as section 3.4 writes them: index, term and file (8 bytes each), kind (2), two zero bytes, the payload's length (4), the payload. Before entry 1 the previous hash is 32 zero bytes (`om_store::entry::entry_hash`) |

The file field must fit the kind, or the entry is refused (5.6):

| Kind | File field |
|---|---|
| change | a file the state has; for a part of a group making a new file, that file |
| session, members, empty | 0 |
| group, discard | 0 |
| group, new file | the entry's own index |
| group, publish | the group's id: the file it made |
| file, added | the entry's own index |
| file, removed or renamed | a file the state has |
| mark | 0, or a file the state has |

The log's format has one 8-byte field for the file; nothing else about a
file is in the entry's header.

### 5.2 Payloads

Integers are little-endian. Byte 0 of every payload except an `empty`
entry's is the **payload format version**, 1; another is refused. A
length is 2 or 4 bytes before the bytes it counts (`len2`, `len4`), a
count is 4 bytes before the items it counts, and a session is 32 bytes:
the server's id (16, the random id of its `state` file, section 1), the
start count (8) and the connection number (8).

**change** (kind 1):

| Field | Bytes |
|---|---|
| version | 1 |
| group | 8: the id of the group the change is part of (server-storage.md 6.9), 0 for none. When it is not 0, a step (1): 1 **open**, then the paths the group declares, a count (4, 1 to 64) and for each a file's id (8) and a path (its number of segments (1), 0 to 64, then each segment `len2`); 2 **part**; 3 **close** |
| op | 1: 0 for none, 1 for an operation, then its session (32) and sequence number (8) |
| reply | `len4`, at most 65,535 bytes; empty when there is no op |
| notices | count, at most 65,536; each `len4`, at most 65,535 bytes |
| lock edits | count, at most 1,048,576; each a tag (1), a session (32), then: tag 1 **set**: key `len2` (at most 16,384), user `len2` (at most 1,024), value `len4` (at most 65,535); tag 2 **remove**: key, user; tag 3 **release the file's locks**: nothing more |
| tree edits | count, at most 1,048,576; each a tag (1), a path, then for tags 2 and 3 a value `len4`. Tags: 1 put a list, 2 put a value, 3 put both, 4 delete. A path is its number of segments (1, at most 64), then each segment `len2` |

A tree edit is held to the tree's bounds (2.1) as it is decoded: at most
64 segments, an encoded path of at most 65,535 bytes, a value of at most
65,535 bytes, and no put at the empty path.

A change in a group is held to its step as it is decoded: a part (an
open or a part) carries tree edits only, with no operation, reply,
notices or lock edits; a close carries no tree edits and no lock edits,
and may carry the operation it completes, with its reply and notices; an
open declares at least one path, each of at most 64 segments and an
encoded key of at most 65,535 bytes (the path with no segment declares
the whole file); and the id is never 0. Payload version 1 reserved the
group field, and builds before groups refused any group but 0 as
unsupported, so the version stays 1: such a build refuses a group's
entries rather than reading them otherwise.

**session** (kind 2): version, then a tag: 1 **opened** and a session; 2
**closed** and a session; 3 **started**, a server's id (16) and its start
count (8).

**file** (kind 3): version, then a tag: 1 **added**, a name (`len2`, 1 to
1,024 bytes), flags (4: bit 0 read-only; any other bit is refused) and
page 0 (`len2`, at most 4,096 bytes, the size of an `.fmp12` page); 2
**removed**; 3 **renamed** and a name. Tag 4, **cloned**, is reserved for
server-storage.md section 6.8 and refused as unsupported.

**members** (kind 4): version, then a tag: 1 **tree format version** and
the version (1). Tag 2, the cluster's members (section 7.6), is reserved
and refused as unsupported.

**mark** (kind 5): version, a purpose (1: 1 restore point, 2 release, 3
comparison) and a name (`len2`, 1 to 1,024 bytes).

**empty** (kind 6): no bytes.

**group** (kind 7): version, then a tag: 1 **discard** and the group's
id (8, not 0); 2 **new file**, nothing more (it opens a group that makes
a new file, server-storage.md 6.9, whose id, the file's and the group's,
is the entry's own index); 3 **publish**, the group's id (8, not 0), then
a name, flags and page 0 as in a `file` entry's *added*, but that a
publication's flags may also hold bit 1, **replaces**
(`entry::REPLACES`), which is never a file's: the file the name names is
removed in the same application, and the name given to the group's file
(5.6). A replacement is so one entry, whole or not at all wherever the
log's boundaries fall (3.8); an `.fmp12` imported in place of the store's
copy is published this way (server-storage.md 11, "The import"). The
payload version stays 1: a build before the bit refuses the entry, as of
flags it does not know, rather than reading it otherwise, so a store
whose log holds a replacement after the newest checkpoint does not open
in such a build (its replay is refused at that entry, and nothing is
changed); once a checkpoint covers the entry, such a build opens it, but
falls back to the older kept checkpoint only where none of the log after
it holds one. That is a build that reads `state`'s format version 5
(section 1); an earlier one refuses the folder at `state`, before any
entry. A `file` entry *removed* followed by a publication, as
earlier builds wrote a replacement, still applies as before.

Nothing may follow the last field. Decoding checks every length against
its bound and against the bytes left before it takes anything, never
reserves memory by a count, and does not recurse; malformed bytes are an
error, never a panic. Each item decoded takes at least one byte of the
payload, so the memory a payload decodes to is a fixed multiple of its
size: at most about 28 times for edits that delete the root, about 12
times for paths of empty segments, and close to the payload's size for
values. Encoding is held to the same bounds, and what decodes encodes to
the same bytes. `Payload::size` checks each part's bound and returns the
size the parts would take, which can be past the payload's bound;
`Payload::encode` refuses a payload past it before it allocates
anything.

### 5.3 The state's trees

The state is a set of trees, each a key tree of section 2, named as the
page file keeps them, outside any tree:

| Tree | Name | Holds |
|---|---|---|
| the store's own | `store` | 5.3's table below |
| a file's | `file:` and the id in decimal | exactly the file's key tree, nothing else |
| an open group's | `group:` and the group's id in decimal | a staged group's staging, the edits of its parts (below); or the file a new file group is making, its key tree as its parts left it |

A file a group is making has no tree of a file's name, no catalog row
(`[03, id]`) and no name until the group publishes it: its tree is the
group's, `group:<id>`, which no reader of files asks for, and its
publication renames it `file:<id>` in the unit that writes the catalog
rows.

No item of any tree holds a page number, so a root hash depends on
content alone: servers that place pages differently have the same root
hashes at the same entry (server-storage.md 6.4).

The store's own tree, by path. Segments are bytes; numbers in segments
are big-endian, so that rows sort by them, and numbers in values are
little-endian.

| Path | Node |
|---|---|
| `[01]` | value: the last entry applied, its index (8), term (8) and hash (32). Absent before entry 1 |
| `[02]` | value: the tree format version (1). Absent means 1 |
| `[03, id]` | list: a file's row; `id` is 8 bytes |
| `[03, id, 01]` | value: the file's name |
| `[03, id, 02]` | value: its flags (4) |
| `[03, id, 03]` | value: its page 0 |
| `[04, name]` | value: the id (8) of the file with that name. Names are unique |
| `[05, server]` | value: the server's highest start count (8) and the highest connection number opened in that start (8); `server` is its 16-byte id |
| `[06, server, start connection]` | list: an open session, there exactly while it is open. The last segment is the session's start count and connection number, 8 bytes each |
| `[06, server, start connection, 01]` | value: its last completed sequence number (8), 0 for none |
| `[06, server, start connection, 02]` | value: that operation's reply, empty for none |
| `[07, server, start connection, file, lock]` | value: a lock's value. `lock` is the key's length (2, big-endian), the key, then the user |
| `[0a, 01, id]` | list: an open group's row, there exactly while it is open; `id` is the group's id (8) |
| `[0a, 01, id, 01]` | value: the pages the group holds for its end (8, 4.8), the number of its parts (8), the bytes and the edits its parts staged (8 each, 0 for a new file) and its kind (1: 1 staged, 2 new file) |
| `[0a, 01, id, 02, file, n]` | value: the group's declared path number `n` (2) in file `file` (8), as a key (2.1) |
| `[0a, 02, file, id]` | value, empty: group `id` declared a path in file `file`; the index the checks of 5.6 read. A group making a new file declares the file's whole tree, the empty path |

A file's row is the list `[03, id]`, made by its first child, and so is a
session's. A session's sequence number and reply are leaves under its
list, not its value, so that a server's sessions are listed from their
lists without reading a reply (5.8). The lists above the rows (`[03]`,
`[06, server]`, `[07, server, session, file]` and the like) are made
when their first row is put and kept until the subtree above them is
deleted. So a session's lock list for a file stays,
empty, after its last lock there is removed, until the session closes or
the file is removed: at most one empty list per session and file it
locked in.

Locks are kept under their session first, so that closing a session is
the delete of two subtrees, its list `[06, server, session]` and its
locks `[07, server, session]`, and a server's start the delete of two,
`[06, server]` and `[07, server]`, whatever they hold. The layer above
judges conflicts by key; it builds its lookup by key from a walk of `[07]`
when it starts (`StoreTree::locks`) and keeps it current from the entries
it applies.

With the largest key and user, a lock's path is at most 34,911 bytes
encoded, within the 65,535 of 2.1.

A staged group's staging tree holds each part's tree edits as the change
carries them (5.2: their count, then each), cut into chunks of at most
16,344 bytes, what one overflow page holds, so that a chunk takes its
place in a leaf and one overflow page: the item `[file, part, chunk]`
holds chunk number `chunk` (4) of the part whose entry's index is `part`
(8), in file `file` (8). Read in key order, the chunks join into each
part's edits, a file's parts in the order of their entries. A part with
no edits writes no item, and the tree, made by the group's first part,
exists while the group is open. No other entry reads or writes it. Keys
sort by file first: a part for a file numbered below one the group
staged for already is inserted before the tree's end, not appended. Such
an insert costs a put in the middle of the tree, a path's pages and the
splits it makes, against the append path's last pages. A part with edits
writes one chunk for every 16,344 bytes of them, at least one; an empty
part writes none but counts toward the part bound. So the bounds of 5.6
keep the tree within 65,536 + 4,106 chunks: one a part for 65,536
one-edit parts, about 4,100 for parts that fill their chunks.

The list `[0a, 02, file]` stays, empty, after the last group with paths
in a file ends, and goes with the file: a removal deletes it, and so
does the end of a group that made a file, whose list holds no other.

### 5.4 Reserved

- In a `file` entry: tag 4, a clone. In a `members` entry: tag 2, the
  members.
- In the store's own tree: under a file's row, segments `04` (its
  container files, server-storage.md 8), `05` (its design history, 9),
  `06` (its kept original image, 6.10) and `07` (the file it was cloned
  from, 6.8); at the top, `08` (the members) and `09` (blob reference
  counts, 8).

A build that meets a reserved form in an entry refuses the entry (5.6).

### 5.5 Tree edits

A change carries a file's edits in order; each sees the tree the edits
before it left.

- **Put** a node at a path that is not empty: a **list** (no value), a
  **value**, or **both** (a list with a value). Whatever was at the path,
  and everything under it, is replaced by the node alone. Each missing
  ancestor is made as an empty list; an ancestor that holds a value
  becomes both, keeping its value, and one that holds an empty value
  becomes an empty list. A put of the node that is there
  already, with nothing under it, changes nothing.
- **Delete** the node at a path and everything under it, however large,
  as one edit. Its parent stays, an empty list if it was its last child.
  Nothing there changes nothing. The empty path deletes every node; the
  root stays, a list.

These are the rules of `om_hbam::OwnedNode`, the file engine's tree:
`put(path, node)` with a node without children, `remove(path)`, and
clearing the root's children; the test `edits_leave_what_owned_node_holds`
(`crates/om-store/tests/entries.rs`) checks them against it. An
`OwnedNode` maps to a node as its wire form writes it: one with `push`
set or with children is a list, both when it has a value; otherwise it is
a value. Every change the file engine makes to a tree today is carried
by these two edits:

| The file engine (`crates/om-server/src/store.rs`) | Edits |
|---|---|
| `put(path, leaf)`: a record's cell, a last record id, a serial's next value, a modification count | put a value |
| `put(path, subtree)`: a record, the record-id list `[T, 0d]`, a field catalog `[T, 03]`, an index `[T, 01, F, I]`, a container library, a catalog member op13 uploads | put the node, then each node under it in depth-first order (each put makes nothing the next one removes) |
| `remove(path)`: a record, an index, a library, the deferred field list, a catalog member | delete |
| `ensure(path)` alone | put a list at the path when it is missing or is a leaf with an empty value; put both, with its value, when it is a leaf with a value that is not empty; nothing when it is a list, which keeps its children and its value, empty or not |
| `ensure(path).set_child(leaf)`, `library::store` | put a value below the path (the put makes the ancestors) |
| changes in place through `at_mut`: `modcount::bump` and `library::adjust` set a leaf with `set_child`, and `adjust` removes a member it takes to zero | put a value; delete |
| children dropped in place (`children.retain`, `children = kept`: a record's cells, a table's global repetitions) | delete each one dropped |
| a node replaced in place (`*node = new`), or its children replaced (`entry.children = ...` for an index entry's record list) | delete what is gone and put what is new or changed, or put the node and everything under it |

The file engine refuses a put under a node that holds a value that is not
empty (`om_hbam::writer::holds_value`), but not under a leaf whose value
is empty: that leaf becomes an empty list, its empty value gone, since a
file holds a key as a value or a list and the file writer writes a
list's empty value as nothing (`OwnedNode::ensure`); the put rule above
makes the same (the `OwnedNode` test checks this case). A list that
already carries an empty value, both with an empty value, keeps it
([#754](https://github.com/OpenMaker-Dev/openmaker/issues/754)). A node that is both, whose value
changes while its children stay, takes a put of the node and a put of
each node under it; no path of the file engine found makes that change.

The lock table changes the same way. `LockTable::lock` and `upgrade` are
a **set** (a new lock, or its count or type changed in its value), with a
**remove** first when the lock's identity changes; `unlock` is a set of
the lower count or a remove; the release of a session's locks on one file
(op65, a logout) is a **release the file's locks**; a session's end is a
`session` entry that closes it.

### 5.6 Applying an entry

`om_store::apply::apply` takes the page store, which holds the state's
trees by name with their roots, and an entry, and returns the sessions
opened and closed and the payload (whose notices and reply, with the
operation's session and sequence number, the caller delivers when the
entry is published); the trees it changed are the store's to report
(5.7). What it costs is 5.8. It reads only the state and the entry:
no clock, no randomness, nothing of page numbers, caching or what else
is in memory. Every check below is made from reads of the state before
anything is written. The checks, in this order, the first that fails
being the one reported:

1. The entry is the next: its index is one more than the last applied
   entry's, its term is not below that entry's, and its hash is that
   entry's hash continued (5.1). Otherwise: *not next*, *term behind* or
   *chain*. A repeated, skipped or out-of-order entry is not next.
2. The state's tree format version is one this build knows (only 1; 0 is
   not a version). Otherwise: *unknown format version*.
3. The kind is known and the payload decodes (5.2). Otherwise: *payload*,
   which also covers what is reserved (5.4) and an edit beyond the
   bounds.
4. The file field fits the kind (5.1). Otherwise: *file field*, or *no
   such file* for a nonzero id the state does not have.
5. The kind's own checks, below.

Then, by kind:

- **change.** If it names an operation, its session must be open
  (*session not open*) and its sequence number one more than the
  session's last (*sequence*). Each lock edit, in order, must name an
  open session (*session not open*); a remove must find the lock held,
  counting this entry's earlier lock edits (*no such lock*). Then: the
  lock edits are made under the entry's file, the session's row records
  the sequence number and the reply, and the tree edits (5.5) are applied
  to the file's tree, unless the change is a group's part (below).
- **A part of a group making a new file.** When a change names a group
  and that group is open and making a new file, the change must be a
  part (*group kind*) for that file (*group file*); its edits are
  applied to the file's tree at once, as a change's are, and the group's
  row counts one more part. These checks come before the file field's:
  no other entry reaches the file, which is in no catalog (*no such
  file*).
- **A change and the open groups** (server-storage.md 6.9). Two paths
  *meet* when one is a prefix of the other, segment by segment: an edit at
  one changes the other or something above or below it. A path an edit
  changes is the one it puts or deletes; the ancestors a put makes, or
  changes to hold both, are not counted, since they change no item at or
  below a declared path. Checked after the lock edits, in this order:
  - an open's id must be its own index (*group id*), at most 256 groups
    may be open after it (*too many groups*), each path it declares must
    be in a file the state has (*no such file*), and none may meet a path
    an open group declared in that file (*group overlap*);
  - a part or a close must name an open group (*no such group*), and an
    open, a part or a close must be for a file its group declared a path
    in (*group file*);
  - each edit of an open or a part must be at or below a path its group
    declared in the entry's file (*outside group*, naming the edit);
  - no edit of any change may meet a path another open group declared in
    the entry's file (*in group*, naming the group and the edit);
  - an open or a part must not take its group past its bounds, checked in
    this order (*group too large*, naming the bound): 65,536 parts
    (`MAX_GROUP_PARTS`), 1,048,576 edits (`MAX_GROUP_EDITS`, the most one
    change carries), and 64 MiB of edits as they encode (5.2,
    `MAX_GROUP_STAGED`, the largest payload).

  An open writes the group's row, its declared paths and the index rows
  of its files (5.3), and makes the staging tree. An open or a part writes
  nothing to the file's tree: its edits are added to the staging tree,
  and the row counts one more part and the pages it holds (5.8). A close
  applies each file's staged edits, in the order of their parts, to the
  file's tree, deletes the group's rows and drops the staging tree, and
  records its operation, reply and notices as any change does.
- **session.** *Opened* is applied only when the server's row records
  the session's start count and the session's connection number is above
  the highest recorded; then the session's row is made with sequence
  number 0 and the connection number recorded. *Closed* is applied only
  when the session is open; it deletes the session's row and its locks.
  *Started* is applied when the server has no row, whatever the count,
  and otherwise only when the count is above the recorded one; it
  deletes every session and lock of the server, and records the count
  with connection number 0, which means none opened. So connection
  numbers start at 1 (an opening of connection 0 changes nothing), as
  sequence numbers do. An event that is not applied changes nothing
  besides the last entry applied, and is not an error: a delayed or
  repeated entry can never open a session again or close a newer
  start's sessions.
- **file.** *Added*: the name must be free (*name taken*); the row and
  the name are written and the file's tree made, empty, as of this
  entry. *Removed*: the row, the name and every session's locks on the
  file are deleted, and the file's tree is dropped. *Renamed*: the new
  name must be free (*name taken*, also when it is the file's own); the
  row's name and the name rows change. A file in which an open group
  declared a path is not removed (*file in group*); a removal deletes the
  file's list of the groups that had paths in it (5.3).
- **members.** The version must be one this build knows (*unknown format
  version*) and not below the state's (*format version lowered*, which
  cannot arise while 1 is the only version); it is recorded.
- **group.** *Discard*: the group must be open (*no such group*); its
  rows are deleted and its tree `group:<id>` dropped, a staged group's
  staging or the file a group was making, and nothing of it shows. *New
  file*: at most 256 groups may be open after it (*too many groups*);
  the file's tree is made empty, named `group:<id>`, and the group's row
  (of kind 2), its declared path (the whole file) and its index row are
  written. *Publish*: the group must be open (*no such group*) and making
  a new file (*group kind*), and the name free (*name taken*); the file's
  catalog rows are written as a `file` entry's *added* writes them, the
  group's rows deleted, and its tree, as its parts left it, renamed
  `file:<id>`: the work does not depend on the group's size. With the
  *replaces* flag, the name must name a file instead (*nothing to
  replace*), one in which no open group declared a path (*file in
  group*): that file is removed as a `file` entry's *removed* removes it,
  but for its name row, which the new file's takes, in the same unit;
  the catalog keeps the flags without the bit.
- **empty** discards every open group, as a discard each: a new leader's
  first entry, and a restart's (6.2). **mark** changes nothing else.

Last, every entry records itself as the last applied.

**Refusals.** An entry that fails any check cannot be right. It is
refused with nothing changed, and the caller stops the store: applying
never guesses and never skips part of an entry. Each check reads only
the state and the entry, so every server, given the same state, refuses
the same entry in the same way: an entry repeated, skipped or out of
order; a broken chain or a term that goes back; an unknown kind,
payload version or tag; a malformed payload or one beyond a bound; a
clone or a members list; a group's id that is not its open's index, or of
a group not open; a 257th open group; a declared path that meets an open
group's; a part or close for a file its group declared no path in; a
part's edit outside its group's paths; an edit that meets a path another
open group declared; the removal of a file an open group declared a path
in; an entry for the other kind of group; a staged group past 64 MiB; a
publication under a name taken, or one that replaces under a name no
file has; any other entry for a file a group is
making; a state or a `members` entry of a tree
format version this build does not know, or a lower version; a file
field that does not fit; a file that does not exist; a name taken; an
operation or a lock edit for a session that is not open; a sequence
number that is not the next; a remove of a lock not held. A failure that
is the server's own (a page it cannot read, a page store that fails, a
file's tree the store does not hold) is reported apart from these, and
leaves the store as it was too.

### 5.7 One unit of work

Everything an entry changes goes through the page store's one unit of
work for the entry (`EntryPages`), committed once, so an entry takes
effect whole or not at all, and a unit dropped at any point leaves
nothing. Each tree the entry changes applies its edits into the unit
and hands back its new root (`tree::apply`), which `apply` names in the
unit (`set_root`). A file's tree made is the empty tree written into the
unit (`tree::apply` from nothing) and named with `add_tree`; a file's
tree removed is named with `drop_tree`, and the page store releases the
root it holds for it. The store's own tree is made the same way by entry
1: before it the store holds no tree. A staged group's staging tree is
made by its open with `add_tree`, changed by each part with `set_root`,
and dropped by its close or discard with `drop_tree`. The tree of a file
a group is making is made by the group's open under the group's name,
changed by its parts like any file's, renamed by its publication with
`rename_tree`, and dropped by a discard. Each tree is changed
at most once per entry (a close, which carries no edits of its own,
changes each of its files' trees once, with all their staged edits), so
no tree reads a page of the unit before it is committed.
`apply` writes or releases no root on its own account, and the trees it
changed are read from the page store, which holds every tree's name and
root.

### 5.8 What one entry costs

What applying one entry reads and holds, at the bounds of 5.2. A listing
of rows takes them one at a time and holds one row at once per level of
listing, so the scratch space of looking through rows does not grow with
their number, and no listing reads a value it then deletes. What an
entry keeps beyond that, for the edits it makes and what it returns, is
stated for each case below. `Applied::listed` reports the rows the
listings visited and the most held at once.

- **Decoding** holds the payload's items: at most about 28 times the
  payload's size (5.2), and the payload is at most 64 MiB.
- **A change**'s checks read the session's sequence number, the list of
  each session its lock edits name (once per session), and the row of
  each lock it removes that the change itself did not set or release
  (one value of at most 64 KiB at a time). Its lock edits are kept by
  session while it is planned, so a release clears only its own
  session's earlier edits: the work is linear in the lock edits. It
  holds one store-tree edit per lock edit and two for the session's row.
  Its tree edits cost what format section 2 says for each; a delete of
  any size is one range.
- **A server's start** lists the server's open sessions from their lists,
  one at a time, with one seek per session and no value read. It keeps
  the list of the sessions it closes, 32 bytes each, which
  `Applied::closed` returns, and holds one listed row at once besides.
  It then deletes the server's sessions and locks with two edits,
  whatever their size. The number of sessions a server has open is
  bounded by the server's own connection limits, not here.
- **A file's removal** looks through the sessions that hold a lock list
  (for any file) one at a time, a server and then its sessions, holding
  two listed rows at once, and looks up each one's list for the file:
  one lookup per such session, reading lists only. It keeps one delete
  edit (under 100 bytes) for each session that has a list for the file
  and nothing for the others, and releases the file's tree with one
  release, whatever its size.
- **A session's close, an opening, a rename, a mark or a members
  entry** read and write a fixed number of rows.
- **A change while groups are open** reads the index of the groups with
  paths in its file and each one's paths there (at most 64 a group, 256
  groups), and compares each edit's path with them: the work is linear
  in edits times paths. A change in a file no group declared a path in
  reads one row.
- **A staged group's open or part** reads the group's row and paths in
  its file, and the height of the file's tree. It encodes its edits once,
  writes them into the staging tree at the end of its file's items, and
  the row. It holds `entry_bound(edits, height + 1)` pages of the file's
  tree for the close (4.8), recorded in the row; an open also holds the
  room for the group's end.
- **A new file's open** makes an empty tree and four rows and holds the
  room for its end; **a part** reads the group's row and is a change to
  the file's tree, at what any change costs, with no hold; **its
  publication** writes the catalog rows, deletes the group's and renames
  the tree: a fixed number of rows and one name, whatever the group's
  size.
- **A close** reads the whole staging tree and holds every staged edit,
  decoded, at once, with the bytes of the part it is decoding and the
  tree writer's working copy. The bounds of 5.6 (1,048,576 edits, 64 MiB
  encoded) bound the decoded edits by the largest change's; the whole
  close is measured, not bounded: for the worst shape found, a million
  puts at paths of 26 segments (66 MB encoded), the decoded edits
  peaked at 971 MiB and the apply at 1,086 MiB; for the 4 KiB puts of
  the measurements at the bound, 134 and 362 MiB
  (performance/store-groups.md). It applies each file's edits with one
  `tree::apply`, so it writes what one entry with all of them writes
  (2.7: each page once, in place of once a part), and drops the staging
  tree with one release.
- **A discard, and an `empty` entry with groups open,** list the open
  groups (at most 256) and their files, delete their rows and index rows
  (for a new file, its whole list), and drop each group's tree,
  `group:<id>`, with one release whatever its size: a staged group's
  staging, or the file a new file group was making, whose pages go back
  as any dropped tree's do. Neither reads the trees it drops. The pages
  each writes are the store tree's: the group's held end pays for them
  (4.8).

### 5.9 Limits

- Clones, the members list, blob reference counts, design history,
  container file lists and the kept original image are not built; their
  entries are refused (5.4).
- Groups are their entries and their effect on the state. Which
  operations use a group, the check of what a group read
  (server-storage.md 6.9), the protocol locks a group takes, a close's
  lock edits (refused in this build) and replication's handling are not
  built. No observation of FileMaker is behind a group's fields in 5.2,
  the rules of 5.6 for them or their bounds (64 paths, 256 open groups,
  64 MiB staged): they are OpenMaker's own design.
- A file's flags and page 0 are set when it is added; no entry changes
  them later.
- The bounds of 5.2 (names, replies, lock keys and users, counts) are
  OpenMaker's choices, not measured against what FileMaker clients send.
- An `OwnedNode` leaf without a value (`value: None`, as
  `OwnedNode::default` makes) is held as an empty value. Made an
  ancestor, it becomes a list without a value, here and in `OwnedNode`,
  as a leaf with an empty value does. The file engine makes leaves with a
  value.
- The decoder holds tree edits to the tree's bounds with the tree's own
  check (`tree::check_edits`), so the model, which shares the decoder,
  does not check those bounds a second time.

## 6. The store

How `om_store::store` joins `state` (section 1), the page file (section
4), the log (section 3) and applying entries (section 5) on one server:
the order of every write of its operations, and what a crash at each step
leaves. Its one file of its own is the incident journal (section 7). The
store is driven by its
caller: no thread, timer or background work, so every step below is a
call the simulated disk can stop.

### 6.1 Creating

0. the configuration is checked as an open checks it (6.2, step 0);
1. the store folder's lock is taken; a folder with `state` holds a store
   already, and is refused. A folder without `state` that holds the log's
   folder `log/` (which only an open makes, once `state` exists), or a
   `pages` without the creation's marker, holds a store whose `state` is
   gone: it is refused, and reported as `OpenError::NoState`, never
   created over;
2. the creation's marker, an empty file named `creating`, is made, and
   the store folder flushed, so that its name is durable before anything
   else is made (a creation begun again finds it there);
3. a `pages` left by a creation that did not reach `state` is removed,
   and the page file is created (4.6: checkpoint 1 at entry 0, written to
   `pages.new`, flushed, renamed, the folder flushed); then the incident
   journal, holding its base record (section 7.4: written to
   `incidents.new`, flushed, renamed, the folder flushed), so that a store
   whose journal is missing, or holds no record, lost it;
4. `state` is created (1.3: both copies in `state.new`, flushed, renamed,
   the folder flushed);
5. the marker is removed and the store folder flushed;
6. the store is opened (6.2), which writes the first start's entry.

| A crash | leaves |
|---|---|
| before step 2 is done | at most an empty `creating` and no other file: no store |
| after step 2, before step 4 is done | no `state`, and the marker: what a creation cut short left. An open reports no store (`OpenError::Missing`); a creation begun again removes the `pages` it finds |
| after step 4 | a store, opened as any (6.2); the log is empty. An open removes a marker step 5 did not |

A folder without `state` is so told apart: the marker means a creation
cut short, created over; `log/`, or a `pages` without the marker, means a
store whose `state` is gone, reported for a restore (server-storage.md
6.12, "`state` has no valid copy"); nothing at all means no store.

### 6.2 Opening

0. the configuration checked against what the store must write (the
   log's and the page file's bounds, and this start's entry within the
   largest payload): one that cannot hold it is refused
   (`OpenError::Config`) before anything is opened, so no start is
   counted;
1. the lock, and `state` opened (1.3), which raises the start count in
   both slots; a creation's marker left by step 5 of 6.1 is removed. A
   lock another process holds refuses the open (`OpenError::Locked`)
   before anything is read. A
   folder without `state` is looked at under the lock taken again: when
   `state` has appeared (another process created the store meanwhile), it
   is opened; otherwise the folder is told apart as 6.1 says. When `state`
   passed over a copy, the mark is durable in both slots before anything
   else is written (1.3). The incident journal is read (section 7); a
   lost one (missing, or holding no record) is recorded as such
   (`JournalLost`: in a journal made again when the file is missing,
   after what the file holds otherwise; 7.4);
2. the page file opened (4.6) on its newest checkpoint; its entry is the
   **start**. When the page file answers that the checkpoint does not
   check (`Damaged`) with an approval, the store records the approval
   (with the restore points that go with it) in the journal, flushed, and
   then calls `PageFile::open_giving_up` with it; when that call answers
   damage again (the damage changed meanwhile), that approval is recorded
   and given in turn, at most eight times; when it is refused because
   nothing stops the open any more, the page file is opened plainly.
   When the device fails a read the page file needs (`Unreadable`), the
   open fails (`OpenError::Pages`, with the approval and its remedy):
   only the administrator's call `Store::give_up_pages`, given that
   approval, records it and gives it up, as above. The page file keeps
   the restore points of the checkpoint it opens; the store keeps none of
   its own, so those given up are gone from it with the checkpoint, and
   named by the incident;
3. the log opened from the start (3.6), checked against the marker. When
   `state` carries a mark, the log's open first walks the log writing
   nothing; that walk only decides whether the open may go on. When it
   finds no whole batch after `N`, the later of the marker and the
   start, it says so (`LogError::LossNotRecorded`, with `N`), having
   written nothing: the store records that whatever this server confirmed
   after `N` may be lost (`LastBatch`), once, and opens the log again
   (`Log::open_settling`), which walks it as any open does, goes on
   whatever it finds after `N`, and settles the mark in its update. When
   the first walk found a whole batch after `N`, the open's own walk runs
   as any open's does, and everything the open writes and publishes (the
   marker, where the next append goes, the cut, the run) comes from that
   walk alone. If that walk finds no whole batch after `N` after all, the
   open fails before `state` is written (`LossNotRecorded` again, which
   the store records), having written again only bytes it had just read
   and checked. An open of a `state` without a mark walks once and writes
   again what it keeps as it goes; like any open (3.6), it can write again
   a checked prefix of a batch it then cuts;
4. the entries after the start applied again, each once, in order,
   through the durable entry: each is reserved with the reserve allowed
   (`Purpose::Recovery`), applied in its one unit of work, and the
   reservation extended while the entry runs short. The log is not
   retired meanwhile, and the store asks the page file for no reclaim and
   no checkpoint but in one case: a reservation refused because the pages
   waiting for a checkpoint are past their budget (4.8) has the last
   entry applied, which is durable, checkpointed, and the entry reserved
   again. The page file itself frees during the replay what normal
   running frees (4.8), as its reservations do. Before the first entry,
   the pages the checkpoint's open groups hold, which the checkpoint's
   state records, are held again (4.8); their total is added with a
   check, and rows whose total passes a 64-bit count fail the open as a
   malformed state (`OpenError::Replay`), never an overflow;
5. the version the last entry made (or the checkpoint's, with none) is
   pinned and is the published one. When its state has groups open, an
   `empty` entry is appended, which discards them all (5.6,
   server-storage.md 6.9), before this start's entry and flushed with
   it. Its reservation is what the groups hold (4.8). Refused
   for the budget of pages waiting for a checkpoint or for room, it is
   treated as this start's entry is (step 6): the recovered version is
   checkpointed and the entry appended again, once. A failure fails the
   open with `OpenError::Start`, which says whether the log took the
   `empty` entry (`StartFailed::discarded`). The `empty` entry and this
   start's entry may take the room the log kept for them (6.3), so on a
   disk that cannot give the log a segment they still fit. Each
   start begins a new term, one above every term `state` and the log
   recorded, and writes its entries in it: the `empty` entry and this
   start's entry make it durable when they are. `state`'s own term, for
   replication's votes (server-storage.md 7.1), is not raised;
6. this start's own entry is appended and flushed (6.3): a `session`
   entry that records the start count (server-storage.md 7.3), the first
   write of every start. It is part of the recovery for space: it is
   reserved with the reserve allowed, and when it is refused because the
   pages waiting for a checkpoint are past their budget, or because the
   disk has no room for it (pages past the reserve, or the log's next
   segment), the `empty` entry of step 5, if any, is flushed, the
   version then published, which is durable, is checkpointed first (6.6:
   the log retired and dying pages freed as far as the checkpoints and
   restore points on disk allow), and the entry is appended again, once.
   When the newest checkpoint on disk is of that version already (an open
   that replayed nothing, with no `empty` entry), none is taken (6.6) and
   the open fails at once for the room it lacked. A disk that still has no room fails the open
   with `OpenError::Start`, whose remedy is to free space; so does a write
   of the entry, or of the marker, that the disk refuses for room, the
   cause kept through the error.

Steps 1 to 3 write what their own opens write, and the journal's records
before what they name. Step 4 writes nothing to
disk but what a forced checkpoint writes. A crash at any step leaves what
the piece's own table says, and the next open does the same work again:
the entries step 4 applied are in memory only until a checkpoint, and are
applied again. A crash in step 6 after the log took the start's entry
can leave that entry durable; the failed open reports it
(`OpenError::Start`), and the next open applies it as any entry.

What the open cannot do is reported, typed, with what the administrator
can do (`OpenError::remedy`): no store; a store whose `state` is gone
(6.1); no valid copy of `state`; no checkpoint that reads back; a log
that does not hold, whole, every entry through its marker; a log that
ends at a place it cannot read; a place at or before the marker it cannot
read; an entry the log holds that cannot be applied (a page that does not
check); no space to apply the log's entries, or for this start's own
entry. Two calls go past two of them, and nothing else does:

- Accepting the loss is two calls. `Store::plan_damage`
  (`Log::plan_damage`, server-storage.md 6.12) shows what would be kept and
  given up, and writes nothing to the log (the store's open steps 0 to 2
  run as in any open): the entry kept, the run listed before and after,
  where the open after the acceptance will end the log, and each segment
  file's fate (kept, lengthened, set aside and why, missing) with the
  entries it held as far as the headers say. `Store::accept_damage` takes
  that plan and does exactly that, or refuses with nothing changed when a
  fresh plan differs (`LogError::PlanChanged`); an administrator who would
  rather keep what a plan gives up restores, or repairs by hand. Before it
  changes anything it records the plan in the incident journal (section
  7: `LogDamage`, with where each file goes and the entries it holds),
  flushed; when `state` carries a mark the plan does not make up for (no
  whole batch kept after the later of the marker and the start), the same
  record says that whatever was confirmed after that entry may be lost
  too. A plan made after an acceptance
  that failed or was cut short before its `state` update names each
  listed segment that acceptance renamed, from its record, with where it
  went and its entries (`Fate::MovedEarlier`), while the record is not
  acknowledged and only while `state` still holds the run, the marker and
  the cut count that acceptance's plan was made against: once `state`
  changed, the number may have been listed again for another segment, and
  a listed segment not there is `Missing` (this holds for one generation
  of a store: 7.7). The plan
  is made from the start, the checkpoint the store opens on. Every listed
  segment the folder holds is opened, and a file shorter than its header
  says is read as it will read once lengthened: its bytes, then zeros to
  its header's size. The rule:
  - **kept**: in the listed segment that holds the entry after the start,
    the start reached by framing alone (3.5, "Anchored walks": a whole
    batch before the start's is crossed by its header; what does not frame
    or check before the start, or a read the device fails of an entry's
    payload or hash there, is reported in the plan and does not count), then the
    chain checked forward from the start's hash through the listed
    segments that follow without a gap, no further than the later of the
    marker and the start; the last entry so reached is `kept`. With it, the
    listed segments before that segment that follow one another without a
    gap. The run is then walked as the open after the acceptance will walk
    it (the open's own walk, writing nothing), and listed only as far as
    that walk goes, so that the open keeps exactly the plan. A kept file
    that is short is lengthened to its header's size with zeros, flushed,
    before `state` changes. Those zeros are bytes like any: where they
    complete a batch whose hashes all check (a file short only by trailing
    zero bytes), the batch is whole, as it was written, and the plan, which
    read the file so, says the open keeps it;
  - **given up**: every other listed segment (one whose own header does
    not check is not looked into), every segment file the run does not
    list, and whatever follows `kept`. Nothing is destroyed: every file
    given up is renamed, in `log/`, to `given-up-<k>.<number>` (`k` the
    next number no name uses, one per acceptance; refused when none is
    left, and never over a file of that name), a name no open removes,
    since an open removes only files named as segments; the kept segment
    whose bytes after `kept` are given up stays in use, and is copied to
    `given-up-<k>.<number>.tail`, a block the device cannot read written as
    zeros and said so. The folder and the copy are flushed before `state`
    changes. A rename is used, not a copy into a folder of its own beside
    `log/`: the file system renames within one folder only, and a file
    given up is often one the device cannot read, which a rename keeps
    whole without reading it. The plan says why of each file: it holds only
    entries up to the start's (only an older checkpoint needs them);
    nothing after the start could be kept, and why (the segment that would
    hold the start's successor is missing, or does not continue from the
    start's entry, or the walk ended cleanly before the start and the
    segment after is missing); it follows a segment that is missing or
    whose header does not check; it holds entries after `kept`; its own
    header does not check; the run does not list it;
  - **refused**, with nothing in the log changed: when the walk cannot say
    where the entry after the start begins (`LogError::FramingBroken`): it
    stops before any entry after the start, at a batch's mark or header,
    at bytes that do not frame in the start's own batch, or past a start
    whose own end its hash does not place (a damaged length would place
    its successor wrong), unless it reached the clean end of its last
    segment, every byte after that in the segment, to its header's size, is
    zero, and the listed segment after it is missing. A segment is made of
    zeros (3.2), so a byte that is not zero there is something written (a
    batch whose mark was damaged still has its header's rest and its
    entries): this refuses too a segment that holds bytes after its end
    from before an earlier cut, when the segment after it is missing. Also
    refused when a listed segment whose header does not check could hold
    that entry; when nothing would change; on a segment of a newer format;
    on a read the device fails of anything the decision depends on (an
    error that is not the device's, such as a stopped process, is the
    call's error, never a report).

  Then one `state` update, written to both slots, lists the kept segments,
  lowers the marker to `kept`, and raises the cut count when anything after
  `kept` is given up; the log is opened as any open opens it, except that
  it writes `state` and removes files only when its walk ends the log where
  the plan says, with the run it says, and no segment file would be
  removed: otherwise it fails having done none of that
  (`LogError::NotAsPlanned`, naming what it would have removed; the
  decision stands, and a new plan that still finds a loss sets those files
  aside, while one that finds none refuses and the next ordinary open
  removes them, as any open removes segment files the run does not list).
  The report
  (`DamageAccepted`) carries the plan and says it all: `kept`, the marker
  before, the cut count, the run before and after, every segment file
  given up with the entries it held as far as the headers say (its first
  from its own header, its last from the next one's; unknown where a
  header is missing or not valid, and for a file the run did not list)
  and where it went, the kept segment whose tail is given up (and the
  places of it that could not be read), the segments lengthened, and the
  names given.

  | A crash | leaves |
  |---|---|
  | before the record is flushed | nothing changed; the record may be there or not, cut short (section 7) |
  | after some renames, before `state`'s update | `state` listing segments whose files were renamed: the open reports them missing; a new plan names each with where it went and its entries, from the record, and gives it up |
  | while copying the tail, before `state`'s update | a partial copy under its new name, the log otherwise as the renames left it |
  | after lengthening a kept file, before `state`'s update | that file at its header's size; nothing else changed |
  | after `state`'s first slot is flushed | the decision, which stands |
- `Store::give_up_unreadable_end` (`Log::give_up_unreadable_end`, 3.9),
  after it has recorded what it gives up (`UnreadableEnd`: the last entry
  kept and the place), flushed.

Each is done from the moment its `state` update's first slot is flushed,
whether or not the open goes on to succeed. An open that fails after the
decision, an unreadable end the log's open then meets included, says what
was given up (`OpenError::AfterGivingUp`): with
`Recorded::Done` it stands, and the next open starts from it without
reporting it again; with `Recorded::Unknown` the `state` update failed
part way, and the next open shows which (it ends the log where the
decision does, or reports the damage again). Either way the decision's
record is in the journal, and an open that failed after recording says
so (`OpenError::AfterIncidents`). When `state` carries a mark and the log
kept no whole batch after the later of the marker and the start, the open
records that the last batch confirmed may be lost before it settles the
mark, and says so (`Opened::last_batch_may_be_lost`). Every open that
succeeds reports every incident no administrator has acknowledged
(`Opened::incidents`), and what the read of the journal found
(`Opened::journal`); `Store::incidents` reads the journal again, and
`Store::acknowledge` acknowledges everything that read showed (with the
store closed, `Store::read_incidents` and `Store::acknowledge_incidents`;
7.5). When the
chain of entries before the
checkpoint's entry, in the segment that holds the one after it, stops
checking (3.6, step 3), the open succeeds and says where
(`Opened::before_start`), and whether the checkpoint on disk before the
newest, once the open is done (it may have taken checkpoints of its own),
comes before that place, so that an open falling back to it could not
replay past it (`Opened::fallback_cannot_replay`).

### 6.3 Writing one entry

`Store::append(file, payload)` gives the entry the next index and the
store's term. What a payload says of this server's own starts is the
store's too: a `session` entry that says this server started (the store
writes one at each open, 6.2), or that opens a session of this server in
another start than the current one, is refused from the caller with
nothing changed. Then it:

1. asks the log whether it would take an entry of that size and term
   (`Log::ready_for`, every refusal of an append, the next segment made
   when it would need one): a refusal changes nothing. While groups are
   open, the log keeps room at its segment's end (3.7) for a discard of
   each group open after this entry, each in a batch of its own, and for
   the next start's `empty` entry and its own entry in one batch:
   `136 + 2 × 64 + 26` bytes and `136 + 64 + 10` more a group, so 500
   bytes for one group and 54,050 for 256. A discard and an `empty`
   entry may take that room (`Log::append_kept`), and so may the entries
   the store's own open appends (6.2), told apart by how they are
   appended and not by their kind: a caller's `session` entry of another
   server's start is an ordinary entry. Every other entry, a close and a
   publication included, leaves the room, and
   on a full disk is refused as an entry that needs a segment the disk
   cannot give (`WriteError::Log` with `LogError::NoSpace`), with nothing
   changed. So an entry that only gives back never needs a new segment;
2. reserves pages for the entry (`Purpose::Entry`, never the reserve)
   and applies it (`apply::apply`) in its one unit of work, which commits
   at its end; a unit that runs short sets more pages aside for the entry
   as it goes (`Reservation::grow_in_place`, doubling each time), so the
   entry is applied once; only when the page file refuses those pages is
   the unit dropped, and the entry refused for space as below
   ([#1614](https://github.com/OpenMaker-Dev/openmaker/issues/1614)). A group's part
   first holds its pages for the close, a close's reservation is what its
   group holds, and a close or a discard may take the reserve (4.8,
   `apply::group_space`). A full disk, a
   reservation refused for a checkpoint, a refused entry or a page that
   cannot be read refuses the entry with nothing changed;
3. pins the newest version (`PageFile::pin_newest`), which is the one
   the unit made: every entry commits a unit, since its unit records it
   as the store tree's last applied entry, and the store checks that the
   pin is of that entry;
4. appends the entry to the log's open batch, in memory, and checks that
   the log hashed it as it was applied.

Steps 1 and 2 write nothing to disk but what a reservation's growth of
the page file writes (4.8, the file's own rules). From step 3 on, a
failure stops the store: the unit's changes are in memory and cannot be
taken back, so every later call is refused, and the store is opened
again.

### 6.4 A flush

`Store::flush` writes the log's open batch and advances the marker (3.8),
with the flush's last entry as the committed position (on one server
every durable entry is committed), then **publishes** every entry the
batch held, in order: the last one's pin becomes the published version,
and each entry's notices and reply are handed back. All of the batch is
published, or none. A failure of the write or of the marker stops the
store.

| A crash | leaves |
|---|---|
| before the batch's write | the entries in memory only: lost, never answered |
| after the write, before the marker | the batch whole after the marker or torn; the next open keeps it whole (3.6) and applies it, or cuts it. Never answered |
| after the marker's flush | the entries durable, answered or not: the next open applies them |

### 6.5 Views

A view is the published entry and its pin, which holds the version's
roots and keeps its pages from reuse while the view lives; views share
the pin of the version they are of. A view holds the page file, not the
store: it lives across later writes, checkpoints, and the store itself.
After the store is opened again, a view taken before is kept only by the
checkpoints on disk (pins are in memory): once later checkpoints retire
those, its pages can be reused, and a read of one fails its hash check
instead of returning another page. A view of a restore point pins the
point's version from its meta stream; one whose meta stream the device
fails to read, or that does not check, is answered as such
(`WriteError::Unreadable`, with the page file's reason), and the store
goes on. A view, and the store, hand out nothing of the page file, the
log or `state`: no read of the working state and no write that would
pass the store's rules (a checkpoint of an entry not yet published, say).

### 6.6 A checkpoint

`Store::checkpoint(keep_as)` is refused while entries are applied past
the published one (flush first): a checkpoint is of the published entry
only. On a single server it is refused too, with nothing written, when
the newest checkpoint on disk is of that entry already (review of #1872,
round 5, finding 2): it would replace the older kept checkpoint, the one
an open falls back to when the newest's meta stream or a tree's root page
does not check (4.7), with a second copy of the newest, so that both
name the same pages; and what it frees, the log after the older one and
the pages only it reaches, is what that fallback needs. A restore point
is so kept, and a dropped one let go, by a checkpoint of a later entry.
The rule is in `Store::checkpoint_as`, which every checkpoint of a
single server passes after its open: the store folder's compaction and
its import's own, the recovery checkpoint before the open's own entries
(6.2), and any other caller of `Store::checkpoint`. A replay's
checkpoint during an open (4.8) is of the last entry replayed, past the
one the open started from: none can be of the newest kept one's entry.
A member of a cluster may take two at one entry, as it does to retire
its log while idle; the page file itself takes either. Then:

1. the page file's checkpoint of that entry (4.6), kept as a restore
   point when named;
2. the log retired up to the entry after the oldest checkpoint or
   restore point a superblock on disk names (3.10), never past it. A
   restore point dropped since counts until no superblock on disk lists
   it: an open that falls back to the older checkpoint lists it again;
3. a reclaim of dying pages, bounded.

A crash leaves what 4.6 and 3.10 say; the next open starts from the
newest checkpoint on disk, and the log still holds every entry after the
oldest. A failed write stops the store.

When a reservation is refused because the pages waiting for a checkpoint
are past their budget, the caller flushes, checkpoints, and appends
again: a checkpoint cannot be taken while an entry is applied and not
published.

### 6.7 A draft

A draft (`om_store::draft::Draft`) is a working copy of one file's tree,
made from a view (`Draft::of`, or over any page store and root,
`Draft::over`): what an operation reads while it runs, and from which
the entry that stores it is computed (server-storage.md 6.5). It
changes nothing the store holds.

- **Its pages.** The draft's tree is built by `tree::apply` itself, the
  function an entry is applied with, so what the draft reads is what an
  entry with the same edits makes. Its own pages live in memory, keyed by
  number and hash and numbered down from the top of the range of page
  numbers. Its reads look there first, by number and hash, and then in the
  page store beneath (the view's). A draft never opens a unit of work of
  the store beneath, never writes, releases or names a page there, and
  holds the view, whose pin keeps the version's pages from reuse while
  the draft lives. Dropped, refused, failed or left by a panic, it has
  changed nothing of the store.
- **Applying.** `Draft::apply(edits)` applies one batch, in order, in one
  `tree::apply` into a unit of the draft's own, stamped with a draft index
  above the tree's last entry and one higher for each batch. When it
  succeeds the draft's root is the new version's. When it fails (an edit
  past the tree's bounds, a page beneath that does not read or check, a
  tree that would grow too tall) the draft is as it was before the call,
  and nothing of the batch is applied. A batch's stamps appear only in the
  draft's pages: no entry carries them.
- **Reading.** `Draft::tree` is a `Tree` of the draft's version, with
  every read a tree offers (a node, a range, a walk, children,
  `changed_since` against the view's entry). Every page is checked by its
  parent's hash, as any. A read that reaches a page beneath that does not
  read or check fails with that page's fault; the draft's own pages, in
  memory, cannot fail. A lookup then gives nothing. A range, a walk or a
  listing gives its items as it reads them, as a tree's cursor does, so
  one that fails has given the items before the fault, in order, then the
  error, then nothing more: a caller that needs the whole of a read or
  none of it collects the items and drops them on an error. A failed read
  changes nothing, so the draft stays usable: a later read gives the
  draft's tree or fails, never anything else.
- **Marks.** `Draft::mark` returns a mark: a handle that keeps the
  draft's version as it is now, readable and restorable for as long as
  the handle lives. `Draft::restore` makes the draft that version again,
  exactly, from any of its marks still held, any number of times and in
  any order. A savepoint is a mark held until the work it guards ends,
  then dropped (kept) or restored (taken back); nested savepoints are
  nested marks. A mark costs no page of its own: what it keeps is the
  pages its version reaches, which the draft's version shares with it
  until later batches replace them. Dropping it releases those no other
  live version reaches (below).
- **Frozen.** `Draft::frozen` returns an owned, read-only handle of the
  draft's version as it is now: a loan to a reader that holds it past the
  draft's borrow (`'static`), on any thread. Later batches write new pages
  and leave the handle's version as it was. It keeps its version's pages
  as a mark does, also after the draft is dropped, and releases them when
  it is dropped.
- **Releasing pages.** A draft page is held for as long as a live version
  reaches it: the draft's present version, a mark or a frozen handle still
  alive. Each draft page counts the live versions and draft pages that
  refer to it. A batch counts the references of the pages it wrote, then
  moves the present version to its root. A page whose count falls to zero
  is released, and so is each draft page it referred to whose count then
  falls to zero. So the pages a draft holds are exactly those its present
  version, its marks and its frozen handles reach, whatever the batches,
  marks and restores before: a page a batch replaced goes at once unless
  a mark or frozen handle reaches it, and goes when the last of those is
  dropped. The pages of the view beneath are the view's and are never
  counted.
- **The net edits.** `Draft::edits(bounds)` returns the edits of the one
  entry that makes the view's version into the draft's: the operation's
  net change, not the sequence of its batches. They are a function of the
  two versions alone, so two drafts that end equal give the same edits
  whatever their batches were. Writing V for the view's version and D
  for the draft's, a node is one path with its kind and value, and a node
  differs when it is absent from one version, or present in both with
  another kind or value. In key order (depth first, a node before what is
  under it):
  - a **delete** of each node of V that D lacks, whose parent D has and
    that is under no node the edits put again (below): the top of each
    subtree that went, one edit for the whole subtree;
  - a **put** of each node of D that differs from V's, with its kind and
    value. When V's node had children, the put removes them, so every
    node of D under it is **put again** after it, in key order, whether it
    differs or not.
  No other edit. Applied in this order, each edit finds what it needs:
  a delete finds its parent; a put's parent is there, as D has it,
  because it is in both versions alike or was put by an edit before it,
  so no put makes or changes an ancestor; no put falls under a path
  deleted by the same entry, since D has nothing under a deleted node.
  The order therefore needs none of the rules a put applies to the
  ancestors it makes (5.5), and `tree::apply` applies it to V and makes D
  node for node. A node that changed from a list to a value is one put,
  which takes its children with it. A key a page holds that does not
  decode to a path fails the walk as a malformed page: no edit can name
  the empty path by accident.
- **What the walk reads.** Every page a draft writes carries a stamp
  above the view's entry; every page of D with a stamp at or below it is
  a page of V, reached unchanged. So the walk first descends the pages of
  D the draft wrote, and notes each child it reaches whose stamp is the
  view's (by number and hash): a subtree V and D share. It then reads the
  leaves of each version outside the shared subtrees, in key order, and
  merges their items by the rule above, comparing two items of the same
  key where their pages hold them and reading a node whole only where the
  bytes differ or spill (a path is decoded only for an edit). An item of a
  shared subtree is in both versions, alike, and can be no edit: a node
  that differs, or that one version lacks, is in a leaf the draft wrote or
  in one of V's that D no longer reaches. It holds what it reads to a
  read's rules and fails as malformed where the pages disagree (2.6,
  "What a write sees"). Where the rule puts a node again, the walk reads the
  whole of that node's subtree in D, shared pages included, as the rule
  needs it; whether V's node had children it asks of V by one seek. The
  walk reads the pages the draft wrote, the pages of V they replaced, and
  the leaves of both, so its cost is what the operation changed (each
  changed leaf, its items compared, and the index pages above it), not
  the file, with no bound of its own and nothing kept between batches. A
  delete of a large subtree reads the leaves of V it removes. `Net::walked`
  counts the items it compared.
- **Bounds** (`draft::Bounds`). One entry holds at most `MAX_EDITS` edits
  and a payload of at most the log's largest (`log::Config::max_payload`,
  16 MiB by default, `MAX_PAYLOAD` at most), of which a change of edits
  alone takes 26 bytes and each edit `entry::edit_size` (its tag and
  path, and for a put that is not a list, its value). What else the entry
  will carry (an operation's id, reply, notices, lock edits: section 5.2)
  is the caller's to know and to take off the bound
  (`Bounds::leaving(bytes)`); on one server the store engine's entries
  carry tree edits alone. `edits(bounds)` refuses past either as its walk
  passes them, typed (`TooLarge`: the edits or bytes found so far and the
  bound), and past a number of pages to reserve when one is given (the
  pages `pagefile::entry_bound` counts for the edits at the tree's height).
  What a caller knows before the work: each node the operation will put
  that V lacks, or holds with another kind or value, is one edit, of
  `edit_size` bytes at least, so a caller that knows how many nodes it
  will give a new value (op73: a cell at least in each record it
  recomputes) asks `Bounds::check` of that lower bound and can be refused
  before it begins. Paths that go give no such bound: a node deleted with
  everything under it is one edit, however much it held. A change of no
  edits is a payload too (26 bytes), which `edits(bounds)` checks before
  anything else, so that what else the entry carries cannot pass the
  bound behind an empty change. The bound on pages is no bound of the
  store's own, which admits an entry past its budget of pages waiting for
  a checkpoint; it is the caller's to set.
- **Memory.** The pages its live versions reach (above): the page paths
  its batches changed, about three to five pages a changed leaf at a
  height of three, and the pages of every leaf rewritten for a batch that
  rewrites a range. `Draft::pages` counts them. Each batch hashes the
  pages it writes, as an entry does: a batch of one edit writes and hashes
  one page path.

### 6.8 Installing a state

A cluster member that copies its leader's state (server-storage.md 7.5,
"State, as built") writes the copy, then installs it (`Store::install`).
Its one new byte format is the install record of `state` (1.2).

**The copy.** Each page the member receives travels as its region (2.2).
The member rebuilds the page:
- bytes 0 to 16: the checksum, then the page number the member took for
  it;
- the region, as received;
- the pointer array: the member's own numbers for the pages the region
  refers to, in the order of its references;
- zeros to the end.

It computes the hash and the checksum (2.5) and checks the page as a read
would, with the read's own checks of what its parent says of it (2.7: a
child's level and stamp, no empty leaf below a root, an overflow page's
length and stamp against its owner's). It writes the page at its number, which is a free page of its page
file held for the copy (4.5); no flush comes yet. Nothing on disk names
such a page: a crash leaves it free in every map, and the copy starts
over.

**The table's digest.** The offer carries a digest of the state's table
(server-storage.md 7.5, "The walk"): SHA-256 over the bytes
`om-store table` and a zero byte, the entry's index and term (8 bytes
each, little-endian) and hash (32 bytes), the tree format version (1
byte), the number of trees (4 bytes, little-endian), and for each row in
order its name's length (4 bytes, little-endian), its name and its root's
hash (32 bytes). The member computes it over the rows it took as soon as
it holds every row, and drops the copy when it is not the offer's.

**Before step 0**, the complete copy's staged state is read: the table
of trees the copy took gives each tree's root, a page the copy wrote or
one the member kept, and its pages are read from memory or the file,
never through the cache (nothing names the copy's pages yet). The
install is refused, with nothing written, the copy dropped and the
member as it was, when:
- the member has committed past the state's entry: the committed
  position its marker records (1.2, 3.8) lies past it. Such a member
  reaches that state by its own log. Installed, it would keep its log
  (step 5), and every open after it would replay the committed entries
  past the state from the install's checkpoint, the older one retired,
  with no room set aside for them (the fourth review by experiment of
  #1896, finding 1). The core never asks for it, and the rest of the
  order assumes it: the core takes an offer only past its member's
  published entry (server-storage.md 7.5, "State, as built"), and a
  member publishes through its committed position in the step that
  records it (a publish that cannot apply an entry stops the member, and
  an open replays through that position or fails), so when the core
  installs, the committed position is at most the published entry,
  before the state's. The open after an install then replays nothing
  past the installed entry: step 5 raises the committed position to it
  when the log is kept, and sets it there when the log is discarded;
- the store tree's own last entry applied (`[01]`, 5.3: index, term and
  hash) is not the entry the offer named, or the state, past entry 0, has
  no store tree;
- the table does not name exactly the trees the store tree accounts for
  (5.3): `store`, `file:<id>` for each file row `[03, id]`, and
  `group:<id>` for each open group's row `[0a, 01, id]`. The listing
  stops one tree past the table's count;
- the open groups' rows (`[0a, 01, id, 01]`) do not read, or the pages
  they hold pass a 64-bit count added up, or more than a page file can
  have (2^50 - 1 pages, its size in bytes a 64-bit count): a count the
  state gives is not room the member has, and the room's projection
  below would size a meta stream for a file of that many pages;
- the page file's install would refuse it (`Copy::check`, the checks of
  steps 1 and 2 that need nothing written): a page the copy took and did
  not write, the table out of order or with a root neither the copy's nor
  the member's own unchanged, a release of a page the newest version does
  not hold once. That is the store's own defect, and stops the store;
- the log is to be discarded (step 5) and cannot be: the state's entry is
  the log's largest index (2^54 - 1, 3.4), after which no segment can
  begin, or the segment numbers are spent (`Log::discardable`), or the
  disk has no room for the next segment, which is made here (3.7,
  `Log::prepare`: its file allocated and flushed, and the log's folder);
  a file made and not allocated stays empty, and the log takes it the
  next time it makes a segment;
- the page file cannot set aside what those groups hold past what the
  member's own open groups hold now, after the copy's pages set aside and
  not taken are given back, and keep free besides what the installed
  state and the open after it need (`PageFile::hold_install`): the
  install's checkpoint's meta stream for the new table, and the floor an
  open computes from the new table, two such streams (4.8), each counted
  at its largest, as the floor counts one, for the file as it is or as it
  grows; and the floor of the table now, until the install's unit. Short,
  the page file frees what it can, then grows once by all it needs, the
  floor of the grown file included; a disk that cannot give it refuses
  the install here, the file as it was, and so does a file that would
  grow past the most pages a page file can have, before any floor is
  sized for it. From the record on, the groups' room only goes back.

They run in that order. The first four read and write nothing, so their
refusals leave the disk byte for byte as it was. Before the page file's
checks the published state is checkpointed if pages of it wait in memory
(6.6); the log's segment may then make a segment file, which the log
takes as its next segment afterwards (it makes one ahead of need in its
own course), and the room grows the page file only when it then holds
all of it. Measured against the table now, as round 4 of #1896's review
did, an install could hold its groups' room, succeed, and leave every
open after it short of the new table's larger floor once its checkpoint
had taken its own pages, with the older checkpoint retired (the narrow
re-check of round 4: 1,024 files, a floor of 28 pages before and 34
after, 5 pages for the checkpoint). The checkpoint number is taken last (step 0). From
the record on, nothing can fail for a reason known before it: only the
device (a failed write or flush, a power loss, a new root that does not
read back at step 1), and every way that ends is below.

**The install**, in order:
0. The install takes the number of the checkpoint it will write from the
   page file's sequence (4.2), so that no other checkpoint of its process
   is given it, and is recorded in `state`, both slots flushed (1.2, the install
   record): that number, the state's entry, and whether the log is kept,
   which it is when it holds that entry durable with the same term and
   hash, and is discarded otherwise. Pages of the published state waiting
   in memory are checkpointed first, as any checkpoint (6.6).
1. The page file is flushed. Each tree's new root is read back from the
   file and checked. A root that does not read back, or a page file out of
   room, ends the install here: the record is cleared, and the copy's
   pages go back free.
2. One unit at the state's entry (5.7) gives the trees their new roots,
   drops the trees the state does not hold, and releases what of the old
   trees is not kept. Nothing is written yet.
3. A checkpoint of that version at the state's entry (4.6), under the
   number step 0 took, writes its meta stream, then its superblock copies
   into the pair the newest checkpoint does not hold, each flushed. The copy's pages are on disk
   already, so the checkpoint writes only the pages still in memory that
   the new trees reach.
4. Both slots of the other pair are cleared (zeros, 4.2), each flushed
   (`PageFile::retire_older`): the older checkpoint is retired, whether
   the log is kept or discarded (server-storage.md 7.5, step 4, says why).
   From here until the member's next checkpoint of its own, the install's
   is the page file's only checkpoint. In memory, the room held for open
   groups (4.8) becomes what the installed state's open groups hold, as at
   an open (6.2): what they hold past the member's own groups was set aside
   before step 0, and what the member's own held past theirs goes back
   now; nothing of it is written, and nothing of it can fail.
5. The log, as the record says:
   - discarded: the next segment, made before step 0 (3.7), is given its
     header (3.2), which names the state's entry as the entry before its
     first; one update of
     `state`, written to both slots (1.3), lists that segment alone, with
     the marker and the committed position at the state's entry, and
     clears the record; the old segment files are removed, and the folder
     flushed;
   - kept: the committed position is recorded at the state's entry when
     it is below it, then one update of `state`, both slots, clears the
     record. The marker stays where it is, at or after the entry.

| A crash | leaves | and the next open |
|---|---|---|
| during step 0 | the old copy of `state` in one slot at least, or the record in one: the old checkpoints and log, whole | opens on the old state; a record it reads names a checkpoint number the newest checkpoint does not carry, so it clears it (both slots) first |
| after step 0, before step 3's first superblock copy | the record, the old checkpoints and log, whole; the copy's pages are free | the same |
| during step 3 | the record; the old checkpoints whole; the new one in no slot of its pair, or in one or two | on the old newest, as above; on the new one, finishes the install: step 4, then step 5 |
| during step 4 | the record; the new checkpoint the newest; the older one's copy in one slot of the other pair, or in none; the old log | finishes the install: step 4, then step 5 |
| after step 4, before step 5's update of `state` | the record; the new checkpoint the only one; the old log | the same; its step 4 writes zeros over zeros |
| during step 5's update | the new run, marker and no record in one slot, or the record and the old log | reads the newer whole copy: the installed state and its new log; or, passing over a torn copy, the record, and finishes the install: step 4 again, then step 5 |
| after step 5 | the installed state and its log | opens on it; segment files `state` no longer lists are removed (3.1) |

**The record names its checkpoint by number.** The number step 0 takes
is one past every number the page file has given. In the same process
the sequence has moved past it, so no other checkpoint of that process
carries it, whether or not the install writes its checkpoint. After a
restart, the guard is the open's clearing: an open that reads a record
whose checkpoint is not the newest clears it, in both slots, before it
touches the log or takes any checkpoint, and a clearing that fails fails
the open; a record whose checkpoint is the newest names a number the
page file never gives again, since an open's sequence starts past every
number on disk. A record the open does not read, because only the copy
it passes over holds it (that copy damaged, or the older one after a
crash between the two copies of an update), is not cleared but gone:
`State::open` writes over that slot before it returns (1.3), before
anything else is written, and the member's own next checkpoint may then
carry the number, which no copy of `state` names any more. So no
checkpoint but the install's own carries the number of a record that a
copy of `state` an open can still read holds. A checkpoint the member
takes itself at the state's entry has the same index, term and hash as
the install's, so those cannot tell the two apart; the number does, for
every record an open can read. A record that was not cleared, for any
reason, is therefore never obeyed but by the checkpoint it names.

**An open that finishes an install** acts on the record alone, never on
the shape of the disk. With the newest checkpoint of the recorded number
(and at the recorded entry: index, term and hash), it does every step the
install had left, in the install's order, before it judges the log.

Step 4: both slots of the other pair cleared, each flushed, by the
install's own code (`PageFile::retire_older`), whatever they hold. The
page file's open (4.6) writes the older checkpoint's copy back into both
slots of the other pair while one of them still shows it, as a cut from
step 3's first superblock copy to the end of step 4 leaves them. Left
there, it would be a fallback that a discarded log no longer leads from:
with the install's checkpoint damaged later, an open would fall back on
it and find a gap where the log's first entry should follow it, and the
only route left, an acceptance of that gap, would give up every entry
from the older checkpoint on, committed ones among them. The install's
step 4 does not ask whether the log is kept, and neither does the open.

Step 5, the log, as the record says:
- keeping the log: one update of `state`, both slots, raises the
  committed position to the entry and clears the record; it needs nothing
  of the log past the entry, which the install found durable with its
  hash. Then the log is opened from the checkpoint as usual (6.2). A
  damaged log is judged, and its damage planned and accepted, as any log
  is, because neither a plan nor an acceptance refuses a record that keeps
  the log. The update's place before the log is a choice of order, not
  what makes such a disk open (settled after the log, the same disks open
  the same way): it comes first so that every route judges the log with
  no record left in `state`, by the code it runs without an install;
- discarding the log: it discards the log (`Log::open_discarding`)
  without reading it, so no damage of that log stops the open; a plan or
  an acceptance of damage to it (6.2) is refused, saying that the plain
  open finishes the install with nothing of that log to accept; the
  refusal comes before step 4.

The record stays in `state` until step 5's update, which comes last, and
each try writes the same bytes: a crash at any call of the open that
finishes an install leaves a disk the next open finishes the same way.

With any other checkpoint the newest, the install never took effect: the
open clears the record and goes on as usual.

**Every way an install ends**, and where its record goes:
- refused before step 0 (a batch open, a copy not complete or not past
  the published entry, a staged state that is not the offer's, whose
  table is not its store tree's or whose groups' room does not add up or
  fit, a log that is to be discarded and cannot be, the numbers
  exhausted), or the copy dropped before
  its install (another leader or term, a restart, a copy its own
  publishing passed): no record is written;
- an error writing the record: the store stops; whatever copy of `state`
  holds the record names a number no checkpoint carries, and the next
  open clears it, or, reading the other copy, writes over it;
- a root that does not read back or a page file out of room (step 1):
  the record is cleared, the copy dropped, and the store goes on; if that
  clearing fails, the store stops and the next open clears it; if it were
  left out, the record would still never be obeyed;
- an error from step 2 on (the unit, the checkpoint, clearing the other
  pair, step 5): the page file or the log latches its failure and the
  store stops; the next open finishes the install when its checkpoint is
  the newest, and clears the record otherwise;
- a power loss or a panic at any point: the process is gone; the next
  open does the same, by the table above.

The update that discards the log settles a mark of a passed-over copy
with no repair recorded. A log the record discards did not hold the
state's entry durable with its hash. So no entry it held past that entry
was ever committed: a committed entry there would make the entries before
it committed too, the state's entry among them, and committed entries are
the same on every server. What the server acknowledged through the
state's entry and was committed, the state holds. The mark's possible
lost advance can cover nothing that is needed.

Without a record, a newest checkpoint whose entry the log does not hold
is damage, as before state transfer: a copy of `state` passed over with
the batch after its marker lost, for one, fails the open (6.2), and
coming up in repair there is
[#1227](https://github.com/OpenMaker-Dev/openmaker/issues/1227)'s.

### 6.9 Limits

- The store does not keep a mark that a start passed over a copy of
  `state` (a design change under review, not in section 1 or
  server-storage.md yet): an open reports the possible loss once, and
  only when it succeeds. `state`'s own open rewrites both slots (1.3), so
  an open that fails after it (the page file's open, the log's, the
  replay, this start's entry) or a crash before it returns leaves two
  whole copies of `state`, and the next open sees nothing to report; so
  does a crash right after an open that reported it. The mark is
  [issue #748](https://github.com/OpenMaker-Dev/openmaker/issues/748).
- On a disk with no room, an open that cannot make room for this start's
  entry by checkpointing (the log retired and dying pages freed as far as
  the checkpoints and restore points on disk allow) fails, and says to
  free space. The log keeps room for the next start's entry only while
  groups are open (6.3), and for one start: after an open that used it,
  with no group open, a disk that filled can need space freed before the
  store opens again.
- Recovery reserves a fixed few pages for each entry and extends them in
  place as its unit runs short, applying it once, rather than the count
  each entry took the first time (`Reservation::taken`): entries do not
  carry it. An entry the replay extends may take the reserve (4.8).
- The threaded front of the engine (an applying thread, group commit
  across callers, background checkpoints, the limits of server-storage.md
  6.11) is not built: the caller drives every step.
- Accepting a loss (6.2) gives up, set aside and shown in the plan, entries
  it could check in two shapes: a listed segment that is missing (an empty
  segment that giving up an unreadable end made, say) before one whose
  header continues from the last entry kept; and a listed segment whose
  header does not check, one segment or more after the one that holds the
  start's successor, with what follows it, although its entries chain. The
  plan does not look across either.
- A plan names what an earlier acceptance set aside only from that
  acceptance's record while it is not acknowledged: once it is, a listed
  segment that acceptance renamed shows as missing.

## 7. The incident journal

`<store>/incidents` (server-storage.md 6.1 and 6.12), read and written by
`om_store::incident`. What the store is approved to give up, it records
here first: the record is written and the file flushed (and, for a journal
made, renamed into place and the store folder flushed) before the store
acts, and the store acts only on a record whose flush returned. One act is
one record. A record says what was approved and about to be done, never
that it was done: a crash, or a call that then does nothing, leaves a
record of an act that may never have run. Every open that succeeds
reports the records no administrator has acknowledged; an open that fails
reports those it recorded itself before failing. The journal is the
store's own: it is read without `state`, the log or the page file, so a
store whose log or page file cannot be read still says what it gave up
(`Store::read_incidents`). The store opens it once for each start; with
the store closed, it is only read and acknowledged.

### 7.1 Records

The file is a sequence of records, each beginning at a multiple of 512
bytes:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | `OMINCID` followed by a zero byte |
| 8 | 2 | format version, 1 |
| 10 | 2 | kind (7.2) |
| 12 | 4 | payload length `L`, at most 65,536 |
| 16 | 8 | record number (7.3), never used twice; 0 for a base record, and only for one |
| 24 | 8 | the start count of the open that wrote it (0 when written with the store closed) |
| 32 | `L` | payload (7.2) |
| 32 + `L` | 32 | SHA-256 of bytes 0 to 32 + `L` |

Then zeros to the next multiple of 512. Integers are little-endian; a
count is 4 bytes; a text is its length in two bytes (at most 2,048) and
its UTF-8 bytes; an optional field is a byte 0 (none) or 1 followed by the
field; a position is an index, a term and a 32-byte hash; a place the log
could not read is a segment, an offset and an index; a checkpoint is its
number, its meta stream's first page and its hash.

A record **checks** when it begins with the mark, its length fits, its
hash matches, its payload is exactly what its kind says, and its number
is 0 if and only if it is a base record. A record of a newer version
whose hash matches makes the read fail ("newer format"): the store does
not write to a journal it cannot read.

### 7.2 Kinds

Each payload's fields, in the order they are written:

| Kind | Name | Payload |
|---:|---|---|
| 0 | base | the number the next record takes (8 bytes) |
| 1 | `Checkpoints` | whether the page file found damage (1) or a read failed (0); whether the administrator gave it (1) or the store by itself (0); the error's text; the approval as recorded: the checkpoints given up (a count, then each one's checkpoint and the restore points lost with it: 0, a count and each name and checkpoint number, or 1 for unknown), the slots written over unread (a count, then each as 8 bytes), and the checkpoint landed on; then, for each checkpoint given up (a count, then 8 bytes each), how many of its restore points the record leaves out; then the SHA-256 of the whole approval as given to the page file, encoded as above with every name (each as the text field writes it: a name over 2,048 bytes is cut, and the page file's are at most 64) |
| 2 | `LogDamage` | the plan of an acceptance (format 6.2): the start and the entry kept (positions), the marker's index, the cut count `state` held when the plan was made, the cut count raised to (optional), the segments listed before and after (first, count each, 8 bytes each), the position it opens at; then its rows (a count, then each: the first segment's number, how many consecutive segments the row holds (4 bytes), the fate (0 kept, 1 lengthened with its size, 2 set aside with its reason's place in the list of reasons, 3 missing, 4 set aside earlier with where), the first entry of its first segment and the last of its last, both optional); then the segment whose tail is copied (optional), where the chain before the start stops (optional: segment, offset, index, unreadable), the prefix of the names it gives (optional); and last, when `state` carried a mark the plan does not make up for, the entry after which whatever this server confirmed may be lost too (optional) |
| 3 | `UnreadableEnd` | the log's own last entry before the place (a position) and the place |
| 4 | `LastBatch` | the entry `N` (8 bytes), the later of the marker and the checkpoint's entry: a copy of `state` was passed over, and no whole batch was found after `N`, so whatever this server confirmed after `N` may be lost |
| 5 | `JournalLost` | none: the journal was missing, or held no record that checks, at an open, so incidents recorded before and not acknowledged are unknown |

A `Checkpoints` record names at most 128 restore points of each
checkpoint it gives up and counts the rest; its hash of the whole
approval says which approval it was, and its text says how many names it
left out. A `LogDamage` row holds consecutive segments with one fate:
kept, lengthened (to one size) and missing segments of any run, whose
entries the row gives for the run as a whole; segments set aside for one
reason only where neither says an entry at the join, since a segment set
aside keeps its own entries (they say what its file holds); a segment set
aside earlier always a row of its own. A row's last segment is its
number plus its count less one, which may be the greatest number. A plan
names at most 65,536 segment files. Read, the rows stay rows: a segment
inside a row says no entries of its own.

### 7.3 Reading

At most the first 16,974,336 bytes of the file are read (257 records of
the largest size: the base and 256 records), and each multiple of 512 is
looked at:

- a record that checks is taken, and the read goes on after it; an
  incident whose number is not higher than the incident before it is
  passed over whole, and its beginning reported as a place that does not
  check. A base record is taken wherever it is, and the largest next
  number of those read counts;
- 512 bytes of zeros are passed over;
- anything else is a place that does not check: the read passes over 512
  bytes and looks again. A record a crash cut short, or bytes damaged
  since, so cost what was in them and nothing after; a record of several
  sectors damaged is a place for each of its sectors that is not all
  zeros. The zeros after a record, to the next multiple of 512, are
  outside its hash, and are not looked at.

A block the device fails to read is read again a sector at a time; a
sector it still fails is taken as zeros, and the read says so. What the
read found besides its records is reported with them (`Found`): the
journal lost (no file, or a file that holds no record that checks, not
even a base record: one whose writer did not finish, or whose records are
damaged or cannot be read now), the places that do not check (the first
16 and how many), whether the last of them comes after the last record (a
record cut short, on which nothing was acted, or one damaged since, whose
incident is unknown), the places the device failed, and a file longer than
the read takes. A read also gives what it showed (`Shown`, 7.5).

What a read decodes is bounded by the bytes it read: a plan's row takes
at least 15 bytes in the file and at most 80 in memory, with its text no
longer than in the file; a restore point at least 10 bytes, and 32 in
memory with its name's bytes; each record's own part less than the 512
bytes a record takes at least; everything else no more memory than file:
at most 7 bytes of memory for each byte read. The bytes read themselves,
and the copies an open's report makes, come on top. The list a plan is
made against (7.6, earlier moves) holds a record's path prefix once, for
all its rows.

Numbers. The store opens the journal once for each start, with that
start's count `c`; its records take the numbers from `c` × 2^20 up to,
not including, (`c` + 1) × 2^20, and none below what the records read
allow. That is the larger of one past the last incident's number and the
number the base record carries (it is the next number itself), and of
`c` × 2^20; to it is added one for each place after the last record that
does not check, and one for each sector the device failed to read there
(each could have begun one). A record that would take a number at or past
(`c` + 1) × 2^20 is refused (`NumbersSpent`), and so is an open whose
start count's range does not fit in 8 bytes. `state` never issues a start
count twice, so a number is never used twice, whatever happened to the
journal (a damaged base record, a lost file). Numbers are skipped, and
order the records in time.

### 7.4 Writing

A record that says the same as one not acknowledged (number and start
count apart) is not written again: that one is returned, and the act
goes on under it. An act stopped after its record and tried again at
every start is so recorded once, and its tries do not fill the journal.

Any other record is checked before it is written: the records not acknowledged
stay at most 256, its number fits the open's range, its payload is at
most 65,536 bytes (a plan of more than 65,536 files is refused before it
is encoded), and the file stays within what the read takes. When it does
not fit, it is refused, with nothing written and nothing given up
(`OpenError::Journal`: `Full`, whose remedy is to read the journal and
acknowledge it; `TooLarge`, whose remedy is to restore; `NumbersSpent`).
Then it goes in one write after everything the file holds, at the next
multiple of 512 past its end, and the file is flushed: nothing is written
over, so a record cut short or damaged stays where it is and is reported
until acknowledged, wherever its bytes are not all zeros (a record of
which nothing reached the device leaves nothing to report). After a write or flush fails, nothing more is written
until the store is opened again.

The name `incidents` is given only to a file that already holds a flushed
record. A store is made with a journal holding a base record (6.1, step
3); an open that finds the file missing records `JournalLost` in a new
one. Both are written under `incidents.new` (one left by a call cut short
removed first), flushed, renamed to `incidents`, and the store folder
flushed. A crash before the rename lands leaves the journal missing, and
the next open records that again. An open that finds a file of that name
holding no record that checks records `JournalLost` after what it holds,
which stays (records there may read again). A file at the read's limit
has no room for that: the open fails with `Full`, and reading the journal
and acknowledging it (7.5) is the way on.

### 7.5 Acknowledging

A read of the journal (`Store::incidents`, or `Store::read_incidents`
with the store closed) gives, with its records, what it showed
(`Shown`): a SHA-256 over whether there was a file and its size, the
bytes read (the places the device failed to read as zeros), and those
places. `Store::acknowledge(&shown)` (`Store::acknowledge_incidents` with
the store closed) reads the journal again and is refused, with nothing
written, unless that read shows the same: a change the read can see
refuses it (a record added since, a place that starts or stops reading,
bytes that change where the read reads them). Then the journal is replaced by one that holds only a
base record carrying the next number: written under `incidents.new` (one
left by a call cut short removed first), flushed, renamed over
`incidents`, and the store folder flushed. A crash leaves the journal as
it was or as it is now. Everything the read showed is acknowledged: its
records, the places that do not check, the places the device failed to
read, and what lies past the read's limit, whose incidents cannot be
known: a place that fails at both reads, with any record in it, and bytes
past the limit that change while the file keeps its size, go unseen.
There is no acknowledging a part.

### 7.6 Who records what

| Give-up | Recorded before |
|---|---|
| the page file's newest checkpoint does not check | the store's own call of `PageFile::open_giving_up` with the approval (`Checkpoints`, by the store) |
| the device keeps failing a read the page file needs | the administrator's call `Store::give_up_pages`, which records it and then calls `PageFile::open_giving_up` (`Checkpoints`, by the administrator) |
| accepting the log's damage | the acceptance's renames, copy, lengthening and `state` update (`LogDamage`, which says too when the last batch confirmed may be lost) |
| whatever may follow an unreadable end | the log's give-up (`UnreadableEnd`) |
| a copy of `state` passed over, no whole batch found after the later of the marker and the checkpoint's entry | the log's open that settles the mark (`LastBatch`, at most one each start). That open goes on whatever it finds after that entry: the record covers it. Before the record, the open's own walk may have written again a checked prefix of the batch it then found incomplete (when its first walk had found a whole batch there); nothing else |

What a start does before an act it records cannot be refused with the
act: its first steps have already raised `state`'s start count, and may
have settled the page file's slots and given up a damaged newest
checkpoint (recorded first). A refused record leaves those.

### 7.7 Limits

- A record damaged after it was written loses what it said: the read
  reports the place, and an incident there is unknown until acknowledged.
- A record cut short by a crash is reported as a place that does not
  check until an acknowledgement, where any of its bytes reached the
  device; nothing was acted on it.
- A record describes an approved act, which may not have run.
- The read takes at most 16,974,336 bytes into memory, which decode to at
  most 7 bytes of memory each; the bytes read and an open's report come
  on top.
- An acknowledgement acknowledges everything the read showed, including
  places that do not check, places the device failed to read (which can
  hold a record that was never shown) and bytes past the read's limit; a
  change between the read and the call refuses it when the read can see
  it.
- An acknowledgement that fails may have taken effect (its rename can land
  before the failure); the next read shows which.
- A journal made again whose rename landed and whose folder flush did not
  can be lost again by a crash: the next open records `JournalLost` again.
- Every hash a read shows covers the bytes the read takes; bytes past the
  limit are covered only by the file's size.
- A `Checkpoints` record names at most 128 restore points of each
  checkpoint; the rest are counted, and the hash says which approval it
  was, but their names are not in the journal. A page file approval
  gives up at most two checkpoints and writes over at most four slots;
  the largest such record, at this code's limits (4 checkpoints counted,
  128 names of 64 bytes each, the longest text), is 40,340 bytes. An
  approval the administrator writes by hand that does not fit is refused
  (`TooLarge`), with nothing given up.
- A `LogDamage` record holds at most 65,536 segment files and 65,536
  bytes. A row that gives both its entries takes 32 bytes, and one for a
  segment set aside earlier up to 83 with its path; segments set aside
  with their own entries take a row each, so a plan of about 2,000 of
  them, or more files, is refused (`TooLarge`), with nothing given up and
  nothing in the log changed (the start's first steps have run).
- A plan names what an earlier acceptance set aside, from its record,
  only while `state` holds what that plan was made against. That holds
  for one generation of a store: a `state` restored from before an
  acceptance over the log and the journal after it can match again.
