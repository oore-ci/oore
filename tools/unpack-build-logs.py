"""Stop oored first. Puts packed build logs back as rows, so a daemon from before migration 141 starts again.
Usage: python3 unpack-build-logs.py /path/to/oore.db"""
import gzip, sqlite3, struct, sys, uuid

db = sqlite3.connect(sys.argv[1], isolation_level=None)
db.execute("PRAGMA foreign_keys = ON")
db.execute("BEGIN IMMEDIATE")
lines = 0
for build, at, data in db.execute("SELECT build_id, created_at, data FROM build_log_packs ORDER BY build_id, first_sequence"):
    plain, i, rows = gzip.decompress(data), 1, []
    assert plain[0] == 1, "unknown pack format"
    while i < len(plain):
        sequence, stream, size = struct.unpack_from("<qBI", plain, i)
        rows.append((str(uuid.uuid4()), build, sequence, plain[i + 13 : i + 13 + size].decode(), ("stdout", "stderr")[stream], at))
        i += 13 + size
    db.executemany("INSERT INTO build_logs (id, build_id, sequence, content, stream, created_at) VALUES (?,?,?,?,?,?)", rows)
    lines += len(rows)
packed = db.execute("SELECT COALESCE(SUM(line_count), 0) FROM build_log_packs").fetchone()[0]
assert lines == packed, f"{lines} lines unpacked, {packed} expected"
db.execute("DROP TABLE build_log_packs")
db.execute("DELETE FROM _sqlx_migrations WHERE version = 141")
db.execute("COMMIT")
print(lines, "lines are rows again")
