# Lessons

Traps that we fell into, or nearly did. Each note says what went wrong, why, which rule
follows from it, and which test guards it.

**Read the notes on storage before you change `src/store/dir.rs` or `src/store/s3/`.** Some
steps there look unnecessary, and the damage only shows after a disk error, a lost answer or a
crash. Some notes are about the store of one file, which was removed in December 2026; their rules
still hold.

| # | Found | Note | Rule in one line |
|---|---|---|---|
| 001 | 2026-12-20 | [A sync after a failed sync proves nothing](001-failed-sync.md) | Write it again before you sync it again |
| 002 | 2026-12-20 | [A crash while a file is created](002-unfinished-file.md) | Every step can be the last one, also the first |
| 003 | 2026-12-20 | [Pages of a commit that failed](003-pages-of-a-failed-commit.md) | "Failed" can still mean that it is on the disk |
| 004 | 2026-12-20 | [A test that only proved itself](004-test-that-proves-itself.md) | Check for damage, not for our own rule |
| 005 | 2026-12-20 | [Trying again what may be saved already](005-saved-twice.md) | Only try again what is certainly not saved |
| 006 | 2026-12-20 | [A test that did almost nothing](006-test-that-does-nothing.md) | Count what a random test really does |
| 007 | 2026-12-20 | [The parser can drop words without an error](007-parser-drops-words.md) | Try each optional part: it must work or be refused |
| 008 | 2026-12-20 | [Knowing our own segment by its bytes](008-same-bytes.md) | What tells it is ours must be something only we could write |
| 009 | 2026-12-21 | [A deleted object frees its name](009-deleted-name.md) | A fence made of names stops working where names are deleted |
| 010 | 2026-12-21 | [GC for the copy that survives](010-gc-for-the-copy-that-survives.md) | Keep what every copy that can come back needs |
| 011 | 2026-12-21 | [Dead but needed](011-dead-but-needed.md) | Data can be garbage while what is next to it is not |
| 012 | 2026-12-21 | [Two looks at a moving end](012-two-looks-at-a-moving-end.md) | What two requests say can differ because time passed |
| 013 | 2026-12-21 | [A new kind of value in keys](013-two-ways-through-a-key.md) | The compiler does not find places that know a kind by its byte |
| 014 | 2026-12-21 | [A rejected commit can come back](014-rejected-commit-comes-back.md) | What does not count has to be removed, not only skipped |
| 015 | 2026-12-21 | [A function in an index can never change](015-functions-in-indexes.md) | What is in a key must be the same when we calculate it again |
| 016 | 2026-12-21 | [A benchmark that ran in memory](016-benchmark-in-memory.md) | Both sides of a comparison must write to the same disk |
| 017 | 2026-12-22 | [A step chosen before the change that settled](017-settled-before-the-step.md) | When a simulation fails, find out first whether the store or the model is wrong |
| 018 | 2026-12-22 | [A wake that was left over](018-a-wake-left-over.md) | Parking is shared by everything on the thread, `block_on` too |
| 019 | 2026-12-22 | [A part of a statement that is written and read again](019-text-read-twice.md) | What the parser returned is never written as text to be read again |
| 020 | 2026-12-22 | [Leftovers known by their name](020-leftovers-by-name.md) | Delete only what you can prove is not in use, and the proof must come first |
| 021 | 2026-12-22 | [The first line of the output](021-first-line-of-output.md) | Nothing after `listening on` may fail |
| 022 | 2026-12-22 | [A seed that ran two ways](022-a-seed-that-ran-two-ways.md) | What a seeded test depends on must not come in the order of a `HashMap` |
| 023 | 2026-12-22 | [A tool that opened the database without its log](023-a-tool-without-the-log.md) | Every program that opens a database must use the same log |
| 024 | 2026-12-22 | [A sync that also saves the size](024-a-sync-that-saves-the-size.md) | A file that is synced on every write should not grow on every write |
| 025 | 2026-12-22 | [Kumo's base size is only a token](025-kumo-base-size.md) | Tokens size what uses them: the base size must be on `body` |
| 026 | 2026-12-22 | [The status of a failed transaction](026-status-of-a-failed-transaction.md) | Know who keeps a state, and change it before they read it |
| 027 | 2026-12-22 | [A tool that fails without a word](027-a-tool-that-fails-without-a-word.md) | Get the tool's own error before you guess |
| 028 | 2026-12-22 | [An operator that stands in for another](028-a-stand-in-operator.md) | Test the property it was chosen for at both of its edges |
| 029 | 2026-12-23 | [A new field at the end is not safe for older versions](029-fields-at-the-end.md) | What a program does not know, it must refuse or keep |
| 030 | 2026-12-24 | [GC forgot what only the history needs](030-history-between-segments.md) | When more of the past can be reached, look again at everything that deletes |
| 031 | 2026-12-24 | [A function that was called while planning](031-called-while-planning.md) | A function that does something is not folded |
| 032 | 2026-12-25 | [Page IDs in the history that was skipped](032-page-ids-in-skipped-history.md) | What is undone still used something up |
| 033 | 2026-12-25 | [The binary that nobody measured](033-the-binary-nobody-measured.md) | Measure what you distribute, not only what you build |
| 034 | 2026-12-26 | [Seeds that never change](034-seeds-that-never-change.md) | A random test with a fixed seed only looks where it has looked before |
| 035 | 2026-12-26 | [A log that is gone](035-a-log-that-is-gone.md) | "There is none" and "it was deleted" must not look the same |
| 036 | 2026-12-26 | [Between taking and telling](036-between-taking-and-telling.md) | Who takes something says so in the same step |
| 037 | 2026-12-26 | [A disk that forgets](037-a-disk-that-forgets.md) | What can be read is not what is on the disk |
| 038 | 2026-12-26 | [A number used again](038-a-number-used-again.md) | Creating a number shows who was first only if none is deleted |
| 039 | 2026-12-27 | [The first words of a statement](039-first-words-of-a-statement.md) | What rewrites a statement runs before anything looks at its words |
| 040 | 2026-12-27 | [A delete is also a read](040-a-delete-is-a-read.md) | Many deletes in one transaction count the whole table as read. Keys that were scanned are deleted without a second read |
| 041 | 2026-12-27 | [A planted mistake that stayed](041-a-planted-mistake-that-stayed.md) | A mistake put in on purpose must be undone by the next run too, as a killed script undoes nothing. Search for it before a commit |
| 042 | 2026-12-27 | [Decide before the work, not after](042-decide-before-the-work.md) | A function that can say "not me" must say so before it reads anything. A fallback gives right results, so test what it costs |
| 043 | 2026-12-27 | [A late upload with a new name](043-a-late-upload-with-a-new-name.md) | A name that others calculate with is decided when the thing is made, not when it is sent |
| 044 | 2026-12-27 | [An index that no test read](044-an-index-that-no-test-read.md) | A test of a fast way must show that the fast way ran. With a small table the planner reads all rows, and both ways agree |
| 045 | 2026-12-27 | [A record has no size of its own](045-a-record-has-no-size-of-its-own.md) | With a prefix for each node, what a record takes depends on its neighbors. A split or a merge builds the node to know that it fits |
| 046 | 2026-12-28 | [A disk that slows down on its own](046-a-disk-that-slows-down.md) | When two runs differ, measure the disk alone before the code |
| 047 | 2026-12-28 | [A limit that slows one side](047-a-limit-that-slows-one-side.md) | A limit must hold both sides of a comparison, or neither |
| 048 | 2026-12-28 | [The same again is not flushed](048-the-same-again-is-not-flushed.md) | Equal to what is sure does not mean saved, while something is unsure |
| 049 | 2026-12-29 | [A name that can be read is not on the disk](049-a-name-that-can-be-read.md) | Whoever opens a directory syncs it before anyone builds on what is there |
| 050 | 2026-12-30 | [A cost that was guessed](050-a-cost-that-was-guessed.md) | A cost in a plan is a guess until it is measured |
| 050 | 2026-12-29 | [Room for as many rows as a client asks for](050-room-for-rows-that-were-asked-for.md) | A number from a client is not a size until it has a limit |
| 051 | 2026-12-29 | [A stack that only fits when optimized](051-a-stack-that-only-fits-when-optimized.md) | Measure how many bytes of stack a limit needs, in the build that needs the most |
| 052 | 2026-12-29 | [A default that old rows kept reading](052-a-default-that-old-rows-kept-reading.md) | What a row from before a column has is stored once, apart from the default for new rows |
| 053 | 2026-12-30 | [A request that is one bit from a drop](053-a-request-one-bit-from-a-drop.md) | A test that sends random requests keeps what it checks out of their reach |
| 054 | 2026-12-30 | [A setting in a file that belongs to someone else](054-a-setting-in-a-file-of-someone-else.md) | A program writes only where it writes anyway |
| 055 | 2026-12-31 | [A time that waits for memory](055-a-time-that-waits-for-memory.md) | A statement that reads tens of MB is measured several times, and the note gives the range |
| 056 | 2026-12-31 | [The side that always runs second](056-the-side-that-always-runs-second.md) | Swap the order of a comparison, and believe only what both orders show |
| 057 | 2027-01-01 | [A limit taken over from the parser before](057-a-limit-from-the-parser-before.md) | A limit from other code protected that code: measure what it protects here |
| 058 | 2027-01-01 | [A name cut out by its place](058-a-name-cut-out-by-its-place.md) | Do not find a part of a statement again by the words around it |
| 059 | 2027-01-01 | [A delete that is made again does not say whether it deleted](059-a-delete-that-is-made-again.md) | A write that depends on what was there needs a read that counts |
| 060 | 2027-01-01 | [A number that is stored for later is not the number that was used](060-a-number-that-is-stored-for-later.md) | Say for each stored number whether it is a bound or a value |
| 061 | 2027-01-01 | [A wait for someone who left](061-a-wait-for-someone-who-left.md) | A statement that waits must know when nobody waits for it anymore |
| 062 | 2027-01-01 | [A fix that was not measured](062-a-fix-that-was-not-measured.md) | A fix is done when the number that showed the mistake has changed |
| 063 | 2027-01-01 | [A simulation that read the real clock](063-a-simulation-that-read-the-real-clock.md) | In a simulation, every clock is the clock of the simulation |
| 064 | 2027-01-01 | [A segment that is not there yet](064-a-segment-that-is-not-there-yet.md) | "Not there" has two meanings: gone, and not yet |
| 065 | 2027-01-01 | [Two runs that said 20%](065-two-runs-that-said-twenty-percent.md) | Two runs of one program differ by 25%: run both in turns, several times, and count what the change is about |
| 066 | 2027-01-02 | [Where a page is does not say who has it](066-where-a-page-is-does-not-say-who-has-it.md) | What an older copy has is known by the ID of a page, not by its place: compaction moves pages, and a restore puts them back |
| 067 | 2027-01-02 | [The longer of two clocks](067-the-longer-of-two-clocks.md) | To look for a clock, look for `elapsed` too, and test a seed while its process is frozen now and then |
| 068 | 2027-01-02 | [A size that only a comment limited](068-a-size-that-only-a-comment-limited.md) | A size that something counts on needs a limit in the code, and what cannot be made safe is refused |

## Adding a note

Add one when a bug surprised us, when a fix looks unnecessary, or when we believed something
that was wrong. Use the same headings, keep it under a page, and add it
to the end of the table. Its file begins with the next number, so the numbers are the order in
which we found them. A number never changes, also when the note is no longer about anything.

Say under **Impact** how bad it was, so that nobody has to work it out again. Begin with one of:

- **Serious:** data lost or wrong, or someone saw what they must not.
- **Moderate:** something failed, stopped or was slow, but the data was right.
- **Minor:** only looks, tests or our own time.

Then who it could happen to, what had to happen for it, whether it can be repaired, and since
when. If it was found before anyone could have it, say so.
