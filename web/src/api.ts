export type Theme = 'system' | 'light' | 'dark'
export type Quality = 'standard' | 'high' | 'lossless'
export type ProxyMode = 'off' | 'system' | 'custom'
export type Mode = 'order' | 'shuffle' | 'repeat_all' | 'repeat_one' | 'heart'
export type Status = 'paused' | 'buffering' | 'recovering' | 'playing' | 'restarting'
export type TrackKind = 'song' | 'episode'
export type Source = 'likes' | 'daily' | 'fm' | 'podcast' | 'playlist' | 'album' | 'artist'
export type ShortcutAction = 'toggle' | 'previous' | 'next' | 'volume_up' | 'volume_down' | 'desktop_lyrics' | 'like' | 'unlike'
export type ShortcutScope = 'global' | 'web'

export interface Shortcut {
  scope: ShortcutScope
  code: string
  ctrl: boolean
  alt: boolean
  shift: boolean
  meta: boolean
}

export type Shortcuts = Partial<Record<ShortcutAction, Shortcut>>

export interface Artist {
  id: string | null
  name: string
}

export interface DesktopStatus {
  desktop_lyrics: boolean
  auto_start: 'off' | 'on' | 'requires_approval' | 'unavailable'
  shortcut_error: string | null
}

export interface Track {
  id: string
  kind: TrackKind
  title: string
  artist: string
  artists: Artist[]
  album: string
  album_id: string | null
  duration_ms: number
  artwork: string | null
}

export interface Collection {
  id: string
  title: string
  detail: string
  artists: Artist[]
  artwork: string | null
}

export interface Playback {
  track: Track | null
  position_ms: number
  duration_ms: number
  preview: { start_ms: number; end_ms: number } | null
  status: Status
  mode: Mode
  volume: number
  muted: boolean
  liked: boolean
  likes_revision: number
  error: string | null
  source: Source | 'heart' | 'search' | null
  profile: Profile | null
}

export interface Profile {
  id: number
  name: string
}

export interface Settings {
  theme: Theme
  quality: Quality
  proxy: { mode: ProxyMode; address: string; username: string; on_demand: boolean }
  volume: number
  mode: Mode
  port: number
  http_origins: string[]
  shortcuts: Shortcuts
  desktop_lyrics: boolean
  open_web_on_start: boolean
  output_device: OutputDevice | null
  skip_unavailable: boolean
  skip_previews: boolean
}

export interface OutputDevice {
  id: string
  name: string
}

export interface Bootstrap {
  settings: Settings
  playback: Playback
  version: string
  lyrics: Lyric[] | null
}

export interface Lyric {
  time_ms: number | null
  text: string
  translation: string | null
}

export interface QrState {
  status: 'idle' | 'waiting' | 'scanned' | 'confirmed' | 'expired' | 'failed'
  image: string | null
  error: string | null
}

export interface ResultPage<T> {
  items: T[]
  next: number | null
  revision: number
  refreshing: boolean
  refresh_error: string | null
}

export type PlayerCommand =
  | { type: 'play'; source: Source; id?: string; track?: string; through?: number }
  | { type: 'play_search'; tracks: string[]; track: string }
  | { type: 'toggle' | 'next' | 'previous' | 'cycle_mode' | 'retry_feed' | 'toggle_mute' }
  | { type: 'seek'; position_ms: number }
  | { type: 'volume'; value: number }
  | { type: 'like'; track: string; like: boolean }

export class ApiError extends Error {
  constructor(public readonly status: number, message: string) {
    super(message)
  }
}

let token: string | null = null
const sessionKey = 'longa-session'

export async function pair(): Promise<boolean> {
  const meta = document.querySelector<HTMLMetaElement>('meta[name="longa-ticket"]')
  const ticket = meta?.content
  meta?.remove()
  if (!ticket || !/^[a-f0-9]{64}$/.test(ticket)) return false
  try {
    const previous = sessionStorage.getItem(sessionKey)
    if (previous && /^[a-f0-9]{64}$/.test(previous)) token = previous
  } catch {
    // A tab with storage disabled can still open a session.
  }
  const response = await request('/session', { ticket })
  const session = await response.json() as { token: string }
  token = session.token
  try { sessionStorage.setItem(sessionKey, token) } catch { /* Use the in-memory session. */ }
  return true
}

async function request(
  path: string, data?: object, signal?: AbortSignal, cache: RequestCache = 'no-store',
  priority?: RequestPriority,
): Promise<Response> {
  const headers = new Headers()
  if (token) headers.set('Authorization', 'Bearer ' + token)
  if (data) headers.set('Content-Type', 'application/json')
  if (priority === 'low') headers.set('X-Longa-Prefetch', '1')
  const response = await fetch('/api' + path, {
    method: data ? 'POST' : 'GET',
    body: data ? JSON.stringify(data) : undefined,
    headers,
    signal,
    cache,
    priority,
    credentials: 'omit',
  })
  if (!response.ok) {
    let detail = '操作失败，请重试'
    try {
      const body = await response.json() as { error?: string }
      if (body.error) detail = body.error
    } catch {
      // Non-JSON errors are still shown with the request status.
    }
    if (response.status === 401 && path !== '/session') {
      token = null
    }
    throw new ApiError(response.status, detail)
  }
  return response
}

export async function api<T>(path: string, data?: object, signal?: AbortSignal, priority?: RequestPriority): Promise<T> {
  return (await request(path, data, signal, 'no-store', priority)).json() as Promise<T>
}

export async function artworkFile(id: string, priority: RequestPriority, signal?: AbortSignal): Promise<Blob> {
  return (await request('/artwork/' + encodeURIComponent(id), undefined, signal, 'default', priority)).blob()
}

export function moveToPort(port: number): boolean {
  if (location.hostname !== '127.0.0.1' && location.hostname !== 'localhost') return false
  if (!Number.isInteger(port) || port < 1 || port > 65535 || port === Number(location.port || 80)) return false
  const address = new URL(location.href)
  address.hostname = '127.0.0.1'
  address.port = String(port)
  location.replace(address)
  return true
}

export async function watchPlayback(
  onState: (state: Playback) => void,
  onDesktopLyrics: (enabled: boolean) => void,
  signal: AbortSignal,
): Promise<void> {
  const local = location.hostname === '127.0.0.1' || location.hostname === 'localhost'
  const response = await request(local ? '/events?tab=1' : '/events', undefined, signal)
  if (!response.body) throw new Error('无法读取播放状态')
  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader()
  let buffer = ''
  try {
    for (;;) {
      const { done, value } = await reader.read()
      if (done) return
      buffer += value
      let end = buffer.indexOf('\n\n')
      while (end >= 0) {
        const event = buffer.slice(0, end)
        buffer = buffer.slice(end + 2)
        const lines = event.split('\n')
        const eventType = lines.find(line => line.startsWith('event:'))?.slice(6).trim()
        const data = lines.find(line => line.startsWith('data:'))?.slice(5)
        if (eventType === 'focus') window.focus()
        else if (eventType === 'port' && moveToPort(Number(data))) return
        else if (eventType === 'desktop-lyrics') onDesktopLyrics(data?.trim() === 'true')
        else if (!eventType && data) onState(JSON.parse(data) as Playback)
        end = buffer.indexOf('\n\n')
      }
    }
  } finally {
    reader.releaseLock()
  }
}
