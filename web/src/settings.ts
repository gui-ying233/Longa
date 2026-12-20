import { api, ApiError, moveToPort, type DesktopStatus, type OutputDevice, type Profile, type QrState, type Settings } from './api'
import { shortcutSettings } from './shortcuts'
import { button, el, errorText, link, message, page } from './ui'

interface PreferencesContext {
  settings: Settings
  version: string
  profile: Profile | null
  signal: AbortSignal
  update(next: Settings): void
  updateProfile(next: Profile | null): void
}

const sections: readonly [string, string, (pane: HTMLElement, context: PreferencesContext) => void][] = [
  ['/settings', '通用', generalSettings],
  ['/settings/playback', '播放', playbackSettings],
  ['/account', '账户', accountSettings],
  ['/settings/shortcuts', '快捷键', (pane, context) => shortcutSettings(pane, context.settings, context.signal, context.update)],
  ['/settings/network', '网络', networkSettings],
  ['/settings/app', '应用', appSettings],
]

export function settingsPage(context: PreferencesContext, route: string): HTMLElement {
  const [active, heading, render] = sections.find(([href]) => href === route) ?? sections[0]!
  const layout = el('div', 'page settings-layout')
  const nav = el('nav', 'settings-nav')
  nav.setAttribute('aria-label', '设置')
  const list = el('ul')
  for (const [href, title] of sections) {
    const item = el('li')
    const action = link(href, title)
    if (href === active) action.setAttribute('aria-current', 'page')
    item.append(action)
    list.append(item)
  }
  nav.append(el('p', '', '设置'), list)
  const pane = page(heading)
  render(pane, context)
  layout.append(nav, pane)
  return layout
}

function playbackSettings(pane: HTMLElement, context: PreferencesContext): void {
  const form = el('form')
  const audio = section('音频')
  const quality = choice('音质', 'quality', [
    ['standard', '标准'], ['high', '高品质'], ['lossless', '无损'],
  ], context.settings.quality)
  const output = el('div')
  const devicesStatus = message()
  const refresh = button('刷新设备', 'text-button')
  function showDevices(devices: OutputDevice[], selected: string): void {
    const options: [string, string][] = [['', '自动（系统默认）'], ...devices.map((device): [string, string] => [device.id, device.name])]
    const saved = context.settings.output_device
    if (saved && !devices.some(device => device.id === saved.id)) options.push([saved.id, saved.name + '（已断开）'])
    output.replaceChildren(choice('输出设备', 'output_device', options, options.some(([id]) => id === selected) ? selected : ''))
  }
  const saved = context.settings.output_device
  showDevices(saved ? [saved] : [], saved?.id || '')
  const refreshDevices = () => {
    if (refresh.disabled) return
    refresh.disabled = true
    devicesStatus.textContent = ''
    void api<OutputDevice[]>('/settings/output-devices', undefined, context.signal).then(devices => {
      if (!context.signal.aborted) showDevices(devices, value(form, 'output_device'))
    }, error => {
      if (!context.signal.aborted) devicesStatus.textContent = errorText(error)
    }).finally(() => { refresh.disabled = false })
  }
  refresh.addEventListener('click', refreshDevices)
  window.addEventListener('focus', refreshDevices, { signal: context.signal })
  const skip = section('自动跳过')
  const unavailable = preferenceToggle('无法播放的曲目', context.settings.skip_unavailable)
  const previews = preferenceToggle('仅可试听的曲目', context.settings.skip_previews)
  skip.append(unavailable.label, previews.label)
  audio.append(quality, output, refresh, devicesStatus)
  form.append(audio, skip)
  savePreferences(form, context, '保存设置', () => ({
    quality: value(form, 'quality'), output_device: value(form, 'output_device'),
    skip_unavailable: unavailable.input.checked, skip_previews: previews.input.checked,
  }))
  pane.append(form)
  refreshDevices()
}

function networkSettings(pane: HTMLElement, context: PreferencesContext): void {
  const network = section('代理')
  const form = el('form')
  form.autocomplete = 'off'
  const proxy = choice('连接方式', 'proxy', [
    ['off', '关闭'], ['system', '系统代理'], ['custom', '指定代理'],
  ], context.settings.proxy.mode)
  const custom = el('div', 'proxy-fields')
  const address = field('代理地址', 'address', context.settings.proxy.address)
  address.input.placeholder = 'http://127.0.0.1:7890'
  address.input.autocapitalize = 'off'
  address.input.spellcheck = false
  const username = field('用户名', 'username', context.settings.proxy.username)
  const password = field('密码', 'proxy-password', '', 'password')
  password.input.autocomplete = 'new-password'
  const onDemand = preferenceToggle('按需代理', context.settings.proxy.on_demand)
  const routing = el('p', 'settings-hint', '直连遇到地区限制或只返回音源 404 时，通过代理重试该曲。')
  routing.id = 'proxy-routing'
  onDemand.input.setAttribute('aria-describedby', routing.id)
  custom.append(address.label, username.label, password.label)
  const updateProxyFields = () => {
    custom.hidden = value(form, 'proxy') !== 'custom'
    onDemand.input.disabled = value(form, 'proxy') === 'off'
  }
  proxy.addEventListener('change', updateProxyFields)
  form.append(proxy, custom, onDemand.label, routing)
  updateProxyFields()
  savePreferences(form, context, '保存代理设置', () => ({
    proxy: {
      mode: value(form, 'proxy'), address: address.input.value, username: username.input.value,
      on_demand: onDemand.input.checked,
    },
    proxy_password: password.input.value || undefined,
  }), () => { password.input.value = '' })
  network.append(form)

  const access = section('访问 WebUI')
  const portForm = el('form')
  const portRow = el('div', 'settings-field-action')
  const port = field('优先端口', 'port', String(context.settings.port), 'number')
  port.input.min = '1'
  port.input.max = '65535'
  port.input.step = '1'
  port.input.required = true
  const change = button('更改端口')
  change.type = 'submit'
  const portState = message()
  portRow.append(port.label, change)
  portForm.append(portRow, portState)
  portForm.addEventListener('submit', event => {
    event.preventDefault()
    const preferred = port.input.valueAsNumber
    void busy(change, portState, '正在切换端口…', async () => {
      const result = await api<{ port: number }>('/settings/port', { port: preferred }, context.signal)
      context.settings = { ...context.settings, port: preferred }
      context.update(context.settings)
      return moveToPort(result.port) ? null : '当前使用端口 ' + result.port
    })
  })
  const reverseForm = el('form')
  const allowed = el('label', 'field')
  const origins = el('textarea')
  origins.rows = 2
  origins.spellcheck = false
  origins.autocapitalize = 'off'
  origins.placeholder = 'http://music.local:8080'
  origins.value = context.settings.http_origins.join('\n')
  allowed.append(el('span', '', '允许的 HTTP 地址，每行一个'), origins)
  reverseForm.append(allowed)
  savePreferences(reverseForm, context, '保存访问地址', () => ({
    http_origins: origins.value.split('\n').map(value => value.trim()).filter(Boolean),
  }), () => { origins.value = context.settings.http_origins.join('\n') })
  access.append(portForm, el('h3', 'settings-subheading', '反向代理'),
    el('p', 'settings-hint', 'HTTPS 反向代理可以直接访问。'), reverseForm)
  pane.append(network, access)
}

function savePreferences(
  form: HTMLFormElement, context: PreferencesContext, title: string, body: () => object, after?: () => void,
): void {
  const save = button(title)
  save.type = 'submit'
  const status = message()
  const actions = el('div', 'settings-actions')
  actions.append(save, status)
  form.append(actions)
  form.addEventListener('submit', event => {
    event.preventDefault()
    void busy(save, status, '正在保存…', async () => {
      const next = await api<Settings>('/settings', body(), context.signal)
      context.settings = next
      context.update(next)
      after?.()
      return '已保存'
    })
  })
}

function generalSettings(pane: HTMLElement, context: PreferencesContext): void {
  const display = section('显示')
  const theme = choice('主题', 'theme', [
    ['system', '跟随系统'], ['light', '浅色'], ['dark', '深色'],
  ], context.settings.theme)
  const launch = section('启动')
  const lyrics = preferenceToggle('桌面歌词', context.settings.desktop_lyrics)
  const startup = preferenceToggle('开机自启', false)
  const openWeb = preferenceToggle('启动后打开 WebUI', context.settings.open_web_on_start)
  const displayState = message()
  const startupState = message()
  const startupHint = message()
  display.append(theme, lyrics.label, displayState)
  launch.append(startup.label, startupHint, openWeb.label, startupState)
  pane.append(display, launch)
  let current: DesktopStatus | undefined
  lyrics.input.disabled = true
  startup.input.disabled = true

  function render(status: DesktopStatus): void {
    current = status
    lyrics.input.checked = status.desktop_lyrics
    startup.input.checked = status.auto_start === 'on' || status.auto_start === 'requires_approval'
    lyrics.input.disabled = false
    startup.input.disabled = status.auto_start === 'unavailable'
    startupHint.textContent = status.auto_start === 'requires_approval'
      ? '在系统设置的「登录项」允许 Longa' : status.auto_start === 'unavailable'
        ? '从安装的 Longa 启动后可以设置自启' : ''
    context.settings = { ...context.settings, desktop_lyrics: status.desktop_lyrics }
    context.update(context.settings)
  }
  function listen(setting: 'lyrics' | 'startup', input: HTMLInputElement, status: HTMLElement): void {
    input.addEventListener('change', () => {
      const enabled = input.checked
      lyrics.input.disabled = true
      startup.input.disabled = true
      status.textContent = ''
      void api<DesktopStatus>('/settings/desktop', { setting, enabled }, context.signal).then(render, error => {
        if (context.signal.aborted) return
        if (current) render(current)
        status.textContent = errorText(error)
      })
    })
  }
  listen('lyrics', lyrics.input, displayState)
  listen('startup', startup.input, startupState)
  function saveGeneral(body: object, status: HTMLElement, restore: () => void): void {
    theme.disabled = openWeb.input.disabled = true
    status.textContent = ''
    void api<Settings>('/settings', body, context.signal).then(next => {
      context.settings = next
      context.update(next)
    }, error => {
      if (context.signal.aborted) return
      restore()
      status.textContent = errorText(error)
    }).finally(() => { theme.disabled = openWeb.input.disabled = false })
  }
  theme.addEventListener('change', event => {
    if (!(event.target instanceof HTMLInputElement)) return
    saveGeneral({ theme: event.target.value }, displayState, () => {
      const radio = theme.querySelector<HTMLInputElement>(`input[value="${context.settings.theme}"]`)
      if (radio) radio.checked = true
    })
  })
  openWeb.input.addEventListener('change', () => {
    saveGeneral({ open_web_on_start: openWeb.input.checked }, startupState, () => {
      openWeb.input.checked = context.settings.open_web_on_start
    })
  })
  window.addEventListener('longa:desktop-lyrics', event => {
    if (!(event instanceof CustomEvent) || typeof event.detail !== 'boolean') return
    lyrics.input.checked = event.detail
    if (current) current = { ...current, desktop_lyrics: event.detail }
  }, { signal: context.signal })
  const refresh = () => {
    void api<DesktopStatus>('/settings/desktop', undefined, context.signal).then(render, error => {
      if (!context.signal.aborted) startupState.textContent = errorText(error)
    })
  }
  window.addEventListener('focus', refresh, { signal: context.signal })
  refresh()
}

function preferenceToggle(text: string, checked: boolean): { label: HTMLLabelElement; input: HTMLInputElement } {
  const label = el('label', 'preference-toggle')
  const input = el('input')
  input.type = 'checkbox'
  input.checked = checked
  label.append(el('span', '', text), input)
  return { label, input }
}

type UpdateProgress =
  | { status: 'idle' | 'downloading' | 'preparing' | 'restarting' }
  | { status: 'updated'; version: string }
  | { status: 'failed'; error: string }

function appSettings(pane: HTMLElement, context: PreferencesContext): void {
  const updates = section('更新')
  const version = el('span', 'muted', '当前版本 ' + context.version)
  const check = button('检查更新', 'text-button')
  const checkState = message()
  const downloads = el('div')
  const checkActions = el('div', 'settings-line')
  checkActions.append(version, check)
  updates.append(checkActions, checkState, downloads)
  let checkingProgress = false
  function updateFailed(error: string): void {
    checkState.textContent = error
    if (downloads.querySelector('a')) return
    const releases = link('https://github.com/gui-ying233/Longa/releases', '查看发布', 'text-button')
    releases.target = '_blank'
    releases.rel = 'noreferrer'
    downloads.append(releases)
  }
  async function watchUpdate(progress: UpdateProgress): Promise<void> {
    if (checkingProgress) return
    checkingProgress = true
    try {
      while (!context.signal.aborted) {
        if (progress.status === 'idle') return
        if (progress.status === 'failed') { updateFailed(progress.error); return }
        if (progress.status === 'updated') {
          checkState.textContent = '已更新到 ' + progress.version
          downloads.replaceChildren()
          return
        }
        check.disabled = true
        checkState.textContent = progress.status === 'downloading' ? '正在下载更新…'
          : progress.status === 'preparing' ? '正在验证并准备安装…' : '正在安装并重启…'
        await new Promise(resolve => window.setTimeout(resolve, 700))
        if (context.signal.aborted) return
        try {
          progress = await api<UpdateProgress>('/settings/update/progress', undefined, context.signal)
        } catch (error) {
          if (error instanceof ApiError && !context.signal.aborted) {
            if (error.status === 401) return
            updateFailed(error.message)
            return
          }
        }
      }
    } finally {
      checkingProgress = false
      check.disabled = false
    }
  }
  void api<UpdateProgress>('/settings/update/progress', undefined, context.signal)
    .then(watchUpdate, () => undefined)
  check.addEventListener('click', () => {
    void busy(check, checkState, '正在检查…', async () => {
      downloads.replaceChildren()
      const result = await api<{
        status: 'not_published' | 'current' | 'available'
        version?: string; download?: boolean
      }>('/settings/update', undefined, context.signal)
      if (result.status === 'not_published') return '暂无发布版本'
      if (result.status === 'current') return '当前已是最新版本'
      if (!result.download) return '有新版本 ' + result.version + '，此系统的安装包尚未发布'
      const install = button('更新并重启')
      install.addEventListener('click', () => {
        install.disabled = check.disabled = true
        void api<UpdateProgress>('/settings/update', {}, context.signal).then(watchUpdate, error => {
          check.disabled = false
          if (!context.signal.aborted) updateFailed(errorText(error))
        }).finally(() => { install.disabled = false })
      })
      downloads.append(install)
      return '有新版本 ' + result.version
    })
  })

  const service = section('后台')
  const restart = button('重启后台', 'text-button')
  const reset = button('恢复默认设置', 'text-button')
  const quit = button('退出 Longa', 'text-button')
  const status = message()
  const actions = el('div', 'settings-actions')
  actions.append(restart, reset, quit)
  service.append(actions, status)
  restart.addEventListener('click', () => {
    void busy(restart, status, '正在重启…', async () => {
      await api('/settings/restart', {}, context.signal)
      return '后台已重启'
    })
  })
  reset.addEventListener('click', () => {
    void busy(reset, status, '正在恢复默认设置…', async () => {
      const { active_port, ...next } = await api<Settings & { active_port: number }>('/settings/reset', {}, context.signal)
      context.settings = next
      context.update(next)
      downloads.replaceChildren()
      checkState.textContent = ''
      return moveToPort(active_port) ? null : '已恢复默认设置'
    })
  })
  quit.addEventListener('click', () => {
    void busy(quit, status, '正在退出…', async () => {
      await api('/quit', {}, context.signal)
      return 'Longa 已退出'
    })
  })
  pane.append(updates, service)
}

function accountSettings(pane: HTMLElement, context: PreferencesContext): void {
  const body = el('div')
  pane.append(body)
  render(context.profile)

  function render(profile: Profile | null): void {
    body.replaceChildren()
    if (profile) {
      const account = section('网易云音乐')
      const name = el('span', '', profile.name)
      const logout = button('退出登录')
      const status = message()
      logout.addEventListener('click', () => {
        void busy(logout, status, '正在退出登录…', async () => {
          await api('/account/logout', {}, context.signal)
          context.updateProfile(null)
          render(null)
          return ''
        })
      })
      const actions = el('div', 'settings-line')
      actions.append(name, logout)
      account.append(actions, status)
      body.append(account)
      return
    }

    const scan = section('扫码登录')
    const start = button('生成二维码')
    const image = el('img', 'qr')
    image.alt = '用网易云音乐扫描此二维码'
    image.hidden = true
    const scanStatus = message()
    scan.append(start, image, scanStatus)
    let requestId = 0
    start.addEventListener('click', () => {
      const own = ++requestId
      void busy(start, scanStatus, '正在生成二维码…', async () => {
        const state = await api<QrState>('/account/qr', {}, context.signal)
        updateQr(own, state)
        return null
      })
    })
    void api<QrState>('/account/qr', undefined, context.signal).then(state => {
      if (requestId === 0 && (state.status === 'waiting' || state.status === 'scanned')) updateQr(0, state)
    }, () => undefined)

    function updateQr(own: number, state: QrState): void {
      if (context.signal.aborted || own !== requestId) return
      if (state.image && state.image !== image.getAttribute('src')) image.src = state.image
      image.hidden = !state.image
      start.textContent = state.status === 'idle' ? '生成二维码' : '更换二维码'
      switch (state.status) {
        case 'idle': scanStatus.textContent = ''; break
        case 'waiting': scanStatus.textContent = '请用网易云音乐扫描二维码'; break
        case 'scanned': scanStatus.textContent = '请在手机上确认登录'; break
        case 'expired': scanStatus.textContent = '二维码已过期'; break
        case 'failed': scanStatus.textContent = state.error || '扫码失败，请重试'; break
        case 'confirmed':
          void api<{ profile: Profile }>('/account', undefined, context.signal).then(result => {
            if (own === requestId) {
              context.updateProfile(result.profile)
              render(result.profile)
            }
          }, error => { if (!context.signal.aborted) scanStatus.textContent = errorText(error) })
          break
      }
      if (state.status === 'waiting' || state.status === 'scanned') {
        window.setTimeout(() => {
          if (!context.signal.aborted && own === requestId && body.contains(scan)) {
            void api<QrState>('/account/qr', undefined, context.signal).then(
              next => updateQr(own, next),
              error => { if (!context.signal.aborted) scanStatus.textContent = errorText(error) },
            )
          }
        }, 1200)
      }
    }

    const cookie = section('Cookie 登录')
    const form = el('form')
    form.autocomplete = 'off'
    const fieldValue = field('网易云音乐 Cookie', 'cookie', '', 'password')
    fieldValue.input.placeholder = 'MUSIC_U=…'
    fieldValue.input.autocomplete = 'new-password'
    fieldValue.input.required = true
    const submit = button('登录')
    submit.type = 'submit'
    const state = message()
    form.append(fieldValue.label, submit, state)
    form.addEventListener('submit', event => {
      event.preventDefault()
      const value = fieldValue.input.value
      fieldValue.input.value = ''
      void busy(submit, state, '正在验证…', async () => {
        const result = await api<{ profile: Profile }>('/account/cookie', { cookie: value }, context.signal)
        requestId++
        context.updateProfile(result.profile)
        render(result.profile)
        return ''
      })
    })
    cookie.append(form)
    body.append(scan, cookie)
  }
}

function section(title: string): HTMLElement {
  const group = el('section', 'section')
  group.append(el('h2', '', title))
  return group
}

function field(title: string, name: string, text: string, type = 'text') {
  const label = el('label', 'field')
  const input = el('input')
  input.type = type
  input.name = name
  input.value = text
  label.append(el('span', '', title), input)
  return { label, input }
}

function choice(title: string, name: string, options: [string, string][], current: string) {
  const field = el('fieldset', 'choice')
  const row = el('div', 'choice-options')
  for (const [value, text] of options) {
    const input = el('input')
    input.type = 'radio'
    input.name = name
    input.value = value
    input.checked = value === current
    const label = el('label')
    label.append(input, el('span', '', text))
    row.append(label)
  }
  field.append(el('legend', '', title), row)
  return field
}

function value(form: HTMLFormElement, name: string): string {
  return String(new FormData(form).get(name) || '')
}

async function busy(
  control: HTMLButtonElement, status: HTMLElement, during: string,
  work: () => Promise<string | null>,
): Promise<void> {
  control.disabled = true
  status.textContent = during
  try {
    const result = await work()
    if (result !== null) status.textContent = result
  } catch (error) {
    status.textContent = errorText(error)
  } finally {
    control.disabled = false
  }
}
