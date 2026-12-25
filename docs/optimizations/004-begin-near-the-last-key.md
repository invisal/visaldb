# Begin near the last key

2026-12-25

## The problem

An index finds the keys of rows, and then each row has to be found in the table. We went down from
the top of the tree for each of them: 3 or 4 nodes, with a search in each.

## The idea

Rows that an index finds together are often close to each other in the table too. So a `Finder`
remembers the last leaf and the node above it, and which keys are below that node. If the next key
is among them, it begins there. Often it is even in the same leaf.

A stored page never changes, so what it remembers cannot be out of date. It belongs to one root:
with another one, it begins at the top.

## The numbers

| | Before | After |
|---|--:|--:|
| 500 rows of a team by an index, with a count for each status | 281 µs | 229 µs |

It is worth little if the rows are far from each other, but then it costs only one comparison.

## Where

`src/btree/finder.rs`. A transaction that has changed the table does not use it, as its pages
can still change. Guarded by `finds_the_same_as_from_the_top`.
