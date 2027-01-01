# Two runs that said 20%

Found in January 2027, while measuring what a GC costs a commit (`bench/src/bin/gc.rs`).

## What went wrong

I ran the program of before once, and the new one once. The new one had 24% fewer commits in a
second. I found a reason that could be true: the new one compacted 3 times as often, and a
compaction writes a segment while commits wait for the same disk. I made it compact less often,
and wrote "with 1, commits of one row were 15% to 20% slower" into the comment of the constant.

Then I ran each of them more often. The same program, on the same data:

| Program | Commits in a second, run by run |
|---|---|
| Before | 3,110, 2,729, 2,485, 2,963, 3,106, 2,389, 2,766, 3,057, 2,718 |
| After | 2,378, 2,493, 2,781, 2,504, 2,229, 2,517, 2,761, 2,747, 2,920 |

Two runs of one program differ by 25%. A commit here is one `fdatasync`, and how long that
takes changes from minute to minute, see [lesson 046](046-a-disk-that-slows-down.md). What
did not move was what the programs count themselves: 47 to 52 GCs before, 5 to 6 after.

## Impact

**Minor.** Nothing wrong was pushed. The comment was in the working tree for an hour, and the
constant stays at 4 for a reason that needs no measurement: with 1, a page is moved for every
page that is forgotten.

## The lesson

- **One pair of runs says nothing about speed.** Run both programs in turns, at least 3 times
  each, with a pause in between, and give the lowest and the highest of each. If they overlap,
  the answer is "the same".
- **Count what the change is about.** The number of GCs and the time in them came out the same
  in every run, where commits in a second did not.
- **A reason that could be true is not a measurement.** This is
  [lesson 062](062-a-fix-that-was-not-measured.md) again, from the other side: there a fix was
  believed without a run, here a single run was believed.
