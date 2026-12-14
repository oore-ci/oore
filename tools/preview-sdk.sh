#!/usr/bin/env bash
set -euo pipefail
sha="$(cat tools/client-js.commit)"
[[ "$sha" =~ ^[0-9a-f]{40}$ ]] || exit 1
source_dir="${CLIENT_JS_DIR:-../oore-client-js}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/package"
if ! git -C "$source_dir" cat-file -e "$sha^{commit}" 2>/dev/null; then
  source_dir="$tmp/source"
  git clone --quiet --no-checkout https://github.com/oore-ci/oore-client-js.git "$source_dir"
fi
git -C "$source_dir" archive "$sha" | tar -x -C "$tmp/package"
cp apps/docs/public/openapi.json "$tmp/package/openapi/openapi.json"
(
  cd "$tmp/package"
  bun install --frozen-lockfile
  bun run build
  bun run check:coverage
  bun run check:exports
  GENERATOR="$sha" bun -e '
    const pkg = await Bun.file("package.json").json()
    const spec = await Bun.file("openapi/openapi.json").text()
    const hash = new Bun.CryptoHasher("sha256").update(process.env.GENERATOR + spec).digest("hex")
    pkg.version = "0.0.0-preview.g" + hash.slice(0, 16)
    pkg.private = true
    delete pkg.publishConfig
    delete pkg.scripts
    await Bun.write("package.json", JSON.stringify(pkg, null, 2))
  '
)
COPYFILE_DISABLE=1 tar -czf "$tmp/client.tgz" -C "$tmp" package/{package.json,dist,openapi/openapi.json,LICENSE,README.md}
mkdir -p dist/sdk-preview
mv "$tmp/client.tgz" dist/sdk-preview/client.tgz
echo "Generated dist/sdk-preview/client.tgz using oore-client-js $sha"
