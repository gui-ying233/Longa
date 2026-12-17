import { api, type DesktopStatus, type Settings, type Shortcut, type ShortcutAction, type ShortcutScope, type Shortcuts } from './api'
import { button, el, errorText, message } from './ui'

const groups: readonly [string, readonly [ShortcutAction, string][]][] = [
  ['播放控制', [['toggle', '播放／暂停'], ['previous', '上一首'], ['next', '下一首']]],
  ['音量', [['volume_up', '音量增加'], ['volume_down', '音量减少']]],
  ['喜欢', [['like', '喜欢当前歌曲'], ['unlike', '取消喜欢当前歌曲']]],
  ['桌面歌词', [['desktop_lyrics', '开关桌面歌词']]],
]

const keys: Record<string, string> = {
  ArrowUp: '↑', ArrowDown: '↓', ArrowLeft: '←', ArrowRight: '→',
  Space: '空格', Enter: '回车', Backspace: '退格',
}

function readChord(event: KeyboardEvent, scope: ShortcutScope): Shortcut | undefined {
  if (!event.code || !/^[a-zA-Z0-9]+$/.test(event.code)
      || /^(Control|Shift|Alt|Meta)(Left|Right)$/.test(event.code)
      || event.code === 'Unidentified') return
  return { scope, code: event.code, ctrl: event.ctrlKey, alt: event.altKey, shift: event.shiftKey, meta: event.metaKey }
}

function label(chord: Shortcut): string {
  const meta = /Mac|iPhone|iPad/.test(navigator.userAgent) ? 'Command' : 'Win'
  const modifiers = [
    chord.ctrl && 'Ctrl', chord.alt && 'Alt', chord.shift && 'Shift', chord.meta && meta,
  ].filter(Boolean)
  const key = keys[chord.code] || chord.code.replace(/^(Key|Digit)/, '')
  return [...modifiers, key].join(' + ')
}

export function shortcutFor(event: KeyboardEvent, bindings: Shortcuts): Shortcut | undefined {
  if (event.defaultPrevented || event.repeat || event.isComposing) return
  const target = event.target
  if (target instanceof Element && target.closest('input, textarea, [contenteditable], [data-shortcut-input]')) return
  const chord = readChord(event, 'web')
  if (!chord) return
  return Object.values(bindings).find(item => item.scope === 'web' && item.code === chord.code
    && item.ctrl === chord.ctrl && item.alt === chord.alt && item.shift === chord.shift && item.meta === chord.meta)
}

export function shortcutSettings(pane: HTMLElement, settings: Settings, signal: AbortSignal, update: (next: Settings) => void): void {
  const draft: Shortcuts = { ...settings.shortcuts }
  const status = message()
  for (const [name, actions] of groups) {
    const section = el('section', 'section')
    const list = el('ul', 'list')
    section.append(el('h2', '', name), list)
    for (const [action, text] of actions) list.append(shortcutRow(action, text))
    pane.append(section)
  }
  const save = button('保存快捷键')
  const actions = el('div', 'settings-actions')
  actions.append(save, status)
  pane.append(actions)
  save.addEventListener('click', () => {
    save.disabled = true
    status.textContent = ''
    void api<Settings>('/settings/shortcuts', draft, signal).then(next => {
      update(next)
      status.textContent = '已保存'
    }, error => {
      if (!signal.aborted) status.textContent = errorText(error)
    }).finally(() => { save.disabled = false })
  })
  void api<DesktopStatus>('/settings/desktop', undefined, signal).then(result => {
    if (!signal.aborted && result.shortcut_error && !status.textContent) status.textContent = result.shortcut_error
  }, () => undefined)
  function shortcutRow(action: ShortcutAction, text: string): HTMLLIElement {
    const row = el('li', 'shortcut-row')
    const heading = el('span', 'shortcut-name', text)
    const record = button('', 'action shortcut-record')
    record.dataset.shortcutInput = ''
    const clear = button('清除', 'text-button')
    clear.setAttribute('aria-label', '清除' + text + '快捷键')
    const scope = el('fieldset', 'shortcut-scope')
    scope.setAttribute('aria-label', text + '生效范围')
    let selectedScope = draft[action]?.scope || 'global'
    let recording = false

    function display(): void {
      const chord = draft[action]
      const description = chord ? label(chord) : '未设置'
      record.textContent = recording ? '按下组合键' : description
      record.setAttribute('aria-label', text + '快捷键，' + record.textContent)
      record.setAttribute('aria-pressed', String(recording))
      scope.hidden = clear.hidden = !chord
    }

    for (const [value, caption] of [['global', '全局'], ['web', '仅 WebUI']] as const) {
      const control = el('input')
      control.type = 'radio'
      control.name = 'scope-' + action
      control.value = value
      control.checked = value === selectedScope
      const option = el('label')
      option.append(control, el('span', '', caption))
      control.addEventListener('change', () => {
        if (!control.checked) return
        selectedScope = value
        const chord = draft[action]
        if (chord) draft[action] = { ...chord, scope: value }
        status.textContent = ''
      })
      scope.append(option)
    }
    record.addEventListener('click', () => {
      recording = !recording
      if (recording) record.focus()
      display()
    })
    record.addEventListener('blur', () => {
      recording = false
      display()
    })
    record.addEventListener('keydown', event => {
      if (!recording || event.key === 'Tab' || event.isComposing || event.repeat) return
      event.preventDefault()
      event.stopPropagation()
      if (event.key === 'Escape' && !event.ctrlKey && !event.altKey && !event.metaKey) {
        recording = false
        display()
        return
      }
      const chord = readChord(event, selectedScope)
      if (chord) {
        draft[action] = chord
        recording = false
        status.textContent = ''
        display()
      }
    })
    clear.addEventListener('click', () => {
      delete draft[action]
      recording = false
      status.textContent = ''
      display()
      record.focus()
    })
    display()
    row.append(heading, record, scope, clear)
    return row
  }
}
