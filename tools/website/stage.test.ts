import { expect, test } from 'bun:test'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

test('website staging reserves routing and pins the installer to the core key', () => {
  const dist = mkdtempSync(join(tmpdir(), 'oore-website-'))
  const stage = () => Bun.spawnSync(['bash', 'tools/stage-website.sh', dist])
  const read = (name: string) => readFileSync(join(dist, name), 'utf8')
  try {
    writeFileSync(join(dist, 'index.html'), 'site')
    for (const name of [
      'install',
      'uninstall',
      'google-key',
      'compose.yaml',
      '_worker.js',
      '_redirects',
      '_routes.json',
      'install.html',
    ]) {
      writeFileSync(join(dist, name), 'reserved')
      expect(stage().exitCode).not.toBe(0)
      rmSync(join(dist, name))
    }
    expect(stage().exitCode).toBe(0)
    expect(read('index.html')).toBe('site')
    expect(read('install')).toContain(
      readFileSync('tools/release-signing-key.pub', 'utf8')
        .split(' ')[1]
        .trim(),
    )
    expect(read('install')).not.toContain('@OORE_RELEASE_SIGNING_PUBLIC_KEY@')
    expect(read('uninstall')).toBe(readFileSync('scripts/uninstall.sh', 'utf8'))
    expect(read('google-key')).toBe(
      readFileSync('scripts/google-key.sh', 'utf8'),
    )
    expect(read('compose.yaml')).toBe(
      readFileSync('docker/compose.yaml', 'utf8'),
    )
    for (const name of ['_worker.js', '_headers']) {
      expect(read(name)).toBe(readFileSync(join('tools/website', name), 'utf8'))
    }
  } finally {
    rmSync(dist, { recursive: true, force: true })
  }
})

test('publishing between releases keeps the live installer, and refuses a page in its place', async () => {
  const dist = mkdtempSync(join(tmpdir(), 'oore-website-'))
  let missing = ''
  const server = Bun.serve({
    port: 0,
    hostname: '127.0.0.1',
    fetch: (request) => {
      const name = new URL(request.url).pathname.slice(1)
      return new Response(
        name === missing ? '<!DOCTYPE html>' : `# live ${name}\n`,
      )
    },
  })
  const stage = () =>
    Bun.spawn(['bash', 'tools/stage-website.sh', dist, '--live-installer'], {
      env: {
        ...process.env,
        NO_PROXY: '127.0.0.1',
        no_proxy: '127.0.0.1',
        OORE_SITE_ORIGIN: `http://127.0.0.1:${server.port}`,
      },
    }).exited
  const names = ['install', 'uninstall', 'google-key', 'compose.yaml']
  try {
    writeFileSync(join(dist, 'index.html'), 'site')
    expect(await stage()).toBe(0)
    for (const name of names) {
      expect(readFileSync(join(dist, name), 'utf8')).toBe(`# live ${name}\n`)
      rmSync(join(dist, name))
    }
    rmSync(join(dist, '_worker.js'))
    rmSync(join(dist, '_headers'))
    missing = 'google-key'
    expect(await stage()).not.toBe(0)
  } finally {
    await server.stop(true)
    rmSync(dist, { recursive: true, force: true })
  }
})
