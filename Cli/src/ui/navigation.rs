//! A screen replaces a screen, never a stack of responses that happen to arrive.
//! Pending forms retain their own field state while a foreground reader owns its keys.
use super::{App, Awaiting, Panel};

impl App {
    pub(super) fn show_panel(&mut self, panel: Panel) {
        let dropped_sessions = self
            .awaiting
            .values()
            .any(|request| matches!(request, Awaiting::Sessions));
        self.awaiting.retain(|_, request| {
            !matches!(
                request,
                Awaiting::Context
                    | Awaiting::Logs
                    | Awaiting::Shells
                    | Awaiting::SubAgents
                    | Awaiting::Capabilities
                    | Awaiting::Sessions
                    | Awaiting::UndoFiles { .. }
                    | Awaiting::UndoDiff { .. }
                    | Awaiting::RewindPreview
            )
        });
        self.panel = panel;
        if self.transition.as_ref().is_some_and(|t| t.is_panel) {
            self.transition = None;
        }
        // Replacing the screen drops the session-list request; its indicator
        // must go with it, or "Loading sessions…" would outlive the load and
        // stick on screen. A full-screen transition begun elsewhere is not
        // this request's and stays.
        if dropped_sessions {
            self.end_sessions_loading();
        }
        self.panel_row = 0;
        self.panel_view.reset();
        self.log_open.clear();
        self.shell_open.clear();
        self.sub_agent_open = None;
        self.undo_diff = None;
        self.undo_armed = None;
        self.undo_refused = None;
        self.rewind_armed = None;
        self.cancel_selection();
        self.transcript_dirty = true;
    }

    pub(super) fn composer_visible(&self) -> bool {
        self.panel != Panel::Settings
            && self.session_picker.is_none()
            && self.questions.is_none()
            && self.mcp_input.is_none()
            && self.pending.is_none()
    }
}
