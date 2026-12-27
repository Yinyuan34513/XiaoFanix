fn main() {
  // XiaoFanix：为自定义命令生成 ACL 权限（allow-roam-*），供 http://127.0.0.1:* 远程上下文能力引用。
  let manifest = tauri_build::AppManifest::new().commands(&[
    "roam_debug",
    "roam_init",
    "roam_ready",
    "roam_status",
    "roam_place",
    "roam_hit",
    "roam_pick",
    "roam_invite",
    "roam_menu",
    "roam_answer",
    "roam_picked",
    "roam_config_get",
    "roam_config_set",
  ]);
  tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest)).expect("failed to run tauri-build");
}
