use crate::client;
use griz_protocol::{
    CONTROL_API_VERSION, ControlCommand, ControlResponse, ControlResult, ControlState, Event,
    PaneLayout, PanePlacement, Request, WorkspaceAccent, receive, send, validate_terminal_command,
};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const HELP: &str = "\
Griz terminal workspace

Usage:
  griz                              Open the Griz app
  griz state [--json]
  griz workspace create [NAME] [--cwd PATH] [--accent COLOR] [--json] [-- COMMAND [ARG...]]
  griz workspace rename ID NAME [--json]
  griz workspace accent ID COLOR [--json]
  griz workspace close ID [--json]
  griz terminal create WORKSPACE_ID [--cwd PATH] [--json] [-- COMMAND [ARG...]]
  griz terminal close TERMINAL_ID [--json]
  griz terminal restart TERMINAL_ID [--json]
  griz pane split TERMINAL_ID --direction left|right|top|bottom [--cwd PATH] [--json] [-- COMMAND [ARG...]]
  griz pane move TERMINAL_ID --target TERMINAL_ID --placement left|right|top|bottom|swap [--json]

Colors: blue, purple, pink, orange, green, graphite

Creation commands accept a command after -- and enter it in the new terminal.
With no command, Griz launches the GUI. CLI commands connect to the same griz-core
service and start it when necessary. GRIZ_SOCKET overrides the local endpoint.
";

pub fn handles(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        Some(
            "state"
                | "workspace"
                | "terminal"
                | "pane"
                | "help"
                | "--help"
                | "-h"
                | "--version"
                | "-V"
        )
    )
}

pub fn run(mut args: Vec<String>) -> Result<(), String> {
    if matches!(
        args.first().map(String::as_str),
        Some("help" | "--help" | "-h")
    ) {
        print!("{HELP}");
        return Ok(());
    }
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("griz {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let json = remove_flag_before_command(&mut args, "--json")?;
    let command = parse(args)?;
    let response = request(command)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&response).map_err(|error| error.to_string())?
        );
    } else {
        print_human(&response);
    }
    match response {
        ControlResponse::Ok { .. } => Ok(()),
        ControlResponse::Error { message, .. } => Err(message),
    }
}

fn parse(mut args: Vec<String>) -> Result<ControlCommand, String> {
    let Some(group) = args.first().cloned() else {
        return Err(HELP.into());
    };
    args.remove(0);
    match group.as_str() {
        "state" => {
            expect_empty(&args)?;
            Ok(ControlCommand::State)
        }
        "workspace" => parse_workspace(args),
        "terminal" => parse_terminal(args),
        "pane" => parse_pane(args),
        _ => Err(HELP.into()),
    }
}

fn parse_workspace(mut args: Vec<String>) -> Result<ControlCommand, String> {
    let action = take_action(&mut args, "workspace")?;
    match action.as_str() {
        "create" => {
            let command = take_command(&mut args)?;
            let cwd = Some(match take_option(&mut args, "--cwd")? {
                Some(cwd) => resolve_cwd(cwd)?,
                None => current_cwd()?,
            });
            let accent = take_option(&mut args, "--accent")?
                .map(|value| parse_accent(&value))
                .transpose()?
                .unwrap_or_default();
            if args.len() > 1 {
                return Err("workspace create accepts at most one NAME".into());
            }
            let name = args.pop().unwrap_or_default();
            Ok(ControlCommand::CreateWorkspace {
                name,
                cwd,
                accent,
                command,
            })
        }
        "rename" => {
            if args.len() != 2 {
                return Err("usage: griz workspace rename ID NAME [--json]".into());
            }
            Ok(ControlCommand::RenameWorkspace {
                workspace_id: parse_id(&args[0], "workspace")?,
                name: args[1].clone(),
            })
        }
        "accent" => {
            if args.len() != 2 {
                return Err("usage: griz workspace accent ID COLOR [--json]".into());
            }
            Ok(ControlCommand::SetWorkspaceAccent {
                workspace_id: parse_id(&args[0], "workspace")?,
                accent: parse_accent(&args[1])?,
            })
        }
        "close" => {
            if args.len() != 1 {
                return Err("usage: griz workspace close ID [--json]".into());
            }
            Ok(ControlCommand::CloseWorkspace {
                workspace_id: parse_id(&args[0], "workspace")?,
            })
        }
        _ => Err(format!("unknown workspace command {action:?}")),
    }
}

fn parse_terminal(mut args: Vec<String>) -> Result<ControlCommand, String> {
    let action = take_action(&mut args, "terminal")?;
    match action.as_str() {
        "create" => {
            let command = take_command(&mut args)?;
            let cwd = Some(match take_option(&mut args, "--cwd")? {
                Some(cwd) => resolve_cwd(cwd)?,
                None => current_cwd()?,
            });
            if args.len() != 1 {
                return Err(
                    "usage: griz terminal create WORKSPACE_ID [--cwd PATH] [--json] [-- COMMAND [ARG...]]".into(),
                );
            }
            Ok(ControlCommand::CreateTerminal {
                workspace_id: parse_id(&args[0], "workspace")?,
                cwd,
                command,
            })
        }
        "close" | "restart" => {
            if args.len() != 1 {
                return Err(format!(
                    "usage: griz terminal {action} TERMINAL_ID [--json]"
                ));
            }
            let terminal_id = parse_id(&args[0], "terminal")?;
            if action == "close" {
                Ok(ControlCommand::CloseTerminal { terminal_id })
            } else {
                Ok(ControlCommand::StartShell { terminal_id })
            }
        }
        _ => Err(format!("unknown terminal command {action:?}")),
    }
}

fn parse_pane(mut args: Vec<String>) -> Result<ControlCommand, String> {
    let action = take_action(&mut args, "pane")?;
    match action.as_str() {
        "split" => {
            let command = take_command(&mut args)?;
            let direction = take_option(&mut args, "--direction")?
                .ok_or("pane split requires --direction left|right|top|bottom")?;
            let placement = parse_placement(&direction, false)?;
            let cwd = take_option(&mut args, "--cwd")?
                .map(resolve_cwd)
                .transpose()?;
            if args.len() != 1 {
                return Err("usage: griz pane split TERMINAL_ID --direction left|right|top|bottom [--cwd PATH] [--json] [-- COMMAND [ARG...]]".into());
            }
            Ok(ControlCommand::SplitPane {
                terminal_id: parse_id(&args[0], "terminal")?,
                placement,
                cwd,
                command,
            })
        }
        "move" => {
            let target = take_option(&mut args, "--target")?
                .ok_or("pane move requires --target TERMINAL_ID")?;
            let placement = take_option(&mut args, "--placement")?
                .ok_or("pane move requires --placement left|right|top|bottom|swap")?;
            if args.len() != 1 {
                return Err("usage: griz pane move TERMINAL_ID --target TERMINAL_ID --placement left|right|top|bottom|swap [--json]".into());
            }
            Ok(ControlCommand::MovePane {
                terminal_id: parse_id(&args[0], "terminal")?,
                target_terminal_id: parse_id(&target, "target terminal")?,
                placement: parse_placement(&placement, true)?,
            })
        }
        _ => Err(format!("unknown pane command {action:?}")),
    }
}

fn take_action(args: &mut Vec<String>, group: &str) -> Result<String, String> {
    if args.is_empty() {
        return Err(format!("griz {group} needs a command"));
    }
    Ok(args.remove(0))
}

fn take_option(args: &mut Vec<String>, name: &str) -> Result<Option<String>, String> {
    let positions = args
        .iter()
        .enumerate()
        .filter_map(|(index, value)| (value == name).then_some(index))
        .collect::<Vec<_>>();
    if positions.len() > 1 {
        return Err(format!("{name} may only be supplied once"));
    }
    let Some(index) = positions.first().copied() else {
        return Ok(None);
    };
    if index + 1 >= args.len() {
        return Err(format!("{name} needs a value"));
    }
    args.remove(index);
    Ok(Some(args.remove(index)))
}

fn remove_flag_before_command(args: &mut Vec<String>, name: &str) -> Result<bool, String> {
    let command_index = args
        .iter()
        .position(|value| value == "--")
        .unwrap_or(args.len());
    let positions = args[..command_index]
        .iter()
        .enumerate()
        .filter_map(|(index, value)| (value == name).then_some(index))
        .collect::<Vec<_>>();
    if positions.len() > 1 {
        return Err(format!("{name} may only be supplied once"));
    }
    if let Some(index) = positions.first().copied() {
        args.remove(index);
        Ok(true)
    } else {
        Ok(false)
    }
}

fn take_command(args: &mut Vec<String>) -> Result<Option<String>, String> {
    let Some(index) = args.iter().position(|value| value == "--") else {
        return Ok(None);
    };
    let mut command = args.split_off(index);
    command.remove(0);
    if command.is_empty() {
        return Err("-- needs a command to run in the new terminal".into());
    }
    let command = command
        .iter()
        .map(|argument| shell_quote(argument))
        .collect::<Vec<_>>()
        .join(" ");
    // Quoting cannot make control characters safe to type into a shell; the core
    // rejects them too, so fail before contacting or starting it.
    validate_terminal_command(&command)?;
    Ok(Some(command))
}

fn shell_quote(argument: &str) -> String {
    if !argument.is_empty()
        && argument
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_@%+=:,./-".contains(character))
    {
        argument.into()
    } else {
        format!("'{}'", argument.replace('\'', "'\\''"))
    }
}

fn parse_id(value: &str, label: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|id| *id != 0)
        .ok_or_else(|| format!("invalid {label} ID {value:?}"))
}

fn parse_accent(value: &str) -> Result<WorkspaceAccent, String> {
    match value {
        "blue" => Ok(WorkspaceAccent::Blue),
        "purple" => Ok(WorkspaceAccent::Purple),
        "pink" => Ok(WorkspaceAccent::Pink),
        "orange" => Ok(WorkspaceAccent::Orange),
        "green" => Ok(WorkspaceAccent::Green),
        "graphite" => Ok(WorkspaceAccent::Graphite),
        _ => Err(format!("unknown workspace color {value:?}")),
    }
}

fn parse_placement(value: &str, swap: bool) -> Result<PanePlacement, String> {
    match value {
        "left" => Ok(PanePlacement::Left),
        "right" => Ok(PanePlacement::Right),
        "top" => Ok(PanePlacement::Top),
        "bottom" => Ok(PanePlacement::Bottom),
        "swap" if swap => Ok(PanePlacement::Swap),
        _ => Err(format!("unknown pane placement {value:?}")),
    }
}

fn resolve_cwd(value: String) -> Result<String, String> {
    let path = PathBuf::from(value);
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|error| format!("cannot read current directory: {error}"))?
            .join(path)
    };
    absolute
        .canonicalize()
        .map_err(|error| format!("terminal directory {}: {error}", absolute.display()))
        .map(|path| path.to_string_lossy().into_owned())
}

fn current_cwd() -> Result<String, String> {
    std::env::current_dir()
        .map_err(|error| format!("cannot read current directory: {error}"))
        .and_then(|path| resolve_cwd(path.to_string_lossy().into_owned()))
}

fn expect_empty(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(format!("unexpected arguments: {}", args.join(" ")))
    }
}

fn request(command: ControlCommand) -> Result<ControlResponse, String> {
    let stop = AtomicBool::new(false);
    let mut stream = client::connect_or_start(&stop).map_err(|error| error.to_string())?;
    configure(&stream)?;
    send(
        &mut stream,
        &Request::Control {
            api_version: CONTROL_API_VERSION,
            command,
        },
    )
    .map_err(|error| error.to_string())?;
    let event: Event = receive(&mut stream).map_err(|error| error.to_string())?;
    let _ = stream.shutdown(Shutdown::Both);
    match event {
        Event::Control { response } => Ok(response),
        Event::Error { message, .. } => Err(message),
        other => Err(format!("unexpected response from griz-core: {other:?}")),
    }
}

fn configure(stream: &UnixStream) -> Result<(), String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .map_err(|error| error.to_string())
}

fn print_human(response: &ControlResponse) {
    match response {
        ControlResponse::Error { .. } => {}
        ControlResponse::Ok { result, state, .. } => match result {
            ControlResult::State => print_state(state),
            ControlResult::WorkspaceCreated {
                workspace_id,
                terminal_id,
            } => println!("Created workspace {workspace_id} with terminal {terminal_id}"),
            ControlResult::WorkspaceRenamed { workspace_id } => {
                println!("Renamed workspace {workspace_id}")
            }
            ControlResult::WorkspaceAccentSet { workspace_id } => {
                println!("Changed workspace {workspace_id} accent")
            }
            ControlResult::WorkspaceClosed { workspace_id } => {
                println!("Closed workspace {workspace_id}")
            }
            ControlResult::TerminalCreated {
                workspace_id,
                terminal_id,
            } => println!("Created terminal {terminal_id} in workspace {workspace_id}"),
            ControlResult::PaneSplit {
                target_terminal_id,
                terminal_id,
                placement,
                ..
            } => println!(
                "Created terminal {terminal_id} {} terminal {target_terminal_id}",
                placement_name(*placement)
            ),
            ControlResult::PaneMoved {
                terminal_id,
                target_terminal_id,
                placement,
            } => println!(
                "Moved terminal {terminal_id} {} terminal {target_terminal_id}",
                placement_name(*placement)
            ),
            ControlResult::TerminalClosed { terminal_id } => {
                println!("Closed terminal {terminal_id}")
            }
            ControlResult::ShellStarted { terminal_id } => {
                println!("Restarted terminal {terminal_id}")
            }
        },
    }
}

fn print_state(state: &ControlState) {
    println!("Griz core {}", state.core_pid);
    if state.workspaces.is_empty() {
        println!("No workspaces");
        return;
    }
    for workspace in &state.workspaces {
        println!(
            "Workspace {}: {} [{}] {}",
            workspace.id,
            workspace.name,
            accent_name(workspace.accent),
            workspace.directory
        );
        for tab in &workspace.tabs {
            println!("  Tab {}: {}", tab.id, layout_name(&tab.layout));
        }
        for terminal in &workspace.terminals {
            let status = terminal
                .exited
                .as_deref()
                .map(|status| format!("exited: {status}"))
                .unwrap_or_else(|| format!("pid {}", terminal.shell_pid));
            println!(
                "    Terminal {}: {} — {} ({status})",
                terminal.id, terminal.label, terminal.directory
            );
        }
    }
}

fn layout_name(layout: &PaneLayout) -> String {
    match layout {
        PaneLayout::Leaf { terminal_id } => terminal_id.to_string(),
        PaneLayout::Split {
            direction,
            first,
            second,
        } => format!(
            "{:?}({}, {})",
            direction,
            layout_name(first),
            layout_name(second)
        )
        .to_lowercase(),
    }
}

fn placement_name(placement: PanePlacement) -> &'static str {
    match placement {
        PanePlacement::Swap => "by swapping with",
        PanePlacement::Left => "to the left of",
        PanePlacement::Right => "to the right of",
        PanePlacement::Top => "above",
        PanePlacement::Bottom => "below",
    }
}

fn accent_name(accent: WorkspaceAccent) -> &'static str {
    match accent {
        WorkspaceAccent::Blue => "blue",
        WorkspaceAccent::Purple => "purple",
        WorkspaceAccent::Pink => "pink",
        WorkspaceAccent::Orange => "orange",
        WorkspaceAccent::Green => "green",
        WorkspaceAccent::Graphite => "graphite",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }

    #[test]
    fn recognizes_only_cli_entry_points() {
        assert!(handles(&strings(&["state"])));
        assert!(handles(&strings(&["pane", "split"])));
        assert!(!handles(&strings(&["--debug"])));
        assert!(!handles(&[]));
    }

    #[test]
    fn parses_split_and_move_commands() {
        let split = parse(strings(&["pane", "split", "7", "--direction", "left"])).unwrap();
        assert!(matches!(
            split,
            ControlCommand::SplitPane {
                terminal_id: 7,
                placement: PanePlacement::Left,
                cwd: None,
                command: None,
            }
        ));

        let moved = parse(strings(&[
            "pane",
            "move",
            "8",
            "--target",
            "7",
            "--placement",
            "swap",
        ]))
        .unwrap();
        assert!(matches!(
            moved,
            ControlCommand::MovePane {
                terminal_id: 8,
                target_terminal_id: 7,
                placement: PanePlacement::Swap,
            }
        ));
    }

    #[test]
    fn parses_commands_for_new_workspaces_tabs_and_panes() {
        let workspace = parse(strings(&[
            "workspace",
            "create",
            "agents",
            "--",
            "pi",
            "--prompt",
            "review this",
        ]))
        .unwrap();
        assert!(matches!(
            workspace,
            ControlCommand::CreateWorkspace {
                command: Some(command),
                ..
            } if command == "pi --prompt 'review this'"
        ));

        let terminal = parse(strings(&["terminal", "create", "2", "--", "pi"])).unwrap();
        assert!(matches!(
            terminal,
            ControlCommand::CreateTerminal {
                command: Some(command),
                ..
            } if command == "pi"
        ));

        let pane = parse(strings(&[
            "pane",
            "split",
            "7",
            "--direction",
            "right",
            "--",
            "printf",
            "%s\\n",
            "it's running",
        ]))
        .unwrap();
        assert!(matches!(
            pane,
            ControlCommand::SplitPane {
                command: Some(command),
                ..
            } if command == "printf '%s\\n' 'it'\\''s running'"
        ));
    }

    #[test]
    fn json_flag_after_command_separator_belongs_to_the_child_command() {
        let mut args = strings(&["terminal", "create", "1", "--", "pi", "--json"]);
        assert!(!remove_flag_before_command(&mut args, "--json").unwrap());
        assert_eq!(args.last().map(String::as_str), Some("--json"));
    }

    #[test]
    fn rejects_unknown_and_duplicate_options() {
        assert!(parse(strings(&["state", "extra"])).is_err());
        assert!(
            parse(strings(&[
                "pane",
                "split",
                "1",
                "--direction",
                "left",
                "--direction",
                "right",
            ]))
            .is_err()
        );
        assert!(parse_placement("swap", false).is_err());
        assert!(parse(strings(&["terminal", "create", "1", "--"])).is_err());
    }

    #[test]
    fn rejects_control_characters_in_commands_instead_of_quoting_them() {
        for argument in [
            "two\nlines",
            "tab\there",
            "\x04",
            "esc\x1b[2J",
            "del\x7f",
            "c1\u{9b}",
        ] {
            let error = parse(strings(&[
                "terminal", "create", "1", "--", "printf", argument,
            ]))
            .unwrap_err();
            assert!(error.contains("control character"), "{error}");
        }
        let error = parse(strings(&[
            "pane",
            "split",
            "7",
            "--direction",
            "right",
            "--",
            "echo",
            "a\rb",
        ]))
        .unwrap_err();
        assert!(error.contains("U+000D"), "{error}");
        assert!(parse(strings(&["workspace", "create", "--", "echo", "a\u{85}"])).is_err());
    }
}
