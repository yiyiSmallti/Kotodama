#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
use nsh_platform_linux as platform;
#[cfg(target_os = "macos")]
use nsh_platform_macos as platform;
#[cfg(target_os = "windows")]
use nsh_platform_windows as platform;

fn main() -> impl std::process::Termination {
    platform::run_app(
        platform::AppSource::Rust(platform::Root::of::<kotodama_app::App>()),
        platform::AppOptions {
            title: "Kotodama".into(),
            #[cfg(target_os = "macos")]
            activation_policy: platform::ActivationPolicy::Accessory,
            app_id: "dev.kotodama.app".into(),
            #[cfg(not(target_os = "macos"))]
            single_instance: true,
            ..Default::default()
        },
    )
}
