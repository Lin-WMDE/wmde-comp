// SPDX-License-Identifier: GPL-3.0-only

//! WMDE: the pointer grab of a popup that respects a held button.
//!
//! smithay's `PopupPointerGrab` moves the focus to whatever surface of the client is under the
//! cursor and takes it away over anything else, held button or not. A slider dragged past the edge
//! of its popup got `leave` in the middle of the drag, no motion after it and no release. The
//! protocol promises the opposite: from the press to the release of the last button the surface
//! keeps the focus.
//!
//! One exception stays: a menu opened by a press is a new surface, and the user drags into it with
//! the button still held, then on into its submenus and back to the menu bar. So a drag may move
//! on to a popup of the same client, and one that started outside of the popups to any surface of
//! the client. A drag that started in a popup does not move on to the surface below the popups:
//! the popup of an applet and the panel under it are one client, and the slider would lose the
//! drag over the panel.

use std::cell::Cell;

use smithay::{
    backend::input::ButtonState,
    desktop::{PopupGrab, PopupPointerGrab},
    input::pointer::{
        AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
        GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
        GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData, MotionEvent, PointerGrab,
        PointerHandle, PointerInnerHandle, RelativeMotionEvent,
    },
    reexports::wayland_server::Resource,
    utils::{IsAlive, Logical, Point},
    wayland::{
        compositor::{get_parent, get_role},
        seat::WaylandFocus,
        shell::xdg::XDG_POPUP_ROLE,
    },
};

use crate::{shell::focus::target::PointerFocusTarget, state::State};

type Focus = (PointerFocusTarget, Point<f64, Logical>);

pub struct HeldPopupPointerGrab {
    inner: PopupPointerGrab<State>,
    popup: PopupGrab<State>,
    /// Whether the held button was pressed in a popup, not in the surface below the popups.
    pressed_in_popup: bool,
    /// What was under the cursor at the last motion, if a held button kept the focus from it.
    withheld: Option<Option<Focus>>,
    /// Whether the grab of another popup takes over from this one.
    replaced: Cell<bool>,
}

impl HeldPopupPointerGrab {
    /// The grab to put on `pointer` in place of whatever it holds: a popup grab it already has
    /// is told that it is being replaced.
    pub fn new(popup: &PopupGrab<State>, pointer: &PointerHandle<State>) -> Self {
        // A nested popup replaces the grab of its parent, possibly in the middle of a drag.
        let previous = pointer
            .with_grab(|_, grab| {
                grab.downcast_ref::<Self>().map(|grab| {
                    grab.replaced.set(true);
                    (grab.pressed_in_popup, grab.withheld.clone())
                })
            })
            .flatten();
        let (pressed_in_popup, withheld) = previous.unwrap_or_else(|| {
            let pressed_in_popup = pointer.current_focus().is_some_and(|f| is_in_popup(&f));
            (pressed_in_popup, None)
        });
        Self {
            inner: PopupPointerGrab::new(popup),
            popup: popup.clone(),
            pressed_in_popup,
            withheld,
            replaced: Cell::new(false),
        }
    }

    fn is_same_client(&self, target: &PointerFocusTarget) -> bool {
        self.popup
            .current_grab()
            .and_then(|grab| grab.wl_surface().map(|s| target.same_client_as(&s.id())))
            .unwrap_or(false)
    }
}

/// Whether the target is a popup or a subsurface of one.
fn is_in_popup(target: &PointerFocusTarget) -> bool {
    let Some(mut surface) = target.wl_surface().map(|s| s.into_owned()) else {
        return false;
    };
    while let Some(parent) = get_parent(&surface) {
        surface = parent;
    }
    get_role(&surface) == Some(XDG_POPUP_ROLE)
}

/// Whether the focus moves on to the surface under the cursor while a button is held.
fn drag_moves_on(same_client: bool, onto_popup: bool, pressed_in_popup: bool) -> bool {
    same_client && (onto_popup || !pressed_in_popup)
}

impl PointerGrab<State> for HeldPopupPointerGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<Focus>,
        event: &MotionEvent,
    ) {
        self.withheld = None;
        let mut target = focus;
        if !handle.current_pressed().is_empty()
            && let Some(held) = handle.current_focus().filter(|(held, _)| held.alive())
        {
            // Over the held surface itself it is taken from `focus`, with its current location.
            let moves_on = target.as_ref().is_some_and(|(under, _)| {
                *under == held.0
                    || drag_moves_on(
                        self.is_same_client(under),
                        is_in_popup(under),
                        self.pressed_in_popup,
                    )
            });
            if !moves_on {
                self.withheld = Some(target.replace(held));
            }
        }
        self.inner.motion(data, handle, target, event);
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<Focus>,
        event: &RelativeMotionEvent,
    ) {
        self.inner.relative_motion(data, handle, focus, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &ButtonEvent,
    ) {
        if event.state == ButtonState::Pressed && handle.current_pressed().len() == 1 {
            self.pressed_in_popup = handle.current_focus().is_some_and(|(f, _)| is_in_popup(&f));
        }

        self.inner.button(data, handle, event);

        // The drag is over: the focus goes back to what is under the cursor. Without it the popup
        // would still count as pressed on, and the next press outside would not dismiss it.
        if handle.current_pressed().is_empty()
            && !self.popup.has_ended()
            && let Some(under) = self.withheld.take()
        {
            let motion = MotionEvent {
                location: handle.current_location(),
                serial: event.serial,
                time: event.time,
            };
            let under = under.filter(|(under, _)| under.alive());
            self.inner.motion(data, handle, under, &motion);
        }
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        details: AxisFrame,
    ) {
        self.inner.axis(data, handle, details);
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        self.inner.frame(data, handle);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        self.inner.gesture_swipe_begin(data, handle, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        self.inner.gesture_swipe_update(data, handle, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        self.inner.gesture_swipe_end(data, handle, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        self.inner.gesture_pinch_begin(data, handle, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        self.inner.gesture_pinch_update(data, handle, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        self.inner.gesture_pinch_end(data, handle, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        self.inner.gesture_hold_begin(data, handle, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        self.inner.gesture_hold_end(data, handle, event);
    }

    fn start_data(&self) -> &GrabStartData<State> {
        self.inner.start_data()
    }

    fn unset(&mut self, data: &mut State) {
        // This takes the keyboard grab of our serial away. A submenu opened by hovering comes with
        // the serial of its menu, and by now that grab is the one of the submenu: without it Esc
        // went to the client, which closed the submenu alone.
        if !self.replaced.get() {
            self.inner.unset(data);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::drag_moves_on;

    #[test]
    fn a_drag_out_of_the_client_keeps_the_focus() {
        for onto_popup in [false, true] {
            for pressed_in_popup in [false, true] {
                assert!(!drag_moves_on(false, onto_popup, pressed_in_popup));
            }
        }
    }

    #[test]
    fn a_drag_from_a_menu_bar_goes_into_the_menu_and_back() {
        assert!(drag_moves_on(true, true, false));
        assert!(drag_moves_on(true, false, false));
    }

    #[test]
    fn a_drag_from_a_popup_goes_into_a_submenu_but_not_to_the_panel_below() {
        assert!(drag_moves_on(true, true, true));
        assert!(!drag_moves_on(true, false, true));
    }
}
