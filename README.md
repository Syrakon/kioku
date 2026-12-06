# inro

> From the Japanese 印籠 (*inrō*): the small, tightly fitted case that held a
> seal and its ink — carried on the belt, holding everything essential in the
> least possible space.

**inro** is an embedded key-value database engine written in pure Rust, designed
around a single dominant criterion: the smallest possible consumption of **disk,
RAM and CPU**.

It is deliberately the counterpart to [Arkeion](https://gitlab.com/syrakon/arkeion).
Arkeion optimises for auditability, versioning and query power. inro optimises for
footprint, and gives up SQL, time-travel and branching to get there.

## Target environments

- **Edge and IoT.** Few megabytes of RAM, slow CPUs, flash with limited write
  endurance, single process.
- **Multi-tenant servers.** Thousands of tiny databases open at once, one per
  tenant, where RAM per open database is the dominant cost.

## Design goals

- A freshly created database occupies under 2 KB.
- Constant, configurable RAM per open database.
- Opening a database costs a constant number of reads, whatever the file size.
- No background threads, no compaction, no periodic maintenance.

## Status

**Phase one — the core — is implemented and measured.** Copy-on-write B+tree,
free list, transactions with a single writer and lock-free readers, secondary
indexes, range delete by subtree unlink, per-page authenticated encryption, and
a temporal aggregation layer that lets reports outlive the raw records behind
them.

Encryption is symmetric with 256-bit keys, which already withstands quantum
attacks. The optional `pq` feature adds hybrid post-quantum key wrapping: the
data key is wrapped for one or more X-Wing (X25519 + ML-KEM-768) public keys,
and any recipient's private key, or an HSM holding it, opens the database. The
creator signs the wrapped keys with Ed25519 + ML-DSA-65, so a database forged
with a recipient's public key does not open. See
[`docs/criptografia.md`](docs/criptografia.md) §4.3.

**`pq` is experimental.** X-Wing is still an IETF draft and the `ml-kem` and
`ml-dsa` crates have not been audited. On-disk format 4, used only by databases
with recipients, may change in a future release with no migration path.

The optional `ojime` feature adds a typed schema and a small query language
over the key-value core, with no dependencies. Every statement compiles to
exactly one core primitive, so its cost shows in its text, and nothing that
reads outside a key range compiles unless `filter` or `all` is written out.
Rows carry no per-row overhead. The schema is checked against the database on
every open, and the core refuses raw writes to the namespaces it owns, so its
indexes cannot fall out of step with the rows. Against the raw API, 1M rows:
writes +6 %, point reads +1 %, scans +11–16 %. See
[`docs/ojime.md`](docs/ojime.md). **`ojime` is experimental**: its API may
change in a minor release.

Measured, not estimated — a million synthetic rows with the exact shape of a
real request log, 4 KB pages:

| | |
|---|---|
| Bytes per log entry | **34.14** |
| A freshly created database | **1,536 bytes** |
| Opening a database | **4 physical reads**, identical at 30 KB, at 14 MB and at 2 GB |
| Same workload against SQLite | **39% smaller file**, pruning **123× faster** |
| Runtime dependencies | **zero** by default (`cargo tree --edges normal` is one line) |
| `unsafe` in inro itself | **zero**, forbidden crate-wide from `Cargo.toml` |

**The surface is published but not frozen.** 0.x means what it says: the API
may still move between minor versions, and phases two to four — RAM and CPU,
append-only segments, columnar encoding — are still ahead.

## Licence

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your
option.

Part of the [Syrakon](https://gitlab.com/syrakon) sovereign European data
infrastructure stack.
