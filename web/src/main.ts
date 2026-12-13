import './style.css'
import {
  api, ApiError, pair, watchPlayback,
  type Artist, type Bootstrap, type Collection, type Mode, type Playback,
  type PlayerCommand, type Profile, type ResultPage, type Settings, type Source, type Track,
} from './api'
import { accountPage, settingsPage } from './settings'
import { shortcutFor } from './shortcuts'
import { lyricsView, prefetchLyrics, rememberLyrics } from './lyrics'
import { button, cover, el, errorText, glyph, iconButton, link, listCovers, message, page, prefetchArtwork, time, type Glyph } from './ui'

const main = document.querySelector<HTMLElement>('#view')!
const header = document.querySelector<HTMLElement>('.top')!
const footer = document.querySelector<HTMLElement>('.transport')!
const motion = matchMedia('(prefers-reduced-motion: reduce)')
const top = el('div', 'frame top-inner')
const switchView = link('/library', '', 'switch-view')
const label = el('span', 'switch-label', '曲库')
switchView.append(wordmark(), label, glyph('chevron'))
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
const seek = range('播放进度', 1, 1)
seekRow.append(elapsed, seek, duration)

const controls = el('div', 'controls')
const now = el('div', 'now')
const identity = el('div', 'identity')
const albumThumb = el('span', 'thumb')
const identityText = el('span', 'identity-text')
const nowTitle = link('/', '未选择曲目', 'now-title')
const nowArtist = el('span', 'now-artist')
identityText.append(nowTitle, nowArtist)
identity.append(albumThumb, identityText)
albumThumb.addEventListener('click', () => navigate('/'))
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
  preview: null, volume: .7, muted: false, mode: 'order', liked: false, likes_revision: 0, error: null, source: null,
}
let settings: Settings
let version = ''
let paired = false
let route = location.pathname
let address = location.pathname + location.search
let lastMusic = '/'
let beforeLibrary = '/'
let scope = new AbortController()
let subscription = new AbortController()
let transition: ViewTransition | undefined
let navigation = 0
let pendingTrackNavigation: number | undefined
let renderedTrack: string | undefined
let renderedFooter: string | undefined
let prefetchedTrack: string | undefined
let displayedMode: Mode | undefined
let displayedPlay: boolean | undefined
let displayedMute: boolean | undefined
let noticeOverride = ''
let pendingSeek = false
let seekAnimation = 0
let progressClock: { position: number; received: number; correction: number } | undefined
const progressPredictionLimit = 1000
const progressCorrectionTime = 400
let volumeTimer: number | undefined
let volumeDraft: number | undefined
let sendingVolume = false
let currentPlaybackView: ((state: Playback) => void) | undefined
let currentListView: ((state: Playback) => void) | undefined
let refreshList: (() => void) | undefined

function wordmark(): HTMLElement {
  const symbol = el('span', 'wordmark', '𝆷')
  symbol.setAttribute('aria-hidden', 'true')
  return symbol
}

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
  const prior = playback
  const wasLoggedIn = prior.profile?.id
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
  const footerCredit = creditKey(track) + ':' + Boolean(state.preview)
  if (footerCredit !== renderedFooter) {
    nowArtist.replaceChildren()
    if (state.preview) nowArtist.append('试听', track?.artist ? ' · ' : '')
    if (track) nowArtist.append(...trackCredits(track, false))
    renderedFooter = footerCredit
  }
  cover(albumThumb, track?.artwork || null)
  nowTitle.setAttribute('aria-label', track ? '正在播放，' + track.title : '正在播放')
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
  seekRow.classList.toggle('hours', end - start >= 3_600_000)
  duration.textContent = time(end - start)
  if (!pendingSeek) {
    const sameTrack = trackKey(prior.track) === trackKey(track)
    const sameState = sameTrack && prior.status === state.status &&
      (prior.preview?.start_ms ?? 0) === start && (prior.preview?.end_ms ?? prior.duration_ms) === end
    syncProgress(state.position_ms, sameState)
  }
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
    changeIcon(mode, state.mode === 'heart' ? 'heartbeat' : state.mode, displayedMode !== undefined)
    displayedMode = state.mode
  }
  toggle.setAttribute('aria-label', (playing ? '暂停' : '播放') + (state.preview ? '试听' : ''))
  if (displayedPlay !== playing) {
    changeIcon(toggle, playing ? 'pause' : 'play', displayedPlay !== undefined)
    displayedPlay = playing
  }
  markStatus()
  if (paired && route === '/' && (renderedTrack !== creditKey(track) || (!track && wasLoggedIn !== state.profile?.id))) {
    renderPlaying()
  } else {
    currentPlaybackView?.(state)
  }
  currentListView?.(state)
  if (route === '/likes' && wasLoggedIn === state.profile?.id && prior.likes_revision !== state.likes_revision) {
    refreshList?.()
  }
}

function trackKey(track: Track | null): string {
  return track ? track.kind + ':' + track.id : ''
}

function creditKey(track: Track | null): string {
  return track ? JSON.stringify([track.id, track.kind, track.title, track.artists, track.artist, track.album_id, track.album, track.artwork]) : ''
}

function detailLink(href: string, title: string): HTMLAnchorElement {
  const anchor = link(href, title)
  anchor.dataset.detail = title
  return anchor
}

function artistCredits(artists: Artist[], fallback: string): (string | HTMLElement)[] {
  const credits = artists.length ? artists : fallback.split(' / ').filter(Boolean).map(name => ({ id: null, name }))
  return credits.flatMap(({ id, name }, index) => {
    const anchor = id ? detailLink('/artists/' + id, name) : link(searchAddress(name, 'artists'), name)
    return index ? [' / ', anchor] : [anchor]
  })
}

function trackCredits(track: Track, withAlbum: boolean): (string | HTMLElement)[] {
  if (track.kind !== 'song') return track.artist ? [track.artist] : []
  const credits = artistCredits(track.artists, track.artist)
  if (withAlbum && track.album) {
    if (credits.length) credits.push(' · ')
    credits.push(track.album_id
      ? detailLink('/collection/album/' + track.album_id, track.album)
      : link(searchAddress(track.album, 'albums'), track.album))
  }
  return credits
}

async function control(command: PlayerCommand, errorTarget?: HTMLElement): Promise<boolean> {
  noticeOverride = ''
  markStatus()
  try {
    const result = await api<Playback | { liked: boolean }>('/player', command)
    if ('status' in result) update(result)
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
  const position = seek.valueAsNumber - Number(seek.min)
  const length = Number(seek.max) - Number(seek.min)
  seek.style.setProperty('--played', (100 * position / length).toFixed(3) + '%')
  const current = time(position)
  if (elapsed.textContent !== current) elapsed.textContent = current
  const value = current + ' / ' + duration.textContent
  if (seek.getAttribute('aria-valuetext') !== value) seek.setAttribute('aria-valuetext', value)
}

function stopProgress(): void {
  cancelAnimationFrame(seekAnimation)
  seekAnimation = 0
  progressClock = undefined
}

function projectedProgress(clock: NonNullable<typeof progressClock>, now: number): number {
  const elapsed = Math.max(0, Math.min(now - clock.received, progressPredictionLimit))
  const correction = clock.correction * Math.max(0, 1 - elapsed / progressCorrectionTime)
  return clock.position + elapsed + correction
}

function drawProgress(now: number): void {
  seekAnimation = 0
  const clock = progressClock
  if (!clock) return
  seek.valueAsNumber = Math.round(projectedProgress(clock, now))
  updateSeekTime()
  if (now - clock.received < progressPredictionLimit && seek.valueAsNumber < Number(seek.max)) {
    seekAnimation = requestAnimationFrame(drawProgress)
  }
}

function syncProgress(position: number, sameState: boolean): void {
  if (playback.status !== 'playing' || seek.disabled || motion.matches || document.hidden) {
    stopProgress()
    seek.valueAsNumber = position
    return
  }
  const prior = sameState ? progressClock : undefined
  if (prior?.position === position) return
  const received = performance.now()
  const correction = prior && position > prior.position ? projectedProgress(prior, received) - position : 0
  const smallDrift = Math.abs(correction) < progressCorrectionTime / 2
  progressClock = { position, received, correction: smallDrift ? correction : 0 }
  seek.valueAsNumber = Math.round(projectedProgress(progressClock, received))
  if (!seekAnimation) seekAnimation = requestAnimationFrame(drawProgress)
}

function settleProgress(): void {
  stopProgress()
  if (!pendingSeek) {
    seek.valueAsNumber = playback.position_ms
    updateSeekTime()
  }
}

motion.addEventListener('change', settleProgress)
document.addEventListener('visibilitychange', settleProgress)
seek.addEventListener('input', () => {
  stopProgress()
  pendingSeek = true
  updateSeekTime()
})
function sendSeek(): void {
  const position_ms = Number(seek.value)
  void control({ type: 'seek', position_ms }).finally(() => {
    pendingSeek = false
    update(playback)
  })
}
seek.addEventListener('change', sendSeek)
seek.addEventListener('keydown', event => {
  const direction = ['ArrowUp', 'ArrowRight'].includes(event.key) ? 1
    : ['ArrowDown', 'ArrowLeft'].includes(event.key) ? -1 : 0
  if (!direction || event.altKey || event.ctrlKey || event.metaKey) return
  event.preventDefault()
  seek.valueAsNumber += direction * 1_000
  seek.dispatchEvent(new Event('input'))
  sendSeek()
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
  ['/search', '搜索'],
  ['/likes', '我喜欢的音乐'],
  ['/daily', '每日推荐'],
  ['/fm', '私人漫游'],
  ['/playlists', '我的歌单'],
  ['/podcasts', '我的播客'],
  ['/collection', '我的收藏'],
] as const
const titles = new Map<string, string>(views)

function transitionView(type: 'navigation' | 'track', commit: () => void, finish?: () => void): void {
  const root = document.documentElement
  const clear = () => {
    root.classList.remove('track-transition')
    root.style.removeProperty('--transition-clip')
  }
  transition?.skipTransition()
  if (motion.matches || !document.startViewTransition || document.visibilityState !== 'visible') {
    transition = undefined
    clear()
    commit()
    finish?.()
    return
  }
  const panel = main.getBoundingClientRect()
  const insets = [panel.top, innerWidth - panel.right, innerHeight - panel.bottom, panel.left]
  root.style.setProperty('--transition-clip',
    'inset(' + insets.map(edge => Math.max(0, edge) + 'px').join(' ') + ')')
  root.classList.toggle('track-transition', type === 'track')
  const active = document.startViewTransition(commit)
  transition = active
  const complete = () => {
    if (transition !== active) return
    transition = undefined
    clear()
    finish?.()
  }
  void active.finished.then(complete, complete)
}

function renderPlaying(): void {
  const serial = navigation
  if (pendingTrackNavigation === serial) return
  pendingTrackNavigation = serial
  const onPlayingPage = () => serial === navigation && route === '/'
  const commit = () => {
    if (pendingTrackNavigation === serial) pendingTrackNavigation = undefined
    if (onPlayingPage()) render()
  }
  const show = () => {
    const title = main.querySelector('.track-head h1')?.textContent
    const next = playback.track?.title
    if (onPlayingPage() && title && next && title !== next) transitionView('track', commit)
    else commit()
  }
  if (transition) void transition.finished.then(show, show)
  else show()
}

function navigate(href: string, kind: 'push' | 'back' = 'push', detail?: string): void {
  const target = new URL(href, location.origin)
  const path = target.pathname
  const nextAddress = path + target.search
  if (!paired || (kind === 'push' && address === nextAddress)) return
  const serial = ++navigation
  const commit = () => {
    if (serial !== navigation) return
    if (kind === 'push') {
      const state = detail ? { detail, fromSearch: route === '/search' ? address : history.state?.fromSearch } : null
      history.pushState(state, '', nextAddress)
    }
    if (path === '/library' && !route.startsWith('/settings') && route !== '/account') beforeLibrary = address
    route = path
    address = nextAddress
    render()
  }
  const focus = () => {
    if (serial !== navigation) return
    const target = main.querySelector<HTMLElement>('[data-initial-focus]') ?? main.querySelector('h1')
    target?.focus({ preventScroll: true })
  }
  transitionView('navigation', commit, focus)
}

document.addEventListener('click', event => {
  if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return
  const anchor = (event.target as Element).closest<HTMLAnchorElement>('a[href]')
  if (!anchor || anchor.download || anchor.target || anchor.origin !== location.origin) return
  event.preventDefault()
  if (!paired) return
  navigate(anchor.pathname + anchor.search, 'push', anchor.dataset.detail)
})
window.addEventListener('popstate', () => navigate(location.pathname + location.search, 'back'))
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
  if (!secondary && route !== '/library') lastMusic = address
  label.textContent = chosen || headerTitle(lastMusic) || '曲库'
  switchView.href = route === '/library' ? beforeLibrary : '/library'
  switchView.setAttribute('aria-label', route === '/library' ? '返回音乐' : '选择曲库视图')
  more.href = secondary ? lastMusic : '/settings'
  more.setAttribute('aria-label', secondary ? '返回音乐' : '设置')
  more.toggleAttribute('aria-current', secondary)
}

function headerTitle(path: string): string | undefined {
  if (path.startsWith('/podcasts/')) return '我的播客'
  if (path.startsWith('/playlists/')) return '我的歌单'
  if (path.startsWith('/collection/album/')) return '专辑'
  if (path.startsWith('/collection/playlist/')) return '歌单'
  if (path.startsWith('/artists/')) return '歌手'
  return titles.get(path.split('?')[0]!)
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
    renderedTrack = creditKey(playback.track)
    content = playingPage(playback.track, scope.signal)
  } else if (route === '/library') {
    content = libraryIndex()
  } else if (route === '/search') {
    content = searchPage(scope.signal)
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
    pane.classList.add('empty-player')
    const action = playback.profile ? link('/library', '打开曲库', 'action') : link('/account', '登录网易云音乐', 'action')
    pane.append(wordmark(), action)
    return pane
  }
  const pane = el('div', 'page wide playing')
  const head = el('div', 'track-head')
  const title = el('h1', '', track.title)
  title.tabIndex = -1
  head.append(title)
  if (track.artist || track.album) {
    const meta = el('p', 'meta')
    meta.append(...trackCredits(track, true))
    head.append(meta)
  }
  const art = main.querySelector<HTMLElement>('.playing .cover') ?? el('figure', 'cover')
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
  const fromSearch = typeof history.state?.fromSearch === 'string' && history.state.fromSearch.startsWith('/search?')
    ? { href: history.state.fromSearch as string, text: '搜索' } : undefined
  const parts = path.split('/').slice(1)
  const artist = parts[0] === 'artists' && parts[1] && /^[0-9]+$/.test(parts[1]) ? parts[1] : undefined
  if (artist && (parts.length === 2 || (parts.length === 3 && parts[2] === 'albums'))) {
    const title = detail || '歌手'
    const albums = parts[2] === 'albums'
    const pane = albums
      ? catalog(title, 'artist_albums', signal, artist, fromSearch)
      : songList(title, 'artist', artist, signal, fromSearch)
    const nav = el('nav', 'catalog-nav')
    nav.setAttribute('aria-label', '歌手作品')
    const songs = link('/artists/' + artist, '曲目')
    const records = link('/artists/' + artist + '/albums', '专辑')
    songs.dataset.detail = records.dataset.detail = title
    const selected = albums ? records : songs
    selected.setAttribute('aria-current', 'page')
    nav.append(songs, records)
    pane.querySelector('h1')?.after(nav)
    return pane
  }
  const id = parts.at(-1)
  switch (path) {
    case '/likes': return songList('我喜欢的音乐', 'likes', undefined, signal)
    case '/daily': return songList('每日推荐', 'daily', undefined, signal)
    case '/playlists': return catalog('我的歌单', 'created_playlists', signal)
    case '/podcasts': return catalog('我的播客', 'podcasts', signal)
    case '/collection':
    case '/collection/albums':
      return catalog('我的收藏', path === '/collection' ? 'playlists' : 'albums', signal)
  }
  const back = fromSearch ?? { href: '/collection', text: '我的收藏' }
  if (id && /^[0-9]+$/.test(id)) {
    if (parts[0] === 'podcasts' && parts.length === 2) {
      return songList(detail || '播客节目', 'podcast', id, signal, { href: '/podcasts', text: '我的播客' })
    }
    if (parts[0] === 'playlists' && parts.length === 2) {
      return songList(detail || '歌单', 'playlist', id, signal, { href: '/playlists', text: '我的歌单' })
    }
    if (parts[0] === 'collection' && parts.length === 3) {
      if (parts[1] === 'playlist') return songList(detail || '歌单', 'playlist', id, signal, back)
      if (parts[1] === 'album') {
        return songList(detail || '专辑', 'album', id, signal,
          fromSearch ?? { href: '/collection/albums', text: '我的收藏' })
      }
    }
  }
  const pane = page('找不到这个视图')
  pane.append(link('/library', '打开曲库'))
  return pane
}

const searchKinds = [['songs', '曲目'], ['artists', '歌手'], ['albums', '专辑'], ['playlists', '歌单']] as const
type SearchKind = (typeof searchKinds)[number][0]

function searchAddress(query: string, kind: SearchKind): string {
  const params = new URLSearchParams()
  if (query) params.set('q', query)
  if (kind !== 'songs') params.set('kind', kind)
  return params.size ? '/search?' + params : '/search'
}

function searchPage(signal: AbortSignal): HTMLElement {
  const params = new URLSearchParams(location.search)
  const query = params.get('q')?.trim() ?? ''
  const kind = searchKinds.find(([kind]) => kind === params.get('kind'))?.[0] ?? 'songs'
  const pane = page('搜索')
  const form = el('form', 'search-form')
  form.setAttribute('role', 'search')
  const input = el('input')
  input.type = 'search'
  input.name = 'q'
  input.setAttribute('aria-label', '关键词')
  input.placeholder = '曲名、歌手或关键词'
  input.autocomplete = 'off'
  input.maxLength = 120
  input.required = true
  input.value = query
  if (!query) input.dataset.initialFocus = ''
  const submit = button('搜索')
  submit.type = 'submit'
  form.append(input, submit)
  form.addEventListener('submit', event => {
    event.preventDefault()
    const text = input.value.trim()
    if (text) navigate(searchAddress(text, kind))
  })
  const categories = el('nav', 'catalog-nav')
  categories.setAttribute('aria-label', '搜索类型')
  for (const [category, title] of searchKinds) {
    const anchor = link(searchAddress(query, category), title)
    if (category === kind) anchor.setAttribute('aria-current', 'page')
    categories.append(anchor)
  }
  pane.append(form, categories)
  if (!query) return pane

  const list = el('ul', 'list')
  list.setAttribute('aria-label', '搜索结果')
  const actionState = message()
  const status = message()
  const actions = el('div', 'load-more')
  const showMore = moreIndicator(actions)
  const retry = button('重试', 'text-button')
  retry.hidden = true
  actions.append(retry)
  pane.append(actionState, list, status, actions)
  const showCover = listCovers(main, signal)
  const ids = new Set<string>()
  const prefix = kind === 'artists' ? '/artists/' : kind === 'albums' ? '/collection/album/' : '/collection/playlist/'
  if (kind === 'songs') watchRows(list)
  let next: number | null = 0
  let loading = false
  const pages = prefetchPages(signal, (offset, _, requestSignal, priority) => {
    const search = new URLSearchParams({ q: query, kind, offset: String(offset) })
    return api<Pick<ResultPage<Track | Collection>, 'items' | 'next'>>('/search?' + search, undefined, requestSignal, priority)
  })
  const watchEnd = watchListEnd(list, signal, () => { void load() })
  retry.addEventListener('click', () => { void load() })

  async function load(): Promise<void> {
    if (next === null || loading) return
    loading = true
    watchEnd(false)
    list.setAttribute('aria-busy', 'true')
    retry.hidden = true
    status.textContent = ''
    showMore(list.childElementCount > 0, true)
    try {
      const result = await pages.read(next)
      if (signal.aborted) return
      for (const entry of result.items) {
        if (ids.has(entry.id)) continue
        ids.add(entry.id)
        const row = 'kind' in entry
          ? songRow(entry, showCover, () =>
            control({ type: 'play_search', tracks: [...ids], track: entry.id }, actionState), actionState)
          : collectionRow(entry, prefix, showCover)
        list.append(row)
      }
      if (!list.childElementCount) status.textContent = '没有找到相关结果'
      if (kind === 'songs') currentListView?.(playback)
      next = result.next
      pages.prefetch(next)
    } catch (error) {
      if (signal.aborted) return
      status.textContent = errorText(error)
      retry.hidden = false
    } finally {
      loading = false
      list.removeAttribute('aria-busy')
      showMore(next !== null && retry.hidden && list.childElementCount > 0, false)
      watchEnd(next !== null && retry.hidden)
    }
  }

  void load()
  return pane
}

function moreIndicator(container: HTMLElement): (hasMore: boolean, busy: boolean) => void {
  const indicator = el('span', 'load-more-indicator')
  indicator.setAttribute('role', 'status')
  indicator.setAttribute('aria-label', '正在加载更多')
  indicator.hidden = true
  indicator.append(el('span'), el('span'), el('span'))
  container.append(indicator)
  return (hasMore, busy) => {
    indicator.hidden = !hasMore
    indicator.toggleAttribute('data-busy', busy)
  }
}

function prefetchPages<T extends { items: { artwork: string | null }[] }>(
  signal: AbortSignal, request: (offset: number, force: boolean, signal: AbortSignal, priority?: RequestPriority) => Promise<T>,
  withArtwork = true,
): { cancel(): void; prefetch(offset: number | null): void; read(offset: number, force?: boolean): Promise<T> } {
  let pending: { offset: number; work: AbortController; page?: T } | undefined
  function cancel(): void {
    pending?.work.abort()
    pending = undefined
  }
  signal.addEventListener('abort', cancel, { once: true })
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) cancel()
  }, { signal })
  return {
    cancel,
    prefetch(offset) {
      if (pending?.offset === offset || signal.aborted) return
      cancel()
      if (offset === null || document.hidden) return
      const work = new AbortController()
      const entry: NonNullable<typeof pending> = { offset, work }
      pending = entry
      void request(offset, false, work.signal, 'low').then(page => {
        if (!work.signal.aborted) {
          entry.page = page
          if (withArtwork) prefetchArtwork(page.items, work.signal)
        }
      }, () => { if (pending === entry) cancel() })
    },
    async read(offset, force = false) {
      if (pending?.offset === offset) {
        if (!force && pending.page) return pending.page
        cancel()
      }
      return request(offset, force, signal)
    },
  }
}

function watchListEnd(list: HTMLElement, signal: AbortSignal, load: () => void): (enabled: boolean) => void {
  const observer = new IntersectionObserver(entries => {
    if (!signal.aborted && entries.some(entry => entry.isIntersecting)) load()
  }, { root: main, rootMargin: '420px 0px' })
  signal.addEventListener('abort', () => observer.disconnect(), { once: true })
  return enabled => {
    observer.disconnect()
    if (enabled && !signal.aborted && list.lastElementChild) observer.observe(list.lastElementChild)
  }
}

function watchRows(list: HTMLElement): void {
  currentListView = state => {
    for (const row of list.querySelectorAll<HTMLButtonElement>('button[data-row]')) {
      if (row.dataset.row === trackKey(state.track)) row.setAttribute('aria-current', 'true')
      else row.removeAttribute('aria-current')
    }
  }
}

function songRow(
  track: Track, showCover: typeof cover | undefined, play: () => Promise<boolean>, status: HTMLElement,
): HTMLElement {
  const item = el('li', 'row track')
  const action = button(track.title, 'row-title row-play')
  if (showCover) {
    const art = el('span', 'thumb')
    showCover(art, track.artwork)
    item.append(art)
  }
  const details = el('span', 'row-main')
  details.append(action)
  const credits = trackCredits(track, true)
  if (credits.length) {
    const secondary = el('span', 'secondary')
    secondary.append(...credits)
    details.append(secondary)
  }
  item.append(details, el('span', 'row-time', time(track.duration_ms)))
  action.dataset.row = trackKey(track)
  item.addEventListener('click', event => {
    if (action.disabled || (event.target as Element).closest('a')) return
    action.disabled = true
    status.textContent = ''
    void play().finally(() => { action.disabled = false })
  })
  return item
}

function songList(
  title: string, source: Source, id: string | undefined, signal: AbortSignal,
  back?: { href: string; text: string },
): HTMLElement {
  const pane = page(title, back)
  const album = source === 'album'
  const artwork = album ? el('figure', 'cover') : undefined
  const content = album ? el('div', 'album-tracks') : pane
  if (artwork) {
    const head = el('div', 'album-head')
    head.append(...pane.children)
    pane.classList.add('wide', 'album-page')
    pane.append(head, artwork, content)
  }
  const actionState = message()
  const list = el('ul', 'list')
  const showCover = album ? undefined : listCovers(main, signal)
  list.setAttribute('aria-label', title)
  watchRows(list)
  let through = 0
  const row = (track: Track) => songRow(track, showCover, () =>
    control({ type: 'play', source, id, track: track.id, through: source === 'artist' ? through : undefined }, actionState), actionState)
  content.append(actionState, list)
  paged(content, list, source, id, signal, row, '这里还没有曲目', (offset, first) => {
    through = offset
    currentListView?.(playback)
    if (artwork) {
      const track = first.find(item => item.album_id === id && item.artwork) ?? first.find(item => item.artwork)
      if (track) {
        cover(artwork, track.artwork)
        if (title === '专辑' && track.album) {
          pane.querySelector('h1')!.textContent = track.album
          document.title = track.album + ' · Longa'
        }
      }
    }
  })
  return pane
}

function collectionRow(item: Collection, prefix: string, showCover: typeof cover): HTMLElement {
  const row = el('li', 'row collection')
  const anchor = detailLink(prefix + item.id, item.title)
  anchor.className = 'row-title'
  anchor.dataset.row = item.id
  const image = el('span', 'thumb')
  const details = el('span', 'row-main')
  details.append(anchor)
  if (item.detail || item.artists.length) {
    const credit = el('span', 'secondary')
    if (item.artists.length) credit.append(...artistCredits(item.artists, ''))
    else credit.textContent = item.detail
    details.append(credit)
  }
  showCover(image, item.artwork)
  row.append(image, details, glyph('forward'))
  row.addEventListener('click', event => {
    if (event.button === 0 && !event.metaKey && !event.ctrlKey && !event.shiftKey && !event.altKey
      && !(event.target as Element).closest('a')) navigate(anchor.href, 'push', item.title)
  })
  return row
}

const catalogViews = {
  created_playlists: { prefix: '/playlists/', empty: '还没有创建歌单' },
  playlists: { prefix: '/collection/playlist/', empty: '这里还没有收藏' },
  albums: { prefix: '/collection/album/', empty: '这里还没有收藏' },
  podcasts: { prefix: '/podcasts/', empty: '还没有订阅播客' },
  artist_albums: { prefix: '/collection/album/', empty: '这里还没有专辑' },
} as const

function catalog(
  title: string, type: keyof typeof catalogViews, signal: AbortSignal,
  id?: string, back?: { href: string; text: string },
): HTMLElement {
  const pane = page(title, back)
  if (type === 'playlists' || type === 'albums') {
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
  const { prefix, empty } = catalogViews[type]
  paged(pane, list, type, id, signal, (item: Collection) => collectionRow(item, prefix, showCover), empty)
  return pane
}

function paged<T extends { artwork: string | null }>(
  pane: HTMLElement, list: HTMLElement, source: string, id: string | undefined,
  signal: AbortSignal, row: (item: T) => HTMLElement, empty: string,
  after?: (lastOffset: number, firstItems: T[]) => void,
): void {
  const status = message()
  const actions = el('div', 'load-more')
  const showMore = moreIndicator(actions)
  const retry = button('重试刷新', 'text-button')
  retry.hidden = true
  actions.append(retry)
  pane.append(status, actions)
  const pages = new Map<number, ResultPage<T>>()
  const polling = new Set<number>()
  let firstOffset = 0
  let error = ''
  let loading = false
  let failedOffset: number | undefined
  let nextOffset: number | null = 0
  const likes = source === 'likes'
  const likesPageSize = 75
  let likesRefreshRequest = 0
  const nextPage = prefetchPages(signal, request, source !== 'album')
  const watchEnd = watchListEnd(list, signal, () => { if (nextOffset !== null) void load(nextOffset) })
  retry.addEventListener('click', () => {
    if (failedOffset === undefined) void refresh(true)
    else void load(failedOffset, true)
  })
  refreshList = () => { void refresh(false) }

  function request(offset: number, force = false, requestSignal = signal, priority?: RequestPriority, limit?: number) {
    const query = new URLSearchParams({ offset: String(offset) })
    if (id) query.set('id', id)
    if (force) query.set('refresh', 'true')
    if (limit !== undefined) query.set('limit', String(limit))
    return api<ResultPage<T>>('/library/' + source + '?' + query, undefined, requestSignal, priority)
  }

  function indicators() {
    const available = list.childElementCount > 0
    const refreshing = [...pages.values()].some(page => page.refreshing)
    const failed = [...pages.values()].some(page => page.refresh_error)
    status.textContent = error || (failed ? '暂时无法刷新曲库' : !available && !loading && !refreshing ? empty : '')
    retry.hidden = !failed && !error
    showMore(available && nextOffset !== null && retry.hidden, loading)
    if (available && !error) nextPage.prefetch(nextOffset)
    watchEnd(!loading && !error && nextOffset !== null)
  }

  function install(offset: number, result: ResultPage<T>, replace = false): void {
    if (signal.aborted) return
    const prior = pages.get(offset)
    if (prior && prior.revision > result.revision) return
    const append = !replace && !prior && [...pages.keys()].every(key => key < offset)
    if (replace) pages.clear()
    pages.set(offset, result)
    const offsets = [...pages.keys()].sort((a, b) => a - b)
    const last = pages.get(offsets.at(-1)!)!
    nextOffset = last.next
    if (append) {
      list.append(...result.items.map(row))
      after?.(offset, pages.get(offsets[0]!)!.items)
    } else if (replace || prior?.revision !== result.revision) {
      const position = main.scrollTop
      const focused = list.contains(document.activeElement)
        ? (document.activeElement as HTMLElement).dataset.row : undefined
      list.replaceChildren(...offsets.flatMap(key => pages.get(key)!.items.map(row)))
      main.scrollTop = position
      if (focused) {
        list.querySelector<HTMLElement>('[data-row="' + CSS.escape(focused) + '"]')?.focus({ preventScroll: true })
      }
      after?.(offsets.at(-1)!, pages.get(offsets[0]!)!.items)
    }
    const pollOffset = likes ? 0 : offset
    if (result.refreshing && !polling.has(pollOffset)) {
      polling.add(pollOffset)
      window.setTimeout(() => { void poll(pollOffset) }, 600)
    }
    indicators()
  }

  function loadedLikes(): number {
    return Math.max(likesPageSize, ...Array.from(pages, ([offset, page]) => offset + page.items.length))
  }

  async function refreshLikes(force: boolean, through = likesPageSize): Promise<void> {
    const sequence = ++likesRefreshRequest
    let result = await request(0, force, signal, undefined, Math.max(through, loadedLikes()))
    while (!signal.aborted && sequence === likesRefreshRequest && result.next !== null && result.next < loadedLikes()) {
      result = await request(0, false, signal, undefined, loadedLikes())
    }
    const first = pages.get(0)
    if (signal.aborted || sequence !== likesRefreshRequest || first && first.revision > result.revision) return
    if (first?.revision !== result.revision) nextPage.cancel()
    install(0, result, pages.size > 1 || first?.items.length !== result.items.length)
  }

  async function receive(offset: number, result: ResultPage<T>): Promise<void> {
    if (signal.aborted) return
    const revision = likes ? pages.get(0)?.revision : undefined
    if (revision === undefined || revision === result.revision) {
      install(offset, result)
      return
    }
    nextPage.cancel()
    if (result.revision < revision && pages.has(offset)) return
    if (offset === 0 && loadedLikes() === likesPageSize) {
      install(0, result)
    } else {
      await refreshLikes(false, offset + likesPageSize)
    }
  }

  async function poll(offset: number): Promise<void> {
    polling.delete(offset)
    if (signal.aborted) return
    try {
      if (likes) await refreshLikes(false)
      else await receive(offset, await request(offset))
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
    if (likes) {
      try {
        await refreshLikes(force)
      } catch (cause) {
        if (!signal.aborted) error = errorText(cause)
      }
      if (!signal.aborted) indicators()
      return
    }
    await Promise.all([...pages.keys()].map(async offset => {
      try {
        await receive(offset, await request(offset, force))
      } catch (cause) {
        if (!signal.aborted) error = errorText(cause)
      }
    }))
    if (!signal.aborted) indicators()
  }

  async function load(offset: number, force = false) {
    if (loading) return
    loading = true
    failedOffset = undefined
    error = ''
    watchEnd(false)
    list.setAttribute('aria-busy', 'true')
    showMore(list.childElementCount > 0 && offset > 0, true)
    try {
      let batch = await nextPage.read(offset, force)
      while (batch.items.length === 0 && batch.next !== null && !signal.aborted) {
        if (batch.refreshing) await receive(offset, batch)
        offset = batch.next
        batch = await nextPage.read(offset, force)
      }
      await receive(offset, batch)
    } catch (cause) {
      if (signal.aborted) return
      error = errorText(cause)
      failedOffset = offset
      if (cause instanceof ApiError && cause.status === 403) {
        loading = false
        showMore(false, false)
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
          location.reload()
          return
        }
      }
      if (signal.aborted) return
      noticeOverride = '与后台的连接已中断，正在重连…'
      settleProgress()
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
