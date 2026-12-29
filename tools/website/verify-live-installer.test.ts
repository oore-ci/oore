import { expect, test } from 'bun:test'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

test('production verification requires both staged scripts and tolerates propagation', () => {
  const dir = mkdtempSync(join(tmpdir(), 'oore-live-'))
  try {
    for (const name of ['install', 'uninstall', 'google-key', 'compose.yaml']) {
      writeFileSync(join(dir, name), name)
    }
    writeFileSync(join(dir, 'sleep'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
    writeFileSync(
      join(dir, 'curl'),
      `#!/bin/sh
while [ "$#" -gt 0 ]; do
  case "$1" in
    https://oore.build/install) file=install ;;
    https://oore.build/uninstall) file=uninstall ;;
    https://oore.build/google-key) file=google-key ;;
    https://oore.build/compose.yaml) file=compose.yaml ;;
    -o) shift; output="$1" ;;
  esac
  shift
done
if [ "$CASE" = outage ]; then exit 22; fi
if [ "$CASE" = delay ] && [ ! -e "$DIR/attempt" ]; then
  touch "$DIR/attempt"
  exit 22
fi
if [ "$CASE" = "$file" ]; then file=stale; fi
printf %s "$file" > "$output"
`,
      { mode: 0o755 },
    )
    const verify = (scenario: string) =>
      Bun.spawnSync(['bash', 'tools/verify-live-installer.sh', dir], {
        env: {
          ...process.env,
          PATH: dir + ':' + process.env.PATH,
          DIR: dir,
          CASE: scenario,
        },
      }).exitCode
    expect(verify('delay')).toBe(0)
    for (const scenario of [
      'install',
      'uninstall',
      'google-key',
      'compose.yaml',
      'outage',
    ]) {
      expect(verify(scenario)).toBe(1)
    }
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})
