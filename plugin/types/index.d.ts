export type JobRow = {
  id: string
  chair: number | null
  agent: string
  status: string
  /** First line of the task, cut to 200 characters. */
  task: string
  /** Seconds since the job started (finished jobs: its duration). */
  elapsed: number
  /** Minutes, from `estimate` in the job; null when none. */
  estimate: number | null
  /** Last lines of the job's progress text, for the preview. */
  preview: string
}

declare module 'claude-code' {
  interface PluginState {
    'roomia-jobs': {
      jobs: Shaped<JobRow[]>
      selected: Shaped<string | null>
      error: Shaped<string | null>
    }
  }
}
