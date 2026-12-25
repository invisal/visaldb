# The first line of the output

Found in December 2026, when the admin pages printed where they listen.

## What went wrong

The server printed `admin pages on http://...` before `listening on ...`. The tests of a
server of one file read only the first line of its output and take the port from it, so they
read the port of the admin pages. Some scripts that start the server do the same. They also
stop reading after that line, and then any later `println!` of the server fails, which panics
and ends it.

## Why

`listening on` was the first line of a server of one file, and something depended on that
without anything saying so. A closed pipe makes `println!` panic, not return an error.

## The rule

**Nothing after `listening on` may fail.** Write later lines with `writeln!` and ignore the
error, as `say` does for databases created while the server runs. Bind every port before
printing, so that a wrong address still stops the server before it says that it listens.

Since December 2026 there is no server of one file. A server of a config prints its databases
first, so whoever starts it reads up to the line that starts with `listening on`, and may stop
reading there.

It happened again in December 2026, in CI. After `listening on`, the server started the admin
pages, which print their address and ignore an error, and only then flushed the output with
`?`. When the reader had stopped by then, the flush failed with a closed pipe, which `main`
takes as a normal end: the server stopped without a word, and tests that connected to it then
found the connection refused or reset. Only the server that got the default admin port, 5480,
printed that line, so a different test failed each time, about one run in five. Now the
output is flushed right after `listening on`, and errors of later flushes are ignored.

## Guarded by

`tests/serve.rs`, `tests/clients.rs` and `tests/crash.rs`, which stop reading after that line.
