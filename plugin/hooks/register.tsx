import { atom, read, update } from 'claude-code'
import type { Register } from 'claude-code'

import type { JobRow } from '../types'

const PANE = 'roomia-jobs'
const POLL_MS = 2000 // refresh rate: one `roomia jobs --json` per period
const BAR = 12 // cells of the progress bar
const ORANGE = '#ff9500'
const BLUE = '#4a9eff'
const GREEN = '#3fb950'
const RED = '#f85149'

// Change a tag when the fields of its value change: an older value is then
// read as the initial one (the state outlives a reload).
const jobs = atom({ plugin: 'roomia-jobs', key: 'jobs' } as const, [], {
  shape: 'jobs-1',
})
const selected = atom(
  { plugin: 'roomia-jobs', key: 'selected' } as const,
  null,
  { shape: 'selected-1' },
)
const failure = atom({ plugin: 'roomia-jobs', key: 'error' } as const, null, {
  shape: 'error-1',
})

const PENDING = ['queued', 'running', 'handoff']

// Same mapping as `roomia statusline` (text form): the adapter name leads the
// agent name (`claude2`, `codex`), a number follows for a second instance.
const ICONS: Record<string, string> = {
  codex: 'cx',
  claude: 'cl',
  agy: 'gm',
  opencode: 'oc',
  copilot: 'cp',
  local: 'll',
}
function icon(agent: string): string {
  const name = Object.keys(ICONS).find(n => agent.startsWith(n))
  if (!name) return '?'
  const number = agent.slice(name.length)
  return ICONS[name] + (number && number !== '1' ? number : '')
}

function clock(seconds: number): string {
  const s = Math.max(0, Math.round(seconds))
  return s >= 60
    ? `${Math.floor(s / 60)}m${String(s % 60).padStart(2, '0')}`
    : `${s}s`
}

function color(job: JobRow): string {
  if (job.status === 'done') return GREEN
  if (PENDING.includes(job.status)) {
    return job.estimate !== null && job.elapsed > job.estimate * 60
      ? ORANGE
      : BLUE
  }
  return RED
}

function bar(job: JobRow): string {
  const fraction =
    job.estimate && job.estimate > 0
      ? Math.min(1, job.elapsed / (job.estimate * 60))
      : 0
  const filled = Math.round(fraction * BAR)
  return '█'.repeat(filled) + '░'.repeat(BAR - filled)
}

function parse(stdout: string): JobRow[] {
  const list = JSON.parse(stdout).jobs as Record<string, any>[]
  return list.map(job => {
    const text: string = job.progress?.text ?? ''
    const lines = text.split('\n').filter(line => line.trim())
    const preview = [job.error ? `error: ${job.error}` : '', ...lines.slice(-3)]
      .filter(Boolean)
      .join('\n')
      .slice(-400)
    return {
      id: String(job.id),
      chair: typeof job.chair === 'number' ? job.chair : null,
      agent: String(job.agent ?? ''),
      status: String(job.status ?? ''),
      task: String(job.task ?? '').split('\n')[0].slice(0, 200),
      elapsed: Number(job.elapsed ?? 0),
      estimate: typeof job.estimate === 'number' ? job.estimate : null,
      preview,
    }
  })
}

export const register: Register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({
      name: 'roomia-jobs',
      description: 'Show the Roomia room jobs in a pane',
    })
    void $.ui.open({ id: PANE, title: 'Room jobs' })

    const tick = async () => {
      try {
        // Runs in the session's folder; `roomia` finds the room from there.
        const run = await $.process.run(['roomia', 'jobs', '--json'], {
          timeoutMs: 10000,
        })
        if (run.exitCode !== 0) {
          throw new Error(run.stderr.trim() || 'roomia failed')
        }
        const fresh = parse(run.stdout)
        const before = (await read($, jobs)) as JobRow[]
        for (const job of fresh) {
          const was = before.find(old => old.id === job.id)
          // Only a job seen pending that is now over: no toast for old ones
          // on the first poll or after a reload (the previous list is kept).
          if (
            was &&
            PENDING.includes(was.status) &&
            !PENDING.includes(job.status)
          ) {
            const label = job.chair ? `chair ${job.chair}` : job.id
            $.ui.toast(
              `${icon(job.agent)} ${label} ${job.status}: ${job.task.slice(0, 60)}`,
            )
          }
        }
        await update($, jobs, () => fresh)
        await update($, failure, () => null)
        const running = fresh.filter(j => j.status === 'running').length
        const queued = fresh.filter(j => j.status === 'queued').length
        $.ui.status(
          running + queued
            ? `roomia: ${running} running, ${queued} queued`
            : undefined,
        )
      } catch (error) {
        await update($, failure, () => String(error).slice(0, 200))
      }
    }
    void tick()
    $.clock.every(POLL_MS, () => void tick())

    return next(e)
  })

  on('command.run', { command: 'roomia-jobs' }, async $ => {
    await $.ui.open({ id: PANE, title: 'Room jobs' })
    return { text: 'Room jobs pane opened.' }
  })

  on('ui.render', { component: 'Pane', requestId: PANE }, async ($, e) => {
    const { Box, Text, Button } = $.ui.resolve(e)
    const list = (await read($, jobs)) as JobRow[]
    const pick = await read($, selected)
    const error = await read($, failure)
    const width = Math.max(20, e.props.bodyColumns)
    const room = Math.max(1, Math.floor(((e.viewport?.rows ?? 24) - 3) / 3))

    return (
      <Box flexDirection="column">
        {error && <Text color={RED}>roomia: {error}</Text>}
        {!error && list.length === 0 && (
          <Text dimColor>No jobs in this room.</Text>
        )}
        {list.slice(0, room).map(job => {
          const tint = color(job)
          const head = `${icon(job.agent)} ${job.chair ? `c${job.chair}` : job.id} `
          const task = job.task.slice(0, Math.max(5, width - head.length - 4))
          const total = job.estimate ? `/${job.estimate}m` : ''
          return (
            <Box key={`row-${job.id}`} flexDirection="column" marginBottom={1}>
              <Button
                key={job.id}
                onPress={() =>
                  update($, selected, now => (now === job.id ? null : job.id))
                }
              >
                <Text color={tint}>{head}</Text>
                <Text>{task}</Text>
              </Button>
              <Text color={tint}>
                {bar(job)} {clock(job.elapsed)}
                {total} {job.status}
              </Text>
              {pick === job.id ? (
                <Text dimColor>{job.preview || 'no output yet'}</Text>
              ) : (
                <Box display="none" hover={{ display: 'flex' }}>
                  <Text dimColor>{job.preview || 'no output yet'}</Text>
                </Box>
              )}
            </Box>
          )
        })}
      </Box>
    )
  })
}
