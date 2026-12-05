use super::*;
use griz_protocol::{
    CONTROL_API_VERSION, ControlCommand, ControlResponse, ControlResult, PanePlacement,
    WorkspaceAccent,
};

fn control(service: &Service, command: ControlCommand) -> ControlResponse {
    let mut stream = UnixStream::connect(&service.path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    send(
        &mut stream,
        &Request::Control {
            api_version: CONTROL_API_VERSION,
            command,
        },
    )
    .unwrap();
    match receive::<Event>(&mut stream).unwrap() {
        Event::Control { response } => response,
        event => panic!("unexpected control event: {event:?}"),
    }
}

fn success(response: ControlResponse) -> (ControlResult, griz_protocol::ControlState) {
    match response {
        ControlResponse::Ok { result, state, .. } => (result, state),
        ControlResponse::Error { message, .. } => panic!("control request failed: {message}"),
    }
}

#[test]
fn one_shot_control_requests_return_catalogs_and_exact_created_ids() {
    let service = Service::start();
    let (_, initial) = success(control(&service, ControlCommand::State));
    assert_eq!(initial.workspaces.len(), 1);
    assert_eq!(initial.workspaces[0].terminals[0].id, 1);

    let cwd = service.dir.to_string_lossy().into_owned();
    let (created, state) = success(control(
        &service,
        ControlCommand::CreateWorkspace {
            name: "API".into(),
            cwd: Some(cwd.clone()),
            accent: WorkspaceAccent::Purple,
            command: None,
        },
    ));
    assert_eq!(
        created,
        ControlResult::WorkspaceCreated {
            workspace_id: 2,
            terminal_id: 2,
        }
    );
    let workspace = state
        .workspaces
        .iter()
        .find(|workspace| workspace.id == 2)
        .unwrap();
    assert_eq!(workspace.name, "API");
    assert_eq!(workspace.accent, WorkspaceAccent::Purple);
    assert_eq!(workspace.terminals[0].initial_cwd, cwd);

    let (created, _) = success(control(
        &service,
        ControlCommand::CreateTerminal {
            workspace_id: 2,
            cwd: Some(service.dir.to_string_lossy().into_owned()),
            command: None,
        },
    ));
    assert_eq!(
        created,
        ControlResult::TerminalCreated {
            workspace_id: 2,
            terminal_id: 3,
        }
    );

    let (split, state) = success(control(
        &service,
        ControlCommand::SplitPane {
            terminal_id: 2,
            placement: PanePlacement::Left,
            cwd: None,
            command: None,
        },
    ));
    assert_eq!(
        split,
        ControlResult::PaneSplit {
            workspace_id: 2,
            tab_id: 2,
            target_terminal_id: 2,
            terminal_id: 4,
            placement: PanePlacement::Left,
        }
    );
    let workspace = state
        .workspaces
        .iter()
        .find(|workspace| workspace.id == 2)
        .unwrap();
    assert_eq!(
        workspace.tabs[0].layout,
        PaneLayout::Split {
            direction: SplitDirection::Vertical,
            first: Box::new(PaneLayout::Leaf { terminal_id: 4 }),
            second: Box::new(PaneLayout::Leaf { terminal_id: 2 }),
        }
    );
}

#[test]
fn creation_commands_run_in_new_workspace_tab_and_pane_shells() {
    let service = Service::start();
    let cwd = service.dir.to_string_lossy().into_owned();

    let (workspace, _) = success(control(
        &service,
        ControlCommand::CreateWorkspace {
            name: "agents".into(),
            cwd: Some(cwd.clone()),
            accent: WorkspaceAccent::Green,
            command: Some("printf workspace > workspace-command".into()),
        },
    ));
    assert_eq!(
        workspace,
        ControlResult::WorkspaceCreated {
            workspace_id: 2,
            terminal_id: 2,
        }
    );

    let (tab, _) = success(control(
        &service,
        ControlCommand::CreateTerminal {
            workspace_id: 2,
            cwd: Some(cwd),
            command: Some("printf tab > tab-command".into()),
        },
    ));
    assert_eq!(
        tab,
        ControlResult::TerminalCreated {
            workspace_id: 2,
            terminal_id: 3,
        }
    );

    let (pane, _) = success(control(
        &service,
        ControlCommand::SplitPane {
            terminal_id: 3,
            placement: PanePlacement::Right,
            cwd: None,
            command: Some("printf pane > pane-command".into()),
        },
    ));
    assert!(matches!(
        pane,
        ControlResult::PaneSplit { terminal_id: 4, .. }
    ));

    for (name, expected) in [
        ("workspace-command", "workspace"),
        ("tab-command", "tab"),
        ("pane-command", "pane"),
    ] {
        let path = service.dir.join(name);
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline && !path.exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read_to_string(path).unwrap(), expected);
    }
}

#[test]
fn control_mutations_publish_to_attached_guis_and_report_errors() {
    let service = Service::start();
    let mut gui = service.attach(80, 24);
    let _ = next_view(&mut gui);

    let (_, state) = success(control(
        &service,
        ControlCommand::RenameWorkspace {
            workspace_id: 1,
            name: "Renamed".into(),
        },
    ));
    assert_eq!(state.workspaces[0].name, "Renamed");
    let published = until(
        &mut gui,
        |event| matches!(event, Event::View { state } if state.workspaces[0].name == "Renamed"),
    );
    assert!(matches!(published, Event::View { .. }));

    let response = control(
        &service,
        ControlCommand::MovePane {
            terminal_id: 999,
            target_terminal_id: 1,
            placement: PanePlacement::Right,
        },
    );
    assert!(matches!(
        response,
        ControlResponse::Error { message, .. } if message == "unknown terminal 999"
    ));
}

#[test]
fn rejects_unknown_control_api_versions() {
    let service = Service::start();
    let mut stream = UnixStream::connect(&service.path).unwrap();
    send(
        &mut stream,
        &Request::Control {
            api_version: CONTROL_API_VERSION + 1,
            command: ControlCommand::State,
        },
    )
    .unwrap();
    assert!(matches!(
        receive::<Event>(&mut stream).unwrap(),
        Event::Control {
            response: ControlResponse::Error {
                api_version: CONTROL_API_VERSION,
                ..
            }
        }
    ));
}

fn wait_for_file(path: &std::path::Path, timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(path)
            && !contents.is_empty()
        {
            return Some(contents);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

#[test]
fn control_characters_in_creation_commands_are_rejected_before_spawning() {
    let service = Service::start();
    let cwd = service.dir.to_string_lossy().into_owned();
    for bad in [
        "touch a\nb",
        "\x04",
        "echo \x1b[2J",
        "echo \t",
        "echo \u{9b}",
        "",
    ] {
        for request in [
            ControlCommand::CreateWorkspace {
                name: "bad".into(),
                cwd: Some(cwd.clone()),
                accent: WorkspaceAccent::Green,
                command: Some(bad.into()),
            },
            ControlCommand::CreateTerminal {
                workspace_id: 1,
                cwd: Some(cwd.clone()),
                command: Some(bad.into()),
            },
            ControlCommand::SplitPane {
                terminal_id: 1,
                placement: PanePlacement::Left,
                cwd: None,
                command: Some(bad.into()),
            },
        ] {
            match control(&service, request) {
                ControlResponse::Error { state, .. } => {
                    assert_eq!(state.workspaces.len(), 1);
                    assert_eq!(state.workspaces[0].terminals.len(), 1);
                    assert_eq!(state.workspaces[0].tabs.len(), 1);
                }
                response => panic!("accepted {bad:?}: {response:?}"),
            }
        }
    }

    // Rejected requests allocated no workspace or terminal IDs.
    let (created, _) = success(control(
        &service,
        ControlCommand::CreateWorkspace {
            name: "good".into(),
            cwd: Some(cwd),
            accent: WorkspaceAccent::Green,
            command: None,
        },
    ));
    assert_eq!(
        created,
        ControlResult::WorkspaceCreated {
            workspace_id: 2,
            terminal_id: 2,
        }
    );
}

/// zsh whose rc file starts slowly and then discards any typed-ahead input, as some
/// rc files and prompt frameworks effectively do. Typing at spawn would be lost.
fn slow_starting_zsh() -> Service {
    Service::start_with("/bin/zsh", |home, command| {
        fs::write(
            home.join(".zshrc"),
            "sleep 1\nwhile read -t 0.05 -r _discard; do :; done\nPROMPT='griz$ '\n",
        )
        .unwrap();
        command
            .env("HOME", home)
            .env("ZDOTDIR", home)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    })
}

#[test]
fn creation_command_waits_for_delayed_shell_startup() {
    let service = slow_starting_zsh();
    let requested = Instant::now();
    let (created, _) = success(control(
        &service,
        ControlCommand::CreateTerminal {
            workspace_id: 1,
            cwd: Some(service.dir.to_string_lossy().into_owned()),
            command: Some("printf delayed > delayed-command".into()),
        },
    ));
    // The reply does not wait for the shell.
    assert!(requested.elapsed() < Duration::from_millis(900));
    assert!(matches!(
        created,
        ControlResult::TerminalCreated { terminal_id: 2, .. }
    ));
    assert_eq!(
        wait_for_file(&service.dir.join("delayed-command"), Duration::from_secs(6)).as_deref(),
        Some("delayed")
    );
}

#[test]
fn pending_creation_command_is_dropped_when_its_terminal_closes_first() {
    let service = slow_starting_zsh();
    let cwd = service.dir.to_string_lossy().into_owned();
    success(control(
        &service,
        ControlCommand::CreateTerminal {
            workspace_id: 1,
            cwd: Some(cwd.clone()),
            command: Some("printf dropped > dropped-command".into()),
        },
    ));
    success(control(
        &service,
        ControlCommand::CloseTerminal { terminal_id: 2 },
    ));
    // Past the delivery fallback, the service is healthy and nothing ran.
    std::thread::sleep(Duration::from_millis(3000));
    assert!(!service.dir.join("dropped-command").exists());
    let (created, _) = success(control(
        &service,
        ControlCommand::CreateTerminal {
            workspace_id: 1,
            cwd: Some(cwd),
            command: Some("printf alive > alive-command".into()),
        },
    ));
    assert!(matches!(
        created,
        ControlResult::TerminalCreated { terminal_id: 3, .. }
    ));
    assert_eq!(
        wait_for_file(&service.dir.join("alive-command"), Duration::from_secs(6)).as_deref(),
        Some("alive")
    );
}
