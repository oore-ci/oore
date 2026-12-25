import { describe, expect, test } from 'bun:test'

import { compareOperations, specOperations } from './check-client-openapi'

const spec = {
  paths: {
    '/healthz': { get: {} },
    '/v1/builds/{build_id}': { get: {}, delete: {}, parameters: [] },
    '/v1/events': { get: {} },
  },
}

const client = [
  'DELETE /v1/builds/{build_id}',
  'GET /healthz',
  'GET /v1/events',
]
describe('check-client-openapi', () => {
  test('reads operations from the spec', () => {
    expect([...specOperations(spec)].sort()).toEqual([
      'DELETE /v1/builds/{build_id}',
      'GET /healthz',
      'GET /v1/builds/{build_id}',
      'GET /v1/events',
    ])
  })

  test('reports operations missing from either side', () => {
    expect(
      compareOperations(
        specOperations(spec),
        new Set([...client, 'POST /v1/removed']),
      ),
    ).toEqual({
      missing: ['GET /v1/builds/{build_id}'],
      extra: ['POST /v1/removed'],
    })
    expect(
      compareOperations(specOperations(spec), specOperations(spec)),
    ).toEqual({ missing: [], extra: [] })
  })
})
