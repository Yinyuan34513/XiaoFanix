/* 爱心邀请窗口：invitation.mjs 通过 window.answer(choice) 回传结果，这里转给 Rust。 */
window.answer = function (value) {
  var send = function () {
    window.__TAURI__.core.invoke('roam_answer', { value: String(value) }).catch(function (e) {
      console.error('[xiaofanix] answer', e)
    })
  }
  if (window.__TAURI__ && window.__TAURI__.core) send()
  else setTimeout(function () { window.answer(value) }, 10)
}
