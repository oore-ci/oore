import assert from 'node:assert/strict'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { connect } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, beforeAll, test } from 'bun:test'

const MB = 1024 * 1024
const UPLOAD = '/v1/artifacts/local-upload/token'

let directory
let backend
let web
let url
const waiting = new Map()

function freePort() {
  const probe = Bun.serve({ port: 0, hostname: '127.0.0.1', fetch() {} })
  const { port } = probe
  probe.stop(true)
  return port
}

beforeAll(async () => {
  directory = mkdtempSync(join(tmpdir(), 'oore-web-limits-'))
  writeFileSync(join(directory, 'index.html'), '<!doctype html>')
  backend = Bun.serve({
    port: 0,
    hostname: '127.0.0.1',
    idleTimeout: 0,
    maxRequestBodySize: 1024 * MB,
    async fetch(request) {
      const { pathname } = new URL(request.url)
      if (pathname === '/v1/events') {
        return new Response(
          new ReadableStream({
            start: (controller) => controller.enqueue('data: first\n\n'),
          }),
          { headers: { 'content-type': 'text/event-stream' } },
        )
      }
      if (pathname.startsWith('/v1/wait')) {
        const arrived = waiting.get(pathname)
        const stopped = Promise.withResolvers()
        request.signal.addEventListener('abort', () => stopped.resolve())
        arrived.resolve({ signal: request.signal, stopped: stopped.promise })
        await stopped.promise
        return new Response('stopped')
      }
      let size = 0
      for await (const chunk of request.body ?? []) size += chunk.length
      return Response.json({ size })
    },
  })
  const env = { ...process.env, OORE_INSTALL_ROOT: directory }
  delete env.BUN_CONFIG_MAX_HTTP_REQUESTS
  const port = freePort()
  url = `http://127.0.0.1:${port}`
  web = Bun.spawn(
    [
      process.execPath,
      join(import.meta.dir, 'oore-web.js'),
      'serve',
      '--listen',
      `127.0.0.1:${port}`,
      '--backend-url',
      `http://127.0.0.1:${backend.port}`,
      '--dist-dir',
      directory,
    ],
    { env, stdout: 'pipe', stderr: 'ignore' },
  )
  // The server prints one line once it listens.
  await web.stdout.getReader().read()
})

afterAll(() => {
  web?.kill()
  backend?.stop(true)
  if (directory) rmSync(directory, { recursive: true, force: true })
})

// Sends the head of a request and leaves the connection open.
function open(head) {
  const { port } = new URL(url)
  const { promise, resolve, reject } = Promise.withResolvers()
  const socket = connect(Number(port), '127.0.0.1', () =>
    socket.write(`${head}\r\nHost: ci.example.com\r\n\r\n`),
  )
  socket.once('data', (data) => resolve(data.toString()))
  socket.once('error', reject)
  return { socket, answer: promise }
}

test('more than 256 open live pages leave room for other requests', async () => {
  const pages = Array.from({ length: 300 }, () =>
    open('GET /v1/events HTTP/1.1'),
  )
  try {
    for (const { answer } of pages) assert.match(await answer, / 200 /)
    const response = await fetch(`${url}/v1/builds`)
    assert.equal(response.status, 200)
  } finally {
    for (const { socket } of pages) socket.destroy()
  }
})

test('an artifact file over 128 MB reaches the daemon', async () => {
  const response = await fetch(url + UPLOAD, {
    method: 'PUT',
    body: new Uint8Array(129 * MB),
  })
  assert.equal(response.status, 200)
  assert.deepEqual(await response.json(), { size: 129 * MB })
})

test('bodies over the limit of their path are refused', async () => {
  for (const [path, size] of [
    [UPLOAD, 512 * MB + 1],
    ['/v1/builds', 128 * MB + 1],
    ['/', 128 * MB + 1],
    ['/v1/artifacts/local-uploads', 128 * MB + 1],
  ]) {
    const { socket, answer } = open(
      `PUT ${path} HTTP/1.1\r\nContent-Length: ${size}`,
    )
    assert.match(await answer, /^HTTP\/1.1 413 /, path)
    socket.destroy()
  }
})

test('the upload limit is the limit of the daemon', () => {
  const root = join(import.meta.dir, '..', '..')
  const daemon = readFileSync(
    join(root, 'crates/oored/src/artifacts.rs'),
    'utf8',
  )
  const server = readFileSync(join(import.meta.dir, 'oore-web.js'), 'utf8')
  const [, limit] = /MAX_LOCAL_UPLOAD_BYTES: usize = ([\d *]+);/.exec(daemon)
  assert.ok(server.includes(`const MAX_UPLOAD_BYTES = ${limit}\n`))
})

test('a browser that leaves stops only a read, not a change or a callback', async () => {
  const start = async (method, path) => {
    waiting.set(path, Promise.withResolvers())
    const { socket } = open(`${method} ${path} HTTP/1.1\r\nContent-Length: 0`)
    return { socket, ...(await waiting.get(path).promise) }
  }
  const change = await start('POST', '/v1/wait/change')
  const callback = await start('GET', '/v1/wait/github/callback')
  const read = await start('GET', '/v1/wait/read')
  for (const { socket } of [change, callback, read]) socket.destroy()
  await read.stopped
  assert.equal(change.signal.aborted, false)
  assert.equal(callback.signal.aborted, false)
})

test('the server keeps the process id that its service manager watches', async () => {
  web.kill('SIGTERM')
  assert.equal(await web.exited, 0)
  await assert.rejects(fetch(`${url}/__oore_web_healthz`))
})
