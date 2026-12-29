// The app's own commands are governed by capabilities like plugin commands
// are: with an app manifest, a command no capability grants is refused
// (capabilities/default.json grants these to the main window). Without
// one, Tauri lets any local content call every registered command.
fn main() {
  tauri_build::try_build(
    tauri_build::Attributes::new().app_manifest(
      tauri_build::AppManifest::new().commands(&[
        "get_backend_url",
        "set_backend_url",
        "companion_update",
        "companion_notify",
        "companion_requests",
        "companion_away",
        "take_link",
        "quick_ask_held",
        "quick_ask_hide",
        "quick_ask_show",
        "quick_ask_focus",
        "quick_ask_open",
        "desk_pet_update",
        "desk_pet_status",
        "desk_pet_set",
        "desk_pet_view",
        "desk_pet_open",
        "desk_pet_drag",
      ]),
    ),
  )
  .expect("failed to run tauri-build");
}
