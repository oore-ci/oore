import { expect, test } from 'bun:test'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

test.each([
  ['web', 'oore-ci'],
  ['docs', 'oore-ci'],
  ['web', 'karyalabs'],
  ['docs', 'karyalabs'],
])(
  'only validated forward revisions advance the rolling %s pin PR in %s',
  (component, owner) => {
    const dir = mkdtempSync(join(tmpdir(), `${component}-sync-`))
    const pin = `tools/${component}.commit`
    const branch = `automation/oore-${component}`
    const first = 'a'.repeat(40)
    const second = 'b'.repeat(40)
    const third = 'c'.repeat(40)
    const run = (cmd: string[], env = {}, success = true) => {
      const r = Bun.spawnSync(cmd, {
        cwd: dir,
        env: { ...process.env, PATH: dir + ':' + process.env.PATH, ...env },
      })
      if ((r.exitCode === 0) !== success)
        throw new Error(r.stderr.toString() + r.stdout.toString())
      return r.stdout.toString().trim()
    }
    const git = (...args: string[]) => run(['git', ...args])
    const sync = (target: string, env = {}, success = true) => {
      git('checkout', '-q', '--detach', 'master')
      return run(
        ['bash', join(import.meta.dir, `sync-${component}-pin.sh`)],
        {
          TARGET: target,
          component,
          branch,
          GITHUB_REPOSITORY: `${owner}/oore`,
          DRY_RUN: 'false',
          ...env,
        },
        success,
      )
    }
    try {
      writeFileSync(
        join(dir, 'curl'),
        `#!/bin/bash
case "\${!#}" in
  */commits/main) echo "{\\"sha\\":\\"$TARGET\\"}" ;;
  */compare/*) echo "{\\"status\\":\\"\${STATUS:-ahead}\\"}" ;;
  */actions/*) echo '{"workflow_runs":[{"id":7,"head_sha":"'"$TARGET"'","head_repository":{"full_name":"${owner}/oore-${component}"},"head_branch":"main","event":"'\${EVENT:-push}'","conclusion":"'\${RESULT:-success}'"}]}' ;;
  *) exit 1 ;;
esac`,
        { mode: 0o755 },
      )
      writeFileSync(
        join(dir, 'gh'),
        `#!/bin/bash
case "$1 $2" in
  'pr list') if test -f calls; then jq -n --arg state "\${STATE:-OPEN}" --arg body "$(cat body)" '{number:123, state:$state, body:$body}'; else echo '{}'; fi ;;
  'pr create') [[ " $* " == *" --head $branch "* && " $* " == *"Update the $component pin"* ]] || exit 1; echo create >> calls; echo " to $TARGET." > body ;;
  'api --method') test "$4" = repos/${owner}/oore/pulls/123 || exit 1; echo update >> calls; echo " to $TARGET." > body ;;
  *) exit 1 ;;
esac`,
        { mode: 0o755 },
      )
      git('init', '-q', '-b', 'master')
      git('init', '-q', '--bare', 'remote')
      git('remote', 'add', 'origin', join(dir, 'remote'))
      run(['mkdir', 'tools'])
      writeFileSync(join(dir, pin), first + '\n')
      git('add', pin)
      git(
        '-c',
        'user.name=test',
        '-c',
        'user.email=test@example.org',
        'commit',
        '-qm',
        'base',
      )
      git('push', 'origin', 'master')
      sync(first)
      sync(second, { RESULT: 'failure' })
      sync(second, { RESULT: 'cancelled' })
      sync(second, { EVENT: 'pull_request' })
      if (component === 'docs') sync(second, { EVENT: 'workflow_dispatch' })
      sync(second, { STATUS: 'behind' }, false)
      sync(second, { DRY_RUN: 'true' })
      expect(git('ls-remote', 'origin', 'refs/heads/' + branch)).toBe('')
      sync(second)
      sync(second)
      sync(third)
      sync(third, { STATE: 'CLOSED' })
      expect(run(['cat', 'calls'])).toBe('create\nupdate')
      expect(git('show', 'origin/' + branch + ':' + pin)).toBe(third)
      expect(git('diff', '--name-only', 'master', 'origin/' + branch)).toBe(pin)
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  },
  30000,
)
