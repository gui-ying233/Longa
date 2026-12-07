import { api, type Lyric } from './api'
import { button, el, errorText, message } from './ui'

const cached = new Map<string, Lyric[]>()
const pending = new Map<string, Promise<Lyric[]>>()

export function rememberLyrics(id: string, lines: Lyric[]): void {
  cached.delete(id)
  cached.set(id, lines)
  if (cached.size > 30) {
    const oldest = cached.keys().next().value
    if (oldest !== undefined) cached.delete(oldest)
  }
}

export function prefetchLyrics(id: string): Promise<Lyric[]> {
  const stored = cached.get(id)
  if (stored) return Promise.resolve(stored)
  const current = pending.get(id)
  if (current) return current
  const request = api<Lyric[]>('/lyrics/' + encodeURIComponent(id)).then(lines => {
    rememberLyrics(id, lines)
    return lines
  }).finally(() => pending.delete(id))
  pending.set(id, request)
  return request
}

export function lyricsView(
  track: string,
  position: number,
  signal: AbortSignal,
  seek: (time: number) => Promise<number | undefined>,
) {
  const viewport = el('div', 'lyrics')
  viewport.setAttribute('role', 'region')
  viewport.setAttribute('aria-label', '歌词')
  const motion = matchMedia('(prefers-reduced-motion: reduce)')
  const timed: { time: number; row: HTMLElement }[] = []
  let manualUntil = 0
  let active: HTMLElement | undefined
  let centered: HTMLElement | undefined

  function update(nextPosition: number, animate = true): void {
    position = nextPosition
    const row = timed.findLast(line => line.time <= position)?.row
    if (row !== active) {
      active?.removeAttribute('aria-current')
      active = row
      active?.setAttribute('aria-current', 'true')
    }
    const target = active || timed[0]?.row
    if (!target || target === centered || performance.now() < manualUntil || !viewport.isConnected) return
    centered = target
    const top = target.offsetTop - (viewport.clientHeight - target.offsetHeight) / 2
    viewport.scrollTo({ top, behavior: animate && !motion.matches ? 'smooth' : 'instant' })
  }

  function browse(): void {
    manualUntil = performance.now() + 5_000
    centered = undefined
  }

  for (const event of ['wheel', 'pointerdown', 'touchmove', 'focusin'] as const) {
    viewport.addEventListener(event, browse, { signal, passive: true })
  }
  viewport.addEventListener('keydown', event => {
    if (['ArrowUp', 'ArrowDown', 'PageUp', 'PageDown', 'Home', 'End', ' '].includes(event.key)) {
      browse()
    }
  }, { signal })

  function paint(lines: Lyric[]): void {
    if (signal.aborted) return
    if (lines.length === 0) {
      viewport.replaceChildren(message('暂无歌词'))
      return
    }
    const list = el('div', 'lyric-lines')
    for (const line of lines) {
      const time = line.time_ms
      const row = time === null ? el('p', 'lyric-line') : button('', 'lyric-line')
      const content = el('span', 'lyric-content')
      content.append(el('span', 'lyric-text', line.text))
      if (line.translation) content.append(el('span', 'translation', line.translation))
      row.append(content)
      if (time !== null) {
        timed.push({ time, row })
        row.addEventListener('click', () => {
          void seek(time).then(position => {
            if (position === undefined || signal.aborted) return
            manualUntil = 0
            centered = undefined
            update(position, false)
          })
        })
      }
      list.append(row)
    }
    viewport.tabIndex = 0
    viewport.replaceChildren(list)
    update(position, false)
    if (!viewport.isConnected) queueMicrotask(() => update(position, false))
  }

  async function load(): Promise<void> {
    viewport.setAttribute('aria-busy', 'true')
    viewport.replaceChildren()
    try {
      paint(await prefetchLyrics(track))
    } catch (error) {
      if (signal.aborted) return
      const retry = button('重试', 'text-button')
      retry.addEventListener('click', () => { void load() })
      viewport.append(message(errorText(error)), retry)
    } finally {
      viewport.removeAttribute('aria-busy')
    }
  }

  const lines = cached.get(track)
  if (lines) paint(lines)
  else void load()
  return { element: viewport, update }
}
