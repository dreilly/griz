use super::*;
use crate::onboarding::{CliStatus, InstallState, Step, VERSION};

fn available_status() -> CliStatus {
    CliStatus {
        command: "/Users/test/.local/bin/griz".into(),
        path_ready: false,
        profile: Some("/Users/test/.zprofile".into()),
        install: InstallState::Missing,
    }
}

#[test]
fn first_run_setup_advances_and_persists_skip_or_completion() {
    let (mut state, _) = mock();
    state.onboarding = Some(Step::Welcome);
    state.cli_status = available_status();
    let mut rt = make_runtime(state, (800.0, 620.0));

    assert!(rt.presented("onboarding-panel").is_some());
    click(&mut rt, "onboarding-next");
    assert_eq!(rt.state.onboarding, Some(Step::CommandLine));
    assert!(rt.presented("cli-status").is_some());

    click(&mut rt, "onboarding-done");
    assert!(rt.state.onboarding.is_none());
    assert_eq!(
        rt.state.prefs.get::<u32>("onboarding_version"),
        Some(VERSION)
    );
}

#[test]
fn setup_fits_small_windows_at_large_font_sizes() {
    let (mut state, _) = mock();
    state.settings.font_size = 28.0;
    state.onboarding = Some(Step::CommandLine);
    state.cli_status = available_status();
    let rt = make_runtime(state, (420.0, 320.0));
    let panel = rt.presented("onboarding-panel").unwrap().0;
    let root = rt.presented("root").unwrap().0;
    assert!(panel[2] <= root[2] && panel[3] <= root[3]);
    assert!(rt.presented("onboarding-done").is_some());
}

#[test]
fn setup_modal_blocks_terminal_keys_and_can_be_reopened_from_settings() {
    let (mut state, outgoing) = mock();
    state.onboarding = Some(Step::Welcome);
    state.cli_status = available_status();
    let mut rt = make_runtime(state, (900.0, 680.0));
    let _ = commands(&outgoing);

    command_palette_tests::press(&mut rt, rune::Key::Text("x".into()));
    assert!(
        commands(&outgoing)
            .iter()
            .all(|(_, command)| !terminal_input(command)),
        "setup leaked terminal input"
    );

    click(&mut rt, "onboarding-skip");
    open_settings(&mut rt);
    click(&mut rt, "settings-command-line");
    assert!(rt.presented("cli-status").is_some());
    click(&mut rt, "settings-open-setup");
    assert!(!rt.state.settings_open);
    assert_eq!(rt.state.onboarding, Some(Step::Welcome));
}
