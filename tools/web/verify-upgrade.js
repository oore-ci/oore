// Exercise the same candidate installation as a web node after verification.
// The launcher reads its version from the installation, not the UI repository.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import {
  installUpdateCandidate,
  parseServeArgs,
  readInstalledMetadata,
} from './oore-web.js'

const [launcher, dist] = process.argv.slice(2)
const root = mkdtempSync(join(tmpdir(), 'oore-web-upgrade-'))
const installRoot = join(root, 'installed')
const binary = join(installRoot, 'bin/oore-web')
const candidate = join(root, 'candidate')
const version = '0.1.0-alpha.2'
const repo = 'oore-ci/oore.build'
const activeConfig = parseServeArgs([
  '--listen',
  '127.0.0.1:4173',
  '--backend-url',
  'http://127.0.0.1:8787',
])

try {
  for (const dir of [installRoot, candidate]) {
    mkdirSync(join(dir, 'bin'), { recursive: true })
    copyFileSync(launcher, join(dir, 'bin/oore-web'))
  }
  mkdirSync(join(installRoot, 'web-dist'))
  writeFileSync(join(installRoot, 'web-dist/index.html'), 'previous')
  writeFileSync(join(installRoot, 'web-dist/obsolete.js'), 'previous')
  writeFileSync(join(installRoot, 'VERSION'), '0.1.0-alpha.1\n')
  writeFileSync(join(installRoot, 'CHANNEL'), 'alpha\n')
  writeFileSync(join(installRoot, 'GITHUB_REPO'), repo + '\n')
  writeFileSync(join(candidate, 'VERSION'), version + '\n')

  const options = {
    installRoot,
    extractedBinary: join(candidate, 'bin/oore-web'),
    extractedVersion: join(candidate, 'VERSION'),
    extractedLicense: resolve('LICENSE'),
    extractedDist: resolve(dist),
    activeConfig,
    channel: 'alpha',
    repo,
    requireLicense: true,
  }
  const index = join(installRoot, 'web-dist/index.html')
  assert.throws(
    () =>
      installUpdateCandidate({ ...options, expectedVersion: '0.1.0-alpha.3' }),
    /VERSION does not match/,
  )
  assert.equal(readFileSync(index, 'utf8'), 'previous')

  installUpdateCandidate({ ...options, expectedVersion: version })
  assert.deepEqual(readInstalledMetadata(installRoot), {
    version,
    channel: 'alpha',
    github_repo: repo,
  })
  assert.equal(
    readFileSync(join(installRoot, 'VERSION'), 'utf8'),
    '0.1.0-alpha.1\n',
  )
  assert.equal(existsSync(join(installRoot, 'web-dist/obsolete.js')), false)
  assert.deepEqual(readFileSync(index), readFileSync(join(dist, 'index.html')))
  execFileSync(
    binary,
    [
      'validate-config',
      '--listen',
      activeConfig.listen,
      '--backend-url',
      activeConfig.backendUrl,
    ],
    {
      env: { PATH: process.env.PATH, HOME: root },
      timeout: 10000,
    },
  )
} finally {
  rmSync(root, { recursive: true, force: true })
}
