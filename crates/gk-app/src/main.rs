//! GitKwaken entry point. The same executable doubles as git's askpass
//! helper: when git runs it with `GITKWAKEN_ASKPASS` set, it forwards the
//! prompt to the running GUI and exits without opening a window.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod contrast;
mod dialogs;
mod icons;
mod keymap;
mod lore;
#[cfg(windows)]
mod shell_integration;
mod startup;
mod tab;
mod theme;
mod update;
mod util;
mod views;

fn main() {
    startup::init();
    if let Some(code) = gk_askpass::client_main() {
        std::process::exit(code);
    }
    // Installer hooks (MSI custom actions): Explorer verbs and App Paths.
    #[cfg(windows)]
    if let Some(code) = shell_integration::run_from_args() {
        std::process::exit(code);
    }
    // No-op unless built with `--features profile` (Tracy).
    gk_core::profiling::init();
    // Removes the previous executable left behind by a self-update.
    gk_update::cleanup_old();
    // For the relaunch after an update, read before anything replaces the file: on Linux
    // current_exe() follows the running image (to `<exe>.old`, or "<exe> (deleted)").
    let self_exe = std::env::current_exe();
    // MSI installs: re-create Explorer keys the installer could not write (background).
    #[cfg(windows)]
    shell_integration::heal_in_background();
    let settings = gk_settings::Settings::load();
    if let Some(git) = &settings.git_path {
        // gk-cli honors this override for every git invocation.
        unsafe { std::env::set_var("GITKWAKEN_GIT", git) };
    }
    let w = &settings.window;
    let options = gk_dx11::Options {
        title: "GitKwaken".into(),
        size: w.size,
        min_size: [800.0, 500.0],
        vsync: true,
        icon_rgba: window_icon(),
        maximized: w.maximized,
        position: w.position,
        // packaging/linux/gitkwaken.desktop
        app_id: Some("gitkwaken".into()),
        // SourceTree-style caption: the menu bar carries the window buttons.
        // GITKWAKEN_SYSTEM_FRAME=1 brings the system title bar back.
        custom_frame: std::env::var_os("GITKWAKEN_SYSTEM_FRAME").is_none(),
    };
    let initial_paths: Vec<std::path::PathBuf> = std::env::args_os()
        .skip(1)
        .map(std::path::PathBuf::from)
        .collect();
    let staged: update::Staged = Default::default();
    let staged_app = staged.clone();
    if let Err(e) = gk_dx11::run(options, move |ctx| {
        Box::new(app::GkApp::new(ctx, settings, initial_paths, staged_app))
    }) {
        // Visible when started from a terminal (Linux, macOS, debug builds on Windows).
        eprintln!("GitKwaken: failed to start: {e:#}");
        let _ = rfd::MessageDialog::new()
            .set_title("GitKwaken")
            .set_description(format!("Failed to start: {e:#}"))
            .set_level(rfd::MessageLevel::Error)
            .show();
    }
    gk_lore::client::stop_listening();
    // Nothing staged: a package manager already installed the update (pacman).
    let applied = match staged.lock().take() {
        Some(p) => gk_update::apply_on_exit(&p).is_ok(),
        None => true,
    };
    if applied
        && update::RESTART.load(std::sync::atomic::Ordering::SeqCst)
        && std::env::var_os("GITKWAKEN_NO_RELAUNCH").is_none()
        && let Ok(exe) = self_exe
    {
        // Start the new version with the same arguments; test-only hooks are not inherited.
        let mut cmd = std::process::Command::new(exe);
        cmd.args(std::env::args_os().skip(1));
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("GK_DX11_") {
                cmd.env_remove(k);
            }
        }
        let _ = cmd.spawn();
    }
}

fn window_icon() -> Option<(Vec<u8>, u32, u32)> {
    let bytes: &[u8] = include_bytes!("../../../assets/icon-256.png");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba {
        return None;
    }
    buf.truncate(info.buffer_size());
    Some((buf, info.width, info.height))
}
