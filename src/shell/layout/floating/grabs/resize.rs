// SPDX-License-Identifier: GPL-3.0-only

use std::sync::atomic::{AtomicBool, Ordering};

use super::{
    super::{FloatingLayout, tile_layouts::TileCell},
    shared_edge,
};
use crate::{
    backend::render::cursor::CursorState,
    shell::{
        element::CosmicMapped,
        focus::target::PointerFocusTarget,
        grabs::{GrabStartData, GrabType, ReleaseMode, ResizeEdge},
    },
    utils::prelude::*,
};
use smithay::{
    backend::input::{ButtonState, InputTime, TabletToolDescriptor},
    desktop::{WindowSurface, layer_map_for_output, space::SpaceElement},
    input::{
        Seat,
        pointer::{
            AxisFrame as PointerAxisFrame, ButtonEvent as PointerButtonEvent, CursorIcon,
            GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
            GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData as PointerGrabStartData,
            MotionEvent as PointerMotionEvent, PointerGrab, PointerInnerHandle,
            RelativeMotionEvent,
        },
        tablet::{
            TabletSeatHandler,
            tool::{
                AxisFrame as TabletAxisFrame, ButtonEvent as TabletButtonEvent,
                DownEvent as TabletDownEvent, GrabStartData as TabletGrabStartData,
                MotionEvent as TabletMotionEvent, ProximityInEvent, ProximityOutEvent,
                TabletToolGrab, TabletToolInnerHandle, UpEvent as TabletUpEvent,
            },
        },
        touch::{
            DownEvent as TouchDownEvent, GrabStartData as TouchGrabStartData,
            MotionEvent as TouchMotionEvent, OrientationEvent, ShapeEvent, TouchGrab,
            TouchInnerHandle, UpEvent as TouchUpEvent,
        },
    },
    output::Output,
    utils::{IsAlive, Logical, Point, Rectangle, Size},
};
use tracing::debug;

/// Information about the resize operation.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct ResizeData {
    /// The edges the surface is being resized with.
    pub edges: ResizeEdge,
    /// The initial window location.
    pub initial_window_location: Point<i32, Local>,
    /// The initial window size (geometry width and height).
    pub initial_window_size: Size<i32, Logical>,
}

/// State of the resize operation.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ResizeState {
    /// The surface is currently being resized.
    Resizing(ResizeData),
    /// The resize has finished, and the surface needs to commit its final state.
    WaitingForCommit(ResizeData),
}

pub struct ResizeSurfaceGrab {
    start_data: GrabStartData,
    seat: Seat<State>,
    window: CosmicMapped,
    edges: ResizeEdge,
    output: Output,
    edge_snap_threshold: u32,
    initial_window_location: Point<i32, Local>,
    initial_window_size: Size<i32, Logical>,
    last_window_size: Size<i32, Logical>,
    // WMDE: where a one-window resize last placed the window, for `settle_snap`.
    last_window_location: Point<i32, Local>,
    release: ReleaseMode,
    // WMDE: the snapped windows that move with the dragged edge, see `shared_edge`.
    group: Option<SharedEdgeGrab>,
}

/// WMDE: a resize that moves a whole line of snapped windows, see [`shared_edge`].
struct SharedEdgeGrab {
    /// Every window on the line, the grabbed one included.
    members: Vec<GroupMember>,
    /// The work area the line was found on. The members stop following when it changes: the
    /// layout has re-placed them for the new one.
    work_area: Rectangle<i32, Logical>,
}

struct GroupMember {
    window: CosmicMapped,
    edges: ResizeEdge,
    initial: Rectangle<i32, Local>,
    last: Rectangle<i32, Local>,
    /// Alive and still snapped in this layer. A window that stops being either - closed,
    /// maximized, dragged away - leaves the group for the rest of the drag.
    active: bool,
}

/// WMDE: whether `window` is still a snapped window that may follow a shared edge.
fn is_snapped(window: &CosmicMapped) -> bool {
    window.floating_tiled.lock().unwrap().is_some() && !window.is_maximized(true)
}

/// WMDE: the size limits a resize keeps `window` within; the defaults are upstream's.
fn size_limits(window: &CosmicMapped) -> (Size<i32, Logical>, Size<i32, Logical>) {
    let (min, max) = (window.min_size(), window.max_size());
    (
        (
            min.map(|s| s.w).unwrap_or(360),
            min.map(|s| s.h).unwrap_or(240),
        )
            .into(),
        (
            max.map(|s| s.w).unwrap_or(i32::MAX),
            max.map(|s| s.h).unwrap_or(i32::MAX),
        )
            .into(),
    )
}

/// WMDE: where a window that covered `initial` is once dragging `edges` made it `size`: the
/// edges opposite the dragged ones stay where they were.
/// [`ResizeSurfaceGrab::apply_resize_to_location`] places the committed window the same way.
fn resized_location(
    initial: Rectangle<i32, Local>,
    edges: ResizeEdge,
    size: Size<i32, Logical>,
) -> Point<i32, Local> {
    let mut location = initial.loc;
    if edges.intersects(ResizeEdge::LEFT) {
        location.x += initial.size.w - size.w;
    }
    if edges.intersects(ResizeEdge::TOP) {
        location.y += initial.size.h - size.h;
    }
    location
}

/// WMDE: takes a window out of a group mid-drag, leaving it where it is.
fn release_member(window: &CosmicMapped) {
    window.set_resizing(false);
    *window.resize_state.lock().unwrap() = None;
    window.configure();
}

impl ResizeSurfaceGrab {
    // Returns `true` if grab should be unset
    fn update_location(&mut self, location: Point<f64, Global>) -> bool {
        // It is impossible to get `min_size` and `max_size` of dead toplevel, so we return early.
        if !self.window.alive() {
            self.seat
                .user_data()
                .get::<ResizeGrabMarker>()
                .unwrap()
                .0
                .store(false, Ordering::SeqCst);
            return true;
        }

        // WMDE: a shared edge moves the whole line instead.
        if self.group.is_some() {
            return self.update_group(location);
        }

        let (mut dx, mut dy) = (location - self.start_data.location().as_global()).into();

        let mut new_window_width = self.initial_window_size.w;
        let mut new_window_height = self.initial_window_size.h;

        let left_right = ResizeEdge::LEFT | ResizeEdge::RIGHT;
        let top_bottom = ResizeEdge::TOP | ResizeEdge::BOTTOM;

        if self.edges.intersects(left_right) {
            if self.edges.intersects(ResizeEdge::LEFT) {
                dx = -dx;
            }

            new_window_width = (self.initial_window_size.w as f64 + dx) as i32;

            // If the resizing vertical edge is close to our output's edge in the same direction, snap to it.
            let output_geom = self.output.geometry().to_local(&self.output);
            if self.edges.intersects(ResizeEdge::LEFT) {
                if (self.initial_window_location.x - dx as i32 - output_geom.loc.x).unsigned_abs()
                    < self.edge_snap_threshold
                {
                    new_window_width = self.initial_window_size.w - output_geom.loc.x
                        + self.initial_window_location.x;
                }
            } else if (self.initial_window_location.x + self.initial_window_size.w + dx as i32
                - output_geom.loc.x
                - output_geom.size.w)
                .unsigned_abs()
                < self.edge_snap_threshold
            {
                new_window_width =
                    output_geom.loc.x - self.initial_window_location.x + output_geom.size.w;
            }
        }

        if self.edges.intersects(top_bottom) {
            if self.edges.intersects(ResizeEdge::TOP) {
                dy = -dy;
            }

            new_window_height = (self.initial_window_size.h as f64 + dy) as i32;

            // If the resizing horizontal edge is close to our output's edge in the same direction, snap to it.
            let output_geom = self.output.geometry().to_local(&self.output);
            if self.edges.intersects(ResizeEdge::TOP) {
                if (self.initial_window_location.y - dy as i32 - output_geom.loc.y).unsigned_abs()
                    < self.edge_snap_threshold
                {
                    new_window_height = self.initial_window_size.h - output_geom.loc.y
                        + self.initial_window_location.y;
                }
            } else if (self.initial_window_location.y + self.initial_window_size.h + dy as i32
                - output_geom.loc.y
                - output_geom.size.h)
                .unsigned_abs()
                < self.edge_snap_threshold
            {
                new_window_height =
                    output_geom.loc.y - self.initial_window_location.y + output_geom.size.h;
            }
        }

        let (min_size, max_size) = (self.window.min_size(), self.window.max_size());

        let min_width = min_size.map(|s| s.w).unwrap_or(360);
        let min_height = min_size.map(|s| s.h).unwrap_or(240);
        let max_width = max_size.map(|s| s.w).unwrap_or(i32::MAX);
        let max_height = max_size.map(|s| s.h).unwrap_or(i32::MAX);

        new_window_width = new_window_width.max(min_width).min(max_width);
        new_window_height = new_window_height.max(min_height).min(max_height);

        self.last_window_size = (new_window_width, new_window_height).into();
        // WMDE: from the size, not from the pointer: the size stops at the limits of the window
        // and at the screen edge, and a location that went on with the pointer would report the
        // window where it is not.
        self.last_window_location = resized_location(
            Rectangle::new(
                self.initial_window_location,
                self.initial_window_size.as_local(),
            ),
            self.edges,
            self.last_window_size,
        );

        let win_loc = self.last_window_location.to_global(&self.output);
        self.window.set_resizing(true);
        self.window
            .set_geometry(Rectangle::new(win_loc, self.last_window_size.as_global()));
        if self.window.latest_size_committed() {
            self.window.configure();
        }

        false
    }

    /// WMDE: [`Self::update_location`] for a group. One offset of the line per axis moves
    /// every member, so both sides of the line always land on the same pixel.
    fn update_group(&mut self, location: Point<f64, Global>) -> bool {
        let delta = location - self.start_data.location().as_global();
        let Some(group) = self.group.as_mut() else {
            return false;
        };
        if layer_map_for_output(&self.output).non_exclusive_zone() != group.work_area {
            return false;
        }

        for member in group.members.iter_mut().filter(|m| m.active) {
            if !member.window.alive() {
                member.active = false;
            } else if !is_snapped(&member.window) {
                member.active = false;
                release_member(&member.window);
            }
        }

        let ranges = |horizontal: bool| {
            group.members.iter().filter(|m| m.active).map(move |m| {
                let (min, max) = size_limits(&m.window);
                if horizontal {
                    shared_edge::delta_range(m.initial, m.edges, true, min.w, max.w)
                } else {
                    shared_edge::delta_range(m.initial, m.edges, false, min.h, max.h)
                }
            })
        };
        let d = Point::<i32, Local>::from((
            shared_edge::clamp(delta.x.round() as i32, ranges(true)),
            shared_edge::clamp(delta.y.round() as i32, ranges(false)),
        ));

        for member in group.members.iter_mut().filter(|m| m.active) {
            member.last = shared_edge::apply(member.initial, member.edges, d);
            member.window.set_resizing(true);
            member
                .window
                .set_geometry(member.last.to_global(&self.output));
            if member.window.latest_size_committed() {
                member.window.configure();
            }
        }

        false
    }

    /// WMDE: ends a group resize. Every member settles the way the grabbed window does, and
    /// keeps its new proportions in its cell, so they survive an output change and the next
    /// drag of the same line finds it again. Runs before anything else in [`Self::ungrab`]:
    /// a member left `Resizing` would refuse every later resize.
    ///
    /// Returns the rectangle the grabbed window ended with when it is settled by
    /// [`Self::settle_snap`] like the members, and `None` for a one-window resize, a grabbed
    /// window that left the group, or a work area that changed during the drag.
    fn finish_group(&mut self) -> Option<Option<Rectangle<i32, Local>>> {
        let group = self.group.take()?;
        let work_area = layer_map_for_output(&self.output).non_exclusive_zone();
        let mut grabbed = None;

        for member in group.members.into_iter().filter(|m| m.active) {
            if !member.window.alive() {
                continue;
            }
            if !is_snapped(&member.window) {
                release_member(&member.window);
                continue;
            }
            if work_area == group.work_area
                && let Some(cell) = member.window.floating_tiled.lock().unwrap().as_mut()
            {
                *cell = cell.with_moved_edges(member.edges, member.last, work_area);
            }
            // The grabbed window is settled by the rest of `ungrab`, as in a resize of its own.
            if member.window == self.window {
                if work_area == group.work_area {
                    grabbed = Some(member.last);
                }
                continue;
            }
            member.window.set_resizing(false);
            member.window.configure();
            let mut resize_state = member.window.resize_state.lock().unwrap();
            if let Some(ResizeState::Resizing(resize_data)) = *resize_state {
                *resize_state = Some(ResizeState::WaitingForCommit(resize_data));
            }
        }
        Some(grabbed)
    }

    /// WMDE: whether the grabbed window is still snapped once the drag ends.
    ///
    /// `before` is its cell at the start of [`Self::ungrab`], before [`Self::finish_group`]
    /// moved it, and `rect` the rectangle it ended with. [`TileCell::after_resize`] decides:
    /// the cell takes the new proportions, or the window is unsnapped and reported so, and its
    /// corners round again.
    fn settle_snap(&self, before: TileCell, rect: Rectangle<i32, Local>) {
        let work_area = layer_map_for_output(&self.output).non_exclusive_zone();
        let after = before.after_resize(self.edges, rect, work_area);
        *self.window.floating_tiled.lock().unwrap() = after;
        if after.is_none() {
            FloatingLayout::report_snapped(&self.window);
        }
    }

    /// WMDE: makes this the resize of every snapped window on the dragged line.
    ///
    /// `members` are `(window, edges on the line, rectangle)` and include the grabbed window.
    /// Each gets a resize state of its own, so [`Self::apply_resize_to_location`] keeps its far
    /// edge in place as its commits arrive.
    pub fn with_group(
        mut self,
        members: Vec<(CosmicMapped, ResizeEdge, Rectangle<i32, Local>)>,
        work_area: Rectangle<i32, Logical>,
    ) -> Self {
        let members = members
            .into_iter()
            .map(|(window, edges, initial)| {
                *window.resize_state.lock().unwrap() = Some(ResizeState::Resizing(ResizeData {
                    edges,
                    initial_window_location: initial.loc,
                    initial_window_size: initial.size.as_logical(),
                }));
                window.moved_since_mapped.store(true, Ordering::SeqCst);
                GroupMember {
                    window,
                    edges,
                    initial,
                    last: initial,
                    active: true,
                }
            })
            .collect();
        self.group = Some(SharedEdgeGrab { members, work_area });
        self
    }

    pub fn grab_type(&self) -> GrabType {
        match self.start_data {
            GrabStartData::Pointer(_) => GrabType::Pointer,
            GrabStartData::Touch(_) => GrabType::Touch,
            GrabStartData::TabletTool { .. } => GrabType::TabletTool,
        }
    }

    pub fn tool(&self) -> Option<&TabletToolDescriptor> {
        if let GrabStartData::TabletTool { tool, .. } = &self.start_data {
            Some(tool)
        } else {
            None
        }
    }
}

impl PointerGrab<State> for ResizeSurfaceGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &PointerMotionEvent,
    ) {
        // While the grab is active, no client has pointer focus
        handle.motion(data, None, event);

        if self.update_location(event.location.as_global()) {
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn relative_motion(
        &mut self,
        state: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        // While the grab is active, no client has pointer focus
        handle.relative_motion(state, None, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &PointerButtonEvent,
    ) {
        handle.button(data, event);
        match self.release {
            ReleaseMode::NoMouseButtons => {
                if handle.current_pressed().is_empty() {
                    handle.unset_grab(self, data, event.serial, event.time, true);
                }
            }
            ReleaseMode::Click => {
                if event.state == ButtonState::Pressed {
                    handle.unset_grab(self, data, event.serial, event.time, true);
                }
            }
        }
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        details: PointerAxisFrame,
    ) {
        handle.axis(data, details)
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data)
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event)
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event)
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event)
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event)
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event)
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event)
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event)
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event)
    }

    fn start_data(&self) -> &PointerGrabStartData<State> {
        match &self.start_data {
            GrabStartData::Pointer(start_data) => start_data,
            _ => unreachable!(),
        }
    }

    fn unset(&mut self, _data: &mut State) {
        self.ungrab();
    }
}

impl TouchGrab<State> for ResizeSurfaceGrab {
    fn down(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &TouchDownEvent,
    ) {
        handle.down(data, None, event)
    }

    fn up(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &TouchUpEvent,
    ) {
        if event.slot == <Self as TouchGrab<State>>::start_data(self).slot {
            handle.unset_grab(self, data);
        }

        handle.up(data, event);
    }

    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &TouchMotionEvent,
    ) {
        if event.slot == <Self as TouchGrab<State>>::start_data(self).slot
            && self.update_location(event.location.as_global())
        {
            handle.unset_grab(self, data);
        }

        handle.motion(data, None, event);
    }

    fn frame(&mut self, data: &mut State, handle: &mut TouchInnerHandle<'_, State>) {
        handle.frame(data)
    }

    fn cancel(&mut self, data: &mut State, handle: &mut TouchInnerHandle<'_, State>) {
        handle.unset_grab(self, data);
    }

    fn shape(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &ShapeEvent,
    ) {
        handle.shape(data, event)
    }

    fn orientation(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &OrientationEvent,
    ) {
        handle.orientation(data, event)
    }

    fn start_data(&self) -> &TouchGrabStartData<State> {
        match &self.start_data {
            GrabStartData::Touch(start_data) => start_data,
            _ => unreachable!(),
        }
    }

    fn unset(&mut self, _data: &mut State) {
        self.ungrab();
    }
}

impl TabletToolGrab<State> for ResizeSurfaceGrab {
    fn start_data(&self) -> &TabletGrabStartData<State> {
        match &self.start_data {
            GrabStartData::TabletTool { data, .. } => data,
            _ => unreachable!(),
        }
    }

    fn proximity_out(
        &mut self,
        data: &mut State,
        handle: &mut TabletToolInnerHandle<'_, State>,
        event: &ProximityOutEvent,
    ) {
        handle.unset_grab(self, data, event.serial, event.time, true);
        handle.proximity_out(data, event);
    }

    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut TabletToolInnerHandle<'_, State>,
        _focus: Option<(<State as TabletSeatHandler>::ToolFocus, Point<f64, Logical>)>,
        event: &TabletMotionEvent,
    ) {
        if self.update_location(event.location.as_global()) {
            handle.unset_grab(self, data, event.serial, event.time, true);
        }

        handle.motion(data, None, event);
    }

    fn down(
        &mut self,
        data: &mut State,
        handle: &mut TabletToolInnerHandle<'_, State>,
        event: &TabletDownEvent,
    ) {
        handle.down(data, event)
    }

    fn up(
        &mut self,
        data: &mut State,
        handle: &mut TabletToolInnerHandle<'_, State>,
        event: &TabletUpEvent,
    ) {
        handle.unset_grab(self, data, event.serial, event.time, true);
        handle.up(data, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut TabletToolInnerHandle<'_, State>,
        event: &TabletButtonEvent,
    ) {
        handle.button(data, event)
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut TabletToolInnerHandle<'_, State>,
        frame: TabletAxisFrame,
    ) {
        handle.axis(data, frame)
    }

    fn frame(
        &mut self,
        data: &mut State,
        handle: &mut TabletToolInnerHandle<'_, State>,
        time: InputTime,
    ) {
        handle.frame(data, time)
    }

    fn unset(&mut self, _data: &mut State) {
        self.ungrab()
    }

    fn proximity_in(
        &mut self,
        data: &mut State,
        handle: &mut TabletToolInnerHandle<'_, State>,
        _focus: Option<(<State as TabletSeatHandler>::ToolFocus, Point<f64, Logical>)>,
        event: &ProximityInEvent,
    ) {
        handle.proximity_in(data, None, event);
    }
}

pub struct ResizeGrabMarker(AtomicBool);

impl ResizeGrabMarker {
    pub fn get(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl ResizeSurfaceGrab {
    pub fn new(
        start_data: GrabStartData,
        mapped: CosmicMapped,
        edges: ResizeEdge,
        output: Output,
        edge_snap_threshold: u32,
        initial_window_location: Point<i32, Local>,
        initial_window_size: Size<i32, Logical>,
        seat: &Seat<State>,
        release: ReleaseMode,
    ) -> ResizeSurfaceGrab {
        let resize_state = ResizeState::Resizing(ResizeData {
            edges,
            initial_window_location,
            initial_window_size,
        });

        *mapped.resize_state.lock().unwrap() = Some(resize_state);
        seat.user_data()
            .get_or_insert::<ResizeGrabMarker, _>(|| ResizeGrabMarker(AtomicBool::new(true)))
            .0
            .store(true, Ordering::SeqCst);

        let shape = match edges {
            ResizeEdge::TOP_LEFT => Some(CursorIcon::NwResize),
            ResizeEdge::TOP_RIGHT => Some(CursorIcon::NeResize),
            ResizeEdge::BOTTOM_LEFT => Some(CursorIcon::SwResize),
            ResizeEdge::BOTTOM_RIGHT => Some(CursorIcon::SeResize),
            ResizeEdge::TOP => Some(CursorIcon::NResize),
            ResizeEdge::RIGHT => Some(CursorIcon::EResize),
            ResizeEdge::BOTTOM => Some(CursorIcon::SResize),
            ResizeEdge::LEFT => Some(CursorIcon::WResize),
            _ => None,
        };
        if let Some(shape) = shape {
            let cursor_state = seat.user_data().get::<CursorState>().unwrap();
            cursor_state.lock().unwrap().set_shape(shape);
        }

        ResizeSurfaceGrab {
            start_data,
            seat: seat.clone(),
            window: mapped,
            edges,
            output,
            initial_window_location,
            initial_window_size,
            last_window_size: initial_window_size,
            last_window_location: initial_window_location,
            release,
            edge_snap_threshold,
            group: None,
        }
    }

    pub fn apply_resize_to_location(window: CosmicMapped, shell: &mut Shell) {
        let mut resize_state = window.resize_state.lock().unwrap();

        if resize_state.is_none() {
            return;
        }

        let (output, floating_layer) = if let Some((output, set)) = shell
            .workspaces
            .sets
            .iter_mut()
            .find(|(_, set)| set.sticky_layer.mapped().any(|m| m == &window))
        {
            (output, &mut set.sticky_layer)
        } else if let Some(workspace) = shell.space_for_mut(&window) {
            (&workspace.output, &mut workspace.floating_layer)
        } else {
            return;
        };

        if let Some(location) = floating_layer
            .space
            .element_location(&window)
            .map(PointExt::as_local)
            .map(|p| p.to_global(output))
        {
            let mut new_location = None;

            // If the window is being resized by top or left, its location must be adjusted
            // accordingly.
            match *resize_state {
                Some(ResizeState::Resizing(resize_data))
                | Some(ResizeState::WaitingForCommit(resize_data)) => {
                    let ResizeData {
                        edges,
                        initial_window_location,
                        initial_window_size,
                    } = resize_data;
                    let initial_window_location = initial_window_location.to_global(output);

                    if edges.intersects(ResizeEdge::TOP_LEFT) {
                        let size = window.geometry().size;
                        let mut new = location;
                        if edges.intersects(ResizeEdge::LEFT) {
                            new.x = initial_window_location.x + (initial_window_size.w - size.w);
                        }
                        if edges.intersects(ResizeEdge::TOP) {
                            new.y = initial_window_location.y + (initial_window_size.h - size.h);
                        }

                        new_location = Some(new);
                    }
                }
                _ => {}
            };

            // Finish resizing.
            if let Some(ResizeState::WaitingForCommit(_)) = *resize_state
                && !window.is_resizing(false).unwrap_or(false)
            {
                *resize_state = None;
            }
            std::mem::drop(resize_state);

            if let Some(new_location) = new_location {
                for (window, offset) in window.windows() {
                    match window.0.underlying_surface() {
                        WindowSurface::Wayland(toplevel) => {
                            update_reactive_popups(
                                toplevel,
                                new_location + offset.as_global(),
                                floating_layer.space.outputs(),
                            );
                        }
                        WindowSurface::X11(surface) => {
                            let mut geometry = surface.last_configure();
                            geometry.loc += (location - new_location).as_logical();
                            let _ = surface.configure(geometry);
                        }
                    }
                }
                // WMDE: relocate rather than map: `map_element` also raises the window, and
                // in a shared-edge resize every commit of a neighbour would pull it above the
                // window being dragged.
                floating_layer
                    .space
                    .relocate_element(&window, new_location.to_local(output).as_logical());
            }
        }
    }

    fn ungrab(&mut self) {
        // WMDE: the cell before the members are settled, see `settle_snap`.
        let snapped_before = if is_snapped(&self.window) {
            *self.window.floating_tiled.lock().unwrap()
        } else {
            None
        };
        // WMDE: the members first - the grabbed window may be dead, and then the rest returns
        // early.
        let grabbed_rect = match self.finish_group() {
            None => Some(Rectangle::new(
                self.last_window_location,
                self.last_window_size.as_local(),
            )),
            Some(rect) => rect,
        };

        // No more buttons are pressed, release the grab.
        self.seat
            .user_data()
            .get::<ResizeGrabMarker>()
            .unwrap()
            .0
            .store(false, Ordering::SeqCst);

        // If toplevel is dead, we can't resize it, so we return early.
        if !self.window.alive() {
            return;
        }

        // WMDE: before the configure below, so the new tiled state goes out with it.
        if let (Some(before), Some(rect)) = (snapped_before, grabbed_rect)
            && is_snapped(&self.window)
        {
            self.settle_snap(before, rect);
        }

        self.window.set_resizing(false);
        self.window.configure();

        let mut resize_state = self.window.resize_state.lock().unwrap();
        if let Some(ResizeState::Resizing(resize_data)) = *resize_state {
            *resize_state = Some(ResizeState::WaitingForCommit(resize_data));
        } else {
            debug!("unexpected resize state: {:?}", resize_state);
        }
    }
}

impl Drop for ResizeSurfaceGrab {
    fn drop(&mut self) {
        let cursor_state = self.seat.user_data().get::<CursorState>().unwrap();
        cursor_state.lock().unwrap().unset_shape();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved_to(edges: ResizeEdge, size: (i32, i32)) -> (i32, i32) {
        let initial = Rectangle::new((448, 130).into(), (1024, 692).into());
        resized_location(initial, edges, size.into()).into()
    }

    #[test]
    fn the_far_edges_stay_in_place() {
        assert_eq!(moved_to(ResizeEdge::TOP, (1024, 180)), (448, 642));
        assert_eq!(moved_to(ResizeEdge::LEFT, (360, 692)), (1112, 130));
        assert_eq!(moved_to(ResizeEdge::TOP_LEFT, (360, 180)), (1112, 642));
        assert_eq!(moved_to(ResizeEdge::TOP_LEFT, (1100, 700)), (372, 122));
    }

    #[test]
    fn dragging_right_or_bottom_moves_nothing() {
        assert_eq!(moved_to(ResizeEdge::BOTTOM_RIGHT, (360, 180)), (448, 130));
        assert_eq!(moved_to(ResizeEdge::TOP_RIGHT, (360, 180)), (448, 642));
        assert_eq!(moved_to(ResizeEdge::BOTTOM_LEFT, (360, 180)), (1112, 130));
    }
}
