//! Keyboard policy independent of key state/repeat delivery and UI callbacks.
use slint::winit_030::winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};

#[derive(Clone, Copy, Default)]
pub struct Modifiers {
    pub control: bool,
    pub shift: bool,
    pub alt_or_super: bool,
}
#[derive(Clone, Copy, Default)]
pub struct Context {
    pub has_document: bool,
    pub text_input: bool,
    pub search_input: bool,
    pub viewer: bool,
    pub author_picker: bool,
    pub format_picker: bool,
    pub search_open: bool,
    pub has_selection: bool,
    pub edit_mode: bool,
    pub pdf_history: bool,
    pub library_pdf: bool,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scroll {
    ScreenUp,
    ScreenDown,
    Start,
    End,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Open,
    Close,
    SwitchTab(bool),
    Search,
    CloseSearch,
    SearchHit(bool),
    EditField(i32),
    CopySelection,
    ClearSelection,
    CancelEdit,
    History(bool),
    SaveLibrary,
    SaveCopy,
    Zoom(i32),
    FitWidth,
    Scroll(Scroll),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogAction {
    Cancel,
    Toggle,
    FocusContinue,
    FocusDiscard,
    Accept,
}
/// A modal's two choices own keyboard navigation; document/field shortcuts
/// cannot receive Tab or Enter through the dimmed background.
pub fn dialog_action(key: &Key, modifiers: Modifiers) -> Option<DialogAction> {
    if modifiers.control || modifiers.alt_or_super {
        return None;
    }
    match key {
        Key::Named(NamedKey::Escape) => Some(DialogAction::Cancel),
        Key::Named(NamedKey::Tab | NamedKey::ArrowUp | NamedKey::ArrowDown) => {
            Some(DialogAction::Toggle)
        }
        Key::Named(NamedKey::ArrowLeft) => Some(DialogAction::FocusContinue),
        Key::Named(NamedKey::ArrowRight) => Some(DialogAction::FocusDiscard),
        Key::Named(NamedKey::Enter | NamedKey::Space) => Some(DialogAction::Accept),
        _ => None,
    }
}
impl Action {
    pub fn repeats(self) -> bool {
        matches!(self, Self::Zoom(_) | Self::Scroll(_))
    }
}

pub fn resolve(physical: &PhysicalKey, logical: &Key, m: Modifiers, c: Context) -> Option<Action> {
    use Action as A;
    if m.alt_or_super {
        return None;
    }
    if m.control {
        let code = match physical {
            PhysicalKey::Code(code) => *code,
            _ => return None,
        };
        return match code {
            KeyCode::KeyO if !m.shift => Some(A::Open),
            KeyCode::KeyW if !m.shift => Some(A::Close),
            KeyCode::KeyS
                if (m.shift || c.edit_mode || c.library_pdf)
                    && c.has_document
                    && !c.author_picker
                    && !c.format_picker =>
            {
                Some(if c.library_pdf && !m.shift {
                    A::SaveLibrary
                } else {
                    A::SaveCopy
                })
            }
            KeyCode::Tab => Some(A::SwitchTab(m.shift)),
            KeyCode::KeyF if !m.shift => Some(A::Search),
            KeyCode::KeyZ
                if !m.shift
                    && (c.edit_mode || (c.viewer && c.pdf_history))
                    && c.has_document
                    && !c.text_input
                    && !c.author_picker
                    && !c.format_picker =>
            {
                Some(A::History(false))
            }
            KeyCode::KeyY
                if !m.shift
                    && (c.edit_mode || (c.viewer && c.pdf_history))
                    && c.has_document
                    && !c.text_input
                    && !c.author_picker
                    && !c.format_picker =>
            {
                Some(A::History(true))
            }
            KeyCode::KeyC if !m.shift && c.text_input => Some(A::EditField(0)),
            KeyCode::KeyV if !m.shift && c.text_input => Some(A::EditField(1)),
            KeyCode::KeyX if !m.shift && c.text_input => Some(A::EditField(2)),
            KeyCode::KeyA if !m.shift && c.text_input => Some(A::EditField(3)),
            KeyCode::KeyC if !m.shift && c.viewer && c.has_selection => Some(A::CopySelection),
            KeyCode::Equal | KeyCode::NumpadAdd if c.has_document => Some(A::Zoom(1)),
            KeyCode::Minus | KeyCode::NumpadSubtract if !m.shift && c.has_document => {
                Some(A::Zoom(-1))
            }
            KeyCode::Digit0 | KeyCode::Numpad0 if !m.shift && c.has_document => Some(A::FitWidth),
            _ => None,
        };
    }
    match logical {
        Key::Named(NamedKey::Escape) if c.author_picker || c.format_picker => None,
        Key::Named(NamedKey::Escape) if c.edit_mode => Some(A::CancelEdit),
        Key::Named(NamedKey::Escape) if c.viewer && c.has_selection => Some(A::ClearSelection),
        Key::Named(NamedKey::Escape) if c.search_open => Some(A::CloseSearch),
        Key::Named(NamedKey::Enter) if c.search_open && c.search_input => {
            Some(A::SearchHit(m.shift))
        }
        Key::Named(key)
            if !m.shift
                && c.has_document
                && !c.text_input
                && !c.author_picker
                && !c.format_picker =>
        {
            let scroll = match key {
                NamedKey::PageUp => Scroll::ScreenUp,
                NamedKey::PageDown => Scroll::ScreenDown,
                NamedKey::Home => Scroll::Start,
                NamedKey::End => Scroll::End,
                _ => return None,
            };
            Some(A::Scroll(scroll))
        }
        _ => None,
    }
}

/// A screen step retains 10% overlap. Invalid/unfinished layout has no target.
pub fn scroll_target(top: f32, height: f32, limit: f32, command: Scroll) -> Option<f32> {
    if !top.is_finite() || !height.is_finite() || !limit.is_finite() || height <= 0.0 || limit < 0.0
    {
        return None;
    }
    let top = top.clamp(0.0, limit);
    Some(match command {
        Scroll::ScreenUp => (top - height * 0.9).max(0.0),
        Scroll::ScreenDown => (top + height * 0.9).min(limit),
        Scroll::Start => 0.0,
        Scroll::End => limit,
    })
}
