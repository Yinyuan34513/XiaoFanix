/* XiaoFanix · Tauri v2 桥：把播放器期望的 window.roam（原 Electron preload 接口）映射到 Tauri IPC。
   由 Rust 侧 WebviewWindowBuilder::initialization_script 在页面脚本之前注入。 */
;(function () {
  if (window.roam) return
  var listener = null
  var queue = []
  var listening = false
  var calls = []
  function report(msg) {
    try {
      if (window.__TAURI__ && window.__TAURI__.core) window.__TAURI__.core.invoke('roam_debug', { msg: String(msg) }).catch(function () {})
    } catch (e) {}
  }
  window.addEventListener('error', function (e) { report('JS error: ' + (e.message || e) + ' @ ' + (e.filename || '') + ':' + (e.lineno || 0)) })
  window.addEventListener('unhandledrejection', function (e) { report('JS rejection: ' + ((e.reason && (e.reason.stack || e.reason.message)) || e.reason)) })
  function ready() {
    return typeof window.__TAURI__ !== 'undefined' && !!window.__TAURI__.core
  }
  function flush() {
    while (calls.length) {
      var c = calls.shift()
      window.__TAURI__.core.invoke(c[0], c[1]).catch(function (e) {
        console.error('[xiaofanix] ' + c[0], e)
        report('invoke ' + c[0] + ' failed: ' + (e && (e.message || e)))
      })
    }
  }
  function whenReady(fn, tries) {
    if (ready()) return fn()
    if (tries > 0) setTimeout(function () { whenReady(fn, tries - 1) }, 10)
  }
  function call(cmd, args) {
    if (!ready()) {
      calls.push([cmd, args || {}])
      whenReady(flush, 400)
      return
    }
    flush()
    window.__TAURI__.core.invoke(cmd, args || {}).catch(function (e) {
      console.error('[xiaofanix] ' + cmd, e)
      report('invoke ' + cmd + ' failed: ' + (e && (e.message || e)))
    })
  }
  function listen() {
    whenReady(function () {
      if (listening) return
      listening = true
      window.__TAURI__.event.listen('roam', function (ev) {
        var key = ev.payload[0]
        var payload = ev.payload[1]
        if (listener) listener(key, payload)
        else queue.push([key, payload])
      })
    }, 400)
  }
  window.roam = {
    init: function () { call('roam_init') },
    ready: function () { call('roam_ready') },
    status: function (s) { call('roam_status', { s: String(s) }) },
    place: function (p) { call('roam_place', { x: p.x, y: p.y }) },
    hit: function (v) { call('roam_hit', { v: !!v }) },
    pick: function () { call('roam_pick') },
    invite: function () { call('roam_invite') },
    menu: function () { call('roam_menu') },
    debug: function (m) { report(m) },
    receive: function (f) {
      listener = f
      while (queue.length) {
        var q = queue.shift()
        f(q[0], q[1])
      }
    },
  }
  listen()
})()
