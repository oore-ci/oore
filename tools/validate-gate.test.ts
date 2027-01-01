import { describe, expect, test } from 'bun:test'
import { dirname, join, normalize } from 'node:path'

const root = join(import.meta.dir, '..')
const workflow = Bun.YAML.parse(
  await Bun.file(join(root, '.github/workflows/validate.yml')).text(),
) as {
  jobs: Record<
    string,
    {
      name?: string
      needs?: string | string[]
      outputs?: Record<string, string>
      steps?: { id?: string; run?: string; with?: { filters?: string } }[]
    }
  >
}
const { jobs } = workflow
const filters = Bun.YAML.parse(
  jobs.changes.steps?.find((step) => step.id === 'filter')?.with?.filters ?? '',
) as Record<string, string[]>
const gated = [jobs.required.needs ?? []].flat()

const startedBy = (file: string) =>
  Object.keys(filters).filter((name) =>
    filters[name].some((pattern) => new Bun.Glob(pattern).match(file)),
  )

/** Runs the gate's own script on the results of a made-up run. */
function gate(
  changed: string[],
  results: Record<string, string>,
  onPurpose = '',
) {
  const outputs = Object.fromEntries(
    Object.keys(filters).map((name) => [name, String(changed.includes(name))]),
  )
  const needs = Object.fromEntries(
    gated.map((job) => [
      job,
      {
        result: results[job] ?? (job === 'changes' ? 'success' : 'skipped'),
        outputs: job === 'changes' ? outputs : {},
      },
    ]),
  )
  const { exitCode, stdout } = Bun.spawnSync(
    ['bash', '-e', '-c', jobs.required.steps?.[0].run ?? ''],
    {
      env: {
        PATH: process.env.PATH,
        NEEDS: JSON.stringify(needs),
        SKIPPED_ON_PURPOSE: onPurpose,
      },
    },
  )
  return { passed: exitCode === 0, output: stdout.toString() }
}

describe('Required validation', () => {
  test('does not use its name on a draft, where it is skipped', () => {
    expect(jobs.required.name).toMatch(
      /draft && '(?!Required validation').+' \|\| 'Required validation' }}$/,
    )
  })

  test('waits for every other job', () => {
    expect([...gated, 'required'].sort()).toEqual(Object.keys(jobs).sort())
  })

  test('hands every filter to the jobs', () => {
    expect(Object.keys(jobs.changes.outputs ?? {}).sort()).toEqual(
      Object.keys(filters).sort(),
    )
  })

  test('passes when the jobs for the changed files passed', () => {
    expect(gate([], {}).passed).toBe(true)
    expect(
      gate(['rust'], { rust: 'success', whole_release: 'success' }).passed,
    ).toBe(true)
    expect(gate(['format'], { frontend: 'success' }).passed).toBe(true)
    expect(gate(['docs_pin'], { rust: 'success' }).passed).toBe(true)
  })

  test('fails on a job that failed, was cancelled or was wrongly skipped', () => {
    for (const result of ['failure', 'cancelled', 'skipped']) {
      const { passed, output } = gate(['rust'], {
        rust: 'success',
        whole_release: result,
      })
      expect(passed).toBe(false)
      expect(output).toContain('whole_release')
    }
    expect(gate(['format'], {}).passed).toBe(false)
    expect(gate(['docs_pin'], {}).passed).toBe(false)
    expect(gate([], { docs: 'failure' }).passed).toBe(false)
    expect(gate([], { changes: 'skipped' }).passed).toBe(false)
  })

  test('lets a push to alpha leave out the Rust jobs, not fail them', () => {
    const onPurpose = 'rust whole_release'
    expect(gate(['rust'], {}, onPurpose).passed).toBe(true)
    expect(gate(['rust'], { rust: 'failure' }, onPurpose).passed).toBe(false)
    expect(gate(['rust', 'tooling'], {}, onPurpose).passed).toBe(false)
  })
})

describe('the files that start a check', () => {
  const files = Bun.spawnSync(['git', 'ls-files'], { cwd: root })
    .stdout.toString()
    .trim()
    .split('\n')

  test('are all but these', () => {
    // Nothing reads them in a check. Think before adding one.
    const unchecked = files.filter(
      (file) =>
        startedBy(file).length === 0 &&
        !file.startsWith('shared/media/product/'),
    )
    expect(unchecked).toEqual(['.gitattributes', '.gitignore', 'LICENSE'])
  })

  test('include what the crates compile in from elsewhere', async () => {
    for (const file of files.filter((name) => name.endsWith('.rs'))) {
      const source = await Bun.file(join(root, file)).text()
      for (const [, path] of source.matchAll(
        /include_(?:str|bytes)!\(\s*"([^"]+)"/g,
      )) {
        const included = normalize(join(dirname(file), path))
        expect([included, startedBy(included)]).toEqual([
          included,
          expect.arrayContaining(['rust']),
        ])
      }
    }
  })
})
