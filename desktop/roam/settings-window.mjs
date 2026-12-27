// 设置窗口（惰性加载界面）：只在从托盘菜单「设置…」打开时才由归档经本机 HTTP 加载。
// 通过 Tauri IPC 调用 Rust 侧配置系统：roam_config_get / roam_config_set。
const invoke = (cmd, args) => window.__TAURI__.core.invoke(cmd, args || {})
const $ = (s) => document.querySelector(s)
const statusEl = $('#status')

function setStatus(text, kind) {
  if (!statusEl) return
  statusEl.textContent = text
  statusEl.className = kind || ''
}

function render(cfg) {
  if (!cfg) return
  for (const id of ['dialogues', 'react', 'autoSleep', 'intro', 'onTop']) {
    const el = document.getElementById(id)
    if (el) el.checked = !!cfg[id]
  }
  const vol = $('#volume')
  if (vol) vol.value = String(cfg.volume)
  for (const b of document.querySelectorAll('#mode button')) b.classList.toggle('on', b.dataset.v === cfg.mode)
  for (const b of document.querySelectorAll('#size button')) b.classList.toggle('on', Number(b.dataset.v) === Number(cfg.w))
}

async function save(patch) {
  setStatus('保存中…', 'busy')
  try {
    const cfg = await invoke('roam_config_set', { patch })
    render(cfg)
    setStatus('已保存')
    invoke('roam_debug', { msg: 'settings:saved ' + JSON.stringify(cfg) }).catch(() => {})
  } catch (e) {
    console.error('[xiaofanix] settings save', e)
    setStatus('保存失败', 'err')
  }
}

function bind() {
  for (const id of ['dialogues', 'react', 'autoSleep', 'intro', 'onTop']) {
    const el = document.getElementById(id)
    if (el) el.addEventListener('change', () => save({ [id]: !!el.checked }))
  }
  const vol = $('#volume')
  if (vol) vol.addEventListener('change', () => save({ volume: Number(vol.value) }))
  for (const b of document.querySelectorAll('#mode button')) b.addEventListener('click', () => save({ mode: b.dataset.v }))
  for (const b of document.querySelectorAll('#size button')) b.addEventListener('click', () => save({ w: Number(b.dataset.v) }))
  // 菜单里改过配置后切回本窗口时刷新一次
  window.addEventListener('focus', () => {
    invoke('roam_config_get').then(render).catch(() => {})
  })
}

async function boot() {
  try {
    const cfg = await invoke('roam_config_get')
    render(cfg)
    setStatus('已保存')
    invoke('roam_debug', { msg: 'settings:loaded ' + JSON.stringify(cfg) }).catch(() => {})
  } catch (e) {
    console.error('[xiaofanix] settings load', e)
    setStatus('读取失败', 'err')
  }
  bind()
}

// 远程 http 页面里 __TAURI__ 可能稍晚注入，等就绪后再启动
function waitTauri(tries) {
  if (window.__TAURI__ && window.__TAURI__.core) return boot()
  if (tries > 0) setTimeout(() => waitTauri(tries - 1), 15)
  else setStatus('未连接', 'err')
}
waitTauri(200)