import './style.css'
import {
  api, ApiError, pair, watchPlayback,
  type Bootstrap, type Collection, type Mode, type Playback,
  type PlayerCommand, type Profile, type ResultPage, type Settings, type Source, type Track,
} from './api'
import { accountPage, settingsPage } from './settings'
import { shortcutFor } from './shortcuts'
import { lyricsView, prefetchLyrics, rememberLyrics } from './lyrics'
import { button, cover, el, errorText, glyph, iconButton, link, listCovers, message, page, time, type Glyph } from './ui'

const main = document.querySelector<HTMLElement>('#view')!
const header = document.querySelector<HTMLElement>('.top')!
const footer = document.querySelector<HTMLElement>('.transport')!
const motion = matchMedia('(prefers-reduced-motion: reduce)')
const top = el('div', 'frame top-inner')
const switchView = link('/library', '', 'switch-view')
const mark = el('span', 'wordmark', '𝆷')
mark.setAttribute('aria-hidden', 'true')
const label = el('span', 'switch-label', '曲库')
switchView.append(mark, label, glyph('chevron'))
const more = link('/settings', '', 'control')
more.setAttribute('aria-label', '设置')
more.append(glyph('more'))
top.append(switchView, more)
header.append(top)

const strip = el('div', 'frame transport-inner')
const notice = el('p', 'transport-status')
const noticeText = el('span')
const retry = button('重试', 'text-button')
notice.append(noticeText, retry)
notice.setAttribute('role', 'status')
const seekRow = el('div', 'seek-row')
const elapsed = el('time', '', '0:00')
const duration = el('time', '', '0:00')
const seek = range('播放进度', 1, 1000)
seekRow.append(elapsed, seek, duration)

const controls = el('div', 'controls')
const now = el('div', 'now')
const identity = link('/', '', 'identity')
const albumThumb = el('span', 'thumb')
const identityText = el('span', 'identity-text')
const nowTitle = el('span', 'now-title', '未选择曲目')
const nowArtist = el('span', 'now-artist')
identityText.append(nowTitle, nowArtist)
identity.append(albumThumb, identityText)
const heart = iconButton('heart', '喜欢', 'like')
now.append(identity, heart)

const transport = el('div', 'main-controls')
const modes: Record<Mode, string> = {
  order: '顺序', shuffle: '随机', repeat_all: '列表循环', repeat_one: '单曲循环', heart: '心动',
}
const mode = iconButton('order', '播放模式，顺序', 'mode')
mode.title = modes.order
const previous = iconButton('previous', '上一首')
const toggle = iconButton('play', '播放', 'play')
const next = iconButton('next', '下一首')
transport.append(mode, previous, toggle, next)
const loudness = el('div', 'volume')
const mute = iconButton('volume', '静音')
const volume = range('音量', 100, 1)
loudness.append(mute, volume)
controls.append(now, transport, loudness)
strip.append(notice, seekRow, controls)
footer.append(strip)

let playback: Playback = {
  profile: null, track: null, status: 'paused', position_ms: 0, duration_ms: 0,
  preview: null, volume: .7, muted: false, mode: 'order', liked: false, error: null, source: null,
}
let settings: Settings
let version = ''
let paired = false
let route = location.pathname
let lastMusic = '/'
let beforeLibrary = '/'
let scope = new AbortController()
let subscription = new AbortController()
let transition: ViewTransition | undefined
let navigation = 0
let renderedTrack: string | undefined
let prefetchedTrack: string | undefined
let displayedMode: Mode | undefined
let displayedPlay: boolean | undefined
let displayedMute: boolean | undefined
let noticeOverride = ''
let pendingSeek = false
let volumeTimer: number | undefined
let volumeDraft: number | undefined
let sendingVolume = false
let currentPlaybackView: ((state: Playback) => void) | undefined
let currentListView: ((state: Playback) => void) | undefined
let refreshList: (() => void) | undefined

function range(name: string, max: number, step: number): HTMLInputElement {
  const slider = el('input')
  slider.type = 'range'
  slider.min = '0'
  slider.max = String(max)
  slider.step = String(step)
  slider.value = '0'
  slider.setAttribute('aria-label', name)
  return slider
}

function markStatus(): void {
  const transient = playback.status === 'recovering' ? '正在恢复播放…'
    : playback.status === 'restarting' ? '正在重启后台…' : ''
  const text = noticeOverride || playback.error || transient
  if (noticeText.textContent !== text) noticeText.textContent = text
  retry.hidden = !playback.error || !(playback.mode === 'heart' || playback.source === 'fm')
}

function changeIcon(control: HTMLButtonElement, icon: Glyph, animate: boolean): void {
  const next = glyph(icon)
  next.classList.toggle('changed', animate)
  control.replaceChildren(next)
}

function update(state: Playback): void {
  const wasLoggedIn = playback.profile?.id
  playback = state
  const track = state.track
  const lyricId = paired && track?.kind === 'song' ? track.id : undefined
  if (lyricId !== prefetchedTrack) {
    prefetchedTrack = lyricId
    if (lyricId) void prefetchLyrics(lyricId).catch(() => undefined)
  }
  const enabled = paired && !!track
  const playing = state.status !== 'paused'
  nowTitle.textContent = track?.title || '未选择曲目'
  nowArtist.textContent = [state.preview && '试听', track?.artist].filter(Boolean).join(' · ')
  cover(albumThumb, track?.artwork || null)
  identity.setAttribute('aria-label', track ? '正在播放，' + track.title : '正在播放')
  heart.classList.toggle('liked', state.liked)
  heart.setAttribute('aria-label', state.liked ? '取消喜欢' : '喜欢')
  heart.setAttribute('aria-pressed', String(state.liked))
  heart.disabled = !enabled || track?.kind !== 'song'
  previous.disabled = !enabled
  next.disabled = !enabled
  toggle.disabled = !enabled
  mode.disabled = !paired
  mute.disabled = !paired
  volume.disabled = !paired
  const start = state.preview?.start_ms ?? 0
  const end = state.preview?.end_ms ?? state.duration_ms
  seek.disabled = !enabled || end <= start
  seek.min = String(start)
  seek.max = String(Math.max(start + 1, end))
  seek.setAttribute('aria-label', state.preview ? '试听进度' : '播放进度')
  duration.textContent = time(end - start)
  if (!pendingSeek) seek.value = String(state.position_ms)
  updateSeekTime()
  if (volumeDraft === undefined) volume.value = String(Math.round(state.volume * 100))
  volume.setAttribute('aria-valuetext', volume.value + '%')
  if (displayedMute !== state.muted) {
    mute.setAttribute('aria-label', state.muted ? '取消静音' : '静音')
    mute.setAttribute('aria-pressed', String(state.muted))
    changeIcon(mute, state.muted ? 'mute' : 'volume', displayedMute !== undefined)
    displayedMute = state.muted
  }
  if (displayedMode !== state.mode) {
    const text = modes[state.mode]
    mode.title = text
    mode.setAttribute('aria-label', '播放模式，' + text + '，按下切换')
    changeIcon(mode, state.mode, displayedMode !== undefined)
    displayedMode = state.mode
  }
  toggle.setAttribute('aria-label', (playing ? '暂停' : '播放') + (state.preview ? '试听' : ''))
  if (displayedPlay !== playing) {
    changeIcon(toggle, playing ? 'pause' : 'play', displayedPlay !== undefined)
    displayedPlay = playing
  }
  markStatus()
  if (paired && route === '/' && (renderedTrack !== trackKey(track) || (!track && wasLoggedIn !== state.profile?.id))) {
    render()
  } else {
    currentPlaybackView?.(state)
  }
  currentListView?.(state)
}

function trackKey(track: Track | null): string {
  return track ? track.kind + ':' + track.id : ''
}

async function control(command: PlayerCommand, errorTarget?: HTMLElement): Promise<boolean> {
  noticeOverride = ''
  markStatus()
  try {
    const result = await api<Playback | { liked: boolean }>('/player', command)
    if ('status' in result) {
      update(result)
    } else {
      update({ ...playback, liked: result.liked })
      if (route === '/likes') refreshList?.()
    }
    return true
  } catch (error) {
    const text = errorText(error)
    if (errorTarget) {
      errorTarget.textContent = text
    } else {
      noticeOverride = text
      markStatus()
    }
    return false
  }
}

mode.addEventListener('click', () => { void control({ type: 'cycle_mode' }) })
mute.addEventListener('click', () => { void control({ type: 'toggle_mute' }) })
previous.addEventListener('click', () => { void control({ type: 'previous' }) })
toggle.addEventListener('click', () => { void control({ type: 'toggle' }) })
next.addEventListener('click', () => { void control({ type: 'next' }) })
retry.addEventListener('click', () => { void control({ type: 'retry_feed' }) })
heart.addEventListener('click', () => {
  if (!playback.track) return
  heart.disabled = true
  const track = playback.track.id
  void control({ type: 'like', track, like: !playback.liked }).finally(() => {
    heart.disabled = !paired || playback.track?.kind !== 'song'
  })
})
function updateSeekTime(): void {
  const current = time(Number(seek.value) - Number(seek.min))
  if (elapsed.textContent !== current) elapsed.textContent = current
  seek.setAttribute('aria-valuetext', current + ' / ' + duration.textContent)
}

seek.addEventListener('input', () => {
  pendingSeek = true
  updateSeekTime()
})
seek.addEventListener('change', () => {
  const position_ms = Number(seek.value)
  void control({ type: 'seek', position_ms }).finally(() => {
    pendingSeek = false
    update(playback)
  })
})
volume.addEventListener('input', () => {
  window.clearTimeout(volumeTimer)
  volume.setAttribute('aria-valuetext', volume.value + '%')
  volumeDraft = Number(volume.value) / 100
  volumeTimer = window.setTimeout(() => {
    volumeTimer = undefined
    void sendVolume()
  }, 90)
})

async function sendVolume(): Promise<void> {
  if (sendingVolume || volumeDraft === undefined) return
  sendingVolume = true
  const value = volumeDraft
  await control({ type: 'volume', value })
  sendingVolume = false
  if (volumeDraft === value) {
    volumeDraft = undefined
    update(playback)
  } else if (volumeTimer === undefined) {
    void sendVolume()
  }
}

const views = [
  ['/', '正在播放'],
  ['/likes', '我喜欢的音乐'],
  ['/daily', '每日推荐'],
  ['/fm', '私人漫游'],
  ['/podcasts', '我的播客'],
  ['/collection', '我的收藏'],
] as const
const titles = new Map<string, string>(views)

function navigate(path: string, kind: 'push' | 'back' = 'push', detail?: string): void {
  if (!paired || (kind === 'push' && route === path)) return
  const serial = ++navigation
  transition?.skipTransition()
  const commit = () => {
    if (serial !== navigation) return
    if (kind === 'push') history.pushState(detail ? { detail } : null, '', path)
    if (path === '/library' && !route.startsWith('/settings') && route !== '/account') beforeLibrary = route
    route = path
    render()
  }
  const focus = () => {
    if (serial === navigation) main.querySelector('h1')?.focus({ preventScroll: true })
  }
  if (motion.matches || !document.startViewTransition || document.visibilityState !== 'visible') {
    document.documentElement.style.removeProperty('--transition-clip')
    commit()
    focus()
    return
  }
  const panel = main.getBoundingClientRect()
  const insets = [panel.top, innerWidth - panel.right, innerHeight - panel.bottom, panel.left]
  document.documentElement.style.setProperty('--transition-clip',
    'inset(' + insets.map(edge => Math.max(0, edge) + 'px').join(' ') + ')')
  transition = document.startViewTransition(commit)
  const finish = () => {
    if (serial === navigation) document.documentElement.style.removeProperty('--transition-clip')
    focus()
  }
  void transition.finished.then(finish, finish)
}

document.addEventListener('click', event => {
  if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return
  const anchor = (event.target as Element).closest<HTMLAnchorElement>('a[href]')
  if (!anchor || anchor.download || anchor.target || anchor.origin !== location.origin) return
  event.preventDefault()
  if (!paired) return
  navigate(anchor.pathname, 'push', anchor.dataset.detail)
})
window.addEventListener('popstate', () => navigate(location.pathname, 'back'))
window.addEventListener('pagehide', () => subscription.abort())
window.addEventListener('pageshow', event => { if (event.persisted && paired) listen() })
window.addEventListener('keydown', event => {
  if (!paired) return
  const shortcut = shortcutFor(event, settings.shortcuts)
  if (!shortcut) return
  event.preventDefault()
  void api('/shortcuts/trigger', shortcut).catch(error => {
    noticeOverride = errorText(error)
    markStatus()
  })
})

function navState(): void {
  const chosen = headerTitle(route)
  const secondary = route === '/settings' || route.startsWith('/settings/') || route === '/account'
  if (!secondary && route !== '/library') lastMusic = route
  label.textContent = chosen || headerTitle(lastMusic) || '曲库'
  switchView.href = route === '/library' ? beforeLibrary : '/library'
  switchView.setAttribute('aria-label', route === '/library' ? '返回音乐' : '选择曲库视图')
  more.href = secondary ? lastMusic : '/settings'
  more.setAttribute('aria-label', secondary ? '返回音乐' : '设置')
  more.toggleAttribute('aria-current', secondary)
}

function headerTitle(path: string): string | undefined {
  if (path.startsWith('/podcasts/')) return '我的播客'
  if (path.startsWith('/collection/')) return '我的收藏'
  return titles.get(path)
}

function render(): void {
  scope.abort()
  scope = new AbortController()
  currentPlaybackView = undefined
  currentListView = undefined
  refreshList = undefined
  navState()
  main.scrollTop = 0
  let content: HTMLElement
  if (!paired) {
    content = page('Longa')
    content.append(el('p', 'muted', '请刷新页面以连接 Longa。'))
  } else if (route === '/') {
    renderedTrack = trackKey(playback.track)
    content = playingPage(playback.track, scope.signal)
  } else if (route === '/library') {
    content = libraryIndex()
  } else if (route === '/settings' || route.startsWith('/settings/')) {
    content = settingsPage({
      settings, version, profile: playback.profile, signal: scope.signal,
      update: applySettings,
    }, route)
  } else if (route === '/account') {
    content = accountPage({ profile: playback.profile, signal: scope.signal, update: applyAccount })
  } else if (route === '/fm') {
    content = fmPage()
  } else {
    content = musicPage(route, scope.signal)
  }
  main.replaceChildren(content)
  const heading = content.querySelector('h1')?.textContent
  document.title = heading && heading !== 'Longa' ? heading + ' · Longa' : 'Longa'
}

function applySettings(next: Settings): void {
  settings = next
  document.documentElement.dataset.theme = next.theme
  const scheme = document.querySelector<HTMLMetaElement>('meta[name="color-scheme"]')
  if (scheme) scheme.content = next.theme === 'system' ? 'light dark' : next.theme
  for (const tag of document.querySelectorAll<HTMLMetaElement>('meta[name="theme-color"]')) {
    const theme = next.theme === 'system' ? tag.dataset.theme : next.theme
    tag.content = theme === 'dark' ? 'hsl(0 0% 4%)' : 'hsl(0 0% 92%)'
  }
}

function applyAccount(profile: Profile | null): void {
  playback = { ...playback, profile }
  void api<Bootstrap>('/state').then(state => update(state.playback), () => undefined)
}

function libraryIndex(): HTMLElement {
  const pane = page('曲库')
  const list = el('ul', 'index')
  for (const [path, title] of views) {
    const item = el('li')
    const anchor = link(path, '')
    if (path === beforeLibrary || (path !== '/' && headerTitle(beforeLibrary) === title)) {
      anchor.setAttribute('aria-current', 'page')
    }
    anchor.append(el('span', '', title), glyph('forward'))
    item.append(anchor)
    list.append(item)
  }
  const nav = el('nav')
  nav.setAttribute('aria-label', '曲库')
  nav.append(list)
  pane.append(nav)
  return pane
}

function playingPage(track: Track | null, signal: AbortSignal): HTMLElement {
  if (!track) {
    const pane = page('正在播放')
    const action = playback.profile ? link('/library', '打开曲库', 'action') : link('/account', '登录网易云音乐', 'action')
    pane.append(action)
    return pane
  }
  const pane = el('div', 'page wide playing')
  const head = el('div', 'track-head')
  const title = el('h1', '', track.title)
  title.tabIndex = -1
  head.append(title)
  if (track.artist || track.album) {
    const meta = el('p', 'meta')
    if (track.artist) meta.append(el('span', '', track.artist))
    if (track.artist && track.album && track.artist !== track.album) {
      const dot = el('span', '', '·')
      dot.setAttribute('aria-hidden', 'true')
      meta.append(dot)
    }
    if (track.album && track.album !== track.artist) meta.append(el('span', '', track.album))
    head.append(meta)
  }
  const art = el('figure', 'cover')
  pane.append(head, art)
  cover(art, track.artwork)
  if (track.kind === 'song') {
    const lyrics = lyricsView(track.id, playback.position_ms, signal,
      async position_ms => await control({ type: 'seek', position_ms }) ? playback.position_ms : undefined)
    pane.append(lyrics.element)
    currentPlaybackView = state => lyrics.update(state.position_ms)
  }
  return pane
}

function fmPage(): HTMLElement {
  const pane = page('私人漫游')
  const status = message()
  const action = button('开始漫游')
  action.addEventListener('click', () => {
    action.disabled = true
    status.textContent = ''
    void control({ type: 'play', source: 'fm' }, status).then(ok => {
      if (ok && route === '/fm') navigate('/')
    }).finally(() => { action.disabled = false })
  })
  if (!playback.profile) {
    pane.append(link('/account', '登录后开始漫游', 'action'))
  } else {
    const actions = el('div', 'action-line')
    if (playback.source === 'fm') actions.append(link('/', '返回正在播放', 'action'))
    else actions.append(action)
    pane.append(actions, status)
  }
  return pane
}

function musicPage(path: string, signal: AbortSignal): HTMLElement {
  const detail = typeof history.state?.detail === 'string' ? history.state.detail : undefined
  const parts = path.split('/').slice(1)
  const id = parts.at(-1)
  switch (path) {
    case '/likes': return songList('我喜欢的音乐', 'likes', undefined, signal)
    case '/daily': return songList('每日推荐', 'daily', undefined, signal)
    case '/podcasts': return catalog('我的播客', 'podcasts', signal)
    case '/collection':
    case '/collection/albums':
      return catalog('我的收藏', path === '/collection' ? 'playlists' : 'albums', signal)
  }
  const back = { href: '/collection', text: '我的收藏' }
  if (id && /^[0-9]+$/.test(id)) {
    if (parts[0] === 'podcasts' && parts.length === 2) {
      return songList(detail || '播客节目', 'podcast', id, signal, { href: '/podcasts', text: '我的播客' })
    }
    if (parts[0] === 'collection' && parts.length === 3) {
      if (parts[1] === 'playlist') return songList(detail || '歌单', 'playlist', id, signal, back)
      if (parts[1] === 'album') {
        return songList(detail || '专辑', 'album', id, signal, { href: '/collection/albums', text: '我的收藏' })
      }
    }
  }
  const pane = page('找不到这个视图')
  pane.append(link('/library', '打开曲库'))
  return pane
}

function songList(
  title: string, source: Source, id: string | undefined, signal: AbortSignal,
  back?: { href: string; text: string },
): HTMLElement {
  const pane = page(title, back)
  const actionState = message()
  const list = el('ul', 'list')
  const showCover = listCovers(main, signal)
  list.setAttribute('aria-label', title)
  currentListView = state => {
    for (const row of list.querySelectorAll('button[data-row]')) {
      if ((row as HTMLButtonElement).dataset.row === trackKey(state.track)) row.setAttribute('aria-current', 'true')
      else row.removeAttribute('aria-current')
    }
  }
  const row = (track: Track): HTMLElement => {
    const item = el('li')
    const action = button('', 'row track')
    const art = el('span', 'thumb')
    showCover(art, track.artwork)
    const main = el('span', 'row-main')
    main.append(el('span', 'row-title', track.title))
    if (track.artist) main.append(el('span', 'secondary', track.artist))
    action.append(art, main, el('span', 'row-time', time(track.duration_ms)))
    action.dataset.row = trackKey(track)
    action.addEventListener('click', () => {
      action.disabled = true
      actionState.textContent = ''
      void control({ type: 'play', source, id, track: track.id }, actionState).then(ok => {
        if (ok) actionState.textContent = ''
      }).finally(() => { action.disabled = false })
    })
    item.append(action)
    return item
  }
  pane.append(actionState, list)
  paged(pane, list, source, id, signal, row, '这里还没有曲目', () => currentListView?.(playback))
  return pane
}

function catalog(title: string, type: 'playlists' | 'albums' | 'podcasts', signal: AbortSignal): HTMLElement {
  const pane = page(title)
  if (type !== 'podcasts') {
    const nav = el('nav', 'catalog-nav')
    nav.setAttribute('aria-label', '收藏类型')
    const lists = link('/collection', '歌单')
    const albums = link('/collection/albums', '专辑')
    ;(type === 'albums' ? albums : lists).setAttribute('aria-current', 'page')
    nav.append(lists, albums)
    pane.append(nav)
  }
  const list = el('ul', 'list')
  const showCover = listCovers(main, signal)
  pane.append(list)
  paged(pane, list, type, undefined, signal, (item: Collection) => {
    const row = el('li')
    const prefix = type === 'podcasts' ? '/podcasts/' : type === 'albums' ? '/collection/album/' : '/collection/playlist/'
    const anchor = link(prefix + item.id, '', 'row collection')
    anchor.dataset.detail = item.title
    anchor.dataset.row = item.id
    const image = el('span', 'thumb')
    const details = el('span', 'row-main')
    details.append(el('span', 'row-title', item.title))
    if (item.detail) details.append(el('span', 'secondary', item.detail))
    anchor.append(image, details, glyph('forward'))
    showCover(image, item.artwork)
    row.append(anchor)
    return row
  }, type === 'podcasts' ? '还没有订阅播客' : '这里还没有收藏')
  return pane
}

function paged<T>(
  pane: HTMLElement, list: HTMLElement, source: string, id: string | undefined,
  signal: AbortSignal, row: (item: T) => HTMLElement, empty: string, after?: () => void,
): void {
  const status = message()
  const actions = el('div', 'load-more')
  const more = button('显示更多', 'text-button')
  const retry = button('重试刷新', 'text-button')
  more.hidden = true
  retry.hidden = true
  actions.append(more, retry)
  pane.append(status, actions)
  const pages = new Map<number, ResultPage<T>>()
  const polling = new Set<number>()
  let firstOffset = 0
  let error = ''
  let loading = false
  let nextOffset: number | null = 0
  more.addEventListener('click', () => { if (nextOffset !== null) void load(nextOffset) })
  retry.addEventListener('click', () => { void refresh(true) })
  refreshList = () => { void refresh(false) }

  function request(offset: number, force = false) {
    const query = new URLSearchParams({ offset: String(offset) })
    if (id) query.set('id', id)
    if (force) query.set('refresh', 'true')
    return api<ResultPage<T>>('/library/' + source + '?' + query, undefined, signal)
  }

  function indicators() {
    const available = list.childElementCount > 0
    const refreshing = [...pages.values()].some(page => page.refreshing)
    const failed = [...pages.values()].some(page => page.refresh_error)
    status.textContent = error || (failed ? '暂时无法刷新曲库' : !available && !loading && !refreshing ? empty : '')
    more.hidden = nextOffset === null || !available
    more.disabled = loading
    retry.hidden = !failed && !error
  }

  function install(offset: number, result: ResultPage<T>): void {
    if (signal.aborted) return
    const prior = pages.get(offset)
    pages.set(offset, result)
    const offsets = [...pages.keys()].sort((a, b) => a - b)
    const last = pages.get(offsets.at(-1)!)!
    nextOffset = last.next
    if (prior?.revision !== result.revision) {
      const position = main.scrollTop
      const focused = list.contains(document.activeElement)
        ? (document.activeElement as HTMLElement).dataset.row : undefined
      list.replaceChildren(...offsets.flatMap(key => pages.get(key)!.items.map(row)))
      main.scrollTop = position
      if (focused) {
        list.querySelector<HTMLElement>('[data-row="' + CSS.escape(focused) + '"]')?.focus({ preventScroll: true })
      }
      after?.()
    }
    if (result.refreshing && !polling.has(offset)) {
      polling.add(offset)
      window.setTimeout(() => { void poll(offset) }, 600)
    }
    indicators()
  }

  async function poll(offset: number): Promise<void> {
    polling.delete(offset)
    if (signal.aborted) return
    try {
      install(offset, await request(offset))
    } catch (cause) {
      if (signal.aborted) return
      error = errorText(cause)
      indicators()
    }
  }

  async function refresh(force: boolean): Promise<void> {
    error = ''
    if (pages.size === 0) {
      await load(firstOffset, force)
      return
    }
    await Promise.all([...pages.keys()].map(async offset => {
      try {
        install(offset, await request(offset, force))
      } catch (cause) {
        if (!signal.aborted) error = errorText(cause)
      }
    }))
    if (!signal.aborted) indicators()
  }

  async function load(offset: number, force = false) {
    if (loading) return
    loading = true
    error = ''
    list.setAttribute('aria-busy', 'true')
    more.disabled = true
    try {
      let batch = await request(offset, force)
      while (batch.items.length === 0 && batch.next !== null && !signal.aborted) {
        if (batch.refreshing) install(offset, batch)
        offset = batch.next
        batch = await request(offset, force)
      }
      install(offset, batch)
    } catch (cause) {
      if (signal.aborted) return
      error = errorText(cause)
      if (cause instanceof ApiError && cause.status === 403) {
        loading = false
        status.replaceChildren(link('/account', '登录网易云音乐', 'action'))
        return
      }
      if (pages.size === 0) firstOffset = offset
    } finally {
      list.removeAttribute('aria-busy')
      if (loading) {
        loading = false
        if (!signal.aborted) indicators()
      }
    }
  }
  void load(0)
}

function listen(): void {
  subscription.abort()
  subscription = new AbortController()
  const signal = subscription.signal
  const reconnect = async () => {
    while (!signal.aborted) {
      try {
        await watchPlayback(state => {
          if (noticeOverride === '与后台的连接已中断，正在重连…') noticeOverride = ''
          update(state)
        }, enabled => {
          settings = { ...settings, desktop_lyrics: enabled }
          window.dispatchEvent(new CustomEvent('longa:desktop-lyrics', { detail: enabled }))
        }, signal)
      } catch (error) {
        if (signal.aborted) return
        if (error instanceof ApiError && error.status === 401) {
          paired = false
          update(playback)
          render()
          return
        }
      }
      if (signal.aborted) return
      noticeOverride = '与后台的连接已中断，正在重连…'
      markStatus()
      await new Promise(resolve => window.setTimeout(resolve, 1500))
    }
  }
  void reconnect()
}

async function startup(): Promise<void> {
  update(playback)
  try {
    if (await pair()) {
      const initial = await api<Bootstrap>('/state')
      applySettings(initial.settings)
      playback = initial.playback
      if (playback.track?.kind === 'song' && initial.lyrics) {
        rememberLyrics(playback.track.id, initial.lyrics)
      }
      version = initial.version
      paired = true
      update(playback)
      listen()
    }
  } catch (error) {
    noticeOverride = errorText(error)
    markStatus()
  }
  render()
}

void startup()
