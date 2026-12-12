import { artworkFile } from './api'

export function el<K extends keyof HTMLElementTagNameMap>(
  tag: K, className = '', text?: string,
): HTMLElementTagNameMap[K] {
  const element = document.createElement(tag)
  if (className) element.className = className
  if (text !== undefined) element.textContent = text
  return element
}

const paths = {
  chevron: 'm6 9 6 6 6-6',
  forward: 'm9 6 6 6-6 6',
  next: 'M5 5l10 7-10 7zM17 5h2v14h-2z',
  previous: 'M19 5 9 12l10 7zM5 5h2v14H5z',
  play: 'M6.5 4 20 12 6.5 20z',
  pause: 'M6.5 4.5H10v15H6.5zM14 4.5h3.5v15H14z',
  heart: 'M20.5 8.5c0 4-8.5 9.5-8.5 9.5s-8.5-5.5-8.5-9.5a4.25 4.25 0 0 1 8.5-.6 4.25 4.25 0 0 1 8.5.6Z',
  heartbeat: 'M20.5 8.5c0 4-8.5 9.5-8.5 9.5s-8.5-5.5-8.5-9.5a4.25 4.25 0 0 1 8.5-.6 4.25 4.25 0 0 1 8.5.6ZM7.5 11h2l1.2-2.3 2.2 4.8 1.3-2.5h2.3',
  volume: 'M11 5 6 9H3v6h3l5 4zm4 4a4 4 0 0 1 0 6m2.5-8a7 7 0 0 1 0 10',
  mute: 'M11 5 6 9H3v6h3l5 4zm4 5 5 5m0-5-5 5',
  more: 'M5 12h.01m6.99 0h.01m6.99 0h.01',
  order: 'M3.5 12h17m-6-6 6 6-6 6',
  shuffle: 'm17 4 3 3-3 3m0 4 3 3-3 3M4 7h2c5 0 6 10 12 10h2M4 17h2c5 0 6-10 12-10h2',
  repeat_all: 'm16 3 4 4-4 4M4 11V9a2 2 0 0 1 2-2h14m-12 6-4 4 4 4m12-8v2a2 2 0 0 1-2 2H4',
  repeat_one: 'm16 3 4 4-4 4M4 11V9a2 2 0 0 1 2-2h14m-12 6-4 4 4 4m12-8v2a2 2 0 0 1-2 2H4m7-5 1-1v4',
} as const

export type Glyph = keyof typeof paths

export function glyph(kind: Glyph): SVGSVGElement {
  const namespace = 'http://www.w3.org/2000/svg'
  const svg = document.createElementNS(namespace, 'svg')
  svg.classList.add('glyph')
  svg.setAttribute('viewBox', '0 0 24 24')
  svg.setAttribute('aria-hidden', 'true')
  svg.setAttribute('stroke-linecap', 'round')
  svg.setAttribute('stroke-linejoin', 'round')
  svg.setAttribute('stroke-width', kind === 'more' ? '2.9' : '1.65')
  const path = document.createElementNS(namespace, 'path')
  path.setAttribute('d', paths[kind])
  if (kind === 'play' || kind === 'pause' || kind === 'previous' || kind === 'next') {
    path.setAttribute('fill', 'currentColor')
    path.setAttribute('stroke', 'none')
  }
  svg.append(path)
  return svg
}

export function link(href: string, text: string, className = ''): HTMLAnchorElement {
  const anchor = el('a', className, text)
  anchor.href = href
  return anchor
}

export function button(text: string, className = 'action'): HTMLButtonElement {
  const control = el('button', className, text)
  control.type = 'button'
  return control
}

export function iconButton(icon: Glyph, label: string, className = ''): HTMLButtonElement {
  const control = button('', 'control ' + className)
  control.setAttribute('aria-label', label)
  control.append(glyph(icon))
  return control
}

export function message(text = ''): HTMLParagraphElement {
  const status = el('p', 'status', text)
  status.setAttribute('role', 'status')
  return status
}

export function errorText(error: unknown): string {
  return error instanceof Error ? error.message : '操作失败，请重试'
}

export function time(milliseconds: number): string {
  const seconds = Math.floor(milliseconds / 1000)
  const hours = Math.floor(seconds / 3600)
  const minutes = hours ? Math.floor(seconds / 60) % 60 : Math.floor(seconds / 60)
  const parts = [String(minutes).padStart(hours ? 2 : 1, '0'), String(seconds % 60).padStart(2, '0')]
  if (hours) parts.unshift(String(hours))
  return parts.join(':')
}

interface ArtworkEntry {
  pending: Promise<{ url: string; size: number }>
  url?: string
  size: number
  loading: number
  cached: boolean
  background?: AbortController
}

const artwork = new Map<string, ArtworkEntry>()
const maxArtworkBytes = 32 * 1024 * 1024
const maxArtworkEntries = 96
const attached = new WeakMap<HTMLElement, { id: string | null }>()

function loadArtwork(id: string, priority: RequestPriority): ArtworkEntry {
  const cached = artwork.get(id)
  if (cached) {
    artwork.delete(id)
    if (priority === 'low' || !cached.background || cached.url) {
      artwork.set(id, cached)
      return cached
    }
    cached.cached = false
    cached.background.abort()
  }
  const background = priority === 'low' ? new AbortController() : undefined
  const entry: ArtworkEntry = {
    pending: artworkFile(id, priority, background?.signal).then(blob => ({ url: URL.createObjectURL(blob), size: blob.size })),
    size: 0, loading: 0, cached: true, background,
  }
  artwork.set(id, entry)
  void entry.pending.then(value => {
    entry.url = value.url
    entry.size = value.size
    entry.background = undefined
    releaseArtwork(entry)
    let bytes = 0
    for (const image of artwork.values()) bytes += image.size
    for (const [key, image] of artwork) {
      if (bytes <= maxArtworkBytes && artwork.size <= maxArtworkEntries) break
      if (!image.size) continue
      artwork.delete(key)
      image.cached = false
      releaseArtwork(image)
      bytes -= image.size
    }
  }, () => { if (artwork.get(id) === entry) artwork.delete(id) })
  return entry
}

export function prefetchArtwork(items: { artwork: string | null }[], signal: AbortSignal): void {
  const ids = [...new Set(items.flatMap(item => item.artwork ? [item.artwork] : []))]
  let index = 0
  const next = async () => {
    while (!signal.aborted && index < ids.length) {
      const entry = loadArtwork(ids[index++]!, 'low')
      const abort = () => entry.background?.abort()
      signal.addEventListener('abort', abort, { once: true })
      await entry.pending.catch(() => undefined)
      signal.removeEventListener('abort', abort)
    }
  }
  for (let worker = 0; worker < 2 && worker < ids.length; worker++) void next()
}

function releaseArtwork(entry: ArtworkEntry): void {
  if (!entry.cached && !entry.loading && entry.url) {
    URL.revokeObjectURL(entry.url)
    entry.url = undefined
  }
}

export function cover(frame: HTMLElement, id: string | null, priority: RequestPriority = 'high'): void {
  if (attached.get(frame)?.id === id) return
  const request = { id }
  attached.set(frame, request)
  if (!id) {
    frame.replaceChildren()
    return
  }
  const entry = loadArtwork(id, priority)
  entry.loading++
  void entry.pending.then(async ({ url }) => {
    if (!frame.isConnected || attached.get(frame) !== request) return
    const image = el('img')
    image.alt = ''
    image.src = url
    await image.decode()
    if (!frame.isConnected || attached.get(frame) !== request) return
    const previous = frame.lastElementChild
    if (!previous) {
      frame.append(image)
      return
    }
    frame.replaceChildren(previous, image)
    const fade = image.getAnimations()[0]
    if (fade) await fade.finished.catch(() => undefined)
    previous.remove()
  }).catch(() => {
    if (attached.get(frame) === request) {
      frame.replaceChildren()
      attached.delete(frame)
    }
  }).finally(() => {
    entry.loading--
    releaseArtwork(entry)
  })
}

export function listCovers(root: HTMLElement, signal: AbortSignal): typeof cover {
  if (!('IntersectionObserver' in window)) return (frame, id) => cover(frame, id, 'auto')
  const waiting = new Map<HTMLElement, string>()
  const observer = new IntersectionObserver(entries => {
    for (const entry of entries) {
      if (!entry.isIntersecting) continue
      const frame = entry.target as HTMLElement
      const id = waiting.get(frame)
      observer.unobserve(frame)
      waiting.delete(frame)
      if (id && frame.isConnected) cover(frame, id, 'auto')
    }
  }, { root, rootMargin: '120px 0px' })
  signal.addEventListener('abort', () => { observer.disconnect(); waiting.clear() }, { once: true })

  let pruning = false
  return (frame, id) => {
    if (!id || signal.aborted) return
    waiting.set(frame, id)
    observer.observe(frame)
    if (pruning) return
    pruning = true
    queueMicrotask(() => {
      pruning = false
      for (const offscreen of waiting.keys()) {
        if (!offscreen.isConnected) {
          observer.unobserve(offscreen)
          waiting.delete(offscreen)
        }
      }
    })
  }
}

export function page(title: string, back?: { href: string; text: string }): HTMLElement {
  const pane = el('div', 'page')
  if (back) pane.append(link(back.href, '← ' + back.text, 'back'))
  const heading = el('h1', '', title)
  heading.tabIndex = -1
  pane.append(heading)
  return pane
}
