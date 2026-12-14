#!/usr/bin/env bash
# Only the temporary copy gets a local dependency and a regenerated lockfile.
set -euo pipefail
core="$PWD"
web="$(cd "${WEB_DIR:-../oore-web}" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cp "${SDK_PREVIEW:-dist/sdk-preview/client.tgz}" "$tmp/client.tgz"
cp -R "$web"/{.oxlintrc.json,package.json,bun.lock,bunfig.toml,index.html,tsconfig.json,vite.config.ts,Makefile,budget.json,public,shared,tools} "$tmp/"
if [[ "$1" == dev ]]; then
  ln -s "$web/src" "$tmp/src"
else
  cp -R "$web/src" "$tmp/"
fi
(
  cd "$tmp"
  bun -e '
    const pkg = await Bun.file("package.json").json()
    pkg.dependencies["@oore/client"] = "file:./client.tgz"
    await Bun.write("package.json", JSON.stringify(pkg, null, 2))
  '
  bun install --ignore-scripts
  bun "$core/tools/check-client-openapi.ts" "$core/apps/docs/public/openapi.json" . --preview
  if [[ "$1" == dev ]]; then
    cat > preview.config.ts <<'CONFIG'
import config from './vite.config.ts'
export default {
  ...config,
  resolve: { ...config.resolve, preserveSymlinks: true },
  server: { ...config.server, fs: { allow: [process.cwd(), process.env.WEB_SRC] } },
}
CONFIG
    WEB_SRC="$web/src" bun run dev --config preview.config.ts
  else
    make test-web build-web
  fi
)
