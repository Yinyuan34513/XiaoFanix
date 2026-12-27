/* 选落脚点窗口：点击发送 picked，右键 / Esc 取消（对应原 Electron choose.cjs）。 */
;(function () {
  function send(x, y) {
    if (window.__TAURI__ && window.__TAURI__.core)
      window.__TAURI__.core.invoke('roam_picked', { x: x, y: y }).catch(function () {})
    else setTimeout(function () { send(x, y) }, 10)
  }
  addEventListener('pointerdown', function (e) {
    if (e.button === 0) send(e.clientX, e.clientY)
    else send(null, null)
  })
  addEventListener('keydown', function (e) {
    if (e.key === 'Escape') send(null, null)
  })
})()
