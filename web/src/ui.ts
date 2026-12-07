import { file } from './api'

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
  next: 'M17 5v14M7 5l9 7-9 7z',
  previous: 'M7 5v14m10-14-9 7 9 7z',
  play: 'M7 5l12 7-12 7z',
  pause: 'M9 5v14m6-14v14',
  heart: 'M20.5 8.5c0 4-8.5 9.5-8.5 9.5s-8.5-5.5-8.5-9.5a4.25 4.25 0 0 1 8.5-.6 4.25 4.25 0 0 1 8.5.6Z',
  volume: 'M11 5 6 9H3v6h3l5 4zm4 4a4 4 0 0 1 0 6m2.5-8a7 7 0 0 1 0 10',
  mute: 'M11 5 6 9H3v6h3l5 4zm4 5 5 5m0-5-5 5',
  more: 'M5 12h.01m6.99 0h.01m6.99 0h.01',
  order: 'M4 6h15M4 12h15M4 18h10',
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
  if (kind === 'play') path.setAttribute('fill', 'currentColor')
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

const artwork = new Map<string, { pending: Promise<Blob>; size: number }>()
const maxArtworkBytes = 32 * 1024 * 1024
const maxArtworkEntries = 96
const attached = new WeakMap<HTMLElement, string | null>()

function loadArtwork(id: string): Promise<Blob> {
  const cached = artwork.get(id)
  if (cached) {
    artwork.delete(id)
    artwork.set(id, cached)
    return cached.pending
  }
  const entry = { pending: file('/artwork/' + encodeURIComponent(id)), size: 0 }
  artwork.set(id, entry)
  void entry.pending.then(blob => {
    entry.size = blob.size
    let bytes = 0
    for (const image of artwork.values()) bytes += image.size
    for (const [key, image] of artwork) {
      if (bytes <= maxArtworkBytes && artwork.size <= maxArtworkEntries) break
      if (!image.size) continue
      artwork.delete(key)
      bytes -= image.size
    }
  }, () => artwork.delete(id))
  return entry.pending
}

export function cover(frame: HTMLElement, id: string | null): void {
  if (attached.has(frame) && attached.get(frame) === id) return
  attached.set(frame, id)
  frame.replaceChildren()
  if (!id) return
  void loadArtwork(id).then(blob => {
    if (!frame.isConnected || attached.get(frame) !== id) return
    const image = el('img')
    image.alt = ''
    image.decoding = 'async'
    const url = URL.createObjectURL(blob)
    const release = () => URL.revokeObjectURL(url)
    image.addEventListener('load', release, { once: true })
    image.addEventListener('error', release, { once: true })
    image.src = url
    frame.replaceChildren(image)
  }, () => {
    if (attached.get(frame) === id) attached.delete(frame)
  })
}

export function listCovers(root: HTMLElement, signal: AbortSignal): typeof cover {
  if (!('IntersectionObserver' in window)) return cover
  const waiting = new Map<HTMLElement, string>()
  const observer = new IntersectionObserver(entries => {
    for (const entry of entries) {
      if (!entry.isIntersecting) continue
      const frame = entry.target as HTMLElement
      const id = waiting.get(frame)
      observer.unobserve(frame)
      waiting.delete(frame)
      if (id && frame.isConnected) cover(frame, id)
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
