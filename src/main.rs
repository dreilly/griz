//! Native Rune client. Workspaces, PTYs and terminal emulators live in griz-core.
mod agents_ui;
mod breakout;
mod cli;
mod client;
mod command_palette;
mod debug_ui;
mod harness_icons;
mod input;
mod launch;
mod navigation_preview;
mod onboarding;
mod panes;
mod settings;
mod settings_ui;
mod terminal_mouse;
mod terminal_view;
mod ui;
mod workspace_ui;

use griz_protocol::{
    Command, Event, KeyInput, Screen, SplitDirection, TabInfo, TerminalId, ViewState, WorkspaceId,
    WorkspaceInfo,
};
use rune::{App, AppSpec, Cx, El, Ime, KeyEvent, TextEdit, Titlebar, Tx, Waker};
use settings::{Action, Settings};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};

const TITLEBAR_HEIGHT: f32 = 44.0;
const MAX_CELL_PIXELS: f32 = 512.0;

#[derive(Clone)]
enum Dialog {
    NewWorkspace,
    RenameWorkspace(WorkspaceId),
    WorkspaceMenu(WorkspaceId, (f32, f32)),
    CloseWorkspace(WorkspaceId, String),
    NewTerminal(WorkspaceId),
    CloseTerminal(TerminalId, String),
}

struct State {
    sidebar_open: bool,
    debug: bool,
    snapshot: Option<ViewState>,
    client: Option<client::Client>,
    wake: Option<Waker>,
    grid: (u16, u16),
    status: String,
    notice: Option<String>,
    preedit: String,
    offline: bool,
    online: bool,
    /// Ignore older queued pictures and suppress typing until this selection is acknowledged.
    pending: Option<u64>,
    restore: Option<(u32, WorkspaceId, Option<TerminalId>)>,
    dialog: Option<Dialog>,
    paste_confirmation: Option<client::PasteConfirmation>,
    draft: TextEdit,
    settings: Settings,
    prefs: rune::prefs::Prefs,
    settings_open: bool,
    settings_page: settings_ui::Page,
    recording: Option<Action>,
    prefix_recording: Option<settings_ui::PrefixRecording>,
    prefix_waiting: bool,
    prefix_consumed: bool,
    settings_error: Option<String>,
    onboarding: Option<onboarding::Step>,
    cli_status: onboarding::CliStatus,
    setup_message: Option<String>,
    shortcut_search: TextEdit,
    palette: command_palette::PaletteState,
    breakout: Option<breakout::Game>,
    completion_sweeps: agents_ui::CompletionSweeps,
    terminal_mouse: terminal_mouse::Interaction,
    /// Per-window presentation only; stable tab IDs survive closing their first pane.
    zoomed_tabs: HashSet<TerminalId>,
    pane_sizes: HashMap<TerminalId, (f32, f32)>,
    pane_grids: HashMap<TerminalId, (u16, u16)>,
    pane_cell_sizes: HashMap<TerminalId, (u16, u16)>,
    /// Physical pixels per Rune layout point, refreshed by the root view.
    device_scale: Cell<f32>,
    pane_interaction: panes::Interaction,
}

impl Default for State {
    fn default() -> Self {
        Self {
            sidebar_open: true,
            debug: false,
            snapshot: None,
            client: None,
            wake: None,
            grid: (80, 24),
            status: "Connecting to local service…".into(),
            notice: None,
            preedit: String::new(),
            offline: false,
            online: false,
            pending: None,
            restore: None,
            dialog: None,
            paste_confirmation: None,
            draft: TextEdit::new(""),
            settings: Settings::default(),
            prefs: rune::prefs::Prefs::memory(),
            settings_open: false,
            settings_page: settings_ui::Page::Appearance,
            recording: None,
            prefix_recording: None,
            prefix_waiting: false,
            prefix_consumed: false,
            settings_error: None,
            onboarding: None,
            cli_status: onboarding::CliStatus::default(),
            setup_message: None,
            shortcut_search: TextEdit::new(""),
            palette: command_palette::PaletteState::default(),
            breakout: None,
            completion_sweeps: Default::default(),
            terminal_mouse: Default::default(),
            zoomed_tabs: HashSet::new(),
            pane_sizes: HashMap::new(),
            pane_grids: HashMap::new(),
            pane_cell_sizes: HashMap::new(),
            device_scale: Cell::new(1.0),
            pane_interaction: Default::default(),
        }
    }
}

impl State {
    fn open_settings(&mut self, tx: &mut Tx) {
        if self.onboarding.is_some() || self.paste_confirmation.is_some() || self.breakout.is_some()
        {
            return;
        }
        terminal_mouse::cancel(self);
        command_palette::close(self);
        self.dialog = None;
        self.preedit.clear();
        self.recording = None;
        self.prefix_recording = None;
        self.prefix_waiting = false;
        self.cli_status = onboarding::detect();
        self.settings_open = true;
        tx.blur();
    }

    fn close_settings(&mut self, tx: &mut Tx) {
        self.settings_open = false;
        self.recording = None;
        self.prefix_recording = None;
        tx.blur();
    }

    fn settings_changed(&mut self) {
        self.prefix_waiting = false;
        self.settings_error = self.settings.save(&mut self.prefs).err();
        let sizes = self.pane_sizes.clone();
        for (id, (width, height)) in sizes {
            self.layout_pane(id, width, height);
        }
    }

    fn change_font_size(&mut self, delta: f32) {
        let size = (self.settings.font_size + delta).clamp(10.0, 28.0);
        if size != self.settings.font_size {
            self.settings.font_size = size;
            self.settings_changed();
        }
    }

    fn bind_shortcut(&mut self, action: Action, chord: Option<rune::Chord>) {
        match self.settings.bind(action, chord) {
            Ok(()) => {
                self.recording = None;
                self.prefix_recording = None;
                self.settings_changed();
            }
            Err(error) => self.settings_error = Some(error),
        }
    }

    fn act(&mut self, action: Action, tx: &mut Tx) {
        let font_action = matches!(action, Action::IncreaseFontSize | Action::DecreaseFontSize);
        if self.paste_confirmation.is_some()
            || (!font_action
                && (self.settings_open || self.dialog.is_some() || self.palette.is_open()))
        {
            return;
        }
        match action {
            Action::QuickOpen | Action::CommandPalette => {
                command_palette::open(self, action, tx);
                return;
            }
            Action::IncreaseFontSize => self.change_font_size(1.0),
            Action::DecreaseFontSize => self.change_font_size(-1.0),
            Action::ToggleSidebar => self.sidebar_open = !self.sidebar_open,
            Action::NewWorkspace => self.open_dialog(Dialog::NewWorkspace, tx),
            Action::NewTerminal => {
                if let Some(workspace) = self.workspace() {
                    self.change(Command::CreateTerminal {
                        workspace_id: workspace.id,
                        cwd: None,
                    });
                }
            }
            Action::CloseTerminal => {
                if let Some(id) = self.active_terminal() {
                    self.request_close_terminal(id, tx);
                }
            }
            Action::SplitHorizontal | Action::SplitVertical => {
                if self.can_split()
                    && let Some(terminal_id) = self.active_terminal()
                {
                    self.split_terminal(
                        terminal_id,
                        if action == Action::SplitHorizontal {
                            SplitDirection::Horizontal
                        } else {
                            SplitDirection::Vertical
                        },
                    );
                }
            }
            Action::TogglePaneZoom => {
                if let Some(id) = self.active_terminal() {
                    self.toggle_pane_zoom(id);
                    tx.blur();
                }
            }
            Action::NextPane | Action::PreviousPane => {
                if let Some(tab) = self.active_tab() {
                    let ids = tab.layout.terminal_ids();
                    let current = ids
                        .iter()
                        .position(|id| Some(*id) == self.active_terminal())
                        .unwrap_or(0);
                    let next = if action == Action::NextPane {
                        (current + 1) % ids.len()
                    } else {
                        (current + ids.len() - 1) % ids.len()
                    };
                    self.change(Command::SelectTerminal {
                        terminal_id: ids[next],
                    });
                }
            }
            Action::FocusPaneLeft
            | Action::FocusPaneRight
            | Action::FocusPaneUp
            | Action::FocusPaneDown => {
                if let Some(terminal_id) = panes::neighbor(self, action) {
                    self.change(Command::SelectTerminal { terminal_id });
                }
            }
            Action::NextWorkspace | Action::PreviousWorkspace | Action::SwitchWorkspace(_) => {
                if let Some(snapshot) = &self.snapshot {
                    let len = snapshot.workspaces.len();
                    if len > 0 {
                        let current = snapshot
                            .workspaces
                            .iter()
                            .position(|w| w.id == snapshot.active_workspace)
                            .unwrap_or(0);
                        let next = match action {
                            Action::NextWorkspace => (current + 1) % len,
                            Action::PreviousWorkspace => (current + len - 1) % len,
                            Action::SwitchWorkspace(n) => usize::from(n.saturating_sub(1)),
                            _ => unreachable!(),
                        };
                        if let Some(workspace) = snapshot.workspaces.get(next) {
                            self.change(Command::SelectWorkspace {
                                workspace_id: workspace.id,
                            });
                        }
                    }
                }
            }
            Action::NextTab | Action::PreviousTab => {
                if let Some(workspace) = self.workspace() {
                    let len = workspace.tabs.len();
                    if len > 0 {
                        let current = workspace
                            .tabs
                            .iter()
                            .position(|t| {
                                self.active_terminal()
                                    .is_some_and(|id| t.layout.contains(id))
                            })
                            .unwrap_or(0);
                        let next = if action == Action::NextTab {
                            (current + 1) % len
                        } else {
                            (current + len - 1) % len
                        };
                        if let Some(terminal_id) =
                            workspace.tabs[next].layout.terminal_ids().first().copied()
                        {
                            self.change(Command::SelectTerminal { terminal_id });
                        }
                    }
                }
            }
        }
        if !font_action {
            tx.blur();
        }
    }

    fn screen(&self) -> Option<&Screen> {
        self.snapshot.as_ref()?.terminal.as_ref().map(|t| &t.screen)
    }

    fn active_tab(&self) -> Option<&TabInfo> {
        let id = self.active_terminal()?;
        self.workspace()?
            .tabs
            .iter()
            .find(|t| t.layout.contains(id))
    }

    fn can_zoom_pane(&self) -> bool {
        self.ready()
            && self
                .active_tab()
                .is_some_and(|tab| tab.layout.terminal_ids().len() > 1)
    }

    fn pane_zoomed(&self) -> bool {
        self.active_tab()
            .is_some_and(|tab| self.zoomed_tabs.contains(&tab.id))
    }

    fn pane_visible(&self, id: TerminalId) -> bool {
        self.active_tab().is_some_and(|tab| tab.layout.contains(id))
            && (!self.pane_zoomed() || self.active_terminal() == Some(id))
    }

    fn retain_visible_pane_sizes(&mut self) {
        let visible: Vec<_> = self
            .active_tab()
            .map(|tab| tab.layout.terminal_ids())
            .unwrap_or_default()
            .into_iter()
            .filter(|id| self.pane_visible(*id))
            .collect();
        self.pane_sizes.retain(|id, _| visible.contains(id));
        self.pane_grids.retain(|id, _| visible.contains(id));
        self.pane_cell_sizes.retain(|id, _| visible.contains(id));
    }

    fn toggle_pane_zoom(&mut self, terminal_id: TerminalId) {
        if !self.can_zoom_pane()
            || !self
                .active_tab()
                .is_some_and(|tab| tab.layout.contains(terminal_id))
        {
            return;
        }
        let tab_id = self.active_tab().unwrap().id;
        terminal_mouse::cancel(self);
        self.preedit.clear();
        if !self.zoomed_tabs.remove(&tab_id) {
            self.zoomed_tabs.insert(tab_id);
        }
        if self.active_terminal() != Some(terminal_id) {
            self.change(Command::SelectTerminal { terminal_id });
        }
        panes::reconcile(self);
        self.retain_visible_pane_sizes();
    }

    fn can_split(&self) -> bool {
        self.ready()
            && self
                .active_tab()
                .is_some_and(|t| t.layout.terminal_ids().len() < griz_protocol::MAX_PANES_PER_TAB)
    }

    fn split_terminal(&mut self, terminal_id: TerminalId, direction: SplitDirection) {
        if !self.can_split()
            || !self
                .active_tab()
                .is_some_and(|tab| tab.layout.contains(terminal_id))
        {
            return;
        }
        // A new split should be visible rather than silently created behind a zoom.
        if let Some(tab_id) = self.active_tab().map(|tab| tab.id) {
            self.zoomed_tabs.remove(&tab_id);
        }
        let split = Command::SplitTerminal {
            terminal_id,
            direction,
        };
        if self.active_terminal() == Some(terminal_id) {
            self.change(split);
            return;
        }

        // The core requires the split target to be selected. Queue both commands
        // on the same ordered connection, and gate input until the split's ack:
        // the intermediate selection snapshot must not re-enable typing.
        self.change(Command::SelectTerminal { terminal_id });
        if self.pending.is_some()
            && let Some(serial) = self.send(split)
        {
            self.pending = Some(serial);
        }
    }

    fn pane_frame(&self, id: TerminalId) -> Option<&griz_protocol::TerminalFrame> {
        let snapshot = self.snapshot.as_ref()?;
        snapshot
            .terminals
            .iter()
            .find(|t| t.id == id)
            .or_else(|| snapshot.terminal.as_ref().filter(|t| t.id == id))
    }

    /// The root view must refresh this from `cx.env().scale` so pane layout reports
    /// physical cell pixels even though layout callbacks do not expose the environment.
    pub(crate) fn set_device_scale(&self, scale: f32) {
        self.device_scale.set(if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        });
    }

    fn physical_cell_size(&self) -> (u16, u16) {
        let (width, height) = terminal_view::cell_size(&self.settings);
        let scale = self.device_scale.get();
        (
            (width * scale).round().clamp(1.0, MAX_CELL_PIXELS) as u16,
            (height * scale).round().clamp(1.0, MAX_CELL_PIXELS) as u16,
        )
    }

    fn layout_pane(&mut self, id: TerminalId, width: f32, height: f32) {
        // Layout callbacks are queued; a pane may have closed or its tab changed
        // before this callback runs. Do not resurrect it or resize a hidden shell.
        if !self.pane_visible(id) {
            return;
        }
        self.pane_sizes.insert(id, (width, height));
        let grid = terminal_view::grid_for(width, height, &self.settings);
        let cell_size = self.physical_cell_size();
        if Some(id) == self.active_terminal() {
            self.grid = grid;
        }
        let grid_changed = self.pane_grids.insert(id, grid) != Some(grid);
        let cell_size_changed = self.pane_cell_sizes.insert(id, cell_size) != Some(cell_size);
        if self.ready() {
            if cell_size_changed || grid_changed {
                self.send(Command::SetCellSize {
                    terminal_id: id,
                    width: cell_size.0,
                    height: cell_size.1,
                });
            }
            if grid_changed {
                self.send(Command::Resize {
                    terminal_id: id,
                    cols: grid.0,
                    rows: grid.1,
                });
            }
        }
    }

    fn active_terminal(&self) -> Option<TerminalId> {
        self.snapshot.as_ref()?.active_terminal
    }

    fn workspace(&self) -> Option<&WorkspaceInfo> {
        let snapshot = self.snapshot.as_ref()?;
        snapshot
            .workspaces
            .iter()
            .find(|w| w.id == snapshot.active_workspace)
    }

    fn shell_exited(&self) -> bool {
        self.snapshot
            .as_ref()
            .and_then(|s| s.terminal.as_ref())
            .is_some_and(|t| t.exited.is_some())
    }

    fn new_workspace_accent(&self) -> griz_protocol::WorkspaceAccent {
        // Workspace IDs follow creation order, independent of selection or sidebar order.
        let previous = self.snapshot.as_ref().and_then(|snapshot| {
            snapshot
                .workspaces
                .iter()
                .max_by_key(|workspace| workspace.id)
                .map(|workspace| workspace.accent)
        });
        self.settings.new_workspace_accent(previous)
    }

    fn ready(&self) -> bool {
        self.online && !self.offline && self.pending.is_none()
    }

    fn connect(&mut self) {
        if self.offline {
            return;
        }
        if let Some(wake) = &self.wake {
            self.restore = self
                .snapshot
                .as_ref()
                .map(|s| (s.core_pid, s.active_workspace, s.active_terminal));
            self.palette.reset_preview();
            self.client = Some(client::Client::start(
                self.grid,
                self.new_workspace_accent(),
                wake.clone(),
            ));
            self.pending = None;
            self.online = false;
            self.preedit.clear();
            self.notice = None;
            self.status = "Connecting to local service…".into();
        }
    }

    fn send(&mut self, command: Command) -> Option<u64> {
        if self.offline || !self.online {
            return None;
        }
        let client = self.client.as_mut()?;
        match client.send(command) {
            Ok(serial) => Some(serial),
            Err(error) => {
                self.notice = Some(error);
                None
            }
        }
    }

    /// Focusing a terminal acknowledges only the notifications actually observed
    /// in that pane. Keep generation/revision guards so a newer result survives.
    fn acknowledge_focused_agents(&mut self) {
        if !self.ready()
            || self.onboarding.is_some()
            || self.settings_open
            || self.dialog.is_some()
            || self.paste_confirmation.is_some()
            || self.palette.is_open()
            || self.breakout.is_some()
        {
            return;
        }
        let Some(id) = self.active_terminal() else {
            return;
        };
        let agents: Vec<_> = self
            .workspace()
            .into_iter()
            .flat_map(|w| &w.terminals)
            .filter(|t| t.id == id)
            .flat_map(|t| &t.agents)
            .filter(|a| a.unread)
            .map(|a| Command::AcknowledgeAgent {
                terminal_id: id,
                generation: a.generation,
                id: a.record.id.clone(),
                revision: a.record.revision,
            })
            .collect();
        for command in agents {
            self.send(command);
        }
    }

    fn change(&mut self, command: Command) {
        self.prefix_waiting = false;
        if self.onboarding.is_some() || !self.ready() || self.paste_confirmation.is_some() {
            return;
        }
        if matches!(&command, Command::SelectTerminal { terminal_id } if Some(*terminal_id) == self.active_terminal())
        {
            self.acknowledge_focused_agents();
        }
        terminal_mouse::cancel(self);
        self.notice = None;
        if let Some(serial) = self.send(command) {
            self.pending = Some(serial);
            self.preedit.clear();
        }
    }

    fn resize(&mut self) {
        if self.ready()
            && let Some(terminal_id) = self.active_terminal()
        {
            let cell_size = self.physical_cell_size();
            self.pane_cell_sizes.insert(terminal_id, cell_size);
            self.send(Command::SetCellSize {
                terminal_id,
                width: cell_size.0,
                height: cell_size.1,
            });
            self.send(Command::Resize {
                terminal_id,
                cols: self.grid.0,
                rows: self.grid.1,
            });
        }
    }

    fn input_blocked(&self) -> bool {
        self.onboarding.is_some()
            || self.settings_open
            || self.dialog.is_some()
            || self.paste_confirmation.is_some()
            || self.palette.is_open()
            || self.breakout.is_some()
            || self.pending.is_some()
            || self.offline
    }

    /// Return whether input changed view-visible state (normally only an error).
    /// Sending input alone needs no GUI rebuild; the echoed screen arrives via poll.
    fn raw_input(&mut self, bytes: Vec<u8>) -> bool {
        // A click may race a previously queued screen. Never type into the old tab.
        if self.input_blocked() {
            return false;
        }
        if !self.online {
            self.notice = Some("Not connected. Click Reconnect.".into());
            return true;
        }
        if self.shell_exited() {
            self.notice = Some("Shell has exited. Click Start new shell above.".into());
            return true;
        }
        if bytes.len() > griz_protocol::MAX_INPUT {
            self.notice = Some("Input rejected: limit is 256 KiB".into());
            return true;
        }
        let had_selection = self.terminal_mouse.selection.take().is_some();
        if let Some(terminal_id) = self.active_terminal() {
            return self
                .send(Command::Input {
                    terminal_id,
                    data: bytes,
                })
                .is_none()
                || had_selection;
        }
        false
    }

    fn key_input(&mut self, event: KeyInput) -> bool {
        if self.input_blocked() {
            return false;
        }
        if !self.online {
            self.notice = Some("Not connected. Click Reconnect.".into());
            return true;
        }
        if self.shell_exited() {
            self.notice = Some("Shell has exited. Click Start new shell above.".into());
            return true;
        }
        if event.validate().is_err() {
            self.notice = Some("Key input rejected".into());
            return true;
        }
        let had_selection = self.terminal_mouse.selection.take().is_some();
        if let Some(terminal_id) = self.active_terminal() {
            return self.send(Command::Key { terminal_id, event }).is_none() || had_selection;
        }
        false
    }

    fn request_paste(&mut self, text: &str) -> bool {
        if self.onboarding.is_some()
            || self.settings_open
            || self.dialog.is_some()
            || self.paste_confirmation.is_some()
            || self.palette.is_open()
            || self.pending.is_some()
            || self.offline
        {
            return false;
        }
        if !self.online {
            self.notice = Some("Not connected. Click Reconnect.".into());
            return true;
        }
        if self.shell_exited() {
            self.notice = Some("Shell has exited. Click Start new shell above.".into());
            return true;
        }
        if text.len() > griz_protocol::MAX_INPUT {
            self.notice = Some("Paste rejected: limit is 256 KiB of UTF-8 text".into());
            return true;
        }
        let had_selection = self.terminal_mouse.selection.take().is_some();
        if let Some(terminal_id) = self.active_terminal() {
            return self
                .send(Command::Paste {
                    terminal_id,
                    text: text.to_owned(),
                })
                .is_none()
                || had_selection;
        }
        false
    }

    fn paste_confirmation_current(&self, confirmation: client::PasteConfirmation) -> bool {
        self.ready()
            && self.active_terminal() == Some(confirmation.terminal_id)
            && self
                .pane_frame(confirmation.terminal_id)
                .is_some_and(|frame| {
                    frame.shell_pid == confirmation.shell_pid && frame.exited.is_none()
                })
    }

    fn show_paste_confirmation(&mut self, confirmation: client::PasteConfirmation) {
        if !self.paste_confirmation_current(confirmation)
            || self.onboarding.is_some()
            || self.settings_open
            || self.dialog.is_some()
            || self.palette.is_open()
            || self.breakout.is_some()
        {
            self.send(Command::CancelPaste {
                paste_id: confirmation.paste_id,
            });
            return;
        }
        terminal_mouse::cancel(self);
        self.prefix_waiting = false;
        self.preedit.clear();
        self.paste_confirmation = Some(confirmation);
    }

    fn confirm_paste(&mut self) {
        let Some(confirmation) = self.paste_confirmation.take() else {
            return;
        };
        self.send(Command::ConfirmPaste {
            paste_id: confirmation.paste_id,
        });
    }

    fn cancel_paste(&mut self) {
        let Some(confirmation) = self.paste_confirmation.take() else {
            return;
        };
        self.send(Command::CancelPaste {
            paste_id: confirmation.paste_id,
        });
    }

    fn apply(&mut self, snapshot: ViewState) {
        if self.pending.is_some_and(|serial| snapshot.ack < serial) {
            return;
        }
        agents_ui::update_completions(self, &snapshot);
        let selection_changed = self.pending.is_some()
            || !self.online
            || self.active_terminal() != snapshot.active_terminal;
        self.pending = None;
        self.online = !self.offline;
        let old_terminal = self.active_terminal();
        let old_tab = self.active_tab().cloned();
        self.status = match &snapshot.terminal {
            Some(t) => match &t.exited {
                Some(status) => format!("Shell exited: {status} · use Start new shell"),
                None => format!(
                    "Connected · core {} · shell {} · {} × {}",
                    snapshot.core_pid, t.shell_pid, t.screen.cols, t.screen.rows
                ),
            },
            None if snapshot.workspaces.is_empty() => {
                "No workspaces. Create a workspace with + in the sidebar to get started.".into()
            }
            None => "No terminals in this workspace. Open a terminal to get started.".into(),
        };
        if let Some(Dialog::WorkspaceMenu(id, _)) = &self.dialog
            && !snapshot
                .workspaces
                .iter()
                .any(|workspace| workspace.id == *id)
        {
            self.dialog = None;
        }
        if self
            .snapshot
            .as_ref()
            .is_some_and(|old| old.core_pid != snapshot.core_pid)
            || self.terminal_mouse.selection.as_ref().is_some_and(|s| {
                self.pane_frame(s.id).is_some_and(|old| {
                    snapshot
                        .terminals
                        .iter()
                        .chain(snapshot.terminal.iter())
                        .any(|new| new.id == s.id && new.shell_pid != old.shell_pid)
                })
            })
        {
            terminal_mouse::discard(self);
        }
        if self
            .snapshot
            .as_ref()
            .is_some_and(|old| old.core_pid != snapshot.core_pid)
        {
            self.zoomed_tabs.clear();
            self.pane_interaction = Default::default();
        }
        self.zoomed_tabs.retain(|id| {
            snapshot.workspaces.iter().any(|w| {
                w.tabs
                    .iter()
                    .any(|tab| tab.id == *id && tab.layout.terminal_ids().len() > 1)
            })
        });
        self.snapshot = Some(snapshot);
        if self
            .paste_confirmation
            .is_some_and(|confirmation| !self.paste_confirmation_current(confirmation))
        {
            self.paste_confirmation = None;
        }
        panes::reconcile(self);
        terminal_mouse::reconcile(self);
        if self.shell_exited() || old_terminal != self.active_terminal() {
            self.preedit.clear();
        }
        if let Some((core_pid, workspace_id, terminal_id)) = self.restore.take()
            && self.snapshot.as_ref().is_some_and(|s| {
                s.core_pid == core_pid && s.workspaces.iter().any(|w| w.id == workspace_id)
            })
        {
            self.change(Command::SelectWorkspace { workspace_id });
            if let Some(terminal_id) = terminal_id
                && self.snapshot.as_ref().is_some_and(|s| {
                    s.workspaces.iter().any(|w| {
                        w.id == workspace_id && w.terminals.iter().any(|t| t.id == terminal_id)
                    })
                })
                && let Some(serial) = self.send(Command::SelectTerminal { terminal_id })
            {
                self.pending = Some(serial);
            }
        }
        // Reconcile once on attachment/selection/layout changes, not on every frame:
        // differently-sized windows must not fight over PTY sizes indefinitely.
        let layout_changed = old_tab.as_ref() != self.active_tab();
        self.retain_visible_pane_sizes();
        if (selection_changed || layout_changed) && self.ready() {
            for (id, (width, height)) in self.pane_sizes.clone() {
                let grid = terminal_view::grid_for(width, height, &self.settings);
                let cell_size = self.physical_cell_size();
                self.pane_grids.insert(id, grid);
                self.pane_cell_sizes.insert(id, cell_size);
                let Some(frame) = self.pane_frame(id) else {
                    continue;
                };
                let grid_mismatch = (frame.screen.cols, frame.screen.rows) != grid;
                let cell_size_mismatch =
                    (frame.screen.cell_width, frame.screen.cell_height) != cell_size;
                if cell_size_mismatch || grid_mismatch {
                    self.send(Command::SetCellSize {
                        terminal_id: id,
                        width: cell_size.0,
                        height: cell_size.1,
                    });
                }
                if grid_mismatch {
                    self.send(Command::Resize {
                        terminal_id: id,
                        cols: grid.0,
                        rows: grid.1,
                    });
                }
            }
            if self
                .active_tab()
                .is_some_and(|t| t.layout.terminal_ids().len() == 1)
                && self
                    .active_terminal()
                    .is_some_and(|id| !self.pane_sizes.contains_key(&id))
                && self.screen().is_some_and(|s| (s.cols, s.rows) != self.grid)
            {
                self.resize();
            }
        }
        command_palette::sync_preview(self);
        if old_terminal != self.active_terminal() && self.pending.is_none() {
            self.acknowledge_focused_agents();
        }
    }

    fn request_close_terminal(&mut self, id: TerminalId, tx: &mut Tx) {
        if !self.ready()
            || self.onboarding.is_some()
            || self.settings_open
            || self.dialog.is_some()
            || self.paste_confirmation.is_some()
            || self.palette.is_open()
        {
            return;
        }
        let Some(workspace) = self.snapshot.as_ref().and_then(|s| {
            s.workspaces
                .iter()
                .find(|w| w.terminals.iter().any(|t| t.id == id))
        }) else {
            return;
        };
        if workspace.terminals.len() == 1 {
            // Capture this terminal, not the current selection: confirming later must
            // never close a different shell after a catalog or selection update.
            self.open_dialog(Dialog::CloseTerminal(id, workspace.name.clone()), tx);
        } else {
            self.change(Command::CloseTerminal { terminal_id: id });
            tx.blur();
        }
    }

    fn open_dialog(&mut self, dialog: Dialog, tx: &mut Tx) {
        if self.onboarding.is_some()
            || self.settings_open
            || self.paste_confirmation.is_some()
            || self.breakout.is_some()
            || !self.ready()
        {
            return;
        }
        let value = match &dialog {
            Dialog::RenameWorkspace(id) => self
                .snapshot
                .as_ref()
                .and_then(|s| s.workspaces.iter().find(|w| w.id == *id))
                .and_then(|w| w.custom_name.as_deref())
                .unwrap_or(""),
            // Other dialogs start blank; the core resolves their directory defaults.
            _ => "",
        };
        let value = value.to_owned();
        terminal_mouse::cancel(self);
        command_palette::close(self);
        self.draft = TextEdit::new(value);
        self.draft.focused = !matches!(
            dialog,
            Dialog::CloseTerminal(..) | Dialog::CloseWorkspace(..) | Dialog::WorkspaceMenu(..)
        );
        self.preedit.clear();
        self.prefix_waiting = false;
        self.dialog = Some(dialog);
        tx.blur();
    }

    fn submit_dialog(&mut self, tx: &mut Tx) {
        if !self.ready() {
            return;
        }
        let value = self.draft.text.trim().to_owned();
        let command = match self.dialog.clone() {
            Some(Dialog::NewWorkspace) => Command::CreateWorkspace {
                name: value,
                accent: self.new_workspace_accent(),
            },
            Some(Dialog::RenameWorkspace(workspace_id)) => Command::RenameWorkspace {
                workspace_id,
                name: value,
            },
            Some(Dialog::NewTerminal(workspace_id)) => Command::CreateTerminal {
                workspace_id,
                cwd: (!value.is_empty()).then_some(value),
            },
            Some(Dialog::CloseWorkspace(workspace_id, _)) => {
                Command::CloseWorkspace { workspace_id }
            }
            Some(Dialog::CloseTerminal(terminal_id, _)) => Command::CloseTerminal { terminal_id },
            Some(Dialog::WorkspaceMenu(..)) | None => return,
        };
        self.dialog = None;
        self.change(command);
        tx.blur();
    }
}

fn poll(state: &mut State, now: f64, tx: &mut Tx) -> bool {
    let game_changed = breakout::poll(state, now, tx);
    let toast_changed = terminal_mouse::poll(state, tx);
    let Some(client) = &state.client else {
        return game_changed || toast_changed;
    };
    let (snapshot, paste_confirmation, error, disconnected) = {
        let mut inbox = client.inbox.lock().unwrap();
        (
            inbox.view.take(),
            inbox.paste_confirmation.take(),
            inbox.error.take(),
            std::mem::take(&mut inbox.disconnected),
        )
    };
    let changed = game_changed
        || toast_changed
        || snapshot.is_some()
        || paste_confirmation.is_some()
        || error.is_some()
        || disconnected;
    if let Some(snapshot) = snapshot {
        state.apply(snapshot);
    }
    if let Some(confirmation) = paste_confirmation {
        state.show_paste_confirmation(confirmation);
    }
    if let Some(error) = error {
        state.notice = Some(error);
    }
    if disconnected {
        terminal_mouse::cancel(state);
        if matches!(state.dialog, Some(Dialog::WorkspaceMenu(..))) {
            state.dialog = None;
        }
        state.prefix_waiting = false;
        state.paste_confirmation = None;
        state.online = false;
        state.pending = None;
        state.preedit.clear();
        state.status = "Disconnected. Click Reconnect.".into();
    }
    if changed {
        tx.instant();
    }
    changed
}

fn terminal_focus(state: &State, tx: &Tx) -> bool {
    tx.focused().is_none_or(|key| {
        key == "terminal"
            || state
                .active_terminal()
                .is_some_and(|id| key == format!("terminal-viewport-{id}"))
    })
}

fn app_shortcut(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if state.recording.is_some() || state.prefix_recording.is_some() {
        return settings_ui::record_key(state, event, tx);
    }
    if state.onboarding.is_some() {
        return true;
    }
    if rune::Chord::parse("mod+comma")
        .unwrap()
        .matches_tx(event, tx)
    {
        if !tx.key_repeat() {
            state.open_settings(tx);
        }
        return true;
    }
    if !tx.key_repeat() {
        state.prefix_consumed = false;
    } else if state.prefix_consumed {
        return true;
    }
    if state.settings_open
        || state.dialog.is_some()
        || state.paste_confirmation.is_some()
        || state.palette.is_open()
        || !terminal_focus(state, tx)
    {
        state.prefix_waiting = false;
    } else if state.prefix_waiting {
        // Repeats never complete a sequence or leak its suffix into the shell.
        if tx.key_repeat() {
            return true;
        }
        state.prefix_waiting = false;
        state.prefix_consumed = true;
        if event.key == rune::Key::Escape {
            return true;
        }
        if state
            .settings
            .prefix()
            .is_some_and(|c| c.matches_tx(event, tx))
        {
            // Press the prefix twice to pass one native key event through to a nested TUI
            // or shell. This is the only terminal pass; terminal_key returns immediately.
            if let Some(event) = input::key(event, tx) {
                state.key_input(event);
            }
        } else if let Some(action) = Action::ALL.into_iter().find(|action| {
            state
                .settings
                .prefix_chord(*action)
                .is_some_and(|c| c.matches_tx(event, tx))
        }) {
            state.act(action, tx);
        }
        // Unknown suffixes cancel the sequence without typing either key.
        return true;
    } else if terminal_focus(state, tx)
        && !state.settings_open
        && state.dialog.is_none()
        && state.paste_confirmation.is_none()
        && !state.palette.is_open()
        && state
            .settings
            .prefix()
            .is_some_and(|c| c.matches_tx(event, tx))
    {
        if !tx.key_repeat() {
            state.prefix_waiting = true;
            state.preedit.clear();
        }
        return true;
    }
    if state.palette.is_open() && command_palette::key(state, event, tx) {
        return true;
    }
    for action in [Action::QuickOpen, Action::CommandPalette] {
        if state.settings.matches(action, event, tx) {
            if !tx.key_repeat()
                && !state.settings_open
                && state.dialog.is_none()
                && state.paste_confirmation.is_none()
            {
                command_palette::open(state, action, tx);
            }
            return true;
        }
    }
    // App-wide commands also work in Settings and text fields. Consuming Close while
    // a modal is open prevents AppKit's standard Cmd-W fallback from closing the window.
    for action in [
        Action::IncreaseFontSize,
        Action::DecreaseFontSize,
        Action::CloseTerminal,
    ] {
        if state.settings.matches(action, event, tx) {
            if !tx.key_repeat() || action != Action::CloseTerminal {
                state.act(action, tx);
            }
            return true;
        }
    }
    if state.settings_open
        || state.dialog.is_some()
        || state.paste_confirmation.is_some()
        || state.palette.is_open()
    {
        return false;
    }
    if terminal_focus(state, tx) {
        for action in Action::ALL {
            if state.settings.matches(action, event, tx) {
                if !tx.key_repeat() {
                    state.act(action, tx);
                }
                return true;
            }
        }
    }
    false
}

fn terminal_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if panes::gesture_key(state, event) {
        return true;
    }
    if app_shortcut(state, event, tx) {
        return true;
    }
    if state.settings_open
        || state.dialog.is_some()
        || state.paste_confirmation.is_some()
        || state.palette.is_open()
    {
        return false;
    }
    if (rune::Chord::parse("mod+c").unwrap().matches_tx(event, tx)
        || rune::Chord::parse("ctrl+shift+c")
            .unwrap()
            .matches_tx(event, tx))
        && terminal_mouse::copy_selection(state, tx)
    {
        return true;
    }
    if event.key == rune::Key::Escape && state.terminal_mouse.selection.is_some() {
        terminal_mouse::cancel(state);
        tx.instant();
        return true;
    }
    if let Some(event) = input::key(event, tx) {
        if !state.key_input(event) {
            tx.live_only();
        }
        true
    } else {
        false
    }
}

fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if state.paste_confirmation.is_some() {
        return true;
    }
    if breakout::key(state, event, tx) {
        return true;
    }
    if panes::gesture_key(state, event) {
        return true;
    }
    if tx.focused().is_none() {
        terminal_key(state, event, tx)
    } else {
        app_shortcut(state, event, tx)
    }
}

fn on_ime(state: &mut State, event: &Ime, tx: &mut Tx) -> bool {
    if state.prefix_waiting {
        state.preedit.clear();
        return true;
    }
    if state.onboarding.is_some()
        || state.settings_open
        || state.dialog.is_some()
        || state.paste_confirmation.is_some()
        || state.palette.is_open()
        || state.breakout.is_some()
        || !terminal_focus(state, tx)
    {
        return false;
    }
    match event {
        Ime::Preedit(text, _) if state.ready() => state.preedit = text.clone(),
        Ime::Commit(text) => {
            let had_preedit = !state.preedit.is_empty();
            state.preedit.clear();
            // An IME commit has composed text but no reliable native press/physical/release
            // event. Keep it as raw UTF-8 instead of fabricating a Kitty keyboard event.
            if !state.raw_input(text.as_bytes().to_vec()) && !had_preedit {
                tx.live_only();
            }
        }
        Ime::Disabled => state.preedit.clear(),
        _ => {}
    }
    true
}

fn view(state: &State, cx: &mut Cx<State>) -> El {
    state.set_device_scale(cx.env().scale);
    // A monitor/DPI change can leave every point-space pane rect unchanged. Rune's
    // ordinary layout watchers then do not fire. Remount this inert probe only when
    // scale changes, so a queued state callback refreshes physical cell geometry.
    ui::view(state, cx).child(
        rune::el()
            .key(format!(
                "terminal-device-scale-{}",
                state.device_scale.get().to_bits()
            ))
            .size(0.0, 0.0)
            .absolute(0.0, 0.0)
            .inert()
            .on_layout_tx(|state: &mut State, _, tx| {
                for (id, (width, height)) in state.pane_sizes.clone() {
                    state.layout_pane(id, width, height);
                }
                tx.live_only();
            }),
    )
}

fn main() {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if cli::handles(&args) {
        if let Err(error) = cli::run(args) {
            eprintln!("griz: {error}");
            std::process::exit(1);
        }
        return;
    }
    run_gui(args);
}

fn run_gui(args: Vec<String>) {
    rune::prewarm_gpu();
    let mut args = args.into_iter();
    let mut rune_args = Vec::new();
    let mut initial = State::default();
    while let Some(arg) = args.next() {
        if arg == "--debug" {
            initial.debug = true;
        } else if arg == "--frame" {
            let result = args
                .next()
                .ok_or("--frame needs a JSON view event file".to_string())
                .and_then(|path| std::fs::read(path).map_err(|e| e.to_string()))
                .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()));
            match result {
                Ok(Event::View { state }) => {
                    initial.offline = true;
                    initial.apply(state);
                }
                Ok(_) => {
                    eprintln!("griz: --frame requires a protocol view event");
                    std::process::exit(1);
                }
                Err(error) => {
                    eprintln!("griz: {error}");
                    std::process::exit(1);
                }
            }
        } else {
            rune_args.push(arg);
        }
    }
    // Tests and offline captures use in-memory defaults and never touch user preferences.
    if !initial.offline {
        initial.prefs = rune::prefs::Prefs::open("griz");
        (initial.settings, initial.settings_error) = Settings::from_store(&initial.prefs);
        initial.cli_status = onboarding::detect();
        if onboarding::needs_setup(&initial.prefs) {
            initial.onboarding = Some(onboarding::Step::Welcome);
        }
    }
    let spec: AppSpec<State> = AppSpec {
        scenes: &[
            ("settings", |s| s.settings_open = true),
            ("setup", |s| {
                s.cli_status = onboarding::detect();
                s.setup_message = None;
                s.onboarding = Some(onboarding::Step::Welcome);
            }),
            ("shortcuts", |s| {
                s.settings_open = true;
                s.settings_page = settings_ui::Page::Shortcuts;
            }),
        ],
        setup: Some(|state, wake| state.wake = Some(wake)),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("Griz", (1100.0, 720.0), State::default, view)
    };
    // Embedded so development launches have the same Dock/app-switcher identity.
    if let Err(error) =
        rune::set_app_icon(include_bytes!("../assets/app-icon/terminal-gremlin.png").to_vec())
    {
        eprintln!("griz: could not load app icon: {error}");
    }
    let app = App::new(spec)
        .init(move || initial)
        .args(rune_args)
        .on_ime(on_ime)
        .menu_item(
            rune::MenuItem::new("Settings…", State::open_settings)
                .id("settings")
                .key_equivalent("mod+comma".parse().expect("settings shortcut"))
                .keys_first(),
        )
        .menu_item(rune::MenuItem::new("Setup Guide…", State::open_onboarding).id("setup"))
        .titlebar(Titlebar::new(TITLEBAR_HEIGHT));
    let handle = app.handle();
    app.on_ready(move |_| {
        handle.update(|state, tx| {
            state.connect();
            tx.instant();
        });
    })
    .run();
}

#[cfg(test)]
mod tests;
