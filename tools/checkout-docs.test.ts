import { expect, test } from 'bun:test'
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

test('docs checkout honors an older pin and refuses invalid pins or an existing destination', () => {
  const root = mkdtempSync(join(tmpdir(), 'oore-docs-'))
  const origin = join(root, 'origin')
  const pin = join(root, 'tools/docs.commit')
  const script = join(import.meta.dir, 'checkout-docs.sh')
  const run = (cmd: string[], success = true) => {
    const result = Bun.spawnSync(cmd, {
      cwd: root,
      env: {
        ...process.env,
        GIT_ALLOW_PROTOCOL: 'file',
        GIT_CONFIG_COUNT: '1',
        GIT_CONFIG_KEY_0: `url.file://${origin}.insteadOf`,
        GIT_CONFIG_VALUE_0: 'https://github.com/karyalabs/oore-docs.git',
      },
    })
    if (success && result.exitCode) throw new Error(result.stderr.toString())
    expect(result.exitCode === 0).toBe(success)
    return result.stdout.toString().trim()
  }
  try {
    mkdirSync(join(root, 'tools'))
    run(['git', 'init', '-q', '-b', 'main', origin])
    const commit = (version: string) => {
      writeFileSync(join(origin, 'version'), version)
      run(['git', '-C', origin, 'add', 'version'])
      run([
        'git',
        '-C',
        origin,
        '-c',
        'user.name=test',
        '-c',
        'user.email=test@example.org',
        'commit',
        '-qm',
        version,
      ])
      return run(['git', '-C', origin, 'rev-parse', 'HEAD'])
    }
    const first = commit('pinned')
    const latest = commit('newer')
    writeFileSync(pin, 'main\n')
    run(['bash', script, 'docs'], false)
    writeFileSync(pin, first + '\n')
    run(['bash', script, 'docs'])
    expect(readFileSync(join(root, 'docs/version'), 'utf8')).toBe('pinned')
    writeFileSync(pin, latest + '\n')
    run(['bash', script, 'docs'], false)
    expect(run(['git', '-C', 'docs', 'rev-parse', 'HEAD'])).toBe(first)
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
}, 30000)
