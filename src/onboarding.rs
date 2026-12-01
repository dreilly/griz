use crate::{
    State,
    ui::{Palette, button},
};
use rune::{Color, El, Family, Key, TextStyle, Tx, col, el, row, text};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::path::{Path, PathBuf};

pub const VERSION: u32 = 1;
const PATH_START: &str = "# >>> Griz command line >>>";
const PATH_END: &str = "# <<< Griz command line <<<";
const PATH_EXPORT: &str = "export PATH=\"$HOME/.local/bin:$PATH\"";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Welcome,
    CommandLine,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallState {
    Installed,
    Missing,
    Conflict(String),
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliStatus {
    pub command: PathBuf,
    pub path_ready: bool,
    pub profile: Option<PathBuf>,
    pub install: InstallState,
}

impl Default for CliStatus {
    fn default() -> Self {
        Self {
            command: PathBuf::from("~/.local/bin/griz"),
            path_ready: false,
            profile: None,
            install: InstallState::Unavailable(
                "Command-line status has not been checked yet.".into(),
            ),
        }
    }
}

pub fn needs_setup(prefs: &rune::prefs::Prefs) -> bool {
    prefs.get::<u32>("onboarding_version").unwrap_or(0) < VERSION
}

fn save_completion(prefs: &mut rune::prefs::Prefs) -> Result<(), String> {
    prefs
        .set("onboarding_version", &VERSION)
        .map_err(|error| error.to_string())
}

pub fn detect() -> CliStatus {
    let (home, shell) = match crate::launch::login_account() {
        Ok(account) => account,
        Err(error) => {
            return CliStatus {
                install: InstallState::Unavailable(format!(
                    "Griz cannot resolve the login account: {error}"
                )),
                ..CliStatus::default()
            };
        }
    };
    let executable = std::env::current_exe()
        .ok()
        .and_then(|path| fs::canonicalize(path).ok());
    detect_at(
        &home,
        executable.as_deref(),
        std::env::var_os("PATH").as_deref(),
        Some(shell.as_os_str()),
    )
}

fn detect_at(
    home: &Path,
    executable: Option<&Path>,
    path: Option<&std::ffi::OsStr>,
    shell: Option<&std::ffi::OsStr>,
) -> CliStatus {
    let command = home.join(".local/bin/griz");
    let profile = shell.and_then(|shell| profile_for_shell(home, Path::new(shell)));
    let path_ready = path_configured(home, path);
    let Some(executable) = executable else {
        return CliStatus {
            command,
            path_ready,
            profile,
            install: InstallState::Unavailable(
                "Griz could not resolve its executable path.".into(),
            ),
        };
    };
    let executable = fs::canonicalize(executable).unwrap_or_else(|_| executable.to_owned());
    let packaged = packaged_app(&executable, home);
    let existing = fs::symlink_metadata(&command);
    let install = match existing {
        Ok(_) => match fs::canonicalize(&command) {
            Ok(target) if target == executable => InstallState::Installed,
            _ => InstallState::Conflict(format!(
                "{} already exists and is not this Griz app.",
                command.display()
            )),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => match packaged {
            Ok(()) => InstallState::Missing,
            Err(message) => InstallState::Unavailable(message),
        },
        Err(error) => {
            InstallState::Unavailable(format!("Cannot inspect {}: {error}", command.display()))
        }
    };
    CliStatus {
        command,
        path_ready,
        profile,
        install,
    }
}

fn packaged_app(executable: &Path, home: &Path) -> Result<(), String> {
    let Some(macos) = executable
        .parent()
        .filter(|path| path.file_name().is_some_and(|name| name == "MacOS"))
    else {
        return Err("CLI installation is available from the packaged Griz.app build.".into());
    };
    let Some(contents) = macos
        .parent()
        .filter(|path| path.file_name().is_some_and(|name| name == "Contents"))
    else {
        return Err("CLI installation is available from the packaged Griz.app build.".into());
    };
    let Some(app) = contents
        .parent()
        .filter(|path| path.extension().is_some_and(|extension| extension == "app"))
    else {
        return Err("CLI installation is available from the packaged Griz.app build.".into());
    };
    if app.to_string_lossy().contains("/AppTranslocation/") {
        return Err(
            "Move Griz.app to Applications and reopen it before installing the command.".into(),
        );
    }
    let user_applications = home.join("Applications");
    if !app.starts_with("/Applications") && !app.starts_with(&user_applications) {
        return Err(
            "Move Griz.app to /Applications (or ~/Applications) before installing the command."
                .into(),
        );
    }
    Ok(())
}

fn profile_for_shell(home: &Path, shell: &Path) -> Option<PathBuf> {
    match shell.file_name()?.to_str()? {
        "zsh" => Some(home.join(".zprofile")),
        "bash" => Some(home.join(".bash_profile")),
        "sh" => Some(home.join(".profile")),
        _ => None,
    }
}

fn path_configured(home: &Path, path: Option<&std::ffi::OsStr>) -> bool {
    let bin = home.join(".local/bin");
    if path.is_some_and(|path| std::env::split_paths(path).any(|entry| entry == bin)) {
        return true;
    }
    [
        ".zprofile",
        ".zshrc",
        ".profile",
        ".bash_profile",
        ".bashrc",
        ".config/fish/config.fish",
    ]
    .into_iter()
    .filter_map(|profile| fs::read_to_string(home.join(profile)).ok())
    .any(|contents| contents.contains(".local/bin"))
}

fn install_command() -> Result<PathBuf, String> {
    let (home, _) = crate::launch::login_account().map_err(|error| error.to_string())?;
    let raw_executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let executable = fs::canonicalize(raw_executable).map_err(|error| error.to_string())?;
    packaged_app(&executable, &home)?;
    install_command_at(&home, &executable)
}

fn install_command_at(home: &Path, executable: &Path) -> Result<PathBuf, String> {
    let executable = fs::canonicalize(executable).unwrap_or_else(|_| executable.to_owned());
    let bin = home.join(".local/bin");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&bin)
        .map_err(|error| format!("Cannot create {}: {error}", bin.display()))?;
    let command = bin.join("griz");
    match fs::symlink_metadata(&command) {
        Ok(_) => {
            if fs::canonicalize(&command).ok().as_ref() == Some(&executable) {
                return Ok(command);
            }
            return Err(format!(
                "{} already exists. Remove or rename it before installing Griz's command.",
                command.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Cannot inspect {}: {error}", command.display())),
    }
    symlink(&executable, &command)
        .map_err(|error| format!("Cannot create {}: {error}", command.display()))?;
    Ok(command)
}

fn add_to_path() -> Result<PathBuf, String> {
    let (home, shell) = crate::launch::login_account().map_err(|error| error.to_string())?;
    let profile = profile_for_shell(&home, &shell)
        .ok_or_else(|| format!("Add this line to your shell configuration:\n{PATH_EXPORT}"))?;
    add_to_path_at(&profile)?;
    Ok(profile)
}

fn add_to_path_at(profile: &Path) -> Result<(), String> {
    let existing = match fs::read_to_string(profile) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("Cannot read {}: {error}", profile.display())),
    };
    if existing.contains(".local/bin") {
        return Ok(());
    }
    if let Some(parent) = profile.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Cannot create {}: {error}", parent.display()))?;
    }
    let mut output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(profile)
        .map_err(|error| format!("Cannot update {}: {error}", profile.display()))?;
    if !existing.is_empty() && !existing.ends_with('\n') {
        writeln!(output).map_err(|error| error.to_string())?;
    }
    writeln!(output, "\n{PATH_START}\n{PATH_EXPORT}\n{PATH_END}")
        .map_err(|error| format!("Cannot update {}: {error}", profile.display()))
}

impl State {
    pub(crate) fn open_onboarding(&mut self, tx: &mut Tx) {
        crate::terminal_mouse::cancel(self);
        crate::command_palette::close(self);
        self.settings_open = false;
        self.dialog = None;
        self.paste_confirmation = None;
        self.breakout = None;
        self.prefix_waiting = false;
        self.setup_message = None;
        self.cli_status = detect();
        self.onboarding = Some(Step::Welcome);
        tx.blur();
    }

    fn finish_onboarding(&mut self) {
        let error = save_completion(&mut self.prefs).err();
        self.onboarding = None;
        self.setup_message = None;
        if let Some(error) = error {
            self.notice = Some(format!(
                "Could not save setup status; the guide may appear again: {error}"
            ));
        }
    }

    fn install_cli(&mut self) {
        self.setup_message = match install_command() {
            Ok(path) => Some(format!("Installed {}", path.display())),
            Err(error) => Some(error),
        };
        self.cli_status = detect();
    }

    fn add_cli_path(&mut self) {
        self.setup_message = match add_to_path() {
            Ok(path) => Some(format!(
                "Updated {}. Open a new terminal before using griz.",
                path.display()
            )),
            Err(error) => Some(error),
        };
        self.cli_status = detect();
    }
}

fn status_card(state: &State, p: &Palette) -> El {
    let (title, detail, color) = match &state.cli_status.install {
        InstallState::Installed if state.cli_status.path_ready => (
            "Ready",
            "The griz command is installed and its directory is configured in PATH.",
            p.accent,
        ),
        InstallState::Installed => (
            "Command installed",
            "Add ~/.local/bin to PATH, then open a new terminal.",
            p.ink,
        ),
        InstallState::Missing => (
            "Not installed",
            "Install a small symlink to this Griz.app. The app remains the source of truth for updates.",
            p.ink,
        ),
        InstallState::Conflict(message) => ("Existing command", message.as_str(), p.ink),
        InstallState::Unavailable(message) => ("Unavailable", message.as_str(), p.muted),
    };
    col()
        .key("cli-status")
        .w_full()
        .padding(16.0)
        .gap(7.0)
        .radius(8.0)
        .fill(p.ink.alpha(0.05))
        .border(1.0, p.line)
        .child(text(title).font(p.label).color(color))
        .child(text(detail).font(p.input).color(p.muted).wrap())
        .child(
            text(state.cli_status.command.to_string_lossy())
                .font(p.input.family(Family::SystemMono))
                .color(p.ink)
                .wrap(),
        )
}

pub(crate) fn command_line_content(state: &State, p: &Palette, setup: bool) -> El {
    let installed = matches!(state.cli_status.install, InstallState::Installed);
    let can_install = matches!(state.cli_status.install, InstallState::Missing);
    let mut actions = row().w_full().flex_wrap().gap(8.0);
    if !installed {
        actions = actions.child(
            button("cli-install", "Install griz command", p)
                .disabled(!can_install)
                .on_press(|state: &mut State| state.install_cli()),
        );
    }
    if installed && !state.cli_status.path_ready {
        actions = actions.child(
            button("cli-add-path", "Add ~/.local/bin to PATH", p)
                .disabled(state.cli_status.profile.is_none())
                .on_press(|state: &mut State| state.add_cli_path()),
        );
    }
    let mut content = col()
        .w_full()
        .gap(16.0)
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(
                    text(if setup {
                        "Use Griz from your terminal"
                    } else {
                        "Command line"
                    })
                    .font(TextStyle::new(p.title.size * 1.35, 600.0))
                    .color(p.ink),
                )
                .child(
                    text("Optional. The command lets shells, scripts, and coding agents inspect and arrange Griz with structured JSON output.")
                        .font(p.input)
                        .color(p.muted)
                        .wrap(),
                ),
        )
        .child(status_card(state, p))
        .child(actions);
    if installed && !state.cli_status.path_ready && state.cli_status.profile.is_none() {
        content = content.child(
            col()
                .w_full()
                .gap(6.0)
                .child(
                    text("Add this line to your shell configuration:")
                        .font(p.input)
                        .color(p.muted),
                )
                .child(
                    text(PATH_EXPORT)
                        .font(p.input.family(Family::SystemMono))
                        .color(p.ink)
                        .wrap(),
                ),
        );
    }
    content
        .child(
            text(
                "Closing terminals or workspaces through the CLI ends their processes immediately.",
            )
            .font(p.input)
            .color(p.muted)
            .wrap(),
        )
        .children(state.setup_message.as_ref().map(|message| {
            text(message)
                .key("setup-message")
                .font(p.input)
                .color(p.accent)
                .wrap()
        }))
}

pub(crate) fn panel(state: &State, p: &Palette) -> Option<El> {
    let step = state.onboarding?;
    let body = match step {
        Step::Welcome => col()
            .w_full()
            .gap(18.0)
            .child(
                text("Meet Griz")
                    .font(TextStyle::new(p.title.size * 1.65, 650.0))
                    .color(p.ink),
            )
            .child(
                text("Many terminals, one little gremlin. Griz keeps your shells, projects, and coding agents organized across workspaces, tabs, and split panes.")
                    .font(p.input)
                    .color(p.muted)
                    .wrap(),
            )
            .child(
                col()
                    .w_full()
                    .padding(16.0)
                    .gap(8.0)
                    .radius(8.0)
                    .fill(p.ink.alpha(0.05))
                    .border(1.0, p.line)
                    .child(text("A few useful keys").font(p.label).color(p.ink))
                    .child(text("⌘P  Search workspaces and terminals").font(p.input).color(p.muted))
                    .child(text("⇧⌘P  Open the command palette").font(p.input).color(p.muted))
                    .child(text("⌘D / ⇧⌘D  Split the focused pane").font(p.input).color(p.muted)),
            ),
        Step::CommandLine => command_line_content(state, p, true),
    };
    let actions = match step {
        Step::Welcome => row()
            .w_full()
            .gap(8.0)
            .child(
                button("onboarding-skip", "Skip for now", p).on_press(|state: &mut State| {
                    state.finish_onboarding();
                }),
            )
            .child(el().grow(1.0))
            .child(
                button("onboarding-next", "Continue", p).on_press(|state: &mut State| {
                    state.onboarding = Some(Step::CommandLine);
                    state.setup_message = None;
                    state.cli_status = detect();
                }),
            ),
        Step::CommandLine => row()
            .w_full()
            .gap(8.0)
            .child(
                button("onboarding-back", "Back", p).on_press(|state: &mut State| {
                    state.onboarding = Some(Step::Welcome);
                    state.setup_message = None;
                }),
            )
            .child(el().grow(1.0))
            .child(
                button("onboarding-done", "Done", p).on_press(|state: &mut State| {
                    state.finish_onboarding();
                }),
            ),
    };
    Some(
        el().key("onboarding-scrim")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .padding(24.0)
            .fill(Color::BLACK.alpha(0.66))
            .center()
            .child(
                col()
                    .key("onboarding-panel")
                    .w_full()
                    .max_w(620.0)
                    .h_full()
                    .max_h(680.0)
                    .padding(26.0)
                    .gap(22.0)
                    .radius(12.0)
                    .fill(p.panel)
                    .border(1.0, p.line)
                    .role("dialog")
                    .label("Welcome to Griz")
                    .modal(true, |state: &mut State| state.finish_onboarding())
                    .modal_click_outside(false)
                    .on_key(|state: &mut State, event, _| {
                        if event.key == Key::Escape {
                            state.finish_onboarding();
                            true
                        } else {
                            false
                        }
                    })
                    .child(
                        row()
                            .w_full()
                            .center_y()
                            .child(
                                text("griz >_")
                                    .font(
                                        TextStyle::new(p.title.size * 1.15, 600.0)
                                            .family(Family::SystemMono),
                                    )
                                    .color(p.accent),
                            )
                            .child(el().grow(1.0))
                            .child(
                                text(match step {
                                    Step::Welcome => "1 / 2",
                                    Step::CommandLine => "2 / 2",
                                })
                                .font(p.section)
                                .color(p.muted),
                            ),
                    )
                    .child(
                        col()
                            .key("onboarding-content")
                            .w_full()
                            .grow(1.0)
                            .min_h(0.0)
                            .scroll(rune::ScrollSpec {
                                stick_bottom: false,
                            })
                            .child(body),
                    )
                    .child(actions),
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn temporary(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "griz-onboarding-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn setup_version_is_explicit_and_persistent() {
        let mut prefs = rune::prefs::Prefs::memory();
        assert!(needs_setup(&prefs));
        save_completion(&mut prefs).unwrap();
        assert!(!needs_setup(&prefs));
    }

    #[test]
    fn installs_one_symlink_and_an_idempotent_path_block() {
        let home = temporary("install");
        let app = home.join("Applications/Griz.app/Contents/MacOS");
        fs::create_dir_all(&app).unwrap();
        let executable = app.join("griz");
        fs::write(&executable, "binary").unwrap();
        let command = install_command_at(&home, &executable).unwrap();
        assert_eq!(
            fs::read_link(&command).unwrap(),
            fs::canonicalize(&executable).unwrap()
        );
        assert_eq!(install_command_at(&home, &executable).unwrap(), command);

        let profile = home.join(".zprofile");
        add_to_path_at(&profile).unwrap();
        add_to_path_at(&profile).unwrap();
        let contents = fs::read_to_string(&profile).unwrap();
        assert_eq!(contents.matches(PATH_START).count(), 1);
        assert_eq!(contents.matches(PATH_EXPORT).count(), 1);

        let status = detect_at(
            &home,
            Some(&executable),
            Some(OsStr::new("/usr/bin:/bin")),
            Some(OsStr::new("/bin/zsh")),
        );
        assert_eq!(status.install, InstallState::Installed);
        assert!(status.path_ready);
        let _ = fs::remove_dir_all(home);
    }
}
