# visaldb

visaldb is a simple single-node database that focuses on low maintenance and speaks a subset of
PostgreSQL.

- **Runs from S3.** What is in S3 is your backup, so there is no backup job to run. To move to
  another server, point it at the same bucket. The local disk is only a cache, so your database
  can outgrow it.
- **Instant point-in-time recovery**, out of the box. You set how far back you can go: an hour,
  unless you say more.
- **Instant branching**, from now or from any moment you can still go back to.
- **Built-in admin panel.** Nothing else to install.

## Vision

visaldb aims to make self-hosting a database fearless.

MySQL and Postgres are very reliable. I have run them on my own server for over 5 years without
a single problem. The database was never the hard part. The hard part is everything around it:
backups and point-in-time recovery have to be set up and looked after, and moving to another
server is more work again. That is why people pay for a managed database: for the peace of mind.

This is a vision, not what is true today. visaldb is not as proven as the databases already on
the market, and we will not pretend that it is.

## Why a new database?

I like building things and learning from them, and I find it very rewarding. I also build this
for myself: I want to run my own projects on it.

I have built toy databases many times before. A production-grade one was never realistic in my
free time, as the work would take many years. AI speeds up the writing dramatically, which
leaves me the parts that matter: picking the trade-offs, setting the direction of the product by
my own taste, shaping the developer experience I want, and proving that it is reliable.

## Performance

A benchmark only tells you about its own workload. On most of them we are slower than
PostgreSQL, typically by 20% to 30%. But on some workloads, we are many times faster.

## Reliability

Is it reliable? It is a new database, and it is not proven in production yet.

What we have is testing. Simulations run the real database on a fake S3, with several clients at
once, while requests fail, the server crashes and the disk gets lost. They try to break it all
the time. But tests only find what they look for.

We also chose simple early on, because simple leaves fewer ways to go wrong. For example, we
copy on write: a page that is written never changes, and a change makes a new page. That reduces
some mistakes. It does not make us bulletproof.

## FAQ

**Will you be fully PostgreSQL-compatible?**

No. We speak a subset of PostgreSQL so that its clients and tools work with us, and because AI
agents write it well. Beyond that, we want to go our own way.

**Why single-node?**

Most projects never outgrow a single node, which can handle a heavy load. Outgrowing it is a
good problem to have. We optimize for a single node first, and we still have a long way to go
there.

It does not mean we stay single-node forever. More nodes may come, if there is demand.

**Is it durable?**

When you write, like an `INSERT` or `UPDATE`, and we confirm it, your data is durable on your
local disk. It reaches S3 a little later, at the next flush.

- **If the database crashes**, you lose nothing.
- **If the disk breaks**, you lose the writes since the last flush.

A flush happens every 10 seconds, or sooner once 16 MB of writes are waiting. Both are yours to
set, with `flush_interval` and `flush_size`.

If S3 cannot be reached, writes go on until 256 MB are waiting (`flush_limit`). After that they
fail until S3 works again, so that the disk alone never holds more than that.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
