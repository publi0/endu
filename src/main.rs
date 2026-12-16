#[macro_use]
mod i18n;
mod app_paths;
mod app_settings;
mod app_window;
mod appearance;
mod audio;
mod clamshell;
mod context;
mod desktop;
mod desktop_ui;
mod dictation;
mod dictation_audio;
mod dictation_indicator;
mod doorbell;
mod events;
mod feedback;
mod history;
mod hud_model;
mod hud_settings;
mod hud_settings_view;
mod instance;
mod interaction_settings;
mod listener;
mod login_item;
mod microphone;
mod microphone_priority_view;
mod model_options_view;
mod nav_icons;
mod onboarding;
mod openrouter;
mod paste;
mod pipeline;
mod platform;
// Native interface pieces keep their crate-root paths.
#[cfg(target_os = "macos")]
use platform::overlay_visibility;
use platform::{hud_screen, paste_notice, permission_guide, update_check};
mod post_processing;
mod post_processing_view;
mod preferences_transfer;
mod providers;
mod providers_view;
mod recording_environment;
mod recording_recovery;
mod semver;
mod sound_settings_view;
mod start_cue;
mod status_item;
mod suppression;
mod text_input;
mod vocabulary;
mod vocabulary_view;
mod volume_fade;

use std::sync::atomic::AtomicBool;

use color_eyre::Result;

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(version, about = "Voice dictation with native speech providers")]
struct Cli {
    /// Start quietly in the background without opening the window (desktop login autostart).
    #[arg(long)]
    autostart: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Verify vocabulary parameter support using a short built-in sample.
    ValidateVocabulary,
    /// Toggle dictation on a running Endu instance (for rootless Wayland shortcuts).
    #[cfg(target_os = "linux")]
    Toggle,
    /// Cancel active dictation on a running Endu instance.
    #[cfg(target_os = "linux")]
    Cancel,
    /// Quit the running Endu instance cleanly.
    #[cfg(target_os = "linux")]
    Quit,
    /// Run the desktop app (the default).
    App {
        /// Override the configured microphone preference order.
        #[arg(long)]
        device: Option<String>,
        /// Preview the dictation HUD without starting recognition.
        #[arg(long)]
        preview_dictation: bool,
        /// Start quietly in the background without opening the window (desktop login autostart).
        #[arg(long)]
        autostart: bool,
    },
    /// Launch an isolated, deterministic UI preview without app services.
    Preview {
        /// UI surface to open.
        #[arg(value_enum)]
        target: AppPreviewTarget,
        /// Show missing post-onboarding permissions in Settings.
        #[arg(long)]
        permissions_missing: bool,
        /// Open the explicit history retention choices in the History preview.
        #[arg(long)]
        open_history_retention: bool,
        /// Position override for the isolated dictation-hud preview.
        #[arg(long, value_enum)]
        hud_position: Option<hud_settings::HudPosition>,
        /// Recording color override for the isolated dictation-hud preview.
        #[arg(long, value_enum)]
        recording_color: Option<hud_settings::HudColor>,
        /// Transcription color override for the isolated dictation-hud preview.
        #[arg(long, value_enum)]
        transcription_color: Option<hud_settings::HudColor>,
        #[arg(long, value_enum)]
        hud_size: Option<hud_settings::HudSize>,
        #[arg(long, value_enum)]
        hud_brightness: Option<hud_settings::HudBrightness>,
        #[arg(long, value_parser = clap::value_parser!(u16).range(0..=160))]
        hud_distance: Option<u16>,
        /// Light or dark override for the preview window, or the HUD in dictation-hud.
        #[arg(long, value_enum)]
        appearance: Option<appearance::Appearance>,
        /// Interface language for the preview window (default: English).
        #[arg(long, value_enum)]
        language: Option<i18n::LanguagePreference>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum AppPreviewTarget {
    DictationHud,
    PasteNotice,
    Onboarding,
    Settings,
    Microphone,
    Models,
    Providers,
    PostProcessing,
    Hud,
    History,
    Statistics,
}

fn main() -> Result<()> {
    platform::app::attach_parent_console();
    color_eyre::install()?;
    let cli = Cli::parse();
    let top_autostart = cli.autostart;
    let command = cli.command.unwrap_or(Command::App {
        device: None,
        preview_dictation: false,
        autostart: top_autostart,
    });
    // Handle lightweight Linux control-socket commands before initializing
    // file logging so shortcut invocations (`endu toggle`) never rotate
    // `process.log` out from under the running daemon.
    #[cfg(target_os = "linux")]
    match command {
        Command::Toggle => return platform::control_socket::send_command("toggle"),
        Command::Cancel => return platform::control_socket::send_command("cancel"),
        Command::Quit => return platform::control_socket::send_command("quit"),
        _ => {}
    }
    let log_dir = app_paths::init_process_logging(&SHUTDOWN)?;
    let event_path = log_dir.join("live.ndjson");
    match command {
        Command::ValidateVocabulary => {
            let config = openrouter::load_config()?;
            for (model, status) in openrouter::vocabulary_support::validate(&config, true) {
                println!("{model}: {status}");
            }
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Command::Toggle | Command::Cancel | Command::Quit => unreachable!(),
        Command::App {
            device,
            preview_dictation,
            autostart,
        } => {
            platform::app::complete_startup_notification();
            let autostart = autostart || top_autostart;
            let _instance = match instance::acquire("listener") {
                Ok(guard) => guard,
                Err(error) => {
                    #[cfg(target_os = "linux")]
                    if autostart {
                        return Ok(());
                    }
                    #[cfg(target_os = "linux")]
                    if !preview_dictation && platform::control_socket::send_command("show").is_ok()
                    {
                        return Ok(());
                    }
                    return Err(error);
                }
            };
            let launch = if preview_dictation {
                desktop::Launch::DictationHudPreview(hud_settings::HudPreferences::default())
            } else {
                desktop::Launch::App(desktop::ListenerConfig {
                    event_path,
                    device,
                    autostart,
                })
            };
            desktop::run(&SHUTDOWN, launch)
        }
        Command::Preview {
            target,
            permissions_missing,
            open_history_retention,
            hud_position,
            recording_color,
            transcription_color,
            hud_size,
            hud_brightness,
            hud_distance,
            appearance,
            language,
        } => {
            if (hud_position.is_some()
                || recording_color.is_some()
                || transcription_color.is_some()
                || hud_size.is_some()
                || hud_brightness.is_some()
                || hud_distance.is_some())
                && !matches!(target, AppPreviewTarget::DictationHud)
            {
                color_eyre::eyre::bail!("HUD appearance options require preview dictation-hud");
            }
            let pane = match target {
                AppPreviewTarget::DictationHud => {
                    let defaults = hud_settings::HudPreferences::default();
                    return desktop::run(
                        &SHUTDOWN,
                        desktop::Launch::DictationHudPreview(hud_settings::HudPreferences {
                            position: hud_position.unwrap_or(defaults.position),
                            recording_color: recording_color.unwrap_or(defaults.recording_color),
                            transcription_color: transcription_color
                                .unwrap_or(defaults.transcription_color),
                            size: hud_size.unwrap_or(defaults.size),
                            brightness: hud_brightness.unwrap_or(defaults.brightness),
                            edge_distance: hud_distance.unwrap_or(defaults.edge_distance),
                            appearance: appearance.unwrap_or(defaults.appearance),
                            ..defaults
                        }),
                    );
                }
                AppPreviewTarget::PasteNotice => {
                    return desktop::run(&SHUTDOWN, desktop::Launch::PasteNoticePreview);
                }
                AppPreviewTarget::Onboarding | AppPreviewTarget::Settings => {
                    app_window::PreviewPane::Settings
                }
                AppPreviewTarget::History => app_window::PreviewPane::History,
                AppPreviewTarget::Models => app_window::PreviewPane::Models,
                AppPreviewTarget::Providers => app_window::PreviewPane::Providers,
                AppPreviewTarget::PostProcessing => app_window::PreviewPane::PostProcessing,
                AppPreviewTarget::Microphone => app_window::PreviewPane::Microphone,
                AppPreviewTarget::Hud => app_window::PreviewPane::Hud,
                AppPreviewTarget::Statistics => app_window::PreviewPane::Statistics,
            };
            desktop::run(
                &SHUTDOWN,
                desktop::Launch::Shell(app_window::AppWindowPreview {
                    pane,
                    onboarding: matches!(target, AppPreviewTarget::Onboarding),
                    permissions_missing,
                    open_history_retention,
                    appearance: appearance.unwrap_or_default(),
                    language: language.unwrap_or(i18n::LanguagePreference::English),
                }),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Cli, Command};
    use clap::Parser;

    #[test]
    fn no_subcommand_runs_the_app_and_previews_parse() {
        assert!(Cli::try_parse_from(["hex"]).unwrap().command.is_none());
        let top_autostart = Cli::try_parse_from(["hex", "--autostart"]).unwrap();
        assert!(top_autostart.autostart);
        assert!(top_autostart.command.is_none());
        assert!(matches!(
            Cli::try_parse_from(["hex", "app", "--autostart"])
                .unwrap()
                .command,
            Some(Command::App {
                autostart: true,
                ..
            })
        ));
        assert!(matches!(
            Cli::try_parse_from(["hex", "preview", "settings", "--permissions-missing"])
                .unwrap()
                .command,
            Some(Command::Preview {
                permissions_missing: true,
                ..
            })
        ));
        assert!(Cli::try_parse_from(["hex", "preview", "statistics"]).is_ok());
        assert!(Cli::try_parse_from(["hex", "preview", "paste-notice"]).is_ok());
        assert!(Cli::try_parse_from(["hex", "preview", "hud"]).is_ok());
        assert!(Cli::try_parse_from(["hex", "preview", "microphone"]).is_ok());
        assert!(Cli::try_parse_from(["hex", "preview", "post-processing"]).is_ok());
        assert!(matches!(
            Cli::try_parse_from(["hex", "preview", "models"])
                .unwrap()
                .command,
            Some(Command::Preview {
                target: super::AppPreviewTarget::Models,
                ..
            })
        ));
        assert!(Cli::try_parse_from(["hex", "preview", "voice-action"]).is_err());
    }
}
