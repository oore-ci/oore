import { spawn } from 'node:child_process'

// Make, Cargo and Vite can each start children. Stop both process groups
// when one command exits or the developer interrupts the combined session.
const commands = ['run-daemon', 'dev-web'].map((target) =>
  spawn('make', [target], { detached: true, stdio: 'inherit' }),
)
let stopping = false
function stop() {
  if (stopping) return
  stopping = true
  for (const command of commands) {
    if (
      !command.pid ||
      command.exitCode !== null ||
      command.signalCode !== null
    )
      continue
    try {
      process.kill(-command.pid, 'SIGTERM')
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'ESRCH') throw error
    }
  }
}
process.once('SIGINT', stop)
process.once('SIGTERM', stop)
for (const command of commands) {
  command.once('exit', (code) => {
    if (!stopping && code) process.exitCode = code
    stop()
  })
}
