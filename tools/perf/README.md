# Performance harness

Synthetic instances and a side-by-side timer for the daemon. Nothing here is
customer data. Needs Python 3 with `cryptography`, and `openssl`.

## Make an instance

```sh
cargo build --release -p oored
make perf-instance DIR=/tmp/oore-perf/office SIZE=office   # 25 apps, 3,000 builds
make perf-instance DIR=/tmp/oore-perf/huge SIZE=huge       # 300 apps, 60,000 builds, about 2 GB
```

`OORED=path/to/oored` picks the daemon that makes the schema. To compare two
builds, make the instance with the OLDER one: a daemon refuses a database
that a newer one migrated.

The daemon makes the schema, `seed.py` adds apps, builds, logs, releases and
tests, `seed_more.py` fills the rest (stores, Crashlytics, testers, secrets,
notifications, tokens). Bearer tokens: `session-owner` (owner) and
`session-dev` (a developer, member of a tenth of the apps). Service account
keys in it point at `127.0.0.1`: start the daemon with the `OORE_STAND_IN_*`
variables set to a local stand-in before opening a page that asks a store.

## Compare two daemons

A change is measured against the build it replaces, on copies of one
instance, because a daemon migrates the database it opens.

```sh
make perf-instance DIR=/tmp/oore-perf/old SIZE=huge OORED=OLD/oored
cp -a /tmp/oore-perf/old /tmp/oore-perf/new
OORE_SETUP_STATE_FILE=/tmp/oore-perf/old/oore.db HOME=/tmp/oore-perf/old OLD/oored run --listen 127.0.0.1:9601 &
OORE_SETUP_STATE_FILE=/tmp/oore-perf/new/oore.db HOME=/tmp/oore-perf/new target/release/oored run --listen 127.0.0.1:9602 &
make perf-compare OLD=9601 NEW=9602 DB=/tmp/oore-perf/old/oore.db
```

`compare.py` alternates between the two, prints the median and range of each
endpoint, and says whether both gave the same answer. Add an endpoint to its
`ENDPOINTS` list with the change that makes it faster.

Rules that kept earlier numbers honest:

- Measure before changing anything, and keep the old binary.
- Alternate old and new; report the median and the range, not the best run.
- Say what the data is. `huge` is larger than any real install so far.
- A number from Linux is not a Mac's. Builds, VMs and signing need a Mac.

## Results, 31 December 2026

4 shared cores, Linux, release builds, median of 15 (min-max) in ms. Old is
master at e827240. Every pair of answers was identical. The gains are on
`huge` only; at office size nothing here was slow.

| Who       | Endpoint                               | Old, huge           | New, huge        | Old, office      | New, office      |
| --------- | -------------------------------------- | ------------------- | ---------------- | ---------------- | ---------------- |
| owner     | `/v1/credentials?apps=true`            | 4,118 (4,107-4,151) | 165 (160-183)    | 21.2 (20.2-25.8) | 18.5 (17.0-20.8) |
| owner     | `/v1/audit-logs` (median of 9)         | 40.9 (19.6-72.2)    | 8.6 (7.4-31.7)   | 8.0 (6.6-13.6)   | 6.9 (6.2-12.2)   |
| developer | `/v1/builds`                           | 38.3 (16.0-49.4)    | 9.3 (8.3-26.3)   | 7.4 (7.1-14.7)   | 7.0 (6.4-14.7)   |
| developer | `/v1/builds?limit=200`                 | 53.2 (29.1-77.3)    | 23.1 (19.0-55.7) | 17.4 (16.0-39.8) | 17.1 (14.7-42.2) |
| developer | `/v1/builds/actors`                    | 99.4 (95.4-393)     | 20.4 (18.8-326)  | 9.3 (9.0-21.4)   | 5.9 (5.6-24.0)   |
| developer | `/v1/builds?branch=main`               | 47.0 (36.8-48.9)    | 45.5 (35.3-610)  | 9.7 (7.8-10.3)   | 9.4 (7.8-24.7)   |
| developer | `/v1/builds?status=failed`             | 28.3 (24.0-29.4)    | 27.3 (23.1-190)  | 8.8 (8.1-10.2)   | 8.8 (7.7-13.2)   |
| developer | `/v1/builds?created_after=` a week ago | 11.8 (11.0-12.9)    | 11.8 (10.9-14.9) | 6.3 (6.1-7.1)    | 6.3 (5.8-7.1)    |

Filtered lists are unchanged on purpose: counting from the developer's apps
was slower than master with a date filter, so only unfiltered totals use it.

## Log packs

Measured on 31 December 2026 on the huge instance (60,000 builds, 6,780 with
full logs), a daemon without packs against one with them, each on its own copy
of the database. Medians in milliseconds; every answer compared byte for byte.

| What                                  | Without packs | With packs    |
| ------------------------------------- | ------------- | ------------- |
| Log lines in the database             | 1,100 MB      | 48 MB         |
| `oore backup`                         | 8.3 s, 384 MB | 3.2 s, 146 MB |
| `/v1/builds/{id}/logs?tail=100`       | 63.7          | 5.5           |
| One step of a log, and a search in it | about 64      | 7.5           |
| Diagnosis                             | 117           | 21.5          |
| Failure hint                          | 59            | 18            |
| `/v1/builds/{id}/logs?limit=5000`     | 11.4          | 6.7           |
| Packing all 6,780 builds, once        |               | 166 s         |

A page of a running build's log is about 1 ms slower. A line that arrives for a
packed build unpacks it first, about 100 ms. The seeded logs have no step
markers, so the step and failure hint rows read emptier bodies than real builds
give. The database file shrinks only after `VACUUM`.
