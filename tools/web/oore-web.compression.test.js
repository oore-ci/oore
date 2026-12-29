import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { gunzipSync, gzipSync } from 'node:zlib'
import { afterAll, beforeAll, test } from 'bun:test'
import { isLocalClient, proxyResponse } from './oore-web.js'

const TEXT = JSON.stringify({ builds: 'a build title '.repeat(500) })

function answer(
  headers = {},
  { path = '/v1/builds', status = 200, body = TEXT, ...request } = {},
) {
  return proxyResponse(
    new Request(`http://127.0.0.1${path}`, {
      ...request,
      headers: { 'accept-encoding': 'gzip, br', ...request.headers },
    }),
    path,
    new Response(body, {
      status,
      headers: { 'content-type': 'application/json', ...headers },
    }),
  )
}

test('an API answer is compressed without changing what it says', async () => {
  const response = answer({
    'content-length': String(TEXT.length),
    'cache-control': 'private, max-age=5',
    etag: '"v1"',
    vary: 'origin, access-control-request-method',
  })
  assert.equal(response.headers.get('content-encoding'), 'gzip')
  assert.equal(response.headers.get('content-length'), null)
  assert.equal(response.headers.get('content-type'), 'application/json')
  assert.equal(response.headers.get('cache-control'), 'private, max-age=5')
  assert.equal(response.headers.get('x-oore-web-proxy'), '1')
  assert.equal(response.headers.get('etag'), 'W/"v1"')
  assert.equal(
    response.headers.get('vary'),
    'origin, access-control-request-method, Accept-Encoding',
  )
  assert.equal(gunzipSync(await response.arrayBuffer()).toString(), TEXT)

  for (const type of [
    'application/json; charset=utf-8',
    'application/problem+json',
    'text/plain; charset=utf-8',
  ]) {
    assert.equal(
      answer({ 'content-type': type }).headers.get('content-encoding'),
      'gzip',
      type,
    )
  }
})

test('Vary and weak ETags are not repeated', () => {
  for (const vary of ['*', 'Accept-Encoding', 'origin, accept-encoding']) {
    assert.equal(answer({ vary }).headers.get('vary'), vary)
  }
  assert.equal(answer({ etag: 'W/"v1"' }).headers.get('etag'), 'W/"v1"')
})

test('a client that does not accept gzip gets the answer as it was', async () => {
  for (const encoding of ['identity', 'br', 'gzip;q=0']) {
    const response = answer(
      { etag: '"v1"' },
      { headers: { 'accept-encoding': encoding } },
    )
    assert.equal(response.headers.get('content-encoding'), null)
    assert.equal(response.headers.get('etag'), '"v1"')
    // A cache must still keep the two forms apart.
    assert.equal(response.headers.get('vary'), 'Accept-Encoding')
    assert.equal(await response.text(), TEXT)
  }
})

test('streams, files, partial, small and marked answers are not compressed', async () => {
  const untouched = {
    'event stream': [{ 'content-type': 'text/event-stream' }],
    'app package': [{ 'content-type': 'application/octet-stream' }],
    image: [{ 'content-type': 'image/png' }],
    'git checkout': [
      { 'content-type': 'application/x-git-upload-pack-result' },
    ],
    'range request': [{}, { headers: { range: 'bytes=0-99' } }],
    'partial answer': [{ 'content-range': 'bytes 0-9/99' }, { status: 206 }],
    'no-transform': [{ 'cache-control': 'no-cache, no-transform' }],
    'small answer': [{ 'content-length': '1023' }],
    'already encoded': [{ 'content-encoding': 'br' }],
    'error answer': [{}, { status: 404 }],
  }
  for (const [name, [headers, options]] of Object.entries(untouched)) {
    const response = answer(headers, options)
    assert.equal(
      response.headers.get('content-encoding'),
      headers['content-encoding'] ?? null,
      name,
    )
    assert.equal(response.headers.get('vary'), null, name)
    assert.equal(await response.text(), TEXT, name)
  }
  for (const options of [
    { method: 'HEAD', body: null },
    { status: 204, body: null },
    { status: 304, body: null },
  ]) {
    const response = answer({}, options)
    assert.equal(response.headers.get('content-encoding'), null)
    assert.equal(response.status, options.status ?? 200)
  }
})

test('answers that can hold a secret are not compressed', () => {
  for (const path of [
    '/install/latest/token',
    '/v1/api-tokens',
    '/v1/artifacts/a1/scoped-tokens',
    '/v1/artifacts/local-download/token',
    '/v1/auth/oidc/start',
    '/v1/auth/device/requests/ABCD',
    '/v1/device-registrations/d1',
    '/v1/mcp/oauth/requests/r1',
    '/v1/pipelines/p1/android-signing',
    '/v1/pipelines/p1/ios-signing',
    '/v1/pipelines/p1/latest-links',
    '/v1/projects/p1/secrets',
    '/v1/runners/r1/jobs/j1/publish',
    '/v1/secrets',
    '/v1/setup/summary',
  ]) {
    assert.equal(
      answer({}, { path }).headers.get('content-encoding'),
      null,
      path,
    )
  }
  // Tokens, codes and pairing results are handed out in answers to POST.
  assert.equal(
    answer(
      {},
      { path: '/v1/builds/b1/stream-token', method: 'POST' },
    ).headers.get('content-encoding'),
    null,
  )
  for (const path of [
    '/v1/builds/b1/logs',
    '/v1/projects/p1/artifacts',
    '/v1/runners',
    '/v1/public/setup-status',
  ]) {
    assert.equal(
      answer({}, { path }).headers.get('content-encoding'),
      'gzip',
      path,
    )
  }
})

test('only a client on this machine skips compression', async () => {
  const request = (url, headers) => new Request(url, { headers })
  const local = 'http://localhost:4173/v1/builds'
  assert.equal(isLocalClient(request(local), '127.0.0.1'), true)
  assert.equal(isLocalClient(request(local), '::ffff:127.0.0.1'), true)
  assert.equal(isLocalClient(request('http://[::1]:4173/v1/x'), '::1'), true)
  assert.equal(isLocalClient(request(local), '192.168.1.20'), false)
  assert.equal(isLocalClient(request(local), undefined), false)
  // A tunnel or reverse proxy on this machine serves people elsewhere.
  assert.equal(
    isLocalClient(request('http://ci.example.com/v1/builds'), '127.0.0.1'),
    false,
  )
  for (const header of ['forwarded', 'via', 'x-forwarded-for', 'x-real-ip']) {
    assert.equal(
      isLocalClient(request(local, { [header]: 'proxy' }), '127.0.0.1'),
      false,
      header,
    )
  }

  const response = proxyResponse(
    request(local, { 'accept-encoding': 'gzip' }),
    '/v1/builds',
    new Response(TEXT, { headers: { 'content-type': 'application/json' } }),
    { localClient: true },
  )
  assert.equal(response.headers.get('content-encoding'), null)
  assert.equal(response.headers.get('vary'), 'Accept-Encoding')
  assert.equal(await response.text(), TEXT)
})

// The rest runs the real server in front of a stub daemon.
const LINE = 'one line of a build log\n'
let directory
let backend
let cutBackend
let servers
let releaseStream
let abortedUpstream

function freePort() {
  const probe = Bun.serve({ port: 0, hostname: '127.0.0.1', fetch() {} })
  const { port } = probe
  probe.stop(true)
  return port
}

async function serve(backendPort) {
  const port = freePort()
  const child = Bun.spawn(
    [
      process.execPath,
      join(import.meta.dir, 'oore-web.js'),
      'serve',
      '--listen',
      `127.0.0.1:${port}`,
      '--backend-url',
      `http://127.0.0.1:${backendPort}`,
      '--dist-dir',
      directory,
    ],
    {
      env: { ...process.env, OORE_INSTALL_ROOT: directory },
      stdout: 'pipe',
      stderr: 'ignore',
    },
  )
  // The server prints one line once it listens.
  await child.stdout.getReader().read()
  return { child, url: `http://127.0.0.1:${port}` }
}

beforeAll(async () => {
  directory = mkdtempSync(join(tmpdir(), 'oore-api-compression-'))
  writeFileSync(join(directory, 'index.html'), '<!doctype html>')
  backend = Bun.serve({
    port: 0,
    hostname: '127.0.0.1',
    idleTimeout: 0,
    fetch(request) {
      const { pathname } = new URL(request.url)
      if (pathname === '/v1/events') {
        return new Response(
          new ReadableStream({
            async start(controller) {
              controller.enqueue('data: first\n\n')
              await new Promise((resolve) => (releaseStream = resolve))
              controller.enqueue('data: second\n\n')
              controller.close()
            },
          }),
          { headers: { 'content-type': 'text/event-stream' } },
        )
      }
      if (pathname === '/v1/builds/endless/logs') {
        return new Response(
          new ReadableStream({
            async pull(controller) {
              controller.enqueue(
                crypto.getRandomValues(new Uint8Array(32768)).toHex(),
              )
              await Bun.sleep(1)
            },
            cancel: () => abortedUpstream.resolve(),
          }),
          { headers: { 'content-type': 'text/plain' } },
        )
      }
      if (pathname === '/install/download/token') {
        const range = request.headers.get('range')
        const resumed =
          range === 'bytes=4-' && request.headers.get('if-range') === '"v1"'
        return new Response(resumed ? '456789' : '0123456789', {
          status: resumed ? 206 : 200,
          headers: {
            'content-type': 'application/octet-stream',
            'accept-ranges': 'bytes',
            etag: '"v1"',
            ...(resumed && { 'content-range': 'bytes 4-9/10' }),
          },
        })
      }
      if (pathname === '/v1/encoded') {
        const accepted = request.headers.get('accept-encoding') || ''
        const encode = accepted.includes('gzip')
        return new Response(encode ? gzipSync(TEXT) : TEXT, {
          headers: {
            'content-type': 'application/json',
            ...(encode && { 'content-encoding': 'gzip' }),
          },
        })
      }
      return new Response(LINE.repeat(1000), {
        headers: { 'content-type': 'text/plain' },
      })
    },
  })
  // Promises a long answer and hangs up half way.
  cutBackend = createServer((socket) => {
    socket.on('error', () => {})
    socket.once('data', () => {
      socket.write(
        'HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 900000\r\n\r\n',
      )
      socket.write(LINE.repeat(10000), () => socket.destroy())
    })
  })
  await new Promise((resolve) => cutBackend.listen(0, '127.0.0.1', resolve))
  servers = await Promise.all([
    serve(backend.port),
    serve(cutBackend.address().port),
  ])
})

afterAll(() => {
  for (const server of servers ?? []) server.child.kill()
  backend?.stop(true)
  cutBackend?.close()
  rmSync(directory, { recursive: true, force: true })
})

// The forwarding header makes this loopback client count as a remote one.
const gzip = {
  headers: { 'accept-encoding': 'gzip', 'x-forwarded-for': '203.0.113.7' },
}

test('the web server compresses a log and leaves an event stream open', async () => {
  const log = await fetch(`${servers[0].url}/v1/builds/b1/logs`, gzip)
  assert.equal(log.headers.get('content-encoding'), 'gzip')
  assert.equal(await log.text(), LINE.repeat(1000))

  const events = await fetch(`${servers[0].url}/v1/events`, gzip)
  assert.equal(events.headers.get('content-encoding'), null)
  const reader = events.body.pipeThrough(new TextDecoderStream()).getReader()
  // The daemon holds the second event back, so a buffered stream would hang.
  assert.equal((await reader.read()).value, 'data: first\n\n')
  releaseStream()
  assert.equal((await reader.read()).value, 'data: second\n\n')
  assert.equal((await reader.read()).done, true)
})

test('an answer the daemon already compressed passes through as it is', async () => {
  const url = `${servers[0].url}/v1/encoded`
  assert.equal(await (await fetch(url, gzip)).text(), TEXT)
  const plain = await fetch(url, {
    headers: { 'accept-encoding': 'identity' },
  })
  assert.equal(plain.headers.get('content-encoding'), null)
  assert.equal(await plain.text(), TEXT)
})

test('a cut download resumes through the web server', async () => {
  const url = `${servers[0].url}/install/download/token`
  const full = await fetch(url, gzip)
  assert.equal(full.headers.get('accept-ranges'), 'bytes')
  assert.equal(full.headers.get('etag'), '"v1"')
  assert.equal(await full.text(), '0123456789')
  const rest = await fetch(url, {
    headers: { ...gzip.headers, range: 'bytes=4-', 'if-range': '"v1"' },
  })
  assert.equal(rest.status, 206)
  assert.equal(rest.headers.get('content-range'), 'bytes 4-9/10')
  assert.equal(rest.headers.get('etag'), '"v1"')
  assert.equal(rest.headers.get('content-encoding'), null)
  assert.equal(await rest.text(), '456789')
})

test('an answer cut short by the daemon does not look complete', async () => {
  await assert.rejects(async () => {
    const response = await fetch(`${servers[1].url}/v1/builds/b1/logs`, gzip)
    await response.arrayBuffer()
  })
})

test('the daemon stops sending when the client leaves', async () => {
  abortedUpstream = Promise.withResolvers()
  const abort = new AbortController()
  const response = await fetch(`${servers[0].url}/v1/builds/endless/logs`, {
    ...gzip,
    signal: abort.signal,
  })
  assert.equal(response.headers.get('content-encoding'), 'gzip')
  await response.body.getReader().read()
  abort.abort()
  await abortedUpstream.promise
})
