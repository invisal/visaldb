# A setting in a file that belongs to someone else

Found in December 2026 while running the server in Docker with a config.

## What went wrong

A new size of a cache in the admin pages failed with `cannot change /etc/visaldb.json`. The
server wrote such a setting into its config, and in a container it may not: our own `Dockerfile`
says to mount the config with `:ro`. Without `:ro` it fails too. The server writes a new file
beside the old one and renames it over, and one mounted file has no directory that the server
may write to, and cannot be renamed over.

A server that was started with only a directory had no config, so there a change was lost at
the next start, without a word.

## Impact

**Minor.** No data was at risk: the file was written first, and a setting that could not be
saved did not change. But the settings of the admin pages did not work in the way that our
guide says to run the server.

## Why

The config belongs to whoever runs the server. They write it, mount it and keep it in git. The
server took it for a place of its own because it could write there on our computers, where the
config is in a directory that we own.

## The rule

**A program writes only where it writes anyway.** What the server changes is in its directory,
with the databases. What a person writes is for the server to read, never to change. If both
can say the same setting, the file of the server counts, and every start says which settings
come from it, so that nobody changes the config and wonders why nothing happens.

So the settings are in `.settings.json` now. See
[Segments](../internals/03-segments.md#in-the-server).

## Guarded by

`a_setting_changes_at_once_and_stays_without_writing_the_config` in `cli/tests/admin.rs` runs
a server with a config that is read-only, changes settings, and checks that the config is as it
was and that the next start has them. `a_changed_setting_is_in_a_file_of_the_server_and_counts_over_the_config`
in `cli/src/config.rs` is about the file itself.
