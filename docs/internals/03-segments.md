# Segments

S3 is cheap and does not lose data, but it cannot change part of an object, and each request
costs money and takes long. That fits a [copy-on-write B-tree](01-copy-on-write-btree.md), which
only ever adds pages. So a database is a row of **segments**: objects with new pages that are
created once and never changed.

A database in a directory on a local disk has the same format, so it keeps history and can go
back in time too, see [In a directory](#in-a-directory). The code is in `src/store/s3/`,
`src/store/object.rs` and `src/store/dir.rs`.

## Words

| Word | Meaning |
|---|---|
| **Segment** | An object with the pages of one flush. It is created once and never changed |
| **Local log** | A file on a local disk with the commits that are not in a segment yet |
| **Flush** | Uploading everything in the local log as the next segment |
| **Page map** | In memory: where each live page is, as a segment, where it starts there, and its length |
| **Checkpoint** | An object with the page map at one segment, so that opening is fast. A **full** one has every page. Most only have what changed since a full one, their **base** |
| **Page GC** | Finds the pages that nothing needs any more, and removes them from the page map. Only memory changes |
| **Retired page** | A page that a commit replaced, which is forgotten without a GC once nothing can read the root before that commit |
| **Compaction** | Copies the live pages of sparse or small segments into a new one |
| **Reclaim** | Deletes segments that have no live pages any more, once the retention allows it |

Segments never change, so a page is never removed from one. Space comes back when compaction has
moved the pages that are still live, and reclaim deletes the whole segment.

## Objects

```text
<prefix><name>/<id>/segment/00000000000000000042
<prefix><name>/<id>/checkpoint/00000000000000000400
<prefix><name>/<id>/log/00000000000000000042
```

Sequence numbers have 20 digits, so that listing returns them in order.

**Segment N is created with `If-None-Match: *`**, which fails if it exists. That one request is
the commit point of everything in it, and it also stops a second writer: if N is there already,
another writer has taken over, and this one must stop. So the name of a segment depends on nothing
but its number. If it had the time in it too, two writers could both create "segment 42".

### Segment

A header, padded with zeros to a multiple of 4096 bytes, and then the pages.

| Field | Size | Description |
|---|---|---|
| Magic | 8 | `vdbsegm` and a zero byte |
| Format version | 4 | Always 2 |
| Header length | 4 | Without the padding |
| Database ID | 16 | Random, made with the database |
| Sequence | 8 | The number of this segment |
| Writer | 8 | Random, made each time the database is opened |
| Log | 8 | The random ID of the local log of the writer, or 0 if it has none |
| Time | 8 | When the flush began, in milliseconds since 1970 |
| Next page ID | 8 | No page has this ID or a higher one |
| Branches | varies | All branches after the flush, see below |
| Section count | 4 | |
| Sections | varies | Each has its kind (4), its length (4) and its content |
| Checksum | 4 | CRC-32 of everything above |
| Padding | varies | Zeros |
| Pages | varies | One after the other, sorted by ID |

The branches are a count (4), then for each:

| Field | Size | Description |
|---|---|---|
| Name length | 2 | |
| Name | name length | |
| Version | 8 | One higher with each commit to the branch |
| Has a root | 1 | 0 if the branch is empty |
| Root page ID | 8 | Only if it has a root |

There are three kinds of sections:

| Kind | Content |
|---|---|
| 1 | The ID of each page |
| 2 | Pages of older segments that a [restore](#restore) brings back, and where they are. Only if there are any |
| 3 | The length of each page (varints) |

- **Each page is compressed on its own**: a byte that says how, which is always 1 for LZ4, and the
  LZ4 block. A page that would not get shorter is there as it is, with a length of 4096. So
  reading one page needs only that page. Larger blocks were measured: 16 KB or 1 MB save at most
  2 percent more, and take 4 to 200 times as long to read one page.
- A page starts where the one before ends. The page map has the start and the length, so reading
  a page needs no lookup.
- Before a segment is sent, each page is decompressed and compared. If it is not the same, it is
  written as it is.
- Pages have a [checksum](02-pages-and-rows.md#page-header) already, with their ID in it, so one
  that is read from the wrong place is found.
- Version 1, from before the first release, is refused: `in a format that is no longer known`.
- The header has the root of every branch, so a segment stands alone.
- The database ID is in every segment, checkpoint and cache path. Page IDs start from the same
  numbers in every database, so a page of a database that was created again would otherwise pass
  its checksum.
- A section of a kind that this version does not know is an error, not ignored.

### Checkpoint

The page map at one segment. "Varint" is as in the [row
encoding](02-pages-and-rows.md#row-encoding).

| Field | Size | Description |
|---|---|---|
| Magic | 8 | `vdbchkp` and a zero byte |
| Format version | 4 | 3 for a full one |
| Database ID | 16 | |
| Sequence | 8 | The last segment that it covers |
| Log | 8 | As in that segment |
| Time | 8 | When it was made |
| Last change | 8 | The time of the segment that last changed a branch. A restore returns it |
| Next page ID | 8 | |
| Branches | varies | As in a segment |
| Segments | varints | For each that is kept: its sequence, its time, its number of pages, the length of its header in units of 4096 bytes, the length of its pages, and when it died |
| Page map | varints | For each live page: its ID, its segment, where it starts, and its length |
| Checksum | 4 | CRC-32 of everything above |

- Both lists are sorted, and most numbers are stored as the difference from the one before. So
  the page map of 1 GB of pages takes about 1 to 2 MB.
- Versions 1 and 2, from before the first release, are refused.
- How many pages of a segment are live is not stored. The page map already says it, and two
  answers could disagree.
- A checkpoint has nothing that the segments do not have. It only saves reading them all. One is
  written every 100 segments.

#### On top of a full one

A full checkpoint of 100 GB of pages is 100 to 200 MB, which is too much to write every 100
segments. So most checkpoints are read on top of a full one, their **base**, and only have what
changed since. Their name has both sequences: `checkpoint/<sequence>-<base>`.

| Differs from a full one | |
|---|---|
| Format version | 4 |
| Base | 8 bytes after the next page ID: the sequence of the full one |
| Page map | Only the pages that are somewhere else than the base says: those in a segment after the base, and those that a restore brought back |
| Forgotten | After the page map: the IDs of pages that the base can have and that are not in use any more |

Its segments and branches are complete. Reading it (`Checkpoint::on`): the pages of the base
without those that are forgotten, then its own pages over them.

- **Each has everything since the base,** not since the checkpoint before it. So any of them
  needs two objects and no other checkpoint of its kind, and those in between can be deleted.
- **A full one is written** when there is none yet, and when the pages that changed and the
  forgotten ones are more than 1 part in 8 of the page map (`FULL_CHECKPOINT_PART`). It is the
  base from then on. So a full one costs little next to the pages that were written for it.
- **What it says is kept in memory** (`Since`): the base, the first page ID that the base cannot
  have, the forgotten pages with a lower ID, and the pages that were brought back. Opening
  takes it from the newest checkpoint.
- **A forgotten page is named by its ID, not by where it is.** Compaction can have moved a page
  of the base to a segment after the base. If it is forgotten then, the base still has it at
  its old place (see `docs/lessons/066-where-a-page-is-does-not-say-who-has-it.md`).
- **A full one is what it always was,** format version 3. A version of visaldb from before this
  refuses to open a database whose newest checkpoint is on top of another, and says that it
  was made by a newer version.

## Page IDs are never used again

The memory store uses the ID of a freed page again. Here, IDs only grow. Space comes back by
deleting segments instead. This is what makes history safe: an ID always means the same bytes,
so an old page map is right forever.

The page map has one rule: **the newest record of a page ID wins.** A record is a page in a
segment, or an entry that a restore brings back. A page is in two segments only if compaction
moved it, and then both copies are the same.

## Opening

1. List the checkpoints, and read the newest. If it is on top of a full one, read that too.
2. List the segments after it, which shows if one is missing, and read their headers, 16 at a
   time. Then read on, in order, until one does not exist, as another server can still write.
3. Apply each header to the page map.
4. Read what the local log has that is not in a segment yet.
5. Write a segment that changes nothing, so that an older writer cannot write any more: whoever
   opens a database last has it. Then flush what the local log had.

Because opening needs every segment after the newest checkpoint, **reclaim only deletes segments
that a checkpoint covers.** If one after it is missing, opening fails, as going on without it
would lose every later segment.

## When a commit is safe

A commit is safe once it is in the local log, after one fsync, which takes about 1 ms. The log
is uploaded as a segment every `flush_interval` (10 s), or once `flush_size` (16 MB) waits.

- A crash loses nothing: on start, what is in the local log is uploaded. Only losing the disk
  loses up to `flush_interval`.
- **At most `flush_limit` (256 MB) of pages wait in the log.** A commit that finds more first
  flushes, or waits for the flush that is on its way. If that flush fails, the commit fails
  with `Error::FlushLimit` (SQLSTATE 53100), and nothing of it is saved. So if S3 is only slower
  than the commits, they become as slow as S3, and if S3 is away, changes stop after 256 MB and
  reads go on. See [Without S3, changes stop at the limit](#without-s3-changes-stop-at-the-limit).
- `S3Store` can also wait for S3 on every commit, with `Durability::S3`, and then losing the disk
  loses nothing. The server does not offer it, as one PUT for each commit costs far too much for a
  busy database (see [Costs](#costs)). Tests and the simulation use both.
- If a PUT fails, it may still have arrived. The commit fails with `CommitUnknown`, so that
  nobody tries it again, and the next change first sends exactly the same bytes again: if they
  are there then, from either request, the change is saved; if someone else's are, stop.
  Reading whether the segment exists would not do, as the first request could still arrive.
- Also when a PUT answers that the segment exists, compare the bytes. S3 clients try again by
  themselves, so the segment that exists can be ours, from a try whose answer was lost. Bytes
  only tell whose it is because every segment has the random ID of its writer: two segments
  that change nothing could otherwise be the same, byte for byte.
- When the machine changes, the commits in the old local log that are not in S3 are lost, and
  if that disk comes back, they must be thrown away. The `If-None-Match` of their segment
  number fails, which is what stops them.

### The local log

Each change is one record in a log file of the database, synced before the change is visible.
A commit is written first and synced in a second step, so that the next commit is written while
the disk works, and one sync saves all records that were written before it began. Until its
sync, a commit is not visible, and a crash can lose it with all that were written after it.
Pages that no segment has yet are read from the log, so a long time without S3 costs disk, not
memory.

A record has its length (4), its content, and a CRC-32 of the content (4). The first record of a
file is its **base**, and each one after it is a **change**:

| Field of a base | Size | Description |
|---|---|---|
| Kind | 1 | 0 |
| Magic | 8 | `vdblog` and two zero bytes |
| Format version | 4 | 4. A file of version 3 is still read |
| Database ID | 16 | |
| Time | 8 | When the file began, in milliseconds since 1970 |
| Branches | varies | As in a segment, when the file began |

| Field of a change | Size | Description |
|---|---|---|
| Kind | 1 | 1 |
| Time | 8 | Of the change, in milliseconds since 1970 |
| Replaced | varies | 0 if it was not a commit. Otherwise 1, a count, and the IDs of the pages it replaced, in increasing order, each as the difference to the one before (varints) |
| Branches | varies | Only those that differ from the record before: the ones that moved or are new, as in a segment, then a count (4), and the length (2) and name of each one that is gone. In version 3, all branches after the change |
| Next page ID | 8 | |
| Page count | 4 | |
| Pages | varies | The ID (8), the kind (1), and what the kind says |

A change of one row makes a new page of every page from the row to the root, and most of them
differ from the older page in a few bytes. So the log saves only what is new in a page:

| Kind | Content |
|---|---|
| 0, whole | The page (4096), if it cannot be compressed |
| 1, compressed | CRC-32 of the page (4), length (2), the page as an LZ4 block |
| 2, changed | Number of the base (4), and then as in 1, with the base as the dictionary |

Every page of kind 0 or 1 is a **base**. They are numbered from 0 in each file. A changed page is
the difference to a base, never to another changed page, so reading any page takes at most two
reads. If the difference is more than 1 KB, the page is written as a new base.

**The base is always in a record before, in the same file.** So a file can be read without the
ones before it: with what was flushed before it began, it has every state that the database went
through after that, and the time of each. Which page a new one was made from is a hint from the
tree (`Commit::made_from`), and the difference is to what the log itself has saved, so a wrong
hint only takes more space. Up to 32 MB of the bases of a file are kept in memory to write
differences. The others are read again.

Before a page is written, it is put together again and compared, and written whole if that is not
the same page. After a crash, the CRC of each page is checked too, before anything is uploaded.
The CRC of the record finds damage, and this one a mistake of ours.

A change has only the branches that differ, so that a database with many branches does not
write them all with every commit: with all of them, each branch took 19 bytes and its name in
every record. Reading a file puts the branches together again, from its base on. So a record
needs the ones before it in its file, and a file still needs no other file.

A log of version 3 is still read, as it can have changes that no segment has, or be needed for a
restore. Any other version is refused, older or newer. Versions 1 and 2 are from before the
first release.

A length of zero is where the records end, as a file is filled with zeros ahead of them.

`flush` writes what the log has into one segment, but not old copies (see below). It begins a new
log file first, so changes go on while its PUT is on the way. Once the segment is in S3, the files before are
uploaded too, as history for restores, and then deleted. If the PUT of the segment may not have
arrived, the next segment sends the same bytes again, like any
other. The server calls `flush_if_due` every second or so: it flushes after `flush_interval`
(10 s) or `flush_size` (16 MB).

**The log is kept as history.** Its files go to `log/<sequence>`, with the number of the segment
that has their changes: only the records, one file after the other. A segment has the state at
its flush, and the log has every state between two of them. This is a second PUT for each flush.
In a
directory it is no second copy: the file of the log gets a second name there, a hard link. Writing
it again would make every commit wait for the disk, and `tpcc` was almost half as fast with that.
It comes after the segment, so it can never be about a segment that does not exist. If it fails,
nothing is wrong for the database: the files stay on the disk, and go with those of the next
flush. A flush also runs if only the log has something new, such as a branch that was created and
dropped again. If the disk is lost between the two PUTs, that part of the history is lost, and a
restore to it finds the flush before.

**A flush leaves out pages that were replaced since the last one.** Every commit makes a new root
page, but a segment only needs the last of them, as the log has the others. In `tpcc`,
two thirds of the pages are such old copies. A page is left out only if it was made and replaced
by commits since the last flush began, and nothing but commits came in between: a new branch, a
restore or a deleted branch in between keeps every page that was there. A commit says which pages
it replaced (`Commit::replaced`), also the overflow pages of a large value that it replaced or
deleted.

A snapshot or a transaction can still need such a page, so it can be read from the log until
none does, although the file is deleted by then. Whatever needs one has pinned a root that the
same flush left out, so it is enough to look whether any of its pages is pinned. This does not
wait for GC, which can be hours away, as each of these files stays open.

Old copies still count for `flush_size`. Without them, there would be fewer flushes, and so more
to replay for a restore.

On start, the branches in S3 are one of the states that the log went through: the base of its
first file, or the state after one of its records. The records after that state are not in S3
yet, so they are taken again, and uploaded. That only holds if nobody wrote after the last
segment of this log, which the `log` in the header of the newest segment says, and the
checkpoint has it too. If someone else wrote, the files are renamed to `.lost` and kept, but
never read. Only the end of the newest file can be torn by a crash. Opening writes that file again,
with zeros after its last whole record, and syncs it, as nobody knows what of it was synced before
(see `docs/lessons/037-a-disk-that-forgets.md`).

GC must keep what S3 needs, not only what the log needs: the roots of the newest segment, and of
a flush that may have arrived. Otherwise a checkpoint could leave pages out that S3 still
needs, and if the disk is lost, the database in S3 would miss pages.

A writer that another machine replaced finds out when it writes a segment, or when the server asks
whether it is still the newest, which is after at most about 10 s. Until then, it reports changes as
saved that are lost. So a change of machine is like losing the disk: up to
`flush_interval` of changes can be lost.

**The log is filled with zeros ahead of its records**, so that the sync of a commit saves only
data: 64 KB in a new file, and twice as much each time after, up to 4 MB. Every flush begins a
new file, so 4 MB at once would be 4 MB for each flush of a database that changed once. While
each record made the file longer, the sync also had to save the new size, and a commit was half
as fast: 1,900 a second (see `docs/lessons/024-a-sync-that-saves-the-size.md`).

## Pages that a commit replaced

A GC reads every tree, so its work grows with the database. Most garbage needs none of that: a
commit says which pages it replaced (`Commit::replaced`), and those are forgotten by themselves
(`Retired` in `src/store/s3/mod.rs`). A replaced page is garbage once no root that can still be
read has it:

| Rule | How it is known |
|---|---|
| No other branch has it | Its ID is at least `own_from`: the next page ID when something else than a commit last gave a branch a root, which is a new branch or a restore. IDs only go up and are never used again, so a later page is in one tree only |
| The newest segment has a root from after the commit | With a local log, the page waits for the flush that has the commit: `waiting`, then `flushing`, then `ready`. Without a log, the commit is a segment (`Kind::Commit`) |
| No snapshot or transaction reads an older root | `Space::retire` counts retirements, and a pin knows the count of when it was made. A page is given back when no pin is older than its retirement. Not while a GC runs, which reads roots without a pin |

This is the same as what GC keeps, so a checkpoint never lacks a page that a restore or another
machine needs: a page is only forgotten once the newest segment is from after its commit, and a
checkpoint is always of the newest segment.

A new branch or a restore sets `own_from` to the next page ID, and drops everything that waits:
a restore brings back old roots, which can have those pages again. It does so when it brings the
pages back, before any branch has the root.

Every rule may leave pages out, and none takes one too many. What is left waits for GC: a
replaced page older than `own_from`, the pages of a deleted branch, and what was replaced before
a restart, as nothing of this is saved. On
opening, `own_from` is the first page ID if there is one branch, and the next page ID if there
are more.

The pages of the log that a commit replaces before they were ever flushed are not retired: the
flush leaves them out, see above.

Forgetting runs after every segment that arrives, and in `flush_if_due`, which the server calls
every second, for pages that waited for a pin. Once it forgot 4 times as many pages as one
compaction moves (64 MB), `flush_if_due` compacts. With less, it would move a page for every
page that is forgotten. The segments that wait are emptier when their turn comes.

GC runs once a quarter more pages are in use than were live after the last one. After opening,
nobody knows how many were live, so the pages in use at the first commit count as live: that
commit must not wait for every tree to be read. What was garbage then stays until the store has
grown by a quarter. That includes the pages that opening found again: those that were forgotten
after the newest checkpoint.

## Nobody has the lock for long

The page map is sorted by page ID (`State::pages`), so that what has to look at all of it does
so in parts of 65,536 entries, and gives up the lock between them (`S3Store::scan_pages`). While
someone waits to change the state, nobody else can read it either, so one long look at the map
would stop every read and every commit.

| Who looks at all of it | What it does with a map that changes meanwhile |
|---|---|
| GC, at its end | Takes the pages that no tree has, in parts. Then, with the lock, asks the space which of these few were committed, reserved or protected since the GC began, and forgets the others. A page that came in after its part was looked at stays |
| A checkpoint | Gives up if a new segment arrived, as that can move pages to a segment that the checkpoint does not know. The next segment is due for one too. A page that was forgotten meanwhile can be in it, and is garbage that opening finds again. A page that a restore brought back meanwhile is also in the segment of that restore |
| Compaction | Takes the pages of the segments that it chose. One that moved or was forgotten meanwhile is left out when the segment is written |

A page is only looked up in the map when no cache has it, and then it is read from a disk or
from the objects. So the slower lookup of a sorted map does not count.

## Compaction

Every page has one place, so the store knows how many pages of each segment are live. These
counts are not saved: opening counts them from the page map. A segment whose last page dies
gets `died_at`, the sequence of the segment that made it dead, and that is saved in
checkpoints, as reclaim needs it.

With a local log, GC flushes first if something else than a commit is only in the log, such as a
restore. A branch that a restore made can have old pages that no branch of the newest segment
has. If GC forgot those before the next segment, the next checkpoint would lack them, and another
restore to that time would not find them. Commits cannot do this: their trees come from the
branches of the newest segment, whose pages GC keeps. See
[GC forgot what only the history needs](../lessons/030-history-between-segments.md).

Compaction runs after GC, and once 64 MB of retired pages were forgotten, as that is when
pages die. It copies the live pages of:

- segments with less than half of their pages live, the emptiest first;
- segments with less than 1 MB live that are older than an hour, but only once together they
  have at least 1 MB, so that what they make is not small again. Recent pages die soon, so
  waiting means copying only what stays.

The newest segment is left alone. One compaction moves at most 16 MB, into a segment of its own:
one PUT, which waits for its turn like a commit. It does not go with a commit, as that would make
a client wait for 16 MB. GC only runs when the used pages grew by a quarter, and by at least 256
pages, and retired pages only ask for it every 64 MB, so this is a few PUTs among thousands. Moved pages keep their IDs, so no tree changes. If
GC forgets a page while compaction moves it, it stays forgotten.

When compaction fails, GC does not: it only saves space. If its segment may have arrived, the
next change saves it, like any other.

## Reclaim and retention

Each segment has, in memory, its number of live pages, and in memory and in checkpoints, the
segment at which that became zero (`died_at`). Reclaim deletes a segment when:

- it has no live pages,
- the segment at `died_at` was written longer ago than the retention, or is deleted itself,
- and a checkpoint that is itself older than the retention covers `died_at`.

The oldest restore starts from the newest such checkpoint, so nothing after it is deleted, also
no segment without pages: it can be the only one that knows what the branches were (see
`docs/lessons/011-dead-but-needed.md`). This also means that opening never needs a deleted segment.
Checkpoints are deleted before segments, so that none is left whose pages are gone.

It reads no roots. The retention is counted from when a segment died, not from when it was
written: a segment that held a live page until yesterday was needed by every state up to
yesterday. A page that is forgotten dies at the segment after the newest, as a checkpoint of the
newest can already be on its way without it. Until that segment exists, the page died just now:
reclaim must not take a segment that is not there yet for one that was deleted long ago (see
`docs/lessons/064-a-segment-that-is-not-there-yet.md`).

Reclaim also deletes checkpoints, except the newest one written at or before the retention and
all after it, so that a restore within the retention finds one before its time. It never deletes
the newest checkpoint. If a dead segment is old enough but no checkpoint covers it, reclaim writes
one first.

It also keeps the full checkpoint that the oldest of those is on top of. That one is older, and
has pages of segments that reclaim deleted: alone, it is not a state that a restore can go back
to. Nothing asks for it alone within the retention. But the retention can be made longer, and
after opening, a segment that was deleted since the newest checkpoint still seems to be there.
So a restore asks whether each dead segment that it brings pages back from still exists
(`check_old_segments`), and says that the history is deleted if one does not.

It deletes the logs whose segment is older than the retention: a restore needs the first log
*after* its time. They are listed once after opening, together with the checkpoints.

`S3Store::status` says how much all of this takes, without a request: the segments are in memory
with their sizes, and `measure` lists the sizes of the logs and checkpoints from before. `measure`
also looks for a log that is missing within the retention, so that the oldest time to restore to is
one that works. The status also has what is only in the local log, and since when. The admin pages
show it for each database.

GC runs reclaim, after compaction. A database that changes rarely does not run GC, so the server
also calls `reclaim` every few minutes.

Without PITR the retention is an hour, for slow reads and a writer that was just replaced. A read
finds a page where it was when the read began, and compaction may move it meanwhile, so the
retention must be longer than any read takes. With `"retention": "7d"` in `"s3"` it is 7 days.

### Deleting frees the name

Before reclaim, a writer that was replaced could never write again, as the next segment number
was always taken. A deleted segment frees its number. A writer that was paused for longer than
the retention, such as a frozen VM or a laptop that slept, could create its next segment where
reclaim deleted the claim of the writer that replaced it, and report a commit that nobody reads.

So a writer remembers when it last had proof that it is the newest: when it created a segment
where the next one belongs. If half of the retention has gone by since, it checks after the next
segment is created that no checkpoint is newer than its own newest segment. Deleting a segment
needs a checkpoint after it, and the newest checkpoint is never deleted, so a writer that was
replaced finds one. Then the commit fails with `CommitUnknown`, as the new writer may have read
the segment or not, and the store changes nothing any more. Time is measured with both the
monotonic clock, which does not count suspend on Linux, and the wall clock, and the longer one
wins.

A replaced writer that reads a segment that the new one deleted gets the same answer: when a
segment is missing, a newer checkpoint means `TakenOver`, and no newer checkpoint means damage.

## Restore

```sql
CREATE BRANCH fix FROM main AT '2026-12-20 14:03';       -- look first; this changes nothing
USE BRANCH fix;                                          -- for this connection, until it changes
RESTORE main TO '2026-12-20 14:03' KEEPING main_before;  -- one step, nothing in between
SHOW BRANCHES;
DROP BRANCH fix;
```

Times are in UTC, unless they end with a time zone such as `+07`. Without `FROM`, a new branch
comes from the branch of the connection. The first and the third return
`last_change`: the time of the newest change that the state has. A restore finds the state after
the last commit at or before the time, to the millisecond. What was flushed by a version without
history only has the states at its flushes.

A segment header has the roots of every branch at that flush, and a root with its pages is a
whole database. So a restore reads no pages, but the log of one flush:

1. Flush the local log, so that a time just now finds what was just before.
2. Find the last segment at or before the time, in the table of segments.
3. Build the page map of that time: the checkpoint before it, and the headers after that one.
4. Read the first log after that segment, and replay it up to the time: that gives the roots, and
   the pages that were made since the segment, without those that were replaced by then. Those
   that no segment has now are written again, with step 6.
5. Bring back the entries that the page map of today lacks: in memory, and in a segment that
   changes no branch. Segments that they need are live again, so their `died_at` is cleared.
   If the restore fails after this, they are only garbage.
6. Create the branch, or replace it, like any other change. This is the commit point.

Reclaim does not run during a restore. GC can: the pages are protected until the end, and count
as new for a GC that runs then, and GC also keeps the root of a change that may have arrived.
`RESTORE` waits for its turn to change the branch, and transactions that are open then get a
conflict, as it is not known which keys it changed.

What a restore replaced can also be found by time, until the retention is over. A retention that
was made longer does not bring back what was deleted before: then the restore says so. That also
holds if only the log of that time is missing, because reclaim deleted it or the disk was lost
before it was uploaded: the next segment with other branches then shows that something changed, but
not when (see `docs/lessons/035-a-log-that-is-gone.md`).

## Disk cache

Pieces of 1 MB of segments, at `<cache>/<database id>/<segment>-<piece>`, up to a fixed size,
evicted with CLOCK. One cache is shared by all databases of a server, so its
size does not grow with their number; the random database ID keeps their pieces apart.

- A read that misses fetches the whole pieces around what it needs, with one GET for pieces
  next to each other, and keeps them. Pages near each other were written together, so they
  are often read together.
- A segment that a commit wrote is kept after its PUT worked, as it is read again soon. One
  that compaction wrote is not: what it moved is old.
- Segments never change, so a piece is never updated. Reclaim deletes the pieces of what it
  deletes.
- Each file starts with a CRC-32 of every 4 KB of the piece, so a read checks only what it
  reads. A piece is written to a temporary file and renamed, and never synced. A broken or
  short piece is deleted and read again. An error of the cache is never an error of a read.
- What is in the cache stays after a restart: opening lists the directory, deletes temporary
  files of writes that a crash interrupted, and evicts down to the size.
- A lock file stops two processes from using the same directory.
- The local log is never in the cache.
- **The size is 10 GB, but at most half of the free space**, unless `local_disk_cache` says
  another one. The local log is on the same disk, and if that is full, no commit works. What is
  in the cache already counts as free, or it would shrink with each start. It is never below
  128 MB. The space is only looked at when the server starts.
- **The admin pages can change the size while the server runs.** A smaller cache deletes the
  pieces that no longer fit at once. A size that the disk has no room for is refused: more
  than what is free and what the cache has already.
- **It should have room for all data that is in use.** A miss reads 1 MB, also for one page. With
  128 MB, loading `tpcc` with 4 warehouses read more than 500 GB from S3 and did not end in 5
  minutes. With room for everything, it took 34 seconds and read 0.5 GB.

## In a directory

There used to be a store of one file, which overwrote pages in place. It was removed in December
2026: two formats were twice the code, and only this one could go back in time. Its files can no
longer be opened.

`DirObjects` (`src/store/dir.rs`) is an `ObjectStore` on a local disk: the key
`segment/00000000000000000042` is the file `<root>/segment/00000000000000000042`. Everything
above it is the same as in S3: the same segments, checkpoints, log, compaction, reclaim and
restore.

- **Creating an object** writes a temporary file next to it (`.<name>.<random>.tmp`), syncs it,
  and gives it its name with a hard link. A link fails if the name exists, which is
  `If-None-Match: *`, and the object is complete before it has a name, so it is never torn. Then
  the directory is synced. If that sync fails, the link is removed and the put fails: the name
  may be on the disk or not, and a later sync would not tell (see
  `docs/lessons/001-failed-sync.md`). The store sends the same bytes again, as after a lost answer
  from S3.
- **Deleting** syncs the directories before it returns, as reclaim counts on checkpoints being
  gone before it deletes the segments that they need. Directories that become empty are
  removed, such as those of a dropped database.
- **Opening** deletes the temporary files, and syncs every directory, also the one that has the
  root. A crash may have come between a new name and its sync. Such a name can be read, but it
  is not on the disk, and the store would build on it (see
  `docs/lessons/049-a-name-that-can-be-read.md`). For the same reason, a new directory is
  removed again if the sync of its name fails.
- **Names that start with a dot are not objects**: temporary files, which opening deletes, and
  `.lock`, which only one process can hold.
- **The server** has `<path>/.databases/<name>` and `<path>/<name>/<id>/`, as in a bucket. Each
  database has its local log in its own folder, `<name>/<id>/.log/`, so a folder has everything
  of its database and can be copied while the server is stopped.
- `visaldb query` and `visaldb check` open such a folder, with the same log. A tool that opened
  it without the log would write a segment, and the server would then set its log aside, with
  the commits that are only there (see `docs/lessons/023-a-tool-without-the-log.md`).
- **A commit is safe once it is in the log**, as in S3. One segment for each commit would need
  no log, but it is a new file and two syncs for each commit, and makes very many small files.
  Measured with `bench` on ext4 and NVMe, single-row commits per second: about 4,000 with the
  old store of one file, 4,300 with the log, 1,000 with a segment for each commit. Reads are
  about as fast as before.
- `"files"` can have the same `retention`, `flush_interval`, `flush_size` and `flush_limit` as
  `"s3"`:
  `"files": { "path": "/var/lib/visaldb", "retention": "7d" }`. There is no disk cache, as the
  system keeps what was read in memory already.

## In the server

```json
{
  "listen": "0.0.0.0:5432",
  "tls": { "cert": "server.crt", "key": "server.key" },
  "memory_cache": "256MB",
  "s3": {
    "bucket": "acme-databases",
    "prefix": "visaldb/",
    "region": "ap-southeast-1",
    "local_path": "/var/lib/visaldb",
    "local_disk_cache": "10GB",
    "flush_interval": "10s",
    "flush_size": "16MB",
    "flush_limit": "256MB",
    "retention": "7d"
  },
  "users": [{ "user": "app", "password": "SCRAM-SHA-256$..." }]
}
```

Instead of `"s3"`, `"files": "/var/lib/visaldb"` keeps the databases in a directory on this
computer, the same way: see [In a directory](#in-a-directory).

- **`"statement_memory": "1GB"`** is how much one statement can keep in memory for its rows: a
  result, a sort, the table of a join by hash, and groups. One that needs more fails with
  SQLSTATE 53200, and the others go on. Nothing of a statement goes to a disk, so without it
  one statement could take all the memory, and the system would end the server. It is an
  estimate of the values (`src/memory.rs`), and is for each statement, so 10 clients can keep
  10 times as much. Not counted: the rows of set operations and of subqueries that are kept,
  and the pages of a transaction that is not committed.

- **The server keeps three settings in a file of its own** when the admin pages change one
  (`PUT /api/settings/memory_cache`, `disk_cache` or `flush_interval`), so that the next start
  has it too. They are of this server and not of the databases.
  - The file is `.settings.json` in the directory of the server: `files`, or `local_path` with
    S3. It is never in S3, as the settings are of this computer. It only has what was changed:
    `{ "memory_cache": "1GB" }`.
  - It counts over the config. The server never writes the config, which may be read-only, as
    a file that Docker mounts is. So a change also stays for a server that was started with
    only a directory.
  - A start says each setting that comes from it, and what it would be without:
    `memory_cache: 1GB, from /data/.settings.json (256MB without it)`. Else someone who changes
    the config would not see why that does nothing.
  - `DELETE /api/settings/{name}` takes a setting out of the file, and the server is back at
    what the config says at once.
  - The new file is written beside the old one, synced and renamed over it. That is first: if
    it fails, the setting does not change either, so the server never runs with something
    else than its next start would.
  - Nothing in the file is ignored. With a key that is not known or a value that cannot be,
    the server says so and does not start.
  - The flush interval changes for every open database at once, and for those opened later.
    It only says when the log becomes a segment: a commit is safe once it is in the log, with
    any interval, so nothing has to stop for the change. `"files": "data"` has no place for it,
    so that becomes `"files": { "path": "data", "flush_interval": "30s" }`.
  - The memory cache keeps the pages that fit and forgets the rest. Nothing is written back,
    as pages never change, and a read that has a page keeps it.
- **Which databases there are is not in the config.** The server finds them in the bucket:
  `<prefix>.databases/<name>` is a marker for each, so that finding them is one short list. A
  name has no dot, so that is never where a database is. If there are none, the server makes
  one named `postgres`, so that clients have one to connect to, as in PostgreSQL. If another
  server that starts at the same time makes it first, this one opens that one.
- **Each database that is created has a folder of its own**, `<prefix><name>/<id>/`, with a
  random ID in its marker. A marker without one is from before IDs: that database is in
  `<prefix><name>/`.
- `CREATE DATABASE` creates the marker only if there is none (`If-None-Match`). If there is
  one, the database exists, also if another server created it after this one started. Only
  the server whose marker it is then deletes what is left under `<prefix><name>/` outside its
  folder: dropped databases with the same name, whose drop could not delete everything.
  Deleting by the name alone could delete a database that another server just created.
- `DROP DATABASE` deletes the marker first: without it, the database is gone, even if deleting
  its objects fails. Then it deletes only its own folder, as one with the same name can be
  created meanwhile.
- Neither can run in a transaction, nor drop a database that a session uses, as in PostgreSQL.
  Any user may run them, as there are no roles yet.
- **One server per prefix.** A server opens every database it finds, so a second one on the
  same prefix takes them all. To split databases between servers, give each its own prefix.
- The flush settings and `retention` are the same for every database of the server, for now.
- `local_path` has the log in `log/`, and the disk cache in `cache/`. The log has commits that
  are nowhere else, so it must be on a disk that survives a restart. Relative paths start where
  the config is.
- **Credentials** come the usual AWS way: from `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`,
  from `~/.aws`, or from the role of the machine. A store that is not AWS, such as MinIO, RustFS
  or R2, has its address in `"endpoint"`. If it has only a key, that can be in the config too, as
  `"access_key_id"` and `"secret_access_key"` in `"s3"`: both or neither. Then nothing else is
  looked at. The config must then be kept like a secret, as the key can do everything to the
  bucket.
- The keys of a database start with `<prefix><name>/<id>/`.
- All databases share one memory cache, and those in S3 one disk cache.
- When the server is asked to end (SIGTERM or SIGINT), it refuses new statements, waits up to
  10 s for those that run, and flushes. Then another machine can go on without losing anything.
  After a crash, or a second signal, only the log has the newest commits.
- Every second it calls `flush_if_due`, and every 5 minutes `reclaim`.
- **An idle server asks every 10 s whether it still has the databases**, with one request for all
  of them, which is about $0.10 a month. For that, each server creates `<prefix>.owner/<random>`
  before it opens the first database, and deletes those of the others. While its own is there,
  no server has started since. Once it is gone, or when nobody can say, each database asks for
  itself every 10 s whether its next segment exists (`check_newest`). So a server that started,
  but failed before it opened them, takes nothing away.
- `.owner/` only saves requests. Two servers can never both write a database, as only one can
  create its next segment.
- When another server has taken a database, this one ends its sessions with `57P01`, and never
  opens it again until it is restarted, or two servers would take it from each other forever.
  It can then no longer create or drop databases either: the other server decides which there
  are.
- The **admin pages** are on by default, at `127.0.0.1:5480`. `"admin": false` turns them off, and
  `"admin": { "listen": "..." }` puts them somewhere else. They have the users and the TLS of the
  server, and what is said about `listen` below is true for them too. If another program has the
  default port, the server starts without them.
  Any user can end any connection there, or stop the statement that it runs.
- To **stop a statement**, each connection has an `Interrupt` (`src/interrupt.rs`). Work that
  calculates looks at it for each page that it reads, each row that it changes and every 256
  rows that it joins, and work that waits is dropped. The thread knows its `Interrupt` while it
  polls the work, so it is not passed around. New code with a long loop that reads no pages must
  call `interrupt::check()`. Whatever saves runs in `interrupt::shield`, as nobody would know
  what is saved if it was stopped. A sort is not stopped, only what comes before and after it.
- `users` are the same for every database, and each may use all of them. Without `users`,
  everyone who can connect may. If other computers can connect, the config must say so with
  `"dangerous_allow_no_password": true`.
- `listen` is `127.0.0.1:5432` by default, which only this computer can reach. With an address
  that others can reach, the server needs `tls`, or `"dangerous_allow_no_tls": true`, which
  sends everything unencrypted, such as in a private network that encrypts by itself.
- With `tls`, other computers must use it, unless `dangerous_allow_no_tls` is there too, which
  helps while clients move to TLS. Clients on this computer may always go without.
- `cert` has the certificate and those that lead to one that clients trust, in PEM, such as
  `fullchain.pem` of Let's Encrypt. New files are used without a restart. While they cannot be
  used, the server goes on with the old ones and says so.
- Logins are bound to the certificate (SCRAM-SHA-256-PLUS), if the client can do that, so that
  a server in between cannot pass a login on. Not with Ed25519, for which there is no standard.

## Costs

A PUT costs $0.005 per 1000 on S3 Standard. At most one flush per `flush_interval` is about
$1.30 a month for 10 s, $0.22 for 1 minute and $0.04 for 5 minutes, for each database.
The log of each flush is a second PUT, so this doubles. Compaction rides along with flushes, and
DELETE is free. What does cost: reading from outside
the region of the bucket ($0.09 per GB), and the garbage that PITR keeps.

## Trade-offs

### A lost disk loses the newest commits

A commit is safe on the local disk at once, and in S3 only after the next flush. If the disk is
lost, up to `flush_interval` of commits is lost with it.

**Mitigation:** a shorter `flush_interval` loses less, and costs more requests. A server that ends
normally flushes first, so then nothing is lost.

### Without S3, changes stop at the limit

Once `flush_limit` of pages wait in the local log and a flush fails, commits fail until one
works. Before there was a limit, they went on until the disk was full.

| | Without a limit | With `flush_limit` |
|---|---|---|
| Lost with the disk while S3 is away | Everything since S3 went away | At most `flush_limit` |
| The first flush when S3 is back | Everything at once, read into memory as a whole | At most about `flush_limit` |
| Changes while S3 is away | Until the disk is full | Until `flush_limit` waits |

- **A commit that is refused asks S3 again at most every 5 s** (`ASK_AGAIN`). In between, and
  while someone else asks, it fails at once with the reason of the last flush that failed, so
  no client waits as long as a request may take.
- **The server needs nobody to start again.** Its flush every second or so, or the next commit
  after 5 s, finds that S3 works, and then commits do too.
- **Without `flush_limit`, it is 16 times `flush_size`.** It cannot be below `flush_size`, or
  every commit would wait for a flush.
- **A higher limit is not safe above what fits in memory.** A flush reads its pages into
  memory, and its log is one object, so both are as large as what waited.

**Mitigation:** a higher `flush_limit` takes changes for longer without S3, up to what the
memory and one request can carry.

### Only one server can use a database

There is one writer, and whoever opens a database last has it. There are no read replicas.

**Mitigation:** none for now. The other server at least notices within about 10 seconds that it
was replaced, and stops.

### History takes space

Nothing is deleted before the retention is over, so a database that changes a lot can take many
times its size.

**Mitigation:** a shorter `retention`. It is one hour by default, and at least 5 minutes.

## Not now

- A write buffer or a WAL: copy-on-write commits need neither. The versions and sections of
  the formats leave room for them.
- Pages that a later commit of the same flush replaced could be left out of it. This needs
  `Commit` to list the pages it replaced.
- Restore points with a name, and a list of the times that a restore can go back to.
