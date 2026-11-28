//! Menus, keyboard shortcuts and UI-level commands. The menu bar is the engine's After Effects
//! menu tree (`effectcraft_engine::menus`): every entry is an engine command, and frontend-only
//! commands (viewer zoom, panels, dialogs…) come back as `Event::Frontend` and are performed by
//! [`frontend`]. [`UI_COMMANDS`] holds the remaining UI-only shortcuts (tools, timeline
//! navigation, reveal keys). `invoke` is the single entry point used by menus, shortcuts and the
//! control channel.

use serde_json::{Value, json};

use crate::EffectcraftApp;
use crate::dock::{PanelKind, WorkspaceExt as _};
use crate::state::{Resolution, Tool};
use effectcraft_engine::menus::{MenuEntry, MenuNode};

mod bar;
mod commands;
mod entries;
mod frontend;
mod invoke;
mod shortcuts;

pub use bar::menu_bar;
pub(crate) use bar::{dyn_ctx, entry_for, menu_contents, submenu_at};
pub use commands::UI_COMMANDS;
pub use entries::{MenuItem, menu_items, menus};
pub(crate) use entries::{entry_checked, entry_enabled, entry_label, entry_shortcut, menu_choice, panel_shown};
pub use frontend::frontend;
#[cfg(test)]
use frontend::zoom_step;
pub(crate) use frontend::{dialog_answered, import_aep_projects, run_engine};
pub use invoke::{invoke, panel_command_id, reveal, waits_on_dialog};
#[cfg(test)]
use shortcuts::modifiers_at_start;
pub use shortcuts::{Binding, bindings, chord_matches, forwardable_during_text_edit, handle_shortcuts, handle_tab_shortcut, parse_shortcut, shortcut_text};

pub struct UiCommand {
    pub id: &'static str,
    pub label: &'static str,
    pub menu: &'static [&'static str],
    pub shortcut: Option<&'static str>,
}

#[cfg(test)]
mod tests;

#[path = "menus_held_tools.rs"]
mod held_tools;

pub(crate) fn set_tool(app: &mut EffectcraftApp, ctx: &egui::Context, tool: Tool) {
    held_tools::explicit_choice(app, ctx);
    app.ui.tool = tool;
    if tool == Tool::Selection {
        app.ui.viewer.gizmo = crate::state::GizmoMode::Universal;
    }
}

fn background_save_params(app: &EffectcraftApp, id: &str, params: &mut Value) {
    // Event-loop hosts already opt into background auto-save; native menu saves use the same
    // policy. Explicit engine calls remain synchronous unless they request background work.
    if app.session.autosave.background && matches!(id, "file.save" | "file.saveAs" | "file.incrementAndSave") {
        if params.is_null() {
            *params = json!({});
        }
        if let Some(params) = params.as_object_mut() {
            params.entry("background").or_insert(Value::Bool(true));
        }
    }
}
