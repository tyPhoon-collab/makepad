use super::keys::{BACKSPACE, DELETE};
use std::collections::HashMap;

#[derive(Default)]
struct ImeKeyEvent {
    view: Option<usize>,
    composition: bool,
    committed: bool,
    handled: bool,
    command: bool,
    cancel: bool,
}

impl ImeKeyEvent {
    fn consumed(&self) -> bool {
        self.committed
            || (self.composition
                && (self.handled || self.cancel)
                && (!self.command || self.cancel))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyDown {
    Suppress,
    Press,
    Repeat,
}

#[derive(Default)]
pub(crate) struct ImeKeyboard {
    // AppKit can dispatch another event synchronously from an input callback.
    events: Vec<ImeKeyEvent>,
    // Whether Makepad received a press and needs its matching release.
    presses: HashMap<u16, bool>,
}

impl ImeKeyboard {
    pub(crate) fn begin_key_down(&mut self) {
        self.events.push(ImeKeyEvent::default());
    }

    pub(crate) fn begin_input_context(&mut self, view: usize, marked: bool) {
        if let Some(event) = self.events.last_mut() {
            *event = ImeKeyEvent {
                view: Some(view),
                composition: marked,
                ..Default::default()
            };
        }
    }

    fn event_for_view(&mut self, view: usize) -> Option<&mut ImeKeyEvent> {
        self.events.last_mut().filter(|event| event.view == Some(view))
    }

    pub(crate) fn composition_changed(&mut self, view: usize) {
        if let Some(event) = self.event_for_view(view) {
            event.composition = true;
        }
    }

    pub(crate) fn committed(&mut self, view: usize) {
        if let Some(event) = self.event_for_view(view) {
            event.composition = true;
            event.committed = true;
        }
    }

    pub(crate) fn command(&mut self, view: usize, cancel: bool) {
        if let Some(event) = self.event_for_view(view) {
            event.command = true;
            event.cancel |= cancel;
        }
    }

    pub(crate) fn end_input_context(&mut self, view: usize, handled: bool, marked: bool) {
        if let Some(event) = self.event_for_view(view) {
            event.handled = handled;
            event.composition |= marked;
        }
    }

    pub(crate) fn end_key_down(&mut self, key: u16, repeat: bool) -> KeyDown {
        let event = self.events.pop().unwrap_or_default();
        let consumed = event.consumed();
        if !repeat {
            self.presses.insert(key, !consumed);
            return if consumed { KeyDown::Suppress } else { KeyDown::Press };
        }

        let pressed = self.presses.entry(key).or_insert(!consumed);
        if consumed {
            KeyDown::Suppress
        } else if *pressed {
            KeyDown::Repeat
        } else if matches!(key, BACKSPACE | DELETE) && !event.composition {
            // The IME owned the physical press. Start a new sequence for the app.
            *pressed = true;
            KeyDown::Press
        } else {
            KeyDown::Suppress
        }
    }

    pub(crate) fn key_up(&mut self, key: u16) -> bool {
        self.presses.remove(&key).unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::{ImeKeyboard, KeyDown, BACKSPACE, DELETE};

    const VIEW: usize = 1;
    const RETURN: u16 = 36;
    const ESCAPE: u16 = 53;

    fn begin(ime: &mut ImeKeyboard, marked: bool) {
        ime.begin_key_down();
        ime.begin_input_context(VIEW, marked);
    }

    #[test]
    fn inactive_or_other_views_do_not_consume_keys() {
        let mut ime = ImeKeyboard::default();
        ime.begin_key_down();
        ime.composition_changed(VIEW);
        assert_eq!(ime.end_key_down(RETURN, false), KeyDown::Press);
        assert!(ime.key_up(RETURN));

        begin(&mut ime, false);
        ime.composition_changed(VIEW + 1);
        ime.end_input_context(VIEW, true, false);
        assert_eq!(ime.end_key_down(RETURN, false), KeyDown::Press);
    }

    #[test]
    fn ordinary_text_and_unhandled_shortcuts_are_forwarded() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, false);
        ime.end_input_context(VIEW, true, false);
        assert_eq!(ime.end_key_down(0, false), KeyDown::Press);
        assert!(ime.key_up(0));

        begin(&mut ime, true);
        ime.end_input_context(VIEW, false, true);
        assert_eq!(ime.end_key_down(9, false), KeyDown::Press);
        assert!(ime.key_up(9));
    }

    #[test]
    fn unhandled_shortcut_can_commit_pending_composition() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.composition_changed(VIEW);
        ime.end_input_context(VIEW, false, false);
        assert_eq!(ime.end_key_down(9, false), KeyDown::Press);
        assert!(ime.key_up(9));
    }

    #[test]
    fn candidate_commit_consumes_return_but_next_press_submits() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.composition_changed(VIEW);
        ime.end_input_context(VIEW, true, false);
        assert_eq!(ime.end_key_down(RETURN, false), KeyDown::Suppress);
        assert!(!ime.key_up(RETURN));

        begin(&mut ime, false);
        ime.command(VIEW, false);
        ime.end_input_context(VIEW, true, false);
        assert_eq!(ime.end_key_down(RETURN, false), KeyDown::Press);
        assert!(ime.key_up(RETURN));
    }

    #[test]
    fn commit_consumes_return_even_when_ime_also_sends_command_or_returns_unhandled() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.committed(VIEW);
        ime.command(VIEW, false);
        ime.end_input_context(VIEW, false, false);
        assert_eq!(ime.end_key_down(RETURN, false), KeyDown::Suppress);
        assert!(!ime.key_up(RETURN));
    }

    #[test]
    fn deleting_last_preedit_character_does_not_delete_committed_text() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.composition_changed(VIEW);
        ime.end_input_context(VIEW, true, false);
        assert_eq!(ime.end_key_down(BACKSPACE, false), KeyDown::Suppress);
        assert!(!ime.key_up(BACKSPACE));

        begin(&mut ime, false);
        ime.command(VIEW, false);
        ime.end_input_context(VIEW, true, false);
        assert_eq!(ime.end_key_down(BACKSPACE, false), KeyDown::Press);
    }

    #[test]
    fn held_delete_reaches_the_app_only_after_preedit_ends() {
        for key in [BACKSPACE, DELETE] {
            let mut ime = ImeKeyboard::default();
            for (repeat, marked) in [(false, true), (true, false)] {
                begin(&mut ime, true);
                ime.composition_changed(VIEW);
                ime.end_input_context(VIEW, true, marked);
                assert_eq!(ime.end_key_down(key, repeat), KeyDown::Suppress);
            }

            for expected in [KeyDown::Press, KeyDown::Repeat] {
                begin(&mut ime, false);
                ime.command(VIEW, false);
                ime.end_input_context(VIEW, true, false);
                assert_eq!(ime.end_key_down(key, true), expected);
            }
            assert!(ime.key_up(key));
        }
    }

    #[test]
    fn composition_begin_update_and_same_event_end_are_consumed() {
        for (before, after) in [(false, true), (true, true), (false, false)] {
            let mut ime = ImeKeyboard::default();
            begin(&mut ime, before);
            ime.composition_changed(VIEW);
            ime.end_input_context(VIEW, true, after);
            assert_eq!(ime.end_key_down(0, false), KeyDown::Suppress);
            assert!(!ime.key_up(0));
        }
    }

    #[test]
    fn korean_commit_still_forwards_requested_editing_command() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.composition_changed(VIEW);
        ime.command(VIEW, false);
        ime.end_input_context(VIEW, true, false);
        assert_eq!(ime.end_key_down(RETURN, false), KeyDown::Press);
        assert!(ime.key_up(RETURN));
    }

    #[test]
    fn commands_during_composition_reach_application_handlers() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.command(VIEW, false);
        ime.end_input_context(VIEW, true, true);
        assert_eq!(ime.end_key_down(9, false), KeyDown::Press);
        assert!(ime.key_up(9));
    }

    #[test]
    fn escape_cancels_composition_without_dismissing_modal() {
        for command in [false, true] {
            let mut ime = ImeKeyboard::default();
            begin(&mut ime, true);
            if command {
                ime.command(VIEW, true);
            }
            ime.composition_changed(VIEW);
            ime.end_input_context(VIEW, true, false);
            assert_eq!(ime.end_key_down(ESCAPE, false), KeyDown::Suppress);
            assert!(!ime.key_up(ESCAPE));

            begin(&mut ime, false);
            ime.command(VIEW, true);
            ime.end_input_context(VIEW, true, false);
            assert_eq!(ime.end_key_down(ESCAPE, false), KeyDown::Press);
            assert!(ime.key_up(ESCAPE));
        }
    }

    #[test]
    fn cancellation_handled_by_the_view_consumes_the_key() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.command(VIEW, true);
        ime.composition_changed(VIEW);
        ime.end_input_context(VIEW, false, false);
        assert_eq!(ime.end_key_down(ESCAPE, false), KeyDown::Suppress);
        assert!(!ime.key_up(ESCAPE));
    }

    #[test]
    fn holding_commit_or_escape_does_not_leak_repeats_or_release() {
        for key in [RETURN, ESCAPE] {
            let mut ime = ImeKeyboard::default();
            begin(&mut ime, true);
            ime.composition_changed(VIEW);
            ime.end_input_context(VIEW, true, false);
            assert_eq!(ime.end_key_down(key, false), KeyDown::Suppress);

            begin(&mut ime, false);
            ime.command(VIEW, key == ESCAPE);
            ime.end_input_context(VIEW, true, false);
            assert_eq!(ime.end_key_down(key, true), KeyDown::Suppress);
            assert!(!ime.key_up(key));
        }
    }

    #[test]
    fn forwarded_press_keeps_release_when_repeat_enters_composition() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, false);
        ime.end_input_context(VIEW, true, false);
        assert_eq!(ime.end_key_down(0, false), KeyDown::Press);

        begin(&mut ime, false);
        ime.composition_changed(VIEW);
        ime.end_input_context(VIEW, true, true);
        assert_eq!(ime.end_key_down(0, true), KeyDown::Suppress);
        assert!(ime.key_up(0));
    }

    #[test]
    fn nested_events_keep_their_own_composition_and_key_release() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.composition_changed(VIEW);

        ime.begin_key_down();
        ime.begin_input_context(VIEW + 1, false);
        ime.command(VIEW + 1, false);
        ime.end_input_context(VIEW + 1, true, false);
        assert_eq!(ime.end_key_down(RETURN, false), KeyDown::Press);

        ime.end_input_context(VIEW, true, false);
        assert_eq!(ime.end_key_down(ESCAPE, false), KeyDown::Suppress);
        assert!(ime.key_up(RETURN));
        assert!(!ime.key_up(ESCAPE));
    }

    #[test]
    fn fresh_press_replaces_suppression_if_release_was_not_received() {
        let mut ime = ImeKeyboard::default();
        begin(&mut ime, true);
        ime.end_input_context(VIEW, true, true);
        assert_eq!(ime.end_key_down(ESCAPE, false), KeyDown::Suppress);

        begin(&mut ime, false);
        ime.end_input_context(VIEW, false, false);
        assert_eq!(ime.end_key_down(ESCAPE, false), KeyDown::Press);
        assert!(ime.key_up(ESCAPE));
        assert!(ime.key_up(RETURN));
    }
}
