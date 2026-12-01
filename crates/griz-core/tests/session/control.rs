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
