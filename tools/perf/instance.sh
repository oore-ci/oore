#!/usr/bin/env bash
# instance.sh DIR office|huge [OORED]   (DIR must be new or empty)
# Makes DIR a runnable synthetic instance: an empty database from the daemon
# itself, then seeded rows. office = 25 apps and 3,000 builds; huge = 300 apps
# and 60,000 builds (about 2 GB). Not customer data.
set -euo pipefail
dir=$(mkdir -p "$1" && cd "$1" && pwd)
size=$2
oored=${3:-target/release/oored}
here=$(cd "$(dirname "$0")" && pwd)
case "$size" in
office) shape="25 3000 5" ;;
huge) shape="300 60000 170" ;;
*) echo "size must be office or huge" >&2; exit 2 ;;
esac
# It writes a database and an encryption key, so it takes only a folder of its own.
if [[ -n $(ls -A "$dir") ]]; then
  echo "$dir is not empty. Give a new or empty folder." >&2
  exit 2
fi
mkdir -p "$dir/base"
# The daemon makes the schema and the encryption key, then is stopped.
OORE_SETUP_STATE_FILE="$dir/base/oore.db" HOME="$dir/base" timeout 8 "$oored" run --listen 127.0.0.1:0 >/dev/null 2>&1 || true
# shellcheck disable=SC2086
python3 "$here/seed.py" "$dir/base/oore.db" "$dir/oore.db" $shape
mkdir -p "$dir/.local/share/oore/artifacts"
cp "$dir/base/.local/share/oore/encryption.key" "$dir/.local/share/oore/"
python3 "$here/seed_more.py" "$dir/oore.db" >/dev/null
rm -rf "$dir/base"
chmod -R go-rwx "$dir"
echo "Run it: OORE_SETUP_STATE_FILE=$dir/oore.db HOME=$dir $oored run --listen 127.0.0.1:PORT"
