import { readFile } from 'node:fs/promises'
import path from 'node:path'

const HTTP_METHODS = ['delete', 'get', 'head', 'patch', 'post', 'put'] as const

interface OpenApiDocument {
  paths?: Record<string, Record<string, unknown>>
}

export function specOperations(spec: OpenApiDocument) {
  return new Set(
    Object.entries(spec.paths ?? {}).flatMap(([route, operations]) =>
      HTTP_METHODS.filter((method) => method in operations).map(
        (method) => `${method.toUpperCase()} ${route}`,
      ),
    ),
  )
}

export function compareOperations(expected: Set<string>, actual: Set<string>) {
  return {
    missing: [...expected].filter((operation) => !actual.has(operation)).sort(),
    extra: [...actual].filter((operation) => !expected.has(operation)).sort(),
  }
}

async function main() {
  const [specPath, webDir = '../oore-web', mode] = process.argv.slice(2)
  if (!specPath) {
    throw new Error(
      'usage: bun tools/check-client-openapi.ts <openapi.json> [web-app-dir]',
    )
  }
  const spec = JSON.parse(await readFile(specPath, 'utf8')) as OpenApiDocument
  const clientDir = path.dirname(
    Bun.resolveSync('@oore/client/package.json', path.resolve(webDir)),
  )
  const { version } = JSON.parse(
    await readFile(path.join(clientDir, 'package.json'), 'utf8'),
  ) as { version: string }

  if (version.startsWith('0.0.0-preview.') !== (mode === '--preview')) {
    throw new Error(
      `Unexpected @oore/client ${version} for ${mode ?? 'release'} validation`,
    )
  }

  const bundledSpec = path.join(clientDir, 'openapi/openapi.json')
  const clientSpec = JSON.parse(await readFile(bundledSpec, 'utf8'))
  if (Bun.deepEquals(clientSpec, spec, true)) {
    console.log(`@oore/client ${version} matches ${specPath}.`)
    return
  }
  const { missing, extra } = compareOperations(
    specOperations(spec),
    specOperations(clientSpec),
  )
  fail(version, specPath, missing, extra)
}

function fail(
  version: string,
  specPath: string,
  missing: Array<string>,
  extra: Array<string>,
): never {
  const lines = [
    `@oore/client ${version} was generated from a different spec than ${specPath}.`,
    ...missing.map((operation) => `  missing from the client: ${operation}`),
    ...extra.map((operation) => `  only in the client: ${operation}`),
    'Publish @oore/client from the current spec (karyalabs/oore-client-js), then update karyalabs/oore-web and pin its commit in tools/web.commit.',
  ]
  console.error(lines.join('\n'))
  process.exit(1)
}

if (import.meta.main) await main()
